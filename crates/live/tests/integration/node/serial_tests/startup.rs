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

use indexmap::IndexMap;
#[cfg(not(madsim))]
use nautilus_common::messages::ExecutionReport;
use nautilus_common::{
    cache::{
        CacheConfig,
        database::{CacheDatabaseAdapter, CacheDatabaseFactory},
    },
    live::runner::get_system_event_sender,
    messages::{
        SystemEvent,
        system::{SocketState, SocketStateChange, SocketStateChanged},
    },
    msgbus::{TypedHandler, TypedIntoHandler},
};
use nautilus_data::DataClientAdapter;
use nautilus_model::{
    events::order::spec::OrderSubmittedSpec, identifiers::Symbol, instruments::Equity,
};
use nautilus_testkit::{cache::TestCacheDatabaseControl, components::StateStrategy};
use ustr::Ustr;

use super::{
    super::{
        super::startup::add_startup_margin_account,
        startup_execution::{
            run_until_started, startup_execution_node, startup_node_with_gated_client,
        },
    },
    *,
};
use crate::dispatch_fixtures::stub_trading_command_message;

#[rstest]
#[case::two_then_three([2, 3], false)]
#[case::three_then_two([3, 2], false)]
#[case::unresolved_second_report([2, 3], true)]
#[tokio::test]
async fn test_startup_recovers_external_netting_by_account(
    #[case] quantities: [u64; 2],
    #[case] missing_price: bool,
) {
    let instrument_id = InstrumentId::from("SYNTH.XNAS");
    let instrument = Equity::builder()
        .instrument_id(instrument_id)
        .raw_symbol(Symbol::from("SYNTH"))
        .currency(Currency::USD())
        .price_precision(2)
        .price_increment(Price::from("0.01"))
        .ts_event(UnixNanos::default())
        .ts_init(UnixNanos::default())
        .build()
        .unwrap();

    let config = LiveNodeConfig {
        exec_engine: LiveExecutionEngineConfig {
            reconciliation: true,
            generate_missing_orders: true,
            ..Default::default()
        },
        delay_post_stop: Duration::ZERO,
        timeout_disconnection: Duration::from_millis(50),
        ..Default::default()
    };

    let mut builder = LiveNodeBuilder::from_config(config).unwrap();
    let mut clients = IndexMap::new();

    for (venue, account) in [("SIMONE", "SIMONE-001"), ("SIMTWO", "SIMTWO-001")] {
        let client_id = ClientId::from(venue);
        let account_id = AccountId::from(account);
        let venue = Venue::from(venue);
        let state = StartupMassStatusClientState::default();
        let factory = StartupMassStatusExecutionClientFactory::new(
            state.clone(),
            StartupMassStatusBehavior::Available,
        )
        .with_identity(client_id, account_id, venue)
        .with_handles_all_order_venues()
        .with_oms_type(OmsType::Netting);
        builder = builder
            .add_exec_client(
                Some(client_id.to_string()),
                Box::new(factory),
                Box::new(StartupMassStatusExecutionClientConfig),
            )
            .unwrap();
        clients.insert(client_id, (account_id, venue, state));
    }

    let mut node = builder.build().unwrap();
    let cache = node.kernel().cache();
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::Equity(instrument))
        .unwrap();

    // Startup follows the engine's registration order
    let client_ids = node.kernel().exec_engine().borrow().client_ids();
    assert_eq!(client_ids.len(), quantities.len());

    for (index, (&client_id, qty)) in client_ids.iter().zip(quantities).enumerate() {
        let (account_id, venue, state) = &clients[&client_id];
        add_startup_margin_account(&node, *account_id, Currency::USD());
        let mut status =
            ExecutionMassStatus::new(client_id, *account_id, *venue, UnixNanos::default(), None);
        status.add_position_reports(vec![PositionStatusReport::new(
            *account_id,
            instrument_id,
            PositionSide::Long,
            Quantity::from(qty),
            UnixNanos::from(1_000_000),
            UnixNanos::from(1_000_000),
            None,
            None,
            (!(missing_price && index == 1)).then_some(dec!(100)),
        )]);
        *state.mass_status.lock() = Some(status);
    }

    let starts = Rc::new(Cell::new(0));
    node.add_actor(StartupActor {
        core: DataActorCore::new(DataActorConfig::default()),
        starts: starts.clone(),
    })
    .unwrap();

    let result = tokio::time::timeout(Duration::from_secs(5), node.start())
        .await
        .expect("startup must complete");

    if missing_price {
        let client_id = client_ids[1];
        let account_id = clients[&client_id].0;
        let qty = quantities[1];
        assert_eq!(
            result.unwrap_err().to_string(),
            format!(
                "Unresolved positions during startup reconciliation for {client_id}: account={account_id}, instrument={instrument_id}, venue_position_id=None, venue_quantity={qty}: missing avg_px_open for position recovery",
            )
        );
        assert_eq!(node.state(), NodeState::Stopped);
    } else {
        result.unwrap();
        assert_eq!(node.state(), NodeState::Running);
    }

    assert_eq!(starts.get(), usize::from(!missing_price));

    {
        let cache = cache.borrow();

        for (index, (&client_id, qty)) in client_ids.iter().zip(quantities).enumerate() {
            let (account_id, _, state) = &clients[&client_id];
            assert!(state.mass_status_requested.load(Ordering::Relaxed));
            let positions =
                cache.positions_open(None, Some(&instrument_id), None, Some(account_id), None);

            if missing_price && index == 1 {
                assert!(positions.is_empty());
            } else {
                let [position] = positions.as_slice() else {
                    panic!("Expected one open position for {account_id}");
                };

                assert_eq!(position.quantity, Quantity::from(qty));
                assert_eq!(position.strategy_id, StrategyId::external());
                assert_eq!(cache.oms_type(&position.id), Some(OmsType::Netting));

                let [fill] = position.events.as_slice() else {
                    panic!("Expected one recovery fill for {account_id}");
                };

                assert_eq!(fill.account_id, *account_id);
                assert_eq!(fill.last_qty, Quantity::from(qty));
                assert_eq!(fill.last_px, Price::from("100.00"));
            }
        }
    }

    if !missing_price {
        node.stop().await.unwrap();
    }

    node.dispose();
}

