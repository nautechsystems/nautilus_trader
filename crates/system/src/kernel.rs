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

//! Kernel construction, component ownership, and run-lifecycle orchestration.
//!
//! # Architecture
//!
//! [`NautilusKernel`] owns the shared clock, cache, portfolio, trader, order emulator, and data,
//! risk, and execution engines around an in-process message bus. These components use
//! `Rc<RefCell<_>>`, so the kernel is not a cross-thread synchronization boundary.
//!
//! # Lifecycle
//!
//! Construction initializes logging, optional persistence, message-bus handlers, and shutdown
//! routing. Normal startup starts the engines before initializing the trader. Live callers then
//! connect data clients, let instrument events populate the cache, connect execution clients, and
//! call [`NautilusKernel::start_trader`]. Event-store replay instead restores state and skips
//! engines, clients, trader startup, and live reconciliation.
//!
//! Shutdown is split so [`NautilusKernel::stop_trader`] can emit residual events before
//! [`NautilusKernel::finalize_stop`] saves state, stops engines, cancels timers, and seals the
//! event-store run. [`NautilusKernel::reset`] retains the assembled system for reuse, while
//! [`NautilusKernel::dispose`] releases its resources.

#[cfg(feature = "streaming")]
use std::collections::HashSet;
use std::{
    cell::{Cell, Ref, RefCell},
    fmt::Debug,
    rc::Rc,
    time::Duration,
};

use nautilus_common::{
    cache::{Cache, CacheConfig, database::CacheDatabaseAdapter},
    clock::Clock,
    enums::{ComponentState, Environment},
    logging::{
        arm_shutdown_on_error, disarm_shutdown_on_error, headers, init_logging,
        logger::{LogGuard, LoggerConfig},
        try_drain_shutdown_on_error_trigger,
    },
    messages::system::ShutdownSystem,
    msgbus::{
        self, MessageBus, MessagingSwitchboard, ShareableMessageHandler, get_message_bus,
        set_message_bus,
    },
};
use nautilus_core::{UUID4, UnixNanos};
use nautilus_data::engine::DataEngine;
use nautilus_execution::{
    engine::ExecutionEngine,
    order_emulator::{adapter::OrderEmulatorAdapter, emulator::OrderEmulator},
};
use nautilus_model::identifiers::{ClientId, TraderId};
#[cfg(feature = "streaming")]
use nautilus_persistence::{
    backend::{default_catalog_factories, default_writer_factories},
    catalog::factory::create_catalog,
    common::paths::{create_local_directory, environment_directory},
    config::{DataCatalogConfig, StreamingConfig},
    writer::{
        factory::{WriterConnectConfig, create_writer, replace_existing_writer_data_for_backend},
        feather::WriterClock,
        filter::WriterRecordFilter,
        subscription::StreamingSinkSubscription,
    },
};
use nautilus_portfolio::portfolio::Portfolio;
use nautilus_risk::engine::RiskEngine;
use nautilus_trading::strategy::MarketExitStopErrors;
use ustr::Ustr;

use crate::{
    builder::NautilusKernelBuilder,
    clock_factory::ClockFactory,
    config::NautilusKernelConfig,
    event_store::{EventStoreFactory, KernelEventStore, RegisteredComponents},
    trader::Trader,
};

/// Keeps immediate and deferred stop errors together until shutdown finishes.
#[must_use]
#[derive(Debug)]
pub struct TraderShutdown {
    initial: anyhow::Result<()>,
    exits: MarketExitStopErrors,
}

/// Core Nautilus system kernel.
///
/// Orchestrates data and execution engines, cache, clock, and messaging across environments.
pub struct NautilusKernel {
    /// The kernel name (for logging and identification).
    pub name: String,
    /// The unique instance identifier for this kernel.
    pub instance_id: UUID4,
    /// The machine identifier (hostname or similar).
    pub machine_id: String,
    /// The kernel configuration.
    pub config: Box<dyn NautilusKernelConfig>,
    /// The shared in-memory cache.
    pub cache: Rc<RefCell<Cache>>,
    /// The clock driving the kernel.
    pub clock: Rc<RefCell<dyn Clock>>,
    /// The portfolio manager.
    pub portfolio: Rc<RefCell<Portfolio>>,
    /// Guard for the logging subsystem (keeps logger thread alive).
    pub log_guard: LogGuard,
    /// The data engine instance.
    pub data_engine: Rc<RefCell<DataEngine>>,
    /// The risk engine instance.
    pub risk_engine: Rc<RefCell<RiskEngine>>,
    /// The execution engine instance.
    pub exec_engine: Rc<RefCell<ExecutionEngine>>,
    /// The order emulator for handling emulated orders.
    pub order_emulator: OrderEmulatorAdapter,
    /// The trader component (shared for [`Controller`](crate::controller::Controller) access).
    pub trader: Rc<RefCell<Trader>>,
    /// The UNIX timestamp (nanoseconds) when the kernel was created.
    pub ts_created: UnixNanos,
    /// The UNIX timestamp (nanoseconds) when the kernel was last started.
    pub ts_started: Option<UnixNanos>,
    /// The UNIX timestamp (nanoseconds) when the kernel was last shutdown.
    pub ts_shutdown: Option<UnixNanos>,
    shutdown_requested: Rc<Cell<bool>>,
    shutdown_reason: Rc<RefCell<Option<String>>>,
    event_store: Option<Box<dyn KernelEventStore>>,
    event_store_replay: bool,
    state_save_armed: bool,
    #[cfg(feature = "streaming")]
    streaming_writer: Option<(String, StreamingSinkSubscription)>,
}

impl Debug for NautilusKernel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(NautilusKernel))
            .field("name", &self.name)
            .field("instance_id", &self.instance_id)
            .field("machine_id", &self.machine_id)
            .field("environment", &self.config.environment())
            .finish_non_exhaustive()
    }
}

/// Optional construction-time dependencies for [`NautilusKernel`].
#[derive(Default)]
pub struct NautilusKernelDependencies {
    clock_factory: Option<ClockFactory>,
    cache_database: Option<Box<dyn CacheDatabaseAdapter>>,
    event_store_factory: Option<EventStoreFactory>,
}

impl Debug for NautilusKernelDependencies {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(NautilusKernelDependencies))
            .field("clock_factory", &self.clock_factory.is_some())
            .field("cache_database", &self.cache_database.is_some())
            .field("event_store_factory", &self.event_store_factory.is_some())
            .finish()
    }
}

impl NautilusKernelDependencies {
    /// Add a clock factory.
    #[must_use]
    pub fn with_clock_factory(mut self, clock_factory: Option<ClockFactory>) -> Self {
        self.clock_factory = clock_factory;
        self
    }

    /// Add a cache database adapter.
    #[must_use]
    pub fn with_cache_database(
        mut self,
        cache_database: Option<Box<dyn CacheDatabaseAdapter>>,
    ) -> Self {
        self.cache_database = cache_database;
        self
    }

    /// Add an event-store factory.
    #[must_use]
    pub fn with_event_store_factory(
        mut self,
        event_store_factory: Option<EventStoreFactory>,
    ) -> Self {
        self.event_store_factory = event_store_factory;
        self
    }
}

impl NautilusKernel {
    #[cfg(feature = "streaming")]
    fn setup_streaming_writer(
        environment: Environment,
        instance_id: UUID4,
        config: &StreamingConfig,
        clock: &Rc<RefCell<dyn Clock>>,
    ) -> anyhow::Result<(String, StreamingSinkSubscription)> {
        config.validate()?;

        let writer_path = config.writer_path.trim_end_matches('/');
        let separator = if writer_path.ends_with(std::path::is_separator) {
            ""
        } else {
            "/"
        };

        let uri = format!(
            "{writer_path}{separator}{}/{instance_id}",
            environment_directory(environment)
        );
        let catalog = config
            .catalog
            .as_ref()
            .map(DataCatalogConfig::connect_config);
        let mut connect = WriterConnectConfig::new(&uri, catalog);
        connect.rotation_config = config.rotation_config.to_writer_rotation_config()?;
        connect.flush_interval_ms = Some(config.flush_interval_ms);
        connect.params.clone_from(&config.params);
        connect.record_filter = Self::writer_record_filter(config);
        connect.promotion_interval_ms = config.promotion_interval_ms;
        connect.promote_on_close = config.promote_on_close;
        connect.delete_feather_after_promotion = config.delete_feather_after_promotion;
        connect.use_ts_event_for_ts_init = config.use_ts_event_for_ts_init;
        let backend = config.writer_backend();

        if config.replace_existing {
            // Writer creation follows replacement, so open the catalog first to fail before the
            // run directory is emptied.
            if let Some(catalog) = &config.catalog
                && let Some(catalog_connect) = &connect.catalog
            {
                create_local_directory(&catalog_connect.uri)?;
                create_catalog(
                    catalog.catalog_backend(),
                    catalog_connect,
                    &default_catalog_factories(),
                )?;
            }

            replace_existing_writer_data_for_backend(&backend, &connect)?;
        }

        let (writer_clock, bridge) = WriterClock::from_shared_clock(clock);
        let sink = create_writer(
            &backend,
            &connect,
            writer_clock,
            &default_writer_factories(),
        )?;
        let subscription = StreamingSinkSubscription::subscribe_named(
            Rc::new(RefCell::new(sink)),
            bridge.map(|atomic| (Rc::clone(clock), atomic)),
            uri.clone(),
        );

        log::info!("Writing data and events to {uri}");
        Ok((uri, subscription))
    }

    #[cfg(feature = "streaming")]
    fn writer_record_filter(config: &StreamingConfig) -> Option<WriterRecordFilter> {
        let mut filter = config
            .record_types
            .clone()
            .map_or_default(WriterRecordFilter::from_record_types);

        if let Some(data_types) = &config.data_types {
            for data_type in data_types {
                filter.insert(data_type.clone(), None);
            }
        }

        if let Some(instrument_types) = &config.instrument_types {
            for instrument_type in instrument_types {
                filter.insert_instrument_type(*instrument_type);
            }
        }

        if let Some(entries) = &config.record_filters {
            for entry in entries {
                filter.insert(entry.record_type, entry.identifiers.clone());
            }
        }

        (!filter.is_empty()).then_some(filter)
    }

    /// Create a new [`NautilusKernelBuilder`] for fluent configuration.
    #[must_use]
    pub const fn builder(
        name: String,
        trader_id: TraderId,
        environment: Environment,
    ) -> NautilusKernelBuilder {
        NautilusKernelBuilder::new(name, trader_id, environment)
    }

