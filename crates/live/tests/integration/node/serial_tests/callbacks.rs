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

use nautilus_common::{
    actor::{
        DataActorNative,
        registry::{ActorAccessError, register_actor},
    },
    cache::{
        CacheConfig,
        database::{CacheDatabaseAdapter, CacheDatabaseFactory},
    },
    live::runner::get_system_event_sender,
    messages::{
        SystemEvent,
        system::{SocketState, SocketStateChange, SocketStateChanged},
    },
    signal::Signal,
};
use nautilus_data::engine::DataEngine;
use nautilus_execution::engine::ExecutionEngine;
use nautilus_live::execution::submission::SubmissionRecoveryPolicy;
use nautilus_testkit::cache::TestCacheDatabaseControl;
use ustr::Ustr;

use super::{startup::StartupSocketActor, *};
use crate::dispatch_fixtures::{TurnActor, latch_publication_failure, queue_turn_callback};

#[derive(Debug)]
struct FailingTimerActor {
    core: DataActorCore,
    received: Rc<RefCell<Vec<u64>>>,
    stop_on_start: Option<LiveNodeHandle>,
}

nautilus_actor!(FailingTimerActor);

impl DataActor for FailingTimerActor {
    fn on_start(&mut self) -> anyhow::Result<()> {
        for timestamp in [17, 23] {
            let received = self.received.clone();
            let callback = TimeEventCallback::RustLocal(Rc::new(move |_| {
                received.borrow_mut().push(timestamp);

                if timestamp == 17 {
                    latch_publication_failure();
                }
            }));

            nautilus_common::runner::get_time_event_sender().send(TimeEventMessage::new(
                TimeEvent::new(
                    "callback-failure".into(),
                    UUID4::new(),
                    timestamp.into(),
                    timestamp.into(),
                ),
                callback,
            ));
        }

        if let Some(handle) = &self.stop_on_start {
            handle.stop();
        }

        Ok(())
    }
}

#[rstest]
#[tokio::test]
async fn test_callback_failure_stops_later_live_events(
    #[values(false, true)] incomplete_submission: bool,
    #[values(false, true)] stop_on_start: bool,
) {
    actor::clear_callbacks().unwrap();

    let config = LiveNodeConfig {
        exec_engine: LiveExecutionEngineConfig {
            reconciliation: false,
            submission_recovery_policy: SubmissionRecoveryPolicy::RetainUnresolved,
            ..Default::default()
        },
        timeout_connection: Duration::ZERO,
        timeout_reconciliation: Duration::ZERO,
        timeout_portfolio: Duration::ZERO,
        timeout_disconnection: Duration::ZERO,
        delay_post_stop: Duration::from_secs(1),
        ..Default::default()
    };

    let mut node = LiveNode::build("CallbackFailureNode".to_string(), Some(config)).unwrap();

    if incomplete_submission {
        let order = OrderTestBuilder::new(OrderType::Market)
            .client_order_id(ClientOrderId::from("O-CALLBACK-UNRESOLVED"))
            .instrument_id(InstrumentId::from("EUR/USD.SIM"))
            .quantity(Quantity::from("1"))
            .build();
        node.exec_manager_mut()
            .register_submission(order.init_event(), None);
    }

    let received = Rc::new(RefCell::new(Vec::new()));
    node.add_actor(FailingTimerActor {
        core: DataActorCore::new(DataActorConfig {
            actor_id: Some(ActorId::from("CALLBACK-FAILURE")),
            ..Default::default()
        }),
        received: received.clone(),
        stop_on_start: stop_on_start.then(|| node.handle()),
    })
    .unwrap();

    let result = node.run_with_mode(NodeRunMode::Hosted).await;

    let error = result.unwrap_err();
    assert!(error.to_string().contains("Callback publication unwound"));

    if incomplete_submission {
        assert!(error.to_string().contains("O-CALLBACK-UNRESOLVED"));
    }

    let state = node.state();
    let final_drain = node.handle().metrics_snapshot().final_drain;
    let trader_stopped = node.kernel().trader.borrow().is_stopped();
    let failure = actor::callback_failure();
    node.dispose();

    assert_eq!(
        error.downcast_ref::<CallbackDispatchError>(),
        Some(&CallbackDispatchError::PublicationUnwound)
    );
    assert_eq!(*received.borrow(), [17]);
    assert_eq!(state, NodeState::Stopped);
    assert_eq!(final_drain, None);
    assert!(trader_stopped);
    assert_eq!(failure, Some(CallbackDispatchError::PublicationUnwound));
    assert_eq!(actor::callback_failure(), None);
    assert_eq!(actor::clear_callbacks(), Ok(()));
}