#[rstest]
#[case::execution_start(None, false)]
#[case::execution_owned(Some(NodeRunMode::Owned), false)]
#[case::execution_hosted(Some(NodeRunMode::Hosted), false)]
#[case::data_start(None, true)]
#[case::data_owned(Some(NodeRunMode::Owned), true)]
#[case::data_hosted(Some(NodeRunMode::Hosted), true)]
#[tokio::test(start_paused = true)]
async fn test_client_connect_failure_aborts_startup(
    #[case] mode: Option<NodeRunMode>,
    #[case] data: bool,
    #[values(
        ConnectOutcome::Failure,
        ConnectOutcome::Timeout,
        ConnectOutcome::FailureAndTimeout
    )]
    outcome: ConnectOutcome,
) {
    let config = LiveNodeConfig {
        exec_engine: LiveExecutionEngineConfig {
            reconciliation: false,
            ..Default::default()
        },
        timeout_connection: match outcome {
            ConnectOutcome::Failure => Duration::from_secs(30),
            ConnectOutcome::Timeout | ConnectOutcome::FailureAndTimeout => {
                Duration::from_millis(100)
            }
        },
        timeout_disconnection: Duration::from_millis(100),
        delay_post_stop: Duration::ZERO,
        ..Default::default()
    };

    let mut node = LiveNode::build("FailedConnectNode".to_string(), Some(config)).unwrap();
    let (_, control) = TestCacheDatabaseControl::create();
    node.add_strategy(StateStrategy::new(
        StrategyId::from("CONNECT-001"),
        control.clone(),
        IndexMap::new(),
    ))
    .unwrap();

    let client_id = ClientId::from(if data {
        "LIFECYCLE-DATA"
    } else {
        "LIFECYCLE-EXEC"
    });

    let failure = LifecycleClientBehavior::ConnectFails("password=SYN-password token=SYN-token");
    let pending = LifecycleClientBehavior::ConnectPending;

    let attempts: &[_] = match outcome {
        ConnectOutcome::Failure => &[(client_id, failure)],
        ConnectOutcome::Timeout => &[(client_id, pending)],
        ConnectOutcome::FailureAndTimeout => &[
            (ClientId::from("PENDING-CLIENT"), pending),
            (client_id, failure),
            (ClientId::from("FAILED-CLIENT"), failure),
        ],
    };

    let mut states = Vec::new();

    for &(client_id, behavior) in attempts {
        let state = LifecycleClientState::default();

        if data {
            node.kernel().data_engine.borrow_mut().register_client(
                DataClientAdapter::new(
                    client_id,
                    None,
                    true,
                    true,
                    Box::new(LifecycleDataClient {
                        client_id,
                        state: state.clone(),
                        behavior,
                        stop_on_connect: None,
                    }),
                ),
                None,
            );
        } else {
            node.kernel()
                .exec_engine
                .borrow_mut()
                .register_client(Box::new(LifecycleExecutionClient {
                    client_id,
                    state: state.clone(),
                    behavior,
                }))
                .unwrap();
        }

        states.push(state);
    }

    let e = tokio::time::timeout(Duration::from_secs(2), async {
        match mode {
            None => node.start().await,
            Some(mode) => node.run_with_mode(mode).await,
        }
    })
    .await
    .expect("failed connection waited for startup readiness")
    .unwrap_err();

    assert_eq!(
        e.to_string(),
        match (data, outcome) {
            (true, ConnectOutcome::Failure) => "Failed to connect data clients: LIFECYCLE-DATA",
            (false, ConnectOutcome::Failure) =>
                "Failed to connect execution clients: LIFECYCLE-EXEC",
            (true, ConnectOutcome::Timeout) => "data-connect timeout",
            (false, ConnectOutcome::Timeout) => "exec-connect timeout",
            (true, ConnectOutcome::FailureAndTimeout) => {
                "data-connect timeout; failed clients: LIFECYCLE-DATA, FAILED-CLIENT"
            }
            (false, ConnectOutcome::FailureAndTimeout) => {
                "exec-connect timeout; failed clients: LIFECYCLE-EXEC, FAILED-CLIENT"
            }
        }
    );
    assert_eq!(e.chain().count(), 1);
    assert_eq!(node.state(), NodeState::Stopped);
    assert_eq!(control.events(), Vec::<String>::new());

    for state in states {
        assert!(state.connect_attempted.load(Ordering::Relaxed));
        assert!(state.disconnect_attempted.load(Ordering::Relaxed));
    }

    if data {
        assert!(
            node.kernel()
                .data_engine
                .borrow_mut()
                .get_client(Some(&client_id), None)
                .unwrap()
                .is_disconnected()
        );
    } else {
        assert!(
            !node
                .kernel()
                .exec_engine
                .borrow()
                .get_client(&client_id)
                .unwrap()
                .is_connected()
        );
    }
}

enum ConnectOutcome {
    Failure,
    Timeout,
    FailureAndTimeout,
}