    /// Create a new [`NautilusKernel`] instance.
    ///
    /// # Errors
    ///
    /// Returns an error if the kernel fails to initialize.
    pub fn new<T: NautilusKernelConfig + 'static>(name: String, config: T) -> anyhow::Result<Self> {
        Self::new_with(name, config, None, None)
    }

    /// Create a new [`NautilusKernel`] instance with an injected cache database adapter.
    ///
    /// The adapter is passed straight to [`Cache::new`] so the kernel can restore
    /// generic cache state (including snapshot blobs anchored by the event store) from
    /// the durable backing store on startup, without an external caller pre-seeding the
    /// in-memory cache.
    ///
    /// # Errors
    ///
    /// Returns an error if the kernel fails to initialize.
    pub fn new_with_cache_database<T: NautilusKernelConfig + 'static>(
        name: String,
        config: T,
        cache_database: Option<Box<dyn CacheDatabaseAdapter>>,
    ) -> anyhow::Result<Self> {
        Self::new_with(name, config, cache_database, None)
    }

    /// Create a new [`NautilusKernel`] instance with optional cache database and event store
    /// injections.
    ///
    /// The cache adapter is passed to [`Cache::new`]; the event-store factory is invoked
    /// with the kernel's clock so the resulting [`KernelEventStore`] implementation shares
    /// the same time source the kernel uses to stamp `RunStarted`/`RunEnded` and any
    /// drop-seal fallback timestamp.
    ///
    /// # Errors
    ///
    /// Returns an error if the kernel fails to initialize or the event-store factory fails.
    pub fn new_with<T: NautilusKernelConfig + 'static>(
        name: String,
        config: T,
        cache_database: Option<Box<dyn CacheDatabaseAdapter>>,
        event_store_factory: Option<EventStoreFactory>,
    ) -> anyhow::Result<Self> {
        Self::new_with_dependencies(
            name,
            config,
            NautilusKernelDependencies::default()
                .with_cache_database(cache_database)
                .with_event_store_factory(event_store_factory),
        )
    }

    /// Create a new [`NautilusKernel`] instance with construction-time dependencies.
    ///
    /// # Errors
    ///
    /// Returns an error if the kernel fails to initialize or an injected factory fails.
    #[expect(
        clippy::too_many_lines,
        reason = "kernel construction keeps initialization order and ownership visible in one place"
    )]
    pub fn new_with_dependencies<T: NautilusKernelConfig + 'static>(
        name: String,
        config: T,
        dependencies: NautilusKernelDependencies,
    ) -> anyhow::Result<Self> {
        let risk_config = config.risk_engine().unwrap_or_default();
        risk_config.validate_initial_trading_state()?;

        let NautilusKernelDependencies {
            clock_factory,
            cache_database,
            event_store_factory,
        } = dependencies;
        let instance_id = config.instance_id().unwrap_or_default();
        let machine_id = Self::determine_machine_id()?;

        let logger_config = config.logging();
        let log_guard = Self::initialize_logging(config.trader_id(), instance_id, logger_config)?;
        headers::log_header(
            config.trader_id(),
            &machine_id,
            instance_id,
            Ustr::from(&name),
        );

        log::info!("Building system kernel");

        let clock_factory =
            clock_factory.unwrap_or_else(|| ClockFactory::for_environment(config.environment()));
        let clock = clock_factory.clock();
        let event_store = match event_store_factory {
            Some(factory) => Some(factory(instance_id, clock.clone())?),
            None => None,
        };
        let cache = Self::initialize_cache(config.cache(), cache_database);

        let msgbus = Rc::new(RefCell::new(MessageBus::new(
            config.trader_id(),
            instance_id,
            Some(name.clone()),
            None,
        )));
        set_message_bus(msgbus);

        if let Some(config) = config.msgbus()
            && let Some(filter) = config.types_filter
        {
            get_message_bus().borrow_mut().set_types_filter(filter);
        }

        let portfolio = Rc::new(RefCell::new(Portfolio::new(
            clock.clone(),
            cache.clone(),
            config.portfolio(),
        )));

        let risk_engine = RiskEngine::new(
            risk_config,
            portfolio.borrow().clone_shallow(),
            clock.clone(),
            cache.clone(),
        );
        let risk_engine = Rc::new(RefCell::new(risk_engine));

        let exec_engine = ExecutionEngine::new(clock.clone(), cache.clone(), config.exec_engine());
        let exec_engine = Rc::new(RefCell::new(exec_engine));

        let order_emulator = OrderEmulatorAdapter::new(clock.clone(), cache.clone());

        let data_engine = DataEngine::new(clock.clone(), cache.clone(), config.data_engine());
        #[cfg(feature = "streaming")]
        let mut data_engine = data_engine;
        #[cfg(feature = "streaming")]
        {
            let catalog_factories = default_catalog_factories();
            let mut unnamed_index = 0;
            let mut catalog_names = HashSet::new();

            for catalog_config in config.catalogs() {
                let name = catalog_config.name().map_or_else(
                    || {
                        let name = format!("catalog_{unnamed_index}");
                        unnamed_index += 1;
                        name
                    },
                    str::to_owned,
                );
                anyhow::ensure!(
                    catalog_names.insert(name.clone()),
                    "Duplicate data catalog name '{name}'",
                );

                let catalog = create_catalog(
                    catalog_config.catalog_backend(),
                    &catalog_config.connect_config(),
                    &catalog_factories,
                )
                .map_err(|e| {
                    anyhow::anyhow!(
                        "Failed to create data catalog from '{}': {e:#}",
                        catalog_config.path()
                    )
                })?;
                data_engine.register_catalog(catalog, Some(&name));
            }
        }
        let data_engine = Rc::new(RefCell::new(data_engine));

        DataEngine::register_msgbus_handlers(&data_engine);
        RiskEngine::register_msgbus_handlers(&risk_engine);
        ExecutionEngine::register_msgbus_handlers(&exec_engine);
        OrderEmulator::register_msgbus_handlers(&order_emulator.emulator());

        let shutdown_requested = Rc::new(Cell::new(false));
        let shutdown_reason = Rc::new(RefCell::new(None));
        Self::register_shutdown_handler(
            config.trader_id(),
            shutdown_requested.clone(),
            shutdown_reason.clone(),
        );

        let trader = Rc::new(RefCell::new(Trader::new(
            config.trader_id(),
            instance_id,
            config.environment(),
            clock_factory,
            cache.clone(),
            portfolio.clone(),
        )));

        let ts_created = clock.borrow().timestamp_ns();

        #[cfg(feature = "streaming")]
        let streaming_writer = config
            .streaming()
            .map(|streaming| {
                Self::setup_streaming_writer(config.environment(), instance_id, &streaming, &clock)
            })
            .transpose()?;

        Ok(Self {
            name,
            instance_id,
            machine_id,
            event_store,
            config: Box::new(config),
            cache,
            clock,
            portfolio,
            log_guard,
            data_engine,
            risk_engine,
            exec_engine,
            order_emulator,
            trader,
            ts_created,
            ts_started: None,
            ts_shutdown: None,
            shutdown_requested,
            shutdown_reason,
            event_store_replay: false,
            state_save_armed: false,
            #[cfg(feature = "streaming")]
            streaming_writer,
        })
    }

    fn register_shutdown_handler(
        trader_id: TraderId,
        shutdown_requested: Rc<Cell<bool>>,
        shutdown_reason: Rc<RefCell<Option<String>>>,
    ) {
        let handler = ShareableMessageHandler::from_typed(move |cmd: &ShutdownSystem| {
            if cmd.trader_id != trader_id {
                log::warn!("Received {cmd} not for this trader {trader_id}, ignoring");
                return;
            }

            if shutdown_requested.get() {
                log::debug!("Shutdown already requested, ignoring {cmd}");
                return;
            }

            log::info!("Received {cmd}, requesting shutdown");
            shutdown_reason.replace(cmd.reason.clone());
            shutdown_requested.set(true);
        });
        let topic = MessagingSwitchboard::shutdown_system_topic();
        msgbus::subscribe_any(topic.into(), handler, None);
    }

    fn determine_machine_id() -> anyhow::Result<String> {
        sysinfo::System::host_name()
            .map_err(|e| anyhow::anyhow!("Failed to determine hostname: {e}"))
    }

    fn initialize_logging(
        trader_id: TraderId,
        instance_id: UUID4,
        config: LoggerConfig,
    ) -> anyhow::Result<LogGuard> {
        #[cfg(feature = "tracing-bridge")]
        let use_tracing = config.use_tracing;

        let file_config = config.file_config.clone().unwrap_or_default();
        let log_guard = match init_logging(trader_id, instance_id, config, file_config) {
            Ok(guard) => guard,
            Err(e) => {
                // Only recover from SetLoggerError (logger already registered).
                // This is common in tests where multiple kernels are created and
                // the log crate's global logger persists after LogGuard teardown.
                // Any other error (e.g. thread spawn failure) is propagated.
                if e.downcast_ref::<log::SetLoggerError>().is_some() {
                    if let Some(guard) = LogGuard::new() {
                        guard
                    } else {
                        return Err(e.context(
                            "A non-Nautilus logger is already registered; \
                             cannot initialize Nautilus logging",
                        ));
                    }
                } else {
                    return Err(e);
                }
            }
        };

        // Initialize tracing subscriber if enabled (idempotent)
        #[cfg(feature = "tracing-bridge")]
        if use_tracing && !nautilus_common::logging::bridge::tracing_is_initialized() {
            nautilus_common::logging::bridge::init_tracing()?;
        }

        Ok(log_guard)
    }

    fn initialize_cache(
        cache_config: Option<CacheConfig>,
        cache_database: Option<Box<dyn CacheDatabaseAdapter>>,
    ) -> Rc<RefCell<Cache>> {
        let cache_config = cache_config.unwrap_or_default();
        let cache = Cache::new(Some(cache_config), cache_database);

        Rc::new(RefCell::new(cache))
    }

    fn cancel_timers(&self) {
        self.clock.borrow_mut().cancel_timers();
    }

    #[must_use]
    pub fn generate_timestamp_ns(&self) -> UnixNanos {
        self.clock.borrow().timestamp_ns()
    }

    /// Returns the kernel's environment context (Backtest, Sandbox, Live).
    #[must_use]
    pub fn environment(&self) -> Environment {
        self.config.environment()
    }

    /// Returns the kernel's name.
    #[must_use]
    pub const fn name(&self) -> &str {
        self.name.as_str()
    }

    /// Returns the kernel's trader ID.
    #[must_use]
    pub fn trader_id(&self) -> TraderId {
        self.config.trader_id()
    }

    /// Returns the kernel's machine ID.
    #[must_use]
    pub fn machine_id(&self) -> &str {
        &self.machine_id
    }

    /// Returns the kernel's instance ID.
    #[must_use]
    pub const fn instance_id(&self) -> UUID4 {
        self.instance_id
    }

    /// Returns the delay after stopping the node to await residual events before final shutdown.
    #[must_use]
    pub fn delay_post_stop(&self) -> Duration {
        self.config.delay_post_stop()
    }

    /// Returns the UNIX timestamp (ns) when the kernel was created.
    #[must_use]
    pub const fn ts_created(&self) -> UnixNanos {
        self.ts_created
    }

    /// Returns the UNIX timestamp (ns) when the kernel was last started.
    #[must_use]
    pub const fn ts_started(&self) -> Option<UnixNanos> {
        self.ts_started
    }

    /// Returns the UNIX timestamp (ns) when the kernel was last shutdown.
    #[must_use]
    pub const fn ts_shutdown(&self) -> Option<UnixNanos> {
        self.ts_shutdown
    }

    /// Returns `true` if shutdown has been requested.
    ///
    /// Drains pending shutdown-on-error logs before checking the kernel flag.
    #[must_use]
    pub fn is_shutdown_requested(&self) -> bool {
        self.drain_shutdown_on_error_trigger();
        self.shutdown_requested.get()
    }

    /// Returns the reason supplied by the first accepted shutdown command for this run.
    #[must_use]
    pub fn shutdown_reason(&self) -> Option<String> {
        self.shutdown_reason.borrow().clone()
    }

    /// Clears the shutdown flag and reason.
    ///
    /// Call this before starting a fresh run so a prior `ShutdownSystem`
    /// command does not abort it.
    pub fn reset_shutdown_flag(&self) {
        self.shutdown_requested.set(false);
        self.shutdown_reason.replace(None);
    }

    /// Returns a shared handle to the shutdown flag for async runtimes
    /// that need to poll it outside the kernel's direct borrow.
    #[must_use]
    pub fn shutdown_flag(&self) -> Rc<Cell<bool>> {
        self.shutdown_requested.clone()
    }

    fn drain_shutdown_on_error_trigger(&self) {
        try_drain_shutdown_on_error_trigger(|trigger| {
            let command = ShutdownSystem::new(
                self.config.trader_id(),
                trigger.component,
                Some(format!(
                    "Error log received from {}: {}",
                    trigger.component, trigger.message
                )),
                UUID4::new(),
                trigger.timestamp,
                None,
            );

            msgbus::try_publish_any(
                MessagingSwitchboard::shutdown_system_topic(),
                command.as_any(),
            )
        });
    }

    /// Returns whether the kernel has been configured to load state.
    #[must_use]
    pub fn load_state(&self) -> bool {
        self.config.load_state()
    }

    /// Returns whether the kernel has been configured to save state.
    #[must_use]
    pub fn save_state(&self) -> bool {
        self.config.save_state()
    }

    /// Returns the kernel's clock.
    #[must_use]
    pub fn clock(&self) -> Rc<RefCell<dyn Clock>> {
        self.clock.clone()
    }

    /// Returns the kernel's cache.
    #[must_use]
    pub fn cache(&self) -> Rc<RefCell<Cache>> {
        self.cache.clone()
    }

    /// Returns the kernel's portfolio.
    #[must_use]
    pub fn portfolio(&self) -> Ref<'_, Portfolio> {
        self.portfolio.borrow()
    }

    /// Returns the kernel's data engine.
    #[must_use]
    pub fn data_engine(&self) -> Ref<'_, DataEngine> {
        self.data_engine.borrow()
    }

    /// Returns the kernel's risk engine.
    #[must_use]
    pub const fn risk_engine(&self) -> &Rc<RefCell<RiskEngine>> {
        &self.risk_engine
    }

    /// Returns the kernel's execution engine.
    #[must_use]
    pub const fn exec_engine(&self) -> &Rc<RefCell<ExecutionEngine>> {
        &self.exec_engine
    }

    /// Returns the kernel's trader (shared reference).
    #[must_use]
    pub fn trader(&self) -> &Rc<RefCell<Trader>> {
        &self.trader
    }

    /// Starts the Nautilus system kernel synchronously (for backtest use).
    pub fn start(&mut self) {
        arm_shutdown_on_error(self.config.shutdown_on_error());
        log::info!("Starting");

        self.event_store_replay = false;

        if let Some(event_store) = self.event_store.as_deref_mut() {
            self.exec_engine.borrow_mut().set_snapshot_anchorer(None);

            let components = Self::collect_registered_components(&self.trader);
            let environment = self.config.environment();
            let event_store_replay_configured = event_store.is_event_store_replay_configured();

            if event_store_replay_configured && !self.config.load_state() {
                log::error!("Event-store replay requires load_state=true");
                return;
            }

            if self.config.load_state()
                && let Err(e) =
                    event_store.restore_parent_cache(self.instance_id, &mut self.cache.borrow_mut())
            {
                log::error!("Failed to restore cache from event-store replay source: {e}");
                return;
            }

            if let Err(e) = event_store.open(self.instance_id, &components, environment) {
                log::error!("Failed to open event-store run: {e}");
                return;
            }

            let anchorer = event_store.snapshot_anchorer();
            self.exec_engine
                .borrow_mut()
                .set_snapshot_anchorer(anchorer);
            self.event_store_replay = event_store_replay_configured;
        }

        if self.event_store_replay {
            log::info!(
                "Event-store replay loaded; skipping engines, clients, trader startup, and live reconciliation",
            );
            self.ts_started = Some(self.clock.borrow().timestamp_ns());
            log::info!("Started");
            return;
        }

        self.start_engines();

        // `Trader::reset` ends in `Ready`, where `initialize` is an invalid transition
        let trader_state = self.trader.borrow().state();
        if trader_state == ComponentState::PreInitialized {
            log::info!("Initializing trader");

            if let Err(e) = Trader::initialize_with_callbacks(&self.trader) {
                log::error!("Error initializing trader: {e:?}");
                return;
            }
        }

        // Execution and data clients are started by their engines via `start_engines` above

        self.ts_started = Some(self.clock.borrow().timestamp_ns());
        log::info!("Started");
    }

    fn collect_registered_components(trader: &Rc<RefCell<Trader>>) -> RegisteredComponents {
        let trader = trader.borrow();
        let mut components = RegisteredComponents::default();
        for actor_id in trader.actor_ids() {
            components
                .actors
                .insert(actor_id.to_string(), String::new());
        }

        for strategy_id in trader.strategy_ids() {
            components
                .strategies
                .insert(strategy_id.to_string(), String::new());
        }

        for algo_id in trader.exec_algorithm_ids() {
            components
                .algorithms
                .insert(algo_id.to_string(), String::new());
        }
        components
    }

    /// Starts the Nautilus system kernel asynchronously.
    #[expect(
        clippy::unused_async,
        reason = "keeps the public async kernel API shape stable"
    )]
    pub async fn start_async(&mut self) {
        self.start();
    }

    /// Starts the trader (strategies and actors).
    ///
    /// This should be called after clients are connected and instruments are cached.
    ///
    /// # Errors
    ///
    /// Returns an error if the trader or a registered component fails to start. A failed partial
    /// start is stopped immediately before the error is returned.
    pub fn start_trader(&mut self) -> anyhow::Result<()> {
        log::info!("Starting trader...");

        let load_state = self.config.load_state();
        let save_state = self.config.save_state();

        if (load_state || save_state) && !self.cache.borrow().has_backing() {
            log::warn!(
                "Cache has no database backing, load_state={load_state} and save_state={save_state} will have no effect"
            );
        }

        if load_state {
            Trader::load_state(&self.trader)
                .map_err(|e| anyhow::anyhow!("Failed to load actor and strategy state: {e:#}"))?;
        }

        self.state_save_armed = save_state;
        self.order_emulator.start();

        if let Err(start_err) = Trader::start_with_component_callbacks(&self.trader) {
            let stop_result = self.stop_trader_after_start_failure();
            self.order_emulator.stop();
            let save_result = self.save_trader_state();

            let mut errors = vec![format!("Failed to start trader: {start_err:#}")];
            if let Err(e) = stop_result {
                errors.push(format!("failed to stop partial trader start: {e}"));
            }

            if let Err(e) = save_result {
                errors.push(format!("failed to save partial trader state: {e}"));
            }
            anyhow::bail!("{}", errors.join("; "));
        }

        log::info!("Trader started");
        Ok(())
    }

    /// Stops the trader and its registered components, logging any failure.
    ///
    /// This method initiates a graceful shutdown of trading components (strategies, actors)
    /// which may trigger residual events such as order cancellations. The caller should
    /// continue processing events after calling this method to handle these residual events.
    pub fn stop_trader(&mut self) {
        let _ = self.try_stop_trader();
    }

    /// Starts graceful trader shutdown and returns the outcome of the initial stop.
    ///
    /// Process residual events before calling [`Self::finalize_stop`]. Failures during
    /// that interval are logged. To collect them, use [`Self::begin_trader_shutdown`]
    /// and [`Self::finish_trader_shutdown`] instead.
    ///
    /// # Errors
    ///
    /// Returns an error if the trader or a registered component fails to stop during this call.
    pub fn try_stop_trader(&mut self) -> anyhow::Result<()> {
        disarm_shutdown_on_error();

        let state = self.trader.borrow().state();
        match state {
            ComponentState::Running | ComponentState::Degraded => {
                log::info!("Stopping trader...");
                Trader::stop_with_callbacks(&self.trader)
                    .inspect_err(|e| log::error!("Error stopping trader: {e}"))
            }
            ComponentState::Faulted => {
                log::info!("Stopping faulted trader components...");
                Trader::stop_components_with_callbacks(&self.trader)
                    .inspect_err(|e| log::error!("Error stopping trader components: {e}"))
            }
            _ => Ok(()),
        }
    }

    /// Starts strategy shutdown. Pass the returned scope to [`Self::finish_trader_shutdown`]
    /// after processing pending market exits on this thread.
    pub fn begin_trader_shutdown(&mut self) -> TraderShutdown {
        disarm_shutdown_on_error();
        let exits = MarketExitStopErrors::enter();

        let state = self.trader.borrow().state();
        let initial = match state {
            ComponentState::Running | ComponentState::Degraded => {
                Trader::begin_shutdown(&self.trader)
            }
            ComponentState::Faulted => Trader::stop_components_with_callbacks(&self.trader),
            _ => Ok(()),
        };

        TraderShutdown { initial, exits }
    }

    /// Ends pending exits and stops remaining execution algorithms and actors.
    ///
    /// Set `deadline_elapsed` when the grace period expired. An earlier abort still stops
    /// pending strategies without reporting a timeout.
    ///
    /// # Errors
    ///
    /// Returns an error if an immediate or deferred stop fails, a market exit misses the
    /// deadline, or an execution algorithm reports unfinished work.
    pub fn finish_trader_shutdown(
        &mut self,
        shutdown: TraderShutdown,
        deadline_elapsed: bool,
    ) -> anyhow::Result<()> {
        let finish = if matches!(
            self.trader.borrow().state(),
            ComponentState::Stopping
                | ComponentState::Stopped
                | ComponentState::Faulted
                | ComponentState::Degraded
        ) {
            Trader::finish_shutdown(&self.trader, deadline_elapsed)
        } else {
            Ok(())
        };

        shutdown.exits.finish(match (shutdown.initial, finish) {
            (Err(start), Err(finish)) => Err(anyhow::anyhow!("{start:#}; {finish:#}")),
            (start, finish) => start.and(finish),
        })
    }

    /// Stops a partially started trader without deferring managed strategy shutdown.
    ///
    /// # Errors
    ///
    /// Returns an error if any active trader component cannot be stopped.
    pub fn stop_trader_after_start_failure(&mut self) -> anyhow::Result<()> {
        disarm_shutdown_on_error();

        let state = self.trader.borrow().state();
        match state {
            ComponentState::Starting | ComponentState::Running => {
                log::info!("Stopping trader immediately...");
                Trader::stop_after_start_failure_with_callbacks(&self.trader)
            }
            ComponentState::Stopping | ComponentState::Faulted | ComponentState::Degraded => {
                log::info!(
                    "Trader is {state} during startup failure cleanup; stopping active components..."
                );
                Trader::stop_components_after_start_failure_for_callbacks(&self.trader)
            }
            _ => Ok(()),
        }
    }

    /// Finalizes the kernel shutdown after the grace period.
    ///
    /// This method should be called after the residual events grace period has elapsed
    /// and all remaining events have been processed. It disconnects clients and stops engines.
    ///
    /// Component-state persistence is best effort. State collection and DeFi integrity errors are
    /// returned after cleanup, while persistence write failures are logged.
    ///
    /// # Errors
    ///
    /// Returns an error if a managed stop misses the deadline, a component fails to stop,
    /// state collection fails, the backing reports a DeFi currency integrity error, or the
    /// streaming writer fails to flush.
    #[allow(clippy::unused_async_trait_impl, reason = "inherent method")]
    #[expect(
        clippy::unused_async,
        reason = "keeps the public async kernel API shape stable"
    )]
    pub async fn finalize_stop(&mut self) -> anyhow::Result<()> {
        disarm_shutdown_on_error();

        let stop_result = if matches!(
            self.trader.borrow().state(),
            ComponentState::Stopping
                | ComponentState::Stopped
                | ComponentState::Faulted
                | ComponentState::Degraded
        ) {
            Trader::finish_shutdown(&self.trader, true)
        } else {
            Ok(())
        };

        // Execution and data clients are stopped by their engines via `stop_engines` below

        let save_result = self.save_trader_state();
        self.portfolio.borrow_mut().finalize_equity_curve();
        self.stop_engines();
        self.cancel_timers();

        let ts_shutdown = self.clock.borrow().timestamp_ns();

        if let Some(event_store) = self.event_store.as_deref_mut() {
            self.exec_engine.borrow_mut().set_snapshot_anchorer(None);
            event_store.seal(ts_shutdown);
        }
        self.ts_shutdown = Some(ts_shutdown);
        log::info!("Stopped");
        let result = save_result.and_then(|()| self.flush_streaming_writer());
        match (result, stop_result) {
            (Err(e), Err(stop)) => {
                let message = format!("{e:#}; {stop:#}");
                Err(e.context(message))
            }
            (result, stop) => result.and(stop),
        }
    }

    /// Collects actor and strategy state at most once for the current trader run and attempts
    /// persistence. Persistence failures are logged without failing the save.
    ///
    /// # Errors
    ///
    /// Returns an error if collecting component state fails or the backing reports a DeFi
    /// currency integrity error.
    pub fn save_trader_state(&mut self) -> anyhow::Result<()> {
        if !std::mem::take(&mut self.state_save_armed) {
            return Ok(());
        }

        Trader::save_state(&self.trader)
    }

    /// Returns the kernel-managed event-store integration, when one was injected.
    ///
    /// Callers wire an implementation through
    /// [`NautilusKernelBuilder::with_event_store`](crate::builder::NautilusKernelBuilder::with_event_store);
    /// without an injected adapter this returns `None`.
    #[must_use]
    pub fn event_store(&self) -> Option<&dyn KernelEventStore> {
        self.event_store.as_deref()
    }

    /// Returns whether the event-store integration is running an event-store replay start.
    #[must_use]
    pub fn is_event_store_replay(&self) -> bool {
        self.event_store_replay
    }

    /// Returns whether the event-store integration is configured for an event-store replay start.
    #[must_use]
    pub fn is_event_store_replay_configured(&self) -> bool {
        self.event_store
            .as_deref()
            .is_some_and(KernelEventStore::is_event_store_replay_configured)
    }

    /// Resets the Nautilus system kernel to its initial state.
    pub fn reset(&mut self) {
        disarm_shutdown_on_error();
        log::info!("Resetting");

        if let Err(e) = Trader::reset_with_callbacks(&self.trader) {
            log::error!("Error resetting trader: {e:?}");
        }

        self.data_engine.borrow_mut().reset();
        self.exec_engine.borrow_mut().reset();
        self.risk_engine.borrow_mut().reset();
        self.order_emulator.reset();
        self.portfolio.borrow_mut().reset();

        self.reset_run_state();

        log::info!("Reset");
    }

    /// Clears kernel metadata and shutdown state from the previous run.
    pub fn reset_run_state(&mut self) {
        self.ts_started = None;
        self.ts_shutdown = None;
        self.state_save_armed = false;
        self.event_store_replay = false;
        self.reset_shutdown_flag();
    }

    /// Disposes of the Nautilus system kernel, releasing resources.
    pub fn dispose(&mut self) {
        let _ = self.try_dispose();
    }

    /// Disposes of the Nautilus system kernel and releases its resources.
    ///
    /// # Errors
    ///
    /// Returns an error if trader shutdown, state collection, component disposal, or closing the
    /// streaming writer fails. The kernel attempts the remaining cleanup before returning.
    pub fn try_dispose(&mut self) -> anyhow::Result<()> {
        disarm_shutdown_on_error();
        log::info!("Disposing");

        let mut errors = Vec::new();
        let trader_state = self.trader.borrow().state();
        match trader_state {
            ComponentState::Running | ComponentState::Stopping | ComponentState::Stopped => {
                let shutdown = self.begin_trader_shutdown();
                if let Err(e) = self.finish_trader_shutdown(shutdown, false) {
                    errors.push(format!("Failed to complete trader shutdown: {e:#}"));
                }
            }
            ComponentState::Starting | ComponentState::Faulted | ComponentState::Degraded => {
                if let Err(e) = self.stop_trader_after_start_failure() {
                    errors.push(format!(
                        "Error stopping partial trader start during disposal: {e:#}"
                    ));
                }
            }
            _ => {}
        }

        if let Err(e) = self.save_trader_state() {
            errors.push(format!("Error saving trader state during disposal: {e:#}"));
        }

        if self.trader.borrow().state() == ComponentState::PreInitialized
            && let Err(e) = Trader::initialize_with_callbacks(&self.trader)
        {
            errors.push(format!("Error initializing trader for disposal: {e:#}"));
        }

        if let Err(e) = Trader::dispose_with_callbacks(&self.trader) {
            errors.push(format!("Error disposing trader: {e:#}"));
        }

        self.stop_engines();
        self.portfolio.borrow_mut().reset();
        self.cancel_timers();

        // BacktestEngine::end() does not call finalize_stop, so dispose() seals the
        // run for non-streaming backtests. finalize_stop (live) consumes the session
        // first; this call is then a no-op. Callers that skip dispose entirely fall
        // back to the event-store implementation's Drop.
        if let Some(event_store) = self.event_store.as_deref_mut() {
            self.exec_engine.borrow_mut().set_snapshot_anchorer(None);
            let ts_dispose = self.clock.borrow().timestamp_ns();
            event_store.seal(ts_dispose);
        }

        let close_result = self.close_streaming_writer();
        if let Err(e) = &close_result {
            log::warn!("{e}");
        }

        self.data_engine.borrow_mut().dispose();
        self.exec_engine.borrow_mut().dispose();
        self.risk_engine.borrow_mut().dispose();
        self.order_emulator.dispose();
        self.cache.borrow_mut().dispose();
        get_message_bus().borrow_mut().dispose();

        log::info!("Disposed");

        for error in &errors {
            log::error!("{error}");
        }

        if errors.is_empty() {
            return close_result;
        }

        if let Err(e) = close_result {
            errors.push(format!("{e:#}"));
        }

        anyhow::bail!("{}", errors.join("; "))
    }

    /// Reopens the configured streaming writer after [`Self::close_streaming_writer`].
    ///
    /// A reset engine runs again under the same instance ID, so the writer reopens in the same
    /// run folder and keeps the files the previous run wrote there.
    ///
    /// # Errors
    ///
    /// Returns an error if the writer cannot be created.
    pub fn reopen_streaming_writer(&mut self) -> anyhow::Result<()> {
        #[cfg(feature = "streaming")]
        if self.streaming_writer.is_none()
            && let Some(mut config) = self.config.streaming()
        {
            config.replace_existing = false;
            self.streaming_writer = Some(Self::setup_streaming_writer(
                self.config.environment(),
                self.instance_id,
                &config,
                &self.clock,
            )?);
        }

        Ok(())
    }

    // Live shutdown still processes drained events after this, so the writer stays subscribed
    // until dispose closes it.
    #[cfg(feature = "streaming")]
    fn flush_streaming_writer(&self) -> anyhow::Result<()> {
        match &self.streaming_writer {
            Some((destination, writer)) => writer.flush().map_err(|e| {
                anyhow::anyhow!("Failed to flush streaming writer at {destination}: {e}")
            }),
            None => Ok(()),
        }
    }

    #[cfg(not(feature = "streaming"))]
    #[expect(
        clippy::unnecessary_wraps,
        clippy::unused_self,
        reason = "matches the streaming variant's signature"
    )]
    fn flush_streaming_writer(&self) -> anyhow::Result<()> {
        Ok(())
    }

    /// Closes the configured streaming writer, sealing its open files.
    ///
    /// # Errors
    ///
    /// Returns an error if a write recorded since the last flush failed, or if sealing or
    /// promoting the writer's files fails.
    #[cfg(feature = "streaming")]
    pub fn close_streaming_writer(&mut self) -> anyhow::Result<()> {
        match self.streaming_writer.take() {
            Some((destination, writer)) => writer.close().map_err(|e| {
                anyhow::anyhow!("Failed to close streaming writer at {destination}: {e}")
            }),
            None => Ok(()),
        }
    }

    /// Closes the configured streaming writer, sealing its open files.
    ///
    /// # Errors
    ///
    /// Returns an error if a write recorded since the last flush failed, or if sealing or
    /// promoting the writer's files fails.
    #[cfg(not(feature = "streaming"))]
    pub fn close_streaming_writer(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    /// Starts all engine components.
    fn start_engines(&self) {
        self.data_engine.borrow_mut().start();
        self.exec_engine.borrow_mut().start();
        self.risk_engine.borrow_mut().start();
    }

    /// Stops all engine components.
    fn stop_engines(&self) {
        self.data_engine.borrow_mut().stop();
        self.exec_engine.borrow_mut().stop();
        self.risk_engine.borrow_mut().stop();
        self.order_emulator.stop();
    }

    /// Connects data engine clients.
    ///
    /// Data clients are connected first so that instruments are published
    /// and can be drained into the cache before execution clients connect.
    ///
    /// # Errors
    ///
    /// Returns an error if any data client fails to connect.
    #[expect(clippy::await_holding_refcell_ref)] // Single-threaded runtime, intentional design
    pub async fn connect_data_clients(&mut self) -> anyhow::Result<()> {
        log::info!("Connecting data clients...");
        self.data_engine.borrow_mut().connect().await
    }

    /// Connects execution engine clients.
    ///
    /// Must be called after data clients are connected and instrument events
    /// have been drained into the cache, so execution clients can load instruments.
    ///
    /// # Errors
    ///
    /// Returns an error if any execution client fails to connect.
    #[expect(clippy::await_holding_refcell_ref)] // Single-threaded runtime, intentional design
    pub async fn connect_exec_clients(&mut self) -> anyhow::Result<()> {
        log::info!("Connecting execution clients...");
        self.exec_engine.borrow_mut().connect().await
    }

    /// Disconnects all engine clients.
    ///
    /// # Errors
    ///
    /// Returns an error if any client fails to disconnect.
    #[expect(clippy::await_holding_refcell_ref)] // Single-threaded runtime, intentional design
    pub async fn disconnect_clients(&mut self) -> anyhow::Result<()> {
        log::info!("Disconnecting clients...");
        let mut data_engine = self.data_engine.borrow_mut();
        let mut exec_engine = self.exec_engine.borrow_mut();
        let (data_result, exec_result) =
            futures::join!(data_engine.disconnect(), exec_engine.disconnect());

        match (data_result, exec_result) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(data_err), Ok(())) => Err(data_err),
            (Ok(()), Err(exec_err)) => Err(exec_err),
            (Err(data_err), Err(exec_err)) => anyhow::bail!(
                "Failed to disconnect data clients: {data_err}; failed to disconnect execution \
                 clients: {exec_err}"
            ),
        }
    }

    /// Returns `true` if all engine clients are connected.
    #[must_use]
    pub fn check_engines_connected(&self) -> bool {
        self.data_engine.borrow().check_connected() && self.exec_engine.borrow().check_connected()
    }

    /// Returns `true` if all engine clients are disconnected.
    #[must_use]
    pub fn check_engines_disconnected(&self) -> bool {
        self.data_engine.borrow().check_disconnected()
            && self.exec_engine.borrow().check_disconnected()
    }

    /// Returns connection status for all data clients.
    #[must_use]
    pub fn data_client_connection_status(&self) -> Vec<(ClientId, bool)> {
        self.data_engine.borrow().client_connection_status()
    }

    /// Returns connection status for all execution clients.
    #[must_use]
    pub fn exec_client_connection_status(&self) -> Vec<(ClientId, bool)> {
        self.exec_engine.borrow().client_connection_status()
    }
}

