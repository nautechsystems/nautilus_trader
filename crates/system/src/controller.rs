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

use std::{cell::RefCell, fmt::Debug, rc::Rc};

use nautilus_common::{
    actor::{
        DataActor, DataActorCore, DataActorNative,
        data_actor::{DataActorConfig, ImportableActorConfig},
        registry::{ActorEntry, registration_has_identity, registration_identity},
    },
    component::{Component, component_state, publish_component_state_changed},
    enums::ComponentState,
    msgbus::{Endpoint, MStr, TypedHandler, get_message_bus},
    nautilus_actor,
};
use nautilus_model::identifiers::{ActorId, StrategyId};
use nautilus_trading::{ImportableStrategyConfig, Strategy, StrategyNative};

use crate::{messages::ControllerCommand, trader::Trader};

#[derive(Debug)]
pub struct Controller {
    core: DataActorCore,
    trader: Rc<RefCell<Trader>>,
}

impl Controller {
    pub const EXECUTE_ENDPOINT: &str = "Controller.execute";

    #[must_use]
    pub fn new(trader: Rc<RefCell<Trader>>, config: Option<DataActorConfig>) -> Self {
        Self {
            core: DataActorCore::new(config.unwrap_or_default()),
            trader,
        }
    }

    /// Sends a controller command to the registered controller endpoint.
    ///
    /// # Errors
    ///
    /// Returns an error if the controller execute endpoint is not registered.
    pub fn send(command: &ControllerCommand) -> anyhow::Result<()> {
        let endpoint = Self::execute_endpoint();
        let handler = {
            let msgbus = get_message_bus();
            msgbus
                .borrow_mut()
                .endpoint_map::<ControllerCommand>()
                .get(endpoint)
                .cloned()
        };

        let Some(handler) = handler else {
            anyhow::bail!(
                "Controller execute endpoint '{}' not registered",
                endpoint.as_str()
            );
        };

        handler.handle(command);
        Ok(())
    }

    /// Executes a controller command against the underlying trader.
    ///
    /// # Errors
    ///
    /// Returns an error if the requested lifecycle operation fails.
    pub fn execute(&mut self, command: ControllerCommand) -> anyhow::Result<()> {
        // Nested lifecycle commands can share an outer read borrow
        let busy = match &command {
            ControllerCommand::StartActor(_)
            | ControllerCommand::StopActor(_)
            | ControllerCommand::StartStrategy(_)
            | ControllerCommand::ExitMarket(_) => self.trader.try_borrow().is_err(),
            _ => self.trader.try_borrow_mut().is_err(),
        };

        anyhow::ensure!(!busy, "Trader is busy");

        match command {
            ControllerCommand::CreateActor(command) => self
                .create_actor_from_config(&command.actor_config, command.start)
                .map(|_| ()),
            ControllerCommand::StartActor(command) => self.start_actor(&command.actor_id),
            ControllerCommand::StopActor(command) => self.stop_actor(&command.actor_id),
            ControllerCommand::RemoveActor(command) => self.remove_actor(&command.actor_id),
            ControllerCommand::CreateStrategy(command) => self
                .create_strategy_from_config(&command.strategy_config, command.start)
                .map(|_| ()),
            ControllerCommand::StartStrategy(command) => self.start_strategy(&command.strategy_id),
            ControllerCommand::StopStrategy(command) => self.stop_strategy(&command.strategy_id),
            ControllerCommand::ExitMarket(strategy_id) => self.exit_market(&strategy_id),
            ControllerCommand::RemoveStrategy(command) => {
                self.remove_strategy(&command.strategy_id)
            }
        }
    }

    /// Creates a new actor and optionally starts it.
    ///
    /// # Errors
    ///
    /// Returns an error if actor registration or startup fails.
    pub fn create_actor<T>(&self, actor: T, start: bool) -> anyhow::Result<ActorId>
    where
        T: DataActor + DataActorNative + Component + Debug + 'static,
    {
        let (actor_id, event) = self.trader.borrow_mut().register_actor_ready(actor)?;
        let identity = registration_identity(&actor_id.inner());

        if let Some(event) = event {
            publish_component_state_changed(&event);
        }

        self.start_created_actor(actor_id, identity.as_ref(), start)?;

        Ok(actor_id)
    }

    /// Creates a new actor from a factory and optionally starts it.
    ///
    /// # Errors
    ///
    /// Returns an error if the factory, actor registration, or startup fails.
    pub fn create_actor_from_factory<F, T>(
        &self,
        factory: F,
        start: bool,
    ) -> anyhow::Result<ActorId>
    where
        F: FnOnce() -> anyhow::Result<T>,
        T: DataActor + DataActorNative + Component + Debug + 'static,
    {
        let actor = factory()?;
        self.create_actor(actor, start)
    }

    /// Creates a new actor from an importable config and optionally starts it.
    ///
    /// # Errors
    ///
    /// Returns an error if the import, actor registration, or startup fails.
    #[cfg(feature = "python")]
    pub fn create_actor_from_config(
        &self,
        actor_config: &ImportableActorConfig,
        start: bool,
    ) -> anyhow::Result<ActorId> {
        let (actor_id, event) =
            Trader::register_actor_from_importable_config_ready(&self.trader, actor_config)?;
        let identity = registration_identity(&actor_id.inner());

        if let Some(event) = event {
            publish_component_state_changed(&event);
        }

        self.start_created_actor(actor_id, identity.as_ref(), start)?;

        Ok(actor_id)
    }

    /// Rejects importable actor creation when Python support is not compiled in.
    ///
    /// # Errors
    ///
    /// Returns an error if called. The command is unsupported.
    #[cfg(not(feature = "python"))]
    pub fn create_actor_from_config(
        &self,
        actor_config: &ImportableActorConfig,
        _start: bool,
    ) -> anyhow::Result<ActorId> {
        Self::unsupported_create_actor_config(actor_config)
    }

    /// Creates a new strategy and optionally starts it.
    ///
    /// # Errors
    ///
    /// Returns an error if strategy registration or startup fails.
    pub fn create_strategy<T>(&self, strategy: T, start: bool) -> anyhow::Result<StrategyId>
    where
        T: Strategy + StrategyNative + DataActorNative + Component + Debug + 'static,
    {
        let (strategy_id, event) = self.trader.borrow_mut().register_strategy_ready(strategy)?;
        let identity = registration_identity(&strategy_id.inner());

        if let Some(event) = event {
            publish_component_state_changed(&event);
        }

        self.start_created_strategy(strategy_id, identity.as_ref(), start)?;

        Ok(strategy_id)
    }

    /// Creates a new strategy from a factory and optionally starts it.
    ///
    /// # Errors
    ///
    /// Returns an error if the factory, strategy registration, or startup fails.
    pub fn create_strategy_from_factory<F, T>(
        &self,
        factory: F,
        start: bool,
    ) -> anyhow::Result<StrategyId>
    where
        F: FnOnce() -> anyhow::Result<T>,
        T: Strategy + StrategyNative + DataActorNative + Component + Debug + 'static,
    {
        let strategy = factory()?;
        self.create_strategy(strategy, start)
    }

    /// Creates a new strategy from an importable config and optionally starts it.
    ///
    /// # Errors
    ///
    /// Returns an error if the import, strategy registration, or startup fails.
    #[cfg(feature = "python")]
    pub fn create_strategy_from_config(
        &self,
        strategy_config: &ImportableStrategyConfig,
        start: bool,
    ) -> anyhow::Result<StrategyId> {
        let (strategy_id, event) =
            Trader::register_strategy_from_importable_config_ready(&self.trader, strategy_config)?;
        let identity = registration_identity(&strategy_id.inner());

        if let Some(event) = event {
            publish_component_state_changed(&event);
        }

        self.start_created_strategy(strategy_id, identity.as_ref(), start)?;

        Ok(strategy_id)
    }

    /// Rejects importable strategy creation when Python support is not compiled in.
    ///
    /// # Errors
    ///
    /// Returns an error if called. The command is unsupported.
    #[cfg(not(feature = "python"))]
    pub fn create_strategy_from_config(
        &self,
        strategy_config: &ImportableStrategyConfig,
        _start: bool,
    ) -> anyhow::Result<StrategyId> {
        Self::unsupported_create_strategy_config(strategy_config)
    }