#[tokio::test]
async fn test_run_drains_execution_events_from_cancelled_start_on_ingress_failure() {
    use nautilus_model::data::{CustomData, stubs::stub_custom_data};

    let config = LiveNodeConfig {
        delay_post_stop: Duration::ZERO,
        ..Default::default()
    };

    let mut node = LiveNodeBuilder::from_config(config)
        .unwrap()
        .with_external_ingress(Box::new(FailingIngress::default()))
        .build()
        .unwrap();
    node.kernel()
        .exec_engine
        .borrow_mut()
        .register_client(Box::new(LifecycleExecutionClient {
            client_id: ClientId::from("LIFECYCLE-EXEC"),
            state: LifecycleClientState::default(),
            behavior: LifecycleClientBehavior::ConnectPending,
        }))
        .unwrap();

    let (account_tx, account_rx) = tokio::sync::oneshot::channel();
    let account_tx = Cell::new(Some(account_tx));
    let handler = TypedHandler::from(move |_: &AccountState| {
        account_tx.take().unwrap().send(()).unwrap();
    });

    msgbus::register_account_state_endpoint(
        MessagingSwitchboard::portfolio_update_account(),
        handler,
    );

    let deferred_id = ClientOrderId::from("O-FROM-START");
    let queued_id = ClientOrderId::from("O-FROM-RUN");
    let sender = get_exec_event_sender();

    let send_order = |id| {
        let submitted = OrderSubmittedSpec::builder().client_order_id(id).build();
        sender
            .send(ExecutionEvent::Order(OrderEventAny::Submitted(submitted)))
            .unwrap();
    };

    send_order(deferred_id);
    let custom = stub_custom_data(17, 42, None, None);
    sender.send(ExecutionEvent::Data(custom.clone())).unwrap();

    let account = AccountState::new(
        AccountId::from("TEST-001"),
        AccountType::Cash,
        vec![],
        vec![],
        true,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        None,
    );

    sender.send(ExecutionEvent::Account(account)).unwrap();

    tokio::time::timeout(Duration::from_secs(2), async {
        let mut start = Box::pin(node.start());
        tokio::select! {
            result = &mut start => panic!("Startup ended before cancellation: {result:?}"),
            account = account_rx => account.unwrap(),
        }
    })
    .await
    .unwrap();

    let received = Rc::new(RefCell::new(Vec::new()));
    let custom_deliveries = Rc::new(RefCell::new(Vec::new()));
    msgbus::subscribe_any(
        switchboard::get_custom_topic(&custom.data_type).into(),
        ShareableMessageHandler::from_typed({
            let deliveries = custom_deliveries.clone();
            let received = received.clone();
            let handle = node.handle();
            move |data: &CustomData| {
                deliveries.borrow_mut().push((
                    data.clone(),
                    handle.state(),
                    received.borrow().len(),
                ));
            }
        }),
        None,
    );

    let data_handler = TypedIntoHandler::from({
        let received = received.clone();
        move |_| received.borrow_mut().push(None)
    });

    msgbus::register_data_endpoint(
        MessagingSwitchboard::data_engine_process_data(),
        data_handler,
    );

    let order_handler = TypedIntoHandler::from({
        let received = received.clone();
        move |event: OrderEventAny| received.borrow_mut().push(Some(event.client_order_id()))
    });

    msgbus::register_order_event_endpoint(
        MessagingSwitchboard::exec_engine_process(),
        order_handler,
    );

    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let data = DataEvent::Data(instrument.into());
    get_data_event_sender().send(data).unwrap();
    send_order(queued_id);

    let error = node.run().await.unwrap_err();
    assert_eq!(error.to_string(), "external ingress receiver unavailable");
    assert_eq!(node.state(), NodeState::Stopped);
    assert_eq!(
        *custom_deliveries.borrow(),
        [(custom, NodeState::Stopped, 2)]
    );
    assert_eq!(
        *received.borrow(),
        [None, Some(deferred_id), Some(queued_id)]
    );
}

#[rstest]
#[case::connection("timeout_connection", |config: &mut LiveNodeConfig, duration| config.timeout_connection = duration)]
#[case::reconciliation("timeout_reconciliation", |config: &mut LiveNodeConfig, duration| config.timeout_reconciliation = duration)]
#[case::disconnection("timeout_disconnection", |config: &mut LiveNodeConfig, duration| config.timeout_disconnection = duration)]
#[case::post_stop("delay_post_stop", |config: &mut LiveNodeConfig, duration| config.delay_post_stop = duration)]
fn test_node_build_rejects_overflowing_lifecycle_deadline(
    #[case] field: &str,
    #[case] configure: fn(&mut LiveNodeConfig, Duration),
    #[values(Duration::MAX, Duration::from_millis(u64::MAX))] duration: Duration,
) {
    let mut config = LiveNodeConfig::default();
    configure(&mut config, duration);
    let expected =
        format!("invalid LiveNodeConfig.{field}: duration exceeds the monotonic deadline range");

    let direct = LiveNode::build("InvalidDeadlineNode".to_string(), Some(config.clone()));
    assert_eq!(direct.unwrap_err().to_string(), expected);

    let builder = LiveNodeBuilder::from_config(config).unwrap();
    assert_eq!(builder.build().unwrap_err().to_string(), expected);
}

mod dst {
    use nautilus_common::live::dst::time;

    use super::*;

    #[rstest]
    #[case::manual(None)]
    #[case::hosted(Some(NodeRunMode::Hosted))]
    #[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    async fn test_stop_during_data_connect_skips_execution_connect(
        #[case] mode: Option<NodeRunMode>,
    ) {
        let config = LiveNodeConfig {
            timeout_connection: Duration::ZERO,
            timeout_disconnection: Duration::ZERO,
            delay_post_stop: Duration::ZERO,
            ..Default::default()
        };

        let mut node = LiveNode::build("CancelledStartupNode".to_string(), Some(config)).unwrap();
        let handle = node.handle();
        let exec_state = LifecycleClientState::default();

        node.kernel().data_engine.borrow_mut().register_client(
            DataClientAdapter::new(
                ClientId::from("LIFECYCLE-DATA"),
                None,
                true,
                true,
                Box::new(LifecycleDataClient {
                    client_id: ClientId::from("LIFECYCLE-DATA"),
                    state: LifecycleClientState::default(),
                    behavior: LifecycleClientBehavior::Connects,
                    stop_on_connect: Some(handle.clone()),
                }),
            ),
            None,
        );

        node.kernel()
            .exec_engine
            .borrow_mut()
            .register_client(Box::new(LifecycleExecutionClient {
                client_id: ClientId::from("LIFECYCLE-EXEC"),
                state: exec_state.clone(),
                behavior: LifecycleClientBehavior::Connects,
            }))
            .unwrap();

        time::timeout(Duration::from_secs(2), async {
            match mode {
                None => node.start().await,
                Some(mode) => node.run_with_mode(mode).await,
            }
        })
        .await
        .expect("startup did not abort")
        .unwrap();

        assert!(!exec_state.connect_attempted.load(Ordering::Relaxed));
        assert_eq!(node.state(), NodeState::Stopped);
        assert!(handle.should_stop());
    }
}