#[cfg(all(test, feature = "python"))]
mod tests {
    use nautilus_common::messages::system::ShutdownSystem;
    use nautilus_core::UUID4;
    use rstest::*;
    use ustr::Ustr;

    use super::*;
    use crate::builder::NautilusKernelBuilder;

    #[rstest]
    fn test_shutdown_system_sets_kernel_flag() {
        let kernel = NautilusKernelBuilder::default().build().unwrap();
        assert!(!kernel.is_shutdown_requested());

        let command = ShutdownSystem::new(
            kernel.trader_id(),
            Ustr::from("TestComponent"),
            Some("unit test".to_string()),
            UUID4::new(),
            kernel.generate_timestamp_ns(),
            None, // correlation_id
        );

        msgbus::publish_any(
            MessagingSwitchboard::shutdown_system_topic(),
            command.as_any(),
        );
        assert!(kernel.is_shutdown_requested());

        kernel.reset_shutdown_flag();
        assert!(!kernel.is_shutdown_requested());
    }

    #[rstest]
    fn test_shutdown_system_idempotent() {
        let kernel = NautilusKernelBuilder::default().build().unwrap();

        let make_cmd = |reason: Option<&str>| {
            ShutdownSystem::new(
                kernel.trader_id(),
                Ustr::from("TestComponent"),
                reason.map(str::to_owned),
                UUID4::new(),
                kernel.generate_timestamp_ns(),
                None, // correlation_id
            )
        };

        let topic = MessagingSwitchboard::shutdown_system_topic();
        msgbus::publish_any(topic, make_cmd(Some("first request")).as_any());
        assert!(kernel.is_shutdown_requested());
        assert_eq!(kernel.shutdown_reason().as_deref(), Some("first request"));

        msgbus::publish_any(topic, make_cmd(Some("second request")).as_any());
        assert!(kernel.is_shutdown_requested());
        assert_eq!(kernel.shutdown_reason().as_deref(), Some("first request"));

        kernel.reset_shutdown_flag();
        assert!(!kernel.is_shutdown_requested());
        assert_eq!(kernel.shutdown_reason(), None);

        msgbus::publish_any(topic, make_cmd(None).as_any());
        assert!(kernel.is_shutdown_requested());
        assert_eq!(kernel.shutdown_reason(), None);
    }

