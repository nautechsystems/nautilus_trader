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

//! Integration tests for the [`LighterExecutionClient`].
//!
//! These tests stand up a unified Axum mock that serves the Lighter REST
//! endpoints (`/api/v1/orderBookDetails`, `/api/v1/nextNonce`,
//! `/api/v1/getMakerOnlyApiKeys`, `/api/v1/accountActiveOrders`,
//! `/api/v1/accountInactiveOrders`, `/api/v1/trades`) and the venue WebSocket (`/stream`). The
//! harness mirrors the data-client scaffolding in `tests/integration/data_client.rs`: the same
//! `TestServerState` records every inbound WS message, including signed
//! `jsonapi/sendtx` frames. Two primitives drive in-test pushes:
//! [`TestServerState::push_frame`] flushes a frame to the live socket via
//! a broadcast inbox, and `close_after_next_frame` arms a server-side
//! close so the WS layer's auto-reconnect path can be exercised.
//!
//! Coverage focuses on the public `ExecutionClient` trait surface and the
//! Lighter-specific invariants that live in `execution.rs` and
//! `websocket/dispatch.rs`: cloid registration, sendTx attribution,
//! TradeId-based fill dedup, empty-position snapshot replacement, and the
//! mass-status REST fan-out. Lower-level WS parsing and HTTP fixture
//! coverage lives in `tests/integration/websocket.rs` and `tests/integration/http.rs`.

use std::{
    cell::RefCell,
    collections::VecDeque,
    net::SocketAddr,
    path::PathBuf,
    process::Command,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use ahash::AHashSet;
use axum::{
    Router,
    body::Bytes,
    extract::{
        Query, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::{SinkExt, StreamExt};
use nautilus_common::{
    cache::Cache,
    clients::{ExecutionClient, ExecutionReportTask},
    clock::{Clock, VirtualClock},
    factories::OrderFactory,
    live::runner::{
        replace_data_event_sender, replace_exec_event_sender, replace_system_event_sender,
    },
    messages::{
        DataEvent, ExecutionEvent, ExecutionReport, SystemEvent,
        execution::{
            BatchCancelOrders, BatchModifyOrders, CancelAllOrders, CancelOrder,
            GenerateFillReports, GenerateOrderStatusReport, GenerateOrderStatusReports,
            GeneratePositionStatusReports, ModifyOrder, QueryOrder, SubmitOrder, SubmitOrderList,
        },
        system::SocketState,
    },
    msgbus::{MessageBus, set_message_bus},
    testing::wait_until_async,
};
use nautilus_core::{UUID4, UnixNanos, time::get_atomic_clock_realtime};
use nautilus_execution::engine::ExecutionEngine;
use nautilus_lighter::{
    common::{
        consts::{
            LIGHTER_NAUTILUS_INTEGRATOR_ACCOUNT_INDEX,
            LIGHTER_ROBINHOOD_NAUTILUS_INTEGRATOR_ACCOUNT_INDEX, LIGHTER_TESTNET_CHAIN_ID,
            LIGHTER_VENUE,
        },
        credential::Credential,
        enums::{LighterDeployment, LighterEnvironment, LighterTxType},
    },
    config::{LighterBinaryOptionsConfig, LighterExecutionClientConfig},
    execution::LighterExecutionClient,
    http::client::LighterHttpClient,
    signing::{
        field::Fp5,
        schnorr::Signature,
        tx::{
            CancelAllOrdersTxInfo, CancelOrderTxInfo, CreateGroupedOrdersTxInfo, CreateOrderTxInfo,
            L2TxAttributes, ModifyOrderTxInfo, OrderInfo, TxContext, compute_tx_hash,
        },
    },
};
use nautilus_live::{
    ExecutionClientCore, SocketReconnectRegistry, SocketReconnectRequestOutcome,
    manager::{ExecutionManager, ExecutionManagerConfig},
};
use nautilus_model::{
    accounts::{AccountAny, MarginAccount},
    data::{Data, QuoteTick},
    enums::{
        AccountType, ContingencyType, LiquiditySide, OmsType, OrderSide, OrderStatus, OrderType,
        PositionSide, TimeInForce, TriggerType,
    },
    events::{
        AccountState, OrderAccepted, OrderEventAny, OrderFilled, OrderPendingCancel,
        OrderPendingUpdate,
    },
    identifiers::{
        AccountId, ClientId, ClientOrderId, InstrumentId, OrderListId, PositionId, StrategyId,
        Symbol, TradeId, TraderId, Venue, VenueOrderId,
    },
    instruments::{CryptoPerpetual, CurrencyPair, Instrument, InstrumentAny},
    orders::{Order, OrderAny, OrderList, OrderTestBuilder},
    position::Position,
    reports::{FillReport, OrderStatusReport, PositionStatusReport},
    types::{AccountBalance, Currency, Money, Price, Quantity},
};
use nautilus_network::websocket::TransportBackend;
use rstest::rstest;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use secp256k1::{Message as SecpMessage, SecretKey, ecdsa};
use serde_json::{Value, json};
use sha3::{Digest, Keccak256};
use ustr::Ustr;

const PRIVATE_KEY_HEX: &str =
    "0b8e0f63c24d8baacd9d29ad4e9a4b73c4a8d2bb8b16dc4fa9d7c2e1d3a8b1f0e8d3a4c5b6e7f001";
const LIGHTER_ENV_VARS: [&str; 6] = [
    "LIGHTER_API_KEY_INDEX",
    "LIGHTER_API_SECRET",
    "LIGHTER_ACCOUNT_INDEX",
    "LIGHTER_TESTNET_API_KEY_INDEX",
    "LIGHTER_TESTNET_API_SECRET",
    "LIGHTER_TESTNET_ACCOUNT_INDEX",
];
const TEST_ACCOUNT_INDEX: u64 = 12_345;
const TEST_API_KEY_INDEX: u8 = 5;
const ECDSA_PRIVATE_KEY_HEX: &str =
    "0000000000000000000000000000000000000000000000000000000000000001";
const ECDSA_CORE_ADDRESS: &str = "0xC7CDDBF948D1F78144306AC73F197482FE035C2A";
const ECDSA_ROBINHOOD_ADDRESS: &str = "0xC928584a7e3C2EFba96CC128D0e86e28F6E35ca2";
const ETH_PERP_SYMBOL: &str = "ETH-PERP";
const ETH_SPOT_SYMBOL: &str = "ETH/USDC-SPOT";
const TEST_MARKET_INDEX: i64 = 0;
const TEST_NEXT_NONCE: i64 = 9_999;
const TEST_ORDER_NONCE: i64 = 281_474_720_725_346;
const INTEGRATOR_APPROVAL_MAX_TTL_MS: i64 = 5 * 365 * 24 * 60 * 60 * 1_000;

fn data_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test_data")
}

fn load_text(filename: &str) -> String {
    std::fs::read_to_string(data_path().join(filename))
        .unwrap_or_else(|_| panic!("failed to read {filename}"))
}

fn load_json(filename: &str) -> Value {
    serde_json::from_str(&load_text(filename)).expect("invalid json")
}

fn eth_perp_id() -> InstrumentId {
    InstrumentId::from(format!("{ETH_PERP_SYMBOL}.LIGHTER").as_str())
}

fn eth_spot_id() -> InstrumentId {
    InstrumentId::from(format!("{ETH_SPOT_SYMBOL}.LIGHTER").as_str())
}

fn client_id() -> ClientId {
    ClientId::new("LIGHTER")
}

fn trader_id() -> TraderId {
    TraderId::from("TESTER-001")
}

fn strategy_id() -> StrategyId {
    StrategyId::from("S-001")
}

fn account_id() -> AccountId {
    AccountId::from("LIGHTER-001")
}

/// Shared mock-server state for the exec-client integration tests.
///
/// Records every inbound WS message (`subscribes`, `unsubscribes`,
/// `send_txs`), REST endpoint call counts, and trade queries. Tests inject
/// venue responses via the corresponding `*_response` and
/// `next_send_tx_ack` overrides, push synthetic frames through `inbox_tx`
/// (consumed via [`Self::push_frame`]), and arm a server-side close by
/// toggling `close_after_next_frame` so the WS layer's auto-reconnect path can
/// be exercised.
#[derive(Clone)]
struct TestServerState {
    chain_id: Arc<AtomicU32>,
    connection_count: Arc<tokio::sync::Mutex<usize>>,
    total_connections: Arc<AtomicUsize>,
    order_book_details_override: Arc<tokio::sync::Mutex<Option<Value>>>,
    subscribes: Arc<tokio::sync::Mutex<Vec<Value>>>,
    unsubscribes: Arc<tokio::sync::Mutex<Vec<Value>>>,
    send_txs: Arc<tokio::sync::Mutex<Vec<Value>>>,
    rest_send_txs: Arc<tokio::sync::Mutex<Vec<Value>>>,
    account_type: Arc<tokio::sync::Mutex<Option<u8>>>,
    api_keys: Arc<tokio::sync::Mutex<Vec<Value>>>,
    api_key_queries: Arc<tokio::sync::Mutex<Vec<std::collections::HashMap<String, String>>>>,
    account_detail_calls: Arc<AtomicUsize>,
    maker_only_calls: Arc<AtomicUsize>,
    maker_only_api_key_indexes: Arc<tokio::sync::Mutex<Vec<i64>>>,
    maker_only_authorizations: Arc<tokio::sync::Mutex<Vec<String>>>,
    referral_use_calls: Arc<AtomicUsize>,
    referral_use_authorizations: Arc<tokio::sync::Mutex<Vec<String>>>,
    referral_use_requests: Arc<tokio::sync::Mutex<Vec<std::collections::HashMap<String, String>>>>,
    next_referral_use_response: Arc<tokio::sync::Mutex<Option<Value>>>,
    active_orders_calls: Arc<AtomicUsize>,
    active_orders_queries: Arc<tokio::sync::Mutex<Vec<std::collections::HashMap<String, String>>>>,
    account_orders_calls: Arc<AtomicUsize>,
    account_orders_response_blocked: Arc<AtomicBool>,
    account_orders_response_release: Arc<tokio::sync::Notify>,
    active_orders_response_blocked: Arc<AtomicBool>,
    active_orders_response_release: Arc<tokio::sync::Notify>,
    tx_calls: Arc<AtomicUsize>,
    inactive_orders_calls: Arc<AtomicUsize>,
    inactive_orders_response_blocked: Arc<AtomicBool>,
    inactive_orders_response_release: Arc<tokio::sync::Notify>,
    trades_calls: Arc<AtomicUsize>,
    trades_queries: Arc<tokio::sync::Mutex<Vec<std::collections::HashMap<String, String>>>>,
    events_calls: Arc<AtomicUsize>,
    events_queries: Arc<tokio::sync::Mutex<Vec<std::collections::HashMap<String, String>>>>,
    events_responses: Arc<tokio::sync::Mutex<VecDeque<Value>>>,
    account_bo_positions: Arc<tokio::sync::Mutex<Option<Value>>>,
    active_orders_response: Arc<tokio::sync::Mutex<Option<Value>>>,
    account_orders_response: Arc<tokio::sync::Mutex<Option<Value>>>,
    active_orders_responses: Arc<tokio::sync::Mutex<VecDeque<Value>>>,
    tx_responses: Arc<tokio::sync::Mutex<VecDeque<Value>>>,
    tx_responses_by_nonce: Arc<tokio::sync::Mutex<std::collections::HashMap<i64, Value>>>,
    tx_response_blocked: Arc<AtomicBool>,
    tx_response_started: tokio::sync::broadcast::Sender<i64>,
    tx_response_release: Arc<tokio::sync::Notify>,
    inactive_orders_response: Arc<tokio::sync::Mutex<Option<Value>>>,
    inactive_orders_responses: Arc<tokio::sync::Mutex<VecDeque<Value>>>,
    inactive_orders_unscoped_response: Arc<tokio::sync::Mutex<Option<Value>>>,
    trades_response: Arc<tokio::sync::Mutex<Option<Value>>>,
    trades_responses: Arc<tokio::sync::Mutex<VecDeque<Value>>>,
    next_rest_send_tx_response: Arc<tokio::sync::Mutex<Option<Value>>>,
    next_send_tx_ack: Arc<tokio::sync::Mutex<Option<Value>>>,
    next_nonce: Arc<AtomicI64>,
    next_nonce_requested: tokio::sync::broadcast::Sender<i64>,
    next_nonce_response_ready: tokio::sync::broadcast::Sender<i64>,
    next_nonce_response_delay_ms: Arc<AtomicU64>,
    send_tx_completed: tokio::sync::broadcast::Sender<()>,
    inbox_tx: tokio::sync::broadcast::Sender<Option<String>>,
    close_after_next_frame: Arc<AtomicBool>,
    subscribe_ack_delay_ms: Arc<AtomicU64>,
    tx_hash_seq: Arc<AtomicI64>,
    // Mirrors the real venue contract: after each `account_all_*` subscribe
    // ack the venue emits a typed `subscribed/account_all_*` frame so the
    // execution client can clear the strict-await readiness gate even on a
    // fresh account. Disable in tests that want to drive readiness manually.
    auto_emit_account_subscribed_frames: Arc<AtomicBool>,
}

impl Default for TestServerState {
    fn default() -> Self {
        let (inbox_tx, _) = tokio::sync::broadcast::channel(64);
        let (next_nonce_requested, _) = tokio::sync::broadcast::channel(16);
        let (next_nonce_response_ready, _) = tokio::sync::broadcast::channel(16);
        let (send_tx_completed, _) = tokio::sync::broadcast::channel(64);
        let (tx_response_started, _) = tokio::sync::broadcast::channel(16);

        Self {
            chain_id: Arc::new(AtomicU32::new(LIGHTER_TESTNET_CHAIN_ID)),
            connection_count: Arc::new(tokio::sync::Mutex::new(0)),
            total_connections: Arc::new(AtomicUsize::new(0)),
            order_book_details_override: Arc::new(tokio::sync::Mutex::new(None)),
            subscribes: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            unsubscribes: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            send_txs: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            rest_send_txs: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            account_type: Arc::new(tokio::sync::Mutex::new(Some(0))),
            api_keys: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            api_key_queries: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            account_detail_calls: Arc::new(AtomicUsize::new(0)),
            maker_only_calls: Arc::new(AtomicUsize::new(0)),
            maker_only_api_key_indexes: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            maker_only_authorizations: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            referral_use_calls: Arc::new(AtomicUsize::new(0)),
            referral_use_authorizations: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            referral_use_requests: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            next_referral_use_response: Arc::new(tokio::sync::Mutex::new(None)),
            active_orders_calls: Arc::new(AtomicUsize::new(0)),
            active_orders_queries: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            account_orders_calls: Arc::new(AtomicUsize::new(0)),
            account_orders_response_blocked: Arc::new(AtomicBool::new(false)),
            account_orders_response_release: Arc::new(tokio::sync::Notify::new()),
            active_orders_response_blocked: Arc::new(AtomicBool::new(false)),
            active_orders_response_release: Arc::new(tokio::sync::Notify::new()),
            tx_calls: Arc::new(AtomicUsize::new(0)),
            inactive_orders_calls: Arc::new(AtomicUsize::new(0)),
            inactive_orders_response_blocked: Arc::new(AtomicBool::new(false)),
            inactive_orders_response_release: Arc::new(tokio::sync::Notify::new()),
            trades_calls: Arc::new(AtomicUsize::new(0)),
            trades_queries: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            events_calls: Arc::new(AtomicUsize::new(0)),
            events_queries: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            events_responses: Arc::new(tokio::sync::Mutex::new(VecDeque::new())),
            account_bo_positions: Arc::new(tokio::sync::Mutex::new(None)),
            active_orders_response: Arc::new(tokio::sync::Mutex::new(None)),
            account_orders_response: Arc::new(tokio::sync::Mutex::new(None)),
            active_orders_responses: Arc::new(tokio::sync::Mutex::new(VecDeque::new())),
            tx_responses: Arc::new(tokio::sync::Mutex::new(VecDeque::new())),
            tx_responses_by_nonce: Arc::new(tokio::sync::Mutex::new(
                std::collections::HashMap::new(),
            )),
            tx_response_blocked: Arc::new(AtomicBool::new(false)),
            tx_response_started,
            tx_response_release: Arc::new(tokio::sync::Notify::new()),
            inactive_orders_response: Arc::new(tokio::sync::Mutex::new(None)),
            inactive_orders_responses: Arc::new(tokio::sync::Mutex::new(VecDeque::new())),
            inactive_orders_unscoped_response: Arc::new(tokio::sync::Mutex::new(None)),
            trades_response: Arc::new(tokio::sync::Mutex::new(None)),
            trades_responses: Arc::new(tokio::sync::Mutex::new(VecDeque::new())),
            next_rest_send_tx_response: Arc::new(tokio::sync::Mutex::new(None)),
            next_send_tx_ack: Arc::new(tokio::sync::Mutex::new(None)),
            next_nonce: Arc::new(AtomicI64::new(TEST_NEXT_NONCE)),
            next_nonce_requested,
            next_nonce_response_ready,
            next_nonce_response_delay_ms: Arc::new(AtomicU64::new(0)),
            send_tx_completed,
            inbox_tx,
            close_after_next_frame: Arc::new(AtomicBool::new(false)),
            subscribe_ack_delay_ms: Arc::new(AtomicU64::new(0)),
            tx_hash_seq: Arc::new(AtomicI64::new(0)),
            auto_emit_account_subscribed_frames: Arc::new(AtomicBool::new(true)),
        }
    }
}

impl TestServerState {
    async fn subscribes(&self) -> Vec<Value> {
        self.subscribes.lock().await.clone()
    }

    async fn send_txs(&self) -> Vec<Value> {
        self.send_txs.lock().await.clone()
    }

    async fn rest_send_txs(&self) -> Vec<Value> {
        self.rest_send_txs.lock().await.clone()
    }

    async fn maker_only_authorizations(&self) -> Vec<String> {
        self.maker_only_authorizations.lock().await.clone()
    }

    async fn referral_use_requests(&self) -> Vec<std::collections::HashMap<String, String>> {
        self.referral_use_requests.lock().await.clone()
    }

    fn push_frame(&self, frame: &Value) {
        let _ = self.inbox_tx.send(Some(frame.to_string()));
    }

    fn force_close_sockets(&self) {
        let _ = self.inbox_tx.send(None);
    }
}

async fn order_book_details(State(state): State<Arc<TestServerState>>) -> Response {
    if let Some(body) = state.order_book_details_override.lock().await.clone() {
        return (StatusCode::OK, body.to_string()).into_response();
    }

    (StatusCode::OK, load_text("http_order_book_details.json")).into_response()
}

async fn account(State(state): State<Arc<TestServerState>>) -> Response {
    state.account_detail_calls.fetch_add(1, Ordering::Relaxed);
    let mut response = load_json("http_account.json");
    if let Some(account_type) = *state.account_type.lock().await {
        response["accounts"][0]["account_type"] = Value::from(account_type);

        if let Some(bo_positions) = state.account_bo_positions.lock().await.clone() {
            response["accounts"][0]["bo_positions"] = bo_positions;
        }
    } else {
        response["accounts"] = Value::Array(Vec::new());
    }

    (StatusCode::OK, response.to_string()).into_response()
}

async fn events(
    State(state): State<Arc<TestServerState>>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    state.events_calls.fetch_add(1, Ordering::SeqCst);
    state.events_queries.lock().await.push(query);

    let body = state
        .events_responses
        .lock()
        .await
        .pop_front()
        .unwrap_or_else(|| json!({"code": 200, "next_cursor": 0, "events": []}));

    (StatusCode::OK, body.to_string()).into_response()
}

async fn api_keys(
    State(state): State<Arc<TestServerState>>,
    headers: HeaderMap,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    assert!(!headers.contains_key("authorization"));
    state.api_key_queries.lock().await.push(query);
    let body = json!({"code": 200, "api_keys": &*state.api_keys.lock().await}).to_string();
    (StatusCode::OK, body).into_response()
}

async fn next_nonce(State(state): State<Arc<TestServerState>>) -> Response {
    // Tests can advance the venue baseline independently of acknowledgements
    let nonce = state.next_nonce.load(Ordering::Acquire);
    let _ = state.next_nonce_requested.send(nonce);
    let delay_ms = state.next_nonce_response_delay_ms.load(Ordering::Acquire);
    if delay_ms > 0 {
        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
    }

    let body = json!({"code": 200, "nonce": nonce}).to_string();
    let _ = state.next_nonce_response_ready.send(nonce);
    (StatusCode::OK, body).into_response()
}

async fn maker_only_api_keys(
    State(state): State<Arc<TestServerState>>,
    headers: HeaderMap,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    state.maker_only_calls.fetch_add(1, Ordering::Relaxed);
    let authorization = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();

    if authorization.is_empty()
        || query.get("account_index").map(String::as_str) != Some("12345")
        || query.contains_key("auth")
        || query.contains_key("authorization")
    {
        return (
            StatusCode::BAD_REQUEST,
            json!({"code":400,"message":"unexpected maker-only request"}).to_string(),
        )
            .into_response();
    }

    state
        .maker_only_authorizations
        .lock()
        .await
        .push(authorization);
    let api_key_indexes = state.maker_only_api_key_indexes.lock().await.clone();

    (
        StatusCode::OK,
        json!({"code":200,"api_key_indexes":api_key_indexes}).to_string(),
    )
        .into_response()
}

async fn referral_use(
    State(state): State<Arc<TestServerState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    state.referral_use_calls.fetch_add(1, Ordering::Relaxed);
    let authorization = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let content_type = headers
        .get("content-type")
        .and_then(|value| value.to_str().ok());
    let fields = url::form_urlencoded::parse(&body)
        .into_owned()
        .collect::<std::collections::HashMap<String, String>>();

    if authorization.is_empty()
        || content_type != Some("application/x-www-form-urlencoded")
        || fields.get("l1_address").map(String::as_str)
            != Some("0x0000000000000000000000000000000000000000")
        || fields.get("referral_code").map(String::as_str) != Some("NAUTILUS")
    {
        return (
            StatusCode::BAD_REQUEST,
            json!({"code":400,"message":"unexpected referral use request"}).to_string(),
        )
            .into_response();
    }

    state
        .referral_use_authorizations
        .lock()
        .await
        .push(authorization);
    state.referral_use_requests.lock().await.push(fields);

    if let Some(response) = state.next_referral_use_response.lock().await.take() {
        return (StatusCode::OK, response.to_string()).into_response();
    }

    (
        StatusCode::OK,
        json!({"code":200,"message":null}).to_string(),
    )
        .into_response()
}

async fn account_active_orders(
    State(state): State<Arc<TestServerState>>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    state.active_orders_queries.lock().await.push(query);
    let queued = state.active_orders_responses.lock().await.pop_front();
    let body = if let Some(body) = queued {
        body
    } else {
        state
            .active_orders_response
            .lock()
            .await
            .clone()
            .unwrap_or_else(|| json!({"code":200,"orders":[]}))
    };

    let release = state.active_orders_response_release.notified();
    tokio::pin!(release);
    release.as_mut().enable();
    let blocked = state.active_orders_response_blocked.load(Ordering::Acquire);
    state.active_orders_calls.fetch_add(1, Ordering::Release);

    if blocked {
        release.await;
    }

    (StatusCode::OK, body.to_string()).into_response()
}

async fn account_orders(
    State(state): State<Arc<TestServerState>>,
    Query(_query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let release = state.account_orders_response_release.notified();
    tokio::pin!(release);
    release.as_mut().enable();
    let blocked = state
        .account_orders_response_blocked
        .load(Ordering::Acquire);
    state.account_orders_calls.fetch_add(1, Ordering::Release);

    if blocked {
        release.await;
    }

    let body = state
        .account_orders_response
        .lock()
        .await
        .clone()
        .unwrap_or_else(|| json!({"code":200,"orders":[]}));
    (StatusCode::OK, body.to_string()).into_response()
}

async fn tx(
    State(state): State<Arc<TestServerState>>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    state.tx_calls.fetch_add(1, Ordering::Relaxed);

    let Some(tx_hash) = query
        .get("value")
        .filter(|_| query.get("by").map(String::as_str) == Some("hash"))
    else {
        return (
            StatusCode::BAD_REQUEST,
            json!({"code":20001,"message":"unexpected transaction query"}).to_string(),
        )
            .into_response();
    };

    let frames = state.send_txs.lock().await;

    let matched = frames.iter().rev().find_map(|frame| {
        let transactions: Vec<_> = if frame["type"] == "jsonapi/sendtxbatch" {
            let types: Vec<u8> =
                serde_json::from_str(frame["data"]["tx_types"].as_str().unwrap()).unwrap();
            types.into_iter().zip(batch_tx_infos(frame)).collect()
        } else {
            vec![(send_tx_type(frame), send_tx_info(frame))]
        };

        transactions.into_iter().find(|(kind, info)| {
            matches!(kind, 14..=17)
                && order_tx_hash(*kind, info, state.chain_id.load(Ordering::Relaxed)) == *tx_hash
        })
    });

    drop(frames);

    let Some((tx_type, info)) = matched else {
        return (
            StatusCode::BAD_REQUEST,
            json!({"code":21500,"message":"transaction not found"}).to_string(),
        )
            .into_response();
    };

    let nonce = info["Nonce"].as_i64().unwrap();
    let keyed = state
        .tx_responses_by_nonce
        .lock()
        .await
        .get(&nonce)
        .cloned();

    let Some(mut body) = (if keyed.is_some() {
        keyed
    } else {
        state
            .tx_responses
            .lock()
            .await
            .pop_front()
            .or_else(|| (tx_type == 16).then(|| json!({"status": 2,"event_info":""})))
    }) else {
        return (
            StatusCode::BAD_REQUEST,
            json!({"code":21500,"message":"transaction not found"}).to_string(),
        )
            .into_response();
    };

    if let Some(client_index) = info["ClientOrderIndex"].as_i64() {
        let client_index_str = client_index.to_string();

        for key in ["event_info", "info"] {
            if let Some(text) = body.get(key).and_then(Value::as_str)
                && text.contains("__CLOID_INDEX__")
            {
                body[key] = json!(text.replace("\"__CLOID_INDEX__\"", &client_index_str));
            }
        }
    }

    if body["code"].as_i64().is_some_and(|code| code != 200) {
        return (StatusCode::OK, body.to_string()).into_response();
    }

    let object = body
        .as_object_mut()
        .expect("transaction fixture must be an object");
    object.insert("code".to_string(), json!(200));
    object.entry("hash").or_insert_with(|| json!(tx_hash));
    object.entry("type").or_insert_with(|| json!(tx_type));
    object
        .entry("info")
        .or_insert_with(|| json!(info.to_string()));
    object
        .entry("account_index")
        .or_insert_with(|| info["AccountIndex"].clone());
    object
        .entry("api_key_index")
        .or_insert_with(|| info["ApiKeyIndex"].clone());
    object
        .entry("nonce")
        .or_insert_with(|| info["Nonce"].clone());

    let release = state.tx_response_release.notified();
    tokio::pin!(release);
    release.as_mut().enable();

    if state.tx_response_blocked.load(Ordering::Acquire) {
        let _ = state.tx_response_started.send(nonce);
        release.await;
    }

    (StatusCode::OK, body.to_string()).into_response()
}

async fn account_inactive_orders(
    State(state): State<Arc<TestServerState>>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let queued = state.inactive_orders_responses.lock().await.pop_front();
    let body = if let Some(body) = queued {
        body
    } else if !query.contains_key("market_id")
        && let Some(body) = state.inactive_orders_unscoped_response.lock().await.clone()
    {
        body
    } else {
        state
            .inactive_orders_response
            .lock()
            .await
            .clone()
            .unwrap_or_else(|| json!({"code":200,"orders":[]}))
    };

    let release = state.inactive_orders_response_release.notified();
    tokio::pin!(release);
    release.as_mut().enable();
    let blocked = state
        .inactive_orders_response_blocked
        .load(Ordering::Acquire);
    state.inactive_orders_calls.fetch_add(1, Ordering::Release);

    if blocked {
        release.await;
    }

    (StatusCode::OK, body.to_string()).into_response()
}

async fn trades(
    State(state): State<Arc<TestServerState>>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    state.trades_calls.fetch_add(1, Ordering::Relaxed);
    state.trades_queries.lock().await.push(query);

    if let Some(body) = state.trades_responses.lock().await.pop_front() {
        return (StatusCode::OK, body.to_string()).into_response();
    }

    if let Some(body) = state.trades_response.lock().await.clone() {
        return (StatusCode::OK, body.to_string()).into_response();
    }

    (StatusCode::OK, json!({"code":200,"trades":[]}).to_string()).into_response()
}

async fn handle_ws_upgrade(
    ws: WebSocketUpgrade,
    State(state): State<Arc<TestServerState>>,
) -> Response {
    ws.on_upgrade(move |socket| handle_socket(socket, state))
}

/// Build the typed `subscribed/account_all_*` payload the venue emits after
/// each account subscribe ack. Returns `None` for non-account channels.
pub(super) fn account_subscribed_frame(channel: &str) -> Option<Value> {
    if channel.starts_with("account_tx:") {
        Some(json!({"type": "subscribed/account_tx", "channel": channel}))
    } else if channel.starts_with("account_all_orders:") {
        Some(json!({
            "type": "subscribed/account_all_orders",
            "channel": channel,
            "orders": {},
        }))
    } else if channel.starts_with("account_all_trades:") {
        Some(json!({
            "type": "subscribed/account_all_trades",
            "channel": channel,
            "trades": [],
            "total_volume": "0",
            "monthly_volume": "0",
            "weekly_volume": "0",
            "daily_volume": "0",
        }))
    } else if channel.starts_with("account_all_positions:") {
        Some(json!({
            "type": "subscribed/account_all_positions",
            "channel": channel,
            "positions": {},
            "shares": [],
        }))
    } else if channel.starts_with("account_all_assets:") {
        Some(json!({
            "type": "subscribed/account_all_assets",
            "channel": channel,
            "assets": {},
            "timestamp": 1_700_000_000_000_u64,
        }))
    } else if channel.starts_with("user_stats:") {
        Some(json!({
            "type": "subscribed/user_stats",
            "channel": channel,
            "stats": {
                "account_trading_mode": 0,
                "available_balance": "0",
                "buying_power": "0",
                "collateral": "0",
                "leverage": "0",
                "margin_usage": "0",
                "portfolio_value": "0"
            },
            "timestamp": 1_700_000_000_000_u64,
        }))
    } else {
        None
    }
}

async fn handle_socket(socket: WebSocket, state: Arc<TestServerState>) {
    state.total_connections.fetch_add(1, Ordering::Release);

    {
        let mut count = state.connection_count.lock().await;
        *count += 1;
    }

    let (mut sink, mut stream) = socket.split();
    let _ = sink
        .send(Message::Text(
            json!({"type":"connected"}).to_string().into(),
        ))
        .await;

    let mut inbox = state.inbox_tx.subscribe();

    loop {
        tokio::select! {
            biased;
            // Direct frame pushes from tests. The broadcast channel may
            // surface lagged errors when many frames are queued before
            // the socket subscribes; those are non-fatal so the loop
            // continues.
            inbox_msg = inbox.recv() => {
                match inbox_msg {
                    Ok(Some(frame)) => {
                        if sink.send(Message::Text(frame.into())).await.is_err() {
                            break;
                        }
                    }
                    Ok(None) => {
                        let _ = sink.send(Message::Close(None)).await;
                        break;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {}
                }
            }
            // Inbound from the client.
            next = stream.next() => {
                let Some(Ok(message)) = next else { break };
                match message {
            Message::Text(text) => {
                let Ok(value) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                let kind = value.get("type").and_then(Value::as_str).unwrap_or("");
                let should_close = state.close_after_next_frame.swap(false, Ordering::Relaxed);

                match kind {
                    "subscribe" => {
                        state.subscribes.lock().await.push(value.clone());

                        let channel = value
                            .get("channel")
                            .and_then(Value::as_str)
                            .map_or_default(|s| s.replace('/', ":"));

                        let ack_delay_ms =
                            state.subscribe_ack_delay_ms.load(Ordering::Relaxed);

                        if ack_delay_ms > 0 {
                            tokio::time::sleep(Duration::from_millis(ack_delay_ms)).await;
                        }
                        let ack = json!({"type":"subscribed", "channel": channel});
                        if sink
                            .send(Message::Text(ack.to_string().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }

                        if state
                            .auto_emit_account_subscribed_frames
                            .load(Ordering::Relaxed)
                            && let Some(typed) = account_subscribed_frame(&channel)
                            && sink
                                .send(Message::Text(typed.to_string().into()))
                                .await
                                .is_err()
                        {
                            break;
                        }
                    }
                    "unsubscribe" => {
                        state.unsubscribes.lock().await.push(value.clone());

                        let channel = value
                            .get("channel")
                            .and_then(Value::as_str)
                            .map_or_default(|s| s.replace('/', ":"));

                        let ack = json!({"type":"unsubscribed", "channel": channel});
                        if sink
                            .send(Message::Text(ack.to_string().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    "jsonapi/sendtxbatch" => {
                        state.send_txs.lock().await.push(value.clone());
                        let infos = batch_tx_infos(&value);
                        let types: Vec<u8> = serde_json::from_str(value["data"]["tx_types"].as_str().unwrap()).unwrap();
                        let hashes: Vec<_> = types.into_iter().zip(&infos).map(|(kind, info)| order_tx_hash(kind, info, state.chain_id.load(Ordering::Relaxed))).collect();
                        let mut ack = state.next_send_tx_ack.lock().await.take().unwrap_or_else(|| json!({"code": 200, "tx_hash": hashes}));
                        if ack.is_null() {
                            let _ = state.send_tx_completed.send(());
                            continue;
                        }
                        ack["type"] = json!("jsonapi/sendtxbatch");
                        ack["id"] = value["data"]["id"].clone();
                        if sink.send(Message::Text(ack.to_string().into())).await.is_err() { break; }
                        let _ = state.send_tx_completed.send(());
                    }
                    "jsonapi/sendtx" => {
                        state.send_txs.lock().await.push(value);

                        // Ack so the handler clears the pending sendTx head.
                        // No `tx_hash`: the mock cannot recompute the
                        // Poseidon hash, and a fabricated one would go
                        // unattributed. Tests drive venue rejections via the
                        // `next_send_tx_ack` override.
                        let ack = state
                            .next_send_tx_ack
                            .lock()
                            .await
                            .take()
                            .unwrap_or_else(|| {
                                json!({
                                    "type": "jsonapi/sendtx",
                                    "code": 200,
                                })
                            });

                        if !ack.is_null()
                            && sink
                            .send(Message::Text(ack.to_string().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                        let _ = state.send_tx_completed.send(());
                    }
                    _ => {}
                }

                if should_close {
                    let _ = sink.send(Message::Close(None)).await;
                    break;
                }
            }
            Message::Ping(payload) if sink.send(Message::Pong(payload.clone())).await.is_err() => {
                break;
            }
            Message::Close(_) => break,
            _ => {}
                }
            }
        }
    }

    let mut count = state.connection_count.lock().await;
    *count = count.saturating_sub(1);
}

fn build_router(state: Arc<TestServerState>) -> Router {
    Router::new()
        .route("/api/v1/orderBookDetails", get(order_book_details))
        .route("/api/v1/events", get(events))
        .route("/api/v1/account", get(account))
        .route("/api/v1/apikeys", get(api_keys))
        .route("/api/v1/nextNonce", get(next_nonce))
        .route("/api/v1/getMakerOnlyApiKeys", get(maker_only_api_keys))
        .route("/api/v1/referral/use", post(referral_use))
        .route("/api/v1/accountOrders", get(account_orders))
        .route("/api/v1/accountActiveOrders", get(account_active_orders))
        .route(
            "/api/v1/accountInactiveOrders",
            get(account_inactive_orders),
        )
        .route("/api/v1/trades", get(trades))
        .route("/api/v1/tx", get(tx))
        .route("/api/v1/sendTx", post(send_tx_post_stub))
        .route("/api/v1/sendTxBatch", post(send_tx_batch_post_stub))
        .route("/stream", get(handle_ws_upgrade))
        .with_state(state)
}

async fn send_tx_post_stub(State(state): State<Arc<TestServerState>>, body: Bytes) -> Response {
    let body = String::from_utf8_lossy(&body);
    let tx_type: u8 = multipart_field(&body, "tx_type")
        .parse()
        .expect("tx_type field must be a u8");
    let tx_info: Value =
        serde_json::from_str(&multipart_field(&body, "tx_info")).expect("tx_info must be JSON");

    state
        .rest_send_txs
        .lock()
        .await
        .push(json!({"tx_type": tx_type, "tx_info": tx_info}));

    let response = state
        .next_rest_send_tx_response
        .lock()
        .await
        .take()
        .unwrap_or_else(|| {
            json!({
                "code": 200,
                "tx_hash": "deadbeef",
                "predicted_execution_time_ms": 1,
                "volume_quota_remaining": 123,
            })
        });

    (StatusCode::OK, response.to_string()).into_response()
}

async fn send_tx_batch_post_stub(
    State(state): State<Arc<TestServerState>>,
    body: Bytes,
) -> Response {
    let body = String::from_utf8_lossy(&body);
    let tx_types: Value = serde_json::from_str(&multipart_field(&body, "tx_types"))
        .expect("tx_types field must be JSON");
    let tx_infos: Value = serde_json::from_str(&multipart_field(&body, "tx_infos"))
        .expect("tx_infos field must be JSON");
    let tx_count = tx_types.as_array().map_or(0, Vec::len);

    state.send_txs.lock().await.push(
        json!({"type":"jsonapi/sendtxbatch","data":{"tx_types":tx_types,"tx_infos":tx_infos}}),
    );

    let ack = state
        .next_send_tx_ack
        .lock()
        .await
        .take()
        .unwrap_or_else(|| {
            let start = state
                .tx_hash_seq
                .fetch_add(tx_count as i64, Ordering::Relaxed);
            let tx_hashes = (0..tx_count)
                .map(|i| Value::String(format!("0000{:016x}", start + i as i64)))
                .collect::<Vec<_>>();
            json!({
                "code": 200,
                "tx_hash": tx_hashes,
                "predicted_execution_time_ms": 1,
                "volume_quota_remaining": 123,
            })
        });

    (StatusCode::OK, ack.to_string()).into_response()
}

fn multipart_field(body: &str, name: &str) -> String {
    let marker = format!("name=\"{name}\"");
    let after_name = body
        .split(&marker)
        .nth(1)
        .unwrap_or_else(|| panic!("missing multipart field {name}"));
    let after_header = after_name
        .split("\r\n\r\n")
        .nth(1)
        .unwrap_or_else(|| panic!("missing multipart value for {name}"));
    after_header
        .split("\r\n--")
        .next()
        .unwrap_or_default()
        .to_string()
}

async fn start_server() -> (SocketAddr, Arc<TestServerState>) {
    let state = Arc::new(TestServerState::default());
    let router = build_router(Arc::clone(&state));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind listener");
    let addr = listener.local_addr().expect("local addr");

    tokio::spawn(async move {
        axum::serve(listener, router).await.expect("serve");
    });

    wait_until_async(
        || async { tokio::net::TcpStream::connect(addr).await.is_ok() },
        Duration::from_secs(2),
    )
    .await;
    (addr, state)
}

pub(super) fn build_config(addr: SocketAddr) -> LighterExecutionClientConfig {
    // Pin every credential field explicitly so a stray `LIGHTER_*` env var
    // cannot leak into a test.
    LighterExecutionClientConfig {
        account_id: account_id(),
        account_index: Some(TEST_ACCOUNT_INDEX),
        api_key_index: Some(TEST_API_KEY_INDEX),
        private_key: Some(PRIVATE_KEY_HEX.into()),
        base_url_http: Some(format!("http://{addr}")),
        base_url_ws: Some(format!("ws://{addr}/stream")),
        proxy_url: None,
        environment: LighterEnvironment::Testnet,
        deployment: LighterDeployment::default(),
        venue: None,
        http_timeout_secs: 5,
        ws_timeout_secs: 5,
        market_order_slippage_bps: 50,
        rest_quota_per_min: None,
        sendtx_quota_per_min: None,
        transport_backend: TransportBackend::default(),
        use_gtd: true,
        scheduled_cancel_timeout_secs: None,
        binary_options: None,
    }
}

fn build_config_no_credentials(addr: SocketAddr) -> LighterExecutionClientConfig {
    LighterExecutionClientConfig {
        private_key: None,
        account_index: None,
        api_key_index: None,
        ..build_config(addr)
    }
}

fn build_config_ecdsa(
    addr: SocketAddr,
    deployment: LighterDeployment,
    environment: LighterEnvironment,
) -> LighterExecutionClientConfig {
    LighterExecutionClientConfig {
        deployment,
        environment,
        venue: Some(*LIGHTER_VENUE),
        private_key: Some(ECDSA_PRIVATE_KEY_HEX.into()),
        ..build_config(addr)
    }
}

fn test_perp_instrument() -> InstrumentAny {
    InstrumentAny::CryptoPerpetual(
        CryptoPerpetual::builder()
            .instrument_id(eth_perp_id())
            .raw_symbol(Symbol::new(ETH_PERP_SYMBOL))
            .base_currency(Currency::from("ETH"))
            .quote_currency(Currency::from("USDC"))
            .settlement_currency(Currency::from("USDC"))
            .is_inverse(false)
            .price_precision(2)
            .size_precision(4)
            .price_increment(Price::from("0.01"))
            .size_increment(Quantity::from("0.0001"))
            .min_notional(Money::from("10.000000 USDC"))
            .ts_event(UnixNanos::default())
            .ts_init(UnixNanos::default())
            .build()
            .unwrap(),
    )
}

fn test_spot_instrument() -> InstrumentAny {
    InstrumentAny::CurrencyPair(
        CurrencyPair::builder()
            .instrument_id(eth_spot_id())
            .raw_symbol(Symbol::new("ETH/USDC"))
            .base_currency(Currency::from("ETH"))
            .quote_currency(Currency::from("USDC"))
            .price_precision(4)
            .size_precision(2)
            .price_increment(Price::from("0.0001"))
            .size_increment(Quantity::from("0.01"))
            .min_quantity(Quantity::from("0.01"))
            .min_notional(Money::from("1.0000 USDC"))
            .ts_event(UnixNanos::default())
            .ts_init(UnixNanos::default())
            .build()
            .unwrap(),
    )
}

fn build_cache_with_account_and_instrument() -> Rc<RefCell<Cache>> {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let instrument = test_perp_instrument();
    cache
        .borrow_mut()
        .add_instrument(instrument)
        .expect("add instrument");
    add_test_account(&cache);
    cache
}

fn add_test_account(cache: &Rc<RefCell<Cache>>) {
    let state = AccountState::new(
        account_id(),
        AccountType::Margin,
        vec![AccountBalance::new(
            Money::from("10000.000000 USDC"),
            Money::from("0.000000 USDC"),
            Money::from("10000.000000 USDC"),
        )],
        vec![],
        true,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        None,
    );

    let account = AccountAny::Margin(MarginAccount::new(state, true));
    cache
        .borrow_mut()
        .add_account(account)
        .expect("add account");
}

fn build_client(
    addr: SocketAddr,
) -> (
    LighterExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
) {
    build_client_with(build_config(addr))
}

fn build_client_mainnet(
    addr: SocketAddr,
    deployment: LighterDeployment,
) -> (
    LighterExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
) {
    let mut config = build_config(addr);
    config.environment = LighterEnvironment::Mainnet;
    config.deployment = deployment;
    config.venue = Some(*LIGHTER_VENUE);
    build_client_with(config)
}

fn build_client_with(
    config: LighterExecutionClientConfig,
) -> (
    LighterExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
) {
    let cache = build_cache_with_account_and_instrument();
    build_client_with_cache(config, cache)
}

pub(super) fn build_client_with_data_rx(
    config: LighterExecutionClientConfig,
) -> (
    LighterExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    Rc<RefCell<Cache>>,
) {
    let (data_sender, data_receiver) = tokio::sync::mpsc::unbounded_channel();
    replace_data_event_sender(data_sender);
    let (client, rx, cache) = build_client_with(config);
    (client, rx, data_receiver, cache)
}

fn drain_published_instruments(
    data_rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) -> std::collections::HashMap<InstrumentId, InstrumentAny> {
    let mut instruments = std::collections::HashMap::new();

    while let Ok(event) = data_rx.try_recv() {
        if let DataEvent::Data(Data::Instrument(instrument)) = event {
            instruments.insert(instrument.id(), *instrument);
        }
    }

    instruments
}

async fn await_bo_position_coverage(
    client: &LighterExecutionClient,
    instrument_id: Option<InstrumentId>,
    expected_covered: bool,
) {
    let cmd = GeneratePositionStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        instrument_id,
        None,
        None,
        None,
        None,
        None,
    );

    wait_until_async(
        || async {
            client.generate_position_status_reports(&cmd).await.is_ok() == expected_covered
        },
        Duration::from_secs(2),
    )
    .await;
}

async fn await_next_nonce_response(
    rx: &mut tokio::sync::broadcast::Receiver<i64>,
    expected: i64,
    timeout: Duration,
) {
    tokio::time::timeout(timeout, async {
        loop {
            match rx.recv().await {
                Ok(nonce) if nonce == expected => break,
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    panic!("nextNonce response channel closed before delivering {expected}")
                }
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for nextNonce response {expected}"));
}

async fn submit_until_nonce_ready(
    client: &LighterExecutionClient,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    order: &OrderAny,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);

    loop {
        client.submit_order(submit_command(order)).unwrap();
        let event = next_order_event(rx, Duration::from_secs(2))
            .await
            .expect("expected order event");

        match event {
            OrderEventAny::Submitted(ev) if ev.client_order_id == order.client_order_id() => {
                return;
            }
            OrderEventAny::Denied(ev)
                if ev.client_order_id == order.client_order_id()
                    && ev.reason.as_str().contains("nonce refresh")
                    && tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            other => panic!("unexpected order event while waiting for nonce readiness: {other:?}"),
        }
    }
}

fn build_client_with_cache(
    config: LighterExecutionClientConfig,
    cache: Rc<RefCell<Cache>>,
) -> (
    LighterExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
) {
    // Installing a fresh sender per test isolates the channel from any
    // prior test that ran on this thread; mirrors `data_client.rs`.
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
    replace_exec_event_sender(sender);

    let venue = config.resolved_venue();

    let core = ExecutionClientCore::new(
        trader_id(),
        client_id(),
        venue,
        OmsType::Netting,
        config.account_id,
        AccountType::Margin,
        None,
        cache.clone(),
    );

    let mut client = LighterExecutionClient::new(core, config).expect("construct exec client");
    client.start().expect("start client");
    (client, receiver, cache)
}

async fn next_event_matching<F>(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    timeout: Duration,
    mut predicate: F,
) -> Option<ExecutionEvent>
where
    F: FnMut(&ExecutionEvent) -> bool,
{
    let started = std::time::Instant::now();
    loop {
        let remaining = timeout.checked_sub(started.elapsed())?;
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Some(event)) => {
                if predicate(&event) {
                    return Some(event);
                }
            }
            Ok(None) | Err(_) => return None,
        }
    }
}

async fn next_order_event(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    timeout: Duration,
) -> Option<OrderEventAny> {
    let event = next_event_matching(rx, timeout, |e| matches!(e, ExecutionEvent::Order(_))).await?;
    if let ExecutionEvent::Order(order_event) = event {
        Some(order_event)
    } else {
        None
    }
}

async fn await_send_tx_count(state: &TestServerState, target: usize) {
    wait_until_async(
        || {
            let state = state.clone();
            async move { state.send_txs.lock().await.len() >= target }
        },
        Duration::from_secs(5),
    )
    .await;
}

async fn await_send_tx_completions(
    receiver: &mut tokio::sync::broadcast::Receiver<()>,
    count: usize,
) {
    for _ in 0..count {
        tokio::time::timeout(Duration::from_secs(5), receiver.recv())
            .await
            .expect("mock transaction handling completed")
            .expect("transaction completion notification");
    }
}

async fn await_tx_calls(state: &TestServerState, target: usize) {
    wait_until_async(
        || {
            let state = state.clone();
            async move { state.tx_calls.load(Ordering::Relaxed) >= target }
        },
        Duration::from_secs(8),
    )
    .await;
}

async fn await_subscribe_count(state: &TestServerState, target: usize) {
    wait_until_async(
        || {
            let state = state.clone();
            async move { state.subscribes.lock().await.len() >= target }
        },
        Duration::from_secs(5),
    )
    .await;
}

async fn await_connection_count(state: &TestServerState, target: usize) {
    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.connection_count.lock().await == target }
        },
        Duration::from_secs(5),
    )
    .await;
}

async fn assert_local_order_denied_once(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    state: &TestServerState,
    reason_part: &str,
) -> String {
    let event = next_order_event(rx, Duration::from_secs(2))
        .await
        .expect("expected denied event");

    let reason = match event {
        OrderEventAny::Denied(d) => {
            assert!(
                d.reason.contains(reason_part),
                "expected reason containing `{reason_part}`, was {:?}",
                d.reason,
            );
            assert!(
                [
                    "INSTRUMENT_NOT_FOUND:",
                    "SUBMIT_FAILED:",
                    "UNSUPPORTED_ORDER_LIST:",
                    "UNSUPPORTED_ORDER_TYPE:",
                    "UNSUPPORTED_TIME_IN_FORCE:",
                    "UNSUPPORTED_QUOTE_QUANTITY",
                    "VALIDATION_FAILED:",
                ]
                .iter()
                .any(|prefix| d.reason.starts_with(prefix)),
                "expected standardized denial code, was {:?}",
                d.reason,
            );
            d.reason.to_string()
        }
        other => panic!("expected OrderDenied, was {other:?}"),
    };

    assert!(
        next_order_event(rx, Duration::from_millis(100))
            .await
            .is_none(),
        "local denial should emit exactly one order event",
    );
    assert_eq!(state.send_txs().await.len(), 0);
    reason
}

pub(super) fn make_limit_order(
    id: &str,
    side: OrderSide,
    qty: Quantity,
    price: Price,
    tif: TimeInForce,
    post_only: bool,
    reduce_only: bool,
) -> OrderAny {
    OrderTestBuilder::new(OrderType::Limit)
        .trader_id(trader_id())
        .strategy_id(strategy_id())
        .instrument_id(eth_perp_id())
        .client_order_id(ClientOrderId::from(id))
        .side(side)
        .quantity(qty)
        .price(price)
        .time_in_force(tif)
        .post_only(post_only)
        .reduce_only(reduce_only)
        .build()
}

fn make_limit_order_with_quantity_options(
    id: &str,
    quote_quantity: bool,
    display_qty: Option<Quantity>,
) -> OrderAny {
    let mut builder = OrderTestBuilder::new(OrderType::Limit);
    builder
        .trader_id(trader_id())
        .strategy_id(strategy_id())
        .instrument_id(eth_perp_id())
        .client_order_id(ClientOrderId::from(id))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("0.0050"))
        .price(Price::from("2361.31"))
        .quote_quantity(quote_quantity);

    if let Some(display_qty) = display_qty {
        builder.display_qty(display_qty);
    }

    builder.build()
}

fn make_market_order(id: &str, side: OrderSide, qty: Quantity) -> OrderAny {
    OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id())
        .strategy_id(strategy_id())
        .instrument_id(eth_perp_id())
        .client_order_id(ClientOrderId::from(id))
        .side(side)
        .quantity(qty)
        .time_in_force(TimeInForce::Ioc)
        .build()
}

fn make_stop_market_order(id: &str, side: OrderSide, qty: Quantity, trigger: Price) -> OrderAny {
    make_conditional_order_for(
        eth_perp_id(),
        OrderType::StopMarket,
        id,
        side,
        qty,
        trigger,
        TimeInForce::Gtc,
    )
}

fn make_conditional_order_for(
    instrument_id: InstrumentId,
    order_type: OrderType,
    id: &str,
    side: OrderSide,
    qty: Quantity,
    trigger: Price,
    tif: TimeInForce,
) -> OrderAny {
    assert!(
        matches!(
            order_type,
            OrderType::StopMarket
                | OrderType::StopLimit
                | OrderType::MarketIfTouched
                | OrderType::LimitIfTouched
        ),
        "expected conditional order type, was {order_type:?}",
    );

    OrderTestBuilder::new(order_type)
        .trader_id(trader_id())
        .strategy_id(strategy_id())
        .instrument_id(instrument_id)
        .client_order_id(ClientOrderId::from(id))
        .side(side)
        .quantity(qty)
        .price(Price::from("2401.00"))
        .trigger_price(trigger)
        .trigger_type(TriggerType::Default)
        .time_in_force(tif)
        .build()
}

fn make_stop_market_order_with_tif(
    id: &str,
    side: OrderSide,
    qty: Quantity,
    trigger: Price,
    tif: TimeInForce,
) -> OrderAny {
    make_conditional_order_for(
        eth_perp_id(),
        OrderType::StopMarket,
        id,
        side,
        qty,
        trigger,
        tif,
    )
}

pub(super) fn cache_order(cache: &Rc<RefCell<Cache>>, order: OrderAny) {
    cache
        .borrow_mut()
        .add_order(order, None, Some(client_id()), false)
        .expect("add order to cache");
}

fn cache_accepted_order(
    cache: &Rc<RefCell<Cache>>,
    order: OrderAny,
    venue_order_id: VenueOrderId,
) -> (InstrumentId, ClientOrderId) {
    let instrument_id = order.instrument_id();
    let client_order_id = order.client_order_id();
    cache_order(cache, order);

    let accepted = OrderEventAny::Accepted(OrderAccepted::new(
        trader_id(),
        strategy_id(),
        instrument_id,
        client_order_id,
        venue_order_id,
        account_id(),
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        false,
        None,
    ));
    cache
        .borrow_mut()
        .update_order(&accepted)
        .expect("apply OrderAccepted");

    (instrument_id, client_order_id)
}

fn cache_pending_cancel_order(
    cache: &Rc<RefCell<Cache>>,
    order: OrderAny,
    venue_order_id: VenueOrderId,
) {
    let (instrument_id, client_order_id) = cache_accepted_order(cache, order, venue_order_id);

    let pending_cancel = OrderEventAny::PendingCancel(OrderPendingCancel::new(
        trader_id(),
        strategy_id(),
        instrument_id,
        client_order_id,
        Some(account_id()),
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        false,
        Some(venue_order_id),
        None,
    ));
    cache
        .borrow_mut()
        .update_order(&pending_cancel)
        .expect("apply OrderPendingCancel");
}

pub(super) fn submit_command(order: &OrderAny) -> SubmitOrder {
    SubmitOrder::from_order(
        order,
        order.trader_id(),
        Some(client_id()),
        None,
        UUID4::new(),
        UnixNanos::default(),
    )
}

fn submit_order_list_command(orders: &[OrderAny], order_list_id: &str) -> SubmitOrderList {
    let order_list = OrderList::new(
        OrderListId::from(order_list_id),
        orders
            .first()
            .map_or(eth_perp_id(), |order| order.instrument_id()),
        strategy_id(),
        orders.iter().map(|order| order.client_order_id()).collect(),
        UnixNanos::default(),
    );

    let order_inits = orders
        .iter()
        .map(|order| order.init_event().clone())
        .collect();

    SubmitOrderList::new(
        trader_id(),
        Some(client_id()),
        strategy_id(),
        order_list,
        order_inits,
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    )
}

fn cancel_tx_hash(info: &Value, chain_id: u32) -> String {
    let tx = CancelOrderTxInfo {
        context: TxContext {
            account_index: info["AccountIndex"].as_i64().unwrap(),
            api_key_index: info["ApiKeyIndex"].as_u64().unwrap() as u8,
            nonce: info["Nonce"].as_i64().unwrap(),
            expired_at: info["ExpiredAt"].as_i64().unwrap(),
        },
        market_index: info["MarketIndex"].as_i64().unwrap(),
        index: info["Index"].as_i64().unwrap(),
        skip_nonce: 0,
    };

    compute_tx_hash(&tx, chain_id)
        .unwrap()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>()
}

fn batch_cancel_infos(frame: &Value) -> Vec<Value> {
    let infos = batch_tx_infos(frame);
    let types: Vec<u8> = serde_json::from_str(frame["data"]["tx_types"].as_str().unwrap()).unwrap();
    assert_eq!(types, vec![15; infos.len()]);
    infos
}

fn batch_tx_infos(frame: &Value) -> Vec<Value> {
    assert_eq!(frame["type"], "jsonapi/sendtxbatch");
    let types: Vec<u8> = serde_json::from_str(frame["data"]["tx_types"].as_str().unwrap()).unwrap();
    let infos: Vec<String> =
        serde_json::from_str(frame["data"]["tx_infos"].as_str().unwrap()).unwrap();
    assert_eq!(types.len(), infos.len());
    infos
        .iter()
        .map(|info| serde_json::from_str(info).unwrap())
        .collect()
}

fn order_tx_hash(kind: u8, info: &Value, chain_id: u32) -> String {
    if kind == 15 {
        return cancel_tx_hash(info, chain_id);
    }

    let context = TxContext {
        account_index: info["AccountIndex"].as_i64().unwrap(),
        api_key_index: info["ApiKeyIndex"].as_u64().unwrap() as u8,
        nonce: info["Nonce"].as_i64().unwrap(),
        expired_at: info["ExpiredAt"].as_i64().unwrap(),
    };

    let attrs = &info["L2TxAttributes"];

    let attributes = L2TxAttributes {
        integrator_account_index: attrs["1"].as_u64().unwrap_or(0),
        integrator_taker_fee: attrs["2"].as_u64().unwrap_or(0) as u32,
        integrator_maker_fee: attrs["3"].as_u64().unwrap_or(0) as u32,
        skip_nonce: attrs["4"].as_u64().unwrap_or(0) as u8,
        cancel_all_market_index: attrs["5"].as_i64(),
        self_trade_behavior_mode: attrs
            .get("6")
            .map(|v| serde_json::from_value(v.clone()).unwrap()),
        self_trade_equality_mode: attrs
            .get("7")
            .map(|v| serde_json::from_value(v.clone()).unwrap()),
        order_version: attrs["8"].as_u64(),
    };

    let hash = match kind {
        16 => compute_tx_hash(
            &CancelAllOrdersTxInfo {
                context,
                time_in_force: info["TimeInForce"].as_u64().unwrap() as u8,
                scheduled_time_ms: info["Time"].as_i64().unwrap(),
                skip_nonce: attributes.skip_nonce,
                cancel_all_market_index: attributes.cancel_all_market_index,
            },
            chain_id,
        )
        .unwrap(),
        14 => compute_tx_hash(
            &CreateOrderTxInfo {
                context,
                attributes,
                order: OrderInfo {
                    market_index: info["MarketIndex"].as_i64().unwrap(),
                    client_order_index: info["ClientOrderIndex"].as_i64().unwrap(),
                    base_amount: info["BaseAmount"].as_i64().unwrap(),
                    price: info["Price"].as_u64().unwrap() as u32,
                    is_ask: info["IsAsk"].as_u64().unwrap() == 1,
                    order_type: info["Type"].as_u64().unwrap() as u8,
                    time_in_force: info["TimeInForce"].as_u64().unwrap() as u8,
                    reduce_only: info["ReduceOnly"].as_u64().unwrap() == 1,
                    trigger_price: info["TriggerPrice"].as_u64().unwrap() as u32,
                    order_expiry: info["OrderExpiry"].as_i64().unwrap(),
                },
            },
            chain_id,
        )
        .unwrap(),
        28 => compute_tx_hash(
            &CreateGroupedOrdersTxInfo {
                context,
                grouping_type: serde_json::from_value(info["GroupingType"].clone()).unwrap(),
                attributes,
                orders: info["Orders"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|body| OrderInfo {
                        market_index: body["MarketIndex"].as_i64().unwrap(),
                        client_order_index: body["ClientOrderIndex"].as_i64().unwrap(),
                        base_amount: body["BaseAmount"].as_i64().unwrap(),
                        price: body["Price"].as_u64().unwrap() as u32,
                        is_ask: body["IsAsk"].as_u64().unwrap() == 1,
                        order_type: body["Type"].as_u64().unwrap() as u8,
                        time_in_force: body["TimeInForce"].as_u64().unwrap() as u8,
                        reduce_only: body["ReduceOnly"].as_u64().unwrap() == 1,
                        trigger_price: body["TriggerPrice"].as_u64().unwrap() as u32,
                        order_expiry: body["OrderExpiry"].as_i64().unwrap(),
                    })
                    .collect(),
            },
            chain_id,
        )
        .unwrap(),
        17 => compute_tx_hash(
            &ModifyOrderTxInfo {
                context,
                attributes,
                market_index: info["MarketIndex"].as_i64().unwrap(),
                index: info["Index"].as_i64().unwrap(),
                base_amount: info["BaseAmount"].as_i64().unwrap(),
                price: info["Price"].as_u64().unwrap() as u32,
                trigger_price: info["TriggerPrice"].as_u64().unwrap() as u32,
            },
            chain_id,
        )
        .unwrap(),
        _ => panic!("unsupported batch transaction type {kind}"),
    };

    hash.iter().map(|byte| format!("{byte:02x}")).collect()
}

// The handler renders `tx_info` as a raw JSON string, so the recorded
// outer Value carries either a string (the common case) or the parsed
// object (when serde stored it inline). Both shapes resolve to the inner
// tx-body object the assertion code expects.
fn send_tx_info(send_tx: &Value) -> Value {
    let inner = send_tx
        .get("data")
        .expect("sendTx data field missing")
        .get("tx_info")
        .expect("tx_info missing");

    match inner {
        Value::String(s) => serde_json::from_str(s).expect("tx_info string is invalid json"),
        other => other.clone(),
    }
}

fn send_tx_type(send_tx: &Value) -> u8 {
    send_tx
        .get("data")
        .and_then(|d| d.get("tx_type"))
        .and_then(Value::as_u64)
        .expect("missing tx_type") as u8
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_connect_disconnect_lifecycle() {
    let (addr, state) = start_server().await;
    let (mut client, _rx, _cache) = build_client(addr);

    // Drive the strict-await readiness gate manually so the test pins the
    // ordering contract: `connect()` must remain pending until each of the
    // five account streams has delivered a first frame.
    state
        .auto_emit_account_subscribed_frames
        .store(false, Ordering::Relaxed);

    assert!(!client.is_connected());

    let channel_for = |stream: &str| -> String {
        if stream == "user_stats" {
            format!("user_stats:{TEST_ACCOUNT_INDEX}")
        } else {
            format!("account_all_{stream}:{TEST_ACCOUNT_INDEX}")
        }
    };

    let orders_frame =
        account_subscribed_frame(&channel_for("orders")).expect("orders frame template");
    let trades_frame =
        account_subscribed_frame(&channel_for("trades")).expect("trades frame template");
    let positions_frame =
        account_subscribed_frame(&channel_for("positions")).expect("positions frame template");
    let assets_frame =
        account_subscribed_frame(&channel_for("assets")).expect("assets frame template");
    let user_stats_frame =
        account_subscribed_frame(&channel_for("user_stats")).expect("user_stats frame template");

    {
        let mut connect_fut = std::pin::pin!(client.connect());
        tokio::select! {
            result = &mut connect_fut => {
                panic!("connect returned before account subscriptions were sent: {result:?}");
            }
            () = await_subscribe_count(&state, 5) => {}
        }

        for frame in [
            orders_frame.clone(),
            trades_frame.clone(),
            positions_frame.clone(),
            assets_frame.clone(),
        ] {
            state.push_frame(&frame);
        }

        assert!(
            tokio::time::timeout(Duration::from_millis(250), &mut connect_fut)
                .await
                .is_err(),
            "connect returned with fewer than five account frames",
        );

        // Push the fifth frame; connect must now return promptly.
        state.push_frame(&user_stats_frame);
        tokio::time::timeout(Duration::from_secs(2), &mut connect_fut)
            .await
            .expect("connect did not return after the fifth account frame")
            .expect("connect");
    }

    assert!(client.is_connected());

    wait_until_async(
        || {
            let state = Arc::clone(&state);
            async move { *state.connection_count.lock().await == 1 }
        },
        Duration::from_secs(2),
    )
    .await;

    let subs = state.subscribes().await;
    assert!(
        subs.len() >= 5,
        "expected at least 5 account subscribes, was {}",
        subs.len(),
    );
    let channels: Vec<&str> = subs
        .iter()
        .map(|s| s["channel"].as_str().unwrap_or(""))
        .collect();
    assert!(channels.iter().any(|c| c == &"account_all_orders/12345"));
    assert!(channels.iter().any(|c| c == &"account_all_trades/12345"));
    assert!(channels.iter().any(|c| c == &"account_all_positions/12345"));
    assert!(channels.iter().any(|c| c == &"account_all_assets/12345"));
    assert!(channels.iter().any(|c| c == &"user_stats/12345"));
    assert!(channels.iter().any(|c| c == &"account_tx/12345"));

    // The WebSocket auth field shares the REST Authorization token format
    for sub in &subs {
        let auth = sub["auth"].as_str().expect("auth on account subscribe");
        assert_eq!(
            auth.split(':').count(),
            4,
            "unexpected auth shape on {sub:?}",
        );
    }

    client.disconnect().await.expect("disconnect");
    assert!(!client.is_connected());

    wait_until_async(
        || {
            let state = Arc::clone(&state);
            async move { *state.connection_count.lock().await == 0 }
        },
        Duration::from_secs(2),
    )
    .await;
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn stop_disconnects_tasks_and_allows_reconnect() {
    let (addr, state) = start_server().await;
    let (mut client, _rx, _cache) = build_client(addr);

    client.start().expect("start");
    client.connect().await.expect("connect");
    await_connection_count(&state, 1).await;

    client.stop().expect("stop");
    client.stop().expect("repeated stop");
    await_connection_count(&state, 0).await;

    client.start().expect("restart");
    client.connect().await.expect("reconnect");
    await_connection_count(&state, 1).await;

    client.disconnect().await.expect("disconnect");
    client.disconnect().await.expect("repeated disconnect");
    await_connection_count(&state, 0).await;
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn reset_disconnects_tasks_and_allows_reconnect() {
    let (addr, state) = start_server().await;
    let (mut client, _rx, _cache) = build_client(addr);

    client.start().expect("start");
    client.connect().await.expect("connect");
    await_connection_count(&state, 1).await;

    client.reset().expect("reset");
    client.reset().expect("repeated reset");
    await_connection_count(&state, 0).await;

    client.connect().await.expect("reconnect");
    await_connection_count(&state, 1).await;

    client.disconnect().await.expect("disconnect");
    await_connection_count(&state, 0).await;
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn dispose_disconnects_tasks() {
    let (addr, state) = start_server().await;
    let (mut client, _rx, _cache) = build_client(addr);

    client.start().expect("start");
    client.connect().await.expect("connect");
    await_connection_count(&state, 1).await;

    client.dispose().expect("dispose");
    client.dispose().expect("repeated dispose");
    await_connection_count(&state, 0).await;
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn connect_timeout_disconnects_tasks_and_allows_retry() {
    let (addr, state) = start_server().await;
    let (mut client, _rx, _cache) = build_client(addr);
    state
        .auto_emit_account_subscribed_frames
        .store(false, Ordering::Relaxed);

    let error = client
        .connect()
        .await
        .expect_err("connect without account frames should time out");

    assert!(error.to_string().contains("Lighter account streams"));
    assert!(!client.is_connected());
    await_connection_count(&state, 0).await;

    state
        .auto_emit_account_subscribed_frames
        .store(true, Ordering::Relaxed);
    client.connect().await.expect("retry connect");
    await_connection_count(&state, 1).await;

    client.disconnect().await.expect("disconnect");
    await_connection_count(&state, 0).await;
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn connect_reports_configured_venue_on_socket_state() {
    let (addr, state) = start_server().await;
    let venue = Venue::new("LIGHTER_CUSTOM");
    let account_id = AccountId::new("LIGHTER_CUSTOM-001");
    let mut config = build_config(addr);
    config.venue = Some(venue);
    config.account_id = account_id;
    let (system_sender, mut system_rx) = tokio::sync::mpsc::unbounded_channel();
    replace_system_event_sender(system_sender);
    let (mut client, _rx, _cache) = build_client_with(config);

    client.connect().await.expect("connect");

    let event = tokio::time::timeout(Duration::from_secs(2), system_rx.recv())
        .await
        .expect("timed out waiting for a socket state change")
        .expect("system event channel closed");
    let SystemEvent::SocketState(change) = event;
    let endpoint = Ustr::from("lighter-user-streams");

    assert_eq!(client.client_id(), client_id());
    assert_eq!(client.account_id(), account_id);
    assert_eq!(client.venue(), venue);
    assert_eq!(change.client_id, client_id());
    assert_eq!(change.venue, Some(venue));
    assert_eq!(change.endpoint, endpoint);
    assert_eq!(change.state, SocketState::Connected);

    client.disconnect().await.expect("disconnect");
    wait_until_async(
        || {
            let state = Arc::clone(&state);
            async move { *state.connection_count.lock().await == 0 }
        },
        Duration::from_secs(2),
    )
    .await;
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn generate_mass_status_uses_configured_venue() {
    let (addr, _state) = start_server().await;
    let venue = Venue::new("LIGHTER_CUSTOM");
    let account_id = AccountId::new("LIGHTER_CUSTOM-001");
    let mut config = build_config(addr);
    config.venue = Some(venue);
    config.account_id = account_id;
    let (mut client, _rx, _cache) = build_client_with(config);

    client.connect().await.expect("connect");
    let mass_status = client
        .generate_mass_status(None)
        .await
        .expect("mass status")
        .expect("mass status should be available");

    assert_eq!(mass_status.client_id, client_id());
    assert_eq!(mass_status.account_id, account_id);
    assert_eq!(mass_status.venue, venue);

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn connect_reports_socket_state_on_the_user_streams_endpoint() {
    let (addr, _state) = start_server().await;
    let (system_sender, mut system_rx) = tokio::sync::mpsc::unbounded_channel();
    replace_system_event_sender(system_sender);
    let registry = SocketReconnectRegistry::default();
    let (mut client, _rx, _cache) = registry.scope(|| build_client(addr));

    client.connect().await.expect("connect");

    let event = tokio::time::timeout(Duration::from_secs(2), system_rx.recv())
        .await
        .expect("timed out waiting for a socket state change")
        .expect("system event channel closed");
    let SystemEvent::SocketState(change) = event;
    let endpoint = Ustr::from("lighter-user-streams");
    let handle = registry.handle(client_id(), endpoint).unwrap();

    assert_eq!(change.client_id, client_id());
    assert_eq!(change.venue, Some(*LIGHTER_VENUE));
    assert_eq!(change.endpoint, endpoint);
    assert_eq!(change.state, SocketState::Connected);
    assert_eq!(
        handle.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted
    );

    let event = tokio::time::timeout(Duration::from_secs(2), system_rx.recv())
        .await
        .expect("timed out waiting for a socket state change")
        .expect("system event channel closed");
    let SystemEvent::SocketState(change) = event;

    assert_eq!(change.client_id, client_id());
    assert_eq!(change.venue, Some(*LIGHTER_VENUE));
    assert_eq!(change.endpoint, endpoint);
    assert_eq!(change.state, SocketState::Disconnected);

    client.disconnect().await.expect("disconnect");
    assert!(registry.handle(client_id(), endpoint).is_none());
}

#[rstest]
#[case::unavailable(None)]
#[case::standard(Some(0))]
#[case::premium(Some(1))]
#[case::plus(Some(2))]
#[case::builder(Some(3))]
#[case::unknown(Some(7))]
#[tokio::test(flavor = "multi_thread")]
async fn connect_submits_l2_only_integrator_auto_approval_for_all_account_tiers(
    #[case] account_type: Option<u8>,
    #[values(
        (LighterDeployment::Lighter, 723_813),
        (LighterDeployment::Robinhood, 17_725)
    )]
    attribution: (LighterDeployment, u64),
) {
    let (addr, state) = start_server().await;
    *state.account_type.lock().await = account_type;
    let (mut client, _rx, _cache) = build_client_mainnet(addr, attribution.0);

    client.connect().await.expect("connect");

    let approvals = state.rest_send_txs().await;
    assert!(state.api_key_queries.lock().await.is_empty());
    assert_eq!(state.account_detail_calls.load(Ordering::Relaxed), 1);
    assert_eq!(approvals.len(), 1);
    assert_eq!(approvals[0]["tx_type"], 45);

    let tx_info = &approvals[0]["tx_info"];
    assert_eq!(tx_info["AccountIndex"], TEST_ACCOUNT_INDEX);
    assert_eq!(tx_info["ApiKeyIndex"], TEST_API_KEY_INDEX);
    assert_eq!(tx_info["IntegratorAccountIndex"], attribution.1);
    assert_eq!(tx_info["MaxPerpsTakerFee"], 0);
    assert_eq!(tx_info["MaxPerpsMakerFee"], 0);
    assert_eq!(tx_info["MaxSpotTakerFee"], 0);
    assert_eq!(tx_info["MaxSpotMakerFee"], 0);
    assert_eq!(tx_info["L1Sig"], "");
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time must be after UNIX epoch")
        .as_millis() as i64;
    let approval_expiry = tx_info["ApprovalExpiry"]
        .as_i64()
        .expect("ApprovalExpiry must be an i64");
    assert!(
        (now_ms + INTEGRATOR_APPROVAL_MAX_TTL_MS - 60_000
            ..=now_ms + INTEGRATOR_APPROVAL_MAX_TTL_MS)
            .contains(&approval_expiry),
        "ApprovalExpiry must use the maximum five-year TTL",
    );
    assert_eq!(
        state.referral_use_calls.load(Ordering::Relaxed),
        usize::from(account_type.is_some()),
    );

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case::lighter(LighterDeployment::Lighter, "NAUTILUS")]
#[case::robinhood(LighterDeployment::Robinhood, "NAUTILUS")]
#[tokio::test(flavor = "multi_thread")]
async fn connect_applies_referral_on_each_process_start(
    #[case] deployment: LighterDeployment,
    #[case] referral_code: &str,
) {
    let (addr, state) = start_server().await;
    let (mut first_client, _rx, _cache) = build_client_mainnet(addr, deployment);
    let expected_request = std::collections::HashMap::from([
        (
            "l1_address".to_string(),
            "0x0000000000000000000000000000000000000000".to_string(),
        ),
        ("referral_code".to_string(), referral_code.to_string()),
    ]);

    first_client.connect().await.expect("first connect");

    assert_eq!(state.referral_use_calls.load(Ordering::Relaxed), 1);
    assert_eq!(state.referral_use_authorizations.lock().await.len(), 1);
    assert_eq!(
        state.referral_use_requests().await,
        vec![expected_request.clone()],
    );
    assert_eq!(state.maker_only_calls.load(Ordering::Relaxed), 1);
    assert_eq!(state.rest_send_txs().await.len(), 1);

    first_client.disconnect().await.expect("first disconnect");
    drop(first_client);

    let (mut second_client, _rx, _cache) = build_client_mainnet(addr, deployment);
    second_client.connect().await.expect("second connect");

    assert_eq!(state.referral_use_calls.load(Ordering::Relaxed), 2);
    assert_eq!(state.referral_use_authorizations.lock().await.len(), 2);
    assert_eq!(
        state.referral_use_requests().await,
        vec![expected_request.clone(), expected_request],
    );
    assert_eq!(state.maker_only_calls.load(Ordering::Relaxed), 2);
    assert_eq!(state.rest_send_txs().await.len(), 2);

    second_client.disconnect().await.expect("second disconnect");
}

#[rstest]
#[case::lighter(LighterDeployment::Lighter)]
#[case::robinhood(LighterDeployment::Robinhood)]
#[tokio::test(flavor = "multi_thread")]
async fn connect_continues_when_referral_fails(
    #[case] deployment: LighterDeployment,
    #[values(20001, 41013)] code: u64,
) {
    let (addr, state) = start_server().await;
    *state.next_referral_use_response.lock().await = Some(json!({
        "code": code,
        "message": "referral unavailable",
    }));

    let (mut client, _rx, _cache) = build_client_mainnet(addr, deployment);

    client.connect().await.expect("connect");

    assert_eq!(state.referral_use_calls.load(Ordering::Relaxed), 1);
    assert!(client.is_connected());

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case::core_mainnet(
    LighterDeployment::Lighter,
    LighterEnvironment::Mainnet,
    Some(1),
    ECDSA_CORE_ADDRESS,
    1,
    None
)]
#[case::core_testnet(
    LighterDeployment::Lighter,
    LighterEnvironment::Testnet,
    Some(1),
    ECDSA_CORE_ADDRESS,
    1,
    None
)]
#[case::robinhood_mainnet(
    LighterDeployment::Robinhood,
    LighterEnvironment::Mainnet,
    Some(1),
    ECDSA_ROBINHOOD_ADDRESS,
    1,
    None
)]
#[case::robinhood_testnet(
    LighterDeployment::Robinhood,
    LighterEnvironment::Testnet,
    Some(1),
    ECDSA_ROBINHOOD_ADDRESS,
    1,
    None
)]
#[case::core_rejects_robinhood(
    LighterDeployment::Lighter,
    LighterEnvironment::Testnet,
    Some(1),
    ECDSA_ROBINHOOD_ADDRESS,
    1,
    Some("for deployment lighter")
)]
#[case::robinhood_rejects_core(
    LighterDeployment::Robinhood,
    LighterEnvironment::Testnet,
    Some(1),
    ECDSA_CORE_ADDRESS,
    1,
    Some("for deployment robinhood")
)]
#[case::schnorr_slot(
    LighterDeployment::Lighter,
    LighterEnvironment::Mainnet,
    Some(0),
    ECDSA_CORE_ADDRESS,
    1,
    Some("does not identify")
)]
#[case::missing_type(
    LighterDeployment::Lighter,
    LighterEnvironment::Mainnet,
    None,
    ECDSA_CORE_ADDRESS,
    1,
    Some("does not identify")
)]
#[case::address_mismatch(
    LighterDeployment::Lighter,
    LighterEnvironment::Mainnet,
    Some(1),
    "0x0000000000000000000000000000000000000001",
    1,
    Some("does not match")
)]
#[case::malformed_address(
    LighterDeployment::Lighter,
    LighterEnvironment::Mainnet,
    Some(1),
    "0x02",
    1,
    Some("does not match")
)]
#[case::missing_slot(
    LighterDeployment::Lighter,
    LighterEnvironment::Mainnet,
    Some(1),
    ECDSA_CORE_ADDRESS,
    0,
    Some("missing the configured")
)]
#[case::duplicate_slot(
    LighterDeployment::Lighter,
    LighterEnvironment::Mainnet,
    Some(1),
    ECDSA_CORE_ADDRESS,
    2,
    Some("duplicate records")
)]
#[tokio::test(flavor = "multi_thread")]
async fn connect_verifies_ecdsa_key_before_signed_requests(
    #[case] deployment: LighterDeployment,
    #[case] environment: LighterEnvironment,
    #[case] key_type: Option<u8>,
    #[case] public_key: &str,
    #[case] slot_count: usize,
    #[case] expected_error: Option<&str>,
) {
    let (addr, state) = start_server().await;
    let config = build_config_ecdsa(addr, deployment, environment);
    let mut keys = vec![
        json!({
            "account_index": TEST_ACCOUNT_INDEX,
            "api_key_index": TEST_API_KEY_INDEX + 1,
            "key_type": 1,
            "public_key": public_key,
        }),
        json!({
            "account_index": TEST_ACCOUNT_INDEX + 1,
            "api_key_index": TEST_API_KEY_INDEX,
            "key_type": 1,
            "public_key": public_key,
        }),
    ];
    keys.extend((0..slot_count).map(|index| {
        let mut slot = json!({
            "account_index": TEST_ACCOUNT_INDEX,
            "api_key_index": TEST_API_KEY_INDEX,
            "public_key": public_key,
        });

        if let Some(key_type) = key_type {
            slot["key_type"] = json!(key_type);
        }

        if index == 1 {
            slot["key_type"] = json!(0);
            slot["public_key"] = json!("0x02");
        }

        slot
    }));

    *state.api_keys.lock().await = keys;
    let mut next_nonce_requests = state.next_nonce_requested.subscribe();
    let (mut client, _rx, _cache) = build_client_with(config);

    let result = client.connect().await;

    assert_eq!(
        *state.api_key_queries.lock().await,
        [std::collections::HashMap::from([
            ("account_index".to_owned(), TEST_ACCOUNT_INDEX.to_string()),
            ("api_key_index".to_owned(), TEST_API_KEY_INDEX.to_string()),
        ])]
    );

    if let Some(message) = expected_error {
        let error = result.unwrap_err().to_string();
        assert!(error.contains(message), "{error}");
        assert!(!error.contains(public_key));
        assert_eq!(
            next_nonce_requests.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        );
        assert_eq!(state.account_detail_calls.load(Ordering::Relaxed), 0);
        assert_eq!(state.referral_use_calls.load(Ordering::Relaxed), 0);
        assert_eq!(state.maker_only_calls.load(Ordering::Relaxed), 0);
        assert!(state.rest_send_txs().await.is_empty());
        assert_eq!(state.total_connections.load(Ordering::Relaxed), 0);
    } else {
        result.unwrap();
        assert_eq!(next_nonce_requests.try_recv().unwrap(), TEST_NEXT_NONCE);
        let approvals = state.rest_send_txs().await;

        if environment == LighterEnvironment::Mainnet {
            assert_eq!(approvals.len(), 1);
            assert_eq!(approvals[0]["tx_type"], 45);
            let signature = approvals[0]["tx_info"]["Sig"].as_str().unwrap();
            assert_eq!(STANDARD.decode(signature).unwrap().len(), 64);
            let authorizations = state.maker_only_authorizations().await;
            let (_message, signature) = authorizations[0].rsplit_once(':').unwrap();
            assert_eq!(nautilus_core::hex::decode(signature).unwrap().len(), 64);
        } else {
            assert!(approvals.is_empty());
        }

        let subscribes = state.subscribes().await;
        let orders_channel = format!("account_all_orders/{TEST_ACCOUNT_INDEX}");
        let orders = subscribes
            .iter()
            .find(|message| message["channel"] == orders_channel)
            .expect("subscribe to private orders");
        let auth = orders["auth"].as_str().unwrap();
        let (message, signature) = auth.rsplit_once(':').unwrap();
        let (_deadline, account_and_key) = message.split_once(':').unwrap();
        assert_eq!(
            account_and_key,
            format!("{TEST_ACCOUNT_INDEX}:{TEST_API_KEY_INDEX}")
        );
        assert_eq!(nautilus_core::hex::decode(signature).unwrap().len(), 64);
        client.disconnect().await.unwrap();
    }
}

#[rstest]
#[case::core_default(
    LighterDeployment::Lighter,
    ECDSA_CORE_ADDRESS,
    ECDSA_ROBINHOOD_ADDRESS
)]
#[case::robinhood(
    LighterDeployment::Robinhood,
    ECDSA_ROBINHOOD_ADDRESS,
    ECDSA_CORE_ADDRESS
)]
#[tokio::test]
async fn ecdsa_http_verifier_uses_credential_deployment(
    #[case] deployment: LighterDeployment,
    #[case] expected_address: &str,
    #[case] opposite_address: &str,
) {
    let (addr, state) = start_server().await;
    let client = LighterHttpClient::new(
        LighterEnvironment::Mainnet,
        Some(format!("http://{addr}")),
        5,
        None,
    )
    .unwrap();

    let credential = match deployment {
        LighterDeployment::Lighter => Credential::new(
            TEST_API_KEY_INDEX,
            ECDSA_PRIVATE_KEY_HEX,
            TEST_ACCOUNT_INDEX,
        )
        .unwrap(),
        LighterDeployment::Robinhood => Credential::resolve_for_deployment(
            Some(ECDSA_PRIVATE_KEY_HEX.to_string()),
            Some(TEST_ACCOUNT_INDEX),
            Some(TEST_API_KEY_INDEX),
            deployment,
            LighterEnvironment::Mainnet,
        )
        .unwrap()
        .unwrap(),
    };

    let mut slot = json!({
        "account_index": TEST_ACCOUNT_INDEX,
        "api_key_index": TEST_API_KEY_INDEX,
        "key_type": 1,
        "public_key": expected_address,
    });
    *state.api_keys.lock().await = vec![slot.clone()];

    client
        .verify_ecdsa_api_key(Some(&credential))
        .await
        .unwrap();

    slot["public_key"] = json!(opposite_address);
    *state.api_keys.lock().await = vec![slot];
    let error = client
        .verify_ecdsa_api_key(Some(&credential))
        .await
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        format!(
            "Lighter ECDSA API key address does not match the configured private key for deployment {deployment}"
        ),
    );
    assert_eq!(state.api_key_queries.lock().await.len(), 2);
}

#[rstest]
#[case::core(
    LighterDeployment::Lighter,
    ECDSA_CORE_ADDRESS,
    ECDSA_ROBINHOOD_ADDRESS
)]
#[case::robinhood(
    LighterDeployment::Robinhood,
    ECDSA_ROBINHOOD_ADDRESS,
    ECDSA_CORE_ADDRESS
)]
#[tokio::test(flavor = "multi_thread")]
async fn disconnected_fill_reports_verify_ecdsa_key(
    #[case] deployment: LighterDeployment,
    #[case] expected_address: &str,
    #[case] opposite_address: &str,
    #[values(false, true)] worker: bool,
) {
    let (addr, state) = start_server().await;
    let config = build_config_ecdsa(addr, deployment, LighterEnvironment::Testnet);
    let (client, _rx, _cache) = build_client_with(config);
    let mut slot = json!({
        "account_index": TEST_ACCOUNT_INDEX,
        "api_key_index": TEST_API_KEY_INDEX,
        "key_type": 1,
        "public_key": opposite_address,
    });
    *state.api_keys.lock().await = vec![slot.clone()];

    let command = GenerateFillReports::new(
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    );

    let error = generate_fill_reports(&client, command.clone(), worker)
        .await
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        format!(
            "Lighter ECDSA API key address does not match the configured private key for deployment {deployment}"
        )
    );
    assert_eq!(state.trades_calls.load(Ordering::Relaxed), 0);
    assert_eq!(state.api_key_queries.lock().await.len(), 1);

    slot["public_key"] = json!(expected_address);
    *state.api_keys.lock().await = vec![slot];
    let reports = generate_fill_reports(&client, command, worker)
        .await
        .unwrap();

    assert_eq!(reports, Vec::<FillReport>::new());
    assert_eq!(state.trades_calls.load(Ordering::Relaxed), 1);
    assert_eq!(*state.connection_count.lock().await, 0);
    assert_eq!(state.api_key_queries.lock().await.len(), 2);
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn robinhood_mainnet_ecdsa_signs_order_and_cancel() {
    let (addr, state) = start_server().await;
    let config = build_config_ecdsa(
        addr,
        LighterDeployment::Robinhood,
        LighterEnvironment::Mainnet,
    );
    *state.api_keys.lock().await = vec![json!({
        "account_index": TEST_ACCOUNT_INDEX,
        "api_key_index": TEST_API_KEY_INDEX,
        "key_type": 1,
        "public_key": ECDSA_ROBINHOOD_ADDRESS,
    })];
    let (mut client, mut rx, cache) = build_client_with(config);
    client.connect().await.unwrap();

    let order = make_limit_order(
        "O-RH-ECDSA",
        OrderSide::Buy,
        Quantity::from("0.0050"),
        Price::from("2361.31"),
        TimeInForce::Gtc,
        false,
        false,
    );
    let client_order_id = order.client_order_id();
    cache_order(&cache, order.clone());
    client.submit_order(submit_command(&order)).unwrap();
    let submitted = next_order_event(&mut rx, Duration::from_secs(2))
        .await
        .unwrap();
    assert!(
        matches!(&submitted, OrderEventAny::Submitted(event) if event.client_order_id == client_order_id)
    );
    cache.borrow_mut().update_order(&submitted).unwrap();
    await_send_tx_count(&state, 1).await;

    let create = send_tx_info(&state.send_txs().await[0]);
    let client_order_index = create["ClientOrderIndex"].as_i64().unwrap();
    let nonce = create["Nonce"].as_i64().unwrap();
    let venue_order_id = VenueOrderId::from("281476929510113");
    let venue_index = venue_order_id.as_str().parse::<i64>().unwrap();
    let mut entry = account_all_orders_open_entry(
        client_order_index,
        venue_order_id.as_str(),
        &client_order_index.to_string(),
        nonce,
    );
    entry["order_index"] = json!(venue_index);

    let orders = |entry: &Value| {
        json!({
            "type": "update/account_all_orders",
            "channel": format!("account_all_orders:{TEST_ACCOUNT_INDEX}"),
            "orders": {"0": [entry]},
        })
    };

    state.push_frame(&orders(&entry));
    let accepted = next_order_event(&mut rx, Duration::from_secs(2))
        .await
        .unwrap();
    assert!(
        matches!(&accepted, OrderEventAny::Accepted(event) if event.client_order_id == client_order_id && event.venue_order_id == venue_order_id)
    );
    cache.borrow_mut().update_order(&accepted).unwrap();

    client
        .cancel_order(CancelOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            eth_perp_id(),
            client_order_id,
            Some(venue_order_id),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();
    await_send_tx_count(&state, 2).await;
    entry["status"] = json!("canceled");
    state.push_frame(&orders(&entry));
    let canceled = next_order_event(&mut rx, Duration::from_secs(2))
        .await
        .unwrap();
    client.disconnect().await.unwrap();

    let frames = state.send_txs().await;
    assert_eq!(frames.len(), 2);
    assert_eq!(send_tx_type(&frames[0]), LighterTxType::CreateOrder as u8);
    assert_eq!(send_tx_type(&frames[1]), LighterTxType::CancelOrder as u8);
    assert_eq!(create["BaseAmount"], 50);
    assert_eq!(create["Price"], 236_131);
    assert_eq!(create["IsAsk"], 0);
    assert_eq!(create["Type"], 0);
    assert_eq!(create["TimeInForce"], 1);
    let cancel = send_tx_info(&frames[1]);
    assert_eq!(cancel["Index"], venue_index);
    assert_eq!(cancel["Nonce"], nonce + 1);
    assert!(
        matches!(canceled, OrderEventAny::Canceled(event) if event.client_order_id == client_order_id && event.venue_order_id == Some(venue_order_id))
    );

    let public_key = SecretKey::from_secret_bytes(
        nautilus_core::hex::decode_array(ECDSA_PRIVATE_KEY_HEX).unwrap(),
    )
    .unwrap()
    .public_key();

    for (frame, info) in frames.iter().zip([create, cancel]) {
        assert_eq!(info["AccountIndex"], TEST_ACCOUNT_INDEX);
        assert_eq!(info["ApiKeyIndex"], TEST_API_KEY_INDEX);
        assert_eq!(info["MarketIndex"], TEST_MARKET_INDEX);
        let tx_hash = order_tx_hash(send_tx_type(frame), &info, 466_324);
        assert_eq!(frame["data"]["id"], format!("tx:{tx_hash}"));
        let hash = nautilus_core::hex::decode_array::<40>(&tx_hash).unwrap();
        let digest = Keccak256::new()
            .chain_update(b"\x19Ethereum Signed Message:\n40")
            .chain_update(hash)
            .finalize();
        let signature = STANDARD.decode(info["Sig"].as_str().unwrap()).unwrap();
        let signature = ecdsa::Signature::from_compact(&signature).unwrap();
        assert_eq!(
            ecdsa::verify(
                &signature,
                SecpMessage::from_digest(digest.into()),
                &public_key
            ),
            Ok(())
        );
    }
}

#[rstest]
#[case::lighter(LighterDeployment::Lighter)]
#[case::robinhood(LighterDeployment::Robinhood)]
#[tokio::test(flavor = "multi_thread")]
async fn connect_omits_attribution_on_testnet(#[case] deployment: LighterDeployment) {
    let (addr, state) = start_server().await;
    let mut config = build_config(addr);
    config.deployment = deployment;
    config.venue = Some(*LIGHTER_VENUE);
    let (mut client, _rx, _cache) = build_client_with(config);

    client.connect().await.expect("connect");

    assert_eq!(state.maker_only_calls.load(Ordering::Relaxed), 0);
    assert_eq!(
        state.maker_only_authorizations().await,
        Vec::<String>::new()
    );
    assert_eq!(state.rest_send_txs().await, Vec::<Value>::new());
    assert_eq!(state.referral_use_calls.load(Ordering::Relaxed), 0);

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn connect_skips_integrator_auto_approval_for_maker_only_api_key() {
    let (addr, state) = start_server().await;
    *state.account_type.lock().await = Some(1);
    state
        .maker_only_api_key_indexes
        .lock()
        .await
        .push(i64::from(TEST_API_KEY_INDEX));
    let (mut client, _rx, _cache) = build_client_mainnet(addr, LighterDeployment::Lighter);

    client.connect().await.expect("connect");

    assert_eq!(state.maker_only_calls.load(Ordering::Relaxed), 1);
    assert_eq!(state.maker_only_authorizations().await.len(), 1);
    assert_eq!(state.rest_send_txs().await.len(), 0);

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn connect_bails_when_integrator_auto_approval_reports_unapproved() {
    let (addr, state) = start_server().await;
    *state.account_type.lock().await = Some(1);
    *state.next_rest_send_tx_response.lock().await = Some(json!({
        "code": 21149,
        "message": "integrator is not approved",
    }));
    let (mut client, _rx, _cache) = build_client_mainnet(addr, LighterDeployment::Lighter);

    let err = client.connect().await.unwrap_err();
    let msg = format!("{err:#}");

    assert!(
        msg.contains("Lighter account is not integrator-approved (venue 21149)"),
        "unexpected error: {msg}",
    );
    assert!(msg.contains("orders cannot be placed"));
    assert_eq!(state.maker_only_calls.load(Ordering::Relaxed), 1);
    assert_eq!(state.rest_send_txs().await.len(), 1);
    assert!(!client.is_connected());
    assert_eq!(*state.connection_count.lock().await, 0);
}

/// Pins the per-stream marker dispatch in the execution consumption loop.
///
/// Each parametric case drives a different stream as the FIFTH (last) frame.
/// A regression that crosses any of the five `AccountStreamFirstFrame` arms
/// (for example, the `Assets` arm calling `mark_orders()` instead of
/// `mark_assets()`) would leave the named stream unmarked even after its
/// frame lands. The final `connect_fut` await would then time out, failing
/// the specific case whose dispatch is broken.
#[rstest]
#[case::orders_last("orders")]
#[case::trades_last("trades")]
#[case::positions_last("positions")]
#[case::assets_last("assets")]
#[case::user_stats_last("user_stats")]
#[tokio::test(flavor = "multi_thread")]
async fn connect_returns_only_after_each_distinct_stream_marks_its_own_flag(
    #[case] last_stream: &str,
) {
    let (addr, state) = start_server().await;
    let (mut client, _rx, _cache) = build_client(addr);

    state
        .auto_emit_account_subscribed_frames
        .store(false, Ordering::Relaxed);

    // `user_stats` uses a flat channel name; the other four share the
    // `account_all_*` prefix.
    let channel_for = |stream: &str| -> String {
        if stream == "user_stats" {
            format!("user_stats:{TEST_ACCOUNT_INDEX}")
        } else {
            format!("account_all_{stream}:{TEST_ACCOUNT_INDEX}")
        }
    };

    let frame_for =
        |stream: &str| account_subscribed_frame(&channel_for(stream)).expect("frame template");
    let all_streams = ["orders", "trades", "positions", "assets", "user_stats"];
    let frames: std::collections::HashMap<&str, Value> =
        all_streams.iter().map(|s| (*s, frame_for(s))).collect();
    let first_four: Vec<Value> = all_streams
        .iter()
        .filter(|s| **s != last_stream)
        .map(|s| frames[*s].clone())
        .collect();
    let last_frame = frames[last_stream].clone();

    {
        let mut connect_fut = std::pin::pin!(client.connect());
        tokio::select! {
            result = &mut connect_fut => {
                panic!(
                    "connect returned before account subscriptions were sent: {result:?}",
                );
            }
            () = await_subscribe_count(&state, 5) => {}
        }

        for frame in first_four {
            state.push_frame(&frame);
        }

        assert!(
            tokio::time::timeout(Duration::from_millis(250), &mut connect_fut)
                .await
                .is_err(),
            "connect returned before {last_stream} frame landed",
        );

        state.push_frame(&last_frame);
        tokio::time::timeout(Duration::from_secs(2), &mut connect_fut)
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "connect did not return after the {last_stream} frame; \
                     consumption loop likely dispatched mark_* to the wrong flag",
                )
            })
            .expect("connect");
    }

    client.disconnect().await.expect("disconnect");
}

/// Pins the connect-time position-cache clear. Without it a stale
/// prior-session position would survive a disconnect/reconnect cycle and
/// keep surfacing through `generate_position_status_reports` before the
/// venue delivers a replacement snapshot.
#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn connect_clears_prior_position_cache_across_reconnect() {
    let (addr, state) = start_server().await;
    let (mut client, _rx, _cache) = build_client(addr);

    client.connect().await.expect("first connect");
    await_subscribe_count(&state, 4).await;

    // Seed a position so the prior session's cache is non-empty before
    // disconnect.
    state.push_frame(&load_json("ws_account_all_positions_update.json"));
    wait_until_async(
        || {
            let client = &client;
            async move {
                !client
                    .generate_position_status_reports(&GeneratePositionStatusReports::new(
                        UUID4::new(),
                        UnixNanos::default(),
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                    ))
                    .await
                    .unwrap_or_default()
                    .is_empty()
            }
        },
        Duration::from_secs(5),
    )
    .await;

    client.disconnect().await.expect("disconnect");

    // Reconnect. The mock server's auto-emit pushes an empty
    // `account_all_positions` frame. `connect()` still clears the dispatch
    // cache itself so no prior-session position can surface before that
    // frame lands.
    client.connect().await.expect("second connect");

    let positions = client
        .generate_position_status_reports(&GeneratePositionStatusReports::new(
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
            None,
            None,
            None,
        ))
        .await
        .expect("position reports");
    assert!(
        positions.is_empty(),
        "prior-session position must not survive a disconnect/reconnect cycle, was {positions:?}",
    );

    client.disconnect().await.expect("final disconnect");
}

mod serial_tests {
    use super::*;

    #[rstest]
    fn test_credentialless_paths_in_isolated_environment() {
        for test_name in [
            "test_connect_without_credentials_fails_fast",
            "test_submit_order_without_credentials_errors_synchronously",
        ] {
            let module = module_path!().split_once("::").unwrap().1;
            let test_name = format!("{module}::{test_name}");
            let mut command =
                Command::new(std::env::current_exe().expect("test executable must exist"));
            command.arg(&test_name).arg("--exact").arg("--ignored");

            for name in LIGHTER_ENV_VARS {
                command.env_remove(name);
            }

            let output = command.output().expect("isolated test process must run");
            assert!(
                output.status.success(),
                "isolated credentialless case {test_name} failed",
            );
            assert!(
                String::from_utf8_lossy(&output.stdout).contains("1 passed;"),
                "isolated credentialless case {test_name} must execute one test",
            );
        }
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "runs only in an isolated child process"]
    async fn test_connect_without_credentials_fails_fast() {
        let (addr, state) = start_server().await;
        let (mut client, _rx, _cache) = build_client_with(build_config_no_credentials(addr));

        let err = client.connect().await.unwrap_err();
        assert!(
            err.to_string().contains("requires credentials"),
            "unexpected error: {err}",
        );
        assert!(!client.is_connected());
        // The WS layer must never be dialed when credentials are missing.
        let connections = *state.connection_count.lock().await;
        assert_eq!(connections, 0, "WS must not be opened without credentials");
    }

    #[rstest]
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "runs only in an isolated child process"]
    async fn test_submit_order_without_credentials_errors_synchronously() {
        let (addr, _state) = start_server().await;

        let (client, cache, _rx) = {
            let (c, rx, ca) = build_client_with(build_config_no_credentials(addr));
            (c, ca, rx)
        };

        let order = make_limit_order(
            "O-NO-CREDS",
            OrderSide::Buy,
            Quantity::from("0.0050"),
            Price::from("2361.31"),
            TimeInForce::Gtc,
            false,
            false,
        );
        cache_order(&cache, order.clone());

        let err = client.submit_order(submit_command(&order)).unwrap_err();
        assert!(
            err.to_string()
                .contains("cannot submit without credentials"),
            "unexpected error: {err}",
        );
    }
}

#[rstest]
#[case::testnet(
    LighterDeployment::Lighter,
    LighterEnvironment::Testnet,
    Some(0),
    Value::Null
)]
#[case::mainnet_unavailable(
    LighterDeployment::Lighter,
    LighterEnvironment::Mainnet,
    None,
    json!({"1": LIGHTER_NAUTILUS_INTEGRATOR_ACCOUNT_INDEX}),
)]
#[case::mainnet_standard(
    LighterDeployment::Lighter,
    LighterEnvironment::Mainnet,
    Some(0),
    json!({"1": LIGHTER_NAUTILUS_INTEGRATOR_ACCOUNT_INDEX}),
)]
#[case::mainnet_premium(
    LighterDeployment::Lighter,
    LighterEnvironment::Mainnet,
    Some(1),
    json!({"1": LIGHTER_NAUTILUS_INTEGRATOR_ACCOUNT_INDEX}),
)]
#[case::mainnet_plus(
    LighterDeployment::Lighter,
    LighterEnvironment::Mainnet,
    Some(2),
    json!({"1": LIGHTER_NAUTILUS_INTEGRATOR_ACCOUNT_INDEX}),
)]
#[case::mainnet_builder(
    LighterDeployment::Lighter,
    LighterEnvironment::Mainnet,
    Some(3),
    json!({"1": LIGHTER_NAUTILUS_INTEGRATOR_ACCOUNT_INDEX}),
)]
#[case::mainnet_unknown(
    LighterDeployment::Lighter,
    LighterEnvironment::Mainnet,
    Some(7),
    json!({"1": LIGHTER_NAUTILUS_INTEGRATOR_ACCOUNT_INDEX}),
)]
#[case::robinhood_mainnet(
    LighterDeployment::Robinhood,
    LighterEnvironment::Mainnet,
    Some(0),
    json!({"1": LIGHTER_ROBINHOOD_NAUTILUS_INTEGRATOR_ACCOUNT_INDEX}),
)]
#[case::robinhood_testnet(
    LighterDeployment::Robinhood,
    LighterEnvironment::Testnet,
    Some(0),
    Value::Null
)]
#[tokio::test(flavor = "multi_thread")]
async fn test_submit_limit_order_emits_submitted_and_signs_sendtx(
    #[case] deployment: LighterDeployment,
    #[case] environment: LighterEnvironment,
    #[case] account_type: Option<u8>,
    #[case] mut expected_attributes: Value,
    #[values(false, true)] override_modes: bool,
) {
    if expected_attributes.is_null() {
        expected_attributes = json!({});
    }

    expected_attributes["6"] = json!(u8::from(override_modes));
    expected_attributes["7"] = json!(u8::from(override_modes));

    let params = override_modes.then(|| {
        serde_json::from_value(json!({
            "self_trade_behavior_mode": "expire_taker",
            "self_trade_equality_mode": "master_account_index",
        }))
        .unwrap()
    });

    let (addr, state) = start_server().await;
    *state.account_type.lock().await = account_type;
    let mut config = build_config(addr);
    config.environment = environment;
    config.deployment = deployment;
    config.venue = Some(*LIGHTER_VENUE);
    state.chain_id.store(config.chain_id(), Ordering::Relaxed);
    let (mut client, mut rx, cache) = build_client_with(config);
    client.connect().await.expect("connect");

    let order = make_limit_order(
        "O-LIMIT-1",
        OrderSide::Buy,
        Quantity::from("0.0050"),
        Price::from("2361.31"),
        TimeInForce::Gtc,
        false,
        false,
    );
    cache_order(&cache, order.clone());

    let mut command = submit_command(&order);
    command.params = params;
    client.submit_order(command).expect("submit");

    // The optimistic OrderSubmitted is emitted synchronously from the
    // dispatch path; it must precede any venue ack on the channel.
    let event = next_order_event(&mut rx, Duration::from_secs(2))
        .await
        .expect("expected OrderSubmitted");

    match event {
        OrderEventAny::Submitted(s) => assert_eq!(s.client_order_id, order.client_order_id()),
        other => panic!("expected OrderSubmitted, was {other:?}"),
    }

    await_send_tx_count(&state, 1).await;
    let frames = state.send_txs().await;
    assert_eq!(frames.len(), 1, "single CreateOrder sendTx expected");
    // CreateOrder = tx_type 14 per Lighter's L2 transaction taxonomy.
    assert_eq!(send_tx_type(&frames[0]), 14);

    let info = send_tx_info(&frames[0]);
    assert_eq!(
        info["MarketIndex"], TEST_MARKET_INDEX,
        "tx_info.MarketIndex must point at the registered market",
    );
    assert_eq!(info["IsAsk"], 0); // buys serialize as 0
    assert_eq!(info["Price"], 236_131); // 2361.31 * 100
    assert_eq!(info["BaseAmount"], 50); // 0.0050 * 10_000
    assert_eq!(info["L2TxAttributes"], expected_attributes);

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case::testnet(LighterDeployment::Lighter, LighterEnvironment::Testnet, Value::Null)]
#[case::mainnet_standard(
    LighterDeployment::Lighter,
    LighterEnvironment::Mainnet,
    json!({"1": LIGHTER_NAUTILUS_INTEGRATOR_ACCOUNT_INDEX}),
)]
#[case::robinhood_mainnet(
    LighterDeployment::Robinhood,
    LighterEnvironment::Mainnet,
    json!({"1": LIGHTER_ROBINHOOD_NAUTILUS_INTEGRATOR_ACCOUNT_INDEX}),
)]
#[case::robinhood_testnet(LighterDeployment::Robinhood, LighterEnvironment::Testnet, Value::Null)]
#[tokio::test(flavor = "multi_thread")]
async fn test_submit_order_list_shares_correlated_transport_batch(
    #[case] deployment: LighterDeployment,
    #[case] environment: LighterEnvironment,
    #[case] mut expected_attributes: Value,
    #[values(false, true)] override_modes: bool,
) {
    if expected_attributes.is_null() {
        expected_attributes = json!({});
    }

    expected_attributes["6"] = json!(u8::from(override_modes));
    expected_attributes["7"] = json!(u8::from(override_modes));

    let params = override_modes.then(|| {
        serde_json::from_value(json!({
            "self_trade_behavior_mode": "expire_taker",
            "self_trade_equality_mode": "master_account_index",
        }))
        .unwrap()
    });

    let (addr, state) = start_server().await;
    let mut config = build_config(addr);
    config.environment = environment;
    config.deployment = deployment;
    config.venue = Some(*LIGHTER_VENUE);
    state.chain_id.store(config.chain_id(), Ordering::Relaxed);
    let (mut client, mut rx, cache) = build_client_with(config);
    client.connect().await.expect("connect");

    let order_a = make_limit_order(
        "O-LIST-A",
        OrderSide::Buy,
        Quantity::from("0.0050"),
        Price::from("2361.31"),
        TimeInForce::Gtc,
        false,
        false,
    );
    let order_b = make_limit_order(
        "O-LIST-B",
        OrderSide::Sell,
        Quantity::from("0.0100"),
        Price::from("2400.00"),
        TimeInForce::Gtc,
        true,
        false,
    );
    cache_order(&cache, order_a.clone());
    cache_order(&cache, order_b.clone());

    let mut command = submit_order_list_command(&[order_a.clone(), order_b.clone()], "OL-NATIVE");
    command.params = params;
    client.submit_order_list(command).expect("submit list");

    let submitted_a = next_order_event(&mut rx, Duration::from_secs(2))
        .await
        .expect("OrderSubmitted A");
    let submitted_b = next_order_event(&mut rx, Duration::from_secs(2))
        .await
        .expect("OrderSubmitted B");

    let submitted_ids = [submitted_a, submitted_b].map(|event| match event {
        OrderEventAny::Submitted(e) => e.client_order_id,
        other => panic!("expected Submitted, was {other:?}"),
    });

    assert!(submitted_ids.contains(&order_a.client_order_id()));
    assert!(submitted_ids.contains(&order_b.client_order_id()));

    await_send_tx_count(&state, 1).await;
    let frames = state.send_txs().await;
    assert_eq!(frames.len(), 1);
    let types: Vec<u8> =
        serde_json::from_str(frames[0]["data"]["tx_types"].as_str().unwrap()).unwrap();
    assert_eq!(types, vec![14, 14]);
    let infos = batch_tx_infos(&frames[0]);
    assert_eq!(infos.len(), 2);
    assert_eq!(infos[0]["MarketIndex"], TEST_MARKET_INDEX);
    assert_eq!(infos[0]["IsAsk"], 0);
    assert_eq!(infos[0]["BaseAmount"], 50);
    assert_eq!(infos[0]["Price"], 236_131);
    assert_eq!(infos[1]["MarketIndex"], TEST_MARKET_INDEX);
    assert_eq!(infos[1]["IsAsk"], 1);
    assert_eq!(infos[1]["BaseAmount"], 100);
    assert_eq!(infos[1]["Price"], 240_000);
    assert_eq!(infos[1]["TimeInForce"], 2);
    assert_eq!(infos[0]["L2TxAttributes"], expected_attributes);
    assert_eq!(infos[1]["L2TxAttributes"], expected_attributes);
    let first_nonce = infos[0]["Nonce"].as_i64().expect("first nonce");
    assert_eq!(infos[1]["Nonce"].as_i64(), Some(first_nonce + 1));
    assert!(
        next_order_event(&mut rx, Duration::from_millis(100))
            .await
            .is_none(),
        "sendTx handoff is not a per-order terminal outcome",
    );

    state.push_frame(&json!({
        "type": "jsonapi/sendtxbatch",
        "id": frames[0]["data"]["id"],
        "code": 21727,
        "message": "late duplicate batch rejection",
    }));

    for (i, order) in [&order_a, &order_b].iter().enumerate() {
        let index = infos[i]["ClientOrderIndex"].as_i64().unwrap();
        let venue_order_id = format!("{}", 281_476_929_510_801_i64 + i as i64);
        let mut entry = account_all_orders_open_entry(
            index,
            &venue_order_id,
            &index.to_string(),
            TEST_ORDER_NONCE,
        );
        entry["is_ask"] = json!(order.order_side() == OrderSide::Sell);
        state.push_frame(&json!({
            "type": "update/account_all_orders",
            "channel": format!("account_all_orders:{TEST_ACCOUNT_INDEX}"),
            "orders": {"0": [entry]},
        }));
    }

    for (i, order) in [&order_a, &order_b].iter().enumerate() {
        let event = next_order_event(&mut rx, Duration::from_secs(2))
            .await
            .unwrap();

        let OrderEventAny::Accepted(event) = event else {
            panic!("expected Accepted after correlated batch acknowledgement, was {event:?}");
        };

        assert_eq!(event.client_order_id, order.client_order_id());
        assert_eq!(
            event.venue_order_id,
            VenueOrderId::from(format!("{}", 281_476_929_510_801_i64 + i as i64))
        );
        assert_eq!(event.strategy_id, strategy_id());
        assert_eq!(event.instrument_id, eth_perp_id());
    }

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_order_list_batch_precedes_later_single_sendtx() {
    let (addr, state) = start_server().await;
    let mut config = build_config(addr);
    config.sendtx_quota_per_min = Some(24_000);
    let (mut client, mut rx, cache) = build_client_with(config);
    client.connect().await.expect("connect");

    let batch_a = make_limit_order(
        "O-SEQ-A",
        OrderSide::Buy,
        Quantity::from("0.0050"),
        Price::from("2361.31"),
        TimeInForce::Gtc,
        false,
        false,
    );
    let batch_b = make_limit_order(
        "O-SEQ-B",
        OrderSide::Sell,
        Quantity::from("0.0100"),
        Price::from("2400.00"),
        TimeInForce::Gtc,
        true,
        false,
    );
    let single = make_limit_order(
        "O-SEQ-C",
        OrderSide::Buy,
        Quantity::from("0.0050"),
        Price::from("2350.00"),
        TimeInForce::Gtc,
        false,
        false,
    );
    cache_order(&cache, batch_a.clone());
    cache_order(&cache, batch_b.clone());
    cache_order(&cache, single.clone());

    let command = submit_order_list_command(&[batch_a.clone(), batch_b.clone()], "OL-SEQ");
    client.submit_order_list(command).expect("submit list");

    let submitted_a = next_order_event(&mut rx, Duration::from_secs(2))
        .await
        .expect("OrderSubmitted A");
    let submitted_b = next_order_event(&mut rx, Duration::from_secs(2))
        .await
        .expect("OrderSubmitted B");

    let submitted_ids = [submitted_a, submitted_b].map(|event| match event {
        OrderEventAny::Submitted(e) => e.client_order_id,
        other => panic!("expected Submitted, was {other:?}"),
    });

    assert!(submitted_ids.contains(&batch_a.client_order_id()));
    assert!(submitted_ids.contains(&batch_b.client_order_id()));

    await_send_tx_count(&state, 1).await;

    client
        .submit_order(submit_command(&single))
        .expect("submit");
    let submitted_single = next_order_event(&mut rx, Duration::from_secs(2))
        .await
        .expect("OrderSubmitted single");

    match submitted_single {
        OrderEventAny::Submitted(e) => assert_eq!(e.client_order_id, single.client_order_id()),
        other => panic!("expected Submitted, was {other:?}"),
    }

    await_send_tx_count(&state, 2).await;

    let frames = state.send_txs().await;
    assert_eq!(frames.len(), 2);
    let mut infos = batch_tx_infos(&frames[0]);
    assert_eq!(send_tx_type(&frames[1]), 14);
    infos.push(send_tx_info(&frames[1]));
    assert_eq!(infos[0]["IsAsk"], 0);
    assert_eq!(infos[1]["IsAsk"], 1);
    assert_eq!(infos[2]["Price"], 235_000);
    let first_nonce = infos[0]["Nonce"].as_i64().expect("first nonce");
    assert_eq!(infos[1]["Nonce"].as_i64(), Some(first_nonce + 1));
    assert_eq!(infos[2]["Nonce"].as_i64(), Some(first_nonce + 2));

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_submit_post_only_order_carries_post_only_tif() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.expect("connect");

    let order = make_limit_order(
        "O-POST-ONLY",
        OrderSide::Sell,
        Quantity::from("0.0100"),
        Price::from("2400.00"),
        TimeInForce::Gtc,
        true,
        false,
    );
    cache_order(&cache, order.clone());
    client.submit_order(submit_command(&order)).expect("submit");

    let _submitted = next_order_event(&mut rx, Duration::from_secs(2)).await;
    await_send_tx_count(&state, 1).await;
    let frames = state.send_txs().await;
    let info = send_tx_info(&frames[0]);
    // Lighter's TIF taxonomy: post-only carries a dedicated tif byte
    // (`LighterOrderTimeInForce::PostOnly = 2`).
    assert_eq!(info["TimeInForce"], 2);
    assert_eq!(info["IsAsk"], 1); // sells serialize as 1

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_submit_reduce_only_flag_propagates_to_sendtx() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.expect("connect");

    let order = make_limit_order(
        "O-REDUCE-ONLY",
        OrderSide::Sell,
        Quantity::from("0.0050"),
        Price::from("2361.31"),
        TimeInForce::Gtc,
        false,
        true,
    );
    cache_order(&cache, order.clone());
    client.submit_order(submit_command(&order)).expect("submit");

    let _submitted = next_order_event(&mut rx, Duration::from_secs(2)).await;
    await_send_tx_count(&state, 1).await;
    let frames = state.send_txs().await;
    let info = send_tx_info(&frames[0]);
    assert_eq!(info["ReduceOnly"], 1);

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_submit_order_list_applies_slippage_override_to_each_price() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.expect("connect");

    let orders = [
        make_stop_market_order(
            "O-SLIPPAGE-BUY",
            OrderSide::Buy,
            Quantity::from("0.0050"),
            Price::from("2400.00"),
        ),
        make_stop_market_order(
            "O-SLIPPAGE-SELL",
            OrderSide::Sell,
            Quantity::from("0.0100"),
            Price::from("2300.00"),
        ),
    ];

    for order in &orders {
        cache_order(&cache, order.clone());
    }

    let mut command = submit_order_list_command(&orders, "OL-SLIPPAGE");
    command.params =
        Some(serde_json::from_value(json!({"market_order_slippage_bps": 37})).unwrap());

    client.submit_order_list(command).expect("submit list");
    await_send_tx_count(&state, 1).await;
    let frames = state.send_txs().await;
    let infos = batch_tx_infos(&frames[0]);

    for order in &orders {
        match next_order_event(&mut rx, Duration::from_secs(2))
            .await
            .unwrap()
        {
            OrderEventAny::Submitted(event) => {
                assert_eq!(event.client_order_id, order.client_order_id());
            }
            event => panic!("expected submitted event, was {event:?}"),
        }
    }

    assert_eq!(frames.len(), 1);
    assert_eq!(infos.len(), 2);
    assert_eq!(infos[0]["Price"], 240_888);
    assert_eq!(infos[0]["TriggerPrice"], 240_000);
    assert_eq!(infos[0]["BaseAmount"], 50);
    assert_eq!(infos[0]["IsAsk"], 0);
    assert_eq!(infos[1]["Price"], 229_149);
    assert_eq!(infos[1]["TriggerPrice"], 230_000);
    assert_eq!(infos[1]["BaseAmount"], 100);
    assert_eq!(infos[1]["IsAsk"], 1);

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_submit_stop_market_order_uses_ioc_priced_with_slippage() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.expect("connect");

    let trigger = Price::from("2400.00");
    let order = make_stop_market_order(
        "O-STOP-MKT",
        OrderSide::Buy,
        Quantity::from("0.0050"),
        trigger,
    );
    cache_order(&cache, order.clone());
    client.submit_order(submit_command(&order)).expect("submit");

    let _submitted = next_order_event(&mut rx, Duration::from_secs(2)).await;
    await_send_tx_count(&state, 1).await;
    let frames = state.send_txs().await;
    let info = send_tx_info(&frames[0]);
    // The signed payload carries the trigger price plus the slippage-bounded
    // protection price (>= trigger for buys). The exact price is the trigger
    // adjusted by 50 bps (config default), but only the ordering is pinned
    // to keep the test resilient to a config tweak.
    assert_eq!(info["TimeInForce"], 0);
    assert!(
        info["OrderExpiry"].as_i64().unwrap() > 0,
        "conditional market trigger must carry a positive resting expiry",
    );
    let price = info["Price"].as_i64().unwrap();
    let trigger_ticks = info["TriggerPrice"].as_i64().unwrap();
    assert_eq!(trigger_ticks, 240_000);
    assert!(
        price >= trigger_ticks,
        "buy protection price must be >= trigger; price={price} trigger={trigger_ticks}",
    );

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case::stop_limit_buy(OrderType::StopLimit, OrderSide::Buy, 3, 1)]
#[case::market_if_touched_buy(OrderType::MarketIfTouched, OrderSide::Buy, 4, 0)]
#[case::limit_if_touched_buy(OrderType::LimitIfTouched, OrderSide::Buy, 5, 1)]
#[case::stop_market_sell(OrderType::StopMarket, OrderSide::Sell, 2, 0)]
#[tokio::test(flavor = "multi_thread")]
async fn test_submit_conditional_order_matrix_signs_expected_wire_shape(
    #[case] order_type: OrderType,
    #[case] side: OrderSide,
    #[case] expected_type: u8,
    #[case] expected_tif: u8,
) {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.expect("connect");

    let order = make_conditional_order_for(
        eth_perp_id(),
        order_type,
        &format!("O-CONDITIONAL-{order_type:?}-{side:?}"),
        side,
        Quantity::from("0.0050"),
        Price::from("2400.00"),
        TimeInForce::Gtc,
    );
    cache_order(&cache, order.clone());
    client.submit_order(submit_command(&order)).expect("submit");

    let submitted = next_order_event(&mut rx, Duration::from_secs(2))
        .await
        .expect("OrderSubmitted");
    assert!(matches!(submitted, OrderEventAny::Submitted(_)));
    await_send_tx_count(&state, 1).await;
    let frames = state.send_txs().await;
    let info = send_tx_info(&frames[0]);
    assert_eq!(info["Type"], expected_type);
    assert_eq!(info["TimeInForce"], expected_tif);
    assert_eq!(info["IsAsk"], u8::from(side == OrderSide::Sell));
    assert_eq!(info["TriggerPrice"], 240_000);
    assert!(info["OrderExpiry"].as_i64().unwrap() > 0);

    if matches!(
        order_type,
        OrderType::StopMarket | OrderType::MarketIfTouched
    ) {
        let price = info["Price"].as_i64().unwrap();
        let trigger = info["TriggerPrice"].as_i64().unwrap();

        if side == OrderSide::Buy {
            assert!(price >= trigger);
        } else {
            assert!(price <= trigger);
        }
    } else {
        assert_eq!(info["Price"], 240_100);
    }

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_submit_limit_ioc_signs_zero_expiry() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.expect("connect");

    let order = make_limit_order(
        "O-LIMIT-IOC",
        OrderSide::Buy,
        Quantity::from("0.0050"),
        Price::from("2361.31"),
        TimeInForce::Ioc,
        false,
        false,
    );
    cache_order(&cache, order.clone());
    client.submit_order(submit_command(&order)).expect("submit");

    assert!(matches!(
        next_order_event(&mut rx, Duration::from_secs(2)).await,
        Some(OrderEventAny::Submitted(_)),
    ));
    await_send_tx_count(&state, 1).await;
    let frames = state.send_txs().await;
    let info = send_tx_info(&frames[0]);
    assert_eq!(info["Type"], 0);
    assert_eq!(info["TimeInForce"], 0);
    assert_eq!(info["OrderExpiry"], 0);

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_submit_market_order_without_quote_denies_locally() {
    // Market orders require a cached quote to derive the worst-acceptable
    // price; without one, dispatch fails and the order is denied. This
    // guard exists so we never burn a nonce on an unpriced market order.
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.expect("connect");

    let order = make_market_order(
        "O-MARKET-NO-QUOTE",
        OrderSide::Buy,
        Quantity::from("0.0050"),
    );
    cache_order(&cache, order.clone());

    client
        .submit_order(submit_command(&order))
        .expect("local denial should not return Err to the engine");
    let reason = assert_local_order_denied_once(&mut rx, &state, "no cached quote").await;
    assert!(reason.starts_with("VALIDATION_FAILED:"));

    // Confirm the denied order did not consume or leak the initial nonce
    let follow_up = make_limit_order(
        "O-POST-NO-QUOTE-NONCE",
        OrderSide::Buy,
        Quantity::from("0.0050"),
        Price::from("2361.31"),
        TimeInForce::Gtc,
        false,
        false,
    );
    cache_order(&cache, follow_up.clone());
    client
        .submit_order(submit_command(&follow_up))
        .expect("follow-up limit order submit");
    await_send_tx_count(&state, 1).await;
    let frames = state.send_txs().await;
    assert_eq!(send_tx_info(&frames[0])["Nonce"], TEST_NEXT_NONCE);

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_submit_fok_limit_order_denies_once_without_error() {
    let (addr, state) = start_server().await;
    let (client, mut rx, cache) = build_client(addr);

    let order = make_limit_order(
        "O-LIMIT-FOK",
        OrderSide::Buy,
        Quantity::from("0.0050"),
        Price::from("2361.31"),
        TimeInForce::Fok,
        false,
        false,
    );
    cache_order(&cache, order.clone());

    client
        .submit_order(submit_command(&order))
        .expect("local denial should not return Err to the engine");
    assert_local_order_denied_once(&mut rx, &state, "UNSUPPORTED_TIME_IN_FORCE: FOK").await;
}

#[rstest]
#[case::quote_quantity(
    make_limit_order_with_quantity_options("O-LIMIT-QUOTE-QTY", true, None),
    "UNSUPPORTED_QUOTE_QUANTITY"
)]
#[case::display_qty(
    make_limit_order_with_quantity_options(
        "O-LIMIT-DISPLAY-QTY",
        false,
        Some(Quantity::from("0.0010")),
    ),
    "VALIDATION_FAILED: Lighter orders do not support display_qty iceberg instructions"
)]
#[tokio::test(flavor = "multi_thread")]
async fn test_submit_unsupported_quantity_options_deny_locally(
    #[case] order: OrderAny,
    #[case] expected_reason: &str,
) {
    let (addr, state) = start_server().await;
    let (client, mut rx, cache) = build_client(addr);
    cache_order(&cache, order.clone());

    client
        .submit_order(submit_command(&order))
        .expect("local denial should not return Err to the engine");
    let reason = assert_local_order_denied_once(&mut rx, &state, expected_reason).await;
    assert_eq!(reason, expected_reason);
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_submit_conditional_market_ioc_denies_once_without_error() {
    let (addr, state) = start_server().await;
    let (client, mut rx, cache) = build_client(addr);

    let order = make_stop_market_order_with_tif(
        "O-STOP-MARKET-IOC",
        OrderSide::Buy,
        Quantity::from("0.0050"),
        Price::from("2400.00"),
        TimeInForce::Ioc,
    );
    cache_order(&cache, order.clone());

    client
        .submit_order(submit_command(&order))
        .expect("local denial should not return Err to the engine");
    assert_local_order_denied_once(&mut rx, &state, "positive expiry").await;
}

#[rstest]
#[case(OrderType::StopMarket)]
#[case(OrderType::StopLimit)]
#[case(OrderType::MarketIfTouched)]
#[case(OrderType::LimitIfTouched)]
#[tokio::test(flavor = "multi_thread")]
async fn test_submit_spot_conditional_order_denies_locally(#[case] order_type: OrderType) {
    let (addr, state) = start_server().await;
    let (client, mut rx, cache) = build_client(addr);
    cache
        .borrow_mut()
        .add_instrument(test_spot_instrument())
        .expect("add spot instrument");

    let order = make_conditional_order_for(
        eth_spot_id(),
        order_type,
        &format!("O-SPOT-{order_type:?}"),
        OrderSide::Buy,
        Quantity::from("1.00"),
        Price::from("1.2000"),
        TimeInForce::Gtc,
    );
    cache_order(&cache, order.clone());

    client
        .submit_order(submit_command(&order))
        .expect("local denial should not return Err to the engine");
    assert_local_order_denied_once(&mut rx, &state, "spot markets").await;
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_submit_order_venue_rejection_emits_order_rejected() {
    // Pins commit 5de009e15c: when the venue replies to a sendTx with a
    // non-200 code, the adapter must emit a typed `OrderRejected` keyed on
    // the head-of-queue pending CreateOrder cloid.
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.expect("connect");

    // Install a rejection on the next sendTx ack.
    *state.next_send_tx_ack.lock().await = Some(json!({
        "type": "jsonapi/sendtx",
        "code": 21029,
        "message": "insufficient margin",
    }));

    let order = make_limit_order(
        "O-VENUE-REJECT",
        OrderSide::Buy,
        Quantity::from("0.0050"),
        Price::from("2361.31"),
        TimeInForce::Gtc,
        false,
        false,
    );
    cache_order(&cache, order.clone());
    client.submit_order(submit_command(&order)).expect("submit");

    // OrderSubmitted is optimistic; OrderRejected follows from the ack.
    let submitted = next_order_event(&mut rx, Duration::from_secs(2))
        .await
        .expect("expected OrderSubmitted");
    assert!(matches!(submitted, OrderEventAny::Submitted(_)));

    let rejected = next_order_event(&mut rx, Duration::from_secs(2))
        .await
        .expect("expected OrderRejected");

    match rejected {
        OrderEventAny::Rejected(r) => {
            assert_eq!(r.client_order_id, order.client_order_id());
            let reason = r.reason.as_str();
            assert_eq!(reason, "LIGHTER_21029: insufficient margin");
        }
        other => panic!("expected OrderRejected, was {other:?}"),
    }

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_acknowledged_create_failed_by_sequencer_emits_order_rejected() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.expect("connect");
    state.tx_responses.lock().await.push_back(json!({
        "status": 0,
        "event_info": json!({"ae":"reduce only increases position"}).to_string(),
    }));

    let order = make_limit_order(
        "O-ACK-CREATE-REJECT",
        OrderSide::Sell,
        Quantity::from("0.0050"),
        Price::from("2361.31"),
        TimeInForce::Gtc,
        false,
        true,
    );
    cache_order(&cache, order.clone());
    client.submit_order(submit_command(&order)).expect("submit");
    await_send_tx_count(&state, 1).await;
    let first_info = send_tx_info(&state.send_txs().await[0]);

    assert!(matches!(
        next_order_event(&mut rx, Duration::from_secs(2)).await,
        Some(OrderEventAny::Submitted(_)),
    ));
    let rejected = next_order_event(&mut rx, Duration::from_secs(4))
        .await
        .expect("acknowledged create rejection");

    match rejected {
        OrderEventAny::Rejected(event) => {
            assert_eq!(event.client_order_id, order.client_order_id());
            assert!(
                event.reason.contains("sequencer rejected"),
                "unexpected rejection reason: {}",
                event.reason,
            );
            assert!(
                event.reason.contains("reduce only increases position"),
                "unexpected rejection reason: {}",
                event.reason,
            );
        }
        other => panic!("expected OrderRejected, was {other:?}"),
    }

    assert_eq!(state.active_orders_calls.load(Ordering::Relaxed), 1);
    assert_eq!(state.tx_calls.load(Ordering::Relaxed), 1);

    client
        .submit_order(submit_command(&order))
        .expect("resubmit");
    await_send_tx_count(&state, 2).await;
    let second_info = send_tx_info(&state.send_txs().await[1]);
    assert_eq!(
        second_info["ClientOrderIndex"],
        first_info["ClientOrderIndex"],
    );
    assert_eq!(
        second_info["Nonce"].as_i64(),
        first_info["Nonce"].as_i64().map(|nonce| nonce + 1),
    );

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_acknowledged_create_allows_delayed_active_order() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.expect("connect");

    let order = make_limit_order(
        "O-ACK-CREATE-DELAYED",
        OrderSide::Buy,
        Quantity::from("0.0050"),
        Price::from("2361.31"),
        TimeInForce::Gtc,
        false,
        false,
    );
    cache_order(&cache, order.clone());
    client.submit_order(submit_command(&order)).expect("submit");
    await_send_tx_count(&state, 1).await;
    let info = send_tx_info(&state.send_txs().await[0]);
    let client_order_index = info["ClientOrderIndex"].as_i64().unwrap();
    let nonce = info["Nonce"].as_i64().unwrap();
    let mut active_order = http_order_fixture(
        "281476929510500",
        &client_order_index.to_string(),
        "open",
        "0.0000",
    );
    active_order["nonce"] = json!(nonce);
    let mut stale_order = active_order.clone();
    stale_order["order_index"] = json!("281476929510499");
    stale_order["nonce"] = json!(nonce - 1);
    state.active_orders_responses.lock().await.extend([
        http_orders_payload(&[stale_order], None),
        http_orders_payload(&[active_order], None),
    ]);
    state.tx_responses.lock().await.push_back(json!({
        "status": 1,
        "event_info": json!({"ae":""}).to_string(),
    }));

    let report = next_event_matching(&mut rx, Duration::from_secs(7), |event| {
        matches!(event, ExecutionEvent::Report(ExecutionReport::Order(_)))
    })
    .await
    .expect("delayed order status report");

    match report {
        ExecutionEvent::Report(ExecutionReport::Order(report)) => {
            assert_eq!(report.client_order_id, Some(order.client_order_id()));
            assert_eq!(report.venue_order_id, VenueOrderId::from("281476929510500"));
            assert_eq!(report.order_status, OrderStatus::Accepted);
        }
        other => panic!("expected OrderStatusReport, was {other:?}"),
    }

    assert_eq!(state.active_orders_calls.load(Ordering::Relaxed), 2);
    assert_eq!(state.tx_calls.load(Ordering::Relaxed), 1);
    assert!(
        next_event_matching(&mut rx, Duration::from_millis(500), |event| {
            matches!(event, ExecutionEvent::Order(OrderEventAny::Rejected(_)))
        })
        .await
        .is_none(),
        "delayed valid create must not be rejected",
    );

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_account_order_event_wins_create_probe_race() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.expect("connect");
    state.tx_response_blocked.store(true, Ordering::Release);
    state.tx_responses.lock().await.push_back(json!({
        "status": 0,
        "event_info": json!({"ae":"reduce only increases position"}).to_string(),
    }));

    let order = make_limit_order(
        "O-ACK-CREATE-RACE",
        OrderSide::Buy,
        Quantity::from("0.0050"),
        Price::from("2361.31"),
        TimeInForce::Gtc,
        false,
        false,
    );
    cache_order(&cache, order.clone());
    client.submit_order(submit_command(&order)).expect("submit");
    await_send_tx_count(&state, 1).await;
    let info = send_tx_info(&state.send_txs().await[0]);
    let client_order_index = info["ClientOrderIndex"].as_i64().unwrap();
    let nonce = info["Nonce"].as_i64().unwrap();
    assert!(matches!(
        next_order_event(&mut rx, Duration::from_secs(2)).await,
        Some(OrderEventAny::Submitted(_)),
    ));

    await_tx_calls(&state, 1).await;
    state.push_frame(&json!({
        "type": "update/account_all_orders",
        "channel": format!("account_all_orders:{TEST_ACCOUNT_INDEX}"),
        "orders": {
            "0": [account_all_orders_open_entry(
                client_order_index,
                "281476929510501",
                &client_order_index.to_string(),
                nonce,
            )]
        }
    }));
    assert!(matches!(
        next_order_event(&mut rx, Duration::from_secs(2)).await,
        Some(OrderEventAny::Accepted(_)),
    ));
    state.tx_response_release.notify_one();
    assert!(
        next_event_matching(&mut rx, Duration::from_millis(2500), |event| {
            matches!(event, ExecutionEvent::Order(OrderEventAny::Rejected(_)))
        })
        .await
        .is_none(),
        "account order event must prevent a probe rejection",
    );
    assert_eq!(state.active_orders_calls.load(Ordering::Relaxed), 1);
    assert_eq!(state.tx_calls.load(Ordering::Relaxed), 1);

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_reconnect_during_create_probe_preserves_identity() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.expect("connect");
    state.tx_response_blocked.store(true, Ordering::Release);
    state.tx_responses.lock().await.push_back(json!({
        "status": 0,
        "event_info": json!({"ae":"reduce only increases position"}).to_string(),
    }));

    let order = make_limit_order(
        "O-ACK-CREATE-RECONNECT",
        OrderSide::Buy,
        Quantity::from("0.0050"),
        Price::from("2361.31"),
        TimeInForce::Gtc,
        false,
        false,
    );
    cache_order(&cache, order.clone());
    client.submit_order(submit_command(&order)).expect("submit");
    await_send_tx_count(&state, 1).await;
    let info = send_tx_info(&state.send_txs().await[0]);
    let client_order_index = info["ClientOrderIndex"].as_i64().unwrap();
    let nonce = info["Nonce"].as_i64().unwrap();
    assert!(matches!(
        next_order_event(&mut rx, Duration::from_secs(2)).await,
        Some(OrderEventAny::Submitted(_)),
    ));
    await_tx_calls(&state, 1).await;

    let subscribe_count = state.subscribes().await.len();
    state.close_after_next_frame.store(true, Ordering::Release);
    let tickle = make_limit_order(
        "O-ACK-CREATE-RECONNECT-TICKLE",
        OrderSide::Buy,
        Quantity::from("0.0050"),
        Price::from("2361.31"),
        TimeInForce::Gtc,
        false,
        false,
    );
    let tickle_id = tickle.client_order_id();
    cache_order(&cache, tickle);
    client
        .cancel_order(CancelOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            eth_perp_id(),
            tickle_id,
            Some(VenueOrderId::from("1")),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .expect("reconnect tickle");
    await_subscribe_count(&state, subscribe_count + 4).await;
    state.tx_response_release.notify_one();

    assert!(
        next_event_matching(&mut rx, Duration::from_millis(500), |event| {
            matches!(event, ExecutionEvent::Order(OrderEventAny::Rejected(_)))
        })
        .await
        .is_none(),
        "a stale-epoch transaction response must not reject the create",
    );
    state.push_frame(&json!({
        "type": "update/account_all_orders",
        "channel": format!("account_all_orders:{TEST_ACCOUNT_INDEX}"),
        "orders": {
            "0": [account_all_orders_open_entry(
                client_order_index,
                "281476929510503",
                &client_order_index.to_string(),
                nonce,
            )]
        }
    }));
    assert!(matches!(
        next_order_event(&mut rx, Duration::from_secs(2)).await,
        Some(OrderEventAny::Accepted(_)),
    ));

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case::failed(0, "application_error", Some(OrderStatus::Rejected), 1)]
#[case::executed_application_error(2, "application_error", Some(OrderStatus::Rejected), 1)]
#[case::executed_after_two_reconnects(2, "valid", Some(OrderStatus::Accepted), 1)]
#[case::post_only_rejection(2, "post_only", Some(OrderStatus::Rejected), 1)]
#[case::unreceived(21500, "valid", None, 3)]
#[case::wrong_receipt_account(2, "wrong_account", None, 1)]
#[case::nonfinal_status(1, "application_error", None, 3)]
#[case::malformed_application_error(2, "nonstring_error", None, 3)]
#[case::missing_application_error(2, "missing_error", None, 3)]
#[case::positional_application_result(2, "positional_event", None, 3)]
#[case::failed_positional_application_result(0, "positional_event", Some(OrderStatus::Rejected), 1)]
#[case::positional_order_receipt(2, "positional_order", None, 3)]
#[case::positional_transaction_info(2, "positional_info", None, 3)]
#[tokio::test(flavor = "multi_thread")]
async fn test_reconnect_checks_unanswered_create_receipt(
    #[case] status: u32,
    #[case] event_shape: &str,
    #[case] expected: Option<OrderStatus>,
    #[case] lookups: usize,
) {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.expect("connect");
    assert!(client.retain_unresolved_submissions());
    let post_only = event_shape == "post_only";

    let order = make_limit_order(
        "O-RECONNECT-RECEIPT",
        OrderSide::Buy,
        Quantity::from("0.0050"),
        Price::from("2361.31"),
        if post_only {
            TimeInForce::Gtc
        } else {
            TimeInForce::Ioc
        },
        post_only,
        false,
    );

    let cloid = order.client_order_id();
    let venue_id = VenueOrderId::new("281476929510555");

    // Receipt fields captured from Lighter mainnet `/tx` with identifiers replaced
    let mut receipt = load_json("http_create_order_receipt_event.json");
    receipt["to"]["u"] = json!("__CLOID_INDEX__");
    receipt["to"]["a"] = json!(TEST_ACCOUNT_INDEX);
    let reason = "reduce only increases position";

    match event_shape {
        "valid" | "post_only" | "positional_info" => {}
        "application_error" => receipt = json!({"ae": reason}),
        "wrong_account" => receipt["to"]["a"] = json!(TEST_ACCOUNT_INDEX + 1),
        "nonstring_error" => receipt["ae"] = json!(4),
        "missing_error" => {
            receipt.as_object_mut().unwrap().remove("ae");
        }
        "positional_event" => receipt = json!(["post-only"]),
        "positional_order" => {
            receipt["to"] = json!([receipt["to"]["i"], "__CLOID_INDEX__", TEST_ACCOUNT_INDEX]);
        }
        _ => unreachable!(),
    }

    let mut tx = if status == 21500 {
        json!({"code":21500,"message":"transaction not found"})
    } else {
        json!({"status":status,"event_info":receipt.to_string()})
    };

    if event_shape == "positional_info" {
        tx["info"] = json!(json!(["__CLOID_INDEX__"]).to_string());
    }

    state
        .tx_responses
        .lock()
        .await
        .extend(std::iter::repeat_n(tx, lookups));
    let mut receipt_requested = state.tx_response_started.subscribe();
    let reconnect_again = expected == Some(OrderStatus::Accepted);
    state
        .tx_response_blocked
        .store(reconnect_again, Ordering::Release);
    *state.next_send_tx_ack.lock().await = Some(Value::Null);
    state.close_after_next_frame.store(true, Ordering::Release);
    cache_order(&cache, order.clone());
    client.submit_order(submit_command(&order)).expect("submit");
    assert!(matches!(
        next_order_event(&mut rx, Duration::from_secs(2)).await,
        Some(OrderEventAny::Submitted(event)) if event.client_order_id == cloid,
    ));
    await_tx_calls(&state, lookups).await;

    if reconnect_again {
        tokio::time::timeout(Duration::from_secs(2), receipt_requested.recv())
            .await
            .expect("receipt lookup started before reconnect")
            .expect("receipt lookup notification");
        let mut nonce_requests = state.next_nonce_requested.subscribe();
        state.force_close_sockets();
        tokio::time::timeout(Duration::from_secs(5), nonce_requests.recv())
            .await
            .expect("nonce refresh after second reconnect")
            .expect("nonce refresh notification");
        state.tx_response_release.notify_one();
    }

    if post_only {
        assert!(
            next_order_event(&mut rx, Duration::from_millis(200))
                .await
                .is_none()
        );

        let info = send_tx_info(&state.send_txs().await[0]);
        let index = info["ClientOrderIndex"].as_i64().unwrap();
        let nonce = info["Nonce"].as_i64().unwrap();
        let mut venue_order =
            account_all_orders_open_entry(index, venue_id.as_str(), &index.to_string(), nonce);
        venue_order["order_index"] = receipt["to"]["i"].clone();
        venue_order["status"] = json!("canceled-post-only");
        venue_order["time_in_force"] = json!("post-only");
        state.push_frame(&json!({
            "type": "update/account_all_orders",
            "channel": format!("account_all_orders:{TEST_ACCOUNT_INDEX}"),
            "orders": {"0": [venue_order]},
        }));
    }

    let received = next_order_event(&mut rx, Duration::from_millis(500)).await;

    let expected_reason = match event_shape {
        "post_only" => "post-only",
        "positional_event" => "transaction failed without an application error",
        _ => reason,
    };

    match expected {
        Some(OrderStatus::Accepted) => assert!(matches!(received,
            Some(OrderEventAny::Accepted(event)) if event.client_order_id == cloid && event.venue_order_id == venue_id)),
        Some(OrderStatus::Rejected) => assert!(matches!(received,
            Some(OrderEventAny::Rejected(event)) if event.client_order_id == cloid
                && event.reason.contains(expected_reason) && event.due_post_only == post_only)),
        None => {
            assert_eq!(received, None);
        }
        _ => unreachable!(),
    }

    assert_eq!(state.send_txs().await.len(), 1);
    assert_eq!(state.active_orders_calls.load(Ordering::Relaxed), 0);
    assert_eq!(state.trades_calls.load(Ordering::Relaxed), 0);
    client.disconnect().await.expect("disconnect");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_reconnect_rejects_create_superseded_at_its_nonce() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.expect("connect");
    let connections_before = state.total_connections.load(Ordering::Acquire);

    let original = make_limit_order(
        "O-UNANSWERED",
        OrderSide::Buy,
        Quantity::from("0.0050"),
        Price::from("2361.31"),
        TimeInForce::Ioc,
        false,
        false,
    );
    let original_id = original.client_order_id();
    *state.next_send_tx_ack.lock().await = Some(Value::Null);
    state.close_after_next_frame.store(true, Ordering::Release);
    cache_order(&cache, original.clone());
    client.submit_order(submit_command(&original)).unwrap();
    assert!(matches!(
        next_order_event(&mut rx, Duration::from_secs(2)).await,
        Some(OrderEventAny::Submitted(event)) if event.client_order_id == original_id,
    ));
    wait_until_async(
        || async {
            state.total_connections.load(Ordering::Acquire) > connections_before
                && state.tx_calls.load(Ordering::Acquire) > 0
        },
        Duration::from_secs(5),
    )
    .await;

    let replacement = make_limit_order(
        "O-REPLACEMENT",
        OrderSide::Buy,
        Quantity::from("0.0050"),
        Price::from("2361.31"),
        TimeInForce::Gtc,
        false,
        false,
    );
    let replacement_id = replacement.client_order_id();
    cache_order(&cache, replacement.clone());
    client.submit_order(submit_command(&replacement)).unwrap();
    assert!(matches!(
        next_order_event(&mut rx, Duration::from_secs(2)).await,
        Some(OrderEventAny::Denied(event)) if event.client_order_id == replacement_id,
    ));
    assert_eq!(state.send_txs().await.len(), 1);

    let mut nonce_ready = state.next_nonce_response_ready.subscribe();
    state
        .next_nonce
        .store(TEST_NEXT_NONCE + 1, Ordering::Release);
    await_next_nonce_response(
        &mut nonce_ready,
        TEST_NEXT_NONCE + 1,
        Duration::from_secs(5),
    )
    .await;

    submit_until_nonce_ready(&client, &mut rx, &replacement).await;
    await_send_tx_count(&state, 2).await;
    let frames = state.send_txs().await;
    let chain_id = state.chain_id.load(Ordering::Relaxed);
    let original_info = send_tx_info(&frames[0]);
    let replacement_info = send_tx_info(&frames[1]);
    let replacement_index = replacement_info["ClientOrderIndex"].as_i64().unwrap();
    let nonce = original_info["Nonce"].as_i64().unwrap();
    assert_eq!(replacement_info["Nonce"], nonce + 1);
    let original_hash = order_tx_hash(send_tx_type(&frames[0]), &original_info, chain_id);
    let mut competing_info = replacement_info.clone();
    competing_info["Nonce"] = json!(nonce);
    let competing_hash = order_tx_hash(send_tx_type(&frames[1]), &competing_info, chain_id);
    assert_ne!(original_hash, competing_hash);

    let proof = json!({
        "type": "update/account_tx",
        "channel": format!("account_tx:{TEST_ACCOUNT_INDEX}"),
        "txs": [{
            "type": send_tx_type(&frames[1]),
            "status": 2,
            "hash": competing_hash,
            "account_index": TEST_ACCOUNT_INDEX,
            "api_key_index": TEST_API_KEY_INDEX,
            "nonce": nonce,
            "event_info": r#"{"ae":""}"#,
        }],
    });

    for (field, value) in [
        ("account_index", json!(TEST_ACCOUNT_INDEX + 1)),
        ("api_key_index", json!(TEST_API_KEY_INDEX + 1)),
        ("nonce", json!(nonce + 1)),
        ("status", json!(1)),
        ("type", json!(7)),
        ("hash", json!("0x")),
        ("nonce", json!("not a nonce")),
    ] {
        let mut unproven = proof.clone();
        unproven["txs"][0][field] = value;
        state.push_frame(&unproven);
    }

    let venue_id = VenueOrderId::new("281476929510556");
    state.push_frame(&json!({
        "type": "update/account_all_orders",
        "channel": format!("account_all_orders:{TEST_ACCOUNT_INDEX}"),
        "orders": {"0": [account_all_orders_open_entry(
            replacement_index,
            venue_id.as_str(),
            &replacement_index.to_string(),
            TEST_ORDER_NONCE,
        )]},
    }));
    assert!(matches!(
        next_order_event(&mut rx, Duration::from_secs(2)).await,
        Some(OrderEventAny::Accepted(event))
            if event.client_order_id == replacement_id && event.venue_order_id == venue_id,
    ));
    assert!(
        next_order_event(&mut rx, Duration::from_millis(50))
            .await
            .is_none()
    );

    state.push_frame(&proof);
    assert!(matches!(
        next_order_event(&mut rx, Duration::from_secs(2)).await,
        Some(OrderEventAny::Rejected(event))
            if event.client_order_id == original_id
                && event.reason.as_str() == "Lighter create not applied: another transaction executed at its nonce"
                && !event.due_post_only,
    ));
    assert_eq!(state.send_txs().await.len(), 2);
    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case::executed("executed")]
#[case::unknown("unknown")]
#[case::wrong_nonce("wrong_nonce")]
#[case::delayed_history("delayed_history")]
#[case::in_progress("in_progress")]
#[case::reused_active_index("reused_active_index")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_query_recovers_unanswered_ioc_on_connected_socket(#[case] scenario: &str) {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.unwrap();
    await_subscribe_count(&state, 4).await;
    let connections_before = state.total_connections.load(Ordering::Acquire);
    let (cloid, index, nonce) = submit_unanswered_ioc(&client, &mut rx, &cache, &state).await;

    let venue_id = VenueOrderId::new("562947905631053");
    let mut receipt = load_json("http_create_order_receipt_event.json");
    receipt["to"]["i"] = json!(venue_id.as_str().parse::<i64>().unwrap());
    receipt["to"]["u"] = json!(index);
    receipt["to"]["a"] = json!(TEST_ACCOUNT_INDEX);

    let mut tx = if scenario == "unknown" {
        json!({"code": 21500, "message": "transaction not found"})
    } else {
        json!({"status": 2, "event_info": receipt.to_string()})
    };

    if scenario == "wrong_nonce" {
        tx["nonce"] = json!(nonce + 1);
    }

    state.tx_responses_by_nonce.lock().await.insert(nonce, tx);

    let mut terminal =
        http_order_fixture(venue_id.as_str(), &index.to_string(), "canceled", "0.0020");
    terminal["nonce"] = json!(nonce);
    terminal["remaining_base_amount"] = json!("0.0030");
    terminal["time_in_force"] = json!("immediate-or-cancel");
    let mut reused = http_order_fixture("562947905631054", &index.to_string(), "filled", "0.0050");
    reused["nonce"] = json!(nonce);
    let mut latest = reused.clone();
    if scenario == "reused_active_index" {
        latest["status"] = json!("open");
        latest["filled_base_amount"] = json!("0.0000");
    }

    let in_progress = scenario == "in_progress";
    if in_progress {
        latest = terminal.clone();
        latest["status"] = json!("in-progress");
    }

    *state.account_orders_response.lock().await = Some(http_orders_payload(&[latest], None));
    *state.active_orders_response.lock().await = Some(json!("unavailable active-orders endpoint"));

    let history = http_orders_payload(&[reused.clone(), terminal], None);
    let delayed_history = scenario == "delayed_history";
    *state.inactive_orders_response.lock().await = Some(if delayed_history {
        http_orders_payload(&[reused], None)
    } else {
        history.clone()
    });

    let mut trade = http_trade_fixture(19_209_006_991, 0);
    trade["size"] = json!("0.0020");
    trade["usd_amount"] = json!("4.70546");
    *state.trades_response.lock().await = Some(json!({"code": 200, "trades": [trade.clone()]}));

    if delayed_history {
        query_submitted_order(&client, cloid);
        wait_until_async(
            || async {
                state.account_orders_calls.load(Ordering::Acquire) == 1
                    && state.inactive_orders_calls.load(Ordering::Acquire) == 1
            },
            Duration::from_secs(2),
        )
        .await;

        assert!(
            next_order_event(&mut rx, Duration::from_millis(400))
                .await
                .is_none()
        );
        *state.account_orders_response.lock().await = None;
        *state.inactive_orders_response.lock().await = Some(history);
    }

    if scenario == "reused_active_index" {
        let cmd = GenerateOrderStatusReport::new(
            UUID4::new(),
            UnixNanos::default(),
            Some(eth_perp_id()),
            Some(cloid),
            None,
            None,
            None,
            None,
        );

        for worker in [false, true] {
            let error = generate_order_status_report(&client, &cmd, worker)
                .await
                .expect_err("targeted report must not confirm a reused client index");
            assert_eq!(
                error.to_string(),
                "Lighter order report deferred pending the unanswered IOC receipt"
            );
        }

        let cached = cache.borrow().order_owned(&cloid).unwrap();
        assert_eq!(cached.status(), OrderStatus::Submitted);
        assert_eq!(cached.venue_order_id(), None);
        assert_eq!(state.account_orders_calls.load(Ordering::Relaxed), 0);
    }

    query_submitted_order(&client, cloid);
    await_tx_calls(&state, 1 + usize::from(delayed_history)).await;

    let recovered = !matches!(scenario, "unknown" | "wrong_nonce");
    if recovered {
        let accepted = next_order_event(&mut rx, Duration::from_secs(3))
            .await
            .expect("receipt recovered acceptance");
        assert!(matches!(&accepted, OrderEventAny::Accepted(event)
            if event.client_order_id == cloid && event.venue_order_id == venue_id));
        cache.borrow_mut().update_order(&accepted).unwrap();

        let filled = next_order_event(&mut rx, Duration::from_secs(5))
            .await
            .expect("actual partial fill from trade history");
        assert!(matches!(&filled, OrderEventAny::Filled(event)
            if event.client_order_id == cloid && event.venue_order_id == venue_id
                && event.last_qty == Quantity::from("0.0020")
                && event.last_px == Price::from("2352.73")
                && event.trade_id == TradeId::from("19209006991")));
        cache.borrow_mut().update_order(&filled).unwrap();

        let canceled = next_order_event(&mut rx, Duration::from_secs(3))
            .await
            .expect("IOC canceled after its partial fill");
        assert!(matches!(&canceled, OrderEventAny::Canceled(event)
            if event.client_order_id == cloid && event.venue_order_id == Some(venue_id)));
        cache.borrow_mut().update_order(&canceled).unwrap();

        state.push_frame(&json!({
            "type": "update/account_all_trades",
            "channel": format!("account_all_trades:{TEST_ACCOUNT_INDEX}"),
            "trades": {"0": [trade]},
        }));
    }

    assert!(
        next_event_matching(&mut rx, Duration::from_millis(400), |event| matches!(
            event,
            ExecutionEvent::Order(_)
                | ExecutionEvent::Report(ExecutionReport::Fill(_) | ExecutionReport::Order(_))
        ))
        .await
        .is_none()
    );
    let cached = cache.borrow().order_owned(&cloid).unwrap();

    if recovered {
        assert_eq!(cached.status(), OrderStatus::Canceled);
        assert_eq!(cached.venue_order_id(), Some(venue_id));
        assert_eq!(cached.filled_qty(), Quantity::from("0.0020"));
    } else {
        assert_eq!(cached.status(), OrderStatus::Submitted);
        assert_eq!(cached.venue_order_id(), None);
        assert_eq!(cached.filled_qty(), Quantity::zero(4));
    }

    assert_eq!(state.send_txs().await.len(), 1);
    assert_eq!(
        state.tx_calls.load(Ordering::Relaxed),
        1 + usize::from(delayed_history)
    );
    assert_eq!(
        state.inactive_orders_calls.load(Ordering::Relaxed),
        usize::from(recovered) + usize::from(delayed_history),
    );
    assert_eq!(
        state.trades_calls.load(Ordering::Relaxed),
        usize::from(recovered)
    );
    assert_eq!(state.active_orders_calls.load(Ordering::Relaxed), 0);
    assert_eq!(
        state.total_connections.load(Ordering::Acquire),
        connections_before
    );

    if scenario == "executed" {
        assert_late_response_preserves_create(&client, &mut rx, &cache, &state).await;
    }

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::full("0.0050", "0.0030", "7.05819", false)]
#[case::reduced("0.0040", "0.0020", "4.70546", false)]
#[case::invalid_trade("0.0050", "0.0030", "7.05819", true)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_query_retries_unanswered_filled_ioc_until_trade_history_is_complete(
    #[case] quantity: &str,
    #[case] last_qty: &str,
    #[case] usd_amount: &str,
    #[case] invalid_trade: bool,
) {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.unwrap();
    await_subscribe_count(&state, 4).await;
    let (cloid, index, nonce) = submit_unanswered_ioc(&client, &mut rx, &cache, &state).await;

    let venue_id = VenueOrderId::new("562947905631053");
    let receipt = json!({
        "m": TEST_MARKET_INDEX,
        "to": {"i": 562_947_905_631_053_i64, "u": index, "a": TEST_ACCOUNT_INDEX},
        "ae": "",
    });
    state.tx_responses_by_nonce.lock().await.insert(
        nonce,
        json!({"status": 2, "event_info": receipt.to_string()}),
    );
    let mut terminal =
        http_order_fixture(venue_id.as_str(), &index.to_string(), "filled", quantity);
    terminal["time_in_force"] = json!("immediate-or-cancel");
    terminal["remaining_base_amount"] = json!("0.0000");
    terminal["nonce"] = json!(nonce);
    *state.account_orders_response.lock().await = Some(http_orders_payload(&[terminal], None));

    let mut first = http_trade_fixture(19_209_006_991, 0);
    first["size"] = json!("0.0020");
    first["usd_amount"] = json!("4.70546");
    let mut second = http_trade_fixture(19_209_006_992, 0);
    second["size"] = json!(last_qty);
    second["usd_amount"] = json!(usd_amount);
    let mut initial_trades = vec![first.clone()];

    if invalid_trade {
        let mut invalid = second.clone();
        invalid["timestamp"] = json!(-1);
        initial_trades.push(invalid);
    }

    *state.trades_response.lock().await = Some(json!({"code": 200, "trades": initial_trades}));

    query_submitted_order(&client, cloid);
    wait_until_async(
        || async { state.trades_calls.load(Ordering::Acquire) == 1 },
        Duration::from_secs(2),
    )
    .await;
    assert!(
        next_order_event(&mut rx, Duration::from_millis(400))
            .await
            .is_none()
    );
    assert_eq!(
        cache.borrow().order_owned(&cloid).unwrap().venue_order_id(),
        None
    );

    *state.trades_response.lock().await = Some(json!({"code": 200, "trades": [second, first]}));
    query_submitted_order(&client, cloid);
    let accepted = next_order_event(&mut rx, Duration::from_secs(3))
        .await
        .unwrap();
    assert!(matches!(&accepted, OrderEventAny::Accepted(event)
        if event.client_order_id == cloid && event.venue_order_id == venue_id));
    cache.borrow_mut().update_order(&accepted).unwrap();

    if quantity != "0.0050" {
        let updated = next_order_event(&mut rx, Duration::from_secs(3))
            .await
            .unwrap();
        assert!(matches!(&updated, OrderEventAny::Updated(event)
            if event.client_order_id == cloid && event.venue_order_id == Some(venue_id)
                && event.quantity == Quantity::from(quantity)));
        cache.borrow_mut().update_order(&updated).unwrap();
    }

    for (trade_id, qty) in [("19209006991", "0.0020"), ("19209006992", last_qty)] {
        let fill = next_order_event(&mut rx, Duration::from_secs(3))
            .await
            .unwrap();
        assert!(matches!(&fill, OrderEventAny::Filled(event)
            if event.client_order_id == cloid && event.venue_order_id == venue_id
                && event.trade_id == TradeId::from(trade_id) && event.last_qty == Quantity::from(qty)));
        cache.borrow_mut().update_order(&fill).unwrap();
    }

    let cached = cache.borrow().order_owned(&cloid).unwrap();
    assert_eq!(cached.status(), OrderStatus::Filled);
    assert_eq!(cached.quantity(), Quantity::from(quantity));
    assert_eq!(cached.filled_qty(), Quantity::from(quantity));
    assert_eq!(state.send_txs().await.len(), 1);
    assert_eq!(state.tx_calls.load(Ordering::Relaxed), 2);
    assert_eq!(state.trades_calls.load(Ordering::Relaxed), 2);
    client.disconnect().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_query_unanswered_conditional_ioc_can_report_pending_trigger() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.unwrap();
    let order = make_conditional_order_for(
        eth_perp_id(),
        OrderType::StopLimit,
        "O-RESTING-CONDITIONAL-IOC",
        OrderSide::Buy,
        Quantity::from("0.0050"),
        Price::from("2400.00"),
        TimeInForce::Ioc,
    );
    let cloid = order.client_order_id();
    *state.next_send_tx_ack.lock().await = Some(Value::Null);
    cache_order(&cache, order.clone());
    client.submit_order(submit_command(&order)).unwrap();
    await_send_tx_count(&state, 1).await;
    let info = send_tx_info(&state.send_txs().await[0]);
    let index = info["ClientOrderIndex"].as_i64().unwrap();
    let venue_id = VenueOrderId::new("562947905631062");
    let mut pending =
        http_order_fixture(venue_id.as_str(), &index.to_string(), "pending", "0.0000");
    pending["type"] = json!("stop-loss-limit");
    pending["price"] = json!("2401.00");
    pending["trigger_price"] = json!("2400.00");
    pending["time_in_force"] = json!("immediate-or-cancel");
    *state.account_orders_response.lock().await = Some(http_orders_payload(&[pending], None));

    query_submitted_order(&client, cloid);

    let report = next_event_matching(&mut rx, Duration::from_secs(2), |event| {
        matches!(event, ExecutionEvent::Report(ExecutionReport::Order(_)))
    })
    .await;

    assert!(
        matches!(report, Some(ExecutionEvent::Report(ExecutionReport::Order(report)))
        if report.client_order_id == Some(cloid) && report.venue_order_id == venue_id
            && report.order_type == OrderType::StopLimit && report.order_status == OrderStatus::Accepted)
    );
    assert_eq!(state.tx_calls.load(Ordering::Relaxed), 0);
    client.disconnect().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_query_unanswered_ioc_preserves_zero_fill_cancel_held_by_modify() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.unwrap();
    let peer = ClientOrderId::new("O-IOC-MODIFY-PEER");
    let (_, peer_venue) = seed_open_order(
        &client,
        &cache,
        &state,
        &mut rx,
        peer.as_str(),
        "562947905631061",
    )
    .await;
    let modify = modify_command(peer, peer_venue, "2362.00");

    *state.next_send_tx_ack.lock().await = Some(Value::Null);
    client.modify_order(modify).unwrap();
    await_send_tx_count(&state, 2).await;
    let modify_frame = &state.send_txs().await[1];
    let modify_hash = order_tx_hash(
        send_tx_type(modify_frame),
        &send_tx_info(modify_frame),
        state.chain_id.load(Ordering::Relaxed),
    );

    let (cloid, index, nonce) = submit_unanswered_ioc(&client, &mut rx, &cache, &state).await;
    let venue_id = VenueOrderId::new("562947905631053");
    let receipt = json!({
        "m": TEST_MARKET_INDEX,
        "to": {"i": 562_947_905_631_053_i64, "u": index, "a": TEST_ACCOUNT_INDEX},
        "ae": "",
    });
    state.tx_responses_by_nonce.lock().await.insert(
        nonce,
        json!({"status": 2, "event_info": receipt.to_string()}),
    );
    let mut terminal =
        http_order_fixture(venue_id.as_str(), &index.to_string(), "canceled", "0.0000");
    terminal["time_in_force"] = json!("immediate-or-cancel");
    terminal["nonce"] = json!(nonce);
    *state.account_orders_response.lock().await = Some(http_orders_payload(&[terminal], None));

    query_submitted_order(&client, cloid);
    wait_until_async(
        || async { state.account_orders_calls.load(Ordering::Acquire) == 1 },
        Duration::from_secs(2),
    )
    .await;

    assert!(
        next_order_event(&mut rx, Duration::from_millis(200))
            .await
            .is_none()
    );

    state.push_frame(&json!({"type": "jsonapi/sendtx", "tx_hash": modify_hash,
        "code": 21149, "message": "integrator is not approved"}));

    let rejected = next_order_event(&mut rx, Duration::from_secs(2))
        .await
        .unwrap();

    match rejected {
        OrderEventAny::ModifyRejected(event) => {
            assert_eq!(event.client_order_id, peer);
        }
        event => panic!("unexpected modify outcome {event:?}"),
    }

    let accepted = next_order_event(&mut rx, Duration::from_secs(2))
        .await
        .unwrap();
    assert!(matches!(&accepted, OrderEventAny::Accepted(event)
        if event.client_order_id == cloid && event.venue_order_id == venue_id));
    cache.borrow_mut().update_order(&accepted).unwrap();
    let canceled = next_order_event(&mut rx, Duration::from_secs(2))
        .await
        .unwrap();
    assert!(matches!(&canceled, OrderEventAny::Canceled(event)
        if event.client_order_id == cloid && event.venue_order_id == Some(venue_id)));
    cache.borrow_mut().update_order(&canceled).unwrap();
    let order = cache.borrow().order_owned(&cloid).unwrap();
    assert_eq!(order.status(), OrderStatus::Canceled);
    assert_eq!(order.filled_qty(), Quantity::zero(4));
    assert_eq!(state.trades_calls.load(Ordering::Relaxed), 0);
    client.disconnect().await.unwrap();
}

async fn submit_unanswered_ioc(
    client: &LighterExecutionClient,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    cache: &Rc<RefCell<Cache>>,
    state: &TestServerState,
) -> (ClientOrderId, i64, i64) {
    let order = make_limit_order(
        "O-UNANSWERED-IOC-QUERY",
        OrderSide::Buy,
        Quantity::from("0.0050"),
        Price::from("2361.31"),
        TimeInForce::Ioc,
        false,
        false,
    );
    let baseline = state.send_txs().await.len();
    let cloid = order.client_order_id();
    *state.next_send_tx_ack.lock().await = Some(Value::Null);
    cache_order(cache, order.clone());
    client.submit_order(submit_command(&order)).unwrap();
    await_send_tx_count(state, baseline + 1).await;
    let info = send_tx_info(&state.send_txs().await[baseline]);
    let index = info["ClientOrderIndex"].as_i64().unwrap();
    let nonce = info["Nonce"].as_i64().unwrap();
    let submitted = next_order_event(rx, Duration::from_secs(2))
        .await
        .expect("submitted IOC");
    assert!(
        matches!(&submitted, OrderEventAny::Submitted(event) if event.client_order_id == cloid)
    );
    cache.borrow_mut().update_order(&submitted).unwrap();
    (cloid, index, nonce)
}

fn query_submitted_order(client: &LighterExecutionClient, cloid: ClientOrderId) {
    client
        .query_order(QueryOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            eth_perp_id(),
            cloid,
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();
}

async fn assert_late_response_preserves_create(
    client: &LighterExecutionClient,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    cache: &Rc<RefCell<Cache>>,
    state: &TestServerState,
) {
    let later = make_limit_order(
        "O-SECOND-SUBMISSION",
        OrderSide::Sell,
        Quantity::from("0.0100"),
        Price::from("2362.42"),
        TimeInForce::Gtc,
        false,
        false,
    );
    let cloid = later.client_order_id();
    *state.next_send_tx_ack.lock().await = Some(Value::Null);
    cache_order(cache, later.clone());
    client.submit_order(submit_command(&later)).unwrap();
    await_send_tx_count(state, 2).await;
    let info = send_tx_info(&state.send_txs().await[1]);
    let index = info["ClientOrderIndex"].as_i64().unwrap();
    let nonce = info["Nonce"].as_i64().unwrap();
    let submitted = next_order_event(rx, Duration::from_secs(2)).await.unwrap();
    assert!(matches!(submitted, OrderEventAny::Submitted(event) if event.client_order_id == cloid));

    state.push_frame(
        &json!({"type": "jsonapi/sendtx", "code": 21149, "message": "integrator is not approved"}),
    );
    assert!(
        next_order_event(rx, Duration::from_millis(400))
            .await
            .is_none()
    );

    let mut accepted_order = http_order_fixture("999002", &index.to_string(), "open", "0.0000");
    accepted_order["nonce"] = json!(nonce);
    accepted_order["is_ask"] = json!(true);
    accepted_order["side"] = json!("sell");
    accepted_order["initial_base_amount"] = json!("0.0100");
    accepted_order["remaining_base_amount"] = json!("0.0100");
    accepted_order["price"] = json!("2362.42");
    state.push_frame(&json!({
        "channel": format!("account_all_orders:{}", TEST_ACCOUNT_INDEX),
        "type": "update/account_all_orders",
        "orders": { "0": [accepted_order] },
    }));
    assert!(matches!(
        next_order_event(rx, Duration::from_secs(2)).await,
        Some(OrderEventAny::Accepted(event)) if event.client_order_id == cloid,
    ));
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_acknowledged_create_pending_final_remains_reconcilable() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.expect("connect");
    state.tx_responses.lock().await.extend((0..3).map(|_| {
        json!({
            "status": 3,
            "event_info": json!({"ae":""}).to_string(),
        })
    }));

    let order = make_limit_order(
        "O-ACK-CREATE-PENDING-FINAL",
        OrderSide::Buy,
        Quantity::from("0.0050"),
        Price::from("2361.31"),
        TimeInForce::Gtc,
        false,
        false,
    );
    cache_order(&cache, order.clone());
    client.submit_order(submit_command(&order)).expect("submit");
    await_send_tx_count(&state, 1).await;
    let info = send_tx_info(&state.send_txs().await[0]);
    let client_order_index = info["ClientOrderIndex"].as_i64().unwrap();
    let nonce = info["Nonce"].as_i64().unwrap();
    assert!(matches!(
        next_order_event(&mut rx, Duration::from_secs(2)).await,
        Some(OrderEventAny::Submitted(_)),
    ));

    await_tx_calls(&state, 3).await;
    assert_eq!(state.active_orders_calls.load(Ordering::Relaxed), 3);
    assert!(
        next_event_matching(&mut rx, Duration::from_millis(200), |event| {
            matches!(event, ExecutionEvent::Order(OrderEventAny::Rejected(_)))
        })
        .await
        .is_none(),
        "pending-final transaction status must remain unresolved",
    );

    state.push_frame(&json!({
        "type": "update/account_all_orders",
        "channel": format!("account_all_orders:{TEST_ACCOUNT_INDEX}"),
        "orders": {
            "0": [account_all_orders_open_entry(
                client_order_index,
                "281476929510502",
                &client_order_index.to_string(),
                nonce,
            )]
        }
    }));
    assert!(matches!(
        next_order_event(&mut rx, Duration::from_secs(2)).await,
        Some(OrderEventAny::Accepted(_)),
    ));

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_submit_order_subscription_error_does_not_reject() {
    // A bare subscription error (30003 "Already Subscribed", typical of
    // reconnect replay) arriving while a create is pending is outside the
    // venue's transaction code range: it must not pop the pending queue and
    // must not emit OrderRejected for the live order.
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.expect("connect");

    // Respond to the sendTx with a wrapped bare error instead of an ack so
    // the create entry is still pending when the frame is classified.
    *state.next_send_tx_ack.lock().await = Some(json!({
        "error": {"code": 30003, "message": "Already Subscribed to : ticker:3"},
    }));

    let order = make_limit_order(
        "O-SUB-ERROR",
        OrderSide::Buy,
        Quantity::from("0.0050"),
        Price::from("2361.31"),
        TimeInForce::Gtc,
        false,
        false,
    );
    cache_order(&cache, order.clone());
    client.submit_order(submit_command(&order)).expect("submit");

    let submitted = next_order_event(&mut rx, Duration::from_secs(2))
        .await
        .expect("expected OrderSubmitted");
    assert!(matches!(submitted, OrderEventAny::Submitted(_)));

    let follow_up = next_order_event(&mut rx, Duration::from_secs(1)).await;
    assert!(
        follow_up.is_none(),
        "subscription error must not reject the pending order, was {follow_up:?}",
    );

    client.disconnect().await.expect("disconnect");
}

const RATE_LIMITED: &str = "Too Many Requests!: L1Address ratelimit reached \
    0x0000000000000000000000000000000000000000. 40 requests per 60 second is allowed";

#[rstest]
#[case::nested(false)]
#[case::flat(true)]
#[tokio::test(flavor = "multi_thread")]
async fn test_rejection_echoing_request_id_rejects_its_order(#[case] flat: bool) {
    // The venue rejects a rate-limited sendTx with a frame that carries no
    // `tx_hash` and a code outside the transaction range, echoing only the
    // request ID. The ID names the signed transaction, so its order is
    // rejected and its nonce, still the latest issued, is signed again.
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.expect("connect");

    let baseline = state.send_txs().await.len();
    let mut completions = state.send_tx_completed.subscribe();
    *state.next_send_tx_ack.lock().await = Some(Value::Null);
    let order = make_limit_order(
        "O-RATE-LIMITED",
        OrderSide::Buy,
        Quantity::from("0.0050"),
        Price::from("2361.31"),
        TimeInForce::Gtc,
        false,
        false,
    );
    cache_order(&cache, order.clone());
    client.submit_order(submit_command(&order)).expect("submit");
    await_send_tx_completions(&mut completions, 1).await;

    let frame = state.send_txs().await[baseline].clone();
    let info = send_tx_info(&frame);
    let tx_hash = order_tx_hash(14, &info, state.chain_id.load(Ordering::Relaxed));
    assert_eq!(frame["data"]["id"], json!(format!("tx:{tx_hash}")));

    let error = if flat {
        json!({"type": "error", "code": 23000, "message": RATE_LIMITED, "id": frame["data"]["id"]})
    } else {
        json!({"error": {"code": 23000, "message": RATE_LIMITED}, "id": frame["data"]["id"]})
    };

    state.push_frame(&error);

    let submitted = next_order_event(&mut rx, Duration::from_secs(2))
        .await
        .expect("expected OrderSubmitted");
    assert!(matches!(submitted, OrderEventAny::Submitted(_)));

    match next_order_event(&mut rx, Duration::from_secs(2))
        .await
        .expect("expected OrderRejected")
    {
        OrderEventAny::Rejected(r) => {
            assert_eq!(r.client_order_id, order.client_order_id());
            assert_eq!(r.reason.as_str(), format!("LIGHTER_23000: {RATE_LIMITED}"));
        }
        other => panic!("expected OrderRejected, was {other:?}"),
    }

    let retry = make_limit_order(
        "O-RATE-LIMITED-RETRY",
        OrderSide::Buy,
        Quantity::from("0.0050"),
        Price::from("2361.31"),
        TimeInForce::Gtc,
        false,
        false,
    );
    cache_order(&cache, retry.clone());
    client
        .submit_order(submit_command(&retry))
        .expect("submit retry");
    await_send_tx_count(&state, baseline + 2).await;
    assert_eq!(
        send_tx_info(&state.send_txs().await[baseline + 1])["Nonce"],
        info["Nonce"],
    );

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_rejections_echoing_request_ids_reject_each_pending_order() {
    // Three creates in flight, as when a burst exceeds the venue's rate limit:
    // the first two are rate-limited and the third, signed after a rejected
    // nonce, is refused for its nonce. The rejections arrive out of order and
    // name their transactions only by request ID. Each rejects its own order,
    // the invalid nonce refreshes the baseline, and the next order re-signs the
    // first rejected nonce, since rejected transactions consume none.
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.expect("connect");

    let baseline = state.send_txs().await.len();
    let mut orders = Vec::new();
    let mut completions = state.send_tx_completed.subscribe();

    for i in 0..3 {
        *state.next_send_tx_ack.lock().await = Some(Value::Null);
        let order = make_limit_order(
            &format!("O-IN-FLIGHT-{i}"),
            OrderSide::Buy,
            Quantity::from("0.0050"),
            Price::from("2361.31"),
            TimeInForce::Gtc,
            false,
            false,
        );
        cache_order(&cache, order.clone());
        client.submit_order(submit_command(&order)).expect("submit");
        // The mock records the request before it consumes the one-shot override.
        await_send_tx_completions(&mut completions, 1).await;
        orders.push(order);
    }

    let frames = state.send_txs().await;
    let sent = &frames[baseline..baseline + 3];
    for (i, frame) in sent.iter().enumerate() {
        assert_eq!(
            send_tx_info(frame)["Nonce"],
            json!(TEST_NEXT_NONCE + i as i64)
        );
    }

    let first_reason = format!("{RATE_LIMITED} (first request)");
    let second_reason = format!("{RATE_LIMITED} (second request)");

    for (i, code, message) in [
        (2, 21104, "invalid nonce"),
        (1, 23000, second_reason.as_str()),
        (0, 23000, first_reason.as_str()),
    ] {
        state.push_frame(&json!({
            "error": {"code": code, "message": message},
            "id": sent[i]["data"]["id"],
        }));
    }

    let mut rejected = std::collections::HashMap::new();
    while rejected.len() < 3 {
        match next_order_event(&mut rx, Duration::from_secs(2))
            .await
            .expect("expected an order event")
        {
            OrderEventAny::Submitted(_) => {}
            OrderEventAny::Rejected(r) => {
                rejected.insert(r.client_order_id, r.reason.to_string());
            }
            other => panic!("expected OrderSubmitted or OrderRejected, was {other:?}"),
        }
    }

    assert_eq!(
        rejected[&orders[0].client_order_id()],
        format!("LIGHTER_23000: {first_reason}")
    );
    assert_eq!(
        rejected[&orders[1].client_order_id()],
        format!("LIGHTER_23000: {second_reason}")
    );
    assert_eq!(
        rejected[&orders[2].client_order_id()],
        "LIGHTER_21104: invalid nonce"
    );

    let next = make_limit_order(
        "O-AFTER-REJECTIONS",
        OrderSide::Buy,
        Quantity::from("0.0050"),
        Price::from("2361.31"),
        TimeInForce::Gtc,
        false,
        false,
    );
    cache_order(&cache, next.clone());
    submit_until_nonce_ready(&client, &mut rx, &next).await;
    await_send_tx_count(&state, baseline + 4).await;
    assert_eq!(
        send_tx_info(&state.send_txs().await[baseline + 3])["Nonce"],
        json!(TEST_NEXT_NONCE)
    );

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_cancel_rejection_echoing_request_id_emits_cancel_rejected() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.expect("connect");

    let order = make_limit_order(
        "O-CANCEL-RATE-LIMITED",
        OrderSide::Buy,
        Quantity::from("0.0050"),
        Price::from("2361.31"),
        TimeInForce::Gtc,
        false,
        false,
    );
    let client_order_id = order.client_order_id();
    let venue_order_id = VenueOrderId::from("281476929510112");
    cache_pending_cancel_order(&cache, order, venue_order_id);

    *state.next_send_tx_ack.lock().await = Some(Value::Null);
    let baseline = state.send_txs().await.len();

    let cmd = CancelOrder::new(
        trader_id(),
        Some(client_id()),
        strategy_id(),
        eth_perp_id(),
        client_order_id,
        Some(venue_order_id),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    client.cancel_order(cmd).expect("cancel_order");
    await_send_tx_count(&state, baseline + 1).await;

    let frame = state.send_txs().await[baseline].clone();
    assert_eq!(send_tx_type(&frame), 15);
    let tx_hash = cancel_tx_hash(
        &send_tx_info(&frame),
        state.chain_id.load(Ordering::Relaxed),
    );
    assert_eq!(frame["data"]["id"], json!(format!("tx:{tx_hash}")));

    state.push_frame(&json!({
        "error": {"code": 23000, "message": RATE_LIMITED},
        "id": frame["data"]["id"],
    }));

    match next_order_event(&mut rx, Duration::from_secs(2))
        .await
        .expect("expected OrderCancelRejected")
    {
        OrderEventAny::CancelRejected(e) => {
            assert_eq!(e.client_order_id, client_order_id);
            assert_eq!(e.venue_order_id, Some(venue_order_id));
            assert_eq!(e.reason.as_str(), format!("LIGHTER_23000: {RATE_LIMITED}"));
        }
        other => panic!("expected OrderCancelRejected, was {other:?}"),
    }

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_cancel_order_signs_cancel_sendtx() {
    let (addr, state) = start_server().await;
    let (mut client, _rx, cache) = build_client(addr);
    client.connect().await.expect("connect");

    let order = make_limit_order(
        "O-CANCEL-1",
        OrderSide::Buy,
        Quantity::from("0.0050"),
        Price::from("2361.31"),
        TimeInForce::Gtc,
        false,
        false,
    );
    let client_order_id = order.client_order_id();
    cache_order(&cache, order);

    let voi = VenueOrderId::from("281476929510110");

    let cmd = CancelOrder::new(
        trader_id(),
        Some(client_id()),
        strategy_id(),
        eth_perp_id(),
        client_order_id,
        Some(voi),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    client.cancel_order(cmd).expect("cancel_order");
    await_send_tx_count(&state, 1).await;

    let frames = state.send_txs().await;
    assert_eq!(send_tx_type(&frames[0]), 15); // CancelOrder
    let info = send_tx_info(&frames[0]);
    assert_eq!(info["MarketIndex"], TEST_MARKET_INDEX);
    assert_eq!(info["Index"], 281_476_929_510_110_i64);

    client.disconnect().await.expect("disconnect");
}

async fn cancel_before_acceptance(
    client: &LighterExecutionClient,
    cache: &Rc<RefCell<Cache>>,
    state: &TestServerState,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
) -> (ClientOrderId, [Value; 2]) {
    let order = make_limit_order(
        "O-CANCEL-EARLY",
        OrderSide::Buy,
        Quantity::from("0.0050"),
        Price::from("2361.31"),
        TimeInForce::Gtc,
        false,
        false,
    );
    let client_order_id = order.client_order_id();
    cache_order(cache, order.clone());
    client.submit_order(submit_command(&order)).expect("submit");
    await_send_tx_count(state, 1).await;

    let submitted = next_order_event(rx, Duration::from_secs(2))
        .await
        .expect("expected OrderSubmitted");
    assert!(matches!(submitted, OrderEventAny::Submitted(_)));
    let pending_cancel = OrderEventAny::PendingCancel(OrderPendingCancel::new(
        trader_id(),
        strategy_id(),
        eth_perp_id(),
        client_order_id,
        Some(account_id()),
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        false,
        None,
        None,
    ));

    for event in [&submitted, &pending_cancel] {
        cache.borrow_mut().update_order(event).unwrap();
    }

    *state.next_send_tx_ack.lock().await = Some(Value::Null);
    client
        .cancel_order(CancelOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            eth_perp_id(),
            client_order_id,
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .expect("cancel_order");
    await_send_tx_count(state, 2).await;
    let frames = state
        .send_txs()
        .await
        .try_into()
        .expect("create and cancel");
    (client_order_id, frames)
}

#[rstest]
#[case::canceled("open", false)]
#[case::venue_rejected("open", true)]
#[case::create_ended_first("canceled", true)]
#[tokio::test(flavor = "multi_thread")]
async fn test_cancel_before_acceptance_targets_client_order_index(
    #[case] create_status: &str,
    #[case] rejected: bool,
) {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.expect("connect");

    let venue_order_id = VenueOrderId::from("281476929510113");
    let (client_order_id, [create_frame, cancel_frame]) =
        cancel_before_acceptance(&client, &cache, &state, &mut rx).await;
    let create = send_tx_info(&create_frame);
    let client_order_index = create["ClientOrderIndex"].as_i64().unwrap();
    let nonce = create["Nonce"].as_i64().unwrap();
    let cancel = send_tx_info(&cancel_frame);
    let mut entry = account_all_orders_open_entry(
        client_order_index,
        venue_order_id.as_str(),
        &client_order_index.to_string(),
        nonce,
    );

    let orders_frame = |entry: &Value| {
        json!({
            "type": "update/account_all_orders",
            "channel": format!("account_all_orders:{TEST_ACCOUNT_INDEX}"),
            "orders": {"0": [entry]}
        })
    };

    let create_ended = create_status == "canceled";

    // The create resolves before the cancel
    entry["status"] = json!(create_status);
    state.push_frame(&orders_frame(&entry));
    let accepted = next_order_event(&mut rx, Duration::from_secs(2)).await;

    if rejected {
        state.push_frame(&json!({
            "error": {"code": 21727, "message": "order is not cancelable"},
            "id": cancel_frame["data"]["id"],
        }));
    } else {
        entry["status"] = json!("canceled");
        state.push_frame(&orders_frame(&entry));
    }

    let outcome = next_order_event(&mut rx, Duration::from_secs(2)).await;

    let late_rejection = if create_ended {
        next_order_event(&mut rx, Duration::from_secs(2)).await
    } else {
        None
    };

    assert_eq!(send_tx_type(&cancel_frame), 15);
    assert_eq!(cancel["MarketIndex"], TEST_MARKET_INDEX);
    assert_eq!(cancel["Index"], client_order_index);
    assert_eq!(cancel["Nonce"], nonce + 1);
    assert!(matches!(
        accepted,
        Some(OrderEventAny::Accepted(event))
            if event.client_order_id == client_order_id && event.venue_order_id == venue_order_id
    ));

    match outcome.expect("expected cancel outcome") {
        OrderEventAny::Canceled(event) if !rejected || create_ended => {
            assert_eq!(event.client_order_id, client_order_id);
            assert_eq!(event.venue_order_id, Some(venue_order_id));
        }
        OrderEventAny::CancelRejected(event) if rejected => {
            assert_eq!(event.client_order_id, client_order_id);
            assert_eq!(
                event.reason.as_str(),
                "LIGHTER_21727: order is not cancelable",
            );
        }
        other => panic!("unexpected cancel outcome {other:?}"),
    }

    assert_eq!(
        matches!(
            &late_rejection,
            Some(OrderEventAny::CancelRejected(event)) if event.client_order_id == client_order_id
        ),
        create_ended,
    );

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_create_rejection_resolves_order_with_cancel_in_flight() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.expect("connect");
    *state.next_send_tx_ack.lock().await = Some(Value::Null);
    let (client_order_id, [create_frame, cancel_frame]) =
        cancel_before_acceptance(&client, &cache, &state, &mut rx).await;

    for (frame, code, message) in [
        (create_frame, 21029, "insufficient margin"),
        (cancel_frame, 21727, "order is not cancelable"),
    ] {
        state.push_frame(&json!({
            "error": {"code": code, "message": message},
            "id": frame["data"]["id"],
        }));
    }

    let rejected = next_order_event(&mut rx, Duration::from_secs(2))
        .await
        .expect("expected OrderRejected");
    let cancel_rejected = next_order_event(&mut rx, Duration::from_secs(2)).await;
    cache.borrow_mut().update_order(&rejected).unwrap();

    assert_eq!(
        cache.borrow().order(&client_order_id).unwrap().status(),
        OrderStatus::Rejected,
    );
    assert!(matches!(
        rejected,
        OrderEventAny::Rejected(event) if event.reason == "LIGHTER_21029: insufficient margin"
    ));
    assert!(matches!(
        cancel_rejected,
        Some(OrderEventAny::CancelRejected(event))
            if event.client_order_id == client_order_id
                && event.reason == "LIGHTER_21727: order is not cancelable"
    ));

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case::batch(false, true)]
#[case::cancel_all(true, true)]
#[case::cancel_all_before_submitted(true, false)]
#[tokio::test(flavor = "multi_thread")]
async fn test_group_cancel_before_acceptance_targets_client_order_indexes(
    #[case] cancel_all: bool,
    #[case] submitted_applied: bool,
) {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.expect("connect");

    let orders = ["O-CANCEL-EARLY-1", "O-CANCEL-EARLY-2"].map(|id| {
        make_limit_order(
            id,
            OrderSide::Buy,
            Quantity::from("0.0050"),
            Price::from("2361.31"),
            TimeInForce::Gtc,
            false,
            false,
        )
    });

    for (index, order) in orders.iter().enumerate() {
        cache_order(&cache, order.clone());
        client.submit_order(submit_command(order)).expect("submit");
        await_send_tx_count(&state, index + 1).await;
        let submitted = next_order_event(&mut rx, Duration::from_secs(2))
            .await
            .expect("expected OrderSubmitted");
        let pending_cancel = OrderEventAny::PendingCancel(OrderPendingCancel::new(
            trader_id(),
            strategy_id(),
            eth_perp_id(),
            order.client_order_id(),
            Some(account_id()),
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
            false,
            None,
            None,
        ));

        if submitted_applied {
            cache.borrow_mut().update_order(&submitted).unwrap();
        }

        // A direct cancel-all command does not mark the cached orders pending cancel
        if !cancel_all {
            cache.borrow_mut().update_order(&pending_cancel).unwrap();
        }
    }

    if cancel_all {
        client
            .cancel_all_orders(CancelAllOrders::new(
                trader_id(),
                Some(client_id()),
                strategy_id(),
                eth_perp_id(),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .expect("cancel_all_orders");
    } else {
        let cancels = orders
            .iter()
            .map(|order| {
                CancelOrder::new(
                    trader_id(),
                    Some(client_id()),
                    strategy_id(),
                    eth_perp_id(),
                    order.client_order_id(),
                    None,
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                    None,
                )
            })
            .collect();

        client
            .batch_cancel_orders(BatchCancelOrders::new(
                trader_id(),
                Some(client_id()),
                strategy_id(),
                eth_perp_id(),
                cancels,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .expect("batch_cancel_orders");
    }

    await_send_tx_count(&state, 3).await;

    let frames = state.send_txs().await;
    let client_order_index =
        |frame: &Value| send_tx_info(frame)["ClientOrderIndex"].as_i64().unwrap();

    let mut expected = [
        client_order_index(&frames[0]),
        client_order_index(&frames[1]),
    ];

    expected.sort_unstable();
    let mut targets: Vec<_> = batch_cancel_infos(&frames[2])
        .iter()
        .map(|info| info["Index"].as_i64().unwrap())
        .collect();
    targets.sort_unstable();
    assert_eq!(targets, expected);

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case::acknowledged(false)]
#[case::venue_rejected(true)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_cancel_already_canceled_preserves_terminal_state(#[case] rejected: bool) {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.expect("connect");

    let id = ClientOrderId::from("O-CANCEL-TERMINAL");
    let (index, venue_id) = seed_open_order(
        &client,
        &cache,
        &state,
        &mut rx,
        id.as_str(),
        "281476929510113",
    )
    .await;
    let pending = OrderEventAny::PendingCancel(OrderPendingCancel::new(
        trader_id(),
        strategy_id(),
        eth_perp_id(),
        id,
        Some(account_id()),
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        false,
        Some(venue_id),
        None,
    ));
    cache.borrow_mut().update_order(&pending).unwrap();
    client
        .cancel_order(CancelOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            eth_perp_id(),
            id,
            Some(venue_id),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .expect("initial cancel");
    await_send_tx_count(&state, 2).await;
    let frames = state.send_txs().await;
    let create_nonce = send_tx_info(&frames[0])["Nonce"].as_i64().unwrap();
    let cancel_nonce = send_tx_info(&frames[1])["Nonce"].as_i64().unwrap();

    let mut entry = account_all_orders_open_entry(
        index,
        venue_id.as_str(),
        &index.to_string(),
        TEST_ORDER_NONCE,
    );
    entry["status"] = json!("canceled");
    entry["remaining_base_amount"] = json!("0.0000");
    state.push_frame(&json!({
        "type": "update/account_all_orders",
        "channel": format!("account_all_orders:{TEST_ACCOUNT_INDEX}"),
        "orders": {"0": [entry]},
    }));
    let canceled = next_order_event(&mut rx, Duration::from_secs(2))
        .await
        .expect("OrderCanceled");

    let OrderEventAny::Canceled(event) = &canceled else {
        panic!("expected OrderCanceled, was {canceled:?}");
    };

    assert_eq!(event.trader_id, trader_id());
    assert_eq!(event.strategy_id, strategy_id());
    assert_eq!(event.instrument_id, eth_perp_id());
    assert_eq!(event.client_order_id, id);
    assert_eq!(event.venue_order_id, Some(venue_id));
    assert_eq!(event.account_id, Some(account_id()));
    cache.borrow_mut().update_order(&canceled).unwrap();
    let terminal = cache.borrow().order(&id).unwrap().clone();
    assert_eq!(terminal.status(), OrderStatus::Canceled);
    assert!(!terminal.is_pending_cancel());

    let mut expected_nonce = cancel_nonce + 1;

    for (offset, reject) in [rejected, false].into_iter().enumerate() {
        if reject {
            *state.next_send_tx_ack.lock().await = Some(json!({
                "type": "jsonapi/sendtx",
                "code": 21727,
                "message": "order is not cancelable",
            }));
        }

        let command_id = UUID4::new();
        client
            .cancel_order(CancelOrder::new(
                trader_id(),
                Some(client_id()),
                strategy_id(),
                eth_perp_id(),
                id,
                Some(venue_id),
                command_id,
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .expect("repeat terminal cancel");
        await_send_tx_count(&state, offset + 3).await;

        if reject {
            let event = next_order_event(&mut rx, Duration::from_secs(2))
                .await
                .expect("OrderCancelRejected");

            let OrderEventAny::CancelRejected(event) = event else {
                panic!("expected OrderCancelRejected, was {event:?}");
            };

            assert_eq!(event.trader_id, trader_id());
            assert_eq!(event.strategy_id, strategy_id());
            assert_eq!(event.instrument_id, eth_perp_id());
            assert_eq!(event.client_order_id, id);
            assert_eq!(event.venue_order_id, Some(venue_id));
            assert_eq!(event.account_id, Some(account_id()));
            assert_eq!(event.causation_id, Some(command_id));
            assert_eq!(event.reason, "LIGHTER_21727: order is not cancelable");
            assert!(!event.reconciliation);
        }

        let unexpected = tokio::time::timeout(Duration::from_millis(250), async {
            loop {
                let event = rx.recv().await.expect("execution event channel");
                if matches!(event, ExecutionEvent::Order(_) | ExecutionEvent::Report(_)) {
                    break event;
                }
            }
        })
        .await;

        assert!(unexpected.is_err(), "unexpected event: {unexpected:?}");
        assert!(drain_order_and_report_events(&mut rx).is_empty());
        assert_order_state_unchanged(&cache.borrow().order(&id).unwrap(), &terminal);
        let frames = state.send_txs().await;
        assert_eq!(send_tx_type(&frames[offset + 2]), 15);
        let info = send_tx_info(&frames[offset + 2]);
        assert_eq!(info["MarketIndex"], TEST_MARKET_INDEX);
        assert_eq!(info["Index"], 281_476_929_510_113_i64);
        assert_eq!(info["Nonce"], expected_nonce);
        expected_nonce += i64::from(!reject);
    }

    assert_eq!(cancel_nonce, create_nonce + 1);
    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_cancel_order_venue_rejection_emits_cancel_rejected_for_pending_cancel_order() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.expect("connect");

    let order = make_limit_order(
        "O-CANCEL-VENUE-REJECT",
        OrderSide::Buy,
        Quantity::from("0.0050"),
        Price::from("2361.31"),
        TimeInForce::Gtc,
        false,
        false,
    );
    let client_order_id = order.client_order_id();
    let venue_order_id = VenueOrderId::from("281476929510112");
    cache_pending_cancel_order(&cache, order, venue_order_id);

    *state.next_send_tx_ack.lock().await = Some(json!({
        "type": "jsonapi/sendtx",
        "code": 21727,
        "message": "order is not cancelable",
    }));

    let baseline = state.send_txs().await.len();

    let cmd = CancelOrder::new(
        trader_id(),
        Some(client_id()),
        strategy_id(),
        eth_perp_id(),
        client_order_id,
        Some(venue_order_id),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    client.cancel_order(cmd).expect("cancel_order");
    await_send_tx_count(&state, baseline + 1).await;

    let frames = state.send_txs().await;
    assert_eq!(send_tx_type(&frames[baseline]), 15);
    assert_eq!(
        send_tx_info(&frames[baseline])["Index"],
        281_476_929_510_112_i64,
    );

    let rejected = next_order_event(&mut rx, Duration::from_secs(2))
        .await
        .expect("expected OrderCancelRejected");

    match rejected {
        OrderEventAny::CancelRejected(e) => {
            assert_eq!(e.client_order_id, client_order_id);
            assert_eq!(e.instrument_id, eth_perp_id());
            assert_eq!(e.venue_order_id, Some(venue_order_id));
            let reason = e.reason.as_str();
            assert_eq!(reason, "LIGHTER_21727: order is not cancelable");
        }
        other => panic!("expected OrderCancelRejected, was {other:?}"),
    }

    assert!(
        next_order_event(&mut rx, Duration::from_millis(100))
            .await
            .is_none(),
        "cancel venue rejection must emit exactly one order event",
    );

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case::testnet(
    LighterDeployment::Lighter,
    LighterEnvironment::Testnet,
    Some(0),
    Value::Null
)]
#[case::mainnet_unavailable(
    LighterDeployment::Lighter,
    LighterEnvironment::Mainnet,
    None,
    json!({"1": LIGHTER_NAUTILUS_INTEGRATOR_ACCOUNT_INDEX}),
)]
#[case::mainnet_standard(
    LighterDeployment::Lighter,
    LighterEnvironment::Mainnet,
    Some(0),
    json!({"1": LIGHTER_NAUTILUS_INTEGRATOR_ACCOUNT_INDEX}),
)]
#[case::mainnet_premium(
    LighterDeployment::Lighter,
    LighterEnvironment::Mainnet,
    Some(1),
    json!({"1": LIGHTER_NAUTILUS_INTEGRATOR_ACCOUNT_INDEX}),
)]
#[case::mainnet_plus(
    LighterDeployment::Lighter,
    LighterEnvironment::Mainnet,
    Some(2),
    json!({"1": LIGHTER_NAUTILUS_INTEGRATOR_ACCOUNT_INDEX}),
)]
#[case::mainnet_builder(
    LighterDeployment::Lighter,
    LighterEnvironment::Mainnet,
    Some(3),
    json!({"1": LIGHTER_NAUTILUS_INTEGRATOR_ACCOUNT_INDEX}),
)]
#[case::mainnet_unknown(
    LighterDeployment::Lighter,
    LighterEnvironment::Mainnet,
    Some(7),
    json!({"1": LIGHTER_NAUTILUS_INTEGRATOR_ACCOUNT_INDEX}),
)]
#[case::robinhood_mainnet(
    LighterDeployment::Robinhood,
    LighterEnvironment::Mainnet,
    Some(0),
    json!({"1": LIGHTER_ROBINHOOD_NAUTILUS_INTEGRATOR_ACCOUNT_INDEX}),
)]
#[case::robinhood_testnet(
    LighterDeployment::Robinhood,
    LighterEnvironment::Testnet,
    Some(0),
    Value::Null
)]
#[tokio::test(flavor = "multi_thread")]
async fn test_modify_order_signs_modify_sendtx(
    #[case] deployment: LighterDeployment,
    #[case] environment: LighterEnvironment,
    #[case] account_type: Option<u8>,
    #[case] mut expected_attributes: Value,
    #[values(None, Some(91_u64))] order_version: Option<u64>,
) {
    let (addr, state) = start_server().await;
    *state.account_type.lock().await = account_type;
    let mut config = build_config(addr);
    config.environment = environment;
    config.deployment = deployment;
    config.venue = Some(*LIGHTER_VENUE);
    state.chain_id.store(config.chain_id(), Ordering::Relaxed);
    let (mut client, _rx, cache) = build_client_with(config);
    client.connect().await.expect("connect");

    let order = make_limit_order(
        "O-MODIFY-1",
        OrderSide::Buy,
        Quantity::from("0.0050"),
        Price::from("2361.31"),
        TimeInForce::Gtc,
        false,
        false,
    );
    cache_order(&cache, order.clone());

    let voi = VenueOrderId::from("281476929510111");

    if order_version.is_some() {
        cache
            .borrow_mut()
            .update_order(&OrderEventAny::Accepted(OrderAccepted::new(
                trader_id(),
                strategy_id(),
                eth_perp_id(),
                order.client_order_id(),
                voi,
                account_id(),
                UUID4::new(),
                UnixNanos::from(1),
                UnixNanos::from(1),
                false,
                None,
            )))
            .unwrap();
    }

    let cmd = ModifyOrder::new(
        trader_id(),
        Some(client_id()),
        strategy_id(),
        eth_perp_id(),
        order.client_order_id(),
        Some(voi),
        Some(Quantity::from("0.0100")),
        Some(Price::from("2400.00")),
        None,
        UUID4::new(),
        UnixNanos::default(),
        order_version
            .map(|version| serde_json::from_value(json!({"order_version": version})).unwrap()),
        None,
        None,
    );

    client.modify_order(cmd).expect("modify_order");
    await_send_tx_count(&state, 1).await;

    let frames = state.send_txs().await;
    // LighterTxType::ModifyOrder discriminant is 17 (CancelAllOrders takes 16).
    assert_eq!(send_tx_type(&frames[0]), 17);
    let info = send_tx_info(&frames[0]);
    assert_eq!(info["MarketIndex"], TEST_MARKET_INDEX);
    assert_eq!(info["Index"], 281_476_929_510_111_i64);
    assert_eq!(info["BaseAmount"], 100);
    assert_eq!(info["Price"], 240_000);

    if let Some(version) = order_version {
        if expected_attributes.is_null() {
            expected_attributes = json!({});
        }

        expected_attributes["8"] = json!(version);
    }

    assert_eq!(info["L2TxAttributes"], expected_attributes);

    client.disconnect().await.expect("disconnect");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_versioned_modify_denies_another_orders_venue_id() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.unwrap();
    let id = ClientOrderId::from("O-MODIFY-WRONG-TARGET");
    seed_open_order(
        &client,
        &cache,
        &state,
        &mut rx,
        id.as_str(),
        "281476929510118",
    )
    .await;
    let (_, other_venue) = seed_open_order(
        &client,
        &cache,
        &state,
        &mut rx,
        "O-MODIFY-OTHER-TARGET",
        "281476929510119",
    )
    .await;

    let mut command = modify_command(id, other_venue, "2400.00");
    command.params = Some(serde_json::from_value(json!({"order_version": 91})).unwrap());
    let command_id = command.command_id;
    client.modify_order(command).unwrap();
    let event = next_order_event(&mut rx, Duration::from_secs(1))
        .await
        .unwrap();

    let OrderEventAny::ModifyDenied(denied) = event else {
        panic!("expected ModifyDenied, was {event:?}");
    };

    assert_eq!(denied.client_order_id, id);
    assert_eq!(denied.venue_order_id, Some(other_venue));
    assert_eq!(denied.causation_id, Some(command_id));
    assert_eq!(
        denied.reason.as_str(),
        "Lighter modify_order failed: Lighter modify does not match the known order",
    );
    assert_eq!(state.send_txs().await.len(), 2);
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::acknowledged_testnet(
    false,
    LighterDeployment::Lighter,
    LighterEnvironment::Testnet,
    Value::Null
)]
#[case::acknowledged_mainnet(false, LighterDeployment::Lighter, LighterEnvironment::Mainnet, json!({"1": LIGHTER_NAUTILUS_INTEGRATOR_ACCOUNT_INDEX}))]
#[case::venue_rejected(
    true,
    LighterDeployment::Lighter,
    LighterEnvironment::Testnet,
    Value::Null
)]
#[case::robinhood_mainnet(
    false,
    LighterDeployment::Robinhood,
    LighterEnvironment::Mainnet,
    json!({"1": LIGHTER_ROBINHOOD_NAUTILUS_INTEGRATOR_ACCOUNT_INDEX}),
)]
#[case::robinhood_testnet(
    false,
    LighterDeployment::Robinhood,
    LighterEnvironment::Testnet,
    Value::Null
)]
#[tokio::test(flavor = "multi_thread")]
async fn test_batch_modify_orders_shares_transport_and_child_outcomes(
    #[case] rejected: bool,
    #[case] deployment: LighterDeployment,
    #[case] environment: LighterEnvironment,
    #[case] expected_attributes: Value,
) {
    let (addr, state) = start_server().await;
    let mut config = build_config(addr);
    config.environment = environment;
    config.deployment = deployment;
    config.venue = Some(*LIGHTER_VENUE);
    state.chain_id.store(config.chain_id(), Ordering::Relaxed);
    let (mut client, mut rx, cache) = build_client_with(config);
    client.connect().await.unwrap();
    let mut modifies = Vec::new();
    let mut indices = Vec::new();

    for i in 0..2 {
        let id = format!("O-MODIFY-BATCH-{i}");
        let (index, voi) = seed_open_order(
            &client,
            &cache,
            &state,
            &mut rx,
            &id,
            &format!("{}", 281_476_929_510_701_i64 + i),
        )
        .await;
        indices.push(index);
        let order = cache
            .borrow()
            .order(&ClientOrderId::from(id.as_str()))
            .unwrap()
            .clone();
        let pending = OrderEventAny::PendingUpdate(OrderPendingUpdate::new(
            trader_id(),
            strategy_id(),
            eth_perp_id(),
            order.client_order_id(),
            Some(account_id()),
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
            false,
            Some(voi),
            None,
            None,
        ));
        cache.borrow_mut().update_order(&pending).unwrap();
        modifies.push(ModifyOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            eth_perp_id(),
            order.client_order_id(),
            Some(voi),
            Some(Quantity::from(if i == 0 { "0.0100" } else { "0.0200" })),
            Some(Price::from(if i == 0 { "2401.00" } else { "2402.00" })),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ));
    }

    if rejected {
        *state.next_send_tx_ack.lock().await =
            Some(json!({"code":21727,"message":"modify not allowed"}));
    }

    let baseline = state.send_txs().await.len();
    client
        .batch_modify_orders(BatchModifyOrders::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            eth_perp_id(),
            modifies.clone(),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();
    await_send_tx_count(&state, baseline + 1).await;
    let frames = state.send_txs().await;
    let frame = &frames[baseline];
    let types: Vec<u8> = serde_json::from_str(frame["data"]["tx_types"].as_str().unwrap()).unwrap();
    assert_eq!(types, vec![17, 17]);
    let infos = batch_tx_infos(frame);
    for (i, info) in infos.iter().enumerate() {
        assert_eq!(info["AccountIndex"], TEST_ACCOUNT_INDEX);
        assert_eq!(info["ApiKeyIndex"], TEST_API_KEY_INDEX);
        assert_eq!(info["MarketIndex"], TEST_MARKET_INDEX);
        assert_eq!(info["Index"], 281_476_929_510_701_i64 + i as i64);
        assert_eq!(info["BaseAmount"], 100 * (i + 1));
        assert_eq!(info["Price"], 240_100 + 100 * i);
        assert_eq!(info["TriggerPrice"], 0);
        assert_eq!(info["L2TxAttributes"], expected_attributes);
    }

    assert_eq!(
        infos[1]["Nonce"].as_i64(),
        Some(infos[0]["Nonce"].as_i64().unwrap() + 1)
    );

    if !rejected {
        assert!(
            next_order_event(&mut rx, Duration::from_millis(100))
                .await
                .is_none(),
            "admission does not confirm a modify"
        );

        state.push_frame(&json!({
            "type": "jsonapi/sendtxbatch",
            "id": frame["data"]["id"],
            "code": 21727,
            "message": "late duplicate batch rejection",
        }));

        let mut entries = Vec::new();

        for (i, modify) in modifies.iter().enumerate() {
            let mut entry = account_all_orders_open_entry(
                indices[i],
                modify.venue_order_id.unwrap().as_str(),
                &indices[i].to_string(),
                TEST_ORDER_NONCE,
            );
            entry["price"] = json!(modify.price.unwrap().to_string());
            entry["base_price"] = infos[i]["Price"].clone();
            entry["initial_base_amount"] = json!(modify.quantity.unwrap().to_string());
            entry["remaining_base_amount"] = json!(modify.quantity.unwrap().to_string());
            entry["base_size"] = infos[i]["BaseAmount"].clone();
            entry["order_index"] = json!(
                modify
                    .venue_order_id
                    .unwrap()
                    .as_str()
                    .parse::<i64>()
                    .unwrap()
            );
            entries.push(entry.clone());
            state.tx_responses_by_nonce.lock().await.insert(
                infos[i]["Nonce"].as_i64().unwrap(),
                json!({"status":2,"event_info":json!({"ae":""}).to_string()}),
            );
            state.push_frame(&json!({"type":"update/account_all_orders", "channel":format!("account_all_orders:{TEST_ACCOUNT_INDEX}"), "orders":{"0":[entry]}}));
        }

        *state.active_orders_response.lock().await = Some(http_orders_payload(&entries, None));
    }

    let mut outcomes = Vec::new();

    for _ in 0..2 {
        let event = next_order_event(&mut rx, Duration::from_secs(5))
            .await
            .unwrap();

        match event {
            OrderEventAny::ModifyRejected(e) if rejected => {
                assert!(e.reason.contains("modify not allowed"));
                outcomes.push((e.client_order_id, e.venue_order_id));
            }
            OrderEventAny::Updated(e) if !rejected => {
                let modify = modifies
                    .iter()
                    .find(|modify| modify.client_order_id == e.client_order_id)
                    .unwrap();
                assert_eq!(e.quantity, modify.quantity.unwrap());
                assert_eq!(e.price, modify.price);
                assert_eq!(e.trigger_price, None);
                outcomes.push((e.client_order_id, e.venue_order_id));
            }
            other => panic!("unexpected batch modify outcome {other:?}"),
        }
    }

    outcomes.sort();
    let mut expected: Vec<_> = modifies
        .iter()
        .map(|modify| (modify.client_order_id, modify.venue_order_id))
        .collect();
    expected.sort();
    assert_eq!(outcomes, expected);
    assert_eq!(state.send_txs().await.len(), baseline + 1);
    client.disconnect().await.unwrap();
}

#[rstest]
#[case(21702, None, "modify rejected by venue")]
#[case(21751, Some(91_u64), "invalid order version")]
#[tokio::test(flavor = "multi_thread")]
async fn test_modify_order_venue_rejection_emits_modify_rejected(
    #[case] code: i32,
    #[case] order_version: Option<u64>,
    #[case] message: &str,
) {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.expect("connect");

    let (_client_order_index, venue_order_id) = seed_open_order(
        &client,
        &cache,
        &state,
        &mut rx,
        "O-MODIFY-VENUE-REJECT",
        "281476929510113",
    )
    .await;
    let client_order_id = ClientOrderId::from("O-MODIFY-VENUE-REJECT");

    *state.next_send_tx_ack.lock().await = Some(json!({
        "type": "jsonapi/sendtx",
        "code": code,
        "message": message,
    }));

    let baseline = state.send_txs().await.len();

    let cmd = ModifyOrder::new(
        trader_id(),
        Some(client_id()),
        strategy_id(),
        eth_perp_id(),
        client_order_id,
        Some(venue_order_id),
        Some(Quantity::from("0.0100")),
        Some(Price::from("2400.00")),
        None,
        UUID4::new(),
        UnixNanos::default(),
        order_version
            .map(|version| serde_json::from_value(json!({"order_version": version})).unwrap()),
        None,
        None,
    );

    client.modify_order(cmd).expect("modify_order");
    await_send_tx_count(&state, baseline + 1).await;

    let frames = state.send_txs().await;
    assert_eq!(send_tx_type(&frames[baseline]), 17);
    assert_eq!(
        send_tx_info(&frames[baseline])["Index"],
        281_476_929_510_113_i64,
    );

    let rejected = next_order_event(&mut rx, Duration::from_secs(2))
        .await
        .expect("expected OrderModifyRejected");

    match rejected {
        OrderEventAny::ModifyRejected(e) => {
            assert_eq!(e.client_order_id, client_order_id);
            assert_eq!(e.instrument_id, eth_perp_id());
            assert_eq!(e.venue_order_id, Some(venue_order_id));
            let reason = e.reason.as_str();
            assert_eq!(reason, format!("LIGHTER_{code}: {message}"));
        }
        other => panic!("expected OrderModifyRejected, was {other:?}"),
    }

    assert!(
        next_order_event(&mut rx, Duration::from_millis(100))
            .await
            .is_none(),
        "modify venue rejection must emit exactly one order event",
    );

    client.disconnect().await.expect("disconnect");
}

/// Drives an order through submit → venue echo so it ends up `Accepted`
/// in the cache and present in `dispatch.venue_id_map`. Returns the
/// `(client_order_index, venue_order_id)` chosen for the seeded order.
///
/// `cancel_all_orders` consults both pieces of state: the cache for the
/// open-orders iteration, the dispatch state for `lookup_venue_order_id`.
/// Tests that exercise the full open-iteration path go through this
/// `seed_open_order` so the two stay in sync.
async fn seed_open_order(
    client: &LighterExecutionClient,
    cache: &Rc<RefCell<Cache>>,
    state: &TestServerState,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    id: &str,
    voi_str: &str,
) -> (i64, VenueOrderId) {
    let order = make_limit_order(
        id,
        OrderSide::Buy,
        Quantity::from("0.0050"),
        Price::from("2361.31"),
        TimeInForce::Gtc,
        false,
        false,
    );
    seed_open_order_from_order(client, cache, state, rx, order, voi_str).await
}

async fn seed_open_order_from_order(
    client: &LighterExecutionClient,
    cache: &Rc<RefCell<Cache>>,
    state: &TestServerState,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    order: OrderAny,
    voi_str: &str,
) -> (i64, VenueOrderId) {
    cache_order(cache, order.clone());
    let cloid = order.client_order_id();

    let baseline = state.send_txs().await.len();
    client.submit_order(submit_command(&order)).expect("submit");
    await_send_tx_count(state, baseline + 1).await;

    let frames = state.send_txs().await;
    let info = send_tx_info(&frames[baseline]);
    let client_order_index = info["ClientOrderIndex"]
        .as_i64()
        .expect("ClientOrderIndex in tx_info");
    let submission_nonce = info["Nonce"].as_i64().expect("Nonce in tx_info");
    assert_ne!(submission_nonce, TEST_ORDER_NONCE);

    // The optimistic OrderSubmitted is emitted synchronously by submit_order
    // and applied to the cache so the state matches what the engine would
    // see after dispatching the corresponding event.
    let submitted_event = next_order_event(rx, Duration::from_secs(2))
        .await
        .expect("OrderSubmitted");
    assert!(matches!(submitted_event, OrderEventAny::Submitted(_)));
    cache
        .borrow_mut()
        .update_order(&submitted_event)
        .expect("apply OrderSubmitted");

    // The venue echo lands as a tracked-path frame because submit_order
    // registered the identity. The dispatcher resolves the echo's
    // `client_order_id` field through `cloid_map[i64]`, so the wire
    // value must be the numeric client_order_index (as a string) the
    // adapter signed in the sendTx - not the Nautilus cloid label.
    // Routing the test through the numeric form pins the cloid-map
    // path; a regression there would surface as a missing OrderAccepted.
    let _ = cloid; // retained for readability; assertion uses client_order_index
    let voi = VenueOrderId::from(voi_str);
    let mut entry = account_all_orders_open_entry(
        client_order_index,
        voi.as_str(),
        &client_order_index.to_string(),
        TEST_ORDER_NONCE,
    );
    entry["is_ask"] = json!(order.order_side() == OrderSide::Sell);
    state.push_frame(&json!({
        "type": "update/account_all_orders",
        "channel": format!("account_all_orders:{TEST_ACCOUNT_INDEX}"),
        "orders": {
            "0": [entry]
        }
    }));

    let accepted = next_order_event(rx, Duration::from_secs(2))
        .await
        .expect("OrderAccepted");
    assert!(matches!(accepted, OrderEventAny::Accepted(_)));
    cache
        .borrow_mut()
        .update_order(&accepted)
        .expect("apply OrderAccepted");

    (client_order_index, voi)
}

fn account_all_orders_open_entry(
    client_order_index: i64,
    order_id: &str,
    cloid_label: &str,
    nonce: i64,
) -> Value {
    // Numeric values pinned to the venue's published `account_all_orders`
    // shape (see test_data/ws_account_orders_update.json for the wire
    // form). Only the dispatch-routing fields (client_order_index,
    // order_id, status, market_index, owner_account_index) carry
    // assertion weight here; the rest mirror typical venue defaults so
    // the parser does not reject the frame.
    json!({
        "order_index": client_order_index,
        "client_order_index": client_order_index,
        "order_id": order_id,
        "client_order_id": cloid_label,
        "market_index": 0,
        "owner_account_index": TEST_ACCOUNT_INDEX as i64,
        "initial_base_amount": "0.0050",
        "price": "2361.31",
        "nonce": nonce,
        "remaining_base_amount": "0.0050",
        "is_ask": false,
        "base_size": 50,
        "base_price": 236_131,
        "filled_base_amount": "0.0000",
        "filled_quote_amount": "0.000000",
        "side": "buy",
        "type": "limit",
        "time_in_force": "good-till-time",
        "reduce_only": false,
        "trigger_price": "0.00",
        "order_expiry": 1_780_360_584_479_i64,
        "status": "open",
        "trigger_status": "na",
        "trigger_time": 0,
        "parent_order_index": 0,
        "parent_order_id": "0",
        "to_trigger_order_id_0": "0",
        "to_trigger_order_id_1": "0",
        "to_cancel_order_id_0": "0",
        "integrator_fee_collector_index": "0",
        "integrator_taker_fee": "0",
        "integrator_maker_fee": "0",
        "block_height": 227_535_532,
        "timestamp": 1_777_941_383_576_i64,
        "created_at": 1_777_941_383_576_i64,
        "updated_at": 1_777_941_383_576_i64,
        "transaction_time": 1_777_941_383_576_735_i64,
    })
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_account_cancellation_signs_modes() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, _) = build_client(addr);
    client.connect().await.unwrap();
    let now = nautilus_core::time::get_atomic_clock_realtime().get_time_ms();
    let first = now + 600_123;
    let replacement = now + 900_456;

    let hashes = [
        client.cancel_all_orders_account().await.unwrap(),
        client.schedule_cancel(Some(first)).await.unwrap(),
        client.schedule_cancel(Some(replacement)).await.unwrap(),
        client.schedule_cancel(None).await.unwrap(),
    ];

    let frames = state.send_txs().await;
    assert_eq!(frames.len(), 4);

    for (offset, (frame, (mode, time))) in frames
        .iter()
        .zip([(0, 0), (1, first), (1, replacement), (2, 0)])
        .enumerate()
    {
        assert_eq!(send_tx_type(frame), 16);
        let mut info = send_tx_info(frame);
        assert_eq!(
            hashes[offset],
            order_tx_hash(16, &info, LIGHTER_TESTNET_CHAIN_ID)
        );
        let signature = info.as_object_mut().unwrap().remove("Sig").unwrap();
        let signature: [u8; 80] = STANDARD
            .decode(signature.as_str().unwrap())
            .unwrap()
            .try_into()
            .unwrap();
        let signature = Signature::from_le_bytes_reduce(signature);

        let tx = CancelAllOrdersTxInfo {
            context: TxContext {
                account_index: TEST_ACCOUNT_INDEX as i64,
                api_key_index: TEST_API_KEY_INDEX,
                nonce: TEST_NEXT_NONCE + offset as i64,
                expired_at: info["ExpiredAt"].as_i64().unwrap(),
            },
            time_in_force: mode,
            scheduled_time_ms: time as i64,
            skip_nonce: 0,
            cancel_all_market_index: None,
        };

        let hash = compute_tx_hash(&tx, LIGHTER_TESTNET_CHAIN_ID).unwrap();
        let hash = Fp5::try_from_le_bytes(hash).unwrap();
        let credential =
            Credential::new(TEST_API_KEY_INDEX, PRIVATE_KEY_HEX, TEST_ACCOUNT_INDEX).unwrap();
        assert!(
            credential
                .private_key()
                .unwrap()
                .public_key()
                .verify(hash, &signature)
        );
        let expiry = info
            .as_object_mut()
            .unwrap()
            .remove("ExpiredAt")
            .unwrap()
            .as_u64()
            .unwrap();
        assert!((now + 300_000..=now + 310_000).contains(&expiry));
        assert_eq!(
            info,
            json!({
                "AccountIndex": TEST_ACCOUNT_INDEX, "ApiKeyIndex": TEST_API_KEY_INDEX,
                "TimeInForce": mode, "Time": time, "Nonce": TEST_NEXT_NONCE + offset as i64,
                "L2TxAttributes": null,
            })
        );
    }

    assert_eq!(state.rest_send_txs().await, Vec::<Value>::new());
    assert!(
        next_order_event(&mut rx, Duration::from_millis(50))
            .await
            .is_none()
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::past(0)]
#[case::too_soon(299_000)]
#[case::too_late(1_296_001_000)]
#[case::overflow(u64::MAX)]
#[tokio::test(flavor = "multi_thread")]
async fn test_account_cancellation_rejects_invalid_deadline_before_nonce(#[case] delay: u64) {
    let (addr, state) = start_server().await;
    let (mut client, _, _) = build_client(addr);
    client.connect().await.unwrap();
    let now = nautilus_core::time::get_atomic_clock_realtime().get_time_ms();

    let deadline = if delay == 0 {
        0
    } else {
        now.saturating_add(delay)
    };

    let error = client.schedule_cancel(Some(deadline)).await.unwrap_err();

    let expected = if delay == 0 {
        "scheduled cancellation is in the past"
    } else {
        "scheduled cancellation must be between five minutes and fifteen days ahead"
    };

    assert_eq!(error.to_string(), expected);
    assert_eq!(state.rest_send_txs().await, Vec::<Value>::new());
    client.cancel_all_orders_account().await.unwrap();
    assert_eq!(
        send_tx_info(&state.send_txs().await[0])["Nonce"],
        TEST_NEXT_NONCE
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::pending(1)]
#[case::pending_final(3)]
#[tokio::test(flavor = "multi_thread")]
async fn test_account_cancellation_returns_known_pending_hash(#[case] status: i64) {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, _) = build_client(addr);
    client.connect().await.unwrap();
    state.tx_responses.lock().await.extend([
        json!({"code":21500,"message":"transaction not found"}),
        json!({"status":status,"event_info":""}),
    ]);
    let hash = client.schedule_cancel(None).await.unwrap();
    let frames = state.send_txs().await;
    assert_eq!(frames.len(), 1);
    assert_eq!(state.tx_calls.load(Ordering::Relaxed), 2);
    assert_eq!(
        hash,
        order_tx_hash(16, &send_tx_info(&frames[0]), LIGHTER_TESTNET_CHAIN_ID)
    );
    assert!(
        next_order_event(&mut rx, Duration::from_millis(50))
            .await
            .is_none()
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_account_cancellation_invalid_nonce_recovers_before_next_control() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, _) = build_client(addr);
    client.connect().await.unwrap();
    state.next_nonce.store(777, Ordering::Release);
    state.tx_responses_by_nonce.lock().await.insert(
        TEST_NEXT_NONCE,
        json!({"code":21500,"message":"transaction not found"}),
    );
    *state.next_send_tx_ack.lock().await =
        Some(json!({"type":"jsonapi/sendtx","code":21104,"message":"invalid nonce"}));
    assert!(
        client
            .schedule_cancel(None)
            .await
            .unwrap_err()
            .to_string()
            .contains("confirmation timed out")
    );
    client.cancel_all_orders_account().await.unwrap();
    let frames = state.send_txs().await;
    assert_eq!(frames.len(), 2);
    assert_eq!(send_tx_info(&frames[0])["Nonce"], TEST_NEXT_NONCE);
    assert_eq!(send_tx_info(&frames[1])["Nonce"], 777);
    assert!(
        next_order_event(&mut rx, Duration::from_millis(50))
            .await
            .is_none()
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::failed(0, "rejected control", Some("rejected control"))]
#[case::application_error(2, r#"{"ae":"rejected schedule"}"#, Some("rejected schedule"))]
#[case::malformed_event(2, "invalid event", None)]
#[tokio::test(flavor = "multi_thread")]
async fn test_account_cancellation_failed_transaction_returns_error_without_order_event(
    #[case] status: i64,
    #[case] event_info: &str,
    #[case] detail: Option<&str>,
) {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, _) = build_client(addr);
    client.connect().await.unwrap();
    state.tx_responses_by_nonce.lock().await.insert(
        TEST_NEXT_NONCE,
        json!({"status":status,"event_info":event_info}),
    );
    let error = client.schedule_cancel(None).await.unwrap_err();
    let frames = state.send_txs().await;
    let hash = order_tx_hash(16, &send_tx_info(&frames[0]), LIGHTER_TESTNET_CHAIN_ID);
    let expected = detail.map_or_else(
        || format!("failed to parse Lighter account cancellation transaction {hash} event"),
        |detail| format!("Lighter account cancellation transaction {hash} failed: {detail}"),
    );
    assert_eq!(error.to_string(), expected);
    client.cancel_all_orders_account().await.unwrap();
    assert_eq!(
        send_tx_info(&state.send_txs().await[1])["Nonce"],
        TEST_NEXT_NONCE + 1
    );
    assert!(
        next_order_event(&mut rx, Duration::from_millis(50))
            .await
            .is_none()
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_account_cancellation_lookup_error_identifies_transaction() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, _) = build_client(addr);
    client.connect().await.unwrap();
    state.tx_responses_by_nonce.lock().await.insert(
        TEST_NEXT_NONCE,
        json!({"code":21501,"message":"lookup unavailable"}),
    );

    let error = client.schedule_cancel(None).await.unwrap_err();
    let frames = state.send_txs().await;
    let hash = order_tx_hash(16, &send_tx_info(&frames[0]), LIGHTER_TESTNET_CHAIN_ID);
    client.cancel_all_orders_account().await.unwrap();

    assert_eq!(frames.len(), 1);
    assert_eq!(
        error.to_string(),
        format!("failed to look up Lighter account cancellation transaction {hash}"),
    );
    assert_eq!(
        error.root_cause().to_string(),
        "venue error 21501: lookup unavailable"
    );
    assert_eq!(
        send_tx_info(&state.send_txs().await[1])["Nonce"],
        TEST_NEXT_NONCE + 1
    );
    assert!(
        next_order_event(&mut rx, Duration::from_millis(50))
            .await
            .is_none()
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_account_cancellation_dropped_confirmation_does_not_reuse_nonce() {
    let (addr, state) = start_server().await;
    let (mut client, _, _) = build_client(addr);
    client.connect().await.unwrap();
    state.tx_response_blocked.store(true, Ordering::Release);

    {
        let pending = client.cancel_all_orders_account();
        tokio::pin!(pending);
        tokio::select! {
            result=&mut pending=>panic!("confirmation must remain blocked: {result:?}"),
            ()=await_tx_calls(&state,1)=>{}
        }
    }

    state.tx_response_blocked.store(false, Ordering::Release);
    state.tx_response_release.notify_one();
    client.schedule_cancel(None).await.unwrap();
    let frames = state.send_txs().await;
    assert_eq!(frames.len(), 2);
    assert_eq!(send_tx_info(&frames[0])["Nonce"], TEST_NEXT_NONCE);
    assert_eq!(send_tx_info(&frames[1])["Nonce"], TEST_NEXT_NONCE + 1);
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::native_first(true)]
#[case::order_first(false)]
#[tokio::test(flavor = "multi_thread")]
async fn test_account_cancellation_shares_ordered_transport(#[case] native_first: bool) {
    let (addr, state) = start_server().await;
    let (mut client, _, cache) = build_client(addr);
    client.connect().await.unwrap();
    let order = make_limit_order(
        "O-ACCOUNT-SEQUENCE",
        OrderSide::Buy,
        Quantity::from("0.0050"),
        Price::from("2361.31"),
        TimeInForce::Gtc,
        false,
        false,
    );
    cache_order(&cache, order.clone());

    if native_first {
        let (result, ()) = tokio::join!(client.cancel_all_orders_account(), async {
            await_send_tx_count(&state, 1).await;
            client.submit_order(submit_command(&order)).unwrap();
            await_send_tx_count(&state, 2).await;
        });
        result.unwrap();
    } else {
        client.submit_order(submit_command(&order)).unwrap();
        client.cancel_all_orders_account().await.unwrap();
        await_send_tx_count(&state, 2).await;
    }

    let frames = state.send_txs().await;
    assert_eq!(
        frames.iter().map(send_tx_type).collect::<Vec<_>>(),
        if native_first {
            vec![16, 14]
        } else {
            vec![14, 16]
        }
    );
    assert_eq!(send_tx_info(&frames[0])["Nonce"], TEST_NEXT_NONCE);
    assert_eq!(send_tx_info(&frames[1])["Nonce"], TEST_NEXT_NONCE + 1);
    assert_eq!(state.rest_send_txs().await, Vec::<Value>::new());
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::immediate(false)]
#[case::scheduled(true)]
#[tokio::test(flavor = "multi_thread")]
async fn test_account_cancellation_waits_for_venue_order_update(#[case] scheduled: bool) {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.unwrap();
    let (index, venue_id) = seed_open_order(
        &client,
        &cache,
        &state,
        &mut rx,
        "O-ACCOUNT-CANCEL",
        "281476929510125",
    )
    .await;

    if scheduled {
        let now = nautilus_core::time::get_atomic_clock_realtime().get_time_ms();
        client.schedule_cancel(Some(now + 600_000)).await.unwrap();
    } else {
        client.cancel_all_orders_account().await.unwrap();
    }

    assert!(
        next_order_event(&mut rx, Duration::from_millis(50))
            .await
            .is_none()
    );
    let mut entry = account_all_orders_open_entry(
        index,
        venue_id.as_str(),
        &index.to_string(),
        TEST_ORDER_NONCE,
    );
    entry["status"] = json!(if scheduled {
        "canceled-expired"
    } else {
        "canceled"
    });
    state.push_frame(&json!({
        "type": "update/account_all_orders", "channel": format!("account_all_orders:{TEST_ACCOUNT_INDEX}"),
        "orders": {"0": [entry]},
    }));
    let event = next_order_event(&mut rx, Duration::from_secs(2))
        .await
        .unwrap();

    assert!(matches!(
        (&event, scheduled),
        (OrderEventAny::Expired(_), true) | (OrderEventAny::Canceled(_), false)
    ));
    assert_eq!(
        event.client_order_id(),
        ClientOrderId::from("O-ACCOUNT-CANCEL")
    );
    assert_eq!(event.venue_order_id(), Some(venue_id));
    assert_eq!(event.instrument_id(), eth_perp_id());
    assert_eq!(event.strategy_id(), strategy_id());
    assert_eq!(event.account_id(), Some(account_id()));

    cache.borrow_mut().update_order(&event).unwrap();
    assert_eq!(
        cache
            .borrow()
            .order(&ClientOrderId::from("O-ACCOUNT-CANCEL"))
            .unwrap()
            .status(),
        if scheduled {
            OrderStatus::Expired
        } else {
            OrderStatus::Canceled
        }
    );
    assert!(
        next_order_event(&mut rx, Duration::from_millis(50))
            .await
            .is_none()
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_cancel_all_orders_batches_selected_open_orders() {
    // `cancel_all_orders` walks `cache.orders_open` for the target
    // instrument and prepares explicit cancellations, which depend
    // on `dispatch.lookup_venue_order_id` because the synthesized
    // CancelOrder commands carry `venue_order_id: None`. The test seeds
    // both halves of that contract via [`seed_open_order`] so a
    // regression that stops iterating (or stops resolving venue order
    // ids) would surface here as a zero-frame count.
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.expect("connect");
    await_subscribe_count(&state, 4).await;

    seed_open_order(
        &client,
        &cache,
        &state,
        &mut rx,
        "O-CXLALL-1",
        "281476929510120",
    )
    .await;
    seed_open_order(
        &client,
        &cache,
        &state,
        &mut rx,
        "O-CXLALL-2",
        "281476929510121",
    )
    .await;

    let baseline = state.send_txs().await.len();

    let cancel_all = CancelAllOrders::new(
        trader_id(),
        Some(client_id()),
        strategy_id(),
        eth_perp_id(),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    client
        .cancel_all_orders(cancel_all)
        .expect("cancel_all_orders");

    await_send_tx_count(&state, baseline + 1).await;
    let new_frames = state.send_txs().await[baseline..].to_vec();
    assert_eq!(new_frames.len(), 1);
    let infos = batch_cancel_infos(&new_frames[0]);
    let mut cancelled_indices: Vec<i64> = infos
        .iter()
        .map(|info| info["Index"].as_i64().unwrap())
        .collect();
    cancelled_indices.sort_unstable();
    // The two voi values pinned by `seed_open_order` above. Asserting
    // both Index values appear (rather than just the frame count) rules
    // out a regression where `cancel_all_orders` cancels the same order
    // twice, or cancels the wrong subset of open orders.
    assert_eq!(
        cancelled_indices,
        vec![281_476_929_510_120_i64, 281_476_929_510_121_i64],
    );

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_cancel_all_orders_venue_rejection_preserves_open_order() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.expect("connect");
    await_subscribe_count(&state, 4).await;

    seed_open_order(
        &client,
        &cache,
        &state,
        &mut rx,
        "O-CXLALL-REJECT",
        "281476929510122",
    )
    .await;

    *state.next_send_tx_ack.lock().await = Some(json!({
        "type": "jsonapi/sendtx",
        "code": 21727,
        "message": "order is not cancelable",
    }));

    let baseline = state.send_txs().await.len();

    let cancel_all = CancelAllOrders::new(
        trader_id(),
        Some(client_id()),
        strategy_id(),
        eth_perp_id(),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    let cause = cancel_all.command_id;
    client
        .cancel_all_orders(cancel_all)
        .expect("cancel_all_orders");

    await_send_tx_count(&state, baseline + 1).await;
    let event = next_order_event(&mut rx, Duration::from_secs(2))
        .await
        .unwrap();

    let OrderEventAny::CancelRejected(event) = event else {
        panic!("expected venue rejection");
    };

    assert_eq!(
        event.client_order_id,
        ClientOrderId::from("O-CXLALL-REJECT")
    );
    assert_eq!(event.causation_id, Some(cause));
    assert_eq!(event.reason, "LIGHTER_21727: order is not cancelable");
    cache
        .borrow_mut()
        .update_order(&OrderEventAny::CancelRejected(event))
        .unwrap();
    assert_eq!(
        cache
            .borrow()
            .order(&event.client_order_id)
            .unwrap()
            .status(),
        OrderStatus::Accepted
    );

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case::failed_transaction(true)]
#[case::unresolved_transaction(false)]
#[tokio::test(flavor = "multi_thread")]
async fn test_cancel_all_orders_preserves_live_updates(#[case] failed: bool) {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.unwrap();
    let id = ClientOrderId::from("O-CANCEL-LIVE");
    let (index, venue_id) = seed_open_order(
        &client,
        &cache,
        &state,
        &mut rx,
        id.as_str(),
        "281476929510124",
    )
    .await;

    if failed {
        state.tx_responses.lock().await.push_back(json!({
            "status": 0, "event_info": json!({"ae":"invalid client order index"}).to_string(),
        }));
    }

    client
        .cancel_all_orders(CancelAllOrders::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            eth_perp_id(),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();
    await_tx_calls(&state, 1).await;
    let mut entry = account_all_orders_open_entry(
        index,
        venue_id.as_str(),
        &index.to_string(),
        TEST_ORDER_NONCE,
    );
    entry["price"] = json!("2362.31");
    entry["base_price"] = json!(236_231);
    state.push_frame(&json!({
        "type": "update/account_all_orders",
        "channel": format!("account_all_orders:{TEST_ACCOUNT_INDEX}"),
        "orders": {"0": [entry]},
    }));

    let mut updated = 0;
    let mut rejected = 0;

    for _ in 0..if failed { 2 } else { 1 } {
        match next_order_event(&mut rx, Duration::from_secs(2))
            .await
            .expect("live update after cancel-all")
        {
            OrderEventAny::Updated(event) => {
                updated += 1;
                assert_eq!(event.client_order_id, id);
                assert_eq!(event.venue_order_id, Some(venue_id));
                assert_eq!(event.instrument_id, eth_perp_id());
                assert_eq!(event.strategy_id, strategy_id());
                assert_eq!(event.price, Some(Price::from("2362.31")));
                assert_eq!(event.quantity, Quantity::from("0.0050"));
            }
            OrderEventAny::CancelRejected(event) if failed => {
                assert_eq!(event.client_order_id, id);
                assert!(event.causation_id.is_some());
                assert_eq!(
                    event.reason,
                    "Lighter cancel transaction failed: invalid client order index"
                );
                cache
                    .borrow_mut()
                    .update_order(&OrderEventAny::CancelRejected(event))
                    .unwrap();
                rejected += 1;
            }
            other => panic!("expected update or attributable venue rejection, was {other:?}"),
        }
    }

    assert_eq!(updated, 1);
    assert_eq!(rejected, usize::from(failed));

    assert!(
        next_order_event(&mut rx, Duration::from_millis(100))
            .await
            .is_none()
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_cancel_all_orders_ignores_stale_terminal_probe() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.unwrap();
    let id = ClientOrderId::from("O-CANCEL-STALE");
    let (index, venue_id) = seed_open_order(
        &client,
        &cache,
        &state,
        &mut rx,
        id.as_str(),
        "281476929510125",
    )
    .await;
    *state.active_orders_response.lock().await = Some(http_orders_payload(&[], None));
    *state.inactive_orders_response.lock().await = Some(http_orders_payload(
        &[http_order_fixture(
            venue_id.as_str(),
            &index.to_string(),
            "canceled",
            "0.0000",
        )],
        None,
    ));
    state.tx_responses.lock().await.push_back(json!({
        "status": 2, "event_info": json!({"ae":""}).to_string(),
    }));
    state.tx_response_blocked.store(true, Ordering::Release);

    let cancel = || {
        CancelAllOrders::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            eth_perp_id(),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        )
    };

    client.cancel_all_orders(cancel()).unwrap();
    await_tx_calls(&state, 1).await;
    client.cancel_all_orders(cancel()).unwrap();
    await_send_tx_count(&state, 3).await;
    state.tx_response_blocked.store(false, Ordering::Release);
    state.tx_response_release.notify_one();
    assert!(
        next_event_matching(&mut rx, Duration::from_secs(3), |event| {
            matches!(event, ExecutionEvent::Report(ExecutionReport::Order(_)))
        })
        .await
        .is_none(),
        "an older cancel probe must not report over a newer cancel"
    );
    assert_eq!(state.active_orders_calls.load(Ordering::Relaxed), 0);
    assert_eq!(state.inactive_orders_calls.load(Ordering::Relaxed), 0);
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::cancel_all(false)]
#[case::explicit_batch(true)]
#[tokio::test(flavor = "multi_thread")]
async fn test_batch_cancel_recovers_terminal_rest_report(#[case] explicit: bool) {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.unwrap();
    let id = ClientOrderId::from("O-CANCEL-REST");
    let (index, venue_id) = seed_open_order(
        &client,
        &cache,
        &state,
        &mut rx,
        id.as_str(),
        "281476929510123",
    )
    .await;

    if explicit {
        let event = OrderEventAny::PendingCancel(OrderPendingCancel::new(
            trader_id(),
            strategy_id(),
            eth_perp_id(),
            id,
            Some(account_id()),
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
            false,
            Some(venue_id),
            None,
        ));
        cache.borrow_mut().update_order(&event).unwrap();
    }

    *state.active_orders_response.lock().await = Some(http_orders_payload(&[], None));
    *state.inactive_orders_response.lock().await = Some(http_orders_payload(
        &[http_order_fixture(
            venue_id.as_str(),
            &index.to_string(),
            "canceled",
            "0.0000",
        )],
        None,
    ));
    state.tx_responses.lock().await.push_back(json!({
        "status": 2, "event_info": json!({"ae":""}).to_string(),
    }));

    if explicit {
        client
            .batch_cancel_orders(BatchCancelOrders::new(
                trader_id(),
                Some(client_id()),
                strategy_id(),
                eth_perp_id(),
                vec![CancelOrder::new(
                    trader_id(),
                    Some(client_id()),
                    strategy_id(),
                    eth_perp_id(),
                    id,
                    Some(venue_id),
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                    None,
                )],
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap();
    } else {
        client
            .cancel_all_orders(CancelAllOrders::new(
                trader_id(),
                Some(client_id()),
                strategy_id(),
                eth_perp_id(),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap();
    }

    let event = next_event_matching(&mut rx, Duration::from_secs(8), |event| {
        matches!(event, ExecutionEvent::Report(ExecutionReport::Order(_)))
    })
    .await
    .expect("terminal REST recovery without an account stream cancellation");

    match event {
        ExecutionEvent::Report(ExecutionReport::Order(report)) => {
            assert_eq!(report.client_order_id, Some(id));
            assert_eq!(report.venue_order_id, venue_id);
            assert_eq!(report.account_id, account_id());
            assert_eq!(report.instrument_id, eth_perp_id());
            assert_eq!(report.order_status, OrderStatus::Canceled);
        }
        other => panic!("expected terminal order report, was {other:?}"),
    }

    assert_eq!(state.tx_calls.load(Ordering::Relaxed), 1);
    assert_eq!(state.inactive_orders_calls.load(Ordering::Relaxed), 1);
    assert!(
        next_order_event(&mut rx, Duration::from_millis(100))
            .await
            .is_none()
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::single(0)]
#[case::batch_member(1)]
#[case::batch_both(2)]
#[tokio::test(flavor = "multi_thread")]
async fn test_cancel_oco_member_cancels_both_siblings(#[case] mode: u8) {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.expect("connect");

    let ids = [
        ClientOrderId::from("O-OCO-SL"),
        ClientOrderId::from("O-OCO-TP"),
    ];

    let venues = [
        VenueOrderId::from("281476929510311"),
        VenueOrderId::from("281476929510312"),
    ];

    for (index, kind) in [OrderType::StopMarket, OrderType::MarketIfTouched]
        .into_iter()
        .enumerate()
    {
        let order = OrderTestBuilder::new(kind)
            .trader_id(trader_id())
            .strategy_id(strategy_id())
            .instrument_id(eth_perp_id())
            .client_order_id(ids[index])
            .side(OrderSide::Sell)
            .quantity(Quantity::from("0.0050"))
            .trigger_price(Price::from(if index == 0 { "2200.00" } else { "2600.00" }))
            .trigger_type(TriggerType::Default)
            .reduce_only(true)
            .contingency_type(ContingencyType::Oco)
            .linked_order_ids(vec![ids[1 - index]])
            .build();
        cache_accepted_order(&cache, order, venues[index]);
    }

    let command = CancelOrder::new(
        trader_id(),
        Some(client_id()),
        strategy_id(),
        eth_perp_id(),
        ids[0],
        Some(venues[0]),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    if mode == 0 {
        client.cancel_order(command).expect("cancel OCO member");
    } else {
        let mut cancels = vec![command];
        if mode == 2 {
            let mut peer = cancels[0].clone();
            peer.client_order_id = ids[1];
            peer.venue_order_id = Some(venues[1]);
            peer.command_id = UUID4::new();
            cancels.push(peer);
        }

        let batch = BatchCancelOrders::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            eth_perp_id(),
            cancels,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );

        client
            .batch_cancel_orders(batch)
            .expect("batch cancel OCO member");
    }

    await_send_tx_count(&state, 1).await;
    let frames = state.send_txs().await;
    assert_eq!(frames.len(), 1);
    let infos = batch_cancel_infos(&frames[0]);
    assert_eq!(infos.len(), 2);
    assert_eq!(infos[0]["Index"], 281_476_929_510_311_i64);
    assert_eq!(infos[1]["Index"], 281_476_929_510_312_i64);
    assert_eq!(infos[0]["MarketIndex"], 0);
    assert_eq!(infos[1]["MarketIndex"], 0);
    assert_eq!(
        infos[1]["Nonce"].as_i64(),
        Some(infos[0]["Nonce"].as_i64().unwrap() + 1),
    );
    assert!(
        next_order_event(&mut rx, Duration::from_millis(100))
            .await
            .is_none(),
        "cancel submission must wait for venue outcomes",
    );
    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_batch_cancel_orders_shares_one_transport_batch() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.expect("connect");

    let cancels = (1..=3)
        .map(|i| {
            let order_id = format!("O-BATCH-{i}");
            let order = make_limit_order(
                order_id.as_str(),
                OrderSide::Buy,
                Quantity::from("0.0050"),
                Price::from("2361.31"),
                TimeInForce::Gtc,
                false,
                false,
            );
            let client_order_id = order.client_order_id();
            cache_order(&cache, order);

            CancelOrder::new(
                trader_id(),
                Some(client_id()),
                strategy_id(),
                eth_perp_id(),
                client_order_id,
                Some(VenueOrderId::from(format!("28147692951030{i}").as_str())),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            )
        })
        .collect::<Vec<_>>();

    let batch = BatchCancelOrders::new(
        trader_id(),
        Some(client_id()),
        strategy_id(),
        eth_perp_id(),
        cancels,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    client.batch_cancel_orders(batch).expect("batch_cancel");
    await_send_tx_count(&state, 1).await;
    let frames = state.send_txs().await;
    assert_eq!(frames.len(), 1);
    let infos = batch_cancel_infos(&frames[0]);
    assert_eq!(infos.len(), 3);
    let first_nonce = infos[0]["Nonce"].as_i64().expect("first nonce");
    assert_eq!(infos[1]["Nonce"].as_i64(), Some(first_nonce + 1));
    assert_eq!(infos[2]["Nonce"].as_i64(), Some(first_nonce + 2));
    let mut cancelled_indices: Vec<i64> = infos
        .iter()
        .map(|info| info["Index"].as_i64().expect("CancelOrder tx_info.Index"))
        .collect();
    cancelled_indices.sort_unstable();
    assert_eq!(
        cancelled_indices,
        vec![
            281_476_929_510_301_i64,
            281_476_929_510_302_i64,
            281_476_929_510_303_i64,
        ],
    );
    assert!(
        next_order_event(&mut rx, Duration::from_millis(100))
            .await
            .is_none(),
        "sendTx handoff must wait for account stream cancel outcomes",
    );
    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case::admission_rejection(false)]
#[case::execution_rejection(true)]
#[tokio::test(flavor = "multi_thread")]
async fn test_batch_cancel_rejections_preserve_nonce_consumption(#[case] admitted: bool) {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.unwrap();

    if admitted {
        for _ in 0..2 {
            state.tx_responses.lock().await.push_back(json!({"status": 2, "event_info": json!({"ae":"invalid client order index"}).to_string()}));
        }
    } else {
        *state.next_send_tx_ack.lock().await =
            Some(json!({"error":{"code":21104,"message":"invalid nonce"}}));
    }

    let mut nonce_requests = state.next_nonce_requested.subscribe();
    let mut cancels = Vec::new();

    for i in 0..2 {
        let order = make_limit_order(
            &format!("O-FAILED-BATCH-{i}"),
            OrderSide::Buy,
            Quantity::from("0.0050"),
            Price::from("2361.31"),
            TimeInForce::Gtc,
            false,
            false,
        );
        let id = order.client_order_id();
        let venue_id = VenueOrderId::from(format!("{}", 281_476_929_510_800_u64 + i));
        cache_pending_cancel_order(&cache, order, venue_id);
        cancels.push(CancelOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            eth_perp_id(),
            id,
            Some(venue_id),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ));
    }

    client
        .batch_cancel_orders(BatchCancelOrders::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            eth_perp_id(),
            cancels.clone(),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();
    await_send_tx_count(&state, 1).await;
    let infos = batch_cancel_infos(&state.send_txs().await[0]);
    let mut rejected = Vec::new();

    for _ in 0..2 {
        let event = next_order_event(&mut rx, Duration::from_secs(8))
            .await
            .unwrap();

        match &event {
            OrderEventAny::CancelRejected(event) => {
                let cancel = cancels
                    .iter()
                    .find(|cancel| cancel.client_order_id == event.client_order_id)
                    .unwrap();
                assert_eq!(event.strategy_id, cancel.strategy_id);
                assert_eq!(event.instrument_id, cancel.instrument_id);
                assert_eq!(event.venue_order_id, cancel.venue_order_id);
                assert!(event.reason.contains(if admitted {
                    "invalid client order index"
                } else {
                    "invalid nonce"
                }));
                rejected.push(event.client_order_id);
            }
            other => panic!("expected cancel rejection, was {other:?}"),
        }

        cache.borrow_mut().update_order(&event).unwrap();
    }

    rejected.sort();
    assert_eq!(
        rejected,
        cancels
            .iter()
            .map(|cancel| cancel.client_order_id)
            .collect::<Vec<_>>()
    );

    if !admitted {
        let nonce = tokio::time::timeout(Duration::from_secs(5), nonce_requests.recv())
            .await
            .expect("nonce refresh request")
            .expect("nonce request channel");
        assert_eq!(nonce, TEST_NEXT_NONCE);
        wait_until_async(
            || async { client.pending_tasks_all_finished() },
            Duration::from_secs(5),
        )
        .await;
    }

    let order = make_limit_order(
        "O-AFTER-BATCH-FAILURE",
        OrderSide::Buy,
        Quantity::from("0.0050"),
        Price::from("2361.31"),
        TimeInForce::Gtc,
        false,
        false,
    );
    cache_order(&cache, order.clone());
    client.submit_order(submit_command(&order)).unwrap();
    await_send_tx_count(&state, 2).await;
    let next = send_tx_info(&state.send_txs().await[1]);
    assert_eq!(
        next["Nonce"].as_i64().unwrap(),
        infos[0]["Nonce"].as_i64().unwrap() + if admitted { 2 } else { 0 }
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[case(0, vec![])]
#[case(1, vec![1])]
#[case(15, vec![15])]
#[case(16, vec![15, 1])]
#[case(30, vec![15, 15])]
#[case(31, vec![15, 15, 1])]
#[case(45, vec![15, 15, 15])]
#[case(46, vec![15, 15, 15, 1])]
#[case(150, vec![15; 10])]
#[tokio::test(flavor = "multi_thread")]
async fn test_cancel_all_orders_batch_boundaries(
    #[case] count: usize,
    #[case] expected_sizes: Vec<usize>,
) {
    let (addr, state) = start_server().await;
    let mut config = build_config(addr);
    config.sendtx_quota_per_min = Some(1_000);
    let (mut client, mut rx, cache) = build_client_with(config);
    client.connect().await.unwrap();

    for i in 0..count {
        seed_open_order(
            &client,
            &cache,
            &state,
            &mut rx,
            &format!("O-CHUNK-{i}"),
            &format!("{}", 281_476_929_510_400_u64 + i as u64),
        )
        .await;
    }

    let baseline = state.send_txs().await.len();
    let mut completions = state.send_tx_completed.subscribe();
    client
        .cancel_all_orders(CancelAllOrders::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            eth_perp_id(),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();
    await_send_tx_count(&state, baseline + expected_sizes.len()).await;
    await_send_tx_completions(&mut completions, expected_sizes.len()).await;
    let frames = state.send_txs().await;
    let batches: Vec<_> = frames[baseline..].iter().map(batch_cancel_infos).collect();
    assert_eq!(
        batches.iter().map(Vec::len).collect::<Vec<_>>(),
        expected_sizes
    );
    let infos: Vec<_> = batches.into_iter().flatten().collect();
    let mut indices: Vec<_> = infos
        .iter()
        .map(|info| info["Index"].as_u64().unwrap())
        .collect();
    indices.sort_unstable();
    assert_eq!(
        indices,
        (0..count)
            .map(|i| 281_476_929_510_400_u64 + i as u64)
            .collect::<Vec<_>>()
    );

    for pair in infos.windows(2) {
        assert_eq!(
            pair[1]["Nonce"].as_i64().unwrap(),
            pair[0]["Nonce"].as_i64().unwrap() + 1
        );
    }

    assert!(
        next_order_event(&mut rx, Duration::from_millis(50))
            .await
            .is_none()
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::delayed_ack(0)]
#[case::lost_ack(1)]
#[case::lost_acks_recover_from_venue(2)]
#[tokio::test(flavor = "multi_thread")]
async fn test_cancel_all_orders_retain_unsigned_after_ack_gap(#[case] lost_acks: usize) {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.unwrap();

    for i in 0..45 {
        seed_open_order(
            &client,
            &cache,
            &state,
            &mut rx,
            &format!("O-ACK-GAP-{i}"),
            &format!("{}", 281_476_929_511_000_u64 + i),
        )
        .await;
    }

    let baseline = state.send_txs().await.len();
    let mut completions = state.send_tx_completed.subscribe();
    *state.next_send_tx_ack.lock().await = Some(Value::Null);
    client
        .cancel_all_orders(CancelAllOrders::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            eth_perp_id(),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();
    await_send_tx_count(&state, baseline + 1).await;
    await_send_tx_completions(&mut completions, 1).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(250), completions.recv())
            .await
            .is_err(),
        "unsigned cancellations must wait for the missing acknowledgement"
    );
    let frames = state.send_txs().await;
    assert_eq!(frames.len(), baseline + 1);
    let first = &frames[baseline];

    if lost_acks == 2 {
        *state.next_send_tx_ack.lock().await = Some(Value::Null);
        wait_until_async(
            || {
                let state = state.clone();
                async move { state.send_txs().await.len() == baseline + 2 }
            },
            Duration::from_secs(15),
        )
        .await;

        let nonce = batch_cancel_infos(first)[0]["Nonce"].as_i64().unwrap();
        state.next_nonce.store(nonce + 16, Ordering::Release);
    } else if lost_acks == 0 {
        state.push_frame(&json!({"type":"jsonapi/sendtxbatch", "id":first["data"]["id"],
            "code":200, "tx_hash":batch_cancel_infos(first).iter().map(|info| cancel_tx_hash(info, state.chain_id.load(Ordering::Relaxed))).collect::<Vec<_>>()}));
    }

    wait_until_async(
        || {
            let state = state.clone();
            async move {
                state.send_txs().await[baseline..]
                    .iter()
                    .map(|frame| batch_cancel_infos(frame).len())
                    .sum::<usize>()
                    == 45
            }
        },
        Duration::from_secs(25),
    )
    .await;

    let frames = state.send_txs().await;
    let mut indices: Vec<_> = frames[baseline..]
        .iter()
        .flat_map(batch_cancel_infos)
        .map(|info| info["Index"].as_u64().unwrap())
        .collect();
    indices.sort_unstable();
    let infos: Vec<_> = frames[baseline..]
        .iter()
        .flat_map(batch_cancel_infos)
        .collect();

    for pair in infos.windows(2) {
        assert_eq!(
            pair[1]["Nonce"].as_i64().unwrap(),
            pair[0]["Nonce"].as_i64().unwrap() + 1
        );
    }

    client.disconnect().await.unwrap();
    assert_eq!(
        indices,
        (0..45)
            .map(|i| 281_476_929_511_000_u64 + i)
            .collect::<Vec<_>>()
    );
}

#[rstest]
#[case::completed(false)]
#[case::disconnect_while_queued(true)]
#[tokio::test(flavor = "multi_thread")]
async fn test_cancel_all_orders_retain_unsigned_concurrent_sides(#[case] disconnect: bool) {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.unwrap();

    for i in 0..30 {
        let order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(trader_id())
            .strategy_id(strategy_id())
            .instrument_id(eth_perp_id())
            .client_order_id(ClientOrderId::from(format!("O-CONCURRENT-{i}")))
            .side(if i < 15 {
                OrderSide::Buy
            } else {
                OrderSide::Sell
            })
            .quantity(Quantity::from("0.0050"))
            .price(Price::from("2361.31"))
            .build();

        seed_open_order_from_order(
            &client,
            &cache,
            &state,
            &mut rx,
            order,
            &format!("{}", 281_476_929_512_000_u64 + i),
        )
        .await;
    }

    let baseline = state.send_txs().await.len();
    let mut completions = state.send_tx_completed.subscribe();
    *state.next_send_tx_ack.lock().await = Some(Value::Null);

    for side in [OrderSide::Buy, OrderSide::Sell] {
        client
            .cancel_all_orders(CancelAllOrders::new(
                trader_id(),
                Some(client_id()),
                strategy_id(),
                eth_perp_id(),
                Some(side),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap();
    }

    await_send_tx_count(&state, baseline + 2).await;
    await_send_tx_completions(&mut completions, 2).await;

    if disconnect {
        client.disconnect().await.unwrap();
        await_connection_count(&state, 0).await;
        let frames = state.send_txs().await;
        let sent = frames[baseline..]
            .iter()
            .map(|frame| batch_cancel_infos(frame).len())
            .sum::<usize>();
        assert!(sent < 30, "disconnect must exercise queued cancellations");
        return;
    }

    let frames = state.send_txs().await;
    let first = &frames[baseline];
    state.push_frame(&json!({"type":"jsonapi/sendtxbatch", "id":first["data"]["id"],
        "code":200, "tx_hash":batch_cancel_infos(first).iter().map(|info| cancel_tx_hash(info, state.chain_id.load(Ordering::Relaxed))).collect::<Vec<_>>()}));
    wait_until_async(
        || {
            let state = state.clone();
            async move {
                state.send_txs().await[baseline..]
                    .iter()
                    .map(|frame| batch_cancel_infos(frame).len())
                    .sum::<usize>()
                    == 30
            }
        },
        Duration::from_secs(5),
    )
    .await;

    let frames = state.send_txs().await;
    let mut indices: Vec<_> = frames[baseline..]
        .iter()
        .flat_map(batch_cancel_infos)
        .map(|info| info["Index"].as_u64().unwrap())
        .collect();
    indices.sort_unstable();
    client.disconnect().await.unwrap();
    assert_eq!(
        indices,
        (0..30)
            .map(|i| 281_476_929_512_000_u64 + i)
            .collect::<Vec<_>>()
    );
}

#[rstest]
#[case::buy(Some(OrderSide::Buy), vec![0, 2])]
#[case::sell(Some(OrderSide::Sell), vec![1, 3])]
#[case::unsided(None, vec![0, 1, 2, 3])]
#[tokio::test(flavor = "multi_thread")]
async fn test_cancel_all_orders_side_selection_shares_transport_batch(
    #[case] side: Option<OrderSide>,
    #[case] selected: Vec<u64>,
) {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.unwrap();

    for (i, (owner, order_side)) in [
        ("OWNER-001", OrderSide::Buy),
        ("OWNER-001", OrderSide::Sell),
        ("OWNER-002", OrderSide::Buy),
        ("OWNER-002", OrderSide::Sell),
    ]
    .into_iter()
    .enumerate()
    {
        let order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(trader_id())
            .strategy_id(StrategyId::from(owner))
            .instrument_id(eth_perp_id())
            .client_order_id(ClientOrderId::from(format!("O-SIDE-{i}")))
            .side(order_side)
            .quantity(Quantity::from("0.0050"))
            .price(Price::from("2361.31"))
            .build();
        seed_open_order_from_order(
            &client,
            &cache,
            &state,
            &mut rx,
            order,
            &format!("{}", 281_476_929_510_500_u64 + i as u64),
        )
        .await;
    }

    let baseline = state.send_txs().await.len();
    client
        .cancel_all_orders(CancelAllOrders::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            eth_perp_id(),
            side,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();
    await_send_tx_count(&state, baseline + 1).await;
    let frames = state.send_txs().await;
    assert_eq!(frames.len(), baseline + 1);
    let infos = batch_cancel_infos(&frames[baseline]);
    let mut indices: Vec<_> = infos
        .iter()
        .map(|info| info["Index"].as_u64().unwrap())
        .collect();
    indices.sort_unstable();
    assert_eq!(
        indices,
        selected
            .iter()
            .map(|i| 281_476_929_510_500_u64 + i)
            .collect::<Vec<_>>()
    );
    assert!(
        next_order_event(&mut rx, Duration::from_millis(50))
            .await
            .is_none()
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_reconnect_replays_and_immediately_refreshes_authenticated_subscriptions() {
    // The WS layer auto-reconnects on a server-initiated close. After the
    // reconnect the 5 account-stream subscribes must replay with their
    // auth token; otherwise the typed execution stream would silently
    // drop. The data-client variant of this test pins the public-channel
    // replay; this pins the authenticated path.
    let (addr, state) = start_server().await;
    let (mut client, _rx, cache) = build_client(addr);
    client.connect().await.expect("connect");
    await_subscribe_count(&state, 5).await;
    state.subscribe_ack_delay_ms.store(100, Ordering::Relaxed);

    // Arm the server-side close. The next inbound frame from the client
    // closes the socket; we then send a no-op cancel to fire that frame.
    // Reconnect first replays the five tracked subscriptions, then notifies
    // the auth task to mint a fresh token and re-subscribe immediately.
    state.close_after_next_frame.store(true, Ordering::Relaxed);
    let order = make_limit_order(
        "O-RECONNECT-TICKLE",
        OrderSide::Buy,
        Quantity::from("0.0050"),
        Price::from("2361.31"),
        TimeInForce::Gtc,
        false,
        false,
    );
    let client_order_id = order.client_order_id();
    cache_order(&cache, order);
    let _ = client.cancel_order(CancelOrder::new(
        trader_id(),
        Some(client_id()),
        strategy_id(),
        eth_perp_id(),
        client_order_id,
        Some(VenueOrderId::from("1")),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    ));

    wait_until_async(
        || {
            let state = Arc::clone(&state);
            async move {
                let subs = state.subscribes.lock().await;
                [
                    "account_all_orders",
                    "account_all_trades",
                    "account_all_positions",
                    "account_all_assets",
                    "user_stats",
                ]
                .iter()
                .all(|prefix| {
                    subs.iter()
                        .filter(|s| s["channel"].as_str().unwrap_or("").starts_with(prefix))
                        .count()
                        >= 3
                })
            }
        },
        Duration::from_secs(10),
    )
    .await;

    let subs = state.subscribes().await;
    for prefix in [
        "account_all_orders",
        "account_all_trades",
        "account_all_positions",
        "account_all_assets",
        "user_stats",
    ] {
        let channel_subs = subs
            .iter()
            .filter(|sub| {
                sub["channel"]
                    .as_str()
                    .is_some_and(|channel| channel.starts_with(prefix))
            })
            .collect::<Vec<_>>();

        assert!(
            channel_subs.len() >= 3,
            "expected three subscribes for {prefix}, received {channel_subs:?}",
        );
        let initial_auth = channel_subs[0]["auth"]
            .as_str()
            .expect("initial account subscribe must carry auth");
        let replay_auth = channel_subs[1]["auth"]
            .as_str()
            .expect("replayed account subscribe must carry auth");
        let refreshed_auth = channel_subs[2]["auth"]
            .as_str()
            .expect("refreshed account subscribe must carry auth");
        assert_eq!(
            replay_auth, initial_auth,
            "{prefix} reconnect replay must use the stored token",
        );
        assert_ne!(
            refreshed_auth, replay_auth,
            "{prefix} auth refresh must be venue-visible",
        );
    }

    client.disconnect().await.expect("disconnect");
}

fn http_orders_payload(orders: &[Value], next_cursor: Option<&str>) -> Value {
    json!({
        "code": 200,
        "next_cursor": next_cursor,
        "orders": orders,
    })
}

pub(super) fn http_order_fixture(
    order_id: &str,
    client_order_id: &str,
    status: &str,
    filled_base: &str,
) -> Value {
    json!({
        "order_index": order_id.parse::<i64>().unwrap(),
        "client_order_index": client_order_id.parse::<i64>().unwrap_or(0),
        "order_id": order_id,
        "client_order_id": client_order_id,
        "market_index": 0,
        "owner_account_index": TEST_ACCOUNT_INDEX as i64,
        "initial_base_amount": "0.0050",
        "price": "2361.31",
        "nonce": 100,
        "remaining_base_amount": "0.0050",
        "is_ask": false,
        "base_size": 50,
        "base_price": 236_131,
        "filled_base_amount": filled_base,
        "filled_quote_amount": "0.000000",
        "side": "buy",
        "type": "limit",
        "time_in_force": "good-till-time",
        "reduce_only": false,
        "trigger_price": "0.00",
        "order_expiry": 1_780_360_584_479_i64,
        "status": status,
        "trigger_status": "na",
        "trigger_time": 0,
        "parent_order_index": 0,
        "parent_order_id": "0",
        "to_trigger_order_id_0": "0",
        "to_trigger_order_id_1": "0",
        "to_cancel_order_id_0": "0",
        "integrator_fee_collector_index": "0",
        "integrator_taker_fee": "0",
        "integrator_maker_fee": "0",
        "block_height": 227_535_532,
        "timestamp": 1_777_941_383_576_i64,
        "created_at": 1_777_941_383_576_i64,
        "updated_at": 1_777_941_383_576_i64,
        "transaction_time": 1_777_941_383_576_735_i64,
    })
}

pub(super) fn http_trade_fixture(trade_id: i64, bid_client_id: i64) -> Value {
    json!({
        "trade_id": trade_id,
        "trade_id_str": trade_id.to_string(),
        "tx_hash": "000000128b1ee814",
        "type": "trade",
        "market_id": 0,
        "size": "0.1336",
        "price": "2352.73",
        "usd_amount": "314.324728",
        "ask_id": 281_476_929_510_102_i64,
        "ask_id_str": "281476929510102",
        "bid_id": 562_947_905_631_053_i64,
        "bid_id_str": "562947905631053",
        "ask_client_id": 0,
        "ask_client_id_str": "0",
        "bid_client_id": bid_client_id,
        "bid_client_id_str": bid_client_id.to_string(),
        "ask_account_id": 91249,
        "bid_account_id": TEST_ACCOUNT_INDEX as i64,
        "is_maker_ask": true,
        "block_height": 227_535_535,
        "timestamp": 1_777_941_384_181_i64,
        "taker_fee": 196,
        "maker_fee": 28,
        "transaction_time": 1_777_941_384_181_586_i64,
    })
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_mass_status_fans_out_active_inactive_position_and_trades() {
    let (addr, state) = start_server().await;
    let (mut client, _rx, _cache) = build_client(addr);
    client.connect().await.expect("connect");
    await_subscribe_count(&state, 4).await;

    // Drive the account-active market set so the fan-out actually hits the
    // active / inactive endpoints. The consumption loop notes a market whenever
    // an account_all_* frame mentions it; the position fixture exists in
    // test_data and carries market_id=0, matching our test instrument.
    state.push_frame(&load_json("ws_account_all_positions_update.json"));

    wait_until_async(
        || {
            let client = &client;
            async move {
                !client
                    .generate_position_status_reports(&GeneratePositionStatusReports::new(
                        UUID4::new(),
                        UnixNanos::default(),
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                    ))
                    .await
                    .unwrap_or_default()
                    .is_empty()
            }
        },
        Duration::from_secs(5),
    )
    .await;

    // Install REST overrides for the fan-out.
    let expiry_ms = 1_780_360_584_479_i64;
    let mut active_order = http_order_fixture("281476929510200", "1001", "open", "0.0000");
    active_order["time_in_force"] = json!("post-only");
    active_order["order_expiry"] = json!(expiry_ms);
    let mut inactive_order = http_order_fixture("281476929510201", "1002", "canceled", "0.0050");
    inactive_order["time_in_force"] = json!("post-only");
    inactive_order["order_expiry"] = json!(expiry_ms);

    *state.active_orders_response.lock().await = Some(http_orders_payload(&[active_order], None));
    *state.inactive_orders_response.lock().await =
        Some(http_orders_payload(&[inactive_order], None));
    *state.trades_response.lock().await = Some(json!({"code":200,"trades":[]}));

    // `lookback_mins=None` so the inactive-orders timestamp filter is a
    // pass-through; otherwise the fixture's fixed `ts_last` could fall
    // outside the lookback window depending on wall-clock at test time.
    let mass = client
        .generate_mass_status(None)
        .await
        .expect("mass status")
        .expect("Some(mass_status)");

    assert!(
        state.active_orders_calls.load(Ordering::Relaxed) >= 1,
        "active orders endpoint should fan out",
    );
    assert!(
        state.inactive_orders_calls.load(Ordering::Relaxed) >= 1,
        "inactive orders endpoint should fan out",
    );
    assert!(
        state.trades_calls.load(Ordering::Relaxed) >= 1,
        "trades endpoint should fan out",
    );

    let order_reports = mass.order_reports();
    let active_report = order_reports
        .values()
        .find(|report| report.order_status == OrderStatus::Accepted)
        .expect("active order should appear as Accepted in mass status");
    let terminal_report = order_reports
        .values()
        .find(|report| report.order_status == OrderStatus::Canceled)
        .expect("inactive order should appear as Canceled in mass status");
    let expected_expiry = Some(UnixNanos::from(expiry_ms as u64 * 1_000_000));

    for report in [active_report, terminal_report] {
        assert_eq!(report.time_in_force, TimeInForce::Gtd);
        assert_eq!(report.expire_time, expected_expiry);
        assert!(report.post_only);
    }

    let positions = mass.position_reports();
    assert_eq!(positions.len(), 1);
    assert!(positions.contains_key(&eth_perp_id()));

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case::active_time_in_force(true, "time_in_force", "Unknown")]
#[case::active_unfamiliar_time_in_force(true, "time_in_force", "future-tif")]
#[case::active_order_type(true, "type", "future-type")]
#[case::active_status(true, "status", "future-status")]
#[case::inactive_time_in_force(false, "time_in_force", "Unknown")]
#[case::inactive_unfamiliar_time_in_force(false, "time_in_force", "future-tif")]
#[case::inactive_order_type(false, "type", "future-type")]
#[case::inactive_status(false, "status", "future-status")]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_mass_status_keeps_siblings_of_unmapped_classification(
    #[case] unmapped_is_active: bool,
    #[case] field: &str,
    #[case] value: &str,
) {
    let (addr, state) = start_server().await;
    let (mut client, _rx, _cache) = build_client(addr);
    client.connect().await.expect("connect");
    await_subscribe_count(&state, 4).await;
    let healthy_active = http_order_fixture("281476929510200", "1001", "open", "0.0000");
    let healthy_inactive = http_order_fixture("281476929510202", "1003", "canceled", "0.0000");

    let mut unmapped = if unmapped_is_active {
        http_order_fixture("281476929510201", "1002", "open", "0.0000")
    } else {
        http_order_fixture("281476929510201", "1002", "canceled", "0.0000")
    };

    unmapped[field] = json!(value);

    let (active, inactive) = if unmapped_is_active {
        (vec![unmapped, healthy_active], vec![healthy_inactive])
    } else {
        (vec![healthy_active], vec![unmapped, healthy_inactive])
    };

    *state.active_orders_response.lock().await = Some(http_orders_payload(&active, None));
    *state.inactive_orders_response.lock().await = Some(http_orders_payload(&inactive, None));
    *state.trades_response.lock().await = Some(json!({"code":200,"trades":[]}));

    let mass = client
        .generate_mass_status(None)
        .await
        .expect("mass status")
        .expect("Some(mass_status)");

    let order_reports = mass.order_reports();
    let active_report = &order_reports[&VenueOrderId::from("281476929510200")];
    assert_eq!(active_report.order_status, OrderStatus::Accepted);
    assert_eq!(active_report.time_in_force, TimeInForce::Gtd);
    assert!(!order_reports.contains_key(&VenueOrderId::from("281476929510201")));
    assert_eq!(
        order_reports
            .get(&VenueOrderId::from("281476929510202"))
            .map(|report| report.order_status),
        (!unmapped_is_active).then_some(OrderStatus::Canceled),
    );

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_mass_status_seeds_market_fanout_from_inactive_orders() {
    let (addr, state) = start_server().await;
    let (mut client, _rx, _cache) = build_client(addr);
    client.connect().await.expect("connect");
    await_subscribe_count(&state, 4).await;

    *state.inactive_orders_response.lock().await = Some(http_orders_payload(
        &[http_order_fixture(
            "281476929510201",
            "1002",
            "canceled",
            "0.0050",
        )],
        None,
    ));
    *state.trades_response.lock().await = Some(json!({"code":200,"trades":[]}));

    let mass = client
        .generate_mass_status(None)
        .await
        .expect("mass status")
        .expect("Some(mass_status)");

    assert!(
        state.active_orders_calls.load(Ordering::Relaxed) >= 1,
        "active orders endpoint should fan out after active markets seeding",
    );
    assert!(
        state.inactive_orders_calls.load(Ordering::Relaxed) >= 2,
        "inactive orders should be used for seeding and per-market report fan-out",
    );

    let order_reports = mass.order_reports();
    assert!(
        order_reports
            .values()
            .any(|r| r.order_status == OrderStatus::Canceled),
        "inactive orders should seed active markets and appear in mass status: {order_reports:?}",
    );

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_order_reports_do_not_seed_market_after_end() {
    let (addr, state) = start_server().await;
    let (mut client, _rx, _cache) = build_client(addr);
    client.connect().await.unwrap();

    let end_ms = 1_700_000_001_500;
    let mut order = http_order_fixture("281476929510201", "1002", "canceled", "0.0000");
    order["updated_at"] = json!(end_ms + 1);
    *state.inactive_orders_unscoped_response.lock().await =
        Some(http_orders_payload(&[order], None));

    let reports = client
        .generate_order_status_reports(&GenerateOrderStatusReports::new(
            UUID4::new(),
            UnixNanos::default(),
            false,
            None,
            None,
            Some(UnixNanos::from_millis(end_ms)),
            None,
            None,
            None,
        ))
        .await
        .unwrap();
    client.disconnect().await.unwrap();

    assert!(reports.is_empty());
    assert_eq!(state.active_orders_calls.load(Ordering::Relaxed), 0);
    assert_eq!(state.inactive_orders_calls.load(Ordering::Relaxed), 1);
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_mass_status_restores_filled_orders_from_trade_market() {
    let (addr, state) = start_server().await;
    let (mut client, _rx, cache) = build_client(addr);
    client.connect().await.expect("connect");
    await_subscribe_count(&state, 4).await;

    let venue_order_id = VenueOrderId::from("562947905631053");
    let order = make_limit_order(
        "O-RESTORE-FILLED",
        OrderSide::Buy,
        Quantity::from("0.1336"),
        Price::from("2361.31"),
        TimeInForce::Gtc,
        false,
        false,
    );
    let (_, client_order_id) = cache_accepted_order(&cache, order, venue_order_id);
    let reused_venue_order_id = VenueOrderId::from("562947905631054");
    let reused_order = make_limit_order(
        "O-RESTORE-FILLED-REUSED",
        OrderSide::Buy,
        Quantity::from("0.1336"),
        Price::from("2361.31"),
        TimeInForce::Gtc,
        false,
        false,
    );
    let (_, reused_client_order_id) =
        cache_accepted_order(&cache, reused_order, reused_venue_order_id);

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time after epoch");
    let now_ms = now.as_millis() as i64;
    let now_secs = now.as_secs();
    let client_order_index = 42_i64;
    let mut filled_order = http_order_fixture(venue_order_id.as_str(), "42", "filled", "0.1336");
    filled_order["initial_base_amount"] = json!("0.1336");
    filled_order["remaining_base_amount"] = json!("0.0000");
    filled_order["timestamp"] = json!(now_secs as i64);
    filled_order["created_at"] = json!(now_secs as i64);
    filled_order["updated_at"] = json!(now_secs as i64);
    let mut reused_filled_order =
        http_order_fixture(reused_venue_order_id.as_str(), "42", "filled", "0.1336");
    reused_filled_order["initial_base_amount"] = json!("0.1336");
    reused_filled_order["remaining_base_amount"] = json!("0.0000");
    reused_filled_order["timestamp"] = json!(now_secs as i64);
    reused_filled_order["created_at"] = json!(now_secs as i64);
    reused_filled_order["updated_at"] = json!(now_secs as i64);
    let mut trade = http_trade_fixture(19_209_006_905, client_order_index);
    trade["timestamp"] = json!(now_ms);
    trade["transaction_time"] = json!(now_ms * 1_000);
    let mut reused_trade = http_trade_fixture(19_209_006_906, client_order_index);
    reused_trade["bid_id"] = json!(reused_venue_order_id.as_str().parse::<i64>().unwrap());
    reused_trade["bid_id_str"] = json!(reused_venue_order_id.as_str());
    reused_trade["timestamp"] = json!(now_ms);
    reused_trade["transaction_time"] = json!(now_ms * 1_000);

    *state.inactive_orders_unscoped_response.lock().await = Some(http_orders_payload(&[], None));
    *state.inactive_orders_response.lock().await = Some(http_orders_payload(
        &[filled_order, reused_filled_order],
        None,
    ));
    *state.trades_response.lock().await = Some(json!({"code":200,"trades":[trade, reused_trade]}));

    let mass = client
        .generate_mass_status(Some(60))
        .await
        .expect("mass status")
        .expect("Some(mass_status)");
    let order_reports = mass.order_reports();
    let order_report = order_reports
        .get(&venue_order_id)
        .expect("terminal order report");
    let fill_reports = mass.fill_reports();
    let fill_report = fill_reports
        .get(&venue_order_id)
        .and_then(|reports| reports.first())
        .expect("historical fill report");
    let reused_order_report = order_reports
        .get(&reused_venue_order_id)
        .expect("reused-index terminal order report");
    let reused_fill_report = fill_reports
        .get(&reused_venue_order_id)
        .and_then(|reports| reports.first())
        .expect("reused-index historical fill report");

    assert_eq!(state.active_orders_calls.load(Ordering::Relaxed), 1);
    assert_eq!(state.inactive_orders_calls.load(Ordering::Relaxed), 1);
    assert_eq!(state.trades_calls.load(Ordering::Relaxed), 1);
    assert_eq!(order_report.client_order_id, Some(client_order_id));
    assert_eq!(order_report.venue_order_id, venue_order_id);
    assert_eq!(order_report.order_side, Some(OrderSide::Buy));
    assert_eq!(order_report.order_type, OrderType::Limit);
    assert_eq!(order_report.order_status, OrderStatus::Filled);
    assert_eq!(order_report.quantity, Quantity::from("0.1336"));
    assert_eq!(order_report.filled_qty, Quantity::from("0.1336"));
    assert_eq!(order_report.price, Some(Price::from("2361.31")));
    assert_eq!(
        order_report.ts_accepted,
        UnixNanos::from(now_secs * 1_000_000_000),
    );
    assert_eq!(
        order_report.ts_last,
        UnixNanos::from(now_secs * 1_000_000_000),
    );
    assert_eq!(fill_report.client_order_id, Some(client_order_id));
    assert_eq!(fill_report.venue_order_id, venue_order_id);
    assert_eq!(fill_report.order_side, OrderSide::Buy);
    assert_eq!(fill_report.last_qty, Quantity::from("0.1336"));
    assert_eq!(fill_report.last_px, Price::from("2352.73"));
    assert_eq!(fill_report.commission, Money::from("0.06160765 USDC"));
    assert_eq!(
        reused_order_report.client_order_id,
        Some(reused_client_order_id),
    );
    assert_eq!(reused_order_report.venue_order_id, reused_venue_order_id);
    assert_eq!(
        reused_fill_report.client_order_id,
        Some(reused_client_order_id),
    );
    assert_eq!(reused_fill_report.venue_order_id, reused_venue_order_id);

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case::complete(true)]
#[case::missing_terminal_order(false)]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_bounded_mass_status_reports_snapshot_contract(
    #[case] terminal_order_available: bool,
) {
    let (addr, state) = start_server().await;
    let (mut client, _rx, _cache) = build_client(addr);
    client.connect().await.expect("connect");

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time after epoch");
    let now_ms = now.as_millis() as i64;
    let now_secs = now.as_secs() as i64;
    let venue_order_id = VenueOrderId::from("562947905631059");
    let trade_id = TradeId::from("19209006929");
    let mut closing_order = http_order_fixture(venue_order_id.as_str(), "49", "filled", "0.1336");
    closing_order["initial_base_amount"] = json!("0.1336");
    closing_order["remaining_base_amount"] = json!("0.0000");
    closing_order["is_ask"] = json!(true);
    closing_order["side"] = json!("sell");
    closing_order["reduce_only"] = json!(true);
    closing_order["timestamp"] = json!(now_secs);
    closing_order["created_at"] = json!(now_secs);
    closing_order["updated_at"] = json!(now_secs);

    let terminal_orders = if terminal_order_available {
        vec![closing_order]
    } else {
        vec![]
    };

    *state.inactive_orders_unscoped_response.lock().await =
        Some(http_orders_payload(&terminal_orders, None));
    *state.inactive_orders_response.lock().await =
        Some(http_orders_payload(&terminal_orders, None));

    let mut closing_trade = http_trade_fixture(19_209_006_929, 49);
    closing_trade["ask_id"] = json!(venue_order_id.as_str().parse::<i64>().unwrap());
    closing_trade["ask_id_str"] = json!(venue_order_id.as_str());
    closing_trade["ask_client_id"] = json!(49);
    closing_trade["ask_client_id_str"] = json!("49");
    closing_trade["ask_account_id"] = json!(TEST_ACCOUNT_INDEX as i64);
    closing_trade["bid_account_id"] = json!(TEST_ACCOUNT_INDEX as i64 + 1);
    closing_trade["timestamp"] = json!(now_ms);
    closing_trade["transaction_time"] = json!(now_ms * 1_000);

    // A trade older than the lookback start proves the venue served the whole
    // requested window; the client filters it out of the report set.
    let pre_window_ms = now_ms - 2 * 60 * 60 * 1_000;
    let mut pre_window_trade = closing_trade.clone();
    pre_window_trade["trade_id"] = json!(19_209_006_928_i64);
    pre_window_trade["trade_id_str"] = json!("19209006928");
    pre_window_trade["timestamp"] = json!(pre_window_ms);
    pre_window_trade["transaction_time"] = json!(pre_window_ms * 1_000);
    *state.trades_response.lock().await =
        Some(json!({"code":200,"trades":[closing_trade, pre_window_trade]}));

    let mass_status = client
        .generate_mass_status(Some(60))
        .await
        .expect("mass status")
        .expect("mass status available");
    let expected_start = UnixNanos::from_seconds(mass_status.ts_init.as_seconds() - 3_600);
    let order_reports = mass_status.order_reports();
    let fill_reports = mass_status.fill_reports();
    let position_reports = mass_status.position_reports();

    assert_eq!(mass_status.lookback_start(), Some(expected_start));
    assert_eq!(mass_status.reports_complete(), terminal_order_available);
    assert_eq!(order_reports.len(), usize::from(terminal_order_available));
    assert_eq!(fill_reports.len(), 1);
    assert_eq!(position_reports.len(), 1);
    let fill_report = &fill_reports[&venue_order_id][0];
    let position_report = &position_reports[&eth_perp_id()][0];

    if terminal_order_available {
        let order_report = order_reports
            .get(&venue_order_id)
            .expect("closing order report");
        assert_eq!(order_report.order_status, OrderStatus::Filled);
        assert_eq!(order_report.order_side, Some(OrderSide::Sell));
        assert!(order_report.reduce_only);
    }

    assert_eq!(fill_report.trade_id, trade_id);
    assert_eq!(fill_report.order_side, OrderSide::Sell);
    assert_eq!(position_report.position_side, PositionSide::Flat);
    assert_eq!(position_report.quantity, Quantity::zero(4));
    assert_eq!(position_report.signed_decimal_qty, Decimal::ZERO);
    assert_eq!(position_report.venue_position_id, None);

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_bounded_mass_status_marks_truncated_trade_history_incomplete() {
    let (addr, state) = start_server().await;
    let (mut client, _rx, _cache) = build_client(addr);
    client.connect().await.expect("connect");

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time after epoch");
    let now_ms = now.as_millis() as i64;
    let now_secs = now.as_secs() as i64;
    let venue_order_id = VenueOrderId::from("562947905631061");
    let mut closing_order = http_order_fixture(venue_order_id.as_str(), "51", "filled", "0.1336");
    closing_order["initial_base_amount"] = json!("0.1336");
    closing_order["remaining_base_amount"] = json!("0.0000");
    closing_order["is_ask"] = json!(true);
    closing_order["side"] = json!("sell");
    closing_order["reduce_only"] = json!(true);
    closing_order["timestamp"] = json!(now_secs);
    closing_order["created_at"] = json!(now_secs);
    closing_order["updated_at"] = json!(now_secs);
    *state.inactive_orders_unscoped_response.lock().await =
        Some(http_orders_payload(&[closing_order.clone()], None));
    *state.inactive_orders_response.lock().await =
        Some(http_orders_payload(&[closing_order], None));

    let mut closing_trade = http_trade_fixture(19_209_006_931, 51);
    closing_trade["ask_id"] = json!(venue_order_id.as_str().parse::<i64>().unwrap());
    closing_trade["ask_id_str"] = json!(venue_order_id.as_str());
    closing_trade["ask_client_id"] = json!(51);
    closing_trade["ask_client_id_str"] = json!("51");
    closing_trade["ask_account_id"] = json!(TEST_ACCOUNT_INDEX as i64);
    closing_trade["bid_account_id"] = json!(TEST_ACCOUNT_INDEX as i64 + 1);
    closing_trade["timestamp"] = json!(now_ms);
    closing_trade["transaction_time"] = json!(now_ms * 1_000);

    // Retained trade history ends inside the lookback: the venue offers no
    // further cursor while its oldest served trade is still newer than the
    // requested start.
    let retained_edge_ms = now_ms - 30 * 60 * 1_000;
    let mut retained_edge_trade = closing_trade.clone();
    retained_edge_trade["trade_id"] = json!(19_209_006_932_i64);
    retained_edge_trade["trade_id_str"] = json!("19209006932");
    retained_edge_trade["timestamp"] = json!(retained_edge_ms);
    retained_edge_trade["transaction_time"] = json!(retained_edge_ms * 1_000);
    state.trades_responses.lock().await.extend([
        json!({"code":200,"trades":[closing_trade],"next_cursor":"retained-tail"}),
        json!({"code":200,"trades":[retained_edge_trade]}),
    ]);

    let mass_status = client
        .generate_mass_status(Some(60))
        .await
        .expect("mass status")
        .expect("mass status available");
    let order_reports = mass_status.order_reports();
    let fill_reports = mass_status.fill_reports();
    let venue_fills = &fill_reports[&venue_order_id];

    assert!(mass_status.lookback_start().is_some());
    assert!(!mass_status.reports_complete());
    assert_eq!(state.trades_calls.load(Ordering::Relaxed), 2);
    assert_eq!(order_reports.len(), 1);
    assert_eq!(
        order_reports[&venue_order_id].order_status,
        OrderStatus::Filled,
    );
    assert_eq!(fill_reports.len(), 1);
    assert_eq!(venue_fills.len(), 2);
    assert_eq!(venue_fills[0].trade_id, TradeId::from("19209006931"));
    assert_eq!(venue_fills[1].trade_id, TradeId::from("19209006932"));
    assert_eq!(mass_status.position_reports().len(), 1);

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_unbounded_mass_status_stays_complete_when_trade_cursor_exhausts() {
    let (addr, state) = start_server().await;
    let (mut client, _rx, _cache) = build_client(addr);
    client.connect().await.expect("connect");

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time after epoch");
    let now_ms = now.as_millis() as i64;
    let now_secs = now.as_secs() as i64;
    let venue_order_id = VenueOrderId::from("562947905631062");
    let mut closing_order = http_order_fixture(venue_order_id.as_str(), "52", "filled", "0.1336");
    closing_order["initial_base_amount"] = json!("0.1336");
    closing_order["remaining_base_amount"] = json!("0.0000");
    closing_order["is_ask"] = json!(true);
    closing_order["side"] = json!("sell");
    closing_order["reduce_only"] = json!(true);
    closing_order["timestamp"] = json!(now_secs);
    closing_order["created_at"] = json!(now_secs);
    closing_order["updated_at"] = json!(now_secs);
    *state.inactive_orders_unscoped_response.lock().await =
        Some(http_orders_payload(&[closing_order.clone()], None));
    *state.inactive_orders_response.lock().await =
        Some(http_orders_payload(&[closing_order], None));

    let mut closing_trade = http_trade_fixture(19_209_006_933, 52);
    closing_trade["ask_id"] = json!(venue_order_id.as_str().parse::<i64>().unwrap());
    closing_trade["ask_id_str"] = json!(venue_order_id.as_str());
    closing_trade["ask_client_id"] = json!(52);
    closing_trade["ask_client_id_str"] = json!("52");
    closing_trade["ask_account_id"] = json!(TEST_ACCOUNT_INDEX as i64);
    closing_trade["bid_account_id"] = json!(TEST_ACCOUNT_INDEX as i64 + 1);
    closing_trade["timestamp"] = json!(now_ms);
    closing_trade["transaction_time"] = json!(now_ms * 1_000);

    // An unbounded request asks for whatever the venue retains, so exhausting
    // the trade cursor leaves no window uncovered.
    *state.trades_response.lock().await = Some(json!({"code":200,"trades":[closing_trade]}));

    let mass_status = client
        .generate_mass_status(None)
        .await
        .expect("mass status")
        .expect("mass status available");

    assert_eq!(mass_status.lookback_start(), None);
    assert!(mass_status.reports_complete());
    assert_eq!(state.trades_calls.load(Ordering::Relaxed), 1);
    assert_eq!(mass_status.order_reports().len(), 1);
    assert_eq!(
        mass_status.order_reports()[&venue_order_id].order_status,
        OrderStatus::Filled,
    );
    assert_eq!(mass_status.fill_reports().len(), 1);
    assert_eq!(
        mass_status.fill_reports()[&venue_order_id][0].trade_id,
        TradeId::from("19209006933"),
    );

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_bounded_mass_status_stays_complete_when_no_trades_served() {
    let (addr, state) = start_server().await;
    let (mut client, _rx, _cache) = build_client(addr);
    client.connect().await.expect("connect");

    // An account with no retained trades has no history the venue could have
    // truncated, so the bounded window is covered.
    *state.inactive_orders_unscoped_response.lock().await = Some(http_orders_payload(&[], None));
    *state.inactive_orders_response.lock().await = Some(http_orders_payload(&[], None));
    *state.trades_response.lock().await = Some(json!({"code":200,"trades":[]}));

    let mass_status = client
        .generate_mass_status(Some(60))
        .await
        .expect("mass status")
        .expect("mass status available");

    assert!(mass_status.lookback_start().is_some());
    assert!(mass_status.reports_complete());
    assert_eq!(state.trades_calls.load(Ordering::Relaxed), 1);
    assert_eq!(mass_status.order_reports().len(), 0);
    assert_eq!(mass_status.fill_reports().len(), 0);
    assert_eq!(mass_status.position_reports().len(), 0);

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_bounded_mass_status_rejects_skipped_position_row() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, _cache) = build_client(addr);
    client.connect().await.expect("connect");
    await_subscribe_count(&state, 4).await;

    let mut invalid_snapshot = load_json("ws_account_all_positions_update.json");
    invalid_snapshot["type"] = json!("subscribed/account_all_positions");
    invalid_snapshot["positions"]["0"]["position"] = json!("-1.5000");
    state.push_frame(&invalid_snapshot);

    let unexpected_position = next_event_matching(&mut rx, Duration::from_millis(250), |event| {
        matches!(
            event,
            ExecutionEvent::Report(ExecutionReport::Position(report))
                if report.instrument_id == eth_perp_id()
        )
    })
    .await;

    assert!(
        unexpected_position.is_none(),
        "invalid snapshot row must not emit a position report: {unexpected_position:?}",
    );

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time after epoch");
    let now_ms = now.as_millis() as i64;
    let now_secs = now.as_secs() as i64;
    let venue_order_id = VenueOrderId::from("562947905631060");
    let trade_id = TradeId::from("19209006930");
    let mut closing_order = http_order_fixture(venue_order_id.as_str(), "50", "filled", "0.1336");
    closing_order["initial_base_amount"] = json!("0.1336");
    closing_order["remaining_base_amount"] = json!("0.0000");
    closing_order["is_ask"] = json!(true);
    closing_order["side"] = json!("sell");
    closing_order["reduce_only"] = json!(true);
    closing_order["timestamp"] = json!(now_secs);
    closing_order["created_at"] = json!(now_secs);
    closing_order["updated_at"] = json!(now_secs);
    *state.inactive_orders_unscoped_response.lock().await =
        Some(http_orders_payload(&[closing_order.clone()], None));
    *state.inactive_orders_response.lock().await =
        Some(http_orders_payload(&[closing_order], None));

    let mut closing_trade = http_trade_fixture(19_209_006_930, 50);
    closing_trade["ask_id"] = json!(venue_order_id.as_str().parse::<i64>().unwrap());
    closing_trade["ask_id_str"] = json!(venue_order_id.as_str());
    closing_trade["ask_client_id"] = json!(50);
    closing_trade["ask_client_id_str"] = json!("50");
    closing_trade["ask_account_id"] = json!(TEST_ACCOUNT_INDEX as i64);
    closing_trade["bid_account_id"] = json!(TEST_ACCOUNT_INDEX as i64 + 1);
    closing_trade["timestamp"] = json!(now_ms);
    closing_trade["transaction_time"] = json!(now_ms * 1_000);
    *state.trades_response.lock().await = Some(json!({"code":200,"trades":[closing_trade]}));

    let mass_status = client
        .generate_mass_status(Some(60))
        .await
        .expect("mass status")
        .expect("mass status available");
    let order_reports = mass_status.order_reports();
    let fill_reports = mass_status.fill_reports();
    let position_reports = mass_status.position_reports();

    assert!(mass_status.lookback_start().is_some());
    assert!(!mass_status.reports_complete());
    assert_eq!(order_reports.len(), 1);
    assert_eq!(
        order_reports[&venue_order_id].order_status,
        OrderStatus::Filled
    );
    assert_eq!(fill_reports.len(), 1);
    assert_eq!(fill_reports[&venue_order_id][0].trade_id, trade_id);
    assert!(position_reports.is_empty());

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_bounded_mass_status_keeps_active_orders_when_history_is_incomplete() {
    let (addr, state) = start_server().await;
    let (mut client, _rx, _cache) = build_client(addr);
    client.connect().await.expect("connect");
    await_subscribe_count(&state, 4).await;
    state.push_frame(&load_json("ws_account_all_positions_update.json"));
    wait_until_async(
        || {
            let client = &client;
            async move {
                client
                    .generate_position_status_reports(&GeneratePositionStatusReports::new(
                        UUID4::new(),
                        UnixNanos::default(),
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                    ))
                    .await
                    .is_ok_and(|reports| reports.len() == 1)
            }
        },
        Duration::from_secs(5),
    )
    .await;

    let venue_order_id = VenueOrderId::from("281476929510200");
    *state.active_orders_response.lock().await = Some(http_orders_payload(
        &[http_order_fixture(
            venue_order_id.as_str(),
            "1001",
            "open",
            "0.0000",
        )],
        None,
    ));
    *state.inactive_orders_response.lock().await = Some(http_orders_payload(&[], Some("stuck")));
    *state.trades_response.lock().await = Some(json!({"code":200,"trades":[]}));

    let mass_status = client
        .generate_mass_status(Some(60))
        .await
        .expect("mass status")
        .expect("mass status available");
    let order_reports = mass_status.order_reports();
    let order_report = order_reports
        .get(&venue_order_id)
        .unwrap_or_else(|| panic!("active order report missing from {order_reports:?}"));

    assert!(mass_status.lookback_start().is_some());
    assert!(!mass_status.reports_complete());
    assert_eq!(order_reports.len(), 1);
    assert_eq!(order_report.venue_order_id, venue_order_id);
    assert_eq!(order_report.order_status, OrderStatus::Accepted);
    assert_eq!(order_report.filled_qty, Quantity::zero(4));
    assert_eq!(mass_status.fill_reports().len(), 0);
    assert_eq!(mass_status.position_reports().len(), 1);
    assert_eq!(state.active_orders_calls.load(Ordering::Relaxed), 1);
    assert_eq!(state.inactive_orders_calls.load(Ordering::Relaxed), 2);

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_bounded_mass_status_keeps_active_orders_when_active_fetch_is_incomplete() {
    let (addr, state) = start_server().await;
    let (mut client, _rx, _cache) = build_client(addr);
    client.connect().await.expect("connect");
    await_subscribe_count(&state, 4).await;
    state.push_frame(&load_json("ws_account_all_positions_update.json"));
    wait_until_async(
        || {
            let client = &client;
            async move {
                client
                    .generate_position_status_reports(&GeneratePositionStatusReports::new(
                        UUID4::new(),
                        UnixNanos::default(),
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                    ))
                    .await
                    .is_ok_and(|reports| reports.len() == 1)
            }
        },
        Duration::from_secs(5),
    )
    .await;

    let venue_order_id = VenueOrderId::from("281476929510201");
    let valid_order = http_order_fixture(venue_order_id.as_str(), "1002", "open", "0.0000");
    let mut unmapped_order = http_order_fixture("281476929510202", "1003", "open", "0.0000");
    unmapped_order["market_index"] = json!(999);
    state.active_orders_responses.lock().await.extend([
        json!("invalid active-orders response"),
        http_orders_payload(&[valid_order, unmapped_order], None),
    ]);
    *state.inactive_orders_response.lock().await = Some(http_orders_payload(&[], None));
    *state.trades_response.lock().await = Some(json!({"code":200,"trades":[]}));

    let mass_status = client
        .generate_mass_status(Some(60))
        .await
        .expect("mass status")
        .expect("mass status available");
    let order_reports = mass_status.order_reports();
    let order_report = order_reports
        .get(&venue_order_id)
        .expect("active order report");

    assert!(mass_status.lookback_start().is_some());
    assert!(!mass_status.reports_complete());
    assert_eq!(order_reports.len(), 1);
    assert_eq!(order_report.venue_order_id, venue_order_id);
    assert_eq!(order_report.order_status, OrderStatus::Accepted);
    assert_eq!(order_report.filled_qty, Quantity::zero(4));
    assert_eq!(mass_status.fill_reports().len(), 0);
    assert_eq!(mass_status.position_reports().len(), 1);
    assert_eq!(state.active_orders_calls.load(Ordering::Relaxed), 2);
    assert_eq!(state.inactive_orders_calls.load(Ordering::Relaxed), 0);

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_mass_status_keeps_fill_market_orders_when_history_is_incomplete() {
    let (addr, state) = start_server().await;
    let (mut client, _rx, _cache) = build_client(addr);
    client.connect().await.expect("connect");
    await_subscribe_count(&state, 4).await;

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time after epoch");
    let now_ms = now.as_millis() as i64;
    let venue_order_id = VenueOrderId::from("562947905631053");
    let order = http_order_fixture(venue_order_id.as_str(), "1004", "open", "0.0000");
    let mut trade = http_trade_fixture(19_209_006_934, 1004);
    trade["timestamp"] = json!(now_ms);
    trade["transaction_time"] = json!(now_ms * 1_000);

    *state.inactive_orders_unscoped_response.lock().await = Some(http_orders_payload(&[], None));
    *state.active_orders_response.lock().await = Some(http_orders_payload(&[order], None));
    *state.inactive_orders_response.lock().await = Some(http_orders_payload(&[], Some("stuck")));
    *state.trades_response.lock().await = Some(json!({"code":200,"trades":[trade]}));

    let mass_status = client
        .generate_mass_status(Some(60))
        .await
        .expect("mass status")
        .expect("mass status available");
    let order_reports = mass_status.order_reports();
    let fill_reports = mass_status.fill_reports();
    let order_report = order_reports
        .get(&venue_order_id)
        .expect("partial fill-market order report");
    let fill_report = &fill_reports[&venue_order_id][0];

    assert!(!mass_status.reports_complete());
    assert_eq!(order_reports.len(), 1);
    assert_eq!(order_report.venue_order_id, venue_order_id);
    assert_eq!(order_report.order_status, OrderStatus::Accepted);
    assert_eq!(fill_report.venue_order_id, venue_order_id);
    assert_eq!(fill_report.client_order_id, order_report.client_order_id);
    assert_eq!(state.active_orders_calls.load(Ordering::Relaxed), 1);
    assert_eq!(state.inactive_orders_calls.load(Ordering::Relaxed), 2);

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_bounded_mass_status_marks_unmapped_fill_incomplete() {
    let (addr, state) = start_server().await;
    let (mut client, _rx, _cache) = build_client(addr);
    client.connect().await.expect("connect");

    let mut trade = http_trade_fixture(19_209_006_930, 50);
    let now_ms = get_atomic_clock_realtime().get_time_ns().as_millis() as i64;
    trade["timestamp"] = json!(now_ms);
    trade["transaction_time"] = json!(now_ms * 1_000);
    trade["market_id"] = json!(999);
    let prior_ms = now_ms - 2 * 60 * 60 * 1_000;
    let mut prior = http_trade_fixture(19_209_006_929, 49);
    prior["timestamp"] = json!(prior_ms);
    prior["transaction_time"] = json!(prior_ms * 1_000);
    *state.trades_response.lock().await = Some(json!({"code":200,"trades":[trade,prior]}));

    let mass_status = client
        .generate_mass_status(Some(60))
        .await
        .expect("mass status")
        .expect("mass status available");

    assert!(mass_status.lookback_start().is_some());
    assert!(!mass_status.reports_complete());
    assert_eq!(mass_status.order_reports().len(), 0);
    assert_eq!(mass_status.fill_reports().len(), 0);
    assert_eq!(mass_status.position_reports().len(), 0);
    assert_eq!(state.trades_calls.load(Ordering::Relaxed), 1);

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case::unmapped_market(true)]
#[case::commission_overflow(false)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_bounded_mass_status_keeps_current_fill_with_invalid_prior_trade(
    #[case] unmapped_market: bool,
) {
    let (addr, state) = start_server().await;
    let (mut client, _rx, _cache) = build_client(addr);
    client.connect().await.unwrap();

    let now_ms = get_atomic_clock_realtime().get_time_ns().as_millis() as i64;
    let mut current = http_trade_fixture(19_209_006_908, 43);
    current["timestamp"] = json!(now_ms);
    current["transaction_time"] = json!(now_ms * 1_000);
    let prior_ms = now_ms - 2 * 60 * 60 * 1_000;
    let mut prior = http_trade_fixture(19_209_006_907, 42);
    prior["timestamp"] = json!(prior_ms);
    prior["transaction_time"] = json!(prior_ms * 1_000);

    if unmapped_market {
        prior["market_id"] = json!(999);
    } else {
        prior = http_trade_with_commission_failure(&prior);
    }

    *state.trades_response.lock().await = Some(json!({"code":200,"trades":[current,prior]}));

    let mass = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();
    client.disconnect().await.unwrap();

    let ids: Vec<_> = mass
        .fill_reports()
        .values()
        .flatten()
        .map(|fill| fill.trade_id)
        .collect();
    assert_eq!(ids, [TradeId::from("19209006908")]);
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_mass_status_excludes_old_fill_without_poisoning_replay() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, _cache) = build_client(addr);
    client.connect().await.expect("connect");
    await_subscribe_count(&state, 4).await;

    let old_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time after epoch")
        .as_millis() as i64
        - 2 * 60 * 60 * 1_000;
    let mut trade = http_trade_fixture(19_209_006_906, 42);
    trade["timestamp"] = json!(old_ms);
    trade["transaction_time"] = json!(old_ms * 1_000);
    *state.inactive_orders_unscoped_response.lock().await = Some(http_orders_payload(&[], None));
    *state.trades_response.lock().await =
        Some(json!({"code":200,"trades":[trade.clone()],"next_cursor":"older"}));

    let mass = client
        .generate_mass_status(Some(60))
        .await
        .expect("mass status")
        .expect("Some(mass_status)");

    assert!(mass.order_reports().is_empty());
    assert!(mass.fill_reports().is_empty());
    assert_eq!(state.active_orders_calls.load(Ordering::Relaxed), 0);
    assert_eq!(state.inactive_orders_calls.load(Ordering::Relaxed), 1);
    assert_eq!(state.trades_calls.load(Ordering::Relaxed), 1);
    let trades_queries = state.trades_queries.lock().await;
    assert_eq!(trades_queries.len(), 1);
    assert!(!trades_queries[0].contains_key("from"));
    drop(trades_queries);

    state.push_frame(&json!({
        "type": "update/account_all_trades",
        "channel": format!("account_all_trades:{TEST_ACCOUNT_INDEX}"),
        "trades": {"0": [trade]},
    }));

    let replay = next_event_matching(&mut rx, Duration::from_secs(2), |event| {
        matches!(event, ExecutionEvent::Report(ExecutionReport::Fill(_)))
    })
    .await
    .expect("live replay of lookback-excluded fill");

    match replay {
        ExecutionEvent::Report(ExecutionReport::Fill(report)) => {
            assert_eq!(report.trade_id.to_string(), "19209006906");
        }
        other => panic!("expected FillReport, was {other:?}"),
    }

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case::server_close(false)]
#[case::shutdown_notice(true)]
#[tokio::test(flavor = "multi_thread")]
async fn test_account_all_trades_dedupes_across_reconnect(#[case] shutdown: bool) {
    // The dispatcher keys fill dedup on `TradeId`; a duplicate fill on
    // reconnect must not produce two OrderFilled events. We push the
    // same trade frame twice and assert exactly one fill reaches the
    // event channel.
    //
    // Routing the fill through the tracked path requires a known cloid;
    // we register one synthetically by submitting an order first so the
    // venue echo's cloid number resolves to our ClientOrderId via the
    // cloid map.
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.expect("connect");
    await_subscribe_count(&state, 4).await;

    let order = make_limit_order(
        "O-FILL-DEDUP",
        OrderSide::Buy,
        Quantity::from("0.1336"),
        Price::from("2352.73"),
        TimeInForce::Gtc,
        false,
        false,
    );
    cache_order(&cache, order.clone());
    client
        .submit_order(submit_command(&order))
        .expect("submit_order");
    // The optimistic submitted event lands first.
    let _submitted = next_order_event(&mut rx, Duration::from_secs(2)).await;
    await_send_tx_count(&state, 1).await;

    // Resolve the venue-side cloid index the adapter actually picked
    // (collision probe may have bumped it forward). Read it back from the
    // sendTx payload we just observed.
    let info = send_tx_info(&state.send_txs().await[0]);
    let venue_cloid_index = info["ClientOrderIndex"]
        .as_i64()
        .expect("ClientOrderIndex in tx_info");

    // Build a trade frame with the matching bid_client_id so the dispatch
    // resolves the cloid through the cloid map and emits a typed
    // OrderFilled. Numeric values pinned to the venue's published
    // `account_all_trades` shape.
    let trade_frame = json!({
        "type": "update/account_all_trades",
        "channel": format!("account_all_trades:{TEST_ACCOUNT_INDEX}"),
        "trades": {
            "0": [http_trade_fixture(19_209_006_902, venue_cloid_index)]
        }
    });

    // Push the first fill on the live socket and wait for the typed
    // OrderFilled to drain through the consumption loop, then force a
    // reconnect through the selected trigger and push the same frame
    // again on the replayed connection. `seen_trade_ids` is owned
    // by `WsDispatchState` and intentionally NOT cleared on the
    // Reconnected arm of the consumption loop; a regression that wipes
    // it during reconnect would let the duplicate fill through.
    state.push_frame(&trade_frame);

    let mut fills = 0_usize;

    let first_fill = next_event_matching(&mut rx, Duration::from_secs(2), |e| {
        matches!(e, ExecutionEvent::Order(OrderEventAny::Filled(_)))
    })
    .await
    .expect("first OrderFilled");

    if matches!(first_fill, ExecutionEvent::Order(OrderEventAny::Filled(_))) {
        fills += 1;
    }

    let subs_before_reconnect = state.subscribes().await.len();

    if shutdown {
        state.push_frame(&json!({"type":"shutdown", "close_in_ms":10000}));
        state.push_frame(&json!({"type":"shutdown", "close_in_ms":0}));
    } else {
        // The mock closes the socket on the next client frame
        state.close_after_next_frame.store(true, Ordering::Relaxed);
        let reconnect_order = make_limit_order(
            "O-DEDUP-RECONNECT",
            OrderSide::Buy,
            Quantity::from("0.0050"),
            Price::from("2361.31"),
            TimeInForce::Gtc,
            false,
            false,
        );
        let reconnect_client_order_id = reconnect_order.client_order_id();
        cache_order(&cache, reconnect_order);
        let _ = client.cancel_order(CancelOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            eth_perp_id(),
            reconnect_client_order_id,
            Some(VenueOrderId::from("1")),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ));
    }

    await_subscribe_count(&state, subs_before_reconnect + 4).await;

    // Push the duplicate on the post-reconnect socket; the broadcast
    // inbox flushes to whichever socket is currently live.
    state.push_frame(&trade_frame);

    let mut other_events = 0_usize;
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while std::time::Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        match tokio::time::timeout(remaining.min(Duration::from_millis(200)), rx.recv()).await {
            Ok(Some(ExecutionEvent::Order(OrderEventAny::Filled(_)))) => fills += 1,
            Ok(Some(_)) => other_events += 1,
            Ok(None) | Err(_) => {}
        }
    }

    assert_eq!(
        fills, 1,
        "TradeId dedup must survive reconnect and collapse the duplicate fill \
         to a single OrderFilled (other_events seen: {other_events})",
    );

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case::inside(
    1_700_000_000_000,
    None,
    vec!["562947905631051", "562947905631052"],
    vec!["19209006921", "19209006922"],
)]
#[case::outside(1_700_000_003_000, None, vec![], vec![])]
#[case::split(
    1_700_000_001_500,
    None,
    vec!["562947905631052"],
    vec!["19209006922"],
)]
#[case::opening_on_boundary(
    1_700_000_001_000,
    None,
    vec!["562947905631051", "562947905631052"],
    vec!["19209006921", "19209006922"],
)]
#[case::ending_on_boundary(
    1_700_000_000_000,
    Some(1_700_000_001_000),
    vec!["562947905631051"],
    vec!["19209006921"],
)]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_reports_fixed_lifecycle_cutoff(
    #[case] start_ms: u64,
    #[case] end_ms: Option<u64>,
    #[case] expected_order_ids: Vec<&str>,
    #[case] expected_trade_ids: Vec<&str>,
    #[values(false, true)] worker: bool,
) {
    const OPEN_MS: i64 = 1_700_000_001_000;
    const CLOSE_MS: i64 = 1_700_000_002_000;
    const OPEN_ORDER_ID: &str = "562947905631051";
    const CLOSE_ORDER_ID: &str = "562947905631052";

    let (addr, state) = start_server().await;
    let (mut client, _rx, _cache) = build_client(addr);
    client.connect().await.expect("connect");

    let mut opening_order = http_order_fixture(OPEN_ORDER_ID, "41", "filled", "0.0050");
    opening_order["remaining_base_amount"] = json!("0.0000");
    opening_order["timestamp"] = json!(OPEN_MS / 1_000);
    opening_order["created_at"] = json!(OPEN_MS / 1_000);
    opening_order["updated_at"] = json!(OPEN_MS / 1_000);
    let mut closing_order = http_order_fixture(CLOSE_ORDER_ID, "42", "filled", "0.0050");
    closing_order["remaining_base_amount"] = json!("0.0000");
    closing_order["is_ask"] = json!(true);
    closing_order["side"] = json!("sell");
    closing_order["reduce_only"] = json!(true);
    closing_order["timestamp"] = json!(CLOSE_MS / 1_000);
    closing_order["created_at"] = json!(CLOSE_MS / 1_000);
    closing_order["updated_at"] = json!(CLOSE_MS / 1_000);
    *state.inactive_orders_response.lock().await =
        Some(http_orders_payload(&[opening_order, closing_order], None));

    let mut opening_trade = http_trade_fixture(19_209_006_921, 41);
    opening_trade["bid_id"] = json!(OPEN_ORDER_ID.parse::<i64>().unwrap());
    opening_trade["bid_id_str"] = json!(OPEN_ORDER_ID);
    opening_trade["timestamp"] = json!(OPEN_MS);
    opening_trade["transaction_time"] = json!(OPEN_MS * 1_000);
    let mut closing_trade = http_trade_fixture(19_209_006_922, 42);
    closing_trade["ask_id"] = json!(CLOSE_ORDER_ID.parse::<i64>().unwrap());
    closing_trade["ask_id_str"] = json!(CLOSE_ORDER_ID);
    closing_trade["ask_client_id"] = json!(42);
    closing_trade["ask_client_id_str"] = json!("42");
    closing_trade["ask_account_id"] = json!(TEST_ACCOUNT_INDEX as i64);
    closing_trade["bid_account_id"] = json!(TEST_ACCOUNT_INDEX as i64 + 1);
    closing_trade["timestamp"] = json!(CLOSE_MS);
    closing_trade["transaction_time"] = json!(CLOSE_MS * 1_000);
    *state.trades_response.lock().await =
        Some(json!({"code":200,"trades":[opening_trade, closing_trade]}));

    let start = Some(UnixNanos::from(start_ms * 1_000_000));
    let end = end_ms.map(UnixNanos::from_millis);
    let order_reports = generate_order_status_reports(
        &client,
        &GenerateOrderStatusReports::new(
            UUID4::new(),
            UnixNanos::from(CLOSE_MS as u64 * 1_000_000),
            false,
            Some(eth_perp_id()),
            start,
            end,
            None,
            None,
            None,
        ),
        worker,
    )
    .await
    .expect("order reports");
    let fill_reports = generate_fill_reports(
        &client,
        GenerateFillReports::new(
            UUID4::new(),
            UnixNanos::from(CLOSE_MS as u64 * 1_000_000),
            Some(eth_perp_id()),
            None,
            start,
            end,
            None,
            None,
            None,
        ),
        worker,
    )
    .await
    .expect("fill reports");

    let actual_order_ids = order_reports
        .iter()
        .map(|report| report.venue_order_id.as_str())
        .collect::<Vec<_>>();
    let actual_trade_ids = fill_reports
        .iter()
        .map(|report| report.trade_id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(actual_order_ids, expected_order_ids);
    assert_eq!(actual_trade_ids, expected_trade_ids);

    if let Some(close_report) = order_reports
        .iter()
        .find(|report| report.venue_order_id == VenueOrderId::from(CLOSE_ORDER_ID))
    {
        assert_eq!(close_report.order_status, OrderStatus::Filled);
        assert_eq!(close_report.order_side, Some(OrderSide::Sell));
        assert!(close_report.reduce_only);
    }

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_fill_reports_keeps_recent_fill_on_start_boundary_page(
    #[values(false, true)] worker: bool,
) {
    let (addr, state) = start_server().await;
    let (mut client, _rx, _cache) = build_client(addr);
    client.connect().await.expect("connect");

    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time after epoch")
        .as_millis() as i64;
    let start_ms = now_ms - 60 * 60 * 1_000;
    let mut recent_trade = http_trade_fixture(19_209_006_907, 42);
    recent_trade["timestamp"] = json!(now_ms);
    recent_trade["transaction_time"] = json!(now_ms * 1_000);
    let mut boundary_trade = http_trade_fixture(19_209_006_908, 42);
    boundary_trade["timestamp"] = json!(start_ms);
    boundary_trade["transaction_time"] = json!(start_ms * 1_000);
    let mut old_trade = http_trade_fixture(19_209_006_906, 42);
    old_trade["timestamp"] = json!(start_ms - 1);
    old_trade["transaction_time"] = json!((start_ms - 1) * 1_000);
    *state.trades_response.lock().await = Some(json!({
        "code": 200,
        "trades": [recent_trade, boundary_trade, old_trade],
        "next_cursor": "older",
    }));

    let reports = generate_fill_reports(
        &client,
        GenerateFillReports::new(
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            Some(UnixNanos::from(start_ms as u64 * 1_000_000)),
            None,
            None,
            None,
            None,
        ),
        worker,
    )
    .await
    .expect("fill reports");

    let trade_ids = reports
        .iter()
        .map(|report| report.trade_id.to_string())
        .collect::<Vec<_>>();
    assert_eq!(trade_ids, ["19209006907", "19209006908"]);
    assert_eq!(state.trades_calls.load(Ordering::Relaxed), 1);

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_fill_reports_dedupes_across_http_pages(#[values(false, true)] worker: bool) {
    let (addr, state) = start_server().await;
    let (mut client, _rx, _cache) = build_client(addr);
    client.connect().await.expect("connect");
    let first = http_trade_fixture(19_209_006_940, 42);
    let mut second = http_trade_fixture(19_209_006_941, 43);
    second["size"] = json!("0.2000");
    second["price"] = json!("1200.00");
    second["usd_amount"] = json!("240.00");
    second["taker_fee"] = json!(250);
    second["bid_id"] = json!(562_947_905_631_054_i64);
    second["bid_id_str"] = json!("562947905631054");
    state.trades_responses.lock().await.extend([
        json!({"code":200,"trades":[first.clone()],"next_cursor":"next-page"}),
        json!({"code":200,"trades":[first,second]}),
    ]);

    let reports = generate_fill_reports(
        &client,
        GenerateFillReports::new(
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        ),
        worker,
    )
    .await
    .unwrap();

    assert_eq!(
        reports
            .iter()
            .map(|report| report.trade_id)
            .collect::<Vec<_>>(),
        [TradeId::from("19209006940"), TradeId::from("19209006941")]
    );

    for (report, venue, qty, price, commission) in [
        (
            &reports[0],
            "562947905631053",
            "0.1336",
            "2352.73",
            "0.06160765 USDC",
        ),
        (
            &reports[1],
            "562947905631054",
            "0.2000",
            "1200.00",
            "0.06000000 USDC",
        ),
    ] {
        assert_eq!(report.account_id, account_id());
        assert_eq!(report.instrument_id, eth_perp_id());
        assert_eq!(report.client_order_id, Some(ClientOrderId::from(venue)));
        assert_eq!(report.venue_order_id, VenueOrderId::from(venue));
        assert_eq!(report.order_side, OrderSide::Buy);
        assert_eq!(report.last_qty, Quantity::from(qty));
        assert_eq!(report.last_px, Price::from(price));
        assert_eq!(report.commission, Money::from(commission));
        assert_eq!(report.liquidity_side, LiquiditySide::Taker);
        assert_eq!(report.venue_position_id, None);
        assert_eq!(report.ts_event, UnixNanos::from(1_777_941_384_181_000_000));
    }

    assert_eq!(reports[0].ts_init, reports[1].ts_init);
    assert_eq!(state.trades_calls.load(Ordering::Relaxed), 2);
    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_fill_reports_skips_trade_seen_on_websocket(
    #[values(false, true)] worker: bool,
) {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, _cache) = build_client(addr);
    client.connect().await.expect("connect");
    await_subscribe_count(&state, 4).await;

    let trade = http_trade_fixture(19_209_006_903, 42);
    let trade_frame = json!({
        "type": "update/account_all_trades",
        "channel": format!("account_all_trades:{TEST_ACCOUNT_INDEX}"),
        "trades": {
            "0": [trade.clone()]
        }
    });

    state.push_frame(&trade_frame);
    next_event_matching(&mut rx, Duration::from_secs(2), |e| {
        matches!(e, ExecutionEvent::Report(ExecutionReport::Fill(_)))
    })
    .await
    .expect("first fill report");

    *state.trades_response.lock().await = Some(json!({"code":200,"trades":[trade]}));

    let reports = generate_fill_reports(
        &client,
        GenerateFillReports::new(
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        ),
        worker,
    )
    .await
    .expect("fill reports");

    assert!(
        reports.is_empty(),
        "HTTP fill reports should skip trades already routed from WebSocket: {reports:?}",
    );

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_fill_reports_is_repeatable_for_reconciliation_source(
    #[values(false, true)] worker: bool,
) {
    let (addr, state) = start_server().await;
    let (mut client, _rx, _cache) = build_client(addr);
    client.connect().await.expect("connect");

    let trade = http_trade_fixture(19_209_006_904, 42);
    *state.trades_response.lock().await = Some(json!({"code":200,"trades":[trade]}));

    let request = || {
        GenerateFillReports::new(
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
    };

    let first = generate_fill_reports(&client, request(), worker)
        .await
        .expect("first reconciliation");
    let second = generate_fill_reports(&client, request(), worker)
        .await
        .expect("second reconciliation");

    assert_eq!(first.len(), 1);
    assert_eq!(second.len(), 1);
    assert_eq!(first[0].trade_id, second[0].trade_id);

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_fill_reports_rejects_repeated_cursor(#[values(false, true)] worker: bool) {
    let (addr, state) = start_server().await;
    let (mut client, _rx, _cache) = build_client(addr);
    client.connect().await.expect("connect");
    *state.trades_response.lock().await =
        Some(json!({"code":200,"trades":[],"next_cursor":"stuck"}));

    let err = generate_fill_reports(
        &client,
        GenerateFillReports::new(
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        ),
        worker,
    )
    .await
    .unwrap_err();

    assert!(err.to_string().contains("repeated cursor `stuck`"));
    assert_eq!(state.trades_calls.load(Ordering::Relaxed), 2);

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_failed_fill_sweep_does_not_poison_live_replay() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, _cache) = build_client(addr);
    client.connect().await.expect("connect");
    await_subscribe_count(&state, 4).await;

    let mut valid_trade = http_trade_fixture(19_209_006_935, 55);
    let mut invalid_trade = http_trade_fixture(19_209_006_936, 56);
    let now_ms = get_atomic_clock_realtime().get_time_ns().as_millis() as i64;

    for trade in [&mut valid_trade, &mut invalid_trade] {
        trade["timestamp"] = json!(now_ms);
        trade["transaction_time"] = json!(now_ms * 1_000);
    }

    invalid_trade["market_id"] = json!(999);
    *state.inactive_orders_unscoped_response.lock().await = Some(http_orders_payload(&[], None));
    *state.trades_response.lock().await = Some(json!({
        "code": 200,
        "trades": [valid_trade.clone(), invalid_trade],
    }));

    let mass = client
        .generate_mass_status(Some(60))
        .await
        .expect("mass status")
        .expect("mass status available");

    assert!(!mass.reports_complete());
    assert!(mass.fill_reports().is_empty());

    state.push_frame(&json!({
        "type": "update/account_all_trades",
        "channel": format!("account_all_trades:{TEST_ACCOUNT_INDEX}"),
        "trades": {"0": [valid_trade]},
    }));

    let replay = next_event_matching(&mut rx, Duration::from_secs(2), |event| {
        matches!(event, ExecutionEvent::Report(ExecutionReport::Fill(_)))
    })
    .await
    .expect("live replay after failed fill sweep");

    match replay {
        ExecutionEvent::Report(ExecutionReport::Fill(report)) => {
            assert_eq!(report.trade_id, TradeId::from("19209006935"));
        }
        other => panic!("expected FillReport, was {other:?}"),
    }

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_commission_failure_fill_reports_recover_once(
    #[values(false, true)] worker: bool,
    #[values(false, true)] scoped: bool,
) {
    set_message_bus(Rc::new(RefCell::new(MessageBus::new(
        trader_id(),
        UUID4::new(),
        None,
        None,
    ))));
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    let venue_order_id = VenueOrderId::from("562947905631053");
    let order = make_limit_order(
        "O-COMMISSION-FILLS",
        OrderSide::Buy,
        Quantity::from("0.1336"),
        Price::from("2361.31"),
        TimeInForce::Gtc,
        false,
        false,
    );
    let (_, cloid) = cache_accepted_order(&cache, order, venue_order_id);
    let before = cache.borrow().order(&cloid).unwrap().clone();
    client.connect().await.unwrap();
    let trade = http_trade_fixture(19_209_006_980, 42);
    let invalid = http_trade_with_commission_failure(&trade);
    *state.trades_response.lock().await = Some(json!({"code":200,"trades":[invalid]}));
    drain_order_and_report_events(&mut rx);

    let request = || {
        GenerateFillReports::new(
            UUID4::new(),
            UnixNanos::default(),
            scoped.then_some(eth_perp_id()),
            None,
            None,
            None,
            None,
            None,
            None,
        )
    };

    let e = generate_fill_reports(&client, request(), worker)
        .await
        .expect_err("unrepresentable commission must fail the fill request");

    assert!(
        format!("{e:#}").contains("failed to construct Lighter commission"),
        "expected commission error, was: {e:#}",
    );
    assert_order_state_unchanged(&cache.borrow().order(&cloid).unwrap(), &before);
    assert!(drain_order_and_report_events(&mut rx).is_empty());

    *state.trades_response.lock().await = Some(json!({"code":200,"trades":[trade]}));
    let reports = generate_fill_reports(&client, request(), worker)
        .await
        .unwrap();
    let repeated = generate_fill_reports(&client, request(), worker)
        .await
        .unwrap();
    client.disconnect().await.unwrap();
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::default()));
    let mut engine = ExecutionEngine::new(clock, cache.clone(), None);
    for report in reports.iter().chain(&repeated) {
        engine.reconcile_fill_report(report);
    }

    assert_eq!(reports.len(), 1);
    assert_eq!(repeated.len(), 1);
    assert_eq!(reports[0].trade_id, TradeId::from("19209006980"));
    assert_eq!(reports[0].client_order_id, Some(cloid));
    assert_eq!(
        cache.borrow().order(&cloid).unwrap().status(),
        OrderStatus::Filled
    );
    assert_commission_recovery_fill(&cache.borrow().order(&cloid).unwrap(), reports[0].trade_id);
    let queries = state.trades_queries.lock().await;
    assert_eq!(queries.len(), 3);

    for query in queries.iter() {
        assert_eq!(
            query.get("market_id").map(String::as_str),
            scoped.then_some("0"),
        );
    }
}

#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_commission_failure_targeted_order_defers_terminal_until_recovery(
    #[values(false, true)] worker: bool,
) {
    set_message_bus(Rc::new(RefCell::new(MessageBus::new(
        trader_id(),
        UUID4::new(),
        None,
        None,
    ))));
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    let venue_order_id = VenueOrderId::from("562947905631053");
    let order = make_limit_order(
        "O-COMMISSION-TARGETED",
        OrderSide::Buy,
        Quantity::from("0.1336"),
        Price::from("2361.31"),
        TimeInForce::Gtc,
        false,
        false,
    );
    let (_, cloid) = cache_accepted_order(&cache, order, venue_order_id);
    let before = cache.borrow().order(&cloid).unwrap().clone();
    client.connect().await.unwrap();
    let mut terminal = http_order_fixture(venue_order_id.as_str(), "42", "filled", "0.1336");
    terminal["initial_base_amount"] = json!("0.1336");
    terminal["remaining_base_amount"] = json!("0.0000");
    *state.active_orders_response.lock().await = Some(http_orders_payload(&[], None));
    *state.inactive_orders_response.lock().await = Some(http_orders_payload(&[terminal], None));
    let trade = http_trade_fixture(19_209_006_981, 42);
    let invalid = http_trade_with_commission_failure(&trade);
    *state.trades_response.lock().await = Some(json!({"code":200,"trades":[invalid]}));
    drain_order_and_report_events(&mut rx);

    let command = GenerateOrderStatusReport::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(eth_perp_id()),
        Some(cloid),
        Some(venue_order_id),
        None,
        None,
        None,
    );

    let e = generate_order_status_report(&client, &command, worker)
        .await
        .expect_err("failed commission must withhold the terminal order report");

    assert_eq!(
        e.to_string(),
        "Lighter order report deferred until execution state is applied"
    );
    assert_order_state_unchanged(&cache.borrow().order(&cloid).unwrap(), &before);
    assert!(drain_order_and_report_events(&mut rx).is_empty());

    *state.trades_response.lock().await = Some(json!({"code":200,"trades":[trade]}));
    let recovered = generate_order_status_report(&client, &command, worker).await;
    if let Err(e) = recovered {
        assert_eq!(
            e.to_string(),
            "Lighter order report deferred until execution state is applied"
        );
    }

    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::default()));
    let mut engine = ExecutionEngine::new(clock, cache.clone(), None);
    let events = drain_order_and_report_events(&mut rx);
    assert_eq!(events.len(), 1);

    for event in events {
        match event {
            ExecutionEvent::Order(event) => engine.process(&event),
            ExecutionEvent::Report(report) => engine.reconcile_execution_report(&report),
            _ => unreachable!(),
        }
    }

    let report = generate_order_status_report(&client, &command, worker)
        .await
        .unwrap()
        .expect("terminal report after the real fill applies");
    engine.reconcile_order_status_report(&report);
    engine.reconcile_order_status_report(&report);
    client.disconnect().await.unwrap();

    assert_eq!(report.client_order_id, Some(cloid));
    assert_eq!(report.venue_order_id, venue_order_id);
    assert_eq!(report.order_status, OrderStatus::Filled);
    assert_eq!(
        cache.borrow().order(&cloid).unwrap().status(),
        OrderStatus::Filled
    );
    assert_commission_recovery_fill(
        &cache.borrow().order(&cloid).unwrap(),
        TradeId::from("19209006981"),
    );
    assert!(drain_order_and_report_events(&mut rx).is_empty());
}

#[rstest]
#[case::filled("filled", OrderStatus::Filled, "0.1336")]
#[case::canceled("canceled", OrderStatus::Canceled, "0.2000")]
#[case::expired("canceled-expired", OrderStatus::Expired, "0.2000")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_commission_failure_mass_status_recovers_once(
    #[case] status: &str,
    #[case] expected_status: OrderStatus,
    #[case] qty: &str,
) {
    set_message_bus(Rc::new(RefCell::new(MessageBus::new(
        trader_id(),
        UUID4::new(),
        None,
        None,
    ))));
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    let venue_order_id = VenueOrderId::from("562947905631053");
    let order = make_limit_order(
        "O-COMMISSION-MASS",
        OrderSide::Buy,
        Quantity::from(qty),
        Price::from("2361.31"),
        TimeInForce::Gtc,
        false,
        false,
    );
    let (_, cloid) = cache_accepted_order(&cache, order, venue_order_id);
    let before = cache.borrow().order(&cloid).unwrap().clone();
    client.connect().await.unwrap();
    let mut terminal = http_order_fixture(venue_order_id.as_str(), "42", status, "0.1336");
    terminal["initial_base_amount"] = json!(qty);
    terminal["remaining_base_amount"] = json!("0.0000");
    terminal["updated_at"] = json!(1_777_941_385_000_i64);
    *state.active_orders_response.lock().await = Some(http_orders_payload(&[], None));
    *state.inactive_orders_unscoped_response.lock().await =
        Some(http_orders_payload(&[terminal.clone()], None));
    *state.inactive_orders_response.lock().await = Some(http_orders_payload(&[terminal], None));
    let trade = http_trade_fixture(19_209_006_982, 42);
    let invalid = http_trade_with_commission_failure(&trade);
    *state.trades_response.lock().await = Some(json!({"code":200,"trades":[invalid]}));
    drain_order_and_report_events(&mut rx);

    let e = client.generate_mass_status(None).await.expect_err(
        "commission failure must abort mass status rather than return incomplete order-only reports",
    );

    assert!(
        format!("{e:#}").contains("failed to construct Lighter commission"),
        "expected commission error, was: {e:#}",
    );
    assert_order_state_unchanged(&cache.borrow().order(&cloid).unwrap(), &before);
    assert!(drain_order_and_report_events(&mut rx).is_empty());

    *state.trades_response.lock().await = Some(json!({"code":200,"trades":[trade]}));
    let mass = client.generate_mass_status(None).await.unwrap().unwrap();
    client.disconnect().await.unwrap();
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::default()));
    let engine = RefCell::new(ExecutionEngine::new(clock.clone(), cache.clone(), None));
    engine
        .borrow_mut()
        .register_client(Box::new(client))
        .unwrap();
    let mut manager =
        ExecutionManager::new(clock, cache.clone(), ExecutionManagerConfig::default()).unwrap();
    let first = manager.reconcile_execution_mass_status(&mass, &engine);
    let after = cache.borrow().order(&cloid).unwrap().clone();
    let repeated = manager.reconcile_execution_mass_status(&mass, &engine);

    assert!(mass.reports_complete());
    assert_eq!(mass.fill_reports().values().map(Vec::len).sum::<usize>(), 1);
    assert_eq!(
        first
            .events
            .iter()
            .filter(|event| matches!(event, OrderEventAny::Filled(_)))
            .count(),
        1
    );
    assert!(repeated.events.is_empty());
    assert_order_state_unchanged(&cache.borrow().order(&cloid).unwrap(), &after);
    assert_eq!(after.status(), expected_status);
    assert_eq!(after.quantity(), Quantity::from(qty));
    assert_commission_recovery_fill(&after, TradeId::from("19209006982"));
}

fn http_trade_with_commission_failure(trade: &Value) -> Value {
    let mut invalid = trade.clone();
    invalid["price"] = json!("1000000000.00");
    invalid["size"] = json!("1000000000.0000");
    invalid["usd_amount"] = json!("1000000000000000000.000000");
    invalid
}

fn drain_order_and_report_events(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
) -> Vec<ExecutionEvent> {
    std::iter::from_fn(|| rx.try_recv().ok())
        .filter(|event| matches!(event, ExecutionEvent::Order(_) | ExecutionEvent::Report(_)))
        .collect()
}

fn assert_order_state_unchanged(actual: &OrderAny, expected: &OrderAny) {
    assert_eq!(actual.client_order_id(), expected.client_order_id());
    assert_eq!(actual.venue_order_id(), expected.venue_order_id());
    assert_eq!(actual.account_id(), expected.account_id());
    assert_eq!(actual.position_id(), expected.position_id());
    assert_eq!(actual.status(), expected.status());
    assert_eq!(actual.quantity(), expected.quantity());
    assert_eq!(actual.filled_qty(), expected.filled_qty());
    assert_eq!(actual.leaves_qty(), expected.leaves_qty());
    assert_eq!(actual.voided_qty(), expected.voided_qty());
    assert_eq!(actual.overfill_qty(), expected.overfill_qty());
    assert_eq!(actual.price(), expected.price());
    assert_eq!(actual.avg_px(), expected.avg_px());
    assert_eq!(actual.liquidity_side(), expected.liquidity_side());
    assert_eq!(actual.trade_ids(), expected.trade_ids());
    assert_eq!(actual.commissions(), expected.commissions());
    assert_eq!(actual.ts_last(), expected.ts_last());
    assert_eq!(actual.ts_closed(), expected.ts_closed());
    assert_eq!(actual.is_pending_update(), expected.is_pending_update());
    assert_eq!(actual.is_pending_cancel(), expected.is_pending_cancel());
    assert_eq!(actual.events(), expected.events());
}

fn assert_commission_recovery_fill(order: &OrderAny, trade_id: TradeId) {
    let fills: Vec<_> = order
        .events()
        .into_iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some(fill),
            _ => None,
        })
        .collect();

    assert_eq!(fills.len(), 1);
    let fill = fills[0];
    assert_eq!(fill.trader_id, trader_id());
    assert_eq!(fill.strategy_id, strategy_id());
    assert_eq!(fill.instrument_id, eth_perp_id());
    assert_eq!(fill.client_order_id, order.client_order_id());
    assert_eq!(fill.venue_order_id, VenueOrderId::from("562947905631053"));
    assert_eq!(fill.account_id, account_id());
    assert_eq!(fill.trade_id, trade_id);
    assert_eq!(fill.order_side, OrderSide::Buy);
    assert_eq!(fill.order_type, OrderType::Limit);
    assert_eq!(fill.last_qty, Quantity::from("0.1336"));
    assert_eq!(fill.last_px, Price::from("2352.73"));
    assert_eq!(fill.currency, Currency::USDC());
    assert_eq!(fill.commission, Some(Money::from("0.06160765 USDC")));
    assert_eq!(fill.liquidity_side, LiquiditySide::Taker);
    assert_eq!(fill.ts_event, UnixNanos::from(1_777_941_384_181_000_000));
    assert_eq!(order.filled_qty(), Quantity::from("0.1336"));
    assert_eq!(order.trade_ids(), vec![&trade_id]);
    assert_eq!(
        order.commissions().get(&Currency::USDC()),
        Some(&Money::from("0.06160765 USDC"))
    );
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_order_status_reports_rejects_repeated_inactive_cursor(
    #[values(false, true)] worker: bool,
) {
    let (addr, state) = start_server().await;
    let (mut client, _rx, _cache) = build_client(addr);
    client.connect().await.expect("connect");
    *state.active_orders_response.lock().await = Some(http_orders_payload(&[], None));
    *state.inactive_orders_response.lock().await = Some(http_orders_payload(&[], Some("stuck")));

    let err = generate_order_status_reports(
        &client,
        &GenerateOrderStatusReports::new(
            UUID4::new(),
            UnixNanos::default(),
            false,
            Some(eth_perp_id()),
            None,
            None,
            None,
            None,
            None,
        ),
        worker,
    )
    .await
    .unwrap_err();

    assert!(err.to_string().contains("repeated cursor `stuck`"));
    assert_eq!(state.inactive_orders_calls.load(Ordering::Relaxed), 2);

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_report_commands_reject_unknown_explicit_instrument_without_http_fanout(
    #[values(false, true)] worker: bool,
) {
    let (addr, state) = start_server().await;
    let (mut client, _rx, _cache) = build_client(addr);
    client.connect().await.expect("connect");
    let unknown = InstrumentId::from("UNKNOWN-PERP.LIGHTER");

    let order_error = generate_order_status_reports(
        &client,
        &GenerateOrderStatusReports::new(
            UUID4::new(),
            UnixNanos::default(),
            true,
            Some(unknown),
            None,
            None,
            None,
            None,
            None,
        ),
        worker,
    )
    .await
    .expect_err("unknown order-report instrument must fail");
    let fill_error = generate_fill_reports(
        &client,
        GenerateFillReports::new(
            UUID4::new(),
            UnixNanos::default(),
            Some(unknown),
            None,
            None,
            None,
            None,
            None,
            None,
        ),
        worker,
    )
    .await
    .expect_err("unknown fill-report instrument must fail");
    let position_error = generate_position_status_reports(
        &client,
        &GeneratePositionStatusReports::new(
            UUID4::new(),
            UnixNanos::default(),
            Some(unknown),
            None,
            None,
            None,
            None,
            None,
        ),
        worker,
    )
    .await
    .expect_err("unknown position-report instrument must fail");

    assert!(order_error.to_string().contains("order report instrument"));
    assert!(fill_error.to_string().contains("fill instrument"));
    assert!(
        position_error
            .to_string()
            .contains("position report instrument")
    );
    assert_eq!(state.active_orders_calls.load(Ordering::Relaxed), 0);
    assert_eq!(state.inactive_orders_calls.load(Ordering::Relaxed), 0);
    assert_eq!(state.trades_calls.load(Ordering::Relaxed), 0);

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_open_order_reports_fail_when_an_in_scope_row_cannot_be_parsed(
    #[values(false, true)] worker: bool,
) {
    let (addr, state) = start_server().await;
    let (mut client, _rx, _cache) = build_client(addr);
    client.connect().await.expect("connect");
    let mut unmapped_order = http_order_fixture("281476929510202", "1003", "open", "0.0000");
    unmapped_order["market_index"] = json!(999);
    *state.active_orders_response.lock().await = Some(http_orders_payload(&[unmapped_order], None));

    let error = generate_order_status_reports(
        &client,
        &GenerateOrderStatusReports::new(
            UUID4::new(),
            UnixNanos::default(),
            true,
            Some(eth_perp_id()),
            None,
            None,
            None,
            None,
            None,
        ),
        worker,
    )
    .await
    .expect_err("unmapped active order must fail direct reconciliation");

    assert!(
        error
            .to_string()
            .contains("incomplete Lighter order reports"),
        "unexpected error: {error:#}",
    );
    assert_eq!(state.active_orders_calls.load(Ordering::Relaxed), 1);

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_single_order_report_fails_when_matching_row_cannot_be_parsed(
    #[values(false, true)] worker: bool,
) {
    let (addr, state) = start_server().await;
    let (mut client, _rx, _cache) = build_client(addr);
    client.connect().await.expect("connect");
    let venue_order_id = VenueOrderId::from("281476929510202");
    let mut unmapped_order = http_order_fixture(venue_order_id.as_str(), "1003", "open", "0.0000");
    unmapped_order["market_index"] = json!(999);
    *state.active_orders_response.lock().await = Some(http_orders_payload(&[unmapped_order], None));

    let error = generate_order_status_report(
        &client,
        &GenerateOrderStatusReport::new(
            UUID4::new(),
            UnixNanos::default(),
            Some(eth_perp_id()),
            None,
            Some(venue_order_id),
            None,
            None,
            None,
        ),
        worker,
    )
    .await
    .expect_err("unmapped matching order must fail direct reconciliation");

    assert!(
        error
            .to_string()
            .contains("failed to parse matching Lighter order"),
        "unexpected error: {error:#}",
    );
    assert_eq!(state.active_orders_calls.load(Ordering::Relaxed), 1);
    assert_eq!(state.inactive_orders_calls.load(Ordering::Relaxed), 0);

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case::before_start(true, "good-till-time")]
#[case::after_end(false, "good-till-time")]
#[case::after_end_unmapped(false, "future-tif")]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_order_status_reports_excludes_order_before_identity_restore(
    #[case] before_start: bool,
    #[case] time_in_force: &str,
    #[values(false, true)] worker: bool,
) {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.expect("connect");
    await_subscribe_count(&state, 4).await;

    let venue_order_id = VenueOrderId::from("562947905631055");
    let order = make_limit_order(
        "O-RECON-EXCLUDED",
        OrderSide::Buy,
        Quantity::from("0.1336"),
        Price::from("2361.31"),
        TimeInForce::Gtc,
        false,
        false,
    );
    cache_accepted_order(&cache, order, venue_order_id);

    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time after epoch")
        .as_millis() as i64;
    let second_ms = now_ms / 1_000 * 1_000;
    let bound_ms = second_ms + 500;
    let bound = UnixNanos::from_millis(bound_ms as u64);

    let excluded_ms = if before_start {
        bound_ms - 1
    } else {
        bound_ms + 1
    };

    let mut excluded_order = http_order_fixture(venue_order_id.as_str(), "42", "filled", "0.1336");
    excluded_order["time_in_force"] = json!(time_in_force);
    excluded_order["timestamp"] = json!(excluded_ms);
    excluded_order["created_at"] = json!(excluded_ms);
    excluded_order["updated_at"] = json!(excluded_ms);
    *state.inactive_orders_response.lock().await =
        Some(http_orders_payload(&[excluded_order], None));

    let reports = generate_order_status_reports(
        &client,
        &GenerateOrderStatusReports::new(
            UUID4::new(),
            UnixNanos::default(),
            false,
            Some(eth_perp_id()),
            before_start.then_some(bound),
            (!before_start).then_some(bound),
            None,
            None,
            None,
        ),
        worker,
    )
    .await
    .expect("order status reports");

    assert!(reports.is_empty());
    assert_eq!(state.active_orders_calls.load(Ordering::Relaxed), 1);
    assert_eq!(state.inactive_orders_calls.load(Ordering::Relaxed), 1);

    let mut replay = http_trade_fixture(19_209_006_907, 42);
    replay["bid_id"] = json!(venue_order_id.as_str().parse::<i64>().unwrap());
    replay["bid_id_str"] = json!(venue_order_id.as_str());
    replay["timestamp"] = json!(now_ms);
    replay["transaction_time"] = json!(now_ms * 1_000);
    state.push_frame(&json!({
        "type": "update/account_all_trades",
        "channel": format!("account_all_trades:{TEST_ACCOUNT_INDEX}"),
        "trades": {"0": [replay]},
    }));

    let report = next_event_matching(&mut rx, Duration::from_secs(2), |event| {
        matches!(event, ExecutionEvent::Report(ExecutionReport::Fill(_)))
    })
    .await
    .expect("live fill report");

    match report {
        ExecutionEvent::Report(ExecutionReport::Fill(report)) => {
            assert_eq!(
                report.client_order_id,
                Some(ClientOrderId::new(venue_order_id.as_str())),
            );
        }
        other => panic!("expected FillReport, was {other:?}"),
    }

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_order_status_report_rejects_repeated_inactive_cursor(
    #[values(false, true)] worker: bool,
) {
    let (addr, state) = start_server().await;
    let (mut client, _rx, _cache) = build_client(addr);
    client.connect().await.expect("connect");
    *state.active_orders_response.lock().await = Some(http_orders_payload(&[], None));
    *state.inactive_orders_response.lock().await = Some(http_orders_payload(&[], Some("stuck")));

    let err = generate_order_status_report(
        &client,
        &GenerateOrderStatusReport::new(
            UUID4::new(),
            UnixNanos::default(),
            Some(eth_perp_id()),
            None,
            Some(VenueOrderId::from("281476929510999")),
            None,
            None,
            None,
        ),
        worker,
    )
    .await
    .unwrap_err();

    assert!(err.to_string().contains("repeated cursor `stuck`"));
    assert_eq!(state.inactive_orders_calls.load(Ordering::Relaxed), 2);

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_order_status_report_client_index_does_not_search_inactive_history(
    #[values(false, true)] worker: bool,
) {
    let (addr, state) = start_server().await;
    let (mut client, _rx, _cache) = build_client(addr);
    client.connect().await.expect("connect");
    *state.active_orders_response.lock().await = Some(http_orders_payload(&[], None));
    *state.inactive_orders_response.lock().await = Some(http_orders_payload(&[], Some("stuck")));

    let report = generate_order_status_report(
        &client,
        &GenerateOrderStatusReport::new(
            UUID4::new(),
            UnixNanos::default(),
            Some(eth_perp_id()),
            Some(ClientOrderId::from("O-NOT-FOUND")),
            None,
            None,
            None,
            None,
        ),
        worker,
    )
    .await
    .expect("client-index lookup");

    assert!(report.is_none());
    assert_eq!(state.inactive_orders_calls.load(Ordering::Relaxed), 0);

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_order_status_report_resolves_single_active_client_index(
    #[values(false, true)] worker: bool,
) {
    let (addr, state) = start_server().await;
    let (mut client, _rx, cache) = build_client(addr);
    client.connect().await.expect("connect");

    let order = make_limit_order(
        "O-SINGLE-ACTIVE-INDEX",
        OrderSide::Buy,
        Quantity::from("0.0050"),
        Price::from("2361.31"),
        TimeInForce::Gtc,
        false,
        false,
    );
    cache_order(&cache, order.clone());
    client.submit_order(submit_command(&order)).expect("submit");
    await_send_tx_count(&state, 1).await;
    let client_order_index = send_tx_info(&state.send_txs().await[0])["ClientOrderIndex"]
        .as_i64()
        .expect("ClientOrderIndex")
        .to_string();
    let venue_order_id = VenueOrderId::from("281476929510300");

    *state.active_orders_response.lock().await = Some(http_orders_payload(
        &[http_order_fixture(
            venue_order_id.as_str(),
            &client_order_index,
            "open",
            "0.0000",
        )],
        None,
    ));

    let report = generate_order_status_report(
        &client,
        &GenerateOrderStatusReport::new(
            UUID4::new(),
            UnixNanos::default(),
            Some(eth_perp_id()),
            Some(order.client_order_id()),
            None,
            None,
            None,
            None,
        ),
        worker,
    )
    .await
    .expect("single active client-index lookup")
    .expect("order report");

    assert_eq!(report.client_order_id, Some(order.client_order_id()));
    assert_eq!(report.venue_order_id, venue_order_id);
    assert_eq!(state.inactive_orders_calls.load(Ordering::Relaxed), 0);

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_order_status_report_preserves_pending_modify(
    #[values(false, true)] worker: bool,
) {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.expect("connect");

    let order = make_limit_order(
        "O-RECONCILE-PENDING-MODIFY",
        OrderSide::Buy,
        Quantity::from("0.0050"),
        Price::from("2361.31"),
        TimeInForce::Gtc,
        false,
        false,
    );
    let client_order_id = order.client_order_id();
    let venue_order_id = VenueOrderId::from("281476929510301");
    cache_order(&cache, order);

    let accepted = OrderEventAny::Accepted(OrderAccepted::new(
        trader_id(),
        strategy_id(),
        eth_perp_id(),
        client_order_id,
        venue_order_id,
        account_id(),
        UUID4::new(),
        UnixNanos::from(1),
        UnixNanos::from(1),
        false,
        None,
    ));
    cache
        .borrow_mut()
        .update_order(&accepted)
        .expect("apply OrderAccepted");
    let pending = OrderEventAny::PendingUpdate(OrderPendingUpdate::new(
        trader_id(),
        strategy_id(),
        eth_perp_id(),
        client_order_id,
        Some(account_id()),
        UUID4::new(),
        UnixNanos::from(2),
        UnixNanos::from(2),
        false,
        Some(venue_order_id),
        None,
        None,
    ));
    cache
        .borrow_mut()
        .update_order(&pending)
        .expect("apply OrderPendingUpdate");

    *state.active_orders_response.lock().await = Some(http_orders_payload(
        &[http_order_fixture(
            venue_order_id.as_str(),
            client_order_id.as_str(),
            "open",
            "0.0000",
        )],
        None,
    ));

    let cmd = GenerateOrderStatusReport::new(
        UUID4::new(),
        UnixNanos::from(4),
        Some(eth_perp_id()),
        Some(client_order_id),
        Some(venue_order_id),
        None,
        None,
        None,
    );

    let collected = if worker {
        let task = client.generate_order_status_report_task(&cmd).unwrap();

        tokio::spawn(task.collection).await.unwrap();
        Some(task.finish)
    } else {
        None
    };

    client
        .modify_order(ModifyOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            eth_perp_id(),
            client_order_id,
            Some(venue_order_id),
            Some(Quantity::from("0.0100")),
            Some(Price::from("2400.00")),
            None,
            UUID4::new(),
            UnixNanos::from(3),
            None,
            None,
            None,
        ))
        .expect("modify_order");
    await_send_tx_count(&state, 1).await;

    let report = if let Some(finish) = collected {
        finish()
    } else {
        client.generate_order_status_report(&cmd).await
    }
    .expect("pending modify lookup")
    .expect("order report");

    assert_eq!(report.client_order_id, Some(client_order_id));
    assert_eq!(report.venue_order_id, venue_order_id);
    assert_eq!(report.account_id, account_id());
    assert_eq!(report.instrument_id, eth_perp_id());
    assert_eq!(report.order_status, OrderStatus::PendingUpdate);
    assert_eq!(report.quantity, Quantity::from("0.0050"));
    assert_eq!(report.price, Some(Price::from("2361.31")));
    assert_eq!(report.trigger_price, None);
    assert_eq!(report.filled_qty, Quantity::from("0.0000"));

    let cached = cache
        .borrow()
        .order_owned(&client_order_id)
        .expect("cached order");
    assert_eq!(cached.status(), OrderStatus::PendingUpdate);
    assert_eq!(cached.quantity(), Quantity::from("0.0050"));
    assert_eq!(cached.price(), Some(Price::from("2361.31")));
    assert_eq!(cached.trigger_price(), None);
    assert!(
        next_order_event(&mut rx, Duration::from_millis(100))
            .await
            .is_none(),
        "reconciliation lookup must emit no typed order event",
    );

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_generate_order_status_report_rejects_ambiguous_active_client_index(
    #[values(false, true)] worker: bool,
) {
    let (addr, state) = start_server().await;
    let (mut client, _rx, cache) = build_client(addr);
    client.connect().await.expect("connect");

    let order = make_limit_order(
        "O-AMBIGUOUS-INDEX",
        OrderSide::Buy,
        Quantity::from("0.0050"),
        Price::from("2361.31"),
        TimeInForce::Gtc,
        false,
        false,
    );
    cache_order(&cache, order.clone());
    client.submit_order(submit_command(&order)).expect("submit");
    await_send_tx_count(&state, 1).await;
    let client_order_index = send_tx_info(&state.send_txs().await[0])["ClientOrderIndex"]
        .as_i64()
        .expect("ClientOrderIndex");
    let client_order_index = client_order_index.to_string();

    *state.active_orders_response.lock().await = Some(http_orders_payload(
        &[
            http_order_fixture("281476929510300", &client_order_index, "open", "0.0000"),
            http_order_fixture("281476929510301", &client_order_index, "open", "0.0000"),
        ],
        None,
    ));

    let err = generate_order_status_report(
        &client,
        &GenerateOrderStatusReport::new(
            UUID4::new(),
            UnixNanos::default(),
            Some(eth_perp_id()),
            Some(order.client_order_id()),
            None,
            None,
            None,
            None,
        ),
        worker,
    )
    .await
    .unwrap_err();

    assert!(
        err.to_string()
            .contains("ambiguous Lighter active-order lookup")
    );
    assert_eq!(state.inactive_orders_calls.load(Ordering::Relaxed), 0);

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_order_status_reports_stop_repeated_active_market_seed_cursor(
    #[values(false, true)] worker: bool,
) {
    let (addr, state) = start_server().await;
    let (mut client, _rx, _cache) = build_client(addr);
    client.connect().await.expect("connect");
    *state.inactive_orders_response.lock().await = Some(http_orders_payload(&[], Some("stuck")));

    let error = generate_order_status_reports(
        &client,
        &GenerateOrderStatusReports::new(
            UUID4::new(),
            UnixNanos::default(),
            true,
            None,
            None,
            None,
            None,
            None,
            None,
        ),
        worker,
    )
    .await
    .expect_err("incomplete active-market seed must fail reconciliation");

    assert!(error.to_string().contains("repeated cursor `stuck`"));
    assert_eq!(state.inactive_orders_calls.load(Ordering::Relaxed), 2);

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case::long(1, PositionSide::Long, "1900.123456789123456789")]
#[case::short(-1, PositionSide::Short, "3000.987654321987654321")]
#[tokio::test(flavor = "multi_thread")]
async fn test_account_all_positions_empty_update_retains_cached_position(
    #[case] sign: i8,
    #[case] expected_side: PositionSide,
    #[case] liquidation_price: &str,
    #[values(false, true)] worker: bool,
) {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, _cache) = build_client(addr);
    client.connect().await.expect("connect");
    await_subscribe_count(&state, 4).await;

    let mut snapshot = load_json("ws_account_all_positions_update.json");
    snapshot["type"] = json!("subscribed/account_all_positions");
    snapshot["positions"]["0"]["sign"] = json!(sign);
    snapshot["positions"]["0"]["liquidation_price"] = json!(liquidation_price);
    let expected_liquidation_price =
        rust_decimal::Decimal::from_str_exact(liquidation_price).unwrap();
    state.push_frame(&snapshot);

    next_event_matching(&mut rx, Duration::from_secs(2), |e| {
        matches!(
            e,
            ExecutionEvent::Report(ExecutionReport::Position(report))
                if report.instrument_id == eth_perp_id()
                    && report.position_side == expected_side
                    && report.quantity == Quantity::from("1.5000")
                    && report.liquidation_price == Some(expected_liquidation_price)
        )
    })
    .await
    .expect("initial position report");

    state.push_frame(&json!({
        "type": "update/account_all_positions",
        "channel": format!("account_all_positions:{TEST_ACCOUNT_INDEX}"),
        "positions": {},
        "shares": [],
        "last_funding_round": null,
        "last_funding_discount": null,
    }));

    let unexpected_close = next_event_matching(&mut rx, Duration::from_millis(250), |e| {
        matches!(
            e,
            ExecutionEvent::Report(ExecutionReport::Position(report))
                if report.instrument_id == eth_perp_id()
                    && report.position_side == PositionSide::Flat
                    && report.quantity.is_zero()
        ) || matches!(e, ExecutionEvent::Order(OrderEventAny::Filled(_)))
    })
    .await;

    assert!(
        unexpected_close.is_none(),
        "incomplete position update must not emit a flat report or synthetic close: \
         {unexpected_close:?}",
    );

    let positions = generate_position_status_reports(
        &client,
        &GeneratePositionStatusReports::new(
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
            None,
            None,
            None,
        ),
        worker,
    )
    .await
    .expect("position reports");
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].account_id, account_id());
    assert_eq!(positions[0].instrument_id, eth_perp_id());
    assert_eq!(positions[0].position_side, expected_side);
    assert_eq!(positions[0].quantity, Quantity::from("1.5000"));
    assert_eq!(
        positions[0].signed_decimal_qty,
        rust_decimal::Decimal::new(i64::from(sign) * 15, 1),
    );
    assert_eq!(
        positions[0].avg_px_open,
        Some(rust_decimal::Decimal::new(235_010, 2)),
    );
    assert_eq!(positions[0].venue_position_id, None);
    assert_eq!(
        positions[0].liquidation_price,
        Some(expected_liquidation_price),
    );

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case::empty_map(false)]
#[case::zero_position_row(true)]
#[tokio::test(flavor = "multi_thread")]
async fn test_account_all_positions_flat_snapshot_clears_cache_and_emits_flat_report(
    #[case] zero_position_row: bool,
    #[values(false, true)] worker: bool,
) {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, _cache) = build_client(addr);
    client.connect().await.expect("connect");
    await_subscribe_count(&state, 4).await;

    state.push_frame(&load_json("ws_account_all_positions_update.json"));

    wait_until_async(
        || {
            let client = &client;

            async move {
                !generate_position_status_reports(
                    client,
                    &GeneratePositionStatusReports::new(
                        UUID4::new(),
                        UnixNanos::default(),
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                    ),
                    worker,
                )
                .await
                .unwrap_or_default()
                .is_empty()
            }
        },
        Duration::from_secs(5),
    )
    .await;

    let flat_snapshot = if zero_position_row {
        let mut snapshot = load_json("ws_account_all_positions_update.json");
        snapshot["positions"]["0"]["position"] = json!("0.0000");
        snapshot
    } else {
        json!({
            "type": "subscribed/account_all_positions",
            "channel": format!("account_all_positions:{TEST_ACCOUNT_INDEX}"),
            "positions": {},
            "bo_positions": {"4206": {
                "market_id": 4206,
                "sign": 1,
                "size": "100.0000",
                "entry_quote": "51.000000",
                "avg_entry_price": "0.51",
            }},
            "shares": [],
            "last_funding_round": null,
            "last_funding_discount": null,
        })
    };

    state.push_frame(&flat_snapshot);

    let flat_report = next_event_matching(&mut rx, Duration::from_secs(2), |e| {
        matches!(
            e,
            ExecutionEvent::Report(ExecutionReport::Position(report))
                if report.instrument_id == eth_perp_id()
                    && report.position_side == PositionSide::Flat
                    && report.quantity.is_zero()
        )
    })
    .await
    .expect("flat position report");

    let ExecutionEvent::Report(ExecutionReport::Position(flat_report)) = flat_report else {
        unreachable!("predicate only accepts position reports");
    };

    assert_eq!(flat_report.account_id, account_id());
    assert_eq!(flat_report.instrument_id, eth_perp_id());
    assert_eq!(flat_report.position_side, PositionSide::Flat);
    assert_eq!(flat_report.quantity, Quantity::zero(0));
    assert!(flat_report.signed_decimal_qty.is_zero());
    assert_eq!(flat_report.ts_last, flat_report.ts_init);
    assert!(flat_report.ts_last > UnixNanos::default());
    assert_eq!(flat_report.venue_position_id, None);
    assert_eq!(flat_report.avg_px_open, None);
    assert_eq!(flat_report.liquidation_price, None);

    let duplicate_flat = next_event_matching(&mut rx, Duration::from_millis(250), |e| {
        matches!(
            e,
            ExecutionEvent::Report(ExecutionReport::Position(report))
                if report.instrument_id == eth_perp_id()
                    && report.position_side == PositionSide::Flat
                    && report.quantity.is_zero()
        )
    })
    .await;

    assert!(
        duplicate_flat.is_none(),
        "flat snapshot must emit exactly one flat report: {duplicate_flat:?}",
    );

    let positions = generate_position_status_reports(
        &client,
        &GeneratePositionStatusReports::new(
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
            None,
            None,
            None,
        ),
        worker,
    )
    .await
    .expect("position reports");
    assert!(
        positions.is_empty(),
        "flat position snapshot must clear the prior cache, was {positions:?}",
    );

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_account_all_positions_invalid_known_market_does_not_flatten_cached_position(
    #[values(false, true)] worker: bool,
) {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, _cache) = build_client(addr);
    client.connect().await.expect("connect");
    await_subscribe_count(&state, 4).await;

    state.push_frame(&load_json("ws_account_all_positions_update.json"));

    next_event_matching(&mut rx, Duration::from_secs(2), |e| {
        matches!(
            e,
            ExecutionEvent::Report(ExecutionReport::Position(report))
                if report.instrument_id == eth_perp_id()
                    && report.quantity == Quantity::from("1.5000")
        )
    })
    .await
    .expect("initial position report");

    let mut invalid_position = load_json("ws_account_all_positions_update.json");
    invalid_position["positions"]["0"]["position"] = json!("-1.5000");
    state.push_frame(&invalid_position);

    let unexpected_flat = next_event_matching(&mut rx, Duration::from_millis(250), |e| {
        matches!(
            e,
            ExecutionEvent::Report(ExecutionReport::Position(report))
                if report.instrument_id == eth_perp_id()
                    && report.position_side == PositionSide::Flat
                    && report.quantity.is_zero()
        )
    })
    .await;

    assert!(
        unexpected_flat.is_none(),
        "invalid position row must not flatten cached positions: {unexpected_flat:?}",
    );

    wait_until_async(
        || {
            let client = &client;

            async move {
                generate_position_status_reports(
                    client,
                    &GeneratePositionStatusReports::new(
                        UUID4::new(),
                        UnixNanos::default(),
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                    ),
                    worker,
                )
                .await
                .is_err()
            }
        },
        Duration::from_secs(2),
    )
    .await;

    let error = generate_position_status_reports(
        &client,
        &GeneratePositionStatusReports::new(
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
            None,
            None,
            None,
        ),
        worker,
    )
    .await
    .expect_err("incomplete position snapshot must fail direct reconciliation");

    assert!(
        error
            .to_string()
            .contains("position snapshot does not cover"),
        "unexpected error: {error:#}",
    );

    let mass_status = client
        .generate_mass_status(None)
        .await
        .expect("mass status")
        .expect("mass status available");

    assert!(!mass_status.reports_complete());
    assert!(mass_status.position_reports().is_empty());

    let mut flat_snapshot = load_json("ws_account_all_positions_update.json");
    flat_snapshot["type"] = json!("subscribed/account_all_positions");
    flat_snapshot["positions"] = json!({});
    state.push_frame(&flat_snapshot);

    next_event_matching(&mut rx, Duration::from_secs(2), |event| {
        matches!(
            event,
            ExecutionEvent::Report(ExecutionReport::Position(report))
                if report.instrument_id == eth_perp_id()
                    && report.position_side == PositionSide::Flat
                    && report.quantity.is_zero()
        )
    })
    .await
    .expect("flat position report after covered snapshot");

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_bounded_mass_status_rejects_stale_position_coverage_after_reconnect() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.expect("connect");
    await_subscribe_count(&state, 4).await;

    state.push_frame(&load_json("ws_account_all_positions_update.json"));
    wait_until_async(
        || {
            let client = &client;
            async move {
                client
                    .generate_position_status_reports(&GeneratePositionStatusReports::new(
                        UUID4::new(),
                        UnixNanos::default(),
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                    ))
                    .await
                    .is_ok_and(|reports| reports.len() == 1)
            }
        },
        Duration::from_secs(5),
    )
    .await;

    state
        .auto_emit_account_subscribed_frames
        .store(false, Ordering::Relaxed);
    let subs_before_reconnect = state.subscribes().await.len();
    state.close_after_next_frame.store(true, Ordering::Relaxed);
    let reconnect_order = make_limit_order(
        "O-POSITION-COVERAGE-RECONNECT",
        OrderSide::Buy,
        Quantity::from("0.0050"),
        Price::from("2361.31"),
        TimeInForce::Gtc,
        false,
        false,
    );
    let reconnect_client_order_id = reconnect_order.client_order_id();
    cache_order(&cache, reconnect_order);
    let _ = client.cancel_order(CancelOrder::new(
        trader_id(),
        Some(client_id()),
        strategy_id(),
        eth_perp_id(),
        reconnect_client_order_id,
        Some(VenueOrderId::from("1")),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    ));
    await_subscribe_count(&state, subs_before_reconnect + 4).await;

    let venue_order_id = VenueOrderId::from("281476929510200");
    *state.active_orders_response.lock().await = Some(http_orders_payload(
        &[http_order_fixture(
            venue_order_id.as_str(),
            "1001",
            "open",
            "0.0000",
        )],
        None,
    ));
    *state.inactive_orders_response.lock().await = Some(http_orders_payload(&[], None));
    *state.trades_response.lock().await = Some(json!({"code":200,"trades":[]}));

    let mass_status = client
        .generate_mass_status(Some(60))
        .await
        .expect("mass status")
        .expect("mass status available");
    let order_reports = mass_status.order_reports();
    let position_reports = mass_status.position_reports();
    let order_report = order_reports
        .get(&venue_order_id)
        .expect("active order report");

    assert!(mass_status.lookback_start().is_some());
    assert!(!mass_status.reports_complete());
    assert_eq!(order_reports.len(), 1);
    assert_eq!(order_report.order_status, OrderStatus::Accepted);
    assert!(position_reports.is_empty());

    let mut replacement = load_json("ws_account_all_positions_update.json");
    replacement["type"] = json!("subscribed/account_all_positions");
    replacement["positions"]["0"]["position"] = json!("0.7000");
    state.push_frame(&replacement);

    next_event_matching(&mut rx, Duration::from_secs(2), |event| {
        matches!(
            event,
            ExecutionEvent::Report(ExecutionReport::Position(report))
                if report.instrument_id == eth_perp_id()
                    && report.quantity == Quantity::from("0.7000")
        )
    })
    .await
    .expect("replacement position report");

    let mass_status = client
        .generate_mass_status(Some(60))
        .await
        .expect("mass status")
        .expect("mass status available");
    let position_reports = mass_status.position_reports();
    let position_report = &position_reports[&eth_perp_id()][0];

    assert_eq!(position_reports.len(), 1);
    assert_eq!(position_report.position_side, PositionSide::Long);
    assert_eq!(position_report.quantity, Quantity::from("0.7000"));

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_account_all_positions_empty_snapshot_after_reconnect_flattens_prior_position(
    #[values(false, true)] worker: bool,
) {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.expect("connect");
    await_subscribe_count(&state, 4).await;

    state.push_frame(&load_json("ws_account_all_positions_transaction_time.json"));

    wait_until_async(
        || {
            let client = &client;

            async move {
                !generate_position_status_reports(
                    client,
                    &GeneratePositionStatusReports::new(
                        UUID4::new(),
                        UnixNanos::default(),
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                    ),
                    worker,
                )
                .await
                .unwrap_or_default()
                .is_empty()
            }
        },
        Duration::from_secs(5),
    )
    .await;

    // Force a transparent reconnect. The execution loop keeps the prior
    // position cache across this lifecycle event, then lets the next complete
    // venue snapshot drive the diff.
    let subs_before_reconnect = state.subscribes().await.len();
    state.close_after_next_frame.store(true, Ordering::Relaxed);
    let reconnect_order = make_limit_order(
        "O-POSITION-RECONNECT",
        OrderSide::Buy,
        Quantity::from("0.0050"),
        Price::from("2361.31"),
        TimeInForce::Gtc,
        false,
        false,
    );
    let reconnect_client_order_id = reconnect_order.client_order_id();
    cache_order(&cache, reconnect_order);
    let _ = client.cancel_order(CancelOrder::new(
        trader_id(),
        Some(client_id()),
        strategy_id(),
        eth_perp_id(),
        reconnect_client_order_id,
        Some(VenueOrderId::from("1")),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    ));
    await_subscribe_count(&state, subs_before_reconnect + 4).await;

    state.push_frame(&json!({
        "type": "subscribed/account_all_positions",
        "channel": format!("account_all_positions:{TEST_ACCOUNT_INDEX}"),
        "transaction_time": 1,
        "positions": {},
        "shares": [],
        "last_funding_round": null,
        "last_funding_discount": null,
    }));

    let flat_report = next_event_matching(&mut rx, Duration::from_secs(2), |e| {
        matches!(
            e,
            ExecutionEvent::Report(ExecutionReport::Position(report))
                if report.instrument_id == eth_perp_id()
                    && report.position_side == PositionSide::Flat
                    && report.quantity.is_zero()
        )
    })
    .await
    .expect("flat position report after reconnect");

    let ExecutionEvent::Report(ExecutionReport::Position(flat_report)) = flat_report else {
        unreachable!("predicate only accepts position reports");
    };

    assert_eq!(flat_report.instrument_id, eth_perp_id());
    assert_eq!(flat_report.position_side, PositionSide::Flat);
    assert!(flat_report.quantity.is_zero());

    let positions = generate_position_status_reports(
        &client,
        &GeneratePositionStatusReports::new(
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
            None,
            None,
            None,
        ),
        worker,
    )
    .await
    .expect("position reports");
    assert!(
        positions.is_empty(),
        "empty position snapshot after reconnect must clear the prior cache, was {positions:?}",
    );

    client.disconnect().await.expect("disconnect");
}

async fn run_report_collection<T: 'static>(task: ExecutionReportTask<T>) -> anyhow::Result<T> {
    let core_thread = std::thread::current().id();

    tokio::spawn(async move {
        assert_ne!(std::thread::current().id(), core_thread);
        task.collection.await;
    })
    .await
    .expect("collection worker");

    assert_eq!(std::thread::current().id(), core_thread);
    (task.finish)()
}

async fn generate_order_status_report(
    client: &LighterExecutionClient,
    cmd: &GenerateOrderStatusReport,
    worker: bool,
) -> anyhow::Result<Option<OrderStatusReport>> {
    if worker {
        run_report_collection(
            client
                .generate_order_status_report_task(cmd)
                .expect("single-order hook"),
        )
        .await
    } else {
        client.generate_order_status_report(cmd).await
    }
}

async fn generate_order_status_reports(
    client: &LighterExecutionClient,
    cmd: &GenerateOrderStatusReports,
    worker: bool,
) -> anyhow::Result<Vec<OrderStatusReport>> {
    if worker {
        run_report_collection(
            client
                .generate_order_status_reports_task(cmd)
                .expect("bulk-order hook"),
        )
        .await
    } else {
        client.generate_order_status_reports(cmd).await
    }
}

async fn generate_fill_reports(
    client: &LighterExecutionClient,
    cmd: GenerateFillReports,
    worker: bool,
) -> anyhow::Result<Vec<FillReport>> {
    if worker {
        run_report_collection(client.generate_fill_reports_task(&cmd).expect("fill hook")).await
    } else {
        client.generate_fill_reports(cmd).await
    }
}

async fn generate_position_status_reports(
    client: &LighterExecutionClient,
    cmd: &GeneratePositionStatusReports,
    worker: bool,
) -> anyhow::Result<Vec<PositionStatusReport>> {
    if worker {
        run_report_collection(
            client
                .generate_position_status_reports_task(cmd)
                .expect("position hook"),
        )
        .await
    } else {
        client.generate_position_status_reports(cmd).await
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_report_task_fields_match_inline() {
    let (addr, state) = start_server().await;
    let (mut client, _rx, _cache) = build_client(addr);
    client.connect().await.expect("connect");
    *state.active_orders_response.lock().await = Some(http_orders_payload(
        &[http_order_fixture(
            "281476929510301",
            "47",
            "open",
            "0.0010",
        )],
        None,
    ));
    *state.trades_response.lock().await =
        Some(json!({"code":200,"trades":[http_trade_fixture(19_209_006_905, 47)]}));

    let orders = GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        true,
        Some(eth_perp_id()),
        None,
        None,
        None,
        None,
        None,
    );

    let inline = client.generate_order_status_reports(&orders).await.unwrap();
    let mut worker =
        run_report_collection(client.generate_order_status_reports_task(&orders).unwrap())
            .await
            .unwrap();
    assert_eq!(inline.len(), 1);
    assert_eq!(worker.len(), 1);
    assert_ne!(worker[0].report_id, inline[0].report_id);
    worker[0].report_id = inline[0].report_id;
    worker[0].ts_init = inline[0].ts_init;
    assert_eq!(worker, inline);

    let single = GenerateOrderStatusReport::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(eth_perp_id()),
        None,
        Some(VenueOrderId::from("281476929510301")),
        None,
        None,
        None,
    );

    let inline = client
        .generate_order_status_report(&single)
        .await
        .unwrap()
        .unwrap();
    let mut worker =
        run_report_collection(client.generate_order_status_report_task(&single).unwrap())
            .await
            .unwrap()
            .unwrap();
    assert_ne!(worker.report_id, inline.report_id);
    worker.report_id = inline.report_id;
    worker.ts_init = inline.ts_init;
    assert_eq!(worker, inline);

    let fills = GenerateFillReports::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(eth_perp_id()),
        None,
        None,
        None,
        None,
        None,
        None,
    );

    let inline = client.generate_fill_reports(fills.clone()).await.unwrap();
    let mut worker = run_report_collection(client.generate_fill_reports_task(&fills).unwrap())
        .await
        .unwrap();
    assert_eq!(inline.len(), 1);
    assert_eq!(worker.len(), 1);
    assert_ne!(worker[0].report_id, inline[0].report_id);
    worker[0].report_id = inline[0].report_id;
    worker[0].ts_init = inline[0].ts_init;
    assert_eq!(worker, inline);

    let positions = GeneratePositionStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
        None,
        None,
        None,
    );

    let inline = client
        .generate_position_status_reports(&positions)
        .await
        .unwrap();
    let worker = run_report_collection(
        client
            .generate_position_status_reports_task(&positions)
            .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(worker, inline);
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::finish(false, false)]
#[case::discard(true, false)]
#[case::stop(false, true)]
#[tokio::test(flavor = "multi_thread")]
async fn test_fill_report_task_finalizes_against_current_live_delivery(
    #[case] discard: bool,
    #[case] stop: bool,
) {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, _cache) = build_client(addr);
    client.connect().await.unwrap();
    await_subscribe_count(&state, 4).await;
    let trade = http_trade_fixture(19_209_006_906, 48);
    *state.trades_response.lock().await = Some(json!({"code":200,"trades":[trade.clone()]}));

    let cmd = GenerateFillReports::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(eth_perp_id()),
        None,
        None,
        None,
        None,
        None,
        None,
    );

    let task = client.generate_fill_reports_task(&cmd).unwrap();

    tokio::spawn(task.collection).await.unwrap();

    if stop {
        client.reset().unwrap();
        let error = (task.finish)().unwrap_err();
        assert_eq!(error.to_string(), "Lighter report session stopped");
        client.disconnect().await.unwrap();
        return;
    }

    let result = if discard {
        drop(task.finish);
        None
    } else {
        Some(task.finish)
    };

    state.push_frame(&json!({"type":"update/account_all_trades", "channel":format!("account_all_trades:{TEST_ACCOUNT_INDEX}"), "trades":{"0":[trade]}}));

    let event = next_event_matching(&mut rx, Duration::from_secs(2), |event| {
        matches!(event, ExecutionEvent::Report(ExecutionReport::Fill(_)))
    })
    .await
    .expect("collection must not mark trade reconciled");

    let ExecutionEvent::Report(ExecutionReport::Fill(report)) = event else {
        unreachable!()
    };

    assert_eq!(report.trade_id, TradeId::from("19209006906"));

    if let Some(finish) = result {
        assert_eq!(finish().unwrap(), Vec::<FillReport>::new());
    }

    client.disconnect().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn test_position_report_task_reads_snapshot_at_finish() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, _cache) = build_client(addr);
    client.connect().await.unwrap();
    await_subscribe_count(&state, 4).await;

    let cmd = GeneratePositionStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(eth_perp_id()),
        None,
        None,
        None,
        None,
        None,
    );

    let task = client.generate_position_status_reports_task(&cmd).unwrap();

    tokio::spawn(task.collection).await.unwrap();
    let mut snapshot = load_json("ws_account_all_positions_update.json");
    snapshot["type"] = json!("subscribed/account_all_positions");
    snapshot["positions"]["0"]["sign"] = json!(-1);
    state.push_frame(&snapshot);
    next_event_matching(&mut rx, Duration::from_secs(2), |event| matches!(event, ExecutionEvent::Report(ExecutionReport::Position(report)) if report.position_side == PositionSide::Short)).await.unwrap();
    let expected = client.generate_position_status_reports(&cmd).await.unwrap();
    let actual = (task.finish)().unwrap();
    assert_eq!(actual.len(), 1);
    assert_eq!(actual[0].quantity, Quantity::from("1.5000"));
    assert_eq!(actual[0].position_side, PositionSide::Short);
    assert_eq!(actual, expected);
    client.disconnect().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn test_fill_report_task_keeps_owned_instruments_during_update() {
    let (addr, state) = start_server().await;
    let (mut client, _rx, cache) = build_client(addr);
    client.connect().await.unwrap();

    let cmd = GenerateFillReports::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(eth_perp_id()),
        None,
        None,
        None,
        None,
        None,
        None,
    );

    let task = client.generate_fill_reports_task(&cmd).unwrap();
    let mut response = state.trades_response.lock().await;
    *response = Some(json!({"code":200,"trades":[http_trade_fixture(19_209_006_908, 49)]}));

    let worker = tokio::spawn(task.collection);
    wait_until_async(
        || async { state.trades_calls.load(Ordering::Relaxed) == 1 },
        Duration::from_secs(2),
    )
    .await;

    let InstrumentAny::CryptoPerpetual(mut instrument) =
        cache.borrow().instrument(&eth_perp_id()).unwrap().clone()
    else {
        unreachable!()
    };

    instrument.size_precision = 5;
    instrument.size_increment = Quantity::from("0.00001");
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CryptoPerpetual(instrument))
        .unwrap();
    drop(response);
    worker.await.unwrap();
    let reports = (task.finish)().unwrap();
    let updated = client.generate_fill_reports(cmd).await.unwrap();
    assert_eq!(reports.len(), 1);
    assert_eq!(updated.len(), 1);
    assert_eq!(reports[0].last_qty.precision, 4);
    assert_eq!(updated[0].last_qty.precision, 5);
    assert_eq!(
        reports[0].last_qty.as_decimal(),
        updated[0].last_qty.as_decimal()
    );
    assert_eq!(reports[0].trade_id, TradeId::from("19209006908"));
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::single(0)]
#[case::bulk(1)]
#[case::fills(2)]
#[case::positions(3)]
#[tokio::test(flavor = "multi_thread")]
async fn test_report_task_rejects_receipt_after_disconnect(#[case] kind: u8) {
    let (addr, _state) = start_server().await;
    let (mut client, _rx, _cache) = build_client(addr);
    client.connect().await.unwrap();

    let error = match kind {
        0 => {
            let cmd = GenerateOrderStatusReport::new(
                UUID4::new(),
                UnixNanos::default(),
                Some(eth_perp_id()),
                None,
                Some(VenueOrderId::from("281476929510301")),
                None,
                None,
                None,
            );

            let task = client.generate_order_status_report_task(&cmd).unwrap();

            tokio::spawn(task.collection).await.unwrap();
            client.disconnect().await.unwrap();
            (task.finish)().unwrap_err()
        }
        1 => {
            let cmd = GenerateOrderStatusReports::new(
                UUID4::new(),
                UnixNanos::default(),
                true,
                Some(eth_perp_id()),
                None,
                None,
                None,
                None,
                None,
            );

            let task = client.generate_order_status_reports_task(&cmd).unwrap();

            tokio::spawn(task.collection).await.unwrap();
            client.disconnect().await.unwrap();
            (task.finish)().unwrap_err()
        }
        2 => {
            let cmd = GenerateFillReports::new(
                UUID4::new(),
                UnixNanos::default(),
                Some(eth_perp_id()),
                None,
                None,
                None,
                None,
                None,
                None,
            );

            let task = client.generate_fill_reports_task(&cmd).unwrap();

            tokio::spawn(task.collection).await.unwrap();
            client.disconnect().await.unwrap();
            (task.finish)().unwrap_err()
        }
        3 => {
            let cmd = GeneratePositionStatusReports::new(
                UUID4::new(),
                UnixNanos::default(),
                Some(eth_perp_id()),
                None,
                None,
                None,
                None,
                None,
            );

            let task = client.generate_position_status_reports_task(&cmd).unwrap();

            tokio::spawn(task.collection).await.unwrap();
            client.disconnect().await.unwrap();
            (task.finish)().unwrap_err()
        }
        _ => unreachable!(),
    };

    assert_eq!(error.to_string(), "Lighter report session stopped");
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_bulk_report_task_records_discovered_markets_only_at_finish(
    #[values(false, true)] partial: bool,
    #[values(false, true)] stop: bool,
) {
    let (addr, state) = start_server().await;
    let (mut client, _rx, _cache) = build_client(addr);
    client.connect().await.unwrap();
    let mut row = http_order_fixture("281476929510306", "52", "open", "0.0000");
    if partial {
        row["market_index"] = json!(999);
    }

    *state.active_orders_response.lock().await = Some(http_orders_payload(&[row], None));

    let scoped = GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        true,
        Some(eth_perp_id()),
        None,
        None,
        None,
        None,
        None,
    );

    let task = client.generate_order_status_reports_task(&scoped).unwrap();

    tokio::spawn(task.collection).await.unwrap();
    *state.active_orders_response.lock().await = Some(http_orders_payload(&[], None));

    let unscoped = GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        true,
        None,
        None,
        None,
        None,
        None,
        None,
    );

    let before = client
        .generate_order_status_reports(&unscoped)
        .await
        .unwrap();
    assert!(before.is_empty());
    assert_eq!(state.inactive_orders_calls.load(Ordering::Relaxed), 1);
    assert_eq!(state.active_orders_calls.load(Ordering::Relaxed), 1);

    if stop {
        client.reset().unwrap();
    }

    let result = (task.finish)();

    if stop {
        assert_eq!(
            result.unwrap_err().to_string(),
            "Lighter report session stopped"
        );
    } else if partial {
        assert_eq!(
            result.unwrap_err().to_string(),
            "incomplete Lighter order reports: failed to parse Lighter active order 281476929510306 for market_index=0",
        );
    } else {
        let reports = result.unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(
            reports[0].venue_order_id,
            VenueOrderId::from("281476929510306")
        );
    }

    let after = client
        .generate_order_status_reports(&unscoped)
        .await
        .unwrap();
    assert!(after.is_empty());
    assert_eq!(
        state.inactive_orders_calls.load(Ordering::Relaxed),
        if stop { 2 } else { 1 }
    );
    assert_eq!(
        state.active_orders_calls.load(Ordering::Relaxed),
        if stop { 1 } else { 2 }
    );
    client.disconnect().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn test_bulk_report_task_restores_identity_from_current_cache() {
    let (addr, state) = start_server().await;
    let (mut client, _rx, cache) = build_client(addr);
    client.connect().await.unwrap();
    let venue_order_id = VenueOrderId::from("281476929510305");
    *state.active_orders_response.lock().await = Some(http_orders_payload(
        &[http_order_fixture(
            venue_order_id.as_str(),
            "51",
            "open",
            "0.0000",
        )],
        None,
    ));

    let cmd = GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        true,
        Some(eth_perp_id()),
        None,
        None,
        None,
        None,
        None,
    );

    let task = client.generate_order_status_reports_task(&cmd).unwrap();

    tokio::spawn(task.collection).await.unwrap();
    let order = make_limit_order(
        "O-RESTORED-AFTER-COLLECTION",
        OrderSide::Buy,
        Quantity::from("0.0050"),
        Price::from("2361.31"),
        TimeInForce::Gtc,
        false,
        false,
    );
    let client_order_id = order.client_order_id();
    cache_order(&cache, order);
    cache
        .borrow_mut()
        .update_order(&OrderEventAny::Accepted(OrderAccepted::new(
            trader_id(),
            strategy_id(),
            eth_perp_id(),
            client_order_id,
            venue_order_id,
            account_id(),
            UUID4::new(),
            UnixNanos::from(1),
            UnixNanos::from(1),
            false,
            None,
        )))
        .unwrap();
    let reports = (task.finish)().unwrap();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].client_order_id, Some(client_order_id));
    assert_eq!(reports[0].venue_order_id, venue_order_id);
    assert_eq!(reports[0].order_status, OrderStatus::Accepted);
    assert_eq!(
        cache
            .borrow()
            .order_owned(&client_order_id)
            .unwrap()
            .status(),
        OrderStatus::Accepted
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::empty(0, None, None, false, vec![])]
#[case::single(1, None, None, false, vec![1])]
#[case::full(15, None, None, false, vec![15])]
#[case::spill(16, None, None, false, vec![15, 1])]
#[case::two_full(30, None, None, false, vec![15, 15])]
#[case::three(31, None, None, false, vec![15, 15, 1])]
#[case::invalid_submit(32, Some(15), None, false, vec![15, 15, 1])]
#[case::invalid_modify(31, None, Some(15), false, vec![15, 15, 1])]
#[case::invalid_cancel(31, None, None, true, vec![15, 15, 1])]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_order_batches_chunk_commands(
    #[case] count: usize,
    #[case] invalid_submit: Option<usize>,
    #[case] invalid_modify: Option<usize>,
    #[case] invalid_cancel: bool,
    #[case] sizes: Vec<usize>,
) {
    let (addr, state) = start_server().await;
    *state.account_type.lock().await = Some(1);
    let mut config = build_config(addr);
    config.sendtx_quota_per_min = Some(9);
    // Keep REST confirmation probes outside the transaction quota test
    config.rest_quota_per_min = Some(600_000);
    let (mut client, mut rx, cache) = build_client_with(config);
    client.connect().await.unwrap();

    let orders: Vec<_> = (0..count)
        .map(|i| {
            make_limit_order(
                &format!("O-CHUNKS-{i}"),
                OrderSide::Buy,
                Quantity::from(
                    format!(
                        "{:.4}",
                        Decimal::new(
                            if invalid_submit == Some(i) {
                                1
                            } else {
                                50 + i as i64
                            },
                            4
                        )
                    )
                    .as_str(),
                ),
                Price::from(format!("{:.2}", Decimal::new(236_131 + i as i64, 2)).as_str()),
                TimeInForce::Gtc,
                true,
                false,
            )
        })
        .collect();

    for order in &orders {
        cache_order(&cache, order.clone());
    }

    client
        .submit_order_list(submit_order_list_command(&orders, "OL-CHUNKS"))
        .unwrap();
    let valid: Vec<_> = orders
        .iter()
        .enumerate()
        .filter(|(i, _)| invalid_submit != Some(*i))
        .map(|(_, order)| order)
        .collect();
    assert_chunked_submit_events(&mut rx, &cache, &orders, &valid, invalid_submit).await;

    if !sizes.is_empty() {
        await_send_tx_count(&state, sizes.len()).await;
    }

    let frames = state.send_txs().await;
    let infos = assert_order_batches(&frames, &sizes, 14, TEST_NEXT_NONCE);
    let mut entries = Vec::new();
    let mut venues = Vec::new();

    for (i, (order, info)) in valid.iter().zip(&infos).enumerate() {
        assert_eq!(
            Decimal::from(info["BaseAmount"].as_i64().unwrap()),
            order.quantity().as_decimal() * Decimal::from(10_000)
        );
        assert_eq!(
            Decimal::from(info["Price"].as_i64().unwrap()),
            order.price().unwrap().as_decimal() * Decimal::from(100)
        );
        assert_eq!(info["IsAsk"], 0);
        assert_eq!(info["TimeInForce"], 2);
        assert_eq!(info["ReduceOnly"], 0);
        let index = info["ClientOrderIndex"].as_i64().unwrap();
        let venue = VenueOrderId::from(format!("{}", 281_476_929_610_000_i64 + i as i64));
        let mut entry = account_all_orders_open_entry(
            index,
            venue.as_str(),
            &index.to_string(),
            info["Nonce"].as_i64().unwrap(),
        );
        entry["order_index"] = json!(venue.as_str().parse::<i64>().unwrap());
        entry["initial_base_amount"] = json!(order.quantity().to_string());
        entry["remaining_base_amount"] = entry["initial_base_amount"].clone();
        entry["price"] = json!(order.price().unwrap().to_string());
        entry["base_size"] = info["BaseAmount"].clone();
        entry["base_price"] = info["Price"].clone();
        entries.push(entry);
        venues.push(venue);
    }

    state.push_frame(&json!({"type":"update/account_all_orders", "channel":format!("account_all_orders:{TEST_ACCOUNT_INDEX}"), "orders":{"0":entries}}));

    for (i, order) in valid.iter().enumerate() {
        let event = next_order_event(&mut rx, Duration::from_secs(5))
            .await
            .unwrap();
        cache.borrow_mut().update_order(&event).unwrap();

        let OrderEventAny::Accepted(e) = event else {
            panic!("expected Accepted, was {event:?}");
        };

        assert_eq!(e.client_order_id, order.client_order_id());
        assert_eq!(e.venue_order_id, venues[i]);
        assert_eq!(e.instrument_id, eth_perp_id());
        assert_eq!(e.strategy_id, strategy_id());
    }

    let modifies: Vec<_> = valid
        .iter()
        .enumerate()
        .map(|(i, order)| {
            cache
                .borrow_mut()
                .update_order(&OrderEventAny::PendingUpdate(OrderPendingUpdate::new(
                    trader_id(),
                    strategy_id(),
                    eth_perp_id(),
                    order.client_order_id(),
                    Some(account_id()),
                    UUID4::new(),
                    UnixNanos::default(),
                    UnixNanos::default(),
                    false,
                    Some(venues[i]),
                    None,
                    None,
                )))
                .unwrap();

            ModifyOrder::new(
                trader_id(),
                Some(client_id()),
                strategy_id(),
                eth_perp_id(),
                order.client_order_id(),
                Some(venues[i]),
                Some(Quantity::from(
                    format!(
                        "{:.4}",
                        Decimal::new(
                            if invalid_modify == Some(i) {
                                1
                            } else {
                                100 + i as i64
                            },
                            4
                        )
                    )
                    .as_str(),
                )),
                Some(Price::from(
                    format!("{:.2}", Decimal::new(240_101 + i as i64, 2)).as_str(),
                )),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            )
        })
        .collect();

    let baseline = frames.len();
    client
        .batch_modify_orders(BatchModifyOrders::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            eth_perp_id(),
            modifies.clone(),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();

    let modify_sizes = if invalid_modify.is_some() {
        vec![15, 15]
    } else {
        sizes.clone()
    };

    if !modify_sizes.is_empty() {
        await_send_tx_count(&state, baseline + modify_sizes.len()).await;
    }

    let frames = state.send_txs().await;
    let infos = assert_order_batches(
        &frames[baseline..],
        &modify_sizes,
        17,
        TEST_NEXT_NONCE + valid.len() as i64,
    );
    let supported: Vec<_> = modifies
        .iter()
        .enumerate()
        .filter(|(i, _)| invalid_modify != Some(*i))
        .collect();

    for ((i, modify), info) in supported.iter().zip(&infos) {
        assert_eq!(info["Index"], venues[*i].as_str().parse::<i64>().unwrap());
        assert_eq!(
            Decimal::from(info["BaseAmount"].as_i64().unwrap()),
            modify.quantity.unwrap().as_decimal() * Decimal::from(10_000)
        );
        assert_eq!(
            Decimal::from(info["Price"].as_i64().unwrap()),
            modify.price.unwrap().as_decimal() * Decimal::from(100)
        );
        assert_eq!(info["TriggerPrice"], 0);
        entries[*i]["price"] = json!(modify.price.unwrap().to_string());
        entries[*i]["base_price"] = info["Price"].clone();
        entries[*i]["initial_base_amount"] = json!(modify.quantity.unwrap().to_string());
        entries[*i]["remaining_base_amount"] = entries[*i]["initial_base_amount"].clone();
        entries[*i]["base_size"] = info["BaseAmount"].clone();
    }

    for info in &infos {
        state.tx_responses_by_nonce.lock().await.insert(
            info["Nonce"].as_i64().unwrap(),
            json!({"status":2,"event_info":json!({"ae":""}).to_string()}),
        );
    }

    *state.active_orders_response.lock().await = Some(http_orders_payload(&entries, None));
    state.push_frame(&json!({"type":"update/account_all_orders", "channel":format!("account_all_orders:{TEST_ACCOUNT_INDEX}"), "orders":{"0":entries}}));
    assert_chunked_modify_events(&mut rx, &cache, &modifies, &supported, invalid_modify).await;

    let mut cancels: Vec<_> = valid
        .iter()
        .enumerate()
        .map(|(i, order)| {
            cache
                .borrow_mut()
                .update_order(&OrderEventAny::PendingCancel(OrderPendingCancel::new(
                    trader_id(),
                    strategy_id(),
                    eth_perp_id(),
                    order.client_order_id(),
                    Some(account_id()),
                    UUID4::new(),
                    UnixNanos::default(),
                    UnixNanos::default(),
                    false,
                    Some(venues[i]),
                    None,
                )))
                .unwrap();

            CancelOrder::new(
                trader_id(),
                Some(client_id()),
                strategy_id(),
                eth_perp_id(),
                order.client_order_id(),
                Some(venues[i]),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            )
        })
        .collect();

    let invalid_cancel_id = ClientOrderId::from("O-CHUNKS-CANCEL-NOT-CACHED");

    if invalid_cancel {
        cancels.insert(
            15,
            CancelOrder::new(
                trader_id(),
                Some(client_id()),
                strategy_id(),
                eth_perp_id(),
                invalid_cancel_id,
                Some(VenueOrderId::from("999")),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ),
        );
    }

    let baseline = frames.len();
    client
        .batch_cancel_orders(BatchCancelOrders::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            eth_perp_id(),
            cancels,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();

    if invalid_cancel {
        let event = next_order_event(&mut rx, Duration::from_secs(5))
            .await
            .unwrap();

        let OrderEventAny::CancelDenied(e) = event else {
            panic!("expected CancelDenied, was {event:?}");
        };

        assert_eq!(e.client_order_id, invalid_cancel_id);
        assert_eq!(e.venue_order_id, Some(VenueOrderId::from("999")));
        let error = cache
            .borrow()
            .try_order(&invalid_cancel_id)
            .err()
            .unwrap()
            .to_string();
        assert_eq!(
            e.reason.as_str(),
            format!("Lighter cancel_order failed: {error}")
        );
    }

    if !sizes.is_empty() {
        await_send_tx_count(&state, baseline + sizes.len()).await;
    }

    let frames = state.send_txs().await;
    let infos = assert_order_batches(
        &frames[baseline..],
        &sizes,
        15,
        TEST_NEXT_NONCE + (valid.len() + supported.len()) as i64,
    );

    for (i, info) in infos.iter().enumerate() {
        assert_eq!(info["Index"], venues[i].as_str().parse::<i64>().unwrap());
        entries[i]["status"] = json!("canceled");
    }

    state.push_frame(&json!({"type":"update/account_all_orders", "channel":format!("account_all_orders:{TEST_ACCOUNT_INDEX}"), "orders":{"0":entries}}));

    assert_chunked_cancel_events(&mut rx, &cache, &valid, &venues).await;

    assert!(
        next_order_event(&mut rx, Duration::from_millis(100))
            .await
            .is_none()
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::first(0, 21727, None)]
#[case::middle(1, 21727, None)]
#[case::last(2, 21727, None)]
#[case::middle_invalid_nonce(1, 21104, Some(TEST_NEXT_NONCE + 31))]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_order_batches_chunk_rejections_are_isolated(
    #[case] rejected_chunk: usize,
    #[case] rejection_code: i64,
    #[case] refreshed_nonce: Option<i64>,
) {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.unwrap();

    let orders: Vec<_> = (0..31)
        .map(|i| {
            make_limit_order(
                &format!("O-CHUNK-REJECT-{i}"),
                OrderSide::Buy,
                Quantity::from("0.0050"),
                Price::from("2361.31"),
                TimeInForce::Gtc,
                true,
                false,
            )
        })
        .collect();

    for order in &orders {
        cache_order(&cache, order.clone());
    }

    let mut completions = state.send_tx_completed.subscribe();
    *state.next_send_tx_ack.lock().await = Some(Value::Null);
    client
        .submit_order_list(submit_order_list_command(&orders, "OL-CHUNK-REJECT"))
        .unwrap();
    let sizes = [15, 15, 1];
    for i in 0..sizes.len() {
        await_send_tx_count(&state, i + 1).await;
        await_send_tx_completions(&mut completions, 1).await;
        let frames = state.send_txs().await;
        let frame = &frames[i];
        let hashes: Vec<_> = batch_tx_infos(frame)
            .iter()
            .map(|info| order_tx_hash(14, info, state.chain_id.load(Ordering::Relaxed)))
            .collect();
        *state.next_send_tx_ack.lock().await = Some(Value::Null);

        if i == rejected_chunk
            && let Some(nonce) = refreshed_nonce
        {
            state.next_nonce.store(nonce, Ordering::Release);
        }

        state.push_frame(&json!({
            "type":"jsonapi/sendtxbatch", "id":frame["data"]["id"],
            "code":if i == rejected_chunk {rejection_code} else {200},
            "message":"chunk rejected", "tx_hash":hashes,
        }));
    }

    let mut submitted = Vec::new();
    let mut rejected = Vec::new();

    for _ in 0..orders.len() + sizes[rejected_chunk] {
        match next_order_event(&mut rx, Duration::from_secs(5))
            .await
            .unwrap()
        {
            OrderEventAny::Submitted(e) => submitted.push(e.client_order_id),
            OrderEventAny::Rejected(e) => {
                assert_eq!(
                    e.reason.as_str(),
                    format!("LIGHTER_{rejection_code}: chunk rejected"),
                );
                assert_eq!(e.instrument_id, eth_perp_id());
                assert_eq!(e.strategy_id, strategy_id());
                rejected.push(e.client_order_id);
            }
            other => panic!("unexpected chunk rejection event: {other:?}"),
        }
    }

    let frames = state.send_txs().await;
    let mut infos = Vec::new();
    let mut nonce = TEST_NEXT_NONCE;

    for (i, frame) in frames.iter().enumerate() {
        infos.extend(assert_order_batches(
            std::slice::from_ref(frame),
            &sizes[i..=i],
            14,
            nonce,
        ));

        nonce = if i == rejected_chunk {
            refreshed_nonce.unwrap_or(nonce)
        } else {
            nonce + sizes[i] as i64
        };
    }

    let mut indices: Vec<_> = infos
        .iter()
        .map(|info| info["ClientOrderIndex"].as_i64().unwrap())
        .collect();
    indices.sort_unstable();
    indices.dedup();
    assert_eq!(indices.len(), orders.len());
    assert_eq!(
        submitted,
        orders
            .iter()
            .map(|order| order.client_order_id())
            .collect::<Vec<_>>()
    );
    let first = sizes[..rejected_chunk].iter().sum::<usize>();
    let mut expected: Vec<_> = orders[first..first + sizes[rejected_chunk]]
        .iter()
        .map(|order| order.client_order_id())
        .collect();
    expected.sort();
    rejected.sort();
    assert_eq!(rejected, expected);
    assert!(
        next_order_event(&mut rx, Duration::from_millis(100))
            .await
            .is_none()
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::delayed_ack(false)]
#[case::lost_ack(true)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_order_batches_chunk_interleaves_with_single(#[case] lost_ack: bool) {
    let (addr, state) = start_server().await;
    let mut config = build_config(addr);
    config.sendtx_quota_per_min = Some(24_000);
    let (mut client, mut rx, cache) = build_client_with(config);
    client.connect().await.unwrap();

    let orders: Vec<_> = (0..32)
        .map(|i| {
            make_limit_order(
                &format!("O-CHUNK-SINGLE-{i}"),
                OrderSide::Buy,
                Quantity::from("0.0050"),
                Price::from(format!("{:.2}", Decimal::new(236_131 + i, 2)).as_str()),
                TimeInForce::Gtc,
                true,
                false,
            )
        })
        .collect();

    for order in &orders {
        cache_order(&cache, order.clone());
    }

    let mut completions = state.send_tx_completed.subscribe();
    *state.next_send_tx_ack.lock().await = Some(Value::Null);
    client
        .submit_order_list(submit_order_list_command(&orders[..31], "OL-CHUNK-SINGLE"))
        .unwrap();
    await_send_tx_count(&state, 1).await;
    await_send_tx_completions(&mut completions, 1).await;
    *state.next_send_tx_ack.lock().await = Some(Value::Null);
    client.submit_order(submit_command(&orders[31])).unwrap();
    await_send_tx_count(&state, 2).await;
    let frames = state.send_txs().await;
    assert_order_batches(&frames[..1], &[15], 14, TEST_NEXT_NONCE);
    assert_eq!(send_tx_type(&frames[1]), 14);
    assert_eq!(send_tx_info(&frames[1])["Nonce"], TEST_NEXT_NONCE + 15);
    let single = send_tx_info(&frames[1]);
    state.push_frame(&json!({"type":"jsonapi/sendtx", "code":200, "tx_hash":order_tx_hash(14, &single, state.chain_id.load(Ordering::Relaxed))}));
    let first = &frames[0];
    if !lost_ack {
        let hashes: Vec<_> = batch_tx_infos(first)
            .iter()
            .map(|info| order_tx_hash(14, info, state.chain_id.load(Ordering::Relaxed)))
            .collect();
        state.push_frame(&json!({"type":"jsonapi/sendtxbatch", "id":first["data"]["id"], "code":200, "tx_hash":hashes}));
    }

    wait_until_async(
        || {
            let state = Arc::clone(&state);
            async move { state.send_txs().await.len() == 4 }
        },
        Duration::from_secs(15),
    )
    .await;

    let frames = state.send_txs().await;
    let mut infos = batch_tx_infos(&frames[0]);
    infos.push(send_tx_info(&frames[1]));
    infos.extend(assert_order_batches(
        &frames[2..],
        &[15, 1],
        14,
        TEST_NEXT_NONCE + 16,
    ));

    for (i, info) in infos.iter().enumerate() {
        assert_eq!(info["Nonce"], TEST_NEXT_NONCE + i as i64);
    }

    let mut prices: Vec<_> = infos
        .iter()
        .map(|info| info["Price"].as_i64().unwrap())
        .collect();
    prices.sort_unstable();
    assert_eq!(prices, (236_131..236_163).collect::<Vec<_>>());
    let mut submitted = Vec::new();

    for _ in &orders {
        let event = next_order_event(&mut rx, Duration::from_secs(5))
            .await
            .unwrap();

        let OrderEventAny::Submitted(e) = event else {
            panic!("expected Submitted, was {event:?}");
        };

        submitted.push(e.client_order_id);
    }

    submitted.sort();
    let mut expected: Vec<_> = orders.iter().map(|order| order.client_order_id()).collect();
    expected.sort();
    assert_eq!(submitted, expected);
    assert!(
        next_order_event(&mut rx, Duration::from_millis(100))
            .await
            .is_none()
    );
    client.disconnect().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_order_batches_chunk_disconnect_stops_queued_children() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.unwrap();

    let orders: Vec<_> = (0..31)
        .map(|i| {
            make_limit_order(
                &format!("O-CHUNK-DISCONNECT-{i}"),
                OrderSide::Buy,
                Quantity::from("0.0050"),
                Price::from("2361.31"),
                TimeInForce::Gtc,
                true,
                false,
            )
        })
        .collect();

    for order in &orders {
        cache_order(&cache, order.clone());
    }

    *state.next_send_tx_ack.lock().await = Some(Value::Null);
    client
        .submit_order_list(submit_order_list_command(&orders, "OL-CHUNK-DISCONNECT"))
        .unwrap();
    await_send_tx_count(&state, 1).await;
    client.disconnect().await.unwrap();
    assert_order_batches(&state.send_txs().await, &[15], 14, TEST_NEXT_NONCE);

    for order in &orders[..15] {
        let event = next_order_event(&mut rx, Duration::from_secs(2))
            .await
            .unwrap();

        let OrderEventAny::Submitted(e) = event else {
            panic!("expected Submitted, was {event:?}");
        };

        assert_eq!(e.client_order_id, order.client_order_id());
    }

    assert!(
        next_order_event(&mut rx, Duration::from_millis(250))
            .await
            .is_none()
    );
    assert_eq!(state.send_txs().await.len(), 1);
}

async fn assert_chunked_submit_events(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    cache: &Rc<RefCell<Cache>>,
    orders: &[OrderAny],
    valid: &[&OrderAny],
    invalid_submit: Option<usize>,
) {
    let mut submitted = Vec::new();
    let mut denied = Vec::new();

    for _ in orders {
        let event = next_order_event(rx, Duration::from_secs(5)).await.unwrap();
        cache.borrow_mut().update_order(&event).unwrap();

        match event {
            OrderEventAny::Submitted(e) => submitted.push(e.client_order_id),
            OrderEventAny::Denied(e) => {
                assert_eq!(
                    Some(e.client_order_id),
                    invalid_submit.map(|i| orders[i].client_order_id())
                );
                assert!(e.reason.contains("below Lighter min_quote_amount"));
                denied.push(e.client_order_id);
            }
            other => panic!("unexpected chunked submit event: {other:?}"),
        }
    }

    let expected_ids: Vec<_> = valid.iter().map(|order| order.client_order_id()).collect();
    assert_eq!(submitted, expected_ids);
    assert_eq!(
        denied,
        invalid_submit.map_or_default(|i| vec![orders[i].client_order_id()])
    );
}

async fn assert_chunked_modify_events(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    cache: &Rc<RefCell<Cache>>,
    modifies: &[ModifyOrder],
    supported: &[(usize, &ModifyOrder)],
    invalid_modify: Option<usize>,
) {
    let mut updated = Vec::new();
    let mut rejected = Vec::new();

    for _ in modifies {
        let event = next_order_event(rx, Duration::from_secs(5)).await.unwrap();
        cache.borrow_mut().update_order(&event).unwrap();

        match event {
            OrderEventAny::Updated(e) => {
                let modify = modifies
                    .iter()
                    .find(|modify| modify.client_order_id == e.client_order_id)
                    .unwrap();
                assert_eq!(e.venue_order_id, modify.venue_order_id);
                assert_eq!(e.price, modify.price);
                assert_eq!(e.quantity, modify.quantity.unwrap());
                assert_eq!(e.trigger_price, None);
                updated.push(e.client_order_id);
            }
            OrderEventAny::ModifyDenied(e) => {
                assert_eq!(
                    Some(e.client_order_id),
                    invalid_modify.map(|i| modifies[i].client_order_id)
                );
                assert_eq!(
                    e.causation_id,
                    invalid_modify.map(|i| modifies[i].command_id)
                );
                assert!(e.reason.contains("below Lighter min_quote_amount"));
                rejected.push(e.client_order_id);
            }
            other => panic!("unexpected chunked modify event: {other:?}"),
        }
    }

    let mut expected: Vec<_> = supported
        .iter()
        .map(|(_, modify)| modify.client_order_id)
        .collect();
    expected.sort();
    updated.sort();
    assert_eq!(updated, expected);
    assert_eq!(
        rejected,
        invalid_modify.map_or_default(|i| vec![modifies[i].client_order_id])
    );
}

async fn assert_chunked_cancel_events(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    cache: &Rc<RefCell<Cache>>,
    valid: &[&OrderAny],
    venues: &[VenueOrderId],
) {
    for (i, order) in valid.iter().enumerate() {
        let event = next_order_event(rx, Duration::from_secs(5)).await.unwrap();
        cache.borrow_mut().update_order(&event).unwrap();

        let OrderEventAny::Canceled(e) = event else {
            panic!("expected Canceled, was {event:?}");
        };

        assert_eq!(e.client_order_id, order.client_order_id());
        assert_eq!(e.venue_order_id, Some(venues[i]));
        let cache = cache.borrow();
        let order = cache.order(&order.client_order_id()).unwrap();
        assert_eq!(order.status(), OrderStatus::Canceled);
        assert_eq!(order.filled_qty(), Quantity::zero(4));
    }
}

fn assert_order_batches(
    frames: &[Value],
    sizes: &[usize],
    tx_type: u8,
    nonce_start: i64,
) -> Vec<Value> {
    assert_eq!(frames.len(), sizes.len());
    let mut infos = Vec::new();
    let mut ids = Vec::new();

    for (frame, size) in frames.iter().zip(sizes) {
        let batch = batch_tx_infos(frame);
        let types: Vec<u8> =
            serde_json::from_str(frame["data"]["tx_types"].as_str().unwrap()).unwrap();
        assert_eq!(batch.len(), *size);
        assert_eq!(types, vec![tx_type; *size]);
        ids.push(frame["data"]["id"].as_str().unwrap());
        infos.extend(batch);
    }

    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), frames.len());

    for (i, info) in infos.iter().enumerate() {
        assert_eq!(info["AccountIndex"], TEST_ACCOUNT_INDEX);
        assert_eq!(info["ApiKeyIndex"], TEST_API_KEY_INDEX);
        assert_eq!(info["MarketIndex"], TEST_MARKET_INDEX);
        assert_eq!(info["Nonce"], nonce_start + i as i64);
    }

    infos
}

#[rstest]
#[case::order_then_transaction(true)]
#[case::transaction_then_order(false)]
#[tokio::test(flavor = "multi_thread")]
async fn test_account_tx_confirms_modify_without_rest(
    #[case] order_first: bool,
    #[values(false, true)] missing_ack: bool,
    #[values("returned-signature", "")] signature: &str,
    #[values((None, None), (Some(91), Some(91)), (Some(91), None))] versions: (
        Option<u64>,
        Option<u64>,
    ),
) {
    let (order_version, echo_version) = versions;
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.unwrap();
    let id = ClientOrderId::from("O-STREAM-MODIFY");
    let (index, venue) = seed_open_order(
        &client,
        &cache,
        &state,
        &mut rx,
        id.as_str(),
        "281476929510118",
    )
    .await;

    if missing_ack {
        *state.next_send_tx_ack.lock().await = Some(Value::Null);
    }

    let calls_before = state.tx_calls.load(Ordering::Relaxed);
    let mut command = modify_command(id, venue, "2400.00");
    command.params = order_version
        .map(|version| serde_json::from_value(json!({"order_version": version})).unwrap());
    client.modify_order(command).unwrap();
    await_send_tx_count(&state, 2).await;
    let mut info = send_tx_info(&state.send_txs().await[1]);
    let hash = order_tx_hash(17, &info, state.chain_id.load(Ordering::Relaxed));
    info["Sig"] = json!(signature);
    info["L1Sig"] = json!(signature);
    let mut transaction = load_json("ws_account_tx_update.json");
    transaction["channel"] = json!(format!("account_tx:{TEST_ACCOUNT_INDEX}"));
    transaction["txs"][0]["hash"] = json!(format!("0X{}", hash.to_uppercase()));
    transaction["txs"][0]["info"] = json!(info.to_string());
    transaction["txs"][0]["transaction_time"] = json!(1_777_941_383_577_061_i64);
    transaction["txs"].as_array_mut().unwrap().insert(
        0,
        json!({
            "hash": "unrelated",
            "status": 2,
            "event_info": "",
            "info": {"Nonce": 1},
            "parent_hash": 42,
            "expire_at": "not an integer",
        }),
    );
    let mut entry =
        account_all_orders_open_entry(index, venue.as_str(), &index.to_string(), TEST_ORDER_NONCE);
    state.push_frame(&json!({
        "type":"update/account_all_orders",
        "channel":format!("account_all_orders:{TEST_ACCOUNT_INDEX}"),
        "orders":{"0":[entry.clone()]},
    }));
    assert!(
        next_order_event(&mut rx, Duration::from_millis(50))
            .await
            .is_none()
    );
    entry["price"] = json!("2400.00");
    entry["base_price"] = json!(240_000);
    entry["initial_base_amount"] = json!("0.0100");
    entry["remaining_base_amount"] = json!("0.0100");
    entry["base_size"] = json!(100);

    if let Some(version) = echo_version {
        entry["order_version"] = json!(version);
    }

    let order = json!({"type":"update/account_all_orders", "channel":format!("account_all_orders:{TEST_ACCOUNT_INDEX}"), "orders":{"0":[entry]}});
    let frames = if order_first {
        [&order, &transaction]
    } else {
        [&transaction, &order]
    };

    state.push_frame(frames[0]);
    assert!(
        next_order_event(&mut rx, Duration::from_millis(50))
            .await
            .is_none()
    );

    if let Some(version) = order_version {
        let mut stale = order.clone();
        stale["orders"]["0"][0]["order_version"] = json!(version - 1);

        if !order_first {
            stale["orders"]["0"][0]["updated_at"] = json!(1_777_941_383_575_i64);
        }

        state.push_frame(&stale);
    }

    state.push_frame(frames[1]);
    let event = next_order_event(&mut rx, Duration::from_secs(1))
        .await
        .expect("stream execution and matching order must confirm without REST");

    let OrderEventAny::Updated(updated) = &event else {
        panic!("expected Updated, was {event:?}");
    };

    assert_eq!(updated.trader_id, trader_id());
    assert_eq!(updated.strategy_id, strategy_id());
    assert_eq!(updated.instrument_id, eth_perp_id());
    assert_eq!(updated.client_order_id, id);
    assert_eq!(updated.venue_order_id, Some(venue));
    assert_eq!(updated.account_id, Some(account_id()));
    assert_eq!(updated.quantity, Quantity::from("0.0100"));
    assert_eq!(updated.price, Some(Price::from("2400.00")));
    assert_eq!(updated.trigger_price, None);
    assert_eq!(updated.ts_event, UnixNanos::from(1_777_941_383_576_000_000));
    assert!(!updated.reconciliation);
    assert_eq!(state.tx_calls.load(Ordering::Relaxed), calls_before);
    cache.borrow_mut().update_order(&event).unwrap();
    state.push_frame(&transaction);
    state.push_frame(&order);

    if let Some(version) = order_version {
        let mut replay = order.clone();
        let row = &mut replay["orders"]["0"][0];
        row["order_version"] = json!(version - 1);
        row["initial_base_amount"] = json!("0.0050");
        row["remaining_base_amount"] = json!("0.0050");
        row["base_size"] = json!(50);
        state.push_frame(&replay);
    }

    assert!(
        next_order_event(&mut rx, Duration::from_millis(100))
            .await
            .is_none()
    );
    assert_eq!(state.send_txs().await.len(), 2);

    if let Some(version) = order_version {
        let mut stale = modify_command(id, venue, "2401.00");
        stale.params = Some(serde_json::from_value(json!({"order_version": version})).unwrap());
        client.modify_order(stale).unwrap();
        let event = next_order_event(&mut rx, Duration::from_secs(1))
            .await
            .unwrap();

        let OrderEventAny::ModifyDenied(event) = event else {
            panic!("expected ModifyDenied, was {event:?}");
        };

        assert_eq!(event.client_order_id, id);
        assert_eq!(
            event.reason.as_str(),
            "Lighter modify_order failed: Lighter order_version 91 must exceed the observed version 91"
        );
        assert_eq!(state.send_txs().await.len(), 2);
    }

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::failed_status(0, "")]
#[case::application_error(2, "{\"ae\":\"invalid order price\"}")]
#[case::malformed_failure(0, "invalid json")]
#[tokio::test(flavor = "multi_thread")]
async fn test_account_tx_rejects_modify_without_rest(
    #[case] status: u8,
    #[case] event_info: &str,
    #[values("returned-signature", "")] signature: &str,
) {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.unwrap();
    let id = ClientOrderId::from("O-STREAM-REJECT");
    let (_, venue) = seed_open_order(
        &client,
        &cache,
        &state,
        &mut rx,
        id.as_str(),
        "281476929510119",
    )
    .await;
    let calls_before = state.tx_calls.load(Ordering::Relaxed);
    let command = modify_command(id, venue, "2400.00");
    client.modify_order(command.clone()).unwrap();
    await_send_tx_count(&state, 2).await;
    let mut info = send_tx_info(&state.send_txs().await[1]);
    let hash = order_tx_hash(17, &info, state.chain_id.load(Ordering::Relaxed));
    info["Sig"] = json!(signature);
    info["L1Sig"] = json!(signature);
    let mut transaction = load_json("ws_account_tx_update.json");
    transaction["channel"] = json!(format!("account_tx:{TEST_ACCOUNT_INDEX}"));
    transaction["txs"][0] = json!({
        "hash": hash,
        "status": status,
        "event_info": event_info,
        "info": info.to_string(),
    });
    state.push_frame(&transaction);
    let event = next_order_event(&mut rx, Duration::from_secs(1))
        .await
        .unwrap();

    let OrderEventAny::ModifyRejected(rejected) = &event else {
        panic!("expected ModifyRejected, was {event:?}");
    };

    assert_eq!(rejected.trader_id, trader_id());
    assert_eq!(rejected.strategy_id, strategy_id());
    assert_eq!(rejected.instrument_id, eth_perp_id());
    assert_eq!(rejected.client_order_id, id);
    assert_eq!(rejected.venue_order_id, Some(venue));
    assert_eq!(rejected.account_id, Some(account_id()));
    assert_eq!(rejected.causation_id, Some(command.command_id));
    assert_eq!(
        rejected.reason.as_str(),
        if status == 2 {
            "Lighter modify transaction failed: invalid order price"
        } else {
            "Lighter modify transaction failed: transaction failed without an application error"
        }
    );
    assert_eq!(state.tx_calls.load(Ordering::Relaxed), calls_before);
    state.push_frame(&transaction);
    assert!(
        next_order_event(&mut rx, Duration::from_millis(100))
            .await
            .is_none()
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::failed_status(0, "")]
#[case::application_error(2, "invalid order price")]
#[tokio::test(flavor = "multi_thread")]
async fn test_acknowledged_modify_failure_recovers_rejection(
    #[case] status: i64,
    #[case] app_error: &str,
) {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.unwrap();
    let id = ClientOrderId::from("O-ACK-MODIFY-FAILED");
    let (_, venue_id) = seed_open_order(
        &client,
        &cache,
        &state,
        &mut rx,
        id.as_str(),
        "281476929510114",
    )
    .await;
    state.tx_responses.lock().await.push_back(json!({
        "status": status, "event_info": json!({"ae": app_error}).to_string(),
    }));

    let modify = || {
        ModifyOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            eth_perp_id(),
            id,
            Some(venue_id),
            Some(Quantity::from("0.0100")),
            Some(Price::from("2400.00")),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        )
    };

    client.modify_order(modify()).unwrap();
    await_send_tx_count(&state, 2).await;
    let first_nonce = send_tx_info(&state.send_txs().await[1])["Nonce"]
        .as_i64()
        .unwrap();
    let event = next_order_event(&mut rx, Duration::from_secs(8))
        .await
        .expect("admitted modify failure must emit OrderModifyRejected");

    let OrderEventAny::ModifyRejected(event) = event else {
        panic!("expected ModifyRejected, was {event:?}");
    };

    assert_eq!(event.trader_id, trader_id());
    assert_eq!(event.strategy_id, strategy_id());
    assert_eq!(event.instrument_id, eth_perp_id());
    assert_eq!(event.client_order_id, id);
    assert_eq!(event.venue_order_id, Some(venue_id));
    assert_eq!(
        event.reason.as_str(),
        if app_error.is_empty() {
            "Lighter modify transaction failed: transaction failed without an application error"
                .to_string()
        } else {
            format!("Lighter modify transaction failed: {app_error}")
        }
    );
    assert!(
        next_order_event(&mut rx, Duration::from_millis(100))
            .await
            .is_none()
    );
    client.modify_order(modify()).unwrap();
    await_send_tx_count(&state, 3).await;
    assert_eq!(
        send_tx_info(&state.send_txs().await[2])["Nonce"].as_i64(),
        Some(first_nonce + 1)
    );
    client.disconnect().await.unwrap();
}

pub(super) fn modify_command(id: ClientOrderId, venue: VenueOrderId, price: &str) -> ModifyOrder {
    ModifyOrder::new(
        trader_id(),
        Some(client_id()),
        strategy_id(),
        eth_perp_id(),
        id,
        Some(venue),
        Some(Quantity::from("0.0100")),
        Some(Price::from(price)),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    )
}

#[rstest]
#[case::cached(false)]
#[case::unbound(true)]
#[tokio::test(flavor = "multi_thread")]
async fn test_modify_order_rest_confirms_cached_target_and_records_version(#[case] unbound: bool) {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.unwrap();

    let order = make_limit_order(
        "O-MODIFY-REST-CACHED",
        OrderSide::Buy,
        Quantity::from("0.0050"),
        Price::from("2361.31"),
        TimeInForce::Gtc,
        false,
        false,
    );
    let venue = VenueOrderId::new("281476929510590");
    let id = order.client_order_id();

    let (index, base_nonce, base_send_txs) = if unbound {
        cache_order(&cache, order.clone());
        client.submit_order(submit_command(&order)).unwrap();
        let submitted = next_order_event(&mut rx, Duration::from_secs(2))
            .await
            .unwrap();
        assert!(matches!(submitted, OrderEventAny::Submitted(e) if e.client_order_id == id));
        await_send_tx_count(&state, 1).await;
        // Flush a WS balance event to ensure the create sendTx ack is processed before modify
        push_usdc_balance(&state, &mut rx, "10000.000000").await;
        let index = send_tx_info(&state.send_txs().await[0])["ClientOrderIndex"]
            .as_i64()
            .unwrap();
        let accepted = OrderEventAny::Accepted(OrderAccepted::new(
            trader_id(),
            strategy_id(),
            eth_perp_id(),
            id,
            venue,
            account_id(),
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
            false,
            None,
        ));
        cache.borrow_mut().update_order(&submitted).unwrap();
        cache.borrow_mut().update_order(&accepted).unwrap();
        (index, TEST_NEXT_NONCE + 1, 1)
    } else {
        cache_accepted_order(&cache, order, venue);
        (42, TEST_NEXT_NONCE, 0)
    };

    for (offset, (price, ticks, version, requested)) in [
        ("2400.00", 240_000, 91, Some(91)),
        ("2401.00", 240_100, 93, None),
    ]
    .into_iter()
    .enumerate()
    {
        let nonce = base_nonce + offset as i64;
        state
            .tx_responses_by_nonce
            .lock()
            .await
            .insert(nonce, json!({"status": 2, "event_info": ""}));
        let mut row = account_all_orders_open_entry(
            index,
            venue.as_str(),
            &index.to_string(),
            TEST_ORDER_NONCE,
        );
        row["order_index"] = json!(281_476_929_510_590_i64);
        row["price"] = json!(price);
        row["base_price"] = json!(ticks);
        row["initial_base_amount"] = json!("0.0100");
        row["remaining_base_amount"] = json!("0.0100");
        row["base_size"] = json!(100);
        row["order_version"] = json!(version);
        *state.active_orders_response.lock().await = Some(http_orders_payload(&[row], None));

        let mut command = modify_command(id, venue, price);
        command.params = requested
            .map(|version| serde_json::from_value(json!({"order_version": version})).unwrap());
        let command_id = command.command_id;
        client.modify_order(command).unwrap();
        let mut event = next_order_event(&mut rx, Duration::from_secs(8))
            .await
            .expect("REST must confirm the executed modification");

        while unbound
            && matches!(&event, OrderEventAny::Accepted(accepted)
                if accepted.client_order_id == id && accepted.venue_order_id == venue)
        {
            event = next_order_event(&mut rx, Duration::from_secs(8))
                .await
                .expect("REST must emit Updated after synthesized Accepted");
        }

        let OrderEventAny::Updated(updated) = &event else {
            panic!("expected Updated, was {event:?}");
        };

        assert_eq!(updated.client_order_id, id);
        assert_eq!(updated.venue_order_id, Some(venue));
        assert_eq!(updated.causation_id, Some(command_id));
        assert_eq!(updated.price, Some(Price::from(price)));
        assert_eq!(updated.quantity, Quantity::from("0.0100"));
        cache.borrow_mut().update_order(&event).unwrap();
    }

    let mut stale = modify_command(id, venue, "2402.00");
    stale.params = Some(serde_json::from_value(json!({"order_version": 92})).unwrap());
    client.modify_order(stale).unwrap();
    let event = next_order_event(&mut rx, Duration::from_secs(1))
        .await
        .unwrap();

    let OrderEventAny::ModifyDenied(denied) = event else {
        panic!("expected ModifyDenied, was {event:?}");
    };

    assert_eq!(denied.client_order_id, id);
    assert_eq!(
        denied.reason.as_str(),
        "Lighter modify_order failed: Lighter order_version 92 must exceed the observed version 93"
    );
    assert_eq!(state.send_txs().await.len(), base_send_txs + 2);

    client
        .cancel_all_orders(CancelAllOrders::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            eth_perp_id(),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();
    await_send_tx_count(&state, base_send_txs + 3).await;
    let infos = batch_cancel_infos(&state.send_txs().await[base_send_txs + 2]);
    assert_eq!(infos.len(), 1);
    assert_eq!(infos[0]["Index"], 281_476_929_510_590_i64);
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::bound(true)]
#[case::restored(false)]
#[tokio::test(flavor = "multi_thread")]
async fn test_modify_order_uses_owned_version_from_rest_fill(#[case] bound: bool) {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.unwrap();
    let id = ClientOrderId::new("O-MODIFY-REST-FILL-VERSION");
    let venue = VenueOrderId::new("562947905631053");

    let index = if bound {
        seed_open_order(
            &client,
            &cache,
            &state,
            &mut rx,
            id.as_str(),
            venue.as_str(),
        )
        .await
        .0
    } else {
        let order = make_limit_order(
            id.as_str(),
            OrderSide::Buy,
            Quantity::from("0.0050"),
            Price::from("2361.31"),
            TimeInForce::Gtc,
            false,
            false,
        );
        cache_accepted_order(&cache, order, venue);
        42
    };

    let mut trade = http_trade_fixture(19_209_006_907, index);
    trade["size"] = json!("0.0010");
    trade["bid_order_version"] = json!(93);
    trade["ask_order_version"] = json!(95);
    *state.trades_response.lock().await = Some(json!({"code": 200, "trades": [trade]}));

    let reports = client
        .generate_fill_reports(GenerateFillReports::new(
            UUID4::new(),
            UnixNanos::default(),
            Some(eth_perp_id()),
            Some(venue),
            None,
            None,
            None,
            None,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].venue_order_id, venue);
    assert_eq!(reports[0].last_qty, Quantity::from("0.0010"));
    assert_eq!(reports[0].trade_id, TradeId::new("19209006907"));

    let mut stale = modify_command(id, venue, "2400.00");
    stale.params = Some(serde_json::from_value(json!({"order_version": 92})).unwrap());
    client.modify_order(stale).unwrap();
    let event = next_order_event(&mut rx, Duration::from_secs(1))
        .await
        .unwrap();

    let OrderEventAny::ModifyDenied(denied) = event else {
        panic!("expected ModifyDenied, was {event:?}");
    };

    assert_eq!(denied.client_order_id, id);
    assert_eq!(
        denied.reason.as_str(),
        "Lighter modify_order failed: Lighter order_version 92 must exceed the observed version 93"
    );
    assert_eq!(state.send_txs().await.len(), usize::from(bound));
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_modify_order_restores_version_after_reconnect() {
    let (addr, state) = start_server().await;
    let registry = SocketReconnectRegistry::default();
    let (mut client, mut rx, cache) = registry.scope(|| build_client(addr));
    client.connect().await.unwrap();
    let id = ClientOrderId::from("O-VERSION-RECONNECT");
    let (index, venue) = seed_open_order(
        &client,
        &cache,
        &state,
        &mut rx,
        id.as_str(),
        "281476929510119",
    )
    .await;

    let mut nonce_responses = state.next_nonce_response_ready.subscribe();
    let handle = registry
        .handle(client_id(), Ustr::from("lighter-user-streams"))
        .unwrap();
    assert_eq!(
        handle.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted
    );
    tokio::time::timeout(Duration::from_secs(5), nonce_responses.recv())
        .await
        .unwrap()
        .unwrap();

    let cmd = GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::from(4),
        true,
        Some(eth_perp_id()),
        None,
        None,
        None,
        None,
        None,
    );

    let mut row = http_order_fixture(venue.as_str(), &index.to_string(), "open", "0.0000");
    let baseline = state.send_txs().await.len();

    for version in [93, 91] {
        row["order_version"] = json!(version);
        *state.active_orders_response.lock().await =
            Some(http_orders_payload(&[row.clone()], None));
        let reports = client.generate_order_status_reports(&cmd).await.unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].client_order_id, Some(id));
    }

    let mut stale = modify_command(id, venue, "2400.00");
    stale.params = Some(serde_json::from_value(json!({"order_version": 93})).unwrap());
    client.modify_order(stale).unwrap();
    let event = next_order_event(&mut rx, Duration::from_secs(2))
        .await
        .unwrap();

    let OrderEventAny::ModifyDenied(event) = event else {
        panic!("expected ModifyDenied, was {event:?}");
    };

    assert_eq!(event.client_order_id, id);
    assert_eq!(
        event.reason.as_str(),
        "Lighter modify_order failed: Lighter order_version 93 must exceed the observed version 93"
    );
    assert_eq!(state.send_txs().await.len(), baseline);

    let mut next = modify_command(id, venue, "2400.00");
    next.params = Some(serde_json::from_value(json!({"order_version": 94})).unwrap());
    client.modify_order(next).unwrap();
    await_send_tx_count(&state, baseline + 1).await;
    let frames = state.send_txs().await;
    assert_eq!(send_tx_type(&frames[baseline]), 17);
    assert_eq!(send_tx_info(&frames[baseline])["L2TxAttributes"]["8"], 94);
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_acknowledged_modify_batch_isolates_outcomes() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.unwrap();
    let mut identities = Vec::new();

    for i in 0..3 {
        let id = ClientOrderId::from(format!("O-ACK-MODIFY-MIXED-{i}"));
        let (index, venue) = seed_open_order(
            &client,
            &cache,
            &state,
            &mut rx,
            id.as_str(),
            &format!("{}", 281_476_929_510_600_i64 + i),
        )
        .await;
        identities.push((id, index, venue));
    }

    let first_nonce = TEST_NEXT_NONCE + 3;
    state.tx_responses_by_nonce.lock().await.extend([
        (
            first_nonce,
            json!({"status":2,"event_info":json!({"ae":"invalid order price"}).to_string()}),
        ),
        (
            first_nonce + 1,
            json!({"status":2,"event_info":json!({"ae":""}).to_string()}),
        ),
        (
            first_nonce + 2,
            json!({"status":3,"event_info":json!({"ae":""}).to_string()}),
        ),
    ]);
    client
        .batch_modify_orders(BatchModifyOrders::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            eth_perp_id(),
            identities
                .iter()
                .map(|(id, _, venue)| modify_command(*id, *venue, "2400.00"))
                .collect(),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();
    await_send_tx_count(&state, 4).await;
    await_tx_calls(&state, 3).await;
    let rejected = next_order_event(&mut rx, Duration::from_secs(3))
        .await
        .unwrap();

    let OrderEventAny::ModifyRejected(rejected) = rejected else {
        panic!("expected ModifyRejected, was {rejected:?}")
    };

    assert_eq!(rejected.client_order_id, identities[0].0);
    assert_eq!(rejected.trader_id, trader_id());
    assert_eq!(rejected.strategy_id, strategy_id());
    assert_eq!(rejected.instrument_id, eth_perp_id());
    assert_eq!(rejected.venue_order_id, Some(identities[0].2));
    assert_eq!(
        rejected.reason.as_str(),
        "Lighter modify transaction failed: invalid order price"
    );
    let (id, index, venue) = identities[1];
    let mut entry =
        account_all_orders_open_entry(index, venue.as_str(), &index.to_string(), TEST_ORDER_NONCE);
    entry["price"] = json!("2400.00");
    entry["base_price"] = json!(240_000);
    entry["initial_base_amount"] = json!("0.0100");
    entry["remaining_base_amount"] = json!("0.0100");
    entry["base_size"] = json!(100);
    entry["order_index"] = json!(venue.as_str().parse::<i64>().unwrap());
    *state.active_orders_response.lock().await = Some(http_orders_payload(&[entry.clone()], None));
    let frame = json!({"type":"update/account_all_orders","channel":format!("account_all_orders:{TEST_ACCOUNT_INDEX}"),"orders":{"0":[entry]}});
    state.push_frame(&frame);
    let updated = next_order_event(&mut rx, Duration::from_secs(8))
        .await
        .unwrap();

    let OrderEventAny::Updated(updated) = updated else {
        panic!("expected Updated, was {updated:?}")
    };

    assert_eq!(updated.client_order_id, id);
    assert_eq!(updated.venue_order_id, Some(venue));
    assert_eq!(updated.quantity, Quantity::from("0.0100"));
    assert_eq!(updated.price, Some(Price::from("2400.00")));
    assert_eq!(updated.strategy_id, strategy_id());
    assert_eq!(updated.instrument_id, eth_perp_id());
    state.push_frame(&frame);
    let infos = batch_tx_infos(&state.send_txs().await[3]);
    let hash = order_tx_hash(17, &infos[0], state.chain_id.load(Ordering::Relaxed));
    state.push_frame(&json!({"type":"jsonapi/sendtx", "code":21702,"message":"duplicate rejection","tx_hash":hash}));
    await_tx_calls(&state, 5).await;
    assert!(
        next_order_event(&mut rx, Duration::from_millis(250))
            .await
            .is_none()
    );
    assert_eq!(state.send_txs().await.len(), 4);
    assert_eq!(
        infos
            .iter()
            .map(|info| info["Nonce"].as_i64().unwrap())
            .collect::<Vec<_>>(),
        vec![first_nonce, first_nonce + 1, first_nonce + 2]
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::overlap_full(false, false)]
#[case::order_echo(true, false)]
#[case::overlap_partial(false, true)]
#[tokio::test(flavor = "multi_thread")]
async fn test_modify_echo_and_overlap_wait_for_transaction_result(
    #[case] confirmed: bool,
    #[case] partial: bool,
) {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.unwrap();
    let id = ClientOrderId::from("O-ACK-MODIFY-DELAYED");
    let (index, venue) = seed_open_order(
        &client,
        &cache,
        &state,
        &mut rx,
        id.as_str(),
        "281476929510115",
    )
    .await;
    state
        .tx_responses
        .lock()
        .await
        .push_back(json!({"status":0,"event_info":json!({"ae":"old failure"}).to_string()}));
    state.tx_response_blocked.store(true, Ordering::Release);
    client
        .modify_order(modify_command(id, venue, "2400.00"))
        .unwrap();
    await_tx_calls(&state, 1).await;

    let mut entry =
        account_all_orders_open_entry(index, venue.as_str(), &index.to_string(), TEST_ORDER_NONCE);
    entry["price"] = json!("2400.00");
    entry["base_price"] = json!(240_000);
    entry["initial_base_amount"] = json!("0.0100");
    entry["remaining_base_amount"] = json!("0.0100");
    entry["base_size"] = json!(100);
    state.push_frame(&json!({"type":"update/account_all_orders","channel":format!("account_all_orders:{TEST_ACCOUNT_INDEX}"),"orders":{"0":[entry]}}));
    assert!(
        next_order_event(&mut rx, Duration::from_millis(250))
            .await
            .is_none(),
        "shape echo cannot confirm execution"
    );
    let mut next = modify_command(id, venue, "2401.00");
    if partial {
        next.price = None;
    }

    if !confirmed {
        client.modify_order(next.clone()).unwrap();
        let event = next_order_event(&mut rx, Duration::from_secs(2))
            .await
            .unwrap();

        let OrderEventAny::ModifyDenied(event) = event else {
            panic!("expected overlap denial");
        };

        assert_eq!(event.causation_id, Some(next.command_id));
        assert_eq!(event.client_order_id, id);
        assert_eq!(event.venue_order_id, Some(venue));
        assert_eq!(
            event.reason.as_str(),
            "Lighter permits one unresolved modification per order; wait for its update or rejection"
        );
        assert_eq!(state.send_txs().await.len(), 2);
    }

    state.tx_response_blocked.store(false, Ordering::Release);
    state.tx_response_release.notify_one();
    let event = next_order_event(&mut rx, Duration::from_secs(8))
        .await
        .unwrap();

    let OrderEventAny::ModifyRejected(event) = event else {
        panic!("expected authoritative failure");
    };

    assert_eq!(event.client_order_id, id);
    assert_eq!(event.venue_order_id, Some(venue));
    assert_eq!(
        event.reason.as_str(),
        "Lighter modify transaction failed: old failure"
    );
    assert_eq!(
        cache.borrow().order(&id).unwrap().quantity(),
        Quantity::from("0.0050")
    );
    assert_eq!(
        cache.borrow().order(&id).unwrap().price(),
        Some(Price::from("2361.31"))
    );
    let first_nonce = send_tx_info(&state.send_txs().await[1])["Nonce"]
        .as_i64()
        .unwrap();
    state.tx_responses_by_nonce.lock().await.insert(
        first_nonce + 1,
        json!({"status":0,"event_info":json!({"ae":"new failure"}).to_string()}),
    );
    client.modify_order(next).unwrap();
    await_send_tx_count(&state, 3).await;
    let info = send_tx_info(&state.send_txs().await[2]);
    assert_eq!(info["Nonce"].as_i64(), Some(first_nonce + 1));
    assert_eq!(
        info["Price"],
        json!(if partial { 236_131 } else { 240_100 })
    );
    let event = next_order_event(&mut rx, Duration::from_secs(8))
        .await
        .unwrap();

    let OrderEventAny::ModifyRejected(event) = event else {
        panic!("expected next independent failure");
    };

    assert_eq!(event.client_order_id, id);
    assert_eq!(event.venue_order_id, Some(venue));
    assert_eq!(
        event.reason.as_str(),
        "Lighter modify transaction failed: new failure"
    );
    assert!(
        next_order_event(&mut rx, Duration::from_millis(500))
            .await
            .is_none()
    );
    assert_eq!(state.send_txs().await.len(), 3);
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_acknowledged_modify_unavailable_retains_outcome() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.unwrap();
    let id = ClientOrderId::from("O-ACK-MODIFY-MISSING");
    let (index, venue) = seed_open_order(
        &client,
        &cache,
        &state,
        &mut rx,
        id.as_str(),
        "281476929510116",
    )
    .await;
    client
        .modify_order(modify_command(id, venue, "2400.00"))
        .unwrap();
    await_tx_calls(&state, 3).await;
    assert_eq!(state.send_txs().await.len(), 2);
    assert!(
        next_order_event(&mut rx, Duration::from_millis(100))
            .await
            .is_none()
    );
    // Supply the unchanged resting order after the bounded transaction lookups.
    *state.active_orders_response.lock().await = Some(http_orders_payload(
        &[http_order_fixture(
            venue.as_str(),
            &index.to_string(),
            "open",
            "0.0000",
        )],
        None,
    ));
    let report = client
        .generate_order_status_report(&GenerateOrderStatusReport::new(
            UUID4::new(),
            UnixNanos::default(),
            Some(eth_perp_id()),
            Some(id),
            Some(venue),
            None,
            None,
            None,
        ))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(report.client_order_id, Some(id));
    assert_eq!(report.venue_order_id, venue);
    assert_eq!(report.order_status, OrderStatus::PendingUpdate);
    assert_eq!(state.send_txs().await.len(), 2);
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::immediate_nonce_refresh(0)]
#[case::delayed_nonce_refresh(7_200)]
#[tokio::test(flavor = "multi_thread")]
async fn test_acknowledged_modify_partial_batch_reconnect_retains_old_outcomes(
    #[case] nonce_delay_ms: u64,
) {
    let (addr, state) = start_server().await;
    let registry = SocketReconnectRegistry::default();
    let mut config = build_config(addr);
    // Keep old lookups in flight through both the nonce refresh and resumed-send waits
    config.http_timeout_secs = 30;
    let (mut client, mut rx, cache) = registry.scope(|| build_client_with(config));
    client.connect().await.unwrap();
    let mut modifies = Vec::new();

    for i in 0..16 {
        let id = ClientOrderId::from(format!("O-MODIFY-RECONNECT-{i}"));
        let (_, venue) = seed_open_order(
            &client,
            &cache,
            &state,
            &mut rx,
            id.as_str(),
            &format!("{}", 281_476_929_511_000_i64 + i),
        )
        .await;
        modifies.push(modify_command(id, venue, "2400.00"));
    }

    let first_nonce = TEST_NEXT_NONCE + 16;
    state.tx_responses_by_nonce.lock().await.extend([
        (
            first_nonce,
            json!({"status":0,"event_info":json!({"ae":"stale failure"}).to_string()}),
        ),
        (
            first_nonce + 1,
            json!({"status":0,"event_info":json!({"ae":"stale failure"}).to_string()}),
        ),
        (
            first_nonce + 15,
            json!({"status":0,"event_info":json!({"ae":"current failure"}).to_string()}),
        ),
    ]);
    let mut probes = state.tx_response_started.subscribe();
    state.tx_response_blocked.store(true, Ordering::Release);
    *state.next_send_tx_ack.lock().await = Some(Value::Null);
    client
        .batch_modify_orders(BatchModifyOrders::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            eth_perp_id(),
            modifies.clone(),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();
    await_send_tx_count(&state, 17).await;
    let first_batch = state.send_txs().await[16].clone();
    let infos = batch_tx_infos(&first_batch);
    let hashes: Vec<_> = infos[..2]
        .iter()
        .map(|info| order_tx_hash(17, info, state.chain_id.load(Ordering::Relaxed)))
        .collect();
    state.push_frame(&json!({"type":"jsonapi/sendtxbatch", "id":first_batch["data"]["id"],"code":200,"tx_hash":hashes}));
    let mut blocked_nonces = Vec::new();
    for _ in 0..2 {
        blocked_nonces.push(
            tokio::time::timeout(Duration::from_secs(8), probes.recv())
                .await
                .expect("acknowledged modify probe started")
                .expect("probe notification"),
        );
    }

    blocked_nonces.sort_unstable();
    assert_eq!(blocked_nonces, vec![first_nonce, first_nonce + 1]);

    assert_eq!(state.send_txs().await.len(), 17);
    let mut nonce_responses = state.next_nonce_response_ready.subscribe();
    let mut completions = state.send_tx_completed.subscribe();
    state.next_nonce.store(first_nonce + 15, Ordering::Release);
    state
        .next_nonce_response_delay_ms
        .store(nonce_delay_ms, Ordering::Release);
    let handle = registry
        .handle(client_id(), Ustr::from("lighter-user-streams"))
        .unwrap();
    assert_eq!(
        handle.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted
    );
    let nonce = tokio::time::timeout(
        Duration::from_millis(nonce_delay_ms) + Duration::from_secs(5),
        nonce_responses.recv(),
    )
    .await
    .expect("post-reconnect nonce response ready")
    .expect("nonce response notification");
    assert_eq!(nonce, first_nonce + 15);
    // A nonce response does not wake the batch signer from its retry backoff
    tokio::time::timeout(Duration::from_secs(15), completions.recv())
        .await
        .expect("post-reconnect batch handling completed")
        .expect("batch completion notification");
    assert_eq!(state.send_txs().await.len(), 18);
    state.tx_response_blocked.store(false, Ordering::Release);
    state.tx_response_release.notify_waiters();
    let mut outcomes = Vec::new();

    for _ in 0..3 {
        let event = next_order_event(&mut rx, Duration::from_secs(8))
            .await
            .unwrap();

        let OrderEventAny::ModifyRejected(event) = event else {
            panic!("expected ModifyRejected, was {event:?}");
        };

        assert_eq!(event.instrument_id, eth_perp_id());
        assert_eq!(event.strategy_id, strategy_id());
        let index = modifies
            .iter()
            .position(|modify| modify.client_order_id == event.client_order_id)
            .unwrap();
        assert_eq!(event.venue_order_id, modifies[index].venue_order_id);
        assert_eq!(
            event.reason.as_str(),
            if index == 15 {
                "Lighter modify transaction failed: current failure"
            } else {
                "Lighter modify transaction failed: stale failure"
            }
        );
        outcomes.push(index);
    }

    outcomes.sort_unstable();
    assert_eq!(outcomes, vec![0, 1, 15]);
    let frames = state.send_txs().await;
    assert_order_batches(&frames[16..], &[15, 1], 17, first_nonce);
    assert!(
        next_order_event(&mut rx, Duration::from_millis(500))
            .await
            .is_none()
    );
    assert_eq!(state.send_txs().await.len(), 18);
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_acknowledged_modify_ignores_delayed_terminal_report() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.unwrap();
    let id = ClientOrderId::from("O-MODIFY-OLD-REPORT");
    let (index, venue) = seed_open_order(
        &client,
        &cache,
        &state,
        &mut rx,
        id.as_str(),
        "281476929510117",
    )
    .await;
    *state.inactive_orders_response.lock().await = Some(http_orders_payload(
        &[http_order_fixture(
            venue.as_str(),
            &index.to_string(),
            "canceled",
            "0.0000",
        )],
        None,
    ));
    state
        .tx_responses
        .lock()
        .await
        .push_back(json!({"status":2,"event_info":json!({"ae":""}).to_string()}));
    state
        .active_orders_response_blocked
        .store(true, Ordering::Release);
    client
        .modify_order(modify_command(id, venue, "2400.00"))
        .unwrap();
    wait_until_async(
        || {
            let state = state.clone();
            async move { state.active_orders_calls.load(Ordering::Acquire) == 1 }
        },
        Duration::from_secs(8),
    )
    .await;

    client
        .modify_order(modify_command(id, venue, "2401.00"))
        .unwrap();
    let overlap = next_order_event(&mut rx, Duration::from_secs(2))
        .await
        .unwrap();

    let OrderEventAny::ModifyDenied(overlap) = overlap else {
        panic!("expected overlapping amendment rejection");
    };

    assert_eq!(overlap.client_order_id, id);
    assert_eq!(overlap.venue_order_id, Some(venue));
    assert_eq!(
        overlap.reason.as_str(),
        "Lighter permits one unresolved modification per order; wait for its update or rejection"
    );
    assert_eq!(state.send_txs().await.len(), 2);
    let nonce = send_tx_info(&state.send_txs().await[1])["Nonce"]
        .as_i64()
        .unwrap();
    state.tx_responses_by_nonce.lock().await.insert(
        nonce,
        json!({"status":2,"event_info":json!({"ae":""}).to_string()}),
    );
    state
        .active_orders_response_blocked
        .store(false, Ordering::Release);
    state.active_orders_response_release.notify_one();
    assert!(
        next_order_event(&mut rx, Duration::from_millis(250))
            .await
            .is_none(),
        "stale terminal shape must not resolve the amendment"
    );
    let mut entry = http_order_fixture(venue.as_str(), &index.to_string(), "open", "0.0000");
    entry["initial_base_amount"] = json!("0.0100");
    entry["remaining_base_amount"] = json!("0.0100");
    entry["price"] = json!("2400.00");
    *state.active_orders_response.lock().await = Some(http_orders_payload(&[entry], None));
    let event = next_order_event(&mut rx, Duration::from_secs(8))
        .await
        .unwrap();

    let OrderEventAny::Updated(event) = event else {
        panic!("expected authoritative current shape");
    };

    assert_eq!(event.client_order_id, id);
    assert_eq!(event.venue_order_id, Some(venue));
    assert_eq!(event.quantity, Quantity::from("0.0100"));
    assert_eq!(event.price, Some(Price::from("2400.00")));
    assert_eq!(event.instrument_id, eth_perp_id());
    assert_eq!(event.strategy_id, strategy_id());
    assert!(
        state.active_orders_calls.load(Ordering::Acquire) >= 2,
        "current row must require another lookup"
    );
    cache
        .borrow_mut()
        .update_order(&OrderEventAny::Updated(event))
        .unwrap();
    state.tx_responses_by_nonce.lock().await.insert(
        nonce + 1,
        json!({"status":0,"event_info":json!({"ae":"new failure"}).to_string()}),
    );
    client
        .modify_order(modify_command(id, venue, "2401.00"))
        .unwrap();
    await_send_tx_count(&state, 3).await;
    let event = next_order_event(&mut rx, Duration::from_secs(8))
        .await
        .unwrap();

    let OrderEventAny::ModifyRejected(event) = event else {
        panic!("expected independent next amendment failure");
    };

    assert_eq!(event.client_order_id, id);
    assert_eq!(event.venue_order_id, Some(venue));
    assert_eq!(
        event.reason.as_str(),
        "Lighter modify transaction failed: new failure"
    );
    assert!(
        next_order_event(&mut rx, Duration::from_millis(250))
            .await
            .is_none()
    );
    assert_eq!(state.send_txs().await.len(), 3);
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::accepted(false)]
#[case::rejected(true)]
#[tokio::test(flavor = "multi_thread")]
async fn test_native_otoco_uses_one_transaction_and_rejects_all_legs(
    #[case] rejected: bool,
    #[values(
        (LighterDeployment::Lighter, 723_813),
        (LighterDeployment::Robinhood, 17_725)
    )]
    attribution: (LighterDeployment, u64),
    #[values(false, true)] override_modes: bool,
    #[values(LighterEnvironment::Testnet, LighterEnvironment::Mainnet)]
    environment: LighterEnvironment,
) {
    let (addr, state) = start_server().await;
    let mut config = build_config(addr);
    config.environment = environment;
    config.deployment = attribution.0;
    config.venue = Some(*LIGHTER_VENUE);
    state.chain_id.store(config.chain_id(), Ordering::Relaxed);
    let (mut client, mut rx, cache) = build_client_with(config);
    client.connect().await.expect("connect");

    let mut factory = OrderFactory::new(
        trader_id(),
        strategy_id(),
        Some(0),
        Some(0),
        Rc::new(RefCell::new(VirtualClock::new())),
        false,
        false,
    );

    let orders = factory
        .bracket()
        .instrument_id(eth_perp_id())
        .order_side(OrderSide::Buy)
        .quantity(Quantity::from("0.1000"))
        .entry_order_type(OrderType::Limit)
        .entry_price(Price::from("2361.31"))
        .contingency_type(ContingencyType::Oco)
        .tp_order_type(OrderType::LimitIfTouched)
        .tp_price(Price::from("2390.00"))
        .tp_trigger_price(Price::from("2400.00"))
        .tp_post_only(false)
        .sl_order_type(OrderType::StopMarket)
        .sl_trigger_price(Price::from("2300.00"))
        .call();

    for order in &orders {
        cache_order(&cache, order.clone());
    }

    if rejected {
        *state.next_send_tx_ack.lock().await =
            Some(json!({"code": 21727, "message": "invalid client order index"}));
    }

    let mut command =
        submit_order_list_command(&orders, orders[0].order_list_id().unwrap().as_str());
    command.params = override_modes.then(|| {
        serde_json::from_value(json!({
            "self_trade_behavior_mode": "expire_taker",
            "self_trade_equality_mode": "master_account_index",
            "market_order_slippage_bps": 37,
        }))
        .unwrap()
    });

    client.submit_order_list(command).unwrap();

    for order in &orders {
        match next_order_event(&mut rx, Duration::from_secs(2))
            .await
            .unwrap()
        {
            OrderEventAny::Submitted(event) => {
                assert_eq!(event.client_order_id, order.client_order_id());
            }
            event => panic!("expected submitted event, was {event:?}"),
        }
    }

    await_send_tx_count(&state, 1).await;
    let frames = state.send_txs().await;
    let types: Vec<u8> =
        serde_json::from_str(frames[0]["data"]["tx_types"].as_str().unwrap()).unwrap();
    let infos = batch_tx_infos(&frames[0]);
    let body = &infos[0];
    let mut expected_attributes =
        json!({"6": u8::from(override_modes), "7": u8::from(override_modes)});

    if environment == LighterEnvironment::Mainnet {
        expected_attributes["1"] = json!(attribution.1);
    }

    assert_eq!(body["L2TxAttributes"], expected_attributes);
    let legs = body["Orders"].as_array().unwrap();
    let indices: Vec<_> = legs
        .iter()
        .map(|leg| leg["ClientOrderIndex"].as_i64().unwrap())
        .collect();
    assert_eq!(frames.len(), 1);
    assert_eq!(types, vec![28]);
    assert_eq!(infos.len(), 1);
    assert_eq!(body["GroupingType"], 3);
    assert_eq!(legs.len(), 3);
    assert_eq!(legs[0]["Type"], 0);
    assert_eq!(legs[0]["Price"], 236_131);
    assert_eq!(legs[0]["BaseAmount"], 1_000);
    assert_eq!(legs[1]["Type"], 2);
    assert_eq!(
        legs[1]["Price"],
        if override_modes { 229_149 } else { 228_850 }
    );
    assert_eq!(legs[1]["TriggerPrice"], 230_000);
    assert_eq!(legs[2]["Type"], 5);
    assert_eq!(legs[2]["Price"], 239_000);
    assert_eq!(legs[2]["TriggerPrice"], 240_000);
    assert_eq!(legs[1]["BaseAmount"], 0);
    assert_eq!(legs[2]["BaseAmount"], 0);
    assert_eq!(legs[0]["OrderExpiry"], legs[1]["OrderExpiry"]);
    assert_eq!(legs[1]["OrderExpiry"], legs[2]["OrderExpiry"]);
    assert!(
        indices
            .iter()
            .enumerate()
            .all(|(index, id)| !indices[..index].contains(id))
    );

    if rejected {
        for order in &orders {
            match next_order_event(&mut rx, Duration::from_secs(2))
                .await
                .unwrap()
            {
                OrderEventAny::Rejected(event) => {
                    assert_eq!(event.client_order_id, order.client_order_id());
                    assert!(event.reason.contains("21727"));
                }
                event => panic!("expected rejected event, was {event:?}"),
            }
        }

        let next = make_limit_order(
            "O-AFTER-GROUP",
            OrderSide::Buy,
            Quantity::from("0.0050"),
            Price::from("2361.31"),
            TimeInForce::Gtc,
            false,
            false,
        );
        cache_order(&cache, next.clone());
        client.submit_order(submit_command(&next)).unwrap();
        await_send_tx_count(&state, 2).await;
        let frames = state.send_txs().await;
        assert_eq!(send_tx_info(&frames[1])["Nonce"], body["Nonce"]);
    }

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::oto(2)]
#[case::otoco(3)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_native_group_partial_parent_fill_preserves_child_execution(
    #[case] legs: usize,
    #[values(false, true)] complete_parent: bool,
    #[values(false, true)] trade_first: bool,
) {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.unwrap();
    set_message_bus(Rc::new(RefCell::new(MessageBus::new(
        trader_id(),
        UUID4::new(),
        None,
        None,
    ))));
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let mut engine = ExecutionEngine::new(clock, cache.clone(), None);
    let ids = ["O-PARTIAL-P", "O-PARTIAL-SL", "O-PARTIAL-TP"].map(ClientOrderId::new);
    let venue_indices = [710_001, 710_002, 710_003];
    let venues = venue_indices.map(|index| VenueOrderId::new(index.to_string()));
    let trade_ids = [900_001, 900_002, 900_003];
    let requested = Quantity::from("0.0088");
    let partial = Quantity::from("0.0044");
    let list_id = OrderListId::new("OL-PARTIAL");
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(trader_id())
        .strategy_id(strategy_id())
        .instrument_id(eth_perp_id())
        .client_order_id(ids[0])
        .side(OrderSide::Buy)
        .quantity(requested)
        .price(Price::from("2361.31"))
        .time_in_force(TimeInForce::Gtc)
        .order_list_id(list_id)
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(ids[1..legs].to_vec())
        .build();
    let mut orders = vec![parent];

    for (index, kind, limit, trigger) in [
        (1, OrderType::StopLimit, "2300.11", "2302.33"),
        (2, OrderType::LimitIfTouched, "2400.22", "2402.44"),
    ]
    .into_iter()
    .take(legs - 1)
    {
        let mut child = OrderTestBuilder::new(kind);
        child
            .trader_id(trader_id())
            .strategy_id(strategy_id())
            .instrument_id(eth_perp_id())
            .client_order_id(ids[index])
            .side(OrderSide::Sell)
            .quantity(requested)
            .price(Price::from(limit))
            .trigger_price(Price::from(trigger))
            .reduce_only(true)
            .order_list_id(list_id)
            .parent_order_id(ids[0]);

        if legs == ids.len() {
            child
                .contingency_type(ContingencyType::Oco)
                .linked_order_ids(vec![ids[ids.len() - index]]);
        }

        orders.push(child.build());
    }

    for order in &orders {
        cache_order(&cache, order.clone());
    }

    client
        .submit_order_list(submit_order_list_command(&orders, list_id.as_str()))
        .unwrap();

    for order in &orders {
        let event = process_execution_event(&mut rx, &mut engine).await;

        let ExecutionEvent::Order(OrderEventAny::Submitted(event)) = event else {
            panic!("expected submitted event");
        };

        assert_eq!(event.client_order_id, order.client_order_id());
    }

    await_send_tx_count(&state, 1).await;
    let body = batch_tx_infos(&state.send_txs().await[0]).remove(0);
    let wire_legs = body["Orders"].as_array().unwrap();
    let indices: Vec<_> = wire_legs
        .iter()
        .map(|leg| leg["ClientOrderIndex"].as_i64().unwrap())
        .collect();

    let mut rows: Vec<_> = orders
        .iter()
        .enumerate()
        .map(|(index, order)| {
            let mut row = http_order_fixture(
                venues[index].as_str(),
                &indices[index].to_string(),
                if index == 0 { "open" } else { "pending" },
                "0.0000",
            );
            row["initial_base_amount"] = json!(if index == 0 { "0.0088" } else { "0.0000" });
            row["remaining_base_amount"] = row["initial_base_amount"].clone();
            row["base_size"] = json!(if index == 0 { 88 } else { 0 });
            row["price"] = json!(order.price().unwrap().to_string());
            row["base_price"] = wire_legs[index]["Price"].clone();
            row["nonce"] = body["Nonce"].clone();
            row["order_expiry"] = wire_legs[index]["OrderExpiry"].clone();

            if index == 0 {
                row["to_trigger_order_id_0"] = json!(venues[1].as_str());

                if legs == ids.len() {
                    row["to_trigger_order_id_1"] = json!(venues[2].as_str());
                }
            } else {
                row["is_ask"] = json!(true);
                row["side"] = json!("sell");
                row["reduce_only"] = json!(true);
                row["type"] = json!(if index == 1 {
                    "stop-loss-limit"
                } else {
                    "take-profit-limit"
                });
                row["trigger_price"] = json!(order.trigger_price().unwrap().to_string());
                row["trigger_status"] = json!("parent-order");
                row["parent_order_index"] = json!(venue_indices[0]);
                row["parent_order_id"] = json!(venues[0].as_str());

                if legs == ids.len() {
                    row["to_cancel_order_id_0"] = json!(venues[venues.len() - index].as_str());
                }
            }

            row
        })
        .collect();

    let order_frame = |rows: &[Value]| {
        json!({
            "type":"update/account_all_orders",
            "channel":format!("account_all_orders:{TEST_ACCOUNT_INDEX}"),
            "orders":{"0":rows},
        })
    };

    let trade_frame = |trade: &Value| {
        json!({
            "type":"update/account_all_trades",
            "channel":format!("account_all_trades:{TEST_ACCOUNT_INDEX}"),
            "trades":{"0":[trade]},
        })
    };

    state.push_frame(&order_frame(&rows));

    for order in &orders {
        let event = process_execution_event(&mut rx, &mut engine).await;

        let ExecutionEvent::Order(OrderEventAny::Accepted(event)) = event else {
            panic!("expected accepted event");
        };

        assert_eq!(event.client_order_id, order.client_order_id());
    }

    let mut opening = http_trade_fixture(trade_ids[0], indices[0]);
    opening["bid_id"] = json!(venue_indices[0]);
    opening["bid_id_str"] = json!(venues[0].as_str());
    opening["size"] = json!("0.0044");
    opening["usd_amount"] = json!("10.352012");
    rows[0]["filled_base_amount"] = json!("0.0044");
    rows[0]["filled_quote_amount"] = json!("10.352012");
    rows[0]["remaining_base_amount"] = json!("0.0044");
    state.push_frame(&trade_frame(&opening));
    state.push_frame(&order_frame(&rows));
    let event = process_execution_event(&mut rx, &mut engine).await;
    assert!(matches!(
        event,
        ExecutionEvent::Order(OrderEventAny::Filled(_))
    ));

    let cmd = GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        true,
        Some(eth_perp_id()),
        None,
        None,
        None,
        None,
        None,
    );

    *state.active_orders_response.lock().await = Some(http_orders_payload(&rows, None));
    let held = client.generate_order_status_reports(&cmd).await.unwrap();
    assert_eq!(held.len(), legs);
    let parent = cache.borrow().order_owned(&ids[0]).unwrap();
    assert_eq!(parent.status(), OrderStatus::PartiallyFilled);
    assert_eq!(parent.quantity(), requested);
    assert_eq!(parent.filled_qty(), partial);
    assert_eq!(parent.leaves_qty(), partial);

    for (index, order) in orders.iter().enumerate().skip(1) {
        let child = cache.borrow().order_owned(&ids[index]).unwrap();
        let report = held
            .iter()
            .find(|report| report.client_order_id == Some(ids[index]))
            .unwrap();
        assert_eq!(child.status(), OrderStatus::Accepted);
        assert_eq!(child.quantity(), requested);
        assert_eq!(child.filled_qty(), Quantity::from("0.0000"));
        assert_eq!(report.quantity, requested);
        assert_eq!(report.filled_qty, Quantity::from("0.0000"));
        assert_eq!(report.order_status, OrderStatus::Accepted);
        assert_eq!(report.venue_order_id, venues[index]);
        assert_eq!(report.account_id, account_id());
        assert_eq!(report.instrument_id, eth_perp_id());
        assert_eq!(report.order_side, Some(OrderSide::Sell));
        assert_eq!(report.order_type, order.order_type());
        assert_eq!(report.price, order.price());
        assert_eq!(report.trigger_price, order.trigger_price());
        assert!(report.reduce_only);
        assert_eq!(report.parent_order_id, Some(ids[0]));
        assert_eq!(report.linked_order_ids.as_deref(), order.linked_order_ids());
        assert_eq!(report.contingency_type, order.contingency_type());
        rows[index]["status"] = json!("open");
        rows[index]["initial_base_amount"] = json!("0.0044");
        rows[index]["remaining_base_amount"] = json!("0.0044");
        rows[index]["base_size"] = json!(44);
        rows[index]["trigger_status"] = json!("mark-price");
        rows[index]["parent_order_index"] = json!(0);
        rows[index]["parent_order_id"] = json!("0");
        rows[index]["to_cancel_order_id_0"] = json!("0");
    }

    state.push_frame(&order_frame(&rows[1..]));

    for (index, order) in orders.iter().enumerate().skip(1) {
        let event = process_execution_event(&mut rx, &mut engine).await;

        let ExecutionEvent::Order(OrderEventAny::Updated(update)) = event else {
            panic!("expected venue child sizing update");
        };

        assert_eq!(update.quantity, partial);
        assert_eq!(update.client_order_id, ids[index]);
        assert_eq!(update.venue_order_id, Some(venues[index]));
        assert_eq!(update.account_id, Some(account_id()));
        assert_eq!(update.trader_id, trader_id());
        assert_eq!(update.strategy_id, strategy_id());
        assert_eq!(update.instrument_id, eth_perp_id());
        assert_eq!(update.price, order.price());
        assert_eq!(update.trigger_price, order.trigger_price());
    }

    let effective = if complete_parent { requested } else { partial };
    let mut second = opening.clone();
    second["trade_id"] = json!(trade_ids[1]);
    second["trade_id_str"] = json!(trade_ids[1].to_string());
    second["price"] = json!("2352.77");
    second["usd_amount"] = json!("10.352188");
    second["timestamp"] = json!(1_777_941_384_182_i64);
    rows[0]["status"] = json!(if complete_parent {
        "filled"
    } else {
        "canceled"
    });
    rows[0]["remaining_base_amount"] = json!("0.0000");

    if complete_parent {
        rows[0]["filled_base_amount"] = json!("0.0088");
        rows[0]["filled_quote_amount"] = json!("20.704200");

        for row in &mut rows[1..] {
            row["initial_base_amount"] = json!("0.0088");
            row["remaining_base_amount"] = json!("0.0088");
            row["base_size"] = json!(88);
        }

        state.push_frame(&trade_frame(&second));
    }

    state.push_frame(&order_frame(&rows));

    for _ in 0..if complete_parent { legs } else { 1 } {
        process_execution_event(&mut rx, &mut engine).await;
    }

    *state.active_orders_response.lock().await = Some(http_orders_payload(&rows[1..], None));
    let active = client.generate_order_status_reports(&cmd).await.unwrap();
    assert_eq!(active.len(), legs - 1);

    for (index, order) in orders.iter().enumerate().skip(1) {
        let child = cache.borrow().order_owned(&ids[index]).unwrap();
        let report = active
            .iter()
            .find(|report| report.client_order_id == Some(ids[index]))
            .unwrap();
        assert_eq!(child.status(), OrderStatus::Accepted);
        assert_eq!(child.quantity(), effective);
        assert_eq!(child.filled_qty(), Quantity::from("0.0000"));
        assert_eq!(child.is_triggered(), Some(false));
        assert_eq!(report.quantity, effective);
        assert_eq!(report.order_type, order.order_type());
        assert_eq!(report.parent_order_id, Some(ids[0]));
        assert_eq!(report.linked_order_ids.as_deref(), order.linked_order_ids());
        assert_eq!(report.contingency_type, order.contingency_type());
    }

    let mut exit = http_trade_fixture(trade_ids[2], 0);
    exit["ask_id"] = json!(venue_indices[1]);
    exit["ask_id_str"] = json!(venues[1].as_str());
    exit["ask_client_id"] = json!(indices[1]);
    exit["ask_client_id_str"] = json!(indices[1].to_string());
    exit["ask_account_id"] = json!(TEST_ACCOUNT_INDEX);
    exit["bid_account_id"] = json!(91_249);
    exit["size"] = json!(effective.to_string());
    exit["price"] = json!("2301.23");
    exit["usd_amount"] = json!(if complete_parent {
        "20.250824"
    } else {
        "10.125412"
    });
    exit["timestamp"] = json!(1_777_941_384_183_i64);
    rows[1]["status"] = json!("filled");
    rows[1]["remaining_base_amount"] = json!("0.0000");
    rows[1]["filled_base_amount"] = json!(effective.to_string());
    rows[1]["filled_quote_amount"] = exit["usd_amount"].clone();
    rows[1]["type"] = json!("limit");
    rows[1]["trigger_price"] = json!("0.00");

    if legs == ids.len() {
        rows[2]["status"] = json!("canceled-oco");
        rows[2]["remaining_base_amount"] = json!("0.0000");
    }

    if trade_first {
        state.push_frame(&trade_frame(&exit));
    }

    state.push_frame(&order_frame(&rows[1..]));
    if !trade_first {
        state.push_frame(&trade_frame(&exit));
    }

    while orders.iter().any(|order| {
        !cache
            .borrow()
            .order(&order.client_order_id())
            .unwrap()
            .is_closed()
    }) {
        process_execution_event(&mut rx, &mut engine).await;
    }

    let parent = cache.borrow().order_owned(&ids[0]).unwrap();
    let child = cache.borrow().order_owned(&ids[1]).unwrap();

    let parent_fills: Vec<_> = parent
        .events()
        .into_iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some((
                fill.trade_id,
                fill.last_qty,
                fill.last_px,
                fill.commission,
                fill.order_side,
            )),
            _ => None,
        })
        .collect();

    let mut expected = vec![(
        TradeId::new(trade_ids[0].to_string()),
        partial,
        Price::from("2352.73"),
        Some(Money::from("0.00202899 USDC")),
        OrderSide::Buy,
    )];

    if complete_parent {
        expected.push((
            TradeId::new(trade_ids[1].to_string()),
            partial,
            Price::from("2352.77"),
            Some(Money::from("0.00202903 USDC")),
            OrderSide::Buy,
        ));
    }

    let child_fills: Vec<_> = child
        .events()
        .into_iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some((
                fill.trade_id,
                fill.last_qty,
                fill.last_px,
                fill.commission,
                fill.order_side,
                fill.order_type,
            )),
            _ => None,
        })
        .collect();

    assert_eq!(
        parent.status(),
        if complete_parent {
            OrderStatus::Filled
        } else {
            OrderStatus::Canceled
        }
    );
    assert_eq!(parent.quantity(), requested);
    assert_eq!(parent.filled_qty(), effective);
    assert_eq!(parent_fills, expected);
    assert_eq!(child.status(), OrderStatus::Filled);
    assert_eq!(child.quantity(), effective);
    assert_eq!(child.filled_qty(), effective);
    assert_eq!(child.leaves_qty(), Quantity::from("0.0000"));
    assert_eq!(child.is_triggered(), Some(true));
    assert_eq!(child.parent_order_id(), Some(ids[0]));
    assert_eq!(child.trigger_price(), orders[1].trigger_price());
    assert_eq!(child.linked_order_ids(), orders[1].linked_order_ids());
    assert_eq!(
        child_fills,
        vec![(
            TradeId::new(trade_ids[2].to_string()),
            effective,
            Price::from("2301.23"),
            Some(Money::from(if complete_parent {
                "0.00056702 USDC"
            } else {
                "0.00028351 USDC"
            })),
            OrderSide::Sell,
            OrderType::StopLimit
        )]
    );

    if legs == ids.len() {
        let peer = cache.borrow().order_owned(&ids[2]).unwrap();
        assert_eq!(peer.status(), OrderStatus::Canceled);
        assert_eq!(peer.quantity(), effective);
        assert_eq!(peer.filled_qty(), Quantity::from("0.0000"));
        assert_eq!(peer.parent_order_id(), Some(ids[0]));
        assert_eq!(peer.linked_order_ids(), Some([ids[1]].as_slice()));
    }

    {
        let cache = cache.borrow();
        assert!(
            cache
                .positions_open(None, Some(&eth_perp_id()), None, None, None)
                .is_empty()
        );
        let closed = cache.positions_closed(None, Some(&eth_perp_id()), None, None, None);
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].quantity, Quantity::from("0.0000"));
        assert_eq!(
            closed[0].trade_ids(),
            expected
                .iter()
                .map(|fill| fill.0)
                .chain([TradeId::new(trade_ids[2].to_string())])
                .collect::<Vec<_>>()
        );
    }

    state.push_frame(&trade_frame(&opening));
    if complete_parent {
        state.push_frame(&trade_frame(&second));
    }

    state.push_frame(&trade_frame(&exit));
    state.push_frame(&order_frame(&rows));
    assert!(
        next_order_event(&mut rx, Duration::from_millis(250))
            .await
            .is_none()
    );
    client.disconnect().await.unwrap();
}

async fn process_execution_event(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    engine: &mut ExecutionEngine,
) -> ExecutionEvent {
    let event = next_event_matching(rx, Duration::from_secs(5), |event| {
        matches!(event, ExecutionEvent::Order(_) | ExecutionEvent::Report(_))
    })
    .await
    .expect("expected execution event");

    match &event {
        ExecutionEvent::Order(order) => engine.process(order),
        ExecutionEvent::Report(report) => engine.reconcile_execution_report(report),
        _ => unreachable!(),
    }

    event
}

#[rstest]
#[case::untracked(false, false)]
#[case::unapplied(true, false)]
#[case::applied(true, true)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_gap_fill_delivery_tracks_application(
    #[case] tracked: bool,
    #[case] applied: bool,
) {
    set_message_bus(Rc::new(RefCell::new(MessageBus::new(
        trader_id(),
        UUID4::new(),
        None,
        None,
    ))));
    let (address, state) = start_server().await;
    let (mut client, mut events, cache) = build_client(address);
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let mut engine = ExecutionEngine::new(clock, cache.clone(), None);
    let cloid = ClientOrderId::from("562947905631053");

    if tracked {
        let order = make_limit_order(
            cloid.as_str(),
            OrderSide::Buy,
            Quantity::from("0.1336"),
            Price::from("2361.31"),
            TimeInForce::Gtc,
            false,
            false,
        );
        cache_accepted_order(&cache, order, VenueOrderId::from("562947905631053"));
    }

    client.connect().await.unwrap();
    let original_subscriptions = state.subscribes().await.len();
    state.push_frame(&json!({"type":"shutdown", "close_in_ms":10000}));
    await_subscribe_count(&state, original_subscriptions + 4).await;
    let trade = http_trade_fixture(19_209_006_977, 42);
    *state.trades_response.lock().await = Some(json!({"code":200,"trades":[trade.clone()]}));

    let command = GenerateFillReports::new(
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    );

    let reports = client.generate_fill_reports(command.clone()).await.unwrap();
    assert_eq!(reports.len(), 1);
    let report = &reports[0];
    assert_eq!(report.account_id, account_id());
    assert_eq!(report.instrument_id, eth_perp_id());
    assert_eq!(
        report.client_order_id,
        Some(ClientOrderId::from("562947905631053"))
    );
    assert_eq!(report.venue_order_id, VenueOrderId::from("562947905631053"));
    assert_eq!(report.trade_id, TradeId::from("19209006977"));
    assert_eq!(report.order_side, OrderSide::Buy);
    assert_eq!(report.last_qty, Quantity::from("0.1336"));
    assert_eq!(report.last_px, Price::from("2352.73"));
    assert_eq!(report.commission, Money::from("0.06160765 USDC"));
    assert_eq!(report.liquidity_side, LiquiditySide::Taker);
    assert_eq!(report.avg_px, None);
    assert_eq!(report.venue_position_id, None);
    assert_eq!(report.ts_event, UnixNanos::from(1_777_941_384_181_000_000));
    let repeated = client.generate_fill_reports(command).await.unwrap();
    assert_eq!(repeated.len(), 1);
    assert_eq!(repeated[0].trade_id, report.trade_id);

    if applied {
        engine.reconcile_fill_report(report);
        let cached = cache.borrow().order(&cloid).unwrap().clone();
        assert_eq!(cached.filled_qty(), report.last_qty);
        assert_eq!(cached.trade_ids(), vec![&report.trade_id]);
    }

    state.push_frame(&json!({"type":"update/account_all_trades", "channel":format!("account_all_trades:{TEST_ACCOUNT_INDEX}"), "trades":{"0":[trade.clone()]}}));

    if !applied {
        let delivered = process_execution_event(&mut events, &mut engine).await;
        match delivered {
            ExecutionEvent::Order(OrderEventAny::Filled(fill)) => {
                assert!(tracked);
                assert_eq!(fill.trade_id, report.trade_id);
                assert_eq!(fill.last_qty, report.last_qty);
            }
            ExecutionEvent::Report(ExecutionReport::Fill(fill)) => {
                assert!(!tracked);
                assert_eq!(fill.trade_id, report.trade_id);
                assert_eq!(fill.last_qty, report.last_qty);
            }
            other => panic!("expected gap fill, was {other:?}"),
        }
    }

    state.push_frame(&json!({"type":"update/account_all_trades", "channel":format!("account_all_trades:{TEST_ACCOUNT_INDEX}"), "trades":{"0":[trade]}}));

    let duplicate = next_event_matching(&mut events, Duration::from_millis(300), |event| {
        matches!(
            event,
            ExecutionEvent::Order(OrderEventAny::Filled(_))
                | ExecutionEvent::Report(ExecutionReport::Fill(_))
        )
    })
    .await;

    assert!(
        duplicate.is_none(),
        "reconciled fill must not be delivered again as live: {duplicate:?}"
    );

    if tracked {
        let cached = cache.borrow().order(&cloid).unwrap().clone();
        assert_eq!(cached.status(), OrderStatus::Filled);
        assert_eq!(cached.filled_qty(), report.last_qty);
        assert_eq!(cached.trade_ids(), vec![&report.trade_id]);
    }

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::price(None, 100)]
#[case::quantity(Some(Quantity::from("0.0075")), 125)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_modify_reduce_remainder_after_http_restoration(
    #[case] quantity: Option<Quantity>,
    #[case] expected_base: i64,
    #[values(false, true)] worker: bool,
    #[values(false, true)] bulk: bool,
) {
    let (addr, state) = start_server().await;
    let (mut client, _rx, cache) = build_client(addr);
    client.connect().await.unwrap();
    let order = make_limit_order(
        "REDUCE-RESTORED",
        OrderSide::Buy,
        Quantity::from("0.0050"),
        Price::from("2361.31"),
        TimeInForce::Gtc,
        false,
        false,
    );
    let cloid = order.client_order_id();
    let venue = VenueOrderId::from("281476929510301");
    cache_order(&cache, order);
    let accepted = OrderEventAny::Accepted(OrderAccepted::new(
        trader_id(),
        strategy_id(),
        eth_perp_id(),
        cloid,
        venue,
        account_id(),
        UUID4::new(),
        UnixNanos::from(1),
        UnixNanos::from(1),
        false,
        None,
    ));
    cache.borrow_mut().update_order(&accepted).unwrap();

    for remaining in ["0.0050", "0.0075"] {
        let mut row = http_order_fixture(venue.as_str(), cloid.as_str(), "open", "0.0000");
        row["initial_base_amount"] = json!("0.0100");
        row["remaining_base_amount"] = json!(remaining);
        *state.active_orders_response.lock().await = Some(http_orders_payload(&[row], None));

        let report = if bulk {
            let command = GenerateOrderStatusReports::new(
                UUID4::new(),
                UnixNanos::from(4),
                true,
                Some(eth_perp_id()),
                None,
                None,
                None,
                None,
                None,
            );

            let mut reports = generate_order_status_reports(&client, &command, worker)
                .await
                .unwrap();
            assert_eq!(reports.len(), 1);
            reports.remove(0)
        } else {
            let command = GenerateOrderStatusReport::new(
                UUID4::new(),
                UnixNanos::from(4),
                Some(eth_perp_id()),
                Some(cloid),
                Some(venue),
                None,
                None,
                None,
            );

            generate_order_status_report(&client, &command, worker)
                .await
                .unwrap()
                .unwrap()
        };

        assert_eq!(report.quantity, Quantity::from(remaining));
        assert_eq!(report.filled_qty, Quantity::from("0.0000"));
        assert_eq!(report.client_order_id, Some(cloid));
    }

    client
        .modify_order(ModifyOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            eth_perp_id(),
            cloid,
            Some(venue),
            quantity,
            Some(Price::from("2400.00")),
            None,
            UUID4::new(),
            UnixNanos::from(5),
            None,
            None,
            None,
        ))
        .unwrap();
    await_send_tx_count(&state, 1).await;
    let frames = state.send_txs().await;
    let info = send_tx_info(&frames[0]);

    assert_eq!(send_tx_type(&frames[0]), 17);
    assert_eq!(info["Index"], 281_476_929_510_301_i64);
    assert_eq!(info["BaseAmount"], expected_base);
    assert_eq!(info["Price"], 240_000);
    assert_eq!(
        cache.borrow().order(&cloid).unwrap().quantity(),
        Quantity::from("0.0050")
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_resolved_single_cancel_probe_spends_no_rest_quota() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.unwrap();
    let id = ClientOrderId::from("O-CANCEL-RESOLVED-PROBE");
    let (index, venue_id) = seed_open_order(
        &client,
        &cache,
        &state,
        &mut rx,
        id.as_str(),
        "281476929510801",
    )
    .await;
    let pending = OrderEventAny::PendingCancel(OrderPendingCancel::new(
        trader_id(),
        strategy_id(),
        eth_perp_id(),
        id,
        Some(account_id()),
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        false,
        Some(venue_id),
        None,
    ));
    cache.borrow_mut().update_order(&pending).unwrap();
    client
        .cancel_order(CancelOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            eth_perp_id(),
            id,
            Some(venue_id),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();
    await_send_tx_count(&state, 2).await;
    let mut entry = account_all_orders_open_entry(
        index,
        venue_id.as_str(),
        &index.to_string(),
        TEST_ORDER_NONCE,
    );
    entry["status"] = json!("canceled");
    entry["remaining_base_amount"] = json!("0.0000");
    state.push_frame(&json!({
        "type":"update/account_all_orders", "channel":format!("account_all_orders:{TEST_ACCOUNT_INDEX}"),
        "orders":{"0":[entry]},
    }));
    let canceled = next_order_event(&mut rx, Duration::from_secs(2))
        .await
        .unwrap();
    assert!(matches!(&canceled, OrderEventAny::Canceled(event) if event.client_order_id == id));
    cache.borrow_mut().update_order(&canceled).unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;
    client.disconnect().await.unwrap();
    assert_eq!(
        cache.borrow().order(&id).unwrap().status(),
        OrderStatus::Canceled
    );
    assert_eq!(state.active_orders_calls.load(Ordering::Acquire), 0);
    assert_eq!(state.inactive_orders_calls.load(Ordering::Acquire), 0);
    assert_eq!(state.tx_calls.load(Ordering::Acquire), 0);
}

#[rstest]
#[case::transaction(0)]
#[case::active_orders(1)]
#[case::inactive_page(2)]
#[case::account_orders(3)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_streamed_cancel_stops_remaining_recovery_reads(#[case] stage: u8) {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.unwrap();
    let id = ClientOrderId::from("O-CANCEL-DURING-LOOKUP");
    let (index, venue) = seed_open_order(
        &client,
        &cache,
        &state,
        &mut rx,
        id.as_str(),
        "281476929510810",
    )
    .await;
    let pending = OrderEventAny::PendingCancel(OrderPendingCancel::new(
        trader_id(),
        strategy_id(),
        eth_perp_id(),
        id,
        Some(account_id()),
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        false,
        Some(venue),
        None,
    ));
    cache.borrow_mut().update_order(&pending).unwrap();
    state
        .tx_responses
        .lock()
        .await
        .push_back(json!({"status":2,"event_info":""}));
    *state.active_orders_response.lock().await = Some(http_orders_payload(&[], None));
    *state.inactive_orders_response.lock().await =
        Some(http_orders_payload(&[], Some("next-page")));
    state
        .tx_response_blocked
        .store(stage == 0, Ordering::Release);
    state
        .active_orders_response_blocked
        .store(stage == 1, Ordering::Release);
    state
        .inactive_orders_response_blocked
        .store(stage == 2, Ordering::Release);
    state
        .account_orders_response_blocked
        .store(stage == 3, Ordering::Release);
    client
        .cancel_order(CancelOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            eth_perp_id(),
            id,
            Some(venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();
    wait_until_async(
        || {
            let state = state.clone();

            async move {
                match stage {
                    0 => state.tx_calls.load(Ordering::Acquire) == 1,
                    1 => state.active_orders_calls.load(Ordering::Acquire) == 1,
                    3 => state.account_orders_calls.load(Ordering::Acquire) == 1,
                    _ => state.inactive_orders_calls.load(Ordering::Acquire) == 1,
                }
            }
        },
        Duration::from_secs(5),
    )
    .await;

    let mut entry =
        account_all_orders_open_entry(index, venue.as_str(), &index.to_string(), TEST_ORDER_NONCE);
    entry["status"] = json!("canceled");
    entry["remaining_base_amount"] = json!("0.0000");
    state.push_frame(&json!({
        "type":"update/account_all_orders", "channel":format!("account_all_orders:{TEST_ACCOUNT_INDEX}"),
        "orders":{"0":[entry]},
    }));
    let event = next_order_event(&mut rx, Duration::from_secs(2))
        .await
        .unwrap();
    assert!(matches!(&event, OrderEventAny::Canceled(e) if e.client_order_id == id));
    cache.borrow_mut().update_order(&event).unwrap();
    state.tx_response_blocked.store(false, Ordering::Release);
    state
        .active_orders_response_blocked
        .store(false, Ordering::Release);
    state
        .inactive_orders_response_blocked
        .store(false, Ordering::Release);
    state
        .account_orders_response_blocked
        .store(false, Ordering::Release);
    state.account_orders_response_release.notify_one();
    state.tx_response_release.notify_one();
    state.active_orders_response_release.notify_one();
    state.inactive_orders_response_release.notify_one();

    let extra = next_event_matching(&mut rx, Duration::from_millis(300), |event| {
        matches!(event, ExecutionEvent::Order(_) | ExecutionEvent::Report(_))
    })
    .await;

    client.disconnect().await.unwrap();
    assert!(extra.is_none());
    assert_eq!(
        cache.borrow().order(&id).unwrap().status(),
        OrderStatus::Canceled
    );
    assert_eq!(state.tx_calls.load(Ordering::Acquire), 1);
    assert_eq!(
        state.account_orders_calls.load(Ordering::Acquire),
        usize::from(stage != 0)
    );
    assert_eq!(
        state.active_orders_calls.load(Ordering::Acquire),
        usize::from(matches!(stage, 1 | 2))
    );
    assert_eq!(
        state.inactive_orders_calls.load(Ordering::Acquire),
        usize::from(stage == 2)
    );
}

#[rstest]
#[case::not_indexed(false)]
#[case::still_working(true)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_executed_single_cancel_retries_until_terminal_status(#[case] working: bool) {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.unwrap();
    let id = ClientOrderId::from("O-CANCEL-DELAYED-STATUS");
    let (index, venue) = seed_open_order(
        &client,
        &cache,
        &state,
        &mut rx,
        id.as_str(),
        "281476929510811",
    )
    .await;
    let pending = OrderEventAny::PendingCancel(OrderPendingCancel::new(
        trader_id(),
        strategy_id(),
        eth_perp_id(),
        id,
        Some(account_id()),
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        false,
        Some(venue),
        None,
    ));
    cache.borrow_mut().update_order(&pending).unwrap();
    let row = http_order_fixture(venue.as_str(), &index.to_string(), "open", "0.0000");
    state.active_orders_responses.lock().await.extend([
        http_orders_payload(
            if working {
                std::slice::from_ref(&row)
            } else {
                &[]
            },
            None,
        ),
        http_orders_payload(&[], None),
    ]);

    state.tx_responses.lock().await.extend([
        json!({"status":2,"event_info":""}),
        json!({"status":2,"event_info":""}),
    ]);

    if !working {
        state
            .inactive_orders_responses
            .lock()
            .await
            .push_back(http_orders_payload(&[], None));
    }

    *state.inactive_orders_response.lock().await = Some(http_orders_payload(
        &[http_order_fixture(
            venue.as_str(),
            &index.to_string(),
            "canceled",
            "0.0000",
        )],
        None,
    ));
    client
        .cancel_order(CancelOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            eth_perp_id(),
            id,
            Some(venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();
    wait_until_async(
        || {
            let state = state.clone();
            async move { state.active_orders_calls.load(Ordering::Acquire) == 1 }
        },
        Duration::from_secs(5),
    )
    .await;

    if working {
        let event = next_event_matching(&mut rx, Duration::from_secs(1), |event| {
            matches!(event, ExecutionEvent::Report(ExecutionReport::Order(_)))
        })
        .await
        .unwrap();

        let ExecutionEvent::Report(ExecutionReport::Order(report)) = event else {
            unreachable!()
        };

        assert_eq!(report.client_order_id, Some(id));
        assert_eq!(report.order_status, OrderStatus::PendingCancel);
    } else {
        wait_until_async(
            || {
                let state = state.clone();
                async move { state.inactive_orders_calls.load(Ordering::Acquire) == 1 }
            },
            Duration::from_secs(1),
        )
        .await;
    }

    assert_eq!(
        cache.borrow().order(&id).unwrap().status(),
        OrderStatus::PendingCancel
    );

    let event = next_event_matching(&mut rx, Duration::from_secs(5), |event| {
        matches!(event, ExecutionEvent::Report(ExecutionReport::Order(report)) if report.order_status == OrderStatus::Canceled)
    }).await.expect("executed cancellation must retry an unindexed terminal status");

    client.disconnect().await.unwrap();

    let ExecutionEvent::Report(ExecutionReport::Order(report)) = event else {
        unreachable!()
    };

    assert_eq!(report.client_order_id, Some(id));
    assert_eq!(report.venue_order_id, venue);
    assert_eq!(report.account_id, account_id());
    assert_eq!(report.instrument_id, eth_perp_id());
    assert_eq!(report.order_status, OrderStatus::Canceled);
    assert_eq!(report.filled_qty, Quantity::from("0.0000"));
    assert_eq!(state.tx_calls.load(Ordering::Acquire), 2);
    assert_eq!(state.active_orders_calls.load(Ordering::Acquire), 2);
    assert_eq!(
        state.inactive_orders_calls.load(Ordering::Acquire),
        if working { 1 } else { 2 }
    );
}

#[rstest]
#[case::pending(1)]
#[case::pending_final(3)]
#[tokio::test(flavor = "multi_thread")]
async fn test_scheduled_cancel_startup_waits_for_execution(#[case] status: i64) {
    let (addr, state) = start_server().await;
    let mut config = build_config(addr);
    config.scheduled_cancel_timeout_secs = Some(420);
    let (mut client, _, _) = build_client_with(config);
    state
        .tx_responses
        .lock()
        .await
        .push_back(json!({"status":status,"event_info":"not executed yet"}));
    client.connect().await.unwrap();
    assert!(client.is_connected());
    assert_eq!(state.send_txs().await.len(), 1);
    assert_eq!(state.tx_calls.load(Ordering::Relaxed), 2);
    let info = send_tx_info(&state.send_txs().await[0]);
    assert_eq!(info["TimeInForce"], 1);
    assert_eq!(info["Nonce"], TEST_NEXT_NONCE);
    client.disconnect().await.unwrap();
    assert!(client.pending_tasks_all_finished());
    assert_eq!(state.send_txs().await.len(), 1);
}

#[rstest]
#[case::scheduled(true, false)]
#[case::immediate(false, false)]
#[case::executed_with_application_error(true, true)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_account_cancel_after_reconnect_uses_venue_nonce(
    #[case] scheduled: bool,
    #[case] application_error: bool,
) {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, cache) = build_client(addr);
    client.connect().await.unwrap();
    state.close_after_next_frame.store(true, Ordering::Release);
    let (cloid, index, nonce) = submit_unanswered_ioc(&client, &mut rx, &cache, &state).await;
    await_tx_calls(&state, 3).await;

    let cancel_nonce = nonce + 1;
    let mut nonce_ready = state.next_nonce_response_ready.subscribe();
    state.next_nonce.store(cancel_nonce, Ordering::Release);
    await_next_nonce_response(&mut nonce_ready, cancel_nonce, Duration::from_secs(5)).await;

    if application_error {
        state.tx_responses_by_nonce.lock().await.insert(
            cancel_nonce,
            json!({
                "type": LighterTxType::CancelAllOrders as u8,
                "status": 2,
                "event_info": r#"{"ae":"rejected schedule"}"#,
            }),
        );
    }

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);

    let result = loop {
        let attempt = if scheduled {
            let target_ms = get_atomic_clock_realtime().get_time_ms() + 420_000;
            client.schedule_cancel(Some(target_ms)).await.map(|_| ())
        } else {
            client.cancel_all_orders_account().await.map(|_| ())
        };

        match &attempt {
            Err(e)
                if e.to_string().contains("nonce refresh")
                    && tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            _ => break attempt,
        }
    };

    if application_error {
        assert!(
            result
                .unwrap_err()
                .to_string()
                .ends_with("failed: rejected schedule")
        );
    } else {
        result.unwrap();
    }

    let frames = state.send_txs().await;
    assert_eq!(frames.len(), 2);
    let info = send_tx_info(&frames[1]);
    let kind = send_tx_type(&frames[1]);
    assert_eq!(kind, LighterTxType::CancelAllOrders as u8);
    assert_eq!(info["Nonce"], cancel_nonce);
    assert_eq!(info["TimeInForce"], u8::from(scheduled));

    // Confirm the original unanswered IOC create stayed Pending in unanswered_creates at its
    // original nonce after the control tx: a competing executed account_tx at `nonce` triggers
    // supersession rejection ONLY while `create_submission_is_pending(cloid, index, nonce)` holds.
    let _ = index;
    state.push_frame(&json!({
        "type": "update/account_tx",
        "channel": format!("account_tx:{TEST_ACCOUNT_INDEX}"),
        "txs": [{
            "type": LighterTxType::CancelAllOrders as u8,
            "status": 2,
            "hash": "00000000000000000000000000000000000000000000000000000000000000000000000000000001",
            "account_index": TEST_ACCOUNT_INDEX,
            "api_key_index": TEST_API_KEY_INDEX,
            "nonce": nonce,
            "event_info": r#"{"ae":""}"#,
        }],
    }));
    assert!(matches!(
        next_order_event(&mut rx, Duration::from_secs(2)).await,
        Some(OrderEventAny::Rejected(event))
            if event.client_order_id == cloid
                && event.reason.as_str()
                    == "Lighter create not applied: another transaction executed at its nonce"
    ));
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::failed(0, "rejected control")]
#[case::application_error(2, r#"{"ae":"rejected schedule"}"#)]
#[case::wrong_identity(2, "")]
#[tokio::test(flavor = "multi_thread")]
async fn test_scheduled_cancel_arming_failure_cleans_session(
    #[case] status: i64,
    #[case] event: &str,
) {
    let (addr, state) = start_server().await;
    let mut config = build_config(addr);
    config.scheduled_cancel_timeout_secs = Some(420);
    let (mut client, _, _) = build_client_with(config);
    let mut response = json!({"status": status, "event_info": event});
    if status == 2 && event.is_empty() {
        response["hash"] = json!("wrong-hash");
    }

    state.tx_responses.lock().await.push_back(response);
    let error = client.connect().await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "failed to arm Lighter scheduled cancellation"
    );
    assert!(!client.is_connected());
    assert!(client.pending_tasks_all_finished());
    assert_eq!(state.send_txs().await.len(), 1);
    client.connect().await.unwrap();
    client.disconnect().await.unwrap();
    assert_eq!(state.send_txs().await.len(), 2);
    assert!(
        state
            .send_txs()
            .await
            .iter()
            .all(|frame| send_tx_info(frame)["TimeInForce"] == 1)
    );
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_scheduled_cancel_pending_startup_is_bounded() {
    let (addr, state) = start_server().await;
    let mut config = build_config(addr);
    config.scheduled_cancel_timeout_secs = Some(420);
    let (mut client, _, _) = build_client_with(config);
    state
        .tx_responses_by_nonce
        .lock()
        .await
        .insert(TEST_NEXT_NONCE, json!({"status":1,"event_info":""}));
    let error = tokio::time::timeout(Duration::from_secs(35), client.connect())
        .await
        .unwrap()
        .unwrap_err();
    assert!(format!("{error:#}").contains("timed out"));
    assert!(!client.is_connected());
    assert!(client.pending_tasks_all_finished());
    assert_eq!(state.send_txs().await.len(), 1);
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_scheduled_cancel_rearms_after_reconnect() {
    let (addr, state) = start_server().await;
    let mut config = build_config(addr);
    config.scheduled_cancel_timeout_secs = Some(420);
    let (mut client, _, _) = build_client_with(config);
    client.connect().await.unwrap();
    client.connect().await.unwrap();

    state.next_nonce.store(777, Ordering::Release);
    let subscriptions = state.subscribes().await.len();
    state.close_after_next_frame.store(true, Ordering::Release);
    client.cancel_all_orders_account().await.unwrap();
    await_subscribe_count(&state, subscriptions + 5).await;
    wait_until_async(
        || async { state.send_txs().await.len() == 3 },
        Duration::from_secs(10),
    )
    .await;
    let frames = state.send_txs().await;
    assert_eq!(send_tx_info(&frames[1])["Nonce"], TEST_NEXT_NONCE + 1);
    assert_eq!(send_tx_info(&frames[2])["Nonce"], 777);
    assert!(
        send_tx_info(&frames[2])["Time"].as_i64().unwrap()
            >= send_tx_info(&frames[0])["Time"].as_i64().unwrap()
    );
    client.disconnect().await.unwrap();
    assert_eq!(state.send_txs().await, frames);
    assert!(client.pending_tasks_all_finished());
    assert_eq!(state.rest_send_txs().await, Vec::<Value>::new());
    assert_eq!(
        frames
            .iter()
            .map(|frame| send_tx_info(frame)["TimeInForce"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        vec![1, 0, 1]
    );
}

#[rstest]
#[case::stop(true)]
#[case::reset(false)]
#[tokio::test(flavor = "multi_thread")]
async fn test_scheduled_cancel_shutdown_retains_deadline_and_restarts_once(#[case] stop: bool) {
    let (addr, state) = start_server().await;
    let mut config = build_config(addr);
    config.scheduled_cancel_timeout_secs = Some(420);
    let (mut client, _, _) = build_client_with(config);
    client.connect().await.unwrap();

    if stop {
        client.stop().unwrap();
    } else {
        client.reset().unwrap();
    }

    client.connect().await.unwrap();
    wait_until_async(
        || async { state.send_txs().await.len() == 3 },
        Duration::from_secs(45),
    )
    .await;
    client.disconnect().await.unwrap();
    assert!(client.pending_tasks_all_finished());
    let frames = state.send_txs().await;
    assert_eq!(frames.len(), 3);
    assert!(
        frames
            .iter()
            .all(|frame| send_tx_info(frame)["TimeInForce"] == 1)
    );
}

#[tokio::test]
async fn test_exec_disabled_discovery_and_robinhood_make_no_binary_endpoint_requests() {
    let (addr, state) = start_server().await;

    // Default disabled config makes no /events requests.
    let (mut client, _rx, _cache) = build_client_with(build_config(addr));
    client.connect().await.unwrap();
    client.disconnect().await.unwrap();

    // Robinhood Chain rejects opt-in binary options at construction.
    let mut rh_opt_in = build_config(addr);
    rh_opt_in.deployment = LighterDeployment::Robinhood;
    rh_opt_in.account_id = AccountId::from("LIGHTER_ROBINHOOD-001");
    rh_opt_in.binary_options = Some(LighterBinaryOptionsConfig::default());
    let cache = Rc::new(RefCell::new(Cache::default()));

    let core = ExecutionClientCore::new(
        trader_id(),
        ClientId::new("LIGHTER_ROBINHOOD"),
        Venue::from("LIGHTER_ROBINHOOD"),
        OmsType::Netting,
        rh_opt_in.account_id,
        AccountType::Margin,
        None,
        cache,
    );

    let err = LighterExecutionClient::new(core, rh_opt_in).unwrap_err();
    assert!(err.to_string().contains("Lighter Core deployment"));

    assert_eq!(state.events_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_exec_discovers_binary_options_and_recovers_settled_instruments_for_account_history() {
    let (addr, state) = start_server().await;
    let events_fixture = load_json("http_binary_option_events.json");
    let trades_fixture = load_json("http_binary_option_trades.json");

    // Bootstrap active event (Up/Down market 17815).
    let now_ms = get_atomic_clock_realtime().get_time_ms() as i64;
    let mut active_event = events_fixture["events"][1].clone();
    active_event["end_at"] = json!(now_ms + 3_600_000);
    active_event["order_books"][0]["status"] = json!("active");
    active_event["order_books"][0]["end_timestamp"] = json!(now_ms + 3_600_000);

    // Settled multi-book event containing market 4331 (recovered via bo_positions at startup)
    // and market 4332 (recovered during fill history sweep).
    let settled_event = events_fixture["events"][0].clone();

    {
        let mut queue = state.events_responses.lock().await;
        // 1. Bootstrap discovery (active=true)
        queue.push_back(json!({"code": 200, "next_cursor": 0, "events": [active_event]}));
        // 2. Startup recovery for bo_positions market 4331
        queue.push_back(json!({"code": 200, "next_cursor": 92, "events": [settled_event.clone()]}));
        // 3. Fill-history recovery for expired binary option trade on market 4332
        queue.push_back(json!({"code": 200, "next_cursor": 92, "events": [settled_event]}));
    }

    *state.account_bo_positions.lock().await = Some(json!([
        {
            "market_id": 4331,
            "sign": 1,
            "size": "10.000",
            "entry_quote": "4.500000",
            "avg_entry_price": "0.450"
        }
    ]));

    // No trades queued during connect so 4332 tests post-connect on-demand fill recovery.
    *state.trades_response.lock().await = Some(json!({
        "code": 200,
        "next_cursor": "",
        "trades": [],
    }));
    *state.account_orders_response.lock().await = Some(json!({
        "code": 200,
        "next_cursor": "",
        "orders": [],
    }));

    let mut config = build_config(addr);
    config.binary_options = Some(LighterBinaryOptionsConfig::default());
    let (mut client, _rx, mut data_rx, _cache) = build_client_with_data_rx(config);
    client.connect().await.unwrap();
    let published = drain_published_instruments(&mut data_rx);

    // Active market discovered during bootstrap matches data-client identity and provides bulk position coverage.
    let active_id = InstrumentId::from("ETH-UPDOWN-15M-1797489900-17815-BO.LIGHTER");
    assert!(published.contains_key(&active_id));
    assert!(client.provides_bulk_position_coverage(active_id));
    assert!(client.provides_bulk_position_coverage(InstrumentId::from("ETH-PERP.LIGHTER")));

    // Settled market referenced by account bo_positions recovered at startup without polluting active_markets
    // and opts out of bulk position coverage during/after settlement payout.
    let pos_id = InstrumentId::from("EXAMPLE-A-4331-BO.LIGHTER");
    assert!(published.contains_key(&pos_id));
    assert!(!client.provides_bulk_position_coverage(pos_id));

    state.active_orders_queries.lock().await.clear();
    let open_reports = client
        .generate_order_status_reports(&GenerateOrderStatusReports::new(
            UUID4::new(),
            UnixNanos::from(5),
            true,
            None,
            None,
            None,
            None,
            None,
            None,
        ))
        .await
        .unwrap();
    assert!(open_reports.is_empty());
    let queried_markets: Vec<String> = state
        .active_orders_queries
        .lock()
        .await
        .iter()
        .filter_map(|q| q.get("market_id").cloned())
        .collect();
    assert!(
        !queried_markets.iter().any(|m| m == "4331"),
        "settled market 4331 must not be included in unscoped open-order fan-out: {queried_markets:?}",
    );

    // Fill history arriving after connect references settled market 4332 -> recovered on demand.
    let trade_id = InstrumentId::from("EXAMPLE-B-4332-BO.LIGHTER");
    assert!(!published.contains_key(&trade_id));

    let now_ms = get_atomic_clock_realtime().get_time_ms() as i64;
    let mut bo_trade = trades_fixture["trades"][0].clone();
    bo_trade["market_id"] = json!(4332);
    bo_trade["market_symbol"] = json!("EXAMPLE-B");
    bo_trade["market_kind"] = json!("bo");
    bo_trade["size"] = json!("5.000");
    bo_trade["price"] = json!("0.425");
    bo_trade["bid_account_id"] = json!(TEST_ACCOUNT_INDEX as i64);
    bo_trade["ask_account_id"] = json!(999_999);
    bo_trade["timestamp"] = json!(now_ms - 60_000);
    *state.trades_response.lock().await = Some(json!({
        "code": 200,
        "next_cursor": "",
        "trades": [bo_trade],
    }));

    let fill_cmd = GenerateFillReports::new(
        UUID4::new(),
        UnixNanos::from(10),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    );

    let fills = generate_fill_reports(&client, fill_cmd, true)
        .await
        .unwrap();

    let recovered = drain_published_instruments(&mut data_rx);
    assert!(recovered.contains_key(&trade_id));
    assert_eq!(fills.len(), 1);
    assert_eq!(fills[0].instrument_id, trade_id);
    assert_eq!(fills[0].last_px, Price::from("0.425"));
    assert_eq!(fills[0].last_qty, Quantity::from("5.000"));

    let queries = state.events_queries.lock().await;
    assert_eq!(queries.len(), 3);
    assert_eq!(queries[0].get("active").map(String::as_str), Some("true"));
    assert_eq!(
        queries[1].get("market_ids").map(String::as_str),
        Some("4331")
    );
    assert_eq!(queries[1].get("active"), None);
    assert_eq!(
        queries[2].get("market_ids").map(String::as_str),
        Some("4332")
    );
    assert_eq!(queries[2].get("active"), None);

    client.disconnect().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_exec_recovers_expired_binary_option_for_scoped_order_and_settlement_reports() {
    let (addr, state) = start_server().await;
    let events_fixture = load_json("http_binary_option_events.json");
    let trades_fixture = load_json("http_binary_option_trades.json");
    let settled_event = events_fixture["events"][0].clone();

    {
        let mut queue = state.events_responses.lock().await;
        // 1. Bootstrap discovery returns no active binary options
        queue.push_back(json!({"code": 200, "next_cursor": 0, "events": []}));
        // 2. Scoped mismatch probe (WRONG-4331-BO) returns settled_event, must NOT pollute registry
        queue.push_back(json!({"code": 200, "next_cursor": 92, "events": [settled_event.clone()]}));
        // 3. Single-order report recovery for expired market 4331
        queue.push_back(json!({"code": 200, "next_cursor": 92, "events": [settled_event.clone()]}));
        // 4. Unscoped settlement-trade fill recovery for expired market 4332
        queue.push_back(json!({"code": 200, "next_cursor": 92, "events": [settled_event]}));
    }

    *state.active_orders_response.lock().await = Some(json!({
        "code": 200,
        "orders": [],
    }));
    *state.account_orders_response.lock().await = Some(json!({
        "code": 200,
        "next_cursor": "",
        "orders": [],
    }));
    *state.trades_response.lock().await = Some(json!({
        "code": 200,
        "next_cursor": "",
        "trades": [],
    }));

    let mut config = build_config(addr);
    config.binary_options = Some(LighterBinaryOptionsConfig::default());
    let (mut client, _rx, mut data_rx, _cache) = build_client_with_data_rx(config);
    client.connect().await.unwrap();
    drain_published_instruments(&mut data_rx);

    // Mismatched symbol ID fails without publishing an instrument
    let wrong_bo_id = InstrumentId::from("WRONG-4331-BO.LIGHTER");

    let wrong_cmd = GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::from(10),
        true,
        Some(wrong_bo_id),
        None,
        None,
        None,
        None,
        None,
    );

    assert!(
        generate_order_status_reports(&client, &wrong_cmd, true)
            .await
            .is_err()
    );
    assert!(drain_published_instruments(&mut data_rx).is_empty());

    // Single-order status report recovers expired binary option 4331 before OrderReportLookup.
    let order_bo_id = InstrumentId::from("EXAMPLE-A-4331-BO.LIGHTER");

    let single_order_cmd = GenerateOrderStatusReport::new(
        UUID4::new(),
        UnixNanos::from(10),
        Some(order_bo_id),
        None,
        Some(VenueOrderId::from("123456")),
        None,
        None,
        None,
    );

    let single_report = client
        .generate_order_status_report(&single_order_cmd)
        .await
        .unwrap();
    assert!(single_report.is_none());
    assert!(drain_published_instruments(&mut data_rx).contains_key(&order_bo_id));

    // Captured market-settlement row (ask_id=0, bid_id=0) recovers market 4332 without emitting a bogus fill.
    let mut settlement_trade = trades_fixture["trades"][1].clone();
    settlement_trade["market_id"] = json!(4332);
    settlement_trade["market_symbol"] = json!("EXAMPLE-B");
    settlement_trade["ask_account_id"] = json!(TEST_ACCOUNT_INDEX as i64);
    *state.trades_response.lock().await = Some(json!({
        "code": 200,
        "next_cursor": "",
        "trades": [settlement_trade],
    }));

    // Out-of-window query must skip recovery and make no /events request.
    let out_of_window_cmd = GenerateFillReports::new(
        UUID4::new(),
        UnixNanos::from(10),
        None,
        None,
        Some(UnixNanos::from(1_800_000_000_000_000_000_u64)),
        None,
        None,
        None,
        None,
    );

    let empty_fills = generate_fill_reports(&client, out_of_window_cmd, true)
        .await
        .unwrap();
    assert!(empty_fills.is_empty());
    assert!(drain_published_instruments(&mut data_rx).is_empty());

    // In-window query recovers settled market 4332 and excludes the zero-order-id settlement row from fills.
    let settlement_bo_id = InstrumentId::from("EXAMPLE-B-4332-BO.LIGHTER");

    let fill_cmd = GenerateFillReports::new(
        UUID4::new(),
        UnixNanos::from(10),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    );

    let fills = generate_fill_reports(&client, fill_cmd, true)
        .await
        .unwrap();
    assert!(drain_published_instruments(&mut data_rx).contains_key(&settlement_bo_id));
    assert!(fills.is_empty());

    // Non-binary-option market-settlement rows remain preserved for perpetuals.
    let mut perp_settlement = http_trade_fixture(910_099, 79);
    perp_settlement["type"] = json!("market-settlement");
    *state.trades_response.lock().await = Some(json!({
        "code": 200,
        "next_cursor": "",
        "trades": [perp_settlement],
    }));

    let perp_fill_cmd = GenerateFillReports::new(
        UUID4::new(),
        UnixNanos::from(10),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    );

    let perp_fills = generate_fill_reports(&client, perp_fill_cmd, true)
        .await
        .unwrap();
    assert_eq!(perp_fills.len(), 1);
    assert_eq!(perp_fills[0].instrument_id, eth_perp_id());

    let queries = state.events_queries.lock().await;
    assert_eq!(queries.len(), 4);
    assert_eq!(
        queries[2].get("market_ids").map(String::as_str),
        Some("4331")
    );
    assert_eq!(queries[2].get("active"), None);
    assert_eq!(
        queries[3].get("market_ids").map(String::as_str),
        Some("4332")
    );
    assert_eq!(queries[3].get("active"), None);

    client.disconnect().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_exec_binary_option_startup_mass_status_position_rejection_and_recovery_resilience() {
    let (addr, state) = start_server().await;
    let events_fixture = load_json("http_binary_option_events.json");
    let trades_fixture = load_json("http_binary_option_trades.json");
    let settled_event = events_fixture["events"][0].clone();

    {
        let mut queue = state.events_responses.lock().await;
        // 1. Bootstrap discovery returns no active binary options.
        queue.push_back(json!({"code": 200, "next_cursor": 0, "events": []}));
        // 2. Held bo_positions lookup fails with an error code; history probe must still run.
        queue.push_back(json!({"code": 500, "message": "temporary events lookup error"}));
        // 3. History trade probe recovers settled market 4332.
        queue.push_back(json!({"code": 200, "next_cursor": 92, "events": [settled_event]}));
    }

    *state.account_bo_positions.lock().await = Some(json!([
        {
            "market_id": 4331,
            "sign": 1,
            "size": "10.000",
            "entry_quote": "4.500000",
            "avg_entry_price": "0.450"
        }
    ]));

    let now_ms = get_atomic_clock_realtime().get_time_ms() as i64;
    let mut bo_trade = trades_fixture["trades"][0].clone();
    bo_trade["market_id"] = json!(4332);
    bo_trade["market_symbol"] = json!("EXAMPLE-B");
    bo_trade["market_kind"] = json!("bo");
    bo_trade["size"] = json!("5.000");
    bo_trade["price"] = json!("0.425");
    bo_trade["bid_account_id"] = json!(TEST_ACCOUNT_INDEX as i64);
    bo_trade["ask_account_id"] = json!(999_999);
    bo_trade["timestamp"] = json!(now_ms - 60_000);
    *state.trades_response.lock().await = Some(json!({
        "code": 200,
        "next_cursor": "",
        "trades": [bo_trade],
    }));
    *state.account_orders_response.lock().await = Some(json!({
        "code": 200,
        "next_cursor": "",
        "orders": [],
    }));
    *state.active_orders_response.lock().await = Some(json!({
        "code": 200,
        "orders": [],
    }));

    let mut config = build_config(addr);
    config.binary_options = Some(LighterBinaryOptionsConfig::default());
    let (mut client, _rx, mut data_rx, _cache) = build_client_with_data_rx(config);
    client.connect().await.unwrap();
    let published = drain_published_instruments(&mut data_rx);

    // Despite the held-market lookup failure on 4331, the trade history probe still recovered 4332.
    let failed_id = InstrumentId::from("EXAMPLE-A-4331-BO.LIGHTER");
    let recovered_id = InstrumentId::from("EXAMPLE-B-4332-BO.LIGHTER");
    assert!(!published.contains_key(&failed_id));
    assert!(published.contains_key(&recovered_id));

    // Scoped binary option position queries fail while bo_positions was absent from the snapshot.
    let pos_cmd = GeneratePositionStatusReports::new(
        UUID4::new(),
        UnixNanos::from(10),
        Some(recovered_id),
        None,
        None,
        None,
        None,
        None,
    );

    let direct_err = client
        .generate_position_status_reports(&pos_cmd)
        .await
        .expect_err("binary option position report must fail when bo_positions is missing");
    assert!(
        direct_err
            .to_string()
            .contains("position snapshot does not cover the requested instrument scope"),
    );

    let task = client
        .generate_position_status_reports_task(&pos_cmd)
        .expect("position report task should be returned");
    let task_err = run_report_collection(task)
        .await
        .expect_err("binary option position report task must fail when bo_positions is missing");
    assert!(
        task_err
            .to_string()
            .contains("position snapshot does not cover the requested instrument scope"),
    );

    // An authoritative empty bo_positions snapshot establishes binary option coverage.
    state.push_frame(&json!({
        "type": "subscribed/account_all_positions",
        "channel": format!("account_all_positions:{TEST_ACCOUNT_INDEX}"),
        "positions": {},
        "bo_positions": {},
        "shares": [],
    }));
    await_bo_position_coverage(&client, Some(recovered_id), true).await;

    let direct_empty = client
        .generate_position_status_reports(&pos_cmd)
        .await
        .expect("authoritative empty bo_positions snapshot must satisfy scoped query");
    assert!(direct_empty.is_empty());

    let task = client
        .generate_position_status_reports_task(&pos_cmd)
        .expect("position report task should be returned");
    let task_empty = run_report_collection(task)
        .await
        .expect("authoritative empty bo_positions snapshot must satisfy task query");
    assert!(task_empty.is_empty());

    // Startup mass status withholds fills for settled market 4332, with or without a lookback, so
    // settlement can replay them with the payout.
    for lookback_mins in [Some(60), None] {
        let mass_status = client
            .generate_mass_status(lookback_mins)
            .await
            .unwrap()
            .expect("mass status should succeed");
        assert!(mass_status.order_reports().is_empty());
        assert!(mass_status.fill_reports().is_empty());
        assert!(mass_status.position_reports().is_empty());
    }

    client.disconnect().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_exec_binary_option_multipage_connect_recovery_and_zero_startup_order_fanout() {
    let (addr, state) = start_server().await;
    let events_fixture = load_json("http_binary_option_events.json");
    let trades_fixture = load_json("http_binary_option_trades.json");
    let settled_event = events_fixture["events"][0].clone();

    {
        let mut queue = state.events_responses.lock().await;
        // 1. Bootstrap discovery returns no active binary options.
        queue.push_back(json!({"code": 200, "next_cursor": 0, "events": []}));
        // 2. Connect recovery resolves market 4331 (page 1) and 4332 (page 2 of inactive orders).
        queue.push_back(json!({"code": 200, "next_cursor": 92, "events": [settled_event]}));
        // 3. Startup mass-status fill sweep encounters unrecoverable binary option market 4399.
        queue.push_back(json!({"code": 200, "next_cursor": 0, "events": []}));
    }

    // Two pages of binary-option inactive orders during connect; market 4332 is exclusively on page 2.
    let mut bo_order_page1 = http_order_fixture("8001", "1", "canceled", "0.000");
    bo_order_page1["market_index"] = json!(4331);
    let mut bo_order_page2 = http_order_fixture("8002", "2", "canceled", "0.000");
    bo_order_page2["market_index"] = json!(4332);

    {
        let mut queue = state.inactive_orders_responses.lock().await;
        queue.push_back(http_orders_payload(&[bo_order_page1], Some("bo-page-2")));
        queue.push_back(http_orders_payload(&[bo_order_page2], None));
    }

    // Keep connect-time trades empty so market 4332 is proven exclusively via inactive-order page 2.
    *state.trades_response.lock().await = Some(json!({
        "code": 200,
        "next_cursor": "",
        "trades": [],
    }));
    *state.active_orders_response.lock().await = Some(json!({
        "code": 200,
        "orders": [],
    }));
    let now_ms = get_atomic_clock_realtime().get_time_ms() as i64;
    let recent_ms = now_ms - 60_000;
    let mut perp_order = http_order_fixture("7001", "71", "filled", "0.0050");
    perp_order["timestamp"] = json!(recent_ms);
    perp_order["created_at"] = json!(recent_ms);
    perp_order["updated_at"] = json!(recent_ms);
    *state.inactive_orders_response.lock().await = Some(http_orders_payload(&[perp_order], None));

    let mut config = build_config(addr);
    config.binary_options = Some(LighterBinaryOptionsConfig::default());
    let (mut client, _rx, mut data_rx, _cache) = build_client_with_data_rx(config);
    client.connect().await.unwrap();
    let published = drain_published_instruments(&mut data_rx);

    // Multi-page inactive order probe during connect recovered both page-1 (4331) and page-2 (4332).
    assert!(published.contains_key(&InstrumentId::from("EXAMPLE-A-4331-BO.LIGHTER")));
    assert!(published.contains_key(&InstrumentId::from("EXAMPLE-B-4332-BO.LIGHTER")));

    // Mixed account trades for startup mass status: perpetual (0), recovered BO (4332), and
    // unrecoverable BO (4399) whose /events lookup returns empty.
    let mut bo_trade = trades_fixture["trades"][0].clone();
    bo_trade["trade_id"] = json!(910_002);
    bo_trade["market_id"] = json!(4332);
    bo_trade["market_symbol"] = json!("EXAMPLE-B");
    bo_trade["market_kind"] = json!("bo");
    bo_trade["size"] = json!("5.000");
    bo_trade["price"] = json!("0.425");
    bo_trade["bid_account_id"] = json!(TEST_ACCOUNT_INDEX as i64);
    bo_trade["ask_account_id"] = json!(999_999);
    bo_trade["timestamp"] = json!(recent_ms);

    let mut unrecoverable_bo_trade = bo_trade.clone();
    unrecoverable_bo_trade["trade_id"] = json!(910_003);
    unrecoverable_bo_trade["market_id"] = json!(4399);
    unrecoverable_bo_trade["market_symbol"] = json!("MISSING-BO");

    let mut perp_trade = http_trade_fixture(910_001, 71);
    perp_trade["bid_id"] = json!(7001);
    perp_trade["bid_id_str"] = json!("7001");
    perp_trade["size"] = json!("0.0050");
    perp_trade["price"] = json!("2361.31");
    perp_trade["timestamp"] = json!(recent_ms);

    *state.trades_response.lock().await = Some(json!({
        "code": 200,
        "next_cursor": "",
        "trades": [perp_trade, bo_trade, unrecoverable_bo_trade],
    }));

    // Provide authoritative empty bo_positions snapshot so mixed perp + BO mass status can complete.
    let bo_id = InstrumentId::from("EXAMPLE-B-4332-BO.LIGHTER");
    state.push_frame(&json!({
        "type": "subscribed/account_all_positions",
        "channel": format!("account_all_positions:{TEST_ACCOUNT_INDEX}"),
        "positions": {},
        "bo_positions": {},
        "shares": [],
    }));
    await_bo_position_coverage(&client, Some(bo_id), true).await;

    // Reset REST order call counters before startup mass status.
    state.active_orders_calls.store(0, Ordering::SeqCst);
    state.inactive_orders_calls.store(0, Ordering::SeqCst);

    // Bounded startup mass status retains perpetual (0) fills and withholds recovered settled BO
    // (4332) fills for settlement, while unrecoverable BO 4399 marks coverage incomplete without
    // aborting the sweep.
    let mass_bounded = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .expect("bounded mass status should succeed");

    let perp_id = eth_perp_id();
    assert!(!mass_bounded.reports_complete());
    assert!(
        mass_bounded
            .order_reports()
            .values()
            .any(|report| report.instrument_id == perp_id),
    );
    let bounded_fill_instruments: AHashSet<InstrumentId> = mass_bounded
        .fill_reports()
        .values()
        .flatten()
        .map(|report| report.instrument_id)
        .collect();
    assert_eq!(bounded_fill_instruments, AHashSet::from([perp_id]));

    // Unbounded startup mass status withholds the same settled BO fills.
    state.events_responses.lock().await.push_back(json!({
        "code": 200,
        "next_cursor": 0,
        "events": [],
    }));
    let mass_unbounded = client
        .generate_mass_status(None)
        .await
        .unwrap()
        .expect("unbounded mass status should succeed");
    let unbounded_fill_instruments: AHashSet<InstrumentId> = mass_unbounded
        .fill_reports()
        .values()
        .flatten()
        .map(|report| report.instrument_id)
        .collect();
    assert_eq!(unbounded_fill_instruments, AHashSet::from([perp_id]));

    // Unscoped inactive-order seeding skips unrecoverable BO 4399 without making doomed active/inactive
    // calls for 4399 while preserving perp (0) order reports and marking completeness false.
    let mut fresh_config = build_config(addr);
    fresh_config.binary_options = Some(LighterBinaryOptionsConfig::default());
    let (mut fresh_client, _fresh_rx, _fresh_cache) = build_client_with(fresh_config);
    let mut unregistered_bo_order = http_order_fixture("8099", "99", "canceled", "0.000");
    unregistered_bo_order["market_index"] = json!(4399);
    unregistered_bo_order["market_kind"] = json!("bo");
    *state.inactive_orders_unscoped_response.lock().await = Some(http_orders_payload(
        &[
            unregistered_bo_order,
            http_order_fixture("7001", "71", "filled", "0.0050"),
        ],
        None,
    ));
    *state.trades_response.lock().await = Some(json!({
        "code": 200,
        "next_cursor": "",
        "trades": [],
    }));

    {
        let mut queue = state.events_responses.lock().await;
        queue.push_back(json!({"code": 200, "next_cursor": 0, "events": []}));
        queue.push_back(json!({"code": 200, "next_cursor": 0, "events": []}));
    }

    fresh_client.connect().await.unwrap();
    state.push_frame(&json!({
        "type": "subscribed/account_all_positions",
        "channel": format!("account_all_positions:{TEST_ACCOUNT_INDEX}"),
        "positions": {},
        "bo_positions": {},
        "shares": [],
    }));
    await_bo_position_coverage(&fresh_client, None, true).await;
    state.active_orders_calls.store(0, Ordering::SeqCst);
    state.inactive_orders_calls.store(0, Ordering::SeqCst);

    let seeded_mass = fresh_client
        .generate_mass_status(None)
        .await
        .unwrap()
        .expect("seeded mass status should succeed");
    assert!(!seeded_mass.reports_complete());
    assert_eq!(seeded_mass.order_reports().len(), 1);
    assert_eq!(state.active_orders_calls.load(Ordering::SeqCst), 1);
    assert_eq!(state.inactive_orders_calls.load(Ordering::SeqCst), 2);

    fresh_client.disconnect().await.unwrap();
    client.disconnect().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_exec_binary_option_order_lifecycle_fills_amendments_cancels_and_bo_market_stats() {
    let (addr, state) = start_server().await;
    let events_fixture = load_json("http_binary_option_events.json");
    let now_ms = get_atomic_clock_realtime().get_time_ms() as i64;

    let mut active_event = events_fixture["events"][1].clone();
    active_event["metadata"]["DelayMsOptions"] = json!({"normal": 140, "news": 1500});
    active_event["metadata"]["ActiveDelay"] = json!("news");
    active_event["order_books"][0]["status"] = json!("active");
    active_event["order_books"][0]["is_frozen"] = json!(false);
    active_event["order_books"][0]["start_timestamp"] = json!(now_ms - 60_000);
    active_event["order_books"][0]["end_timestamp"] = json!(now_ms + 600_000);
    active_event["order_books"][0]["min_base_amount"] = json!("5.0000");
    active_event["order_books"][0]["min_quote_amount"] = json!("1.000000");
    active_event["order_books"][0]["order_quote_limit"] = json!("100.000000");
    active_event["order_books"][0]["stats"]["status"] = json!("active");

    {
        let mut queue = state.events_responses.lock().await;
        queue.push_back(json!({
            "code": 200,
            "next_cursor": 0,
            "events": [active_event],
        }));
    }

    *state.trades_response.lock().await = Some(json!({
        "code": 200,
        "next_cursor": "",
        "trades": [],
    }));
    *state.inactive_orders_response.lock().await = Some(json!({
        "code": 200,
        "next_cursor": "",
        "orders": [],
    }));

    let mut config = build_config(addr);
    config.binary_options = Some(LighterBinaryOptionsConfig::default());
    let (mut client, mut rx, mut data_rx, cache) = build_client_with_data_rx(config);
    client.connect().await.unwrap();
    push_usdc_balance(&state, &mut rx, "1000.000000").await;

    // Verify bo_market_stats/all was subscribed on the execution socket
    let subs = state.subscribes().await;
    assert!(
        subs.iter()
            .any(|s| s["channel"].as_str() == Some("bo_market_stats/all")),
        "expected bo_market_stats/all subscription, was {subs:?}",
    );

    let bo_id = InstrumentId::from("ETH-UPDOWN-15M-1797489900-17815-BO.LIGHTER");
    let bo_instrument = drain_published_instruments(&mut data_rx)
        .remove(&bo_id)
        .expect("binary option instrument published");
    cache.borrow_mut().add_instrument(bo_instrument).unwrap();

    // Pre-sign rejection (reduce_only) consumes 0 nonces and sends 0 WS frames
    let bad_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(bo_id)
        .client_order_id(ClientOrderId::from("BO-INT-BAD-RO"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from("10.0000"))
        .price(Price::from("0.55"))
        .reduce_only(true)
        .build();
    let bad_id = bad_order.client_order_id();
    let bad_init = bad_order.init_event().clone();
    cache_order(&cache, bad_order);
    client
        .submit_order(SubmitOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            bo_id,
            bad_id,
            bad_init,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::from_millis(now_ms as u64),
            None,
            None,
        ))
        .unwrap();
    assert!(matches!(
        next_order_event(&mut rx, Duration::from_secs(2)).await,
        Some(OrderEventAny::Denied(_)),
    ));
    assert!(state.send_txs().await.is_empty());

    // Buy Limit GTC: verify signed fields and initial nonce (proving 0 consumed on denial)
    let buy_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(bo_id)
        .client_order_id(ClientOrderId::from("BO-INT-BUY-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.0000"))
        .price(Price::from("0.51"))
        .time_in_force(TimeInForce::Gtc)
        .build();
    let buy_id = buy_order.client_order_id();
    let buy_init = buy_order.init_event().clone();
    cache_order(&cache, buy_order);
    *state.next_send_tx_ack.lock().await = Some(json!({
        "type": "jsonapi/sendtx",
        "code": 200,
        "predicted_execution_time_ms": now_ms + 1_500,
    }));
    client
        .submit_order(SubmitOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            bo_id,
            buy_id,
            buy_init,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::from_millis(now_ms as u64),
            None,
            None,
        ))
        .unwrap();
    assert!(matches!(
        next_order_event(&mut rx, Duration::from_secs(2)).await,
        Some(OrderEventAny::Submitted(_)),
    ));
    await_send_tx_count(&state, 1).await;
    let buy_info = send_tx_info(&state.send_txs().await[0]);
    assert_eq!(buy_info["MarketIndex"], 17_815);
    assert_eq!(buy_info["BaseAmount"], 100_000);
    assert_eq!(buy_info["Price"], 51);
    assert_eq!(buy_info["IsAsk"], 0);
    assert_eq!(buy_info["Type"], 0);
    assert_eq!(buy_info["TimeInForce"], 1);
    assert_eq!(buy_info["ReduceOnly"], 0);
    assert_eq!(buy_info["TriggerPrice"], 0);
    assert_eq!(buy_info["Nonce"], TEST_NEXT_NONCE);

    let buy_cloid_idx = buy_info["ClientOrderIndex"].as_i64().unwrap();
    let mut buy_open = http_order_fixture("91001", &buy_cloid_idx.to_string(), "open", "4.0000");
    buy_open["market_index"] = json!(17_815);
    buy_open["initial_base_amount"] = json!("10.0000");
    buy_open["remaining_base_amount"] = json!("6.0000");
    buy_open["price"] = json!("0.51");
    buy_open["base_size"] = json!(100_000);
    buy_open["base_price"] = json!(51);
    buy_open["nonce"] = json!(TEST_NEXT_NONCE);
    state.push_frame(&json!({
        "type": "update/account_all_orders",
        "channel": format!("account_all_orders:{TEST_ACCOUNT_INDEX}"),
        "orders": { "17815": [buy_open] },
    }));
    assert!(matches!(
        next_order_event(&mut rx, Duration::from_secs(2)).await,
        Some(OrderEventAny::Accepted(accepted)) if accepted.client_order_id == buy_id,
    ));

    let mut partial_trade = http_trade_fixture(920_001, buy_cloid_idx);
    partial_trade["market_id"] = json!(17_815);
    partial_trade["bid_id"] = json!(91_001);
    partial_trade["bid_id_str"] = json!("91001");
    partial_trade["size"] = json!("4.0000");
    partial_trade["price"] = json!("0.51");
    partial_trade["usd_amount"] = json!("2.040000");
    state.push_frame(&json!({
        "type": "update/account_all_trades",
        "channel": format!("account_all_trades:{TEST_ACCOUNT_INDEX}"),
        "trades": { "17815": [partial_trade] },
    }));

    match next_order_event(&mut rx, Duration::from_secs(2)).await {
        Some(OrderEventAny::Filled(fill)) => {
            assert_eq!(fill.client_order_id, buy_id);
            assert_eq!(fill.last_qty, Quantity::from("4.0000"));
            assert_eq!(fill.last_px, Price::from("0.51"));
        }
        other => panic!("expected OrderFilled, was {other:?}"),
    }

    // Sell Limit GTC (NO / reduce YES), amend price/qty, then transition via bo_market_stats
    // to waiting-for-settlement so modify is denied while cancel succeeds.
    let sell_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(bo_id)
        .client_order_id(ClientOrderId::from("BO-INT-SELL-1"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from("10.0000"))
        .price(Price::from("0.62"))
        .time_in_force(TimeInForce::Gtc)
        .build();
    let sell_id = sell_order.client_order_id();
    let sell_init = sell_order.init_event().clone();
    cache_order(&cache, sell_order);
    client
        .submit_order(SubmitOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            bo_id,
            sell_id,
            sell_init,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::from_millis(now_ms as u64),
            None,
            None,
        ))
        .unwrap();
    let sell_submitted = next_order_event(&mut rx, Duration::from_secs(2))
        .await
        .expect("expected OrderSubmitted");
    assert!(matches!(sell_submitted, OrderEventAny::Submitted(_)));
    cache.borrow_mut().update_order(&sell_submitted).unwrap();
    await_send_tx_count(&state, 2).await;
    let sell_info = send_tx_info(&state.send_txs().await[1]);
    assert_eq!(sell_info["IsAsk"], 1);
    assert_eq!(sell_info["Price"], 62);
    assert_eq!(sell_info["Nonce"], TEST_NEXT_NONCE + 1);

    let sell_cloid_idx = sell_info["ClientOrderIndex"].as_i64().unwrap();
    let sell_venue_id = VenueOrderId::from("91002");
    let mut sell_open = http_order_fixture("91002", &sell_cloid_idx.to_string(), "open", "0.0000");
    sell_open["market_index"] = json!(17_815);
    sell_open["initial_base_amount"] = json!("10.0000");
    sell_open["remaining_base_amount"] = json!("10.0000");
    sell_open["price"] = json!("0.62");
    sell_open["is_ask"] = json!(true);
    sell_open["side"] = json!("sell");
    sell_open["base_size"] = json!(100_000);
    sell_open["base_price"] = json!(62);
    sell_open["nonce"] = json!(TEST_NEXT_NONCE + 1);
    state.push_frame(&json!({
        "type": "update/account_all_orders",
        "channel": format!("account_all_orders:{TEST_ACCOUNT_INDEX}"),
        "orders": { "17815": [sell_open.clone()] },
    }));

    match next_order_event(&mut rx, Duration::from_secs(2)).await {
        Some(ref event @ OrderEventAny::Accepted(ref accepted))
            if accepted.client_order_id == sell_id =>
        {
            cache.borrow_mut().update_order(event).unwrap();
        }
        other => panic!("expected OrderAccepted, was {other:?}"),
    }

    // Amend Sell Limit from 0.62 -> 0.65 and 10 -> 12 shares
    client
        .modify_order(ModifyOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            bo_id,
            sell_id,
            Some(sell_venue_id),
            Some(Quantity::from("12.0000")),
            Some(Price::from("0.65")),
            None,
            UUID4::new(),
            UnixNanos::from_millis(now_ms as u64),
            None,
            None,
            None,
        ))
        .unwrap();
    await_send_tx_count(&state, 3).await;
    let modify_frame = state.send_txs().await[2].clone();
    let modify_info = send_tx_info(&modify_frame);
    let modify_hash = modify_frame["data"]["id"]
        .as_str()
        .and_then(|id| id.strip_prefix("tx:"))
        .expect("modify request id carries tx hash")
        .to_string();
    assert_eq!(modify_info["MarketIndex"], 17_815);
    assert_eq!(modify_info["Index"], 91_002);
    assert_eq!(modify_info["BaseAmount"], 120_000);
    assert_eq!(modify_info["Price"], 65);
    assert_eq!(modify_info["TriggerPrice"], 0);
    assert_eq!(modify_info["Nonce"], TEST_NEXT_NONCE + 2);

    state.push_frame(&json!({
        "type": "update/account_tx",
        "channel": format!("account_tx:{TEST_ACCOUNT_INDEX}"),
        "txs": [{
            "hash": modify_hash,
            "type": LighterTxType::ModifyOrder as u8,
            "info": modify_frame["data"]["tx_info"].to_string(),
            "event_info": "{}",
            "status": 2,
            "account_index": TEST_ACCOUNT_INDEX as i64,
            "api_key_index": TEST_API_KEY_INDEX,
            "nonce": TEST_NEXT_NONCE + 2,
        }],
    }));

    let mut sell_updated = sell_open.clone();
    sell_updated["initial_base_amount"] = json!("12.0000");
    sell_updated["remaining_base_amount"] = json!("12.0000");
    sell_updated["price"] = json!("0.65");
    sell_updated["base_size"] = json!(120_000);
    sell_updated["base_price"] = json!(65);
    sell_updated["updated_at"] = json!(now_ms + 500);
    state.push_frame(&json!({
        "type": "update/account_all_orders",
        "channel": format!("account_all_orders:{TEST_ACCOUNT_INDEX}"),
        "orders": { "17815": [sell_updated.clone()] },
    }));

    match next_order_event(&mut rx, Duration::from_secs(2)).await {
        Some(ref event @ OrderEventAny::Updated(ref updated)) => {
            assert_eq!(updated.client_order_id, sell_id);
            assert_eq!(updated.quantity, Quantity::from("12.0000"));
            assert_eq!(updated.price, Some(Price::from("0.65")));
            cache.borrow_mut().update_order(event).unwrap();
        }
        other => panic!("expected OrderUpdated, was {other:?}"),
    }

    // Push live bo_market_stats transitioning market 17815 to waiting-for-settlement
    state.push_frame(&json!({
        "type": "update/bo_market_stats",
        "channel": "bo_market_stats:all",
        "timestamp": now_ms + 1_000,
        "bo_market_stats": {
            "17815": {
                "symbol": "ETH-UPDOWN-15M-1797489900",
                "market_id": 17815,
                "mid_price": "0.60",
                "best_ask_price": "0.65",
                "best_bid_price": "0.55",
                "last_trade_price": "0.51",
                "daily_base_token_volume": 100,
                "daily_quote_token_volume": 50,
                "daily_price_low": 0.40,
                "daily_price_high": 0.70,
                "daily_price_change": 0.01,
                "lifetime_quote_token_volume": 50,
                "lifetime_base_token_volume": 100,
                "open_interest": "10.0000",
                "status": "waiting-for-settlement",
                "outcome": 0
            }
        }
    }));
    wait_until_async(
        || async { !client.provides_bulk_position_coverage(bo_id) },
        Duration::from_secs(2),
    )
    .await;

    // Modify is denied without sending a WS frame or consuming a nonce
    client
        .modify_order(ModifyOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            bo_id,
            sell_id,
            Some(sell_venue_id),
            Some(Quantity::from("11.0000")),
            Some(Price::from("0.66")),
            None,
            UUID4::new(),
            UnixNanos::from_millis((now_ms + 1_100) as u64),
            None,
            None,
            None,
        ))
        .unwrap();
    assert!(matches!(
        next_order_event(&mut rx, Duration::from_secs(2)).await,
        Some(OrderEventAny::ModifyDenied(denied))
            if denied.reason.as_str().contains("waiting for settlement"),
    ));
    assert_eq!(state.send_txs().await.len(), 3);

    // Cancel still succeeds during waiting-for-settlement and uses nonce TEST_NEXT_NONCE + 3
    client
        .cancel_order(CancelOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            bo_id,
            sell_id,
            Some(sell_venue_id),
            UUID4::new(),
            UnixNanos::from_millis((now_ms + 1_200) as u64),
            None,
            None,
            None,
        ))
        .unwrap();
    await_send_tx_count(&state, 4).await;
    let cancel_info = send_tx_info(&state.send_txs().await[3]);
    assert_eq!(cancel_info["MarketIndex"], 17_815);
    assert_eq!(cancel_info["Index"], 91_002);
    assert_eq!(cancel_info["Nonce"], TEST_NEXT_NONCE + 3);

    let mut sell_canceled = sell_updated;
    sell_canceled["status"] = json!("canceled");
    sell_canceled["updated_at"] = json!(now_ms + 1_300);
    state.push_frame(&json!({
        "type": "update/account_all_orders",
        "channel": format!("account_all_orders:{TEST_ACCOUNT_INDEX}"),
        "orders": { "17815": [sell_canceled] },
    }));
    assert!(matches!(
        next_order_event(&mut rx, Duration::from_secs(2)).await,
        Some(OrderEventAny::Canceled(canceled)) if canceled.client_order_id == sell_id,
    ));

    client.disconnect().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_exec_binary_option_reconnect_with_outstanding_delayed_taker_order() {
    let (addr, state) = start_server().await;
    let events_fixture = load_json("http_binary_option_events.json");
    let now_ms = get_atomic_clock_realtime().get_time_ms() as i64;

    let mut active_event = events_fixture["events"][1].clone();
    active_event["metadata"]["DelayMsOptions"] = json!({"slow": 2_000});
    active_event["metadata"]["ActiveDelay"] = json!("slow");
    active_event["order_books"][0]["status"] = json!("active");
    active_event["order_books"][0]["is_frozen"] = json!(false);
    active_event["order_books"][0]["start_timestamp"] = json!(now_ms - 60_000);
    active_event["order_books"][0]["end_timestamp"] = json!(now_ms + 600_000);
    active_event["order_books"][0]["stats"]["status"] = json!("active");

    {
        let mut queue = state.events_responses.lock().await;
        queue.push_back(json!({
            "code": 200,
            "next_cursor": 0,
            "events": [active_event],
        }));
    }

    *state.trades_response.lock().await = Some(json!({
        "code": 200,
        "next_cursor": "",
        "trades": [],
    }));
    *state.inactive_orders_response.lock().await = Some(json!({
        "code": 200,
        "next_cursor": "",
        "orders": [],
    }));

    let mut config = build_config(addr);
    config.binary_options = Some(LighterBinaryOptionsConfig::default());
    let (mut client, mut rx, mut data_rx, cache) = build_client_with_data_rx(config);
    client.connect().await.unwrap();
    push_usdc_balance(&state, &mut rx, "1000.000000").await;

    let bo_id = InstrumentId::from("ETH-UPDOWN-15M-1797489900-17815-BO.LIGHTER");
    let bo_instrument = drain_published_instruments(&mut data_rx)
        .remove(&bo_id)
        .expect("binary option instrument published");
    cache.borrow_mut().add_instrument(bo_instrument).unwrap();
    cache
        .borrow_mut()
        .add_quote(QuoteTick::new(
            bo_id,
            Price::from("0.97"),
            Price::from("0.99"),
            Quantity::from("100.0000"),
            Quantity::from("100.0000"),
            UnixNanos::from_millis(now_ms as u64),
            UnixNanos::from_millis(now_ms as u64),
        ))
        .unwrap();

    // Submit Market IOC buy near payout cap (0.99 -> clamped to 99 ticks) with a 2000ms taker delay
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(bo_id)
        .client_order_id(ClientOrderId::from("BO-RECONN-MKT-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.0000"))
        .time_in_force(TimeInForce::Ioc)
        .build();
    let cloid = order.client_order_id();
    let order_init = order.init_event().clone();
    cache_order(&cache, order);

    // Server acks with valid jsonapi/sendtx frame and predicted_execution_time_ms = now + 2000
    *state.next_send_tx_ack.lock().await = Some(json!({
        "type": "jsonapi/sendtx",
        "code": 200,
        "predicted_execution_time_ms": now_ms + 2_000,
    }));

    client
        .submit_order(SubmitOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            bo_id,
            cloid,
            order_init,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::from_millis(now_ms as u64),
            None,
            None,
        ))
        .unwrap();

    assert!(matches!(
        next_order_event(&mut rx, Duration::from_secs(2)).await,
        Some(OrderEventAny::Submitted(_)),
    ));
    await_send_tx_count(&state, 1).await;
    let first_info = send_tx_info(&state.send_txs().await[0]);
    assert_eq!(first_info["Price"], 99);
    assert_eq!(first_info["Type"], 1);
    assert_eq!(first_info["TimeInForce"], 0);
    assert_eq!(first_info["Nonce"], TEST_NEXT_NONCE);
    let cloid_idx = first_info["ClientOrderIndex"].as_i64().unwrap();

    // Push a follow-up WS balance frame and await its AccountState so the earlier
    // SendTxAck (which transferred nonce N into delayed hold) is guaranteed processed.
    push_usdc_balance(&state, &mut rx, "1000.000000").await;

    // Disconnect while venue nextNonce is still TEST_NEXT_NONCE (delayed tx not yet executed)
    let mut nonce_requests = state.next_nonce_requested.subscribe();
    let subs_before = state.subscribes().await.len();
    let conns_before = state.total_connections.load(Ordering::Acquire);
    state.force_close_sockets();

    // Wait for reconnect plus both the initial nextNonce refresh and a retry while venue nextNonce
    // is still TEST_NEXT_NONCE, proving the first refresh checked the delayed hold and stayed gated
    await_subscribe_count(&state, subs_before + 5).await;
    tokio::time::timeout(Duration::from_secs(5), nonce_requests.recv())
        .await
        .expect("expected initial reconnect nextNonce request")
        .expect("nextNonce broadcast open");
    tokio::time::timeout(Duration::from_secs(5), nonce_requests.recv())
        .await
        .expect("expected retry nextNonce request proving first refresh stayed gated")
        .expect("nextNonce broadcast open");
    assert!(state.total_connections.load(Ordering::Acquire) > conns_before);

    // Nonce recovery stays gated while delayed tx at TEST_NEXT_NONCE is unresolved
    let blocked_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(bo_id)
        .client_order_id(ClientOrderId::from("BO-RECONN-BLOCKED"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from("10.0000"))
        .price(Price::from("0.55"))
        .post_only(true)
        .build();
    let blocked_id = blocked_order.client_order_id();
    let blocked_init = blocked_order.init_event().clone();
    cache_order(&cache, blocked_order);
    client
        .submit_order(SubmitOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            bo_id,
            blocked_id,
            blocked_init,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::from_millis((now_ms + 500) as u64),
            None,
            None,
        ))
        .unwrap();
    assert!(matches!(
        next_order_event(&mut rx, Duration::from_secs(2)).await,
        Some(OrderEventAny::Denied(denied)) if denied.client_order_id == blocked_id,
    ));
    assert_eq!(state.send_txs().await.len(), 1);

    // Delayed fill arrives on the reconnected socket and venue advances nextNonce to N + 1
    state
        .next_nonce
        .store(TEST_NEXT_NONCE + 1, Ordering::SeqCst);
    let mut filled_order = http_order_fixture("91010", &cloid_idx.to_string(), "filled", "10.0000");
    filled_order["market_index"] = json!(17_815);
    filled_order["initial_base_amount"] = json!("10.0000");
    filled_order["remaining_base_amount"] = json!("0.0000");
    filled_order["price"] = json!("0.99");
    filled_order["type"] = json!("market");
    filled_order["time_in_force"] = json!("immediate-or-cancel");
    filled_order["base_size"] = json!(100_000);
    filled_order["base_price"] = json!(99);
    filled_order["nonce"] = json!(TEST_NEXT_NONCE);
    state.push_frame(&json!({
        "type": "update/account_all_orders",
        "channel": format!("account_all_orders:{TEST_ACCOUNT_INDEX}"),
        "orders": { "17815": [filled_order] },
    }));
    let mut trade = http_trade_fixture(920_010, cloid_idx);
    trade["market_id"] = json!(17_815);
    trade["bid_id"] = json!(91_010);
    trade["bid_id_str"] = json!("91010");
    trade["size"] = json!("10.0000");
    trade["price"] = json!("0.99");
    trade["usd_amount"] = json!("9.900000");
    state.push_frame(&json!({
        "type": "update/account_all_trades",
        "channel": format!("account_all_trades:{TEST_ACCOUNT_INDEX}"),
        "trades": { "17815": [trade] },
    }));

    let mut saw_accepted = false;
    let mut saw_filled = false;
    while !(saw_accepted && saw_filled) {
        match next_order_event(&mut rx, Duration::from_secs(2)).await {
            Some(OrderEventAny::Accepted(accepted)) if accepted.client_order_id == cloid => {
                saw_accepted = true;
            }
            Some(OrderEventAny::Filled(fill)) if fill.client_order_id == cloid => {
                assert_eq!(fill.last_qty, Quantity::from("10.0000"));
                assert_eq!(fill.last_px, Price::from("0.99"));
                saw_filled = true;
            }
            other => panic!("unexpected event during delayed reconnect recovery: {other:?}"),
        }
    }

    // Once the delayed order resolves and venue advances nextNonce, nonce readiness recovers
    push_usdc_balance(&state, &mut rx, "1000.000000").await;

    // Verify zero duplicate submission for the first order and next order takes nonce N + 1
    assert_eq!(state.send_txs().await.len(), 1);
    let follow_up = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(bo_id)
        .client_order_id(ClientOrderId::from("BO-RECONN-NEXT-2"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from("10.0000"))
        .price(Price::from("0.55"))
        .post_only(true)
        .build();
    cache_order(&cache, follow_up.clone());
    submit_until_nonce_ready(&client, &mut rx, &follow_up).await;
    await_send_tx_count(&state, 2).await;
    let second_info = send_tx_info(&state.send_txs().await[1]);
    assert_eq!(second_info["Nonce"], TEST_NEXT_NONCE + 1);
    assert_eq!(second_info["TimeInForce"], 2);

    client.disconnect().await.unwrap();
}

async fn push_usdc_balance(
    state: &TestServerState,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    amount: &str,
) {
    let ts_ms = 1_700_000_000_100_u64;
    state.push_frame(&json!({
        "type": "update/account_all_assets",
        "channel": format!("account_all_assets:{TEST_ACCOUNT_INDEX}"),
        "assets": {
            "3": {
                "symbol": "USDC",
                "asset_id": 3,
                "balance": "0.000000",
                "locked_balance": "0.000000",
                "margin_balance": amount,
                "margin_mode": "enabled",
                "multiplier": "1.000000000000000000"
            }
        },
        "timestamp": ts_ms,
    }));
    state.push_frame(&json!({
        "type": "update/user_stats",
        "channel": format!("user_stats:{TEST_ACCOUNT_INDEX}"),
        "stats": {
            "account_trading_mode": 0,
            "available_balance": amount,
            "buying_power": amount,
            "collateral": amount,
            "leverage": "0",
            "margin_usage": "0.00",
            "portfolio_value": amount
        },
        "timestamp": ts_ms,
    }));

    let expected = Money::from(format!("{amount} USDC"));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let event = next_event_matching(rx, remaining, |e| matches!(e, ExecutionEvent::Account(_)))
            .await
            .expect("expected AccountState update after pushing USDC balance");

        if let ExecutionEvent::Account(account_state) = event
            && account_state
                .balances
                .iter()
                .any(|b| b.currency == Currency::USDC() && b.free == expected)
        {
            return;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_exec_binary_option_collateral_reserves_positions_and_fee_accounting() {
    let (addr, state) = start_server().await;
    let events_fixture = load_json("http_binary_option_events.json");
    let now_ms = get_atomic_clock_realtime().get_time_ms() as i64;
    let start_ms = now_ms - 60_000;
    let end_ms = now_ms + 900_000;

    let mut active_event = events_fixture["events"][1].clone();
    let mut first_book = active_event["order_books"][0].clone();
    first_book["market_id"] = json!(17_815);
    first_book["symbol"] = json!("ETH-UPDOWN-15M-1797489900");
    first_book["status"] = json!("active");
    first_book["is_frozen"] = json!(false);
    first_book["start_timestamp"] = json!(start_ms);
    first_book["end_timestamp"] = json!(end_ms);
    first_book["min_base_amount"] = json!("5.0000");
    first_book["min_quote_amount"] = json!("1.000000");
    first_book["order_quote_limit"] = json!("1000.000000");
    first_book["stats"]["market_id"] = json!(17_815);
    first_book["stats"]["status"] = json!("active");

    let mut second_book = first_book.clone();
    second_book["market_id"] = json!(17_816);
    second_book["symbol"] = json!("BTC-UPDOWN-15M-1797489900");
    second_book["stats"]["market_id"] = json!(17_816);
    second_book["stats"]["symbol"] = json!("BTC-UPDOWN-15M-1797489900");

    active_event["order_books"] = json!([first_book, second_book]);
    active_event["metadata"]["DelayMsOptions"] = json!({"fast": 0});
    active_event["metadata"]["ActiveDelay"] = json!("fast");

    {
        let mut queue = state.events_responses.lock().await;
        queue.push_back(json!({
            "code": 200,
            "next_cursor": 0,
            "events": [active_event],
        }));
    }

    *state.trades_response.lock().await = Some(json!({
        "code": 200,
        "next_cursor": "",
        "trades": [],
    }));
    *state.inactive_orders_response.lock().await = Some(json!({
        "code": 200,
        "next_cursor": "",
        "orders": [],
    }));

    let mut config = build_config(addr);
    config.binary_options = Some(LighterBinaryOptionsConfig::default());
    let (mut client, mut rx, mut data_rx, cache) = build_client_with_data_rx(config);
    client.connect().await.unwrap();
    push_usdc_balance(&state, &mut rx, "65.000000").await;

    let mut published = drain_published_instruments(&mut data_rx);
    let bo_id_1 = InstrumentId::from("ETH-UPDOWN-15M-1797489900-17815-BO.LIGHTER");
    let bo_id_2 = InstrumentId::from("BTC-UPDOWN-15M-1797489900-17816-BO.LIGHTER");
    for id in [bo_id_1, bo_id_2] {
        let inst = published
            .remove(&id)
            .expect("binary option instrument published");
        cache.borrow_mut().add_instrument(inst).unwrap();
    }

    // 1. Opening Buy 100 @ 0.65 on market 17815 uses all 65 USDC
    let buy_1 = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(bo_id_1)
        .client_order_id(ClientOrderId::from("BO-COL-BUY-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("100.0000"))
        .price(Price::from("0.65"))
        .time_in_force(TimeInForce::Gtc)
        .build();
    let buy_1_id = buy_1.client_order_id();
    let buy_1_init = buy_1.init_event().clone();
    cache_order(&cache, buy_1);
    client
        .submit_order(SubmitOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            bo_id_1,
            buy_1_id,
            buy_1_init,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::from_millis(now_ms as u64),
            None,
            None,
        ))
        .unwrap();
    assert!(matches!(
        next_order_event(&mut rx, Duration::from_secs(2)).await,
        Some(OrderEventAny::Submitted(_)),
    ));
    await_send_tx_count(&state, 1).await;
    let buy_1_cloid_idx = send_tx_info(&state.send_txs().await[0])["ClientOrderIndex"]
        .as_i64()
        .unwrap();

    // 2. Competing Sell 100 @ 0.65 on the SAME market (35 <= 65) succeeds with 0 extra reserve
    let sell_1 = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(bo_id_1)
        .client_order_id(ClientOrderId::from("BO-COL-SELL-1"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from("100.0000"))
        .price(Price::from("0.65"))
        .time_in_force(TimeInForce::Gtc)
        .build();
    let sell_1_id = sell_1.client_order_id();
    let sell_1_init = sell_1.init_event().clone();
    cache_order(&cache, sell_1);
    client
        .submit_order(SubmitOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            bo_id_1,
            sell_1_id,
            sell_1_init,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::from_millis(now_ms as u64),
            None,
            None,
        ))
        .unwrap();
    assert!(matches!(
        next_order_event(&mut rx, Duration::from_secs(2)).await,
        Some(OrderEventAny::Submitted(_)),
    ));
    await_send_tx_count(&state, 2).await;

    // 3. Independent market 17816 Sell 10 @ 0.65 (3.5 USDC -> total 68.5 > 65) is denied before nonce
    let sell_2_denied = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(bo_id_2)
        .client_order_id(ClientOrderId::from("BO-COL-M2-DENY"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from("10.0000"))
        .price(Price::from("0.65"))
        .time_in_force(TimeInForce::Gtc)
        .build();
    let sell_2_denied_id = sell_2_denied.client_order_id();
    let sell_2_denied_init = sell_2_denied.init_event().clone();
    cache_order(&cache, sell_2_denied);
    client
        .submit_order(SubmitOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            bo_id_2,
            sell_2_denied_id,
            sell_2_denied_init,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::from_millis(now_ms as u64),
            None,
            None,
        ))
        .unwrap();
    let denied = next_order_event(&mut rx, Duration::from_secs(2)).await;
    assert!(
        matches!(&denied, Some(OrderEventAny::Denied(e)) if e.reason.as_str().contains("insufficient Lighter USDC collateral")),
        "expected insufficient collateral denial, was {denied:?}",
    );
    assert_eq!(state.send_txs().await.len(), 2);

    // 4. Venue confirms cancel of buy_1 -> market 17815 reserve drops from 65 to 35 -> market 17816 now admitted
    let mut buy_1_canceled =
        http_order_fixture("92001", &buy_1_cloid_idx.to_string(), "canceled", "0.0000");
    buy_1_canceled["market_index"] = json!(17_815);
    buy_1_canceled["market_kind"] = json!("bo");
    buy_1_canceled["is_ask"] = json!(false);
    buy_1_canceled["price"] = json!("0.65");
    buy_1_canceled["remaining_base_amount"] = json!("0.0000");
    state.push_frame(&json!({
        "type": "update/account_all_orders",
        "channel": format!("account_all_orders:{TEST_ACCOUNT_INDEX}"),
        "orders": { "17815": [buy_1_canceled] },
    }));

    loop {
        match next_order_event(&mut rx, Duration::from_secs(2)).await {
            Some(OrderEventAny::Canceled(_)) => break,
            Some(_) => {}
            None => panic!("timed out waiting for buy_1 Canceled event"),
        }
    }

    let sell_2_ok = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(bo_id_2)
        .client_order_id(ClientOrderId::from("BO-COL-M2-OK"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from("10.0000"))
        .price(Price::from("0.65"))
        .time_in_force(TimeInForce::Gtc)
        .build();
    let sell_2_ok_id = sell_2_ok.client_order_id();
    let sell_2_ok_init = sell_2_ok.init_event().clone();
    cache_order(&cache, sell_2_ok);
    client
        .submit_order(SubmitOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            bo_id_2,
            sell_2_ok_id,
            sell_2_ok_init,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::from_millis(now_ms as u64),
            None,
            None,
        ))
        .unwrap();
    assert!(matches!(
        next_order_event(&mut rx, Duration::from_secs(2)).await,
        Some(OrderEventAny::Submitted(_)),
    ));
    await_send_tx_count(&state, 3).await;
    let sell_2_cloid_idx = send_tx_info(&state.send_txs().await[2])["ClientOrderIndex"]
        .as_i64()
        .unwrap();

    // 5. Verify live binary option fills: effective taker rate + integrator fee, and maker rebate
    state.push_frame(&json!({
        "type": "update/account_all_trades",
        "channel": format!("account_all_trades:{TEST_ACCOUNT_INDEX}"),
        "trades": {
            "17816": [
                {
                    "trade_id": 990_001,
                    "trade_id_str": "990001",
                    "tx_hash": "0xabc1",
                    "type": "trade",
                    "market_id": 17_816,
                    "market_kind": "bo",
                    "size": "10.0000",
                    "price": "0.51",
                    "usd_amount": "5.100000",
                    "ask_id": 92002,
                    "ask_id_str": "92002",
                    "bid_id": 99999,
                    "bid_id_str": "99999",
                    "ask_client_id": sell_2_cloid_idx,
                    "ask_client_id_str": sell_2_cloid_idx.to_string(),
                    "bid_client_id": 1,
                    "bid_client_id_str": "1",
                    "ask_account_id": TEST_ACCOUNT_INDEX,
                    "bid_account_id": 888_888,
                    "is_maker_ask": false,
                    "block_height": 100,
                    "timestamp": now_ms,
                    "taker_fee": 4900,
                    "integrator_taker_fee": 2450,
                    "integrator_taker_fee_collector_index": 723_813,
                    "maker_fee": 0,
                    "transaction_time": now_ms * 1000
                },
                {
                    "trade_id": 990_002,
                    "trade_id_str": "990002",
                    "tx_hash": "0xabc2",
                    "type": "trade",
                    "market_id": 17_816,
                    "market_kind": "bo",
                    "size": "10.0000",
                    "price": "0.50",
                    "usd_amount": "5.000000",
                    "ask_id": 92002,
                    "ask_id_str": "92002",
                    "bid_id": 99998,
                    "bid_id_str": "99998",
                    "ask_client_id": sell_2_cloid_idx,
                    "ask_client_id_str": sell_2_cloid_idx.to_string(),
                    "bid_client_id": 2,
                    "bid_client_id_str": "2",
                    "ask_account_id": TEST_ACCOUNT_INDEX,
                    "bid_account_id": 888_888,
                    "is_maker_ask": true,
                    "block_height": 101,
                    "timestamp": now_ms + 10,
                    "taker_fee": 5000,
                    "maker_fee": -1200,
                    "transaction_time": (now_ms + 10) * 1000
                },
                {
                    "trade_id": 990_003,
                    "trade_id_str": "990003",
                    "tx_hash": "0xabc3",
                    "type": "market-settlement",
                    "market_id": 17_816,
                    "market_kind": "bo",
                    "size": "10.0000",
                    "price": "1.00",
                    "usd_amount": "0.000000",
                    "ask_id": 0,
                    "ask_id_str": "0",
                    "bid_id": 0,
                    "bid_id_str": "0",
                    "ask_client_id": 0,
                    "ask_client_id_str": "0",
                    "bid_client_id": 0,
                    "bid_client_id_str": "0",
                    "ask_account_id": TEST_ACCOUNT_INDEX,
                    "bid_account_id": 281_474_976_710_655_i64,
                    "is_maker_ask": false,
                    "block_height": 102,
                    "timestamp": now_ms + 20,
                    "transaction_time": (now_ms + 20) * 1000
                }
            ]
        }
    }));

    let mut commissions = Vec::new();
    while commissions.len() < 2 {
        match next_order_event(&mut rx, Duration::from_secs(2)).await {
            Some(OrderEventAny::Filled(fill)) => commissions.push(fill.commission),
            Some(OrderEventAny::Accepted(_)) => {}
            other => panic!("unexpected event waiting for BO fills: {other:?}"),
        }
    }

    assert_eq!(
        commissions,
        vec![
            Some(Money::from("0.03748500 USDC")),
            Some(Money::from("-0.00600000 USDC")),
        ]
    );

    // 6. Push held YES position via account_all_positions bo_positions and verify reversing offset
    let sell_1_cloid_idx = send_tx_info(&state.send_txs().await[1])["ClientOrderIndex"]
        .as_i64()
        .unwrap();
    let mut sell_1_canceled =
        http_order_fixture("92003", &sell_1_cloid_idx.to_string(), "canceled", "0.0000");
    sell_1_canceled["market_index"] = json!(17_815);
    sell_1_canceled["market_kind"] = json!("bo");
    sell_1_canceled["is_ask"] = json!(true);
    sell_1_canceled["price"] = json!("0.65");
    sell_1_canceled["remaining_base_amount"] = json!("0.0000");
    let mut sell_2_filled =
        http_order_fixture("92002", &sell_2_cloid_idx.to_string(), "filled", "10.0000");
    sell_2_filled["market_index"] = json!(17_816);
    sell_2_filled["market_kind"] = json!("bo");
    sell_2_filled["is_ask"] = json!(true);
    sell_2_filled["price"] = json!("0.65");
    sell_2_filled["remaining_base_amount"] = json!("0.0000");
    state.push_frame(&json!({
        "type": "update/account_all_orders",
        "channel": format!("account_all_orders:{TEST_ACCOUNT_INDEX}"),
        "orders": {
            "17815": [sell_1_canceled],
            "17816": [sell_2_filled],
        },
    }));
    state.push_frame(&json!({
        "type": "update/account_all_positions",
        "channel": format!("account_all_positions:{TEST_ACCOUNT_INDEX}"),
        "positions": {},
        "bo_positions": {
            "17815": {
                "market_id": 17_815,
                "sign": 1,
                "size": "100.0000",
                "entry_quote": "65.000000",
                "avg_entry_price": "0.65"
            }
        }
    }));
    push_usdc_balance(&state, &mut rx, "5.000000").await;

    // With 100 YES held and 5 USDC free, reversing Sell 300 @ 0.65 (105 - 100 = 5) is admitted
    let rev_ok = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(bo_id_1)
        .client_order_id(ClientOrderId::from("BO-COL-REV-OK"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from("300.0000"))
        .price(Price::from("0.65"))
        .time_in_force(TimeInForce::Gtc)
        .build();
    let rev_ok_id = rev_ok.client_order_id();
    let rev_ok_init = rev_ok.init_event().clone();
    cache_order(&cache, rev_ok);
    client
        .submit_order(SubmitOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            bo_id_1,
            rev_ok_id,
            rev_ok_init,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::from_millis(now_ms as u64),
            None,
            None,
        ))
        .unwrap();

    loop {
        match next_order_event(&mut rx, Duration::from_secs(2)).await {
            Some(OrderEventAny::Submitted(e)) if e.client_order_id == rev_ok_id => break,
            Some(_) => {}
            None => panic!("timed out waiting for rev_ok Submitted event"),
        }
    }

    await_send_tx_count(&state, 4).await;

    client.disconnect().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_exec_binary_option_batch_collateral_and_send_rejection_release() {
    let (addr, state) = start_server().await;
    let events_fixture = load_json("http_binary_option_events.json");
    let now_ms = get_atomic_clock_realtime().get_time_ms() as i64;
    let start_ms = now_ms - 60_000;
    let end_ms = now_ms + 900_000;

    let mut active_event = events_fixture["events"][1].clone();
    let mut first_book = active_event["order_books"][0].clone();
    first_book["market_id"] = json!(17_815);
    first_book["symbol"] = json!("ETH-UPDOWN-15M-1797489900");
    first_book["status"] = json!("active");
    first_book["is_frozen"] = json!(false);
    first_book["start_timestamp"] = json!(start_ms);
    first_book["end_timestamp"] = json!(end_ms);
    first_book["min_base_amount"] = json!("5.0000");
    first_book["min_quote_amount"] = json!("1.000000");
    first_book["order_quote_limit"] = json!("1000.000000");
    first_book["stats"]["market_id"] = json!(17_815);
    first_book["stats"]["status"] = json!("active");
    active_event["order_books"] = json!([first_book]);
    active_event["metadata"]["DelayMsOptions"] = json!({"fast": 0});
    active_event["metadata"]["ActiveDelay"] = json!("fast");

    {
        let mut queue = state.events_responses.lock().await;
        queue.push_back(json!({
            "code": 200,
            "next_cursor": 0,
            "events": [active_event],
        }));
    }

    *state.trades_response.lock().await = Some(json!({
        "code": 200,
        "next_cursor": "",
        "trades": [],
    }));
    *state.inactive_orders_response.lock().await = Some(json!({
        "code": 200,
        "next_cursor": "",
        "orders": [],
    }));

    let mut config = build_config(addr);
    config.binary_options = Some(LighterBinaryOptionsConfig::default());
    let (mut client, mut rx, mut data_rx, cache) = build_client_with_data_rx(config);
    client.connect().await.unwrap();
    push_usdc_balance(&state, &mut rx, "65.000000").await;

    let bo_id = InstrumentId::from("ETH-UPDOWN-15M-1797489900-17815-BO.LIGHTER");
    let inst = drain_published_instruments(&mut data_rx)
        .remove(&bo_id)
        .expect("binary option instrument published");
    cache.borrow_mut().add_instrument(inst).unwrap();

    // Submit a batch of two 40 USDC buys on the same market (40 + 40 = 80 > 65):
    // first order is signed and sent, second is denied pre-nonce
    let order_1 = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(bo_id)
        .client_order_id(ClientOrderId::from("BO-BATCH-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("80.0000"))
        .price(Price::from("0.50"))
        .time_in_force(TimeInForce::Gtc)
        .build();
    let order_2 = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(bo_id)
        .client_order_id(ClientOrderId::from("BO-BATCH-2"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("80.0000"))
        .price(Price::from("0.50"))
        .time_in_force(TimeInForce::Gtc)
        .build();
    let order_1_id = order_1.client_order_id();
    let order_2_id = order_2.client_order_id();
    let order_inits = vec![order_1.init_event().clone(), order_2.init_event().clone()];

    let order_list = OrderList::new(
        OrderListId::from("OL-BO-COLLATERAL"),
        bo_id,
        strategy_id(),
        vec![order_1_id, order_2_id],
        UnixNanos::from_millis(now_ms as u64),
    );

    cache_order(&cache, order_1);
    cache_order(&cache, order_2);

    // Arm the mock server to reject the batch tx so we also prove rejection releases collateral
    *state.next_send_tx_ack.lock().await = Some(json!({
        "code": 21_704,
        "message": "invalid order",
    }));

    client
        .submit_order_list(SubmitOrderList::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            order_list,
            order_inits,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::from_millis(now_ms as u64),
            None,
            None,
        ))
        .unwrap();

    let mut saw_order_1_submitted = false;
    let mut saw_order_1_rejected = false;
    let mut saw_order_2_denied = false;
    while !(saw_order_1_submitted && saw_order_1_rejected && saw_order_2_denied) {
        match next_order_event(&mut rx, Duration::from_secs(2)).await {
            Some(OrderEventAny::Submitted(e)) if e.client_order_id == order_1_id => {
                saw_order_1_submitted = true;
            }
            Some(OrderEventAny::Rejected(e)) if e.client_order_id == order_1_id => {
                saw_order_1_rejected = true;
            }
            Some(OrderEventAny::Denied(e)) if e.client_order_id == order_2_id => {
                assert!(
                    e.reason
                        .as_str()
                        .contains("insufficient Lighter USDC collateral"),
                    "unexpected denial reason: {}",
                    e.reason,
                );
                saw_order_2_denied = true;
            }
            other => panic!("unexpected event during batch collateral test: {other:?}"),
        }
    }

    await_send_tx_count(&state, 1).await;

    // Because order_1 was rejected and released, a fresh 60 USDC buy now fits inside 65 USDC
    let order_3 = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(bo_id)
        .client_order_id(ClientOrderId::from("BO-POST-REJ-OK"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("120.0000"))
        .price(Price::from("0.50"))
        .time_in_force(TimeInForce::Gtc)
        .build();
    let order_3_id = order_3.client_order_id();
    let order_3_init = order_3.init_event().clone();
    cache_order(&cache, order_3);
    client
        .submit_order(SubmitOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            bo_id,
            order_3_id,
            order_3_init,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::from_millis(now_ms as u64),
            None,
            None,
        ))
        .unwrap();

    let submitted = next_order_event(&mut rx, Duration::from_secs(2)).await;
    assert!(
        matches!(&submitted, Some(OrderEventAny::Submitted(e)) if e.client_order_id == order_3_id),
        "unexpected event waiting for order_3 Submitted: {submitted:?}",
    );

    await_send_tx_count(&state, 2).await;

    client.disconnect().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_exec_binary_option_rest_cancel_recovery_releases_collateral_without_ws_terminal() {
    let (addr, state) = start_server().await;
    let events_fixture = load_json("http_binary_option_events.json");
    let now_ms = get_atomic_clock_realtime().get_time_ms() as i64;
    let start_ms = now_ms - 60_000;
    let end_ms = now_ms + 900_000;

    let mut active_event = events_fixture["events"][1].clone();
    let mut first_book = active_event["order_books"][0].clone();
    first_book["market_id"] = json!(17_815);
    first_book["symbol"] = json!("ETH-UPDOWN-15M-1797489900");
    first_book["status"] = json!("active");
    first_book["is_frozen"] = json!(false);
    first_book["start_timestamp"] = json!(start_ms);
    first_book["end_timestamp"] = json!(end_ms);
    first_book["min_base_amount"] = json!("5.0000");
    first_book["min_quote_amount"] = json!("1.000000");
    first_book["order_quote_limit"] = json!("1000.000000");
    first_book["stats"]["market_id"] = json!(17_815);
    first_book["stats"]["status"] = json!("active");
    active_event["order_books"] = json!([first_book]);
    active_event["metadata"]["DelayMsOptions"] = json!({"fast": 0});
    active_event["metadata"]["ActiveDelay"] = json!("fast");

    {
        let mut queue = state.events_responses.lock().await;
        queue.push_back(json!({
            "code": 200,
            "next_cursor": 0,
            "events": [active_event],
        }));
    }

    *state.trades_response.lock().await = Some(json!({
        "code": 200,
        "next_cursor": "",
        "trades": [],
    }));
    *state.inactive_orders_response.lock().await = Some(json!({
        "code": 200,
        "next_cursor": "",
        "orders": [],
    }));

    let mut config = build_config(addr);
    config.binary_options = Some(LighterBinaryOptionsConfig::default());
    let (mut client, mut rx, mut data_rx, cache) = build_client_with_data_rx(config);
    client.connect().await.unwrap();
    push_usdc_balance(&state, &mut rx, "65.000000").await;

    let bo_id = InstrumentId::from("ETH-UPDOWN-15M-1797489900-17815-BO.LIGHTER");
    let inst = drain_published_instruments(&mut data_rx)
        .remove(&bo_id)
        .expect("binary option instrument published");
    cache.borrow_mut().add_instrument(inst).unwrap();

    // 0. Unowned external resting Buy 100 @ 0.65 (uses all 65 USDC under External(93000))
    let ext_voi = VenueOrderId::from("93000");
    let mut ext_open = http_order_fixture("93000", "999999", "open", "0.0000");
    ext_open["market_index"] = json!(17_815);
    ext_open["market_kind"] = json!("bo");
    ext_open["is_ask"] = json!(false);
    ext_open["price"] = json!("0.65");
    ext_open["initial_base_amount"] = json!("100.0000");
    ext_open["remaining_base_amount"] = json!("100.0000");
    state.push_frame(&json!({
        "type": "update/account_all_orders",
        "channel": format!("account_all_orders:{TEST_ACCOUNT_INDEX}"),
        "orders": { "17815": [ext_open.clone()] },
    }));

    let ext_report = next_event_matching(&mut rx, Duration::from_secs(2), |ev| {
        matches!(
            ev,
            ExecutionEvent::Report(ExecutionReport::Order(report))
                if report.venue_order_id == ext_voi
                    && report.order_status == OrderStatus::Accepted
        )
    })
    .await;

    assert!(
        ext_report.is_some(),
        "expected unowned external order report",
    );

    // Cancel external order via REST recovery only (no WS terminal frame)
    let ext_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(bo_id)
        .client_order_id(ClientOrderId::from("BO-REST-CAN-EXT"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("100.0000"))
        .price(Price::from("0.65"))
        .time_in_force(TimeInForce::Gtc)
        .build();
    let ext_id = ext_order.client_order_id();
    cache_order(&cache, ext_order);

    let mut ext_canceled = ext_open;
    ext_canceled["status"] = json!("canceled");
    ext_canceled["remaining_base_amount"] = json!("0.0000");
    *state.active_orders_response.lock().await = Some(http_orders_payload(&[], None));
    *state.inactive_orders_response.lock().await = Some(http_orders_payload(&[ext_canceled], None));
    state.tx_responses.lock().await.push_back(json!({
        "status": 2,
        "event_info": json!({"ae": ""}).to_string(),
    }));
    client
        .cancel_order(CancelOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            bo_id,
            ext_id,
            Some(ext_voi),
            UUID4::new(),
            UnixNanos::from_millis((now_ms - 5) as u64),
            None,
            None,
            None,
        ))
        .unwrap();
    await_send_tx_count(&state, 1).await;

    let ext_recovered = next_event_matching(&mut rx, Duration::from_secs(5), |ev| {
        matches!(
            ev,
            ExecutionEvent::Report(ExecutionReport::Order(report))
                if report.venue_order_id == ext_voi
                    && report.order_status == OrderStatus::Canceled
        )
    })
    .await;

    assert!(
        ext_recovered.is_some(),
        "expected REST-recovered Canceled report for external order",
    );

    // 1. Submit resting Buy 100 @ 0.65 (uses all 65 USDC; proves external reserve was released)
    let buy_1 = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(bo_id)
        .client_order_id(ClientOrderId::from("BO-REST-CAN-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("100.0000"))
        .price(Price::from("0.65"))
        .time_in_force(TimeInForce::Gtc)
        .build();
    let buy_1_id = buy_1.client_order_id();
    let buy_1_init = buy_1.init_event().clone();
    cache_order(&cache, buy_1);
    client
        .submit_order(SubmitOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            bo_id,
            buy_1_id,
            buy_1_init,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::from_millis(now_ms as u64),
            None,
            None,
        ))
        .unwrap();
    assert!(matches!(
        next_order_event(&mut rx, Duration::from_secs(2)).await,
        Some(OrderEventAny::Submitted(_)),
    ));
    await_send_tx_count(&state, 2).await;
    let buy_1_idx = send_tx_info(&state.send_txs().await[1])["ClientOrderIndex"]
        .as_i64()
        .unwrap();
    let buy_1_voi = VenueOrderId::from("93001");
    let mut buy_1_open = http_order_fixture("93001", &buy_1_idx.to_string(), "open", "0.0000");
    buy_1_open["market_index"] = json!(17_815);
    buy_1_open["market_kind"] = json!("bo");
    buy_1_open["is_ask"] = json!(false);
    buy_1_open["price"] = json!("0.65");
    buy_1_open["initial_base_amount"] = json!("100.0000");
    buy_1_open["remaining_base_amount"] = json!("100.0000");
    state.push_frame(&json!({
        "type": "update/account_all_orders",
        "channel": format!("account_all_orders:{TEST_ACCOUNT_INDEX}"),
        "orders": { "17815": [buy_1_open.clone()] },
    }));
    let accepted = next_order_event(&mut rx, Duration::from_secs(2)).await;
    assert!(matches!(accepted, Some(OrderEventAny::Accepted(_))));

    if let Some(accepted) = accepted {
        cache.borrow_mut().update_order(&accepted).unwrap();
    }

    // 2. Cancel via REST recovery only (no WS terminal frame): arm REST inactive_orders with canceled row
    let mut buy_1_canceled = buy_1_open;
    buy_1_canceled["status"] = json!("canceled");
    buy_1_canceled["remaining_base_amount"] = json!("0.0000");
    *state.active_orders_response.lock().await = Some(http_orders_payload(&[], None));
    *state.inactive_orders_response.lock().await =
        Some(http_orders_payload(&[buy_1_canceled], None));
    state.tx_responses.lock().await.push_back(json!({
        "status": 2,
        "event_info": json!({"ae": ""}).to_string(),
    }));

    client
        .cancel_order(CancelOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            bo_id,
            buy_1_id,
            Some(buy_1_voi),
            UUID4::new(),
            UnixNanos::from_millis((now_ms + 10) as u64),
            None,
            None,
            None,
        ))
        .unwrap();
    await_send_tx_count(&state, 3).await;

    let recovered = next_event_matching(&mut rx, Duration::from_secs(5), |ev| {
        matches!(
            ev,
            ExecutionEvent::Report(ExecutionReport::Order(report))
                if report.venue_order_id == buy_1_voi
                    && report.order_status == OrderStatus::Canceled
        )
    })
    .await;

    assert!(
        recovered.is_some(),
        "expected REST-recovered Canceled report",
    );

    // 3. Because REST cancel recovery released the 65 USDC reserve, a fresh 100 @ 0.65 buy is admitted
    let buy_2 = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(bo_id)
        .client_order_id(ClientOrderId::from("BO-REST-CAN-2"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("100.0000"))
        .price(Price::from("0.65"))
        .time_in_force(TimeInForce::Gtc)
        .build();
    let buy_2_id = buy_2.client_order_id();
    let buy_2_init = buy_2.init_event().clone();
    cache_order(&cache, buy_2);
    client
        .submit_order(SubmitOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            bo_id,
            buy_2_id,
            buy_2_init,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::from_millis((now_ms + 20) as u64),
            None,
            None,
        ))
        .unwrap();
    let submitted_2 = next_order_event(&mut rx, Duration::from_secs(2)).await;
    assert!(
        matches!(&submitted_2, Some(OrderEventAny::Submitted(e)) if e.client_order_id == buy_2_id),
        "expected follow-up buy to be admitted after REST cancel release, was {submitted_2:?}",
    );
    await_send_tx_count(&state, 4).await;

    client.disconnect().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_exec_non_binary_client_connects_when_positions_snapshot_has_null_bo_positions() {
    let (addr, state) = start_server().await;
    state
        .auto_emit_account_subscribed_frames
        .store(false, Ordering::Relaxed);

    let config = build_config(addr);
    assert!(config.binary_options.is_none());
    let (mut client, _rx, _cache) = build_client_with(config);

    let state_pusher = state.clone();

    let pusher = tokio::spawn(async move {
        await_subscribe_count(&state_pusher, 4).await;
        state_pusher.push_frame(&json!({
            "type": "subscribed/account_all_orders",
            "channel": format!("account_all_orders:{TEST_ACCOUNT_INDEX}"),
            "orders": {},
        }));
        state_pusher.push_frame(&json!({
            "type": "subscribed/account_all_trades",
            "channel": format!("account_all_trades:{TEST_ACCOUNT_INDEX}"),
            "trades": [],
            "total_volume": "0",
            "monthly_volume": "0",
            "weekly_volume": "0",
            "daily_volume": "0",
        }));
        let mut positions_snapshot = load_json("ws_account_all_positions_update.json");
        positions_snapshot["type"] = json!("subscribed/account_all_positions");
        positions_snapshot["channel"] =
            json!(format!("account_all_positions:{TEST_ACCOUNT_INDEX}"));
        positions_snapshot["bo_positions"] = json!(null);
        state_pusher.push_frame(&positions_snapshot);
        state_pusher.push_frame(&json!({
            "type": "subscribed/account_all_assets",
            "channel": format!("account_all_assets:{TEST_ACCOUNT_INDEX}"),
            "assets": {},
            "timestamp": 1_700_000_000_000_u64,
        }));
        state_pusher.push_frame(&json!({
            "type": "subscribed/user_stats",
            "channel": format!("user_stats:{TEST_ACCOUNT_INDEX}"),
            "stats": {
                "account_trading_mode": 0,
                "available_balance": "100.000000",
                "buying_power": "100.000000",
                "collateral": "100.000000",
                "leverage": "0",
                "margin_usage": "0",
                "portfolio_value": "100.000000"
            },
            "timestamp": 1_700_000_000_000_u64,
        }));
    });

    tokio::time::timeout(Duration::from_secs(5), client.connect())
        .await
        .expect("non-binary execution client must not time out on null bo_positions")
        .expect("connect must succeed");
    pusher.await.unwrap();
    client.disconnect().await.unwrap();
}

fn build_active_bo_event_pair(events_fixture: &Value, now_ms: i64) -> Value {
    let mut active_event = events_fixture["events"][1].clone();
    let mut book_a = active_event["order_books"][0].clone();
    book_a["market_id"] = json!(17_815);
    book_a["symbol"] = json!("ETH-UPDOWN-15M-1797489900");
    book_a["status"] = json!("active");
    book_a["is_frozen"] = json!(false);
    book_a["start_timestamp"] = json!(now_ms - 60_000);
    book_a["end_timestamp"] = json!(now_ms + 900_000);
    book_a["min_base_amount"] = json!("5.0000");
    book_a["min_quote_amount"] = json!("1.000000");
    book_a["order_quote_limit"] = json!("1000.000000");
    book_a["stats"]["market_id"] = json!(17_815);
    book_a["stats"]["status"] = json!("active");

    let mut book_b = book_a.clone();
    book_b["market_id"] = json!(17_816);
    book_b["symbol"] = json!("BTC-UPDOWN-15M-1797489900");
    book_b["stats"]["market_id"] = json!(17_816);

    active_event["order_books"] = json!([book_a, book_b]);
    active_event["metadata"]["DelayMsOptions"] = json!({"fast": 0, "news": 1500});
    active_event["metadata"]["ActiveDelay"] = json!("fast");
    active_event
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_exec_binary_option_positions_no_entry_reductions_reversals_and_explicit_zero() {
    let (addr, state) = start_server().await;
    let events_fixture = load_json("http_binary_option_events.json");
    let now_ms = get_atomic_clock_realtime().get_time_ms() as i64;
    let active_event = build_active_bo_event_pair(&events_fixture, now_ms);

    state.events_responses.lock().await.push_back(json!({
        "code": 200,
        "next_cursor": 0,
        "events": [active_event],
    }));
    *state.trades_response.lock().await = Some(json!({
        "code": 200,
        "next_cursor": "",
        "trades": [],
    }));
    *state.inactive_orders_response.lock().await = Some(json!({
        "code": 200,
        "next_cursor": "",
        "orders": [],
    }));

    let mut details = load_json("http_order_book_details.json");
    let mut btc_perp = details["order_book_details"][0].clone();
    btc_perp["symbol"] = json!("BTC");
    btc_perp["market_id"] = json!(1);
    details["order_book_details"]
        .as_array_mut()
        .unwrap()
        .push(btc_perp);
    *state.order_book_details_override.lock().await = Some(details);

    let mut config = build_config(addr);
    config.binary_options = Some(LighterBinaryOptionsConfig::default());
    let (mut client, mut rx, _cache) = build_client_with(config);
    client.connect().await.unwrap();

    let bo_a = InstrumentId::from("ETH-UPDOWN-15M-1797489900-17815-BO.LIGHTER");
    let bo_b = InstrumentId::from("BTC-UPDOWN-15M-1797489900-17816-BO.LIGHTER");

    // 1. Initial BO snapshot: NO entry at 0.35 on 1 USDC book -> Short YES at 0.65; plus second BO long YES.
    state.push_frame(&json!({
        "type": "subscribed/account_all_positions",
        "channel": format!("account_all_positions:{TEST_ACCOUNT_INDEX}"),
        "positions": {},
        "bo_positions": {
            "17815": {
                "market_id": 17_815,
                "sign": -1,
                "size": "100.0000",
                "entry_quote": "35.000000",
                "avg_entry_price": "0.35"
            },
            "17816": {
                "market_id": 17_816,
                "sign": 1,
                "size": "20.0000",
                "entry_quote": "12.000000",
                "avg_entry_price": "0.60"
            }
        },
        "shares": [],
    }));

    let short_report = next_event_matching(&mut rx, Duration::from_secs(2), |ev| {
        matches!(
            ev,
            ExecutionEvent::Report(ExecutionReport::Position(report))
                if report.instrument_id == bo_a
        )
    })
    .await
    .expect("expected Short NO->YES PositionStatusReport");

    let ExecutionEvent::Report(ExecutionReport::Position(short_report)) = short_report else {
        unreachable!();
    };

    assert_eq!(short_report.position_side, PositionSide::Short);
    assert_eq!(short_report.quantity, Quantity::from("100.0000"));
    assert_eq!(short_report.signed_decimal_qty, dec!(-100));
    assert_eq!(short_report.avg_px_open, Some(dec!(0.65)));

    // 2. Partial reduction on bo_a (omits bo_b -> bo_b must be retained).
    state.push_frame(&json!({
        "type": "update/account_all_positions",
        "channel": format!("account_all_positions:{TEST_ACCOUNT_INDEX}"),
        "positions": {},
        "bo_positions": {
            "17815": {
                "market_id": 17_815,
                "sign": -1,
                "size": "40.0000",
                "entry_quote": "14.000000",
                "avg_entry_price": "0.35"
            }
        },
        "shares": [],
    }));

    let reduced = next_event_matching(&mut rx, Duration::from_secs(2), |ev| {
        matches!(
            ev,
            ExecutionEvent::Report(ExecutionReport::Position(report))
                if report.instrument_id == bo_a && report.quantity == Quantity::from("40.0000")
        )
    })
    .await
    .expect("expected reduced PositionStatusReport");

    let ExecutionEvent::Report(ExecutionReport::Position(reduced)) = reduced else {
        unreachable!();
    };

    assert_eq!(reduced.position_side, PositionSide::Short);
    assert_eq!(reduced.avg_px_open, Some(dec!(0.65)));

    // 3. Reversal on bo_a from Short to Long YES.
    state.push_frame(&json!({
        "type": "update/account_all_positions",
        "channel": format!("account_all_positions:{TEST_ACCOUNT_INDEX}"),
        "positions": {},
        "bo_positions": {
            "17815": {
                "market_id": 17_815,
                "sign": 1,
                "size": "25.0000",
                "entry_quote": "17.500000",
                "avg_entry_price": "0.70"
            }
        },
        "shares": [],
    }));

    let reversed = next_event_matching(&mut rx, Duration::from_secs(2), |ev| {
        matches!(
            ev,
            ExecutionEvent::Report(ExecutionReport::Position(report))
                if report.instrument_id == bo_a && report.position_side == PositionSide::Long
        )
    })
    .await
    .expect("expected reversed Long PositionStatusReport");

    let ExecutionEvent::Report(ExecutionReport::Position(reversed)) = reversed else {
        unreachable!();
    };

    assert_eq!(reversed.quantity, Quantity::from("25.0000"));
    assert_eq!(reversed.avg_px_open, Some(dec!(0.70)));

    // 4. Explicit zero on bo_a emits Flat and clears entry_quote, while bo_b remains open.
    state.push_frame(&json!({
        "type": "update/account_all_positions",
        "channel": format!("account_all_positions:{TEST_ACCOUNT_INDEX}"),
        "positions": {},
        "bo_positions": {
            "17815": {
                "market_id": 17_815,
                "sign": 1,
                "size": "0.0000",
                "entry_quote": "0.000000",
                "avg_entry_price": "0.00"
            }
        },
        "shares": [],
    }));

    let closed = next_event_matching(&mut rx, Duration::from_secs(2), |ev| {
        matches!(
            ev,
            ExecutionEvent::Report(ExecutionReport::Position(report))
                if report.instrument_id == bo_a && report.position_side == PositionSide::Flat
        )
    })
    .await
    .expect("expected Flat PositionStatusReport on explicit zero");

    assert!(matches!(
        closed,
        ExecutionEvent::Report(ExecutionReport::Position(report)) if report.quantity.is_zero()
    ));

    let all_positions = client
        .generate_position_status_reports(&GeneratePositionStatusReports::new(
            UUID4::new(),
            UnixNanos::from(10),
            None,
            None,
            None,
            None,
            None,
            None,
        ))
        .await
        .expect("complete BO snapshot should succeed");
    assert_eq!(all_positions.len(), 1);
    assert_eq!(all_positions[0].instrument_id, bo_b);
    assert_eq!(all_positions[0].position_side, PositionSide::Long);
    assert_eq!(all_positions[0].quantity, Quantity::from("20.0000"));
    assert_eq!(all_positions[0].avg_px_open, Some(dec!(0.60)));

    // 5. Explicit zero BO row in a reconnect snapshot emits Flat even when bo_a has no prior
    // cached open row, while a zero BO row naming a mapped perpetual must never emit a perp Flat.
    let btc_perp_id = InstrumentId::from("BTC-PERP.LIGHTER");
    state.push_frame(&json!({
        "type": "subscribed/account_all_positions",
        "channel": format!("account_all_positions:{TEST_ACCOUNT_INDEX}"),
        "positions": {},
        "bo_positions": {
            "17815": {
                "market_id": 17_815,
                "sign": 1,
                "size": "0.0000",
                "entry_quote": "0.000000",
                "avg_entry_price": "0.00"
            },
            "1": {
                "market_id": 1,
                "sign": 1,
                "size": "0.0000",
                "entry_quote": "0.000000",
                "avg_entry_price": "0.00"
            }
        },
        "shares": [],
    }));

    let snapshot_flat = next_event_matching(&mut rx, Duration::from_secs(2), |ev| {
        matches!(
            ev,
            ExecutionEvent::Report(ExecutionReport::Position(report))
                if report.instrument_id == bo_a && report.position_side == PositionSide::Flat
        )
    })
    .await
    .expect("expected Flat PositionStatusReport on explicit zero in BO snapshot");

    assert!(matches!(
        snapshot_flat,
        ExecutionEvent::Report(ExecutionReport::Position(report)) if report.quantity.is_zero()
    ));

    let stray_perp_flat = next_event_matching(&mut rx, Duration::from_millis(200), |ev| {
        matches!(
            ev,
            ExecutionEvent::Report(ExecutionReport::Position(report))
                if report.instrument_id == btc_perp_id
        )
    })
    .await;

    assert!(
        stray_perp_flat.is_none(),
        "zero BO row for a mapped perpetual must not emit a perpetual Flat: {stray_perp_flat:?}",
    );

    client.disconnect().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_exec_binary_option_mixed_snapshots_missing_empty_and_malformed_coverage() {
    let (addr, state) = start_server().await;
    let events_fixture = load_json("http_binary_option_events.json");
    let now_ms = get_atomic_clock_realtime().get_time_ms() as i64;
    let active_event = build_active_bo_event_pair(&events_fixture, now_ms);

    state.events_responses.lock().await.push_back(json!({
        "code": 200,
        "next_cursor": 0,
        "events": [active_event],
    }));
    *state.trades_response.lock().await = Some(json!({
        "code": 200,
        "next_cursor": "",
        "trades": [],
    }));
    *state.inactive_orders_response.lock().await = Some(json!({
        "code": 200,
        "next_cursor": "",
        "orders": [],
    }));

    let mut config = build_config(addr);
    config.binary_options = Some(LighterBinaryOptionsConfig::default());
    let (mut client, mut rx, _cache) = build_client_with(config);
    client.connect().await.unwrap();

    let perp_id = eth_perp_id();
    let bo_id = InstrumentId::from("ETH-UPDOWN-15M-1797489900-17815-BO.LIGHTER");

    // 1. Default connect snapshot omitted bo_positions -> perp covered, BO NOT covered, unscoped incomplete.
    let perp_reports = client
        .generate_position_status_reports(&GeneratePositionStatusReports::new(
            UUID4::new(),
            UnixNanos::from(10),
            Some(perp_id),
            None,
            None,
            None,
            None,
            None,
        ))
        .await
        .expect("perp coverage must be independent of missing bo_positions");
    assert!(perp_reports.is_empty());

    assert!(
        client
            .generate_position_status_reports(&GeneratePositionStatusReports::new(
                UUID4::new(),
                UnixNanos::from(10),
                Some(bo_id),
                None,
                None,
                None,
                None,
                None,
            ))
            .await
            .is_err(),
        "missing bo_positions must not establish flat binary option coverage",
    );
    assert!(
        client
            .generate_position_status_reports(&GeneratePositionStatusReports::new(
                UUID4::new(),
                UnixNanos::from(10),
                None,
                None,
                None,
                None,
                None,
                None,
            ))
            .await
            .is_err(),
        "unscoped query on BO-enabled client requires BO snapshot coverage",
    );

    // 2. Mixed snapshot with perp position + BO position + unknown BO market 99999.
    let mut mixed_snapshot = load_json("ws_account_all_positions_update.json");
    mixed_snapshot["type"] = json!("subscribed/account_all_positions");
    mixed_snapshot["channel"] = json!(format!("account_all_positions:{TEST_ACCOUNT_INDEX}"));
    mixed_snapshot["bo_positions"] = json!({
        "17815": {
            "market_id": 17_815,
            "sign": -1,
            "size": "10.0000",
            "entry_quote": "3.500000",
            "avg_entry_price": "0.35"
        },
        "99999": {
            "market_id": 99_999,
            "sign": 1,
            "size": "5.0000",
            "entry_quote": "2.500000",
            "avg_entry_price": "0.50"
        }
    });
    state.push_frame(&mixed_snapshot);

    let _ = next_event_matching(&mut rx, Duration::from_secs(2), |ev| {
        matches!(
            ev,
            ExecutionEvent::Report(ExecutionReport::Position(report))
                if report.instrument_id == bo_id
        )
    })
    .await
    .expect("expected BO position report from mixed snapshot");

    // Perp and known BO market are individually covered; unscoped is incomplete due to unknown BO 99999.
    let perp_scoped = client
        .generate_position_status_reports(&GeneratePositionStatusReports::new(
            UUID4::new(),
            UnixNanos::from(11),
            Some(perp_id),
            None,
            None,
            None,
            None,
            None,
        ))
        .await
        .expect("perp scoped query must succeed");
    assert_eq!(perp_scoped.len(), 1);

    let bo_scoped = client
        .generate_position_status_reports(&GeneratePositionStatusReports::new(
            UUID4::new(),
            UnixNanos::from(11),
            Some(bo_id),
            None,
            None,
            None,
            None,
            None,
        ))
        .await
        .expect("known BO market must be covered");
    assert_eq!(bo_scoped.len(), 1);
    assert_eq!(bo_scoped[0].avg_px_open, Some(dec!(0.65)));

    assert!(
        client
            .generate_position_status_reports(&GeneratePositionStatusReports::new(
                UUID4::new(),
                UnixNanos::from(11),
                None,
                None,
                None,
                None,
                None,
                None,
            ))
            .await
            .is_err(),
        "unknown BO market must keep unscoped BO coverage incomplete",
    );

    // 3. Malformed BO row invalidates BO coverage without affecting perp coverage or emitting a bogus flat.
    state.push_frame(&json!({
        "type": "update/account_all_positions",
        "channel": format!("account_all_positions:{TEST_ACCOUNT_INDEX}"),
        "positions": {},
        "bo_positions": {"17815": {"market_id": 17_815, "sign": 0, "size": "1"}},
        "shares": [],
    }));
    await_bo_position_coverage(&client, Some(bo_id), false).await;

    assert!(
        client
            .generate_position_status_reports(&GeneratePositionStatusReports::new(
                UUID4::new(),
                UnixNanos::from(12),
                Some(perp_id),
                None,
                None,
                None,
                None,
                None,
            ))
            .await
            .is_ok(),
        "malformed BO row must not invalidate perp coverage",
    );
    assert!(
        client
            .generate_position_status_reports(&GeneratePositionStatusReports::new(
                UUID4::new(),
                UnixNanos::from(12),
                Some(bo_id),
                None,
                None,
                None,
                None,
                None,
            ))
            .await
            .is_err(),
        "malformed BO row must leave BO coverage incomplete",
    );

    // 3b. Retained BO row must not leak into mass status while BO coverage is uncovered.
    let uncovered_mass = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .expect("mass status returns incomplete report when BO is uncovered");
    assert!(!uncovered_mass.reports_complete());
    assert!(
        !uncovered_mass.position_reports().contains_key(&bo_id),
        "stale retained BO row must not be emitted as current exposure while uncovered",
    );

    // 4. Authoritative empty bo_positions: {} closes bo_id as flat and restores complete unscoped coverage.
    let mut empty_bo_snapshot = load_json("ws_account_all_positions_update.json");
    empty_bo_snapshot["type"] = json!("subscribed/account_all_positions");
    empty_bo_snapshot["channel"] = json!(format!("account_all_positions:{TEST_ACCOUNT_INDEX}"));
    empty_bo_snapshot["bo_positions"] = json!({});
    state.push_frame(&empty_bo_snapshot);

    let flat_bo = next_event_matching(&mut rx, Duration::from_secs(2), |ev| {
        matches!(
            ev,
            ExecutionEvent::Report(ExecutionReport::Position(report))
                if report.instrument_id == bo_id && report.position_side == PositionSide::Flat
        )
    })
    .await;

    assert!(
        flat_bo.is_some(),
        "empty BO snapshot must close held BO as Flat"
    );

    // 5. Explicit zero on a BO market with no prior cached position still emits Flat.
    let bo_b = InstrumentId::from("BTC-UPDOWN-15M-1797489900-17816-BO.LIGHTER");
    state.push_frame(&json!({
        "type": "update/account_all_positions",
        "channel": format!("account_all_positions:{TEST_ACCOUNT_INDEX}"),
        "positions": {},
        "bo_positions": {
            "17816": {
                "market_id": 17_816,
                "sign": 1,
                "size": "0.0000",
                "entry_quote": "0.000000",
                "avg_entry_price": "0.00"
            }
        },
        "shares": [],
    }));

    let explicit_zero_bo_b = next_event_matching(&mut rx, Duration::from_secs(2), |ev| {
        matches!(
            ev,
            ExecutionEvent::Report(ExecutionReport::Position(report))
                if report.instrument_id == bo_b && report.position_side == PositionSide::Flat
        )
    })
    .await;

    assert!(
        explicit_zero_bo_b.is_some(),
        "explicit zero BO update without prior cached position must still emit Flat",
    );

    let unscoped = client
        .generate_position_status_reports(&GeneratePositionStatusReports::new(
            UUID4::new(),
            UnixNanos::from(13),
            None,
            None,
            None,
            None,
            None,
            None,
        ))
        .await
        .expect("empty bo_positions snapshot restores complete mixed coverage");
    assert_eq!(unscoped.len(), 1);
    assert_eq!(unscoped[0].instrument_id, perp_id);

    client.disconnect().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_exec_binary_option_settlement_receipt_routing_and_no_premature_flat_during_payout() {
    let (addr, state) = start_server().await;
    let events_fixture = load_json("http_binary_option_events.json");
    let trades_fixture = load_json("http_binary_option_trades.json");
    let now_ms = get_atomic_clock_realtime().get_time_ms() as i64;
    let active_event = build_active_bo_event_pair(&events_fixture, now_ms);

    state.events_responses.lock().await.push_back(json!({
        "code": 200,
        "next_cursor": 0,
        "events": [active_event],
    }));
    *state.trades_response.lock().await = Some(json!({
        "code": 200,
        "next_cursor": "",
        "trades": [],
    }));
    *state.inactive_orders_response.lock().await = Some(json!({
        "code": 200,
        "next_cursor": "",
        "orders": [],
    }));

    let mut config = build_config(addr);
    config.binary_options = Some(LighterBinaryOptionsConfig::default());
    let (mut client, mut rx, mut data_rx, cache) = build_client_with_data_rx(config);
    client.connect().await.unwrap();

    let mut published = drain_published_instruments(&mut data_rx);
    let bo_id = InstrumentId::from("ETH-UPDOWN-15M-1797489900-17815-BO.LIGHTER");
    let bo_b = InstrumentId::from("BTC-UPDOWN-15M-1797489900-17816-BO.LIGHTER");
    let bo_inst = published
        .remove(&bo_id)
        .expect("binary option instrument 17815 published");
    let bo_b_inst = published
        .remove(&bo_b)
        .expect("binary option instrument 17816 published");
    cache.borrow_mut().add_instrument(bo_inst.clone()).unwrap();
    cache.borrow_mut().add_instrument(bo_b_inst).unwrap();

    let opening_fill = OrderFilled::new(
        trader_id(),
        strategy_id(),
        bo_id,
        ClientOrderId::from("BO-OPEN-17815"),
        VenueOrderId::from("91000"),
        account_id(),
        TradeId::new("910000"),
        OrderSide::Buy,
        OrderType::Limit,
        Quantity::from("10.0000"),
        Price::from("0.65"),
        Currency::USDC(),
        LiquiditySide::Taker,
        UUID4::new(),
        UnixNanos::from_millis((now_ms - 120_000) as u64),
        UnixNanos::from_millis((now_ms - 120_000) as u64),
        false,
        Some(PositionId::new("BO-17815-POS")),
        None,
        None,
        None,
    );

    let open_bo_position = Position::new(&bo_inst, opening_fill);
    cache
        .borrow_mut()
        .add_position(&open_bo_position, OmsType::Netting)
        .unwrap();

    // 1. Open BO position via snapshot.
    state.push_frame(&json!({
        "type": "subscribed/account_all_positions",
        "channel": format!("account_all_positions:{TEST_ACCOUNT_INDEX}"),
        "positions": {},
        "bo_positions": {
            "17815": {
                "market_id": 17_815,
                "sign": 1,
                "size": "10.0000",
                "entry_quote": "6.500000",
                "avg_entry_price": "0.65"
            }
        },
        "shares": [],
    }));

    let _ = next_event_matching(&mut rx, Duration::from_secs(2), |ev| {
        matches!(
            ev,
            ExecutionEvent::Report(ExecutionReport::Position(report))
                if report.instrument_id == bo_id && report.position_side == PositionSide::Long
        )
    })
    .await
    .expect("expected open BO position");

    assert!(client.provides_bulk_position_coverage(bo_id));

    // 2. A market-settlement receipt arrives alongside a normal trade while the market is still active,
    // proving the WS settlement receipt itself disables bulk position coverage before market stats change.
    let mut regular_trade = trades_fixture["trades"][0].clone();
    regular_trade["trade_id"] = json!(911_001);
    regular_trade["trade_id_str"] = json!("911001");
    regular_trade["market_id"] = json!(17_815);
    regular_trade["market_symbol"] = json!("ETH-UPDOWN-15M-1797489900");
    regular_trade["bid_account_id"] = json!(TEST_ACCOUNT_INDEX as i64);
    regular_trade["ask_account_id"] = json!(999_999);

    let mut settlement_trade = trades_fixture["trades"][1].clone();
    settlement_trade["trade_id"] = json!(911_002);
    settlement_trade["trade_id_str"] = json!("911002");
    settlement_trade["market_id"] = json!(17_815);
    settlement_trade["market_symbol"] = json!("ETH-UPDOWN-15M-1797489900");
    settlement_trade["ask_account_id"] = json!(TEST_ACCOUNT_INDEX as i64);

    state.push_frame(&json!({
        "type": "update/account_all_trades",
        "channel": format!("account_all_trades:{TEST_ACCOUNT_INDEX}"),
        "trades": {
            "17815": [regular_trade, settlement_trade]
        }
    }));

    let fill_ev = next_event_matching(&mut rx, Duration::from_secs(2), |ev| {
        matches!(
            ev,
            ExecutionEvent::Report(ExecutionReport::Fill(report))
                if report.trade_id == TradeId::new("911001")
        )
    })
    .await;

    assert!(
        fill_ev.is_some(),
        "regular trade must still emit FillReport"
    );

    wait_until_async(
        || async { !client.provides_bulk_position_coverage(bo_id) },
        Duration::from_secs(2),
    )
    .await;

    assert!(!client.provides_bulk_position_coverage(bo_id));

    state.push_frame(&json!({
        "type": "update/bo_market_stats",
        "channel": "bo_market_stats:all",
        "timestamp": now_ms as u64,
        "bo_market_stats": {
            "17815": {
                "symbol": "ETH-UPDOWN-15M-1797489900",
                "market_id": 17_815,
                "mid_price": "0.65",
                "best_ask_price": "0.66",
                "best_bid_price": "0.64",
                "last_trade_price": "0.65",
                "daily_base_token_volume": 10.0,
                "daily_quote_token_volume": 6.5,
                "daily_price_low": 0.5,
                "daily_price_high": 0.7,
                "daily_price_change": 0.05,
                "lifetime_quote_token_volume": 6.5,
                "lifetime_base_token_volume": 10.0,
                "open_interest": "10.0000",
                "status": "in-settlement",
                "outcome": 0
            }
        }
    }));

    // 3. Venue zeroes out bo_positions during payout (explicit zero + empty snapshot): must NOT emit Flat!
    state.push_frame(&json!({
        "type": "update/account_all_positions",
        "channel": format!("account_all_positions:{TEST_ACCOUNT_INDEX}"),
        "positions": {},
        "bo_positions": {
            "17815": {
                "market_id": 17_815,
                "sign": 1,
                "size": "0.0000",
                "entry_quote": "0.000000",
                "avg_entry_price": "0.00"
            }
        },
        "shares": [],
    }));
    state.push_frame(&json!({
        "type": "subscribed/account_all_positions",
        "channel": format!("account_all_positions:{TEST_ACCOUNT_INDEX}"),
        "positions": {},
        "bo_positions": {},
        "shares": [],
    }));

    // Wait for cache to drop the open row after the snapshot, then assert zero premature flat or settlement fill was emitted.
    wait_until_async(
        || async {
            client
                .generate_position_status_reports(&GeneratePositionStatusReports::new(
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                ))
                .await
                .is_ok_and(|reports| reports.is_empty())
        },
        Duration::from_secs(2),
    )
    .await;

    let mut stray_events = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        stray_events.push(ev);
    }

    assert!(
        !stray_events.iter().any(|ev| matches!(
            ev,
            ExecutionEvent::Report(ExecutionReport::Position(report))
                if report.instrument_id == bo_id && report.position_side == PositionSide::Flat
        )),
        "must not emit premature Flat position report during payout: {stray_events:?}",
    );
    assert!(
        !stray_events.iter().any(|ev| matches!(
            ev,
            ExecutionEvent::Report(ExecutionReport::Fill(report))
                if report.trade_id == TradeId::new("911002")
        )),
        "must not emit FillReport for market-settlement receipt: {stray_events:?}",
    );

    // Because bo_id is still open in cache and in payout after eviction from bo_positions, a
    // scoped query on bo_id fails coverage so it cannot infer Flat, while an unscoped bulk query
    // continues succeeding for perpetuals and other active BOs (ExecutionManager protects bo_id
    // via provides_bulk_position_coverage == false).
    assert!(!client.provides_bulk_position_coverage(bo_id));
    let scoped_evicted_err = client
        .generate_position_status_reports(&GeneratePositionStatusReports::new(
            UUID4::new(),
            UnixNanos::from_millis((now_ms + 10) as u64),
            Some(bo_id),
            None,
            None,
            None,
            None,
            None,
        ))
        .await
        .expect_err("scoped query for evicted open cached payout BO must fail coverage");
    assert!(
        scoped_evicted_err
            .to_string()
            .contains("position snapshot does not cover the requested instrument scope"),
    );

    let unscoped_after_payout = client
        .generate_position_status_reports(&GeneratePositionStatusReports::new(
            UUID4::new(),
            UnixNanos::from_millis((now_ms + 11) as u64),
            None,
            None,
            None,
            None,
            None,
            None,
        ))
        .await
        .expect("unscoped bulk query must remain available for perpetuals and active BOs");
    assert!(unscoped_after_payout.is_empty());

    // 4. REST mass status on a fresh active BO market (17816) with a stale pre-settlement open
    // position snapshot + REST regular fill + REST market-settlement receipt must record the
    // receipt, drop the stale pre-settlement open position, omit the receipt from fill_reports,
    // withhold pre-settlement fills on unbounded startup, and avoid synthetic Flat during payout.
    assert!(client.provides_bulk_position_coverage(bo_b));

    // Seed a tracked order on active market 17816 before settlement arrives so we can later verify
    // that a partially-filled expired tracked BO order on a payout market does not leak OrderWithFills.
    push_usdc_balance(&state, &mut rx, "100.000000").await;
    let expired_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(bo_b)
        .client_order_id(ClientOrderId::from("BO-PAYOUT-BUNDLE-GUARD"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("15.0000"))
        .price(Price::from("0.65"))
        .time_in_force(TimeInForce::Gtc)
        .build();
    let expired_cloid = expired_order.client_order_id();
    let expired_init = expired_order.init_event().clone();
    cache_order(&cache, expired_order);
    client
        .submit_order(SubmitOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            bo_b,
            expired_cloid,
            expired_init,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::from_millis((now_ms + 15) as u64),
            None,
            None,
        ))
        .unwrap();
    assert!(matches!(
        next_order_event(&mut rx, Duration::from_secs(2)).await,
        Some(OrderEventAny::Submitted(e)) if e.client_order_id == expired_cloid,
    ));
    await_send_tx_count(&state, 1).await;
    let expired_tx_info = send_tx_info(&state.send_txs().await[0]);
    let expired_idx = expired_tx_info["ClientOrderIndex"].as_i64().unwrap();
    let expired_nonce = expired_tx_info["Nonce"].as_i64().unwrap();
    let mut expired_open = http_order_fixture("91003", &expired_idx.to_string(), "open", "0.0000");
    expired_open["nonce"] = json!(expired_nonce);
    expired_open["market_index"] = json!(17_816);
    expired_open["market_kind"] = json!("bo");
    expired_open["is_ask"] = json!(false);
    expired_open["price"] = json!("0.65");
    expired_open["initial_base_amount"] = json!("15.0000");
    expired_open["remaining_base_amount"] = json!("15.0000");
    state.push_frame(&json!({
        "type": "update/account_all_orders",
        "channel": format!("account_all_orders:{TEST_ACCOUNT_INDEX}"),
        "orders": { "17816": [expired_open] },
    }));
    assert!(matches!(
        next_order_event(&mut rx, Duration::from_secs(2)).await,
        Some(OrderEventAny::Accepted(e))
            if e.client_order_id == expired_cloid && e.venue_order_id == VenueOrderId::from("91003"),
    ));

    // Seed a stale pre-settlement open position snapshot for 17816 before the REST sweep discovers
    // its settlement receipt.
    state.push_frame(&json!({
        "type": "subscribed/account_all_positions",
        "channel": format!("account_all_positions:{TEST_ACCOUNT_INDEX}"),
        "positions": {},
        "bo_positions": {
            "17816": {
                "market_id": 17_816,
                "sign": 1,
                "size": "10.0000",
                "entry_quote": "6.500000",
                "avg_entry_price": "0.65"
            }
        },
        "shares": [],
    }));
    wait_until_async(
        || async {
            client
                .generate_position_status_reports(&GeneratePositionStatusReports::new(
                    UUID4::new(),
                    UnixNanos::default(),
                    Some(bo_b),
                    None,
                    None,
                    None,
                    None,
                    None,
                ))
                .await
                .is_ok_and(|reports| reports.iter().any(|r| r.instrument_id == bo_b))
        },
        Duration::from_secs(2),
    )
    .await;

    let recent_ms = now_ms - 60_000;
    let mut rest_regular_trade = trades_fixture["trades"][0].clone();
    rest_regular_trade["trade_id"] = json!(911_003);
    rest_regular_trade["trade_id_str"] = json!("911003");
    rest_regular_trade["market_id"] = json!(17_816);
    rest_regular_trade["market_symbol"] = json!("BTC-UPDOWN-15M-1797489900");
    rest_regular_trade["bid_account_id"] = json!(TEST_ACCOUNT_INDEX as i64);
    rest_regular_trade["ask_account_id"] = json!(999_999);
    rest_regular_trade["bid_id"] = json!(91_003);
    rest_regular_trade["bid_id_str"] = json!("91003");
    rest_regular_trade["timestamp"] = json!(recent_ms);

    let mut rest_settlement_trade = trades_fixture["trades"][1].clone();
    rest_settlement_trade["trade_id"] = json!(911_004);
    rest_settlement_trade["trade_id_str"] = json!("911004");
    rest_settlement_trade["market_id"] = json!(17_816);
    rest_settlement_trade["market_symbol"] = json!("BTC-UPDOWN-15M-1797489900");
    rest_settlement_trade["ask_account_id"] = json!(TEST_ACCOUNT_INDEX as i64);
    rest_settlement_trade["timestamp"] = json!(recent_ms);

    let mut rest_order = http_order_fixture("91005", "91005", "filled", "10.0000");
    rest_order["market_index"] = json!(17_816);
    rest_order["market_kind"] = json!("bo");
    rest_order["is_ask"] = json!(false);
    rest_order["price"] = json!("0.65");
    rest_order["initial_base_amount"] = json!("10.0000");
    rest_order["remaining_base_amount"] = json!("0.0000");
    rest_order["timestamp"] = json!(recent_ms);
    rest_order["created_at"] = json!(recent_ms);
    rest_order["updated_at"] = json!(recent_ms);

    *state.trades_response.lock().await = Some(json!({
        "code": 200,
        "next_cursor": "",
        "trades": [rest_regular_trade, rest_settlement_trade],
    }));
    *state.active_orders_response.lock().await = Some(json!({ "code": 200, "orders": [] }));
    *state.inactive_orders_response.lock().await = Some(http_orders_payload(&[rest_order], None));

    let mass_bounded = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .expect("expected bounded mass status");
    assert!(!client.provides_bulk_position_coverage(bo_b));
    let bounded_fill_ids: Vec<TradeId> = mass_bounded
        .fill_reports()
        .values()
        .flatten()
        .map(|f| f.trade_id)
        .collect();
    assert!(!bounded_fill_ids.contains(&TradeId::new("911003")));
    assert!(!bounded_fill_ids.contains(&TradeId::new("911004")));
    assert!(
        mass_bounded.position_reports().get(&bo_b).is_none(),
        "stale pre-settlement open position must be invalidated once settlement receipt is recorded",
    );

    // Also verify a partially-filled expired tracked BO order on payout market 17816 with
    // bound venue_order_id and fill_ts > order.updated_at does NOT emit an OrderWithFills bundle
    // on either bounded or unbounded startup.
    let mut bundle_order = http_order_fixture(
        "91003",
        &expired_idx.to_string(),
        "canceled-expired",
        "10.0000",
    );
    bundle_order["nonce"] = json!(expired_nonce);
    bundle_order["market_index"] = json!(17_816);
    bundle_order["market_kind"] = json!("bo");
    bundle_order["is_ask"] = json!(false);
    bundle_order["price"] = json!("0.65");
    bundle_order["initial_base_amount"] = json!("15.0000");
    bundle_order["remaining_base_amount"] = json!("0.0000");
    bundle_order["timestamp"] = json!(recent_ms - 5_000);
    bundle_order["created_at"] = json!(recent_ms - 5_000);
    bundle_order["updated_at"] = json!(recent_ms - 5_000);
    let mut unfilled_order = bundle_order.clone();
    unfilled_order["order_index"] = json!(91_006);
    unfilled_order["order_id"] = json!("91006");
    unfilled_order["client_order_index"] = json!(91_006);
    unfilled_order["client_order_id"] = json!("91006");
    unfilled_order["filled_base_amount"] = json!("0.0000");
    *state.inactive_orders_response.lock().await =
        Some(http_orders_payload(&[bundle_order, unfilled_order], None));

    // Drain queued events, then verify bounded startup does NOT leak an OrderWithFills bundle.
    while rx.try_recv().is_ok() {}
    let mass_bounded_bundle = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .expect("expected bounded mass status with expired tracked BO order");
    let bounded_order_ids: Vec<_> = mass_bounded_bundle
        .order_reports()
        .keys()
        .copied()
        .collect();
    assert_eq!(
        bounded_order_ids,
        [VenueOrderId::from("91006")],
        "bounded startup must withhold only the payout order with fills",
    );
    let mut bounded_leaked_bundles = Vec::new();

    while let Ok(ev) = rx.try_recv() {
        if matches!(
            ev,
            ExecutionEvent::Report(ExecutionReport::OrderWithFills(_, _))
        ) {
            bounded_leaked_bundles.push(ev);
        }
    }

    assert!(
        bounded_leaked_bundles.is_empty(),
        "bounded startup must not publish OrderWithFills for payout BO market: {bounded_leaked_bundles:?}",
    );

    // Unbounded startup mass status must NOT let the stale snapshot exempt 17816 from fill
    // withholding and must NOT publish an OrderWithFills bundle for payout market 17816.
    let mass_unbounded = client
        .generate_mass_status(None)
        .await
        .unwrap()
        .expect("expected unbounded mass status");
    let unbounded_fill_ids: Vec<TradeId> = mass_unbounded
        .fill_reports()
        .values()
        .flatten()
        .map(|f| f.trade_id)
        .collect();
    assert!(!unbounded_fill_ids.contains(&TradeId::new("911003")));
    assert!(!unbounded_fill_ids.contains(&TradeId::new("911004")));
    assert!(mass_unbounded.position_reports().get(&bo_b).is_none());

    let mut leaked_bundles = Vec::new();

    while let Ok(ev) = rx.try_recv() {
        if matches!(
            ev,
            ExecutionEvent::Report(ExecutionReport::OrderWithFills(_, _))
        ) {
            leaked_bundles.push(ev);
        }
    }

    assert!(
        leaked_bundles.is_empty(),
        "unbounded startup must not publish OrderWithFills for withheld payout BO market: {leaked_bundles:?}",
    );

    // Dropping a stale pre-settlement position row must invalidate coverage for that market so a
    // periodic position check cannot mistake the empty result for a flat position.
    let post_receipt_err = client
        .generate_position_status_reports(&GeneratePositionStatusReports::new(
            UUID4::new(),
            UnixNanos::from_millis((now_ms + 30) as u64),
            Some(bo_b),
            None,
            None,
            None,
            None,
            None,
        ))
        .await
        .expect_err("dropped pre-settlement position row must leave scoped coverage incomplete");
    assert!(
        post_receipt_err
            .to_string()
            .contains("position snapshot does not cover the requested instrument scope"),
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::venue_position_bounded(Some(60), true, OrderSide::Buy)]
#[case::venue_position_unbounded(None, true, OrderSide::Buy)]
#[case::reduced_bounded(Some(60), false, OrderSide::Sell)]
#[case::reduced_unbounded(None, false, OrderSide::Sell)]
#[case::increased_bounded(Some(60), false, OrderSide::Buy)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_exec_binary_option_startup_reports_position_history_during_payout(
    #[case] lookback_mins: Option<u64>,
    #[case] at_venue: bool,
    #[case] fill_side: OrderSide,
) {
    let (addr, state) = start_server().await;
    let events_fixture = load_json("http_binary_option_events.json");
    let trades_fixture = load_json("http_binary_option_trades.json");
    let now_ms = get_atomic_clock_realtime().get_time_ms() as i64;

    let active_event = build_active_bo_event_pair(&events_fixture, now_ms);
    state.events_responses.lock().await.push_back(json!({
        "code": 200,
        "next_cursor": 0,
        "events": [active_event],
    }));

    let mut config = build_config(addr);
    config.binary_options = Some(LighterBinaryOptionsConfig::default());
    let (mut client, _rx, mut data_rx, cache) = build_client_with_data_rx(config);
    client.connect().await.unwrap();

    let bo_id = InstrumentId::from("ETH-UPDOWN-15M-1797489900-17815-BO.LIGHTER");
    let instrument = drain_published_instruments(&mut data_rx)
        .remove(&bo_id)
        .expect("binary option instrument published");

    let opening_fill = OrderFilled::new(
        trader_id(),
        strategy_id(),
        bo_id,
        ClientOrderId::from("BO-OPEN-17815"),
        VenueOrderId::from("91000"),
        account_id(),
        TradeId::new("910000"),
        OrderSide::Buy,
        OrderType::Limit,
        Quantity::from("10.0000"),
        Price::from("0.65"),
        Currency::USDC(),
        LiquiditySide::Taker,
        UUID4::new(),
        UnixNanos::from_millis((now_ms - 120_000) as u64),
        UnixNanos::from_millis((now_ms - 120_000) as u64),
        false,
        Some(PositionId::new("BO-17815-POS")),
        None,
        None,
        None,
    );

    let position = Position::new(&instrument, opening_fill);
    cache.borrow_mut().add_instrument(instrument).unwrap();

    {
        let mut cache = cache.borrow_mut();
        cache.add_position(&position, OmsType::Netting).unwrap();
        cache
            .register_external_order_claims(strategy_id(), &[bo_id])
            .unwrap();
    }

    let bo_positions = if at_venue {
        json!({
            "17815": {
                "market_id": 17_815,
                "sign": 1,
                "size": "10.0000",
                "entry_quote": "6.500000",
                "avg_entry_price": "0.65"
            }
        })
    } else {
        json!({})
    };

    state.push_frame(&json!({
        "type": "subscribed/account_all_positions",
        "channel": format!("account_all_positions:{TEST_ACCOUNT_INDEX}"),
        "positions": {},
        "bo_positions": bo_positions,
        "shares": [],
    }));
    wait_until_async(
        || async { client.provides_bulk_position_coverage(bo_id) },
        Duration::from_secs(2),
    )
    .await;

    state.push_frame(&json!({
        "type": "update/bo_market_stats",
        "channel": "bo_market_stats:all",
        "timestamp": now_ms as u64,
        "bo_market_stats": {
            "17815": {
                "symbol": "ETH-UPDOWN-15M-1797489900",
                "market_id": 17_815,
                "mid_price": "0.65",
                "best_ask_price": "0.66",
                "best_bid_price": "0.64",
                "last_trade_price": "0.65",
                "daily_base_token_volume": 10.0,
                "daily_quote_token_volume": 6.5,
                "daily_price_low": 0.5,
                "daily_price_high": 0.7,
                "daily_price_change": 0.05,
                "lifetime_quote_token_volume": 6.5,
                "lifetime_base_token_volume": 10.0,
                "open_interest": "10.0000",
                "status": "waiting-for-settlement",
                "outcome": 0
            }
        }
    }));
    wait_until_async(
        || async { !client.provides_bulk_position_coverage(bo_id) },
        Duration::from_secs(2),
    )
    .await;

    let recent_ms = now_ms - 60_000;
    let mut trade = trades_fixture["trades"][0].clone();
    trade["trade_id"] = json!(911_003);
    trade["trade_id_str"] = json!("911003");
    trade["market_id"] = json!(17_815);
    trade["market_symbol"] = json!("ETH-UPDOWN-15M-1797489900");

    let (own_side, other_side) = match fill_side {
        OrderSide::Buy => ("bid", "ask"),
        OrderSide::Sell => ("ask", "bid"),
    };

    trade[format!("{own_side}_account_id")] = json!(TEST_ACCOUNT_INDEX as i64);
    trade[format!("{other_side}_account_id")] = json!(999_999);
    trade[format!("{own_side}_id")] = json!(91_003);
    trade[format!("{own_side}_id_str")] = json!("91003");
    trade["size"] = json!("10.0000");
    trade["price"] = json!("0.65");
    trade["timestamp"] = json!(recent_ms);

    let mut order = http_order_fixture("91003", "91003", "filled", "10.0000");
    order["market_index"] = json!(17_815);
    order["market_kind"] = json!("bo");
    order["is_ask"] = json!(fill_side == OrderSide::Sell);
    order["side"] = json!(if fill_side == OrderSide::Sell {
        "sell"
    } else {
        "buy"
    });
    order["price"] = json!("0.65");
    order["initial_base_amount"] = json!("10.0000");
    order["remaining_base_amount"] = json!("0.0000");
    order["timestamp"] = json!(recent_ms);
    order["created_at"] = json!(recent_ms);
    order["updated_at"] = json!(recent_ms);

    *state.trades_response.lock().await = Some(json!({
        "code": 200,
        "next_cursor": null,
        "trades": [trade],
    }));
    *state.active_orders_response.lock().await = Some(json!({ "code": 200, "orders": [] }));
    *state.inactive_orders_response.lock().await = Some(http_orders_payload(&[order], None));

    let mass_status = client
        .generate_mass_status(lookback_mins)
        .await
        .unwrap()
        .expect("mass status should succeed");

    let order_ids: Vec<_> = mass_status.order_reports().keys().copied().collect();
    let trade_ids: Vec<_> = mass_status
        .fill_reports()
        .values()
        .flatten()
        .map(|fill| fill.trade_id)
        .collect();
    let positions: Vec<_> = mass_status
        .position_reports()
        .values()
        .flatten()
        .map(|report| (report.instrument_id, report.position_side, report.quantity))
        .collect();
    let expected_order_ids = at_venue.then(|| VenueOrderId::from("91003"));
    let expected_trade_ids = at_venue.then(|| TradeId::new("911003"));
    let expected_positions =
        at_venue.then(|| (bo_id, PositionSide::Long, Quantity::from("10.0000")));
    assert_eq!(order_ids, expected_order_ids.as_slice());
    assert_eq!(trade_ids, expected_trade_ids.as_slice());
    assert_eq!(positions, expected_positions.as_slice());

    client.disconnect().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_exec_binary_option_reconnect_during_fill_rest_ws_overlap_single_execution_and_position()
 {
    let (addr, state) = start_server().await;
    let events_fixture = load_json("http_binary_option_events.json");
    let trades_fixture = load_json("http_binary_option_trades.json");
    let now_ms = get_atomic_clock_realtime().get_time_ms() as i64;
    let active_event = build_active_bo_event_pair(&events_fixture, now_ms);

    {
        let mut queue = state.events_responses.lock().await;
        queue.push_back(json!({
            "code": 200,
            "next_cursor": 0,
            "events": [active_event.clone()],
        }));
        queue.push_back(json!({
            "code": 200,
            "next_cursor": 0,
            "events": [active_event],
        }));
    }

    *state.trades_response.lock().await = Some(json!({
        "code": 200,
        "next_cursor": "",
        "trades": [],
    }));
    *state.inactive_orders_response.lock().await = Some(json!({
        "code": 200,
        "next_cursor": "",
        "orders": [],
    }));

    let mut config = build_config(addr);
    config.binary_options = Some(LighterBinaryOptionsConfig::default());
    let (mut client, mut rx, mut data_rx, cache) = build_client_with_data_rx(config);
    client.connect().await.unwrap();
    push_usdc_balance(&state, &mut rx, "100.000000").await;

    let bo_id = InstrumentId::from("ETH-UPDOWN-15M-1797489900-17815-BO.LIGHTER");
    let inst = drain_published_instruments(&mut data_rx)
        .remove(&bo_id)
        .expect("binary option instrument published");
    cache.borrow_mut().add_instrument(inst).unwrap();

    // Establish initial empty bo_positions snapshot.
    state.push_frame(&json!({
        "type": "subscribed/account_all_positions",
        "channel": format!("account_all_positions:{TEST_ACCOUNT_INDEX}"),
        "positions": {},
        "bo_positions": {},
        "shares": [],
    }));
    await_bo_position_coverage(&client, Some(bo_id), true).await;

    // Submit a resting Sell 10 @ 0.65 (opening NO at 0.35 -> 3.50 USDC reserve).
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(bo_id)
        .client_order_id(ClientOrderId::from("BO-RECONN-FILL-1"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from("10.0000"))
        .price(Price::from("0.65"))
        .time_in_force(TimeInForce::Gtc)
        .build();
    let cloid = order.client_order_id();
    let order_init = order.init_event().clone();
    cache_order(&cache, order);
    client
        .submit_order(SubmitOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            bo_id,
            cloid,
            order_init,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::from_millis(now_ms as u64),
            None,
            None,
        ))
        .unwrap();
    let submitted = next_order_event(&mut rx, Duration::from_secs(2))
        .await
        .expect("expected Submitted");
    assert!(matches!(&submitted, OrderEventAny::Submitted(e) if e.client_order_id == cloid));
    cache.borrow_mut().update_order(&submitted).unwrap();
    await_send_tx_count(&state, 1).await;
    let tx_info = send_tx_info(&state.send_txs().await[0]);
    let cloid_idx = tx_info["ClientOrderIndex"].as_i64().unwrap();
    let voi_str = "88001";

    // Confirm acceptance on WS before disconnect.
    let mut open_order = http_order_fixture(voi_str, &cloid_idx.to_string(), "open", "0.0000");
    open_order["market_index"] = json!(17_815);
    open_order["market_kind"] = json!("bo");
    open_order["is_ask"] = json!(true);
    open_order["price"] = json!("0.65");
    open_order["initial_base_amount"] = json!("10.0000");
    open_order["remaining_base_amount"] = json!("10.0000");
    state.push_frame(&json!({
        "type": "update/account_all_orders",
        "channel": format!("account_all_orders:{TEST_ACCOUNT_INDEX}"),
        "orders": { "17815": [open_order.clone()] },
    }));
    let accepted = next_order_event(&mut rx, Duration::from_secs(2))
        .await
        .expect("expected Accepted");
    assert!(matches!(&accepted, OrderEventAny::Accepted(e) if e.client_order_id == cloid));
    cache.borrow_mut().update_order(&accepted).unwrap();

    // Prepare overlapping REST + WS fill (trade_id 912001) and filled order while reconnecting.
    let mut filled_order = open_order;
    filled_order["status"] = json!("filled");
    filled_order["filled_base_amount"] = json!("10.0000");
    filled_order["remaining_base_amount"] = json!("0.0000");
    *state.inactive_orders_response.lock().await = Some(http_orders_payload(&[filled_order], None));

    let mut bo_trade = trades_fixture["trades"][0].clone();
    bo_trade["trade_id"] = json!(912_001);
    bo_trade["trade_id_str"] = json!("912001");
    bo_trade["market_id"] = json!(17_815);
    bo_trade["market_symbol"] = json!("ETH-UPDOWN-15M-1797489900");
    bo_trade["market_kind"] = json!("bo");
    bo_trade["size"] = json!("10.0000");
    bo_trade["price"] = json!("0.65");
    bo_trade["ask_id"] = json!(88_001);
    bo_trade["ask_id_str"] = json!(voi_str);
    bo_trade["ask_client_id"] = json!(cloid_idx);
    bo_trade["ask_client_id_str"] = json!(cloid_idx.to_string());
    bo_trade["ask_account_id"] = json!(TEST_ACCOUNT_INDEX as i64);
    bo_trade["bid_account_id"] = json!(999_999);
    bo_trade["is_maker_ask"] = json!(true);
    bo_trade["maker_position_size_before"] = json!("0.0000");
    bo_trade["timestamp"] = json!(now_ms + 50);
    *state.trades_response.lock().await = Some(json!({
        "code": 200,
        "next_cursor": "",
        "trades": [bo_trade.clone()],
    }));

    // Force reconnect.
    let subs_before = state.subscribes().await.len();
    state.force_close_sockets();
    await_subscribe_count(&state, subs_before + 5).await;

    // After reconnect, WS delivers the same trade AND the updated NO position (0.35 -> Short YES 0.65).
    state.push_frame(&json!({
        "type": "update/account_all_trades",
        "channel": format!("account_all_trades:{TEST_ACCOUNT_INDEX}"),
        "trades": { "17815": [bo_trade] }
    }));
    state.push_frame(&json!({
        "type": "subscribed/account_all_positions",
        "channel": format!("account_all_positions:{TEST_ACCOUNT_INDEX}"),
        "positions": {},
        "bo_positions": {
            "17815": {
                "market_id": 17_815,
                "sign": -1,
                "size": "10.0000",
                "entry_quote": "3.500000",
                "avg_entry_price": "0.35"
            }
        },
        "shares": [],
    }));

    let filled = next_event_matching(&mut rx, Duration::from_secs(3), |ev| {
        matches!(
            ev,
            ExecutionEvent::Order(OrderEventAny::Filled(fill))
                if fill.client_order_id == cloid && fill.trade_id == TradeId::new("912001")
        )
    })
    .await
    .expect("expected single live OrderFilled after reconnect");

    let ExecutionEvent::Order(filled_event) = filled else {
        unreachable!();
    };

    cache.borrow_mut().update_order(&filled_event).unwrap();

    let pos_cmd = GeneratePositionStatusReports::new(
        UUID4::new(),
        UnixNanos::from_millis((now_ms + 100) as u64),
        Some(bo_id),
        None,
        None,
        None,
        None,
        None,
    );

    wait_until_async(
        || async {
            client
                .generate_position_status_reports(&pos_cmd)
                .await
                .is_ok_and(|reports| reports.iter().any(|r| r.instrument_id == bo_id))
        },
        Duration::from_secs(3),
    )
    .await;

    // Overlapping REST fill query must deduplicate trade 912001 (0 additional fills).
    let rest_fills = generate_fill_reports(
        &client,
        GenerateFillReports::new(
            UUID4::new(),
            UnixNanos::from_millis((now_ms + 100) as u64),
            Some(bo_id),
            None,
            None,
            None,
            None,
            None,
            None,
        ),
        true,
    )
    .await
    .unwrap();
    assert!(
        rest_fills.is_empty(),
        "overlapping REST fill must be deduplicated after WS delivery, was {rest_fills:?}",
    );

    // Position report reflects the exact Short YES 10 @ 0.65 (NO entry 0.35, entry_quote 3.50).
    let positions = client
        .generate_position_status_reports(&pos_cmd)
        .await
        .unwrap();
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].position_side, PositionSide::Short);
    assert_eq!(positions[0].quantity, Quantity::from("10.0000"));
    assert_eq!(positions[0].avg_px_open, Some(dec!(0.65)));

    client.disconnect().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_exec_binary_option_rest_queries_reconcile_collateral_amendments_and_closures() {
    let (addr, state) = start_server().await;
    let events_fixture = load_json("http_binary_option_events.json");
    let now_ms = get_atomic_clock_realtime().get_time_ms() as i64;
    let active_event = build_active_bo_event_pair(&events_fixture, now_ms);

    state.events_responses.lock().await.push_back(json!({
        "code": 200,
        "next_cursor": 0,
        "events": [active_event],
    }));
    *state.trades_response.lock().await = Some(json!({
        "code": 200,
        "next_cursor": "",
        "trades": [],
    }));
    *state.inactive_orders_response.lock().await = Some(json!({
        "code": 200,
        "next_cursor": "",
        "orders": [],
    }));

    let mut config = build_config(addr);
    config.binary_options = Some(LighterBinaryOptionsConfig::default());
    let (mut client, mut rx, mut data_rx, cache) = build_client_with_data_rx(config);
    client.connect().await.unwrap();
    push_usdc_balance(&state, &mut rx, "65.000000").await;

    let bo_id = InstrumentId::from("ETH-UPDOWN-15M-1797489900-17815-BO.LIGHTER");
    let inst = drain_published_instruments(&mut data_rx)
        .remove(&bo_id)
        .expect("binary option instrument published");
    cache.borrow_mut().add_instrument(inst).unwrap();

    // 1. Submit & confirm resting Buy 100 @ 0.65 (uses full 65 USDC).
    let order_1 = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(bo_id)
        .client_order_id(ClientOrderId::from("BO-REST-COLL-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("100.0000"))
        .price(Price::from("0.65"))
        .time_in_force(TimeInForce::Gtc)
        .build();
    let cloid_1 = order_1.client_order_id();
    let init_1 = order_1.init_event().clone();
    cache_order(&cache, order_1);
    client
        .submit_order(SubmitOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            bo_id,
            cloid_1,
            init_1,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::from_millis(now_ms as u64),
            None,
            None,
        ))
        .unwrap();
    assert!(matches!(
        next_order_event(&mut rx, Duration::from_secs(2)).await,
        Some(OrderEventAny::Submitted(e)) if e.client_order_id == cloid_1,
    ));
    await_send_tx_count(&state, 1).await;
    let cloid_1_idx = send_tx_info(&state.send_txs().await[0])["ClientOrderIndex"]
        .as_i64()
        .unwrap();
    let voi_1 = VenueOrderId::from("95001");

    let mut open_1 = http_order_fixture("95001", &cloid_1_idx.to_string(), "open", "0.0000");
    open_1["market_index"] = json!(17_815);
    open_1["market_kind"] = json!("bo");
    open_1["is_ask"] = json!(false);
    open_1["price"] = json!("0.65");
    open_1["initial_base_amount"] = json!("100.0000");
    open_1["remaining_base_amount"] = json!("100.0000");
    open_1["order_version"] = json!(1);
    state.push_frame(&json!({
        "type": "update/account_all_orders",
        "channel": format!("account_all_orders:{TEST_ACCOUNT_INDEX}"),
        "orders": { "17815": [open_1.clone()] },
    }));
    assert!(matches!(
        next_order_event(&mut rx, Duration::from_secs(2)).await,
        Some(OrderEventAny::Accepted(e)) if e.client_order_id == cloid_1,
    ));

    // 2. Missed WS amendment: query_order recovers amended terms 50 @ 0.50 (25 USDC -> frees 40 USDC).
    let mut amended_1 = open_1.clone();
    amended_1["price"] = json!("0.50");
    amended_1["initial_base_amount"] = json!("50.0000");
    amended_1["remaining_base_amount"] = json!("50.0000");
    amended_1["order_version"] = json!(2);
    *state.active_orders_response.lock().await = Some(json!({
        "code": 200,
        "orders": [amended_1],
    }));

    client
        .query_order(QueryOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            bo_id,
            cloid_1,
            Some(voi_1),
            UUID4::new(),
            UnixNanos::from_millis((now_ms + 10) as u64),
            None,
            None,
            None,
        ))
        .unwrap();

    let queried = next_event_matching(&mut rx, Duration::from_secs(3), |ev| {
        matches!(
            ev,
            ExecutionEvent::Report(ExecutionReport::Order(report))
                if report.venue_order_id == voi_1 && report.quantity == Quantity::from("50.0000")
        )
    })
    .await;

    assert!(
        queried.is_some(),
        "expected query_order report with amended terms"
    );

    // 40 USDC headroom now allows Buy 60 @ 0.60 (36 USDC; total 61 <= 65).
    let order_2 = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(bo_id)
        .client_order_id(ClientOrderId::from("BO-REST-COLL-2"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("60.0000"))
        .price(Price::from("0.60"))
        .time_in_force(TimeInForce::Gtc)
        .build();
    let cloid_2 = order_2.client_order_id();
    let init_2 = order_2.init_event().clone();
    cache_order(&cache, order_2);
    client
        .submit_order(SubmitOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            bo_id,
            cloid_2,
            init_2,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::from_millis((now_ms + 20) as u64),
            None,
            None,
        ))
        .unwrap();
    assert!(matches!(
        next_order_event(&mut rx, Duration::from_secs(2)).await,
        Some(OrderEventAny::Submitted(e)) if e.client_order_id == cloid_2,
    ));
    await_send_tx_count(&state, 2).await;
    let cloid_2_idx = send_tx_info(&state.send_txs().await[1])["ClientOrderIndex"]
        .as_i64()
        .unwrap();
    let voi_2 = VenueOrderId::from("95002");
    let mut open_2 = http_order_fixture("95002", &cloid_2_idx.to_string(), "open", "0.0000");
    open_2["market_index"] = json!(17_815);
    open_2["market_kind"] = json!("bo");
    open_2["is_ask"] = json!(false);
    open_2["price"] = json!("0.60");
    open_2["initial_base_amount"] = json!("60.0000");
    open_2["remaining_base_amount"] = json!("60.0000");
    open_2["order_version"] = json!(1);
    state.push_frame(&json!({
        "type": "update/account_all_orders",
        "channel": format!("account_all_orders:{TEST_ACCOUNT_INDEX}"),
        "orders": { "17815": [open_2] },
    }));
    assert!(matches!(
        next_order_event(&mut rx, Duration::from_secs(2)).await,
        Some(OrderEventAny::Accepted(e))
            if e.client_order_id == cloid_2 && e.venue_order_id == voi_2,
    ));

    // 3. Missed WS closure on order_1: generate_order_status_reports recovers canceled order_1, freeing 25 USDC.
    let mut canceled_1 = open_1;
    canceled_1["status"] = json!("canceled");
    canceled_1["remaining_base_amount"] = json!("0.0000");
    canceled_1["order_version"] = json!(3);
    *state.active_orders_response.lock().await = Some(json!({
        "code": 200,
        "orders": [],
    }));
    *state.inactive_orders_response.lock().await = Some(http_orders_payload(&[canceled_1], None));

    let reports = generate_order_status_reports(
        &client,
        &GenerateOrderStatusReports::new(
            UUID4::new(),
            UnixNanos::from_millis((now_ms + 30) as u64),
            false,
            Some(bo_id),
            None,
            None,
            None,
            None,
            None,
        ),
        true,
    )
    .await
    .unwrap();
    assert!(
        reports
            .iter()
            .any(|r| r.venue_order_id == voi_1 && r.order_status == OrderStatus::Canceled),
    );

    // With order_1's 25 USDC released (only order_2's 36 USDC remains), Buy 40 @ 0.60 (24 USDC; total 60 <= 65) succeeds.
    let order_3 = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(bo_id)
        .client_order_id(ClientOrderId::from("BO-REST-COLL-3"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("40.0000"))
        .price(Price::from("0.60"))
        .time_in_force(TimeInForce::Gtc)
        .build();
    let cloid_3 = order_3.client_order_id();
    let init_3 = order_3.init_event().clone();
    cache_order(&cache, order_3);
    client
        .submit_order(SubmitOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            bo_id,
            cloid_3,
            init_3,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::from_millis((now_ms + 40) as u64),
            None,
            None,
        ))
        .unwrap();
    assert!(matches!(
        next_order_event(&mut rx, Duration::from_secs(2)).await,
        Some(OrderEventAny::Submitted(e)) if e.client_order_id == cloid_3,
    ));
    await_send_tx_count(&state, 3).await;

    // 4. Missed WS closure on order_2: single-order generate_order_status_report recovers canceled
    // order_2, freeing 36 USDC so a 40 USDC order_4 (24 + 40 = 64 <= 65) succeeds.
    let mut canceled_2 =
        http_order_fixture("95002", &cloid_2_idx.to_string(), "canceled", "0.0000");
    canceled_2["market_index"] = json!(17_815);
    canceled_2["market_kind"] = json!("bo");
    canceled_2["is_ask"] = json!(false);
    canceled_2["price"] = json!("0.60");
    canceled_2["initial_base_amount"] = json!("60.0000");
    canceled_2["remaining_base_amount"] = json!("0.0000");
    canceled_2["order_version"] = json!(2);
    *state.active_orders_response.lock().await = Some(json!({ "code": 200, "orders": [] }));
    *state.inactive_orders_response.lock().await = Some(http_orders_payload(&[canceled_2], None));

    let single_report = client
        .generate_order_status_report(&GenerateOrderStatusReport::new(
            UUID4::new(),
            UnixNanos::from_millis((now_ms + 45) as u64),
            Some(bo_id),
            Some(cloid_2),
            Some(voi_2),
            None,
            None,
            None,
        ))
        .await
        .unwrap()
        .expect("expected single OrderStatusReport for canceled order_2");
    assert_eq!(single_report.order_status, OrderStatus::Canceled);

    let order_4 = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(bo_id)
        .client_order_id(ClientOrderId::from("BO-REST-COLL-4"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("100.0000"))
        .price(Price::from("0.40"))
        .time_in_force(TimeInForce::Gtc)
        .build();
    let cloid_4 = order_4.client_order_id();
    let init_4 = order_4.init_event().clone();
    cache_order(&cache, order_4);
    client
        .submit_order(SubmitOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            bo_id,
            cloid_4,
            init_4,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::from_millis((now_ms + 50) as u64),
            None,
            None,
        ))
        .unwrap();
    let order_4_ev = next_order_event(&mut rx, Duration::from_secs(2)).await;
    assert!(
        matches!(&order_4_ev, Some(OrderEventAny::Submitted(e)) if e.client_order_id == cloid_4),
        "expected order_4 Submitted after single-order REST collateral release, was {order_4_ev:?}",
    );
    await_send_tx_count(&state, 4).await;

    // 5. Historical inactive REST row reusing order_3's client_order_index on the same market must
    // NOT release unbound local order_3's reserve or mark its local key terminal; a subsequent
    // bulk active-order sweep still matches unbound local order_3 without double-counting.
    let cloid_3_idx = send_tx_info(&state.send_txs().await[2])["ClientOrderIndex"]
        .as_i64()
        .unwrap();
    let mut old_inactive_3 =
        http_order_fixture("888888", &cloid_3_idx.to_string(), "canceled", "0.0000");
    old_inactive_3["market_index"] = json!(17_815);
    old_inactive_3["market_kind"] = json!("bo");
    old_inactive_3["is_ask"] = json!(false);
    old_inactive_3["price"] = json!("0.60");
    old_inactive_3["initial_base_amount"] = json!("40.0000");
    old_inactive_3["remaining_base_amount"] = json!("0.0000");
    *state.active_orders_response.lock().await = Some(json!({ "code": 200, "orders": [] }));
    *state.inactive_orders_response.lock().await =
        Some(http_orders_payload(&[old_inactive_3], None));
    let _ = generate_order_status_reports(
        &client,
        &GenerateOrderStatusReports::new(
            UUID4::new(),
            UnixNanos::from_millis((now_ms + 53) as u64),
            false,
            Some(bo_id),
            None,
            None,
            None,
            None,
            None,
        ),
        true,
    )
    .await
    .unwrap();

    // A targeted single-order REST query supplying unbound cloid_3 alongside the old terminal
    // venue_order_id (888888) with the same client_order_index must also leave order_3 reserved.
    let _ = client
        .generate_order_status_report(&GenerateOrderStatusReport::new(
            UUID4::new(),
            UnixNanos::from_millis((now_ms + 53) as u64),
            Some(bo_id),
            Some(cloid_3),
            Some(VenueOrderId::from("888888")),
            None,
            None,
            None,
        ))
        .await
        .unwrap();

    // Verify order_3 (24 USDC) + order_4 (40 USDC) = 64 USDC are still reserved (a 2 USDC buy is denied: 66 > 65).
    let order_guard = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(bo_id)
        .client_order_id(ClientOrderId::from("BO-REST-COLL-INACTIVE-GUARD"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("20.0000"))
        .price(Price::from("0.10"))
        .time_in_force(TimeInForce::Gtc)
        .build();
    let cloid_guard = order_guard.client_order_id();
    let init_guard = order_guard.init_event().clone();
    cache_order(&cache, order_guard);
    client
        .submit_order(SubmitOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            bo_id,
            cloid_guard,
            init_guard,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::from_millis((now_ms + 54) as u64),
            None,
            None,
        ))
        .unwrap();
    let guard_ev = next_order_event(&mut rx, Duration::from_secs(2)).await;
    assert!(
        matches!(&guard_ev, Some(OrderEventAny::Denied(e)) if e.client_order_id == cloid_guard),
        "historical inactive row with reused client_order_index must not release unbound order_3: {guard_ev:?}",
    );

    let mut active_3 = http_order_fixture("95003", &cloid_3_idx.to_string(), "open", "0.0000");
    active_3["market_index"] = json!(17_815);
    active_3["market_kind"] = json!("bo");
    active_3["is_ask"] = json!(false);
    active_3["price"] = json!("0.60");
    active_3["initial_base_amount"] = json!("40.0000");
    active_3["remaining_base_amount"] = json!("40.0000");
    active_3["order_version"] = json!(1);
    *state.active_orders_response.lock().await =
        Some(json!({ "code": 200, "orders": [active_3.clone()] }));
    *state.inactive_orders_response.lock().await = Some(http_orders_payload(&[], None));

    let _ = generate_order_status_reports(
        &client,
        &GenerateOrderStatusReports::new(
            UUID4::new(),
            UnixNanos::from_millis((now_ms + 55) as u64),
            true,
            Some(bo_id),
            None,
            None,
            None,
            None,
            None,
        ),
        true,
    )
    .await
    .unwrap();
    // order_3 (24 USDC) + order_4 (40 USDC) = 64 USDC (no duplicate External reserve for order_3),
    // so querying external order 95999 (1 USDC -> total 65) + clear_external_orders leaves 1 USDC free
    // for a 1 USDC order_5 (would be denied if order_3 double-reserved or if 95999 leaked as Local).
    let mut external_order = http_order_fixture("95999", "777777", "open", "0.0000");
    external_order["market_index"] = json!(17_815);
    external_order["market_kind"] = json!("bo");
    external_order["is_ask"] = json!(false);
    external_order["price"] = json!("0.10");
    external_order["initial_base_amount"] = json!("10.0000");
    external_order["remaining_base_amount"] = json!("10.0000");
    *state.active_orders_response.lock().await =
        Some(json!({ "code": 200, "orders": [external_order.clone()] }));
    let _ = client
        .generate_order_status_report(&GenerateOrderStatusReport::new(
            UUID4::new(),
            UnixNanos::from_millis((now_ms + 60) as u64),
            Some(bo_id),
            None,
            Some(VenueOrderId::from("95999")),
            None,
            None,
            None,
        ))
        .await
        .unwrap();

    // While external 95999 (1 USDC) is held (total 65), a 1 USDC buy is denied (66 > 65).
    let order_5_denied = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(bo_id)
        .client_order_id(ClientOrderId::from("BO-REST-COLL-5-DENY"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.0000"))
        .price(Price::from("0.10"))
        .time_in_force(TimeInForce::Gtc)
        .build();
    let cloid_5_deny = order_5_denied.client_order_id();
    let init_5_deny = order_5_denied.init_event().clone();
    cache_order(&cache, order_5_denied);
    client
        .submit_order(SubmitOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            bo_id,
            cloid_5_deny,
            init_5_deny,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::from_millis((now_ms + 62) as u64),
            None,
            None,
        ))
        .unwrap();
    let deny_5_ev = next_order_event(&mut rx, Duration::from_secs(2)).await;
    assert!(
        matches!(&deny_5_ev, Some(OrderEventAny::Denied(e)) if e.client_order_id == cloid_5_deny),
        "expected external 95999 reserve to block 1 USDC order, was {deny_5_ev:?}",
    );

    // Canceling external order 95999 via WS drops its 1 USDC reserve and admits a 1 USDC buy
    // (64 + 1 = 65 <= 65, proving unbound order_3 did not double-reserve).
    let mut external_canceled = external_order;
    external_canceled["status"] = json!("canceled");
    external_canceled["remaining_base_amount"] = json!("0.0000");
    state.push_frame(&json!({
        "type": "update/account_all_orders",
        "channel": format!("account_all_orders:{TEST_ACCOUNT_INDEX}"),
        "orders": { "17815": [external_canceled] }
    }));
    next_event_matching(&mut rx, Duration::from_secs(2), |ev| {
        matches!(
            ev,
            ExecutionEvent::Report(ExecutionReport::Order(r))
                if r.venue_order_id == VenueOrderId::from("95999")
                    && r.order_status == OrderStatus::Canceled
        )
    })
    .await
    .expect("expected canceled OrderStatusReport for external 95999");

    // Flush a follow-up WS balance frame so sync_binary_option_order_collateral finishes
    // releasing external order 95999 before submitting the 1 USDC buy
    push_usdc_balance(&state, &mut rx, "65.000000").await;

    let order_5_ok = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(bo_id)
        .client_order_id(ClientOrderId::from("BO-REST-COLL-5-OK"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.0000"))
        .price(Price::from("0.10"))
        .time_in_force(TimeInForce::Gtc)
        .build();
    let cloid_5_ok = order_5_ok.client_order_id();
    let init_5_ok = order_5_ok.init_event().clone();
    cache_order(&cache, order_5_ok);
    client
        .submit_order(SubmitOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            bo_id,
            cloid_5_ok,
            init_5_ok,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::from_millis((now_ms + 65) as u64),
            None,
            None,
        ))
        .unwrap();
    let ok_5_ev = next_order_event(&mut rx, Duration::from_secs(2)).await;
    assert!(
        matches!(&ok_5_ev, Some(OrderEventAny::Submitted(e)) if e.client_order_id == cloid_5_ok),
        "expected 1 USDC order admitted after clear_external_orders, was {ok_5_ev:?}",
    );
    await_send_tx_count(&state, 5).await;

    client.disconnect().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_exec_binary_option_reconnect_snapshot_prunes_expired_resting_and_preserves_delayed_taker()
 {
    let (addr, state) = start_server().await;
    let events_fixture = load_json("http_binary_option_events.json");
    let now_ms = get_atomic_clock_realtime().get_time_ms() as i64;
    let mut active_event = build_active_bo_event_pair(&events_fixture, now_ms);
    active_event["metadata"]["ActiveDelay"] = json!("news");

    {
        let mut queue = state.events_responses.lock().await;
        queue.push_back(json!({
            "code": 200,
            "next_cursor": 0,
            "events": [active_event.clone()],
        }));
        queue.push_back(json!({
            "code": 200,
            "next_cursor": 0,
            "events": [active_event],
        }));
    }

    *state.trades_response.lock().await = Some(json!({
        "code": 200,
        "next_cursor": "",
        "trades": [],
    }));
    *state.inactive_orders_response.lock().await = Some(json!({
        "code": 200,
        "next_cursor": "",
        "orders": [],
    }));

    let mut config = build_config(addr);
    config.binary_options = Some(LighterBinaryOptionsConfig::default());
    let (mut client, mut rx, mut data_rx, cache) = build_client_with_data_rx(config);
    client.connect().await.unwrap();
    push_usdc_balance(&state, &mut rx, "100.000000").await;

    let bo_id = InstrumentId::from("ETH-UPDOWN-15M-1797489900-17815-BO.LIGHTER");
    let inst = drain_published_instruments(&mut data_rx)
        .remove(&bo_id)
        .expect("binary option instrument published");
    cache.borrow_mut().add_instrument(inst).unwrap();

    // 1. Submit & confirm resting PostOnly Buy 100 @ 0.60 (60 USDC reserve).
    let resting = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(bo_id)
        .client_order_id(ClientOrderId::from("BO-PRUNE-REST-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("100.0000"))
        .price(Price::from("0.60"))
        .post_only(true)
        .time_in_force(TimeInForce::Gtc)
        .build();
    let resting_id = resting.client_order_id();
    let resting_init = resting.init_event().clone();
    cache_order(&cache, resting);
    client
        .submit_order(SubmitOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            bo_id,
            resting_id,
            resting_init,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::from_millis(now_ms as u64),
            None,
            None,
        ))
        .unwrap();
    assert!(matches!(
        next_order_event(&mut rx, Duration::from_secs(2)).await,
        Some(OrderEventAny::Submitted(e)) if e.client_order_id == resting_id,
    ));
    await_send_tx_count(&state, 1).await;
    let resting_idx = send_tx_info(&state.send_txs().await[0])["ClientOrderIndex"]
        .as_i64()
        .unwrap();

    let mut open_resting = http_order_fixture("96001", &resting_idx.to_string(), "open", "0.0000");
    open_resting["market_index"] = json!(17_815);
    open_resting["market_kind"] = json!("bo");
    open_resting["is_ask"] = json!(false);
    open_resting["price"] = json!("0.60");
    open_resting["initial_base_amount"] = json!("100.0000");
    open_resting["remaining_base_amount"] = json!("100.0000");
    state.push_frame(&json!({
        "type": "update/account_all_orders",
        "channel": format!("account_all_orders:{TEST_ACCOUNT_INDEX}"),
        "orders": { "17815": [open_resting] },
    }));
    assert!(matches!(
        next_order_event(&mut rx, Duration::from_secs(2)).await,
        Some(OrderEventAny::Accepted(e)) if e.client_order_id == resting_id,
    ));

    // 2. Submit delayed IOC taker Buy 50 @ 0.60 (30 USDC reserve; total 90 <= 100).
    // Advance mock nextNonce past both submissions so reconnect nonce refresh succeeds cleanly.
    state
        .next_nonce
        .store(TEST_NEXT_NONCE + 2, Ordering::Release);
    let taker = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(bo_id)
        .client_order_id(ClientOrderId::from("BO-PRUNE-TAKER-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("50.0000"))
        .price(Price::from("0.60"))
        .time_in_force(TimeInForce::Ioc)
        .build();
    let taker_id = taker.client_order_id();
    let taker_init = taker.init_event().clone();
    cache_order(&cache, taker);

    *state.next_send_tx_ack.lock().await = Some(json!({
        "type": "jsonapi/sendtx",
        "code": 200,
        "predicted_execution_time_ms": now_ms + 30_000,
    }));
    client
        .submit_order(SubmitOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            bo_id,
            taker_id,
            taker_init,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::from_millis((now_ms + 5) as u64),
            None,
            None,
        ))
        .unwrap();
    assert!(matches!(
        next_order_event(&mut rx, Duration::from_secs(2)).await,
        Some(OrderEventAny::Submitted(e)) if e.client_order_id == taker_id,
    ));
    await_send_tx_count(&state, 2).await;

    // Push a follow-up WS balance frame so the delayed taker ACK is processed before disconnect
    push_usdc_balance(&state, &mut rx, "100.000000").await;

    // 3. Reconnect: subscribed/account_all_orders is empty (resting order 96001 expired while disconnected).
    let subs_before = state.subscribes().await.len();
    state.force_close_sockets();
    await_subscribe_count(&state, subs_before * 2).await;

    // Wait for the reconnect's initial empty user_stats/account_all_assets snapshot to land
    // before pushing the restored 100 USDC balance so it cannot overwrite the test balance.
    next_event_matching(&mut rx, Duration::from_secs(2), |ev| {
        matches!(ev, ExecutionEvent::Account(_))
    })
    .await
    .expect("expected reconnect initial AccountState");

    state.push_frame(&json!({
        "type": "subscribed/account_all_positions",
        "channel": format!("account_all_positions:{TEST_ACCOUNT_INDEX}"),
        "positions": {},
        "bo_positions": {},
        "shares": [],
    }));
    push_usdc_balance(&state, &mut rx, "100.000000").await;

    // 4a. Buy 100 @ 0.75 (75 USDC) must be DENIED (30 USDC delayed taker reserve + 75 = 105 > 100).
    let denied_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(bo_id)
        .client_order_id(ClientOrderId::from("BO-PRUNE-DENY-75"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("100.0000"))
        .price(Price::from("0.75"))
        .post_only(true)
        .time_in_force(TimeInForce::Gtc)
        .build();
    let denied_id = denied_order.client_order_id();
    let denied_init = denied_order.init_event().clone();
    cache_order(&cache, denied_order);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);

    let denied_ev = loop {
        client
            .submit_order(SubmitOrder::new(
                trader_id(),
                Some(client_id()),
                strategy_id(),
                bo_id,
                denied_id,
                denied_init.clone(),
                None,
                None,
                None,
                UUID4::new(),
                UnixNanos::from_millis((now_ms + 50) as u64),
                None,
                None,
            ))
            .unwrap();
        let ev = next_order_event(&mut rx, Duration::from_secs(2)).await;
        match &ev {
            Some(OrderEventAny::Denied(e))
                if e.client_order_id == denied_id
                    && e.reason.as_str().contains("nonce refresh")
                    && tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            _ => break ev,
        }
    };

    assert!(
        matches!(&denied_ev, Some(OrderEventAny::Denied(e)) if e.client_order_id == denied_id
            && e.reason.as_str().contains("insufficient Lighter USDC collateral")),
        "delayed taker reserve (30 USDC) must block 75 USDC order, was {denied_ev:?}",
    );

    // 4b. Buy 100 @ 0.70 (70 USDC) must be ADMITTED (30 USDC delayed taker + 70 = 100 <= 100;
    // proves the expired 60 USDC resting reserve WAS pruned by subscribed/account_all_orders).
    let admitted_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(bo_id)
        .client_order_id(ClientOrderId::from("BO-PRUNE-ADMIT-70"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("100.0000"))
        .price(Price::from("0.70"))
        .post_only(true)
        .time_in_force(TimeInForce::Gtc)
        .build();
    let admitted_id = admitted_order.client_order_id();
    let admitted_init = admitted_order.init_event().clone();
    cache_order(&cache, admitted_order);
    client
        .submit_order(SubmitOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            bo_id,
            admitted_id,
            admitted_init,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::from_millis((now_ms + 60) as u64),
            None,
            None,
        ))
        .unwrap();
    let admitted_ev = next_order_event(&mut rx, Duration::from_secs(2)).await;
    assert!(
        matches!(&admitted_ev, Some(OrderEventAny::Submitted(e)) if e.client_order_id == admitted_id),
        "pruned expired resting reserve must admit 70 USDC order, was {admitted_ev:?}",
    );
    await_send_tx_count(&state, 3).await;

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_exec_binary_option_unbounded_startup_active_flat_and_late_discovery_withheld() {
    let (addr, state) = start_server().await;
    let events_fixture = load_json("http_binary_option_events.json");
    let trades_fixture = load_json("http_binary_option_trades.json");
    let now_ms = get_atomic_clock_realtime().get_time_ms() as i64;

    // Active BO market 17815 discovered during connect; settled BO market 4332 only appears later
    // during mass status trade pagination (simulating page-6+ late discovery not yet in node cache).
    let mut active_event = events_fixture["events"][1].clone();
    active_event["end_at"] = json!(now_ms + 3_600_000);
    active_event["order_books"][0]["status"] = json!("active");
    active_event["order_books"][0]["end_timestamp"] = json!(now_ms + 3_600_000);

    let mut late_active_event = events_fixture["events"][0].clone();
    late_active_event["end_at"] = json!(now_ms + 3_600_000);
    late_active_event["order_books"][0]["status"] = json!("active");
    late_active_event["order_books"][0]["end_timestamp"] = json!(now_ms + 3_600_000);
    late_active_event["order_books"][1]["status"] = json!("active");
    late_active_event["order_books"][1]["end_timestamp"] = json!(now_ms + 3_600_000);

    {
        let mut queue = state.events_responses.lock().await;
        // 1. Bootstrap discovery (active=true)
        queue.push_back(json!({"code": 200, "next_cursor": 0, "events": [active_event]}));
        // 2. Late recovery during mass status for market 4332
        queue.push_back(json!({"code": 200, "next_cursor": 0, "events": [late_active_event]}));
    }

    *state.trades_response.lock().await = Some(json!({
        "code": 200,
        "next_cursor": "",
        "trades": [],
    }));
    *state.active_orders_response.lock().await = Some(json!({ "code": 200, "orders": [] }));
    *state.inactive_orders_response.lock().await = Some(http_orders_payload(&[], None));

    let mut config = build_config(addr);
    config.binary_options = Some(LighterBinaryOptionsConfig::default());
    let (mut client, mut rx, mut data_rx, cache) = build_client_with_data_rx(config);
    client.connect().await.unwrap();
    let mut published = drain_published_instruments(&mut data_rx);

    let active_bo = InstrumentId::from("ETH-UPDOWN-15M-1797489900-17815-BO.LIGHTER");
    let late_bo = InstrumentId::from("EXAMPLE-B-4332-BO.LIGHTER");
    let active_bo_inst = published
        .remove(&active_bo)
        .expect("active BO instrument published");
    assert!(!published.contains_key(&late_bo));
    cache.borrow_mut().add_instrument(active_bo_inst).unwrap();

    // Push authoritative empty bo_positions snapshot so active_bo is authoritatively Flat.
    state.push_frame(&json!({
        "type": "subscribed/account_all_positions",
        "channel": format!("account_all_positions:{TEST_ACCOUNT_INDEX}"),
        "positions": {},
        "bo_positions": {},
        "shares": [],
    }));
    await_bo_position_coverage(&client, Some(active_bo), true).await;

    // Retained history has ONLY a closing sell for active_bo (opening buy omitted), plus a fill
    // on late-discovered BO 4332 whose definition is not yet in core.cache().
    let recent_ms = now_ms - 60_000;
    let mut closing_sell = trades_fixture["trades"][0].clone();
    closing_sell["trade_id"] = json!(920_001);
    closing_sell["trade_id_str"] = json!("920001");
    closing_sell["market_id"] = json!(17_815);
    closing_sell["market_symbol"] = json!("ETH-UPDOWN-15M-1797489900");
    closing_sell["market_kind"] = json!("bo");
    closing_sell["size"] = json!("10.0000");
    closing_sell["price"] = json!("0.65");
    closing_sell["ask_account_id"] = json!(TEST_ACCOUNT_INDEX as i64);
    closing_sell["bid_account_id"] = json!(999_999);
    closing_sell["ask_id"] = json!(92_001);
    closing_sell["ask_id_str"] = json!("92001");
    closing_sell["timestamp"] = json!(recent_ms);

    let mut late_trade = trades_fixture["trades"][0].clone();
    late_trade["trade_id"] = json!(920_002);
    late_trade["trade_id_str"] = json!("920002");
    late_trade["market_id"] = json!(4332);
    late_trade["market_symbol"] = json!("EXAMPLE-B");
    late_trade["market_kind"] = json!("bo");
    late_trade["size"] = json!("5.000");
    late_trade["price"] = json!("0.425");
    late_trade["bid_account_id"] = json!(TEST_ACCOUNT_INDEX as i64);
    late_trade["ask_account_id"] = json!(999_999);
    late_trade["bid_id"] = json!(92_002);
    late_trade["bid_id_str"] = json!("92002");
    late_trade["timestamp"] = json!(recent_ms);

    *state.trades_response.lock().await = Some(json!({
        "code": 200,
        "next_cursor": "",
        "trades": [closing_sell.clone(), late_trade],
    }));

    // 1. Unbounded startup carries an explicit Flat for active_bo (preventing closing_sell from
    // reopening a phantom short), while withholding late-discovered 4332 and marking incomplete.
    let mass_with_late = client
        .generate_mass_status(None)
        .await
        .unwrap()
        .expect("expected unbounded mass status");

    assert!(!mass_with_late.reports_complete());
    assert!(drain_published_instruments(&mut data_rx).contains_key(&late_bo));

    let fill_instruments: AHashSet<InstrumentId> = mass_with_late
        .fill_reports()
        .values()
        .flatten()
        .map(|f| f.instrument_id)
        .collect();
    assert_eq!(fill_instruments, AHashSet::from([active_bo]));

    let position_reports = mass_with_late.position_reports();
    let active_pos = position_reports
        .get(&active_bo)
        .expect("unbounded startup must include explicit Flat for covered active BO");
    assert_eq!(active_pos.len(), 1);
    assert_eq!(active_pos[0].position_side, PositionSide::Flat);
    assert!(active_pos[0].quantity.is_zero());
    assert!(position_reports.get(&late_bo).is_none());

    // 2. When BO snapshot coverage is invalidated (uncovered), unbounded startup withholds
    // active_bo's unmatched closing sell and marks incomplete so fresh cache stays safe.
    state.push_frame(&json!({
        "type": "update/account_all_positions",
        "channel": format!("account_all_positions:{TEST_ACCOUNT_INDEX}"),
        "positions": {},
        "bo_positions": {"17815": {"market_id": 17_815, "sign": 0, "size": "1"}},
        "shares": [],
    }));
    await_bo_position_coverage(&client, Some(active_bo), false).await;

    *state.trades_response.lock().await = Some(json!({
        "code": 200,
        "next_cursor": "",
        "trades": [closing_sell],
    }));

    let mass_uncovered = client
        .generate_mass_status(None)
        .await
        .unwrap()
        .expect("expected unbounded mass status with uncovered BO");
    assert!(!mass_uncovered.reports_complete());
    assert!(mass_uncovered.fill_reports().is_empty());
    assert!(mass_uncovered.position_reports().get(&active_bo).is_none());

    // Bounded startup on an uncovered active BO must also keep partially-filled expired tracked
    // orders inside mass_status rather than publishing OrderWithFills directly.
    push_usdc_balance(&state, &mut rx, "100.000000").await;
    let uncovered_order_obj = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(active_bo)
        .client_order_id(ClientOrderId::from("BO-UNCOVERED-BUNDLE-GUARD"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from("15.0000"))
        .price(Price::from("0.65"))
        .time_in_force(TimeInForce::Gtc)
        .build();
    let uncovered_cloid = uncovered_order_obj.client_order_id();
    let uncovered_init = uncovered_order_obj.init_event().clone();
    cache_order(&cache, uncovered_order_obj);
    client
        .submit_order(SubmitOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            active_bo,
            uncovered_cloid,
            uncovered_init,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::from_millis((now_ms + 5) as u64),
            None,
            None,
        ))
        .unwrap();
    assert!(matches!(
        next_order_event(&mut rx, Duration::from_secs(2)).await,
        Some(OrderEventAny::Submitted(e)) if e.client_order_id == uncovered_cloid,
    ));
    await_send_tx_count(&state, 1).await;
    let uncovered_tx_info = send_tx_info(&state.send_txs().await[0]);
    let uncovered_idx = uncovered_tx_info["ClientOrderIndex"].as_i64().unwrap();
    let uncovered_nonce = uncovered_tx_info["Nonce"].as_i64().unwrap();
    let mut open_uncovered =
        http_order_fixture("92001", &uncovered_idx.to_string(), "open", "0.0000");
    open_uncovered["nonce"] = json!(uncovered_nonce);
    open_uncovered["market_index"] = json!(17_815);
    open_uncovered["market_kind"] = json!("bo");
    open_uncovered["is_ask"] = json!(true);
    open_uncovered["side"] = json!("sell");
    open_uncovered["price"] = json!("0.65");
    open_uncovered["initial_base_amount"] = json!("15.0000");
    open_uncovered["remaining_base_amount"] = json!("15.0000");
    state.push_frame(&json!({
        "channel": format!("account_all_orders:{}", TEST_ACCOUNT_INDEX),
        "type": "update/account_all_orders",
        "orders": { "17815": [open_uncovered] },
    }));
    assert!(matches!(
        next_order_event(&mut rx, Duration::from_secs(2)).await,
        Some(OrderEventAny::Accepted(e))
            if e.client_order_id == uncovered_cloid && e.venue_order_id == VenueOrderId::from("92001"),
    ));
    let mut uncovered_order = http_order_fixture(
        "92001",
        &uncovered_idx.to_string(),
        "canceled-expired",
        "10.0000",
    );
    uncovered_order["nonce"] = json!(uncovered_nonce);
    uncovered_order["market_index"] = json!(17_815);
    uncovered_order["market_kind"] = json!("bo");
    uncovered_order["is_ask"] = json!(true);
    uncovered_order["side"] = json!("sell");
    uncovered_order["price"] = json!("0.65");
    uncovered_order["initial_base_amount"] = json!("15.0000");
    uncovered_order["remaining_base_amount"] = json!("0.0000");
    uncovered_order["timestamp"] = json!(recent_ms - 5_000);
    uncovered_order["created_at"] = json!(recent_ms - 5_000);
    uncovered_order["updated_at"] = json!(recent_ms - 5_000);
    *state.inactive_orders_response.lock().await =
        Some(http_orders_payload(&[uncovered_order], None));

    while rx.try_recv().is_ok() {}

    let mass_uncovered_bounded = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .expect("expected bounded mass status with uncovered active BO");
    assert!(!mass_uncovered_bounded.reports_complete());
    let uncovered_orders = mass_uncovered_bounded.order_reports();
    let uncovered_report = uncovered_orders.get(&VenueOrderId::from("92001")).expect(
        "uncovered active BO order must remain in mass_status instead of emitting OrderWithFills",
    );
    assert_eq!(uncovered_report.client_order_id, Some(uncovered_cloid));

    let mut leaked_uncovered_bundles = Vec::new();

    while let Ok(ev) = rx.try_recv() {
        if matches!(
            ev,
            ExecutionEvent::Report(ExecutionReport::OrderWithFills(_, _))
        ) {
            leaked_uncovered_bundles.push(ev);
        }
    }

    assert!(
        leaked_uncovered_bundles.is_empty(),
        "bounded startup must not publish OrderWithFills for uncovered active BO: {leaked_uncovered_bundles:?}",
    );
    *state.inactive_orders_response.lock().await = Some(http_orders_payload(&[], None));

    // 3. If active_bo has a cached open position snapshot and transitions to Settled via
    // market_stats BEFORE any account settlement receipt arrives, unbounded startup must
    // invalidate the stale open position and withhold its fills.
    state.push_frame(&json!({
        "type": "subscribed/account_all_positions",
        "channel": format!("account_all_positions:{TEST_ACCOUNT_INDEX}"),
        "positions": {},
        "bo_positions": {
            "17815": {
                "market_id": 17_815,
                "sign": 1,
                "size": "10.0000",
                "entry_quote": "6.500000",
                "avg_entry_price": "0.65"
            }
        },
        "shares": [],
    }));
    wait_until_async(
        || async {
            client
                .generate_position_status_reports(&GeneratePositionStatusReports::new(
                    UUID4::new(),
                    UnixNanos::default(),
                    Some(active_bo),
                    None,
                    None,
                    None,
                    None,
                    None,
                ))
                .await
                .is_ok_and(|reports| reports.iter().any(|r| r.instrument_id == active_bo))
        },
        Duration::from_secs(2),
    )
    .await;

    state.push_frame(&json!({
        "type": "update/bo_market_stats",
        "channel": "bo_market_stats:all",
        "timestamp": now_ms as u64,
        "bo_market_stats": {
            "17815": {
                "symbol": "ETH-UPDOWN-15M-1797489900",
                "market_id": 17_815,
                "mid_price": "1.00",
                "best_ask_price": "1.00",
                "best_bid_price": "1.00",
                "last_trade_price": "0.65",
                "daily_base_token_volume": 10.0,
                "daily_quote_token_volume": 6.5,
                "daily_price_low": 0.5,
                "daily_price_high": 1.0,
                "daily_price_change": 0.35,
                "lifetime_quote_token_volume": 6.5,
                "lifetime_base_token_volume": 10.0,
                "open_interest": "0.0000",
                "status": "settled",
                "outcome": 2
            }
        }
    }));
    wait_until_async(
        || async { !client.provides_bulk_position_coverage(active_bo) },
        Duration::from_secs(2),
    )
    .await;

    let mass_settled_no_receipt = client
        .generate_mass_status(None)
        .await
        .unwrap()
        .expect("expected unbounded mass status after Settled market_stats");
    assert!(
        mass_settled_no_receipt
            .position_reports()
            .get(&active_bo)
            .is_none()
    );
    assert!(mass_settled_no_receipt.fill_reports().is_empty());

    client.disconnect().await.unwrap();
}
