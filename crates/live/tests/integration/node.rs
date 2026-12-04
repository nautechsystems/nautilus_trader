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

//! Integration tests for `LiveNode` lifecycle and handle control.
//!
//! These tests use global logging state (one logger per process).
//! Run with cargo-nextest for process isolation, or use --test-threads=1.

use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    fmt::Debug,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use nautilus_common::{
    actor::{DataActor, DataActorCore, data_actor::DataActorConfig, registry::get_actor_unchecked},
    cache::CacheView,
    clients::{DataClient, ExecutionClient, ExecutionReportTask},
    clock::Clock,
    component::Component,
    enums::Environment,
    factories::{ClientConfig, DataClientFactory, ExecutionClientFactory},
    live::{
        LiveClock, dst,
        runner::{get_data_event_sender, get_exec_event_sender},
    },
    logging::{logger::LoggerConfig, logging_sync_to_disk, writer::FileWriterConfig},
    messages::{
        DataEvent, ExecutionEvent,
        execution::{
            GenerateFillReports, GenerateOrderStatusReport, GenerateOrderStatusReports,
            GeneratePositionStatusReports, QueryOrder, SubmitOrder, TradingCommand,
        },
        system::{QueueStateChanged, ShutdownSystem},
    },
    msgbus::{
        self, BusMessage, InstrumentSubscription, MessageBusExternalIngress, MessagingSwitchboard,
        ShareableMessageHandler, TypedHandler, switchboard, switchboard::get_instruments_pattern,
    },
    nautilus_actor,
    runner::{TimeEventMessage, TimeEventSender, get_time_event_sender},
    testing::{wait_until, wait_until_async},
    timer::{TimeEvent, TimeEventCallback},
};
use nautilus_core::{Params, UUID4, UnixNanos};
use nautilus_live::{
    builder::LiveNodeBuilder,
    config::{LiveExecutionEngineConfig, LiveNodeConfig},
    node::{LiveNode, LiveNodeHandle, NodeRunMode, NodeState},
    runner::{AsyncRunner, AsyncTimeEventSender},
};
use nautilus_model::{
    accounts::AccountAny,
    enums::{
        AccountType, LiquiditySide, OmsType, OrderSide, OrderStatus, OrderType, PositionSide,
        TimeInForce,
    },
    events::{OrderEventAny, account::state::AccountState},
    identifiers::{
        AccountId, ActorId, ClientId, ClientOrderId, ExecAlgorithmId, InstrumentId, PositionId,
        StrategyId, TradeId, TraderId, Venue, VenueOrderId,
    },
    instruments::{
        Instrument, InstrumentAny,
        stubs::{crypto_perpetual_ethusdt, currency_pair_btcusdt},
    },
    orders::{
        Order, OrderAny, OrderTestBuilder,
        stubs::{OrderFilledTestBuilder, TestOrderEventStubs},
    },
    position::Position,
    reports::{ExecutionMassStatus, FillReport, OrderStatusReport, PositionStatusReport},
    types::{AccountBalance, Currency, MarginBalance, Money, Price, Quantity},
};
use nautilus_trading::{
    ExecutionAlgorithmConfig, ExecutionAlgorithmCore, nautilus_execution_algorithm,
    nautilus_strategy,
    strategy::{Strategy, StrategyConfig, StrategyCore},
};
use parking_lot::Mutex;
use proptest::{
    prelude::*,
    test_runner::{Config as ProptestConfig, FileFailurePersistence, RngSeed},
};
use rstest::rstest;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;

mod dispatch;
mod external_msgbus;
mod lifecycle;
mod routing;

#[derive(Debug)]
struct TestActor {
    core: DataActorCore,
}

impl TestActor {
    fn new(config: DataActorConfig) -> Self {
        Self {
            core: DataActorCore::new(config),
        }
    }
}

impl DataActor for TestActor {}

nautilus_actor!(TestActor);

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
struct PositionStartupStrategy {
    core: StrategyCore,
    handle: LiveNodeHandle,
    quantity_on_start: Rc<Cell<Option<Decimal>>>,
}

impl DataActor for PositionStartupStrategy {
    fn on_start(&mut self) -> anyhow::Result<()> {
        let quantity = self
            .cache()
            .positions_open(None, None, None, None, None)
            .iter()
            .map(|position| position.signed_decimal_qty())
            .sum();
        self.quantity_on_start.set(Some(quantity));
        self.handle.stop();
        Ok(())
    }
}

nautilus_strategy!(PositionStartupStrategy);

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
        anyhow::bail!("simulated live node strategy start failure")
    }
}

nautilus_strategy!(FailingStartStrategy);

#[derive(Debug)]
struct StopOnStartStrategy {
    core: StrategyCore,
    handle: LiveNodeHandle,
    instrument_id: InstrumentId,
    stop_count: Arc<AtomicUsize>,
}

impl StopOnStartStrategy {
    fn new(
        config: StrategyConfig,
        handle: LiveNodeHandle,
        instrument_id: InstrumentId,
        stop_count: Arc<AtomicUsize>,
    ) -> Self {
        Self {
            core: StrategyCore::new(config),
            handle,
            instrument_id,
            stop_count,
        }
    }
}

impl DataActor for StopOnStartStrategy {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.handle.stop();
        Ok(())
    }

    fn on_stop(&mut self) -> anyhow::Result<()> {
        self.stop_count.fetch_add(1, Ordering::Relaxed);
        self.cancel_all_orders(self.instrument_id, None, None, true, None)
    }
}

nautilus_strategy!(StopOnStartStrategy);

#[derive(Debug)]
struct ClaimingTestStrategy {
    core: StrategyCore,
    external_order_instrument_ids: Vec<InstrumentId>,
}

impl ClaimingTestStrategy {
    fn new(strategy_id: StrategyId, instrument_id: InstrumentId) -> Self {
        let external_order_instrument_ids = vec![instrument_id];

        Self {
            core: StrategyCore::new(StrategyConfig {
                strategy_id: Some(strategy_id),
                external_order_instrument_ids: Some(external_order_instrument_ids.clone()),
                ..Default::default()
            }),
            external_order_instrument_ids,
        }
    }
}

impl DataActor for ClaimingTestStrategy {}

nautilus_strategy!(ClaimingTestStrategy, {
    fn external_order_instrument_ids(&self) -> Option<Vec<InstrumentId>> {
        Some(self.external_order_instrument_ids.clone())
    }
});

#[derive(Debug)]
struct TestExecutionAlgorithm {
    core: ExecutionAlgorithmCore,
}

impl TestExecutionAlgorithm {
    fn new(config: ExecutionAlgorithmConfig) -> Self {
        Self {
            core: ExecutionAlgorithmCore::new(config),
        }
    }
}

impl DataActor for TestExecutionAlgorithm {}

nautilus_execution_algorithm!(TestExecutionAlgorithm, {
    fn on_order(&mut self, _order: OrderAny) -> anyhow::Result<()> {
        Ok(())
    }
});

// -- LiveNode construction tests (require process isolation via nextest) --------------------------
// These tests initialize global logging state and require isolated processes.
// Run with: cargo nextest run -p nautilus-live --test integration node::

pub(crate) mod serial_tests {
    use super::{
        super::startup::{
            StartupActor, StartupMassStatusBehavior, StartupMassStatusClientState,
            StartupMassStatusExecutionClient, StartupMassStatusExecutionClientConfig,
            StartupMassStatusExecutionClientFactory, add_reconciliation_test_account,
        },
        *,
    };

    #[cfg(not(madsim))]
    mod reconciliation_bench;

    mod lifecycle;
    mod report_acceptance;
    mod startup;

    #[derive(Default)]
    struct FailingIngress {
        closed: bool,
    }

    impl MessageBusExternalIngress for FailingIngress {
        fn is_closed(&self) -> bool {
            self.closed
        }

        fn take_receiver(&mut self) -> anyhow::Result<tokio::sync::mpsc::Receiver<BusMessage>> {
            anyhow::bail!("external ingress receiver unavailable")
        }

        fn close(&mut self) {
            self.closed = true;
        }
    }

    #[derive(Clone, Debug, Default)]
    struct FailingDisconnectDataClientState {
        disconnect_attempted: Arc<AtomicBool>,
    }

    #[derive(Clone, Debug, Default)]
    struct LifecycleClientState {
        connected: Arc<AtomicBool>,
        connect_attempted: Arc<AtomicBool>,
        disconnect_attempted: Arc<AtomicBool>,
        stops: Arc<AtomicUsize>,
        disconnect_gate: Arc<Mutex<Option<tokio::sync::oneshot::Receiver<()>>>>,
    }

    #[derive(Clone, Copy, Debug)]
    enum LifecycleClientBehavior {
        Connects,
        ConnectFails(&'static str),
        ConnectPending,
        ReadinessPending,
        ConnectDelayedReadinessPending,
        DisconnectPending,
        DisconnectKeepsConnected,
    }

    struct FailingDisconnectDataClient {
        state: FailingDisconnectDataClientState,
    }

    struct LifecycleDataClient {
        client_id: ClientId,
        state: LifecycleClientState,
        behavior: LifecycleClientBehavior,
        stop_on_connect: Option<LiveNodeHandle>,
    }

    struct LifecycleExecutionClient {
        client_id: ClientId,
        state: LifecycleClientState,
        behavior: LifecycleClientBehavior,
    }

    impl FailingDisconnectDataClient {
        const CLIENT_ID: &'static str = "FAILING-DISCONNECT-DATA";

        fn new(state: FailingDisconnectDataClientState) -> Self {
            Self { state }
        }
    }

    #[derive(Debug)]
    struct FailingDisconnectDataClientConfig;

    #[derive(Debug)]
    struct LifecycleDataClientConfig;

    #[derive(Debug)]
    struct LifecycleExecutionClientConfig;

    impl ClientConfig for FailingDisconnectDataClientConfig {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    impl ClientConfig for LifecycleDataClientConfig {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    impl ClientConfig for LifecycleExecutionClientConfig {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    #[derive(Debug)]
    struct FailingDisconnectDataClientFactory {
        state: FailingDisconnectDataClientState,
    }

    #[derive(Debug)]
    struct LifecycleDataClientFactory {
        state: LifecycleClientState,
        behavior: LifecycleClientBehavior,
    }

    #[derive(Debug)]
    struct LifecycleExecutionClientFactory {
        state: LifecycleClientState,
        behavior: LifecycleClientBehavior,
    }

    impl FailingDisconnectDataClientFactory {
        fn new(state: FailingDisconnectDataClientState) -> Self {
            Self { state }
        }
    }

    impl LifecycleDataClientFactory {
        fn new(state: LifecycleClientState, behavior: LifecycleClientBehavior) -> Self {
            Self { state, behavior }
        }
    }

    impl LifecycleExecutionClientFactory {
        fn new(state: LifecycleClientState, behavior: LifecycleClientBehavior) -> Self {
            Self { state, behavior }
        }
    }

    impl DataClientFactory for FailingDisconnectDataClientFactory {
        fn create(
            &self,
            _name: &str,
            _config: &dyn ClientConfig,
            _cache: CacheView,
            _clock: Rc<RefCell<dyn Clock>>,
        ) -> anyhow::Result<Box<dyn DataClient>> {
            Ok(Box::new(FailingDisconnectDataClient::new(
                self.state.clone(),
            )))
        }

        fn name(&self) -> &'static str {
            "failing-disconnect-data"
        }

        fn config_type(&self) -> &'static str {
            stringify!(FailingDisconnectDataClientConfig)
        }
    }

    impl DataClientFactory for LifecycleDataClientFactory {
        fn create(
            &self,
            _name: &str,
            _config: &dyn ClientConfig,
            _cache: CacheView,
            _clock: Rc<RefCell<dyn Clock>>,
        ) -> anyhow::Result<Box<dyn DataClient>> {
            Ok(Box::new(LifecycleDataClient {
                client_id: ClientId::from("LIFECYCLE-DATA"),
                state: self.state.clone(),
                behavior: self.behavior,
                stop_on_connect: None,
            }))
        }

        fn name(&self) -> &'static str {
            "lifecycle-data"
        }

        fn config_type(&self) -> &'static str {
            stringify!(LifecycleDataClientConfig)
        }
    }

    impl ExecutionClientFactory for LifecycleExecutionClientFactory {
        fn create(
            &self,
            _trader_id: TraderId,
            _name: &str,
            _config: &dyn ClientConfig,
            _cache: CacheView,
            _clock: Rc<RefCell<dyn Clock>>,
        ) -> anyhow::Result<Box<dyn ExecutionClient>> {
            Ok(Box::new(LifecycleExecutionClient {
                client_id: ClientId::from("LIFECYCLE-EXEC"),
                state: self.state.clone(),
                behavior: self.behavior,
            }))
        }

        fn name(&self) -> &'static str {
            "lifecycle-exec"
        }