    #[rstest]
    fn test_shutdown_system_ignores_other_trader() {
        let kernel = NautilusKernelBuilder::default().build().unwrap();

        let command = ShutdownSystem::new(
            TraderId::from("OTHER-TRADER"),
            Ustr::from("TestComponent"),
            Some("other trader's reason".to_string()),
            UUID4::new(),
            kernel.generate_timestamp_ns(),
            None, // correlation_id
        );

        msgbus::publish_any(
            MessagingSwitchboard::shutdown_system_topic(),
            command.as_any(),
        );
        assert!(!kernel.is_shutdown_requested());
        assert_eq!(kernel.shutdown_reason(), None);
    }
}

#[cfg(all(test, feature = "streaming"))]
mod streaming_tests {
    use std::{cell::RefCell, path::MAIN_SEPARATOR, rc::Rc, sync::Arc};

    use nautilus_common::{
        clock::VirtualClock,
        messages::data::{
            DataCommand, DataResponse, DataResponseEnvelope, RequestCommand, RequestQuotes,
        },
        msgbus::{self, MStr, TypedHandler},
    };
    use nautilus_core::Params;
    use nautilus_model::{
        data::{CustomData, DataType, NautilusDataType, QuoteTick},
        identifiers::InstrumentId,
        types::{Price, Quantity},
    };
    use nautilus_persistence::{
        backend::parquet::catalog::ParquetDataCatalog,
        common::{paths::normalize_path_to_uri, storage::RUN_MANIFEST_FILENAME},
        config::DataCatalogConfig,
        test_data::RustTestCustomData,
    };
    use nautilus_serialization::ensure_custom_data_registered;
    use rstest::rstest;
    use tempfile::tempdir;

