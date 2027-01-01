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

//! Live trading node built on a single-threaded tokio event loop.
//!
//! The node owns system lifecycle and the event loop. Its reconciliation module schedules checks,
//! manages report futures and deadlines, and dispatches results. The execution manager owns
//! reconciliation state, discrepancy decisions, and individual reconciliation operations.
//!
//! `LiveNode::run()` drives the system through a `tokio::select!` loop that
//! multiplexes data events, execution events, trading commands, timers, and
//! periodic maintenance tasks (reconciliation, purge, prune, audit).
//!
//! # Threading model
//!
//! The core types (`ExecutionManager`, `ExecutionEngine`, `Cache`) use
//! `Rc<RefCell<..>>` and are `!Send`. All access happens on the same thread.
//! Pending report futures can retain client borrows while other select branches run.
//! The client facade defers instrument updates until those borrows are released;
//! completion and cancellation paths flush the deferred updates. Single-threaded
//! execution does not by itself prevent conflicting borrows or reentrant callbacks.
//!
//! # Startup sequencing
//!
//! Startup connects clients in two phases so that instruments are in the
//! cache before execution clients read them:
//!
//! 1. Connect data clients (instruments arrive as buffered `DataEvent`s).
//! 2. Flush all pending data events and commands into the cache via
//!    `flush_pending_data`, which loops `try_recv` on the channel receivers
//!    until no items remain.
//! 3. Connect execution clients using the cached instruments. `run()` and `start()`
//!    apply account events while the clients connect.
//! 4. Apply instruments received during execution connection, then dispatch buffered
//!    order events and execution reports in arrival order before startup reconciliation.
//!
//! Both the integrated event loop and standalone startup follow this sequence.
//! Startup aborts on a client connection error or if the shared `timeout_connection` deadline
//! expires. A connection timeout error lists the IDs of clients that already failed in that phase.
//!
//! # Reconciliation
//!
//! Continuous inflight, open-order, and position checks run on independent intervals. The
//! shared maintenance timer in the select loop dispatches reconciliation at
//! the minimum enabled interval. Each dispatch the handler checks which
//! sub-checks are due based on elapsed nanoseconds and schedules their work.
//! Continuous checks do not await venue HTTP in the select loop: open-order
//! and position checks poll bulk venue report futures from the loop.
//!
//! # Maintenance dispatcher
//!
//! Six periodic tasks share a single coarse `maintenance_timer`:
//!
//! - reconciliation (inflight, open, position sub-checks)
//! - purge closed orders
//! - purge closed positions
//! - purge account events
//! - own-books audit
//! - recent-fills cache prune
//!
//! The runner wakes one timer per loop iteration regardless of how many
//! maintenance tasks are configured. Each task tracks its own
//! `next_fire: Instant` and the dispatcher fires the bodies whose deadline
//! has passed, rescheduling `next = now + interval` (equivalent to
//! `MissedTickBehavior::Delay`). Disabled tasks anchor on a far-future
//! `next` that never trips.
//!
//! The 100ms timer cadence is the effective floor for any maintenance
//! interval. Configured intervals below 100ms (the config types allow
//! `inflight_check_interval_ms` and `own_books_audit_interval_secs` smaller)
//! become eligible on the next maintenance tick. Event processing and runtime
//! scheduling can delay dispatch further; the timer does not guarantee a maximum delay.

use std::{
    any::Any,
    cell::RefCell,
    collections::VecDeque,
    fmt::Debug,
    future::Future,
    pin::Pin,
    rc::Rc,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use anyhow::Context;
use nautilus_common::{
    actor::{self, Actor, DataActor, DataActorNative, QueuedCallbackScope},
    cache::database::{CacheDatabaseAdapter, CacheDatabaseFactory},
    clients::ExecutionClient,
    component::{Component, publish_component_state_changed},
    enums::{ComponentState, Environment, LogColor},
    live::{dispatch::DispatchMessage, dst},
    log_info,
    messages::{
        DataEvent, ExecutionEvent, ExecutionReport, SystemCommand, SystemEvent,
        data::DataCommand,
        execution::TradingCommand,
        system::{
            ComponentStateChanged, QueueStateChanged, ReconnectSocket, SocketStateChange,
            SocketStateChanged,
        },
    },
    msgbus::{self, BusMessage, MessagingSwitchboard},
    runner::{SystemChannel, TimeEventMessage, TradingCommandMessage},
};
use nautilus_core::{UUID4, datetime::secs_to_nanos_unchecked};
use nautilus_execution::client::ExecutionClientAdapter;
use nautilus_model::{
    enums::TradingState,
    events::OrderEventAny,
    identifiers::{ClientId, ClientOrderId, InstrumentId, StrategyId, TraderId},
    orders::Order,
    reports::ExecutionMassStatus,
};
use nautilus_network::mode::ReconnectRequestOutcome;
use nautilus_risk::engine::RiskEngine;
use nautilus_system::{
    config::NautilusKernelConfig,
    kernel::{NautilusKernel, TraderShutdown},
    trader::Trader,
};
use nautilus_trading::{
    ExecutionAlgorithm, ExecutionAlgorithmNative,
    strategy::{MarketExitStopErrors, Strategy, StrategyNative},
};
use tabled::{builder::Builder, settings::Style};

use crate::{
    dispatch::{drain_callback_batch, drain_callbacks, drain_callbacks_observed},
    execution::{
        client::LiveExecutionClient,
        manager::{ExecutionManager, ExecutionManagerConfig},
    },
    runner::{AsyncRunner, AsyncRunnerChannels, PendingRunnerEvent},
    socket::{SocketReconnectLookup, SocketReconnectRegistry},
};

pub mod builder;
pub mod config;

mod metrics;
mod queue;
mod reconciliation;
mod state;

#[cfg(feature = "plugin")]
pub mod plugin;

use builder::ExternalMessageBusIngress;
pub use builder::LiveNodeBuilder;
use config::{LiveNodeConfig, PluginConfig, live_deadline, validate_live_environment};
use metrics::RunnerChannelQueueDepths;
pub(crate) use metrics::RunnerMetrics;
pub use metrics::{
    FinalDrainSnapshot, RunnerChannelMetricsSnapshot, RunnerMetricsDelta, RunnerMetricsSnapshot,
};
use queue::{QueueMonitor, QueueStateTransition};
use reconciliation::{
    OrderReportTask, PositionFillReportResult, PositionReportTask, PositionReportTaskResult,
    ReconciliationCheckIntervals, ReconciliationCheckState, ReportTaskOutcome,
};
use state::{EngineConnectionStatus, RunningTransition};
pub use state::{LiveNodeHandle, NodeRunMode, NodeState};

/// Dispatches the run loop performs before yielding to the executor.
///
/// A saturated channel keeps every select branch ready, so the loop would otherwise never return
/// `Pending`. Under a host event loop that starves the adapter I/O tasks feeding those channels,
/// which shows up as lapsed heartbeats and reconnects rather than as backpressure.
const DISPATCHES_PER_YIELD: usize = 64;
const MAX_TRADING_STATE_SYNC_STEPS: usize = 8;

static NODE_PROCESS_OWNED: AtomicBool = AtomicBool::new(false);

type StreamProcessorCallback = dyn Fn(&dyn Any, &serde_json::Value) -> anyhow::Result<()> + 'static;

struct StreamProcessor(Box<StreamProcessorCallback>);

impl Debug for StreamProcessor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(StreamProcessor)).finish()
    }
}

/// High-level abstraction for a live Nautilus system node.
///
/// Provides a simplified interface for running live systems
/// with automatic client management and lifecycle handling.
///
/// Only one live node may exist per process. Drop the node before building another, including
/// after disposal, because retained nodes can still access thread-local messaging.
#[derive(Debug)]
pub struct LiveNode {
    kernel: NautilusKernel,
    runner: Option<AsyncRunner>,
    pending: PendingEvents,
    config: LiveNodeConfig,
    handle: LiveNodeHandle,
    trading_state_observer_token: Option<u64>,
    exec_manager: ExecutionManager,
    exec_clients: Vec<LiveExecutionClient>,
    socket_registry: SocketReconnectRegistry,
    cache_database_factory: Option<Box<dyn CacheDatabaseFactory>>,
    external_msgbus: Option<ExternalMessageBusIngress>,
    stream_processors: Vec<StreamProcessor>,
    shutdown_deadline: Option<dst::time::Instant>,
    #[cfg(feature = "plugin")]
    plugins: plugin::NodePlugins,

    // Release process ownership after the other fields drop
    _process_owner: Rc<ProcessOwner>,
}

impl LiveNode {
    #[must_use]
    #[allow(
        clippy::too_many_arguments,
        reason = "builder components have distinct lifecycle roles"
    )]
    fn from_parts(
        kernel: NautilusKernel,
        runner: AsyncRunner,
        config: LiveNodeConfig,
        handle: LiveNodeHandle,
        mut exec_manager: ExecutionManager,
        exec_clients: Vec<LiveExecutionClient>,
        socket_registry: SocketReconnectRegistry,
        external_msgbus: Option<ExternalMessageBusIngress>,
        process_owner: Rc<ProcessOwner>,
    ) -> Self {
        for client in &exec_clients {
            exec_manager.register_submission_retention(client);
        }

        let observer_handle = handle.clone();
        let trading_state_observer_token = Some(
            kernel
                .risk_engine
                .borrow_mut()
                .set_trading_state_observer(Box::new(move |state| {
                    observer_handle.set_trading_state_observed(state);
                }))
                .expect("newly built RiskEngine must not already have a trading state observer"),
        );

        Self {
            kernel,
            runner: Some(runner),
            pending: PendingEvents::default(),
            config,
            handle,
            trading_state_observer_token,
            exec_manager,
            exec_clients,
            socket_registry,
            cache_database_factory: None,
            external_msgbus,
            stream_processors: Vec::new(),
            shutdown_deadline: None,
            #[cfg(feature = "plugin")]
            plugins: plugin::NodePlugins,
            _process_owner: process_owner,
        }
    }

    /// Creates a new [`LiveNodeBuilder`] for fluent configuration.
    ///
    /// # Errors
    ///
    /// Returns an error if the environment is invalid for live trading.
    pub fn builder(
        trader_id: TraderId,
        environment: Environment,
    ) -> anyhow::Result<LiveNodeBuilder> {
        LiveNodeBuilder::new(trader_id, environment)
    }

    /// Creates a new [`LiveNode`] directly from a kernel name and optional configuration.
    ///
    /// This is a convenience method for creating a live node with a pre-configured
    /// kernel configuration, bypassing the builder pattern. If no config is provided,
    /// a default configuration will be used.
    ///
    /// # Errors
    ///
    /// Returns an error if kernel construction fails or another live node exists or is being
    /// built in the process.
    pub fn build(name: String, config: Option<LiveNodeConfig>) -> anyhow::Result<Self> {
        let process_owner = Self::acquire_process()?;
        let config = config.unwrap_or_default();
        validate_live_environment(config.environment())?;

        config.validate_runtime_support()?;

        if config.event_store.is_some() {
            anyhow::bail!(
                "LiveNodeConfig.event_store is set but LiveNode::build cannot install a factory; \
                 use LiveNodeBuilder::with_event_store(...) instead"
            );
        }

        let handle = LiveNodeHandle::with_trading_state(config.risk_engine.initial_trading_state);
        let runner = AsyncRunner::new();
        runner.bind_senders_for_node(handle.clone());

        let kernel = NautilusKernel::new(name, config.clone())?;
        Self::register_configured_controller(&kernel, &config)?;

        let exec_manager = Self::create_exec_manager(&kernel, &config)?;

        let node = Self::from_parts(
            kernel,
            runner,
            config,
            handle,
            exec_manager,
            Vec::new(),
            SocketReconnectRegistry::default(),
            None,
            process_owner,
        );

        node.load_configured_plugins()?;

        log::info!("LiveNode built successfully with kernel config");

        Ok(node)
    }

    fn register_configured_controller(
        kernel: &NautilusKernel,
        config: &LiveNodeConfig,
    ) -> anyhow::Result<()> {
        let Some(controller) = config.controller.as_ref() else {
            return Ok(());
        };

        #[cfg(feature = "python")]
        {
            Trader::add_controller_from_importable_config(&kernel.trader, controller)?;
            Ok(())
        }

        #[cfg(not(feature = "python"))]
        {
            let _ = kernel;
            anyhow::bail!(
                "LiveNodeConfig.controller for importable controller '{}' requires the python feature",
                controller.controller_path
            );
        }
    }

    fn create_exec_manager(
        kernel: &NautilusKernel,
        config: &LiveNodeConfig,
    ) -> anyhow::Result<ExecutionManager> {
        let exec_manager_config =
            ExecutionManagerConfig::from(&config.exec_engine).with_trader_id(config.trader_id);

        let exec_manager = ExecutionManager::new(
            kernel.clock.clone(),
            kernel.cache.clone(),
            exec_manager_config,
        )?;

        Ok(exec_manager)
    }

    pub(crate) fn acquire_process() -> anyhow::Result<Rc<ProcessOwner>> {
        anyhow::ensure!(
            NODE_PROCESS_OWNED
                .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok(),
            "A LiveNode already exists or is being built in this process. Drop it before building another LiveNode"
        );
        Ok(Rc::new(ProcessOwner(())))
    }

    /// Loads and registers plug-ins declared on the node config.
    ///
    /// # Errors
    ///
    /// Returns an error if plug-ins are configured without host-side support.
    pub(crate) fn load_configured_plugins(&self) -> anyhow::Result<()> {
        if self.config.plugins.is_empty() {
            return Ok(());
        }

        anyhow::bail!(
            "LiveNodeConfig.plugins requires host-side plug-in support; nautilus-plugin is the guest SDK only"
        )
    }

    /// Loads and registers one plug-in instance.
    ///
    /// # Errors
    ///
    /// Returns an error if called. Dynamic plug-in hosting lives in the host-side integration.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "signature mirrors the host-enabled API"
    )]
    pub fn add_plugin(&mut self, config: PluginConfig) -> anyhow::Result<()> {
        #[cfg(feature = "plugin")]
        config.validate_runtime_support(self.config.plugins.len())?;
        #[cfg(not(feature = "plugin"))]
        let _ = config;

        anyhow::bail!(
            "LiveNode::add_plugin requires host-side plug-in support; nautilus-plugin is the guest SDK only"
        )
    }

    /// Returns a thread-safe handle to control this node.
    #[must_use]
    pub fn handle(&self) -> LiveNodeHandle {
        self.handle.clone()
    }

    /// Adds a callback for supported typed external messages.
    ///
    /// While the node's run loop services external ingress, processors run in registration order
    /// before normal inbound streaming filters for supported typed JSON or MessagePack payloads.
    /// Unsupported encodings do not reach processors. Rust callbacks receive the decoded
    /// concrete value as [`Any`], allowing them to downcast to the concrete payload type.
    ///
    /// Python callbacks receive the serialized payload shape with an added `payload_type` field.
    /// Native data replies use the shared response representation keyed by response kind.
    /// Callback exceptions are logged, stop remaining processors, and skip internal republishing.
    /// The Python wrapper returns an error if the node is no longer available for mutation.
    ///
    /// External egress is suppressed while processors run, so synchronous publications remain
    /// local. During data-client connection, streaming-registered `DataResponse` messages with a
    /// pending correlation handler bypass processors and can overtake messages buffered until
    /// normal dispatch starts.
    pub fn add_stream_processor<F>(&mut self, callback: F)
    where
        F: Fn(&dyn Any) + 'static,
    {
        self.add_stream_processor_with_mapping(move |message, _| {
            callback(message);
            Ok(())
        });
    }

    pub(crate) fn add_stream_processor_with_mapping<F>(&mut self, callback: F)
    where
        F: Fn(&dyn Any, &serde_json::Value) -> anyhow::Result<()> + 'static,
    {
        self.stream_processors
            .push(StreamProcessor(Box::new(callback)));
    }

    /// Starts the live node without entering a select loop.
    ///
    /// Connects clients, applies account events during execution connection, runs reconciliation,
    /// and starts the trader. The runner stays available for [`stop`](Self::stop).
    ///
    /// This method is a building block for tests and embedding. Use [`run`](Self::run) or
    /// [`run_with_mode`](Self::run_with_mode) to service channels between startup and shutdown.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - This thread has queued callback delivery selected at entry. The check runs before any
    ///   startup step, because this method runs no event loop to deliver the callbacks.
    /// - The node is already running.
    /// - Startup fails.
    pub async fn start(&mut self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !actor::callbacks_queued(),
            "Queued callback delivery is selected but LiveNode::start() does not run an event loop to deliver callbacks; use LiveNode::run()"
        );

        if self.state().is_running() {
            anyhow::bail!("Already running");
        }

        if self.external_msgbus.is_some() {
            log::warn!(
                "External message bus ingress is configured but LiveNode::start() does not service it; use LiveNode::run()"
            );
        }

        self.prepare_cache().await?;
        let signal = std::future::pending();
        tokio::pin!(signal);
        self.start_node(signal.as_mut(), None).await
    }

    /// Stop the live node.
    ///
    /// This method stops the trader, waits for the configured grace period to allow
    /// residual events to be processed, then finalizes the shutdown sequence.
    ///
    /// # Errors
    ///
    /// Returns an error if shutdown fails or retained submissions remain unresolved at the end
    /// of `delay_post_stop`. Teardown still completes; subsequent events cannot clear this result.
    pub async fn stop(&mut self) -> anyhow::Result<()> {
        if !self.state().is_running() {
            anyhow::bail!("Not running");
        }

        self.handle.set_shutting_down();
        self.sync_trading_state();

        #[cfg(feature = "plugin")]
        let controller_stop_result = self.plugins.stop_controllers();
        #[cfg(not(feature = "plugin"))]
        let controller_stop_result: anyhow::Result<()> = Ok(());

        let shutdown = self.kernel.begin_trader_shutdown();
        let deadline = self.post_stop_deadline();
        let residual_events = self.process_runner_until(deadline).await;
        if residual_events > 0 {
            log::debug!("Processed {residual_events} residual events during shutdown");
        }

        let errors = self.finish_trader_shutdown(None, shutdown);
        let stop_result = self.finalize_stop(errors).await;

        if actor::callback_failure().is_none() {
            self.drain_runner_pending();
        }

        let stop_result = Self::shutdown_result(drain_callback_batch().map(|_| ()), stop_result);
        match (controller_stop_result, stop_result) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(controller_err), Ok(())) => Err(controller_err),
            (Ok(()), Err(stop_err)) => Err(stop_err),
            (Err(controller_err), Err(stop_err)) => {
                log::error!("Error stopping plug-in controllers: {controller_err}");
                Err(stop_err)
            }
        }
    }

    /// Disposes the live node kernel and releases resources.
    ///
    /// Discards any retained runner messages and attempts callback cleanup. Logs latched callback
    /// failures and cleanup rejection; externally retained work can prevent clearing.
    pub fn dispose(&mut self) {
        let _ = self.try_dispose();
    }

    /// Disposes the live node and returns any kernel disposal error after cleanup.
    ///
    /// Call [`Self::stop`] on a running node before disposal to process residual trading events
    /// and disconnect clients.
    ///
    /// # Errors
    ///
    /// Returns an error if [`NautilusKernel::try_dispose`] fails.
    pub fn try_dispose(&mut self) -> anyhow::Result<()> {
        self.close_external_ingress();

        if let Some(token) = self.trading_state_observer_token.take() {
            self.kernel
                .risk_engine
                .borrow_mut()
                .clear_trading_state_observer(token);
        }

        self.handle.set_stopped();
        let dispose_result = self.kernel.try_dispose();
        drop(self.runner.take());
        self.pending = PendingEvents::default();

        if let Some(e) = actor::callback_failure() {
            log::error!("Callback dispatch failed before disposal cleanup: {e}");
        }

        if let Err(e) = actor::clear_callbacks() {
            log::error!("Failed to clear callback dispatch during disposal: {e}");
        }

        dispose_result
    }

    async fn process_runner_until(&mut self, deadline: dst::time::Instant) -> usize {
        let Some(mut runner) = self.runner.take() else {
            dst::time::sleep_until(deadline).await;
            return 0;
        };

        runner.bind_senders_for_node(self.handle.clone());
        let mut deferred_exec_events = std::mem::take(&mut self.pending.exec_evts);
        let mut processed = 0;

        loop {
            self.sync_trading_state();

            let Ok(pending) = drain_callbacks().await else {
                break;
            };

            tokio::select! {
                biased;

                () = wait_for_shutdown_deadline(deadline) => break,
                () = std::future::ready(()), if pending => {},
                event = runner.recv(|| deferred_exec_events.pop_front()) => {
                    let Some(event) = event else {
                        dst::time::sleep_until(deadline).await;
                        break;
                    };

                    self.process_runner_event(event);
                    processed += 1;
                }
            }
        }

        self.sync_trading_state();
        self.runner = Some(runner);
        self.pending.exec_evts = deferred_exec_events;
        processed
    }

    fn drain_runner_pending(&mut self) -> usize {
        let Some(mut runner) = self.runner.take() else {
            return 0;
        };

        let deferred_exec_events = std::mem::take(&mut self.pending.exec_evts);
        let metrics = self.handle.metrics.clone();

        let processed = runner.poll_pending(&metrics, deferred_exec_events.into_iter(), |event| {
            self.process_runner_event(event);
        });

        self.runner = Some(runner);
        processed
    }

    fn process_runner_event(&mut self, event: PendingRunnerEvent) {
        match event {
            PendingRunnerEvent::TimeEvent(message) => {
                let _ = AsyncRunner::handle_time_event(message);
            }
            PendingRunnerEvent::SystemEvent(event) => {
                event.dispatch(|event| self.process_system_event(event));
            }
            PendingRunnerEvent::SystemCommand(command) => {
                command.dispatch(|command| self.process_system_command(command));
            }
            PendingRunnerEvent::ExecEvent(event) => {
                event.dispatch(|event| self.process_exec_event(event));
            }
            PendingRunnerEvent::ExecCommand(command) => self.process_exec_command(command),
            PendingRunnerEvent::DataEvent(event) => AsyncRunner::dispatch_data_event(event),
            PendingRunnerEvent::DataCommand(command) => AsyncRunner::handle_data_command(command),
        }
    }

    fn process_system_events(&self, events: Vec<DispatchMessage<SystemEvent>>) {
        for event in events {
            event.dispatch(|event| self.process_system_event(event));
        }
    }

    fn process_system_commands(&self, commands: Vec<DispatchMessage<SystemCommand>>) {
        for command in commands {
            command.dispatch(|command| self.process_system_command(command));
        }
    }

    fn process_system_command(&self, command: SystemCommand) {
        match command {
            SystemCommand::ReconnectSocket(command) => {
                self.process_socket_reconnect(command);
            }
        }
    }

    fn process_socket_reconnect(&self, command: ReconnectSocket) {
        let outcome = if command.trader_id == self.config.trader_id {
            Self::request_socket_reconnect(
                self.socket_registry
                    .get(command.client_id, command.endpoint),
            )
        } else {
            SocketReconnectDispatchOutcome::InvalidTrader
        };

        if outcome == SocketReconnectDispatchOutcome::Accepted {
            log::info!(
                "Requested socket reconnect for client {} endpoint {}",
                command.client_id,
                command.endpoint
            );
        } else {
            log::warn!(
                "Rejected socket reconnect request for client {} endpoint {}: {outcome:?}",
                command.client_id,
                command.endpoint
            );
        }
    }

    fn request_socket_reconnect(lookup: SocketReconnectLookup) -> SocketReconnectDispatchOutcome {
        match lookup {
            SocketReconnectLookup::Handle(handle) => match handle.request_reconnect() {
                ReconnectRequestOutcome::Accepted => SocketReconnectDispatchOutcome::Accepted,
                ReconnectRequestOutcome::AlreadyReconnecting => {
                    SocketReconnectDispatchOutcome::AlreadyReconnecting
                }
                ReconnectRequestOutcome::Disconnected => {
                    SocketReconnectDispatchOutcome::Disconnected
                }
                ReconnectRequestOutcome::Closed => SocketReconnectDispatchOutcome::Closed,
                ReconnectRequestOutcome::Unsupported => SocketReconnectDispatchOutcome::Unsupported,
            },
            SocketReconnectLookup::ClientNotFound => SocketReconnectDispatchOutcome::UnknownClient,
            SocketReconnectLookup::Unsupported => SocketReconnectDispatchOutcome::Unsupported,
            SocketReconnectLookup::EndpointNotFound => {
                SocketReconnectDispatchOutcome::UnknownEndpoint
            }
            SocketReconnectLookup::AmbiguousEndpoint => {
                SocketReconnectDispatchOutcome::AmbiguousEndpoint
            }
        }
    }

    fn process_system_event(&self, event: SystemEvent) {
        match event {
            SystemEvent::SocketState(change) => self.publish_socket_state_change(change),
        }
    }

    fn publish_socket_state_change(&self, change: SocketStateChange) {
        let timestamp = self.kernel.generate_timestamp_ns();

        let event = SocketStateChanged::new(
            self.config.trader_id,
            change.client_id,
            change.venue,
            change.endpoint,
            change.state,
            UUID4::new(),
            timestamp,
            timestamp,
        );

        msgbus::publish_any(
            MessagingSwitchboard::socket_state_changed_topic(
                event.client_id,
                event.endpoint.as_str(),
            ),
            event.as_any(),
        );
    }

    /// Awaits engine clients to connect with timeout.
    ///
    /// Returns the final connection wait status.
    async fn await_engines_connected(
        &mut self,
        deadline: dst::time::Instant,
        integrated: bool,
    ) -> EngineConnectionStatus {
        log::info!(
            "Awaiting engine connections ({:?} timeout)...",
            self.config.timeout_connection
        );

        let interval = Duration::from_millis(100);

        loop {
            if self.handle.should_stop() {
                log::warn!("Stop signal received, aborting connection wait");
                return EngineConnectionStatus::StopRequested;
            }

            if self.kernel.is_shutdown_requested() {
                log::warn!("Shutdown signal received, aborting connection wait");
                return EngineConnectionStatus::ShutdownRequested;
            }

            if self.kernel.check_engines_connected() {
                log::info!("All engine clients connected");
                return EngineConnectionStatus::Connected;
            }

            let now = dst::time::Instant::now();
            if now >= deadline {
                break;
            }

            let mut receivers = RunnerReceivers::for_startup(&mut self.runner, &self.handle);
            drive_with_event_buffering(
                dst::time::sleep(interval.min(deadline - now)),
                &mut self.pending,
                &mut receivers,
                integrated,
            )
            .await;
        }

        self.log_connection_status();
        EngineConnectionStatus::TimedOut
    }

    /// Awaits engine clients to disconnect with timeout.
    ///
    /// Returns an error with client status on timeout.
    async fn await_engines_disconnected(&self, deadline: dst::time::Instant) -> anyhow::Result<()> {
        log::info!(
            "Awaiting engine disconnections ({:?} timeout)...",
            self.config.timeout_disconnection
        );

        let timeout = self.config.timeout_disconnection;
        let interval = Duration::from_millis(100);

        loop {
            if self.kernel.check_engines_disconnected() {
                log::info!("All engine clients disconnected");
                return Ok(());
            }

            let now = dst::time::Instant::now();
            if now >= deadline {
                break;
            }

            dst::time::sleep(interval.min(deadline - now)).await;
        }

        log::error!(
            "Timed out ({:?}) waiting for engines to disconnect\n\
             DataEngine.check_disconnected() == {}\n\
             ExecEngine.check_disconnected() == {}",
            timeout,
            self.kernel.data_engine().check_disconnected(),
            self.kernel.exec_engine().borrow().check_disconnected(),
        );
        anyhow::bail!("disconnect readiness timeout while waiting for engine disconnections")
    }

    fn log_connection_status(&self) {
        let data_status = self.kernel.data_client_connection_status();
        let exec_status = self.kernel.exec_client_connection_status();

        let mut rows: Vec<ClientStatus> = Vec::new();
        for (client_id, connected) in data_status {
            rows.push(ClientStatus {
                client: client_id.to_string(),
                client_type: "Data",
                connected,
            });
        }

        for (client_id, connected) in exec_status {
            rows.push(ClientStatus {
                client: client_id.to_string(),
                client_type: "Execution",
                connected,
            });
        }

        let table = render_client_statuses(rows);

        log::warn!(
            "Timed out ({:?}) waiting for engines to connect\n\n{table}\n\n\
             DataEngine.check_connected() == {}\n\
             ExecEngine.check_connected() == {}",
            self.config.timeout_connection,
            self.kernel.data_engine().check_connected(),
            self.kernel.exec_engine().borrow().check_connected(),
        );
    }

    /// Performs startup reconciliation to align internal state with venue state.
    ///
    /// This method queries each execution client for mass status (orders, fills, positions)
    /// and reconciles any discrepancies with the local cache state.
    ///
    /// # Errors
    ///
    /// Returns an error if reconciliation fails or times out, or if a callback dispatch failure
    /// is latched before a mass status request or when reconciliation ends.
    async fn perform_startup_reconciliation(&mut self) -> anyhow::Result<()> {
        if !self.config.exec_engine.reconciliation {
            log::info!("Startup reconciliation disabled");
            self.kernel
                .portfolio
                .borrow_mut()
                .initialize_wallet_orders()?;
            return Self::check_startup_callbacks();
        }

        log_info!(
            "Starting execution state reconciliation...",
            color = LogColor::Blue
        );

        let lookback_mins = self
            .config
            .exec_engine
            .reconciliation_lookback_mins
            .map(u64::from);
        let instrument_ids: Vec<_> = self
            .exec_manager
            .config()
            .reconciliation_instrument_ids
            .iter()
            .copied()
            .collect();

        let timeout = self.config.timeout_reconciliation;
        let start = dst::time::Instant::now();
        let client_ids = self.kernel.exec_engine.borrow().client_ids();
        for client_id in client_ids {
            Self::check_startup_callbacks()?;

            let elapsed = start.elapsed();
            if elapsed >= timeout {
                anyhow::bail!("Startup reconciliation timeout reached");
            }

            let remaining = timeout
                .checked_sub(elapsed)
                .expect("elapsed checked against reconciliation timeout");

            log_info!(
                "Requesting mass status from {}...",
                client_id,
                color = LogColor::Blue
            );

            let client = self
                .exec_clients
                .iter()
                .find(|client| client.client_id() == client_id)
                .ok_or_else(|| anyhow::anyhow!("Execution client {client_id} has no live handle"))?
                .clone();
            let client = Box::new(client);
            let client = ExecutionClientAdapter::new(client);

            let mass_status_query =
                client.generate_startup_mass_status(lookback_mins, &instrument_ids);

            let mass_status_result = dst::time::timeout(remaining, mass_status_query)
            .await
            .map_err(|_| {
                anyhow::anyhow!(
                    "Startup reconciliation timeout reached while requesting mass status from {client_id}"
                )
            })?;

            match mass_status_result {
                Ok(Some(mass_status)) => {
                    self.reconcile_startup_mass_status(client_id, &mass_status)?;
                }
                Ok(None) => {
                    log::warn!(
                        "No mass status available from {client_id} \
                         (likely adapter error when generating reports)"
                    );
                }
                Err(e) => {
                    return Err(e).context(format!("Failed to get mass status from {client_id}"));
                }
            }
        }

        self.kernel.portfolio.borrow_mut().initialize_orders();
        self.kernel.portfolio.borrow_mut().initialize_positions();
        self.kernel
            .portfolio
            .borrow_mut()
            .initialize_wallet_orders()?;

        let elapsed_secs = start.elapsed().as_secs_f64();
        log_info!(
            "Startup reconciliation completed in {:.2}s",
            elapsed_secs,
            color = LogColor::Blue
        );

        Self::check_startup_callbacks()
    }

    // A callback failure latched during startup must stop startup before the trader starts
    fn check_startup_callbacks() -> anyhow::Result<()> {
        match actor::callback_failure() {
            Some(e) => Err(e.into()),
            None => Ok(()),
        }
    }

    fn reconcile_startup_mass_status(
        &mut self,
        client_id: ClientId,
        mass_status: &ExecutionMassStatus,
    ) -> anyhow::Result<()> {
        log_info!(
            "Reconciling ExecutionMassStatus for {}",
            client_id,
            color = LogColor::Blue
        );

        // Callbacks admitted before this mass status must not run inside its corrections
        while drain_callback_batch()? {}

        let result = self
            .exec_manager
            .try_reconcile_execution_mass_status(mass_status, &self.kernel.exec_engine)?;

        anyhow::ensure!(
            self.kernel
                .exec_engine
                .borrow()
                .get_client(&client_id)
                .is_some(),
            "Execution client {client_id} disappeared during startup reconciliation",
        );

        anyhow::ensure!(
            result.unresolved_positions.is_empty(),
            "Unresolved positions during startup reconciliation for {client_id}: {}",
            result.unresolved_positions.join("; "),
        );

        if result.events.is_empty() {
            log_info!(
                "Reconciliation for {} succeeded",
                client_id,
                color = LogColor::Blue
            );
        } else {
            log::info!(
                color = LogColor::Blue as u8;
                "Reconciliation for {} processed {} events",
                client_id,
                result.events.len()
            );
        }

        // Register external orders with execution clients for tracking
        if !result.external_orders.is_empty() {
            let exec_engine = self.kernel.exec_engine.borrow();

            let source_client = exec_engine.get_client(&client_id).ok_or_else(|| {
                anyhow::anyhow!(
                    "Execution client {client_id} disappeared during startup reconciliation"
                )
            })?;

            for external in result.external_orders {
                source_client.register_external_order(
                    external.client_order_id,
                    external.venue_order_id,
                    external.instrument_id,
                    external.strategy_id,
                    external.ts_init,
                );
            }
        }

        Ok(())
    }

    /// Run the live node with automatic shutdown handling.
    ///
    /// This method starts the node, runs indefinitely, and handles graceful shutdown
    /// on interrupt signals.
    ///
    /// # Thread Safety
    ///
    /// The event loop runs directly on the current thread (not spawned) because the
    /// msgbus uses thread-local storage. Endpoints registered by the kernel are only
    /// accessible from the same thread.
    ///
    /// # Shutdown Sequence
    ///
    /// 1. Signal received (SIGINT, SIGTERM, or handle stop).
    /// 2. Trader components stopped (triggers order cancellations, etc.).
    /// 3. Event loop continues processing residual events for the configured grace period.
    /// 4. Kernel finalized, clients disconnected, remaining events drained.
    ///
    /// # Errors
    ///
    /// Returns an error if the node fails to start, encounters a runtime error, or shuts down
    /// with retained submissions unresolved at the end of `delay_post_stop`.
    pub async fn run(&mut self) -> anyhow::Result<()> {
        self.run_with_mode(NodeRunMode::Owned).await
    }

    /// Run the live node under the given mode.
    ///
    /// [`NodeRunMode::Hosted`] leaves signal handling to the host application. Every other
    /// responsibility, including maintenance, reconciliation, external ingress, and the shutdown
    /// sequence, is identical across modes so that hosted and owned nodes cannot diverge.
    ///
    /// # Errors
    ///
    /// Returns an error if the node fails to start, encounters a runtime error, or shuts down
    /// with retained submissions unresolved at the end of `delay_post_stop`.
    pub async fn run_with_mode(&mut self, mode: NodeRunMode) -> anyhow::Result<()> {
        if self.state().is_running() {
            anyhow::bail!("Already running");
        }

        if !self.has_runner() {
            anyhow::bail!("Runner already consumed - run() called twice");
        }

        // Replay returns to the caller without running a signal-handling event loop
        let owns_signals = mode.owns_signals() && !self.kernel.is_event_store_replay_configured();
        let stop_signal = wait_for_stop_signal(owns_signals, self.handle.clone());
        let _delivery = QueuedCallbackScope::enter();
        self.run_loop(stop_signal, owns_signals).await
    }

    async fn run_loop(
        &mut self,
        stop_signal: impl Future<Output = ()>,
        owns_signals: bool,
    ) -> anyhow::Result<()> {
        tokio::pin!(stop_signal);

        let mut ingress = StartupIngress::default();

        let runner = {
            let mut startup = RunStartupGuard {
                node: self,
                preparing_cache: true,
            };

            let cache_result = complete_before_signal(stop_signal.as_mut(), async {
                let result = startup.node.prepare_cache().await;

                if owns_signals {
                    // Give an already-queued signal a chance to wake the node after synchronous cache work
                    dst::task::yield_now().await;
                }

                result
            })
            .await;

            match cache_result {
                Some(result) => result?,
                None => return startup.node.abort_before_run_startup().await,
            }

            startup.preparing_cache = false;
            startup
                .node
                .start_node(stop_signal.as_mut(), Some(&mut ingress))
                .await?;
            startup
                .node
                .runner
                .take()
                .context("Runner already consumed")?
        };

        if !self.is_running() || self.kernel.is_event_store_replay() {
            return Ok(());
        }

        let mut channels = runner.take_channels();
        let metrics = self.handle.metrics.clone();
        let mut receivers = RunnerReceivers::new(&mut channels, &metrics);
        log::info!("Event loop starting");
        self.run_until_shutdown(
            stop_signal.as_mut(),
            &mut receivers,
            ingress.receiver,
            ingress.pending,
        )
        .await
    }

    async fn start_node(
        &mut self,
        mut stop_signal: Pin<&mut impl Future<Output = ()>>,
        mut ingress: Option<&mut StartupIngress>,
    ) -> anyhow::Result<()> {
        let runner = self.runner.as_ref().context("Runner already consumed")?;
        runner.bind_senders_for_node(self.handle.clone());
        self.handle.set_starting();
        self.kernel.reset_shutdown_flag();
        self.kernel.start_async().await;

        if self.kernel.is_event_store_replay() {
            log::info!(
                "Event-store replay loaded; skipping live client connection and reconciliation"
            );
            self.sync_trading_state();
            return self.finish_startup_replay().await;
        }

        if self.kernel.is_event_store_replay_configured() {
            return self
                .abort_startup("Event-store replay did not start", Ok(()))
                .await;
        }

        let integrated = ingress.is_some();

        if let Err(e) = self.prepare_startup_ingress(ingress.as_deref_mut()) {
            return self
                .abort_live_startup(
                    "External message bus ingress failed to start",
                    Err(e),
                    integrated,
                )
                .await;
        }

        let Some(data_result) = complete_before_signal(
            stop_signal.as_mut(),
            self.connect_data_phase(ingress.as_deref_mut()),
        )
        .await
        else {
            return self.abort_interrupted_startup(ingress).await;
        };

        self.finish_external_ingress_connection(ingress.as_deref());

        let deadline = match data_result {
            Ok(deadline) => deadline,
            Err(e) => {
                if integrated {
                    let mut receivers =
                        RunnerReceivers::for_startup(&mut self.runner, &self.handle);
                    flush_all_pending(&mut self.pending, &mut receivers, || {
                        Self::sync_trading_state_into(&self.handle, &self.kernel.risk_engine);
                    });
                }

                return self
                    .abort_live_startup("Data client connection failed", Err(e), integrated)
                    .await;
            }
        };

        let runner = self
            .runner
            .as_mut()
            .expect("runner retained during startup");
        let receivers = RunnerReceivers::new(runner.channels_mut(), &self.handle.metrics);
        flush_pending_data(&mut self.pending, receivers.data_evt, receivers.data_cmd);

        let standalone_system = (!integrated).then(|| {
            (
                runner.drain_pending_system_events(),
                runner.drain_pending_system_commands(),
            )
        });

        let Some(exec_result) = complete_before_signal(
            stop_signal.as_mut(),
            self.connect_exec_phase(deadline, integrated),
        )
        .await
        else {
            return self.abort_interrupted_startup(ingress).await;
        };

        self.flush_startup_events(
            integrated,
            matches!(exec_result, Ok(EngineConnectionStatus::Connected)),
        );

        let status = match exec_result {
            Ok(EngineConnectionStatus::TimedOut) => {
                return self
                    .abort_live_startup(
                        "Engine readiness timed out",
                        Err(anyhow::anyhow!(
                            "readiness timeout while waiting for engine connections"
                        )),
                        integrated,
                    )
                    .await;
            }
            Ok(status) => status,
            Err(e) => {
                return self
                    .abort_live_startup("Execution client connection failed", Err(e), integrated)
                    .await;
            }
        };

        if let Some(reason) = status
            .abort_reason()
            .or_else(|| self.startup_abort_reason())
        {
            self.abort_startup(reason, Ok(())).await?;

            if integrated {
                self.drain_aborted_startup();
            }

            return Ok(());
        }

        let Some(result) =
            complete_before_signal(stop_signal.as_mut(), self.perform_startup_reconciliation())
                .await
        else {
            return self.abort_interrupted_startup(ingress).await;
        };

        if let Err(e) = result {
            return self
                .abort_live_startup("Startup reconciliation failed", Err(e), integrated)
                .await;
        }

        if let Some(reason) = self.startup_abort_reason() {
            return self.abort_live_startup(reason, Ok(()), integrated).await;
        }

        // Apply pending trading state before strategies can submit in on_start
        self.sync_trading_state();

        if let Err(e) = Self::check_startup_callbacks() {
            return self
                .abort_live_startup(
                    "Callback dispatch failed during startup",
                    Err(e),
                    integrated,
                )
                .await;
        }

        if let Some(reason) = self.startup_abort_reason() {
            return self.abort_live_startup(reason, Ok(()), integrated).await;
        }

        self.start_trader_and_controllers(integrated).await?;

        let (events, commands) = standalone_system.unwrap_or_else(|| {
            (
                self.pending.take_system_events(),
                self.pending.take_system_commands(),
            )
        });

        debug_assert!(!integrated || self.pending.is_empty());
        self.process_system_events(events);
        self.process_system_commands(commands);
        self.sync_trading_state();
        self.finish_startup_trader(integrated).await
    }

    fn flush_startup_events(&mut self, integrated: bool, connected: bool) {
        let runner = self
            .runner
            .as_mut()
            .expect("runner retained during startup");
        let mut receivers = RunnerReceivers::new(runner.channels_mut(), &self.handle.metrics);
        if integrated {
            buffer_time_and_execution(&mut self.pending, &mut receivers);
            buffer_system(&mut self.pending, &mut receivers);
            runner.flush_pending_data_once();
            self.pending.drain(
                |event| {
                    self.exec_manager
                        .dispatch_exec_event(event, &self.kernel.exec_engine);
                },
                || Self::sync_trading_state_into(&self.handle, &self.kernel.risk_engine),
            );
        } else {
            buffer_execution_events(&mut self.pending, &mut receivers, false);

            if connected {
                runner.flush_pending_data_once();
            } else if !receivers.data_evt.is_empty() {
                // Retain the snapshot for retry until queued instruments reach the cache
                return;
            }

            self.drain_standalone_execution();
        }
    }

    fn drain_standalone_execution(&mut self) {
        for event in std::mem::take(&mut self.pending.exec_evts) {
            let rooted = event.is_rooted();
            event.dispatch(|event| match event {
                ExecutionEvent::Data(_) => self.pending.defer_exec_event(event, rooted),
                // The engine publishes raw startup reports before deduplicating fills
                ExecutionEvent::Report(ExecutionReport::Fill(_)) => {
                    self.exec_manager
                        .dispatch_exec_event(event, &self.kernel.exec_engine);
                }
                event => self.process_exec_event(event),
            });
        }
    }

    fn drain_startup_channels(&mut self) -> Result<(), actor::CallbackDispatchError> {
        let mut receivers = RunnerReceivers::for_startup(&mut self.runner, &self.handle);
        Self::drain_receivers(
            &mut receivers,
            self.pending.exec_evts.drain(..),
            |event| {
                self.exec_manager
                    .dispatch_exec_event(event, &self.kernel.exec_engine);
            },
            || {
                while drain_callback_batch()? {}
                Ok(())
            },
        )
    }

    async fn run_until_shutdown(
        &mut self,
        mut stop_signal: Pin<&mut impl Future<Output = ()>>,
        receivers: &mut RunnerReceivers<'_>,
        mut external_msgbus_rx: Option<tokio::sync::mpsc::Receiver<BusMessage>>,
        mut pending_external: VecDeque<BusMessage>,
    ) -> anyhow::Result<()> {
        let metrics = receivers.metrics;
        let exec_config = &self.config.exec_engine;
        let inflight_interval =
            Duration::from_millis(u64::from(exec_config.inflight_check_interval_ms));

        let open_interval = check_interval_from_secs(exec_config.open_check_interval_secs);
        let position_interval = check_interval_from_secs(exec_config.position_check_interval_secs);

        let has_clients = !self
            .kernel
            .exec_engine
            .borrow()
            .get_all_clients()
            .is_empty();
        let recon_min_interval = [inflight_interval, open_interval, position_interval]
            .into_iter()
            .filter(|interval| !interval.is_zero())
            .min()
            .filter(|_| has_clients);

        // `reconciliation_startup_delay_secs` is a post-reconciliation grace period:
        // startup reconciliation has already completed above, and this delay offsets
        // the first periodic tick to let the system stabilize before continuous checks
        // begin.
        let startup_delay = if exec_config.reconciliation {
            Duration::from_secs_f64(exec_config.reconciliation_startup_delay_secs)
        } else {
            Duration::ZERO
        };

        let recon_start = dst::time::Instant::now() + startup_delay;

        let mut last_inflight_check = dst::time::Instant::now();
        let mut last_open_check = last_inflight_check;
        let mut last_position_check = last_inflight_check;

        // Per-task `(interval, next_fire)` schedules dispatched by the
        // shared `maintenance_timer` below. See module docs for rationale.
        let far_future = Duration::from_hours(24 * 365 * 100);
        let make_schedule = |opt_dur: Option<Duration>| -> (Duration, dst::time::Instant) {
            let dur = opt_dur.unwrap_or(far_future);
            (dur, recon_start + dur)
        };

        let make_purge_schedule = |minutes: Option<u32>| {
            let interval = minutes
                .filter(|&m| m > 0)
                .map(|m| Duration::from_mins(u64::from(m)));
            make_schedule(interval)
        };

        let (recon_interval, mut recon_next) = make_schedule(recon_min_interval);

        let (purge_orders_interval, mut purge_orders_next) =
            make_purge_schedule(exec_config.purge_closed_orders_interval_mins);
        let (purge_positions_interval, mut purge_positions_next) =
            make_purge_schedule(exec_config.purge_closed_positions_interval_mins);
        let (purge_account_interval, mut purge_account_next) =
            make_purge_schedule(exec_config.purge_account_events_interval_mins);

        let (own_books_interval, mut own_books_next) = make_schedule(
            exec_config
                .own_books_audit_interval_secs
                .filter(|&s| s > 0.0)
                .map(Duration::from_secs_f64),
        );

        let (prune_fills_interval, mut prune_fills_next) =
            make_schedule(Some(Duration::from_mins(1)));

        let mut maintenance_timer = dst::time::interval(Duration::from_millis(100));
        maintenance_timer.set_missed_tick_behavior(dst::time::MissedTickBehavior::Skip);

        // Stop-check timer is not subject to the reconciliation startup delay,
        // so shutdown signals remain responsive from the moment the node reaches
        // `Running`. Set `MissedTickBehavior::Skip` so backlog ticks do not fire
        // a burst after the select arm was suspended by other branches.
        let mut stop_check_timer = dst::time::interval(Duration::from_millis(100));
        stop_check_timer.set_missed_tick_behavior(dst::time::MissedTickBehavior::Skip);

        // Running phase: runs until shutdown deadline expires
        let mut residual_events = 0_usize;
        let mut order_report_task = None;
        let mut position_report_task: Option<PositionReportTask> = None;

        let metrics_start = dst::time::Instant::now();
        metrics.reset();
        let mut queue_monitor = self
            .config
            .queue_monitor
            .as_ref()
            .map(|config| QueueMonitor::new(config, metrics.snapshot()));
        let mut dispatches_since_yield = 0_usize;
        let mut skip_time = false;
        let mut skip_data = false;

        let errors = MarketExitStopErrors::enter();
        let mut shutdown = None;

        let dispatch_result = loop {
            let callbacks_pending = match drain_runner_callbacks(metrics, metrics_start).await {
                Ok(pending) => pending,
                Err(e) => {
                    if self.state() == NodeState::Running {
                        shutdown = Some(self.initiate_shutdown());
                    }

                    log::warn!(
                        "Skipping residual events and final buffered dispatch after callback failure"
                    );

                    break Err(e);
                }
            };

            if self.state() == NodeState::Running && !self.kernel.trader.borrow().is_running() {
                log::warn!(
                    "Trader left RUNNING state ({}), initiating shutdown",
                    self.kernel.trader.borrow().state()
                );
                shutdown = Some(self.initiate_shutdown());
            }

            let shutdown_deadline = self.shutdown_deadline;
            let is_shutting_down = self.state() == NodeState::ShuttingDown;
            let is_running = self.state() == NodeState::Running;
            let commands_empty = receivers.data_cmd.is_empty();
            let poll_time = !skip_time || (receivers.data_evt.is_empty() && commands_empty);
            let poll_data = !skip_data || commands_empty;

            tokio::select! {
                biased;

                () = &mut stop_signal, if is_running => {
                    shutdown = Some(self.initiate_shutdown());
                }
                _ = stop_check_timer.tick(), if is_running || is_shutting_down => {
                    self.sync_trading_state();
                    if is_running {
                        if self.handle.should_stop() {
                            log::info!("Received stop signal from handle");
                            shutdown = Some(self.initiate_shutdown());
                        } else if self.kernel.is_shutdown_requested() {
                            log::info!("Received ShutdownSystem command, shutting down");
                            shutdown = Some(self.initiate_shutdown());
                        }
                    }
                }
                () = async {
                    match shutdown_deadline {
                        Some(deadline) => wait_for_shutdown_deadline(deadline).await,
                        None => std::future::pending::<()>().await,
                    }
                }, if self.state() == NodeState::ShuttingDown => {
                    break Ok(());
                }
                () = std::future::ready(()), if matches!(
                    order_report_task,
                    Some(OrderReportTask::Pending { exec_events_remaining: 0, .. })
                ) => {
                    let maintenance_start = dst::time::Instant::now();

                    if let Some(OrderReportTask::Pending { result, .. }) = order_report_task.take() {
                        order_report_task = self.apply_order_report_result(result, is_shutting_down);
                    }
                    record_runner_maintenance(metrics, maintenance_start, metrics_start);
                }
                (result, maintenance_start) = OrderReportTask::collect(
                    &mut order_report_task,
                    self.config.timeout_reconciliation,
                ), if matches!(
                    order_report_task,
                    Some(OrderReportTask::Open(_) | OrderReportTask::Targeted(_))
                ) => {
                    // Include execution events emitted by report continuations in the prefix
                    order_report_task = result.map(|result| OrderReportTask::Pending {
                        result,
                        exec_events_remaining: receivers.exec_evt.len(),
                    });
                    record_runner_maintenance(metrics, maintenance_start, metrics_start);
                }
                result = async {
                    match position_report_task.as_mut() {
                        Some(task) => task.future.as_mut().await,
                        None => std::future::pending::<ReportTaskOutcome<PositionReportTaskResult>>().await,
                    }
                }, if position_report_task.is_some() => {
                    let maintenance_start = dst::time::Instant::now();

                    drop(position_report_task.take());

                    match result {
                        ReportTaskOutcome::Completed(PositionReportTaskResult::Positions(result)) => {
                            if !is_shutting_down {
                                let result = result.finish();
                                position_report_task = self.handle_position_report_result(result);
                            }
                        }
                        ReportTaskOutcome::Completed(PositionReportTaskResult::Fills { position_result, collection }) => {
                            let reports = collection.finish();
                            self.handle_position_fill_report_result(PositionFillReportResult {
                                position_result,
                                reports,
                            });
                        }
                        ReportTaskOutcome::TimedOut => {
                            log::warn!(
                                "Position report collection expired after {:?}",
                                self.config.timeout_reconciliation,
                            );
                        }
                    }
                    record_runner_maintenance(metrics, maintenance_start, metrics_start);
                }

                // Maintenance dispatcher (before event processing to avoid
                // starvation). See module docs for design rationale.
                _ = maintenance_timer.tick(), if is_running => {
                    let maintenance_start = dst::time::Instant::now();
                    metrics.publish_queue_depths(receivers.queue_depths(), metrics_start.elapsed());

                    if let Some(queue_monitor) = queue_monitor.as_mut() {
                        let transitions = queue_monitor.evaluate(metrics.snapshot());
                        self.publish_queue_state_transitions(&transitions);
                    }

                    let mut now = dst::time::Instant::now();

                    if recon_min_interval.is_some() && now >= recon_next {
                        let recon_intervals = ReconciliationCheckIntervals {
                            inflight: inflight_interval,
                            open: open_interval,
                            position: position_interval,
                        };
                        let mut recon_state = ReconciliationCheckState {
                            last_inflight_check: &mut last_inflight_check,
                            last_open_check: &mut last_open_check,
                            last_position_check: &mut last_position_check,
                            order_report_task: &mut order_report_task,
                            position_report_task: &mut position_report_task,
                        };

                        self.run_reconciliation_checks(
                            now,
                            recon_intervals,
                            &mut recon_state,
                        );

                        now = dst::time::Instant::now();
                        recon_next = now + recon_interval;
                    }

                    if now >= purge_orders_next {
                        self.exec_manager.purge_closed_orders();
                        purge_orders_next = now + purge_orders_interval;
                    }

                    if now >= purge_positions_next {
                        self.exec_manager.purge_closed_positions();
                        purge_positions_next = now + purge_positions_interval;
                    }

                    if now >= purge_account_next {
                        self.exec_manager.purge_account_events();
                        purge_account_next = now + purge_account_interval;
                    }

                    if now >= own_books_next {
                        self.kernel.cache().borrow_mut().audit_own_order_books();
                        own_books_next = now + own_books_interval;
                    }

                    if now >= prune_fills_next {
                        self.exec_manager.prune_recent_fills_cache(60.0);
                        self.exec_manager.prune_processed_fills();
                        self.exec_manager.prune_order_local_activity();
                        prune_fills_next = now + prune_fills_interval;
                    }

                    record_runner_maintenance(metrics, maintenance_start, metrics_start);
                }

                // Event processing branches. Exec commands and events are
                // ordered ahead of data events so a strategy action (cancel,
                // submit, etc.) is not delayed behind a market data backlog
                // when the biased select polls receivers each iteration.
                Some(handler) = receivers.time_evt.recv(), if poll_time => {
                    skip_time = true;
                    let dispatch_start = dst::time::Instant::now();
                    let dispatched = AsyncRunner::handle_time_event(handler);

                    if dispatched && is_shutting_down {
                        log::debug!("Residual time event");
                        residual_events += 1;
                    }

                    if dispatched {
                        record_runner_dispatch(
                            metrics,
                            SystemChannel::TimeEvents,
                            dispatch_start,
                            metrics_start,
                        );
                    }
                }
                Some(event) = receivers.system_evt.recv() => {
                    skip_time = false;

                    if is_shutting_down {
                        log::debug!("Residual system event: {event}");
                        residual_events += 1;
                    }
                    event.dispatch(|event| self.process_system_event(event));
                }
                Some(command) = receivers.system_cmd.recv() => {
                    skip_time = false;

                    if is_shutting_down {
                        log::debug!("Residual system command: {command}");
                        residual_events += 1;
                    }
                    command.dispatch(|command| self.process_system_command(command));
                }
                Some(evt) = receivers.exec_evt.recv() => {
                    skip_time = false;
                    let dispatch_start = dst::time::Instant::now();

                    if is_shutting_down {
                        log::debug!("Residual exec event: {evt}");
                        residual_events += 1;
                    }

                    evt.dispatch(|evt| self.process_exec_event(evt));
                    if let Some(OrderReportTask::Pending { exec_events_remaining, .. }) =
                        order_report_task.as_mut()
                    {
                        *exec_events_remaining -= 1;
                    }
                    record_runner_dispatch(
                        metrics,
                        SystemChannel::ExecEvents,
                        dispatch_start,
                        metrics_start,
                    );
                }
                Some(cmd) = receivers.exec_cmd.recv() => {
                    skip_time = false;
                    let dispatch_start = dst::time::Instant::now();

                    if is_shutting_down {
                        log::debug!("Residual exec command: {cmd}");
                        residual_events += 1;
                    }

                    self.process_exec_command(cmd);
                    record_runner_dispatch(
                        metrics,
                        SystemChannel::ExecCommands,
                        dispatch_start,
                        metrics_start,
                    );
                }
                message = recv_external_msgbus_message(&mut external_msgbus_rx, &mut pending_external) => {
                    skip_time = false;
                    let external_msgbus_start = dst::time::Instant::now();

                    match message {
                        Some(message) => {
                            if is_shutting_down {
                                log::debug!("Residual external message bus message: {message}");
                                residual_events += 1;
                            }
                            self.process_external_msgbus_message(&message);
                        }
                        None => {
                            log::info!("External message bus ingress closed");
                            external_msgbus_rx = None;
                            self.close_external_ingress();
                        }
                    }

                    record_runner_external_msgbus(
                        metrics,
                        external_msgbus_start,
                        metrics_start,
                    );
                }
                Some(evt) = receivers.data_evt.recv(), if poll_data => {
                    skip_time = false;
                    skip_data = true;
                    let dispatch_start = dst::time::Instant::now();

                    if is_shutting_down {
                        log::debug!("Residual data event: {evt:?}");
                        residual_events += 1;
                    }
                    AsyncRunner::dispatch_data_event(evt);
                    record_runner_dispatch(
                        metrics,
                        SystemChannel::DataEvents,
                        dispatch_start,
                        metrics_start,
                    );
                }
                Some(cmd) = receivers.data_cmd.recv() => {
                    skip_time = false;
                    skip_data = false;
                    let dispatch_start = dst::time::Instant::now();

                    if is_shutting_down {
                        log::debug!("Residual data command: {cmd:?}");
                        residual_events += 1;
                    }
                    AsyncRunner::handle_data_command(cmd);
                    record_runner_dispatch(
                        metrics,
                        SystemChannel::DataCommands,
                        dispatch_start,
                        metrics_start,
                    );
                }
                () = std::future::ready(()), if callbacks_pending => {},
            }

            dispatches_since_yield += 1;
            if dispatches_since_yield >= DISPATCHES_PER_YIELD {
                dispatches_since_yield = 0;
                dst::task::yield_now().await;
            }
        };

        if residual_events > 0 {
            log::debug!("Processed {residual_events} residual events during shutdown");
        }

        let exec_events_queued = receivers.exec_evt.len();
        self.cancel_report_tasks(
            order_report_task,
            &mut position_report_task,
            exec_events_queued,
            dispatch_result.is_ok(),
        );

        drop(external_msgbus_rx.take());
        let _ = self.kernel.cache().borrow().check_residuals();

        let shutdown = shutdown.unwrap_or_else(|| self.kernel.begin_trader_shutdown());
        let mut stop_errors = self.finish_trader_shutdown(Some(receivers), shutdown);
        if let Err(e) = errors.finish(Ok(())) {
            stop_errors.push(format!("{e:#}"));
        }

        let stop_result = self.finalize_stop(stop_errors).await;

        let final_dispatch = dispatch_result.and_then(|()| {
            Self::drain_final_channels(receivers, |event| {
                self.exec_manager
                    .dispatch_exec_event(event, &self.kernel.exec_engine);
            })
        });

        log::info!("Event loop stopped");
        Self::shutdown_result(final_dispatch, stop_result)
    }

    fn shutdown_result(
        dispatch: Result<(), actor::CallbackDispatchError>,
        stop: anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        match (dispatch, stop) {
            (Ok(()), result) => result,
            (Err(e), Ok(())) => Err(e.into()),
            (Err(e), Err(stop_error)) => {
                // Some callers print only the outer message, so preserve both diagnostics there
                let diagnostic = format!("{e}; {stop_error}");
                log::error!("{diagnostic}");
                Err(anyhow::Error::new(e).context(diagnostic))
            }
        }
    }

    fn publish_queue_state_transitions(&self, transitions: &[QueueStateTransition]) {
        for transition in transitions {
            let topic = MessagingSwitchboard::queue_state_changed_topic(transition.channel);
            let timestamp = self.kernel.generate_timestamp_ns();

            let event = QueueStateChanged::new(
                self.config.trader_id,
                transition.channel,
                transition.condition,
                transition.state,
                transition.queue_depth,
                transition.mean_dispatch_ns,
                UUID4::new(),
                timestamp,
                timestamp,
            );

            msgbus::publish_any(topic, event.as_any());
        }
    }

    #[expect(
        clippy::await_holding_refcell_ref,
        reason = "cache loading is serialized before the single-threaded live node starts"
    )]
    async fn prepare_cache(&mut self) -> anyhow::Result<()> {
        self.install_cache_database().await?;

        let cache = self.kernel.cache();
        if !cache.borrow().has_backing() {
            return Ok(());
        }

        if self
            .config
            .cache
            .as_ref()
            .is_some_and(|config| config.flush_on_start)
        {
            cache
                .borrow_mut()
                .flush_db()
                .context("Failed to flush persistent cache")?;
            return Ok(());
        }

        if self.config.exec_engine.load_cache {
            self.kernel
                .exec_engine()
                .borrow_mut()
                .load_cache()
                .await
                .context("Failed to load persistent cache")?;
        }

        Ok(())
    }

    /// Returns whether a cache database backing is configured but not yet installed.
    #[must_use]
    pub const fn has_pending_cache_database(&self) -> bool {
        self.cache_database_factory.is_some()
    }

    /// Returns whether the runner is still available for [`Self::run_with_mode`].
    #[must_use]
    pub const fn has_runner(&self) -> bool {
        self.runner.is_some()
    }

    /// Constructs the configured cache database backing and installs it on the kernel cache.
    ///
    /// Construction is deferred to startup so the adapter is built inside the async runtime rather
    /// than by blocking the synchronous builder, and so the connection opens only when the node runs.
    async fn install_cache_database(&mut self) -> anyhow::Result<()> {
        let Some(factory) = self.cache_database_factory.as_ref() else {
            return Ok(());
        };

        let config = self.config.cache.clone().unwrap_or_default();

        // Cleared only after a successful install, so a failed startup can be retried rather than
        // silently starting without the backing the caller asked for.
        let database = factory
            .create(self.config.trader_id, self.kernel.instance_id, config)
            .await
            .context("failed to create cache database backing")?;
        self.kernel.cache().borrow_mut().set_database(database);
        self.cache_database_factory = None;

        Ok(())
    }

    fn prepare_startup_ingress(
        &mut self,
        ingress: Option<&mut StartupIngress>,
    ) -> anyhow::Result<()> {
        let Some(ingress) = ingress else {
            return Ok(());
        };

        if let Some(external_ingress) = self.external_msgbus.as_mut() {
            let receiver = external_ingress.take_receiver()?;
            log::info!("External message bus ingress started");
            ingress.receiver = Some(receiver);
        }

        // A cancelled standalone start may have deferred custom data
        for event in std::mem::take(&mut self.pending.exec_evts) {
            self.pending.push_exec_event(event, true);
        }

        Ok(())
    }

    fn republish_external_msgbus_message(message: &BusMessage) {
        if let Err(e) = msgbus::republish_external_message(message) {
            log::error!(
                "Failed to republish external message bus topic '{}': {e:#}",
                message.topic
            );
        }
    }

    fn process_external_msgbus_message(&self, message: &BusMessage) {
        if self.stream_processors.is_empty() {
            Self::republish_external_msgbus_message(message);
            return;
        }

        let mut process = |value: &dyn Any, mapping: &serde_json::Value| {
            for processor in &self.stream_processors {
                (processor.0)(value, mapping)?;
            }

            Ok(())
        };

        if let Err(e) = msgbus::process_external_typed_message(message, &mut process) {
            log::error!(
                "Failed to process external message bus topic '{}': {e:#}",
                message.topic
            );
        }
    }

    fn finish_external_ingress_connection(&mut self, startup: Option<&StartupIngress>) {
        if startup.is_some_and(|ingress| ingress.receiver.is_none())
            && let Some(mut ingress) = self.external_msgbus.take_if(|ingress| !ingress.is_closed())
        {
            ingress.close();
        }
    }

    fn close_external_ingress(&mut self) {
        if let Some(external_ingress) = self.external_msgbus.as_mut()
            && !external_ingress.is_closed()
        {
            external_ingress.close();
        }
    }

    fn sync_trading_state(&self) {
        Self::sync_trading_state_into(&self.handle, &self.kernel.risk_engine);
    }

    fn sync_trading_state_into(handle: &LiveNodeHandle, risk_engine: &Rc<RefCell<RiskEngine>>) {
        for _ in 0..MAX_TRADING_STATE_SYNC_STEPS {
            let Some(state) = handle.take_pending_trading_state() else {
                return;
            };

            risk_engine.borrow_mut().set_trading_state(state);
        }

        if let Some(pending) = handle.take_pending_trading_state() {
            log::error!(
                "Trading state synchronization did not converge after \
                 {MAX_TRADING_STATE_SYNC_STEPS} updates (pending={pending:?}); \
                 halting trading to fail closed"
            );
            risk_engine
                .borrow_mut()
                .set_trading_state(TradingState::Halted);
            // Discard the pending slot to break oscillation; this can also consume a concurrent
            // external request during nonconvergence while trading remains halted
            let _ = handle.take_pending_trading_state();
            handle.set_trading_state_observed(TradingState::Halted);
        }
    }

    fn process_reconciliation_events(&mut self, events: &[OrderEventAny]) {
        if events.is_empty() {
            self.publish_submission_recovery_exhaustions();
            return;
        }

        log::info!(
            "Processing {} reconciliation event{}",
            events.len(),
            if events.len() == 1 { "" } else { "s" }
        );

        // A batch finishes after a latched callback failure: its events can complete one correction
        for event in events {
            self.exec_manager
                .record_local_activity(event.client_order_id());

            if let OrderEventAny::Filled(fill) = event {
                self.exec_manager
                    .record_position_activity(fill.instrument_id, fill.account_id);
            }

            self.exec_manager
                .process_order_event(event, &self.kernel.exec_engine);
            self.exec_manager
                .confirm_submission_outcome(&event.client_order_id());

            if matches!(event, OrderEventAny::Updated(_)) {
                self.exec_manager
                    .sync_inflight_after_report(&event.client_order_id());
            }

            if let OrderEventAny::Filled(fill) = event {
                self.exec_manager.commit_recent_fill_if_applied(fill);
            }

            // Later passes continue pending delivery, and the running loop reports a failure
            let _ = drain_callback_batch();
        }

        self.publish_submission_recovery_exhaustions();
    }

    fn publish_submission_recovery_exhaustions(&mut self) {
        for diagnostic in self.exec_manager.take_submission_recovery_exhaustions() {
            log::warn!(
                "Submission recovery exhausted for {}: {:?} after {} checks; submission remains unresolved pending venue evidence",
                diagnostic.client_order_id,
                diagnostic.source,
                diagnostic.retry_count,
            );
            msgbus::publish_any(
                MessagingSwitchboard::submission_recovery_exhausted_topic(),
                &diagnostic,
            );
        }
    }

    fn process_exec_event(&mut self, event: ExecutionEvent) {
        // Resolve before observing: a redundant acknowledgement must not clear command tracking
        let event = match event {
            ExecutionEvent::OrderAcknowledged(accepted) => {
                let Some(accepted) = self
                    .kernel
                    .exec_engine
                    .borrow()
                    .resolve_order_acknowledgement(accepted)
                else {
                    return;
                };

                ExecutionEvent::Order(OrderEventAny::Accepted(accepted))
            }
            event => event,
        };

        let clear_closed_orders = matches!(
            &event,
            ExecutionEvent::Order(_) | ExecutionEvent::OrderCanceledBatch(_)
        );

        let is_order_report = matches!(
            &event,
            ExecutionEvent::Report(ExecutionReport::Order(_) | ExecutionReport::OrderWithFills(..))
        );

        let closed_report_id = match &event {
            ExecutionEvent::Report(
                ExecutionReport::Order(report) | ExecutionReport::OrderWithFills(report, _),
            ) if report.order_status.is_closed() => report.client_order_id,
            _ => None,
        };

        let Some(order_ids) = self.observe_exec_event_before_dispatch(&event) else {
            return;
        };

        self.dispatch_exec_event_and_commit_fill(event);

        for client_order_id in &order_ids {
            self.exec_manager
                .confirm_submission_outcome(client_order_id);
            let is_closed = self
                .kernel
                .cache()
                .borrow()
                .order(client_order_id)
                .is_some_and(|order| order.is_closed());

            if is_closed && (clear_closed_orders || closed_report_id == Some(*client_order_id)) {
                self.exec_manager
                    .clear_recon_tracking(client_order_id, true);
            } else if is_order_report {
                self.exec_manager
                    .sync_inflight_after_report(client_order_id);
            }
        }
    }

    fn process_exec_command(&mut self, message: DispatchMessage<TradingCommandMessage>) {
        self.sync_trading_state();
        message.dispatch_trading(|message| {
            if message.endpoint() == MessagingSwitchboard::exec_engine_execute() {
                self.observe_exec_command_before_dispatch(message.command());
            }
        });
    }

    /// Dispatches a normal-ingress execution event, then commits a direct
    /// `OrderFilled` to the recent-fills dedup cache only once it is present on
    /// its canonical order.
    ///
    /// Rejected fills stay eligible for a later fill report.
    fn dispatch_exec_event_and_commit_fill(&mut self, evt: ExecutionEvent) {
        let recent_fill_candidate = match &evt {
            ExecutionEvent::Order(OrderEventAny::Filled(fill)) => Some(fill.clone()),
            _ => None,
        };

        self.exec_manager
            .dispatch_exec_event(evt, &self.kernel.exec_engine);

        if let Some(fill) = &recent_fill_candidate {
            self.exec_manager.commit_recent_fill_if_applied(fill);
        }
    }

    async fn connect_data_phase(
        &mut self,
        ingress: Option<&mut StartupIngress>,
    ) -> anyhow::Result<dst::time::Instant> {
        let deadline = live_deadline(
            dst::time::Instant::now(),
            self.config.timeout_connection,
            "timeout_connection",
        )?;
        let connect = live_timeout_at(deadline, self.kernel.connect_data_clients());

        let result = match ingress {
            Some(ingress) => {
                let mut receivers = RunnerReceivers::for_startup(&mut self.runner, &self.handle);
                drive_with_event_buffering(
                    drive_with_external_ingress(
                        connect,
                        &mut ingress.receiver,
                        &mut ingress.pending,
                    ),
                    &mut self.pending,
                    &mut receivers,
                    true,
                )
                .await
            }
            None => connect.await,
        };

        result.map_err(|_| {
            let engine = self.kernel.data_engine();
            client_connect_timeout("data-connect", engine.client_connection_failures())
        })??;

        Ok(deadline)
    }

    async fn connect_exec_phase(
        &mut self,
        deadline: dst::time::Instant,
        integrated: bool,
    ) -> anyhow::Result<EngineConnectionStatus> {
        if let Some(status) = self.startup_abort_status() {
            return Ok(status);
        }

        let mut receivers = RunnerReceivers::for_startup(&mut self.runner, &self.handle);
        drive_with_event_buffering(
            live_timeout_at(deadline, self.kernel.connect_exec_clients()),
            &mut self.pending,
            &mut receivers,
            integrated,
        )
        .await
        .map_err(|_| {
            let engine = self.kernel.exec_engine().borrow();
            client_connect_timeout("exec-connect", engine.client_connection_failures())
        })??;

        Ok(self.await_engines_connected(deadline, integrated).await)
    }

    fn startup_abort_reason(&self) -> Option<&'static str> {
        self.startup_abort_status()
            .and_then(EngineConnectionStatus::abort_reason)
    }

    fn startup_abort_status(&self) -> Option<EngineConnectionStatus> {
        if self.handle.should_stop() {
            Some(EngineConnectionStatus::StopRequested)
        } else if self.kernel.is_shutdown_requested() {
            Some(EngineConnectionStatus::ShutdownRequested)
        } else {
            None
        }
    }

    async fn finish_startup_replay(&mut self) -> anyhow::Result<()> {
        match self.handle.try_set_running() {
            RunningTransition::Entered => Ok(()),
            RunningTransition::StopRequested => {
                self.abort_startup("Stop signal received during startup", Ok(()))
                    .await
            }
            RunningTransition::Invalid(control) => {
                self.abort_startup(
                    "Invalid lifecycle state during startup",
                    Err(anyhow::anyhow!(
                        "Invalid LiveNode control state {control:#04x} while entering Running"
                    )),
                )
                .await
            }
        }
    }

    async fn start_trader_and_controllers(&mut self, integrated: bool) -> anyhow::Result<()> {
        let result = self.kernel.start_trader();
        #[cfg(feature = "plugin")]
        let result = result.and_then(|()| self.plugins.start_controllers());

        let result = result.and_then(|()| {
            if integrated {
                while drain_callback_batch()? {}
            }

            let state = self.kernel.trader.borrow().state();
            if state != ComponentState::Running {
                anyhow::bail!("Trader expected RUNNING after startup callbacks, was {state}");
            }

            Ok(())
        });

        let Err(e) = result else {
            return Ok(());
        };

        self.pending.system_events.clear();
        self.pending.system_commands.clear();
        let result = self.abort_after_trader_start_failure(e).await;
        if integrated {
            Self::shutdown_result(self.drain_startup_channels(), result)
        } else {
            result
        }
    }

    async fn finish_startup_trader(&mut self, integrated: bool) -> anyhow::Result<()> {
        match self.handle.try_set_running() {
            RunningTransition::Entered => Ok(()),
            RunningTransition::StopRequested => {
                self.abort_started_trader("Stop signal received during startup", integrated)
                    .await
            }
            RunningTransition::Invalid(control) => {
                let state_err = anyhow::anyhow!(
                    "Invalid LiveNode control state {control:#04x} while entering Running"
                );

                match self
                    .abort_started_trader("Invalid lifecycle state during startup", integrated)
                    .await
                {
                    Ok(()) => Err(state_err),
                    Err(finalize_err) => anyhow::bail!(
                        "{state_err}; failed to finalize startup abort: {finalize_err}"
                    ),
                }
            }
        }
    }

    async fn abort_before_run_startup(&mut self) -> anyhow::Result<()> {
        if let Some(mut ingress) = self.external_msgbus.take() {
            // Release any sender blocked on the untaken receiver before closing ingress
            drop(ingress.take_receiver());
            ingress.close();
        }

        if matches!(self.state(), NodeState::Starting | NodeState::ShuttingDown) {
            let result = self
                .abort_startup("Stop signal received during startup", Ok(()))
                .await;
            self.drain_runner_pending();
            return result;
        }

        self.handle.set_stopped();
        Ok(())
    }

    async fn abort_interrupted_startup(
        &mut self,
        ingress: Option<&mut StartupIngress>,
    ) -> anyhow::Result<()> {
        self.handle.set_shutting_down();

        if let Some(ingress) = ingress {
            drop(ingress.receiver.take());
        }

        let mut receivers = RunnerReceivers::for_startup(&mut self.runner, &self.handle);
        buffer_pending(&mut self.pending, &mut receivers);
        self.pending.data_cmds.clear();
        self.pending.exec_cmds.clear();
        self.pending.drain(
            |event| {
                self.exec_manager
                    .dispatch_exec_event(event, &self.kernel.exec_engine);
            },
            || Self::sync_trading_state_into(&self.handle, &self.kernel.risk_engine),
        );

        if let Some(mut ingress) = self.external_msgbus.take() {
            ingress.close();
        }

        self.abort_live_startup("Stop signal received during startup", Ok(()), true)
            .await
    }

    async fn abort_startup(
        &mut self,
        reason: &str,
        startup: anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        log::info!("{reason}, aborting startup");
        self.handle.set_shutting_down();

        match (startup, self.finalize_stop(Vec::new()).await) {
            (Ok(()), result) => result,
            (Err(e), Ok(())) => Err(e),
            (Err(e), Err(finalize_err)) => {
                anyhow::bail!("{e:#}; failed to finalize startup abort: {finalize_err}")
            }
        }
    }

    async fn abort_live_startup(
        &mut self,
        reason: &str,
        startup: anyhow::Result<()>,
        integrated: bool,
    ) -> anyhow::Result<()> {
        let result = self.abort_startup(reason, startup).await;

        if integrated {
            self.drain_aborted_startup();
        }

        result
    }

    fn drain_aborted_startup(&mut self) {
        self.pending.system_events.clear();
        self.pending.system_commands.clear();
        let mut receivers = RunnerReceivers::for_startup(&mut self.runner, &self.handle);
        Self::drain_channels(&mut receivers, self.pending.exec_evts.drain(..), |event| {
            self.exec_manager
                .dispatch_exec_event(event, &self.kernel.exec_engine);
        });
    }

    async fn abort_started_trader(&mut self, reason: &str, integrated: bool) -> anyhow::Result<()> {
        log::info!("{reason}, aborting startup");
        self.handle.set_shutting_down();
        self.sync_trading_state();

        #[cfg(feature = "plugin")]
        let controller_stop_result = self.plugins.stop_controllers();
        #[cfg(not(feature = "plugin"))]
        let controller_stop_result: anyhow::Result<()> = Ok(());

        let trader_stop_result = self.kernel.stop_trader_after_start_failure();
        let deadline = self.post_stop_deadline();

        let residual_result = if integrated {
            let mut runner = self.runner.take().expect("runner retained during startup");
            let metrics = self.handle.metrics.clone();
            let mut receivers = RunnerReceivers::new(runner.channels_mut(), &metrics);
            let result = self.process_receivers_until(deadline, &mut receivers).await;
            self.runner = Some(runner);
            result
        } else {
            Ok(self.process_runner_until(deadline).await)
        };

        if let Ok(residual_events) = residual_result
            && residual_events > 0
        {
            log::debug!("Processed {residual_events} residual events during shutdown");
        }

        let mut errors = Vec::new();
        self.check_pending_commands(None, &mut errors);
        let finalize_result = self.finalize_stop(errors).await;

        let final_dispatch = residual_result.and_then(|_| {
            if integrated {
                self.drain_startup_channels()
            } else {
                self.drain_runner_pending();
                Ok(())
            }
        });

        let mut errors = Vec::new();
        if let Err(e) = controller_stop_result {
            errors.push(format!("Failed to stop plug-in controllers: {e}"));
        }

        if let Err(e) = trader_stop_result {
            errors.push(format!("Failed to stop trader: {e}"));
        }

        if let Err(e) = finalize_result {
            errors.push(format!("Failed to finalize startup abort: {e}"));
        }

        let stop_result = if errors.is_empty() {
            Ok(())
        } else {
            Err(anyhow::anyhow!("{}", errors.join("; ")))
        };

        Self::shutdown_result(final_dispatch, stop_result)
    }

    async fn process_receivers_until(
        &mut self,
        deadline: dst::time::Instant,
        receivers: &mut RunnerReceivers<'_>,
    ) -> Result<usize, actor::CallbackDispatchError> {
        let mut processed = 0;
        let mut settle_callbacks = true;

        loop {
            self.sync_trading_state();
            let event = tokio::select! {
                biased;

                () = wait_for_shutdown_deadline(deadline) => break,
                () = std::future::ready(()), if settle_callbacks => {
                    settle_callbacks = drain_callbacks().await?;
                    continue;
                }
                Some(message) = receivers.time_evt.recv() => PendingRunnerEvent::TimeEvent(message),
                Some(event) = receivers.system_evt.recv() => PendingRunnerEvent::SystemEvent(event),
                Some(command) = receivers.system_cmd.recv() => {
                    PendingRunnerEvent::SystemCommand(command)
                }
                Some(event) = receivers.exec_evt.recv() => PendingRunnerEvent::ExecEvent(event),
                Some(command) = receivers.exec_cmd.recv() => {
                    PendingRunnerEvent::ExecCommand(command)
                }
                Some(event) = receivers.data_evt.recv() => PendingRunnerEvent::DataEvent(event),
                Some(command) = receivers.data_cmd.recv() => {
                    PendingRunnerEvent::DataCommand(command)
                }
            };

            self.process_runner_event(event);
            processed += 1;
            settle_callbacks = true;
        }

        self.sync_trading_state();
        Ok(processed)
    }

    async fn abort_after_trader_start_failure(
        &mut self,
        start_err: anyhow::Error,
    ) -> anyhow::Result<()> {
        log::info!("Trader startup failed, aborting startup");
        self.handle.set_shutting_down();
        let stop_result = self.kernel.stop_trader_after_start_failure();
        let finalize_result = self.finalize_stop(Vec::new()).await;
        match (stop_result, finalize_result) {
            (Ok(()), Ok(())) => Err(start_err),
            (Err(stop_err), Ok(())) => anyhow::bail!(
                "Failed during trader startup: {start_err}; failed to stop partial trader start: \
                 {stop_err}"
            ),
            (Ok(()), Err(finalize_err)) => anyhow::bail!(
                "Failed during trader startup: {start_err}; failed to finalize startup abort: \
                 {finalize_err}"
            ),
            (Err(stop_err), Err(finalize_err)) => anyhow::bail!(
                "Failed during trader startup: {start_err}; failed to stop partial trader start: \
                 {stop_err}; failed to finalize startup abort: {finalize_err}"
            ),
        }
    }

    fn initiate_shutdown(&mut self) -> TraderShutdown {
        self.sync_trading_state();

        #[cfg(feature = "plugin")]
        if let Err(e) = self.plugins.stop_controllers() {
            log::error!("Error stopping plug-in controllers: {e}");
        }

        let result = self.kernel.begin_trader_shutdown();
        self.shutdown_deadline = Some(self.post_stop_deadline());
        self.handle.set_shutting_down();
        result
    }

    fn finish_trader_shutdown(
        &mut self,
        receivers: Option<&RunnerReceivers<'_>>,
        shutdown: TraderShutdown,
    ) -> Vec<String> {
        let mut errors = Vec::new();
        if let Err(e) = self.kernel.finish_trader_shutdown(shutdown, true) {
            errors.push(e.to_string());
        }

        self.check_pending_commands(receivers, &mut errors);
        errors
    }

    fn check_pending_commands(
        &mut self,
        receivers: Option<&RunnerReceivers<'_>>,
        errors: &mut Vec<String>,
    ) {
        let pending = match receivers {
            Some(receivers) => !receivers.exec_cmd.is_empty(),
            None => self
                .runner
                .as_mut()
                .is_some_and(|runner| !runner.channels_mut().exec_cmd_rx.is_empty()),
        };

        if pending && actor::callback_failure().is_none() {
            errors.push("Trading commands remain at the shutdown deadline".to_string());
        }
    }

    fn post_stop_deadline(&self) -> dst::time::Instant {
        let delay = self.kernel.delay_post_stop();
        let now = dst::time::Instant::now();
        match live_deadline(now, delay, "delay_post_stop") {
            Ok(deadline) => {
                log::info!("Awaiting residual events ({delay:?})...");
                deadline
            }
            Err(e) => {
                log::error!("Skipping residual event wait: {e}");
                now
            }
        }
    }

    async fn finalize_stop(&mut self, mut errors: Vec<String>) -> anyhow::Result<()> {
        // Capture recovery at the grace-period boundary, before disconnection can queue more
        // evidence. A later drain must not turn incomplete recovery into a successful shutdown.
        let unresolved_submissions = self.exec_manager.unresolved_submission_ids();
        self.close_external_ingress();

        let now = dst::time::Instant::now();

        let deadline = match live_deadline(
            now,
            self.config.timeout_disconnection,
            "timeout_disconnection",
        ) {
            Ok(deadline) => deadline,
            Err(e) => {
                errors.push(e.to_string());
                now
            }
        };

        let (report_result, disconnect_result) = futures_util::join!(
            live_timeout_at(
                deadline,
                Self::finish_report_tasks(&self.exec_clients, &mut errors)
            ),
            live_timeout_at(deadline, self.kernel.disconnect_clients()),
        );

        if report_result.is_err() {
            errors.push("report collection shutdown timeout".to_string());
        }

        let disconnect_result = match disconnect_result {
            Ok(result) => result,
            Err(_) => Err(anyhow::anyhow!(
                "disconnect timeout while disconnecting clients"
            )),
        };

        if let Err(ref e) = disconnect_result {
            log::error!("Error disconnecting clients: {e}");
        }

        let readiness_result = self.await_engines_disconnected(deadline).await;
        let kernel_result = self.kernel.finalize_stop().await;

        self.handle.set_stopped();
        self.sync_trading_state();

        if !unresolved_submissions.is_empty() {
            errors.push(format!(
                "Submission recovery incomplete at shutdown: unresolved client order IDs {unresolved_submissions:?}"
            ));
        }

        if let Err(e) = disconnect_result {
            errors.push(e.to_string());
        }

        if let Err(e) = readiness_result {
            errors.push(format!("failed while awaiting engine disconnection: {e}"));
        }

        if let Err(e) = kernel_result {
            errors.push(format!("failed while finalizing kernel shutdown: {e}"));
        }

        if errors.is_empty() {
            Ok(())
        } else {
            anyhow::bail!("{}", errors.join("; "))
        }
    }

    fn drain_final_channels(
        receivers: &mut RunnerReceivers<'_>,
        dispatch: impl FnMut(ExecutionEvent),
    ) -> Result<(), actor::CallbackDispatchError> {
        Self::drain_receivers(receivers, std::iter::empty(), dispatch, || {
            while drain_callback_batch()? {}
            Ok(())
        })
    }

    fn drain_channels(
        receivers: &mut RunnerReceivers<'_>,
        deferred: impl ExactSizeIterator<Item = DispatchMessage<ExecutionEvent>>,
        dispatch: impl FnMut(ExecutionEvent),
    ) {
        let Ok(()) = Self::drain_receivers(receivers, deferred, dispatch, || {
            Ok::<_, std::convert::Infallible>(())
        });
    }

    fn drain_receivers<E>(
        receivers: &mut RunnerReceivers<'_>,
        deferred_exec_events: impl ExactSizeIterator<Item = DispatchMessage<ExecutionEvent>>,
        mut dispatch: impl FnMut(ExecutionEvent),
        mut settle: impl FnMut() -> Result<(), E>,
    ) -> Result<(), E> {
        let metrics = receivers.metrics;
        settle()?;
        let pending = receivers.time_evt.len()
            + receivers.system_evt.len()
            + receivers.system_cmd.len()
            + deferred_exec_events.len()
            + receivers.exec_evt.len()
            + receivers.exec_cmd.len()
            + receivers.data_evt.len()
            + receivers.data_cmd.len();
        metrics.record_final_drain(pending, 0, false);
        log::debug!("Draining shutdown queues ({pending} events initially pending)");

        let mut drained = 0_usize;
        let mut after_message = || {
            drained += 1;
            if drained.is_multiple_of(10_000) {
                metrics.record_final_drain(pending, drained, false);
                log::debug!("Processed {drained} events during shutdown drain");
            }

            settle()
        };

        while let Ok(handler) = receivers.time_evt.try_recv() {
            let _ = AsyncRunner::handle_time_event(handler);
            after_message()?;
        }

        while receivers.system_evt.try_recv().is_ok() {
            after_message()?;
        }

        while receivers.system_cmd.try_recv().is_ok() {
            after_message()?;
        }

        while let Ok(evt) = receivers.data_evt.try_recv() {
            AsyncRunner::dispatch_data_event(evt);
            after_message()?;
        }

        while let Ok(cmd) = receivers.data_cmd.try_recv() {
            AsyncRunner::handle_data_command(cmd);
            after_message()?;
        }

        let queued_exec_events = std::iter::from_fn(|| receivers.exec_evt.try_recv().ok());
        for evt in deferred_exec_events.chain(queued_exec_events) {
            evt.dispatch(&mut dispatch);
            after_message()?;
        }

        while let Ok(cmd) = receivers.exec_cmd.try_recv() {
            AsyncRunner::handle_trading_command(cmd);
            after_message()?;
        }

        metrics.record_final_drain(pending, drained, true);
        log::debug!("Drained {drained} remaining events during shutdown");
        Ok(())
    }

    fn observe_exec_event_before_dispatch(
        &mut self,
        evt: &ExecutionEvent,
    ) -> Option<Vec<ClientOrderId>> {
        let mut order_ids = Vec::new();

        match evt {
            ExecutionEvent::Order(order_evt) => {
                self.exec_manager.observe_order_event(order_evt);
                order_ids.push(order_evt.client_order_id());
            }
            ExecutionEvent::OrderSubmittedBatch(batch) => {
                for submitted in &batch.events {
                    self.exec_manager
                        .record_local_activity(submitted.client_order_id);
                }
            }
            ExecutionEvent::OrderAcceptedBatch(batch) => {
                for accepted in &batch.events {
                    self.exec_manager
                        .observe_order_event(&OrderEventAny::Accepted(*accepted));
                    order_ids.push(accepted.client_order_id);
                }
            }
            ExecutionEvent::OrderCanceledBatch(batch) => {
                for canceled in &batch.events {
                    self.exec_manager
                        .observe_order_event(&OrderEventAny::Canceled(*canceled));
                    order_ids.push(canceled.client_order_id);
                }
            }
            ExecutionEvent::Report(report) => {
                if let ExecutionReport::Fill(fill_report) = report
                    && self.exec_manager.is_fill_recently_processed(
                        fill_report.account_id,
                        fill_report.instrument_id,
                        fill_report.trade_id,
                    )
                {
                    log::debug!(
                        "Skipping recently processed fill report: {}",
                        fill_report.trade_id,
                    );
                    return None;
                }

                self.exec_manager.observe_execution_report(report);

                if let Some(client_order_id) = self.order_report_client_order_id(report) {
                    order_ids.push(client_order_id);
                }
            }
            ExecutionEvent::OrderAcknowledged(_)
            | ExecutionEvent::Account(_)
            | ExecutionEvent::Data(_) => {}
        }

        Some(order_ids)
    }

    fn order_report_client_order_id(&self, report: &ExecutionReport) -> Option<ClientOrderId> {
        let cache = self.kernel.cache.borrow();

        let (client_order_id, venue_order_id, account_id, instrument_id) = match report {
            ExecutionReport::Order(order_report)
            | ExecutionReport::OrderWithFills(order_report, _) => (
                order_report.client_order_id,
                order_report.venue_order_id,
                order_report.account_id,
                order_report.instrument_id,
            ),
            ExecutionReport::Fill(fill_report) => (
                fill_report.client_order_id,
                fill_report.venue_order_id,
                fill_report.account_id,
                fill_report.instrument_id,
            ),
            _ => return None,
        };

        cache
            .runtime_report_client_order_id(
                client_order_id,
                venue_order_id,
                account_id,
                instrument_id,
            )
            .or_else(|| cache.client_order_id(&venue_order_id).copied())
    }

    fn observe_exec_command_before_dispatch(&mut self, cmd: &TradingCommand) {
        if matches!(
            cmd,
            TradingCommand::ModifyOrder(_)
                | TradingCommand::ModifyOrders(_)
                | TradingCommand::CancelOrder(_)
                | TradingCommand::CancelOrders(_)
        ) {
            let engine = self.kernel.exec_engine.borrow();
            let no_route = engine.find_client_for_command(cmd).is_none()
                && cmd.client_id().is_none_or(|client_id| {
                    engine
                        .config()
                        .external_clients
                        .as_ref()
                        .is_none_or(|clients| !clients.contains(&client_id))
                });

            if no_route {
                return;
            }
        }

        let submission_client_id = if matches!(
            cmd,
            TradingCommand::SubmitOrder(_) | TradingCommand::SubmitOrderList(_)
        ) {
            self.kernel
                .exec_engine
                .borrow()
                .find_client_for_command(cmd)
                .map(|client| client.client_id())
        } else {
            None
        };

        match cmd {
            TradingCommand::SubmitOrder(submit) => {
                self.exec_manager.register_submission(
                    &submit.order_init,
                    submission_client_id.or(submit.client_id),
                );
            }
            TradingCommand::SubmitOrderList(submit) => {
                for order_init in &submit.order_inits {
                    self.exec_manager
                        .register_submission(order_init, submission_client_id.or(submit.client_id));
                }
            }
            TradingCommand::ModifyOrder(modify) => {
                self.exec_manager
                    .register_inflight(modify.client_order_id, modify.command_id);
            }
            TradingCommand::ModifyOrders(modify) => {
                for child in &modify.modifies {
                    self.exec_manager
                        .register_inflight(child.client_order_id, child.command_id);
                }
            }
            TradingCommand::CancelOrder(cancel) => {
                self.exec_manager
                    .register_inflight(cancel.client_order_id, cancel.command_id);
            }
            TradingCommand::CancelOrders(cancel) => {
                for child in &cancel.cancels {
                    self.exec_manager
                        .register_inflight(child.client_order_id, child.command_id);
                }
            }
            _ => {}
        }
    }

    /// Gets the node's environment.
    #[must_use]
    pub fn environment(&self) -> Environment {
        self.kernel.environment()
    }

    /// Gets a reference to the underlying kernel.
    #[must_use]
    pub const fn kernel(&self) -> &NautilusKernel {
        &self.kernel
    }

    /// Gets an exclusive reference to the underlying kernel.
    #[must_use]
    pub const fn kernel_mut(&mut self) -> &mut NautilusKernel {
        &mut self.kernel
    }

    /// Gets the node's trader ID.
    #[must_use]
    pub fn trader_id(&self) -> TraderId {
        self.kernel.trader_id()
    }

    /// Gets the node's instance ID.
    #[must_use]
    pub const fn instance_id(&self) -> UUID4 {
        self.kernel.instance_id()
    }

    /// Returns the current node state.
    #[must_use]
    pub fn state(&self) -> NodeState {
        self.handle.state()
    }

    /// Checks if the live node is currently running.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.state().is_running()
    }

    /// Sets the cache database adapter for persistence.
    ///
    /// This allows setting a database adapter (e.g., PostgreSQL, Redis) after the node
    /// is built but before it starts running. The database adapter is used to persist
    /// cache data for recovery and state management.
    ///
    /// # Errors
    ///
    /// Returns an error if the node is already running.
    pub fn set_cache_database(
        &mut self,
        database: Box<dyn CacheDatabaseAdapter>,
    ) -> anyhow::Result<()> {
        if self.state() != NodeState::Idle {
            anyhow::bail!(
                "Cannot set cache database while node is running, set it before running the node"
            );
        }

        self.kernel.cache().borrow_mut().set_database(database);
        Ok(())
    }

    /// Returns the execution manager.
    #[must_use]
    pub fn exec_manager(&self) -> &ExecutionManager {
        &self.exec_manager
    }

    /// Returns a mutable reference to the execution manager.
    #[must_use]
    pub fn exec_manager_mut(&mut self) -> &mut ExecutionManager {
        &mut self.exec_manager
    }

    /// Adds an actor to the trader.
    ///
    /// This method provides a high-level interface for adding actors to the underlying
    /// trader without requiring direct access to the kernel. Actors should be added
    /// after the node is built but before starting the node.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The trader is not in a valid state for adding components.
    /// - An actor with the same ID is already registered.
    /// - The node is currently running.
    pub fn add_actor<T>(&mut self, actor: T) -> anyhow::Result<()>
    where
        T: DataActor + DataActorNative + Component + Actor + 'static,
    {
        if self.state() != NodeState::Idle {
            anyhow::bail!(
                "Cannot add actor while node is running, add actors before running the node"
            );
        }

        Trader::add_actor_with_callbacks(&self.kernel.trader, actor)
    }

    #[cfg(all(feature = "python", feature = "examples"))]
    pub(crate) fn register_actor_ready<T>(
        &self,
        actor: T,
    ) -> anyhow::Result<Option<ComponentStateChanged>>
    where
        T: DataActor + DataActorNative + Component + Actor + 'static,
    {
        if self.state() != NodeState::Idle {
            anyhow::bail!(
                "Cannot add actor while node is running, add actors before running the node"
            );
        }

        let (_, event) = self
            .kernel
            .trader
            .borrow_mut()
            .register_actor_ready(actor)?;
        Ok(event)
    }

    /// Adds an actor to the live node using a factory function.
    ///
    /// The factory function is called at registration time to create the actor,
    /// avoiding cloning issues with non-cloneable actor types.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The node is currently running.
    /// - The factory function fails to create the actor.
    /// - The underlying trader registration fails.
    pub fn add_actor_from_factory<F, T>(&mut self, factory: F) -> anyhow::Result<()>
    where
        F: FnOnce() -> anyhow::Result<T>,
        T: DataActor + DataActorNative + Component + Actor + 'static,
    {
        if self.state() != NodeState::Idle {
            anyhow::bail!(
                "Cannot add actor while node is running, add actors before running the node"
            );
        }

        let actor = factory()?;
        self.add_actor(actor)
    }

    /// Adds a strategy to the trader.
    ///
    /// Strategies are registered in both the component registry (for lifecycle management)
    /// and the actor registry (for data callbacks via msgbus).
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The node is currently running.
    /// - A strategy with the same ID is already registered.
    /// - The configured external order instrument IDs repeat an instrument or the cache already
    ///   contains a requested claim.
    /// - The strategy configures one or more external order instrument IDs and the cache is already
    ///   borrowed.
    /// - The strategy's OMS override needs updating and the cache is already borrowed.
    pub fn add_strategy<T>(&mut self, strategy: T) -> anyhow::Result<()>
    where
        T: Strategy + StrategyNative + DataActorNative + Component + Debug + 'static,
    {
        let event = self.register_strategy_ready(strategy)?;
        if let Some(event) = event {
            publish_component_state_changed(&event);
        }

        Ok(())
    }

    pub(crate) fn register_strategy_ready<T>(
        &self,
        mut strategy: T,
    ) -> anyhow::Result<Option<ComponentStateChanged>>
    where
        T: Strategy + StrategyNative + DataActorNative + Component + Debug + 'static,
    {
        if self.state() != NodeState::Idle {
            anyhow::bail!(
                "Cannot add strategy while node is running, add strategies before running the node"
            );
        }

        // Capture strategy-owned values before adding the strategy, which moves it
        let strategy_id = self
            .kernel
            .trader
            .borrow()
            .prepare_strategy_for_registration(&mut strategy)?;
        let instrument_ids = strategy.external_order_instrument_ids().unwrap_or_default();
        if !instrument_ids.is_empty() {
            self.register_external_order_claims(strategy_id, &instrument_ids)?;
        }

        let (_, event) = match self
            .kernel
            .trader
            .borrow_mut()
            .register_strategy_ready(strategy)
        {
            Ok(registered) => registered,
            Err(add_error) => {
                if !instrument_ids.is_empty()
                    && let Err(rollback_error) =
                        self.rollback_external_order_claims(strategy_id, &instrument_ids)
                {
                    anyhow::bail!(
                        "Failed to add strategy {strategy_id}: {add_error}; failed to roll back external order claims: {rollback_error}"
                    );
                }

                return Err(add_error);
            }
        };

        Ok(event)
    }

    /// Registers external order claims in the shared cache.
    ///
    /// It can be called while the node is idle, after manual [`start`](Self::start) returns, or
    /// after the node stops. A running strategy can update its own claims through
    /// `Strategy::set_external_order_instrument_ids`.
    ///
    /// # Errors
    ///
    /// Returns an error if the cache is already borrowed, the request repeats an instrument, or any
    /// requested instrument already has a claim. The cache remains unchanged.
    pub fn register_external_order_claims(
        &self,
        strategy_id: StrategyId,
        instrument_ids: &[InstrumentId],
    ) -> anyhow::Result<()> {
        self.kernel
            .cache
            .try_borrow_mut()
            .map_err(|e| anyhow::anyhow!("Cannot register external order claims: {e}"))?
            .register_external_order_claims(strategy_id, instrument_ids)?;

        if !instrument_ids.is_empty() {
            log::info!("Registered external order claims for {strategy_id}: {instrument_ids:?}");
        }

        Ok(())
    }

    /// Deregisters all external order claims owned by `strategy_id` from the shared cache.
    ///
    /// The operation is synchronous and can be called while the node is idle, after manual
    /// [`start`](Self::start) returns, or after the node stops. It cannot be called while
    /// [`run`](Self::run) or [`run_with_mode`](Self::run_with_mode) owns the node.
    ///
    /// # Errors
    ///
    /// Returns an error if the cache is already borrowed.
    pub fn deregister_external_order_claims(&self, strategy_id: StrategyId) -> anyhow::Result<()> {
        self.kernel
            .cache
            .try_borrow_mut()
            .map_err(|e| anyhow::anyhow!("Cannot deregister external order claims: {e}"))?
            .set_external_order_claims(strategy_id, &[])?;

        Ok(())
    }

    pub(crate) fn rollback_external_order_claims(
        &self,
        strategy_id: StrategyId,
        instrument_ids: &[InstrumentId],
    ) -> anyhow::Result<()> {
        let mut cache = self
            .kernel
            .cache
            .try_borrow_mut()
            .map_err(|e| anyhow::anyhow!("Cannot roll back external order claims: {e}"))?;
        let retained: Vec<_> = cache
            .external_order_claim_instrument_ids(Some(strategy_id))
            .into_iter()
            .filter(|instrument_id| !instrument_ids.contains(instrument_id))
            .collect();
        cache.set_external_order_claims(strategy_id, &retained)
    }

    /// Adds an execution algorithm to the trader.
    ///
    /// Execution algorithms are registered in both the component registry (for lifecycle
    /// management) and the actor registry (for data callbacks via msgbus).
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The node is currently running.
    /// - An execution algorithm with the same ID is already registered.
    pub fn add_exec_algorithm<T>(&mut self, exec_algorithm: T) -> anyhow::Result<()>
    where
        T: ExecutionAlgorithm + ExecutionAlgorithmNative + Component + Debug + 'static,
    {
        if self.state() != NodeState::Idle {
            anyhow::bail!(
                "Cannot add exec algorithm while node is running, add exec algorithms before running the node"
            );
        }

        Trader::add_exec_algorithm_with_callbacks(&self.kernel.trader, exec_algorithm)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SocketReconnectDispatchOutcome {
    Accepted,
    AlreadyReconnecting,
    Disconnected,
    Closed,
    Unsupported,
    InvalidTrader,
    UnknownClient,
    UnknownEndpoint,
    AmbiguousEndpoint,
}

#[derive(Debug)]
pub(crate) struct ProcessOwner(());

impl Drop for ProcessOwner {
    fn drop(&mut self) {
        NODE_PROCESS_OWNED.store(false, Ordering::Release);
    }
}

fn check_interval_from_secs(interval_secs: Option<f64>) -> Duration {
    interval_secs
        .filter(|&secs| secs > 0.0)
        .map_or(Duration::ZERO, |secs| {
            Duration::from_nanos(secs_to_nanos_unchecked(secs))
        })
}

async fn drain_runner_callbacks(
    metrics: &RunnerMetrics,
    metrics_start: dst::time::Instant,
) -> Result<bool, actor::CallbackDispatchError> {
    drain_callbacks_observed(|| {
        let drain_start = dst::time::Instant::now();
        move || {
            let drain_end = dst::time::Instant::now();
            metrics.record_callback_drain(
                drain_end.duration_since(drain_start),
                drain_end.duration_since(metrics_start),
            );
        }
    })
    .await
}

fn record_runner_dispatch(
    metrics: &RunnerMetrics,
    channel: SystemChannel,
    dispatch_start: dst::time::Instant,
    metrics_start: dst::time::Instant,
) {
    let dispatch_end = dst::time::Instant::now();
    metrics.record_dispatch(
        channel,
        dispatch_end.duration_since(dispatch_start),
        dispatch_end.duration_since(metrics_start),
    );
}

fn record_runner_maintenance(
    metrics: &RunnerMetrics,
    work_start: dst::time::Instant,
    metrics_start: dst::time::Instant,
) {
    let work_end = dst::time::Instant::now();
    metrics.record_maintenance(
        work_end.duration_since(work_start),
        work_end.duration_since(metrics_start),
    );
}

fn record_runner_external_msgbus(
    metrics: &RunnerMetrics,
    work_start: dst::time::Instant,
    metrics_start: dst::time::Instant,
) {
    let work_end = dst::time::Instant::now();
    metrics.record_external_msgbus(
        work_end.duration_since(work_start),
        work_end.duration_since(metrics_start),
    );
}

async fn wait_for_stop_signal(owns_signals: bool, handle: LiveNodeHandle) {
    if !owns_signals {
        return std::future::pending().await;
    }

    let (signal, result) = tokio::select! {
        biased;
        result = dst::signal::ctrl_c() => ("SIGINT", result),
        result = dst::signal::terminate() => ("SIGTERM", result),
    };

    match result {
        Ok(()) => log::info!("Received {signal}, shutting down"),
        Err(e) => log::error!("Failed to listen for {signal}: {e}"),
    }

    handle.stop();
}

async fn complete_before_signal<F, S>(stop_signal: Pin<&mut S>, future: F) -> Option<F::Output>
where
    F: Future,
    S: Future<Output = ()>,
{
    tokio::select! {
        biased;
        () = stop_signal => None,
        result = future => Some(result),
    }
}

async fn wait_for_shutdown_deadline(deadline: dst::time::Instant) {
    let mut timer = std::pin::pin!(dst::time::sleep_until(deadline));

    // A command can wake the loop after the deadline but before the next timer tick
    std::future::poll_fn(|cx| {
        if dst::time::Instant::now() >= deadline {
            std::task::Poll::Ready(())
        } else {
            timer.as_mut().poll(cx)
        }
    })
    .await;
}

async fn live_timeout_at<F: std::future::Future>(
    deadline: dst::time::Instant,
    future: F,
) -> Result<F::Output, dst::time::error::Elapsed> {
    #[cfg(all(feature = "simulation", madsim))]
    {
        tokio::select! {
            biased;

            result = future => Ok(result),
            () = dst::time::sleep_until(deadline) => Err(dst::time::error::Elapsed),
        }
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    {
        tokio::time::timeout_at(deadline, future).await
    }
}

fn client_connect_timeout(phase: &str, failed_clients: &[ClientId]) -> anyhow::Error {
    if failed_clients.is_empty() {
        return anyhow::anyhow!("{phase} timeout");
    }

    let clients = failed_clients
        .iter()
        .map(ClientId::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    anyhow::anyhow!("{phase} timeout; failed clients: {clients}")
}

async fn drive_with_external_ingress<F, T>(
    future: F,
    receiver: &mut Option<tokio::sync::mpsc::Receiver<BusMessage>>,
    pending: &mut VecDeque<BusMessage>,
) -> T
where
    F: std::future::Future<Output = T>,
{
    tokio::pin!(future);
    let capacity = receiver
        .as_ref()
        .map_or(0, tokio::sync::mpsc::Receiver::max_capacity);

    loop {
        tokio::select! {
            biased;

            result = &mut future => return result,
            message = async { match receiver.as_mut() { Some(receiver) => receiver.recv().await, None => std::future::pending().await } }, if pending.len() < capacity => {
                let Some(message) = message else {
                    log::info!("External message bus ingress closed");
                    *receiver = None;
                    continue;
                };

                match msgbus::republish_pending_external_response(&message) {
                    Ok(true) => {},
                    Ok(false) | Err(_) => pending.push_back(message),
                }
            }
        }
    }
}

async fn recv_external_msgbus_message(
    rx: &mut Option<tokio::sync::mpsc::Receiver<BusMessage>>,
    pending: &mut VecDeque<BusMessage>,
) -> Option<BusMessage> {
    if let Some(message) = pending.pop_front() {
        return Some(message);
    }

    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending::<Option<BusMessage>>().await,
    }
}

// A cancelled run owns its receivers and buffered messages even before the loop starts
struct RunStartupGuard<'a> {
    node: &'a mut LiveNode,
    preparing_cache: bool,
}

impl Drop for RunStartupGuard<'_> {
    fn drop(&mut self) {
        if !self.preparing_cache || self.node.handle.should_stop() {
            drop(self.node.runner.take());
            self.node.pending = PendingEvents::default();
        }
    }
}

#[derive(Default)]
struct StartupIngress {
    receiver: Option<tokio::sync::mpsc::Receiver<BusMessage>>,
    pending: VecDeque<BusMessage>,
}

struct RunnerReceivers<'a> {
    time_evt: &'a mut tokio::sync::mpsc::UnboundedReceiver<DispatchMessage<TimeEventMessage>>,
    system_evt: &'a mut tokio::sync::mpsc::UnboundedReceiver<DispatchMessage<SystemEvent>>,
    system_cmd: &'a mut tokio::sync::mpsc::UnboundedReceiver<DispatchMessage<SystemCommand>>,
    exec_evt: &'a mut tokio::sync::mpsc::UnboundedReceiver<DispatchMessage<ExecutionEvent>>,
    exec_cmd: &'a mut tokio::sync::mpsc::UnboundedReceiver<DispatchMessage<TradingCommandMessage>>,
    data_evt: &'a mut tokio::sync::mpsc::UnboundedReceiver<DispatchMessage<DataEvent>>,
    data_cmd: &'a mut tokio::sync::mpsc::UnboundedReceiver<DispatchMessage<DataCommand>>,
    metrics: &'a RunnerMetrics,
}

impl<'a> RunnerReceivers<'a> {
    fn for_startup(runner: &'a mut Option<AsyncRunner>, handle: &'a LiveNodeHandle) -> Self {
        let runner = runner.as_mut().expect("runner retained during startup");
        Self::new(runner.channels_mut(), &handle.metrics)
    }

    fn new(channels: &'a mut AsyncRunnerChannels, metrics: &'a RunnerMetrics) -> Self {
        Self {
            time_evt: &mut channels.time_evt_rx,
            system_evt: &mut channels.system_evt_rx,
            system_cmd: &mut channels.system_cmd_rx,
            exec_evt: &mut channels.exec_evt_rx,
            exec_cmd: &mut channels.exec_cmd_rx,
            data_evt: &mut channels.data_evt_rx,
            data_cmd: &mut channels.data_cmd_rx,
            metrics,
        }
    }

    fn queue_depths(&self) -> RunnerChannelQueueDepths {
        RunnerChannelQueueDepths {
            time_events: self.time_evt.len(),
            exec_events: self.exec_evt.len(),
            exec_commands: self.exec_cmd.len(),
            data_events: self.data_evt.len(),
            data_commands: self.data_cmd.len(),
        }
    }
}

/// Flushes data events and commands from both `pending` and the channel receivers
/// into the cache, looping until no progress is made.
///
/// Execution clients read these instruments as soon as they connect.
fn flush_pending_data(
    pending: &mut PendingEvents,
    data_evt_rx: &mut tokio::sync::mpsc::UnboundedReceiver<DispatchMessage<DataEvent>>,
    data_cmd_rx: &mut tokio::sync::mpsc::UnboundedReceiver<DispatchMessage<DataCommand>>,
) {
    loop {
        let mut progressed = pending.drain_data();

        while let Ok(evt) = data_evt_rx.try_recv() {
            AsyncRunner::dispatch_data_event(evt);
            progressed = true;
        }

        while let Ok(cmd) = data_cmd_rx.try_recv() {
            AsyncRunner::handle_data_command(cmd);
            progressed = true;
        }

        if !progressed {
            break;
        }
    }
}

/// Flushes all channel receivers into `pending`, then drains everything.
///
/// A failed connection can leave messages queued when its future resolves.
fn flush_all_pending(
    pending: &mut PendingEvents,
    receivers: &mut RunnerReceivers<'_>,
    before_exec_cmd: impl FnMut(),
) {
    buffer_pending(pending, receivers);
    pending.drain(AsyncRunner::handle_exec_event, before_exec_cmd);
}

fn buffer_pending(pending: &mut PendingEvents, receivers: &mut RunnerReceivers<'_>) {
    buffer_time_and_execution(pending, receivers);
    buffer_system(pending, receivers);

    while let Ok(evt) = receivers.data_evt.try_recv() {
        pending.data_evts.push(evt);
    }

    while let Ok(cmd) = receivers.data_cmd.try_recv() {
        pending.data_cmds.push(cmd);
    }
}

fn buffer_system(pending: &mut PendingEvents, receivers: &mut RunnerReceivers<'_>) {
    while let Ok(event) = receivers.system_evt.try_recv() {
        pending.system_events.push(event);
    }

    while let Ok(command) = receivers.system_cmd.try_recv() {
        pending.system_commands.push(command);
    }
}

fn buffer_time_and_execution(pending: &mut PendingEvents, receivers: &mut RunnerReceivers<'_>) {
    for handler in (0..receivers.time_evt.len()).filter_map(|_| receivers.time_evt.try_recv().ok())
    {
        let _ = AsyncRunner::handle_time_event(handler);
    }

    buffer_execution_events(pending, receivers, true);

    for cmd in (0..receivers.exec_cmd.len()).filter_map(|_| receivers.exec_cmd.try_recv().ok()) {
        pending.exec_cmds.push(cmd);
    }
}

fn buffer_execution_events(
    pending: &mut PendingEvents,
    receivers: &mut RunnerReceivers<'_>,
    integrated: bool,
) {
    for evt in (0..receivers.exec_evt.len()).filter_map(|_| receivers.exec_evt.try_recv().ok()) {
        pending.push_exec_event(evt, integrated);
    }
}

/// Drives a future to completion while buffering channel events.
///
/// Integrated runs service timers. Both modes forward account events directly.
/// Order events and reports wait in arrival order. Other channels stay queued.
async fn drive_with_event_buffering<F: std::future::Future>(
    future: F,
    pending: &mut PendingEvents,
    receivers: &mut RunnerReceivers<'_>,
    integrated: bool,
) -> F::Output {
    tokio::pin!(future);

    loop {
        tokio::select! {
            biased;

            result = &mut future => {
                break result;
            }
            Some(handler) = receivers.time_evt.recv(), if integrated => {
                let _ = AsyncRunner::handle_time_event(handler);
            }
            Some(evt) = receivers.exec_evt.recv() => {
                pending.push_exec_event(evt, integrated);
            }
        }
    }
}

#[derive(Debug, Default)]
struct PendingEvents {
    system_events: Vec<DispatchMessage<SystemEvent>>,
    system_commands: Vec<DispatchMessage<SystemCommand>>,
    data_evts: Vec<DispatchMessage<DataEvent>>,
    data_cmds: Vec<DispatchMessage<DataCommand>>,
    exec_evts: VecDeque<DispatchMessage<ExecutionEvent>>,
    exec_cmds: Vec<DispatchMessage<TradingCommandMessage>>,
}

impl PendingEvents {
    fn is_empty(&self) -> bool {
        self.system_events.is_empty()
            && self.system_commands.is_empty()
            && self.data_evts.is_empty()
            && self.data_cmds.is_empty()
            && self.exec_evts.is_empty()
            && self.exec_cmds.is_empty()
    }

    /// Drains only data events and commands into the cache.
    ///
    /// Returns `true` if any events or commands were drained.
    fn drain_data(&mut self) -> bool {
        let total = self.data_evts.len() + self.data_cmds.len();
        if total > 0 {
            log::debug!(
                "Draining {total} data events/commands into cache \
                 (data_evts={}, data_cmds={})",
                self.data_evts.len(),
                self.data_cmds.len(),
            );
        }

        for evt in self.data_evts.drain(..) {
            AsyncRunner::dispatch_data_event(evt);
        }

        for cmd in self.data_cmds.drain(..) {
            AsyncRunner::handle_data_command(cmd);
        }

        total > 0
    }

    /// Drains all remaining pending events.
    fn drain(
        &mut self,
        mut dispatch: impl FnMut(ExecutionEvent),
        mut before_exec_cmd: impl FnMut(),
    ) {
        let total = self.data_evts.len()
            + self.data_cmds.len()
            + self.exec_evts.len()
            + self.exec_cmds.len();

        if total > 0 {
            log::debug!(
                "Processing {total} events/commands queued during startup \
                 (data_evts={}, data_cmds={}, exec_evts={}, exec_cmds={})",
                self.data_evts.len(),
                self.data_cmds.len(),
                self.exec_evts.len(),
                self.exec_cmds.len()
            );
        }

        for evt in self.data_evts.drain(..) {
            AsyncRunner::dispatch_data_event(evt);
        }

        for cmd in self.data_cmds.drain(..) {
            AsyncRunner::handle_data_command(cmd);
        }

        for evt in self.exec_evts.drain(..) {
            evt.dispatch(&mut dispatch);
        }

        for cmd in self.exec_cmds.drain(..) {
            before_exec_cmd();
            AsyncRunner::handle_trading_command(cmd);
        }
    }

    fn push_exec_event(&mut self, event: DispatchMessage<ExecutionEvent>, integrated: bool) {
        let rooted = event.is_rooted();
        event.dispatch(|event| {
            // Reports and order events share a queue so fills follow their order updates
            match event {
                ExecutionEvent::Account(_) => AsyncRunner::handle_exec_event(event),
                // Standalone subscribers run synchronously and may borrow the connecting engine
                ExecutionEvent::Data(_) if integrated => AsyncRunner::handle_exec_event(event),
                event => self.defer_exec_event(event, rooted),
            }
        });
    }

    fn defer_exec_event(&mut self, event: ExecutionEvent, rooted: bool) {
        self.exec_evts.push_back(if rooted {
            DispatchMessage::new(event, std::thread::current().id())
        } else {
            event.into()
        });
    }

    fn take_system_events(&mut self) -> Vec<DispatchMessage<SystemEvent>> {
        std::mem::take(&mut self.system_events)
    }

    fn take_system_commands(&mut self) -> Vec<DispatchMessage<SystemCommand>> {
        std::mem::take(&mut self.system_commands)
    }
}

struct ClientStatus {
    client: String,
    client_type: &'static str,
    connected: bool,
}

fn render_client_statuses(rows: Vec<ClientStatus>) -> String {
    let mut builder = Builder::with_capacity(rows.len() + 1, 3);
    builder.push_record(["Client", "Type", "Connected"]);
    for row in rows {
        builder.push_record([
            row.client,
            row.client_type.to_string(),
            row.connected.to_string(),
        ]);
    }

    builder.build().with(Style::rounded()).to_string()
}

#[cfg(test)]
#[path = "../../tests/common/dispatch.rs"]
mod dispatch_fixtures;
#[cfg(test)]
#[path = "../../tests/common/external_msgbus.rs"]
mod external_msgbus_fixtures;
#[cfg(test)]
#[path = "../../tests/common/startup_execution.rs"]
mod startup_execution;

#[cfg(test)]
mod tests {
    use std::{
        cell::{Cell, RefCell},
        fmt::Debug,
        rc::Rc,
        sync::{Arc, atomic::Ordering},
    };

    use anyhow::Context;
    use bytes::Bytes;
    use indexmap::IndexSet;
    use log::{Level, LevelFilter, Log, Metadata, Record};
    use nautilus_common::{
        actor::{
            self, CallbackDispatchError, DataActor, DataActorCore,
            data_actor::DataActorConfig,
            registry::{ActorEntry, register_actor},
        },
        enums::SerializationEncoding,
        live::{
            runner::{get_data_event_sender, get_exec_event_sender, get_system_event_sender},
            sender::DispatchSender,
        },
        logging::{logger::LoggerConfig, logging_sync_to_disk, writer::FileWriterConfig},
        messages::{
            data::{SubscribeCommand, SubscribeQuotes},
            execution::{
                GenerateFillReports, GenerateOrderStatusReport, GenerateOrderStatusReports,
                QueryAccount, SubmitOrder, SubmitOrderList, TradingCommand,
            },
            system::{
                QueueCondition, QueueState, ReconnectSocket, SocketState, SocketStateChanged,
            },
        },
        msgbus::{
            self, BusMessage, BusPayloadType, MessageBusConfig, MessageBusExternalIngress,
            MessageBusExternalReceiver, MessagingSwitchboard, ShareableMessageHandler,
            TypedHandler, TypedIntoHandler, switchboard::get_event_order_topic,
        },
        nautilus_actor,
        runner::{SyncTradingCommandSender, TradingCommandSender},
        timer::{TimeEvent, TimeEventCallback},
    };
    use nautilus_core::{Params, UUID4, UnixNanos};
    use nautilus_execution::{
        engine::{ExecutionEngine, stubs::StubExecutionClient},
        reconciliation::{RECONCILIATION_ORDER_TAG, create_inferred_fill_for_qty},
    };
    use nautilus_model::{
        accounts::{AccountAny, MarginAccount},
        data::QuoteTick,
        enums::{
            AccountType, LiquiditySide, OmsType, OrderSide, OrderStatus, OrderType, PositionSide,
            TimeInForce,
        },
        events::{
            AccountState, OrderAccepted, OrderAcceptedBatch, OrderFilled, OrderUpdated,
            order::{
                OrderEventType,
                spec::{
                    OrderAcceptedSpec, OrderFilledSpec, OrderPendingCancelSpec,
                    OrderPendingUpdateSpec, OrderSubmittedSpec, OrderTriggeredSpec,
                    OrderUpdatedSpec,
                },
            },
        },
        identifiers::{
            AccountId, ActorId, ClientId, InstrumentId, OrderListId, StrategyId, TradeId, TraderId,
            Venue, VenueOrderId,
        },
        instruments::{
            Instrument, InstrumentAny,
            stubs::{crypto_perpetual_ethusdt, currency_pair_btcusdt},
        },
        orders::{
            Order, OrderAny, OrderList, OrderTestBuilder,
            stubs::{OrderFilledTestBuilder, TestOrderEventStubs},
        },
        reports::{ExecutionMassStatus, FillReport, OrderStatusReport, PositionStatusReport},
        types::{AccountBalance, Currency, MarginBalance, Money, Price, Quantity},
    };
    use nautilus_trading::{
        nautilus_strategy,
        strategy::{config::StrategyConfig, core::StrategyCore},
    };
    use parking_lot::Mutex;
    use rstest::*;
    use rust_decimal_macros::dec;
    use ustr::Ustr;

    use super::{
        dispatch_fixtures::{
            TurnActor, latch_publication_failure, queue_turn_callback, stub_accepted_batch_event,
            stub_data_command, stub_data_event, stub_exec_event, stub_trading_command_message,
        },
        external_msgbus_fixtures::CapturingExternalEgress,
        startup_execution::{run_until_started, startup_execution_node},
        *,
    };
    use crate::{
        execution::{
            client::LiveExecutionClient,
            submission::{
                SubmissionRecoveryExhausted, SubmissionRecoveryPolicy, SubmissionRecoverySource,
            },
        },
        socket::SocketControl,
    };

    #[tokio::test]
    async fn test_stop_signal_preempts_ready_startup_work() {
        let (send_signal, receive_signal) = tokio::sync::oneshot::channel();
        let stop_signal = async { receive_signal.await.unwrap() };
        tokio::pin!(stop_signal);
        let (ready, work) = tokio::sync::oneshot::channel();
        let phase = complete_before_signal(stop_signal.as_mut(), work);
        tokio::pin!(phase);
        assert!(futures_util::poll!(phase.as_mut()).is_pending());

        ready.send(()).unwrap();
        send_signal.send(()).unwrap();

        assert!(phase.await.is_none());
    }

    #[rstest]
    #[case::starting(false)]
    #[case::shutting_down(true)]
    #[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_stop_signal_finalizes_kernel_during_early_abort(#[case] shutting_down: bool) {
        let mut node = LiveNode::build("StartupSignalNode".to_string(), None).unwrap();
        node.handle.set_starting();
        node.kernel.start_async().await;

        if shutting_down {
            node.handle.set_shutting_down();
        }

        assert_eq!(node.kernel.ts_shutdown(), None);
        let client_id = ClientId::from("TEST");
        let (handler, states) =
            nautilus_common::msgbus::stubs::get_any_saving_handler::<SocketStateChanged>(None);
        msgbus::subscribe_any(
            MessagingSwitchboard::socket_state_changed_pattern(Some(client_id), Some("execution")),
            handler,
            None,
        );
        get_system_event_sender()
            .send(SystemEvent::SocketState(SocketStateChange::new(
                client_id,
                Some(Venue::from("VENUE")),
                Ustr::from("execution"),
                SocketState::Disconnected,
            )))
            .unwrap();

        node.run_loop(std::future::ready(()), false).await.unwrap();

        let states = states.get_messages();
        assert_eq!(states.len(), 1);
        assert_eq!(states[0].state, SocketState::Disconnected);
        assert!(node.kernel.ts_shutdown().is_some());
        assert_eq!(node.state(), NodeState::Stopped);
    }

    #[cfg(not(madsim))]
    #[tokio::test(start_paused = true)]
    async fn test_stop_signal_precedes_queued_data_dispatch() {
        let config = LiveNodeConfig {
            delay_post_stop: Duration::from_millis(1),
            ..Default::default()
        };

        let mut node = LiveNode::build("SignalDispatchNode".to_string(), Some(config)).unwrap();
        let handle = node.handle();
        let (send_signal, receive_signal) = tokio::sync::oneshot::channel();
        let run = node.run_loop(async { receive_signal.await.unwrap() }, false);
        tokio::pin!(run);
        assert!(futures_util::poll!(run.as_mut()).is_pending());
        assert_eq!(handle.state(), NodeState::Running);

        let observed = Rc::new(Cell::new(None));
        msgbus::register_data_endpoint(
            MessagingSwitchboard::data_engine_process_data(),
            TypedIntoHandler::from({
                let handle = handle.clone();
                let observed = Rc::clone(&observed);
                move |_| observed.set(Some(handle.state()))
            }),
        );

        get_data_event_sender().send(stub_data_event()).unwrap();
        handle.stop();
        send_signal.send(()).unwrap();
        run.await.unwrap();

        assert_eq!(observed.get(), Some(NodeState::ShuttingDown));
        assert_eq!(handle.state(), NodeState::Stopped);
    }

    struct ExternalIngressLogCapture {
        messages: Mutex<Vec<String>>,
    }

    static EXTERNAL_INGRESS_LOG_CAPTURE: ExternalIngressLogCapture = ExternalIngressLogCapture {
        messages: Mutex::new(Vec::new()),
    };

    #[derive(Debug)]
    struct OrderReportClient {
        client_id: ClientId,
        report: OrderStatusReport,
        targeted: bool,
        queries: Rc<RefCell<Vec<&'static str>>>,
    }

    #[async_trait::async_trait(?Send)]
    impl ExecutionClient for OrderReportClient {
        fn supports_order_status_query(&self, instrument_id: InstrumentId) -> bool {
            instrument_id == self.report.instrument_id
        }

        fn is_connected(&self) -> bool {
            true
        }

        fn client_id(&self) -> ClientId {
            self.client_id
        }

        fn account_id(&self) -> AccountId {
            self.report.account_id
        }

        fn venue(&self) -> Venue {
            self.report.instrument_id.venue
        }

        fn oms_type(&self) -> OmsType {
            OmsType::Netting
        }

        fn get_account(&self) -> Option<AccountAny> {
            None
        }

        fn generate_account_state(
            &self,
            _balances: Vec<AccountBalance>,
            _margins: Vec<MarginBalance>,
            _reported: bool,
            _ts_event: UnixNanos,
            _info: Option<Params>,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        fn start(&mut self) -> anyhow::Result<()> {
            Ok(())
        }

        fn stop(&mut self) -> anyhow::Result<()> {
            Ok(())
        }

        async fn generate_order_status_reports(
            &self,
            _command: &GenerateOrderStatusReports,
        ) -> anyhow::Result<Vec<OrderStatusReport>> {
            self.queries.borrow_mut().push("bulk");
            Ok(if self.targeted {
                Vec::new()
            } else {
                vec![self.report.clone()]
            })
        }

        async fn generate_order_status_report(
            &self,
            command: &GenerateOrderStatusReport,
        ) -> anyhow::Result<Option<OrderStatusReport>> {
            if command.instrument_id != Some(self.report.instrument_id) {
                self.queries.borrow_mut().push("excluded targeted");
                anyhow::bail!("Instrument outside execution product scope");
            }

            self.queries.borrow_mut().push("targeted");
            Ok(Some(self.report.clone()))
        }
    }

    impl Log for ExternalIngressLogCapture {
        fn enabled(&self, metadata: &Metadata<'_>) -> bool {
            metadata.level() == Level::Error && metadata.target() == "nautilus_live::node"
        }

        fn log(&self, record: &Record<'_>) {
            if self.enabled(record.metadata()) {
                self.messages.lock().push(record.args().to_string());
            }
        }

        fn flush(&self) {}
    }

    // Returns a node with a cached external order and that order's first two events
    fn reconciliation_turn_fixture(name: &str) -> (LiveNode, OrderAny, [OrderEventAny; 2]) {
        actor::clear_callbacks().unwrap();
        let (node, _, _) = position_fill_test_fixture(name, Quantity::from("1.0"));
        let account_id = AccountId::from("TEST-001");
        let instrument = InstrumentAny::CurrencyPair(currency_pair_btcusdt());
        node.kernel
            .cache
            .borrow_mut()
            .add_instrument(instrument.clone())
            .unwrap();
        let order = OrderTestBuilder::new(OrderType::Market)
            .strategy_id(StrategyId::external())
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("O-TURN"))
            .quantity(Quantity::from("1.000000"))
            .tags(vec![Ustr::from(RECONCILIATION_ORDER_TAG)])
            .build();
        node.kernel
            .cache
            .borrow_mut()
            .add_order(
                order.clone(),
                None,
                Some(ClientId::from("POSITION-FILLS")),
                false,
            )
            .unwrap();
        let submitted = TestOrderEventStubs::submitted(&order, account_id);
        let accepted =
            TestOrderEventStubs::accepted(&order, account_id, VenueOrderId::from("V-TURN"));
        (node, order, [submitted, accepted])
    }

    fn order_status(node: &LiveNode, order: &OrderAny) -> OrderStatus {
        node.kernel
            .cache
            .borrow()
            .order(&order.client_order_id())
            .unwrap()
            .status()
    }

    #[rstest]
    #[case::one_callback_per_event(1, 4)]
    #[case::one_bounded_batch_per_event(1025, 2050)]
    fn test_reconciliation_events_deliver_callbacks_before_the_next_event(
        #[case] callbacks_per_event: usize,
        #[case] traced_by_turns: usize,
    ) {
        let (mut node, order, events) = reconciliation_turn_fixture("ReconciliationTurnNode");
        register_actor(TurnActor);
        let trace = Rc::new(RefCell::new(Vec::new()));
        let observed = trace.clone();
        let cache = node.kernel.cache.clone();
        msgbus::subscribe_order_events(
            get_event_order_topic(order.strategy_id()).into(),
            TypedHandler::from(move |event: &OrderEventAny| {
                let kind = format!("{:?}", event.event_type());
                observed.borrow_mut().push(format!("published {kind}"));

                for _ in 0..callbacks_per_event {
                    let cache = cache.clone();
                    let kind = kind.clone();
                    let client_order_id = event.client_order_id();
                    queue_turn_callback(&observed, move || {
                        let status = cache.borrow().order(&client_order_id).unwrap().status();
                        format!("delivered {kind} with order {status}")
                    });
                }
            }),
            None,
        );

        node.process_reconciliation_events(&events);
        let traced = trace.borrow().len();
        let pending = actor::drain_callbacks(usize::MAX);
        node.dispose();

        // Each turn delivers one batch of 1,024; the rest stays queued for the running loop
        let before_accepted = callbacks_per_event.min(1024);
        let mut expected = vec!["published Submitted"];
        expected.extend(vec![
            "delivered Submitted with order SUBMITTED";
            before_accepted
        ]);
        expected.push("published Accepted");
        expected.extend(vec![
            "delivered Submitted with order ACCEPTED";
            callbacks_per_event - before_accepted
        ]);
        expected.extend(vec![
            "delivered Accepted with order ACCEPTED";
            callbacks_per_event
        ]);
        assert_eq!(*trace.borrow(), expected);
        assert_eq!(traced, traced_by_turns);
        assert_eq!(pending, Ok(false));
    }

    #[rstest]
    fn test_reconciliation_batch_finishes_after_a_latched_failure() {
        let (mut node, order, events) = reconciliation_turn_fixture("ReconciliationFailureNode");
        let published = Rc::new(RefCell::new(Vec::new()));
        let observed = published.clone();
        msgbus::subscribe_order_events(
            get_event_order_topic(order.strategy_id()).into(),
            TypedHandler::from(move |event: &OrderEventAny| {
                observed
                    .borrow_mut()
                    .push(format!("{:?}", event.event_type()));

                if matches!(event, OrderEventAny::Submitted(_)) {
                    latch_publication_failure();
                }
            }),
            None,
        );

        node.process_reconciliation_events(&events);
        let failure = actor::callback_failure();
        let status = order_status(&node, &order);
        node.dispose();

        assert_eq!(failure, Some(CallbackDispatchError::PublicationUnwound));
        assert_eq!(*published.borrow(), ["Submitted", "Accepted"]);
        assert_eq!(status, OrderStatus::Accepted);
    }

    #[rstest]
    fn test_render_client_statuses() {
        let rows = vec![
            ClientStatus {
                client: "BINANCE".to_string(),
                client_type: "Data",
                connected: true,
            },
            ClientStatus {
                client: "SIM".to_string(),
                client_type: "Execution",
                connected: false,
            },
        ];

        let output = render_client_statuses(rows);
        let expected = "╭─────────┬───────────┬───────────╮\n\
│ Client  │ Type      │ Connected │\n\
├─────────┼───────────┼───────────┤\n\
│ BINANCE │ Data      │ true      │\n\
│ SIM     │ Execution │ false     │\n\
╰─────────┴───────────┴───────────╯";

        assert_eq!(output, expected);
    }

    #[rstest]
    fn test_republish_external_msgbus_message_logs_topic_and_error_chain() {
        log::set_logger(&EXTERNAL_INGRESS_LOG_CAPTURE).expect("test logger already installed");
        log::set_max_level(LevelFilter::Error);
        EXTERNAL_INGRESS_LOG_CAPTURE.messages.lock().clear();
        let message = BusMessage::with_str_topic(
            "data.quotes.AUDUSD.SIM*",
            BusPayloadType::Custom(Ustr::from("UnregisteredCustomData")),
            Bytes::new(),
            SerializationEncoding::Json,
        );

        LiveNode::republish_external_msgbus_message(&message);

        assert_eq!(
            *EXTERNAL_INGRESS_LOG_CAPTURE.messages.lock(),
            vec![
                "Failed to republish external message bus topic 'data.quotes.AUDUSD.SIM*': invalid \
                 external message topic: Topic `value` contained invalid characters, was \
                 data.quotes.AUDUSD.SIM*"
                    .to_string()
            ],
        );
    }

    #[rstest]
    #[tokio::test]
    async fn test_external_startup_prioritizes_completed_connection() {
        let message = BusMessage::with_str_topic(
            "data.trades.FIRST",
            BusPayloadType::TradeTick,
            bytes::Bytes::new(),
            SerializationEncoding::Json,
        );
        let (sender, receiver) = tokio::sync::mpsc::channel(1);
        sender.send(message.clone()).await.unwrap();
        let mut receiver = Some(receiver);
        let mut pending = VecDeque::new();

        let result =
            drive_with_external_ingress(std::future::ready(17), &mut receiver, &mut pending).await;
        let queued = receiver.as_mut().unwrap().try_recv().unwrap();

        assert_eq!(result, 17);
        assert!(pending.is_empty());
        assert_eq!(
            serde_json::to_value(queued).unwrap(),
            serde_json::to_value(message).unwrap()
        );
    }

    #[rstest]
    #[tokio::test]
    async fn test_external_startup_dispatches_correlated_response_before_buffered_traffic() {
        use bytes::Bytes;
        use nautilus_common::messages::data::{
            CustomDataResponse, DataResponse, DataResponseEnvelope,
        };
        use nautilus_model::data::DataType;

        let (egress, publications, _) = CapturingExternalEgress::new();
        let bus = Rc::new(RefCell::new(msgbus::MessageBus::default()));
        msgbus::set_message_bus(bus.clone());
        bus.borrow_mut()
            .set_external_egress_config(
                Box::new(egress),
                &MessageBusConfig {
                    encoding: SerializationEncoding::MsgPack,
                    external_streams: Some(vec!["external.test".into()]),
                    ..Default::default()
                },
            )
            .unwrap();

        bus.borrow_mut()
            .add_streaming_type(BusPayloadType::DataResponse);
        let id = UUID4::new();
        let response = DataResponse::Data(CustomDataResponse::new(
            id,
            "FEED".into(),
            None,
            DataType::new("Startup", None, None),
            Bytes::from_static(b"connected"),
            Some(101.into()),
            Some(103.into()),
            107.into(),
            None,
        ));
        msgbus::publish_any("responses.data.FEED".into(), &response);
        let message = BusMessage::with_str_topic(
            "responses.data.FEED",
            BusPayloadType::DataResponse,
            publications.borrow()[0].payload.clone(),
            SerializationEncoding::MsgPack,
        );
        let (done, connected) = tokio::sync::oneshot::channel();
        let done = Rc::new(RefCell::new(Some(done)));
        msgbus::register_response_handler(
            &id,
            TypedHandler::from(move |envelope: &DataResponseEnvelope| {
                let Some(DataResponse::Data(reply)) = envelope.response() else {
                    panic!("expected custom reply");
                };

                done.borrow_mut()
                    .take()
                    .unwrap()
                    .send(reply.clone())
                    .unwrap();
            }),
        );

        msgbus::subscribe_any(
            message.topic.as_str().into(),
            ShareableMessageHandler::from_typed::<DataResponse, _>(|reply| {
                msgbus::send_response(reply.correlation_id(), reply);
            }),
            None,
        );

        let unrelated = BusMessage::with_str_topic(
            "data.trades.FIRST",
            BusPayloadType::TradeTick,
            Bytes::new(),
            SerializationEncoding::Json,
        );
        let (sender, receiver) = tokio::sync::mpsc::channel(2);
        sender.send(unrelated.clone()).await.unwrap();
        sender.send(message).await.unwrap();
        let mut receiver = Some(receiver);
        let mut pending = VecDeque::new();
        let actual = tokio::time::timeout(
            Duration::from_secs(1),
            drive_with_external_ingress(connected, &mut receiver, &mut pending),
        )
        .await
        .unwrap()
        .unwrap();

        assert_eq!(actual.correlation_id, id);
        assert_eq!(actual.client_id, ClientId::from("FEED"));
        assert_eq!(actual.venue, None);
        assert_eq!(actual.data_type, DataType::new("Startup", None, None));
        assert_eq!(
            actual.data.downcast_ref::<Bytes>(),
            Some(&Bytes::from_static(b"connected"))
        );
        assert_eq!(actual.start, Some(101.into()));
        assert_eq!(actual.end, Some(103.into()));
        assert_eq!(actual.ts_init, UnixNanos::from(107));
        assert_eq!(actual.params, None);
        assert_eq!(publications.borrow().len(), 1);
        assert_eq!(pending.len(), 1);
        assert_eq!(
            serde_json::to_value(pending.pop_front().unwrap()).unwrap(),
            serde_json::to_value(unrelated).unwrap()
        );
        assert!(receiver.as_ref().unwrap().is_empty());
    }

    #[rstest]
    #[tokio::test]
    async fn test_external_startup_defers_unrelated_messages_with_bounded_fifo() {
        let (sender, receiver) = tokio::sync::mpsc::channel(2);
        let mut receiver = Some(receiver);

        let message = |name: &str| {
            BusMessage::with_str_topic(
                name,
                BusPayloadType::TradeTick,
                bytes::Bytes::new(),
                SerializationEncoding::Json,
            )
        };

        let first = message("data.trades.FIRST");
        let second = message("data.trades.SECOND");
        let third = message("data.trades.THIRD");
        sender.send(first.clone()).await.unwrap();
        sender.send(second.clone()).await.unwrap();
        let (done, connected) = tokio::sync::oneshot::channel();
        let mut pending = VecDeque::new();
        let mut connection = Box::pin(drive_with_external_ingress(
            connected,
            &mut receiver,
            &mut pending,
        ));
        assert!(futures_util::poll!(&mut connection).is_pending());
        sender.send(third.clone()).await.unwrap();
        assert!(futures_util::poll!(&mut connection).is_pending());
        done.send(()).unwrap();
        connection.await.unwrap();

        assert_eq!(pending.len(), 2);
        assert_eq!(receiver.as_ref().unwrap().len(), 1);

        for expected in [first, second, third] {
            let received = recv_external_msgbus_message(&mut receiver, &mut pending)
                .await
                .unwrap();
            assert_eq!(
                serde_json::to_value(received).unwrap(),
                serde_json::to_value(expected).unwrap()
            );
        }
    }

    #[rstest]
    #[tokio::test]
    async fn test_external_startup_retains_receiver_closure_for_lifecycle_cleanup() {
        let (sender, receiver) = tokio::sync::mpsc::channel(2);
        drop(sender);
        let mut receiver = Some(receiver);
        let mut pending = VecDeque::new();
        let (done, connected) = tokio::sync::oneshot::channel();
        let mut connection = Box::pin(drive_with_external_ingress(
            connected,
            &mut receiver,
            &mut pending,
        ));
        assert!(futures_util::poll!(&mut connection).is_pending());
        done.send(()).unwrap();
        connection.await.unwrap();

        assert!(receiver.is_none());
        assert!(pending.is_empty());
    }

    struct StartupIngressProbe {
        receiver: Option<MessageBusExternalReceiver>,
        closed: Rc<Cell<bool>>,
    }

    impl MessageBusExternalIngress for StartupIngressProbe {
        fn is_closed(&self) -> bool {
            self.closed.get()
        }

        fn take_receiver(&mut self) -> anyhow::Result<MessageBusExternalReceiver> {
            self.receiver.take().context("receiver already taken")
        }

        fn close(&mut self) {
            self.closed.set(true);
        }
    }

    #[rstest]
    #[case::standalone(false, false)]
    #[case::connected(true, false)]
    #[case::disconnected(true, true)]
    fn test_startup_ingress_closes_only_on_receiver_loss(
        #[case] integrated: bool,
        #[case] disconnected: bool,
    ) {
        let (sender, receiver) = tokio::sync::mpsc::channel(1);
        let closed = Rc::new(Cell::new(false));

        let ingress = StartupIngressProbe {
            receiver: Some(receiver),
            closed: closed.clone(),
        };

        let mut node = LiveNodeBuilder::from_config(LiveNodeConfig::default())
            .unwrap()
            .with_external_ingress(Box::new(ingress))
            .build()
            .unwrap();
        let mut startup = integrated.then(StartupIngress::default);
        node.prepare_startup_ingress(startup.as_mut()).unwrap();

        if disconnected {
            drop(startup.as_mut().unwrap().receiver.take());
        }

        node.finish_external_ingress_connection(startup.as_ref());

        assert_eq!(sender.is_closed(), disconnected);
        assert_eq!(closed.get(), disconnected);
    }

    #[rstest]
    #[case(None, 2)]
    #[case(Some(SystemChannel::DataEvents), 1)]
    #[case(Some(SystemChannel::ExecCommands), 1)]
    fn test_publish_queue_state_transitions_reaches_typed_subscriber(
        #[case] channel: Option<SystemChannel>,
        #[case] expected_count: usize,
    ) {
        let config = LiveNodeConfig {
            trader_id: TraderId::from("QUEUE-001"),
            exec_engine: crate::config::LiveExecutionEngineConfig {
                reconciliation: false,
                ..Default::default()
            },
            ..Default::default()
        };

        let node = LiveNode::build("QueuePublicationNode".to_string(), Some(config)).unwrap();
        let received = Rc::new(RefCell::new(Vec::<QueueStateChanged>::new()));

        let handler = ShareableMessageHandler::from_typed({
            let received = received.clone();
            move |event: &QueueStateChanged| received.borrow_mut().push(event.clone())
        });

        msgbus::subscribe_any(
            MessagingSwitchboard::queue_state_changed_pattern(channel),
            handler,
            None,
        );

        let transitions = [
            QueueStateTransition {
                channel: SystemChannel::DataEvents,
                condition: QueueCondition::Backlogged,
                state: QueueState::Triggered,
                queue_depth: 17,
                mean_dispatch_ns: 23,
            },
            QueueStateTransition {
                channel: SystemChannel::ExecCommands,
                condition: QueueCondition::Slow,
                state: QueueState::Cleared,
                queue_depth: 5,
                mean_dispatch_ns: 11,
            },
        ];

        node.publish_queue_state_transitions(&transitions);

        let events = received.borrow();
        assert_eq!(events.len(), expected_count);

        let expected = transitions
            .into_iter()
            .filter(|transition| channel.is_none_or(|channel| channel == transition.channel));

        for (event, transition) in events.iter().zip(expected) {
            assert_eq!(event.trader_id, TraderId::from("QUEUE-001"));
            assert_eq!(event.channel, transition.channel);
            assert_eq!(event.condition, transition.condition);
            assert_eq!(event.state, transition.state);
            assert_eq!(event.queue_depth, transition.queue_depth);
            assert_eq!(event.mean_dispatch_ns, transition.mean_dispatch_ns);
            assert_ne!(event.event_id, UUID4::default());
            assert_ne!(event.ts_event, UnixNanos::default());
            assert_eq!(event.ts_init, event.ts_event);
        }

        if channel.is_none() {
            assert_ne!(events[0].event_id, events[1].event_id);
        }

        drop(events);
        msgbus::get_message_bus().borrow_mut().dispose();
    }

    #[rstest]
    #[case(None, None)]
    #[case(Some(ClientId::from("BINANCE")), None)]
    #[case(None, Some("binance-futures-market-streams"))]
    #[case(
        Some(ClientId::from("BINANCE")),
        Some("binance-futures-market-streams")
    )]
    fn test_process_socket_state_change_reaches_typed_subscriber(
        #[case] client_id: Option<ClientId>,
        #[case] endpoint: Option<&str>,
    ) {
        let config = LiveNodeConfig {
            trader_id: TraderId::from("SOCKET-001"),
            exec_engine: crate::config::LiveExecutionEngineConfig {
                reconciliation: false,
                ..Default::default()
            },
            ..Default::default()
        };

        let node = LiveNode::build("SocketPublicationNode".to_string(), Some(config)).unwrap();
        let received = Rc::new(RefCell::new(Vec::<SocketStateChanged>::new()));

        let handler = ShareableMessageHandler::from_typed({
            let received = received.clone();
            move |event: &SocketStateChanged| received.borrow_mut().push(event.clone())
        });

        msgbus::subscribe_any(
            MessagingSwitchboard::socket_state_changed_pattern(client_id, endpoint),
            handler,
            None,
        );

        let change = SocketStateChange::new(
            ClientId::from("BINANCE"),
            Some(Venue::from("BINANCE")),
            Ustr::from("binance-futures-market-streams"),
            SocketState::Disconnected,
        );

        node.process_system_event(SystemEvent::SocketState(change));

        let events = received.borrow();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].trader_id, TraderId::from("SOCKET-001"));
        assert_eq!(events[0].client_id, ClientId::from("BINANCE"));
        assert_eq!(events[0].venue, Some(Venue::from("BINANCE")));
        assert_eq!(
            events[0].endpoint,
            Ustr::from("binance-futures-market-streams")
        );
        assert_eq!(events[0].state, SocketState::Disconnected);
        assert_ne!(events[0].event_id, UUID4::default());
        assert_ne!(events[0].ts_event, UnixNanos::default());
        assert_eq!(events[0].ts_init, events[0].ts_event);
        drop(events);
        msgbus::get_message_bus().borrow_mut().dispose();
    }

    #[rstest]
    #[case::accepted(
        ReconnectRequestOutcome::Accepted,
        SocketReconnectDispatchOutcome::Accepted
    )]
    #[case::already_reconnecting(
        ReconnectRequestOutcome::AlreadyReconnecting,
        SocketReconnectDispatchOutcome::AlreadyReconnecting
    )]
    #[case::disconnected(
        ReconnectRequestOutcome::Disconnected,
        SocketReconnectDispatchOutcome::Disconnected
    )]
    #[case::closed(
        ReconnectRequestOutcome::Closed,
        SocketReconnectDispatchOutcome::Closed
    )]
    #[case::unsupported(
        ReconnectRequestOutcome::Unsupported,
        SocketReconnectDispatchOutcome::Unsupported
    )]
    fn test_request_socket_reconnect_maps_transport_outcome(
        #[case] transport: ReconnectRequestOutcome,
        #[case] expected: SocketReconnectDispatchOutcome,
    ) {
        let registry = SocketReconnectRegistry::default();
        let client_id = ClientId::from("TEST");
        let endpoint = Ustr::from("test-streams");
        let control = SocketControl::with_registry(client_id, None, endpoint, &registry);
        let _sink = control.sink();
        control.register(move || transport);

        let outcome = LiveNode::request_socket_reconnect(registry.get(client_id, endpoint));

        assert_eq!(outcome, expected);
    }

    #[rstest]
    #[case::client_not_found(
        SocketReconnectLookup::ClientNotFound,
        SocketReconnectDispatchOutcome::UnknownClient
    )]
    #[case::unsupported(
        SocketReconnectLookup::Unsupported,
        SocketReconnectDispatchOutcome::Unsupported
    )]
    #[case::endpoint_not_found(
        SocketReconnectLookup::EndpointNotFound,
        SocketReconnectDispatchOutcome::UnknownEndpoint
    )]
    #[case::ambiguous(
        SocketReconnectLookup::AmbiguousEndpoint,
        SocketReconnectDispatchOutcome::AmbiguousEndpoint
    )]
    fn test_request_socket_reconnect_maps_lookup_failure(
        #[case] lookup: SocketReconnectLookup,
        #[case] expected: SocketReconnectDispatchOutcome,
    ) {
        assert_eq!(LiveNode::request_socket_reconnect(lookup), expected);
    }

    #[rstest]
    fn test_system_dispatch_restores_context(#[values(false, true)] startup: bool) {
        let trader_id = TraderId::from("SOCKET-001");

        let config = LiveNodeConfig {
            trader_id,
            ..Default::default()
        };

        let mut node = LiveNode::build("SystemDispatchNode".to_string(), Some(config)).unwrap();
        let client_id = ClientId::from("TEST");
        let endpoint = Ustr::from("test-streams");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sender = DispatchSender::new(tx);
        let events = sender.clone();
        msgbus::subscribe_any(
            MessagingSwitchboard::socket_state_changed_pattern(
                Some(client_id),
                Some(endpoint.as_str()),
            ),
            ShareableMessageHandler::from_typed(move |_: &SocketStateChanged| {
                events.send(17_u32).unwrap();
            }),
            None,
        );

        let control =
            SocketControl::with_registry(client_id, None, endpoint, &node.socket_registry);
        let _sink = control.sink();
        control.register(move || {
            sender.send(23_u32).unwrap();
            ReconnectRequestOutcome::Accepted
        });

        let event = SystemEvent::SocketState(SocketStateChange::new(
            client_id,
            None,
            endpoint,
            SocketState::Connected,
        ));
        let command = SystemCommand::ReconnectSocket(ReconnectSocket::new(
            trader_id,
            client_id,
            endpoint,
            31.into(),
        ));

        if startup {
            let mut pending = PendingEvents::default();
            pending.system_events.push(event.into());
            pending.system_commands.push(command.into());
            node.process_system_events(pending.take_system_events());
            node.process_system_commands(pending.take_system_commands());
            assert!(pending.is_empty());
        } else {
            node.process_runner_event(PendingRunnerEvent::SystemEvent(event.into()));
            node.process_runner_event(PendingRunnerEvent::SystemCommand(command.into()));
        }

        let event_child = rx.try_recv().unwrap();
        let command_child = rx.try_recv().unwrap();
        assert!(event_child.is_rooted());
        assert!(command_child.is_rooted());
        assert_eq!(event_child.dispatch(|value| value), 17);
        assert_eq!(command_child.dispatch(|value| value), 23);
        assert!(rx.is_empty());
        msgbus::get_message_bus().borrow_mut().dispose();
    }

    #[rstest]
    fn test_process_socket_reconnect_routes_only_matching_trader() {
        let trader_id = TraderId::from("SOCKET-001");

        let config = LiveNodeConfig {
            trader_id,
            exec_engine: crate::config::LiveExecutionEngineConfig {
                reconciliation: false,
                ..Default::default()
            },
            ..Default::default()
        };

        let node = LiveNode::build("SocketReconnectNode".to_string(), Some(config)).unwrap();
        let client_id = ClientId::from("TEST");
        let endpoint = Ustr::from("test-streams");
        let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let request_count = Arc::clone(&requests);
        let control =
            SocketControl::with_registry(client_id, None, endpoint, &node.socket_registry);
        let _sink = control.sink();
        control.register(move || {
            request_count.fetch_add(1, Ordering::SeqCst);
            ReconnectRequestOutcome::Accepted
        });

        node.process_system_command(SystemCommand::ReconnectSocket(ReconnectSocket::new(
            TraderId::from("OTHER-001"),
            client_id,
            endpoint,
            UnixNanos::default(),
        )));
        assert_eq!(requests.load(Ordering::SeqCst), 0);

        node.process_system_command(SystemCommand::ReconnectSocket(ReconnectSocket::new(
            trader_id,
            client_id,
            endpoint,
            UnixNanos::default(),
        )));
        assert_eq!(requests.load(Ordering::SeqCst), 1);
    }

    #[rstest]
    fn test_observe_exec_event_before_dispatch_skips_recent_fill_report() {
        let config = LiveNodeConfig {
            exec_engine: crate::config::LiveExecutionEngineConfig {
                reconciliation: false,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut node = LiveNode::build("FillSkipNode".to_string(), Some(config)).unwrap();
        let event = stub_exec_event();
        let account_id = AccountId::from("TEST-001");
        let instrument_id = InstrumentId::from("TEST.VENUE");
        let trade_id = TradeId::from("T-001");

        let close_ids = node.observe_exec_event_before_dispatch(&event);
        assert_eq!(close_ids, Some(Vec::new()));
        assert!(
            !node
                .exec_manager
                .is_fill_recently_processed(account_id, instrument_id, trade_id)
        );

        node.exec_manager
            .mark_fill_processed(account_id, instrument_id, trade_id);

        let close_ids = node.observe_exec_event_before_dispatch(&event);
        assert_eq!(close_ids, None);
    }

    #[rstest]
    #[case(false, false, OrderStatus::Canceled, 1)]
    #[case(false, true, OrderStatus::Accepted, 0)]
    #[case(true, false, OrderStatus::Canceled, 1)]
    #[case(true, true, OrderStatus::Accepted, 0)]
    fn test_process_exec_event_clears_terminal_activity_only_after_cached_order_closes(
        #[case] with_fills: bool,
        #[case] superseded: bool,
        #[case] expected_status: OrderStatus,
        #[case] expected_query_count: usize,
    ) {
        let config = LiveNodeConfig {
            exec_engine: crate::config::LiveExecutionEngineConfig {
                reconciliation: true,
                open_check_threshold_ms: 5_000,
                single_order_query_delay_ms: 0,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut node = LiveNode::build("TerminalReportNode".to_string(), Some(config)).unwrap();
        let client_order_id = ClientOrderId::from("O-TERMINAL-REPORT");
        let old_venue_order_id = VenueOrderId::from("V-TERMINAL-REPORT-OLD");
        let new_venue_order_id = VenueOrderId::from("V-TERMINAL-REPORT-NEW");
        let account_id = AccountId::from("TEST-001");
        let client_id = ClientId::from("TEST");
        let instrument = crypto_perpetual_ethusdt();
        let instrument_id = instrument.id();
        let account = AccountAny::Margin(MarginAccount::new(
            AccountState::new(
                account_id,
                AccountType::Margin,
                vec![AccountBalance::new(
                    Money::from("1000000 USDT"),
                    Money::from("0 USDT"),
                    Money::from("1000000 USDT"),
                )],
                Vec::new(),
                true,
                UUID4::new(),
                UnixNanos::default(),
                UnixNanos::default(),
                Some(Currency::USDT()),
            ),
            true,
        ));
        node.kernel.cache.borrow_mut().add_account(account).unwrap();
        node.kernel
            .cache
            .borrow_mut()
            .add_instrument(InstrumentAny::CryptoPerpetual(instrument))
            .unwrap();
        insert_accepted_limit_order_in_node(
            &node,
            account_id,
            client_id,
            instrument_id,
            client_order_id,
            old_venue_order_id,
        );

        if superseded {
            let order = node
                .kernel
                .cache
                .borrow()
                .order_owned(&client_order_id)
                .unwrap();
            let pending_update = OrderPendingUpdateSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(order.strategy_id())
                .instrument_id(order.instrument_id())
                .client_order_id(client_order_id)
                .account_id(account_id)
                .venue_order_id(old_venue_order_id)
                .build();
            node.kernel
                .cache
                .borrow_mut()
                .update_order(&OrderEventAny::PendingUpdate(pending_update))
                .unwrap();
            let order = node
                .kernel
                .cache
                .borrow()
                .order_owned(&client_order_id)
                .unwrap();
            let updated = OrderUpdatedSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(order.strategy_id())
                .instrument_id(order.instrument_id())
                .client_order_id(client_order_id)
                .quantity(order.quantity())
                .venue_order_id(new_venue_order_id)
                .account_id(account_id)
                .build();
            node.kernel
                .cache
                .borrow_mut()
                .update_order(&OrderEventAny::Updated(updated))
                .unwrap();
        }

        let report = OrderStatusReport::new(
            account_id,
            instrument_id,
            Some(client_order_id),
            old_venue_order_id,
            OrderSide::Buy.into(),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Canceled,
            Quantity::from("10.0"),
            Quantity::from("0.0"),
            UnixNanos::from(1_000),
            UnixNanos::from(2_000),
            UnixNanos::from(3_000),
            None,
        );

        let report = if with_fills {
            ExecutionReport::OrderWithFills(Box::new(report), Vec::new())
        } else {
            ExecutionReport::Order(Box::new(report))
        };

        let event = ExecutionEvent::Report(report);

        node.process_exec_event(event);

        let order = node
            .kernel
            .cache
            .borrow()
            .order_owned(&client_order_id)
            .unwrap();

        let expected_venue_order_id = if superseded {
            new_venue_order_id
        } else {
            old_venue_order_id
        };

        assert_eq!(order.status(), expected_status);
        assert_eq!(order.venue_order_id(), Some(expected_venue_order_id));

        if !superseded {
            let replacement = OrderTestBuilder::new(OrderType::Limit)
                .client_order_id(client_order_id)
                .instrument_id(instrument_id)
                .quantity(Quantity::from("20.0"))
                .price(Price::from("200.0"))
                .build();
            let submitted = TestOrderEventStubs::submitted(&replacement, account_id);
            node.kernel
                .cache
                .borrow_mut()
                .add_order(replacement, None, Some(client_id), true)
                .unwrap();
            let replacement = node
                .kernel
                .cache
                .borrow_mut()
                .update_order(&submitted)
                .unwrap();
            let accepted =
                TestOrderEventStubs::accepted(&replacement, account_id, old_venue_order_id);
            node.kernel
                .cache
                .borrow_mut()
                .update_order(&accepted)
                .unwrap();
        }

        assert_eq!(
            node.exec_manager.check_open_order_queries().len(),
            expected_query_count,
        );
    }

    #[rstest]
    fn test_rejected_direct_fill_stays_eligible_for_later_report() {
        let (mut node, mut fill_event, _) = recent_fill_test_fixture("RejectedDirectFillNode");

        let OrderEventAny::Filled(fill) = &mut fill_event else {
            unreachable!();
        };

        fill.client_order_id = ClientOrderId::from("O-UNKNOWN");
        fill.venue_order_id = VenueOrderId::from("V-UNKNOWN");
        let fill = fill.clone();
        let report_event = fill_report_event(&fill);
        let event = ExecutionEvent::Order(OrderEventAny::Filled(fill.clone()));

        assert!(node.observe_exec_event_before_dispatch(&event).is_some());
        let marked_before_dispatch = is_recent_fill(&node, &fill);

        node.dispatch_exec_event_and_commit_fill(event);

        let marked_after_dispatch = is_recent_fill(&node, &fill);
        let later_report_is_eligible = node
            .observe_exec_event_before_dispatch(&report_event)
            .is_some();
        assert_eq!(
            (
                marked_before_dispatch,
                marked_after_dispatch,
                later_report_is_eligible,
            ),
            (false, false, true),
        );
    }

    #[rstest]
    fn test_applied_direct_fill_commits_and_skips_later_report() {
        let (mut node, fill_event, _) = recent_fill_test_fixture("AppliedDirectFillNode");

        let OrderEventAny::Filled(fill) = &fill_event else {
            unreachable!();
        };

        let fill = fill.clone();
        let report_event = fill_report_event(&fill);
        let event = ExecutionEvent::Order(fill_event);

        assert!(node.observe_exec_event_before_dispatch(&event).is_some());
        assert!(!is_recent_fill(&node, &fill));

        node.dispatch_exec_event_and_commit_fill(event);

        assert!(is_recent_fill(&node, &fill));
        assert_eq!(node.observe_exec_event_before_dispatch(&report_event), None);
    }

    #[rstest]
    #[case(false)]
    #[case(true)]
    fn test_continuous_reconciliation_commits_only_applied_fill(#[case] applied: bool) {
        let (mut node, mut fill_event, _) = recent_fill_test_fixture(if applied {
            "AppliedContinuousFillNode"
        } else {
            "RejectedContinuousFillNode"
        });

        if !applied {
            let OrderEventAny::Filled(fill) = &mut fill_event else {
                unreachable!();
            };

            fill.client_order_id = ClientOrderId::from("O-CONTINUOUS-UNKNOWN");
            fill.venue_order_id = VenueOrderId::from("V-CONTINUOUS-UNKNOWN");
        }

        let OrderEventAny::Filled(fill) = &fill_event else {
            unreachable!();
        };

        let fill = fill.clone();

        node.process_reconciliation_events(&[fill_event]);

        assert_eq!(is_recent_fill(&node, &fill), applied);
    }

    #[rstest]
    fn test_applied_inferred_fill_remains_recently_processed() {
        let (mut node, _, instrument) = recent_fill_test_fixture("InferredFillNode");
        let client_order_id = ClientOrderId::from("O-RECENT-FILL");
        let venue_order_id = VenueOrderId::from("V-RECENT-FILL");
        let account_id = AccountId::from("TEST-001");
        let order = node
            .kernel
            .cache
            .borrow()
            .order_owned(&client_order_id)
            .unwrap();
        let report = OrderStatusReport::new(
            account_id,
            instrument.id(),
            Some(client_order_id),
            venue_order_id,
            OrderSide::Buy.into(),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::PartiallyFilled,
            Quantity::from("10.0"),
            Quantity::from("1.0"),
            UnixNanos::from(1_000),
            UnixNanos::from(1_000),
            UnixNanos::from(1_000),
            None,
        )
        .with_avg_px(dec!(100.0));
        let inferred = create_inferred_fill_for_qty(
            &order,
            &report,
            &account_id,
            &instrument,
            Quantity::from("1.0"),
            UnixNanos::from(1_000),
            None,
        )
        .unwrap();

        let OrderEventAny::Filled(fill) = &inferred else {
            unreachable!();
        };

        let fill = fill.clone();

        node.process_reconciliation_events(&[inferred]);

        assert!(fill.reconciliation);
        assert!(is_recent_fill(&node, &fill));
    }

    #[rstest]
    fn test_observe_exec_event_before_dispatch_accepted_batch_stamps_local_activity() {
        let config = LiveNodeConfig {
            exec_engine: crate::config::LiveExecutionEngineConfig {
                reconciliation: true,
                open_check_threshold_ms: 5_000,
                single_order_query_delay_ms: 0,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut node = LiveNode::build("AcceptedBatchNode".to_string(), Some(config)).unwrap();
        let account_id = AccountId::from("TEST-ACCEPTED-BATCH-001");
        let client_id = ClientId::from("TEST-ACCEPTED-BATCH");
        let instrument = crypto_perpetual_ethusdt();
        let instrument_id = instrument.id();
        let client_order_id = ClientOrderId::from("O-ACCEPTED-BATCH");
        let venue_order_id = VenueOrderId::from("V-ACCEPTED-BATCH");

        node.kernel
            .cache
            .borrow_mut()
            .add_instrument(InstrumentAny::CryptoPerpetual(instrument))
            .unwrap();
        insert_accepted_limit_order_in_node(
            &node,
            account_id,
            client_id,
            instrument_id,
            client_order_id,
            venue_order_id,
        );

        assert_eq!(node.exec_manager.check_open_order_queries().len(), 1);

        let accepted = OrderAcceptedSpec::builder()
            .instrument_id(instrument_id)
            .client_order_id(client_order_id)
            .venue_order_id(venue_order_id)
            .account_id(account_id)
            .build();
        let event = ExecutionEvent::OrderAcceptedBatch(OrderAcceptedBatch::new(vec![accepted]));

        let close_ids = node.observe_exec_event_before_dispatch(&event);

        assert_eq!(close_ids, Some(vec![client_order_id]));
        assert!(node.exec_manager.check_open_order_queries().is_empty());
    }

    #[rstest]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(start_paused = true)
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_batch_cancel_command_registers_each_child_for_inflight_timeout() {
        use nautilus_common::messages::execution::{BatchCancelOrders, CancelOrder};
        use nautilus_model::{
            events::order::spec::OrderPendingCancelSpec, identifiers::ClientOrderId,
        };

        let config = LiveNodeConfig {
            exec_engine: crate::config::LiveExecutionEngineConfig {
                reconciliation: true,
                inflight_check_threshold_ms: 100,
                inflight_check_retries: 1,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut node = LiveNode::build("BatchCancelNode".to_string(), Some(config)).unwrap();
        let trader_id = TraderId::from("TESTER-001");
        let strategy_id = StrategyId::from("S-BATCH-CANCEL");
        let account_id = AccountId::from("TEST-001");
        let instrument = crypto_perpetual_ethusdt();
        let instrument_id = instrument.id();
        node.kernel
            .exec_engine
            .borrow_mut()
            .register_client(Box::new(StubExecutionClient::new(
                ClientId::from("STUB"),
                account_id,
                instrument_id.venue,
                OmsType::Netting,
                None,
            )))
            .unwrap();
        node.kernel
            .exec_engine
            .borrow_mut()
            .set_default_client(ClientId::from("STUB"))
            .unwrap();

        let child_ids = [
            ClientOrderId::from("O-BATCH-CANCEL-1"),
            ClientOrderId::from("O-BATCH-CANCEL-2"),
        ];

        node.kernel
            .cache
            .borrow_mut()
            .add_instrument(InstrumentAny::CryptoPerpetual(instrument))
            .unwrap();

        for client_order_id in child_ids {
            let order = OrderTestBuilder::new(OrderType::Limit)
                .trader_id(trader_id)
                .strategy_id(strategy_id)
                .client_order_id(client_order_id)
                .instrument_id(instrument_id)
                .quantity(Quantity::from("10.0"))
                .price(Price::from("100.0"))
                .build();
            let venue_order_id = VenueOrderId::from(format!("V-{client_order_id}").as_str());
            // Model the production batch-cancel path: each child is accepted, then
            // moved to PendingCancel, so an inflight timeout must emit a Canceled
            // event (not a Submitted-order rejection).
            let submitted = TestOrderEventStubs::submitted(&order, account_id);
            let accepted = TestOrderEventStubs::accepted(&order, account_id, venue_order_id);
            let pending_cancel = OrderEventAny::PendingCancel(
                OrderPendingCancelSpec::builder()
                    .trader_id(trader_id)
                    .strategy_id(strategy_id)
                    .instrument_id(instrument_id)
                    .client_order_id(client_order_id)
                    .account_id(account_id)
                    .venue_order_id(venue_order_id)
                    .build(),
            );
            let mut cache = node.kernel.cache.borrow_mut();
            cache.add_order(order, None, None, false).unwrap();
            cache.update_order(&submitted).unwrap();
            cache.update_order(&accepted).unwrap();
            cache.update_order(&pending_cancel).unwrap();
        }

        let cancels = child_ids
            .into_iter()
            .map(|client_order_id| {
                CancelOrder::new(
                    trader_id,
                    None,
                    strategy_id,
                    instrument_id,
                    client_order_id,
                    None,
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                    None,
                )
            })
            .collect();

        let command = TradingCommand::CancelOrders(BatchCancelOrders::new(
            trader_id,
            None,
            strategy_id,
            instrument_id,
            cancels,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ));

        node.observe_exec_command_before_dispatch(&command);
        advance_clock(Duration::from_millis(101)).await;
        let result = node.exec_manager.check_inflight_orders();
        let timed_out_ids = result
            .events
            .iter()
            .map(OrderEventAny::client_order_id)
            .collect::<IndexSet<_>>();

        assert_eq!(timed_out_ids, IndexSet::from(child_ids));
        assert_eq!(result.events.len(), child_ids.len());
        assert!(
            result
                .events
                .iter()
                .all(|event| matches!(event, OrderEventAny::CancelRejected(_))),
            "batch-cancel children must time out as CancelRejected events",
        );
    }

    #[rstest]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(start_paused = true)
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_risk_bound_command_does_not_register_inflight() {
        let config = LiveNodeConfig {
            exec_engine: crate::config::LiveExecutionEngineConfig {
                reconciliation: true,
                inflight_check_threshold_ms: 100,
                inflight_check_retries: 2,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut node = LiveNode::build("RiskBoundNode".to_string(), Some(config)).unwrap();
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_execute(),
            TypedIntoHandler::from(|_: TradingCommand| {}),
        );
        let instrument = crypto_perpetual_ethusdt();
        let instrument_id = instrument.id();
        let order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(node.trader_id())
            .strategy_id(StrategyId::from("S-RISK-DENIED"))
            .instrument_id(instrument_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.000"))
            .price(Price::from("100.00"))
            .build();
        let client_order_id = order.client_order_id();

        {
            let mut cache = node.kernel.cache.borrow_mut();
            cache
                .add_instrument(InstrumentAny::CryptoPerpetual(instrument))
                .unwrap();
            cache.add_order(order.clone(), None, None, false).unwrap();
        }

        let submit_order = SubmitOrder::new(
            order.trader_id(),
            None,
            order.strategy_id(),
            instrument_id,
            client_order_id,
            order.init_event().clone(),
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        );

        node.process_exec_command(
            TradingCommandMessage::new(
                MessagingSwitchboard::risk_engine_execute(),
                TradingCommand::SubmitOrder(submit_order),
            )
            .into(),
        );

        advance_clock(Duration::from_millis(101)).await;
        let result = node.exec_manager.check_inflight_orders();
        let status = node
            .kernel
            .cache
            .borrow()
            .order(&client_order_id)
            .unwrap()
            .status();

        assert_eq!(status, OrderStatus::Initialized);
        assert_eq!(
            node.exec_manager.recon_check_retry_count(&client_order_id),
            0
        );
        assert!(result.events.is_empty());
        assert!(result.queries.is_empty());
    }

    #[rstest]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(start_paused = true)
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_external_cancel_command_still_registers_inflight() {
        use nautilus_common::messages::execution::CancelOrder;
        let external = ClientId::from("EXTERNAL");

        let config = LiveNodeConfig {
            exec_engine: crate::config::LiveExecutionEngineConfig {
                reconciliation: true,
                inflight_check_threshold_ms: 100,
                inflight_check_retries: 2,
                external_clients: Some(vec![external]),
                ..Default::default()
            },
            ..Default::default()
        };

        let mut node = LiveNode::build("ExternalCancelNode".to_string(), Some(config)).unwrap();
        let instrument = crypto_perpetual_ethusdt();
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(node.trader_id())
            .strategy_id(StrategyId::from("S-EXTERNAL"))
            .instrument_id(instrument.id())
            .quantity(Quantity::from("9.003"))
            .price(Price::from("113.47"))
            .build();
        let venue = VenueOrderId::from("V-EXTERNAL");
        order
            .apply(TestOrderEventStubs::accepted(
                &order,
                AccountId::from("SIM-001"),
                venue,
            ))
            .unwrap();
        let id = order.client_order_id();
        let command = TradingCommand::CancelOrder(CancelOrder::new(
            order.trader_id(),
            Some(external),
            order.strategy_id(),
            order.instrument_id(),
            id,
            Some(venue),
            UUID4::new(),
            17.into(),
            None,
            None,
            None,
        ));

        {
            let mut cache = node.kernel.cache.borrow_mut();
            cache.add_instrument(instrument.into()).unwrap();
            cache
                .add_order(order.clone(), None, Some(external), false)
                .unwrap();
        }

        node.process_exec_command(
            TradingCommandMessage::new(MessagingSwitchboard::exec_engine_execute(), command).into(),
        );
        advance_clock(Duration::from_millis(101)).await;
        let result = node.exec_manager.check_inflight_orders();

        let [TradingCommand::QueryOrder(query)] = result.queries.as_slice() else {
            panic!("expected external query");
        };

        assert_eq!(
            (query.client_order_id, query.venue_order_id, query.client_id),
            (id, Some(venue), Some(external))
        );
        assert!(result.events.is_empty());
        assert_eq!(
            serde_json::to_value(node.kernel.cache.borrow().order(&id).unwrap().clone()).unwrap(),
            serde_json::to_value(&order).unwrap()
        );
    }

    #[rstest]
    #[case::modify(false, false)]
    #[case::batch_modify(false, true)]
    #[case::cancel(true, false)]
    #[case::batch_cancel(true, true)]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(start_paused = true)
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_native_command_denial_does_not_leave_inflight_tracking(
        #[case] cancel: bool,
        #[case] batch: bool,
        #[values(false, true)] old_pending: bool,
    ) {
        use nautilus_common::messages::execution::{
            BatchCancelOrders, BatchModifyOrders, CancelOrder, ModifyOrder,
        };
        use nautilus_model::events::order::spec::{OrderModifyDeniedSpec, OrderPendingUpdateSpec};

        let config = LiveNodeConfig {
            exec_engine: crate::config::LiveExecutionEngineConfig {
                reconciliation: true,
                inflight_check_threshold_ms: 100,
                inflight_check_retries: 2,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut node = LiveNode::build("LocalDenialNode".to_string(), Some(config)).unwrap();
        let instrument = crypto_perpetual_ethusdt();
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(node.trader_id())
            .strategy_id(StrategyId::from("S-LOCAL-DENIED"))
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("9.003"))
            .price(Price::from("113.47"))
            .build();
        let account_id = AccountId::from("SIM-001");
        let venue_id = VenueOrderId::from("V-LOCAL-DENIED");
        order
            .apply(TestOrderEventStubs::accepted(&order, account_id, venue_id))
            .unwrap();
        let id = order.client_order_id();
        let old_cause = UUID4::new();

        if old_pending {
            let mut marker = OrderPendingUpdateSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(order.strategy_id())
                .instrument_id(order.instrument_id())
                .client_order_id(id)
                .venue_order_id(venue_id)
                .account_id(account_id)
                .build();
            marker.causation_id = Some(old_cause);
            order.apply(OrderEventAny::PendingUpdate(marker)).unwrap();
            node.exec_manager.register_inflight(id, old_cause);
        }

        let expected_status = order.status();
        let events_before = order.event_count();

        {
            let mut cache = node.kernel.cache.borrow_mut();
            cache.add_instrument(instrument.into()).unwrap();
            cache.add_order(order.clone(), None, None, false).unwrap();
        }

        let cause = UUID4::new();

        let command = if cancel {
            let command = CancelOrder::new(
                order.trader_id(),
                None,
                order.strategy_id(),
                order.instrument_id(),
                id,
                Some(venue_id),
                cause,
                17.into(),
                None,
                None,
                None,
            );

            if batch {
                TradingCommand::CancelOrders(BatchCancelOrders::new(
                    order.trader_id(),
                    None,
                    order.strategy_id(),
                    order.instrument_id(),
                    vec![command],
                    UUID4::new(),
                    19.into(),
                    None,
                    None,
                    None,
                ))
            } else {
                TradingCommand::CancelOrder(command)
            }
        } else {
            let command = ModifyOrder::new(
                order.trader_id(),
                None,
                order.strategy_id(),
                order.instrument_id(),
                id,
                Some(venue_id),
                Some(Quantity::from("8.001")),
                None,
                None,
                cause,
                17.into(),
                None,
                None,
                None,
            );

            if batch {
                TradingCommand::ModifyOrders(BatchModifyOrders::new(
                    order.trader_id(),
                    None,
                    order.strategy_id(),
                    order.instrument_id(),
                    vec![command],
                    UUID4::new(),
                    19.into(),
                    None,
                    None,
                    None,
                ))
            } else {
                TradingCommand::ModifyOrder(command)
            }
        };

        node.process_exec_command(
            TradingCommandMessage::new(MessagingSwitchboard::exec_engine_execute(), command).into(),
        );

        {
            let cache = node.kernel.cache.borrow();
            let cached = cache.order(&id).unwrap();
            match cached.last_event() {
                OrderEventAny::ModifyDenied(event) if !cancel => {
                    assert_eq!(event.causation_id, Some(cause));
                }
                OrderEventAny::CancelDenied(event) if cancel => {
                    assert_eq!(event.causation_id, Some(cause));
                }
                other => panic!("expected native command denial, was {other:?}"),
            }

            assert_eq!(cached.status(), expected_status);
            assert_eq!(cached.quantity(), order.quantity());
            assert_eq!(cached.price(), order.price());
            assert_eq!(cached.filled_qty(), order.filled_qty());
            assert_eq!(cached.event_count(), events_before + 1);
        }

        advance_clock(Duration::from_millis(101)).await;
        let result = node.exec_manager.check_inflight_orders();
        assert_eq!(result.queries.len(), usize::from(old_pending));
        assert!(result.events.is_empty());

        if old_pending {
            let refusal = OrderModifyDeniedSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(order.strategy_id())
                .instrument_id(order.instrument_id())
                .client_order_id(id)
                .venue_order_id(venue_id)
                .account_id(account_id)
                .causation_id(old_cause)
                .build();
            node.process_exec_event(ExecutionEvent::Order(OrderEventAny::ModifyDenied(refusal)));
        }

        assert_eq!(node.exec_manager.recon_check_retry_count(&id), 0);
    }

    #[rstest]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(start_paused = true)
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_risk_approved_command_registers_inflight() {
        let config = LiveNodeConfig {
            risk_engine: crate::config::LiveRiskEngineConfig {
                bypass: true,
                ..Default::default()
            },
            exec_engine: crate::config::LiveExecutionEngineConfig {
                reconciliation: true,
                inflight_check_threshold_ms: 100,
                inflight_check_retries: 2,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut node = LiveNode::build("RiskApprovedNode".to_string(), Some(config)).unwrap();
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_execute(),
            TypedIntoHandler::from(|_: TradingCommand| {}),
        );
        let instrument = crypto_perpetual_ethusdt();
        let instrument_id = instrument.id();
        let order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(node.trader_id())
            .strategy_id(StrategyId::from("S-RISK-APPROVED"))
            .instrument_id(instrument_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.000"))
            .price(Price::from("100.00"))
            .build();
        let client_order_id = order.client_order_id();

        {
            let mut cache = node.kernel.cache.borrow_mut();
            cache
                .add_instrument(InstrumentAny::CryptoPerpetual(instrument))
                .unwrap();
            cache.add_order(order.clone(), None, None, false).unwrap();
        }

        let submit_order = SubmitOrder::new(
            order.trader_id(),
            None,
            order.strategy_id(),
            instrument_id,
            client_order_id,
            order.init_event().clone(),
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        );

        node.process_exec_command(
            TradingCommandMessage::new(
                MessagingSwitchboard::risk_engine_execute(),
                TradingCommand::SubmitOrder(submit_order),
            )
            .into(),
        );

        advance_clock(Duration::from_millis(101)).await;
        let result = node.exec_manager.check_inflight_orders();

        let [TradingCommand::QueryOrder(query)] = result.queries.as_slice() else {
            panic!("expected one query order command");
        };

        assert_eq!(query.client_order_id, client_order_id);
        assert_eq!(
            node.exec_manager.recon_check_retry_count(&client_order_id),
            1
        );
        assert!(result.events.is_empty());
    }

    #[derive(Debug)]
    struct TestStrategy {
        core: StrategyCore,
    }

    impl TestStrategy {
        fn new(config: StrategyConfig) -> Self {
            Self {
                core: StrategyCore::new(config),
            }
        }
    }

    impl DataActor for TestStrategy {}

    nautilus_strategy!(TestStrategy, {
        fn external_order_instrument_ids(&self) -> Option<Vec<InstrumentId>> {
            self.core.config.external_order_instrument_ids.clone()
        }
    });

    #[cfg(all(feature = "simulation", madsim))]
    pub(super) async fn advance_clock(d: Duration) {
        madsim::time::advance(d);
        madsim::task::yield_now().await;
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    pub(super) async fn advance_clock(d: Duration) {
        tokio::time::advance(d).await;
    }

    #[rstest]
    #[case::single_default(SubmissionRecoveryPolicy::ResolveLocally, false, None, false)]
    #[case::list_default(SubmissionRecoveryPolicy::ResolveLocally, true, None, false)]
    #[case::single_diagnostics(SubmissionRecoveryPolicy::RetainUnresolved, false, None, false)]
    #[case::list_diagnostics(SubmissionRecoveryPolicy::RetainUnresolved, true, None, false)]
    #[case::unapplied_cancel_default(
        SubmissionRecoveryPolicy::ResolveLocally,
        false,
        Some(OrderStatus::PendingCancel),
        false
    )]
    #[case::unapplied_modify_default(
        SubmissionRecoveryPolicy::ResolveLocally,
        false,
        Some(OrderStatus::PendingUpdate),
        false
    )]
    #[case::unapplied_cancel_diagnostics(
        SubmissionRecoveryPolicy::RetainUnresolved,
        false,
        Some(OrderStatus::PendingCancel),
        false
    )]
    #[case::unapplied_modify_diagnostics(
        SubmissionRecoveryPolicy::RetainUnresolved,
        false,
        Some(OrderStatus::PendingUpdate),
        false
    )]
    #[case::first_fill_cancel_default(
        SubmissionRecoveryPolicy::ResolveLocally,
        false,
        Some(OrderStatus::PendingCancel),
        true
    )]
    #[case::first_fill_modify_default(
        SubmissionRecoveryPolicy::ResolveLocally,
        false,
        Some(OrderStatus::PendingUpdate),
        true
    )]
    #[case::first_fill_cancel_diagnostics(
        SubmissionRecoveryPolicy::RetainUnresolved,
        false,
        Some(OrderStatus::PendingCancel),
        true
    )]
    #[case::first_fill_modify_diagnostics(
        SubmissionRecoveryPolicy::RetainUnresolved,
        false,
        Some(OrderStatus::PendingUpdate),
        true
    )]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(start_paused = true)
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_submission_registry_publishes_after_native_resolution(
        #[case] policy: SubmissionRecoveryPolicy,
        #[case] order_list: bool,
        #[case] pending_status: Option<OrderStatus>,
        #[case] first_fill: bool,
    ) {
        let config = LiveNodeConfig {
            exec_engine: crate::config::LiveExecutionEngineConfig {
                inflight_check_threshold_ms: 100,
                inflight_check_retries: 2,
                submission_recovery_policy: policy,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut node = LiveNode::build("SubmissionRegistryNode".to_string(), Some(config)).unwrap();
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let client_id = ClientId::from("TEST-SUBMISSION");
        let account_id = AccountId::from("TEST-001");
        let strategy_id = StrategyId::from("SUBMISSION-001");
        let account = AccountAny::Margin(MarginAccount::new(
            AccountState::new(
                account_id,
                AccountType::Margin,
                vec![AccountBalance::new(
                    Money::from("1000000 USDT"),
                    Money::from("0 USDT"),
                    Money::from("1000000 USDT"),
                )],
                Vec::new(),
                true,
                UUID4::new(),
                UnixNanos::default(),
                UnixNanos::default(),
                Some(Currency::USDT()),
            ),
            true,
        ));
        node.kernel.cache.borrow_mut().add_account(account).unwrap();
        node.kernel
            .cache
            .borrow_mut()
            .add_instrument(instrument.clone())
            .unwrap();

        let orders: Vec<_> = (0..if order_list { 2 } else { 1 })
            .map(|index| {
                OrderTestBuilder::new(OrderType::Limit)
                    .trader_id(node.trader_id())
                    .strategy_id(strategy_id)
                    .client_order_id(ClientOrderId::from(
                        format!("O-SUBMISSION-{index}").as_str(),
                    ))
                    .instrument_id(instrument.id())
                    .quantity(Quantity::from("1.000"))
                    .price(Price::from("100.00"))
                    .build()
            })
            .collect();

        let command = if order_list {
            TradingCommand::SubmitOrderList(SubmitOrderList::new(
                node.trader_id(),
                Some(client_id),
                strategy_id,
                OrderList::new(
                    OrderListId::from("OL-SUBMISSION"),
                    instrument.id(),
                    strategy_id,
                    orders.iter().map(Order::client_order_id).collect(),
                    UnixNanos::default(),
                ),
                orders
                    .iter()
                    .map(|order| order.init_event().clone())
                    .collect(),
                None,
                None,
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
        } else {
            TradingCommand::SubmitOrder(SubmitOrder::from_order(
                &orders[0],
                node.trader_id(),
                Some(client_id),
                None,
                UUID4::new(),
                UnixNanos::default(),
            ))
        };

        node.observe_exec_command_before_dispatch(&command);

        for order in &orders {
            let submitted = TestOrderEventStubs::submitted(order, account_id);
            node.kernel
                .cache
                .borrow_mut()
                .add_order(order.clone(), None, Some(client_id), false)
                .unwrap();
            node.process_exec_event(ExecutionEvent::Order(submitted));
        }

        let expected_status = match pending_status {
            Some(status) if !first_fill => status,
            Some(_) => OrderStatus::Canceled,
            None if policy == SubmissionRecoveryPolicy::RetainUnresolved => OrderStatus::Submitted,
            None => OrderStatus::Rejected,
        };

        let diagnostics = Rc::new(RefCell::new(Vec::new()));

        let handler = ShareableMessageHandler::from_typed({
            let diagnostics = diagnostics.clone();
            let cache = node.kernel.cache.clone();
            move |diagnostic: &SubmissionRecoveryExhausted| {
                let cache = cache.borrow_mut();
                let order = cache.order(&diagnostic.client_order_id).unwrap();
                assert_eq!(order.status(), expected_status);
                assert!(diagnostic.ts_event >= order.ts_last());
                diagnostics.borrow_mut().push(diagnostic.clone());
            }
        });

        let topic = MessagingSwitchboard::submission_recovery_exhausted_topic();
        msgbus::subscribe_any(topic.into(), handler.clone(), None);
        let queries = Rc::new(RefCell::new(Vec::new()));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_execute(),
            TypedIntoHandler::from({
                let queries = queries.clone();
                move |command: TradingCommand| queries.borrow_mut().push(command)
            }),
        );

        let mut last_inflight_check = dst::time::Instant::now();
        let mut last_open_check = last_inflight_check;
        let mut last_position_check = last_inflight_check;
        let mut order_report_task = None;
        let mut position_report_task = None;

        for check in 1..=3 {
            advance_clock(Duration::from_millis(101)).await;
            node.run_reconciliation_checks(
                dst::time::Instant::now(),
                ReconciliationCheckIntervals {
                    inflight: Duration::from_millis(100),
                    open: Duration::ZERO,
                    position: Duration::ZERO,
                },
                &mut ReconciliationCheckState {
                    last_inflight_check: &mut last_inflight_check,
                    last_open_check: &mut last_open_check,
                    last_position_check: &mut last_position_check,
                    order_report_task: &mut order_report_task,
                    position_report_task: &mut position_report_task,
                },
            );

            if check == 1 {
                assert!(diagnostics.borrow().is_empty());

                if let Some(pending_status) = pending_status {
                    let order = &orders[0];

                    let pending = if pending_status == OrderStatus::PendingCancel {
                        OrderEventAny::PendingCancel(
                            OrderPendingCancelSpec::builder()
                                .trader_id(node.trader_id())
                                .strategy_id(strategy_id)
                                .instrument_id(instrument.id())
                                .client_order_id(order.client_order_id())
                                .account_id(account_id)
                                .build(),
                        )
                    } else {
                        OrderEventAny::PendingUpdate(
                            OrderPendingUpdateSpec::builder()
                                .trader_id(node.trader_id())
                                .strategy_id(strategy_id)
                                .instrument_id(instrument.id())
                                .client_order_id(order.client_order_id())
                                .account_id(account_id)
                                .build(),
                        )
                    };

                    node.process_exec_event(ExecutionEvent::Order(pending));
                    node.exec_manager
                        .register_inflight(order.client_order_id(), UUID4::new());

                    if first_fill {
                        let cached = node
                            .kernel
                            .cache
                            .borrow()
                            .order(&order.client_order_id())
                            .unwrap()
                            .clone();

                        let OrderEventAny::Filled(mut fill) =
                            OrderFilledTestBuilder::new(&cached, &instrument)
                                .last_qty(Quantity::from("0.400"))
                                .last_px(Price::from("100.00"))
                                .commission(Money::from("0 USDT"))
                                .without_position_id()
                                .build()
                        else {
                            unreachable!()
                        };

                        fill.venue_order_id = VenueOrderId::from("V-SUBMISSION");
                        node.process_exec_event(ExecutionEvent::Order(OrderEventAny::Filled(fill)));
                    } else {
                        let report = OrderStatusReport::new(
                            account_id,
                            instrument.id(),
                            Some(order.client_order_id()),
                            VenueOrderId::from("V-SUBMISSION"),
                            Some(order.order_side()),
                            order.order_type(),
                            order.time_in_force(),
                            OrderStatus::Submitted,
                            order.quantity(),
                            Quantity::zero(3),
                            UnixNanos::default(),
                            UnixNanos::default(),
                            UnixNanos::default(),
                            None,
                        )
                        .with_price(Price::from("100.00"));
                        node.process_exec_event(ExecutionEvent::Report(ExecutionReport::Order(
                            Box::new(report),
                        )));
                    }

                    let cache = node.kernel.cache.borrow();
                    let cached = cache.order(&order.client_order_id()).unwrap();
                    assert_eq!(cached.status(), pending_status);
                    assert_eq!(
                        cached.filled_qty(),
                        if first_fill {
                            Quantity::from("0.400")
                        } else {
                            Quantity::zero(3)
                        }
                    );
                    assert!(
                        !cached
                            .events()
                            .iter()
                            .any(|event| matches!(event, OrderEventAny::Accepted(_)))
                    );
                }
            }
        }

        assert_eq!(
            queries.borrow().len(),
            orders.len()
                + usize::from(first_fill && policy == SubmissionRecoveryPolicy::ResolveLocally)
        );

        for (command, order) in queries.borrow().iter().zip(orders.iter().cycle()) {
            assert!(matches!(command, TradingCommand::QueryOrder(query)
                if query.client_order_id == order.client_order_id()
                && query.client_id == Some(client_id)));
            assert_eq!(
                node.kernel
                    .cache
                    .borrow()
                    .order(&order.client_order_id())
                    .unwrap()
                    .status(),
                if first_fill && policy == SubmissionRecoveryPolicy::RetainUnresolved {
                    pending_status.unwrap()
                } else {
                    expected_status
                }
            );
        }

        let diagnostics = diagnostics.borrow();
        assert_eq!(
            diagnostics.len(),
            if policy == SubmissionRecoveryPolicy::RetainUnresolved && pending_status.is_none() {
                orders.len()
            } else {
                0
            }
        );

        for (diagnostic, order) in diagnostics.iter().zip(&orders) {
            assert_eq!(diagnostic.trader_id, node.trader_id());
            assert_eq!(diagnostic.client_id, Some(client_id));
            assert_eq!(diagnostic.strategy_id, strategy_id);
            assert_eq!(diagnostic.instrument_id, instrument.id());
            assert_eq!(diagnostic.client_order_id, order.client_order_id());
            assert_eq!(diagnostic.source, SubmissionRecoverySource::Inflight);
            assert_eq!(diagnostic.retry_count, 2);
        }

        msgbus::unsubscribe_any(topic.into(), &handler);
        ExecutionEngine::register_msgbus_handlers(&node.kernel.exec_engine);
    }

    #[derive(Debug)]
    struct SubmissionCallbackStrategy {
        core: StrategyCore,
        cancel: bool,
        batch: bool,
        callback: &'static str,
        client_id: ClientId,
    }

    impl DataActor for SubmissionCallbackStrategy {}

    impl SubmissionCallbackStrategy {
        fn queue_command(&mut self, client_order_id: ClientOrderId) {
            match (self.cancel, self.batch) {
                (true, true) => {
                    self.cancel_orders(vec![client_order_id], Some(self.client_id), None)
                        .unwrap();
                }
                (true, false) => {
                    self.cancel_order(client_order_id, Some(self.client_id), None)
                        .unwrap();
                }
                (false, true) => {
                    self.modify_orders(
                        vec![(client_order_id, None, Some(Price::from("101.00")), None)],
                        Some(self.client_id),
                        None,
                    )
                    .unwrap();
                }
                (false, false) => self
                    .modify_order(
                        client_order_id,
                        None,
                        Some(Price::from("101.00")),
                        None,
                        Some(self.client_id),
                        None,
                    )
                    .unwrap(),
            }
        }
    }

    nautilus_strategy!(SubmissionCallbackStrategy, {
        fn on_order_accepted(&mut self, event: OrderAccepted) {
            if self.callback == "accepted" {
                self.queue_command(event.client_order_id);
            }
        }

        fn on_order_updated(&mut self, event: OrderUpdated) {
            if self.callback == "updated" {
                self.queue_command(event.client_order_id);
            }
        }
    });

    #[rstest]
    #[case::native(false, "accepted")]
    #[case::report(true, "accepted")]
    #[case::updated(false, "updated")]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(start_paused = true)
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_submission_registry_ack_callback_starts_command_budget_at_dispatch(
        #[values(
            SubmissionRecoveryPolicy::ResolveLocally,
            SubmissionRecoveryPolicy::RetainUnresolved
        )]
        policy: SubmissionRecoveryPolicy,
        #[values(false, true)] cancel: bool,
        #[values(false, true)] batch: bool,
        #[case] report: bool,
        #[case] callback: &'static str,
    ) {
        let config = LiveNodeConfig {
            exec_engine: crate::config::LiveExecutionEngineConfig {
                inflight_check_threshold_ms: 100,
                inflight_check_retries: 2,
                submission_recovery_policy: policy,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut node = LiveNode::build("SubmissionCallbackNode".to_string(), Some(config)).unwrap();
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let account_id = AccountId::from("TEST-001");
        let strategy_id = StrategyId::from("CALLBACK-001");
        let client_id = ClientId::from("TEST-CALLBACK");
        let account = AccountAny::Margin(MarginAccount::new(
            AccountState::new(
                account_id,
                AccountType::Margin,
                vec![AccountBalance::new(
                    Money::from("1000000 USDT"),
                    Money::from("0 USDT"),
                    Money::from("1000000 USDT"),
                )],
                Vec::new(),
                true,
                UUID4::new(),
                UnixNanos::default(),
                UnixNanos::default(),
                Some(Currency::USDT()),
            ),
            true,
        ));
        node.kernel.cache.borrow_mut().add_account(account).unwrap();
        node.kernel
            .cache
            .borrow_mut()
            .add_instrument(instrument.clone())
            .unwrap();
        node.kernel
            .exec_engine
            .borrow_mut()
            .register_client(Box::new(StubExecutionClient::new(
                client_id,
                account_id,
                instrument.id().venue,
                OmsType::Netting,
                None,
            )))
            .unwrap();
        node.add_strategy(SubmissionCallbackStrategy {
            core: StrategyCore::new(StrategyConfig {
                strategy_id: Some(strategy_id),
                ..Default::default()
            }),
            cancel,
            batch,
            callback,
            client_id,
        })
        .unwrap();

        node.kernel.trader.borrow_mut().initialize().unwrap();
        node.kernel.start_trader().unwrap();
        let runner = node.runner.take().unwrap();
        runner.bind_senders_for_node(node.handle.clone());
        let mut channels = runner.take_channels();
        let order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(node.trader_id())
            .strategy_id(strategy_id)
            .client_order_id(ClientOrderId::from("O-CALLBACK"))
            .instrument_id(instrument.id())
            .quantity(Quantity::from("1.000"))
            .price(Price::from("100.00"))
            .build();
        let client_order_id = order.client_order_id();
        let submit = TradingCommand::SubmitOrder(SubmitOrder::from_order(
            &order,
            node.trader_id(),
            Some(client_id),
            None,
            UUID4::new(),
            UnixNanos::default(),
        ));
        node.observe_exec_command_before_dispatch(&submit);
        node.kernel
            .cache
            .borrow_mut()
            .add_order(order.clone(), None, Some(client_id), false)
            .unwrap();
        node.process_exec_event(ExecutionEvent::Order(TestOrderEventStubs::submitted(
            &order, account_id,
        )));
        advance_clock(Duration::from_millis(101)).await;
        let first = node.exec_manager.check_inflight_orders();
        assert_eq!(first.queries.len(), 1);
        assert!(first.events.is_empty());

        advance_clock(Duration::from_millis(101)).await;
        let accepted =
            TestOrderEventStubs::accepted(&order, account_id, VenueOrderId::from("V-CALLBACK"));

        if callback == "updated" {
            let mut update = OrderUpdatedSpec::builder()
                .trader_id(node.trader_id())
                .strategy_id(strategy_id)
                .instrument_id(instrument.id())
                .client_order_id(client_order_id)
                .account_id(account_id)
                .quantity(order.quantity())
                .price(order.price().unwrap())
                .build();
            update.venue_order_id = Some(VenueOrderId::from("V-CALLBACK"));
            node.process_exec_event(ExecutionEvent::Order(OrderEventAny::Updated(update)));
        } else if report {
            let accepted = OrderStatusReport::new(
                account_id,
                instrument.id(),
                Some(client_order_id),
                VenueOrderId::from("V-CALLBACK"),
                Some(order.order_side()),
                order.order_type(),
                order.time_in_force(),
                OrderStatus::Accepted,
                order.quantity(),
                Quantity::zero(3),
                UnixNanos::default(),
                UnixNanos::default(),
                UnixNanos::default(),
                None,
            )
            .with_price(Price::from("100.00"));
            node.process_exec_event(ExecutionEvent::Report(ExecutionReport::Order(Box::new(
                accepted,
            ))));
        } else {
            node.process_exec_event(ExecutionEvent::Order(accepted));
        }

        let pending_status = if cancel {
            OrderStatus::PendingCancel
        } else {
            OrderStatus::PendingUpdate
        };

        assert_eq!(channels.exec_cmd_rx.len(), 1);
        assert_eq!(
            node.kernel
                .cache
                .borrow()
                .order(&client_order_id)
                .unwrap()
                .status(),
            pending_status
        );

        // Maintenance may win the runner selection before the queued command dispatches
        for _ in 0..3 {
            advance_clock(Duration::from_millis(101)).await;
            let maintenance = node.exec_manager.check_inflight_orders();
            assert!(maintenance.events.is_empty());
            assert!(maintenance.queries.is_empty());
            assert!(
                node.exec_manager
                    .take_submission_recovery_exhaustions()
                    .is_empty()
            );
        }

        let command = channels.exec_cmd_rx.try_recv().unwrap();
        node.process_exec_command(command);
        assert!(channels.exec_cmd_rx.is_empty());
        let immediate = node.exec_manager.check_inflight_orders();
        assert!(immediate.events.is_empty());
        assert!(immediate.queries.is_empty());
        advance_clock(Duration::from_millis(101)).await;
        let first_command_check = node.exec_manager.check_inflight_orders();
        assert!(first_command_check.events.is_empty());
        assert_eq!(first_command_check.queries.len(), 1);
        advance_clock(Duration::from_millis(101)).await;
        let exhausted = node.exec_manager.check_inflight_orders();
        assert!(exhausted.queries.is_empty());
        assert_command_timeout_event(&exhausted.events, client_order_id, policy, cancel);
        assert!(
            node.exec_manager
                .take_submission_recovery_exhaustions()
                .is_empty()
        );
        node.process_reconciliation_events(&exhausted.events);

        let expected_status = match policy {
            SubmissionRecoveryPolicy::ResolveLocally => OrderStatus::Canceled,
            SubmissionRecoveryPolicy::RetainUnresolved if callback == "updated" => {
                OrderStatus::Submitted
            }
            SubmissionRecoveryPolicy::RetainUnresolved => OrderStatus::Accepted,
        };

        assert_eq!(
            node.kernel
                .cache
                .borrow()
                .order(&client_order_id)
                .unwrap()
                .status(),
            expected_status
        );
    }

    pub(super) fn insert_accepted_limit_order_in_node(
        node: &LiveNode,
        account_id: AccountId,
        client_id: ClientId,
        instrument_id: InstrumentId,
        client_order_id: ClientOrderId,
        venue_order_id: VenueOrderId,
    ) {
        let order = OrderTestBuilder::new(OrderType::Limit)
            .client_order_id(client_order_id)
            .instrument_id(instrument_id)
            .quantity(Quantity::from("10.0"))
            .price(Price::from("100.0"))
            .build();
        let submitted = TestOrderEventStubs::submitted(&order, account_id);
        node.kernel
            .cache
            .borrow_mut()
            .add_order(order, None, Some(client_id), false)
            .unwrap();
        let order = node
            .kernel
            .cache
            .borrow_mut()
            .update_order(&submitted)
            .unwrap();
        let accepted = TestOrderEventStubs::accepted(&order, account_id, venue_order_id);
        node.kernel
            .cache
            .borrow_mut()
            .update_order(&accepted)
            .unwrap();
    }

    fn recent_fill_test_fixture(name: &str) -> (LiveNode, OrderEventAny, InstrumentAny) {
        let config = LiveNodeConfig {
            exec_engine: crate::config::LiveExecutionEngineConfig {
                reconciliation: true,
                ..Default::default()
            },
            ..Default::default()
        };

        let node = LiveNode::build(name.to_string(), Some(config)).unwrap();
        let (fill, instrument) = insert_recent_fill_order(&node);
        (node, fill, instrument)
    }

    fn insert_recent_fill_order(node: &LiveNode) -> (OrderEventAny, InstrumentAny) {
        let (fill, instrument) = insert_fill_order(node);
        node.kernel
            .cache
            .borrow_mut()
            .add_instrument(instrument.clone())
            .unwrap();
        (fill, instrument)
    }

    fn insert_fill_order(node: &LiveNode) -> (OrderEventAny, InstrumentAny) {
        let account_id = AccountId::from("TEST-001");
        let client_id = ClientId::from("TEST-RECENT-FILL");
        let client_order_id = ClientOrderId::from("O-RECENT-FILL");
        let venue_order_id = VenueOrderId::from("V-RECENT-FILL");
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        insert_accepted_limit_order_in_node(
            node,
            account_id,
            client_id,
            instrument.id(),
            client_order_id,
            venue_order_id,
        );
        let order = node
            .kernel
            .cache
            .borrow()
            .order_owned(&client_order_id)
            .unwrap();
        let fill = TestOrderEventStubs::filled(
            &order,
            &instrument,
            Some(TradeId::from("T-RECENT-FILL")),
            None,
            Some(Price::from("100.0")),
            Some(Quantity::from("1.0")),
            Some(LiquiditySide::Taker),
            None,
            None,
            Some(account_id),
        );

        (fill, instrument)
    }

    pub(super) fn position_fill_test_fixture(
        name: &str,
        authoritative_qty: Quantity,
    ) -> (LiveNode, PositionStatusReport, FillReport) {
        position_fill_test_fixture_with_threshold(name, authoritative_qty, 0)
    }

    pub(super) fn position_fill_test_fixture_with_threshold(
        name: &str,
        authoritative_qty: Quantity,
        position_check_threshold_ms: u32,
    ) -> (LiveNode, PositionStatusReport, FillReport) {
        let config = LiveNodeConfig {
            delay_post_stop: Duration::ZERO,
            exec_engine: crate::config::LiveExecutionEngineConfig {
                reconciliation: true,
                position_check_threshold_ms,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut node = LiveNode::build(name.to_string(), Some(config)).unwrap();
        let account_id = AccountId::from("TEST-001");
        let client_id = ClientId::from("POSITION-FILLS");
        let client_order_id = ClientOrderId::from("O-POSITION-FILLS");
        let venue_order_id = VenueOrderId::from("V-POSITION-FILLS");
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let account = AccountAny::Margin(MarginAccount::new(
            AccountState::new(
                account_id,
                AccountType::Margin,
                vec![AccountBalance::new(
                    Money::from("1000000 USDT"),
                    Money::from("0 USDT"),
                    Money::from("1000000 USDT"),
                )],
                Vec::new(),
                true,
                UUID4::new(),
                UnixNanos::default(),
                UnixNanos::default(),
                Some(Currency::USDT()),
            ),
            true,
        ));
        node.kernel.cache.borrow_mut().add_account(account).unwrap();
        node.kernel
            .cache
            .borrow_mut()
            .add_instrument(instrument.clone())
            .unwrap();
        insert_accepted_limit_order_in_node(
            &node,
            account_id,
            client_id,
            instrument.id(),
            client_order_id,
            venue_order_id,
        );
        let order = node
            .kernel
            .cache
            .borrow()
            .order_owned(&client_order_id)
            .unwrap();
        let mut initial_fill = TestOrderEventStubs::filled(
            &order,
            &instrument,
            Some(TradeId::from("T-POSITION-INITIAL")),
            None,
            Some(Price::from("100.0")),
            Some(Quantity::from("1.0")),
            Some(LiquiditySide::Taker),
            None,
            None,
            Some(account_id),
        );

        let OrderEventAny::Filled(fill) = &mut initial_fill else {
            unreachable!();
        };

        fill.commission = Some(Money::zero(instrument.quote_currency()));
        node.process_reconciliation_events(&[initial_fill]);

        let ts_event = UnixNanos::from(1_000);

        let fill_report = FillReport::new(
            account_id,
            instrument.id(),
            venue_order_id,
            TradeId::from("T-POSITION-AUTHORITATIVE"),
            OrderSide::Buy,
            authoritative_qty,
            Price::from("100.0"),
            Money::zero(instrument.quote_currency()),
            LiquiditySide::Taker,
            Some(client_order_id),
            None,
            ts_event,
            ts_event,
            None,
        );

        let venue_report = PositionStatusReport::new(
            account_id,
            instrument.id(),
            PositionSide::Long,
            Quantity::from("2.0"),
            ts_event,
            ts_event,
            None,
            None,
            Some(dec!(100.0)),
        );

        (node, venue_report, fill_report)
    }

    fn fill_report_event(fill: &OrderFilled) -> ExecutionEvent {
        ExecutionEvent::Report(ExecutionReport::Fill(Box::new(FillReport::new(
            fill.account_id,
            fill.instrument_id,
            fill.venue_order_id,
            fill.trade_id,
            fill.order_side,
            fill.last_qty,
            fill.last_px,
            fill.commission
                .unwrap_or_else(|| Money::zero(fill.currency)),
            fill.liquidity_side,
            Some(fill.client_order_id),
            fill.position_id,
            fill.ts_event,
            fill.ts_init,
            None,
        ))))
    }

    fn is_recent_fill(node: &LiveNode, fill: &OrderFilled) -> bool {
        node.exec_manager.is_fill_recently_processed(
            fill.account_id,
            fill.instrument_id,
            fill.trade_id,
        )
    }

    #[rstest]
    #[tokio::test]
    async fn test_await_engines_connected_returns_stop_requested() {
        let mut node = LiveNode::build("TestNode".to_string(), None).unwrap();
        let handle = node.handle();

        handle.stop();

        let deadline = dst::time::Instant::now() + Duration::from_secs(1);
        let status = node.await_engines_connected(deadline, false).await;

        assert_eq!(status, EngineConnectionStatus::StopRequested);
        assert!(handle.should_stop());
    }

    #[rstest]
    #[tokio::test]
    async fn test_await_engines_connected_returns_shutdown_requested() {
        let mut node = LiveNode::build("TestNode".to_string(), None).unwrap();

        node.kernel().shutdown_flag().set(true);

        let deadline = dst::time::Instant::now() + Duration::from_secs(1);
        let status = node.await_engines_connected(deadline, false).await;

        assert_eq!(status, EngineConnectionStatus::ShutdownRequested);
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    #[tokio::test(start_paused = true)]
    async fn test_runner_callback_drain_metrics_exclude_scheduler_yield() {
        use futures_util::FutureExt;

        let _delivery = QueuedCallbackScope::enter();
        let trace = Rc::new(RefCell::new(Vec::new()));
        let metrics = RunnerMetrics::default();
        register_actor(TurnActor);

        for ordinal in 0..1025 {
            queue_turn_callback(&trace, move || {
                let work_ns = match ordinal {
                    0 => 19,
                    1023 => 23,
                    _ => 0,
                };

                if work_ns != 0 {
                    // The first poll advances the clock before Tokio yields
                    let _ = tokio::time::advance(Duration::from_nanos(work_ns)).now_or_never();
                }

                ordinal.to_string()
            });
        }

        let metrics_start = dst::time::Instant::now();
        let mut drain = std::pin::pin!(drain_runner_callbacks(&metrics, metrics_start));
        let first_poll = futures_util::poll!(drain.as_mut());
        let suspended = metrics.snapshot();
        advance_clock(Duration::from_millis(1)).await;
        let result = drain.await;
        let resumed = metrics.snapshot();
        actor::clear_callbacks().unwrap();

        assert_eq!(first_poll, std::task::Poll::Pending);
        assert_eq!(
            (suspended.callback_drains, suspended.callback_drain_busy_ns),
            (1, 42)
        );
        assert_eq!(result, Ok(true));
        assert_eq!(resumed, suspended);
    }

    #[rstest]
    fn test_final_callback_settles_before_first_buffered_timer() {
        let runner = AsyncRunner::new();
        runner.bind_senders();
        let trace = Rc::new(RefCell::new(Vec::new()));
        register_actor(TurnActor);
        queue_turn_callback(&trace, || "callback".to_string());
        let observed = trace.clone();
        let timer = TimeEventCallback::RustLocal(Rc::new(move |_| {
            observed.borrow_mut().push("timer".to_string());
        }));

        let event = TimeEvent::new("drain".into(), UUID4::new(), 0.into(), 0.into());
        nautilus_common::runner::get_time_event_sender().send(TimeEventMessage::new(event, timer));

        let mut channels = runner.take_channels();
        LiveNode::drain_final_channels(
            &mut RunnerReceivers {
                time_evt: &mut channels.time_evt_rx,
                system_evt: &mut channels.system_evt_rx,
                system_cmd: &mut channels.system_cmd_rx,
                exec_evt: &mut channels.exec_evt_rx,
                exec_cmd: &mut channels.exec_cmd_rx,
                data_evt: &mut channels.data_evt_rx,
                data_cmd: &mut channels.data_cmd_rx,
                metrics: &RunnerMetrics::default(),
            },
            AsyncRunner::handle_exec_event,
        )
        .unwrap();

        assert_eq!(*trace.borrow(), ["callback", "timer"]);
    }

    #[rstest]
    #[case::manual(false)]
    #[case::integrated(true)]
    fn test_shutdown_drain_reports_progress(
        #[case] integrated: bool,
        #[values(0, 9_999, 10_000, 20_001)] pending: usize,
        #[values(LevelFilter::Debug, LevelFilter::Off)] log_level: LevelFilter,
    ) {
        struct DrainLogCapture(Mutex<Vec<String>>);

        impl Log for DrainLogCapture {
            fn enabled(&self, metadata: &Metadata<'_>) -> bool {
                metadata.level() == Level::Debug
            }

            fn log(&self, record: &Record<'_>) {
                assert_eq!(record.level(), Level::Debug);
                self.0.lock().push(record.args().to_string());
            }

            fn flush(&self) {}
        }

        static LOGS: DrainLogCapture = DrainLogCapture(Mutex::new(Vec::new()));
        log::set_logger(&LOGS).unwrap();
        log::set_max_level(log_level);

        let handle = LiveNodeHandle::new();

        let snapshot = |processed, complete| {
            Some(FinalDrainSnapshot {
                initial_backlog: pending,
                processed,
                complete,
            })
        };

        let mut runner = AsyncRunner::new();
        runner.bind_senders();
        let event = TimeEvent::new("drain".into(), UUID4::new(), 0.into(), 0.into());

        for processed in 0..pending {
            let handle = handle.clone();
            let expected = snapshot(processed / 10_000 * 10_000, false);
            nautilus_common::runner::get_time_event_sender().send(TimeEventMessage::new(
                event.clone(),
                TimeEventCallback::from(move |_: TimeEvent| {
                    assert_eq!(handle.metrics_snapshot().final_drain, expected);
                }),
            ));
        }

        if integrated {
            let mut channels = runner.take_channels();

            let mut receivers = RunnerReceivers {
                time_evt: &mut channels.time_evt_rx,
                system_evt: &mut channels.system_evt_rx,
                system_cmd: &mut channels.system_cmd_rx,
                exec_evt: &mut channels.exec_evt_rx,
                exec_cmd: &mut channels.exec_cmd_rx,
                data_evt: &mut channels.data_evt_rx,
                data_cmd: &mut channels.data_cmd_rx,
                metrics: &handle.metrics,
            };

            LiveNode::drain_channels(
                &mut receivers,
                std::iter::empty(),
                AsyncRunner::handle_exec_event,
            );
        } else {
            let drained = runner.poll_pending(&handle.metrics, std::iter::empty(), |event| {
                let PendingRunnerEvent::TimeEvent(event) = event else {
                    unreachable!("Expected a time event");
                };

                assert!(AsyncRunner::handle_time_event(event));
            });

            assert_eq!(drained, pending);
        }

        assert_eq!(
            handle.metrics_snapshot().final_drain,
            snapshot(pending, true)
        );
        handle.set_starting();
        assert!(handle.metrics_snapshot().final_drain.is_none());

        let mut expected = vec![format!(
            "Draining shutdown queues ({pending} events initially pending)"
        )];
        expected.extend(
            (10_000..=pending)
                .step_by(10_000)
                .map(|processed| format!("Processed {processed} events during shutdown drain")),
        );
        expected.push(format!(
            "Drained {pending} remaining events during shutdown"
        ));

        if log_level == LevelFilter::Off {
            expected.clear();
        }

        assert_eq!(*LOGS.0.lock(), expected);
    }

    #[rstest]
    fn test_dispose_releases_retained_callback_roots(
        #[values(false, true)] fatal: bool,
        #[values(false, true)] external: bool,
    ) {
        actor::clear_callbacks().unwrap();
        let directory =
            std::env::temp_dir().join(format!("nautilus-callback-disposal-{}", UUID4::new()));

        let config = LiveNodeConfig {
            logging: LoggerConfig {
                fileout_level: LevelFilter::Info,
                file_config: Some(FileWriterConfig {
                    directory: Some(directory.to_str().unwrap().to_string()),
                    file_name: Some("disposal".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Default::default()
        };

        let mut node = LiveNode::build("CallbackDisposalNode".to_string(), Some(config)).unwrap();
        let received = Rc::new(RefCell::new(Vec::new()));
        let observed = received.clone();

        let retained = DispatchMessage::from(()).dispatch(|()| {
            nautilus_common::runner::get_time_event_sender().send(TimeEventMessage::new(
                TimeEvent::new("disposal".into(), UUID4::new(), 17.into(), 23.into()),
                TimeEventCallback::RustLocal(Rc::new(move |_| {
                    observed.borrow_mut().push("delivered");
                })),
            ));

            external.then(|| DispatchMessage::new((), std::thread::current().id()))
        });

        if let Some(retained) = &retained {
            assert!(retained.is_rooted());
        }

        assert_eq!(actor::clear_callbacks(), Err(CallbackDispatchError::Active));

        if fatal {
            crate::dispatch::tests::latch_callback_failure();
        }

        node.dispose();

        assert!(node.runner.is_none());
        assert!(received.borrow().is_empty());
        assert_eq!(Rc::strong_count(&received), 1);
        assert_eq!(
            actor::callback_failure(),
            (fatal && external).then_some(CallbackDispatchError::DeliveryUnwound)
        );
        assert_eq!(
            actor::clear_callbacks(),
            if external {
                Err(CallbackDispatchError::Active)
            } else {
                Ok(())
            }
        );

        logging_sync_to_disk().unwrap();
        let output = std::fs::read_to_string(directory.join("disposal.log")).unwrap();
        drop(retained);
        node.dispose();

        assert_eq!(actor::callback_failure(), None);
        assert_eq!(actor::clear_callbacks(), Ok(()));
        drop(node);
        std::fs::remove_dir_all(directory).unwrap();

        let errors: Vec<_> = output
            .lines()
            .filter(|line| line.contains("[ERROR]"))
            .filter_map(|line| {
                line.split_once(".nautilus_live::node: ")
                    .map(|(_, text)| text)
            })
            .collect();

        let mut expected = Vec::new();
        if fatal {
            expected.push(
                "Callback dispatch failed before disposal cleanup: Callback delivery unwound",
            );
        }

        if external {
            expected.push(
                "Failed to clear callback dispatch during disposal: Callback work or access is still active",
            );
        }

        assert_eq!(errors, expected);
    }

    #[rstest]
    fn test_try_dispose_reports_hook_failure_after_releasing_components() {
        let mut node = LiveNode::build("ComponentDisposalNode".to_string(), None).unwrap();
        let first = ActorId::from("DISPOSE-FIRST");
        let second = ActorId::from("DISPOSE-SECOND");
        let calls = Rc::new(RefCell::new(Vec::new()));

        for id in [first, second] {
            node.add_actor(DisposalActor {
                core: DataActorCore::new(DataActorConfig {
                    actor_id: Some(id),
                    ..Default::default()
                }),
                calls: Rc::clone(&calls),
                fail: id == first,
            })
            .unwrap();
        }

        assert!(node.has_runner());
        let error = node.try_dispose().unwrap_err();

        assert_eq!(
            error.to_string(),
            "Error disposing trader: Failed to dispose trader components: DISPOSE-FIRST: disposal hook failed",
        );
        assert_eq!(*calls.borrow(), [first, second]);
        assert_eq!(Rc::strong_count(&calls), 1);
        assert!(node.kernel.trader().borrow().actor_ids().is_empty());
        assert_eq!(node.state(), NodeState::Stopped);
        assert!(!node.has_runner());

        node.try_dispose().unwrap();

        assert_eq!(*calls.borrow(), [first, second]);
    }

    #[rstest]
    fn test_add_actor_releases_trader_borrow_before_publishing_ready() {
        use nautilus_common::{enums::ComponentState, messages::system::ComponentStateChanged};
        use nautilus_model::identifiers::ComponentId;

        let mut node = LiveNode::build("AddActorReadyNode".to_string(), None).unwrap();
        let actor_id = ActorId::from("READY-LIVE-ACTOR");
        let trader = node.kernel.trader().clone();
        let observed = Rc::new(RefCell::new(Vec::new()));
        let observed_cb = Rc::clone(&observed);
        msgbus::subscribe_any(
            MessagingSwitchboard::component_state_changed_pattern(Some(ComponentId::from(
                actor_id,
            ))),
            ShareableMessageHandler::from_typed(move |event: &ComponentStateChanged| {
                observed_cb
                    .borrow_mut()
                    .push((event.state, trader.borrow().state()));
            }),
            None,
        );

        node.add_actor(DisposalActor {
            core: DataActorCore::new(DataActorConfig {
                actor_id: Some(actor_id),
                ..Default::default()
            }),
            calls: Rc::new(RefCell::new(Vec::new())),
            fail: false,
        })
        .unwrap();

        assert_eq!(
            *observed.borrow(),
            vec![(ComponentState::Ready, ComponentState::PreInitialized)]
        );
        node.try_dispose().unwrap();
    }

    #[rstest]
    #[tokio::test]
    async fn test_live_run_aborts_and_stops_children_when_queued_startup_observer_faults_trader() {
        use nautilus_common::{component::component_state, nautilus_actor};
        use nautilus_model::identifiers::ComponentId;

        #[derive(Debug)]
        struct FaultingLiveObserver {
            core: DataActorCore,
            trader: Rc<RefCell<Trader>>,
            trader_component_id: ComponentId,
        }

        nautilus_actor!(FaultingLiveObserver);

        impl DataActor for FaultingLiveObserver {
            fn on_start(&mut self) -> anyhow::Result<()> {
                self.subscribe_component_state(Some(self.trader_component_id), None);
                Ok(())
            }

            fn on_component_state(&mut self, event: &ComponentStateChanged) -> anyhow::Result<()> {
                if event.state == ComponentState::Running {
                    self.trader.borrow_mut().fault()?;
                }

                Ok(())
            }
        }

        let config = LiveNodeConfig {
            delay_post_stop: Duration::ZERO,
            ..Default::default()
        };

        let mut node = LiveNode::build("QueuedLiveFaultNode".to_string(), Some(config)).unwrap();
        let observer_id = ActorId::from("LIVE-FAULT-OBS");
        let child_id = ActorId::from("LIVE-FAULT-CHILD");
        let trader = node.kernel.trader().clone();
        let trader_component_id = trader.borrow().component_id();

        node.add_actor(FaultingLiveObserver {
            core: DataActorCore::new(DataActorConfig {
                actor_id: Some(observer_id),
                ..Default::default()
            }),
            trader: trader.clone(),
            trader_component_id,
        })
        .unwrap();

        node.add_actor(DisposalActor {
            core: DataActorCore::new(DataActorConfig {
                actor_id: Some(child_id),
                ..Default::default()
            }),
            calls: Rc::new(RefCell::new(Vec::new())),
            fail: false,
        })
        .unwrap();

        let err = node.run().await.unwrap_err();
        assert!(err.to_string().contains("RUNNING"), "{err:#}");
        assert_eq!(trader.borrow().state(), ComponentState::Faulted);
        assert_eq!(
            component_state(&observer_id.inner()).unwrap(),
            ComponentState::Stopped
        );
        assert_eq!(
            component_state(&child_id.inner()).unwrap(),
            ComponentState::Stopped
        );
        node.try_dispose().unwrap();
    }

    #[rstest]
    #[case::faulted(true, ComponentState::Faulted)]
    #[case::degraded(false, ComponentState::Stopped)]
    #[tokio::test]
    async fn test_live_run_stops_children_immediately_when_runtime_leaves_running(
        #[case] fault_trader: bool,
        #[case] expected_final_trader_state: ComponentState,
    ) {
        use std::time::Instant;

        use nautilus_common::{component::component_state, nautilus_actor, timer::TimeEvent};
        use nautilus_core::UnixNanos;
        use nautilus_trading::{
            nautilus_strategy,
            strategy::{StrategyConfig, StrategyCore},
        };

        #[derive(Debug)]
        struct RuntimeTransitionActor {
            core: DataActorCore,
            trader: Rc<RefCell<Trader>>,
            fault_trader: bool,
            transitioned_at: Rc<RefCell<Option<Instant>>>,
        }

        nautilus_actor!(RuntimeTransitionActor);

        impl DataActor for RuntimeTransitionActor {
            fn on_start(&mut self) -> anyhow::Result<()> {
                let alert_ns = UnixNanos::from(self.clock().timestamp_ns().as_u64() + 10_000_000);
                self.clock().set_time_alert_ns(
                    "trigger_trader_transition",
                    alert_ns,
                    None,
                    None,
                )?;
                Ok(())
            }

            fn on_time_event(&mut self, _event: &TimeEvent) -> anyhow::Result<()> {
                *self.transitioned_at.borrow_mut() = Some(Instant::now());

                if self.fault_trader {
                    self.trader.borrow_mut().fault()?;
                } else {
                    self.trader.borrow_mut().degrade()?;
                }

                Ok(())
            }
        }

        #[derive(Debug)]
        struct StopTimingStrategy {
            core: StrategyCore,
            stopped_at: Rc<RefCell<Option<Instant>>>,
        }

        nautilus_strategy!(StopTimingStrategy);

        impl DataActor for StopTimingStrategy {
            fn on_stop(&mut self) -> anyhow::Result<()> {
                *self.stopped_at.borrow_mut() = Some(Instant::now());
                Ok(())
            }
        }

        let delay_post_stop = Duration::from_millis(300);

        let config = LiveNodeConfig {
            delay_post_stop,
            ..Default::default()
        };

        let mut node =
            LiveNode::build("RuntimeTraderTransitionNode".to_string(), Some(config)).unwrap();
        let actor_id = ActorId::from("RUNTIME-TRANSITION-ACTOR");
        let strategy_id = StrategyId::from("RUNTIME-TRANSITION-STRAT-001");
        let trader = node.kernel.trader().clone();
        let transitioned_at = Rc::new(RefCell::new(None));
        let stopped_at = Rc::new(RefCell::new(None));

        node.add_actor(RuntimeTransitionActor {
            core: DataActorCore::new(DataActorConfig {
                actor_id: Some(actor_id),
                ..Default::default()
            }),
            trader: trader.clone(),
            fault_trader,
            transitioned_at: transitioned_at.clone(),
        })
        .unwrap();

        node.add_strategy(StopTimingStrategy {
            core: StrategyCore::new(StrategyConfig {
                strategy_id: Some(strategy_id),
                ..Default::default()
            }),
            stopped_at: stopped_at.clone(),
        })
        .unwrap();

        node.run().await.unwrap();

        let transitioned_at = transitioned_at
            .borrow()
            .expect("runtime transition timer must have fired");
        let stopped_at = stopped_at
            .borrow()
            .expect("strategy on_stop must have run during shutdown");

        // Child strategy must stop immediately at shutdown initiation, well before `delay_post_stop`
        assert!(
            stopped_at.saturating_duration_since(transitioned_at) < delay_post_stop / 2,
            "strategy stopped too late: {:?} vs delay_post_stop {:?}",
            stopped_at.saturating_duration_since(transitioned_at),
            delay_post_stop,
        );
        assert_eq!(trader.borrow().state(), expected_final_trader_state);
        assert_eq!(
            component_state(&actor_id.inner()).unwrap(),
            ComponentState::Stopped
        );
        assert_eq!(
            component_state(&strategy_id.inner()).unwrap(),
            ComponentState::Stopped
        );
        node.try_dispose().unwrap();
    }

    #[derive(Debug)]
    struct DisposalActor {
        core: DataActorCore,
        calls: Rc<RefCell<Vec<ActorId>>>,
        fail: bool,
    }

    nautilus_actor!(DisposalActor);

    impl DataActor for DisposalActor {
        fn on_dispose(&mut self) -> anyhow::Result<()> {
            self.calls.borrow_mut().push(self.core.actor_id());
            anyhow::ensure!(!self.fail, "disposal hook failed");
            Ok(())
        }
    }

    #[tokio::test]
    async fn test_dispose_releases_stop_generated_callback_roots() {
        actor::clear_callbacks().unwrap();

        let config = LiveNodeConfig {
            exec_engine: crate::config::LiveExecutionEngineConfig {
                reconciliation: false,
                ..Default::default()
            },
            timeout_connection: Duration::ZERO,
            timeout_reconciliation: Duration::ZERO,
            timeout_portfolio: Duration::ZERO,
            ..Default::default()
        };

        let mut node =
            LiveNode::build("StopCallbackDisposalNode".to_string(), Some(config)).unwrap();
        let received = Rc::new(RefCell::new(Vec::new()));
        node.add_actor(StopCallbackActor {
            core: DataActorCore::new(DataActorConfig {
                actor_id: Some(ActorId::from("STOP-CALLBACK")),
                ..Default::default()
            }),
            received: received.clone(),
        })
        .unwrap();

        node.start().await.unwrap();

        assert!(node.kernel.trader().borrow().is_running());
        assert_eq!(actor::clear_callbacks(), Ok(()));

        node.dispose();

        assert_eq!(*received.borrow(), ["stop", "queued"]);
        assert_eq!(Rc::strong_count(&received), 1);
        assert!(node.runner.is_none());
        assert!(node.kernel.trader().borrow().is_disposed());
        assert_eq!(node.state(), NodeState::Stopped);
        assert_eq!(actor::clear_callbacks(), Ok(()));
    }

    #[derive(Debug)]
    struct StopCallbackActor {
        core: DataActorCore,
        received: Rc<RefCell<Vec<&'static str>>>,
    }

    nautilus_actor!(StopCallbackActor);

    impl DataActor for StopCallbackActor {
        fn on_stop(&mut self) -> anyhow::Result<()> {
            self.received.borrow_mut().push("stop");
            let received = self.received.clone();
            DispatchMessage::from(()).dispatch(|()| {
                nautilus_common::runner::get_time_event_sender().send(TimeEventMessage::new(
                    TimeEvent::new("stop-disposal".into(), UUID4::new(), 31.into(), 37.into()),
                    TimeEventCallback::RustLocal(Rc::new(move |_| {
                        received.borrow_mut().push("delivered");
                    })),
                ));
            });

            let clear_result = actor::clear_callbacks();
            anyhow::ensure!(
                clear_result == Err(CallbackDispatchError::Active),
                "Expected active callback roots during stop, received {clear_result:?}"
            );
            self.received.borrow_mut().push("queued");
            Ok(())
        }
    }

    #[rstest]
    fn test_runner_metrics_queue_depths_use_receiver_lengths() {
        let (time_tx, time_evt_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_, system_evt_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_, system_cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (exec_evt_tx, exec_evt_rx) = tokio::sync::mpsc::unbounded_channel();
        let (exec_cmd_tx, exec_cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (data_evt_tx, data_evt_rx) = tokio::sync::mpsc::unbounded_channel();
        let (data_cmd_tx, data_cmd_rx) = tokio::sync::mpsc::unbounded_channel();

        let mut channels = AsyncRunnerChannels {
            time_evt_rx,
            system_evt_rx,
            system_cmd_rx,
            exec_evt_rx,
            exec_cmd_rx,
            data_evt_rx,
            data_cmd_rx,
        };

        let metrics = RunnerMetrics::default();

        time_tx.send(stub_time_event_handler().into()).unwrap();

        for _ in 0..2 {
            exec_evt_tx.send(stub_account_event().into()).unwrap();
        }

        for _ in 0..3 {
            exec_cmd_tx
                .send(stub_trading_command_message().into())
                .unwrap();
        }

        for _ in 0..4 {
            data_evt_tx.send(stub_data_event().into()).unwrap();
        }

        for _ in 0..5 {
            data_cmd_tx.send(stub_data_command().into()).unwrap();
        }

        let receivers = RunnerReceivers::new(&mut channels, &metrics);
        metrics.publish_queue_depths(receivers.queue_depths(), Duration::from_nanos(25));
        let snapshot = metrics.snapshot();

        assert_eq!(snapshot.time_events.queue_depth, 1);
        assert_eq!(snapshot.exec_events.queue_depth, 2);
        assert_eq!(snapshot.exec_commands.queue_depth, 3);
        assert_eq!(snapshot.data_events.queue_depth, 4);
        assert_eq!(snapshot.data_commands.queue_depth, 5);
        assert_eq!(snapshot.elapsed_ns, 25);
    }

    #[rstest]
    fn test_record_runner_dispatch_updates_selected_channel() {
        let metrics = RunnerMetrics::default();
        let dispatch_start = dst::time::Instant::now();
        let metrics_start = dispatch_start
            .checked_sub(Duration::from_micros(1))
            .expect("test instant should support a one-microsecond lookback");

        record_runner_dispatch(
            &metrics,
            SystemChannel::DataCommands,
            dispatch_start,
            metrics_start,
        );
        let snapshot = metrics.snapshot();

        assert_eq!(snapshot.time_events.dispatched, 0);
        assert_eq!(snapshot.exec_events.dispatched, 0);
        assert_eq!(snapshot.exec_commands.dispatched, 0);
        assert_eq!(snapshot.data_events.dispatched, 0);
        assert_eq!(snapshot.data_commands.dispatched, 1);
        assert_eq!(
            snapshot.data_commands.last_dispatch_at_ns,
            snapshot.elapsed_ns
        );
        assert_eq!(
            snapshot.data_commands.dispatch_busy_ns,
            snapshot.dispatch_busy_ns
        );
        assert!(snapshot.dispatch_busy_ns < snapshot.elapsed_ns);
    }

    #[rstest]
    fn test_stream_processor_receives_unregistered_typed_payload() {
        let mut node = LiveNode::builder(TraderId::from("TRADER-001"), Environment::Sandbox)
            .unwrap()
            .build()
            .unwrap();
        let command = SubscribeCommand::Quotes(SubscribeQuotes::new(
            InstrumentId::from("AUD/USD.SIM"),
            Some(ClientId::from("EXTERNAL")),
            Some(Venue::from("SIM")),
            UUID4::from("00000000-0000-4000-8000-000000000001"),
            UnixNanos::from(1),
            None,
            None,
        ));
        let expected = serde_json::to_value(&command).unwrap();
        let received = Rc::new(RefCell::new(Vec::new()));
        let steps = Rc::new(RefCell::new(Vec::new()));
        let received_processor = received.clone();
        let first_steps = steps.clone();
        node.add_stream_processor(move |message| {
            let command = message
                .downcast_ref::<SubscribeCommand>()
                .expect("processor must receive the decoded concrete command");
            received_processor
                .borrow_mut()
                .push(serde_json::to_value(command).unwrap());
            first_steps.borrow_mut().push(1);
        });

        let second_steps = steps.clone();
        node.add_stream_processor(move |_| second_steps.borrow_mut().push(2));
        let republished = Rc::new(RefCell::new(Vec::new()));
        let republished_handler = republished.clone();
        let subscriber_steps = steps.clone();
        msgbus::subscribe_any(
            "external.test".into(),
            ShareableMessageHandler::from_typed(move |command: &SubscribeCommand| {
                republished_handler
                    .borrow_mut()
                    .push(serde_json::to_value(command).unwrap());
                subscriber_steps.borrow_mut().push(3);
            }),
            None,
        );

        let message = BusMessage::with_str_topic(
            "external.test",
            BusPayloadType::SubscribeCommand,
            Bytes::from(serde_json::to_vec(&command).unwrap()),
            SerializationEncoding::Json,
        );

        assert!(
            !msgbus::get_message_bus()
                .borrow()
                .is_streaming_type(BusPayloadType::SubscribeCommand)
        );
        node.process_external_msgbus_message(&message);

        assert_eq!(*received.borrow(), vec![expected.clone()]);
        assert_eq!(*steps.borrow(), vec![1, 2]);
        assert!(republished.borrow().is_empty());

        received.borrow_mut().clear();
        steps.borrow_mut().clear();
        msgbus::get_message_bus()
            .borrow_mut()
            .add_streaming_type(BusPayloadType::SubscribeCommand);
        node.process_external_msgbus_message(&message);

        assert_eq!(*received.borrow(), vec![expected.clone()]);
        assert_eq!(*republished.borrow(), vec![expected]);
        assert_eq!(*steps.borrow(), vec![1, 2, 3]);
        msgbus::get_message_bus().borrow_mut().dispose();
    }

    #[rstest]
    fn test_node_build_rejects_existing_node_preserving_account_delivery(
        #[values(false, true)] first_builder: bool,
        #[values(false, true)] second_builder: bool,
    ) {
        let config = LiveNodeConfig {
            trader_id: TraderId::from("PROBE-001"),
            ..Default::default()
        };

        let mut node = if first_builder {
            LiveNodeBuilder::from_config(config)
                .unwrap()
                .build()
                .unwrap()
        } else {
            LiveNode::build("Original".to_string(), Some(config)).unwrap()
        };

        let bus = msgbus::get_message_bus();

        let ExecutionEvent::Account(before) = stub_account_event() else {
            unreachable!()
        };

        get_exec_event_sender()
            .send(ExecutionEvent::Account(before.clone()))
            .unwrap();
        assert_eq!(node.drain_runner_pending(), 1);
        assert_eq!(
            node.kernel
                .cache
                .borrow()
                .account(&before.account_id)
                .unwrap()
                .last_event(),
            Some(before)
        );

        let result = if second_builder {
            LiveNodeBuilder::from_config(LiveNodeConfig::default())
                .unwrap()
                .build()
        } else {
            LiveNode::build("Extra".to_string(), None)
        };

        assert_eq!(
            result.unwrap_err().to_string(),
            "A LiveNode already exists or is being built in this process. Drop it before building another LiveNode"
        );

        let ExecutionEvent::Account(after) = stub_account_event() else {
            unreachable!()
        };

        get_exec_event_sender()
            .send(ExecutionEvent::Account(after.clone()))
            .unwrap();
        assert_eq!(node.drain_runner_pending(), 1);
        assert_eq!(node.trader_id(), TraderId::from("PROBE-001"));
        assert!(Rc::ptr_eq(&bus, &msgbus::get_message_bus()));
        assert_eq!(
            node.kernel
                .cache
                .borrow()
                .account(&after.account_id)
                .unwrap()
                .last_event(),
            Some(after)
        );
    }

    #[rstest]
    #[case::event(true)]
    #[case::command(false)]
    fn test_pending_drain_data_reports_progress(#[case] event: bool) {
        let mut pending = PendingEvents::default();
        assert!(pending.is_empty());

        if event {
            pending.data_evts.push(stub_data_event().into());
        } else {
            pending.data_cmds.push(stub_data_command().into());
        }

        assert!(!pending.is_empty());
        assert!(pending.drain_data());
        assert!(pending.is_empty());
        assert!(!pending.drain_data());
    }

    fn stub_system_command() -> SystemCommand {
        SystemCommand::ReconnectSocket(ReconnectSocket::new(
            TraderId::from("TRADER-001"),
            ClientId::from("POLYMARKET"),
            Ustr::from("polymarket-market-streams"),
            UnixNanos::default(),
        ))
    }

    #[rstest]
    fn test_flush_pending_data_drains_events_and_commands(
        #[values(false, true)] buffered_command: bool,
    ) {
        let (evt_tx, mut evt_rx) =
            tokio::sync::mpsc::unbounded_channel::<DispatchMessage<DataEvent>>();
        let (cmd_tx, mut cmd_rx) =
            tokio::sync::mpsc::unbounded_channel::<DispatchMessage<DataCommand>>();

        let mut pending = PendingEvents::default();
        pending.data_evts.push(stub_data_event().into());

        if buffered_command {
            pending.data_cmds.push(stub_data_command().into());
        }

        for _ in 0..2 {
            evt_tx.send(stub_data_event().into()).unwrap();
            cmd_tx.send(stub_data_command().into()).unwrap();
        }

        flush_pending_data(&mut pending, &mut evt_rx, &mut cmd_rx);

        assert!(pending.data_evts.is_empty());
        assert!(pending.data_cmds.is_empty());
        assert!(evt_rx.try_recv().is_err());
        assert!(cmd_rx.try_recv().is_err());
    }

    #[rstest]
    fn test_pending_system_events_stay_separate_from_data() {
        let mut pending = PendingEvents::default();

        let change = SocketStateChange::new(
            ClientId::from("BINANCE"),
            Some(Venue::from("BINANCE")),
            ustr::Ustr::from("binance-futures-market-streams"),
            SocketState::Connected,
        );

        pending
            .system_events
            .push(SystemEvent::SocketState(change).into());
        assert!(!pending.is_empty());
        let system_events = pending
            .take_system_events()
            .into_iter()
            .map(|message| message.dispatch(|value| value))
            .collect::<Vec<_>>();

        assert_eq!(system_events, vec![SystemEvent::SocketState(change)]);
        assert!(pending.is_empty());
    }

    #[rstest]
    fn test_pending_system_commands_stay_separate_from_data() {
        let mut pending = PendingEvents::default();
        let command = stub_system_command();

        pending.system_commands.push(command.into());
        assert!(!pending.is_empty());
        let system_commands = pending
            .take_system_commands()
            .into_iter()
            .map(|message| message.dispatch(|value| value))
            .collect::<Vec<_>>();

        assert_eq!(system_commands, vec![command]);
        assert!(pending.is_empty());
    }

    fn stub_time_event_handler() -> TimeEventMessage {
        use std::rc::Rc;

        use nautilus_common::{
            runner::TimeEventMessage,
            timer::{TimeEvent, TimeEventCallback},
        };
        use nautilus_core::{UUID4, UnixNanos};
        use ustr::Ustr;

        TimeEventMessage::new(
            TimeEvent::new(
                Ustr::from("test-timer"),
                UUID4::new(),
                UnixNanos::default(),
                UnixNanos::default(),
            ),
            TimeEventCallback::RustLocal(Rc::new(|_| {})),
        )
    }

    #[rstest]
    fn test_flush_all_pending_drains_buffered_channels() {
        let (time_tx, mut time_rx) =
            tokio::sync::mpsc::unbounded_channel::<DispatchMessage<TimeEventMessage>>();
        let (system_evt_tx, mut system_evt_rx) =
            tokio::sync::mpsc::unbounded_channel::<DispatchMessage<SystemEvent>>();
        let (system_cmd_tx, mut system_cmd_rx) =
            tokio::sync::mpsc::unbounded_channel::<DispatchMessage<SystemCommand>>();
        let (data_evt_tx, mut data_evt_rx) =
            tokio::sync::mpsc::unbounded_channel::<DispatchMessage<DataEvent>>();
        let (data_cmd_tx, mut data_cmd_rx) =
            tokio::sync::mpsc::unbounded_channel::<DispatchMessage<DataCommand>>();
        let (exec_evt_tx, mut exec_evt_rx) =
            tokio::sync::mpsc::unbounded_channel::<DispatchMessage<ExecutionEvent>>();
        let (exec_cmd_tx, mut exec_cmd_rx) =
            tokio::sync::mpsc::unbounded_channel::<DispatchMessage<TradingCommandMessage>>();

        let mut pending = PendingEvents::default();

        // Pre-load pending with data items
        pending.data_evts.push((stub_data_event()).into());
        pending.data_cmds.push(stub_data_command().into());

        // Pre-load all channel types
        time_tx.send((stub_time_event_handler()).into()).unwrap();

        let change = SocketStateChange::new(
            ClientId::from("BINANCE"),
            Some(Venue::from("BINANCE")),
            Ustr::from("binance-futures-market-streams"),
            SocketState::Connected,
        );

        system_evt_tx
            .send((SystemEvent::SocketState(change)).into())
            .unwrap();
        system_cmd_tx.send((stub_system_command()).into()).unwrap();
        data_evt_tx.send((stub_data_event()).into()).unwrap();
        data_cmd_tx.send(stub_data_command().into()).unwrap();
        exec_evt_tx.send((stub_exec_event()).into()).unwrap();
        exec_cmd_tx
            .send(stub_trading_command_message().into())
            .unwrap();

        let mut receivers = RunnerReceivers {
            time_evt: &mut time_rx,
            system_evt: &mut system_evt_rx,
            system_cmd: &mut system_cmd_rx,
            exec_evt: &mut exec_evt_rx,
            exec_cmd: &mut exec_cmd_rx,
            data_evt: &mut data_evt_rx,
            data_cmd: &mut data_cmd_rx,
            metrics: &RunnerMetrics::default(),
        };

        flush_all_pending(&mut pending, &mut receivers, || {});

        let system_events = pending
            .take_system_events()
            .into_iter()
            .map(|message| message.dispatch(|value| value))
            .collect::<Vec<_>>();
        let system_commands = pending
            .take_system_commands()
            .into_iter()
            .map(|message| message.dispatch(|value| value))
            .collect::<Vec<_>>();
        assert_eq!(system_events, vec![SystemEvent::SocketState(change)]);
        assert_eq!(system_commands, vec![stub_system_command()]);
        assert!(pending.data_evts.is_empty());
        assert!(pending.data_cmds.is_empty());
        assert!(pending.exec_evts.is_empty());
        assert!(pending.exec_cmds.is_empty());
        assert!(time_rx.try_recv().is_err());
        assert!(system_evt_rx.try_recv().is_err());
        assert!(system_cmd_rx.try_recv().is_err());
        assert!(data_evt_rx.try_recv().is_err());
        assert!(data_cmd_rx.try_recv().is_err());
        assert!(exec_evt_rx.try_recv().is_err());
        assert!(exec_cmd_rx.try_recv().is_err());
    }

    fn stub_order_event() -> ExecutionEvent {
        use nautilus_model::events::order::spec::OrderSubmittedSpec;

        ExecutionEvent::Order(OrderEventAny::Submitted(
            OrderSubmittedSpec::builder().build(),
        ))
    }

    fn stub_account_event() -> ExecutionEvent {
        use nautilus_core::{UUID4, UnixNanos};
        use nautilus_model::{
            enums::AccountType, events::account::state::AccountState, identifiers::AccountId,
        };

        ExecutionEvent::Account(AccountState::new(
            AccountId::from("TEST-001"),
            AccountType::Cash,
            vec![],
            vec![],
            true,
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        ))
    }

    #[rstest]
    fn test_flush_all_pending_preserves_execution_event_order() {
        let (_time_tx, mut time_rx) =
            tokio::sync::mpsc::unbounded_channel::<DispatchMessage<TimeEventMessage>>();
        let (_system_evt_tx, mut system_evt_rx) =
            tokio::sync::mpsc::unbounded_channel::<DispatchMessage<SystemEvent>>();
        let (_system_cmd_tx, mut system_cmd_rx) =
            tokio::sync::mpsc::unbounded_channel::<DispatchMessage<SystemCommand>>();
        let (_data_evt_tx, mut data_evt_rx) =
            tokio::sync::mpsc::unbounded_channel::<DispatchMessage<DataEvent>>();
        let (_data_cmd_tx, mut data_cmd_rx) =
            tokio::sync::mpsc::unbounded_channel::<DispatchMessage<DataCommand>>();
        let (exec_evt_tx, mut exec_evt_rx) =
            tokio::sync::mpsc::unbounded_channel::<DispatchMessage<ExecutionEvent>>();
        let (_exec_cmd_tx, mut exec_cmd_rx) =
            tokio::sync::mpsc::unbounded_channel::<DispatchMessage<TradingCommandMessage>>();

        let mut pending = PendingEvents::default();

        let received = Rc::new(RefCell::new(Vec::new()));
        let orders = received.clone();
        msgbus::register_order_event_endpoint(
            MessagingSwitchboard::exec_engine_process(),
            TypedIntoHandler::from(move |_: OrderEventAny| orders.borrow_mut().push("order")),
        );
        let reports = received.clone();
        msgbus::register_execution_report_endpoint(
            MessagingSwitchboard::exec_engine_reconcile_execution_report(),
            TypedIntoHandler::from(move |_: ExecutionReport| reports.borrow_mut().push("report")),
        );

        exec_evt_tx.send((stub_order_event()).into()).unwrap();
        exec_evt_tx.send((stub_exec_event()).into()).unwrap();
        exec_evt_tx.send((stub_order_event()).into()).unwrap();

        let mut receivers = RunnerReceivers {
            time_evt: &mut time_rx,
            system_evt: &mut system_evt_rx,
            system_cmd: &mut system_cmd_rx,
            exec_evt: &mut exec_evt_rx,
            exec_cmd: &mut exec_cmd_rx,
            data_evt: &mut data_evt_rx,
            data_cmd: &mut data_cmd_rx,
            metrics: &RunnerMetrics::default(),
        };

        flush_all_pending(&mut pending, &mut receivers, || {});

        assert_eq!(received.borrow().as_slice(), &["order", "report", "order"]);
        assert!(pending.exec_evts.is_empty());
        assert!(exec_evt_rx.try_recv().is_err());
    }

    #[rstest]
    #[tokio::test]
    async fn test_standalone_startup_failed_connect_leaves_data_and_late_reports_queued(
        #[values(false, true)] queued_instrument: bool,
    ) {
        let (release, gate) = tokio::sync::oneshot::channel();
        let (mut node, trace) = startup_execution_node(LiveNodeConfig::default(), gate);
        msgbus::register_order_event_endpoint(
            MessagingSwitchboard::exec_engine_process(),
            TypedIntoHandler::from(|_: OrderEventAny| {
                get_exec_event_sender().send(stub_exec_event()).unwrap();
            }),
        );

        let mut start = Box::pin(node.start());
        assert!(futures_util::poll!(&mut start).is_pending());

        if queued_instrument {
            get_data_event_sender().send(stub_data_event()).unwrap();
        }

        nautilus_common::runner::get_data_cmd_sender().execute(stub_data_command());
        drop(release);
        let error = start.await.unwrap_err();

        assert_eq!(
            error.to_string(),
            "Failed to connect execution clients: TEST"
        );
        assert_eq!(node.state(), NodeState::Stopped);
        assert!(trace.borrow().is_empty());
        assert_eq!(node.kernel.data_engine().data_count(), 0);
        assert_eq!(node.kernel.data_engine().command_count(), 0);
        node.drain_runner_pending();
        assert_eq!(
            node.kernel.data_engine().data_count(),
            u64::from(queued_instrument)
        );
        assert_eq!(node.kernel.data_engine().command_count(), 1);

        if queued_instrument {
            assert!(trace.borrow().is_empty());
            assert_eq!(node.drain_runner_pending(), 1);
        }

        assert_eq!(*trace.borrow(), ["report"]);
        node.dispose();
    }

    #[derive(Debug)]
    struct FailingStartActor {
        core: DataActorCore,
    }

    nautilus_actor!(FailingStartActor);

    impl DataActor for FailingStartActor {
        fn on_start(&mut self) -> anyhow::Result<()> {
            get_data_event_sender().send(stub_data_event()).unwrap();
            Err(anyhow::anyhow!("venue refused").context("actor startup failed"))
        }
    }

    #[rstest]
    #[case::standalone(false, 0)]
    #[case::hosted(true, 1)]
    #[tokio::test]
    async fn test_trader_start_failure_drains_data_only_in_run(
        #[case] hosted: bool,
        #[case] expected_count: u64,
    ) {
        let mut node = LiveNode::build("FailedTraderStart".to_string(), None).unwrap();
        node.add_actor(FailingStartActor {
            core: DataActorCore::new(DataActorConfig::default()),
        })
        .unwrap();

        let result = if hosted {
            node.run_with_mode(NodeRunMode::Hosted).await
        } else {
            node.start().await
        };

        let error = result.unwrap_err();
        assert_eq!(
            error.to_string(),
            "Failed to start trader: actor startup failed: venue refused"
        );
        assert_eq!(node.kernel.data_engine().data_count(), expected_count);
        node.dispose();
    }

    #[rstest]
    #[tokio::test]
    async fn test_integrated_startup_drains_request_failure_when_disconnect_fails(
        #[values(false, true)] failed: bool,
    ) {
        use nautilus_common::{
            messages::data::DataRequestFailed, msgbus::stubs::get_any_saving_handler,
        };

        let mut node = LiveNode::build("StartupData".to_string(), None).unwrap();
        node.config.timeout_disconnection = Duration::MAX;
        node.handle.set_starting();
        node.kernel.start_async().await;
        let (handler, received) = get_any_saving_handler::<DataRequestFailed>(None);
        msgbus::register_any(MessagingSwitchboard::data_engine_process(), handler);
        let request_id = UUID4::new();
        get_data_event_sender()
            .send(DataEvent::RequestFailed(DataRequestFailed {
                request_id,
                reason: "disconnected".to_string(),
                response: None,
            }))
            .unwrap();

        let startup = if failed {
            Err(anyhow::anyhow!("venue refused").context("connection failed"))
        } else {
            Ok(())
        };

        let error = node
            .abort_live_startup("Startup abort", startup, true)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("timeout_disconnection"));
        assert_eq!(
            error
                .to_string()
                .contains("connection failed: venue refused"),
            failed
        );
        let messages = received.get_messages();

        let [failure] = messages.as_slice() else {
            panic!("Expected one request failure, received {messages:?}");
        };

        assert_eq!(failure.request_id, request_id);
        assert_eq!(failure.reason, "disconnected");
        assert!(failure.response.is_none());
        node.dispose();
    }

    #[rstest]
    #[case::standalone(None)]
    #[case::hosted(Some(NodeRunMode::Hosted))]
    #[case::owned(Some(NodeRunMode::Owned))]
    #[tokio::test]
    async fn test_start_applies_queued_fill_before_returning(
        #[case] mode: Option<NodeRunMode>,
        #[values(false, true)] reconciliation: bool,
        #[values(false, true)] direct_fill_first: bool,
    ) {
        use nautilus_common::msgbus::stubs::get_any_saving_handler;

        let (mut node, _, fill) =
            position_fill_test_fixture("StartupQueuedFill", Quantity::from("0.5"));
        node.config.exec_engine.reconciliation = reconciliation;
        let client_order_id = fill.client_order_id.unwrap();
        let trade_id = fill.trade_id;
        let (handler, reports) = get_any_saving_handler::<FillReport>(None);
        msgbus::subscribe_any(
            MessagingSwitchboard::reconciliation_raw_fill_report_topic().into(),
            handler,
            None,
        );
        let sender = get_exec_event_sender();

        if direct_fill_first {
            let cache = node.kernel.cache.borrow();
            let order = cache.order(&client_order_id).unwrap();
            let instrument = cache.instrument(&fill.instrument_id).unwrap();
            let event = OrderFilledTestBuilder::new(&order, instrument)
                .trade_id(trade_id)
                .last_px(fill.last_px)
                .last_qty(fill.last_qty)
                .commission(fill.commission)
                .liquidity_side(fill.liquidity_side)
                .ts_event(fill.ts_event)
                .without_position_id()
                .build();
            sender.send(ExecutionEvent::Order(event)).unwrap();
        }

        sender
            .send(ExecutionEvent::Report(ExecutionReport::Fill(Box::new(
                fill.clone(),
            ))))
            .unwrap();

        match mode {
            Some(mode) => run_until_started(&mut node, mode).await,
            None => node.start().await.unwrap(),
        }

        assert_eq!(reports.get_messages(), [fill]);

        {
            let cache = node.kernel.cache.borrow();
            let order = cache.order(&client_order_id).unwrap();
            let position = cache.position(&order.position_id().unwrap()).unwrap();
            assert_eq!(order.filled_qty(), Quantity::from("1.5"));
            assert!(order.trade_ids().contains(&&trade_id));
            assert_eq!(position.quantity, Quantity::from("1.5"));
            assert!(position.trade_ids.contains(&trade_id));
        }

        if mode.is_none() {
            node.stop().await.unwrap();
        }

        node.dispose();
    }

    #[rstest]
    #[tokio::test]
    async fn test_startup_without_mass_status_leaves_callbacks_for_running_loop(
        #[values(false, true)] reconciliation: bool,
    ) {
        let (mut node, _, _) = reconciliation_turn_fixture("StartupCallbacks");
        node.config.exec_engine.reconciliation = reconciliation;
        register_actor(TurnActor);
        let trace = Rc::new(RefCell::new(Vec::new()));
        queue_turn_callback(&trace, || "response".to_string());

        node.perform_startup_reconciliation().await.unwrap();

        assert!(trace.borrow().is_empty());

        while drain_callback_batch().unwrap() {}
        assert_eq!(*trace.borrow(), ["response"]);
        node.dispose();
    }

    #[tokio::test]
    async fn test_startup_abort_preserves_execution_when_finalize_fails() {
        let (mut node, order, [submitted, accepted]) =
            reconciliation_turn_fixture("StartupAbortExecution");
        node.config.timeout_disconnection = Duration::MAX;
        node.handle.stop();
        node.pending
            .push_exec_event(ExecutionEvent::Order(submitted.clone()).into(), false);
        get_exec_event_sender()
            .send(ExecutionEvent::Order(accepted.clone()))
            .unwrap();

        let error = node.start().await.unwrap_err();

        assert!(error.to_string().contains("timeout_disconnection"));

        {
            let cache = node.kernel.cache.borrow();
            let order = cache.order(&order.client_order_id()).unwrap();
            let events = order.events();
            assert_eq!(&events[1..], [&submitted, &accepted]);
        }

        assert!(node.pending.is_empty());
        node.dispose();
    }

    #[rstest]
    fn test_flush_all_pending_routes_account_event_immediately() {
        let (_time_tx, mut time_rx) =
            tokio::sync::mpsc::unbounded_channel::<DispatchMessage<TimeEventMessage>>();
        let (_system_evt_tx, mut system_evt_rx) =
            tokio::sync::mpsc::unbounded_channel::<DispatchMessage<SystemEvent>>();
        let (_system_cmd_tx, mut system_cmd_rx) =
            tokio::sync::mpsc::unbounded_channel::<DispatchMessage<SystemCommand>>();
        let (_data_evt_tx, mut data_evt_rx) =
            tokio::sync::mpsc::unbounded_channel::<DispatchMessage<DataEvent>>();
        let (_data_cmd_tx, mut data_cmd_rx) =
            tokio::sync::mpsc::unbounded_channel::<DispatchMessage<DataCommand>>();
        let (exec_evt_tx, mut exec_evt_rx) =
            tokio::sync::mpsc::unbounded_channel::<DispatchMessage<ExecutionEvent>>();
        let (_exec_cmd_tx, mut exec_cmd_rx) =
            tokio::sync::mpsc::unbounded_channel::<DispatchMessage<TradingCommandMessage>>();

        let mut pending = PendingEvents::default();

        exec_evt_tx.send((stub_account_event()).into()).unwrap();

        let mut receivers = RunnerReceivers {
            time_evt: &mut time_rx,
            system_evt: &mut system_evt_rx,
            system_cmd: &mut system_cmd_rx,
            exec_evt: &mut exec_evt_rx,
            exec_cmd: &mut exec_cmd_rx,
            data_evt: &mut data_evt_rx,
            data_cmd: &mut data_cmd_rx,
            metrics: &RunnerMetrics::default(),
        };

        flush_all_pending(&mut pending, &mut receivers, || {});

        // Account events are forwarded immediately, never buffered in pending
        assert!(pending.exec_evts.is_empty());
        assert!(pending.exec_cmds.is_empty());
        assert!(exec_evt_rx.try_recv().is_err());
    }

    #[rstest]
    fn test_pending_drain_preserves_trading_command_target() {
        std::thread::spawn(|| {
            msgbus::get_message_bus().borrow_mut().dispose();
            let risk_commands = Rc::new(RefCell::new(Vec::new()));
            let exec_commands = Rc::new(RefCell::new(Vec::new()));

            let risk_commands_handler = risk_commands.clone();
            msgbus::register_trading_command_endpoint(
                MessagingSwitchboard::risk_engine_execute(),
                TypedIntoHandler::from(move |command: TradingCommand| {
                    risk_commands_handler.borrow_mut().push(command);
                }),
            );

            let exec_commands_handler = exec_commands.clone();
            msgbus::register_trading_command_endpoint(
                MessagingSwitchboard::exec_engine_execute(),
                TypedIntoHandler::from(move |command: TradingCommand| {
                    exec_commands_handler.borrow_mut().push(command);
                }),
            );

            let mut pending = PendingEvents::default();
            pending.exec_cmds.push(
                TradingCommandMessage::new(
                    MessagingSwitchboard::risk_engine_execute(),
                    TradingCommand::QueryAccount(QueryAccount::new(
                        TraderId::from("TESTER-001"),
                        None,
                        AccountId::from("TEST-001"),
                        UUID4::new(),
                        UnixNanos::default(),
                        None,
                        None,
                        None,
                    )),
                )
                .into(),
            );

            assert!(!pending.is_empty());
            pending.drain(AsyncRunner::handle_exec_event, || {});

            assert!(pending.is_empty());
            assert_eq!(risk_commands.borrow().len(), 1);
            assert!(matches!(
                &risk_commands.borrow()[0],
                TradingCommand::QueryAccount(_)
            ));
            assert_eq!(exec_commands.borrow().as_slice(), &[]);
        })
        .join()
        .unwrap();
    }

    #[rstest]
    #[case(stub_exec_event)]
    #[case(stub_order_event)]
    fn test_pending_is_empty_false_with_exec_event(#[case] make_event: fn() -> ExecutionEvent) {
        let mut pending = PendingEvents::default();
        pending.push_exec_event(make_event().into(), true);
        assert!(!pending.is_empty());
    }

    fn stub_submitted_batch_event() -> ExecutionEvent {
        use nautilus_model::{
            events::{OrderSubmittedBatch, order::spec::OrderSubmittedSpec},
            identifiers::ClientOrderId,
        };

        let events = vec![
            OrderSubmittedSpec::builder()
                .client_order_id(ClientOrderId::from("O-001"))
                .build(),
            OrderSubmittedSpec::builder()
                .client_order_id(ClientOrderId::from("O-002"))
                .build(),
        ];

        ExecutionEvent::OrderSubmittedBatch(OrderSubmittedBatch::new(events))
    }

    fn stub_canceled_batch_event() -> ExecutionEvent {
        use nautilus_model::{
            events::{OrderCanceledBatch, order::spec::OrderCanceledSpec},
            identifiers::ClientOrderId,
        };

        let events = vec![
            OrderCanceledSpec::builder()
                .client_order_id(ClientOrderId::from("O-001"))
                .build(),
            OrderCanceledSpec::builder()
                .client_order_id(ClientOrderId::from("O-002"))
                .build(),
        ];

        ExecutionEvent::OrderCanceledBatch(OrderCanceledBatch::new(events))
    }

    #[rstest]
    #[case::submitted(stub_submitted_batch_event, OrderEventType::Submitted, ["O-001", "O-002"])]
    #[case::accepted(stub_accepted_batch_event, OrderEventType::Accepted, ["O-017", "O-023"])]
    #[case::canceled(stub_canceled_batch_event, OrderEventType::Canceled, ["O-001", "O-002"])]
    #[tokio::test]
    async fn test_startup_dispatches_buffered_order_and_batch_at_flush(
        #[case] make_event: fn() -> ExecutionEvent,
        #[case] event_type: OrderEventType,
        #[case] client_order_ids: [&str; 2],
        #[values(false, true)] batch_during_connect: bool,
    ) {
        let runner = AsyncRunner::new();
        runner.bind_senders();
        let sender = get_exec_event_sender();
        let mut channels = runner.take_channels();

        let mut receivers = RunnerReceivers {
            time_evt: &mut channels.time_evt_rx,
            system_evt: &mut channels.system_evt_rx,
            system_cmd: &mut channels.system_cmd_rx,
            exec_evt: &mut channels.exec_evt_rx,
            exec_cmd: &mut channels.exec_cmd_rx,
            data_evt: &mut channels.data_evt_rx,
            data_cmd: &mut channels.data_cmd_rx,
            metrics: &RunnerMetrics::default(),
        };

        let received = Rc::new(RefCell::new(Vec::new()));
        msgbus::register_order_event_endpoint(
            MessagingSwitchboard::exec_engine_process(),
            TypedIntoHandler::from({
                let received = received.clone();
                move |event: OrderEventAny| {
                    received
                        .borrow_mut()
                        .push((event.event_type(), event.client_order_id()));
                }
            }),
        );

        let buffered = ClientOrderId::from("O-BUFFERED");
        let submitted = OrderSubmittedSpec::builder()
            .client_order_id(buffered)
            .build();
        sender
            .send(ExecutionEvent::Order(OrderEventAny::Submitted(submitted)))
            .unwrap();

        let trailing = ClientOrderId::from("O-TRAILING");

        let send_batch_and_fill = || {
            sender.send(make_event()).unwrap();
            let fill = OrderFilledSpec::builder().client_order_id(trailing).build();
            sender
                .send(ExecutionEvent::Order(OrderEventAny::Filled(fill)))
                .unwrap();
        };

        if batch_during_connect {
            send_batch_and_fill();
        }

        let mut pending = PendingEvents::default();

        {
            let (connected, connection) = tokio::sync::oneshot::channel();
            let connecting =
                drive_with_event_buffering(connection, &mut pending, &mut receivers, true);
            tokio::pin!(connecting);
            assert!(futures_util::poll!(&mut connecting).is_pending());
            connected.send(()).unwrap();
            connecting.await.unwrap();
        }

        assert!(receivers.exec_evt.is_empty());
        assert!(received.borrow().is_empty());

        if !batch_during_connect {
            send_batch_and_fill();
        }

        flush_all_pending(&mut pending, &mut receivers, || {});

        let received = received.borrow();
        assert_eq!(
            received
                .iter()
                .map(|(event_type, id)| (event_type, *id))
                .collect::<Vec<_>>(),
            [
                (&OrderEventType::Submitted, buffered),
                (&event_type, ClientOrderId::from(client_order_ids[0])),
                (&event_type, ClientOrderId::from(client_order_ids[1])),
                (&OrderEventType::Filled, trailing),
            ]
        );
        assert!(pending.is_empty());
        assert!(channels.exec_evt_rx.try_recv().is_err());
    }

    #[rstest]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(start_paused = true)
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_submission_confirmation_prevents_duplicate_tracking(
        #[values(false, true)] report_confirmation: bool,
        #[values(false, true)] exhausted: bool,
    ) {
        let (mut node, order, _) = venue_evidence_node(SubmissionRecoveryPolicy::RetainUnresolved);
        let client_order_id = order.client_order_id();
        let account_id = AccountId::from("TEST-001");
        let venue_order_id = VenueOrderId::from("V-VENUE-EVIDENCE");
        node.process_exec_event(ExecutionEvent::Order(OrderEventAny::PendingUpdate(
            OrderPendingUpdateSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(order.strategy_id())
                .instrument_id(order.instrument_id())
                .client_order_id(client_order_id)
                .account_id(account_id)
                .build(),
        )));
        advance_clock(Duration::from_millis(101)).await;
        assert_eq!(node.exec_manager.check_inflight_orders().queries.len(), 1);

        if exhausted {
            advance_clock(Duration::from_millis(101)).await;
            let result = node.exec_manager.check_inflight_orders();
            assert!(result.events.is_empty());
            assert!(result.queries.is_empty());
            assert_eq!(
                node.exec_manager
                    .take_submission_recovery_exhaustions()
                    .len(),
                1
            );
        }

        if report_confirmation {
            node.process_exec_event(ExecutionEvent::Report(ExecutionReport::Order(Box::new(
                OrderStatusReport::new(
                    account_id,
                    order.instrument_id(),
                    Some(client_order_id),
                    venue_order_id,
                    Some(order.order_side()),
                    order.order_type(),
                    order.time_in_force(),
                    OrderStatus::Submitted,
                    order.quantity(),
                    Quantity::zero(3),
                    UnixNanos::default(),
                    UnixNanos::default(),
                    UnixNanos::default(),
                    None,
                )
                .with_price(order.price().unwrap()),
            ))));
            node.exec_manager
                .register_submission(order.init_event(), Some(ClientId::from("OTHER")));
            advance_clock(Duration::from_millis(101)).await;
            let result = node.exec_manager.check_inflight_orders();
            assert!(result.queries.is_empty());
            assert!(result.events.is_empty());
        }

        let mut update = OrderUpdatedSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(order.instrument_id())
            .client_order_id(client_order_id)
            .account_id(account_id)
            .quantity(order.quantity())
            .price(order.price().unwrap())
            .build();

        if !report_confirmation {
            update.venue_order_id = Some(venue_order_id);
        }

        node.process_exec_event(ExecutionEvent::Order(OrderEventAny::Updated(update)));
        assert_eq!(
            node.kernel
                .cache
                .borrow()
                .order(&client_order_id)
                .unwrap()
                .status(),
            OrderStatus::Submitted
        );

        for _ in 0..3 {
            node.exec_manager
                .register_submission(order.init_event(), Some(ClientId::from("OTHER")));
            advance_clock(Duration::from_millis(101)).await;
            let result = node.exec_manager.check_inflight_orders();
            assert!(result.queries.is_empty());
            assert!(result.events.is_empty());
            assert!(
                node.exec_manager
                    .take_submission_recovery_exhaustions()
                    .is_empty()
            );
        }
    }

    #[rstest]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(start_paused = true)
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_submission_report_confirmation_preserves_later_command_budget(
        #[values(false, true)] cancel: bool,
        #[values(false, true)] later_fill: bool,
        #[values(false, true)] repeated_report: bool,
        #[values(
            SubmissionRecoveryPolicy::ResolveLocally,
            SubmissionRecoveryPolicy::RetainUnresolved
        )]
        policy: SubmissionRecoveryPolicy,
    ) {
        let (mut node, order, instrument) = venue_evidence_node(policy);
        let client_order_id = order.client_order_id();
        let account_id = AccountId::from("TEST-001");
        let venue_order_id = VenueOrderId::from("V-VENUE-EVIDENCE");
        node.process_exec_event(ExecutionEvent::Order(OrderEventAny::PendingUpdate(
            OrderPendingUpdateSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(order.strategy_id())
                .instrument_id(order.instrument_id())
                .client_order_id(client_order_id)
                .account_id(account_id)
                .build(),
        )));
        node.exec_manager
            .register_inflight(client_order_id, UUID4::new());
        advance_clock(Duration::from_millis(101)).await;
        assert_eq!(node.exec_manager.check_inflight_orders().queries.len(), 1);
        let report = ExecutionReport::Order(Box::new(
            OrderStatusReport::new(
                account_id,
                order.instrument_id(),
                Some(client_order_id),
                venue_order_id,
                Some(order.order_side()),
                order.order_type(),
                order.time_in_force(),
                OrderStatus::Submitted,
                order.quantity(),
                Quantity::zero(3),
                UnixNanos::default(),
                UnixNanos::default(),
                UnixNanos::default(),
                None,
            )
            .with_price(order.price().unwrap()),
        ));
        node.process_exec_event(ExecutionEvent::Report(report.clone()));
        advance_clock(Duration::from_millis(101)).await;
        let result = node.exec_manager.check_inflight_orders();
        assert!(result.events.is_empty());
        assert!(result.queries.is_empty());

        node.process_exec_event(ExecutionEvent::Order(OrderEventAny::Updated(
            OrderUpdatedSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(order.strategy_id())
                .instrument_id(order.instrument_id())
                .client_order_id(client_order_id)
                .account_id(account_id)
                .quantity(order.quantity())
                .price(order.price().unwrap())
                .build(),
        )));

        let pending = if cancel {
            OrderEventAny::PendingCancel(
                OrderPendingCancelSpec::builder()
                    .trader_id(order.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(order.instrument_id())
                    .client_order_id(client_order_id)
                    .account_id(account_id)
                    .build(),
            )
        } else {
            OrderEventAny::PendingUpdate(
                OrderPendingUpdateSpec::builder()
                    .trader_id(order.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(order.instrument_id())
                    .client_order_id(client_order_id)
                    .account_id(account_id)
                    .build(),
            )
        };

        node.process_exec_event(ExecutionEvent::Order(pending));
        node.exec_manager
            .register_inflight(client_order_id, UUID4::new());

        if repeated_report {
            node.process_exec_event(ExecutionEvent::Report(report));
        }

        advance_clock(Duration::from_millis(50)).await;

        if later_fill {
            let cached = node
                .kernel
                .cache
                .borrow()
                .order_owned(&client_order_id)
                .unwrap();

            let OrderEventAny::Filled(mut fill) = OrderFilledTestBuilder::new(&cached, &instrument)
                .last_qty(Quantity::from("0.400"))
                .last_px(order.price().unwrap())
                .commission(Money::from("0 USDT"))
                .without_position_id()
                .build()
            else {
                unreachable!()
            };

            fill.venue_order_id = venue_order_id;
            node.process_exec_event(ExecutionEvent::Order(OrderEventAny::Filled(fill)));
        }

        let early = node.exec_manager.check_inflight_orders();
        assert!(early.events.is_empty());
        assert!(early.queries.is_empty());
        advance_clock(Duration::from_millis(51)).await;
        let first = node.exec_manager.check_inflight_orders();
        assert_eq!(first.queries.len(), usize::from(!repeated_report));
        assert!(first.events.is_empty());
        advance_clock(Duration::from_millis(101)).await;
        let second = node.exec_manager.check_inflight_orders();
        assert!(second.queries.is_empty());

        if repeated_report {
            assert!(second.events.is_empty());
        } else {
            assert_command_timeout_event(&second.events, client_order_id, policy, cancel);
        }

        assert!(
            node.exec_manager
                .take_submission_recovery_exhaustions()
                .is_empty()
        );
    }

    #[rstest]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(start_paused = true)
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_confirmed_submission_command_dispatch_starts_own_budget(
        #[values(false, true)] report_confirmation: bool,
        #[values(false, true)] cancel: bool,
        #[values(false, true)] batch: bool,
        #[values(false, true)] pending_before_dispatch: bool,
        #[values(false, true)] missing_order_check: bool,
        #[values(
            SubmissionRecoveryPolicy::ResolveLocally,
            SubmissionRecoveryPolicy::RetainUnresolved
        )]
        policy: SubmissionRecoveryPolicy,
    ) {
        let (mut node, order, instrument) = venue_evidence_node_with_config(
            crate::config::LiveExecutionEngineConfig {
                reconciliation: true,
                inflight_check_threshold_ms: 100,
                inflight_check_retries: 2,
                open_check_threshold_ms: 5_000,
                open_check_open_only: !missing_order_check,
                open_check_lookback_mins: None,
                open_check_missing_retries: 5,
                single_order_query_delay_ms: 0,
                submission_recovery_policy: policy,
                ..Default::default()
            },
            OrderType::Limit,
            true,
        );

        let client_order_id = order.client_order_id();
        let client_id = ClientId::from("TEST-EVIDENCE");
        let account_id = AccountId::from("TEST-001");
        let venue_order_id = VenueOrderId::from("V-VENUE-EVIDENCE");
        node.kernel
            .exec_engine
            .borrow_mut()
            .register_client(Box::new(StubExecutionClient::new(
                client_id,
                account_id,
                instrument.id().venue,
                OmsType::Netting,
                None,
            )))
            .unwrap();

        // Consume part of the original submission budget before venue confirmation
        advance_clock(Duration::from_millis(101)).await;
        assert_eq!(node.exec_manager.check_inflight_orders().queries.len(), 1);

        if report_confirmation {
            node.process_exec_event(ExecutionEvent::Order(OrderEventAny::PendingUpdate(
                OrderPendingUpdateSpec::builder()
                    .trader_id(order.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(order.instrument_id())
                    .client_order_id(client_order_id)
                    .account_id(account_id)
                    .build(),
            )));
            node.process_exec_event(ExecutionEvent::Report(ExecutionReport::Order(Box::new(
                OrderStatusReport::new(
                    account_id,
                    order.instrument_id(),
                    Some(client_order_id),
                    venue_order_id,
                    Some(order.order_side()),
                    order.order_type(),
                    order.time_in_force(),
                    OrderStatus::Submitted,
                    order.quantity(),
                    Quantity::zero(3),
                    UnixNanos::default(),
                    UnixNanos::default(),
                    UnixNanos::default(),
                    None,
                )
                .with_price(order.price().unwrap()),
            ))));
        }

        let mut update = OrderUpdatedSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(order.instrument_id())
            .client_order_id(client_order_id)
            .account_id(account_id)
            .quantity(order.quantity())
            .price(order.price().unwrap())
            .build();

        if !report_confirmation {
            update.venue_order_id = Some(venue_order_id);
        }

        node.process_exec_event(ExecutionEvent::Order(OrderEventAny::Updated(update)));
        assert_eq!(
            node.kernel
                .cache
                .borrow()
                .order(&client_order_id)
                .unwrap()
                .status(),
            OrderStatus::Submitted,
        );
        advance_clock(Duration::from_millis(101)).await;
        let confirmed = node.exec_manager.check_inflight_orders();
        assert!(confirmed.queries.is_empty());
        assert!(confirmed.events.is_empty());

        let pending = if cancel {
            OrderEventAny::PendingCancel(
                OrderPendingCancelSpec::builder()
                    .trader_id(order.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(order.instrument_id())
                    .client_order_id(client_order_id)
                    .account_id(account_id)
                    .build(),
            )
        } else {
            OrderEventAny::PendingUpdate(
                OrderPendingUpdateSpec::builder()
                    .trader_id(order.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(order.instrument_id())
                    .client_order_id(client_order_id)
                    .account_id(account_id)
                    .build(),
            )
        };

        let command = venue_evidence_command(&order, cancel, batch);

        if pending_before_dispatch {
            node.process_exec_event(ExecutionEvent::Order(pending.clone()));
        }

        node.process_exec_command(DispatchMessage::from(TradingCommandMessage::new(
            MessagingSwitchboard::exec_engine_execute(),
            command,
        )));
        advance_clock(Duration::from_millis(50)).await;

        if missing_order_check {
            let engine = node.kernel.exec_engine.borrow();
            let clients = engine.get_all_clients();
            let check = node
                .exec_manager
                .prepare_open_order_report_check(UUID4::new(), &clients);
            assert_eq!(check.filtered_orders.len(), 1);
            let missing = node.exec_manager.reconcile_open_order_reports(
                &check,
                Vec::new(),
                &IndexSet::from([client_id]),
                &IndexSet::new(),
                &clients,
            );
            assert!(missing.events.is_empty());
            assert!(missing.targeted_queries.is_empty());
            assert_eq!(
                node.exec_manager.recon_check_retry_count(&client_order_id),
                1
            );
        }

        let early = node.exec_manager.check_inflight_orders();
        assert!(early.queries.is_empty());
        assert!(early.events.is_empty());

        if !pending_before_dispatch {
            // The queued pending event must not be needed to register the command,
            // nor shift its timeout start from dispatch to event application.
            assert_eq!(
                node.kernel
                    .cache
                    .borrow()
                    .order(&client_order_id)
                    .unwrap()
                    .status(),
                OrderStatus::Submitted,
            );
            node.process_exec_event(ExecutionEvent::Order(pending));
        }

        if policy == SubmissionRecoveryPolicy::RetainUnresolved {
            node.exec_manager
                .register_submission(order.init_event(), Some(client_id));
        }

        advance_clock(Duration::from_millis(51)).await;
        let first = node.exec_manager.check_inflight_orders();
        assert_eq!(first.queries.len(), 1);
        assert!(
            matches!(&first.queries[0], TradingCommand::QueryOrder(query)
            if query.client_order_id == client_order_id)
        );
        assert!(first.events.is_empty());
        advance_clock(Duration::from_millis(101)).await;
        let exhausted = node.exec_manager.check_inflight_orders();
        assert!(exhausted.queries.is_empty());
        assert_command_timeout_event(&exhausted.events, client_order_id, policy, cancel);
        assert!(
            node.exec_manager
                .take_submission_recovery_exhaustions()
                .is_empty()
        );
        node.process_reconciliation_events(&exhausted.events);

        let expected_status = match policy {
            SubmissionRecoveryPolicy::ResolveLocally => OrderStatus::Canceled,
            SubmissionRecoveryPolicy::RetainUnresolved => OrderStatus::Submitted,
        };

        assert_eq!(
            node.kernel
                .cache
                .borrow()
                .order(&client_order_id)
                .unwrap()
                .status(),
            expected_status,
        );
    }

    #[rstest]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(start_paused = true)
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_submission_command_report_cleanup_matches_default(
        #[values(OrderStatus::Submitted, OrderStatus::PartiallyFilled)] report_status: OrderStatus,
        #[values(
            SubmissionRecoveryPolicy::ResolveLocally,
            SubmissionRecoveryPolicy::RetainUnresolved
        )]
        policy: SubmissionRecoveryPolicy,
    ) {
        let (mut node, order, instrument) = venue_evidence_node(policy);
        let client_order_id = order.client_order_id();
        let client_id = ClientId::from("TEST-EVIDENCE");
        let account_id = AccountId::from("TEST-001");
        let venue_order_id = VenueOrderId::from("V-VENUE-EVIDENCE");
        node.kernel
            .exec_engine
            .borrow_mut()
            .register_client(Box::new(StubExecutionClient::new(
                client_id,
                account_id,
                instrument.id().venue,
                OmsType::Netting,
                None,
            )))
            .unwrap();
        node.process_exec_event(ExecutionEvent::Order(TestOrderEventStubs::accepted(
            &order,
            account_id,
            venue_order_id,
        )));
        node.process_exec_command(DispatchMessage::from(TradingCommandMessage::new(
            MessagingSwitchboard::exec_engine_execute(),
            venue_evidence_command(&order, true, false),
        )));
        node.process_exec_event(ExecutionEvent::Order(OrderEventAny::PendingCancel(
            OrderPendingCancelSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(order.strategy_id())
                .instrument_id(order.instrument_id())
                .client_order_id(client_order_id)
                .account_id(account_id)
                .venue_order_id(venue_order_id)
                .build(),
        )));
        advance_clock(Duration::from_millis(101)).await;
        let first = node.exec_manager.check_inflight_orders();
        assert_eq!(first.queries.len(), 1);
        assert!(first.events.is_empty());

        let filled_qty = if report_status == OrderStatus::PartiallyFilled {
            Quantity::from("0.400")
        } else {
            Quantity::zero(3)
        };

        let report = OrderStatusReport::new(
            account_id,
            order.instrument_id(),
            Some(client_order_id),
            venue_order_id,
            Some(order.order_side()),
            order.order_type(),
            order.time_in_force(),
            report_status,
            order.quantity(),
            filled_qty,
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        )
        .with_price(order.price().unwrap())
        .with_avg_px(dec!(100.00));
        node.process_exec_event(ExecutionEvent::Report(ExecutionReport::Order(Box::new(
            report,
        ))));
        advance_clock(Duration::from_millis(101)).await;
        let exhausted = node.exec_manager.check_inflight_orders();

        assert!(exhausted.queries.is_empty());
        assert!(exhausted.events.is_empty());
        assert!(
            node.exec_manager
                .take_submission_recovery_exhaustions()
                .is_empty()
        );
        let cache = node.kernel.cache.borrow();
        let cached = cache.order_ref(&client_order_id).unwrap();
        assert_eq!(cached.status(), OrderStatus::PendingCancel);
        assert_eq!(cached.filled_qty(), filled_qty);
    }

    #[rstest]
    #[case::retained(SubmissionRecoveryPolicy::RetainUnresolved, OrderStatus::Triggered)]
    #[case::resolved_locally(SubmissionRecoveryPolicy::ResolveLocally, OrderStatus::Canceled)]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(start_paused = true)
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_pending_cancel_timeout_after_trigger(
        #[case] policy: SubmissionRecoveryPolicy,
        #[case] expected_status: OrderStatus,
        #[values(false, true)] native_trigger: bool,
    ) {
        let (mut node, order, _) = pending_cancel_node(policy, OrderType::StopLimit);
        let client_order_id = order.client_order_id();

        if native_trigger {
            node.process_exec_event(ExecutionEvent::Order(triggered_event(&order)));
        }

        advance_clock(Duration::from_millis(101)).await;
        let first = node.exec_manager.check_inflight_orders();
        assert_eq!(first.queries.len(), 1);
        assert!(first.events.is_empty());

        let report = triggered_report(&order, Quantity::zero(3));
        node.process_exec_event(ExecutionEvent::Report(ExecutionReport::Order(Box::new(
            report,
        ))));
        let pending = node
            .kernel
            .cache
            .borrow()
            .order_owned(&client_order_id)
            .unwrap();
        assert_eq!(pending.status(), OrderStatus::PendingCancel);
        assert_eq!(pending.is_triggered(), Some(true));

        advance_clock(Duration::from_millis(101)).await;
        let exhausted = node.exec_manager.check_inflight_orders();
        assert!(exhausted.queries.is_empty());
        assert_eq!(exhausted.events.len(), 1);
        node.process_reconciliation_events(&exhausted.events);

        let cache = node.kernel.cache.borrow();
        let resolved = cache.order_ref(&client_order_id).unwrap();
        assert_eq!(resolved.status(), expected_status);
        assert_eq!(resolved.is_triggered(), Some(true));
        assert_eq!(
            resolved
                .events()
                .iter()
                .filter(|event| matches!(event, OrderEventAny::Triggered(_)))
                .count(),
            1
        );
    }

    #[rstest]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(start_paused = true)
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_triggered_report_ends_market_stop_cancel_timeout(
        #[values(
            SubmissionRecoveryPolicy::RetainUnresolved,
            SubmissionRecoveryPolicy::ResolveLocally
        )]
        policy: SubmissionRecoveryPolicy,
    ) {
        let (mut node, order, _) = pending_cancel_node(policy, OrderType::StopMarket);

        advance_clock(Duration::from_millis(101)).await;
        let first = node.exec_manager.check_inflight_orders();
        assert_eq!(first.queries.len(), 1);

        let report = triggered_report(&order, Quantity::zero(3));
        node.process_exec_event(ExecutionEvent::Report(ExecutionReport::Order(Box::new(
            report,
        ))));
        advance_clock(Duration::from_millis(101)).await;
        let later = node.exec_manager.check_inflight_orders();

        assert!(later.queries.is_empty());
        assert!(later.events.is_empty(), "found {:?}", later.events);
        let cache = node.kernel.cache.borrow();
        let cached = cache.order_ref(&order.client_order_id()).unwrap();
        assert_eq!(cached.status(), OrderStatus::PendingCancel);
    }

    #[rstest]
    fn test_triggered_report_during_pending_cancel_applies_companion_fill() {
        let (mut node, order, instrument) = pending_cancel_node(
            SubmissionRecoveryPolicy::RetainUnresolved,
            OrderType::StopLimit,
        );
        node.process_exec_event(ExecutionEvent::Order(triggered_event(&order)));
        let filled_qty = Quantity::from("0.400");
        let report = triggered_report(&order, filled_qty);

        let fill = FillReport::new(
            report.account_id,
            instrument.id(),
            report.venue_order_id,
            TradeId::from("T-COMPANION"),
            order.order_side(),
            filled_qty,
            order.price().unwrap(),
            Money::zero(instrument.quote_currency()),
            LiquiditySide::Taker,
            report.client_order_id,
            None,
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        );

        let mut mass_status = ExecutionMassStatus::new(
            ClientId::from("TEST-EVIDENCE"),
            report.account_id,
            instrument.id().venue,
            UnixNanos::default(),
            None,
        );

        mass_status.add_order_reports(vec![report]);
        mass_status.add_fill_reports(vec![fill]);

        let result = node
            .exec_manager
            .reconcile_execution_mass_status(&mass_status, &node.kernel.exec_engine);

        assert!(
            matches!(
                result.events.as_slice(),
                [OrderEventAny::Filled(event)]
                    if event.trade_id == TradeId::from("T-COMPANION")
                        && event.last_qty == filled_qty
            ),
            "found {:?}",
            result.events
        );
    }

    fn pending_cancel_node(
        policy: SubmissionRecoveryPolicy,
        order_type: OrderType,
    ) -> (LiveNode, OrderAny, InstrumentAny) {
        let (mut node, order, instrument) = venue_evidence_node_with_order_type(policy, order_type);
        let account_id = AccountId::from("TEST-001");
        let venue_order_id = VenueOrderId::from("V-VENUE-EVIDENCE");
        node.kernel
            .exec_engine
            .borrow_mut()
            .register_client(Box::new(StubExecutionClient::new(
                ClientId::from("TEST-EVIDENCE"),
                account_id,
                instrument.id().venue,
                OmsType::Netting,
                None,
            )))
            .unwrap();
        node.process_exec_event(ExecutionEvent::Order(TestOrderEventStubs::accepted(
            &order,
            account_id,
            venue_order_id,
        )));
        node.process_exec_command(DispatchMessage::from(TradingCommandMessage::new(
            MessagingSwitchboard::exec_engine_execute(),
            venue_evidence_command(&order, true, false),
        )));
        node.process_exec_event(ExecutionEvent::Order(OrderEventAny::PendingCancel(
            OrderPendingCancelSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(order.strategy_id())
                .instrument_id(order.instrument_id())
                .client_order_id(order.client_order_id())
                .account_id(account_id)
                .venue_order_id(venue_order_id)
                .build(),
        )));
        (node, order, instrument)
    }

    fn triggered_event(order: &OrderAny) -> OrderEventAny {
        OrderEventAny::Triggered(
            OrderTriggeredSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(order.strategy_id())
                .instrument_id(order.instrument_id())
                .client_order_id(order.client_order_id())
                .account_id(AccountId::from("TEST-001"))
                .venue_order_id(VenueOrderId::from("V-VENUE-EVIDENCE"))
                .build(),
        )
    }

    fn triggered_report(order: &OrderAny, filled_qty: Quantity) -> OrderStatusReport {
        let mut report = OrderStatusReport::new(
            AccountId::from("TEST-001"),
            order.instrument_id(),
            Some(order.client_order_id()),
            VenueOrderId::from("V-VENUE-EVIDENCE"),
            Some(order.order_side()),
            order.order_type(),
            order.time_in_force(),
            OrderStatus::Triggered,
            order.quantity(),
            filled_qty,
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        );

        report.price = order.price();
        report.trigger_price = order.trigger_price();
        report
    }

    #[rstest]
    #[case::accepted_modify(false, "accepted")]
    #[case::accepted_cancel(true, "accepted")]
    #[case::accepted_batch_modify(false, "accepted_batch")]
    #[case::accepted_batch_cancel(true, "accepted_batch")]
    #[case::updated_cancel(true, "updated")]
    #[case::triggered_cancel(true, "triggered")]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(start_paused = true)
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_submission_acknowledgement_retires_overlapping_command_recovery(
        #[case] cancel: bool,
        #[case] evidence: &str,
        #[values(false, true)] batch: bool,
        #[values(false, true)] report_first: bool,
        #[values(
            SubmissionRecoveryPolicy::ResolveLocally,
            SubmissionRecoveryPolicy::RetainUnresolved
        )]
        policy: SubmissionRecoveryPolicy,
    ) {
        use nautilus_model::events::order::spec::OrderTriggeredSpec;

        let triggered = evidence == "triggered";
        let order_type = if triggered {
            OrderType::StopLimit
        } else {
            OrderType::Limit
        };

        let (mut node, order, instrument) = venue_evidence_node_with_order_type(policy, order_type);
        let client_order_id = order.client_order_id();
        let account_id = AccountId::from("TEST-001");
        let venue_order_id = VenueOrderId::from("V-VENUE-EVIDENCE");
        node.kernel
            .exec_engine
            .borrow_mut()
            .register_client(Box::new(StubExecutionClient::new(
                ClientId::from("TEST-EVIDENCE"),
                account_id,
                instrument.id().venue,
                OmsType::Netting,
                None,
            )))
            .unwrap();
        advance_clock(Duration::from_millis(101)).await;
        assert_eq!(node.exec_manager.check_inflight_orders().queries.len(), 1);

        if triggered || report_first {
            // Evidence can overtake a different, queued command intent
            let previous_pending = if cancel {
                OrderEventAny::PendingUpdate(
                    OrderPendingUpdateSpec::builder()
                        .trader_id(order.trader_id())
                        .strategy_id(order.strategy_id())
                        .instrument_id(order.instrument_id())
                        .client_order_id(client_order_id)
                        .account_id(account_id)
                        .build(),
                )
            } else {
                OrderEventAny::PendingCancel(
                    OrderPendingCancelSpec::builder()
                        .trader_id(order.trader_id())
                        .strategy_id(order.strategy_id())
                        .instrument_id(order.instrument_id())
                        .client_order_id(client_order_id)
                        .account_id(account_id)
                        .build(),
                )
            };

            node.process_exec_event(ExecutionEvent::Order(previous_pending));
        }

        advance_clock(Duration::from_millis(10)).await;
        node.process_exec_command(DispatchMessage::from(TradingCommandMessage::new(
            MessagingSwitchboard::exec_engine_execute(),
            venue_evidence_command(&order, cancel, batch),
        )));

        if report_first {
            let report = OrderStatusReport::new(
                account_id,
                instrument.id(),
                Some(client_order_id),
                venue_order_id,
                Some(order.order_side()),
                order.order_type(),
                order.time_in_force(),
                OrderStatus::Submitted,
                order.quantity(),
                Quantity::zero(3),
                UnixNanos::default(),
                UnixNanos::default(),
                UnixNanos::default(),
                None,
            )
            .with_price(order.price().unwrap());
            node.process_exec_event(ExecutionEvent::Report(ExecutionReport::Order(Box::new(
                report,
            ))));
            assert!(
                node.kernel
                    .cache
                    .borrow()
                    .order(&client_order_id)
                    .unwrap()
                    .venue_order_id()
                    .is_none()
            );
        }

        advance_clock(Duration::from_millis(40)).await;

        let acknowledgement = if triggered {
            OrderEventAny::Triggered(
                OrderTriggeredSpec::builder()
                    .trader_id(order.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(order.instrument_id())
                    .client_order_id(client_order_id)
                    .account_id(account_id)
                    .venue_order_id(venue_order_id)
                    .build(),
            )
        } else if evidence == "updated" {
            OrderEventAny::Updated(
                OrderUpdatedSpec::builder()
                    .trader_id(order.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(order.instrument_id())
                    .client_order_id(client_order_id)
                    .account_id(account_id)
                    .venue_order_id(venue_order_id)
                    .quantity(order.quantity())
                    .price(order.price().unwrap())
                    .build(),
            )
        } else {
            TestOrderEventStubs::accepted(&order, account_id, venue_order_id)
        };

        if evidence == "accepted_batch" {
            let OrderEventAny::Accepted(accepted) = acknowledgement else {
                unreachable!()
            };

            node.process_exec_event(ExecutionEvent::OrderAcceptedBatch(OrderAcceptedBatch::new(
                vec![accepted],
            )));
        } else {
            node.process_exec_event(ExecutionEvent::Order(acknowledgement));
        }

        assert_eq!(
            node.kernel
                .cache
                .borrow()
                .order(&client_order_id)
                .unwrap()
                .status(),
            match evidence {
                "triggered" => OrderStatus::Triggered,
                "updated" => OrderStatus::Submitted,
                _ => OrderStatus::Accepted,
            }
        );
        advance_clock(Duration::from_millis(20)).await;

        let pending = if cancel {
            OrderEventAny::PendingCancel(
                OrderPendingCancelSpec::builder()
                    .trader_id(order.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(order.instrument_id())
                    .client_order_id(client_order_id)
                    .account_id(account_id)
                    .build(),
            )
        } else {
            OrderEventAny::PendingUpdate(
                OrderPendingUpdateSpec::builder()
                    .trader_id(order.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(order.instrument_id())
                    .client_order_id(client_order_id)
                    .account_id(account_id)
                    .build(),
            )
        };

        node.process_exec_event(ExecutionEvent::Order(pending));
        let early = node.exec_manager.check_inflight_orders();
        assert!(early.queries.is_empty());
        assert!(early.events.is_empty());
        advance_clock(Duration::from_millis(41)).await;
        let first = node.exec_manager.check_inflight_orders();
        // The default does not clear inflight tracking on Triggered events.
        let recover_command =
            triggered && !report_first && policy == SubmissionRecoveryPolicy::ResolveLocally;
        assert_eq!(first.queries.len(), usize::from(recover_command));
        assert!(first.events.is_empty());
        advance_clock(Duration::from_millis(101)).await;
        let exhausted = node.exec_manager.check_inflight_orders();
        assert!(exhausted.queries.is_empty());
        assert!(
            node.exec_manager
                .take_submission_recovery_exhaustions()
                .is_empty()
        );

        if recover_command {
            assert!(
                matches!(&exhausted.events[..], [OrderEventAny::Canceled(event)]
                if event.client_order_id == client_order_id)
            );
        } else {
            assert!(exhausted.events.is_empty());
        }
    }

    #[rstest]
    #[case::submission_only(None, false)]
    #[case::modify(Some(false), false)]
    #[case::cancel(Some(true), false)]
    #[case::batch_modify(Some(false), true)]
    #[case::batch_cancel(Some(true), true)]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(start_paused = true)
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_unconfirmed_submission_bulk_confirmation_before_registration(
        #[case] cancel: Option<bool>,
        #[case] batch: bool,
        #[values(false, true)] missing_order_check: bool,
        #[values(
            SubmissionRecoveryPolicy::ResolveLocally,
            SubmissionRecoveryPolicy::RetainUnresolved
        )]
        policy: SubmissionRecoveryPolicy,
    ) {
        let (mut node, order, instrument) = venue_evidence_node_with_config(
            crate::config::LiveExecutionEngineConfig {
                reconciliation: true,
                inflight_check_threshold_ms: 100,
                inflight_check_retries: 2,
                open_check_threshold_ms: 1,
                open_check_open_only: false,
                open_check_lookback_mins: None,
                open_check_missing_retries: 5,
                single_order_query_delay_ms: 0,
                submission_recovery_policy: policy,
                ..Default::default()
            },
            OrderType::Limit,
            false,
        );

        let client_order_id = order.client_order_id();
        let client_id = ClientId::from("TEST-EVIDENCE");
        let account_id = AccountId::from("TEST-001");
        node.kernel
            .exec_engine
            .borrow_mut()
            .register_client(Box::new(StubExecutionClient::new(
                client_id,
                account_id,
                instrument.id().venue,
                OmsType::Netting,
                None,
            )))
            .unwrap();
        let queries = Rc::new(RefCell::new(Vec::new()));

        let client = OrderReportClient {
            client_id,
            report: OrderStatusReport::new(
                account_id,
                instrument.id(),
                Some(client_order_id),
                VenueOrderId::from("V-VENUE-EVIDENCE"),
                Some(order.order_side()),
                order.order_type(),
                order.time_in_force(),
                OrderStatus::Submitted,
                order.quantity(),
                Quantity::zero(3),
                UnixNanos::default(),
                UnixNanos::default(),
                UnixNanos::default(),
                None,
            )
            .with_price(order.price().unwrap()),
            targeted: false,
            queries: queries.clone(),
        };

        advance_clock(Duration::from_millis(2)).await;
        let events = node.exec_manager.check_open_orders(&[&client]).await;
        assert!(events.is_empty());
        assert_eq!(*queries.borrow(), vec!["bulk"]);
        assert_eq!(
            node.kernel
                .cache
                .borrow()
                .order(&client_order_id)
                .unwrap()
                .status(),
            OrderStatus::Submitted
        );
        advance_clock(Duration::from_millis(2)).await;

        if missing_order_check {
            let engine = node.kernel.exec_engine.borrow();
            let clients = engine.get_all_clients();
            let check = node
                .exec_manager
                .prepare_open_order_report_check(UUID4::new(), &clients);
            assert_eq!(check.filtered_orders.len(), 1);
            let missing = node.exec_manager.reconcile_open_order_reports(
                &check,
                Vec::new(),
                &IndexSet::from([client_id]),
                &IndexSet::new(),
                &clients,
            );
            assert!(missing.events.is_empty());
            assert!(missing.targeted_queries.is_empty());
            assert_eq!(
                node.exec_manager.recon_check_retry_count(&client_order_id),
                1
            );
        }

        node.exec_manager
            .register_submission(order.init_event(), Some(client_id));
        advance_clock(Duration::from_millis(101)).await;
        let duplicate = node.exec_manager.check_inflight_orders();
        assert!(duplicate.events.is_empty());
        assert_eq!(
            duplicate.queries.len(),
            usize::from(policy == SubmissionRecoveryPolicy::ResolveLocally)
        );

        if let Some(cancel) = cancel {
            node.process_exec_command(DispatchMessage::from(TradingCommandMessage::new(
                MessagingSwitchboard::exec_engine_execute(),
                venue_evidence_command(&order, cancel, batch),
            )));

            let pending = if cancel {
                OrderEventAny::PendingCancel(
                    OrderPendingCancelSpec::builder()
                        .trader_id(order.trader_id())
                        .strategy_id(order.strategy_id())
                        .instrument_id(order.instrument_id())
                        .client_order_id(client_order_id)
                        .account_id(account_id)
                        .build(),
                )
            } else {
                OrderEventAny::PendingUpdate(
                    OrderPendingUpdateSpec::builder()
                        .trader_id(order.trader_id())
                        .strategy_id(order.strategy_id())
                        .instrument_id(order.instrument_id())
                        .client_order_id(client_order_id)
                        .account_id(account_id)
                        .build(),
                )
            };

            node.process_exec_event(ExecutionEvent::Order(pending));
        }

        advance_clock(Duration::from_millis(101)).await;
        let first = node.exec_manager.check_inflight_orders();
        assert_eq!(first.queries.len(), usize::from(cancel.is_some()));

        if cancel.is_none() && policy == SubmissionRecoveryPolicy::ResolveLocally {
            assert!(matches!(&first.events[..], [OrderEventAny::Rejected(event)]
                if event.client_order_id == client_order_id));
        } else {
            assert!(first.events.is_empty());
        }

        node.process_reconciliation_events(&first.events);
        advance_clock(Duration::from_millis(101)).await;
        let exhausted = node.exec_manager.check_inflight_orders();
        assert!(exhausted.queries.is_empty());

        if let Some(cancel) = cancel {
            assert_command_timeout_event(&exhausted.events, client_order_id, policy, cancel);
        } else {
            assert!(exhausted.events.is_empty());
        }

        assert!(
            node.exec_manager
                .take_submission_recovery_exhaustions()
                .is_empty()
        );
    }

    fn assert_command_timeout_event(
        events: &[OrderEventAny],
        client_order_id: ClientOrderId,
        policy: SubmissionRecoveryPolicy,
        cancel: bool,
    ) {
        let [event] = events else {
            panic!("Expected one command timeout event, was {events:?}");
        };

        let is_expected = match (policy, cancel) {
            (SubmissionRecoveryPolicy::ResolveLocally, _) => {
                matches!(event, OrderEventAny::Canceled(_))
            }
            (SubmissionRecoveryPolicy::RetainUnresolved, true) => {
                matches!(event, OrderEventAny::CancelRejected(_))
            }
            (SubmissionRecoveryPolicy::RetainUnresolved, false) => {
                matches!(event, OrderEventAny::ModifyRejected(_))
            }
        };

        assert!(is_expected, "Unexpected command timeout event {event:?}");
        assert_eq!(event.client_order_id(), client_order_id);
    }

    #[rstest]
    #[case::submission_only(None, false)]
    #[case::modify(Some(false), false)]
    #[case::cancel(Some(true), false)]
    #[case::batch_modify(Some(false), true)]
    #[case::batch_cancel(Some(true), true)]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(start_paused = true)
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_unconfirmed_submission_query_report_confirms_before_exhaustion(
        #[case] cancel: Option<bool>,
        #[case] batch: bool,
        #[values(false, true)] targeted: bool,
        #[values(
            SubmissionRecoveryPolicy::ResolveLocally,
            SubmissionRecoveryPolicy::RetainUnresolved
        )]
        policy: SubmissionRecoveryPolicy,
    ) {
        let (mut node, order, instrument) = venue_evidence_node_with_config(
            crate::config::LiveExecutionEngineConfig {
                reconciliation: true,
                inflight_check_threshold_ms: 100,
                inflight_check_retries: 2,
                open_check_threshold_ms: 1,
                open_check_open_only: false,
                open_check_lookback_mins: None,
                open_check_missing_retries: 1,
                single_order_query_delay_ms: 0,
                submission_recovery_policy: policy,
                ..Default::default()
            },
            OrderType::Limit,
            true,
        );

        let client_order_id = order.client_order_id();
        let client_id = ClientId::from("TEST-EVIDENCE");
        let account_id = AccountId::from("TEST-001");
        node.kernel
            .exec_engine
            .borrow_mut()
            .register_client(Box::new(StubExecutionClient::new(
                client_id,
                account_id,
                instrument.id().venue,
                OmsType::Netting,
                None,
            )))
            .unwrap();
        advance_clock(Duration::from_millis(101)).await;
        assert_eq!(node.exec_manager.check_inflight_orders().queries.len(), 1);
        advance_clock(Duration::from_millis(10)).await;

        if let Some(cancel) = cancel {
            node.process_exec_command(DispatchMessage::from(TradingCommandMessage::new(
                MessagingSwitchboard::exec_engine_execute(),
                venue_evidence_command(&order, cancel, batch),
            )));

            let pending = if cancel {
                OrderEventAny::PendingCancel(
                    OrderPendingCancelSpec::builder()
                        .trader_id(order.trader_id())
                        .strategy_id(order.strategy_id())
                        .instrument_id(order.instrument_id())
                        .client_order_id(client_order_id)
                        .account_id(account_id)
                        .build(),
                )
            } else {
                OrderEventAny::PendingUpdate(
                    OrderPendingUpdateSpec::builder()
                        .trader_id(order.trader_id())
                        .strategy_id(order.strategy_id())
                        .instrument_id(order.instrument_id())
                        .client_order_id(client_order_id)
                        .account_id(account_id)
                        .build(),
                )
            };

            node.process_exec_event(ExecutionEvent::Order(pending));
        }

        let queries = Rc::new(RefCell::new(Vec::new()));

        let client = OrderReportClient {
            client_id,
            report: OrderStatusReport::new(
                account_id,
                order.instrument_id(),
                Some(client_order_id),
                VenueOrderId::from("V-VENUE-EVIDENCE"),
                Some(order.order_side()),
                order.order_type(),
                order.time_in_force(),
                OrderStatus::Submitted,
                order.quantity(),
                Quantity::zero(3),
                UnixNanos::default(),
                UnixNanos::default(),
                UnixNanos::default(),
                None,
            )
            .with_price(order.price().unwrap()),
            targeted,
            queries: queries.clone(),
        };

        advance_clock(Duration::from_millis(40)).await;
        let events = node.exec_manager.check_open_orders(&[&client]).await;
        assert!(events.is_empty());
        assert_eq!(
            *queries.borrow(),
            if targeted {
                vec!["bulk", "targeted"]
            } else {
                vec!["bulk"]
            }
        );
        node.process_reconciliation_events(&events);
        advance_clock(Duration::from_millis(61)).await;
        let first = node.exec_manager.check_inflight_orders();
        let recover_command =
            cancel.is_some() && policy == SubmissionRecoveryPolicy::ResolveLocally;
        assert_eq!(first.queries.len(), usize::from(recover_command));

        if cancel.is_none() && policy == SubmissionRecoveryPolicy::ResolveLocally {
            assert!(matches!(&first.events[..], [OrderEventAny::Rejected(event)]
                if event.client_order_id == client_order_id));
        } else {
            assert!(first.events.is_empty());
        }

        node.process_reconciliation_events(&first.events);
        advance_clock(Duration::from_millis(101)).await;
        let exhausted = node.exec_manager.check_inflight_orders();
        assert!(exhausted.queries.is_empty());

        if recover_command {
            assert!(
                matches!(&exhausted.events[..], [OrderEventAny::Canceled(event)]
                if event.client_order_id == client_order_id)
            );
        } else {
            assert!(exhausted.events.is_empty());
        }

        assert!(
            node.exec_manager
                .take_submission_recovery_exhaustions()
                .is_empty()
        );
    }

    #[rstest]
    #[case::local_update_before_pending("updated")]
    #[case::modify_rejected_after_pending("modify_rejected")]
    #[case::cancel_rejected_after_pending("cancel_rejected")]
    #[case::modify_rejected_after_cancel_pending("modify_rejected_after_cancel_pending")]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(start_paused = true)
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_unconfirmed_submission_completed_command_does_not_revive_budget(
        #[case] completion: &str,
        #[values(
            SubmissionRecoveryPolicy::ResolveLocally,
            SubmissionRecoveryPolicy::RetainUnresolved
        )]
        policy: SubmissionRecoveryPolicy,
    ) {
        use nautilus_model::events::order::spec::{
            OrderCancelRejectedSpec, OrderModifyRejectedSpec,
        };

        let (mut node, order, instrument) = venue_evidence_node(policy);
        let client_order_id = order.client_order_id();
        let client_id = ClientId::from("TEST-EVIDENCE");
        let account_id = AccountId::from("TEST-001");
        let cancel = completion == "cancel_rejected";
        let later_cancel_pending = completion == "modify_rejected_after_cancel_pending";
        node.kernel
            .exec_engine
            .borrow_mut()
            .register_client(Box::new(StubExecutionClient::new(
                client_id,
                account_id,
                instrument.id().venue,
                OmsType::Netting,
                None,
            )))
            .unwrap();
        node.process_exec_command(DispatchMessage::from(TradingCommandMessage::new(
            MessagingSwitchboard::exec_engine_execute(),
            venue_evidence_command(&order, cancel, false),
        )));
        advance_clock(Duration::from_millis(10)).await;

        if completion != "updated" {
            let pending = if cancel {
                OrderEventAny::PendingCancel(
                    OrderPendingCancelSpec::builder()
                        .trader_id(order.trader_id())
                        .strategy_id(order.strategy_id())
                        .instrument_id(order.instrument_id())
                        .client_order_id(client_order_id)
                        .account_id(account_id)
                        .build(),
                )
            } else {
                OrderEventAny::PendingUpdate(
                    OrderPendingUpdateSpec::builder()
                        .trader_id(order.trader_id())
                        .strategy_id(order.strategy_id())
                        .instrument_id(order.instrument_id())
                        .client_order_id(client_order_id)
                        .account_id(account_id)
                        .build(),
                )
            };

            node.process_exec_event(ExecutionEvent::Order(pending));
        }

        if later_cancel_pending {
            // The cancel is pending in native state, but has not dispatched
            node.process_exec_event(ExecutionEvent::Order(OrderEventAny::PendingCancel(
                OrderPendingCancelSpec::builder()
                    .trader_id(order.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(order.instrument_id())
                    .client_order_id(client_order_id)
                    .account_id(account_id)
                    .build(),
            )));
        }

        advance_clock(Duration::from_millis(10)).await;

        let completed = match completion {
            "updated" => OrderEventAny::Updated(
                OrderUpdatedSpec::builder()
                    .trader_id(order.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(order.instrument_id())
                    .client_order_id(client_order_id)
                    .account_id(account_id)
                    .quantity(order.quantity())
                    .price(Price::from("101.00"))
                    .build(),
            ),
            "modify_rejected" | "modify_rejected_after_cancel_pending" => {
                OrderEventAny::ModifyRejected(
                    OrderModifyRejectedSpec::builder()
                        .trader_id(order.trader_id())
                        .strategy_id(order.strategy_id())
                        .instrument_id(order.instrument_id())
                        .client_order_id(client_order_id)
                        .account_id(account_id)
                        .build(),
                )
            }
            "cancel_rejected" => OrderEventAny::CancelRejected(
                OrderCancelRejectedSpec::builder()
                    .trader_id(order.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(order.instrument_id())
                    .client_order_id(client_order_id)
                    .account_id(account_id)
                    .build(),
            ),
            _ => unreachable!(),
        };

        node.process_exec_event(ExecutionEvent::Order(completed));
        assert_eq!(
            node.kernel
                .cache
                .borrow()
                .order(&client_order_id)
                .unwrap()
                .status(),
            if later_cancel_pending {
                OrderStatus::PendingCancel
            } else {
                OrderStatus::Submitted
            }
        );

        // A newer pending event is queued, but that command has not dispatched
        advance_clock(Duration::from_millis(10)).await;

        if !later_cancel_pending {
            node.process_exec_event(ExecutionEvent::Order(OrderEventAny::PendingUpdate(
                OrderPendingUpdateSpec::builder()
                    .trader_id(order.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(order.instrument_id())
                    .client_order_id(client_order_id)
                    .account_id(account_id)
                    .build(),
            )));
        }

        advance_clock(Duration::from_millis(10)).await;
        let cached = node
            .kernel
            .cache
            .borrow()
            .order_owned(&client_order_id)
            .unwrap();

        let OrderEventAny::Filled(mut fill) = OrderFilledTestBuilder::new(&cached, &instrument)
            .last_qty(Quantity::from("0.400"))
            .last_px(order.price().unwrap())
            .commission(Money::from("0 USDT"))
            .without_position_id()
            .build()
        else {
            unreachable!()
        };

        fill.venue_order_id = VenueOrderId::from("V-VENUE-EVIDENCE");
        node.process_exec_event(ExecutionEvent::Order(OrderEventAny::Filled(fill)));

        for _ in 0..3 {
            advance_clock(Duration::from_millis(101)).await;
            let result = node.exec_manager.check_inflight_orders();
            assert!(result.queries.is_empty());
            assert!(result.events.is_empty());
            assert!(
                node.exec_manager
                    .take_submission_recovery_exhaustions()
                    .is_empty()
            );
        }

        assert_eq!(
            node.kernel
                .cache
                .borrow()
                .order(&client_order_id)
                .unwrap()
                .status(),
            if later_cancel_pending {
                OrderStatus::PendingCancel
            } else {
                OrderStatus::PendingUpdate
            }
        );
    }

    #[rstest]
    #[case::wrong_account("account")]
    #[case::wrong_instrument("instrument")]
    #[case::conflicting_report_venue("report_venue")]
    #[case::unapplied_venue_update("update_venue")]
    #[case::local_update("local_update")]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(start_paused = true)
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_submission_confirmation_requires_matching_venue_evidence(#[case] invalid: &str) {
        let (mut node, order, _) = venue_evidence_node(SubmissionRecoveryPolicy::RetainUnresolved);
        let client_order_id = order.client_order_id();
        let account_id = AccountId::from("TEST-001");
        let venue_order_id = VenueOrderId::from("V-VENUE-EVIDENCE");

        if invalid.ends_with("venue") {
            insert_accepted_limit_order_in_node(
                &node,
                account_id,
                ClientId::from("TEST-EVIDENCE"),
                order.instrument_id(),
                ClientOrderId::from("O-OTHER"),
                venue_order_id,
            );
        }

        node.process_exec_event(ExecutionEvent::Order(OrderEventAny::PendingCancel(
            OrderPendingCancelSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(order.strategy_id())
                .instrument_id(order.instrument_id())
                .client_order_id(client_order_id)
                .account_id(account_id)
                .build(),
        )));
        advance_clock(Duration::from_millis(101)).await;
        assert_eq!(node.exec_manager.check_inflight_orders().queries.len(), 1);

        if invalid == "update_venue" || invalid == "local_update" {
            let mut updated = OrderUpdatedSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(order.strategy_id())
                .instrument_id(order.instrument_id())
                .client_order_id(client_order_id)
                .account_id(account_id)
                .quantity(order.quantity())
                .price(order.price().unwrap())
                .build();

            if invalid == "update_venue" {
                updated.venue_order_id = Some(venue_order_id);
            }

            node.process_exec_event(ExecutionEvent::Order(OrderEventAny::Updated(updated)));
        } else {
            let report = OrderStatusReport::new(
                if invalid == "account" {
                    AccountId::from("OTHER-001")
                } else {
                    account_id
                },
                if invalid == "instrument" {
                    InstrumentId::from("OTHER.BINANCE")
                } else {
                    order.instrument_id()
                },
                Some(client_order_id),
                venue_order_id,
                Some(order.order_side()),
                order.order_type(),
                order.time_in_force(),
                OrderStatus::Submitted,
                order.quantity(),
                Quantity::zero(3),
                UnixNanos::default(),
                UnixNanos::default(),
                UnixNanos::default(),
                None,
            )
            .with_price(order.price().unwrap());

            node.process_exec_event(ExecutionEvent::Report(ExecutionReport::Order(Box::new(
                report,
            ))));
        }

        assert!(
            node.kernel
                .cache
                .borrow()
                .order(&client_order_id)
                .unwrap()
                .venue_order_id()
                .is_none()
        );
        advance_clock(Duration::from_millis(101)).await;
        let result = node.exec_manager.check_inflight_orders();
        assert!(result.events.is_empty());
        assert!(result.queries.is_empty());
        let cached = node
            .kernel
            .cache
            .borrow()
            .order_owned(&client_order_id)
            .unwrap();
        assert_eq!(cached.status(), OrderStatus::PendingCancel);
        let diagnostics = node.exec_manager.take_submission_recovery_exhaustions();
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].client_order_id, client_order_id);
    }

    fn venue_evidence_command(order: &OrderAny, cancel: bool, batch: bool) -> TradingCommand {
        use nautilus_common::messages::execution::{
            BatchCancelOrders, BatchModifyOrders, CancelOrder, ModifyOrder,
        };

        let client_id = ClientId::from("TEST-EVIDENCE");
        let client_order_id = order.client_order_id();
        let venue_order_id = VenueOrderId::from("V-VENUE-EVIDENCE");

        if cancel {
            let cancel = CancelOrder::new(
                order.trader_id(),
                Some(client_id),
                order.strategy_id(),
                order.instrument_id(),
                client_order_id,
                Some(venue_order_id),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            );

            if batch {
                TradingCommand::CancelOrders(BatchCancelOrders::new(
                    order.trader_id(),
                    Some(client_id),
                    order.strategy_id(),
                    order.instrument_id(),
                    vec![cancel],
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                    None,
                ))
            } else {
                TradingCommand::CancelOrder(cancel)
            }
        } else {
            let modify = ModifyOrder::new(
                order.trader_id(),
                Some(client_id),
                order.strategy_id(),
                order.instrument_id(),
                client_order_id,
                Some(venue_order_id),
                None,
                Some(Price::from("101.00")),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            );

            if batch {
                TradingCommand::ModifyOrders(BatchModifyOrders::new(
                    order.trader_id(),
                    Some(client_id),
                    order.strategy_id(),
                    order.instrument_id(),
                    vec![modify],
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                    None,
                ))
            } else {
                TradingCommand::ModifyOrder(modify)
            }
        }
    }

    fn venue_evidence_node(
        policy: crate::execution::submission::SubmissionRecoveryPolicy,
    ) -> (LiveNode, OrderAny, InstrumentAny) {
        venue_evidence_node_with_order_type(policy, OrderType::Limit)
    }

    fn venue_evidence_node_with_order_type(
        policy: crate::execution::submission::SubmissionRecoveryPolicy,
        order_type: OrderType,
    ) -> (LiveNode, OrderAny, InstrumentAny) {
        venue_evidence_node_with_config(
            crate::config::LiveExecutionEngineConfig {
                reconciliation: true,
                inflight_check_threshold_ms: 100,
                inflight_check_retries: 2,
                open_check_threshold_ms: 5_000,
                single_order_query_delay_ms: 0,
                submission_recovery_policy: policy,
                ..Default::default()
            },
            order_type,
            true,
        )
    }

    pub(super) fn venue_evidence_node_with_config(
        exec_engine: crate::config::LiveExecutionEngineConfig,
        order_type: OrderType,
        register_submission: bool,
    ) -> (LiveNode, OrderAny, InstrumentAny) {
        let config = LiveNodeConfig {
            exec_engine,
            ..Default::default()
        };

        let mut node = LiveNode::build("VenueEvidenceNode".to_string(), Some(config)).unwrap();
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let account_id = AccountId::from("TEST-001");
        let client_id = ClientId::from("TEST-EVIDENCE");
        let account = AccountAny::Margin(MarginAccount::new(
            AccountState::new(
                account_id,
                AccountType::Margin,
                vec![AccountBalance::new(
                    Money::from("1000000 USDT"),
                    Money::from("0 USDT"),
                    Money::from("1000000 USDT"),
                )],
                Vec::new(),
                true,
                UUID4::new(),
                UnixNanos::default(),
                UnixNanos::default(),
                Some(Currency::USDT()),
            ),
            true,
        ));
        node.kernel.cache.borrow_mut().add_account(account).unwrap();
        node.kernel
            .cache
            .borrow_mut()
            .add_instrument(instrument.clone())
            .unwrap();
        let mut builder = OrderTestBuilder::new(order_type);
        builder
            .trader_id(node.trader_id())
            .client_order_id(ClientOrderId::from("O-VENUE-EVIDENCE"))
            .instrument_id(instrument.id())
            .quantity(Quantity::from("1.000"))
            .price(Price::from("100.00"));

        if matches!(order_type, OrderType::StopLimit | OrderType::StopMarket) {
            builder.trigger_price(Price::from("110.00"));
        }

        let order = builder.build();
        let command = TradingCommand::SubmitOrder(SubmitOrder::from_order(
            &order,
            node.trader_id(),
            Some(client_id),
            None,
            UUID4::new(),
            UnixNanos::default(),
        ));

        if register_submission {
            node.observe_exec_command_before_dispatch(&command);
        }

        node.kernel
            .cache
            .borrow_mut()
            .add_order(order.clone(), None, Some(client_id), false)
            .unwrap();
        node.process_exec_event(ExecutionEvent::Order(TestOrderEventStubs::submitted(
            &order, account_id,
        )));
        (node, order, instrument)
    }

    #[derive(Clone, Copy)]
    enum AcknowledgementDispatch {
        Node,
        PendingPump,
        Shutdown,
        Runner,
    }

    fn dispatch_acknowledgement(
        node: &mut LiveNode,
        path: AcknowledgementDispatch,
        events: Vec<ExecutionEvent>,
    ) {
        match path {
            AcknowledgementDispatch::Node => {
                for event in events {
                    node.process_exec_event(event);
                }
            }
            AcknowledgementDispatch::PendingPump => {
                let mut pending = PendingEvents::default();
                for event in events {
                    pending.push_exec_event(event.into(), true);
                }

                pending.drain(
                    |event| {
                        node.exec_manager
                            .dispatch_exec_event(event, &node.kernel.exec_engine);
                    },
                    || {},
                );
            }
            AcknowledgementDispatch::Shutdown => {
                let mut channels = AsyncRunner::new().take_channels();

                let mut receivers = RunnerReceivers {
                    time_evt: &mut channels.time_evt_rx,
                    system_evt: &mut channels.system_evt_rx,
                    system_cmd: &mut channels.system_cmd_rx,
                    exec_evt: &mut channels.exec_evt_rx,
                    exec_cmd: &mut channels.exec_cmd_rx,
                    data_evt: &mut channels.data_evt_rx,
                    data_cmd: &mut channels.data_cmd_rx,
                    metrics: &RunnerMetrics::default(),
                };

                LiveNode::drain_channels(
                    &mut receivers,
                    events.into_iter().map(Into::into),
                    |event| {
                        node.exec_manager
                            .dispatch_exec_event(event, &node.kernel.exec_engine);
                    },
                );
            }
            AcknowledgementDispatch::Runner => {
                for event in events {
                    AsyncRunner::dispatch_exec_event(event.into());
                }
            }
        }
    }

    #[rstest]
    #[case::first(OrderStatus::Submitted, false)]
    #[case::venue_id(OrderStatus::Submitted, true)]
    #[case::reconciled(OrderStatus::Accepted, false)]
    #[case::triggered(OrderStatus::Triggered, false)]
    #[case::late(OrderStatus::Canceled, false)]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(start_paused = true)
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_order_acknowledgement_before_capture(
        #[case] evidence: OrderStatus,
        #[case] by_venue_id: bool,
        #[values(
            AcknowledgementDispatch::Node,
            AcknowledgementDispatch::PendingPump,
            AcknowledgementDispatch::Shutdown,
            AcknowledgementDispatch::Runner
        )]
        path: AcknowledgementDispatch,
    ) {
        use nautilus_common::msgbus::{BusTap, Endpoint, MStr, Topic};

        #[derive(Default)]
        struct AcceptanceTap(RefCell<Vec<OrderAccepted>>);

        impl BusTap for AcceptanceTap {
            fn on_publish(&self, _topic: MStr<Topic>, _message: &dyn std::any::Any) {}

            fn on_send(&self, endpoint: MStr<Endpoint>, message: &dyn std::any::Any) {
                if endpoint == MessagingSwitchboard::exec_engine_process()
                    && let Some(OrderEventAny::Accepted(event)) = message.downcast_ref()
                {
                    self.0.borrow_mut().push(*event);
                }
            }
        }

        let (mut node, order, instrument) = if evidence == OrderStatus::Triggered {
            // The default policy keeps the cancel in flight when a trigger confirms submission
            venue_evidence_node_with_order_type(
                SubmissionRecoveryPolicy::ResolveLocally,
                OrderType::StopLimit,
            )
        } else {
            venue_evidence_node(SubmissionRecoveryPolicy::RetainUnresolved)
        };

        let client_order_id = order.client_order_id();
        let account_id = AccountId::from("TEST-001");
        let venue_order_id = VenueOrderId::from("V-VENUE-EVIDENCE");
        node.kernel
            .exec_engine
            .borrow_mut()
            .register_client(Box::new(StubExecutionClient::new(
                ClientId::from("TEST-EVIDENCE"),
                account_id,
                order.instrument_id().venue,
                OmsType::Netting,
                None,
            )))
            .unwrap();

        if by_venue_id {
            node.kernel
                .cache
                .borrow_mut()
                .add_venue_order_id(&client_order_id, &venue_order_id, false)
                .unwrap();
        } else if evidence == OrderStatus::Accepted {
            let report = OrderStatusReport::new(
                account_id,
                order.instrument_id(),
                Some(client_order_id),
                venue_order_id,
                Some(order.order_side()),
                order.order_type(),
                order.time_in_force(),
                OrderStatus::Accepted,
                order.quantity(),
                Quantity::zero(3),
                UnixNanos::from(1),
                UnixNanos::from(1),
                UnixNanos::from(1),
                None,
            )
            .with_price(order.price().unwrap());
            node.process_exec_event(ExecutionEvent::Report(ExecutionReport::Order(Box::new(
                report,
            ))));
        }

        if matches!(evidence, OrderStatus::Accepted | OrderStatus::Triggered) {
            node.observe_exec_command_before_dispatch(&venue_evidence_command(&order, true, false));
            node.process_exec_event(ExecutionEvent::Order(OrderEventAny::PendingCancel(
                OrderPendingCancelSpec::builder()
                    .trader_id(order.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(order.instrument_id())
                    .client_order_id(client_order_id)
                    .account_id(account_id)
                    .venue_order_id(venue_order_id)
                    .build(),
            )));
        }

        let mut events = Vec::new();
        if evidence == OrderStatus::Canceled {
            events.push(ExecutionEvent::Order(TestOrderEventStubs::canceled(
                &order,
                account_id,
                Some(venue_order_id),
            )));
        } else if evidence == OrderStatus::Triggered {
            events.push(ExecutionEvent::Order(triggered_event(&order)));
        }

        let before = node
            .kernel
            .cache
            .borrow()
            .order_ref(&client_order_id)
            .map(|order| (order.status(), order.events().len()))
            .unwrap();

        let OrderEventAny::Accepted(accepted) =
            TestOrderEventStubs::accepted(&order, account_id, venue_order_id)
        else {
            unreachable!()
        };

        let tap = Rc::new(AcceptanceTap::default());
        msgbus::set_bus_tap(tap.clone());

        let mut incoming = accepted;
        if by_venue_id {
            incoming.client_order_id = ClientOrderId::from("O-MISSING");
        }

        events.push(ExecutionEvent::OrderAcknowledged(incoming));
        dispatch_acknowledgement(&mut node, path, events);

        msgbus::clear_bus_tap();
        let after = node
            .kernel
            .cache
            .borrow()
            .order_owned(&client_order_id)
            .unwrap();

        match evidence {
            OrderStatus::Submitted => {
                assert_eq!(before.0, OrderStatus::Submitted);
                assert_eq!(tap.0.borrow().as_slice(), &[accepted]);
                assert_eq!(after.status(), OrderStatus::Accepted);
                assert_eq!(after.events().len(), before.1 + 1);
            }
            OrderStatus::Accepted | OrderStatus::Triggered => {
                assert_eq!(before.0, OrderStatus::PendingCancel);
                assert_eq!(tap.0.borrow().as_slice(), &[]);
                assert_eq!(after.status(), OrderStatus::PendingCancel);

                if evidence == OrderStatus::Triggered {
                    assert_eq!(after.is_triggered(), Some(true));
                    assert_eq!(after.ts_accepted(), None);
                    assert_eq!(after.events().len(), before.1 + 1);
                } else {
                    assert_eq!(after.events().len(), before.1);
                }

                // The cancel is still awaiting its outcome
                advance_clock(Duration::from_millis(101)).await;
                let inflight = node.exec_manager.check_inflight_orders();
                assert_eq!(inflight.queries.len(), 1);
                assert!(inflight.events.is_empty());
            }
            OrderStatus::Canceled => {
                assert_eq!(before.0, OrderStatus::Submitted);
                assert_eq!(tap.0.borrow().as_slice(), &[]);
                assert_eq!(after.status(), OrderStatus::Canceled);
                assert_eq!(after.ts_accepted(), None);
                assert_eq!(after.events().len(), before.1 + 1);
                let fill = OrderFilledTestBuilder::new(&after, &instrument)
                    .last_qty(order.quantity())
                    .last_px(order.price().unwrap())
                    .build();
                node.process_exec_event(ExecutionEvent::Order(fill));
                let cache = node.kernel.cache.borrow();
                let filled = cache.order_ref(&client_order_id).unwrap();
                assert_eq!(filled.status(), OrderStatus::Filled);
                assert_eq!(filled.filled_qty(), order.quantity());
                assert_eq!(filled.events().len(), before.1 + 2);
            }
            _ => unreachable!(),
        }
    }

    #[rstest]
    #[case::partial("0.400", OrderStatus::PartiallyFilled)]
    #[case::full("1.000", OrderStatus::Filled)]
    #[tokio::test(start_paused = true)]
    async fn test_retained_submission_resolves_late_fill(
        #[case] quantity: &str,
        #[case] expected_status: OrderStatus,
    ) {
        let (mut node, order, instrument) =
            venue_evidence_node(SubmissionRecoveryPolicy::RetainUnresolved);
        let client_order_id = order.client_order_id();

        for _ in 0..2 {
            advance_clock(Duration::from_millis(101)).await;
            assert!(node.exec_manager.check_inflight_orders().events.is_empty());
        }

        assert_eq!(
            node.exec_manager
                .take_submission_recovery_exhaustions()
                .len(),
            1
        );
        let fill = TestOrderEventStubs::filled(
            &order,
            &instrument,
            Some(TradeId::from("T-LATE-RETAINED")),
            None,
            Some(Price::from("100.00")),
            Some(Quantity::from(quantity)),
            Some(LiquiditySide::Taker),
            None,
            None,
            Some(AccountId::from("TEST-001")),
        );
        node.process_exec_event(ExecutionEvent::Order(fill));
        advance_clock(Duration::from_millis(101)).await;
        let result = node.exec_manager.check_inflight_orders();
        let cache = node.kernel.cache.borrow();
        let cached = cache.order_ref(&client_order_id).unwrap();
        assert_eq!(cached.status(), expected_status);
        assert_eq!(cached.filled_qty(), Quantity::from(quantity));
        assert_eq!(cached.trade_ids(), vec![&TradeId::from("T-LATE-RETAINED")]);
        assert!(result.events.is_empty());
        assert!(result.queries.is_empty());
        assert!(
            node.exec_manager
                .take_submission_recovery_exhaustions()
                .is_empty()
        );
    }

    #[rstest]
    #[case::submitted_report("order")]
    #[case::submitted_report_with_fills("order_with_fills")]
    #[case::startup_submitted_report("startup_order")]
    #[case::venue_update("updated")]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(start_paused = true)
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_venue_evidence_stops_submission_timeout(
        #[case] evidence: &str,
        #[values(
            OrderStatus::Submitted,
            OrderStatus::PendingCancel,
            OrderStatus::PendingUpdate
        )]
        status: OrderStatus,
        #[values(
            crate::execution::submission::SubmissionRecoveryPolicy::ResolveLocally,
            crate::execution::submission::SubmissionRecoveryPolicy::RetainUnresolved
        )]
        policy: crate::execution::submission::SubmissionRecoveryPolicy,
    ) {
        let (mut node, order, _) = venue_evidence_node(policy);
        let client_order_id = order.client_order_id();
        let account_id = AccountId::from("TEST-001");
        let venue_order_id = VenueOrderId::from("V-VENUE-EVIDENCE");

        let pending = match status {
            OrderStatus::PendingCancel => Some(OrderEventAny::PendingCancel(
                OrderPendingCancelSpec::builder()
                    .trader_id(order.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(order.instrument_id())
                    .client_order_id(client_order_id)
                    .account_id(account_id)
                    .build(),
            )),
            OrderStatus::PendingUpdate => Some(OrderEventAny::PendingUpdate(
                OrderPendingUpdateSpec::builder()
                    .trader_id(order.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(order.instrument_id())
                    .client_order_id(client_order_id)
                    .account_id(account_id)
                    .build(),
            )),
            _ => None,
        };

        if let Some(pending) = pending {
            node.process_exec_event(ExecutionEvent::Order(pending));
        }

        advance_clock(Duration::from_millis(101)).await;
        let first = node.exec_manager.check_inflight_orders();
        assert_eq!(first.queries.len(), 1);
        assert!(first.events.is_empty());
        advance_clock(Duration::from_millis(94)).await;

        let startup = evidence == "startup_order";

        let event = if evidence == "updated" {
            ExecutionEvent::Order(OrderEventAny::Updated(
                OrderUpdatedSpec::builder()
                    .trader_id(order.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(order.instrument_id())
                    .client_order_id(client_order_id)
                    .account_id(account_id)
                    .venue_order_id(venue_order_id)
                    .quantity(order.quantity())
                    .price(Price::from("101.00"))
                    .build(),
            ))
        } else {
            let report = OrderStatusReport::new(
                account_id,
                order.instrument_id(),
                Some(client_order_id),
                venue_order_id,
                Some(order.order_side()),
                order.order_type(),
                order.time_in_force(),
                OrderStatus::Submitted,
                order.quantity(),
                Quantity::zero(3),
                UnixNanos::default(),
                UnixNanos::default(),
                UnixNanos::default(),
                None,
            )
            .with_price(Price::from("100.00"));
            ExecutionEvent::Report(if evidence == "order" || startup {
                ExecutionReport::Order(Box::new(report))
            } else {
                ExecutionReport::OrderWithFills(Box::new(report), Vec::new())
            })
        };

        if startup {
            node.config.exec_engine.reconciliation = false;
            get_exec_event_sender().send(event).unwrap();
            node.start().await.unwrap();
            assert!(node.exec_manager.unresolved_submission_ids().is_empty());
        } else {
            node.process_exec_event(event);
        }

        let expected_status = if evidence == "updated" && status != OrderStatus::PendingCancel {
            OrderStatus::Submitted
        } else if status == OrderStatus::Submitted {
            OrderStatus::Accepted
        } else {
            status
        };

        assert_eq!(
            node.kernel
                .cache
                .borrow()
                .order(&client_order_id)
                .unwrap()
                .status(),
            expected_status,
        );

        for _ in 0..3 {
            advance_clock(Duration::from_millis(101)).await;
            let result = node.exec_manager.check_inflight_orders();
            assert!(result.queries.is_empty());
            assert!(result.events.is_empty());
        }

        assert_eq!(
            node.exec_manager.recon_check_retry_count(&client_order_id),
            0
        );
        assert!(node.exec_manager.check_open_order_queries().is_empty());
        advance_clock(Duration::from_secs(5)).await;
        assert_eq!(node.exec_manager.check_open_order_queries().len(), 1);

        if startup {
            node.stop().await.unwrap();
            node.dispose();
        }
    }

    #[rstest]
    #[case::fill("fill", false)]
    #[case::terminal_order("order", true)]
    #[case::terminal_order_with_fills("order_with_fills", true)]
    #[case::working_order_for_closed_cache("order", false)]
    #[case::working_order_with_fills_for_closed_cache("order_with_fills", false)]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(start_paused = true)
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_report_cleanup_preserves_original_settling_predicate(
        #[case] report_kind: &str,
        #[case] terminal_report: bool,
        #[values(false, true)] explicit_client_id: bool,
        #[values(
            crate::execution::submission::SubmissionRecoveryPolicy::ResolveLocally,
            crate::execution::submission::SubmissionRecoveryPolicy::RetainUnresolved
        )]
        policy: crate::execution::submission::SubmissionRecoveryPolicy,
    ) {
        let (mut node, order, instrument) = venue_evidence_node(policy);
        let client_order_id = order.client_order_id();
        let account_id = AccountId::from("TEST-001");
        let client_id = ClientId::from("TEST-EVIDENCE");
        let venue_order_id = VenueOrderId::from("V-VENUE-EVIDENCE");
        node.process_exec_event(ExecutionEvent::Order(TestOrderEventStubs::accepted(
            &order,
            account_id,
            venue_order_id,
        )));
        let accepted = node
            .kernel
            .cache
            .borrow()
            .order_owned(&client_order_id)
            .unwrap();

        let OrderEventAny::Filled(fill) = OrderFilledTestBuilder::new(&accepted, &instrument)
            .last_qty(accepted.quantity())
            .last_px(Price::from("100.00"))
            .commission(Money::from("0 USDT"))
            .without_position_id()
            .build()
        else {
            unreachable!()
        };

        let mut fill_report = FillReport::new(
            account_id,
            instrument.id(),
            venue_order_id,
            fill.trade_id,
            fill.order_side,
            fill.last_qty,
            fill.last_px,
            fill.commission.unwrap(),
            fill.liquidity_side,
            Some(client_order_id),
            None,
            fill.ts_event,
            fill.ts_init,
            None,
        );

        if !explicit_client_id {
            fill_report.client_order_id = None;
        }

        let event = if report_kind == "fill" {
            ExecutionReport::Fill(Box::new(fill_report))
        } else {
            if !terminal_report {
                node.kernel
                    .cache
                    .borrow_mut()
                    .update_order(&OrderEventAny::Filled(fill))
                    .unwrap();
            }

            let report = OrderStatusReport::new(
                account_id,
                instrument.id(),
                explicit_client_id.then_some(client_order_id),
                venue_order_id,
                Some(order.order_side()),
                order.order_type(),
                order.time_in_force(),
                if terminal_report {
                    OrderStatus::Filled
                } else {
                    OrderStatus::Accepted
                },
                order.quantity(),
                order.quantity(),
                UnixNanos::default(),
                UnixNanos::default(),
                UnixNanos::default(),
                None,
            )
            .with_price(Price::from("100.00"))
            .with_avg_px(dec!(100.00));

            if report_kind == "order" {
                ExecutionReport::Order(Box::new(report))
            } else {
                ExecutionReport::OrderWithFills(Box::new(report), vec![fill_report])
            }
        };

        node.process_exec_event(ExecutionEvent::Report(event));
        assert_eq!(
            node.kernel
                .cache
                .borrow()
                .order(&client_order_id)
                .unwrap()
                .status(),
            OrderStatus::Filled
        );

        // Replace only cached state, without an observer stamp, to expose the existing grace gate
        node.kernel
            .cache
            .borrow_mut()
            .add_order(order.clone(), None, Some(client_id), true)
            .unwrap();
        node.kernel
            .cache
            .borrow_mut()
            .update_order(&TestOrderEventStubs::submitted(&order, account_id))
            .unwrap();
        node.kernel
            .cache
            .borrow_mut()
            .update_order(&TestOrderEventStubs::accepted(
                &order,
                account_id,
                venue_order_id,
            ))
            .unwrap();
        let should_clear = terminal_report && explicit_client_id;
        assert_eq!(
            node.exec_manager.check_open_order_queries().len(),
            usize::from(should_clear)
        );

        if !should_clear {
            advance_clock(Duration::from_secs(5)).await;
            assert_eq!(node.exec_manager.check_open_order_queries().len(), 1);
        }
    }

    #[rstest]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(start_paused = true)
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_fill_report_confirms_tracked_submission() {
        let (mut node, order, instrument) =
            venue_evidence_node(SubmissionRecoveryPolicy::RetainUnresolved);
        let client_order_id = order.client_order_id();
        advance_clock(Duration::from_millis(101)).await;
        assert_eq!(node.exec_manager.check_inflight_orders().queries.len(), 1);

        let fill_report = FillReport::new(
            AccountId::from("TEST-001"),
            instrument.id(),
            VenueOrderId::from("V-VENUE-EVIDENCE"),
            TradeId::from("T-VENUE-EVIDENCE"),
            order.order_side(),
            order.quantity(),
            Price::from("100.00"),
            Money::from("0 USDT"),
            LiquiditySide::Taker,
            Some(client_order_id),
            None,
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        );

        node.process_exec_event(ExecutionEvent::Report(ExecutionReport::Fill(Box::new(
            fill_report,
        ))));

        assert_eq!(
            node.kernel
                .cache
                .borrow()
                .order(&client_order_id)
                .unwrap()
                .status(),
            OrderStatus::Filled
        );
        assert_eq!(
            node.exec_manager.recon_check_retry_count(&client_order_id),
            0
        );
    }

    #[rstest]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(start_paused = true)
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_terminal_report_without_client_order_id_clears_command_tracking() {
        let (mut node, order, _) = venue_evidence_node(SubmissionRecoveryPolicy::ResolveLocally);
        let client_order_id = order.client_order_id();
        let account_id = AccountId::from("TEST-001");
        let venue_order_id = VenueOrderId::from("V-VENUE-EVIDENCE");
        node.process_exec_event(ExecutionEvent::Order(TestOrderEventStubs::accepted(
            &order,
            account_id,
            venue_order_id,
        )));
        node.process_exec_event(ExecutionEvent::Order(OrderEventAny::PendingCancel(
            OrderPendingCancelSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(order.strategy_id())
                .instrument_id(order.instrument_id())
                .client_order_id(client_order_id)
                .account_id(account_id)
                .build(),
        )));
        node.exec_manager
            .register_inflight(client_order_id, UUID4::new());
        advance_clock(Duration::from_millis(101)).await;
        assert_eq!(node.exec_manager.check_inflight_orders().queries.len(), 1);

        let report = OrderStatusReport::new(
            account_id,
            order.instrument_id(),
            None,
            venue_order_id,
            Some(order.order_side()),
            order.order_type(),
            order.time_in_force(),
            OrderStatus::Filled,
            order.quantity(),
            order.quantity(),
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        )
        .with_price(order.price().unwrap())
        .with_avg_px(dec!(100.00));
        node.process_exec_event(ExecutionEvent::Report(ExecutionReport::Order(Box::new(
            report,
        ))));

        assert_eq!(
            node.kernel
                .cache
                .borrow()
                .order(&client_order_id)
                .unwrap()
                .status(),
            OrderStatus::Filled
        );
        assert_eq!(
            node.exec_manager.recon_check_retry_count(&client_order_id),
            0
        );
    }

    #[rstest]
    #[case(stub_order_event)]
    #[case(stub_submitted_batch_event)]
    #[case(stub_accepted_batch_event)]
    #[case(stub_canceled_batch_event)]
    fn test_pending_events_preserve_exec_roots(
        #[values(false, true)] rooted: bool,
        #[case] make_event: fn() -> ExecutionEvent,
    ) {
        let runner = AsyncRunner::new();
        runner.bind_senders();
        let mut channels = runner.take_channels();

        let send = move || {
            get_data_event_sender().send(stub_data_event()).unwrap();
            get_exec_event_sender().send(stub_exec_event()).unwrap();
            get_exec_event_sender().send(make_event()).unwrap();
        };

        if rooted {
            msgbus::register_trading_command_endpoint(
                MessagingSwitchboard::risk_engine_execute(),
                TypedIntoHandler::from(move |_| send()),
            );
            TradingCommandSender::execute(
                &SyncTradingCommandSender,
                TradingCommandMessage::new(
                    MessagingSwitchboard::risk_engine_execute(),
                    TradingCommand::QueryAccount(QueryAccount::new(
                        "TRADER-001".into(),
                        None,
                        "SIM-001".into(),
                        UUID4::new(),
                        37.into(),
                        None,
                        None,
                        None,
                    )),
                ),
            );
            nautilus_common::runner::drain_trading_cmd_queue();
        } else {
            send();
        }

        let mut pending = PendingEvents::default();
        pending
            .data_evts
            .push(channels.data_evt_rx.try_recv().unwrap());

        while let Ok(event) = channels.exec_evt_rx.try_recv() {
            pending.push_exec_event(event, true);
        }

        assert_eq!(pending.data_evts.len(), 1);
        assert_eq!(pending.exec_evts.len(), 2);
        assert_eq!(pending.data_evts[0].is_rooted(), rooted);
        assert!(
            pending
                .exec_evts
                .iter()
                .all(|event| event.is_rooted() == rooted)
        );

        let results = std::thread::spawn(move || {
            let mut results = Vec::new();
            for event in pending.data_evts {
                results.push(std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                    || event.dispatch(drop),
                )));
            }

            for event in pending.exec_evts {
                results.push(std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                    || event.dispatch(drop),
                )));
            }

            results
        })
        .join()
        .unwrap();

        assert_eq!(results.len(), 3);

        for result in results {
            if rooted {
                let error = result.unwrap_err();
                assert!(
                    error
                        .downcast_ref::<String>()
                        .unwrap()
                        .contains("command context dispatched outside its owner thread")
                );
            } else {
                result.unwrap();
            }
        }
    }

    mod report_acceptance {
        use futures_util::FutureExt;
        use nautilus_common::clients::ExecutionReportTask;

        use super::{reconciliation::OrderReportResult, *};
        use crate::config::LiveExecutionEngineConfig;

        #[cfg(not(madsim))]
        enum PrefixReportSource {
            Open,
            Targeted,
            TargetedCollecting,
            TargetedWorker,
        }

        #[cfg(not(madsim))]
        #[rstest]
        #[case::open(PrefixReportSource::Open, None, "99.0")]
        #[case::targeted(PrefixReportSource::Targeted, None, "99.0")]
        #[case::targeted_worker(PrefixReportSource::TargetedWorker, None, "99.0")]
        #[case::stop_open(PrefixReportSource::Open, Some(Duration::ZERO), "100.0")]
        #[case::stop_targeted(PrefixReportSource::Targeted, Some(Duration::ZERO), "100.0")]
        #[case::stop_targeted_collecting(
            PrefixReportSource::TargetedCollecting,
            Some(Duration::ZERO),
            "100.0"
        )]
        #[case::grace_expires_in_final_dispatch(
            PrefixReportSource::Open,
            Some(Duration::from_millis(2)),
            "100.0"
        )]
        #[case::targeted_grace_expires_in_final_dispatch(
            PrefixReportSource::Targeted,
            Some(Duration::from_millis(2)),
            "99.0"
        )]
        #[tokio::test(start_paused = true)]
        async fn test_order_reconciliation_dispatches_execution_prefix(
            #[case] source: PrefixReportSource,
            #[case] stop_delay: Option<Duration>,
            #[case] expected_price: &str,
        ) {
            let worker = matches!(source, PrefixReportSource::TargetedWorker);
            if worker {
                tokio::time::resume();
            }

            let grace_period = stop_delay.unwrap_or_default();

            let config = LiveNodeConfig {
                exec_engine: LiveExecutionEngineConfig {
                    reconciliation: false,
                    inflight_check_interval_ms: 0,
                    open_check_interval_secs: Some(0.1),
                    open_check_lookback_mins: None,
                    open_check_threshold_ms: 0,
                    open_check_missing_retries: 1,
                    max_single_order_queries_per_cycle: 2,
                    single_order_query_delay_ms: 0,
                    ..Default::default()
                },
                delay_post_stop: grace_period,
                ..Default::default()
            };

            let mut node = LiveNode::build("OrderReportPrefix".to_string(), Some(config)).unwrap();
            let (fill, instrument) = insert_recent_fill_order(&node);

            let OrderEventAny::Filled(fill) = fill else {
                unreachable!();
            };

            let balance = AccountBalance::new(
                Money::from("1000000 USDT"),
                Money::zero(Currency::USDT()),
                Money::from("1000000 USDT"),
            );

            let account = AccountAny::Margin(MarginAccount::new(
                AccountState::new(
                    fill.account_id,
                    AccountType::Margin,
                    vec![balance],
                    Vec::new(),
                    true,
                    UUID4::new(),
                    UnixNanos::default(),
                    UnixNanos::default(),
                    Some(Currency::USDT()),
                ),
                true,
            ));
            node.kernel.cache.borrow_mut().add_account(account).unwrap();

            let client_id = ClientId::from("TEST-RECENT-FILL");
            let client_order_id = fill.client_order_id;
            let pending_order_id = matches!(source, PrefixReportSource::TargetedCollecting)
                .then(|| ClientOrderId::from("O-WAITING"));

            if let Some(pending_order_id) = pending_order_id {
                insert_accepted_limit_order_in_node(
                    &node,
                    fill.account_id,
                    client_id,
                    instrument.id(),
                    pending_order_id,
                    VenueOrderId::from("V-WAITING"),
                );
            }

            let trade_id = fill.trade_id;
            let filled_qty = fill.last_qty;
            let original_price = Price::from("100.0");
            let reported_price = Price::from("99.0");
            let report = OrderStatusReport::new(
                fill.account_id,
                instrument.id(),
                Some(client_order_id),
                fill.venue_order_id,
                Some(fill.order_side),
                OrderType::Limit,
                TimeInForce::Gtc,
                OrderStatus::PartiallyFilled,
                Quantity::from("10.0"),
                filled_qty,
                fill.ts_init,
                fill.ts_init,
                fill.ts_init,
                None,
            )
            .with_price(reported_price)
            .with_avg_px(fill.last_px.as_decimal());

            let fill = FillReport::new(
                fill.account_id,
                instrument.id(),
                fill.venue_order_id,
                trade_id,
                fill.order_side,
                filled_qty,
                fill.last_px,
                fill.commission.unwrap(),
                fill.liquidity_side,
                Some(client_order_id),
                None,
                fill.ts_event,
                fill.ts_init,
                None,
            );

            let (account_events, fill_index) = if grace_period.is_zero() {
                (DISPATCHES_PER_YIELD, DISPATCHES_PER_YIELD)
            } else {
                (3, 2)
            };

            let mut events = (0..account_events)
                .map(prefix_account_event)
                .collect::<Vec<_>>();
            let fill_event = ExecutionEvent::Report(ExecutionReport::Fill(Box::new(fill)));
            events.insert(fill_index, fill_event);

            let client = LiveExecutionClient::new(Box::new(PrefixReportClient {
                client_id,
                report,
                targeted: !matches!(source, PrefixReportSource::Open),
                worker,
                pending_order_id,
                connected: false,
                events: RefCell::new(events),
            }));

            node.kernel
                .exec_engine
                .borrow_mut()
                .register_client(Box::new(client.clone()))
                .unwrap();
            node.exec_clients.push(client);

            let cache = node.kernel.cache();
            let observations = Rc::new(RefCell::new(Vec::new()));
            let (send_stop, stop_signal) = tokio::sync::oneshot::channel();
            let send_stop = Cell::new(Some(send_stop));

            let stop_in_prefix = stop_delay.is_some();
            let stop_index = stop_delay.map_or(account_events, |_| 0);

            let handle = node.handle();
            let observed = Rc::clone(&observations);
            msgbus::register_account_state_endpoint(
                MessagingSwitchboard::portfolio_update_account(),
                TypedHandler::from(move |event: &AccountState| {
                    let index = usize::try_from(event.ts_event.as_u64()).unwrap();
                    let order = cache.borrow().order_owned(&client_order_id).unwrap();
                    observed.borrow_mut().push((index, order, handle.state()));

                    if index == 0 {
                        let event = prefix_account_event(account_events);
                        get_exec_event_sender().send(event).unwrap();
                    }

                    if index == stop_index {
                        send_stop.take().unwrap().send(()).unwrap();
                    }

                    if !grace_period.is_zero() && index == account_events - 1 {
                        // Advance the clock inside the handler before Tokio can service its timers
                        let _ = tokio::time::advance(grace_period).now_or_never();
                    }
                }),
            );

            let run = node.run_loop(async { stop_signal.await.unwrap() }, false);
            tokio::time::timeout(Duration::from_secs(5), run)
                .await
                .unwrap()
                .unwrap();

            let expected_price = Price::from(expected_price);

            let observed = observations.borrow();
            assert_eq!(
                observed.iter().map(|entry| entry.0).collect::<Vec<_>>(),
                (0..=account_events).collect::<Vec<_>>(),
            );
            assert!(
                observed[..account_events]
                    .iter()
                    .all(|entry| entry.1.price() == Some(original_price))
            );
            let (_, late_order, late_state) = &observed[account_events];
            assert_eq!(late_order.price(), Some(expected_price));
            assert_eq!(late_order.filled_qty(), filled_qty);
            assert_eq!(late_order.trade_ids(), &[&trade_id]);

            if !grace_period.is_zero() {
                assert_eq!(observed[account_events - 1].2, NodeState::ShuttingDown);
                assert_eq!(*late_state, NodeState::Stopped);
            } else if stop_in_prefix {
                assert_eq!(observed[1].2, NodeState::Stopped);
            }

            let order = node
                .kernel
                .cache
                .borrow()
                .order_owned(&client_order_id)
                .unwrap();
            assert_eq!(order.filled_qty(), filled_qty);
            assert_eq!(order.trade_ids(), &[&trade_id]);
            assert_eq!(order.price(), Some(expected_price));
            assert_eq!(node.state(), NodeState::Stopped);
        }

        #[cfg(not(madsim))]
        fn prefix_account_event(index: usize) -> ExecutionEvent {
            let ExecutionEvent::Account(mut event) = stub_account_event() else {
                unreachable!();
            };

            event.ts_event = UnixNanos::from(index as u64);
            ExecutionEvent::Account(event)
        }

        #[cfg(not(madsim))]
        struct PrefixReportClient {
            client_id: ClientId,
            report: OrderStatusReport,
            targeted: bool,
            worker: bool,
            pending_order_id: Option<ClientOrderId>,
            connected: bool,
            events: RefCell<Vec<ExecutionEvent>>,
        }

        #[cfg(not(madsim))]
        #[async_trait::async_trait(?Send)]
        impl ExecutionClient for PrefixReportClient {
            fn client_id(&self) -> ClientId {
                self.client_id
            }

            fn account_id(&self) -> AccountId {
                self.report.account_id
            }

            fn venue(&self) -> Venue {
                self.report.instrument_id.venue
            }

            fn oms_type(&self) -> OmsType {
                OmsType::Netting
            }

            fn is_connected(&self) -> bool {
                self.connected
            }

            async fn connect(&mut self) -> anyhow::Result<()> {
                self.connected = true;
                Ok(())
            }

            async fn disconnect(&mut self) -> anyhow::Result<()> {
                self.connected = false;
                Ok(())
            }

            fn get_account(&self) -> Option<AccountAny> {
                None
            }

            fn start(&mut self) -> anyhow::Result<()> {
                Ok(())
            }

            fn stop(&mut self) -> anyhow::Result<()> {
                Ok(())
            }

            fn generate_account_state(
                &self,
                _: Vec<AccountBalance>,
                _: Vec<MarginBalance>,
                _: bool,
                _: UnixNanos,
                _: Option<Params>,
            ) -> anyhow::Result<()> {
                Ok(())
            }

            async fn generate_order_status_reports(
                &self,
                _: &GenerateOrderStatusReports,
            ) -> anyhow::Result<Vec<OrderStatusReport>> {
                if self.targeted {
                    return Ok(Vec::new());
                }

                emit_prefix_events(self.events.take());
                Ok(vec![self.report.clone()])
            }

            async fn generate_order_status_report(
                &self,
                command: &GenerateOrderStatusReport,
            ) -> anyhow::Result<Option<OrderStatusReport>> {
                assert!(self.targeted);

                if self.pending_order_id.is_some()
                    && self.pending_order_id == command.client_order_id
                {
                    return std::future::pending().await;
                }

                assert_eq!(command.client_order_id, self.report.client_order_id);
                emit_prefix_events(self.events.take());
                Ok(Some(self.report.clone()))
            }

            fn generate_order_status_report_task(
                &self,
                command: &GenerateOrderStatusReport,
            ) -> Option<ExecutionReportTask<Option<OrderStatusReport>>> {
                if !self.worker {
                    return None;
                }

                assert_eq!(command.client_order_id, self.report.client_order_id);
                let report = self.report.clone();
                let events = self.events.take();
                Some(ExecutionReportTask::new(
                    async move { Ok(Some(report)) },
                    move |report| {
                        emit_prefix_events(events);
                        Ok(report)
                    },
                ))
            }
        }

        #[cfg(not(madsim))]
        fn emit_prefix_events(events: Vec<ExecutionEvent>) {
            let sender = get_exec_event_sender();
            for event in events {
                sender.send(event).unwrap();
            }
        }

        #[rstest]
        #[case::before(-1)]
        #[case::exact(0)]
        #[case::after(1)]
        #[cfg_attr(
            not(all(feature = "simulation", madsim)),
            tokio::test(start_paused = true)
        )]
        #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
        async fn test_bulk_report_acceptance_strict_deadline(#[case] offset_ns: i64) {
            let mut node = LiveNode::build("BulkDeadline".to_string(), None).unwrap();
            node.config.timeout_reconciliation = Duration::from_secs(1);
            let finalized = Rc::new(RefCell::new(Vec::new()));
            let second_started = Rc::new(Cell::new(false));
            let release = Rc::new(tokio::sync::Notify::new());
            let mut expected = Vec::new();

            for index in 0..2 {
                let report = deadline_order_report(index);
                expected.push(report.clone());
                node.exec_clients
                    .push(LiveExecutionClient::new(Box::new(DeadlineReportClient {
                        client_id: ClientId::from(format!("DEADLINE-{index}")),
                        report,
                        finish_error: false,
                        finalized: finalized.clone(),
                        inline_release: (index == 1).then(|| release.clone()),
                        inline_started: second_started.clone(),
                    })));
            }

            let (mut task, deadline) = start_bulk_report_check(&mut node);

            while !second_started.get() {
                assert!(task.as_mut().now_or_never().is_none());
                tokio::task::yield_now().await;
            }

            assert_eq!(*finalized.borrow(), Vec::<ClientOrderId>::new());

            let boundary = if offset_ns < 0 {
                deadline.checked_sub(Duration::from_nanos(1)).unwrap()
            } else {
                deadline + Duration::from_nanos(offset_ns.unsigned_abs())
            };

            let remaining = boundary.saturating_duration_since(dst::time::Instant::now());
            #[cfg(all(feature = "simulation", madsim))]
            madsim::time::advance(remaining);
            #[cfg(not(all(feature = "simulation", madsim)))]
            tokio::time::advance(remaining).await;
            assert_eq!(dst::time::Instant::now(), boundary);
            release.notify_one();
            let outcome = task.await;
            if offset_ns < 0 {
                let ReportTaskOutcome::Completed(collection) = outcome else {
                    panic!("batch before deadline is accepted")
                };

                assert_eq!(*finalized.borrow(), Vec::<ClientOrderId>::new());
                let result = collection.finish();
                assert_eq!(
                    result
                        .reports
                        .iter()
                        .map(|sourced| sourced.report.clone())
                        .collect::<Vec<_>>(),
                    expected
                );
                assert_eq!(
                    result.queried_clients,
                    IndexSet::from([ClientId::from("DEADLINE-0"), ClientId::from("DEADLINE-1")])
                );
                assert!(result.failed_clients.is_empty());
                assert_eq!(
                    *finalized.borrow(),
                    vec![ClientOrderId::from("O-DEADLINE-0")]
                );
            } else {
                assert!(matches!(outcome, ReportTaskOutcome::TimedOut));
                assert_eq!(*finalized.borrow(), Vec::<ClientOrderId>::new());
            }

            let mut errors = Vec::new();
            LiveNode::finish_report_tasks(&node.exec_clients, &mut errors).await;
            assert!(errors.is_empty());
        }

        #[rstest]
        #[case::first(0)]
        #[case::last(1)]
        #[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
        #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
        async fn test_bulk_report_acceptance_keeps_healthy_client_after_finish_error(
            #[case] failure: usize,
        ) {
            let mut node = LiveNode::build("BulkFinishError".to_string(), None).unwrap();
            let finalized = Rc::new(RefCell::new(Vec::new()));

            let expected = [deadline_order_report(0), deadline_order_report(1)];
            for (index, report) in expected.iter().enumerate() {
                node.exec_clients
                    .push(LiveExecutionClient::new(Box::new(DeadlineReportClient {
                        client_id: ClientId::from(format!("DEADLINE-{index}")),
                        report: report.clone(),
                        finish_error: index == failure,
                        finalized: finalized.clone(),
                        inline_release: None,
                        inline_started: Rc::new(Cell::new(false)),
                    })));
            }

            let (task, _) = start_bulk_report_check(&mut node);

            let ReportTaskOutcome::Completed(collection) = task.await else {
                panic!("collection is accepted")
            };

            assert_eq!(*finalized.borrow(), Vec::<ClientOrderId>::new());
            let result = collection.finish();
            let healthy = 1 - failure;
            assert_eq!(
                result.queried_clients,
                IndexSet::from([ClientId::from("DEADLINE-0"), ClientId::from("DEADLINE-1")])
            );
            assert_eq!(
                result.failed_clients,
                IndexSet::from([ClientId::from(format!("DEADLINE-{failure}"))])
            );
            assert_eq!(result.reports.len(), 1);
            assert_eq!(
                result.reports[0].client_id,
                ClientId::from(format!("DEADLINE-{healthy}"))
            );
            assert_eq!(result.reports[0].report, expected[healthy]);
            assert_eq!(
                *finalized.borrow(),
                vec![
                    ClientOrderId::from("O-DEADLINE-0"),
                    ClientOrderId::from("O-DEADLINE-1")
                ]
            );
        }

        #[rstest]
        #[cfg_attr(
            not(all(feature = "simulation", madsim)),
            tokio::test(start_paused = true)
        )]
        #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
        async fn test_open_only_missing_budget_resets_after_targeted_timeout() {
            let budget = 2;

            let config = LiveNodeConfig {
                exec_engine: LiveExecutionEngineConfig {
                    reconciliation: false,
                    open_check_open_only: true,
                    open_check_lookback_mins: None,
                    open_check_threshold_ms: 0,
                    open_check_missing_retries: budget,
                    single_order_query_delay_ms: 0,
                    ..Default::default()
                },
                timeout_reconciliation: Duration::from_secs(1),
                ..Default::default()
            };

            let mut node =
                LiveNode::build("MissingBudgetTimeout".to_string(), Some(config)).unwrap();
            let report = deadline_order_report(0);
            let client_id = ClientId::from("DEADLINE-0");
            let client_order_id = report.client_order_id.unwrap();
            node.exec_clients
                .push(LiveExecutionClient::new(Box::new(DeadlineReportClient {
                    client_id,
                    report: report.clone(),
                    finish_error: false,
                    finalized: Rc::new(RefCell::new(Vec::new())),
                    inline_release: None,
                    inline_started: Rc::new(Cell::new(false)),
                })));

            node.kernel
                .cache
                .borrow_mut()
                .add_instrument(InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt()))
                .unwrap();
            insert_accepted_limit_order_in_node(
                &node,
                report.account_id,
                client_id,
                report.instrument_id,
                client_order_id,
                report.venue_order_id,
            );

            let expected = node
                .kernel
                .cache
                .borrow()
                .order(&client_order_id)
                .unwrap()
                .clone();

            for _ in 0..2 {
                for miss in 1..=budget {
                    let result = {
                        let clients = node
                            .exec_clients
                            .iter()
                            .map(|client| client as &dyn ExecutionClient)
                            .collect::<Vec<_>>();
                        let check = node
                            .exec_manager
                            .prepare_open_order_report_check(UUID4::new(), &clients);
                        node.exec_manager.reconcile_open_order_reports(
                            &check,
                            Vec::new(),
                            &IndexSet::from([client_id]),
                            &IndexSet::new(),
                            &clients,
                        )
                    };

                    assert!(result.events.is_empty());
                    assert_eq!(result.targeted_queries.len(), usize::from(miss == budget));

                    if miss == 1 {
                        assert_eq!(
                            node.exec_manager.recon_check_retry_count(&client_order_id),
                            1
                        );
                        continue;
                    }

                    let mut task = node.start_targeted_order_report_check(result.targeted_queries);
                    let outcome = task.future.as_mut().await;
                    assert!(matches!(outcome, ReportTaskOutcome::TimedOut));
                    let result = task.complete(&outcome, node.config.timeout_reconciliation);
                    drop(task);
                    assert!(node.apply_order_report_result(result, false).is_none());
                    assert_eq!(
                        node.exec_manager.recon_check_retry_count(&client_order_id),
                        0
                    );
                    let mut errors = Vec::new();
                    LiveNode::finish_report_tasks(&node.exec_clients, &mut errors).await;
                    assert!(errors.is_empty());
                }
            }

            assert_eq!(
                node.kernel
                    .cache
                    .borrow()
                    .order(&client_order_id)
                    .unwrap()
                    .clone(),
                expected
            );
            node.dispose();
        }

        #[rstest]
        #[case::bulk_missing(false, OrderStatus::Accepted)]
        #[case::sibling_report(true, OrderStatus::Canceled)]
        #[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
        #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
        async fn test_periodic_order_queries_respect_cached_owner_scope(
            #[case] sibling_reports: bool,
            #[case] excluded_status: OrderStatus,
            #[values(false, true)] open_only: bool,
        ) {
            let config = LiveNodeConfig {
                exec_engine: LiveExecutionEngineConfig {
                    open_check_open_only: open_only,
                    open_check_lookback_mins: None,
                    open_check_threshold_ms: 0,
                    open_check_missing_retries: 2,
                    max_single_order_queries_per_cycle: 1,
                    single_order_query_delay_ms: 0,
                    ..Default::default()
                },
                ..Default::default()
            };

            let mut node = LiveNode::build("ScopedOrderQuery".to_string(), Some(config)).unwrap();
            let account_id = AccountId::from("TEST-001");
            let owner = ClientId::from("BINANCE");
            let spot = InstrumentAny::CurrencyPair(currency_pair_btcusdt());
            let perp = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
            let excluded = ClientOrderId::from("O-A-PERP");
            let covered = ClientOrderId::from("O-B-SPOT");
            let spot_venue_id = VenueOrderId::from("V-SPOT");
            let perp_venue_id = VenueOrderId::from("V-PERP");
            let queries = Rc::new(RefCell::new(Vec::new()));
            let sibling_queries = Rc::new(RefCell::new(Vec::new()));
            let report = OrderStatusReport::new(
                account_id,
                spot.id(),
                Some(covered),
                spot_venue_id,
                Some(OrderSide::Buy),
                OrderType::Limit,
                TimeInForce::Gtc,
                OrderStatus::Canceled,
                Quantity::from("10.0"),
                Quantity::zero(6),
                UnixNanos::from(11),
                UnixNanos::from(22),
                UnixNanos::from(33),
                None,
            )
            .with_price(Price::from("100.0"));

            let sibling_report = OrderStatusReport {
                instrument_id: perp.id(),
                client_order_id: Some(excluded),
                venue_order_id: perp_venue_id,
                ..report.clone()
            };

            for (client_id, report, queries) in [
                (owner, report, queries.clone()),
                (
                    ClientId::from("BINANCE-PERP"),
                    sibling_report,
                    sibling_queries.clone(),
                ),
            ] {
                let client = LiveExecutionClient::new(Box::new(OrderReportClient {
                    client_id,
                    targeted: client_id == owner || !sibling_reports,
                    queries,
                    report,
                }));

                node.kernel
                    .exec_engine
                    .borrow_mut()
                    .register_client(Box::new(client.clone()))
                    .unwrap();
                node.exec_clients.push(client);
            }

            node.process_exec_event(stub_account_event());

            for (instrument, order_id, venue_order_id) in [
                (perp, excluded, perp_venue_id),
                (spot, covered, spot_venue_id),
            ] {
                let instrument_id = instrument.id();
                node.kernel
                    .cache
                    .borrow_mut()
                    .add_instrument(instrument)
                    .unwrap();
                insert_accepted_limit_order_in_node(
                    &node,
                    account_id,
                    owner,
                    instrument_id,
                    order_id,
                    venue_order_id,
                );
            }

            let mut requests_by_cycle = Vec::new();
            let mut spot_status_by_cycle = Vec::new();

            for _ in 0..4 {
                let (future, _) = start_bulk_report_check(&mut node);

                let ReportTaskOutcome::Completed(collection) = future.await else {
                    panic!("bulk collection timed out");
                };

                let bulk = Box::new(collection.finish());

                if let Some(OrderReportTask::Targeted(mut task)) =
                    node.apply_order_report_result(OrderReportResult::Open(bulk), false)
                {
                    let outcome = task.future.as_mut().await;
                    assert!(matches!(outcome, ReportTaskOutcome::Completed(())));
                    let result = task.complete(&outcome, node.config.timeout_reconciliation);
                    assert!(node.apply_order_report_result(result, false).is_none());
                }

                let cache = node.kernel.cache.borrow();
                assert_eq!(node.exec_manager.recon_check_retry_count(&excluded), 0);
                assert_eq!(cache.order(&excluded).unwrap().status(), excluded_status);
                assert_eq!(cache.client_id(&excluded), Some(&owner));
                requests_by_cycle.push(std::mem::take(&mut *queries.borrow_mut()));
                spot_status_by_cycle.push(cache.order(&covered).unwrap().status());
            }

            assert_eq!(
                requests_by_cycle,
                [
                    vec!["bulk"],
                    vec!["bulk", "targeted"],
                    vec!["bulk"],
                    vec!["bulk"]
                ]
            );
            assert_eq!(*sibling_queries.borrow(), ["bulk"; 4]);
            assert_eq!(
                spot_status_by_cycle,
                [
                    OrderStatus::Accepted,
                    OrderStatus::Canceled,
                    OrderStatus::Canceled,
                    OrderStatus::Canceled,
                ],
            );
        }

        fn start_bulk_report_check(
            node: &mut LiveNode,
        ) -> (reconciliation::OpenOrderReportFuture, dst::time::Instant) {
            let deadline = dst::time::Instant::now() + node.config.timeout_reconciliation;
            let now = dst::time::Instant::now();
            let mut last_inflight = now;
            let mut last_open = now.checked_sub(Duration::from_secs(1)).unwrap();
            let mut last_position = now;
            let mut order_report_task = None;
            let mut position_task = None;
            node.run_reconciliation_checks(
                now,
                ReconciliationCheckIntervals {
                    inflight: Duration::ZERO,
                    open: Duration::from_secs(1),
                    position: Duration::ZERO,
                },
                &mut ReconciliationCheckState {
                    last_inflight_check: &mut last_inflight,
                    last_open_check: &mut last_open,
                    last_position_check: &mut last_position,
                    order_report_task: &mut order_report_task,
                    position_report_task: &mut position_task,
                },
            );

            let Some(OrderReportTask::Open(future)) = order_report_task else {
                panic!("expected an open-order task");
            };

            (future, deadline)
        }

        fn deadline_order_report(index: usize) -> OrderStatusReport {
            OrderStatusReport::new(
                AccountId::from("TEST-001"),
                crypto_perpetual_ethusdt().id(),
                Some(ClientOrderId::from(format!("O-DEADLINE-{index}"))),
                VenueOrderId::from(format!("V-DEADLINE-{index}")),
                Some(OrderSide::Buy),
                OrderType::Limit,
                TimeInForce::Gtc,
                OrderStatus::Accepted,
                Quantity::from("3.0"),
                Quantity::from("0.0"),
                UnixNanos::from(11),
                UnixNanos::from(22),
                UnixNanos::from(33),
                None,
            )
            .with_price(Price::from("100.0"))
        }

        struct DeadlineReportClient {
            client_id: ClientId,
            report: OrderStatusReport,
            finish_error: bool,
            finalized: Rc<RefCell<Vec<ClientOrderId>>>,
            inline_release: Option<Rc<tokio::sync::Notify>>,
            inline_started: Rc<Cell<bool>>,
        }

        #[async_trait::async_trait(?Send)]
        impl ExecutionClient for DeadlineReportClient {
            fn is_connected(&self) -> bool {
                true
            }

            fn client_id(&self) -> ClientId {
                self.client_id
            }

            fn account_id(&self) -> AccountId {
                self.report.account_id
            }

            fn venue(&self) -> Venue {
                self.report.instrument_id.venue
            }

            fn oms_type(&self) -> OmsType {
                OmsType::Hedging
            }

            fn get_account(&self) -> Option<AccountAny> {
                None
            }

            fn generate_account_state(
                &self,
                _balances: Vec<AccountBalance>,
                _margins: Vec<MarginBalance>,
                _reported: bool,
                _ts_event: UnixNanos,
                _info: Option<Params>,
            ) -> anyhow::Result<()> {
                Ok(())
            }

            fn start(&mut self) -> anyhow::Result<()> {
                Ok(())
            }

            fn stop(&mut self) -> anyhow::Result<()> {
                Ok(())
            }

            fn generate_order_status_reports_task(
                &self,
                _cmd: &GenerateOrderStatusReports,
            ) -> Option<ExecutionReportTask<Vec<OrderStatusReport>>> {
                if self.inline_release.is_some() {
                    return None;
                }

                let report = self.report.clone();
                let finalized = self.finalized.clone();
                let finish_error = self.finish_error;
                Some(ExecutionReportTask::new(
                    async move { Ok(vec![report]) },
                    move |reports| {
                        finalized
                            .borrow_mut()
                            .extend(reports.iter().filter_map(|report| report.client_order_id));

                        if finish_error {
                            anyhow::bail!("finalization rejected");
                        }

                        Ok(reports)
                    },
                ))
            }

            fn generate_order_status_report_task(
                &self,
                _cmd: &GenerateOrderStatusReport,
            ) -> Option<ExecutionReportTask<Option<OrderStatusReport>>> {
                Some(ExecutionReportTask::new(
                    std::future::pending::<anyhow::Result<Option<OrderStatusReport>>>(),
                    Ok,
                ))
            }

            async fn generate_order_status_reports(
                &self,
                _cmd: &GenerateOrderStatusReports,
            ) -> anyhow::Result<Vec<OrderStatusReport>> {
                self.inline_started.set(true);
                self.inline_release.as_ref().unwrap().notified().await;
                Ok(vec![self.report.clone()])
            }
        }

        #[derive(Debug)]
        struct CarriedReportClient {
            connected: Rc<Cell<bool>>,
            fills_started: std::sync::Arc<tokio::sync::Notify>,
            finalized: Rc<RefCell<Vec<ClientOrderId>>>,
        }

        #[async_trait::async_trait(?Send)]
        impl ExecutionClient for CarriedReportClient {
            fn is_connected(&self) -> bool {
                self.connected.get()
            }

            async fn connect(&mut self) -> anyhow::Result<()> {
                self.connected.set(true);
                Ok(())
            }

            async fn disconnect(&mut self) -> anyhow::Result<()> {
                self.connected.set(false);
                Ok(())
            }

            fn client_id(&self) -> ClientId {
                ClientId::from("CARRIED")
            }

            fn account_id(&self) -> AccountId {
                AccountId::from("TEST-001")
            }

            fn venue(&self) -> Venue {
                Venue::from("BINANCE")
            }

            fn oms_type(&self) -> OmsType {
                OmsType::Netting
            }

            fn get_account(&self) -> Option<AccountAny> {
                None
            }

            fn start(&mut self) -> anyhow::Result<()> {
                Ok(())
            }

            fn stop(&mut self) -> anyhow::Result<()> {
                Ok(())
            }

            fn generate_account_state(
                &self,
                _: Vec<AccountBalance>,
                _: Vec<MarginBalance>,
                _: bool,
                _: UnixNanos,
                _: Option<Params>,
            ) -> anyhow::Result<()> {
                Ok(())
            }

            async fn generate_order_status_reports(
                &self,
                _: &GenerateOrderStatusReports,
            ) -> anyhow::Result<Vec<OrderStatusReport>> {
                Ok(Vec::new())
            }

            fn generate_order_status_report_task(
                &self,
                cmd: &GenerateOrderStatusReport,
            ) -> Option<ExecutionReportTask<Option<OrderStatusReport>>> {
                let id = cmd.client_order_id.unwrap();
                let mut report = deadline_order_report(0);
                report.client_order_id = Some(id);
                report.venue_order_id = cmd.venue_order_id.unwrap();
                report.order_status = OrderStatus::Canceled;
                report.quantity = Quantity::from("10.0");
                report.filled_qty = Quantity::from(if id == ClientOrderId::from("O-CARRIED-0") {
                    "0.0"
                } else {
                    "1.0"
                });

                let finalized = self.finalized.clone();
                Some(ExecutionReportTask::new(
                    async move { Ok(Some(report)) },
                    move |report| {
                        finalized.borrow_mut().push(id);
                        Ok(report)
                    },
                ))
            }

            fn generate_fill_reports_task(
                &self,
                _: &GenerateFillReports,
            ) -> Option<ExecutionReportTask<Vec<FillReport>>> {
                let started = self.fills_started.clone();
                Some(ExecutionReportTask::new(
                    async move {
                        started.notify_one();
                        std::future::pending::<anyhow::Result<Vec<FillReport>>>().await
                    },
                    Ok,
                ))
            }
        }

        #[rstest]
        #[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
        #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
        async fn test_targeted_report_acceptance_cancellation_dispatches_only_before_fatal_error(
            #[values(false, true)] fatal: bool,
        ) {
            actor::clear_callbacks().unwrap();
            let fills_started = std::sync::Arc::new(tokio::sync::Notify::new());
            let finalized = Rc::new(RefCell::new(Vec::new()));

            let config = LiveNodeConfig {
                exec_engine: crate::config::LiveExecutionEngineConfig {
                    reconciliation: false,
                    inflight_check_interval_ms: 0,
                    inflight_check_threshold_ms: 0,
                    open_check_interval_secs: Some(0.1),
                    open_check_lookback_mins: None,
                    open_check_threshold_ms: 0,
                    open_check_missing_retries: 1,
                    open_check_open_only: false,
                    max_single_order_queries_per_cycle: 2,
                    single_order_query_delay_ms: 0,
                    ..Default::default()
                },
                delay_post_stop: Duration::ZERO,
                ..Default::default()
            };

            let mut node =
                LiveNode::build("CarriedFatalBoundary".to_string(), Some(config)).unwrap();

            let client = LiveExecutionClient::new(Box::new(CarriedReportClient {
                connected: Rc::new(Cell::new(false)),
                fills_started: fills_started.clone(),
                finalized: finalized.clone(),
            }));

            node.kernel
                .exec_engine
                .borrow_mut()
                .register_client(Box::new(client.clone()))
                .unwrap();
            node.exec_clients.push(client);
            let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
            node.kernel
                .cache
                .borrow_mut()
                .add_instrument(instrument.clone())
                .unwrap();

            for index in 0..2 {
                insert_accepted_limit_order_in_node(
                    &node,
                    AccountId::from("TEST-001"),
                    ClientId::from("CARRIED"),
                    instrument.id(),
                    ClientOrderId::from(format!("O-CARRIED-{index}")),
                    VenueOrderId::from(format!("V-CARRIED-{index}")),
                );
            }

            let handle = node.handle();

            let driver = async {
                fills_started.notified().await;

                if fatal {
                    crate::dispatch::tests::latch_callback_failure();
                } else {
                    handle.stop();
                }
            };

            let (result, ()) = dst::time::timeout(Duration::from_secs(5), async {
                tokio::join!(node.run_with_mode(NodeRunMode::Hosted), driver)
            })
            .await
            .unwrap();

            assert_eq!(result.is_err(), fatal);

            if fatal {
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("Callback delivery unwound")
                );
            }

            assert_eq!(
                *finalized.borrow(),
                vec![
                    ClientOrderId::from("O-CARRIED-0"),
                    ClientOrderId::from("O-CARRIED-1")
                ]
            );
            assert_eq!(
                node.kernel
                    .cache
                    .borrow()
                    .order(&ClientOrderId::from("O-CARRIED-0"))
                    .unwrap()
                    .status(),
                if fatal {
                    OrderStatus::Accepted
                } else {
                    OrderStatus::Canceled
                }
            );
            assert_eq!(
                node.kernel
                    .cache
                    .borrow()
                    .order(&ClientOrderId::from("O-CARRIED-1"))
                    .unwrap()
                    .status(),
                OrderStatus::Accepted
            );
            let id = ClientOrderId::from("O-CARRIED-1");
            node.exec_manager.register_inflight(id, UUID4::new());
            #[cfg(all(feature = "simulation", madsim))]
            madsim::time::advance(Duration::from_nanos(1));

            #[cfg(not(all(feature = "simulation", madsim)))]
            {
                // Keep worker coordination on real time; pause only for the inflight clock boundary
                tokio::time::pause();
                tokio::time::advance(Duration::from_nanos(1)).await;
            }

            let check = node.exec_manager.check_inflight_orders();
            assert!(check.queries.iter().any(
                |cmd| matches!(cmd,TradingCommand::QueryOrder(query) if query.client_order_id==id)
            ));
            node.dispose();
            assert_eq!(actor::callback_failure(), None);
        }
    }

    mod shutdown {
        use nautilus_common::{
            clients::ExecutionReportTask,
            component::component_state,
            enums::ComponentState,
            messages::{
                data::UnsubscribeCommand,
                execution::{CancelOrder, QueryOrder},
            },
            msgbus::stubs::get_any_saving_handler,
        };
        #[cfg(feature = "python")]
        use pyo3::{prelude::*, types::PyDict};

        use super::*;
        #[cfg(feature = "python")]
        use crate::python::node::PyLiveNode;

        #[tokio::test]
        async fn test_final_drain_blocks_subscriptions_and_preserves_data_and_cleanup() {
            let client_id = ClientId::from("EXTERNAL");

            let config = LiveNodeConfig {
                data_engine: crate::config::LiveDataEngineConfig {
                    external_clients: Some(vec![client_id]),
                    ..Default::default()
                },
                ..Default::default()
            };

            let mut node = LiveNode::build("FinalDrainNode".to_string(), Some(config)).unwrap();
            let topic = format!("commands.data.{client_id}");
            let (handler, subscribes) = get_any_saving_handler::<SubscribeCommand>(None);
            msgbus::subscribe_any(topic.as_str().into(), handler, None);

            let subscribe = |instrument_id| {
                SubscribeCommand::Quotes(SubscribeQuotes::new(
                    instrument_id,
                    Some(client_id),
                    Some(Venue::from("SIM")),
                    UUID4::new(),
                    UnixNanos::from(40),
                    None,
                    None,
                ))
            };

            let active = subscribe(InstrumentId::from("AUD/USD.SIM"));
            node.kernel
                .data_engine
                .borrow_mut()
                .execute(DataCommand::Subscribe(active));
            assert_eq!(subscribes.get_messages().len(), 1);

            node.finalize_stop(Vec::new()).await.unwrap();
            let blocked = subscribe(InstrumentId::from("EUR/USD.SIM"));
            let sender = nautilus_common::runner::get_data_cmd_sender();
            sender.execute(DataCommand::Subscribe(blocked.clone()));
            get_data_event_sender().send(stub_data_event()).unwrap();
            node.drain_runner_pending();

            assert_eq!(subscribes.get_messages().len(), 1);
            assert_eq!(node.kernel.data_engine().command_count(), 2);
            assert_eq!(node.kernel.data_engine().data_count(), 1);

            let (handler, unsubscribes) = get_any_saving_handler::<UnsubscribeCommand>(None);
            msgbus::subscribe_any(topic.as_str().into(), handler, None);
            let unsubscribe = blocked.into_unsubscribe(UUID4::new(), UnixNanos::from(41), None);
            sender.execute(DataCommand::Unsubscribe(unsubscribe.clone()));
            node.drain_runner_pending();
            assert_eq!(
                serde_json::to_value(unsubscribes.get_messages()).unwrap(),
                serde_json::to_value([unsubscribe]).unwrap()
            );
            node.dispose();
        }

        #[cfg(not(madsim))]
        #[rstest]
        #[case::failed_first(false)]
        #[case::pending_first(true)]
        #[tokio::test(flavor = "current_thread")]
        async fn test_report_shutdown_timeout_preserves_observed_worker_failure(
            #[case] pending_first: bool,
        ) {
            let mut node = LiveNode::build("ReportShutdownNode".to_string(), None).unwrap();

            let command = GenerateOrderStatusReports::new(
                UUID4::new(),
                0.into(),
                true,
                None,
                None,
                None,
                None,
                None,
                None,
            );

            let (failed, failed_started, fail) = shutdown_report_client(true, Duration::ZERO);
            let mut failed_collection = Box::pin(failed.generate_order_status_reports(&command));
            tokio::select! {
                biased;
                started = failed_started => { started.unwrap(); },
                result = &mut failed_collection => panic!("worker completed before observation: {result:?}"),
            }
            drop(failed_collection);
            fail.send(()).unwrap();
            failed.wait_for_report_task_completion().await;

            let (pending, pending_started, release) = shutdown_report_client(false, Duration::ZERO);
            let mut pending_collection = Box::pin(pending.generate_order_status_reports(&command));
            tokio::select! {
                biased;
                started = pending_started => { started.unwrap(); },
                result = &mut pending_collection => panic!("worker completed before observation: {result:?}"),
            }
            drop(pending_collection);
            node.exec_clients = vec![failed, pending];

            if pending_first {
                node.exec_clients.reverse();
            }

            tokio::time::pause();
            let mut errors = Vec::new();
            let timed_out = tokio::time::timeout(
                Duration::from_millis(50),
                LiveNode::finish_report_tasks(&node.exec_clients, &mut errors),
            )
            .await;
            let observed = errors.clone();
            tokio::time::resume();
            release.send(()).unwrap();
            tokio::time::timeout(
                Duration::from_secs(5),
                LiveNode::finish_report_tasks(&node.exec_clients, &mut errors),
            )
            .await
            .unwrap();
            assert!(timed_out.is_err());
            assert_eq!(observed.len(), 1);
            assert!(observed[0].contains("SHUTDOWN report collection:"));
            assert!(observed[0].contains("report worker failed"));
            assert_eq!(errors, observed);
        }

        mod dst {
            use super::*;

            #[rstest]
            #[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
            #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
            async fn test_hosted_startup_aborts_when_connection_deadline_overflows() {
                let mut node = LiveNode::build("InvalidDeadlineNode".to_string(), None).unwrap();
                node.config.timeout_connection = Duration::MAX;

                let error = node.run_with_mode(NodeRunMode::Hosted).await.unwrap_err();

                assert!(!actor::callbacks_queued());
                assert_eq!(
                    error.to_string(),
                    "invalid LiveNodeConfig.timeout_connection: duration exceeds the monotonic deadline range"
                );
                assert_eq!(node.state(), NodeState::Stopped);
            }
        }

        #[cfg(not(madsim))]
        #[tokio::test(flavor = "current_thread", start_paused = true)]
        async fn test_report_shutdown_timeout_preserves_disconnect_budget() {
            let config = LiveNodeConfig {
                timeout_disconnection: Duration::from_millis(50),
                ..Default::default()
            };

            let mut node =
                LiveNode::build("ReportShutdownDisconnectNode".to_string(), Some(config)).unwrap();

            let (client, started, release) =
                shutdown_report_client(false, Duration::from_millis(15));
            node.kernel
                .exec_engine
                .borrow_mut()
                .register_client(Box::new(client.clone()))
                .unwrap();

            let command = GenerateOrderStatusReports::new(
                UUID4::new(),
                0.into(),
                true,
                None,
                None,
                None,
                None,
                None,
                None,
            );

            let mut collection = Box::pin(client.generate_order_status_reports(&command));
            tokio::select! {
                biased;
                started = started => { started.unwrap(); },
                result = &mut collection => panic!("worker completed before observation: {result:?}"),
            }
            drop(collection);
            node.exec_clients = vec![client.clone()];
            let failure = node.finalize_stop(Vec::new()).await.unwrap_err();
            let disconnected = node.kernel.check_engines_disconnected();

            // The report worker runs on a separate runtime, so bound its cleanup in real time
            tokio::time::resume();
            release.send(()).unwrap();

            let mut errors = Vec::new();
            tokio::time::timeout(
                Duration::from_secs(5),
                LiveNode::finish_report_tasks(&node.exec_clients, &mut errors),
            )
            .await
            .unwrap();

            assert!(
                failure
                    .to_string()
                    .contains("report collection shutdown timeout")
            );
            assert!(!failure.to_string().contains("disconnect timeout"));
            assert!(disconnected);
            assert!(!client.is_connected());
            assert_eq!(node.state(), NodeState::Stopped);
            assert!(errors.is_empty());
        }

        #[cfg(not(madsim))]
        fn shutdown_report_client(
            fail: bool,
            disconnect_delay: Duration,
        ) -> (
            LiveExecutionClient,
            tokio::sync::oneshot::Receiver<()>,
            std::sync::mpsc::Sender<()>,
        ) {
            let (started_sender, started) = tokio::sync::oneshot::channel();
            let (release, blocked) = std::sync::mpsc::channel();

            let task = ExecutionReportTask::new(
                async move {
                    started_sender.send(()).unwrap();
                    blocked.recv().unwrap();
                    assert!(!fail, "report worker failed");
                    Ok(Vec::new())
                },
                Ok,
            );

            let client = LiveExecutionClient::new(Box::new(ShutdownClient {
                connected: true,
                retain: false,
                disconnect_event: Rc::default(),
                submitted: Rc::default(),
                queries: Rc::default(),
                report_task: RefCell::new(Some(task)),
                disconnect_delay,
            }));

            (client, started, release)
        }

        #[derive(Debug, Default)]
        struct ShutdownClient {
            connected: bool,
            retain: bool,
            disconnect_event: Rc<RefCell<Option<OrderEventAny>>>,
            submitted: Rc<RefCell<Vec<SubmitOrder>>>,
            queries: Rc<Cell<usize>>,
            report_task: RefCell<Option<ExecutionReportTask<Vec<OrderStatusReport>>>>,
            disconnect_delay: Duration,
        }

        #[async_trait::async_trait(?Send)]
        impl ExecutionClient for ShutdownClient {
            fn is_connected(&self) -> bool {
                self.connected
            }

            fn client_id(&self) -> ClientId {
                ClientId::from("SHUTDOWN")
            }

            fn account_id(&self) -> AccountId {
                AccountId::from("BINANCE-001")
            }

            fn venue(&self) -> Venue {
                crypto_perpetual_ethusdt().id().venue
            }

            fn oms_type(&self) -> OmsType {
                OmsType::Netting
            }

            fn get_account(&self) -> Option<AccountAny> {
                None
            }

            fn generate_order_status_reports_task(
                &self,
                _command: &GenerateOrderStatusReports,
            ) -> Option<ExecutionReportTask<Vec<OrderStatusReport>>> {
                self.report_task.borrow_mut().take()
            }

            fn retain_unresolved_submissions(&self) -> bool {
                self.retain
            }

            fn generate_account_state(
                &self,
                _balances: Vec<AccountBalance>,
                _margins: Vec<MarginBalance>,
                _reported: bool,
                _ts_event: UnixNanos,
                _info: Option<Params>,
            ) -> anyhow::Result<()> {
                Ok(())
            }

            fn start(&mut self) -> anyhow::Result<()> {
                self.connected = true;
                Ok(())
            }

            fn stop(&mut self) -> anyhow::Result<()> {
                self.connected = false;
                Ok(())
            }

            async fn disconnect(&mut self) -> anyhow::Result<()> {
                if !self.disconnect_delay.is_zero() {
                    tokio::time::sleep(self.disconnect_delay).await;
                }

                self.connected = false;

                if let Some(event) = self.disconnect_event.borrow_mut().take() {
                    get_exec_event_sender().send(ExecutionEvent::Order(event))?;
                }

                Ok(())
            }

            fn submit_order(&self, command: SubmitOrder) -> anyhow::Result<()> {
                let mut order = OrderAny::try_from(command.order_init.clone())?;
                let submitted = TestOrderEventStubs::submitted(&order, self.account_id());
                order.apply(submitted.clone())?;
                order.apply(TestOrderEventStubs::accepted(
                    &order,
                    self.account_id(),
                    VenueOrderId::from(format!("V-{}", order.client_order_id()).as_str()),
                ))?;
                let fill = OrderFilledTestBuilder::new(
                    &order,
                    &InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt()),
                )
                .position_id(command.position_id.expect("managed exit position"))
                .last_px(Price::from("100.00"))
                .commission(Money::zero(Currency::USDT()))
                .build();
                self.submitted.borrow_mut().push(command);
                get_exec_event_sender().send(ExecutionEvent::Order(submitted))?;
                get_exec_event_sender().send(ExecutionEvent::Order(fill))?;
                Ok(())
            }

            fn query_order(&self, _command: QueryOrder) -> anyhow::Result<()> {
                self.queries.set(self.queries.get() + 1);
                Ok(())
            }

            fn cancel_order(&self, _command: CancelOrder) -> anyhow::Result<()> {
                // An unacknowledged submission has no cancel outcome to report.
                Ok(())
            }
        }

        fn shutdown_node(
            policy: SubmissionRecoveryPolicy,
            client: ShutdownClient,
            manage_stop: bool,
        ) -> (LiveNode, OrderAny) {
            let config = LiveNodeConfig {
                exec_engine: crate::config::LiveExecutionEngineConfig {
                    reconciliation: false,
                    inflight_check_threshold_ms: 0,
                    inflight_check_retries: 1,
                    submission_recovery_policy: policy,
                    ..Default::default()
                },
                timeout_connection: Duration::ZERO,
                timeout_reconciliation: Duration::ZERO,
                timeout_portfolio: Duration::ZERO,
                timeout_disconnection: Duration::from_millis(10),
                delay_post_stop: Duration::from_millis(if manage_stop { 250 } else { 50 }),
                ..Default::default()
            };

            let mut node = LiveNode::build("SubmissionShutdown".to_string(), Some(config)).unwrap();
            let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
            let account_id = client.account_id();
            let client_id = client.client_id();
            let strategy_id = StrategyId::from("SHUTDOWN-001");
            node.exec_manager.register_submission_retention(&client);
            node.kernel
                .exec_engine
                .borrow_mut()
                .register_client(Box::new(client))
                .unwrap();
            node.kernel
                .exec_engine
                .borrow_mut()
                .register_venue_routing(client_id, instrument.id().venue)
                .unwrap();
            node.kernel
                .cache
                .borrow_mut()
                .add_instrument(instrument.clone())
                .unwrap();
            node.kernel
                .cache
                .borrow_mut()
                .add_quote(QuoteTick::new(
                    instrument.id(),
                    Price::from("100.00"),
                    Price::from("100.01"),
                    Quantity::from("10.000"),
                    Quantity::from("10.000"),
                    UnixNanos::default(),
                    UnixNanos::default(),
                ))
                .unwrap();
            node.kernel
                .cache
                .borrow_mut()
                .add_account(AccountAny::Margin(MarginAccount::new(
                    AccountState::new(
                        account_id,
                        AccountType::Margin,
                        vec![AccountBalance::new(
                            Money::from("1000000 USDT"),
                            Money::zero(Currency::USDT()),
                            Money::from("1000000 USDT"),
                        )],
                        Vec::new(),
                        true,
                        UUID4::new(),
                        UnixNanos::default(),
                        UnixNanos::default(),
                        Some(Currency::USDT()),
                    ),
                    true,
                )))
                .unwrap();
            node.add_strategy(TestStrategy::new(StrategyConfig {
                strategy_id: Some(strategy_id),
                oms_type: Some(OmsType::Netting),
                manage_stop,
                market_exit_interval_ms: 5,
                // Exit checks tick in real time, so a stalled test thread must not exhaust them
                market_exit_max_attempts: u64::MAX,
                ..Default::default()
            }))
            .unwrap();

            let order = OrderTestBuilder::new(OrderType::Limit)
                .trader_id(node.trader_id())
                .strategy_id(strategy_id)
                .client_order_id(ClientOrderId::from("O-SHUTDOWN"))
                .instrument_id(instrument.id())
                .quantity(Quantity::from("1.000"))
                .price(Price::from("100.00"))
                .build();
            node.observe_exec_command_before_dispatch(&TradingCommand::SubmitOrder(
                SubmitOrder::from_order(
                    &order,
                    node.trader_id(),
                    Some(client_id),
                    None,
                    UUID4::new(),
                    UnixNanos::default(),
                ),
            ));
            node.kernel
                .cache
                .borrow_mut()
                .add_order(order.clone(), None, Some(client_id), false)
                .unwrap();
            node.process_exec_event(ExecutionEvent::Order(TestOrderEventStubs::submitted(
                &order, account_id,
            )));
            (node, order)
        }

        #[rstest]
        #[case::default(SubmissionRecoveryPolicy::ResolveLocally, false, false, false)]
        #[case::active(SubmissionRecoveryPolicy::RetainUnresolved, false, false, false)]
        #[case::exhausted(SubmissionRecoveryPolicy::RetainUnresolved, false, true, false)]
        #[case::client_required(SubmissionRecoveryPolicy::ResolveLocally, true, true, false)]
        #[case::after_deadline(SubmissionRecoveryPolicy::RetainUnresolved, false, true, true)]
        #[tokio::test(start_paused = true)]
        async fn test_submission_shutdown_boundary(
            #[values(false, true)] hosted: bool,
            #[case] policy: SubmissionRecoveryPolicy,
            #[case] client_retains: bool,
            #[case] exhaust: bool,
            #[case] evidence_on_disconnect: bool,
        ) {
            let queries = Rc::new(Cell::new(0));
            let disconnect_event = Rc::default();

            let (mut node, order) = shutdown_node(
                policy,
                ShutdownClient {
                    connected: false,
                    retain: client_retains,
                    disconnect_event: Rc::clone(&disconnect_event),
                    submitted: Rc::default(),
                    queries: queries.clone(),
                    report_task: RefCell::default(),
                    disconnect_delay: Duration::ZERO,
                },
                false,
            );

            if evidence_on_disconnect {
                *disconnect_event.borrow_mut() = Some(TestOrderEventStubs::accepted(
                    &order,
                    AccountId::from("BINANCE-001"),
                    VenueOrderId::from("V-SHUTDOWN"),
                ));
            }

            if exhaust {
                tokio::time::advance(Duration::from_millis(1)).await;
                let result = node.exec_manager.check_inflight_orders();
                assert!(result.queries.is_empty());
                assert!(result.events.is_empty());
                assert_eq!(
                    node.exec_manager
                        .take_submission_recovery_exhaustions()
                        .len(),
                    1
                );
            }

            let start = tokio::time::Instant::now();

            let result = if hosted {
                let handle = node.handle();

                let stop = tokio::spawn(async move {
                    while !handle.is_running() {
                        tokio::task::yield_now().await;
                    }

                    handle.stop();
                });

                let result = node.run_with_mode(NodeRunMode::Hosted).await;
                stop.await.unwrap();
                result
            } else {
                node.start().await.unwrap();
                node.stop().await
            };

            if policy == SubmissionRecoveryPolicy::RetainUnresolved || client_retains {
                let error = result.unwrap_err().to_string();
                assert!(
                    error.contains("Submission recovery incomplete at shutdown"),
                    "{error}"
                );
                assert!(error.contains(order.client_order_id().as_str()), "{error}");
            } else {
                result.unwrap();
            }

            assert!(start.elapsed() < Duration::from_millis(200));
            assert_eq!(node.state(), NodeState::Stopped);
            assert!(node.kernel.check_engines_disconnected());
            assert_eq!(queries.get(), 0);
            assert_eq!(
                node.kernel
                    .cache
                    .borrow()
                    .order(&order.client_order_id())
                    .unwrap()
                    .status(),
                if evidence_on_disconnect {
                    OrderStatus::Accepted
                } else {
                    OrderStatus::Submitted
                },
            );
            node.dispose();
        }

        #[rstest]
        #[tokio::test(start_paused = true)]
        async fn test_final_callback_settles_in_channel_order(#[values(false, true)] fatal: bool) {
            const FIRST_BATCH: usize = 1024;

            let client = ShutdownClient::default();
            let disconnect_event = client.disconnect_event.clone();
            let account_id = client.account_id();
            let (mut node, order) =
                shutdown_node(SubmissionRecoveryPolicy::RetainUnresolved, client, false);
            let venue_order_id = VenueOrderId::from("V-SHUTDOWN");
            *disconnect_event.borrow_mut() = Some(TestOrderEventStubs::accepted(
                &order,
                account_id,
                venue_order_id,
            ));
            let canceled = TestOrderEventStubs::canceled(&order, account_id, Some(venue_order_id));
            let exec_engine = node.kernel.exec_engine.clone();
            let cache = node.kernel.cache.clone();
            let trace = Rc::new(RefCell::new(Vec::<String>::new()));
            let observed = trace.clone();

            register_actor(TurnActor);
            msgbus::subscribe_order_events(
                get_event_order_topic(order.strategy_id()).into(),
                TypedHandler::from(move |event: &OrderEventAny| {
                    observed
                        .borrow_mut()
                        .push(format!("{:?}", event.event_type()));

                    if matches!(event, OrderEventAny::Accepted(_)) {
                        for ordinal in 0..FIRST_BATCH {
                            queue_turn_callback(&observed, move || ordinal.to_string());
                        }

                        let canceled = canceled.clone();
                        let exec_engine = exec_engine.clone();
                        let cache = cache.clone();
                        queue_turn_callback(&observed, move || {
                            assert!(exec_engine.try_borrow_mut().is_ok());
                            assert!(cache.try_borrow_mut().is_ok());
                            get_data_event_sender().send(stub_data_event()).unwrap();
                            get_exec_event_sender()
                                .send(ExecutionEvent::Order(canceled))
                                .unwrap();

                            if fatal {
                                latch_publication_failure();
                            }

                            "callback".to_string()
                        });
                    }
                }),
                None,
            );

            let handle = node.handle();
            let stop = async {
                while !handle.is_running() {
                    tokio::task::yield_now().await;
                }

                handle.stop();
            };

            let (result, ()) = tokio::join!(node.run_with_mode(NodeRunMode::Hosted), stop);

            let error = result.unwrap_err().to_string();
            assert!(error.contains("Submission recovery incomplete at shutdown"));
            assert_eq!(error.contains("Callback publication unwound"), fatal);
            assert_eq!(node.kernel.data_engine().data_count(), 0);

            let mut expected = vec!["Accepted".to_string()];
            expected.extend((0..FIRST_BATCH).map(|ordinal| ordinal.to_string()));
            expected.push("callback".to_string());

            if fatal {
                assert_eq!(
                    actor::callback_failure(),
                    Some(CallbackDispatchError::PublicationUnwound)
                );
            } else {
                expected.push("Canceled".to_string());
                assert_eq!(actor::callback_failure(), None);
            }

            assert_eq!(*trace.borrow(), expected);
            node.dispose();
        }

        #[rstest]
        #[tokio::test(start_paused = true)]
        async fn test_submission_shutdown_late_fill_completes_managed_exit(
            #[values(false, true)] hosted: bool,
        ) {
            let submitted = Rc::new(RefCell::new(Vec::new()));

            let (mut node, order) = shutdown_node(
                SubmissionRecoveryPolicy::RetainUnresolved,
                ShutdownClient {
                    connected: false,
                    retain: false,
                    disconnect_event: Rc::default(),
                    submitted: submitted.clone(),
                    queries: Rc::default(),
                    report_task: RefCell::default(),
                    disconnect_delay: Duration::ZERO,
                },
                true,
            );

            tokio::time::advance(Duration::from_millis(1)).await;
            let exhausted = node.exec_manager.check_inflight_orders();
            assert!(exhausted.events.is_empty());
            assert!(exhausted.queries.is_empty());
            assert_eq!(
                node.exec_manager
                    .take_submission_recovery_exhaustions()
                    .len(),
                1
            );
            let fill = OrderFilledTestBuilder::new(
                &order,
                &InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt()),
            )
            .account_id(AccountId::from("BINANCE-001"))
            .without_position_id()
            .last_px(Price::from("100.00"))
            .commission(Money::zero(Currency::USDT()))
            .build();
            let handle = node.handle();

            if !hosted {
                node.start().await.unwrap();
            }

            let sender = get_exec_event_sender();
            let strategy_id = order.strategy_id().inner();

            let late_fill = tokio::spawn(async move {
                tokio::time::timeout(Duration::from_secs(1), async {
                    if hosted {
                        while !handle.is_running() {
                            tokio::time::sleep(Duration::from_millis(1)).await;
                        }

                        handle.stop();
                    }

                    while handle.state() != NodeState::ShuttingDown {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                })
                .await
                .expect("node should begin shutdown");

                sender.send(ExecutionEvent::Order(fill)).unwrap();

                // The exit timer runs on the shared runtime. Keep the test clock from advancing
                // to the shutdown deadline while its callbacks are still in flight.
                let deadline = std::time::Instant::now() + Duration::from_secs(30);

                while component_state(&strategy_id).unwrap() != ComponentState::Stopped {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "managed exit timed out"
                    );
                    tokio::task::yield_now().await;
                }
            });

            if hosted {
                node.run_with_mode(NodeRunMode::Hosted).await.unwrap();
            } else {
                node.stop().await.unwrap();
            }

            late_fill.await.unwrap();
            let final_drain = node.handle().metrics_snapshot().final_drain.unwrap();
            assert!(final_drain.complete);
            let commands = submitted.borrow();
            assert_eq!(commands.len(), 1);
            assert_eq!(commands[0].order_init.order_side, OrderSide::Sell);
            assert!(commands[0].order_init.reduce_only);
            let cache = node.kernel.cache.borrow();
            assert_eq!(
                cache.order(&order.client_order_id()).unwrap().status(),
                OrderStatus::Filled
            );
            assert_eq!(
                cache.order(&commands[0].client_order_id).unwrap().status(),
                OrderStatus::Filled
            );
            assert_eq!(cache.positions_open_count(None, None, None, None, None), 0);
            assert_eq!(
                cache.positions_closed_count(None, None, None, None, None),
                1
            );
            assert_eq!(cache.orders_inflight_count(None, None, None, None, None), 0);
            assert!(node.exec_manager.unresolved_submission_ids().is_empty());
            assert_eq!(
                component_state(&order.strategy_id().inner()).unwrap(),
                ComponentState::Stopped,
            );
            drop(cache);
            assert_eq!(node.state(), NodeState::Stopped);
            node.dispose();
        }

        #[derive(Debug)]
        struct ManagedStopStrategy {
            core: StrategyCore,
            trace: Rc<RefCell<Vec<&'static str>>>,
            exit_started: Rc<tokio::sync::Notify>,
            disconnect_event: Rc<RefCell<Option<OrderEventAny>>>,
        }

        impl DataActor for ManagedStopStrategy {
            fn on_stop(&mut self) -> anyhow::Result<()> {
                // The client takes its disconnect event when it disconnects
                self.trace
                    .borrow_mut()
                    .push(if self.disconnect_event.borrow().is_some() {
                        "stop"
                    } else {
                        "stop after disconnect"
                    });

                Ok(())
            }
        }

        nautilus_strategy!(ManagedStopStrategy, {
            fn on_market_exit(&mut self) {
                self.trace.borrow_mut().push("market_exit");
                self.exit_started.notify_one();
            }

            fn post_market_exit(&mut self) {
                self.trace.borrow_mut().push("post_market_exit");
            }

            fn on_order_accepted(&mut self, _event: OrderAccepted) {
                self.trace.borrow_mut().push("order_accepted");
            }
        });

        #[rstest]
        #[tokio::test(start_paused = true)]
        async fn test_callback_failure_stops_managed_strategies(
            #[values("running", "exiting", "final_pass")] failure_point: &str,
        ) {
            let client = ShutdownClient::default();
            let disconnect_event = client.disconnect_event.clone();
            let account_id = client.account_id();
            let client_id = client.client_id();
            let (mut node, order) =
                shutdown_node(SubmissionRecoveryPolicy::ResolveLocally, client, true);

            *disconnect_event.borrow_mut() =
                Some(TestOrderEventStubs::canceled(&order, account_id, None));

            if failure_point == "final_pass" {
                msgbus::subscribe_order_events(
                    get_event_order_topic(order.strategy_id()).into(),
                    TypedHandler::from(|event: &OrderEventAny| {
                        if matches!(event, OrderEventAny::Canceled(_)) {
                            latch_publication_failure();
                        }
                    }),
                    None,
                );
            }

            let strategy_id = StrategyId::from("MANAGED-002");
            let trace = Rc::new(RefCell::new(Vec::new()));
            let exit_started = Rc::new(tokio::sync::Notify::new());
            node.add_strategy(ManagedStopStrategy {
                core: StrategyCore::new(StrategyConfig {
                    strategy_id: Some(strategy_id),
                    manage_stop: true,
                    manage_gtd_expiry: true,
                    market_exit_interval_ms: 5,
                    // Exit checks tick in real time, so a stalled test thread must not exhaust them
                    market_exit_max_attempts: u64::MAX,
                    ..Default::default()
                }),
                trace: trace.clone(),
                exit_started: exit_started.clone(),
                disconnect_event,
            })
            .unwrap();

            // An open GTD order arms the expiry timer at start and keeps the market exit pending
            let expire_time =
                UnixNanos::from(node.kernel.generate_timestamp_ns().as_u64() + 3_600_000_000_000);
            let gtd_order = OrderTestBuilder::new(OrderType::Limit)
                .trader_id(node.trader_id())
                .strategy_id(strategy_id)
                .client_order_id(ClientOrderId::from("O-MANAGED-GTD"))
                .instrument_id(order.instrument_id())
                .quantity(Quantity::from("1.000"))
                .price(Price::from("90.00"))
                .time_in_force(TimeInForce::Gtd)
                .expire_time(expire_time)
                .build();
            let accepted = TestOrderEventStubs::accepted(
                &gtd_order,
                account_id,
                VenueOrderId::from("V-MANAGED-GTD"),
            );

            {
                let mut cache = node.kernel.cache.borrow_mut();
                cache
                    .add_order(gtd_order.clone(), None, Some(client_id), false)
                    .unwrap();
                cache
                    .update_order(&TestOrderEventStubs::submitted(&gtd_order, account_id))
                    .unwrap();
                cache.update_order(&accepted).unwrap();
            }

            let handle = node.handle();
            let fail = async {
                while !handle.is_running() {
                    tokio::task::yield_now().await;
                }

                if failure_point != "running" {
                    handle.stop();
                    exit_started.notified().await;
                }

                if failure_point == "exiting" {
                    latch_publication_failure();
                    // Wakes the loop so that its next drain reports the failure
                    get_data_event_sender().send(stub_data_event()).unwrap();
                } else if failure_point == "running" {
                    latch_publication_failure();
                }
            };

            let (result, ()) = tokio::join!(node.run_with_mode(NodeRunMode::Hosted), fail);

            let error = result.unwrap_err();
            let trace_after_run = trace.borrow().clone();
            let topic = get_event_order_topic(strategy_id);
            msgbus::publish_order_event(topic, &accepted);
            let entry = ActorEntry::<ManagedStopStrategy>::find(&strategy_id.inner()).unwrap();

            let (is_exiting, has_gtd_timer, timer_names) = entry
                .step(|strategy| {
                    (
                        strategy.is_exiting(),
                        strategy.has_gtd_expiry_timer(&gtd_order.client_order_id()),
                        strategy.clock().timer_names(),
                    )
                })
                .unwrap();

            let strategy_states = [
                component_state(&order.strategy_id().inner()).unwrap(),
                component_state(&strategy_id.inner()).unwrap(),
            ];

            let failure = actor::callback_failure();
            node.dispose();

            let expected = if failure_point == "final_pass" {
                "Callback publication unwound; Failed to stop trader components: \
                 strategy SHUTDOWN-001 did not stop before the shutdown deadline; \
                 strategy MANAGED-002 did not stop before the shutdown deadline"
            } else {
                "Callback publication unwound"
            };

            assert_eq!(error.to_string(), expected);
            assert_eq!(
                error.downcast_ref::<CallbackDispatchError>(),
                Some(&CallbackDispatchError::PublicationUnwound)
            );
            assert_eq!(failure, Some(CallbackDispatchError::PublicationUnwound));
            assert_eq!(node.state(), NodeState::Stopped);
            assert_eq!(strategy_states, [ComponentState::Stopped; 2]);
            assert!(!is_exiting);
            assert!(!has_gtd_timer);
            assert_eq!(timer_names, Vec::<String>::new());
            assert_eq!(
                trace_after_run,
                match failure_point {
                    "running" => vec!["stop"],
                    _ => vec!["market_exit", "stop"],
                }
            );
            assert_eq!(*trace.borrow(), trace_after_run);
            assert_eq!(actor::clear_callbacks(), Ok(()));
        }

        #[cfg(feature = "python")]
        #[derive(Debug)]
        struct FailingStopActor {
            core: DataActorCore,
        }

        #[cfg(feature = "python")]
        nautilus_actor!(FailingStopActor);

        #[cfg(feature = "python")]
        impl DataActor for FailingStopActor {
            fn on_stop(&mut self) -> anyhow::Result<()> {
                let callback = TimeEventCallback::RustLocal(Rc::new(move |_| {
                    super::latch_publication_failure();
                }));

                nautilus_common::runner::get_time_event_sender().send(TimeEventMessage::new(
                    TimeEvent::new(
                        "shutdown-callback-failure".into(),
                        UUID4::new(),
                        UnixNanos::default(),
                        UnixNanos::default(),
                    ),
                    callback,
                ));
                Ok(())
            }
        }

        #[cfg(feature = "python")]
        #[rstest]
        fn test_submission_shutdown_python_result(
            #[values("stop", "cancel", "timeout")] mode: &str,
            #[values(false, true)] retain: bool,
            #[values(false, true)] callback_failure: bool,
        ) {
            Python::initialize();

            let (mut node, order) = shutdown_node(
                if retain {
                    SubmissionRecoveryPolicy::RetainUnresolved
                } else {
                    SubmissionRecoveryPolicy::ResolveLocally
                },
                ShutdownClient {
                    connected: false,
                    retain: false,
                    disconnect_event: Rc::default(),
                    submitted: Rc::default(),
                    queries: Rc::default(),
                    report_task: RefCell::default(),
                    disconnect_delay: Duration::ZERO,
                },
                false,
            );

            if callback_failure {
                node.add_actor(FailingStopActor {
                    core: DataActorCore::new(DataActorConfig {
                        actor_id: Some(ActorId::from("SHUTDOWN-CALLBACK-FAILURE")),
                        ..Default::default()
                    }),
                })
                .unwrap();
            }

            let handle = node.handle();
            let cache = node.kernel.cache.clone();

            Python::attach(|py| {
                let locals = PyDict::new(py);
                locals.set_item("mode", mode).unwrap();
                locals.set_item("retain", retain).unwrap();
                locals
                    .set_item("callback_failure", callback_failure)
                    .unwrap();
                locals
                    .set_item("node", Py::new(py, PyLiveNode::new(node)).unwrap())
                    .unwrap();
                py.run(
                    pyo3::ffi::c_str!(
                        r#"
import asyncio

async def exercise():
    handle = node.handle()
    task = asyncio.create_task(node.run_async())

    while not handle.is_running:

        if task.done():
            await task
        await asyncio.sleep(0)

    try:

        if mode == "stop":
            handle.stop()
            await task
        elif mode == "cancel":
            task.cancel()
            await task
        else:
            async with asyncio.timeout(0):
                await task
    except BaseException as error:
        expected = {"stop": RuntimeError, "cancel": asyncio.CancelledError, "timeout": TimeoutError}
        assert isinstance(error, expected[mode]), repr(error)
        causes = []
        while error is not None:
            causes.append(error)
            error = error.__cause__
        incomplete = [e for e in causes if "Submission recovery incomplete at shutdown" in str(e)]
        assert bool(incomplete) == retain, repr(causes)
        callbacks = [e for e in causes if "Callback publication unwound" in str(e)]
        assert bool(callbacks) == callback_failure, repr(causes)
        if retain:
            assert "O-SHUTDOWN" in str(incomplete[0])
    else:
        assert mode == "stop" and not retain and not callback_failure

    assert task.done()
    assert task.cancelled() == (mode != "stop")
    assert not handle.is_running

asyncio.run(exercise())
"#
                    ),
                    Some(&locals),
                    None,
                )
                .unwrap();

                assert_eq!(handle.state(), NodeState::Stopped);
                assert_eq!(
                    cache
                        .borrow()
                        .order(&order.client_order_id())
                        .unwrap()
                        .status(),
                    OrderStatus::Submitted,
                );
                locals
                    .get_item("node")
                    .unwrap()
                    .unwrap()
                    .call_method0("dispose")
                    .unwrap();
            });
        }
    }
}
