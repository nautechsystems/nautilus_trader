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

//! Phase 2 full-`LiveNode` smoke tests for the Betfair execution adapter.
//!
//! Boots a real `LiveNode` via the builder, registers a real `BetfairExecutionClient`
//! (built by a test `ExecutionClientFactory` pointed at the in-process mock venue), runs the
//! node, drives a single order lifecycle through the real run loop, and asserts the node
//! processes it and stops clean.
//!
//! These complement the deterministic seam harness in `live.rs`. The seam harness exercises the
//! routing fork in isolation on a `VirtualClock` with manual pumping; this exercises the same fork
//! wrapped in the `ExecutionManager` bookkeeping that `LiveNode::run` adds (fill-dedup,
//! post-dispatch close handling), at the cost of a wall-clock run loop. The factory injects the
//! mock URLs because `BetfairExecutionClientConfig` has no HTTP base-URL override; everything else (the
//! client, the engines, the run loop, the routing fork) is the production code path.
//!
//! Run with nextest for per-process logging isolation:
//!
//! ```bash
//! cargo nextest run -p nautilus-betfair --test integration node::
//! ```

use std::{
    cell::RefCell,
    fmt::Debug,
    net::SocketAddr,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use nautilus_betfair::{
    common::consts::{
        BETFAIR, BETFAIR_VENUE, METHOD_CANCEL_ORDERS, METHOD_GET_ACCOUNT_FUNDS,
        METHOD_LIST_CURRENT_ORDERS, METHOD_PLACE_ORDERS,
    },
    config::BetfairExecutionClientConfig,
    execution::BetfairExecutionClient,
};
use nautilus_common::{
    actor::DataActor,
    cache::CacheView,
    clients::ExecutionClient,
    clock::Clock,
    enums::Environment,
    factories::{ClientConfig, ExecutionClientFactory},
    testing::wait_until_async,
};
use nautilus_live::{
    ExecutionClientCore,
    builder::LiveNodeBuilder,
    config::{LiveExecutionEngineConfig, LiveNodeConfig},
    node::{LiveNode, NodeRunMode, NodeState},
};
use nautilus_model::{
    enums::{AccountType, OmsType, OrderSide, OrderStatus, OrderType, PositionSide, TimeInForce},
    events::{OrderAccepted, OrderCanceled, OrderFillVoided, OrderFilled, OrderRejected},
    identifiers::{
        AccountId, ClientId, ClientOrderId, InstrumentId, StrategyId, TradeId, TraderId,
        VenueOrderId,
    },
    instruments::{Instrument, InstrumentAny, stubs::betting},
    orders::{Order, OrderTestBuilder},
    types::{Currency, Price, Quantity},
};
use nautilus_trading::{
    nautilus_strategy,
    strategy::{Strategy, StrategyConfig, StrategyCore},
};
use rstest::rstest;
use rust_decimal::Decimal;
use serde_json::Value;
use tokio::{io::AsyncWriteExt, net::TcpListener};

use crate::common::{
    MockResponseGate, MockState, accept_and_activate_with_order_image, create_test_http_client,
    load_fixture, load_json_fixture, plain_stream_config, start_mock_http, start_mock_stream,
    test_credential, wait_for_mock_state,
};

const TRADER_ID: &str = "TESTER-001";
const ACCOUNT_ID: &str = "BETFAIR-001";
const STRATEGY_ID: &str = "S-001";
const CLIENT_ORDER_ID: &str = "O-1";
const DEADLINE: Duration = Duration::from_secs(5);
const RUN_TIMEOUT: Duration = Duration::from_secs(10);

// Builds the real `BetfairExecutionClient` against the in-process mock by injecting the mock HTTP
// and stream endpoints. Mirrors `BetfairExecutionClientFactory::create`; only the transport URLs
// differ, since `BetfairExecutionClientConfig` has no HTTP base-URL override to point at the mock.
#[derive(Debug)]
struct MockBetfairExecutionClientFactory {
    account_id: AccountId,
    http_addr: SocketAddr,
    stream_port: u16,
}

impl ExecutionClientFactory for MockBetfairExecutionClientFactory {
    fn create(
        &self,
        trader_id: TraderId,
        name: &str,
        _config: &dyn ClientConfig,
        cache: CacheView,
        _clock: Rc<RefCell<dyn Clock>>,
    ) -> anyhow::Result<Box<dyn ExecutionClient>> {
        let core = ExecutionClientCore::new(
            trader_id,
            ClientId::from(name),
            *BETFAIR_VENUE,
            OmsType::Netting,
            self.account_id,
            AccountType::Betting,
            None,
            cache,
        );
        let client = BetfairExecutionClient::new(
            core,
            create_test_http_client(self.http_addr),
            test_credential(),
            plain_stream_config(self.stream_port),
            BetfairExecutionClientConfig::default(),
            Currency::GBP(),
        )
        .unwrap();
        Ok(Box::new(client))
    }

    fn name(&self) -> &'static str {
        BETFAIR
    }

    fn config_type(&self) -> &'static str {
        stringify!(MockBetfairExecutionClientConfig)
    }
}