    use super::*;
    use crate::config::{KernelConfig, RotationConfig, StreamingConfig};

    #[rstest]
    fn test_configured_catalog_serves_builtin_quotes() {
        let directory = tempdir().unwrap();
        let instrument_id = InstrumentId::from("AUD/USD.SIM");
        let quotes = vec![
            QuoteTick::new(
                instrument_id,
                Price::from("1.00001"),
                Price::from("1.00003"),
                Quantity::from("100_000"),
                Quantity::from("200_000"),
                UnixNanos::from(1),
                UnixNanos::from(1),
            ),
            QuoteTick::new(
                instrument_id,
                Price::from("1.00002"),
                Price::from("1.00004"),
                Quantity::from("300_000"),
                Quantity::from("400_000"),
                UnixNanos::from(2),
                UnixNanos::from(2),
            ),
        ];
        let catalog = ParquetDataCatalog::builder()
            .uri(directory.path())
            .build()
            .unwrap();
        catalog.write_to_parquet(&quotes, None, None, None).unwrap();
        let config = KernelConfig {
            catalogs: vec![
                DataCatalogConfig::new(
                    directory.path().to_string_lossy().into_owned(),
                    Some("file".to_string()),
                    None,
                )
                .with_name(Some("history".to_string())),
            ],
            ..KernelConfig::default()
        };
        let mut kernel = NautilusKernel::new("CatalogQueryTest".to_string(), config).unwrap();
        kernel
            .clock
            .borrow_mut()
            .as_any_mut()
            .downcast_mut::<VirtualClock>()
            .unwrap()
            .set_time(UnixNanos::from(3));
        let request_id = UUID4::new();
        let received = Rc::new(RefCell::new(Vec::new()));
        let received_quotes = received.clone();
        msgbus::register_response_handler(
            &request_id,
            TypedHandler::from(move |envelope: &DataResponseEnvelope| {
                let Some(DataResponse::Quotes(response)) = envelope.response() else {
                    panic!("expected quotes");
                };

                *received_quotes.borrow_mut() = response.data.to_vec();
            }),
        );
        let request = RequestQuotes::new(
            instrument_id,
            Some(UnixNanos::from(1).to_datetime_utc()),
            Some(UnixNanos::from(2).to_datetime_utc()),
            None,
            None,
            request_id,
            UnixNanos::from(3),
            None,
        );

        kernel
            .data_engine
            .borrow_mut()
            .execute(DataCommand::Request(RequestCommand::Quotes(request)));

        assert_eq!(*received.borrow(), quotes);
        assert_eq!(kernel.data_engine.borrow().request_count(), 1);
        assert_eq!(kernel.data_engine.borrow().response_count(), 1);
        kernel.dispose();
    }

    #[rstest]
    fn test_configured_catalog_error_names_rejected_param() {
        let directory = tempdir().unwrap();
        let path = directory.path().to_string_lossy().into_owned();
        let params = Params::new([("batch_size".to_string(), serde_json::json!(1024))].into());

        let config = KernelConfig {
            catalogs: vec![
                DataCatalogConfig::new(path.clone(), Some("file".to_string()), None)
                    .with_params(Some(params)),
            ],
            ..KernelConfig::default()
        };

        let error = NautilusKernel::new("CatalogParamTest".to_string(), config)
            .err()
            .unwrap();

        assert_eq!(
            error.to_string(),
            format!(
                "Failed to create data catalog from '{path}': Unknown Parquet catalog param \
                 'batch_size': this catalog takes no params"
            )
        );
    }

    #[rstest]
    fn test_configured_streaming_excludes_custom_data() {
        ensure_custom_data_registered::<RustTestCustomData>();

        let directory = tempdir().unwrap();
        let instance_id = UUID4::new();
        let mut streaming = StreamingConfig::new(
            directory.path().to_string_lossy().into_owned(),
            None,
            1_000,
            false,
            RotationConfig::NoRotation,
        );
        streaming.data_types = Some(vec![NautilusDataType::QuoteTick]);
        let config = KernelConfig {
            instance_id: Some(instance_id),
            streaming: Some(streaming),
            ..KernelConfig::default()
        };
        let mut kernel = NautilusKernel::new("BuiltInStreamingTest".to_string(), config).unwrap();
        let instrument_id = InstrumentId::from("RUST.TEST");
        let custom = CustomData::new(
            Arc::new(RustTestCustomData {
                instrument_id,
                value: 1.23,
                flag: true,
                ts_event: UnixNanos::from(1_000),
                ts_init: UnixNanos::from(1_000),
            }),
            DataType::new("RustTestCustomData", None, Some(instrument_id.to_string())),
        );

        msgbus::publish_any(MStr::from("data.custom"), &custom);
        kernel.close_streaming_writer().unwrap();

        let custom_path = directory
            .path()
            .join("backtest")
            .join(instance_id.to_string())
            .join("data/custom");
        assert!(!custom_path.exists());
        kernel.dispose();
    }

    #[rstest]
    #[case::promotion_without_catalog(
        None,
        "promotion_interval_ms requires catalog: promotion needs a catalog"
    )]
    #[case::catalog_param(
        Some(serde_json::json!({"params": {"batch_size": 1024}})),
        "Unknown Parquet catalog param 'batch_size': this catalog takes no params"
    )]
    #[case::zero_batch_size(
        Some(serde_json::json!({"batch_size": 0})),
        "invalid batch_size: must be a positive number of rows; omit the field for the \
         backend default"
    )]
    fn test_invalid_streaming_config_fails_before_replacing_files(
        #[case] catalog_fields: Option<serde_json::Value>,
        #[case] expected: &str,
    ) {
        let directory = tempdir().unwrap();
        let instance_id = UUID4::new();
        let run_directory = directory
            .path()
            .join("backtest")
            .join(instance_id.to_string());
        std::fs::create_dir_all(&run_directory).unwrap();
        let existing = run_directory.join("existing.feather");
        std::fs::write(&existing, b"preserve").unwrap();

        let catalog_path = directory.path().join("catalog");

        // Deserialized like a config file, which skips `DataCatalogConfig::validate`
        let catalog = catalog_fields.map(|mut fields| {
            fields["path"] = serde_json::json!(catalog_path.to_string_lossy());
            serde_json::from_value::<DataCatalogConfig>(fields).unwrap()
        });

        let mut streaming = StreamingConfig::new(
            directory.path().to_string_lossy().into_owned(),
            catalog,
            1_000,
            true,
            RotationConfig::NoRotation,
        );
        streaming.promotion_interval_ms = Some(1_000);
        let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));

        let error = NautilusKernel::setup_streaming_writer(
            Environment::Backtest,
            instance_id,
            &streaming,
            &clock,
        )
        .err()
        .unwrap();

        assert_eq!(error.to_string(), expected);
        assert_eq!(std::fs::read(&existing).unwrap(), b"preserve");
    }

    #[rstest]
    #[case::native(false)]
    #[case::file_uri(true)]
    fn test_streaming_replace_existing_creates_missing_catalog_directory(#[case] file_uri: bool) {
        let directory = tempdir().unwrap();
        let instance_id = UUID4::new();
        let run_directory = directory
            .path()
            .join("backtest")
            .join(instance_id.to_string());
        std::fs::create_dir_all(&run_directory).unwrap();
        let existing = run_directory.join("existing.feather");
        std::fs::write(&existing, b"replace").unwrap();
        let catalog_path = directory.path().join("catalog");
        let writer_path = directory.path().to_str().unwrap();
        let (writer_root, separator) = if file_uri {
            (normalize_path_to_uri(writer_path).unwrap(), '/')
        } else {
            (writer_path.to_string(), MAIN_SEPARATOR)
        };

        let streaming = StreamingConfig::new(
            format!("{writer_root}{separator}"),
            Some(DataCatalogConfig::new(
                catalog_path.to_string_lossy().into_owned(),
                None,
                None,
            )),
            1_000,
            true,
            RotationConfig::NoRotation,
        );
        let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));

        let (uri, subscription) = NautilusKernel::setup_streaming_writer(
            Environment::Backtest,
            instance_id,
            &streaming,
            &clock,
        )
        .unwrap();
        subscription.close().unwrap();

        let run_files = std::fs::read_dir(run_directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        assert_eq!(
            uri,
            format!("{writer_root}{separator}backtest/{instance_id}")
        );
        assert_eq!(run_files, [RUN_MANIFEST_FILENAME]);
        assert!(catalog_path.is_dir());
    }

    #[rstest]
    fn test_configured_streaming_promotes_into_separate_catalog() {
        let writer_directory = tempdir().unwrap();
        let catalog_directory = tempdir().unwrap();
        let catalog_path = catalog_directory.path().join("catalog");
        let instance_id = UUID4::new();

        let mut streaming = StreamingConfig::new(
            writer_directory.path().to_string_lossy().into_owned(),
            Some(DataCatalogConfig::new(
                catalog_path.to_string_lossy().into_owned(),
                None,
                None,
            )),
            1_000,
            false,
            RotationConfig::NoRotation,
        );
        streaming.data_types = Some(vec![NautilusDataType::QuoteTick]);

        let config = KernelConfig {
            instance_id: Some(instance_id),
            streaming: Some(streaming),
            ..KernelConfig::default()
        };

        let mut kernel =
            NautilusKernel::new("SeparateCatalogStreamingTest".to_string(), config).unwrap();

        let quote = QuoteTick::new(
            InstrumentId::from("AUD/USD.SIM"),
            Price::from("1.00001"),
            Price::from("1.00003"),
            Quantity::from("100_000"),
            Quantity::from("200_000"),
            UnixNanos::from(1),
            UnixNanos::from(1),
        );

        msgbus::publish_quote(MStr::from("data.quotes.SIM.AUD/USD"), &quote);
        kernel.close_streaming_writer().unwrap();

        let mut catalog = ParquetDataCatalog::builder()
            .uri(&catalog_path)
            .build()
            .unwrap();
        let promoted = catalog.query::<QuoteTick>().execute().unwrap();
        let run_directory = writer_directory
            .path()
            .join("backtest")
            .join(instance_id.to_string());
        assert_eq!(promoted, vec![quote]);
        assert!(run_directory.join("quotes").is_dir());
        assert!(!catalog_path.join("backtest").exists());
        kernel.dispose();
    }
}