        fn config_type(&self) -> &'static str {
            stringify!(LifecycleExecutionClientConfig)
        }
    }

    #[async_trait(?Send)]
    impl DataClient for FailingDisconnectDataClient {
        fn client_id(&self) -> ClientId {
            ClientId::from(Self::CLIENT_ID)
        }

        fn venue(&self) -> Option<Venue> {
            None
        }

        fn start(&mut self) -> anyhow::Result<()> {
            Ok(())
        }

        fn stop(&mut self) -> anyhow::Result<()> {
            Ok(())
        }

        fn reset(&mut self) -> anyhow::Result<()> {
            Ok(())
        }

        fn dispose(&mut self) -> anyhow::Result<()> {
            Ok(())
        }

        fn is_connected(&self) -> bool {
            false
        }

        fn is_disconnected(&self) -> bool {
            true
        }

        async fn disconnect(&mut self) -> anyhow::Result<()> {
            self.state
                .disconnect_attempted
                .store(true, Ordering::Relaxed);
            anyhow::bail!("simulated data client disconnect failure")
        }
    }

    #[async_trait(?Send)]
    impl DataClient for LifecycleDataClient {
        fn client_id(&self) -> ClientId {
            self.client_id
        }

        fn venue(&self) -> Option<Venue> {
            None
        }

        fn start(&mut self) -> anyhow::Result<()> {
            Ok(())
        }

        fn stop(&mut self) -> anyhow::Result<()> {
            self.state.stops.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }

        fn reset(&mut self) -> anyhow::Result<()> {
            Ok(())
        }

        fn dispose(&mut self) -> anyhow::Result<()> {
            Ok(())
        }

        fn is_connected(&self) -> bool {
            self.state.connected.load(Ordering::Relaxed)
        }

        fn is_disconnected(&self) -> bool {
            !self.state.connected.load(Ordering::Relaxed)
        }

        async fn connect(&mut self) -> anyhow::Result<()> {
            self.state.connect_attempted.store(true, Ordering::Relaxed);

            match self.behavior {
                LifecycleClientBehavior::ConnectFails(error) => anyhow::bail!("{error}"),
                LifecycleClientBehavior::ConnectPending => {
                    std::future::pending::<anyhow::Result<()>>().await
                }
                LifecycleClientBehavior::ReadinessPending => Ok(()),
                LifecycleClientBehavior::ConnectDelayedReadinessPending => {
                    dst::time::sleep(Duration::from_millis(25)).await;
                    Ok(())
                }
                LifecycleClientBehavior::Connects
                | LifecycleClientBehavior::DisconnectPending
                | LifecycleClientBehavior::DisconnectKeepsConnected => {
                    self.state.connected.store(true, Ordering::Relaxed);

                    if let Some(handle) = &self.stop_on_connect {
                        handle.stop();
                    }

                    Ok(())
                }
            }
        }

        async fn disconnect(&mut self) -> anyhow::Result<()> {
            self.state
                .disconnect_attempted
                .store(true, Ordering::Relaxed);

            let gate = self.state.disconnect_gate.lock().take();
            if let Some(gate) = gate {
                gate.await?;
            }

            if matches!(self.behavior, LifecycleClientBehavior::DisconnectPending) {
                return std::future::pending::<anyhow::Result<()>>().await;
            }

            if matches!(
                self.behavior,
                LifecycleClientBehavior::DisconnectKeepsConnected
            ) {
                return Ok(());
            }

            self.state.connected.store(false, Ordering::Relaxed);
            Ok(())
        }
    }

    fn live_node_with_startup_mass_status_client(
        name: &str,
        config: LiveNodeConfig,
        behavior: StartupMassStatusBehavior,
    ) -> (LiveNode, StartupMassStatusClientState) {
        let state = StartupMassStatusClientState::default();
        let factory = StartupMassStatusExecutionClientFactory::new(state.clone(), behavior);

        let node = LiveNodeBuilder::from_config(config)
            .unwrap()
            .with_name(name)
            .add_exec_client(
                Some("startup-mass-status".to_string()),
                Box::new(factory),
                Box::new(StartupMassStatusExecutionClientConfig),
            )
            .unwrap()
            .build()
            .unwrap();

        (node, state)
    }

    #[rstest]
    fn test_execution_factory_receives_live_node_trader_id_and_clock() {
        let trader_id = TraderId::from("NODE-TRADER-001");

        let config = LiveNodeConfig {
            trader_id,
            ..Default::default()
        };

        let (node, state) = live_node_with_startup_mass_status_client(
            "TraderIdentityNode",
            config,
            StartupMassStatusBehavior::Unavailable,
        );

        assert_eq!(*state.factory_trader_id.lock(), Some(trader_id));
        assert_eq!(
            *state.factory_clock_id.lock(),
            Some(Rc::as_ptr(&node.kernel().clock()).cast::<()>() as usize),
        );
    }

    #[async_trait(?Send)]
    impl ExecutionClient for LifecycleExecutionClient {
        fn is_connected(&self) -> bool {
            self.state.connected.load(Ordering::Relaxed)
        }

        fn client_id(&self) -> ClientId {
            self.client_id
        }

        fn account_id(&self) -> AccountId {
            AccountId::from("LIFECYCLE-EXEC-001")
        }

        fn venue(&self) -> Venue {
            crypto_perpetual_ethusdt().id().venue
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
            self.state.stops.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }

        async fn connect(&mut self) -> anyhow::Result<()> {
            self.state.connect_attempted.store(true, Ordering::Relaxed);

            match self.behavior {
                LifecycleClientBehavior::ConnectFails(error) => anyhow::bail!("{error}"),
                LifecycleClientBehavior::ConnectPending => {
                    std::future::pending::<anyhow::Result<()>>().await
                }
                LifecycleClientBehavior::ReadinessPending => Ok(()),
                LifecycleClientBehavior::ConnectDelayedReadinessPending => {
                    dst::time::sleep(Duration::from_millis(25)).await;
                    Ok(())
                }
                LifecycleClientBehavior::Connects
                | LifecycleClientBehavior::DisconnectPending
                | LifecycleClientBehavior::DisconnectKeepsConnected => {
                    self.state.connected.store(true, Ordering::Relaxed);
                    Ok(())
                }
            }
        }

        async fn disconnect(&mut self) -> anyhow::Result<()> {
            self.state
                .disconnect_attempted
                .store(true, Ordering::Relaxed);

            if matches!(self.behavior, LifecycleClientBehavior::DisconnectPending) {
                return std::future::pending::<anyhow::Result<()>>().await;
            }

            if matches!(
                self.behavior,
                LifecycleClientBehavior::DisconnectKeepsConnected
            ) {
                return Ok(());
            }

            self.state.connected.store(false, Ordering::Relaxed);
            Ok(())
        }
    }

    fn live_node_with_lifecycle_clients(
        name: &str,
        data_behavior: LifecycleClientBehavior,
        exec_behavior: LifecycleClientBehavior,
    ) -> (LiveNode, LifecycleClientState, LifecycleClientState) {
        live_node_with_lifecycle_clients_timeout(
            name,
            data_behavior,
            exec_behavior,
            Duration::from_millis(50),
        )
    }

    fn live_node_with_lifecycle_clients_timeout(
        name: &str,
        data_behavior: LifecycleClientBehavior,
        exec_behavior: LifecycleClientBehavior,
        timeout_connection: Duration,
    ) -> (LiveNode, LifecycleClientState, LifecycleClientState) {
        let config = LiveNodeConfig {
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: false,
                ..Default::default()
            },
            delay_post_stop: Duration::ZERO,
            timeout_connection,
            timeout_disconnection: Duration::from_millis(50),
            ..Default::default()
        };

        let data_state = LifecycleClientState::default();
        let exec_state = LifecycleClientState::default();
        let node = LiveNodeBuilder::from_config(config)
            .unwrap()
            .with_name(name)
            .add_data_client(
                Some("lifecycle-data".to_string()),
                Box::new(LifecycleDataClientFactory::new(
                    data_state.clone(),
                    data_behavior,
                )),
                Box::new(LifecycleDataClientConfig),
            )
            .unwrap()
            .add_exec_client(
                Some("lifecycle-exec".to_string()),
                Box::new(LifecycleExecutionClientFactory::new(
                    exec_state.clone(),
                    exec_behavior,
                )),
                Box::new(LifecycleExecutionClientConfig),
            )
            .unwrap()
            .build()
            .unwrap();

        (node, data_state, exec_state)
    }

    #[derive(Clone, Debug, Default)]
    struct BlockingReportClientState {
        report_worker: Arc<AtomicBool>,
        report_cpu_ns: Arc<AtomicU64>,
        report_cpu_repeated: Arc<AtomicBool>,
        report_cpu_active: Arc<AtomicBool>,
        report_cpu_count: Arc<AtomicUsize>,
        report_collections_active: Arc<AtomicUsize>,
        report_collections_max: Arc<AtomicUsize>,
        report_thread: Arc<Mutex<Option<std::thread::ThreadId>>>,
        query_order_received: Arc<AtomicBool>,
        query_order_ids: Arc<Mutex<Vec<ClientOrderId>>>,
        bulk_order_report_requested: Arc<AtomicBool>,
        bulk_order_report_count: Arc<AtomicUsize>,
        fill_report_count: Arc<AtomicUsize>,
        fill_report_finish_ns: Arc<AtomicU64>,
        fill_report_finalizations: Arc<AtomicUsize>,
        fill_report_finish_busy_ns: Arc<AtomicU64>,
        fill_reports_finalized: Arc<Mutex<Vec<TradeId>>>,
        targeted_order_report_ids: Arc<Mutex<Vec<ClientOrderId>>>,
        targeted_order_reports_finalized: Arc<Mutex<Vec<ClientOrderId>>>,
        fill_report_error: Arc<AtomicBool>,
        position_report_requested: Arc<AtomicBool>,
        position_report_count: Arc<AtomicUsize>,
        position_reports_finalized: Arc<AtomicUsize>,
        position_reports_disposed: Arc<AtomicBool>,
        instrument_received: Arc<AtomicBool>,
        report_response_returned: Arc<AtomicBool>,
        order_report_finish_ns: Arc<AtomicU64>,
        order_report_finish_busy_ns: Arc<AtomicU64>,
        order_reports_finalized: Arc<Mutex<Vec<ClientOrderId>>>,
    }

    struct BlockingReportExecutionClient {
        connected: Cell<bool>,
        client_id: ClientId,
        account_id: AccountId,
        venue: Venue,
        state: BlockingReportClientState,
        instrument_subscription: Option<InstrumentSubscription>,
        fill_report_release: Option<Arc<tokio::sync::Notify>>,
        fill_report_responses: Arc<Mutex<VecDeque<Vec<FillReport>>>>,
        fill_reports_at_window_end: bool,
        order_reports: Vec<OrderStatusReport>,
        order_reports_complete: bool,
        block_every_second_order_report: bool,
        position_reports_complete: bool,
        position_reports: Vec<PositionStatusReport>,
        targeted_order_report: Option<OrderStatusReport>,
        block_every_second_targeted_report: bool,
        report_release: Option<Arc<tokio::sync::Notify>>,
        report_release_once: bool,
        targeted_report_release: Option<Arc<tokio::sync::Notify>>,
    }

    impl BlockingReportExecutionClient {
        fn new(factory: &BlockingReportExecutionClientFactory) -> Self {
            Self {
                connected: Cell::new(false),
                client_id: factory.client_id,
                account_id: factory.account_id,
                venue: factory.venue,
                state: factory.state.clone(),
                instrument_subscription: None,
                fill_report_release: factory.fill_report_release.clone(),
                fill_report_responses: factory.fill_report_responses.clone(),
                fill_reports_at_window_end: factory.fill_reports_at_window_end,
                order_reports: factory.order_reports.clone(),
                order_reports_complete: factory.order_reports_complete,
                block_every_second_order_report: factory.block_every_second_order_report,
                position_reports_complete: factory.position_reports_complete,
                position_reports: factory.position_reports.clone(),
                targeted_order_report: factory.targeted_order_report.clone(),
                block_every_second_targeted_report: factory.block_every_second_targeted_report,
                report_release: factory.report_release.clone(),
                report_release_once: factory.report_release_once,
                targeted_report_release: factory.targeted_report_release.clone(),
            }
        }
    }

    #[derive(Debug)]
    struct BlockingReportExecutionClientConfig;

    impl ClientConfig for BlockingReportExecutionClientConfig {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    #[derive(Debug)]
    struct BlockingReportExecutionClientFactory {
        client_id: ClientId,
        account_id: AccountId,
        venue: Venue,
        state: BlockingReportClientState,
        fill_report_release: Option<Arc<tokio::sync::Notify>>,
        fill_report_responses: Arc<Mutex<VecDeque<Vec<FillReport>>>>,
        order_reports: Vec<OrderStatusReport>,
        order_reports_complete: bool,
        block_every_second_order_report: bool,
        position_reports_complete: bool,
        position_reports: Vec<PositionStatusReport>,
        targeted_order_report: Option<OrderStatusReport>,
        block_every_second_targeted_report: bool,
        report_release: Option<Arc<tokio::sync::Notify>>,
        report_release_once: bool,
        targeted_report_release: Option<Arc<tokio::sync::Notify>>,
        fill_reports_at_window_end: bool,
    }

    impl BlockingReportExecutionClientFactory {
        fn new(
            query_order_received: Arc<AtomicBool>,
            blocking_order_report_requested: Arc<AtomicBool>,
            position_report_requested: Arc<AtomicBool>,
            instrument_received: Arc<AtomicBool>,
            report_release: Option<Arc<tokio::sync::Notify>>,
        ) -> Self {
            Self {
                client_id: ClientId::from("BLOCKING-REPORT"),
                account_id: AccountId::from("BLOCKING-REPORT-001"),
                venue: crypto_perpetual_ethusdt().id().venue,
                state: BlockingReportClientState {
                    query_order_received,
                    bulk_order_report_requested: blocking_order_report_requested,
                    position_report_requested,
                    instrument_received,
                    ..Default::default()
                },
                fill_report_release: None,
                fill_report_responses: Arc::new(Mutex::new(VecDeque::new())),
                fill_reports_at_window_end: false,
                order_reports: Vec::new(),
                order_reports_complete: false,
                block_every_second_order_report: false,
                position_reports_complete: false,
                position_reports: Vec::new(),
                targeted_order_report: None,
                block_every_second_targeted_report: false,
                report_release,
                report_release_once: false,
                targeted_report_release: None,
            }
        }

        fn configurable(
            client_id: ClientId,
            account_id: AccountId,
            state: BlockingReportClientState,
        ) -> Self {
            Self {
                client_id,
                account_id,
                venue: crypto_perpetual_ethusdt().id().venue,
                state,
                fill_report_release: None,
                fill_report_responses: Arc::new(Mutex::new(VecDeque::new())),
                fill_reports_at_window_end: false,
                order_reports: Vec::new(),
                order_reports_complete: false,
                block_every_second_order_report: false,
                position_reports_complete: false,
                position_reports: Vec::new(),
                targeted_order_report: None,
                block_every_second_targeted_report: false,
                report_release: None,
                report_release_once: false,
                targeted_report_release: None,
            }
        }

        fn with_order_reports(mut self, reports: Vec<OrderStatusReport>) -> Self {
            self.order_reports = reports;
            self.order_reports_complete = true;
            self
        }

        fn with_fill_report_responses(
            mut self,
            responses: impl IntoIterator<Item = Vec<FillReport>>,
            release: Option<Arc<tokio::sync::Notify>>,
        ) -> Self {
            self.fill_report_responses = Arc::new(Mutex::new(responses.into_iter().collect()));
            self.fill_report_release = release;
            self
        }

        fn with_fill_reports_at_window_end(mut self) -> Self {
            self.fill_reports_at_window_end = true;
            self
        }

        fn with_targeted_order_report(mut self, report: OrderStatusReport) -> Self {
            self.targeted_order_report = Some(report);
            self
        }

        fn with_targeted_report_release(mut self, release: Arc<tokio::sync::Notify>) -> Self {
            self.targeted_report_release = Some(release);
            self
        }

        fn with_position_reports(mut self, reports: Vec<PositionStatusReport>) -> Self {
            self.position_reports = reports;
            self.position_reports_complete = true;
            self
        }

        fn with_venue(mut self, venue: Venue) -> Self {
            self.venue = venue;
            self
        }

        fn with_position_reports_complete(mut self) -> Self {
            self.position_reports_complete = true;
            self
        }

        fn with_block_every_second_order_report(mut self) -> Self {
            self.block_every_second_order_report = true;
            self
        }

        fn with_block_every_second_targeted_report(mut self) -> Self {
            self.block_every_second_targeted_report = true;
            self
        }
    }

    impl ExecutionClientFactory for BlockingReportExecutionClientFactory {
        fn create(
            &self,
            _trader_id: TraderId,
            _name: &str,
            _config: &dyn ClientConfig,
            _cache: CacheView,
            _clock: Rc<RefCell<dyn Clock>>,
        ) -> anyhow::Result<Box<dyn ExecutionClient>> {
            Ok(Box::new(BlockingReportExecutionClient::new(self)))
        }

        fn name(&self) -> &'static str {
            "blocking-report"
        }

        fn config_type(&self) -> &'static str {
            stringify!(BlockingReportExecutionClientConfig)
        }
    }

    fn live_node_with_blocking_exec_client(
        name: &str,
        config: LiveNodeConfig,
        query_order_received: Arc<AtomicBool>,
        blocking_order_report_requested: Arc<AtomicBool>,
        position_report_requested: Arc<AtomicBool>,
        instrument_received: Arc<AtomicBool>,
        report_release: Option<Arc<tokio::sync::Notify>>,
    ) -> LiveNode {
        let factory = BlockingReportExecutionClientFactory::new(
            query_order_received,
            blocking_order_report_requested,
            position_report_requested,
            instrument_received,
            report_release,
        );

        LiveNodeBuilder::from_config(config)
            .unwrap()
            .with_name(name)
            .add_exec_client(
                Some("blocking-report".to_string()),
                Box::new(factory),
                Box::new(BlockingReportExecutionClientConfig),
            )
            .unwrap()
            .build()
            .unwrap()
    }

    #[async_trait(?Send)]
    impl ExecutionClient for BlockingReportExecutionClient {
        fn is_connected(&self) -> bool {
            self.connected.get()
        }

        fn client_id(&self) -> ClientId {
            self.client_id
        }

        fn account_id(&self) -> AccountId {
            self.account_id
        }

        fn venue(&self) -> Venue {
            self.venue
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
            let state = self.state.clone();
            let handler = TypedHandler::from(move |_: &InstrumentAny| {
                state.instrument_received.store(true, Ordering::Relaxed);
            });

            self.instrument_subscription = Some(InstrumentSubscription::new(
                get_instruments_pattern(self.venue),
                handler,
            ));
            Ok(())
        }

        fn stop(&mut self) -> anyhow::Result<()> {
            self.instrument_subscription.take();
            Ok(())
        }

        fn query_order(&self, cmd: QueryOrder) -> anyhow::Result<()> {
            self.state
                .query_order_received
                .store(true, Ordering::Relaxed);
            self.state.query_order_ids.lock().push(cmd.client_order_id);
            Ok(())
        }

        async fn connect(&mut self) -> anyhow::Result<()> {
            self.connected.set(true);
            Ok(())
        }

        async fn disconnect(&mut self) -> anyhow::Result<()> {
            self.connected.set(false);
            Ok(())
        }

        fn generate_order_status_reports_task(
            &self,
            _cmd: &GenerateOrderStatusReports,
        ) -> Option<ExecutionReportTask<Vec<OrderStatusReport>>> {
            self.state
                .report_worker
                .load(Ordering::Relaxed)
                .then(|| self.order_report_task())
        }

        async fn generate_order_status_reports(
            &self,
            _cmd: &GenerateOrderStatusReports,
        ) -> anyhow::Result<Vec<OrderStatusReport>> {
            let task = self.order_report_task();
            task.collection.await;
            (task.finish)()
        }

        fn generate_order_status_report_task(
            &self,
            cmd: &GenerateOrderStatusReport,
        ) -> Option<ExecutionReportTask<Option<OrderStatusReport>>> {
            self.state
                .report_worker
                .load(Ordering::Relaxed)
                .then(|| self.targeted_order_report_task(cmd))
        }

        async fn generate_order_status_report(
            &self,
            cmd: &GenerateOrderStatusReport,
        ) -> anyhow::Result<Option<OrderStatusReport>> {
            let task = self.targeted_order_report_task(cmd);
            task.collection.await;
            (task.finish)()
        }

        fn generate_fill_reports_task(
            &self,
            cmd: &GenerateFillReports,
        ) -> Option<ExecutionReportTask<Vec<FillReport>>> {
            self.state
                .report_worker
                .load(Ordering::Relaxed)
                .then(|| self.fill_report_task(cmd))
        }

        async fn generate_fill_reports(
            &self,
            cmd: GenerateFillReports,
        ) -> anyhow::Result<Vec<FillReport>> {
            let request_count = self.state.fill_report_count.fetch_add(1, Ordering::Relaxed) + 1;
            if request_count == 1
                && let Some(release) = &self.fill_report_release
            {
                release.notified().await;
            }

            let mut responses = self.fill_report_responses.lock();
            let mut reports = if responses.len() > 1 {
                responses.pop_front().unwrap()
            } else {
                responses.front().cloned().unwrap_or_default()
            };

            // Fills stamped before the query window's start are filtered out by
            // `fill_report_in_query_window` before any reconciliation runs, so a
            // test asserting fill application must respond inside the window.
            if self.fill_reports_at_window_end {
                let window_end = cmd.end.unwrap_or(cmd.ts_init);
                for report in &mut reports {
                    report.ts_event = window_end;
                    report.ts_init = window_end;
                }
            }

            self.state
                .report_response_returned
                .store(true, Ordering::Relaxed);
            Ok(reports)
        }

        fn generate_position_status_reports_task(
            &self,
            _cmd: &GeneratePositionStatusReports,
        ) -> Option<ExecutionReportTask<Vec<PositionStatusReport>>> {
            self.state
                .report_worker
                .load(Ordering::Relaxed)
                .then(|| self.position_report_task())
        }

        async fn generate_position_status_reports(
            &self,
            _cmd: &GeneratePositionStatusReports,
        ) -> anyhow::Result<Vec<PositionStatusReport>> {
            let task = self.position_report_task();
            task.collection.await;
            (task.finish)()
        }
    }

    impl BlockingReportExecutionClient {
        fn order_report_task(&self) -> ExecutionReportTask<Vec<OrderStatusReport>> {
            let state = self.state.clone();
            let block_every_second_order_report = self.block_every_second_order_report;
            let report_release = self.report_release.clone();
            let report_release_once = self.report_release_once;
            let order_reports_complete = self.order_reports_complete;
            let order_reports = self.order_reports.clone();
            let finish_state = self.state.clone();

            ExecutionReportTask::new(
                async move {
                    let _collection_guard = ReportCollectionGuard::new(state.clone());
                    state
                        .bulk_order_report_requested
                        .store(true, Ordering::Relaxed);
                    let request_count = state
                        .bulk_order_report_count
                        .fetch_add(1, Ordering::Relaxed)
                        + 1;

                    if block_every_second_order_report && request_count.is_multiple_of(2) {
                        return std::future::pending::<anyhow::Result<Vec<OrderStatusReport>>>()
                            .await;
                    }

                    if let Some(release) = &report_release
                        && (!report_release_once || request_count == 1)
                    {
                        release.notified().await;
                    }

                    *state.report_thread.lock() = Some(std::thread::current().id());
                    Self::run_report_cpu(&state, request_count);
                    if order_reports_complete {
                        state
                            .report_response_returned
                            .store(true, Ordering::Relaxed);
                        Ok(order_reports.clone())
                    } else if report_release.is_some() {
                        state
                            .report_response_returned
                            .store(true, Ordering::Relaxed);
                        Ok(Vec::new())
                    } else {
                        std::future::pending::<anyhow::Result<Vec<OrderStatusReport>>>().await
                    }
                },
                move |reports| {
                    let started = std::time::Instant::now();
                    let delay = Duration::from_nanos(
                        finish_state.order_report_finish_ns.load(Ordering::Relaxed),
                    );
                    #[cfg(all(feature = "simulation", madsim))]
                    madsim::time::advance(delay);
                    #[cfg(not(all(feature = "simulation", madsim)))]
                    std::thread::sleep(delay);
                    finish_state
                        .order_reports_finalized
                        .lock()
                        .extend(reports.iter().filter_map(|report| report.client_order_id));
                    finish_state
                        .order_report_finish_busy_ns
                        .fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
                    Ok(reports)
                },
            )
        }

        fn targeted_order_report_task(
            &self,
            cmd: &GenerateOrderStatusReport,
        ) -> ExecutionReportTask<Option<OrderStatusReport>> {
            let client_order_id = cmd
                .client_order_id
                .expect("targeted command carries order ID");
            let state = self.state.clone();
            let finish_state = self.state.clone();
            let release = self.targeted_report_release.clone();
            let report = self.targeted_order_report.clone();
            let block_every_second = self.block_every_second_targeted_report;

            ExecutionReportTask::new(
                async move {
                    let _guard = ReportCollectionGuard::new(state.clone());
                    *state.report_thread.lock() = Some(std::thread::current().id());

                    let request_count = {
                        let mut ids = state.targeted_order_report_ids.lock();
                        ids.push(client_order_id);
                        ids.len()
                    };

                    if state.report_cpu_ns.load(Ordering::Relaxed) != 0 {
                        Self::run_report_cpu(&state, request_count);
                    }

                    if block_every_second && request_count.is_multiple_of(2) {
                        return std::future::pending::<anyhow::Result<Option<OrderStatusReport>>>()
                            .await;
                    }

                    if let Some(release) = release {
                        release.notified().await;
                    }

                    state
                        .report_response_returned
                        .store(true, Ordering::Relaxed);
                    Ok(report)
                },
                move |report| {
                    finish_state
                        .targeted_order_reports_finalized
                        .lock()
                        .push(client_order_id);
                    Ok(report)
                },
            )
        }

        fn fill_report_task(
            &self,
            cmd: &GenerateFillReports,
        ) -> ExecutionReportTask<Vec<FillReport>> {
            let cmd = cmd.clone();
            let state = self.state.clone();
            let finish_state = self.state.clone();
            let release = self.fill_report_release.clone();
            let responses = self.fill_report_responses.clone();
            let at_window_end = self.fill_reports_at_window_end;

            ExecutionReportTask::new(
                async move {
                    let _guard = ReportCollectionGuard::new(state.clone());
                    *state.report_thread.lock() = Some(std::thread::current().id());
                    let count = state.fill_report_count.fetch_add(1, Ordering::Relaxed) + 1;
                    if count == 1
                        && let Some(release) = release
                    {
                        release.notified().await;
                    }

                    if state.fill_report_error.load(Ordering::Relaxed) {
                        anyhow::bail!("fill query rejected");
                    }

                    let mut responses = responses.lock();
                    let mut reports = if responses.len() > 1 {
                        responses.pop_front().unwrap()
                    } else {
                        responses.front().cloned().unwrap_or_default()
                    };

                    if at_window_end {
                        for report in &mut reports {
                            report.ts_event = cmd.end.unwrap_or(cmd.ts_init);
                            report.ts_init = report.ts_event;
                        }
                    }

                    state
                        .report_response_returned
                        .store(true, Ordering::Relaxed);
                    Ok(reports)
                },
                move |mut reports| {
                    let started = std::time::Instant::now();
                    let delay = Duration::from_nanos(
                        finish_state.fill_report_finish_ns.load(Ordering::Relaxed),
                    );
                    #[cfg(all(feature = "simulation", madsim))]
                    madsim::time::advance(delay);
                    #[cfg(not(all(feature = "simulation", madsim)))]
                    std::thread::sleep(delay);
                    let mut finalized = finish_state.fill_reports_finalized.lock();
                    reports.retain(|report| {
                        if finalized.contains(&report.trade_id) {
                            false
                        } else {
                            finalized.push(report.trade_id);
                            true
                        }
                    });

                    finish_state
                        .fill_report_finalizations
                        .fetch_add(1, Ordering::Relaxed);
                    finish_state.fill_report_finish_busy_ns.fetch_add(
                        u64::try_from(started.elapsed().as_nanos()).unwrap(),
                        Ordering::Relaxed,
                    );
                    Ok(reports)
                },
            )
        }

        fn position_report_task(&self) -> ExecutionReportTask<Vec<PositionStatusReport>> {
            let state = self.state.clone();
            let finish_state = self.state.clone();
            let release = self.report_release.clone();
            let release_once = self.report_release_once;
            let complete = self.position_reports_complete;
            let reports = self.position_reports.clone();
            let receipt = PositionReportReceiptGuard(self.state.position_reports_disposed.clone());

            ExecutionReportTask::new(
                async move {
                    let _guard = ReportCollectionGuard::new(state.clone());
                    state
                        .position_report_requested
                        .store(true, Ordering::Relaxed);
                    let count = state.position_report_count.fetch_add(1, Ordering::Relaxed) + 1;

                    if let Some(release) = &release
                        && (!release_once || count == 1)
                    {
                        release.notified().await;
                    }

                    if complete {
                        Self::run_report_cpu(&state, count);
                        state
                            .report_response_returned
                            .store(true, Ordering::Relaxed);
                        Ok(reports)
                    } else if release.is_some() {
                        state
                            .report_response_returned
                            .store(true, Ordering::Relaxed);
                        Ok(Vec::new())
                    } else {
                        std::future::pending::<anyhow::Result<Vec<PositionStatusReport>>>().await
                    }
                },
                move |reports| {
                    let _guard = receipt;
                    finish_state
                        .position_reports_finalized
                        .fetch_add(1, Ordering::Relaxed);
                    Ok(reports)
                },
            )
        }

        fn run_report_cpu(state: &BlockingReportClientState, request_count: usize) {
            if request_count == 1 || state.report_cpu_repeated.load(Ordering::Relaxed) {
                let duration = Duration::from_nanos(state.report_cpu_ns.load(Ordering::Relaxed));
                state.report_cpu_active.store(true, Ordering::Release);
                state.report_cpu_count.fetch_add(1, Ordering::Relaxed);
                let started = std::time::Instant::now();
                while started.elapsed() < duration {
                    std::hint::spin_loop();
                }

                state.report_cpu_active.store(false, Ordering::Release);
            }
        }
    }

    struct ReportCollectionGuard(BlockingReportClientState);

    impl ReportCollectionGuard {
        fn new(state: BlockingReportClientState) -> Self {
            let active = state
                .report_collections_active
                .fetch_add(1, Ordering::Relaxed)
                + 1;
            state
                .report_collections_max
                .fetch_max(active, Ordering::Relaxed);
            Self(state)
        }
    }

    impl Drop for ReportCollectionGuard {
        fn drop(&mut self) {
            self.0
                .report_collections_active
                .fetch_sub(1, Ordering::Relaxed);
        }
    }

    struct PositionReportReceiptGuard(Arc<AtomicBool>);

    impl Drop for PositionReportReceiptGuard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    fn add_accepted_test_order(
        node: &LiveNode,
        client_order_id: ClientOrderId,
        venue_order_id: VenueOrderId,
        client_id: ClientId,
    ) {
        add_accepted_test_order_with_origin(node, client_order_id, venue_order_id, Some(client_id));
    }

    fn add_accepted_test_order_with_origin(
        node: &LiveNode,
        client_order_id: ClientOrderId,
        venue_order_id: VenueOrderId,
        client_id: Option<ClientId>,
    ) {
        let instrument_id = crypto_perpetual_ethusdt().id();
        let account_id = AccountId::from("BLOCKING-REPORT-001");
        let order = OrderTestBuilder::new(OrderType::Limit)
            .client_order_id(client_order_id)
            .instrument_id(instrument_id)
            .quantity(Quantity::from("10.0"))
            .price(Price::from("100.0"))
            .build();
        let submitted = TestOrderEventStubs::submitted(&order, account_id);
        node.kernel()
            .cache
            .borrow_mut()
            .add_order(order, None, client_id, false)
            .unwrap();
        let order = node
            .kernel()
            .cache
            .borrow_mut()
            .update_order(&submitted)
            .unwrap();
        let accepted = TestOrderEventStubs::accepted(&order, account_id, venue_order_id);
        node.kernel()
            .cache
            .borrow_mut()
            .update_order(&accepted)
            .unwrap();
    }

    fn reconciliation_node_config(max_targeted_queries: u32) -> LiveNodeConfig {
        LiveNodeConfig {
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: false,
                inflight_check_interval_ms: 0,
                open_check_interval_secs: Some(0.1),
                open_check_lookback_mins: None,
                open_check_threshold_ms: 0,
                open_check_missing_retries: 1,
                open_check_open_only: false,
                max_single_order_queries_per_cycle: max_targeted_queries,
                single_order_query_delay_ms: 0,
                ..Default::default()
            },
            timeout_reconciliation: Duration::from_secs(5),
            delay_post_stop: Duration::ZERO,
            logging: LoggerConfig {
                bypass_logging: true,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn reconciliation_node(
        name: &str,
        config: LiveNodeConfig,
        factory: BlockingReportExecutionClientFactory,
    ) -> LiveNode {
        let node = LiveNodeBuilder::from_config(config)
            .unwrap()
            .with_name(name)
            .add_exec_client(
                Some("blocking-report".to_string()),
                Box::new(factory),
                Box::new(BlockingReportExecutionClientConfig),
            )
            .unwrap()
            .build()
            .unwrap();
        add_reconciliation_test_state(&node);
        node
    }

    fn add_reconciliation_test_state(node: &LiveNode) {
        node.kernel()
            .cache()
            .borrow_mut()
            .add_instrument(InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt()))
            .unwrap();
        add_reconciliation_test_account(node);
    }

    fn apply_reconciliation_events(node: &mut LiveNode, events: &[OrderEventAny]) {
        let exec_engine = node.kernel().exec_engine().clone();
        for event in events {
            exec_engine.borrow_mut().process(event);
            if let OrderEventAny::Filled(fill) = event {
                node.exec_manager_mut().commit_recent_fill_if_applied(fill);
            }
        }
    }

    fn canceled_order_report(
        client_order_id: ClientOrderId,
        venue_order_id: VenueOrderId,
    ) -> OrderStatusReport {
        test_order_report(
            AccountId::from("BLOCKING-REPORT-001"),
            client_order_id,
            venue_order_id,
            OrderStatus::Canceled,
        )
    }

    fn terminal_order_report(
        client_order_id: ClientOrderId,
        venue_order_id: VenueOrderId,
        order_status: OrderStatus,
        filled_qty: Quantity,
    ) -> OrderStatusReport {
        let mut report = test_order_report(
            AccountId::from("BLOCKING-REPORT-001"),
            client_order_id,
            venue_order_id,
            order_status,
        );
        report.filled_qty = filled_qty;
        report
    }

    fn reconciliation_fill_report(
        client_order_id: ClientOrderId,
        venue_order_id: VenueOrderId,
        trade_id: TradeId,
        last_px: Price,
        commission: Money,
        ts_event: UnixNanos,
    ) -> FillReport {
        FillReport::new(
            AccountId::from("BLOCKING-REPORT-001"),
            crypto_perpetual_ethusdt().id(),
            venue_order_id,
            trade_id,
            OrderSide::Buy,
            Quantity::from("1.0"),
            last_px,
            commission,
            LiquiditySide::Maker,
            Some(client_order_id),
            None,
            ts_event,
            ts_event,
            None,
        )
    }

    fn reconciliation_position_report(quantity: Quantity) -> PositionStatusReport {
        PositionStatusReport::new(
            AccountId::from("BLOCKING-REPORT-001"),
            crypto_perpetual_ethusdt().id(),
            PositionSide::Long,
            quantity,
            UnixNanos::from(1_000_000),
            UnixNanos::from(1_000_000),
            None,
            None,
            Some(Decimal::from(100)),
        )
    }

    fn streamed_fill(
        node: &LiveNode,
        client_order_id: ClientOrderId,
        trade_id: TradeId,
        last_px: Price,
        commission: Money,
        ts_event: UnixNanos,
    ) -> OrderEventAny {
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let order = node
            .kernel()
            .cache()
            .borrow()
            .order_owned(&client_order_id)
            .unwrap();

        OrderFilledTestBuilder::new(&order, &instrument)
            .trade_id(trade_id)
            .last_qty(Quantity::from("1.0"))
            .last_px(last_px)
            .commission(commission)
            .ts_event(ts_event)
            .without_position_id()
            .build()
    }

    fn test_order_report(
        account_id: AccountId,
        client_order_id: ClientOrderId,
        venue_order_id: VenueOrderId,
        order_status: OrderStatus,
    ) -> OrderStatusReport {
        OrderStatusReport::new(
            account_id,
            crypto_perpetual_ethusdt().id(),
            Some(client_order_id),
            venue_order_id,
            OrderSide::Buy.into(),
            OrderType::Limit,
            TimeInForce::Gtc,
            order_status,
            Quantity::from("10.0"),
            Quantity::from("0.0"),
            UnixNanos::from(1_000_000),
            UnixNanos::from(1_000_000),
            UnixNanos::from(1_000_000),
            None,
        )
        .with_price(Price::from("100.0"))
    }

    fn live_node_with_available_mass_status(
        name: &str,
        state: StartupMassStatusClientState,
        client_id: ClientId,
        account_id: AccountId,
        venue: Venue,
    ) -> LiveNode {
        let config = LiveNodeConfig {
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: true,
                ..Default::default()
            },
            delay_post_stop: Duration::ZERO,
            timeout_disconnection: Duration::from_millis(50),
            ..Default::default()
        };

        let factory = StartupMassStatusExecutionClientFactory::new(
            state,
            StartupMassStatusBehavior::Available,
        )
        .with_identity(client_id, account_id, venue)
        .with_handles_all_order_venues();
        let node = LiveNodeBuilder::from_config(config)
            .unwrap()
            .with_name(name)
            .add_exec_client(
                Some("source-client".to_string()),
                Box::new(factory),
                Box::new(StartupMassStatusExecutionClientConfig),
            )
            .unwrap()
            .build()
            .unwrap();
        node.kernel()
            .cache()
            .borrow_mut()
            .add_instrument(InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt()))
            .unwrap();
        node
    }

    #[rstest]
    fn test_live_node_build_with_default_config() {
        let node = LiveNode::build("TestNode".to_string(), None).unwrap();

        assert_eq!(node.state(), NodeState::Idle);
        assert_eq!(node.environment(), Environment::Live);
        assert!(!node.is_running());
    }

    #[rstest]
    fn test_live_node_build_preserves_sandbox_environment() {
        let config = LiveNodeConfig {
            environment: Environment::Sandbox,
            trader_id: TraderId::from("TESTER-001"),
            ..Default::default()
        };

        let node = LiveNode::build("TestNode".to_string(), Some(config)).unwrap();

        assert_eq!(node.environment(), Environment::Sandbox);
        assert_eq!(node.trader_id(), TraderId::from("TESTER-001"));
    }

    #[rstest]
    fn test_live_node_build_rejects_backtest_environment() {
        let config = LiveNodeConfig {
            environment: Environment::Backtest,
            ..Default::default()
        };

        let err = LiveNode::build("TestNode".to_string(), Some(config))
            .expect_err("build should reject Backtest");

        assert!(
            err.to_string().contains("Backtest"),
            "unexpected error: {err:#}"
        );
    }

    #[rstest]
    fn test_live_node_returns_handle() {
        let node = LiveNode::build("TestNode".to_string(), None).unwrap();
        let handle = node.handle();

        assert_eq!(handle.state(), NodeState::Idle);
        assert!(!handle.should_stop());
    }

    #[rstest]
    fn test_live_node_builds_reject_invalid_exec_interval() {
        let config = LiveNodeConfig {
            exec_engine: LiveExecutionEngineConfig {
                open_check_interval_secs: Some(f64::INFINITY),
                ..Default::default()
            },
            ..Default::default()
        };

        let direct_error = LiveNode::build("DirectNode".to_string(), Some(config.clone()))
            .expect_err("direct build should reject an invalid execution interval");
        let builder_error = LiveNodeBuilder::from_config(config)
            .unwrap()
            .build()
            .expect_err("builder should reject an invalid execution interval");

        for error in [direct_error, builder_error] {
            assert!(
                error
                    .to_string()
                    .contains("LiveExecutionEngineConfig.open_check_interval_secs"),
                "unexpected error: {error:#}"
            );
        }
    }

    #[rstest]
    #[case::graceful(false)]
    #[case::cancelled(true)]
    #[tokio::test]
    async fn test_dispose_after_run_releases_subscription_without_channel_error(
        #[case] cancel_run: bool,
    ) {
        let directory = std::env::temp_dir().join(format!("nautilus-shutdown-{}", UUID4::new()));

        let config = LiveNodeConfig {
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: false,
                ..Default::default()
            },
            delay_post_stop: Duration::ZERO,
            logging: LoggerConfig {
                fileout_level: log::LevelFilter::Info,
                file_config: Some(FileWriterConfig {
                    directory: Some(directory.to_str().unwrap().to_string()),
                    file_name: Some("shutdown".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Default::default()
        };

        let mut node = LiveNode::build("ShutdownNode".to_string(), Some(config)).unwrap();
        let actor_id = ActorId::from("SHUTDOWN-ACTOR");
        node.add_actor(TestActor::new(DataActorConfig {
            actor_id: Some(actor_id),
            log_commands: true,
            ..Default::default()
        }))
        .unwrap();

        get_actor_unchecked::<TestActor>(&actor_id.inner()).subscribe_quotes(
            InstrumentId::from("ETHUSDT.BYBIT"),
            None,
            None,
        );
        let handle = node.handle();
        tokio::time::timeout(Duration::from_secs(5), async {
            if cancel_run {
                tokio::select! {
                    result = node.run_with_mode(NodeRunMode::Hosted) => {
                        panic!("Run completed before cancellation: {result:?}");
                    }
                    () = wait_until_async(
                        || async { handle.is_running() },
                        Duration::from_secs(2),
                    ) => {}
                }
            } else {
                let stop = async {
                    wait_until_async(|| async { handle.is_running() }, Duration::from_secs(2))
                        .await;
                    handle.stop();
                };

                let (result, ()) = tokio::join!(node.run_with_mode(NodeRunMode::Hosted), stop);
                result.unwrap();
            }
        })
        .await
        .unwrap();

        assert_eq!(
            node.state(),
            if cancel_run {
                NodeState::Running
            } else {
                NodeState::Stopped
            },
        );

        node.dispose();
        assert_eq!(node.state(), NodeState::Stopped);
        log::error!(target: "nautilus_live::runner", "Shutdown log capture control");
        logging_sync_to_disk().unwrap();
        let output = std::fs::read_to_string(directory.join("shutdown.log")).unwrap();
        drop(node);
        std::fs::remove_dir_all(directory).unwrap();

        assert_eq!(output.matches("Unsubscribe(Quotes(").count(), 1);
        assert_eq!(output.matches("Shutdown log capture control").count(), 1);
        assert_eq!(output.matches("Failed to send data command").count(), 0);
    }

    #[rstest]
    #[case::direct(false)]
    #[case::builder(true)]
    fn test_dispose_suppresses_retained_time_sender_error(#[case] builder: bool) {
        let directory =
            std::env::temp_dir().join(format!("nautilus-timer-shutdown-{}", UUID4::new()));

        let config = LiveNodeConfig {
            logging: LoggerConfig {
                fileout_level: log::LevelFilter::Error,
                file_config: Some(FileWriterConfig {
                    directory: Some(directory.to_str().unwrap().to_string()),
                    file_name: Some("timer-shutdown".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Default::default()
        };

        let runner = AsyncRunner::new();
        runner.bind_senders();
        drop(runner);

        let retained = Rc::new(RefCell::new(None));
        let captured = retained.clone();

        let mut node = if builder {
            LiveNodeBuilder::from_config(config)
                .unwrap()
                .with_clock_factory(move || {
                    *captured.borrow_mut() = Some(get_time_event_sender());
                    Rc::new(RefCell::new(LiveClock::default()))
                })
                .build()
                .unwrap()
        } else {
            LiveNode::build("TimerShutdownNode".to_string(), Some(config)).unwrap()
        };

        let sender = if builder {
            retained.borrow_mut().take().unwrap()
        } else {
            get_time_event_sender()
        };

        let received = Arc::new(AtomicUsize::new(0));
        let observed = received.clone();
        let callback = TimeEventCallback::from(move |_| {
            observed.fetch_add(1, Ordering::SeqCst);
        });

        let event = TimeEvent::new("shutdown-timer".into(), UUID4::new(), 17.into(), 23.into());

        node.dispose();
        sender.send(TimeEventMessage::new(event.clone(), callback.clone()));

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        drop(rx);
        AsyncTimeEventSender::new(tx).send(TimeEventMessage::new(event, callback));
        logging_sync_to_disk().unwrap();
        let output = std::fs::read_to_string(directory.join("timer-shutdown.log")).unwrap();
        let state = node.state();
        drop(node);
        std::fs::remove_dir_all(directory).unwrap();

        assert_eq!(state, NodeState::Stopped);
        assert_eq!(received.load(Ordering::SeqCst), 0);
        assert_eq!(
            output
                .matches("Failed to send time event message: channel closed")
                .count(),
            1,
        );
    }

    #[rstest]
    fn test_add_actor() {
        let mut node = LiveNode::build("TestNode".to_string(), None).unwrap();

        let actor = TestActor::new(DataActorConfig::default());

        let result = node.add_actor(actor);

        assert!(result.is_ok());
    }

    #[rstest]
    fn test_add_strategy() {
        let mut node = LiveNode::build("TestNode".to_string(), None).unwrap();

        let strategy = TestStrategy::new(StrategyConfig::default());

        let result = node.add_strategy(strategy);

        assert!(result.is_ok());
    }

    #[rstest]
    fn test_add_strategy_rejects_duplicate_external_order_claim() {
        let mut node = LiveNode::build("TestNode".to_string(), None).unwrap();
        let instrument_id = InstrumentId::from("AUDUSD.SIM");
        let first_strategy =
            ClaimingTestStrategy::new(StrategyId::from("CLAIM-001"), instrument_id);
        let duplicate_strategy =
            ClaimingTestStrategy::new(StrategyId::from("CLAIM-002"), instrument_id);

        node.add_strategy(first_strategy).unwrap();
        let result = node.add_strategy(duplicate_strategy);

        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("already exists for CLAIM-001")
        );
    }

    #[rstest]
    fn test_add_exec_algorithm() {
        let mut node = LiveNode::build("TestNode".to_string(), None).unwrap();

        let config = ExecutionAlgorithmConfig {
            exec_algorithm_id: Some(ExecAlgorithmId::from("TEST_ALGO")),
            ..Default::default()
        };

        let algo = TestExecutionAlgorithm::new(config);

        let result = node.add_exec_algorithm(algo);

        assert!(result.is_ok());
    }

    #[rstest]
    fn test_add_exec_algorithm_registers_execute_endpoint() {
        let mut node = LiveNode::build("TestNode".to_string(), None).unwrap();

        let config = ExecutionAlgorithmConfig {
            exec_algorithm_id: Some(ExecAlgorithmId::from("MY_ALGO")),
            ..Default::default()
        };

        let algo = TestExecutionAlgorithm::new(config);

        node.add_exec_algorithm(algo).unwrap();

        assert!(nautilus_common::msgbus::has_endpoint("MY_ALGO.execute"));
    }

    #[rstest]
    fn test_handle_from_node_shares_state() {
        let node = LiveNode::build("TestNode".to_string(), None).unwrap();
        let handle = node.handle();

        handle.stop();

        assert!(handle.should_stop());
    }

    #[rstest]
    fn test_node_starts_in_idle_state() {
        let node = LiveNode::build("TestNode".to_string(), None).unwrap();

        assert_eq!(node.state(), NodeState::Idle);
    }

    #[rstest]
    fn test_kernel_access() {
        let node = LiveNode::build("TestNode".to_string(), None).unwrap();

        let kernel = node.kernel();

        assert_eq!(kernel.trader_id(), TraderId::from("TRADER-001"));
    }

    #[rstest]
    #[tokio::test]
    async fn test_stop_when_not_running_returns_error() {
        let mut node = LiveNode::build("TestNode".to_string(), None).unwrap();

        let result = node.stop().await;

        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("Not running"));
    }

    #[rstest]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(start_paused = true)
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_start_hung_data_connect_times_out_fail_closed() {
        let (mut node, data_state, exec_state) = live_node_with_lifecycle_clients(
            "StartHungDataConnectNode",
            LifecycleClientBehavior::ConnectPending,
            LifecycleClientBehavior::Connects,
        );
        let handle = node.handle();

        let result = dst::time::timeout(Duration::from_millis(200), node.start())
            .await
            .expect("start should finish within the lifecycle timeout");
        let err = result.expect_err("start should fail on a data-connect timeout");

        assert!(
            err.to_string().contains("data-connect"),
            "unexpected error: {err:#}"
        );
        assert_eq!(handle.state(), NodeState::Stopped);
        assert!(!handle.is_running());
        assert!(data_state.connect_attempted.load(Ordering::Relaxed));
        assert!(data_state.disconnect_attempted.load(Ordering::Relaxed));
        assert!(!exec_state.connect_attempted.load(Ordering::Relaxed));
    }

    #[rstest]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(flavor = "current_thread", start_paused = true)
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_run_hung_data_connect_times_out_fail_closed() {
        let (mut node, data_state, exec_state) = live_node_with_lifecycle_clients(
            "RunHungDataConnectNode",
            LifecycleClientBehavior::ConnectPending,
            LifecycleClientBehavior::Connects,
        );
        let handle = node.handle();

        let result = dst::time::timeout(Duration::from_millis(200), node.run())
            .await
            .expect("run should finish within the lifecycle timeout");
        let err = result.expect_err("run should fail on a data-connect timeout");

        assert!(
            err.to_string().contains("data-connect"),
            "unexpected error: {err:#}"
        );
        assert_eq!(handle.state(), NodeState::Stopped);
        assert!(!handle.is_running());
        assert!(data_state.disconnect_attempted.load(Ordering::Relaxed));
        assert!(!exec_state.connect_attempted.load(Ordering::Relaxed));
    }

    #[rstest]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(start_paused = true)
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_start_hung_exec_connect_times_out_fail_closed() {
        let (mut node, _data_state, exec_state) = live_node_with_lifecycle_clients(
            "StartHungExecConnectNode",
            LifecycleClientBehavior::Connects,
            LifecycleClientBehavior::ConnectPending,
        );
        let handle = node.handle();

        let result = dst::time::timeout(Duration::from_millis(200), node.start())
            .await
            .expect("start should finish within the lifecycle timeout");
        let err = result.expect_err("start should fail on an exec-connect timeout");

        assert!(
            err.to_string().contains("exec-connect"),
            "unexpected error: {err:#}"
        );
        assert_eq!(handle.state(), NodeState::Stopped);
        assert!(!handle.is_running());
        assert!(exec_state.connect_attempted.load(Ordering::Relaxed));
        assert!(exec_state.disconnect_attempted.load(Ordering::Relaxed));
    }

    #[rstest]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(flavor = "current_thread", start_paused = true)
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_run_hung_exec_connect_times_out_fail_closed() {
        let (mut node, _data_state, exec_state) = live_node_with_lifecycle_clients(
            "RunHungExecConnectNode",
            LifecycleClientBehavior::Connects,
            LifecycleClientBehavior::ConnectPending,
        );
        let handle = node.handle();

        let result = dst::time::timeout(Duration::from_millis(200), node.run())
            .await
            .expect("run should finish within the lifecycle timeout");
        let err = result.expect_err("run should fail on an exec-connect timeout");

        assert!(
            err.to_string().contains("exec-connect"),
            "unexpected error: {err:#}"
        );
        assert_eq!(handle.state(), NodeState::Stopped);
        assert!(!handle.is_running());
        assert!(exec_state.disconnect_attempted.load(Ordering::Relaxed));
    }

    #[rstest]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(start_paused = true)
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_start_readiness_timeout_fails_closed() {
        let (mut node, data_state, exec_state) = live_node_with_lifecycle_clients(
            "StartReadinessTimeoutNode",
            LifecycleClientBehavior::ReadinessPending,
            LifecycleClientBehavior::Connects,
        );
        let handle = node.handle();

        let result = dst::time::timeout(Duration::from_millis(200), node.start())
            .await
            .expect("start should finish within the lifecycle timeout");
        let err = result.expect_err("start should fail on a readiness timeout");

        assert!(
            err.to_string().contains("readiness"),
            "unexpected error: {err:#}"
        );
        assert_eq!(handle.state(), NodeState::Stopped);
        assert!(!handle.is_running());
        assert!(data_state.disconnect_attempted.load(Ordering::Relaxed));
        assert!(exec_state.disconnect_attempted.load(Ordering::Relaxed));
    }

    #[rstest]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(flavor = "current_thread", start_paused = true)
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_run_readiness_timeout_fails_closed() {
        let (mut node, data_state, exec_state) = live_node_with_lifecycle_clients(
            "RunReadinessTimeoutNode",
            LifecycleClientBehavior::ReadinessPending,
            LifecycleClientBehavior::Connects,
        );
        let handle = node.handle();

        let result = dst::time::timeout(Duration::from_millis(200), node.run())
            .await
            .expect("run should finish within the lifecycle timeout");
        let err = result.expect_err("run should fail on a readiness timeout");

        assert!(
            err.to_string().contains("readiness"),
            "unexpected error: {err:#}"
        );
        assert_eq!(handle.state(), NodeState::Stopped);
        assert!(!handle.is_running());
        assert!(data_state.disconnect_attempted.load(Ordering::Relaxed));
        assert!(exec_state.disconnect_attempted.load(Ordering::Relaxed));
    }

    #[rstest]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(start_paused = true)
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_zero_timeout_connection_starts_without_clients() {
        // A zero `timeout_connection` with no clients must still start: the empty
        // connect completes on the first poll. Regression for the pre-stage bail
        // that rejected a zero budget before ever attempting the connect.
        let config = LiveNodeConfig {
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: false,
                ..Default::default()
            },
            delay_post_stop: Duration::ZERO,
            timeout_connection: Duration::ZERO,
            timeout_disconnection: Duration::ZERO,
            ..Default::default()
        };

        let mut node =
            LiveNode::build("ZeroTimeoutNoClientsNode".to_string(), Some(config)).unwrap();
        let handle = node.handle();

        node.start().await.unwrap();
        assert_eq!(handle.state(), NodeState::Running);

        node.stop().await.unwrap();
        assert_eq!(handle.state(), NodeState::Stopped);
    }

    #[rstest]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(start_paused = true)
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_zero_timeout_connection_still_bounds_hung_data_connect() {
        // Zero `timeout_connection` must still fail closed on a hung connect: the
        // bound is not disabled by a zero budget.
        let (mut node, data_state, _exec_state) = live_node_with_lifecycle_clients_timeout(
            "ZeroTimeoutHungConnectNode",
            LifecycleClientBehavior::ConnectPending,
            LifecycleClientBehavior::Connects,
            Duration::ZERO,
        );
        let handle = node.handle();

        let result = dst::time::timeout(Duration::from_millis(200), node.start())
            .await
            .expect("start should finish within the lifecycle timeout");
        let err = result.expect_err("start should fail on a data-connect timeout");

        assert!(
            err.to_string().contains("data-connect"),
            "unexpected error: {err:#}"
        );
        assert_eq!(handle.state(), NodeState::Stopped);
        assert!(!handle.is_running());
        assert!(data_state.connect_attempted.load(Ordering::Relaxed));
    }

    #[rstest]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(flavor = "current_thread", start_paused = true)
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_run_zero_timeout_connection_still_bounds_hung_data_connect() {
        let (mut node, data_state, _exec_state) = live_node_with_lifecycle_clients_timeout(
            "RunZeroTimeoutHungConnectNode",
            LifecycleClientBehavior::ConnectPending,
            LifecycleClientBehavior::Connects,
            Duration::ZERO,
        );
        let handle = node.handle();

        let result = dst::time::timeout(Duration::from_millis(200), node.run())
            .await
            .expect("run should finish within the lifecycle timeout");
        let err = result.expect_err("run should fail on a data-connect timeout");

        assert!(
            err.to_string().contains("data-connect"),
            "unexpected error: {err:#}"
        );
        assert_eq!(handle.state(), NodeState::Stopped);
        assert!(!handle.is_running());
        // The connect was polled (attempt marked) before the zero-budget timeout,
        // distinguishing the fix from the old pre-stage bail that never polled.
        assert!(data_state.connect_attempted.load(Ordering::Relaxed));
    }

    #[rstest]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(start_paused = true)
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_start_readiness_timeout_uses_shared_connection_budget() {
        let (mut node, _data_state, _exec_state) = live_node_with_lifecycle_clients(
            "SharedConnectionBudgetNode",
            LifecycleClientBehavior::ConnectDelayedReadinessPending,
            LifecycleClientBehavior::Connects,
        );
        let handle = node.handle();
        let started_at = dst::time::Instant::now();

        let result = dst::time::timeout(Duration::from_millis(200), node.start())
            .await
            .expect("start should finish within the lifecycle timeout");
        let elapsed = started_at.elapsed();
        let err = result.expect_err("start should fail on a readiness timeout");

        assert!(
            err.to_string().contains("readiness"),
            "unexpected error: {err:#}"
        );
        assert!(
            elapsed <= Duration::from_millis(60),
            "readiness timeout exceeded the shared 50ms connection budget: {elapsed:?}"
        );
        assert_eq!(handle.state(), NodeState::Stopped);
        assert!(!handle.is_running());
    }

    #[rstest]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(start_paused = true)
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_stop_fails_when_disconnect_readiness_poll_times_out() {
        let (mut node, data_state, _exec_state) = live_node_with_lifecycle_clients(
            "DisconnectReadinessPollNode",
            LifecycleClientBehavior::DisconnectKeepsConnected,
            LifecycleClientBehavior::Connects,
        );
        let handle = node.handle();
        node.start().await.unwrap();

        let result = dst::time::timeout(Duration::from_millis(200), node.stop())
            .await
            .expect("stop should finish within the lifecycle timeout");
        let err = result.expect_err("stop should fail on a disconnect readiness timeout");

        assert!(
            err.to_string().contains("disconnect readiness"),
            "unexpected error: {err:#}"
        );
        assert_eq!(handle.state(), NodeState::Stopped);
        assert!(data_state.disconnect_attempted.load(Ordering::Relaxed));
    }

    #[rstest]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(start_paused = true)
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_hung_data_disconnect_still_attempts_execution_disconnect() {
        let (mut node, data_state, exec_state) = live_node_with_lifecycle_clients(
            "HungDataDisconnectNode",
            LifecycleClientBehavior::DisconnectPending,
            LifecycleClientBehavior::Connects,
        );
        let handle = node.handle();
        node.start().await.unwrap();

        let result = dst::time::timeout(Duration::from_millis(200), node.stop())
            .await
            .expect("stop should finish within the lifecycle timeout");
        let err = result.expect_err("stop should fail on a disconnect timeout");

        assert!(
            err.to_string().contains("disconnect"),
            "unexpected error: {err:#}"
        );
        assert_eq!(handle.state(), NodeState::Stopped);
        assert!(data_state.disconnect_attempted.load(Ordering::Relaxed));
        assert!(exec_state.disconnect_attempted.load(Ordering::Relaxed));
        assert!(!exec_state.connected.load(Ordering::Relaxed));
    }

    #[rstest]
    #[tokio::test]
    async fn test_start_stop_dispose_releases_resources() {
        let config = LiveNodeConfig {
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: false,
                ..Default::default()
            },
            delay_post_stop: Duration::ZERO,
            timeout_disconnection: Duration::ZERO,
            ..Default::default()
        };

        let mut node = LiveNode::build("LifecycleNode".to_string(), Some(config)).unwrap();
        node.add_strategy(TestStrategy::new(StrategyConfig {
            strategy_id: Some(StrategyId::from("LIFECYCLE-001")),
            ..Default::default()
        }))
        .unwrap();

        let handle = node.handle();

        node.start().await.unwrap();
        let trader_running = node.kernel().trader().borrow().is_running();
        let running_component_count = node.kernel().trader().borrow().component_count();
        node.stop().await.unwrap();
        let trader_stopped = node.kernel().trader().borrow().is_stopped();
        node.dispose();
        node.dispose();

        assert_eq!(handle.state(), NodeState::Stopped);
        assert!(trader_running);
        assert_eq!(running_component_count, 1);
        assert!(trader_stopped);
        assert!(node.kernel().trader().borrow().is_disposed());
        assert_eq!(node.kernel().trader().borrow().component_count(), 0);
    }

    #[rstest]
    #[tokio::test]
    async fn test_start_without_cache_backing_preserves_staged_cache() {
        let config = LiveNodeConfig {
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: false,
                ..Default::default()
            },
            delay_post_stop: Duration::ZERO,
            timeout_disconnection: Duration::ZERO,
            ..Default::default()
        };

        let mut node = LiveNode::build("NoBackingNode".to_string(), Some(config)).unwrap();
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let instrument_id = instrument.id();
        node.kernel()
            .cache()
            .borrow_mut()
            .add_instrument(instrument)
            .unwrap();

        node.start().await.unwrap();
        let retained = node
            .kernel()
            .cache()
            .borrow()
            .instrument(&instrument_id)
            .is_some();
        node.stop().await.unwrap();
        node.dispose();

        assert!(retained);
    }

    #[rstest]
    #[tokio::test]
    async fn test_run_twice_returns_error() {
        let config = LiveNodeConfig {
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: false,
                ..Default::default()
            },
            delay_post_stop: Duration::from_millis(50),
            ..Default::default()
        };

        let mut node = LiveNode::build("TestNode".to_string(), Some(config)).unwrap();
        let handle = node.handle();

        let stop_handle = handle.clone();

        tokio::spawn(async move {
            wait_until_async(
                || async { stop_handle.is_running() },
                Duration::from_secs(5),
            )
            .await;
            stop_handle.stop();
        });

        // First run - completes and consumes the runner
        let _ = node.run().await;

        // Second run - should fail because runner is consumed
        let result = node.run().await;

        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Runner already consumed")
        );
    }

    #[rstest]
    #[tokio::test]
    async fn test_handle_stop_triggers_graceful_shutdown() {
        let config = LiveNodeConfig {
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: false,
                ..Default::default()
            },
            delay_post_stop: Duration::from_millis(50),
            ..Default::default()
        };

        let mut node = LiveNode::build("TestNode".to_string(), Some(config)).unwrap();
        let handle = node.handle();

        assert_eq!(handle.state(), NodeState::Idle);

        // Spawn task to stop after node enters Running state
        let stop_handle = handle.clone();

        tokio::spawn(async move {
            wait_until_async(
                || async { stop_handle.is_running() },
                Duration::from_secs(5),
            )
            .await;
            stop_handle.stop();
        });

        // With no clients, run() completes startup immediately and waits for stop signal
        let result = node.run().await;

        assert!(result.is_ok());
        assert_eq!(handle.state(), NodeState::Stopped);
    }

    #[rstest]
    #[tokio::test(flavor = "current_thread")]
    async fn test_shutdown_system_triggers_graceful_shutdown() {
        let config = LiveNodeConfig {
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: false,
                ..Default::default()
            },
            delay_post_stop: Duration::from_millis(50),
            ..Default::default()
        };

        let mut node = LiveNode::build("TestNode".to_string(), Some(config)).unwrap();
        let handle = node.handle();
        let trader_id = node.kernel().trader_id();
        let ts = node.kernel().generate_timestamp_ns();

        // Publish ShutdownSystem once the node reaches Running. msgbus uses
        // thread-local storage, so the publish must happen on the same thread
        // as node.run(). The test runtime is pinned to current_thread above
        // so tokio::spawn stays on this thread.
        let state_handle = handle.clone();

        tokio::spawn(async move {
            wait_until_async(
                || async { state_handle.is_running() },
                Duration::from_secs(5),
            )
            .await;

            let command = ShutdownSystem::new(
                trader_id,
                ustr::Ustr::from("TestComponent"),
                Some("integration test".to_string()),
                UUID4::new(),
                ts,
                None, // correlation_id
            );

            msgbus::publish_any(
                MessagingSwitchboard::shutdown_system_topic(),
                command.as_any(),
            );
        });

        let result = node.run().await;

        assert!(result.is_ok());
        assert_eq!(handle.state(), NodeState::Stopped);
    }

    #[rstest]
    #[tokio::test(flavor = "current_thread")]
    async fn test_error_log_triggers_graceful_shutdown() {
        let config = LiveNodeConfig {
            shutdown_on_error: true,
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: false,
                ..Default::default()
            },
            delay_post_stop: Duration::from_millis(50),
            ..Default::default()
        };

        let mut node = LiveNode::build("TestNode".to_string(), Some(config)).unwrap();
        let handle = node.handle();
        let state_handle = handle.clone();
        let log_thread = std::thread::spawn(move || {
            wait_until(|| state_handle.is_running(), Duration::from_secs(5));
            log::error!("LiveNode shutdown-on-error smoke test");
        });

        let result = node.run().await;
        log_thread.join().unwrap();

        assert!(result.is_ok());
        assert_eq!(handle.state(), NodeState::Stopped);
    }

    #[rstest]
    #[tokio::test]
    async fn test_handle_stop_completes_within_timeout() {
        let config = LiveNodeConfig {
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: false,
                ..Default::default()
            },
            delay_post_stop: Duration::from_millis(50),
            ..Default::default()
        };

        let mut node = LiveNode::build("TestNode".to_string(), Some(config)).unwrap();
        let handle = node.handle();

        let stop_handle = handle.clone();

        tokio::spawn(async move {
            wait_until_async(
                || async { stop_handle.is_running() },
                Duration::from_secs(5),
            )
            .await;
            stop_handle.stop();
        });

        // The biased select in the event loop prioritizes signals over data,
        // so stop should complete well within 5 seconds even under load
        let result = tokio::time::timeout(Duration::from_secs(5), node.run()).await;

        assert!(
            result.is_ok(),
            "run() should complete within 5 seconds after stop"
        );
        assert_eq!(handle.state(), NodeState::Stopped);
    }

    #[rstest]
    #[tokio::test]
    async fn test_start_continues_when_mass_status_unavailable() {
        let config = LiveNodeConfig {
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: true,
                ..Default::default()
            },
            delay_post_stop: Duration::ZERO,
            timeout_disconnection: Duration::from_millis(50),
            ..Default::default()
        };

        let (mut node, state) = live_node_with_startup_mass_status_client(
            "StartupMassStatusUnavailableNode",
            config,
            StartupMassStatusBehavior::Unavailable,
        );
        let handle = node.handle();

        let result = node.start().await;

        assert!(result.is_ok(), "unexpected error: {result:#?}");
        assert!(state.mass_status_requested.load(Ordering::Relaxed));
        assert_eq!(handle.state(), NodeState::Running);
        assert!(state.connected.load(Ordering::Relaxed));

        node.stop().await.unwrap();

        node.dispose();

        assert_eq!(handle.state(), NodeState::Stopped);
        assert!(!state.connected.load(Ordering::Relaxed));
        assert!(node.kernel().trader().borrow().is_disposed());
        assert_eq!(node.kernel().trader().borrow().component_count(), 0);
    }

    #[rstest]
    #[case::missing_price(Some(PositionSide::Long), None, false, false, true, true)]
    #[case::missing_price_short(Some(PositionSide::Short), None, false, false, true, true)]
    #[case::priced_long(
        Some(PositionSide::Long),
        Some(Decimal::from(3000)),
        false,
        false,
        true,
        false
    )]
    #[case::priced_short(
        Some(PositionSide::Short),
        Some(Decimal::from(3000)),
        false,
        false,
        true,
        false
    )]
    #[case::off_tick_long(
        Some(PositionSide::Long),
        Some(Decimal::new(24564, 4)),
        false,
        false,
        true,
        false
    )]
    #[case::off_tick_short(
        Some(PositionSide::Short),
        Some(Decimal::new(24564, 4)),
        false,
        false,
        true,
        false
    )]
    #[case::flat(Some(PositionSide::Flat), None, false, false, true, false)]
    #[case::empty(None, None, false, false, true, false)]
    #[case::filtered(Some(PositionSide::Long), None, true, false, true, false)]
    #[case::excluded_instrument(Some(PositionSide::Long), None, false, true, true, false)]
    #[case::disabled(Some(PositionSide::Long), None, false, false, false, false)]
    #[tokio::test]
    async fn test_startup_position_recovery(
        #[case] side: Option<PositionSide>,
        #[case] avg_px: Option<Decimal>,
        #[case] filtered: bool,
        #[case] excluded: bool,
        #[case] reconciliation: bool,
        #[case] fails: bool,
        #[values(false, true)] run: bool,
    ) {
        let account_id = AccountId::from("BLOCKING-REPORT-001");
        let client_id = ClientId::from("POSITION-STARTUP");
        let instrument = crypto_perpetual_ethusdt();
        let instrument_id = instrument.id();
        let state = StartupMassStatusClientState::default();

        let mut mass_status = ExecutionMassStatus::new(
            client_id,
            account_id,
            instrument_id.venue,
            UnixNanos::default(),
            None,
        );

        if let Some(side) = side {
            mass_status.add_position_reports(vec![PositionStatusReport::new(
                account_id,
                instrument_id,
                side,
                if side == PositionSide::Flat {
                    Quantity::from("0.000")
                } else {
                    Quantity::from("5.000")
                },
                UnixNanos::from(1_000_000),
                UnixNanos::from(1_000_000),
                None,
                None,
                avg_px,
            )]);
        }

        *state.mass_status.lock() = Some(mass_status);

        let config = LiveNodeConfig {
            exec_engine: LiveExecutionEngineConfig {
                reconciliation,
                generate_missing_orders: true,
                filter_position_reports: filtered,
                reconciliation_instrument_ids: if excluded {
                    Some(vec!["BTCUSDT.BINANCE".to_string()])
                } else {
                    None
                },
                ..Default::default()
            },
            delay_post_stop: Duration::ZERO,
            timeout_disconnection: Duration::from_millis(50),
            ..Default::default()
        };

        let factory = StartupMassStatusExecutionClientFactory::new(
            state.clone(),
            StartupMassStatusBehavior::Available,
        )
        .with_identity(client_id, account_id, instrument_id.venue);
        let mut node = LiveNodeBuilder::from_config(config)
            .unwrap()
            .with_name("PositionStartupNode")
            .add_exec_client(
                Some("position-startup".to_string()),
                Box::new(factory),
                Box::new(StartupMassStatusExecutionClientConfig),
            )
            .unwrap()
            .build()
            .unwrap();
        node.kernel()
            .cache()
            .borrow_mut()
            .add_instrument(InstrumentAny::CryptoPerpetual(instrument))
            .unwrap();
        add_reconciliation_test_account(&node);
        let actor_start_count = Rc::new(Cell::new(0));
        node.add_actor(StartupActor {
            core: DataActorCore::new(DataActorConfig::default()),
            starts: actor_start_count.clone(),
        })
        .unwrap();

        let quantity_on_start = Rc::new(Cell::new(None));
        node.add_strategy(PositionStartupStrategy {
            core: StrategyCore::new(StrategyConfig::default()),
            handle: node.handle(),
            quantity_on_start: quantity_on_start.clone(),
        })
        .unwrap();

        let result = tokio::time::timeout(Duration::from_secs(5), async {
            if run {
                node.run().await
            } else {
                node.start().await
            }
        })
        .await
        .expect("startup must complete");

        if fails {
            let error = result.expect_err("unrecovered position must prevent startup");

            let venue_qty = if side == Some(PositionSide::Short) {
                -5
            } else {
                5
            };

            assert_eq!(
                error.to_string(),
                format!(
                    "Unresolved positions during startup reconciliation for {client_id}: account={account_id}, instrument={instrument_id}, venue_position_id=None, venue_quantity={venue_qty}.000: missing avg_px_open for position recovery"
                ),
            );
            assert_eq!(quantity_on_start.get(), None);
            assert_eq!(
                node.kernel()
                    .cache()
                    .borrow()
                    .positions_open_count(None, None, None, None, None),
                0
            );
        } else {
            result.unwrap();

            let expected_qty = match (side, avg_px) {
                (Some(PositionSide::Long), Some(_)) => Decimal::from(5),
                (Some(PositionSide::Short), Some(_)) => Decimal::from(-5),
                _ => Decimal::ZERO,
            };

            assert_eq!(quantity_on_start.get(), Some(expected_qty));
        }

        assert_eq!(actor_start_count.get(), usize::from(!fails));
        assert_eq!(
            state.mass_status_requested.load(Ordering::Relaxed),
            reconciliation
        );
        assert_eq!(node.state(), NodeState::Stopped);
        assert!(!state.connected.load(Ordering::Relaxed));
        node.dispose();
    }

    #[rstest]
    #[case::flat_generated(PositionSide::Flat, true, None)]
    #[case::flat_generation_disabled(
        PositionSide::Flat,
        false,
        Some("generate_missing_orders is disabled")
    )]
    #[case::entry_price_mismatch(
        PositionSide::Long,
        true,
        Some("position recovery did not restore the reported average entry price")
    )]
    #[case::entry_price_mismatch_generation_disabled(
        PositionSide::Long,
        false,
        Some("generate_missing_orders is disabled")
    )]
    #[tokio::test]
    async fn test_startup_retained_position_recovery(
        #[case] side: PositionSide,
        #[case] generate_missing_orders: bool,
        #[case] expected_error: Option<&str>,
        #[values(false, true)] run: bool,
    ) {
        let account_id = AccountId::from("BLOCKING-REPORT-001");
        let client_id = ClientId::from("POSITION-STARTUP");
        let instrument = crypto_perpetual_ethusdt();
        let instrument_id = instrument.id();
        let state = StartupMassStatusClientState::default();

        let mut mass_status = ExecutionMassStatus::new(
            client_id,
            account_id,
            instrument_id.venue,
            UnixNanos::default(),
            None,
        );

        {
            mass_status.add_position_reports(vec![PositionStatusReport::new(
                account_id,
                instrument_id,
                side,
                if side == PositionSide::Flat {
                    Quantity::from("0.000")
                } else {
                    Quantity::from("5.000")
                },
                UnixNanos::from(1_000_000),
                UnixNanos::from(1_000_000),
                None,
                None,
                if side == PositionSide::Flat {
                    None
                } else {
                    Some(Decimal::from(3100))
                },
            )]);
        }

        *state.mass_status.lock() = Some(mass_status);

        let config = LiveNodeConfig {
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: true,
                generate_missing_orders,
                ..Default::default()
            },
            delay_post_stop: Duration::ZERO,
            timeout_disconnection: Duration::from_millis(50),
            ..Default::default()
        };

        let factory = StartupMassStatusExecutionClientFactory::new(
            state.clone(),
            StartupMassStatusBehavior::Available,
        )
        .with_identity(client_id, account_id, instrument_id.venue);
        let mut node = LiveNodeBuilder::from_config(config)
            .unwrap()
            .with_name("PositionStartupNode")
            .add_exec_client(
                Some("position-startup".to_string()),
                Box::new(factory),
                Box::new(StartupMassStatusExecutionClientConfig),
            )
            .unwrap()
            .build()
            .unwrap();
        node.kernel()
            .exec_engine
            .borrow_mut()
            .register_oms_type(StrategyId::external(), OmsType::Netting);
        let instrument = InstrumentAny::CryptoPerpetual(instrument);
        let order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument_id)
            .strategy_id(StrategyId::external())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("5.000"))
            .build();
        let fill = TestOrderEventStubs::filled(
            &order,
            &instrument,
            None,
            Some(PositionId::from(format!("{instrument_id}-EXTERNAL"))),
            Some(Price::from("3000.00")),
            Some(Quantity::from("5.000")),
            None,
            None,
            None,
            Some(account_id),
        );
        let position = Position::new(&instrument, fill.into());
        node.kernel()
            .cache()
            .borrow_mut()
            .add_position(&position, OmsType::Netting)
            .unwrap();
        node.kernel()
            .cache()
            .borrow_mut()
            .add_instrument(instrument)
            .unwrap();
        add_reconciliation_test_account(&node);
        let actor_start_count = Rc::new(Cell::new(0));
        node.add_actor(StartupActor {
            core: DataActorCore::new(DataActorConfig::default()),
            starts: actor_start_count.clone(),
        })
        .unwrap();

        let quantity_on_start = Rc::new(Cell::new(None));
        node.add_strategy(PositionStartupStrategy {
            core: StrategyCore::new(StrategyConfig::default()),
            handle: node.handle(),
            quantity_on_start: quantity_on_start.clone(),
        })
        .unwrap();

        let result = tokio::time::timeout(Duration::from_secs(5), async {
            if run {
                node.run().await
            } else {
                node.start().await
            }
        })
        .await
        .expect("startup must complete");

        if let Some(reason) = expected_error {
            let error = result.expect_err("unresolved retained position must prevent startup");

            let venue_qty = if side == PositionSide::Flat {
                "0"
            } else {
                "5.000"
            };

            assert_eq!(
                error.to_string(),
                format!(
                    "Unresolved positions during startup reconciliation for {client_id}: account={account_id}, instrument={instrument_id}, venue_position_id=None, venue_quantity={venue_qty}: {reason}"
                )
            );
            assert_eq!(quantity_on_start.get(), None);
            let cache = node.kernel().cache();
            let cache = cache.borrow();
            let positions =
                cache.positions_open(None, Some(&instrument_id), None, Some(&account_id), None);
            assert_eq!(positions.len(), 1);
            assert_eq!(positions[0].signed_decimal_qty(), Decimal::from(5));
            assert_eq!(positions[0].avg_px_open, dec!(3000.0));
        } else {
            result.unwrap();
            assert_eq!(quantity_on_start.get(), Some(Decimal::ZERO));
            assert_eq!(
                node.kernel().cache().borrow().positions_open_count(
                    None,
                    Some(&instrument_id),
                    None,
                    Some(&account_id),
                    None
                ),
                0
            );
        }

        assert_eq!(
            actor_start_count.get(),
            usize::from(expected_error.is_none())
        );
        assert!(state.mass_status_requested.load(Ordering::Relaxed));
        assert_eq!(node.state(), NodeState::Stopped);
        assert!(!state.connected.load(Ordering::Relaxed));
        node.dispose();
    }

    #[rstest]
    #[tokio::test]
    async fn test_startup_mass_status_registers_recovered_instrument_without_engine_borrow() {
        let config = LiveNodeConfig {
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: true,
                ..Default::default()
            },
            delay_post_stop: Duration::ZERO,
            ..Default::default()
        };

        let (mut node, state) = live_node_with_startup_mass_status_client(
            "RecoveredInstrumentStartup",
            config,
            StartupMassStatusBehavior::Unavailable,
        );
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let instrument_id = instrument.id();
        assert!(
            node.kernel()
                .cache()
                .borrow()
                .instrument(&instrument_id)
                .is_none()
        );
        *state.recovered_instrument.lock() = Some(instrument.clone());

        node.start().await.unwrap();

        assert_eq!(
            node.kernel().cache().borrow().instrument(&instrument_id),
            Some(&instrument)
        );
        assert_eq!(state.instrument_updates.load(Ordering::Relaxed), 1);
        assert!(state.mass_status_requested.load(Ordering::Relaxed));
        node.stop().await.unwrap();
        node.dispose();
    }

    #[rstest]
    #[tokio::test]
    async fn test_start_registers_account_while_execution_client_connects() {
        let config = LiveNodeConfig {
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: true,
                ..Default::default()
            },
            timeout_connection: Duration::from_millis(250),
            delay_post_stop: Duration::ZERO,
            ..Default::default()
        };

        let (mut node, state) = live_node_with_startup_mass_status_client(
            "ExecConnectAccountStartup",
            config,
            StartupMassStatusBehavior::Unavailable,
        );
        let account_id = AccountId::from("STARTUP-MASS-STATUS-001");

        let account = AccountState::new(
            account_id,
            AccountType::Margin,
            Vec::new(),
            Vec::new(),
            true,
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
            Some(Currency::USDT()),
        );

        *state.connect_account.lock() = Some(account.clone());

        node.start().await.unwrap();

        assert_eq!(node.state(), NodeState::Running);
        assert_eq!(
            node.kernel()
                .cache()
                .borrow()
                .account(&account_id)
                .and_then(|account| account.last_event()),
            Some(account),
        );
        assert!(state.mass_status_requested.load(Ordering::Relaxed));

        node.stop().await.unwrap();
        node.dispose();
    }

    #[rstest]
    #[tokio::test]
    async fn test_start_reconciles_order_for_instrument_sent_during_exec_connect() {
        let config = LiveNodeConfig {
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: true,
                ..Default::default()
            },
            delay_post_stop: Duration::ZERO,
            timeout_disconnection: Duration::from_millis(50),
            ..Default::default()
        };

        let (mut node, state) = live_node_with_startup_mass_status_client(
            "ExecConnectInstrumentStartup",
            config,
            StartupMassStatusBehavior::Available,
        );
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let instrument_id = instrument.id();
        let client_id = ClientId::from(StartupMassStatusExecutionClient::CLIENT_ID);
        let account_id = AccountId::from("STARTUP-MASS-STATUS-001");
        let client_order_id = ClientOrderId::from("O-EXEC-CONNECT");
        let venue_order_id = VenueOrderId::from("V-EXEC-CONNECT");
        let report = test_order_report(
            account_id,
            client_order_id,
            venue_order_id,
            OrderStatus::Accepted,
        );

        let mut mass_status = ExecutionMassStatus::new(
            client_id,
            account_id,
            instrument_id.venue,
            UnixNanos::default(),
            None,
        );

        mass_status.add_order_reports(vec![report]);
        *state.mass_status.lock() = Some(mass_status);
        *state.connect_instrument.lock() = Some(instrument.clone());

        node.start().await.unwrap();

        {
            let cache = node.kernel().cache();
            let cache = cache.borrow();
            assert_eq!(cache.instrument(&instrument_id), Some(&instrument));
            assert_eq!(
                cache.order(&client_order_id).map(|order| order.status()),
                Some(OrderStatus::Accepted)
            );
            assert_eq!(
                *state.registered_external_orders.lock(),
                vec![client_order_id]
            );
        }

        node.stop().await.unwrap();
        node.dispose();
    }

    #[rstest]
    #[tokio::test]
    async fn test_start_stop_request_during_exec_connect_flush_skips_reconciliation() {
        let config = LiveNodeConfig {
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: true,
                ..Default::default()
            },
            delay_post_stop: Duration::ZERO,
            timeout_disconnection: Duration::from_millis(50),
            ..Default::default()
        };

        let (mut node, state) = live_node_with_startup_mass_status_client(
            "ExecConnectFlushStop",
            config,
            StartupMassStatusBehavior::Unavailable,
        );
        let handle = node.handle();
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let topic = switchboard::get_instrument_topic(instrument.id());

        let handler = msgbus::TypedHandler::from({
            let handle = handle.clone();
            move |_: &InstrumentAny| handle.stop()
        });

        msgbus::subscribe_instruments(topic.into(), handler, None);
        *state.connect_instrument.lock() = Some(instrument);

        node.start().await.unwrap();

        assert!(!state.mass_status_requested.load(Ordering::Relaxed));
        assert_eq!(handle.state(), NodeState::Stopped);
        assert!(!state.connected.load(Ordering::Relaxed));

        node.dispose();
    }

    #[rstest]
    #[tokio::test]
    async fn test_start_leaves_data_sent_during_exec_connect_flush_queued() {
        let config = LiveNodeConfig {
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: true,
                ..Default::default()
            },
            delay_post_stop: Duration::ZERO,
            timeout_disconnection: Duration::from_millis(50),
            ..Default::default()
        };

        let (mut node, state) = live_node_with_startup_mass_status_client(
            "ExecConnectFlushBound",
            config,
            StartupMassStatusBehavior::Unavailable,
        );
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let instrument_id = instrument.id();
        let follow_up = InstrumentAny::CurrencyPair(currency_pair_btcusdt());
        let follow_up_id = follow_up.id();
        let topic = switchboard::get_instrument_topic(instrument_id);

        let handler = msgbus::TypedHandler::from({
            let follow_up = follow_up.clone();
            move |_: &InstrumentAny| {
                let event = DataEvent::Data(follow_up.clone().into());
                get_data_event_sender().send(event).unwrap();
            }
        });

        msgbus::subscribe_instruments(topic.into(), handler, None);
        *state.connect_instrument.lock() = Some(instrument.clone());

        node.start().await.unwrap();

        {
            let cache = node.kernel().cache();
            let cache = cache.borrow();
            assert_eq!(cache.instrument(&instrument_id), Some(&instrument));
            assert_eq!(cache.instrument(&follow_up_id), None);
        }

        node.stop().await.unwrap();

        assert_eq!(
            node.kernel().cache().borrow().instrument(&follow_up_id),
            Some(&follow_up)
        );

        node.dispose();
    }

    #[rstest]
    #[tokio::test]
    async fn test_startup_mass_status_registers_external_order_with_source_client() {
        let config = LiveNodeConfig {
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: true,
                ..Default::default()
            },
            delay_post_stop: Duration::ZERO,
            timeout_disconnection: Duration::from_millis(50),
            ..Default::default()
        };

        let instrument = crypto_perpetual_ethusdt();
        let instrument_id = instrument.id();
        let venue_client_id = ClientId::from("VENUE-CLIENT");
        let source_client_id = ClientId::from("ROUTING-CLIENT");
        let source_account_id = AccountId::from("ROUTING-001");
        let source_venue = Venue::from("ROUTING");
        let client_order_id = ClientOrderId::from("O-EXT-SOURCE");
        let venue_order_id = VenueOrderId::from("V-EXT-SOURCE");
        let venue_state = StartupMassStatusClientState::default();
        let source_state = StartupMassStatusClientState::default();
        let report = test_order_report(
            source_account_id,
            client_order_id,
            venue_order_id,
            OrderStatus::Accepted,
        );

        let mut mass_status = ExecutionMassStatus::new(
            source_client_id,
            source_account_id,
            source_venue,
            UnixNanos::default(),
            None,
        );

        mass_status.add_order_reports(vec![report]);
        *source_state.mass_status.lock() = Some(mass_status);

        let venue_factory = StartupMassStatusExecutionClientFactory::new(
            venue_state.clone(),
            StartupMassStatusBehavior::Unavailable,
        )
        .with_identity(
            venue_client_id,
            AccountId::from("VENUE-001"),
            instrument_id.venue,
        )
        .with_handles_all_order_venues();
        let source_factory = StartupMassStatusExecutionClientFactory::new(
            source_state.clone(),
            StartupMassStatusBehavior::Available,
        )
        .with_identity(source_client_id, source_account_id, source_venue)
        .with_handles_all_order_venues();
        let mut node = LiveNodeBuilder::from_config(config)
            .unwrap()
            .with_name("StartupMassStatusSourceNode")
            .add_exec_client(
                Some("venue-client".to_string()),
                Box::new(venue_factory),
                Box::new(StartupMassStatusExecutionClientConfig),
            )
            .unwrap()
            .add_exec_client(
                Some("source-client".to_string()),
                Box::new(source_factory),
                Box::new(StartupMassStatusExecutionClientConfig),
            )
            .unwrap()
            .build()
            .unwrap();
        node.kernel()
            .cache()
            .borrow_mut()
            .add_instrument(InstrumentAny::CryptoPerpetual(instrument))
            .unwrap();

        node.start().await.unwrap();

        assert_eq!(
            node.kernel()
                .cache()
                .borrow()
                .client_id(&client_order_id)
                .copied(),
            Some(source_client_id)
        );
        assert!(venue_state.registered_external_orders.lock().is_empty());
        assert_eq!(
            *source_state.registered_external_orders.lock(),
            vec![client_order_id]
        );

        node.stop().await.unwrap();
        node.dispose();
    }

    #[rstest]
    #[case("OTHER", "SOURCE-001", "SOURCE", "client ID")]
    #[case("SOURCE", "OTHER-001", "SOURCE", "account ID")]
    #[case("SOURCE", "SOURCE-001", "OTHER", "venue")]
    #[tokio::test]
    async fn test_startup_mass_status_rejects_mismatched_source_identity(
        #[case] reported_client_id: &str,
        #[case] reported_account_id: &str,
        #[case] reported_venue: &str,
        #[case] expected_error: &str,
    ) {
        let source_client_id = ClientId::from("SOURCE");
        let source_account_id = AccountId::from("SOURCE-001");
        let source_venue = Venue::from("SOURCE");
        let client_order_id = ClientOrderId::from("O-MISMATCHED-SOURCE");
        let venue_order_id = VenueOrderId::from("V-MISMATCHED-SOURCE");
        let state = StartupMassStatusClientState::default();

        let mut mass_status = ExecutionMassStatus::new(
            ClientId::from(reported_client_id),
            AccountId::from(reported_account_id),
            Venue::from(reported_venue),
            UnixNanos::default(),
            None,
        );

        mass_status.add_order_reports(vec![test_order_report(
            AccountId::from(reported_account_id),
            client_order_id,
            venue_order_id,
            OrderStatus::Accepted,
        )]);
        *state.mass_status.lock() = Some(mass_status);
        let mut node = live_node_with_available_mass_status(
            "StartupMassStatusIdentityNode",
            state.clone(),
            source_client_id,
            source_account_id,
            source_venue,
        );
        let raw_topic = MessagingSwitchboard::reconciliation_raw_order_status_report_topic();
        let raw_pattern: msgbus::MStr<msgbus::Pattern> = raw_topic.into();
        let (raw_handler, raw_saver) =
            nautilus_common::msgbus::stubs::get_any_saving_handler::<OrderStatusReport>(None);
        msgbus::subscribe_any(raw_pattern, raw_handler.clone(), None);
        let event_topic = switchboard::get_event_order_topic(StrategyId::from("EXTERNAL"));
        let (event_handler, event_saver) =
            nautilus_common::msgbus::stubs::get_typed_message_saving_handler::<OrderEventAny>(None);
        msgbus::subscribe_order_events(event_topic.into(), event_handler.clone(), None);

        let result = node.start().await;

        msgbus::unsubscribe_any(raw_pattern, &raw_handler);
        msgbus::unsubscribe_order_events(event_topic.into(), &event_handler);
        let error = result.expect_err("mismatched mass status identity should abort startup");

        assert!(
            format!("{error:#}").contains(expected_error),
            "unexpected error: {error:#}"
        );
        assert_eq!(node.state(), NodeState::Stopped);
        assert!(raw_saver.get_messages().is_empty());
        assert!(event_saver.get_messages().is_empty());
        assert!(
            node.kernel()
                .cache()
                .borrow()
                .order(&client_order_id)
                .is_none()
        );
        assert!(state.registered_external_orders.lock().is_empty());
        node.dispose();
    }

    #[rstest]
    #[case::missing_origin(None)]
    #[case::conflicting_origin(Some("OTHER"))]
    #[tokio::test]
    async fn test_startup_mass_status_warns_on_untrusted_cached_order_origin(
        #[case] cached_client_id: Option<&str>,
    ) {
        let source_client_id = ClientId::from("SOURCE-CLIENT");
        let source_account_id = AccountId::from("BLOCKING-REPORT-001");
        let source_venue = Venue::from("SOURCE");
        let client_order_id = ClientOrderId::from("O-UNTRUSTED-SOURCE");
        let venue_order_id = VenueOrderId::from("V-UNTRUSTED-SOURCE");
        let state = StartupMassStatusClientState::default();

        let mut mass_status = ExecutionMassStatus::new(
            source_client_id,
            source_account_id,
            source_venue,
            UnixNanos::default(),
            None,
        );

        mass_status.add_order_reports(vec![test_order_report(
            source_account_id,
            client_order_id,
            venue_order_id,
            OrderStatus::Canceled,
        )]);
        *state.mass_status.lock() = Some(mass_status);
        let mut node = live_node_with_available_mass_status(
            "StartupMassStatusUntrustedOriginNode",
            state.clone(),
            source_client_id,
            source_account_id,
            source_venue,
        );
        add_accepted_test_order_with_origin(
            &node,
            client_order_id,
            venue_order_id,
            cached_client_id.map(ClientId::from),
        );

        node.start()
            .await
            .expect("untrusted cached order origin should warn, not abort startup");

        assert!(state.registered_external_orders.lock().is_empty());

        {
            let cache = node.kernel().cache();
            let cache = cache.borrow();
            assert_eq!(
                cache.order(&client_order_id).unwrap().status(),
                OrderStatus::Canceled
            );
            assert_eq!(
                cache.client_id(&client_order_id).copied(),
                cached_client_id.map(ClientId::from)
            );
        }

        node.stop().await.unwrap();
        node.dispose();
    }

    #[rstest]
    #[tokio::test]
    async fn test_startup_mass_status_aborts_if_source_disappears_during_raw_publish() {
        let source_client_id = ClientId::from("SOURCE-CLIENT");
        let source_account_id = AccountId::from("BLOCKING-REPORT-001");
        let source_venue = Venue::from("SOURCE");
        let client_order_id = ClientOrderId::from("O-DISAPPEARING-SOURCE");
        let venue_order_id = VenueOrderId::from("V-DISAPPEARING-SOURCE");
        let state = StartupMassStatusClientState::default();

        let mut mass_status = ExecutionMassStatus::new(
            source_client_id,
            source_account_id,
            source_venue,
            UnixNanos::default(),
            None,
        );

        mass_status.add_order_reports(vec![test_order_report(
            source_account_id,
            client_order_id,
            venue_order_id,
            OrderStatus::Canceled,
        )]);
        *state.mass_status.lock() = Some(mass_status);
        let mut node = live_node_with_available_mass_status(
            "StartupMassStatusDisappearingSourceNode",
            state.clone(),
            source_client_id,
            source_account_id,
            source_venue,
        );
        add_accepted_test_order(&node, client_order_id, venue_order_id, source_client_id);

        let exec_engine = node.kernel().exec_engine().clone();
        let handler = ShareableMessageHandler::from_typed(move |_report: &OrderStatusReport| {
            exec_engine
                .borrow_mut()
                .deregister_client(source_client_id)
                .expect("source execution client should still be registered");
        });

        let raw_pattern: msgbus::MStr<msgbus::Pattern> =
            MessagingSwitchboard::reconciliation_raw_order_status_report_topic().into();
        msgbus::subscribe_any(raw_pattern, handler.clone(), None);

        let result = node.start().await;

        msgbus::unsubscribe_any(raw_pattern, &handler);
        let error = result.expect_err("disappearing source client should abort startup");
        assert!(
            error
                .to_string()
                .contains("disappeared during startup reconciliation"),
            "unexpected error: {error:#}"
        );
        assert_eq!(node.state(), NodeState::Stopped);
        assert!(state.registered_external_orders.lock().is_empty());
        assert_eq!(
            node.kernel()
                .cache()
                .borrow()
                .order(&client_order_id)
                .unwrap()
                .status(),
            OrderStatus::Accepted
        );

        node.dispose();
    }

    #[rstest]
    #[tokio::test]
    async fn test_strategy_start_failure_stops_partial_start_and_disposes_resources() {
        let config = LiveNodeConfig {
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: false,
                ..Default::default()
            },
            timeout_disconnection: Duration::from_millis(50),
            ..Default::default()
        };

        let (mut node, state) = live_node_with_startup_mass_status_client(
            "StrategyStartFailureNode",
            config,
            StartupMassStatusBehavior::Unavailable,
        );
        node.add_strategy(TestStrategy::new(StrategyConfig {
            strategy_id: Some(StrategyId::from("MANAGED-STOP-001")),
            manage_stop: true,
            ..Default::default()
        }))
        .unwrap();

        node.add_strategy(FailingStartStrategy::new(StrategyConfig {
            strategy_id: Some(StrategyId::from("FAILING-START-001")),
            order_id_tag: Some("002".to_string()),
            ..Default::default()
        }))
        .unwrap();

        let handle = node.handle();

        let err = node.start().await.expect_err("strategy start should fail");

        assert!(
            err.to_string()
                .contains("simulated live node strategy start failure"),
            "unexpected error: {err:#}"
        );
        assert_eq!(handle.state(), NodeState::Stopped);
        assert!(!state.connected.load(Ordering::Relaxed));
        assert!(node.kernel().trader().borrow().is_stopped());
        assert_eq!(node.kernel().trader().borrow().component_count(), 2);

        node.dispose();

        assert!(node.kernel().trader().borrow().is_disposed());
        assert_eq!(node.kernel().trader().borrow().component_count(), 0);
    }

    #[rstest]
    #[case(false)]
    #[case(true)]
    #[tokio::test]
    async fn test_strategy_stop_request_during_start_aborts_running_transition(#[case] run: bool) {
        let config = LiveNodeConfig {
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: false,
                ..Default::default()
            },
            delay_post_stop: Duration::from_millis(10),
            timeout_disconnection: Duration::from_millis(50),
            ..Default::default()
        };

        let (mut node, state) = live_node_with_startup_mass_status_client(
            "StrategyStopDuringStartNode",
            config,
            StartupMassStatusBehavior::Unavailable,
        );
        let handle = node.handle();
        let strategy_id = StrategyId::from("STOP-ON-START-001");
        let instrument = crypto_perpetual_ethusdt();
        let instrument_id = instrument.id();
        let account_id = AccountId::from("STARTUP-MASS-STATUS-001");
        let client_id = ClientId::from(StartupMassStatusExecutionClient::CLIENT_ID);
        let stop_count = Arc::new(AtomicUsize::new(0));

        node.kernel()
            .cache
            .borrow_mut()
            .add_instrument(InstrumentAny::CryptoPerpetual(instrument))
            .unwrap();
        let order = OrderTestBuilder::new(OrderType::Limit)
            .strategy_id(strategy_id)
            .instrument_id(instrument_id)
            .quantity(Quantity::from("1.0"))
            .price(Price::from("100.0"))
            .build();
        let submitted = TestOrderEventStubs::submitted(&order, account_id);
        node.kernel()
            .cache
            .borrow_mut()
            .add_order(order, None, Some(client_id), false)
            .unwrap();
        let order = node
            .kernel()
            .cache
            .borrow_mut()
            .update_order(&submitted)
            .unwrap();
        let accepted =
            TestOrderEventStubs::accepted(&order, account_id, VenueOrderId::from("V-STOP-001"));
        node.kernel()
            .cache
            .borrow_mut()
            .update_order(&accepted)
            .unwrap();

        node.add_strategy(StopOnStartStrategy::new(
            StrategyConfig {
                strategy_id: Some(strategy_id),
                ..Default::default()
            },
            handle.clone(),
            instrument_id,
            stop_count.clone(),
        ))
        .unwrap();

        let result = if run {
            node.run().await
        } else {
            node.start().await
        };

        assert!(result.is_ok(), "unexpected error: {result:#?}");
        assert_eq!(handle.state(), NodeState::Stopped);
        assert!(handle.should_stop());
        assert!(!state.connected.load(Ordering::Relaxed));
        assert!(node.kernel().trader().borrow().is_stopped());
        assert_eq!(stop_count.load(Ordering::Relaxed), 1);
        assert_eq!(state.cancel_orders_received.load(Ordering::Relaxed), 1);
        assert!(state.cancel_orders_while_connected.load(Ordering::Relaxed));

        node.dispose();

        assert!(node.kernel().trader().borrow().is_disposed());
        assert_eq!(node.kernel().trader().borrow().component_count(), 0);
    }

    #[rstest]
    #[tokio::test]
    async fn test_data_disconnect_failure_still_attempts_execution_disconnect() {
        let config = LiveNodeConfig {
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: false,
                ..Default::default()
            },
            ..Default::default()
        };

        let data_state = FailingDisconnectDataClientState::default();
        let exec_state = StartupMassStatusClientState::default();
        let mut node = LiveNodeBuilder::from_config(config)
            .unwrap()
            .with_name("DisconnectFailureNode")
            .add_data_client(
                Some("failing-disconnect-data".to_string()),
                Box::new(FailingDisconnectDataClientFactory::new(data_state.clone())),
                Box::new(FailingDisconnectDataClientConfig),
            )
            .unwrap()
            .add_exec_client(
                Some("startup-mass-status".to_string()),
                Box::new(StartupMassStatusExecutionClientFactory::new(
                    exec_state.clone(),
                    StartupMassStatusBehavior::Unavailable,
                )),
                Box::new(StartupMassStatusExecutionClientConfig),
            )
            .unwrap()
            .build()
            .unwrap();

        let err = node
            .kernel_mut()
            .disconnect_clients()
            .await
            .expect_err("data client disconnect should fail");
        node.dispose();

        assert_eq!(
            err.to_string(),
            "Failed to disconnect data clients: FAILING-DISCONNECT-DATA"
        );
        assert!(data_state.disconnect_attempted.load(Ordering::Relaxed));
        assert!(exec_state.disconnect_attempted.load(Ordering::Relaxed));
    }

    #[rstest]
    #[tokio::test(flavor = "current_thread")]
    async fn test_run_continues_when_mass_status_unavailable() {
        let config = LiveNodeConfig {
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: true,
                ..Default::default()
            },
            delay_post_stop: Duration::ZERO,
            timeout_disconnection: Duration::from_millis(50),
            ..Default::default()
        };

        let (mut node, state) = live_node_with_startup_mass_status_client(
            "RunStartupMassStatusUnavailableNode",
            config,
            StartupMassStatusBehavior::Unavailable,
        );
        let handle = node.handle();
        let stop_handle = handle.clone();

        tokio::spawn(async move {
            wait_until_async(
                || async { stop_handle.is_running() },
                Duration::from_secs(5),
            )
            .await;
            stop_handle.stop();
        });

        let result = node.run().await;

        assert!(result.is_ok(), "unexpected error: {result:#?}");
        assert!(state.mass_status_requested.load(Ordering::Relaxed));
        assert_eq!(handle.state(), NodeState::Stopped);
        assert!(!state.connected.load(Ordering::Relaxed));
    }

    #[rstest]
    #[case::expired(Duration::ZERO, false)]
    #[case::pending(Duration::from_millis(50), true)]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(flavor = "current_thread")
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_startup_reconciliation_times_out_waiting_for_mass_status(
        #[case] timeout: Duration,
        #[case] requested: bool,
        #[values(false, true)] run: bool,
    ) {
        let config = LiveNodeConfig {
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: true,
                ..Default::default()
            },
            timeout_reconciliation: timeout,
            timeout_disconnection: Duration::from_millis(50),
            ..Default::default()
        };

        let (mut node, state) = live_node_with_startup_mass_status_client(
            "StartupMassStatusTimeoutNode",
            config,
            StartupMassStatusBehavior::Pending,
        );
        let handle = node.handle();

        let result = dst::time::timeout(Duration::from_secs(1), async {
            if run {
                node.run().await
            } else {
                node.start().await
            }
        })
        .await;

        assert!(
            result.is_ok(),
            "startup reconciliation timeout should fire before the test timeout"
        );
        let err = result
            .unwrap()
            .expect_err("startup should fail on reconciliation timeout");
        let err = format!("{err:#}");

        let expected = if requested {
            format!(
                "Startup reconciliation timeout reached while requesting mass status from {}",
                StartupMassStatusExecutionClient::CLIENT_ID,
            )
        } else {
            "Startup reconciliation timeout reached".to_string()
        };

        assert_eq!(err, expected);
        assert_eq!(
            state.mass_status_requested.load(Ordering::Relaxed),
            requested
        );
        assert!(state.disconnect_attempted.load(Ordering::Relaxed));
        assert_eq!(handle.state(), NodeState::Stopped);
        assert!(!state.connected.load(Ordering::Relaxed));
    }

    #[rstest]
    #[case::start(false)]
    #[case::run(true)]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(start_paused = true)
    )]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_startup_reconciliation_shares_deadline_across_clients(#[case] run: bool) {
        let config = LiveNodeConfig {
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: true,
                ..Default::default()
            },
            timeout_reconciliation: Duration::from_millis(100),
            delay_post_stop: Duration::ZERO,
            ..Default::default()
        };

        let mut builder = LiveNodeBuilder::from_config(config).unwrap();

        let states = [("ALPHA", "ALPHA-001"), ("BETA", "BETA-001")].map(|(venue, account_id)| {
            let state = StartupMassStatusClientState {
                mass_status_delay: Duration::from_millis(60),
                ..Default::default()
            };

            (Venue::from(venue), AccountId::from(account_id), state)
        });

        for (venue, account_id, state) in &states {
            let factory = StartupMassStatusExecutionClientFactory::new(
                state.clone(),
                StartupMassStatusBehavior::Unavailable,
            )
            .with_identity(ClientId::from(venue.as_str()), *account_id, *venue);

            builder = builder
                .add_exec_client(
                    Some(venue.to_string()),
                    Box::new(factory),
                    Box::new(StartupMassStatusExecutionClientConfig),
                )
                .unwrap();
        }

        let mut node = builder.build().unwrap();
        let [_, last_client]: [ClientId; 2] = node
            .kernel()
            .exec_engine
            .borrow()
            .client_ids()
            .try_into()
            .unwrap();

        let quantity_on_start = Rc::new(Cell::new(None));
        node.add_strategy(PositionStartupStrategy {
            core: StrategyCore::new(StrategyConfig::default()),
            handle: node.handle(),
            quantity_on_start: quantity_on_start.clone(),
        })
        .unwrap();

        let error = dst::time::timeout(Duration::from_secs(1), async {
            if run {
                node.run().await
            } else {
                node.start().await
            }
        })
        .await
        .expect("startup should finish within the test timeout")
        .expect_err("both requests must share the startup reconciliation deadline");

        assert_eq!(
            error.to_string(),
            format!(
                "Startup reconciliation timeout reached while requesting mass status from {last_client}"
            )
        );
        assert_eq!(quantity_on_start.get(), None);
        assert_eq!(node.state(), NodeState::Stopped);

        for (_, _, state) in states {
            assert!(state.mass_status_requested.load(Ordering::Relaxed));
            assert!(state.disconnect_attempted.load(Ordering::Relaxed));
            assert!(!state.connected.load(Ordering::Relaxed));
        }
    }

    #[rstest]
    #[tokio::test(flavor = "current_thread")]
    async fn test_maintenance_dispatcher_audits_stale_own_book_orders() {
        let config = LiveNodeConfig {
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: false,
                own_books_audit_interval_secs: Some(0.1),
                ..Default::default()
            },
            delay_post_stop: Duration::ZERO,
            ..Default::default()
        };

        let mut node = LiveNode::build("MaintenanceTestNode".to_string(), Some(config)).unwrap();
        let handle = node.handle();
        let cache = node.kernel().cache();
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
        let instrument_id = instrument.id();
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument_id)
            .client_order_id(ClientOrderId::from("O-STALE-OWN-BOOK"))
            .quantity(Quantity::from("1.000"))
            .price(Price::from("3000.00"))
            .build();
        let client_order_id = order.client_order_id();

        let driver = async {
            wait_until_async(|| async { handle.is_running() }, Duration::from_secs(2)).await;

            {
                let mut cache = cache.borrow_mut();
                cache.add_instrument(instrument).unwrap();
                // No cached order owns this entry, so the next audit must remove it
                cache.update_own_order_book(&order);
                assert!(
                    cache
                        .own_order_book(&instrument_id)
                        .unwrap()
                        .is_order_in_book(&client_order_id)
                );
            }

            wait_until_async(
                || async {
                    !cache
                        .borrow()
                        .own_order_book(&instrument_id)
                        .unwrap()
                        .is_order_in_book(&client_order_id)
                },
                Duration::from_secs(2),
            )
            .await;

            handle.stop();
        };

        let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(node.run(), driver)
        })
        .await
        .expect("maintenance removes the stale entry before shutdown");

        result.unwrap();

        assert_eq!(handle.state(), NodeState::Stopped);
        assert_eq!(
            cache
                .borrow()
                .own_order_book(&instrument_id)
                .unwrap()
                .bids()
                .count(),
            0
        );
    }

    #[rstest]
    #[tokio::test(flavor = "current_thread")]
    async fn test_queue_monitor_unset_does_not_publish() {
        let config = LiveNodeConfig {
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: false,
                ..Default::default()
            },
            delay_post_stop: Duration::from_millis(50),
            ..Default::default()
        };

        let mut node = LiveNode::build("QueueMonitorUnsetNode".to_string(), Some(config)).unwrap();
        let handle = node.handle();
        let received = Rc::new(RefCell::new(Vec::<QueueStateChanged>::new()));

        let handler = ShareableMessageHandler::from_typed({
            let received = received.clone();
            move |event: &QueueStateChanged| received.borrow_mut().push(event.clone())
        });

        msgbus::subscribe_any(
            MessagingSwitchboard::queue_state_changed_pattern(None),
            handler,
            None,
        );
        let stop_handle = handle.clone();

        tokio::spawn(async move {
            wait_until_async(
                || async { stop_handle.is_running() },
                Duration::from_secs(5),
            )
            .await;
            tokio::time::sleep(Duration::from_millis(250)).await;
            stop_handle.stop();
        });

        let result = tokio::time::timeout(Duration::from_secs(5), node.run()).await;

        assert!(result.is_ok(), "run() should complete within timeout");
        assert!(result.unwrap().is_ok(), "run() should succeed");
        assert_eq!(handle.state(), NodeState::Stopped);
        assert!(received.borrow().is_empty());
        msgbus::get_message_bus().borrow_mut().dispose();
    }

    #[rstest]
    #[tokio::test(flavor = "current_thread")]
    async fn test_continuous_reconciliation_does_not_block_on_report_generation() {
        let config = LiveNodeConfig {
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: false,
                open_check_interval_secs: Some(0.1),
                ..Default::default()
            },
            delay_post_stop: Duration::from_millis(50),
            ..Default::default()
        };

        let query_order_received = Arc::new(AtomicBool::new(false));
        let blocking_order_report_requested = Arc::new(AtomicBool::new(false));
        let position_report_requested = Arc::new(AtomicBool::new(false));
        let instrument_received = Arc::new(AtomicBool::new(false));
        let mut node = live_node_with_blocking_exec_client(
            "NonBlockingReconciliationNode",
            config,
            query_order_received.clone(),
            blocking_order_report_requested.clone(),
            position_report_requested.clone(),
            instrument_received,
            None,
        );
        let handle = node.handle();

        let client_id = ClientId::from("BLOCKING-REPORT");
        let account_id = AccountId::from("BLOCKING-REPORT-001");
        let venue_order_id = VenueOrderId::from("V-NONBLOCK-001");
        let instrument = crypto_perpetual_ethusdt();
        let instrument_id = instrument.id();
        let client_order_id = ClientOrderId::from("O-NONBLOCK-001");

        node.kernel()
            .cache
            .borrow_mut()
            .add_instrument(InstrumentAny::CryptoPerpetual(instrument))
            .unwrap();
        let order = OrderTestBuilder::new(OrderType::Limit)
            .client_order_id(client_order_id)
            .instrument_id(instrument_id)
            .quantity(Quantity::from("10.0"))
            .price(Price::from("100.0"))
            .build();
        let submitted = TestOrderEventStubs::submitted(&order, account_id);
        node.kernel()
            .cache
            .borrow_mut()
            .add_order(order, None, Some(client_id), false)
            .unwrap();
        let order = node
            .kernel()
            .cache
            .borrow_mut()
            .update_order(&submitted)
            .unwrap();
        let accepted = TestOrderEventStubs::accepted(&order, account_id, venue_order_id);
        node.kernel()
            .cache
            .borrow_mut()
            .update_order(&accepted)
            .unwrap();

        let stop_handle = handle.clone();
        let order_report_observed = blocking_order_report_requested.clone();

        tokio::spawn(async move {
            wait_until_async(
                || async { stop_handle.is_running() },
                Duration::from_secs(5),
            )
            .await;
            wait_until_async(
                || async { order_report_observed.load(Ordering::Relaxed) },
                Duration::from_secs(5),
            )
            .await;
            stop_handle.stop();
        });

        let result = tokio::time::timeout(Duration::from_secs(2), node.run()).await;

        assert!(
            result.is_ok(),
            "run() should not block on report generation"
        );
        assert!(
            result.unwrap().is_ok(),
            "run() should stop cleanly after continuous reconciliation fires"
        );
        assert!(blocking_order_report_requested.load(Ordering::Relaxed));
        assert!(!query_order_received.load(Ordering::Relaxed));
        assert!(!position_report_requested.load(Ordering::Relaxed));
        assert_eq!(handle.state(), NodeState::Stopped);
    }

    #[rstest]
    #[tokio::test(flavor = "current_thread")]
    async fn test_continuous_report_reconciliation_serializes_open_and_position_requests() {
        let config = LiveNodeConfig {
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: false,
                inflight_check_interval_ms: 0,
                open_check_interval_secs: Some(0.1),
                position_check_interval_secs: Some(0.1),
                ..Default::default()
            },
            delay_post_stop: Duration::from_millis(50),
            ..Default::default()
        };

        let query_order_received = Arc::new(AtomicBool::new(false));
        let blocking_order_report_requested = Arc::new(AtomicBool::new(false));
        let position_report_requested = Arc::new(AtomicBool::new(false));
        let instrument_received = Arc::new(AtomicBool::new(false));
        let mut node = live_node_with_blocking_exec_client(
            "SerializedReportReconciliationNode",
            config,
            query_order_received.clone(),
            blocking_order_report_requested.clone(),
            position_report_requested.clone(),
            instrument_received,
            None,
        );
        let handle = node.handle();

        let stop_handle = handle.clone();
        let order_report_observed = blocking_order_report_requested.clone();

        tokio::spawn(async move {
            wait_until_async(
                || async { stop_handle.is_running() },
                Duration::from_secs(5),
            )
            .await;
            wait_until_async(
                || async { order_report_observed.load(Ordering::Relaxed) },
                Duration::from_secs(5),
            )
            .await;
            tokio::time::sleep(Duration::from_millis(250)).await;
            stop_handle.stop();
        });

        let result = tokio::time::timeout(Duration::from_secs(2), node.run()).await;

        assert!(
            result.is_ok(),
            "run() should not block while a report request is pending"
        );
        assert!(
            result.unwrap().is_ok(),
            "run() should stop cleanly after serializing report reconciliation"
        );
        assert!(blocking_order_report_requested.load(Ordering::Relaxed));
        assert!(!position_report_requested.load(Ordering::Relaxed));
        assert!(!query_order_received.load(Ordering::Relaxed));
        assert_eq!(handle.state(), NodeState::Stopped);
    }

    #[rstest]
    #[tokio::test(flavor = "current_thread")]
    async fn test_continuous_report_reconciliation_runs_position_after_open_completes() {
        let config = LiveNodeConfig {
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: false,
                inflight_check_interval_ms: 0,
                open_check_interval_secs: Some(0.1),
                position_check_interval_secs: Some(0.1),
                ..Default::default()
            },
            delay_post_stop: Duration::from_millis(50),
            ..Default::default()
        };

        let query_order_received = Arc::new(AtomicBool::new(false));
        let blocking_order_report_requested = Arc::new(AtomicBool::new(false));
        let position_report_requested = Arc::new(AtomicBool::new(false));
        let instrument_received = Arc::new(AtomicBool::new(false));
        let report_release = Arc::new(tokio::sync::Notify::new());
        let mut node = live_node_with_blocking_exec_client(
            "AlternatingReportReconciliationNode",
            config,
            query_order_received.clone(),
            blocking_order_report_requested.clone(),
            position_report_requested.clone(),
            instrument_received,
            Some(report_release.clone()),
        );
        let handle = node.handle();

        let stop_handle = handle.clone();
        let order_report_observed = blocking_order_report_requested.clone();
        let position_report_observed = position_report_requested.clone();

        tokio::spawn(async move {
            wait_until_async(
                || async { stop_handle.is_running() },
                Duration::from_secs(5),
            )
            .await;
            wait_until_async(
                || async { order_report_observed.load(Ordering::Relaxed) },
                Duration::from_secs(5),
            )
            .await;
            report_release.notify_one();
            wait_until_async(
                || async { position_report_observed.load(Ordering::Relaxed) },
                Duration::from_secs(5),
            )
            .await;
            stop_handle.stop();
        });

        let result = tokio::time::timeout(Duration::from_secs(2), node.run()).await;

        assert!(
            result.is_ok(),
            "run() should not block when alternating report reconciliation checks"
        );
        assert!(
            result.unwrap().is_ok(),
            "run() should stop cleanly after the position report request fires"
        );
        assert!(blocking_order_report_requested.load(Ordering::Relaxed));
        assert!(position_report_requested.load(Ordering::Relaxed));
        assert!(!query_order_received.load(Ordering::Relaxed));
        assert_eq!(handle.state(), NodeState::Stopped);
    }

    #[rstest]
    #[tokio::test(flavor = "current_thread")]
    async fn test_instrument_update_during_open_order_report_does_not_panic() {
        let config = LiveNodeConfig {
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: false,
                open_check_interval_secs: Some(0.1),
                ..Default::default()
            },
            delay_post_stop: Duration::from_millis(50),
            ..Default::default()
        };

        let query_order_received = Arc::new(AtomicBool::new(false));
        let blocking_order_report_requested = Arc::new(AtomicBool::new(false));
        let position_report_requested = Arc::new(AtomicBool::new(false));
        let instrument_received = Arc::new(AtomicBool::new(false));
        let order_report_release = Arc::new(tokio::sync::Notify::new());
        let mut node = live_node_with_blocking_exec_client(
            "InstrumentUpdateDuringReportNode",
            config,
            query_order_received.clone(),
            blocking_order_report_requested.clone(),
            position_report_requested.clone(),
            instrument_received.clone(),
            Some(order_report_release.clone()),
        );
        let handle = node.handle();

        let client_id = ClientId::from("BLOCKING-REPORT");
        let account_id = AccountId::from("BLOCKING-REPORT-001");
        let venue_order_id = VenueOrderId::from("V-INST-001");
        let instrument = crypto_perpetual_ethusdt();
        let instrument_id = instrument.id();
        let client_order_id = ClientOrderId::from("O-INST-001");

        node.kernel()
            .cache
            .borrow_mut()
            .add_instrument(InstrumentAny::CryptoPerpetual(instrument))
            .unwrap();
        let order = OrderTestBuilder::new(OrderType::Limit)
            .client_order_id(client_order_id)
            .instrument_id(instrument_id)
            .quantity(Quantity::from("10.0"))
            .price(Price::from("100.0"))
            .build();
        let submitted = TestOrderEventStubs::submitted(&order, account_id);
        node.kernel()
            .cache
            .borrow_mut()
            .add_order(order, None, Some(client_id), false)
            .unwrap();
        let order = node
            .kernel()
            .cache
            .borrow_mut()
            .update_order(&submitted)
            .unwrap();
        let accepted = TestOrderEventStubs::accepted(&order, account_id, venue_order_id);
        node.kernel()
            .cache
            .borrow_mut()
            .update_order(&accepted)
            .unwrap();

        let stop_handle = handle.clone();
        let order_report_observed = blocking_order_report_requested.clone();
        let instrument_observed = instrument_received.clone();

        tokio::spawn(async move {
            wait_until_async(
                || async { stop_handle.is_running() },
                Duration::from_secs(5),
            )
            .await;
            wait_until_async(
                || async { order_report_observed.load(Ordering::Relaxed) },
                Duration::from_secs(5),
            )
            .await;

            let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
            let topic = switchboard::get_instrument_topic(instrument.id());
            msgbus::publish_instrument(topic, &instrument);
            assert!(instrument_observed.load(Ordering::Relaxed));
            order_report_release.notify_one();
            stop_handle.stop();
        });

        let result = tokio::time::timeout(Duration::from_secs(3), node.run()).await;

        assert!(
            result.is_ok(),
            "run() should not panic when an instrument update arrives during report generation"
        );
        assert!(
            result.unwrap().is_ok(),
            "run() should stop cleanly after delivering instrument updates"
        );
        assert!(blocking_order_report_requested.load(Ordering::Relaxed));
        assert!(instrument_received.load(Ordering::Relaxed));
        assert!(!query_order_received.load(Ordering::Relaxed));
        assert!(!position_report_requested.load(Ordering::Relaxed));
        assert_eq!(handle.state(), NodeState::Stopped);
    }

    #[rstest]
    #[tokio::test(flavor = "current_thread")]
    async fn test_instrument_update_during_position_report_does_not_panic() {
        let config = LiveNodeConfig {
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: false,
                inflight_check_interval_ms: 0,
                position_check_interval_secs: Some(0.1),
                ..Default::default()
            },
            delay_post_stop: Duration::from_millis(50),
            ..Default::default()
        };

        let query_order_received = Arc::new(AtomicBool::new(false));
        let blocking_order_report_requested = Arc::new(AtomicBool::new(false));
        let position_report_requested = Arc::new(AtomicBool::new(false));
        let instrument_received = Arc::new(AtomicBool::new(false));
        let position_report_release = Arc::new(tokio::sync::Notify::new());
        let mut node = live_node_with_blocking_exec_client(
            "InstrumentUpdateDuringPositionReportNode",
            config,
            query_order_received.clone(),
            blocking_order_report_requested.clone(),
            position_report_requested.clone(),
            instrument_received.clone(),
            Some(position_report_release.clone()),
        );
        let handle = node.handle();

        let stop_handle = handle.clone();
        let position_report_observed = position_report_requested.clone();
        let instrument_observed = instrument_received.clone();

        tokio::spawn(async move {
            wait_until_async(
                || async { stop_handle.is_running() },
                Duration::from_secs(5),
            )
            .await;
            wait_until_async(
                || async { position_report_observed.load(Ordering::Relaxed) },
                Duration::from_secs(5),
            )
            .await;

            let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
            let topic = switchboard::get_instrument_topic(instrument.id());
            msgbus::publish_instrument(topic, &instrument);
            assert!(instrument_observed.load(Ordering::Relaxed));
            position_report_release.notify_one();
            stop_handle.stop();
        });

        let result = tokio::time::timeout(Duration::from_secs(3), node.run()).await;

        assert!(
            result.is_ok(),
            "run() should not panic when an instrument update arrives during position reports"
        );
        assert!(
            result.unwrap().is_ok(),
            "run() should stop cleanly after delivering instrument updates"
        );
        assert!(position_report_requested.load(Ordering::Relaxed));
        assert!(instrument_received.load(Ordering::Relaxed));
        assert!(!query_order_received.load(Ordering::Relaxed));
        assert!(!blocking_order_report_requested.load(Ordering::Relaxed));
        assert_eq!(handle.state(), NodeState::Stopped);
    }

    #[rstest]
    #[tokio::test(flavor = "current_thread")]
    async fn test_position_only_continuous_reconciliation_requests_reports() {
        let config = LiveNodeConfig {
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: false,
                inflight_check_interval_ms: 0,
                position_check_interval_secs: Some(0.1),
                ..Default::default()
            },
            delay_post_stop: Duration::from_millis(50),
            ..Default::default()
        };

        let query_order_received = Arc::new(AtomicBool::new(false));
        let blocking_order_report_requested = Arc::new(AtomicBool::new(false));
        let position_report_requested = Arc::new(AtomicBool::new(false));
        let instrument_received = Arc::new(AtomicBool::new(false));
        let mut node = live_node_with_blocking_exec_client(
            "PositionOnlyReconciliationNode",
            config,
            query_order_received.clone(),
            blocking_order_report_requested.clone(),
            position_report_requested.clone(),
            instrument_received,
            None,
        );
        let handle = node.handle();

        let stop_handle = handle.clone();
        let position_report_observed = position_report_requested.clone();

        tokio::spawn(async move {
            wait_until_async(
                || async { stop_handle.is_running() },
                Duration::from_secs(5),
            )
            .await;
            wait_until_async(
                || async { position_report_observed.load(Ordering::Relaxed) },
                Duration::from_secs(5),
            )
            .await;
            stop_handle.stop();
        });

        let result = tokio::time::timeout(Duration::from_secs(2), node.run()).await;

        assert!(
            result.is_ok(),
            "run() should not block when only position reconciliation is configured"
        );
        assert!(
            result.unwrap().is_ok(),
            "run() should stop cleanly after requesting position reports"
        );
        assert!(!query_order_received.load(Ordering::Relaxed));
        assert!(!blocking_order_report_requested.load(Ordering::Relaxed));
        assert!(position_report_requested.load(Ordering::Relaxed));
        assert_eq!(handle.state(), NodeState::Stopped);
    }

    const REPORT_CHECK_INTERVAL: Duration = Duration::from_millis(100);

    fn shutdown_report_test_config(
        open_check_interval_secs: Option<f64>,
        position_check_interval_secs: Option<f64>,
    ) -> LiveNodeConfig {
        LiveNodeConfig {
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: false,
                inflight_check_interval_ms: 0,
                inflight_check_threshold_ms: 0,
                open_check_interval_secs,
                open_check_lookback_mins: None,
                open_check_threshold_ms: 0,
                open_check_missing_retries: 1,
                open_check_open_only: false,
                max_single_order_queries_per_cycle: 1,
                single_order_query_delay_ms: 0,
                position_check_interval_secs,
                ..Default::default()
            },
            timeout_reconciliation: Duration::from_secs(10),
            delay_post_stop: Duration::from_secs(5),
            logging: LoggerConfig {
                bypass_logging: true,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    async fn yield_until(mut condition: impl FnMut() -> bool) {
        let started = std::time::Instant::now();

        while !condition() {
            assert!(
                started.elapsed() < Duration::from_secs(1),
                "Timed out waiting for condition"
            );
            tokio::task::yield_now().await;
        }
    }

    #[rstest]
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn test_open_report_completed_during_shutdown_applies_without_targeted_query() {
        let state = BlockingReportClientState::default();
        let release = Arc::new(tokio::sync::Notify::new());
        let client_order_id = ClientOrderId::from("O-SHUTDOWN-OPEN");
        let venue_order_id = VenueOrderId::from("V-SHUTDOWN-OPEN");
        let factory = BlockingReportExecutionClientFactory::configurable(
            ClientId::from("BLOCKING-REPORT"),
            AccountId::from("BLOCKING-REPORT-001"),
            state.clone(),
        )
        .with_order_reports(vec![canceled_order_report(client_order_id, venue_order_id)]);
        let mut factory = factory;
        factory.report_release = Some(release.clone());
        let mut node = reconciliation_node(
            "ShutdownOpenReportNode",
            shutdown_report_test_config(Some(REPORT_CHECK_INTERVAL.as_secs_f64()), None),
            factory,
        );
        add_accepted_test_order(
            &node,
            client_order_id,
            venue_order_id,
            ClientId::from("BLOCKING-REPORT"),
        );
        // Absent from the bulk report: reconciling it would issue a targeted
        // query, so the empty targeted assertion below pins the follow-up
        // suppression rather than holding vacuously.
        let missing_client_order_id = ClientOrderId::from("O-SHUTDOWN-OPEN-MISSING");
        add_accepted_test_order(
            &node,
            missing_client_order_id,
            VenueOrderId::from("V-SHUTDOWN-OPEN-MISSING"),
            ClientId::from("BLOCKING-REPORT"),
        );
        let strategy_id = node
            .kernel()
            .cache()
            .borrow()
            .order(&client_order_id)
            .unwrap()
            .strategy_id();
        let event_topic = switchboard::get_event_order_topic(strategy_id);
        let (event_handler, event_saver) =
            nautilus_common::msgbus::stubs::get_typed_message_saving_handler::<OrderEventAny>(None);
        msgbus::subscribe_order_events(event_topic.into(), event_handler.clone(), None);
        let handle = node.handle();
        let driver_handle = handle.clone();
        let requested = state.bulk_order_report_requested.clone();
        let cache = node.kernel().cache();

        let driver = async move {
            yield_until(|| driver_handle.is_running()).await;
            tokio::time::advance(REPORT_CHECK_INTERVAL).await;
            yield_until(|| requested.load(Ordering::Relaxed)).await;
            driver_handle.stop();
            tokio::time::advance(REPORT_CHECK_INTERVAL).await;
            yield_until(|| driver_handle.state() == NodeState::ShuttingDown).await;
            release.notify_one();
            yield_until(|| {
                cache.borrow().order(&client_order_id).unwrap().status() == OrderStatus::Canceled
            })
            .await;

            tokio::time::advance(Duration::from_secs(5)).await;
        };

        let (result, ()) = tokio::join!(node.run(), driver);
        msgbus::unsubscribe_order_events(event_topic.into(), &event_handler);

        assert!(result.is_ok());
        assert_eq!(
            node.kernel()
                .cache()
                .borrow()
                .order(&client_order_id)
                .unwrap()
                .status(),
            OrderStatus::Canceled,
        );
        assert!(!event_saver.get_messages().is_empty());
        assert!(state.targeted_order_report_ids.lock().is_empty());

        node.exec_manager_mut()
            .register_inflight(missing_client_order_id, UUID4::new());
        tokio::time::advance(Duration::from_millis(1)).await;
        let inflight = node.exec_manager_mut().check_inflight_orders();
        assert!(
            inflight.queries.iter().any(|cmd| matches!(
                cmd,
                TradingCommand::QueryOrder(query)
                    if query.client_order_id == missing_client_order_id
            )),
            "targeted-query marker was not cleaned when the follow-up was suppressed",
        );
    }

    #[rstest]
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn test_targeted_report_completed_during_shutdown_is_applied() {
        let state = BlockingReportClientState::default();
        let release = Arc::new(tokio::sync::Notify::new());
        let client_order_id = ClientOrderId::from("O-SHUTDOWN-TARGETED");
        let venue_order_id = VenueOrderId::from("V-SHUTDOWN-TARGETED");
        let factory = BlockingReportExecutionClientFactory::configurable(
            ClientId::from("BLOCKING-REPORT"),
            AccountId::from("BLOCKING-REPORT-001"),
            state.clone(),
        )
        .with_order_reports(Vec::new())
        .with_targeted_order_report(canceled_order_report(client_order_id, venue_order_id))
        .with_targeted_report_release(release.clone());
        let mut node = reconciliation_node(
            "ShutdownTargetedReportNode",
            shutdown_report_test_config(Some(REPORT_CHECK_INTERVAL.as_secs_f64()), None),
            factory,
        );
        add_accepted_test_order(
            &node,
            client_order_id,
            venue_order_id,
            ClientId::from("BLOCKING-REPORT"),
        );
        let handle = node.handle();
        let driver_handle = handle.clone();
        let targeted_ids = state.targeted_order_report_ids.clone();
        let cache = node.kernel().cache();

        let driver = async move {
            yield_until(|| driver_handle.is_running()).await;
            tokio::time::advance(REPORT_CHECK_INTERVAL).await;
            yield_until(|| !targeted_ids.lock().is_empty()).await;
            driver_handle.stop();
            tokio::time::advance(REPORT_CHECK_INTERVAL).await;
            yield_until(|| driver_handle.state() == NodeState::ShuttingDown).await;
            release.notify_one();
            yield_until(|| {
                cache.borrow().order(&client_order_id).unwrap().status() == OrderStatus::Canceled
            })
            .await;

            tokio::time::advance(Duration::from_secs(5)).await;
        };

        let (result, ()) = tokio::join!(node.run(), driver);

        assert!(result.is_ok());
        assert_eq!(
            node.kernel()
                .cache()
                .borrow()
                .order(&client_order_id)
                .unwrap()
                .status(),
            OrderStatus::Canceled,
        );
        assert_eq!(
            state.targeted_order_report_ids.lock().as_slice(),
            &[client_order_id]
        );

        node.exec_manager_mut()
            .register_inflight(client_order_id, UUID4::new());
        tokio::time::advance(Duration::from_millis(1)).await;
        let inflight = node.exec_manager_mut().check_inflight_orders();
        assert!(
            inflight.queries.iter().any(|cmd| matches!(
                cmd,
                TradingCommand::QueryOrder(query) if query.client_order_id == client_order_id
            )),
            "targeted-query marker was not cleaned by reconciliation",
        );
    }

    #[rstest]
    #[case::inline(false, 0)]
    #[case::worker(true, 0)]
    #[case::worker_delayed(true, 20_000_000)]
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn test_position_report_completed_during_shutdown_does_not_start_fill_report(
        #[case] worker: bool,
        #[case] report_cpu_ns: u64,
    ) {
        let state = BlockingReportClientState::default();
        state.report_worker.store(worker, Ordering::Relaxed);
        state.report_cpu_ns.store(report_cpu_ns, Ordering::Relaxed);
        let release = Arc::new(tokio::sync::Notify::new());
        let factory = BlockingReportExecutionClientFactory::configurable(
            ClientId::from("BLOCKING-REPORT"),
            AccountId::from("BLOCKING-REPORT-001"),
            state.clone(),
        )
        .with_position_reports(vec![reconciliation_position_report(Quantity::from("1.0"))]);
        let mut factory = factory;
        factory.report_release = Some(release.clone());
        let mut node = reconciliation_node(
            "ShutdownPositionReportNode",
            shutdown_report_test_config(None, Some(REPORT_CHECK_INTERVAL.as_secs_f64())),
            factory,
        );
        let handle = node.handle();
        let driver_handle = handle.clone();
        let requested = state.position_report_requested.clone();
        let disposed = state.position_reports_disposed.clone();
        let finalized = state.position_reports_finalized.clone();

        let driver = async move {
            yield_until(|| driver_handle.is_running()).await;
            tokio::time::advance(REPORT_CHECK_INTERVAL).await;
            yield_until(|| requested.load(Ordering::Relaxed)).await;
            driver_handle.stop();
            tokio::time::advance(REPORT_CHECK_INTERVAL).await;
            yield_until(|| driver_handle.state() == NodeState::ShuttingDown).await;
            let shutdown_time = tokio::time::Instant::now();
            release.notify_one();
            yield_until(|| {
                if worker {
                    disposed.load(Ordering::Acquire)
                } else {
                    finalized.load(Ordering::Relaxed) == 1
                }
            })
            .await;

            assert_eq!(tokio::time::Instant::now(), shutdown_time);

            tokio::time::advance(Duration::from_secs(5)).await;
        };

        let (result, ()) = tokio::join!(node.run(), driver);

        assert!(result.is_ok());
        assert!(state.report_response_returned.load(Ordering::Relaxed));
        assert_eq!(state.fill_report_count.load(Ordering::Relaxed), 0);
        assert_eq!(
            state.position_reports_finalized.load(Ordering::Relaxed),
            usize::from(!worker)
        );
        assert!(state.position_reports_disposed.load(Ordering::Acquire));
        assert_eq!(state.report_collections_active.load(Ordering::Relaxed), 0);
        assert_eq!(handle.state(), NodeState::Stopped);
    }

    #[rstest]
    #[case::inline(false)]
    #[case::worker(true)]
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn test_position_fill_report_completed_during_shutdown_is_applied(#[case] worker: bool) {
        let state = BlockingReportClientState::default();
        state.report_worker.store(worker, Ordering::Relaxed);
        let fill_release = Arc::new(tokio::sync::Notify::new());
        let client_order_id = ClientOrderId::from("O-SHUTDOWN-FILL");
        let venue_order_id = VenueOrderId::from("V-SHUTDOWN-FILL");
        let fill = reconciliation_fill_report(
            client_order_id,
            venue_order_id,
            TradeId::from("T-SHUTDOWN-FILL"),
            Price::from("100.0"),
            Money::from("0.25 USDT"),
            UnixNanos::from(1_000_000),
        );
        let factory = BlockingReportExecutionClientFactory::configurable(
            ClientId::from("BLOCKING-REPORT"),
            AccountId::from("BLOCKING-REPORT-001"),
            state.clone(),
        )
        .with_position_reports(vec![reconciliation_position_report(Quantity::from("1.0"))])
        .with_fill_report_responses([vec![fill]], Some(fill_release.clone()))
        .with_fill_reports_at_window_end();
        let mut node = reconciliation_node(
            "ShutdownPositionFillReportNode",
            shutdown_report_test_config(None, Some(REPORT_CHECK_INTERVAL.as_secs_f64())),
            factory,
        );
        add_accepted_test_order(
            &node,
            client_order_id,
            venue_order_id,
            ClientId::from("BLOCKING-REPORT"),
        );
        let handle = node.handle();
        let driver_handle = handle.clone();
        let fill_count = state.fill_report_count.clone();
        let cache = node.kernel().cache();

        let driver = async move {
            yield_until(|| driver_handle.is_running()).await;
            tokio::time::advance(REPORT_CHECK_INTERVAL).await;
            yield_until(|| fill_count.load(Ordering::Relaxed) == 1).await;
            driver_handle.stop();
            tokio::time::advance(REPORT_CHECK_INTERVAL).await;
            yield_until(|| driver_handle.state() == NodeState::ShuttingDown).await;
            fill_release.notify_one();
            yield_until(|| {
                cache.borrow().order(&client_order_id).unwrap().status()
                    == OrderStatus::PartiallyFilled
            })
            .await;

            tokio::time::advance(Duration::from_secs(5)).await;
        };

        let (result, ()) = tokio::join!(node.run(), driver);

        assert!(result.is_ok());
        let cache = node.kernel().cache();
        let cache = cache.borrow();
        let order = cache.order(&client_order_id).unwrap();
        assert_eq!(order.status(), OrderStatus::PartiallyFilled);
        assert_eq!(order.filled_qty(), Quantity::from("1.0"));
        assert!(matches!(order.last_event(), OrderEventAny::Filled(event)
            if event.trade_id == TradeId::from("T-SHUTDOWN-FILL") && event.last_qty == Quantity::from("1.0")));
        assert_eq!(
            *state.fill_reports_finalized.lock(),
            if worker {
                vec![TradeId::from("T-SHUTDOWN-FILL")]
            } else {
                vec![]
            }
        );
        assert_eq!(state.report_collections_active.load(Ordering::Relaxed), 0);
    }

    #[rstest]
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn test_position_fill_report_completed_before_shutdown_is_applied() {
        let state = BlockingReportClientState::default();
        let fill_release = Arc::new(tokio::sync::Notify::new());
        let client_order_id = ClientOrderId::from("O-BEFORE-SHUTDOWN-FILL");
        let venue_order_id = VenueOrderId::from("V-BEFORE-SHUTDOWN-FILL");
        let fill = reconciliation_fill_report(
            client_order_id,
            venue_order_id,
            TradeId::from("T-BEFORE-SHUTDOWN-FILL"),
            Price::from("100.0"),
            Money::from("0.25 USDT"),
            UnixNanos::from(1_000_000),
        );
        let factory = BlockingReportExecutionClientFactory::configurable(
            ClientId::from("BLOCKING-REPORT"),
            AccountId::from("BLOCKING-REPORT-001"),
            state.clone(),
        )
        .with_position_reports(vec![reconciliation_position_report(Quantity::from("1.0"))])
        .with_fill_report_responses([vec![fill]], Some(fill_release.clone()))
        .with_fill_reports_at_window_end();
        let mut node = reconciliation_node(
            "BeforeShutdownPositionFillReportNode",
            shutdown_report_test_config(None, Some(REPORT_CHECK_INTERVAL.as_secs_f64())),
            factory,
        );
        add_accepted_test_order(
            &node,
            client_order_id,
            venue_order_id,
            ClientId::from("BLOCKING-REPORT"),
        );
        let handle = node.handle();
        let driver_handle = handle.clone();
        let fill_count = state.fill_report_count.clone();
        let cache = node.kernel().cache();

        let driver = async move {
            yield_until(|| driver_handle.is_running()).await;
            tokio::time::advance(REPORT_CHECK_INTERVAL).await;
            yield_until(|| fill_count.load(Ordering::Relaxed) == 1).await;
            fill_release.notify_one();
            yield_until(|| {
                cache.borrow().order(&client_order_id).unwrap().status()
                    == OrderStatus::PartiallyFilled
            })
            .await;

            driver_handle.stop();
            tokio::time::advance(Duration::from_secs(5)).await;
        };

        let (result, ()) = tokio::join!(node.run(), driver);

        assert!(result.is_ok());
        let cache = node.kernel().cache();
        let cache = cache.borrow();
        let order = cache.order(&client_order_id).unwrap();
        assert_eq!(order.status(), OrderStatus::PartiallyFilled);
        assert_eq!(order.filled_qty(), Quantity::from("1.0"));
    }

    #[rstest]
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn test_position_fill_report_filtered_external_fill_falls_back_after_grace() {
        let state = BlockingReportClientState::default();
        let client_order_id = ClientOrderId::from("O-EXTERNAL-FILL");
        let fill = reconciliation_fill_report(
            client_order_id,
            VenueOrderId::from("V-EXTERNAL-FILL"),
            TradeId::from("T-EXTERNAL-FILL"),
            Price::from("100.0"),
            Money::from("0.25 USDT"),
            UnixNanos::from(1_000_000),
        );
        let factory = BlockingReportExecutionClientFactory::configurable(
            ClientId::from("BLOCKING-REPORT"),
            AccountId::from("BLOCKING-REPORT-001"),
            state.clone(),
        )
        .with_position_reports(vec![reconciliation_position_report(Quantity::from("1.0"))])
        .with_fill_report_responses([vec![fill.clone()]], None)
        .with_fill_reports_at_window_end();
        let mut config = shutdown_report_test_config(None, Some(0.1));
        config.exec_engine.filter_unclaimed_external_orders = true;
        let mut node = reconciliation_node("FilteredExternalFillNode", config, factory);
        let instrument_id = crypto_perpetual_ethusdt().id();
        let account_id = AccountId::from("BLOCKING-REPORT-001");
        let cache = node.kernel().cache();
        let driver_cache = cache.clone();
        let driver_handle = node.handle();
        let fill_count = state.fill_report_count.clone();
        let converged_fill_count = Arc::new(AtomicUsize::new(0));
        let driver_converged_fill_count = converged_fill_count.clone();

        let driver = async move {
            wait_until_async(
                || async {
                    driver_cache
                        .borrow()
                        .positions_open(None, Some(&instrument_id), None, Some(&account_id), None)
                        .iter()
                        .map(|position| position.quantity)
                        .sum::<Quantity>()
                        == Quantity::from("1.0")
                },
                Duration::from_secs(5),
            )
            .await;

            driver_converged_fill_count
                .store(fill_count.load(Ordering::Relaxed), Ordering::Relaxed);
            driver_handle.stop();
            tokio::time::advance(Duration::from_secs(5)).await;
        };

        let (result, ()) = tokio::join!(node.run(), driver);

        assert!(result.is_ok());
        assert_eq!(converged_fill_count.load(Ordering::Relaxed), 2);
        assert!(cache.borrow().order(&client_order_id).is_none());
        assert!(!node.exec_manager().position_contains_fill_report(&fill));
    }

    #[rstest]
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn test_open_report_completed_before_shutdown_is_reconciled() {
        let state = BlockingReportClientState::default();
        let release = Arc::new(tokio::sync::Notify::new());
        let client_order_id = ClientOrderId::from("O-BEFORE-SHUTDOWN");
        let venue_order_id = VenueOrderId::from("V-BEFORE-SHUTDOWN");
        let missing_client_order_id = ClientOrderId::from("O-BEFORE-SHUTDOWN-MISSING");
        let factory = BlockingReportExecutionClientFactory::configurable(
            ClientId::from("BLOCKING-REPORT"),
            AccountId::from("BLOCKING-REPORT-001"),
            state.clone(),
        )
        .with_order_reports(vec![canceled_order_report(client_order_id, venue_order_id)]);
        let mut factory = factory;
        factory.report_release = Some(release.clone());
        let mut node = reconciliation_node(
            "BeforeShutdownOpenReportNode",
            shutdown_report_test_config(Some(0.1), None),
            factory,
        );
        add_accepted_test_order(
            &node,
            client_order_id,
            venue_order_id,
            ClientId::from("BLOCKING-REPORT"),
        );
        add_accepted_test_order(
            &node,
            missing_client_order_id,
            VenueOrderId::from("V-BEFORE-SHUTDOWN-MISSING"),
            ClientId::from("BLOCKING-REPORT"),
        );
        let handle = node.handle();
        let driver_handle = handle.clone();
        let requested = state.bulk_order_report_requested.clone();
        let targeted_ids = state.targeted_order_report_ids.clone();

        let driver = async move {
            wait_until_async(
                || async { requested.load(Ordering::Relaxed) },
                Duration::from_secs(1),
            )
            .await;
            release.notify_one();
            wait_until_async(
                || async { !targeted_ids.lock().is_empty() },
                Duration::from_secs(1),
            )
            .await;
            driver_handle.stop();
            tokio::time::advance(Duration::from_secs(5)).await;
        };

        let (result, ()) = tokio::join!(node.run(), driver);

        assert!(result.is_ok());
        assert_eq!(
            node.kernel()
                .cache()
                .borrow()
                .order(&client_order_id)
                .unwrap()
                .status(),
            OrderStatus::Canceled,
        );
        assert_eq!(
            state.targeted_order_report_ids.lock().as_slice(),
            &[missing_client_order_id],
        );
    }

    #[rstest]
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn test_report_timeout_during_shutdown_runs_cancellation_cleanup() {
        let state = BlockingReportClientState::default();
        let factory = BlockingReportExecutionClientFactory::configurable(
            ClientId::from("BLOCKING-REPORT"),
            AccountId::from("BLOCKING-REPORT-001"),
            state.clone(),
        );
        let mut config = shutdown_report_test_config(Some(0.1), None);
        config.timeout_reconciliation = Duration::from_millis(250);
        let mut node = reconciliation_node("ShutdownReportTimeoutNode", config, factory);
        let handle = node.handle();
        let driver_handle = handle.clone();
        let requested = state.bulk_order_report_requested.clone();
        let instrument_received = state.instrument_received.clone();

        let driver = async move {
            wait_until_async(
                || async { requested.load(Ordering::Relaxed) },
                Duration::from_secs(1),
            )
            .await;
            let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
            msgbus::publish_instrument(
                switchboard::get_instrument_topic(instrument.id()),
                &instrument,
            );
            driver_handle.stop();
            wait_until_async(
                || async { driver_handle.state() == NodeState::ShuttingDown },
                Duration::from_secs(1),
            )
            .await;
            tokio::time::advance(Duration::from_millis(250)).await;
            wait_until_async(
                || async { instrument_received.load(Ordering::Relaxed) },
                Duration::from_secs(1),
            )
            .await;
            tokio::time::advance(Duration::from_secs(5)).await;
        };

        let (result, ()) = tokio::join!(node.run(), driver);

        assert!(result.is_ok());
        assert!(state.instrument_received.load(Ordering::Relaxed));
    }

    #[rstest]
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn test_report_pending_at_shutdown_deadline_runs_cancellation_cleanup() {
        let state = BlockingReportClientState::default();
        let factory = BlockingReportExecutionClientFactory::configurable(
            ClientId::from("BLOCKING-REPORT"),
            AccountId::from("BLOCKING-REPORT-001"),
            state.clone(),
        );
        let mut node = reconciliation_node(
            "ShutdownPendingReportNode",
            shutdown_report_test_config(Some(0.1), None),
            factory,
        );
        let handle = node.handle();
        let driver_handle = handle.clone();
        let requested = state.bulk_order_report_requested.clone();

        let driver = async move {
            wait_until_async(
                || async { requested.load(Ordering::Relaxed) },
                Duration::from_secs(1),
            )
            .await;
            let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
            msgbus::publish_instrument(
                switchboard::get_instrument_topic(instrument.id()),
                &instrument,
            );
            driver_handle.stop();
            wait_until_async(
                || async { driver_handle.state() == NodeState::ShuttingDown },
                Duration::from_secs(1),
            )
            .await;
            tokio::time::advance(Duration::from_secs(5)).await;
        };

        let (result, ()) = tokio::join!(node.run(), driver);

        assert!(result.is_ok());
        assert!(state.instrument_received.load(Ordering::Relaxed));
    }

    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn test_hung_open_report_task_times_out_and_position_check_starts() {
        let config = LiveNodeConfig {
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: false,
                inflight_check_interval_ms: 0,
                open_check_interval_secs: Some(0.1),
                position_check_interval_secs: Some(0.1),
                ..Default::default()
            },
            timeout_reconciliation: Duration::from_millis(250),
            delay_post_stop: Duration::ZERO,
            ..Default::default()
        };

        let state = BlockingReportClientState::default();
        let factory = BlockingReportExecutionClientFactory::configurable(
            ClientId::from("BLOCKING-REPORT"),
            AccountId::from("BLOCKING-REPORT-001"),
            state.clone(),
        );
        let mut node = LiveNodeBuilder::from_config(config)
            .unwrap()
            .with_name("OpenReportTimeoutNode")
            .add_exec_client(
                Some("blocking-report".to_string()),
                Box::new(factory),
                Box::new(BlockingReportExecutionClientConfig),
            )
            .unwrap()
            .build()
            .unwrap();
        let handle = node.handle();
        let stop_handle = handle.clone();
        let position_report_requested = state.position_report_requested.clone();

        tokio::spawn(async move {
            wait_until_async(
                || async { position_report_requested.load(Ordering::Relaxed) },
                Duration::from_secs(1),
            )
            .await;
            stop_handle.stop();
        });

        let result = tokio::time::timeout(Duration::from_secs(2), node.run()).await;

        assert!(
            result.is_ok(),
            "hung open report task should release its slot"
        );
        assert!(result.unwrap().is_ok());
        assert!(state.bulk_order_report_requested.load(Ordering::Relaxed));
        assert!(state.position_report_requested.load(Ordering::Relaxed));
        assert_eq!(handle.state(), NodeState::Stopped);
    }

    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn test_hung_position_report_task_times_out_and_open_check_starts() {
        let config = LiveNodeConfig {
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: false,
                inflight_check_interval_ms: 0,
                open_check_interval_secs: Some(0.2),
                position_check_interval_secs: Some(0.1),
                ..Default::default()
            },
            timeout_reconciliation: Duration::from_millis(250),
            delay_post_stop: Duration::ZERO,
            ..Default::default()
        };

        let state = BlockingReportClientState::default();
        let factory = BlockingReportExecutionClientFactory::configurable(
            ClientId::from("BLOCKING-REPORT"),
            AccountId::from("BLOCKING-REPORT-001"),
            state.clone(),
        );
        let mut node = LiveNodeBuilder::from_config(config)
            .unwrap()
            .with_name("PositionReportTimeoutNode")
            .add_exec_client(
                Some("blocking-report".to_string()),
                Box::new(factory),
                Box::new(BlockingReportExecutionClientConfig),
            )
            .unwrap()
            .build()
            .unwrap();
        let handle = node.handle();
        let stop_handle = handle.clone();
        let bulk_order_report_requested = state.bulk_order_report_requested.clone();

        tokio::spawn(async move {
            wait_until_async(
                || async { bulk_order_report_requested.load(Ordering::Relaxed) },
                Duration::from_secs(1),
            )
            .await;
            stop_handle.stop();
        });

        let result = tokio::time::timeout(Duration::from_secs(2), node.run()).await;

        assert!(
            result.is_ok(),
            "hung position report task should release its slot"
        );
        assert!(result.unwrap().is_ok());
        assert!(state.position_report_requested.load(Ordering::Relaxed));
        assert!(state.bulk_order_report_requested.load(Ordering::Relaxed));
        assert_eq!(handle.state(), NodeState::Stopped);
    }

    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn test_hung_targeted_report_task_cleans_markers_and_checks_resume() {
        let config = LiveNodeConfig {
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: false,
                inflight_check_interval_ms: 200,
                inflight_check_threshold_ms: 0,
                inflight_check_retries: 100,
                open_check_interval_secs: Some(0.1),
                open_check_lookback_mins: None,
                open_check_threshold_ms: 0,
                open_check_missing_retries: 1,
                open_check_open_only: false,
                max_single_order_queries_per_cycle: 2,
                single_order_query_delay_ms: 0,
                position_check_interval_secs: Some(0.1),
                ..Default::default()
            },
            timeout_reconciliation: Duration::from_millis(250),
            delay_post_stop: Duration::ZERO,
            ..Default::default()
        };

        let state = BlockingReportClientState::default();
        let factory = BlockingReportExecutionClientFactory::configurable(
            ClientId::from("BLOCKING-REPORT"),
            AccountId::from("BLOCKING-REPORT-001"),
            state.clone(),
        )
        .with_order_reports(Vec::new())
        .with_position_reports_complete()
        .with_block_every_second_targeted_report();
        let mut node = LiveNodeBuilder::from_config(config)
            .unwrap()
            .with_name("TargetedReportTimeoutNode")
            .add_exec_client(
                Some("blocking-report".to_string()),
                Box::new(factory),
                Box::new(BlockingReportExecutionClientConfig),
            )
            .unwrap()
            .build()
            .unwrap();
        node.kernel()
            .cache
            .borrow_mut()
            .add_instrument(InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt()))
            .unwrap();
        let client_id = ClientId::from("BLOCKING-REPORT");
        let order_a = ClientOrderId::from("O-TARGETED-A");
        let order_b = ClientOrderId::from("O-TARGETED-B");
        let order_c = ClientOrderId::from("O-TARGETED-C");
        add_accepted_test_order(
            &node,
            order_a,
            VenueOrderId::from("V-TARGETED-A"),
            client_id,
        );
        add_accepted_test_order(
            &node,
            order_b,
            VenueOrderId::from("V-TARGETED-B"),
            client_id,
        );
        add_accepted_test_order(
            &node,
            order_c,
            VenueOrderId::from("V-TARGETED-C"),
            client_id,
        );
        node.exec_manager_mut()
            .register_inflight(order_a, UUID4::new());
        assert_eq!(
            node.kernel()
                .cache
                .borrow()
                .orders_open(None, None, None, None, None)
                .len(),
            3,
        );
        let handle = node.handle();
        let stop_handle = handle.clone();
        let targeted_order_report_ids = state.targeted_order_report_ids.clone();
        let query_order_received = state.query_order_received.clone();
        let query_order_ids = state.query_order_ids.clone();
        let position_report_requested = state.position_report_requested.clone();

        tokio::spawn(async move {
            wait_until_async(
                || async { targeted_order_report_ids.lock().len() >= 2 },
                Duration::from_secs(1),
            )
            .await;
            query_order_received.store(false, Ordering::Relaxed);
            query_order_ids.lock().clear();
            wait_until_async(
                || async {
                    query_order_received.load(Ordering::Relaxed)
                        && position_report_requested.load(Ordering::Relaxed)
                        && targeted_order_report_ids.lock().len() >= 5
                },
                Duration::from_secs(2),
            )
            .await;

            stop_handle.stop();
        });

        let result = tokio::time::timeout(Duration::from_secs(3), node.run()).await;
        let observed_targeted_ids = state.targeted_order_report_ids.lock().clone();

        assert!(
            result.is_ok(),
            "hung targeted report tasks should release their slot: bulk={}, targeted={observed_targeted_ids:?}, position={}, inflight={}, open={}, retries=[{}, {}, {}]",
            state.bulk_order_report_count.load(Ordering::Relaxed),
            state.position_report_count.load(Ordering::Relaxed),
            state.query_order_received.load(Ordering::Relaxed),
            node.kernel()
                .cache
                .borrow()
                .orders_open(None, None, None, None, None)
                .len(),
            node.exec_manager().recon_check_retry_count(&order_a),
            node.exec_manager().recon_check_retry_count(&order_b),
            node.exec_manager().recon_check_retry_count(&order_c),
        );
        assert!(result.unwrap().is_ok());
        assert!(state.query_order_received.load(Ordering::Relaxed));
        assert!(
            state.query_order_ids.lock().contains(&order_a),
            "check_inflight_orders should query the planned order after its marker times out"
        );
        assert!(state.position_report_requested.load(Ordering::Relaxed));
        let targeted_ids = observed_targeted_ids;
        assert_eq!(
            &targeted_ids[..5],
            &[order_a, order_b, order_c, order_b, order_b],
            "all planned markers should clear while query recency remains"
        );
        assert!(node.exec_manager().recon_check_retry_count(&order_a) > 0);
        assert!(node.exec_manager().recon_check_retry_count(&order_b) > 0);
        assert!(node.exec_manager().recon_check_retry_count(&order_c) > 0);
        assert_eq!(handle.state(), NodeState::Stopped);
    }

    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn test_timed_out_open_report_task_discards_earlier_client_reports() {
        let config = LiveNodeConfig {
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: false,
                inflight_check_interval_ms: 0,
                open_check_interval_secs: Some(0.1),
                position_check_interval_secs: Some(0.1),
                ..Default::default()
            },
            timeout_reconciliation: Duration::from_millis(50),
            delay_post_stop: Duration::ZERO,
            ..Default::default()
        };

        let client_order_id = ClientOrderId::from("O-PARTIAL-DISCARD");
        let venue_order_id = VenueOrderId::from("V-PARTIAL-DISCARD");
        let partial_state = BlockingReportClientState::default();
        let responsive_factory = BlockingReportExecutionClientFactory::configurable(
            ClientId::from("RESPONSIVE-REPORT"),
            AccountId::from("BLOCKING-REPORT-001"),
            partial_state.clone(),
        )
        .with_order_reports(vec![canceled_order_report(client_order_id, venue_order_id)])
        .with_position_reports_complete()
        .with_block_every_second_order_report();
        let blocking_factory = BlockingReportExecutionClientFactory::configurable(
            ClientId::from("BLOCKING-REPORT"),
            AccountId::from("BLOCKING-REPORT-001"),
            partial_state.clone(),
        )
        .with_venue(Venue::from("ROUTING"))
        .with_order_reports(vec![canceled_order_report(client_order_id, venue_order_id)])
        .with_position_reports_complete()
        .with_block_every_second_order_report();
        let mut node = LiveNodeBuilder::from_config(config)
            .unwrap()
            .with_name("PartialReportDiscardNode")
            .add_exec_client(
                Some("responsive-report".to_string()),
                Box::new(responsive_factory),
                Box::new(BlockingReportExecutionClientConfig),
            )
            .unwrap()
            .add_exec_client(
                Some("blocking-report".to_string()),
                Box::new(blocking_factory),
                Box::new(BlockingReportExecutionClientConfig),
            )
            .unwrap()
            .build()
            .unwrap();
        node.kernel()
            .cache
            .borrow_mut()
            .add_instrument(InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt()))
            .unwrap();
        add_accepted_test_order(
            &node,
            client_order_id,
            venue_order_id,
            ClientId::from("RESPONSIVE-REPORT"),
        );
        let handle = node.handle();
        let stop_handle = handle.clone();
        let position_report_requested = partial_state.position_report_requested.clone();

        tokio::spawn(async move {
            wait_until_async(
                || async { position_report_requested.load(Ordering::Relaxed) },
                Duration::from_secs(1),
            )
            .await;
            stop_handle.stop();
        });

        let result = tokio::time::timeout(Duration::from_secs(2), node.run()).await;

        assert!(result.is_ok(), "timed-out batch should release its slot");
        assert!(result.unwrap().is_ok());
        assert!(
            partial_state
                .bulk_order_report_requested
                .load(Ordering::Relaxed)
        );
        assert_eq!(
            partial_state
                .bulk_order_report_count
                .load(Ordering::Relaxed),
            2,
            "one client should report before the later client hangs"
        );
        assert_eq!(
            node.kernel()
                .cache
                .borrow()
                .order(&client_order_id)
                .unwrap()
                .status(),
            OrderStatus::Accepted,
            "reports collected before the expiry should not be reconciled"
        );
        assert_eq!(handle.state(), NodeState::Stopped);
    }

    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn test_instrument_update_is_delivered_while_report_task_is_pending() {
        let config = LiveNodeConfig {
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: false,
                inflight_check_interval_ms: 0,
                open_check_interval_secs: Some(0.1),
                ..Default::default()
            },
            timeout_reconciliation: Duration::from_millis(50),
            delay_post_stop: Duration::ZERO,
            ..Default::default()
        };

        let state = BlockingReportClientState::default();
        let factory = BlockingReportExecutionClientFactory::configurable(
            ClientId::from("BLOCKING-REPORT"),
            AccountId::from("BLOCKING-REPORT-001"),
            state.clone(),
        );
        let mut node = LiveNodeBuilder::from_config(config)
            .unwrap()
            .with_name("ReportPendingInstrumentUpdateNode")
            .add_exec_client(
                Some("blocking-report".to_string()),
                Box::new(factory),
                Box::new(BlockingReportExecutionClientConfig),
            )
            .unwrap()
            .build()
            .unwrap();
        let handle = node.handle();
        let stop_handle = handle.clone();
        let bulk_order_report_requested = state.bulk_order_report_requested.clone();
        let instrument_received = state.instrument_received.clone();

        tokio::spawn(async move {
            wait_until_async(
                || async { bulk_order_report_requested.load(Ordering::Relaxed) },
                Duration::from_secs(1),
            )
            .await;
            let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
            let topic = switchboard::get_instrument_topic(instrument.id());
            msgbus::publish_instrument(topic, &instrument);
            assert!(instrument_received.load(Ordering::Relaxed));
            stop_handle.stop();
        });

        let result = tokio::time::timeout(Duration::from_secs(2), node.run()).await;

        assert!(
            result.is_ok(),
            "instrument delivery should succeed while a report task is pending"
        );
        assert!(result.unwrap().is_ok());
        assert!(state.bulk_order_report_requested.load(Ordering::Relaxed));
        assert!(state.instrument_received.load(Ordering::Relaxed));
        assert_eq!(handle.state(), NodeState::Stopped);
    }

    #[rstest]
    #[case::inline(false)]
    #[case::worker(true)]
    #[cfg(not(madsim))]
    #[tokio::test(flavor = "current_thread")]
    async fn test_report_timeout_discards_late_cpu_result_and_retries(#[case] worker: bool) {
        let state = BlockingReportClientState::default();
        state.report_worker.store(worker, Ordering::Relaxed);
        state.report_cpu_ns.store(150_000_000, Ordering::Relaxed);
        let client_id = ClientId::from("BLOCKING-REPORT");
        let client_order_id = ClientOrderId::from("O-WORKER-TIMEOUT");
        let venue_order_id = VenueOrderId::from("V-WORKER-TIMEOUT");
        let mut factory = BlockingReportExecutionClientFactory::configurable(
            client_id,
            AccountId::from("BLOCKING-REPORT-001"),
            state.clone(),
        )
        .with_order_reports(vec![canceled_order_report(client_order_id, venue_order_id)]);
        factory.block_every_second_order_report = true;
        let mut config = reconciliation_node_config(1);
        config.exec_engine.open_check_interval_secs = Some(0.5);
        config.timeout_reconciliation = Duration::from_millis(25);
        let mut node = reconciliation_node("WorkerReportTimeoutNode", config, factory);
        add_accepted_test_order(&node, client_order_id, venue_order_id, client_id);
        let handle = node.handle();
        let driver_handle = handle.clone();
        let driver_state = state.clone();

        let driver = async move {
            wait_until_async(
                || async { driver_state.bulk_order_report_count.load(Ordering::Relaxed) == 2 },
                Duration::from_secs(2),
            )
            .await;
            driver_handle.stop();
        };

        let (result, ()) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(node.run(), driver)
        })
        .await
        .unwrap();

        assert!(result.is_ok(), "{result:?}");
        assert_eq!(state.bulk_order_report_count.load(Ordering::Relaxed), 2);
        assert!(state.report_response_returned.load(Ordering::Relaxed));
        assert_eq!(state.report_collections_max.load(Ordering::Relaxed), 1);
        assert_eq!(state.report_collections_active.load(Ordering::Relaxed), 0);
        assert_eq!(
            node.kernel()
                .cache()
                .borrow()
                .order(&client_order_id)
                .unwrap()
                .status(),
            OrderStatus::Accepted
        );
        assert_eq!(handle.state(), NodeState::Stopped);
    }

    #[rstest]
    #[cfg(not(madsim))]
    #[tokio::test(flavor = "current_thread")]
    async fn test_position_report_timeout_discards_late_cpu_result() {
        let state = BlockingReportClientState::default();
        state.report_cpu_ns.store(150_000_000, Ordering::Relaxed);
        let client_id = ClientId::from("BLOCKING-REPORT");
        let client_order_id = ClientOrderId::from("O-POSITION-TIMEOUT");
        let venue_order_id = VenueOrderId::from("V-POSITION-TIMEOUT");
        let release = Arc::new(tokio::sync::Notify::new());
        let fill = reconciliation_fill_report(
            client_order_id,
            venue_order_id,
            TradeId::from("T-POSITION-TIMEOUT"),
            Price::from("100.0"),
            Money::from("0.25 USDT"),
            UnixNanos::from(1_000_000),
        );
        let mut factory = BlockingReportExecutionClientFactory::configurable(
            client_id,
            AccountId::from("BLOCKING-REPORT-001"),
            state.clone(),
        )
        .with_position_reports(vec![reconciliation_position_report(Quantity::from("1.0"))])
        .with_fill_report_responses([vec![fill]], None)
        .with_fill_reports_at_window_end();
        factory.report_release = Some(release.clone());
        let mut config = reconciliation_node_config(1);
        config.exec_engine.open_check_interval_secs = None;
        config.exec_engine.position_check_interval_secs = Some(0.5);
        config.timeout_reconciliation = Duration::from_millis(25);
        let mut node = reconciliation_node("PositionReportTimeoutNode", config, factory);
        add_accepted_test_order(&node, client_order_id, venue_order_id, client_id);
        let handle = node.handle();
        let driver_handle = handle.clone();
        let driver_state = state.clone();
        release.notify_one();

        let driver = async move {
            wait_until_async(
                || async { driver_state.position_report_count.load(Ordering::Relaxed) == 2 },
                Duration::from_secs(2),
            )
            .await;
            driver_handle.stop();
        };

        let (result, ()) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(node.run(), driver)
        })
        .await
        .unwrap();

        assert!(result.is_ok(), "{result:?}");
        assert_eq!(state.position_report_count.load(Ordering::Relaxed), 2);
        assert_eq!(state.report_cpu_count.load(Ordering::Relaxed), 1);
        assert!(state.report_response_returned.load(Ordering::Relaxed));
        assert_eq!(state.fill_report_count.load(Ordering::Relaxed), 0);
        let cache = node.kernel().cache();
        let cache = cache.borrow();
        assert_eq!(
            cache.order(&client_order_id).unwrap().status(),
            OrderStatus::Accepted
        );
        assert_eq!(cache.positions_open(None, None, None, None, None).len(), 0);
        assert_eq!(handle.state(), NodeState::Stopped);
    }

    #[rstest]
    #[case::inline(false)]
    #[case::worker(true)]
    #[cfg(not(madsim))]
    #[tokio::test(flavor = "current_thread")]
    async fn test_report_collection_reconciles_canceled_order_on_core(#[case] worker: bool) {
        let state = BlockingReportClientState::default();
        state.report_worker.store(worker, Ordering::Relaxed);
        state.report_cpu_ns.store(25_000_000, Ordering::Relaxed);
        let client_id = ClientId::from("BLOCKING-REPORT");
        let client_order_id = ClientOrderId::from("O-COLLECTION-CANCELED");
        let venue_order_id = VenueOrderId::from("V-COLLECTION-CANCELED");
        let factory = BlockingReportExecutionClientFactory::configurable(
            client_id,
            AccountId::from("BLOCKING-REPORT-001"),
            state.clone(),
        )
        .with_order_reports(vec![canceled_order_report(client_order_id, venue_order_id)]);
        let mut config = reconciliation_node_config(1);
        config.exec_engine.open_check_interval_secs = Some(1.0);
        let mut node = reconciliation_node("ReportCollectionCanceledNode", config, factory);
        add_accepted_test_order(&node, client_order_id, venue_order_id, client_id);
        let core_thread = std::thread::current().id();
        let strategy_id = node
            .kernel()
            .cache()
            .borrow()
            .order(&client_order_id)
            .unwrap()
            .strategy_id();
        let event_topic = switchboard::get_event_order_topic(strategy_id);
        let canceled_events = Rc::new(Cell::new(0));
        let canceled_events_for_handler = Rc::clone(&canceled_events);

        let event_handler = msgbus::TypedHandler::from(move |event: &OrderEventAny| {
            if let OrderEventAny::Canceled(canceled) = event {
                assert_eq!(std::thread::current().id(), core_thread);
                assert_eq!(canceled.client_order_id, client_order_id);
                assert_eq!(canceled.venue_order_id, Some(venue_order_id));
                canceled_events_for_handler.set(canceled_events_for_handler.get() + 1);
            }
        });

        msgbus::subscribe_order_events(event_topic.into(), event_handler.clone(), None);
        let cache = node.kernel().cache();
        let handle = node.handle();
        let driver_handle = handle.clone();

        let driver = async move {
            wait_until_async(
                || async {
                    cache.borrow().order(&client_order_id).unwrap().status()
                        == OrderStatus::Canceled
                },
                Duration::from_secs(2),
            )
            .await;

            driver_handle.stop();
        };

        let (result, ()) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(node.run(), driver)
        })
        .await
        .unwrap();

        msgbus::unsubscribe_order_events(event_topic.into(), &event_handler);

        assert!(result.is_ok(), "{result:?}");
        assert_eq!(canceled_events.get(), 1);
        assert_eq!(state.bulk_order_report_count.load(Ordering::Relaxed), 1);
        assert_eq!(state.report_cpu_count.load(Ordering::Relaxed), 1);
        assert_eq!(state.report_collections_max.load(Ordering::Relaxed), 1);
        assert_eq!(state.report_collections_active.load(Ordering::Relaxed), 0);
        assert_eq!(state.report_thread.lock().unwrap() != core_thread, worker);
        assert_eq!(
            node.kernel()
                .cache()
                .borrow()
                .order(&client_order_id)
                .unwrap()
                .status(),
            OrderStatus::Canceled
        );
        assert_eq!(handle.state(), NodeState::Stopped);
    }

    #[rstest]
    #[cfg(not(madsim))]
    #[tokio::test(flavor = "current_thread")]
    async fn test_worker_report_allows_instrument_update_and_drains_at_shutdown() {
        let state = BlockingReportClientState::default();
        state.report_worker.store(true, Ordering::Relaxed);
        let factory = BlockingReportExecutionClientFactory::configurable(
            ClientId::from("BLOCKING-REPORT"),
            AccountId::from("BLOCKING-REPORT-001"),
            state.clone(),
        );
        let mut config = reconciliation_node_config(1);
        config.exec_engine.open_check_interval_secs = Some(0.1);
        let mut node = reconciliation_node("WorkerReportInstrumentNode", config, factory);
        let handle = node.handle();
        let driver_handle = handle.clone();
        let driver_state = state.clone();
        let core_thread = std::thread::current().id();

        let driver = async move {
            wait_until_async(
                || async {
                    driver_state
                        .bulk_order_report_requested
                        .load(Ordering::Relaxed)
                },
                Duration::from_secs(1),
            )
            .await;

            let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
            let topic = switchboard::get_instrument_topic(instrument.id());
            msgbus::publish_instrument(topic, &instrument);
            wait_until_async(
                || async { driver_state.instrument_received.load(Ordering::Relaxed) },
                Duration::from_secs(1),
            )
            .await;
            driver_handle.stop();
        };

        let (result, ()) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(node.run(), driver)
        })
        .await
        .unwrap();

        assert!(result.is_ok(), "{result:?}");
        assert_eq!(state.bulk_order_report_count.load(Ordering::Relaxed), 1);
        assert!(!state.report_response_returned.load(Ordering::Relaxed));
        assert!(state.instrument_received.load(Ordering::Relaxed));
        assert_ne!(state.report_thread.lock().unwrap(), core_thread);
        assert_eq!(handle.state(), NodeState::Stopped);
    }

    #[rstest]
    #[case::stream_before_bulk_canceled(true, false, false, OrderStatus::Canceled)]
    #[case::report_before_targeted_expired(false, true, false, OrderStatus::Expired)]
    #[case::fill_query_timeout_retries(false, false, true, OrderStatus::Canceled)]
    #[tokio::test(flavor = "current_thread")]
    async fn test_live_node_terminal_fill_race_converges_exactly(
        #[case] stream_first: bool,
        #[case] targeted: bool,
        #[case] timeout_retry: bool,
        #[case] terminal_status: OrderStatus,
    ) {
        let client_order_id = ClientOrderId::from("O-TERMINAL-RACE");
        let venue_order_id = VenueOrderId::from("V-TERMINAL-RACE");
        let state = BlockingReportClientState::default();
        let report = terminal_order_report(
            client_order_id,
            venue_order_id,
            terminal_status,
            Quantity::from("2.0"),
        );
        let first_fill = reconciliation_fill_report(
            client_order_id,
            venue_order_id,
            TradeId::from("T-TERMINAL-RACE-1"),
            Price::from("100.0"),
            Money::from("0.25 USDT"),
            UnixNanos::from(1_000_000),
        );
        let second_fill = reconciliation_fill_report(
            client_order_id,
            venue_order_id,
            TradeId::from("T-TERMINAL-RACE-2"),
            Price::from("110.0"),
            Money::from("0.50 USDT"),
            UnixNanos::from(2_000_000),
        );
        let fill_release = Arc::new(tokio::sync::Notify::new());
        let mut factory = BlockingReportExecutionClientFactory::configurable(
            ClientId::from("BLOCKING-REPORT"),
            AccountId::from("BLOCKING-REPORT-001"),
            state.clone(),
        )
        .with_fill_report_responses(
            [vec![first_fill.clone(), second_fill]],
            Some(fill_release.clone()),
        );

        factory = if targeted {
            factory
                .with_order_reports(Vec::new())
                .with_targeted_order_report(report)
        } else {
            factory.with_order_reports(vec![report])
        };

        let mut config = reconciliation_node_config(1);
        if timeout_retry {
            config.timeout_reconciliation = Duration::from_millis(100);
        }

        let mut node = reconciliation_node("TerminalFillRaceNode", config, factory);
        add_accepted_test_order(
            &node,
            client_order_id,
            venue_order_id,
            ClientId::from("BLOCKING-REPORT"),
        );
        let streamed = streamed_fill(
            &node,
            client_order_id,
            first_fill.trade_id,
            first_fill.last_px,
            first_fill.commission,
            first_fill.ts_event,
        );
        let cache = node.kernel().cache();
        let handle = node.handle();
        let driver_handle = handle.clone();
        let fill_report_count = state.fill_report_count.clone();

        let driver = async move {
            wait_until_async(
                || async { driver_handle.is_running() },
                Duration::from_secs(2),
            )
            .await;
            wait_until_async(
                || async { fill_report_count.load(Ordering::Relaxed) >= 1 },
                Duration::from_secs(2),
            )
            .await;
            let sender = get_exec_event_sender();

            if timeout_retry {
                wait_until_async(
                    || async { fill_report_count.load(Ordering::Relaxed) >= 2 },
                    Duration::from_secs(2),
                )
                .await;
            } else if stream_first {
                sender
                    .send(ExecutionEvent::Order(streamed.clone()))
                    .unwrap();
                sender
                    .send(ExecutionEvent::Order(streamed.clone()))
                    .unwrap();
                wait_until_async(
                    || async {
                        cache
                            .borrow()
                            .order(&client_order_id)
                            .is_some_and(|order| order.filled_qty() == Quantity::from("1.0"))
                    },
                    Duration::from_secs(2),
                )
                .await;

                fill_release.notify_one();
            } else {
                fill_release.notify_one();
                sender
                    .send(ExecutionEvent::Order(streamed.clone()))
                    .unwrap();
                sender.send(ExecutionEvent::Order(streamed)).unwrap();
            }

            wait_until_async(
                || async {
                    cache.borrow().order(&client_order_id).is_some_and(|order| {
                        order.status() == terminal_status
                            && order.filled_qty() == Quantity::from("2.0")
                    })
                },
                Duration::from_secs(2),
            )
            .await;

            driver_handle.stop();
        };

        let ((), result) = tokio::join!(driver, node.run());
        result.unwrap();
        let cache = node.kernel().cache();
        let cache = cache.borrow();
        let order = cache.order(&client_order_id).unwrap();
        let position_id = cache.position_id(&client_order_id).unwrap();
        let position = cache.position(position_id).unwrap();

        assert_eq!(order.status(), terminal_status);
        assert_eq!(order.filled_qty(), Quantity::from("2.0"));
        assert_eq!(order.avg_px(), Some(Decimal::from(105)));
        assert_eq!(
            order.trade_ids(),
            vec![
                &TradeId::from("T-TERMINAL-RACE-1"),
                &TradeId::from("T-TERMINAL-RACE-2"),
            ],
        );
        assert_eq!(
            order.commissions().get(&Currency::USDT()),
            Some(&Money::from("0.75 USDT")),
        );
        assert_eq!(position.quantity, Quantity::from("2.0"));
        assert_eq!(
            state.fill_report_count.load(Ordering::Relaxed),
            if timeout_retry { 2 } else { 1 },
        );
        let targeted_ids = state.targeted_order_report_ids.lock();
        assert_eq!(targeted_ids.len(), usize::from(targeted));
        assert_eq!(
            targeted_ids.first().copied(),
            targeted.then_some(client_order_id)
        );
        assert_eq!(handle.state(), NodeState::Stopped);
    }

    #[rstest]
    #[tokio::test(flavor = "current_thread")]
    async fn test_live_node_startup_recovers_terminal_fill_exactly() {
        let source_client_id = ClientId::from("STARTUP-RECOVERY");
        let account_id = AccountId::from("BLOCKING-REPORT-001");
        let venue = crypto_perpetual_ethusdt().id().venue;
        let client_order_id = ClientOrderId::from("O-STARTUP-RECOVERY");
        let venue_order_id = VenueOrderId::from("V-STARTUP-RECOVERY");
        let state = StartupMassStatusClientState::default();
        let report = terminal_order_report(
            client_order_id,
            venue_order_id,
            OrderStatus::Expired,
            Quantity::from("1.0"),
        );
        let fill = reconciliation_fill_report(
            client_order_id,
            venue_order_id,
            TradeId::from("T-STARTUP-RECOVERY"),
            Price::from("107.0"),
            Money::from("0.75 USDT"),
            UnixNanos::from(1_000_000),
        );

        let mut mass_status = ExecutionMassStatus::new(
            source_client_id,
            account_id,
            venue,
            UnixNanos::default(),
            None,
        );

        mass_status.add_order_reports(vec![report]);
        mass_status.add_fill_reports(vec![fill]);
        *state.mass_status.lock() = Some(mass_status);
        let mut node = live_node_with_available_mass_status(
            "StartupTerminalFillNode",
            state.clone(),
            source_client_id,
            account_id,
            venue,
        );
        add_reconciliation_test_account(&node);
        add_accepted_test_order(&node, client_order_id, venue_order_id, source_client_id);
        let cache = node.kernel().cache();
        let handle = node.handle();
        let driver_handle = handle.clone();

        let driver = async move {
            wait_until_async(
                || async {
                    driver_handle.is_running()
                        && cache.borrow().order(&client_order_id).is_some_and(|order| {
                            order.status() == OrderStatus::Expired
                                && order.filled_qty() == Quantity::from("1.0")
                        })
                },
                Duration::from_secs(2),
            )
            .await;

            driver_handle.stop();
        };

        let ((), result) = tokio::join!(driver, node.run());
        result.unwrap();
        let cache = node.kernel().cache();
        let cache = cache.borrow();
        let order = cache.order(&client_order_id).unwrap();
        let position_id = cache.position_id(&client_order_id).unwrap();
        let position = cache.position(position_id).unwrap();

        assert!(state.mass_status_requested.load(Ordering::Relaxed));
        assert_eq!(order.status(), OrderStatus::Expired);
        assert_eq!(order.filled_qty(), Quantity::from("1.0"));
        assert_eq!(order.avg_px(), Some(Decimal::from(107)));
        assert_eq!(
            order.trade_ids(),
            vec![&TradeId::from("T-STARTUP-RECOVERY")]
        );
        assert_eq!(
            order.commissions().get(&Currency::USDT()),
            Some(&Money::from("0.75 USDT")),
        );
        assert_eq!(position.quantity, Quantity::from("1.0"));
        assert_eq!(handle.state(), NodeState::Stopped);
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 24,
            failure_persistence: Some(Box::new(FileFailurePersistence::Direct(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/proptest-regressions/live_reconciliation.txt",
            )))),
            max_shrink_iters: 1_024,
            rng_seed: RngSeed::Fixed(0x5eed_cafe_2026_0906),
            ..ProptestConfig::default()
        })]

        #[rstest]
        fn prop_terminal_fill_histories_match_unique_trade_ledger(
            canonical in proptest::collection::vec((90_u16..=110, 1_u8..=5), 1..=3),
            delivery in proptest::collection::vec(0_u8..=11, 1..=10),
            expired in any::<bool>(),
        ) {
            let client_order_id = ClientOrderId::from("O-PROP-TERMINAL");
            let venue_order_id = VenueOrderId::from("V-PROP-TERMINAL");
            let terminal_status = if expired {
                OrderStatus::Expired
            } else {
                OrderStatus::Canceled
            };
            let fills = canonical
                .iter()
                .enumerate()
                .map(|(index, (price, commission))| {
                    let price = price.to_string();
                    let commission = commission.to_string();
                    reconciliation_fill_report(
                        client_order_id,
                        venue_order_id,
                        TradeId::from(format!("T-PROP-{index}").as_str()),
                        Price::from(price.as_str()),
                        Money::from(format!("{commission} USDT").as_str()),
                        UnixNanos::from((index as u64 + 1) * 1_000_000),
                    )
                })
                .collect::<Vec<_>>();
            let delivered = delivery
                .iter()
                .map(|index| fills[usize::from(*index) % fills.len()].clone())
                .collect::<Vec<_>>();
            let mut seen = vec![false; fills.len()];
            for index in &delivery {
                seen[usize::from(*index) % fills.len()] = true;
            }
            let ledger = |included: &[bool]| {
                fills
                    .iter()
                    .zip(included)
                    .filter(|(_, included)| **included)
                    .fold(
                        (Decimal::ZERO, Decimal::ZERO, Decimal::ZERO),
                        |(quantity, value, commission), (fill, _)| {
                            (
                                quantity + fill.last_qty.as_decimal(),
                                value + fill.last_qty.as_decimal() * fill.last_px.as_decimal(),
                                commission + fill.commission.as_decimal(),
                            )
                        },
                    )
            };
            let all_seen = vec![true; fills.len()];
            let (full_quantity, full_value, full_commission) = ledger(&all_seen);
            let (initial_quantity, initial_value, initial_commission) = ledger(&seen);
            let mut report = terminal_order_report(
                client_order_id,
                venue_order_id,
                terminal_status,
                Quantity::from(full_quantity.to_string()),
            );
            report.avg_px = Some(full_value / full_quantity);
            let state = BlockingReportClientState::default();
            let factory = BlockingReportExecutionClientFactory::configurable(
                ClientId::from("BLOCKING-REPORT"),
                AccountId::from("BLOCKING-REPORT-001"),
                state,
            )
            .with_order_reports(vec![report.clone()])
            .with_fill_report_responses([delivered], None);
            let client = BlockingReportExecutionClient::new(&factory);
            let mut node = LiveNode::build(
                "PropertyTerminalFillNode".to_string(),
                Some(reconciliation_node_config(1)),
            )
            .unwrap();
            add_reconciliation_test_state(&node);
            add_accepted_test_order(
                &node,
                client_order_id,
                venue_order_id,
                ClientId::from("BLOCKING-REPORT"),
            );
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .unwrap();
            let events = runtime.block_on(node.exec_manager_mut().check_open_orders(&[&client]));
            apply_reconciliation_events(&mut node, &events);

            {
                let cache = node.kernel().cache();
                let cache = cache.borrow();
                let order = cache.order(&client_order_id).unwrap();
                let position_id = cache.position_id(&client_order_id).unwrap();
                let position = cache.position(position_id).unwrap();
                let expected_status = if seen.iter().all(|seen| *seen) {
                    terminal_status
                } else {
                    OrderStatus::PartiallyFilled
                };

                prop_assert_eq!(order.status(), expected_status);
                prop_assert_eq!(order.filled_qty().as_decimal(), initial_quantity);
                prop_assert_eq!(order.avg_px(), Some(initial_value / initial_quantity));
                prop_assert_eq!(
                    order.commissions().get(&Currency::USDT()).map(Money::as_decimal),
                    Some(initial_commission),
                );
                prop_assert_eq!(position.quantity.as_decimal(), initial_quantity);
                prop_assert_eq!(order.trade_ids().len(), seen.iter().filter(|seen| **seen).count());
                for (index, included) in seen.iter().enumerate() {
                    let trade_id = TradeId::from(format!("T-PROP-{index}").as_str());
                    prop_assert_eq!(order.trade_ids().contains(&&trade_id), *included);
                }
            }

            if !seen.iter().all(|seen| *seen) {
                let retry_factory = BlockingReportExecutionClientFactory::configurable(
                    ClientId::from("BLOCKING-REPORT"),
                    AccountId::from("BLOCKING-REPORT-001"),
                    BlockingReportClientState::default(),
                )
                .with_order_reports(vec![report])
                .with_fill_report_responses([fills], None);
                let retry_client = BlockingReportExecutionClient::new(&retry_factory);
                let retry_events = runtime.block_on(
                    node.exec_manager_mut().check_open_orders(&[&retry_client]),
                );
                apply_reconciliation_events(&mut node, &retry_events);
            }

            let cache = node.kernel().cache();
            let cache = cache.borrow();
            let order = cache.order(&client_order_id).unwrap();
            let position_id = cache.position_id(&client_order_id).unwrap();
            let position = cache.position(position_id).unwrap();

            prop_assert_eq!(order.status(), terminal_status);
            prop_assert_eq!(order.filled_qty().as_decimal(), full_quantity);
            prop_assert_eq!(order.avg_px(), Some(full_value / full_quantity));
            prop_assert_eq!(
                order.commissions().get(&Currency::USDT()).map(Money::as_decimal),
                Some(full_commission),
            );
            prop_assert_eq!(position.quantity.as_decimal(), full_quantity);
            prop_assert_eq!(order.trade_ids().len(), canonical.len());
        }
    }

    pub(crate) async fn run_bounded_reconciliation_backlog() {
        const SEED: u64 = 0x5eed_cafe_2026_0906;
        const ORDER_COUNT: usize = 8;
        const STREAMED_ORDER_COUNT: usize = 4;
        const EXEC_BACKLOG: usize = 256;
        const MAX_TARGETED_PER_CYCLE: u32 = 4;

        let state = BlockingReportClientState::default();
        let fill_release = Arc::new(tokio::sync::Notify::new());
        let mut order_reports = Vec::with_capacity(ORDER_COUNT);
        let mut fill_reports = Vec::with_capacity(ORDER_COUNT);
        let mut order_ids = Vec::with_capacity(ORDER_COUNT);
        for index in 0..ORDER_COUNT {
            let client_order_id = ClientOrderId::from(format!("O-STRESS-{index:02}").as_str());
            let venue_order_id = VenueOrderId::from(format!("V-STRESS-{index:02}").as_str());
            let trade_id = TradeId::from(format!("T-STRESS-{index:02}").as_str());
            let price = Price::from(format!("{}", 100 + index).as_str());
            let commission = Money::from("1 USDT");
            let ts_event = UnixNanos::from((index as u64 + 1) * 1_000_000);
            let report = terminal_order_report(
                client_order_id,
                venue_order_id,
                OrderStatus::Canceled,
                Quantity::from("1.0"),
            );
            let fill = reconciliation_fill_report(
                client_order_id,
                venue_order_id,
                trade_id,
                price,
                commission,
                ts_event,
            );
            order_ids.push(client_order_id);
            order_reports.push(report);
            fill_reports.push(fill);
        }

        let factory = BlockingReportExecutionClientFactory::configurable(
            ClientId::from("BLOCKING-REPORT"),
            AccountId::from("BLOCKING-REPORT-001"),
            state.clone(),
        )
        .with_order_reports(order_reports)
        .with_fill_report_responses([fill_reports], Some(fill_release.clone()));
        let mut node = reconciliation_node(
            "BoundedReconciliationBacklogNode",
            reconciliation_node_config(MAX_TARGETED_PER_CYCLE),
            factory,
        );
        let mut streamed = Vec::with_capacity(STREAMED_ORDER_COUNT);

        for (index, client_order_id) in order_ids.iter().copied().enumerate() {
            let venue_order_id = VenueOrderId::from(format!("V-STRESS-{index:02}").as_str());
            add_accepted_test_order(
                &node,
                client_order_id,
                venue_order_id,
                ClientId::from("BLOCKING-REPORT"),
            );

            if index < STREAMED_ORDER_COUNT {
                streamed.push(streamed_fill(
                    &node,
                    client_order_id,
                    TradeId::from(format!("T-STRESS-{index:02}").as_str()),
                    Price::from(format!("{}", 100 + index).as_str()),
                    Money::from("1 USDT"),
                    UnixNanos::from((index as u64 + 1) * 1_000_000),
                ));
            }
        }

        let cache = node.kernel().cache();
        let handle = node.handle();
        let driver_handle = handle.clone();
        let driver_order_ids = order_ids.clone();
        let fill_report_count = state.fill_report_count.clone();

        let driver = async move {
            wait_until_async(
                || async { driver_handle.is_running() },
                Duration::from_secs(2),
            )
            .await;
            let sender = get_exec_event_sender();
            let mut sample = SEED;
            for index in 0..EXEC_BACKLOG {
                sample ^= sample << 13;
                sample ^= sample >> 7;
                sample ^= sample << 17;

                let stream_index = if index < STREAMED_ORDER_COUNT {
                    index
                } else {
                    sample as usize % STREAMED_ORDER_COUNT
                };

                sender
                    .send(ExecutionEvent::Order(streamed[stream_index].clone()))
                    .unwrap();
            }

            wait_until_async(
                || async { fill_report_count.load(Ordering::Relaxed) >= 1 },
                Duration::from_secs(2),
            )
            .await;
            fill_release.notify_one();
            wait_until_async(
                || async {
                    driver_order_ids.iter().all(|client_order_id| {
                        cache.borrow().order(client_order_id).is_some_and(|order| {
                            order.status() == OrderStatus::Canceled
                                && order.filled_qty() == Quantity::from("1.0")
                        })
                    })
                },
                Duration::from_secs(2),
            )
            .await;

            wait_until_async(
                || async { driver_handle.metrics_snapshot().exec_events.queue_depth == 0 },
                Duration::from_secs(2),
            )
            .await;
            driver_handle.stop();
        };

        let ((), result) = tokio::join!(driver, node.run());
        result.unwrap();
        let metrics = handle.metrics_snapshot();
        let cache = node.kernel().cache();
        let cache = cache.borrow();
        let mut aggregate_quantity = Decimal::ZERO;
        let mut aggregate_commission = Decimal::ZERO;

        for (index, client_order_id) in order_ids.iter().enumerate() {
            let order = cache.order(client_order_id).unwrap();
            let position_id = cache.position_id(client_order_id).unwrap();
            let position = cache.position(position_id).unwrap();

            assert_eq!(order.status(), OrderStatus::Canceled, "seed={SEED:#x}");
            assert_eq!(order.filled_qty(), Quantity::from("1.0"), "seed={SEED:#x}");
            assert_eq!(
                order.avg_px(),
                Some(Decimal::from(100 + index)),
                "seed={SEED:#x}",
            );
            assert_eq!(order.trade_ids().len(), 1, "seed={SEED:#x}");
            assert_eq!(position.quantity, Quantity::from("1.0"), "seed={SEED:#x}");
            aggregate_quantity += order.filled_qty().as_decimal();
            aggregate_commission += order
                .commissions()
                .get(&Currency::USDT())
                .unwrap()
                .as_decimal();
        }

        assert_eq!(
            aggregate_quantity,
            Decimal::from(ORDER_COUNT),
            "seed={SEED:#x}"
        );
        assert_eq!(
            aggregate_commission,
            Decimal::from(ORDER_COUNT),
            "seed={SEED:#x}"
        );
        let fill_report_count = state.fill_report_count.load(Ordering::Relaxed);
        assert!(
            (ORDER_COUNT - STREAMED_ORDER_COUNT..=ORDER_COUNT).contains(&fill_report_count),
            "seed={SEED:#x}, fill_report_count={fill_report_count}",
        );
        assert_eq!(metrics.exec_events.queue_depth, 0, "seed={SEED:#x}");
        assert_eq!(handle.state(), NodeState::Stopped, "seed={SEED:#x}");
    }
}

