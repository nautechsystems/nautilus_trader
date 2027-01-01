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

//! OKX submission recovery and quote-sized orders through the native node and localhost transports.

use std::{
    cell::RefCell,
    collections::HashMap,
    net::SocketAddr,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Json, Router,
    extract::{
        Query, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    response::Response,
    routing::{get, post},
};
use futures_util::StreamExt;
use nautilus_common::{
    actor::DataActor,
    cache::Cache,
    enums::Environment,
    msgbus::{self, MessagingSwitchboard, stubs::get_any_saving_handler},
    testing::wait_until_async,
};
use nautilus_core::{UnixNanos, time::get_atomic_clock_realtime};
use nautilus_live::{
    builder::LiveNodeBuilder,
    config::{LiveExecutionEngineConfig, LiveNodeConfig},
    execution::submission::{
        SubmissionRecoveryExhausted, SubmissionRecoveryPolicy, SubmissionRecoverySource,
    },
    node::{LiveNode, NodeState},
};
use nautilus_model::{
    data::QuoteTick,
    enums::{
        OmsType, OrderSide, OrderStatus, OrderType, PositionSide, TrailingOffsetType, TriggerType,
    },
    events::OrderEventAny,
    identifiers::{
        AccountId, ClientId, ClientOrderId, InstrumentId, PositionId, StrategyId, TradeId,
        TraderId, VenueOrderId,
    },
    instruments::{Instrument, InstrumentAny},
    orders::{Order, OrderAny, OrderTestBuilder, stubs::TestOrderEventStubs},
    position::Position,
    reports::OrderStatusReport,
    types::{Currency, Money, Price, Quantity},
};
use nautilus_okx::{
    common::{
        enums::{OKXEnvironment, OKXInstrumentType, OKXRegion},
        models::OKXInstrument,
        parse::parse_instrument_any,
    },
    config::OKXExecutionClientConfig,
    factories::OKXExecutionClientFactory,
    http::client::OKXResponse,
};
use nautilus_trading::{
    nautilus_strategy,
    strategy::{Strategy, StrategyConfig, StrategyCore},
};
use rstest::rstest;
use serde_json::{Value, json};

const CLIENT_ORDER_ID: &str = "ORecovery1";
const VENUE_ORDER_ID: &str = "2497956918703120386";
const INSTRUMENT_ID: &str = "BTC-USD.OKX";
const ALGO_ORDER_ID: &str = "4231531267000594000";
const QUOTE_ORDER_IDS: (&str, &str) = (CLIENT_ORDER_ID, "4231531267000594001");
const DEADLINE: Duration = Duration::from_secs(5);

#[derive(Debug)]
struct SubmitOnStart {
    core: StrategyCore,
    orders: Vec<OrderAny>,
    events: Rc<RefCell<Vec<OrderEventAny>>>,
    query_on: Option<QueryOn>,
}

impl DataActor for SubmitOnStart {
    fn on_start(&mut self) -> anyhow::Result<()> {
        let mut orders = std::mem::take(&mut self.orders);
        let client_id = Some(ClientId::from("OKX"));
        if orders.len() > 1 {
            return self.submit_order_list(orders, None, client_id, None);
        }

        self.submit_order(orders.remove(0), None, client_id, None)
    }
}

nautilus_strategy!(SubmitOnStart, {
    fn on_order_event(&mut self, event: OrderEventAny) {
        let query = matches!(
            (self.query_on, &event),
            (Some(QueryOn::Submitted), OrderEventAny::Submitted(_))
                | (Some(QueryOn::Accepted), OrderEventAny::Accepted(_))
                | (Some(QueryOn::Filled), OrderEventAny::Filled(_))
        );

        if query {
            self.query_on = None;
            let order = self.cache().order(&event.client_order_id()).unwrap();
            self.query_order(&order, Some(ClientId::from("OKX")), None)
                .unwrap();
        }
        self.events.borrow_mut().push(event);
    }
});

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QueryOn {
    Submitted,
    Accepted,
    Inflight,
    Filled,
}

#[derive(Debug)]
struct VenueState {
    submit_code: Option<&'static str>,
    instruments: Value,
    balance_response: tokio::sync::Mutex<Option<Value>>,
    order_response: tokio::sync::Mutex<Option<Value>>,
    fill_response: tokio::sync::Mutex<Vec<Value>>,
    hold_history: tokio::sync::Mutex<bool>,
    history_started: tokio::sync::Notify,
    history_release: tokio::sync::Notify,
    submissions: tokio::sync::Mutex<Vec<Value>>,
    queries: tokio::sync::Mutex<Vec<HashMap<String, String>>>,
    fill_queries: tokio::sync::Mutex<Vec<HashMap<String, String>>>,
    updates: tokio::sync::broadcast::Sender<Value>,
    order_subscriptions: AtomicUsize,
}

fn spot_instruments() -> Value {
    let mut response: Value = serde_json::from_str(include_str!(
        "../../test_data/http_get_instruments_spot.json"
    ))
    .unwrap();
    response["data"].as_array_mut().unwrap().truncate(1);
    response["data"][0]["instIdCode"] = json!(42);
    response
}

async fn websocket(ws: WebSocketUpgrade, State(state): State<Arc<VenueState>>) -> Response {
    ws.on_upgrade(move |socket| serve_socket(socket, state))
}

async fn serve_socket(mut socket: WebSocket, state: Arc<VenueState>) {
    let mut updates = state.updates.subscribe();
    let mut orders_subscribed = false;

    loop {
        let message = tokio::select! {
            message = socket.next() => match message {
                Some(Ok(Message::Text(text))) => text,
                Some(Ok(Message::Ping(data))) => {
                    if socket.send(Message::Pong(data)).await.is_err() { break; }
                    continue;
                }
                _ => break,
            },
            update = updates.recv(), if orders_subscribed => {
                let update = update.unwrap();
                // A null update closes the private stream
                if update.is_null() {
                    socket.send(Message::Close(None)).await.unwrap();
                    break;
                }

                if socket.send(Message::Text(update.to_string().into())).await.is_err() { break; }
                continue;
            }
        };

        if message == "ping" {
            if socket.send(Message::Text("pong".into())).await.is_err() {
                break;
            }

            continue;
        }

        let request: Value = serde_json::from_str(&message).unwrap();
        let response = match request["op"].as_str().unwrap() {
            "login" => json!({"event": "login", "code": "0", "msg": "", "connId": "test"}),
            "subscribe" => {
                for arg in request["args"].as_array().unwrap() {
                    if arg["channel"] == "orders" {
                        orders_subscribed = true;
                        state.order_subscriptions.fetch_add(1, Ordering::SeqCst);
                    }

                    socket
                        .send(Message::Text(
                            json!({"event": "subscribe", "arg": arg, "connId": "test"})
                                .to_string()
                                .into(),
                        ))
                        .await
                        .unwrap();
                }

                continue;
            }
            "amend-order" => continue,
            "batch-orders" => {
                state.submissions.lock().await.push(request);
                continue;
            }
            "order" => {
                state.submissions.lock().await.push(request.clone());

                let Some(code) = state.submit_code else {
                    continue;
                };

                json!({
                    "id": request["id"], "op": "order", "code": "1", "msg": "",
                    "data": [{"clOrdId": request["args"][0]["clOrdId"], "ordId": "", "tag": "", "sCode": code, "sMsg": "test response"}]
                })
            }
            _ => panic!("unexpected WebSocket request: {request}"),
        };

        if socket
            .send(Message::Text(response.to_string().into()))
            .await
            .is_err()
        {
            break;
        }
    }
}

async fn start_venue(code: Option<&'static str>) -> (SocketAddr, Arc<VenueState>) {
    start_venue_with_instruments(code, spot_instruments()).await
}

async fn start_venue_with_instruments(
    code: Option<&'static str>,
    instruments: Value,
) -> (SocketAddr, Arc<VenueState>) {
    let (updates, _) = tokio::sync::broadcast::channel(16);

    let state = Arc::new(VenueState {
        submit_code: code,
        instruments,
        balance_response: tokio::sync::Mutex::new(None),
        order_response: tokio::sync::Mutex::new(None),
        fill_response: tokio::sync::Mutex::new(Vec::new()),
        hold_history: tokio::sync::Mutex::new(false),
        history_started: tokio::sync::Notify::new(),
        history_release: tokio::sync::Notify::new(),
        submissions: tokio::sync::Mutex::new(Vec::new()),
        queries: tokio::sync::Mutex::new(Vec::new()),
        fill_queries: tokio::sync::Mutex::new(Vec::new()),
        updates,
        order_subscriptions: AtomicUsize::new(0),
    });

    let router =
        Router::new()
            .route("/ws/private", get(websocket))
            .route("/ws/business", get(websocket))
            .route(
                "/api/v5/public/instruments",
                get(|State(state): State<Arc<VenueState>>| async move {
                    Json(state.instruments.clone())
                }),
            )
            .route(
                "/api/v5/account/instruments",
                get(|State(state): State<Arc<VenueState>>| async move {
                    Json(state.instruments.clone())
                }),
            )
            .route(
                "/api/v5/account/balance",
                get(|State(state): State<Arc<VenueState>>| async move {
                    if let Some(balance) = state.balance_response.lock().await.clone() {
                        return Json(balance);
                    }

                    let mut balance: Value = serde_json::from_str(include_str!(
                        "../../test_data/http_get_account_balance.json"
                    ))
                    .unwrap();
                    balance["data"][0]["details"][0]["ccy"] = json!("USD");
                    Json(balance)
                }),
            )
            .route(
                "/api/v5/trade/order",
                get(
                    |State(state): State<Arc<VenueState>>,
                     Query(query): Query<HashMap<String, String>>| async move {
                        state.queries.lock().await.push(query);
                        Json(state.order_response.lock().await.clone().unwrap_or_else(
                            || json!({"code": "51603", "msg": "Order does not exist", "data": []}),
                        ))
                    },
                ),
            )
            .route("/api/v5/trade/order-algo", post(submit_algo_order))
            .route("/api/v5/trade/orders-pending", get(order_reports))
            .route("/api/v5/trade/orders-history", get(order_reports))
            .route(
                "/api/v5/trade/orders-algo-pending",
                get(|| async { Json(json!({"code": "0", "msg": "", "data": []})) }),
            )
            .route(
                "/api/v5/trade/orders-algo-history",
                get(|| async { Json(json!({"code": "0", "msg": "", "data": []})) }),
            )
            .route("/api/v5/trade/fills", get(order_fills))
            .route("/api/v5/trade/fills-history", get(order_fills))
            .with_state(Arc::clone(&state));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    (addr, state)
}

async fn submit_algo_order(
    State(state): State<Arc<VenueState>>,
    Json(request): Json<Value>,
) -> Json<Value> {
    let client_order_id = request["algoClOrdId"].clone();
    state.submissions.lock().await.push(request);
    Json(json!({"code": "0", "msg": "", "data": [{
        "algoId": ALGO_ORDER_ID, "algoClOrdId": client_order_id, "sCode": "0", "sMsg": ""
    }]}))
}

async fn order_reports(State(state): State<Arc<VenueState>>) -> Json<Value> {
    Json(
        state
            .order_response
            .lock()
            .await
            .clone()
            .unwrap_or_else(|| json!({"code": "0", "msg": "", "data": []})),
    )
}

async fn order_fills(
    State(state): State<Arc<VenueState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Json<Value> {
    state.fill_queries.lock().await.push(query);
    if *state.hold_history.lock().await {
        state.history_started.notify_one();
        state.history_release.notified().await;
        *state.hold_history.lock().await = false;
    }

    Json(json!({"code": "0", "msg": "", "data": state.fill_response.lock().await.clone()}))
}

fn build_node(
    addr: SocketAddr,
    retain: bool,
    events: Rc<RefCell<Vec<OrderEventAny>>>,
    query_on: Option<QueryOn>,
) -> LiveNode {
    let mut exec_engine = LiveExecutionEngineConfig {
        reconciliation: false,
        inflight_check_interval_ms: 10,
        inflight_check_threshold_ms: if query_on.is_some_and(|query| query != QueryOn::Inflight) {
            DEADLINE.as_millis().try_into().unwrap()
        } else {
            100
        },
        inflight_check_retries: 2,
        ..Default::default()
    };

    exec_engine.submission_recovery_policy = if retain {
        SubmissionRecoveryPolicy::RetainUnresolved
    } else {
        SubmissionRecoveryPolicy::ResolveLocally
    };

    build_node_with_config(addr, events, query_on, exec_engine)
}

fn build_node_with_config(
    addr: SocketAddr,
    events: Rc<RefCell<Vec<OrderEventAny>>>,
    query_on: Option<QueryOn>,
    exec_engine: LiveExecutionEngineConfig,
) -> LiveNode {
    let mut node = build_okx_node(addr, exec_engine, |_| {}).unwrap();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(TraderId::from("TESTER-001"))
        .strategy_id(StrategyId::from("RECOVERY-001"))
        .instrument_id(InstrumentId::from(INSTRUMENT_ID))
        .client_order_id(ClientOrderId::from(CLIENT_ORDER_ID))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("0.00100000"))
        .price(Price::from("50000.0"))
        .build();
    node.add_strategy(SubmitOnStart {
        core: StrategyCore::new(StrategyConfig {
            strategy_id: Some(StrategyId::from("RECOVERY-001")),
            ..Default::default()
        }),
        orders: vec![order],
        events,
        query_on,
    })
    .unwrap();

    node
}

fn build_okx_node(
    addr: SocketAddr,
    exec_engine: LiveExecutionEngineConfig,
    configure: impl FnOnce(&mut OKXExecutionClientConfig),
) -> anyhow::Result<LiveNode> {
    let mut config = OKXExecutionClientConfig {
        api_key: Some("test-key".into()),
        api_secret: Some("test-secret".into()),
        api_passphrase: Some("test-passphrase".into()),
        instrument_types: vec![OKXInstrumentType::Spot],
        environment: OKXEnvironment::Demo,
        region: OKXRegion::Eea,
        base_url_http: Some(format!("http://{addr}")),
        base_url_ws_private: Some(format!("ws://{addr}/ws/private")),
        base_url_ws_business: Some(format!("ws://{addr}/ws/business")),
        max_retries: 0,
        max_reconciliation_history_pages: Some(0),
        ..Default::default()
    };

    configure(&mut config);

    let node = LiveNodeBuilder::from_config(LiveNodeConfig {
        environment: Environment::Live,
        trader_id: TraderId::from("TESTER-001"),
        exec_engine,
        delay_post_stop: Duration::from_millis(20),
        ..Default::default()
    })?
    .with_name("OKXSubmissionRecovery")
    .add_exec_client(None, Box::new(OKXExecutionClientFactory), Box::new(config))?
    .build()?;

    node.kernel()
        .cache
        .borrow_mut()
        .add_instrument(spot_instrument())?;
    Ok(node)
}

fn spot_instrument() -> InstrumentAny {
    let instrument = parse_spot_instrument(spot_instruments());
    assert_eq!(instrument.id(), InstrumentId::from(INSTRUMENT_ID));
    instrument
}

fn parse_spot_instrument(response: Value) -> InstrumentAny {
    let instruments: OKXResponse<OKXInstrument> = serde_json::from_value(response).unwrap();
    parse_instrument_any(&instruments.data[0], None, None, UnixNanos::default())
        .unwrap()
        .unwrap()
}

fn venue_update(filled: bool, submitted_ms: u64) -> Value {
    let mut frame: Value =
        serde_json::from_str(include_str!("../../test_data/ws_orders_ioc.json")).unwrap();
    let order = &mut frame["data"][0];
    order["clOrdId"] = json!(CLIENT_ORDER_ID);
    let now_ms = get_atomic_clock_realtime().get_time_ms().to_string();
    order["cTime"] = json!(submitted_ms.to_string());
    order["uTime"] = json!(now_ms);
    order["fillTime"] = json!(if filled { now_ms.as_str() } else { "" });
    order["instId"] = json!("BTC-USD");
    order["side"] = json!("buy");
    order["ordType"] = json!("limit");
    order["px"] = json!("50000.0");
    order["sz"] = json!("0.00100000");
    order["ccy"] = json!("USD");
    order["feeCcy"] = json!("USD");
    order["state"] = json!(if filled { "filled" } else { "live" });
    order["accFillSz"] = json!(if filled { "0.00100000" } else { "0" });
    order["fillSz"] = json!(if filled { "0.00100000" } else { "0" });
    order["avgPx"] = json!(if filled { "50000.0" } else { "" });
    order["fillPx"] = order["avgPx"].clone();
    order["tradeId"] = json!(if filled { "1518905531" } else { "" });
    order["fee"] = json!(if filled { "-0.05" } else { "0" });
    frame
}

#[rstest]
#[case::timeout_50004(Some("50004"))]
#[case::timeout_51149(Some("51149"))]
#[case::missing_acknowledgement(None)]
#[tokio::test]
async fn submission_exhaustion_and_late_evidence(
    #[case] code: Option<&'static str>,
    #[values(false, true)] retain: bool,
) {
    let (addr, venue) = start_venue(code).await;
    let events = Rc::new(RefCell::new(Vec::new()));
    let mut node = build_node(addr, retain, Rc::clone(&events), None);
    let cache = Rc::clone(&node.kernel().cache);
    let handle = node.handle();
    let (handler, diagnostics) = get_any_saving_handler::<SubmissionRecoveryExhausted>(None);
    let topic = MessagingSwitchboard::submission_recovery_exhausted_topic();
    msgbus::subscribe_any(topic.into(), handler.clone(), None);

    let driver = async {
        wait_until_async(
            || async {
                if retain {
                    !diagnostics.get_messages().is_empty()
                } else {
                    events
                        .borrow()
                        .iter()
                        .any(|e| matches!(e, OrderEventAny::Rejected(_)))
                }
            },
            DEADLINE,
        )
        .await;

        let expected = if retain {
            OrderStatus::Submitted
        } else {
            OrderStatus::Rejected
        };

        assert_eq!(
            cache
                .borrow()
                .order(&ClientOrderId::from(CLIENT_ORDER_ID))
                .unwrap()
                .status(),
            expected
        );
        // Observe beyond several check intervals to prove exhaustion stops new queries
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert_eq!(venue.queries.lock().await.len(), 1);
        let submitted_ms = cache
            .borrow()
            .order(&ClientOrderId::from(CLIENT_ORDER_ID))
            .unwrap()
            .ts_submitted()
            .unwrap()
            .as_u64()
            / 1_000_000;

        if retain && code == Some("50004") {
            venue
                .updates
                .send(venue_update(false, submitted_ms))
                .unwrap();
            wait_until_async(
                || async {
                    events
                        .borrow()
                        .iter()
                        .any(|e| matches!(e, OrderEventAny::Accepted(_)))
                },
                DEADLINE,
            )
            .await;
        }

        let fill = venue_update(true, submitted_ms);
        venue.updates.send(fill.clone()).unwrap();

        if retain {
            wait_until_async(
                || async {
                    events
                        .borrow()
                        .iter()
                        .any(|e| matches!(e, OrderEventAny::Filled(_)))
                },
                DEADLINE,
            )
            .await;
        }

        venue.updates.send(fill).unwrap();
        // A following account update on the same private stream proves the duplicate was consumed
        let sentinel_ms = get_atomic_clock_realtime().get_time_ms();
        let mut account: Value = serde_json::from_str(include_str!(
            "../../test_data/http_get_account_balance.json"
        ))
        .unwrap();
        account["data"][0]["details"][0]["ccy"] = json!("USD");
        account["data"][0]["uTime"] = json!(sentinel_ms.to_string());
        venue
            .updates
            .send(json!({"arg": {"channel": "account"}, "data": account["data"]}))
            .unwrap();
        wait_until_async(
            || async {
                cache
                    .borrow()
                    .account(&AccountId::from("OKX-001"))
                    .and_then(|account| account.last_event())
                    .is_some_and(|event| event.ts_event.as_u64() == sentinel_ms * 1_000_000)
            },
            DEADLINE,
        )
        .await;

        handle.stop();
    };

    let (result, ()) = tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(node.run(), driver)
    })
    .await
    .unwrap();

    result.unwrap();
    msgbus::unsubscribe_any(topic.into(), &handler);
    let diagnostics = diagnostics.get_messages();
    assert_eq!(diagnostics.len(), usize::from(retain));

    if let Some(diagnostic) = diagnostics.first() {
        assert_eq!(diagnostic.trader_id, TraderId::from("TESTER-001"));
        assert_eq!(diagnostic.client_id, Some(ClientId::from("OKX")));
        assert_eq!(diagnostic.strategy_id, StrategyId::from("RECOVERY-001"));
        assert_eq!(diagnostic.instrument_id, InstrumentId::from(INSTRUMENT_ID));
        assert_eq!(
            diagnostic.client_order_id,
            ClientOrderId::from(CLIENT_ORDER_ID)
        );
        assert_eq!(diagnostic.source, SubmissionRecoverySource::Inflight);
        assert_eq!(diagnostic.retry_count, 2);
    }

    let submissions = venue.submissions.lock().await;
    assert_eq!(submissions.len(), 1);
    assert_eq!(submissions[0]["args"][0]["clOrdId"], CLIENT_ORDER_ID);
    assert_eq!(submissions[0]["args"][0]["tdMode"], "cash");
    assert_eq!(submissions[0]["args"][0]["instIdCode"], 42);
    let queries = venue.queries.lock().await;
    assert_eq!(queries.len(), 1);
    assert_eq!(queries[0]["clOrdId"], CLIENT_ORDER_ID);
    assert_eq!(queries[0]["instId"], "BTC-USD");
    let events = events.borrow();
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
            .filter(|e| matches!(e, OrderEventAny::Rejected(_)))
            .count(),
        usize::from(!retain)
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, OrderEventAny::Filled(_)))
            .count(),
        usize::from(retain)
    );
    let cache = cache.borrow();
    let order = cache.order(&ClientOrderId::from(CLIENT_ORDER_ID)).unwrap();

    if retain {
        assert_eq!(order.status(), OrderStatus::Filled);
        assert_eq!(
            order.venue_order_id(),
            Some(VenueOrderId::from(VENUE_ORDER_ID))
        );
        assert_eq!(order.filled_qty(), Quantity::from("0.00100000"));
        assert_eq!(order.trade_ids(), vec![&TradeId::from("1518905531")]);
        assert_eq!(
            order.commissions().get(&Currency::USD()),
            Some(&Money::from("0.05 USD"))
        );
        let positions = cache.positions_open(None, None, None, None, None);
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].quantity, Quantity::from("0.00100000"));
    } else {
        assert_eq!(order.status(), OrderStatus::Rejected);
        assert_eq!(order.filled_qty(), Quantity::from("0.00000000"));
        assert!(
            cache
                .positions_open(None, None, None, None, None)
                .is_empty()
        );
    }
}