fn startup_socket_node(
    trader_id: &str,
    cache_factory: bool,
) -> (
    LiveNode,
    Rc<RefCell<Vec<SocketStateChanged>>>,
    SocketStateChange,
) {
    let config = LiveNodeConfig {
        trader_id: TraderId::from(trader_id),
        exec_engine: LiveExecutionEngineConfig {
            reconciliation: false,
            ..Default::default()
        },
        timeout_connection: Duration::ZERO,
        timeout_reconciliation: Duration::ZERO,
        timeout_portfolio: Duration::ZERO,
        timeout_disconnection: Duration::ZERO,
        delay_post_stop: Duration::ZERO,
        ..Default::default()
    };

    let mut builder = LiveNodeBuilder::from_config(config)
        .unwrap()
        .with_name("SocketStartupNode");

    if cache_factory {
        builder = builder.with_cache_database_factory(Box::new(StartupCacheFactory));
    }

    let mut node = builder.build().unwrap();
    let received = Rc::new(RefCell::new(Vec::new()));
    node.add_actor(StartupSocketActor::new(Rc::clone(&received)))
        .unwrap();

    let change = SocketStateChange::new(
        ClientId::from("BINANCE"),
        Some(Venue::from("BINANCE")),
        Ustr::from("binance-futures-market-streams"),
        SocketState::Connected,
    );

    get_system_event_sender()
        .send(SystemEvent::SocketState(change))
        .unwrap();

    (node, received, change)
}

#[rstest]
#[tokio::test]
async fn test_start_publishes_socket_change_after_actor_subscribes() {
    let (mut node, received, change) = startup_socket_node("SOCKET-STARTUP-001", false);

    node.start().await.unwrap();

    {
        let events = received.borrow();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].trader_id, TraderId::from("SOCKET-STARTUP-001"));
        assert_eq!(events[0].client_id, change.client_id);
        assert_eq!(events[0].venue, change.venue);
        assert_eq!(events[0].endpoint, change.endpoint);
        assert_eq!(events[0].state, change.state);
        assert_ne!(events[0].event_id, UUID4::default());
        assert_ne!(events[0].ts_event, UnixNanos::default());
        assert_eq!(events[0].ts_init, events[0].ts_event);
    }

    node.stop().await.unwrap();
    node.dispose();
}

#[rstest]
#[tokio::test]
async fn test_start_rejects_queued_delivery_before_startup(#[values(false, true)] restart: bool) {
    let (mut node, received, _) = startup_socket_node("QUEUED-START-001", true);

    let queued_delivery = actor::QueuedCallbackScope::enter();
    let error = node.start().await.unwrap_err();
    assert!(node.has_pending_cache_database());
    let rejected_state = node.state();
    let stop_error = node.stop().await.unwrap_err();
    drop(queued_delivery);

    if restart {
        node.start().await.unwrap();
        let queued_delivery = actor::QueuedCallbackScope::enter();
        let running_error = node.start().await.unwrap_err();
        drop(queued_delivery);
        assert_eq!(running_error.to_string(), error.to_string());
        node.stop().await.unwrap();
    }

    node.dispose();

    assert_eq!(
        error.to_string(),
        "Queued callback delivery is selected but LiveNode::start() does not run an event loop to deliver callbacks; use LiveNode::run()"
    );
    assert_eq!(rejected_state, NodeState::Idle);
    assert_eq!(stop_error.to_string(), "Not running");
    assert_eq!(received.borrow().len(), usize::from(restart));
    assert_eq!(node.state(), NodeState::Stopped);
}