// Tests for LiveNode::add_exec_client_live
mod test_add_exec_client {
    use std::{cell::RefCell, rc::Rc};

    use indexmap::IndexMap;
    use nautilus_common::msgbus::MessageBus;
    use nautilus_live::execution::client::LiveExecutionClient;

    use super::*;

    #[derive(Clone)]
    pub(super) struct SimpleTestClient {
        client_id: ClientId,
        account_id: AccountId,
        venue: Venue,
        should_fail_connect: Rc<RefCell<bool>>,
        mass_status: Rc<RefCell<Option<ExecutionMassStatus>>>,
        recorded_client_ids: Rc<RefCell<Vec<ClientId>>>,
    }

    impl SimpleTestClient {
        pub(super) fn new(client_id: ClientId, account_id: AccountId, venue: Venue) -> Self {
            Self {
                client_id,
                account_id,
                venue,
                should_fail_connect: Rc::new(RefCell::new(false)),
                mass_status: Rc::new(RefCell::new(None)),
                recorded_client_ids: Rc::new(RefCell::new(Vec::new())),
            }
        }

        fn with_fail_connect(self) -> Self {
            *self.should_fail_connect.borrow_mut() = true;
            self
        }

        #[allow(dead_code)]
        fn with_mass_status(self, status: ExecutionMassStatus) -> Self {
            *self.mass_status.borrow_mut() = Some(status);
            self
        }