#[rstest]
#[tokio::test]
async fn submission_exhaustion_at_shutdown(#[values(false, true)] retain: bool) {
    let (addr, venue) = start_venue(Some("50004")).await;
    let events = Rc::new(RefCell::new(Vec::new()));
    let mut node = build_node(addr, retain, Rc::clone(&events), None);
    let handle = node.handle();
    let (handler, diagnostics) = get_any_saving_handler::<SubmissionRecoveryExhausted>(None);
    let topic = MessagingSwitchboard::submission_recovery_exhausted_topic();
    msgbus::subscribe_any(topic.into(), handler.clone(), None);

    let driver = async {
        wait_until_async(
            || async {
                if retain {
                    !diagnostics.get_messages().is_empty()
                } else {
                    events
                        .borrow()
                        .iter()
                        .any(|e| matches!(e, OrderEventAny::Rejected(_)))
                }
            },
            DEADLINE,
        )
        .await;

        handle.stop();
    };

    let (result, ()) = tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(node.run(), driver)
    })
    .await
    .unwrap();

    msgbus::unsubscribe_any(topic.into(), &handler);

    if retain {
        let error = result.unwrap_err().to_string();
        assert!(error.contains("Submission recovery incomplete at shutdown"));
        assert!(error.contains(CLIENT_ORDER_ID));
    } else {
        result.unwrap();
    }

    assert_eq!(node.state(), NodeState::Stopped);
    assert!(node.kernel().check_engines_disconnected());
    assert_eq!(venue.submissions.lock().await.len(), 1);
    assert_eq!(venue.queries.lock().await.len(), 1);
    assert_eq!(diagnostics.get_messages().len(), usize::from(retain));
    assert_eq!(
        events
            .borrow()
            .iter()
            .filter(|e| matches!(e, OrderEventAny::Rejected(_)))
            .count(),
        usize::from(!retain)
    );
    let cache = node.kernel().cache.borrow();
    let order = cache.order(&ClientOrderId::from(CLIENT_ORDER_ID)).unwrap();
    assert_eq!(
        order.status(),
        if retain {
            OrderStatus::Submitted
        } else {
            OrderStatus::Rejected
        }
    );
    assert_eq!(order.is_inflight(), retain);
    assert_eq!(order.filled_qty(), Quantity::from("0.00000000"));
    assert!(
        cache
            .positions_open(None, None, None, None, None)
            .is_empty()
    );
}

#[rstest]
#[tokio::test]
async fn authoritative_submit_rejection(#[values(false, true)] retain: bool) {
    let (addr, venue) = start_venue(Some("51008")).await;
    let events = Rc::new(RefCell::new(Vec::new()));
    let mut node = build_node(addr, retain, Rc::clone(&events), None);
    let handle = node.handle();

    let driver = async {
        wait_until_async(
            || async {
                events
                    .borrow()
                    .iter()
                    .any(|e| matches!(e, OrderEventAny::Rejected(_)))
            },
            DEADLINE,
        )
        .await;

        tokio::time::sleep(Duration::from_millis(250)).await;
        handle.stop();
    };

    let (result, ()) = tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(node.run(), driver)
    })
    .await
    .unwrap();

    result.unwrap();
    assert_eq!(venue.submissions.lock().await.len(), 1);
    assert!(venue.queries.lock().await.is_empty());
    assert_eq!(
        events
            .borrow()
            .iter()
            .filter(|e| matches!(e, OrderEventAny::Rejected(_)))
            .count(),
        1
    );
    let cache = node.kernel().cache.borrow();
    assert_eq!(
        cache
            .order(&ClientOrderId::from(CLIENT_ORDER_ID))
            .unwrap()
            .status(),
        OrderStatus::Rejected
    );
}