#[cfg(not(madsim))]
#[tokio::test(start_paused = true)]
async fn test_explicit_startup_stop_returns_disconnect_failure_before_draining_commands() {
    use nautilus_common::runner::get_data_cmd_sender;

    use crate::dispatch_fixtures::stub_data_command;

    let config = LiveNodeConfig {
        timeout_connection: Duration::ZERO,
        timeout_disconnection: Duration::from_secs(1),
        delay_post_stop: Duration::ZERO,
        ..Default::default()
    };

    let mut node = LiveNode::build("StartupDisconnectFailure".to_string(), Some(config)).unwrap();
    let handle = node.handle();
    let state = LifecycleClientState::default();
    node.kernel().data_engine.borrow_mut().register_client(
        DataClientAdapter::new(
            ClientId::from("LIFECYCLE-DATA"),
            None,
            true,
            true,
            Box::new(LifecycleDataClient {
                client_id: ClientId::from("LIFECYCLE-DATA"),
                state: state.clone(),
                behavior: LifecycleClientBehavior::DisconnectPending,
                stop_on_connect: Some(handle.clone()),
            }),
        ),
        None,
    );

    let commands = Rc::new(Cell::new(0));
    msgbus::register_data_command_endpoint(
        MessagingSwitchboard::data_engine_execute(),
        TypedIntoHandler::from({
            let commands = Rc::clone(&commands);
            move |_| commands.set(commands.get() + 1)
        }),
    );

    let run = node.run_with_mode(NodeRunMode::Hosted);
    tokio::pin!(run);
    assert!(futures_util::poll!(run.as_mut()).is_pending());
    assert!(state.disconnect_attempted.load(Ordering::Relaxed));
    assert_eq!(handle.state(), NodeState::ShuttingDown);
    get_data_cmd_sender().execute(stub_data_command());

    let error = run.await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "disconnect timeout while disconnecting clients; failed while awaiting engine disconnection: disconnect readiness timeout while waiting for engine disconnections"
    );
    assert_eq!(handle.state(), NodeState::Stopped);
    assert_eq!(commands.get(), 0);
}

#[cfg(all(unix, not(madsim)))]
mod signals {
    use std::{
        io::{BufRead, BufReader},
        os::unix::process::ExitStatusExt,
        process::{Command, Stdio},
        sync::mpsc::{self, Receiver, RecvTimeoutError},
        thread,
        time::Instant,
    };

    use nautilus_common::{runner::get_data_cmd_sender, testing::wait_until_async};

    use super::*;
    use crate::dispatch_fixtures::{stub_data_command, stub_data_event};

    const PHASE_ENV: &str = "NAUTILUS_LIVE_SIGNAL_TEST_PHASE";
    const READY: &str = "LiveNode signal test ready";
    const SHUTTING_DOWN: &str = "LiveNode signal test shutting down";