#[derive(Debug)]
struct MockBetfairExecutionClientConfig;

impl ClientConfig for MockBetfairExecutionClientConfig {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

// Bundles the order-lifecycle flags a test observes. The strategy flips these from its order-event
// hooks; the node-driver task (which cannot hold the `!Send` cache) polls them for a deterministic
// stop signal.
#[derive(Clone, Debug, Default)]
struct LifecycleProbe {
    accepted: Arc<AtomicBool>,
    rejected: Arc<AtomicBool>,
    canceled: Arc<AtomicBool>,
    filled: Arc<AtomicBool>,
    fill_voided: Arc<AtomicBool>,
}

// Submits one passive limit order on start, records each terminal order event via the probe, and
// optionally cancels the order once accepted to exercise the cancel-command path.
#[derive(Debug)]
struct SubmitLimitOnStart {
    core: StrategyCore,
    instrument_id: InstrumentId,
    client_id: ClientId,
    cancel_on_accept: bool,
    probe: LifecycleProbe,
}

impl SubmitLimitOnStart {
    fn new(
        instrument_id: InstrumentId,
        client_id: ClientId,
        cancel_on_accept: bool,
        probe: LifecycleProbe,
    ) -> Self {
        Self {
            core: StrategyCore::new(StrategyConfig {
                strategy_id: Some(StrategyId::from(STRATEGY_ID)),
                ..Default::default()
            }),
            instrument_id,
            client_id,
            cancel_on_accept,
            probe,
        }
    }
}

impl DataActor for SubmitLimitOnStart {
    fn on_start(&mut self) -> anyhow::Result<()> {
        let order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(TraderId::from(TRADER_ID))
            .strategy_id(StrategyId::from(STRATEGY_ID))
            .instrument_id(self.instrument_id)
            .client_order_id(ClientOrderId::from(CLIENT_ORDER_ID))
            .side(OrderSide::Buy)
            .price(Price::from("3.0"))
            .quantity(Quantity::from("10.0"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        let client_id = self.client_id;
        self.submit_order(order, None, Some(client_id), None)?;
        Ok(())
    }
}

nautilus_strategy!(SubmitLimitOnStart, {
    fn on_order_canceled(&mut self, _event: &OrderCanceled) {
        self.probe.canceled.store(true, Ordering::Relaxed);
    }

    fn on_order_filled(&mut self, _event: &OrderFilled) {
        self.probe.filled.store(true, Ordering::Relaxed);
    }

    fn on_order_fill_voided(&mut self, _event: &OrderFillVoided) {
        self.probe.fill_voided.store(true, Ordering::Relaxed);
    }

    fn on_order_accepted(&mut self, event: OrderAccepted) {
        self.probe.accepted.store(true, Ordering::Relaxed);

        // Originate a cancelOrders request from our side; the venue confirms via OCM (no direct ack).
        if self.cancel_on_accept {
            let client_id = self.client_id;
            self.cancel_order(event.client_order_id, Some(client_id), None)
                .expect("cancel_order failed");
        }
    }

    fn on_order_rejected(&mut self, _event: OrderRejected) {
        self.probe.rejected.store(true, Ordering::Relaxed);
    }
});

struct CheckExposureOnStart {
    core: StrategyCore,
    check_exposure: Rc<dyn Fn()>,
}

impl Debug for CheckExposureOnStart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(stringify!(CheckExposureOnStart))
    }
}

impl DataActor for CheckExposureOnStart {
    fn on_start(&mut self) -> anyhow::Result<()> {
        (self.check_exposure)();
        Ok(())
    }
}

nautilus_strategy!(CheckExposureOnStart);

// Accepts and authenticates the mock order stream, then writes OCM frames on demand. Mirrors the
// seam harness `StreamFeeder`; kept local so the node target stays independent of the harness.
struct StreamFeeder {
    tx: tokio::sync::mpsc::UnboundedSender<String>,
}

impl StreamFeeder {
    fn spawn(listener: TcpListener) -> Self {
        Self::spawn_with_order_image(listener, None)
    }