#[rstest]
#[tokio::test]
async fn query_preserves_authoritative_fills(
    #[values(false, true)] partial: bool,
    #[values(
        QueryOn::Submitted,
        QueryOn::Accepted,
        QueryOn::Inflight,
        QueryOn::Filled
    )]
    query_on: QueryOn,
    #[values(false, true)] base_fee: bool,
) {
    let (addr, venue) = start_venue(None).await;
    let events = Rc::new(RefCell::new(Vec::new()));
    let mut node = build_node(addr, true, Rc::clone(&events), Some(query_on));
    let cache = Rc::clone(&node.kernel().cache);
    let handle = node.handle();
    let submitted_ms = get_atomic_clock_realtime().get_time_ms();

    let fee_ccy = if base_fee { "BTC" } else { "USD" };
    let total_qty = "0.00100000";

    let initial_qty = if partial { "0.00040000" } else { total_qty };

    let initial_fee = match (partial, base_fee) {
        (true, true) => "-0.0000008",
        (false, true) => "-0.000002",
        (true, false) => "-0.02",
        (false, false) => "-0.05",
    };

    let mut initial = venue_update(true, submitted_ms);
    let order = &mut initial["data"][0];
    order["sz"] = json!(total_qty);
    order["state"] = json!(if partial {
        "partially_filled"
    } else {
        "filled"
    });
    order["accFillSz"] = json!(initial_qty);
    order["fillSz"] = json!(initial_qty);
    order["feeCcy"] = json!(fee_ccy);
    order["fee"] = json!(initial_fee);
    order["tradeId"] = json!("90001");

    let mut response: Value =
        serde_json::from_str(include_str!("../../test_data/http_get_orders_history.json")).unwrap();
    response["data"] = initial["data"].clone();
    *venue.order_response.lock().await = Some(response);

    let (report_handler, reports) = get_any_saving_handler::<OrderStatusReport>(None);
    let report_topic = MessagingSwitchboard::reconciliation_raw_order_status_report_topic();
    msgbus::subscribe_any(report_topic.into(), report_handler.clone(), None);
    let (exhaustion_handler, exhaustions) =
        get_any_saving_handler::<SubmissionRecoveryExhausted>(None);
    let exhaustion_topic = MessagingSwitchboard::submission_recovery_exhausted_topic();
    msgbus::subscribe_any(exhaustion_topic.into(), exhaustion_handler.clone(), None);

    let driver = async {
        wait_until_async(
            || async { !venue.submissions.lock().await.is_empty() },
            DEADLINE,
        )
        .await;

        if matches!(query_on, QueryOn::Accepted | QueryOn::Filled) {
            venue
                .updates
                .send(venue_update(false, submitted_ms))
                .unwrap();
        }

        if query_on == QueryOn::Filled {
            venue.updates.send(initial.clone()).unwrap();
        }

        wait_until_async(|| async { !reports.get_messages().is_empty() }, DEADLINE).await;

        if matches!(query_on, QueryOn::Submitted | QueryOn::Inflight) {
            wait_until_async(
                || async {
                    cache
                        .borrow()
                        .order(&ClientOrderId::from(CLIENT_ORDER_ID))
                        .is_some_and(|order| order.status() == OrderStatus::Accepted)
                },
                DEADLINE,
            )
            .await;

            if query_on == QueryOn::Submitted {
                // Cross the inflight deadline without delaying socket tasks
                tokio::time::pause();
                tokio::time::advance(DEADLINE).await;
                tokio::time::resume();
            }

            // Observe late recovery events before allowing authoritative fill evidence
            tokio::time::sleep(Duration::from_millis(400)).await;
            let cache = cache.borrow();
            let order = cache.order(&ClientOrderId::from(CLIENT_ORDER_ID)).unwrap();
            assert_eq!(order.status(), OrderStatus::Accepted);
            assert_eq!(
                order.venue_order_id(),
                Some(VenueOrderId::from(VENUE_ORDER_ID))
            );
            assert_eq!(order.filled_qty(), Quantity::from("0.00000000"));
            assert!(order.trade_ids().is_empty());
            assert!(order.commissions().is_empty());
            assert!(exhaustions.get_messages().is_empty());
        }

        if query_on != QueryOn::Filled {
            assert!(
                !events
                    .borrow()
                    .iter()
                    .any(|e| matches!(e, OrderEventAny::Filled(_)))
            );
            assert!(venue.fill_queries.lock().await.is_empty());
            venue.updates.send(initial.clone()).unwrap();
        }

        venue.updates.send(initial.clone()).unwrap();
        if partial {
            venue
                .updates
                .send(venue_update(false, submitted_ms))
                .unwrap();
            let mut remainder = venue_update(true, submitted_ms);
            remainder["data"][0]["tradeId"] = json!("90002");
            remainder["data"][0]["sz"] = json!(total_qty);
            remainder["data"][0]["accFillSz"] = json!(total_qty);
            remainder["data"][0]["fillSz"] = json!("0.00060000");
            remainder["data"][0]["feeCcy"] = json!(fee_ccy);
            remainder["data"][0]["fee"] = json!(if base_fee { "-0.000002" } else { "-0.05" });
            venue.updates.send(remainder).unwrap();
        }

        let sentinel_ms = get_atomic_clock_realtime().get_time_ms();
        let mut account: Value = serde_json::from_str(include_str!(
            "../../test_data/http_get_account_balance.json"
        ))
        .unwrap();
        account["data"][0]["details"][0]["ccy"] = json!("USD");
        account["data"][0]["uTime"] = json!(sentinel_ms.to_string());
        venue
            .updates
            .send(json!({"arg": {"channel": "account"}, "data": account["data"]}))
            .unwrap();
        wait_until_async(
            || async {
                cache
                    .borrow()
                    .account(&AccountId::from("OKX-001"))
                    .and_then(|a| a.last_event())
                    .is_some_and(|event| event.ts_event.as_u64() == sentinel_ms * 1_000_000)
            },
            DEADLINE,
        )
        .await;

        handle.stop();
    };

    let (result, ()) = tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(node.run(), driver)
    })
    .await
    .unwrap();

    msgbus::unsubscribe_any(report_topic.into(), &report_handler);
    msgbus::unsubscribe_any(exhaustion_topic.into(), &exhaustion_handler);
    result.unwrap();
    let fill_queries = venue.fill_queries.lock().await;
    let cache = cache.borrow();
    let order = cache.order(&ClientOrderId::from(CLIENT_ORDER_ID)).unwrap();
    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(order.filled_qty(), Quantity::from(total_qty));
    assert_eq!(order.quantity(), Quantity::from(total_qty));

    let expected_ids = if partial {
        vec![TradeId::from("90001"), TradeId::from("90002")]
    } else {
        vec![TradeId::from("90001")]
    };

    assert_eq!(order.trade_ids(), expected_ids.iter().collect::<Vec<_>>());
    assert_eq!(
        order.commissions().get(&if base_fee {
            Currency::BTC()
        } else {
            Currency::USD()
        }),
        Some(&Money::from(if base_fee {
            "0.000002 BTC"
        } else {
            "0.05 USD"
        }))
    );
    let positions = cache.positions_open(None, None, None, None, None);
    assert_eq!(positions.len(), 1);
    assert_eq!(
        positions[0].quantity,
        Quantity::from(if base_fee { "0.00099800" } else { total_qty })
    );
    assert_eq!(
        events
            .borrow()
            .iter()
            .filter(|e| matches!(e, OrderEventAny::Filled(_)))
            .count(),
        if partial { 2 } else { 1 }
    );
    assert!(fill_queries.is_empty());
    assert_eq!(reports.get_messages().len(), 1);
}

#[rstest]
#[case::full(false, false)]
#[case::partial(true, false)]
#[case::metadata_gap(true, true)]
#[tokio::test]
async fn reconciliation_recovers_missing_private_fills(
    #[case] partial: bool,
    #[case] metadata_gap: bool,
    #[values(
        ("BTC", "-0.0000008", "-0.000002", "-0.0000012", "0.000002 BTC", "0.00099800"),
        ("USD", "-0.02", "-0.05", "-0.03", "0.05 USD", "0.00100000")
    )]
    fees: (&str, &str, &str, &str, &str, &str),
    #[values(false, true)] delayed_history: bool,
) {
    let (addr, venue) = start_venue(None).await;
    let events = Rc::new(RefCell::new(Vec::new()));

    let mut node = build_node_with_config(
        addr,
        Rc::clone(&events),
        Some(QueryOn::Accepted),
        LiveExecutionEngineConfig {
            reconciliation: false,
            open_check_interval_secs: Some(0.05),
            open_check_threshold_ms: 0,
            open_check_open_only: false,
            submission_recovery_policy: SubmissionRecoveryPolicy::RetainUnresolved,
            ..Default::default()
        },
    );

    let cache = Rc::clone(&node.kernel().cache);
    let handle = node.handle();
    let now = get_atomic_clock_realtime().get_time_ms();

    let quantity = if partial { "0.00040000" } else { "0.00100000" };

    let (currency, partial_fee, full_fee, remainder_fee, expected_fee, expected_position_qty) =
        fees;

    let fee = if partial { partial_fee } else { full_fee };

    let mut initial = venue_update(true, now);
    let order = &mut initial["data"][0];
    order["tradeId"] = json!("90001");
    order["state"] = json!(if partial {
        "partially_filled"
    } else {
        "filled"
    });
    order["fillSz"] = json!(quantity);
    order["accFillSz"] = json!(quantity);
    order["fee"] = json!(fee);
    order["feeCcy"] = json!(currency);
    order["fillFee"] = json!(fee);
    order["fillFeeCcy"] = json!(currency);
    let mut status = initial.clone();
    let mut fills = vec![fill_detail(quantity, fee, currency, "90001", now)];

    if metadata_gap {
        status["data"][0]["state"] = json!("filled");
        status["data"][0]["accFillSz"] = json!("0.00100000");
        status["data"][0]["fee"] = json!(full_fee);
        fills.push(fill_detail(
            "0.00060000",
            remainder_fee,
            currency,
            "90002",
            now + 1,
        ));
        *venue.hold_history.lock().await = true;
    }

    *venue.order_response.lock().await =
        Some(json!({"code": "0", "msg": "", "data": status["data"]}));

    if !delayed_history {
        *venue.fill_response.lock().await = fills.clone();
    }

    let driver = async {
        wait_until_async(
            || async { !venue.submissions.lock().await.is_empty() },
            DEADLINE,
        )
        .await;
        venue.updates.send(venue_update(false, now)).unwrap();
        if metadata_gap {
            venue.history_started.notified().await;
            let mut incomplete = initial.clone();
            incomplete["data"][0]["fee"] = Value::Null;
            venue.updates.send(incomplete).unwrap();
            let mut next = venue_update(true, now);
            next["data"][0]["tradeId"] = json!("90002");
            next["data"][0]["fillSz"] = json!("0.00060000");
            next["data"][0]["feeCcy"] = json!(currency);
            next["data"][0]["fee"] = json!(full_fee);
            next["data"][0]["fillFee"] = Value::Null;
            venue.updates.send(next).unwrap();
            let sentinel = get_atomic_clock_realtime().get_time_ms();
            let mut account: Value = serde_json::from_str(include_str!(
                "../../test_data/http_get_account_balance.json"
            ))
            .unwrap();
            account["data"][0]["details"][0]["ccy"] = json!("USD");
            account["data"][0]["uTime"] = json!(sentinel.to_string());
            venue
                .updates
                .send(json!({"arg": {"channel": "account"}, "data": account["data"]}))
                .unwrap();
            wait_until_async(
                || async {
                    cache
                        .borrow()
                        .account(&AccountId::from("OKX-001"))
                        .and_then(|a| a.last_event())
                        .is_some_and(|e| e.ts_event.as_u64() == sentinel * 1_000_000)
                },
                DEADLINE,
            )
            .await;

            assert!(
                !events
                    .borrow()
                    .iter()
                    .any(|e| matches!(e, OrderEventAny::Filled(_)))
            );
            venue.history_release.notify_one();
        }

        if delayed_history {
            wait_until_async(
                || async { venue.fill_queries.lock().await.len() >= 2 },
                DEADLINE,
            )
            .await;
            assert_eq!(
                cache
                    .borrow()
                    .order(&ClientOrderId::from(CLIENT_ORDER_ID))
                    .unwrap()
                    .filled_qty(),
                Quantity::from("0.00000000")
            );
            assert!(
                !events
                    .borrow()
                    .iter()
                    .any(|event| matches!(event, OrderEventAny::Filled(_)))
            );
            *venue.fill_response.lock().await = fills;
        }

        wait_until_async(
            || async {
                cache
                    .borrow()
                    .order(&ClientOrderId::from(CLIENT_ORDER_ID))
                    .unwrap()
                    .filled_qty()
                    == Quantity::from(if metadata_gap { "0.00100000" } else { quantity })
            },
            DEADLINE,
        )
        .await;

        if partial && !metadata_gap {
            let mut remainder = venue_update(true, now);
            let order = &mut remainder["data"][0];
            order["tradeId"] = json!("90002");
            order["fillSz"] = json!("0.00060000");
            order["feeCcy"] = json!(currency);
            order["fee"] = json!(full_fee);
            order["fillFeeCcy"] = json!(currency);
            order["fillFee"] = json!(remainder_fee);
            venue.updates.send(remainder).unwrap();
        }

        venue.updates.send(initial).unwrap();
        let sentinel = get_atomic_clock_realtime().get_time_ms();
        let mut account: Value = serde_json::from_str(include_str!(
            "../../test_data/http_get_account_balance.json"
        ))
        .unwrap();
        account["data"][0]["details"][0]["ccy"] = json!("USD");
        account["data"][0]["uTime"] = json!(sentinel.to_string());
        venue
            .updates
            .send(json!({"arg": {"channel": "account"}, "data": account["data"]}))
            .unwrap();
        wait_until_async(
            || async {
                cache
                    .borrow()
                    .account(&AccountId::from("OKX-001"))
                    .and_then(|account| account.last_event())
                    .is_some_and(|event| event.ts_event.as_u64() == sentinel * 1_000_000)
            },
            DEADLINE,
        )
        .await;

        handle.stop();
    };

    let (result, ()) = tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(node.run(), driver)
    })
    .await
    .unwrap();

    result.unwrap();
    let cache = cache.borrow();
    let order = cache.order(&ClientOrderId::from(CLIENT_ORDER_ID)).unwrap();
    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(order.filled_qty(), Quantity::from("0.00100000"));

    let expected_ids = if partial {
        vec![TradeId::from("90001"), TradeId::from("90002")]
    } else {
        vec![TradeId::from("90001")]
    };

    assert_eq!(order.trade_ids(), expected_ids.iter().collect::<Vec<_>>());
    let expected_commission = Money::from(expected_fee);
    assert_eq!(
        order.commissions().get(&expected_commission.currency),
        Some(&expected_commission),
    );
    let positions = cache.positions_open(None, None, None, None, None);
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].quantity, Quantity::from(expected_position_qty));
    assert_eq!(
        events
            .borrow()
            .iter()
            .filter(|event| matches!(event, OrderEventAny::Filled(_)))
            .count(),
        if partial { 2 } else { 1 }
    );
}

