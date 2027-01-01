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

//! Central orchestrator for managing actors, strategies, and execution algorithms.
//!
//! The `Trader` component serves as the primary coordination layer between the kernel
//! and individual trading components. It manages component lifecycles, provides
//! unique identification, and coordinates with system engines.

use std::{
    cell::{OnceCell, RefCell, RefMut},
    fmt::Debug,
    rc::Rc,
};

use ahash::AHashMap;
use indexmap::IndexMap;
#[cfg(feature = "python")]
use nautilus_common::python::wrappers::release_python_wrapper;
use nautilus_common::{
    actor::{
        CallbackDispatchError, DataActor, DataActorNative, callback_failure,
        data_actor::{
            deliver, initialize_registered_actor_event, register_data_actor_without_initialize,
        },
        registry::{ActorAccessError, ActorEntry, actor_lifecycle_generation, deregister_actor},
    },
    cache::Cache,
    clock::Clock,
    component::{
        Component, component_state, deregister_component, dispose_component,
        ensure_component_state_bus_available, get_component, publish_component_state_changed,
        register_component_actor, release_component_subscriptions, reset_component,
        start_component, stop_component, with_component_registry,
    },
    enums::{ComponentState, ComponentTrigger, Environment},
    logging::RECV,
    messages::{execution::TradingCommand, system::ComponentStateChanged},
    msgbus,
    msgbus::{
        ShareableMessageHandler, TypedHandler, get_message_bus,
        switchboard::{get_event_order_topic, get_event_position_topic},
    },
    timer::{TimeEvent, TimeEventCallback},
};
use nautilus_core::{UUID4, UnixNanos};
use nautilus_model::{
    enums::OmsType,
    events::{OrderEventAny, PositionEvent},
    identifiers::{
        ActorId, ComponentId, ExecAlgorithmId, StrategyId, TraderId, check_order_id_tag,
        normalize_order_id_tag,
    },
    orders::Order,
};
use nautilus_portfolio::portfolio::Portfolio;
use nautilus_trading::{
    ExecutionAlgorithm, ExecutionAlgorithmNative,
    algorithm::{
        binding::{ExecutionAlgorithmSubscriptionBinding, ExecutionAlgorithmUnsubscribeBinding},
        reset_registered, reset_state,
    },
    strategy::{
        MarketExitStopErrors, Strategy, StrategyNative, binding::StrategyMarketExitBinding,
        core::StopDependencies, route_time_event,
    },
};
use ustr::Ustr;

use crate::{
    clock_factory::ClockFactory,
    registration::{
        base_strategy_id, ensure_unique_order_id_tag, next_order_id_tag, strategy_control_endpoint,
        strategy_registration_id,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StrategyCommand {
    ExitMarket,
}

enum StrategyStop {
    Normal(Option<StopDependencies>),
    IsUserTimer(Ustr),
    Force,
}

type ShutdownChecks = AHashMap<ExecAlgorithmId, fn(Ustr) -> anyhow::Result<()>>;
type StrategyStopFn = fn(Ustr, StrategyStop) -> anyhow::Result<bool>;
type ExecutionAlgorithmSubscriptionFn = Box<dyn Fn() -> anyhow::Result<()>>;
type ExecutionAlgorithmResetFn = fn(Ustr, Option<u64>) -> anyhow::Result<()>;
type BacktestResetFn = fn(Ustr) -> anyhow::Result<()>;

type PersistedComponentState = IndexMap<String, Vec<u8>>;
type ComponentStateLoadFn = fn(Ustr, PersistedComponentState) -> anyhow::Result<()>;
type ComponentStateSaveFn = fn(Ustr) -> anyhow::Result<PersistedComponentState>;

struct ResetCallbacks {
    check_backtest: Option<BacktestResetFn>,
    reset_backtest: BacktestResetFn,
    reset_algorithm: Option<ExecutionAlgorithmResetFn>,
}

#[derive(Clone, Copy)]
struct ComponentStateCallbacks {
    load: ComponentStateLoadFn,
    save: ComponentStateSaveFn,
}

/// Central orchestrator for managing trading components.
///
/// The `Trader` manages the lifecycle and coordination of actors, strategies,
/// and execution algorithms within the trading system. It provides component
/// registration, state management, and integration with system engines.
///
/// # Notes
///
/// Stopping a strategy runs canonical stop preparation through `Strategy::run_stop`,
/// bypassing `Strategy::stop()` overrides. Returning `Ok(false)` enables `manage_stop`
/// behavior where the strategy defers stopping until a market exit completes.
///
/// The component registry stores trait objects. At registration, the trader stores a
/// function pointer for each strategy so it can prepare the stop on the concrete type.
pub struct Trader {
    /// The unique trader identifier.
    pub trader_id: TraderId,
    /// The unique instance identifier.
    pub instance_id: UUID4,
    /// The trading environment context.
    pub environment: Environment,
    /// Component state for lifecycle management.
    state: ComponentState,
    /// Clock source for trader timestamps and component clocks.
    clock_factory: ClockFactory,
    /// System cache for data storage.
    pub(crate) cache: Rc<RefCell<Cache>>,
    /// Portfolio reference for strategy registration.
    pub(crate) portfolio: Rc<RefCell<Portfolio>>,
    /// Registered actor IDs (actors stored in global registry).
    pub(crate) actor_ids: Vec<ActorId>,
    /// Type-erased state callbacks for registered actors.
    actor_state_callbacks: AHashMap<ActorId, ComponentStateCallbacks>,
    /// Registered strategy IDs (strategies stored in global registry).
    pub(crate) strategy_ids: Vec<StrategyId>,
    /// Type-erased state callbacks for registered strategies.
    strategy_state_callbacks: AHashMap<StrategyId, ComponentStateCallbacks>,
    /// Strategy stop functions for managed stop behavior.
    strategy_stop_fns: AHashMap<StrategyId, StrategyStopFn>,
    /// Msgbus handler IDs for strategy event subscriptions (order, position).
    strategy_handler_ids: AHashMap<StrategyId, (Ustr, Ustr)>,
    /// Registered exec algorithm IDs (algorithms stored in global registry).
    pub(crate) exec_algorithm_ids: Vec<ExecAlgorithmId>,
    /// Restores strategy event subscriptions for concrete execution algorithms.
    exec_algorithm_restore_fns: AHashMap<ExecAlgorithmId, ExecutionAlgorithmSubscriptionFn>,
    /// Removes strategy event subscriptions for concrete execution algorithms.
    exec_algorithm_cleanup_fns: AHashMap<ExecAlgorithmId, ExecutionAlgorithmSubscriptionFn>,
    shutdown_checks: ShutdownChecks,
    /// Component clocks for individual components.
    pub(crate) clocks: IndexMap<ComponentId, Rc<RefCell<dyn Clock>>>,
    clocks_snapshot: OnceCell<ComponentClockSnapshot>,
    reset_callbacks: IndexMap<ComponentId, ResetCallbacks>,
    /// Timestamp when the trader was created.
    ts_created: UnixNanos,
    /// Timestamp when the trader was last started.
    ts_started: Option<UnixNanos>,
    /// Timestamp when the trader was last stopped.
    ts_stopped: Option<UnixNanos>,
    /// Tracks an active callback-safe startup so nested stops defer `Stopped` until cleanup runs.
    start_in_progress: bool,
}

struct TraderStartupGuard {
    trader: Rc<RefCell<Trader>>,
}

impl TraderStartupGuard {
    fn enter(trader: &Rc<RefCell<Trader>>) -> Self {
        trader.borrow_mut().start_in_progress = true;

        Self {
            trader: trader.clone(),
        }
    }
}

impl Drop for TraderStartupGuard {
    fn drop(&mut self) {
        if let Ok(mut trader_ref) = self.trader.try_borrow_mut() {
            trader_ref.start_in_progress = false;
        }
    }
}

impl Debug for Trader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(Trader))
            .field("trader_id", &self.trader_id)
            .field("instance_id", &self.instance_id)
            .field("environment", &self.environment)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

impl Trader {
    /// Creates a new [`Trader`] instance.
    #[must_use]
    pub fn new(
        trader_id: TraderId,
        instance_id: UUID4,
        environment: Environment,
        clock_factory: ClockFactory,
        cache: Rc<RefCell<Cache>>,
        portfolio: Rc<RefCell<Portfolio>>,
    ) -> Self {
        let clock = clock_factory.clock();
        let ts_created = clock.borrow().timestamp_ns();

        Self {
            trader_id,
            instance_id,
            environment,
            state: ComponentState::PreInitialized,
            clock_factory,
            cache,
            portfolio,
            actor_ids: Vec::new(),
            actor_state_callbacks: AHashMap::new(),
            strategy_ids: Vec::new(),
            strategy_state_callbacks: AHashMap::new(),
            strategy_stop_fns: AHashMap::new(),
            strategy_handler_ids: AHashMap::new(),
            exec_algorithm_ids: Vec::new(),
            exec_algorithm_restore_fns: AHashMap::new(),
            exec_algorithm_cleanup_fns: AHashMap::new(),
            shutdown_checks: AHashMap::new(),
            clocks: IndexMap::new(),
            clocks_snapshot: OnceCell::new(),
            reset_callbacks: IndexMap::new(),
            ts_created,
            ts_started: None,
            ts_stopped: None,
            start_in_progress: false,
        }
    }

    /// Returns the trader ID.
    #[must_use]
    pub const fn trader_id(&self) -> TraderId {
        self.trader_id
    }

    /// Returns the instance ID.
    #[must_use]
    pub const fn instance_id(&self) -> UUID4 {
        self.instance_id
    }

    /// Returns the trading environment.
    #[must_use]
    pub const fn environment(&self) -> Environment {
        self.environment
    }

    /// Returns the current component state.
    #[must_use]
    pub const fn state(&self) -> ComponentState {
        self.state
    }

    /// Returns the timestamp when the trader was created (UNIX nanoseconds).
    #[must_use]
    pub const fn ts_created(&self) -> UnixNanos {
        self.ts_created
    }

    /// Returns the timestamp when the trader was last started (UNIX nanoseconds).
    #[must_use]
    pub const fn ts_started(&self) -> Option<UnixNanos> {
        self.ts_started
    }

    /// Returns the timestamp when the trader was last stopped (UNIX nanoseconds).
    #[must_use]
    pub const fn ts_stopped(&self) -> Option<UnixNanos> {
        self.ts_stopped
    }

    /// Returns the number of registered actors.
    #[must_use]
    pub const fn actor_count(&self) -> usize {
        self.actor_ids.len()
    }

    /// Returns the number of registered strategies.
    #[must_use]
    pub const fn strategy_count(&self) -> usize {
        self.strategy_ids.len()
    }

    /// Returns the number of registered execution algorithms.
    #[must_use]
    pub const fn exec_algorithm_count(&self) -> usize {
        self.exec_algorithm_ids.len()
    }

    /// Returns references to all component clocks for backtest time advancement.
    #[must_use]
    pub fn get_component_clocks(&self) -> Vec<Rc<RefCell<dyn Clock>>> {
        self.get_component_clocks_snapshot().to_vec()
    }

    /// Returns a shared snapshot of component clocks in registration order.
    ///
    /// Reuses the snapshot until a clock is added, replaced, or removed. Existing snapshots retain
    /// their membership while sharing the clocks' current state.
    #[must_use]
    pub fn get_component_clocks_snapshot(&self) -> Rc<[Rc<RefCell<dyn Clock>>]> {
        self.clocks_snapshot
            .get_or_init(|| self.clocks.values().cloned().collect())
            .clone()
    }

    /// Returns component IDs and shared clocks in registration order.
    ///
    /// Each clock shares its current state with the registered component.
    pub fn get_component_clocks_with_ids(
        &self,
    ) -> impl Iterator<Item = (ComponentId, Rc<RefCell<dyn Clock>>)> + '_ {
        self.clocks
            .iter()
            .map(|(id, clock)| (*id, Rc::clone(clock)))
    }

    /// Returns the total number of registered components.
    #[must_use]
    pub const fn component_count(&self) -> usize {
        self.actor_ids.len() + self.strategy_ids.len() + self.exec_algorithm_ids.len()
    }

    /// Returns a list of all registered actor IDs.
    #[must_use]
    pub fn actor_ids(&self) -> Vec<ActorId> {
        self.actor_ids.clone()
    }

    /// Returns a list of all registered strategy IDs.
    #[must_use]
    pub fn strategy_ids(&self) -> Vec<StrategyId> {
        self.strategy_ids.clone()
    }

    /// Returns a list of all registered execution algorithm IDs.
    #[must_use]
    pub fn exec_algorithm_ids(&self) -> Vec<ExecAlgorithmId> {
        self.exec_algorithm_ids.clone()
    }

    /// Creates a clock for a component and registers it for time advancement.
    ///
    /// Each component gets its own clock instance so that the default time event
    /// callback registered on each clock is independent. In backtest mode, the
    /// clocks are also used for deterministic time advancement by the engine.
    pub fn create_component_clock(&mut self, component_id: ComponentId) -> Rc<RefCell<dyn Clock>> {
        let clock = self.clock_factory.create_component_clock();
        self.clocks_snapshot.take();
        self.clocks.insert(component_id, clock.clone());
        clock
    }

    /// Adds an actor to the trader.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The trader is not in a valid state for adding components.
    /// - The trader already tracks a component under the actor's ID.
    pub fn add_actor<T>(&mut self, actor: T) -> anyhow::Result<()>
    where
        T: DataActor + DataActorNative + Component + Debug + 'static,
    {
        let (_, event) = self.register_actor_ready(actor)?;
        if let Some(event) = event {
            publish_component_state_changed(&event);
        }

        Ok(())
    }

    /// Registers an actor with the trader and publishes `READY` after releasing the trader borrow.
    ///
    /// # Errors
    ///
    /// Returns an error if registration or initialization fails.
    pub fn add_actor_with_callbacks<T>(trader: &Rc<RefCell<Self>>, actor: T) -> anyhow::Result<()>
    where
        T: DataActor + DataActorNative + Component + Debug + 'static,
    {
        let (_, event) = trader.borrow_mut().register_actor_ready(actor)?;
        if let Some(event) = event {
            publish_component_state_changed(&event);
        }

        Ok(())
    }

    /// Registers an actor and transitions it to `Ready`, returning its `ComponentStateChanged`
    /// event so the caller can publish it after releasing borrows.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The trader is not in a valid state for adding components.
    /// - The trader already tracks a component under the actor's ID.
    pub fn register_actor_ready<T>(
        &mut self,
        actor: T,
    ) -> anyhow::Result<(ActorId, Option<ComponentStateChanged>)>
    where
        T: DataActor + DataActorNative + Component + Debug + 'static,
    {
        self.validate_actor_or_strategy_registration()?;

        let actor_id = actor.actor_id();

        // Check for duplicate registration
        if self.actor_ids.contains(&actor_id) {
            anyhow::bail!("Actor {actor_id} is already registered");
        }

        let component_id = ComponentId::from(actor_id);
        self.ensure_component_id_available(component_id)?;
        let clock = self.create_component_clock(component_id);

        let mut actor_mut = actor;

        if let Err(e) = register_data_actor_without_initialize(
            &mut actor_mut,
            self.trader_id,
            clock,
            self.cache.clone(),
        ) {
            self.release_component_clock(component_id);
            return Err(e);
        }

        register_component_actor(actor_mut);

        let event = match initialize_registered_actor_event::<T>(&actor_id.inner()) {
            Ok(event) => event,
            Err(e) => {
                self.release_component(component_id);
                return Err(e);
            }
        };

        // Store actor ID for lifecycle management after initialization succeeds
        self.actor_ids.push(actor_id);
        self.actor_state_callbacks.insert(
            actor_id,
            ComponentStateCallbacks {
                load: Self::load_component_state::<T>,
                save: Self::save_component_state::<T>,
            },
        );

        log::info!("Registered actor {actor_id} with trader {}", self.trader_id);

        Ok((actor_id, event))
    }

    /// Adds an actor to the trader using a factory function.
    ///
    /// The factory function is called at registration time to create the actor,
    /// avoiding cloning issues with non-cloneable actor types.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The factory function fails to create the actor.
    /// - The trader is not in a valid state for adding components.
    /// - The trader already tracks a component under the actor's ID.
    pub fn add_actor_from_factory<F, T>(&mut self, factory: F) -> anyhow::Result<()>
    where
        F: FnOnce() -> anyhow::Result<T>,
        T: DataActor + DataActorNative + Component + Debug + 'static,
    {
        let actor = factory()?;

        self.add_actor(actor)
    }

    /// Adds an already registered actor to the trader's component registry.
    ///
    /// # Errors
    ///
    /// Returns an error if the actor cannot be registered in the component registry.
    pub fn add_registered_actor<T>(&mut self, actor: T) -> anyhow::Result<()>
    where
        T: DataActor + DataActorNative + Component + Debug + 'static,
    {
        let actor_id = actor.actor_id();
        self.ensure_not_trader_component_id(ComponentId::from(actor_id))?;

        // Register in both component and actor registries (this consumes the actor)
        register_component_actor(actor);

        // Store actor ID for lifecycle management
        self.actor_ids.push(actor_id);
        self.actor_state_callbacks.insert(
            actor_id,
            ComponentStateCallbacks {
                load: Self::load_component_state::<T>,
                save: Self::save_component_state::<T>,
            },
        );

        log::info!("Registered actor {actor_id} with trader {}", self.trader_id);

        Ok(())
    }

    /// Adds an actor ID to the trader's lifecycle management without consuming the actor.
    ///
    /// This is useful when the actor is already registered in the global component registry
    /// but the trader needs to track it for lifecycle management. The caller is responsible
    /// for ensuring the actor is properly registered in the global registries.
    ///
    /// # Errors
    ///
    /// Returns an error if the actor ID is already tracked by this trader.
    pub fn add_actor_id_for_lifecycle<T>(&mut self, actor_id: ActorId) -> anyhow::Result<()>
    where
        T: DataActor + DataActorNative + Debug + 'static,
    {
        self.ensure_not_trader_component_id(ComponentId::from(actor_id))?;

        // Check for duplicate registration
        if self.actor_ids.contains(&actor_id) {
            anyhow::bail!("Actor '{actor_id}' is already tracked by trader");
        }

        // Store actor ID for lifecycle management
        self.actor_ids.push(actor_id);
        self.actor_state_callbacks.insert(
            actor_id,
            ComponentStateCallbacks {
                load: Self::load_component_state::<T>,
                save: Self::save_component_state::<T>,
            },
        );

        log::debug!(
            "Added actor ID '{actor_id}' to trader {} for lifecycle management",
            self.trader_id
        );

        Ok(())
    }

    /// Adds an externally-registered execution algorithm ID to the trader for lifecycle management.
    ///
    /// The execution algorithm must already be registered in the global component and actor
    /// registries. This method only tracks the ID so the trader can manage the algorithm's
    /// lifecycle (start/stop/dispose).
    ///
    /// # Errors
    ///
    /// Returns an error if an execution algorithm with the same ID is already tracked.
    pub fn add_exec_algorithm_id_for_lifecycle(
        &mut self,
        exec_algorithm_id: ExecAlgorithmId,
    ) -> anyhow::Result<()> {
        self.ensure_not_trader_component_id(ComponentId::from(exec_algorithm_id))?;

        if self.exec_algorithm_ids.contains(&exec_algorithm_id) {
            anyhow::bail!("Execution algorithm '{exec_algorithm_id}' is already tracked by trader");
        }

        self.exec_algorithm_ids.push(exec_algorithm_id);

        log::debug!(
            "Added exec algorithm ID '{exec_algorithm_id}' to trader {} for lifecycle management",
            self.trader_id
        );

        Ok(())
    }

    /// Adds an externally-registered strategy to the trader for lifecycle management
    /// and installs its order/position event subscriptions, stop hook, and control endpoint.
    ///
    /// The strategy must already be registered in the global component and actor
    /// registries. The generic parameter `T` must match the concrete type stored
    /// in those registries so that the typed event handlers can retrieve it.
    ///
    /// # Errors
    ///
    /// Returns an error if the strategy ID is already tracked by this trader.
    pub fn add_strategy_id_with_subscriptions<T>(
        &mut self,
        strategy_id: StrategyId,
    ) -> anyhow::Result<()>
    where
        T: Strategy + StrategyNative + DataActorNative + Component + Debug + 'static,
    {
        self.ensure_not_trader_component_id(ComponentId::from(strategy_id))?;

        if self.strategy_ids.contains(&strategy_id) {
            anyhow::bail!("Strategy '{strategy_id}' is already tracked by trader");
        }

        let existing_order_id_tags: Vec<&str> =
            self.strategy_ids.iter().map(StrategyId::get_tag).collect();
        ensure_unique_order_id_tag(&existing_order_id_tags, strategy_id.get_tag())?;

        let actor_id = strategy_id.inner();

        // Subscribe to order events for this strategy
        let order_topic = get_event_order_topic(strategy_id);
        let order_actor_id = actor_id;

        let order_handler = TypedHandler::from(move |event: &OrderEventAny| {
            let delivered = deliver(
                order_actor_id,
                event,
                |strategy: &mut T, event: &OrderEventAny| {
                    strategy.handle_order_event(event.clone());
                },
            );

            if !delivered {
                log::error!("Strategy {order_actor_id} not found for order event handling");
            }
        });
        let order_handler_id = order_handler.id();
        msgbus::subscribe_order_events(order_topic.into(), order_handler, None);

        // Subscribe to position events for this strategy
        let position_topic = get_event_position_topic(strategy_id);

        let position_handler = TypedHandler::from(move |event: &PositionEvent| {
            let delivered = deliver(
                actor_id,
                event,
                |strategy: &mut T, event: &PositionEvent| {
                    strategy.handle_position_event(event.clone());
                },
            );

            if !delivered {
                log::error!("Strategy {actor_id} not found for position event handling");
            }
        });
        let position_handler_id = position_handler.id();
        msgbus::subscribe_position_events(position_topic.into(), position_handler, None);

        let control_actor_id = actor_id;
        let control_handler = TypedHandler::from(move |command: &StrategyCommand| {
            let Some(entry) = ActorEntry::<T>::find(&control_actor_id) else {
                log::error!("Strategy {control_actor_id} not found for control handling");
                return;
            };

            match command {
                StrategyCommand::ExitMarket => {
                    if let Err(e) = T::run_market_exit(&entry) {
                        log::error!("Error handling strategy command for {control_actor_id}: {e}");
                    }
                }
            }
        });
        get_message_bus()
            .borrow_mut()
            .endpoint_map::<StrategyCommand>()
            .register(strategy_control_endpoint(strategy_id), control_handler);

        self.strategy_ids.push(strategy_id);
        self.strategy_state_callbacks.insert(
            strategy_id,
            ComponentStateCallbacks {
                load: Self::load_strategy_state::<T>,
                save: Self::save_component_state::<T>,
            },
        );
        self.strategy_handler_ids
            .insert(strategy_id, (order_handler_id, position_handler_id));

        self.strategy_stop_fns
            .insert(strategy_id, Self::prepare_strategy_stop::<T>);

        self.reset_callbacks.insert(
            ComponentId::from(strategy_id),
            ResetCallbacks {
                check_backtest: Some(Self::check_backtest_strategy_reset::<T>),
                reset_backtest: Self::reset_backtest_strategy::<T>,
                reset_algorithm: None,
            },
        );

        log::debug!(
            "Added strategy '{strategy_id}' to trader {} with event subscriptions",
            self.trader_id
        );

        Ok(())
    }

    pub(crate) fn prepare_strategy_oms_type(
        &self,
        strategy_id: StrategyId,
        oms_type: Option<OmsType>,
    ) -> anyhow::Result<Option<OmsType>> {
        let current = self
            .cache
            .try_borrow()
            .map_err(|e| anyhow::anyhow!("Cannot register OMS type: {e}"))?
            .strategy_oms_type(strategy_id)
            .unwrap_or(OmsType::Unspecified);
        let oms_type = oms_type.unwrap_or(OmsType::Unspecified);
        if current == oms_type {
            return Ok(None);
        }

        let _cache = self
            .cache
            .try_borrow_mut()
            .map_err(|e| anyhow::anyhow!("Cannot register OMS type: {e}"))?;
        Ok(Some(oms_type))
    }

    pub(crate) fn track_strategy<T>(
        &mut self,
        strategy_id: StrategyId,
        oms_type: Option<OmsType>,
    ) -> anyhow::Result<()>
    where
        T: Strategy + StrategyNative + DataActorNative + Component + Debug + 'static,
    {
        let cache = self.cache.clone();
        let oms_cache = oms_type
            .map(|_| {
                cache
                    .try_borrow_mut()
                    .map_err(|e| anyhow::anyhow!("Cannot register OMS type: {e}"))
            })
            .transpose()?;

        self.add_strategy_id_with_subscriptions::<T>(strategy_id)?;
        if let (Some(mut cache), Some(oms_type)) = (oms_cache, oms_type) {
            cache.set_strategy_oms_type(strategy_id, oms_type);
            log::info!("Registered OMS::{oms_type:?} for {strategy_id}");
        }

        Ok(())
    }

    fn prepare_strategy_stop<T>(actor_id: Ustr, mode: StrategyStop) -> anyhow::Result<bool>
    where
        T: Strategy + StrategyNative + DataActorNative + Component + Debug + 'static,
    {
        let Some(entry) = ActorEntry::<T>::find(&actor_id) else {
            log::error!("Strategy {actor_id} not found for stop");
            return Ok(true);
        };

        let result = match mode {
            StrategyStop::Normal(_) => T::run_stop(&entry),
            StrategyStop::IsUserTimer(name) => {
                return Ok(entry.read(|strategy| strategy.strategy_core().is_user_timer(name))?);
            }
            StrategyStop::Force => entry.step(|strategy| {
                if strategy.binding_is_exiting() {
                    let reason = if callback_failure().is_some() {
                        "callback dispatch failure"
                    } else {
                        "forced shutdown"
                    };

                    log::error!("Strategy {actor_id} market exit interrupted by {reason}, open orders and positions may remain");
                    strategy.binding_cancel_market_exit();
                }

                strategy.strategy_core_mut().cancel_gtd_expiries();

                true
            }),
        };

        drop(entry);

        match (result, mode) {
            (Ok(false), StrategyStop::Normal(Some(dependencies))) => {
                let entry = ActorEntry::<T>::find(&actor_id)
                    .ok_or_else(|| anyhow::anyhow!("Strategy {actor_id} not found"))?;
                entry.step(|strategy| {
                    if !strategy.is_stopped() {
                        strategy
                            .strategy_core_mut()
                            .replace_stop_dependencies(Some(dependencies));
                    }
                })?;

                Ok(false)
            }
            (Ok(proceed), _) => Ok(proceed),
            // A stop now would run under the access that another caller holds
            (Err(ActorAccessError::Busy), _) => anyhow::bail!("Strategy {actor_id} is busy"),
            (Err(_), _) => {
                log::error!("Strategy {actor_id} not found for stop");
                Ok(true)
            }
        }
    }

    /// Prepares a strategy ID and order ID tag before registration.
    ///
    /// # Errors
    ///
    /// Returns an error if the configured order ID tag contains the '-' strategy ID separator,
    /// if composing it into a strategy ID does not produce a valid [`StrategyId`],
    /// or if the strategy ID or order ID tag is already registered.
    pub fn prepare_strategy_for_registration<T>(
        &self,
        strategy: &mut T,
    ) -> anyhow::Result<StrategyId>
    where
        T: Strategy + StrategyNative + DataActorNative + Component + Debug + 'static,
    {
        // Guards a config built without `StrategyConfig::validate`, such as a struct literal
        if let Some(order_id_tag) = StrategyNative::strategy_core(strategy)
            .config
            .order_id_tag
            .as_deref()
        {
            check_order_id_tag(order_id_tag)?;
        }

        let existing_order_id_tags: Vec<&str> =
            self.strategy_ids.iter().map(StrategyId::get_tag).collect();

        let configured_strategy_id = StrategyNative::strategy_core(strategy).strategy_id();
        let runtime_order_id_tag =
            normalize_order_id_tag(StrategyNative::strategy_core(strategy).order_id_tag());

        let strategy_id = if let Some(strategy_id) = configured_strategy_id {
            ensure_unique_order_id_tag(&existing_order_id_tags, strategy_id.get_tag())?;
            StrategyNative::strategy_core_mut(strategy).change_id(strategy_id)?;
            strategy_id
        } else {
            let order_id_tag = runtime_order_id_tag.map_or_else(
                || next_order_id_tag(&existing_order_id_tags),
                str::to_string,
            );
            ensure_unique_order_id_tag(&existing_order_id_tags, &order_id_tag)?;

            let base_id = strategy_registration_id::<T>(strategy);
            let strategy_id =
                StrategyId::new_checked(format!("{}-{order_id_tag}", base_strategy_id(&base_id)))?;
            StrategyNative::strategy_core_mut(strategy).change_id(strategy_id)?;
            strategy_id
        };

        if self.strategy_ids.contains(&strategy_id) {
            anyhow::bail!("Strategy {strategy_id} is already registered");
        }

        Ok(strategy_id)
    }

    /// Adds a strategy to the trader.
    ///
    /// Strategies are registered in both the component registry (for lifecycle management)
    /// and the actor registry (for data callbacks via msgbus). The strategy's `StrategyCore`
    /// is also registered with the portfolio for order management.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The trader is not in a valid state for adding components.
    /// - The trader already tracks a component under the strategy's ID.
    /// - The cache is already borrowed when updating the OMS override.
    pub fn add_strategy<T>(&mut self, strategy: T) -> anyhow::Result<()>
    where
        T: Strategy + StrategyNative + DataActorNative + Component + Debug + 'static,
    {
        let (_, event) = self.register_strategy_ready(strategy)?;
        if let Some(event) = event {
            publish_component_state_changed(&event);
        }

        Ok(())
    }

    /// Registers a strategy with the trader and publishes `READY` after releasing the trader
    /// borrow.
    ///
    /// # Errors
    ///
    /// Returns an error if registration or initialization fails.
    pub fn add_strategy_with_callbacks<T>(
        trader: &Rc<RefCell<Self>>,
        strategy: T,
    ) -> anyhow::Result<()>
    where
        T: Strategy + StrategyNative + DataActorNative + Component + Debug + 'static,
    {
        let (_, event) = trader.borrow_mut().register_strategy_ready(strategy)?;
        if let Some(event) = event {
            publish_component_state_changed(&event);
        }

        Ok(())
    }

    /// Registers a strategy and transitions it to `Ready`, returning its `ComponentStateChanged`
    /// event so the caller can publish it after releasing borrows.
    ///
    /// # Errors
    ///
    /// Returns an error if registration, tracking, or initialization fails.
    pub fn register_strategy_ready<T>(
        &mut self,
        mut strategy: T,
    ) -> anyhow::Result<(StrategyId, Option<ComponentStateChanged>)>
    where
        T: Strategy + StrategyNative + DataActorNative + Component + Debug + 'static,
    {
        self.validate_actor_or_strategy_registration()?;

        let strategy_id = self.prepare_strategy_for_registration(&mut strategy)?;
        let oms_type = StrategyNative::strategy_core(&strategy).config.oms_type;
        let oms_type = self.prepare_strategy_oms_type(strategy_id, oms_type)?;

        let component_id = strategy.component_id();
        self.ensure_component_id_available(component_id)?;
        let clock = self.create_component_clock(component_id);

        // Register strategy core with portfolio for order management
        if let Err(e) = StrategyNative::strategy_core_mut(&mut strategy).register(
            self.trader_id,
            clock.clone(),
            self.cache.clone(),
            self.portfolio.clone(),
        ) {
            self.release_component_clock(component_id);
            return Err(e);
        }

        // Register default time event handler for this strategy
        let actor_id = strategy.actor_id().inner();
        let callback = TimeEventCallback::from(move |event: TimeEvent| {
            if !deliver(actor_id, &event, handle_strategy_time_event::<T>) {
                log::error!("Strategy {actor_id} not found for time event handling");
            }
        });
        clock.borrow_mut().register_default_handler(callback);

        // Register in both component and actor registries
        register_component_actor(strategy);

        let event = match initialize_registered_actor_event::<T>(&strategy_id.inner()) {
            Ok(event) => event,
            Err(e) => {
                self.release_component(component_id);
                return Err(e);
            }
        };

        if let Err(e) = self.track_strategy::<T>(strategy_id, oms_type) {
            self.release_component(component_id);
            return Err(e);
        }

        log::info!(
            "Registered strategy {strategy_id} with trader {}",
            self.trader_id
        );

        Ok((strategy_id, event))
    }

    /// Adds an execution algorithm to the trader.
    ///
    /// Execution algorithms are registered in both the component registry (for lifecycle
    /// management) and the actor registry (for data callbacks via msgbus).
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The trader is not in a valid state for adding components.
    /// - The trader already tracks a component under the execution algorithm's ID.
    pub fn add_exec_algorithm<T>(&mut self, exec_algorithm: T) -> anyhow::Result<()>
    where
        T: ExecutionAlgorithm + ExecutionAlgorithmNative + Component + Debug + 'static,
    {
        let (_, event) = self.register_exec_algorithm_ready(exec_algorithm)?;
        if let Some(event) = event {
            publish_component_state_changed(&event);
        }

        Ok(())
    }

    /// Registers an execution algorithm with the trader and publishes `READY` after releasing the
    /// trader borrow.
    ///
    /// # Errors
    ///
    /// Returns an error if registration or initialization fails.
    pub fn add_exec_algorithm_with_callbacks<T>(
        trader: &Rc<RefCell<Self>>,
        exec_algorithm: T,
    ) -> anyhow::Result<()>
    where
        T: ExecutionAlgorithm + ExecutionAlgorithmNative + Component + Debug + 'static,
    {
        let (_, event) = trader
            .borrow_mut()
            .register_exec_algorithm_ready(exec_algorithm)?;

        if let Some(event) = event {
            publish_component_state_changed(&event);
        }

        Ok(())
    }

    /// Registers an execution algorithm and transitions it to `Ready`, returning its
    /// `ComponentStateChanged` event so the caller can publish it after releasing borrows.
    ///
    /// # Errors
    ///
    /// Returns an error if registration, tracking, or initialization fails.
    pub fn register_exec_algorithm_ready<T>(
        &mut self,
        mut exec_algorithm: T,
    ) -> anyhow::Result<(ExecAlgorithmId, Option<ComponentStateChanged>)>
    where
        T: ExecutionAlgorithm + ExecutionAlgorithmNative + Component + Debug + 'static,
    {
        self.validate_exec_algorithm_registration()?;

        let exec_algorithm_id = ExecAlgorithmId::new(exec_algorithm.component_id().inner());

        if self.exec_algorithm_ids.contains(&exec_algorithm_id) {
            anyhow::bail!("Execution algorithm '{exec_algorithm_id}' is already registered");
        }

        let component_id = exec_algorithm.component_id();
        self.ensure_component_id_available(component_id)?;
        let clock = self.create_component_clock(component_id);

        if let Err(e) = register_data_actor_without_initialize(
            &mut exec_algorithm,
            self.trader_id,
            clock,
            self.cache.clone(),
        ) {
            self.release_component_clock(component_id);
            return Err(e);
        }

        exec_algorithm
            .exec_algorithm_core_mut()
            .set_portfolio(self.portfolio.clone());

        register_component_actor(exec_algorithm);

        let event = match initialize_registered_actor_event::<T>(&exec_algorithm_id.inner()) {
            Ok(event) => event,
            Err(e) => {
                self.release_component(component_id);
                return Err(e);
            }
        };

        if let Err(e) = self.add_exec_algorithm_id_with_wiring::<T>(exec_algorithm_id) {
            self.release_component(component_id);
            return Err(e);
        }

        log::info!(
            "Registered execution algorithm {exec_algorithm_id} with trader {}",
            self.trader_id
        );

        Ok((exec_algorithm_id, event))
    }

    /// Tracks an execution algorithm that is already in the global registries, and installs its
    /// runtime wiring: the `{id}.execute` endpoint and the hooks that restore and clean up its
    /// strategy subscriptions.
    ///
    /// The generic parameter `T` must match the concrete type stored in the global component and
    /// actor registries so that the typed handlers can retrieve it.
    ///
    /// # Errors
    ///
    /// Returns an error if the execution algorithm ID is already tracked by this trader.
    pub fn add_exec_algorithm_id_with_wiring<T>(
        &mut self,
        exec_algorithm_id: ExecAlgorithmId,
    ) -> anyhow::Result<()>
    where
        T: ExecutionAlgorithm + ExecutionAlgorithmNative + Component + Debug + 'static,
    {
        self.ensure_not_trader_component_id(ComponentId::from(exec_algorithm_id))?;

        if self.exec_algorithm_ids.contains(&exec_algorithm_id) {
            anyhow::bail!("Execution algorithm '{exec_algorithm_id}' is already tracked by trader");
        }

        // Register the {id}.execute endpoint so the order manager can
        // route TradingCommands to this algorithm via msgbus::send_any
        let actor_id = exec_algorithm_id.inner();
        let restore_actor_id = actor_id;
        let restore_fn: ExecutionAlgorithmSubscriptionFn = Box::new(move || {
            let Some(entry) = ActorEntry::<T>::find(&restore_actor_id) else {
                anyhow::bail!(
                    "Execution algorithm {restore_actor_id} not found while restoring subscriptions"
                );
            };

            entry.step(|algo| {
                let mut strategy_ids = {
                    let cache = algo.exec_algorithm_core_mut().cache_ref();
                    cache
                        .orders_for_exec_algorithm(&exec_algorithm_id, None, None, None, None, None)
                        .into_iter()
                        .filter(|order| {
                            !order.is_closed()
                                && order.exec_algorithm_id() == Some(exec_algorithm_id)
                        })
                        .map(|order| order.strategy_id())
                        .collect::<Vec<_>>()
                };

                strategy_ids.sort_unstable();
                strategy_ids.dedup();

                for strategy_id in strategy_ids {
                    ExecutionAlgorithmSubscriptionBinding::binding_subscribe_to_strategy_events(
                        algo,
                        strategy_id,
                    );
                }
            })?;

            Ok(())
        });
        let cleanup_actor_id = actor_id;
        let cleanup_fn: ExecutionAlgorithmSubscriptionFn = Box::new(move || {
            let Some(entry) = ActorEntry::<T>::find(&cleanup_actor_id) else {
                anyhow::bail!(
                    "Execution algorithm {cleanup_actor_id} not found while cleaning subscriptions"
                );
            };

            entry.step(
                ExecutionAlgorithmUnsubscribeBinding::binding_unsubscribe_all_strategy_events,
            )?;
            Ok(())
        });
        let endpoint: Ustr = format!("{exec_algorithm_id}.execute").into();

        let handler = ShareableMessageHandler::from_typed(move |command: &TradingCommand| {
            let Some(entry) = ActorEntry::<T>::find(&actor_id) else {
                log::error!("Execution algorithm {actor_id} not found in registry");
                return;
            };

            if let Err(e) = T::run_execute(&entry, command.clone()) {
                log::error!("Error executing command on algorithm {actor_id}: {e}");
            }
        });
        msgbus::register_any(endpoint.into(), handler);

        self.exec_algorithm_ids.push(exec_algorithm_id);
        self.shutdown_checks.insert(exec_algorithm_id, |id| {
            let entry = ActorEntry::<T>::find(&id)
                .ok_or_else(|| anyhow::anyhow!("Execution algorithm {id} not found"))?;
            entry.step(|algo| algo.check_shutdown())?
        });

        self.exec_algorithm_restore_fns
            .insert(exec_algorithm_id, restore_fn);
        self.exec_algorithm_cleanup_fns
            .insert(exec_algorithm_id, cleanup_fn);
        self.reset_callbacks.insert(
            ComponentId::from(exec_algorithm_id),
            ResetCallbacks {
                check_backtest: None,
                reset_backtest: Self::reset_backtest_exec_algorithm::<T>,
                reset_algorithm: Some(reset_registered::<T>),
            },
        );

        log::debug!(
            "Added execution algorithm '{exec_algorithm_id}' to trader {} with its execute endpoint",
            self.trader_id
        );

        Ok(())
    }

    fn check_backtest_strategy_reset<T>(id: Ustr) -> anyhow::Result<()>
    where
        T: Strategy + StrategyNative + DataActorNative + Debug + 'static,
    {
        let Some(entry) = ActorEntry::<T>::find(&id) else {
            anyhow::bail!("Strategy {id} not found while checking backtest reset");
        };

        entry.step(|strategy| {
            drop(strategy.try_clock_mut()?);
            strategy.strategy_core().check_backtest_reset()
        })?
    }

    fn reset_backtest_strategy<T>(id: Ustr) -> anyhow::Result<()>
    where
        T: Strategy + StrategyNative + DataActorNative + Debug + 'static,
    {
        let Some(entry) = ActorEntry::<T>::find(&id) else {
            anyhow::bail!("Strategy {id} not found while resetting backtest state");
        };

        entry.step(|strategy| strategy.strategy_core_mut().reset_backtest_state())?
    }

    fn reset_backtest_exec_algorithm<T>(id: Ustr) -> anyhow::Result<()>
    where
        T: ExecutionAlgorithm + ExecutionAlgorithmNative + Debug + 'static,
    {
        let Some(entry) = ActorEntry::<T>::find(&id) else {
            anyhow::bail!("Execution algorithm {id} not found while resetting backtest state");
        };

        entry.step(reset_state)?;

        Ok(())
    }

    /// Rejects a component ID this trader already tracks, whatever kind registered it.
    ///
    /// Lifecycle collections also cover externally registered components without trader-owned
    /// clocks. Reject collisions before replacing a clock, registry entry, or Python wrapper.
    fn ensure_not_trader_component_id(&self, component_id: ComponentId) -> anyhow::Result<()> {
        if component_id.inner() == self.component_id().inner() {
            anyhow::bail!(
                "Component {component_id} is reserved for trader {}",
                self.trader_id
            );
        }

        Ok(())
    }

    pub(crate) fn ensure_component_id_available(
        &self,
        component_id: ComponentId,
    ) -> anyhow::Result<()> {
        self.ensure_not_trader_component_id(component_id)?;

        let id = component_id.inner();
        let tracked = self.clocks.contains_key(&component_id)
            || self.actor_ids.iter().any(|actor_id| actor_id.inner() == id)
            || self
                .strategy_ids
                .iter()
                .any(|strategy_id| strategy_id.inner() == id)
            || self
                .exec_algorithm_ids
                .iter()
                .any(|exec_algorithm_id| exec_algorithm_id.inner() == id);

        if tracked {
            anyhow::bail!(
                "Component {component_id} is already registered with trader {}",
                self.trader_id
            );
        }

        Ok(())
    }

    /// Validates that the trader is in a valid state for actor and strategy registration.
    ///
    /// Actors and strategies can be added while the trader is `PreInitialized`, `Ready`,
    /// `Stopped`, or `Running`. This enables the [`Controller`](crate::controller::Controller)
    /// to add them at runtime.
    pub(crate) fn validate_actor_or_strategy_registration(&self) -> anyhow::Result<()> {
        match self.state {
            ComponentState::PreInitialized
            | ComponentState::Ready
            | ComponentState::Starting
            | ComponentState::Stopped
            | ComponentState::Running => Ok(()),
            ComponentState::Disposed => {
                anyhow::bail!("Cannot add components to disposed trader")
            }
            _ => anyhow::bail!("Cannot add components in current state: {}", self.state),
        }
    }

    /// Validates that the trader is in a valid state for execution algorithm registration.
    pub(crate) fn validate_exec_algorithm_registration(&self) -> anyhow::Result<()> {
        match self.state {
            ComponentState::PreInitialized | ComponentState::Ready | ComponentState::Stopped => {
                Ok(())
            }
            ComponentState::Running => {
                anyhow::bail!("Cannot add execution algorithms to running trader")
            }
            ComponentState::Disposed => {
                anyhow::bail!("Cannot add components to disposed trader")
            }
            _ => anyhow::bail!(
                "Cannot add execution algorithms in current state: {}",
                self.state
            ),
        }
    }

    /// Starts all registered components.
    ///
    /// # Errors
    ///
    /// Returns an error if any component fails to start.
    pub fn start_components(&mut self) -> anyhow::Result<()> {
        let mut restored = Vec::new();
        Self::start_registered_components(
            &self.actor_ids,
            &self.exec_algorithm_ids,
            &self.strategy_ids,
            &mut restored,
            || Ok(()),
            |id| self.restore_exec_algorithm_subscriptions(id),
        )
        .map_err(|e| self.start_error_with_rollback(&restored, e))
    }

    fn ensure_state(
        trader: &Rc<RefCell<Self>>,
        expected: ComponentState,
        operation: &str,
    ) -> anyhow::Result<()> {
        let state = trader.borrow().state();
        if state != expected {
            anyhow::bail!("Trader state changed from {expected} to {state} during {operation}");
        }

        Ok(())
    }

    pub(crate) fn initialize_with_callbacks(trader: &Rc<RefCell<Self>>) -> anyhow::Result<()> {
        let event = trader
            .borrow_mut()
            .apply_state_transition(ComponentTrigger::Initialize)?;
        publish_component_state_changed(&event);
        Ok(())
    }

    /// Starts the trader while releasing the trader borrow before component callbacks run.
    ///
    /// # Errors
    ///
    /// Returns an error if the trader state transition or any component startup fails.
    pub fn start_with_component_callbacks(trader: &Rc<RefCell<Self>>) -> anyhow::Result<()> {
        let start_event = trader
            .borrow_mut()
            .apply_state_transition(ComponentTrigger::Start)?;
        let startup_guard = TraderStartupGuard::enter(trader);
        publish_component_state_changed(&start_event);

        if let Err(e) = Self::ensure_state(trader, ComponentState::Starting, "startup") {
            drop(startup_guard);
            return Err(Self::cleanup_aborted_startup(trader, e));
        }

        let (actor_ids, strategy_ids, exec_algorithm_ids) = {
            let trader_ref = trader.borrow();
            (
                trader_ref.actor_ids.clone(),
                trader_ref.strategy_ids.clone(),
                trader_ref.exec_algorithm_ids.clone(),
            )
        };

        let mut restored = Vec::new();
        let start_result = Self::start_registered_components(
            &actor_ids,
            &exec_algorithm_ids,
            &strategy_ids,
            &mut restored,
            || Self::ensure_state(trader, ComponentState::Starting, "startup"),
            |id| trader.borrow().restore_exec_algorithm_subscriptions(id),
        );

        if let Err(e) = start_result {
            drop(startup_guard);

            let start_err = trader.borrow().start_error_with_rollback(&restored, e);
            return Err(Self::cleanup_aborted_startup(trader, start_err));
        }

        let running_event = {
            let mut trader_ref = trader.borrow_mut();
            let event = trader_ref.apply_state_transition(ComponentTrigger::StartCompleted)?;
            trader_ref.ts_started = Some(event.ts_event);
            event
        };

        publish_component_state_changed(&running_event);
        let running_check = Self::ensure_state(trader, ComponentState::Running, "startup");
        drop(startup_guard);

        if let Err(e) = running_check {
            return Err(Self::cleanup_aborted_startup(trader, e));
        }

        Ok(())
    }

    fn cleanup_aborted_startup(
        trader: &Rc<RefCell<Self>>,
        start_err: anyhow::Error,
    ) -> anyhow::Error {
        let state = trader.borrow().state();
        if state == ComponentState::Stopping {
            let stop_result = Self::stop_components_after_start_failure_for_callbacks(trader);
            let (complete_result, event) = trader.borrow_mut().apply_complete_stop(stop_result);
            if let Some(event) = event {
                publish_component_state_changed(&event);
            }

            if let Err(cleanup_err) = complete_result {
                return anyhow::anyhow!(
                    "{start_err:#}; failed to complete deferred stop: {cleanup_err:#}"
                );
            }
        } else if state != ComponentState::Starting
            && let Err(cleanup_err) =
                Self::stop_components_after_start_failure_for_callbacks(trader)
        {
            return anyhow::anyhow!(
                "{start_err:#}; failed to stop active components after aborted startup: \
                 {cleanup_err:#}"
            );
        }

        start_err
    }

    fn start_component_if_not_running(component_id: Ustr) -> anyhow::Result<()> {
        if component_state(&component_id)? == ComponentState::Running {
            return Ok(());
        }

        start_component(&component_id)
    }

    fn start_registered_components(
        actors: &[ActorId],
        algorithms: &[ExecAlgorithmId],
        strategies: &[StrategyId],
        restored: &mut Vec<ExecAlgorithmId>,
        mut check_continue: impl FnMut() -> anyhow::Result<()>,
        mut restore: impl FnMut(ExecAlgorithmId) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        for id in actors {
            check_continue()?;
            log::debug!("Starting actor {id}");
            Self::start_component_if_not_running(id.inner())?;
        }

        for &id in algorithms {
            check_continue()?;
            log::debug!("Starting execution algorithm {id}");

            if component_state(&id.inner())? != ComponentState::Running {
                restore(id)?;
                restored.push(id);
                start_component(&id.inner())?;
            }
        }

        for id in strategies {
            check_continue()?;
            log::debug!("Starting strategy {id}");
            Self::start_component_if_not_running(id.inner())?;
        }

        check_continue()?;

        Ok(())
    }

    fn restore_exec_algorithm_subscriptions(&self, id: ExecAlgorithmId) -> anyhow::Result<()> {
        if let Some(restore) = self.exec_algorithm_restore_fns.get(&id) {
            restore()?;
        }
        Ok(())
    }

    fn cleanup_exec_algorithm_subscriptions(
        &self,
        exec_algorithm_id: ExecAlgorithmId,
    ) -> anyhow::Result<()> {
        if let Some(cleanup_fn) = self.exec_algorithm_cleanup_fns.get(&exec_algorithm_id) {
            cleanup_fn()?;
        }
        Ok(())
    }

    fn cleanup_exec_algorithm_subscriptions_for(
        &self,
        exec_algorithm_ids: &[ExecAlgorithmId],
    ) -> anyhow::Result<()> {
        let mut errors = Vec::new();

        for exec_algorithm_id in exec_algorithm_ids {
            if let Err(e) = self.cleanup_exec_algorithm_subscriptions(*exec_algorithm_id) {
                errors.push(format!("{exec_algorithm_id}: {e:#}"));
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            anyhow::bail!("{}", errors.join("; "))
        }
    }

    fn start_error_with_rollback(
        &self,
        restored_exec_algorithm_ids: &[ExecAlgorithmId],
        start_err: anyhow::Error,
    ) -> anyhow::Error {
        match self.cleanup_exec_algorithm_subscriptions_for(restored_exec_algorithm_ids) {
            Ok(()) => start_err,
            Err(cleanup_err) => anyhow::anyhow!(
                "Failed to start trader components: {start_err:#}; \
                 failed to roll back restored subscriptions: {cleanup_err:#}"
            ),
        }
    }

    /// Stops all registered components.
    ///
    /// Stops strategies first, then execution algorithms and actors. If a managed stop defers
    /// until market exit completes, the last deferred strategy stops the algorithms and actors.
    /// After a fatal callback dispatch failure, this cancels active market exits and GTD expiry
    /// timers and stops strategies immediately. Open orders and positions can remain.
    ///
    /// # Errors
    ///
    /// Returns an error if an immediate stop fails. Deferred stops report errors through the active
    /// market exit error collector and the log.
    pub fn stop_components(&mut self) -> anyhow::Result<()> {
        let stop = self.prepare_shutdown();
        stop()
    }

    /// Stops all registered components while releasing the trader borrow before callbacks.
    ///
    /// # Errors
    ///
    /// Returns an error if an immediate stop fails.
    #[doc(hidden)]
    pub fn stop_components_with_callbacks(trader: &Rc<RefCell<Self>>) -> anyhow::Result<()> {
        let stop = trader.borrow().prepare_shutdown();
        stop()
    }

    pub(crate) fn begin_shutdown(trader: &Rc<RefCell<Self>>) -> anyhow::Result<()> {
        let event = trader
            .borrow_mut()
            .apply_state_transition(ComponentTrigger::Stop)?;
        publish_component_state_changed(&event);

        if let Err(e) = Self::ensure_state(trader, ComponentState::Stopping, "shutdown") {
            if let Err(cleanup_err) =
                Self::stop_components_after_start_failure_for_callbacks(trader)
            {
                anyhow::bail!(
                    "{e:#}; failed to stop active components after interrupted shutdown: \
                     {cleanup_err:#}"
                );
            }

            return Err(e);
        }

        let stop = trader.borrow().prepare_shutdown();

        stop()
    }

    pub(crate) fn stop_with_callbacks(trader: &Rc<RefCell<Self>>) -> anyhow::Result<()> {
        let stop_event = trader
            .borrow_mut()
            .apply_state_transition(ComponentTrigger::Stop)?;
        publish_component_state_changed(&stop_event);

        if let Err(e) = Self::ensure_state(trader, ComponentState::Stopping, "shutdown") {
            if let Err(cleanup_err) =
                Self::stop_components_after_start_failure_for_callbacks(trader)
            {
                anyhow::bail!(
                    "{e:#}; failed to stop active components after interrupted shutdown: \
                     {cleanup_err:#}"
                );
            }

            return Err(e);
        }

        let stop = trader.borrow().prepare_shutdown();
        let stop_result = stop();

        let (result, event) = {
            let mut trader = trader.borrow_mut();
            if trader.state() == ComponentState::Stopping {
                trader.apply_complete_stop(stop_result)
            } else {
                (stop_result, None)
            }
        };

        if let Some(event) = event {
            publish_component_state_changed(&event);
        }

        result
    }

    fn prepare_shutdown(&self) -> impl FnOnce() -> anyhow::Result<()> + use<> {
        let strategies = self.strategy_stops();
        let stop = self.prepare_dependency_stop();
        move || {
            let mut errors = Self::stop_strategies(strategies, Some(&stop));
            if let Err(e) = stop(None) {
                errors.push(e.to_string());
            }

            Self::stop_result(&errors)
        }
    }

    fn prepare_dependency_stop(&self) -> StopDependencies {
        let ids = self.strategy_ids.clone();
        let algorithms = self.exec_algorithm_ids.clone();
        let actors = self.actor_ids.clone();
        let checks = self.shutdown_checks.clone();

        Rc::new(move |finished| {
            if ids.iter().any(|id| {
                Some(id.inner()) != finished.map(|actor| actor.inner())
                    && Self::strategy_pending(*id)
            }) {
                return Ok(());
            }

            Self::stop_dependencies(&algorithms, &actors, &checks)
        })
    }

    fn strategy_stops(&self) -> Vec<(StrategyId, StrategyStopFn)> {
        self.strategy_ids
            .iter()
            .map(|id| (*id, self.strategy_stop_fns[id]))
            .collect()
    }

    /// Returns whether a collected timer must be skipped after replay stops.
    ///
    /// # Errors
    ///
    /// Returns an error if a strategy is busy.
    pub fn is_replay_timer(&self, component: ComponentId, name: Ustr) -> anyhow::Result<bool> {
        if let Some((_, stop)) = self
            .strategy_stop_fns
            .iter()
            .find(|(id, _)| id.inner() == component.inner())
        {
            return stop(component.inner(), StrategyStop::IsUserTimer(name));
        }

        Ok(!self
            .exec_algorithm_ids
            .iter()
            .any(|id| id.inner() == component.inner()))
    }

    pub(crate) fn finish_shutdown(
        trader: &Rc<RefCell<Self>>,
        deadline_elapsed: bool,
    ) -> anyhow::Result<()> {
        let (strategies, stop) = {
            let trader = trader.borrow();
            let mut strategies = trader.strategy_stops();
            strategies.retain(|(id, _)| Self::strategy_pending(*id));
            let remaining = !strategies.is_empty()
                || trader
                    .actor_ids
                    .iter()
                    .any(|id| Self::component_is_active(id.inner()))
                || trader
                    .exec_algorithm_ids
                    .iter()
                    .any(|id| Self::component_is_active(id.inner()));

            (
                strategies,
                remaining.then(|| trader.prepare_dependency_stop()),
            )
        };

        let mut errors = Vec::new();

        if deadline_elapsed && callback_failure().is_none() {
            for (id, _) in &strategies {
                errors.push(format!(
                    "strategy {id} did not stop before the shutdown deadline"
                ));
            }
        }

        errors.extend(Self::stop_strategies(strategies, None));
        if let Some(stop) = stop
            && let Err(e) = stop(None)
        {
            errors.push(e.to_string());
        }

        let result = Self::stop_result(&errors);

        let (result, event) = {
            let mut trader = trader.borrow_mut();
            if trader.state() == ComponentState::Stopping {
                trader.apply_complete_stop(result)
            } else {
                (result, None)
            }
        };

        if let Some(event) = event {
            publish_component_state_changed(&event);
        }

        result
    }

    fn strategy_pending(id: StrategyId) -> bool {
        match component_state(&id.inner()) {
            Ok(state) => matches!(state, ComponentState::Running | ComponentState::Degraded),
            // A registered strategy may still be running a hook under exclusive access
            Err(_) => nautilus_common::component::get_component(&id.inner()).is_some(),
        }
    }

    fn component_is_active(id: Ustr) -> bool {
        matches!(
            component_state(&id),
            Ok(ComponentState::Running | ComponentState::Degraded)
        )
    }

    fn stop_strategies(
        strategies: Vec<(StrategyId, StrategyStopFn)>,
        dependencies: Option<&StopDependencies>,
    ) -> Vec<String> {
        let mut errors = Vec::new();

        for (strategy_id, stop_fn) in strategies {
            if dependencies.is_none() && !Self::strategy_pending(strategy_id) {
                continue;
            }

            log::debug!("Stopping strategy {strategy_id}");

            let mode = if dependencies.is_none() || callback_failure().is_some() {
                StrategyStop::Force
            } else {
                StrategyStop::Normal(dependencies.cloned())
            };

            if nautilus_common::component::get_component(&strategy_id.inner()).is_none() {
                continue;
            }

            let stop = stop_fn(strategy_id.inner(), mode);
            let result = match stop {
                Ok(true) => Self::stop_component_if_active(strategy_id.inner()),
                Ok(false) => Ok(()),
                Err(e) => Err(e),
            };

            if let Err(e) = result {
                errors.push(format!("strategy {strategy_id}: {e:#}"));
            }
        }

        errors
    }

    fn stop_dependencies(
        algorithms: &[ExecAlgorithmId],
        actors: &[ActorId],
        checks: &ShutdownChecks,
    ) -> anyhow::Result<()> {
        let mut errors = Vec::new();

        for exec_algorithm_id in algorithms {
            if nautilus_common::component::get_component(&exec_algorithm_id.inner()).is_none() {
                continue;
            }

            if !matches!(
                callback_failure(),
                Some(CallbackDispatchError::RuntimeUnwound)
            ) && let Some(check) = checks.get(exec_algorithm_id)
                && let Err(e) = check(exec_algorithm_id.inner())
            {
                errors.push(format!("execution algorithm {exec_algorithm_id}: {e:#}"));
            }

            log::debug!("Stopping execution algorithm {exec_algorithm_id}");

            if let Err(e) = Self::stop_component_if_active(exec_algorithm_id.inner()) {
                errors.push(format!("execution algorithm {exec_algorithm_id}: {e:#}"));
            }
        }

        for actor_id in actors {
            if nautilus_common::component::get_component(&actor_id.inner()).is_none() {
                continue;
            }

            log::debug!("Stopping actor {actor_id}");

            if let Err(e) = Self::stop_component_if_active(actor_id.inner()) {
                errors.push(format!("actor {actor_id}: {e:#}"));
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            anyhow::bail!("{}", errors.join("; "))
        }
    }

    fn stop_result(errors: &[String]) -> anyhow::Result<()> {
        if errors.is_empty() {
            Ok(())
        } else {
            anyhow::bail!("Failed to stop trader components: {}", errors.join("; "))
        }
    }

    pub(crate) fn stop_after_start_failure_with_callbacks(
        trader: &Rc<RefCell<Self>>,
    ) -> anyhow::Result<()> {
        let stop_event = trader
            .borrow_mut()
            .apply_state_transition(ComponentTrigger::Stop)?;
        publish_component_state_changed(&stop_event);

        if let Err(e) = Self::ensure_state(trader, ComponentState::Stopping, "shutdown") {
            if let Err(cleanup_err) =
                Self::stop_components_after_start_failure_for_callbacks(trader)
            {
                anyhow::bail!(
                    "{e:#}; failed to stop active components after interrupted shutdown: \
                     {cleanup_err:#}"
                );
            }

            return Err(e);
        }

        let stop_result = Self::stop_components_after_start_failure_for_callbacks(trader);

        let (result, event) = trader.borrow_mut().apply_complete_stop(stop_result);
        if let Some(event) = event {
            publish_component_state_changed(&event);
        }

        result
    }

    pub(crate) fn stop_components_after_start_failure_for_callbacks(
        trader: &Rc<RefCell<Self>>,
    ) -> anyhow::Result<()> {
        let (strategy_ids, exec_algorithm_ids, actor_ids, shutdown_checks) = {
            let trader_ref = trader.borrow();

            (
                trader_ref.strategy_ids.clone(),
                trader_ref.exec_algorithm_ids.clone(),
                trader_ref.actor_ids.clone(),
                trader_ref.shutdown_checks.clone(),
            )
        };

        let mut errors = Vec::new();

        for strategy_id in &strategy_ids {
            if get_component(&strategy_id.inner()).is_none() {
                continue;
            }

            log::debug!("Stopping strategy {strategy_id} after startup failure");

            if let Err(e) = Self::stop_component_if_active(strategy_id.inner()) {
                errors.push(format!("strategy {strategy_id}: {e:#}"));
            }
        }

        if let Err(e) = Self::stop_dependencies(&exec_algorithm_ids, &actor_ids, &shutdown_checks) {
            errors.push(e.to_string());
        }

        if let Err(e) = trader
            .borrow()
            .cleanup_exec_algorithm_subscriptions_for(&exec_algorithm_ids)
        {
            errors.push(format!("execution algorithm subscription cleanup: {e:#}"));
        }

        if errors.is_empty() {
            Ok(())
        } else {
            anyhow::bail!(
                "Failed to stop one or more trader components after startup failure: {}",
                errors.join("; ")
            )
        }
    }

    pub(crate) fn reset_with_callbacks(trader: &Rc<RefCell<Self>>) -> anyhow::Result<()> {
        Self::reset_components_for_callbacks(trader, &AHashMap::new())
    }

    /// Resets the trader for a backtest replay while releasing the trader borrow before callbacks.
    ///
    /// # Errors
    ///
    /// Returns an error if framework state cannot be cleared or the trader's reset fails.
    #[doc(hidden)]
    pub fn reset_backtest_with_callbacks(trader: &Rc<RefCell<Self>>) -> anyhow::Result<()> {
        let mut prepared_algorithms = AHashMap::new();
        trader.borrow().prepare_backtest_state(|id| {
            if let Some(generation) = actor_lifecycle_generation(&id.inner()) {
                prepared_algorithms.insert(id, generation);
            }
        })?;

        Self::reset_components_for_callbacks(trader, &prepared_algorithms)
    }

    fn reset_components_for_callbacks(
        trader: &Rc<RefCell<Self>>,
        prepared_algorithms: &AHashMap<ComponentId, u64>,
    ) -> anyhow::Result<()> {
        let reset_event = trader
            .borrow_mut()
            .apply_state_transition(ComponentTrigger::Reset)?;
        publish_component_state_changed(&reset_event);

        Self::ensure_state(trader, ComponentState::Resetting, "reset")?;

        let (actor_ids, strategy_ids, exec_algorithm_ids, reset_callbacks) = {
            let trader_ref = trader.borrow();

            let reset_callbacks = trader_ref
                .exec_algorithm_ids
                .iter()
                .filter_map(|id| {
                    let comp_id = ComponentId::from(*id);
                    trader_ref
                        .reset_callbacks
                        .get(&comp_id)
                        .and_then(|c| c.reset_algorithm)
                        .map(|cb| (comp_id, cb))
                })
                .collect::<AHashMap<_, _>>();

            (
                trader_ref.actor_ids.clone(),
                trader_ref.strategy_ids.clone(),
                trader_ref.exec_algorithm_ids.clone(),
                reset_callbacks,
            )
        };

        for actor_id in &actor_ids {
            Self::ensure_state(trader, ComponentState::Resetting, "reset")?;

            if !trader.borrow().actor_ids.contains(actor_id) {
                continue;
            }

            log::debug!("Resetting actor {actor_id}");
            reset_component(&actor_id.inner())?;
        }

        for strategy_id in &strategy_ids {
            Self::ensure_state(trader, ComponentState::Resetting, "reset")?;

            if !trader.borrow().strategy_ids.contains(strategy_id) {
                continue;
            }

            log::debug!("Resetting strategy {strategy_id}");
            reset_component(&strategy_id.inner())?;
        }

        for exec_algorithm_id in &exec_algorithm_ids {
            Self::ensure_state(trader, ComponentState::Resetting, "reset")?;

            if !trader
                .borrow()
                .exec_algorithm_ids
                .contains(exec_algorithm_id)
            {
                continue;
            }

            log::debug!("Resetting execution algorithm {exec_algorithm_id}");
            let id = ComponentId::from(*exec_algorithm_id);
            if let Some(reset) = reset_callbacks.get(&id) {
                reset(id.inner(), prepared_algorithms.get(&id).copied())?;
            } else {
                reset_component(&id.inner())?;
            }
        }

        let done_event = {
            let mut trader_ref = trader.borrow_mut();
            let event = trader_ref.apply_state_transition(ComponentTrigger::ResetCompleted)?;
            trader_ref.ts_started = None;
            trader_ref.ts_stopped = None;
            event
        };

        publish_component_state_changed(&done_event);

        Ok(())
    }

    pub(crate) fn dispose_with_callbacks(trader: &Rc<RefCell<Self>>) -> anyhow::Result<()> {
        let state = trader.borrow().state();
        match state {
            ComponentState::Disposed => return Ok(()),
            // A faulted trader cannot enter the disposal transition again
            ComponentState::Faulted => return Self::dispose_components_with_callbacks(trader),
            _ => {}
        }

        let dispose_event = trader
            .borrow_mut()
            .apply_state_transition(ComponentTrigger::Dispose)?;
        publish_component_state_changed(&dispose_event);

        if let Err(e) = Self::ensure_state(trader, ComponentState::Disposing, "disposal") {
            if let Err(cleanup_err) = Self::dispose_components_with_callbacks(trader) {
                anyhow::bail!(
                    "{e:#}; failed to dispose components after interrupted disposal: \
                     {cleanup_err:#}"
                );
            }

            return Err(e);
        }

        let dispose_result = Self::dispose_components_with_callbacks(trader);
        if let Err(e) = dispose_result {
            if trader.borrow().state() == ComponentState::Disposing {
                let faulting = trader
                    .borrow_mut()
                    .apply_state_transition(ComponentTrigger::Fault);

                match faulting {
                    Ok(event) => publish_component_state_changed(&event),
                    Err(fault_err) => {
                        log::error!("Failed to fault trader after disposal error: {fault_err}");
                    }
                }

                if trader.borrow().state() == ComponentState::Faulting {
                    let faulted = trader
                        .borrow_mut()
                        .apply_state_transition(ComponentTrigger::FaultCompleted);

                    match faulted {
                        Ok(event) => publish_component_state_changed(&event),
                        Err(fault_err) => {
                            log::error!(
                                "Failed to complete trader fault transition after disposal \
                                 error: {fault_err}"
                            );
                        }
                    }
                }
            }

            return Err(e);
        }

        Self::ensure_state(trader, ComponentState::Disposing, "disposal")?;

        let disposed = trader
            .borrow_mut()
            .apply_state_transition(ComponentTrigger::DisposeCompleted)?;
        publish_component_state_changed(&disposed);

        Ok(())
    }

    fn dispose_components_with_callbacks(trader: &Rc<RefCell<Self>>) -> anyhow::Result<()> {
        let (actor_ids, strategy_ids, exec_algorithm_ids) = {
            let trader_ref = trader.borrow();

            (
                trader_ref.actor_ids.clone(),
                trader_ref.strategy_ids.clone(),
                trader_ref.exec_algorithm_ids.clone(),
            )
        };

        let mut errors = Vec::new();
        Self::retire_components_with_callbacks(
            trader,
            actor_ids,
            Self::retire_actor_with_callbacks,
            &mut errors,
        );
        Self::retire_components_with_callbacks(
            trader,
            strategy_ids,
            Self::retire_strategy_with_callbacks,
            &mut errors,
        );
        Self::retire_components_with_callbacks(
            trader,
            exec_algorithm_ids,
            Self::retire_exec_algorithm_with_callbacks,
            &mut errors,
        );

        trader.borrow_mut().clear_orphan_clocks();

        if errors.is_empty() {
            Ok(())
        } else {
            anyhow::bail!("Failed to dispose trader components: {}", errors.join("; "))
        }
    }

    fn retire_components_with_callbacks<I>(
        trader: &Rc<RefCell<Self>>,
        ids: Vec<I>,
        retire: fn(&Rc<RefCell<Self>>, I) -> anyhow::Result<()>,
        errors: &mut Vec<String>,
    ) where
        I: Copy + Into<ComponentId>,
    {
        for id in ids {
            let component = id.into();
            let state = component_state(&component.inner());
            log::debug!("Disposing component {component}");

            if let Err(e) = retire(trader, id) {
                errors.push(format!("{component}: {e:#}"));
                if state.is_ok_and(|state| state != ComponentState::Faulted)
                    && component_state(&component.inner()).ok() == Some(ComponentState::Faulted)
                    && let Err(e) = retire(trader, id)
                {
                    errors.push(format!("{component} retirement: {e:#}"));
                }
            }
        }
    }

    fn retire_actor_with_callbacks(
        trader: &Rc<RefCell<Self>>,
        actor_id: ActorId,
    ) -> anyhow::Result<()> {
        if !trader.borrow().actor_ids.contains(&actor_id) {
            return Ok(());
        }

        Self::dispose_registered_component(actor_id.inner())?;
        trader.borrow_mut().cleanup_actor_registration(actor_id);
        Ok(())
    }

    fn retire_strategy_with_callbacks(
        trader: &Rc<RefCell<Self>>,
        strategy_id: StrategyId,
    ) -> anyhow::Result<()> {
        if !trader.borrow().strategy_ids.contains(&strategy_id) {
            return Ok(());
        }

        trader.borrow().check_strategy_cache_writable()?;
        Self::dispose_registered_component(strategy_id.inner())?;
        trader
            .borrow_mut()
            .cleanup_strategy_registration(strategy_id)
    }

    fn retire_exec_algorithm_with_callbacks(
        trader: &Rc<RefCell<Self>>,
        exec_algorithm_id: ExecAlgorithmId,
    ) -> anyhow::Result<()> {
        if !trader
            .borrow()
            .exec_algorithm_ids
            .contains(&exec_algorithm_id)
        {
            return Ok(());
        }

        Self::dispose_registered_component(exec_algorithm_id.inner())?;
        trader
            .borrow_mut()
            .cleanup_exec_algorithm_registration(exec_algorithm_id)
    }

    /// Stops a partially started trader without deferring managed strategy shutdown.
    ///
    /// # Errors
    ///
    /// Returns an error if the trader transition or any component stop fails. All registered
    /// components still receive a stop attempt before the error is returned.
    pub fn stop_after_start_failure(&mut self) -> anyhow::Result<()> {
        self.transition_state(ComponentTrigger::Stop)?;

        let stop_result = self.stop_components_after_start_failure();
        self.complete_stop(stop_result)
    }

    fn apply_state_transition(
        &mut self,
        trigger: ComponentTrigger,
    ) -> anyhow::Result<ComponentStateChanged> {
        let next_state = self.state.transition(&trigger)?;
        let clock = self.clock_factory.clock();
        let ts_now = clock
            .try_borrow()
            .map_err(|_| anyhow::anyhow!("Clock is already mutably borrowed"))?
            .timestamp_ns();
        ensure_component_state_bus_available()?;

        self.state = next_state;
        log::info!("{}", self.state.variant_name());

        Ok(ComponentStateChanged::new(
            self.trader_id,
            self.component_id().inner(),
            Ustr::from(stringify!(Trader)),
            self.state,
            IndexMap::new(),
            UUID4::new(),
            ts_now,
            ts_now,
        ))
    }

    fn apply_complete_stop(
        &mut self,
        stop_result: anyhow::Result<()>,
    ) -> (anyhow::Result<()>, Option<ComponentStateChanged>) {
        if self.start_in_progress && stop_result.is_err() {
            return (stop_result, None);
        }

        let transition_result = self.apply_state_transition(ComponentTrigger::StopCompleted);
        let (transition_status, event) = match transition_result {
            Ok(event) => {
                self.ts_stopped = Some(event.ts_event);
                (Ok(()), Some(event))
            }
            Err(e) => (Err(e), None),
        };

        let result = match (stop_result, transition_status) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(stop_err), Ok(())) => Err(stop_err),
            (Ok(()), Err(transition_err)) => Err(transition_err),
            (Err(stop_err), Err(transition_err)) => Err(anyhow::anyhow!(
                "Failed to stop trader components: {stop_err}; failed to complete trader stop: \
                 {transition_err}"
            )),
        };

        (result, event)
    }

    fn complete_stop(&mut self, stop_result: anyhow::Result<()>) -> anyhow::Result<()> {
        let (result, event) = self.apply_complete_stop(stop_result);
        if let Some(event) = event {
            publish_component_state_changed(&event);
        }

        result
    }

    fn stop_components_after_start_failure(&self) -> anyhow::Result<()> {
        let mut errors = Vec::new();

        for strategy_id in &self.strategy_ids {
            log::debug!("Stopping strategy {strategy_id} after startup failure");

            if let Err(e) = Self::stop_component_if_active(strategy_id.inner()) {
                errors.push(format!("strategy {strategy_id}: {e:#}"));
            }
        }

        if let Err(e) = Self::stop_dependencies(
            &self.exec_algorithm_ids,
            &self.actor_ids,
            &self.shutdown_checks,
        ) {
            errors.push(e.to_string());
        }

        if let Err(e) = self.cleanup_exec_algorithm_subscriptions_for(&self.exec_algorithm_ids) {
            errors.push(format!("execution algorithm subscription cleanup: {e:#}"));
        }

        if errors.is_empty() {
            Ok(())
        } else {
            anyhow::bail!(
                "Failed to stop one or more trader components after startup failure: {}",
                errors.join("; ")
            )
        }
    }

    fn stop_component_if_active(component_id: Ustr) -> anyhow::Result<()> {
        if !matches!(
            component_state(&component_id)?,
            ComponentState::Starting | ComponentState::Running | ComponentState::Degraded
        ) {
            return Ok(());
        }

        stop_component(&component_id)
    }

    /// Checks component clocks and strategy order factories before stopping components.
    ///
    /// # Errors
    ///
    /// Returns an error if a clock, strategy, or order factory cannot be accessed.
    pub fn check_backtest_reset(&self) -> anyhow::Result<()> {
        for (component_id, clock) in &self.clocks {
            drop(Self::clock_for_reset(*component_id, clock)?);
        }

        for (id, callbacks) in &self.reset_callbacks {
            Self::check_backtest_component_borrow(id.inner())?;

            if let Some(check) = callbacks.check_backtest {
                check(id.inner())?;
            }
        }

        Ok(())
    }

    /// Clears framework-owned backtest state before component reset hooks run.
    ///
    /// Call after stopping the trader and clearing the order cache. To clear state and run the
    /// hooks in one operation, call `reset_backtest`.
    ///
    /// # Errors
    ///
    /// Returns an error if a component, clock, or order factory cannot be accessed.
    pub fn reset_backtest_state(&self) -> anyhow::Result<()> {
        self.prepare_backtest_state(|_| {})
    }

    fn prepare_backtest_state(
        &self,
        mut algorithm_prepared: impl FnMut(ComponentId),
    ) -> anyhow::Result<()> {
        for (component_id, clock) in &self.clocks {
            Self::clock_for_reset(*component_id, clock)?.reset();
        }

        for (id, callbacks) in &self.reset_callbacks {
            Self::check_backtest_component_borrow(id.inner())?;
            (callbacks.reset_backtest)(id.inner())?;

            if callbacks.reset_algorithm.is_some() {
                algorithm_prepared(*id);
            }
        }

        Ok(())
    }

    fn check_backtest_component_borrow(id: Ustr) -> anyhow::Result<()> {
        anyhow::ensure!(
            !with_component_registry(|registry| registry.is_borrowed(&id)),
            "Component '{id}' is already mutably borrowed"
        );
        Ok(())
    }

    fn clock_for_reset(
        id: ComponentId,
        clock: &RefCell<dyn Clock>,
    ) -> anyhow::Result<RefMut<'_, dyn Clock>> {
        clock
            .try_borrow_mut()
            .map_err(|e| anyhow::anyhow!("Cannot reset clock for {id}: {e}"))
    }

    /// Resets all registered components.
    ///
    /// # Errors
    ///
    /// Returns an error if any component fails to reset.
    pub fn reset_components(&mut self) -> anyhow::Result<()> {
        self.reset_components_with_prepared_state(&AHashMap::new())
    }

    /// Resets the trader for a backtest replay.
    ///
    /// Call after stopping the trader and clearing the order cache. The trader clears execution
    /// algorithm state before any component reset hooks run. A separate reset during a hook
    /// invalidates the early preparation for that algorithm.
    ///
    /// # Errors
    ///
    /// Returns an error if framework state cannot be cleared or the trader's reset fails.
    #[doc(hidden)]
    pub fn reset_backtest(&mut self) -> anyhow::Result<()> {
        let mut prepared_algorithms = AHashMap::new();
        self.prepare_backtest_state(|id| {
            if let Some(generation) = actor_lifecycle_generation(&id.inner()) {
                prepared_algorithms.insert(id, generation);
            }
        })?;

        self.transition_state(ComponentTrigger::Reset)?;
        self.on_reset(&prepared_algorithms)?;
        self.transition_state(ComponentTrigger::ResetCompleted)
    }

    fn reset_components_with_prepared_state(
        &self,
        prepared_algorithms: &AHashMap<ComponentId, u64>,
    ) -> anyhow::Result<()> {
        for actor_id in &self.actor_ids {
            log::debug!("Resetting actor {actor_id}");
            reset_component(&actor_id.inner())?;
        }

        for strategy_id in &self.strategy_ids {
            log::debug!("Resetting strategy {strategy_id}");
            reset_component(&strategy_id.inner())?;
        }

        for exec_algorithm_id in &self.exec_algorithm_ids {
            log::debug!("Resetting execution algorithm {exec_algorithm_id}");
            let id = ComponentId::from(*exec_algorithm_id);
            let reset_algorithm = self
                .reset_callbacks
                .get(&id)
                .and_then(|c| c.reset_algorithm);

            if let Some(reset) = reset_algorithm {
                reset(id.inner(), prepared_algorithms.get(&id).copied())?;
            } else {
                reset_component(&id.inner())?;
            }
        }

        Ok(())
    }

    /// Disposes of all registered components.
    ///
    /// # Errors
    ///
    /// Returns an error if any component fails to dispose or retire. Attempts every component
    /// before returning.
    pub fn dispose_components(&mut self) -> anyhow::Result<()> {
        let mut errors = Vec::new();
        self.retire_components(self.actor_ids.clone(), Self::retire_actor, &mut errors);
        self.retire_components(
            self.strategy_ids.clone(),
            Self::retire_strategy,
            &mut errors,
        );
        self.retire_components(
            self.exec_algorithm_ids.clone(),
            Self::retire_exec_algorithm,
            &mut errors,
        );

        self.clear_orphan_clocks();

        if errors.is_empty() {
            Ok(())
        } else {
            anyhow::bail!("Failed to dispose trader components: {}", errors.join("; "))
        }
    }

    fn clear_orphan_clocks(&mut self) {
        if self.actor_ids.is_empty()
            && self.strategy_ids.is_empty()
            && self.exec_algorithm_ids.is_empty()
        {
            // Clocks created for components which never completed registration
            for clock in self.clocks.values() {
                clock.borrow_mut().cancel_timers();
            }

            self.clocks.clear();
            self.clocks_snapshot.take();
        }
    }

    fn retire_components<I>(
        &mut self,
        ids: Vec<I>,
        retire: fn(&mut Self, I) -> anyhow::Result<()>,
        errors: &mut Vec<String>,
    ) where
        I: Copy + Into<ComponentId>,
    {
        for id in ids {
            let component = id.into();
            let state = component_state(&component.inner());
            log::debug!("Disposing component {component}");

            if let Err(e) = retire(self, id) {
                errors.push(format!("{component}: {e:#}"));

                // Faulted retirement releases the registration without rerunning on_dispose
                if state.is_ok_and(|state| state != ComponentState::Faulted)
                    && component_state(&component.inner()).ok() == Some(ComponentState::Faulted)
                    && let Err(e) = retire(self, id)
                {
                    errors.push(format!("{component} retirement: {e:#}"));
                }
            }
        }
    }

    /// Clears all registered strategies, disposing each and removing their clocks.
    ///
    /// # Errors
    ///
    /// Returns an error if any strategy fails to dispose or the cache is already borrowed.
    pub fn clear_strategies(&mut self) -> anyhow::Result<()> {
        for strategy_id in self.strategy_ids.clone() {
            log::debug!("Disposing strategy {strategy_id}");
            self.retire_strategy(strategy_id)?;
        }

        Ok(())
    }

    /// Clears all registered strategies while releasing the trader borrow before callbacks.
    ///
    /// # Errors
    ///
    /// Returns an error if any strategy fails to dispose or the cache is already borrowed.
    #[doc(hidden)]
    pub fn clear_strategies_with_callbacks(trader: &Rc<RefCell<Self>>) -> anyhow::Result<()> {
        let strategy_ids = trader.borrow().strategy_ids.clone();
        for strategy_id in strategy_ids {
            log::debug!("Disposing strategy {strategy_id}");
            Self::retire_strategy_with_callbacks(trader, strategy_id)?;
        }

        Ok(())
    }

    /// Clears all registered actors, disposing each and removing their clocks.
    ///
    /// # Errors
    ///
    /// Returns an error if any actor fails to dispose.
    pub fn clear_actors(&mut self) -> anyhow::Result<()> {
        for actor_id in self.actor_ids.clone() {
            log::debug!("Disposing actor {actor_id}");
            Self::stop_before_disposal(actor_id.inner())?;
            self.retire_actor(actor_id)?;
        }

        Ok(())
    }

    /// Clears all registered actors while releasing the trader borrow before callbacks.
    ///
    /// # Errors
    ///
    /// Returns an error if any actor fails to dispose.
    #[doc(hidden)]
    pub fn clear_actors_with_callbacks(trader: &Rc<RefCell<Self>>) -> anyhow::Result<()> {
        let actor_ids = trader.borrow().actor_ids.clone();
        for actor_id in actor_ids {
            if !trader.borrow().actor_ids.contains(&actor_id) {
                continue;
            }

            log::debug!("Disposing actor {actor_id}");
            Self::stop_before_disposal(actor_id.inner())?;
            Self::retire_actor_with_callbacks(trader, actor_id)?;
        }

        Ok(())
    }

    /// Clears all registered execution algorithms, disposing each and removing their clocks.
    ///
    /// # Errors
    ///
    /// Returns an error if any execution algorithm fails to dispose.
    pub fn clear_exec_algorithms(&mut self) -> anyhow::Result<()> {
        for exec_algorithm_id in self.exec_algorithm_ids.clone() {
            log::debug!("Disposing execution algorithm {exec_algorithm_id}");
            self.retire_exec_algorithm(exec_algorithm_id)?;
        }

        Ok(())
    }

    /// Clears all registered execution algorithms while releasing the trader borrow before
    /// callbacks.
    ///
    /// # Errors
    ///
    /// Returns an error if any execution algorithm fails to dispose.
    #[doc(hidden)]
    pub fn clear_exec_algorithms_with_callbacks(trader: &Rc<RefCell<Self>>) -> anyhow::Result<()> {
        let exec_algorithm_ids = trader.borrow().exec_algorithm_ids.clone();
        for exec_algorithm_id in exec_algorithm_ids {
            log::debug!("Disposing execution algorithm {exec_algorithm_id}");
            Self::retire_exec_algorithm_with_callbacks(trader, exec_algorithm_id)?;
        }

        Ok(())
    }

    // -- Individual component management ----------------------------------------

    pub(crate) fn start_actor_with_callbacks(
        trader: &Rc<RefCell<Self>>,
        actor_id: ActorId,
    ) -> anyhow::Result<()> {
        if !trader.borrow().actor_ids.contains(&actor_id) {
            anyhow::bail!("Cannot start actor, {actor_id} not found");
        }

        start_component(&actor_id.inner())
    }

    pub(crate) fn stop_actor_with_callbacks(
        trader: &Rc<RefCell<Self>>,
        actor_id: ActorId,
    ) -> anyhow::Result<()> {
        if !trader.borrow().actor_ids.contains(&actor_id) {
            anyhow::bail!("Cannot stop actor, {actor_id} not found");
        }

        stop_component(&actor_id.inner())
    }

    pub(crate) fn remove_actor_with_callbacks(
        trader: &Rc<RefCell<Self>>,
        actor_id: ActorId,
    ) -> anyhow::Result<()> {
        let trader_id = {
            let trader_ref = trader.borrow();
            if !trader_ref.actor_ids.contains(&actor_id) {
                anyhow::bail!("Cannot remove actor, {actor_id} not found");
            }

            trader_ref.trader_id
        };

        Self::stop_before_disposal(actor_id.inner())?;
        Self::retire_actor_with_callbacks(trader, actor_id)?;

        log::info!("Removed actor {actor_id} from trader {trader_id}");
        Ok(())
    }

    pub(crate) fn start_strategy_with_callbacks(
        trader: &Rc<RefCell<Self>>,
        strategy_id: StrategyId,
    ) -> anyhow::Result<()> {
        if !trader.borrow().strategy_ids.contains(&strategy_id) {
            anyhow::bail!("Cannot start strategy, {strategy_id} not found");
        }

        start_component(&strategy_id.inner())
    }

    pub(crate) fn stop_strategy_with_callbacks(
        trader: &Rc<RefCell<Self>>,
        strategy_id: StrategyId,
    ) -> anyhow::Result<()> {
        let stop_fn = {
            let trader_ref = trader.borrow();
            if !trader_ref.strategy_ids.contains(&strategy_id) {
                anyhow::bail!("Cannot stop strategy, {strategy_id} not found");
            }

            trader_ref.strategy_stop_fns.get(&strategy_id).copied()
        };

        let should_proceed = stop_fn.map_or(Ok(true), |stop_fn| {
            stop_fn(strategy_id.inner(), StrategyStop::Normal(None))
        })?;

        if should_proceed {
            stop_component(&strategy_id.inner())?;
        }

        Ok(())
    }

    pub(crate) fn remove_strategy_with_callbacks(
        trader: &Rc<RefCell<Self>>,
        strategy_id: StrategyId,
    ) -> anyhow::Result<()> {
        let (trader_id, trader_state) = {
            let trader_ref = trader.borrow();
            if !trader_ref.strategy_ids.contains(&strategy_id) {
                anyhow::bail!("Cannot remove strategy, {strategy_id} not found");
            }

            (trader_ref.trader_id, trader_ref.state)
        };

        let deferred = matches!(
            trader_state,
            ComponentState::Stopping | ComponentState::Stopped
        ) && Self::component_is_active(strategy_id.inner());

        if deferred {
            if let Err(e) = stop_component(&strategy_id.inner()) {
                log::error!("{strategy_id} Failed to stop: {e}");
                MarketExitStopErrors::record(format_args!("{strategy_id} Failed to stop: {e:#}"));
            }
        } else {
            Self::stop_before_disposal(strategy_id.inner())?;
        }

        let retirement = Self::retire_strategy_with_callbacks(trader, strategy_id);

        if deferred {
            let stop_deps = {
                let trader_ref = trader.borrow();
                if trader_ref
                    .strategy_ids
                    .iter()
                    .copied()
                    .any(Self::strategy_pending)
                {
                    None
                } else {
                    Some((
                        trader_ref.exec_algorithm_ids.clone(),
                        trader_ref.actor_ids.clone(),
                        trader_ref.shutdown_checks.clone(),
                    ))
                }
            };

            if let Some((exec_algorithm_ids, actor_ids, shutdown_checks)) = stop_deps
                && let Err(stop) =
                    Self::stop_dependencies(&exec_algorithm_ids, &actor_ids, &shutdown_checks)
            {
                MarketExitStopErrors::record(&stop);

                return match retirement {
                    Ok(()) => Err(stop),
                    Err(e) => Err(anyhow::anyhow!("{e:#}; {stop:#}")),
                };
            }
        }

        retirement?;

        log::info!("Removed strategy {strategy_id} from trader {trader_id}");
        Ok(())
    }

    /// Starts the actor with the given `actor_id`.
    ///
    /// # Errors
    ///
    /// Returns an error if the actor is not registered or cannot be started.
    pub fn start_actor(&self, actor_id: &ActorId) -> anyhow::Result<()> {
        if !self.actor_ids.contains(actor_id) {
            anyhow::bail!("Cannot start actor, {actor_id} not found");
        }

        start_component(&actor_id.inner())
    }

    /// Stops the actor with the given `actor_id`.
    ///
    /// # Errors
    ///
    /// Returns an error if the actor is not registered or cannot be stopped.
    pub fn stop_actor(&self, actor_id: &ActorId) -> anyhow::Result<()> {
        if !self.actor_ids.contains(actor_id) {
            anyhow::bail!("Cannot stop actor, {actor_id} not found");
        }

        stop_component(&actor_id.inner())
    }

    /// Removes the actor with the given `actor_id`.
    ///
    /// Will stop the actor first if it is currently running. Disposes the actor
    /// and removes it from the trader's tracking.
    ///
    /// # Errors
    ///
    /// Returns an error if the actor is not registered, or if disposal fails. A failed disposal
    /// keeps the actor registered and tracked, and leaves it `Faulted`; see [`Component::dispose`].
    /// Calling this again retires the actor.
    pub fn remove_actor(&mut self, actor_id: &ActorId) -> anyhow::Result<()> {
        if !self.actor_ids.contains(actor_id) {
            anyhow::bail!("Cannot remove actor, {actor_id} not found");
        }

        Self::stop_before_disposal(actor_id.inner())?;
        self.retire_actor(*actor_id)?;

        log::info!("Removed actor {actor_id} from trader {}", self.trader_id);
        Ok(())
    }

    /// Starts the strategy with the given `strategy_id`.
    ///
    /// # Errors
    ///
    /// Returns an error if the strategy is not registered or cannot be started.
    pub fn start_strategy(&self, strategy_id: &StrategyId) -> anyhow::Result<()> {
        if !self.strategy_ids.contains(strategy_id) {
            anyhow::bail!("Cannot start strategy, {strategy_id} not found");
        }

        start_component(&strategy_id.inner())
    }

    /// Stops the strategy with the given `strategy_id`.
    ///
    /// Respects the `manage_stop` behavior - if the strategy's stop function
    /// returns `false`, the component stop is deferred until market exit completes.
    ///
    /// # Errors
    ///
    /// Returns an error if the strategy is not registered or cannot be stopped.
    pub fn stop_strategy(&mut self, strategy_id: &StrategyId) -> anyhow::Result<()> {
        if !self.strategy_ids.contains(strategy_id) {
            anyhow::bail!("Cannot stop strategy, {strategy_id} not found");
        }

        let should_proceed = self
            .strategy_stop_fns
            .get(strategy_id)
            .map_or(Ok(true), |stop_fn| {
                stop_fn(strategy_id.inner(), StrategyStop::Normal(None))
            })?;

        if should_proceed {
            stop_component(&strategy_id.inner())?;
        }

        Ok(())
    }

    /// Exits the market for the strategy with the given `strategy_id`.
    ///
    /// Sends a strategy command to the strategy's control endpoint. The strategy
    /// then performs its own managed market exit.
    ///
    /// # Errors
    ///
    /// Returns an error if the strategy is not registered or its control endpoint is missing.
    pub fn market_exit_strategy(
        trader: &Rc<RefCell<Self>>,
        strategy_id: &StrategyId,
    ) -> anyhow::Result<()> {
        let handler = trader.borrow().strategy_command_handler(*strategy_id)?;
        handler.handle(&StrategyCommand::ExitMarket);
        Ok(())
    }

    fn strategy_command_handler(
        &self,
        strategy_id: StrategyId,
    ) -> anyhow::Result<TypedHandler<StrategyCommand>> {
        if !self.strategy_ids.contains(&strategy_id) {
            anyhow::bail!("Cannot market exit strategy, {strategy_id} not found");
        }

        let endpoint = strategy_control_endpoint(strategy_id);

        let handler = {
            let msgbus = get_message_bus();
            msgbus
                .borrow_mut()
                .endpoint_map::<StrategyCommand>()
                .get(endpoint)
                .cloned()
        };

        let Some(handler) = handler else {
            anyhow::bail!(
                "Cannot exit market for strategy {strategy_id}: control endpoint '{}' not registered",
                endpoint.as_str()
            );
        };

        Ok(handler)
    }

    /// Removes the strategy with the given `strategy_id`.
    ///
    /// Will stop the strategy first if it is currently running. Disposes the strategy
    /// and removes it from the trader's tracking along with its event subscriptions.
    ///
    /// # Errors
    ///
    /// Returns an error if the strategy is not registered, the cache is already borrowed, or
    /// disposal fails. A cache borrow failure preserves the strategy registration and its external
    /// order claims. A failed disposal keeps the strategy registered and tracked, and leaves it
    /// `Faulted`; see [`Component::dispose`]. Calling this again retires the strategy.
    pub fn remove_strategy(&mut self, strategy_id: &StrategyId) -> anyhow::Result<()> {
        if !self.strategy_ids.contains(strategy_id) {
            anyhow::bail!("Cannot remove strategy, {strategy_id} not found");
        }

        let deferred = matches!(
            self.state,
            ComponentState::Stopping | ComponentState::Stopped
        ) && Self::component_is_active(strategy_id.inner());

        if deferred {
            if let Err(e) = stop_component(&strategy_id.inner()) {
                log::error!("{strategy_id} Failed to stop: {e}");
                MarketExitStopErrors::record(format_args!("{strategy_id} Failed to stop: {e:#}"));
            }
        } else {
            Self::stop_before_disposal(strategy_id.inner())?;
        }

        let retirement = self.retire_strategy(*strategy_id);

        if deferred
            && !self
                .strategy_ids
                .iter()
                .copied()
                .any(Self::strategy_pending)
            && let Err(stop) = Self::stop_dependencies(
                &self.exec_algorithm_ids,
                &self.actor_ids,
                &self.shutdown_checks,
            )
        {
            MarketExitStopErrors::record(&stop);

            return match retirement {
                Ok(()) => Err(stop),
                Err(e) => Err(anyhow::anyhow!("{e:#}; {stop:#}")),
            };
        }

        retirement?;

        log::info!(
            "Removed strategy {strategy_id} from trader {}",
            self.trader_id
        );
        Ok(())
    }

    fn stop_before_disposal(id: Ustr) -> anyhow::Result<()> {
        let mut state = component_state(&id)?;
        if state.transition(&ComponentTrigger::Stop).is_err() {
            return Ok(());
        }

        // A failed stop hook must not prevent disposal or leave later actors uncleared
        if let Err(e) = stop_component(&id) {
            log::error!(component = id.as_str(); "{e}");
        }

        Ok(())
    }

    /// Disposes an actor, then releases everything its registration created.
    ///
    /// Each component is retired completely before the next one starts, so a failure part way
    /// through a bulk operation leaves the trader's bookkeeping consistent with the registries.
    fn retire_actor(&mut self, actor_id: ActorId) -> anyhow::Result<()> {
        Self::dispose_registered_component(actor_id.inner())?;
        self.cleanup_actor_registration(actor_id);
        Ok(())
    }

    fn cleanup_actor_registration(&mut self, actor_id: ActorId) {
        self.release_component(ComponentId::from(actor_id));
        self.actor_ids.retain(|id| id != &actor_id);
        self.actor_state_callbacks.remove(&actor_id);
    }

    fn check_strategy_cache_writable(&self) -> anyhow::Result<()> {
        let _cache = self
            .cache
            .try_borrow_mut()
            .map_err(|e| anyhow::anyhow!("Cannot clear external order claims: {e}"))?;
        Ok(())
    }

    /// Disposes a strategy, then releases everything its registration created.
    fn retire_strategy(&mut self, strategy_id: StrategyId) -> anyhow::Result<()> {
        // Check before disposal so a borrow failure cannot leave a disposed strategy registered.
        self.check_strategy_cache_writable()?;
        Self::dispose_registered_component(strategy_id.inner())?;
        self.cleanup_strategy_registration(strategy_id)
    }

    fn cleanup_strategy_registration(&mut self, strategy_id: StrategyId) -> anyhow::Result<()> {
        self.cache
            .try_borrow_mut()
            .map_err(|e| anyhow::anyhow!("Cannot clear external order claims: {e}"))?
            .set_external_order_claims(strategy_id, &[])?;

        self.remove_strategy_subscriptions(strategy_id);
        self.release_component(ComponentId::from(strategy_id));
        self.strategy_ids.retain(|id| id != &strategy_id);
        self.strategy_state_callbacks.remove(&strategy_id);
        self.strategy_stop_fns.remove(&strategy_id);

        Ok(())
    }

    /// Disposes an execution algorithm, then releases everything its registration created.
    fn retire_exec_algorithm(&mut self, exec_algorithm_id: ExecAlgorithmId) -> anyhow::Result<()> {
        Self::dispose_registered_component(exec_algorithm_id.inner())?;
        self.cleanup_exec_algorithm_registration(exec_algorithm_id)
    }

    fn cleanup_exec_algorithm_registration(
        &mut self,
        exec_algorithm_id: ExecAlgorithmId,
    ) -> anyhow::Result<()> {
        self.cleanup_exec_algorithm_subscriptions(exec_algorithm_id)?;

        let endpoint: Ustr = format!("{exec_algorithm_id}.execute").into();
        msgbus::deregister_any(endpoint.into());
        self.release_component(ComponentId::from(exec_algorithm_id));
        self.exec_algorithm_ids
            .retain(|id| id != &exec_algorithm_id);
        self.shutdown_checks.remove(&exec_algorithm_id);
        self.exec_algorithm_restore_fns.remove(&exec_algorithm_id);
        self.exec_algorithm_cleanup_fns.remove(&exec_algorithm_id);

        Ok(())
    }

    /// Disposes the component `id` unless it has already reached a terminal state.
    ///
    /// A component disposed from Python has already run `on_dispose`, so a second disposal
    /// transition would fail and strand the trader's bookkeeping. A `Faulted` component may have
    /// retained subscriptions after `on_dispose` failed, so release them idempotently without
    /// invoking the failed hook again.
    fn dispose_registered_component(id: Ustr) -> anyhow::Result<()> {
        let state = component_state(&id)?;
        if state == ComponentState::Disposed {
            log::debug!("Component {id} already {state}, skipping disposal transition");
            return Ok(());
        }

        if state == ComponentState::Faulted {
            return release_component_subscriptions(&id);
        }

        dispose_component(&id)
    }

    /// Removes the msgbus registrations the trader installed for `strategy_id`.
    fn remove_strategy_subscriptions(&mut self, strategy_id: StrategyId) {
        if let Some((order_handler_id, position_handler_id)) =
            self.strategy_handler_ids.remove(&strategy_id)
        {
            let order_topic = get_event_order_topic(strategy_id);
            let position_topic = get_event_position_topic(strategy_id);
            msgbus::remove_order_event_handler(order_topic.into(), order_handler_id);
            msgbus::remove_position_event_handler(position_topic.into(), position_handler_id);
        }

        get_message_bus()
            .borrow_mut()
            .endpoint_map::<StrategyCommand>()
            .deregister(strategy_control_endpoint(strategy_id));
    }

    /// Releases the clock, registry entries, and Python wrapper registered for a component.
    ///
    /// Called once a component has disposed successfully, to retire a `Faulted` component, or to
    /// roll back a failed registration. A failed disposal does not reach here on the attempt that
    /// failed, so the component stays registered and reachable for inspection or retry; a later
    /// attempt retires it through the `Faulted` route.
    ///
    /// A rollback only removes what the failed attempt created, because the Python registration
    /// path rejects a component ID this trader already tracks before it mutates anything.
    pub(crate) fn release_component(&mut self, component_id: ComponentId) {
        self.release_component_clock(component_id);
        self.reset_callbacks.shift_remove(&component_id);

        let id = component_id.inner();
        deregister_component(&id);
        deregister_actor(&id);

        // Runs last because dropping the wrapper can trigger Python finalization which re-enters
        // Rust, and by then nothing is registered
        #[cfg(feature = "python")]
        release_python_wrapper(component_id);
    }

    pub(crate) fn release_component_clock(&mut self, component_id: ComponentId) {
        if let Some(clock) = self.clocks.shift_remove(&component_id) {
            self.clocks_snapshot.take();
            let mut clock = clock.borrow_mut();
            clock.cancel_timers();
            clock.cancel_default_handler();
            clock.cancel_callbacks();
        }
    }

    // -- Lifecycle management ---------------------------------------------------

    /// Loads persisted actor and strategy state in registration order.
    ///
    /// Empty state and a cache without database backing do not invoke component callbacks.
    ///
    /// # Errors
    ///
    /// Returns an error if state cannot be loaded or a component callback fails.
    pub(crate) fn load_state(trader: &Rc<RefCell<Self>>) -> anyhow::Result<()> {
        let (cache, actor_callbacks, strategy_callbacks) = {
            let trader = trader.borrow();
            let actor_callbacks = trader.actor_state_callbacks()?;
            let strategy_callbacks = trader.strategy_state_callbacks()?;

            (trader.cache.clone(), actor_callbacks, strategy_callbacks)
        };

        if !cache.borrow().has_backing() {
            return Ok(());
        }

        for (actor_id, callbacks) in actor_callbacks {
            let state = cache
                .borrow()
                .load_actor_state(&actor_id)
                .map_err(|e| anyhow::anyhow!("Failed to load actor {actor_id} state: {e:#}"))?;

            let Some(state) = state.filter(|state| !state.is_empty()) else {
                continue;
            };

            (callbacks.load)(actor_id.inner(), state)
                .map_err(|e| anyhow::anyhow!("Failed to restore actor {actor_id} state: {e:#}"))?;
        }

        for (strategy_id, callbacks) in strategy_callbacks {
            let state = cache
                .borrow()
                .load_strategy_state(&strategy_id)
                .map_err(|e| {
                    anyhow::anyhow!("Failed to load strategy {strategy_id} state: {e:#}")
                })?;

            let Some(state) = state.filter(|state| !state.is_empty()) else {
                continue;
            };

            (callbacks.load)(strategy_id.inner(), state).map_err(|e| {
                anyhow::anyhow!("Failed to restore strategy {strategy_id} state: {e:#}")
            })?;
        }

        Ok(())
    }

    /// Collects actor and strategy state in registration order and attempts persistence.
    ///
    /// Empty state is submitted too, while a cache without database backing does not invoke
    /// component callbacks. All callbacks and updates receive an attempt before collected errors
    /// return. Persistence write failures are logged by the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if preparing callbacks or collecting component state fails, or the backing
    /// reports a DeFi currency integrity error. Save-time errors are aggregated across all attempted
    /// components.
    pub(crate) fn save_state(trader: &Rc<RefCell<Self>>) -> anyhow::Result<()> {
        let (cache, actor_callbacks, strategy_callbacks) = {
            let trader = trader.borrow();
            let actor_callbacks = trader.actor_state_callbacks()?;
            let strategy_callbacks = trader.strategy_state_callbacks()?;

            (trader.cache.clone(), actor_callbacks, strategy_callbacks)
        };

        if !cache.borrow().has_backing() {
            return Ok(());
        }

        let mut errors = Vec::new();

        for (actor_id, callbacks) in actor_callbacks {
            match (callbacks.save)(actor_id.inner()) {
                Ok(state) => {
                    if let Err(e) = cache.borrow().update_actor_state(&actor_id, &state) {
                        errors.push(format!("actor {actor_id} persistence: {e:#}"));
                    }
                }
                Err(e) => errors.push(format!("actor {actor_id} callback: {e:#}")),
            }
        }

        for (strategy_id, callbacks) in strategy_callbacks {
            match (callbacks.save)(strategy_id.inner()) {
                Ok(state) => {
                    if let Err(e) = cache.borrow().update_strategy_state(&strategy_id, &state) {
                        errors.push(format!("strategy {strategy_id} persistence: {e:#}"));
                    }
                }
                Err(e) => errors.push(format!("strategy {strategy_id} callback: {e:#}")),
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            anyhow::bail!("Failed to save component state: {}", errors.join("; "))
        }
    }

    fn actor_state_callbacks(&self) -> anyhow::Result<Vec<(ActorId, ComponentStateCallbacks)>> {
        self.actor_ids
            .iter()
            .map(|actor_id| {
                self.actor_state_callbacks
                    .get(actor_id)
                    .copied()
                    .map(|callbacks| (*actor_id, callbacks))
                    .ok_or_else(|| anyhow::anyhow!("Actor {actor_id} state callback not found"))
            })
            .collect()
    }

    fn strategy_state_callbacks(
        &self,
    ) -> anyhow::Result<Vec<(StrategyId, ComponentStateCallbacks)>> {
        self.strategy_ids
            .iter()
            .map(|strategy_id| {
                self.strategy_state_callbacks
                    .get(strategy_id)
                    .copied()
                    .map(|callbacks| (*strategy_id, callbacks))
                    .ok_or_else(|| {
                        anyhow::anyhow!("Strategy {strategy_id} state callback not found")
                    })
            })
            .collect()
    }

    fn load_component_state<T>(
        component_id: Ustr,
        state: PersistedComponentState,
    ) -> anyhow::Result<()>
    where
        T: DataActor + DataActorNative + Debug + 'static,
    {
        let entry = ActorEntry::<T>::find(&component_id).ok_or_else(|| {
            anyhow::anyhow!("Component {component_id} not found in actor registry")
        })?;

        T::load_state(&entry, state)
    }

    // State loads before the strategy starts, and `on_load` can already generate order IDs
    fn load_strategy_state<T>(
        component_id: Ustr,
        state: PersistedComponentState,
    ) -> anyhow::Result<()>
    where
        T: DataActor + DataActorNative + StrategyNative + Debug + 'static,
    {
        let entry = ActorEntry::<T>::find(&component_id).ok_or_else(|| {
            anyhow::anyhow!("Component {component_id} not found in actor registry")
        })?;

        entry.read(|strategy| strategy.strategy_core().restore_order_id_counts())?;
        T::load_state(&entry, state)
    }

    fn save_component_state<T>(component_id: Ustr) -> anyhow::Result<PersistedComponentState>
    where
        T: DataActor + DataActorNative + Debug + 'static,
    {
        let entry = ActorEntry::<T>::find(&component_id).ok_or_else(|| {
            anyhow::anyhow!("Component {component_id} not found in actor registry")
        })?;

        T::save_state(&entry)
    }

    /// Initializes the trader, transitioning from `PreInitialized` to `Ready` state.
    ///
    /// This method must be called before starting the trader.
    ///
    /// # Errors
    ///
    /// Returns an error if the trader cannot be initialized from its current state.
    pub fn initialize(&mut self) -> anyhow::Result<()> {
        self.transition_state(ComponentTrigger::Initialize)
    }

    fn on_start(&mut self) -> anyhow::Result<()> {
        self.start_components()?;

        // Transition to running state
        let clock = self.clock_factory.clock();
        self.ts_started = Some(clock.borrow().timestamp_ns());

        Ok(())
    }

    fn on_reset(&mut self, prepared_algorithms: &AHashMap<ComponentId, u64>) -> anyhow::Result<()> {
        self.reset_components_with_prepared_state(prepared_algorithms)?;

        self.ts_started = None;
        self.ts_stopped = None;

        Ok(())
    }

    fn on_dispose(&mut self) -> anyhow::Result<()> {
        if self.is_running() {
            self.stop()?;
        }

        self.dispose_components()?;

        Ok(())
    }
}

impl Component for Trader {
    fn component_id(&self) -> ComponentId {
        ComponentId::new(format!("Trader-{}", self.trader_id))
    }

    fn state(&self) -> ComponentState {
        self.state
    }

    fn transition_state(&mut self, trigger: ComponentTrigger) -> anyhow::Result<()> {
        let event = self.apply_state_transition(trigger)?;
        publish_component_state_changed(&event);
        Ok(())
    }

    fn register(
        &mut self,
        _trader_id: TraderId,
        _clock: Rc<RefCell<dyn Clock>>,
        _cache: Rc<RefCell<Cache>>,
    ) -> anyhow::Result<()> {
        anyhow::bail!("Trader cannot register with itself")
    }

    fn on_start(&mut self) -> anyhow::Result<()> {
        Self::on_start(self)
    }

    fn stop(&mut self) -> anyhow::Result<()> {
        self.transition_state(ComponentTrigger::Stop)?;

        let stop_result = self.on_stop();
        self.complete_stop(stop_result)
    }

    fn on_stop(&mut self) -> anyhow::Result<()> {
        self.stop_components()
    }

    fn on_reset(&mut self) -> anyhow::Result<()> {
        Self::on_reset(self, &AHashMap::new())
    }

    fn on_dispose(&mut self) -> anyhow::Result<()> {
        Self::on_dispose(self)
    }
}

type ComponentClockSnapshot = Rc<[Rc<RefCell<dyn Clock>>]>;

fn handle_strategy_time_event<T>(strategy: &mut T, event: &TimeEvent)
where
    T: Strategy + StrategyNative + Component,
{
    log::debug!("{RECV} {event}");

    if strategy.not_running() {
        log::trace!("Received message when not running - skipping {event}");
        return;
    }

    route_time_event(strategy, event);

    if let Err(e) = DataActor::on_time_event(strategy, event) {
        log::error!("{e}");
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use nautilus_common::{
        actor::{
            DataActorCore, QueuedCallbackScope, clear_callbacks,
            data_actor::DataActorConfig,
            drain_callbacks, fail_callback_runtime,
            registry::{actor_exists, get_actor_unchecked, try_get_actor_unchecked},
        },
        cache::Cache,
        clock::VirtualClock,
        component::get_component,
        enums::{ComponentState, Environment},
        logging::{
            arm_shutdown_on_error, disarm_shutdown_on_error, init_logging, logger::LoggerConfig,
            take_shutdown_on_error_trigger, writer::FileWriterConfig,
        },
        messages::execution::{SubmitOrder, SubmitOrderList},
        msgbus,
        msgbus::{
            MessageBus, MessagingSwitchboard, TypedHandler, set_message_bus,
            switchboard::{
                get_bars_topic, get_book_deltas_topic, get_book_depth_topic, get_custom_topic,
                get_event_order_topic, get_event_position_topic,
            },
        },
        nautilus_actor,
        runner::{
            SyncDataCommandSender, SyncTradingCommandSender, drain_data_cmd_queue,
            drain_trading_cmd_queue, replace_data_cmd_sender, replace_exec_cmd_sender,
            trading_cmd_queue_is_empty,
        },
        timer::TimeEventHandler,
    };
    #[cfg(feature = "python")]
    use nautilus_common::{
        actor::{callback_failure, data_actor::ImportableActorConfig},
        msgbus::switchboard::get_quotes_topic,
        python::{
            actor::{PyDataActor, PyDataActorInner},
            wrappers::get_python_wrapper,
        },
    };
    use nautilus_core::{DurationNanos, UUID4};
    use nautilus_data::engine::{DataEngine, config::DataEngineConfig};
    use nautilus_execution::engine::{ExecutionEngine, config::ExecutionEngineConfig};
    #[cfg(feature = "python")]
    use nautilus_model::data::stubs::{quote_audusd, stub_custom_data};
    use nautilus_model::{
        data::{Bar, BarType, DataType, stubs::stub_bar},
        enums::{BookType, OrderSide, OrderStatus, OrderType, PositionAdjustmentType, TimeInForce},
        events::{
            OrderAccepted, OrderDenied, OrderFilled, OrderRejected, OrderUpdated, PositionAdjusted,
            PositionOpened,
            order::spec::{
                OrderAcceptedSpec, OrderFilledSpec, OrderRejectedSpec, OrderSubmittedSpec,
                OrderUpdatedSpec,
            },
        },
        identifiers::{
            AccountId, ActorId, ClientOrderId, ComponentId, InstrumentId, OrderListId, PositionId,
            TraderId, VenueOrderId,
        },
        instruments::{Instrument, InstrumentAny, stubs::audusd_sim},
        orders::{OrderAny, OrderList, OrderTestBuilder},
        position::Position,
        stubs::TestDefault,
        types::{Price, Quantity},
    };
    use nautilus_portfolio::portfolio::Portfolio;
    use nautilus_risk::engine::{RiskEngine, config::RiskEngineConfig};
    #[cfg(feature = "python")]
    use nautilus_testkit::cache::TestCacheDatabaseControl;
    #[cfg(feature = "python")]
    use nautilus_trading::python::{
        algorithm::{PyExecutionAlgorithm, PyExecutionAlgorithmInner},
        strategy::{PyStrategy, PyStrategyInner},
    };
    use nautilus_trading::{
        ExecutionAlgorithmConfig, ExecutionAlgorithmCore, StrategyNative,
        algorithm::TwapAlgorithm,
        nautilus_execution_algorithm, nautilus_strategy,
        strategy::{config::StrategyConfig, core::StrategyCore},
    };
    #[cfg(feature = "python")]
    use pyo3::{
        ffi::c_str,
        prelude::*,
        types::{PyCFunction, PyDict, PyModule},
    };
    use rstest::rstest;

    use super::*;
    use crate::clock_factory::ClockFactory;

    // Simple DataActor wrapper for testing
    #[derive(Debug)]
    struct TestDataActor {
        core: DataActorCore,
        fail_stop: bool,
        fail_fault: bool,
        fail_dispose: bool,
        bars_received: usize,
        time_events: usize,
    }

    impl TestDataActor {
        fn new(config: DataActorConfig) -> Self {
            Self {
                core: DataActorCore::new(config),
                fail_stop: false,
                fail_fault: false,
                fail_dispose: false,
                bars_received: 0,
                time_events: 0,
            }
        }
    }

    impl DataActor for TestDataActor {
        fn on_time_event(&mut self, _event: &TimeEvent) -> anyhow::Result<()> {
            self.time_events += 1;
            Ok(())
        }

        fn on_stop(&mut self) -> anyhow::Result<()> {
            if self.fail_stop {
                anyhow::bail!("test actor stop failure");
            }
            Ok(())
        }

        fn on_dispose(&mut self) -> anyhow::Result<()> {
            if self.fail_dispose {
                anyhow::bail!("test actor dispose failure");
            }

            Ok(())
        }

        fn on_fault(&mut self) -> anyhow::Result<()> {
            if self.fail_fault {
                anyhow::bail!("test actor fault failure");
            }

            Ok(())
        }

        fn on_bar(&mut self, _bar: &Bar) -> anyhow::Result<()> {
            self.bars_received += 1;
            Ok(())
        }
    }

    nautilus_actor!(TestDataActor);

    // Simple ExecutionAlgorithm wrapper for testing
    #[derive(Debug)]
    struct TestExecutionAlgorithm {
        core: ExecutionAlgorithmCore,
        received: Vec<ClientOrderId>,
        fail_start: bool,
        fail_stop: bool,
        submit_on_accept: Option<OrderAny>,
        accepted_events: usize,
        denied_events: usize,
        rejected_events: usize,
        updated_events: usize,
        filled_events: usize,
        position_events: usize,
        restorations: usize,
    }

    impl TestExecutionAlgorithm {
        fn new(config: ExecutionAlgorithmConfig) -> Self {
            Self {
                core: ExecutionAlgorithmCore::new(config),
                fail_start: false,
                fail_stop: false,
                received: Vec::new(),
                submit_on_accept: None,
                accepted_events: 0,
                denied_events: 0,
                rejected_events: 0,
                updated_events: 0,
                filled_events: 0,
                position_events: 0,
                restorations: 0,
            }
        }
    }

    impl DataActor for TestExecutionAlgorithm {
        fn on_start(&mut self) -> anyhow::Result<()> {
            if self.fail_start {
                anyhow::bail!("test execution algorithm start failure");
            }

            Ok(())
        }

        fn on_stop(&mut self) -> anyhow::Result<()> {
            if self.fail_stop {
                anyhow::bail!("test execution algorithm stop failure");
            }

            Ok(())
        }
    }

    nautilus_execution_algorithm!(TestExecutionAlgorithm, {
        fn on_order(&mut self, order: OrderAny) -> anyhow::Result<()> {
            self.received.push(order.client_order_id());
            Ok(())
        }

        fn restore_primary_order_quantity(&mut self, _order: &OrderAny, _refused: bool) {
            self.restorations += 1;
        }

        fn on_order_rejected(&mut self, _event: OrderRejected) {
            self.rejected_events += 1;
        }

        fn on_order_accepted(&mut self, _event: OrderAccepted) {
            self.accepted_events += 1;

            if let Some(order) = self.submit_on_accept.take() {
                self.submit_order(order, None, None).unwrap();
            }
        }

        fn on_order_denied(&mut self, _event: OrderDenied) {
            self.denied_events += 1;
        }

        fn on_order_updated(&mut self, _event: OrderUpdated) {
            self.updated_events += 1;
        }

        fn on_algo_order_filled(&mut self, _event: OrderFilled) {
            self.filled_events += 1;
        }

        fn on_position_event(&mut self, _event: PositionEvent) {
            self.position_events += 1;
        }
    });

    #[derive(Debug)]
    struct StateLoadStrategy {
        core: StrategyCore,
        generated_id: Option<ClientOrderId>,
    }

    impl DataActor for StateLoadStrategy {
        fn on_load(&mut self, _state: IndexMap<String, Vec<u8>>) -> anyhow::Result<()> {
            let client_order_id = self.core.order_factory().generate_client_order_id();
            self.generated_id = Some(client_order_id);
            Ok(())
        }
    }

    nautilus_strategy!(StateLoadStrategy);

    #[derive(Debug)]
    struct LifecycleStrategy {
        core: StrategyCore,
        remove: Option<(std::rc::Weak<RefCell<Trader>>, StrategyId)>,
        stop: LifecycleStop,
    }

    impl LifecycleStrategy {
        fn submit_primary(&mut self, id: &str) -> anyhow::Result<()> {
            let id = ClientOrderId::from(id);
            let order = OrderTestBuilder::new(OrderType::Market)
                .client_order_id(id)
                .strategy_id(StrategyId::from("Lifecycle-001"))
                .instrument_id(InstrumentId::test_default())
                .quantity(Quantity::from(1))
                .exec_algorithm_id(ExecAlgorithmId::from("LIFECYCLE"))
                .exec_spawn_id(id)
                .build();
            self.submit_order(order, None, None, None)
        }
    }

    impl DataActor for LifecycleStrategy {
        fn on_start(&mut self) -> anyhow::Result<()> {
            anyhow::ensure!(
                get_actor_unchecked::<TestExecutionAlgorithm>(&Ustr::from("LIFECYCLE"))
                    .core
                    .is_strategy_subscribed(&StrategyId::from("Lifecycle-001")),
                "Expected algorithm subscription before strategy startup"
            );
            self.submit_primary("O-START")
        }

        fn on_stop(&mut self) -> anyhow::Result<()> {
            if let Some((trader, id)) = &self.remove {
                trader.upgrade().unwrap().borrow_mut().remove_strategy(id)?;
            }

            self.submit_primary("O-STOP")?;
            self.cancel_order(ClientOrderId::from("O-HELD"), None, None)
        }
    }

    nautilus_strategy!(LifecycleStrategy, {
        fn on_market_exit(&mut self) {
            if self.stop == LifecycleStop::FinalizeOnExit {
                self.finalize_market_exit();
            } else if self.stop == LifecycleStop::RemoveOnExit {
                assert!(nautilus_common::component::with_component_registry(
                    |registry| registry.is_borrowed(&StrategyId::from("Lifecycle-001").inner())
                ));
                let (trader, id) = self.remove.take().unwrap();
                trader
                    .upgrade()
                    .unwrap()
                    .borrow_mut()
                    .remove_strategy(&id)
                    .unwrap();
            }
        }
    });

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum LifecycleStop {
        Strategy,
        Trader,
        Managed,
        Deadline,
        RemoveOnExit,
        FinalizeOnExit,
    }

    #[rstest]
    #[case::trader(false, LifecycleStop::Trader)]
    #[case::strategy(false, LifecycleStop::Strategy)]
    #[case::managed(false, LifecycleStop::Managed)]
    #[case::kernel(true, LifecycleStop::Trader)]
    #[case::strategy_callbacks(true, LifecycleStop::Strategy)]
    #[case::managed_callbacks(true, LifecycleStop::Managed)]
    #[case::deadline(true, LifecycleStop::Deadline)]
    #[case::market_exit(true, LifecycleStop::RemoveOnExit)]
    #[case::immediate(true, LifecycleStop::FinalizeOnExit)]
    fn test_algorithm_lifecycle_dispatch(
        #[values(false, true)] queued: bool,
        #[case] callbacks: bool,
        #[case] stop: LifecycleStop,
    ) {
        let strategy_only = stop == LifecycleStop::Strategy;
        let managed = matches!(
            stop,
            LifecycleStop::Managed
                | LifecycleStop::Deadline
                | LifecycleStop::RemoveOnExit
                | LifecycleStop::FinalizeOnExit
        );
        let deadline_elapsed = stop == LifecycleStop::Deadline;
        let (_msgbus, cache, portfolio, _data, _risk, _exec, clocks) = create_trader_components();

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clocks,
            cache.clone(),
            portfolio,
        );

        let strategy_id = StrategyId::from("Lifecycle-001");
        let algo_id = ExecAlgorithmId::from("LIFECYCLE");
        add_cached_exec_order(
            &cache,
            ClientOrderId::from("O-RESTORED"),
            strategy_id,
            Some(algo_id),
            false,
        );
        let first = StrategyId::from("First-002");

        let kernel_shutdown = callbacks && !strategy_only;
        let wait_for_first = managed && !kernel_shutdown;
        trader
            .add_exec_algorithm(TestExecutionAlgorithm::new(ExecutionAlgorithmConfig {
                exec_algorithm_id: Some(algo_id),
                ..Default::default()
            }))
            .unwrap();

        let trader = Rc::new(RefCell::new(trader));
        trader
            .borrow_mut()
            .add_strategy(LifecycleStrategy {
                stop,
                remove: kernel_shutdown.then(|| (Rc::downgrade(&trader), first)),
                core: StrategyCore::new(StrategyConfig {
                    strategy_id: Some(strategy_id),
                    manage_stop: managed,
                    market_exit_interval_ms: 1,
                    market_exit_max_attempts: 1,
                    ..Default::default()
                }),
            })
            .unwrap();

        if kernel_shutdown || managed {
            trader
                .borrow_mut()
                .add_strategy(TestStrategy::new(StrategyConfig {
                    strategy_id: Some(first),
                    manage_stop: managed,
                    market_exit_interval_ms: 1,
                    ..Default::default()
                }))
                .unwrap();
        }

        trader.borrow_mut().initialize().unwrap();
        let _queued = queued.then(QueuedCallbackScope::enter);

        if callbacks {
            Trader::start_with_component_callbacks(&trader).unwrap();
        } else {
            trader.borrow_mut().start().unwrap();
        }

        assert!(!drain_callbacks(100).unwrap());
        get_actor_unchecked::<LifecycleStrategy>(&strategy_id.inner())
            .submit_primary("O-HELD")
            .unwrap();
        assert!(!drain_callbacks(100).unwrap());

        let errors = MarketExitStopErrors::enter();
        let deferred = managed && stop != LifecycleStop::FinalizeOnExit;

        match (strategy_only, callbacks) {
            (true, _) => trader.borrow_mut().stop_strategy(&strategy_id).unwrap(),
            (false, true) => Trader::begin_shutdown(&trader).unwrap(),
            (false, false) => trader.borrow_mut().stop().unwrap(),
        }

        assert!(!drain_callbacks(100).unwrap());

        if wait_for_first {
            let clock = trader.borrow().clocks[&ComponentId::from(first)].clone();
            let deadline = clock.borrow().timestamp_ns() + DurationNanos::new(1_000_000);
            assert_eq!(dispatch_component_time_events(&clock, deadline), 1);
            assert!(!drain_callbacks(100).unwrap());
            assert_eq!(
                component_state(&first.inner()).unwrap(),
                ComponentState::Stopped
            );
            assert_eq!(
                component_state(&algo_id.inner()).unwrap(),
                ComponentState::Running
            );
        }

        if deadline_elapsed {
            let error = Trader::finish_shutdown(&trader, true).unwrap_err();
            assert_eq!(
                error.to_string(),
                "Failed to stop trader components: strategy Lifecycle-001 did not stop before the shutdown deadline; strategy First-002 did not stop before the shutdown deadline"
            );
            assert!(!drain_callbacks(100).unwrap());
        } else if deferred {
            let clock = trader.borrow().clocks[&ComponentId::from(strategy_id)].clone();
            let deadline = clock.borrow().timestamp_ns() + DurationNanos::new(1_000_000);
            assert_eq!(dispatch_component_time_events(&clock, deadline), 1);
            assert!(!drain_callbacks(100).unwrap());
        }

        assert_eq!(
            component_state(&strategy_id.inner()).unwrap(),
            ComponentState::Stopped
        );
        assert_eq!(
            component_state(&algo_id.inner()).unwrap(),
            if strategy_only {
                ComponentState::Running
            } else {
                ComponentState::Stopped
            }
        );

        assert_eq!(
            trader.borrow().strategy_ids().contains(&first),
            wait_for_first
        );

        if kernel_shutdown && !deadline_elapsed {
            Trader::finish_shutdown(&trader, true).unwrap();
        }

        let mut strategy = get_actor_unchecked::<LifecycleStrategy>(&strategy_id.inner());
        assert!(strategy.core.replace_stop_dependencies(None).is_none());

        let algo = get_actor_unchecked::<TestExecutionAlgorithm>(&algo_id.inner());
        let cache = cache.borrow();
        assert_eq!(
            algo.received,
            ["O-START", "O-HELD", "O-STOP"].map(ClientOrderId::from)
        );

        errors.finish(Ok(())).unwrap();
        assert_lifecycle_orders(&cache, deferred);
    }

    fn assert_lifecycle_orders(cache: &Cache, managed: bool) {
        for (id, canceled) in [("O-START", managed), ("O-HELD", true), ("O-STOP", false)] {
            let order = cache.order(&ClientOrderId::from(id)).unwrap();

            if canceled {
                assert_eq!(order.status(), OrderStatus::Canceled);
                assert!(matches!(
                    order.events().as_slice(),
                    [OrderEventAny::Initialized(_), OrderEventAny::Canceled(_)]
                ));
            } else {
                assert_eq!(order.status(), OrderStatus::Initialized);
                assert!(matches!(
                    order.events().as_slice(),
                    [OrderEventAny::Initialized(_)]
                ));
            }
        }
    }

    fn add_cached_exec_order(
        cache: &Rc<RefCell<Cache>>,
        client_order_id: ClientOrderId,
        strategy_id: StrategyId,
        exec_algorithm_id: Option<ExecAlgorithmId>,
        is_terminal: bool,
    ) -> OrderAny {
        let mut builder = OrderTestBuilder::new(OrderType::Market);
        builder
            .client_order_id(client_order_id)
            .strategy_id(strategy_id)
            .instrument_id(InstrumentId::test_default())
            .quantity(Quantity::from(1));

        if let Some(exec_algorithm_id) = exec_algorithm_id {
            builder
                .exec_algorithm_id(exec_algorithm_id)
                .exec_spawn_id(client_order_id);
        }

        let order = builder.build();
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();

        if is_terminal {
            let event = OrderEventAny::Rejected(
                OrderRejectedSpec::builder()
                    .trader_id(order.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(order.instrument_id())
                    .client_order_id(order.client_order_id())
                    .account_id(AccountId::test_default())
                    .reason("TEST_TERMINAL".into())
                    .build(),
            );
            cache.borrow_mut().update_order(&event).unwrap();
        }

        order
    }

    // Simple Strategy wrapper for testing
    #[derive(Debug)]
    struct TestStrategy {
        core: StrategyCore,
        fail_start: bool,
        fail_stop: bool,
    }

    impl TestStrategy {
        fn new(config: StrategyConfig) -> Self {
            Self {
                core: StrategyCore::new(config),
                fail_start: false,
                fail_stop: false,
            }
        }
    }

    impl DataActor for TestStrategy {
        fn on_start(&mut self) -> anyhow::Result<()> {
            if self.fail_start {
                anyhow::bail!("test strategy start failure");
            }

            Ok(())
        }

        fn on_stop(&mut self) -> anyhow::Result<()> {
            if self.fail_stop {
                anyhow::bail!("test strategy stop failure");
            }

            Ok(())
        }
    }

    nautilus_strategy!(TestStrategy);

    #[derive(Debug)]
    struct EventRecordingStrategy {
        core: StrategyCore,
        events: Vec<&'static str>,
    }

    impl DataActor for EventRecordingStrategy {}

    nautilus_strategy!(EventRecordingStrategy, {
        fn on_order_event(&mut self, _event: OrderEventAny) {
            self.events.push("order");
        }

        fn on_position_event(&mut self, _event: PositionEvent) {
            self.events.push("position");
        }
    });

    // Sends itself a market exit command from its order event hook
    #[derive(Debug)]
    struct SelfExitStrategy {
        core: StrategyCore,
    }

    impl DataActor for SelfExitStrategy {}

    nautilus_strategy!(SelfExitStrategy, {
        fn on_order_event(&mut self, _event: OrderEventAny) {
            let strategy_id = self.core.strategy_id().unwrap();
            let endpoint = strategy_control_endpoint(strategy_id);
            let handler = get_message_bus()
                .borrow_mut()
                .endpoint_map::<StrategyCommand>()
                .get(endpoint)
                .cloned()
                .unwrap();
            handler.handle(&StrategyCommand::ExitMarket);
        }
    });

    // Overrides facade and maintenance methods that Trader entries must bypass
    #[derive(Debug)]
    struct OverridingStrategy {
        core: StrategyCore,
        market_exits: usize,
        stops: usize,
        cancel_market_exits: usize,
        on_market_exits: usize,
    }

    impl DataActor for OverridingStrategy {}

    nautilus_strategy!(OverridingStrategy, {
        fn is_exiting(&self) -> bool {
            false
        }

        fn market_exit(&mut self) -> anyhow::Result<()> {
            self.market_exits += 1;
            anyhow::bail!("market_exit rejected by override")
        }

        fn cancel_market_exit(&mut self) {
            self.cancel_market_exits += 1;
        }

        fn stop(&mut self) -> bool {
            self.stops += 1;
            false
        }

        fn on_market_exit(&mut self) {
            self.on_market_exits += 1;
        }
    });

    #[derive(Debug)]
    struct OverridingAlgorithm {
        core: ExecutionAlgorithmCore,
        commands: usize,
        on_orders: Vec<ClientOrderId>,
    }

    impl DataActor for OverridingAlgorithm {}

    nautilus_execution_algorithm!(OverridingAlgorithm, {
        fn on_order(&mut self, order: OrderAny) -> anyhow::Result<()> {
            self.on_orders.push(order.client_order_id());
            Ok(())
        }

        fn execute(&mut self, _command: TradingCommand) -> anyhow::Result<()> {
            self.commands += 1;
            anyhow::bail!("execute rejected by override")
        }
    });

    #[derive(Debug)]
    struct TimerRoutingStrategy {
        core: StrategyCore,
        time_events: usize,
        strategy_time_events: usize,
        market_exits: usize,
        post_market_exits: usize,
        post_market_exits_on_callback: Option<usize>,
        gtd_timer_active_on_callback: Option<bool>,
        order_events: usize,
        stops: usize,
    }

    impl TimerRoutingStrategy {
        fn new(config: StrategyConfig) -> Self {
            Self {
                core: StrategyCore::new(config),
                time_events: 0,
                strategy_time_events: 0,
                market_exits: 0,
                post_market_exits: 0,
                post_market_exits_on_callback: None,
                gtd_timer_active_on_callback: None,
                order_events: 0,
                stops: 0,
            }
        }
    }

    impl DataActor for TimerRoutingStrategy {
        fn on_time_event(&mut self, event: &TimeEvent) -> anyhow::Result<()> {
            self.time_events += 1;

            if event.name.starts_with("MARKET_EXIT_CHECK:") {
                self.post_market_exits_on_callback = Some(self.post_market_exits);
            }

            if let Some(client_order_id) = event.name.strip_prefix("GTD-EXPIRY:") {
                self.gtd_timer_active_on_callback =
                    Some(self.has_gtd_expiry_timer(&ClientOrderId::from(client_order_id)));
            }

            Ok(())
        }

        fn on_stop(&mut self) -> anyhow::Result<()> {
            self.stops += 1;
            Ok(())
        }
    }

    nautilus_strategy!(TimerRoutingStrategy, {
        fn on_time_event(&mut self, _event: &TimeEvent) -> anyhow::Result<()> {
            self.strategy_time_events += 1;
            Ok(())
        }

        fn on_market_exit(&mut self) {
            self.market_exits += 1;
        }

        fn post_market_exit(&mut self) {
            self.post_market_exits += 1;
        }

        fn on_order_event(&mut self, _event: OrderEventAny) {
            self.order_events += 1;
        }
    });

    #[expect(clippy::type_complexity)]
    fn create_trader_components() -> (
        Rc<RefCell<MessageBus>>,
        Rc<RefCell<Cache>>,
        Rc<RefCell<Portfolio>>,
        Rc<RefCell<DataEngine>>,
        Rc<RefCell<RiskEngine>>,
        Rc<RefCell<ExecutionEngine>>,
        ClockFactory,
    ) {
        let trader_id = TraderId::test_default();
        let instance_id = UUID4::new();
        let clock_factory = ClockFactory::test_default();
        let clock = clock_factory.clock();
        let mut clock_ref = clock.borrow_mut();
        let test_clock = clock_ref
            .as_any_mut()
            .downcast_mut::<VirtualClock>()
            .expect("test default clock must be VirtualClock");
        test_clock.set_time(1_000_000_000_u64.into());
        drop(clock_ref);

        let msgbus = Rc::new(RefCell::new(MessageBus::new(
            trader_id,
            instance_id,
            Some("test".to_string()),
            None,
        )));

        let cache = Rc::new(RefCell::new(Cache::new(None, None)));

        let portfolio = Rc::new(RefCell::new(Portfolio::new(
            clock.clone(),
            cache.clone(),
            None,
        )));

        let data_engine = Rc::new(RefCell::new(DataEngine::new(
            clock.clone(),
            cache.clone(),
            Some(DataEngineConfig::default()),
        )));

        // Create separate cache and clock instances for RiskEngine to avoid borrowing conflicts
        let risk_cache = Rc::new(RefCell::new(Cache::new(None, None)));
        let risk_clock = Rc::new(RefCell::new(VirtualClock::new()));

        let risk_portfolio = Portfolio::new(
            risk_clock.clone() as Rc<RefCell<dyn Clock>>,
            risk_cache.clone(),
            None,
        );

        let risk_engine = Rc::new(RefCell::new(RiskEngine::new(
            RiskEngineConfig::default(),
            risk_portfolio,
            risk_clock as Rc<RefCell<dyn Clock>>,
            risk_cache,
        )));

        let exec_engine = Rc::new(RefCell::new(ExecutionEngine::new(
            clock.clone(),
            cache.clone(),
            Some(ExecutionEngineConfig::default()),
        )));

        (
            msgbus,
            cache,
            portfolio,
            data_engine,
            risk_engine,
            exec_engine,
            clock_factory,
        )
    }

    #[rstest]
    fn test_trader_creation() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let trader_id = TraderId::from("TRADER-123");
        let instance_id = UUID4::new();

        let trader = Trader::new(
            trader_id,
            instance_id,
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        assert_eq!(trader.trader_id(), trader_id);
        assert_eq!(trader.instance_id(), instance_id);
        assert_eq!(trader.environment(), Environment::Backtest);
        assert_eq!(trader.state(), ComponentState::PreInitialized);
        assert_eq!(
            format!("{trader:?}"),
            format!(
                "Trader {{ trader_id: \"TRADER-123\", instance_id: {instance_id:?}, \
                 environment: Backtest, state: PreInitialized, .. }}"
            ),
        );
        assert_eq!(trader.actor_count(), 0);
        assert_eq!(trader.strategy_count(), 0);
        assert_eq!(trader.exec_algorithm_count(), 0);
        assert_eq!(trader.component_count(), 0);
        assert!(!trader.is_running());
        assert!(!trader.is_stopped());
        assert!(!trader.is_disposed());
        assert!(trader.ts_created() > 0);
        assert!(trader.ts_started().is_none());
        assert!(trader.ts_stopped().is_none());
    }

    #[rstest]
    fn test_trader_component_id() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let trader_id = TraderId::from("TRADER-001");
        let instance_id = UUID4::new();

        let trader = Trader::new(
            trader_id,
            instance_id,
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        assert_eq!(
            trader.component_id(),
            ComponentId::from("Trader-TRADER-001")
        );
    }

    #[rstest]
    fn test_add_actor_success() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let trader_id = TraderId::test_default();
        let instance_id = UUID4::new();

        let mut trader = Trader::new(
            trader_id,
            instance_id,
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let actor = TestDataActor::new(DataActorConfig::default());
        let actor_id = actor.actor_id();

        let result = trader.add_actor(actor);
        assert!(result.is_ok());
        assert_eq!(trader.actor_count(), 1);
        assert_eq!(trader.component_count(), 1);
        assert!(trader.actor_ids().contains(&actor_id));
    }

    #[rstest]
    fn test_add_duplicate_actor_fails() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let trader_id = TraderId::test_default();
        let instance_id = UUID4::new();

        let mut trader = Trader::new(
            trader_id,
            instance_id,
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let config = DataActorConfig {
            actor_id: Some(ActorId::from("TestActor")),
            ..Default::default()
        };

        let actor1 = TestDataActor::new(config.clone());
        let actor2 = TestDataActor::new(config);

        // First addition should succeed
        assert!(trader.add_actor(actor1).is_ok());
        assert_eq!(trader.actor_count(), 1);

        // Second addition should fail
        let result = trader.add_actor(actor2);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("already registered")
        );
        assert_eq!(trader.actor_count(), 1);
    }

    #[rstest]
    fn test_add_strategy_success() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let trader_id = TraderId::test_default();
        let instance_id = UUID4::new();

        let mut trader = Trader::new(
            trader_id,
            instance_id,
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("Test-Strategy")),
            ..Default::default()
        };

        let strategy = TestStrategy::new(config);

        let result = trader.add_strategy(strategy);
        assert!(result.is_ok());
        assert_eq!(trader.strategy_count(), 1);
        assert_eq!(trader.component_count(), 1);
        assert!(
            trader
                .strategy_ids()
                .contains(&StrategyId::from("Test-Strategy"))
        );
    }

    #[rstest]
    fn test_load_strategy_state_restores_order_id_count_before_on_load() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let trader_id = TraderId::test_default();
        let strategy_id = StrategyId::from("StateLoad-001");
        let order = OrderTestBuilder::new(OrderType::Market)
            .trader_id(trader_id)
            .strategy_id(strategy_id)
            .instrument_id(InstrumentId::test_default())
            .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-3"))
            .quantity(Quantity::from(1))
            .build();
        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();

        let mut trader = Trader::new(
            trader_id,
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        trader
            .add_strategy(StateLoadStrategy {
                core: StrategyCore::new(StrategyConfig {
                    strategy_id: Some(strategy_id),
                    order_id_tag: Some("001".to_string()),
                    ..Default::default()
                }),
                generated_id: None,
            })
            .unwrap();

        let (_, callbacks) = trader.strategy_state_callbacks().unwrap().remove(0);

        (callbacks.load)(strategy_id.inner(), IndexMap::new()).unwrap();

        let strategy = get_actor_unchecked::<StateLoadStrategy>(&strategy_id.inner());
        assert_eq!(
            strategy.generated_id,
            Some(ClientOrderId::from("O-19700101-000001-001-001-4"))
        );
    }

    #[rstest]
    fn test_add_strategy_rejects_order_id_tag_with_separator() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let trader_id = TraderId::test_default();
        let instance_id = UUID4::new();

        let mut trader = Trader::new(
            trader_id,
            instance_id,
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("HyphenTagStrategy-001")),
            order_id_tag: Some("001".to_string()),
            ..Default::default()
        };

        let mut strategy = TestStrategy::new(config);
        StrategyNative::strategy_core_mut(&mut strategy)
            .config
            .order_id_tag = Some("A-B".to_string());

        let error = trader.add_strategy(strategy).unwrap_err();

        assert_eq!(
            error.to_string(),
            "`order_id_tag` cannot contain the '-' strategy ID separator, was 'A-B'"
        );
        assert_eq!(trader.strategy_count(), 0);
        assert_eq!(trader.component_count(), 0);
    }

    #[rstest]
    fn test_add_strategy_rejects_non_ascii_order_id_tag() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let trader_id = TraderId::test_default();
        let instance_id = UUID4::new();

        let mut trader = Trader::new(
            trader_id,
            instance_id,
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let config = StrategyConfig {
            order_id_tag: Some("T01€".to_string()),
            ..Default::default()
        };

        let strategy = TestStrategy::new(config);

        let error = trader.add_strategy(strategy).unwrap_err();

        assert_eq!(
            error.to_string(),
            "invalid string for 'value' contained a non-ASCII char, was 'TestStrategy-T01€'"
        );
        assert_eq!(trader.strategy_count(), 0);
        assert_eq!(trader.component_count(), 0);
    }

    #[rstest]
    fn test_add_strategy_preserves_explicit_instrument_strategy_id() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let trader_id = TraderId::test_default();
        let instance_id = UUID4::new();

        let mut trader = Trader::new(
            trader_id,
            instance_id,
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let strategy_id = StrategyId::from("ExampleStrategy-XNAS");

        let config = StrategyConfig {
            strategy_id: Some(strategy_id),
            ..Default::default()
        };

        let strategy = TestStrategy::new(config);

        trader.add_strategy(strategy).unwrap();

        let mut registered = get_actor_unchecked::<TestStrategy>(&strategy_id.inner());

        let (client_order_id, order_list_id) = {
            let mut order_factory = registered.order_factory();

            (
                order_factory.generate_client_order_id(),
                order_factory.generate_order_list_id(),
            )
        };

        assert_eq!(trader.strategy_ids(), vec![strategy_id]);
        assert_eq!(registered.strategy_id(), Some(strategy_id));
        assert!(client_order_id.as_str().ends_with("-001-XNAS-1"));
        assert!(order_list_id.as_str().ends_with("-001-XNAS-1"));
    }

    #[rstest]
    fn test_add_strategy_appends_configured_order_id_tag_to_explicit_strategy_id() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let trader_id = TraderId::test_default();
        let instance_id = UUID4::new();

        let mut trader = Trader::new(
            trader_id,
            instance_id,
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let strategy_id = StrategyId::from("ExampleStrategy-XNAS");
        let runtime_strategy_id = StrategyId::from("ExampleStrategy-XNAS-T01");

        let config = StrategyConfig {
            strategy_id: Some(strategy_id),
            order_id_tag: Some("T01".to_string()),
            ..Default::default()
        };

        let strategy = TestStrategy::new(config);

        trader.add_strategy(strategy).unwrap();

        assert!(try_get_actor_unchecked::<TestStrategy>(&strategy_id.inner()).is_none());

        let mut registered = get_actor_unchecked::<TestStrategy>(&runtime_strategy_id.inner());

        let (client_order_id, order_list_id) = {
            let mut order_factory = registered.order_factory();

            (
                order_factory.generate_client_order_id(),
                order_factory.generate_order_list_id(),
            )
        };

        assert_eq!(trader.strategy_ids(), vec![runtime_strategy_id]);
        assert_eq!(registered.strategy_id(), Some(runtime_strategy_id));
        assert!(client_order_id.as_str().ends_with("-001-T01-1"));
        assert!(order_list_id.as_str().ends_with("-001-T01-1"));
    }

    #[rstest]
    fn test_add_strategies_with_no_order_id_tags_assigns_unique_tags() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let trader_id = TraderId::test_default();
        let instance_id = UUID4::new();

        let mut trader = Trader::new(
            trader_id,
            instance_id,
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let strategy1 = TestStrategy::new(StrategyConfig::default());
        let strategy2 = TestStrategy::new(StrategyConfig::default());

        assert!(trader.add_strategy(strategy1).is_ok());
        assert!(trader.add_strategy(strategy2).is_ok());
        assert_eq!(
            trader.strategy_ids(),
            vec![
                StrategyId::from("TestStrategy-000"),
                StrategyId::from("TestStrategy-001")
            ]
        );
    }

    #[rstest]
    fn test_automatic_strategy_tag_skips_existing_tags(#[values(false, true)] remove_first: bool) {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        if remove_first {
            trader
                .add_strategy(TestStrategy::new(StrategyConfig::default()))
                .unwrap();
        }

        trader
            .add_strategy(TestStrategy::new(StrategyConfig {
                strategy_id: Some(StrategyId::from("TestStrategy-001")),
                ..Default::default()
            }))
            .unwrap();

        if remove_first {
            trader
                .remove_strategy(&StrategyId::from("TestStrategy-000"))
                .unwrap();
        }

        trader
            .add_strategy(TestStrategy::new(StrategyConfig::default()))
            .unwrap();

        assert_eq!(
            trader.strategy_ids(),
            vec![
                StrategyId::from("TestStrategy-001"),
                StrategyId::from("TestStrategy-002"),
            ]
        );
    }

    #[rstest]
    #[case("actor", "strategy")]
    #[case("actor", "algorithm")]
    #[case("strategy", "actor")]
    #[case("strategy", "algorithm")]
    #[case("algorithm", "actor")]
    #[case("algorithm", "strategy")]
    fn test_native_registration_preserves_colliding_component(
        #[case] first_kind: &str,
        #[case] second_kind: &str,
    ) {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let id = Ustr::from("Collision-001");

        let mut add = |kind| match kind {
            "actor" => trader.add_actor(TestDataActor::new(DataActorConfig {
                actor_id: Some(ActorId::new(id)),
                ..Default::default()
            })),
            "strategy" => trader.add_strategy(TestStrategy::new(StrategyConfig {
                strategy_id: Some(StrategyId::new(id)),
                ..Default::default()
            })),
            "algorithm" => {
                trader.add_exec_algorithm(TestExecutionAlgorithm::new(ExecutionAlgorithmConfig {
                    exec_algorithm_id: Some(ExecAlgorithmId::new(id)),
                    ..Default::default()
                }))
            }
            _ => unreachable!(),
        };

        add(first_kind).unwrap();
        let component = get_component(&id).unwrap();

        let clock = match first_kind {
            "actor" => get_actor_unchecked::<TestDataActor>(&id).clock_rc(),
            "strategy" => get_actor_unchecked::<TestStrategy>(&id).clock_rc(),
            "algorithm" => get_actor_unchecked::<TestExecutionAlgorithm>(&id).clock_rc(),
            _ => unreachable!(),
        };

        let error = add(second_kind).unwrap_err();

        assert_eq!(
            error.to_string(),
            format!(
                "Component {id} is already registered with trader {}",
                trader.trader_id()
            )
        );
        assert!(Rc::ptr_eq(&component, &get_component(&id).unwrap()));
        let clocks = trader.get_component_clocks();
        assert_eq!(clocks.len(), 1);
        assert!(Rc::ptr_eq(&clock, &clocks[0]));
        assert_eq!(trader.actor_count(), usize::from(first_kind == "actor"));
        assert_eq!(
            trader.strategy_count(),
            usize::from(first_kind == "strategy")
        );
        assert_eq!(
            trader.exec_algorithm_count(),
            usize::from(first_kind == "algorithm")
        );
    }

    #[rstest]
    #[case::actor("actor", false)]
    #[case::strategy_initialized("strategy", false)]
    #[case::strategy_registered("strategy", true)]
    #[case::algorithm("algorithm", false)]
    fn test_failed_native_registration_keeps_id_reusable(
        #[case] kind: &str,
        #[case] registered: bool,
    ) {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let id = Ustr::from("Retry-001");

        let add = |trader: &mut Trader, initialize: bool| match kind {
            "actor" => {
                let mut actor = TestDataActor::new(DataActorConfig {
                    actor_id: Some(ActorId::new(id)),
                    ..Default::default()
                });

                if initialize {
                    actor.initialize().unwrap();
                }

                trader.add_actor(actor)
            }
            "strategy" => {
                let mut strategy = TestStrategy::new(StrategyConfig {
                    strategy_id: Some(StrategyId::new(id)),
                    ..Default::default()
                });

                if initialize && registered {
                    let clock = trader.clock_factory.create_component_clock();
                    StrategyNative::strategy_core_mut(&mut strategy)
                        .register(
                            trader.trader_id(),
                            clock,
                            trader.cache.clone(),
                            trader.portfolio.clone(),
                        )
                        .unwrap();
                } else if initialize {
                    strategy.initialize().unwrap();
                }

                trader.add_strategy(strategy)
            }
            "algorithm" => {
                let mut algorithm = TestExecutionAlgorithm::new(ExecutionAlgorithmConfig {
                    exec_algorithm_id: Some(ExecAlgorithmId::new(id)),
                    ..Default::default()
                });

                if initialize {
                    algorithm.initialize().unwrap();
                }

                trader.add_exec_algorithm(algorithm)
            }
            _ => unreachable!(),
        };

        let error = add(&mut trader, true).unwrap_err();

        let expected_error = if registered {
            format!(
                "DataActor {id} already registered with trader {}",
                trader.trader_id()
            )
        } else {
            format!(
                "Invalid state trigger {} -> {}",
                ComponentState::Ready,
                ComponentTrigger::Initialize,
            )
        };

        assert_eq!(error.to_string(), expected_error);
        assert!(trader.get_component_clocks().is_empty());

        add(&mut trader, false).unwrap();

        assert_eq!(trader.get_component_clocks().len(), 1);
        assert_eq!(component_state(&id).unwrap(), ComponentState::Ready);
        assert_eq!(trader.actor_count(), usize::from(kind == "actor"));
        assert_eq!(trader.strategy_count(), usize::from(kind == "strategy"));
        assert_eq!(
            trader.exec_algorithm_count(),
            usize::from(kind == "algorithm")
        );
    }

    #[rstest]
    fn test_native_collision_preserves_externally_registered_actor() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let trader_id = TraderId::test_default();
        let clock = clock_factory.create_component_clock();

        let mut actor = TestDataActor::new(DataActorConfig {
            actor_id: Some(ActorId::from("External-001")),
            ..Default::default()
        });

        actor
            .register(trader_id, clock.clone(), cache.clone())
            .unwrap();
        register_component_actor(actor);

        let mut trader = Trader::new(
            trader_id,
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let actor_id = ActorId::from("External-001");
        trader
            .add_actor_id_for_lifecycle::<TestDataActor>(actor_id)
            .unwrap();
        let component = get_component(&actor_id.inner()).unwrap();

        let error = trader
            .add_strategy(TestStrategy::new(StrategyConfig {
                strategy_id: Some(StrategyId::from("External-001")),
                ..Default::default()
            }))
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            format!("Component {actor_id} is already registered with trader {trader_id}")
        );
        assert!(Rc::ptr_eq(
            &component,
            &get_component(&actor_id.inner()).unwrap()
        ));
        assert!(Rc::ptr_eq(
            &clock,
            &get_actor_unchecked::<TestDataActor>(&actor_id.inner()).clock_rc(),
        ));
        assert_eq!(trader.actor_ids(), vec![actor_id]);
        assert!(trader.strategy_ids().is_empty());
        assert!(trader.get_component_clocks().is_empty());
    }

    #[rstest]
    fn test_failed_initialization_preserves_untracked_global_registration() {
        use nautilus_common::actor::registry::registration_identity;

        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let trader_id = TraderId::test_default();
        let external_clock = clock_factory.create_component_clock();
        let actor_id = ActorId::from("UntrackedExternal-001");

        let mut external_actor = TestDataActor::new(DataActorConfig {
            actor_id: Some(actor_id),
            ..Default::default()
        });

        external_actor
            .register(trader_id, external_clock.clone(), cache.clone())
            .unwrap();
        register_component_actor(external_actor);

        let original_component = get_component(&actor_id.inner()).unwrap();
        let original_identity = registration_identity(&actor_id.inner()).unwrap();

        let mut already_initialized = TestDataActor::new(DataActorConfig {
            actor_id: Some(actor_id),
            ..Default::default()
        });

        already_initialized.initialize().unwrap();

        let mut trader = Trader::new(
            trader_id,
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        assert!(trader.add_actor(already_initialized).is_err());
        assert!(Rc::ptr_eq(
            &original_component,
            &get_component(&actor_id.inner()).unwrap(),
        ));
        assert!(Rc::ptr_eq(
            &original_identity,
            &registration_identity(&actor_id.inner()).unwrap(),
        ));
        assert!(Rc::ptr_eq(
            &external_clock,
            &get_actor_unchecked::<TestDataActor>(&actor_id.inner()).clock_rc(),
        ));
        assert!(trader.actor_ids().is_empty());
        assert!(trader.get_component_clocks().is_empty());
    }

    #[rstest]
    fn test_prepare_strategy_for_registration_is_idempotent() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let trader_id = TraderId::test_default();
        let instance_id = UUID4::new();

        let mut trader = Trader::new(
            trader_id,
            instance_id,
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let mut strategy = TestStrategy::new(StrategyConfig::default());

        let prepared_id = trader
            .prepare_strategy_for_registration(&mut strategy)
            .unwrap();
        assert_eq!(prepared_id, StrategyId::from("TestStrategy-000"));
        let core = StrategyNative::strategy_core(&strategy);
        assert_eq!(core.config.strategy_id, None);
        assert_eq!(core.config.order_id_tag, None);
        assert_eq!(core.strategy_id(), Some(prepared_id));
        assert_eq!(core.order_id_tag(), Some("000"));

        assert!(trader.add_strategy(strategy).is_ok());
        assert_eq!(trader.strategy_ids(), vec![prepared_id]);
    }

    #[rstest]
    fn test_add_strategy_with_duplicate_order_id_tag_fails() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let trader_id = TraderId::test_default();
        let instance_id = UUID4::new();

        let mut trader = Trader::new(
            trader_id,
            instance_id,
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let config = StrategyConfig {
            order_id_tag: Some("001".to_string()),
            ..Default::default()
        };

        let strategy1 = TestStrategy::new(config.clone());
        let strategy2 = TestStrategy::new(config);

        assert!(trader.add_strategy(strategy1).is_ok());
        assert_eq!(
            trader.strategy_ids(),
            vec![StrategyId::from("TestStrategy-001")]
        );

        let result = trader.add_strategy(strategy2);

        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("order_id_tag conflict")
        );
    }

    #[rstest]
    fn test_add_strategy_id_with_subscriptions_duplicate_order_id_tag_fails() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let trader_id = TraderId::test_default();
        let instance_id = UUID4::new();

        let mut trader = Trader::new(
            trader_id,
            instance_id,
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        assert!(
            trader
                .add_strategy_id_with_subscriptions::<TestStrategy>(StrategyId::from("Foo-001"))
                .is_ok()
        );

        let result =
            trader.add_strategy_id_with_subscriptions::<TestStrategy>(StrategyId::from("Bar-001"));

        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("order_id_tag conflict")
        );
        assert_eq!(trader.strategy_ids(), vec![StrategyId::from("Foo-001")]);
    }

    #[rstest]
    fn test_add_strategy_with_mismatched_strategy_id_and_order_id_tag_appends_tag() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let trader_id = TraderId::test_default();
        let instance_id = UUID4::new();

        let mut trader = Trader::new(
            trader_id,
            instance_id,
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("TestStrategy-001")),
            order_id_tag: Some("002".to_string()),
            ..Default::default()
        };

        let strategy = TestStrategy::new(config);

        assert!(trader.add_strategy(strategy).is_ok());
        assert_eq!(
            trader.strategy_ids(),
            vec![StrategyId::from("TestStrategy-001-002")]
        );
    }

    #[rstest]
    fn test_add_exec_algorithm_success() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let trader_id = TraderId::test_default();
        let instance_id = UUID4::new();

        let mut trader = Trader::new(
            trader_id,
            instance_id,
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let config = ExecutionAlgorithmConfig {
            exec_algorithm_id: Some(ExecAlgorithmId::from("TestExecutionAlgorithm")),
            ..Default::default()
        };

        let exec_algorithm = TestExecutionAlgorithm::new(config);
        let exec_algorithm_id = exec_algorithm.id();

        let result = trader.add_exec_algorithm(exec_algorithm);
        assert!(result.is_ok());
        assert_eq!(trader.exec_algorithm_count(), 1);
        assert_eq!(trader.component_count(), 1);
        assert!(trader.exec_algorithm_ids().contains(&exec_algorithm_id));
    }

    #[rstest]
    fn test_exec_algorithm_submit_from_order_event_defers_risk_denial() {
        std::thread::spawn(|| {
            msgbus::get_message_bus().borrow_mut().dispose();
            replace_exec_cmd_sender(Arc::new(SyncTradingCommandSender));

            let trader_id = TraderId::test_default();
            let instance_id = UUID4::new();
            let strategy_id = StrategyId::from("Callback-001");
            let exec_algorithm_id = ExecAlgorithmId::from("CALLBACK");
            let account_id = AccountId::from("SIM-001");
            let venue_order_id = VenueOrderId::from("V-PRIMARY-001");
            let parent_order_id = ClientOrderId::from("O-PRIMARY-001");
            let child_order_id = ClientOrderId::from("O-CHILD-001");
            let clock_factory = ClockFactory::test_default();
            let clock = clock_factory.clock();

            let msgbus = Rc::new(RefCell::new(MessageBus::new(
                trader_id,
                instance_id,
                Some("test".to_string()),
                None,
            )));

            set_message_bus(msgbus);

            let cache = Rc::new(RefCell::new(Cache::default()));
            let instrument = InstrumentAny::CurrencyPair(audusd_sim());
            let instrument_id = instrument.id();
            cache.borrow_mut().add_instrument(instrument).unwrap();

            let portfolio = Rc::new(RefCell::new(Portfolio::new(
                clock.clone(),
                cache.clone(),
                None,
            )));

            let risk_engine = Rc::new(RefCell::new(RiskEngine::new(
                RiskEngineConfig::default(),
                portfolio.borrow().clone_shallow(),
                clock.clone(),
                cache.clone(),
            )));

            let exec_engine = Rc::new(RefCell::new(ExecutionEngine::new(
                clock.clone(),
                cache.clone(),
                Some(ExecutionEngineConfig::default()),
            )));

            RiskEngine::register_msgbus_handlers(&risk_engine);
            ExecutionEngine::register_msgbus_handlers(&exec_engine);

            let parent = OrderTestBuilder::new(OrderType::Market)
                .trader_id(trader_id)
                .strategy_id(strategy_id)
                .instrument_id(instrument_id)
                .client_order_id(parent_order_id)
                .side(OrderSide::Buy)
                .quantity(Quantity::from("1000"))
                .exec_algorithm_id(exec_algorithm_id)
                .exec_spawn_id(parent_order_id)
                .build();
            let child = OrderTestBuilder::new(OrderType::Market)
                .trader_id(trader_id)
                .strategy_id(strategy_id)
                .instrument_id(instrument_id)
                .client_order_id(child_order_id)
                .side(OrderSide::Buy)
                .quantity(Quantity::from("100000000"))
                .exec_algorithm_id(exec_algorithm_id)
                .exec_spawn_id(child_order_id)
                .build();

            let config = ExecutionAlgorithmConfig {
                exec_algorithm_id: Some(exec_algorithm_id),
                ..Default::default()
            };

            let mut exec_algorithm = TestExecutionAlgorithm::new(config);
            exec_algorithm.submit_on_accept = Some(child);

            let mut trader = Trader::new(
                trader_id,
                instance_id,
                Environment::Backtest,
                clock_factory,
                cache.clone(),
                portfolio,
            );

            trader.add_exec_algorithm(exec_algorithm).unwrap();
            trader.start_components().unwrap();

            cache
                .borrow_mut()
                .add_order(parent.clone(), None, None, false)
                .unwrap();

            let submit = SubmitOrder::new(
                trader_id,
                None,
                strategy_id,
                instrument_id,
                parent.client_order_id(),
                parent.init_event().clone(),
                Some(exec_algorithm_id),
                None,
                None,
                UUID4::new(),
                clock.borrow().timestamp_ns(),
                None,
                None,
            );

            get_actor_unchecked::<TestExecutionAlgorithm>(&exec_algorithm_id.inner())
                .execute(TradingCommand::SubmitOrder(submit))
                .unwrap();

            let submitted = OrderEventAny::Submitted(
                OrderSubmittedSpec::builder()
                    .trader_id(trader_id)
                    .strategy_id(strategy_id)
                    .instrument_id(instrument_id)
                    .client_order_id(parent.client_order_id())
                    .account_id(account_id)
                    .build(),
            );
            let accepted = OrderEventAny::Accepted(
                OrderAcceptedSpec::builder()
                    .trader_id(trader_id)
                    .strategy_id(strategy_id)
                    .instrument_id(instrument_id)
                    .client_order_id(parent.client_order_id())
                    .venue_order_id(venue_order_id)
                    .account_id(account_id)
                    .build(),
            );
            msgbus::send_order_event(MessagingSwitchboard::exec_engine_process(), submitted);
            msgbus::send_order_event(MessagingSwitchboard::exec_engine_process(), accepted);

            {
                let cache = cache.borrow();
                let parent = cache.order(&parent.client_order_id()).unwrap();
                let child = cache.order(&child_order_id).unwrap();
                let exec_algorithm =
                    get_actor_unchecked::<TestExecutionAlgorithm>(&exec_algorithm_id.inner());

                assert!(!trading_cmd_queue_is_empty());
                assert_eq!(risk_engine.borrow().command_count(), 0);
                assert_eq!(exec_engine.borrow().event_count(), 2);
                assert_eq!(parent.status(), OrderStatus::Accepted);
                assert_eq!(parent.event_count(), 3);
                assert_eq!(child.status(), OrderStatus::Initialized);
                assert_eq!(child.event_count(), 1);
                assert_eq!(exec_algorithm.accepted_events, 1);
                assert_eq!(exec_algorithm.denied_events, 0);
                assert!(exec_algorithm.submit_on_accept.is_none());
            }

            drain_trading_cmd_queue();

            {
                let cache = cache.borrow();
                let parent = cache.order(&parent.client_order_id()).unwrap();
                let child = cache.order(&child_order_id).unwrap();
                let exec_algorithm =
                    get_actor_unchecked::<TestExecutionAlgorithm>(&exec_algorithm_id.inner());

                assert!(trading_cmd_queue_is_empty());
                assert_eq!(risk_engine.borrow().command_count(), 1);
                assert_eq!(exec_engine.borrow().event_count(), 3);
                assert_eq!(parent.status(), OrderStatus::Accepted);
                assert_eq!(parent.event_count(), 3);
                assert_eq!(child.status(), OrderStatus::Denied);
                assert_eq!(child.event_count(), 2);
                assert_eq!(
                    child.last_event().message(),
                    Some("QUANTITY_EXCEEDS_MAXIMUM: effective=100000000, max=1000000".into())
                );
                assert_eq!(exec_algorithm.accepted_events, 1);
                assert_eq!(exec_algorithm.denied_events, 1);
                assert!(exec_algorithm.submit_on_accept.is_none());
            }
        })
        .join()
        .unwrap();
    }

    #[rstest]
    #[case::queued(false, 1)]
    #[case::queued_after_stop_and_resume(true, 0)]
    fn test_exec_algorithm_restores_cached_strategy_subscriptions_on_start_and_restart(
        #[case] stale: bool,
        #[case] expected: usize,
    ) {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let trader_id = TraderId::test_default();
        let instance_id = UUID4::new();
        let unique = UUID4::new();
        let exec_algorithm_id = ExecAlgorithmId::from(format!("RECOVERY-{unique}"));
        let other_algorithm_id = ExecAlgorithmId::from(format!("OTHER-{unique}"));
        let strategy_a = StrategyId::from(format!("RecoveryA-{unique}"));
        let strategy_b = StrategyId::from(format!("RecoveryB-{unique}"));
        let terminal_strategy = StrategyId::from(format!("Terminal-{unique}"));
        let external_strategy = StrategyId::external();

        let order_a = add_cached_exec_order(
            &cache,
            ClientOrderId::from(format!("O-A1-{unique}")),
            strategy_a,
            Some(exec_algorithm_id),
            false,
        );
        add_cached_exec_order(
            &cache,
            ClientOrderId::from(format!("O-A2-{unique}")),
            strategy_a,
            Some(exec_algorithm_id),
            false,
        );
        add_cached_exec_order(
            &cache,
            ClientOrderId::from(format!("O-B-{unique}")),
            strategy_b,
            Some(exec_algorithm_id),
            false,
        );
        add_cached_exec_order(
            &cache,
            ClientOrderId::from(format!("O-TERMINAL-{unique}")),
            terminal_strategy,
            Some(exec_algorithm_id),
            true,
        );
        add_cached_exec_order(
            &cache,
            ClientOrderId::from(format!("O-OTHER-{unique}")),
            StrategyId::from(format!("Other-{unique}")),
            Some(other_algorithm_id),
            false,
        );
        add_cached_exec_order(
            &cache,
            ClientOrderId::from(format!("O-EXTERNAL-{unique}")),
            external_strategy,
            None,
            false,
        );

        let mut primary = OrderTestBuilder::new(OrderType::Market)
            .client_order_id(ClientOrderId::from(format!("O-PRIMARY-{unique}")))
            .strategy_id(strategy_a)
            .instrument_id(InstrumentId::test_default())
            .quantity(Quantity::from(2))
            .exec_algorithm_id(exec_algorithm_id)
            .exec_spawn_id(ClientOrderId::from(format!("O-PRIMARY-{unique}")))
            .build();
        cache
            .borrow_mut()
            .add_order(primary.clone(), None, None, false)
            .unwrap();
        let primary_id = primary.client_order_id();
        let cache_for_check = cache.clone();

        let mut trader = Trader::new(
            trader_id,
            instance_id,
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let config = ExecutionAlgorithmConfig {
            exec_algorithm_id: Some(exec_algorithm_id),
            ..Default::default()
        };

        trader
            .add_exec_algorithm(TestExecutionAlgorithm::new(config))
            .unwrap();

        // Prepare the reduced child before start_components installs strategy subscriptions
        // so the setup OrderUpdated does not re-enter the algorithm synchronously
        let spawned_child = {
            let mut registered =
                get_actor_unchecked::<TestExecutionAlgorithm>(&exec_algorithm_id.inner());
            let child = registered
                .spawn_market(
                    &mut primary,
                    Quantity::from(1),
                    TimeInForce::Ioc,
                    false,
                    None,
                    true,
                )
                .unwrap();
            let child = OrderAny::Market(child);
            cache_for_check
                .borrow_mut()
                .add_order(child.clone(), None, None, false)
                .unwrap();
            assert_eq!(
                cache_for_check
                    .borrow()
                    .order(&primary_id)
                    .unwrap()
                    .quantity(),
                Quantity::from(1),
            );
            child
        };

        trader.start_components().unwrap();

        assert_eq!(order_a.exec_spawn_id(), Some(order_a.client_order_id()));

        {
            let registered =
                get_actor_unchecked::<TestExecutionAlgorithm>(&exec_algorithm_id.inner());
            assert!(registered.core.is_strategy_subscribed(&strategy_a));
            assert!(registered.core.is_strategy_subscribed(&strategy_b));
            assert!(!registered.core.is_strategy_subscribed(&terminal_strategy));
            assert!(!registered.core.is_strategy_subscribed(&external_strategy));
        }

        let rejected = OrderEventAny::Rejected(
            OrderRejectedSpec::builder()
                .trader_id(spawned_child.trader_id())
                .strategy_id(strategy_a)
                .instrument_id(spawned_child.instrument_id())
                .client_order_id(spawned_child.client_order_id())
                .account_id(AccountId::test_default())
                .reason("TEST_REJECTED".into())
                .build(),
        );
        cache_for_check
            .borrow_mut()
            .update_order(&rejected)
            .unwrap();
        let updated = OrderEventAny::Updated(
            OrderUpdatedSpec::builder()
                .trader_id(order_a.trader_id())
                .strategy_id(strategy_a)
                .instrument_id(order_a.instrument_id())
                .client_order_id(order_a.client_order_id())
                .build(),
        );
        let filled = OrderEventAny::Filled(
            OrderFilledSpec::builder()
                .trader_id(order_a.trader_id())
                .strategy_id(strategy_a)
                .instrument_id(order_a.instrument_id())
                .client_order_id(order_a.client_order_id())
                .build(),
        );
        let position = PositionEvent::PositionAdjusted(PositionAdjusted::new(
            trader_id,
            strategy_a,
            InstrumentId::test_default(),
            PositionId::from(format!("P-{unique}")),
            AccountId::test_default(),
            PositionAdjustmentType::Funding,
            None,
            None,
            None,
            UUID4::new(),
            0.into(),
            0.into(),
        ));

        let _queued_delivery = QueuedCallbackScope::enter();
        let order_topic = format!("events.order.{strategy_a}");
        msgbus::publish_order_event(order_topic.clone().into(), &rejected);
        msgbus::publish_order_event(order_topic.clone().into(), &updated);
        msgbus::publish_order_event(order_topic.into(), &filled);
        msgbus::publish_position_event(format!("events.position.{strategy_a}").into(), &position);

        {
            let mut registered =
                get_actor_unchecked::<TestExecutionAlgorithm>(&exec_algorithm_id.inner());

            let received = (
                registered.rejected_events,
                registered.updated_events,
                registered.filled_events,
                registered.position_events,
            );

            if stale {
                Component::stop(&mut *registered).unwrap();
                Component::resume(&mut *registered).unwrap();
            }

            drop(registered);

            assert_eq!(received, (0, 0, 0, 0));
            assert_eq!(drain_callbacks(8), Ok(false));
        }

        {
            let registered =
                get_actor_unchecked::<TestExecutionAlgorithm>(&exec_algorithm_id.inner());
            assert_eq!(registered.rejected_events, expected);
            // Native restoration publishes one live OrderUpdated during rejection maintenance
            assert_eq!(registered.updated_events, expected + 1);
            assert_eq!(registered.filled_events, expected);
            assert_eq!(registered.position_events, expected);
            assert_eq!(registered.restorations, 0);
            assert_eq!(
                cache_for_check
                    .borrow()
                    .order(&primary_id)
                    .unwrap()
                    .quantity(),
                Quantity::from(2),
            );
        }

        trader.stop_components().unwrap();
        trader.reset_components().unwrap();

        {
            let registered =
                get_actor_unchecked::<TestExecutionAlgorithm>(&exec_algorithm_id.inner());
            assert!(!registered.core.is_strategy_subscribed(&strategy_a));
            assert!(!registered.core.is_strategy_subscribed(&strategy_b));
        }

        trader.start_components().unwrap();

        {
            let registered =
                get_actor_unchecked::<TestExecutionAlgorithm>(&exec_algorithm_id.inner());
            assert!(registered.core.is_strategy_subscribed(&strategy_a));
            assert!(registered.core.is_strategy_subscribed(&strategy_b));
        }

        trader.stop_components().unwrap();
        trader.clear_exec_algorithms().unwrap();
        assert!(trader.exec_algorithm_restore_fns.is_empty());
        assert!(trader.exec_algorithm_cleanup_fns.is_empty());
    }

    #[rstest]
    fn test_exec_algorithm_restores_cached_strategy_subscriptions_synchronous() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let trader_id = TraderId::test_default();
        let instance_id = UUID4::new();
        let unique = UUID4::new();
        let exec_algorithm_id = ExecAlgorithmId::from(format!("SYNC-RECOVERY-{unique}"));
        let strategy_a = StrategyId::from(format!("SyncRecoveryA-{unique}"));
        let strategy_b = StrategyId::from(format!("SyncRecoveryB-{unique}"));
        let terminal_strategy = StrategyId::from(format!("SyncTerminal-{unique}"));

        let order_a = add_cached_exec_order(
            &cache,
            ClientOrderId::from(format!("O-SYNC-A1-{unique}")),
            strategy_a,
            Some(exec_algorithm_id),
            false,
        );
        add_cached_exec_order(
            &cache,
            ClientOrderId::from(format!("O-SYNC-B-{unique}")),
            strategy_b,
            Some(exec_algorithm_id),
            false,
        );
        add_cached_exec_order(
            &cache,
            ClientOrderId::from(format!("O-SYNC-TERMINAL-{unique}")),
            terminal_strategy,
            Some(exec_algorithm_id),
            true,
        );

        let mut trader = Trader::new(
            trader_id,
            instance_id,
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let config = ExecutionAlgorithmConfig {
            exec_algorithm_id: Some(exec_algorithm_id),
            ..Default::default()
        };

        trader
            .add_exec_algorithm(TestExecutionAlgorithm::new(config))
            .unwrap();
        trader.start_components().unwrap();

        {
            let registered =
                get_actor_unchecked::<TestExecutionAlgorithm>(&exec_algorithm_id.inner());
            assert!(registered.core.is_strategy_subscribed(&strategy_a));
            assert!(registered.core.is_strategy_subscribed(&strategy_b));
            assert!(!registered.core.is_strategy_subscribed(&terminal_strategy));
        }

        let rejected = OrderEventAny::Rejected(
            OrderRejectedSpec::builder()
                .trader_id(order_a.trader_id())
                .strategy_id(strategy_a)
                .instrument_id(order_a.instrument_id())
                .client_order_id(order_a.client_order_id())
                .account_id(AccountId::test_default())
                .reason("TEST_REJECTED".into())
                .build(),
        );
        let updated = OrderEventAny::Updated(
            OrderUpdatedSpec::builder()
                .trader_id(order_a.trader_id())
                .strategy_id(strategy_a)
                .instrument_id(order_a.instrument_id())
                .client_order_id(order_a.client_order_id())
                .build(),
        );
        let filled = OrderEventAny::Filled(
            OrderFilledSpec::builder()
                .trader_id(order_a.trader_id())
                .strategy_id(strategy_a)
                .instrument_id(order_a.instrument_id())
                .client_order_id(order_a.client_order_id())
                .build(),
        );
        let position = PositionEvent::PositionAdjusted(PositionAdjusted::new(
            trader_id,
            strategy_a,
            InstrumentId::test_default(),
            PositionId::from(format!("P-SYNC-{unique}")),
            AccountId::test_default(),
            PositionAdjustmentType::Funding,
            None,
            None,
            None,
            UUID4::new(),
            0.into(),
            0.into(),
        ));

        let order_topic = format!("events.order.{strategy_a}");
        msgbus::publish_order_event(order_topic.clone().into(), &rejected);
        msgbus::publish_order_event(order_topic.clone().into(), &updated);
        msgbus::publish_order_event(order_topic.into(), &filled);
        msgbus::publish_position_event(format!("events.position.{strategy_a}").into(), &position);

        {
            let registered =
                get_actor_unchecked::<TestExecutionAlgorithm>(&exec_algorithm_id.inner());
            assert_eq!(registered.rejected_events, 1);
            assert_eq!(registered.updated_events, 1);
            assert_eq!(registered.filled_events, 1);
            assert_eq!(registered.position_events, 1);
            assert_eq!(registered.restorations, 0);
        }

        trader.stop_components().unwrap();
        trader.reset_components().unwrap();

        {
            let registered =
                get_actor_unchecked::<TestExecutionAlgorithm>(&exec_algorithm_id.inner());
            assert!(!registered.core.is_strategy_subscribed(&strategy_a));
            assert!(!registered.core.is_strategy_subscribed(&strategy_b));
        }

        trader.start_components().unwrap();

        {
            let registered =
                get_actor_unchecked::<TestExecutionAlgorithm>(&exec_algorithm_id.inner());
            assert!(registered.core.is_strategy_subscribed(&strategy_a));
            assert!(registered.core.is_strategy_subscribed(&strategy_b));
        }

        trader.stop_components().unwrap();
        trader.clear_exec_algorithms().unwrap();
        assert!(trader.exec_algorithm_restore_fns.is_empty());
        assert!(trader.exec_algorithm_cleanup_fns.is_empty());
    }

    #[rstest]
    fn test_trader_exec_algorithm_subscription_lifecycle_bypasses_overrides() {
        #[derive(Debug)]
        struct OverridingSubscriptionAlgorithm {
            core: ExecutionAlgorithmCore,
            subscribe_overrides: Rc<Cell<usize>>,
            unsubscribe_overrides: Rc<Cell<usize>>,
            order_events: Rc<Cell<usize>>,
            position_events: Rc<Cell<usize>>,
        }

        impl DataActor for OverridingSubscriptionAlgorithm {}

        nautilus_execution_algorithm!(OverridingSubscriptionAlgorithm, {
            fn on_order(&mut self, _order: OrderAny) -> anyhow::Result<()> {
                Ok(())
            }

            fn on_order_event(&mut self, _event: OrderEventAny) {
                self.order_events.set(self.order_events.get() + 1);
            }

            fn on_position_event(&mut self, _event: PositionEvent) {
                self.position_events.set(self.position_events.get() + 1);
            }

            fn subscribe_to_strategy_events(&mut self, _strategy_id: StrategyId) {
                self.subscribe_overrides
                    .set(self.subscribe_overrides.get() + 1);
            }

            fn unsubscribe_all_strategy_events(&mut self) {
                self.unsubscribe_overrides
                    .set(self.unsubscribe_overrides.get() + 1);
            }
        });

        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let unique = UUID4::new();
        let trader_id = TraderId::test_default();
        let instance_id = UUID4::new();

        let exec_algorithm_id = ExecAlgorithmId::from(format!("ALGO-SUB-OVR-{unique}"));
        let strategy_id = StrategyId::from(format!("S-SUB-OVR-{unique}"));
        let order = add_cached_exec_order(
            &cache,
            ClientOrderId::from(format!("O-SUB-OVR-{unique}")),
            strategy_id,
            Some(exec_algorithm_id),
            false,
        );

        let subscribe_overrides = Rc::new(Cell::new(0));
        let unsubscribe_overrides = Rc::new(Cell::new(0));
        let order_events = Rc::new(Cell::new(0));
        let position_events = Rc::new(Cell::new(0));

        let mut trader = Trader::new(
            trader_id,
            instance_id,
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        trader
            .add_exec_algorithm(OverridingSubscriptionAlgorithm {
                core: ExecutionAlgorithmCore::new(ExecutionAlgorithmConfig {
                    exec_algorithm_id: Some(exec_algorithm_id),
                    ..Default::default()
                }),
                subscribe_overrides: subscribe_overrides.clone(),
                unsubscribe_overrides: unsubscribe_overrides.clone(),
                order_events: order_events.clone(),
                position_events: position_events.clone(),
            })
            .unwrap();

        trader.start_components().unwrap();

        {
            let registered =
                get_actor_unchecked::<OverridingSubscriptionAlgorithm>(&exec_algorithm_id.inner());
            assert!(registered.core.is_strategy_subscribed(&strategy_id));
            assert_eq!(subscribe_overrides.get(), 0);
            assert_eq!(unsubscribe_overrides.get(), 0);
        }

        let order_event = OrderEventAny::Updated(
            OrderUpdatedSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(strategy_id)
                .instrument_id(order.instrument_id())
                .client_order_id(order.client_order_id())
                .build(),
        );
        let position_event = PositionEvent::PositionAdjusted(PositionAdjusted::new(
            trader_id,
            strategy_id,
            InstrumentId::test_default(),
            PositionId::from(format!("P-SUB-OVR-{unique}")),
            AccountId::test_default(),
            PositionAdjustmentType::Funding,
            None,
            None,
            None,
            UUID4::new(),
            0.into(),
            0.into(),
        ));
        msgbus::publish_order_event(format!("events.order.{strategy_id}").into(), &order_event);
        msgbus::publish_position_event(
            format!("events.position.{strategy_id}").into(),
            &position_event,
        );
        assert_eq!(order_events.get(), 1);
        assert_eq!(position_events.get(), 1);

        // Cleanup on removal bypasses unsubscribe_all_strategy_events override and removes handlers
        trader.stop_components().unwrap();
        trader.clear_exec_algorithms().unwrap();
        assert_eq!(subscribe_overrides.get(), 0);
        assert_eq!(unsubscribe_overrides.get(), 0);

        // Re-register under the same ID without re-subscribing so any leaked handler delivers
        let probe_orders = Rc::new(Cell::new(0));
        let probe_positions = Rc::new(Cell::new(0));
        trader
            .add_exec_algorithm(OverridingSubscriptionAlgorithm {
                core: ExecutionAlgorithmCore::new(ExecutionAlgorithmConfig {
                    exec_algorithm_id: Some(exec_algorithm_id),
                    ..Default::default()
                }),
                subscribe_overrides,
                unsubscribe_overrides,
                order_events: probe_orders.clone(),
                position_events: probe_positions.clone(),
            })
            .unwrap();

        start_component(&exec_algorithm_id.inner()).unwrap();

        msgbus::publish_order_event(format!("events.order.{strategy_id}").into(), &order_event);
        msgbus::publish_position_event(
            format!("events.position.{strategy_id}").into(),
            &position_event,
        );
        assert_eq!(probe_orders.get(), 0);
        assert_eq!(probe_positions.get(), 0);

        trader.stop_components().unwrap();
        trader.clear_exec_algorithms().unwrap();
    }

    #[rstest]
    #[case::components_author_only(false, false)]
    #[case::components_forward_default(false, true)]
    #[case::backtest_author_only(true, false)]
    #[case::backtest_forward_default(true, true)]
    fn test_exec_algorithm_reset_prepares_state_once(
        #[case] backtest: bool,
        #[case] forward_default: bool,
    ) {
        #[derive(Debug)]
        struct ResetAlgorithm {
            core: ExecutionAlgorithmCore,
            primary_id: ClientOrderId,
            strategy_id: StrategyId,
            reset_calls: usize,
            forward_default: bool,
        }

        impl DataActor for ResetAlgorithm {
            fn on_reset(&mut self) -> anyhow::Result<()> {
                let sequence = self.core.spawn_sequence(&self.primary_id);
                anyhow::ensure!(
                    sequence.is_none(),
                    "Found a stale spawn sequence: {sequence:?}"
                );
                anyhow::ensure!(
                    !self.core.is_strategy_subscribed(&self.strategy_id),
                    "Found a stale strategy subscription"
                );
                self.reset_calls += 1;

                let child_id = self.core.spawn_client_order_id(&self.primary_id);
                anyhow::ensure!(
                    child_id == ClientOrderId::from("RESET-PRIMARY-E1"),
                    "Expected the first child order ID, found {child_id}"
                );

                if self.forward_default {
                    ExecutionAlgorithm::on_reset(self)?;
                    ExecutionAlgorithm::on_reset(self)?;
                }

                Ok(())
            }
        }

        nautilus_execution_algorithm!(ResetAlgorithm, {
            fn on_order(&mut self, _order: OrderAny) -> anyhow::Result<()> {
                Ok(())
            }
        });

        let (bus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        set_message_bus(bus);

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        trader.initialize().unwrap();

        let id = ExecAlgorithmId::from("ResetAlgorithm");
        let primary_id = ClientOrderId::from("RESET-PRIMARY");
        let strategy_id = StrategyId::from("RESET-001");

        let mut algorithm = ResetAlgorithm {
            core: ExecutionAlgorithmCore::new(ExecutionAlgorithmConfig {
                exec_algorithm_id: Some(id),
                ..Default::default()
            }),
            primary_id,
            strategy_id,
            reset_calls: 0,
            forward_default,
        };

        let _ = algorithm.core.spawn_client_order_id(&primary_id);
        let _ = algorithm.core.spawn_client_order_id(&primary_id);
        algorithm.subscribe_to_strategy_events(strategy_id);
        trader.add_exec_algorithm(algorithm).unwrap();

        let order = OrderEventAny::Accepted(OrderAccepted::test_default());
        let position = PositionEvent::PositionAdjusted(PositionAdjusted::new(
            TraderId::test_default(),
            strategy_id,
            InstrumentId::test_default(),
            PositionId::from("RESET-POSITION"),
            AccountId::test_default(),
            PositionAdjustmentType::Funding,
            None,
            None,
            None,
            UUID4::new(),
            0.into(),
            0.into(),
        ));

        let _queued = QueuedCallbackScope::enter();

        let assert_subscribed = |expected| {
            msgbus::publish_order_event(get_event_order_topic(strategy_id), &order);
            assert_eq!(drain_callbacks(0), Ok(expected));
            assert_eq!(drain_callbacks(1), Ok(false));

            msgbus::publish_position_event(get_event_position_topic(strategy_id), &position);
            assert_eq!(drain_callbacks(0), Ok(expected));
            assert_eq!(drain_callbacks(1), Ok(false));
        };

        assert_subscribed(true);

        if backtest {
            trader.reset_backtest().unwrap();
        } else {
            trader.reset_components().unwrap();
        }

        let entry = ActorEntry::<ResetAlgorithm>::find(&id.inner()).unwrap();
        let state = entry
            .read(|algo| (algo.reset_calls, algo.core.spawn_sequence(&primary_id)))
            .unwrap();
        assert_eq!(state, (1, Some(1)));
        assert_subscribed(false);
    }

    #[cfg(feature = "python")]
    #[rstest]
    #[case::standalone(None, false, false)]
    #[case::components(Some(false), false, false)]
    #[case::backtest(Some(true), false, false)]
    #[case::reset_from_finalizer(Some(false), true, false)]
    #[case::backtest_with_intervening_reset(Some(true), false, true)]
    fn test_python_exec_algorithm_reset_clears_state_before_hook(
        #[case] backtest: Option<bool>,
        #[case] reset_from_finalizer: bool,
        #[case] intervening_reset: bool,
    ) {
        Python::initialize();
        let (_bus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        trader.initialize().unwrap();

        Python::attach(|py| {
            let globals = PyDict::new(py);
            globals
                .set_item("ExecutionAlgorithm", py.get_type::<PyExecutionAlgorithm>())
                .unwrap();
            globals
                .set_item("Strategy", py.get_type::<PyStrategy>())
                .unwrap();
            py.run(
                c_str!(
                    r"
class ResetAlgorithm(ExecutionAlgorithm):
    def on_reset(self):
        self.calls.append(self.probe())

class ResetObserver(Strategy):
    def on_reset(self):
        if self.reset_algorithm:
            algorithm.reset()
        self.observe()

class ResetFinalizer:
    def __call__(self, _value):
        pass

    def __del__(self):
        try:
            algorithm.seed_reset_state()
            algorithm.reset()
        except Exception as error:
            finalizer_errors.append(str(error))

algorithm = ResetAlgorithm()
algorithm.calls = []
finalizer_errors = []
"
                ),
                Some(&globals),
                None,
            )
            .unwrap();
            let algorithm = globals.get_item("algorithm").unwrap().unwrap();
            let native = algorithm
                .extract::<PyRef<PyExecutionAlgorithm>>()
                .unwrap()
                .clone();
            let id = trader
                .add_py_execution_algorithm_instance(native)
                .unwrap()
                .inner();
            let primary_id = ClientOrderId::from("PY-RESET-PRIMARY");
            let strategy_id = StrategyId::from("PY-RESET-001");
            let entry = ActorEntry::<PyExecutionAlgorithmInner>::find(&id).unwrap();
            entry
                .step(|algo| {
                    let _ = algo
                        .exec_algorithm_core_mut()
                        .spawn_client_order_id(&primary_id);
                    algo.subscribe_to_strategy_events(strategy_id);
                })
                .unwrap();

            let probe = PyCFunction::new_closure(py, None, None, move |_, _| {
                ActorEntry::<PyExecutionAlgorithmInner>::find(&id)
                    .unwrap()
                    .step(|algo| {
                        let core = algo.exec_algorithm_core();

                        (
                            core.spawn_sequence(&primary_id),
                            core.is_strategy_subscribed(&strategy_id),
                        )
                    })
                    .unwrap()
            })
            .unwrap();

            algorithm.setattr("probe", probe).unwrap();

            if backtest == Some(true) || reset_from_finalizer {
                let observe = PyCFunction::new_closure(py, None, None, move |_, _| {
                    ActorEntry::<PyExecutionAlgorithmInner>::find(&id)
                        .unwrap()
                        .step(|algo| {
                            let core = algo.exec_algorithm_core_mut();
                            assert_eq!(core.spawn_sequence(&primary_id), None);
                            assert!(!core.is_strategy_subscribed(&strategy_id));
                            let _ = core.spawn_client_order_id(&primary_id);
                            algo.subscribe_to_strategy_events(strategy_id);
                        })
                        .unwrap();
                })
                .unwrap();

                if reset_from_finalizer {
                    algorithm.setattr("seed_reset_state", observe).unwrap();
                    py.run(
                        c_str!("algorithm.subscribe_topic('algorithm.reset', ResetFinalizer())"),
                        Some(&globals),
                        None,
                    )
                    .unwrap();
                } else {
                    let observer = globals
                        .get_item("ResetObserver")
                        .unwrap()
                        .unwrap()
                        .call0()
                        .unwrap();
                    observer.setattr("observe", observe).unwrap();
                    observer
                        .setattr("reset_algorithm", intervening_reset)
                        .unwrap();
                    trader
                        .add_python_strategy_instance(&observer.unbind())
                        .unwrap();
                }
            }

            let _queued = QueuedCallbackScope::enter();

            match backtest {
                None => {
                    algorithm.call_method0("reset").unwrap();
                }
                Some(false) => trader.reset_components().unwrap(),
                Some(true) => trader.reset_backtest().unwrap(),
            }

            let calls = algorithm.getattr("calls").unwrap();
            let observed_early_reset = backtest == Some(true) && !intervening_reset;
            let mut expected = vec![(observed_early_reset.then_some(1), observed_early_reset)];
            if reset_from_finalizer || intervening_reset {
                expected.push((None, false));
            }

            assert_eq!(
                calls.extract::<Vec<(Option<u32>, bool)>>().unwrap(),
                expected
            );
            let finalizer_errors = globals.get_item("finalizer_errors").unwrap().unwrap();
            assert_eq!(
                finalizer_errors.extract::<Vec<String>>().unwrap(),
                Vec::<String>::new()
            );
        });
    }

    #[rstest]
    fn test_exec_algorithm_start_failure_cleans_all_restored_subscriptions() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let trader_id = TraderId::test_default();
        let instance_id = UUID4::new();
        let unique = UUID4::new();
        let running_algorithm_id = ExecAlgorithmId::from(format!("RUNNING-{unique}"));
        let failing_algorithm_id = ExecAlgorithmId::from(format!("FAIL-{unique}"));
        let running_strategy_id = StrategyId::from(format!("Running-{unique}"));
        let failing_strategy_id = StrategyId::from(format!("Failing-{unique}"));
        add_cached_exec_order(
            &cache,
            ClientOrderId::from(format!("O-RUNNING-{unique}")),
            running_strategy_id,
            Some(running_algorithm_id),
            false,
        );
        add_cached_exec_order(
            &cache,
            ClientOrderId::from(format!("O-FAILING-{unique}")),
            failing_strategy_id,
            Some(failing_algorithm_id),
            false,
        );

        let mut trader = Trader::new(
            trader_id,
            instance_id,
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let running_config = ExecutionAlgorithmConfig {
            exec_algorithm_id: Some(running_algorithm_id),
            ..Default::default()
        };

        trader
            .add_exec_algorithm(TestExecutionAlgorithm::new(running_config))
            .unwrap();

        let failing_config = ExecutionAlgorithmConfig {
            exec_algorithm_id: Some(failing_algorithm_id),
            ..Default::default()
        };

        let mut failing_algorithm = TestExecutionAlgorithm::new(failing_config);
        failing_algorithm.fail_start = true;
        trader.add_exec_algorithm(failing_algorithm).unwrap();
        trader.initialize().unwrap();
        let trader = Rc::new(RefCell::new(trader));

        let error = Trader::start_with_component_callbacks(&trader).unwrap_err();

        assert!(
            error
                .to_string()
                .contains("test execution algorithm start failure")
        );

        {
            let running =
                get_actor_unchecked::<TestExecutionAlgorithm>(&running_algorithm_id.inner());
            let failing =
                get_actor_unchecked::<TestExecutionAlgorithm>(&failing_algorithm_id.inner());
            assert!(!running.core.is_strategy_subscribed(&running_strategy_id));
            assert!(!failing.core.is_strategy_subscribed(&failing_strategy_id));
        }

        trader.borrow_mut().stop_after_start_failure().unwrap();

        let running = get_actor_unchecked::<TestExecutionAlgorithm>(&running_algorithm_id.inner());
        assert!(!running.core.is_strategy_subscribed(&running_strategy_id));
    }

    #[rstest]
    fn test_strategy_start_failure_rolls_back_algorithm_subscriptions(
        #[values(false, true)] callbacks: bool,
    ) {
        let (_bus, cache, portfolio, _data, _risk, _exec, clocks) = create_trader_components();
        let algorithm_id = ExecAlgorithmId::from("ROLLBACK");
        let strategy_id = StrategyId::from("Start-001");
        add_cached_exec_order(
            &cache,
            ClientOrderId::from("O-RESTORE"),
            strategy_id,
            Some(algorithm_id),
            false,
        );

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clocks,
            cache,
            portfolio,
        );

        trader
            .add_exec_algorithm(TestExecutionAlgorithm::new(ExecutionAlgorithmConfig {
                exec_algorithm_id: Some(algorithm_id),
                ..Default::default()
            }))
            .unwrap();

        trader
            .add_strategy(TestStrategy::new(StrategyConfig {
                strategy_id: Some(strategy_id),
                ..Default::default()
            }))
            .unwrap();

        let mut failing = TestStrategy::new(StrategyConfig {
            strategy_id: Some(StrategyId::from("Fail-002")),
            ..Default::default()
        });

        failing.fail_start = true;
        trader.add_strategy(failing).unwrap();
        trader.initialize().unwrap();
        let trader = Rc::new(RefCell::new(trader));
        let result = if callbacks {
            Trader::start_with_component_callbacks(&trader)
        } else {
            trader.borrow_mut().start()
        };

        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("test strategy start failure")
        );
        assert!(
            !get_actor_unchecked::<TestExecutionAlgorithm>(&algorithm_id.inner())
                .core
                .is_strategy_subscribed(&strategy_id)
        );
        trader.borrow_mut().stop_after_start_failure().unwrap();

        for id in [
            algorithm_id.inner(),
            strategy_id.inner(),
            Ustr::from("Fail-002"),
        ] {
            assert_eq!(component_state(&id).unwrap(), ComponentState::Stopped);
        }
    }

    #[rstest]
    fn test_start_components_failure_cleans_previously_restored_subscriptions() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let trader_id = TraderId::test_default();
        let instance_id = UUID4::new();
        let unique = UUID4::new();
        let running_algorithm_id = ExecAlgorithmId::from(format!("DIRECT-RUNNING-{unique}"));
        let failing_algorithm_id = ExecAlgorithmId::from(format!("DIRECT-FAIL-{unique}"));
        let running_strategy_id = StrategyId::from(format!("DirectRunning-{unique}"));
        let failing_strategy_id = StrategyId::from(format!("DirectFailing-{unique}"));
        add_cached_exec_order(
            &cache,
            ClientOrderId::from(format!("O-DIRECT-RUNNING-{unique}")),
            running_strategy_id,
            Some(running_algorithm_id),
            false,
        );
        add_cached_exec_order(
            &cache,
            ClientOrderId::from(format!("O-DIRECT-FAILING-{unique}")),
            failing_strategy_id,
            Some(failing_algorithm_id),
            false,
        );

        let mut trader = Trader::new(
            trader_id,
            instance_id,
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        trader
            .add_exec_algorithm(TestExecutionAlgorithm::new(ExecutionAlgorithmConfig {
                exec_algorithm_id: Some(running_algorithm_id),
                ..Default::default()
            }))
            .unwrap();

        let mut failing_algorithm = TestExecutionAlgorithm::new(ExecutionAlgorithmConfig {
            exec_algorithm_id: Some(failing_algorithm_id),
            ..Default::default()
        });

        failing_algorithm.fail_start = true;
        trader.add_exec_algorithm(failing_algorithm).unwrap();

        let error = trader.start_components().unwrap_err();

        assert!(
            error
                .to_string()
                .contains("test execution algorithm start failure")
        );
        let running = get_actor_unchecked::<TestExecutionAlgorithm>(&running_algorithm_id.inner());
        let failing = get_actor_unchecked::<TestExecutionAlgorithm>(&failing_algorithm_id.inner());
        assert!(!running.core.is_strategy_subscribed(&running_strategy_id));
        assert!(!failing.core.is_strategy_subscribed(&failing_strategy_id));
    }

    #[rstest]
    fn test_cannot_add_exec_algorithm_while_running() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let trader_id = TraderId::test_default();
        let instance_id = UUID4::new();

        let mut trader = Trader::new(
            trader_id,
            instance_id,
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        trader.state = ComponentState::Running;

        let config = ExecutionAlgorithmConfig {
            exec_algorithm_id: Some(ExecAlgorithmId::from("TestExecutionAlgorithm")),
            ..Default::default()
        };

        let exec_algorithm = TestExecutionAlgorithm::new(config);

        let result = trader.add_exec_algorithm(exec_algorithm);
        assert!(result.is_err());
        assert_eq!(
            result.unwrap_err().to_string(),
            "Cannot add execution algorithms to running trader"
        );
        assert_eq!(trader.exec_algorithm_count(), 0);
    }

    #[rstest]
    fn test_component_lifecycle() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let trader_id = TraderId::test_default();
        let instance_id = UUID4::new();

        let mut trader = Trader::new(
            trader_id,
            instance_id,
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        // Add components
        let actor = TestDataActor::new(DataActorConfig::default());

        let strategy_config = StrategyConfig {
            strategy_id: Some(StrategyId::from("Test-Strategy")),
            ..Default::default()
        };

        let strategy = TestStrategy::new(strategy_config);

        let exec_algorithm_config = ExecutionAlgorithmConfig {
            exec_algorithm_id: Some(ExecAlgorithmId::from("TestExecutionAlgorithm")),
            ..Default::default()
        };

        let exec_algorithm = TestExecutionAlgorithm::new(exec_algorithm_config);

        assert!(trader.add_actor(actor).is_ok());
        assert!(trader.add_strategy(strategy).is_ok());
        assert!(trader.add_exec_algorithm(exec_algorithm).is_ok());
        assert_eq!(trader.component_count(), 3);

        // Test start components
        let start_result = trader.start_components();
        assert!(start_result.is_ok(), "{:?}", start_result.unwrap_err());

        // Test stop components
        assert!(trader.stop_components().is_ok());

        // Test reset components
        assert!(trader.reset_components().is_ok());

        // Test dispose components
        assert!(trader.dispose_components().is_ok());
        assert_eq!(trader.component_count(), 0);
    }

    #[rstest]
    #[case::current(false, &["order", "position"])]
    #[case::stopped_and_resumed(true, &[])]
    fn test_queued_strategy_events_run_at_the_drain_in_publication_order(
        #[case] stale: bool,
        #[case] expected: &[&str],
    ) {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let strategy_id = StrategyId::from("Recording-001");

        let strategy = EventRecordingStrategy {
            core: StrategyCore::new(StrategyConfig {
                strategy_id: Some(strategy_id),
                ..Default::default()
            }),
            events: Vec::new(),
        };

        trader.add_strategy(strategy).unwrap();
        trader.start_components().unwrap();
        let _queued_delivery = QueuedCallbackScope::enter();
        let fill = OrderFilledSpec::builder()
            .strategy_id(strategy_id)
            .instrument_id(InstrumentId::from("AUD/USD.SIM"))
            .position_id(PositionId::from("P-001"))
            .last_qty(Quantity::from("100"))
            .last_px(Price::from("0.8000"))
            .build();
        let position = Position::new(&InstrumentAny::CurrencyPair(audusd_sim()), fill.clone());
        let opened = PositionOpened::create(&position, &fill, UUID4::new(), 0.into());
        let order_event = OrderEventAny::Accepted(OrderAccepted::test_default());
        let position_event = PositionEvent::PositionOpened(opened);

        msgbus::publish_order_event(get_event_order_topic(strategy_id), &order_event);
        msgbus::publish_position_event(get_event_position_topic(strategy_id), &position_event);
        let mut strategy = get_actor_unchecked::<EventRecordingStrategy>(&strategy_id.inner());
        let received = strategy.events.clone();

        if stale {
            Component::stop(&mut *strategy).unwrap();
            Component::resume(&mut *strategy).unwrap();
        }

        drop(strategy);
        let pending = drain_callbacks(8);

        let strategy = get_actor_unchecked::<EventRecordingStrategy>(&strategy_id.inner());
        assert_eq!(received, Vec::<&str>::new());
        assert_eq!(pending, Ok(false));
        assert_eq!(strategy.events, expected);
    }

    #[rstest]
    #[case::queued(true, false)]
    #[case::synchronous(false, true)]
    fn test_market_exit_command_from_a_hook_of_the_same_strategy_needs_free_access(
        #[case] queued: bool,
        #[case] exiting: bool,
    ) {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let strategy_id = StrategyId::from("SelfExit-001");

        let strategy = SelfExitStrategy {
            core: StrategyCore::new(StrategyConfig {
                strategy_id: Some(strategy_id),
                ..Default::default()
            }),
        };

        trader.add_strategy(strategy).unwrap();
        trader.start_components().unwrap();
        let queued_delivery = queued.then(QueuedCallbackScope::enter);
        let order_event = OrderEventAny::Accepted(OrderAccepted::test_default());

        // Queued delivery holds checked access to a native strategy while its hook runs
        msgbus::publish_order_event(get_event_order_topic(strategy_id), &order_event);
        let pending = drain_callbacks(8);
        drop(queued_delivery);

        let strategy = get_actor_unchecked::<SelfExitStrategy>(&strategy_id.inner());
        assert_eq!(pending, Ok(false));
        assert_eq!(strategy.is_exiting(), exiting);
    }

    #[rstest]
    fn test_trader_entries_bypass_overridden_facade_and_execute_methods() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let trader_id = TraderId::test_default();

        let mut trader = Trader::new(
            trader_id,
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let strategy_id = StrategyId::from("Override-001");
        let exec_algorithm_id = ExecAlgorithmId::from("OVERRIDE");

        let strategy = OverridingStrategy {
            core: StrategyCore::new(StrategyConfig {
                strategy_id: Some(strategy_id),
                manage_stop: true,
                ..Default::default()
            }),
            market_exits: 0,
            stops: 0,
            cancel_market_exits: 0,
            on_market_exits: 0,
        };

        let algorithm = OverridingAlgorithm {
            core: ExecutionAlgorithmCore::new(ExecutionAlgorithmConfig {
                exec_algorithm_id: Some(exec_algorithm_id),
                ..Default::default()
            }),
            commands: 0,
            on_orders: Vec::new(),
        };

        trader.add_strategy(strategy).unwrap();
        trader.add_exec_algorithm(algorithm).unwrap();
        trader.start_components().unwrap();

        let order = OrderTestBuilder::new(OrderType::Market)
            .strategy_id(strategy_id)
            .instrument_id(InstrumentId::from("AUD/USD.SIM"))
            .client_order_id(ClientOrderId::from("O-ALGO-SINGLE"))
            .quantity(Quantity::from("1"))
            .build();
        let list_order_1 = OrderTestBuilder::new(OrderType::Market)
            .strategy_id(strategy_id)
            .instrument_id(InstrumentId::from("AUD/USD.SIM"))
            .client_order_id(ClientOrderId::from("O-ALGO-LIST-1"))
            .quantity(Quantity::from("1"))
            .build();
        let list_order_2 = OrderTestBuilder::new(OrderType::Market)
            .strategy_id(strategy_id)
            .instrument_id(InstrumentId::from("AUD/USD.SIM"))
            .client_order_id(ClientOrderId::from("O-ALGO-LIST-2"))
            .quantity(Quantity::from("1"))
            .build();
        let stopped_order = OrderTestBuilder::new(OrderType::Market)
            .strategy_id(strategy_id)
            .instrument_id(InstrumentId::from("AUD/USD.SIM"))
            .client_order_id(ClientOrderId::from("O-ALGO-STOPPED"))
            .quantity(Quantity::from("1"))
            .build();

        {
            let mut cache = trader.cache.borrow_mut();
            cache.add_order(order.clone(), None, None, false).unwrap();
            cache
                .add_order(list_order_1.clone(), None, None, false)
                .unwrap();
            cache
                .add_order(list_order_2.clone(), None, None, false)
                .unwrap();
        }

        let submit = SubmitOrder::from_order(
            &order,
            trader_id,
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
        );

        let order_list = OrderList::new(
            OrderListId::from("OL-OVERRIDE-1"),
            InstrumentId::from("AUD/USD.SIM"),
            strategy_id,
            vec![
                list_order_1.client_order_id(),
                list_order_2.client_order_id(),
            ],
            UnixNanos::default(),
        );

        let submit_list = SubmitOrderList::new(
            trader_id,
            None,
            strategy_id,
            order_list,
            vec![
                list_order_1.init_event().clone(),
                list_order_2.init_event().clone(),
            ],
            Some(exec_algorithm_id),
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        );

        let stopped_submit = SubmitOrder::from_order(
            &stopped_order,
            trader_id,
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
        );
        let control_endpoint = strategy_control_endpoint(strategy_id);
        let control_handler = get_message_bus()
            .borrow_mut()
            .endpoint_map::<StrategyCommand>()
            .get(control_endpoint)
            .cloned()
            .unwrap();
        let execute_endpoint: Ustr = format!("{exec_algorithm_id}.execute").into();

        // Trader market_exit runs canonical market exit and invokes on_market_exit
        control_handler.handle(&StrategyCommand::ExitMarket);
        // Trader normal stop defers behind the active canonical market exit without calling overridden stop
        let proceeds_normal =
            trader.strategy_stop_fns[&strategy_id](strategy_id.inner(), StrategyStop::Normal(None))
                .unwrap();
        // Trader forced shutdown cancels the active canonical market exit despite is_exiting/cancel_market_exit overrides
        let proceeds_force =
            trader.strategy_stop_fns[&strategy_id](strategy_id.inner(), StrategyStop::Force)
                .unwrap();

        // Trader execute bypasses overridden execute and runs on_order and default on_order_list -> on_order
        msgbus::send_any(
            execute_endpoint.into(),
            &TradingCommand::SubmitOrder(submit),
        );
        msgbus::send_any(
            execute_endpoint.into(),
            &TradingCommand::SubmitOrderList(submit_list),
        );
        stop_component(&exec_algorithm_id.inner()).unwrap();
        msgbus::send_any(
            execute_endpoint.into(),
            &TradingCommand::SubmitOrder(stopped_submit),
        );
        assert_eq!(
            trader
                .cache
                .borrow()
                .order(&stopped_order.client_order_id())
                .unwrap()
                .status(),
            OrderStatus::Denied
        );

        let mut strategy = get_actor_unchecked::<OverridingStrategy>(&strategy_id.inner());
        let mut algorithm = get_actor_unchecked::<OverridingAlgorithm>(&exec_algorithm_id.inner());
        assert!(!strategy.binding_is_exiting());
        assert_eq!(
            (
                strategy.market_exits,
                strategy.stops,
                strategy.cancel_market_exits,
                strategy.on_market_exits,
                proceeds_normal,
                proceeds_force,
                algorithm.commands,
            ),
            (0, 0, 0, 1, false, true, 0)
        );
        assert_eq!(
            algorithm.on_orders,
            [
                order.client_order_id(),
                list_order_1.client_order_id(),
                list_order_2.client_order_id(),
            ]
        );

        // Direct calls still reach the overrides
        assert!(strategy.market_exit().is_err());
        assert!(!Strategy::stop(&mut *strategy));
        strategy.cancel_market_exit();
        assert!(
            algorithm
                .execute(TradingCommand::SubmitOrder(SubmitOrder::from_order(
                    &order,
                    trader_id,
                    None,
                    None,
                    UUID4::new(),
                    UnixNanos::default(),
                )))
                .is_err()
        );
        assert_eq!(
            (
                strategy.market_exits,
                strategy.stops,
                strategy.cancel_market_exits,
                algorithm.commands,
            ),
            (1, 1, 1, 1)
        );
    }

    #[rstest]
    fn test_stop_strategy_rejects_a_busy_strategy() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let strategy_id = StrategyId::from("BusyStop-001");

        let strategy = SelfExitStrategy {
            core: StrategyCore::new(StrategyConfig {
                strategy_id: Some(strategy_id),
                manage_stop: true,
                ..Default::default()
            }),
        };

        trader.add_strategy(strategy).unwrap();
        trader.start_components().unwrap();
        let queued_delivery = QueuedCallbackScope::enter();
        let entry = ActorEntry::<SelfExitStrategy>::find(&strategy_id.inner()).unwrap();

        // A busy strategy does not stop; a free one defers the stop behind a market exit
        let busy = entry.step(|_| trader.stop_strategy(&strategy_id)).unwrap();
        let state_after_busy = component_state(&strategy_id.inner()).unwrap();
        let free = trader.stop_strategy(&strategy_id);
        drop(queued_delivery);

        let strategy = get_actor_unchecked::<SelfExitStrategy>(&strategy_id.inner());
        assert_eq!(
            busy.unwrap_err().to_string(),
            "Strategy BusyStop-001 is busy"
        );
        assert_eq!(state_after_busy, ComponentState::Running);
        free.unwrap();
        assert!(strategy.is_exiting());
    }

    #[rstest]
    fn test_missing_strategy_logs_not_found_for_its_order_event() {
        let _guard = init_logging(
            TraderId::test_default(),
            UUID4::new(),
            LoggerConfig::default(),
            FileWriterConfig::default(),
        )
        .unwrap();
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let strategy_id = StrategyId::from("Missing-001");
        trader
            .add_strategy(TestStrategy::new(StrategyConfig {
                strategy_id: Some(strategy_id),
                ..Default::default()
            }))
            .unwrap();

        deregister_actor(&strategy_id.inner());
        let event = OrderEventAny::Accepted(OrderAccepted::test_default());
        arm_shutdown_on_error(true);

        msgbus::publish_order_event(get_event_order_topic(strategy_id), &event);

        let trigger = take_shutdown_on_error_trigger().unwrap();
        disarm_shutdown_on_error();
        assert_eq!(trigger.component.as_str(), "nautilus_system::trader");
        assert_eq!(
            trigger.message,
            format!("Strategy {strategy_id} not found for order event handling")
        );
    }

    #[rstest]
    fn test_missing_exec_algorithm_logs_not_found_for_a_strategy_order_event() {
        let _guard = init_logging(
            TraderId::test_default(),
            UUID4::new(),
            LoggerConfig::default(),
            FileWriterConfig::default(),
        )
        .unwrap();
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let exec_algorithm_id = ExecAlgorithmId::from("MissingAlgo");
        let strategy_id = StrategyId::from("Missing-002");
        add_cached_exec_order(
            &cache,
            ClientOrderId::from("O-MISSING-ALGO"),
            strategy_id,
            Some(exec_algorithm_id),
            false,
        );

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        trader
            .add_exec_algorithm(TestExecutionAlgorithm::new(ExecutionAlgorithmConfig {
                exec_algorithm_id: Some(exec_algorithm_id),
                ..Default::default()
            }))
            .unwrap();

        trader.start_components().unwrap();
        deregister_actor(&exec_algorithm_id.inner());
        let event = OrderEventAny::Accepted(OrderAccepted::test_default());
        arm_shutdown_on_error(true);

        msgbus::publish_order_event(format!("events.order.{strategy_id}").into(), &event);

        let trigger = take_shutdown_on_error_trigger().unwrap();
        disarm_shutdown_on_error();
        assert_eq!(trigger.component.as_str(), "nautilus_trading::algorithm");
        assert_eq!(
            trigger.message,
            format!("ExecutionAlgorithm {exec_algorithm_id} not found for order event handling")
        );
    }

    #[rstest]
    fn test_native_strategy_timer_routes_market_exit_before_user_callback() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let strategy_id = StrategyId::from("TimerRouting-001");

        let strategy = TimerRoutingStrategy::new(StrategyConfig {
            strategy_id: Some(strategy_id),
            manage_stop: true,
            market_exit_interval_ms: 1,
            ..Default::default()
        });

        trader.add_strategy(strategy).unwrap();
        trader.start_components().unwrap();
        trader.stop_components().unwrap();

        let clock = trader.get_component_clocks().into_iter().next().unwrap();
        let deadline = clock.borrow().timestamp_ns() + DurationNanos::new(1_000_000);
        let dispatched = dispatch_component_time_events(&clock, deadline);
        let strategy = get_actor_unchecked::<TimerRoutingStrategy>(&strategy_id.inner());

        assert_eq!(dispatched, 1);
        assert_eq!(strategy.time_events, 1);
        assert_eq!(strategy.strategy_time_events, 0);
        assert_eq!(strategy.post_market_exits, 1);
        assert_eq!(strategy.post_market_exits_on_callback, Some(1));
        assert!(!strategy.is_exiting());
        assert_eq!(strategy.state(), ComponentState::Stopped);
    }

    #[rstest]
    fn test_native_strategy_timer_routes_gtd_expiry_before_user_callback(
        #[values(false, true)] queued: bool,
    ) {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let trader_id = TraderId::test_default();

        let mut trader = Trader::new(
            trader_id,
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache.clone(),
            portfolio,
        );

        let (strategy_id, client_order_id, deadline) =
            register_gtd_timer(&mut trader, &cache, trader_id);
        let _queued_delivery = queued.then(QueuedCallbackScope::enter);

        let clock = trader.get_component_clocks().into_iter().next().unwrap();
        let dispatched = dispatch_component_time_events(&clock, deadline);

        if queued {
            let received =
                get_actor_unchecked::<TimerRoutingStrategy>(&strategy_id.inner()).time_events;
            assert_eq!(received, 0);
            assert_eq!(drain_callbacks(8), Ok(false));
        }

        let mut strategy = get_actor_unchecked::<TimerRoutingStrategy>(&strategy_id.inner());

        let strategy_state = (
            strategy.time_events,
            strategy.strategy_time_events,
            strategy.gtd_timer_active_on_callback,
            strategy.has_gtd_expiry_timer(&client_order_id),
        );

        drop(strategy);
        let cache_ref = cache.borrow();
        let cached_order = cache_ref.order(&client_order_id).unwrap();

        assert_eq!(dispatched, 1);
        assert_eq!(strategy_state, (1, 0, Some(false), false));
        assert_eq!(cached_order.status(), OrderStatus::PendingCancel);
        assert_eq!(cached_order.event_count(), 4);
    }

    #[rstest]
    fn test_queued_terminal_order_event_cancels_the_gtd_timer_after_stop_and_resume() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let trader_id = TraderId::test_default();

        let mut trader = Trader::new(
            trader_id,
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache.clone(),
            portfolio,
        );

        let (strategy_id, client_order_id, _deadline) =
            register_gtd_timer(&mut trader, &cache, trader_id);
        let rejected = OrderEventAny::Rejected(
            OrderRejectedSpec::builder()
                .trader_id(trader_id)
                .strategy_id(strategy_id)
                .instrument_id(InstrumentId::test_default())
                .client_order_id(client_order_id)
                .account_id(AccountId::test_default())
                .reason("TEST_REJECTED".into())
                .build(),
        );
        let _queued_delivery = QueuedCallbackScope::enter();

        msgbus::publish_order_event(get_event_order_topic(strategy_id), &rejected);
        let mut strategy = get_actor_unchecked::<TimerRoutingStrategy>(&strategy_id.inner());
        Component::stop(&mut *strategy).unwrap();
        Component::resume(&mut *strategy).unwrap();
        let timer_before = strategy.has_gtd_expiry_timer(&client_order_id);
        drop(strategy);
        let pending = drain_callbacks(8);

        let mut strategy = get_actor_unchecked::<TimerRoutingStrategy>(&strategy_id.inner());
        assert!(timer_before);
        assert_eq!(pending, Ok(false));
        assert!(!strategy.has_gtd_expiry_timer(&client_order_id));
        assert_eq!(strategy.order_events, 0);
    }

    #[rstest]
    fn test_native_strategy_timer_skips_gtd_expiry_when_stopped() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let trader_id = TraderId::test_default();

        let mut trader = Trader::new(
            trader_id,
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache.clone(),
            portfolio,
        );

        let (strategy_id, client_order_id, deadline) =
            register_gtd_timer(&mut trader, &cache, trader_id);
        trader.stop_components().unwrap();

        let clock = trader.get_component_clocks().into_iter().next().unwrap();
        let dispatched = dispatch_component_time_events(&clock, deadline);
        let mut strategy = get_actor_unchecked::<TimerRoutingStrategy>(&strategy_id.inner());

        let strategy_state = (
            strategy.time_events,
            strategy.strategy_time_events,
            strategy.has_gtd_expiry_timer(&client_order_id),
            strategy.state(),
        );

        drop(strategy);
        let cache_ref = cache.borrow();
        let cached_order = cache_ref.order(&client_order_id).unwrap();

        assert_eq!(dispatched, 1);
        assert_eq!(strategy_state, (0, 0, true, ComponentState::Stopped));
        assert_eq!(cached_order.status(), OrderStatus::Accepted);
        assert_eq!(cached_order.event_count(), 3);
    }

    fn dispatch_component_time_events(
        clock: &Rc<RefCell<dyn Clock>>,
        to_time_ns: UnixNanos,
    ) -> usize {
        let handlers = queue_component_time_events(clock, to_time_ns);
        let dispatched = handlers.len();

        for handler in handlers {
            handler.run();
        }

        dispatched
    }

    fn queue_component_time_events(
        clock: &Rc<RefCell<dyn Clock>>,
        to_time_ns: UnixNanos,
    ) -> Vec<TimeEventHandler> {
        let mut clock_ref = clock.borrow_mut();
        let test_clock = clock_ref
            .as_any_mut()
            .downcast_mut::<VirtualClock>()
            .expect("component clock must be VirtualClock");
        let events = test_clock.advance_time(to_time_ns, true);
        test_clock.match_handlers(events)
    }

    fn register_gtd_timer(
        trader: &mut Trader,
        cache: &Rc<RefCell<Cache>>,
        trader_id: TraderId,
    ) -> (StrategyId, ClientOrderId, UnixNanos) {
        let deadline =
            trader.clock_factory.clock().borrow().timestamp_ns() + DurationNanos::new(1_000_000);
        let strategy_id = StrategyId::from("TimerRouting-001");

        let strategy = TimerRoutingStrategy::new(StrategyConfig {
            strategy_id: Some(strategy_id),
            manage_gtd_expiry: true,
            ..Default::default()
        });

        let client_order_id = ClientOrderId::from("O-GTD-001");
        let order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(trader_id)
            .strategy_id(strategy_id)
            .instrument_id(InstrumentId::test_default())
            .client_order_id(client_order_id)
            .quantity(Quantity::from(1))
            .price(Price::from("1.00"))
            .time_in_force(TimeInForce::Gtd)
            .expire_time(deadline)
            .build();

        trader.add_strategy(strategy).unwrap();
        trader.start_components().unwrap();
        cache_accepted_order(cache, &order);
        get_actor_unchecked::<TimerRoutingStrategy>(&strategy_id.inner())
            .set_gtd_expiry(&order)
            .unwrap();

        (strategy_id, client_order_id, deadline)
    }

    fn cache_accepted_order(cache: &Rc<RefCell<Cache>>, order: &OrderAny) {
        let account_id = AccountId::test_default();
        let submitted = OrderEventAny::Submitted(
            OrderSubmittedSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(order.strategy_id())
                .instrument_id(order.instrument_id())
                .client_order_id(order.client_order_id())
                .account_id(account_id)
                .build(),
        );
        let accepted = OrderEventAny::Accepted(
            OrderAcceptedSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(order.strategy_id())
                .instrument_id(order.instrument_id())
                .client_order_id(order.client_order_id())
                .venue_order_id(VenueOrderId::from("V-GTD-001"))
                .account_id(account_id)
                .build(),
        );
        let mut cache = cache.borrow_mut();
        cache.add_order(order.clone(), None, None, false).unwrap();
        cache.update_order(&submitted).unwrap();
        cache.update_order(&accepted).unwrap();
    }

    #[rstest]
    fn test_trader_component_lifecycle() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let trader_id = TraderId::test_default();
        let instance_id = UUID4::new();

        let mut trader = Trader::new(
            trader_id,
            instance_id,
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        // Initially pre-initialized
        assert_eq!(trader.state(), ComponentState::PreInitialized);
        assert!(!trader.is_running());
        assert!(!trader.is_stopped());
        assert!(!trader.is_disposed());

        // Cannot start from pre-initialized state
        assert!(trader.start().is_err());

        // Simulate initialization (normally done by kernel)
        trader.initialize().unwrap();

        // Test start
        assert!(trader.start().is_ok());
        assert_eq!(trader.state(), ComponentState::Running);
        assert!(trader.is_running());
        assert!(trader.ts_started().is_some());

        // Test stop
        assert!(trader.stop().is_ok());
        assert_eq!(trader.state(), ComponentState::Stopped);
        assert!(trader.is_stopped());
        assert!(trader.ts_stopped().is_some());

        // Test reset
        assert!(trader.reset().is_ok());
        assert_eq!(trader.state(), ComponentState::Ready);
        assert!(trader.ts_started().is_none());
        assert!(trader.ts_stopped().is_none());

        // Test dispose
        assert!(trader.dispose().is_ok());
        assert_eq!(trader.state(), ComponentState::Disposed);
        assert!(trader.is_disposed());
    }

    #[rstest]
    #[case("actor", "actor StopActor-0: test actor stop failure")]
    #[case(
        "algorithm",
        "execution algorithm StopAlgorithm-0: test execution algorithm stop failure"
    )]
    #[case("strategy", "strategy StopStrategy-000: test strategy stop failure")]
    fn test_stop_failure_stops_remaining_components(
        #[case] failing_kind: &str,
        #[case] expected_error: &str,
        #[values(false, true)] after_start_failure: bool,
    ) {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let clock = clock_factory.clock();

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let mut components = Vec::new();

        for index in 0..2 {
            let actor_id = ActorId::from(format!("StopActor-{index}"));

            let mut actor = TestDataActor::new(DataActorConfig {
                actor_id: Some(actor_id),
                ..Default::default()
            });

            actor.fail_stop = failing_kind == "actor" && index == 0;
            components.push((actor_id.inner(), actor.fail_stop));
            trader.add_actor(actor).unwrap();

            let algorithm_id = ExecAlgorithmId::from(format!("StopAlgorithm-{index}"));

            let mut algorithm = TestExecutionAlgorithm::new(ExecutionAlgorithmConfig {
                exec_algorithm_id: Some(algorithm_id),
                ..Default::default()
            });

            algorithm.fail_stop = failing_kind == "algorithm" && index == 0;
            components.push((algorithm_id.inner(), algorithm.fail_stop));
            trader.add_exec_algorithm(algorithm).unwrap();

            let strategy_id = StrategyId::from(format!("StopStrategy-{index:03}"));

            let mut strategy = TestStrategy::new(StrategyConfig {
                strategy_id: Some(strategy_id),
                ..Default::default()
            });

            strategy.fail_stop = failing_kind == "strategy" && index == 0;
            components.push((strategy_id.inner(), strategy.fail_stop));
            trader.add_strategy(strategy).unwrap();
        }

        trader.initialize().unwrap();
        trader.start().unwrap();
        clock
            .borrow_mut()
            .as_any_mut()
            .downcast_mut::<VirtualClock>()
            .unwrap()
            .set_time(3_000_000_000_u64.into());

        let result = if after_start_failure {
            trader.stop_after_start_failure()
        } else {
            trader.stop()
        };

        let error = result.unwrap_err();

        let prefix = if after_start_failure {
            "Failed to stop one or more trader components after startup failure"
        } else {
            "Failed to stop trader components"
        };

        assert_eq!(error.to_string(), format!("{prefix}: {expected_error}"));
        assert_eq!(trader.state(), ComponentState::Stopped);
        assert_eq!(trader.ts_stopped(), Some(3_000_000_000_u64.into()));

        for (component_id, fail_stop) in components {
            let expected = if fail_stop {
                ComponentState::Stopping
            } else {
                ComponentState::Stopped
            };

            assert_eq!(component_state(&component_id).unwrap(), expected);
        }
    }

    #[rstest]
    fn test_stop_collects_all_callback_errors(#[values(false, true)] after_start_failure: bool) {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let actor_ids = [ActorId::from("Stop-A"), ActorId::from("Stop-B")];
        for actor_id in actor_ids {
            let mut actor = TestDataActor::new(DataActorConfig {
                actor_id: Some(actor_id),
                ..Default::default()
            });

            actor.fail_stop = true;
            trader.add_actor(actor).unwrap();
        }

        trader.initialize().unwrap();
        trader.start().unwrap();

        let result = if after_start_failure {
            trader.stop_after_start_failure()
        } else {
            trader.stop()
        };

        let prefix = if after_start_failure {
            "Failed to stop one or more trader components after startup failure"
        } else {
            "Failed to stop trader components"
        };

        assert_eq!(
            result.unwrap_err().to_string(),
            format!(
                "{prefix}: actor Stop-A: test actor stop failure; actor Stop-B: test actor stop failure"
            )
        );
        assert_eq!(trader.state(), ComponentState::Stopped);

        for actor_id in actor_ids {
            assert_eq!(
                component_state(&actor_id.inner()).unwrap(),
                ComponentState::Stopping
            );
        }
    }

    #[rstest]
    fn test_failed_managed_stop_does_not_block_shutdown_on_removal(
        #[values(false, true)] queued: bool,
    ) {
        let (_msgbus, cache, portfolio, _data, _risk, _exec, clocks) = create_trader_components();

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clocks,
            cache,
            portfolio,
        );

        trader
            .add_actor(TestDataActor::new(DataActorConfig::default()))
            .unwrap();
        let first = StrategyId::from("First-001");
        let last = StrategyId::from("Last-002");
        for id in [first, last] {
            let mut strategy = TestStrategy::new(StrategyConfig {
                strategy_id: Some(id),
                manage_stop: true,
                market_exit_interval_ms: 1,
                ..Default::default()
            });

            strategy.fail_stop = true;
            trader.add_strategy(strategy).unwrap();
        }

        let _queued = queued.then(QueuedCallbackScope::enter);
        trader.initialize().unwrap();
        trader.start().unwrap();
        let errors = MarketExitStopErrors::enter();
        trader.stop().unwrap();
        let clock = trader.clocks[&ComponentId::from(first)].clone();
        let deadline = clock.borrow().timestamp_ns() + DurationNanos::new(1_000_000);
        assert_eq!(dispatch_component_time_events(&clock, deadline), 1);
        assert!(!drain_callbacks(100).unwrap());
        assert_eq!(
            component_state(&first.inner()).unwrap(),
            ComponentState::Stopping
        );
        trader.remove_strategy(&last).unwrap();
        assert_eq!(
            component_state(&Ustr::from("DataActor")).unwrap(),
            ComponentState::Stopped
        );
        assert_eq!(
            errors.finish(Ok(())).unwrap_err().to_string(),
            "First-001 Failed to stop after market exit: test strategy stop failure\nLast-002 Failed to stop: test strategy stop failure"
        );
    }

    #[rstest]
    #[case::timer(false, false)]
    #[case::remove(true, false)]
    #[case::retry(true, true)]
    fn test_stop_error_preserves_managed_strategy_deferral(
        #[case] remove: bool,
        #[case] hold_cache: bool,
    ) {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache.clone(),
            portfolio,
        );

        let mut actor = TestDataActor::new(DataActorConfig::default());
        actor.fail_stop = true;
        trader.add_actor(actor).unwrap();
        let algo_id = ExecAlgorithmId::from("EXIT-ALGO");
        trader
            .add_exec_algorithm(nautilus_trading::TwapAlgorithm::new(
                ExecutionAlgorithmConfig {
                    exec_algorithm_id: Some(algo_id),
                    ..Default::default()
                },
            ))
            .unwrap();

        let strategy_id = StrategyId::from("ManagedStop-001");
        trader
            .add_strategy(TimerRoutingStrategy::new(StrategyConfig {
                strategy_id: Some(strategy_id),
                manage_stop: true,
                market_exit_interval_ms: 1,
                ..Default::default()
            }))
            .unwrap();

        trader.initialize().unwrap();
        trader.start().unwrap();

        let errors = MarketExitStopErrors::enter();
        trader.stop().unwrap();
        assert!(!errors.has_errors());
        assert_eq!(
            component_state(&Ustr::from("DataActor")).unwrap(),
            ComponentState::Running
        );
        assert_eq!(trader.state(), ComponentState::Stopped);

        {
            let strategy = get_actor_unchecked::<TimerRoutingStrategy>(&strategy_id.inner());
            assert_eq!(strategy.state(), ComponentState::Running);
            assert!(strategy.is_exiting());
        }

        if remove {
            let borrow = hold_cache.then(|| cache.borrow_mut());
            let error = trader.remove_strategy(&strategy_id).unwrap_err();
            let stop_error = "actor DataActor: test actor stop failure";
            assert_eq!(
                component_state(&algo_id.inner()).unwrap(),
                ComponentState::Stopped
            );

            if hold_cache {
                assert_eq!(
                    error.to_string(),
                    format!(
                        "Cannot clear external order claims: RefCell already borrowed; {stop_error}"
                    )
                );
                assert_eq!(trader.strategy_ids(), vec![strategy_id]);
                drop(borrow);
                trader.remove_strategy(&strategy_id).unwrap();
            } else {
                assert_eq!(error.to_string(), stop_error);
            }

            assert!(trader.strategy_ids().is_empty());
            assert_eq!(errors.finish(Ok(())).unwrap_err().to_string(), stop_error);
            return;
        }

        let clock = trader.clocks[&ComponentId::from(strategy_id)].clone();
        let deadline = clock.borrow().timestamp_ns() + DurationNanos::new(1_000_000);
        let dispatched = dispatch_component_time_events(&clock, deadline);

        let strategy = get_actor_unchecked::<TimerRoutingStrategy>(&strategy_id.inner());
        assert_eq!(
            errors.finish(Ok(())).unwrap_err().to_string(),
            "ManagedStop-001 Failed to stop after market exit: actor DataActor: test actor stop failure"
        );
        assert_eq!(dispatched, 1);
        assert_eq!(strategy.state(), ComponentState::Stopped);
        assert!(!strategy.is_exiting());
        assert_eq!(strategy.post_market_exits, 1);
    }

    #[rstest]
    fn test_stop_aborts_managed_strategy_after_callback_failure(
        #[values(Environment::Backtest, Environment::Sandbox, Environment::Live)]
        environment: Environment,
        #[values(false, true)] exiting: bool,
    ) {
        struct ErrorCapture(std::sync::Mutex<Vec<String>>);

        impl log::Log for ErrorCapture {
            fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
                metadata.level() == log::Level::Error
                    && metadata.target() == "nautilus_system::trader"
            }

            fn log(&self, record: &log::Record<'_>) {
                if self.enabled(record.metadata()) {
                    self.0.lock().unwrap().push(record.args().to_string());
                }
            }

            fn flush(&self) {}
        }

        static ERRORS: ErrorCapture = ErrorCapture(std::sync::Mutex::new(Vec::new()));
        log::set_logger(&ERRORS).unwrap();
        log::set_max_level(log::LevelFilter::Error);

        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let trader_id = TraderId::test_default();
        let expire_time =
            clock_factory.clock().borrow().timestamp_ns() + DurationNanos::new(1_000_000);

        let mut trader = Trader::new(
            trader_id,
            UUID4::new(),
            environment,
            clock_factory,
            cache,
            portfolio,
        );

        let strategy_id = StrategyId::from("ManagedStop-001");
        trader
            .add_strategy(TimerRoutingStrategy::new(StrategyConfig {
                strategy_id: Some(strategy_id),
                manage_stop: true,
                manage_gtd_expiry: true,
                market_exit_interval_ms: 1,
                ..Default::default()
            }))
            .unwrap();

        let client_order_id = ClientOrderId::from("O-GTD-001");
        let order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(trader_id)
            .strategy_id(strategy_id)
            .instrument_id(InstrumentId::test_default())
            .client_order_id(client_order_id)
            .quantity(Quantity::from(1))
            .price(Price::from("1.00"))
            .time_in_force(TimeInForce::Gtd)
            .expire_time(expire_time)
            .build();

        trader.initialize().unwrap();
        trader.start().unwrap();
        get_actor_unchecked::<TimerRoutingStrategy>(&strategy_id.inner())
            .set_gtd_expiry(&order)
            .unwrap();

        if exiting {
            trader.stop().unwrap();
        }

        let exiting_before_failure =
            get_actor_unchecked::<TimerRoutingStrategy>(&strategy_id.inner()).is_exiting();
        fail_callback_runtime();

        if exiting {
            trader.stop_components().unwrap();
        } else {
            trader.stop().unwrap();
        }

        let clock = trader.clocks[&ComponentId::from(strategy_id)].clone();
        let mut strategy = get_actor_unchecked::<TimerRoutingStrategy>(&strategy_id.inner());

        let expected_errors = if exiting {
            vec![
                "Strategy ManagedStop-001 market exit interrupted by callback dispatch failure, \
                 open orders and positions may remain"
                    .to_string(),
            ]
        } else {
            Vec::new()
        };

        assert_eq!(exiting_before_failure, exiting);
        assert_eq!(trader.state(), ComponentState::Stopped);
        assert_eq!(strategy.state(), ComponentState::Stopped);
        assert!(!strategy.is_exiting());
        assert_eq!(strategy.stops, 1);
        assert_eq!(strategy.market_exits, usize::from(exiting));
        assert_eq!(strategy.post_market_exits, 0);
        assert!(!strategy.has_gtd_expiry_timer(&client_order_id));
        assert_eq!(clock.borrow().timer_names(), Vec::<&str>::new());
        assert_eq!(*ERRORS.0.lock().unwrap(), expected_errors);
        assert_eq!(
            callback_failure(),
            Some(CallbackDispatchError::RuntimeUnwound)
        );

        drop(strategy);
        assert_eq!(clear_callbacks(), Ok(()));
    }

    #[rstest]
    fn test_stop_includes_degraded_components(#[values(false, true)] after_start_failure: bool) {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let actor_id = ActorId::from("DegradedActor");
        trader
            .add_actor(TestDataActor::new(DataActorConfig {
                actor_id: Some(actor_id),
                ..Default::default()
            }))
            .unwrap();

        let algorithm_id = ExecAlgorithmId::from("DegradedAlgorithm");
        trader
            .add_exec_algorithm(TestExecutionAlgorithm::new(ExecutionAlgorithmConfig {
                exec_algorithm_id: Some(algorithm_id),
                ..Default::default()
            }))
            .unwrap();

        let strategy_id = StrategyId::from("DegradedStrategy-001");
        trader
            .add_strategy(TestStrategy::new(StrategyConfig {
                strategy_id: Some(strategy_id),
                ..Default::default()
            }))
            .unwrap();

        trader.initialize().unwrap();
        trader.start().unwrap();
        get_actor_unchecked::<TestDataActor>(&actor_id.inner())
            .degrade()
            .unwrap();
        get_actor_unchecked::<TestExecutionAlgorithm>(&algorithm_id.inner())
            .degrade()
            .unwrap();
        get_actor_unchecked::<TestStrategy>(&strategy_id.inner())
            .degrade()
            .unwrap();

        if after_start_failure {
            trader.stop_after_start_failure().unwrap();
        } else {
            trader.stop().unwrap();
        }

        assert_eq!(trader.state(), ComponentState::Stopped);

        for component_id in [actor_id.inner(), algorithm_id.inner(), strategy_id.inner()] {
            assert_eq!(
                component_state(&component_id).unwrap(),
                ComponentState::Stopped
            );
        }
    }

    #[rstest]
    fn test_market_exit_strategy_fails_when_control_endpoint_missing() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let trader_id = TraderId::test_default();
        let instance_id = UUID4::new();

        let mut trader = Trader::new(
            trader_id,
            instance_id,
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("Test-Strategy")),
            ..Default::default()
        };

        let strategy = TestStrategy::new(config);
        trader.add_strategy(strategy).unwrap();

        let strategy_id = StrategyId::from("Test-Strategy");
        let endpoint = strategy_control_endpoint(strategy_id);
        assert!(
            get_message_bus()
                .borrow_mut()
                .endpoint_map::<StrategyCommand>()
                .is_registered(endpoint)
        );
        get_message_bus()
            .borrow_mut()
            .endpoint_map::<StrategyCommand>()
            .deregister(endpoint);

        let trader = Rc::new(RefCell::new(trader));
        let result = Trader::market_exit_strategy(&trader, &strategy_id);
        assert!(result.is_err());
        assert_eq!(
            result.unwrap_err().to_string(),
            format!(
                "Cannot exit market for strategy {strategy_id}: control endpoint '{}' not registered",
                endpoint.as_str()
            )
        );
    }

    #[rstest]
    fn test_remove_strategy_deregisters_strategy_endpoint() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let trader_id = TraderId::test_default();
        let instance_id = UUID4::new();

        let mut trader = Trader::new(
            trader_id,
            instance_id,
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("Test-Strategy")),
            ..Default::default()
        };

        let strategy = TestStrategy::new(config);
        trader.add_strategy(strategy).unwrap();

        let strategy_id = StrategyId::from("Test-Strategy");
        let endpoint = strategy_control_endpoint(strategy_id);
        assert!(
            get_message_bus()
                .borrow_mut()
                .endpoint_map::<StrategyCommand>()
                .is_registered(endpoint)
        );

        trader.remove_strategy(&strategy_id).unwrap();

        assert!(
            !get_message_bus()
                .borrow_mut()
                .endpoint_map::<StrategyCommand>()
                .is_registered(endpoint)
        );
    }

    #[rstest]
    fn test_remove_strategy_clears_external_order_claims() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let trader_id = TraderId::test_default();
        let instance_id = UUID4::new();
        let strategy_id = StrategyId::from("Test-Strategy");
        let instrument_id = InstrumentId::from("AUDUSD.SIM");

        let mut trader = Trader::new(
            trader_id,
            instance_id,
            Environment::Backtest,
            clock_factory,
            cache.clone(),
            portfolio,
        );

        trader
            .add_strategy(TestStrategy::new(StrategyConfig {
                strategy_id: Some(strategy_id),
                ..Default::default()
            }))
            .unwrap();

        cache
            .borrow_mut()
            .set_external_order_claims(strategy_id, &[instrument_id])
            .unwrap();

        trader.remove_strategy(&strategy_id).unwrap();

        assert_eq!(cache.borrow().external_order_claim(&instrument_id), None);
    }

    #[rstest]
    fn test_remove_strategy_cache_borrow_failure_preserves_strategy_and_claims() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let strategy_id = StrategyId::from("Test-Strategy");
        let instrument_id = InstrumentId::from("AUDUSD.SIM");

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache.clone(),
            portfolio,
        );

        trader
            .add_strategy(TestStrategy::new(StrategyConfig {
                strategy_id: Some(strategy_id),
                ..Default::default()
            }))
            .unwrap();

        cache
            .borrow_mut()
            .set_external_order_claims(strategy_id, &[instrument_id])
            .unwrap();

        let cache_borrow = cache.borrow();
        let error = trader.remove_strategy(&strategy_id).unwrap_err();

        assert_eq!(
            error.to_string(),
            "Cannot clear external order claims: RefCell already borrowed"
        );
        assert_eq!(
            cache_borrow.external_order_claim(&instrument_id),
            Some(strategy_id)
        );
        assert_eq!(trader.strategy_ids(), vec![strategy_id]);
        assert_eq!(
            component_state(&strategy_id.inner()).unwrap(),
            ComponentState::Ready
        );

        drop(cache_borrow);
        trader.remove_strategy(&strategy_id).unwrap();

        assert!(trader.strategy_ids().is_empty());
        assert_eq!(cache.borrow().external_order_claim(&instrument_id), None);
    }

    #[rstest]
    fn test_can_add_components_while_running() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let trader_id = TraderId::test_default();
        let instance_id = UUID4::new();

        let mut trader = Trader::new(
            trader_id,
            instance_id,
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        // Simulate running state
        trader.state = ComponentState::Running;

        let actor = TestDataActor::new(DataActorConfig::default());
        let result = trader.add_actor(actor);
        assert!(result.is_ok());
        assert_eq!(trader.actor_count(), 1);
    }

    #[rstest]
    fn test_cannot_add_components_while_disposed() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let trader_id = TraderId::test_default();
        let instance_id = UUID4::new();

        let mut trader = Trader::new(
            trader_id,
            instance_id,
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        // Simulate disposed state
        trader.state = ComponentState::Disposed;

        let actor = TestDataActor::new(DataActorConfig::default());
        let result = trader.add_actor(actor);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("disposed trader"));
    }

    #[rstest]
    fn test_create_component_clock_backtest_creates_individual_clocks() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let trader_id = TraderId::test_default();
        let instance_id = UUID4::new();

        let mut trader = Trader::new(
            trader_id,
            instance_id,
            Environment::Backtest,
            clock_factory.clone(),
            cache,
            portfolio,
        );

        let component_a = ComponentId::new("ACTOR-A");
        let component_b = ComponentId::new("ACTOR-B");
        let clock_a = trader.create_component_clock(component_a);
        let clock_b = trader.create_component_clock(component_b);
        let primary_clock = clock_factory.clock();

        // Each component gets its own clock instance
        assert_ne!(
            clock_a.as_ptr() as *const _,
            primary_clock.as_ptr() as *const _
        );
        assert_ne!(clock_a.as_ptr() as *const _, clock_b.as_ptr() as *const _);
    }

    #[rstest]
    fn test_get_component_clocks_returns_registration_order() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let mut registered = Vec::new();

        for index in 0..32 {
            let component_id = ComponentId::new(format!("ACTOR-{index:02}").as_str());
            registered.push(trader.create_component_clock(component_id));
        }

        let returned = trader.get_component_clocks();
        assert_eq!(returned.len(), registered.len());

        for (actual, expected) in returned.iter().zip(&registered) {
            assert!(Rc::ptr_eq(actual, expected));
        }
    }

    #[rstest]
    fn test_get_component_clocks_with_ids_tracks_owners_and_membership() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let empty_count = trader.get_component_clocks_with_ids().count();
        let ids = [ComponentId::new("STRATEGY-Z"), ComponentId::new("ACTOR-A")];
        let clocks = ids.map(|id| trader.create_component_clock(id));
        let original: Vec<_> = trader.get_component_clocks_with_ids().collect();

        let replacement = trader.create_component_clock(ids[0]);
        let replaced: Vec<_> = trader.get_component_clocks_with_ids().collect();

        trader.release_component_clock(ids[1]);
        let remaining: Vec<_> = trader.get_component_clocks_with_ids().collect();

        assert_eq!(empty_count, 0);
        assert_eq!(original.iter().map(|(id, _)| *id).collect::<Vec<_>>(), ids);

        for ((_, actual), expected) in original.iter().zip(&clocks) {
            assert!(Rc::ptr_eq(actual, expected));
        }

        assert_eq!(replaced.iter().map(|(id, _)| *id).collect::<Vec<_>>(), ids);
        assert!(Rc::ptr_eq(&replaced[0].1, &replacement));
        assert!(Rc::ptr_eq(&replaced[1].1, &clocks[1]));
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].0, ids[0]);
        assert!(Rc::ptr_eq(&remaining[0].1, &replacement));
    }

    #[rstest]
    fn test_component_clock_snapshot_tracks_membership() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let component_a = ComponentId::new("ACTOR-A");
        let component_b = ComponentId::new("ACTOR-B");
        let empty = trader.get_component_clocks_snapshot();

        assert!(empty.is_empty());
        assert!(Rc::ptr_eq(&empty, &trader.get_component_clocks_snapshot()));

        let clock_a = trader.create_component_clock(component_a);
        let first = trader.get_component_clocks_snapshot();

        assert!(empty.is_empty());
        assert_eq!(first.len(), 1);
        assert!(Rc::ptr_eq(&first[0], &clock_a));
        assert!(Rc::ptr_eq(&first, &trader.get_component_clocks_snapshot()));

        let clock_b = trader.create_component_clock(component_b);
        let both = trader.get_component_clocks_snapshot();

        assert_eq!(first.len(), 1);
        assert_eq!(both.len(), 2);
        assert!(Rc::ptr_eq(&both[0], &clock_a));
        assert!(Rc::ptr_eq(&both[1], &clock_b));

        let replacement = trader.create_component_clock(component_a);
        let replaced = trader.get_component_clocks_snapshot();

        assert_eq!(replaced.len(), 2);
        assert!(!Rc::ptr_eq(&both, &replaced));
        assert!(Rc::ptr_eq(&both[0], &clock_a));
        assert!(Rc::ptr_eq(&replaced[0], &replacement));
        assert!(Rc::ptr_eq(&replaced[1], &clock_b));

        trader.release_component_clock(component_a);
        let remaining = trader.get_component_clocks_snapshot();

        assert_eq!(replaced.len(), 2);
        assert_eq!(remaining.len(), 1);
        assert!(Rc::ptr_eq(&remaining[0], &clock_b));

        trader.release_component_clock(component_a);

        assert!(Rc::ptr_eq(
            &remaining,
            &trader.get_component_clocks_snapshot()
        ));

        trader.dispose_components().unwrap();
        let disposed = trader.get_component_clocks_snapshot();

        assert_eq!(remaining.len(), 1);
        assert!(disposed.is_empty());
        assert!(Rc::ptr_eq(
            &disposed,
            &trader.get_component_clocks_snapshot()
        ));
    }

    #[rstest]
    fn test_create_component_clock_live_uses_factory_with_distinct_instances() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, _clock_factory) =
            create_trader_components();
        let calls = Rc::new(Cell::new(0_usize));
        let calls_in_closure = calls.clone();
        let clock_factory = ClockFactory::new(move || {
            calls_in_closure.set(calls_in_closure.get() + 1);
            Rc::new(RefCell::new(VirtualClock::new())) as Rc<RefCell<dyn Clock>>
        });

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Sandbox,
            clock_factory,
            cache,
            portfolio,
        );

        let a = trader.create_component_clock(ComponentId::new("ACTOR-A"));
        let b = trader.create_component_clock(ComponentId::new("ACTOR-B"));

        assert_eq!(
            calls.get(),
            3,
            "factory invoked for primary clock and each component",
        );
        assert!(
            !Rc::ptr_eq(&a, &b),
            "each component must get its own clock instance"
        );
    }

    #[rstest]
    fn test_clear_strategies_preserves_other_handlers() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let trader_id = TraderId::test_default();
        let instance_id = UUID4::new();

        let mut trader = Trader::new(
            trader_id,
            instance_id,
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("Test-Strategy")),
            ..Default::default()
        };

        let strategy = TestStrategy::new(config);
        trader.add_strategy(strategy).unwrap();

        let strategy_id = StrategyId::from("Test-Strategy");
        let endpoint = strategy_control_endpoint(strategy_id);
        assert!(
            get_message_bus()
                .borrow_mut()
                .endpoint_map::<StrategyCommand>()
                .is_registered(endpoint)
        );

        // Simulate an exec algorithm subscribing to the same strategy topic
        let ext_received = Rc::new(RefCell::new(0));
        let ext_clone = ext_received.clone();
        let ext_handler =
            TypedHandler::from_with_id("exec-algo-handler", move |_: &OrderEventAny| {
                *ext_clone.borrow_mut() += 1;
            });

        let order_topic = get_event_order_topic(strategy_id);
        msgbus::subscribe_order_events(order_topic.into(), ext_handler, None);

        trader.clear_strategies().unwrap();
        assert_eq!(trader.strategy_count(), 0);
        assert!(
            !get_message_bus()
                .borrow_mut()
                .endpoint_map::<StrategyCommand>()
                .is_registered(endpoint)
        );

        let event = OrderEventAny::Accepted(OrderAccepted::test_default());
        msgbus::publish_order_event(order_topic, &event);
        assert_eq!(*ext_received.borrow(), 1);
    }

    #[cfg(feature = "python")]
    #[rstest]
    fn test_inactive_python_actor_algorithm_denies_submit(#[values(false, true)] queued: bool) {
        Python::initialize();
        let (_bus, cache, portfolio, _data, _risk, _exec, clocks) = create_trader_components();
        let trader_id = TraderId::test_default();

        let mut trader = Trader::new(
            trader_id,
            UUID4::new(),
            Environment::Backtest,
            clocks,
            cache.clone(),
            portfolio,
        );

        let id = ActorId::from("PY-ACTOR");

        let algorithm = Python::attach(|py| {
            let actor = Py::new(
                py,
                PyDataActor::new(Some(DataActorConfig {
                    actor_id: Some(id),
                    ..Default::default()
                })),
            )
            .unwrap();

            actor
                .borrow_mut(py)
                .set_python_instance(actor.bind(py).as_any())
                .unwrap();
            actor.into_any()
        });

        let algorithm_id = trader
            .add_python_exec_algorithm_instance(&algorithm, id)
            .unwrap();
        let _queued = queued.then(QueuedCallbackScope::enter);
        let strategy_id = StrategyId::from("PY-001");

        let [first, nested] = ["O-PY", "O-NESTED"].map(|id| {
            let order = add_cached_exec_order(
                &cache,
                ClientOrderId::from(id),
                strategy_id,
                Some(algorithm_id),
                false,
            );
            SubmitOrder::from_order(
                &order,
                trader_id,
                None,
                None,
                UUID4::new(),
                UnixNanos::default(),
            )
        });

        let endpoint: Ustr = format!("{algorithm_id}.execute").into();

        let expected = [
            (first.client_order_id, first.command_id),
            (nested.client_order_id, nested.command_id),
        ];

        let handler = TypedHandler::from(move |event: &OrderEventAny| {
            if event.client_order_id() == expected[0].0 {
                msgbus::send_any(
                    endpoint.into(),
                    &TradingCommand::SubmitOrder(nested.clone()),
                );
            }
        });

        msgbus::subscribe_order_events(get_event_order_topic(strategy_id).into(), handler, None);
        msgbus::send_any(endpoint.into(), &TradingCommand::SubmitOrder(first));

        let cache = cache.borrow();
        for (id, command_id) in expected {
            let order = cache.order(&id).unwrap();
            assert_eq!(order.status(), OrderStatus::Denied);

            let OrderEventAny::Denied(denied) = order.last_event() else {
                panic!("expected denial")
            };

            assert_eq!(denied.causation_id, Some(command_id));
        }
    }

    #[cfg(feature = "python")]
    #[rstest]
    fn test_component_message_bus_across_registered_python_components() {
        Python::initialize();
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let bus = msgbus::get_message_bus();

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        Python::attach(|py| {
            let locals = PyDict::new(py);
            locals
                .set_item("DataActor", py.get_type::<PyDataActor>())
                .unwrap();
            locals
                .set_item("Strategy", py.get_type::<PyStrategy>())
                .unwrap();
            locals
                .set_item("ExecutionAlgorithm", py.get_type::<PyExecutionAlgorithm>())
                .unwrap();
            py.run(
                c_str!(
                    r#"
import weakref
import threading
class Hooks:
    def on_start(self): self.subscribe_topic("app.shared", self.receive)
    def on_stop(self): pass
    def on_resume(self): pass
    def on_dispose(self): pass
    def receive(self, value): self.received.append(value)
class Actor(Hooks, DataActor): pass
class TradingStrategy(Hooks, Strategy): pass
class Algorithm(Hooks, ExecutionAlgorithm): pass
actor = Actor()
strategy = TradingStrategy()
algorithm = Algorithm()
components = [actor, strategy, algorithm]
for component in components: component.received = []
references = [weakref.ref(component) for component in components]
"#
                ),
                Some(&locals),
                None,
            )
            .unwrap();
            let actor = locals.get_item("actor").unwrap().unwrap().unbind();
            let strategy = locals.get_item("strategy").unwrap().unwrap().unbind();
            let algorithm = locals.get_item("algorithm").unwrap().unwrap().unbind();
            let actor_id = ActorId::from("Actor");
            trader.add_python_actor_instance(&actor, actor_id).unwrap();
            trader.add_python_strategy_instance(&strategy).unwrap();
            let native_algorithm = algorithm
                .bind(py)
                .extract::<PyRef<PyExecutionAlgorithm>>()
                .unwrap()
                .clone();
            trader
                .add_py_execution_algorithm_instance(native_algorithm)
                .unwrap();
            drop((actor, strategy, algorithm));
            py.run(
                c_str!(
                    r#"

for component in components: component.start()
message = {"symbol": "example", "weights": [13, 29]}
for component in components: component.publish_message("app.shared", message)
for component in components:
    assert len(component.received) == 3
    assert all(value is message for value in component.received)
errors = []
def foreign():

    for component in components:
        for name, args in [("publish_message", ("app.shared", message)),
                           ("subscribe_topic", ("app.shared", component.receive)),
                           ("unsubscribe_topic", ("app.shared", component.receive))]:
            try: getattr(component, name)(*args)
            except RuntimeError: pass
            except BaseException as error: errors.append(type(error).__name__)
            else: errors.append(name)
thread = threading.Thread(target=foreign)
thread.start()
thread.join()
assert errors == []

for component in components:
    component.unsubscribe_topic("app.shared", component.receive)
    component.subscribe_topic("app.shared", component.receive)
    component.stop()
"#
                ),
                Some(&locals),
                None,
            )
            .unwrap();
            assert!(Rc::ptr_eq(&bus, &msgbus::get_message_bus()));
            trader.dispose_components().unwrap();
            py.run(
                c_str!(
                    r#"

for component in components:
    try: component.subscribe_topic("app.shared", component.receive)
    except RuntimeError: pass
    else: raise AssertionError("disposed component accepted a subscription")
del component, components, actor, strategy, algorithm
assert [reference() for reference in references] == [None, None, None]
"#
                ),
                Some(&locals),
                None,
            )
            .unwrap();
            locals.clear();
        });
    }

    #[cfg(feature = "python")]
    const QUEUED_COMPONENTS_CODE: &std::ffi::CStr = c_str!(
        r#"
class Hooks:
    def on_start(self):
        self.subscribe_signal("example")
        self.clock.set_time_alert_ns("alert", alert_time_ns)

    def on_stop(self):
        pass

    def on_resume(self):
        pass

    def record(self, hook):
        self.calls.append(hook)
        if hook == stop_on:
            self.stop()

    def on_signal(self, signal):
        self.record("on_signal")

    def on_time_event(self, event):
        self.record("on_time_event")

class DataHooks(Hooks):
    def on_start(self):
        super().on_start()
        self.subscribe_quotes(instrument_id)
        self.subscribe_data(data_type)

    def on_quote(self, quote):
        self.record("on_quote")

    def on_data(self, data):
        self.record("on_data")

class EventHooks:
    def on_order_accepted(self, event):
        self.record("on_order_accepted")

    def on_order_event(self, event):
        self.record("on_order_event")

    def on_position_opened(self, event):
        self.record("on_position_opened")

    def on_position_event(self, event):
        self.record("on_position_event")

class Actor(DataHooks, DataActor):
    pass

class TradingStrategy(EventHooks, DataHooks, Strategy):
    pass

class Algorithm(EventHooks, Hooks, ExecutionAlgorithm):
    pass

actor = Actor()
strategy = TradingStrategy()
algorithm = Algorithm()
components = [actor, strategy, algorithm]
for component in components:
    component.calls = []
"#
    );

    #[cfg(feature = "python")]
    #[rstest]
    #[case::delivered(
        "",
        false,
        &["on_signal", "on_quote", "on_data", "on_time_event"],
        &[
            "on_signal",
            "on_quote",
            "on_data",
            "on_order_accepted",
            "on_order_event",
            "on_position_opened",
            "on_position_event",
            "on_time_event",
        ],
        &[
            "on_signal",
            "on_order_accepted",
            "on_order_event",
            "on_position_opened",
            "on_position_event",
            "on_position_event",
            "on_time_event",
        ]
    )]
    #[case::after_stop_and_resume("", true, &[], &[], &[])]
    #[case::order_hook_stops(
        "on_order_accepted",
        false,
        &["on_signal", "on_quote", "on_data", "on_time_event"],
        &["on_signal", "on_quote", "on_data", "on_order_accepted"],
        &["on_signal", "on_order_accepted"]
    )]
    #[case::position_hook_stops(
        "on_position_opened",
        false,
        &["on_signal", "on_quote", "on_data", "on_time_event"],
        &[
            "on_signal",
            "on_quote",
            "on_data",
            "on_order_accepted",
            "on_order_event",
            "on_position_opened",
        ],
        &["on_signal", "on_order_accepted", "on_order_event", "on_position_opened"]
    )]
    fn test_queued_delivery_runs_python_component_hooks_at_the_drain(
        #[case] stop_on: &str,
        #[case] stale: bool,
        #[case] expected_actor: &[&str],
        #[case] expected_strategy: &[&str],
        #[case] expected_algorithm: &[&str],
    ) {
        Python::initialize();
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        replace_data_cmd_sender(Arc::new(SyncDataCommandSender));
        let trader_id = TraderId::test_default();

        let mut trader = Trader::new(
            trader_id,
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache.clone(),
            portfolio,
        );

        let quote = quote_audusd();
        let data = stub_custom_data(1, 42, None, None);
        let alert_time_ns = 2_000_000_000_u64;

        Python::attach(|py| {
            let locals = PyDict::new(py);
            locals
                .set_item("DataActor", py.get_type::<PyDataActor>())
                .unwrap();
            locals
                .set_item("Strategy", py.get_type::<PyStrategy>())
                .unwrap();
            locals
                .set_item("ExecutionAlgorithm", py.get_type::<PyExecutionAlgorithm>())
                .unwrap();
            locals.set_item("stop_on", stop_on).unwrap();
            locals
                .set_item("instrument_id", quote.instrument_id)
                .unwrap();
            locals
                .set_item("data_type", data.data_type.clone())
                .unwrap();
            locals.set_item("alert_time_ns", alert_time_ns).unwrap();
            py.run(QUEUED_COMPONENTS_CODE, Some(&locals), None).unwrap();
            let actor = locals.get_item("actor").unwrap().unwrap();
            let strategy = locals.get_item("strategy").unwrap().unwrap();
            let algorithm = locals.get_item("algorithm").unwrap().unwrap();
            let components = locals.get_item("components").unwrap().unwrap();

            let calls = |component: &Bound<'_, PyAny>| {
                let calls = component.getattr("calls").unwrap();
                calls.extract::<Vec<String>>().unwrap()
            };

            trader
                .add_python_actor_instance(&actor.clone().unbind(), ActorId::from("Actor"))
                .unwrap();
            let strategy_id = trader
                .add_python_strategy_instance(&strategy.clone().unbind())
                .unwrap();
            let native_algorithm = algorithm
                .extract::<PyRef<PyExecutionAlgorithm>>()
                .unwrap()
                .clone();
            let exec_algorithm_id = trader
                .add_py_execution_algorithm_instance(native_algorithm)
                .unwrap();
            let order = add_cached_exec_order(
                &cache,
                ClientOrderId::from("O-QUEUED-001"),
                strategy_id,
                Some(exec_algorithm_id),
                false,
            );
            trader.start_components().unwrap();

            let accepted = OrderEventAny::Accepted(
                OrderAcceptedSpec::builder()
                    .trader_id(trader_id)
                    .strategy_id(strategy_id)
                    .instrument_id(order.instrument_id())
                    .client_order_id(order.client_order_id())
                    .build(),
            );
            let fill = OrderFilledSpec::builder()
                .strategy_id(strategy_id)
                .instrument_id(quote.instrument_id)
                .position_id(PositionId::from("P-001"))
                .last_qty(Quantity::from("100"))
                .last_px(Price::from("0.8000"))
                .build();
            let position = Position::new(&InstrumentAny::CurrencyPair(audusd_sim()), fill.clone());
            let opened = PositionOpened::create(&position, &fill, UUID4::new(), 0.into());
            let opened = PositionEvent::PositionOpened(opened);
            let adjusted = PositionEvent::PositionAdjusted(PositionAdjusted::new(
                trader_id,
                strategy_id,
                quote.instrument_id,
                PositionId::from("P-001"),
                AccountId::test_default(),
                PositionAdjustmentType::Funding,
                None,
                None,
                None,
                UUID4::new(),
                0.into(),
                0.into(),
            ));

            let _queued_delivery = QueuedCallbackScope::enter();
            actor
                .call_method1("publish_signal", ("example", 1))
                .unwrap();
            msgbus::publish_quote(get_quotes_topic(quote.instrument_id), &quote);
            msgbus::publish_any(get_custom_topic(&data.data_type), &data);
            msgbus::publish_order_event(get_event_order_topic(strategy_id), &accepted);
            msgbus::publish_position_event(get_event_position_topic(strategy_id), &opened);
            msgbus::publish_position_event(get_event_position_topic(strategy_id), &adjusted);
            let dispatched: usize = trader
                .get_component_clocks()
                .iter()
                .map(|clock| dispatch_component_time_events(clock, alert_time_ns.into()))
                .sum();
            let admitted = [calls(&actor), calls(&strategy), calls(&algorithm)];

            if stale {
                for component in components.try_iter().unwrap() {
                    let component = component.unwrap();
                    component.call_method0("stop").unwrap();
                    component.call_method0("resume").unwrap();
                }
            }

            let pending = drain_callbacks(32);

            assert_eq!(dispatched, 3);
            assert_eq!(admitted, [const { Vec::<String>::new() }; 3]);
            assert_eq!(pending, Ok(false));
            assert_eq!(callback_failure(), None);
            assert_eq!(calls(&actor), expected_actor);
            assert_eq!(calls(&strategy), expected_strategy);
            assert_eq!(calls(&algorithm), expected_algorithm);
        });
    }

    #[cfg(feature = "python")]
    #[rstest]
    fn test_python_actor_and_strategy_state_callbacks_use_registered_types() {
        pyo3::Python::initialize();

        Python::attach(|py| {
            py.run(
                c_str!(
                    r#"
class StateComponent:
    def __init__(self, state):
        self.state = state
        self.loaded = None
        self.calls = []

    def on_load(self, state):
        self.calls.append("on_load")
        self.loaded = dict(state)

    def on_save(self):
        self.calls.append("on_save")
        return self.state
"#
                ),
                None,
                None,
            )
            .unwrap();

            let component_class = py.eval(c_str!("StateComponent"), None, None).unwrap();
            let actor_save =
                IndexMap::from([("actor-save".to_string(), b"python-actor-saved".to_vec())]);
            let strategy_save = IndexMap::from([(
                "strategy-save".to_string(),
                b"python-strategy-saved".to_vec(),
            )]);
            let py_actor_state = PyDict::new(py);
            py_actor_state
                .set_item("actor-save", b"python-actor-saved")
                .unwrap();
            let py_strategy_state = PyDict::new(py);
            py_strategy_state
                .set_item("strategy-save", b"python-strategy-saved")
                .unwrap();
            let py_actor = component_class.call1((py_actor_state,)).unwrap().unbind();
            let py_strategy = component_class
                .call1((py_strategy_state,))
                .unwrap()
                .unbind();

            let actor_id = ActorId::from("PYTHON-STATE-ACTOR");
            let strategy_id = StrategyId::from("PYTHON-STATE-STRATEGY-001");
            let actor_load =
                IndexMap::from([("actor-load".to_string(), b"python-actor-loaded".to_vec())]);
            let strategy_load = IndexMap::from([(
                "strategy-load".to_string(),
                b"python-strategy-loaded".to_vec(),
            )]);
            let (database, control) = TestCacheDatabaseControl::create();
            control.set_actor_state(actor_id, &actor_load);
            control.set_strategy_state(strategy_id, &strategy_load);

            let (
                _msgbus,
                cache,
                portfolio,
                _data_engine,
                _risk_engine,
                _exec_engine,
                clock_factory,
            ) = create_trader_components();
            cache.borrow_mut().set_database(Box::new(database));
            let trader_id = TraderId::test_default();

            let mut trader = Trader::new(
                trader_id,
                UUID4::new(),
                Environment::Backtest,
                clock_factory,
                cache.clone(),
                portfolio.clone(),
            );

            let mut actor = PyDataActor::new(Some(DataActorConfig {
                actor_id: Some(actor_id),
                ..Default::default()
            }));

            actor.set_python_instance(py_actor.bind(py)).unwrap();
            let actor_clock = trader.create_component_clock(ComponentId::from(actor_id));
            actor
                .register(trader_id, actor_clock, cache.clone())
                .unwrap();
            actor.register_in_global_registries().unwrap();
            trader
                .add_actor_id_for_lifecycle::<PyDataActorInner>(actor_id)
                .unwrap();

            let mut strategy = PyStrategy::new(Some(StrategyConfig {
                strategy_id: Some(strategy_id),
                ..Default::default()
            }));

            strategy.set_python_instance(py_strategy.bind(py)).unwrap();
            let strategy_clock = trader.create_component_clock(ComponentId::from(strategy_id));
            strategy
                .register(trader_id, strategy_clock, cache, portfolio)
                .unwrap();
            strategy.register_in_global_registries().unwrap();
            trader
                .add_strategy_id_with_subscriptions::<PyStrategyInner>(strategy_id)
                .unwrap();

            let trader = Rc::new(RefCell::new(trader));
            Trader::load_state(&trader).unwrap();
            Trader::save_state(&trader).unwrap();

            let actor_loaded = py_actor
                .getattr(py, "loaded")
                .unwrap()
                .extract::<std::collections::HashMap<String, Vec<u8>>>(py)
                .unwrap();
            let strategy_loaded = py_strategy
                .getattr(py, "loaded")
                .unwrap()
                .extract::<std::collections::HashMap<String, Vec<u8>>>(py)
                .unwrap();
            let actor_calls = py_actor
                .getattr(py, "calls")
                .unwrap()
                .extract::<Vec<String>>(py)
                .unwrap();
            let strategy_calls = py_strategy
                .getattr(py, "calls")
                .unwrap()
                .extract::<Vec<String>>(py)
                .unwrap();

            assert_eq!(
                actor_loaded,
                std::collections::HashMap::from([(
                    "actor-load".to_string(),
                    b"python-actor-loaded".to_vec(),
                )])
            );
            assert_eq!(
                strategy_loaded,
                std::collections::HashMap::from([(
                    "strategy-load".to_string(),
                    b"python-strategy-loaded".to_vec(),
                )])
            );
            assert_eq!(actor_calls, vec!["on_load", "on_save"]);
            assert_eq!(strategy_calls, vec!["on_load", "on_save"]);
            assert_eq!(control.actor_state(&actor_id), Some(actor_save));
            assert_eq!(control.strategy_state(&strategy_id), Some(strategy_save));
        });
    }

    #[rstest]
    fn test_clear_actors_disposes_and_clears_state() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let trader_id = TraderId::test_default();
        let instance_id = UUID4::new();

        let mut trader = Trader::new(
            trader_id,
            instance_id,
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let actor_a = TestDataActor::new(DataActorConfig {
            actor_id: Some(ActorId::from("Actor-A")),
            ..Default::default()
        });

        let actor_b = TestDataActor::new(DataActorConfig {
            actor_id: Some(ActorId::from("Actor-B")),
            ..Default::default()
        });

        trader.add_actor(actor_a).unwrap();
        trader.add_actor(actor_b).unwrap();
        assert_eq!(trader.actor_count(), 2);
        assert_eq!(
            trader.get_component_clocks().len(),
            2,
            "each registered actor must have a component clock",
        );

        trader.clear_actors().unwrap();

        assert_eq!(trader.actor_count(), 0);
        assert!(trader.actor_ids().is_empty());
        assert_eq!(
            trader.get_component_clocks().len(),
            0,
            "actor clocks must be dropped after clear_actors",
        );
    }

    #[rstest]
    #[case::removed(false, true)]
    #[case::reused(true, true)]
    #[case::invalid_registration(false, false)]
    fn test_queued_actor_time_event_is_revoked_on_retirement(
        #[case] reuse_id: bool,
        #[case] retire: bool,
    ) {
        let _guard = init_logging(
            TraderId::test_default(),
            UUID4::new(),
            LoggerConfig::default(),
            FileWriterConfig::default(),
        )
        .unwrap();
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let retired_id = ActorId::from("Queued-Retirement");
        let active_id = ActorId::from("Queued-Active");
        for actor_id in [retired_id, active_id] {
            trader
                .add_actor(TestDataActor::new(DataActorConfig {
                    actor_id: Some(actor_id),
                    ..Default::default()
                }))
                .unwrap();

            trader.start_actor(&actor_id).unwrap();
        }

        let mut handlers = Vec::new();
        let interval = DurationNanos::new(1_000_000_000);

        for clock in trader.get_component_clocks() {
            clock
                .borrow_mut()
                .set_timer_ns("stats", interval, None, None, None, None, None)
                .unwrap();
            let deadline = clock.borrow().timestamp_ns() + interval;
            handlers.extend(queue_component_time_events(&clock, deadline));
        }

        assert_eq!(handlers.len(), 2);

        if retire {
            trader.remove_actor(&retired_id).unwrap();
        } else {
            deregister_actor(&retired_id.inner());
        }

        if reuse_id {
            trader
                .add_actor(TestDataActor::new(DataActorConfig {
                    actor_id: Some(retired_id),
                    ..Default::default()
                }))
                .unwrap();

            trader.start_actor(&retired_id).unwrap();
        }

        arm_shutdown_on_error(true);

        for handler in handlers {
            handler.run();
        }

        let trigger = take_shutdown_on_error_trigger();
        disarm_shutdown_on_error();

        if retire {
            assert!(
                trigger.is_none(),
                "retired callback logged an error: {trigger:?}"
            );
        } else {
            assert_eq!(
                trigger.unwrap().message,
                format!("Actor {retired_id} not found for time event handling")
            );
        }

        assert_eq!(
            get_actor_unchecked::<TestDataActor>(&active_id.inner()).time_events,
            1
        );

        if reuse_id {
            assert_eq!(
                get_actor_unchecked::<TestDataActor>(&retired_id.inner()).time_events,
                0
            );
        } else {
            assert!(!actor_exists(&retired_id.inner()));
        }
    }

    #[rstest]
    fn test_failed_dispose_preserves_queued_callbacks_until_retry(
        #[values(false, true)] named: bool,
    ) {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let actor_id = ActorId::from("Queued-Failed-Dispose");

        let mut actor = TestDataActor::new(DataActorConfig {
            actor_id: Some(actor_id),
            ..Default::default()
        });

        actor.fail_dispose = true;
        trader.add_actor(actor).unwrap();
        let clock = trader.get_component_clocks().pop().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let callback_calls = calls.clone();
        let callback = TimeEventCallback::from(move |_| {
            callback_calls.fetch_add(1, Ordering::Relaxed);
        });

        if !named {
            clock
                .borrow_mut()
                .register_default_handler(callback.clone());
        }

        let interval = DurationNanos::new(1_000_000_000);
        clock
            .borrow_mut()
            .set_timer_ns(
                "queued",
                interval,
                None,
                None,
                named.then_some(callback),
                None,
                None,
            )
            .unwrap();

        let first_tick = clock.borrow().timestamp_ns() + interval;
        let handlers = queue_component_time_events(&clock, first_tick);
        assert_eq!(handlers.len(), 1);

        let error = trader.remove_actor(&actor_id).unwrap_err();
        assert_eq!(error.to_string(), "test actor dispose failure");

        for handler in handlers {
            handler.run();
        }

        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert!(actor_exists(&actor_id.inner()));
        assert!(get_component(&actor_id.inner()).is_some());
        assert_eq!(trader.actor_ids(), vec![actor_id]);
        assert_eq!(clock.borrow().timer_count(), 1);

        let handlers = queue_component_time_events(&clock, first_tick + interval);
        assert_eq!(handlers.len(), 1);
        trader.remove_actor(&actor_id).unwrap();

        for handler in handlers {
            handler.run();
        }

        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert!(!actor_exists(&actor_id.inner()));
        assert!(get_component(&actor_id.inner()).is_none());
        assert!(trader.get_component_clocks().is_empty());
        assert!(trader.actor_ids().is_empty());
        assert_eq!(clock.borrow().timer_count(), 0);
    }

    #[rstest]
    fn test_remove_actor_deregisters_component() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let retired_id = ActorId::from("Retired-Actor");
        let retained_id = ActorId::from("Retained-Actor");
        trader
            .add_actor(TestDataActor::new(DataActorConfig {
                actor_id: Some(retired_id),
                ..Default::default()
            }))
            .unwrap();

        trader
            .add_actor(TestDataActor::new(DataActorConfig {
                actor_id: Some(retained_id),
                ..Default::default()
            }))
            .unwrap();

        trader.remove_actor(&retired_id).unwrap();

        assert!(get_component(&retired_id.inner()).is_none());
        assert!(!actor_exists(&retired_id.inner()));
        assert_eq!(trader.actor_ids(), vec![retained_id]);
        assert_eq!(trader.get_component_clocks().len(), 1);

        // Deregistration is exact: an unrelated component sharing the registry survives
        assert!(get_component(&retained_id.inner()).is_some());
        assert!(actor_exists(&retained_id.inner()));
    }

    #[rstest]
    fn test_remove_strategy_deregisters_component() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        trader
            .add_strategy(TestStrategy::new(StrategyConfig {
                strategy_id: Some(StrategyId::from("Retired-001")),
                ..Default::default()
            }))
            .unwrap();

        trader
            .add_strategy(TestStrategy::new(StrategyConfig {
                strategy_id: Some(StrategyId::from("Retained-002")),
                ..Default::default()
            }))
            .unwrap();

        let retired_id = StrategyId::from("Retired-001");
        let retained_id = StrategyId::from("Retained-002");

        // The control endpoint lives in the typed endpoint map, not the `register_any` endpoints
        let control_endpoint_registered = |strategy_id| {
            get_message_bus()
                .borrow_mut()
                .endpoint_map::<StrategyCommand>()
                .get(strategy_control_endpoint(strategy_id))
                .is_some()
        };

        assert!(control_endpoint_registered(retired_id));
        assert!(control_endpoint_registered(retained_id));

        let factory = get_actor_unchecked::<TestStrategy>(&retained_id.inner()).order_factory_rc();
        factory.borrow_mut().set_client_order_id_count(7);

        trader.remove_strategy(&retired_id).unwrap();
        trader.check_backtest_reset().unwrap();
        trader.reset_backtest_state().unwrap();

        assert!(get_component(&retired_id.inner()).is_none());
        assert!(!actor_exists(&retired_id.inner()));
        assert!(!trader.strategy_handler_ids.contains_key(&retired_id));
        assert!(
            !control_endpoint_registered(retired_id),
            "the retired strategy control endpoint must be deregistered",
        );
        assert_eq!(trader.strategy_ids(), vec![retained_id]);

        assert!(get_component(&retained_id.inner()).is_some());
        assert!(actor_exists(&retained_id.inner()));
        assert!(trader.strategy_handler_ids.contains_key(&retained_id));
        assert_eq!(factory.borrow().client_order_id_count(), 0);
        assert!(
            control_endpoint_registered(retained_id),
            "deregistration must not remove an unrelated strategy's control endpoint",
        );
    }

    #[rstest]
    #[case("clear_actors")]
    #[case("remove_actor")]
    #[case("remove_strategy")]
    fn test_retirement_reports_stop_hook_errors(
        #[case] method: &str,
        #[values(
            ComponentState::Ready,
            ComponentState::Starting,
            ComponentState::Running,
            ComponentState::Resuming,
            ComponentState::Degraded,
            ComponentState::Stopping,
            ComponentState::Stopped,
            ComponentState::Faulted,
            ComponentState::Disposed
        )]
        state: ComponentState,
    ) {
        let _guard = init_logging(
            TraderId::test_default(),
            UUID4::new(),
            LoggerConfig::default(),
            FileWriterConfig::default(),
        )
        .unwrap();
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let actor_id = ActorId::from("Failing-Stop-Actor");
        let strategy_id = StrategyId::from("Failing-Stop-Strategy");

        let transitions: &[ComponentTrigger] = match state {
            ComponentState::Ready => &[],
            ComponentState::Starting => &[ComponentTrigger::Start],
            ComponentState::Running => &[ComponentTrigger::Start, ComponentTrigger::StartCompleted],
            ComponentState::Resuming => &[
                ComponentTrigger::Start,
                ComponentTrigger::StartCompleted,
                ComponentTrigger::Stop,
                ComponentTrigger::StopCompleted,
                ComponentTrigger::Resume,
            ],
            ComponentState::Degraded => &[
                ComponentTrigger::Start,
                ComponentTrigger::StartCompleted,
                ComponentTrigger::Degrade,
                ComponentTrigger::DegradeCompleted,
            ],
            ComponentState::Stopping => &[
                ComponentTrigger::Start,
                ComponentTrigger::StartCompleted,
                ComponentTrigger::Stop,
            ],
            ComponentState::Stopped => &[
                ComponentTrigger::Start,
                ComponentTrigger::StartCompleted,
                ComponentTrigger::Stop,
                ComponentTrigger::StopCompleted,
            ],
            ComponentState::Faulted => &[
                ComponentTrigger::Start,
                ComponentTrigger::StartCompleted,
                ComponentTrigger::Fault,
                ComponentTrigger::FaultCompleted,
            ],
            ComponentState::Disposed => &[
                ComponentTrigger::Dispose,
                ComponentTrigger::DisposeCompleted,
            ],
            _ => unreachable!(),
        };

        let prepare = |component: &mut dyn Component| {
            for trigger in transitions {
                component.transition_state(*trigger).unwrap();
            }
        };

        let (id, error) = if method == "remove_strategy" {
            let mut strategy = TestStrategy::new(StrategyConfig {
                strategy_id: Some(strategy_id),
                ..Default::default()
            });

            strategy.fail_stop = true;
            trader.add_strategy(strategy).unwrap();
            prepare(&mut *get_actor_unchecked::<TestStrategy>(
                &strategy_id.inner(),
            ));
            (strategy_id.inner(), "test strategy stop failure")
        } else {
            let mut actor = TestDataActor::new(DataActorConfig {
                actor_id: Some(actor_id),
                ..Default::default()
            });

            actor.fail_stop = true;
            trader.add_actor(actor).unwrap();
            prepare(&mut *get_actor_unchecked::<TestDataActor>(
                &actor_id.inner(),
            ));
            (actor_id.inner(), "test actor stop failure")
        };

        let other_id = ActorId::from("Other-Actor");
        trader
            .add_actor(TestDataActor::new(DataActorConfig {
                actor_id: Some(other_id),
                ..Default::default()
            }))
            .unwrap();

        arm_shutdown_on_error(true);

        let result = match method {
            "clear_actors" => trader.clear_actors(),
            "remove_actor" => trader.remove_actor(&actor_id),
            "remove_strategy" => trader.remove_strategy(&strategy_id),
            _ => unreachable!(),
        };

        let trigger = take_shutdown_on_error_trigger();
        disarm_shutdown_on_error();

        result.unwrap();
        assert!(get_component(&id).is_none());
        assert!(!actor_exists(&id));
        assert_eq!(trader.strategy_count(), 0);
        assert_eq!(trader.actor_count(), usize::from(method != "clear_actors"));
        assert_eq!(actor_exists(&other_id.inner()), method != "clear_actors");

        if matches!(
            state,
            ComponentState::Starting
                | ComponentState::Running
                | ComponentState::Resuming
                | ComponentState::Degraded
        ) {
            let trigger = trigger.unwrap();
            assert_eq!(trigger.component, id);
            assert_eq!(trigger.message, error);
        } else {
            assert_eq!(trigger, None);
        }
    }

    #[rstest]
    fn test_remove_actor_disposes_after_stop_hook_failure() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let actor_id = ActorId::from("Failing-Stop-Actor");

        let mut actor = TestDataActor::new(DataActorConfig {
            actor_id: Some(actor_id),
            ..Default::default()
        });

        actor.fail_stop = true;
        trader.add_actor(actor).unwrap();
        trader.start_actor(&actor_id).unwrap();

        let error = stop_component(&actor_id.inner()).unwrap_err();
        assert_eq!(error.to_string(), "test actor stop failure");
        assert_eq!(
            component_state(&actor_id.inner()).unwrap(),
            ComponentState::Stopping,
        );

        trader.remove_actor(&actor_id).unwrap();

        assert!(get_component(&actor_id.inner()).is_none());
        assert!(!actor_exists(&actor_id.inner()));
        assert!(!trader.actor_ids().contains(&actor_id));
    }

    #[rstest]
    fn test_remove_strategy_disposes_after_stop_hook_failure() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let strategy_id = StrategyId::from("Failing-Stop-Strategy");

        let mut strategy = TestStrategy::new(StrategyConfig {
            strategy_id: Some(strategy_id),
            ..Default::default()
        });

        strategy.fail_stop = true;
        trader.add_strategy(strategy).unwrap();
        trader.start_strategy(&strategy_id).unwrap();

        let error = stop_component(&strategy_id.inner()).unwrap_err();
        assert_eq!(error.to_string(), "test strategy stop failure");
        assert_eq!(
            component_state(&strategy_id.inner()).unwrap(),
            ComponentState::Stopping,
        );

        trader.remove_strategy(&strategy_id).unwrap();

        assert!(get_component(&strategy_id.inner()).is_none());
        assert!(!actor_exists(&strategy_id.inner()));
        assert!(!trader.strategy_ids().contains(&strategy_id));
    }

    #[rstest]
    fn test_clear_exec_algorithms_deregisters_components() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let first_id = ExecAlgorithmId::from("EXEC-ALGO-1");
        let second_id = ExecAlgorithmId::from("EXEC-ALGO-2");
        for exec_algorithm_id in [first_id, second_id] {
            trader
                .add_exec_algorithm(TestExecutionAlgorithm::new(ExecutionAlgorithmConfig {
                    exec_algorithm_id: Some(exec_algorithm_id),
                    ..Default::default()
                }))
                .unwrap();
        }

        for exec_algorithm_id in [first_id, second_id] {
            assert!(
                msgbus::has_endpoint(&format!("{exec_algorithm_id}.execute")),
                "the execute endpoint must be registered before clearing",
            );
        }

        let stop = trader.prepare_dependency_stop();
        trader.clear_exec_algorithms().unwrap();
        stop(None).unwrap();
        trader.reset_backtest_state().unwrap();

        for exec_algorithm_id in [first_id, second_id] {
            assert!(get_component(&exec_algorithm_id.inner()).is_none());
            assert!(!actor_exists(&exec_algorithm_id.inner()));
            assert!(!msgbus::has_endpoint(&format!(
                "{exec_algorithm_id}.execute"
            )));
        }

        assert!(trader.exec_algorithm_ids().is_empty());
        assert!(trader.get_component_clocks().is_empty());
    }

    #[rstest]
    fn test_failed_dispose_preserves_registration() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let actor_id = ActorId::from("Failing-Dispose-Actor");

        let mut actor = TestDataActor::new(DataActorConfig {
            actor_id: Some(actor_id),
            ..Default::default()
        });

        actor.fail_dispose = true;
        trader.add_actor(actor).unwrap();

        let error = trader.remove_actor(&actor_id).unwrap_err();

        assert_eq!(error.to_string(), "test actor dispose failure");
        assert_eq!(trader.actor_ids(), vec![actor_id]);
        assert_eq!(trader.get_component_clocks().len(), 1);
        assert!(get_component(&actor_id.inner()).is_some());
        assert!(actor_exists(&actor_id.inner()));
        assert_eq!(
            component_state(&actor_id.inner()).unwrap(),
            ComponentState::Faulted,
            "a failed disposal faults the component rather than reaching Disposed",
        );
    }

    #[rstest]
    fn test_dispose_components_retires_all_component_types_after_a_failed_hook() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let first = ActorId::from("Dispose-Failing-Actor");
        let second = ActorId::from("Dispose-Later-Actor");
        for id in [first, second] {
            let mut actor = TestDataActor::new(DataActorConfig {
                actor_id: Some(id),
                ..Default::default()
            });

            actor.fail_dispose = id == first;
            trader.add_actor(actor).unwrap();
        }

        let strategy_id = StrategyId::from("Dispose-Later-001");
        let algorithm_id = ExecAlgorithmId::from("Dispose-Later-Algorithm");
        trader
            .add_strategy(TestStrategy::new(StrategyConfig {
                strategy_id: Some(strategy_id),
                ..Default::default()
            }))
            .unwrap();

        trader
            .add_exec_algorithm(TestExecutionAlgorithm::new(ExecutionAlgorithmConfig {
                exec_algorithm_id: Some(algorithm_id),
                ..Default::default()
            }))
            .unwrap();

        let error = trader.dispose_components().unwrap_err();

        assert_eq!(
            error.to_string(),
            "Failed to dispose trader components: Dispose-Failing-Actor: test actor dispose failure",
        );
        assert!(trader.actor_ids().is_empty());
        assert!(trader.strategy_ids().is_empty());
        assert!(trader.exec_algorithm_ids().is_empty());
        assert!(trader.get_component_clocks().is_empty());

        for id in [
            first.inner(),
            second.inner(),
            strategy_id.inner(),
            algorithm_id.inner(),
        ] {
            assert!(!actor_exists(&id));
            assert!(get_component(&id).is_none());
        }
    }

    #[rstest]
    fn test_dispose_components_reports_one_retirement_error_for_an_already_faulted_strategy() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache.clone(),
            portfolio,
        );

        let id = StrategyId::from("Faulted-001");
        trader
            .add_strategy(TestStrategy::new(StrategyConfig {
                strategy_id: Some(id),
                ..Default::default()
            }))
            .unwrap();

        start_component(&id.inner()).unwrap();
        get_actor_unchecked::<TestStrategy>(&id.inner())
            .fault()
            .unwrap();

        let cache_borrow = cache.borrow();
        let error = trader.dispose_components().unwrap_err();

        assert_eq!(
            error.to_string(),
            "Failed to dispose trader components: Faulted-001: Cannot clear external order claims: RefCell already borrowed",
        );
        assert_eq!(trader.strategy_ids(), vec![id]);
        assert_eq!(
            component_state(&id.inner()).unwrap(),
            ComponentState::Faulted
        );

        drop(cache_borrow);
        trader.dispose_components().unwrap();

        assert!(trader.strategy_ids().is_empty());
        assert!(get_component(&id.inner()).is_none());
    }

    #[rstest]
    fn test_failed_dispose_component_can_be_retired() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let actor_id = ActorId::from("Retired-After-Failed-Dispose-Actor");

        let mut actor = TestDataActor::new(DataActorConfig {
            actor_id: Some(actor_id),
            ..Default::default()
        });

        actor.fail_dispose = true;
        trader.add_actor(actor).unwrap();
        trader.start_actor(&actor_id).unwrap();

        let instrument_id = InstrumentId::from("AUD/USD.SIM");
        let deltas_topic = get_book_deltas_topic(instrument_id);
        get_actor_unchecked::<TestDataActor>(&actor_id.inner()).subscribe_book_deltas(
            instrument_id,
            BookType::L3_MBO,
            None,
            None,
            false,
            None,
        );

        trader.remove_actor(&actor_id).unwrap_err();
        assert_eq!(
            component_state(&actor_id.inner()).unwrap(),
            ComponentState::Faulted
        );
        assert_eq!(msgbus::subscriber_count_deltas(deltas_topic), 1);

        // The dead end this closes: retirement previously failed for the life of the process
        trader.remove_actor(&actor_id).unwrap();

        assert!(get_component(&actor_id.inner()).is_none());
        assert!(!actor_exists(&actor_id.inner()));
        assert!(trader.actor_ids().is_empty());
        assert!(trader.get_component_clocks().is_empty());
        assert_eq!(msgbus::subscriber_count_deltas(deltas_topic), 0);
    }

    #[rstest]
    fn test_failed_dispose_preserves_subscriptions() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let actor_id = ActorId::from("Subscribed-Failing-Dispose-Actor");

        let mut actor = TestDataActor::new(DataActorConfig {
            actor_id: Some(actor_id),
            ..Default::default()
        });

        actor.fail_dispose = true;
        trader.add_actor(actor).unwrap();
        trader.start_actor(&actor_id).unwrap();

        let instrument_id = InstrumentId::from("AUD/USD.SIM");
        let deltas_topic = get_book_deltas_topic(instrument_id);
        get_actor_unchecked::<TestDataActor>(&actor_id.inner()).subscribe_book_deltas(
            instrument_id,
            BookType::L3_MBO,
            None,
            None,
            false,
            None,
        );

        // Positive control: without this the check after the failed disposal would be vacuous
        assert_eq!(msgbus::subscriber_count_deltas(deltas_topic), 1);

        trader.remove_actor(&actor_id).unwrap_err();

        assert_eq!(msgbus::subscriber_count_deltas(deltas_topic), 1);
    }

    #[rstest]
    fn test_runtime_faulted_component_retires_without_leaking_subscriptions() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let actor_id = ActorId::from("Runtime-Faulted-Actor");
        trader
            .add_actor(TestDataActor::new(DataActorConfig {
                actor_id: Some(actor_id),
                ..Default::default()
            }))
            .unwrap();

        trader.start_actor(&actor_id).unwrap();

        let instrument_id = InstrumentId::from("AUD/USD.SIM");
        let deltas_topic = get_book_deltas_topic(instrument_id);
        get_actor_unchecked::<TestDataActor>(&actor_id.inner()).subscribe_book_deltas(
            instrument_id,
            BookType::L3_MBO,
            None,
            None,
            false,
            None,
        );

        // Positive control: without this the check after retirement would be vacuous
        assert_eq!(msgbus::subscriber_count_deltas(deltas_topic), 1);

        // Faulting at runtime is a separate route to Faulted from a failed disposal, and
        // retirement skips disposal for a faulted component
        get_actor_unchecked::<TestDataActor>(&actor_id.inner())
            .fault()
            .unwrap();
        assert_eq!(
            component_state(&actor_id.inner()).unwrap(),
            ComponentState::Faulted
        );

        trader.remove_actor(&actor_id).unwrap();

        assert_eq!(msgbus::subscriber_count_deltas(deltas_topic), 0);
        assert!(get_component(&actor_id.inner()).is_none());
        assert!(!actor_exists(&actor_id.inner()));
    }

    #[rstest]
    fn test_actor_retires_after_fault_hook_failure() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let actor_id = ActorId::from("Failing-Fault-Actor");

        let mut actor = TestDataActor::new(DataActorConfig {
            actor_id: Some(actor_id),
            ..Default::default()
        });

        actor.fail_fault = true;
        trader.add_actor(actor).unwrap();
        trader.start_actor(&actor_id).unwrap();

        let instrument_id = InstrumentId::from("AUD/USD.SIM");
        let deltas_topic = get_book_deltas_topic(instrument_id);
        get_actor_unchecked::<TestDataActor>(&actor_id.inner()).subscribe_book_deltas(
            instrument_id,
            BookType::L3_MBO,
            None,
            None,
            false,
            None,
        );
        assert_eq!(msgbus::subscriber_count_deltas(deltas_topic), 1);

        let error = get_actor_unchecked::<TestDataActor>(&actor_id.inner())
            .fault()
            .unwrap_err();
        assert_eq!(error.to_string(), "test actor fault failure");
        assert_eq!(
            component_state(&actor_id.inner()).unwrap(),
            ComponentState::Faulting,
        );
        assert_eq!(msgbus::subscriber_count_deltas(deltas_topic), 0);

        trader.remove_actor(&actor_id).unwrap();

        assert!(get_component(&actor_id.inner()).is_none());
        assert!(!actor_exists(&actor_id.inner()));
        assert!(trader.actor_ids().is_empty());
        assert!(trader.get_component_clocks().is_empty());
    }

    #[rstest]
    fn test_already_disposed_component_can_be_removed() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let actor_id = ActorId::from("Directly-Disposed-Actor");
        trader
            .add_actor(TestDataActor::new(DataActorConfig {
                actor_id: Some(actor_id),
                ..Default::default()
            }))
            .unwrap();

        // Mirrors a Python caller invoking `dispose()` on its own component
        dispose_component(&actor_id.inner()).unwrap();
        assert_eq!(
            component_state(&actor_id.inner()).unwrap(),
            ComponentState::Disposed
        );

        trader.remove_actor(&actor_id).unwrap();

        assert!(get_component(&actor_id.inner()).is_none());
        assert!(!actor_exists(&actor_id.inner()));
        assert!(trader.actor_ids().is_empty());
        assert!(trader.get_component_clocks().is_empty());
    }

    #[cfg(feature = "python")]
    fn install_owned_actor_module(py: Python<'_>, module_name: &str) {
        let module = PyModule::new(py, module_name).expect("test module should create");
        module
            .setattr("DataActor", py.get_type::<PyDataActor>())
            .expect("DataActor type should bind");
        module
            .setattr("INSTANCES", PyDict::new(py))
            .expect("INSTANCES should bind");

        let code = std::ffi::CString::new(
            r#"
import weakref


class OwnedActor(DataActor):
    def __init__(self):
        super().__init__()
        INSTANCES["actor"] = weakref.ref(self)
"#,
        )
        .expect("python test code should be valid CString");

        py.run(code.as_c_str(), Some(&module.dict()), None)
            .expect("test actor code should execute");

        py.import("sys")
            .expect("sys should import")
            .getattr("modules")
            .expect("sys.modules should exist")
            .set_item(module_name, module)
            .expect("test actor module should register");
    }

    #[cfg(feature = "python")]
    fn owned_actor_is_alive(py: Python<'_>, module_name: &str) -> bool {
        !py.import(module_name)
            .expect("test actor module should import")
            .getattr("INSTANCES")
            .expect("INSTANCES should exist")
            .get_item("actor")
            .expect("the actor weak reference should be recorded")
            .call0()
            .expect("a weak reference should be callable")
            .is_none()
    }

    #[cfg(feature = "python")]
    #[rstest]
    fn test_trader_owns_python_actor_wrapper_until_removal() {
        Python::initialize();

        let module_name = "test_trader_owned_actor";
        Python::attach(|py| install_owned_actor_module(py, module_name));

        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let actor_id = trader
            .add_actor_from_importable_config(&ImportableActorConfig {
                actor_path: format!("{module_name}:OwnedActor"),
                config_path: String::new(),
                config: std::collections::HashMap::new(),
            })
            .unwrap();

        assert_eq!(actor_id, ActorId::from("OwnedActor"));
        assert!(
            Python::attach(|py| owned_actor_is_alive(py, module_name)),
            "the trader must own the registered wrapper after the caller drops its reference",
        );

        trader.remove_actor(&actor_id).unwrap();

        assert!(
            !Python::attach(|py| owned_actor_is_alive(py, module_name)),
            "removal must release the trader's strong owner and let the wrapper be collected",
        );
        assert!(get_component(&actor_id.inner()).is_none());
        assert!(!actor_exists(&actor_id.inner()));
    }

    #[cfg(feature = "python")]
    fn install_python_component_module(py: Python<'_>, module_name: &str) {
        let module = PyModule::new(py, module_name).expect("test module should create");
        module
            .setattr("DataActor", py.get_type::<PyDataActor>())
            .expect("DataActor type should bind");
        module
            .setattr("Strategy", py.get_type::<PyStrategy>())
            .expect("Strategy type should bind");

        let code = c_str!(
            r#"
class ModuleActor(DataActor):
    pass


class ModuleStrategy(Strategy):
    pass
"#
        );

        py.run(code, Some(&module.dict()), None)
            .expect("test component code should execute");

        py.import("sys")
            .expect("sys should import")
            .getattr("modules")
            .expect("sys.modules should exist")
            .set_item(module_name, module)
            .expect("test component module should register");
    }

    #[cfg(feature = "python")]
    fn create_python_component(py: Python<'_>, module_name: &str, class_name: &str) -> Py<PyAny> {
        py.import(module_name)
            .expect("test component module should import")
            .getattr(class_name)
            .expect("test component class should exist")
            .call0()
            .expect("test component should construct")
            .unbind()
    }

    #[cfg(feature = "python")]
    #[rstest]
    fn test_automatic_python_strategy_tag_skips_existing_tags(
        #[values(false, true)] remove_first: bool,
    ) {
        Python::initialize();
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        Python::attach(|py| {
            let module_name = "test_automatic_python_strategy_tag";
            install_python_component_module(py, module_name);

            if remove_first {
                let strategy = create_python_component(py, module_name, "ModuleStrategy");
                trader.add_python_strategy_instance(&strategy).unwrap();
            }

            let strategy = create_python_component(py, module_name, "ModuleStrategy");
            strategy
                .bind(py)
                .extract::<PyRefMut<PyStrategy>>()
                .unwrap()
                .set_strategy_id(StrategyId::from("ModuleStrategy-001"))
                .unwrap();
            trader.add_python_strategy_instance(&strategy).unwrap();

            if remove_first {
                trader
                    .remove_strategy(&StrategyId::from("ModuleStrategy-000"))
                    .unwrap();
            }

            let strategy = create_python_component(py, module_name, "ModuleStrategy");
            let strategy_id = trader.add_python_strategy_instance(&strategy).unwrap();

            assert_eq!(strategy_id, StrategyId::from("ModuleStrategy-002"));
            assert_eq!(
                trader.strategy_ids(),
                vec![StrategyId::from("ModuleStrategy-001"), strategy_id]
            );
        });
    }

    #[cfg(feature = "python")]
    #[rstest]
    fn test_colliding_python_registration_leaves_the_live_component_registered() {
        Python::initialize();

        let module_name = "test_trader_colliding_components";
        let strategy_id = StrategyId::from("Colliding-001");
        let actor_id = ActorId::from("Colliding-001");
        let component_id = ComponentId::from(strategy_id);

        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        Python::attach(|py| {
            install_python_component_module(py, module_name);

            let py_strategy = create_python_component(py, module_name, "ModuleStrategy");
            py_strategy
                .bind(py)
                .extract::<PyRefMut<PyStrategy>>()
                .unwrap()
                .set_strategy_id(strategy_id)
                .unwrap();

            trader
                .commit_python_strategy_instance(&py_strategy)
                .unwrap();

            // Positive control: without these the checks after the failed attempt would be vacuous
            assert!(get_component(&component_id.inner()).is_some());
            assert!(actor_exists(&component_id.inner()));
            assert!(
                get_python_wrapper(component_id)
                    .unwrap()
                    .bind(py)
                    .is(py_strategy.bind(py))
            );

            let py_actor = create_python_component(py, module_name, "ModuleActor");
            py_actor
                .bind(py)
                .extract::<PyRefMut<PyDataActor>>()
                .unwrap()
                .set_actor_id(actor_id)
                .unwrap();

            let error = trader
                .add_python_actor_instance(&py_actor, actor_id)
                .expect_err("an actor colliding with a live strategy must not register");
            assert!(error.to_string().contains("already registered"));

            // The strategy keeps every registration its own attempt created
            assert!(try_get_actor_unchecked::<PyStrategyInner>(&component_id.inner()).is_some());
            assert!(get_component(&component_id.inner()).is_some());
            assert!(actor_exists(&component_id.inner()));
            assert!(
                get_python_wrapper(component_id)
                    .expect("the strategy must still hold its wrapper")
                    .bind(py)
                    .is(py_strategy.bind(py))
            );
            assert_eq!(trader.strategy_ids(), vec![strategy_id]);
            assert!(trader.actor_ids().is_empty());
            assert_eq!(trader.get_component_clocks().len(), 1);
        });
    }

    #[cfg(feature = "python")]
    #[rstest]
    fn test_failed_python_actor_registration_rolls_back_only_its_own_state() {
        Python::initialize();

        let module_name = "test_trader_rollback_components";
        let registered_id = ActorId::from("Rollback-Registered");
        let attempted_id = ActorId::from("Rollback-Attempted");
        let registered_component_id = ComponentId::from(registered_id);
        let attempted_component_id = ComponentId::from(attempted_id);

        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        Python::attach(|py| {
            install_python_component_module(py, module_name);

            let py_actor = create_python_component(py, module_name, "ModuleActor");
            py_actor
                .bind(py)
                .extract::<PyRefMut<PyDataActor>>()
                .unwrap()
                .set_actor_id(registered_id)
                .unwrap();

            trader
                .add_python_actor_instance(&py_actor, registered_id)
                .unwrap();

            // The same instance cannot register twice, so this attempt fails after it has already
            // created a component clock
            let error = trader
                .add_python_actor_instance(&py_actor, attempted_id)
                .expect_err("registering an already registered actor must fail");
            assert!(error.to_string().contains("already registered"));

            assert!(get_component(&attempted_component_id.inner()).is_none());
            assert!(!actor_exists(&attempted_component_id.inner()));
            assert!(get_python_wrapper(attempted_component_id).is_none());
            assert_eq!(trader.get_component_clocks().len(), 1);

            assert!(get_component(&registered_component_id.inner()).is_some());
            assert!(actor_exists(&registered_component_id.inner()));
            assert!(
                get_python_wrapper(registered_component_id)
                    .expect("the registered actor must still hold its wrapper")
                    .bind(py)
                    .is(py_actor.bind(py))
            );
            assert_eq!(trader.actor_ids(), vec![registered_id]);
        });
    }

    #[cfg(feature = "python")]
    #[rstest]
    fn test_failed_exec_algorithm_registration_leaves_the_id_reusable() {
        use nautilus_trading::python::algorithm::PyExecutionAlgorithm;

        Python::initialize();

        let exec_algorithm_id = ExecAlgorithmId::from("Rollback-Algo");
        let component_id = ComponentId::from(exec_algorithm_id);

        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let trader_id = TraderId::test_default();

        let mut trader = Trader::new(
            trader_id,
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache.clone(),
            portfolio.clone(),
        );

        Python::attach(|py| {
            let config = py
                .eval(
                    c_str!("type('_Cfg', (), {'exec_algorithm_id': 'Rollback-Algo'})()"),
                    None,
                    None,
                )
                .unwrap();
            let wrapper = py
                .get_type::<PyExecutionAlgorithm>()
                .as_any()
                .call1((config.clone(),))
                .unwrap();
            let mut algorithm = wrapper
                .extract::<PyRefMut<PyExecutionAlgorithm>>()
                .unwrap()
                .clone();

            // An already registered algorithm fails `register`, which the trader only reaches after
            // it has created the component clock
            let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
            algorithm
                .register(trader_id, clock, cache, portfolio)
                .unwrap();

            let error = trader
                .add_py_execution_algorithm_instance(algorithm)
                .expect_err("registering an already registered algorithm must fail");
            assert!(error.to_string().contains("already registered"));

            // A stranded clock would make the guard reject every later retry of this ID
            assert!(trader.get_component_clocks().is_empty());
            assert!(trader.exec_algorithm_ids().is_empty());
            assert!(get_python_wrapper(component_id).is_none());

            let fresh_wrapper = py
                .get_type::<PyExecutionAlgorithm>()
                .as_any()
                .call1((config,))
                .unwrap();
            let fresh = fresh_wrapper
                .extract::<PyRefMut<PyExecutionAlgorithm>>()
                .unwrap()
                .clone();

            trader
                .add_py_execution_algorithm_instance(fresh)
                .expect("a failed attempt must not dead-end the component ID");
            assert_eq!(trader.exec_algorithm_ids(), vec![exec_algorithm_id]);
            assert!(get_python_wrapper(component_id).is_some());

            // Retire everything so the thread-local registries stay isolated between tests
            let _ = trader.dispose_components();
            assert!(get_python_wrapper(component_id).is_none());
            assert!(trader.get_component_clocks().is_empty());
        });
    }

    #[cfg(feature = "python")]
    #[rstest]
    fn test_failed_direct_py_exec_algorithm_registration_does_not_publish_ready() {
        use nautilus_trading::python::algorithm::PyExecutionAlgorithm;

        Python::initialize();

        let exec_algorithm_id = ExecAlgorithmId::from("PhantomReady-Algo");
        let component_id = ComponentId::from(exec_algorithm_id);
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let trader_id = TraderId::test_default();

        let mut trader = Trader::new(
            trader_id,
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let observed = Rc::new(RefCell::new(Vec::new()));
        let observed_cb = observed.clone();
        msgbus::subscribe_any(
            MessagingSwitchboard::component_state_changed_pattern(Some(component_id)),
            ShareableMessageHandler::from_typed(move |event: &ComponentStateChanged| {
                observed_cb.borrow_mut().push(event.state);
            }),
            None,
        );

        Python::attach(|py| {
            let config = py
                .eval(
                    c_str!("type('_Cfg', (), {'exec_algorithm_id': 'PhantomReady-Algo'})()"),
                    None,
                    None,
                )
                .unwrap();

            let algorithm = {
                let wrapper = py
                    .get_type::<PyExecutionAlgorithm>()
                    .as_any()
                    .call1((config,))
                    .unwrap();
                wrapper
                    .extract::<PyRefMut<PyExecutionAlgorithm>>()
                    .unwrap()
                    .clone()
            };

            // Dropping `wrapper` collects the weak Python wrapper, so `register_in_global_registries`
            // fails after `register_without_initialize`
            let error = trader
                .add_py_execution_algorithm_instance(algorithm)
                .expect_err("registration without a live Python wrapper must fail");
            assert!(
                error.to_string().contains("wrapper") || error.to_string().contains("collected"),
                "{error:#}"
            );
        });

        assert!(observed.borrow().is_empty());
        assert!(trader.exec_algorithm_ids().is_empty());
        assert!(trader.get_component_clocks().is_empty());
    }

    #[rstest]
    fn test_retirement_removes_component_subscriptions() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let actor_id = ActorId::from("Subscribing-Actor");
        trader
            .add_actor(TestDataActor::new(DataActorConfig {
                actor_id: Some(actor_id),
                ..Default::default()
            }))
            .unwrap();

        trader.start_actor(&actor_id).unwrap();

        let instrument_id = InstrumentId::from("AUD/USD.SIM");
        let data_type = DataType::new(stringify!(TestRetirementData), None, None);
        let deltas_topic = get_book_deltas_topic(instrument_id);
        let depth_topic = get_book_depth_topic(instrument_id);
        let data_topic = get_custom_topic(&data_type);

        {
            let mut actor = get_actor_unchecked::<TestDataActor>(&actor_id.inner());
            actor.subscribe_data(data_type, None, None);
            actor.subscribe_book_deltas(instrument_id, BookType::L3_MBO, None, None, false, None);
            actor.subscribe_book_depth(instrument_id, BookType::L2_MBP, None, None, false, None);
        }

        // Positive control: without these the checks after retirement would be vacuous
        assert_eq!(msgbus::subscriptions_count_any(data_topic).unwrap(), 1);
        assert_eq!(msgbus::subscriber_count_deltas(deltas_topic), 1);
        assert_eq!(msgbus::subscriber_count_depth(depth_topic), 1);

        trader.remove_actor(&actor_id).unwrap();

        // Retirement must leave no handler behind for any of the component's subscription kinds
        assert_eq!(msgbus::subscriptions_count_any(data_topic).unwrap(), 0);
        assert_eq!(msgbus::subscriber_count_deltas(deltas_topic), 0);
        assert_eq!(msgbus::subscriber_count_depth(depth_topic), 0);
    }

    #[rstest]
    fn test_retirement_releases_bar_aggregator_after_final_subscriber() {
        let (msgbus, cache, portfolio, data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        set_message_bus(msgbus);
        replace_data_cmd_sender(Arc::new(SyncDataCommandSender));
        DataEngine::register_msgbus_handlers(&data_engine);

        let instrument = audusd_sim();
        cache
            .borrow_mut()
            .add_instrument(InstrumentAny::CurrencyPair(instrument))
            .unwrap();

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let first_id = ActorId::from("Bar-Subscriber-001");
        let second_id = ActorId::from("Bar-Subscriber-002");
        for actor_id in [first_id, second_id] {
            trader
                .add_actor(TestDataActor::new(DataActorConfig {
                    actor_id: Some(actor_id),
                    ..Default::default()
                }))
                .unwrap();

            trader.start_actor(&actor_id).unwrap();
        }

        let bar_type = BarType::from("AUD/USD.SIM-1-MINUTE-LAST-INTERNAL");
        get_actor_unchecked::<TestDataActor>(&first_id.inner())
            .subscribe_bars(bar_type, None, None);
        get_actor_unchecked::<TestDataActor>(&second_id.inner())
            .subscribe_bars(bar_type, None, None);
        drain_data_cmd_queue();
        assert!(data_engine.borrow().subscribed_bars().contains(&bar_type));

        let topic = get_bars_topic(bar_type);
        assert_eq!(msgbus::exact_subscriber_count_bars(topic), 2);

        let bar = Bar {
            bar_type,
            ..stub_bar()
        };

        trader.remove_actor(&first_id).unwrap();
        drain_data_cmd_queue();
        assert!(data_engine.borrow().subscribed_bars().contains(&bar_type));

        assert_eq!(msgbus::exact_subscriber_count_bars(topic), 1);
        msgbus::publish_bar(topic, &bar);
        assert_eq!(
            get_actor_unchecked::<TestDataActor>(&second_id.inner()).bars_received,
            1
        );
        assert!(!actor_exists(&first_id.inner()));
        assert!(get_component(&first_id.inner()).is_none());

        trader.remove_actor(&second_id).unwrap();
        drain_data_cmd_queue();
        assert!(!data_engine.borrow().subscribed_bars().contains(&bar_type));
        assert_eq!(msgbus::exact_subscriber_count_bars(topic), 0);
        assert!(!actor_exists(&second_id.inner()));
        assert!(get_component(&second_id.inner()).is_none());
        assert!(trader.get_component_clocks().is_empty());
    }

    #[rstest]
    fn test_failed_bulk_disposal_keeps_bookkeeping_consistent() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let retired_id = ActorId::from("Bulk-Retired-Actor");
        let failing_id = ActorId::from("Bulk-Failing-Actor");
        trader
            .add_actor(TestDataActor::new(DataActorConfig {
                actor_id: Some(retired_id),
                ..Default::default()
            }))
            .unwrap();

        let mut failing = TestDataActor::new(DataActorConfig {
            actor_id: Some(failing_id),
            ..Default::default()
        });

        failing.fail_dispose = true;
        trader.add_actor(failing).unwrap();

        let error = trader.clear_actors().unwrap_err();

        assert_eq!(error.to_string(), "test actor dispose failure");
        assert_eq!(trader.actor_ids(), vec![failing_id]);
        assert_eq!(trader.get_component_clocks().len(), 1);
        assert!(get_component(&retired_id.inner()).is_none());
        assert!(!actor_exists(&retired_id.inner()));
        assert!(get_component(&failing_id.inner()).is_some());
        assert!(actor_exists(&failing_id.inner()));
    }

    #[rstest]
    fn test_subscription_handler_tolerates_deregistered_actor() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let actor_id = ActorId::from("Snapshotted-Actor");
        trader
            .add_actor(TestDataActor::new(DataActorConfig {
                actor_id: Some(actor_id),
                ..Default::default()
            }))
            .unwrap();

        trader.start_actor(&actor_id).unwrap();

        let bar = stub_bar();
        let topic = get_bars_topic(bar.bar_type.standard());
        get_actor_unchecked::<TestDataActor>(&actor_id.inner()).subscribe_bars(
            bar.bar_type,
            None,
            None,
        );

        msgbus::publish_bar(topic, &bar);
        assert_eq!(
            get_actor_unchecked::<TestDataActor>(&actor_id.inner()).bars_received,
            1,
        );

        // Mirrors the dispatch window where a handler snapshotted for publication outlives
        // deregistration, which no unsubscribe can close
        deregister_actor(&actor_id.inner());

        // The delivery asserted above proves the handler is installed, and deregistering the
        // actor does not touch the message bus, so it is still installed here. The assertion is
        // that this does not panic resolving the actor which is now gone.
        msgbus::publish_bar(topic, &bar);
    }

    /// One trader operation applied by the retirement property test.
    #[derive(Clone, Copy, Debug)]
    enum TraderOp {
        AddActor(u8),
        RemoveActor(u8),
        ClearActors,
        AddStrategy(u8),
        RemoveStrategy(u8),
        ClearStrategies,
        AddExecutionAlgorithm(u8),
        ClearExecutionAlgorithms,
        DisposeComponents,
    }

    fn prop_actor_id(slot: u8) -> ActorId {
        ActorId::from(format!("PropActor-{slot}").as_str())
    }

    fn prop_strategy_id(slot: u8) -> StrategyId {
        StrategyId::from(format!("PropStrategy-{slot:03}").as_str())
    }

    fn prop_exec_algorithm_id(slot: u8) -> ExecAlgorithmId {
        ExecAlgorithmId::from(format!("PropExecAlgo-{slot}").as_str())
    }

    fn apply_trader_op(trader: &mut Trader, op: TraderOp) {
        // Every operation may legitimately fail (duplicate add, removing an absent component),
        // so the property is about the resulting state rather than the return value.
        match op {
            TraderOp::AddActor(slot) => {
                let _ = trader.add_actor(TestDataActor::new(DataActorConfig {
                    actor_id: Some(prop_actor_id(slot)),
                    ..Default::default()
                }));
            }
            TraderOp::RemoveActor(slot) => {
                let _ = trader.remove_actor(&prop_actor_id(slot));
            }
            TraderOp::ClearActors => {
                let _ = trader.clear_actors();
            }
            TraderOp::AddStrategy(slot) => {
                let _ = trader.add_strategy(TestStrategy::new(StrategyConfig {
                    strategy_id: Some(prop_strategy_id(slot)),
                    ..Default::default()
                }));
            }
            TraderOp::RemoveStrategy(slot) => {
                let _ = trader.remove_strategy(&prop_strategy_id(slot));
            }
            TraderOp::ClearStrategies => {
                let _ = trader.clear_strategies();
            }
            TraderOp::AddExecutionAlgorithm(slot) => {
                let _ = trader.add_exec_algorithm(TestExecutionAlgorithm::new(
                    ExecutionAlgorithmConfig {
                        exec_algorithm_id: Some(prop_exec_algorithm_id(slot)),
                        ..Default::default()
                    },
                ));
            }
            TraderOp::ClearExecutionAlgorithms => {
                let _ = trader.clear_exec_algorithms();
            }
            TraderOp::DisposeComponents => {
                let _ = trader.dispose_components();
            }
        }
    }

    /// Asserts the trader's bookkeeping agrees with the global registries.
    ///
    /// Tracked components must resolve in both registries, untracked slots must be absent from
    /// both, and every tracked component must still own exactly one clock.
    fn assert_registry_consistency(trader: &Trader, slots: &[u8]) {
        for &slot in slots {
            let actor_id = prop_actor_id(slot);
            let tracked = trader.actor_ids().contains(&actor_id);
            assert_eq!(
                get_component(&actor_id.inner()).is_some(),
                tracked,
                "actor {actor_id} component registry entry must match trader tracking",
            );
            assert_eq!(
                actor_exists(&actor_id.inner()),
                tracked,
                "actor {actor_id} actor registry entry must match trader tracking",
            );

            let strategy_id = prop_strategy_id(slot);
            let tracked = trader.strategy_ids().contains(&strategy_id);
            assert_eq!(
                get_component(&strategy_id.inner()).is_some(),
                tracked,
                "strategy {strategy_id} component registry entry must match trader tracking",
            );
            assert_eq!(
                actor_exists(&strategy_id.inner()),
                tracked,
                "strategy {strategy_id} actor registry entry must match trader tracking",
            );

            let exec_algorithm_id = prop_exec_algorithm_id(slot);
            let tracked = trader.exec_algorithm_ids().contains(&exec_algorithm_id);
            assert_eq!(
                get_component(&exec_algorithm_id.inner()).is_some(),
                tracked,
                "exec algorithm {exec_algorithm_id} component entry must match trader tracking",
            );
            assert_eq!(
                actor_exists(&exec_algorithm_id.inner()),
                tracked,
                "exec algorithm {exec_algorithm_id} actor entry must match trader tracking",
            );
        }

        assert_eq!(
            trader.get_component_clocks().len(),
            trader.component_count(),
            "every tracked component owns exactly one clock",
        );
    }

    // Anonymous so proptest's `Strategy` does not collide with the trading `Strategy` trait
    use proptest::strategy::Strategy as _;

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(64))]

        /// Whatever order add, remove, clear, and dispose arrive in, the trader's bookkeeping
        /// never disagrees with the global registries, and nothing it stopped tracking is left
        /// behind in them.
        #[rstest]
        fn prop_trader_bookkeeping_matches_registries(
            ops in proptest::collection::vec(
                proptest::prop_oneof![
                    (0_u8..3).prop_map(TraderOp::AddActor),
                    (0_u8..3).prop_map(TraderOp::RemoveActor),
                    proptest::prelude::Just(TraderOp::ClearActors),
                    (0_u8..3).prop_map(TraderOp::AddStrategy),
                    (0_u8..3).prop_map(TraderOp::RemoveStrategy),
                    proptest::prelude::Just(TraderOp::ClearStrategies),
                    (0_u8..3).prop_map(TraderOp::AddExecutionAlgorithm),
                    proptest::prelude::Just(TraderOp::ClearExecutionAlgorithms),
                    proptest::prelude::Just(TraderOp::DisposeComponents),
                ],
                1..12_usize,
            ),
        ) {
            let slots: Vec<u8> = (0_u8..3).collect();

            // Reset up front: a case which fails mid-way never reaches its teardown, and stale
            // registry entries would otherwise corrupt every later shrink iteration
            for &slot in &slots {
                deregister_component(&prop_actor_id(slot).inner());
                deregister_actor(&prop_actor_id(slot).inner());
                deregister_component(&prop_strategy_id(slot).inner());
                deregister_actor(&prop_strategy_id(slot).inner());
                deregister_component(&prop_exec_algorithm_id(slot).inner());
                deregister_actor(&prop_exec_algorithm_id(slot).inner());
            }

            let (
                _msgbus,
                cache,
                portfolio,
                _data_engine,
                _risk_engine,
                _exec_engine,
                clock_factory,
            ) = create_trader_components();
            let mut trader = Trader::new(
                TraderId::test_default(),
                UUID4::new(),
                Environment::Backtest,
                clock_factory,
                cache,
                portfolio,
            );

            for op in ops {
                apply_trader_op(&mut trader, op);
                assert_registry_consistency(&trader, &slots);
            }

            // Retire everything so the thread-local registries stay isolated between cases,
            // then prove retirement left nothing behind
            let _ = trader.dispose_components();
            assert_registry_consistency(&trader, &slots);
            assert_eq!(trader.component_count(), 0);
            assert!(trader.get_component_clocks().is_empty());
        }
    }

    #[derive(Debug)]
    struct ComponentStateObserverActor {
        core: DataActorCore,
        target: Option<ComponentId>,
        events: Rc<RefCell<Vec<ComponentStateChanged>>>,
        stop_on_state: Option<ComponentState>,
    }

    nautilus_actor!(ComponentStateObserverActor);

    impl DataActor for ComponentStateObserverActor {
        fn on_start(&mut self) -> anyhow::Result<()> {
            self.subscribe_component_state(self.target, None);
            Ok(())
        }

        fn on_component_state(&mut self, event: &ComponentStateChanged) -> anyhow::Result<()> {
            self.events.borrow_mut().push(event.clone());

            if self.stop_on_state == Some(event.state) {
                let _ = stop_component(&event.component_id);
            }

            Ok(())
        }
    }

    #[expect(clippy::struct_excessive_bools)]
    #[derive(Debug)]
    struct TransitionProbeStrategy {
        core: StrategyCore,
        fail_start: bool,
        fail_stop: bool,
        fail_resume: bool,
        fail_dispose: bool,
        stop_in_start: bool,
        stop_in_resume: bool,
    }

    nautilus_strategy!(TransitionProbeStrategy);

    impl DataActor for TransitionProbeStrategy {
        fn on_start(&mut self) -> anyhow::Result<()> {
            if self.stop_in_start {
                Component::stop(self)?;
            }

            if self.fail_start {
                anyhow::bail!("on_start failed");
            }

            Ok(())
        }

        fn on_stop(&mut self) -> anyhow::Result<()> {
            if self.fail_stop {
                anyhow::bail!("on_stop failed");
            }

            Ok(())
        }

        fn on_resume(&mut self) -> anyhow::Result<()> {
            if self.stop_in_resume {
                Component::stop(self)?;
            }

            if self.fail_resume {
                anyhow::bail!("on_resume failed");
            }

            Ok(())
        }

        fn on_dispose(&mut self) -> anyhow::Result<()> {
            if self.fail_dispose {
                anyhow::bail!("on_dispose failed");
            }

            Ok(())
        }
    }

    #[rstest]
    fn test_trader_and_rust_strategy_component_state_lifecycle_events() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let trader_id = TraderId::test_default();

        let mut trader = Trader::new(
            trader_id,
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let all_events: Rc<RefCell<Vec<ComponentStateChanged>>> = Rc::new(RefCell::new(Vec::new()));
        let sink = all_events.clone();
        msgbus::subscribe_any(
            MessagingSwitchboard::component_state_changed_pattern(None),
            ShareableMessageHandler::from_typed(move |event: &ComponentStateChanged| {
                sink.borrow_mut().push(event.clone());
            }),
            None,
        );

        let strategy_id = StrategyId::from("ProbeStrat-001");

        let strategy = TransitionProbeStrategy {
            core: StrategyCore::new(StrategyConfig {
                strategy_id: Some(strategy_id),
                ..Default::default()
            }),
            fail_start: false,
            fail_stop: false,
            fail_resume: false,
            fail_dispose: false,
            stop_in_start: false,
            stop_in_resume: false,
        };

        let observer_events: Rc<RefCell<Vec<ComponentStateChanged>>> =
            Rc::new(RefCell::new(Vec::new()));

        let observer = ComponentStateObserverActor {
            core: DataActorCore::new(DataActorConfig {
                actor_id: Some(ActorId::from("StateObserver-001")),
                ..Default::default()
            }),
            target: Some(ComponentId::from(strategy_id)),
            events: observer_events.clone(),
            stop_on_state: None,
        };

        let _queued = QueuedCallbackScope::enter();
        trader.initialize().unwrap();
        trader.add_actor(observer).unwrap();
        trader.add_strategy(strategy).unwrap();
        trader.start().unwrap();
        drain_callbacks(64).unwrap();

        // Invalid transition while Running must fail without emitting
        assert!(
            start_component(&strategy_id.inner()).is_err(),
            "starting a running strategy must fail"
        );

        trader.stop_strategy(&strategy_id).unwrap();
        drain_callbacks(64).unwrap();

        let entry = ActorEntry::<TransitionProbeStrategy>::find(&strategy_id.inner()).unwrap();
        entry.step(|strategy| strategy.resume()).unwrap().unwrap();
        drain_callbacks(64).unwrap();

        trader.stop().unwrap();
        trader.reset().unwrap();
        trader.dispose().unwrap();
        drain_callbacks(64).unwrap();

        let trader_component_id = Ustr::from(&format!("Trader-{trader_id}"));
        let trader_states: Vec<ComponentState> = all_events
            .borrow()
            .iter()
            .filter(|e| e.component_id == trader_component_id)
            .map(|e| {
                assert_eq!(e.trader_id, trader_id);
                assert_eq!(e.component_type, Ustr::from("Trader"));
                assert_eq!(e.ts_event, e.ts_init);
                e.state
            })
            .collect();

        assert_eq!(
            trader_states,
            vec![
                ComponentState::Ready,
                ComponentState::Starting,
                ComponentState::Running,
                ComponentState::Stopping,
                ComponentState::Stopped,
                ComponentState::Resetting,
                ComponentState::Ready,
                ComponentState::Disposing,
                ComponentState::Disposed,
            ]
        );

        let strategy_states: Vec<ComponentState> = all_events
            .borrow()
            .iter()
            .filter(|e| e.component_id == strategy_id.inner())
            .map(|e| {
                assert_eq!(e.trader_id, trader_id);
                assert_eq!(e.component_type, Ustr::from("TransitionProbeStrategy"));
                e.state
            })
            .collect();

        assert_eq!(
            strategy_states,
            vec![
                ComponentState::Ready,
                ComponentState::Starting,
                ComponentState::Running,
                ComponentState::Stopping,
                ComponentState::Stopped,
                ComponentState::Resuming,
                ComponentState::Running,
                ComponentState::Stopping,
                ComponentState::Stopped,
                ComponentState::Resetting,
                ComponentState::Ready,
                ComponentState::Disposing,
                ComponentState::Disposed,
            ]
        );

        // The observer subscribed during on_start, so it saw strategy start, stop, and resume
        // while the observer itself was running.
        let observed_states: Vec<ComponentState> =
            observer_events.borrow().iter().map(|e| e.state).collect();
        assert_eq!(
            observed_states,
            vec![
                ComponentState::Starting,
                ComponentState::Running,
                ComponentState::Stopping,
                ComponentState::Stopped,
                ComponentState::Resuming,
                ComponentState::Running,
            ]
        );
    }

    #[rstest]
    #[case::fail_start(true, false, vec![ComponentState::Ready, ComponentState::Starting])]
    #[case::stop_during_start(
        false,
        true,
        vec![
            ComponentState::Ready,
            ComponentState::Starting,
            ComponentState::Stopping,
            ComponentState::Stopped,
        ]
    )]
    fn test_rust_strategy_start_failure_and_reentrant_stop_emit_no_false_running(
        #[case] fail_start: bool,
        #[case] stop_in_start: bool,
        #[case] expected_states: Vec<ComponentState>,
    ) {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let strategy_id = StrategyId::from("FailStartStrat-001");
        let events: Rc<RefCell<Vec<ComponentStateChanged>>> = Rc::new(RefCell::new(Vec::new()));
        let sink = events.clone();
        msgbus::subscribe_any(
            MessagingSwitchboard::component_state_changed_pattern(Some(ComponentId::from(
                strategy_id,
            ))),
            ShareableMessageHandler::from_typed(move |event: &ComponentStateChanged| {
                sink.borrow_mut().push(event.clone());
            }),
            None,
        );

        let strategy = TransitionProbeStrategy {
            core: StrategyCore::new(StrategyConfig {
                strategy_id: Some(strategy_id),
                ..Default::default()
            }),
            fail_start,
            fail_stop: false,
            fail_resume: false,
            fail_dispose: false,
            stop_in_start,
            stop_in_resume: false,
        };

        trader.add_strategy(strategy).unwrap();

        let err = trader.start_strategy(&strategy_id).unwrap_err();
        assert!(!err.to_string().is_empty());

        let states: Vec<ComponentState> = events.borrow().iter().map(|e| e.state).collect();
        assert_eq!(states, expected_states);

        let _ = trader.dispose_components();
    }

    #[rstest]
    fn test_rust_strategy_resume_and_dispose_failures_and_observer_triggered_stop() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();

        let mut trader = Trader::new(
            TraderId::test_default(),
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        );

        let strategy_id = StrategyId::from("ResumeFailStrat-001");
        let events: Rc<RefCell<Vec<ComponentStateChanged>>> = Rc::new(RefCell::new(Vec::new()));
        let sink = events.clone();
        msgbus::subscribe_any(
            MessagingSwitchboard::component_state_changed_pattern(Some(ComponentId::from(
                strategy_id,
            ))),
            ShareableMessageHandler::from_typed(move |event: &ComponentStateChanged| {
                sink.borrow_mut().push(event.clone());
            }),
            None,
        );

        let observer_events: Rc<RefCell<Vec<ComponentStateChanged>>> =
            Rc::new(RefCell::new(Vec::new()));

        let observer = ComponentStateObserverActor {
            core: DataActorCore::new(DataActorConfig {
                actor_id: Some(ActorId::from("StopOnRunningObserver-001")),
                ..Default::default()
            }),
            target: Some(ComponentId::from(strategy_id)),
            events: observer_events,
            stop_on_state: Some(ComponentState::Running),
        };

        let strategy = TransitionProbeStrategy {
            core: StrategyCore::new(StrategyConfig {
                strategy_id: Some(strategy_id),
                ..Default::default()
            }),
            fail_start: false,
            fail_stop: false,
            fail_resume: false,
            fail_dispose: true,
            stop_in_start: false,
            stop_in_resume: true,
        };

        let _queued = QueuedCallbackScope::enter();
        trader.add_actor(observer).unwrap();
        trader.add_strategy(strategy).unwrap();
        trader
            .start_actor(&ActorId::from("StopOnRunningObserver-001"))
            .unwrap();
        trader.start_strategy(&strategy_id).unwrap();
        // Observer reacts to Running by stopping the strategy at the callback drain boundary
        drain_callbacks(64).unwrap();
        assert_eq!(
            component_state(&strategy_id.inner()).unwrap(),
            ComponentState::Stopped
        );

        // Resume triggers self.stop() inside on_resume -> Stopping -> Stopped, then ResumeCompleted fails
        let entry = ActorEntry::<TransitionProbeStrategy>::find(&strategy_id.inner()).unwrap();
        let resume_err = entry
            .step(|strategy| strategy.resume())
            .unwrap()
            .unwrap_err();
        assert!(
            resume_err
                .to_string()
                .contains("STOPPED -> RESUME_COMPLETED")
        );

        // Failing dispose transitions Disposing -> Faulting -> Faulted
        let dispose_err = dispose_component(&strategy_id.inner()).unwrap_err();
        assert!(dispose_err.to_string().contains("on_dispose failed"));
        drain_callbacks(64).unwrap();

        let states: Vec<ComponentState> = events.borrow().iter().map(|e| e.state).collect();
        assert_eq!(
            states,
            vec![
                ComponentState::Ready,
                ComponentState::Starting,
                ComponentState::Running,
                ComponentState::Stopping,
                ComponentState::Stopped,
                ComponentState::Resuming,
                ComponentState::Stopping,
                ComponentState::Stopped,
                ComponentState::Disposing,
                ComponentState::Faulting,
                ComponentState::Faulted,
            ]
        );

        let _ = trader.dispose_components();
    }

    #[cfg(feature = "python")]
    #[rstest]
    fn test_python_strategy_and_observer_component_state_events_in_trader() {
        use std::ffi::CString;

        Python::initialize();

        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let trader_id = TraderId::test_default();

        let mut trader = Trader::new(
            trader_id,
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache.clone(),
            portfolio.clone(),
        );

        let raw_events: Rc<RefCell<Vec<ComponentStateChanged>>> = Rc::new(RefCell::new(Vec::new()));
        let sink = raw_events.clone();
        msgbus::subscribe_any(
            MessagingSwitchboard::component_state_changed_pattern(None),
            ShareableMessageHandler::from_typed(move |event: &ComponentStateChanged| {
                sink.borrow_mut().push(event.clone());
            }),
            None,
        );

        Python::attach(|py| {
            let code = CString::new(
                r#"
class LifecycleProbeStrategy:
    def __init__(self, core, fail_start=False, stop_in_start=False, stop_in_resume=False, fail_dispose=False):
        self._core = core
        self.fail_start = fail_start
        self.stop_in_start = stop_in_start
        self.stop_in_resume = stop_in_resume
        self.fail_dispose = fail_dispose

    def on_start(self):
        if self.stop_in_start:
            self._core.stop()
        if self.fail_start:
            raise RuntimeError("python on_start failed")

    def on_stop(self):
        pass

    def on_resume(self):
        if self.stop_in_resume:
            self._core.stop()

    def on_reset(self):
        pass

    def on_dispose(self):
        if self.fail_dispose:
            raise RuntimeError("python on_dispose failed")

class PyStateObserver:
    def __init__(self, core, target_id):
        self._core = core
        self.target_id = target_id
        self.observed = []

    def on_start(self):
        self._core.subscribe_component_state(self.target_id)

    def on_stop(self):
        pass

    def on_dispose(self):
        pass

    def on_component_state(self, event):
        self.observed.append((str(event.component_id), event.component_type, event.state))
"#,
            )
            .unwrap();
            let module = PyModule::from_code(
                py,
                code.as_c_str(),
                c"py_component_state_test.py",
                c"py_component_state_test",
            )
            .unwrap();

            let normal_id = StrategyId::from("PyNormalStrat-001");

            let normal_core = PyStrategy::new(Some(StrategyConfig {
                strategy_id: Some(normal_id),
                ..Default::default()
            }));

            let normal_core_py = Py::new(py, normal_core).unwrap();
            let normal_py = module
                .getattr("LifecycleProbeStrategy")
                .unwrap()
                .call1((normal_core_py.clone_ref(py), false, false, true, true))
                .unwrap();
            let normal_clock = trader.create_component_clock(ComponentId::from(normal_id));

            {
                let mut normal_core = normal_core_py.borrow_mut(py);
                normal_core.set_python_instance(&normal_py).unwrap();
                normal_core
                    .register(trader_id, normal_clock, cache.clone(), portfolio.clone())
                    .unwrap();
                normal_core.register_in_global_registries().unwrap();
            }

            let stop_in_start_id = StrategyId::from("PyStopInStart-002");

            let stop_in_start_core = PyStrategy::new(Some(StrategyConfig {
                strategy_id: Some(stop_in_start_id),
                ..Default::default()
            }));

            let stop_in_start_core_py = Py::new(py, stop_in_start_core).unwrap();
            let stop_in_start_py = module
                .getattr("LifecycleProbeStrategy")
                .unwrap()
                .call1((
                    stop_in_start_core_py.clone_ref(py),
                    false,
                    true,
                    false,
                    false,
                ))
                .unwrap();
            let stop_in_start_clock =
                trader.create_component_clock(ComponentId::from(stop_in_start_id));

            {
                let mut stop_in_start_core = stop_in_start_core_py.borrow_mut(py);
                stop_in_start_core
                    .set_python_instance(&stop_in_start_py)
                    .unwrap();
                stop_in_start_core
                    .register(
                        trader_id,
                        stop_in_start_clock,
                        cache.clone(),
                        portfolio.clone(),
                    )
                    .unwrap();
                stop_in_start_core.register_in_global_registries().unwrap();
            }

            let fail_start_id = StrategyId::from("PyFailStart-003");

            let fail_start_core = PyStrategy::new(Some(StrategyConfig {
                strategy_id: Some(fail_start_id),
                ..Default::default()
            }));

            let fail_start_core_py = Py::new(py, fail_start_core).unwrap();
            let fail_start_py = module
                .getattr("LifecycleProbeStrategy")
                .unwrap()
                .call1((fail_start_core_py.clone_ref(py), true, false, false, false))
                .unwrap();
            let fail_start_clock = trader.create_component_clock(ComponentId::from(fail_start_id));

            {
                let mut fail_start_core = fail_start_core_py.borrow_mut(py);
                fail_start_core.set_python_instance(&fail_start_py).unwrap();
                fail_start_core
                    .register(
                        trader_id,
                        fail_start_clock,
                        cache.clone(),
                        portfolio.clone(),
                    )
                    .unwrap();
                fail_start_core.register_in_global_registries().unwrap();
            }

            let observer_id = ActorId::from("PyObserver-001");

            let observer_core = PyDataActor::new(Some(DataActorConfig {
                actor_id: Some(observer_id),
                ..Default::default()
            }));

            let observer_core_py = Py::new(py, observer_core).unwrap();
            let observer_py = module
                .getattr("PyStateObserver")
                .unwrap()
                .call1((observer_core_py.clone_ref(py), normal_id))
                .unwrap();
            let observer_clock = trader.create_component_clock(ComponentId::from(observer_id));

            {
                let mut observer_core = observer_core_py.borrow_mut(py);
                observer_core.set_python_instance(&observer_py).unwrap();
                observer_core
                    .register(trader_id, observer_clock, cache.clone())
                    .unwrap();
                observer_core.register_in_global_registries().unwrap();
            }

            let _queued = QueuedCallbackScope::enter();
            trader
                .add_actor_id_for_lifecycle::<PyDataActorInner>(observer_id)
                .unwrap();
            trader
                .add_strategy_id_with_subscriptions::<PyStrategyInner>(normal_id)
                .unwrap();
            trader
                .add_strategy_id_with_subscriptions::<PyStrategyInner>(stop_in_start_id)
                .unwrap();
            trader
                .add_strategy_id_with_subscriptions::<PyStrategyInner>(fail_start_id)
                .unwrap();

            trader.start_actor(&observer_id).unwrap();
            trader.start_strategy(&normal_id).unwrap();
            drain_callbacks(64).unwrap();

            trader.stop_strategy(&normal_id).unwrap();
            drain_callbacks(64).unwrap();

            // Resume where Python on_resume calls self.stop() must not emit Running
            let err = normal_core_py.call_method0(py, "resume").unwrap_err();
            assert!(err.to_string().contains("STOPPED -> RESUME_COMPLETED"));
            drain_callbacks(64).unwrap();

            // Failing Python on_dispose emits Disposing -> Faulting -> Faulted
            let dispose_err = dispose_component(&normal_id.inner()).unwrap_err();
            assert!(dispose_err.to_string().contains("python on_dispose failed"));
            drain_callbacks(64).unwrap();

            // Start where Python on_start calls self.stop() must not emit Running
            let start_err = trader.start_strategy(&stop_in_start_id).unwrap_err();
            assert!(start_err.to_string().contains("STOPPED -> START_COMPLETED"));
            drain_callbacks(64).unwrap();

            // Start where Python on_start raises must emit Starting only (no Running)
            let fail_start_err = trader.start_strategy(&fail_start_id).unwrap_err();
            assert!(
                fail_start_err
                    .to_string()
                    .contains("python on_start failed")
            );
            drain_callbacks(64).unwrap();

            let normal_states: Vec<ComponentState> = raw_events
                .borrow()
                .iter()
                .filter(|e| e.component_id == normal_id.inner())
                .map(|e| {
                    assert_eq!(e.trader_id, trader_id);
                    assert_eq!(e.component_type, Ustr::from("LifecycleProbeStrategy"));
                    e.state
                })
                .collect();

            assert_eq!(
                normal_states,
                vec![
                    ComponentState::Ready,
                    ComponentState::Starting,
                    ComponentState::Running,
                    ComponentState::Stopping,
                    ComponentState::Stopped,
                    ComponentState::Resuming,
                    ComponentState::Stopping,
                    ComponentState::Stopped,
                    ComponentState::Disposing,
                    ComponentState::Faulting,
                    ComponentState::Faulted,
                ]
            );

            let stop_in_start_states: Vec<ComponentState> = raw_events
                .borrow()
                .iter()
                .filter(|e| e.component_id == stop_in_start_id.inner())
                .map(|e| e.state)
                .collect();
            assert_eq!(
                stop_in_start_states,
                vec![
                    ComponentState::Ready,
                    ComponentState::Starting,
                    ComponentState::Stopping,
                    ComponentState::Stopped,
                ]
            );

            let fail_start_states: Vec<ComponentState> = raw_events
                .borrow()
                .iter()
                .filter(|e| e.component_id == fail_start_id.inner())
                .map(|e| {
                    assert_eq!(e.component_type, Ustr::from("LifecycleProbeStrategy"));
                    e.state
                })
                .collect();

            assert_eq!(
                fail_start_states,
                vec![ComponentState::Ready, ComponentState::Starting]
            );

            let observed: Vec<(String, String, ComponentState)> =
                observer_py.getattr("observed").unwrap().extract().unwrap();
            let observed_states: Vec<ComponentState> =
                observed.iter().map(|(_, _, state)| *state).collect();
            assert_eq!(
                observed_states,
                vec![
                    ComponentState::Starting,
                    ComponentState::Running,
                    ComponentState::Stopping,
                    ComponentState::Stopped,
                    ComponentState::Resuming,
                    ComponentState::Stopping,
                    ComponentState::Stopped,
                    ComponentState::Disposing,
                    ComponentState::Faulting,
                    ComponentState::Faulted,
                ]
            );

            for (comp_id, comp_type, _) in &observed {
                assert_eq!(comp_id, "PyNormalStrat-001");
                assert_eq!(comp_type, "LifecycleProbeStrategy");
            }

            let _ = trader.dispose_components();
        });
    }

    #[rstest]
    fn test_trader_publishes_state_events_outside_trader_borrow_and_rejects_reserved_id() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let clock = clock_factory.clock();
        let trader_id = TraderId::test_default();

        let trader = Rc::new(RefCell::new(Trader::new(
            trader_id,
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        )));

        let trader_component_id = trader.borrow().component_id();

        let colliding_actor = TestDataActor::new(DataActorConfig {
            actor_id: Some(ActorId::from(trader_component_id.as_str())),
            ..Default::default()
        });

        assert!(trader.borrow_mut().add_actor(colliding_actor).is_err());

        let colliding_registered = TestDataActor::new(DataActorConfig {
            actor_id: Some(ActorId::from(trader_component_id.as_str())),
            ..Default::default()
        });

        assert!(
            trader
                .borrow_mut()
                .add_registered_actor(colliding_registered)
                .is_err()
        );

        let observed: Rc<RefCell<Vec<(ComponentState, ComponentState)>>> =
            Rc::new(RefCell::new(Vec::new()));
        let observed_sink = observed.clone();
        let trader_handle = trader.clone();
        msgbus::subscribe_any(
            MessagingSwitchboard::component_state_changed_pattern(Some(trader_component_id)),
            ShareableMessageHandler::from_typed(move |event: &ComponentStateChanged| {
                let current_state = trader_handle.borrow().state();
                observed_sink
                    .borrow_mut()
                    .push((event.state, current_state));
            }),
            None,
        );

        {
            let _clock_guard = clock.borrow_mut();
            assert!(trader.borrow_mut().initialize().is_err());
        }

        assert_eq!(trader.borrow().state(), ComponentState::PreInitialized);
        assert!(observed.borrow().is_empty());

        {
            let bus = get_message_bus();
            let _bus_guard = bus.borrow();
            assert!(trader.borrow_mut().initialize().is_err());
        }

        assert_eq!(trader.borrow().state(), ComponentState::PreInitialized);
        assert!(observed.borrow().is_empty());

        Trader::initialize_with_callbacks(&trader).unwrap();
        Trader::start_with_component_callbacks(&trader).unwrap();
        Trader::begin_shutdown(&trader).unwrap();
        Trader::finish_shutdown(&trader, false).unwrap();
        Trader::reset_with_callbacks(&trader).unwrap();
        Trader::dispose_with_callbacks(&trader).unwrap();

        assert_eq!(
            *observed.borrow(),
            vec![
                (ComponentState::Ready, ComponentState::Ready),
                (ComponentState::Starting, ComponentState::Starting),
                (ComponentState::Running, ComponentState::Running),
                (ComponentState::Stopping, ComponentState::Stopping),
                (ComponentState::Stopped, ComponentState::Stopped),
                (ComponentState::Resetting, ComponentState::Resetting),
                (ComponentState::Ready, ComponentState::Ready),
                (ComponentState::Disposing, ComponentState::Disposing),
                (ComponentState::Disposed, ComponentState::Disposed),
            ]
        );
    }

    #[rstest]
    fn test_trader_start_aborts_before_launching_components_if_starting_callback_stops_trader() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let trader_id = TraderId::test_default();

        let trader = Rc::new(RefCell::new(Trader::new(
            trader_id,
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        )));

        let strategy_id = StrategyId::from("AbortStartStrat-001");

        let strategy = TransitionProbeStrategy {
            core: StrategyCore::new(StrategyConfig {
                strategy_id: Some(strategy_id),
                ..Default::default()
            }),
            fail_start: false,
            fail_stop: false,
            fail_resume: false,
            fail_dispose: false,
            stop_in_start: false,
            stop_in_resume: false,
        };

        trader.borrow_mut().add_strategy(strategy).unwrap();
        Trader::initialize_with_callbacks(&trader).unwrap();

        let trader_component_id = trader.borrow().component_id();
        let trader_handle = trader.clone();
        msgbus::subscribe_any(
            MessagingSwitchboard::component_state_changed_pattern(Some(trader_component_id)),
            ShareableMessageHandler::from_typed(move |event: &ComponentStateChanged| {
                if event.state == ComponentState::Starting {
                    Trader::stop_after_start_failure_with_callbacks(&trader_handle).unwrap();
                }
            }),
            None,
        );

        let err = Trader::start_with_component_callbacks(&trader).unwrap_err();
        assert!(err.to_string().contains("STARTING"));
        assert_eq!(trader.borrow().state(), ComponentState::Stopped);
        assert_eq!(
            component_state(&strategy_id.inner()).unwrap(),
            ComponentState::Ready
        );
    }

    #[rstest]
    fn test_trader_stop_reset_backtest_dispose_and_faulted_dispose_release_borrow() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let trader_id = TraderId::test_default();

        let trader = Rc::new(RefCell::new(Trader::new(
            trader_id,
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        )));

        let trader_component_id = trader.borrow().component_id();
        assert!(
            trader
                .borrow_mut()
                .add_exec_algorithm_id_with_wiring::<TwapAlgorithm>(ExecAlgorithmId::from(
                    trader_component_id.as_str()
                ))
                .is_err()
        );

        let child_id = ActorId::from("DisposeChild-001");

        let child = TestDataActor::new(DataActorConfig {
            actor_id: Some(child_id),
            ..Default::default()
        });

        trader.borrow_mut().add_actor(child).unwrap();

        let seen: Rc<RefCell<Vec<(Ustr, ComponentState, ComponentState)>>> =
            Rc::new(RefCell::new(Vec::new()));
        let sink = seen.clone();
        let trader_handle = trader.clone();
        msgbus::subscribe_any(
            MessagingSwitchboard::component_state_changed_pattern(None),
            ShareableMessageHandler::from_typed(move |event: &ComponentStateChanged| {
                let trader_state = trader_handle.borrow().state();
                sink.borrow_mut()
                    .push((event.component_id, event.state, trader_state));
            }),
            None,
        );

        Trader::initialize_with_callbacks(&trader).unwrap();
        Trader::start_with_component_callbacks(&trader).unwrap();
        Trader::stop_with_callbacks(&trader).unwrap();
        Trader::reset_backtest_with_callbacks(&trader).unwrap();
        Trader::dispose_with_callbacks(&trader).unwrap();

        assert!(
            seen.borrow()
                .iter()
                .any(|(id, state, trader_state)| *id == child_id.inner()
                    && *state == ComponentState::Disposed
                    && *trader_state == ComponentState::Disposing)
        );
        assert_eq!(trader.borrow().state(), ComponentState::Disposed);

        // Disposing a Faulted trader via dispose_with_callbacks must not panic on RefCell borrow
        let (_msgbus2, cache2, portfolio2, _d2, _r2, _e2, clock_factory2) =
            create_trader_components();

        let faulted_trader = Rc::new(RefCell::new(Trader::new(
            trader_id,
            UUID4::new(),
            Environment::Backtest,
            clock_factory2,
            cache2,
            portfolio2,
        )));

        Trader::initialize_with_callbacks(&faulted_trader).unwrap();
        Trader::start_with_component_callbacks(&faulted_trader).unwrap();
        faulted_trader.borrow_mut().fault().unwrap();
        assert_eq!(faulted_trader.borrow().state(), ComponentState::Faulted);
        Trader::dispose_with_callbacks(&faulted_trader).unwrap();
    }

    #[rstest]
    fn test_trader_mid_startup_and_begin_shutdown_abort_when_state_changes() {
        let (_msgbus, cache, portfolio, _data_engine, _risk_engine, _exec_engine, clock_factory) =
            create_trader_components();
        let trader_id = TraderId::test_default();

        let trader = Rc::new(RefCell::new(Trader::new(
            trader_id,
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        )));

        let first_id = ActorId::from("MidStartA-001");
        let second_id = ActorId::from("MidStartB-002");
        for id in [first_id, second_id] {
            let actor = TestDataActor::new(DataActorConfig {
                actor_id: Some(id),
                ..Default::default()
            });

            trader.borrow_mut().add_actor(actor).unwrap();
        }

        Trader::initialize_with_callbacks(&trader).unwrap();

        let trader_comp_id = trader.borrow().component_id().inner();
        let startup_events = Rc::new(RefCell::new(Vec::<(Ustr, ComponentState)>::new()));
        let startup_sink = startup_events.clone();
        msgbus::subscribe_any(
            MessagingSwitchboard::component_state_changed_pattern(None),
            ShareableMessageHandler::from_typed(move |event: &ComponentStateChanged| {
                startup_sink
                    .borrow_mut()
                    .push((event.component_id, event.state));
            }),
            Some(100),
        );

        let trader_handle = trader.clone();
        msgbus::subscribe_any(
            MessagingSwitchboard::component_state_changed_pattern(Some(ComponentId::from(
                first_id,
            ))),
            ShareableMessageHandler::from_typed(move |event: &ComponentStateChanged| {
                if event.state == ComponentState::Running {
                    let _ = Trader::stop_after_start_failure_with_callbacks(&trader_handle);
                }
            }),
            None,
        );

        let err = Trader::start_with_component_callbacks(&trader).unwrap_err();
        assert!(err.to_string().contains("STARTING"));
        assert_eq!(trader.borrow().state(), ComponentState::Stopped);
        assert_eq!(
            component_state(&first_id.inner()).unwrap(),
            ComponentState::Stopped
        );
        assert_eq!(
            component_state(&second_id.inner()).unwrap(),
            ComponentState::Ready
        );
        assert_eq!(
            *startup_events.borrow(),
            vec![
                (trader_comp_id, ComponentState::Starting),
                (first_id.inner(), ComponentState::Starting),
                (first_id.inner(), ComponentState::Running),
                (trader_comp_id, ComponentState::Stopping),
                (first_id.inner(), ComponentState::Stopping),
                (first_id.inner(), ComponentState::Stopped),
                (trader_comp_id, ComponentState::Stopped),
            ]
        );

        // begin_shutdown must abort if a Stopping subscriber transitions Trader out of Stopping
        let (_msgbus2, cache2, portfolio2, _d2, _r2, _e2, clock_factory2) =
            create_trader_components();

        let trader2 = Rc::new(RefCell::new(Trader::new(
            trader_id,
            UUID4::new(),
            Environment::Backtest,
            clock_factory2,
            cache2,
            portfolio2,
        )));

        let actor_id = ActorId::from("AbortStopActor-001");

        let actor = TestDataActor::new(DataActorConfig {
            actor_id: Some(actor_id),
            ..Default::default()
        });

        trader2.borrow_mut().add_actor(actor).unwrap();
        Trader::initialize_with_callbacks(&trader2).unwrap();
        Trader::start_with_component_callbacks(&trader2).unwrap();

        let trader2_comp_id = trader2.borrow().component_id();
        let trader2_handle = trader2.clone();
        msgbus::subscribe_any(
            MessagingSwitchboard::component_state_changed_pattern(Some(trader2_comp_id)),
            ShareableMessageHandler::from_typed(move |event: &ComponentStateChanged| {
                if event.state == ComponentState::Stopping {
                    let _ = Trader::finish_shutdown(&trader2_handle, false);
                }
            }),
            None,
        );

        let err = Trader::begin_shutdown(&trader2).unwrap_err();
        assert!(err.to_string().contains("STOPPING"));
        assert_eq!(trader2.borrow().state(), ComponentState::Stopped);

        // Removing a sibling actor during dispose_with_callbacks must not fault the Trader
        let (_msgbus3, cache3, portfolio3, _d3, _r3, _e3, clock_factory3) =
            create_trader_components();

        let trader3 = Rc::new(RefCell::new(Trader::new(
            trader_id,
            UUID4::new(),
            Environment::Backtest,
            clock_factory3,
            cache3,
            portfolio3,
        )));

        let first_dispose = ActorId::from("DisposeSiblingA-001");
        let second_dispose = ActorId::from("DisposeSiblingB-002");
        for id in [first_dispose, second_dispose] {
            let actor = TestDataActor::new(DataActorConfig {
                actor_id: Some(id),
                ..Default::default()
            });

            trader3.borrow_mut().add_actor(actor).unwrap();
        }

        Trader::initialize_with_callbacks(&trader3).unwrap();

        let trader3_handle = trader3.clone();
        msgbus::subscribe_any(
            MessagingSwitchboard::component_state_changed_pattern(Some(ComponentId::from(
                first_dispose,
            ))),
            ShareableMessageHandler::from_typed(move |event: &ComponentStateChanged| {
                if event.state == ComponentState::Disposed {
                    trader3_handle
                        .borrow_mut()
                        .remove_actor(&second_dispose)
                        .unwrap();
                }
            }),
            None,
        );

        Trader::dispose_with_callbacks(&trader3).unwrap();
        assert_eq!(trader3.borrow().state(), ComponentState::Disposed);
    }

    #[rstest]
    fn test_trader_start_fails_when_running_callback_stops_trader() {
        let (_msgbus, cache, portfolio, _d, _r, _e, clock_factory) = create_trader_components();
        let trader_id = TraderId::test_default();

        let trader = Rc::new(RefCell::new(Trader::new(
            trader_id,
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        )));

        let actor_id = ActorId::from("StopOnRunningActor-001");

        let actor = TestDataActor::new(DataActorConfig {
            actor_id: Some(actor_id),
            ..Default::default()
        });

        trader.borrow_mut().add_actor(actor).unwrap();
        Trader::initialize_with_callbacks(&trader).unwrap();

        let trader_comp_id = trader.borrow().component_id();
        let trader_handle = trader.clone();
        msgbus::subscribe_any(
            MessagingSwitchboard::component_state_changed_pattern(Some(trader_comp_id)),
            ShareableMessageHandler::from_typed(move |event: &ComponentStateChanged| {
                if event.state == ComponentState::Running {
                    Trader::stop_with_callbacks(&trader_handle).unwrap();
                }
            }),
            None,
        );

        let err = Trader::start_with_component_callbacks(&trader).unwrap_err();
        assert!(err.to_string().contains("RUNNING"));
        assert_eq!(trader.borrow().state(), ComponentState::Stopped);
        assert_eq!(
            component_state(&actor_id.inner()).unwrap(),
            ComponentState::Stopped
        );
    }

    #[rstest]
    fn test_trader_reset_skips_sibling_removed_by_callback() {
        let (_msgbus, cache, portfolio, _d, _r, _e, clock_factory) = create_trader_components();
        let trader_id = TraderId::test_default();

        let trader = Rc::new(RefCell::new(Trader::new(
            trader_id,
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        )));

        let first_id = ActorId::from("ResetSiblingA-001");
        let second_id = ActorId::from("ResetSiblingB-002");
        for id in [first_id, second_id] {
            let actor = TestDataActor::new(DataActorConfig {
                actor_id: Some(id),
                ..Default::default()
            });

            trader.borrow_mut().add_actor(actor).unwrap();
        }

        Trader::initialize_with_callbacks(&trader).unwrap();
        Trader::start_with_component_callbacks(&trader).unwrap();
        Trader::stop_with_callbacks(&trader).unwrap();

        let trader_handle = trader.clone();
        msgbus::subscribe_any(
            MessagingSwitchboard::component_state_changed_pattern(Some(ComponentId::from(
                first_id,
            ))),
            ShareableMessageHandler::from_typed(move |event: &ComponentStateChanged| {
                if event.state == ComponentState::Resetting {
                    Trader::remove_actor_with_callbacks(&trader_handle, second_id).unwrap();
                }
            }),
            None,
        );

        Trader::reset_with_callbacks(&trader).unwrap();
        assert_eq!(trader.borrow().state(), ComponentState::Ready);
        assert_eq!(
            component_state(&first_id.inner()).unwrap(),
            ComponentState::Ready
        );
        assert!(!trader.borrow().actor_ids().contains(&second_id));
    }

    #[rstest]
    fn test_trader_start_cleans_up_registered_observer_that_stops_trader_on_running() {
        #[derive(Debug)]
        struct StopTraderOnRunningActor {
            core: DataActorCore,
            trader: Rc<RefCell<Trader>>,
            trader_comp_id: ComponentId,
        }

        nautilus_actor!(StopTraderOnRunningActor);

        impl DataActor for StopTraderOnRunningActor {
            fn on_start(&mut self) -> anyhow::Result<()> {
                self.subscribe_component_state(Some(self.trader_comp_id), None);
                Ok(())
            }

            fn on_component_state(&mut self, event: &ComponentStateChanged) -> anyhow::Result<()> {
                if event.state == ComponentState::Running {
                    let _ = Trader::stop_with_callbacks(&self.trader);
                }

                Ok(())
            }
        }

        let (_msgbus, cache, portfolio, _d, _r, _e, clock_factory) = create_trader_components();
        let trader_id = TraderId::test_default();

        let trader = Rc::new(RefCell::new(Trader::new(
            trader_id,
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        )));

        let trader_comp_id = trader.borrow().component_id();
        let observer_id = ActorId::from("StopOnTraderRunningObs-001");
        trader
            .borrow_mut()
            .add_actor(StopTraderOnRunningActor {
                core: DataActorCore::new(DataActorConfig {
                    actor_id: Some(observer_id),
                    ..Default::default()
                }),
                trader: trader.clone(),
                trader_comp_id,
            })
            .unwrap();

        Trader::initialize_with_callbacks(&trader).unwrap();

        let events = Rc::new(RefCell::new(Vec::<(Ustr, ComponentState)>::new()));
        let sink = events.clone();
        msgbus::subscribe_any(
            MessagingSwitchboard::component_state_changed_pattern(None),
            ShareableMessageHandler::from_typed(move |event: &ComponentStateChanged| {
                sink.borrow_mut().push((event.component_id, event.state));
            }),
            Some(100),
        );

        let err = Trader::start_with_component_callbacks(&trader).unwrap_err();
        assert!(err.to_string().contains("RUNNING"));
        assert_eq!(trader.borrow().state(), ComponentState::Stopped);
        assert_eq!(
            component_state(&observer_id.inner()).unwrap(),
            ComponentState::Stopped
        );
        assert_eq!(
            *events.borrow(),
            vec![
                (trader_comp_id.inner(), ComponentState::Starting),
                (observer_id.inner(), ComponentState::Starting),
                (observer_id.inner(), ComponentState::Running),
                (trader_comp_id.inner(), ComponentState::Running),
                (trader_comp_id.inner(), ComponentState::Stopping),
                (observer_id.inner(), ComponentState::Stopping),
                (observer_id.inner(), ComponentState::Stopped),
                (trader_comp_id.inner(), ComponentState::Stopped),
            ]
        );
    }

    #[rstest]
    fn test_trader_start_cleans_up_prestarted_observer_and_begin_shutdown_callbacks() {
        #[derive(Debug)]
        struct StopOnTraderStartingActor {
            core: DataActorCore,
            trader: Rc<RefCell<Trader>>,
            trader_comp_id: ComponentId,
        }

        nautilus_actor!(StopOnTraderStartingActor);

        impl DataActor for StopOnTraderStartingActor {
            fn on_start(&mut self) -> anyhow::Result<()> {
                self.subscribe_component_state(Some(self.trader_comp_id), None);
                Ok(())
            }

            fn on_component_state(&mut self, event: &ComponentStateChanged) -> anyhow::Result<()> {
                if event.state == ComponentState::Starting {
                    let _ = Trader::stop_with_callbacks(&self.trader);
                }

                Ok(())
            }
        }

        // Case 1: pre-started observer stops Trader on Trader's Starting event
        let (_msgbus, cache, portfolio, _d, _r, _e, clock_factory) = create_trader_components();
        let trader_id = TraderId::test_default();

        let trader = Rc::new(RefCell::new(Trader::new(
            trader_id,
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        )));

        let trader_comp_id = trader.borrow().component_id();
        let observer_id = ActorId::from("PrestartedStopObs-001");
        trader
            .borrow_mut()
            .add_actor(StopOnTraderStartingActor {
                core: DataActorCore::new(DataActorConfig {
                    actor_id: Some(observer_id),
                    ..Default::default()
                }),
                trader: trader.clone(),
                trader_comp_id,
            })
            .unwrap();

        Trader::initialize_with_callbacks(&trader).unwrap();
        start_component(&observer_id.inner()).unwrap();

        let events = Rc::new(RefCell::new(Vec::<(Ustr, ComponentState)>::new()));
        let sink = events.clone();
        msgbus::subscribe_any(
            MessagingSwitchboard::component_state_changed_pattern(None),
            ShareableMessageHandler::from_typed(move |event: &ComponentStateChanged| {
                sink.borrow_mut().push((event.component_id, event.state));
            }),
            Some(100),
        );

        let err = Trader::start_with_component_callbacks(&trader).unwrap_err();
        assert!(err.to_string().contains("STARTING"));
        assert_eq!(trader.borrow().state(), ComponentState::Stopped);
        assert_eq!(
            component_state(&observer_id.inner()).unwrap(),
            ComponentState::Stopped
        );
        assert_eq!(
            *events.borrow(),
            vec![
                (trader_comp_id.inner(), ComponentState::Starting),
                (trader_comp_id.inner(), ComponentState::Stopping),
                (observer_id.inner(), ComponentState::Stopping),
                (observer_id.inner(), ComponentState::Stopped),
                (trader_comp_id.inner(), ComponentState::Stopped),
            ]
        );

        // Case 2: callback calls begin_shutdown during child Running event
        let (_msgbus2, cache2, portfolio2, _d2, _r2, _e2, clock_factory2) =
            create_trader_components();

        let trader2 = Rc::new(RefCell::new(Trader::new(
            trader_id,
            UUID4::new(),
            Environment::Backtest,
            clock_factory2,
            cache2,
            portfolio2,
        )));

        let child_id = ActorId::from("BeginShutdownChild-001");
        trader2
            .borrow_mut()
            .add_actor(TestDataActor::new(DataActorConfig {
                actor_id: Some(child_id),
                ..Default::default()
            }))
            .unwrap();

        Trader::initialize_with_callbacks(&trader2).unwrap();

        let trader2_handle = trader2.clone();
        msgbus::subscribe_any(
            MessagingSwitchboard::component_state_changed_pattern(Some(ComponentId::from(
                child_id,
            ))),
            ShareableMessageHandler::from_typed(move |event: &ComponentStateChanged| {
                if event.state == ComponentState::Running {
                    let _ = Trader::begin_shutdown(&trader2_handle);
                }
            }),
            None,
        );

        let err2 = Trader::start_with_component_callbacks(&trader2).unwrap_err();
        assert!(err2.to_string().contains("STARTING"));
        assert_eq!(trader2.borrow().state(), ComponentState::Stopped);
        assert_eq!(
            component_state(&child_id.inner()).unwrap(),
            ComponentState::Stopped
        );
    }

    #[rstest]
    fn test_trader_start_cleans_up_children_when_callback_faults_or_degrades_trader() {
        let trader_id = TraderId::test_default();

        // Case 1: subscriber faults Trader when first child reaches Running
        let (_msgbus, cache, portfolio, _d, _r, _e, clock_factory) = create_trader_components();

        let trader = Rc::new(RefCell::new(Trader::new(
            trader_id,
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        )));

        let child_id = ActorId::from("FaultCallbackChild-001");
        trader
            .borrow_mut()
            .add_actor(TestDataActor::new(DataActorConfig {
                actor_id: Some(child_id),
                ..Default::default()
            }))
            .unwrap();

        Trader::initialize_with_callbacks(&trader).unwrap();

        let trader_handle = trader.clone();
        msgbus::subscribe_any(
            MessagingSwitchboard::component_state_changed_pattern(Some(ComponentId::from(
                child_id,
            ))),
            ShareableMessageHandler::from_typed(move |event: &ComponentStateChanged| {
                if event.state == ComponentState::Running {
                    trader_handle.borrow_mut().fault().unwrap();
                }
            }),
            None,
        );

        let err = Trader::start_with_component_callbacks(&trader).unwrap_err();
        assert!(err.to_string().contains("STARTING"));
        assert_eq!(trader.borrow().state(), ComponentState::Faulted);
        assert_eq!(
            component_state(&child_id.inner()).unwrap(),
            ComponentState::Stopped
        );

        // Case 2: subscriber degrades Trader when Trader publishes Running
        let (_msgbus2, cache2, portfolio2, _d2, _r2, _e2, clock_factory2) =
            create_trader_components();

        let trader2 = Rc::new(RefCell::new(Trader::new(
            trader_id,
            UUID4::new(),
            Environment::Backtest,
            clock_factory2,
            cache2,
            portfolio2,
        )));

        let child2_id = ActorId::from("DegradeCallbackChild-001");
        trader2
            .borrow_mut()
            .add_actor(TestDataActor::new(DataActorConfig {
                actor_id: Some(child2_id),
                ..Default::default()
            }))
            .unwrap();

        Trader::initialize_with_callbacks(&trader2).unwrap();

        let trader2_comp_id = trader2.borrow().component_id();
        let trader2_handle = trader2.clone();
        msgbus::subscribe_any(
            MessagingSwitchboard::component_state_changed_pattern(Some(trader2_comp_id)),
            ShareableMessageHandler::from_typed(move |event: &ComponentStateChanged| {
                if event.state == ComponentState::Running {
                    trader2_handle.borrow_mut().degrade().unwrap();
                }
            }),
            None,
        );

        let err2 = Trader::start_with_component_callbacks(&trader2).unwrap_err();
        assert!(err2.to_string().contains("RUNNING"));
        assert_eq!(trader2.borrow().state(), ComponentState::Degraded);
        assert_eq!(
            component_state(&child2_id.inner()).unwrap(),
            ComponentState::Stopped
        );
    }

    #[rstest]
    fn test_trader_stop_after_start_failure_stops_children_when_stopping_callback_faults() {
        let (_msgbus, cache, portfolio, _d, _r, _e, clock_factory) = create_trader_components();
        let trader_id = TraderId::from("TESTER-000");

        let trader = Rc::new(RefCell::new(Trader::new(
            trader_id,
            UUID4::new(),
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        )));

        let child_id = ActorId::from("StopFailureFaultChild-001");
        trader
            .borrow_mut()
            .add_actor(TestDataActor::new(DataActorConfig {
                actor_id: Some(child_id),
                ..Default::default()
            }))
            .unwrap();

        Trader::initialize_with_callbacks(&trader).unwrap();
        Trader::start_with_component_callbacks(&trader).unwrap();

        let trader_comp_id = trader.borrow().component_id();
        let trader_handle = trader.clone();
        msgbus::subscribe_any(
            MessagingSwitchboard::component_state_changed_pattern(Some(trader_comp_id)),
            ShareableMessageHandler::from_typed(move |event: &ComponentStateChanged| {
                if event.state == ComponentState::Stopping {
                    trader_handle.borrow_mut().fault().unwrap();
                }
            }),
            None,
        );

        let err = Trader::stop_after_start_failure_with_callbacks(&trader).unwrap_err();
        assert!(err.to_string().contains("STOPPING"));
        assert_eq!(trader.borrow().state(), ComponentState::Faulted);
        assert_eq!(
            component_state(&child_id.inner()).unwrap(),
            ComponentState::Stopped
        );
    }
}