#[derive(Debug)]
struct StartupCacheFactory;

#[async_trait::async_trait]
impl CacheDatabaseFactory for StartupCacheFactory {
    async fn create(
        &self,
        _: TraderId,
        _: UUID4,
        _: CacheConfig,
    ) -> anyhow::Result<Box<dyn CacheDatabaseAdapter>> {
        let (database, _) = TestCacheDatabaseControl::create();
        Ok(Box::new(database))
    }
}

#[rstest]
#[tokio::test]
async fn test_run_accepts_queued_delivery(#[values(false, true)] hosted: bool) {
    let (mut node, received, _) = startup_socket_node("QUEUED-RUN-001", false);
    let handle = node.handle();
    let stop = async {
        while !handle.is_running() {
            tokio::task::yield_now().await;
        }

        handle.stop();
    };

    let run = async {
        if hosted {
            node.run_with_mode(NodeRunMode::Hosted).await
        } else {
            node.run().await
        }
    };

    let queued_delivery = actor::QueuedCallbackScope::enter();
    let (result, ()) =
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(run, stop) })
            .await
            .expect("queued run and handle stop should finish");
    result.unwrap();
    assert!(actor::callbacks_queued());

    assert_eq!(node.state(), NodeState::Stopped);
    assert_eq!(received.borrow().len(), 1);

    node.dispose();
    drop(queued_delivery);
}

#[derive(Debug)]
struct SocketSignalStrategy {
    core: StrategyCore,
    data_engine: Rc<RefCell<DataEngine>>,
    exec_engine: Rc<RefCell<ExecutionEngine>>,
    trace: Rc<RefCell<Vec<String>>>,
    panic_on_socket: bool,
}

nautilus_strategy!(SocketSignalStrategy);

impl DataActor for SocketSignalStrategy {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.record("start");
        self.subscribe_socket_state(None, None, None);
        self.subscribe_signal("socket", None);
        Ok(())
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "the unwind case requires a panic inside the socket hook"
    )]
    fn on_socket_state(&mut self, event: &SocketStateChanged) -> anyhow::Result<()> {
        self.record("socket");
        assert!(!self.panic_on_socket, "socket hook panic");

        for ordinal in 0..1025 {
            self.publish_signal("socket", ordinal.to_string(), event.ts_event);
        }

        self.record("socket returned");
        Ok(())
    }

    fn on_signal(&mut self, signal: &Signal) -> anyhow::Result<()> {
        self.record(&signal.value);

        if signal.value == "1024" {
            self.shutdown_system(None);
            self.record("shutdown requested");
        }

        Ok(())
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "disposal logs hook errors, so a failed assertion must panic"
    )]
    fn on_stop(&mut self) -> anyhow::Result<()> {
        if self.panic_on_socket {
            // Disposal stops the trader after the run has unwound
            assert!(!actor::callbacks_queued());
        } else {
            self.record("stop");
        }

        Ok(())
    }
}

impl SocketSignalStrategy {
    fn record(&self, value: &str) {
        let entry = ActorEntry::<Self>::find(&self.actor_id().inner()).unwrap();
        assert_eq!(entry.read(|_| ()), Err(ActorAccessError::Busy));
        assert!(self.data_engine.try_borrow_mut().is_ok());
        assert!(self.exec_engine.try_borrow_mut().is_ok());
        assert!(self.cache_rc().try_borrow_mut().is_ok());
        self.trace.borrow_mut().push(value.to_owned());
    }
}