#[rstest]
#[case::older_size("10", "0.052", false)]
#[case::older_price("20", "0.050", false)]
#[case::older_after_reconnect("10", "0.050", true)]
#[tokio::test]
async fn older_limit_update_keeps_confirmed_amendment(
    #[case] older_size: &str,
    #[case] older_price: &str,
    #[case] reconnect: bool,
) {
    let mut sequence = vec![
        limit_update(LIVE_ORDER, "10", "0.050", 0, ("0", "")),
        limit_update(FIRST_TRADE, "10", "0.050", 1, ("-0.03", "-0.03")),
        limit_update(AFTER_FIRST_TRADE, "20", "0.052", 20, ("-0.03", "")),
    ];

    if reconnect {
        sequence.push(Value::Null);
    }

    sequence.extend([
        limit_update(
            AFTER_FIRST_TRADE,
            older_size,
            older_price,
            12,
            ("-0.03", ""),
        ),
        limit_update(
            ("partially_filled", "2", "7", "0.046", "10", "0.0457"),
            "20",
            "0.052",
            30,
            ("-0.10", "-0.07"),
        ),
        limit_update(
            ("filled", "3", "10", "0.048", "20", "0.04685"),
            "20",
            "0.052",
            40,
            ("-0.20", "-0.10"),
        ),
    ]);
    let (_, events, cache) = run_orders(vec![regular_limit_buy()], sequence).await;

    assert_eq!(
        events,
        [
            "accepted",
            "filled 1 3.00 @ 0.04500 fee 0.03000000 USDC",
            "updated 20.00 base @ 0.05200",
            "filled 2 7.00 @ 0.04600 fee 0.07000000 USDC",
            "filled 3 10.00 @ 0.04800 fee 0.10000000 USDC",
        ],
    );
    let cache = cache.borrow();
    assert_eq!(
        cache
            .order(&ClientOrderId::from(CLIENT_ORDER_ID))
            .unwrap()
            .price(),
        Some(Price::from("0.05200"))
    );
    assert_order(
        &cache,
        QUOTE_ORDER_IDS,
        (OrderStatus::Filled, "20", "20"),
        Some((PositionSide::Long, "20")),
    );
}

#[tokio::test]
async fn replay_with_lower_fill_keeps_cumulative_commission() {
    let sequence = vec![
        limit_update(LIVE_ORDER, "10", "0.050", 0, ("0", "")),
        limit_update(FIRST_TRADE, "10", "0.050", 1, ("-0.03", "-0.03")),
        limit_update(AFTER_FIRST_TRADE, "20", "0.050", 20, ("-0.03", "")),
        limit_update(
            ("partially_filled", "2", "7", "0.046", "10", "0.0457"),
            "20",
            "0.050",
            30,
            ("-0.10", "-0.07"),
        ),
        limit_update(FIRST_TRADE, "10", "0.050", 60, ("-0.03", "-0.03")),
        limit_update(
            ("partially_filled", "", "0", "", "10", "0.0457"),
            "20",
            "0.052",
            35,
            ("-0.10", ""),
        ),
        limit_update(
            ("filled", "3", "10", "0.048", "20", "0.04685"),
            "20",
            "0.052",
            40,
            ("-0.20", ""),
        ),
    ];
    let (_, events, cache) = run_orders(vec![regular_limit_buy()], sequence).await;

    assert_eq!(
        events,
        [
            "accepted",
            "filled 1 3.00 @ 0.04500 fee 0.03000000 USDC",
            "updated 20.00 base @ 0.05000",
            "filled 2 7.00 @ 0.04600 fee 0.07000000 USDC",
            "updated 20.00 base @ 0.05200",
            "filled 3 10.00 @ 0.04800 fee 0.10000000 USDC",
        ],
    );
    assert_order(
        &cache.borrow(),
        QUOTE_ORDER_IDS,
        (OrderStatus::Filled, "20", "20"),
        Some((PositionSide::Long, "20")),
    );
}

#[rstest]
#[case::below_total(false)]
#[case::above_total(true)]
#[tokio::test]
async fn late_limit_fill_preserves_terms_and_close_deltas(
    #[case] above_total: bool,
    #[values(false, true)] without_fill_size: bool,
) {
    let first = limit_update(FIRST_TRADE, "10", "0.050", 10, ("-0.03", "-0.03"));
    let second = limit_update(
        ("partially_filled", "2", "6", "0.046", "9", "0.04567"),
        "10",
        "0.050",
        11,
        ("-0.09", "-0.06"),
    );

    let (seen, late, before, before_fee) = if above_total {
        (first, second, "3", "-0.03")
    } else {
        (second, first, "9", "-0.09")
    };

    let (final_size, final_fee) = if without_fill_size {
        ("", "-0.16")
    } else {
        ("11", "")
    };

    let mut invalid_fee = late.clone();
    invalid_fee["data"][0]["fillFee"] = json!("20000000000000");

    let sequence = vec![
        limit_update(LIVE_ORDER, "10", "0.050", 0, ("0", "")),
        seen,
        limit_update(
            ("partially_filled", "", "0", "", before, "0.04567"),
            "20",
            "0.052",
            30,
            (before_fee, ""),
        ),
        invalid_fee,
        limit_update(
            ("partially_filled", "", "0", "", before, "0.04567"),
            "20",
            "0.053",
            32,
            (before_fee, ""),
        ),
        late.clone(),
        late,
        limit_update(
            ("partially_filled", "", "0", "", "9", "0.04567"),
            "10",
            "0.050",
            21,
            ("-0.09", ""),
        ),
        limit_update(
            ("filled", "3", final_size, "0.048", "20", "0.04695"),
            "20",
            "0.053",
            40,
            ("-0.25", final_fee),
        ),
    ];
    let (_, events, cache) = run_orders(vec![regular_limit_buy()], sequence).await;

    let trades = [
        "filled 1 3.00 @ 0.04500 fee 0.03000000 USDC",
        "filled 2 6.00 @ 0.04600 fee 0.06000000 USDC",
    ];

    let (seen, late) = if above_total {
        (trades[0], trades[1])
    } else {
        (trades[1], trades[0])
    };

    assert_eq!(
        events,
        [
            "accepted",
            seen,
            "updated 20.00 base @ 0.05200",
            "updated 20.00 base @ 0.05300",
            late,
            "filled 3 11.00 @ 0.04800 fee 0.16000000 USDC"
        ],
    );
    assert_order(
        &cache.borrow(),
        QUOTE_ORDER_IDS,
        (OrderStatus::Filled, "20", "20"),
        Some((PositionSide::Long, "20")),
    );
}

#[rstest]
#[case::equal_time("partially_filled", false, OrderStatus::Accepted)]
#[case::other_venue_id("live", true, OrderStatus::Accepted)]
#[case::canceled("canceled", false, OrderStatus::Canceled)]
#[case::mmp_canceled("mmp_canceled", false, OrderStatus::Canceled)]
#[case::filled("filled", false, OrderStatus::Filled)]
#[tokio::test]
async fn regular_order_updates_outside_replay_rule_apply(
    #[case] status: &'static str,
    #[case] different_venue: bool,
    #[case] expected_status: OrderStatus,
) {
    let other_venue_id = "4231531267000594002";

    let ts = if status == "partially_filled" { 20 } else { 12 };

    let mut changed = if expected_status == OrderStatus::Filled {
        limit_update(
            (status, "1", "20", "0.048", "20", "0.048"),
            "20",
            "0.052",
            ts,
            ("-0.20", "-0.20"),
        )
    } else {
        limit_update((status, "", "0", "", "0", ""), "15", "0.049", ts, ("0", ""))
    };

    if different_venue {
        changed["data"][0]["ordId"] = json!(other_venue_id);
    }

    let sequence = vec![
        limit_update(LIVE_ORDER, "10", "0.05", 0, ("0", "")),
        limit_update(LIVE_ORDER, "20", "0.052", 20, ("0", "")),
        changed,
    ];
    let (_, events, cache) = run_orders(vec![regular_limit_buy()], sequence).await;

    let (ending, size, filled, position) = match expected_status {
        OrderStatus::Filled => (
            "filled 1 20.00 @ 0.04800 fee 0.20000000 USDC",
            "20",
            "20",
            Some((PositionSide::Long, "20")),
        ),
        OrderStatus::Canceled => ("canceled", "20", "0", None),
        _ => ("updated 15.00 base @ 0.04900", "15", "0", None),
    };

    let venue_id = if different_venue {
        other_venue_id
    } else {
        QUOTE_ORDER_IDS.1
    };

    assert_eq!(events, ["accepted", "updated 20.00 base @ 0.05200", ending]);
    assert_order(
        &cache.borrow(),
        (CLIENT_ORDER_ID, venue_id),
        (expected_status, size, filled),
        position,
    );
}

#[rstest]
#[case::resend_then_late(&[1, 3, 1, 2, 4], [1, 3, 2, 4])]
#[case::two_late(&[1, 4, 2, 3], [1, 4, 2, 3])]
#[case::two_late_reversed(&[1, 4, 3, 2], [1, 4, 3, 2])]
#[tokio::test]
async fn regular_market_order_applies_all_late_trades(
    #[case] order: &[usize],
    #[case] expected: [usize; 4],
    #[values(false, true)] quote_sized: bool,
) {
    let size = if quote_sized { "2" } else { "70" };
    let market = market_replay_updates(quote_sized, size);
    let sequence = std::iter::once(market[0].clone())
        .chain(order.iter().map(|&trade| market[trade].clone()))
        .chain(std::iter::once(market[5].clone()))
        .collect();
    let submitted = quote_order_builder(OrderType::Market, OrderSide::Sell)
        .quantity(Quantity::from(size))
        .quote_quantity(quote_sized)
        .build();
    let (_, events, cache) = run_orders(vec![submitted], sequence).await;

    assert_market_replay(&events, &cache.borrow(), expected);
}

#[rstest]
#[case::missing(false)]
#[case::repaired(true)]
#[tokio::test]
async fn regular_market_order_recovers_missing_late_commission(#[case] repaired: bool) {
    let market = market_replay_updates(false, "70");
    let mut missing = market[3].clone();
    missing["data"][0]["fillFee"] = json!("");
    let mut sequence = vec![
        market[0].clone(),
        market[1].clone(),
        market[4].clone(),
        market[2].clone(),
        missing,
    ];

    if repaired {
        sequence.extend([market[3].clone(), market[3].clone(), market[5].clone()]);
    }

    let submitted = quote_order_builder(OrderType::Market, OrderSide::Sell)
        .quantity(Quantity::from("70"))
        .quote_quantity(false)
        .build();
    let (_, events, cache) = run_orders(vec![submitted], sequence).await;

    let cache = cache.borrow();
    if repaired {
        assert_market_replay(&events, &cache, [1, 4, 2, 3]);
    } else {
        assert_eq!(
            events,
            [
                "accepted",
                "filled 1 10.00 @ 0.05100 fee 0.01000000 USDC",
                "filled 4 25.00 @ 0.01900 fee 0.04000000 USDC",
                "filled 2 10.00 @ 0.04900 fee 0.02000000 USDC",
            ]
        );
        assert_order(
            &cache,
            QUOTE_ORDER_IDS,
            (OrderStatus::PartiallyFilled, "70", "45"),
            Some((PositionSide::Short, "45")),
        );
    }
}