#[cfg(test)]
mod lifecycle_tests {
    use futures::FutureExt;
    use indexmap::IndexMap;
    use nautilus_common::{
        actor::registry::get_actor_unchecked,
        cache::Cache,
        clock::VirtualClock,
        component::Component,
        messages::data::{DataCommand, SubscribeCommand, UnsubscribeCommand},
        msgbus::stubs::{TypedIntoMessageSavingHandler, get_typed_into_message_saving_handler},
    };
    use nautilus_execution::engine::SnapshotAnchorer;
    use nautilus_model::{
        enums::{OrderSide, OrderStatus, OrderType, TriggerType},
        identifiers::{ActorId, ClientOrderId, StrategyId},
        instruments::{
            CryptoPerpetual, Instrument, InstrumentAny, stubs::crypto_perpetual_ethusdt,
        },
        orders::{Order, OrderAny, OrderTestBuilder},
        types::{Price, Quantity},
    };
    use nautilus_testkit::{
        cache::TestCacheDatabaseControl,
        components::{StateActor, StateStrategy},
    };
    use rstest::rstest;
    use ustr::Ustr;

    use super::*;
    use crate::{
        builder::NautilusKernelBuilder,
        event_store::{KernelEventStore, RegisteredComponents},
    };

    #[derive(Debug)]
    struct RecordingEventStore {
        control: TestCacheDatabaseControl,
        opened: bool,
    }

    impl KernelEventStore for RecordingEventStore {
        fn restore_parent_cache(
            &mut self,
            _instance_id: UUID4,
            _cache: &mut Cache,
        ) -> anyhow::Result<()> {
            self.control.record("event_store.restore");
            Ok(())
        }

        fn open(
            &mut self,
            _instance_id: UUID4,
            _components: &RegisteredComponents,
            _environment: Environment,
        ) -> anyhow::Result<()> {
            self.control.record("event_store.open");
            self.opened = true;
            Ok(())
        }

        fn snapshot_anchorer(&self) -> Option<SnapshotAnchorer> {
            None
        }

        fn seal(&mut self, _ts_init: UnixNanos) {
            if self.opened {
                self.control.record("event_store.seal");
                self.opened = false;
            }
        }

        fn run_id(&self) -> Option<&str> {
            None
        }

        fn parent_run_id(&self) -> Option<&str> {
            None
        }

        fn is_halted(&self) -> bool {
            false
        }
    }

    fn state(key: &str, value: &[u8]) -> IndexMap<String, Vec<u8>> {
        IndexMap::from([(key.to_string(), value.to_vec())])
    }

    fn finalize(kernel: &mut NautilusKernel) -> anyhow::Result<()> {
        kernel
            .finalize_stop()
            .now_or_never()
            .expect("kernel finalization must not yield")
    }

    fn add_state_components(
        kernel: &NautilusKernel,
        control: &TestCacheDatabaseControl,
        actor: StateActor,
        strategy: StateStrategy,
    ) {
        kernel.trader.borrow_mut().add_actor(actor).unwrap();
        kernel.trader.borrow_mut().add_strategy(strategy).unwrap();
        control.record("components.registered");
    }