#[rstest]
#[case::owned(false, false)]
#[case::hosted(true, false)]
#[case::unwind(true, true)]
#[tokio::test]
async fn test_run_scopes_queued_delivery(#[case] hosted: bool, #[case] panic_on_socket: bool) {
    use std::panic::AssertUnwindSafe;

    let (mut node, received, _) = startup_socket_node("QUEUED-RUN-001", false);
    let trace = Rc::new(RefCell::new(Vec::new()));
    node.add_strategy(SocketSignalStrategy {
        core: StrategyCore::new(StrategyConfig::default()),
        data_engine: node.kernel().data_engine.clone(),
        exec_engine: node.kernel().exec_engine.clone(),
        trace: trace.clone(),
        panic_on_socket,
    })
    .unwrap();

    assert!(!actor::callbacks_queued());

    let run = async {
        if hosted {
            node.run_with_mode(NodeRunMode::Hosted).await
        } else {
            node.run().await
        }
    };

    let result = tokio::time::timeout(Duration::from_secs(5), AssertUnwindSafe(run).catch_unwind())
        .await
        .expect("socket signal should stop the node");
    assert!(!actor::callbacks_queued());

    if panic_on_socket {
        let panic = result.unwrap_err();
        assert_eq!(panic.downcast_ref::<&str>(), Some(&"socket hook panic"));
        assert_eq!(*trace.borrow(), ["start", "socket"]);
    } else {
        result.unwrap().unwrap();
        assert_eq!(node.state(), NodeState::Stopped);
        assert_eq!(received.borrow().len(), 1);
        let mut expected = vec![
            "start".to_owned(),
            "socket".to_owned(),
            "socket returned".to_owned(),
        ];
        expected.extend((0..1025).map(|ordinal| ordinal.to_string()));
        expected.extend(["shutdown requested".to_owned(), "stop".to_owned()]);
        assert_eq!(*trace.borrow(), expected);
    }

    node.dispose();
}

#[tokio::test(start_paused = true)]
async fn test_run_polls_ready_timer_between_callback_batches() {
    let (mut node, _, _) = startup_socket_node("BATCH-001", false);
    let handle = node.handle();
    let trace = Rc::new(RefCell::new(Vec::new()));
    let drain_counts = Rc::new(RefCell::new(Vec::new()));
    register_actor(TurnActor);

    let driver = async {
        while !handle.is_running() {
            tokio::task::yield_now().await;
        }

        let queued = trace.clone();
        let before_counts = drain_counts.clone();
        let before_handle = handle.clone();

        let publish = TimeEventCallback::RustLocal(Rc::new(move |_| {
            before_counts
                .borrow_mut()
                .push(before_handle.metrics_snapshot().callback_drains);

            for ordinal in 0..1025 {
                queue_turn_callback(&queued, move || ordinal.to_string());
            }
        }));

        let observed = trace.clone();
        let between_counts = drain_counts.clone();
        let between_handle = handle.clone();

        let timer = TimeEventCallback::RustLocal(Rc::new(move |_| {
            observed.borrow_mut().push("timer".to_string());
            between_counts
                .borrow_mut()
                .push(between_handle.metrics_snapshot().callback_drains);
        }));

        let after_counts = drain_counts.clone();
        let stop = TimeEventCallback::RustLocal(Rc::new(move |_| {
            after_counts
                .borrow_mut()
                .push(handle.metrics_snapshot().callback_drains);
            handle.stop();
        }));

        let sender = nautilus_common::runner::get_time_event_sender();

        for callback in [publish, timer, stop] {
            let event = TimeEvent::new("ready".into(), UUID4::new(), 0.into(), 0.into());
            sender.send(TimeEventMessage::new(event, callback));
        }
    };

    let (result, ()) = tokio::join!(node.run_with_mode(NodeRunMode::Hosted), driver);
    result.unwrap();
    let mut expected: Vec<_> = (0..1025).map(|ordinal| ordinal.to_string()).collect();
    expected.insert(1024, "timer".to_string());
    assert_eq!(*trace.borrow(), expected);
    let counts = drain_counts.borrow();
    let baseline = counts[0];
    assert_eq!(*counts, [baseline, baseline + 1, baseline + 2]);
    node.dispose();
}