#[rstest]
#[case::charge(false, "filled 2 10.00 @ 0.04900 fee 0.02000000 USDC")]
#[case::rebate(true, "filled 2 10.00 @ 0.04900 fee -0.01000000 USDC")]
#[tokio::test]
async fn regular_market_order_applies_late_first_fill_without_fee(
    #[case] later_rebate: bool,
    #[case] later_fill: &str,
) {
    let mut market = market_replay_updates(false, "70");
    market[1]["data"][0]["fillFee"] = json!("");
    market[1]["data"][0]["fillFeeCcy"] = json!("");

    if later_rebate {
        market[2]["data"][0]["fillFee"] = json!("0.01");
        market[2]["data"][0]["fee"] = json!("0");
        market[3]["data"][0]["fee"] = json!("-0.03");
        market[4]["data"][0]["fee"] = json!("-0.07");
        market[5]["data"][0]["fee"] = json!("-0.07");
    }

    let sequence = [0, 2, 1, 3, 4, 5]
        .into_iter()
        .map(|index| market[index].clone())
        .collect();
    let submitted = quote_order_builder(OrderType::Market, OrderSide::Sell)
        .quantity(Quantity::from("70"))
        .quote_quantity(false)
        .build();
    let (_, events, cache) = run_orders(vec![submitted], sequence).await;

    assert_eq!(
        events,
        [
            "accepted",
            later_fill,
            "filled 1 10.00 @ 0.05100 fee 0.01000000 USDC",
            "filled 3 25.00 @ 0.02100 fee 0.03000000 USDC",
            "filled 4 25.00 @ 0.01900 fee 0.04000000 USDC",
        ]
    );
    assert_order(
        &cache.borrow(),
        QUOTE_ORDER_IDS,
        (OrderStatus::Filled, "70", "70"),
        Some((PositionSide::Short, "70")),
    );
}

#[rstest]
#[case::first_fill_after_live(false)]
#[case::late_fill_after_resize_without_target(true)]
#[tokio::test]
async fn older_quote_fill_restates_quantity_before_the_trade(#[case] resize: bool) {
    let market = market_replay_updates(true, "2");
    let sequence = if resize {
        let mut amendment = market[0].clone();
        let row = &mut amendment["data"][0];
        row["uTime"] = json!("1798611859016");
        row["sz"] = json!("3.003");
        row["accFillSz"] = json!("45");
        row["fee"] = json!("-0.06");
        row.as_object_mut().unwrap().remove("tgtCcy");

        let mut sequence = vec![
            market[0].clone(),
            market[1].clone(),
            market[3].clone(),
            amendment,
            market[2].clone(),
            market[4].clone(),
            market[5].clone(),
        ];

        for frame in &mut sequence[5..] {
            frame["data"][0]["sz"] = json!("3.003");
        }

        sequence
    } else {
        let mut sequence = market;
        sequence[0]["data"][0]["uTime"] = json!("1798611859014");
        sequence
    };

    let (_, events, cache) = run_orders(vec![quote_order(OrderSide::Sell, "2.00")], sequence).await;

    let expected = if resize { [1, 3, 2, 4] } else { [1, 2, 3, 4] };
    assert_market_replay(&events, &cache.borrow(), expected);

    let expected_before_late_fill = if resize {
        "updated 60.06 base"
    } else {
        "updated 39.22 base"
    };

    let first_late_fill = if resize { "filled 2 " } else { "filled 1 " };
    let index = events
        .iter()
        .position(|event| event.starts_with(first_late_fill))
        .unwrap();
    assert_eq!(events[index - 1], expected_before_late_fill);
}

type OrderPush = (
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
);

const LIVE_ORDER: OrderPush = ("live", "", "0", "", "0", "");
const FIRST_TRADE: OrderPush = ("partially_filled", "1", "3", "0.045", "3", "0.045");
const AFTER_FIRST_TRADE: OrderPush = ("partially_filled", "", "0", "", "3", "0.045");

fn limit_update(
    fields: OrderPush,
    size: &str,
    price: &str,
    offset_ms: u64,
    (fee, fill_fee): (&str, &str),
) -> Value {
    let time = (1_798_611_859_010 + offset_ms).to_string();
    updates(
        &[fields],
        &[
            ("ordType", "limit"),
            ("px", price),
            ("sz", size),
            ("tgtCcy", "base_ccy"),
            ("feeCcy", "USDC"),
            ("fee", fee),
            ("fillFee", fill_fee),
            ("uTime", &time),
        ],
    )
    .remove(0)
}

fn regular_limit_buy() -> OrderAny {
    quote_order_builder(OrderType::Limit, OrderSide::Buy)
        .quote_quantity(false)
        .quantity(Quantity::from("10.00"))
        .price(Price::from("0.05000"))
        .build()
}

fn market_replay_updates(quote_sized: bool, size: &str) -> Vec<Value> {
    const MARKET_PUSHES: [OrderPush; 6] = [
        LIVE_ORDER,
        ("partially_filled", "1", "10", "0.051", "10", "0.051"),
        ("partially_filled", "2", "10", "0.049", "20", "0.050"),
        ("partially_filled", "3", "25", "0.021", "45", "0.0338889"),
        ("partially_filled", "4", "25", "0.019", "70", "0.02857143"),
        ("filled", "", "0", "", "70", "0.02857143"),
    ];
    const FEES: [(&str, &str); 6] = [
        ("0", ""),
        ("-0.01", "-0.01"),
        ("-0.03", "-0.02"),
        ("-0.06", "-0.03"),
        ("-0.10", "-0.04"),
        ("-0.10", ""),
    ];

    let unit = if quote_sized { "quote_ccy" } else { "base_ccy" };
    MARKET_PUSHES
        .iter()
        .zip(FEES)
        .enumerate()
        .map(|(index, (push, (fee, fill_fee)))| {
            let ts = (1_798_611_859_011 + index as u64).to_string();
            updates(
                &[*push],
                &[
                    ("side", "sell"),
                    ("sz", size),
                    ("tgtCcy", unit),
                    ("feeCcy", "USDC"),
                    ("fee", fee),
                    ("fillFee", fill_fee),
                    ("uTime", &ts),
                ],
            )
            .remove(0)
        })
        .collect()
}

fn assert_market_replay(events: &[String], cache: &Cache, trade_order: [usize; 4]) {
    let trades = [
        "filled 1 10.00 @ 0.05100 fee 0.01000000 USDC",
        "filled 2 10.00 @ 0.04900 fee 0.02000000 USDC",
        "filled 3 25.00 @ 0.02100 fee 0.03000000 USDC",
        "filled 4 25.00 @ 0.01900 fee 0.04000000 USDC",
    ];

    let expected = trade_order.map(|trade| trades[trade - 1]);
    let fills: Vec<_> = events
        .iter()
        .filter(|event| event.starts_with("filled "))
        .collect();
    assert_eq!(
        events.iter().filter(|event| *event == "accepted").count(),
        1
    );
    assert_eq!(fills, expected);
    assert_order(
        cache,
        QUOTE_ORDER_IDS,
        (OrderStatus::Filled, "70", "70"),
        Some((PositionSide::Short, "70")),
    );
}

#[tokio::test]
async fn startup_restored_order_keeps_confirmed_amendment_after_replay() {
    let (addr, venue) = start_venue(None).await;
    let now = get_atomic_clock_realtime().get_time_ms();
    let mut live = venue_update(false, now);
    live["data"][0]["uTime"] = json!(now.to_string());
    *venue.order_response.lock().await =
        Some(json!({"code": "0", "msg": "", "data": live["data"]}));

    let mut node = build_okx_node(
        addr,
        LiveExecutionEngineConfig {
            reconciliation_startup_delay_secs: 0.0,
            ..Default::default()
        },
        |_| {},
    )
    .unwrap();

    let cache = Rc::clone(&node.kernel().cache);
    let handle = node.handle();
    let cid = ClientOrderId::from(CLIENT_ORDER_ID);
    let total = Quantity::from("0.00200000");

    let mut resized = live.clone();
    resized["data"][0]["uTime"] = json!((now + 2).to_string());
    resized["data"][0]["sz"] = json!("0.00200000");
    resized["data"][0]["px"] = json!("51000.0");
    let mut fill = venue_update(true, now);
    fill["data"][0]["uTime"] = json!((now + 3).to_string());
    fill["data"][0]["sz"] = json!("0.00200000");
    fill["data"][0]["px"] = json!("51000.0");
    fill["data"][0]["accFillSz"] = json!("0.00200000");
    fill["data"][0]["fillSz"] = json!("0.00200000");

    let driver = async {
        wait_until_async(|| async { handle.state().is_running() }, DEADLINE).await;
        let status = cache.borrow().order(&cid).unwrap().status();
        assert_eq!(status, OrderStatus::Accepted);

        for frame in [live.clone(), resized, live, fill] {
            venue.updates.send(frame).unwrap();
        }

        wait_until_async(
            || async { cache.borrow().order(&cid).unwrap().filled_qty() == total },
            DEADLINE,
        )
        .await;
        handle.stop();
    };

    let (result, ()) = tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(node.run(), driver)
    })
    .await
    .unwrap();

    result.unwrap();

    let cache = cache.borrow();
    let order = cache.order(&cid).unwrap();
    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(order.quantity(), total);
    assert_eq!(order.price(), Some(Price::from("51000.0")));
    assert_eq!(order.trade_ids(), [&TradeId::from("1518905531")]);
    assert_eq!(
        order.commissions().get(&Currency::USD()),
        Some(&Money::from("0.05 USD"))
    );
}

#[tokio::test]
async fn reconciliation_preserves_amendment_during_fill_collection() {
    let (addr, venue) = start_venue(None).await;
    let events = Rc::new(RefCell::new(Vec::new()));

    let mut node = build_node_with_config(
        addr,
        Rc::clone(&events),
        None,
        LiveExecutionEngineConfig {
            reconciliation: false,
            open_check_interval_secs: Some(0.05),
            open_check_threshold_ms: 0,
            open_check_open_only: false,
            ..Default::default()
        },
    );

    let cache = Rc::clone(&node.kernel().cache);
    let handle = node.handle();
    let now = get_atomic_clock_realtime().get_time_ms();
    let mut initial = venue_update(true, now);
    initial["data"][0]["state"] = json!("partially_filled");
    initial["data"][0]["accFillSz"] = json!("0.00040000");
    initial["data"][0]["fillSz"] = json!("0.00040000");
    initial["data"][0]["fee"] = json!("-0.02");
    *venue.order_response.lock().await =
        Some(json!({"code": "0", "msg": "", "data": initial["data"]}));
    *venue.fill_response.lock().await = vec![
        fill_detail("0.00040000", "-0.02", "USD", "90001", now),
        fill_detail("0.00060000", "-0.03", "USD", "90002", now + 1),
    ];
    *venue.hold_history.lock().await = true;

    let driver = async {
        wait_until_async(
            || async { !venue.submissions.lock().await.is_empty() },
            DEADLINE,
        )
        .await;
        venue.updates.send(venue_update(false, now)).unwrap();
        tokio::time::timeout(DEADLINE, venue.history_started.notified())
            .await
            .unwrap();
        let mut amendment = venue_update(false, now);
        amendment["data"][0]["sz"] = json!("0.00200000");
        amendment["data"][0]["px"] = json!("51000.0");
        amendment["data"][0]["uTime"] =
            json!((get_atomic_clock_realtime().get_time_ms() + 1).to_string());
        venue.updates.send(amendment).unwrap();
        wait_until_async(
            || async {
                cache
                    .borrow()
                    .order(&ClientOrderId::from(CLIENT_ORDER_ID))
                    .is_some_and(|order| {
                        order.quantity() == Quantity::from("0.00200000")
                            && order.price() == Some(Price::from("51000.0"))
                    })
            },
            DEADLINE,
        )
        .await;

        venue.history_release.notify_one();
        wait_until_async(
            || async {
                cache
                    .borrow()
                    .order(&ClientOrderId::from(CLIENT_ORDER_ID))
                    .unwrap()
                    .filled_qty()
                    == Quantity::from("0.00100000")
            },
            DEADLINE,
        )
        .await;

        handle.stop();
    };

    let (result, ()) = tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(node.run(), driver)
    })
    .await
    .unwrap();

    result.unwrap();
    let cache = cache.borrow();
    let order = cache.order(&ClientOrderId::from(CLIENT_ORDER_ID)).unwrap();
    assert_eq!(order.quantity(), Quantity::from("0.00200000"));
    assert_eq!(order.price(), Some(Price::from("51000.0")));
    assert_eq!(order.filled_qty(), Quantity::from("0.00100000"));
    assert_eq!(order.status(), OrderStatus::PartiallyFilled);
    assert_eq!(
        order.trade_ids(),
        vec![&TradeId::from("90001"), &TradeId::from("90002")]
    );
    assert_eq!(
        order.commissions().get(&Currency::USD()),
        Some(&Money::from("0.05 USD"))
    );
    assert_eq!(
        cache.positions_open(None, None, None, None, None)[0].quantity,
        Quantity::from("0.00100000")
    );
}

#[rstest]
#[tokio::test]
async fn spot_position_reports_reject_default_hedging_oms() {
    let (addr, _venue) = start_venue(None).await;

    let error = build_okx_node(addr, LiveExecutionEngineConfig::default(), |config| {
        config.use_spot_position_reports = true;
    })
    .unwrap_err();

    assert_eq!(
        error.to_string(),
        "`use_spot_position_reports` requires a NETTING OMS, was HEDGING; set `oms_type` to NETTING"
    );
}