        pub(super) fn recorded_client_ids(&self) -> Vec<ClientId> {
            self.recorded_client_ids.borrow().clone()
        }
    }

    #[async_trait(?Send)]
    impl ExecutionClient for SimpleTestClient {
        fn venue_order_ids(
            &self,
            _mass_status: &ExecutionMassStatus,
        ) -> Option<IndexMap<ClientOrderId, Vec<VenueOrderId>>> {
            None
        }

        fn is_connected(&self) -> bool {
            true
        }

        fn client_id(&self) -> ClientId {
            self.client_id
        }

        fn account_id(&self) -> AccountId {
            self.account_id
        }

        fn venue(&self) -> Venue {
            self.venue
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

        fn generate_order_status_report_task(
            &self,
            _cmd: &GenerateOrderStatusReport,
        ) -> Option<ExecutionReportTask<Option<OrderStatusReport>>> {
            None
        }

        fn generate_order_status_reports_task(
            &self,
            _cmd: &GenerateOrderStatusReports,
        ) -> Option<ExecutionReportTask<Vec<OrderStatusReport>>> {
            None
        }

        fn generate_fill_reports_task(
            &self,
            _cmd: &GenerateFillReports,
        ) -> Option<ExecutionReportTask<Vec<FillReport>>> {
            None
        }

        fn generate_position_status_reports_task(
            &self,
            _cmd: &GeneratePositionStatusReports,
        ) -> Option<ExecutionReportTask<Vec<PositionStatusReport>>> {
            None
        }

        async fn generate_order_status_report(
            &self,
            _cmd: &GenerateOrderStatusReport,
        ) -> anyhow::Result<Option<OrderStatusReport>> {
            Ok(None)
        }

        async fn generate_order_status_reports(
            &self,
            _cmd: &GenerateOrderStatusReports,
        ) -> anyhow::Result<Vec<OrderStatusReport>> {
            Ok(Vec::new())
        }

        async fn generate_fill_reports(
            &self,
            _cmd: GenerateFillReports,
        ) -> anyhow::Result<Vec<FillReport>> {
            Ok(Vec::new())
        }

        async fn generate_position_status_reports(
            &self,
            _cmd: &GeneratePositionStatusReports,
        ) -> anyhow::Result<Vec<PositionStatusReport>> {
            Ok(Vec::new())
        }

        async fn generate_mass_status(
            &self,
            _lookback_mins: Option<u64>,
        ) -> anyhow::Result<Option<ExecutionMassStatus>> {
            Ok(self.mass_status.borrow().clone())
        }

        fn on_instrument(&mut self, _instrument: InstrumentAny) {}

        fn calculate_commission(
            &self,
            _instrument: &InstrumentAny,
            _last_qty: Quantity,
            _last_px: Price,
            _liquidity_side: LiquiditySide,
        ) -> anyhow::Result<Option<Money>> {
            Ok(None)
        }

        async fn connect(&mut self) -> anyhow::Result<()> {
            if *self.should_fail_connect.borrow() {
                anyhow::bail!("Connect failed")
            }
            Ok(())
        }

        async fn disconnect(&mut self) -> anyhow::Result<()> {
            Ok(())
        }

        fn generate_account_state(
            &self,
            _balances: Vec<AccountBalance>,
            _margins: Vec<::nautilus_model::types::MarginBalance>,
            _is_reported: bool,
            _ts_event: UnixNanos,
            _params: Option<Params>,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        fn submit_order(
            &self,
            _cmd: nautilus_common::messages::execution::SubmitOrder,
        ) -> anyhow::Result<()> {
            self.recorded_client_ids.borrow_mut().push(self.client_id);
            Ok(())
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_add_exec_client_reconciles_only_new_account() {
        let _bus = MessageBus::new(TraderId::from("TESTER-001"), UUID4::new(), None, None)
            .register_message_bus();

        let config = LiveNodeConfig::default();
        let mut node = LiveNodeBuilder::from_config(config)
            .unwrap()
            .with_name("TestNode")
            .build()
            .unwrap();

        let client_a = SimpleTestClient::new(
            ClientId::from("CLIENT-A"),
            AccountId::from("ACCOUNT-A"),
            Venue::from("SIM"),
        );

        let client_b = SimpleTestClient::new(
            ClientId::from("CLIENT-B"),
            AccountId::from("ACCOUNT-B"),
            Venue::from("BINANCE"),
        );

        node.kernel_mut()
            .exec_engine
            .borrow_mut()
            .register_client(Box::new(client_a))
            .expect("should register client A");

        let live_client_b = LiveExecutionClient::new(Box::new(client_b));

        let result = node.add_exec_client_live(live_client_b).await;

        assert!(result.is_ok(), "add_exec_client_live should succeed");

        let cache = node.kernel().cache.clone();
        let account_a_id = AccountId::from("ACCOUNT-A");

        // Verify both clients registered
        let engine = node.kernel().exec_engine.borrow();
        assert!(
            engine.get_client(&ClientId::from("CLIENT-B")).is_some(),
            "CLIENT-B should be registered"
        );
        assert!(
            engine.get_client(&ClientId::from("CLIENT-A")).is_some(),
            "CLIENT-A should still be registered"
        );
        drop(engine);

        // Verify reconciliation didn't leak B's data into A
        let a_order_count = cache
            .borrow()
            .orders_open(None, None, None, Some(&account_a_id), None)
            .len();

        // Verify no cross-account data pollution by checking that adding B
        // doesn't introduce orders for A that weren't there before
        assert_eq!(
            0, a_order_count,
            "ACCOUNT-A should not have orders (no pollution from ACCOUNT-B)"
        );

        let engine = node.kernel().exec_engine.borrow();
        assert!(
            engine.get_client(&ClientId::from("CLIENT-B")).is_some(),
            "CLIENT-B should be registered"
        );
        assert!(
            engine.get_client(&ClientId::from("CLIENT-A")).is_some(),
            "CLIENT-A should still be registered"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_add_exec_client_leaves_sibling_untouched() {
        let _bus = MessageBus::new(TraderId::from("TESTER-002"), UUID4::new(), None, None)
            .register_message_bus();

        let config = LiveNodeConfig::default();
        let mut node = LiveNodeBuilder::from_config(config)
            .unwrap()
            .with_name("TestNode")
            .build()
            .unwrap();

        let client_a = SimpleTestClient::new(
            ClientId::from("CLIENT-A"),
            AccountId::from("ACCOUNT-A"),
            Venue::from("SIM"),
        );

        let client_b = SimpleTestClient::new(
            ClientId::from("CLIENT-B"),
            AccountId::from("ACCOUNT-B"),
            Venue::from("BINANCE"),
        );

        node.kernel_mut()
            .exec_engine
            .borrow_mut()
            .register_client(Box::new(client_a.clone()))
            .expect("should register client A");

        node.kernel_mut()
            .exec_engine
            .borrow_mut()
            .register_venue_routing(ClientId::from("CLIENT-A"), Venue::from("SIM"))
            .expect("should set venue routing");

        // Snapshot A's cache state before adding B
        let cache = node.kernel().cache.clone();
        let account_a_id = AccountId::from("ACCOUNT-A");
        let orders_count_before = cache
            .borrow()
            .orders_open(None, None, None, Some(&account_a_id), None)
            .len();
        let positions_count_before = cache
            .borrow()
            .positions_open(None, None, None, Some(&account_a_id), None)
            .len();
        let accounts_count_before = cache.borrow().accounts(&account_a_id).len();

        let live_client_b = LiveExecutionClient::new(Box::new(client_b));

        let _ = node.add_exec_client_live(live_client_b).await;

        // Assert A's cache state is unchanged after adding B
        let orders_count_after = cache
            .borrow()
            .orders_open(None, None, None, Some(&account_a_id), None)
            .len();
        let positions_count_after = cache
            .borrow()
            .positions_open(None, None, None, Some(&account_a_id), None)
            .len();
        let accounts_count_after = cache.borrow().accounts(&account_a_id).len();

        assert_eq!(
            orders_count_before, orders_count_after,
            "ACCOUNT-A's orders should be identical before and after adding B"
        );
        assert_eq!(
            positions_count_before, positions_count_after,
            "ACCOUNT-A's positions should be identical before and after adding B"
        );
        assert_eq!(
            accounts_count_before, accounts_count_after,
            "ACCOUNT-A's account refs should be identical before and after adding B"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_add_exec_client_rolls_back_on_connect_failure() {
        let _bus = MessageBus::new(TraderId::from("TESTER-004"), UUID4::new(), None, None)
            .register_message_bus();

        let config = LiveNodeConfig::default();
        let mut node = LiveNodeBuilder::from_config(config)
            .unwrap()
            .with_name("TestNode")
            .build()
            .unwrap();

        let client_a = SimpleTestClient::new(
            ClientId::from("CLIENT-A"),
            AccountId::from("ACCOUNT-A"),
            Venue::from("SIM"),
        );

        let client_b = SimpleTestClient::new(
            ClientId::from("CLIENT-B"),
            AccountId::from("ACCOUNT-B"),
            Venue::from("BINANCE"),
        )
        .with_fail_connect();

        node.kernel_mut()
            .exec_engine
            .borrow_mut()
            .register_client(Box::new(client_a))
            .expect("should register client A");

        node.kernel_mut()
            .exec_engine
            .borrow_mut()
            .register_venue_routing(ClientId::from("CLIENT-A"), Venue::from("SIM"))
            .expect("should set venue routing");

        let clients_before = node.kernel().exec_engine.borrow().client_ids();

        let live_client_b = LiveExecutionClient::new(Box::new(client_b));

        let result = node.add_exec_client_live(live_client_b).await;

        assert!(
            result.is_err(),
            "add_exec_client_live should fail when connect fails"
        );

        let engine = node.kernel().exec_engine.borrow();
        let clients_after = engine.client_ids();

        // Client count should be unchanged
        assert_eq!(
            clients_before.len(),
            clients_after.len(),
            "Client list should be rolled back"
        );

        // CLIENT-B should not be present
        assert!(
            !clients_after.contains(&ClientId::from("CLIENT-B")),
            "CLIENT-B should not be registered after rollback"
        );

        // CLIENT-A should still be there
        assert!(
            clients_after.contains(&ClientId::from("CLIENT-A")),
            "CLIENT-A should still be registered"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_add_two_accounts_same_venue_registers_both() {
        let _bus = MessageBus::new(TraderId::from("TESTER-011"), UUID4::new(), None, None)
            .register_message_bus();

        let config = LiveNodeConfig::default();
        let mut node = LiveNodeBuilder::from_config(config)
            .unwrap()
            .with_name("TestNode")
            .build()
            .unwrap();

        let client_a = SimpleTestClient::new(
            ClientId::from("CLIENT-A"),
            AccountId::from("ACCOUNT-A"),
            Venue::from("SIM"),
        );

        let client_b = SimpleTestClient::new(
            ClientId::from("CLIENT-B"),
            AccountId::from("ACCOUNT-B"),
            Venue::from("SIM"), // Same venue as client A
        );

        // Register client A and set venue routing
        node.kernel_mut()
            .exec_engine
            .borrow_mut()
            .register_client(Box::new(client_a))
            .expect("should register client A");

        node.kernel_mut()
            .exec_engine
            .borrow_mut()
            .register_venue_routing(ClientId::from("CLIENT-A"), Venue::from("SIM"))
            .expect("should set venue routing for SIM");

        let live_client_b = LiveExecutionClient::new(Box::new(client_b));

        // This should succeed after fix
        let result = node.add_exec_client_live(live_client_b).await;

        assert!(
            result.is_ok(),
            "add_exec_client_live should succeed for 2nd client on same venue"
        );

        let engine = node.kernel().exec_engine.borrow();
        assert!(
            engine.get_client(&ClientId::from("CLIENT-A")).is_some(),
            "CLIENT-A should be registered"
        );
        assert!(
            engine.get_client(&ClientId::from("CLIENT-B")).is_some(),
            "CLIENT-B should be registered"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_same_venue_order_routes_by_client_id() {
        let _bus = MessageBus::new(TraderId::from("TESTER-012"), UUID4::new(), None, None)
            .register_message_bus();

        let config = LiveNodeConfig::default();
        let mut node = LiveNodeBuilder::from_config(config)
            .unwrap()
            .with_name("TestNode")
            .build()
            .unwrap();

        let client_a = Rc::new(SimpleTestClient::new(
            ClientId::from("CLIENT-A"),
            AccountId::from("ACCOUNT-A"),
            Venue::from("BINANCE"),
        ));

        let client_b = Rc::new(SimpleTestClient::new(
            ClientId::from("CLIENT-B"),
            AccountId::from("ACCOUNT-B"),
            Venue::from("BINANCE"), // Same venue as client A
        ));

        // Register both clients
        {
            let mut engine = node.kernel_mut().exec_engine.borrow_mut();
            engine
                .register_client(Box::new(client_a.as_ref().clone()))
                .expect("should register client A");
            engine
                .register_venue_routing(ClientId::from("CLIENT-A"), Venue::from("BINANCE"))
                .expect("should set venue routing for BINANCE");
        }

        let live_client_b = LiveExecutionClient::new(Box::new(client_b.as_ref().clone()));
        node.add_exec_client_live(live_client_b)
            .await
            .expect("should add client B on same venue");

        // Add instrument to cache so routing can proceed
        let instrument = crypto_perpetual_ethusdt();
        let instrument_id = instrument.id();
        node.kernel()
            .cache()
            .borrow_mut()
            .add_instrument(InstrumentAny::CryptoPerpetual(instrument))
            .unwrap();

        let trader_id = TraderId::from("TESTER-012");
        let strategy_id = StrategyId::from("STRATEGY-001");

        // Test 1: Send command with explicit client_id = B → should route to B
        {
            let engine = node.kernel().exec_engine.borrow();

            // Create a test order
            let order = OrderTestBuilder::new(OrderType::Limit)
                .client_order_id(ClientOrderId::from("O-1"))
                .instrument_id(instrument_id)
                .quantity(Quantity::from("1.0"))
                .price(Price::from("1.5"))
                .build();

            let submit_with_explicit_b = SubmitOrder::new(
                trader_id,
                Some(ClientId::from("CLIENT-B")),
                strategy_id,
                instrument_id,
                ClientOrderId::from("O-1"),
                order.init_event().clone(),
                None,
                None,
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
            );

            let cmd = TradingCommand::SubmitOrder(submit_with_explicit_b);
            engine.execute(cmd);
        }

        // Test 2: Send command with NO explicit client_id → should route to A (default/first)
        {
            let engine = node.kernel().exec_engine.borrow();

            let order = OrderTestBuilder::new(OrderType::Limit)
                .client_order_id(ClientOrderId::from("O-2"))
                .instrument_id(instrument_id)
                .quantity(Quantity::from("1.0"))
                .price(Price::from("1.5"))
                .build();

            let submit_no_explicit_id = SubmitOrder::new(
                trader_id,
                None, // No explicit client_id → should route to default (A)
                strategy_id,
                instrument_id,
                ClientOrderId::from("O-2"),
                order.init_event().clone(),
                None,
                None,
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
            );

            let cmd = TradingCommand::SubmitOrder(submit_no_explicit_id);
            engine.execute(cmd);
        }

        // Verify routing: client_b should have received 1 command, client_a should have received 1
        assert_eq!(
            client_b.recorded_client_ids().len(),
            1,
            "CLIENT-B should have received exactly 1 command (explicit routing)"
        );
        assert_eq!(
            client_b.recorded_client_ids()[0],
            ClientId::from("CLIENT-B"),
            "CLIENT-B should have recorded its own client_id"
        );

        assert_eq!(
            client_a.recorded_client_ids().len(),
            1,
            "CLIENT-A should have received exactly 1 command (default routing)"
        );
        assert_eq!(
            client_a.recorded_client_ids()[0],
            ClientId::from("CLIENT-A"),
            "CLIENT-A should have recorded its own client_id"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    #[ignore]
    async fn bench_multi_account_node_at_scale() {
        use std::time::Instant;

        const NUM_ACCOUNTS: usize = 50;
        const NUM_ORDERS: usize = 5000;

        let _bus = MessageBus::new(TraderId::from("TESTER-BENCH"), UUID4::new(), None, None)
            .register_message_bus();

        let config = LiveNodeConfig::default();
        let mut node = LiveNodeBuilder::from_config(config)
            .unwrap()
            .with_name("BenchNode")
            .build()
            .unwrap();

        // Add instrument to cache
        let instrument = crypto_perpetual_ethusdt();
        let instrument_id = instrument.id();
        node.kernel()
            .cache()
            .borrow_mut()
            .add_instrument(InstrumentAny::CryptoPerpetual(instrument))
            .unwrap();

        let trader_id = TraderId::from("TESTER-BENCH");
        let strategy_id = StrategyId::from("STRATEGY-BENCH");

        // Measure initial memory footprint
        let initial_memory = get_physical_footprint_mb();
        println!("Initial physical footprint: {:.2} MB", initial_memory);

        // Create and register N clients across multiple venues
        let mut clients: Vec<Rc<SimpleTestClient>> = Vec::new();
        let mut add_times: Vec<u128> = Vec::with_capacity(NUM_ACCOUNTS);
        let mut venue_first_client: std::collections::HashSet<Venue> =
            std::collections::HashSet::new();

        for i in 0..NUM_ACCOUNTS {
            let client_id = ClientId::from(format!("CLIENT-{:04}", i));
            let account_id = AccountId::from(format!("ACCOUNT-{:04}", i));
            let venue = if i % 3 == 0 {
                Venue::from("BINANCE")
            } else if i % 3 == 1 {
                Venue::from("BYBIT")
            } else {
                Venue::from("DERIBIT")
            };

            let client = Rc::new(SimpleTestClient::new(
                client_id.clone(),
                account_id,
                venue.clone(),
            ));

            let add_start = Instant::now();
            if !venue_first_client.contains(&venue) {
                // First client per venue: register directly + venue routing
                {
                    let mut engine = node.kernel_mut().exec_engine.borrow_mut();
                    engine
                        .register_client(Box::new(client.as_ref().clone()))
                        .expect("should register first client");
                    engine
                        .register_venue_routing(client_id.clone(), venue.clone())
                        .expect("should set venue routing");
                }
                venue_first_client.insert(venue.clone());
            } else {
                // Subsequent clients on same venue: use add_exec_client_live
                let live_client = LiveExecutionClient::new(Box::new(client.as_ref().clone()));
                node.add_exec_client_live(live_client)
                    .await
                    .expect("should add exec client");
            }
            let add_elapsed = add_start.elapsed();
            add_times.push(add_elapsed.as_micros());

            clients.push(client);
        }

        // Measure memory after packing all accounts
        let final_memory = get_physical_footprint_mb();
        let total_memory_increase = final_memory - initial_memory;
        let per_account_mb = if NUM_ACCOUNTS > 0 {
            total_memory_increase / NUM_ACCOUNTS as f64
        } else {
            0.0
        };

        println!(
            "After packing {} accounts: {:.2} MB (increase: {:.2} MB, per-account: {:.4} MB)",
            NUM_ACCOUNTS, final_memory, total_memory_increase, per_account_mb
        );

        // Calculate add latency stats
        let mean_add_us = if !add_times.is_empty() {
            add_times.iter().sum::<u128>() / add_times.len() as u128
        } else {
            0
        };
        let last_add_us = add_times.last().copied().unwrap_or(0);
        println!(
            "Add latency - Mean: {:.3} ms ({} us), Last: {:.3} ms ({} us)",
            mean_add_us as f64 / 1000.0,
            mean_add_us,
            last_add_us as f64 / 1000.0,
            last_add_us
        );

        // Submit N orders across all accounts and measure throughput
        let order_start = Instant::now();
        {
            let engine = node.kernel().exec_engine.borrow();
            for order_idx in 0..NUM_ORDERS {
                let client_idx = order_idx % 3;
                let client_id = ClientId::from(format!("CLIENT-{:04}", client_idx));

                let order = OrderTestBuilder::new(OrderType::Limit)
                    .client_order_id(ClientOrderId::from(format!("O-{}", order_idx)))
                    .instrument_id(instrument_id)
                    .quantity(Quantity::from("1.0"))
                    .price(Price::from("1.5"))
                    .build();

                let submit = SubmitOrder::new(
                    trader_id,
                    Some(client_id),
                    strategy_id,
                    instrument_id,
                    ClientOrderId::from(format!("O-{}", order_idx)),
                    order.init_event().clone(),
                    None,
                    None,
                    None,
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                );

                let cmd = TradingCommand::SubmitOrder(submit);
                engine.execute(cmd);
            }
        }
        let order_elapsed = order_start.elapsed();
        let orders_per_sec = (NUM_ORDERS as f64 / order_elapsed.as_secs_f64()).round() as u64;
        println!(
            "Order throughput: {} orders in {:.2}s = {} orders/sec",
            NUM_ORDERS,
            order_elapsed.as_secs_f64(),
            orders_per_sec
        );

        // Verify per-account isolation: each of the 3 venue clients should have received some orders
        let mut total_recorded = 0;
        let mut clients_with_orders = 0;
        for (idx, client) in clients.iter().enumerate() {
            let recorded = client.recorded_client_ids();
            total_recorded += recorded.len();
            if recorded.len() > 0 {
                clients_with_orders += 1;
                println!("CLIENT-{:04}: {} orders", idx, recorded.len());
            }
            // Verify all recorded client_ids match this client's id
            for rec_id in recorded.iter() {
                assert_eq!(
                    *rec_id,
                    ClientId::from(format!("CLIENT-{:04}", idx)),
                    "CLIENT-{:04} recorded wrong client_id",
                    idx
                );
            }
        }

        assert!(
            total_recorded > 0,
            "At least some orders should be routed to clients"
        );
        assert!(
            clients_with_orders > 0,
            "At least one client should have received orders"
        );
        println!(
            "Per-account isolation: PASS - {} orders routed successfully",
            total_recorded
        );

        println!("\n=== BENCHMARK SUMMARY ===");
        println!("NUM_ACCOUNTS: {}", NUM_ACCOUNTS);
        println!("NUM_ORDERS: {}", NUM_ORDERS);
        println!("Per-account RAM: {:.4} MB", per_account_mb);
        println!("Mean add latency: {:.3} ms", mean_add_us as f64 / 1000.0);
        println!("Last add latency: {:.3} ms", last_add_us as f64 / 1000.0);
        println!("Orders/sec: {}", orders_per_sec);
        println!("Isolation: PASS");
    }
}

fn get_physical_footprint_mb() -> f64 {
    use std::process::{Command, Stdio};

    let pid = std::process::id();
    let output = Command::new("vmmap")
        .args(&["-summary", &pid.to_string()])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output();

    match output {
        Ok(out) => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            for line in stdout.lines() {
                if line.contains("Physical footprint:") {
                    // Parse format like "Physical footprint:     235.0M"
                    if let Some(value_str) = line.split(':').nth(1) {
                        let trimmed = value_str.trim();
                        if let Ok(bytes) = parse_memory_value(trimmed) {
                            return bytes / (1024.0 * 1024.0);
                        }
                    }
                }
            }
            0.0
        }
        Err(_) => 0.0,
    }
}

fn parse_memory_value(s: &str) -> Result<f64, Box<dyn std::error::Error>> {
    let s = s.trim();
    let (num_str, unit) = if s.ends_with('K') {
        (&s[..s.len() - 1], 1024.0)
    } else if s.ends_with('M') {
        (&s[..s.len() - 1], 1024.0 * 1024.0)
    } else if s.ends_with('G') {
        (&s[..s.len() - 1], 1024.0 * 1024.0 * 1024.0)
    } else {
        (s, 1.0)
    };

    let num = num_str.trim().parse::<f64>()?;
    Ok(num * unit)
}

// Tests for LiveNode::remove_exec_client
mod test_remove_exec_client {
    use nautilus_common::msgbus::MessageBus;
    use nautilus_live::execution::client::LiveExecutionClient;

    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn test_remove_exec_client_leaves_orders_and_positions() {
        let _bus = MessageBus::new(TraderId::from("TESTER-004"), UUID4::new(), None, None)
            .register_message_bus();

        let config = LiveNodeConfig::default();
        let mut node = LiveNodeBuilder::from_config(config)
            .unwrap()
            .with_name("TestNode")
            .build()
            .unwrap();

        // Setup two clients
        let client_a = super::test_add_exec_client::SimpleTestClient::new(
            ClientId::from("CLIENT-A"),
            AccountId::from("ACCOUNT-A"),
            Venue::from("SIM"),
        );

        let client_b = super::test_add_exec_client::SimpleTestClient::new(
            ClientId::from("CLIENT-B"),
            AccountId::from("ACCOUNT-B"),
            Venue::from("BINANCE"),
        );

        // Register and setup client A
        node.kernel_mut()
            .exec_engine
            .borrow_mut()
            .register_client(Box::new(client_a.clone()))
            .expect("should register client A");

        node.kernel_mut()
            .exec_engine
            .borrow_mut()
            .register_venue_routing(ClientId::from("CLIENT-A"), Venue::from("SIM"))
            .expect("should set routing for A");

        // Add client B
        let live_client_b = LiveExecutionClient::new(Box::new(client_b));
        let _ = node.add_exec_client_live(live_client_b).await;

        // Verify both clients are registered
        let engine = node.kernel().exec_engine.borrow();
        assert!(
            engine.get_client(&ClientId::from("CLIENT-A")).is_some(),
            "CLIENT-A should be registered before removal"
        );
        assert!(
            engine.get_client(&ClientId::from("CLIENT-B")).is_some(),
            "CLIENT-B should be registered before removal"
        );
        drop(engine);

        // Remove client B
        let result = node.remove_exec_client(ClientId::from("CLIENT-B")).await;
        assert!(result.is_ok(), "remove_exec_client should succeed");

        // Verify client B is deregistered but A remains
        let engine = node.kernel().exec_engine.borrow();
        assert!(
            engine.get_client(&ClientId::from("CLIENT-B")).is_none(),
            "CLIENT-B should not be registered after removal"
        );
        assert!(
            engine.get_client(&ClientId::from("CLIENT-A")).is_some(),
            "CLIENT-A should still be registered after removal"
        );
        drop(engine);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_remove_exec_client_frees_venue_and_routing() {
        let _bus = MessageBus::new(TraderId::from("TESTER-005"), UUID4::new(), None, None)
            .register_message_bus();

        let config = LiveNodeConfig::default();
        let mut node = LiveNodeBuilder::from_config(config)
            .unwrap()
            .with_name("TestNode")
            .build()
            .unwrap();

        let client_b = super::test_add_exec_client::SimpleTestClient::new(
            ClientId::from("CLIENT-B"),
            AccountId::from("ACCOUNT-B"),
            Venue::from("BINANCE"),
        );

        // Add client B
        let live_client_b = LiveExecutionClient::new(Box::new(client_b));
        let _ = node.add_exec_client_live(live_client_b).await;

        // Verify B is registered
        {
            let engine = node.kernel().exec_engine.borrow();
            assert!(
                engine.get_client(&ClientId::from("CLIENT-B")).is_some(),
                "CLIENT-B should be registered"
            );
        }

        // Remove client B
        let result = node.remove_exec_client(ClientId::from("CLIENT-B")).await;
        assert!(result.is_ok(), "remove_exec_client should succeed");

        // Verify client B is deregistered
        {
            let engine = node.kernel().exec_engine.borrow();
            assert!(
                engine.get_client(&ClientId::from("CLIENT-B")).is_none(),
                "CLIENT-B should not be registered after removal"
            );
        }

        // Now add a new client on the same venue - should succeed
        let client_b2 = super::test_add_exec_client::SimpleTestClient::new(
            ClientId::from("CLIENT-B2"),
            AccountId::from("ACCOUNT-B2"),
            Venue::from("BINANCE"),
        );

        let live_client_b2 = LiveExecutionClient::new(Box::new(client_b2));
        let result = node.add_exec_client_live(live_client_b2).await;

        assert!(
            result.is_ok(),
            "Should be able to add new client on BINANCE after removing old one"
        );

        let engine = node.kernel().exec_engine.borrow();
        assert!(
            engine.get_client(&ClientId::from("CLIENT-B2")).is_some(),
            "CLIENT-B2 should be registered"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_remove_unknown_client_errors() {
        let _bus = MessageBus::new(TraderId::from("TESTER-006"), UUID4::new(), None, None)
            .register_message_bus();

        let config = LiveNodeConfig::default();
        let mut node = LiveNodeBuilder::from_config(config)
            .unwrap()
            .with_name("TestNode")
            .build()
            .unwrap();

        let client_a = super::test_add_exec_client::SimpleTestClient::new(
            ClientId::from("CLIENT-A"),
            AccountId::from("ACCOUNT-A"),
            Venue::from("SIM"),
        );

        node.kernel_mut()
            .exec_engine
            .borrow_mut()
            .register_client(Box::new(client_a))
            .expect("should register client A");

        // Try to remove unknown client
        let result = node
            .remove_exec_client(ClientId::from("CLIENT-UNKNOWN"))
            .await;

        assert!(
            result.is_err(),
            "remove_exec_client should error for unknown client"
        );

        // Verify client A is still registered
        let engine = node.kernel().exec_engine.borrow();
        assert!(
            engine.get_client(&ClientId::from("CLIENT-A")).is_some(),
            "CLIENT-A should still be registered after failed removal"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_remove_exec_client_with_two_registered_clients() {
        let _bus = MessageBus::new(TraderId::from("TESTER-007"), UUID4::new(), None, None)
            .register_message_bus();

        let config = LiveNodeConfig::default();
        let mut node = LiveNodeBuilder::from_config(config)
            .unwrap()
            .with_name("TestNode")
            .build()
            .unwrap();

        // Setup two clients on different venues
        let client_a = super::test_add_exec_client::SimpleTestClient::new(
            ClientId::from("CLIENT-A"),
            AccountId::from("ACCOUNT-A"),
            Venue::from("SIM"),
        );

        let client_b = super::test_add_exec_client::SimpleTestClient::new(
            ClientId::from("CLIENT-B"),
            AccountId::from("ACCOUNT-B"),
            Venue::from("BINANCE"),
        );

        // Register client A
        node.kernel_mut()
            .exec_engine
            .borrow_mut()
            .register_client(Box::new(client_a))
            .expect("should register client A");

        node.kernel_mut()
            .exec_engine
            .borrow_mut()
            .register_venue_routing(ClientId::from("CLIENT-A"), Venue::from("SIM"))
            .expect("should set routing for A");

        // Add client B
        let live_client_b = LiveExecutionClient::new(Box::new(client_b));
        let _ = node.add_exec_client_live(live_client_b).await;

        // Both clients should be registered
        {
            let engine = node.kernel().exec_engine.borrow();
            assert!(
                engine.get_client(&ClientId::from("CLIENT-A")).is_some(),
                "CLIENT-A should be registered"
            );
            assert!(
                engine.get_client(&ClientId::from("CLIENT-B")).is_some(),
                "CLIENT-B should be registered"
            );
        }

        // Remove client B
        let result = node.remove_exec_client(ClientId::from("CLIENT-B")).await;
        assert!(result.is_ok(), "remove_exec_client should succeed");

        // Only A should remain registered
        let engine = node.kernel().exec_engine.borrow();
        assert!(
            engine.get_client(&ClientId::from("CLIENT-A")).is_some(),
            "CLIENT-A should still be registered"
        );
        assert!(
            engine.get_client(&ClientId::from("CLIENT-B")).is_none(),
            "CLIENT-B should not be registered"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_order_routes_to_correct_client() {
        let _bus = MessageBus::new(TraderId::from("TESTER-008"), UUID4::new(), None, None)
            .register_message_bus();

        let config = LiveNodeConfig::default();
        let mut node = LiveNodeBuilder::from_config(config)
            .unwrap()
            .with_name("TestNode")
            .build()
            .unwrap();

        // Setup two clients on different venues
        let client_a = super::test_add_exec_client::SimpleTestClient::new(
            ClientId::from("CLIENT-A"),
            AccountId::from("ACCOUNT-A"),
            Venue::from("SIM"),
        );

        let client_b = super::test_add_exec_client::SimpleTestClient::new(
            ClientId::from("CLIENT-B"),
            AccountId::from("ACCOUNT-B"),
            Venue::from("BINANCE"),
        );

        // Register client A directly on SIM venue
        node.kernel_mut()
            .exec_engine
            .borrow_mut()
            .register_client(Box::new(client_a))
            .expect("should register client A");

        node.kernel_mut()
            .exec_engine
            .borrow_mut()
            .register_venue_routing(ClientId::from("CLIENT-A"), Venue::from("SIM"))
            .expect("should set routing for A");

        // Add client B on BINANCE (add_exec_client_live registers routing automatically)
        let live_client_b = LiveExecutionClient::new(Box::new(client_b));
        let result = node.add_exec_client_live(live_client_b).await;
        assert!(result.is_ok(), "add_exec_client_live should succeed");

        // Verify both clients are registered
        {
            let engine = node.kernel().exec_engine.borrow();
            assert!(
                engine.get_client(&ClientId::from("CLIENT-A")).is_some(),
                "CLIENT-A should be registered"
            );
            assert!(
                engine.get_client(&ClientId::from("CLIENT-B")).is_some(),
                "CLIENT-B should be registered"
            );
        }

        let cache = node.kernel().cache.clone();

        // Verify routing: SIM venue should be routed to CLIENT-A
        {
            let routed_client = cache
                .borrow()
                .client_id_for_venue(&Venue::from("SIM"))
                .copied();
            assert_eq!(
                routed_client,
                Some(ClientId::from("CLIENT-A")),
                "SIM venue must be routed to CLIENT-A"
            );
        }

        // Verify routing: BINANCE venue should be routed to CLIENT-B
        {
            let routed_client = cache
                .borrow()
                .client_id_for_venue(&Venue::from("BINANCE"))
                .copied();
            assert_eq!(
                routed_client,
                Some(ClientId::from("CLIENT-B")),
                "BINANCE venue must be routed to CLIENT-B"
            );
        }

        // Verify routing distinguishes venues: they must route to different clients
        {
            let sim_route = cache
                .borrow()
                .client_id_for_venue(&Venue::from("SIM"))
                .copied();
            let binance_route = cache
                .borrow()
                .client_id_for_venue(&Venue::from("BINANCE"))
                .copied();
            assert_ne!(
                sim_route, binance_route,
                "SIM and BINANCE venues must route to different clients"
            );
        }
    }

    mod test_lifecycle_commands {
        use nautilus_common::msgbus::MessageBus;
        use nautilus_live::{command::LifecycleCommand, execution::client::LiveExecutionClient};

        use super::*;

        #[tokio::test(flavor = "current_thread")]
        async fn test_lifecycle_command_add_and_remove_via_response_channel() {
            let _bus = MessageBus::new(TraderId::from("TESTER-009"), UUID4::new(), None, None)
                .register_message_bus();

            let config = LiveNodeConfig::default();
            let mut node = LiveNodeBuilder::from_config(config)
                .unwrap()
                .with_name("TestNode")
                .build()
                .unwrap();

            let client_a = super::test_add_exec_client::SimpleTestClient::new(
                ClientId::from("CLIENT-A"),
                AccountId::from("ACCOUNT-A"),
                Venue::from("SIM"),
            );

            let client_b = super::test_add_exec_client::SimpleTestClient::new(
                ClientId::from("CLIENT-B"),
                AccountId::from("ACCOUNT-B"),
                Venue::from("BINANCE"),
            );

            // Register client A through the node so startup reconciliation finds its live handle
            node.add_exec_client_live(LiveExecutionClient::new(Box::new(client_a)))
                .await
                .expect("should register client A");

            let engine = node.kernel().exec_engine.clone();
            let handle = node.handle();

            // Get the lifecycle command sender BEFORE moving node into RefCell
            let tx = node
                .get_lifecycle_cmd_sender()
                .expect("lifecycle_cmd_tx should be populated after from_config build");

            let node = Rc::new(RefCell::new(node));
            let local = tokio::task::LocalSet::new();

            local
                .run_until(async {
                    // Spawn the node runner
                    tokio::task::spawn_local({
                        let node = node.clone();
                        async move {
                            let mut node_ref = node.borrow_mut();
                            let _ = node_ref.run().await;
                        }
                    });

                    // Give the loop time to initialize
                    tokio::task::yield_now().await;

                    // Test Add command via response channel
                    let live_client_b = LiveExecutionClient::new(Box::new(client_b));
                    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
                    tx.send(LifecycleCommand::AddExecClient(
                        Box::new(live_client_b),
                        reply_tx,
                    ))
                    .expect("should send Add command");

                    // Block on reply from event loop
                    let reply = reply_rx.await.expect("event loop dropped reply channel");
                    assert!(reply.is_ok(), "Add command should succeed: {:?}", reply);

                    // Verify client B is registered
                    {
                        let engine_ref = engine.borrow();
                        assert!(
                            engine_ref.get_client(&ClientId::from("CLIENT-B")).is_some(),
                            "CLIENT-B should be registered after Add command"
                        );
                        assert!(
                            engine_ref.get_client(&ClientId::from("CLIENT-A")).is_some(),
                            "CLIENT-A should still be registered"
                        );
                    }

                    // Test Remove command via response channel
                    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
                    tx.send(LifecycleCommand::RemoveExecClient(
                        ClientId::from("CLIENT-B"),
                        reply_tx,
                    ))
                    .expect("should send Remove command");

                    // Block on reply from event loop
                    let reply = reply_rx.await.expect("event loop dropped reply channel");
                    assert!(reply.is_ok(), "Remove command should succeed: {:?}", reply);

                    // Verify client B is deregistered
                    {
                        let engine_ref = engine.borrow();
                        assert!(
                            engine_ref.get_client(&ClientId::from("CLIENT-B")).is_none(),
                            "CLIENT-B should not be registered after Remove command"
                        );
                        assert!(
                            engine_ref.get_client(&ClientId::from("CLIENT-A")).is_some(),
                            "CLIENT-A should still be registered"
                        );
                    }

                    // Stop the node
                    handle.stop();
                })
                .await;
        }

        #[tokio::test(flavor = "current_thread")]
        async fn test_lifecycle_command_add_duplicate_venue_succeeds() {
            let _bus = MessageBus::new(TraderId::from("TESTER-010"), UUID4::new(), None, None)
                .register_message_bus();

            let config = LiveNodeConfig::default();
            let mut node = LiveNodeBuilder::from_config(config)
                .unwrap()
                .with_name("TestNode")
                .build()
                .unwrap();

            let client_a = super::test_add_exec_client::SimpleTestClient::new(
                ClientId::from("CLIENT-A"),
                AccountId::from("ACCOUNT-A"),
                Venue::from("SIM"),
            );

            let client_b = super::test_add_exec_client::SimpleTestClient::new(
                ClientId::from("CLIENT-B"),
                AccountId::from("ACCOUNT-B"),
                Venue::from("SIM"), // Same venue as client A - now allowed
            );

            // Register client A through the node so startup reconciliation finds its live handle
            node.add_exec_client_live(LiveExecutionClient::new(Box::new(client_a)))
                .await
                .expect("should register client A");

            let engine = node.kernel().exec_engine.clone();
            let handle = node.handle();

            // Get the lifecycle command sender BEFORE moving node into RefCell
            let tx = node
                .get_lifecycle_cmd_sender()
                .expect("lifecycle_cmd_tx should be populated after from_config build");

            let node = Rc::new(RefCell::new(node));
            let local = tokio::task::LocalSet::new();

            local
                .run_until(async {
                    // Spawn the node runner
                    tokio::task::spawn_local({
                        let node = node.clone();
                        async move {
                            let mut node_ref = node.borrow_mut();
                            let _ = node_ref.run().await;
                        }
                    });

                    // Give the loop time to initialize
                    tokio::task::yield_now().await;

                    // Try to add client B on the same venue as client A - now allowed
                    let live_client_b = LiveExecutionClient::new(Box::new(client_b));
                    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
                    tx.send(LifecycleCommand::AddExecClient(
                        Box::new(live_client_b),
                        reply_tx,
                    ))
                    .expect("should send Add command");

                    // Block on reply from event loop - should succeed
                    let reply = reply_rx.await.expect("event loop dropped reply channel");
                    assert!(
                        reply.is_ok(),
                        "Add command should succeed for 2nd client on same venue"
                    );

                    // Verify both clients are registered
                    {
                        let engine_ref = engine.borrow();
                        assert!(
                            engine_ref.get_client(&ClientId::from("CLIENT-B")).is_some(),
                            "CLIENT-B should be registered on same venue as CLIENT-A"
                        );
                        assert!(
                            engine_ref.get_client(&ClientId::from("CLIENT-A")).is_some(),
                            "CLIENT-A should still be registered"
                        );
                    }

                    // Stop the node
                    handle.stop();
                })
                .await;
        }
    }

    // ============ Old tests removed (see above for response channel implementation) ============
    /*
            let _bus = MessageBus::new(TraderId::from("TESTER-009"), UUID4::new(), None, None)
                .register_message_bus();

            let config = LiveNodeConfig::default();
            let mut node = LiveNodeBuilder::from_config(config)
                .unwrap()
                .with_name("TestNode")
                .build()
                .unwrap();

            let client_a = SimpleTestClient::new(
                ClientId::from("CLIENT-A"),
                AccountId::from("ACCOUNT-A"),
                Venue::from("SIM"),
            );

            let client_b = SimpleTestClient::new(
                ClientId::from("CLIENT-B"),
                AccountId::from("ACCOUNT-B"),
                Venue::from("BINANCE"),
            );

            // Register client A first
            node.kernel_mut()
                .exec_engine
                .borrow_mut()
                .register_client(Box::new(client_a))
                .expect("should register client A");

            let engine = node.kernel().exec_engine.clone();
            let handle = node.handle();

            let node = Rc::new(RefCell::new(node));
            let local = tokio::task::LocalSet::new();

            let tx = {
                let node_for_run = node.clone();
                let node_for_sender = node.clone();

                local.run_until(async move {
                    tokio::task::spawn_local({
                        let node = node_for_run.clone();
                        async move {
                            let mut node_ref = node.borrow_mut();
                            let _ = node_ref.run().await;
                        }
                    });

                    // Poll for the sender to become available
                    let tx = loop {
                        tokio::task::yield_now().await;
                        if let Ok(node_ref) = node_for_sender.try_borrow() {
                            if let Some(sender) = node_ref.get_lifecycle_cmd_sender() {
                                drop(node_ref);
                                break sender;
                            }
                        }
                    };
                    tx
                })
                .await
            };

            // Test Add command via response channel
            let live_client_b = LiveExecutionClient::new(Box::new(client_b));
            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
            tx.send(LifecycleCommand::AddExecClient(Box::new(live_client_b), reply_tx))
                .expect("should send Add command");

            // Block on reply from event loop
            let reply = reply_rx.await.expect("event loop dropped reply channel");
            assert!(reply.is_ok(), "Add command should succeed");

            // Verify client B is registered
            {
                let engine_ref = engine.borrow();
                assert!(
                    engine_ref.get_client(&ClientId::from("CLIENT-B")).is_some(),
                    "CLIENT-B should be registered after Add command"
                );
                assert!(
                    engine_ref.get_client(&ClientId::from("CLIENT-A")).is_some(),
                    "CLIENT-A should still be registered"
                );
            }

            // Test Remove command via response channel
            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
            tx.send(LifecycleCommand::RemoveExecClient(ClientId::from("CLIENT-B"), reply_tx))
                .expect("should send Remove command");

            // Block on reply from event loop
            let reply = reply_rx.await.expect("event loop dropped reply channel");
            assert!(reply.is_ok(), "Remove command should succeed");

            // Verify client B is deregistered
            {
                let engine_ref = engine.borrow();
                assert!(
                    engine_ref.get_client(&ClientId::from("CLIENT-B")).is_none(),
                    "CLIENT-B should not be registered after Remove command"
                );
                assert!(
                    engine_ref.get_client(&ClientId::from("CLIENT-A")).is_some(),
                    "CLIENT-A should still be registered"
                );
            }

            // Stop the node
            handle.stop();
        }

        #[tokio::test(flavor = "current_thread")]
        async fn test_lifecycle_command_add_duplicate_venue_returns_error() {
            let _bus = MessageBus::new(TraderId::from("TESTER-010"), UUID4::new(), None, None)
                .register_message_bus();

            let config = LiveNodeConfig::default();
            let mut node = LiveNodeBuilder::from_config(config)
                .unwrap()
                .with_name("TestNode")
                .build()
                .unwrap();

            let client_a = SimpleTestClient::new(
                ClientId::from("CLIENT-A"),
                AccountId::from("ACCOUNT-A"),
                Venue::from("SIM"),
            );

            let client_b = SimpleTestClient::new(
                ClientId::from("CLIENT-B"),
                AccountId::from("ACCOUNT-B"),
                Venue::from("SIM"), // Same venue as client A - will cause duplicate error
            );

            // Register client A first
            node.kernel_mut()
                .exec_engine
                .borrow_mut()
                .register_client(Box::new(client_a))
                .expect("should register client A");

            let engine = node.kernel().exec_engine.clone();
            let handle = node.handle();

            let node = Rc::new(RefCell::new(node));
            let local = tokio::task::LocalSet::new();

            let tx = {
                let node_for_run = node.clone();
                let node_for_sender = node.clone();

                local.run_until(async move {
                    tokio::task::spawn_local({
                        let node = node_for_run.clone();
                        async move {
                            let mut node_ref = node.borrow_mut();
                            let _ = node_ref.run().await;
                        }
                    });

                    // Poll for the sender to become available
                    let tx = loop {
                        tokio::task::yield_now().await;
                        if let Ok(node_ref) = node_for_sender.try_borrow() {
                            if let Some(sender) = node_ref.get_lifecycle_cmd_sender() {
                                drop(node_ref);
                                break sender;
                            }
                        }
                    };
                    tx
                })
                .await
            };

            // Try to add client B on the same venue as client A
            let live_client_b = LiveExecutionClient::new(Box::new(client_b));
            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
            tx.send(LifecycleCommand::AddExecClient(Box::new(live_client_b), reply_tx))
                .expect("should send Add command");

            // Block on reply from event loop - should be an error
            let reply = reply_rx.await.expect("event loop dropped reply channel");
            assert!(reply.is_err(), "Add command should fail for duplicate venue");
            assert!(
                reply.unwrap_err().contains("already has a registered execution client"),
                "Error message should mention duplicate venue"
            );

            // Verify only client A is registered
            {
                let engine_ref = engine.borrow();
                assert!(
                    engine_ref.get_client(&ClientId::from("CLIENT-A")).is_some(),
                    "CLIENT-A should still be registered"
                );
                assert!(
                    engine_ref.get_client(&ClientId::from("CLIENT-B")).is_none(),
                    "CLIENT-B should not be registered due to duplicate venue"
                );
            }

            // Stop the node
            handle.stop();
        }
    }
    */
}