    /// Starts the registered actor with the given identifier.
    ///
    /// # Errors
    ///
    /// Returns an error if the actor is not registered or cannot be started.
    pub fn start_actor(&self, actor_id: &ActorId) -> anyhow::Result<()> {
        Trader::start_actor_with_callbacks(&self.trader, *actor_id)
    }

    /// Stops the registered actor with the given identifier.
    ///
    /// # Errors
    ///
    /// Returns an error if the actor is not registered or cannot be stopped.
    pub fn stop_actor(&self, actor_id: &ActorId) -> anyhow::Result<()> {
        Trader::stop_actor_with_callbacks(&self.trader, *actor_id)
    }

    /// Removes the registered actor with the given identifier.
    ///
    /// # Errors
    ///
    /// Returns an error if the actor cannot be removed.
    pub fn remove_actor(&self, actor_id: &ActorId) -> anyhow::Result<()> {
        if actor_id.inner() == self.core.actor_id().inner() {
            return Ok(());
        }

        Trader::remove_actor_with_callbacks(&self.trader, *actor_id)
    }

    /// Starts the registered strategy with the given identifier.
    ///
    /// # Errors
    ///
    /// Returns an error if the strategy is not registered or cannot be started.
    pub fn start_strategy(&self, strategy_id: &StrategyId) -> anyhow::Result<()> {
        Trader::start_strategy_with_callbacks(&self.trader, *strategy_id)
    }

    /// Stops the registered strategy with the given identifier.
    ///
    /// # Errors
    ///
    /// Returns an error if the strategy is not registered or cannot be stopped.
    pub fn stop_strategy(&self, strategy_id: &StrategyId) -> anyhow::Result<()> {
        Trader::stop_strategy_with_callbacks(&self.trader, *strategy_id)
    }

    /// Sends an exit-market command to the registered strategy.
    ///
    /// # Errors
    ///
    /// Returns an error if the strategy is not registered or its control endpoint is missing.
    pub fn exit_market(&self, strategy_id: &StrategyId) -> anyhow::Result<()> {
        Trader::market_exit_strategy(&self.trader, strategy_id)
    }

    /// Removes the registered strategy with the given identifier.
    ///
    /// # Errors
    ///
    /// Returns an error if the strategy cannot be removed.
    pub fn remove_strategy(&self, strategy_id: &StrategyId) -> anyhow::Result<()> {
        Trader::remove_strategy_with_callbacks(&self.trader, *strategy_id)
    }

    fn start_created_actor(
        &self,
        actor_id: ActorId,
        identity: Option<&Rc<()>>,
        start: bool,
    ) -> anyhow::Result<()> {
        if !start {
            return Ok(());
        }

        if let Some(identity) = identity
            && !registration_has_identity(&actor_id.inner(), identity)
        {
            return Ok(());
        }

        if component_state(&actor_id.inner()).ok() == Some(ComponentState::Running) {
            return Ok(());
        }

        if let Err(start_err) = self.start_actor(&actor_id) {
            return Err(self.rollback_actor_start_failure(actor_id, identity, start_err));
        }

        Ok(())
    }

    fn start_created_strategy(
        &self,
        strategy_id: StrategyId,
        identity: Option<&Rc<()>>,
        start: bool,
    ) -> anyhow::Result<()> {
        if !start {
            return Ok(());
        }

        if let Some(identity) = identity
            && !registration_has_identity(&strategy_id.inner(), identity)
        {
            return Ok(());
        }

        if component_state(&strategy_id.inner()).ok() == Some(ComponentState::Running) {
            return Ok(());
        }

        if let Err(start_err) = self.start_strategy(&strategy_id) {
            return Err(self.rollback_strategy_start_failure(strategy_id, identity, start_err));
        }

        Ok(())
    }

    fn rollback_actor_start_failure(
        &self,
        actor_id: ActorId,
        identity: Option<&Rc<()>>,
        start_err: anyhow::Error,
    ) -> anyhow::Error {
        if let Some(identity) = identity
            && !registration_has_identity(&actor_id.inner(), identity)
        {
            return start_err;
        }

        match self.remove_actor(&actor_id) {
            Ok(()) => start_err,
            Err(rollback_err) => anyhow::anyhow!(
                "Failed to start actor {actor_id}: {start_err}; rollback failed: {rollback_err}"
            ),
        }
    }

    fn rollback_strategy_start_failure(
        &self,
        strategy_id: StrategyId,
        identity: Option<&Rc<()>>,
        start_err: anyhow::Error,
    ) -> anyhow::Error {
        if let Some(identity) = identity
            && !registration_has_identity(&strategy_id.inner(), identity)
        {
            return start_err;
        }

        match self.remove_strategy(&strategy_id) {
            Ok(()) => start_err,
            Err(rollback_err) => anyhow::anyhow!(
                "Failed to start strategy {strategy_id}: {start_err}; rollback failed: {rollback_err}"
            ),
        }
    }

    fn register_execute_endpoint(&self) {
        let controller_id = self.core.actor_id().inner();
        let handler = TypedHandler::from(move |command: &ControllerCommand| {
            let Some(entry) = ActorEntry::<Self>::find(&controller_id) else {
                log::error!("Controller {controller_id} not found for command handling");
                return;
            };

            // The command runs with access released, so a hook it runs can send another command
            let detached = entry.read(|controller| {
                let config = DataActorConfig {
                    actor_id: Some(controller.core.actor_id()),
                    ..Default::default()
                };

                Self::new(controller.trader.clone(), Some(config))
            });

            match detached.map(|mut controller| controller.execute(command.clone())) {
                Ok(Ok(())) => {}
                Ok(Err(e)) => log::error!("Controller command failed for {controller_id}: {e}"),
                Err(e) => log::error!("Cannot access controller {controller_id}: {e}"),
            }
        });

        get_message_bus()
            .borrow_mut()
            .endpoint_map::<ControllerCommand>()
            .register(Self::execute_endpoint(), handler);
    }

    fn deregister_execute_endpoint() {
        get_message_bus()
            .borrow_mut()
            .endpoint_map::<ControllerCommand>()
            .deregister(Self::execute_endpoint());
    }

    fn execute_endpoint() -> MStr<Endpoint> {
        Self::EXECUTE_ENDPOINT.into()
    }

    #[cfg(not(feature = "python"))]
    fn unsupported_create_actor_config(
        actor_config: &ImportableActorConfig,
    ) -> anyhow::Result<ActorId> {
        anyhow::bail!(
            "CreateActor command for importable actor '{}' is not supported by the Rust controller",
            actor_config.actor_path
        );
    }

    #[cfg(not(feature = "python"))]
    fn unsupported_create_strategy_config(
        strategy_config: &ImportableStrategyConfig,
    ) -> anyhow::Result<StrategyId> {
        anyhow::bail!(
            "CreateStrategy command for importable strategy '{}' is not supported by the Rust controller",
            strategy_config.strategy_path
        );
    }
}

impl DataActor for Controller {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.register_execute_endpoint();
        Ok(())
    }

    fn on_stop(&mut self) -> anyhow::Result<()> {
        Self::deregister_execute_endpoint();
        Ok(())
    }

    fn on_resume(&mut self) -> anyhow::Result<()> {
        self.register_execute_endpoint();
        Ok(())
    }

    fn on_dispose(&mut self) -> anyhow::Result<()> {
        Self::deregister_execute_endpoint();
        Ok(())
    }
}