#[rstest]
#[case::cash("0.0008", "", OrderSide::Buy, PositionSide::Long)]
#[case::borrowed_long("0.0008", "0.0004", OrderSide::Buy, PositionSide::Long)]
#[case::borrowed_short("-0.0008", "0.0008", OrderSide::Sell, PositionSide::Short)]
#[tokio::test]
async fn startup_spot_position_report_reconciles_netting_position(
    #[case] cash_bal: &str,
    #[case] liab: &str,
    #[case] order_side: OrderSide,
    #[case] position_side: PositionSide,
) {
    let (addr, venue) = start_venue(None).await;
    *venue.balance_response.lock().await = Some(crate::common::balance_response(&[
        ("BTC", cash_bal, liab),
        ("USD", "100000", ""),
    ]));

    let mut node = build_okx_node(
        addr,
        LiveExecutionEngineConfig {
            reconciliation_startup_delay_secs: 0.0,
            ..Default::default()
        },
        |config| {
            config.oms_type = Some(OmsType::Netting);
            config.use_spot_position_reports = true;
            config.use_spot_margin = !liab.is_empty();
            config.spot_positions_quote_currency = "USD".to_string();
        },
    )
    .unwrap();

    let position_id = PositionId::from("BTC-USD.OKX-EXTERNAL");
    add_external_position(&node, position_id, order_side);
    let handle = node.handle();
    let driver = async {
        wait_until_async(|| async { handle.state().is_running() }, DEADLINE).await;
        handle.stop();
    };

    let (result, ()) = tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(node.run(), driver)
    })
    .await
    .unwrap();

    result.unwrap();

    let cache = node.kernel().cache.borrow();

    let positions: Vec<_> = cache
        .positions(None, None, None, None, None)
        .iter()
        .map(|position| {
            (
                position.id,
                position.strategy_id,
                position.side,
                position.quantity,
            )
        })
        .collect();

    assert_eq!(
        positions,
        vec![(
            position_id,
            StrategyId::external(),
            position_side,
            Quantity::from("0.00080000"),
        )]
    );
}

#[rstest]
#[tokio::test]
async fn startup_spot_position_report_rejects_reversal_without_entry_price() {
    let (addr, venue) = start_venue(None).await;
    *venue.balance_response.lock().await = Some(crate::common::balance_response(&[
        ("BTC", "-0.0008", "0.0008"),
        ("USD", "100000", ""),
    ]));

    let mut node = build_okx_node(
        addr,
        LiveExecutionEngineConfig {
            reconciliation_startup_delay_secs: 0.0,
            ..Default::default()
        },
        |config| {
            config.oms_type = Some(OmsType::Netting);
            config.use_spot_position_reports = true;
            config.use_spot_margin = true;
            config.spot_positions_quote_currency = "USD".to_string();
        },
    )
    .unwrap();

    let position_id = PositionId::from("BTC-USD.OKX-EXTERNAL");
    add_external_position(&node, position_id, OrderSide::Buy);

    let error = tokio::time::timeout(Duration::from_secs(15), node.run())
        .await
        .unwrap()
        .unwrap_err();

    assert!(
        error
            .to_string()
            .starts_with("Unresolved positions during startup reconciliation for OKX:"),
        "{error}"
    );
    assert!(error.to_string().contains("BTC-USD.OKX"), "{error}");
    let cache = node.kernel().cache.borrow();
    let positions = cache.positions(None, None, None, None, None);
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].id, position_id);
    assert_eq!(positions[0].side, PositionSide::Flat);
    assert_eq!(positions[0].quantity, Quantity::from("0.00000000"));
}

fn add_external_position(node: &LiveNode, position_id: PositionId, order_side: OrderSide) {
    let instrument = spot_instrument();
    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(TraderId::from("TESTER-001"))
        .strategy_id(StrategyId::external())
        .instrument_id(instrument.id())
        .side(order_side)
        .quantity(Quantity::from("0.00200000"))
        .build();
    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::from("T-OPEN")),
        Some(position_id),
        Some(Price::from("50000.0")),
        None,
        None,
        None,
        None,
        Some(AccountId::from("OKX-001")),
    );
    let position = Position::new(&instrument, fill.into());
    node.kernel()
        .cache
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();
}

fn fill_detail(qty: &str, fee: &str, fee_ccy: &str, trade_id: &str, ts: u64) -> Value {
    let mut fill: Value =
        serde_json::from_str(include_str!("../../test_data/http_transaction_detail.json")).unwrap();

    for (key, value) in [
        ("instId", "BTC-USD"),
        ("ordId", VENUE_ORDER_ID),
        ("clOrdId", ""),
        ("fillSz", qty),
        ("fillPx", "50000.0"),
        ("feeCcy", fee_ccy),
        ("fee", fee),
        ("tradeId", trade_id),
    ] {
        fill[key] = json!(value);
    }

    fill["billId"] = json!(format!("1{trade_id}"));
    fill["ts"] = json!(ts.to_string());
    fill
}

#[rstest]
#[case::live_and_fill_and_filled(
    quote_buy("2.00"),
    recorded_updates(),
    &[
        "accepted",
        "updated 42.83 base",
        "filled 1357311 42.82 @ 0.04670 fee 0.04282000 DOGE",
        "updated 42.82 base",
    ],
    (OrderStatus::Filled, "42.82", "42.82"),
    Some((PositionSide::Long, "42.77718")),
)]
#[case::fill_with_filled_state(
    quote_buy("2.00"),
    updates(&[("filled", "1", "42.82", "0.0467", "42.82", "0.0467")], &[]),
    &["accepted", "updated 42.82 base", "filled 1 42.82 @ 0.04670 fee 0.00000000 DOGE"],
    (OrderStatus::Filled, "42.82", "42.82"),
    Some((PositionSide::Long, "42.82")),
)]
#[case::several_fills(
    quote_buy("2.00"),
    updates(
        &[
            ("live", "", "0", "", "0", ""),
            ("partially_filled", "1", "10", "0.0467", "10", "0.0467"),
            ("partially_filled", "2", "20", "0.0468", "30", "0.046766"),
            ("filled", "3", "12.75", "0.0468", "42.75", "0.046777"),
        ],
        &[],
    ),
    &[
        "accepted",
        "updated 42.83 base",
        "filled 1 10.00 @ 0.04670 fee 0.00000000 DOGE",
        "updated 42.77 base",
        "filled 2 20.00 @ 0.04680 fee 0.00000000 DOGE",
        "updated 42.75 base",
        "filled 3 12.75 @ 0.04680 fee 0.00000000 DOGE",
    ],
    (OrderStatus::Filled, "42.75", "42.75"),
    Some((PositionSide::Long, "42.75")),
)]
#[case::running_total_equals_quote_quantity(
    quote_buy("2.00"),
    updates(
        &[
            ("partially_filled", "1", "1.5", "0.99", "1.5", "0.99"),
            ("partially_filled", "2", "0.5", "0.99", "2", "0.99"),
            ("filled", "3", "0.02", "0.99", "2.02", "0.99"),
        ],
        &[],
    ),
    &[
        "accepted",
        "updated 2.02 base",
        "filled 1 1.50 @ 0.99000 fee 0.00000000 DOGE",
        "updated 2.02 base",
        "filled 2 0.50 @ 0.99000 fee 0.00000000 DOGE",
        "updated 2.02 base",
        "filled 3 0.02 @ 0.99000 fee 0.00000000 DOGE",
    ],
    (OrderStatus::Filled, "2.02", "2.02"),
    Some((PositionSide::Long, "2.02")),
)]
#[case::sell_past_first_estimate(
    quote_order(OrderSide::Sell, "2.00"),
    updates(
        &[
            ("partially_filled", "1", "39.99", "0.05", "39.99", "0.05"),
            ("partially_filled", "2", "0.01", "0.0001", "40", "0.049988"),
            ("filled", "3", "10", "0.00005", "50", "0.04"),
        ],
        &[("side", "sell"), ("feeCcy", "USDC")],
    ),
    &[
        "accepted",
        "updated 40.00 base",
        "filled 1 39.99 @ 0.05000 fee 0.00000000 USDC",
        "updated 40.01 base",
        "filled 2 0.01 @ 0.00010 fee 0.00000000 USDC",
        "updated 50.00 base",
        "filled 3 10.00 @ 0.00005 fee 0.00000000 USDC",
    ],
    (OrderStatus::Filled, "50.00", "50.00"),
    Some((PositionSide::Short, "50.00")),
)]
#[case::cancel_after_partial_fill(
    quote_buy("2.00"),
    updates(
        &[
            ("live", "", "0", "", "0", ""),
            ("partially_filled", "1", "10", "0.0467", "10", "0.0467"),
            ("canceled", "", "0", "", "10", "0.0467"),
        ],
        &[],
    ),
    &[
        "accepted",
        "updated 42.83 base",
        "filled 1 10.00 @ 0.04670 fee 0.00000000 DOGE",
        "canceled",
    ],
    (OrderStatus::Canceled, "42.83", "10.00"),
    Some((PositionSide::Long, "10.00")),
)]
#[case::fill_smaller_than_quote_quantity(
    quote_buy("35.00"),
    updates(
        &[
            ("live", "", "0", "", "0", ""),
            ("partially_filled", "1", "0.01", "3500", "0.01", "3500"),
            ("filled", "", "0", "", "0.01", "3500"),
        ],
        &[("sz", "35")],
    ),
    &[
        "accepted",
        "updated 0.02 base",
        "filled 1 0.01 @ 3500.00000 fee 0.00000000 DOGE",
        "updated 0.01 base",
    ],
    (OrderStatus::Filled, "0.01", "0.01"),
    Some((PositionSide::Long, "0.01")),
)]
#[case::replayed_fills(
    quote_buy("2.00"),
    updates(
        &[
            ("partially_filled", "1", "10", "0.0467", "10", "0.0467"),
            ("partially_filled", "1", "10", "0.0467", "10", "0.0467"),
            ("filled", "2", "32.82", "0.0467", "42.82", "0.0467"),
            ("filled", "2", "32.82", "0.0467", "42.82", "0.0467"),
        ],
        &[],
    ),
    &[
        "accepted",
        "updated 42.83 base",
        "filled 1 10.00 @ 0.04670 fee 0.00000000 DOGE",
        "updated 42.82 base",
        "filled 2 32.82 @ 0.04670 fee 0.00000000 DOGE",
    ],
    (OrderStatus::Filled, "42.82", "42.82"),
    Some((PositionSide::Long, "42.82")),
)]
#[case::filled_state_repeats_trade_without_fill(
    quote_buy("2.00"),
    updates(
        &[
            ("partially_filled", "1", "2", "0.99", "2", "0.99"),
            ("filled", "1", "0", "0.99", "2", "0.99"),
        ],
        &[],
    ),
    &[
        "accepted",
        "updated 2.02 base",
        "filled 1 2.00 @ 0.99000 fee 0.00000000 DOGE",
        "updated 2.00 base",
    ],
    (OrderStatus::Filled, "2.00", "2.00"),
    Some((PositionSide::Long, "2.00")),
)]
#[case::filled_state_repeats_fill(
    quote_buy("2.00"),
    updates(
        &[
            ("partially_filled", "1", "2", "0.99", "2", "0.99"),
            ("filled", "1", "2", "0.99", "2", "0.99"),
        ],
        &[],
    ),
    &[
        "accepted",
        "updated 2.02 base",
        "filled 1 2.00 @ 0.99000 fee 0.00000000 DOGE",
        "updated 2.00 base",
    ],
    (OrderStatus::Filled, "2.00", "2.00"),
    Some((PositionSide::Long, "2.00")),
)]
#[case::filled_state_carries_missed_fill(
    quote_buy("2.00"),
    updates(
        &[
            ("live", "", "0", "", "0", ""),
            ("filled", "", "0", "", "42.82", "0.0467"),
            ("partially_filled", "1", "42.82", "0.0467", "42.82", "0.0467"),
        ],
        &[],
    ),
    &[
        "accepted",
        "updated 42.82 base",
        "filled synth-df1cbba2296ac4fd 42.82 @ 0.04670 fee 0.00000000 DOGE",
    ],
    (OrderStatus::Filled, "42.82", "42.82"),
    Some((PositionSide::Long, "42.82")),
)]
#[case::filled_state_carries_missed_last_fill(
    quote_buy("2.00"),
    updates(
        &[
            ("partially_filled", "1", "10", "0.0467", "10", "0.0467"),
            ("filled", "", "0", "", "42.82", "0.0467"),
            ("filled", "2", "32.82", "0.0467", "42.82", "0.0467"),
        ],
        &[],
    ),
    &[
        "accepted",
        "updated 42.83 base",
        "filled 1 10.00 @ 0.04670 fee 0.00000000 DOGE",
        "updated 42.82 base",
        "filled synth-df1cbba2296ac4fd 32.82 @ 0.04670 fee 0.00000000 DOGE",
    ],
    (OrderStatus::Filled, "42.82", "42.82"),
    Some((PositionSide::Long, "42.82")),
)]
#[case::native_margin_buy(
    quote_buy("2.00"),
    updates(
        &[
            ("live", "", "0", "", "0", ""),
            ("partially_filled", "1", "42.82", "0.0467", "42.82", "0.0467"),
            ("filled", "", "0", "", "42.82", "0.0467"),
        ],
        &[("instType", "MARGIN"), ("tgtCcy", "")],
    ),
    &[
        "accepted",
        "updated 42.83 base",
        "filled 1 42.82 @ 0.04670 fee 0.00000000 DOGE",
        "updated 42.82 base",
    ],
    (OrderStatus::Filled, "42.82", "42.82"),
    Some((PositionSide::Long, "42.82")),
)]
#[case::base_sized_buy(
    base_order(OrderType::Market, OrderSide::Buy),
    updates(
        &[
            ("live", "", "0", "", "0", ""),
            ("partially_filled", "1", "10", "0.0467", "10", "0.0467"),
            ("filled", "2", "32.82", "0.0467", "42.82", "0.0467"),
        ],
        &[("sz", "42.82"), ("tgtCcy", "base_ccy")],
    ),
    &[
        "accepted",
        "filled 1 10.00 @ 0.04670 fee 0.00000000 DOGE",
        "filled 2 32.82 @ 0.04670 fee 0.00000000 DOGE",
    ],
    (OrderStatus::Filled, "42.82", "42.82"),
    Some((PositionSide::Long, "42.82")),
)]
#[case::base_sized_sell_without_target(
    base_order(OrderType::Market, OrderSide::Sell),
    updates(
        &[
            ("live", "", "0", "", "0", ""),
            ("filled", "1", "42.82", "0.0467", "42.82", "0.0467"),
        ],
        &[("sz", "42.82"), ("side", "sell"), ("tgtCcy", ""), ("feeCcy", "USDC")],
    ),
    &["accepted", "filled 1 42.82 @ 0.04670 fee 0.00000000 USDC"],
    (OrderStatus::Filled, "42.82", "42.82"),
    Some((PositionSide::Short, "42.82")),
)]
#[tokio::test]
async fn market_order_fills_apply_in_base_units(
    #[case] order: OrderAny,
    #[case] updates: Vec<Value>,
    #[case] expected: &[&str],
    #[case] state: (OrderStatus, &str, &str),
    #[case] position: Option<(PositionSide, &str)>,
) {
    let (_, events, cache) = run_orders(vec![order], updates).await;

    assert_eq!(events, expected);
    assert_order(&cache.borrow(), QUOTE_ORDER_IDS, state, position);
}