    fn create_stop_market_order(instrument: &CryptoPerpetual, client_order_id: &str) -> OrderAny {
        OrderTestBuilder::new(OrderType::StopMarket)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from(client_order_id))
            .side(OrderSide::Buy)
            .trigger_price(Price::from("5100.00"))
            .quantity(Quantity::from(1))
            .emulation_trigger(TriggerType::BidAsk)
            .build()
    }

    fn register_data_command_handler(id: &str) -> TypedIntoMessageSavingHandler<DataCommand> {
        let (handler, saving_handler) =
            get_typed_into_message_saving_handler::<DataCommand>(Some(Ustr::from(id)));
        msgbus::register_data_command_endpoint(
            MessagingSwitchboard::data_engine_queue_execute(),
            handler,
        );
        saving_handler
    }

    #[rstest]
    fn test_state_persistence_orders_restore_load_start_stop_save_seal_and_dispose() {
        let actor_id = ActorId::from("STATE-ACTOR");
        let strategy_id = StrategyId::from("STATE-STRATEGY-001");
        let actor_load = state("actor-loaded", b"actor-load-value");
        let strategy_load = state("strategy-loaded", b"strategy-load-value");
        let actor_save = state("actor-saved", b"actor-save-value");
        let strategy_save = state("strategy-saved", b"strategy-save-value");
        let (database, control) = TestCacheDatabaseControl::create();
        control.set_actor_state(actor_id, &actor_load);
        control.set_strategy_state(strategy_id, &strategy_load);

        let event_store_control = control.clone();
        let mut kernel = NautilusKernelBuilder::default()
            .with_cache_database(Box::new(database))
            .with_event_store(move |_instance_id, _clock| {
                Ok(Box::new(RecordingEventStore {
                    control: event_store_control,
                    opened: false,
                }))
            })
            .build()
            .unwrap();

        let actor = StateActor::new(actor_id, control.clone(), actor_save.clone());
        let strategy = StateStrategy::new(strategy_id, control.clone(), strategy_save.clone());
        add_state_components(&kernel, &control, actor, strategy);

        kernel.start();
        kernel.start_trader().unwrap();

        let actor_state = get_actor_unchecked::<StateActor>(&actor_id.inner())
            .state_load()
            .cloned();
        let strategy_state = get_actor_unchecked::<StateStrategy>(&strategy_id.inner())
            .state_load()
            .cloned();
        assert_eq!(actor_state, Some(actor_load));
        assert_eq!(strategy_state, Some(strategy_load));

        kernel.stop_trader();
        kernel.stop_trader();
        finalize(&mut kernel).unwrap();
        finalize(&mut kernel).unwrap();
        kernel.dispose();

        assert_eq!(
            control.events(),
            vec![
                "components.registered",
                "event_store.restore",
                "event_store.open",
                "actor.load:STATE-ACTOR",
                "actor.on_load",
                "strategy.load:STATE-STRATEGY-001",
                "strategy.on_load",
                "actor.on_start",
                "strategy.on_start",
                "strategy.on_stop",
                "actor.on_stop",
                "actor.on_save",
                "actor.update:STATE-ACTOR",
                "strategy.on_save",
                "strategy.update:STATE-STRATEGY-001",
                "event_store.seal",
                "database.close",
            ]
        );
        assert_eq!(control.actor_state(&actor_id), Some(actor_save));
        assert_eq!(control.strategy_state(&strategy_id), Some(strategy_save));
    }

    #[rstest]
    fn test_finalize_stop_finishes_pending_strategy_before_actor() {
        use nautilus_common::component::component_state;
        use nautilus_trading::StrategyNative;

        let actor_id = ActorId::from("EXIT-ACTOR");
        let strategy_id = StrategyId::from("EXIT-001");
        let control = TestCacheDatabaseControl::default();
        let mut kernel = NautilusKernelBuilder::default().build().unwrap();
        let actor = StateActor::new(actor_id, control.clone(), IndexMap::new());
        let mut strategy = StateStrategy::new(strategy_id, control.clone(), IndexMap::new());
        strategy.strategy_core_mut().config.manage_stop = true;
        add_state_components(&kernel, &control, actor, strategy);
        kernel.start();
        kernel.start_trader().unwrap();
        kernel.stop_trader();
        assert_eq!(
            component_state(&actor_id.inner()).unwrap(),
            ComponentState::Running
        );

        let error = finalize(&mut kernel).unwrap_err();

        assert_eq!(
            error.to_string(),
            "Failed to stop trader components: strategy EXIT-001 did not stop before the shutdown deadline"
        );
        assert_eq!(
            component_state(&strategy_id.inner()).unwrap(),
            ComponentState::Stopped
        );
        assert_eq!(
            component_state(&actor_id.inner()).unwrap(),
            ComponentState::Stopped
        );
        finalize(&mut kernel).unwrap();
    }

    #[rstest]
    fn test_state_persistence_skips_callbacks_without_cache_backing() {
        let actor_id = ActorId::from("NO-BACKING-ACTOR");
        let strategy_id = StrategyId::from("NO-BACKING-STRATEGY-001");
        let control = TestCacheDatabaseControl::default();
        let mut kernel = NautilusKernelBuilder::default().build().unwrap();
        let actor = StateActor::new(actor_id, control.clone(), state("actor", b"save"));
        let strategy = StateStrategy::new(strategy_id, control.clone(), state("strategy", b"save"));
        add_state_components(&kernel, &control, actor, strategy);

        kernel.start();
        kernel.start_trader().unwrap();
        kernel.stop_trader();
        finalize(&mut kernel).unwrap();
        kernel.dispose();

        assert_eq!(
            control.events(),
            vec![
                "components.registered",
                "actor.on_start",
                "strategy.on_start",
                "strategy.on_stop",
                "actor.on_stop",
            ]
        );
    }

    #[rstest]
    fn test_state_persistence_skips_empty_load_and_persists_empty_save() {
        let actor_id = ActorId::from("EMPTY-STATE-ACTOR");
        let strategy_id = StrategyId::from("EMPTY-STATE-STRATEGY-001");
        let (database, control) = TestCacheDatabaseControl::create();
        let mut kernel = NautilusKernelBuilder::default()
            .with_cache_database(Box::new(database))
            .build()
            .unwrap();
        let actor = StateActor::new(actor_id, control.clone(), IndexMap::new());
        let strategy = StateStrategy::new(strategy_id, control.clone(), IndexMap::new());
        add_state_components(&kernel, &control, actor, strategy);

        kernel.start();
        kernel.start_trader().unwrap();
        kernel.stop_trader();
        finalize(&mut kernel).unwrap();

        assert_eq!(
            control.events(),
            vec![
                "components.registered",
                "actor.load:EMPTY-STATE-ACTOR",
                "strategy.load:EMPTY-STATE-STRATEGY-001",
                "actor.on_start",
                "strategy.on_start",
                "strategy.on_stop",
                "actor.on_stop",
                "actor.on_save",
                "actor.update:EMPTY-STATE-ACTOR",
                "strategy.on_save",
                "strategy.update:EMPTY-STATE-STRATEGY-001",
            ]
        );
        assert_eq!(control.actor_state(&actor_id), Some(IndexMap::new()));
        assert_eq!(control.strategy_state(&strategy_id), Some(IndexMap::new()));
        kernel.dispose();
    }

    #[rstest]
    fn test_state_save_reports_all_callback_errors_and_continues_shutdown() {
        let actor_id = ActorId::from("FAIL-SAVE-ACTOR");
        let strategy_id = StrategyId::from("FAIL-SAVE-STRATEGY-001");
        let (database, control) = TestCacheDatabaseControl::create();
        let event_store_control = control.clone();
        let mut kernel = NautilusKernelBuilder::default()
            .with_cache_database(Box::new(database))
            .with_event_store(move |_instance_id, _clock| {
                Ok(Box::new(RecordingEventStore {
                    control: event_store_control,
                    opened: false,
                }))
            })
            .build()
            .unwrap();
        let actor = StateActor::new(actor_id, control.clone(), IndexMap::new()).with_fail_save();
        let strategy =
            StateStrategy::new(strategy_id, control.clone(), IndexMap::new()).with_fail_save();
        add_state_components(&kernel, &control, actor, strategy);

        kernel.start();
        kernel.start_trader().unwrap();
        kernel.stop_trader();
        let expected_shutdown = kernel.clock.borrow().timestamp_ns();
        let error = finalize(&mut kernel).unwrap_err();
        kernel.dispose();

        assert_eq!(
            error.to_string(),
            "Failed to save component state: actor FAIL-SAVE-ACTOR callback: test actor on_save \
             failure; strategy FAIL-SAVE-STRATEGY-001 callback: test strategy on_save failure"
        );
        assert_eq!(kernel.ts_shutdown, Some(expected_shutdown));
        assert_eq!(
            control.events(),
            vec![
                "components.registered",
                "event_store.restore",
                "event_store.open",
                "actor.load:FAIL-SAVE-ACTOR",
                "strategy.load:FAIL-SAVE-STRATEGY-001",
                "actor.on_start",
                "strategy.on_start",
                "strategy.on_stop",
                "actor.on_stop",
                "actor.on_save",
                "strategy.on_save",
                "event_store.seal",
                "database.close",
            ]
        );
    }

    #[rstest]
    fn test_state_load_callback_failure_prevents_start_and_save() {
        let actor_id = ActorId::from("FAIL-LOAD-ACTOR");
        let strategy_id = StrategyId::from("FAIL-LOAD-STRATEGY-001");
        let (database, control) = TestCacheDatabaseControl::create();
        control.set_actor_state(actor_id, &state("actor", b"load"));
        control.set_strategy_state(strategy_id, &state("strategy", b"load"));
        let mut kernel = NautilusKernelBuilder::default()
            .with_cache_database(Box::new(database))
            .build()
            .unwrap();
        let actor = StateActor::new(actor_id, control.clone(), IndexMap::new()).with_fail_load();
        let strategy = StateStrategy::new(strategy_id, control.clone(), IndexMap::new());
        add_state_components(&kernel, &control, actor, strategy);

        kernel.start();
        let error = kernel.start_trader().unwrap_err();
        kernel.dispose();

        assert_eq!(
            error.to_string(),
            "Failed to load actor and strategy state: Failed to restore actor FAIL-LOAD-ACTOR \
             state: test actor on_load failure"
        );
        assert_eq!(
            control.events(),
            vec![
                "components.registered",
                "actor.load:FAIL-LOAD-ACTOR",
                "actor.on_load",
                "database.close",
            ]
        );
    }

    #[rstest]
    fn test_state_save_persistence_errors_do_not_fail_finalization() {
        let actor_id = ActorId::from("FAIL-UPDATE-ACTOR");
        let strategy_id = StrategyId::from("FAIL-UPDATE-STRATEGY-001");
        let (database, control) = TestCacheDatabaseControl::create();
        control.set_fail_update_actor(true);
        control.set_fail_update_strategy(true);
        let mut kernel = NautilusKernelBuilder::default()
            .with_cache_database(Box::new(database))
            .build()
            .unwrap();
        let actor = StateActor::new(actor_id, control.clone(), state("actor", b"save"));
        let strategy = StateStrategy::new(strategy_id, control.clone(), state("strategy", b"save"));
        add_state_components(&kernel, &control, actor, strategy);

        kernel.start();
        kernel.start_trader().unwrap();
        kernel.stop_trader();
        finalize(&mut kernel).unwrap();
        kernel.dispose();

        assert_eq!(
            control.events(),
            vec![
                "components.registered",
                "actor.load:FAIL-UPDATE-ACTOR",
                "strategy.load:FAIL-UPDATE-STRATEGY-001",
                "actor.on_start",
                "strategy.on_start",
                "strategy.on_stop",
                "actor.on_stop",
                "actor.on_save",
                "actor.update:FAIL-UPDATE-ACTOR",
                "strategy.on_save",
                "strategy.update:FAIL-UPDATE-STRATEGY-001",
                "database.close",
            ]
        );
    }

    #[rstest]
    fn test_partial_startup_stops_and_saves_once() {
        let actor_id = ActorId::from("PARTIAL-ACTOR");
        let strategy_id = StrategyId::from("PARTIAL-STRATEGY-001");
        let (database, control) = TestCacheDatabaseControl::create();
        let mut kernel = NautilusKernelBuilder::default()
            .with_cache_database(Box::new(database))
            .build()
            .unwrap();
        let actor = StateActor::new(actor_id, control.clone(), state("actor", b"partial"));
        let strategy =
            StateStrategy::new(strategy_id, control.clone(), state("strategy", b"partial"))
                .with_fail_start();
        add_state_components(&kernel, &control, actor, strategy);

        kernel.start();
        let error = kernel.start_trader().unwrap_err();
        kernel.dispose();

        assert_eq!(
            error.to_string(),
            "Failed to start trader: test strategy on_start failure"
        );
        assert_eq!(
            control.events(),
            vec![
                "components.registered",
                "actor.load:PARTIAL-ACTOR",
                "strategy.load:PARTIAL-STRATEGY-001",
                "actor.on_start",
                "strategy.on_start",
                "strategy.on_stop",
                "actor.on_stop",
                "actor.on_save",
                "actor.update:PARTIAL-ACTOR",
                "strategy.on_save",
                "strategy.update:PARTIAL-STRATEGY-001",
                "database.close",
            ]
        );
        assert_eq!(
            control.actor_state(&actor_id),
            Some(state("actor", b"partial"))
        );
        assert_eq!(
            control.strategy_state(&strategy_id),
            Some(state("strategy", b"partial"))
        );
    }

    #[rstest]
    fn test_forced_dispose_stops_and_saves_once() {
        let actor_id = ActorId::from("FORCED-ACTOR");
        let strategy_id = StrategyId::from("FORCED-STRATEGY-001");
        let (database, control) = TestCacheDatabaseControl::create();
        let mut kernel = NautilusKernelBuilder::default()
            .with_cache_database(Box::new(database))
            .build()
            .unwrap();
        let actor = StateActor::new(actor_id, control.clone(), state("actor", b"forced"));
        let strategy =
            StateStrategy::new(strategy_id, control.clone(), state("strategy", b"forced"));
        add_state_components(&kernel, &control, actor, strategy);

        kernel.start();
        kernel.start_trader().unwrap();
        kernel.dispose();

        assert_eq!(
            control.events(),
            vec![
                "components.registered",
                "actor.load:FORCED-ACTOR",
                "strategy.load:FORCED-STRATEGY-001",
                "actor.on_start",
                "strategy.on_start",
                "strategy.on_stop",
                "actor.on_stop",
                "actor.on_save",
                "actor.update:FORCED-ACTOR",
                "strategy.on_save",
                "strategy.update:FORCED-STRATEGY-001",
                "database.close",
            ]
        );
    }

    #[rstest]
    fn test_start_trader_starts_order_emulator_for_cached_emulated_orders() {
        let mut kernel = NautilusKernelBuilder::default().build().unwrap();
        let data_commands = register_data_command_handler("DataEngine.queue_execute.kernel_start");
        let instrument = crypto_perpetual_ethusdt();
        let instrument_id = instrument.id();
        let first_order = create_stop_market_order(&instrument, "O-KERNEL-001");
        let second_order = create_stop_market_order(&instrument, "O-KERNEL-002");
        let first_client_order_id = first_order.client_order_id();
        let second_client_order_id = second_order.client_order_id();
        kernel
            .cache
            .borrow_mut()
            .add_instrument(InstrumentAny::CryptoPerpetual(instrument))
            .unwrap();
        kernel
            .cache
            .borrow_mut()
            .add_order(first_order, None, None, false)
            .unwrap();
        kernel
            .cache
            .borrow_mut()
            .add_order(second_order, None, None, false)
            .unwrap();

        kernel.start();
        assert!(
            kernel
                .order_emulator
                .get_emulator()
                .get_matching_core(&instrument_id)
                .is_none()
        );
        kernel.start_trader().unwrap();

        let commands = data_commands.get_messages();
        let cache = kernel.cache.borrow();
        let first_status = cache.order(&first_client_order_id).unwrap().status();
        let second_status = cache.order(&second_client_order_id).unwrap().status();
        drop(cache);
        let emulator = kernel.order_emulator.get_emulator();
        assert!(emulator.get_matching_core(&instrument_id).is_some());
        assert_eq!(emulator.subscribed_quotes(), vec![instrument_id]);
        assert_eq!(first_status, OrderStatus::Emulated);
        assert_eq!(second_status, OrderStatus::Emulated);
        assert!(commands.iter().any(|command| matches!(
            command,
            DataCommand::Subscribe(SubscribeCommand::Quotes(command))
                if command.instrument_ids == [instrument_id]
        )));

        data_commands.clear();
        drop(emulator);
        kernel.stop_trader();
        kernel.dispose();

        let commands = data_commands.get_messages();
        let emulator = kernel.order_emulator.get_emulator();
        assert!(emulator.subscribed_quotes().is_empty());
        assert!(emulator.get_matching_core(&instrument_id).is_none());
        assert!(commands.iter().any(|command| matches!(
            command,
            DataCommand::Unsubscribe(UnsubscribeCommand::Quotes(command))
                if command.instrument_ids == [instrument_id]
        )));
    }

    #[rstest]
    fn test_reset_resets_order_emulator_state() {
        let mut kernel = NautilusKernelBuilder::default().build().unwrap();
        let data_commands = register_data_command_handler("DataEngine.queue_execute.kernel_reset");
        let instrument = crypto_perpetual_ethusdt();
        let instrument_id = instrument.id();
        let order = create_stop_market_order(&instrument, "O-KERNEL-RESET-001");
        kernel
            .cache
            .borrow_mut()
            .add_instrument(InstrumentAny::CryptoPerpetual(instrument))
            .unwrap();
        kernel
            .cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();

        kernel.start();
        kernel.start_trader().unwrap();
        assert!(
            kernel
                .order_emulator
                .get_emulator()
                .get_matching_core(&instrument_id)
                .is_some()
        );
        kernel.stop_trader();
        data_commands.clear();

        kernel.reset();

        let commands = data_commands.get_messages();
        let emulator = kernel.order_emulator.get_emulator();
        assert!(emulator.subscribed_quotes().is_empty());
        assert!(emulator.get_matching_core(&instrument_id).is_none());
        assert!(commands.iter().any(|command| matches!(
            command,
            DataCommand::Unsubscribe(UnsubscribeCommand::Quotes(command))
                if command.instrument_ids == [instrument_id]
        )));

        drop(emulator);
        kernel.dispose();
    }

    #[rstest]
    fn test_start_after_reset_skips_trader_initialize() {
        let mut kernel = NautilusKernelBuilder::default().build().unwrap();
        kernel.start();
        kernel.start_trader().unwrap();
        kernel.stop_trader();
        kernel.reset();
        let restart_ns = UnixNanos::from(1_700_000_000_000_000_000);
        kernel
            .clock
            .borrow_mut()
            .as_any_mut()
            .downcast_mut::<VirtualClock>()
            .unwrap()
            .set_time(restart_ns);

        kernel.start();
        let ts_started = kernel.ts_started();
        kernel.start_trader().unwrap();
        let trader_state = kernel.trader.borrow().state();
        kernel.stop_trader();
        kernel.dispose();

        assert_eq!(ts_started, Some(restart_ns));
        assert_eq!(trader_state, ComponentState::Running);
    }

    #[rstest]
    fn test_finish_trader_shutdown_stops_remaining_children_after_faulted_managed_shutdown() {
        use nautilus_common::{
            component::component_state,
            messages::system::ComponentStateChanged,
            msgbus::{self, MessagingSwitchboard, ShareableMessageHandler},
        };
        use nautilus_model::identifiers::ComponentId;
        use nautilus_trading::StrategyNative;

        let actor_id = ActorId::from("FAULT-SHUTDOWN-ACTOR");
        let managed_id = StrategyId::from("MANAGED-001");
        let sibling_id = StrategyId::from("SIBLING-002");
        let control = TestCacheDatabaseControl::default();
        let mut kernel = NautilusKernelBuilder::default().build().unwrap();
        let actor = StateActor::new(actor_id, control.clone(), IndexMap::new());
        let mut managed = StateStrategy::new(managed_id, control.clone(), IndexMap::new());
        managed.strategy_core_mut().config.manage_stop = true;
        let sibling = StateStrategy::new(sibling_id, control.clone(), IndexMap::new());
        add_state_components(&kernel, &control, actor, managed);
        Trader::add_strategy_with_callbacks(&kernel.trader, sibling).unwrap();

        kernel.start();
        kernel.start_trader().unwrap();

        let trader_handle = kernel.trader.clone();
        msgbus::subscribe_any(
            MessagingSwitchboard::component_state_changed_pattern(Some(ComponentId::from(
                sibling_id,
            ))),
            ShareableMessageHandler::from_typed(move |event: &ComponentStateChanged| {
                if event.state == ComponentState::Stopping {
                    trader_handle.borrow_mut().fault().unwrap();
                }
            }),
            None,
        );

        let shutdown = kernel.begin_trader_shutdown();
        assert_eq!(kernel.trader.borrow().state(), ComponentState::Faulted);
        // Managed strategy and actor remain running while the managed exit is pending
        assert_eq!(
            component_state(&managed_id.inner()).unwrap(),
            ComponentState::Running
        );
        assert_eq!(
            component_state(&actor_id.inner()).unwrap(),
            ComponentState::Running
        );

        let _ = kernel.finish_trader_shutdown(shutdown, false);
        assert_eq!(
            component_state(&managed_id.inner()).unwrap(),
            ComponentState::Stopped
        );
        assert_eq!(
            component_state(&sibling_id.inner()).unwrap(),
            ComponentState::Stopped
        );
        assert_eq!(
            component_state(&actor_id.inner()).unwrap(),
            ComponentState::Stopped
        );
        kernel.dispose();
    }

    #[rstest]
    fn test_try_stop_trader_and_finalize_stop_cleans_up_remaining_children_after_fault() {
        use nautilus_common::{
            component::component_state,
            messages::system::ComponentStateChanged,
            msgbus::{self, MessagingSwitchboard, ShareableMessageHandler},
        };
        use nautilus_model::identifiers::ComponentId;
        use nautilus_trading::StrategyNative;

        let actor_id = ActorId::from("FINALIZE-FAULT-ACTOR");
        let managed_id = StrategyId::from("FINALIZE-MANAGED-001");
        let sibling_id = StrategyId::from("FINALIZE-SIBLING-002");
        let control = TestCacheDatabaseControl::default();
        let mut kernel = NautilusKernelBuilder::default().build().unwrap();
        let actor = StateActor::new(actor_id, control.clone(), IndexMap::new());
        let mut managed = StateStrategy::new(managed_id, control.clone(), IndexMap::new());
        managed.strategy_core_mut().config.manage_stop = true;
        let sibling = StateStrategy::new(sibling_id, control.clone(), IndexMap::new());
        add_state_components(&kernel, &control, actor, managed);
        Trader::add_strategy_with_callbacks(&kernel.trader, sibling).unwrap();

        kernel.start();
        kernel.start_trader().unwrap();

        let trader_handle = kernel.trader.clone();
        msgbus::subscribe_any(
            MessagingSwitchboard::component_state_changed_pattern(Some(ComponentId::from(
                sibling_id,
            ))),
            ShareableMessageHandler::from_typed(move |event: &ComponentStateChanged| {
                if event.state == ComponentState::Stopping {
                    trader_handle.borrow_mut().fault().unwrap();
                }
            }),
            None,
        );

        kernel.try_stop_trader().unwrap();
        assert_eq!(kernel.trader.borrow().state(), ComponentState::Faulted);
        assert_eq!(
            component_state(&managed_id.inner()).unwrap(),
            ComponentState::Running
        );
        assert_eq!(
            component_state(&actor_id.inner()).unwrap(),
            ComponentState::Running
        );

        let _ = finalize(&mut kernel);
        assert_eq!(
            component_state(&managed_id.inner()).unwrap(),
            ComponentState::Stopped
        );
        assert_eq!(
            component_state(&sibling_id.inner()).unwrap(),
            ComponentState::Stopped
        );
        assert_eq!(
            component_state(&actor_id.inner()).unwrap(),
            ComponentState::Stopped
        );
        kernel.dispose();
    }

    #[rstest]
    fn test_dispose_cleans_up_children_when_observer_faults_trader_during_disposing() {
        use nautilus_common::{
            actor::registry::get_actor,
            component::get_component,
            messages::system::ComponentStateChanged,
            msgbus::{self, MessagingSwitchboard, ShareableMessageHandler},
        };

        let actor_id = ActorId::from("DISPOSE-FAULT-ACTOR");
        let strategy_id = StrategyId::from("DISPOSE-FAULT-STRAT-001");
        let control = TestCacheDatabaseControl::default();
        let mut kernel = NautilusKernelBuilder::default().build().unwrap();
        let actor = StateActor::new(actor_id, control.clone(), IndexMap::new());
        let strategy = StateStrategy::new(strategy_id, control.clone(), IndexMap::new());
        add_state_components(&kernel, &control, actor, strategy);

        kernel.start();
        kernel.start_trader().unwrap();

        let trader_handle = kernel.trader.clone();
        let trader_component_id = trader_handle.borrow().component_id();
        msgbus::subscribe_any(
            MessagingSwitchboard::component_state_changed_pattern(Some(trader_component_id)),
            ShareableMessageHandler::from_typed(move |event: &ComponentStateChanged| {
                if event.state == ComponentState::Disposing {
                    trader_handle.borrow_mut().fault().unwrap();
                }
            }),
            None,
        );

        let err = kernel.try_dispose().unwrap_err();
        assert!(err.to_string().contains("disposal"), "{err:#}");
        assert_eq!(kernel.trader.borrow().state(), ComponentState::Faulted);
        assert!(get_component(&actor_id.inner()).is_none());
        assert!(get_actor(&actor_id.inner()).is_none());
        assert!(get_component(&strategy_id.inner()).is_none());
        assert!(get_actor(&strategy_id.inner()).is_none());
        assert!(kernel.trader.borrow().actor_ids().is_empty());
        assert!(kernel.trader.borrow().strategy_ids().is_empty());
        assert!(kernel.trader.borrow().get_component_clocks().is_empty());
    }

    #[rstest]
    fn test_dispose_preserves_child_error_when_observer_faults_trader_during_child_disposal() {
        use std::cell::Cell;

        use nautilus_common::{
            actor::{
                DataActor,
                data_actor::{DataActorConfig, DataActorCore},
                registry::get_actor,
            },
            component::get_component,
            messages::system::ComponentStateChanged,
            msgbus::{self, MessagingSwitchboard, ShareableMessageHandler},
            nautilus_actor,
        };
        use nautilus_model::identifiers::ComponentId;

        #[derive(Debug)]
        struct FailingDisposeActor {
            core: DataActorCore,
            disposed_called: Rc<Cell<bool>>,
        }

        nautilus_actor!(FailingDisposeActor);

        impl DataActor for FailingDisposeActor {
            fn on_dispose(&mut self) -> anyhow::Result<()> {
                self.disposed_called.set(true);
                anyhow::bail!("child disposal failed");
            }
        }

        let actor_id = ActorId::from("DISPOSE-ERR-ACTOR");
        let disposed_called = Rc::new(Cell::new(false));
        let mut kernel = NautilusKernelBuilder::default().build().unwrap();
        Trader::add_actor_with_callbacks(
            &kernel.trader,
            FailingDisposeActor {
                core: DataActorCore::new(DataActorConfig {
                    actor_id: Some(actor_id),
                    ..Default::default()
                }),
                disposed_called: disposed_called.clone(),
            },
        )
        .unwrap();

        kernel.start();
        kernel.start_trader().unwrap();

        let trader_handle = kernel.trader.clone();
        msgbus::subscribe_any(
            MessagingSwitchboard::component_state_changed_pattern(Some(ComponentId::from(
                actor_id,
            ))),
            ShareableMessageHandler::from_typed(move |event: &ComponentStateChanged| {
                if event.state == ComponentState::Disposing {
                    trader_handle.borrow_mut().fault().unwrap();
                }
            }),
            None,
        );

        let err = kernel.try_dispose().unwrap_err();
        assert!(disposed_called.get());
        assert!(
            err.to_string().contains("child disposal failed"),
            "original child disposal error was masked: {err:#}"
        );
        assert_eq!(kernel.trader.borrow().state(), ComponentState::Faulted);
        assert!(get_component(&actor_id.inner()).is_none());
        assert!(get_actor(&actor_id.inner()).is_none());
    }

    #[rstest]
    fn test_dispose_publishes_fault_events_after_releasing_trader_borrow() {
        use std::cell::Cell;

        use nautilus_common::{
            actor::{
                DataActor,
                data_actor::{DataActorConfig, DataActorCore},
            },
            messages::system::ComponentStateChanged,
            msgbus::{self, MessagingSwitchboard, ShareableMessageHandler},
            nautilus_actor,
        };

        #[derive(Debug)]
        struct FailingDisposeActor {
            core: DataActorCore,
            disposed_called: Rc<Cell<bool>>,
        }

        nautilus_actor!(FailingDisposeActor);

        impl DataActor for FailingDisposeActor {
            fn on_dispose(&mut self) -> anyhow::Result<()> {
                self.disposed_called.set(true);
                anyhow::bail!("child disposal failed");
            }
        }

        let actor_id = ActorId::from("DISPOSE-BORROW-ACTOR");
        let disposed_called = Rc::new(Cell::new(false));
        let mut kernel = NautilusKernelBuilder::default().build().unwrap();
        Trader::add_actor_with_callbacks(
            &kernel.trader,
            FailingDisposeActor {
                core: DataActorCore::new(DataActorConfig {
                    actor_id: Some(actor_id),
                    ..Default::default()
                }),
                disposed_called: disposed_called.clone(),
            },
        )
        .unwrap();

        kernel.start();
        kernel.start_trader().unwrap();

        let observed_states = Rc::new(RefCell::new(Vec::new()));
        let observed_sink = observed_states.clone();
        let trader_handle = kernel.trader.clone();
        let trader_component_id = trader_handle.borrow().component_id();
        msgbus::subscribe_any(
            MessagingSwitchboard::component_state_changed_pattern(Some(trader_component_id)),
            ShareableMessageHandler::from_typed(move |event: &ComponentStateChanged| {
                // Must succeed without hitting BorrowError on the trader RefCell
                let live_state = trader_handle.borrow().state();
                observed_sink.borrow_mut().push((event.state, live_state));
            }),
            None,
        );

        let err = kernel.try_dispose().unwrap_err();
        assert!(disposed_called.get());
        assert!(err.to_string().contains("child disposal failed"), "{err:#}");
        assert_eq!(
            *observed_states.borrow(),
            vec![
                (ComponentState::Stopping, ComponentState::Stopping),
                (ComponentState::Stopped, ComponentState::Stopped),
                (ComponentState::Disposing, ComponentState::Disposing),
                (ComponentState::Faulting, ComponentState::Faulting),
                (ComponentState::Faulted, ComponentState::Faulted),
            ]
        );
    }
}