    #[rstest]
    #[case::interrupt_data_connect("data", "INT")]
    #[case::terminate_exec_connect("exec", "TERM")]
    #[case::terminate_exec_connect_with_closed_publisher("exec_closed_publisher", "TERM")]
    #[case::interrupt_reconciliation("reconciliation", "INT")]
    #[case::interrupt_shutdown_twice("shutdown", "INT")]
    #[case::hosted_keeps_signal_disposition("hosted", "TERM")]
    #[case::interrupt_cache_preparation("cache", "INT")]
    #[case::interrupt_pending_cache_preparation("cache_pending", "TERM")]
    #[case::interrupt_pending_cache_with_closed_publisher("cache_closed_publisher", "INT")]
    fn test_live_node_process_signals(#[case] phase: &str, #[case] signal: &str) {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "node::serial_tests::startup::signals::run_signal_test_child",
                "--ignored",
                "--nocapture",
            ])
            .env(PHASE_ENV, phase)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (send, receive) = mpsc::channel();

        let output = thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if send.send(line).is_err() {
                    break;
                }
            }
        });

        let check = (|| -> anyhow::Result<()> {
            if phase != "cache" {
                wait_for_marker(&receive, READY)?;
                send_signal(child.id(), signal)?;
            }

            if phase == "shutdown" {
                wait_for_marker(&receive, SHUTTING_DOWN)?;
                send_signal(child.id(), signal)?;
            }

            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                match receive.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                    Ok(line) => println!("{line}"),
                    Err(RecvTimeoutError::Disconnected) => break Ok(()),
                    Err(RecvTimeoutError::Timeout) => {
                        anyhow::bail!("test child did not exit after SIG{signal}")
                    }
                }
            }
        })();

        if check.is_err() {
            let _ = child.kill();
        }

        let status = child.wait().unwrap();
        output.join().unwrap();
        check.unwrap();

        if phase == "hosted" {
            assert_eq!(status.signal(), Some(15));
        } else {
            assert!(status.success(), "test child exited with {status}");
        }
    }

    fn wait_for_marker(output: &Receiver<String>, marker: &str) -> anyhow::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(5);

        loop {
            let line = output
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .map_err(|e| anyhow::anyhow!("waiting for {marker}: {e}"))?;
            println!("{line}");

            if line.ends_with(marker) {
                return Ok(());
            }
        }
    }

    #[tokio::test]
    #[ignore = "subprocess target for the process signal tests"]
    async fn run_signal_test_child() {
        let Ok(phase) = std::env::var(PHASE_ENV) else {
            return;
        };

        if phase.starts_with("cache") {
            check_cache_preparation_interrupt(phase != "cache", phase == "cache_closed_publisher")
                .await;
            return;
        }

        let config = LiveNodeConfig {
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: phase == "reconciliation",
                ..Default::default()
            },
            timeout_connection: Duration::from_secs(30),
            timeout_reconciliation: Duration::from_secs(30),
            timeout_disconnection: Duration::from_millis(250),
            delay_post_stop: if phase == "shutdown" {
                Duration::from_secs(2)
            } else {
                Duration::ZERO
            },
            ..Default::default()
        };

        let publisher_closed = phase == "exec_closed_publisher";
        let blocked_connection = phase == "data" || phase.starts_with("exec");
        let (ingress, ingress_closed) = signal_test_ingress(publisher_closed);
        let ingress_sender = ingress.sender.clone();
        let (mut node, pending, disconnected) =
            signal_test_node(&phase, config, blocked_connection.then_some(ingress));
        let handle = node.handle();

        let received_state = Rc::new(Cell::new(None));
        let commands = Rc::new(Cell::new(0));

        if blocked_connection {
            msgbus::register_data_endpoint(
                MessagingSwitchboard::data_engine_process_data(),
                TypedIntoHandler::from({
                    let handle = handle.clone();
                    let ingress_closed = Rc::clone(&ingress_closed);
                    let received_state = Rc::clone(&received_state);
                    move |_| {
                        assert!(
                            ingress_sender.is_closed(),
                            "ingress receiver must be released before dispatch"
                        );
                        assert!(
                            !ingress_closed.get(),
                            "ingress provider must stay open through dispatch"
                        );
                        received_state.set(Some(handle.state()));
                    }
                }),
            );

            msgbus::register_data_command_endpoint(
                MessagingSwitchboard::data_engine_execute(),
                TypedIntoHandler::from({
                    let commands = Rc::clone(&commands);
                    move |_| commands.set(commands.get() + 1)
                }),
            );
        }

        let mode = if phase == "hosted" {
            NodeRunMode::Hosted
        } else {
            NodeRunMode::Owned
        };

        let (result, ()) = tokio::join!(node.run_with_mode(mode), async {
            wait_until_async(
                || async {
                    if phase == "shutdown" {
                        handle.is_running()
                    } else {
                        pending.load(Ordering::Relaxed)
                    }
                },
                Duration::from_secs(3),
            )
            .await;

            if blocked_connection {
                get_data_event_sender().send(stub_data_event()).unwrap();
                get_data_cmd_sender().execute(stub_data_command());
            }

            println!("{READY}");
            if phase == "shutdown" {
                wait_until_async(
                    || async { handle.state() == NodeState::ShuttingDown },
                    Duration::from_secs(3),
                )
                .await;
                println!("{SHUTTING_DOWN}");
            }
        });

        result.unwrap();
        assert!(disconnected.load(Ordering::Relaxed));
        assert_eq!(handle.state(), NodeState::Stopped);

        if blocked_connection {
            assert!(ingress_closed.get());
            assert_eq!(received_state.get(), Some(NodeState::ShuttingDown));
            assert_eq!(commands.get(), 0);
        }
    }

    fn signal_test_node(
        phase: &str,
        config: LiveNodeConfig,
        ingress: Option<SignalTestIngress>,
    ) -> (LiveNode, Arc<AtomicBool>, Arc<AtomicBool>) {
        if phase == "reconciliation" {
            let (node, state) = live_node_with_startup_mass_status_client(
                "StartupSignalNode",
                config,
                StartupMassStatusBehavior::Pending,
            );

            return (
                node,
                state.mass_status_requested,
                state.disconnect_attempted,
            );
        }

        let mut builder = LiveNodeBuilder::from_config(config)
            .unwrap()
            .with_name("StartupSignalNode");

        if let Some(ingress) = ingress {
            builder = builder.with_external_ingress(Box::new(ingress));
        }

        let node = builder.build().unwrap();
        let state = LifecycleClientState::default();

        if phase.starts_with("exec") {
            node.kernel()
                .exec_engine
                .borrow_mut()
                .register_client(Box::new(LifecycleExecutionClient {
                    client_id: ClientId::from("LIFECYCLE-EXEC"),
                    state: state.clone(),
                    behavior: LifecycleClientBehavior::ConnectPending,
                }))
                .unwrap();
        } else {
            node.kernel().data_engine.borrow_mut().register_client(
                DataClientAdapter::new(
                    ClientId::from("LIFECYCLE-DATA"),
                    None,
                    true,
                    true,
                    Box::new(LifecycleDataClient {
                        client_id: ClientId::from("LIFECYCLE-DATA"),
                        state: state.clone(),
                        behavior: if phase == "shutdown" {
                            LifecycleClientBehavior::Connects
                        } else {
                            LifecycleClientBehavior::ConnectPending
                        },
                        stop_on_connect: None,
                    }),
                ),
                None,
            );
        }

        (node, state.connect_attempted, state.disconnect_attempted)
    }

    async fn check_cache_preparation_interrupt(pending: bool, publisher_closed: bool) {
        let (ingress, closed) = signal_test_ingress(publisher_closed);

        let config = LiveNodeConfig {
            delay_post_stop: Duration::ZERO,
            ..Default::default()
        };

        let mut node = LiveNodeBuilder::from_config(config)
            .unwrap()
            .with_cache_database_factory(Box::new(InterruptingCacheFactory { pending }))
            .with_external_ingress(Box::new(ingress))
            .build()
            .unwrap();

        node.run().await.unwrap();

        assert_eq!(node.state(), NodeState::Stopped);
        assert!(!node.has_runner());
        assert!(closed.get());
        let error = node.run().await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "Runner already consumed - run() called twice",
        );

        if pending {
            assert_eq!(node.kernel().ts_started(), None);
        }
    }

    #[derive(Debug)]
    struct InterruptingCacheFactory {
        pending: bool,
    }

    #[async_trait]
    impl CacheDatabaseFactory for InterruptingCacheFactory {
        async fn create(
            &self,
            _trader_id: TraderId,
            _instance_id: UUID4,
            _config: CacheConfig,
        ) -> anyhow::Result<Box<dyn CacheDatabaseAdapter>> {
            if self.pending {
                println!("{READY}");
                return std::future::pending().await;
            }

            send_signal(std::process::id(), "INT")?;
            let (database, _) = TestCacheDatabaseControl::create();
            Ok(Box::new(database))
        }
    }

    fn signal_test_ingress(publisher_closed: bool) -> (SignalTestIngress, Rc<Cell<bool>>) {
        let closed = Rc::new(Cell::new(false));
        let (sender, receiver) = tokio::sync::mpsc::channel(1);
        sender.try_send(BusMessage::new_close()).unwrap();

        let ingress = SignalTestIngress {
            sender,
            receiver: Some(receiver),
            closed: Rc::clone(&closed),
            publisher_closed,
        };

        (ingress, closed)
    }

    struct SignalTestIngress {
        sender: tokio::sync::mpsc::Sender<BusMessage>,
        receiver: Option<tokio::sync::mpsc::Receiver<BusMessage>>,
        closed: Rc<Cell<bool>>,
        publisher_closed: bool,
    }

    impl MessageBusExternalIngress for SignalTestIngress {
        fn is_closed(&self) -> bool {
            self.publisher_closed || self.closed.get()
        }

        fn take_receiver(&mut self) -> anyhow::Result<tokio::sync::mpsc::Receiver<BusMessage>> {
            self.receiver
                .take()
                .ok_or_else(|| anyhow::anyhow!("test ingress receiver already taken"))
        }

        fn close(&mut self) {
            assert!(
                self.sender.is_closed(),
                "ingress receiver must be released before close"
            );
            self.closed.set(true);
        }
    }

    fn send_signal(pid: u32, signal: &str) -> anyhow::Result<()> {
        let status = Command::new("kill")
            .args(["-s", signal, &pid.to_string()])
            .status()?;
        anyhow::ensure!(
            status.success(),
            "failed to send SIG{signal} to the test child"
        );
        Ok(())
    }
}