    fn spawn_with_order_image(listener: TcpListener, order_image: Option<Value>) -> Self {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();

        tokio::spawn(async move {
            let (_reader, mut write_half) =
                accept_and_activate_with_order_image(&listener, order_image).await;

            while let Some(frame) = rx.recv().await {
                write_half
                    .write_all(format!("{}\r\n", frame.trim()).as_bytes())
                    .await
                    .unwrap();
            }
        });
        Self { tx }
    }

    fn feed(&self, fixture_rel_path: &str) {
        self.feed_frame(load_json_fixture(fixture_rel_path));
    }

    fn feed_frame(&self, mut frame: Value) {
        frame["id"] = 2.into();
        self.tx.send(frame.to_string()).unwrap();
    }
}

fn build_node(
    name: &str,
    http_addr: SocketAddr,
    stream_port: u16,
    reconciliation: bool,
    reconciliation_lookback_mins: Option<u32>,
) -> LiveNode {
    let trader_id = TraderId::from(TRADER_ID);
    let config = LiveNodeConfig {
        environment: Environment::Live,
        trader_id,
        exec_engine: LiveExecutionEngineConfig {
            reconciliation,
            reconciliation_lookback_mins,
            ..Default::default()
        },
        delay_post_stop: Duration::from_millis(50),
        ..Default::default()
    };

    let factory = MockBetfairExecutionClientFactory {
        account_id: AccountId::from(ACCOUNT_ID),
        http_addr,
        stream_port,
    };

    let node = LiveNodeBuilder::from_config(config)
        .unwrap()
        .with_name(name)
        .add_exec_client(
            None,
            Box::new(factory),
            Box::new(MockBetfairExecutionClientConfig),
        )
        .unwrap()
        .build()
        .unwrap();

    node.kernel()
        .cache
        .borrow_mut()
        .add_instrument(InstrumentAny::Betting(betting()))
        .unwrap();

    node
}

// Forces the mock to reject placeOrders with the venue error fixture, so a submitted order routes to
// `Rejected` from the HTTP response without an OCM frame.
fn reject_place_orders(mock_state: &MockState) {
    let fixture = load_fixture("rest/betting_place_order_error.json");
    let value: serde_json::Value = serde_json::from_str(&fixture).unwrap();
    mock_state
        .betting_overrides
        .lock()
        .insert(METHOD_PLACE_ORDERS.to_string(), value["result"].clone());
}

// Whether the mock venue has recorded a cancelOrders request yet.
fn cancel_orders_seen(mock_state: &MockState) -> bool {
    mock_state
        .betting_methods
        .lock()
        .iter()
        .any(|method| method == METHOD_CANCEL_ORDERS)
}

#[rstest]
#[tokio::test]
async fn node_boots_connects_and_stops_clean() {
    let (addr, mock_state) = start_mock_http().await;
    let (stream_port, listener) = start_mock_stream().await;
    let _feeder = StreamFeeder::spawn(listener);

    let mut node = build_node("BetfairNodeSmoke", addr, stream_port, false, None);
    let handle = node.handle();

    let stop_handle = handle.clone();
    tokio::spawn(async move {
        wait_until_async(|| async { stop_handle.is_running() }, DEADLINE).await;
        stop_handle.stop();
    });

    let result = tokio::time::timeout(RUN_TIMEOUT, node.run()).await;

    assert!(result.is_ok(), "node.run() did not complete within timeout");
    assert!(result.unwrap().is_ok(), "node.run() returned an error");
    assert_eq!(handle.state(), NodeState::Stopped);
    assert!(
        mock_state.login_count.load(Ordering::Relaxed) > 0,
        "client did not log in to the venue (connect did not run)"
    );
}

#[rstest]
#[case::matching((4, 4), "2021-04-01T00:21:33.000Z", &["228302937743-4.00"], false, None)]
#[case::advanced((8, 8), "2021-04-01T00:21:34.000Z", &["228302937743-4.00", "228302937743-8.00"], false, None)]
#[case::overlapping((6, 6), "2021-04-01T00:21:33.000Z", &["228302937743-4.00", "228302937743-6.00"], true, None)]
#[case::overlapping_advanced((8, 8), "2021-04-01T00:21:34.000Z", &["228302937743-4.00", "228302937743-6.00", "228302937743-8.00"], true, None)]
#[case::overlapping_stale((5, 6), "2021-04-01T00:21:33.000Z", &["228302937743-4.00", "228302937743-6.00"], true, None)]
#[case::overlapping_bounded((6, 6), "2021-04-01T00:21:33.000Z", &["228302937743-4.00", "228302937743-6.00"], true, Some(1))]
#[tokio::test]
async fn startup_reconciles_partially_matched_external_bet(
    #[case] matched_quantities: (u64, u64),
    #[case] matched_date: &str,
    #[case] trade_ids: &[&str],
    #[case] stream_overlaps_rest: bool,
    #[case] reconciliation_lookback_mins: Option<u32>,
    #[values(NodeRunMode::Hosted, NodeRunMode::Owned)] mode: NodeRunMode,
    #[values(true, false)] has_customer_order_ref: bool,
) {
    let (rest_matched, expected_matched) = matched_quantities;
    let (addr, mock_state) = start_mock_http().await;
    let (stream_port, listener) = start_mock_stream().await;
    let mut image = load_json_fixture("stream/ocm_harness_partial_fill.json");
    let mut snapshot =
        load_json_fixture("rest/list_current_orders_harness_open.json")["result"].clone();
    let bet = &mut snapshot["currentOrders"][0];
    bet["sizeMatched"] = rest_matched.into();
    bet["sizeRemaining"] = (10 - rest_matched).into();
    bet["averagePriceMatched"] = 3.into();
    bet["matchedDate"] = matched_date.into();

    if !has_customer_order_ref {
        image["oc"][0]["orc"][0]["uo"][0]
            .as_object_mut()
            .unwrap()
            .remove("rfo");
        bet.as_object_mut().unwrap().remove("customerOrderRef");
    }

    mock_state
        .betting_overrides
        .lock()
        .insert(METHOD_LIST_CURRENT_ORDERS.to_string(), snapshot);
    let feeder = StreamFeeder::spawn_with_order_image(listener, Some(image));
    let mut node = build_node(
        "BetfairNodeStartupReconciliation",
        addr,
        stream_port,
        true,
        reconciliation_lookback_mins,
    );
    let handle = node.handle();
    let cache = node.kernel().cache.clone();
    let trade_ids: Vec<_> = trade_ids.iter().copied().map(TradeId::from).collect();

    let client_order_id = if has_customer_order_ref {
        CLIENT_ORDER_ID
    } else {
        "228302937743"
    };

    let assert_exposure: Rc<dyn Fn()> = Rc::new(move || {
        let cache = cache.borrow();
        let orders = cache.orders(None, None, None, None, None);

        let [order] = orders.as_slice() else {
            panic!("expected one external order, found {}", orders.len());
        };

        assert_eq!(
            order.client_order_id(),
            ClientOrderId::from(client_order_id)
        );
        assert_eq!(
            order.venue_order_id(),
            Some(VenueOrderId::from("228302937743"))
        );
        assert_eq!(order.order_type(), OrderType::Limit);
        assert_eq!(order.order_side(), OrderSide::Sell);
        assert_eq!(order.price(), Some(Price::from("3.0")));
        assert_eq!(order.quantity(), Quantity::from(10));
        assert_eq!(order.status(), OrderStatus::PartiallyFilled);
        assert_eq!(order.filled_qty(), Quantity::from(expected_matched));
        assert_eq!(order.leaves_qty(), Quantity::from(10 - expected_matched));
        assert_eq!(order.trade_ids(), trade_ids.iter().collect::<Vec<_>>());

        let positions = cache.positions_open(None, None, None, None, None);

        let [position] = positions.as_slice() else {
            panic!("expected one open position, found {}", positions.len());
        };

        assert_eq!(order.position_id(), Some(position.id));
        assert_eq!(position.side, PositionSide::Short);
        assert_eq!(position.quantity, Quantity::from(expected_matched));
        assert_eq!(position.trade_ids, trade_ids.iter().copied().collect());
    });

    node.add_strategy(CheckExposureOnStart {
        core: StrategyCore::new(StrategyConfig {
            strategy_id: Some(StrategyId::from(STRATEGY_ID)),
            ..Default::default()
        }),
        check_exposure: Rc::clone(&assert_exposure),
    })
    .unwrap();

    let orders_gate = stream_overlaps_rest.then(|| {
        let gate = MockResponseGate {
            method: METHOD_LIST_CURRENT_ORDERS.to_string(),
            waiters: Arc::default(),
            semaphore: Arc::new(tokio::sync::Semaphore::new(0)),
        };

        *mock_state.betting_response_gate.lock() = Some(gate.clone());
        gate
    });

    let driver = async {
        if let Some(gate) = orders_gate {
            wait_for_mock_state(&mock_state, "startup order snapshot request", |_| {
                gate.waiters.load(Ordering::Relaxed) == 1
            })
            .await;

            let account_gate = MockResponseGate {
                method: METHOD_GET_ACCOUNT_FUNDS.to_string(),
                waiters: Arc::default(),
                semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
            };

            *mock_state.accounts_response_gate.lock() = Some(account_gate.clone());

            let mut followup = load_json_fixture("stream/ocm_harness_fill_six.json");
            if !has_customer_order_ref {
                followup["oc"][0]["orc"][0]["uo"][0]
                    .as_object_mut()
                    .unwrap()
                    .remove("rfo");
            }

            // The unrelated void triggers an account refresh after the fill is queued
            let mut marker = load_json_fixture("stream/ocm_harness_void.json");
            marker["oc"][0]["id"] = "1.99".into();
            marker["oc"][0]["orc"][0]["uo"][0]["id"] = "229430281339".into();
            marker["oc"][0]["orc"][0]["uo"][0]["rfo"] = "VOID-MARKER".into();
            followup["oc"]
                .as_array_mut()
                .unwrap()
                .push(marker["oc"][0].clone());
            feeder.feed_frame(followup);

            wait_for_mock_state(
                &mock_state,
                "account refresh after the overlapping fill",
                |_| account_gate.waiters.load(Ordering::Relaxed) == 1,
            )
            .await;
            mock_state.betting_response_gate.lock().take();
            gate.semaphore.add_permits(1);
        }

        wait_until_async(|| async { handle.state() == NodeState::Running }, DEADLINE).await;
        handle.stop();
    };

    let run = async {
        match mode {
            NodeRunMode::Hosted => node.run_with_mode(mode).await,
            NodeRunMode::Owned => node.run().await,
        }
    };

    let (result, ()) = tokio::time::timeout(RUN_TIMEOUT, async { tokio::join!(run, driver) })
        .await
        .expect("node did not complete within timeout");

    result.unwrap();
    assert_eq!(handle.state(), NodeState::Stopped);
    assert_exposure();
    assert!(
        mock_state
            .betting_methods
            .lock()
            .iter()
            .any(|method| method == METHOD_LIST_CURRENT_ORDERS)
    );
}

#[rstest]
#[tokio::test]
async fn submit_routes_through_node_to_accepted() {
    let (addr, _mock_state) = start_mock_http().await;
    let (stream_port, listener) = start_mock_stream().await;
    let _feeder = StreamFeeder::spawn(listener);

    let probe = LifecycleProbe::default();
    let instrument_id = betting().id();
    let mut node = build_node("BetfairNodeSubmit", addr, stream_port, false, None);
    node.add_strategy(SubmitLimitOnStart::new(
        instrument_id,
        ClientId::from(BETFAIR),
        false,
        probe.clone(),
    ))
    .unwrap();

    let handle = node.handle();
    let stop_handle = handle.clone();
    let accepted = probe.accepted.clone();

    tokio::spawn(async move {
        wait_until_async(|| async { stop_handle.is_running() }, DEADLINE).await;
        wait_until_async(|| async { accepted.load(Ordering::Relaxed) }, DEADLINE).await;
        stop_handle.stop();
    });

    let result = tokio::time::timeout(RUN_TIMEOUT, node.run()).await;

    assert!(result.is_ok(), "node.run() did not complete within timeout");
    assert!(result.unwrap().is_ok(), "node.run() returned an error");
    assert!(
        probe.accepted.load(Ordering::Relaxed),
        "strategy never received OrderAccepted"
    );
    assert_eq!(handle.state(), NodeState::Stopped);

    let cache = node.kernel().cache.borrow();
    let order = cache
        .order(&ClientOrderId::from(CLIENT_ORDER_ID))
        .expect("submitted order not in cache");
    assert_eq!(order.status(), OrderStatus::Accepted);
}

#[rstest]
#[tokio::test]
async fn submit_venue_error_routes_to_rejected() {
    let (addr, mock_state) = start_mock_http().await;
    let (stream_port, listener) = start_mock_stream().await;
    let _feeder = StreamFeeder::spawn(listener);
    reject_place_orders(&mock_state);

    let probe = LifecycleProbe::default();
    let instrument_id = betting().id();
    let mut node = build_node("BetfairNodeReject", addr, stream_port, false, None);
    node.add_strategy(SubmitLimitOnStart::new(
        instrument_id,
        ClientId::from(BETFAIR),
        false,
        probe.clone(),
    ))
    .unwrap();

    let handle = node.handle();
    let stop_handle = handle.clone();
    let rejected = probe.rejected.clone();

    tokio::spawn(async move {
        wait_until_async(|| async { stop_handle.is_running() }, DEADLINE).await;
        wait_until_async(|| async { rejected.load(Ordering::Relaxed) }, DEADLINE).await;
        stop_handle.stop();
    });

    let result = tokio::time::timeout(RUN_TIMEOUT, node.run()).await;

    assert!(result.is_ok(), "node.run() did not complete within timeout");
    assert!(result.unwrap().is_ok(), "node.run() returned an error");
    assert!(
        probe.rejected.load(Ordering::Relaxed),
        "strategy never received OrderRejected"
    );
    assert_eq!(handle.state(), NodeState::Stopped);

    let cache = node.kernel().cache.borrow();
    let order = cache
        .order(&ClientOrderId::from(CLIENT_ORDER_ID))
        .expect("rejected order not in cache");
    assert_eq!(order.status(), OrderStatus::Rejected);
}

#[rstest]
#[tokio::test]
async fn cancel_routes_through_node() {
    let (addr, mock_state) = start_mock_http().await;
    let (stream_port, listener) = start_mock_stream().await;
    let feeder = StreamFeeder::spawn(listener);

    let probe = LifecycleProbe::default();
    let instrument_id = betting().id();
    let mut node = build_node("BetfairNodeCancel", addr, stream_port, false, None);
    node.add_strategy(SubmitLimitOnStart::new(
        instrument_id,
        ClientId::from(BETFAIR),
        true,
        probe.clone(),
    ))
    .unwrap();

    let handle = node.handle();
    let stop_handle = handle.clone();
    let accepted = probe.accepted.clone();
    let canceled = probe.canceled.clone();
    let cancel_seen = mock_state.clone();

    tokio::spawn(async move {
        wait_until_async(|| async { stop_handle.is_running() }, DEADLINE).await;
        wait_until_async(|| async { accepted.load(Ordering::Relaxed) }, DEADLINE).await;
        // Wait for the strategy's cancelOrders request to reach the venue before confirming via the
        // OCM frame, so a pass distinguishes the command path from a venue-initiated cancel.
        wait_until_async(|| async { cancel_orders_seen(&cancel_seen) }, DEADLINE).await;
        feeder.feed("stream/ocm_harness_cancel.json");
        wait_until_async(|| async { canceled.load(Ordering::Relaxed) }, DEADLINE).await;
        stop_handle.stop();
    });

    let result = tokio::time::timeout(RUN_TIMEOUT, node.run()).await;

    assert!(result.is_ok(), "node.run() did not complete within timeout");
    assert!(result.unwrap().is_ok(), "node.run() returned an error");
    assert!(
        cancel_orders_seen(&mock_state),
        "cancelOrders request was never sent to the venue"
    );
    assert!(
        probe.canceled.load(Ordering::Relaxed),
        "strategy never received OrderCanceled"
    );
    assert_eq!(handle.state(), NodeState::Stopped);

    let cache = node.kernel().cache.borrow();
    let order = cache
        .order(&ClientOrderId::from(CLIENT_ORDER_ID))
        .expect("canceled order not in cache");
    assert_eq!(order.status(), OrderStatus::Canceled);
}

#[rstest]
#[tokio::test]
async fn fill_routes_through_node_execution_manager() {
    let (addr, _mock_state) = start_mock_http().await;
    let (stream_port, listener) = start_mock_stream().await;
    let feeder = StreamFeeder::spawn(listener);

    let probe = LifecycleProbe::default();
    let instrument_id = betting().id();
    let mut node = build_node("BetfairNodeFill", addr, stream_port, false, None);
    node.add_strategy(SubmitLimitOnStart::new(
        instrument_id,
        ClientId::from(BETFAIR),
        false,
        probe.clone(),
    ))
    .unwrap();

    let handle = node.handle();
    let stop_handle = handle.clone();
    let accepted = probe.accepted.clone();
    let filled = probe.filled.clone();

    tokio::spawn(async move {
        wait_until_async(|| async { stop_handle.is_running() }, DEADLINE).await;
        wait_until_async(|| async { accepted.load(Ordering::Relaxed) }, DEADLINE).await;
        // The matched OCM fill frame correlates to the placed order by client order id.
        feeder.feed("stream/ocm_harness_fill.json");
        wait_until_async(|| async { filled.load(Ordering::Relaxed) }, DEADLINE).await;
        stop_handle.stop();
    });

    let result = tokio::time::timeout(RUN_TIMEOUT, node.run()).await;

    assert!(result.is_ok(), "node.run() did not complete within timeout");
    assert!(result.unwrap().is_ok(), "node.run() returned an error");
    assert!(
        probe.filled.load(Ordering::Relaxed),
        "strategy never received OrderFilled"
    );
    assert_eq!(handle.state(), NodeState::Stopped);

    let cache = node.kernel().cache.borrow();
    let order = cache
        .order(&ClientOrderId::from(CLIENT_ORDER_ID))
        .expect("filled order not in cache");
    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(order.filled_qty().as_decimal(), Decimal::from(10));
}

#[rstest]
#[tokio::test]
async fn fill_void_routes_through_node_execution_manager() {
    let (addr, _mock_state) = start_mock_http().await;
    let (stream_port, listener) = start_mock_stream().await;
    let feeder = StreamFeeder::spawn(listener);

    let probe = LifecycleProbe::default();
    let instrument_id = betting().id();
    let mut node = build_node("BetfairNodeFillVoid", addr, stream_port, false, None);
    node.add_strategy(SubmitLimitOnStart::new(
        instrument_id,
        ClientId::from(BETFAIR),
        false,
        probe.clone(),
    ))
    .unwrap();

    let handle = node.handle();
    let stop_handle = handle.clone();
    let accepted = probe.accepted.clone();
    let filled = probe.filled.clone();
    let fill_voided = probe.fill_voided.clone();

    tokio::spawn(async move {
        wait_until_async(|| async { stop_handle.is_running() }, DEADLINE).await;
        wait_until_async(|| async { accepted.load(Ordering::Relaxed) }, DEADLINE).await;
        feeder.feed("stream/ocm_harness_fill.json");
        wait_until_async(|| async { filled.load(Ordering::Relaxed) }, DEADLINE).await;
        feeder.feed("stream/ocm_harness_void.json");
        wait_until_async(|| async { fill_voided.load(Ordering::Relaxed) }, DEADLINE).await;
        stop_handle.stop();
    });

    let result = tokio::time::timeout(RUN_TIMEOUT, node.run()).await;

    assert!(result.is_ok(), "node.run() did not complete within timeout");
    assert!(result.unwrap().is_ok(), "node.run() returned an error");
    assert!(
        probe.filled.load(Ordering::Relaxed),
        "strategy never received OrderFilled"
    );
    assert!(
        probe.fill_voided.load(Ordering::Relaxed),
        "strategy never received OrderFillVoided"
    );
    assert_eq!(handle.state(), NodeState::Stopped);

    let cache = node.kernel().cache.borrow();
    let order = cache
        .order(&ClientOrderId::from(CLIENT_ORDER_ID))
        .expect("voided order not in cache");
    assert_eq!(order.status(), OrderStatus::Voided);
    assert_eq!(order.filled_qty().as_decimal(), Decimal::ZERO);
    assert_eq!(order.voided_qty().as_decimal(), Decimal::from(10));
    assert!(
        cache
            .positions_open(None, Some(&instrument_id), None, None, None)
            .is_empty(),
        "voided fill left an open position",
    );
}