nautilus_actor!(Controller);

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    #[cfg(feature = "python")]
    use std::ffi::CString;

    #[cfg(feature = "python")]
    use nautilus_common::python::actor::{PyDataActor, PyDataActorInner};
    use nautilus_common::{
        actor::{
            QueuedCallbackScope, data_actor::ImportableActorConfig,
            registry::try_get_actor_unchecked,
        },
        cache::Cache,
        clock::VirtualClock,
        component::component_state,
        enums::{ComponentState, Environment},
        messages::system::ComponentStateChanged,
        msgbus::{
            self, MessageBus, MessagingSwitchboard, ShareableMessageHandler, set_message_bus,
        },
    };
    use nautilus_core::{UUID4, UnixNanos};
    use nautilus_model::{
        enums::OrderSide,
        identifiers::{ClientOrderId, InstrumentId, OrderListId, TraderId},
        orders::Order,
        stubs::TestDefault,
        types::Quantity,
    };
    use nautilus_portfolio::portfolio::Portfolio;
    #[cfg(feature = "python")]
    use nautilus_trading::python::strategy::{PyStrategy, PyStrategyInner};
    use nautilus_trading::{
        ImportableStrategyConfig, nautilus_strategy,
        strategy::{StrategyConfig, StrategyCore},
    };
    #[cfg(feature = "python")]
    use pyo3::{
        prelude::*,
        types::{PyDict, PyModule},
    };
    use rstest::rstest;
    use ustr::Ustr;

    use super::*;
    use crate::{
        clock_factory::ClockFactory,
        messages::{
            CreateActor, CreateStrategy, RemoveActor, RemoveStrategy, StartActor, StartStrategy,
            StopActor, StopStrategy,
        },
    };

    fn start_actor_command(actor_id: ActorId) -> ControllerCommand {
        StartActor::new(actor_id, UUID4::new(), UnixNanos::default()).into()
    }

    fn stop_actor_command(actor_id: ActorId) -> ControllerCommand {
        StopActor::new(actor_id, UUID4::new(), UnixNanos::default()).into()
    }

    fn remove_actor_command(actor_id: ActorId) -> ControllerCommand {
        RemoveActor::new(actor_id, UUID4::new(), UnixNanos::default()).into()
    }

    fn start_strategy_command(strategy_id: StrategyId) -> ControllerCommand {
        StartStrategy::new(strategy_id, UUID4::new(), UnixNanos::default()).into()
    }

    fn stop_strategy_command(strategy_id: StrategyId) -> ControllerCommand {
        StopStrategy::new(strategy_id, UUID4::new(), UnixNanos::default()).into()
    }

    fn remove_strategy_command(strategy_id: StrategyId) -> ControllerCommand {
        RemoveStrategy::new(strategy_id, UUID4::new(), UnixNanos::default()).into()
    }

    #[derive(Debug)]
    struct TestDataActor {
        core: DataActorCore,
    }

    impl TestDataActor {
        fn new(config: DataActorConfig) -> Self {
            Self {
                core: DataActorCore::new(config),
            }
        }
    }

    impl DataActor for TestDataActor {}

    nautilus_actor!(TestDataActor);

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

    nautilus_strategy!(TestStrategy);

    #[derive(Debug)]
    struct FailingStartActor {
        core: DataActorCore,
    }

    impl FailingStartActor {
        fn new(config: DataActorConfig) -> Self {
            Self {
                core: DataActorCore::new(config),
            }
        }
    }

    impl DataActor for FailingStartActor {
        fn on_start(&mut self) -> anyhow::Result<()> {
            anyhow::bail!("Simulated actor start failure")
        }
    }

    nautilus_actor!(FailingStartActor);

    #[derive(Debug)]
    struct FailingStartStrategy {
        core: StrategyCore,
    }

    impl FailingStartStrategy {
        fn new(config: StrategyConfig) -> Self {
            Self {
                core: StrategyCore::new(config),
            }
        }
    }

    impl DataActor for FailingStartStrategy {
        fn on_start(&mut self) -> anyhow::Result<()> {
            anyhow::bail!("Simulated strategy start failure")
        }
    }

    nautilus_strategy!(FailingStartStrategy);

    #[derive(Debug)]
    struct ReentrantExitStrategy {
        core: StrategyCore,
        actor_to_stop: ActorId,
    }

    impl ReentrantExitStrategy {
        fn new(config: StrategyConfig, actor_to_stop: ActorId) -> Self {
            Self {
                core: StrategyCore::new(config),
                actor_to_stop,
            }
        }
    }

    impl DataActor for ReentrantExitStrategy {}

    nautilus_strategy!(ReentrantExitStrategy, {
        fn on_market_exit(&mut self) {
            Controller::send(&stop_actor_command(self.actor_to_stop)).unwrap();
        }
    });

    fn create_running_controller() -> (Rc<RefCell<Trader>>, ActorId) {
        create_running_controller_with_cache(Rc::new(RefCell::new(Cache::default())))
    }

    fn create_running_controller_with_cache(
        cache: Rc<RefCell<Cache>>,
    ) -> (Rc<RefCell<Trader>>, ActorId) {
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
        set_message_bus(msgbus);

        let portfolio = Rc::new(RefCell::new(Portfolio::new(
            clock.clone(),
            cache.clone(),
            None,
        )));

        let trader = Rc::new(RefCell::new(Trader::new(
            trader_id,
            instance_id,
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        )));
        trader.borrow_mut().initialize().unwrap();

        let controller = Controller::new(
            trader.clone(),
            Some(DataActorConfig {
                actor_id: Some(ActorId::from("Controller-001")),
                ..Default::default()
            }),
        );
        let controller_id = controller.core.actor_id();

        trader.borrow_mut().add_actor(controller).unwrap();
        trader.borrow_mut().start().unwrap();

        (trader, controller_id)
    }

    #[cfg(feature = "python")]
    fn install_controller_importables_module(py: Python<'_>, module_name: &str) {
        let module = PyModule::new(py, module_name).expect("test module should create");
        module
            .setattr("DataActor", py.get_type::<PyDataActor>())
            .expect("DataActor type should bind");
        module
            .setattr("Strategy", py.get_type::<PyStrategy>())
            .expect("Strategy type should bind");
        module
            .setattr("RESULTS", PyDict::new(py))
            .expect("RESULTS should bind");

        let code = CString::new(
            r#"
RESULTS["actor_start"] = 0
RESULTS["strategy_start"] = 0
RESULTS["fallback_post_init"] = 0
RESULTS["fallback_post_init_seen"] = False
RESULTS["fallback_actor_id"] = ""

class CommandActorConfig:
    def __init__(self, actor_id=None, log_events=True, log_commands=True):
        self.actor_id = actor_id
        self.log_events = log_events
        self.log_commands = log_commands

class CommandActor(DataActor):
    def __init__(self, config):
        super().__init__(config)

    def on_start(self):
        RESULTS["actor_start"] += 1

class FailingActor(CommandActor):
    def on_start(self):
        raise RuntimeError("simulated actor start failure")

class FallbackActorConfig:
    def __init__(self):
        self.actor_id = None
        self.log_events = True
        self.log_commands = True
        self.post_init_called = False

    def __post_init__(self):
        self.post_init_called = True
        RESULTS["fallback_post_init"] += 1

class FallbackActor(DataActor):
    def __init__(self, config):
        super().__init__(config)
        RESULTS["fallback_post_init_seen"] = config.post_init_called
        RESULTS["fallback_actor_id"] = str(config.actor_id)

class CommandStrategyConfig:
    def __init__(self, strategy_id=None, log_events=True, log_commands=True):
        self.strategy_id = strategy_id
        self.log_events = log_events
        self.log_commands = log_commands

class CommandStrategy(Strategy):
    def __init__(self, config):
        super().__init__(config)

    def on_start(self):
        RESULTS["strategy_start"] += 1

class FailingStrategy(CommandStrategy):
    def on_start(self):
        raise RuntimeError("simulated strategy start failure")
"#,
        )
        .expect("python test code should be valid CString");

        py.run(code.as_c_str(), Some(&module.dict()), None)
            .expect("test importables module should load");

        let sys_modules = py
            .import("sys")
            .expect("sys should import")
            .getattr("modules")
            .expect("sys.modules should exist");
        sys_modules
            .set_item(module_name, module)
            .expect("test module should register");
    }

    #[rstest]
    #[cfg(not(feature = "python"))]
    fn test_controller_rejects_importable_create_commands() {
        let (trader, controller_id) = create_running_controller();
        let controller_actor_id = controller_id.inner();

        let mut controller = try_get_actor_unchecked::<Controller>(&controller_actor_id).unwrap();
        let actor_config = ImportableActorConfig {
            actor_path: "tests.actors:Actor".to_string(),
            config_path: "tests.actors:ActorConfig".to_string(),
            config: HashMap::new(),
        };
        let strategy_config = ImportableStrategyConfig {
            strategy_path: "tests.strategies:Strategy".to_string(),
            config_path: "tests.strategies:StrategyConfig".to_string(),
            config: HashMap::new(),
        };

        let actor_result = controller.execute(
            CreateActor::new(actor_config, true, UUID4::new(), UnixNanos::default()).into(),
        );
        let strategy_result = controller.execute(
            CreateStrategy::new(strategy_config, true, UUID4::new(), UnixNanos::default()).into(),
        );

        assert_eq!(
            actor_result.unwrap_err().to_string(),
            "CreateActor command for importable actor 'tests.actors:Actor' is not supported by the Rust controller"
        );
        assert_eq!(
            strategy_result.unwrap_err().to_string(),
            "CreateStrategy command for importable strategy 'tests.strategies:Strategy' is not supported by the Rust controller"
        );

        drop(controller);
        trader.borrow_mut().stop().unwrap();
        trader.borrow_mut().dispose_components().unwrap();
    }

    #[rstest]
    #[cfg(feature = "python")]
    fn test_controller_creates_importable_actor_and_strategy_commands() {
        Python::initialize();

        let module_name = "test_system_controller_importables";
        Python::attach(|py| install_controller_importables_module(py, module_name));

        let (trader, controller_id) = create_running_controller();
        let controller_actor_id = controller_id.inner();
        let actor_id = ActorId::from("CommandActor-001");
        let strategy_id = StrategyId::from("CommandStrategy-001");

        {
            let mut controller = try_get_actor_unchecked::<Controller>(&controller_actor_id)
                .expect("controller should be registered");
            let actor_config = ImportableActorConfig {
                actor_path: format!("{module_name}:CommandActor"),
                config_path: format!("{module_name}:CommandActorConfig"),
                config: HashMap::from([(
                    "actor_id".to_string(),
                    serde_json::Value::String("CommandActor-001".to_string()),
                )]),
            };
            let strategy_config = ImportableStrategyConfig {
                strategy_path: format!("{module_name}:CommandStrategy"),
                config_path: format!("{module_name}:CommandStrategyConfig"),
                config: HashMap::from([(
                    "strategy_id".to_string(),
                    serde_json::Value::String("CommandStrategy-001".to_string()),
                )]),
            };

            controller
                .execute(
                    CreateActor::new(actor_config, false, UUID4::new(), UnixNanos::default())
                        .into(),
                )
                .unwrap();
            controller
                .execute(
                    CreateStrategy::new(strategy_config, true, UUID4::new(), UnixNanos::default())
                        .into(),
                )
                .unwrap();
        }

        assert!(trader.borrow().actor_ids().contains(&actor_id));
        assert!(trader.borrow().strategy_ids().contains(&strategy_id));

        assert_eq!(
            try_get_actor_unchecked::<PyDataActorInner>(&actor_id.inner())
                .unwrap()
                .state(),
            ComponentState::Ready
        );
        assert_eq!(
            try_get_actor_unchecked::<PyStrategyInner>(&strategy_id.inner())
                .unwrap()
                .state(),
            ComponentState::Running
        );

        Python::attach(|py| {
            let module = py.import(module_name).expect("test module should import");
            let results_obj = module.getattr("RESULTS").expect("RESULTS should exist");
            let results = results_obj
                .cast::<PyDict>()
                .expect("RESULTS should be a dict");
            assert_eq!(
                results
                    .get_item("actor_start")
                    .expect("actor_start lookup should not error")
                    .expect("actor_start should exist")
                    .extract::<usize>()
                    .expect("actor_start should extract"),
                0
            );
            assert_eq!(
                results
                    .get_item("strategy_start")
                    .expect("strategy_start lookup should not error")
                    .expect("strategy_start should exist")
                    .extract::<usize>()
                    .expect("strategy_start should extract"),
                1
            );
        });

        trader.borrow_mut().remove_actor(&actor_id).unwrap();
        trader.borrow_mut().stop().unwrap();
        trader.borrow_mut().dispose_components().unwrap();
    }

    #[rstest]
    #[cfg(feature = "python")]
    fn test_controller_stop_skips_unstarted_importable_components() {
        Python::initialize();

        let module_name = "test_system_controller_unstarted_components";
        Python::attach(|py| install_controller_importables_module(py, module_name));

        let (trader, controller_id) = create_running_controller();
        let controller_actor_id = controller_id.inner();
        let actor_id = ActorId::from("CommandActor-001");
        let strategy_id = StrategyId::from("CommandStrategy-001");

        {
            let mut controller = try_get_actor_unchecked::<Controller>(&controller_actor_id)
                .expect("controller should be registered");
            let actor_config = ImportableActorConfig {
                actor_path: format!("{module_name}:CommandActor"),
                config_path: format!("{module_name}:CommandActorConfig"),
                config: HashMap::from([(
                    "actor_id".to_string(),
                    serde_json::Value::String("CommandActor-001".to_string()),
                )]),
            };
            let strategy_config = ImportableStrategyConfig {
                strategy_path: format!("{module_name}:CommandStrategy"),
                config_path: format!("{module_name}:CommandStrategyConfig"),
                config: HashMap::from([(
                    "strategy_id".to_string(),
                    serde_json::Value::String("CommandStrategy-001".to_string()),
                )]),
            };

            controller
                .execute(
                    CreateActor::new(actor_config, false, UUID4::new(), UnixNanos::default())
                        .into(),
                )
                .unwrap();
            controller
                .execute(
                    CreateStrategy::new(strategy_config, false, UUID4::new(), UnixNanos::default())
                        .into(),
                )
                .unwrap();
        }

        assert_eq!(
            try_get_actor_unchecked::<PyDataActorInner>(&actor_id.inner())
                .unwrap()
                .state(),
            ComponentState::Ready
        );
        assert_eq!(
            try_get_actor_unchecked::<PyStrategyInner>(&strategy_id.inner())
                .unwrap()
                .state(),
            ComponentState::Ready
        );

        trader.borrow_mut().stop().unwrap();
        trader.borrow_mut().dispose_components().unwrap();
    }

    #[rstest]
    #[cfg(feature = "python")]
    fn test_controller_importable_strategy_tag_collision_does_not_register_orphan() {
        Python::initialize();

        let module_name = "test_system_controller_tag_collision";
        Python::attach(|py| install_controller_importables_module(py, module_name));

        let (trader, controller_id) = create_running_controller();
        let controller_actor_id = controller_id.inner();
        let existing_strategy_id = StrategyId::from("ExistingStrategy-001");
        let colliding_strategy_id = StrategyId::from("CommandStrategy-001");

        {
            let controller = try_get_actor_unchecked::<Controller>(&controller_actor_id)
                .expect("controller should be registered");
            controller
                .create_strategy(
                    TestStrategy::new(StrategyConfig {
                        strategy_id: Some(existing_strategy_id),
                        order_id_tag: Some("001".to_string()),
                        ..Default::default()
                    }),
                    false,
                )
                .unwrap();
        }

        let clock_count_before = trader.borrow().get_component_clocks().len();

        let result = {
            let mut controller = try_get_actor_unchecked::<Controller>(&controller_actor_id)
                .expect("controller should be registered");
            let strategy_config = ImportableStrategyConfig {
                strategy_path: format!("{module_name}:CommandStrategy"),
                config_path: format!("{module_name}:CommandStrategyConfig"),
                config: HashMap::from([(
                    "strategy_id".to_string(),
                    serde_json::Value::String("CommandStrategy-001".to_string()),
                )]),
            };

            controller.execute(
                CreateStrategy::new(strategy_config, false, UUID4::new(), UnixNanos::default())
                    .into(),
            )
        };

        assert_eq!(
            result.unwrap_err().to_string(),
            "Strategy order_id_tag conflict for '001', explicitly define unique order_id_tag values"
        );
        assert!(
            !trader
                .borrow()
                .strategy_ids()
                .contains(&colliding_strategy_id)
        );
        assert!(
            try_get_actor_unchecked::<PyStrategyInner>(&colliding_strategy_id.inner()).is_none()
        );
        assert_eq!(
            trader.borrow().get_component_clocks().len(),
            clock_count_before
        );

        trader
            .borrow_mut()
            .remove_strategy(&existing_strategy_id)
            .unwrap();
        trader.borrow_mut().stop().unwrap();
        trader.borrow_mut().dispose_components().unwrap();
    }

    #[rstest]
    #[cfg(feature = "python")]
    fn test_controller_importable_start_failure_rolls_back_registration() {
        Python::initialize();

        let module_name = "test_system_controller_start_failure";
        Python::attach(|py| install_controller_importables_module(py, module_name));

        let (trader, controller_id) = create_running_controller();
        let controller_actor_id = controller_id.inner();
        let actor_id = ActorId::from("FailingPyActor-001");
        let strategy_id = StrategyId::from("FailingPyStrategy-001");
        let clock_count_before = trader.borrow().get_component_clocks().len();

        let actor_result = {
            let mut controller = try_get_actor_unchecked::<Controller>(&controller_actor_id)
                .expect("controller should be registered");
            let actor_config = ImportableActorConfig {
                actor_path: format!("{module_name}:FailingActor"),
                config_path: format!("{module_name}:CommandActorConfig"),
                config: HashMap::from([(
                    "actor_id".to_string(),
                    serde_json::Value::String("FailingPyActor-001".to_string()),
                )]),
            };

            controller.execute(
                CreateActor::new(actor_config, true, UUID4::new(), UnixNanos::default()).into(),
            )
        };

        assert!(
            actor_result
                .unwrap_err()
                .to_string()
                .contains("simulated actor start failure")
        );
        assert!(!trader.borrow().actor_ids().contains(&actor_id));
        if let Some(actor) = try_get_actor_unchecked::<PyDataActorInner>(&actor_id.inner()) {
            assert_eq!(actor.state(), ComponentState::Disposed);
        }
        assert_eq!(
            trader.borrow().get_component_clocks().len(),
            clock_count_before
        );

        let strategy_result = {
            let mut controller = try_get_actor_unchecked::<Controller>(&controller_actor_id)
                .expect("controller should be registered");
            let strategy_config = ImportableStrategyConfig {
                strategy_path: format!("{module_name}:FailingStrategy"),
                config_path: format!("{module_name}:CommandStrategyConfig"),
                config: HashMap::from([(
                    "strategy_id".to_string(),
                    serde_json::Value::String("FailingPyStrategy-001".to_string()),
                )]),
            };

            controller.execute(
                CreateStrategy::new(strategy_config, true, UUID4::new(), UnixNanos::default())
                    .into(),
            )
        };

        assert!(
            strategy_result
                .unwrap_err()
                .to_string()
                .contains("simulated strategy start failure")
        );
        assert!(!trader.borrow().strategy_ids().contains(&strategy_id));
        if let Some(strategy) = try_get_actor_unchecked::<PyStrategyInner>(&strategy_id.inner()) {
            assert_eq!(strategy.state(), ComponentState::Disposed);
        }
        assert_eq!(
            trader.borrow().get_component_clocks().len(),
            clock_count_before
        );

        trader.borrow_mut().stop().unwrap();
        trader.borrow_mut().dispose_components().unwrap();
    }

    #[rstest]
    #[cfg(feature = "python")]
    fn test_controller_importable_malformed_paths_fail_without_mutation() {
        Python::initialize();

        let (trader, controller_id) = create_running_controller();
        let controller_actor_id = controller_id.inner();
        let clock_count_before = trader.borrow().get_component_clocks().len();

        let actor_result = {
            let mut controller = try_get_actor_unchecked::<Controller>(&controller_actor_id)
                .expect("controller should be registered");
            let actor_config = ImportableActorConfig {
                actor_path: "no_colon_here".to_string(),
                config_path: String::new(),
                config: HashMap::new(),
            };

            controller.execute(
                CreateActor::new(actor_config, false, UUID4::new(), UnixNanos::default()).into(),
            )
        };
        let strategy_result = {
            let mut controller = try_get_actor_unchecked::<Controller>(&controller_actor_id)
                .expect("controller should be registered");
            let strategy_config = ImportableStrategyConfig {
                strategy_path: "module:Class:Extra".to_string(),
                config_path: String::new(),
                config: HashMap::new(),
            };

            controller.execute(
                CreateStrategy::new(strategy_config, false, UUID4::new(), UnixNanos::default())
                    .into(),
            )
        };

        assert_eq!(
            actor_result.unwrap_err().to_string(),
            "actor_path must be in format 'module.path:ClassName'"
        );
        assert_eq!(
            strategy_result.unwrap_err().to_string(),
            "strategy_path must be in format 'module.path:ClassName'"
        );
        assert_eq!(trader.borrow().actor_ids(), vec![controller_id]);
        assert!(trader.borrow().strategy_ids().is_empty());
        assert_eq!(
            trader.borrow().get_component_clocks().len(),
            clock_count_before
        );

        trader.borrow_mut().stop().unwrap();
        trader.borrow_mut().dispose_components().unwrap();
    }

    #[rstest]
    #[cfg(feature = "python")]
    fn test_controller_importable_config_fallback_registers_actor() {
        Python::initialize();

        let module_name = "test_system_controller_config_fallback";
        Python::attach(|py| install_controller_importables_module(py, module_name));

        let (trader, controller_id) = create_running_controller();
        let controller_actor_id = controller_id.inner();
        let actor_id = ActorId::from("FallbackActor-001");

        {
            let mut controller = try_get_actor_unchecked::<Controller>(&controller_actor_id)
                .expect("controller should be registered");
            let actor_config = ImportableActorConfig {
                actor_path: format!("{module_name}:FallbackActor"),
                config_path: format!("{module_name}:FallbackActorConfig"),
                config: HashMap::from([(
                    "actor_id".to_string(),
                    serde_json::Value::String("FallbackActor-001".to_string()),
                )]),
            };

            controller
                .execute(
                    CreateActor::new(actor_config, false, UUID4::new(), UnixNanos::default())
                        .into(),
                )
                .unwrap();
        }

        assert!(trader.borrow().actor_ids().contains(&actor_id));
        assert_eq!(
            try_get_actor_unchecked::<PyDataActorInner>(&actor_id.inner())
                .unwrap()
                .state(),
            ComponentState::Ready
        );

        Python::attach(|py| {
            let module = py.import(module_name).expect("test module should import");
            let results_obj = module.getattr("RESULTS").expect("RESULTS should exist");
            let results = results_obj
                .cast::<PyDict>()
                .expect("RESULTS should be a dict");
            assert_eq!(
                results
                    .get_item("fallback_post_init")
                    .expect("fallback_post_init lookup should not error")
                    .expect("fallback_post_init should exist")
                    .extract::<usize>()
                    .expect("fallback_post_init should extract"),
                1
            );
            assert!(
                results
                    .get_item("fallback_post_init_seen")
                    .expect("fallback_post_init_seen lookup should not error")
                    .expect("fallback_post_init_seen should exist")
                    .extract::<bool>()
                    .expect("fallback_post_init_seen should extract")
            );
            assert_eq!(
                results
                    .get_item("fallback_actor_id")
                    .expect("fallback_actor_id lookup should not error")
                    .expect("fallback_actor_id should exist")
                    .extract::<String>()
                    .expect("fallback_actor_id should extract"),
                "FallbackActor-001"
            );
        });

        trader.borrow_mut().remove_actor(&actor_id).unwrap();
        trader.borrow_mut().stop().unwrap();
        trader.borrow_mut().dispose_components().unwrap();
    }

    #[rstest]
    fn test_controller_manages_actor_lifecycle_by_message() {
        let (trader, controller_id) = create_running_controller();
        let controller_actor_id = controller_id.inner();

        let actor_id = {
            let controller = try_get_actor_unchecked::<Controller>(&controller_actor_id).unwrap();
            controller
                .create_actor(
                    TestDataActor::new(DataActorConfig {
                        actor_id: Some(ActorId::from("TestActor-001")),
                        ..Default::default()
                    }),
                    false,
                )
                .unwrap()
        };

        assert!(trader.borrow().actor_ids().contains(&actor_id));

        Controller::send(&start_actor_command(actor_id)).unwrap();
        let actor_registry_id = actor_id.inner();
        assert_eq!(
            try_get_actor_unchecked::<TestDataActor>(&actor_registry_id)
                .unwrap()
                .state(),
            ComponentState::Running
        );

        Controller::send(&stop_actor_command(actor_id)).unwrap();
        assert_eq!(
            try_get_actor_unchecked::<TestDataActor>(&actor_registry_id)
                .unwrap()
                .state(),
            ComponentState::Stopped
        );

        Controller::send(&remove_actor_command(actor_id)).unwrap();
        assert!(!trader.borrow().actor_ids().contains(&actor_id));

        trader.borrow_mut().stop().unwrap();
        trader.borrow_mut().dispose_components().unwrap();
    }

    #[rstest]
    fn test_controller_manages_strategy_lifecycle_and_exit_market() {
        let (trader, controller_id) = create_running_controller();
        let controller_actor_id = controller_id.inner();

        let strategy_id = {
            let controller = try_get_actor_unchecked::<Controller>(&controller_actor_id).unwrap();
            controller
                .create_strategy(
                    TestStrategy::new(StrategyConfig {
                        strategy_id: Some(StrategyId::from("TestStrategy-001")),
                        order_id_tag: Some("001".to_string()),
                        ..Default::default()
                    }),
                    false,
                )
                .unwrap()
        };

        assert!(trader.borrow().strategy_ids().contains(&strategy_id));

        Controller::send(&start_strategy_command(strategy_id)).unwrap();
        let strategy_registry_id = strategy_id.inner();
        assert_eq!(
            try_get_actor_unchecked::<TestStrategy>(&strategy_registry_id)
                .unwrap()
                .state(),
            ComponentState::Running
        );

        Controller::send(&ControllerCommand::ExitMarket(strategy_id)).unwrap();
        assert!(
            try_get_actor_unchecked::<TestStrategy>(&strategy_registry_id)
                .unwrap()
                .is_exiting()
        );

        Controller::send(&stop_strategy_command(strategy_id)).unwrap();
        let strategy = try_get_actor_unchecked::<TestStrategy>(&strategy_registry_id).unwrap();
        assert_eq!(strategy.state(), ComponentState::Stopped);
        assert!(!strategy.is_exiting());
        drop(strategy);

        Controller::send(&remove_strategy_command(strategy_id)).unwrap();
        assert!(!trader.borrow().strategy_ids().contains(&strategy_id));

        trader.borrow_mut().stop().unwrap();
        trader.borrow_mut().dispose_components().unwrap();
    }

    fn create_running_strategy(controller_id: ActorId, strategy_id: &str) -> StrategyId {
        let controller = try_get_actor_unchecked::<Controller>(&controller_id.inner()).unwrap();
        controller
            .create_strategy(
                TestStrategy::new(StrategyConfig {
                    strategy_id: Some(StrategyId::from(strategy_id)),
                    ..Default::default()
                }),
                true,
            )
            .unwrap()
    }

    /// Submits one order, then a list of two, and returns the IDs the order factory generated.
    fn submit_order_and_list(strategy_id: StrategyId) -> (Vec<ClientOrderId>, OrderListId) {
        let mut strategy = try_get_actor_unchecked::<TestStrategy>(&strategy_id.inner()).unwrap();
        let orders = [(); 3].map(|()| {
            strategy
                .order_factory()
                .market()
                .instrument_id(InstrumentId::from("AUD/USD.SIM"))
                .order_side(OrderSide::Buy)
                .quantity(Quantity::from(1))
                .call()
        });

        let client_order_ids = orders
            .iter()
            .map(Order::client_order_id)
            .collect::<Vec<_>>();
        let [single, first, second] = orders;

        strategy.submit_order(single, None, None, None).unwrap();
        strategy
            .submit_order_list(vec![first, second], None, None, None)
            .unwrap();

        let order_list_id = strategy
            .core
            .cache_ref()
            .order(&client_order_ids[1])
            .unwrap()
            .order_list_id()
            .unwrap();

        (client_order_ids, order_list_id)
    }

    #[rstest]
    #[case::same_second(1, false)]
    #[case::later_second(2, false)]
    #[case::cold_restart_same_second(1, true)]
    #[case::cold_restart_later_second(2, true)]
    fn test_controller_strategy_replacement_skips_cached_order_ids(
        #[case] second: u64,
        #[case] cold_restart: bool,
    ) {
        let mut cache = Rc::new(RefCell::new(Cache::default()));
        let (mut trader, mut controller_id) = create_running_controller_with_cache(cache.clone());
        let strategy_id = create_running_strategy(controller_id, "TestStrategy-001");
        let other_id = create_running_strategy(controller_id, "TestStrategy-002");
        let (original_ids, original_list_id) = submit_order_and_list(strategy_id);
        let (other_ids, other_list_id) = submit_order_and_list(other_id);

        let original_orders = original_ids
            .iter()
            .map(|id| cache.borrow().order_owned(id).unwrap())
            .collect::<Vec<_>>();

        if cold_restart {
            trader.borrow_mut().stop().unwrap();
            trader.borrow_mut().dispose_components().unwrap();

            let mut restored = Cache::default();

            for client_order_id in original_ids.iter().chain(&other_ids) {
                let order = cache.borrow().order_owned(client_order_id).unwrap();
                restored.add_order(order, None, None, false).unwrap();
            }

            for order_list in cache.borrow().order_lists(None, None, None, None) {
                restored.add_order_list(order_list.clone()).unwrap();
            }

            cache = Rc::new(RefCell::new(restored));
            (trader, controller_id) = create_running_controller_with_cache(cache.clone());
        } else {
            Controller::send(&stop_strategy_command(strategy_id)).unwrap();
            Controller::send(&remove_strategy_command(strategy_id)).unwrap();
        }

        assert_eq!(
            create_running_strategy(controller_id, "TestStrategy-001"),
            strategy_id
        );
        try_get_actor_unchecked::<TestStrategy>(&strategy_id.inner())
            .unwrap()
            .core
            .clock_mut()
            .as_any_mut()
            .downcast_mut::<VirtualClock>()
            .unwrap()
            .set_time(UnixNanos::from(second * 1_000_000_000));
        let (replacement_ids, replacement_list_id) = submit_order_and_list(strategy_id);

        let client_order_ids = |second: u64, tag: &str, sequences: [usize; 3]| {
            sequences
                .map(|n| ClientOrderId::from(format!("O-19700101-00000{second}-001-{tag}-{n}")))
                .to_vec()
        };

        let order_list_id = |second: u64, tag: &str, n: usize| {
            OrderListId::from(format!("OL-19700101-00000{second}-001-{tag}-{n}").as_str())
        };

        let cache = cache.borrow();

        assert_eq!(original_ids, client_order_ids(1, "001", [1, 2, 3]));
        assert_eq!(original_list_id, order_list_id(1, "001", 1));
        assert_eq!(other_ids, client_order_ids(1, "002", [1, 2, 3]));
        assert_eq!(other_list_id, order_list_id(1, "002", 1));
        assert_eq!(replacement_ids, client_order_ids(second, "001", [4, 5, 6]));
        assert_eq!(replacement_list_id, order_list_id(second, "001", 2));
        assert_eq!(cache.orders_total_count(None, None, None, None, None), 9);

        for original in &original_orders {
            let cached = cache.order(&original.client_order_id()).unwrap();
            assert_eq!(cached.events(), original.events());
        }

        assert_eq!(
            cache
                .order_list(&original_list_id)
                .unwrap()
                .client_order_ids,
            original_ids[1..]
        );
        assert_eq!(
            cache
                .order_list(&replacement_list_id)
                .unwrap()
                .client_order_ids,
            replacement_ids[1..]
        );
        drop(cache);

        trader.borrow_mut().stop().unwrap();
        trader.borrow_mut().dispose_components().unwrap();
    }

    #[cfg(feature = "python")]
    #[rstest]
    fn test_controller_importable_strategy_replacement_skips_cached_order_ids() {
        Python::initialize();

        let module_name = "test_system_controller_order_ids";
        Python::attach(|py| {
            install_controller_importables_module(py, module_name);
            let module = py.import(module_name).unwrap();
            module
                .setattr("InstrumentId", py.get_type::<InstrumentId>())
                .unwrap();
            module
                .setattr("OrderSide", py.get_type::<OrderSide>())
                .unwrap();
            module
                .setattr("Quantity", py.get_type::<Quantity>())
                .unwrap();
            let code = CString::new(
                r#"
RESULTS["client_order_ids"] = []
RESULTS["order_list_ids"] = []

class OrderingStrategy(CommandStrategy):
    def on_start(self):
        orders = [
            self.order_factory.market(
                InstrumentId.from_str("AUD/USD.SIM"),
                OrderSide.BUY,
                Quantity.from_str("1"),
            )
            for _ in range(3)
        ]
        self.submit_order(orders[0])
        self.submit_order_list(orders[1:])
        cached = self.cache.order(orders[1].client_order_id)
        RESULTS["client_order_ids"].append([str(o.client_order_id) for o in orders])
        RESULTS["order_list_ids"].append(str(cached.order_list_id))
"#,
            )
            .unwrap();
            py.run(code.as_c_str(), Some(&module.dict()), None).unwrap();
        });

        let (trader, _) = create_running_controller();
        let strategy_id = StrategyId::from("OrderingStrategy-001");

        let strategy_config = ImportableStrategyConfig {
            strategy_path: format!("{module_name}:OrderingStrategy"),
            config_path: format!("{module_name}:CommandStrategyConfig"),
            config: HashMap::from([(
                "strategy_id".to_string(),
                serde_json::Value::String(strategy_id.to_string()),
            )]),
        };

        for _ in 0..2 {
            Controller::send(
                &CreateStrategy::new(
                    strategy_config.clone(),
                    true,
                    UUID4::new(),
                    UnixNanos::default(),
                )
                .into(),
            )
            .unwrap();
            Controller::send(&stop_strategy_command(strategy_id)).unwrap();
            Controller::send(&remove_strategy_command(strategy_id)).unwrap();
        }

        let (client_order_ids, order_list_ids) = Python::attach(|py| {
            let results = py.import(module_name).unwrap().getattr("RESULTS").unwrap();

            (
                results
                    .get_item("client_order_ids")
                    .unwrap()
                    .extract::<Vec<Vec<String>>>()
                    .unwrap(),
                results
                    .get_item("order_list_ids")
                    .unwrap()
                    .extract::<Vec<String>>()
                    .unwrap(),
            )
        });

        assert_eq!(
            client_order_ids,
            [[1, 2, 3], [4, 5, 6]]
                .map(|sequences| sequences.map(|n| format!("O-19700101-000001-001-001-{n}")))
        );
        assert_eq!(
            order_list_ids,
            [1, 2].map(|n| format!("OL-19700101-000001-001-001-{n}"))
        );

        trader.borrow_mut().stop().unwrap();
        trader.borrow_mut().dispose_components().unwrap();
    }

    #[rstest]
    fn test_controller_create_actor_rolls_back_on_start_failure() {
        let (trader, controller_id) = create_running_controller();
        let controller_actor_id = controller_id.inner();
        let actor_id = ActorId::from("FailingActor-001");

        let result = {
            let controller = try_get_actor_unchecked::<Controller>(&controller_actor_id).unwrap();
            controller.create_actor(
                FailingStartActor::new(DataActorConfig {
                    actor_id: Some(actor_id),
                    ..Default::default()
                }),
                true,
            )
        };

        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Simulated actor start failure")
        );
        assert!(!trader.borrow().actor_ids().contains(&actor_id));
        if let Some(actor) = try_get_actor_unchecked::<FailingStartActor>(&actor_id.inner()) {
            assert_eq!(actor.state(), ComponentState::Disposed);
        }

        trader.borrow_mut().stop().unwrap();
        trader.borrow_mut().dispose_components().unwrap();
    }

    #[rstest]
    fn test_controller_create_strategy_rolls_back_on_start_failure() {
        let (trader, controller_id) = create_running_controller();
        let controller_actor_id = controller_id.inner();
        let strategy_id = StrategyId::from("FailingStrategy-001");

        let result = {
            let controller = try_get_actor_unchecked::<Controller>(&controller_actor_id).unwrap();
            controller.create_strategy(
                FailingStartStrategy::new(StrategyConfig {
                    strategy_id: Some(strategy_id),
                    order_id_tag: Some("001".to_string()),
                    ..Default::default()
                }),
                true,
            )
        };

        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Simulated strategy start failure")
        );
        assert!(!trader.borrow().strategy_ids().contains(&strategy_id));

        if let Some(strategy) =
            try_get_actor_unchecked::<FailingStartStrategy>(&strategy_id.inner())
        {
            assert_eq!(strategy.state(), ComponentState::Disposed);
        }

        trader.borrow_mut().stop().unwrap();
        trader.borrow_mut().dispose_components().unwrap();
    }

    #[rstest]
    fn test_controller_exit_market_allows_reentrant_controller_commands(
        #[values(false, true)] queued: bool,
        #[values(false, true)] shutdown: bool,
    ) {
        let (trader, controller_id) = create_running_controller();
        let controller_actor_id = controller_id.inner();

        let target_actor_id = {
            let controller = try_get_actor_unchecked::<Controller>(&controller_actor_id).unwrap();
            controller
                .create_actor(
                    TestDataActor::new(DataActorConfig {
                        actor_id: Some(ActorId::from("TargetActor-001")),
                        ..Default::default()
                    }),
                    true,
                )
                .unwrap()
        };

        let strategy_id = {
            let controller = try_get_actor_unchecked::<Controller>(&controller_actor_id).unwrap();
            controller
                .create_strategy(
                    ReentrantExitStrategy::new(
                        StrategyConfig {
                            strategy_id: Some(StrategyId::from("ReentrantStrategy-001")),
                            manage_stop: shutdown,
                            order_id_tag: Some("001".to_string()),
                            ..Default::default()
                        },
                        target_actor_id,
                    ),
                    false,
                )
                .unwrap()
        };

        Controller::send(&start_strategy_command(strategy_id)).unwrap();
        let queued_delivery = queued.then(QueuedCallbackScope::enter);

        let sent = if shutdown {
            Trader::begin_shutdown(&trader)
        } else {
            let _outer = trader.borrow();
            Controller::send(&ControllerCommand::ExitMarket(strategy_id))
        };

        drop(queued_delivery);
        sent.unwrap();

        let target_actor =
            try_get_actor_unchecked::<TestDataActor>(&target_actor_id.inner()).unwrap();
        assert_eq!(target_actor.state(), ComponentState::Stopped);
        drop(target_actor);
        assert!(
            try_get_actor_unchecked::<ReentrantExitStrategy>(&strategy_id.inner())
                .unwrap()
                .is_exiting()
        );

        if shutdown {
            Trader::finish_shutdown(&trader, false).unwrap();
            trader.borrow_mut().dispose_components().unwrap();
            return;
        }

        Controller::send(&stop_strategy_command(strategy_id)).unwrap();
        Controller::send(&remove_strategy_command(strategy_id)).unwrap();
        Controller::send(&remove_actor_command(target_actor_id)).unwrap();
        trader.borrow_mut().stop().unwrap();
        trader.borrow_mut().dispose_components().unwrap();
    }

    #[rstest]
    #[case::queued(true, false, ComponentState::Running)]
    #[case::queued_and_held(true, true, ComponentState::Ready)]
    #[case::synchronous(false, false, ComponentState::Running)]
    fn test_controller_endpoint_rejects_a_held_controller_under_queued_delivery(
        #[case] queued: bool,
        #[case] held: bool,
        #[case] expected: ComponentState,
    ) {
        let (trader, controller_id) = create_running_controller();
        let controller_actor_id = controller_id.inner();

        let actor_id = {
            let controller = try_get_actor_unchecked::<Controller>(&controller_actor_id).unwrap();
            controller
                .create_actor(
                    TestDataActor::new(DataActorConfig {
                        actor_id: Some(ActorId::from("TestActor-001")),
                        ..Default::default()
                    }),
                    false,
                )
                .unwrap()
        };

        let command = start_actor_command(actor_id);
        let entry = ActorEntry::<Controller>::find(&controller_actor_id).unwrap();

        let queued_delivery = queued.then(QueuedCallbackScope::enter);

        // Only a checked step can be held across the call without aliasing its reference
        let sent = if held {
            entry.step(|_| Controller::send(&command)).unwrap()
        } else {
            Controller::send(&command)
        };

        let state = component_state(&actor_id.inner());
        drop(queued_delivery);

        sent.unwrap();
        assert_eq!(state.unwrap(), expected);

        trader.borrow_mut().stop().unwrap();
        trader.borrow_mut().dispose_components().unwrap();
    }

    #[rstest]
    fn test_controller_send_fails_after_controller_stop() {
        let (trader, _) = create_running_controller();

        trader.borrow_mut().stop().unwrap();

        let result = Controller::send(&stop_actor_command(ActorId::from("AnyActor-001")));
        assert!(result.is_err());
        assert_eq!(
            result.unwrap_err().to_string(),
            "Controller execute endpoint 'Controller.execute' not registered"
        );

        trader.borrow_mut().dispose_components().unwrap();
    }

    #[rstest]
    fn test_controller_lifecycle_actions_release_trader_borrow_and_publish_state() {
        let (trader, controller_id) = create_running_controller();
        let controller_actor_id = controller_id.inner();

        let actor_id = ActorId::from("ControllerActor-001");
        let strategy_id = StrategyId::from("ControllerStrat-001");

        let observed = Rc::new(RefCell::new(
            Vec::<(Ustr, ComponentState, ComponentState)>::new(),
        ));

        let observed_sink = observed.clone();
        let trader_reader = trader.clone();
        msgbus::subscribe_any(
            MessagingSwitchboard::component_state_changed_pattern(None),
            ShareableMessageHandler::from_typed(move |event: &ComponentStateChanged| {
                let trader_state = trader_reader.borrow().state();
                observed_sink
                    .borrow_mut()
                    .push((event.component_id, event.state, trader_state));
            }),
            None,
        );

        {
            let controller = try_get_actor_unchecked::<Controller>(&controller_actor_id).unwrap();
            controller
                .create_actor(
                    TestDataActor::new(DataActorConfig {
                        actor_id: Some(actor_id),
                        ..Default::default()
                    }),
                    false,
                )
                .unwrap();

            controller
                .create_strategy(
                    TestStrategy::new(StrategyConfig {
                        strategy_id: Some(strategy_id),
                        ..Default::default()
                    }),
                    false,
                )
                .unwrap();

            controller.start_actor(&actor_id).unwrap();
            controller.stop_actor(&actor_id).unwrap();
            controller.remove_actor(&actor_id).unwrap();

            controller.start_strategy(&strategy_id).unwrap();
            controller.stop_strategy(&strategy_id).unwrap();
            controller.remove_strategy(&strategy_id).unwrap();
        }

        Trader::stop_with_callbacks(&trader).unwrap();

        let events = observed.borrow();
        assert!(events.contains(&(
            actor_id.inner(),
            ComponentState::Ready,
            ComponentState::Running
        )));
        assert!(events.contains(&(
            strategy_id.inner(),
            ComponentState::Ready,
            ComponentState::Running
        )));
        assert!(events.contains(&(
            actor_id.inner(),
            ComponentState::Running,
            ComponentState::Running
        )));
        assert!(events.contains(&(
            actor_id.inner(),
            ComponentState::Disposed,
            ComponentState::Running
        )));
        assert!(events.contains(&(
            strategy_id.inner(),
            ComponentState::Stopping,
            ComponentState::Running
        )));
        assert!(events.contains(&(
            strategy_id.inner(),
            ComponentState::Disposed,
            ComponentState::Running
        )));
        assert!(events.contains(&(
            controller_actor_id,
            ComponentState::Stopping,
            ComponentState::Stopping
        )));
        assert!(events.contains(&(
            controller_actor_id,
            ComponentState::Stopped,
            ComponentState::Stopping
        )));
        drop(events);

        Trader::dispose_with_callbacks(&trader).unwrap();
    }

    #[rstest]
    fn test_controller_create_actor_start_true_tolerates_ready_subscriber_start() {
        use nautilus_model::identifiers::ComponentId;

        let (trader, controller_id) = create_running_controller();
        let auto_actor_id = ActorId::from("AutoStartReadyActor-001");
        let trader_handle = trader.clone();
        msgbus::subscribe_any(
            MessagingSwitchboard::component_state_changed_pattern(Some(ComponentId::from(
                auto_actor_id,
            ))),
            ShareableMessageHandler::from_typed(move |event: &ComponentStateChanged| {
                if event.state == ComponentState::Ready {
                    Trader::start_actor_with_callbacks(&trader_handle, auto_actor_id).unwrap();
                }
            }),
            None,
        );

        {
            let controller = try_get_actor_unchecked::<Controller>(&controller_id.inner()).unwrap();
            controller
                .create_actor(
                    TestDataActor::new(DataActorConfig {
                        actor_id: Some(auto_actor_id),
                        ..Default::default()
                    }),
                    true,
                )
                .unwrap();
        }

        assert!(trader.borrow().actor_ids().contains(&auto_actor_id));
        assert_eq!(
            component_state(&auto_actor_id.inner()).unwrap(),
            ComponentState::Running
        );
        Trader::stop_with_callbacks(&trader).unwrap();
        Trader::dispose_with_callbacks(&trader).unwrap();
    }

    #[rstest]
    fn test_controller_create_start_true_does_not_start_replacement_actor_or_strategy() {
        use std::cell::Cell;

        use nautilus_model::identifiers::ComponentId;

        let (trader, controller_id) = create_running_controller();
        let actor_id = ActorId::from("ReplacedActor-001");
        let strategy_id = StrategyId::from("ReplacedStrategy-001");

        let replaced_actor = Rc::new(Cell::new(false));
        let replaced_actor_cb = replaced_actor.clone();
        msgbus::subscribe_any(
            MessagingSwitchboard::component_state_changed_pattern(Some(ComponentId::from(
                actor_id,
            ))),
            ShareableMessageHandler::from_typed(move |event: &ComponentStateChanged| {
                if event.state == ComponentState::Ready && !replaced_actor_cb.get() {
                    replaced_actor_cb.set(true);
                    let controller =
                        try_get_actor_unchecked::<Controller>(&controller_id.inner()).unwrap();
                    controller.remove_actor(&actor_id).unwrap();
                    controller
                        .create_actor(
                            TestDataActor::new(DataActorConfig {
                                actor_id: Some(actor_id),
                                ..Default::default()
                            }),
                            false,
                        )
                        .unwrap();
                }
            }),
            None,
        );

        let replaced_strategy = Rc::new(Cell::new(false));
        let replaced_strategy_cb = replaced_strategy.clone();
        msgbus::subscribe_any(
            MessagingSwitchboard::component_state_changed_pattern(Some(ComponentId::from(
                strategy_id,
            ))),
            ShareableMessageHandler::from_typed(move |event: &ComponentStateChanged| {
                if event.state == ComponentState::Ready && !replaced_strategy_cb.get() {
                    replaced_strategy_cb.set(true);
                    let controller =
                        try_get_actor_unchecked::<Controller>(&controller_id.inner()).unwrap();
                    controller.remove_strategy(&strategy_id).unwrap();
                    controller
                        .create_strategy(
                            TestStrategy::new(StrategyConfig {
                                strategy_id: Some(strategy_id),
                                ..Default::default()
                            }),
                            false,
                        )
                        .unwrap();
                }
            }),
            None,
        );

        {
            let controller = try_get_actor_unchecked::<Controller>(&controller_id.inner()).unwrap();
            controller
                .create_actor(
                    TestDataActor::new(DataActorConfig {
                        actor_id: Some(actor_id),
                        ..Default::default()
                    }),
                    true,
                )
                .unwrap();

            controller
                .create_strategy(
                    TestStrategy::new(StrategyConfig {
                        strategy_id: Some(strategy_id),
                        ..Default::default()
                    }),
                    true,
                )
                .unwrap();
        }

        assert!(replaced_actor.get());
        assert!(replaced_strategy.get());
        assert_eq!(
            component_state(&actor_id.inner()).unwrap(),
            ComponentState::Ready
        );
        assert_eq!(
            component_state(&strategy_id.inner()).unwrap(),
            ComponentState::Ready
        );

        Trader::stop_with_callbacks(&trader).unwrap();
        Trader::dispose_with_callbacks(&trader).unwrap();
    }
}