#[derive(Debug)]
pub(super) struct StartupSocketActor {
    core: DataActorCore,
    received: Rc<RefCell<Vec<SocketStateChanged>>>,
}

impl StartupSocketActor {
    pub(super) fn new(received: Rc<RefCell<Vec<SocketStateChanged>>>) -> Self {
        Self {
            core: DataActorCore::new(DataActorConfig {
                actor_id: Some(ActorId::from("SOCKET-STARTUP-ACTOR")),
                ..Default::default()
            }),
            received,
        }
    }
}

impl DataActor for StartupSocketActor {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_socket_state(None, None, None);
        Ok(())
    }

    fn on_socket_state(&mut self, event: &SocketStateChanged) -> anyhow::Result<()> {
        self.received.borrow_mut().push(event.clone());
        Ok(())
    }
}

nautilus_actor!(StartupSocketActor);

#[rstest]
#[tokio::test]
async fn test_startup_passes_configured_reconciliation_instruments() {
    let (release, gate) = tokio::sync::oneshot::channel();

    let scope = [
        InstrumentId::from("ETH-PERP.VENUE"),
        InstrumentId::from("BTC-PERP.VENUE"),
    ];

    let mut config = LiveNodeConfig::default();
    config.exec_engine.reconciliation_instrument_ids =
        Some(scope.iter().map(ToString::to_string).collect());
    let (mut node, trace) = startup_node_with_gated_client(config, gate);
    release.send(()).unwrap();
    node.start().await.unwrap();

    assert_eq!(
        *trace.borrow(),
        ["ETH-PERP.VENUE", "BTC-PERP.VENUE", "query"]
    );
    node.stop().await.unwrap();
    node.dispose();
}

#[rstest]
#[case::standalone(None)]
#[case::hosted(Some(NodeRunMode::Hosted))]
#[case::owned(Some(NodeRunMode::Owned))]
#[tokio::test]
async fn test_startup_execution_order_before_mass_status(#[case] mode: Option<NodeRunMode>) {
    let (release, gate) = tokio::sync::oneshot::channel();
    let (mut node, trace) = startup_execution_node(LiveNodeConfig::default(), gate);
    let handle = node.handle();

    let start = async {
        match mode {
            Some(mode) => node.run_with_mode(mode).await,
            None => node.start().await,
        }
    };

    let drive = async {
        release.send(()).unwrap();

        if mode.is_some() {
            while !handle.is_running() {
                tokio::task::yield_now().await;
            }

            handle.stop();
        }
    };

    let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(biased; start, drive)
    })
    .await
    .unwrap();

    result.unwrap();
    assert_eq!(
        *trace.borrow(),
        [
            "Submitted O-001",
            "report",
            "Accepted O-017",
            "Accepted O-023",
            "query"
        ]
    );

    if mode.is_none() {
        node.stop().await.unwrap();
    }

    node.dispose();
}

