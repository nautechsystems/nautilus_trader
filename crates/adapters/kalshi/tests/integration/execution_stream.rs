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

use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, HashMap},
    future::Future,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    task::Poll,
    time::Duration,
};

use futures_util::{FutureExt, SinkExt, StreamExt};
use nautilus_common::{
    cache::{Cache, external_netting_position_id},
    clients::{DataClient, ExecutionClient},
    clock::VirtualClock,
    enums::Environment,
    live::runner::{replace_data_event_sender, replace_exec_event_sender, set_exec_event_sender},
    messages::{
        DataEvent, ExecutionEvent,
        data::{SubscribeBookDeltas, SubscribeInstrumentClose, SubscribeQuotes},
        execution::{
            BatchCancelOrders, CancelAllOrders, CancelOrder, ExecutionReport, GenerateFillReports,
            GenerateOrderStatusReports, GeneratePositionStatusReports, ModifyOrder, QueryAccount,
            QueryOrder, SubmitOrder, SubmitOrderList, TradingCommand,
        },
    },
    msgbus::{
        self, TypedIntoHandler, publish_instrument,
        switchboard::{MessagingSwitchboard, get_instrument_topic},
    },
    testing::wait_until_async,
};
use nautilus_core::{UUID4, UnixNanos, time::get_atomic_clock_realtime};
use nautilus_execution::engine::ExecutionEngine;
use nautilus_kalshi::{
    common::{
        consts::{KALSHI_CLIENT_ID, KALSHI_VENUE},
        parse::parse_instrument_id,
    },
    config::{KalshiDataClientConfig, KalshiExecutionClientConfig},
    data::KalshiDataClient,
    execution::KalshiExecutionClient,
    factories::KalshiExecutionClientFactory,
    http::{
        client::KalshiHttpClient,
        models::{Event, Field, Market},
        parse::parse_instrument,
    },
};
use nautilus_live::{
    ExecutionClientCore,
    book::conformance::BookStreamChecker,
    builder::LiveNodeBuilder,
    config::{LiveExecutionEngineConfig, LiveNodeConfig},
    execution::{
        manager::{ExecutionManager, ExecutionManagerConfig},
        submission::SubmissionRecoveryPolicy,
    },
    node::{NodeRunMode, NodeState},
    runner::AsyncRunner,
    testing::ExecutionHarness,
};
use nautilus_model::{
    accounts::{AccountAny, CashAccount},
    data::{Data, InstrumentClose},
    enums::{
        AccountType, BookType, ContingencyType, InstrumentCloseType, LiquiditySide, OmsType,
        OrderSide, OrderStatus, OrderType, PositionSide, TimeInForce,
    },
    events::{
        AccountState, OrderAccepted, OrderCanceled, OrderEventAny, OrderFilled, OrderPendingCancel,
        OrderPendingUpdate, OrderRejected, OrderSubmitted,
    },
    identifiers::{
        AccountId, ClientOrderId, InstrumentId, PositionId, StrategyId, TradeId, VenueOrderId,
    },
    instruments::{BinaryOption, InstrumentAny},
    orders::{Order, OrderAny, builder::OrderTestBuilder},
    position::Position,
    types::{AccountBalance, Currency, Money, Price, Quantity},
};
use rstest::rstest;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::oneshot,
};
use tokio_tungstenite::{accept_async, tungstenite::Message};

use super::{http_request::read_headers, keys};

#[derive(Debug)]
enum UpgradeDecision {
    Proceed,
    Discard,
}

struct UpgradeGate {
    arrived: oneshot::Sender<()>,
    decision: oneshot::Receiver<UpgradeDecision>,
}

struct Peer {
    config: KalshiExecutionClientConfig,
    balance: Arc<Mutex<Value>>,
    orders: Arc<Mutex<Value>>,
    order_lookup: Arc<Mutex<Option<Value>>>,
    orders_archive: Arc<Mutex<Option<Value>>>,
    fills: Arc<Mutex<Value>>,
    positions: Arc<Mutex<Value>>,
    positions_settled: Arc<Mutex<Value>>,
    subscriptions: Arc<Mutex<Vec<String>>>,
    subscribe_params: Arc<Mutex<Vec<Value>>>,
    upgrade_gate: Arc<Mutex<Option<UpgradeGate>>>,
    notification: Arc<Mutex<Option<Value>>>,
    notification_ready: Arc<tokio::sync::Notify>,
    balance_reads: Arc<AtomicUsize>,
    balance_gate: Arc<tokio::sync::Semaphore>,
    cutoff_gate: Arc<tokio::sync::Semaphore>,
    cutoff_read: Arc<tokio::sync::Notify>,
    history_position_reads: Arc<AtomicUsize>,
    balance_read: Arc<tokio::sync::Notify>,
    position_read: Arc<tokio::sync::Notify>,
    gated_position_reads: Arc<AtomicUsize>,
    position_gate: Arc<tokio::sync::Semaphore>,
    order_responses: Arc<Mutex<Vec<String>>>,
    sessions: Arc<AtomicUsize>,
    submissions: Arc<SubmissionPeer>,
    changes: Arc<MutationPeer>,
    batches: Arc<BatchPeer>,
    limits: Arc<Mutex<Value>>,
    costs: Arc<Mutex<Value>>,
    market: Arc<Mutex<Value>>,
    market_overrides: Arc<Mutex<HashMap<String, Value>>>,
    market_gate: Arc<tokio::sync::Semaphore>,
    market_read: Arc<tokio::sync::Notify>,
    limits_gate: Arc<tokio::sync::Semaphore>,
    limits_read: Arc<tokio::sync::Notify>,
    http: tokio::task::JoinHandle<()>,
    websocket: tokio::task::JoinHandle<()>,
}

impl Peer {
    async fn new(fail: Option<&'static str>) -> Self {
        Self::with_timeout(fail, 2).await
    }

    async fn with_timeout(fail: Option<&'static str>, http_timeout_secs: u64) -> Self {
        Self::with_scope(fail, http_timeout_secs, 0).await
    }

    async fn with_scope(
        fail: Option<&'static str>,
        http_timeout_secs: u64,
        subaccount: u32,
    ) -> Self {
        let http_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let websocket_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();

        let config = KalshiExecutionClientConfig {
            api_key_id: Some("private-test-key".into()),
            private_key: Some(keys::rsa_pkcs8().into()),
            base_url_http: Some(format!("http://{}", http_listener.local_addr().unwrap()).into()),
            base_url_ws: Some(
                format!("ws://{}/ws", websocket_listener.local_addr().unwrap()).into(),
            ),
            // A voided recovery round repeats two one-per-second balance reads before this deadline
            ws_timeout_secs: 6,
            http_timeout_secs,
            exchange_index: 3,
            subaccount,
            ..Default::default()
        };

        let mut f: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        f["order"]["order"]["subaccount_number"] = subaccount.into();
        let mut initial = f["balance"].clone();
        initial["balance_dollars"] = "1.0001".into();
        initial["updated_ts"] = 1_792_800_000.into();
        let balance = Arc::new(Mutex::new(initial));
        let current = Arc::clone(&balance);
        let history_position_reads = Arc::new(AtomicUsize::new(0));
        let history_positions = Arc::clone(&history_position_reads);
        let balance_reads = Arc::new(AtomicUsize::new(0));
        let reads = Arc::clone(&balance_reads);

        let balance_gate = Arc::new(tokio::sync::Semaphore::new(
            tokio::sync::Semaphore::MAX_PERMITS,
        ));

        let cutoff_gate = Arc::new(tokio::sync::Semaphore::new(
            tokio::sync::Semaphore::MAX_PERMITS,
        ));

        let position_gate = Arc::new(tokio::sync::Semaphore::new(
            tokio::sync::Semaphore::MAX_PERMITS,
        ));

        let hold_positions = Arc::clone(&position_gate);
        let order_responses = Arc::new(Mutex::new(Vec::new()));
        let delivered_orders = Arc::clone(&order_responses);

        let response_gates = HashMap::from([
            ("/portfolio/balance", Arc::clone(&balance_gate)),
            ("/historical/cutoff", Arc::clone(&cutoff_gate)),
        ]);
        let cutoff_read = Arc::new(tokio::sync::Notify::new());
        let read_cutoff = Arc::clone(&cutoff_read);
        let balance_read = Arc::new(tokio::sync::Notify::new());
        let read = Arc::clone(&balance_read);
        let position_read = Arc::new(tokio::sync::Notify::new());
        let read_position = Arc::clone(&position_read);
        let gated_position_reads = Arc::new(AtomicUsize::new(0));
        let gated_positions = Arc::clone(&gated_position_reads);
        let orders = Arc::new(Mutex::new(f["empty_orders"].clone()));
        let orders_http = Arc::clone(&orders);
        let order_lookup = Arc::new(Mutex::new(None::<Value>));
        let lookup_http = Arc::clone(&order_lookup);
        let orders_archive = Arc::new(Mutex::new(None::<Value>));
        let archive_http = Arc::clone(&orders_archive);
        let fills = Arc::new(Mutex::new(f["empty_fills"].clone()));
        let fills_http = Arc::clone(&fills);
        let positions = Arc::new(Mutex::new(f["empty_positions"].clone()));
        let positions_http = Arc::clone(&positions);
        let positions_settled = Arc::new(Mutex::new(f["empty_positions"].clone()));
        let positions_settled_http = Arc::clone(&positions_settled);
        let mut definitions: Value =
            serde_json::from_str(include_str!("../../test_data/instruments.json")).unwrap();
        definitions["definitions"]["live"]["event"]["exchange_index"] = 3.into();
        definitions["definitions"]["live"]["market"]["exchange_index"] = 3.into();
        definitions["series"]["series"]["exchange_index"] = 3.into();

        let submissions = Arc::new(SubmissionPeer {
            writes: Mutex::new(Vec::new()),
            written: tokio::sync::Notify::new(),
            outcome: Mutex::new(String::from("resting")),
            ack_gate: Arc::new(tokio::sync::Semaphore::new(0)),
            body_gate: Arc::new(tokio::sync::Semaphore::new(0)),
        });

        let changes = Arc::new(MutationPeer {
            writes: Mutex::new(Vec::new()),
            mode: Mutex::new("success".into()),
            written: tokio::sync::Notify::new(),
            ack_gate: Arc::new(tokio::sync::Semaphore::new(0)),
            response_status: Mutex::new(None),
        });

        let batches = Arc::new(BatchPeer {
            writes: Mutex::new(Vec::new()),
            mode: Mutex::new("success".into()),
            written: tokio::sync::Notify::new(),
            ack_gate: Arc::new(tokio::sync::Semaphore::new(0)),
            body_gate: Arc::new(tokio::sync::Semaphore::new(0)),
        });

        let batches_http = Arc::clone(&batches);
        let limits = Arc::new(Mutex::new(f["limits"].clone()));
        let costs = Arc::new(Mutex::new(f["costs"].clone()));
        let limits_http = Arc::clone(&limits);
        let costs_http = Arc::clone(&costs);
        let changes_http = Arc::clone(&changes);
        let submissions_http = Arc::clone(&submissions);

        let market = Arc::new(Mutex::new(
            definitions["definitions"]["live"]["market"].clone(),
        ));

        let market_http = Arc::clone(&market);
        let market_overrides = Arc::new(Mutex::new(HashMap::<String, Value>::new()));
        let overrides_http = Arc::clone(&market_overrides);

        let market_gate = Arc::new(tokio::sync::Semaphore::new(1));
        let gate_http = Arc::clone(&market_gate);
        let market_read = Arc::new(tokio::sync::Notify::new());
        let read_market = Arc::clone(&market_read);
        let limits_gate = Arc::new(tokio::sync::Semaphore::new(1));
        let limits_read = Arc::new(tokio::sync::Notify::new());
        let gate_limits = Arc::clone(&limits_gate);
        let read_limits = Arc::clone(&limits_read);

        let http = tokio::spawn(async move {
            loop {
                let (mut stream, _) = http_listener.accept().await.unwrap();
                if stream.peek(&mut [0_u8]).await.unwrap() == 0 {
                    continue;
                }

                let headers = read_headers(&mut stream).await;
                let target = headers
                    .lines()
                    .next()
                    .unwrap()
                    .split_whitespace()
                    .nth(1)
                    .unwrap();
                let path = target.split('?').next().unwrap();

                if path == "/portfolio/events/orders/batched" {
                    batches_http
                        .respond(stream, &headers, &f, &orders_http, subaccount)
                        .await;
                    continue;
                }

                if path.starts_with("/portfolio/events/orders/") {
                    changes_http.respond(stream, &headers, &orders_http).await;
                    continue;
                }

                if path == "/portfolio/events/orders" {
                    submissions_http
                        .respond(stream, &headers, &f, &orders_http)
                        .await;
                    continue;
                }

                if matches!(
                    path,
                    "/portfolio/balance"
                        | "/portfolio/orders"
                        | "/portfolio/fills"
                        | "/portfolio/positions"
                ) {
                    assert!(
                        target.contains("exchange_index=3"),
                        "unscoped request {target}"
                    );
                    assert!(
                        target.contains(&format!("subaccount={subaccount}")),
                        "unscoped request {target}"
                    );
                }

                let body = match path {
                    "/account/limits" => limits_http.lock().unwrap().clone(),
                    "/account/endpoint_costs" => costs_http.lock().unwrap().clone(),
                    "/portfolio/balance" => {
                        let balance = current.lock().unwrap().clone();
                        reads.fetch_add(1, Ordering::SeqCst);
                        read.notify_one();
                        balance
                    }
                    "/historical/cutoff" => {
                        let mut balance = current.lock().unwrap();
                        let timestamp = balance["updated_ts"].as_i64().unwrap();
                        balance["updated_ts"] = (timestamp + 1).into();
                        let mark = balance["portfolio_value"].as_i64().unwrap();
                        balance["portfolio_value"] = (mark + 1).into();
                        f["cutoff"].clone()
                    }
                    "/portfolio/orders" => orders_http.lock().unwrap().clone(),
                    "/historical/orders" => archive_http
                        .lock()
                        .unwrap()
                        .clone()
                        .unwrap_or_else(|| orders_http.lock().unwrap().clone()),
                    _ if path.starts_with("/portfolio/orders/") => {
                        let order = lookup_http
                            .lock()
                            .unwrap()
                            .clone()
                            .expect("unexpected order lookup");
                        assert_eq!(
                            path.strip_prefix("/portfolio/orders/").unwrap(),
                            order["order_id"].as_str().unwrap()
                        );
                        json!({"order": order})
                    }
                    "/portfolio/fills" | "/historical/fills" => fills_http.lock().unwrap().clone(),
                    "/portfolio/positions" if target.contains("settlement_status=settled") => {
                        positions_settled_http.lock().unwrap().clone()
                    }
                    "/portfolio/positions" => positions_http.lock().unwrap().clone(),
                    "/historical/positions" => {
                        history_positions.fetch_add(1, Ordering::SeqCst);
                        f["empty_positions"].clone()
                    }
                    _ if path.starts_with("/events/") => {
                        json!({"event": definitions["definitions"]["live"]["event"], "markets": []})
                    }
                    _ if path.starts_with("/markets/") => {
                        let ticker = path.strip_prefix("/markets/").unwrap();
                        let market = overrides_http
                            .lock()
                            .unwrap()
                            .get(ticker)
                            .cloned()
                            .unwrap_or_else(|| market_http.lock().unwrap().clone());
                        json!({"market": market})
                    }
                    _ if path.starts_with("/series/") => definitions["series"].clone(),
                    _ => panic!("unexpected request {target}"),
                };

                let status = if fail == Some(path) { 403 } else { 200 };
                let body = body.to_string();
                let response = format!(
                    "HTTP/1.1 {status} Response\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );

                if let Some(gate) = response_gates.get(path) {
                    let gate = Arc::clone(gate);
                    let read_cutoff =
                        (path == "/historical/cutoff").then(|| Arc::clone(&read_cutoff));

                    tokio::spawn(async move {
                        // Signal from the task that acquires the gate on the test runtime
                        if let Some(read_cutoff) = read_cutoff {
                            read_cutoff.notify_waiters();
                        }

                        gate.acquire_owned().await.unwrap().forget();
                        let _ = stream.write_all(response.as_bytes()).await;
                    });

                    continue;
                }

                if path.starts_with("/markets/") || path == "/account/limits" {
                    let (gate, read) = if path == "/account/limits" {
                        (Arc::clone(&gate_limits), Arc::clone(&read_limits))
                    } else {
                        (Arc::clone(&gate_http), Arc::clone(&read_market))
                    };

                    tokio::spawn(async move {
                        read.notify_one();
                        let _permit = gate.acquire_owned().await.unwrap();
                        let _ = stream.write_all(response.as_bytes()).await;
                    });

                    continue;
                }

                if path == "/portfolio/positions" && !target.contains("settlement_status=settled") {
                    if hold_positions.available_permits() < tokio::sync::Semaphore::MAX_PERMITS {
                        let gate = Arc::clone(&hold_positions);
                        let reads = Arc::clone(&gated_positions);
                        let read = Arc::clone(&read_position);

                        tokio::spawn(async move {
                            reads.fetch_add(1, Ordering::SeqCst);
                            read.notify_one();
                            gate.acquire_owned().await.unwrap().forget();
                            let _ = stream.write_all(response.as_bytes()).await;
                        });

                        continue;
                    }

                    read_position.notify_one();
                }

                stream.write_all(response.as_bytes()).await.unwrap();
                stream.flush().await.unwrap();

                if matches!(path, "/portfolio/orders" | "/historical/orders") {
                    delivered_orders.lock().unwrap().push(target.to_owned());
                }
            }
        });

        let subscriptions = Arc::new(Mutex::new(Vec::new()));
        let channels = Arc::clone(&subscriptions);
        let subscribe_params = Arc::new(Mutex::new(Vec::new()));
        let upgrade_gate = Arc::new(Mutex::new(None));
        let sessions = Arc::new(AtomicUsize::new(0));
        let active = Arc::clone(&sessions);

        let notification = Arc::new(Mutex::new(None::<Value>));
        let pending = Arc::clone(&notification);
        let notification_ready = Arc::new(tokio::sync::Notify::new());

        let websocket = tokio::spawn(Self::run_websocket(
            websocket_listener,
            channels,
            Arc::clone(&subscribe_params),
            Arc::clone(&upgrade_gate),
            active,
            pending,
            Arc::clone(&notification_ready),
        ));

        Self {
            config,
            balance,
            orders,
            order_lookup,
            orders_archive,
            fills,
            positions,
            positions_settled,
            subscriptions,
            subscribe_params,
            upgrade_gate,
            notification,
            notification_ready,
            balance_reads,
            balance_gate,
            cutoff_gate,
            cutoff_read,
            history_position_reads,
            balance_read,
            position_read,
            gated_position_reads,
            position_gate,
            order_responses,
            sessions,
            submissions,
            changes,
            batches,
            limits,
            costs,
            market,
            market_overrides,
            market_gate,
            market_read,
            limits_gate,
            limits_read,
            http,
            websocket,
        }
    }

    fn hold_next_upgrade(&self) -> (oneshot::Receiver<()>, oneshot::Sender<UpgradeDecision>) {
        let (arrived, arrival) = oneshot::channel();
        let (decide, decision) = oneshot::channel();
        let mut gate = self.upgrade_gate.lock().unwrap();
        assert!(gate.is_none());
        *gate = Some(UpgradeGate { arrived, decision });
        (arrival, decide)
    }

    fn disconnect_websocket(&self) {
        *self.notification.lock().unwrap() = Some(json!({"type": "disconnect"}));
        self.notification_ready.notify_one();
    }

    async fn run_websocket(
        websocket_listener: tokio::net::TcpListener,
        channels: Arc<Mutex<Vec<String>>>,
        subscribe_params: Arc<Mutex<Vec<Value>>>,
        upgrade_gate: Arc<Mutex<Option<UpgradeGate>>>,
        active: Arc<AtomicUsize>,
        pending: Arc<Mutex<Option<Value>>>,
        notification_ready: Arc<tokio::sync::Notify>,
    ) {
        loop {
            let (mut stream, _) = websocket_listener.accept().await.unwrap();
            let gate = upgrade_gate.lock().unwrap().take();
            if let Some(UpgradeGate { arrived, decision }) = gate {
                arrived.send(()).unwrap();
                if matches!(decision.await.unwrap(), UpgradeDecision::Discard) {
                    if let Err(e) = stream.read_to_end(&mut Vec::new()).await {
                        assert_eq!(e.kind(), std::io::ErrorKind::ConnectionReset);
                    }
                    continue;
                }
            }

            let mut ws_client = accept_async(stream).await.unwrap();
            active.fetch_add(1, Ordering::SeqCst);
            let mut sid = 0;
            let mut private_sids = std::collections::HashMap::new();

            loop {
                let notice = tokio::select! {
                    frame = ws_client.next() => {
                let Some(frame) = frame else { break; };
                let text = match frame.unwrap() {
                    Message::Text(text) => text,
                    Message::Close(_) => {
                        let _ = ws_client.close(None).await;
                        break;
                    }
                    _ => continue,
                };

                let value: Value = serde_json::from_str(&text).unwrap();
                if value["cmd"] != "subscribe" {
                    continue;
                }

                let channel = value["params"]["channels"][0].as_str().unwrap().to_string();
                subscribe_params.lock().unwrap().push(value["params"].clone());
                channels.lock().unwrap().push(channel.clone());
                sid += 1;
                ws_client.send(Message::text(json!({"type":"subscribed","id":value["id"],"msg":{"channel":channel,"sid":sid}}).to_string())).await.unwrap();

                private_sids.insert(channel, sid);

                if sid == 3 {
                    pending.lock().unwrap().take()
                } else {
                    None
                }
                    }
                    () = notification_ready.notified() => pending.lock().unwrap().take(),
                };

                if let Some(mut notice) = notice {
                    if notice["type"] == "disconnect" {
                        ws_client.close(None).await.unwrap();
                        break;
                    }

                    let channel = match notice["type"].as_str().unwrap() {
                        "market_position" => "market_positions",
                        "user_order" => "user_orders",
                        _ => "fill",
                    };

                    notice["sid"] = private_sids[channel].into();
                    ws_client
                        .send(Message::text(notice.to_string()))
                        .await
                        .unwrap();
                }
            }

            active.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        self.http.abort();
        self.websocket.abort();
    }
}

fn client(
    peer: &Peer,
) -> (
    KalshiExecutionClient,
    Rc<RefCell<Cache>>,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
) {
    let (sender, output) = tokio::sync::mpsc::unbounded_channel();
    set_exec_event_sender(sender);
    let cache = Rc::new(RefCell::new(Cache::default()));

    let core = ExecutionClientCore::new(
        "TEST-001".into(),
        "KALSHI".into(),
        *KALSHI_VENUE,
        OmsType::Netting,
        peer.config.account_id,
        AccountType::Cash,
        Some(Currency::USD()),
        Rc::clone(&cache),
    );

    let mut client = KalshiExecutionClient::new(core, peer.config.clone()).unwrap();
    client.start().unwrap();
    (client, cache, output)
}

fn account(event: ExecutionEvent, cache: &Rc<RefCell<Cache>>) -> AccountState {
    let ExecutionEvent::Account(state) = event else {
        panic!("expected account state");
    };

    cache
        .borrow_mut()
        .add_account(AccountAny::from(state.clone()))
        .unwrap();
    state
}

fn account_or_recovered_order(
    event: ExecutionEvent,
    cache: &Rc<RefCell<Cache>>,
) -> Option<AccountState> {
    match event {
        ExecutionEvent::Account(_) => Some(account(event, cache)),
        ExecutionEvent::Report(ExecutionReport::OrderWithFills(_, _)) => None,
        event => panic!("unexpected recovery event {event:?}"),
    }
}

#[tokio::test]
async fn bootstrap_accepts_advancing_timestamps_and_marks_and_reconnect_uses_a_new_session() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let peer = Peer::new(None).await;
        let (mut client, cache, mut output) = client(&peer);
        let mut prior = None;

        for _ in 0..2 {
            {
                let connect = client.connect();
                tokio::pin!(connect);
                let event = tokio::select! {
                    biased;
                    result = &mut connect => panic!("connect returned before account observation: {result:?}"),
                    event = output.recv() => event.unwrap(),
                };
                std::future::poll_fn(|cx| {
                    assert!(connect.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                }).await;

                let state = account(event, &cache);
                let session = state.info.as_ref().unwrap()["kalshi_session"].clone();
                assert_ne!(prior.as_ref(), Some(&session));
                prior = Some(session);
                connect.await.unwrap();
                assert_eq!(state.balances.len(), 1);
                let balance = state.balances[0];
                assert_eq!(balance.total.as_decimal(), "1.0001".parse().unwrap());
                assert_eq!(balance.locked.as_decimal(), "0".parse().unwrap());
                assert_eq!(balance.free.as_decimal(), "1.0001".parse().unwrap());
                assert_eq!(balance.currency, Currency::USD());
                let timestamp = peer.balance.lock().unwrap()["updated_ts"].as_u64().unwrap();
                assert_eq!(state.ts_event, UnixNanos::from(timestamp * 1_000_000_000));
            }

            assert!(client.is_connected());
            client.disconnect().await.unwrap();
            assert!(!client.is_connected());
        }

        assert_eq!(*peer.subscriptions.lock().unwrap(), vec!["fill", "market_positions", "user_orders", "fill", "market_positions", "user_orders"]);
        wait_until_async(
            || async { peer.sessions.load(Ordering::SeqCst) == 0 },
            Duration::from_secs(10),
        )
        .await;

        client.dispose().unwrap();
        assert!(client.connect().await.unwrap_err().to_string().contains("disposed"));
    }).await.unwrap();
}

#[rstest]
#[case::valid_definition(false)]
#[case::invalid_shard(true)]
#[tokio::test]
async fn position_report_uses_definition_published_while_rest_lookup_is_pending(
    #[case] invalid_shard: bool,
) {
    tokio::time::timeout(Duration::from_secs(5), async {
        let peer = Peer::new(None).await;
        let (client, _, _) = client(&peer);
        let mut instrument = bootstrap_instrument();

        if invalid_shard {
            peer.market.lock().unwrap()["exchange_index"] = 4.into();
        }

        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let mut position = fixtures["positions"]["market_positions"][0].clone();
        position["ticker"] = instrument.id.symbol.as_str().into();
        position["position_fp"] = "1.25".into();
        position["exchange_index"] = 3.into();
        *peer.positions.lock().unwrap() =
            json!({"market_positions": [position], "event_positions": [], "cursor": ""});

        let command = GeneratePositionStatusReports::new(
            UUID4::new(),
            UnixNanos::from(1),
            Some(instrument.id),
            None,
            None,
            None,
            None,
            None,
        );

        let market = peer.market_gate.acquire().await.unwrap();
        let reports = client.generate_position_status_reports(&command);
        tokio::pin!(reports);
        tokio::select! {
            result = &mut reports => panic!("report completed before its market lookup: {result:?}"),
            () = peer.market_read.notified() => {},
        }

        instrument.ts_init = get_atomic_clock_realtime().get_time_ns();
        instrument.size_precision += 1;
        instrument.size_increment = Quantity::from("0.001");
        let id = instrument.id;
        let precision = instrument.size_precision;
        publish_instrument(
            get_instrument_topic(id),
            &InstrumentAny::BinaryOption(instrument),
        );
        drop(market);

        let reports = reports.await.unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].instrument_id, id);
        assert_eq!(reports[0].position_side, PositionSide::Long);
        assert_eq!(reports[0].quantity, Quantity::from("1.250"));
        assert_eq!(reports[0].quantity.precision, precision);
    })
    .await
    .unwrap();
}

#[rstest]
#[case::valid_definition(false)]
#[case::invalid_shard(true)]
#[tokio::test]
async fn private_recovery_uses_definition_published_while_rest_lookup_is_pending(
    #[case] invalid_shard: bool,
) {
    tokio::time::timeout(Duration::from_secs(5), async {
        let peer = Peer::new(None).await;
        let (mut client, cache, mut output) = client(&peer);
        let mut definition = bootstrap_instrument();

        if invalid_shard {
            peer.market.lock().unwrap()["exchange_index"] = 4.into();
        }

        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let mut position = fixtures["positions"]["market_positions"][0].clone();
        position["ticker"] = definition.id.symbol.as_str().into();
        position["position_fp"] = "0.00".into();
        position["exchange_index"] = 3.into();
        *peer.positions.lock().unwrap() =
            json!({"market_positions": [position], "event_positions": [], "cursor": ""});

        let market = peer.market_gate.acquire().await.unwrap();
        let connect = client.connect();
        tokio::pin!(connect);
        tokio::select! {
            result = &mut connect => panic!("connect completed before recovery's market lookup: {result:?}"),
            () = peer.market_read.notified() => {},
        }

        let id = definition.id;
        definition.ts_init = get_atomic_clock_realtime().get_time_ns();
        definition.size_precision = 3;
        definition.size_increment = Quantity::from("0.001");
        publish_instrument(get_instrument_topic(id), &definition.into());
        drop(market);

        let report = tokio::select! {
            result = &mut connect => panic!("connect completed before position recovery: {result:?}"),
            event = output.recv() => match event.unwrap() {
                ExecutionEvent::Report(ExecutionReport::Position(report)) => report,
                event => panic!("expected position report, was {event:?}"),
            },
        };
        let event = tokio::select! {
            result = &mut connect => panic!("connect completed before account observation: {result:?}"),
            event = output.recv() => event.unwrap(),
        };
        account(event, &cache);
        connect.await.unwrap();

        assert_eq!(report.instrument_id, id);
        assert_eq!(report.position_side, PositionSide::Flat);
        assert_eq!(report.quantity, Quantity::zero(3));
        assert_eq!(report.quantity.precision, 3);
    })
    .await
    .unwrap();
}

#[rstest]
#[case::aggregate("aggregate", false, "1.0001")]
#[case::cents("cents", false, "1.0001")]
#[case::dollars("dollars", false, "1.0002")]
#[case::stale_opening_position("stale_opening_position", false, "")]
#[case::warm_stale_opening_position("stale_opening_position", true, "")]
#[tokio::test]
async fn recovery_reports_scoped_cash_and_retries_stale_openings(
    #[case] changed: &str,
    #[case] warm: bool,
    #[case] reported: &str,
    #[values(0, 7)] subaccount: u32,
) {
    tokio::time::timeout(Duration::from_secs(8), async {
        let peer = Peer::with_scope(None, 2, subaccount).await;
        let (mut client, cache, mut output) = client(&peer);

        if warm {
            {
                let connect = client.connect();
                tokio::pin!(connect);
                let event = tokio::select! {
                    result = &mut connect => panic!("connect returned before account observation: {result:?}"),
                    event = output.recv() => event.unwrap(),
                };
                account(event, &cache);
                connect.await.unwrap();
            }

            client.disconnect().await.unwrap();

            while output.try_recv().is_ok() {}
        }

        peer.balance_gate
            .forget_permits(peer.balance_gate.available_permits());
        let reads = &peer.balance_reads;
        let initial_reads = reads.load(Ordering::SeqCst);

        let wait_for_read = |count| {
            wait_until_async(
                move || async move { reads.load(Ordering::SeqCst) >= count },
                Duration::from_secs(6),
            )
        };

        {
            let connect = client.connect();
            tokio::pin!(connect);
            tokio::select! {
                result = &mut connect => panic!("connect returned before balance collection: {result:?}"),
                () = wait_for_read(initial_reads + 1) => {},
            }

            {
                let mut balance = peer.balance.lock().unwrap();
                balance["balance_breakdown"] =
                    json!([{"exchange_index": 3, "balance": "987.6543"}]);

                match changed {
                    "cents" => {
                        let cents = balance["balance"].as_i64().unwrap();
                        balance["balance"] = (cents + 1).into();
                    }
                    "dollars" | "stale_opening_position" => balance["balance_dollars"] = "1.0002".into(),
                    "aggregate" => {},
                    _ => unreachable!(),
                }
            }

            if changed == "stale_opening_position" {
                let fixtures: Value = serde_json::from_str(
                    include_str!("../../test_data/rest_responses.json"),
                ).unwrap();
                let mut position = fixtures["positions"]["market_positions"][0].clone();
                position["ticker"] = bootstrap_instrument().id.symbol.as_str().into();
                position["exchange_index"] = 3.into();
                position["position_fp"] = "0.75".into();
                *peer.positions.lock().unwrap() =
                    json!({"market_positions":[position],"event_positions":[],"cursor":""});
            }

            peer.balance_gate.add_permits(2);
            tokio::select! {
                result = &mut connect => panic!("connect returned before second balance read: {result:?}"),
                () = wait_for_read(initial_reads + 2) => {},
            }

            if changed == "stale_opening_position" {
                tokio::select! {
                    biased;
                    result = &mut connect => panic!("stale opening completed recovery: {result:?}"),
                    event = output.recv() => panic!("stale opening published an event: {event:?}"),
                    () = wait_for_read(initial_reads + 3) => {},
                }
                assert_eq!(reads.load(Ordering::SeqCst), initial_reads + 3);
            } else {
                let event = tokio::select! {
                    result = &mut connect => panic!("connect returned before account observation: {result:?}"),
                    () = wait_for_read(initial_reads + 3) => panic!("cash changes restarted recovery"),
                    event = output.recv() => event.unwrap(),
                };
                let state = account(event, &cache);
                connect.await.unwrap();
                let total = Money::from_decimal_exact(dec(reported), Currency::USD()).unwrap();
                assert_eq!(
                    state.balances,
                    vec![AccountBalance::new(total, Money::zero(Currency::USD()), total)],
                );
            }
        }

        assert_eq!(client.is_connected(), changed != "stale_opening_position");
        client.disconnect().await.unwrap();
    })
    .await
    .unwrap();
}

#[rstest]
#[case::funded("3.0001", "2.1002", "0.8999", "1.7999", false)]
#[case::insufficient("2.0000", "2.0000", "0", "0.7998", false)]
#[case::inconsistent_prices("3.0001", "2.1002", "0.8999", "1.7999", true)]
#[tokio::test]
async fn external_resting_orders_reserve_both_sides_without_command_metadata(
    #[case] total: &str,
    #[case] locked: &str,
    #[case] free: &str,
    #[case] free_bid_only: &str,
    #[case] inconsistent_prices: bool,
) {
    tokio::time::timeout(Duration::from_secs(40), async {
        let peer = Peer::new(None).await;
        peer.balance.lock().unwrap()["balance_dollars"] = total.into();
        let fixtures: Value = serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let definitions: Value = serde_json::from_str(include_str!("../../test_data/instruments.json")).unwrap();
        let mut bid = fixtures["order"]["order"].clone();
        bid["ticker"] = definitions["definitions"]["live"]["market"]["ticker"].clone();
        bid["client_order_id"] = "".into();
        bid["exchange_index"] = 3.into();
        bid["book_side"] = "bid".into();
        bid["outcome_side"] = "yes".into();
        bid["fill_count_fp"] = "0.00".into();
        bid["remaining_count_fp"] = "2.00".into();
        bid["initial_count_fp"] = "2.00".into();
        bid["yes_price_dollars"] = "0.6001".into();
        bid["no_price_dollars"] = "0.3999".into();
        let mut ask = bid.clone();
        ask["order_id"] = "external-ask".into();
        ask["book_side"] = "ask".into();
        ask["outcome_side"] = "no".into();
        ask["remaining_count_fp"] = "3.00".into();
        ask["initial_count_fp"] = "3.00".into();
        ask["yes_price_dollars"] = "0.7000".into();
        ask["no_price_dollars"] = if inconsistent_prices { "0.9000" } else { "0.3000" }.into();
        *peer.orders.lock().unwrap() = json!({"orders": [bid.clone(), ask], "cursor": ""});
        let (mut client, cache, mut output) = client(&peer);

        if inconsistent_prices {
            assert!(client.connect().await.is_err());
            assert!(!client.is_connected());
            assert!(output.try_recv().is_err());
            peer.orders.lock().unwrap()["orders"][1]["no_price_dollars"] = "0.3000".into();
        }

        for _ in 0..2 {
            {
                let connect = client.connect();
                tokio::pin!(connect);

                loop {
                    tokio::select! {
                        biased;
                        result = &mut connect => { result.unwrap(); break; }
                        event = output.recv() => {
                            let Some(state) = account_or_recovered_order(event.unwrap(), &cache) else { continue; };
                            assert_eq!(state.account_id, peer.config.account_id);
                            assert_eq!(state.balances.len(), 1);
                            assert_eq!(state.balances[0].total.as_decimal(), total.parse().unwrap());
                            assert_eq!(state.balances[0].locked.as_decimal(), locked.parse().unwrap());
                            assert_eq!(state.balances[0].free.as_decimal(), free.parse().unwrap());
                            assert_eq!(state.balances[0].currency, Currency::USD());
                        }
                    }
                }
            }

            assert!(client.is_connected());
            let before = client.get_account().unwrap().last_event().unwrap();
            let mass = client.generate_mass_status(Some(60)).await.unwrap().unwrap();
            let reports = client.generate_order_status_reports(&GenerateOrderStatusReports::new(
                UUID4::new(), UnixNanos::from(1), true, None, None, None, None, None,
                None,
            )).await.unwrap();
            assert!(!mass.reports_complete());
            assert!(mass.order_reports().is_empty());
            assert!(mass.fill_reports().is_empty());
            assert!(mass.position_reports().is_empty());
            assert!(reports.is_empty());
            assert_eq!(client.get_account().unwrap().last_event().unwrap(), before);
            assert!(client.is_connected());
            assert!(cache.borrow().orders(None, None, None, None, None).is_empty());
            client.disconnect().await.unwrap();

            while let Ok(event) = output.try_recv() {
                let Some(state) = account_or_recovered_order(event, &cache) else { continue; };
                assert_eq!(state.balances, before.balances);
                assert_eq!(state.info, before.info);
            }
        }

        let mut canceled = peer.orders.lock().unwrap()["orders"][1].clone();
        canceled["status"] = "canceled".into();
        canceled["remaining_count_fp"] = "0.00".into();
        *peer.order_lookup.lock().unwrap() = Some(canceled);
        *peer.orders.lock().unwrap() = json!({"orders": [bid], "cursor": ""});
        {
            let connect = client.connect();
            tokio::pin!(connect);

            loop {
                tokio::select! {
                    biased;
                    result = &mut connect => { result.unwrap(); break; }
                    event = output.recv() => {
                        let Some(state) = account_or_recovered_order(event.unwrap(), &cache) else { continue; };
                        assert_eq!(state.balances[0].total.as_decimal(), total.parse().unwrap());
                        assert_eq!(state.balances[0].locked.as_decimal(), "1.2002".parse().unwrap());
                        assert_eq!(state.balances[0].free.as_decimal(), free_bid_only.parse().unwrap());
                    }
                }
            }
        }

        client.disconnect().await.unwrap();
    }).await.unwrap();
}

#[rstest]
#[case::unknown_status("new-terminal-status", "0.00", "0.00")]
#[case::invalid_execution("executed", "0.00", "1.00")]
#[case::delayed_offsetting_fills("executed", "1.00", "0.00")]
#[tokio::test]
async fn external_order_uncertainty_cannot_release_existing_reservations(
    #[case] status: &str,
    #[case] filled: &str,
    #[case] remaining: &str,
) {
    tokio::time::timeout(Duration::from_secs(15), async {
        let peer = Peer::new(None).await;
        peer.balance.lock().unwrap()["balance_dollars"] = "3.0001".into();
        let fixtures: Value = serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let definitions: Value = serde_json::from_str(include_str!("../../test_data/instruments.json")).unwrap();
        let mut bid = fixtures["order"]["order"].clone();
        bid["ticker"] = definitions["definitions"]["live"]["market"]["ticker"].clone();
        bid["client_order_id"] = "".into();
        bid["exchange_index"] = 3.into();
        bid["book_side"] = "bid".into();
        bid["outcome_side"] = "yes".into();
        bid["fill_count_fp"] = "0.00".into();
        bid["remaining_count_fp"] = "1.00".into();
        bid["initial_count_fp"] = "1.00".into();
        bid["yes_price_dollars"] = "0.6001".into();
        bid["no_price_dollars"] = "0.3999".into();
        let mut ask = bid.clone();
        ask["order_id"] = "external-ask".into();
        ask["book_side"] = "ask".into();
        ask["outcome_side"] = "no".into();
        *peer.orders.lock().unwrap() = json!({"orders": [bid, ask], "cursor": ""});
        let (mut client, cache, mut output) = client(&peer);
        let mut published = false;
        {
            let connect = client.connect();
            tokio::pin!(connect);

            loop {
                tokio::select! {
                    biased;
                    result = &mut connect => { result.unwrap(); break; }
                    event = output.recv() => {
                        let Some(state) = account_or_recovered_order(event.unwrap(), &cache) else { continue; };
                        assert_eq!(state.balances[0].total.as_decimal(), "3.0001".parse().unwrap());
                        assert_eq!(state.balances[0].locked.as_decimal(), "1.0000".parse().unwrap());
                        assert_eq!(state.balances[0].free.as_decimal(), "2.0001".parse().unwrap());
                        published = true;
                    }
                }
            }
        }

        assert!(published);
        assert!(client.is_connected());
        client.disconnect().await.unwrap();

        while output.try_recv().is_ok() {}

        for order in peer.orders.lock().unwrap()["orders"].as_array_mut().unwrap() {
            order["status"] = status.into();
            order["last_update_time"] = jiff::Timestamp::now().to_string().into();
            order["fill_count_fp"] = filled.into();
            order["remaining_count_fp"] = remaining.into();
        }

        assert!(peer.fills.lock().unwrap()["fills"].as_array().unwrap().is_empty());
        assert!(peer.positions.lock().unwrap()["market_positions"].as_array().unwrap().is_empty());

        assert!(client.connect().await.is_err());
        assert!(!client.is_connected());
        assert!(output.try_recv().is_err(), "uncertain external orders published account effects");
        client.disconnect().await.unwrap();
    }).await.unwrap();
}

#[tokio::test]
async fn canceling_an_old_external_order_does_not_replay_unrelated_fills() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let peer = Peer::new(None).await;
        peer.balance.lock().unwrap()["balance_dollars"] = "3.0001".into();
        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let instrument = bootstrap_instrument();
        let mut resting = fixtures["order"]["order"].clone();
        resting["ticker"] = instrument.id.symbol.as_str().into();
        resting["order_id"] = "old-resting".into();
        resting["client_order_id"] = "".into();
        resting["created_time"] = "2026-01-01T00:00:00Z".into();
        resting["exchange_index"] = 3.into();
        resting["book_side"] = "bid".into();
        resting["outcome_side"] = "yes".into();
        resting["fill_count_fp"] = "0.00".into();
        resting["remaining_count_fp"] = "2.00".into();
        resting["initial_count_fp"] = "2.00".into();
        resting["yes_price_dollars"] = "0.6001".into();
        resting["no_price_dollars"] = "0.3999".into();
        let mut historical_orders = Vec::new();
        let mut historical_fills = Vec::new();

        for (index, side, outcome) in [(0, "bid", "yes"), (1, "ask", "no")] {
            let mut order = resting.clone();
            order["order_id"] = format!("historical-{index}").into();
            order["book_side"] = side.into();
            order["outcome_side"] = outcome.into();
            order["status"] = "executed".into();
            order["fill_count_fp"] = "1.00".into();
            order["remaining_count_fp"] = "0.00".into();
            order["initial_count_fp"] = "1.00".into();
            order["last_update_time"] = "2026-10-16T00:00:01Z".into();
            let mut fill = fixtures["fills"]["fills"][0].clone();
            fill["fill_id"] = format!("historical-fill-{index}").into();
            fill["order_id"] = order["order_id"].clone();
            fill["ticker"] = order["ticker"].clone();
            fill["market_ticker"] = order["ticker"].clone();
            fill["book_side"] = side.into();
            fill["outcome_side"] = outcome.into();
            fill["exchange_index"] = 3.into();
            fill["count_fp"] = "1.00".into();
            fill["created_time"] = "2026-10-16T00:00:01Z".into();
            historical_orders.push(order);
            historical_fills.push(fill);
        }

        let mut orders = historical_orders.clone();
        orders.push(resting.clone());
        *peer.orders.lock().unwrap() = json!({"orders": orders, "cursor": ""});
        *peer.fills.lock().unwrap() = json!({"fills": historical_fills, "cursor": ""});
        let (harness, mut client, mut output, _data) =
            bootstrap_consumer(&peer, &instrument, false);
        let cache = harness.cache();
        let queued = connect_consuming_accounts(&mut client, &mut output).await;
        replay_bootstrap(&queued);
        assert!(client.is_connected());
        let state = client.get_account().unwrap().last_event().unwrap();
        assert_eq!(
            state.balances[0].locked.as_decimal(),
            "1.2002".parse().unwrap()
        );
        resting["status"] = "canceled".into();
        resting["remaining_count_fp"] = "0.00".into();
        *peer.order_lookup.lock().unwrap() = Some(resting);
        *peer.orders.lock().unwrap() = json!({"orders": historical_orders, "cursor": ""});
        let notification =
            serde_json::from_str::<Value>(include_str!("../../test_data/websocket_messages.json"))
                .unwrap()["order_historical"]
                .clone();
        *peer.notification.lock().unwrap() = Some(notification);
        peer.notification_ready.notify_one();
        let mut queued = Vec::new();

        loop {
            match output.recv().await.unwrap() {
                ExecutionEvent::Account(state) => {
                    account(ExecutionEvent::Account(state.clone()), cache);
                    if state.balances[0].locked.as_decimal().is_zero() {
                        assert_eq!(
                            state.balances[0].total.as_decimal(),
                            "3.0001".parse().unwrap()
                        );
                        assert_eq!(
                            state.balances[0].free.as_decimal(),
                            "3.0001".parse().unwrap()
                        );
                        break;
                    }
                }
                event => queued.push(event),
            }
        }

        replay_bootstrap(&queued);

        while !client.is_connected() {
            tokio::task::yield_now().await;
        }

        client.disconnect().await.unwrap();
        let queued = connect_consuming_accounts(&mut client, &mut output).await;
        replay_bootstrap(&queued);
        assert!(client.is_connected());
        let state = client.get_account().unwrap().last_event().unwrap();
        assert_eq!(state.balances[0].locked.as_decimal(), Decimal::ZERO);
        assert_eq!(
            state.balances[0].free.as_decimal(),
            "3.0001".parse().unwrap()
        );
        {
            let cache = cache.borrow();
            let orders = cache.orders(None, None, None, None, None);
            assert_eq!(orders.len(), 1);
            assert_eq!(
                orders[0].client_order_id(),
                ClientOrderId::from("old-resting")
            );
            assert_eq!(orders[0].status(), OrderStatus::Canceled);
            assert!(orders[0].trade_ids().is_empty());
        }

        client.disconnect().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn late_fill_on_recovered_external_order_rewinds_fill_history() {
    late_fill_on_recovered_external_order(false).await;
}

#[tokio::test]
async fn late_fill_on_claimed_external_order_rewinds_fill_history() {
    late_fill_on_recovered_external_order(true).await;
}

#[allow(
    clippy::await_holding_refcell_ref,
    reason = "single-threaded test harness drives one client and cache consumer at a time"
)]
async fn late_fill_on_recovered_external_order(claimed: bool) {
    tokio::time::timeout(Duration::from_secs(25), async {
        let peer = Peer::new(None).await;
        let instrument = bootstrap_instrument();
        let (harness, mut client, mut output, _data) =
            bootstrap_consumer(&peer, &instrument, claimed);
        filled_bootstrap(&peer, &instrument, false, [Decimal::ZERO; 2]);
        let claimant = claimed.then(|| bootstrap_ownership(&harness, &instrument, false, true));
        peer.orders.lock().unwrap()["orders"][0]["status"] = "resting".into();
        peer.orders.lock().unwrap()["orders"][0]["initial_count_fp"] = "1.00".into();
        peer.orders.lock().unwrap()["orders"][0]["remaining_count_fp"] = "0.25".into();
        client.start().unwrap();
        harness.register_client(Box::new(client)).unwrap();

        let queued = {
            let mut engine = harness.exec_engine().borrow_mut();
            let client = engine.get_client_adapter_mut(&harness.client_id()).unwrap();
            connect_consuming_accounts(client.as_mut(), &mut output).await
        };

        harness
            .clock()
            .borrow_mut()
            .as_any_mut()
            .downcast_mut::<VirtualClock>()
            .unwrap()
            .set_time(nautilus_core::time::get_atomic_clock_realtime().get_time_ns());
        replay_bootstrap(&queued);
        assert!(
            harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected()
        );
        let id = ClientOrderId::from("order-a");
        assert_eq!(
            harness.cache().borrow().order(&id).unwrap().filled_qty(),
            Quantity::from("0.75")
        );
        let mut canceled = peer.orders.lock().unwrap()["orders"][0].clone();
        canceled["status"] = "canceled".into();
        canceled["remaining_count_fp"] = "0.00".into();
        let canceled_ms = canceled["last_update_time"]
            .as_str()
            .unwrap()
            .parse::<jiff::Timestamp>()
            .unwrap()
            .as_millisecond();
        *peer.order_lookup.lock().unwrap() = Some(canceled.clone());
        *peer.orders.lock().unwrap() = json!({"orders": [canceled], "cursor": ""});

        if let Some(claimant) = claimant {
            let cached = harness.cache().borrow().order(&id).unwrap().clone();
            peer.changes.ack_gate.add_permits(1);

            let cancel = CancelOrder::new(
                cached.trader_id(),
                Some(harness.client_id()),
                claimant,
                instrument.id,
                id,
                cached.venue_order_id(),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            );

            harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .cancel_order(cancel)
                .unwrap();
        } else {
            let mut notification = serde_json::from_str::<Value>(include_str!(
                "../../test_data/websocket_messages.json"
            ))
            .unwrap()["order_canceled_partial"]
                .clone();
            notification["msg"]["last_updated_ts_ms"] = serde_json::json!(canceled_ms);
            *peer.notification.lock().unwrap() = Some(notification);

            peer.notification_ready.notify_one();
        }

        let mut canceled_events = Vec::new();

        loop {
            match output.recv().await.unwrap() {
                ExecutionEvent::Account(state) => {
                    AsyncRunner::handle_exec_event(ExecutionEvent::Account(state));
                    let connected = harness
                        .exec_engine()
                        .borrow()
                        .get_client(&harness.client_id())
                        .unwrap()
                        .is_connected();

                    if connected {
                        break;
                    }
                }
                event => canceled_events.push(event),
            }
        }

        replay_bootstrap(&canceled_events);
        assert_eq!(
            harness.cache().borrow().order(&id).unwrap().status(),
            OrderStatus::Canceled
        );
        let late = peer.fills.lock().unwrap()["fills"][1]["created_time"]
            .as_str()
            .unwrap()
            .to_string();
        let late_ms = late.parse::<jiff::Timestamp>().unwrap().as_millisecond();
        let mut source = peer.orders.lock().unwrap()["orders"][0].clone();
        source["fill_count_fp"] = "1.00".into();
        source["initial_count_fp"] = "1.00".into();
        source["last_update_time"] = late.clone().into();
        *peer.order_lookup.lock().unwrap() = Some(source.clone());
        *peer.orders.lock().unwrap() = json!({"orders": [source], "cursor": ""});
        let mut fill = peer.fills.lock().unwrap()["fills"][1].clone();
        fill["fill_id"] = "fill-c".into();
        fill["count_fp"] = "0.25".into();
        fill["created_time"] = late.clone().into();
        peer.fills.lock().unwrap()["fills"]
            .as_array_mut()
            .unwrap()
            .push(fill);
        peer.positions.lock().unwrap()["market_positions"][0]["position_fp"] = "1.00".into();
        peer.positions.lock().unwrap()["market_positions"][0]["last_updated_ts"] = late.into();
        peer.balance.lock().unwrap()["balance_dollars"] = "0.8500".into();
        let mut notification =
            serde_json::from_str::<Value>(include_str!("../../test_data/websocket_messages.json"))
                .unwrap()["order_late_fill"]
                .clone();
        notification["msg"]["last_updated_ts_ms"] = serde_json::json!(late_ms);
        *peer.notification.lock().unwrap() = Some(notification);

        peer.notification_ready.notify_one();
        let mut queued = Vec::new();

        loop {
            match output.recv().await.unwrap() {
                ExecutionEvent::Account(state) => {
                    AsyncRunner::handle_exec_event(ExecutionEvent::Account(state));
                    let connected = harness
                        .exec_engine()
                        .borrow()
                        .get_client(&harness.client_id())
                        .unwrap()
                        .is_connected();

                    if connected {
                        break;
                    }
                }
                event => queued.push(event),
            }
        }

        replay_bootstrap(&queued);
        let cache = harness.cache();
        let cached = cache.borrow().order(&id).unwrap().clone();
        assert_eq!(cached.filled_qty(), Quantity::from("1.00"));
        assert_eq!(
            cached.trade_ids().into_iter().copied().collect::<Vec<_>>(),
            vec![
                TradeId::from("fill-a"),
                TradeId::from("fill-b"),
                TradeId::from("fill-c")
            ]
        );
        let mut engine = harness.exec_engine().borrow_mut();
        let client = engine.get_client_adapter_mut(&harness.client_id()).unwrap();
        client.disconnect().await.unwrap();
    })
    .await
    .unwrap();
}

#[rstest]
#[case("/portfolio/balance")]
#[case("/portfolio/orders")]
#[case("/portfolio/positions")]
#[tokio::test]
async fn failed_bootstrap_closes_the_started_private_transport(#[case] path: &'static str) {
    tokio::time::timeout(Duration::from_secs(20), async {
        let peer = Peer::new(Some(path)).await;
        let (mut client, _, mut output) = client(&peer);
        assert!(client.connect().await.is_err());
        assert!(!client.is_connected());
        assert!(output.try_recv().is_err());
        assert_eq!(peer.subscriptions.lock().unwrap().len(), 3);
        wait_until_async(
            || async { peer.sessions.load(Ordering::SeqCst) == 0 },
            Duration::from_secs(10),
        )
        .await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn query_account_accepts_authoritative_non_fill_cash_changes_and_rejects_wrong_identity() {
    tokio::time::timeout(Duration::from_secs(12), async {
        let peer = Peer::new(None).await;
        let (mut client, cache, mut output) = client(&peer);
        {
            let connect = client.connect();
            tokio::pin!(connect);

            loop {
                tokio::select! {
                    biased;
                    result = &mut connect => { result.unwrap(); break; }
                    event = output.recv() => { account(event.unwrap(), &cache); }
                }
            }
        }

        let command = QueryAccount::new(
            "TEST-001".into(),
            Some(client.client_id()),
            client.account_id(),
            UUID4::new(),
            UnixNanos::from(432),
            None,
            None,
            None,
        );

        let mut wrong = command.clone();
        wrong.account_id = AccountId::from("KALSHI-OTHER");
        assert!(
            client
                .query_account(wrong)
                .unwrap_err()
                .to_string()
                .contains("identity")
        );
        peer.balance.lock().unwrap()["balance_dollars"] = "2.0002".into();
        client.query_account(command).unwrap();

        loop {
            let state = account(output.recv().await.unwrap(), &cache);
            if state.balances[0].total.as_decimal() == "2.0002".parse().unwrap() {
                assert_eq!(
                    state.balances[0].free.as_decimal(),
                    "2.0002".parse().unwrap()
                );
                break;
            }
        }

        assert!(client.is_connected());
        client.disconnect().await.unwrap();
    })
    .await
    .unwrap();
}

#[rstest]
#[case(false, false)]
#[case(true, false)]
#[case(true, true)]
#[tokio::test]
async fn venue_binding_prevents_a_stale_cached_order_from_overwriting_snapshot_holds(
    #[case] stale: bool,
    #[case] terminal: bool,
) {
    use nautilus_kalshi::http::{
        models::{Event, Field, Market},
        parse::parse_instrument,
    };
    use nautilus_model::{
        enums::{OrderSide, OrderType},
        events::{OrderAccepted, OrderEventAny, OrderPendingCancel},
        identifiers::{ClientOrderId, VenueOrderId},
        instruments::InstrumentAny,
        orders::{Order, builder::OrderTestBuilder},
        types::{Price, Quantity},
    };
    tokio::time::timeout(Duration::from_secs(20), async {
        let peer = Peer::new(None).await;
        peer.balance.lock().unwrap()["balance_dollars"] = "3.0001".into();
        let fixtures: Value = serde_json::from_str(include_str!("../../test_data/instruments.json")).unwrap();
        let mut market: Market = serde_json::from_value(fixtures["definitions"]["live"]["market"].clone()).unwrap();
        let mut event: Event = serde_json::from_value(fixtures["definitions"]["live"]["event"].clone()).unwrap();
        event.exchange_index = Field::Value(3);
        market.exchange_index = Field::Value(3);
        let instrument = parse_instrument(&market, &event, UnixNanos::from(1)).unwrap();
        let (mut client, cache, mut output) = client(&peer);
        cache.borrow_mut().add_instrument(InstrumentAny::BinaryOption(instrument.clone())).unwrap();
        let mut order = OrderTestBuilder::new(OrderType::Limit).instrument_id(instrument.id).trader_id("TEST-001".into()).client_order_id(ClientOrderId::from("client-a")).side(OrderSide::Buy).quantity(if stale { Quantity::from("2.00") } else { Quantity::from("1.00") }).price(if stale { Price::from("0.600100") } else { Price::from("0.300000") }).build();
        order.apply(OrderEventAny::Accepted(OrderAccepted::new(order.trader_id(), order.strategy_id(), instrument.id, order.client_order_id(), VenueOrderId::from("order-a"), client.account_id(), UUID4::new(), if stale { nautilus_core::datetime::try_datetime_to_unix_nanos("2026-10-16T09:09:09Z".parse().unwrap()).unwrap() } else { UnixNanos::from(2) }, UnixNanos::from(3), false, None))).unwrap();
        if terminal {
            order.apply(OrderEventAny::PendingCancel(OrderPendingCancel::new(order.trader_id(), order.strategy_id(), instrument.id, order.client_order_id(), order.account_id(), UUID4::new(), UnixNanos::from(order.ts_last().as_u64()+1), UnixNanos::from(4), false, order.venue_order_id(), None))).unwrap();
        }

        cache.borrow_mut().add_order(order, None, Some(client.client_id()), false).unwrap();
        let sources: Value = serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let mut source = sources["order"]["order"].clone();
        source["ticker"] = instrument.id.symbol.as_str().into();
        source["client_order_id"] = "".into();
        source["exchange_index"] = 3.into();
        source["book_side"] = "bid".into();
        source["outcome_side"] = "yes".into();
        source["fill_count_fp"] = "0.00".into();
        source["remaining_count_fp"] = "2.00".into();
        source["yes_price_dollars"] = "0.6001".into();
        source["no_price_dollars"] = "0.3999".into();
        source["initial_count_fp"] = "2.00".into();
        if stale {
            source["remaining_count_fp"] = "1.00".into();
            source["yes_price_dollars"] = "0.3000".into();
            source["no_price_dollars"] = "0.7000".into();
        }

        if terminal {
            source["status"] = "canceled".into();
            source["remaining_count_fp"] = "0.00".into();
        }

        *peer.orders.lock().unwrap() = json!({"orders": [source], "cursor": ""});

        let mut updates = Vec::new();
        let mut balances = Vec::new();
        {
            let connect = client.connect();
            tokio::pin!(connect);

            loop {
                tokio::select! {
                    biased;
                    result = &mut connect => { result.unwrap(); break; }
                    event = output.recv() => match event.unwrap() {
                        ExecutionEvent::Account(state) => { balances.push(state.balances[0]); account(ExecutionEvent::Account(state), &cache); }
                        ExecutionEvent::Order(OrderEventAny::Updated(event)) => updates.push(event),
                        event => panic!("unexpected event {event:?}"),
                    }
                }
            }
        }

        assert_eq!(updates.len(), usize::from(!stale));

        if !stale {
            assert_eq!(updates[0].quantity, Quantity::from("2.00"));
            assert_eq!(updates[0].price, Some(Price::from("0.600100")));
        }

        let balance = balances.last().unwrap();
        assert_eq!(balance.total.as_decimal(), "3.0001".parse().unwrap());
        assert_eq!(balance.locked.as_decimal(), "1.2002".parse().unwrap());
        assert_eq!(balance.free.as_decimal(), "1.7999".parse().unwrap());
        client.disconnect().await.unwrap();
    }).await.unwrap();
}

#[rstest]
#[case(false, 0)]
#[case(true, 0)]
#[case(false, 1)]
#[case(false, 2)]
#[tokio::test]
async fn persisted_close_and_received_fill_evidence_fence_account_recovery(
    #[case] closed: bool,
    #[case] delay: u8,
) {
    use nautilus_kalshi::http::{
        models::{Event, Field, Market},
        parse::parse_instrument,
    };
    use nautilus_model::{
        data::InstrumentClose,
        enums::{InstrumentCloseType, OrderSide, OrderType},
        events::{OrderAccepted, OrderEventAny},
        instruments::InstrumentAny,
        orders::{Order, builder::OrderTestBuilder},
        types::{Price, Quantity},
    };
    tokio::time::timeout(Duration::from_secs(20), async {
        let mut peer = Peer::new(None).await;
        let delayed = delay != 0;
        if delayed {
            peer.config.ws_timeout_secs = 8;
            peer.balance_gate.forget_permits(peer.balance_gate.available_permits());
            peer.balance_gate.add_permits(2);
        }

        let definitions: Value =
            serde_json::from_str(include_str!("../../test_data/instruments.json")).unwrap();
        let mut market: Market =
            serde_json::from_value(definitions["definitions"]["live"]["market"].clone()).unwrap();
        let mut event: Event =
            serde_json::from_value(definitions["definitions"]["live"]["event"].clone()).unwrap();
        market.exchange_index = Field::Value(3);
        event.exchange_index = Field::Value(3);
        let instrument = parse_instrument(&market, &event, UnixNanos::from(1)).unwrap();
        let (mut client, cache, mut output) = client(&peer);
        cache
            .borrow_mut()
            .add_instrument(InstrumentAny::BinaryOption(instrument.clone()))
            .unwrap();
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id)
            .trader_id("TEST-001".into())
            .client_order_id("client-a".into())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("2.00"))
            .price(Price::from("0.600100"))
            .build();
        order
            .apply(OrderEventAny::Accepted(OrderAccepted::new(
                order.trader_id(),
                order.strategy_id(),
                instrument.id,
                order.client_order_id(),
                "order-a".into(),
                client.account_id(),
                UUID4::new(),
                UnixNanos::from(2),
                UnixNanos::from(3),
                false,
                None,
            )))
            .unwrap();
        cache
            .borrow_mut()
            .add_order(order, None, Some(client.client_id()), false)
            .unwrap();

        if closed {
        cache
            .borrow_mut()
            .add_instrument_close(InstrumentClose::new(
                instrument.id,
                Price::from("1.000000"),
                InstrumentCloseType::ContractExpired,
                UnixNanos::from(100),
                UnixNanos::from(101),
            ))
            .unwrap();
        }

        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let mut source = fixtures["order"]["order"].clone();
        source["ticker"] = instrument.id.symbol.as_str().into();
        source["client_order_id"] = "client-a".into();
        source["order_id"] = "order-a".into();
        source["exchange_index"] = 3.into();
        source["book_side"] = "bid".into();
        source["outcome_side"] = "yes".into();
        source["status"] = "canceled".into();
        source["fill_count_fp"] = "0.75".into();
        source["remaining_count_fp"] = "0.00".into();
        source["yes_price_dollars"] = "0.6001".into();
        source["no_price_dollars"] = "0.3999".into();
        source["initial_count_fp"] = "2.00".into();
        let mut fill = fixtures["fills"]["fills"][0].clone();
        fill["ticker"] = instrument.id.symbol.as_str().into();
        fill["market_ticker"] = instrument.id.symbol.as_str().into();
        fill["order_id"] = "order-a".into();
        fill["exchange_index"] = 3.into();
        fill["book_side"] = "bid".into();
        fill["outcome_side"] = "yes".into();
        fill["count_fp"] = "0.75".into();
        fill["yes_price_dollars"] = "0.6001".into();
        fill["no_price_dollars"] = "0.3999".into();
        let mut position = fixtures["positions"]["market_positions"][0].clone();
        position["ticker"] = instrument.id.symbol.as_str().into();
        position["exchange_index"] = 3.into();
        position["position_fp"] = "0.75".into();
        *peer.orders.lock().unwrap() = json!({"orders": [source], "cursor": ""});
        *peer.fills.lock().unwrap() = json!({"fills": [fill], "cursor": ""});
        *peer.positions.lock().unwrap() = json!({"market_positions": [position], "event_positions": [], "cursor": ""});
        let eventual = if delayed {
            let orders = peer.orders.lock().unwrap().clone();
            let fills = peer.fills.lock().unwrap().clone();
            let positions = peer.positions.lock().unwrap().clone();
            let mut initial = orders.clone();
            initial["orders"][0]["fill_count_fp"] = "0.00".into();
            *peer.orders.lock().unwrap() = initial;
            *peer.fills.lock().unwrap() = fixtures["empty_fills"].clone();
            *peer.positions.lock().unwrap() = fixtures["empty_positions"].clone();
            let mut notice = fills["fills"][0].clone();
            notice["trade_id"] = notice["fill_id"].clone();
            notice["subaccount"] = 0.into();
            notice["fee_cost"] = "malformed".into();

            let notification = if delay == 2 {
                let position = &positions["market_positions"][0];
                let mut notification = serde_json::from_str::<Value>(include_str!("../../test_data/websocket_messages.json")).unwrap()["position_notice"].clone();
                notification["msg"]["market_ticker"] = serde_json::json!(position["ticker"]);
                notification["msg"]["position_fp"] = serde_json::json!(position["position_fp"]);
                notification["msg"]["realized_pnl_dollars"] = serde_json::json!((position["realized_pnl_dollars"].as_str().unwrap().parse::<Decimal>().unwrap() - position["fees_paid_dollars"].as_str().unwrap().parse::<Decimal>().unwrap()).to_string());
                notification["msg"]["fees_paid_dollars"] = serde_json::json!(position["fees_paid_dollars"]);
                notification
            } else {json!({"type":"fill", "sid":0, "msg":notice})};

            *peer.notification.lock().unwrap() = Some(notification);

            Some((orders, fills, positions))
        } else { None };

        if !closed {
            let mut fills = Vec::new();
            let mut account_seen = false;
            let mut history_reads_before = 0;

            // Incomplete passes report cash without marking a recovered session
            let held = |event: ExecutionEvent| match event {
                ExecutionEvent::Account(state) if state.info.is_none() => {}
                // A position-only notice does not identify the order, so its close is not held
                ExecutionEvent::Order(event @ OrderEventAny::Canceled(_)) if delay == 2 => {
                    cache.borrow_mut().update_order(&event).unwrap();
                }
                event => panic!("execution escaped before notified fill became available: {event:?}"),
            };

            {
                let connect = client.connect();
                tokio::pin!(connect);

                if let Some((orders, source_fills, positions)) = eventual {
                    for reads in [3, 4] {
                        loop {
                            let observed = peer.balance_read.notified();
                            if peer.balance_reads.load(Ordering::SeqCst) == reads { break; }
                            tokio::select! {
                                biased;
                                result = &mut connect => panic!("connect covered an unavailable notified fill: {result:?}"),
                                event = output.recv() => held(event.unwrap()),
                                () = observed => {},
                            }
                        }

                        if reads == 3 {
                            // The notice can reach recovery before or during the first collection
                            history_reads_before = peer.history_position_reads.load(Ordering::SeqCst);
                            peer.balance_gate.add_permits(1);
                        }
                    }

                    while let Ok(event) = output.try_recv() {
                        held(event);
                    }

                    *peer.orders.lock().unwrap() = orders;
                    *peer.fills.lock().unwrap() = source_fills;
                    *peer.positions.lock().unwrap() = positions;
                    peer.balance_gate.add_permits(tokio::sync::Semaphore::MAX_PERMITS);
                }

                loop {
                    tokio::select! {
                        biased;
                        result = &mut connect => {result.unwrap(); break;}
                        event = output.recv() => match event.unwrap() {
                            ExecutionEvent::Account(state) => {
                                if delayed && state.info.is_some() { assert_eq!(fills.len(), 1, "account recovery overtook notified fill"); }
                                account_seen = true;
                                account(ExecutionEvent::Account(state), &cache);
                            }
                            ExecutionEvent::Order(event) => {
                                if let OrderEventAny::Filled(fill) = &event {fills.push(fill.clone());}
                                cache.borrow_mut().update_order(&event).unwrap();
                            }
                            ExecutionEvent::Report(_) => {},
                            event => panic!("unexpected event {event:?}"),
                        }
                    }
                }
            }

            assert!(account_seen);
            assert_eq!(peer.history_position_reads.load(Ordering::SeqCst) - history_reads_before, usize::from(delay == 2), "only an uncovered position notice needs settled-history coverage for a flat cached scope after the first collection");
            assert_eq!(fills.len(), 1);
            assert_eq!(fills[0].trade_id.as_str(), fixtures["fills"]["fills"][0]["fill_id"].as_str().unwrap());
            assert_eq!(fills[0].last_qty, Quantity::from("0.75"));
            assert!(client.is_connected());
            client.disconnect().await.unwrap();
            return;
        }

        let result = client.connect().await;
        assert!(output.try_recv().is_err(), "late fill escaped cached-close protection");
        assert!(result.unwrap_err().to_string().contains("bootstrap timed out"));
        assert!(!client.is_connected());
        assert_eq!(
            cache
                .borrow()
                .order_ref(&"client-a".into())
                .unwrap()
                .filled_qty(),
            Quantity::from("0.00")
        );
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn unknown_filled_order_recovers_from_flat_without_cached_command_metadata() {
    use nautilus_common::messages::ExecutionReport;
    use nautilus_kalshi::http::{
        models::{Event, Field, Market},
        parse::parse_instrument,
    };
    use nautilus_model::{
        enums::OrderStatus,
        types::{Price, Quantity},
    };

    tokio::time::timeout(Duration::from_secs(15), async {
        let peer = Peer::new(None).await;
        let definitions: Value = serde_json::from_str(include_str!("../../test_data/instruments.json")).unwrap();
        let mut market: Market = serde_json::from_value(definitions["definitions"]["live"]["market"].clone()).unwrap();
        let mut event: Event = serde_json::from_value(definitions["definitions"]["live"]["event"].clone()).unwrap();
        market.exchange_index = Field::Value(3);
        event.exchange_index = Field::Value(3);
        let instrument = parse_instrument(&market, &event, UnixNanos::from(1)).unwrap();
        let (mut client, cache, mut output) = client(&peer);
        cache.borrow_mut().add_instrument(instrument.clone().into()).unwrap();
        let fixtures: Value = serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let now = jiff::Timestamp::now().to_string();
        let mut source = fixtures["order"]["order"].clone();
        source["ticker"] = instrument.id.symbol.as_str().into();
        source["client_order_id"] = "".into();
        source["exchange_index"] = 3.into();
        source["book_side"] = "bid".into();
        source["outcome_side"] = "yes".into();
        source["status"] = "executed".into();
        source["fill_count_fp"] = "0.75".into();
        source["remaining_count_fp"] = "0.00".into();
        source["yes_price_dollars"] = "0.6001".into();
        source["no_price_dollars"] = "0.3999".into();
        source["last_update_time"] = now.clone().into();
        let mut fill = fixtures["fills"]["fills"][0].clone();
        fill["ticker"] = instrument.id.symbol.as_str().into();
        fill["market_ticker"] = instrument.id.symbol.as_str().into();
        fill["exchange_index"] = 3.into();
        fill["book_side"] = "bid".into();
        fill["outcome_side"] = "yes".into();
        fill["count_fp"] = "0.75".into();
        fill["yes_price_dollars"] = "0.6001".into();
        fill["no_price_dollars"] = "0.3999".into();
        fill["created_time"] = now.clone().into();
        let mut position = fixtures["positions"]["market_positions"][0].clone();
        position["ticker"] = instrument.id.symbol.as_str().into();
        position["exchange_index"] = 3.into();
        position["position_fp"] = "0.75".into();
        position["last_updated_ts"] = now.into();
        *peer.orders.lock().unwrap() = json!({"orders": [source], "cursor": ""});
        *peer.fills.lock().unwrap() = json!({"fills": [fill], "cursor": ""});
        *peer.positions.lock().unwrap() = json!({"market_positions": [position], "event_positions": [], "cursor": ""});

        let mut fills = Vec::new();
        let mut statuses = Vec::new();
        {
            let connect = client.connect();
            tokio::pin!(connect);

            loop {
                tokio::select! {
                    biased;
                    result = &mut connect => { result.unwrap(); break; }
                    event = output.recv() => match event.unwrap() {
                        ExecutionEvent::Account(state) => { account(ExecutionEvent::Account(state), &cache); }
                        ExecutionEvent::Report(ExecutionReport::Fill(fill)) => fills.push(fill),
                        ExecutionEvent::Report(ExecutionReport::OrderWithFills(report, fills)) => {
                            assert!(fills.is_empty()); statuses.push(report);
                        }
                        ExecutionEvent::Report(ExecutionReport::Position(report)) => assert_eq!(report.signed_decimal_qty, Decimal::new(75, 2)),
                        event => panic!("unexpected event {event:?}"),
                    }
                }
            }
        }

        assert_eq!(fills.len(), 1);
        assert_eq!(fills[0].trade_id.as_str(), "fill-a");
        assert_eq!(fills[0].client_order_id.unwrap().as_str(), "order-a");
        assert_eq!(fills[0].last_qty, Quantity::from("0.75"));
        assert_eq!(fills[0].last_px, Price::from("0.600100"));
        assert_eq!(fills[0].commission.as_decimal(), Decimal::new(1, 6));
        assert_eq!(statuses.len(), 2);
        assert_eq!(statuses[0].order_status, OrderStatus::Accepted);
        assert_eq!(statuses[0].filled_qty, Quantity::from("0.00"));
        assert_eq!(statuses[1].order_status, OrderStatus::Filled);
        assert_eq!(statuses[1].filled_qty, Quantity::from("0.75"));
        assert!(client.is_connected());
        client.disconnect().await.unwrap();
    }).await.unwrap();
}

#[rstest]
#[case(false, false, false, false)]
#[case(true, false, true, false)]
#[case(false, false, true, true)]
#[case(false, true, false, false)]
#[tokio::test]
async fn startup_reconciliation_preserves_exact_execution(
    #[case] short: bool,
    #[case] owned: bool,
    #[case] claimed: bool,
    #[case] retained: bool,
    #[values("0", "0.01", "0.000001")] fee: &str,
) {
    let fee = fee.parse::<Decimal>().unwrap();
    reconcile_bootstrap(short, owned, claimed, retained, [fee, fee * Decimal::TWO]).await;
}

#[rstest]
#[case(true)]
#[case(false)]
#[tokio::test]
async fn startup_rejects_missing_fills_or_opening_exposure(#[case] missing_fill: bool) {
    tokio::time::timeout(Duration::from_secs(15), async {
        let peer = Peer::new(None).await;
        let instrument = bootstrap_instrument();
        let (harness, mut client, mut output, _data) =
            bootstrap_consumer(&peer, &instrument, false);
        filled_bootstrap(&peer, &instrument, false, [Decimal::ZERO; 2]);
        if missing_fill {
            peer.fills.lock().unwrap()["fills"]
                .as_array_mut()
                .unwrap()
                .pop();
        } else {
            peer.positions.lock().unwrap()["market_positions"][0]["position_fp"] = "1.75".into();
        }

        let error = client.connect().await.unwrap_err();

        if missing_fill {
            assert!(error.to_string().contains("bootstrap timed out"), "{error}");
        } else {
            assert_eq!(
                error.to_string(),
                "KALSHI_OPENING_CONTEXT_REQUIRED: position cycle lacks cached opening authority; restore complete cached orders and positions"
            );
        }

        assert!(!client.is_connected());
        assert!(output.try_recv().is_err());
        assert!(
            harness
                .cache()
                .borrow()
                .account(&harness.account_id())
                .is_none()
        );
        assert!(
            harness
                .cache()
                .borrow()
                .orders(None, None, None, None, None)
                .is_empty()
        );
        assert!(
            harness
                .cache()
                .borrow()
                .positions(None, None, None, None, None)
                .is_empty()
        );
    })
    .await
    .unwrap();
}

#[allow(
    clippy::await_holding_refcell_ref,
    reason = "single-threaded test harness drives one client and cache consumer at a time"
)]
#[tokio::test]
async fn startup_recovers_resting_external_order_for_mass_status() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let peer = Peer::new(None).await;
        peer.balance.lock().unwrap()["balance_dollars"] = "3.0001".into();
        let instrument = bootstrap_instrument();
        resting_bootstrap(&peer, &instrument);
        let (harness, mut client, mut output, _data) =
            bootstrap_consumer(&peer, &instrument, false);
        client.start().unwrap();
        harness.register_client(Box::new(client)).unwrap();

        let queued = {
            let mut engine = harness.exec_engine().borrow_mut();
            let client = engine.get_client_adapter_mut(&harness.client_id()).unwrap();
            connect_consuming_accounts(client.as_mut(), &mut output).await
        };

        replay_bootstrap(&queued);
        assert!(
            harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected()
        );
        let id = ClientOrderId::from("order-a");
        let cache = harness.cache();
        let cached = cache.borrow().order(&id).unwrap().clone();
        assert_eq!(cached.venue_order_id(), Some(VenueOrderId::from("order-a")));
        assert_eq!(cached.strategy_id(), StrategyId::external());
        assert_eq!(cached.status(), OrderStatus::Accepted);
        assert_eq!(cached.quantity(), Quantity::from("2.00"));
        assert_eq!(cached.filled_qty(), Quantity::from("0.00"));
        assert_eq!(cached.price(), Some(Price::from("0.600100")));
        assert_eq!(cached.time_in_force(), TimeInForce::Gtc);
        assert!(!cached.is_post_only());
        assert!(!cached.is_reduce_only());
        let mass = harness
            .exec_engine()
            .borrow()
            .get_client(&harness.client_id())
            .unwrap()
            .generate_mass_status(Some(60))
            .await
            .unwrap()
            .unwrap();
        assert!(mass.reports_complete());
        assert_eq!(mass.order_reports().len(), 1);
        assert!(mass.fill_reports().is_empty());
        assert!(mass.position_reports().is_empty());
        let report = &mass.order_reports()[&VenueOrderId::from("order-a")];
        assert_eq!(report.client_order_id, Some(id));
        assert_eq!(report.order_status, OrderStatus::Accepted);
        assert_eq!(report.quantity, Quantity::from("2.00"));
        assert_eq!(report.filled_qty, Quantity::from("0.00"));
        assert_eq!(report.price, Some(Price::from("0.600100")));
        assert_eq!(cache.borrow().client_id(&id), Some(&harness.client_id()));
        peer.changes.ack_gate.add_permits(1);

        let cancel = CancelOrder::new(
            cached.trader_id(),
            Some(harness.client_id()),
            cached.strategy_id(),
            cached.instrument_id(),
            id,
            cached.venue_order_id(),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );

        harness
            .exec_engine()
            .borrow()
            .get_client(&harness.client_id())
            .unwrap()
            .cancel_order(cancel)
            .unwrap();

        loop {
            let connected = harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected();

            if cache.borrow().order(&id).unwrap().status() == OrderStatus::Canceled && connected {
                break;
            }

            let event = output.recv().await.unwrap();
            AsyncRunner::handle_exec_event(event);
        }

        assert_eq!(peer.changes.writes.lock().unwrap().len(), 1);
        assert!(peer.orders.lock().unwrap()["orders"][0]["status"] == "canceled");
        let mut engine = harness.exec_engine().borrow_mut();
        let client = engine.get_client_adapter_mut(&harness.client_id()).unwrap();
        client.disconnect().await.unwrap();
    })
    .await
    .unwrap();
}

#[allow(
    clippy::await_holding_refcell_ref,
    reason = "single-threaded test harness drives one client and cache consumer at a time"
)]
#[tokio::test]
async fn startup_filtering_omits_unclaimed_resting_order() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let peer = Peer::new(None).await;
        peer.balance.lock().unwrap()["balance_dollars"] = "3.0001".into();
        let instrument = bootstrap_instrument();
        resting_bootstrap(&peer, &instrument);
        let (harness, mut client, mut output, _data) = bootstrap_consumer(&peer, &instrument, true);
        client.start().unwrap();
        harness.register_client(Box::new(client)).unwrap();

        let queued = {
            let mut engine = harness.exec_engine().borrow_mut();
            let client = engine.get_client_adapter_mut(&harness.client_id()).unwrap();
            connect_consuming_accounts(client.as_mut(), &mut output).await
        };

        replay_bootstrap(&queued);
        assert!(
            harness
                .cache()
                .borrow()
                .orders(None, None, None, None, None)
                .is_empty()
        );
        let mass = harness
            .exec_engine()
            .borrow()
            .get_client(&harness.client_id())
            .unwrap()
            .generate_mass_status(Some(60))
            .await
            .unwrap()
            .unwrap();
        assert!(!mass.reports_complete());
        assert!(mass.order_reports().is_empty());
        assert!(mass.fill_reports().is_empty());
        assert!(mass.position_reports().is_empty());
        assert!(
            harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected()
        );
        let mut canceled = peer.orders.lock().unwrap()["orders"][0].clone();
        canceled["status"] = "canceled".into();
        canceled["remaining_count_fp"] = "0.00".into();
        canceled["last_update_time"] = jiff::Timestamp::now().to_string().into();
        let canceled_ms = canceled["last_update_time"]
            .as_str()
            .unwrap()
            .parse::<jiff::Timestamp>()
            .unwrap()
            .as_millisecond();
        *peer.order_lookup.lock().unwrap() = Some(canceled.clone());
        *peer.orders.lock().unwrap() = json!({"orders": [canceled], "cursor": ""});
        let mut notification =
            serde_json::from_str::<Value>(include_str!("../../test_data/websocket_messages.json"))
                .unwrap()["order_canceled_unfilled"]
                .clone();
        notification["msg"]["last_updated_ts_ms"] = serde_json::json!(canceled_ms);
        *peer.notification.lock().unwrap() = Some(notification);

        peer.notification_ready.notify_one();
        let mut queued = Vec::new();

        loop {
            match output.recv().await.unwrap() {
                ExecutionEvent::Account(state) => {
                    AsyncRunner::handle_exec_event(ExecutionEvent::Account(state));
                    let connected = harness
                        .exec_engine()
                        .borrow()
                        .get_client(&harness.client_id())
                        .unwrap()
                        .is_connected();

                    if connected {
                        break;
                    }
                }
                event => queued.push(event),
            }
        }

        replay_bootstrap(&queued);
        let mass = harness
            .exec_engine()
            .borrow()
            .get_client(&harness.client_id())
            .unwrap()
            .generate_mass_status(Some(60))
            .await
            .unwrap()
            .unwrap();
        assert!(!mass.reports_complete());
        assert!(mass.order_reports().is_empty());
        assert!(mass.fill_reports().is_empty());
        assert!(
            harness
                .cache()
                .borrow()
                .orders(None, None, None, None, None)
                .is_empty()
        );
        let mut engine = harness.exec_engine().borrow_mut();
        let client = engine.get_client_adapter_mut(&harness.client_id()).unwrap();
        client.disconnect().await.unwrap();
    })
    .await
    .unwrap();
}

#[allow(
    clippy::await_holding_refcell_ref,
    reason = "single-threaded test harness connects one client while applying cached accounts"
)]
#[tokio::test]
async fn startup_claimed_amend_rejects_newer_private_terms() {
    tokio::time::timeout(Duration::from_secs(18), async {
        let peer = Peer::with_timeout(None, 10).await;
        peer.market.lock().unwrap()["open_time"] = "2020-01-01T00:00:00Z".into();
        peer.market.lock().unwrap()["close_time"] = "2100-01-01T00:00:00Z".into();
        peer.balance.lock().unwrap()["balance_dollars"] = "3.0001".into();
        let instrument = bootstrap_instrument();
        resting_bootstrap(&peer, &instrument);
        let (harness, mut client, mut output, _data) = bootstrap_consumer(&peer, &instrument, true);
        let claimant = bootstrap_ownership(&harness, &instrument, false, true);
        client.start().unwrap();
        harness.register_client(Box::new(client)).unwrap();

        let queued = {
            let mut engine = harness.exec_engine().borrow_mut();
            let client = engine.get_client_adapter_mut(&harness.client_id()).unwrap();
            connect_consuming_accounts(client.as_mut(), &mut output).await
        };

        replay_bootstrap(&queued);
        let id = ClientOrderId::from("order-a");
        let cached = harness.cache().borrow().order(&id).unwrap().clone();
        let session = harness
            .cache()
            .borrow()
            .account(&harness.account_id())
            .unwrap()
            .last_event()
            .unwrap()
            .info;
        {
            let mut rows = peer.orders.lock().unwrap();
            rows["orders"][0]["yes_price_dollars"] = "0.5500".into();
            rows["orders"][0]["no_price_dollars"] = "0.4500".into();
            rows["orders"][0]["last_update_time"] = jiff::Timestamp::now().to_string().into();
        }

        let mut notice =
            serde_json::from_str::<Value>(include_str!("../../test_data/websocket_messages.json"))
                .unwrap()["order_native"]
                .clone();
        notice["msg"]["order_id"] = "order-a".into();
        *peer.notification.lock().unwrap() = Some(notice);
        peer.notification_ready.notify_one();
        let mut recovered = Vec::new();

        loop {
            let event = output.recv().await.unwrap();
            let observed = matches!(&event, ExecutionEvent::Account(account) if account.info != session);
            recovered.push(event);

            if observed {
                break;
            }
        }

        assert_eq!(harness.cache().borrow().order(&id).unwrap().price(), cached.price());
        let command_id = native_modify(&harness, &cached, None, Some(Price::from("0.500000")));
        native_dispatch(recovered);

        let rejected = loop {
            let _ = harness.exec_engine().borrow().get_client(&harness.client_id()).unwrap().is_connected();
            let event = tokio::select! {
                () = peer.changes.written.notified() => panic!("claimed stale terms reached the venue"),
                event = output.recv() => event.unwrap(),
            };

            if let ExecutionEvent::Order(OrderEventAny::ModifyDenied(rejected)) = &event {
                let rejected = *rejected;
                AsyncRunner::handle_exec_event(event);
                break rejected;
            }

            AsyncRunner::handle_exec_event(event);
        };

        assert_eq!(rejected.strategy_id, claimant);
        assert_eq!(rejected.causation_id, Some(command_id));
        assert_eq!(rejected.client_order_id, id);
        assert_eq!(rejected.reason.as_str(), "VALIDATION_FAILED: Kalshi order changed before admission");
        assert_eq!(peer.changes.writes.lock().unwrap().len(), 0);
        let current = harness.cache().borrow().order(&id).unwrap().clone();
        assert_eq!(current.strategy_id(), claimant);
        assert_eq!(current.price(), Some(Price::from("0.550000")));
        assert_eq!(current.quantity(), cached.quantity());
        assert_eq!(current.filled_qty(), cached.filled_qty());
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn startup_claimed_resting_order_cancels_with_claimant() {
    claimed_resting_order_cancels_with_claimant(false).await;
}

#[tokio::test]
async fn startup_claimed_resting_order_cancel_all_with_claimant() {
    claimed_resting_order_cancels_with_claimant(true).await;
}

#[allow(
    clippy::await_holding_refcell_ref,
    reason = "single-threaded test harness drives one client and cache consumer at a time"
)]
#[tokio::test]
async fn startup_claimed_resting_order_cancel_rejection_preserves_claimant() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let peer = Peer::with_timeout(None, 10).await;
        peer.balance.lock().unwrap()["balance_dollars"] = "3.0001".into();
        let instrument = bootstrap_instrument();
        resting_bootstrap(&peer, &instrument);
        let (harness, mut client, mut output, _data) = bootstrap_consumer(&peer, &instrument, true);
        let claimant = bootstrap_ownership(&harness, &instrument, false, true);
        client.start().unwrap();
        harness.register_client(Box::new(client)).unwrap();

        let queued = {
            let mut engine = harness.exec_engine().borrow_mut();
            let client = engine.get_client_adapter_mut(&harness.client_id()).unwrap();
            connect_consuming_accounts(client.as_mut(), &mut output).await
        };

        replay_bootstrap(&queued);
        let id = ClientOrderId::from("order-a");
        let cached = harness.cache().borrow().order(&id).unwrap().clone();
        assert_eq!(cached.strategy_id(), claimant);
        let now = nautilus_core::time::get_atomic_clock_realtime().get_time_ns();
        let command_id = UUID4::new();

        let pending = OrderPendingCancel::new(
            cached.trader_id(),
            claimant,
            instrument.id,
            id,
            Some(harness.account_id()),
            UUID4::new(),
            now,
            now,
            false,
            cached.venue_order_id(),
            Some(command_id),
        );

        AsyncRunner::handle_exec_event(ExecutionEvent::Order(OrderEventAny::PendingCancel(
            pending,
        )));
        *peer.changes.mode.lock().unwrap() = "reject".into();

        let cancel = CancelOrder::new(
            cached.trader_id(),
            Some(harness.client_id()),
            claimant,
            instrument.id,
            id,
            cached.venue_order_id(),
            command_id,
            UnixNanos::default(),
            None,
            None,
            None,
        );

        harness
            .exec_engine()
            .borrow()
            .get_client(&harness.client_id())
            .unwrap()
            .cancel_order(cancel)
            .unwrap();
        peer.changes.written.notified().await;
        let newer = jiff::Timestamp::now();
        let newer_ms = newer.as_millisecond();
        let newer_ns = nautilus_core::datetime::try_datetime_to_unix_nanos(newer).unwrap();
        peer.orders.lock().unwrap()["orders"][0]["fill_count_fp"] = "0.25".into();
        peer.orders.lock().unwrap()["orders"][0]["remaining_count_fp"] = "1.75".into();
        peer.orders.lock().unwrap()["orders"][0]["last_update_time"] = newer.to_string().into();
        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let mut fill = fixtures["fills"]["fills"][0].clone();
        fill["fill_id"] = "fill-c".into();
        fill["order_id"] = "order-a".into();
        fill["ticker"] = instrument.id.symbol.as_str().into();
        fill["market_ticker"] = instrument.id.symbol.as_str().into();
        fill["book_side"] = "bid".into();
        fill["outcome_side"] = "yes".into();
        fill["count_fp"] = "0.25".into();
        fill["yes_price_dollars"] = "0.6001".into();
        fill["no_price_dollars"] = "0.3999".into();
        fill["created_time"] = newer.to_string().into();
        fill["fee_cost"] = "0.000075".into();
        *peer.fills.lock().unwrap() = json!({"fills": [fill], "cursor": ""});
        let mut position = fixtures["positions"]["market_positions"][0].clone();
        position["ticker"] = instrument.id.symbol.as_str().into();
        position["position_fp"] = "0.25".into();
        position["last_updated_ts"] = newer.to_string().into();
        *peer.positions.lock().unwrap() =
            json!({"market_positions": [position], "event_positions": [], "cursor": ""});
        peer.balance.lock().unwrap()["balance_dollars"] = "2.8500".into();
        let mut notification =
            serde_json::from_str::<Value>(include_str!("../../test_data/websocket_messages.json"))
                .unwrap()["order_newer_fill"]
                .clone();
        notification["msg"]["last_updated_ts_ms"] = serde_json::json!(newer_ms);
        *peer.notification.lock().unwrap() = Some(notification);

        peer.notification_ready.notify_one();
        let mut queued = Vec::new();

        loop {
            match output.recv().await.unwrap() {
                ExecutionEvent::Account(state) => {
                    AsyncRunner::handle_exec_event(ExecutionEvent::Account(state));
                    let events = std::mem::take(&mut queued);
                    replay_bootstrap(&events);

                    if harness.cache().borrow().order(&id).unwrap().ts_last() == newer_ns {
                        break;
                    }
                }
                event => queued.push(event),
            }
        }

        peer.changes.ack_gate.add_permits(1);

        let rejected = loop {
            let event = output.recv().await.unwrap();
            if let ExecutionEvent::Order(OrderEventAny::CancelRejected(rejected)) = event {
                AsyncRunner::handle_exec_event(ExecutionEvent::Order(
                    OrderEventAny::CancelRejected(rejected),
                ));
                break rejected;
            }

            AsyncRunner::handle_exec_event(event);
        };

        assert_eq!(rejected.client_order_id, id);
        assert_eq!(rejected.strategy_id, claimant);
        assert_eq!(rejected.causation_id, Some(command_id));
        assert_eq!(rejected.venue_order_id, cached.venue_order_id());
        assert_eq!(
            rejected.ts_event,
            nautilus_core::datetime::try_datetime_to_unix_nanos(newer).unwrap()
        );
        assert_eq!(
            harness.cache().borrow().order(&id).unwrap().ts_last(),
            rejected.ts_event
        );
        assert_eq!(
            harness.cache().borrow().order(&id).unwrap().status(),
            OrderStatus::PartiallyFilled
        );
        let mut engine = harness.exec_engine().borrow_mut();
        let client = engine.get_client_adapter_mut(&harness.client_id()).unwrap();
        client.disconnect().await.unwrap();
    })
    .await
    .unwrap();
}

#[allow(
    clippy::await_holding_refcell_ref,
    reason = "single-threaded test harness drives one client and cache consumer at a time"
)]
async fn claimed_resting_order_cancels_with_claimant(cancel_all: bool) {
    tokio::time::timeout(Duration::from_secs(15), async {
        let peer = Peer::new(None).await;
        peer.balance.lock().unwrap()["balance_dollars"] = "3.0001".into();
        let instrument = bootstrap_instrument();
        resting_bootstrap(&peer, &instrument);
        let (harness, mut client, mut output, _data) = bootstrap_consumer(&peer, &instrument, true);
        let claimant = bootstrap_ownership(&harness, &instrument, false, true);
        client.start().unwrap();
        harness.register_client(Box::new(client)).unwrap();

        let queued = {
            let mut engine = harness.exec_engine().borrow_mut();
            let client = engine.get_client_adapter_mut(&harness.client_id()).unwrap();
            connect_consuming_accounts(client.as_mut(), &mut output).await
        };

        replay_bootstrap(&queued);
        let id = ClientOrderId::from("order-a");
        let cached = harness.cache().borrow().order(&id).unwrap().clone();
        assert_eq!(cached.strategy_id(), claimant);
        assert_eq!(cached.status(), OrderStatus::Accepted);
        assert_eq!(cached.venue_order_id(), Some(VenueOrderId::from("order-a")));

        if cancel_all {
            peer.batches.ack_gate.add_permits(1);

            let cancel = CancelAllOrders::new(
                cached.trader_id(),
                Some(harness.client_id()),
                claimant,
                instrument.id,
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            );

            harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .cancel_all_orders(cancel)
                .unwrap();
        } else {
            peer.changes.ack_gate.add_permits(1);

            let cancel = CancelOrder::new(
                cached.trader_id(),
                Some(harness.client_id()),
                claimant,
                instrument.id,
                id,
                cached.venue_order_id(),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            );

            harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .cancel_order(cancel)
                .unwrap();
        }

        loop {
            let connected = harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected();

            if harness.cache().borrow().order(&id).unwrap().status() == OrderStatus::Canceled
                && connected
            {
                break;
            }

            let event = output.recv().await.unwrap();
            AsyncRunner::handle_exec_event(event);
        }

        if cancel_all {
            assert_eq!(peer.batches.writes.lock().unwrap().len(), 1);
        } else {
            assert_eq!(peer.changes.writes.lock().unwrap().len(), 1);
        }

        assert!(peer.orders.lock().unwrap()["orders"][0]["status"] == "canceled");
        let mut engine = harness.exec_engine().borrow_mut();
        let client = engine.get_client_adapter_mut(&harness.client_id()).unwrap();
        client.disconnect().await.unwrap();
    })
    .await
    .unwrap();
}

#[allow(
    clippy::await_holding_refcell_ref,
    reason = "single-threaded test harness drives one client and cache consumer at a time"
)]
#[tokio::test]
async fn startup_retries_cached_position_mismatch() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut peer = Peer::with_timeout(None, 10).await;
        peer.config.ws_timeout_secs = 10;
        let instrument = bootstrap_instrument();
        let (harness, mut client, mut output, _data) =
            bootstrap_consumer(&peer, &instrument, false);
        bootstrap_opening_position(&harness, &instrument, OrderSide::Buy, "OPEN-001".into());
        filled_bootstrap(&peer, &instrument, false, [Decimal::ZERO; 2]);
        peer.positions.lock().unwrap()["market_positions"][0]["position_fp"] = "0.25".into();
        let positions = Arc::clone(&peer.positions);
        let position_read = Arc::clone(&peer.position_read);
        let update = tokio::spawn(async move {
            position_read.notified().await;
            positions.lock().unwrap()["market_positions"][0]["position_fp"] = "1.00".into();
        });

        client.start().unwrap();
        harness.register_client(Box::new(client)).unwrap();

        let queued = {
            let mut engine = harness.exec_engine().borrow_mut();
            let client = engine.get_client_adapter_mut(&harness.client_id()).unwrap();
            connect_consuming_accounts(client.as_mut(), &mut output).await
        };

        replay_bootstrap(&queued);
        assert!(
            harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected()
        );
        update.await.unwrap();
        let mut engine = harness.exec_engine().borrow_mut();
        let client = engine.get_client_adapter_mut(&harness.client_id()).unwrap();
        client.disconnect().await.unwrap();
    })
    .await
    .unwrap();
}

#[rstest]
#[case::older_balance(true)]
#[case::same_second(false)]
#[tokio::test]
async fn cold_recovery_applies_fills_that_land_during_collection(#[case] stale: bool) {
    tokio::time::timeout(Duration::from_secs(15), async {
        let mut peer = Peer::with_timeout(None, 10).await;
        peer.config.ws_timeout_secs = 10;
        peer.market.lock().unwrap()["close_time"] = "2100-01-01T00:00:00Z".into();
        peer.limits.lock().unwrap()["usage_tier"] = "expert".into();
        let instrument = bootstrap_instrument();
        let (harness, mut client, mut output, _data) =
            bootstrap_consumer(&peer, &instrument, false);
        peer.cutoff_gate
            .forget_permits(peer.cutoff_gate.available_permits());

        let mut fills = Vec::new();
        let total = Money::from_decimal_exact(dec("0.5501"), Currency::USD()).unwrap();
        let balances = vec![AccountBalance::new(total, Money::zero(Currency::USD()), total)];

        {
            let connect = client.connect();
            tokio::pin!(connect);
            tokio::select! {
                result = &mut connect => panic!("connect returned before collection: {result:?}"),
                () = peer.cutoff_read.notified() => {},
            }

            let empty = peer.positions.lock().unwrap().clone();
            let fill_second = filled_cash_bootstrap(&peer, &instrument);
            let balance_second = fill_second + i64::from(stale);
            if stale {
                peer.balance.lock().unwrap()["updated_ts"] = (fill_second - 1).into();
                peer.cutoff_gate.add_permits(1);

                tokio::select! {
                    biased;
                    result = &mut connect => panic!("connect completed with stale cash: {result:?}"),
                    event = output.recv() => panic!("stale cash recovery emitted an event: {event:?}"),
                    () = peer.cutoff_read.notified() => {},
                }
                assert_eq!(peer.balance_reads.load(Ordering::SeqCst), 3);

                let orders = std::mem::replace(&mut *peer.orders.lock().unwrap(), json!({"orders": [], "cursor": ""}));
                let fills = std::mem::replace(&mut *peer.fills.lock().unwrap(), json!({"fills": [], "cursor": ""}));
                let positions = std::mem::replace(&mut *peer.positions.lock().unwrap(), empty);
                peer.balance.lock().unwrap()["updated_ts"] = (fill_second - 1).into();
                peer.cutoff_gate.add_permits(1);

                tokio::select! {
                    biased;
                    result = &mut connect => panic!("connect completed with stale cash on retry: {result:?}"),
                    event = output.recv() => panic!("stale cash retry emitted an event: {event:?}"),
                    () = peer.cutoff_read.notified() => {},
                }
                assert_eq!(peer.balance_reads.load(Ordering::SeqCst), 5);
                assert!(harness.cache().borrow().account(&peer.config.account_id).is_none());
                *peer.orders.lock().unwrap() = orders;
                *peer.fills.lock().unwrap() = fills;
                *peer.positions.lock().unwrap() = positions;
            }

            {
                let mut balance = peer.balance.lock().unwrap();
                balance["balance_dollars"] = "0.5501".into();
                balance["updated_ts"] = balance_second.into();
            }

            peer.cutoff_gate.add_permits(1);

            loop {
                tokio::select! {
                    biased;
                    result = &mut connect => { result.unwrap(); break; }
                    event = output.recv() => match event.unwrap() {
                        ExecutionEvent::Report(ExecutionReport::Fill(fill)) => fills.push(fill.trade_id),
                        event @ ExecutionEvent::Account(_) => {
                            std::future::poll_fn(|cx| {
                                assert!(connect.as_mut().poll(cx).is_pending());
                                Poll::Ready(())
                            }).await;
                            let state = account(event, harness.cache());
                            assert_eq!(state.balances, balances);
                            assert_eq!(state.ts_event.as_seconds(), u64::try_from(balance_second).unwrap());
                        }
                        _ => {}
                    }
                }
            }
        }

        assert_eq!(fills, vec![TradeId::from("fill-a"), TradeId::from("fill-b")]);
        assert!(client.is_connected());

        let order = native_order(&harness, "cold-recovery-order", OrderSide::Buy, false);
        harness
            .cache()
            .borrow_mut()
            .add_order(order.clone(), None, Some(harness.client_id()), false)
            .unwrap();
        let cmd = SubmitOrder::from_order(
            &order,
            harness.trader_id(),
            Some(harness.client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
        );
        client.submit_order(cmd).unwrap();
        peer.submissions.written.notified().await;

        {
            let writes = peer.submissions.writes.lock().unwrap();
            assert_eq!(writes.len(), 1);
            assert_eq!(writes[0]["client_order_id"], "cold-recovery-order");
        }

        client.disconnect().await.unwrap();
    })
    .await
    .unwrap();
}

#[rstest]
#[case::calculated(true, false)]
#[case::borrowing(false, true)]
#[tokio::test]
async fn bootstrap_rejects_a_cached_account_with_a_conflicting_policy(
    #[case] calculate_account_state: bool,
    #[case] allow_borrowing: bool,
) {
    tokio::time::timeout(Duration::from_secs(15), async {
        let peer = Peer::with_timeout(None, 10).await;
        let (mut client, cache, mut output) = client(&peer);

        let error = {
            let connect = client.connect();
            tokio::pin!(connect);
            let event = tokio::select! {
                result = &mut connect => panic!("connect returned before account observation: {result:?}"),
                event = output.recv() => event.unwrap(),
            };

            let ExecutionEvent::Account(state) = event else {
                panic!("expected account state");
            };

            let account = CashAccount::new(state, calculate_account_state, allow_borrowing);
            cache
                .borrow_mut()
                .add_account(AccountAny::Cash(account))
                .unwrap();
            connect.await.unwrap_err()
        };

        assert_eq!(
            error.to_string(),
            "Kalshi bootstrap account policy mismatch"
        );
        assert!(!client.is_connected());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn cold_recovery_checks_cash_until_the_account_is_cached() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let peer = Peer::with_timeout(None, 10).await;
        peer.limits.lock().unwrap()["usage_tier"] = "expert".into();
        let instrument = bootstrap_instrument();
        let (harness, mut client, mut output, _data) =
            bootstrap_consumer(&peer, &instrument, false);
        let market = peer.market_gate.acquire().await.unwrap();
        peer.cutoff_gate
            .forget_permits(peer.cutoff_gate.available_permits());

        {
            let connect = client.connect();
            tokio::pin!(connect);
            tokio::select! {
                result = &mut connect => panic!("connect completed before recovery collection: {result:?}"),
                () = peer.cutoff_read.notified() => {},
            }
            let next_pass = peer.cutoff_read.notified();
            tokio::pin!(next_pass);
            next_pass.as_mut().enable();
            peer.cutoff_gate.add_permits(1);

            let initial = tokio::select! {
                result = &mut connect => panic!("connect completed before account observation: {result:?}"),
                event = output.recv() => event.unwrap(),
            };
            assert!(matches!(&initial, ExecutionEvent::Account(state) if state.info.is_some()));

            tokio::select! {
                result = &mut connect => panic!("connect completed before account observation: {result:?}"),
                () = &mut next_pass => {},
            }
            let fill_second = filled_cash_bootstrap(&peer, &instrument);

            {
                let mut balance = peer.balance.lock().unwrap();
                balance["balance_dollars"] = "0.5501".into();
                balance["updated_ts"] = fill_second.into();
            }

            peer.cutoff_gate.add_permits(1);

            tokio::select! {
                result = &mut connect => panic!("connect completed before definition lookup: {result:?}"),
                () = peer.market_read.notified() => {},
            }

            let fill_second = u64::try_from(fill_second).unwrap();
            let initial = account(initial, harness.cache());
            assert!(initial.ts_event.as_seconds() < fill_second);

            tokio::time::pause();
            tokio::time::advance(Duration::from_millis(10)).await;
            std::future::poll_fn(|cx| {
                assert!(connect.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            }).await;

            tokio::time::resume();
            drop(market);

            loop {
                tokio::select! {
                    biased;
                    result = &mut connect => panic!("connect accepted the superseded account: {result:?}"),
                    event = output.recv() => {
                        if let event @ ExecutionEvent::Account(_) = event.unwrap() {
                            let state = account(event, harness.cache());
                            assert_eq!(state.balances[0].total.as_decimal(), dec("0.5501"));
                            assert_eq!(state.ts_event.as_seconds(), fill_second);
                            break;
                        }
                    }
                }
            }

            connect.await.unwrap();
        }

        assert!(client.is_connected());
        client.disconnect().await.unwrap();
    })
    .await
    .unwrap();
}

#[rstest]
#[tokio::test]
async fn startup_rejects_cold_open_position_without_readiness_timeout(
    #[values("0.75", "-0.75")] net: &str,
    #[values(false, true)] cached_order: bool,
) {
    tokio::time::timeout(Duration::from_secs(15), async {
        let mut peer = Peer::new(None).await;
        peer.config.ws_timeout_secs = 10;
        let instrument = bootstrap_instrument();
        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let mut position = fixtures["positions"]["market_positions"][0].clone();
        position["ticker"] = instrument.id.symbol.as_str().into();
        position["position_fp"] = net.into();
        *peer.positions.lock().unwrap() =
            json!({"market_positions": [position], "event_positions": [], "cursor": ""});
        let (harness, mut client, _output, _data) = bootstrap_consumer(&peer, &instrument, false);
        if cached_order {
            bootstrap_ownership(&harness, &instrument, true, false);
            let mut source = fixtures["order"]["order"].clone();
            source["ticker"] = instrument.id.symbol.as_str().into();
            source["client_order_id"] = "order-a".into();
            source["book_side"] = "bid".into();
            source["outcome_side"] = "yes".into();
            source["status"] = "resting".into();
            source["fill_count_fp"] = "0.00".into();
            source["remaining_count_fp"] = "0.75".into();
            source["initial_count_fp"] = "0.75".into();
            source["yes_price_dollars"] = "0.6004".into();
            source["no_price_dollars"] = "0.3996".into();
            *peer.order_lookup.lock().unwrap() = Some(source.clone());
            *peer.orders.lock().unwrap() = json!({"orders": [source], "cursor": ""});
        }

        let error = tokio::time::timeout(Duration::from_secs(8), client.connect())
            .await
            .expect("cold position recovery waited for the connection timeout")
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "KALSHI_OPENING_CONTEXT_REQUIRED: position cycle lacks cached opening authority; restore complete cached orders and positions"
        );
        assert!(!client.is_connected());
    })
    .await
    .unwrap();
}

#[rstest]
#[case::long(false)]
#[case::short(true)]
#[tokio::test]
async fn startup_rejects_unrecoverable_filled_order_without_readiness_timeout(#[case] short: bool) {
    tokio::time::timeout(Duration::from_secs(15), async {
        let mut peer = Peer::new(None).await;
        peer.config.ws_timeout_secs = 10;
        let instrument = bootstrap_instrument();
        let (_harness, mut client, _output, _data) = bootstrap_consumer(&peer, &instrument, false);
        filled_bootstrap(&peer, &instrument, short, [Decimal::ZERO; 2]);
        peer.orders.lock().unwrap()["orders"][0]["status"] = "canceled".into();

        let error = tokio::time::timeout(Duration::from_secs(8), client.connect())
            .await
            .expect("missing order authority waited for the connection timeout")
            .unwrap_err();
        assert_eq!(error.to_string(), "KALSHI_ORDER_CONTEXT_REQUIRED: filled quantity lacks command metadata; restore persisted orders");
        assert!(!client.is_connected());
    }).await.unwrap();
}

#[rstest]
#[case(false)]
#[case(true)]
#[tokio::test]
async fn startup_filtering_rejects_unclaimed_exposure(#[case] retained: bool) {
    tokio::time::timeout(Duration::from_secs(15), async {
        let peer = Peer::new(None).await;
        let instrument = bootstrap_instrument();
        let (harness, mut client, mut output, _data) = bootstrap_consumer(&peer, &instrument, true);
        let opening = retained.then(|| {
            bootstrap_opening_position(&harness, &instrument, OrderSide::Buy, "OPEN-001".into())
        });

        filled_bootstrap(&peer, &instrument, false, [Decimal::ZERO; 2]);
        if retained {
            peer.positions.lock().unwrap()["market_positions"][0]["position_fp"] = "1.00".into();
        }

        let queued = connect_consuming_accounts(&mut client, &mut output).await;
        assert_eq!(
            queued
                .iter()
                .filter(|event| matches!(
                    event,
                    ExecutionEvent::Report(ExecutionReport::OrderWithFills(_, _))
                ))
                .count(),
            2
        );
        replay_bootstrap(&queued);
        assert!(client.is_connected());
        let result = client.generate_mass_status(Some(60)).await;
        client.disconnect().await.unwrap();
        assert_eq!(
            result.unwrap_err().to_string(),
            "KALSHI_ORDER_CONTEXT_REQUIRED: filled quantity lacks command metadata; restore persisted orders"
        );
        let cache = harness.cache().borrow();
        assert!(cache.orders(None, None, None, None, None).is_empty());
        assert_eq!(
            cache.positions(None, None, None, None, None).len(),
            usize::from(retained)
        );

        if let Some(opening) = opening {
            let current = cache.position_owned(&opening.id).unwrap();
            assert_eq!(
                serde_json::to_value(current).unwrap(),
                serde_json::to_value(opening).unwrap()
            );
        }
    })
    .await
    .unwrap();
}

#[rstest]
#[case::flat("executed", "flat", None)]
#[case::canceled_after_flat("canceled", "canceled_after_flat", None)]
#[case::settled("canceled", "settled", None)]
#[case::cached_close(
    "canceled",
    "cached_close",
    Some("unapplied fill report after settlement")
)]
#[case::settled_cached_open(
    "canceled",
    "settled_cached_open",
    Some(
        "KALSHI_ORDER_CONTEXT_REQUIRED: filled quantity lacks command metadata; restore persisted orders"
    )
)]
#[case::open(
    "executed",
    "open",
    Some(
        "KALSHI_ORDER_CONTEXT_REQUIRED: filled quantity lacks command metadata; restore persisted orders"
    )
)]
#[case::stale_flat(
    "executed",
    "stale_flat",
    Some(
        "KALSHI_ORDER_CONTEXT_REQUIRED: filled quantity lacks command metadata; restore persisted orders"
    )
)]
#[case::missing_fills(
    "executed",
    "missing_fills",
    Some("order fills are not yet completely visible")
)]
#[case::clipped_fills(
    "executed",
    "clipped_fills",
    Some(
        "KALSHI_ORDER_CONTEXT_REQUIRED: filled quantity lacks command metadata; restore persisted orders"
    )
)]
#[case::retained("executed", "retained", None)]
#[case::retained_unbounded("executed", "retained_unbounded", None)]
#[case::retained_covered("executed", "retained_covered", None)]
#[case::retained_stale_position(
    "executed",
    "retained_stale_position",
    Some("retained fill is newer than its position report")
)]
#[case::retained_rewinds(
    "canceled",
    "retained_rewinds",
    Some(
        "KALSHI_ORDER_CONTEXT_REQUIRED: filled quantity lacks command metadata; restore persisted orders"
    )
)]
#[case::retained_same_market(
    "executed",
    "retained_same_market",
    Some("cannot omit Kalshi history for a market with other filled order reports")
)]
#[case::retained_closing_fill(
    "executed",
    "retained_closing_fill",
    Some("cannot omit Kalshi history while fills may close a cached position")
)]
#[tokio::test]
async fn startup_mass_reports_prior_session_filled_order(
    #[case] status: &str,
    #[case] evidence: &str,
    #[case] expected_error: Option<&str>,
) {
    tokio::time::timeout(Duration::from_secs(10), async {
        let peer = Peer::new(None).await;
        let instrument = bootstrap_instrument();
        filled_bootstrap(&peer, &instrument, false, [Decimal::ZERO; 2]);
        let updated = jiff::Timestamp::now()
            .checked_sub(jiff::SignedDuration::from_mins(2))
            .unwrap();
        let created = updated
            .checked_sub(jiff::SignedDuration::from_secs(1))
            .unwrap();

        {
            let mut orders = peer.orders.lock().unwrap();
            orders["orders"][0]["status"] = status.into();
            if status == "canceled" {
                orders["orders"][0]["initial_count_fp"] = "1.50".into();
            }

            orders["orders"][0]["order_id"] = "prior-order".into();
            orders["orders"][0]["created_time"] = created.to_string().into();
            orders["orders"][0]["last_update_time"] = updated.to_string().into();
        }

        {
            let mut fills = peer.fills.lock().unwrap();
            fills["fills"][0]["order_id"] = "prior-order".into();
            fills["fills"][1]["order_id"] = "prior-order".into();
            fills["fills"][0]["created_time"] = created.to_string().into();
            fills["fills"][1]["created_time"] = updated.to_string().into();
        }

        {
            let mut positions = peer.positions.lock().unwrap();
            positions["market_positions"][0]["position_fp"] = "0.00".into();
            positions["market_positions"][0]["market_exposure_dollars"] = "0.0000".into();
            positions["market_positions"][0]["last_updated_ts"] = updated.to_string().into();
        }

        let (harness, mut client, mut output, _data) =
            bootstrap_consumer(&peer, &instrument, false);
        let queued = connect_consuming_accounts(&mut client, &mut output).await;
        replay_bootstrap(&queued);

        match evidence {
            "settled" | "settled_cached_open" => {
                let mut current = peer.positions.lock().unwrap();
                *peer.positions_settled.lock().unwrap() = current.clone();
                current["market_positions"] = json!([]);

                if evidence == "settled_cached_open" {
                    bootstrap_opening_position(
                        &harness,
                        &instrument,
                        OrderSide::Sell,
                        "RETAINED-001".into(),
                    );
                }
            }
            "open" => {
                peer.positions.lock().unwrap()["market_positions"][0]["position_fp"] =
                    "0.75".into();
            }
            "cached_close" => {
                let now = get_atomic_clock_realtime().get_time_ns();
                harness
                    .cache()
                    .borrow_mut()
                    .add_instrument_close(InstrumentClose::new(
                        instrument.id,
                        Price::from("1.000000"),
                        InstrumentCloseType::ContractExpired,
                        now,
                        now,
                    ))
                    .unwrap();
            }
            "stale_flat" => {
                peer.positions.lock().unwrap()["market_positions"][0]["last_updated_ts"] =
                    created.to_string().into();
            }
            "missing_fills" => {
                peer.fills.lock().unwrap()["fills"]
                    .as_array_mut()
                    .unwrap()
                    .pop();
            }
            "clipped_fills" => {
                let clipped = updated
                    .checked_sub(jiff::SignedDuration::from_mins(180))
                    .unwrap()
                    .to_string();
                peer.orders.lock().unwrap()["orders"][0]["created_time"] = clipped.clone().into();
                peer.fills.lock().unwrap()["fills"][0]["created_time"] = clipped.into();
            }
            "canceled_after_flat" => {
                let canceled = updated
                    .checked_add(jiff::SignedDuration::from_secs(1))
                    .unwrap();
                peer.orders.lock().unwrap()["orders"][0]["last_update_time"] =
                    canceled.to_string().into();
            }
            "retained"
            | "retained_unbounded"
            | "retained_covered"
            | "retained_stale_position"
            | "retained_rewinds"
            | "retained_same_market"
            | "retained_closing_fill" => {
                append_retained_filled_order(&peer, &harness, &instrument, evidence);
            }
            "flat" => {}
            _ => unreachable!(),
        }

        let lookback = (evidence != "retained_unbounded").then_some(180);
        let result = client.generate_mass_status(lookback).await;

        if let Some(expected) = expected_error {
            assert_eq!(result.unwrap_err().to_string(), expected);
        } else {
            let mass = result.unwrap().unwrap();
            assert!(!mass.reports_complete());

            if matches!(
                evidence,
                "retained" | "retained_unbounded" | "retained_covered"
            ) {
                let id = VenueOrderId::from("order-a");
                let orders = mass.order_reports();
                assert_eq!(orders.len(), 1);
                assert_eq!(orders[&id].client_order_id, Some("order-a".into()));
                assert_eq!(orders[&id].filled_qty, Quantity::from("0.75"));
                let fills = mass.fill_reports();
                assert_eq!(fills.len(), 1);
                let trade_ids: Vec<_> = fills[&id].iter().map(|fill| fill.trade_id).collect();
                assert_eq!(
                    trade_ids,
                    vec![TradeId::from("retained-a"), TradeId::from("retained-b")]
                );
            } else {
                assert!(mass.order_reports().is_empty());
                assert!(mass.fill_reports().is_empty());
                assert!(client.is_connected());
            }

            let positions = mass.position_reports();

            if evidence == "settled" {
                assert!(positions.is_empty());
            } else {
                assert_eq!(
                    positions.len(),
                    if evidence == "retained_covered" { 2 } else { 1 }
                );
                assert_eq!(positions[&instrument.id].len(), 1);
                assert_eq!(
                    positions[&instrument.id][0].signed_decimal_qty,
                    Decimal::ZERO
                );

                if evidence == "retained_covered" {
                    let retained = &positions[&parse_instrument_id("OTHER-MARKET").unwrap()];
                    assert_eq!(retained.len(), 1);
                    assert_eq!(retained[0].signed_decimal_qty, Decimal::ZERO);
                }
            }
        }

        client.disconnect().await.unwrap();
    })
    .await
    .unwrap();
}

fn append_retained_filled_order(
    peer: &Peer,
    harness: &ExecutionHarness,
    instrument: &BinaryOption,
    evidence: &str,
) {
    let mut retained = instrument.clone();
    if evidence != "retained_same_market" {
        retained.id = "OTHER-MARKET.KALSHI".into();
        let mut market = peer.market.lock().unwrap().clone();
        market["ticker"] = retained.id.symbol.as_str().into();
        peer.market_overrides
            .lock()
            .unwrap()
            .insert(retained.id.symbol.to_string(), market);
        harness
            .cache()
            .borrow_mut()
            .add_instrument(retained.clone().into())
            .unwrap();
    }

    bootstrap_ownership(harness, &retained, true, false);
    if matches!(
        evidence,
        "retained_closing_fill" | "retained_covered" | "retained_unbounded"
    ) {
        bootstrap_opening_position(harness, &retained, OrderSide::Sell, "RETAINED-001".into());
    }

    let mut orders = peer.orders.lock().unwrap();
    let mut order = orders["orders"][0].clone();
    let prior_update: jiff::Timestamp =
        order["last_update_time"].as_str().unwrap().parse().unwrap();

    let retained_at = if evidence == "retained_rewinds" {
        prior_update
    } else {
        prior_update
            .checked_add(jiff::SignedDuration::from_secs(1))
            .unwrap()
    }
    .to_string();

    if matches!(evidence, "retained_covered" | "retained_stale_position") {
        let mut positions = peer.positions.lock().unwrap();
        let mut position = positions["market_positions"][0].clone();
        position["ticker"] = retained.id.symbol.as_str().into();
        if evidence == "retained_covered" {
            position["last_updated_ts"] = retained_at.clone().into();
        }

        positions["market_positions"]
            .as_array_mut()
            .unwrap()
            .push(position);
    }

    order["order_id"] = "order-a".into();
    order["client_order_id"] = "order-a".into();
    order["ticker"] = retained.id.symbol.as_str().into();
    order["status"] = "executed".into();
    order["initial_count_fp"] = "0.75".into();
    order["created_time"] = retained_at.clone().into();
    order["last_update_time"] = retained_at.clone().into();
    orders["orders"].as_array_mut().unwrap().push(order);

    let mut fills = peer.fills.lock().unwrap();
    let records = fills["fills"].as_array_mut().unwrap();
    for (i, trade_id) in ["retained-a", "retained-b"].into_iter().enumerate() {
        let mut fill = records[i].clone();
        fill["order_id"] = "order-a".into();
        fill["fill_id"] = trade_id.into();
        fill["ticker"] = retained.id.symbol.as_str().into();
        fill["market_ticker"] = retained.id.symbol.as_str().into();
        fill["created_time"] = retained_at.clone().into();
        records.push(fill);
    }
}

#[tokio::test]
async fn startup_mass_before_recovery_replay_fails_closed() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let peer = Peer::new(None).await;
        let instrument = bootstrap_instrument();
        let (harness, mut client, mut output, _data) =
            bootstrap_consumer(&peer, &instrument, false);
        filled_bootstrap(&peer, &instrument, false, [Decimal::ZERO; 2]);
        let _queued = connect_consuming_accounts(&mut client, &mut output).await;
        assert!(client.is_connected());
        let error = client.generate_mass_status(Some(60)).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "KALSHI_ORDER_CONTEXT_REQUIRED: filled quantity lacks command metadata; restore persisted orders"
        );
        assert!(
            harness
                .cache()
                .borrow()
                .orders(None, None, None, None, None)
                .is_empty()
        );
        assert!(
            harness
                .cache()
                .borrow()
                .positions(None, None, None, None, None)
                .is_empty()
        );
        client.disconnect().await.unwrap();
    })
    .await
    .unwrap();
}

#[allow(
    clippy::await_holding_refcell_ref,
    reason = "single-threaded harness queues order reports while client awaits route only account events"
)]
async fn reconcile_bootstrap(
    short: bool,
    owned: bool,
    claimed: bool,
    retained: bool,
    fees: [Decimal; 2],
) {
    tokio::time::timeout(Duration::from_secs(20), async {
        let peer = Peer::new(None).await;
        let instrument = bootstrap_instrument();
        let (harness, mut client, mut output, _data) =
            bootstrap_consumer(&peer, &instrument, claimed || owned);
        let opening = retained.then(|| {
            bootstrap_opening_position(&harness, &instrument, OrderSide::Buy, "OPEN-001".into())
        });

        filled_bootstrap(&peer, &instrument, short, fees);
        if retained {
            peer.positions.lock().unwrap()["market_positions"][0]["position_fp"] = "1.00".into();
        }

        let strategy = bootstrap_ownership(&harness, &instrument, owned, claimed);
        let mut queued = Vec::new();
        let mut previous_session = None;

        let config = ExecutionManagerConfig {
            trader_id: harness.trader_id(),
            filter_unclaimed_external: claimed || owned,
            ..Default::default()
        };

        let mut manager =
            ExecutionManager::new(harness.clock().clone(), harness.cache().clone(), config)
                .unwrap();

        client.start().unwrap();
        harness.register_client(Box::new(client)).unwrap();

        for generation in 0..2 {
            {
                let mut engine = harness.exec_engine().borrow_mut();
                let client = engine.get_client_adapter_mut(&harness.client_id()).unwrap();
                queued.extend(connect_consuming_accounts(client.as_mut(), &mut output).await);
            }

            let engine = harness.exec_engine().borrow();
            let client = engine.get_client(&harness.client_id()).unwrap();
            assert!(client.is_connected());
            let state = client.get_account().unwrap().last_event().unwrap();
            let session = state.info.as_ref().unwrap()["kalshi_session"].clone();
            assert_ne!(previous_session.as_ref(), Some(&session));
            previous_session = Some(session);

            if generation == 0 {
                let cache = harness.cache().borrow();
                assert_eq!(
                    cache.orders(None, None, None, None, None).len(),
                    usize::from(owned)
                );
                assert_eq!(
                    cache.positions(None, None, None, None, None).len(),
                    usize::from(retained)
                );
            }

            drop(engine);

            replay_bootstrap(&queued);

            let engine = harness.exec_engine().borrow();
            let client = engine.get_client(&harness.client_id()).unwrap();
            let mass = client
                .generate_mass_status(Some(60))
                .await
                .unwrap()
                .unwrap();
            assert!(mass.reports_complete());
            assert_eq!(mass.order_reports().len(), 1);
            assert_eq!(mass.fill_reports()[&VenueOrderId::from("order-a")].len(), 2);
            assert_eq!(mass.position_reports()[&instrument.id].len(), 1);

            drop(engine);
            let result = manager.reconcile_execution_mass_status(&mass, harness.exec_engine());
            assert!(
                result.unresolved_positions.is_empty(),
                "{:?}",
                result.unresolved_positions
            );
            assert!(result.events.is_empty());
            assert!(result.external_orders.is_empty());

            queued.retain(|event| {
                matches!(
                    event,
                    ExecutionEvent::Report(ExecutionReport::Fill(_))
                        | ExecutionEvent::Order(OrderEventAny::Filled(_))
                )
            });

            assert_eq!(queued.len(), if generation == 0 { 2 } else { 0 });
            replay_bootstrap(&queued);
            queued.clear();

            let replay = manager.reconcile_execution_mass_status(&mass, harness.exec_engine());
            assert!(replay.events.is_empty());
            assert!(replay.external_orders.is_empty());
            assert!(replay.unresolved_positions.is_empty());
            assert!(
                harness
                    .exec_engine()
                    .borrow()
                    .get_client(&harness.client_id())
                    .unwrap()
                    .is_connected()
            );
            assert_bootstrap_economics(&harness, strategy, short, owned, retained, fees);
            if let Some(opening) = &opening {
                let current = harness
                    .cache()
                    .borrow()
                    .position_owned(&opening.id)
                    .unwrap();
                assert_eq!(
                    serde_json::to_value(current).unwrap(),
                    serde_json::to_value(opening).unwrap()
                );
            }

            let mut engine = harness.exec_engine().borrow_mut();
            let client = engine.get_client_adapter_mut(&harness.client_id()).unwrap();
            client.disconnect().await.unwrap();
            assert!(!client.is_connected());
        }

        let core = ExecutionClientCore::new(
            harness.trader_id(),
            harness.client_id(),
            *KALSHI_VENUE,
            OmsType::Netting,
            harness.account_id(),
            AccountType::Cash,
            Some(Currency::USD()),
            harness.cache().clone(),
        );

        let mut restarted = KalshiExecutionClient::new(core, peer.config.clone()).unwrap();
        let queued = connect_consuming_accounts(&mut restarted, &mut output).await;
        assert!(
            queued
                .iter()
                .all(|event| !matches!(event, ExecutionEvent::Order(OrderEventAny::Filled(_))))
        );
        replay_bootstrap(&queued);
        assert_bootstrap_economics(&harness, strategy, short, owned, retained, fees);
        assert!(restarted.is_connected());
        restarted.disconnect().await.unwrap();
    })
    .await
    .unwrap();
}

fn bootstrap_ownership(
    harness: &ExecutionHarness,
    instrument: &BinaryOption,
    owned: bool,
    claimed: bool,
) -> StrategyId {
    let owner = StrategyId::from("OWNER-001");
    let claimant = StrategyId::from("CLAIM-002");
    let id = ClientOrderId::from("order-a");

    if claimed || owned {
        harness
            .cache()
            .borrow_mut()
            .register_external_order_claims(claimant, &[instrument.id])
            .unwrap();
    }

    if owned {
        let order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(harness.trader_id())
            .strategy_id(owner)
            .instrument_id(instrument.id)
            .client_order_id(id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.75"))
            .price(Price::from("0.600400"))
            .time_in_force(TimeInForce::Gtc)
            .post_only(true)
            .build();
        harness
            .cache()
            .borrow_mut()
            .add_order(order, None, Some(harness.client_id()), false)
            .unwrap();
        let accepted = OrderEventAny::Accepted(OrderAccepted::new(
            harness.trader_id(),
            owner,
            instrument.id,
            id,
            VenueOrderId::from("order-a"),
            harness.account_id(),
            UUID4::new(),
            UnixNanos::from(1),
            UnixNanos::from(1),
            false,
            None,
        ));
        harness
            .cache()
            .borrow_mut()
            .update_order(&accepted)
            .unwrap();
    }

    if owned {
        owner
    } else if claimed {
        claimant
    } else {
        StrategyId::external()
    }
}

async fn connect_consuming_accounts(
    client: &mut dyn ExecutionClient,
    output: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
) -> Vec<ExecutionEvent> {
    let mut queued = Vec::new();
    let connect = client.connect();
    tokio::pin!(connect);

    loop {
        tokio::select! {
            biased;
            result = &mut connect => { result.unwrap(); break; }
            event = output.recv() => match event.unwrap() {
                ExecutionEvent::Account(state) => {
                    std::future::poll_fn(|cx| {
                        assert!(connect.as_mut().poll(cx).is_pending());
                        Poll::Ready(())
                    }).await;
                    AsyncRunner::handle_exec_event(ExecutionEvent::Account(state));
                },
                event => queued.push(event),
            }
        }
    }

    queued
}

fn replay_bootstrap(events: &[ExecutionEvent]) {
    let (reports, orders): (Vec<_>, Vec<_>) = events
        .iter()
        .partition(|event| matches!(event, ExecutionEvent::Report(_)));

    for event in reports.into_iter().chain(orders) {
        let event = match event {
            ExecutionEvent::Report(report) => ExecutionEvent::Report(report.clone()),
            ExecutionEvent::Order(order) => ExecutionEvent::Order(order.clone()),
            event => panic!("unexpected bootstrap event {event:?}"),
        };

        AsyncRunner::handle_exec_event(event);
    }
}

fn bootstrap_opening_position(
    harness: &ExecutionHarness,
    instrument: &BinaryOption,
    side: OrderSide,
    position_id: PositionId,
) -> Position {
    bootstrap_strategy_position(harness, instrument, side, position_id, "OWNER-001".into())
}

fn bootstrap_strategy_position(
    harness: &ExecutionHarness,
    instrument: &BinaryOption,
    side: OrderSide,
    position_id: PositionId,
    strategy_id: StrategyId,
) -> Position {
    let fill = OrderFilled::new(
        harness.trader_id(),
        strategy_id,
        instrument.id,
        ClientOrderId::from("opening-order"),
        VenueOrderId::from("opening-venue"),
        harness.account_id(),
        TradeId::from("opening-fill"),
        side,
        OrderType::Limit,
        Quantity::from("0.25"),
        Price::from("0.420000"),
        Currency::USD(),
        LiquiditySide::Maker,
        UUID4::new(),
        UnixNanos::from(1),
        UnixNanos::from(1),
        false,
        Some(position_id),
        Some(Money::from_decimal_exact(Decimal::new(7, 6), Currency::USD()).unwrap()),
        None,
        None,
    );

    let instrument = InstrumentAny::BinaryOption(instrument.clone());
    let position = Position::new(&instrument, fill);
    harness
        .cache()
        .borrow_mut()
        .add_position_without_order(&position, OmsType::Netting)
        .unwrap();
    position
}

fn bootstrap_instrument() -> BinaryOption {
    let definitions: Value =
        serde_json::from_str(include_str!("../../test_data/instruments.json")).unwrap();
    let mut market: Market =
        serde_json::from_value(definitions["definitions"]["live"]["market"].clone()).unwrap();
    let mut event: Event =
        serde_json::from_value(definitions["definitions"]["live"]["event"].clone()).unwrap();
    market.exchange_index = Field::Value(3);
    event.exchange_index = Field::Value(3);
    parse_instrument(&market, &event, UnixNanos::from(1)).unwrap()
}

fn resting_bootstrap(peer: &Peer, instrument: &BinaryOption) {
    let fixtures: Value =
        serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
    let mut source = fixtures["order"]["order"].clone();
    source["ticker"] = instrument.id.symbol.as_str().into();
    source["client_order_id"] = "".into();
    source["exchange_index"] = 3.into();
    source["book_side"] = "bid".into();
    source["outcome_side"] = "yes".into();
    source["status"] = "resting".into();
    source["fill_count_fp"] = "0.00".into();
    source["remaining_count_fp"] = "2.00".into();
    source["initial_count_fp"] = "2.00".into();
    source["yes_price_dollars"] = "0.6001".into();
    source["no_price_dollars"] = "0.3999".into();
    *peer.orders.lock().unwrap() = json!({"orders": [source], "cursor": ""});
}

fn filled_bootstrap(peer: &Peer, instrument: &BinaryOption, short: bool, fees: [Decimal; 2]) {
    let fixtures: Value =
        serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
    let now = jiff::Timestamp::now();
    let earlier = now.to_string();
    let later = now
        .checked_add(jiff::SignedDuration::from_nanos(1))
        .unwrap()
        .to_string();
    let mut source = fixtures["order"]["order"].clone();
    source["ticker"] = instrument.id.symbol.as_str().into();
    source["client_order_id"] = "".into();
    source["book_side"] = if short { "ask" } else { "bid" }.into();
    source["outcome_side"] = if short { "no" } else { "yes" }.into();
    source["status"] = "executed".into();
    source["fill_count_fp"] = "0.75".into();
    source["remaining_count_fp"] = "0.00".into();
    source["initial_count_fp"] = "0.75".into();
    source["yes_price_dollars"] = "0.6004".into();
    source["no_price_dollars"] = "0.3996".into();
    source["created_time"] = earlier.clone().into();
    source["last_update_time"] = later.clone().into();
    let mut fills = Vec::new();

    for (id, qty, yes, no, fee, time) in [
        ("fill-a", "0.25", "0.6001", "0.3999", fees[0], earlier),
        ("fill-b", "0.50", "0.6004", "0.3996", fees[1], later.clone()),
    ] {
        let mut fill = fixtures["fills"]["fills"][0].clone();
        fill["fill_id"] = id.into();
        fill["ticker"] = instrument.id.symbol.as_str().into();
        fill["market_ticker"] = instrument.id.symbol.as_str().into();
        fill["book_side"] = source["book_side"].clone();
        fill["outcome_side"] = source["outcome_side"].clone();
        fill["count_fp"] = qty.into();
        fill["yes_price_dollars"] = yes.into();
        fill["no_price_dollars"] = no.into();
        fill["fee_cost"] = fee.to_string().into();
        fill["created_time"] = time.into();
        fills.push(fill);
    }

    let mut position = fixtures["positions"]["market_positions"][0].clone();
    position["ticker"] = instrument.id.symbol.as_str().into();
    position["position_fp"] = if short { "-0.75" } else { "0.75" }.into();
    position["last_updated_ts"] = later.into();
    *peer.orders.lock().unwrap() = json!({"orders": [source], "cursor": ""});
    *peer.fills.lock().unwrap() = json!({"fills": fills, "cursor": ""});
    *peer.positions.lock().unwrap() =
        json!({"market_positions": [position], "event_positions": [], "cursor": ""});
}

fn filled_cash_bootstrap(peer: &Peer, instrument: &BinaryOption) -> i64 {
    filled_bootstrap(peer, instrument, false, [Decimal::ZERO; 2]);
    let mut fills = peer.fills.lock().unwrap();
    let fills = fills["fills"].as_array_mut().unwrap();
    for fill in &mut *fills {
        fill["yes_price_dollars"] = "0.6000".into();
        fill["no_price_dollars"] = "0.4000".into();
    }

    let ts: jiff::Timestamp = fills[1]["created_time"].as_str().unwrap().parse().unwrap();
    ts.as_second()
}

fn bootstrap_consumer(
    peer: &Peer,
    instrument: &BinaryOption,
    filter_unclaimed: bool,
) -> (
    ExecutionHarness,
    KalshiExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) {
    let harness = ExecutionHarness::new(
        "TEST-001".into(),
        "KALSHI".into(),
        peer.config.account_id,
        instrument.clone().into(),
    );

    let mut config = harness.exec_engine().borrow().config().clone();
    config.filter_unclaimed_external_orders = filter_unclaimed;

    *harness.exec_engine().borrow_mut() = ExecutionEngine::new(
        harness.clock().clone(),
        harness.cache().clone(),
        Some(config),
    );

    let (sender, output) = tokio::sync::mpsc::unbounded_channel();
    replace_exec_event_sender(sender);
    let (sender, data) = tokio::sync::mpsc::unbounded_channel();
    replace_data_event_sender(sender);

    let core = ExecutionClientCore::new(
        harness.trader_id(),
        harness.client_id(),
        *KALSHI_VENUE,
        OmsType::Netting,
        peer.config.account_id,
        AccountType::Cash,
        Some(Currency::USD()),
        harness.cache().clone(),
    );

    let client = KalshiExecutionClient::new(core, peer.config.clone()).unwrap();
    (harness, client, output, data)
}

fn assert_bootstrap_economics(
    harness: &ExecutionHarness,
    strategy: StrategyId,
    short: bool,
    owned: bool,
    retained: bool,
    fees: [Decimal; 2],
) {
    let cache = harness.cache().borrow();
    let orders = cache.orders(None, None, None, None, None);
    assert_eq!(orders.len(), 1);
    let order = &orders[0];
    assert_eq!(order.client_order_id(), ClientOrderId::from("order-a"));
    assert_eq!(order.venue_order_id(), Some(VenueOrderId::from("order-a")));
    assert_eq!(order.strategy_id(), strategy);
    assert_eq!(
        cache.client_id(&order.client_order_id()),
        Some(&harness.client_id())
    );
    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(
        order.order_side(),
        if short {
            OrderSide::Sell
        } else {
            OrderSide::Buy
        }
    );
    assert_eq!(order.quantity(), Quantity::from("0.75"));
    assert_eq!(order.filled_qty(), Quantity::from("0.75"));
    assert_eq!(order.avg_px(), Some(Decimal::new(6003, 4)));
    assert_eq!(order.is_post_only(), owned);
    assert!(!order.is_reduce_only());
    assert_eq!(order.time_in_force(), TimeInForce::Gtc);
    assert_eq!(
        order.trade_ids().into_iter().copied().collect::<Vec<_>>(),
        vec![TradeId::from("fill-a"), TradeId::from("fill-b")]
    );
    let events = order.events();

    let fills: Vec<_> = events
        .into_iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some(fill),
            _ => None,
        })
        .collect();

    assert_eq!(fills.len(), 2);
    assert_eq!(fills[1].ts_event.as_u64(), fills[0].ts_event.as_u64() + 1);

    for (fill, id, qty, price, fee) in [
        (fills[0], "fill-a", "0.25", "0.600100", fees[0]),
        (fills[1], "fill-b", "0.50", "0.600400", fees[1]),
    ] {
        assert_eq!(fill.trade_id, TradeId::from(id));
        assert_eq!(fill.client_order_id, order.client_order_id());
        assert_eq!(fill.venue_order_id, VenueOrderId::from("order-a"));
        assert_eq!(fill.account_id, harness.account_id());
        assert_eq!(fill.instrument_id, harness.instrument_id());
        assert_eq!(fill.strategy_id, strategy);
        assert_eq!(fill.order_side, order.order_side());
        assert_eq!(fill.last_qty, Quantity::from(qty));
        assert_eq!(fill.last_px, Price::from(price));
        assert_eq!(
            fill.commission,
            Some(Money::from_decimal_exact(fee, Currency::USD()).unwrap())
        );
    }

    let positions = cache.positions(None, None, None, None, None);
    assert_eq!(positions.len(), 1 + usize::from(retained));
    let position = positions
        .iter()
        .find(|position| position.strategy_id == strategy)
        .unwrap();
    assert_eq!(position.strategy_id, strategy);
    assert_eq!(
        position.side,
        if short {
            PositionSide::Short
        } else {
            PositionSide::Long
        }
    );
    assert_eq!(
        position.signed_decimal_qty(),
        Decimal::new(if short { -75 } else { 75 }, 2)
    );
    assert_eq!(position.quantity, Quantity::from("0.75"));
    assert_eq!(position.avg_px_open, Decimal::new(6003, 4));
    assert_eq!(position.cost_open, Decimal::new(450_225, 6));
    assert_eq!(
        position.commissions(),
        vec![Money::from_decimal_exact(fees[0] + fees[1], Currency::USD()).unwrap()]
    );
    assert_eq!(position.trade_ids.len(), 2);
    assert!(position.trade_ids.contains(&TradeId::from("fill-a")));
    assert!(position.trade_ids.contains(&TradeId::from("fill-b")));
    let account = cache.account(&harness.account_id()).unwrap();
    let balance = account.last_event().unwrap().balances[0];
    assert_eq!(balance.total.as_decimal(), Decimal::new(10001, 4));
    assert_eq!(balance.locked.as_decimal(), Decimal::ZERO);
    assert_eq!(balance.free.as_decimal(), Decimal::new(10001, 4));
    assert_eq!(balance.currency, Currency::USD());
}

struct SubmissionPeer {
    writes: Mutex<Vec<Value>>,
    written: tokio::sync::Notify,
    outcome: Mutex<String>,
    ack_gate: Arc<tokio::sync::Semaphore>,
    body_gate: Arc<tokio::sync::Semaphore>,
}

impl SubmissionPeer {
    async fn respond(
        &self,
        mut stream: tokio::net::TcpStream,
        headers: &str,
        fixtures: &Value,
        orders: &Mutex<Value>,
    ) {
        assert!(headers.starts_with("POST "));

        let length: usize = headers
            .lines()
            .find_map(|line| {
                line.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .map(|value| value.trim().parse().unwrap())
            })
            .unwrap();

        let mut body = vec![0; length];
        stream.read_exact(&mut body).await.unwrap();
        let request: Value = serde_json::from_slice(&body).unwrap();
        let mode = self.outcome.lock().unwrap().clone();

        let count = {
            let mut writes = self.writes.lock().unwrap();
            writes.push(request.clone());
            writes.len()
        };

        let id = format!("native-{count}");
        let ack = Self::create(&request, fixtures, orders, &mode, &id);

        self.written.notify_one();

        let (status, body) = match mode.as_str() {
            "unknown" => (503, fixtures["error"].to_string()),
            body if body.starts_with('{') => (201, body.to_owned()),
            "rate-limited-json" => (
                429,
                json!({"error": {"code": "too_many_requests"}}).to_string(),
            ),
            "rate-limited-empty" => (429, String::new()),
            "rate-limited-truncated" | "rate-limited-bad-gzip" => (429, "x".to_owned()),
            "rate-limited-delayed" => (429, "{}".to_owned()),
            "post_only" | "post-only-no-row" => (400, fixtures["reject_post_only"].to_string()),
            "reject" => (400, fixtures["reject_balance"].to_string()),
            "duplicate" => (409, fixtures["reject_duplicate"].to_string()),
            _ => (201, ack.to_string()),
        };

        let body = match mode.as_str() {
            "unreadable-empty" => Vec::new(),
            "unreadable-text" => b"not JSON".to_vec(),
            "unreadable-utf8" => b"{\"detail\":\"\xff\"}".to_vec(),
            _ => body.into_bytes(),
        };

        let gate = Arc::clone(&self.ack_gate);
        let body_gate = Arc::clone(&self.body_gate);

        tokio::spawn(async move {
            let permit = gate.acquire().await.unwrap();
            permit.forget();

            if mode == "disconnect" {
                return;
            }

            let (length, encoding) = match mode.as_str() {
                "rate-limited-truncated" => (5, ""),
                "rate-limited-bad-gzip" => (body.len(), "Content-Encoding: gzip\r\n"),
                _ => (body.len(), ""),
            };
            let headers = format!(
                "HTTP/1.1 {status} Response\r\nContent-Length: {length}\r\n{encoding}Connection: close\r\n\r\n"
            );

            if mode == "rate-limited-delayed" {
                stream.write_all(headers.as_bytes()).await.unwrap();
                // Keep the body withheld until the test releases it: the
                // rejection must come from the 429 headers alone.
                let _body_permit = body_gate.acquire().await.unwrap();
                let _ = stream.write_all(&body).await;
                return;
            }

            let mut response = headers.into_bytes();
            response.extend_from_slice(&body);
            let _ = stream.write_all(&response).await;
        });
    }

    fn create(
        request: &Value,
        fixtures: &Value,
        orders: &Mutex<Value>,
        mode: &str,
        id: &str,
    ) -> Value {
        let now = jiff::Timestamp::now();
        let mut ack = fixtures["create"].clone();
        ack["order_id"] = id.into();
        ack["client_order_id"] = request["client_order_id"].clone();
        ack["fill_count"] = "0.00".into();
        ack["remaining_count"] = request["count"].clone();
        ack["ts_ms"] = now.as_millisecond().into();
        if mode == "delayed-partial" {
            ack["fill_count"] = "0.10".into();
            ack["remaining_count"] = "0.10".into();
        }

        if mode == "identity" {
            ack["client_order_id"] = "some-other-order".into();
        }

        if matches!(
            mode,
            "resting" | "fill-first" | "immediate" | "post_only" | "delayed-partial"
        ) {
            let mut order = fixtures["order"]["order"].clone();
            order["order_id"] = id.into();
            order["client_order_id"] = request["client_order_id"].clone();
            order["ticker"] = request["ticker"].clone();
            order["book_side"] = request["side"].clone();
            order["outcome_side"] = if request["side"] == "bid" {
                "yes"
            } else {
                "no"
            }
            .into();

            order["fill_count_fp"] = "0.00".into();
            order["remaining_count_fp"] = request["count"].clone();
            order["initial_count_fp"] = request["count"].clone();
            order["time_in_force"] = request["time_in_force"].clone();
            order["expiration_time"] =
                request
                    .get("expiration_time")
                    .map_or(Value::Null, |seconds| {
                        jiff::Timestamp::from_second(seconds.as_i64().unwrap())
                            .unwrap()
                            .to_string()
                            .into()
                    });

            if matches!(mode, "immediate" | "post_only") {
                order["status"] = "canceled".into();
                order["remaining_count_fp"] = "0.00".into();
                ack["remaining_count"] = "0.00".into();
            }

            order["yes_price_dollars"] = request["price"].clone();
            let price: Decimal = request["price"].as_str().unwrap().parse().unwrap();
            order["no_price_dollars"] = (Decimal::ONE - price).to_string().into();
            order["created_time"] = now.to_string().into();
            order["last_update_time"] = now.to_string().into();
            for key in [
                "taker_fees_dollars",
                "maker_fees_dollars",
                "taker_fill_cost_dollars",
                "maker_fill_cost_dollars",
            ] {
                order[key] = "0.000000".into();
            }

            orders.lock().unwrap()["orders"]
                .as_array_mut()
                .unwrap()
                .push(order);
        }

        ack
    }
}

async fn native_consumer(
    peer: &Peer,
) -> (
    ExecutionHarness,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) {
    peer.market.lock().unwrap()["open_time"] = "2020-01-01T00:00:00Z".into();
    peer.market.lock().unwrap()["close_time"] = "2100-01-01T00:00:00Z".into();
    let instrument = bootstrap_instrument();
    let (harness, mut client, mut output, _data) = bootstrap_consumer(peer, &instrument, false);
    client.start().unwrap();
    let queued = connect_consuming_accounts(&mut client, &mut output).await;
    replay_bootstrap(&queued);
    harness.register_client(Box::new(client)).unwrap();
    (harness, output, _data)
}

fn native_order(
    harness: &ExecutionHarness,
    id: &str,
    side: OrderSide,
    post_only: bool,
) -> OrderAny {
    native_order_builder(harness, id, side)
        .post_only(post_only)
        .time_in_force(TimeInForce::Gtc)
        .build()
}

fn native_order_builder(harness: &ExecutionHarness, id: &str, side: OrderSide) -> OrderTestBuilder {
    let mut builder = OrderTestBuilder::new(OrderType::Limit);
    builder
        .trader_id(harness.trader_id())
        .strategy_id(StrategyId::from("NATIVE-001"))
        .instrument_id(bootstrap_instrument().id)
        .client_order_id(ClientOrderId::from(id))
        .side(side)
        .quantity(Quantity::from("1.25"))
        .price(Price::from("0.600000"));
    builder
}

fn native_submit(
    harness: &ExecutionHarness,
    order: &OrderAny,
    params: Option<nautilus_core::Params>,
) {
    native_try_submit(harness, order, params).unwrap();
}

fn native_try_submit(
    harness: &ExecutionHarness,
    order: &OrderAny,
    params: Option<nautilus_core::Params>,
) -> anyhow::Result<()> {
    harness
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(harness.client_id()), false)
        .unwrap();
    let mut cmd = SubmitOrder::from_order(
        order,
        harness.trader_id(),
        Some(harness.client_id()),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );
    cmd.params = params;
    harness
        .exec_engine()
        .borrow()
        .get_client(&harness.client_id())
        .unwrap()
        .submit_order(cmd)
}

async fn native_wait(
    output: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    done: impl Fn() -> bool,
) -> Vec<OrderEventAny> {
    let mut events = Vec::new();

    while !done() {
        let event = output.recv().await.unwrap();
        if let ExecutionEvent::Order(order) = &event {
            events.push(order.clone());
        }

        AsyncRunner::handle_exec_event(event);
    }

    events
}

fn native_dispatch(events: impl IntoIterator<Item = ExecutionEvent>) -> Vec<OrderEventAny> {
    let mut orders = Vec::new();

    for event in events {
        if let ExecutionEvent::Order(order) = &event {
            orders.push(order.clone());
        }

        AsyncRunner::handle_exec_event(event);
    }

    orders
}

fn native_status(harness: &ExecutionHarness, id: ClientOrderId) -> OrderStatus {
    harness.cache().borrow().order(&id).unwrap().status()
}

fn native_balance(harness: &ExecutionHarness) -> AccountBalance {
    let cache = harness.cache().borrow();
    let account = cache.account(&harness.account_id()).unwrap();
    account.last_event().unwrap().balances[0]
}

#[rstest]
#[case(OrderSide::Buy, "bid", "0.750000", "0.250100")]
#[case(OrderSide::Sell, "ask", "0.500000", "0.500100")]
#[tokio::test]
async fn native_gtc_reserves_exact_funds_and_reconnects_without_replay(
    #[case] side: OrderSide,
    #[case] wire_side: &str,
    #[case] locked: &str,
    #[case] free: &str,
) {
    tokio::time::timeout(Duration::from_secs(18), async {
        let peer = Peer::with_timeout(None, 10).await;
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let order = native_order(&harness, "native-gtc", side, false);

        let params = nautilus_core::Params::new(
            [
                ("self_trade_prevention_type".into(), "maker".into()),
                ("cancel_order_on_pause".into(), true.into()),
            ]
            .into(),
        );

        native_submit(&harness, &order, Some(params));
        let id = order.client_order_id();
        let mut events = native_wait(&mut output, || {
            native_status(&harness, id) == OrderStatus::Submitted
        })
        .await;

        let held = native_balance(&harness);
        assert_eq!(held.total.as_decimal(), dec("1.0001"));
        assert_eq!(held.locked.as_decimal(), dec(locked));
        assert_eq!(held.free.as_decimal(), dec(free));
        let duplicate = SubmitOrder::from_order(
            &order,
            harness.trader_id(),
            Some(harness.client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
        );
        assert!(
            harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .submit_order(duplicate)
                .is_err()
        );
        peer.submissions.ack_gate.add_permits(1);
        events.extend(
            native_wait(&mut output, || {
                native_status(&harness, id) == OrderStatus::Accepted
                    && harness
                        .exec_engine()
                        .borrow()
                        .get_client(&harness.client_id())
                        .unwrap()
                        .is_connected()
            })
            .await,
        );

        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, OrderEventAny::Submitted(_)))
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, OrderEventAny::Accepted(_)))
                .count(),
            1
        );
        assert_eq!(events.len(), 2);
        let writes = peer.submissions.writes.lock().unwrap().clone();
        let mut expected =
            serde_json::from_str::<Value>(include_str!("../../test_data/rest_requests.json"))
                .unwrap()["native_gtc"]
                .clone();
        expected["ticker"] = serde_json::json!(order.instrument_id().symbol.as_str());
        expected["side"] = serde_json::json!(wire_side);
        assert_eq!(writes, vec![expected]);
        {
            let replay = native_reconnect(&harness, &mut output).await;
            assert!(replay.is_empty());
        }

        assert_eq!(native_balance(&harness), held);
        assert_eq!(native_status(&harness, id), OrderStatus::Accepted);
        assert_eq!(peer.submissions.writes.lock().unwrap().len(), 1);
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

fn dec(value: &str) -> Decimal {
    value.parse().unwrap()
}

#[rstest]
#[case::structured("rate-limited-json")]
#[case::empty("rate-limited-empty")]
#[case::truncated("rate-limited-truncated")]
#[case::bad_gzip("rate-limited-bad-gzip")]
#[case::delayed("rate-limited-delayed")]
#[case::lost_response("disconnect")]
#[tokio::test]
async fn single_submit_429_and_lost_response_recovery_at_shutdown(#[case] mode: &str) {
    // A LiveNode owns process-wide runtime state
    static NODE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _node = NODE.lock().await;

    tokio::time::timeout(Duration::from_secs(20), async {
        let peer = Peer::new(None).await;
        {
            let mut market = peer.market.lock().unwrap();
            market["open_time"] = "2020-01-01T00:00:00Z".into();
            market["close_time"] = "2100-01-01T00:00:00Z".into();
        }
        *peer.submissions.outcome.lock().unwrap() = mode.into();
        let account_id = peer.config.account_id;
        let trader_id = "TEST-001".into();
        let config = LiveNodeConfig {
            environment: Environment::Live,
            trader_id,
            exec_engine: LiveExecutionEngineConfig {
                reconciliation: false,
                inflight_check_interval_ms: 200,
                inflight_check_threshold_ms: 500,
                inflight_check_retries: 5,
                submission_recovery_policy: SubmissionRecoveryPolicy::RetainUnresolved,
                ..Default::default()
            },
            delay_post_stop: Duration::from_millis(50),
            ..Default::default()
        };
        let mut node = LiveNodeBuilder::from_config(config)
            .unwrap()
            .add_exec_client(
                None,
                Box::new(KalshiExecutionClientFactory::new()),
                Box::new(peer.config.clone()),
            )
            .unwrap()
            .build()
            .unwrap();
        let cache = node.kernel().cache.clone();
        let engine = Rc::downgrade(&node.kernel().exec_engine);
        let handle = node.handle();
        let instrument = bootstrap_instrument();
        let id = ClientOrderId::from(mode);
        let client = *KALSHI_CLIENT_ID;
        let order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(trader_id)
            .strategy_id(StrategyId::from("NATIVE-001"))
            .instrument_id(instrument.id)
            .client_order_id(id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.25"))
            .price(Price::from("0.600000"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        cache.borrow_mut().add_instrument(instrument.into()).unwrap();
        let queries = Rc::new(Cell::new(0));
        let status = || cache.borrow().order(&id).unwrap().status();
        let locked = || {
            let cache = cache.borrow();
            let account = cache.account(&account_id).unwrap();
            account.last_event().unwrap().balances[0].locked.as_decimal()
        };
        let driver = async {
            wait_until_async(|| async { handle.is_running() }, Duration::from_secs(8)).await;
            msgbus::register_trading_command_endpoint(
                MessagingSwitchboard::exec_engine_execute(),
                TypedIntoHandler::from({
                    let queries = queries.clone();
                    move |command: TradingCommand| {
                        if matches!(&command, TradingCommand::QueryOrder(q) if q.client_order_id == id) {
                            queries.set(queries.get() + 1);
                        }
                        engine.upgrade().unwrap().borrow().execute(command);
                    }
                }),
            );
            msgbus::send_trading_command(
                MessagingSwitchboard::exec_engine_queue_execute(),
                TradingCommand::SubmitOrder(SubmitOrder::from_order(
                    &order,
                    trader_id,
                    Some(client),
                    None,
                    UUID4::new(),
                    get_atomic_clock_realtime().get_time_ns(),
                )),
            );
            peer.submissions.written.notified().await;
            wait_until_async(
                || async { status() == OrderStatus::Submitted && locked() == dec("0.75") },
                Duration::from_secs(2),
            )
            .await;
            peer.submissions.ack_gate.add_permits(1);

            if mode == "rate-limited-delayed" {
                // The body stays withheld until the order is Rejected and the
                // locked cash is zero: the rejection must come from the 429
                // headers alone, before any body arrives.
                wait_until_async(
                    || async { status() == OrderStatus::Rejected && locked() == Decimal::ZERO },
                    Duration::from_secs(5),
                )
                .await;
                peer.submissions.body_gate.add_permits(1);
            }

            if mode == "disconnect" {
                wait_until_async(|| async { queries.get() > 0 }, Duration::from_secs(3)).await;
                assert_eq!(status(), OrderStatus::Submitted);
                let fixtures = serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
                let request = peer.submissions.writes.lock().unwrap()[0].clone();
                SubmissionPeer::create(&request, &fixtures, &peer.orders, "resting", "late-order");
                wait_until_async(|| async { status() == OrderStatus::Accepted }, Duration::from_secs(7)).await;
            } else {
                // Allow the node to run all five inflight checks and exhaust the original budget
                tokio::time::sleep(Duration::from_millis(3_500)).await;
            }

            handle.stop();
        };

        let (shutdown, ()) = tokio::join!(node.run_with_mode(NodeRunMode::Hosted), driver);
        assert_eq!(node.state(), NodeState::Stopped);
        let writes = peer.submissions.writes.lock().unwrap();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0]["client_order_id"], id.as_str());
        let cache = cache.borrow();
        let order = cache.order(&id).unwrap();
        let inflight = cache.orders_inflight_count(None, None, None, None, None);
        eprintln!(
            "id={id} posts={} status={:?} queries={} inflight={inflight} locked={} shutdown={shutdown:?}",
            writes.len(),
            order.status(),
            queries.get(),
            locked()
        );
        let mut events = order.events().into_iter().skip(1);
        assert!(matches!(events.next(), Some(OrderEventAny::Submitted(_))));
        if mode == "disconnect" {
            assert!(queries.get() > 0);
            assert_eq!(order.venue_order_id(), Some("late-order".into()));
            assert!(matches!(events.next(), Some(OrderEventAny::Accepted(_))));
        } else {
            assert_eq!(order.status(), OrderStatus::Rejected);
            assert_eq!(queries.get(), 0);
            assert_eq!(inflight, 0);
            assert_eq!(cache.orders_open_count(None, None, None, None, None), 0);
            assert_eq!(cache.orders_active_local_count(None, None, None, None, None), 0);
            let Some(OrderEventAny::Rejected(rejection)) = events.next() else {
                panic!("expected OrderRejected for {id}");
            };
            assert_eq!(rejection.client_order_id, id);
            assert_eq!(rejection.reason.as_str(), "rate limited (HTTP 429)");
            assert!(!rejection.due_post_only);
            assert_eq!(locked(), Decimal::ZERO);
        }
        assert!(events.next().is_none());
        shutdown.unwrap();
    })
    .await
    .unwrap();
}

#[rstest]
#[case("unknown", OrderStatus::Submitted, "0.750000")]
#[case("duplicate", OrderStatus::Submitted, "0.750000")]
#[case("reject", OrderStatus::Rejected, "0")]
#[case("post_only", OrderStatus::Rejected, "0")]
#[case("identity", OrderStatus::Submitted, "0.750000")]
#[tokio::test]
async fn native_gtc_failures_preserve_the_evidence_authority(
    #[case] mode: &str,
    #[case] expected: OrderStatus,
    #[case] locked: &str,
) {
    tokio::time::timeout(Duration::from_secs(18), async {
        let peer = Peer::with_timeout(None, 10).await;
        *peer.submissions.outcome.lock().unwrap() = mode.into();
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let order = native_order(
            &harness,
            "native-outcome",
            OrderSide::Buy,
            mode == "post_only",
        );
        native_submit(&harness, &order, None);
        peer.submissions.ack_gate.add_permits(1);
        let id = order.client_order_id();
        let mut submitted = false;
        let mut events = Vec::new();

        loop {
            let event = output.recv().await.unwrap();
            if let ExecutionEvent::Order(order) = &event {
                submitted |= matches!(order, OrderEventAny::Submitted(_));
                events.push(order.clone());
            }

            let recovered = submitted
                && matches!(&event, ExecutionEvent::Account(_))
                && !peer.submissions.writes.lock().unwrap().is_empty();
            AsyncRunner::handle_exec_event(event);

            if recovered
                && native_status(&harness, id) == expected
                && native_balance(&harness).locked.as_decimal() == dec(locked)
            {
                break;
            }
        }

        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, OrderEventAny::Submitted(_)))
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, OrderEventAny::Rejected(_)))
                .count(),
            usize::from(mode == "reject" || mode == "post_only")
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, OrderEventAny::Denied(_)))
        );

        for event in &events {
            if let OrderEventAny::Rejected(rejected) = event {
                assert_eq!(rejected.due_post_only, mode == "post_only");
                assert_eq!(
                    rejected.reason.as_str(),
                    if mode == "post_only" {
                        "Post-only order would cross"
                    } else {
                        "Insufficient balance"
                    }
                );
            }
        }

        assert_eq!(peer.submissions.writes.lock().unwrap().len(), 1);
        assert_eq!(native_balance(&harness).total.as_decimal(), dec("1.0001"));
        assert_eq!(
            native_balance(&harness).free.as_decimal(),
            dec("1.0001") - dec(locked)
        );
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[allow(
    clippy::await_holding_refcell_ref,
    reason = "single-threaded harness holds the client borrow only while collecting mass reports"
)]
#[rstest]
#[tokio::test]
async fn native_post_only_rejection_recovers_and_allows_following_order() {
    tokio::time::timeout(Duration::from_secs(30), async {
        let peer = Peer::with_timeout(None, 10).await;
        *peer.submissions.outcome.lock().unwrap() = "post_only".into();
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let rejected = native_order(&harness, "post-only-rejected", OrderSide::Buy, true);
        native_submit(&harness, &rejected, None);
        peer.submissions.ack_gate.add_permits(1);

        let mut rejected_events = Vec::new();
        let mut rejected_seen = false;
        let mut accounts_after_rejection = 0;

        loop {
            let event = output.recv().await.unwrap();

            if matches!(&event, ExecutionEvent::Order(OrderEventAny::Rejected(_))) {
                rejected_seen = true;
            }

            if rejected_seen && matches!(&event, ExecutionEvent::Account(_)) {
                accounts_after_rejection += 1;
            }

            let recovered = accounts_after_rejection >= 2;

            if let ExecutionEvent::Order(order) = &event {
                rejected_events.push(order.clone());
            }

            AsyncRunner::handle_exec_event(event);

            if recovered
                && native_status(&harness, rejected.client_order_id()) == OrderStatus::Rejected
                && harness
                    .exec_engine()
                    .borrow()
                    .get_client(&harness.client_id())
                    .unwrap()
                    .is_connected()
            {
                break;
            }
        }

        assert_eq!(rejected_events.len(), 2);
        assert!(matches!(rejected_events[0], OrderEventAny::Submitted(_)));
        assert!(matches!(rejected_events[1], OrderEventAny::Rejected(_)));
        assert_eq!(
            rejected_events
                .iter()
                .filter(|event| matches!(event, OrderEventAny::Rejected(_)))
                .count(),
            1
        );
        assert!(
            !rejected_events
                .iter()
                .any(|event| matches!(event, OrderEventAny::Denied(_)))
        );

        let rejection = rejected_events
            .iter()
            .find_map(|event| match event {
                OrderEventAny::Rejected(event) => Some(event),
                _ => None,
            })
            .unwrap();

        assert!(rejection.due_post_only);
        assert_eq!(rejection.reason.as_str(), "Post-only order would cross");

        let venue_update =
            jiff::Timestamp::from_nanosecond(i128::from(rejection.ts_event.as_u64()) + 1).unwrap();
        peer.orders.lock().unwrap()["orders"][0]["last_update_time"] =
            venue_update.to_string().into();
        assert!(native_reconnect(&harness, &mut output).await.is_empty());

        let mass = {
            let engine = harness.exec_engine().borrow();
            let client = engine.get_client(&harness.client_id()).unwrap();
            client.generate_mass_status(Some(1)).await.unwrap().unwrap()
        };

        let report = &mass.order_reports()[&VenueOrderId::from("native-1")];
        assert!(mass.reports_complete());
        assert_eq!(mass.order_reports().len(), 1);
        assert!(mass.fill_reports().is_empty());
        assert!(mass.position_reports().is_empty());
        assert_eq!(report.client_order_id, Some(rejected.client_order_id()));
        assert_eq!(report.venue_order_id, VenueOrderId::from("native-1"));
        assert_eq!(report.order_status, OrderStatus::Rejected);
        assert_eq!(report.quantity, Quantity::from("1.25"));
        assert_eq!(report.filled_qty.as_decimal(), Decimal::ZERO);
        assert_eq!(report.price, Some(Price::from("0.600000")));
        assert_eq!(report.ts_last.as_u64(), rejection.ts_event.as_u64() + 1);
        assert!(report.post_only);

        let balance = native_balance(&harness);

        let config = ExecutionManagerConfig {
            trader_id: harness.trader_id(),
            ..Default::default()
        };

        let mut manager =
            ExecutionManager::new(harness.clock().clone(), harness.cache().clone(), config)
                .unwrap();
        let result = manager.reconcile_execution_mass_status(&mass, harness.exec_engine());
        assert!(result.events.is_empty());
        assert!(result.external_orders.is_empty());
        assert!(result.unresolved_positions.is_empty());
        assert_eq!(native_balance(&harness), balance);
        {
            let cache = harness.cache().borrow();
            let cached = cache.order(&rejected.client_order_id()).unwrap();
            assert_eq!(cached.status(), OrderStatus::Rejected);
            assert_eq!(cached.quantity(), Quantity::from("1.25"));
            assert_eq!(cached.filled_qty().as_decimal(), Decimal::ZERO);
            assert!(cache.orders_open(None, None, None, None, None).is_empty());
            assert!(
                cache
                    .positions_open(None, None, None, Some(&harness.account_id()), None)
                    .is_empty()
            );
        }

        let canceled = peer.orders.lock().unwrap()["orders"][0].clone();
        for mode in ["resting", "filled", "identity"] {
            let mut source = canceled.clone();

            match mode {
                "resting" => {
                    source["status"] = "resting".into();
                    source["remaining_count_fp"] = "1.25".into();
                }
                "filled" => {
                    source["status"] = "executed".into();
                    source["fill_count_fp"] = "1.25".into();
                }
                "identity" => source["client_order_id"] = "identity-conflict".into(),
                _ => unreachable!(),
            }

            *peer.orders.lock().unwrap() = json!({"orders": [source], "cursor": ""});

            let error = {
                let engine = harness.exec_engine().borrow();
                let client = engine.get_client(&harness.client_id()).unwrap();
                client.generate_mass_status(Some(1)).await.unwrap_err()
            };

            let expected = if mode == "identity" {
                "cached client order identity mismatch"
            } else {
                "venue evidence conflicts with an unsent Kalshi order"
            };

            assert_eq!(error.to_string(), expected);
            assert_eq!(
                native_status(&harness, rejected.client_order_id()),
                OrderStatus::Rejected
            );
            assert_eq!(native_balance(&harness), balance);
        }

        *peer.orders.lock().unwrap() = json!({"orders": [canceled], "cursor": ""});
        assert!(native_reconnect(&harness, &mut output).await.is_empty());

        *peer.submissions.outcome.lock().unwrap() = "resting".into();
        let following = native_order(&harness, "post-only-following", OrderSide::Buy, false);
        native_submit(&harness, &following, None);
        peer.submissions.ack_gate.add_permits(1);

        let following_events = native_wait(&mut output, || {
            native_status(&harness, following.client_order_id()) == OrderStatus::Accepted
                && harness
                    .exec_engine()
                    .borrow()
                    .get_client(&harness.client_id())
                    .unwrap()
                    .is_connected()
        })
        .await;

        assert_eq!(following_events.len(), 2);
        assert!(matches!(following_events[0], OrderEventAny::Submitted(_)));
        assert!(matches!(following_events[1], OrderEventAny::Accepted(_)));
        {
            let writes = peer.submissions.writes.lock().unwrap();
            assert_eq!(writes.len(), 2);
            assert_eq!(writes[0]["post_only"], true);
            assert_eq!(writes[1]["post_only"], false);
        }

        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[derive(Clone, Copy)]
enum CrossSchedule {
    HttpOnly,
    HttpThenWs,
    WsThenHttp,
    PassiveExit,
    PassiveLost,
    UnknownThenWs,
}

fn post_only_cross_notice(peer: &Peer, request: &Value) -> Value {
    let now = jiff::Timestamp::now();
    let yes = request["side"] == "bid";
    let price = request["price"]
        .as_str()
        .unwrap()
        .parse::<Decimal>()
        .unwrap();

    json!({
        "type": "user_order",
        "msg": {
            "order_id": "native-1",
            "client_order_id": request["client_order_id"],
            "user_id": "test-user",
            "created_time": now.to_string(),
            "created_ts_ms": now.as_millisecond(),
            "last_updated_ts_ms": now.as_millisecond(),
            "ticker": request["ticker"],
            "status": "canceled",
            "subaccount_number": peer.config.subaccount,
            "exchange_index": peer.config.exchange_index,
            "book_side": request["side"],
            "outcome_side": if yes { "yes" } else { "no" },
            "yes_price_dollars": request["price"],
            "no_price_dollars": (Decimal::ONE - price).to_string(),
            "initial_count_fp": request["count"],
            "fill_count_fp": "0.00",
            "remaining_count_fp": "0.00",
            "taker_fill_cost_dollars": "0.000000",
            "maker_fill_cost_dollars": "0.000000",
            "taker_fees_dollars": "0.000000",
            "maker_fees_dollars": "0.000000",
            "post_only": true,
            "last_update_reason": "PostOnlyCrossCancel"
        }
    })
}

fn dispatch_post_only_cross(
    event: ExecutionEvent,
    id: ClientOrderId,
    orders: &mut Vec<OrderEventAny>,
) {
    use nautilus_model::reports::FillReport;

    let venue = VenueOrderId::from("native-1");
    let linked =
        |fill: &FillReport| fill.client_order_id == Some(id) || fill.venue_order_id == venue;
    let has_fill = match &event {
        ExecutionEvent::Report(ExecutionReport::Fill(fill)) => linked(fill),
        ExecutionEvent::Report(ExecutionReport::OrderWithFills(_, fills)) => {
            fills.iter().any(linked)
        }
        ExecutionEvent::Report(ExecutionReport::MassStatus(status)) => {
            status.fill_reports().values().flatten().any(linked)
        }
        ExecutionEvent::Order(OrderEventAny::Filled(fill)) => {
            fill.client_order_id == id || fill.venue_order_id == venue
        }
        _ => false,
    };
    assert!(!has_fill, "unexpected linked fill: {event:?}");

    if let ExecutionEvent::Order(order) = &event
        && order.client_order_id() == id
    {
        orders.push(order.clone());
    }

    AsyncRunner::handle_exec_event(event);
}

async fn post_only_cross_account(
    output: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    id: ClientOrderId,
    orders: &mut Vec<OrderEventAny>,
) -> AccountState {
    loop {
        let event = output.recv().await.unwrap();
        let account = match &event {
            ExecutionEvent::Account(account) => Some(account.clone()),
            _ => None,
        };
        dispatch_post_only_cross(event, id, orders);

        if let Some(account) = account {
            return account;
        }
    }
}

fn post_only_cross_session(account: &AccountState) -> Option<&str> {
    account.info.as_ref()?.get("kalshi_session")?.as_str()
}

#[rstest]
#[case::unrelated(Some(("independent-order", "native-1")), "identity", true)]
#[case::client_overlap(Some(("some-other-order", "native-1")), "identity", false)]
#[case::venue_overlap(Some(("independent-order", "native-2")), "identity", false)]
#[case::both_overlap(Some(("some-other-order", "native-2")), "identity", false)]
#[case::malformed_both_overlap(
    Some(("some-other-order", "native-2")),
    r#"{"client_order_id":"some-other-order","order_id":"native-2"}"#,
    false
)]
#[case::empty(None, "{}", false)]
#[case::positive_fill(None, r#"{"fill_count":"0.25"}"#, false)]
#[case::positive_remaining(None, r#"{"remaining_count":"1.25"}"#, false)]
#[case::positive_price(None, r#"{"average_fill_price":"0.6000"}"#, false)]
#[case::positive_fee(
    None,
    r#"{"fill_count":null,"remaining_count":"0.00","average_fee_paid":"0.0200"}"#,
    false
)]
#[case::duplicate_fill_first(None, r#"{"fill_count":"0.25","fill_count":"0.00"}"#, false)]
#[case::duplicate_fill_last(None, r#"{"fill_count":"0.00","fill_count":"0.25"}"#, false)]
#[case::duplicate_client_first(
    Some(("some-other-order", "native-1")),
    r#"{"client_order_id":"some-other-order","client_order_id":"unrelated-order"}"#,
    false
)]
#[case::duplicate_client_last(
    Some(("some-other-order", "native-1")),
    r#"{"client_order_id":"unrelated-order","client_order_id":"some-other-order"}"#,
    false
)]
#[case::duplicate_venue_first(
    Some(("independent-order", "native-2")),
    r#"{"order_id":"native-2","order_id":"other-venue"}"#,
    false
)]
#[case::duplicate_venue_last(
    Some(("independent-order", "native-2")),
    r#"{"order_id":"other-venue","order_id":"native-2"}"#,
    false
)]
#[case::numeric_fill(None, r#"{"fill_count":0.25}"#, false)]
#[case::numeric_economics(None, r#"{"average_fill_price":0.60,"average_fee_paid":0.02}"#, false)]
#[case::zero_only(None, r#"{"fill_count":"0.00","fill_count":0.00}"#, false)]
#[case::duplicate_unrelated(
    Some(("independent-order", "native-1")),
    r#"{"order_id":"native-2","order_id":"other-venue","client_order_id":"unrelated-order"}"#,
    true
)]
#[case::nested_client(
    Some(("some-other-order", "native-1")),
    r#"{"orders":[{"client_order_id":"unrelated-order"},{"client_order_id":"some-other-order"}]}"#,
    false
)]
#[case::nested_duplicate_venue(
    Some(("independent-order", "native-2")),
    r#"{"order":{"order_id":"native-2","order_id":"other-venue"}}"#,
    false
)]
#[case::nested_numeric_remaining(
    None,
    r#"{"orders":[[{"remaining_count":0.25,"remaining_count":"0.00"}]]}"#,
    false
)]
#[case::fix3_amount_extra_zeros(
    None,
    r#"{"fill_count":"0.25000000000000000000000000000000"}"#,
    false
)]
#[case::fix3_amount_precise(None, r#"{"fill_count":"0.2500000000000000000000000000001"}"#, false)]
#[case::fix3_amount_precise_reverse(
    None,
    r#"{"fill_count":0,"fill_count":"0.2500000000000000000000000000001"}"#,
    false
)]
#[case::fix3_raw_long_fee_first(
    None,
    r#"{"average_fee_paid":"0.25000000000000000000000000000000","average_fee_paid":"0.00"}"#,
    false
)]
#[case::fix3_raw_long_fee_last(
    None,
    r#"{"average_fee_paid":"0.00","average_fee_paid":"0.25000000000000000000000000000000"}"#,
    false
)]
#[case::fix3_raw_long_price_first(
    None,
    r#"{"average_fill_price":"0.25000000000000000000000000000000","average_fill_price":"0.00"}"#,
    false
)]
#[case::fix3_raw_long_price_last(
    None,
    r#"{"average_fill_price":"0.00","average_fill_price":"0.25000000000000000000000000000000"}"#,
    false
)]
#[case::fix3_raw_long_remaining_first(
    None,
    r#"{"remaining_count":"0.25000000000000000000000000000000","remaining_count":"0.00"}"#,
    false
)]
#[case::fix3_raw_long_remaining_last(
    None,
    r#"{"remaining_count":"0.00","remaining_count":"0.25000000000000000000000000000000"}"#,
    false
)]
#[case::fix3_typed_client_end(
    Some(("some-other-order", "native-1")),
    r#"{"order_id":"other-venue","client_order_id":"unrelated-order","fill_count":"0.00","remaining_count":"1.25","ts_ms":1798460000000,"orders":[{"client_order_id":"some-other-order"}]}"#,
    false
)]
#[case::fix3_typed_client_repeated(
    Some(("some-other-order", "native-1")),
    r#"{"order_id":"other-venue","client_order_id":"unrelated-order","fill_count":"0.00","remaining_count":"1.25","ts_ms":1798460000000,"orders":[{"client_order_id":"some-other-order","client_order_id":"unrelated-order"}]}"#,
    false
)]
#[case::fix3_typed_client_start(
    Some(("some-other-order", "native-1")),
    r#"{"orders":[{"client_order_id":"some-other-order"}],"ts_ms":1798460000000,"order_id":"other-venue","client_order_id":"unrelated-order","fill_count":"0.00","remaining_count":"1.25"}"#,
    false
)]
#[case::fix3_typed_reverse_client(
    Some(("some-other-order", "native-1")),
    r#"{"order_id":"other-venue","client_order_id":"unrelated-order","fill_count":"0.00","remaining_count":"1.25","ts_ms":1798460000000,"orders":[{"client_order_id":"unrelated","client_order_id":"some-other-order"}]}"#,
    false
)]
#[case::fix3_typed_reverse_venue(
    Some(("independent-order", "native-2")),
    r#"{"order_id":"other-venue","client_order_id":"unrelated-order","fill_count":"0.00","remaining_count":"1.25","ts_ms":1798460000000,"orders":[{"order_id":"unrelated","order_id":"native-2"}]}"#,
    false
)]
#[case::fix3_typed_venue_end(
    Some(("independent-order", "native-2")),
    r#"{"order_id":"other-venue","client_order_id":"unrelated-order","fill_count":"0.00","remaining_count":"1.25","ts_ms":1798460000000,"orders":[{"order_id":"native-2"}]}"#,
    false
)]
#[case::fix3_typed_venue_repeated(
    Some(("independent-order", "native-2")),
    r#"{"order_id":"other-venue","client_order_id":"unrelated-order","fill_count":"0.00","remaining_count":"1.25","ts_ms":1798460000000,"orders":[{"order_id":"native-2","order_id":"other-venue"}]}"#,
    false
)]
#[case::fix3_typed_venue_start(
    Some(("independent-order", "native-2")),
    r#"{"orders":[{"order_id":"native-2"}],"ts_ms":1798460000000,"order_id":"other-venue","client_order_id":"unrelated-order","fill_count":"0.00","remaining_count":"1.25"}"#,
    false
)]
#[case::fix3_intern_orders(
    Some(("some-other-order", "native-1")),
    r#"{"extra":[{"order_id":"sol6040-fix3-orders-0"},{"order_id":"sol6040-fix3-orders-1"},{"order_id":"sol6040-fix3-orders-2"},{"order_id":"sol6040-fix3-orders-3"},{"order_id":"sol6040-fix3-orders-4"},{"order_id":"sol6040-fix3-orders-5"},{"order_id":"sol6040-fix3-orders-6"},{"order_id":"sol6040-fix3-orders-7"}]}"#,
    true
)]
#[case::fix3_amount_zero_long(None, r#"{"fill_count":"0.0000000000000000000000000000000"}"#, false)]
#[case::fix3_control_unrelated_client(
    Some(("some-other-order", "native-1")),
    r#"{"order_id":"other-venue","client_order_id":"unrelated-order","fill_count":"0.00","remaining_count":"1.25","ts_ms":1798460000000,"orders":[{"client_order_id":"unrelated-order"}]}"#,
    true
)]
#[case::fix3_control_unrelated_venue(
    Some(("independent-order", "native-2")),
    r#"{"order_id":"other-venue","client_order_id":"unrelated-order","fill_count":"0.00","remaining_count":"1.25","ts_ms":1798460000000,"orders":[{"order_id":"other-venue"}]}"#,
    true
)]
#[case::fix3_intern_control(
    Some(("some-other-order", "native-1")),
    r#"{"extra":[{"note":"sol6040-fix3-control-0"},{"note":"sol6040-fix3-control-1"},{"note":"sol6040-fix3-control-2"},{"note":"sol6040-fix3-control-3"},{"note":"sol6040-fix3-control-4"},{"note":"sol6040-fix3-control-5"},{"note":"sol6040-fix3-control-6"},{"note":"sol6040-fix3-control-7"}]}"#,
    true
)]
#[case::fix3_long_fill_first(
    None,
    r#"{"fill_count":"0.25000000000000000000000000000000","fill_count":"0.00"}"#,
    false
)]
#[case::fix3_long_fill_last(
    None,
    r#"{"fill_count":"0.00","fill_count":"0.25000000000000000000000000000000"}"#,
    false
)]
#[case::fix3_negative_strings(
    None,
    r#"{"fill_count":"-0.25","remaining_count":"-0.25000000000000000000000000000000"}"#,
    false
)]
#[case::fix3_invalid_fixed_point(
    None,
    r#"{"fill_count":"0.25.0","remaining_count":"+1.25","average_fill_price":".25","average_fee_paid":"1."}"#,
    false
)]
#[tokio::test]
async fn post_only_cross_retains_create_response_evidence(
    #[case] overlapping: Option<(&str, &str)>,
    #[case] response: &str,
    #[case] eligible: bool,
) {
    let raw_ids: Vec<_> = response
        .split('"')
        .filter(|part| part.starts_with("sol6040-fix3-"))
        .collect();

    let interned = || {
        raw_ids
            .iter()
            .filter(|id| ustr::Ustr::from_existing(id).is_some())
            .count()
    };

    assert_eq!(interned(), 0, "raw response sentinels before submission");

    Box::pin(tokio::time::timeout(Duration::from_secs(60), async {
        let peer = Peer::with_timeout(None, 12).await;
        peer.balance.lock().unwrap()["balance_dollars"] = "10.0001".into();
        let (harness, mut output, _data) = native_consumer(&peer).await;

        let connected = || {
            harness.exec_engine().borrow().get_client(&harness.client_id()).unwrap().is_connected()
        };

        let current_account = || {
            harness.cache().borrow().account(&harness.account_id()).unwrap().last_event().unwrap()
        };

        let (target, venue) = overlapping.unwrap_or(("malformed-target", "native-1"));
        let id = ClientOrderId::from(target);
        let mut events = Vec::new();

        let submissions = if overlapping.is_some() {
            vec![(target, "unknown"), ("ack-owner", response)]
        } else {
            vec![(target, response)]
        };

        for &(client, mode) in &submissions {
            let previous = current_account();
            assert!(connected());
            *peer.submissions.outcome.lock().unwrap() = mode.into();
            let order = native_order(&harness, client, OrderSide::Buy, true);
            native_submit(&harness, &order, None);
            peer.submissions.written.notified().await;

            let submitted = native_wait(&mut output, || {
                native_status(&harness, order.client_order_id()) == OrderStatus::Submitted
            }).await;

            events.extend(submitted.into_iter().filter(|event| event.client_order_id() == id));
            peer.submissions.ack_gate.add_permits(1);

            loop {
                let account = post_only_cross_account(&mut output, id, &mut events).await;
                if post_only_cross_session(&account).is_some_and(|session| {
                    Some(session) != post_only_cross_session(&previous)
                }) && connected() {
                    break;
                }
            }

            assert_eq!(native_status(&harness, order.client_order_id()), OrderStatus::Submitted);
        }

        let held = dec("0.7500") * Decimal::from(submissions.len());
        assert_eq!(native_balance(&harness).locked.as_decimal(), held);
        let request = peer.submissions.writes.lock().unwrap()[0].clone();
        let mut notice = post_only_cross_notice(&peer, &request);
        notice["msg"]["order_id"] = venue.into();
        assert!(peer.orders.lock().unwrap()["orders"].as_array().unwrap().is_empty());
        assert!(peer.fills.lock().unwrap()["fills"].as_array().unwrap().is_empty());

        let previous = current_account();
        peer.cutoff_gate.forget_permits(peer.cutoff_gate.available_permits());
        peer.cutoff_read.notified().await;
        assert!(connected());
        *peer.notification.lock().unwrap() = Some(notice);
        peer.notification_ready.notify_one();
        wait_for_cross_notice(&connected).await;

        while let Ok(event) = output.try_recv() {
            dispatch_post_only_cross(event, id, &mut events);
        }

        assert_eq!(native_balance(&harness).locked.as_decimal(), held);

        peer.cutoff_gate.add_permits(1);

        let incomplete = loop {
            let account = post_only_cross_account(&mut output, id, &mut events).await;
            if post_only_cross_session(&account) != post_only_cross_session(&previous) {
                break account;
            }
        };

        assert!(post_only_cross_session(&incomplete).is_none());
        assert_eq!(native_status(&harness, id), OrderStatus::Submitted);
        assert_eq!(incomplete.balances[0].locked.as_decimal(), held);
        peer.cutoff_read.notified().await;
        peer.order_responses.lock().unwrap().clear();
        peer.cutoff_gate.add_permits(1);
        let recovered = post_only_cross_account(&mut output, id, &mut events).await;
        assert!(peer.order_responses.lock().unwrap().iter().any(|path| path.contains("status=resting")));
        let recovered_session = post_only_cross_session(&recovered).is_some();
        let ready = connected();

        let observed = (native_status(&harness, id), events.iter().filter(|event| {
            matches!(event, OrderEventAny::Rejected(rejection) if rejection.due_post_only && !rejection.reconciliation)
        }).count(), native_balance(&harness).locked.as_decimal());

        assert_eq!(native_balance(&harness), recovered.balances[0]);

        if overlapping.is_some() {
            assert_eq!(native_status(&harness, ClientOrderId::from("ack-owner")), OrderStatus::Submitted);
        }

        assert_eq!(peer.submissions.writes.lock().unwrap().len(), submissions.len());
        native_disconnect(&harness).await;

        let expected = if eligible {
            (OrderStatus::Rejected, 1, held - dec("0.7500"))
        } else {
            (OrderStatus::Submitted, 0, held)
        };

        assert_eq!(
            (observed, recovered_session, ready),
            (expected, eligible, eligible),
            "retained create response {response} for target {target}, venue {venue}",
        );
    })).await.unwrap();

    assert_eq!(
        interned(),
        0,
        "interned raw response sentinels after teardown ({} sentinels)",
        raw_ids.len(),
    );
}

#[rstest]
#[case::truncated_notice_first(r#"{"order_id":"native-1","fill_count":"#, true, false, false)]
#[case::truncated_reply_first(r#"{"order_id":"native-1","fill_count":"#, false, false, false)]
#[case::truncated_before_identity("{", false, false, false)]
#[case::trailing_bytes("{} trailing", false, false, false)]
#[case::empty_body("unreadable-empty", false, false, false)]
#[case::non_json("unreadable-text", false, false, false)]
#[case::invalid_utf8("unreadable-utf8", false, false, false)]
#[case::empty_object_notice_first("{}", true, false, false)]
#[case::empty_object_reply_first("{}", false, false, false)]
#[case::lost_before_headers("disconnect", true, false, true)]
#[case::unknown_503("unknown", false, false, true)]
#[case::gtd_null("unknown", false, true, false)]
#[case::duplicate_client("duplicate", false, false, false)]
#[tokio::test]
async fn post_only_cross_literal_wire_evidence(
    #[case] mode: &str,
    #[case] notice_first: bool,
    #[case] gtd: bool,
    #[case] eligible: bool,
) {
    Box::pin(tokio::time::timeout(Duration::from_secs(45), async {
        let peer = Peer::with_timeout(None, 12).await;
        peer.balance.lock().unwrap()["balance_dollars"] = "10.0001".into();
        *peer.submissions.outcome.lock().unwrap() = mode.into();
        let (harness, mut output, _data) = native_consumer(&peer).await;

        let connected = || {
            harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected()
        };

        let order = if gtd {
            let expiry = get_atomic_clock_realtime().get_time_ns().as_seconds() + 120;
            native_order_builder(&harness, "literal-evidence", OrderSide::Buy)
                .time_in_force(TimeInForce::Gtd)
                .expire_time(UnixNanos::from(expiry * 1_000_000_000))
                .post_only(true)
                .build()
        } else {
            native_order(&harness, "literal-evidence", OrderSide::Buy, true)
        };

        let id = order.client_order_id();
        native_submit(&harness, &order, None);
        peer.submissions.written.notified().await;

        let mut events = native_wait(&mut output, || {
            native_status(&harness, id) == OrderStatus::Submitted
        })
        .await;

        let held = native_balance(&harness);
        assert_eq!(held.total.as_decimal(), dec("10.0001"));
        assert_eq!(held.locked.as_decimal(), dec("0.7500"));
        let request = peer.submissions.writes.lock().unwrap()[0].clone();
        let mut notice = post_only_cross_notice(&peer, &request);
        notice["msg"]["expiration_time"] = Value::Null;
        notice["msg"]["expiration_ts_ms"] = Value::Null;

        if !notice_first {
            let previous = harness
                .cache()
                .borrow()
                .account(&harness.account_id())
                .unwrap()
                .last_event()
                .unwrap();
            peer.submissions.ack_gate.add_permits(1);

            loop {
                let account = post_only_cross_account(&mut output, id, &mut events).await;
                if post_only_cross_session(&account).is_some()
                    && post_only_cross_session(&account) != post_only_cross_session(&previous)
                    && connected()
                {
                    break;
                }
            }
        }

        peer.cutoff_gate
            .forget_permits(peer.cutoff_gate.available_permits());
        peer.cutoff_read.notified().await;
        *peer.notification.lock().unwrap() = Some(notice.clone());
        peer.notification_ready.notify_one();
        wait_for_cross_notice(&connected).await;
        assert!(matches!(events.as_slice(), [OrderEventAny::Submitted(_)]));
        assert_eq!(native_balance(&harness), held);

        if notice_first {
            peer.submissions.ack_gate.add_permits(1);
        }

        peer.cutoff_gate.add_permits(1);
        let first = post_only_cross_account(&mut output, id, &mut events).await;
        assert!(post_only_cross_session(&first).is_none());
        assert_eq!(first.balances[0], held);

        peer.cutoff_read.notified().await;
        peer.cutoff_gate.add_permits(1);
        let account = post_only_cross_account(&mut output, id, &mut events).await;
        assert_eq!(post_only_cross_session(&account).is_some(), eligible);
        assert_eq!(connected(), eligible);

        if eligible {
            assert!(matches!(
                events.as_slice(),
                [OrderEventAny::Submitted(submitted), OrderEventAny::Rejected(event)]
                if event.due_post_only && !event.reconciliation
                    && submitted.causation_id.is_some() && event.causation_id == submitted.causation_id
            ));
            assert_eq!(native_status(&harness, id), OrderStatus::Rejected);
            assert_eq!(account.balances[0].locked.as_decimal(), Decimal::ZERO);
        } else {
            assert_eq!(account.balances[0], held);

            peer.cutoff_read.notified().await;

            let query = QueryOrder::new(
                order.trader_id(),
                Some(harness.client_id()),
                order.strategy_id(),
                order.instrument_id(),
                id,
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            );

            harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .query_order(query)
                .unwrap();

            if gtd {
                // An otherwise complete repeat cannot cure the earlier incomplete notice
                notice["msg"]
                    .as_object_mut()
                    .unwrap()
                    .remove("expiration_time");
                notice["msg"]
                    .as_object_mut()
                    .unwrap()
                    .remove("expiration_ts_ms");
                *peer.notification.lock().unwrap() = Some(notice);
                peer.notification_ready.notify_one();
            }

            peer.cutoff_gate.add_permits(1);
            let account = post_only_cross_account(&mut output, id, &mut events).await;
            assert!(post_only_cross_session(&account).is_none());
            assert!(!connected());
            assert_eq!(native_status(&harness, id), OrderStatus::Submitted);
            assert!(matches!(events.as_slice(), [OrderEventAny::Submitted(_)]));
            assert_eq!(account.balances[0], held);

            if !gtd {
                // Positive venue evidence still uses the ordinary acceptance path
                let fixtures =
                    serde_json::from_str(include_str!("../../test_data/rest_responses.json"))
                        .unwrap();
                SubmissionPeer::create(&request, &fixtures, &peer.orders, "resting", "native-1");
                *peer.order_lookup.lock().unwrap() =
                    Some(peer.orders.lock().unwrap()["orders"][0].clone());
                peer.cutoff_gate.add_permits(2);
                let account = post_only_cross_account(&mut output, id, &mut events).await;
                assert!(post_only_cross_session(&account).is_some());
                assert!(connected());
                assert_eq!(native_status(&harness, id), OrderStatus::Accepted);
                assert_eq!(account.balances[0], held);
                assert!(matches!(
                    events.as_slice(),
                    [OrderEventAny::Submitted(_), OrderEventAny::Accepted(_),]
                ));
            }
        }

        assert!(
            peer.fills.lock().unwrap()["fills"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert_eq!(peer.submissions.writes.lock().unwrap().len(), 1);
        native_disconnect(&harness).await;
    }))
    .await
    .unwrap();
}

async fn wait_for_cross_notice(connected: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while connected() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("private cross notice did not invalidate the connected session");
}

#[rstest]
#[case::gtc_503_then_notice(false)]
#[case::gtd_notice_then_lost(true)]
#[tokio::test]
async fn post_only_cross_unknown_recovery(#[case] passive_exit: bool) {
    post_only_cross_lifecycle(if passive_exit {
        CrossSchedule::PassiveLost
    } else {
        CrossSchedule::UnknownThenWs
    })
    .await;
}

#[rstest]
#[case::pending_then_accepted("resting")]
#[case::pending_then_refused("reject")]
#[tokio::test]
async fn post_only_cross_waits_for_create(#[case] outcome: &str) {
    tokio::time::timeout(Duration::from_secs(30), async {
        let peer = Peer::with_timeout(None, 12).await;
        peer.balance.lock().unwrap()["balance_dollars"] = "10.0001".into();
        *peer.submissions.outcome.lock().unwrap() = if outcome == "resting" {
            "accepted-without-row"
        } else {
            outcome
        }
        .into();

        let (harness, mut output, _data) = native_consumer(&peer).await;
        let order = native_order(&harness, "cross-pending", OrderSide::Buy, true);
        let id = order.client_order_id();
        native_submit(&harness, &order, None);
        peer.submissions.written.notified().await;

        let mut events = native_wait(&mut output, || {
            native_status(&harness, id) == OrderStatus::Submitted
        })
        .await;

        let held = native_balance(&harness);
        assert_eq!(held.locked.as_decimal(), dec("0.7500"));

        let request = peer.submissions.writes.lock().unwrap()[0].clone();

        let connected = || {
            harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected()
        };

        peer.cutoff_gate
            .forget_permits(peer.cutoff_gate.available_permits());
        let cutoff = peer.cutoff_read.notified();
        assert!(connected());
        *peer.notification.lock().unwrap() = Some(post_only_cross_notice(&peer, &request));
        peer.notification_ready.notify_one();
        cutoff.await;
        wait_for_cross_notice(&connected).await;
        let fresh = peer.cutoff_read.notified();
        peer.cutoff_gate.add_permits(1);
        let pass = post_only_cross_account(&mut output, id, &mut events).await;
        assert_eq!(pass.balances[0], held);
        assert!(post_only_cross_session(&pass).is_none());
        assert!(matches!(events.as_slice(), [OrderEventAny::Submitted(_)]));
        assert_eq!(native_status(&harness, id), OrderStatus::Submitted);

        // The first pass may have started before the notice. Finish a fresh pass
        // with the same create still pending so chronology cannot mask the guard.
        fresh.await;
        peer.order_responses.lock().unwrap().clear();
        peer.cutoff_gate.add_permits(1);
        let pass = post_only_cross_account(&mut output, id, &mut events).await;
        assert!(
            peer.order_responses
                .lock()
                .unwrap()
                .iter()
                .any(|path| path.contains("status=resting"))
        );
        assert_eq!(native_status(&harness, id), OrderStatus::Submitted);
        assert_eq!(pass.balances[0], held);
        assert!(post_only_cross_session(&pass).is_none());
        assert!(matches!(events.as_slice(), [OrderEventAny::Submitted(_)]));

        let final_status = if outcome == "resting" {
            let fixtures: Value =
                serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
            SubmissionPeer::create(&request, &fixtures, &peer.orders, "resting", "native-1");
            *peer.order_lookup.lock().unwrap() =
                Some(peer.orders.lock().unwrap()["orders"][0].clone());
            OrderStatus::Accepted
        } else {
            OrderStatus::Rejected
        };

        peer.submissions.ack_gate.add_permits(1);
        events
            .extend(native_wait(&mut output, || native_status(&harness, id) == final_status).await);
        assert_eq!(peer.submissions.writes.lock().unwrap().len(), 1);

        match events.as_slice() {
            [
                OrderEventAny::Submitted(_),
                OrderEventAny::Accepted(accepted),
            ] if outcome == "resting" => {
                assert_eq!(accepted.venue_order_id.as_str(), "native-1");
                assert_eq!(native_balance(&harness), held);
            }
            [
                OrderEventAny::Submitted(_),
                OrderEventAny::Rejected(rejected),
            ] if outcome == "reject" => {
                assert!(!rejected.due_post_only);
                let released = post_only_cross_account(&mut output, id, &mut events).await;
                assert_eq!(released.balances[0].locked.as_decimal(), Decimal::ZERO);
            }
            _ => panic!("unexpected order transcript: {events:?}"),
        }

        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[rstest]
#[case::no_notice_503("unknown")]
#[case::no_notice_lost("disconnect")]
#[tokio::test]
async fn post_only_cross_missing_without_notice(#[case] outcome: &str) {
    tokio::time::timeout(Duration::from_secs(30), async {
        let peer = Peer::with_timeout(None, 12).await;
        peer.balance.lock().unwrap()["balance_dollars"] = "10.0001".into();
        *peer.submissions.outcome.lock().unwrap() = outcome.into();
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let order = native_order(&harness, "cross-no-notice", OrderSide::Buy, true);
        let id = order.client_order_id();
        native_submit(&harness, &order, None);
        peer.submissions.written.notified().await;

        let mut events = native_wait(&mut output, || {
            native_status(&harness, id) == OrderStatus::Submitted
        })
        .await;

        let held = native_balance(&harness);
        assert_eq!(held.total.as_decimal(), dec("10.0001"));
        assert_eq!(held.locked.as_decimal(), dec("0.7500"));
        assert_eq!(held.free.as_decimal(), dec("9.2501"));
        peer.submissions.ack_gate.add_permits(1);

        for _ in 0..2 {
            let account = post_only_cross_account(&mut output, id, &mut events).await;
            assert!(post_only_cross_session(&account).is_some());
            assert_eq!(account.balances[0], held);
        }

        assert_eq!(native_status(&harness, id), OrderStatus::Submitted);
        assert!(matches!(events.as_slice(), [OrderEventAny::Submitted(_)]));
        assert_eq!(peer.submissions.writes.lock().unwrap().len(), 1);
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[derive(Clone, Copy)]
enum CrossRead {
    Opening,
    Positions,
    Closing,
}

#[rstest]
#[case::positions_pending(CrossRead::Positions, false)]
#[case::closing_pending(CrossRead::Closing, false)]
#[case::positions_ambiguous(CrossRead::Positions, true)]
#[case::closing_ambiguous(CrossRead::Closing, true)]
#[tokio::test]
async fn post_only_cross_resting_row_blocks(#[case] phase: CrossRead, #[case] ambiguous: bool) {
    post_only_cross_during_read(phase, ambiguous, true).await;
}

#[rstest]
#[case::empty_opening(CrossRead::Opening)]
#[case::empty_positions(CrossRead::Positions)]
#[case::empty_closing(CrossRead::Closing)]
#[tokio::test]
async fn post_only_cross_requires_later_pass(#[case] phase: CrossRead) {
    post_only_cross_during_read(phase, true, false).await;
}

async fn post_only_cross_during_read(phase: CrossRead, ambiguous: bool, resting: bool) {
    tokio::time::timeout(Duration::from_secs(30), async {
        let peer = Peer::with_timeout(None, 12).await;
        peer.balance.lock().unwrap()["balance_dollars"] = "10.0001".into();
        *peer.submissions.outcome.lock().unwrap() =
            if ambiguous { "unknown" } else { "resting" }.into();
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let initial = harness
            .cache()
            .borrow()
            .account(&harness.account_id())
            .unwrap()
            .last_event()
            .unwrap();
        let order = native_order(&harness, "cross-during-read", OrderSide::Buy, true);
        let id = order.client_order_id();

        let connected = || {
            harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected()
        };

        native_submit(&harness, &order, None);
        peer.submissions.written.notified().await;
        let request = peer.submissions.writes.lock().unwrap()[0].clone();

        let mut events = native_wait(&mut output, || {
            native_status(&harness, id) == OrderStatus::Submitted
        })
        .await;

        let held = native_balance(&harness);
        assert_eq!(held.locked.as_decimal(), dec("0.7500"));

        if ambiguous {
            peer.submissions.ack_gate.add_permits(1);

            loop {
                let account = post_only_cross_account(&mut output, id, &mut events).await;

                if connected()
                    && post_only_cross_session(&account).is_some()
                    && post_only_cross_session(&account) != post_only_cross_session(&initial)
                {
                    assert_eq!(account.balances[0], held);
                    break;
                }
            }
        }

        let reads = peer.balance_reads.load(Ordering::SeqCst);
        let gated_positions = peer.gated_position_reads.load(Ordering::SeqCst);
        peer.order_responses.lock().unwrap().clear();

        match phase {
            CrossRead::Opening | CrossRead::Closing => {
                peer.balance_gate
                    .forget_permits(peer.balance_gate.available_permits());

                if matches!(phase, CrossRead::Closing) {
                    peer.balance_gate.add_permits(1);
                }
            }
            CrossRead::Positions => {
                peer.position_gate
                    .forget_permits(peer.position_gate.available_permits());
            }
        }

        let mut notice = post_only_cross_notice(&peer, &request);

        if resting {
            let fixtures: Value =
                serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();

            if ambiguous {
                SubmissionPeer::create(&request, &fixtures, &peer.orders, "resting", "native-1");
            }

            let row = peer.orders.lock().unwrap()["orders"][0].clone();
            *peer.order_lookup.lock().unwrap() = Some(row);
            // Keep the notice older than the authoritative row while retaining its identity.
            notice["msg"]["last_updated_ts_ms"] = 1_u64.into();
        }

        match phase {
            CrossRead::Positions => {
                while !peer
                    .order_responses
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|target| target.contains("status=resting"))
                {
                    tokio::task::yield_now().await;
                }

                while peer.gated_position_reads.load(Ordering::SeqCst) == gated_positions {
                    peer.position_read.notified().await;
                }

                assert_eq!(peer.position_gate.available_permits(), 0);
            }
            CrossRead::Opening | CrossRead::Closing => {
                let expected = reads
                    + if matches!(phase, CrossRead::Closing) {
                        2
                    } else {
                        1
                    };

                while peer.balance_reads.load(Ordering::SeqCst) < expected {
                    peer.balance_read.notified().await;
                }
            }
        }

        if !matches!(phase, CrossRead::Opening) {
            let requests = peer.order_responses.lock().unwrap();
            assert!(requests.iter().any(
                |target| target.starts_with("/portfolio/orders?") && target.contains("min_ts=")
            ));
            assert!(
                requests
                    .iter()
                    .any(|target| target.starts_with("/historical/orders?"))
            );
            assert!(
                requests
                    .iter()
                    .any(|target| target.contains("status=resting"))
            );
        }

        assert!(connected());
        *peer.notification.lock().unwrap() = Some(notice);
        peer.notification_ready.notify_one();
        wait_for_cross_notice(&connected).await;

        while let Ok(event) = output.try_recv() {
            dispatch_post_only_cross(event, id, &mut events);
        }

        assert_eq!(native_status(&harness, id), OrderStatus::Submitted);
        assert_eq!(native_balance(&harness), held);
        assert!(matches!(events.as_slice(), [OrderEventAny::Submitted(_)]));

        match phase {
            CrossRead::Positions => peer
                .position_gate
                .add_permits(tokio::sync::Semaphore::MAX_PERMITS),
            CrossRead::Opening | CrossRead::Closing => peer
                .balance_gate
                .add_permits(tokio::sync::Semaphore::MAX_PERMITS),
        }

        let first = post_only_cross_account(&mut output, id, &mut events).await;

        if resting {
            assert_eq!(first.balances[0], held);
            assert_eq!(native_status(&harness, id), OrderStatus::Accepted);
            assert!(matches!(
                events.as_slice(),
                [OrderEventAny::Submitted(_), OrderEventAny::Accepted(_)]
            ));
            assert!(post_only_cross_session(&first).is_some());
            assert!(connected());

            let final_account = if ambiguous {
                first
            } else {
                peer.submissions.ack_gate.add_permits(1);
                post_only_cross_account(&mut output, id, &mut events).await
            };

            assert!(post_only_cross_session(&final_account).is_some());
            assert!(connected());
            assert_eq!(final_account.balances[0], held);
            assert_eq!(native_balance(&harness), held);
            let cache = harness.cache().borrow();
            let accepted = cache.order(&id).unwrap();
            assert_eq!(
                accepted.venue_order_id(),
                Some(VenueOrderId::from("native-1"))
            );
            assert_eq!(accepted.leaves_qty(), Quantity::from("1.25"));
        } else {
            assert_eq!(native_status(&harness, id), OrderStatus::Submitted);
            assert_eq!(first.balances[0], held);
            assert!(post_only_cross_session(&first).is_none());
            let later = post_only_cross_account(&mut output, id, &mut events).await;
            assert_eq!(
                native_status(&harness, id),
                OrderStatus::Rejected,
                "fresh pass must resolve the cross"
            );
            assert!(post_only_cross_session(&later).is_some());
            assert_eq!(later.balances[0].locked.as_decimal(), Decimal::ZERO);
        }

        assert_eq!(events.len(), 2);
        assert_eq!(peer.submissions.writes.lock().unwrap().len(), 1);
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[rstest]
#[tokio::test]
async fn post_only_cross_fill_blocks() {
    tokio::time::timeout(Duration::from_secs(30), async {
        let peer = Peer::with_timeout(None, 12).await;
        *peer.submissions.outcome.lock().unwrap() = "unknown".into();
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let order = native_order(&harness, "cross-partial", OrderSide::Buy, true);
        let id = order.client_order_id();
        native_submit(&harness, &order, None);
        peer.submissions.written.notified().await;

        let mut events = native_wait(&mut output, || {
            native_status(&harness, id) == OrderStatus::Submitted
        })
        .await;

        peer.submissions.ack_gate.add_permits(1);
        let recovered = post_only_cross_account(&mut output, id, &mut events).await;
        assert!(post_only_cross_session(&recovered).is_some());

        let request = peer.submissions.writes.lock().unwrap()[0].clone();
        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let notice = post_only_cross_notice(&peer, &request);
        peer.cutoff_gate
            .forget_permits(peer.cutoff_gate.available_permits());
        let cutoff = peer.cutoff_read.notified();
        *peer.notification.lock().unwrap() = Some(notice);
        peer.notification_ready.notify_one();
        cutoff.await;
        SubmissionPeer::create(&request, &fixtures, &peer.orders, "resting", "native-1");
        assert_eq!(
            native_fill_for_order(&peer, id.as_str(), "0.25", false),
            dec("0.8500")
        );
        *peer.order_lookup.lock().unwrap() = Some(peer.orders.lock().unwrap()["orders"][0].clone());
        let trade = peer.fills.lock().unwrap()["fills"][0]["fill_id"]
            .as_str()
            .unwrap()
            .to_owned();
        peer.cutoff_gate
            .add_permits(tokio::sync::Semaphore::MAX_PERMITS);
        events.extend(
            native_wait(&mut output, || {
                native_status(&harness, id) == OrderStatus::PartiallyFilled
                    && native_balance(&harness).total.as_decimal() == dec("0.8500")
            })
            .await,
        );

        let balance = native_balance(&harness);
        assert_eq!(balance.locked.as_decimal(), dec("0.6000"));
        assert_eq!(balance.free.as_decimal(), dec("0.2500"));
        assert!(matches!(
            events.as_slice(),
            [OrderEventAny::Submitted(_), OrderEventAny::Accepted(_), OrderEventAny::Filled(fill)]
            if fill.trade_id.as_str() == trade
                    && fill.last_qty == Quantity::from("0.25")
                    && fill.last_px == Price::from("0.60")
                    && fill.commission == Some(Money::from_decimal_exact(dec("0.0001"), Currency::USD()).unwrap())
        ));
        let net: Decimal = harness
            .cache()
            .borrow()
            .positions_open(
                None,
                Some(&order.instrument_id()),
                None,
                Some(&harness.account_id()),
                None,
            )
            .iter()
            .map(|position| position.signed_decimal_qty())
            .sum();
        assert_eq!(net, dec("0.25"));
        assert_eq!(peer.submissions.writes.lock().unwrap().len(), 1);
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[rstest]
#[case::http_only(CrossSchedule::HttpOnly)]
#[case::http_then_ws(CrossSchedule::HttpThenWs)]
#[case::ws_then_http(CrossSchedule::WsThenHttp)]
#[tokio::test]
async fn post_only_cross_recovery_without_order_row(#[case] schedule: CrossSchedule) {
    post_only_cross_lifecycle(schedule).await;
}

#[rstest]
#[tokio::test]
async fn post_only_cross_passive_exit_during_recovery() {
    post_only_cross_lifecycle(CrossSchedule::PassiveExit).await;
}

async fn post_only_cross_lifecycle(schedule: CrossSchedule) {
    tokio::time::timeout(Duration::from_secs(30), async {
        let peer = Peer::with_timeout(None, 10).await;
        peer.balance.lock().unwrap()["balance_dollars"] = "10.0001".into();
        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        *peer.orders.lock().unwrap() = fixtures["empty_orders"].clone();
        *peer.orders_archive.lock().unwrap() = Some(fixtures["empty_orders"].clone());
        *peer.fills.lock().unwrap() = fixtures["empty_fills"].clone();
        assert!(peer.order_lookup.lock().unwrap().is_none());
        *peer.submissions.outcome.lock().unwrap() = match schedule {
            CrossSchedule::PassiveLost => "disconnect",
            CrossSchedule::UnknownThenWs => "unknown",
            _ => "post-only-no-row",
        }
        .into();

        if matches!(schedule, CrossSchedule::UnknownThenWs) {
            resting_bootstrap(&peer, &bootstrap_instrument());
        }

        let passive_exit = matches!(
            schedule,
            CrossSchedule::PassiveExit | CrossSchedule::PassiveLost
        );

        let (harness, mut output, _data, opening) = if passive_exit {
            peer.market.lock().unwrap()["open_time"] = "2020-01-01T00:00:00Z".into();
            peer.market.lock().unwrap()["close_time"] = "2100-01-01T00:00:00Z".into();
            let instrument = bootstrap_instrument();
            let (harness, mut client, mut output, data) =
                bootstrap_consumer(&peer, &instrument, false);
            let position_id = PositionId::from(format!("{}-NATIVE-001", instrument.id));
            let opening = bootstrap_strategy_position(
                &harness,
                &instrument,
                OrderSide::Buy,
                position_id,
                "NATIVE-001".into(),
            );
            let mut row = fixtures["positions"]["market_positions"][0].clone();
            row["ticker"] = instrument.id.symbol.as_str().into();
            row["position_fp"] = "0.25".into();
            *peer.positions.lock().unwrap() =
                json!({"market_positions": [row], "event_positions": [], "cursor": ""});
            client.start().unwrap();
            replay_bootstrap(&connect_consuming_accounts(&mut client, &mut output).await);
            harness.register_client(Box::new(client)).unwrap();
            (harness, output, data, Some(opening))
        } else {
            let (harness, output, data) = native_consumer(&peer).await;
            (harness, output, data, None)
        };

        let connected = || {
            harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected()
        };

        let account = || {
            harness
                .cache()
                .borrow()
                .account(&harness.account_id())
                .unwrap()
                .last_event()
                .unwrap()
        };

        let baseline = native_balance(&harness);
        assert!(connected());
        assert_eq!(baseline.total.as_decimal(), dec("10.0001"));

        if matches!(schedule, CrossSchedule::UnknownThenWs) {
            assert_eq!(baseline.locked.as_decimal(), dec("1.2002"));
        }

        let expires = get_atomic_clock_realtime().get_time_ns().as_seconds() + 60;

        let order = if passive_exit {
            native_order_builder(&harness, "cross", OrderSide::Sell)
                .quantity(Quantity::from("0.25"))
                .time_in_force(TimeInForce::Gtd)
                .expire_time(UnixNanos::from(expires * 1_000_000_000))
                .post_only(true)
                .build()
        } else {
            native_order(&harness, "cross", OrderSide::Buy, true)
        };

        let id = order.client_order_id();
        let mut events = Vec::new();
        native_submit(&harness, &order, None);
        peer.submissions.written.notified().await;

        while native_status(&harness, id) != OrderStatus::Submitted {
            dispatch_post_only_cross(output.recv().await.unwrap(), id, &mut events);
        }

        let held = native_balance(&harness);

        let expected_hold = if passive_exit {
            dec("0.10")
        } else {
            dec("0.75")
        };

        assert_eq!(
            held.locked.as_decimal() - baseline.locked.as_decimal(),
            expected_hold
        );
        assert_eq!(
            baseline.free.as_decimal() - held.free.as_decimal(),
            expected_hold
        );
        assert_eq!(held.total, baseline.total);
        assert_eq!(
            harness
                .cache()
                .borrow()
                .order(&id)
                .unwrap()
                .venue_order_id(),
            None
        );
        let request = peer.submissions.writes.lock().unwrap()[0].clone();
        assert_eq!(request["client_order_id"], id.as_str());
        assert_eq!(request["post_only"], true);
        assert_eq!(request["side"], if passive_exit { "ask" } else { "bid" });

        if passive_exit {
            assert_eq!(request["expiration_time"], expires);
        }

        let notice = post_only_cross_notice(&peer, &request);

        let send_notice = || {
            assert!(
                peer.notification
                    .lock()
                    .unwrap()
                    .replace(notice.clone())
                    .is_none()
            );
            peer.notification_ready.notify_one();
        };

        let before = post_only_cross_session(&account()).unwrap().to_owned();

        if matches!(
            schedule,
            CrossSchedule::PassiveLost | CrossSchedule::UnknownThenWs
        ) {
            if matches!(schedule, CrossSchedule::UnknownThenWs) {
                peer.submissions.ack_gate.add_permits(1);

                loop {
                    let recovered = post_only_cross_account(&mut output, id, &mut events).await;
                    if post_only_cross_session(&recovered).is_some_and(|session| session != before)
                        && connected()
                    {
                        assert_eq!(recovered.balances[0], held);
                        break;
                    }
                }
            }

            peer.cutoff_gate
                .forget_permits(peer.cutoff_gate.available_permits());
            let first = peer.cutoff_read.notified();
            assert!(connected());
            send_notice();
            first.await;
            wait_for_cross_notice(&connected).await;

            while let Ok(event) = output.try_recv() {
                dispatch_post_only_cross(event, id, &mut events);
            }

            assert!(matches!(events.as_slice(), [OrderEventAny::Submitted(_)]));
            assert_eq!(native_balance(&harness), held);

            if passive_exit {
                peer.submissions.ack_gate.add_permits(1);
            }

            let mut recovered = None;

            for _ in 0..3 {
                peer.cutoff_gate.add_permits(1);
                let pass = post_only_cross_account(&mut output, id, &mut events).await;
                if post_only_cross_session(&pass).is_some() {
                    recovered = Some(pass);
                    break;
                }

                assert_eq!(native_status(&harness, id), OrderStatus::Submitted);
                assert_eq!(pass.balances[0], held);
            }

            assert_eq!(
                native_status(&harness, id),
                OrderStatus::Rejected,
                "completed post-notice reads left the ambiguous order funded"
            );
            assert_eq!(recovered.unwrap().balances[0], baseline);
            assert!(connected());

            peer.cutoff_gate.add_permits(
                tokio::sync::Semaphore::MAX_PERMITS - peer.cutoff_gate.available_permits(),
            );
            send_notice();

            for event in native_reconnect(&harness, &mut output).await {
                dispatch_post_only_cross(event, id, &mut events);
            }

            native_disconnect(&harness).await;

            while let Ok(event) = output.try_recv() {
                dispatch_post_only_cross(event, id, &mut events);
            }

            assert!(matches!(
                events.as_slice(),
                [OrderEventAny::Submitted(_), OrderEventAny::Rejected(event)]
                if event.reason == "Post-only order would cross"
                    && event.due_post_only && !event.reconciliation
            ));
            assert_eq!(peer.submissions.writes.lock().unwrap().len(), 1);
            assert_eq!(native_balance(&harness), baseline);
            let cache = harness.cache().borrow();
            let order = cache.order(&id).unwrap();
            assert_eq!(order.venue_order_id(), None);
            assert!(order.filled_qty().is_zero());
            assert!(order.trade_ids().is_empty());

            if let Some(opening) = opening {
                let position = cache.position(&opening.id).unwrap();
                assert_eq!(position.quantity, opening.quantity);
                assert_eq!(position.trade_ids(), opening.trade_ids());
            }

            return;
        }

        let cutoff = peer.cutoff_read.notified();
        peer.cutoff_gate
            .forget_permits(peer.cutoff_gate.available_permits());

        if matches!(
            schedule,
            CrossSchedule::HttpOnly | CrossSchedule::HttpThenWs
        ) {
            peer.submissions.ack_gate.add_permits(1);
            let release = post_only_cross_account(&mut output, id, &mut events).await;
            assert_eq!(release.balances[0], baseline);
            assert_eq!(native_status(&harness, id), OrderStatus::Rejected);
        }

        if matches!(schedule, CrossSchedule::WsThenHttp) {
            send_notice();
        }

        cutoff.await;

        if matches!(
            schedule,
            CrossSchedule::HttpThenWs | CrossSchedule::PassiveExit
        ) {
            assert!(connected());
            send_notice();
        }

        if !matches!(schedule, CrossSchedule::HttpOnly) {
            wait_until_async(|| async { !connected() }, Duration::from_secs(5)).await;

            while let Ok(event) = output.try_recv() {
                dispatch_post_only_cross(event, id, &mut events);
            }
        }

        if matches!(
            schedule,
            CrossSchedule::WsThenHttp | CrossSchedule::PassiveExit
        ) {
            assert_eq!(
                (native_status(&harness, id), native_balance(&harness)),
                (OrderStatus::Submitted, held),
                "processed cross notice while HTTP and recovery are held",
            );
            assert!(matches!(events.as_slice(), [OrderEventAny::Submitted(_)]));

            if matches!(schedule, CrossSchedule::WsThenHttp) {
                let held_id = account().event_id;
                let next_cutoff = peer.cutoff_read.notified();
                peer.cutoff_gate.add_permits(1);
                let incomplete = post_only_cross_account(&mut output, id, &mut events).await;
                assert_ne!(incomplete.event_id, held_id);
                assert_eq!(post_only_cross_session(&incomplete), None);
                assert_eq!(incomplete.balances[0], held);
                next_cutoff.await;

                while let Ok(event) = output.try_recv() {
                    dispatch_post_only_cross(event, id, &mut events);
                }
                assert_eq!(account().event_id, incomplete.event_id);
                assert_eq!(native_status(&harness, id), OrderStatus::Submitted);
                assert_eq!(native_balance(&harness), held);
                assert!(matches!(events.as_slice(), [OrderEventAny::Submitted(_)]));
                assert!(!connected());
            }

            peer.submissions.ack_gate.add_permits(1);
            let release = post_only_cross_account(&mut output, id, &mut events).await;
            assert_eq!(post_only_cross_session(&release), None);
            assert_eq!(release.balances[0], baseline);
            assert_eq!(native_status(&harness, id), OrderStatus::Rejected);

            if matches!(schedule, CrossSchedule::WsThenHttp) {
                assert_eq!(
                    harness
                        .cache()
                        .borrow()
                        .order(&id)
                        .unwrap()
                        .venue_order_id(),
                    None
                );
                assert_eq!(native_balance(&harness), baseline);
                assert!(!connected());
                assert!(
                    matches!(
                        events.as_slice(),
                        [OrderEventAny::Submitted(_), OrderEventAny::Rejected(rejection)]
                            if rejection.client_order_id == id && rejection.due_post_only
                                && rejection.reason == "Post-only order would cross"
                    ),
                    "unexpected order transcript: {events:?}"
                );
            }
        }

        let release_id = account().event_id;
        peer.cutoff_gate.add_permits(1);
        let recovered = post_only_cross_account(&mut output, id, &mut events).await;
        assert_ne!(recovered.event_id, release_id);
        let session = post_only_cross_session(&recovered)
            .filter(|session| !session.is_empty())
            .expect("HTTP confirmed the cross but the first recovery pass published no session");
        assert!(connected());
        assert_eq!(native_balance(&harness), baseline);

        if !matches!(schedule, CrossSchedule::HttpOnly) {
            assert_ne!(session, before);
        }

        for reconnect in [false, true] {
            if reconnect {
                let previous = post_only_cross_session(&account()).unwrap().to_owned();
                peer.cutoff_gate
                    .add_permits(tokio::sync::Semaphore::MAX_PERMITS);

                for event in native_reconnect(&harness, &mut output).await {
                    dispatch_post_only_cross(event, id, &mut events);
                }

                assert!(connected());
                assert_ne!(post_only_cross_session(&account()).unwrap(), previous);
            }

            if matches!(schedule, CrossSchedule::HttpThenWs) {
                let previous = post_only_cross_session(&account()).unwrap().to_owned();
                let cutoff = peer.cutoff_read.notified();
                peer.cutoff_gate
                    .forget_permits(peer.cutoff_gate.available_permits());
                send_notice();
                cutoff.await;
                wait_until_async(|| async { !connected() }, Duration::from_secs(5)).await;
                peer.cutoff_gate.add_permits(1);
                let recovered = post_only_cross_account(&mut output, id, &mut events).await;
                let replay_session = post_only_cross_session(&recovered).unwrap();
                assert!(!replay_session.is_empty());
                assert_ne!(replay_session, previous);
                assert!(connected());
                assert_eq!(native_balance(&harness), baseline);
            }
        }

        peer.cutoff_gate.add_permits(
            tokio::sync::Semaphore::MAX_PERMITS - peer.cutoff_gate.available_permits(),
        );
        native_disconnect(&harness).await;

        while let Ok(event) = output.try_recv() {
            dispatch_post_only_cross(event, id, &mut events);
        }

        assert!(
            matches!(
                events.as_slice(),
                [OrderEventAny::Submitted(_), OrderEventAny::Rejected(rejection)]
                    if rejection.client_order_id == id && rejection.due_post_only
                        && rejection.reason == "Post-only order would cross"
            ),
            "unexpected order transcript: {events:?}"
        );
        assert_eq!(peer.submissions.writes.lock().unwrap().len(), 1);
        assert_eq!(native_balance(&harness), baseline);
        let cache = harness.cache().borrow();
        let rejected = cache.order(&id).unwrap();
        assert_eq!(rejected.status(), OrderStatus::Rejected);
        assert_eq!(rejected.venue_order_id(), None);
        assert!(rejected.filled_qty().is_zero());
        assert!(rejected.trade_ids().is_empty());
        assert!(cache.orders_open(None, None, None, None, None).is_empty());
        assert!(
            cache
                .orders_inflight(None, None, None, None, None)
                .is_empty()
        );

        if let Some(opening) = opening {
            let position = cache.position(&opening.id).unwrap();
            assert_eq!(position.signed_decimal_qty(), opening.signed_decimal_qty());
            assert_eq!(position.trade_ids(), opening.trade_ids());
        } else {
            assert!(
                cache
                    .positions_open(None, None, None, None, None)
                    .is_empty()
            );
        }
    })
    .await
    .unwrap();
}

#[allow(
    clippy::await_holding_refcell_ref,
    reason = "single-threaded harness holds the client borrow only while collecting mass reports"
)]
#[rstest]
#[tokio::test]
async fn native_unsent_rejection_is_not_recovered_by_mass_status() {
    tokio::time::timeout(Duration::from_secs(18), async {
        let peer = Peer::with_timeout(None, 10).await;
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let instrument = bootstrap_instrument();
        let mut order = native_order(&harness, "unsent-rejection", OrderSide::Buy, false);
        let submitted_at = get_atomic_clock_realtime().get_time_ns();
        let rejected_at = UnixNanos::from(submitted_at.as_u64() + 1);
        order
            .apply(OrderEventAny::Submitted(OrderSubmitted::new(
                order.trader_id(),
                order.strategy_id(),
                instrument.id,
                order.client_order_id(),
                harness.account_id(),
                UUID4::new(),
                submitted_at,
                submitted_at,
                None,
            )))
            .unwrap();
        order
            .apply(OrderEventAny::Rejected(OrderRejected::new(
                order.trader_id(),
                order.strategy_id(),
                instrument.id,
                order.client_order_id(),
                harness.account_id(),
                "Order was not sent".into(),
                UUID4::new(),
                rejected_at,
                rejected_at,
                false,
                false,
                None,
            )))
            .unwrap();
        harness
            .cache()
            .borrow_mut()
            .add_order(order, None, Some(harness.client_id()), false)
            .unwrap();
        assert!(native_reconnect(&harness, &mut output).await.is_empty());
        let balance = native_balance(&harness);

        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let mut source = fixtures["order"]["order"].clone();
        let venue_update = jiff::Timestamp::from_nanosecond(i128::from(rejected_at.as_u64()))
            .unwrap()
            .to_string();
        source["order_id"] = "unsent-venue".into();
        source["client_order_id"] = "unsent-rejection".into();
        source["ticker"] = instrument.id.symbol.as_str().into();
        source["book_side"] = "bid".into();
        source["outcome_side"] = "yes".into();
        source["status"] = "canceled".into();
        source["fill_count_fp"] = "0.00".into();
        source["remaining_count_fp"] = "0.00".into();
        source["initial_count_fp"] = "1.25".into();
        source["yes_price_dollars"] = "0.6000".into();
        source["no_price_dollars"] = "0.4000".into();
        source["created_time"] = venue_update.clone().into();
        source["last_update_time"] = venue_update.into();
        *peer.orders.lock().unwrap() = json!({"orders": [source], "cursor": ""});

        let error = {
            let engine = harness.exec_engine().borrow();
            let client = engine.get_client(&harness.client_id()).unwrap();
            client.generate_mass_status(Some(1)).await.unwrap_err()
        };

        assert_eq!(
            error.to_string(),
            "venue evidence conflicts with an unsent Kalshi order"
        );
        assert_eq!(native_balance(&harness), balance);
        {
            let cache = harness.cache().borrow();
            let cached = cache
                .order(&ClientOrderId::from("unsent-rejection"))
                .unwrap();
            assert_eq!(cached.status(), OrderStatus::Rejected);
            assert_eq!(cached.quantity(), Quantity::from("1.25"));
            assert_eq!(cached.filled_qty().as_decimal(), Decimal::ZERO);
            assert!(cached.events().iter().any(|event| matches!(
                event,
                OrderEventAny::Rejected(event)
                    if event.reason.as_str() == "Order was not sent" && !event.due_post_only
            )));
            assert!(cache.orders_open(None, None, None, None, None).is_empty());
            assert!(
                cache
                    .positions_open(None, None, None, Some(&harness.account_id()), None)
                    .is_empty()
            );
        }

        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn native_private_notice_keeps_submissions_admitted_during_recovery() {
    tokio::time::timeout(Duration::from_secs(18), async {
        let peer = Peer::with_timeout(None, 10).await;
        peer.balance.lock().unwrap()["balance_dollars"] = "3.000100".into();
        peer.submissions.ack_gate.add_permits(3);
        let (harness, mut output, _data) = native_consumer(&peer).await;

        let execute = |order: &OrderAny| {
            let command = SubmitOrder::from_order(
                order,
                harness.trader_id(),
                Some(harness.client_id()),
                None,
                UUID4::new(),
                UnixNanos::default(),
            );
            harness
                .exec_engine()
                .borrow()
                .execute(TradingCommand::SubmitOrder(command));
        };

        let first = native_order(&harness, "notice-first", OrderSide::Buy, false);
        execute(&first);
        let events = native_wait(&mut output, || {
            native_status(&harness, first.client_order_id()) == OrderStatus::Accepted
                && harness
                    .exec_engine()
                    .borrow()
                    .get_client(&harness.client_id())
                    .unwrap()
                    .is_connected()
        })
        .await;

        assert_eq!(events.len(), 2);
        assert!(matches!(events[0], OrderEventAny::Submitted(_)));
        assert!(matches!(events[1], OrderEventAny::Accepted(_)));
        let session = harness
            .cache()
            .borrow()
            .account(&harness.account_id())
            .unwrap()
            .last_event()
            .unwrap()
            .info;
        let notification =
            serde_json::from_str::<Value>(include_str!("../../test_data/websocket_messages.json"))
                .unwrap()["order_native"]
                .clone();
        *peer.notification.lock().unwrap() = Some(notification);
        peer.notification_ready.notify_one();
        let during = native_order(&harness, "notice-during-recovery", OrderSide::Buy, false);

        loop {
            let event = output.recv().await.unwrap();
            if let ExecutionEvent::Account(account) = &event
                && account.info != session
            {
                assert!(
                    !harness
                        .exec_engine()
                        .borrow()
                        .get_client(&harness.client_id())
                        .unwrap()
                        .is_connected()
                );

                execute(&during);
                AsyncRunner::handle_exec_event(event);
                break;
            }

            AsyncRunner::handle_exec_event(event);
        }

        let events = native_wait(&mut output, || {
            native_status(&harness, during.client_order_id()) == OrderStatus::Accepted
                && harness
                    .exec_engine()
                    .borrow()
                    .get_client(&harness.client_id())
                    .unwrap()
                    .is_connected()
        })
        .await;

        assert!(
            !events
                .iter()
                .any(|event| matches!(event, OrderEventAny::Denied(_)))
        );

        let second = native_order(&harness, "notice-second", OrderSide::Sell, false);
        execute(&second);
        let events = native_wait(&mut output, || {
            native_status(&harness, second.client_order_id()) == OrderStatus::Accepted
        })
        .await;

        assert_eq!(events.len(), 2);
        assert!(matches!(events[0], OrderEventAny::Submitted(_)));
        assert!(matches!(events[1], OrderEventAny::Accepted(_)));
        let balance = native_balance(&harness);
        assert_eq!(balance.total.as_decimal(), dec("3.000100"));
        assert_eq!(balance.locked.as_decimal(), dec("2.000000"));
        assert_eq!(balance.free.as_decimal(), dec("1.000100"));
        assert_eq!(
            native_status(&harness, first.client_order_id()),
            OrderStatus::Accepted
        );
        let writes = peer.submissions.writes.lock().unwrap().clone();
        assert_eq!(writes.len(), 3);
        assert_eq!(writes[0]["client_order_id"], "notice-first");
        assert_eq!(writes[0]["side"], "bid");
        assert_eq!(writes[1]["client_order_id"], "notice-during-recovery");
        assert_eq!(writes[1]["side"], "bid");
        assert_eq!(writes[2]["client_order_id"], "notice-second");
        assert_eq!(writes[2]["side"], "ask");
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn native_gtc_competing_orders_dispatch_beyond_free_cash() {
    tokio::time::timeout(Duration::from_secs(18), async {
        let peer = Peer::with_timeout(None, 10).await;
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let a = native_order(&harness, "competing-a", OrderSide::Buy, false);
        let b = native_order(&harness, "competing-b", OrderSide::Buy, false);
        native_submit(&harness, &a, None);
        native_submit(&harness, &b, None);

        // Kalshi decides whether the balance funds both; the holds only report committed cash
        native_wait(&mut output, || {
            native_status(&harness, a.client_order_id()) == OrderStatus::Submitted
                && native_status(&harness, b.client_order_id()) == OrderStatus::Submitted
        })
        .await;

        wait_until_async(
            || async { peer.submissions.writes.lock().unwrap().len() == 2 },
            Duration::from_secs(5),
        )
        .await;

        let balance = native_balance(&harness);
        assert_eq!(balance.total.as_decimal(), dec("1.0001"));
        assert_eq!(balance.locked.as_decimal(), dec("1.0001"));
        assert_eq!(balance.free.as_decimal(), Decimal::ZERO);
        peer.submissions.ack_gate.add_permits(2);
        native_wait(&mut output, || {
            native_status(&harness, a.client_order_id()) == OrderStatus::Accepted
                && native_status(&harness, b.client_order_id()) == OrderStatus::Accepted
        })
        .await;

        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[rstest]
#[case("ioc_post_only")]
#[case("fok_post_only")]
#[case("gtd")]
#[case("day")]
#[case("market")]
#[case("reduce_only")]
#[case("quote_qty")]
#[case("display")]
#[case("fraction")]
#[case("precision")]
#[case("off_grid")]
#[case("stp")]
#[case("pause")]
#[case("params")]
#[tokio::test]
async fn native_gtc_invalid_instructions_never_submit(#[case] scenario: &str) {
    tokio::time::timeout(Duration::from_secs(12), async {
        let peer = Peer::with_timeout(None, 10).await;
        let (harness, mut output, _data) = native_consumer(&peer).await;

        let mut builder = OrderTestBuilder::new(if scenario == "market" {
            OrderType::Market
        } else {
            OrderType::Limit
        });

        builder
            .trader_id(harness.trader_id())
            .strategy_id(StrategyId::from("NATIVE-001"))
            .instrument_id(bootstrap_instrument().id)
            .client_order_id(ClientOrderId::from("invalid-gtc"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from(if scenario == "fraction" {
                "0.001"
            } else {
                "1.25"
            }))
            .price(Price::from(match scenario {
                "precision" => "0.600001",
                "off_grid" => "0.600100",
                _ => "0.600000",
            }))
            .time_in_force(match scenario {
                "ioc_post_only" => TimeInForce::Ioc,
                "fok_post_only" => TimeInForce::Fok,
                "gtd" => TimeInForce::Gtd,
                "day" => TimeInForce::Day,
                _ => TimeInForce::Gtc,
            })
            .reduce_only(scenario == "reduce_only")
            .post_only(matches!(scenario, "ioc_post_only" | "fok_post_only"))
            .quote_quantity(scenario == "quote_qty");

        if scenario == "gtd" {
            builder.expire_time(UnixNanos::from(u64::MAX));
        }

        if scenario == "display" {
            builder.display_qty(Quantity::from("0.25"));
        }

        let order = builder.build();

        let params = match scenario {
            "stp" => Some(nautilus_core::Params::new(
                [("self_trade_prevention_type".into(), "none".into())].into(),
            )),
            "pause" => Some(nautilus_core::Params::new(
                [("cancel_order_on_pause".into(), "true".into())].into(),
            )),
            "params" => Some(nautilus_core::Params::new(
                [("subaccount".into(), 1.into())].into(),
            )),
            _ => None,
        };

        native_submit(&harness, &order, params);
        let events = native_wait(&mut output, || {
            native_status(&harness, order.client_order_id()) == OrderStatus::Denied
        })
        .await;

        assert_eq!(events.len(), 1);

        let OrderEventAny::Denied(denied) = &events[0] else {
            panic!("expected Denied");
        };

        assert_eq!(denied.client_order_id, order.client_order_id());
        assert_eq!(denied.strategy_id, order.strategy_id());
        assert_eq!(denied.trader_id, harness.trader_id());
        assert_eq!(denied.instrument_id, order.instrument_id());

        let expected = match scenario {
            "ioc_post_only" | "fok_post_only" => {
                "VALIDATION_FAILED: Kalshi post-only requires GTC or GTD"
            }
            "gtd" => "VALIDATION_FAILED: Kalshi GTD expiry must use whole Unix seconds",
            "day" => "UNSUPPORTED_TIME_IN_FORCE: DAY",
            "market" => "UNSUPPORTED_ORDER_TYPE: MARKET",
            "reduce_only" => "UNSUPPORTED_REDUCE_ONLY",
            "quote_qty" => "UNSUPPORTED_QUOTE_QUANTITY",
            "display" => "VALIDATION_FAILED: unsupported Kalshi limit instruction combination",
            "fraction" | "precision" => "VALIDATION_FAILED: invalid exact Kalshi quantity or price",
            "off_grid" => "VALIDATION_FAILED: Kalshi price is off the market grid",
            "stp" => "VALIDATION_FAILED: unsupported Kalshi self-trade prevention",
            "pause" => "VALIDATION_FAILED: invalid Kalshi cancel-on-pause",
            "params" => "VALIDATION_FAILED: unsupported Kalshi submission parameter",
            _ => unreachable!(),
        };

        assert_eq!(denied.reason.as_str(), expected);
        assert_eq!(
            *peer.submissions.writes.lock().unwrap(),
            Vec::<Value>::new()
        );
        assert_eq!(native_balance(&harness).locked.as_decimal(), Decimal::ZERO);
        assert_eq!(native_balance(&harness).free.as_decimal(), dec("1.0001"));
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[rstest]
#[case("trader")]
#[case("client")]
#[case("strategy")]
#[case("instrument")]
#[case("order_init")]
#[tokio::test]
async fn native_gtc_command_identity_cannot_replace_cached_terms(#[case] field: &str) {
    tokio::time::timeout(Duration::from_secs(12), async {
        let peer = Peer::with_timeout(None, 10).await;
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let order = native_order(&harness, "identity-gtc", OrderSide::Buy, false);
        harness
            .cache()
            .borrow_mut()
            .add_order(order.clone(), None, Some(harness.client_id()), false)
            .unwrap();
        let mut cmd = SubmitOrder::from_order(
            &order,
            harness.trader_id(),
            Some(harness.client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
        );

        match field {
            "trader" => cmd.trader_id = "OTHER-001".into(),
            "client" => cmd.client_id = Some("OTHER".into()),
            "strategy" => cmd.strategy_id = "OTHER-001".into(),
            "instrument" => cmd.instrument_id = "OTHER.KALSHI".into(),
            "order_init" => cmd.order_init.quantity = Quantity::from("1.00"),
            _ => unreachable!(),
        }

        let error = harness
            .exec_engine()
            .borrow()
            .get_client(&harness.client_id())
            .unwrap()
            .submit_order(cmd)
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Kalshi submission command or cached identity mismatch"
        );
        assert_eq!(
            native_status(&harness, order.client_order_id()),
            OrderStatus::Initialized
        );
        assert_eq!(native_balance(&harness).locked.as_decimal(), Decimal::ZERO);
        assert_eq!(peer.submissions.writes.lock().unwrap().len(), 0);
        assert!(output.try_recv().is_err());
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[rstest]
#[case("command")]
#[case("cached")]
#[case("order")]
#[tokio::test]
async fn native_position_binding_cannot_select_another_strategy(#[case] binding: &str) {
    tokio::time::timeout(Duration::from_secs(12), async {
        let peer = Peer::with_timeout(None, 10).await;
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let mut order = native_order(&harness, "position-binding", OrderSide::Buy, false);
        let position_id = PositionId::from(format!("{}-OTHER-002", order.instrument_id()));
        if binding == "order" {
            order.set_position_id(Some(position_id));
        }

        harness
            .cache()
            .borrow_mut()
            .add_order(
                order.clone(),
                (binding == "cached").then_some(position_id),
                Some(harness.client_id()),
                false,
            )
            .unwrap();
        let cmd = SubmitOrder::from_order(
            &order,
            harness.trader_id(),
            Some(harness.client_id()),
            (binding == "command").then_some(position_id),
            UUID4::new(),
            UnixNanos::default(),
        );
        harness
            .exec_engine()
            .borrow()
            .get_client(&harness.client_id())
            .unwrap()
            .submit_order(cmd)
            .unwrap();

        let events = native_wait(&mut output, || {
            native_status(&harness, order.client_order_id()) == OrderStatus::Denied
        })
        .await;

        assert_eq!(events.len(), 1);

        let OrderEventAny::Denied(denied) = &events[0] else {
            panic!("expected Denied")
        };

        assert_eq!(
            denied.reason.as_str(),
            "VALIDATION_FAILED: Kalshi NETTING position binding must match the submitting strategy"
        );
        assert_eq!(peer.submissions.writes.lock().unwrap().len(), 0);
        assert_eq!(native_balance(&harness).locked.as_decimal(), Decimal::ZERO);
        assert_eq!(native_balance(&harness).total.as_decimal(), dec("1.0001"));
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[rstest]
#[case(
    OrderSide::Buy,
    "0.250000",
    "1.25",
    false,
    false,
    TimeInForce::Gtc,
    "1.25"
)]
#[case(
    OrderSide::Sell,
    "0.500000",
    "-1.25",
    false,
    false,
    TimeInForce::Gtc,
    "1.25"
)]
#[case(
    OrderSide::Buy,
    "0.250000",
    "1.25",
    true,
    false,
    TimeInForce::Gtc,
    "1.25"
)]
#[case(
    OrderSide::Sell,
    "0.500000",
    "-1.25",
    true,
    false,
    TimeInForce::Gtc,
    "1.25"
)]
#[case(
    OrderSide::Buy,
    "0.250000",
    "1.25",
    true,
    true,
    TimeInForce::Gtc,
    "1.25"
)]
#[case(
    OrderSide::Sell,
    "0.500000",
    "-1.25",
    true,
    true,
    TimeInForce::Gtc,
    "1.25"
)]
#[case(
    OrderSide::Buy,
    "0.250000",
    "1.25",
    false,
    false,
    TimeInForce::Ioc,
    "1.25"
)]
#[case(
    OrderSide::Sell,
    "0.500000",
    "-1.25",
    false,
    false,
    TimeInForce::Ioc,
    "1.25"
)]
#[case(
    OrderSide::Buy,
    "0.250000",
    "1.25",
    false,
    false,
    TimeInForce::Fok,
    "1.25"
)]
#[case(
    OrderSide::Sell,
    "0.500000",
    "-1.25",
    false,
    false,
    TimeInForce::Fok,
    "1.25"
)]
#[case(
    OrderSide::Buy,
    "0.250000",
    "1.25",
    false,
    false,
    TimeInForce::Gtd,
    "1.25"
)]
#[case(
    OrderSide::Sell,
    "0.500000",
    "-1.25",
    false,
    false,
    TimeInForce::Gtd,
    "1.25"
)]
#[case(
    OrderSide::Buy,
    "0.700000",
    "0.50",
    false,
    false,
    TimeInForce::Ioc,
    "0.50"
)]
#[case(
    OrderSide::Sell,
    "0.800000",
    "-0.50",
    false,
    false,
    TimeInForce::Ioc,
    "0.50"
)]
#[tokio::test]
async fn native_limit_fill_before_ack_and_duplicate_delivery_apply_once(
    #[case] side: OrderSide,
    #[case] cash: &str,
    #[case] net: &str,
    #[case] reset_queued: bool,
    #[case] tied_timestamps: bool,
    #[case] tif: TimeInForce,
    #[case] fill_qty: &str,
) {
    tokio::time::timeout(Duration::from_secs(25), async {
        let peer = Peer::with_timeout(None, 10).await;
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let mut builder = native_order_builder(&harness, "native-filled", side);
        builder.time_in_force(tif);
        if tif == TimeInForce::Gtd {
            builder.expire_time(UnixNanos::from(4_102_444_800_000_000_000));
        }

        let order = builder.build();
        native_submit(&harness, &order, None);
        peer.submissions.written.notified().await;
        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let mut source = peer.orders.lock().unwrap()["orders"][0].clone();
        let now = if tied_timestamps {
            source["created_time"]
                .as_str()
                .unwrap()
                .parse::<jiff::Timestamp>()
                .unwrap()
        } else {
            jiff::Timestamp::now()
        };

        source["status"] = if fill_qty == "1.25" {
            "executed"
        } else {
            "canceled"
        }
        .into();

        source["fill_count_fp"] = fill_qty.into();
        source["remaining_count_fp"] = "0.00".into();
        source["last_update_time"] = now.to_string().into();
        source["taker_fees_dollars"] = "0.000100".into();
        let mut fill = fixtures["fills"]["fills"][0].clone();
        fill["order_id"] = source["order_id"].clone();
        fill["ticker"] = source["ticker"].clone();
        fill["market_ticker"] = source["ticker"].clone();
        fill["outcome_side"] = source["outcome_side"].clone();
        fill["book_side"] = source["book_side"].clone();
        fill["count_fp"] = fill_qty.into();
        fill["yes_price_dollars"] = "0.600000".into();
        fill["no_price_dollars"] = "0.400000".into();
        fill["fee_cost"] = "0.000100".into();
        fill["created_time"] = now.to_string().into();
        let mut position = fixtures["positions"]["market_positions"][0].clone();
        position["ticker"] = source["ticker"].clone();
        position["position_fp"] = net.into();
        position["last_updated_ts"] = now.to_string().into();
        *peer.orders.lock().unwrap() = json!({"orders":[source],"cursor":""});
        *peer.fills.lock().unwrap() = json!({"fills":[fill],"cursor":""});
        *peer.positions.lock().unwrap() =
            json!({"market_positions":[position],"event_positions":[],"cursor":""});
        peer.balance.lock().unwrap()["balance_dollars"] = cash.into();
        let id = order.client_order_id();
        let mut events = Vec::new();
        if reset_queued {
            native_reset_on_fill(&harness, &mut output, &mut events, id).await;
        }

        events.extend(
            native_wait(&mut output, || {
                native_status(&harness, id)
                    == if fill_qty == "1.25" {
                        OrderStatus::Filled
                    } else {
                        OrderStatus::Canceled
                    }
                    && native_balance(&harness).total.as_decimal() == dec(cash)
            })
            .await,
        );

        assert_eq!(events.len(), if fill_qty == "1.25" { 3 } else { 4 });

        if fill_qty != "1.25" {
            assert!(matches!(events[3], OrderEventAny::Canceled(_)));
        }

        assert!(matches!(events[0], OrderEventAny::Submitted(_)));
        assert!(matches!(events[1], OrderEventAny::Accepted(_)));

        let OrderEventAny::Filled(fill) = &events[2] else {
            panic!("expected Filled");
        };

        assert_eq!(fill.client_order_id, id);
        assert_eq!(fill.venue_order_id, VenueOrderId::from("native-1"));
        assert_eq!(fill.instrument_id, order.instrument_id());
        assert_eq!(fill.strategy_id, order.strategy_id());
        assert_eq!(fill.order_side, side);
        assert_eq!(fill.order_type, OrderType::Limit);
        assert_eq!(fill.last_qty, Quantity::from(fill_qty));
        assert_eq!(fill.last_px, Price::from("0.600000"));
        assert_eq!(fill.commission.unwrap().as_decimal(), dec("0.000100"));
        assert_eq!(fill.commission.unwrap().currency, Currency::USD());
        assert_eq!(fill.liquidity_side, LiquiditySide::Taker);

        if tied_timestamps {
            let OrderEventAny::Accepted(accepted) = &events[1] else {
                unreachable!();
            };

            assert_eq!(fill.ts_event, accepted.ts_event);
        }

        let balance = native_balance(&harness);
        assert_eq!(balance.total.as_decimal(), dec(cash));
        assert_eq!(balance.locked.as_decimal(), Decimal::ZERO);
        assert_eq!(balance.free.as_decimal(), dec(cash));
        {
            let cache = harness.cache().borrow();
            let positions = cache.positions_open(
                None,
                Some(&order.instrument_id()),
                None,
                Some(&harness.account_id()),
                None,
            );
            assert_eq!(positions.len(), 1);
            assert_eq!(positions[0].signed_decimal_qty(), dec(net));
        }

        peer.submissions.ack_gate.add_permits(1);
        native_wait(&mut output, || {
            harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected()
        })
        .await;

        let replay = native_reconnect(&harness, &mut output).await;

        assert!(
            replay
                .iter()
                .all(|event| matches!(event, ExecutionEvent::Report(ExecutionReport::Position(_))))
        );
        replay_bootstrap(&replay);
        assert_eq!(native_balance(&harness), balance);
        assert_eq!(
            harness.cache().borrow().order(&id).unwrap().trade_ids(),
            vec![&TradeId::from("fill-a")]
        );
        assert_eq!(peer.submissions.writes.lock().unwrap().len(), 1);
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[rstest]
#[case(TimeInForce::Ioc, false, false)]
#[case(TimeInForce::Fok, false, false)]
#[case::during_recovery(TimeInForce::Ioc, true, false)]
#[case::order_notice_during_recovery(TimeInForce::Ioc, true, true)]
#[tokio::test]
async fn native_notified_fill_readiness_admits_reduce_only_close(
    #[case] tif: TimeInForce,
    #[case] during_recovery: bool,
    #[case] order_notice: bool,
) {
    tokio::time::timeout(Duration::from_secs(40), async {
        let peer = Peer::with_timeout(None, 10).await;
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let order = native_order_builder(&harness, "native-current", OrderSide::Buy)
            .quantity(Quantity::from("0.01"))
            .time_in_force(tif)
            .build();
        peer.submissions.ack_gate.add_permits(1);
        native_submit(&harness, &order, None);
        let accepted = native_wait(&mut output, || {
            native_status(&harness, order.client_order_id()) == OrderStatus::Accepted
                && harness
                    .exec_engine()
                    .borrow()
                    .get_client(&harness.client_id())
                    .unwrap()
                    .is_connected()
        })
        .await;

        assert_eq!(accepted.len(), 2);

        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let mut source = peer.orders.lock().unwrap()["orders"][0].clone();
        let now = jiff::Timestamp::now();
        source["status"] = "executed".into();
        source["fill_count_fp"] = "0.01".into();
        source["remaining_count_fp"] = "0.00".into();
        source["last_update_time"] = now.to_string().into();
        source["taker_fees_dollars"] = "0.000000".into();
        let mut fill = fixtures["fills"]["fills"][0].clone();
        fill["fill_id"] = "current-fill".into();
        fill["trade_id"] = "current-fill".into();
        fill["order_id"] = source["order_id"].clone();
        fill["ticker"] = source["ticker"].clone();
        fill["market_ticker"] = source["ticker"].clone();
        fill["outcome_side"] = source["outcome_side"].clone();
        fill["book_side"] = source["book_side"].clone();
        fill["count_fp"] = "0.01".into();
        fill["yes_price_dollars"] = "0.600000".into();
        fill["no_price_dollars"] = "0.400000".into();
        fill["fee_cost"] = "0.000000".into();
        fill["created_time"] = now.to_string().into();
        let mut position = fixtures["positions"]["market_positions"][0].clone();
        position["ticker"] = source["ticker"].clone();
        position["position_fp"] = "0.01".into();
        position["realized_pnl_dollars"] = "0.000000".into();
        position["fees_paid_dollars"] = "0.000000".into();
        position["last_updated_ts"] = now.to_string().into();

        let mut notification =
            serde_json::from_str::<Value>(include_str!("../../test_data/websocket_messages.json"))
                .unwrap()["fill_native"]
                .clone();
        notification["msg"]["order_id"] = serde_json::json!(source["order_id"]);
        notification["msg"]["market_ticker"] = serde_json::json!(source["ticker"]);
        notification["msg"]["ts_ms"] = serde_json::json!(now.as_millisecond());

        let connected = || {
            harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected()
        };

        let pass_end = if during_recovery {
            // A successful refresh after the acknowledgement retires its ledger revision
            loop {
                let event = output.recv().await.unwrap();
                let recovered = matches!(event, ExecutionEvent::Account(_));
                AsyncRunner::handle_exec_event(event);

                if recovered {
                    break;
                }
            }

            assert!(connected());

            let started = peer.cutoff_read.notified();
            peer.cutoff_gate
                .forget_permits(peer.cutoff_gate.available_permits());
            started.await;
            let reads = peer.balance_reads.load(Ordering::SeqCst);
            let now = jiff::Timestamp::now();
            source["last_update_time"] = now.to_string().into();
            fill["created_time"] = now.to_string().into();
            position["last_updated_ts"] = now.to_string().into();
            notification["msg"]["ts_ms"] = serde_json::json!(now.as_millisecond());

            if order_notice {
                let created = source["created_time"]
                    .as_str()
                    .unwrap()
                    .parse::<jiff::Timestamp>()
                    .unwrap();
                notification = json!({
                    "type": "user_order",
                    "sending_ts_ms": now.as_millisecond(),
                    "msg": {
                        "order_id": source["order_id"],
                        "user_id": "abcdef01-2345-4678-9012-abcdef012345",
                        "ticker": source["ticker"],
                        "exchange_index": source["exchange_index"],
                        "subaccount_number": 0,
                        "status": source["status"],
                        "side": "yes",
                        "is_yes": true,
                        "outcome_side": source["outcome_side"],
                        "book_side": source["book_side"],
                        "yes_price_dollars": source["yes_price_dollars"],
                        "fill_count_fp": source["fill_count_fp"],
                        "remaining_count_fp": source["remaining_count_fp"],
                        "initial_count_fp": source["initial_count_fp"],
                        "taker_fill_cost_dollars": "0.006000",
                        "maker_fill_cost_dollars": "0.000000",
                        "taker_fees_dollars": "0.000000",
                        "maker_fees_dollars": "0.000000",
                        "client_order_id": source["client_order_id"],
                        "created_time": source["created_time"],
                        "created_ts_ms": created.as_millisecond(),
                    },
                });
            }

            *peer.notification.lock().unwrap() = Some(notification);
            peer.notification_ready.notify_one();
            wait_until_async(|| async { !connected() }, Duration::from_secs(10)).await;
            Some(reads + 1)
        } else {
            *peer.notification.lock().unwrap() = Some(notification);
            peer.notification_ready.notify_one();
            wait_until_async(
                || async { peer.notification.lock().unwrap().is_none() },
                Duration::from_secs(10),
            )
            .await;
            let read_target = peer.balance_reads.load(Ordering::SeqCst) + 2;
            wait_until_async(
                || async { peer.balance_reads.load(Ordering::SeqCst) >= read_target },
                Duration::from_secs(10),
            )
            .await;
            None
        };

        *peer.orders.lock().unwrap() = json!({"orders":[source],"cursor":""});
        *peer.fills.lock().unwrap() = json!({"fills":[fill],"cursor":""});
        *peer.positions.lock().unwrap() =
            json!({"market_positions":[position],"event_positions":[],"cursor":""});
        peer.balance.lock().unwrap()["balance_dollars"] = "0.994100".into();
        if pass_end.is_some() {
            peer.cutoff_gate.add_permits(1);
        }

        let recovered = native_wait(&mut output, || {
            native_status(&harness, order.client_order_id()) == OrderStatus::Filled
                && connected()
                && native_balance(&harness).total.as_decimal() == dec("0.9941")
        });

        let events = if let Some(pass_end) = pass_end {
            let restarted = wait_until_async(
                || async { peer.balance_reads.load(Ordering::SeqCst) > pass_end },
                Duration::from_secs(10),
            );
            let events = tokio::select! {
                biased;
                events = recovered => events,
                () = restarted => panic!("covered fill forced recovery to restart"),
            };
            peer.cutoff_gate
                .add_permits(tokio::sync::Semaphore::MAX_PERMITS);
            events
        } else {
            recovered.await
        };

        assert_eq!(events.len(), 1);

        let OrderEventAny::Filled(current) = &events[0] else {
            panic!("expected current fill");
        };

        assert_eq!(current.client_order_id, order.client_order_id());
        assert_eq!(current.venue_order_id, VenueOrderId::from("native-1"));
        assert_eq!(current.instrument_id, order.instrument_id());
        assert_eq!(current.strategy_id, order.strategy_id());
        assert_eq!(current.order_side, OrderSide::Buy);
        assert_eq!(current.order_type, OrderType::Limit);
        assert_eq!(current.trade_id, TradeId::from("current-fill"));
        assert_eq!(current.last_qty, Quantity::from("0.01"));
        assert_eq!(current.last_px, Price::from("0.600000"));
        assert_eq!(current.commission, Some(Money::from("0 USD")));

        if !during_recovery {
            let session = harness
                .cache()
                .borrow()
                .account(&harness.account_id())
                .unwrap()
                .last_event()
                .unwrap()
                .info;
            let mut notification = serde_json::from_str::<Value>(include_str!(
                "../../test_data/websocket_messages.json"
            ))
            .unwrap()["position_native"]
                .clone();
            notification["msg"]["market_ticker"] = serde_json::json!(position["ticker"]);
            notification["msg"]["position_fp"] = serde_json::json!(position["position_fp"]);
            notification["msg"]["realized_pnl_dollars"] =
                serde_json::json!(position["realized_pnl_dollars"]);
            notification["msg"]["fees_paid_dollars"] =
                serde_json::json!(position["fees_paid_dollars"]);
            *peer.notification.lock().unwrap() = Some(notification);

            peer.notification_ready.notify_one();

            let late = native_wait(&mut output, || {
                let current_session = harness
                    .cache()
                    .borrow()
                    .account(&harness.account_id())
                    .unwrap()
                    .last_event()
                    .unwrap()
                    .info;
                current_session != session
                    && harness
                        .exec_engine()
                        .borrow()
                        .get_client(&harness.client_id())
                        .unwrap()
                        .is_connected()
            })
            .await;

            assert!(late.is_empty());

            let replay = native_reconnect(&harness, &mut output).await;
            assert!(
                replay
                    .iter()
                    .all(|event| !matches!(event, ExecutionEvent::Order(OrderEventAny::Filled(_))))
            );
            replay_bootstrap(&replay);
        }

        *peer.submissions.outcome.lock().unwrap() = "immediate".into();
        peer.submissions.ack_gate.add_permits(1);
        let close = native_order_builder(&harness, "native-close", OrderSide::Sell)
            .quantity(Quantity::from("0.01"))
            .time_in_force(TimeInForce::Ioc)
            .reduce_only(true)
            .build();
        native_submit(&harness, &close, None);

        let closed = native_wait(&mut output, || {
            native_status(&harness, close.client_order_id()) == OrderStatus::Canceled
                && harness
                    .exec_engine()
                    .borrow()
                    .get_client(&harness.client_id())
                    .unwrap()
                    .is_connected()
        })
        .await;

        assert!(
            closed.iter().all(|event| !matches!(
                event,
                OrderEventAny::Denied(_) | OrderEventAny::Rejected(_)
            ))
        );
        assert_eq!(
            closed
                .iter()
                .filter(|event| matches!(event, OrderEventAny::Canceled(_)))
                .count(),
            1
        );
        let writes = peer.submissions.writes.lock().unwrap().clone();
        assert_eq!(writes.len(), 2);
        assert_eq!(
            writes[0]["time_in_force"],
            if tif == TimeInForce::Ioc {
                "immediate_or_cancel"
            } else {
                "fill_or_kill"
            }
        );
        assert_eq!(writes[1]["client_order_id"], "native-close");
        assert_eq!(writes[1]["side"], "ask");
        assert_eq!(writes[1]["count"], "0.01");
        assert_eq!(writes[1]["time_in_force"], "immediate_or_cancel");
        assert_eq!(writes[1]["reduce_only"], true);
        assert_eq!(native_balance(&harness).total.as_decimal(), dec("0.9941"));
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[rstest]
#[case::reservation_only(false)]
#[case::with_acknowledgements(true)]
#[tokio::test]
async fn native_submissions_continue_while_recovery_applies_each_pass(#[case] acknowledge: bool) {
    tokio::time::timeout(Duration::from_secs(20), async {
        let peer = Peer::with_timeout(None, 15).await;
        let (harness, mut output, _data) = native_consumer(&peer).await;

        let started = peer.cutoff_read.notified();
        peer.cutoff_gate
            .forget_permits(peer.cutoff_gate.available_permits());
        started.await;

        let mut orders = Vec::new();

        for round in 1..=3 {
            let order = native_order_builder(
                &harness,
                &format!("during-recovery-{round}"),
                OrderSide::Buy,
            )
            .quantity(Quantity::from("0.10"))
            .time_in_force(TimeInForce::Gtc)
            .build();
            let written = peer.submissions.written.notified();
            native_submit(&harness, &order, None);

            let events = native_wait(&mut output, || {
                native_status(&harness, order.client_order_id()) == OrderStatus::Submitted
            })
            .await;

            assert!(matches!(events.as_slice(), [OrderEventAny::Submitted(_)]));
            written.await;

            if acknowledge {
                peer.submissions.ack_gate.add_permits(1);

                let events = native_wait(&mut output, || {
                    native_status(&harness, order.client_order_id()) == OrderStatus::Accepted
                })
                .await;

                assert!(matches!(events.as_slice(), [OrderEventAny::Accepted(_)]));
            }

            let locked = dec("0.06") * Decimal::from(round);
            let balance = native_balance(&harness);
            assert_eq!(balance.locked.as_decimal(), locked);
            assert_eq!(balance.free.as_decimal(), dec("1.0001") - locked);
            assert!(output.is_empty());

            let retry = peer.cutoff_read.notified();
            peer.cutoff_gate.add_permits(1);
            retry.await;
            let events = native_dispatch(std::iter::from_fn(|| output.try_recv().ok()));
            assert_eq!(events.len(), usize::from(!acknowledge));
            assert!(
                events
                    .iter()
                    .all(|event| matches!(event, OrderEventAny::Accepted(_)))
            );
            orders.push(order);
        }

        assert!(
            harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected()
        );

        peer.cutoff_gate
            .add_permits(tokio::sync::Semaphore::MAX_PERMITS);

        assert!(orders.iter().all(|order| {
            native_status(&harness, order.client_order_id()) == OrderStatus::Accepted
        }));

        let remaining = if acknowledge { 0 } else { orders.len() };
        let event = output.recv().await.unwrap();
        assert!(matches!(&event, ExecutionEvent::Account(_)));
        AsyncRunner::handle_exec_event(event);

        let balance = native_balance(&harness);
        assert_eq!(balance.total.as_decimal(), dec("1.0001"));
        assert_eq!(balance.locked.as_decimal(), dec("0.18"));
        assert_eq!(balance.free.as_decimal(), dec("0.8201"));
        assert!(
            harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected()
        );

        peer.submissions.ack_gate.add_permits(remaining);
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn native_late_acknowledgement_requires_fill_coverage_after_rest_binding() {
    tokio::time::timeout(Duration::from_secs(22), async {
        let peer = Peer::with_timeout(None, 15).await;
        let (harness, mut output, _data) = native_consumer(&peer).await;

        let connected = || {
            harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected()
        };

        *peer.submissions.outcome.lock().unwrap() = "delayed-partial".into();

        let entry = native_order_builder(&harness, "late-acknowledgement", OrderSide::Buy)
            .quantity(Quantity::from("0.20"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        let id = entry.client_order_id();
        native_submit(&harness, &entry, None);
        native_wait(&mut output, || {
            native_status(&harness, id) == OrderStatus::Accepted && connected()
        })
        .await;

        let refreshed = output.recv().await.unwrap();
        assert!(matches!(refreshed, ExecutionEvent::Account(_)));
        AsyncRunner::handle_exec_event(refreshed);
        assert_eq!(peer.submissions.ack_gate.available_permits(), 0);

        let started = peer.cutoff_read.notified();
        peer.cutoff_gate
            .forget_permits(peer.cutoff_gate.available_permits());
        started.await;
        peer.balance_gate
            .forget_permits(peer.balance_gate.available_permits());
        let reads = peer.balance_reads.load(Ordering::SeqCst);
        peer.cutoff_gate.add_permits(1);
        while peer.balance_reads.load(Ordering::SeqCst) == reads {
            peer.balance_read.notified().await;
        }

        *peer.submissions.outcome.lock().unwrap() = "resting".into();
        let overlap = native_order_builder(&harness, "overlap-late-ack", OrderSide::Buy)
            .quantity(Quantity::from("0.10"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        let overlap_id = overlap.client_order_id();
        native_submit(&harness, &overlap, None);
        native_wait(&mut output, || {
            native_status(&harness, overlap_id) == OrderStatus::Submitted
        })
        .await;

        while peer.submissions.writes.lock().unwrap().len() < 2 {
            peer.submissions.written.notified().await;
        }

        assert!(connected());

        peer.submissions.ack_gate.add_permits(1);
        wait_until_async(|| async { !connected() }, Duration::from_secs(3)).await;
        let retry = peer.cutoff_read.notified();
        peer.balance_gate
            .add_permits(tokio::sync::Semaphore::MAX_PERMITS);
        retry.await;
        assert!(!connected());
        let mut events = native_dispatch(std::iter::from_fn(|| output.try_recv().ok()));

        let covered = peer.cutoff_read.notified();
        peer.cutoff_gate.add_permits(1);
        covered.await;
        assert!(!connected());
        assert_eq!(native_status(&harness, id), OrderStatus::Accepted);
        events.extend(native_dispatch(std::iter::from_fn(|| {
            output.try_recv().ok()
        })));

        let cash = native_fill_for_order(&peer, id.as_str(), "0.10", false);
        peer.cutoff_gate.add_permits(1);

        events.extend(
            native_wait(&mut output, || {
                connected() && native_balance(&harness).total.as_decimal() == cash
            })
            .await,
        );

        let [
            OrderEventAny::Accepted(accepted),
            OrderEventAny::Filled(filled),
        ] = events.as_slice()
        else {
            panic!(
                "expected the overlapping acceptance and one recovered fill, received {events:?}"
            );
        };

        assert_eq!(accepted.client_order_id, overlap_id);
        assert_eq!(filled.client_order_id, id);
        assert_eq!(filled.last_qty, Quantity::from("0.10"));
        assert_eq!(native_status(&harness, id), OrderStatus::PartiallyFilled);
        assert_eq!(native_balance(&harness).locked.as_decimal(), dec("0.12"));

        peer.submissions.ack_gate.add_permits(1);
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn native_quote_flow_stays_admitted_through_own_order_notices() {
    const ROUNDS: usize = 24;
    const FILLED_ROUND: usize = ROUNDS / 2;

    tokio::time::timeout(Duration::from_secs(30), async {
        let peer = Peer::with_timeout(None, 12).await;

        // The expert tier allows five balance reads a second; each recovery pass reads it twice
        {
            let mut limits = peer.limits.lock().unwrap();
            limits["usage_tier"] = "expert".into();
            limits["read"]["refill_rate"] = 20_000.into();
            limits["read"]["bucket_capacity"] = 20_000.into();
        }

        let (harness, mut output, _data) = native_consumer(&peer).await;

        let connected = || {
            harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected()
        };

        let started = peer.cutoff_read.notified();
        peer.cutoff_gate
            .forget_permits(peer.cutoff_gate.available_permits());
        started.await;

        let mut ids: Vec<ClientOrderId> = Vec::with_capacity(ROUNDS);
        for round in 0..ROUNDS {
            let order = native_quote_order(&harness, "flow", round);
            let id = order.client_order_id();
            let notice_first = round % 2 == 1;
            if !notice_first {
                peer.submissions.ack_gate.add_permits(1);
            }

            let written = peer.submissions.written.notified();
            native_try_submit(&harness, &order, None)
                .unwrap_or_else(|e| panic!("round {round} failed admission: {e}"));
            written.await;

            if notice_first {
                native_notify_own_order(&peer, round, id).await;
                peer.submissions.ack_gate.add_permits(1);
            }

            let events = native_wait(&mut output, || {
                matches!(
                    native_status(&harness, id),
                    OrderStatus::Accepted | OrderStatus::Denied | OrderStatus::Rejected
                )
            })
            .await;

            assert!(
                matches!(
                    events.as_slice(),
                    [OrderEventAny::Submitted(_), OrderEventAny::Accepted(_)]
                ),
                "round {round} order events: {events:?}"
            );

            if !notice_first {
                native_notify_own_order(&peer, round, id).await;
            }

            // An update newer than its REST row leaves the next pass without full coverage
            let pending = (round == FILLED_ROUND).then(|| {
                let mut row = peer.orders.lock().unwrap()["orders"][round].clone();
                let updated = row["last_update_time"]
                    .as_str()
                    .unwrap()
                    .parse::<jiff::Timestamp>()
                    .unwrap()
                    .checked_add(jiff::SignedDuration::from_secs(1))
                    .unwrap();
                row["last_updated_ts_ms"] = updated.as_millisecond().into();
                *peer.notification.lock().unwrap() =
                    Some(json!({"type": "user_order", "msg": row}));
                peer.notification_ready.notify_one();
                native_fill_for_order(&peer, ids[0].as_str(), "0.01", true);
                updated
            });

            if pending.is_some() {
                wait_until_async(
                    || async { peer.notification.lock().unwrap().is_none() },
                    Duration::from_secs(5),
                )
                .await;
            }

            // Release the held pass and hold the next one
            let next = peer.cutoff_read.notified();
            peer.cutoff_gate.add_permits(1);
            next.await;

            // The uncovered pass still publishes the fill while quoting continues
            if let Some(updated) = pending {
                let events = native_dispatch(std::iter::from_fn(|| output.try_recv().ok()));
                assert!(
                    events.iter().any(|event| matches!(
                        event,
                        OrderEventAny::Filled(fill) if fill.client_order_id == ids[0]
                    )),
                    "fill was not published during quoting: {events:?}"
                );
                assert!(!connected());
                peer.orders.lock().unwrap()["orders"][round]["last_update_time"] =
                    updated.to_string().into();
            }

            ids.push(id);
        }

        peer.cutoff_gate.add_permits(1);

        loop {
            let event = output.recv().await.unwrap();
            let refreshed = matches!(event, ExecutionEvent::Account(_));
            AsyncRunner::handle_exec_event(event);

            if refreshed {
                break;
            }
        }

        assert!(connected());
        assert_eq!(peer.submissions.writes.lock().unwrap().len(), ROUNDS);
        assert_eq!(native_status(&harness, ids[0]), OrderStatus::Filled);

        for id in &ids[1..] {
            assert_eq!(native_status(&harness, *id), OrderStatus::Accepted);
        }

        assert_eq!(
            native_balance(&harness).locked.as_decimal(),
            dec("0.006000") * Decimal::from(ROUNDS - 1)
        );
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

async fn native_notify_own_order(peer: &Peer, index: usize, id: ClientOrderId) {
    let row = peer.orders.lock().unwrap()["orders"][index].clone();
    assert_eq!(row["client_order_id"], id.as_str());
    *peer.notification.lock().unwrap() = Some(json!({"type": "user_order", "msg": row}));
    peer.notification_ready.notify_one();
    wait_until_async(
        || async { peer.notification.lock().unwrap().is_none() },
        Duration::from_secs(5),
    )
    .await;
}

#[tokio::test]
async fn native_external_cancellation_applies_during_local_submissions() {
    tokio::time::timeout(Duration::from_secs(20), async {
        let peer = Peer::with_timeout(None, 15).await;
        peer.balance.lock().unwrap()["balance_dollars"] = "3.0001".into();
        resting_bootstrap(&peer, &bootstrap_instrument());
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let external = ClientOrderId::from("order-a");

        let connected = || {
            harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected()
        };

        assert_eq!(native_status(&harness, external), OrderStatus::Accepted);
        assert_eq!(native_balance(&harness).locked.as_decimal(), dec("1.2002"));

        let started = peer.cutoff_read.notified();
        peer.cutoff_gate
            .forget_permits(peer.cutoff_gate.available_permits());
        started.await;

        for (id, canceled) in [("external-replay", false), ("external-cancel", true)] {
            let order = native_order_builder(&harness, id, OrderSide::Buy)
                .quantity(Quantity::from("0.10"))
                .time_in_force(TimeInForce::Gtc)
                .build();
            let written = peer.submissions.written.notified();
            native_submit(&harness, &order, None);

            let events = native_wait(&mut output, || {
                native_status(&harness, order.client_order_id()) == OrderStatus::Submitted
            })
            .await;

            assert!(matches!(events.as_slice(), [OrderEventAny::Submitted(_)]));
            written.await;

            if canceled {
                let mut orders = peer.orders.lock().unwrap();
                let row = &mut orders["orders"][0];
                row["status"] = "canceled".into();
                row["remaining_count_fp"] = "0.00".into();
                row["last_update_time"] = jiff::Timestamp::now().to_string().into();
            }

            assert!(output.is_empty());
            let retry = peer.cutoff_read.notified();
            peer.cutoff_gate.add_permits(1);
            retry.await;
            native_dispatch(std::iter::from_fn(|| output.try_recv().ok()));
            assert_eq!(
                native_status(&harness, external),
                if canceled {
                    OrderStatus::Canceled
                } else {
                    OrderStatus::Accepted
                }
            );
            assert!(connected());
        }

        assert_eq!(peer.submissions.writes.lock().unwrap().len(), 2);
        assert_eq!(native_balance(&harness).locked.as_decimal(), dec("0.12"));
        peer.submissions.ack_gate.add_permits(2);
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn native_recovery_keeps_hold_released_after_definitive_local_rejection() {
    tokio::time::timeout(Duration::from_secs(16), async {
        let peer = Peer::with_timeout(None, 10).await;
        seed_flat_native_position(&peer);

        let (harness, mut output, _data) = native_consumer(&peer).await;
        *peer.submissions.outcome.lock().unwrap() = "reject".into();
        let started = peer.cutoff_read.notified();
        peer.cutoff_gate
            .forget_permits(peer.cutoff_gate.available_permits());
        started.await;

        let order = native_order(&harness, "reject-during-recovery", OrderSide::Buy, false);
        let id = order.client_order_id();
        let written = peer.submissions.written.notified();
        native_submit(&harness, &order, None);

        let events = native_wait(&mut output, || {
            native_status(&harness, id) == OrderStatus::Submitted
        })
        .await;

        assert!(matches!(events.as_slice(), [OrderEventAny::Submitted(_)]));
        written.await;

        peer.balance_gate
            .forget_permits(peer.balance_gate.available_permits());
        let reads = peer.balance_reads.load(Ordering::SeqCst);
        peer.cutoff_gate.add_permits(1);
        wait_until_async(
            || async { peer.balance_reads.load(Ordering::SeqCst) > reads },
            Duration::from_secs(10),
        )
        .await;
        peer.submissions.ack_gate.add_permits(1);

        let events = native_wait(&mut output, || {
            native_status(&harness, id) == OrderStatus::Rejected
        })
        .await;

        assert!(matches!(events.as_slice(), [OrderEventAny::Rejected(_)]));
        let balance = output.recv().await.unwrap();
        assert!(matches!(&balance, ExecutionEvent::Account(_)));
        AsyncRunner::handle_exec_event(balance);
        assert_eq!(native_balance(&harness).locked.as_decimal(), Decimal::ZERO);
        assert!(output.is_empty());

        let retry = peer.cutoff_read.notified();
        peer.balance_gate.add_permits(2);
        retry.await;
        native_dispatch(std::iter::from_fn(|| output.try_recv().ok()));
        assert_eq!(native_balance(&harness).locked.as_decimal(), Decimal::ZERO);
        assert!(
            harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected()
        );
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn native_rest_only_fill_publishes_during_local_submissions() {
    tokio::time::timeout(Duration::from_secs(22), async {
        let peer = Peer::with_timeout(None, 10).await;
        peer.submissions.ack_gate.add_permits(2);
        seed_flat_native_position(&peer);

        let (harness, mut output, _data) = native_consumer(&peer).await;

        let connected = || {
            harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected()
        };

        let entry = native_order_builder(&harness, "rest-only-entry", OrderSide::Buy)
            .quantity(Quantity::from("0.10"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        let exit = native_order_builder(&harness, "rest-only-exit", OrderSide::Sell)
            .quantity(Quantity::from("0.10"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        let ids = [entry.client_order_id(), exit.client_order_id()];
        for order in [&entry, &exit] {
            native_submit(&harness, order, None);
            native_wait(&mut output, || {
                native_status(&harness, order.client_order_id()) == OrderStatus::Accepted
                    && connected()
            })
            .await;
        }

        let position = output.recv().await.unwrap();

        let ExecutionEvent::Report(ExecutionReport::Position(report)) = &position else {
            panic!("expected the flat position before the account refresh");
        };

        assert_eq!(report.instrument_id, entry.instrument_id());
        assert_eq!(report.signed_decimal_qty, Decimal::ZERO);
        AsyncRunner::handle_exec_event(position);
        let refreshed = output.recv().await.unwrap();
        assert!(matches!(&refreshed, ExecutionEvent::Account(_)));
        AsyncRunner::handle_exec_event(refreshed);

        let started = peer.cutoff_read.notified();
        peer.cutoff_gate
            .forget_permits(peer.cutoff_gate.available_permits());
        started.await;
        let pending = native_order_builder(&harness, "overlapping-rest-fill", OrderSide::Buy)
            .quantity(Quantity::from("0.10"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        let pending_id = pending.client_order_id();
        native_submit(&harness, &pending, None);
        native_wait(&mut output, || {
            native_status(&harness, pending_id) == OrderStatus::Submitted
        })
        .await;

        while peer.submissions.writes.lock().unwrap().len() < 3 {
            peer.submissions.written.notified().await;
        }

        // The two fills net to zero in cash and position, leaving only unseen order events
        let mut fills = Vec::new();

        for id in ids {
            native_fill_for_order(&peer, id.as_str(), "0.10", true);
            let mut fill = peer.fills.lock().unwrap()["fills"][0].clone();
            fill["fill_id"] = id.as_str().into();
            fill["fee_cost"] = "0.000000".into();
            fills.push(fill);
        }

        for row in peer.orders.lock().unwrap()["orders"]
            .as_array_mut()
            .unwrap()
        {
            row["taker_fees_dollars"] = "0.000000".into();
        }

        peer.positions.lock().unwrap()["market_positions"][0]["position_fp"] = "0.00".into();
        *peer.fills.lock().unwrap() = json!({"fills": fills, "cursor": ""});
        let cash = dec("1.0001");
        peer.balance.lock().unwrap()["balance_dollars"] = "1.0001".into();
        let held = native_balance(&harness);
        assert_eq!(held.total.as_decimal(), cash);
        assert!(output.is_empty());

        // Local submission activity does not hold back the fills this pass collected
        peer.cutoff_gate.add_permits(1);

        let events = native_wait(&mut output, || {
            connected()
                && ids
                    .iter()
                    .all(|id| native_status(&harness, *id) == OrderStatus::Filled)
                && native_status(&harness, pending_id) == OrderStatus::Accepted
                && native_balance(&harness).locked.as_decimal() == dec("0.06")
        })
        .await;

        let [
            OrderEventAny::Accepted(accepted),
            OrderEventAny::Filled(entry_fill),
            OrderEventAny::Filled(exit_fill),
        ] = events.as_slice()
        else {
            panic!("expected one acceptance and two fills, received {events:?}");
        };

        assert_eq!(accepted.client_order_id, pending_id);
        assert_eq!([entry_fill.client_order_id, exit_fill.client_order_id], ids);
        assert_eq!(entry_fill.last_qty, Quantity::from("0.10"));
        assert_eq!(exit_fill.last_qty, Quantity::from("0.10"));
        let balance = native_balance(&harness);
        assert_eq!(balance.total.as_decimal(), cash);
        assert_eq!(balance.locked.as_decimal(), dec("0.06"));
        assert_eq!(balance.free.as_decimal(), dec("0.9401"));
        peer.submissions.ack_gate.add_permits(1);
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn native_recovery_retains_order_confirmation_when_another_fill_is_missing() {
    tokio::time::timeout(Duration::from_secs(18), async {
        let peer = Peer::with_timeout(None, 10).await;
        peer.submissions.ack_gate.add_permits(2);
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let amended = native_order_builder(&harness, "amended", OrderSide::Buy)
            .quantity(Quantity::from("0.10"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        let filled = native_order_builder(&harness, "filled", OrderSide::Buy)
            .quantity(Quantity::from("0.10"))
            .time_in_force(TimeInForce::Gtc)
            .build();

        let connected = || {
            harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected()
        };

        for order in [&amended, &filled] {
            native_submit(&harness, order, None);
            native_wait(&mut output, || {
                native_status(&harness, order.client_order_id()) == OrderStatus::Accepted
                    && connected()
            })
            .await;
        }

        // The last submission acknowledgement can invalidate an in-flight refresh ticket
        loop {
            let event = output.recv().await.unwrap();
            let refreshed = matches!(event, ExecutionEvent::Account(_));
            AsyncRunner::handle_exec_event(event);

            if refreshed {
                break;
            }
        }

        let started = peer.cutoff_read.notified();
        peer.cutoff_gate
            .forget_permits(peer.cutoff_gate.available_permits());
        started.await;

        let version = jiff::Timestamp::now();

        let notice = {
            let mut orders = peer.orders.lock().unwrap();
            let row = &mut orders["orders"][0];
            row["yes_price_dollars"] = "0.4000".into();
            row["no_price_dollars"] = "0.6000".into();
            row["last_update_time"] = version.to_string().into();
            json!({"type": "user_order", "msg": row})
        };

        native_fill_for_order(&peer, "filled", "0.10", true);
        let fills = std::mem::replace(
            &mut *peer.fills.lock().unwrap(),
            json!({"fills": [], "cursor": ""}),
        );
        let retry = peer.cutoff_read.notified();
        *peer.notification.lock().unwrap() = Some(notice);
        peer.notification_ready.notify_one();
        wait_until_async(|| async { !connected() }, Duration::from_secs(5)).await;
        peer.cutoff_gate.add_permits(1);

        tokio::select! {
            biased;
            event = output.recv() => panic!("incomplete order planning published {event:?}"),
            () = retry => {},
        }
        assert!(!connected());

        {
            let mut orders = peer.orders.lock().unwrap();
            let row = &mut orders["orders"][0];
            row["yes_price_dollars"] = "0.5000".into();
            row["no_price_dollars"] = "0.5000".into();
            row["last_update_time"] = version
                .checked_add(jiff::SignedDuration::from_millis(1))
                .unwrap()
                .to_string()
                .into();
        }

        *peer.fills.lock().unwrap() = fills;

        let next_pass = peer.cutoff_read.notified();
        peer.cutoff_gate.add_permits(1);

        let recovered = native_wait(&mut output, || {
            connected() && native_status(&harness, filled.client_order_id()) == OrderStatus::Filled
        });

        let events = tokio::select! {
            biased;
            events = recovered => events,
            () = next_pass => panic!("confirmed order terms did not survive the failed pass"),
        };

        let ([OrderEventAny::Updated(update), OrderEventAny::Filled(fill)]
        | [OrderEventAny::Filled(fill), OrderEventAny::Updated(update)]) = events.as_slice()
        else {
            panic!("expected one amendment and one fill, received {events:?}");
        };

        assert_eq!(update.client_order_id, amended.client_order_id());
        assert_eq!(update.price, Some(Price::from("0.500000")));
        assert_eq!(fill.client_order_id, filled.client_order_id());
        assert_eq!(fill.last_qty, Quantity::from("0.10"));
        let balance = native_balance(&harness);
        assert_eq!(balance.total.as_decimal(), dec("0.94000"));
        assert_eq!(balance.locked.as_decimal(), dec("0.05"));
        assert_eq!(balance.free.as_decimal(), dec("0.89"));
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn native_quote_bursts_continue_through_account_and_fill_recovery() {
    const BURST: usize = 8;
    const LOCAL_ROUNDS: usize = 2;

    tokio::time::timeout(Duration::from_secs(25), async {
        let peer = Peer::with_timeout(None, 10).await;

        // Recovery cadence comes from the cutoff gates and the balance bucket
        {
            let mut limits = peer.limits.lock().unwrap();
            limits["read"]["refill_rate"] = 20_000.into();
            limits["read"]["bucket_capacity"] = 20_000.into();
        }

        peer.submissions.ack_gate.add_permits(1);
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let order = native_order_builder(&harness, "fill-coverage", OrderSide::Buy)
            .quantity(Quantity::from("0.10"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        let id = order.client_order_id();

        let connected = || {
            harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected()
        };

        let writes = || peer.submissions.writes.lock().unwrap().len();

        native_submit(&harness, &order, None);
        native_wait(&mut output, || {
            native_status(&harness, id) == OrderStatus::Accepted && connected()
        })
        .await;

        loop {
            let event = output.recv().await.unwrap();
            let refreshed = matches!(event, ExecutionEvent::Account(_));
            AsyncRunner::handle_exec_event(event);

            if refreshed {
                break;
            }
        }

        let started = peer.cutoff_read.notified();
        peer.cutoff_gate
            .forget_permits(peer.cutoff_gate.available_permits());
        started.await;

        let hold = dec("0.006000");

        for round in 1..=LOCAL_ROUNDS {
            native_quote_burst(
                &harness,
                &peer,
                &mut output,
                &format!("local-{round}"),
                BURST,
            )
            .await;
            assert_eq!(writes(), 1 + BURST * round);
            assert_eq!(
                native_balance(&harness).locked.as_decimal(),
                dec("0.06") + hold * Decimal::from(BURST * round)
            );

            assert!(output.is_empty());
            let retry = peer.cutoff_read.notified();
            peer.cutoff_gate.add_permits(1);
            retry.await;
            native_dispatch(std::iter::from_fn(|| output.try_recv().ok()));
        }

        assert!(connected());
        let resting = peer.orders.lock().unwrap().clone();
        let starting_positions = peer.positions.lock().unwrap().clone();
        let starting_cash = peer.balance.lock().unwrap()["balance_dollars"].clone();
        let cash = native_fill_for_order(&peer, "fill-coverage", "0.10", true);
        let filled_positions =
            std::mem::replace(&mut *peer.positions.lock().unwrap(), starting_positions);
        peer.balance.lock().unwrap()["balance_dollars"] = starting_cash;
        let filled = std::mem::replace(&mut *peer.orders.lock().unwrap(), resting);
        let fills = std::mem::replace(
            &mut *peer.fills.lock().unwrap(),
            json!({"fills": [], "cursor": ""}),
        );
        let fill = &fills["fills"][0];
        let trade_id = TradeId::from(fill["fill_id"].as_str().unwrap());
        let ts: jiff::Timestamp = fill["created_time"].as_str().unwrap().parse().unwrap();
        *peer.notification.lock().unwrap() = Some(json!({
            "type": "fill",
            "msg": {
                "trade_id": fill["fill_id"],
                "market_ticker": fill["market_ticker"],
                "order_id": fill["order_id"],
                "exchange_index": 3,
                "subaccount_number": 0,
                "ts_ms": ts.as_millisecond(),
            }
        }));
        peer.notification_ready.notify_one();
        wait_until_async(|| async { !connected() }, Duration::from_secs(5)).await;

        let phases = [("missing-fill", None), ("lagging-order", Some(fills))];
        for (phase_index, (phase, partial_fills)) in phases.into_iter().enumerate() {
            if let Some(fills) = partial_fills {
                *peer.fills.lock().unwrap() = fills;
            }

            native_quote_burst(&harness, &peer, &mut output, phase, BURST).await;
            assert_eq!(writes(), 1 + BURST * (LOCAL_ROUNDS + phase_index + 1));
            assert!(output.is_empty());
            let retry = peer.cutoff_read.notified();
            peer.cutoff_gate.add_permits(1);
            retry.await;
            native_dispatch(std::iter::from_fn(|| output.try_recv().ok()));
            assert!(!connected());
            assert_eq!(native_status(&harness, id), OrderStatus::Accepted);
        }

        {
            let mut orders = peer.orders.lock().unwrap();

            let recovering: Vec<_> = orders["orders"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|row| {
                    let id = row["client_order_id"].as_str().unwrap();
                    id.starts_with("missing-fill") || id.starts_with("lagging-order")
                })
                .cloned()
                .collect();

            *orders = filled;
            orders["orders"].as_array_mut().unwrap().extend(recovering);
        }

        *peer.positions.lock().unwrap() = filled_positions;
        peer.balance.lock().unwrap()["balance_dollars"] = cash.to_string().into();
        peer.cutoff_gate.add_permits(1);

        let events = native_wait(&mut output, || {
            connected() && native_status(&harness, id) == OrderStatus::Filled
        })
        .await;

        let [OrderEventAny::Filled(fill)] = events.as_slice() else {
            panic!("expected one fill, received {events:?}");
        };

        assert_eq!(fill.client_order_id, id);
        assert_eq!(fill.trade_id, trade_id);
        assert_eq!(fill.last_qty, Quantity::from("0.10"));
        let locked = hold * Decimal::from(BURST * (LOCAL_ROUNDS + 2));
        let balance = native_balance(&harness);
        assert_eq!(balance.total.as_decimal(), cash);
        assert_eq!(balance.locked.as_decimal(), locked);
        assert_eq!(balance.free.as_decimal(), cash - locked);

        native_quote_burst(&harness, &peer, &mut output, "after-fill", BURST).await;
        assert_eq!(writes(), 1 + BURST * (LOCAL_ROUNDS + 3));
        let locked = locked + hold * Decimal::from(BURST);
        let balance = native_balance(&harness);
        assert_eq!(balance.total.as_decimal(), cash);
        assert_eq!(balance.locked.as_decimal(), locked);
        assert_eq!(balance.free.as_decimal(), cash - locked);
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

async fn native_quote_burst(
    harness: &ExecutionHarness,
    peer: &Peer,
    output: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    prefix: &str,
    count: usize,
) {
    peer.submissions.ack_gate.add_permits(count);
    let mut ids = Vec::with_capacity(count);
    for index in 0..count {
        let order = native_quote_order(harness, prefix, index);
        native_try_submit(harness, &order, None)
            .unwrap_or_else(|e| panic!("{prefix} quote {index} failed admission: {e}"));
        ids.push(order.client_order_id());
    }

    let events = native_wait(output, || {
        ids.iter()
            .all(|id| native_status(harness, *id) == OrderStatus::Accepted)
            || ids.iter().any(|id| {
                matches!(
                    native_status(harness, *id),
                    OrderStatus::Denied | OrderStatus::Rejected
                )
            })
    })
    .await;

    assert_eq!(events.len(), count * 2, "{prefix} order events: {events:?}");

    for id in ids {
        let quote_events: Vec<_> = events
            .iter()
            .filter(|event| event.client_order_id() == id)
            .collect();
        assert!(
            matches!(
                quote_events.as_slice(),
                [OrderEventAny::Submitted(_), OrderEventAny::Accepted(_)]
            ),
            "{id} order events: {quote_events:?}"
        );
    }
}

fn native_quote_order(harness: &ExecutionHarness, prefix: &str, index: usize) -> OrderAny {
    native_order_builder(harness, &format!("{prefix}-{index}"), OrderSide::Buy)
        .quantity(Quantity::from("0.01"))
        .time_in_force(TimeInForce::Gtc)
        .build()
}

async fn native_reset_on_fill(
    harness: &ExecutionHarness,
    output: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    events: &mut Vec<OrderEventAny>,
    id: ClientOrderId,
) {
    loop {
        let event = output.recv().await.unwrap();
        if let ExecutionEvent::Order(order) = &event {
            events.push(order.clone());
        }

        if matches!(&event, ExecutionEvent::Order(OrderEventAny::Filled(_))) {
            assert_eq!(native_status(harness, id), OrderStatus::Accepted);
            harness
                .exec_engine()
                .borrow_mut()
                .get_client_adapter_mut(&harness.client_id())
                .unwrap()
                .reset()
                .unwrap();
            let replay = native_reconnect(harness, output).await;
            assert!(replay.iter().all(|event| matches!(
                event,
                ExecutionEvent::Report(ExecutionReport::Position(_))
            )));
            AsyncRunner::handle_exec_event(event);
            replay_bootstrap(&replay);
            break;
        }

        AsyncRunner::handle_exec_event(event);
    }
}

#[rstest]
#[case(false)]
#[case(true)]
#[tokio::test]
async fn native_gtc_queued_denial_keeps_the_submission_claim(#[case] upfront: bool) {
    tokio::time::timeout(Duration::from_secs(12), async {
        let peer = Peer::with_timeout(None, 10).await;
        let (harness, mut output, _data) = native_consumer(&peer).await;

        let params = if upfront {
            Some(nautilus_core::Params::new(
                [("subaccount".into(), 1.into())].into(),
            ))
        } else {
            None
        };

        // The off-grid price fails in the queued submission task, after the claim
        let order = native_order_builder(&harness, "denied-duplicate", OrderSide::Buy)
            .price(Price::from(if upfront { "0.600000" } else { "0.600100" }))
            .time_in_force(TimeInForce::Gtc)
            .build();
        native_submit(&harness, &order, params);
        let mut denied = None;
        while denied.is_none() {
            let event = output.recv().await.unwrap();
            if let ExecutionEvent::Order(OrderEventAny::Denied(value)) = event {
                denied = Some(value);
            } else {
                AsyncRunner::handle_exec_event(event);
            }
        }

        assert_eq!(
            native_status(&harness, order.client_order_id()),
            OrderStatus::Initialized
        );
        let cmd = SubmitOrder::from_order(
            &order,
            harness.trader_id(),
            Some(harness.client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
        );
        assert_eq!(
            harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .submit_order(cmd)
                .unwrap_err()
                .to_string(),
            "Kalshi submission already claimed"
        );

        let query = QueryOrder::new(
            harness.trader_id(),
            Some(harness.client_id()),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );

        harness
            .exec_engine()
            .borrow()
            .get_client(&harness.client_id())
            .unwrap()
            .query_order(query)
            .unwrap();

        let replay = native_wait(&mut output, || {
            harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected()
        })
        .await;

        assert_eq!(replay, Vec::<OrderEventAny>::new());
        assert_eq!(native_balance(&harness).locked.as_decimal(), Decimal::ZERO);
        assert_eq!(native_balance(&harness).free.as_decimal(), dec("1.0001"));
        AsyncRunner::handle_exec_event(ExecutionEvent::Order(OrderEventAny::Denied(
            denied.unwrap(),
        )));
        assert_eq!(
            native_status(&harness, order.client_order_id()),
            OrderStatus::Denied
        );
        assert_eq!(peer.submissions.writes.lock().unwrap().len(), 0);
        assert_eq!(native_balance(&harness).locked.as_decimal(), Decimal::ZERO);
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[allow(
    clippy::await_holding_refcell_ref,
    reason = "lifecycle owns the client borrow and does not consume order events"
)]
async fn native_disconnect(harness: &ExecutionHarness) {
    harness
        .exec_engine()
        .borrow_mut()
        .get_client_adapter_mut(&harness.client_id())
        .unwrap()
        .disconnect()
        .await
        .unwrap();
}

#[allow(
    clippy::await_holding_refcell_ref,
    reason = "bootstrap consumes accounts and queues order events until the client borrow ends"
)]
async fn native_reconnect(
    harness: &ExecutionHarness,
    output: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
) -> Vec<ExecutionEvent> {
    let mut engine = harness.exec_engine().borrow_mut();
    let client = engine.get_client_adapter_mut(&harness.client_id()).unwrap();
    client.stop().unwrap();
    connect_consuming_accounts(client.as_mut(), output).await
}

#[tokio::test]
async fn native_gtc_reset_keeps_pending_write_authority_for_late_recovery() {
    tokio::time::timeout(Duration::from_secs(18), async {
        let peer = Peer::with_timeout(None, 10).await;
        *peer.submissions.outcome.lock().unwrap() = "unknown".into();
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let order = native_order(&harness, "reset-pending", OrderSide::Buy, false);
        let id = order.client_order_id();
        native_submit(&harness, &order, None);
        let events = native_wait(&mut output, || {
            native_status(&harness, id) == OrderStatus::Submitted
        })
        .await;

        assert_eq!(events.len(), 1);
        peer.submissions.written.notified().await;
        let held = native_balance(&harness);
        harness
            .exec_engine()
            .borrow_mut()
            .get_client_adapter_mut(&harness.client_id())
            .unwrap()
            .reset()
            .unwrap();
        native_disconnect(&harness).await;
        peer.submissions.ack_gate.add_permits(1);
        let replay = native_reconnect(&harness, &mut output).await;
        assert!(replay.is_empty());
        assert_eq!(native_status(&harness, id), OrderStatus::Submitted);
        assert_eq!(native_balance(&harness), held);
        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let mut source = fixtures["order"]["order"].clone();
        let now = jiff::Timestamp::now().to_string();
        source["order_id"] = "native-1".into();
        source["client_order_id"] = id.as_str().into();
        source["ticker"] = order.instrument_id().symbol.as_str().into();
        source["book_side"] = "bid".into();
        source["outcome_side"] = "yes".into();
        source["fill_count_fp"] = "0.00".into();
        source["remaining_count_fp"] = "1.25".into();
        source["initial_count_fp"] = "1.25".into();
        source["yes_price_dollars"] = "0.600000".into();
        source["no_price_dollars"] = "0.400000".into();
        source["created_time"] = now.clone().into();
        source["last_update_time"] = now.into();
        for key in [
            "taker_fees_dollars",
            "maker_fees_dollars",
            "taker_fill_cost_dollars",
            "maker_fill_cost_dollars",
        ] {
            source[key] = "0.000000".into();
        }

        *peer.orders.lock().unwrap() = json!({"orders":[source],"cursor":""});

        let events = native_wait(&mut output, || {
            native_status(&harness, id) == OrderStatus::Accepted
                && harness
                    .exec_engine()
                    .borrow()
                    .get_client(&harness.client_id())
                    .unwrap()
                    .is_connected()
        })
        .await;

        assert_eq!(events.len(), 1);
        assert!(matches!(events[0], OrderEventAny::Accepted(_)));
        assert_eq!(
            harness
                .cache()
                .borrow()
                .order(&id)
                .unwrap()
                .venue_order_id(),
            Some(VenueOrderId::from("native-1"))
        );
        assert_eq!(native_balance(&harness), held);
        assert_eq!(held.total.as_decimal(), dec("1.0001"));
        assert_eq!(held.locked.as_decimal(), dec("0.750000"));
        assert_eq!(held.free.as_decimal(), dec("0.250100"));
        assert_eq!(peer.submissions.writes.lock().unwrap().len(), 1);
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[rstest]
#[case(TimeInForce::Ioc, "immediate_or_cancel", OrderStatus::Canceled)]
#[case(TimeInForce::Fok, "fill_or_kill", OrderStatus::Canceled)]
#[case(TimeInForce::Gtd, "good_till_canceled", OrderStatus::Accepted)]
#[tokio::test]
async fn native_limit_matrix_recovers_final_state_and_exact_wire(
    #[case] tif: TimeInForce,
    #[case] wire_tif: &str,
    #[case] status: OrderStatus,
    #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
) {
    tokio::time::timeout(Duration::from_secs(18), async {
        let peer = Peer::with_timeout(None, 10).await;
        if tif != TimeInForce::Gtd {
            *peer.submissions.outcome.lock().unwrap() = "immediate".into();
        }

        let (harness, mut output, _data) = native_consumer(&peer).await;
        let mut builder = native_order_builder(&harness, "matrix-native", side);
        builder
            .time_in_force(tif)
            .post_only(tif == TimeInForce::Gtd);
        if tif == TimeInForce::Gtd {
            builder.expire_time(UnixNanos::from(4_102_444_800_000_000_000));
        }

        let order = builder.build();
        let id = order.client_order_id();
        native_submit(&harness, &order, None);
        peer.submissions.ack_gate.add_permits(1);

        let events = native_wait(&mut output, || {
            native_status(&harness, id) == status
                && harness
                    .exec_engine()
                    .borrow()
                    .get_client(&harness.client_id())
                    .unwrap()
                    .is_connected()
        })
        .await;

        let mut expected =
            serde_json::from_str::<Value>(include_str!("../../test_data/rest_requests.json"))
                .unwrap()["native_limit_matrix"]
                .clone();
        expected["ticker"] = serde_json::json!(order.instrument_id().symbol.as_str());
        expected["side"] = serde_json::json!(if side == OrderSide::Buy { "bid" } else { "ask" });
        expected["time_in_force"] = serde_json::json!(wire_tif);
        expected["post_only"] = serde_json::json!(tif == TimeInForce::Gtd);
        if tif == TimeInForce::Gtd {
            expected["expiration_time"] = 4_102_444_800_i64.into();
        }

        assert_eq!(*peer.submissions.writes.lock().unwrap(), vec![expected]);
        assert_eq!(
            events.len(),
            if status == OrderStatus::Canceled {
                3
            } else {
                2
            }
        );
        assert!(matches!(events[0], OrderEventAny::Submitted(_)));
        assert!(matches!(events[1], OrderEventAny::Accepted(_)));

        if status == OrderStatus::Canceled {
            assert!(matches!(events[2], OrderEventAny::Canceled(_)));
        }

        let locked = if status == OrderStatus::Canceled {
            Decimal::ZERO
        } else if side == OrderSide::Buy {
            dec("0.750000")
        } else {
            dec("0.500000")
        };

        assert_eq!(native_balance(&harness).total.as_decimal(), dec("1.0001"));
        assert_eq!(native_balance(&harness).locked.as_decimal(), locked);
        assert_eq!(
            native_balance(&harness).free.as_decimal(),
            dec("1.0001") - locked
        );
        assert_eq!(
            harness.cache().borrow().order(&id).unwrap().filled_qty(),
            Quantity::from("0.00")
        );
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[rstest]
#[case::flat_buy(
    None,
    OrderSide::Buy,
    "0.25",
    false,
    Some("VALIDATION_FAILED: Kalshi reduce-only side does not reduce the account net")
)]
#[case::flat_sell(
    None,
    OrderSide::Sell,
    "0.25",
    false,
    Some("VALIDATION_FAILED: Kalshi reduce-only side does not reduce the account net")
)]
#[case::wrong_side(
    Some(OrderSide::Buy),
    OrderSide::Buy,
    "0.25",
    false,
    Some("VALIDATION_FAILED: Kalshi reduce-only side does not reduce the account net")
)]
#[case::oversize(
    Some(OrderSide::Buy),
    OrderSide::Sell,
    "0.26",
    false,
    Some("VALIDATION_FAILED: Kalshi reduce-only quantity exceeds the unreserved account net")
)]
#[case::long(Some(OrderSide::Buy), OrderSide::Sell, "0.25", false, None)]
#[case::short(Some(OrderSide::Sell), OrderSide::Buy, "0.25", false, None)]
#[case::short_oversize(
    Some(OrderSide::Sell),
    OrderSide::Buy,
    "0.26",
    false,
    Some("VALIDATION_FAILED: Kalshi reduce-only quantity exceeds the unreserved account net")
)]
#[case::external(
    Some(OrderSide::Buy),
    OrderSide::Sell,
    "0.25",
    true,
    Some("VALIDATION_FAILED: Kalshi reduce-only quantity exceeds the unreserved account net")
)]
#[case::external_with_capacity(
    Some(OrderSide::Buy),
    OrderSide::Sell,
    "0.10",
    true,
    Some(concat!(
        "VALIDATION_FAILED: Kalshi reduce-only requires resolved external orders ",
        "on its reducing side"
    ))
)]
#[tokio::test]
async fn native_reduce_only_ioc_uses_account_net_across_strategies(
    #[case] opening: Option<OrderSide>,
    #[case] side: OrderSide,
    #[case] qty: &str,
    #[case] external_order: bool,
    #[case] reason: Option<&str>,
) {
    tokio::time::timeout(Duration::from_secs(18), async {
        let peer = Peer::with_timeout(None, 10).await;
        peer.market.lock().unwrap()["open_time"] = "2020-01-01T00:00:00Z".into();
        peer.market.lock().unwrap()["close_time"] = "2100-01-01T00:00:00Z".into();
        *peer.submissions.outcome.lock().unwrap() = "immediate".into();
        let instrument = bootstrap_instrument();
        let (harness, mut client, mut output, _data) =
            bootstrap_consumer(&peer, &instrument, false);

        if let Some(opening) = opening {
            let position_id = PositionId::from(format!("{}-OWNER-001", instrument.id));
            bootstrap_opening_position(&harness, &instrument, opening, position_id);
            let fixtures: Value =
                serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
            let mut position = fixtures["positions"]["market_positions"][0].clone();
            position["ticker"] = instrument.id.symbol.as_str().into();
            position["position_fp"] = if opening == OrderSide::Sell {
                "-0.25"
            } else {
                "0.25"
            }
            .into();

            *peer.positions.lock().unwrap() =
                json!({"market_positions":[position],"event_positions":[],"cursor":""});
        }

        if external_order {
            let fixtures: Value =
                serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
            let mut external = fixtures["order"]["order"].clone();
            external["order_id"] = "external-competing".into();
            external["client_order_id"] = "external-competing".into();
            external["ticker"] = instrument.id.symbol.as_str().into();
            external["book_side"] = "ask".into();
            external["outcome_side"] = "no".into();
            external["status"] = "resting".into();
            external["fill_count_fp"] = "0.00".into();
            external["remaining_count_fp"] = "0.10".into();
            external["initial_count_fp"] = "0.10".into();
            external["yes_price_dollars"] = "0.600000".into();
            external["no_price_dollars"] = "0.400000".into();
            external["expiration_time"] = Value::Null;
            *peer.orders.lock().unwrap() = json!({"orders":[external],"cursor":""});
        }

        client.start().unwrap();
        let queued = connect_consuming_accounts(&mut client, &mut output).await;
        assert!(queued.iter().all(|event| matches!(
            event,
            ExecutionEvent::Report(
                ExecutionReport::OrderWithFills(_, _) | ExecutionReport::Position(_)
            )
        )));
        assert_eq!(
            queued
                .iter()
                .filter(|event| matches!(
                    event,
                    ExecutionEvent::Report(ExecutionReport::OrderWithFills(_, _))
                ))
                .count(),
            usize::from(external_order) * 2
        );
        replay_bootstrap(&queued);
        harness.register_client(Box::new(client)).unwrap();

        let order = native_order_builder(&harness, "reduce-native", side)
            .strategy_id("OWNER-001".into())
            .quantity(Quantity::from(qty))
            .time_in_force(TimeInForce::Ioc)
            .reduce_only(true)
            .build();
        let id = order.client_order_id();
        native_submit(&harness, &order, None);
        peer.submissions.ack_gate.add_permits(1);

        let expected = if reason.is_none() {
            OrderStatus::Canceled
        } else {
            OrderStatus::Denied
        };

        let events = native_wait(&mut output, || {
            native_status(&harness, id) == expected
                && harness
                    .exec_engine()
                    .borrow()
                    .get_client(&harness.client_id())
                    .unwrap()
                    .is_connected()
        })
        .await;

        if let Some(reason) = reason {
            assert_eq!(events.len(), 1);

            let OrderEventAny::Denied(denied) = &events[0] else {
                panic!("expected Denied")
            };

            assert_eq!(denied.reason.as_str(), reason);
            assert_eq!(peer.submissions.writes.lock().unwrap().len(), 0);
        } else {
            assert_eq!(events.len(), 3);
            assert!(matches!(events[0], OrderEventAny::Submitted(_)));
            assert!(matches!(events[1], OrderEventAny::Accepted(_)));
            assert!(matches!(events[2], OrderEventAny::Canceled(_)));

            let mut expected =
                serde_json::from_str::<Value>(include_str!("../../test_data/rest_requests.json"))
                    .unwrap()["native_reduce"]
                    .clone();
            expected["ticker"] = serde_json::json!(instrument.id.symbol.as_str());
            expected["side"] =
                serde_json::json!(if side == OrderSide::Buy { "bid" } else { "ask" });

            assert_eq!(*peer.submissions.writes.lock().unwrap(), vec![expected]);
        }

        assert_eq!(native_balance(&harness).total.as_decimal(), dec("1.0001"));
        assert_eq!(
            native_balance(&harness).locked.as_decimal(),
            if external_order {
                dec("0.040000")
            } else {
                Decimal::ZERO
            }
        );
        assert_eq!(
            native_balance(&harness).free.as_decimal(),
            if external_order {
                dec("0.960100")
            } else {
                dec("1.0001")
            }
        );
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[rstest]
#[case::unbound(false)]
#[case::explicit(true)]
#[tokio::test]
async fn native_reduce_only_accepts_scoped_external_netting_position(#[case] explicit: bool) {
    tokio::time::timeout(Duration::from_secs(18), async {
        let peer = Peer::with_timeout(None, 10).await;
        peer.market.lock().unwrap()["open_time"] = "2020-01-01T00:00:00Z".into();
        peer.market.lock().unwrap()["close_time"] = "2100-01-01T00:00:00Z".into();
        *peer.submissions.outcome.lock().unwrap() = "immediate".into();
        let instrument = bootstrap_instrument();
        let (harness, mut client, mut output, _data) =
            bootstrap_consumer(&peer, &instrument, false);
        let strategy_id = StrategyId::external();
        let position_id = external_netting_position_id(instrument.id, harness.account_id());
        bootstrap_strategy_position(
            &harness,
            &instrument,
            OrderSide::Buy,
            position_id,
            strategy_id,
        );
        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let mut position = fixtures["positions"]["market_positions"][0].clone();
        position["ticker"] = instrument.id.symbol.as_str().into();
        position["position_fp"] = "0.25".into();
        *peer.positions.lock().unwrap() =
            json!({"market_positions":[position],"event_positions":[],"cursor":""});

        client.start().unwrap();
        replay_bootstrap(&connect_consuming_accounts(&mut client, &mut output).await);
        harness.register_client(Box::new(client)).unwrap();
        peer.submissions.ack_gate.add_permits(1);

        let order = native_order_builder(&harness, "reduce-external-scoped", OrderSide::Sell)
            .strategy_id(strategy_id)
            .quantity(Quantity::from("0.10"))
            .time_in_force(TimeInForce::Ioc)
            .reduce_only(true)
            .build();
        let cmd = SubmitOrder::from_order(
            &order,
            harness.trader_id(),
            Some(harness.client_id()),
            explicit.then_some(position_id),
            UUID4::new(),
            UnixNanos::default(),
        );
        harness
            .exec_engine()
            .borrow_mut()
            .execute(TradingCommand::SubmitOrder(cmd));
        let id = order.client_order_id();
        native_wait(&mut output, || native_status(&harness, id).is_closed()).await;
        assert_eq!(native_status(&harness, id), OrderStatus::Canceled);

        {
            let writes = peer.submissions.writes.lock().unwrap();

            let [request] = writes.as_slice() else {
                panic!("Expected one Kalshi submission");
            };

            assert_eq!(request["client_order_id"], id.as_str());
            assert_eq!(request["side"], "ask");
            assert_eq!(request["count"], "0.1");
            assert_eq!(request["reduce_only"], true);
        }

        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn native_reduce_only_requires_recovery_readiness() {
    tokio::time::timeout(Duration::from_secs(18), async {
        let peer = Peer::with_timeout(None, 10).await;
        let instrument = bootstrap_instrument();
        let (harness, mut client, mut output, _data) =
            bootstrap_consumer(&peer, &instrument, false);
        let position_id = PositionId::from(format!("{}-OWNER-001", instrument.id));
        bootstrap_opening_position(&harness, &instrument, OrderSide::Buy, position_id);
        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let mut position = fixtures["positions"]["market_positions"][0].clone();
        position["ticker"] = instrument.id.symbol.as_str().into();
        position["position_fp"] = "0.25".into();
        *peer.positions.lock().unwrap() =
            json!({"market_positions":[position],"event_positions":[],"cursor":""});

        client.start().unwrap();
        let queued = connect_consuming_accounts(&mut client, &mut output).await;
        replay_bootstrap(&queued);
        harness.register_client(Box::new(client)).unwrap();

        let connected = || {
            harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected()
        };

        let started = peer.cutoff_read.notified();
        peer.cutoff_gate
            .forget_permits(peer.cutoff_gate.available_permits());
        let mut notification =
            serde_json::from_str::<Value>(include_str!("../../test_data/websocket_messages.json"))
                .unwrap()["position_native"]
                .clone();
        notification["msg"]["market_ticker"] = instrument.id.symbol.as_str().into();
        *peer.notification.lock().unwrap() = Some(notification);
        peer.notification_ready.notify_one();
        started.await;
        wait_until_async(|| async { !connected() }, Duration::from_secs(5)).await;

        let order = native_order_builder(&harness, "reduce-recovering", OrderSide::Sell)
            .strategy_id("OWNER-001".into())
            .quantity(Quantity::from("0.25"))
            .time_in_force(TimeInForce::Ioc)
            .reduce_only(true)
            .build();
        let error = native_try_submit(&harness, &order, None).unwrap_err();

        assert_eq!(
            error.to_string(),
            "Kalshi submission requires current-session readiness"
        );
        assert!(peer.submissions.writes.lock().unwrap().is_empty());
        peer.cutoff_gate
            .add_permits(tokio::sync::Semaphore::MAX_PERMITS);
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn native_reduce_only_stops_when_recovery_session_changes_before_dispatch() {
    tokio::time::timeout(Duration::from_secs(20), async {
        let peer = Peer::with_timeout(None, 10).await;
        let instrument = bootstrap_instrument();
        let (harness, mut client, mut output, _data) =
            bootstrap_consumer(&peer, &instrument, false);
        let position_id = PositionId::from(format!("{}-OWNER-001", instrument.id));
        bootstrap_opening_position(&harness, &instrument, OrderSide::Buy, position_id);
        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let mut position = fixtures["positions"]["market_positions"][0].clone();
        position["ticker"] = instrument.id.symbol.as_str().into();
        position["position_fp"] = "0.25".into();
        *peer.positions.lock().unwrap() =
            json!({"market_positions":[position],"event_positions":[],"cursor":""});

        client.start().unwrap();
        let queued = connect_consuming_accounts(&mut client, &mut output).await;
        replay_bootstrap(&queued);
        harness.register_client(Box::new(client)).unwrap();
        let discovery = native_hold_quota_discovery(&peer).await;

        let order = native_order_builder(&harness, "reduce-session", OrderSide::Sell)
            .strategy_id("OWNER-001".into())
            .quantity(Quantity::from("0.25"))
            .time_in_force(TimeInForce::Ioc)
            .reduce_only(true)
            .build();
        let id = order.client_order_id();
        native_submit(&harness, &order, None);
        native_wait(&mut output, || {
            native_status(&harness, id) == OrderStatus::Submitted
        })
        .await;

        // A query restores the cache into a new recovery session
        let query = QueryOrder::new(
            harness.trader_id(),
            Some(harness.client_id()),
            order.strategy_id(),
            order.instrument_id(),
            id,
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );

        harness
            .exec_engine()
            .borrow()
            .get_client(&harness.client_id())
            .unwrap()
            .query_order(query)
            .unwrap();
        drop(discovery);

        let events = tokio::select! {
            () = peer.submissions.written.notified() => {
                panic!("reduce-only submission reached the venue after its session changed")
            }
            events = native_wait(&mut output, || {
                native_status(&harness, id) == OrderStatus::Rejected
            }) => events,
        };

        let OrderEventAny::Rejected(rejected) = events.last().unwrap() else {
            panic!("expected Rejected")
        };

        assert_eq!(rejected.reason.as_str(), "Order was not sent");
        assert!(peer.submissions.writes.lock().unwrap().is_empty());
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn native_automatic_reconnect_recovers_missed_fill_once() {
    tokio::time::timeout(Duration::from_secs(40), async {
        let peer = Peer::with_timeout(None, 10).await;
        peer.submissions.ack_gate.add_permits(1);
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let connected = || {
            harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected()
        };
        let session = || {
            let cache = harness.cache().borrow();
            let account = cache.account(&harness.account_id()).unwrap();
            account.last_event().unwrap().info.as_ref().unwrap()["kalshi_session"].clone()
        };
        let order = native_order_builder(&harness, "automatic-recovery", OrderSide::Buy)
            .quantity(Quantity::from("0.20"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        let id = order.client_order_id();
        native_submit(&harness, &order, None);
        native_wait(&mut output, || {
            native_status(&harness, id) == OrderStatus::Accepted && connected()
        })
        .await;

        let original_session = session();
        let writes = peer.submissions.writes.lock().unwrap().clone();
        let changes = peer.changes.writes.lock().unwrap().clone();
        let batches = peer.batches.writes.lock().unwrap().clone();
        assert_eq!(writes.len(), 1);
        let subscriptions = ["fill", "market_positions", "user_orders"]
            .map(|channel| json!({"channels": [channel]}));
        let assert_replays = |sessions: usize| {
            let params = peer.subscribe_params.lock().unwrap();
            assert_eq!(params.len(), sessions * subscriptions.len());
            for replay in params.chunks_exact(subscriptions.len()) {
                assert_eq!(replay, subscriptions);
            }
        };
        assert_replays(1);

        let (arrival, decide) = peer.hold_next_upgrade();
        peer.disconnect_websocket();
        arrival.await.unwrap();
        wait_until_async(|| async { !connected() }, Duration::from_secs(5)).await;
        assert_eq!(session(), original_session);
        let cash = native_fill_for_order(&peer, id.as_str(), "0.10", false);
        let fill = peer.fills.lock().unwrap()["fills"][0].clone();
        let trade_id = TradeId::from(fill["fill_id"].as_str().unwrap());
        let ts: jiff::Timestamp = fill["created_time"].as_str().unwrap().parse().unwrap();
        let notice = json!({
            "type": "fill",
            "msg": {
                "trade_id": fill["fill_id"],
                "market_ticker": fill["market_ticker"],
                "order_id": fill["order_id"],
                "exchange_index": 3,
                "subaccount_number": 0,
                "ts_ms": ts.as_millisecond(),
            }
        });
        let hold_balance = || {
            peer.balance_gate
                .forget_permits(peer.balance_gate.available_permits());
            peer.balance_reads.load(Ordering::SeqCst)
        };
        let release_balance = || {
            peer.balance_gate
                .add_permits(tokio::sync::Semaphore::MAX_PERMITS);
        };
        let reads = hold_balance();
        decide.send(UpgradeDecision::Proceed).unwrap();

        while peer.balance_reads.load(Ordering::SeqCst) == reads {
            peer.balance_read.notified().await;
        }
        assert_replays(2);
        assert!(!connected());
        release_balance();
        let mut events = native_wait(&mut output, || {
            connected()
                && session() != original_session
                && native_status(&harness, id) == OrderStatus::PartiallyFilled
                && native_balance(&harness).total.as_decimal() == cash
        })
        .await;
        let before_notice = session();
        let reads = hold_balance();
        *peer.notification.lock().unwrap() = Some(notice);
        peer.notification_ready.notify_one();

        wait_until_async(
            || async {
                let notice_dequeued = peer.notification.lock().unwrap().is_none();
                notice_dequeued && peer.balance_reads.load(Ordering::SeqCst) > reads && !connected()
            },
            Duration::from_secs(5),
        )
        .await;
        assert!(!connected());
        release_balance();
        events.extend(native_wait(&mut output, || connected() && session() != before_notice).await);
        assert_replays(2);

        let restored_session = session();
        let (arrival, decide) = peer.hold_next_upgrade();
        peer.disconnect_websocket();
        arrival.await.unwrap();
        wait_until_async(|| async { !connected() }, Duration::from_secs(5)).await;
        let reads = hold_balance();
        decide.send(UpgradeDecision::Proceed).unwrap();

        while peer.balance_reads.load(Ordering::SeqCst) == reads {
            peer.balance_read.notified().await;
        }
        assert!(!connected());
        assert_replays(3);
        release_balance();
        events.extend(
            native_wait(&mut output, || connected() && session() != restored_session).await,
        );
        assert_eq!(native_status(&harness, id), OrderStatus::PartiallyFilled);
        assert_eq!(native_balance(&harness).total.as_decimal(), cash);
        native_disconnect(&harness).await;
        events.extend(native_dispatch(std::iter::from_fn(|| {
            output.try_recv().ok()
        })));

        let fills: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                OrderEventAny::Filled(fill) => Some(fill),
                _ => None,
            })
            .collect();
        assert_eq!(fills.len(), 1);
        assert_eq!(fills[0].client_order_id, id);
        assert_eq!(fills[0].trade_id, trade_id);
        assert_eq!(fills[0].last_qty, Quantity::from("0.10"));
        assert_eq!(*peer.submissions.writes.lock().unwrap(), writes);
        assert_eq!(*peer.changes.writes.lock().unwrap(), changes);
        assert_eq!(*peer.batches.writes.lock().unwrap(), batches);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn native_queued_submission_stops_when_connection_drops_before_dispatch() {
    tokio::time::timeout(Duration::from_secs(20), async {
        let peer = Peer::with_timeout(None, 10).await;
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let discovery = native_hold_quota_discovery(&peer).await;
        let order = native_order(&harness, "queued-disconnect", OrderSide::Buy, false);
        let id = order.client_order_id();
        native_submit(&harness, &order, None);
        native_wait(&mut output, || {
            native_status(&harness, id) == OrderStatus::Submitted
        })
        .await;

        let connected = || {
            harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected()
        };

        assert!(connected());
        let (arrival, decide) = peer.hold_next_upgrade();
        peer.disconnect_websocket();
        arrival.await.unwrap();
        wait_until_async(|| async { !connected() }, Duration::from_secs(10)).await;
        drop(discovery);

        let events = tokio::select! {
            () = peer.submissions.written.notified() => {
                panic!("queued submission reached the venue after its connection dropped")
            }
            events = native_wait(&mut output, || {
                native_status(&harness, id) == OrderStatus::Rejected
            }) => events,
        };

        let OrderEventAny::Rejected(rejected) = events.last().unwrap() else {
            panic!("expected Rejected")
        };

        assert_eq!(rejected.reason.as_str(), "Order was not sent");
        assert!(peer.submissions.writes.lock().unwrap().is_empty());
        decide.send(UpgradeDecision::Proceed).unwrap();
        native_wait(&mut output, connected).await;
        assert!(peer.submissions.writes.lock().unwrap().is_empty());
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

// Expiring quota grants hold every later request on the gated limits discovery
async fn native_hold_quota_discovery(peer: &Peer) -> tokio::sync::OwnedSemaphorePermit {
    let transport = KalshiDataClientConfig {
        api_key_id: peer.config.api_key_id.clone(),
        private_key: peer.config.private_key.clone(),
        base_url_http: peer.config.base_url_http.clone(),
        ..Default::default()
    };

    let http = KalshiHttpClient::new_authenticated(&transport).unwrap();
    peer.limits.lock().unwrap()["grants"][0]["expires_ts"] =
        (jiff::Timestamp::now().as_second() + 2).into();
    http.get_account_limits().await.unwrap();
    peer.limits.lock().unwrap()["grants"][0]["expires_ts"] = Value::Null;
    let _ = peer.limits_read.notified().now_or_never();
    let discovery = Arc::clone(&peer.limits_gate).acquire_owned().await.unwrap();
    peer.limits_read.notified().await;
    discovery
}

#[tokio::test]
async fn startup_rejects_conflicting_execution_settlements_before_publication() {
    tokio::time::timeout(Duration::from_secs(12), async {
        let peer = Peer::new(None).await;
        let data_peer = crate::data_peer::Peer::new().await;
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(sender.clone());
        let (_execution, _cache, _output) = client(&peer);
        let ids = ["MARKET-A", "MARKET-B", "MARKET-C"]
            .map(|ticker| parse_instrument_id(ticker).unwrap());
        let mut data = KalshiDataClient::new(
            *KALSHI_CLIENT_ID,
            data_peer.config.clone(),
            ids.to_vec(),
            sender.into(),
        )
        .unwrap();
        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/instruments.json")).unwrap();
        let mut market = fixtures["definitions"]["live"]["market"].clone();
        market["status"] = "finalized".into();
        market["settlement_value_dollars"] = "0.67".into();
        market["settlement_ts"] = "2026-10-17T03:45:01Z".into();
        *data_peer.market.lock().unwrap() = Some(market.clone());

        let subscribe = |data: &mut KalshiDataClient, markets: &[InstrumentId]| {
            for id in markets {
                data.subscribe_instrument_close(SubscribeInstrumentClose::new(
                    *id,
                    Some(*KALSHI_CLIENT_ID),
                    None,
                    UUID4::new(),
                    UnixNanos::from(1),
                    None,
                    None,
                ))
                .unwrap();
            }
        };

        subscribe(&mut data, &ids[1..]);
        data.connect().await.unwrap();
        data.disconnect().await.unwrap();
        data.reset().unwrap();

        let assert_definitions = |events: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>| {
            for id in ids {
                let DataEvent::Data(data @ Data::Instrument(_)) = events.try_recv().unwrap() else {
                    panic!("expected instrument definition");
                };

                assert_eq!(data.instrument_id(), id);
            }

            assert!(events.try_recv().is_err());
        };

        assert_definitions(&mut events);

        // Execution retains both seals, but only MARKET-C has a new close subscription.
        subscribe(&mut data, &ids[2..]);
        let mut conflict = market.clone();
        conflict["settlement_value_dollars"] = "0.33".into();
        *data_peer.market.lock().unwrap() = Some(conflict);
        let error = data.connect().await.unwrap_err();

        assert!(events.try_recv().is_err());
        assert_eq!(
            error.to_string(),
            "failed to load Kalshi markets: MARKET-B.KALSHI (final close contradicts execution settlement), \
             MARKET-C.KALSHI (final close contradicts execution settlement)"
        );
        assert!(data.is_disconnected());

        *data_peer.market.lock().unwrap() = Some(market);
        data.connect().await.unwrap();
        assert_definitions(&mut events);
        data.disconnect().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn native_settlement_block_denies_submissions_and_cancels() {
    tokio::time::timeout(Duration::from_secs(20), async {
        let peer = Peer::with_timeout(None, 10).await;
        peer.submissions.ack_gate.add_permits(1);
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let resting = native_order(&harness, "settled-resting", OrderSide::Buy, false);
        native_submit(&harness, &resting, None);
        native_wait(&mut output, || {
            native_status(&harness, resting.client_order_id()) == OrderStatus::Accepted
        })
        .await;

        let connected = || {
            harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected()
        };

        harness
            .cache()
            .borrow_mut()
            .add_instrument_close(InstrumentClose::new(
                bootstrap_instrument().id,
                Price::from("1.000000"),
                InstrumentCloseType::ContractExpired,
                UnixNanos::from(1),
                UnixNanos::from(1),
            ))
            .unwrap();
        // The connection check observes the cached close and seals the market
        connected();
        // A later fill is unapplied evidence after settlement
        native_fill(&peer, "0.25", false);

        // The first pass to read the fill blocks; the next pass starts after it ends
        for _ in 0..2 {
            peer.cutoff_read.notified().await;
        }

        let order = native_order(&harness, "settled-submit", OrderSide::Buy, false);
        native_submit(&harness, &order, None);

        let events = native_wait(&mut output, || {
            matches!(
                native_status(&harness, order.client_order_id()),
                OrderStatus::Denied | OrderStatus::Rejected
            )
        })
        .await;

        let cached = harness
            .cache()
            .borrow()
            .order(&resting.client_order_id())
            .unwrap()
            .clone();
        native_cancel(&harness, &cached);

        let cancel_denied = loop {
            let event = output.recv().await.unwrap();
            if let ExecutionEvent::Order(OrderEventAny::CancelDenied(denied)) = &event {
                break *denied;
            }

            AsyncRunner::handle_exec_event(event);
        };

        let OrderEventAny::Denied(denied) = events.last().unwrap() else {
            panic!("expected Denied")
        };

        assert!(!connected());
        assert_eq!(
            denied.reason.as_str(),
            "VALIDATION_FAILED: Kalshi submission is blocked by settlement authority"
        );
        assert_eq!(cancel_denied.client_order_id, resting.client_order_id());
        assert_eq!(
            cancel_denied.reason.as_str(),
            "VALIDATION_FAILED: Kalshi change is blocked by settlement authority"
        );
        assert_eq!(peer.submissions.writes.lock().unwrap().len(), 1);
        assert!(peer.changes.writes.lock().unwrap().is_empty());
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[rstest]
#[case::long(OrderSide::Buy, "0.25", "1.1500")]
#[case::short(OrderSide::Sell, "-0.25", "1.1000")]
#[tokio::test]
async fn native_reduce_only_fills_keep_canonical_account_net(
    #[case] opening: OrderSide,
    #[case] net: &str,
    #[case] cash: &str,
    #[values(false, true)] cross_strategy: bool,
) {
    tokio::time::timeout(Duration::from_secs(25), async {
        let peer = Peer::with_timeout(None, 10).await;
        peer.market.lock().unwrap()["open_time"] = "2020-01-01T00:00:00Z".into();
        peer.market.lock().unwrap()["close_time"] = "2100-01-01T00:00:00Z".into();
        let instrument = bootstrap_instrument();
        let (harness, mut client, mut output, _data) =
            bootstrap_consumer(&peer, &instrument, false);
        let position_id = PositionId::from(format!("{}-OWNER-001", instrument.id));
        bootstrap_opening_position(&harness, &instrument, opening, position_id);
        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let mut position = fixtures["positions"]["market_positions"][0].clone();
        position["ticker"] = instrument.id.symbol.as_str().into();
        position["position_fp"] = net.into();
        let snapshot_positions = json!({
            "market_positions":[position],
            "event_positions":[],
            "cursor":"",
        });
        *peer.positions.lock().unwrap() = snapshot_positions;
        client.start().unwrap();
        let queued = connect_consuming_accounts(&mut client, &mut output).await;
        replay_bootstrap(&queued);
        harness.register_client(Box::new(client)).unwrap();

        let side = if opening == OrderSide::Buy {
            OrderSide::Sell
        } else {
            OrderSide::Buy
        };

        let order = native_order_builder(&harness, "canonical-reduction", side)
            .strategy_id(if cross_strategy {
                "OTHER-002".into()
            } else {
                "OWNER-001".into()
            })
            .quantity(Quantity::from("0.25"))
            .time_in_force(TimeInForce::Ioc)
            .reduce_only(true)
            .build();

        native_submit(&harness, &order, None);

        if cross_strategy {
            let events = native_wait(&mut output, || {
                native_status(&harness, order.client_order_id()) == OrderStatus::Denied
            })
            .await;

            assert_eq!(events.len(), 1);

            let OrderEventAny::Denied(denied) = &events[0] else {
                panic!("expected Denied")
            };

            assert_eq!(
                denied.reason.as_str(),
                "VALIDATION_FAILED: Kalshi reduce-only requires a strategy-owned canonical position"
            );
            assert_eq!(peer.submissions.writes.lock().unwrap().len(), 0);
            let canonical = harness
                .cache()
                .borrow()
                .positions_open_refs(
                    None,
                    Some(&instrument.id),
                    None,
                    Some(&harness.account_id()),
                    None,
                )
                .iter()
                .map(|position| position.signed_decimal_qty())
                .sum::<Decimal>();
            assert_eq!(canonical, dec(net));
            assert_eq!(native_balance(&harness).total.as_decimal(), dec("1.0001"));
            assert_eq!(native_balance(&harness).locked.as_decimal(), Decimal::ZERO);
            native_disconnect(&harness).await;
            return;
        }

        peer.submissions.written.notified().await;
        let competing = native_order_builder(&harness, "canonical-competing", opening)
            .strategy_id("OWNER-001".into())
            .quantity(Quantity::from("0.10"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        native_submit(&harness, &competing, None);
        let competing_events = native_wait(&mut output, || {
            native_status(&harness, competing.client_order_id()) == OrderStatus::Denied
        })
        .await;

        let competing_denial = competing_events
            .iter()
            .find_map(|event| {
                if let OrderEventAny::Denied(denied) = event {
                    Some(denied)
                } else {
                    None
                }
            })
            .unwrap();

        assert_eq!(
            competing_denial.reason.as_str(),
            concat!(
                "VALIDATION_FAILED: Kalshi reduce-only requires ",
                "exclusive strategy-instrument order flow",
            )
        );
        assert_eq!(peer.submissions.writes.lock().unwrap().len(), 1);
        let mut source = peer.orders.lock().unwrap()["orders"][0].clone();
        let now = jiff::Timestamp::now().to_string();
        source["status"] = "executed".into();
        source["fill_count_fp"] = "0.25".into();
        source["remaining_count_fp"] = "0.00".into();
        source["last_update_time"] = now.clone().into();
        source["taker_fees_dollars"] = "0.000100".into();
        let mut fill = fixtures["fills"]["fills"][0].clone();
        fill["order_id"] = source["order_id"].clone();
        fill["ticker"] = source["ticker"].clone();
        fill["market_ticker"] = source["ticker"].clone();
        fill["book_side"] = source["book_side"].clone();
        fill["outcome_side"] = source["outcome_side"].clone();
        fill["count_fp"] = "0.25".into();
        fill["yes_price_dollars"] = "0.600000".into();
        fill["no_price_dollars"] = "0.400000".into();
        fill["fee_cost"] = "0.000100".into();
        fill["created_time"] = now.clone().into();
        let mut position = fixtures["positions"]["market_positions"][0].clone();
        position["ticker"] = source["ticker"].clone();
        position["position_fp"] = "0.00".into();
        position["last_updated_ts"] = now.into();
        let snapshot_orders = json!({
            "orders":[source],
            "cursor":"",
        });
        *peer.orders.lock().unwrap() = snapshot_orders;
        let snapshot_fills = json!({
            "fills":[fill],
            "cursor":"",
        });
        *peer.fills.lock().unwrap() = snapshot_fills;
        let snapshot_positions = json!({
            "market_positions":[position],
            "event_positions":[],
            "cursor":"",
        });
        *peer.positions.lock().unwrap() = snapshot_positions;
        peer.balance.lock().unwrap()["balance_dollars"] = cash.into();

        let events = native_wait(&mut output, || {
            native_status(&harness, order.client_order_id()) == OrderStatus::Filled
                && harness
                    .exec_engine()
                    .borrow()
                    .get_client(&harness.client_id())
                    .unwrap()
                    .is_connected()
        })
        .await;

        let canonical = harness
            .cache()
            .borrow()
            .positions_open_refs(
                None,
                Some(&instrument.id),
                None,
                Some(&harness.account_id()),
                None,
            )
            .iter()
            .map(|position| position.signed_decimal_qty())
            .sum::<Decimal>();
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, OrderEventAny::Filled(_)))
                .count(),
            1
        );
        assert_eq!(native_balance(&harness).total.as_decimal(), dec(cash));
        assert_eq!(native_balance(&harness).locked.as_decimal(), Decimal::ZERO);
        assert_eq!(
            canonical,
            Decimal::ZERO,
            "canonical account net differs from flat venue net"
        );
        assert_eq!(peer.submissions.writes.lock().unwrap().len(), 1);
        peer.submissions.ack_gate.add_permits(2);
        *peer.submissions.outcome.lock().unwrap() = "immediate".into();
        let next = native_order_builder(&harness, "canonical-after", opening)
            .strategy_id("OWNER-001".into())
            .quantity(Quantity::from("0.01"))
            .time_in_force(TimeInForce::Ioc)
            .build();
        native_submit(&harness, &next, None);
        native_wait(&mut output, || {
            native_status(&harness, next.client_order_id()) == OrderStatus::Canceled
                && harness
                    .exec_engine()
                    .borrow()
                    .get_client(&harness.client_id())
                    .unwrap()
                    .is_connected()
        })
        .await;

        assert_eq!(peer.submissions.writes.lock().unwrap().len(), 2);
        assert_eq!(native_balance(&harness).total.as_decimal(), dec(cash));
        assert_eq!(native_balance(&harness).locked.as_decimal(), Decimal::ZERO);
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

struct MutationPeer {
    writes: Mutex<Vec<(String, String)>>,
    mode: Mutex<String>,
    written: tokio::sync::Notify,
    ack_gate: Arc<tokio::sync::Semaphore>,
    response_status: Mutex<Option<tokio::sync::oneshot::Sender<u16>>>,
}

impl MutationPeer {
    async fn respond(
        &self,
        mut stream: tokio::net::TcpStream,
        headers: &str,
        orders: &Mutex<Value>,
    ) {
        let target = headers.lines().next().unwrap().to_owned();

        let length = headers
            .lines()
            .find_map(|line| {
                line.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .map(|length| length.trim().parse::<usize>().unwrap())
            })
            .unwrap_or(0);

        let mut bytes = vec![0; length];
        stream.read_exact(&mut bytes).await.unwrap();
        let body = String::from_utf8(bytes).unwrap();
        self.writes
            .lock()
            .unwrap()
            .push((target.clone(), body.clone()));

        let request: Value = if body.is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&body).unwrap()
        };

        let mode = self.mode.lock().unwrap().clone();
        let now;
        let mut ack;
        {
            let mut rows = orders.lock().unwrap();
            let venue_id = target
                .split("/orders/")
                .nth(1)
                .unwrap()
                .split(['/', '?', ' '])
                .next()
                .unwrap();
            let source = rows["orders"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|row| row["order_id"] == venue_id)
                .unwrap();
            now = Self::timestamp(source, &mode);
            ack = json!({"order_id": source["order_id"], "client_order_id": source["client_order_id"], "ts_ms":now.as_millisecond()});
            ack["remaining_count"] = source["remaining_count_fp"].clone();
            ack["reduced_by"] = source["remaining_count_fp"].clone();

            if matches!(
                mode.as_str(),
                "success"
                    | "lost"
                    | "late-reject"
                    | "partial"
                    | "future"
                    | "partial-ahead"
                    | "partial-behind"
            ) {
                if target.contains("/amend?") {
                    let price = request["price"]
                        .as_str()
                        .unwrap()
                        .parse::<Decimal>()
                        .unwrap();
                    source["yes_price_dollars"] = request["price"].clone();
                    source["no_price_dollars"] = (Decimal::ONE - price).to_string().into();
                    let total = request["count"]
                        .as_str()
                        .unwrap()
                        .parse::<Decimal>()
                        .unwrap();
                    let filled = source["fill_count_fp"]
                        .as_str()
                        .unwrap()
                        .parse::<Decimal>()
                        .unwrap();
                    source["remaining_count_fp"] =
                        (total - filled).max(Decimal::ZERO).to_string().into();
                } else if target.contains("/decrease?") {
                    let remaining = source["remaining_count_fp"]
                        .as_str()
                        .unwrap()
                        .parse::<Decimal>()
                        .unwrap();

                    let reduce_by = if mode.starts_with("partial") {
                        dec("0.25")
                    } else {
                        request["reduce_by"]
                            .as_str()
                            .unwrap()
                            .parse::<Decimal>()
                            .unwrap()
                    };

                    source["remaining_count_fp"] = (remaining - reduce_by)
                        .max(Decimal::ZERO)
                        .to_string()
                        .into();

                    if source["remaining_count_fp"]
                        .as_str()
                        .unwrap()
                        .parse::<Decimal>()
                        .unwrap()
                        .is_zero()
                    {
                        source["status"] = "canceled".into();
                    }
                } else {
                    source["remaining_count_fp"] = "0.00".into();
                    source["status"] = "canceled".into();
                }

                source["last_update_time"] = now.to_string().into();
                ack["remaining_count"] = source["remaining_count_fp"].clone();
            }
        }

        self.written.notify_one();

        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();

        let (status, body) = match mode.as_str() {
            "rate-limited" => (429, r#"{"error":{"code":"too_many_requests"}}"#.into()),
            "unknown" | "lost" => (503, fixtures["reject_temporary"].to_string()),
            "not-found" => (404, fixtures["reject_missing_order"].to_string()),
            "reject" | "late-reject" => (400, fixtures["reject_parameters"].to_string()),
            "malformed" => (200, "{".into()),
            "identity" => {
                ack["order_id"] = "other-order".into();
                (200, ack.to_string())
            }
            "future" => {
                ack["ts_ms"] = (now.as_millisecond() + 86_400_000).into();
                (200, ack.to_string())
            }
            "stale" => {
                ack["ts_ms"] = 1.into();
                (200, ack.to_string())
            }
            _ => (200, ack.to_string()),
        };

        let gate = Arc::clone(&self.ack_gate);
        let response_status = self.response_status.lock().unwrap().take();

        tokio::spawn(async move {
            let permit = gate.acquire().await.unwrap();
            permit.forget();
            let response = format!(
                "HTTP/1.1 {status} Response\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );

            if stream.write_all(response.as_bytes()).await.is_ok()
                && let Some(response_status) = response_status
            {
                let _ = response_status.send(status);
            }
        });
    }

    fn timestamp(source: &Value, mode: &str) -> jiff::Timestamp {
        let now = jiff::Timestamp::now();

        match mode {
            "partial-ahead" => {
                jiff::Timestamp::from_millisecond(now.as_millisecond() + 60_000).unwrap()
            }
            "partial-behind" => {
                let previous: jiff::Timestamp = source["last_update_time"]
                    .as_str()
                    .unwrap()
                    .parse()
                    .unwrap();
                jiff::Timestamp::from_millisecond(previous.as_millisecond() + 1).unwrap()
            }
            _ => now,
        }
    }
}

fn native_modify(
    harness: &ExecutionHarness,
    order: &OrderAny,
    quantity: Option<Quantity>,
    price: Option<Price>,
) -> UUID4 {
    let command_id = UUID4::new();

    let cmd = ModifyOrder::new(
        order.trader_id(),
        Some(harness.client_id()),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        order.venue_order_id(),
        quantity,
        price,
        None,
        command_id,
        UnixNanos::default(),
        None,
        None,
        None,
    );

    harness
        .exec_engine()
        .borrow()
        .get_client(&harness.client_id())
        .unwrap()
        .modify_order(cmd)
        .unwrap();
    command_id
}

fn native_cancel(harness: &ExecutionHarness, order: &OrderAny) -> UUID4 {
    let command_id = UUID4::new();

    let cmd = CancelOrder::new(
        order.trader_id(),
        Some(harness.client_id()),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        order.venue_order_id(),
        command_id,
        UnixNanos::default(),
        None,
        None,
        None,
    );

    harness
        .exec_engine()
        .borrow()
        .get_client(&harness.client_id())
        .unwrap()
        .cancel_order(cmd)
        .unwrap();
    command_id
}

#[rstest]
#[tokio::test]
async fn native_unrecovered_order_changes_are_denied_before_dispatch(
    #[values(false, true)] modify: bool,
) {
    tokio::time::timeout(Duration::from_secs(18), async {
        let peer = Peer::with_timeout(None, 10).await;
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let mut order = native_order(&harness, "unrecovered-change", OrderSide::Buy, false);
        let id = order.client_order_id();
        order
            .apply(OrderEventAny::Accepted(OrderAccepted::new(
                order.trader_id(),
                order.strategy_id(),
                order.instrument_id(),
                id,
                VenueOrderId::from("unrecovered-venue"),
                harness.account_id(),
                UUID4::new(),
                UnixNanos::from(1),
                UnixNanos::from(1),
                false,
                None,
            )))
            .unwrap();
        harness
            .cache()
            .borrow_mut()
            .add_order(order.clone(), None, Some(harness.client_id()), false)
            .unwrap();

        if modify {
            native_modify(&harness, &order, None, Some(Price::from("0.500000")));
        } else {
            native_cancel(&harness, &order);
        }

        let events = native_wait(&mut output, || {
            matches!(
                harness.cache().borrow().order(&id).unwrap().last_event(),
                OrderEventAny::CancelDenied(_) | OrderEventAny::ModifyDenied(_)
            )
        })
        .await;

        assert_eq!(
            events.last().unwrap().message().unwrap().as_str(),
            "VALIDATION_FAILED: Kalshi change requires recovered order context"
        );
        assert!(peer.changes.writes.lock().unwrap().is_empty());
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[rstest]
#[tokio::test]
async fn native_closed_order_changes_are_denied_before_dispatch(
    #[values(false, true)] modify: bool,
) {
    tokio::time::timeout(Duration::from_secs(18), async {
        let peer = Peer::with_timeout(None, 10).await;
        peer.submissions.ack_gate.add_permits(1);
        peer.changes.ack_gate.add_permits(1);
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let order = native_order(&harness, "closed-change", OrderSide::Buy, false);
        let id = order.client_order_id();
        native_submit(&harness, &order, None);
        native_wait(&mut output, || {
            native_status(&harness, id) == OrderStatus::Accepted
                && harness
                    .exec_engine()
                    .borrow()
                    .get_client(&harness.client_id())
                    .unwrap()
                    .is_connected()
        })
        .await;

        let accepted = harness.cache().borrow().order(&id).unwrap().clone();
        native_cancel(&harness, &accepted);
        native_wait(&mut output, || {
            native_status(&harness, id) == OrderStatus::Canceled
                && harness
                    .exec_engine()
                    .borrow()
                    .get_client(&harness.client_id())
                    .unwrap()
                    .is_connected()
        })
        .await;

        let closed = harness.cache().borrow().order(&id).unwrap().clone();
        let balance = native_balance(&harness);
        let command_id = if modify {
            native_modify(&harness, &closed, None, Some(Price::from("0.500000")))
        } else {
            native_cancel(&harness, &closed)
        };

        let events = tokio::time::timeout(
            Duration::from_secs(10),
            native_wait(&mut output, || {
                match harness.cache().borrow().order(&id).unwrap().last_event() {
                    OrderEventAny::CancelDenied(event) => event.causation_id == Some(command_id),
                    OrderEventAny::ModifyDenied(event) => event.causation_id == Some(command_id),
                    _ => false,
                }
            }),
        )
        .await
        .expect("closed-order command must emit its denial");

        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert!(matches!(
            (modify, event),
            (true, OrderEventAny::ModifyDenied(_)) | (false, OrderEventAny::CancelDenied(_))
        ));
        assert_eq!(event.trader_id(), closed.trader_id());
        assert_eq!(event.strategy_id(), closed.strategy_id());
        assert_eq!(event.instrument_id(), closed.instrument_id());
        assert_eq!(event.client_order_id(), id);
        assert_eq!(event.venue_order_id(), closed.venue_order_id());
        assert_eq!(event.account_id(), closed.account_id());

        let causation_id = match event {
            OrderEventAny::CancelDenied(event) => event.causation_id,
            OrderEventAny::ModifyDenied(event) => event.causation_id,
            _ => unreachable!(),
        };

        assert_eq!(causation_id, Some(command_id));
        assert_eq!(event.ts_event(), closed.ts_last());
        assert_eq!(
            event.message().unwrap().as_str(),
            "VALIDATION_FAILED: Kalshi order is already closed"
        );
        let cached = harness.cache().borrow().order(&id).unwrap().clone();
        assert_eq!(cached.status(), OrderStatus::Canceled);
        assert_eq!(cached.quantity(), closed.quantity());
        assert_eq!(cached.price(), closed.price());
        assert_eq!(cached.filled_qty(), closed.filled_qty());
        assert_eq!(cached.leaves_qty(), closed.leaves_qty());
        assert_eq!(cached.venue_order_id(), closed.venue_order_id());
        assert!(!cached.has_pending_cancel_command());
        assert!(!cached.has_pending_update_command());
        assert_eq!(native_balance(&harness), balance);
        assert_eq!(peer.submissions.writes.lock().unwrap().len(), 1);
        assert_eq!(peer.changes.writes.lock().unwrap().len(), 1);
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[rstest]
#[case::buy_first([("stop-buy", OrderSide::Buy), ("stop-sell", OrderSide::Sell)])]
#[case::sell_first([("stop-sell", OrderSide::Sell), ("stop-buy", OrderSide::Buy)])]
#[tokio::test]
async fn native_individual_cancels_drain_both_orders_across_readiness_invalidation(
    #[case] submissions: [(&str, OrderSide); 2],
) {
    tokio::time::timeout(Duration::from_secs(25), async {
        let peer = Peer::with_timeout(None, 10).await;
        peer.balance.lock().unwrap()["balance_dollars"] = "3.0001".into();
        peer.submissions.ack_gate.add_permits(2);
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let mut orders = Vec::new();

        let connected = || {
            harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected()
        };

        for (name, side) in submissions {
            let order = native_order(&harness, name, side, false);
            let id = order.client_order_id();
            native_submit(&harness, &order, None);
            native_wait(&mut output, || {
                native_status(&harness, id) == OrderStatus::Accepted && connected()
            })
            .await;

            orders.push(harness.cache().borrow().order(&id).unwrap().clone());
        }

        let recovery = peer.cutoff_read.notified();
        peer.cutoff_gate
            .forget_permits(peer.cutoff_gate.available_permits());
        recovery.await;
        assert!(connected());

        let first_write = peer.changes.written.notified();
        native_cancel(&harness, &orders[0]);
        first_write.await;
        assert!(!connected());

        let second_write = peer.changes.written.notified();
        native_cancel(&harness, &orders[1]);
        second_write.await;

        {
            let writes = peer.changes.writes.lock().unwrap();
            assert_eq!(writes.len(), orders.len());

            for (wire, order) in writes.iter().zip(&orders) {
                assert_change_wire(wire, "cancel", order, 0);
            }
        }

        peer.changes.ack_gate.add_permits(2);
        peer.cutoff_gate
            .add_permits(tokio::sync::Semaphore::MAX_PERMITS);

        let events = native_wait(&mut output, || {
            for order in &orders {
                let cached = harness
                    .cache()
                    .borrow()
                    .order(&order.client_order_id())
                    .unwrap()
                    .clone();
                assert!(
                    !matches!(cached.last_event(), OrderEventAny::CancelDenied(_)),
                    "{cached:?}"
                );
            }

            orders.iter().all(|order| {
                native_status(&harness, order.client_order_id()) == OrderStatus::Canceled
            }) && connected()
        })
        .await;

        assert_eq!(peer.changes.writes.lock().unwrap().len(), 2);
        assert_eq!(events.len(), 2);

        for order in &orders {
            let id = order.client_order_id();
            assert_eq!(
                events
                    .iter()
                    .filter(|event| matches!(event, OrderEventAny::Canceled(event) if event.client_order_id == id))
                    .count(),
                1
            );
            let current = harness.cache().borrow().order(&id).unwrap().clone();
            assert_eq!(current.quantity(), order.quantity());
            assert_eq!(current.filled_qty(), Quantity::from("0.00"));
            assert_eq!(current.price(), order.price());
        }

        assert_eq!(native_balance(&harness).locked.as_decimal(), Decimal::ZERO);
        assert!(
            peer.orders.lock().unwrap()["orders"]
                .as_array()
                .unwrap()
                .iter()
                .all(|order| order["status"] == "canceled")
        );
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[rstest]
#[case::amend(OrderStatus::Accepted, false)]
#[case::cancel(OrderStatus::Canceled, false)]
#[case::cancel_after_fill(OrderStatus::Canceled, true)]
#[tokio::test]
async fn native_changes_dispatch_during_query_recovery(
    #[case] expected: OrderStatus,
    #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
    #[case] partial_fill: bool,
) {
    let cancel = expected == OrderStatus::Canceled;

    tokio::time::timeout(Duration::from_secs(30), async {
        let peer = Peer::with_timeout(None, 10).await;
        peer.submissions.ack_gate.add_permits(1);
        peer.changes.ack_gate.add_permits(1);
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let order = native_order(&harness, "queued-change", side, false);
        let id = order.client_order_id();

        let connected = || {
            harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected()
        };

        native_submit(&harness, &order, None);
        native_wait(&mut output, || {
            native_status(&harness, id) == OrderStatus::Accepted && connected()
        })
        .await;

        let cached = harness.cache().borrow().order(&id).unwrap().clone();

        let query = QueryOrder::new(
            harness.trader_id(),
            Some(harness.client_id()),
            cached.strategy_id(),
            cached.instrument_id(),
            id,
            cached.venue_order_id(),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );

        harness
            .exec_engine()
            .borrow()
            .get_client(&harness.client_id())
            .unwrap()
            .query_order(query)
            .unwrap();
        assert!(!connected());

        let written = peer.changes.written.notified();

        if cancel {
            native_cancel(&harness, &cached);
        } else {
            native_modify(&harness, &cached, None, Some(Price::from("0.500000")));
        }

        if partial_fill {
            native_fill(&peer, "0.25", false);
        }

        // The change reaches the venue before recovery publishes the queried account session
        written.await;
        assert_eq!(peer.changes.writes.lock().unwrap().len(), 1);

        let events = native_wait(&mut output, || {
            let cache = harness.cache().borrow();
            let current = cache.order(&id).unwrap();
            let settled = if cancel {
                current.status() == OrderStatus::Canceled
            } else {
                current.price() == Some(Price::from("0.500000"))
            };

            settled
                && current.filled_qty()
                    == Quantity::from(if partial_fill { "0.25" } else { "0.00" })
        })
        .await;

        native_wait(&mut output, connected).await;

        let changes: Vec<_> = events
            .iter()
            .filter(|event| !matches!(event, OrderEventAny::Filled(_)))
            .collect();
        assert_eq!(changes.len(), 1);
        assert!(
            matches!(changes[0], OrderEventAny::Canceled(_) if cancel)
                || matches!(changes[0], OrderEventAny::Updated(_) if !cancel)
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, OrderEventAny::Filled(_)))
                .count(),
            usize::from(partial_fill)
        );
        assert_eq!(native_status(&harness, id), expected);
        assert_eq!(peer.changes.writes.lock().unwrap().len(), 1);
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[rstest]
#[case::price("price", "1.25", "0.500000", false)]
#[case::increase("increase", "1.50", "0.600000", false)]
#[case::decrease("decrease", "0.50", "0.600000", false)]
#[case::zero("zero", "0.00", "0.600000", true)]
#[case::cancel("cancel", "1.25", "0.600000", true)]
#[tokio::test]
async fn native_change_wire_and_final_state(
    #[case] mode: &str,
    #[case] qty: &str,
    #[case] price: &str,
    #[case] canceled: bool,
    #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
    #[values(0, 7)] subaccount: u32,
) {
    tokio::time::timeout(Duration::from_secs(18), async {
        let peer = Peer::with_scope(None, 10, subaccount).await;
        peer.submissions.ack_gate.add_permits(1);
        peer.changes.ack_gate.add_permits(1);

        let (harness, mut output, _data) = native_consumer(&peer).await;
        let order = native_order(&harness, "native-change", side, false);
        native_submit(&harness, &order, None);
        native_wait(&mut output, || {
            native_status(&harness, order.client_order_id()) == OrderStatus::Accepted
                && harness
                    .exec_engine()
                    .borrow()
                    .get_client(&harness.client_id())
                    .unwrap()
                    .is_connected()
        })
        .await;

        let cached = harness
            .cache()
            .borrow()
            .order(&order.client_order_id())
            .unwrap()
            .clone();

        if mode == "cancel" {
            native_cancel(&harness, &cached);
        } else {
            native_modify(
                &harness,
                &cached,
                if mode == "price" {
                    None
                } else {
                    Some(Quantity::from(qty))
                },
                if mode == "price" {
                    Some(Price::from(price))
                } else {
                    None
                },
            );
        }

        let events = native_wait(&mut output, || {
            let cache = harness.cache().borrow();
            let current = cache.order(&order.client_order_id()).unwrap();
            (if canceled {
                current.status() == OrderStatus::Canceled
            } else {
                current.quantity() == Quantity::from(qty)
                    && current.price() == Some(Price::from(price))
            }) && harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected()
        })
        .await;

        let writes = peer.changes.writes.lock().unwrap().clone();
        assert_eq!(writes.len(), 1);

        assert_change_wire(&writes[0], mode, &cached, subaccount);
        assert_eq!(
            peer.submissions.writes.lock().unwrap()[0]["subaccount"],
            subaccount
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, OrderEventAny::Canceled(_)))
                .count(),
            usize::from(canceled)
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, OrderEventAny::Updated(_)))
                .count(),
            usize::from(!canceled)
        );
        assert!(events.iter().all(|event| !matches!(
            event,
            OrderEventAny::ModifyRejected(_)
                | OrderEventAny::CancelRejected(_)
                | OrderEventAny::Filled(_)
        )));
        let current = harness
            .cache()
            .borrow()
            .order(&order.client_order_id())
            .unwrap()
            .clone();
        assert_eq!(current.filled_qty(), Quantity::from("0.00"));
        assert_eq!(current.venue_order_id(), cached.venue_order_id());
        assert_eq!(current.price(), Some(Price::from(price)));
        assert_eq!(
            current.quantity(),
            if canceled {
                cached.quantity()
            } else {
                Quantity::from(qty)
            }
        );
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

fn assert_change_wire(wire: &(String, String), mode: &str, order: &OrderAny, subaccount: u32) {
    let side = order.order_side();
    if mode == "cancel" {
        let venue_order_id = order.venue_order_id().unwrap();
        assert_eq!(
            *wire,
            (
                format!(
                    "DELETE /portfolio/events/orders/{venue_order_id}?subaccount={subaccount}&exchange_index=3&market_ticker={} HTTP/1.1",
                    order.instrument_id().symbol
                ),
                String::new()
            )
        );
    } else {
        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_requests.json")).unwrap();

        let (path, body) = if mode == "decrease" || mode == "zero" {
            let mut body = fixtures["native_decrease"].clone();
            body["market_ticker"] = order.instrument_id().symbol.as_str().into();
            body["reduce_by"] = if mode == "zero" { "1.25" } else { "0.75" }.into();

            (
                format!(
                    "POST /portfolio/events/orders/native-1/decrease?subaccount={subaccount} HTTP/1.1"
                ),
                body,
            )
        } else {
            let mut body = fixtures["native_amend"].clone();
            body["count"] = if mode == "price" { "1.25" } else { "1.5" }.into();
            body["price"] = if mode == "price" { "0.5000" } else { "0.6000" }.into();
            body["side"] = if side == OrderSide::Buy { "bid" } else { "ask" }.into();
            body["ticker"] = order.instrument_id().symbol.as_str().into();

            (
                format!(
                    "POST /portfolio/events/orders/native-1/amend?subaccount={subaccount} HTTP/1.1"
                ),
                body,
            )
        };

        assert_eq!(*wire, (path, body.to_string()));
    }
}

fn seed_flat_native_position(peer: &Peer) {
    let fixtures: Value =
        serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
    let mut positions = fixtures["positions"].clone();
    positions["market_positions"][0]["ticker"] = bootstrap_instrument().id.symbol.as_str().into();
    positions["market_positions"][0]["position_fp"] = "0.00".into();
    *peer.positions.lock().unwrap() = positions;
}

fn native_fill(peer: &Peer, qty: &str, terminal: bool) -> Decimal {
    let id = peer.orders.lock().unwrap()["orders"][0]["client_order_id"]
        .as_str()
        .unwrap()
        .to_owned();
    native_fill_for_order(peer, &id, qty, terminal)
}

fn native_fill_for_order(peer: &Peer, id: &str, qty: &str, terminal: bool) -> Decimal {
    let fixtures: Value =
        serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
    let quantity = dec(qty);
    let now = jiff::Timestamp::now().to_string();
    let mut source = peer.orders.lock().unwrap()["orders"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["client_order_id"] == id)
        .unwrap()
        .clone();
    let remaining = dec(source["remaining_count_fp"].as_str().unwrap());
    source["fill_count_fp"] = qty.into();
    source["remaining_count_fp"] = (remaining - quantity).max(Decimal::ZERO).to_string().into();
    if terminal {
        source["status"] = "executed".into();
    }

    source["last_update_time"] = now.clone().into();
    source["taker_fees_dollars"] = "0.000100".into();
    let mut fill = fixtures["fills"]["fills"][0].clone();
    fill["order_id"] = source["order_id"].clone();
    fill["ticker"] = source["ticker"].clone();
    fill["market_ticker"] = source["ticker"].clone();
    fill["outcome_side"] = source["outcome_side"].clone();
    fill["book_side"] = source["book_side"].clone();
    fill["count_fp"] = qty.into();
    fill["yes_price_dollars"] = "0.600000".into();
    fill["no_price_dollars"] = "0.400000".into();
    fill["fee_cost"] = "0.000100".into();
    fill["created_time"] = now.clone().into();
    let mut position = fixtures["positions"]["market_positions"][0].clone();
    position["ticker"] = source["ticker"].clone();
    let buy = source["book_side"] == "bid";
    position["position_fp"] = if buy { quantity } else { -quantity }.to_string().into();
    position["last_updated_ts"] = now.into();
    *peer.orders.lock().unwrap()["orders"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|row| row["client_order_id"] == id)
        .unwrap() = source;
    *peer.fills.lock().unwrap() = json!({"fills":[fill],"cursor":""});
    *peer.positions.lock().unwrap() =
        json!({"market_positions":[position],"event_positions":[],"cursor":""});
    let cash = dec("1.0001") - quantity * if buy { dec("0.6") } else { dec("0.4") } - dec("0.0001");
    peer.balance.lock().unwrap()["balance_dollars"] = cash.to_string().into();
    cash
}

#[rstest]
#[case::buy_insufficient(OrderSide::Buy, "0.400000", "1.000100", "0.400000", "0")]
#[case::buy_exact(OrderSide::Buy, "0.400000", "1.105200", "0.400000", "0.105100")]
#[case::sell_insufficient(OrderSide::Sell, "0.800000", "0.600100", "0.200000", "0")]
#[case::sell_exact(OrderSide::Sell, "0.800000", "0.705200", "0.200000", "0.105100")]
#[tokio::test]
async fn native_amendment_reserves_old_fills_and_new_remaining_quantity(
    #[case] side: OrderSide,
    #[case] price: &str,
    #[case] cash: &str,
    #[case] locked: &str,
    #[case] free: &str,
) {
    tokio::time::timeout(Duration::from_secs(18), async {
        let peer = Peer::with_timeout(None, 10).await;
        peer.balance.lock().unwrap()["balance_dollars"] = cash.into();
        peer.submissions.ack_gate.add_permits(1);
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let order = native_order(&harness, "amend-mixed-hold", side, false);
        let id = order.client_order_id();
        native_submit(&harness, &order, None);
        native_wait(&mut output, || {
            native_status(&harness, id) == OrderStatus::Accepted
                && harness
                    .exec_engine()
                    .borrow()
                    .get_client(&harness.client_id())
                    .unwrap()
                    .is_connected()
        })
        .await;

        let cached = harness.cache().borrow().order(&id).unwrap().clone();
        native_modify(
            &harness,
            &cached,
            Some(Quantity::from("2.00")),
            Some(Price::from(price)),
        );

        // Kalshi decides whether the account funds the amendment; local holds only report it
        loop {
            tokio::select! {
                () = peer.changes.written.notified() => break,
                event = output.recv() => {
                    let event = event.unwrap();
                    if let ExecutionEvent::Order(OrderEventAny::ModifyDenied(denied)) = &event {
                        panic!("amendment was denied: {}", denied.reason);
                    }
                    AsyncRunner::handle_exec_event(event);
                }
            }
        }

        native_fill(&peer, "1.00", false);

        let principal = if side == OrderSide::Buy {
            "0.60"
        } else {
            "0.40"
        };

        let remaining_cash = dec(cash) - dec(principal) - dec("0.000100");
        peer.balance.lock().unwrap()["balance_dollars"] = remaining_cash.to_string().into();
        peer.changes.ack_gate.add_permits(1);
        native_wait(&mut output, || {
            harness.cache().borrow().order(&id).unwrap().filled_qty() == Quantity::from("1.00")
                && harness
                    .exec_engine()
                    .borrow()
                    .get_client(&harness.client_id())
                    .unwrap()
                    .is_connected()
        })
        .await;

        let current = harness.cache().borrow().order(&id).unwrap().clone();
        let balance = native_balance(&harness);
        assert_eq!(current.status(), OrderStatus::PartiallyFilled);
        assert_eq!(current.quantity(), Quantity::from("2.00"));
        assert_eq!(current.filled_qty(), Quantity::from("1.00"));
        assert_eq!(current.leaves_qty(), Quantity::from("1.00"));
        assert_eq!(current.price(), Some(Price::from(price)));
        assert_eq!(balance.total.as_decimal(), remaining_cash);
        assert_eq!(balance.locked.as_decimal(), dec(locked));
        assert_eq!(balance.free.as_decimal(), dec(free));
        assert_eq!(peer.changes.writes.lock().unwrap().len(), 1);

        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[rstest]
#[case::before_amend("amend", true, false, (OrderStatus::PartiallyFilled, "0.50", "0.25", "0.500000"))]
#[case::before_decrease("decrease", true, false, (OrderStatus::PartiallyFilled, "0.50", "0.25", "0.600000"))]
#[case::during_amend("amend", false, false, (OrderStatus::PartiallyFilled, "0.50", "0.25", "0.500000"))]
#[case::during_decrease("decrease", false, false, (OrderStatus::PartiallyFilled, "0.50", "0.25", "0.600000"))]
#[case::partial_cancel("cancel", false, false, (OrderStatus::Canceled, "1.25", "1.00", "0.600000"))]
#[case::full_cancel("cancel", false, true, (OrderStatus::Filled, "1.25", "0.00", "0.600000"))]
#[tokio::test]
async fn native_change_accounts_for_fills(
    #[case] operation: &str,
    #[case] before: bool,
    #[case] full: bool,
    #[case] expected: (OrderStatus, &str, &str, &str),
) {
    tokio::time::timeout(Duration::from_secs(20), async {
        let peer = Peer::with_timeout(None, 10).await;
        peer.submissions.ack_gate.add_permits(1);
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let order = native_order(&harness, "native-change-fill", OrderSide::Buy, false);
        native_submit(&harness, &order, None);
        let id = order.client_order_id();
        native_wait(&mut output, || {
            native_status(&harness, id) == OrderStatus::Accepted
                && harness
                    .exec_engine()
                    .borrow()
                    .get_client(&harness.client_id())
                    .unwrap()
                    .is_connected()
        })
        .await;

        let mut events = Vec::new();

        if before {
            native_fill(&peer, "0.25", false);
            events.extend(
                native_wait(&mut output, || {
                    native_status(&harness, id) == OrderStatus::PartiallyFilled
                        && harness
                            .exec_engine()
                            .borrow()
                            .get_client(&harness.client_id())
                            .unwrap()
                            .is_connected()
                })
                .await,
            );
        }

        if full {
            *peer.changes.mode.lock().unwrap() = "unknown".into();
        }

        let cached = harness.cache().borrow().order(&id).unwrap().clone();
        if operation == "cancel" {
            native_cancel(&harness, &cached);
        } else {
            native_modify(
                &harness,
                &cached,
                Some(Quantity::from("0.50")),
                (operation == "amend").then_some(Price::from("0.500000")),
            );
        }

        peer.changes.written.notified().await;

        let filled = if full { "1.25" } else { "0.25" };

        let cash = if before {
            dec("0.850000")
        } else {
            native_fill(&peer, filled, full)
        };

        peer.changes.ack_gate.add_permits(1);
        events.extend(
            native_wait(&mut output, || {
                let cache = harness.cache().borrow();
                let current = cache.order(&id).unwrap();
                current.filled_qty() == Quantity::from(filled)
                    && current.status() == expected.0
                    && current.quantity() == Quantity::from(expected.1)
                    && current.price() == Some(Price::from(expected.3))
                    && harness
                        .exec_engine()
                        .borrow()
                        .get_client(&harness.client_id())
                        .unwrap()
                        .is_connected()
            })
            .await,
        );

        let cached = harness.cache().borrow().order(&id).unwrap().clone();
        let (status, quantity, leaves, price) = expected;
        assert_eq!(cached.status(), status);
        assert_eq!(cached.quantity(), Quantity::from(quantity));
        assert_eq!(cached.filled_qty(), Quantity::from(filled));
        assert_eq!(cached.leaves_qty(), Quantity::from(leaves));
        assert_eq!(cached.price(), Some(Price::from(price)));
        assert_eq!(
            cached.venue_order_id(),
            Some(VenueOrderId::from("native-1"))
        );
        assert_eq!(native_balance(&harness).total.as_decimal(), cash);
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, OrderEventAny::Filled(_)))
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, OrderEventAny::Canceled(_)))
                .count(),
            usize::from(expected.0 == OrderStatus::Canceled)
        );
        assert!(events.iter().all(|event| !matches!(
            event,
            OrderEventAny::ModifyRejected(_) | OrderEventAny::CancelRejected(_)
        )));
        let writes = peer.changes.writes.lock().unwrap().clone();
        assert_eq!(writes.len(), 1);

        if operation == "amend" {
            let body: Value = serde_json::from_str(&writes[0].1).unwrap();
            assert_eq!(body["count"], "0.5");
        }

        if operation == "decrease" {
            let body: Value = serde_json::from_str(&writes[0].1).unwrap();
            assert_eq!(body["reduce_by"], "0.75");
        }

        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[rstest]
#[case("unknown")]
#[case("not-found")]
#[case("malformed")]
#[case("identity")]
#[case("stale")]
#[case("lost")]
#[case("future")]
#[tokio::test]
async fn native_change_ambiguity_reconciles_without_replay(
    #[case] mode: &str,
    #[values(false, true)] cancel: bool,
) {
    tokio::time::timeout(Duration::from_secs(18), async {
        let peer = Peer::with_timeout(None, 1).await;
        peer.submissions.ack_gate.add_permits(1);
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let order = native_order(&harness, "native-change-unknown", OrderSide::Buy, false);
        native_submit(&harness, &order, None);
        let id = order.client_order_id();
        native_wait(&mut output, || {
            native_status(&harness, id) == OrderStatus::Accepted
                && harness
                    .exec_engine()
                    .borrow()
                    .get_client(&harness.client_id())
                    .unwrap()
                    .is_connected()
        })
        .await;

        *peer.changes.mode.lock().unwrap() = mode.into();
        let cached = harness.cache().borrow().order(&id).unwrap().clone();
        if cancel {
            native_cancel(&harness, &cached);
        } else {
            native_modify(&harness, &cached, None, Some(Price::from("0.500000")));
        }

        peer.changes.written.notified().await;
        peer.changes.ack_gate.add_permits(1);
        native_disconnect(&harness).await;
        let mut events = native_dispatch(std::iter::from_fn(|| output.try_recv().ok()));

        if !matches!(mode, "lost" | "future") {
            assert_eq!(native_status(&harness, id), OrderStatus::Accepted);
            assert_eq!(
                harness.cache().borrow().order(&id).unwrap().price(),
                Some(Price::from("0.600000"))
            );
            assert!(events.is_empty());
        }

        let mut evidence = peer.orders.lock().unwrap()["orders"][0].clone();
        if cancel {
            evidence["status"] = "canceled".into();
            evidence["remaining_count_fp"] = "0.00".into();
        } else {
            evidence["yes_price_dollars"] = "0.5000".into();
            evidence["no_price_dollars"] = "0.5000".into();
        }

        evidence["last_update_time"] = jiff::Timestamp::now().to_string().into();
        *peer.orders.lock().unwrap() = json!({"orders":[evidence],"cursor":""});

        events.extend(native_dispatch(
            native_reconnect(&harness, &mut output).await,
        ));

        if !cancel {
            events.extend(
                native_wait(&mut output, || {
                    harness.cache().borrow().order(&id).unwrap().price()
                        == Some(Price::from("0.500000"))
                })
                .await,
            );

            assert!(
                !harness
                    .exec_engine()
                    .borrow()
                    .get_client(&harness.client_id())
                    .unwrap()
                    .is_connected()
            );
            {
                let mut rows = peer.orders.lock().unwrap();
                rows["orders"][0]["status"] = "canceled".into();
                rows["orders"][0]["remaining_count_fp"] = "0.00".into();
                rows["orders"][0]["last_update_time"] = jiff::Timestamp::now().to_string().into();
            }
        }

        events.extend(
            native_wait(&mut output, || {
                native_status(&harness, id) == OrderStatus::Canceled
                    && harness
                        .exec_engine()
                        .borrow()
                        .get_client(&harness.client_id())
                        .unwrap()
                        .is_connected()
            })
            .await,
        );

        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, OrderEventAny::Updated(_)))
                .count(),
            usize::from(!cancel)
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, OrderEventAny::Canceled(_)))
                .count(),
            1
        );
        assert_eq!(events.len(), if cancel { 1 } else { 2 });
        assert_eq!(peer.changes.writes.lock().unwrap().len(), 1);
        assert_eq!(native_status(&harness, id), OrderStatus::Canceled);
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[rstest]
#[case::base("base")]
#[case::before("before")]
#[case::during("during")]
#[case::after("after")]
#[case::full("full")]
#[tokio::test]
async fn native_single_mutation_429_preserves_fills_and_recovers(
    #[values("amend", "decrease", "cancel")] change: &str,
    #[case] schedule: &str,
) {
    tokio::time::timeout(Duration::from_secs(45), async {
        let peer = Peer::with_scope(None, 30, 0).await;
        peer.submissions.ack_gate.add_permits(1);
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let order = native_order(&harness, "native-change", OrderSide::Buy, false);
        let id = order.client_order_id();
        let cached = || harness.cache().borrow().order(&id).unwrap().clone();
        let connected = || {
            harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected()
        };
        native_submit(&harness, &order, None);
        let mut bootstrap = native_wait(&mut output, || {
            native_status(&harness, id) == OrderStatus::Accepted && connected()
        })
        .await;
        let accepted = cached();
        assert_eq!(
            accepted.venue_order_id(),
            Some(VenueOrderId::from("native-1"))
        );
        assert_change_429_balance(&harness, dec("1.0001"), dec("0.75"));

        let cutoff = peer.cutoff_read.notified();
        peer.cutoff_gate
            .forget_permits(peer.cutoff_gate.available_permits());
        native_refresh(&harness);
        cutoff.await;
        bootstrap.extend(native_dispatch(std::iter::from_fn(|| {
            output.try_recv().ok()
        })));
        assert_eq!(
            bootstrap
                .iter()
                .filter(|event| matches!(event, OrderEventAny::Accepted(_)))
                .count(),
            1
        );
        assert_eq!(peer.submissions.writes.lock().unwrap().len(), 1);

        let mode = match (change, schedule) {
            ("amend", "before") => "increase",
            ("amend", _) => "price",
            _ => change,
        };
        *peer.changes.mode.lock().unwrap() = "rate-limited".into();
        let command_id = UUID4::new();
        let started = tokio::time::Instant::now();
        let pending_status = dispatch_pending_change(&harness, &accepted, mode, command_id);
        peer.changes.written.notified().await;
        {
            let writes = peer.changes.writes.lock().unwrap();
            assert_eq!(writes.len(), 1);
            assert_change_wire(&writes[0], mode, &accepted, 0);
        }
        assert_eq!(
            cached().pending_command_ids(Some(pending_status)),
            [command_id]
        );
        assert!(!connected());

        let mut events = Vec::new();

        if matches!(schedule, "before" | "during") {
            stage_change_429_fill(&peer, &accepted, "0.25", false);
            if schedule == "before" {
                complete_change_429_pass(&peer, &mut output, &mut events).await;
                let [OrderEventAny::Filled(fill)] = events.as_slice() else {
                    panic!("expected one fill before the 429, received {events:?}");
                };
                assert_eq!(fill.last_qty, Quantity::from("0.25"));
                let working = cached();
                assert_eq!(
                    working.pending_command_ids(Some(pending_status)),
                    [command_id]
                );
                assert_change_429_terms(&working, &accepted, "1.25", "0.25", "1.00", "0.600000");
                assert_change_429_balance(&harness, dec("0.85"), dec("0.60"));
                assert!(!connected());
            } else {
                peer.balance_gate
                    .forget_permits(peer.balance_gate.available_permits());
                let reads = peer.balance_reads.load(Ordering::SeqCst);
                peer.cutoff_gate.add_permits(1);
                loop {
                    let read = peer.balance_read.notified();
                    if peer.balance_reads.load(Ordering::SeqCst) > reads {
                        break;
                    }
                    read.await;
                }
                assert_eq!(peer.balance_reads.load(Ordering::SeqCst), reads + 1);
                assert_eq!(cached().filled_qty(), Quantity::from("0.00"));
            }
        }

        let expected_ts = if schedule == "before" {
            events[0].ts_event()
        } else {
            accepted.ts_last()
        };
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "429 response gate exceeded the HTTP deadline"
        );
        peer.changes.ack_gate.add_permits(1);
        let rejection = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let event = output.recv().await.unwrap();
                let order_events = native_dispatch(std::iter::once(event));
                if let Some(event) = order_events.into_iter().next() {
                    break event;
                }
            }
        })
        .await
        .expect("missing 429 rejection while recovery was gated");
        assert!(
            matches!(
                (&rejection, change),
                (OrderEventAny::ModifyRejected(_), "amend" | "decrease")
                    | (OrderEventAny::CancelRejected(_), "cancel")
            ),
            "unexpected event at the 429: {rejection:?}"
        );
        assert_change_429_rejection(
            &rejection,
            &accepted,
            harness.account_id(),
            command_id,
            expected_ts,
        );
        events.push(rejection);
        events.extend(native_dispatch(std::iter::from_fn(|| {
            output.try_recv().ok()
        })));
        assert_eq!(events.len(), if schedule == "before" { 2 } else { 1 });
        let refused = cached();
        assert!(refused.pending_command_ids(None).is_empty());
        if schedule == "before" {
            assert_eq!(refused.status(), OrderStatus::PartiallyFilled);
            assert_change_429_terms(&refused, &accepted, "1.25", "0.25", "1.00", "0.600000");
            assert_change_429_balance(&harness, dec("0.85"), dec("0.60"));
        } else {
            assert_eq!(refused.status(), OrderStatus::Accepted);
            assert_change_429_terms(&refused, &accepted, "1.25", "0.00", "1.25", "0.600000");
            assert_change_429_balance(&harness, dec("1.0001"), dec("0.75"));
        }
        assert!(!connected());

        let full = schedule == "full";
        if matches!(schedule, "after" | "full") {
            stage_change_429_fill(&peer, &accepted, if full { "1.25" } else { "0.25" }, full);
        }

        if schedule == "during" {
            let next_cutoff = peer.cutoff_read.notified();
            peer.balance_gate
                .add_permits(tokio::sync::Semaphore::MAX_PERMITS);
            next_cutoff.await;
            drain_change_429_pass(&mut output, &mut events);
        } else {
            complete_change_429_pass(&peer, &mut output, &mut events).await;
        }

        let (status, filled, leaves, cash, lock) = match schedule {
            "base" => (
                OrderStatus::Accepted,
                "0.00",
                "1.25",
                dec("1.0001"),
                dec("0.75"),
            ),
            "full" => (
                OrderStatus::Filled,
                "1.25",
                "0.00",
                dec("0.25"),
                Decimal::ZERO,
            ),
            _ => (
                OrderStatus::PartiallyFilled,
                "0.25",
                "1.00",
                dec("0.85"),
                dec("0.60"),
            ),
        };
        let working = cached();
        assert_eq!(working.status(), status);
        assert_change_429_terms(&working, &accepted, "1.25", filled, leaves, "0.600000");
        assert_change_429_balance(&harness, cash, lock);
        assert_change_429_position(&harness, &accepted, dec(filled));
        assert!(connected());
        let outcomes = events.len();
        assert_eq!(outcomes, if schedule == "base" { 1 } else { 2 });

        if schedule != "base" {
            let fill_index = usize::from(schedule != "before");
            let OrderEventAny::Filled(fill) = &events[fill_index] else {
                panic!("expected the fill at index {fill_index}: {events:?}");
            };
            assert_eq!(fill.client_order_id, id);
            assert_eq!(Some(fill.venue_order_id), accepted.venue_order_id());
            assert_eq!(fill.instrument_id, accepted.instrument_id());
            assert_eq!(fill.account_id, harness.account_id());
            assert_eq!(fill.trade_id, TradeId::from("fill-a"));
            assert_eq!(fill.order_side, OrderSide::Buy);
            assert_eq!(fill.last_qty, Quantity::from(filled));
            assert_eq!(fill.last_px, Price::from("0.600000"));
            assert_eq!(fill.commission.unwrap().as_decimal(), dec("0.0001"));
            assert!(fill.ts_event > accepted.ts_last());
        }
        complete_change_429_pass(&peer, &mut output, &mut events).await;
        assert_eq!(
            events.len(),
            outcomes,
            "the repeated snapshot emitted another order event"
        );
        assert_change_429_balance(&harness, cash, lock);
        assert!(connected());

        if full {
            peer.cutoff_gate.add_permits(100);
        } else {
            *peer.changes.mode.lock().unwrap() = "success".into();
            let current = cached();
            let next_id = match change {
                "amend" => native_modify(&harness, &current, None, Some(Price::from("0.400000"))),
                "decrease" => native_modify(&harness, &current, Some(Quantity::from("0.75")), None),
                "cancel" => native_cancel(&harness, &current),
                _ => unreachable!(),
            };
            assert_ne!(next_id, command_id);
            peer.changes.written.notified().await;
            {
                let writes = peer.changes.writes.lock().unwrap();
                assert_eq!(writes.len(), 2);
                assert_change_429_follow_on_wire(&writes[1], change, &current);
            }
            assert!(!connected());

            peer.changes.ack_gate.add_permits(1);
            peer.cutoff_gate.add_permits(100);
            let (status, quantity, price, leaves) = match change {
                "amend" => (status, "1.25", "0.400000", leaves),
                "decrease" => (
                    status,
                    "0.75",
                    "0.600000",
                    if schedule == "base" { "0.75" } else { "0.50" },
                ),
                "cancel" => (OrderStatus::Canceled, "1.25", "0.600000", leaves),
                _ => unreachable!(),
            };
            let lock = if change == "cancel" {
                Decimal::ZERO
            } else {
                dec(leaves) * dec(price)
            };
            events.extend(
                native_wait(&mut output, || {
                    let current = cached();
                    current.status() == status
                        && current.quantity() == Quantity::from(quantity)
                        && current.price() == Some(Price::from(price))
                        && native_balance(&harness).locked.as_decimal() == lock
                        && connected()
                })
                .await,
            );
            let final_order = cached();
            assert_change_429_terms(&final_order, &accepted, quantity, filled, leaves, price);
            assert_change_429_balance(&harness, cash, lock);
            assert_change_429_position(&harness, &accepted, dec(filled));
        }

        native_disconnect(&harness).await;
        events.extend(native_dispatch(std::iter::from_fn(|| {
            output.try_recv().ok()
        })));
        let additional = &events[outcomes..];
        match (full, change, additional) {
            (true, _, []) => {}
            (false, "amend" | "decrease", [OrderEventAny::Updated(event)]) => {
                assert_eq!(event.client_order_id, id);
                assert_eq!(event.venue_order_id, accepted.venue_order_id());
            }
            (false, "cancel", [OrderEventAny::Canceled(event)]) => {
                assert_eq!(event.client_order_id, id);
                assert_eq!(event.venue_order_id, accepted.venue_order_id());
            }
            _ => panic!("unexpected events after the first recovery: {additional:?}"),
        }
        assert_eq!(
            peer.changes.writes.lock().unwrap().len(),
            if full { 1 } else { 2 }
        );
        assert_eq!(peer.submissions.writes.lock().unwrap().len(), 1);
    })
    .await
    .expect("mutation recovery schedule exceeded its watchdog");
}

fn dispatch_pending_change(
    harness: &ExecutionHarness,
    order: &OrderAny,
    mode: &str,
    command_id: UUID4,
) -> OrderStatus {
    let now = get_atomic_clock_realtime().get_time_ns();
    let (trader, strategy, instrument, id, venue) = (
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        order.venue_order_id(),
    );

    if mode == "cancel" {
        let pending = OrderPendingCancel::new(
            trader,
            strategy,
            instrument,
            id,
            Some(harness.account_id()),
            UUID4::new(),
            now,
            now,
            false,
            venue,
            Some(command_id),
        );
        AsyncRunner::handle_exec_event(ExecutionEvent::Order(OrderEventAny::PendingCancel(
            pending,
        )));
        let command = CancelOrder::new(
            trader,
            Some(harness.client_id()),
            strategy,
            instrument,
            id,
            venue,
            command_id,
            now,
            None,
            None,
            None,
        );
        harness
            .exec_engine()
            .borrow()
            .get_client(&harness.client_id())
            .unwrap()
            .cancel_order(command)
            .unwrap();
        OrderStatus::PendingCancel
    } else {
        let qty = match mode {
            "decrease" => Some(Quantity::from("0.50")),
            "increase" => Some(Quantity::from("1.50")),
            "price" => None,
            _ => unreachable!(),
        };
        let price = (mode == "price").then(|| Price::from("0.500000"));
        let pending = OrderPendingUpdate::new(
            trader,
            strategy,
            instrument,
            id,
            Some(harness.account_id()),
            UUID4::new(),
            now,
            now,
            false,
            venue,
            order.pending_update_quantity(qty),
            Some(command_id),
        );
        AsyncRunner::handle_exec_event(ExecutionEvent::Order(OrderEventAny::PendingUpdate(
            pending,
        )));
        let command = ModifyOrder::new(
            trader,
            Some(harness.client_id()),
            strategy,
            instrument,
            id,
            venue,
            qty,
            price,
            None,
            command_id,
            now,
            None,
            None,
            None,
        );
        harness
            .exec_engine()
            .borrow()
            .get_client(&harness.client_id())
            .unwrap()
            .modify_order(command)
            .unwrap();
        OrderStatus::PendingUpdate
    }
}

async fn complete_change_429_pass(
    peer: &Peer,
    output: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    events: &mut Vec<OrderEventAny>,
) {
    let next_cutoff = peer.cutoff_read.notified();
    peer.cutoff_gate.add_permits(1);
    next_cutoff.await;
    drain_change_429_pass(output, events);
}

fn drain_change_429_pass(
    output: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    events: &mut Vec<OrderEventAny>,
) {
    let mut account = false;
    events.extend(native_dispatch(std::iter::from_fn(|| {
        let event = output.try_recv().ok()?;
        account |= matches!(event, ExecutionEvent::Account(_));
        Some(event)
    })));
    assert!(
        account,
        "the completed recovery pass must publish the account"
    );
}

fn stage_change_429_fill(peer: &Peer, accepted: &OrderAny, quantity: &str, terminal: bool) {
    native_fill(peer, quantity, terminal);
    let mut fills = peer.fills.lock().unwrap();
    let fill = &mut fills["fills"][0];
    let timestamp: jiff::Timestamp = fill["created_time"].as_str().unwrap().parse().unwrap();
    if timestamp.as_nanosecond() <= i128::from(accepted.ts_last().as_u64()) {
        let later = jiff::Timestamp::from_nanosecond(i128::from(accepted.ts_last().as_u64()) + 1)
            .unwrap()
            .to_string();
        fill["created_time"] = later.clone().into();
        peer.orders.lock().unwrap()["orders"][0]["last_update_time"] = later.clone().into();
        peer.positions.lock().unwrap()["market_positions"][0]["last_updated_ts"] = later.into();
    }
}

fn assert_change_429_rejection(
    event: &OrderEventAny,
    accepted: &OrderAny,
    account: AccountId,
    command_id: UUID4,
    timestamp: UnixNanos,
) {
    let event = event.clone().into_boxed();
    assert_eq!(event.trader_id(), accepted.trader_id());
    assert_eq!(event.strategy_id(), accepted.strategy_id());
    assert_eq!(event.instrument_id(), accepted.instrument_id());
    assert_eq!(event.client_order_id(), accepted.client_order_id());
    assert_eq!(event.venue_order_id(), accepted.venue_order_id());
    assert_eq!(event.account_id(), Some(account));
    assert_eq!(event.causation_id(), Some(command_id));
    assert_eq!(event.reason().unwrap().as_str(), "rate limited (HTTP 429)");
    assert!(!event.reconciliation());
    assert_eq!(event.ts_event(), timestamp);
    assert!(event.ts_init() >= timestamp);
}

fn assert_change_429_terms(
    current: &OrderAny,
    original: &OrderAny,
    quantity: &str,
    filled: &str,
    leaves: &str,
    price: &str,
) {
    assert_eq!(current.client_order_id(), original.client_order_id());
    assert_eq!(current.venue_order_id(), original.venue_order_id());
    assert_eq!(current.quantity(), Quantity::from(quantity));
    assert_eq!(current.filled_qty(), Quantity::from(filled));
    assert_eq!(current.leaves_qty(), Quantity::from(leaves));
    assert_eq!(current.price(), Some(Price::from(price)));
}

fn assert_change_429_balance(harness: &ExecutionHarness, cash: Decimal, locked: Decimal) {
    let balance = native_balance(harness);
    assert_eq!(balance.total.as_decimal(), cash);
    assert_eq!(balance.locked.as_decimal(), locked);
    assert_eq!(balance.free.as_decimal(), cash - locked);
}

fn assert_change_429_position(harness: &ExecutionHarness, order: &OrderAny, quantity: Decimal) {
    let cache = harness.cache().borrow();
    let positions = cache.positions_open_refs(
        None,
        Some(&order.instrument_id()),
        None,
        Some(&harness.account_id()),
        None,
    );

    if quantity.is_zero() {
        assert!(positions.is_empty());
    } else {
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].strategy_id, order.strategy_id());
        assert_eq!(positions[0].signed_decimal_qty(), quantity);
    }
}

fn assert_change_429_follow_on_wire(wire: &(String, String), change: &str, order: &OrderAny) {
    if change == "cancel" {
        assert_change_wire(wire, "cancel", order, 0);
        return;
    }
    let fixtures: Value =
        serde_json::from_str(include_str!("../../test_data/rest_requests.json")).unwrap();
    let instrument = order.instrument_id();
    let ticker = instrument.symbol.as_str();
    let venue = order.venue_order_id().unwrap();
    let body = if change == "amend" {
        let mut body = fixtures["native_amend"].clone();
        body["ticker"] = ticker.into();
        body["price"] = "0.4000".into();
        body
    } else {
        let mut body = fixtures["native_decrease"].clone();
        body["market_ticker"] = ticker.into();
        body["reduce_by"] = "0.50".into();
        body
    };
    assert_eq!(
        *wire,
        (
            format!("POST /portfolio/events/orders/{venue}/{change}?subaccount=0 HTTP/1.1"),
            body.to_string()
        )
    );
}

#[rstest]
#[case::venue_reject("reject", "Invalid parameters", true)]
#[case::off_grid(
    "off-grid",
    "VALIDATION_FAILED: Kalshi price is off the market grid",
    false
)]
#[case::unchanged(
    "unchanged",
    "VALIDATION_FAILED: Kalshi amendment does not change order terms",
    false
)]
#[tokio::test]
async fn native_modify_rejection_is_scoped_and_clean(
    #[case] mode: &str,
    #[case] reason: &str,
    #[case] sent: bool,
) {
    tokio::time::timeout(Duration::from_secs(18), async {
        let peer = Peer::with_timeout(None, 10).await;
        peer.submissions.ack_gate.add_permits(1);
        peer.changes.ack_gate.add_permits(1);
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let order = native_order(&harness, "native-change-reject", OrderSide::Buy, false);
        native_submit(&harness, &order, None);
        let id = order.client_order_id();
        native_wait(&mut output, || {
            native_status(&harness, id) == OrderStatus::Accepted
                && harness
                    .exec_engine()
                    .borrow()
                    .get_client(&harness.client_id())
                    .unwrap()
                    .is_connected()
        })
        .await;

        *peer.changes.mode.lock().unwrap() = mode.into();
        let cached = harness.cache().borrow().order(&id).unwrap().clone();

        let command_id = native_modify(
            &harness,
            &cached,
            None,
            Some(Price::from(match mode {
                "off-grid" => "0.500100",
                "unchanged" => "0.600000",
                _ => "0.500000",
            })),
        );

        let event = loop {
            let event = output.recv().await.unwrap();
            if let ExecutionEvent::Order(outcome) = &event
                && matches!(
                    outcome,
                    OrderEventAny::ModifyDenied(_) | OrderEventAny::ModifyRejected(_)
                )
            {
                let outcome = outcome.clone();
                AsyncRunner::handle_exec_event(event);
                break outcome;
            }

            AsyncRunner::handle_exec_event(event);
        };

        assert_eq!(matches!(event, OrderEventAny::ModifyRejected(_)), sent);
        assert_eq!(matches!(event, OrderEventAny::ModifyDenied(_)), !sent);
        let event = event.into_boxed();
        assert_eq!(event.trader_id(), order.trader_id());
        assert_eq!(event.strategy_id(), order.strategy_id());
        assert_eq!(event.instrument_id(), order.instrument_id());
        assert_eq!(event.client_order_id(), id);
        assert_eq!(event.venue_order_id(), cached.venue_order_id());
        assert_eq!(event.account_id(), Some(harness.account_id()));
        assert_eq!(event.causation_id(), Some(command_id));
        assert_eq!(event.reason().unwrap().as_str(), reason);
        assert!(!event.reconciliation());
        assert_eq!(event.ts_event(), cached.ts_last());
        assert!(event.ts_init() >= event.ts_event());
        assert_eq!(native_status(&harness, id), OrderStatus::Accepted);
        assert_eq!(peer.changes.writes.lock().unwrap().len(), usize::from(sent));
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn native_change_rejection_preserves_recovered_terms() {
    tokio::time::timeout(Duration::from_secs(35), async {
        let peer = Peer::with_timeout(None, 10).await;
        peer.submissions.ack_gate.add_permits(1);
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let order = native_order(&harness, "native-change-late", OrderSide::Buy, false);
        let id = order.client_order_id();
        native_submit(&harness, &order, None);
        native_wait(&mut output, || {
            native_status(&harness, id) == OrderStatus::Accepted
                && harness
                    .exec_engine()
                    .borrow()
                    .get_client(&harness.client_id())
                    .unwrap()
                    .is_connected()
        })
        .await;

        *peer.changes.mode.lock().unwrap() = "late-reject".into();
        let cached = harness.cache().borrow().order(&id).unwrap().clone();
        let command_id = native_modify(&harness, &cached, None, Some(Price::from("0.500000")));
        peer.changes.written.notified().await;

        let first = native_wait(&mut output, || {
            harness.cache().borrow().order(&id).unwrap().price() == Some(Price::from("0.500000"))
        })
        .await;

        assert_eq!(first.len(), 1);
        assert!(matches!(first[0], OrderEventAny::Updated(_)));
        assert!(
            !harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected()
        );
        peer.changes.ack_gate.add_permits(1);

        let rejected = loop {
            let event = output.recv().await.unwrap();
            if let ExecutionEvent::Order(OrderEventAny::ModifyRejected(rejected)) = &event {
                let rejected = *rejected;
                AsyncRunner::handle_exec_event(event);
                break rejected;
            }

            AsyncRunner::handle_exec_event(event);
        };

        native_wait(&mut output, || {
            harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected()
        })
        .await;

        assert_eq!(rejected.causation_id, Some(command_id));
        assert_eq!(rejected.reason.as_str(), "Invalid parameters");
        assert_eq!(
            harness.cache().borrow().order(&id).unwrap().price(),
            Some(Price::from("0.500000"))
        );
        *peer.changes.mode.lock().unwrap() = "success".into();
        peer.changes.ack_gate.add_permits(1);
        let current = harness.cache().borrow().order(&id).unwrap().clone();
        native_modify(&harness, &current, None, Some(Price::from("0.400000")));
        let second = native_wait(&mut output, || {
            harness.cache().borrow().order(&id).unwrap().price() == Some(Price::from("0.400000"))
                && harness
                    .exec_engine()
                    .borrow()
                    .get_client(&harness.client_id())
                    .unwrap()
                    .is_connected()
        })
        .await;

        assert_eq!(second.len(), 1);
        assert!(matches!(second[0], OrderEventAny::Updated(_)));
        assert_eq!(peer.changes.writes.lock().unwrap().len(), 2);
        assert_eq!(native_status(&harness, id), OrderStatus::Accepted);
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[rstest]
#[case::busy(false)]
#[case::stale_identity(true)]
#[tokio::test]
async fn native_cancel_local_rejection_preserves_the_inflight_amendment(#[case] stale: bool) {
    tokio::time::timeout(Duration::from_secs(18), async {
        let peer = Peer::with_timeout(None, 10).await;
        peer.submissions.ack_gate.add_permits(1);
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let order = native_order(&harness, "native-change-local", OrderSide::Buy, false);
        native_submit(&harness, &order, None);
        let id = order.client_order_id();
        native_wait(&mut output, || {
            native_status(&harness, id) == OrderStatus::Accepted
                && harness
                    .exec_engine()
                    .borrow()
                    .get_client(&harness.client_id())
                    .unwrap()
                    .is_connected()
        })
        .await;

        let cached = harness.cache().borrow().order(&id).unwrap().clone();

        let command = ModifyOrder::new(
            cached.trader_id(),
            Some(harness.client_id()),
            cached.strategy_id(),
            cached.instrument_id(),
            id,
            cached.venue_order_id(),
            None,
            Some(Price::from("0.500000")),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );

        *peer.changes.mode.lock().unwrap() = "success".into();
        let now = nautilus_core::time::get_atomic_clock_realtime().get_time_ns();

        if !stale {
            let pending = OrderPendingUpdate::new(
                cached.trader_id(),
                cached.strategy_id(),
                cached.instrument_id(),
                id,
                Some(harness.account_id()),
                UUID4::new(),
                now,
                now,
                false,
                cached.venue_order_id(),
                None,
                Some(command.command_id),
            );

            AsyncRunner::handle_exec_event(ExecutionEvent::Order(OrderEventAny::PendingUpdate(
                pending,
            )));
            harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .modify_order(command.clone())
                .unwrap();
            peer.changes.written.notified().await;
            harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .modify_order(command.clone())
                .unwrap();
        }

        let command_id = UUID4::new();

        let pending = OrderPendingCancel::new(
            cached.trader_id(),
            cached.strategy_id(),
            cached.instrument_id(),
            id,
            Some(harness.account_id()),
            UUID4::new(),
            now,
            now,
            false,
            cached.venue_order_id(),
            Some(command_id),
        );

        AsyncRunner::handle_exec_event(ExecutionEvent::Order(OrderEventAny::PendingCancel(
            pending,
        )));

        let cancel = CancelOrder::new(
            cached.trader_id(),
            Some(harness.client_id()),
            cached.strategy_id(),
            cached.instrument_id(),
            id,
            if stale {
                Some("old-leg".into())
            } else {
                cached.venue_order_id()
            },
            command_id,
            UnixNanos::default(),
            None,
            None,
            None,
        );

        harness
            .exec_engine()
            .borrow()
            .get_client(&harness.client_id())
            .unwrap()
            .cancel_order(cancel)
            .unwrap();

        let mut updates = Vec::new();

        let rejected = loop {
            let event = output.recv().await.unwrap();
            if let ExecutionEvent::Order(OrderEventAny::CancelDenied(rejected)) = event {
                break rejected;
            }

            if let ExecutionEvent::Order(OrderEventAny::Updated(updated)) = &event {
                updates.push(OrderEventAny::Updated(*updated));
            }

            AsyncRunner::handle_exec_event(event);
        };

        assert_eq!(rejected.causation_id, Some(command_id));
        assert_eq!(rejected.client_order_id, id);
        assert_eq!(rejected.venue_order_id, cached.venue_order_id());
        assert_eq!(rejected.account_id, Some(harness.account_id()));
        assert_eq!(
            rejected.reason.as_str(),
            if stale {
                "VALIDATION_FAILED: Kalshi change venue identity mismatch"
            } else {
                "VALIDATION_FAILED: Kalshi order change is already in flight"
            }
        );
        AsyncRunner::handle_exec_event(ExecutionEvent::Order(OrderEventAny::CancelDenied(
            rejected,
        )));
        assert_eq!(
            native_status(&harness, id),
            if stale {
                OrderStatus::Accepted
            } else {
                OrderStatus::PendingUpdate
            }
        );

        if stale {
            harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .modify_order(command.clone())
                .unwrap();
            peer.changes.written.notified().await;
            harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .modify_order(command.clone())
                .unwrap();
        }

        let mut source = peer.orders.lock().unwrap()["orders"][0].clone();
        source["yes_price_dollars"] = "0.5000".into();
        source["no_price_dollars"] = "0.5000".into();
        source["last_update_time"] = jiff::Timestamp::now().to_string().into();
        *peer.orders.lock().unwrap() = json!({"orders":[source],"cursor":""});
        peer.changes.ack_gate.add_permits(1);

        let events = native_wait(&mut output, || {
            harness.cache().borrow().order(&id).unwrap().price() == Some(Price::from("0.500000"))
                && harness
                    .exec_engine()
                    .borrow()
                    .get_client(&harness.client_id())
                    .unwrap()
                    .is_connected()
        })
        .await;

        updates.extend(events);
        assert_eq!(updates.len(), 1);
        assert!(matches!(updates[0], OrderEventAny::Updated(_)));
        assert_eq!(peer.changes.writes.lock().unwrap().len(), 1);
        assert_eq!(native_status(&harness, id), OrderStatus::Accepted);
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[rstest]
#[case("partial")]
#[case("partial-ahead")]
#[case("partial-behind")]
#[tokio::test]
async fn native_decrease_partial_result_uses_acknowledged_authoritative_terms(#[case] mode: &str) {
    tokio::time::timeout(Duration::from_secs(18), async {
        let peer = Peer::with_timeout(None, 10).await;
        peer.submissions.ack_gate.add_permits(1);
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let order = native_order(&harness, "native-partial-decrease", OrderSide::Buy, false);
        native_submit(&harness, &order, None);
        let id = order.client_order_id();
        native_wait(&mut output, || {
            native_status(&harness, id) == OrderStatus::Accepted
                && harness
                    .exec_engine()
                    .borrow()
                    .get_client(&harness.client_id())
                    .unwrap()
                    .is_connected()
        })
        .await;

        native_dispatch(native_reconnect(&harness, &mut output).await);
        native_wait(&mut output, || {
            let last = harness
                .cache()
                .borrow()
                .order(&id)
                .unwrap()
                .ts_last()
                .as_u64();
            nautilus_core::time::get_atomic_clock_realtime()
                .get_time_ns()
                .as_u64()
                > last + 2_000_000
        })
        .await;

        *peer.changes.mode.lock().unwrap() = mode.into();
        let cached = harness.cache().borrow().order(&id).unwrap().clone();
        native_modify(&harness, &cached, Some(Quantity::from("0.50")), None);
        peer.changes.written.notified().await;
        peer.changes.ack_gate.add_permits(1);

        let events = native_wait(&mut output, || {
            harness.cache().borrow().order(&id).unwrap().quantity() == Quantity::from("1.00")
                && harness
                    .exec_engine()
                    .borrow()
                    .get_client(&harness.client_id())
                    .unwrap()
                    .is_connected()
        })
        .await;

        assert_eq!(events.len(), 1);

        let OrderEventAny::Updated(updated) = &events[0] else {
            panic!("expected the actual decrease")
        };

        assert_eq!(updated.quantity, Quantity::from("1.00"));
        assert_eq!(updated.price, Some(Price::from("0.600000")));
        assert_eq!(updated.client_order_id, id);
        assert_eq!(updated.venue_order_id, Some(VenueOrderId::from("native-1")));
        assert_eq!(updated.account_id, Some(harness.account_id()));
        assert_eq!(native_status(&harness, id), OrderStatus::Accepted);
        assert_eq!(peer.changes.writes.lock().unwrap().len(), 1);
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[rstest]
#[case::amend(false)]
#[case::batch_cancel(true)]
#[tokio::test]
async fn native_change_dispatches_while_recovery_is_pending(#[case] batch: bool) {
    tokio::time::timeout(Duration::from_secs(35), async {
        let peer = Peer::with_timeout(None, 10).await;
        peer.submissions.ack_gate.add_permits(1);
        if batch {
            peer.batches.ack_gate.add_permits(1);
        } else {
            peer.changes.ack_gate.add_permits(1);
        }

        let (harness, mut output, _data) = native_consumer(&peer).await;
        let order = native_order(&harness, "preparation-recovery", OrderSide::Buy, false);
        let id = order.client_order_id();

        let connected = || {
            harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected()
        };

        native_submit(&harness, &order, None);
        native_wait(&mut output, || {
            native_status(&harness, id) == OrderStatus::Accepted && connected()
        })
        .await;

        native_disconnect(&harness).await;
        native_dispatch(native_reconnect(&harness, &mut output).await);
        let cached = harness.cache().borrow().order(&id).unwrap().clone();
        let started = peer.cutoff_read.notified();
        peer.cutoff_gate
            .forget_permits(peer.cutoff_gate.available_permits());
        let notification =
            serde_json::from_str::<Value>(include_str!("../../test_data/websocket_messages.json"))
                .unwrap()["order_native"]
                .clone();
        *peer.notification.lock().unwrap() = Some(notification);
        peer.notification_ready.notify_one();
        started.await;
        wait_until_async(|| async { !connected() }, Duration::from_secs(5)).await;

        if batch {
            let written = peer.batches.written.notified();
            native_cancel_batch(&harness, std::slice::from_ref(&cached));
            written.await;
            assert_eq!(peer.batches.writes.lock().unwrap().len(), 1);
        } else {
            let written = peer.changes.written.notified();
            native_modify(&harness, &cached, None, Some(Price::from("0.500000")));
            written.await;
            assert_eq!(peer.changes.writes.lock().unwrap().len(), 1);
        }

        peer.cutoff_gate
            .add_permits(tokio::sync::Semaphore::MAX_PERMITS);

        let events = native_wait(&mut output, || {
            let current = harness.cache().borrow().order(&id).unwrap().clone();
            let changed = if batch {
                current.status() == OrderStatus::Canceled
            } else {
                current.price() == Some(Price::from("0.500000"))
            };

            changed && connected()
        })
        .await;

        assert_eq!(events.len(), 1);
        assert!(
            matches!(&events[0], OrderEventAny::Canceled(_) if batch)
                || matches!(&events[0], OrderEventAny::Updated(_) if !batch)
        );
        let current = harness.cache().borrow().order(&id).unwrap().clone();
        assert_eq!(current.quantity(), cached.quantity());
        assert_eq!(current.filled_qty(), cached.filled_qty());
        assert_eq!(current.venue_order_id(), cached.venue_order_id());
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[rstest]
#[case::success(false)]
#[case::venue_rejection(true)]
#[tokio::test]
async fn native_change_completed_commands_do_not_replay(#[case] rejected: bool) {
    tokio::time::timeout(Duration::from_secs(40), async {
        let peer = Peer::with_timeout(None, 10).await;
        peer.submissions.ack_gate.add_permits(1);
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let order = native_order(&harness, "change-replay", OrderSide::Buy, false);
        let id = order.client_order_id();
        native_submit(&harness, &order, None);
        native_wait(&mut output, || {
            native_status(&harness, id) == OrderStatus::Accepted
                && harness
                    .exec_engine()
                    .borrow()
                    .get_client(&harness.client_id())
                    .unwrap()
                    .is_connected()
        })
        .await;

        let cached = harness.cache().borrow().order(&id).unwrap().clone();

        let command = ModifyOrder::new(
            cached.trader_id(),
            Some(harness.client_id()),
            cached.strategy_id(),
            cached.instrument_id(),
            id,
            cached.venue_order_id(),
            None,
            Some(Price::from("0.500000")),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );

        if rejected {
            *peer.changes.mode.lock().unwrap() = "reject".into();
        }

        peer.changes.ack_gate.add_permits(1);
        harness
            .exec_engine()
            .borrow()
            .get_client(&harness.client_id())
            .unwrap()
            .modify_order(command.clone())
            .unwrap();
        peer.changes.written.notified().await;

        if rejected {
            loop {
                let event = output.recv().await.unwrap();
                let done = matches!(
                    &event,
                    ExecutionEvent::Order(OrderEventAny::ModifyRejected(_))
                );
                AsyncRunner::handle_exec_event(event);

                if done {
                    break;
                }
            }
        }

        native_wait(&mut output, || {
            harness.cache().borrow().order(&id).unwrap().price()
                == Some(Price::from(if rejected { "0.600000" } else { "0.500000" }))
                && harness
                    .exec_engine()
                    .borrow()
                    .get_client(&harness.client_id())
                    .unwrap()
                    .is_connected()
        })
        .await;

        native_disconnect(&harness).await;
        native_dispatch(native_reconnect(&harness, &mut output).await);
        *peer.changes.mode.lock().unwrap() = "success".into();
        peer.changes.ack_gate.add_permits(2);
        native_modify(&harness, &cached, None, Some(Price::from("0.400000")));
        native_wait(&mut output, || {
            harness.cache().borrow().order(&id).unwrap().price() == Some(Price::from("0.400000"))
                && harness
                    .exec_engine()
                    .borrow()
                    .get_client(&harness.client_id())
                    .unwrap()
                    .is_connected()
        })
        .await;

        harness
            .exec_engine()
            .borrow()
            .get_client(&harness.client_id())
            .unwrap()
            .modify_order(command)
            .unwrap();
        native_modify(&harness, &cached, None, Some(Price::from("0.300000")));
        let events = native_wait(&mut output, || {
            harness.cache().borrow().order(&id).unwrap().price() == Some(Price::from("0.300000"))
                && harness
                    .exec_engine()
                    .borrow()
                    .get_client(&harness.client_id())
                    .unwrap()
                    .is_connected()
        })
        .await;

        assert_eq!(events.len(), 1);
        assert!(matches!(events[0], OrderEventAny::Updated(_)));
        assert_eq!(peer.changes.writes.lock().unwrap().len(), 3);
        assert_eq!(native_status(&harness, id), OrderStatus::Accepted);
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[tokio::test]
#[allow(
    clippy::await_holding_refcell_ref,
    reason = "connect consumes accounts and queues order events until the client borrow ends"
)]
async fn native_connect_preserves_an_active_mutation() {
    tokio::time::timeout(Duration::from_secs(18), async {
        let peer = Peer::with_timeout(None, 10).await;
        peer.submissions.ack_gate.add_permits(1);
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let order = native_order(&harness, "connect-mutation", OrderSide::Buy, false);
        let id = order.client_order_id();
        native_submit(&harness, &order, None);
        native_wait(&mut output, || {
            native_status(&harness, id) == OrderStatus::Accepted
                && harness
                    .exec_engine()
                    .borrow()
                    .get_client(&harness.client_id())
                    .unwrap()
                    .is_connected()
        })
        .await;

        let subscriptions = peer.subscriptions.lock().unwrap().clone();
        let cached = harness.cache().borrow().order(&id).unwrap().clone();
        native_modify(&harness, &cached, None, Some(Price::from("0.500000")));
        peer.changes.written.notified().await;
        assert!(
            !harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected()
        );

        let queued = {
            let mut engine = harness.exec_engine().borrow_mut();
            let client = engine.get_client_adapter_mut(&harness.client_id()).unwrap();
            connect_consuming_accounts(client.as_mut(), &mut output).await
        };

        native_dispatch(queued);
        assert_eq!(*peer.subscriptions.lock().unwrap(), subscriptions);

        peer.changes.ack_gate.add_permits(1);
        native_wait(&mut output, || {
            harness.cache().borrow().order(&id).unwrap().price() == Some(Price::from("0.500000"))
                && harness
                    .exec_engine()
                    .borrow()
                    .get_client(&harness.client_id())
                    .unwrap()
                    .is_connected()
        })
        .await;

        assert_eq!(peer.changes.writes.lock().unwrap().len(), 1);
        assert_eq!(native_status(&harness, id), OrderStatus::Accepted);
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[rstest]
#[case::mapped("mapped", false)]
#[case::unknown_status("status", false)]
#[case::unknown_type("type", false)]
#[case::unknown_both("both", false)]
#[case::unknown_canceled_status("status", true)]
#[tokio::test]
async fn native_unknown_cancel_publishes_fills_before_resolution(
    #[case] classification: &str,
    #[case] zero_leaves: bool,
    #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
) {
    tokio::time::timeout(Duration::from_secs(30), async {
        let peer = Peer::with_timeout(None, 10).await;
        peer.submissions.ack_gate.add_permits(1);
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let order = native_order(&harness, "unknown-cancel-fill", side, false);
        let id = order.client_order_id();
        native_submit(&harness, &order, None);
        native_wait(&mut output, || {
            native_status(&harness, id) == OrderStatus::Accepted
                && harness
                    .exec_engine()
                    .borrow()
                    .get_client(&harness.client_id())
                    .unwrap()
                    .is_connected()
        })
        .await;

        *peer.changes.mode.lock().unwrap() = "unknown".into();
        let cached = harness.cache().borrow().order(&id).unwrap().clone();
        native_cancel(&harness, &cached);
        peer.changes.written.notified().await;
        peer.changes.ack_gate.add_permits(1);
        native_disconnect(&harness).await;
        native_dispatch(native_reconnect(&harness, &mut output).await);
        assert!(
            !harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected()
        );
        let cash = native_fill(&peer, "1.00", false);

        {
            let mut rows = peer.orders.lock().unwrap();
            let source = &mut rows["orders"][0];
            if matches!(classification, "status" | "both") {
                source["status"] = "new_status".into();
            }

            if matches!(classification, "type" | "both") {
                source["type"] = "new_type".into();
            }

            if zero_leaves {
                source["remaining_count_fp"] = "0.00".into();
            }
        }

        let events = native_wait(&mut output, || {
            harness.cache().borrow().order(&id).unwrap().filled_qty() == Quantity::from("1.00")
                && native_balance(&harness).total.as_decimal() == cash
        })
        .await;

        let current = harness.cache().borrow().order(&id).unwrap().clone();
        assert_eq!(current.status(), OrderStatus::PartiallyFilled);
        assert_eq!(current.quantity(), Quantity::from("1.25"));
        assert_eq!(current.leaves_qty(), Quantity::from("0.25"));
        assert_eq!(current.price(), Some(Price::from("0.600000")));
        let balance = native_balance(&harness);
        assert_eq!(
            balance.total.as_decimal(),
            dec(if side == OrderSide::Buy {
                "0.400000"
            } else {
                "0.600000"
            })
        );
        assert_eq!(
            balance.locked.as_decimal(),
            dec(if side == OrderSide::Buy {
                "0.150000"
            } else {
                "0.100000"
            })
        );
        assert_eq!(
            balance.free.as_decimal(),
            dec(if side == OrderSide::Buy {
                "0.250000"
            } else {
                "0.500000"
            })
        );
        assert_eq!(events.len(), 1);

        let OrderEventAny::Filled(fill) = &events[0] else {
            panic!("expected owned fill");
        };

        assert_eq!(fill.trader_id, cached.trader_id());
        assert_eq!(fill.strategy_id, cached.strategy_id());
        assert_eq!(fill.instrument_id, order.instrument_id());
        assert_eq!(fill.client_order_id, id);
        assert_eq!(Some(fill.venue_order_id), cached.venue_order_id());
        assert_eq!(fill.account_id, harness.account_id());
        assert_eq!(
            fill.trade_id,
            TradeId::from(
                peer.fills.lock().unwrap()["fills"][0]["fill_id"]
                    .as_str()
                    .unwrap()
            )
        );
        assert_eq!(fill.order_type, OrderType::Limit);
        assert_eq!(fill.order_side, side);
        assert_eq!(fill.last_qty, Quantity::from("1.00"));
        assert_eq!(fill.last_px, Price::from("0.600000"));
        assert_eq!(fill.currency, Currency::USD());
        assert_eq!(
            fill.commission,
            Some(Money::from_decimal_exact(dec("0.000100"), Currency::USD()).unwrap())
        );
        assert_eq!(fill.liquidity_side, LiquiditySide::Taker);
        assert_eq!(fill.position_id, None);
        assert!(!fill.reconciliation);
        assert!(
            !harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected()
        );
        let reads = peer.balance_reads.load(Ordering::SeqCst);
        let replay = native_wait(&mut output, || {
            peer.balance_reads.load(Ordering::SeqCst) >= reads + 3
        })
        .await;

        assert!(replay.is_empty());
        assert_eq!(native_balance(&harness), balance);
        assert_eq!(
            harness
                .cache()
                .borrow()
                .positions_open_refs(
                    None,
                    Some(&order.instrument_id()),
                    None,
                    Some(&harness.account_id()),
                    None
                )
                .iter()
                .map(|p| p.signed_decimal_qty())
                .sum::<Decimal>(),
            dec(if side == OrderSide::Buy {
                "1.00"
            } else {
                "-1.00"
            })
        );
        {
            let mut rows = peer.orders.lock().unwrap();
            rows["orders"][0]["type"] = "limit".into();
            rows["orders"][0]["status"] = "canceled".into();
            rows["orders"][0]["remaining_count_fp"] = "0.00".into();
            rows["orders"][0]["last_update_time"] = jiff::Timestamp::now().to_string().into();
        }

        let terminal = native_wait(&mut output, || {
            native_status(&harness, id) == OrderStatus::Canceled
                && harness
                    .exec_engine()
                    .borrow()
                    .get_client(&harness.client_id())
                    .unwrap()
                    .is_connected()
        })
        .await;

        assert_eq!(terminal.len(), 1);
        assert!(matches!(terminal[0], OrderEventAny::Canceled(_)));
        assert_eq!(native_balance(&harness).total.as_decimal(), cash);
        assert_eq!(native_balance(&harness).locked.as_decimal(), Decimal::ZERO);
        assert_eq!(peer.changes.writes.lock().unwrap().len(), 1);
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn native_cancel_not_found_recovers_first_fill_with_another_order_resting() {
    tokio::time::timeout(Duration::from_secs(25), async {
        let peer = Peer::with_timeout(None, 10).await;
        peer.submissions.ack_gate.add_permits(2);
        let (harness, mut output, _data) = native_consumer(&peer).await;

        let connected = || {
            harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected()
        };

        let order = native_order_builder(&harness, "cancel-not-found", OrderSide::Buy)
            .quantity(Quantity::from("0.10"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        let resting = native_order_builder(&harness, "still-resting", OrderSide::Buy)
            .quantity(Quantity::from("0.20"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        let id = order.client_order_id();
        let resting_id = resting.client_order_id();
        let venue_id = VenueOrderId::from("native-1");
        let resting_venue_id = VenueOrderId::from("native-2");

        for order in [&order, &resting] {
            let id = order.client_order_id();
            native_submit(&harness, order, None);
            native_wait(&mut output, || {
                native_status(&harness, id) == OrderStatus::Accepted && connected()
            })
            .await;
        }

        // Hold a refresh after its first balance read while the cancel is dispatched
        let started = peer.cutoff_read.notified();
        peer.cutoff_gate
            .forget_permits(peer.cutoff_gate.available_permits());
        native_refresh(&harness);
        started.await;
        assert!(native_dispatch(std::iter::from_fn(|| output.try_recv().ok())).is_empty());
        let held = native_balance(&harness);
        assert_eq!(held.locked.as_decimal(), dec("0.18"));

        // With no prior position row, REST must supply opening authority for the first fill
        native_fill_for_order(&peer, id.as_str(), "0.10", true);
        *peer.changes.mode.lock().unwrap() = "not-found".into();
        let (response_sent, response_status) = tokio::sync::oneshot::channel();
        *peer.changes.response_status.lock().unwrap() = Some(response_sent);
        let cached = harness.cache().borrow().order(&id).unwrap().clone();
        native_cancel(&harness, &cached);
        peer.changes.written.notified().await;
        assert_change_wire(
            &peer.changes.writes.lock().unwrap()[0],
            "cancel",
            &cached,
            0,
        );
        assert!(!connected());
        peer.changes.ack_gate.add_permits(1);
        assert_eq!(response_status.await.unwrap(), 404);

        // The dispatched cancel does not discard the held pass that collected the fill
        let replay = peer.cutoff_read.notified();
        peer.cutoff_gate.add_permits(1);
        replay.await;
        let events = native_dispatch(std::iter::from_fn(|| output.try_recv().ok()));

        let [OrderEventAny::Filled(fill)] = events.as_slice() else {
            panic!("expected one owned fill, received {events:?}");
        };

        assert_eq!(fill.trader_id, order.trader_id());
        assert_eq!(fill.strategy_id, order.strategy_id());
        assert_eq!(fill.instrument_id, order.instrument_id());
        assert_eq!(fill.client_order_id, id);
        assert_eq!(fill.venue_order_id, venue_id);
        assert_eq!(fill.account_id, harness.account_id());
        assert_eq!(fill.trade_id, TradeId::from("fill-a"));
        assert_eq!(fill.order_type, OrderType::Limit);
        assert_eq!(fill.order_side, OrderSide::Buy);
        assert_eq!(fill.last_qty, Quantity::from("0.10"));
        assert_eq!(fill.last_px, Price::from("0.600000"));
        assert_eq!(fill.currency, Currency::USD());
        assert_eq!(
            fill.commission,
            Some(Money::from_decimal_exact(dec("0.0001"), Currency::USD()).unwrap())
        );
        assert_eq!(fill.liquidity_side, LiquiditySide::Taker);
        assert_eq!(fill.position_id, None);
        assert!(!fill.reconciliation);
        assert!(connected());
        let balance = native_balance(&harness);
        assert_eq!(balance.total.as_decimal(), dec("0.9400"));
        assert_eq!(balance.locked.as_decimal(), dec("0.12"));
        assert_eq!(balance.free.as_decimal(), dec("0.82"));

        {
            let cache = harness.cache().borrow();
            let filled = cache.order(&id).unwrap();
            assert_eq!(filled.status(), OrderStatus::Filled);
            assert_eq!(filled.filled_qty(), Quantity::from("0.10"));
            assert_eq!(filled.leaves_qty(), Quantity::from("0.00"));
            assert_eq!(filled.venue_order_id(), Some(venue_id));
            let resting = cache.order(&resting_id).unwrap();
            assert_eq!(resting.status(), OrderStatus::Accepted);
            assert_eq!(resting.leaves_qty(), Quantity::from("0.20"));
            assert_eq!(resting.venue_order_id(), Some(resting_venue_id));
            let positions = cache.positions_open_refs(
                None,
                Some(&order.instrument_id()),
                None,
                Some(&harness.account_id()),
                None,
            );
            assert_eq!(positions.len(), 1);
            assert_eq!(positions[0].strategy_id, order.strategy_id());
            assert_eq!(positions[0].signed_decimal_qty(), dec("0.10"));
        }

        // The position and account events fence the replay of the same REST snapshot
        peer.cutoff_gate.add_permits(1);
        let position = output.recv().await.unwrap();
        assert!(
            matches!(
                &position,
                ExecutionEvent::Report(ExecutionReport::Position(_))
            ),
            "{position:?}"
        );
        AsyncRunner::handle_exec_event(position);
        let account = output.recv().await.unwrap();
        assert!(
            matches!(&account, ExecutionEvent::Account(_)),
            "{account:?}"
        );
        AsyncRunner::handle_exec_event(account);
        assert!(connected());
        assert_eq!(native_balance(&harness), balance);
        native_disconnect(&harness).await;
        assert!(output.is_empty());
        assert_eq!(peer.changes.writes.lock().unwrap().len(), 1);
    })
    .await
    .unwrap();
}

#[rstest]
#[case::submit("submit")]
#[case::amend("amend")]
#[case::decrease("decrease")]
#[case::cancel("cancel")]
#[tokio::test]
async fn single_write_rechecks_connection_after_admitted_discovery(#[case] operation: &str) {
    tokio::time::timeout(Duration::from_secs(45), async {
        let peer = Peer::with_timeout(None, 15).await;
        peer.balance.lock().unwrap()["balance_dollars"] = "3.0001".into();
        peer.limits.lock().unwrap()["read"]["refill_rate"] = 10000.into();
        peer.limits.lock().unwrap()["read"]["bucket_capacity"] = 20000.into();
        peer.costs.lock().unwrap()["default_cost"] = 23.into();
        peer.limits.lock().unwrap()["write"]["refill_rate"] = 1.into();
        peer.limits.lock().unwrap()["write"]["bucket_capacity"] = 23.into();
        peer.submissions.ack_gate.add_permits(2);
        peer.changes.ack_gate.add_permits(1);
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let order = native_order(&harness, "dispatch-original", OrderSide::Buy, false);
        native_submit(&harness, &order, None);
        native_wait(&mut output, || {
            native_status(&harness, order.client_order_id()) == OrderStatus::Accepted
                && harness.exec_engine().borrow().get_client(&harness.client_id()).unwrap().is_connected()
        }).await;

        let cached = harness.cache().borrow().order(&order.client_order_id()).unwrap().clone();
        let _ = peer.submissions.written.notified().now_or_never();

        let transport = KalshiDataClientConfig {
            api_key_id: peer.config.api_key_id.clone(),
            private_key: peer.config.private_key.clone(),
            base_url_http: peer.config.base_url_http.clone(),
            http_timeout_secs: 15,
            ..Default::default()
        };

        let http = KalshiHttpClient::new_authenticated(&transport).unwrap();
        peer.limits.lock().unwrap()["grants"][0]["expires_ts"] =
            (jiff::Timestamp::now().as_second() + 3).into();
        http.get_account_limits().await.unwrap();
        peer.limits.lock().unwrap()["grants"][0]["expires_ts"] = Value::Null;
        let _ = peer.limits_read.notified().now_or_never();
        let discovery = Arc::clone(&peer.limits_gate).acquire_owned().await.unwrap();
        let probe = native_order(&harness, "dispatch-probe", OrderSide::Buy, false);
        let mut command_id = None;

        if operation == "submit" {
            native_submit(&harness, &probe, None);
        } else if operation == "amend" {
            command_id = Some(native_modify(&harness, &cached, None, Some(Price::from("0.500000"))));
        }

        if operation == "decrease" {
            command_id = Some(native_modify(&harness, &cached, Some(Quantity::from("1.00")), None));
        } else if operation == "cancel" {
            command_id = Some(native_cancel(&harness, &cached));
        }

        if operation == "submit" {
            native_wait(&mut output, || native_status(&harness, probe.client_order_id()) == OrderStatus::Submitted).await;
        } else {
            wait_until_async(|| async {
                !harness.exec_engine().borrow().get_client(&harness.client_id()).unwrap().is_connected()
            }, Duration::from_secs(10)).await;
        }

        peer.limits_read.notified().await;
        assert_eq!(peer.submissions.writes.lock().unwrap().len(), 1);
        assert_eq!(peer.changes.writes.lock().unwrap().len(), 0);
        let subscriptions = peer.subscriptions.lock().unwrap().len();
        let (arrival, decide) = peer.hold_next_upgrade();
        peer.disconnect_websocket();
        arrival.await.unwrap();
        {
            let mut engine = harness.exec_engine().borrow_mut();
            let client = engine.get_client_adapter_mut(&harness.client_id()).unwrap();
            client.stop().unwrap();
        }
        assert_eq!(peer.subscriptions.lock().unwrap().len(), subscriptions);
        decide.send(UpgradeDecision::Discard).unwrap();

        drop(discovery);
        let mut recovery = native_reconnect(&harness, &mut output).await.into_iter();
        assert_eq!(peer.subscriptions.lock().unwrap().len(), subscriptions + 3);

        let outcome = loop {
            let event = if let Some(event) = recovery.next() {
                event
            } else {
                tokio::select! {
                    () = peer.submissions.written.notified() => panic!("Invalidated submission reached the venue"),
                    () = peer.changes.written.notified() => panic!("Invalidated change reached the venue"),
                    event = output.recv() => event.unwrap(),
                }
            };

            let outcome = match &event {
                ExecutionEvent::Order(event) => match event {
                    OrderEventAny::Rejected(_) if operation == "submit" => Some(event.clone()),
                    OrderEventAny::ModifyDenied(_) if matches!(operation, "amend" | "decrease") => Some(event.clone()),
                    OrderEventAny::CancelDenied(_) if operation == "cancel" => Some(event.clone()),
                    _ => None,
                },
                _ => None,
            };

            AsyncRunner::handle_exec_event(event);

            if let Some(outcome) = outcome { break outcome; }
        };

        assert_eq!(outcome.client_order_id(), if operation == "submit" { probe.client_order_id() } else { cached.client_order_id() });

        let outcome = outcome.into_boxed();
        assert_eq!(outcome.reason().unwrap().as_str(), if operation == "submit" { "Order was not sent" } else { "VALIDATION_FAILED: Order was not sent" });

        if let Some(command_id) = command_id {
            assert_eq!(outcome.causation_id(), Some(command_id));
        }

        assert_eq!(peer.submissions.writes.lock().unwrap().len(), 1);
        assert_eq!(peer.changes.writes.lock().unwrap().len(), 0);
        native_disconnect(&harness).await;
    }).await.unwrap();
}

struct BatchPeer {
    writes: Mutex<Vec<(String, Value)>>,
    mode: Mutex<String>,
    written: tokio::sync::Notify,
    ack_gate: Arc<tokio::sync::Semaphore>,
    body_gate: Arc<tokio::sync::Semaphore>,
}

impl BatchPeer {
    async fn respond(
        &self,
        mut stream: tokio::net::TcpStream,
        headers: &str,
        fixtures: &Value,
        orders: &Mutex<Value>,
        subaccount: u32,
    ) {
        let target = headers.lines().next().unwrap().to_owned();

        let length = headers
            .lines()
            .find_map(|line| {
                line.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .map(|value| value.trim().parse::<usize>().unwrap())
            })
            .unwrap();

        let mut body = vec![0; length];
        stream.read_exact(&mut body).await.unwrap();
        let request: Value = serde_json::from_slice(&body).unwrap();

        let sequence = {
            let mut writes = self.writes.lock().unwrap();
            writes.push((target.clone(), request.clone()));
            writes.len()
        };

        let mode = self.mode.lock().unwrap().clone();
        let mut results = Vec::new();

        for (index, child) in request["orders"].as_array().unwrap().iter().enumerate() {
            assert_eq!(child["exchange_index"], 3);
            assert_eq!(child["subaccount"], subaccount);

            let result = if target.starts_with("POST ") {
                Self::create(child, fixtures, orders, &mode, sequence, index)
            } else {
                assert!(target.starts_with("DELETE "));
                Self::cancel(child, orders, &mode, index)
            };

            results.push(result);
        }

        match mode.as_str() {
            "reordered" => results.reverse(),
            "missing" => {
                results.pop();
            }
            "duplicate" => {
                results[1] = results[0].clone();
            }
            "venue-duplicate" => {
                results[0]["order_id"] = results[1]["order_id"].clone();
            }
            _ => {}
        }

        let (status, body) = if mode == "whole-reject" {
            (400, fixtures["reject_batch"].to_string())
        } else if mode == "rate-limited-delayed" {
            (429, "{}".to_string())
        } else if matches!(mode.as_str(), "lost" | "unknown" | "partial-unknown") {
            (503, fixtures["error"].to_string())
        } else {
            (200, json!({"orders":results}).to_string())
        };

        self.written.notify_one();
        let gate = Arc::clone(&self.ack_gate);
        let body_gate = Arc::clone(&self.body_gate);
        let delayed = mode == "rate-limited-delayed";

        tokio::spawn(async move {
            let permit = gate.acquire().await.unwrap();
            permit.forget();
            let headers = format!(
                "HTTP/1.1 {status} Response\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );

            if delayed {
                // Send the 429 headers, then hold the body back until the test
                // releases it: both rejections must come from the headers alone.
                let _ = stream.write_all(headers.as_bytes()).await;
                let _body_permit = body_gate.acquire().await.unwrap();
                let _ = stream.write_all(body.as_bytes()).await;
                return;
            }

            let response = headers + &body;
            let _ = stream.write_all(response.as_bytes()).await;
        });
    }

    fn create(
        child: &Value,
        fixtures: &Value,
        orders: &Mutex<Value>,
        mode: &str,
        sequence: usize,
        index: usize,
    ) -> Value {
        if matches!(
            mode,
            "permission_denied" | "duplicate_client_order_id" | "not_found" | "error-identity"
        ) {
            let code = if mode == "error-identity" {
                "post_only_cross"
            } else {
                mode
            };

            let mut result =
                json!({"client_order_id":child["client_order_id"], "error":{"code":code}});

            if mode == "error-identity" {
                result["order_id"] = "unconfirmed-order".into();
            }

            return result;
        }

        if index == 1 {
            match mode {
                "reject" => {
                    return json!({"client_order_id":child["client_order_id"],"error":{"code":"post_only_cross","message":"Would cross"}});
                }
                "reject-details" => {
                    return json!({"client_order_id":child["client_order_id"],"error":fixtures["reject_post_only"],"ts_ms":null});
                }
                "reject-invalid" => {
                    let mut error = fixtures["reject_post_only"].clone();
                    error["details"] = "invalid quantity".into();
                    return json!({"client_order_id":child["client_order_id"],"error":error,"ts_ms":null});
                }
                _ => {}
            }
        }

        SubmissionPeer::create(
            child,
            fixtures,
            orders,
            if matches!(mode, "unknown" | "whole-reject" | "rate-limited-delayed")
                || mode == "partial-unknown" && index > 0
            {
                "unknown"
            } else {
                "resting"
            },
            &format!("batch-{sequence}-{index}"),
        )
    }

    fn cancel(child: &Value, orders: &Mutex<Value>, mode: &str, index: usize) -> Value {
        let mut rows = orders.lock().unwrap();
        let source = rows["orders"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|row| row["order_id"] == child["order_id"])
            .unwrap();
        let now = MutationPeer::timestamp(source, "success");
        let mut result = json!({"order_id":child["order_id"],"client_order_id":source["client_order_id"],"reduced_by":source["remaining_count_fp"],"ts_ms":now.as_millisecond()});

        if matches!(
            mode,
            "permission_denied" | "duplicate_client_order_id" | "not_found"
        ) {
            return json!({"order_id":child["order_id"], "client_order_id":null, "ts_ms":null, "reduced_by":"0.00", "error":{"code":mode}});
        }

        if matches!(mode, "reject" | "reject-null") && index == 1 {
            if mode == "reject-null" {
                result["client_order_id"] = Value::Null;
            }

            result["reduced_by"] = "0.00".into();
            result.as_object_mut().unwrap().remove("ts_ms");
            result["error"] =
                serde_json::from_str::<Value>(include_str!("../../test_data/rest_responses.json"))
                    .unwrap()["reject_cancel"]
                    .clone();
        } else if !matches!(mode, "unknown" | "whole-reject")
            && (mode != "partial-unknown" || index == 0)
        {
            source["remaining_count_fp"] = "0.00".into();
            source["status"] = "canceled".into();
            source["last_update_time"] = now.to_string().into();
        }

        result
    }
}

fn native_list(harness: &ExecutionHarness, orders: &[OrderAny]) {
    let cmd = native_list_command(harness, orders);
    native_send_list(harness, cmd).unwrap();
}

fn native_send_list(harness: &ExecutionHarness, cmd: SubmitOrderList) -> anyhow::Result<()> {
    harness
        .exec_engine()
        .borrow()
        .get_client(&harness.client_id())
        .unwrap()
        .submit_order_list(cmd)
}

fn native_list_command(harness: &ExecutionHarness, orders: &[OrderAny]) -> SubmitOrderList {
    use nautilus_model::{events::OrderInitialized, orders::OrderList};

    let mut children = orders.to_vec();
    for child in &mut children {
        child.set_order_list_id("BATCH-LIST".into());
    }

    let orders = children.as_slice();

    let list = OrderList::new(
        "BATCH-LIST".into(),
        orders[0].instrument_id(),
        orders[0].strategy_id(),
        orders.iter().map(Order::client_order_id).collect(),
        UnixNanos::default(),
    );

    let cmd = SubmitOrderList::new(
        harness.trader_id(),
        Some(harness.client_id()),
        orders[0].strategy_id(),
        list,
        orders.iter().map(OrderInitialized::from).collect(),
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    for order in orders {
        harness
            .cache()
            .borrow_mut()
            .add_order(order.clone(), None, Some(harness.client_id()), false)
            .unwrap();
    }

    cmd
}

fn native_cancel_batch(harness: &ExecutionHarness, orders: &[OrderAny]) -> BatchCancelOrders {
    let cmd = native_cancel_batch_command(harness, orders);
    native_send_cancel_batch(harness, cmd.clone()).unwrap();
    cmd
}

fn native_send_cancel_batch(
    harness: &ExecutionHarness,
    cmd: BatchCancelOrders,
) -> anyhow::Result<()> {
    harness
        .exec_engine()
        .borrow()
        .get_client(&harness.client_id())
        .unwrap()
        .batch_cancel_orders(cmd)
}

fn native_cancel_batch_command(
    harness: &ExecutionHarness,
    orders: &[OrderAny],
) -> BatchCancelOrders {
    let cancels = orders
        .iter()
        .map(|order| {
            CancelOrder::new(
                order.trader_id(),
                Some(harness.client_id()),
                order.strategy_id(),
                order.instrument_id(),
                order.client_order_id(),
                order.venue_order_id(),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            )
        })
        .collect();

    let cmd = BatchCancelOrders::new(
        harness.trader_id(),
        Some(harness.client_id()),
        orders[0].strategy_id(),
        orders[0].instrument_id(),
        cancels,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    for (index, order) in orders.iter().enumerate() {
        let cached = harness
            .cache()
            .borrow()
            .order(&order.client_order_id())
            .unwrap()
            .clone();

        if cached.is_closed() {
            continue;
        }

        let pending = OrderPendingCancel::new(
            cached.trader_id(),
            cached.strategy_id(),
            cached.instrument_id(),
            cached.client_order_id(),
            cached.account_id(),
            UUID4::new(),
            cached.ts_last(),
            cached.ts_last(),
            false,
            cached.venue_order_id(),
            Some(cmd.cancels[index].command_id),
        );

        AsyncRunner::handle_exec_event(ExecutionEvent::Order(OrderEventAny::PendingCancel(
            pending,
        )));
    }

    cmd
}

#[rstest]
#[case("success", 0)]
#[case("reordered", 0)]
#[case("missing", 0)]
#[case("duplicate", 0)]
#[case("lost", 0)]
#[case("venue-duplicate", 0)]
#[case("reject", 0)]
#[case("reject-details", 0)]
#[case("reject-invalid", 0)]
#[case("reordered", 7)]
#[tokio::test]
async fn native_batch_list_correlates_each_child_and_recovers(
    #[case] mode: &str,
    #[case] subaccount: u32,
) {
    tokio::time::timeout(Duration::from_secs(15), async {
        let peer = Peer::with_scope(None, 2, subaccount).await;
        peer.balance.lock().unwrap()["balance_dollars"] = "10.0001".into();
        *peer.batches.mode.lock().unwrap() = mode.into();
        peer.batches.ack_gate.add_permits(1);
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let orders: Vec<_> = (0..3)
            .map(|i| {
                native_order_builder(&harness, &format!("list-{i}"), OrderSide::Buy)
                    .quantity(Quantity::from(format!("0.{}", i + 1).as_str()))
                    .post_only(true)
                    .build()
            })
            .collect();

        native_list(&harness, &orders);
        let events = native_wait(&mut output, || {
            orders.iter().enumerate().all(|(i, order)| {
                native_status(&harness, order.client_order_id())
                    == if mode.starts_with("reject") && i == 1 {
                        OrderStatus::Rejected
                    } else {
                        OrderStatus::Accepted
                    }
            }) && harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected()
        })
        .await;

        let writes = peer.batches.writes.lock().unwrap().clone();
        assert_eq!(writes.len(), 1);
        assert!(
            writes[0]
                .0
                .starts_with("POST /portfolio/events/orders/batched ")
        );
        assert_eq!(writes[0].1["orders"].as_array().unwrap().len(), 3);
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, OrderEventAny::Submitted(_)))
                .count(),
            3
        );

        let rejections: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                OrderEventAny::Rejected(event) => Some(event),
                _ => None,
            })
            .collect();

        let expected = match mode {
            "reject-invalid" => ("Invalid order", false),
            _ => ("Post-only order would cross", true),
        };

        assert_eq!(rejections.len(), usize::from(mode.starts_with("reject")));

        for rejection in rejections {
            assert_eq!(rejection.client_order_id, orders[1].client_order_id());
            assert_eq!(rejection.reason.as_str(), expected.0);
            assert_eq!(rejection.due_post_only, expected.1);
        }

        for (i, order) in orders.iter().enumerate() {
            let count = ["0.1", "0.2", "0.3"][i];

            let mut expected_request =
                serde_json::from_str::<Value>(include_str!("../../test_data/rest_requests.json"))
                    .unwrap()["native_batch_create"]
                    .clone();
            expected_request["subaccount"] = subaccount.into();
            expected_request["ticker"] = serde_json::json!(order.instrument_id().symbol.as_str());
            expected_request["count"] = serde_json::json!(count);
            expected_request["client_order_id"] =
                serde_json::json!(order.client_order_id().as_str());

            assert_eq!(writes[0].1["orders"][i], expected_request);
            let cache = harness.cache().borrow();
            let cached = cache.order(&order.client_order_id()).unwrap();
            assert_eq!(cached.quantity(), order.quantity());
            assert_eq!(cached.price(), order.price());
            assert!(cached.is_post_only());
            assert_eq!(cached.filled_qty(), Quantity::from("0.00"));

            if mode.starts_with("reject") && i == 1 {
                assert_eq!(cached.venue_order_id(), None);
            } else {
                assert_eq!(
                    cached.venue_order_id(),
                    Some(VenueOrderId::from(format!("batch-1-{i}").as_str()))
                );
            }
        }

        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[rstest]
#[case::http_then_ws(false)]
#[case::ws_then_http(true)]
#[tokio::test]
async fn native_batch_list_post_only_cross_recovers_without_order_row(#[case] ws_first: bool) {
    tokio::time::timeout(Duration::from_secs(30), async {
        let peer = Peer::with_timeout(None, 15).await;
        peer.balance.lock().unwrap()["balance_dollars"] = "10.0001".into();
        *peer.batches.mode.lock().unwrap() = "reject-details".into();
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let connected = || {
            harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected()
        };
        let account = || {
            harness
                .cache()
                .borrow()
                .account(&harness.account_id())
                .unwrap()
                .last_event()
                .unwrap()
        };
        let check_balance = |locked, free| {
            let balance = native_balance(&harness);
            assert_eq!(balance.total.as_decimal(), dec("10.0001"));
            assert_eq!(balance.locked.as_decimal(), dec(locked));
            assert_eq!(balance.free.as_decimal(), dec(free));
        };
        assert!(connected());

        let cutoff = peer.cutoff_read.notified();
        peer.cutoff_gate
            .forget_permits(peer.cutoff_gate.available_permits());
        native_refresh(&harness);
        cutoff.await;
        let mut events = native_dispatch(std::iter::from_fn(|| output.try_recv().ok()));

        let orders: Vec<_> = ["0.10", "0.20", "0.30"]
            .into_iter()
            .enumerate()
            .map(|(i, quantity)| {
                native_order_builder(&harness, &format!("list-{i}"), OrderSide::Buy)
                    .quantity(Quantity::from(quantity))
                    .time_in_force(TimeInForce::Gtc)
                    .post_only(true)
                    .build()
            })
            .collect();
        let cross = orders[1].client_order_id();
        let siblings_accepted = || {
            [0, 2].into_iter().all(|i| {
                native_status(&harness, orders[i].client_order_id()) == OrderStatus::Accepted
            })
        };
        let check_rejection = || {
            let cache = harness.cache().borrow();
            let order = cache.order(&cross).unwrap();
            assert_eq!(order.status(), OrderStatus::Rejected);
            assert_eq!(order.venue_order_id(), None);
            let OrderEventAny::Rejected(rejection) = order.last_event() else {
                panic!("Expected HTTP rejection for {cross}");
            };
            assert_eq!(rejection.client_order_id, cross);
            assert_eq!(rejection.instrument_id, orders[1].instrument_id());
            assert_eq!(rejection.account_id, harness.account_id());
            assert_eq!(rejection.reason.as_str(), "Post-only order would cross");
            assert!(rejection.due_post_only);
            assert!(!rejection.reconciliation);
            check_balance("0.24", "9.7601");
        };

        native_list(&harness, &orders);
        peer.batches.written.notified().await;
        events.extend(
            native_wait(&mut output, || {
                orders.iter().all(|order| {
                    native_status(&harness, order.client_order_id()) == OrderStatus::Submitted
                })
            })
            .await,
        );
        check_balance("0.36", "9.6401");

        let writes = peer.batches.writes.lock().unwrap().clone();
        assert_eq!(writes.len(), 1);
        assert!(writes[0].0.starts_with("POST /portfolio/events/orders/batched "));
        let requests = writes[0].1["orders"].as_array().unwrap();
        assert_eq!(requests.len(), 3);
        for (request, order) in requests.iter().zip(&orders) {
            let id = order.client_order_id();
            assert_eq!(request["client_order_id"], id.as_str());
            assert_eq!(
                harness.cache().borrow().order(&id).unwrap().order_list_id(),
                Some("BATCH-LIST".into())
            );
        }
        assert!(peer.submissions.writes.lock().unwrap().is_empty());
        let request = &requests[1];
        assert_eq!(request["post_only"], true);
        assert_eq!(request["ticker"], orders[1].instrument_id().symbol.as_str());
        assert_eq!(request["side"], "bid");
        assert_eq!(request["price"], "0.6000");
        assert_eq!(request["count"], "0.2");
        let notice = post_only_cross_notice(&peer, request);

        {
            let rows = peer.orders.lock().unwrap();
            let rows = rows["orders"].as_array().unwrap();
            assert_eq!(rows.len(), 2);
            for (row, (i, venue)) in rows.iter().zip([(0, "batch-1-0"), (2, "batch-1-2")]) {
                assert_eq!(row["order_id"], venue);
                assert_eq!(row["client_order_id"], orders[i].client_order_id().as_str());
                assert_eq!(row["status"], "resting");
                assert_eq!(row["fill_count_fp"], "0.00");
            }
        }
        assert!(peer.orders_archive.lock().unwrap().is_none());
        assert!(peer.order_lookup.lock().unwrap().is_none());
        assert!(peer.fills.lock().unwrap()["fills"].as_array().unwrap().is_empty());
        for key in ["market_positions", "event_positions"] {
            assert!(peer.positions.lock().unwrap()[key].as_array().unwrap().is_empty());
        }

        if !ws_first {
            peer.batches.ack_gate.add_permits(1);
            events.extend(
                native_wait(&mut output, || {
                    siblings_accepted() && native_status(&harness, cross) == OrderStatus::Rejected
                })
                .await,
            );
            check_rejection();
        }

        let next_cutoff = peer.cutoff_read.notified();
        native_refresh(&harness);
        peer.cutoff_gate.add_permits(1);
        next_cutoff.await;
        events.extend(native_dispatch(std::iter::from_fn(|| output.try_recv().ok())));
        assert!(siblings_accepted());
        assert!(connected());

        if ws_first {
            assert_eq!(native_status(&harness, cross), OrderStatus::Submitted);
            check_balance("0.36", "9.6401");
        }
        let before = account();
        let before_session = post_only_cross_session(&before).unwrap();
        assert!(!before_session.is_empty());

        let held = native_balance(&harness);
        assert!(peer.notification.lock().unwrap().replace(notice).is_none());
        peer.notification_ready.notify_one();
        wait_until_async(|| async { !connected() }, Duration::from_secs(5)).await;
        let drained = native_dispatch(std::iter::from_fn(|| output.try_recv().ok()));
        assert!(drained.is_empty(), "Unexpected notice events: {drained:?}");
        assert_eq!(native_balance(&harness), held);

        if ws_first {
            let next_cutoff = peer.cutoff_read.notified();
            native_refresh(&harness);
            peer.cutoff_gate.add_permits(1);
            next_cutoff.await;
            events.extend(native_dispatch(std::iter::from_fn(|| output.try_recv().ok())));
            let incomplete = account();
            assert_ne!(incomplete.event_id, before.event_id);
            assert_eq!(post_only_cross_session(&incomplete), None);
            assert!(!connected());
            assert!(siblings_accepted());
            assert_eq!(native_status(&harness, cross), OrderStatus::Submitted);
            assert_eq!(harness.cache().borrow().order(&cross).unwrap().venue_order_id(), None);
            let cross_events: Vec<_> = events
                .iter()
                .filter(|event| event.client_order_id() == cross)
                .collect();
            assert!(matches!(cross_events.as_slice(), [OrderEventAny::Submitted(_)]));
            check_balance("0.36", "9.6401");

            peer.batches.ack_gate.add_permits(1);
            let reply = native_wait(&mut output, || {
                native_status(&harness, cross) == OrderStatus::Rejected
                    && account().event_id != incomplete.event_id
            })
            .await;
            assert!(matches!(reply.as_slice(), [OrderEventAny::Rejected(_)]));
            events.extend(reply);
            check_rejection();
            assert!(!connected());
        }

        let release_id = account().event_id;
        let next_cutoff = peer.cutoff_read.notified();
        native_refresh(&harness);
        peer.cutoff_gate.add_permits(1);
        next_cutoff.await;
        events.extend(native_dispatch(std::iter::from_fn(|| output.try_recv().ok())));
        let recovered = account();
        assert_ne!(recovered.event_id, release_id);
        let session = post_only_cross_session(&recovered).filter(|session| !session.is_empty());
        let ready = connected();
        assert!(
            session.is_some() && ready,
            "HTTP confirmed the list child cross and released its hold, but the first recovery pass had session {session:?}, ready={ready}"
        );
        assert_ne!(session, Some(before_session));
        check_balance("0.24", "9.7601");

        peer.cutoff_gate.add_permits(tokio::sync::Semaphore::MAX_PERMITS);
        native_disconnect(&harness).await;
        events.extend(native_dispatch(std::iter::from_fn(|| output.try_recv().ok())));

        assert_eq!(events.len(), 6, "Unexpected order events: {events:?}");
        let cache = harness.cache().borrow();

        for (order, venue) in orders.iter().zip([Some("batch-1-0"), None, Some("batch-1-2")]) {
            let id = order.client_order_id();
            let cached = cache.order(&id).unwrap();
            let transcript: Vec<_> = events
                .iter()
                .filter(|event| event.client_order_id() == id)
                .collect();
            let history: Vec<_> = cached.events().into_iter().skip(1).collect();
            assert_eq!(transcript, history);
            assert_eq!(cached.venue_order_id(), venue.map(VenueOrderId::from));
            assert_eq!(cached.price(), order.price());
            assert_eq!(cached.quantity(), order.quantity());
            assert!(cached.filled_qty().is_zero());
            assert!(cached.trade_ids().is_empty());

            if venue.is_some() {
                assert_eq!(cached.status(), OrderStatus::Accepted);
                assert!(matches!(
                    transcript.as_slice(),
                    [OrderEventAny::Submitted(_), OrderEventAny::Accepted(_)]
                ));
            } else {
                assert_eq!(cached.status(), OrderStatus::Rejected);
                assert!(matches!(
                    transcript.as_slice(),
                    [OrderEventAny::Submitted(_), OrderEventAny::Rejected(_)]
                ));
            }
        }
        assert_eq!(cache.orders_open_count(None, None, None, None, None), 2);
        assert_eq!(cache.orders_inflight_count(None, None, None, None, None), 0);
        assert_eq!(cache.positions_total_count(None, None, None, None, None), 0);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn batch_submit_429_rejects_both_children_on_headers_and_releases_locked_cash() {
    tokio::time::timeout(Duration::from_secs(20), async {
        let peer = Peer::with_scope(None, 2, 0).await;
        peer.balance.lock().unwrap()["balance_dollars"] = "10.0001".into();
        *peer.batches.mode.lock().unwrap() = "rate-limited-delayed".into();
        let (harness, mut output, _data) = native_consumer(&peer).await;

        let connected = || {
            harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected()
        };

        assert!(connected());

        let orders: Vec<_> = (0..2)
            .map(|i| {
                native_order_builder(&harness, &format!("batch-429-{i}"), OrderSide::Buy)
                    .quantity(Quantity::from(format!("0.{}", i + 1).as_str()))
                    .post_only(true)
                    .build()
            })
            .collect();

        // Withhold recovery balances so they cannot restore readiness for the batch
        peer.balance_gate
            .forget_permits(peer.balance_gate.available_permits());
        native_list(&harness, &orders);
        peer.batches.written.notified().await;
        assert!(!connected());
        native_wait(&mut output, || {
            orders.iter().all(|order| {
                native_status(&harness, order.client_order_id()) == OrderStatus::Submitted
            }) && native_balance(&harness).locked.as_decimal() == dec("0.18")
        })
        .await;

        peer.batches.ack_gate.add_permits(1);

        let events = native_wait(&mut output, || {
            orders.iter().all(|order| {
                native_status(&harness, order.client_order_id()) == OrderStatus::Rejected
            }) && native_balance(&harness).locked.as_decimal() == Decimal::ZERO
        })
        .await;

        wait_until_async(|| async { connected() }, Duration::from_secs(2)).await;

        peer.batches.body_gate.add_permits(1);

        let writes = peer.batches.writes.lock().unwrap().clone();
        assert_eq!(writes.len(), 1);
        assert!(
            writes[0]
                .0
                .starts_with("POST /portfolio/events/orders/batched ")
        );
        assert_eq!(writes[0].1["orders"].as_array().unwrap().len(), 2);
        assert_eq!(peer.orders.lock().unwrap()["orders"], json!([]));

        let rejections: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                OrderEventAny::Rejected(event) => Some(event),
                _ => None,
            })
            .collect();

        assert_eq!(rejections.len(), 2);

        for order in &orders {
            let rejection = rejections
                .iter()
                .find(|event| event.client_order_id == order.client_order_id())
                .unwrap_or_else(|| panic!("expected rejection for {}", order.client_order_id()));
            assert_eq!(rejection.reason.as_str(), "rate limited (HTTP 429)");
            assert!(!rejection.due_post_only);
        }

        assert_eq!(native_balance(&harness).locked.as_decimal(), Decimal::ZERO);
        peer.balance_gate
            .add_permits(tokio::sync::Semaphore::MAX_PERMITS);
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[rstest]
#[tokio::test]
async fn native_batch_cancel_denies_closed_children(#[values(false, true)] closed_first: bool) {
    tokio::time::timeout(Duration::from_secs(35), async {
        let peer = Peer::with_timeout(None, 10).await;
        peer.batches.ack_gate.add_permits(2);
        peer.changes.ack_gate.add_permits(1);
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let orders: Vec<_> = (0..2)
            .map(|i| {
                native_order_builder(&harness, &format!("mixed-cancel-{i}"), OrderSide::Buy)
                    .quantity(Quantity::from("0.10"))
                    .build()
            })
            .collect();

        native_list(&harness, &orders);
        native_wait(&mut output, || {
            orders.iter().all(|order| {
                native_status(&harness, order.client_order_id()) == OrderStatus::Accepted
            }) && harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected()
        })
        .await;

        let closed_index = usize::from(!closed_first);
        let closed_id = orders[closed_index].client_order_id();
        let open_id = orders[1 - closed_index].client_order_id();
        let accepted = harness.cache().borrow().order(&closed_id).unwrap().clone();
        native_cancel(&harness, &accepted);
        native_wait(&mut output, || {
            native_status(&harness, closed_id) == OrderStatus::Canceled
                && harness
                    .exec_engine()
                    .borrow()
                    .get_client(&harness.client_id())
                    .unwrap()
                    .is_connected()
        })
        .await;

        let closed = harness.cache().borrow().order(&closed_id).unwrap().clone();
        let cmd = native_cancel_batch(&harness, &orders);

        let events = native_wait(&mut output, || {
            native_status(&harness, open_id) == OrderStatus::Canceled
                && harness
                    .exec_engine()
                    .borrow()
                    .get_client(&harness.client_id())
                    .unwrap()
                    .is_connected()
        })
        .await;

        assert_eq!(events.len(), 2);
        assert_cancel_denied(
            &events,
            closed_id,
            "VALIDATION_FAILED: Kalshi order is already closed",
            cmd.cancels[closed_index].command_id,
        );
        assert_siblings_canceled(&events, &orders, closed_index);
        let writes = peer.batches.writes.lock().unwrap().clone();
        assert_eq!(writes.len(), 2);
        assert!(
            writes[1]
                .0
                .starts_with("DELETE /portfolio/events/orders/batched ")
        );
        assert_eq!(
            writes[1].1,
            json!({"orders": [{
                "order_id": format!("batch-1-{}", 1 - closed_index),
                "subaccount": 0,
                "exchange_index": 3,
                "market_ticker": harness.instrument_id().symbol.as_str()
            }]})
        );
        assert_eq!(peer.changes.writes.lock().unwrap().len(), 1);
        let cached_closed = harness.cache().borrow().order(&closed_id).unwrap().clone();
        assert_eq!(cached_closed.status(), OrderStatus::Canceled);
        assert_eq!(cached_closed.event_count(), closed.event_count() + 1);
        let cached_open = harness.cache().borrow().order(&open_id).unwrap().clone();
        assert_eq!(cached_open.status(), OrderStatus::Canceled);
        assert!(!cached_open.has_pending_cancel_command());
        assert_eq!(native_balance(&harness).total.as_decimal(), dec("1.0001"));
        assert_eq!(native_balance(&harness).locked.as_decimal(), Decimal::ZERO);
        assert_eq!(native_balance(&harness).free.as_decimal(), dec("1.0001"));
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

fn native_connected(harness: &ExecutionHarness) -> bool {
    harness
        .exec_engine()
        .borrow()
        .get_client(&harness.client_id())
        .unwrap()
        .is_connected()
}

fn native_drain(
    output: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
) -> Vec<OrderEventAny> {
    native_dispatch(std::iter::from_fn(|| output.try_recv().ok()))
}

// Accepts three orders, leaving the one at `unrecovered` without execution context.
async fn native_batch_orders(
    harness: &ExecutionHarness,
    output: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    unrecovered: Option<usize>,
) -> Vec<OrderAny> {
    let mut orders: Vec<_> = (0..3)
        .map(|i| {
            native_order_builder(harness, &format!("outcome-{i}"), OrderSide::Buy)
                .quantity(Quantity::from("0.10"))
                .build()
        })
        .collect();

    let listed: Vec<_> = orders
        .iter()
        .enumerate()
        .filter(|(i, _)| Some(*i) != unrecovered)
        .map(|(_, order)| order.clone())
        .collect();

    native_list(harness, &listed);
    native_wait(output, || {
        listed
            .iter()
            .all(|order| native_status(harness, order.client_order_id()) == OrderStatus::Accepted)
            && native_connected(harness)
    })
    .await;

    if let Some(index) = unrecovered {
        orders[index] = native_unrecovered_order(harness, orders[index].clone());
    }

    orders
}

fn native_unrecovered_order(harness: &ExecutionHarness, mut order: OrderAny) -> OrderAny {
    order
        .apply(OrderEventAny::Accepted(OrderAccepted::new(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            VenueOrderId::from("unrecovered-venue"),
            harness.account_id(),
            UUID4::new(),
            UnixNanos::from(1),
            UnixNanos::from(1),
            false,
            None,
        )))
        .unwrap();
    harness
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(harness.client_id()), true)
        .unwrap();
    order
}

fn assert_cancel_denied(
    events: &[OrderEventAny],
    id: ClientOrderId,
    reason: &str,
    causation_id: UUID4,
) {
    let outcomes: Vec<_> = events
        .iter()
        .filter(|event| event.client_order_id() == id)
        .collect();

    assert_eq!(outcomes.len(), 1, "{outcomes:?}");

    let OrderEventAny::CancelDenied(denied) = outcomes[0] else {
        panic!("expected a cancel denial, received {outcomes:?}");
    };

    assert_eq!(denied.reason.as_str(), reason);
    assert_eq!(denied.causation_id, Some(causation_id));
}

fn assert_siblings_canceled(events: &[OrderEventAny], orders: &[OrderAny], failed: usize) {
    for (i, order) in orders.iter().enumerate().filter(|(i, _)| *i != failed) {
        let outcomes: Vec<_> = events
            .iter()
            .filter(|event| event.client_order_id() == order.client_order_id())
            .collect();

        assert_eq!(outcomes.len(), 1, "order {i}: {outcomes:?}");
        assert!(matches!(outcomes[0], OrderEventAny::Canceled(_)));
    }
}

fn batch_canceled_ids(peer: &Peer) -> Vec<Vec<String>> {
    peer.batches
        .writes
        .lock()
        .unwrap()
        .iter()
        .filter(|(head, _)| head.starts_with("DELETE "))
        .map(|(_, body)| {
            body["orders"]
                .as_array()
                .unwrap()
                .iter()
                .map(|order| order["order_id"].as_str().unwrap().to_string())
                .collect()
        })
        .collect()
}

fn venue_ids(harness: &ExecutionHarness, orders: &[OrderAny], omitted: usize) -> Vec<String> {
    let cache = harness.cache().borrow();
    orders
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != omitted)
        .map(|(_, order)| {
            cache
                .order(&order.client_order_id())
                .unwrap()
                .venue_order_id()
                .unwrap()
                .to_string()
        })
        .collect()
}

#[rstest]
#[case::context(
    "context",
    "VALIDATION_FAILED: Kalshi change requires recovered order context"
)]
#[case::venue("venue", "VALIDATION_FAILED: Kalshi change venue identity mismatch")]
#[case::params("params", "VALIDATION_FAILED: unsupported Kalshi cancel parameters")]
#[case::algorithm(
    "algorithm",
    "VALIDATION_FAILED: Kalshi batch cancellation requires a directly routed order"
)]
#[tokio::test]
async fn native_batch_cancel_denies_only_the_child_that_fails_preparation(
    #[case] failure: &str,
    #[case] reason: &str,
    #[values(0, 1, 2)] failed: usize,
) {
    tokio::time::timeout(Duration::from_secs(25), async {
        let peer = Peer::with_timeout(None, 10).await;
        peer.batches.ack_gate.add_permits(3);
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let unrecovered = matches!(failure, "context" | "algorithm").then_some(failed);
        let mut orders = native_batch_orders(&harness, &mut output, unrecovered).await;

        if failure == "algorithm" {
            let mut builder =
                native_order_builder(&harness, &format!("outcome-{failed}"), OrderSide::Buy);
            builder
                .quantity(Quantity::from("0.10"))
                .exec_algorithm_id("TWAP".into())
                .exec_spawn_id(orders[failed].client_order_id());
            orders[failed] = native_unrecovered_order(&harness, builder.build());
        }

        let mut cmd = native_cancel_batch_command(&harness, &orders);
        match failure {
            "venue" => cmd.cancels[failed].venue_order_id = Some("other-venue".into()),
            "params" => {
                cmd.cancels[failed].params = Some(nautilus_core::Params::new(
                    [("key".into(), true.into())].into(),
                ));
            }
            _ => {}
        }

        let failed_id = orders[failed].client_order_id();
        let result = native_send_cancel_batch(&harness, cmd.clone());
        let immediate = native_drain(&mut output);
        assert_eq!(
            native_status(&harness, failed_id),
            OrderStatus::Accepted,
            "client returned {result:?} with events {immediate:?}"
        );
        result.unwrap();

        let mut events = immediate;
        events.extend(
            native_wait(&mut output, || {
                orders.iter().enumerate().all(|(i, order)| {
                    i == failed
                        || native_status(&harness, order.client_order_id()) == OrderStatus::Canceled
                }) && native_connected(&harness)
            })
            .await,
        );

        assert_cancel_denied(&events, failed_id, reason, cmd.cancels[failed].command_id);
        assert_siblings_canceled(&events, &orders, failed);
        let sent = vec![venue_ids(&harness, &orders, failed)];
        assert_eq!(batch_canceled_ids(&peer), sent);

        native_send_cancel_batch(&harness, cmd.clone()).unwrap();
        let repeated = native_drain(&mut output);
        assert_eq!(repeated.len(), 1, "{repeated:?}");
        assert_cancel_denied(&repeated, failed_id, reason, cmd.cancels[failed].command_id);
        native_disconnect(&harness).await;
        assert!(native_drain(&mut output).is_empty());
        assert_eq!(batch_canceled_ids(&peer), sent);
    })
    .await
    .unwrap();
}

#[rstest]
#[tokio::test]
async fn native_batch_cancel_sends_siblings_of_an_unowned_child(
    #[values("strategy", "instrument", "trader", "uncached", "scope")] failure: &str,
    #[values(0, 1, 2)] failed: usize,
) {
    tokio::time::timeout(Duration::from_secs(25), async {
        let peer = Peer::with_timeout(None, 10).await;
        peer.batches.ack_gate.add_permits(3);
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let orders = native_batch_orders(&harness, &mut output, None).await;
        let mut cmd = native_cancel_batch_command(&harness, &orders);
        let child = &mut cmd.cancels[failed];
        match failure {
            "strategy" => child.strategy_id = "OTHER-001".into(),
            "instrument" => child.instrument_id = "OTHER-MARKET.KALSHI".into(),
            "trader" => child.trader_id = "OTHER-001".into(),
            "scope" => {
                let order = native_scope_peers(&harness, orders[0].strategy_id()).remove(0);
                child.strategy_id = order.strategy_id();
                child.client_order_id = order.client_order_id();
                child.venue_order_id = order.venue_order_id();
            }
            _ => child.client_order_id = "uncached".into(),
        }

        let unowned = child.client_order_id;
        let result = native_send_cancel_batch(&harness, cmd.clone());
        let expected = format!("Kalshi cancellation ownership cannot be established for {unowned}");
        assert_eq!(result.unwrap_err().to_string(), expected);

        let events = native_wait(&mut output, || {
            orders.iter().enumerate().all(|(i, order)| {
                i == failed
                    || native_status(&harness, order.client_order_id()) == OrderStatus::Canceled
            }) && native_connected(&harness)
        })
        .await;

        assert_eq!(events.len(), 2, "{events:?}");
        assert_siblings_canceled(&events, &orders, failed);
        let sent = vec![venue_ids(&harness, &orders, failed)];
        assert_eq!(batch_canceled_ids(&peer), sent);

        let repeated = native_send_cancel_batch(&harness, cmd);
        assert_eq!(repeated.unwrap_err().to_string(), expected);
        native_disconnect(&harness).await;
        assert!(native_drain(&mut output).is_empty());
        assert_eq!(batch_canceled_ids(&peer), sent);
    })
    .await
    .unwrap();
}

#[rstest]
#[tokio::test]
async fn native_batch_cancel_resolves_each_command_for_a_duplicated_order(
    #[values(0, 2, 3)] position: usize,
    #[values(false, true)] active: bool,
) {
    tokio::time::timeout(Duration::from_secs(25), async {
        let peer = Peer::with_timeout(None, 10).await;
        peer.batches.ack_gate.add_permits(3);
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let orders = native_batch_orders(&harness, &mut output, None).await;
        let mut requested = orders.clone();
        requested.insert(position, orders[1].clone());

        if !active {
            native_disconnect(&harness).await;
            native_drain(&mut output);
        }

        let cmd = native_cancel_batch_command(&harness, &requested);
        let causations: Vec<_> = cmd.cancels.iter().map(|child| child.command_id).collect();
        native_send_cancel_batch(&harness, cmd).unwrap();

        if !active {
            let events = native_drain(&mut output);
            assert_inactive_denials(&harness, &events, &requested, &causations);
            assert!(batch_canceled_ids(&peer).is_empty());
            return;
        }

        let events = native_wait(&mut output, || {
            orders.iter().all(|order| {
                native_status(&harness, order.client_order_id()) == OrderStatus::Canceled
            }) && native_connected(&harness)
        })
        .await;

        assert_eq!(events.len(), requested.len(), "{events:?}");
        let (denials, cancels): (Vec<_>, Vec<_>) = events
            .into_iter()
            .partition(|event| matches!(event, OrderEventAny::CancelDenied(_)));
        assert_cancel_denied(
            &denials,
            orders[1].client_order_id(),
            "VALIDATION_FAILED: Kalshi order change is already in flight",
            causations[position.max(2)],
        );
        assert_siblings_canceled(&cancels, &orders, orders.len());
        native_disconnect(&harness).await;
        let sent = batch_canceled_ids(&peer);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].len(), orders.len());
    })
    .await
    .unwrap();
}

#[rstest]
#[tokio::test]
async fn native_cancel_all_denies_only_the_order_that_fails_preparation(
    #[values(0, 1, 2)] failed: usize,
) {
    tokio::time::timeout(Duration::from_secs(25), async {
        let peer = Peer::with_timeout(None, 10).await;
        peer.batches.ack_gate.add_permits(3);
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let orders = native_batch_orders(&harness, &mut output, Some(failed)).await;
        let failed_id = orders[failed].client_order_id();
        let reason = "VALIDATION_FAILED: Kalshi change requires recovered order context";

        let cmd = native_cancel_all(&harness, orders[0].strategy_id(), None);

        let events = native_wait(&mut output, || {
            orders.iter().enumerate().all(|(i, order)| {
                i == failed
                    || native_status(&harness, order.client_order_id()) == OrderStatus::Canceled
            }) && native_connected(&harness)
        })
        .await;

        assert_cancel_denied(&events, failed_id, reason, cmd.command_id);
        assert_siblings_canceled(&events, &orders, failed);
        assert_eq!(native_status(&harness, failed_id), OrderStatus::Accepted);
        let sent = vec![venue_ids(&harness, &orders, failed)];
        assert_eq!(batch_canceled_ids(&peer), sent);

        let repeated = native_send_cancel_all(&harness, cmd.clone());
        assert_eq!(repeated.unwrap_err().to_string(), CANCEL_ALL_REPEAT_ERROR);

        let order = &orders[failed];
        AsyncRunner::handle_exec_event(ExecutionEvent::Order(OrderEventAny::Canceled(
            OrderCanceled::new(
                order.trader_id(),
                order.strategy_id(),
                order.instrument_id(),
                failed_id,
                UUID4::new(),
                UnixNanos::from(2),
                UnixNanos::from(2),
                false,
                order.venue_order_id(),
                order.account_id(),
                None,
                None,
            ),
        )));
        assert_eq!(native_status(&harness, failed_id), OrderStatus::Canceled);
        native_send_cancel_all(&harness, cmd).unwrap();
        native_disconnect(&harness).await;
        assert!(native_drain(&mut output).is_empty());
        assert_eq!(batch_canceled_ids(&peer), sent);
    })
    .await
    .unwrap();
}

#[rstest]
#[tokio::test]
async fn native_batch_cancellation_params_deny_every_order(
    #[values(false, true)] cancel_all: bool,
) {
    tokio::time::timeout(Duration::from_secs(25), async {
        let peer = Peer::with_timeout(None, 10).await;
        peer.batches.ack_gate.add_permits(2);
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let orders = native_batch_orders(&harness, &mut output, None).await;
        let params = Some(nautilus_core::Params::new(
            [("key".into(), true.into())].into(),
        ));

        let (command, causations) = if cancel_all {
            let cmd = CancelAllOrders::new(
                harness.trader_id(),
                Some(harness.client_id()),
                orders[0].strategy_id(),
                harness.instrument_id(),
                None,
                UUID4::new(),
                UnixNanos::default(),
                params,
                None,
                None,
            );

            let causations = vec![cmd.command_id; orders.len()];
            (TradingCommand::CancelAllOrders(cmd), causations)
        } else {
            let mut cmd = native_cancel_batch_command(&harness, &orders);
            cmd.params = params;
            let causations = cmd.cancels.iter().map(|child| child.command_id).collect();
            (TradingCommand::CancelOrders(cmd), causations)
        };

        harness.exec_engine().borrow().execute(command);
        let events = native_drain(&mut output);

        assert_eq!(events.len(), orders.len(), "{events:?}");

        for (order, causation) in orders.iter().zip(causations) {
            assert_cancel_denied(
                &events,
                order.client_order_id(),
                "VALIDATION_FAILED: unsupported Kalshi cancel parameters",
                causation,
            );
        }

        native_disconnect(&harness).await;
        assert!(batch_canceled_ids(&peer).is_empty());
    })
    .await
    .unwrap();
}

fn assert_inactive_denials(
    harness: &ExecutionHarness,
    events: &[OrderEventAny],
    orders: &[OrderAny],
    causations: &[UUID4],
) {
    assert_eq!(events.len(), orders.len(), "{events:?}");

    for (index, (order, causation)) in orders.iter().zip(causations).enumerate() {
        let id = order.client_order_id();
        assert_cancel_denied(
            &events[index..=index],
            id,
            "VALIDATION_FAILED: Kalshi private transport missing",
            *causation,
        );
        assert_eq!(native_status(harness, id), OrderStatus::Accepted);
        let cached = harness.cache().borrow().order(&id).unwrap().clone();
        assert!(!cached.has_pending_cancel_command());
    }
}

#[rstest]
#[tokio::test]
async fn native_inactive_cancellation_denies_every_order_and_sends_once_after_reconnect(
    #[values(false, true)] cancel_all: bool,
) {
    tokio::time::timeout(Duration::from_secs(40), async {
        let peer = Peer::with_timeout(None, 10).await;
        peer.batches.ack_gate.add_permits(3);
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let orders = native_batch_orders(&harness, &mut output, None).await;
        native_disconnect(&harness).await;
        native_drain(&mut output);

        let mut command = if cancel_all {
            let cmd = native_cancel_all(&harness, orders[0].strategy_id(), None);
            let repeated = native_send_cancel_all(&harness, cmd.clone());
            assert_eq!(repeated.unwrap_err().to_string(), CANCEL_ALL_REPEAT_ERROR);
            let events = native_drain(&mut output);
            assert_inactive_denials(&harness, &events, &orders, &[cmd.command_id; 3]);
            let repeated = native_send_cancel_all(&harness, cmd.clone());
            assert_eq!(repeated.unwrap_err().to_string(), CANCEL_ALL_REPEAT_ERROR);
            assert!(native_drain(&mut output).is_empty());
            TradingCommand::CancelAllOrders(cmd)
        } else {
            let cmd = native_cancel_batch_command(&harness, &orders);
            let causations: Vec<_> = cmd.cancels.iter().map(|child| child.command_id).collect();

            for _ in 0..2 {
                native_send_cancel_batch(&harness, cmd.clone()).unwrap();
                let events = native_drain(&mut output);
                assert_inactive_denials(&harness, &events, &orders, &causations);
            }

            TradingCommand::CancelOrders(cmd)
        };

        assert!(batch_canceled_ids(&peer).is_empty());

        let queued = native_reconnect(&harness, &mut output).await;
        replay_bootstrap(&queued);
        native_wait(&mut output, || native_connected(&harness)).await;

        if let TradingCommand::CancelAllOrders(cmd) = &mut command {
            let repeated = native_send_cancel_all(&harness, cmd.clone());
            assert_eq!(repeated.unwrap_err().to_string(), CANCEL_ALL_REPEAT_ERROR);
            assert!(batch_canceled_ids(&peer).is_empty());
            cmd.command_id = UUID4::new();
        }

        harness.exec_engine().borrow().execute(command.clone());
        native_wait(&mut output, || {
            orders.iter().all(|order| {
                native_status(&harness, order.client_order_id()) == OrderStatus::Canceled
            }) && native_connected(&harness)
        })
        .await;

        harness.exec_engine().borrow().execute(command);
        native_disconnect(&harness).await;

        assert!(native_drain(&mut output).is_empty());
        let sent = vec![venue_ids(&harness, &orders, orders.len())];
        assert_eq!(batch_canceled_ids(&peer), sent);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn native_cancel_all_skips_an_order_closed_only_in_the_cache() {
    tokio::time::timeout(Duration::from_secs(25), async {
        let peer = Peer::with_timeout(None, 10).await;
        peer.batches.ack_gate.add_permits(2);
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let orders = native_batch_orders(&harness, &mut output, None).await;
        let closed_id = orders[1].client_order_id();
        let order = harness.cache().borrow().order(&closed_id).unwrap().clone();
        AsyncRunner::handle_exec_event(ExecutionEvent::Order(OrderEventAny::Canceled(
            OrderCanceled::new(
                order.trader_id(),
                order.strategy_id(),
                order.instrument_id(),
                closed_id,
                UUID4::new(),
                UnixNanos::from(2),
                UnixNanos::from(2),
                false,
                order.venue_order_id(),
                order.account_id(),
                None,
                None,
            ),
        )));
        assert_eq!(native_status(&harness, closed_id), OrderStatus::Canceled);

        native_cancel_all(&harness, order.strategy_id(), None);

        let events = native_wait(&mut output, || {
            native_status(&harness, orders[0].client_order_id()) == OrderStatus::Canceled
                && native_status(&harness, orders[2].client_order_id()) == OrderStatus::Canceled
                && native_connected(&harness)
        })
        .await;

        assert_siblings_canceled(&events, &orders, 1);
        assert!(
            events
                .iter()
                .all(|event| event.client_order_id() != closed_id)
        );
        assert_eq!(batch_canceled_ids(&peer), [["batch-1-0", "batch-1-2"]]);
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn native_cancel_all_repeat_succeeds_once_private_fills_close_denied_orders() {
    tokio::time::timeout(Duration::from_secs(25), async {
        let peer = Peer::with_timeout(None, 10).await;
        peer.submissions.ack_gate.add_permits(1);
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let order = native_order(&harness, "denied-then-filled", OrderSide::Buy, false);
        let id = order.client_order_id();
        native_submit(&harness, &order, None);
        native_wait(&mut output, || {
            native_status(&harness, id) == OrderStatus::Accepted && native_connected(&harness)
        })
        .await;

        let params = nautilus_core::Params::new([("key".into(), true.into())].into());

        let cmd = CancelAllOrders::new(
            harness.trader_id(),
            Some(harness.client_id()),
            order.strategy_id(),
            harness.instrument_id(),
            None,
            UUID4::new(),
            UnixNanos::default(),
            Some(params),
            None,
            None,
        );

        native_send_cancel_all(&harness, cmd.clone()).unwrap();
        let repeated = native_send_cancel_all(&harness, cmd.clone());
        assert_eq!(repeated.unwrap_err().to_string(), CANCEL_ALL_REPEAT_ERROR);

        native_fill_for_order(&peer, id.as_str(), &order.quantity().to_string(), true);

        loop {
            let event = output.recv().await.unwrap();
            if let ExecutionEvent::Order(OrderEventAny::Filled(filled)) = &event
                && filled.client_order_id == id
            {
                break;
            }

            AsyncRunner::handle_exec_event(event);
        }

        assert_eq!(native_status(&harness, id), OrderStatus::Accepted);
        native_send_cancel_all(&harness, cmd).unwrap();
        native_disconnect(&harness).await;
        assert!(batch_canceled_ids(&peer).is_empty());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn native_cancel_all_repeat_is_an_error_after_a_later_chunk_is_denied() {
    tokio::time::timeout(Duration::from_secs(25), async {
        let peer = Peer::with_timeout(None, 10).await;
        peer.limits.lock().unwrap()["write"]["bucket_capacity"] = 33.into();
        let cost =
            serde_json::from_str::<Value>(include_str!("../../test_data/rest_responses.json"))
                .unwrap()["batch_cancel_cost"]
                .clone();
        peer.costs.lock().unwrap()["endpoint_costs"]
            .as_array_mut()
            .unwrap()
            .push(cost);
        peer.batches.ack_gate.add_permits(1);
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let orders = native_batch_orders(&harness, &mut output, None).await;
        *peer.batches.mode.lock().unwrap() = "unknown".into();

        let cmd = native_cancel_all(&harness, orders[0].strategy_id(), None);

        while batch_canceled_ids(&peer).is_empty() {
            peer.batches.written.notified().await;
        }

        native_send_cancel_all(&harness, cmd.clone()).unwrap();
        peer.batches.ack_gate.add_permits(1);

        let denied = loop {
            let event = output.recv().await.unwrap();
            if let ExecutionEvent::Order(event @ OrderEventAny::CancelDenied(_)) = event {
                break event;
            }

            AsyncRunner::handle_exec_event(event);
        };

        let repeated = native_send_cancel_all(&harness, cmd.clone());

        assert_eq!(repeated.unwrap_err().to_string(), CANCEL_ALL_REPEAT_ERROR);
        assert_cancel_denied(
            &[denied],
            orders[2].client_order_id(),
            "VALIDATION_FAILED: Order was not sent",
            cmd.command_id,
        );
        native_disconnect(&harness).await;
        let sent = venue_ids(&harness, &orders, 2);
        assert_eq!(batch_canceled_ids(&peer), vec![sent]);
    })
    .await
    .unwrap();
}

#[rstest]
#[case::validation("validation", "Kalshi order list already failed")]
#[case::identity("identity", "Kalshi submission command or cached identity mismatch")]
#[tokio::test]
async fn native_failed_order_list_repeat_is_an_error(#[case] failure: &str, #[case] reason: &str) {
    tokio::time::timeout(Duration::from_secs(18), async {
        let peer = Peer::with_timeout(None, 10).await;
        let (harness, mut output, _data) = native_consumer(&peer).await;

        let orders: Vec<_> = (0..2)
            .map(|i| {
                let mut builder =
                    native_order_builder(&harness, &format!("repeat-{i}"), OrderSide::Buy);
                builder.quantity(Quantity::from("0.10"));

                if failure == "validation" && i == 1 {
                    builder.kind(OrderType::Market);
                }

                builder.build()
            })
            .collect();

        let mut cmd = native_list_command(&harness, &orders);
        if failure == "identity" {
            cmd.order_inits[1].quantity = Quantity::from("0.20");
        }

        let result = native_send_list(&harness, cmd.clone());
        assert_eq!(result.is_err(), failure == "identity");
        let events = native_drain(&mut output);

        let denied = if failure == "identity" { 0 } else { 2 };
        assert_eq!(events.len(), denied, "{events:?}");

        let repeated = native_send_list(&harness, cmd);
        assert_eq!(repeated.unwrap_err().to_string(), reason);
        native_disconnect(&harness).await;
        assert!(native_drain(&mut output).is_empty());
        assert!(peer.batches.writes.lock().unwrap().is_empty());
    })
    .await
    .unwrap();
}

#[rstest]
#[case("success", 0)]
#[case("reordered", 0)]
#[case("missing", 0)]
#[case("duplicate", 0)]
#[case("lost", 0)]
#[case("reject", 0)]
#[case("reject-null", 0)]
#[case("reordered", 7)]
#[tokio::test]
async fn native_batch_cancel_correlates_each_child_and_recovers(
    #[case] mode: &str,
    #[case] subaccount: u32,
) {
    tokio::time::timeout(Duration::from_secs(25), async {
        let peer = Peer::with_scope(None, 2, subaccount).await;
        peer.balance.lock().unwrap()["balance_dollars"] = "10.0001".into();
        peer.batches.ack_gate.add_permits(2);
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let orders: Vec<_> = (0..3)
            .map(|i| {
                native_order_builder(&harness, &format!("cancel-{i}"), OrderSide::Buy)
                    .quantity(Quantity::from(format!("0.{}", i + 1).as_str()))
                    .build()
            })
            .collect();

        native_list(&harness, &orders);
        native_wait(&mut output, || {
            orders.iter().all(|order| {
                native_status(&harness, order.client_order_id()) == OrderStatus::Accepted
            }) && harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected()
        })
        .await;

        *peer.batches.mode.lock().unwrap() = mode.into();
        native_cancel_batch(&harness, &orders);
        let events = native_wait(&mut output, || {
            orders.iter().enumerate().all(|(i, order)| {
                native_status(&harness, order.client_order_id())
                    == if matches!(mode, "reject" | "reject-null") && i == 1 {
                        OrderStatus::Accepted
                    } else {
                        OrderStatus::Canceled
                    }
            }) && harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected()
        })
        .await;

        let writes = peer.batches.writes.lock().unwrap().clone();
        assert_eq!(writes.len(), 2);
        assert!(
            writes[1]
                .0
                .starts_with("DELETE /portfolio/events/orders/batched ")
        );

        for (i, child) in writes[1].1["orders"].as_array().unwrap().iter().enumerate() {
            assert_eq!(child["order_id"], format!("batch-1-{i}"));
            assert_eq!(child["subaccount"], subaccount);
            assert_eq!(child["exchange_index"], 3);
            assert_eq!(
                child["market_ticker"],
                harness.instrument_id().symbol.as_str()
            );
        }

        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, OrderEventAny::Canceled(_)))
                .count(),
            if matches!(mode, "reject" | "reject-null") {
                2
            } else {
                3
            }
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, OrderEventAny::CancelRejected(_)))
                .count(),
            usize::from(matches!(mode, "reject" | "reject-null"))
        );
        assert_eq!(
            native_balance(&harness).locked.as_decimal(),
            if matches!(mode, "reject" | "reject-null") {
                dec("0.12")
            } else {
                Decimal::ZERO
            }
        );
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn native_batch_chunks_by_weighted_capacity() {
    tokio::time::timeout(Duration::from_secs(45), async {
        let peer = Peer::new(None).await;
        peer.balance.lock().unwrap()["balance_dollars"] = "10.0001".into();
        peer.limits.lock().unwrap()["write"]["bucket_capacity"] = 33.into();
        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();

        let costs = [
            fixtures["batch_create_cost"].clone(),
            fixtures["batch_cancel_cost"].clone(),
        ];

        peer.costs.lock().unwrap()["endpoint_costs"]
            .as_array_mut()
            .unwrap()
            .extend(costs);
        peer.batches.ack_gate.add_permits(6);
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let orders: Vec<_> = (0..5)
            .map(|i| {
                native_order_builder(&harness, &format!("chunk-{i}"), OrderSide::Buy)
                    .quantity(Quantity::from("0.10"))
                    .build()
            })
            .collect();

        native_list(&harness, &orders);
        native_wait(&mut output, || {
            let ready = harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected();
            orders.iter().all(|order| {
                native_status(&harness, order.client_order_id()) == OrderStatus::Accepted
            }) && ready
        })
        .await;

        native_cancel_batch(&harness, &orders);
        native_wait(&mut output, || {
            let ready = harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected();
            orders.iter().all(|order| {
                native_status(&harness, order.client_order_id()) == OrderStatus::Canceled
            }) && ready
        })
        .await;

        let writes = peer.batches.writes.lock().unwrap().clone();
        assert_eq!(
            writes
                .iter()
                .map(|(_, body)| body["orders"].as_array().unwrap().len())
                .collect::<Vec<_>>(),
            vec![3, 2, 2, 2, 1]
        );
        assert_eq!(native_balance(&harness).locked.as_decimal(), Decimal::ZERO);
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

fn native_cancel_all(
    harness: &ExecutionHarness,
    strategy: StrategyId,
    side: Option<OrderSide>,
) -> CancelAllOrders {
    let cmd = CancelAllOrders::new(
        harness.trader_id(),
        Some(harness.client_id()),
        strategy,
        harness.instrument_id(),
        side,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    harness
        .exec_engine()
        .borrow()
        .execute(TradingCommand::CancelAllOrders(cmd.clone()));
    cmd
}

const CANCEL_ALL_REPEAT_ERROR: &str =
    "Kalshi cancel-all was denied for an open order; send a new command";

fn native_send_cancel_all(harness: &ExecutionHarness, cmd: CancelAllOrders) -> anyhow::Result<()> {
    harness
        .exec_engine()
        .borrow()
        .get_client(&harness.client_id())
        .unwrap()
        .cancel_all_orders(cmd)
}

#[tokio::test]
async fn native_batch_cancel_all_preserves_scoped_peers() {
    tokio::time::timeout(Duration::from_secs(25), async {
        let peer = Peer::new(None).await;
        peer.balance.lock().unwrap()["balance_dollars"] = "20.0001".into();
        peer.batches.ack_gate.add_permits(2);
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let orders: Vec<_> = [OrderSide::Buy, OrderSide::Sell, OrderSide::Buy]
            .into_iter()
            .enumerate()
            .map(|(i, side)| {
                native_order_builder(&harness, &format!("scope-{i}"), side)
                    .quantity(Quantity::from("0.10"))
                    .build()
            })
            .collect();

        native_list(&harness, &orders);
        native_wait(&mut output, || {
            orders.iter().all(|order| {
                native_status(&harness, order.client_order_id()) == OrderStatus::Accepted
            }) && harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected()
        })
        .await;

        let decoys = native_scope_peers(&harness, orders[0].strategy_id());

        let mut foreign = peer.orders.lock().unwrap()["orders"][0].clone();
        foreign["order_id"] = "external-owned-elsewhere".into();
        foreign["client_order_id"] = "external-client".into();
        peer.orders.lock().unwrap()["orders"]
            .as_array_mut()
            .unwrap()
            .push(foreign.clone());
        let mut shard = foreign.clone();
        shard["order_id"] = "other-shard".into();
        shard["client_order_id"] = "other-shard-client".into();
        shard["exchange_index"] = 2.into();
        *peer.orders_archive.lock().unwrap() = Some(json!({"orders":[shard.clone()],"cursor":""}));
        native_cancel_all(&harness, orders[0].strategy_id(), Some(OrderSide::Buy));
        let events = native_wait(&mut output, || {
            let ready = harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected();
            native_status(&harness, orders[0].client_order_id()) == OrderStatus::Canceled
                && native_status(&harness, orders[2].client_order_id()) == OrderStatus::Canceled
                && ready
        })
        .await;

        assert_eq!(
            native_status(&harness, orders[1].client_order_id()),
            OrderStatus::Accepted
        );

        for order in decoys {
            assert_eq!(
                harness
                    .cache()
                    .borrow()
                    .order(&order.client_order_id())
                    .unwrap()
                    .clone(),
                order
            );
        }

        let writes = peer.batches.writes.lock().unwrap().clone();
        assert_eq!(writes.len(), 2);
        assert_eq!(
            writes[1].1["orders"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| row["order_id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["batch-1-0", "batch-1-2"]
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, OrderEventAny::Canceled(_)))
                .count(),
            2
        );
        let rows = peer.orders.lock().unwrap()["orders"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(
            rows.iter()
                .find(|row| row["order_id"] == foreign["order_id"])
                .unwrap(),
            &foreign
        );
        assert_eq!(
            peer.orders_archive.lock().unwrap().as_ref().unwrap()["orders"][0],
            shard
        );
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[rstest]
#[case(false)]
#[case(true)]
#[tokio::test]
async fn native_batch_cancel_all_retains_unacknowledged_submission(#[case] stop: bool) {
    tokio::time::timeout(Duration::from_secs(18), async {
        let peer = Peer::new(None).await;
        peer.batches.ack_gate.add_permits(1);
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let order = native_order_builder(&harness, "pending-scope", OrderSide::Buy)
            .quantity(Quantity::from("0.10"))
            .build();
        native_submit(&harness, &order, None);
        peer.submissions.written.notified().await;
        native_wait(&mut output, || {
            native_status(&harness, order.client_order_id()) == OrderStatus::Submitted
        })
        .await;

        native_cancel_all(&harness, order.strategy_id(), None);
        if stop {
            native_disconnect(&harness).await;
            assert_eq!(peer.batches.writes.lock().unwrap().len(), 0);
            assert_eq!(peer.submissions.writes.lock().unwrap().len(), 1);
            peer.submissions.ack_gate.add_permits(1);
            let replay = native_reconnect(&harness, &mut output).await;
            native_dispatch(replay);
            native_wait(&mut output, || {
                let ready = harness
                    .exec_engine()
                    .borrow()
                    .get_client(&harness.client_id())
                    .unwrap()
                    .is_connected();
                native_status(&harness, order.client_order_id()) == OrderStatus::Accepted && ready
            })
            .await;

            assert_eq!(peer.batches.writes.lock().unwrap().len(), 0);
            native_disconnect(&harness).await;
        } else {
            peer.submissions.ack_gate.add_permits(1);
            native_wait(&mut output, || {
                let ready = harness
                    .exec_engine()
                    .borrow()
                    .get_client(&harness.client_id())
                    .unwrap()
                    .is_connected();
                native_status(&harness, order.client_order_id()) == OrderStatus::Canceled && ready
            })
            .await;

            assert_eq!(peer.batches.writes.lock().unwrap().len(), 1);
            assert_eq!(
                peer.batches.writes.lock().unwrap()[0].1["orders"][0]["order_id"],
                "native-1"
            );
            native_disconnect(&harness).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn native_batch_denials_preserve_inflight_recovery() {
    tokio::time::timeout(Duration::from_secs(30), async {
        let peer = Peer::with_timeout(None, 10).await;
        let (harness, mut output, _data) = native_consumer(&peer).await;

        peer.balance_gate
            .forget_permits(peer.balance_gate.available_permits());
        let reads = peer.balance_reads.load(Ordering::SeqCst);
        wait_until_async(
            || async { peer.balance_reads.load(Ordering::SeqCst) > reads },
            Duration::from_secs(10),
        )
        .await;
        let reads = peer.balance_reads.load(Ordering::SeqCst);
        native_dispatch(std::iter::from_fn(|| output.try_recv().ok()));

        let balance = native_balance(&harness);

        for attempt in 0..3 {
            let first =
                native_order_builder(&harness, &format!("denied-{attempt}-buy"), OrderSide::Buy)
                    .quantity(Quantity::from("0.01"))
                    .build();
            let mut second =
                native_order_builder(&harness, &format!("denied-{attempt}-sell"), OrderSide::Sell);
            second
                .quantity(Quantity::from("0.01"))
                .kind(OrderType::Market);

            let orders = [first, second.build()];
            native_list(&harness, &orders);
            let events = native_wait(&mut output, || {
                orders.iter().all(|order| {
                    native_status(&harness, order.client_order_id()) == OrderStatus::Denied
                })
            })
            .await;

            assert_eq!(events.len(), 2);

            for order in &orders {
                let event = events
                    .iter()
                    .find(|event| event.client_order_id() == order.client_order_id())
                    .unwrap();

                let OrderEventAny::Denied(event) = event else {
                    panic!("expected denial");
                };

                assert_eq!(
                    event.reason.as_str(),
                    if event.client_order_id == orders[0].client_order_id() {
                        "VALIDATION_FAILED: Kalshi order-list child failed validation"
                    } else {
                        "UNSUPPORTED_ORDER_TYPE: MARKET"
                    }
                );
            }
        }

        peer.balance_gate.add_permits(2);
        wait_until_async(
            || async { peer.balance_reads.load(Ordering::SeqCst) >= reads + 2 },
            Duration::from_secs(10),
        )
        .await;
        let events: Vec<_> = std::iter::from_fn(|| output.try_recv().ok()).collect();
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, ExecutionEvent::Account(_)))
                .count(),
            1
        );
        assert!(native_dispatch(events).is_empty());
        assert!(
            harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected()
        );
        assert_eq!(native_balance(&harness), balance);
        assert_eq!(peer.batches.writes.lock().unwrap().len(), 0);
        assert_eq!(peer.submissions.writes.lock().unwrap().len(), 0);
        peer.balance_gate
            .add_permits(tokio::sync::Semaphore::MAX_PERMITS);
        peer.batches.ack_gate.add_permits(1);

        let orders = [
            native_order_builder(&harness, "recovered-buy", OrderSide::Buy)
                .quantity(Quantity::from("0.01"))
                .build(),
            native_order_builder(&harness, "recovered-sell", OrderSide::Sell)
                .quantity(Quantity::from("0.01"))
                .build(),
        ];

        native_list(&harness, &orders);
        native_wait(&mut output, || {
            orders.iter().all(|order| {
                native_status(&harness, order.client_order_id()) == OrderStatus::Accepted
            }) && harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected()
        })
        .await;

        let balance = native_balance(&harness);
        assert_eq!(balance.total.as_decimal(), dec("1.000100"));
        assert_eq!(balance.locked.as_decimal(), dec("0.010000"));
        assert_eq!(balance.free.as_decimal(), dec("0.990100"));
        let writes = peer.batches.writes.lock().unwrap().clone();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].1["orders"][0]["client_order_id"], "recovered-buy");
        assert_eq!(
            writes[0].1["orders"][1]["client_order_id"],
            "recovered-sell"
        );
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[rstest]
#[case::wire(true, false)]
#[case::fallback(false, false)]
#[case::unplanned(true, true)]
#[tokio::test]
async fn native_recovery_rechecks_locally_denied_identities(
    #[case] wire_id: bool,
    #[case] unplanned: bool,
) {
    tokio::time::timeout(Duration::from_secs(20), async {
        let peer = Peer::with_timeout(None, 10).await;
        peer.balance.lock().unwrap()["balance_dollars"] = "5.000100".into();
        resting_bootstrap(&peer, &bootstrap_instrument());
        {
            let mut rows = peer.orders.lock().unwrap();
            rows["orders"][0]["order_id"] = "preload-order".into();
            rows["orders"][0]["remaining_count_fp"] = "0.01".into();
            rows["orders"][0]["initial_count_fp"] = "0.01".into();
        }

        let (harness, mut output, _data) = native_consumer(&peer).await;
        let started = peer.cutoff_read.notified();
        peer.cutoff_gate
            .forget_permits(peer.cutoff_gate.available_permits());
        started.await;
        native_dispatch(std::iter::from_fn(|| output.try_recv().ok()));
        {
            let mut rows = peer.orders.lock().unwrap();
            let mut source = rows["orders"][0].clone();
            source["order_id"] = "collision".into();
            source["client_order_id"] = if wire_id { "collision" } else { "" }.into();
            if unplanned {
                source["status"] = "canceled".into();
                source["remaining_count_fp"] = "0.00".into();
                source["last_update_time"] = jiff::Timestamp::now().to_string().into();
                let mut resting = source.clone();
                resting["order_id"] = "later-order".into();
                resting["client_order_id"] = "later-client".into();
                resting["status"] = "resting".into();
                resting["remaining_count_fp"] = "0.01".into();
                rows["orders"].as_array_mut().unwrap().push(resting);
            }

            rows["orders"].as_array_mut().unwrap().push(source);
        }

        // The pass collects the collision rows, then holds at its closing balance read
        peer.balance_gate
            .forget_permits(peer.balance_gate.available_permits());
        let reads = peer.balance_reads.load(Ordering::SeqCst);
        peer.cutoff_gate.add_permits(1);
        wait_until_async(
            || async { peer.balance_reads.load(Ordering::SeqCst) > reads },
            Duration::from_secs(10),
        )
        .await;
        let collision = native_order_builder(&harness, "collision", OrderSide::Buy)
            .kind(OrderType::Market)
            .build();
        native_submit(&harness, &collision, None);
        native_wait(&mut output, || {
            native_status(&harness, collision.client_order_id()) == OrderStatus::Denied
        })
        .await;

        let reads = peer.balance_reads.load(Ordering::SeqCst);
        peer.balance_gate.add_permits(1);
        wait_until_async(
            || async { peer.balance_reads.load(Ordering::SeqCst) > reads },
            Duration::from_secs(10),
        )
        .await;
        assert!(output.try_recv().is_err());
        assert_eq!(
            native_status(&harness, collision.client_order_id()),
            OrderStatus::Denied
        );
        assert!(
            !harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected()
        );
        let balance = native_balance(&harness);
        assert_eq!(balance.total.as_decimal(), dec("5.000100"));
        assert_eq!(balance.locked.as_decimal(), dec("0.006001"));
        assert_eq!(balance.free.as_decimal(), dec("4.994099"));
        assert_eq!(peer.batches.writes.lock().unwrap().len(), 0);
        assert_eq!(peer.submissions.writes.lock().unwrap().len(), 0);
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[rstest]
#[case("linked")]
#[case("bracket")]
#[case("type")]
#[case("grid")]
#[tokio::test]
async fn native_batch_list_validates_every_child_before_dispatch(#[case] invalid: &str) {
    tokio::time::timeout(Duration::from_secs(12), async {
        let peer = Peer::new(None).await;
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let valid = native_order_builder(&harness, "valid-child", OrderSide::Buy)
            .quantity(Quantity::from("0.10"))
            .build();
        let mut builder = native_order_builder(&harness, "invalid-child", OrderSide::Buy);
        builder.quantity(Quantity::from("0.20"));

        match invalid {
            "linked" => {
                builder.parent_order_id("valid-child".into());
            }
            "bracket" => {
                builder
                    .contingency_type(ContingencyType::Oto)
                    .order_list_id("BATCH-LIST".into())
                    .linked_order_ids(vec!["valid-child".into()]);
            }
            "type" => {
                builder.kind(OrderType::Market);
            }
            "grid" => {
                builder.price(Price::from("0.6001"));
            }
            _ => {}
        }

        let orders = [valid, builder.build()];
        native_list(&harness, &orders);
        let events = tokio::select! {
            events = native_wait(&mut output, || {
            orders.iter().all(|order| {
                harness
                    .cache()
                    .borrow()
                    .order(&order.client_order_id())
                    .unwrap()
                    .is_closed()
            })
        })
         => events,
            () = peer.batches.written.notified() => panic!("Invalid order list reached the venue"),
        };

        for order in &orders {
            assert_eq!(
                native_status(&harness, order.client_order_id()),
                OrderStatus::Denied
            );
        }

        if matches!(invalid, "linked" | "bracket" | "type") {
            let reason = events
                .iter()
                .find_map(|event| match event {
                    OrderEventAny::Denied(event)
                        if event.client_order_id == orders[0].client_order_id() =>
                    {
                        Some(event.reason)
                    }
                    _ => None,
                })
                .unwrap();

            assert_eq!(
                reason.as_str(),
                "VALIDATION_FAILED: Kalshi order-list child failed validation"
            );
        }

        assert_eq!(peer.batches.writes.lock().unwrap().len(), 0);
        assert_eq!(peer.submissions.writes.lock().unwrap().len(), 0);
        assert_eq!(native_balance(&harness).locked.as_decimal(), Decimal::ZERO);
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, OrderEventAny::Accepted(_)))
                .count(),
            0
        );
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[rstest]
#[case("unknown", false)]
#[case("unknown", true)]
#[case("whole-reject", false)]
#[case("whole-reject", true)]
#[case("permission_denied", false)]
#[case("permission_denied", true)]
#[case("duplicate_client_order_id", false)]
#[case("not_found", true)]
#[case("error-identity", false)]
#[tokio::test]
async fn native_batch_ambiguity_retains_each_child_until_authority(
    #[case] mode: &str,
    #[case] cancel: bool,
) {
    tokio::time::timeout(Duration::from_secs(30), async {
        let peer = Peer::new(None).await;
        peer.batches.ack_gate.add_permits(2);
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let orders: Vec<_> = (0..2)
            .map(|i| {
                native_order_builder(&harness, &format!("unknown-{i}"), OrderSide::Buy)
                    .quantity(Quantity::from("0.10"))
                    .build()
            })
            .collect();

        if cancel {
            native_list(&harness, &orders);
            native_wait(&mut output, || {
                orders.iter().all(|order| {
                    native_status(&harness, order.client_order_id()) == OrderStatus::Accepted
                }) && harness
                    .exec_engine()
                    .borrow()
                    .get_client(&harness.client_id())
                    .unwrap()
                    .is_connected()
            })
            .await;
        }

        *peer.batches.mode.lock().unwrap() = mode.into();
        let reads = peer.balance_reads.load(Ordering::SeqCst);

        let command = if cancel {
            Some(native_cancel_batch(&harness, &orders))
        } else {
            native_list(&harness, &orders);
            None
        };

        let expected = if cancel {
            OrderStatus::PendingCancel
        } else {
            OrderStatus::Submitted
        };

        let expected_writes = if cancel { 2 } else { 1 };
        while peer.batches.writes.lock().unwrap().len() < expected_writes {
            peer.batches.written.notified().await;
        }

        let events = native_wait(&mut output, || {
            peer.balance_reads.load(Ordering::SeqCst) > reads
                && orders
                    .iter()
                    .all(|order| native_status(&harness, order.client_order_id()) == expected)
        })
        .await;

        assert!(events.iter().all(|event| !matches!(
            event,
            OrderEventAny::Rejected(_)
                | OrderEventAny::CancelRejected(_)
                | OrderEventAny::Canceled(_)
        )));
        assert_eq!(native_balance(&harness).locked.as_decimal(), dec("0.12"));
        batch_authority(&peer, cancel);

        native_refresh(&harness);

        let recovered_status = if cancel {
            OrderStatus::Canceled
        } else {
            OrderStatus::Accepted
        };

        let recovered = native_wait(&mut output, || {
            let ready = harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected();
            orders
                .iter()
                .all(|order| native_status(&harness, order.client_order_id()) == recovered_status)
                && ready
        })
        .await;

        assert_eq!(
            recovered
                .iter()
                .filter(|event| matches!(event, OrderEventAny::Canceled(_)))
                .count(),
            if cancel { 2 } else { 0 }
        );

        if let Some(command) = command {
            harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .batch_cancel_orders(command)
                .unwrap();
        }

        assert_eq!(peer.batches.writes.lock().unwrap().len(), expected_writes);
        assert_eq!(
            native_balance(&harness).locked.as_decimal(),
            if cancel { Decimal::ZERO } else { dec("0.12") }
        );
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

fn native_scope_peers(harness: &ExecutionHarness, strategy: StrategyId) -> Vec<OrderAny> {
    let mut decoys = Vec::new();

    for kind in ["strategy", "instrument", "account", "client"] {
        let mut order = native_order_builder(harness, &format!("peer-{kind}"), OrderSide::Buy)
            .strategy_id(if kind == "strategy" {
                StrategyId::from("OTHER-001")
            } else {
                strategy
            })
            .instrument_id(if kind == "instrument" {
                "OTHER-MARKET.KALSHI".into()
            } else {
                harness.instrument_id()
            })
            .quantity(Quantity::from("0.17"))
            .build();

        order
            .apply(OrderEventAny::Accepted(OrderAccepted::new(
                order.trader_id(),
                order.strategy_id(),
                order.instrument_id(),
                order.client_order_id(),
                VenueOrderId::from(format!("venue-{kind}").as_str()),
                if kind == "account" {
                    AccountId::from("KALSHI-OTHER")
                } else {
                    harness.account_id()
                },
                UUID4::new(),
                UnixNanos::from(1),
                UnixNanos::from(1),
                false,
                None,
            )))
            .unwrap();

        harness
            .cache()
            .borrow_mut()
            .add_order(
                order.clone(),
                None,
                Some(if kind == "client" {
                    "OTHER".into()
                } else {
                    harness.client_id()
                }),
                false,
            )
            .unwrap();

        decoys.push(order);
    }

    decoys
}

fn batch_authority(peer: &Peer, cancel: bool) {
    let fixtures: Value =
        serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();

    if cancel {
        let mut rows = peer.orders.lock().unwrap();
        for row in rows["orders"].as_array_mut().unwrap() {
            row["status"] = "canceled".into();
            row["remaining_count_fp"] = "0.00".into();
            row["last_update_time"] = jiff::Timestamp::now().to_string().into();
        }
    } else {
        let request = peer.batches.writes.lock().unwrap()[0].1.clone();
        for (i, child) in request["orders"].as_array().unwrap().iter().enumerate() {
            if peer.orders.lock().unwrap()["orders"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["client_order_id"] == child["client_order_id"])
            {
                continue;
            }

            SubmissionPeer::create(
                child,
                &fixtures,
                &peer.orders,
                "resting",
                &format!("recovered-{i}"),
            );
        }
    }
}

fn native_refresh(harness: &ExecutionHarness) {
    let cmd = QueryAccount::new(
        harness.trader_id(),
        Some(harness.client_id()),
        harness.account_id(),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    harness
        .exec_engine()
        .borrow()
        .get_client(&harness.client_id())
        .unwrap()
        .query_account(cmd)
        .unwrap();
}

#[rstest]
#[tokio::test]
async fn native_batch_partial_application_keeps_the_other_child_unresolved(
    #[values(false, true)] cancel: bool,
) {
    tokio::time::timeout(Duration::from_secs(30), async {
        let peer = Peer::new(None).await;
        peer.batches.ack_gate.add_permits(2);
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let orders: Vec<_> = (0..2)
            .map(|i| {
                native_order_builder(&harness, &format!("partial-{i}"), OrderSide::Buy)
                    .quantity(Quantity::from("0.10"))
                    .build()
            })
            .collect();

        if cancel {
            native_list(&harness, &orders);
            native_wait(&mut output, || {
                orders.iter().all(|order| {
                    native_status(&harness, order.client_order_id()) == OrderStatus::Accepted
                }) && harness
                    .exec_engine()
                    .borrow()
                    .get_client(&harness.client_id())
                    .unwrap()
                    .is_connected()
            })
            .await;
        }

        *peer.batches.mode.lock().unwrap() = "partial-unknown".into();

        if cancel {
            native_cancel_batch(&harness, &orders);
        } else {
            native_list(&harness, &orders);
        }

        let resolved = if cancel {
            OrderStatus::Canceled
        } else {
            OrderStatus::Accepted
        };

        let pending = if cancel {
            OrderStatus::PendingCancel
        } else {
            OrderStatus::Submitted
        };

        let held = if cancel { dec("0.06") } else { dec("0.12") };

        let events = native_wait(&mut output, || {
            native_status(&harness, orders[0].client_order_id()) == resolved
                && native_status(&harness, orders[1].client_order_id()) == pending
                && native_balance(&harness).locked.as_decimal() == held
        })
        .await;

        assert!(events.iter().all(|event| !matches!(
            event,
            OrderEventAny::Rejected(_) | OrderEventAny::CancelRejected(_)
        )));
        assert_eq!(
            native_status(&harness, orders[1].client_order_id()),
            pending
        );
        assert_eq!(native_balance(&harness).locked.as_decimal(), held);

        if cancel {
            assert!(
                !harness
                    .exec_engine()
                    .borrow()
                    .get_client(&harness.client_id())
                    .unwrap()
                    .is_connected()
            );
        }

        batch_authority(&peer, cancel);
        native_refresh(&harness);
        native_wait(&mut output, || {
            let ready = harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected();
            orders
                .iter()
                .all(|order| native_status(&harness, order.client_order_id()) == resolved)
                && ready
        })
        .await;

        assert_eq!(
            peer.batches.writes.lock().unwrap().len(),
            if cancel { 2 } else { 1 }
        );
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn native_batch_cancel_all_replay_preserves_later_orders() {
    tokio::time::timeout(Duration::from_secs(26), async {
        let peer = Peer::new(None).await;
        peer.submissions.ack_gate.add_permits(3);
        peer.batches.ack_gate.add_permits(3);
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let original = native_order_builder(&harness, "root-original", OrderSide::Buy)
            .quantity(Quantity::from("0.10"))
            .build();
        native_submit(&harness, &original, None);
        native_wait(&mut output, || {
            native_status(&harness, original.client_order_id()) == OrderStatus::Accepted
                && harness
                    .exec_engine()
                    .borrow()
                    .get_client(&harness.client_id())
                    .unwrap()
                    .is_connected()
        })
        .await;

        let command = native_cancel_all(&harness, original.strategy_id(), None);
        native_wait(&mut output, || {
            let ready = harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected();
            native_status(&harness, original.client_order_id()) == OrderStatus::Canceled && ready
        })
        .await;

        let later = native_order_builder(&harness, "root-later", OrderSide::Buy)
            .quantity(Quantity::from("0.10"))
            .build();
        let sentinel = native_order_builder(&harness, "root-sentinel", OrderSide::Buy)
            .strategy_id("SENTINEL-001".into())
            .quantity(Quantity::from("0.10"))
            .build();

        for order in [&later, &sentinel] {
            native_submit(&harness, order, None);
            native_wait(&mut output, || {
                native_status(&harness, order.client_order_id()) == OrderStatus::Accepted
                    && harness
                        .exec_engine()
                        .borrow()
                        .get_client(&harness.client_id())
                        .unwrap()
                        .is_connected()
            })
            .await;
        }

        harness
            .exec_engine()
            .borrow()
            .execute(TradingCommand::CancelAllOrders(command));
        native_cancel_all(&harness, sentinel.strategy_id(), None);
        native_wait(&mut output, || {
            let ready = harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected();
            native_status(&harness, sentinel.client_order_id()) == OrderStatus::Canceled && ready
        })
        .await;

        assert_eq!(
            native_status(&harness, later.client_order_id()),
            OrderStatus::Accepted
        );
        assert_eq!(peer.batches.writes.lock().unwrap().len(), 2);
        assert_eq!(
            peer.batches.writes.lock().unwrap()[1].1["orders"][0]["order_id"],
            "native-3"
        );
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[rstest]
#[case(false)]
#[case(true)]
#[tokio::test]
async fn native_batch_stop_preserves_dispatch_evidence(#[case] dispatched: bool) {
    tokio::time::timeout(Duration::from_secs(18), async {
        let peer = Peer::new(None).await;
        peer.batches.ack_gate.add_permits(1);
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let orders: Vec<_> = (0..2)
            .map(|i| {
                native_order_builder(&harness, &format!("stop-{i}"), OrderSide::Buy)
                    .quantity(Quantity::from("0.10"))
                    .build()
            })
            .collect();

        native_list(&harness, &orders);
        native_wait(&mut output, || {
            orders.iter().all(|order| {
                native_status(&harness, order.client_order_id()) == OrderStatus::Accepted
            }) && harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected()
        })
        .await;

        *peer.batches.mode.lock().unwrap() = "unknown".into();
        native_cancel_batch(&harness, &orders);

        if dispatched {
            while peer.batches.writes.lock().unwrap().len() < 2 {
                peer.batches.written.notified().await;
            }
        }

        harness
            .exec_engine()
            .borrow_mut()
            .get_client_adapter_mut(&harness.client_id())
            .unwrap()
            .stop()
            .unwrap();
        native_disconnect(&harness).await;
        let events = native_dispatch(std::iter::from_fn(|| output.try_recv().ok()));
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, OrderEventAny::CancelDenied(_)))
                .count(),
            if dispatched { 0 } else { 2 }
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, OrderEventAny::Canceled(_)))
                .count(),
            0
        );

        for order in &orders {
            assert_eq!(
                native_status(&harness, order.client_order_id()),
                if dispatched {
                    OrderStatus::PendingCancel
                } else {
                    OrderStatus::Accepted
                }
            );
        }

        assert_eq!(
            peer.batches.writes.lock().unwrap().len(),
            if dispatched { 2 } else { 1 }
        );
        peer.batches.ack_gate.add_permits(1);
    })
    .await
    .unwrap();
}

#[rstest]
#[tokio::test]
async fn native_batch_ambiguity_stops_unsent_chunks(#[values(false, true)] cancel: bool) {
    tokio::time::timeout(Duration::from_secs(18), async {
        let peer = Peer::new(None).await;
        peer.limits.lock().unwrap()["write"]["bucket_capacity"] = 33.into();
        let cost =
            serde_json::from_str::<Value>(include_str!("../../test_data/rest_responses.json"))
                .unwrap()["batch_cancel_cost"]
                .clone();
        peer.costs.lock().unwrap()["endpoint_costs"]
            .as_array_mut()
            .unwrap()
            .push(cost);
        peer.batches.ack_gate.add_permits(4);
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let orders: Vec<_> = (0..5)
            .map(|i| {
                native_order_builder(&harness, &format!("tail-{i}"), OrderSide::Buy)
                    .quantity(Quantity::from("0.10"))
                    .build()
            })
            .collect();

        if cancel {
            native_list(&harness, &orders);
            native_wait(&mut output, || {
                orders.iter().all(|order| {
                    native_status(&harness, order.client_order_id()) == OrderStatus::Accepted
                }) && harness
                    .exec_engine()
                    .borrow()
                    .get_client(&harness.client_id())
                    .unwrap()
                    .is_connected()
            })
            .await;
        }

        *peer.batches.mode.lock().unwrap() = "unknown".into();

        if cancel {
            native_cancel_batch(&harness, &orders);
        } else {
            native_list(&harness, &orders);
        }

        let split = if cancel { 2 } else { 3 };

        let pending = if cancel {
            OrderStatus::PendingCancel
        } else {
            OrderStatus::Submitted
        };

        let unsent = if cancel {
            OrderStatus::Accepted
        } else {
            OrderStatus::Rejected
        };

        let expected: Vec<_> = (0..5)
            .map(|i| if i < split { pending } else { unsent })
            .collect();

        let events = native_wait(&mut output, || {
            orders
                .iter()
                .zip(&expected)
                .all(|(order, status)| native_status(&harness, order.client_order_id()) == *status)
        })
        .await;

        assert_eq!(
            peer.batches.writes.lock().unwrap().len(),
            if cancel { 3 } else { 1 }
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(
                    event,
                    OrderEventAny::Rejected(_) | OrderEventAny::CancelDenied(_)
                ))
                .count(),
            5 - split
        );
        assert_unsent_outcomes(&events, &orders[split..]);
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

fn assert_unsent_outcomes(events: &[OrderEventAny], orders: &[OrderAny]) {
    for order in orders {
        let event = events
            .iter()
            .find(|event| {
                event.client_order_id() == order.client_order_id()
                    && matches!(
                        event,
                        OrderEventAny::Rejected(_) | OrderEventAny::CancelDenied(_)
                    )
            })
            .unwrap();

        match event {
            OrderEventAny::Rejected(event) => {
                assert_eq!(event.reason.as_str(), "Order was not sent");
            }
            OrderEventAny::CancelDenied(event) => assert_eq!(
                event.reason.as_str(),
                "VALIDATION_FAILED: Order was not sent"
            ),
            _ => panic!("expected an unsent command outcome"),
        }
    }
}

#[tokio::test]
async fn native_batch_later_chunks_survive_private_notices() {
    tokio::time::timeout(Duration::from_secs(25), async {
        // The held acknowledgement outlives the default two-second HTTP timeout
        let peer = Peer::with_timeout(None, 10).await;
        peer.limits.lock().unwrap()["write"]["bucket_capacity"] = 33.into();
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let orders: Vec<_> = (0..4)
            .map(|i| {
                native_order_builder(&harness, &format!("notice-chunk-{i}"), OrderSide::Buy)
                    .quantity(Quantity::from("0.10"))
                    .build()
            })
            .collect();

        let session = harness
            .cache()
            .borrow()
            .account(&harness.account_id())
            .unwrap()
            .last_event()
            .unwrap()
            .info;
        native_list(&harness, &orders);

        while peer.batches.writes.lock().unwrap().is_empty() {
            peer.batches.written.notified().await;
        }

        let notification =
            serde_json::from_str::<Value>(include_str!("../../test_data/websocket_messages.json"))
                .unwrap()["order_batch"]
                .clone();
        *peer.notification.lock().unwrap() = Some(notification);
        peer.notification_ready.notify_one();
        native_wait(&mut output, || {
            let ready = harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected();
            harness
                .cache()
                .borrow()
                .account(&harness.account_id())
                .unwrap()
                .last_event()
                .unwrap()
                .info
                != session
                && ready
        })
        .await;

        assert_eq!(peer.batches.writes.lock().unwrap().len(), 1);
        peer.batches.ack_gate.add_permits(2);

        let events = native_wait(&mut output, || {
            let ready = harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected();
            orders.iter().all(|order| {
                native_status(&harness, order.client_order_id()) == OrderStatus::Accepted
                    || harness
                        .cache()
                        .borrow()
                        .order(&order.client_order_id())
                        .unwrap()
                        .is_closed()
            }) && ready
        })
        .await;

        for order in &orders {
            assert_eq!(
                native_status(&harness, order.client_order_id()),
                OrderStatus::Accepted
            );
        }

        assert!(
            events
                .iter()
                .all(|event| !matches!(event, OrderEventAny::Rejected(_)))
        );
        assert_eq!(
            peer.batches
                .writes
                .lock()
                .unwrap()
                .iter()
                .map(|(_, body)| body["orders"].as_array().unwrap().len())
                .collect::<Vec<_>>(),
            vec![3, 1]
        );
        assert_eq!(native_balance(&harness).locked.as_decimal(), dec("0.24"));
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn native_batch_cancel_all_progresses_while_one_submission_is_unknown() {
    tokio::time::timeout(Duration::from_secs(50), async {
        let peer = Peer::new(None).await;
        peer.batches.ack_gate.add_permits(3);
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let orders: Vec<_> = (0..2)
            .map(|i| {
                native_order_builder(&harness, &format!("known-{i}"), OrderSide::Buy)
                    .quantity(Quantity::from("0.10"))
                    .build()
            })
            .collect();

        native_list(&harness, &orders);
        native_wait(&mut output, || {
            let ready = harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected();
            orders.iter().all(|order| {
                native_status(&harness, order.client_order_id()) == OrderStatus::Accepted
            }) && ready
        })
        .await;

        let pending = native_order_builder(&harness, "unknown-selected", OrderSide::Buy)
            .quantity(Quantity::from("0.10"))
            .build();
        *peer.submissions.outcome.lock().unwrap() = "unknown".into();
        peer.submissions.ack_gate.add_permits(1);
        native_submit(&harness, &pending, None);
        peer.submissions.written.notified().await;
        native_wait(&mut output, || {
            let ready = harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected();
            native_status(&harness, pending.client_order_id()) == OrderStatus::Submitted && ready
        })
        .await;

        native_cancel_all(&harness, pending.strategy_id(), None);
        let events = native_wait(&mut output, || {
            let ready = harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected();
            orders.iter().all(|order| {
                native_status(&harness, order.client_order_id()) == OrderStatus::Canceled
            }) && ready
        })
        .await;

        assert_eq!(
            native_status(&harness, pending.client_order_id()),
            OrderStatus::Submitted
        );
        assert_eq!(peer.batches.writes.lock().unwrap().len(), 2);
        assert_eq!(native_balance(&harness).locked.as_decimal(), dec("0.06"));
        assert!(
            events
                .iter()
                .all(|event| !matches!(event, OrderEventAny::CancelRejected(_)))
        );
        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let request = peer.submissions.writes.lock().unwrap()[0].clone();
        SubmissionPeer::create(&request, &fixtures, &peer.orders, "resting", "late-owned");
        native_refresh(&harness);
        native_wait(&mut output, || {
            let ready = harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected();
            native_status(&harness, pending.client_order_id()) == OrderStatus::Canceled && ready
        })
        .await;

        assert_eq!(peer.batches.writes.lock().unwrap().len(), 3);
        assert_eq!(
            peer.batches.writes.lock().unwrap()[2].1["orders"][0]["order_id"],
            "late-owned"
        );
        assert_eq!(native_balance(&harness).locked.as_decimal(), Decimal::ZERO);
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn native_batch_mixed_instruments_preserve_other_owned_orders() {
    tokio::time::timeout(Duration::from_secs(35), async {
        let peer = Peer::new(None).await;
        peer.batches.ack_gate.add_permits(3);
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let mut market: Market =
            serde_json::from_value(peer.market.lock().unwrap().clone()).unwrap();
        market.ticker = "OTHER-MARKET".into();
        let definitions: Value =
            serde_json::from_str(include_str!("../../test_data/instruments.json")).unwrap();
        let mut event: Event =
            serde_json::from_value(definitions["definitions"]["live"]["event"].clone()).unwrap();
        event.exchange_index = Field::Value(3);
        let other = parse_instrument(&market, &event, UnixNanos::from(1)).unwrap();
        peer.market_overrides
            .lock()
            .unwrap()
            .insert(market.ticker.clone(), serde_json::to_value(market).unwrap());
        harness
            .cache()
            .borrow_mut()
            .add_instrument(other.clone().into())
            .unwrap();

        let orders = [
            native_order_builder(&harness, "instrument-primary", OrderSide::Buy)
                .quantity(Quantity::from("0.10"))
                .build(),
            native_order_builder(&harness, "instrument-other", OrderSide::Buy)
                .instrument_id(other.id)
                .quantity(Quantity::from("0.20"))
                .build(),
        ];

        native_list(&harness, &orders);
        native_wait(&mut output, || {
            let ready = harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected();
            orders.iter().all(|order| {
                native_status(&harness, order.client_order_id()) == OrderStatus::Accepted
            }) && ready
        })
        .await;

        let original = peer.orders.lock().unwrap()["orders"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["ticker"] == "OTHER-MARKET")
            .unwrap()
            .clone();
        native_cancel_all(&harness, orders[0].strategy_id(), Some(OrderSide::Buy));
        native_wait(&mut output, || {
            let ready = harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected();
            native_status(&harness, orders[0].client_order_id()) == OrderStatus::Canceled && ready
        })
        .await;

        assert_eq!(
            native_status(&harness, orders[1].client_order_id()),
            OrderStatus::Accepted
        );
        assert_eq!(native_balance(&harness).locked.as_decimal(), dec("0.12"));
        assert_eq!(peer.batches.writes.lock().unwrap().len(), 2);
        assert_eq!(
            peer.batches.writes.lock().unwrap()[1].1["orders"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            peer.batches.writes.lock().unwrap()[1].1["orders"][0]["order_id"],
            "batch-1-0"
        );
        assert_eq!(
            *peer.orders.lock().unwrap()["orders"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["ticker"] == "OTHER-MARKET")
                .unwrap(),
            original
        );
        native_cancel_batch(&harness, &orders[1..]);
        native_wait(&mut output, || {
            let ready = harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected();
            native_status(&harness, orders[1].client_order_id()) == OrderStatus::Canceled && ready
        })
        .await;

        assert_eq!(native_balance(&harness).locked.as_decimal(), Decimal::ZERO);
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[rstest]
#[case::partially_closed(false)]
#[case::fully_closed(true)]
#[tokio::test]
async fn native_batch_cancel_all_skips_targets_closed_between_chunks(#[case] fully_closed: bool) {
    tokio::time::timeout(Duration::from_secs(40), async {
        let peer = Peer::with_timeout(None, 10).await;
        peer.limits.lock().unwrap()["write"]["bucket_capacity"] = 33.into();
        let cost =
            serde_json::from_str::<Value>(include_str!("../../test_data/rest_responses.json"))
                .unwrap()["batch_cancel_cost"]
                .clone();
        peer.costs.lock().unwrap()["endpoint_costs"]
            .as_array_mut()
            .unwrap()
            .push(cost);
        peer.batches.ack_gate.add_permits(2);
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let orders: Vec<_> = (0..5)
            .map(|i| {
                native_order_builder(&harness, &format!("closing-target-{i}"), OrderSide::Buy)
                    .quantity(Quantity::from("0.10"))
                    .build()
            })
            .collect();

        native_list(&harness, &orders);
        native_wait(&mut output, || {
            let ready = harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected();
            orders.iter().all(|order| {
                native_status(&harness, order.client_order_id()) == OrderStatus::Accepted
            }) && ready
        })
        .await;

        native_cancel_all(&harness, orders[0].strategy_id(), Some(OrderSide::Buy));

        while peer.batches.writes.lock().unwrap().len() < 3 {
            peer.batches.written.notified().await;
        }

        let filled_id = orders[2].client_order_id();
        native_fill_for_order(&peer, filled_id.as_str(), "0.10", true);
        if fully_closed {
            let mut rows = peer.orders.lock().unwrap();
            let row = rows["orders"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|row| row["client_order_id"] == orders[3].client_order_id().as_str())
                .unwrap();
            row["status"] = "canceled".into();
            row["remaining_count_fp"] = "0.00".into();
            row["last_update_time"] = jiff::Timestamp::now().to_string().into();
        }

        let mut events = native_wait(&mut output, || {
            let ready = harness
                .exec_engine()
                .borrow()
                .get_client(&harness.client_id())
                .unwrap()
                .is_connected();
            native_status(&harness, filled_id) == OrderStatus::Filled
                && (!fully_closed
                    || native_status(&harness, orders[3].client_order_id())
                        == OrderStatus::Canceled)
                && ready
        })
        .await;

        assert_eq!(peer.batches.writes.lock().unwrap().len(), 3);
        peer.batches.ack_gate.add_permits(3);
        events.extend(
            native_wait(&mut output, || {
                let ready = harness
                    .exec_engine()
                    .borrow()
                    .get_client(&harness.client_id())
                    .unwrap()
                    .is_connected();
                orders.iter().enumerate().all(|(i, order)| {
                    native_status(&harness, order.client_order_id())
                        == if i == 2 {
                            OrderStatus::Filled
                        } else {
                            OrderStatus::Canceled
                        }
                }) && ready
            })
            .await,
        );

        let writes = peer.batches.writes.lock().unwrap().clone();
        let requested: Vec<_> = writes[2..]
            .iter()
            .flat_map(|(_, request)| request["orders"].as_array().unwrap())
            .map(|row| row["order_id"].as_str().unwrap().to_owned())
            .collect();

        let expected: Vec<_> = orders
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != 2 && (!fully_closed || *i != 3))
            .map(|(_, order)| {
                harness
                    .cache()
                    .borrow()
                    .order(&order.client_order_id())
                    .unwrap()
                    .venue_order_id()
                    .unwrap()
                    .to_string()
            })
            .collect();

        assert_eq!(requested, expected);
        assert_eq!(writes.len(), if fully_closed { 4 } else { 5 });
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, OrderEventAny::Filled(_)))
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, OrderEventAny::Canceled(_)))
                .count(),
            4
        );
        assert!(
            events
                .iter()
                .all(|event| !matches!(event, OrderEventAny::CancelRejected(_)))
        );
        assert_eq!(
            harness
                .cache()
                .borrow()
                .order(&filled_id)
                .unwrap()
                .filled_qty(),
            Quantity::from("0.10")
        );
        assert_eq!(native_balance(&harness).locked.as_decimal(), Decimal::ZERO);
        native_disconnect(&harness).await;
    })
    .await
    .unwrap();
}

#[allow(
    clippy::await_holding_refcell_ref,
    reason = "report collection borrows the registered execution client"
)]
#[tokio::test]
async fn conformance_schedule_preserves_order_totals_reports_and_teardown() {
    tokio::time::timeout(Duration::from_secs(25), async {
        let mut data_peer = crate::data_peer::Peer::new().await;
        let id = parse_instrument_id("KXBTC15M-26OCT162345-45").unwrap();
        let (data_sender, mut data_events) = tokio::sync::mpsc::unbounded_channel();
        let mut data_client = KalshiDataClient::new(
            *KALSHI_CLIENT_ID,
            data_peer.config.clone(),
            vec![id],
            data_sender.into(),
        )
        .unwrap();

        data_client.connect().await.unwrap();

        let DataEvent::Data(Data::Instrument(instrument)) = data_events.recv().await.unwrap()
        else {
            panic!("expected bootstrap definition");
        };

        let InstrumentAny::BinaryOption(instrument) = *instrument else {
            panic!("expected binary option");
        };

        assert_eq!(instrument.id, id);
        let lifecycle = data_peer.command().await;
        assert_eq!(lifecycle["cmd"], "subscribe");
        assert_eq!(lifecycle["params"]["channels"][0], "market_lifecycle_v2");

        data_client
            .subscribe_quotes(SubscribeQuotes::new(
                id,
                Some(*KALSHI_CLIENT_ID),
                None,
                UUID4::new(),
                UnixNanos::from(2),
                None,
                None,
            ))
            .unwrap();
        let quotes = data_peer.command().await;
        assert_eq!(quotes["params"]["channels"][0], "ticker");
        data_peer.emit("ticker", id, false);

        let DataEvent::Data(Data::Quote(tick)) = data_events.recv().await.unwrap() else {
            panic!("expected quote");
        };

        assert_eq!(tick.instrument_id, id);
        assert_eq!(tick.bid_price.as_decimal(), dec("0.123456"));
        assert_eq!(tick.ask_price.as_decimal(), dec("0.789123"));
        assert_eq!(tick.bid_size.as_decimal(), dec("3.25"));
        assert_eq!(tick.ask_size.as_decimal(), dec("6.75"));
        assert_eq!(tick.ts_event, UnixNanos::from(1_700_000_123_789_000_000));

        let mut checker = BookStreamChecker::new(BookType::L2_MBP, true);
        checker.open(id);
        data_client
            .subscribe_book_deltas(SubscribeBookDeltas::new(
                id,
                BookType::L2_MBP,
                Some(*KALSHI_CLIENT_ID),
                None,
                UUID4::new(),
                UnixNanos::from(3),
                None,
                true,
                None,
                None,
            ))
            .unwrap();
        let books = data_peer.command().await;
        assert_eq!(books["cmd"], "subscribe");
        assert_eq!(books["params"]["use_yes_price"], true);

        let DataEvent::Data(Data::BookDeltas(batch)) = data_events.recv().await.unwrap() else {
            panic!("expected book snapshot");
        };

        checker.apply(&batch).unwrap();
        let (bids, asks) = book_oracle();
        checker.verify(id, 100, &bids, &asks).unwrap();
        let mut frame =
            serde_json::from_str::<Value>(include_str!("../../test_data/websocket_messages.json"))
                .unwrap()["stale_book_delta"]
                .clone();
        frame["msg"]["market_ticker"] = serde_json::json!(id.symbol.as_str());
        data_peer.actions.send(("raw".into(), frame)).unwrap();
        data_peer.emit("ticker", id, false);

        let DataEvent::Data(Data::Quote(tick)) = data_events.recv().await.unwrap() else {
            panic!("expected quote after the ignored stale frame");
        };

        assert_eq!(tick.instrument_id, id);
        assert!(data_events.try_recv().is_err());

        let peer = Peer::with_timeout(None, 10).await;
        let (harness, mut output, _data) = native_consumer(&peer).await;
        let order = native_order(&harness, "conformance-limit", OrderSide::Buy, false);
        native_submit(&harness, &order, None);
        peer.submissions.written.notified().await;
        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let now = jiff::Timestamp::now();
        let mut source = peer.orders.lock().unwrap()["orders"][0].clone();
        source["status"] = "executed".into();
        source["fill_count_fp"] = "1.25".into();
        source["remaining_count_fp"] = "0.00".into();
        source["last_update_time"] = now.to_string().into();
        source["taker_fees_dollars"] = "0.000100".into();
        let mut fill = fixtures["fills"]["fills"][0].clone();
        fill["order_id"] = source["order_id"].clone();
        fill["ticker"] = source["ticker"].clone();
        fill["market_ticker"] = source["ticker"].clone();
        fill["outcome_side"] = source["outcome_side"].clone();
        fill["book_side"] = source["book_side"].clone();
        fill["count_fp"] = "1.25".into();
        fill["yes_price_dollars"] = "0.600000".into();
        fill["no_price_dollars"] = "0.400000".into();
        fill["fee_cost"] = "0.000100".into();
        fill["created_time"] = now.to_string().into();
        let mut position = fixtures["positions"]["market_positions"][0].clone();
        position["ticker"] = source["ticker"].clone();
        position["position_fp"] = "1.25".into();
        position["last_updated_ts"] = now.to_string().into();
        *peer.orders.lock().unwrap() = json!({"orders":[source], "cursor": ""});
        *peer.fills.lock().unwrap() = json!({"fills":[fill], "cursor": ""});
        *peer.positions.lock().unwrap() =
            json!({"market_positions":[position], "event_positions":[], "cursor": ""});
        peer.balance.lock().unwrap()["balance_dollars"] = "0.250000".into();

        let client_order_id = order.client_order_id();
        let events = native_wait(&mut output, || {
            native_status(&harness, client_order_id) == OrderStatus::Filled
                && native_balance(&harness).total.as_decimal() == dec("0.250000")
        })
        .await;

        assert!(matches!(events[0], OrderEventAny::Submitted(_)));
        assert!(matches!(events[1], OrderEventAny::Accepted(_)));

        let OrderEventAny::Filled(filled) = &events[2] else {
            panic!("expected fill after accept");
        };

        assert_eq!(filled.client_order_id, client_order_id);
        assert_eq!(filled.strategy_id, order.strategy_id());
        assert_eq!(filled.instrument_id, order.instrument_id());
        assert_eq!(filled.venue_order_id, VenueOrderId::from("native-1"));
        assert_eq!(filled.last_qty, Quantity::from("1.25"));
        assert_eq!(filled.last_px, Price::from("0.600000"));
        assert_eq!(filled.commission.unwrap().as_decimal(), dec("0.000100"));
        assert_eq!(events.len(), 3);

        let balance = native_balance(&harness);
        assert_eq!(balance.total.as_decimal(), dec("0.250000"));
        assert_eq!(balance.locked.as_decimal(), Decimal::ZERO);
        assert_eq!(balance.free.as_decimal(), dec("0.250000"));
        {
            let cache = harness.cache().borrow();
            let positions = cache.positions_open(
                None,
                Some(&order.instrument_id()),
                None,
                Some(&harness.account_id()),
                None,
            );
            assert_eq!(positions.len(), 1);
            assert_eq!(positions[0].signed_decimal_qty(), dec("1.25"));
            assert_eq!(positions[0].strategy_id, order.strategy_id());
        }

        let order_reports = harness
            .exec_engine()
            .borrow()
            .get_client(&harness.client_id())
            .unwrap()
            .generate_order_status_reports(&GenerateOrderStatusReports::new(
                UUID4::new(),
                UnixNanos::from(1),
                false,
                Some(order.instrument_id()),
                None,
                None,
                None,
                None,
                None,
            ))
            .await
            .unwrap();
        let fill_reports = harness
            .exec_engine()
            .borrow()
            .get_client(&harness.client_id())
            .unwrap()
            .generate_fill_reports(GenerateFillReports::new(
                UUID4::new(),
                UnixNanos::from(1),
                Some(order.instrument_id()),
                Some(VenueOrderId::from("native-1")),
                None,
                None,
                None,
                None,
                None,
            ))
            .await
            .unwrap();
        let position_reports = harness
            .exec_engine()
            .borrow()
            .get_client(&harness.client_id())
            .unwrap()
            .generate_position_status_reports(&GeneratePositionStatusReports::new(
                UUID4::new(),
                UnixNanos::from(1),
                Some(order.instrument_id()),
                None,
                None,
                None,
                None,
                None,
            ))
            .await
            .unwrap();
        assert_eq!(order_reports.len(), 1);
        assert_eq!(
            order_reports[0].venue_order_id,
            VenueOrderId::from("native-1")
        );
        assert_eq!(order_reports[0].client_order_id, Some(client_order_id));
        assert_eq!(order_reports[0].quantity, Quantity::from("1.25"));
        assert_eq!(order_reports[0].filled_qty, Quantity::from("1.25"));
        assert_eq!(fill_reports.len(), 1);
        assert_eq!(fill_reports[0].trade_id, TradeId::from("fill-a"));
        assert_eq!(fill_reports[0].client_order_id, Some(client_order_id));
        assert_eq!(fill_reports[0].commission.as_decimal(), dec("0.000100"));
        assert_eq!(position_reports.len(), 1);
        assert_eq!(position_reports[0].signed_decimal_qty, dec("1.25"));

        peer.submissions.ack_gate.add_permits(1);
        data_client.disconnect().await.unwrap();
        native_disconnect(&harness).await;
        let data_requests = data_peer.requests.load(Ordering::SeqCst);
        let writes = peer.submissions.writes.lock().unwrap().len();
        let balance_reads = peer.balance_reads.load(Ordering::SeqCst);
        wait_until_async(
            || async { peer.sessions.load(Ordering::SeqCst) == 0 },
            Duration::from_secs(10),
        )
        .await;
        assert_eq!(data_peer.requests.load(Ordering::SeqCst), data_requests);
        assert!(data_events.try_recv().is_err());

        while let Ok(command) = data_peer.commands.try_recv() {
            assert_eq!(command["cmd"], "closed");
        }

        assert_eq!(peer.submissions.writes.lock().unwrap().len(), writes);
        assert_eq!(peer.balance_reads.load(Ordering::SeqCst), balance_reads);
        assert_eq!(peer.sessions.load(Ordering::SeqCst), 0);
        assert!(output.try_recv().is_err());
    })
    .await
    .unwrap();
}

fn book_oracle() -> (BTreeMap<Decimal, Decimal>, BTreeMap<Decimal, Decimal>) {
    let fixture: Value = serde_json::from_str(include_str!("../../test_data/books.json")).unwrap();
    let mut bids = BTreeMap::new();
    let mut asks = BTreeMap::new();

    for row in fixture["snapshot"]["yes_dollars_fp"].as_array().unwrap() {
        bids.insert(
            row[0].as_str().unwrap().parse().unwrap(),
            row[1].as_str().unwrap().parse().unwrap(),
        );
    }

    for row in fixture["snapshot"]["no_dollars_fp"].as_array().unwrap() {
        asks.insert(
            row[0].as_str().unwrap().parse().unwrap(),
            row[1].as_str().unwrap().parse().unwrap(),
        );
    }

    (bids, asks)
}