#[rstest]
#[case::new_trade(
    [
        ("partially_filled", "1", "10", "0.0467", "10", "0.0467"),
        ("filled", "2", "32.82", "0.0467", "42.82", "0.0467"),
    ],
    &[
        "updated 42.83 base",
        "filled 1 10.00 @ 0.04670 fee 0.00000000 DOGE",
        "updated 42.82 base",
        "filled 2 32.82 @ 0.04670 fee 0.00000000 DOGE",
    ],
    "42.82",
)]
#[case::repeated_trade(
    [
        ("partially_filled", "1", "2", "0.99", "2", "0.99"),
        ("filled", "1", "0", "0.99", "2", "0.99"),
    ],
    &[
        "updated 2.02 base",
        "filled 1 2.00 @ 0.99000 fee 0.00000000 DOGE",
        "updated 2.00 base",
    ],
    "2.00",
)]
#[case::no_trade(
    [
        ("partially_filled", "1", "2", "0.99", "2", "0.99"),
        ("filled", "", "0", "", "2", "0.99"),
    ],
    &[
        "updated 2.02 base",
        "filled 1 2.00 @ 0.99000 fee 0.00000000 DOGE",
        "updated 2.00 base",
    ],
    "2.00",
)]
#[tokio::test]
async fn market_order_replays_after_close_add_no_events(
    #[case] fills: [(&str, &str, &str, &str, &str, &str); 2],
    #[case] expected: &[&str],
    #[case] quantity: &str,
    #[values(false, true)] reconnect: bool,
) {
    let sequence = updates(&[("live", "", "0", "", "0", ""), fills[0], fills[1]], &[]);
    let mut updates = sequence.clone();
    if reconnect {
        updates.push(Value::Null);
        updates.extend(sequence);
    } else {
        updates.push(sequence[2].clone());
    }

    let (_, events, cache) = run_orders(vec![quote_buy("2.00")], updates).await;

    assert_eq!(events[0], "accepted");
    assert_eq!(events[1..], *expected);
    assert_order(
        &cache.borrow(),
        QUOTE_ORDER_IDS,
        (OrderStatus::Filled, quantity, quantity),
        Some((PositionSide::Long, quantity)),
    );
}

#[rstest]
#[case::missed_fill_after_recorded_fill(
    &[
        ("partially_filled", "1", "10", "0.0467", "10", "0.0467"),
        ("filled", "", "0", "", "42.82", "0.0468"),
    ],
    &[
        ["-0.02", "-0.02", "1798611859011", "1798611859013"],
        ["-0.05", "0", "", "1798611859029"],
    ],
    &[
        "updated 42.83 base",
        "filled 1 10.00 @ 0.04670 fee 0.02000000 USDC",
        "updated 42.82 base",
        "filled synth-df1cbba2296ac4fd 32.82 @ 0.04680 fee 0.03000000 USDC",
    ],
    &[1_798_611_859_011, 1_798_611_859_029],
)]
#[case::missed_fill_without_recorded_fill(
    &[("filled", "", "0", "", "42.82", "0.0468")],
    &[["-0.05", "0", "", "1798611859029"]],
    &[
        "updated 42.82 base",
        "filled synth-df1cbba2296ac4fd 42.82 @ 0.04680 fee 0.05000000 USDC",
    ],
    &[1_798_611_859_029],
)]
#[case::closing_trade(
    &[
        ("partially_filled", "1", "10", "0.0467", "10", "0.0467"),
        ("filled", "2", "32.82", "0.0469", "42.82", "0.0468"),
    ],
    &[
        ["-0.02", "-0.02", "1798611859011", "1798611859013"],
        ["-0.05", "-0.03", "1798611859023", "1798611859029"],
    ],
    &[
        "updated 42.83 base",
        "filled 1 10.00 @ 0.04670 fee 0.02000000 USDC",
        "updated 42.82 base",
        "filled 2 32.82 @ 0.04690 fee 0.03000000 USDC",
    ],
    &[1_798_611_859_011, 1_798_611_859_023],
)]
#[tokio::test]
async fn closing_message_time_reaches_order(
    #[case] fills: &[(&str, &str, &str, &str, &str, &str)],
    #[case] details: &[[&str; 4]],
    #[case] expected: &[&str],
    #[case] fill_times_ms: &[u64],
    #[values(false, true)] quote_sized: bool,
) {
    let (order, size, target) = if quote_sized {
        (quote_buy("2.00"), "2", "quote_ccy")
    } else {
        let order = base_order(OrderType::Market, OrderSide::Buy);
        (order, "42.82", "base_ccy")
    };

    let sizing = [("sz", size), ("tgtCcy", target), ("feeCcy", "USDC")];
    let mut updates = updates(&[("live", "", "0", "", "0", "")], &sizing);

    for (fill, [fee, fill_fee, fill_time, update_time]) in fills.iter().zip(details) {
        let mut overrides = sizing.to_vec();
        overrides.extend([
            ("fee", *fee),
            ("fillFee", *fill_fee),
            ("fillTime", *fill_time),
            ("uTime", *update_time),
        ]);
        updates.extend(self::updates(&[*fill], &overrides));
    }

    updates.push(updates.last().unwrap().clone());

    let (_, events, cache) = run_orders(vec![order], updates).await;

    // A base-sized order needs no conversion
    let expected: Vec<_> = expected
        .iter()
        .filter(|event| quote_sized || !event.starts_with("updated"))
        .collect();
    let fill_times: Vec<_> = fill_times_ms
        .iter()
        .map(|ms| UnixNanos::from(ms * 1_000_000))
        .collect();

    let cache = cache.borrow();
    let order = cache.order(&ClientOrderId::from(CLIENT_ORDER_ID)).unwrap();

    let applied_times: Vec<_> = order
        .events()
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some(fill.ts_event),
            _ => None,
        })
        .collect();

    assert_eq!(events[0], "accepted");
    assert_eq!(events[1..].iter().collect::<Vec<_>>(), expected);
    assert_eq!(applied_times, fill_times);
    assert_eq!(order.ts_closed(), fill_times.last().copied());
    assert_order(
        &cache,
        QUOTE_ORDER_IDS,
        (OrderStatus::Filled, "42.82", "42.82"),
        Some((PositionSide::Long, "42.82")),
    );
}

#[rstest]
#[case::no_fill_applied(&[], &[("2", "42.82")])]
#[case::one_fill_applied(&[("1", "10")], &[("1", "10"), ("2", "32.82")])]
#[tokio::test]
async fn filled_state_waits_for_missed_market_order_fill(
    #[case] applied: &[(&str, &str)],
    #[case] fills: &[(&str, &str)],
) {
    // Another order already used trade 2, so the stream delivers that trade only once
    let (_, missed) = fills.last().unwrap();
    let mut updates = self::updates(
        &[("filled", "2", "5", "0.0467", "5", "0.0467")],
        &[("clOrdId", ""), ("ordId", "4231531267000594003")],
    );

    for (trade_id, fill_sz) in applied {
        updates.extend(self::updates(
            &[(
                "partially_filled",
                trade_id,
                fill_sz,
                "0.0467",
                fill_sz,
                "0.0467",
            )],
            &[],
        ));
    }

    updates.extend(self::updates(
        &[
            ("partially_filled", "2", missed, "0.0467", "42.82", "0.0467"),
            ("filled", "", "0", "", "42.82", "0.0467"),
        ],
        &[],
    ));

    let missed_fills = fills
        .iter()
        .map(|(trade_id, fill_sz)| {
            let mut fill = fill_detail(fill_sz, "0", "DOGE", trade_id, 1_798_611_859_012);
            fill["instId"] = json!("DOGE-USDC");
            fill["ordId"] = json!(QUOTE_ORDER_IDS.1);
            fill["fillPx"] = json!("0.0467");
            fill
        })
        .collect();

    let orders = vec![quote_buy("2.00")];
    let (_, events, cache) = run_orders_with_recovery(orders, updates, missed_fills).await;

    let expected: Vec<_> = applied
        .iter()
        .flat_map(|(trade_id, fill_sz)| {
            [
                "updated 42.83 base".to_string(),
                format!("filled {trade_id} {fill_sz}.00 @ 0.04670 fee 0.00000000 DOGE"),
            ]
        })
        .chain([
            "updated 42.82 base".to_string(),
            format!("filled 2 {missed} @ 0.04670 fee 0.00000000 DOGE"),
        ])
        .collect();

    assert_eq!(events[0], "accepted");
    assert_eq!(events[1..], *expected);
    assert_order(
        &cache.borrow(),
        QUOTE_ORDER_IDS,
        (OrderStatus::Filled, "42.82", "42.82"),
        Some((PositionSide::Long, "42.82")),
    );
}

#[rstest]
#[case::stop_market(OrderType::StopMarket, "conditional", json!("quote_ccy"))]
#[case::market_if_touched(OrderType::MarketIfTouched, "conditional", json!("quote_ccy"))]
#[case::trailing_stop(OrderType::TrailingStopMarket, "move_order_stop", Value::Null)]
#[tokio::test]
async fn quote_sized_trigger_order_fills_apply_in_base_units(
    #[case] order_type: OrderType,
    #[case] algo_type: &str,
    #[case] submitted_target: Value,
    #[values("quote_ccy", "")] child_target: &str,
) {
    let mut order = quote_order_builder(order_type, OrderSide::Buy);
    order.trigger_price(Price::from("0.05000"));

    let updates = updates(
        &[
            ("live", "", "0", "", "0", ""),
            ("partially_filled", "1", "10", "0.0467", "10", "0.0467"),
            ("filled", "2", "32.82", "0.0467", "42.82", "0.0467"),
        ],
        &[
            ("tgtCcy", child_target),
            ("clOrdId", ""),
            ("algoId", ALGO_ORDER_ID),
            ("algoClOrdId", CLIENT_ORDER_ID),
        ],
    );
    let (submissions, events, cache) = run_orders(vec![order.build()], updates).await;

    assert_eq!(submissions[0]["ordType"], algo_type);
    assert_eq!(submissions[0]["tgtCcy"], submitted_target);
    assert_eq!(submissions[0]["sz"], "2.00");
    assert_eq!(
        events,
        [
            "accepted",
            "updated 2.00 quote",
            "updated 42.83 base",
            "filled 1 10.00 @ 0.04670 fee 0.00000000 DOGE",
            "updated 42.82 base",
            "filled 2 32.82 @ 0.04670 fee 0.00000000 DOGE",
        ]
    );
    let cache = cache.borrow();
    assert_order(
        &cache,
        QUOTE_ORDER_IDS,
        (OrderStatus::Filled, "42.82", "42.82"),
        Some((PositionSide::Long, "42.82")),
    );
    let order = cache.order(&ClientOrderId::from(CLIENT_ORDER_ID)).unwrap();
    assert_eq!(order.trigger_price(), Some(Price::from("0.05000")));
}