#[tokio::test]
async fn test_integrated_startup_drop_closes_receivers() {
    let (_release, gate) = tokio::sync::oneshot::channel();
    let (mut node, trace) = startup_execution_node(LiveNodeConfig::default(), gate);
    let handle = node.handle();
    let sender = get_exec_event_sender();
    let mut run = Box::pin(node.run_with_mode(NodeRunMode::Hosted));
    assert!(futures_util::poll!(&mut run).is_pending());
    assert_eq!(handle.state(), NodeState::Starting);
    assert!(!sender.is_closed());
    drop(run);

    assert!(sender.is_closed());
    assert!(trace.borrow().is_empty());
    let error = node.run_with_mode(NodeRunMode::Hosted).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "Runner already consumed - run() called twice"
    );
    node.dispose();
}

#[rstest]
#[case::retry(false)]
#[case::stop_requested(true)]
#[tokio::test]
async fn test_hosted_run_after_cache_preparation_drop(#[case] stop_requested: bool) {
    let config = LiveNodeConfig {
        delay_post_stop: Duration::ZERO,
        ..Default::default()
    };

    let mut node = LiveNodeBuilder::from_config(config)
        .unwrap()
        .with_cache_database_factory(Box::new(RetryCacheFactory::default()))
        .build()
        .unwrap();
    let handle = node.handle();
    let mut run = Box::pin(node.run_with_mode(NodeRunMode::Hosted));
    assert!(futures_util::poll!(&mut run).is_pending());
    assert_eq!(handle.state(), NodeState::Idle);

    if stop_requested {
        handle.stop();
    }

    drop(run);

    assert!(node.has_pending_cache_database());
    assert_eq!(node.has_runner(), !stop_requested);

    if stop_requested {
        let error = node.run_with_mode(NodeRunMode::Hosted).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "Runner already consumed - run() called twice",
        );
        assert!(node.has_pending_cache_database());
        assert_eq!(node.state(), NodeState::Idle);
    } else {
        run_until_started(&mut node, NodeRunMode::Hosted).await;
        assert!(!node.has_pending_cache_database());
        assert_eq!(node.state(), NodeState::Stopped);
    }

    node.dispose();
}

#[derive(Debug, Default)]
struct RetryCacheFactory {
    attempted: AtomicBool,
}

#[async_trait]
impl CacheDatabaseFactory for RetryCacheFactory {
    async fn create(
        &self,
        _: TraderId,
        _: UUID4,
        _: CacheConfig,
    ) -> anyhow::Result<Box<dyn CacheDatabaseAdapter>> {
        if !self.attempted.swap(true, Ordering::Relaxed) {
            return std::future::pending().await;
        }

        let (database, _) = TestCacheDatabaseControl::create();
        Ok(Box::new(database))
    }
}

#[rstest]
#[tokio::test]
async fn test_standalone_startup_defers_timers_and_commands(
    #[values(false, true)] fail_reconciliation: bool,
) {
    let (release, gate) = tokio::sync::oneshot::channel();
    let mut config = LiveNodeConfig::default();
    if fail_reconciliation {
        config.timeout_reconciliation = Duration::ZERO;
    }

    let (mut node, _) = startup_execution_node(config, gate);

    let observed = Rc::new(RefCell::new(Vec::new()));
    let timers = observed.clone();
    let engine = node.kernel().exec_engine.clone();
    nautilus_common::runner::get_time_event_sender().send(TimeEventMessage::new(
        TimeEvent::new("connect".into(), UUID4::new(), 17.into(), 23.into()),
        TimeEventCallback::RustLocal(Rc::new(move |_| {
            let _engine = engine.borrow();
            timers.borrow_mut().push("timer");
        })),
    ));

    let commands = observed.clone();
    msgbus::register_trading_command_endpoint(
        MessagingSwitchboard::exec_engine_execute(),
        TypedIntoHandler::from(move |_: TradingCommand| commands.borrow_mut().push("command")),
    );
    nautilus_common::runner::get_trading_cmd_sender().execute(stub_trading_command_message());

    let result = {
        let mut start = Box::pin(node.start());
        assert!(futures_util::poll!(&mut start).is_pending());
        assert!(observed.borrow().is_empty());
        release.send(()).unwrap();
        start.await
    };

    assert!(observed.borrow().is_empty());

    if fail_reconciliation {
        assert_eq!(
            result.unwrap_err().to_string(),
            "Startup reconciliation timeout reached"
        );
    } else {
        result.unwrap();
        assert_eq!(
            node.stop().await.unwrap_err().to_string(),
            "Trading commands remain at the shutdown deadline"
        );
        assert_eq!(*observed.borrow(), ["timer", "command"]);
    }

    node.dispose();
}

#[tokio::test]
async fn test_standalone_startup_defers_custom_data_until_stop() {
    use nautilus_model::data::{CustomData, stubs::stub_custom_data};

    let (release, gate) = tokio::sync::oneshot::channel();
    let (mut node, _) = startup_execution_node(LiveNodeConfig::default(), gate);
    let engine = node.kernel().exec_engine.clone();
    let data = stub_custom_data(17, 42, None, None);
    let received = Rc::new(Cell::new(0));
    let observed = received.clone();
    msgbus::subscribe_any(
        msgbus::switchboard::get_custom_topic(&data.data_type).into(),
        ShareableMessageHandler::from_typed(move |_: &CustomData| {
            let _engine = engine.borrow();
            observed.set(observed.get() + 1);
        }),
        None,
    );

    {
        let mut start = Box::pin(node.start());
        assert!(futures_util::poll!(&mut start).is_pending());
        get_exec_event_sender()
            .send(ExecutionEvent::Data(data))
            .unwrap();
        assert!(futures_util::poll!(&mut start).is_pending());
        assert_eq!(received.get(), 0);
        release.send(()).unwrap();
        start.await.unwrap();
    }

    assert_eq!(received.get(), 0);
    node.stop().await.unwrap();
    assert_eq!(received.get(), 1);
    node.dispose();
}