#[cfg(test)]
mod risk_config_validation_tests {
    use std::{cell::RefCell, rc::Rc};

    use nautilus_common::msgbus::{MessageBus, get_message_bus, set_message_bus};
    use nautilus_core::UUID4;
    use nautilus_model::{enums::TradingState, identifiers::TraderId};
    use nautilus_risk::engine::config::RiskEngineConfig;
    use rstest::rstest;

    use crate::builder::NautilusKernelBuilder;

    #[rstest]
    #[case(TradingState::Reducing)]
    #[case(TradingState::Halted)]
    fn test_kernel_rejects_bypass_with_non_active_initial_trading_state(
        #[case] state: TradingState,
    ) {
        let existing_trader_id = TraderId::from("EXISTING-001");
        set_message_bus(Rc::new(RefCell::new(MessageBus::new(
            existing_trader_id,
            UUID4::new(),
            None,
            None,
        ))));

        let risk_config = RiskEngineConfig {
            bypass: true,
            initial_trading_state: state,
            ..RiskEngineConfig::default()
        };

        let result = NautilusKernelBuilder::default()
            .with_risk_engine_config(risk_config)
            .build();

        assert!(result.is_err());
        let error = result.unwrap_err().to_string();
        assert!(error.contains("initial_trading_state"));
        assert_eq!(get_message_bus().borrow().trader_id, existing_trader_id);
    }

    #[rstest]
    fn test_kernel_preserves_zero_max_notional_per_order_compatibility() {
        use ahash::AHashMap;
        use nautilus_model::identifiers::InstrumentId;

        let risk_config = RiskEngineConfig {
            max_notional_per_order: AHashMap::from([(
                InstrumentId::from("ETHUSDT-PERP.BINANCE"),
                "0".parse().unwrap(),
            )]),
            ..RiskEngineConfig::default()
        };

        let result = NautilusKernelBuilder::default()
            .with_risk_engine_config(risk_config)
            .build();

        assert!(result.is_ok());
    }
}