#[rstest]
#[tokio::test]
async fn base_sized_trigger_order_fills_keep_quantity(
    #[values(OrderType::StopMarket, OrderType::MarketIfTouched)] order_type: OrderType,
    #[values("base_ccy", "")] child_target: &str,
) {
    let updates = updates(
        &[
            ("live", "", "0", "", "0", ""),
            ("partially_filled", "1", "10", "0.0467", "10", "0.0467"),
            ("filled", "2", "32.82", "0.0467", "42.82", "0.0467"),
        ],
        &[
            ("sz", "42.82"),
            ("tgtCcy", child_target),
            ("clOrdId", ""),
            ("algoId", ALGO_ORDER_ID),
            ("algoClOrdId", CLIENT_ORDER_ID),
        ],
    );
    let order = base_order(order_type, OrderSide::Buy);
    let (submissions, events, cache) = run_orders(vec![order], updates).await;

    assert_eq!(submissions[0]["tgtCcy"], "base_ccy");
    assert_eq!(
        events,
        [
            "accepted",
            "updated 42.82 base",
            "filled 1 10.00 @ 0.04670 fee 0.00000000 DOGE",
            "filled 2 32.82 @ 0.04670 fee 0.00000000 DOGE",
        ]
    );
    assert_order(
        &cache.borrow(),
        QUOTE_ORDER_IDS,
        (OrderStatus::Filled, "42.82", "42.82"),
        Some((PositionSide::Long, "42.82")),
    );
}

#[tokio::test]
async fn earlier_conditional_child_update_applies_size() {
    let mut sequence = updates(
        &[
            LIVE_ORDER,
            LIVE_ORDER,
            ("filled", "1", "30", "0.0467", "30", "0.0467"),
        ],
        &[
            ("sz", "30"),
            ("tgtCcy", "base_ccy"),
            ("clOrdId", ""),
            ("algoId", ALGO_ORDER_ID),
            ("algoClOrdId", CLIENT_ORDER_ID),
        ],
    );
    sequence[0]["data"][0]["sz"] = json!("42.82");
    sequence[0]["data"][0]["uTime"] = json!("1798611859013");
    let order = base_order(OrderType::StopMarket, OrderSide::Buy);
    let (_, events, cache) = run_orders(vec![order], sequence).await;

    assert_eq!(
        events,
        [
            "accepted",
            "updated 42.82 base",
            "updated 30.00 base",
            "filled 1 30.00 @ 0.04670 fee 0.00000000 DOGE"
        ]
    );
    assert_order(
        &cache.borrow(),
        QUOTE_ORDER_IDS,
        (OrderStatus::Filled, "30", "30"),
        Some((PositionSide::Long, "30")),
    );
}

#[rstest]
#[tokio::test]
async fn quote_sized_order_list_fills_apply_in_base_units() {
    let second_id = "ORecovery2";
    let mut second = quote_order_builder(OrderType::Market, OrderSide::Buy);
    second.client_order_id(ClientOrderId::from(second_id));

    let mut updates = recorded_updates();
    updates.extend(self::updates(
        &[("filled", "2", "42.80", "0.0467", "42.80", "0.0467")],
        &[("clOrdId", second_id), ("ordId", "4231531267000594002")],
    ));
    let orders = vec![quote_buy("2.00"), second.build()];
    let (submissions, _, cache) = run_orders(orders, updates).await;

    assert_eq!(submissions[0]["op"], "batch-orders");
    let args = submissions[0]["args"].as_array().unwrap();
    assert_eq!(args.len(), 2);

    for (arg, client_order_id) in args.iter().zip([CLIENT_ORDER_ID, second_id]) {
        assert_eq!(arg["clOrdId"], client_order_id);
        assert_eq!(arg["tgtCcy"], "quote_ccy");
        assert_eq!(arg["sz"], "2.00");
    }

    let cache = cache.borrow();
    assert_order(
        &cache,
        QUOTE_ORDER_IDS,
        (OrderStatus::Filled, "42.82", "42.82"),
        Some((PositionSide::Long, "42.77718")),
    );
    assert_order(
        &cache,
        (second_id, "4231531267000594002"),
        (OrderStatus::Filled, "42.80", "42.80"),
        Some((PositionSide::Long, "42.80")),
    );
}

fn quote_order_builder(order_type: OrderType, side: OrderSide) -> OrderTestBuilder {
    let mut builder = OrderTestBuilder::new(order_type);
    builder
        .trader_id(TraderId::from("TESTER-001"))
        .strategy_id(StrategyId::from("RECOVERY-001"))
        .instrument_id(InstrumentId::from("DOGE-USDC.OKX"))
        .client_order_id(ClientOrderId::from(CLIENT_ORDER_ID))
        .side(side)
        .quantity(Quantity::from("2.00"))
        .quote_quantity(true)
        .trigger_type(TriggerType::LastPrice)
        .trailing_offset(100.into())
        .trailing_offset_type(TrailingOffsetType::BasisPoints);
    builder
}

fn quote_order(side: OrderSide, quantity: &str) -> OrderAny {
    quote_order_builder(OrderType::Market, side)
        .quantity(Quantity::from(quantity))
        .build()
}

fn quote_buy(quantity: &str) -> OrderAny {
    quote_order(OrderSide::Buy, quantity)
}

fn base_order(order_type: OrderType, side: OrderSide) -> OrderAny {
    let mut builder = quote_order_builder(order_type, side);
    if order_type != OrderType::Market {
        builder.trigger_price(Price::from("0.05000"));
    }

    builder
        .quantity(Quantity::from("42.82"))
        .quote_quantity(false)
        .build()
}

fn recorded_updates() -> Vec<Value> {
    let recorded: Value = serde_json::from_str(include_str!(
        "../../test_data/ws_orders_spot_market_quote_ccy.json"
    ))
    .unwrap();
    recorded["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|order| {
            let mut order = order.clone();
            order["clOrdId"] = json!(CLIENT_ORDER_ID);
            json!({"arg": recorded["arg"], "data": [order]})
        })
        .collect()
}

/// Builds one update per `(state, tradeId, fillSz, fillPx, accFillSz, avgPx)`.
fn updates(
    states: &[(&str, &str, &str, &str, &str, &str)],
    overrides: &[(&str, &str)],
) -> Vec<Value> {
    states
        .iter()
        .map(|(state, trade_id, fill_sz, fill_px, acc_fill_sz, avg_px)| {
            let mut update = recorded_updates().remove(0);

            let fill_time = if trade_id.is_empty() {
                ""
            } else {
                "1798611859012"
            };

            let fields = [
                ("state", *state),
                ("tradeId", *trade_id),
                ("fillSz", *fill_sz),
                ("fillPx", *fill_px),
                ("accFillSz", *acc_fill_sz),
                ("avgPx", *avg_px),
                ("fillTime", fill_time),
            ];

            for (key, value) in fields.iter().chain(overrides) {
                update["data"][0][key] = json!(value);
            }

            update["data"][0]["fillFeeCcy"] = update["data"][0]["feeCcy"].clone();

            update
        })
        .collect()
}

async fn run_orders(
    orders: Vec<OrderAny>,
    updates: Vec<Value>,
) -> (Vec<Value>, Vec<String>, Rc<RefCell<Cache>>) {
    run_orders_with_recovery(orders, updates, Vec::new()).await
}

/// Submits the orders and streams the updates, reconnecting the private stream at each null.
///
/// REST serves the last update and any `missed_fills` once the updates are consumed, for the open
/// order check to find.
async fn run_orders_with_recovery(
    orders: Vec<OrderAny>,
    updates: Vec<Value>,
    missed_fills: Vec<Value>,
) -> (Vec<Value>, Vec<String>, Rc<RefCell<Cache>>) {
    let mut instruments = spot_instruments();
    for (key, value) in [
        ("instId", "DOGE-USDC"),
        ("baseCcy", "DOGE"),
        ("quoteCcy", "USDC"),
        ("lotSz", "0.01"),
        ("minSz", "0.01"),
        ("tickSz", "0.00001"),
    ] {
        instruments["data"][0][key] = json!(value);
    }

    let instrument = parse_spot_instrument(instruments.clone());
    let (addr, venue) = start_venue_with_instruments(None, instruments).await;
    let balances = [("DOGE", "1000", ""), ("USDC", "1000", "")];
    *venue.balance_response.lock().await = Some(crate::common::balance_response(&balances));

    let mut exec_engine = LiveExecutionEngineConfig {
        reconciliation: false,
        ..Default::default()
    };

    if !missed_fills.is_empty() {
        exec_engine.open_check_interval_secs = Some(0.05);
        exec_engine.open_check_threshold_ms = 0;
        exec_engine.open_check_open_only = false;
        exec_engine.open_check_lookback_mins = None; // The recorded updates are older than any lookback
    }

    let mut node = build_okx_node(addr, exec_engine, |_| {}).unwrap();
    let events = Rc::new(RefCell::new(Vec::new()));
    node.add_strategy(SubmitOnStart {
        core: StrategyCore::new(StrategyConfig {
            strategy_id: Some(StrategyId::from("RECOVERY-001")),
            ..Default::default()
        }),
        orders,
        events: Rc::clone(&events),
        query_on: None,
    })
    .unwrap();

    let cache = Rc::clone(&node.kernel().cache);

    let quote = QuoteTick::new(
        instrument.id(),
        Price::from("0.04669"),
        Price::from("0.04670"),
        Quantity::from("1000.00"),
        Quantity::from("1000.00"),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    cache.borrow_mut().add_instrument(instrument).unwrap();
    cache.borrow_mut().add_quote(quote).unwrap();
    let handle = node.handle();

    let driver = async {
        wait_until_async(
            || async { !venue.submissions.lock().await.is_empty() },
            DEADLINE,
        )
        .await;

        for (index, pass) in updates.split(Value::is_null).enumerate() {
            if index > 0 {
                venue.updates.send(Value::Null).unwrap();
                wait_until_async(
                    || async { venue.order_subscriptions.load(Ordering::SeqCst) > index },
                    DEADLINE,
                )
                .await;
            }

            for update in pass {
                venue.updates.send(update.clone()).unwrap();
            }

            // A following account update on the same private stream proves the updates were consumed
            let sentinel_ms = get_atomic_clock_realtime().get_time_ms() + index as u64;
            let mut account = crate::common::balance_response(&balances);
            account["data"][0]["uTime"] = json!(sentinel_ms.to_string());
            venue
                .updates
                .send(json!({"arg": {"channel": "account"}, "data": account["data"]}))
                .unwrap();
            wait_until_async(
                || async {
                    cache
                        .borrow()
                        .account(&AccountId::from("OKX-001"))
                        .is_some_and(|account| {
                            account
                                .events()
                                .iter()
                                .any(|event| event.ts_event.as_u64() == sentinel_ms * 1_000_000)
                        })
                },
                DEADLINE,
            )
            .await;
        }

        if !missed_fills.is_empty() {
            let client_order_id = ClientOrderId::from(CLIENT_ORDER_ID);
            assert!(cache.borrow().order(&client_order_id).unwrap().is_open());
            *venue.fill_response.lock().await = missed_fills;
            *venue.order_response.lock().await = updates
                .last()
                .map(|update| json!({"code": "0", "msg": "", "data": update["data"]}));
            wait_until_async(
                || async { cache.borrow().order(&client_order_id).unwrap().is_closed() },
                DEADLINE,
            )
            .await;
        }

        handle.stop();
    };

    let (result, ()) = tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(node.run(), driver)
    })
    .await
    .unwrap();

    result.unwrap();
    let submissions = venue.submissions.lock().await.clone();
    let events = events.borrow().iter().filter_map(describe_event).collect();
    (submissions, events, cache)
}

fn describe_event(event: &OrderEventAny) -> Option<String> {
    match event {
        OrderEventAny::Accepted(_) => Some("accepted".to_string()),
        OrderEventAny::Updated(event) => {
            assert!(!event.reconciliation);

            let unit = if event.is_quote_quantity {
                "quote"
            } else {
                "base"
            };

            let price = event
                .price
                .map_or_else(String::new, |price| format!(" @ {price}"));
            Some(format!("updated {} {unit}{price}", event.quantity))
        }
        OrderEventAny::Filled(event) => Some(format!(
            "filled {} {} @ {} fee {}",
            event.trade_id,
            event.last_qty,
            event.last_px,
            event.commission.unwrap(),
        )),
        OrderEventAny::Initialized(_) | OrderEventAny::Submitted(_) => None,
        event => Some(format!("{:?}", event.event_type()).to_lowercase()),
    }
}

fn assert_order(
    cache: &Cache,
    (client_order_id, venue_order_id): (&str, &str),
    (status, quantity, filled_qty): (OrderStatus, &str, &str),
    position: Option<(PositionSide, &str)>,
) {
    let client_order_id = ClientOrderId::from(client_order_id);
    let order = cache.order(&client_order_id).unwrap();
    assert_eq!(
        order.venue_order_id(),
        Some(VenueOrderId::from(venue_order_id))
    );
    assert_eq!(order.status(), status);
    assert_eq!(order.quantity(), Quantity::from(quantity));
    assert_eq!(order.filled_qty(), Quantity::from(filled_qty));
    assert!(!order.is_quote_quantity());

    let positions: Vec<_> = cache
        .positions(None, None, None, None, None)
        .iter()
        .filter(|position| position.opening_order_id == client_order_id)
        .map(|position| (position.side, position.quantity))
        .collect();
    let expected: Vec<_> = position
        .into_iter()
        .map(|(side, quantity)| (side, Quantity::from(quantity)))
        .collect();
    assert_eq!(positions, expected);
}