#[tokio::test]
async fn test_run_after_cancelled_start_preserves_custom_data_order() {
    use nautilus_model::data::{CustomData, stubs::stub_custom_data};

    let (release, gate) = tokio::sync::oneshot::channel();
    let (mut node, _) = startup_execution_node(LiveNodeConfig::default(), gate);
    let first = stub_custom_data(17, 42, None, None);
    let second = stub_custom_data(18, 43, None, None);
    let (handler, received) =
        nautilus_common::msgbus::stubs::get_any_saving_handler::<CustomData>(None);
    msgbus::subscribe_any(
        msgbus::switchboard::get_custom_topic(&first.data_type).into(),
        handler,
        None,
    );

    let mut start = Box::pin(node.start());
    assert!(futures_util::poll!(&mut start).is_pending());
    let sender = get_exec_event_sender();
    sender.send(ExecutionEvent::Data(first.clone())).unwrap();
    assert!(futures_util::poll!(&mut start).is_pending());
    drop(start);
    assert!(received.get_messages().is_empty());

    sender.send(ExecutionEvent::Data(second.clone())).unwrap();
    release.send(()).unwrap();
    run_until_started(&mut node, NodeRunMode::Hosted).await;
    assert_eq!(received.get_messages(), [first, second]);
    node.dispose();
}

#[cfg(not(madsim))]
#[tokio::test(start_paused = true)]
async fn test_standalone_startup_retry_applies_fill_after_queued_instrument() {
    let (release, gate) = tokio::sync::oneshot::channel();

    let config = LiveNodeConfig {
        timeout_connection: Duration::from_secs(1),
        exec_engine: LiveExecutionEngineConfig {
            reconciliation: false,
            ..Default::default()
        },
        ..Default::default()
    };

    let (mut node, _) = startup_node_with_gated_client(config, gate);
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let client_order_id = ClientOrderId::from("O-RECENT-FILL");
    let venue_order_id = VenueOrderId::from("V-RECENT-FILL");
    add_accepted_test_order(
        &node,
        client_order_id,
        venue_order_id,
        ClientId::from("TEST-RECENT-FILL"),
    );

    let fill = reconciliation_fill_report(
        client_order_id,
        venue_order_id,
        TradeId::from("T-RECENT-FILL"),
        Price::from("100.0"),
        Money::zero(instrument.quote_currency()),
        UnixNanos::default(),
    );

    let mut start = Box::pin(node.start());
    assert!(futures_util::poll!(&mut start).is_pending());
    get_data_event_sender()
        .send(DataEvent::Data(instrument.into()))
        .unwrap();
    get_exec_event_sender()
        .send(ExecutionEvent::Report(ExecutionReport::Fill(Box::new(
            fill.clone(),
        ))))
        .unwrap();
    let error = start.await.unwrap_err();
    assert!(error.to_string().contains("exec-connect"), "{error}");
    assert_eq!(node.state(), NodeState::Stopped);
    assert!(
        node.kernel()
            .cache
            .borrow()
            .instrument(&fill.instrument_id)
            .is_none()
    );

    release.send(()).unwrap();
    node.start().await.unwrap();

    {
        let cache = node.kernel().cache.borrow();
        let order = cache.order(&client_order_id).unwrap();
        assert_eq!(order.filled_qty(), fill.last_qty);
        assert_eq!(order.trade_ids(), vec![&fill.trade_id]);
    }

    node.stop().await.unwrap();
    node.dispose();
}

#[tokio::test]
async fn test_standalone_startup_retry_discards_cancelled_socket_change() {
    let (release, gate) = tokio::sync::oneshot::channel();
    let (mut node, _) = startup_execution_node(LiveNodeConfig::default(), gate);
    let received = Rc::new(RefCell::new(Vec::new()));
    node.add_actor(StartupSocketActor::new(received.clone()))
        .unwrap();
    get_system_event_sender()
        .send(SystemEvent::SocketState(SocketStateChange::new(
            ClientId::from("TEST"),
            Some(Venue::from("VENUE")),
            Ustr::from("execution"),
            SocketState::Connected,
        )))
        .unwrap();
    let mut start = Box::pin(node.start());
    assert!(futures_util::poll!(&mut start).is_pending());
    drop(start);
    release.send(()).unwrap();
    node.start().await.unwrap();
    assert_eq!(node.state(), NodeState::Running);
    assert!(received.borrow().is_empty());
    node.stop().await.unwrap();
    node.dispose();
}

#[rstest]
#[tokio::test]
async fn test_standalone_startup_stop_publishes_disconnect(
    #[values(false, true)] during_exec_connect: bool,
) {
    let (release, gate) = tokio::sync::oneshot::channel();
    let (mut node, _) = startup_execution_node(LiveNodeConfig::default(), gate);
    let handle = node.handle();
    let states = Rc::new(RefCell::new(Vec::new()));
    let observed = states.clone();
    let client_id = ClientId::from("TEST");
    msgbus::subscribe_any(
        MessagingSwitchboard::socket_state_changed_pattern(Some(client_id), Some("execution")),
        ShareableMessageHandler::from_typed(move |change: &SocketStateChanged| {
            observed.borrow_mut().push(change.state);

            if change.state == SocketState::Connected {
                handle.stop();
            }
        }),
        None,
    );

    let mut start = Box::pin(node.start());

    if during_exec_connect {
        assert!(futures_util::poll!(&mut start).is_pending());
    }

    get_system_event_sender()
        .send(SystemEvent::SocketState(SocketStateChange::new(
            client_id,
            Some(Venue::from("VENUE")),
            Ustr::from("execution"),
            SocketState::Connected,
        )))
        .unwrap();
    release.send(()).unwrap();
    start.await.unwrap();

    if during_exec_connect {
        assert_eq!(node.state(), NodeState::Running);
        assert!(states.borrow().is_empty());
        node.stop().await.unwrap();
    }

    assert_eq!(node.state(), NodeState::Stopped);
    assert_eq!(
        *states.borrow(),
        [SocketState::Connected, SocketState::Disconnected]
    );
    node.dispose();
}
