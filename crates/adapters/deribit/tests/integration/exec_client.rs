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

//! Integration tests for `DeribitExecutionClient`.
//!
//! These tests verify execution client operations including connection,
//! authentication, and event handling.

use std::{
    cell::RefCell,
    collections::HashMap,
    net::SocketAddr,
    path::PathBuf,
    rc::Rc,
    str::FromStr,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Router,
    extract::{
        State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::StatusCode,
    response::{IntoResponse, Json, Response},
    routing::{get, post},
};
use nautilus_common::{
    actor::DataActor,
    cache::Cache,
    clients::{ExecutionClient, ExecutionReportTask},
    clock::VirtualClock,
    enums::Environment,
    live::runner::{
        replace_data_event_sender, replace_exec_event_sender, replace_system_event_sender,
        set_exec_event_sender, try_get_exec_event_sender,
    },
    messages::{
        DataEvent, ExecutionEvent, SystemEvent,
        execution::{
            BatchCancelOrders, CancelAllOrders, CancelOrder, ExecutionReport, GenerateFillReports,
            GenerateOrderStatusReport, GenerateOrderStatusReports, GeneratePositionStatusReports,
            ModifyOrder, QueryAccount, QueryOrder, SubmitOrder, SubmitOrderList,
        },
        system::{SocketState, SocketStateChanged},
    },
    msgbus::{publish_instrument, switchboard::get_instrument_topic},
    runner::{TimeEventMessage, TimeEventSender, get_time_event_sender, replace_time_event_sender},
    testing::wait_until_async,
};
use nautilus_core::{DurationNanos, UUID4, UnixNanos, time::get_atomic_clock_realtime};
use nautilus_deribit::{
    common::{
        consts::{DERIBIT_CLIENT_ID, DERIBIT_VENUE},
        enums::DeribitEnvironment,
        parse::parse_deribit_instrument_any,
    },
    config::DeribitExecutionClientConfig,
    execution::DeribitExecutionClient,
    factories::DeribitExecutionClientFactory,
    http::{
        client::DeribitHttpClient,
        models::{DeribitCurrency, DeribitInstrument, DeribitJsonRpcResponse, DeribitProductType},
    },
    websocket::{
        enums::DeribitWsMethod, error::DeribitWsError, messages::DeribitSubscriptionNotification,
    },
};
use nautilus_live::{
    ExecutionClientCore, SocketReconnectRegistry, SocketReconnectRequestOutcome,
    builder::LiveNodeBuilder,
    config::{LiveExecutionEngineConfig, LiveRiskEngineConfig},
    execution::manager::{ExecutionManager, ExecutionManagerConfig},
    node::{LiveNodeHandle, NodeRunMode},
};
use nautilus_model::{
    accounts::{AccountAny, MarginAccount},
    data::Data,
    enums::{
        AccountType, LiquiditySide, OmsType, OrderSide, OrderStatus, OrderType, PositionSide,
        TimeInForce, TriggerType,
    },
    events::{
        AccountState, OrderEventAny, OrderEventType, OrderFilled,
        order::spec::{OrderPendingUpdateSpec, OrderSubmittedSpec},
    },
    identifiers::{
        AccountId, ClientOrderId, InstrumentId, OrderListId, PositionId, StrategyId, TradeId,
        TraderId, VenueOrderId,
    },
    instruments::{Instrument, InstrumentAny},
    orders::{Order, OrderAny, OrderList, OrderTestBuilder, stubs::TestOrderEventStubs},
    position::Position,
    reports::{FillReport, OrderStatusReport},
    types::{AccountBalance, Currency, CurrencyLookupError, MarginBalance, Money, Price, Quantity},
};
use nautilus_network::{http::HttpClient, websocket::TransportBackend};
use nautilus_trading::{
    nautilus_strategy,
    strategy::{Strategy, StrategyConfig, StrategyCore},
};
use rstest::rstest;
use rust_decimal_macros::dec;
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};
use ustr::Ustr;

#[path = "../../../../network/tests/integration/common/client_logging.rs"]
#[allow(dead_code, reason = "these tests reuse only the shared log capture")]
mod client_logging;

use client_logging::{capture_logs, messages};

fn data_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test_data")
}

fn load_json(filename: &str) -> Value {
    let content = std::fs::read_to_string(data_path().join(filename))
        .unwrap_or_else(|_| panic!("failed to read {filename}"));
    serde_json::from_str(&content).expect("invalid json")
}

#[derive(Clone, Copy, Debug, Default)]
enum CommandResponse {
    #[default]
    Success,
    AmbiguousFailure,
    MalformedSuccess,
    VenueReject {
        code: i64,
        message: &'static str,
    },
}

#[derive(Clone, Copy, Debug, Default)]
struct CommandResponses {
    submit: CommandResponse,
    cancel: CommandResponse,
    modify: CommandResponse,
    cancel_all: CommandResponse,
}

#[derive(Clone, Copy, Debug)]
enum CommandOrderState {
    Open,
    Cancelled,
}

impl CommandOrderState {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Clone, Default)]
struct TestServerState {
    connection_count: Arc<tokio::sync::Mutex<usize>>,
    subscriptions: Arc<tokio::sync::Mutex<Vec<String>>>,
    subscription_events: Arc<tokio::sync::Mutex<Vec<(String, bool)>>>,
    subscription_response_gate: ResponseGate,
    omit_portfolio_ack: Arc<AtomicBool>,
    authenticated: Arc<AtomicBool>,
    auth_request_count: Arc<AtomicUsize>,
    auth_response_gate: ResponseGate,
    authentication_rejections: Arc<AtomicUsize>,
    disconnect_trigger: Arc<AtomicBool>,
    command_responses: Arc<tokio::sync::Mutex<CommandResponses>>,
    command_request_count: Arc<AtomicUsize>,
    command_requests: Arc<tokio::sync::Mutex<Vec<Value>>>,
    command_request_texts: Arc<tokio::sync::Mutex<Vec<String>>>,
    fill_market_orders: Arc<AtomicBool>,
    order_lookup_responses: Arc<tokio::sync::Mutex<HashMap<String, (StatusCode, Value)>>>,
    order_lookup_requests: Arc<tokio::sync::Mutex<Vec<Value>>>,
    open_orders_response_gate: ResponseGate,
    user_trades_response_gate: ResponseGate,
    user_trades_result: Arc<tokio::sync::Mutex<Value>>,
    user_trades_requests: Arc<tokio::sync::Mutex<Vec<Value>>>,
    unfiltered_instrument_trades: Arc<AtomicBool>,
    positions_result: Arc<tokio::sync::Mutex<Option<Value>>>,
    positions_response_gate: ResponseGate,
    instrument_requests: Arc<AtomicUsize>,
    instrument_response_permits: Arc<tokio::sync::Mutex<Option<Arc<tokio::sync::Semaphore>>>>,
    spot_tick_size: Arc<tokio::sync::Mutex<Option<Value>>>,
    get_instruments_count: Arc<AtomicUsize>,
    fail_get_instruments: Arc<AtomicBool>,
    fail_account_snapshot: Arc<AtomicBool>,
    account_snapshot: Arc<tokio::sync::Mutex<Option<Value>>>,
    notification: Arc<tokio::sync::Mutex<Option<Value>>>,
    hold_ws_upgrades: Arc<AtomicBool>,
    ws_upgrade_attempts: Arc<AtomicUsize>,
}

type ResponseGate = Arc<tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>>;

impl TestServerState {
    fn subscription_acknowledgments(&self, mut channels: Vec<String>) -> Vec<String> {
        if self.omit_portfolio_ack.load(Ordering::Relaxed) {
            channels.retain(|channel| channel != "user.portfolio.any");
        }

        channels
    }
}

async fn handle_jsonrpc_request(
    State(state): State<TestServerState>,
    Json(request): Json<Value>,
) -> impl IntoResponse {
    let method = request.get("method").and_then(|m| m.as_str()).unwrap_or("");
    let id = request.get("id").and_then(|i| i.as_u64()).unwrap_or(0);
    let params = request.get("params").cloned();

    match method {
        "public/get_instruments" => {
            state.get_instruments_count.fetch_add(1, Ordering::SeqCst);

            if state.fail_get_instruments.swap(false, Ordering::SeqCst) {
                return Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {"code": 10001, "message": "probe_reload_failed"}
                }))
                .into_response();
            }

            handle_get_instruments(id, params).await
        }
        "public/get_instrument" => handle_get_instrument(&state, id, params).await,
        "private/get_account_summaries" => account_summary_response(&state, id).await,
        "private/get_order_state"
        | "private/get_open_orders"
        | "private/get_open_orders_by_instrument"
        | "private/get_order_history_by_instrument"
        | "private/get_order_history_by_currency" => {
            if method.starts_with("private/get_open_orders") {
                await_response_gate(&state.open_orders_response_gate).await;
            }

            let (status, mut response) = order_lookup_result(&state, method, &request).await;
            if let Some(body) = response.as_str() {
                return (status, body.to_string()).into_response();
            }

            response["jsonrpc"] = json!("2.0");
            response["id"] = json!(id);
            (status, Json(response)).into_response()
        }
        "private/get_positions" => {
            await_response_gate(&state.positions_response_gate).await;

            let mut data = if let Some(result) = state.positions_result.lock().await.clone() {
                json!({"jsonrpc": "2.0", "result": result})
            } else {
                load_json("http_get_positions.json")
            };

            data["id"] = json!(id);
            Json(data).into_response()
        }
        "private/get_user_trades_by_instrument_and_time"
        | "private/get_user_trades_by_currency_and_time" => {
            await_response_gate(&state.user_trades_response_gate).await;
            let stored = state.user_trades_result.lock().await.clone();
            if let Value::String(body) = stored {
                return body.into_response();
            }

            Json(user_trades_response(&state, method, id, params, stored).await).into_response()
        }
        _ => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32601,
                "message": "Method not found"
            },
            "testnet": true
        }))
        .into_response(),
    }
}

async fn order_lookup_result(
    state: &TestServerState,
    method: &str,
    request: &Value,
) -> (StatusCode, Value) {
    let response = state
        .order_lookup_responses
        .lock()
        .await
        .get(method)
        .cloned()
        .unwrap_or_else(|| (StatusCode::OK, json!({"jsonrpc": "2.0", "result": []})));
    state
        .order_lookup_requests
        .lock()
        .await
        .push(request.clone());
    response
}

async fn await_response_gate(gate: &ResponseGate) {
    let gate = gate.lock().await.take();
    if let Some(gate) = gate {
        let _ = gate.await;
    }
}

async fn account_summary_response(state: &TestServerState, id: u64) -> Response {
    let mut data = if state.fail_account_snapshot.swap(false, Ordering::SeqCst) {
        json!({
            "jsonrpc": "2.0",
            "error": {"code": 10001, "message": "probe_account_snapshot_failed"}
        })
    } else {
        state
            .account_snapshot
            .lock()
            .await
            .clone()
            .unwrap_or_else(|| load_json("http_get_account_summaries.json"))
    };

    data["id"] = json!(id);
    Json(data).into_response()
}

async fn handle_get_instrument(
    state: &TestServerState,
    id: u64,
    params: Option<Value>,
) -> Response {
    state.instrument_requests.fetch_add(1, Ordering::Relaxed);
    let permits = state.instrument_response_permits.lock().await.clone();
    if let Some(permits) = permits {
        permits.acquire().await.unwrap().forget();
    }

    let name = params
        .as_ref()
        .and_then(|value| value.get("instrument_name"))
        .and_then(Value::as_str);

    let mut data = match name {
        Some("BTC_USDC-PERPETUAL" | "BTC_USDC-1JAN27") => {
            let mut data = load_json("http_get_instrument.json");
            let instrument = &mut data["result"];
            instrument["price_index"] = json!("btc_usdc");
            instrument["instrument_type"] = json!("linear");
            instrument["future_type"] = json!("linear");
            instrument["quote_currency"] = json!("USDC");
            instrument["counter_currency"] = json!("USDC");
            instrument["settlement_currency"] = json!("USDC");
            instrument["min_trade_amount"] = json!(dec!(0.0001));
            instrument["contract_size"] = json!(dec!(0.0001));

            if name == Some("BTC_USDC-1JAN27") {
                instrument["settlement_period"] = json!("month");
                instrument["expiration_timestamp"] = json!(1_798_790_400_000_u64);
            }

            data
        }
        Some("BTC_USDC-29JAN27-48000-C") => {
            let mut data = load_json("http_get_instrument_option_linear.json");
            let expiration = now_millis() + DurationNanos::from_mins(60).as_millis();
            data["result"]["expiration_timestamp"] = json!(expiration);
            data
        }
        Some("BTC_USDC") => {
            let mut spot = load_json("http_get_instrument_routed_spot.json");
            if let Some(tick) = state.spot_tick_size.lock().await.clone() {
                spot["tick_size"] = tick;
            }

            json!({
                "jsonrpc": "2.0",
                "result": spot,
                "usOut": 1_765_297_564_479_750_u64,
                "testnet": true
            })
        }
        Some("BTC_USDT") => load_json("http_get_instrument_spot.json"),
        Some("ETH_USDC-IBUT-29JAN27-1000_1400_1700") => {
            load_json("http_get_instrument_option_combo.json")
        }
        Some("BTC-CS-19MAY26-70000_75000") => {
            let mut data = load_json("http_get_instrument_option_combo.json");
            data["result"] =
                load_json("http_get_instruments_option_combo.json")["result"][1].clone();
            data
        }
        _ => load_json("http_get_instrument.json"),
    };

    data["id"] = json!(id);

    if let Some(name) = name
        && let Some(result) = data.get_mut("result")
    {
        result["instrument_name"] = json!(name);
    }

    Json(data).into_response()
}

async fn handle_get_instruments(id: u64, params: Option<Value>) -> Response {
    let currency = params
        .as_ref()
        .and_then(|p| p.get("currency"))
        .and_then(|c| c.as_str());

    match currency {
        Some("any" | "BTC") | None => {
            let mut data = load_json("http_get_instruments.json");
            data["id"] = json!(id);

            if let Some(kind) = params
                .as_ref()
                .and_then(|p| p.get("kind"))
                .and_then(|k| k.as_str())
                && kind == "spot"
            {
                return Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": [load_json("http_get_instrument_routed_spot.json")],
                    "usOut": 1_765_297_564_479_750_u64,
                    "testnet": true
                }))
                .into_response();
            }

            if let Some(kind) = params
                .as_ref()
                .and_then(|p| p.get("kind"))
                .and_then(|k| k.as_str())
                && let Some(result) = data.get_mut("result")
                && let Some(instruments) = result.as_array_mut()
            {
                instruments.retain(|inst| {
                    inst.get("kind")
                        .and_then(|k| k.as_str())
                        .is_some_and(|k| k == kind)
                });
            }

            Json(data).into_response()
        }
        _ => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": [],
            "testnet": true
        }))
        .into_response(),
    }
}

async fn handle_ws_upgrade(ws: WebSocketUpgrade, State(state): State<TestServerState>) -> Response {
    state.ws_upgrade_attempts.fetch_add(1, Ordering::SeqCst);

    if state.hold_ws_upgrades.load(Ordering::SeqCst) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);

        while state.hold_ws_upgrades.load(Ordering::SeqCst)
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    ws.on_upgrade(move |socket| handle_socket(socket, state))
}

async fn handle_socket(mut socket: WebSocket, state: TestServerState) {
    {
        let mut count = state.connection_count.lock().await;
        *count += 1;
    }

    loop {
        if state.disconnect_trigger.load(Ordering::Relaxed) {
            let _ = socket.send(Message::Close(None)).await;
            break;
        }

        let message = match tokio::time::timeout(
            Duration::from_millis(50),
            recv_after_notification(&mut socket, &state),
        )
        .await
        {
            Ok(Some(Ok(message))) => message,
            Ok(Some(Err(_)) | None) => break,
            Err(_) => continue,
        };

        if state.disconnect_trigger.load(Ordering::Relaxed) {
            let _ = socket.send(Message::Close(None)).await;
            break;
        }

        match message {
            Message::Text(text) => {
                let Ok(payload) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };

                let method = payload
                    .get("method")
                    .and_then(|m| m.as_str())
                    .and_then(|method| DeribitWsMethod::from_str(method).ok());
                let id = payload.get("id").and_then(|i| i.as_u64());

                match method {
                    Some(DeribitWsMethod::PublicAuth) => {
                        state.auth_request_count.fetch_add(1, Ordering::Relaxed);
                        await_response_gate(&state.auth_response_gate).await;

                        if state
                            .authentication_rejections
                            .try_update(Ordering::Relaxed, Ordering::Relaxed, |remaining| {
                                remaining.checked_sub(1)
                            })
                            .is_ok()
                        {
                            let response = json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "error": {"code": 13004, "message": "invalid_credentials"},
                                "testnet": true,
                            });

                            if socket
                                .send(Message::Text(response.to_string().into()))
                                .await
                                .is_err()
                            {
                                break;
                            }

                            continue;
                        }

                        state.authenticated.store(true, Ordering::Relaxed);

                        let scope = payload
                            .get("params")
                            .and_then(|p| p.get("scope"))
                            .and_then(|s| s.as_str())
                            .unwrap_or("connection")
                            .to_string();

                        let auth_response = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "access_token": "mock_access_token_12345",
                                "refresh_token": "mock_refresh_token_67890",
                                "expires_in": 900,
                                "scope": scope,
                                "token_type": "bearer",
                                "enabled_features": []
                            },
                            "testnet": true,
                            "usIn": 1_699_999_999_000_000_u64,
                            "usOut": 1_699_999_999_001_000_u64,
                            "usDiff": 1000
                        });

                        if socket
                            .send(Message::Text(auth_response.to_string().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Some(DeribitWsMethod::PublicSubscribe | DeribitWsMethod::PrivateSubscribe) => {
                        if let Some(params) = payload.get("params")
                            && let Some(channels) =
                                params.get("channels").and_then(|c| c.as_array())
                        {
                            let mut subscribed_channels = Vec::new();

                            for channel in channels {
                                if let Some(channel_str) = channel.as_str() {
                                    state
                                        .subscription_events
                                        .lock()
                                        .await
                                        .push((channel_str.to_string(), true));
                                    state
                                        .subscriptions
                                        .lock()
                                        .await
                                        .push(channel_str.to_string());
                                    subscribed_channels.push(channel_str.to_string());
                                }
                            }

                            let response = json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": state.subscription_acknowledgments(subscribed_channels),
                                "testnet": true,
                                "usIn": 1_699_999_999_000_000_u64,
                                "usOut": 1_699_999_999_001_000_u64,
                                "usDiff": 1000
                            });

                            await_response_gate(&state.subscription_response_gate).await;

                            if socket
                                .send(Message::Text(response.to_string().into()))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                    }
                    Some(
                        DeribitWsMethod::PublicUnsubscribe | DeribitWsMethod::PrivateUnsubscribe,
                    ) => {
                        if let Some(params) = payload.get("params")
                            && let Some(channels) =
                                params.get("channels").and_then(|c| c.as_array())
                        {
                            let mut unsubscribed = Vec::new();

                            for channel in channels {
                                if let Some(channel_str) = channel.as_str() {
                                    unsubscribed.push(channel_str.to_string());
                                }
                            }

                            let response = json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": unsubscribed,
                                "testnet": true
                            });

                            if socket
                                .send(Message::Text(response.to_string().into()))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                    }
                    Some(DeribitWsMethod::SetHeartbeat) => {
                        let response = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": "ok",
                            "testnet": true
                        });

                        if socket
                            .send(Message::Text(response.to_string().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Some(DeribitWsMethod::Test) => {
                        let response = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "version": "1.2.26"
                            },
                            "testnet": true
                        });

                        if socket
                            .send(Message::Text(response.to_string().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Some(DeribitWsMethod::Buy | DeribitWsMethod::Sell) => {
                        state.command_request_count.fetch_add(1, Ordering::Relaxed);
                        state.command_requests.lock().await.push(payload.clone());
                        state
                            .command_request_texts
                            .lock()
                            .await
                            .push(text.to_string());
                        let response_kind = state.command_responses.lock().await.submit;

                        let result = if state.fill_market_orders.load(Ordering::Relaxed) {
                            market_fill_response(&payload)
                        } else {
                            order_response_result(&payload)
                        };

                        if !send_command_response(&mut socket, id, response_kind, &result).await {
                            break;
                        }
                    }
                    Some(DeribitWsMethod::Cancel) => {
                        state.command_request_count.fetch_add(1, Ordering::Relaxed);
                        let response_kind = state.command_responses.lock().await.cancel;
                        let result = order_message_result(&payload, CommandOrderState::Cancelled);
                        if !send_command_response(&mut socket, id, response_kind, &result).await {
                            break;
                        }
                    }
                    Some(DeribitWsMethod::Edit) => {
                        state.command_request_count.fetch_add(1, Ordering::Relaxed);
                        state
                            .command_request_texts
                            .lock()
                            .await
                            .push(text.to_string());
                        let response_kind = state.command_responses.lock().await.modify;
                        let result = order_response_result(&payload);
                        if !send_command_response(&mut socket, id, response_kind, &result).await {
                            break;
                        }
                    }
                    Some(DeribitWsMethod::CancelAllByInstrument) => {
                        state.command_request_count.fetch_add(1, Ordering::Relaxed);
                        let response_kind = state.command_responses.lock().await.cancel_all;
                        let result = json!(0);
                        if !send_command_response(&mut socket, id, response_kind, &result).await {
                            break;
                        }
                    }
                    Some(method @ DeribitWsMethod::GetOrderState) => {
                        let (_, mut response) =
                            order_lookup_result(&state, method.as_method_str(), &payload).await;
                        response["jsonrpc"] = json!("2.0");
                        response["id"] = json!(id);

                        if socket
                            .send(Message::Text(response.to_string().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    _ => {}
                }
            }
            Message::Ping(_) if socket.send(Message::Pong(vec![].into())).await.is_err() => {
                break;
            }
            Message::Close(_) => break,
            _ => {}
        }
    }

    let mut count = state.connection_count.lock().await;
    *count = count.saturating_sub(1);
}

async fn recv_after_notification(
    socket: &mut WebSocket,
    state: &TestServerState,
) -> Option<Result<Message, axum::Error>> {
    let frames = match state.notification.lock().await.take() {
        Some(Value::Array(frames)) => frames,
        notification => notification.into_iter().collect(),
    };

    for frame in frames {
        if let Err(e) = socket.send(Message::Text(frame.to_string().into())).await {
            return Some(Err(e));
        }
    }

    socket.recv().await
}

async fn send_command_response(
    socket: &mut WebSocket,
    id: Option<u64>,
    response_kind: CommandResponse,
    success_result: &Value,
) -> bool {
    if let Some(response) = command_response(id, response_kind, success_result)
        && socket
            .send(Message::Text(response.to_string().into()))
            .await
            .is_err()
    {
        return false;
    }

    // The portfolio update marks the end of this command's ordered event stream
    socket
        .send(Message::Text(
            load_json("ws_portfolio.json").to_string().into(),
        ))
        .await
        .is_ok()
}

fn command_response(
    id: Option<u64>,
    response_kind: CommandResponse,
    success_result: &Value,
) -> Option<Value> {
    match response_kind {
        CommandResponse::Success => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": success_result,
            "testnet": true,
        })),
        CommandResponse::AmbiguousFailure => None,
        CommandResponse::MalformedSuccess => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "unexpected": true
            },
            "testnet": true,
        })),
        CommandResponse::VenueReject { code, message } => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": code,
                "message": message
            },
            "testnet": true,
        })),
    }
}

fn order_response_result(request: &Value) -> Value {
    json!({
        "order": order_message_result(request, CommandOrderState::Open),
        "trades": []
    })
}

fn market_fill_response(request: &Value) -> Value {
    let params = &request["params"];
    let reduce_only = params["reduce_only"] == true;
    let (direction, price, order_id, trade_id, trade_seq) = if reduce_only {
        ("sell", 50_010, "BTC-SHUTDOWN-CLOSE", "SHUTDOWN-CLOSE", 2)
    } else {
        ("buy", 50_000, "BTC-SHUTDOWN-OPEN", "SHUTDOWN-OPEN", 1)
    };

    let timestamp = now_millis();
    let mut order = order_message_result(request, CommandOrderState::Open);
    order["order_id"] = json!(order_id);
    order["order_state"] = json!("filled");
    order["order_type"] = json!("market");
    order["post_only"] = json!(false);
    order["direction"] = json!(direction);
    order["price"] = json!(price);
    order["average_price"] = json!(price);
    order["filled_amount"] = params["amount"].clone();
    order["reduce_only"] = json!(reduce_only);
    order["last_update_timestamp"] = json!(timestamp);

    json!({
        "order": order,
        "trades": [{
            "trade_id": trade_id,
            "order_id": order_id,
            "instrument_name": params["instrument_name"],
            "direction": direction,
            "price": price,
            "amount": params["amount"],
            "fee": 0,
            "fee_currency": "BTC",
            "timestamp": timestamp,
            "trade_seq": trade_seq,
            "liquidity": "T",
            "order_type": "market",
            "index_price": price,
            "mark_price": price,
            "tick_direction": 0,
            "state": "filled",
            "label": params["label"],
            "reduce_only": reduce_only
        }]
    })
}

fn order_message_result(request: &Value, order_state: CommandOrderState) -> Value {
    let params = request.get("params").unwrap_or(&Value::Null);
    let label = params
        .get("label")
        .and_then(|value| value.as_str())
        .unwrap_or("deribit-test-order");
    let instrument_name = params
        .get("instrument_name")
        .and_then(|value| value.as_str())
        .unwrap_or("BTC-PERPETUAL");
    let amount = params.get("amount").cloned().unwrap_or_else(|| json!(1.0));
    let price = params
        .get("price")
        .cloned()
        .unwrap_or_else(|| json!(50000.0));

    json!({
        "label": label,
        "price": price,
        "amount": amount,
        "direction": "buy",
        "time_in_force": "good_til_cancelled",
        "instrument_name": instrument_name,
        "api": true,
        "order_id": "DERIBIT-ORDER-1",
        "creation_timestamp": 1_767_978_363_493_u64,
        "filled_amount": 0.0,
        "last_update_timestamp": 1_767_978_363_493_u64,
        "post_only": true,
        "reduce_only": false,
        "average_price": 0.0,
        "order_state": order_state.as_str(),
        "order_type": "limit",
    })
}

async fn user_trades_response(
    state: &TestServerState,
    method: &str,
    id: u64,
    params: Option<Value>,
    stored: Value,
) -> Value {
    if let Some(pages) = stored.get("pages") {
        let params = params.expect("history request params");

        let key = params[if method.ends_with("by_instrument_and_time") {
            "instrument_name"
        } else {
            "currency"
        }]
        .as_str()
        .expect("history request scope");

        let cursor = params["start_timestamp"].as_i64().expect("history cursor");
        let result = pages.get(key).map_or_else(
            || trades_result(&[]),
            |scope| scope[cursor.to_string()].clone(),
        );
        state.user_trades_requests.lock().await.push(params);
        return json!({"jsonrpc": "2.0", "id": id, "result": result, "testnet": true});
    }

    let mut result = if stored.get("trades").is_some() {
        stored
    } else {
        json!({"has_more": false, "trades": []})
    };

    if let Some(trades) = result
        .get_mut("trades")
        .and_then(|value| value.as_array_mut())
    {
        if method.ends_with("by_instrument_and_time") {
            let instrument_name = params
                .as_ref()
                .and_then(|value| value.get("instrument_name"))
                .and_then(|value| value.as_str())
                .unwrap_or("");

            if !state.unfiltered_instrument_trades.load(Ordering::Relaxed) {
                trades.retain(|trade| {
                    trade
                        .get("instrument_name")
                        .and_then(|value| value.as_str())
                        == Some(instrument_name)
                });
            }

            let end = params
                .as_ref()
                .and_then(|value| value.get("end_timestamp"))
                .and_then(Value::as_u64);
            trades.retain(|trade| trade["timestamp"].as_u64() <= end);
        } else if let Some(currency) = params
            .as_ref()
            .and_then(|value| value.get("currency"))
            .and_then(|value| value.as_str())
        {
            let hyphen = format!("{currency}-");
            let spot = format!("{currency}_");
            trades.retain(|trade| {
                trade
                    .get("instrument_name")
                    .and_then(|value| value.as_str())
                    .is_some_and(|name| name.starts_with(&hyphen) || name.starts_with(&spot))
            });
        }
    }

    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
        "testnet": true,
    })
}

fn create_test_router(state: TestServerState) -> Router {
    Router::new()
        .route("/api/v2", post(handle_jsonrpc_request))
        .route("/ws/api/v2", get(handle_ws_upgrade))
        .route("/health", get(|| async { "OK" }))
        .with_state(state)
}

async fn start_test_server()
-> Result<(SocketAddr, TestServerState), Box<dyn std::error::Error + Send + Sync>> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let state = TestServerState::default();
    let router = create_test_router(state.clone());
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    let health_url = format!("http://{addr}/health");
    let http_client = HttpClient::builder().build().unwrap();
    wait_until_async(
        || {
            let url = health_url.clone();
            let client = http_client.clone();
            async move { client.get(url, None, None, Some(1), None).await.is_ok() }
        },
        Duration::from_secs(5),
    )
    .await;

    Ok((addr, state))
}

fn create_test_exec_config(addr: SocketAddr) -> DeribitExecutionClientConfig {
    DeribitExecutionClientConfig {
        account_id: AccountId::from("DERIBIT-001"),
        api_key: Some("test_api_key".into()),
        api_secret: Some("test_api_secret".into()),
        product_types: vec![DeribitProductType::Future],
        base_url_http: Some(format!("http://{addr}/api/v2")),
        base_url_ws: Some(format!("ws://{addr}/ws/api/v2")),
        environment: DeribitEnvironment::Testnet,
        http_timeout_secs: 10,
        max_retries: 1,
        retry_delay_initial_ms: 100,
        retry_delay_max_ms: 1000,
        proxy_url: None,
        transport_backend: TransportBackend::default(),
        ..Default::default()
    }
}

fn create_test_execution_client_with_config(
    config: DeribitExecutionClientConfig,
) -> (
    DeribitExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
) {
    let trader_id = TraderId::from("TESTER-001");
    let account_id = AccountId::from("DERIBIT-001");
    let client_id = *DERIBIT_CLIENT_ID;

    let cache = Rc::new(RefCell::new(Cache::default()));

    let core = ExecutionClientCore::new(
        trader_id,
        client_id,
        *DERIBIT_VENUE,
        OmsType::Netting,
        account_id,
        AccountType::Margin,
        None,
        cache.clone(),
    );

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    if try_get_exec_event_sender().is_none() {
        set_exec_event_sender(tx);
    } else {
        replace_exec_event_sender(tx);
    }

    let mut client = DeribitExecutionClient::new(core, config).unwrap();
    client.start().unwrap();

    (client, rx, cache)
}

fn create_test_execution_client(
    addr: SocketAddr,
) -> (
    DeribitExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
) {
    create_test_execution_client_with_config(create_test_exec_config(addr))
}

fn add_test_account_to_cache(cache: &Rc<RefCell<Cache>>, account_id: AccountId) {
    let account_state = AccountState::new(
        account_id,
        AccountType::Margin,
        vec![AccountBalance::new(
            Money::from("1.0 BTC"),
            Money::from("0 BTC"),
            Money::from("1.0 BTC"),
        )],
        vec![],
        true,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        None,
    );

    let account = AccountAny::Margin(MarginAccount::new(account_state, true));
    cache.borrow_mut().add_account(account).unwrap();
}

fn portfolio_summary(
    currency: &str,
    total: u32,
    free: u32,
    initial: u32,
    maintenance: u32,
    cross_collateral: bool,
) -> Value {
    let (margin_balance, available_funds) = if cross_collateral {
        (150, 135)
    } else {
        (total, free)
    };

    json!({
        "currency": currency,
        "balance": total,
        "equity": total,
        "margin_balance": margin_balance,
        "available_funds": available_funds,
        "available_withdrawal_funds": free,
        "initial_margin": initial,
        "maintenance_margin": maintenance,
        "cross_collateral_enabled": cross_collateral,
    })
}

async fn set_account_snapshot(state: &TestServerState, summaries: &[Value]) {
    *state.account_snapshot.lock().await = Some(json!({
        "jsonrpc": "2.0",
        "result": {"summaries": summaries},
        "testnet": true,
        "usOut": 1_699_999_999_001_000_u64,
    }));
}

async fn send_portfolio_update(state: &TestServerState, summary: &Value) {
    wait_until_async(
        || async { state.notification.lock().await.is_none() },
        Duration::from_secs(5),
    )
    .await;
    let currency = summary["currency"].as_str().unwrap();
    *state.notification.lock().await = Some(json!({
        "jsonrpc": "2.0",
        "method": "subscription",
        "params": {"channel": format!("user.portfolio.{currency}"), "data": summary},
    }));
}

async fn apply_next_account_state(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    cache: &Rc<RefCell<Cache>>,
) -> AccountState {
    let ExecutionEvent::Account(state) =
        recv_until(rx, |event| matches!(event, ExecutionEvent::Account(_))).await
    else {
        unreachable!();
    };

    cache.borrow_mut().update_account_state(&state).unwrap();
    state
}

fn portfolio_balance(total: &str, locked: &str, free: &str) -> AccountBalance {
    AccountBalance::new(Money::from(total), Money::from(locked), Money::from(free))
}

fn portfolio_margin(initial: &str, maintenance: &str) -> MarginBalance {
    MarginBalance::new(Money::from(initial), Money::from(maintenance), None)
}

fn assert_cached_portfolio(
    cache: &Rc<RefCell<Cache>>,
    account_id: AccountId,
    balances: &[AccountBalance],
    margins: &[MarginBalance],
) {
    let cache = cache.borrow();
    let account = cache.account(&account_id).unwrap();

    let AccountAny::Margin(account) = &*account else {
        panic!("Expected a margin account");
    };

    assert_eq!(account.balances.len(), balances.len());

    for balance in balances {
        assert_eq!(account.balances.get(&balance.currency), Some(balance));
    }

    assert_eq!(account.account_margins.len(), margins.len());

    for margin in margins {
        assert_eq!(account.account_margin(&margin.currency), Some(*margin));
    }

    assert!(account.margins.is_empty());
}

#[rstest]
#[case::segregated(false, 0, 0)]
#[case::cross_collateral(true, 3, 1)]
#[tokio::test]
async fn test_exec_portfolio_applies_explicit_zero_and_preserves_other_margins(
    #[case] cross_collateral: bool,
    #[case] initial_at_zero: u32,
    #[case] maintenance_at_zero: u32,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    let account_id = client.account_id();

    let summary = |currency, total, free, initial, maintenance| {
        portfolio_summary(
            currency,
            total,
            free,
            initial,
            maintenance,
            cross_collateral,
        )
    };

    set_account_snapshot(
        &state,
        &[summary("BTC", 10, 7, 3, 1), summary("ETH", 20, 15, 5, 2)],
    )
    .await;

    let (connected, startup) =
        tokio::join!(client.connect(), apply_next_account_state(&mut rx, &cache));
    connected.unwrap();
    let eth_open = portfolio_balance("20 ETH", "5 ETH", "15 ETH");
    let eth_margin = portfolio_margin("5 ETH", "2 ETH");
    assert_eq!(startup.account_id, account_id);
    assert!(startup.is_reported);
    assert_cached_portfolio(
        &cache,
        account_id,
        &[portfolio_balance("10 BTC", "3 BTC", "7 BTC"), eth_open],
        &[portfolio_margin("3 BTC", "1 BTC"), eth_margin],
    );

    send_portfolio_update(&state, &summary("BTC", 12, 8, 4, 2)).await;
    let btc = apply_next_account_state(&mut rx, &cache).await;
    let btc_live = portfolio_balance("12 BTC", "4 BTC", "8 BTC");
    assert_eq!(btc.balances, [btc_live]);
    assert_cached_portfolio(
        &cache,
        account_id,
        &[btc_live, eth_open],
        &[portfolio_margin("4 BTC", "2 BTC"), eth_margin],
    );

    let btc_zero = summary("BTC", 0, 0, initial_at_zero, maintenance_at_zero);
    let zero = portfolio_balance("0 BTC", "0 BTC", "0 BTC");
    let btc_margin_at_zero = cross_collateral.then(|| portfolio_margin("3 BTC", "1 BTC"));
    send_portfolio_update(&state, &btc_zero).await;
    let event = apply_next_account_state(&mut rx, &cache).await;
    assert_eq!(event.account_id, account_id);
    assert_eq!(event.account_type, AccountType::Margin);
    assert_eq!(event.base_currency, None);
    assert_eq!(event.ts_event, event.ts_init);
    assert!(event.is_reported);
    assert_eq!(event.balances, [zero]);
    let margins = [eth_margin]
        .into_iter()
        .chain(btc_margin_at_zero)
        .collect::<Vec<_>>();
    assert_cached_portfolio(&cache, account_id, &[zero, eth_open], &margins);

    let usdc_positive = summary("USDC", 31, 25, 6, 2);
    send_portfolio_update(&state, &btc_zero).await;
    send_portfolio_update(&state, &usdc_positive).await;
    let event = apply_next_account_state(&mut rx, &cache).await;
    let usdc = portfolio_balance("31 USDC", "6 USDC", "25 USDC");
    let usdc_margin = portfolio_margin("6 USDC", "2 USDC");
    assert_eq!(event.balances, [usdc]);
    let margins = [eth_margin, usdc_margin]
        .into_iter()
        .chain(btc_margin_at_zero)
        .collect::<Vec<_>>();
    assert_cached_portfolio(&cache, account_id, &[zero, eth_open, usdc], &margins);

    set_account_snapshot(
        &state,
        &[
            summary("BTC", 18, 11, initial_at_zero, maintenance_at_zero),
            summary("ETH", 24, 18, 6, 4),
        ],
    )
    .await;
    client
        .query_account(QueryAccount::new(
            test_trader_id(),
            Some(*DERIBIT_CLIENT_ID),
            account_id,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();
    apply_next_account_state(&mut rx, &cache).await;
    let eth_refreshed = portfolio_balance("24 ETH", "6 ETH", "18 ETH");
    let eth_margin_refreshed = portfolio_margin("6 ETH", "4 ETH");
    let refreshed_margins = [eth_margin_refreshed]
        .into_iter()
        .chain(btc_margin_at_zero)
        .collect::<Vec<_>>();
    assert_cached_portfolio(
        &cache,
        account_id,
        &[
            portfolio_balance("18 BTC", "7 BTC", "11 BTC"),
            eth_refreshed,
            usdc,
        ],
        &refreshed_margins,
    );

    send_portfolio_update(&state, &usdc_positive).await;
    let event = apply_next_account_state(&mut rx, &cache).await;
    assert_eq!(event.balances, [usdc]);
    let margins = [eth_margin_refreshed, usdc_margin]
        .into_iter()
        .chain(btc_margin_at_zero)
        .collect::<Vec<_>>();
    assert_cached_portfolio(
        &cache,
        account_id,
        &[
            portfolio_balance("18 BTC", "7 BTC", "11 BTC"),
            eth_refreshed,
            usdc,
        ],
        &margins,
    );

    send_portfolio_update(&state, &btc_zero).await;
    let event = apply_next_account_state(&mut rx, &cache).await;
    assert_eq!(event.balances, [zero]);
    assert_cached_portfolio(&cache, account_id, &[zero, eth_refreshed, usdc], &margins);

    let auth_count = state.auth_request_count.load(Ordering::Relaxed);
    state.hold_ws_upgrades.store(true, Ordering::SeqCst);
    state.disconnect_trigger.store(true, Ordering::SeqCst);
    wait_until_async(
        || async { *state.connection_count.lock().await == 0 },
        Duration::from_secs(5),
    )
    .await;
    state.disconnect_trigger.store(false, Ordering::SeqCst);
    state.hold_ws_upgrades.store(false, Ordering::SeqCst);
    wait_until_async(
        || async {
            client.is_connected() && state.auth_request_count.load(Ordering::Relaxed) > auth_count
        },
        Duration::from_secs(10),
    )
    .await;

    send_portfolio_update(&state, &btc_zero).await;
    let event = apply_next_account_state(&mut rx, &cache).await;
    assert_eq!(event.balances, [zero]);
    assert_cached_portfolio(&cache, account_id, &[zero, eth_refreshed, usdc], &margins);
    client.disconnect().await.unwrap();
    assert!(!client.is_connected());
}

#[rstest]
#[tokio::test]
async fn test_exec_client_creation() {
    let (addr, _state) = start_test_server().await.unwrap();
    let (client, _rx, _cache) = create_test_execution_client(addr);

    assert_eq!(client.client_id(), *DERIBIT_CLIENT_ID);
    assert_eq!(client.venue(), *DERIBIT_VENUE);
    assert_eq!(client.oms_type(), OmsType::Netting);
    assert!(!client.is_connected());
}

#[rstest]
#[tokio::test]
async fn test_exec_client_connect_disconnect() {
    let (system_tx, mut system_rx) = tokio::sync::mpsc::unbounded_channel();
    replace_system_event_sender(system_tx);
    let (addr, state) = start_test_server().await.unwrap();
    let registry = SocketReconnectRegistry::default();
    let (mut client, _rx, cache) = registry.scope(|| create_test_execution_client(addr));
    add_test_account_to_cache(&cache, AccountId::from("DERIBIT-001"));

    client.connect().await.unwrap();

    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        Duration::from_secs(10),
    )
    .await;
    let event = tokio::time::timeout(Duration::from_secs(10), system_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let SystemEvent::SocketState(change) = event;
    let endpoint = Ustr::from("deribit-user-streams");
    let handle = registry.handle(*DERIBIT_CLIENT_ID, endpoint).unwrap();

    assert!(client.is_connected());
    assert!(state.authenticated.load(Ordering::Relaxed));
    assert_eq!(change.client_id, *DERIBIT_CLIENT_ID);
    assert_eq!(change.venue, Some(*DERIBIT_VENUE));
    assert_eq!(change.endpoint, endpoint);
    assert_eq!(change.state, SocketState::Connected);
    assert_eq!(
        handle.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted
    );
    let event = tokio::time::timeout(Duration::from_secs(10), system_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let SystemEvent::SocketState(change) = event;
    assert_eq!(change.endpoint, endpoint);
    assert_eq!(change.state, SocketState::Disconnected);

    let subs = state.subscriptions.lock().await;
    assert!(
        subs.iter().any(|s| s.contains("user.orders")),
        "Expected user.orders subscription, found: {subs:?}"
    );
    assert!(
        subs.iter().any(|s| s.contains("user.trades")),
        "Expected user.trades subscription, found: {subs:?}"
    );
    assert!(
        subs.iter().any(|s| s.contains("user.portfolio")),
        "Expected user.portfolio subscription, found: {subs:?}"
    );
    drop(subs);

    client.disconnect().await.unwrap();
    assert!(!client.is_connected());
    assert!(registry.handle(*DERIBIT_CLIENT_ID, endpoint).is_none());
}

const SHUTDOWN_INSTRUMENT: &str = "BTC-PERPETUAL.DERIBIT";
const SHUTDOWN_ENDPOINT: &str = "deribit-user-streams";
const SHUTDOWN_OPEN: &str = "O-SHUTDOWN-OPEN";
const SHUTDOWN_CLOSE: &str = "O-SHUTDOWN-CLOSE";

#[derive(Debug)]
struct CloseDuringReauthentication {
    core: StrategyCore,
    node: LiveNodeHandle,
    auth_response_gate: ResponseGate,
    auth_gate: Option<tokio::sync::oneshot::Receiver<()>>,
    late_authentication: Option<LateAuthentication>,
    reconnecting: bool,
}

#[derive(Debug)]
struct LateAuthentication {
    release: tokio::sync::oneshot::Sender<()>,
    queued: std::sync::mpsc::Receiver<()>,
    observe: Option<std::sync::mpsc::SyncSender<()>>,
    observed: Arc<AtomicBool>,
}

#[derive(Debug)]
struct ReauthenticationEvents {
    runner: Arc<dyn TimeEventSender>,
    queued: std::sync::mpsc::SyncSender<()>,
}

impl TimeEventSender for ReauthenticationEvents {
    fn send(&self, message: TimeEventMessage) {
        let auth_ready = message.event().name == Ustr::from("deribit-order-authenticated");
        self.runner.send(message);

        if auth_ready {
            self.queued.try_send(()).unwrap();
        }
    }
}

impl CloseDuringReauthentication {
    fn submit_market_order(&mut self, side: OrderSide, reduce_only: bool) -> anyhow::Result<()> {
        let label = if reduce_only {
            SHUTDOWN_CLOSE
        } else {
            SHUTDOWN_OPEN
        };

        let order = OrderTestBuilder::new(OrderType::Market)
            .trader_id(TraderId::from("TESTER-001"))
            .strategy_id(StrategyId::from("CLOSE-001"))
            .client_order_id(ClientOrderId::from(label))
            .instrument_id(InstrumentId::from(SHUTDOWN_INSTRUMENT))
            .side(side)
            .quantity(Quantity::from("10"))
            .reduce_only(reduce_only)
            .build();
        self.submit_order(order, None, Some(*DERIBIT_CLIENT_ID), None)
    }
}

impl DataActor for CloseDuringReauthentication {
    fn on_start(&mut self) -> anyhow::Result<()> {
        *self.auth_response_gate.try_lock().unwrap() = self.auth_gate.take();

        if let Some(queued) = self
            .late_authentication
            .as_mut()
            .and_then(|late| late.observe.take())
        {
            replace_time_event_sender(Arc::new(ReauthenticationEvents {
                runner: get_time_event_sender(),
                queued,
            }));
        }

        self.subscribe_socket_state(Some(*DERIBIT_CLIENT_ID), Some(SHUTDOWN_ENDPOINT), None);
        self.submit_market_order(OrderSide::Buy, false)
    }

    fn on_socket_state(&mut self, event: &SocketStateChanged) -> anyhow::Result<()> {
        match event.state {
            SocketState::Disconnected => self.reconnecting = true,
            SocketState::Connected if self.reconnecting => self.node.stop(),
            SocketState::Connected => {}
        }

        Ok(())
    }

    fn on_stop(&mut self) -> anyhow::Result<()> {
        if let Some(late) = self.late_authentication.take() {
            // A managed exit reaches this stop hook after grace expires and before disconnect
            late.release.send(()).unwrap();
            late.queued.recv_timeout(Duration::from_secs(3))?;
            late.observed.store(true, Ordering::Release);
            Ok(())
        } else {
            self.submit_market_order(OrderSide::Sell, true)
        }
    }
}

nautilus_strategy!(CloseDuringReauthentication, {
    fn on_order_filled(&mut self, event: &OrderFilled) {
        if event.client_order_id == ClientOrderId::from(SHUTDOWN_OPEN) {
            self.reconnect_socket(*DERIBIT_CLIENT_ID, SHUTDOWN_ENDPOINT)
                .unwrap();
        }
    }
});

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShutdownAuthentication {
    Succeeded,
    Retried,
    Rejected,
    Expired,
}

#[rstest]
#[case::auth_succeeds(ShutdownAuthentication::Succeeded, 1)]
#[case::auth_retry_succeeds(ShutdownAuthentication::Retried, 3)]
#[case::auth_rejected(ShutdownAuthentication::Rejected, 8)]
#[case::grace_expires(ShutdownAuthentication::Expired, 1)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_shutdown_close_during_reauthentication(
    #[case] authentication: ShutdownAuthentication,
    #[case] grace_secs: u64,
) {
    let (addr, state) = start_test_server().await.unwrap();
    state.fill_market_orders.store(true, Ordering::Relaxed);
    let (release_auth, auth_gate) = tokio::sync::oneshot::channel();
    let observed_late_authentication = Arc::new(AtomicBool::new(false));

    let (release_auth, late_authentication) = if authentication == ShutdownAuthentication::Expired {
        let (observe, queued) = std::sync::mpsc::sync_channel(1);

        (
            None,
            Some(LateAuthentication {
                release: release_auth,
                queued,
                observe: Some(observe),
                observed: Arc::clone(&observed_late_authentication),
            }),
        )
    } else {
        (Some(release_auth), None)
    };

    let mut node = LiveNodeBuilder::new(TraderId::from("TESTER-001"), Environment::Live)
        .unwrap()
        .with_delay_post_stop_secs(grace_secs)
        .with_risk_engine_config(LiveRiskEngineConfig {
            bypass: true,
            ..Default::default()
        })
        .with_exec_engine_config(LiveExecutionEngineConfig {
            reconciliation: false,
            ..Default::default()
        })
        .add_exec_client(
            None,
            Box::new(DeribitExecutionClientFactory::new()),
            Box::new(create_test_exec_config(addr)),
        )
        .unwrap()
        .build()
        .unwrap();

    node.add_strategy(CloseDuringReauthentication {
        core: StrategyCore::new(StrategyConfig {
            strategy_id: Some(StrategyId::from("CLOSE-001")),
            oms_type: Some(OmsType::Netting),
            manage_stop: late_authentication.is_some(),
            ..Default::default()
        }),
        node: node.handle(),
        auth_response_gate: Arc::clone(&state.auth_response_gate),
        auth_gate: Some(auth_gate),
        late_authentication,
        reconnecting: false,
    })
    .unwrap();

    let cache = node.kernel().cache.clone();
    let instrument_id = InstrumentId::from(SHUTDOWN_INSTRUMENT);

    let auth_response = async {
        wait_until_async(
            || async {
                state.auth_request_count.load(Ordering::Relaxed) == 2
                    && cache
                        .borrow()
                        .orders_refs(
                            None,
                            Some(&instrument_id),
                            None,
                            None,
                            Some(OrderSide::Sell),
                        )
                        .iter()
                        .any(|order| order.status() != OrderStatus::Initialized)
            },
            Duration::from_secs(5),
        )
        .await;

        assert_eq!(state.command_request_count.load(Ordering::Relaxed), 1);
        let cache = cache.borrow();
        let positions = cache.positions_open_refs(None, Some(&instrument_id), None, None, None);
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].quantity, Quantity::from("10"));

        let rejections = match authentication {
            ShutdownAuthentication::Retried => 1,
            ShutdownAuthentication::Rejected => 3,
            _ => 0,
        };

        state
            .authentication_rejections
            .store(rejections, Ordering::Relaxed);

        if let Some(release) = release_auth {
            release.send(()).unwrap();
        }
    };

    let (shutdown, ()) = tokio::join!(node.run_with_mode(NodeRunMode::Hosted), auth_response);

    let requests = state.command_requests.lock().await;
    let cache = cache.borrow();
    let closes = cache.orders_refs(
        None,
        Some(&instrument_id),
        None,
        None,
        Some(OrderSide::Sell),
    );
    assert_eq!(closes.len(), 1);
    let order = &closes[0];
    let close_id = order.client_order_id();
    let positions_open = cache.positions_open_refs(None, Some(&instrument_id), None, None, None);

    let expected_auth_requests = match authentication {
        ShutdownAuthentication::Succeeded | ShutdownAuthentication::Expired => 2,
        ShutdownAuthentication::Retried => 3,
        ShutdownAuthentication::Rejected => 4,
    };

    assert_eq!(
        observed_late_authentication.load(Ordering::Acquire),
        authentication == ShutdownAuthentication::Expired
    );
    assert_eq!(
        state.auth_request_count.load(Ordering::Relaxed),
        expected_auth_requests
    );

    match authentication {
        ShutdownAuthentication::Succeeded | ShutdownAuthentication::Retried => {
            shutdown.unwrap();

            let OrderEventAny::Filled(fill) = order.last_event() else {
                panic!("expected fill, was {:?}", order.last_event());
            };

            assert_eq!(order.status(), OrderStatus::Filled);
            assert_eq!(order.filled_qty(), Quantity::from("10"));
            assert_eq!(
                fill.venue_order_id,
                VenueOrderId::from("BTC-SHUTDOWN-CLOSE")
            );
            assert_eq!(fill.trade_id, TradeId::from("SHUTDOWN-CLOSE"));
            assert_eq!(fill.last_qty, Quantity::from("10"));
            assert_eq!(fill.last_px, Price::from("50010.0"));
            assert_eq!(positions_open.len(), 0);
            let positions_closed =
                cache.positions_closed_refs(None, Some(&instrument_id), None, None, None);
            assert_eq!(positions_closed.len(), 1);
            assert_eq!(positions_closed[0].closing_order_id, Some(close_id));
            assert_eq!(positions_closed[0].quantity, Quantity::zero(0));
            assert_eq!(requests.len(), 2);
            assert_eq!(requests[1]["method"], "private/sell");
            assert_eq!(requests[1]["params"]["label"], SHUTDOWN_CLOSE);
            assert_eq!(requests[1]["params"]["reduce_only"], true);
            assert_eq!(requests[1]["params"]["amount"], 10);
            assert_eq!(requests[1]["params"]["instrument_name"], "BTC-PERPETUAL");
        }
        ShutdownAuthentication::Rejected | ShutdownAuthentication::Expired => {
            let OrderEventAny::Rejected(rejection) = order.last_event() else {
                panic!("expected rejection, was {:?}", order.last_event());
            };

            let reason = if authentication == ShutdownAuthentication::Expired {
                let e = shutdown.unwrap_err();
                assert!(
                    e.to_string()
                        .contains("Submission recovery incomplete at shutdown")
                );
                assert!(e.to_string().contains(close_id.as_str()));
                assert!(
                    e.to_string()
                        .contains("strategy CLOSE-001 did not stop before the shutdown deadline")
                );
                "canceled before transmission"
            } else {
                shutdown.unwrap();
                "not authenticated"
            };

            assert_eq!(rejection.reason.as_str(), reason);
            assert_eq!(order.status(), OrderStatus::Rejected);
            assert_eq!(order.filled_qty(), Quantity::zero(0));
            assert_eq!(positions_open.len(), 1);
            assert_eq!(positions_open[0].side, PositionSide::Long);
            assert_eq!(positions_open[0].quantity, Quantity::from("10"));
            assert_eq!(requests.len(), 1);
        }
    }
}

#[rstest]
#[case::all_topics(false)]
#[case::missing_portfolio(true)]
#[tokio::test]
async fn test_exec_connect_waits_for_replacement_socket(#[case] omit_portfolio_ack: bool) {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, client.account_id());
    assert!(!client.is_connected());
    client.connect().await.unwrap();
    assert!(client.is_connected());
    wait_until_async(
        || async { *state.connection_count.lock().await == 1 },
        Duration::from_secs(10),
    )
    .await;
    let attempts_after_connect = state.ws_upgrade_attempts.load(Ordering::SeqCst);

    state.hold_ws_upgrades.store(true, Ordering::SeqCst);
    state.disconnect_trigger.store(true, Ordering::SeqCst);
    wait_until_async(
        || async {
            *state.connection_count.lock().await == 0
                && state.ws_upgrade_attempts.load(Ordering::SeqCst) == attempts_after_connect + 1
        },
        Duration::from_secs(15),
    )
    .await;

    assert!(!client.is_connected());

    let initial_subscriptions = state.subscriptions.lock().await.len();
    let (release_auth, auth_gate) = tokio::sync::oneshot::channel();
    let (release_subscription, subscription_gate) = tokio::sync::oneshot::channel();
    *state.auth_response_gate.lock().await = Some(auth_gate);
    *state.subscription_response_gate.lock().await = Some(subscription_gate);
    state
        .omit_portfolio_ack
        .store(omit_portfolio_ack, Ordering::Relaxed);

    {
        let mut connect_again = std::pin::pin!(client.connect());
        assert!(futures_util::poll!(connect_again.as_mut()).is_pending());
        state.disconnect_trigger.store(false, Ordering::SeqCst);
        state.hold_ws_upgrades.store(false, Ordering::SeqCst);

        tokio::select! {
            biased;
            result = connect_again.as_mut() => panic!("connect returned before authentication: {result:?}"),
            () = wait_until_async(
                || async { state.auth_request_count.load(Ordering::Relaxed) == 2 },
                Duration::from_secs(10),
            ) => {},
        }
        assert!(
            futures_util::poll!(connect_again.as_mut()).is_pending(),
            "connect returned before authentication"
        );
        release_auth.send(()).unwrap();

        tokio::select! {
            biased;
            result = connect_again.as_mut() => panic!("connect returned before private subscriptions: {result:?}"),
            () = wait_until_async(
                || async { state.subscriptions.lock().await.len() == initial_subscriptions + 3 },
                Duration::from_secs(5),
            ) => {},
        }
        assert!(
            futures_util::poll!(connect_again.as_mut()).is_pending(),
            "connect returned before private subscription acknowledgments"
        );
        release_subscription.send(()).unwrap();

        let result = tokio::time::timeout(Duration::from_secs(15), connect_again)
            .await
            .expect("repeated connect exceeded its deadline");

        if omit_portfolio_ack {
            assert!(matches!(
                result.unwrap_err().downcast_ref::<DeribitWsError>(),
                Some(DeribitWsError::Timeout(reason)) if reason == "WebSocket session did not become ready"
            ));
        } else {
            result.unwrap();
        }
    }

    wait_until_async(
        || async { *state.connection_count.lock().await == 1 },
        Duration::from_secs(10),
    )
    .await;
    assert_eq!(
        state.ws_upgrade_attempts.load(Ordering::SeqCst),
        attempts_after_connect + 1
    );
    assert_eq!(client.is_connected(), !omit_portfolio_ack);
    client.disconnect().await.unwrap();
    assert!(!client.is_connected());
    wait_until_async(
        || async { *state.connection_count.lock().await == 0 },
        Duration::from_secs(10),
    )
    .await;
}

#[rstest]
#[tokio::test]
async fn test_exec_stop_reset_reloads_instruments() {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, client.account_id());
    client.connect().await.unwrap();
    let after_first = state.get_instruments_count.load(Ordering::SeqCst);
    assert!(
        after_first >= 1,
        "first connect did not request instruments"
    );

    client.stop().unwrap();
    client.reset().unwrap();
    cache.borrow_mut().reset();
    add_test_account_to_cache(&cache, client.account_id());
    client.connect().await.unwrap();

    let after_second = state.get_instruments_count.load(Ordering::SeqCst);
    assert!(
        after_second > after_first,
        "stopped client did not reload instruments, was {after_first} then {after_second}"
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_exec_reset_without_stop_reloads_instruments() {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, client.account_id());
    client.connect().await.unwrap();
    wait_until_async(
        || async { *state.connection_count.lock().await == 1 },
        Duration::from_secs(10),
    )
    .await;
    let after_first = state.get_instruments_count.load(Ordering::SeqCst);
    let attempts_after_connect = state.ws_upgrade_attempts.load(Ordering::SeqCst);
    assert!(
        after_first >= 1,
        "first connect did not request instruments, was {after_first}"
    );

    client.reset().unwrap();
    cache.borrow_mut().reset();
    add_test_account_to_cache(&cache, client.account_id());
    client.connect().await.unwrap();

    let after_second = state.get_instruments_count.load(Ordering::SeqCst);
    assert!(
        after_second > after_first,
        "reset without stop did not reload instruments, was {after_first} then {after_second}"
    );
    assert_eq!(
        state.ws_upgrade_attempts.load(Ordering::SeqCst),
        attempts_after_connect
    );
    assert_eq!(*state.connection_count.lock().await, 1);
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_exec_reset_reload_failure_retries() {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, client.account_id());
    client.connect().await.unwrap();
    wait_until_async(
        || async { *state.connection_count.lock().await == 1 },
        Duration::from_secs(10),
    )
    .await;
    let attempts_after_connect = state.ws_upgrade_attempts.load(Ordering::SeqCst);

    state.fail_get_instruments.store(true, Ordering::SeqCst);
    client.reset().unwrap();
    cache.borrow_mut().reset();
    add_test_account_to_cache(&cache, client.account_id());
    let failed = client.connect().await;
    assert!(failed.is_err(), "reload failure was {failed:?}");
    assert!(client.is_connected());
    assert_eq!(
        state.ws_upgrade_attempts.load(Ordering::SeqCst),
        attempts_after_connect
    );

    send_trade_notification(&state, &[valid_btc_trade()]).await;

    let event = recv_until(&mut rx, |event| {
        matches!(event, ExecutionEvent::Report(ExecutionReport::Fill(_)))
    })
    .await;

    let ExecutionEvent::Report(ExecutionReport::Fill(fill)) = event else {
        unreachable!();
    };

    assert_eq!(fill.account_id, client.account_id());
    assert_valid_fill(&fill);

    let after_failure = state.get_instruments_count.load(Ordering::SeqCst);
    client.connect().await.unwrap();
    assert!(
        state.get_instruments_count.load(Ordering::SeqCst) > after_failure,
        "retry after a failed reload did not request instruments"
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_external_fill_before_status_reports_opening_status_first() {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, client.account_id());
    client.connect().await.unwrap();
    let mut order = reconciliation_order("BTC-ORDER-VALID", "BTC-PERPETUAL", "filled", 1_000);
    order["label"] = json!("O-VALID");
    order["filled_amount"] = json!(10);
    order["average_price"] = json!(50000.0);
    let order_frame = json!({
        "jsonrpc": "2.0",
        "method": "subscription",
        "params": {"channel": "user.orders.any.any.raw", "data": order},
    });

    *state.notification.lock().await = Some(json!([
        trade_notification(&[valid_btc_trade()]),
        order_frame
    ]));

    let mut reports = Vec::new();
    while reports.len() < 3 {
        let event = recv_until(&mut rx, |event| matches!(event, ExecutionEvent::Report(_))).await;

        let ExecutionEvent::Report(report) = event else {
            unreachable!();
        };

        reports.push(report);
    }

    let [
        ExecutionReport::Order(opening),
        ExecutionReport::Fill(fill),
        ExecutionReport::Order(actual),
    ] = reports.as_slice()
    else {
        panic!("unexpected report order: {reports:?}");
    };

    for report in [opening, actual] {
        assert_eq!(report.venue_order_id, VenueOrderId::from("BTC-ORDER-VALID"));
        assert_eq!(report.client_order_id, Some(ClientOrderId::from("O-VALID")));
        assert_eq!(report.quantity, Quantity::from("10"));
    }

    assert_eq!(opening.order_status, OrderStatus::Accepted);
    assert_eq!(opening.filled_qty, Quantity::from("0"));
    assert_eq!(opening.avg_px, None);
    assert_valid_fill(fill);
    assert_eq!(actual.order_status, OrderStatus::Filled);
    assert_eq!(actual.filled_qty, Quantity::from("10"));
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_option_combo_fill_keeps_negative_price() {
    let (addr, state) = start_test_server().await.unwrap();
    let instrument_id = InstrumentId::from("ETH_USDC-IBUT-29JAN27-1000_1400_1700.DERIBIT");
    let mut config = create_test_exec_config(addr);
    config.load_ids = Some(vec![instrument_id]);
    let (mut client, mut rx, cache) = create_test_execution_client_with_config(config);
    add_test_account_to_cache(&cache, client.account_id());
    client.connect().await.unwrap();

    *state.notification.lock().await = Some(load_json("ws_user_trades_option_combo.json"));

    let event = recv_until(&mut rx, |event| {
        matches!(event, ExecutionEvent::Report(ExecutionReport::Fill(_)))
    })
    .await;

    let ExecutionEvent::Report(ExecutionReport::Fill(fill)) = event else {
        unreachable!();
    };

    assert_eq!(fill.account_id, client.account_id());
    assert_eq!(fill.instrument_id, instrument_id);
    assert_eq!(fill.venue_order_id, VenueOrderId::from("USDC-104817402901"));
    assert_eq!(fill.trade_id, TradeId::from("USDC-307519401"));
    assert_eq!(fill.client_order_id, Some(ClientOrderId::from("O-COMBO")));
    assert_eq!(fill.order_side, OrderSide::Sell);
    assert_eq!(fill.last_qty, Quantity::from("0.3"));
    assert_eq!(fill.last_px, Price::from("-192.6"));
    assert_eq!(fill.commission, Money::from("0.01380000 USDC"));
    assert_eq!(fill.liquidity_side, LiquiditySide::Maker);
    assert_eq!(fill.ts_event, UnixNanos::from_millis(1_798_594_144_048));
    client.disconnect().await.unwrap();
}

#[tokio::test]
async fn test_exec_reload_refreshes_cached_explicit_instrument() {
    let (addr, state) = start_test_server().await.unwrap();
    let mut order = reconciliation_order("SPOT-OPEN", "BTC_USDC", "open", now_millis());
    order["price"] = json!("50000.123");
    set_open_orders(&state, &[order]).await;
    let mut config = create_test_exec_config(addr);
    config.load_ids = Some(vec![InstrumentId::from("BTC_USDC.DERIBIT")]);
    let (mut client, mut rx, cache) = create_test_execution_client_with_config(config);
    add_test_account_to_cache(&cache, client.account_id());
    client.connect().await.unwrap();
    let initial_requests = state.instrument_requests.load(Ordering::SeqCst);

    *state.spot_tick_size.lock().await = Some(json!(0.001));
    client.reset().unwrap();
    client.connect().await.unwrap();

    let orders = client
        .generate_order_status_reports(&order_reports_command(true))
        .await
        .unwrap();
    send_trade_notification(&state, &[spot_trade()]).await;

    let event = recv_until(&mut rx, |event| {
        matches!(event, ExecutionEvent::Report(ExecutionReport::Fill(_)))
    })
    .await;

    let ExecutionEvent::Report(ExecutionReport::Fill(fill)) = event else {
        unreachable!();
    };

    assert_eq!(initial_requests, 1);
    assert_eq!(state.instrument_requests.load(Ordering::SeqCst), 2);
    assert_eq!(state.ws_upgrade_attempts.load(Ordering::SeqCst), 1);
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].price, Some(Price::from("50000.123")));
    assert_eq!(fill.trade_id, TradeId::from("SPOT-VALID"));
    assert_eq!(fill.last_px, Price::from("50000.123"));
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_exec_disconnect_keeps_instrument_fetch_skip() {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, client.account_id());
    client.connect().await.unwrap();
    let after_first = state.get_instruments_count.load(Ordering::SeqCst);

    client.disconnect().await.unwrap();
    client.connect().await.unwrap();

    assert_eq!(
        state.get_instruments_count.load(Ordering::SeqCst),
        after_first
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::started(false)]
#[case::stopped(true)]
#[tokio::test]
async fn test_exec_dispose_closes_socket(#[case] stop_before_connect: bool) {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, client.account_id());
    if stop_before_connect {
        client.stop().unwrap();
    }

    client.connect().await.unwrap();
    wait_until_async(
        || async { *state.connection_count.lock().await == 1 },
        Duration::from_secs(10),
    )
    .await;

    client.dispose().unwrap();

    assert!(!client.is_connected());
    wait_until_async(
        || async { *state.connection_count.lock().await == 0 },
        Duration::from_secs(2),
    )
    .await;
}

#[rstest]
#[case::initial(false)]
#[case::repeated(true)]
#[tokio::test]
async fn test_exec_connect_waits_for_account_registration(#[case] repeated: bool) {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    let account_id = client.account_id();
    if repeated {
        add_test_account_to_cache(&cache, account_id);
        client.connect().await.unwrap();
        cache.borrow_mut().reset();

        while rx.try_recv().is_ok() {}
    }

    let account_state = {
        let mut connect = std::pin::pin!(client.connect());
        let event = tokio::select! {
            biased;
            result = connect.as_mut() => panic!("connect returned before account registration: {result:?}"),
            event = tokio::time::timeout(Duration::from_secs(5), rx.recv()) => event.unwrap().unwrap(),
        };

        let ExecutionEvent::Account(account_state) = event else {
            panic!("expected account state, received {event:?}");
        };

        assert!(
            tokio::time::timeout(Duration::from_millis(200), connect.as_mut())
                .await
                .is_err(),
            "connect must wait while the account cache is empty"
        );

        let account = AccountAny::Margin(MarginAccount::new(account_state.clone(), true));
        cache.borrow_mut().add_account(account).unwrap();
        tokio::time::timeout(Duration::from_secs(5), connect)
            .await
            .unwrap()
            .unwrap();
        account_state
    };

    assert_eq!(account_state.account_id, account_id);
    assert!(state.authenticated.load(Ordering::Relaxed));
    assert_eq!(state.ws_upgrade_attempts.load(Ordering::SeqCst), 1);
    assert!(client.is_connected());

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::initial(false)]
#[case::after_reset(true)]
#[tokio::test]
async fn test_exec_registration_timeout_allows_retry(#[case] after_reset: bool) {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    let account_id = client.account_id();
    if after_reset {
        add_test_account_to_cache(&cache, account_id);
        client.connect().await.unwrap();
        client.reset().unwrap();
        cache.borrow_mut().reset();

        while rx.try_recv().is_ok() {}
    }

    let instruments_before = state.get_instruments_count.load(Ordering::SeqCst);

    let (error, account_state) = {
        let mut connect = std::pin::pin!(client.connect());
        let event = tokio::select! {
            biased;
            result = connect.as_mut() => panic!("connect returned before account registration: {result:?}"),
            event = tokio::time::timeout(Duration::from_secs(5), rx.recv()) => event.unwrap().unwrap(),
        };

        let ExecutionEvent::Account(account_state) = event else {
            panic!("expected account state, received {event:?}");
        };

        tokio::time::pause();
        let result = tokio::time::timeout(Duration::from_secs(15), connect).await;
        tokio::time::resume();
        (result.unwrap().unwrap_err(), account_state)
    };

    assert_eq!(
        error.to_string(),
        format!("timed out waiting for Deribit account {account_id} in cache")
    );
    assert_eq!(client.is_connected(), after_reset);
    assert_eq!(
        state.ws_upgrade_attempts.load(Ordering::SeqCst),
        usize::from(after_reset)
    );

    if after_reset {
        assert_eq!(
            state.get_instruments_count.load(Ordering::SeqCst),
            instruments_before
        );
    }

    cache
        .borrow_mut()
        .add_account(AccountAny::Margin(MarginAccount::new(account_state, true)))
        .unwrap();
    client.connect().await.unwrap();

    assert!(client.is_connected());
    assert_eq!(state.ws_upgrade_attempts.load(Ordering::SeqCst), 1);

    if after_reset {
        assert_eq!(
            state.get_instruments_count.load(Ordering::SeqCst),
            instruments_before + 1
        );
    }

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::venue_valid("valid", true, true, None)]
#[case::venue_only("venue_only", true, true, None)]
#[case::venue_missing_label("missing_label", true, true, None)]
#[case::venue_absent("absent", true, true, None)]
#[case::venue_auth_failure("auth", true, true, Some("13004"))]
#[case::venue_unavailable("unavailable", true, true, Some("503"))]
#[case::venue_malformed("malformed", true, true, Some("JSON error"))]
#[case::venue_missing_result("missing_result", true, true, Some("neither result nor error"))]
#[case::venue_uncached("uncached", true, true, Some("not found"))]
#[case::venue_parse_failure("parse", true, true, Some("Unknown order direction"))]
#[case::venue_classification_failure(
    "classification",
    true,
    true,
    Some("order_type 'trailing_stop'")
)]
#[case::venue_wrong_id("wrong_venue", true, true, Some("venue_order_id=DERIBIT-OTHER"))]
#[case::venue_wrong_label("wrong_client", true, true, Some("client_order_id=Some(\"O-OTHER\")"))]
#[case::venue_wrong_instrument(
    "wrong_instrument",
    true,
    true,
    Some("instrument_id=BTC-27DEC24.DERIBIT")
)]
#[case::client_open("valid", false, true, None)]
#[case::client_closed("closed", false, true, None)]
#[case::client_unscoped("valid", false, false, None)]
#[case::client_empty("empty", false, true, Some("inconclusive"))]
#[case::client_uncached("uncached", false, true, Some("inconclusive"))]
#[case::client_parse_failure("parse", false, true, Some("Unknown order direction"))]
#[case::client_unscoped_uncached("uncached", false, false, Some("unresolved instrument"))]
#[case::client_unscoped_parse_failure("parse", false, false, Some("Unknown order direction"))]
#[case::client_historical_classification_failure(
    "history_classification",
    false,
    true,
    Some("time_in_force 'future_tif'")
)]
#[case::client_auth_failure("auth", false, true, Some("13004"))]
#[case::client_absence_error("absent", false, true, Some("10004"))]
#[case::client_malformed("malformed", false, true, Some("JSON error"))]
#[case::client_wrong_instrument("wrong_instrument", false, true, Some("inconclusive"))]
#[tokio::test]
async fn test_generate_order_status_report(
    #[case] scenario: &str,
    #[case] venue_id: bool,
    #[case] scoped: bool,
    #[case] error: Option<&str>,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("DERIBIT-001"));
    client.connect().await.unwrap();
    state.order_lookup_requests.lock().await.clear();

    let client_order_id = ClientOrderId::from("O-LOOKUP-17");
    let venue_order_id = VenueOrderId::from("DERIBIT-ORDER-1");
    let response = order_lookup_response(scenario, venue_id, client_order_id);

    let first_method = match (venue_id, scoped) {
        (true, _) => "private/get_order_state",
        (false, true) => "private/get_open_orders_by_instrument",
        (false, false) => "private/get_open_orders",
    };

    let method = if matches!(scenario, "closed" | "history_classification") {
        "private/get_order_history_by_instrument"
    } else {
        first_method
    };

    state.order_lookup_responses.lock().await.insert(
        method.to_string(),
        (
            match scenario {
                "unavailable" => StatusCode::SERVICE_UNAVAILABLE,
                "absent" => StatusCode::BAD_REQUEST,
                _ => StatusCode::OK,
            },
            response,
        ),
    );

    let cmd = GenerateOrderStatusReport::new(
        UUID4::new(),
        UnixNanos::default(),
        scoped.then(test_instrument_id),
        (scenario != "venue_only").then_some(client_order_id),
        venue_id.then_some(venue_order_id),
        None,
        None,
        None,
    );

    let result = client.generate_order_status_report(&cmd).await;
    let requests = state.order_lookup_requests.lock().await.clone();
    client.disconnect().await.unwrap();

    let order_status = if scenario == "closed" {
        OrderStatus::Canceled
    } else {
        OrderStatus::Accepted
    };

    let expected_requests = if scenario == "unavailable" { 2 } else { 1 };

    if let Some(message) = error {
        assert!(format!("{:#}", result.unwrap_err()).contains(message));
    } else if scenario == "absent" {
        assert_eq!(result.unwrap(), None);
    } else {
        let report = result.unwrap().unwrap();

        let expected = OrderStatusReport::new(
            AccountId::from("DERIBIT-001"),
            test_instrument_id(),
            (scenario != "missing_label").then_some(client_order_id),
            venue_order_id,
            Some(OrderSide::Buy),
            OrderType::Limit,
            TimeInForce::Gtc,
            order_status,
            Quantity::from("12"),
            Quantity::from("0"),
            UnixNanos::from(1_767_978_363_493_000_000),
            UnixNanos::from(1_767_978_363_493_000_000),
            report.ts_init,
            Some(report.report_id),
        )
        .with_price(Price::from("54321.5"))
        .with_post_only(true);

        assert_eq!(report, expected);
    }

    assert_eq!(requests[0]["method"], first_method);

    if venue_id {
        assert_eq!(requests.len(), expected_requests);
        assert_eq!(requests[0]["params"], json!({"order_id": venue_order_id}));
    } else if scoped && error.is_none() {
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0]["params"]["instrument_name"], "BTC-PERPETUAL");
        assert_eq!(
            requests[1]["method"],
            "private/get_order_history_by_instrument"
        );
        assert_eq!(requests[1]["params"]["include_old"], true);
        assert_eq!(requests[1]["params"]["include_unfilled"], true);
    }
}

#[rstest]
#[case::unrelated_history("O-OTHER", None)]
#[case::matching_history("O-LOOKUP-17", Some("time_in_force 'future_tif'"))]
#[tokio::test]
async fn test_order_lookup_by_client_id_filters_history(
    #[case] history_label: &str,
    #[case] error: Option<&str>,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let mut client = connect_scoped_client(addr, Some(btc_scope())).await;
    let client_order_id = ClientOrderId::from("O-LOOKUP-17");
    let mut history = order_lookup_response(
        "history_classification",
        false,
        ClientOrderId::from(history_label),
    );
    history["result"][0]["order_id"] = json!("BTC-HISTORY-UNMAPPABLE");
    let open = order_lookup_response("valid", false, client_order_id);
    state.order_lookup_responses.lock().await.extend([
        (
            "private/get_open_orders_by_instrument".to_owned(),
            (StatusCode::OK, open),
        ),
        (
            "private/get_order_history_by_instrument".to_owned(),
            (StatusCode::OK, history),
        ),
    ]);

    let command = GenerateOrderStatusReport::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(test_instrument_id()),
        Some(client_order_id),
        None,
        None,
        None,
        None,
    );

    let result = client.generate_order_status_report(&command).await;
    client.disconnect().await.unwrap();

    if let Some(reason) = error {
        assert!(format!("{:#}", result.unwrap_err()).contains(reason));
    } else {
        let report = result.unwrap().unwrap();
        assert_eq!(report.client_order_id, Some(client_order_id));
        assert_eq!(report.venue_order_id, VenueOrderId::from("DERIBIT-ORDER-1"));
        assert_eq!(report.order_status, OrderStatus::Accepted);
    }
}

fn order_lookup_response(scenario: &str, venue_id: bool, client_order_id: ClientOrderId) -> Value {
    let mut order = order_message_result(
        &json!({"params": {"label": client_order_id, "amount": 12, "price": 54321.5}}),
        CommandOrderState::Open,
    );

    match scenario {
        "uncached" => order["instrument_name"] = json!("BTC-UNKNOWN"),
        "parse" => order["direction"] = json!("invalid"),
        "classification" => order["order_type"] = json!("trailing_stop"),
        "history_classification" => {
            order["order_state"] = json!("cancelled");
            order["time_in_force"] = json!("future_tif");
        }
        "wrong_venue" => order["order_id"] = json!("DERIBIT-OTHER"),
        "wrong_client" => order["label"] = json!("O-OTHER"),
        "missing_label" => order["label"] = Value::Null,
        "wrong_instrument" => order["instrument_name"] = json!("BTC-27DEC24"),
        "closed" => order["order_state"] = json!("cancelled"),
        _ => {}
    }

    let result = if venue_id { order } else { json!([order]) };

    match scenario {
        "absent" => json!({"error": {"code": 10004, "message": "order_not_found"}}),
        "auth" => json!({"error": {"code": 13004, "message": "invalid_credentials"}}),
        "unavailable" => json!("service unavailable"),
        "malformed" => json!({"result": {"unexpected": true}}),
        "missing_result" => json!({"jsonrpc": "2.0"}),
        "empty" => json!({"result": []}),
        _ => json!({"result": result}),
    }
}

fn query_order_command(
    client_order_id: ClientOrderId,
    venue_order_id: Option<VenueOrderId>,
) -> QueryOrder {
    QueryOrder::new(
        test_trader_id(),
        Some(*DERIBIT_CLIENT_ID),
        test_strategy_id(),
        test_instrument_id(),
        client_order_id,
        venue_order_id,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    )
}

const QUERIED_ORDER_MS: u64 = 1_700_000_000_000;

fn queried_order_trade(
    client_order_id: ClientOrderId,
    trade_id: &str,
    qty: u64,
    ts_ms: u64,
) -> Value {
    let mut trade = valid_btc_trade();
    trade["trade_id"] = json!(trade_id);
    trade["order_id"] = json!("DERIBIT-ORDER-1");
    trade["label"] = json!(client_order_id);
    trade["amount"] = json!(qty);
    trade["timestamp"] = json!(ts_ms);
    trade
}

fn queried_order(client_order_id: ClientOrderId, order_state: &str, filled: u64) -> Value {
    let mut order = reconciliation_order(
        "DERIBIT-ORDER-1",
        "BTC-PERPETUAL",
        order_state,
        QUERIED_ORDER_MS,
    );
    order["label"] = json!(client_order_id);
    order["filled_amount"] = json!(filled);

    if filled > 0 {
        order["average_price"] = json!("50000.0");
    }

    order
}

fn add_queried_order_to_cache(
    cache: &Rc<RefCell<Cache>>,
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
    ts_init: UnixNanos,
    ts_submitted: Option<UnixNanos>,
) {
    let order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(test_trader_id())
        .strategy_id(test_strategy_id())
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10"))
        .price(Price::from("50000.0"))
        .ts_init(ts_init)
        .build();
    let mut cache = cache.borrow_mut();
    cache.add_order(order, None, None, false).unwrap();

    if let Some(ts_submitted) = ts_submitted {
        let submitted = OrderSubmittedSpec::builder()
            .trader_id(test_trader_id())
            .strategy_id(test_strategy_id())
            .instrument_id(instrument_id)
            .client_order_id(client_order_id)
            .ts_event(ts_submitted)
            .build();
        cache
            .update_order(&OrderEventAny::Submitted(submitted))
            .unwrap();
    }
}

async fn set_order_lookup(state: &TestServerState, method: &str, result: Value) {
    state.order_lookup_responses.lock().await.insert(
        method.to_string(),
        (StatusCode::OK, json!({"result": result})),
    );
}

#[rstest]
#[case::working("open", 0, OrderStatus::Accepted)]
#[case::partially_filled("open", 4, OrderStatus::PartiallyFilled)]
#[case::filled("filled", 10, OrderStatus::Filled)]
#[case::canceled("cancelled", 0, OrderStatus::Canceled)]
#[case::canceled_after_partial_fill("cancelled", 4, OrderStatus::Canceled)]
#[case::rejected("rejected", 0, OrderStatus::Rejected)]
#[tokio::test]
async fn test_query_order_without_venue_order_id_reports_order_and_fills(
    #[case] order_state: &str,
    #[case] filled: u64,
    #[case] status: OrderStatus,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let mut config = create_test_exec_config(addr);
    config.load_ids = Some(vec![InstrumentId::from("ETH-PERPETUAL.DERIBIT")]);
    let (mut client, mut rx, cache) = create_test_execution_client_with_config(config);
    add_test_account_to_cache(&cache, client.account_id());
    client.connect().await.unwrap();
    state.order_lookup_requests.lock().await.clear();
    let client_order_id = ClientOrderId::from("O-QUERY-17");

    let found_by = if order_state == "open" {
        "private/get_open_orders_by_instrument"
    } else {
        "private/get_order_history_by_instrument"
    };

    let mut unrelated = queried_order(ClientOrderId::from("O-OTHER"), order_state, 0);
    unrelated["order_id"] = json!("DERIBIT-ORDER-2");
    let found = queried_order(client_order_id, order_state, filled);
    set_order_lookup(&state, found_by, json!([unrelated, found])).await;

    // Deribit can stamp a trade before its order's creation time
    let trade = queried_order_trade(client_order_id, "T-1", filled, QUERIED_ORDER_MS - 108);
    let mut other = trade.clone();
    other["order_id"] = json!("DERIBIT-ORDER-2");
    other["trade_id"] = json!("T-2");
    *state.user_trades_result.lock().await = trades_result(&[other, trade]);

    client
        .query_order(query_order_command(client_order_id, None))
        .unwrap();

    let mut statuses = Vec::new();
    let mut fills = Vec::new();

    let report = loop {
        match recv_until(&mut rx, |event| matches!(event, ExecutionEvent::Report(_))).await {
            ExecutionEvent::Report(ExecutionReport::Order(report)) => {
                statuses.push((report.order_status, report.filled_qty, fills.len()));

                if report.order_status == status {
                    break report;
                }
            }
            ExecutionEvent::Report(ExecutionReport::Fill(fill)) => fills.push(fill),
            event => panic!("expected an order or fill report, was {event:?}"),
        }
    };

    let requests = state.order_lookup_requests.lock().await.clone();
    client.disconnect().await.unwrap();

    let mut expected = OrderStatusReport::new(
        client.account_id(),
        test_instrument_id(),
        Some(client_order_id),
        VenueOrderId::from("DERIBIT-ORDER-1"),
        Some(OrderSide::Buy),
        OrderType::Limit,
        TimeInForce::Gtc,
        status,
        Quantity::from("10"),
        Quantity::from(filled),
        UnixNanos::from_millis(QUERIED_ORDER_MS),
        UnixNanos::from_millis(QUERIED_ORDER_MS),
        report.ts_init,
        Some(report.report_id),
    )
    .with_price(Price::from("50000.0"));

    if filled > 0 {
        expected.avg_px = Some(dec!(50000));
    }

    assert_eq!(*report, expected);
    assert_eq!(
        statuses,
        if filled > 0 {
            vec![
                (OrderStatus::Accepted, Quantity::from("0"), 0),
                (status, Quantity::from(filled), 1),
            ]
        } else {
            vec![(status, Quantity::from("0"), 0)]
        }
    );
    assert_eq!(
        fills
            .iter()
            .map(|fill| (fill.trade_id, fill.venue_order_id, fill.last_qty))
            .collect::<Vec<_>>(),
        if filled > 0 {
            vec![(
                TradeId::from("T-1"),
                report.venue_order_id,
                Quantity::from(filled),
            )]
        } else {
            vec![]
        }
    );
    assert_eq!(
        requests
            .iter()
            .map(|request| (
                request["method"].as_str().unwrap(),
                request["params"]["instrument_name"].as_str().unwrap()
            ))
            .collect::<Vec<_>>(),
        [
            "private/get_open_orders_by_instrument",
            "private/get_order_history_by_instrument",
        ]
        .map(|method| (method, "BTC-PERPETUAL"))
    );
}

#[rstest]
#[tokio::test]
async fn test_query_order_finds_fill_ahead_of_local_clock() {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, client.account_id());
    client.connect().await.unwrap();
    let client_order_id = ClientOrderId::from("O-QUERY-17");
    let ahead_ms = get_atomic_clock_realtime().get_time_ns().as_millis() + 600_000;
    let mut found = queried_order(client_order_id, "filled", 10);
    found["creation_timestamp"] = json!(ahead_ms);
    found["last_update_timestamp"] = json!(ahead_ms);
    set_order_lookup(
        &state,
        "private/get_order_history_by_instrument",
        json!([found]),
    )
    .await;
    let trade = queried_order_trade(client_order_id, "T-1", 10, ahead_ms);
    *state.user_trades_result.lock().await = trades_result(&[trade]);

    client
        .query_order(query_order_command(client_order_id, None))
        .unwrap();

    let event = recv_until(&mut rx, |event| {
        matches!(event, ExecutionEvent::Report(ExecutionReport::Fill(_)))
    })
    .await;

    client.disconnect().await.unwrap();

    let ExecutionEvent::Report(ExecutionReport::Fill(fill)) = event else {
        panic!("expected a fill report, was {event:?}");
    };

    assert_eq!(fill.trade_id, TradeId::from("T-1"));
    assert_eq!(fill.last_qty, Quantity::from("10"));
    assert_eq!(fill.ts_event, UnixNanos::from_millis(ahead_ms));
}

#[rstest]
#[tokio::test]
async fn test_query_order_with_venue_order_id_skips_lookup() {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, client.account_id());
    client.connect().await.unwrap();
    state.order_lookup_requests.lock().await.clear();
    let client_order_id = ClientOrderId::from("O-QUERY-17");
    let venue_order_id = VenueOrderId::from("DERIBIT-ORDER-1");
    let current = queried_order(client_order_id, "open", 0);
    set_order_lookup(&state, "private/get_order_state", current).await;

    client
        .query_order(query_order_command(client_order_id, Some(venue_order_id)))
        .unwrap();

    let event = recv_until(&mut rx, |event| matches!(event, ExecutionEvent::Report(_))).await;
    let requests = state.order_lookup_requests.lock().await.clone();
    client.disconnect().await.unwrap();

    let ExecutionEvent::Report(ExecutionReport::Order(report)) = event else {
        panic!("expected an order status report, was {event:?}");
    };

    assert_eq!(report.client_order_id, Some(client_order_id));
    assert_eq!(report.venue_order_id, venue_order_id);
    assert_eq!(report.order_status, OrderStatus::Accepted);
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["method"], "private/get_order_state");
    assert_eq!(requests[0]["params"], json!({"order_id": venue_order_id}));
}

#[rstest]
#[case::at_clock_difference_limit("BTC-PERPETUAL.DERIBIT", true, 5_000, true)]
#[case::beyond_clock_difference_limit("BTC-PERPETUAL.DERIBIT", true, 5_001, false)]
#[case::not_submitted_at_limit("BTC-PERPETUAL.DERIBIT", false, 5_000, true)]
#[case::not_submitted_beyond_limit("BTC-PERPETUAL.DERIBIT", false, 5_001, false)]
#[case::other_instrument("ETH-PERPETUAL.DERIBIT", true, 0, false)]
#[tokio::test]
async fn test_query_order_compares_instrument_and_creation_with_cached_order(
    #[case] instrument_id: &str,
    #[case] submitted: bool,
    #[case] created_earlier_ms: u64,
    #[case] is_found: bool,
) {
    let _capture = capture_logs().await;
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, client.account_id());
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let client_order_id = ClientOrderId::from("O-CLOCK-17");
    let compared = UnixNanos::from_millis(QUERIED_ORDER_MS + created_earlier_ms);
    let (ts_init, ts_submitted) = if submitted {
        (UnixNanos::from_millis(QUERIED_ORDER_MS), Some(compared))
    } else {
        (compared, None)
    };

    add_queried_order_to_cache(
        &cache,
        InstrumentId::from(instrument_id),
        client_order_id,
        ts_init,
        ts_submitted,
    );
    set_order_lookup(
        &state,
        "private/get_open_orders_by_instrument",
        json!([queried_order(client_order_id, "open", 0)]),
    )
    .await;

    client
        .query_order(query_order_command(client_order_id, None))
        .unwrap();

    let warnings = || {
        messages()
            .into_iter()
            .filter(|(level, message)| {
                *level == log::Level::Warn
                    && message.contains(client_order_id.as_str())
                    && message.contains("found 0 matching orders")
            })
            .count()
    };

    let mut report = None;
    wait_until_async(
        || {
            report = report.take().or_else(|| rx.try_recv().ok());
            let is_done = report.is_some() || warnings() > 0;
            async move { is_done }
        },
        Duration::from_secs(5),
    )
    .await;

    client.disconnect().await.unwrap();

    let reported = match report {
        Some(ExecutionEvent::Report(ExecutionReport::Order(report))) => Some(report.venue_order_id),
        None => None,
        event => panic!("expected an order status report, was {event:?}"),
    };

    assert_eq!(
        reported,
        is_found.then(|| VenueOrderId::from("DERIBIT-ORDER-1"))
    );
    assert_eq!(warnings(), usize::from(!is_found));
}

#[rstest]
#[case::absent("empty", 2)]
#[case::failed("auth", 1)]
#[case::malformed("malformed", 1)]
#[case::wrong_label("wrong_client", 2)]
#[case::wrong_instrument("wrong_instrument", 2)]
#[case::label_shared("label_shared", 2)]
#[case::older_order("older_order", 2)]
#[case::older_order_unsupported("older_order_unsupported", 2)]
#[case::other_side("other_side", 2)]
#[case::fills_missing("fills_missing", 2)]
#[case::fills_exceed_quantity("fills_exceed_quantity", 2)]
#[tokio::test]
async fn test_query_order_unresolved_lookup_leaves_order_for_next_query(
    #[case] scenario: &str,
    #[case] lookup_requests: usize,
) {
    let _capture = capture_logs().await;
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, client.account_id());
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    state.order_lookup_requests.lock().await.clear();
    let client_order_id = ClientOrderId::from("O-LOOKUP-17");

    let response = if let "fills_missing" | "fills_exceed_quantity" = scenario {
        let qty = if scenario == "fills_missing" { 3 } else { 11 };
        let trade = queried_order_trade(client_order_id, "T-1", qty, QUERIED_ORDER_MS);
        *state.user_trades_result.lock().await = trades_result(&[trade]);
        json!({"result": [queried_order(client_order_id, "open", 4)]})
    } else if scenario == "label_shared" {
        let mut other = queried_order(client_order_id, "open", 0);
        other["order_id"] = "OTHER-ORDER".into();
        json!({"result": [queried_order(client_order_id, "open", 0), other]})
    } else if scenario == "other_side" {
        let mut other = queried_order(client_order_id, "open", 0);
        other["direction"] = "sell".into();
        json!({"result": [other]})
    } else {
        order_lookup_response(
            if scenario.starts_with("older_order") {
                "empty"
            } else {
                scenario
            },
            false,
            client_order_id,
        )
    };

    state.order_lookup_responses.lock().await.insert(
        "private/get_open_orders_by_instrument".to_string(),
        (StatusCode::OK, response),
    );

    if scenario == "other_side" || scenario.starts_with("older_order") {
        let ts_submitted = UnixNanos::from_millis(QUERIED_ORDER_MS);
        add_queried_order_to_cache(
            &cache,
            test_instrument_id(),
            client_order_id,
            ts_submitted,
            Some(ts_submitted),
        );
    }

    if scenario.starts_with("older_order") {
        // The history keeps this order for the second query
        let mut older = queried_order(client_order_id, "cancelled", 0);
        older["order_id"] = "OLDER-ORDER".into();
        older["creation_timestamp"] = json!(QUERIED_ORDER_MS - 60_000);
        older["last_update_timestamp"] = json!(QUERIED_ORDER_MS - 50_000);

        if scenario == "older_order_unsupported" {
            older["order_type"] = "trailing_stop".into();
        }

        set_order_lookup(
            &state,
            "private/get_order_history_by_instrument",
            json!([older]),
        )
        .await;
    }

    client
        .query_order(query_order_command(client_order_id, None))
        .unwrap();

    let warnings = || {
        messages()
            .into_iter()
            .filter(|(level, message)| {
                *level == log::Level::Warn && message.contains(client_order_id.as_str())
            })
            .count()
    };

    wait_until_async(|| async { warnings() == 1 }, Duration::from_secs(5)).await;
    let failed_requests = state.order_lookup_requests.lock().await.len();
    let event_after_failure = rx.try_recv().ok().map(|event| format!("{event:?}"));

    set_order_lookup(
        &state,
        "private/get_open_orders_by_instrument",
        json!([queried_order(client_order_id, "open", 0)]),
    )
    .await;
    client
        .query_order(query_order_command(client_order_id, None))
        .unwrap();
    let event = recv_until(&mut rx, |_| true).await;
    client.disconnect().await.unwrap();

    assert_eq!(failed_requests, lookup_requests);
    assert_eq!(event_after_failure, None);
    assert!(
        matches!(&event, ExecutionEvent::Report(ExecutionReport::Order(report))
            if report.client_order_id == Some(client_order_id)
                && report.venue_order_id == VenueOrderId::from("DERIBIT-ORDER-1")
                && report.order_status == OrderStatus::Accepted),
        "unexpected event {event:?}"
    );
    assert_eq!(warnings(), 1);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FillArrival {
    BeforeLookup,
    DuringOrderLookup,
    DuringFillLookup,
    AfterReport,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Submission {
    ReplyLost,
    ReplyLate,
    Untracked,
}

#[rstest]
#[case::before_lookup(FillArrival::BeforeLookup, &[10], 10)]
#[case::during_order_lookup(FillArrival::DuringOrderLookup, &[10], 10)]
#[case::during_fill_lookup(FillArrival::DuringFillLookup, &[10], 10)]
#[case::after_report(FillArrival::AfterReport, &[10], 0)]
#[case::after_report_shows_fill(FillArrival::AfterReport, &[10], 10)]
#[case::partial_before_lookup(FillArrival::BeforeLookup, &[4], 4)]
#[case::partial_during_fill_lookup(FillArrival::DuringFillLookup, &[4], 4)]
#[case::partial_after_report(FillArrival::AfterReport, &[4], 0)]
#[case::partial_after_report_shows_fill(FillArrival::AfterReport, &[4], 4)]
#[case::second_trade_between_reads(FillArrival::AfterReport, &[4, 6], 4)]
#[case::second_partial_between_reads(FillArrival::AfterReport, &[4, 3], 4)]
#[tokio::test]
async fn test_query_order_after_lost_submit_reply_counts_fills_once(
    #[case] arrival: FillArrival,
    #[case] trade_qtys: &[u64],
    #[case] reported_qty: u64,
    #[values(Submission::ReplyLost, Submission::ReplyLate, Submission::Untracked)]
    submission: Submission,
) {
    let (addr, state) = start_test_server().await.unwrap();
    state.command_responses.lock().await.submit = CommandResponse::AmbiguousFailure;

    let node = LiveNodeBuilder::new(test_trader_id(), Environment::Live)
        .unwrap()
        .build()
        .unwrap();
    let engine = node.kernel().exec_engine.clone();
    let engine_cache = node.kernel().cache.clone();
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, client.account_id());
    add_test_account_to_cache(&engine_cache, client.account_id());

    let definition = load_json("http_get_instrument.json")["result"].to_string();
    let instrument = parse_deribit_instrument_any(
        &serde_json::from_str(&definition).unwrap(),
        UnixNanos::default(),
        UnixNanos::default(),
    )
    .unwrap()
    .unwrap();
    engine_cache
        .borrow_mut()
        .add_instrument(instrument)
        .unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let client_order_id = ClientOrderId::from("O-LOST-REPLY");
    let order = add_sized_limit_order_to_cache(
        &cache,
        client_order_id,
        Quantity::from("10"),
        Price::from("50000.0"),
    );
    engine_cache
        .borrow_mut()
        .add_order(order.clone(), None, Some(*DERIBIT_CLIENT_ID), false)
        .unwrap();

    let tracked = submission != Submission::Untracked;
    if tracked {
        client.submit_order(submit_order_command(&order)).unwrap();
        wait_for_command_requests(&state.command_request_count, 1).await;
    } else {
        let submitted = TestOrderEventStubs::submitted(&order, client.account_id());
        engine.borrow_mut().process(&submitted);
    }

    let order_state = |qty| if qty == 10 { "filled" } else { "open" };
    let found = queried_order(client_order_id, order_state(reported_qty), reported_qty);
    set_order_lookup(
        &state,
        "private/get_open_orders_by_instrument",
        json!([found]),
    )
    .await;

    let mut traded_qty = 0;
    let trades: Vec<_> = trade_qtys
        .iter()
        .enumerate()
        .map(|(i, qty)| {
            traded_qty += qty;
            let mut trade =
                queried_order_trade(client_order_id, &format!("T-{i}"), *qty, QUERIED_ORDER_MS);
            trade["state"] = order_state(traded_qty).into();
            trade
        })
        .collect();

    *state.user_trades_result.lock().await = trades_result(&trades);

    let apply = |event: &ExecutionEvent| match event {
        ExecutionEvent::Order(event) => engine.borrow_mut().process(event),
        ExecutionEvent::Report(report) => engine.borrow_mut().reconcile_execution_report(report),
        _ => {}
    };

    let last_trade_id = TradeId::from(format!("T-{}", trades.len() - 1).as_str());

    let is_last_fill = |event: &ExecutionEvent| match event {
        ExecutionEvent::Order(OrderEventAny::Filled(fill)) => fill.trade_id == last_trade_id,
        ExecutionEvent::Report(ExecutionReport::Fill(fill)) => fill.trade_id == last_trade_id,
        _ => false,
    };

    let is_query_report = |event: &ExecutionEvent| {
        matches!(event, ExecutionEvent::Report(ExecutionReport::Order(report))
            if report.filled_qty == Quantity::from(reported_qty))
    };

    // A working status adds nothing to an order that its trade already accepted
    let is_superseded = tracked && arrival != FillArrival::AfterReport && reported_qty < 10;
    let (release, gate) = tokio::sync::oneshot::channel();

    match arrival {
        FillArrival::BeforeLookup if tracked => {
            send_trade_notification(&state, &trades).await;
            apply_until(&mut rx, apply, is_last_fill).await;

            // An open gate shows when the lookup reads the fills
            let (open, gate) = tokio::sync::oneshot::channel();
            open.send(()).unwrap();
            *state.user_trades_response_gate.lock().await = Some(gate);
        }
        FillArrival::BeforeLookup => send_trade_notification(&state, &trades).await,
        FillArrival::DuringOrderLookup => {
            *state.open_orders_response_gate.lock().await = Some(gate);
        }
        FillArrival::DuringFillLookup => {
            *state.user_trades_response_gate.lock().await = Some(gate);
        }
        FillArrival::AfterReport => {}
    }

    client
        .query_order(query_order_command(client_order_id, None))
        .unwrap();

    if matches!(
        arrival,
        FillArrival::DuringOrderLookup | FillArrival::DuringFillLookup
    ) {
        send_trade_notification(&state, &trades).await;

        if tracked {
            apply_until(&mut rx, apply, is_last_fill).await;
        }

        release.send(()).unwrap();
    }

    if is_superseded {
        wait_until_async(
            || async { state.user_trades_response_gate.lock().await.is_none() },
            Duration::from_secs(5),
        )
        .await;
    } else {
        apply_until(&mut rx, apply, is_query_report).await;
    }

    if arrival == FillArrival::AfterReport {
        send_trade_notification(&state, &trades).await;
    }

    if submission == Submission::ReplyLate {
        let request = state.command_requests.lock().await[0].clone();
        let mut frames = state.notification.lock().await;
        let mut queued: Vec<_> = frames.take().into_iter().collect();
        queued.push(json!({
            "jsonrpc": "2.0",
            "id": request["id"],
            "result": {"order": queried_order(client_order_id, "open", 0), "trades": []},
        }));
        *frames = Some(json!(queued));
    }

    // A repeat report of the final state must change nothing
    let filled_qty: u64 = trade_qtys.iter().sum();
    if !tracked || filled_qty == 10 {
        let found = queried_order(client_order_id, order_state(filled_qty), filled_qty);
        set_order_lookup(
            &state,
            "private/get_open_orders_by_instrument",
            json!([found]),
        )
        .await;
        client
            .query_order(query_order_command(client_order_id, None))
            .unwrap();
        apply_until(&mut rx, apply, |event| {
            matches!(event, ExecutionEvent::Report(ExecutionReport::Order(report))
                if report.filled_qty == Quantity::from(filled_qty))
        })
        .await;
    }

    // The portfolio update marks the end of the frames sent before it
    wait_until_async(
        || async { state.notification.lock().await.is_none() },
        Duration::from_secs(5),
    )
    .await;
    let mut portfolio = load_json("ws_portfolio.json");
    portfolio["params"]["data"]["balance"] = json!(77.0);
    portfolio["params"]["data"]["margin_balance"] = json!(77.0);
    portfolio["params"]["data"]["equity"] = json!(77.0);
    *state.notification.lock().await = Some(portfolio);
    apply_until(&mut rx, apply, |event| {
        matches!(event, ExecutionEvent::Account(account)
            if account.balances.iter().any(|balance| balance.total.as_decimal() == dec!(77)))
    })
    .await;

    client.disconnect().await.unwrap();

    while let Ok(event) = rx.try_recv() {
        apply(&event);
    }

    let engine_cache = engine_cache.borrow();
    let order = engine_cache.order(&client_order_id).unwrap();
    let positions =
        engine_cache.positions_refs(None, Some(&test_instrument_id()), None, None, None);
    assert_eq!(order.filled_qty(), Quantity::from(filled_qty));
    assert_eq!(
        order
            .trade_ids()
            .into_iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        (0..trades.len())
            .map(|i| format!("T-{i}"))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        order.venue_order_id(),
        Some(VenueOrderId::from("DERIBIT-ORDER-1"))
    );
    assert_eq!(
        order.status(),
        if filled_qty == 10 {
            OrderStatus::Filled
        } else {
            OrderStatus::PartiallyFilled
        }
    );
    assert_eq!(
        order
            .events()
            .into_iter()
            .map(OrderEventAny::event_type)
            .collect::<Vec<_>>(),
        [
            OrderEventType::Initialized,
            OrderEventType::Submitted,
            OrderEventType::Accepted,
        ]
        .into_iter()
        .chain(trades.iter().map(|_| OrderEventType::Filled))
        .collect::<Vec<_>>()
    );
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].quantity, Quantity::from(filled_qty));
}

async fn apply_until(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    apply: impl Fn(&ExecutionEvent),
    is_last: impl Fn(&ExecutionEvent) -> bool,
) {
    recv_until(rx, |event| {
        apply(event);
        is_last(event)
    })
    .await;
}

#[tokio::test]
async fn test_generate_order_status_report_requires_identifier() {
    let (addr, state) = start_test_server().await.unwrap();
    let (client, _rx, _cache) = create_test_execution_client(addr);

    let cmd = GenerateOrderStatusReport::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(test_instrument_id()),
        None,
        None,
        None,
        None,
        None,
    );

    let result = client.generate_order_status_report(&cmd).await;

    assert_eq!(
        result.unwrap_err().to_string(),
        "Order lookup requires a client order ID or venue order ID"
    );
    assert_eq!(state.order_lookup_requests.lock().await.len(), 0);
}

async fn finish_report_task<T>(task: ExecutionReportTask<T>) -> anyhow::Result<T> {
    let core_thread = std::thread::current().id();

    let worker = nautilus_common::live::get_runtime().spawn(async move {
        task.collection.await;
        std::thread::current().id()
    });

    assert_ne!(worker.await.unwrap(), core_thread);
    (task.finish)()
}

fn assert_report_pairs_match(
    before: UnixNanos,
    after: UnixNanos,
    pairs: impl IntoIterator<Item = (Value, Value)>,
) {
    for (mut inline, mut worker) in pairs {
        for report in [&mut inline, &mut worker] {
            let ts_init: UnixNanos = serde_json::from_value(report["ts_init"].clone()).unwrap();
            assert!((before..=after).contains(&ts_init));
            let fields = report.as_object_mut().unwrap();
            fields.remove("report_id");
            fields.remove("ts_init");

            if fields.contains_key("position_side") {
                let ts_last: UnixNanos =
                    serde_json::from_value(fields.remove("ts_last").unwrap()).unwrap();
                assert!((before..=after).contains(&ts_last));
            }
        }

        assert_eq!(worker, inline);
    }
}

#[tokio::test]
async fn test_report_tasks_match_inline_fields() {
    let (addr, state) = start_test_server().await.unwrap();
    let btc = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    let ts_ms = now_millis();
    let client_order_id = ClientOrderId::from("O-LOOKUP-17");
    let venue_order_id = VenueOrderId::from("DERIBIT-ORDER-1");

    state.order_lookup_responses.lock().await.insert(
        "private/get_open_orders_by_instrument".to_string(),
        (
            StatusCode::OK,
            json!({"result": [reconciliation_order("BTC-OPEN", "BTC-PERPETUAL", "open", ts_ms)]}),
        ),
    );
    state.order_lookup_responses.lock().await.insert(
        "private/get_order_state".to_string(),
        (
            StatusCode::OK,
            order_lookup_response("valid", true, client_order_id),
        ),
    );
    *state.positions_result.lock().await =
        Some(json!([reconciliation_position("BTC-PERPETUAL", 50)]));
    *state.user_trades_result.lock().await = trades_result(&[valid_btc_trade()]);

    let mut client = connect_scoped_client(addr, Some(btc_scope())).await;

    let single = GenerateOrderStatusReport::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(btc),
        Some(client_order_id),
        Some(venue_order_id),
        None,
        None,
        None,
    );

    let bulk = GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        true,
        Some(btc),
        None,
        None,
        None,
        None,
        None,
    );

    let fills = fill_command(Some(btc), None);
    let positions = position_reports_command(None);

    let before = get_atomic_clock_realtime().get_time_ns();
    let inline_single = client
        .generate_order_status_report(&single)
        .await
        .unwrap()
        .unwrap();
    let worker_single =
        finish_report_task(client.generate_order_status_report_task(&single).unwrap())
            .await
            .unwrap()
            .unwrap();
    let inline_bulk = client.generate_order_status_reports(&bulk).await.unwrap();
    let worker_bulk = finish_report_task(client.generate_order_status_reports_task(&bulk).unwrap())
        .await
        .unwrap();
    let inline_fills = client.generate_fill_reports(fills.clone()).await.unwrap();
    let worker_fills = finish_report_task(client.generate_fill_reports_task(&fills).unwrap())
        .await
        .unwrap();
    let inline_positions = client
        .generate_position_status_reports(&positions)
        .await
        .unwrap();
    let worker_positions = finish_report_task(
        client
            .generate_position_status_reports_task(&positions)
            .unwrap(),
    )
    .await
    .unwrap();
    let after = get_atomic_clock_realtime().get_time_ns();
    client.disconnect().await.unwrap();

    assert_eq!(inline_bulk.len(), 1);
    assert_eq!(worker_bulk.len(), 1);
    assert_eq!(inline_fills.len(), 1);
    assert_eq!(worker_fills.len(), 1);
    assert_eq!(inline_positions.len(), 1);
    assert_eq!(worker_positions.len(), 1);

    let pairs = [
        (
            serde_json::to_value(inline_single).unwrap(),
            serde_json::to_value(worker_single).unwrap(),
        ),
        (
            serde_json::to_value(&inline_bulk[0]).unwrap(),
            serde_json::to_value(&worker_bulk[0]).unwrap(),
        ),
        (
            serde_json::to_value(&inline_fills[0]).unwrap(),
            serde_json::to_value(&worker_fills[0]).unwrap(),
        ),
        (
            serde_json::to_value(&inline_positions[0]).unwrap(),
            serde_json::to_value(&worker_positions[0]).unwrap(),
        ),
    ];

    assert_report_pairs_match(before, after, pairs);
}

#[tokio::test]
async fn test_report_tasks_match_inline_errors() {
    let (addr, state) = start_test_server().await.unwrap();

    let (unconnected_client, _rx, _cache) = create_test_execution_client(addr);

    let missing_ids = GenerateOrderStatusReport::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(test_instrument_id()),
        None,
        None,
        None,
        None,
        None,
    );

    let inline_error = unconnected_client
        .generate_order_status_report(&missing_ids)
        .await
        .unwrap_err()
        .to_string();
    let worker_error = finish_report_task(
        unconnected_client
            .generate_order_status_report_task(&missing_ids)
            .unwrap(),
    )
    .await
    .unwrap_err()
    .to_string();
    assert_eq!(
        inline_error,
        "Order lookup requires a client order ID or venue order ID"
    );
    assert_eq!(worker_error, inline_error);

    state.order_lookup_responses.lock().await.insert(
        "private/get_order_state".to_string(),
        (
            StatusCode::BAD_REQUEST,
            order_lookup_response("absent", true, ClientOrderId::from("O-LOOKUP-17")),
        ),
    );

    let absent = GenerateOrderStatusReport::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(test_instrument_id()),
        None,
        Some(VenueOrderId::from("DERIBIT-ORDER-1")),
        None,
        None,
        None,
    );

    let inline_absent = unconnected_client
        .generate_order_status_report(&absent)
        .await
        .unwrap();
    let worker_absent = finish_report_task(
        unconnected_client
            .generate_order_status_report_task(&absent)
            .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(inline_absent, None);
    assert_eq!(worker_absent, None);

    let mut client = connect_scoped_client(addr, None).await;
    let ts_ms = now_millis();
    set_open_orders(
        &state,
        &[reconciliation_order(
            "ETH-OPEN",
            "ETH-PERPETUAL",
            "open",
            ts_ms,
        )],
    )
    .await;
    let bulk = order_reports_command(true);
    let inline_error = client
        .generate_order_status_reports(&bulk)
        .await
        .unwrap_err()
        .to_string();
    let worker_error =
        finish_report_task(client.generate_order_status_reports_task(&bulk).unwrap())
            .await
            .unwrap_err()
            .to_string();
    client.disconnect().await.unwrap();

    assert!(
        inline_error
            .contains("Open order ETH-OPEN has unresolved instrument ETH-PERPETUAL.DERIBIT"),
        "error was: {inline_error}"
    );
    assert_eq!(worker_error, inline_error);
}

#[tokio::test]
async fn test_report_tasks_apply_reconciliation_scope() {
    let (addr, state) = start_test_server().await.unwrap();
    let ts_ms = now_millis();

    set_open_orders(
        &state,
        &[
            reconciliation_order("BTC-OPEN", "BTC-PERPETUAL", "open", ts_ms),
            reconciliation_order("ETH-OPEN", "ETH-PERPETUAL", "open", ts_ms),
        ],
    )
    .await;
    let mut recent_eth = uncached_eth_trade();
    recent_eth["timestamp"] = json!(ts_ms);
    *state.user_trades_result.lock().await = trades_result(&[valid_btc_trade(), recent_eth]);
    *state.positions_result.lock().await = Some(json!([
        reconciliation_position("BTC-PERPETUAL", 50),
        reconciliation_position("ETH-PERPETUAL", 2),
    ]));

    let mut client = connect_scoped_client(addr, Some(btc_scope())).await;

    let bulk = order_reports_command(true);
    let fills = fill_command(None, None);
    let positions = position_reports_command(None);

    let single = GenerateOrderStatusReport::new(
        UUID4::new(),
        UnixNanos::default(),
        None,
        Some(ClientOrderId::from("BTC-OPEN")),
        None,
        None,
        None,
        None,
    );

    let before = get_atomic_clock_realtime().get_time_ns();
    let inline_single = client
        .generate_order_status_report(&single)
        .await
        .unwrap()
        .unwrap();
    let worker_single =
        finish_report_task(client.generate_order_status_report_task(&single).unwrap())
            .await
            .unwrap()
            .unwrap();
    let inline_bulk = client.generate_order_status_reports(&bulk).await.unwrap();
    let worker_bulk = finish_report_task(client.generate_order_status_reports_task(&bulk).unwrap())
        .await
        .unwrap();
    let inline_fills = client.generate_fill_reports(fills.clone()).await.unwrap();
    let worker_fills = finish_report_task(client.generate_fill_reports_task(&fills).unwrap())
        .await
        .unwrap();
    let inline_positions = client
        .generate_position_status_reports(&positions)
        .await
        .unwrap();
    let worker_positions = finish_report_task(
        client
            .generate_position_status_reports_task(&positions)
            .unwrap(),
    )
    .await
    .unwrap();
    let after = get_atomic_clock_realtime().get_time_ns();
    client.disconnect().await.unwrap();

    assert_eq!(inline_single.venue_order_id, VenueOrderId::from("BTC-OPEN"));
    assert_eq!(inline_bulk.len(), 1);
    assert_eq!(worker_bulk.len(), 1);
    assert_eq!(inline_fills.len(), 1);
    assert_eq!(worker_fills.len(), 1);
    assert_eq!(inline_positions.len(), 1);
    assert_eq!(worker_positions.len(), 1);

    let pairs = [
        (
            serde_json::to_value(inline_single).unwrap(),
            serde_json::to_value(worker_single).unwrap(),
        ),
        (
            serde_json::to_value(&inline_bulk[0]).unwrap(),
            serde_json::to_value(&worker_bulk[0]).unwrap(),
        ),
        (
            serde_json::to_value(&inline_fills[0]).unwrap(),
            serde_json::to_value(&worker_fills[0]).unwrap(),
        ),
        (
            serde_json::to_value(&inline_positions[0]).unwrap(),
            serde_json::to_value(&worker_positions[0]).unwrap(),
        ),
    ];

    assert_report_pairs_match(before, after, pairs);
}

#[rstest]
#[case::failed_lookup(13004, None)]
#[case::definitive_absence(10004, Some(OrderStatus::Rejected))]
#[tokio::test]
async fn test_recovery_order_lookup_preserves_failure(
    #[case] code: i64,
    #[case] terminal: Option<OrderStatus>,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("DERIBIT-001"));
    client.connect().await.unwrap();
    state.order_lookup_responses.lock().await.insert(
        "private/get_order_state".to_string(),
        (StatusCode::OK, json!({"error": {"code": code, "message": if code == 10004 { "order_not_found" } else { "invalid_credentials" }}})),
    );
    let client_order_id = ClientOrderId::from("O-RECOVERY-23");
    let venue_order_id = VenueOrderId::from("DERIBIT-ORDER-1");
    let order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(test_trader_id())
        .strategy_id(test_strategy_id())
        .instrument_id(test_instrument_id())
        .client_order_id(client_order_id)
        .quantity(Quantity::from("12"))
        .price(Price::from("54321.5"))
        .build();
    let submitted = TestOrderEventStubs::submitted(&order, client.account_id());
    let accepted = TestOrderEventStubs::accepted(&order, client.account_id(), venue_order_id);
    cache
        .borrow_mut()
        .add_order(order, None, Some(client.client_id()), false)
        .unwrap();
    cache.borrow_mut().update_order(&submitted).unwrap();
    cache.borrow_mut().update_order(&accepted).unwrap();
    let clock = Rc::new(RefCell::new(VirtualClock::new()));

    let mut manager = ExecutionManager::new(
        clock,
        cache.clone(),
        ExecutionManagerConfig {
            open_check_threshold_ns: DurationNanos::ZERO,
            open_check_missing_retries: 1,
            open_check_open_only: false,
            single_order_query_delay_ms: 0,
            ..Default::default()
        },
    )
    .unwrap();

    let events = manager.check_open_orders(&[&client]).await;
    for event in &events {
        cache.borrow_mut().update_order(event).unwrap();
    }

    let status = cache.borrow().order(&client_order_id).unwrap().status();
    let requests = state.order_lookup_requests.lock().await.clone();
    client.disconnect().await.unwrap();

    assert_eq!(events.len(), usize::from(terminal.is_some()));
    assert_eq!(status, terminal.unwrap_or(OrderStatus::Accepted));
    assert_eq!(
        requests
            .iter()
            .filter(|request| request["method"] == "private/get_order_state")
            .count(),
        1
    );

    if let Some(event) = events.first() {
        assert!(matches!(event, OrderEventAny::Rejected(rejected)
            if rejected.client_order_id == client_order_id && rejected.reason == "NOT_FOUND_AT_VENUE"));
    }
}

#[rstest]
#[tokio::test]
async fn test_generate_position_status_reports_with_fractional_leverage() {
    let (addr, _state) = start_test_server().await.unwrap();
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("DERIBIT-001"));

    client.connect().await.unwrap();

    let cmd = position_reports_command(None);

    let reports = client.generate_position_status_reports(&cmd).await.unwrap();

    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].account_id, AccountId::from("DERIBIT-001"));
    assert_eq!(reports[0].instrument_id, test_instrument_id());
    assert_eq!(reports[0].position_side, PositionSide::Long);
    assert_eq!(reports[0].quantity, Quantity::from("50"));
    assert_eq!(reports[0].signed_decimal_qty, dec!(50));
    assert_eq!(reports[0].venue_position_id, None);
    assert_eq!(reports[0].avg_px_open, Some(dec!(7440.18)));

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::ambiguous(CommandResponse::AmbiguousFailure, "ambiguous-submit-test-001")]
#[case::malformed(CommandResponse::MalformedSuccess, "parse-fail-submit-test-001")]
#[tokio::test]
async fn test_non_definitive_submit_failure_does_not_emit_order_rejected(
    #[case] response: CommandResponse,
    #[case] client_order_id: &str,
) {
    let (client, mut rx, cache, request_count) =
        connected_client_with_command_responses(CommandResponses {
            submit: response,
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new(client_order_id);
    let order_any = add_limit_order_to_cache(&cache, client_order_id, TimeInForce::Gtc);

    client
        .submit_order(submit_order_command(&order_any))
        .unwrap();

    wait_for_command_requests(&request_count, 1).await;

    assert_no_order_event_matching(&mut rx, |event| {
        matches!(
            event,
            OrderEventAny::Rejected(event) if event.client_order_id == client_order_id
        )
    })
    .await;
}

#[rstest]
#[tokio::test]
async fn test_explicit_venue_submit_rejection_emits_order_rejected() {
    let (client, mut rx, cache, _request_count) =
        connected_client_with_command_responses(CommandResponses {
            submit: CommandResponse::VenueReject {
                code: 10044,
                message: "post_only_reject",
            },
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new("venue-submit-reject-test-001");
    let order_any = add_limit_order_to_cache(&cache, client_order_id, TimeInForce::Gtc);

    client
        .submit_order(submit_order_command(&order_any))
        .unwrap();

    match recv_until(&mut rx, |event| {
        matches!(
            event,
            ExecutionEvent::Order(OrderEventAny::Rejected(event))
                if event.client_order_id == client_order_id
        )
    })
    .await
    {
        ExecutionEvent::Order(OrderEventAny::Rejected(event)) => {
            assert_eq!(event.client_order_id, client_order_id);
            assert!(event.reason.contains("post_only_reject"));
            assert!(!event.due_post_only);
        }
        other => panic!("Expected Rejected event, was {other:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_post_only_venue_code_sets_due_post_only_once() {
    let (client, mut rx, cache, request_count) =
        connected_client_with_command_responses(CommandResponses {
            submit: CommandResponse::VenueReject {
                code: 11054,
                message: "post_only_reject",
            },
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new("post-only-code-001");
    let order_any = add_limit_order_to_cache(&cache, client_order_id, TimeInForce::Gtc);

    client
        .submit_order(submit_order_command(&order_any))
        .unwrap();

    match recv_until(&mut rx, |event| {
        matches!(
            event,
            ExecutionEvent::Order(OrderEventAny::Rejected(event))
                if event.client_order_id == client_order_id
        )
    })
    .await
    {
        ExecutionEvent::Order(OrderEventAny::Rejected(event)) => {
            assert_eq!(event.reason.as_str(), "post_only_reject");
            assert!(event.due_post_only);
        }
        other => panic!("Expected Rejected event, was {other:?}"),
    }

    assert_eq!(request_count.load(Ordering::Relaxed), 1);
    assert_no_order_event_matching(&mut rx, |event| {
        matches!(
            event,
            OrderEventAny::Rejected(event) if event.client_order_id == client_order_id
        )
    })
    .await;
}

#[rstest]
#[tokio::test]
async fn test_rate_limit_submit_stays_in_flight() {
    let (client, mut rx, cache, request_count) =
        connected_client_with_command_responses(CommandResponses {
            submit: CommandResponse::VenueReject {
                code: 10028,
                message: "too_many_requests",
            },
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new("rate-limit-submit-001");
    let order_any = add_limit_order_to_cache(&cache, client_order_id, TimeInForce::Gtc);

    client
        .submit_order(submit_order_command(&order_any))
        .unwrap();

    wait_for_command_requests(&request_count, 1).await;
    assert_eq!(request_count.load(Ordering::Relaxed), 1);
    assert_no_order_event_matching(&mut rx, |event| {
        matches!(
            event,
            OrderEventAny::Rejected(event) if event.client_order_id == client_order_id
        )
    })
    .await;
}

#[rstest]
#[tokio::test]
async fn test_local_submit_validation_failure_returns_error() {
    let (client, _rx, cache, request_count) =
        connected_client_with_command_responses(CommandResponses::default()).await;

    let client_order_id = ClientOrderId::new("local-submit-reject-test-001");
    let order_any = add_limit_order_to_cache(&cache, client_order_id, TimeInForce::AtTheOpen);

    let error = client
        .submit_order(submit_order_command(&order_any))
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "Unsupported time_in_force AtTheOpen for Deribit"
    );
    assert_eq!(request_count.load(Ordering::Relaxed), 0);
}

#[rstest]
#[case::inverse_option_quote(
    DeribitProductType::Option,
    "BTC-27DEC24-100000-C.DERIBIT",
    true,
    None,
    "UNSUPPORTED_QUOTE_QUANTITY"
)]
#[case::inverse_perpetual_display(
    DeribitProductType::Future,
    "BTC-PERPETUAL.DERIBIT",
    false,
    Some("10"),
    "VALIDATION_FAILED: Deribit does not support display_qty"
)]
#[tokio::test]
async fn test_unsupported_submit_sizing_denies_before_sending(
    #[case] product_type: DeribitProductType,
    #[case] instrument_id: &str,
    #[case] quote_qty: bool,
    #[case] display_qty: Option<&str>,
    #[case] reason: &str,
    #[values(false, true)] batch: bool,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let mut config = create_test_exec_config(addr);
    config.product_types = vec![product_type];
    let (mut client, mut rx, cache) = create_test_execution_client_with_config(config);
    add_test_account_to_cache(&cache, client.account_id());
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from(instrument_id);

    let order = |id, quote_qty, display_qty: Option<&str>| {
        let mut builder = OrderTestBuilder::new(OrderType::Limit);
        builder
            .trader_id(test_trader_id())
            .strategy_id(test_strategy_id())
            .instrument_id(instrument_id)
            .client_order_id(id)
            .quantity(Quantity::from("20"))
            .price(Price::from("0.04"))
            .quote_quantity(quote_qty);

        if let Some(qty) = display_qty {
            builder.display_qty(Quantity::from(qty));
        }

        let order = builder.build();
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        order
    };

    let invalid_id = ClientOrderId::from("invalid-sizing");
    let invalid = order(invalid_id, quote_qty, display_qty);
    let mut expected = Vec::new();

    if batch {
        let valid_id = ClientOrderId::from("valid-sizing");
        let valid = order(valid_id, false, None);

        client
            .submit_order_list(submit_order_list_command("sizing-list", &[valid, invalid]))
            .unwrap();
        expected.push((valid_id, Ustr::from("ORDER_LIST_DENIED: sizing-list")));
    } else {
        client.submit_order(submit_order_command(&invalid)).unwrap();
    }

    expected.push((invalid_id, Ustr::from(reason)));
    let mut denials = Vec::with_capacity(expected.len());

    for _ in &expected {
        let event = recv_until(&mut rx, |event| matches!(event, ExecutionEvent::Order(_))).await;

        let ExecutionEvent::Order(OrderEventAny::Denied(denied)) = event else {
            panic!("Expected locally denied order, was {event:?}");
        };

        assert_eq!(denied.instrument_id, instrument_id);
        denials.push((denied.client_order_id, denied.reason));
    }

    client.disconnect().await.unwrap();
    wait_until_async(
        || async { *state.connection_count.lock().await == 0 },
        Duration::from_secs(5),
    )
    .await;

    assert_eq!(denials, expected);
    assert!(
        !std::iter::from_fn(|| rx.try_recv().ok())
            .any(|event| matches!(event, ExecutionEvent::Order(_)))
    );
    assert_eq!(state.command_request_count.load(Ordering::Relaxed), 0);
}

#[rstest]
#[tokio::test]
async fn test_submit_order_list_sends_all_valid_orders() {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("DERIBIT-001"));
    client.connect().await.unwrap();
    let sell = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(test_trader_id())
        .strategy_id(test_strategy_id())
        .instrument_id(test_instrument_id())
        .client_order_id(ClientOrderId::from("list-submit-002"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from("20"))
        .price(Price::from("51000"))
        .time_in_force(TimeInForce::Gtc)
        .build();
    cache
        .borrow_mut()
        .add_order(sell.clone(), None, None, false)
        .unwrap();

    let orders = [
        add_sized_limit_order_to_cache(
            &cache,
            ClientOrderId::from("list-submit-001"),
            Quantity::from("10"),
            Price::from("50000"),
        ),
        sell,
    ];

    client
        .submit_order_list(submit_order_list_command("list-submit", &orders))
        .unwrap();

    let mut submitted = Vec::new();

    for _ in &orders {
        let event = recv_until(&mut rx, |event| {
            matches!(event, ExecutionEvent::Order(OrderEventAny::Submitted(_)))
        })
        .await;

        let ExecutionEvent::Order(OrderEventAny::Submitted(event)) = event else {
            panic!("Expected submitted event, was {event:?}");
        };

        submitted.push(event.client_order_id);
    }

    wait_for_command_requests(&state.command_request_count, 2).await;
    let requests = state.command_requests.lock().await;

    assert_eq!(
        submitted,
        vec![orders[0].client_order_id(), orders[1].client_order_id()]
    );
    assert_eq!(requests.len(), 2);

    for (order, amount, price, method) in [
        (&orders[0], 10, 50000, "private/buy"),
        (&orders[1], 20, 51000, "private/sell"),
    ] {
        let request = find_command_request(&requests, order.client_order_id());
        let params = &request["params"];

        assert_eq!(request["method"].as_str(), Some(method));
        assert_eq!(params["amount"].as_u64(), Some(amount));
        assert_eq!(params["price"].as_u64(), Some(price));
        assert_eq!(params["instrument_name"].as_str(), Some("BTC-PERPETUAL"));
        assert_eq!(params["time_in_force"].as_str(), Some("good_til_cancelled"));
    }

    drop(requests);
    client.disconnect().await.unwrap();
}

#[rstest]
#[case(OrderType::Market, TimeInForce::Gtc, "market", None)]
#[case(OrderType::StopMarket, TimeInForce::Gtc, "stop_market", None)]
#[case(OrderType::MarketIfTouched, TimeInForce::Gtc, "take_market", None)]
#[case(
    OrderType::StopMarket,
    TimeInForce::Gtd,
    "stop_market",
    Some("good_til_day")
)]
#[case(
    OrderType::MarketIfTouched,
    TimeInForce::Gtd,
    "take_market",
    Some("good_til_day")
)]
#[tokio::test]
async fn test_market_style_submit_time_in_force(
    #[case] order_type: OrderType,
    #[case] tif: TimeInForce,
    #[case] deribit_order_type: &str,
    #[case] expected_tif: Option<&str>,
    #[values(false, true)] batch: bool,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("DERIBIT-001"));
    client.connect().await.unwrap();

    let buy_id = ClientOrderId::from("market-style-buy");
    let sell_id = ClientOrderId::from("market-style-sell");

    let orders = [
        add_order_to_cache(&cache, buy_id, order_type, OrderSide::Buy, tif),
        add_order_to_cache(&cache, sell_id, order_type, OrderSide::Sell, tif),
    ];

    if batch {
        client
            .submit_order_list(submit_order_list_command("market-style-list", &orders))
            .unwrap();
    } else {
        for order in &orders {
            client.submit_order(submit_order_command(order)).unwrap();
        }
    }

    wait_for_command_requests(&state.command_request_count, 2).await;
    let requests = state.command_requests.lock().await;

    assert_eq!(requests.len(), 2);

    for (client_order_id, method) in [(buy_id, "private/buy"), (sell_id, "private/sell")] {
        let request = find_command_request(&requests, client_order_id);
        let params = &request["params"];

        assert_eq!(request["method"].as_str(), Some(method));
        assert_eq!(params["type"].as_str(), Some(deribit_order_type));
        assert_eq!(params["amount"].as_f64(), Some(1.0));
        assert!(params.get("contracts").is_none());
        assert_eq!(
            params.get("time_in_force").cloned(),
            expected_tif.map(Value::from)
        );
    }

    drop(requests);
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_market_style_unsupported_time_in_force_denies_before_sending(
    #[values(OrderType::Market, OrderType::StopMarket, OrderType::MarketIfTouched)]
    order_type: OrderType,
    #[values(
        TimeInForce::Ioc,
        TimeInForce::Fok,
        TimeInForce::Day,
        TimeInForce::AtTheOpen,
        TimeInForce::AtTheClose
    )]
    tif: TimeInForce,
    #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
    #[values(false, true)] batch: bool,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("DERIBIT-001"));
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let denied_id = ClientOrderId::from("unsupported-tif");
    let denied = add_order_to_cache(&cache, denied_id, order_type, side, tif);
    let mut expected = Vec::new();

    if batch {
        let valid_id = ClientOrderId::from("supported-tif");
        let valid = add_limit_order_to_cache(&cache, valid_id, TimeInForce::Gtc);

        client
            .submit_order_list(submit_order_list_command("tif-list", &[valid, denied]))
            .unwrap();
        expected.push((valid_id, "ORDER_LIST_DENIED: tif-list".to_string()));
    } else {
        client.submit_order(submit_order_command(&denied)).unwrap();
    }

    expected.push((denied_id, format!("UNSUPPORTED_TIME_IN_FORCE: {tif}")));

    let events = std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|event| match event {
            ExecutionEvent::Order(OrderEventAny::Denied(denied)) => {
                Some((denied.client_order_id, denied.reason.to_string()))
            }
            ExecutionEvent::Order(event) => panic!("Expected only denials, was {event:?}"),
            _ => None,
        })
        .collect::<Vec<_>>();

    // The later request proves the server had the chance to receive an earlier one
    let control_id = ClientOrderId::from("control");
    let control = add_limit_order_to_cache(&cache, control_id, TimeInForce::Gtc);
    client.submit_order(submit_order_command(&control)).unwrap();
    wait_for_command_requests(&state.command_request_count, 1).await;
    client.disconnect().await.unwrap();

    let labels = state
        .command_requests
        .lock()
        .await
        .iter()
        .map(|request| request["params"]["label"].clone())
        .collect::<Vec<_>>();

    assert_eq!(events, expected);
    assert_eq!(labels, [Value::from("control")]);
}

#[rstest]
#[tokio::test]
async fn test_native_spot_market_style_session_time_in_force_denies_before_sending(
    #[values(OrderType::Market, OrderType::StopMarket, OrderType::MarketIfTouched)]
    order_type: OrderType,
    #[values(TimeInForce::Day, TimeInForce::AtTheOpen, TimeInForce::AtTheClose)] tif: TimeInForce,
    #[values(false, true)] batch: bool,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let instrument_id = InstrumentId::from("BTC_USDT.DERIBIT");
    let mut config = create_test_exec_config(addr);
    config.load_ids = Some(vec![instrument_id]);
    let (mut client, mut rx, cache) = create_test_execution_client_with_config(config);
    add_test_account_to_cache(&cache, client.account_id());
    client.connect().await.unwrap();

    let add_order = |id, order_type, tif| {
        let order = OrderTestBuilder::new(order_type)
            .trader_id(test_trader_id())
            .strategy_id(test_strategy_id())
            .instrument_id(instrument_id)
            .client_order_id(id)
            .quantity(Quantity::from("0.0003"))
            .price(Price::from("41000"))
            .trigger_price(Price::from("42000"))
            .trigger_type(TriggerType::IndexPrice)
            .time_in_force(tif)
            .build();
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        order
    };

    let denied_id = ClientOrderId::from("session-tif");
    let denied = add_order(denied_id, order_type, tif);
    let mut expected = Vec::new();

    if batch {
        let valid_id = ClientOrderId::from("supported-tif");
        let valid = add_order(valid_id, OrderType::Limit, TimeInForce::Gtc);

        client
            .submit_order_list(submit_order_list_command("spot-list", &[valid, denied]))
            .unwrap();
        expected.push((valid_id, "ORDER_LIST_DENIED: spot-list".to_string()));
    } else {
        client.submit_order(submit_order_command(&denied)).unwrap();
    }

    expected.push((denied_id, format!("UNSUPPORTED_TIME_IN_FORCE: {tif}")));

    let events = std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|event| match event {
            ExecutionEvent::Order(OrderEventAny::Denied(denied)) => {
                assert_eq!(denied.instrument_id, instrument_id);
                Some((denied.client_order_id, denied.reason.to_string()))
            }
            ExecutionEvent::Order(event) => panic!("Expected only denials, was {event:?}"),
            _ => None,
        })
        .collect::<Vec<_>>();

    // The later request proves the server had the chance to receive an earlier one
    let control_id = ClientOrderId::from("control");
    let control = add_order(control_id, OrderType::Limit, TimeInForce::Gtc);
    client.submit_order(submit_order_command(&control)).unwrap();
    wait_for_command_requests(&state.command_request_count, 1).await;
    client.disconnect().await.unwrap();
    wait_until_async(
        || async { *state.connection_count.lock().await == 0 },
        Duration::from_secs(5),
    )
    .await;

    let labels = state
        .command_requests
        .lock()
        .await
        .iter()
        .map(|request| request["params"]["label"].clone())
        .collect::<Vec<_>>();

    let later_event = std::iter::from_fn(|| rx.try_recv().ok()).find(|event| {
        matches!(event, ExecutionEvent::Order(event) if event.client_order_id() != control_id)
    });

    let statuses = expected
        .iter()
        .map(|(id, _)| cache.borrow().order(id).unwrap().status())
        .collect::<Vec<_>>();

    assert_eq!(events, expected);
    assert_eq!(statuses, vec![OrderStatus::Initialized; expected.len()]);
    assert_eq!(labels, [Value::from("control")]);
    assert!(later_event.is_none(), "{later_event:?}");
}

#[rstest]
#[tokio::test]
async fn test_limit_submit_sends_time_in_force() {
    let (addr, state) = start_test_server().await.unwrap();
    let request_count = state.command_request_count.clone();
    let command_requests = state.command_requests.clone();
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("DERIBIT-001"));
    client.connect().await.unwrap();

    let client_order_id = ClientOrderId::new("limit-submit-tif-test-001");
    let order_any = add_order_to_cache(
        &cache,
        client_order_id,
        OrderType::Limit,
        OrderSide::Buy,
        TimeInForce::Fok,
    );

    client
        .submit_order(submit_order_command(&order_any))
        .unwrap();

    wait_for_command_requests(&request_count, 1).await;

    let requests = command_requests.lock().await;
    let params = find_command_request_params(&requests, client_order_id);

    assert_eq!(params.get("type").and_then(Value::as_str), Some("limit"));
    assert_eq!(params.get("amount").and_then(Value::as_f64), Some(1.0));
    assert!(params.get("contracts").is_none());
    assert_eq!(
        params.get("time_in_force").and_then(Value::as_str),
        Some("fill_or_kill")
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::inverse_native(DeribitProductType::Future, "BTC-PERPETUAL.DERIBIT", "10", false)]
#[case::inverse_quote(DeribitProductType::Future, "BTC-PERPETUAL.DERIBIT", "10", true)]
#[case::spot_native(DeribitProductType::Spot, "BTC_USDC.DERIBIT", "0.0042", false)]
#[tokio::test]
async fn test_limit_submit_sends_exact_number_tokens(
    #[case] product_type: DeribitProductType,
    #[case] instrument_id: &str,
    #[case] amount: &str,
    #[case] quote_qty: bool,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let request_count = state.command_request_count.clone();
    let command_request_texts = state.command_request_texts.clone();
    let mut config = create_test_exec_config(addr);
    config.product_types = vec![product_type];
    let (mut client, _rx, cache) = create_test_execution_client_with_config(config);
    add_test_account_to_cache(&cache, AccountId::from("DERIBIT-001"));
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from(instrument_id);
    let client_order_id = ClientOrderId::new("limit-submit-exact-test-001");
    let order_any = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(test_trader_id())
        .strategy_id(test_strategy_id())
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(amount))
        .price(Price::from("65000.50"))
        .quote_quantity(quote_qty)
        .build();
    cache
        .borrow_mut()
        .add_order(order_any.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(submit_order_command(&order_any))
        .unwrap();

    wait_for_command_requests(&request_count, 1).await;

    let texts = command_request_texts.lock().await;
    let request: RawOrderRequest = serde_json::from_str(&texts[0]).unwrap();

    let expected_price = if serde_json_keeps_number_text() {
        "65000.50"
    } else {
        "65000.5"
    };

    assert_eq!(
        request.params.instrument_name,
        instrument_id.symbol.as_str()
    );
    assert_eq!(request.params.label, client_order_id.as_str());
    assert_eq!(request.params.amount.get(), amount);
    assert_eq!(
        request.params.price.map(|price| price.get().to_string()),
        Some(expected_price.to_string())
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_limit_submit_sends_or_rejects_unrepresentable_amount() {
    let (addr, state) = start_test_server().await.unwrap();
    let request_count = state.command_request_count.clone();
    let command_request_texts = state.command_request_texts.clone();
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("DERIBIT-001"));
    client.connect().await.unwrap();

    let client_order_id = ClientOrderId::new("limit-submit-exact-test-002");
    let order_any = add_sized_limit_order_to_cache(
        &cache,
        client_order_id,
        Quantity::from("100000000.005000001"),
        Price::from("65000.5"),
    );

    let result = client.submit_order(submit_order_command(&order_any));
    if serde_json_keeps_number_text() {
        result.unwrap();
        wait_for_command_requests(&request_count, 1).await;

        let texts = command_request_texts.lock().await;
        let request: RawOrderRequest = serde_json::from_str(&texts[0]).unwrap();

        assert_eq!(request.params.amount.get(), "100000000.005000001");
    } else {
        assert_eq!(
            result.unwrap_err().to_string(),
            UNREPRESENTABLE_PARAMS_REASON
        );
        assert_eq!(request_count.load(Ordering::Relaxed), 0);
    }

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_modify_sends_exact_number_tokens() {
    let (addr, state) = start_test_server().await.unwrap();
    let request_count = state.command_request_count.clone();
    let command_request_texts = state.command_request_texts.clone();
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("DERIBIT-001"));
    client.connect().await.unwrap();

    let client_order_id = ClientOrderId::new("modify-exact-test-001");
    add_limit_order_to_cache(&cache, client_order_id, TimeInForce::Gtc);

    client
        .modify_order(modify_order_command(client_order_id))
        .unwrap();

    wait_for_command_requests(&request_count, 1).await;

    let texts = command_request_texts.lock().await;
    let request: RawEditRequest = serde_json::from_str(&texts[0]).unwrap();

    assert_eq!(request.params.order_id, "DERIBIT-ORDER-1");
    assert_eq!(request.params.amount.get(), "2");
    assert_eq!(request.params.price.get(), "51000.0");

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_modify_sends_or_denies_unrepresentable_amount() {
    let (addr, state) = start_test_server().await.unwrap();
    let request_count = state.command_request_count.clone();
    let command_request_texts = state.command_request_texts.clone();
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("DERIBIT-001"));
    client.connect().await.unwrap();

    let client_order_id = ClientOrderId::new("modify-exact-test-002");
    add_limit_order_to_cache(&cache, client_order_id, TimeInForce::Gtc);

    let result = client.modify_order(sized_modify_order_command(
        client_order_id,
        Quantity::from("100000000.005000001"),
    ));

    if serde_json_keeps_number_text() {
        result.unwrap();
        wait_for_command_requests(&request_count, 1).await;

        let texts = command_request_texts.lock().await;
        let request: RawEditRequest = serde_json::from_str(&texts[0]).unwrap();

        assert_eq!(request.params.order_id, "DERIBIT-ORDER-1");
        assert_eq!(request.params.amount.get(), "100000000.005000001");
        assert_eq!(request.params.price.get(), "51000.0");
    } else {
        assert_eq!(
            result.unwrap_err().to_string(),
            UNREPRESENTABLE_PARAMS_REASON
        );

        match recv_until(&mut rx, |event| matches!(event, ExecutionEvent::Order(_))).await {
            ExecutionEvent::Order(OrderEventAny::ModifyDenied(event)) => {
                assert_eq!(event.client_order_id, client_order_id);
                assert_eq!(
                    event.venue_order_id,
                    Some(VenueOrderId::from("DERIBIT-ORDER-1"))
                );
                assert_eq!(event.reason.as_str(), UNREPRESENTABLE_PARAMS_REASON);
            }
            other => panic!("Expected ModifyDenied event, was {other:?}"),
        }

        assert_eq!(request_count.load(Ordering::Relaxed), 0);
    }

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_ambiguous_cancel_failure_does_not_emit_cancel_rejected() {
    let (client, mut rx, cache, request_count) =
        connected_client_with_command_responses(CommandResponses {
            cancel: CommandResponse::AmbiguousFailure,
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new("ambiguous-cancel-test-001");
    add_limit_order_to_cache(&cache, client_order_id, TimeInForce::Gtc);

    client
        .cancel_order(cancel_order_command(client_order_id))
        .unwrap();

    wait_for_command_requests(&request_count, 1).await;

    assert_no_order_event_matching(&mut rx, |event| {
        matches!(
            event,
            OrderEventAny::CancelRejected(_) | OrderEventAny::CancelDenied(_)
                if event.client_order_id() == client_order_id
        )
    })
    .await;
}

#[rstest]
#[tokio::test]
async fn test_explicit_venue_cancel_rejection_emits_cancel_rejected() {
    let (client, mut rx, cache, _request_count) =
        connected_client_with_command_responses(CommandResponses {
            cancel: CommandResponse::VenueReject {
                code: 10003,
                message: "order_not_found",
            },
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new("venue-cancel-reject-test-001");
    add_limit_order_to_cache(&cache, client_order_id, TimeInForce::Gtc);

    client
        .cancel_order(cancel_order_command(client_order_id))
        .unwrap();

    match recv_until(&mut rx, |event| {
        matches!(
            event,
            ExecutionEvent::Order(OrderEventAny::CancelRejected(event))
                if event.client_order_id == client_order_id
        )
    })
    .await
    {
        ExecutionEvent::Order(OrderEventAny::CancelRejected(event)) => {
            assert_eq!(event.client_order_id, client_order_id);
            assert!(event.reason.contains("order_not_found"));
        }
        other => panic!("Expected CancelRejected event, was {other:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_local_cancel_validation_failure_emits_cancel_denied() {
    let (client, mut rx, cache, request_count) =
        connected_client_with_command_responses(CommandResponses::default()).await;

    let client_order_id = ClientOrderId::new("local-cancel-invalid-test-001");
    add_limit_order_to_cache(&cache, client_order_id, TimeInForce::Gtc);

    let result = client.cancel_order(cancel_order_command_without_venue_order_id(client_order_id));
    assert!(result.is_ok());

    match recv_until(&mut rx, |event| {
        matches!(
            event,
            ExecutionEvent::Order(OrderEventAny::CancelDenied(event))
                if event.client_order_id == client_order_id
        )
    })
    .await
    {
        ExecutionEvent::Order(OrderEventAny::CancelDenied(event)) => {
            assert_eq!(
                event.reason.as_str(),
                "venue_order_id required for cancel_order"
            );
        }
        other => panic!("Expected CancelDenied event, was {other:?}"),
    }

    assert_eq!(request_count.load(Ordering::Relaxed), 0);
}

#[rstest]
#[tokio::test]
async fn test_local_batch_cancel_validation_failure_emits_cancel_denied() {
    let (client, mut rx, cache, request_count) =
        connected_client_with_command_responses(CommandResponses::default()).await;

    let client_order_id = ClientOrderId::new("local-batch-cancel-invalid-test-001");
    add_limit_order_to_cache(&cache, client_order_id, TimeInForce::Gtc);

    let result = client.batch_cancel_orders(BatchCancelOrders::new(
        test_trader_id(),
        Some(*DERIBIT_CLIENT_ID),
        test_strategy_id(),
        test_instrument_id(),
        vec![cancel_order_command_without_venue_order_id(client_order_id)],
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    ));
    assert!(result.is_ok());

    match recv_until(&mut rx, |event| {
        matches!(
            event,
            ExecutionEvent::Order(OrderEventAny::CancelDenied(event))
                if event.client_order_id == client_order_id
        )
    })
    .await
    {
        ExecutionEvent::Order(OrderEventAny::CancelDenied(event)) => {
            assert_eq!(
                event.reason.as_str(),
                "venue_order_id required for cancel_order"
            );
        }
        other => panic!("Expected CancelDenied event, was {other:?}"),
    }

    assert_eq!(request_count.load(Ordering::Relaxed), 0);
}

#[rstest]
#[case::ambiguous(CommandResponse::AmbiguousFailure, "ambiguous-modify-test-001")]
#[case::malformed(CommandResponse::MalformedSuccess, "parse-fail-modify-test-001")]
#[tokio::test]
async fn test_non_definitive_modify_failure_does_not_emit_modify_rejected(
    #[case] response: CommandResponse,
    #[case] client_order_id: &str,
) {
    let (client, mut rx, cache, request_count) =
        connected_client_with_command_responses(CommandResponses {
            modify: response,
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new(client_order_id);
    add_limit_order_to_cache(&cache, client_order_id, TimeInForce::Gtc);

    client
        .modify_order(modify_order_command(client_order_id))
        .unwrap();

    wait_for_command_requests(&request_count, 1).await;

    assert_no_order_event_matching(&mut rx, |event| {
        matches!(
            event,
            OrderEventAny::ModifyRejected(_) | OrderEventAny::ModifyDenied(_)
                if event.client_order_id() == client_order_id
        )
    })
    .await;
}

#[rstest]
#[case::price_only(11030, "other_reject", None, "51000.0", "20", "10")]
#[case::amount_only(11030, "other_reject", Some("30"), "50000.0", "30", "20")]
#[case::price_and_amount(11030, "other_reject", Some("30"), "51000.0", "30", "20")]
#[case::other_refusal(
    11030,
    "other_reject order rejected",
    Some("30"),
    "51000.0",
    "30",
    "20"
)]
#[case::order_overlap(10003, "order_overlap", Some("30"), "51000.0", "30", "20")]
#[tokio::test]
async fn test_venue_modify_rejection_preserves_order_terms(
    #[case] code: i64,
    #[case] message: &'static str,
    #[case] quantity: Option<&str>,
    #[case] price: &str,
    #[case] expected_amount: &str,
    #[case] expected_leaves: &str,
) {
    let (addr, state) = start_test_server().await.unwrap();
    state.command_responses.lock().await.modify = CommandResponse::VenueReject { code, message };
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    let account_id = client.account_id();
    add_test_account_to_cache(&cache, account_id);
    client.connect().await.unwrap();

    let client_order_id = ClientOrderId::new("venue-modify-reject-test-001");
    let venue_order_id = VenueOrderId::from("DERIBIT-ORDER-1");
    let order = add_sized_limit_order_to_cache(
        &cache,
        client_order_id,
        Quantity::from("20"),
        Price::from("50000.0"),
    );
    client.submit_order(submit_order_command(&order)).unwrap();
    let next_order_event = |event: &ExecutionEvent| matches!(event, ExecutionEvent::Order(event) if event.client_order_id() == client_order_id);

    let ExecutionEvent::Order(submitted @ OrderEventAny::Submitted(_)) =
        recv_until(&mut rx, next_order_event).await
    else {
        panic!("Expected OrderSubmitted event");
    };

    let ExecutionEvent::Order(accepted @ OrderEventAny::Accepted(_)) =
        recv_until(&mut rx, next_order_event).await
    else {
        panic!("Expected OrderAccepted event");
    };

    cache.borrow_mut().update_order(&submitted).unwrap();
    cache.borrow_mut().update_order(&accepted).unwrap();

    let command = ModifyOrder {
        quantity: quantity.map(Quantity::from),
        price: Some(Price::from(price)),
        ..modify_order_command(client_order_id)
    };

    let mut pending = OrderPendingUpdateSpec::builder()
        .trader_id(command.trader_id)
        .strategy_id(command.strategy_id)
        .instrument_id(command.instrument_id)
        .client_order_id(client_order_id)
        .venue_order_id(venue_order_id)
        .account_id(account_id)
        .build();
    pending.causation_id = Some(command.command_id);
    let pending_order = cache
        .borrow_mut()
        .update_order(&OrderEventAny::PendingUpdate(pending))
        .unwrap();
    assert_eq!(pending_order.status(), OrderStatus::PendingUpdate);

    client.modify_order(command.clone()).unwrap();
    let result = recv_until(&mut rx, next_order_event).await;

    let ExecutionEvent::Order(OrderEventAny::ModifyRejected(event)) = result else {
        panic!("Expected ModifyRejected event, was {result:?}");
    };

    let order = cache
        .borrow_mut()
        .update_order(&OrderEventAny::ModifyRejected(event))
        .unwrap();

    {
        let texts = state.command_request_texts.lock().await;
        assert_eq!(texts.len(), 2);
        let request: RawEditRequest = serde_json::from_str(&texts[1]).unwrap();
        assert_eq!(request.params.order_id, venue_order_id.as_str());
        assert_eq!(request.params.amount.get(), expected_amount);
        assert_eq!(request.params.price.get(), price);
    }

    assert_eq!(event.causation_id, Some(command.command_id));
    assert_eq!(event.trader_id, test_trader_id());
    assert_eq!(event.strategy_id, test_strategy_id());
    assert_eq!(event.instrument_id, test_instrument_id());
    assert_eq!(event.client_order_id, client_order_id);
    assert_eq!(event.venue_order_id, Some(venue_order_id));
    assert_eq!(event.account_id, Some(account_id));
    assert_eq!(event.reason.as_str(), message);
    assert_eq!(order.status(), OrderStatus::Accepted);
    assert!(!order.has_pending_update_command());
    assert_eq!(order.venue_order_id(), Some(venue_order_id));
    assert_eq!(order.price(), Some(Price::from("50000.0")));
    assert_eq!(order.quantity(), Quantity::from("20"));
    assert_eq!(order.filled_qty(), Quantity::from("0"));
    assert_eq!(order.leaves_qty(), Quantity::from("20"));

    let mut trade = valid_btc_trade();
    trade["order_id"] = json!(venue_order_id.as_str());
    trade["label"] = json!(client_order_id.as_str());
    trade["state"] = json!("open");
    send_trade_notification(&state, &[trade.clone(), trade]).await;
    let result = recv_until(&mut rx, next_order_event).await;

    let ExecutionEvent::Order(OrderEventAny::Filled(fill)) = result else {
        panic!("Expected OrderFilled event, was {result:?}");
    };

    assert_eq!(fill.venue_order_id, venue_order_id);
    assert_eq!(fill.trade_id, TradeId::from("BTC-VALID"));
    assert_eq!(fill.last_px, Price::from("50000.0"));
    assert_eq!(fill.last_qty, Quantity::from("10"));
    assert_eq!(fill.commission, Some(Money::from("0.00010000 BTC")));
    cache
        .borrow_mut()
        .update_order(&OrderEventAny::Filled(fill))
        .unwrap();

    state.command_responses.lock().await.modify = CommandResponse::Success;
    let next_command_id = UUID4::new();
    pending.event_id = UUID4::new();
    pending.causation_id = Some(next_command_id);
    cache
        .borrow_mut()
        .update_order(&OrderEventAny::PendingUpdate(pending))
        .unwrap();
    client
        .modify_order(ModifyOrder {
            command_id: next_command_id,
            ..command
        })
        .unwrap();

    let result = recv_until(&mut rx, next_order_event).await;

    let ExecutionEvent::Order(OrderEventAny::Updated(event)) = result else {
        panic!("Expected OrderUpdated event, was {result:?}");
    };

    let order = cache
        .borrow_mut()
        .update_order(&OrderEventAny::Updated(event))
        .unwrap();

    assert_eq!(event.causation_id, Some(next_command_id));
    assert_eq!(event.venue_order_id, Some(venue_order_id));
    assert_eq!(order.status(), OrderStatus::PartiallyFilled);
    assert!(!order.has_pending_update_command());
    assert_eq!(order.price(), Some(Price::from(price)));
    assert_eq!(order.quantity(), Quantity::from(expected_amount));
    assert_eq!(order.filled_qty(), Quantity::from("10"));
    assert_eq!(order.leaves_qty(), Quantity::from(expected_leaves));
    assert_eq!(state.command_request_count.load(Ordering::Relaxed), 3);

    let mut portfolio = load_json("ws_portfolio.json");
    portfolio["params"]["data"]["equity"] = json!(56.00055);
    *state.notification.lock().await = Some(portfolio);
    let marker_total = Money::from("56.00055 USDT");
    recv_until(&mut rx, |event| {
        assert!(!next_order_event(event), "Unexpected order event: {event:?}");
        matches!(event, ExecutionEvent::Account(state) if state.balances.iter().any(|balance| balance.total == marker_total))
    })
    .await;

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_local_modify_validation_failure_emits_modify_denied() {
    let (client, mut rx, cache, _request_count) =
        connected_client_with_command_responses(CommandResponses::default()).await;

    let client_order_id = ClientOrderId::new("local-modify-reject-test-001");
    add_limit_order_to_cache(&cache, client_order_id, TimeInForce::Gtc);

    let result = client.modify_order(modify_order_command_without_venue_order_id(client_order_id));
    assert!(result.is_err());

    match recv_until(&mut rx, |event| {
        matches!(
            event,
            ExecutionEvent::Order(OrderEventAny::ModifyDenied(event))
                if event.client_order_id == client_order_id
        )
    })
    .await
    {
        ExecutionEvent::Order(OrderEventAny::ModifyDenied(event)) => {
            assert_eq!(event.client_order_id, client_order_id);
            assert!(event.reason.contains("venue_order_id required"));
        }
        other => panic!("Expected ModifyDenied event, was {other:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_local_modify_missing_price_emits_modify_denied() {
    let (client, mut rx, cache, _request_count) =
        connected_client_with_command_responses(CommandResponses::default()).await;

    let client_order_id = ClientOrderId::new("local-modify-no-price-test-001");
    add_limit_order_to_cache(&cache, client_order_id, TimeInForce::Gtc);

    let result = client.modify_order(modify_order_command_without_price(client_order_id));
    assert!(result.is_err());

    match recv_until(&mut rx, |event| {
        matches!(
            event,
            ExecutionEvent::Order(OrderEventAny::ModifyDenied(event))
                if event.client_order_id == client_order_id
        )
    })
    .await
    {
        ExecutionEvent::Order(OrderEventAny::ModifyDenied(event)) => {
            assert_eq!(event.client_order_id, client_order_id);
            assert!(event.reason.contains("price required"));
        }
        other => panic!("Expected ModifyDenied event, was {other:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_local_modify_missing_cached_order_emits_modify_denied() {
    let (client, mut rx, _cache, _request_count) =
        connected_client_with_command_responses(CommandResponses::default()).await;

    let client_order_id = ClientOrderId::new("local-modify-no-cache-test-001");

    let result = client.modify_order(modify_order_command_without_quantity(client_order_id));
    assert!(result.is_err());

    match recv_until(&mut rx, |event| {
        matches!(
            event,
            ExecutionEvent::Order(OrderEventAny::ModifyDenied(event))
                if event.client_order_id == client_order_id
        )
    })
    .await
    {
        ExecutionEvent::Order(OrderEventAny::ModifyDenied(event)) => {
            assert_eq!(event.client_order_id, client_order_id);
            assert!(event.reason.contains("Order not found"));
        }
        other => panic!("Expected ModifyDenied event, was {other:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_whole_cancel_all_failure_does_not_emit_per_order_cancel_rejected() {
    let (client, mut rx, cache, request_count) =
        connected_client_with_command_responses(CommandResponses {
            cancel_all: CommandResponse::AmbiguousFailure,
            ..Default::default()
        })
        .await;

    add_limit_order_to_cache(
        &cache,
        ClientOrderId::new("cancel-all-fail-test-001"),
        TimeInForce::Gtc,
    );
    add_limit_order_to_cache(
        &cache,
        ClientOrderId::new("cancel-all-fail-test-002"),
        TimeInForce::Gtc,
    );

    client
        .cancel_all_orders(cancel_all_orders_command())
        .unwrap();

    wait_for_command_requests(&request_count, 1).await;

    assert_no_order_event_matching(&mut rx, |event| {
        matches!(
            event,
            OrderEventAny::CancelRejected(_) | OrderEventAny::CancelDenied(_)
        )
    })
    .await;
}

async fn connected_client_with_command_responses(
    responses: CommandResponses,
) -> (
    DeribitExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
    Arc<AtomicUsize>,
) {
    let (addr, state) = start_test_server().await.unwrap();
    *state.command_responses.lock().await = responses;
    let request_count = state.command_request_count.clone();
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("DERIBIT-001"));
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    (client, rx, cache, request_count)
}

fn test_trader_id() -> TraderId {
    TraderId::from("TESTER-001")
}

fn test_strategy_id() -> StrategyId {
    StrategyId::from("S-001")
}

fn test_instrument_id() -> InstrumentId {
    InstrumentId::from("BTC-PERPETUAL.DERIBIT")
}

fn add_limit_order_to_cache(
    cache: &Rc<RefCell<Cache>>,
    client_order_id: ClientOrderId,
    time_in_force: TimeInForce,
) -> OrderAny {
    add_order_to_cache(
        cache,
        client_order_id,
        OrderType::Limit,
        OrderSide::Buy,
        time_in_force,
    )
}

fn add_order_to_cache(
    cache: &Rc<RefCell<Cache>>,
    client_order_id: ClientOrderId,
    order_type: OrderType,
    order_side: OrderSide,
    time_in_force: TimeInForce,
) -> OrderAny {
    let mut builder = OrderTestBuilder::new(order_type);
    builder
        .trader_id(test_trader_id())
        .strategy_id(test_strategy_id())
        .instrument_id(test_instrument_id())
        .client_order_id(client_order_id)
        .side(order_side)
        .quantity(Quantity::from("1"))
        .time_in_force(time_in_force);

    if time_in_force == TimeInForce::Gtd {
        builder.expire_time(UnixNanos::from(1_800_000_000_000_000_000));
    }

    match order_type {
        OrderType::Limit => {
            builder.price(Price::from("50000.0")).post_only(true);
        }
        OrderType::Market => {}
        OrderType::StopMarket => {
            builder
                .trigger_price(Price::from("49000.0"))
                .trigger_type(TriggerType::LastPrice);
        }
        OrderType::MarketIfTouched => {
            builder
                .trigger_price(Price::from("51000.0"))
                .trigger_type(TriggerType::LastPrice);
        }
        _ => panic!("Unsupported test order type {order_type:?}"),
    }

    let order = builder.build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    order
}

fn add_sized_limit_order_to_cache(
    cache: &Rc<RefCell<Cache>>,
    client_order_id: ClientOrderId,
    quantity: Quantity,
    price: Price,
) -> OrderAny {
    let order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(test_trader_id())
        .strategy_id(test_strategy_id())
        .instrument_id(test_instrument_id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(quantity)
        .price(price)
        .build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    order
}

#[derive(Deserialize)]
struct RawOrderRequest<'a> {
    #[serde(borrow)]
    params: RawOrderParams<'a>,
}

#[derive(Deserialize)]
struct RawOrderParams<'a> {
    instrument_name: &'a str,
    label: &'a str,
    #[serde(borrow)]
    amount: &'a RawValue,
    #[serde(borrow)]
    price: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct RawEditRequest<'a> {
    #[serde(borrow)]
    params: RawEditParams<'a>,
}

#[derive(Deserialize)]
struct RawEditParams<'a> {
    order_id: &'a str,
    #[serde(borrow)]
    amount: &'a RawValue,
    #[serde(borrow)]
    price: &'a RawValue,
}

const UNREPRESENTABLE_PARAMS_REASON: &str = "Cannot serialize order params: exact decimal number serialization requires serde_json/arbitrary_precision";

// `serde_json/arbitrary_precision` keeps a number's text, including trailing zeros
fn serde_json_keeps_number_text() -> bool {
    serde_json::Number::from_str("0.10").unwrap().to_string() == "0.10"
}

fn find_command_request_params(requests: &[Value], client_order_id: ClientOrderId) -> &Value {
    &find_command_request(requests, client_order_id)["params"]
}

fn find_command_request(requests: &[Value], client_order_id: ClientOrderId) -> &Value {
    requests
        .iter()
        .find(|request| {
            request
                .get("params")
                .and_then(|params| params.get("label"))
                .and_then(Value::as_str)
                .is_some_and(|label| label == client_order_id.as_str())
        })
        .expect("order request should be captured")
}

fn submit_order_command(order: &OrderAny) -> SubmitOrder {
    SubmitOrder::new(
        test_trader_id(),
        Some(*DERIBIT_CLIENT_ID),
        test_strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        order.init_event().clone(),
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    )
}

fn submit_order_list_command(order_list_id: &str, orders: &[OrderAny]) -> SubmitOrderList {
    let order_list = OrderList::new(
        OrderListId::from(order_list_id),
        orders[0].instrument_id(),
        test_strategy_id(),
        orders.iter().map(Order::client_order_id).collect(),
        UnixNanos::default(),
    );

    SubmitOrderList::new(
        test_trader_id(),
        Some(*DERIBIT_CLIENT_ID),
        test_strategy_id(),
        order_list,
        orders
            .iter()
            .map(|order| order.init_event().clone())
            .collect(),
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    )
}

fn cancel_order_command(client_order_id: ClientOrderId) -> CancelOrder {
    CancelOrder::new(
        test_trader_id(),
        Some(*DERIBIT_CLIENT_ID),
        test_strategy_id(),
        test_instrument_id(),
        client_order_id,
        Some(VenueOrderId::from("DERIBIT-ORDER-1")),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    )
}

fn cancel_order_command_without_venue_order_id(client_order_id: ClientOrderId) -> CancelOrder {
    CancelOrder {
        venue_order_id: None,
        ..cancel_order_command(client_order_id)
    }
}

fn modify_order_command(client_order_id: ClientOrderId) -> ModifyOrder {
    sized_modify_order_command(client_order_id, Quantity::from("2"))
}

fn sized_modify_order_command(client_order_id: ClientOrderId, quantity: Quantity) -> ModifyOrder {
    ModifyOrder::new(
        test_trader_id(),
        Some(*DERIBIT_CLIENT_ID),
        test_strategy_id(),
        test_instrument_id(),
        client_order_id,
        Some(VenueOrderId::from("DERIBIT-ORDER-1")),
        Some(quantity),
        Some(Price::from("51000.0")),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    )
}

fn modify_order_command_without_venue_order_id(client_order_id: ClientOrderId) -> ModifyOrder {
    ModifyOrder {
        venue_order_id: None,
        ..modify_order_command(client_order_id)
    }
}

fn modify_order_command_without_price(client_order_id: ClientOrderId) -> ModifyOrder {
    ModifyOrder {
        price: None,
        ..modify_order_command(client_order_id)
    }
}

fn modify_order_command_without_quantity(client_order_id: ClientOrderId) -> ModifyOrder {
    ModifyOrder {
        quantity: None,
        ..modify_order_command(client_order_id)
    }
}

fn cancel_all_orders_command() -> CancelAllOrders {
    CancelAllOrders::new(
        test_trader_id(),
        Some(*DERIBIT_CLIENT_ID),
        test_strategy_id(),
        test_instrument_id(),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    )
}

async fn wait_for_command_requests(request_count: &AtomicUsize, expected: usize) {
    wait_until_async(
        || async { request_count.load(Ordering::Relaxed) >= expected },
        Duration::from_secs(5),
    )
    .await;
}

async fn assert_no_order_event_matching<F>(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    predicate: F,
) where
    F: Fn(&OrderEventAny) -> bool,
{
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = rx.recv().await.expect("Execution event channel closed");
            if let ExecutionEvent::Order(order_event) = &event
                && predicate(order_event)
            {
                panic!("Unexpected order event: {event:?}");
            }

            if let ExecutionEvent::Account(state) = event
                && state
                    .balances
                    .iter()
                    .any(|balance| balance.total == Money::from("55.00055 USDT"))
            {
                return;
            }
        }
    })
    .await
    .expect("Timed out waiting for the command's portfolio update");
}

async fn recv_until<F>(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    predicate: F,
) -> ExecutionEvent
where
    F: Fn(&ExecutionEvent) -> bool,
{
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = rx.recv().await.expect("Execution event channel closed");
            if predicate(&event) {
                return event;
            }
        }
    })
    .await
    .expect("Timed out waiting for execution event")
}

const UNREPRESENTABLE_FEE: &str = "79228162514264337593543950335";
const CORRECTED_FEE: &str = "0.00036801";
const INVALID_DECIMAL_SIGNIFICAND: &str = "invalid decimal significand";

#[expect(clippy::too_many_arguments)]
fn user_trade(
    trade_id: &str,
    order_id: &str,
    instrument_name: &str,
    direction: &str,
    price: &str,
    amount: &str,
    fee: &str,
    liquidity: &str,
    label: &str,
) -> Value {
    json!({
        "trade_id": trade_id,
        "order_id": order_id,
        "instrument_name": instrument_name,
        "direction": direction,
        "price": price,
        "amount": amount,
        "fee": fee,
        "fee_currency": "BTC",
        "timestamp": 1_700_000_000_000_u64,
        "trade_seq": 1,
        "liquidity": liquidity,
        "order_type": "limit",
        "index_price": "50100",
        "mark_price": "50110",
        "tick_direction": 1,
        "state": "filled",
        "label": label,
        "reduce_only": false,
        "post_only": false,
        "profit_loss": "0.1",
    })
}

fn valid_btc_trade() -> Value {
    user_trade(
        "BTC-VALID",
        "BTC-ORDER-VALID",
        "BTC-PERPETUAL",
        "buy",
        "50000.0",
        "10",
        "0.00010000",
        "T",
        "O-VALID",
    )
}

fn bad_btc_trade(fee: &str) -> Value {
    user_trade(
        "BTC-BAD",
        "BTC-ORDER-BAD",
        "BTC-PERPETUAL",
        "sell",
        "50123.5",
        "30",
        fee,
        "M",
        "O-BAD",
    )
}

fn uncached_eth_trade() -> Value {
    let mut trade = user_trade(
        "ETH-BAD",
        "ETH-ORDER-BAD",
        "ETH-PERPETUAL",
        "buy",
        "2000.0",
        "1",
        "0.0003",
        "T",
        "O-ETH",
    );
    trade["fee_currency"] = json!("ETH");
    trade
}

fn trades_result(trades: &[Value]) -> Value {
    json!({"has_more": false, "trades": trades})
}

fn fill_command(
    instrument_id: Option<InstrumentId>,
    venue_order_id: Option<VenueOrderId>,
) -> GenerateFillReports {
    GenerateFillReports::new(
        UUID4::new(),
        UnixNanos::default(),
        instrument_id,
        venue_order_id,
        None,
        None,
        None,
        None,
        None,
    )
}

fn assert_commission_failure(error: &anyhow::Error) {
    let message = format!("{error:#}");
    assert!(
        message.contains("failed to parse trade BTC-BAD for BTC-PERPETUAL"),
        "error was: {message}"
    );
    assert!(
        message.contains("Overflow when scaling mantissa to fixed precision")
            || message.contains("exceeds MoneyRaw range"),
        "error was: {message}"
    );
}

fn assert_corrected_fill(report: &FillReport) {
    assert_eq!(
        report.instrument_id,
        InstrumentId::from("BTC-PERPETUAL.DERIBIT")
    );
    assert_eq!(report.venue_order_id, VenueOrderId::from("BTC-ORDER-BAD"));
    assert_eq!(report.trade_id, TradeId::from("BTC-BAD"));
    assert_eq!(report.client_order_id, Some(ClientOrderId::from("O-BAD")));
    assert_eq!(report.order_side, OrderSide::Sell);
    assert_eq!(report.last_qty, Quantity::from("30"));
    assert_eq!(report.last_px, Price::from("50123.5"));
    assert_eq!(report.commission, Money::from("0.00036801 BTC"));
    assert_eq!(report.commission.currency, Currency::BTC());
    assert_eq!(report.liquidity_side, LiquiditySide::Maker);
}

fn assert_valid_fill(report: &FillReport) {
    assert_eq!(
        report.instrument_id,
        InstrumentId::from("BTC-PERPETUAL.DERIBIT")
    );
    assert_eq!(report.venue_order_id, VenueOrderId::from("BTC-ORDER-VALID"));
    assert_eq!(report.trade_id, TradeId::from("BTC-VALID"));
    assert_eq!(report.client_order_id, Some(ClientOrderId::from("O-VALID")));
    assert_eq!(report.order_side, OrderSide::Buy);
    assert_eq!(report.last_qty, Quantity::from("10"));
    assert_eq!(report.last_px, Price::from("50000.0"));
    assert_eq!(report.commission, Money::from("0.00010000 BTC"));
    assert_eq!(report.commission.currency, Currency::BTC());
    assert_eq!(report.liquidity_side, LiquiditySide::Taker);
}

async fn cached_http_client(addr: SocketAddr) -> DeribitHttpClient {
    let client = DeribitHttpClient::new_with_env(
        Some("test_api_key".to_string()),
        Some("test_api_secret".to_string()),
        Some(format!("http://{addr}/api/v2")),
        DeribitEnvironment::Testnet,
        10,
        1,
        100,
        1000,
        None,
    )
    .expect("HTTP client");
    let instruments = client
        .request_instruments(DeribitCurrency::ANY, Some(DeribitProductType::Future))
        .await
        .expect("instruments");
    client.cache_instruments(&instruments);
    client
}

#[rstest]
#[tokio::test]
async fn test_request_fill_reports_fails_in_scope_historical_miss() {
    let (addr, state) = start_test_server().await.unwrap();
    let client = cached_http_client(addr).await;
    let account_id = AccountId::from("DERIBIT-001");
    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");

    let scoped_empty = client
        .request_fill_reports(account_id, Some(instrument_id), None, None)
        .await
        .expect("empty instrument history");
    let unscoped_empty = client
        .request_fill_reports(account_id, None, None, None)
        .await
        .expect("empty currency history");

    assert!(scoped_empty.is_empty());
    assert!(unscoped_empty.is_empty());

    *state.user_trades_result.lock().await =
        trades_result(&[valid_btc_trade(), uncached_eth_trade()]);

    let unscoped = client
        .request_fill_reports(account_id, None, None, None)
        .await
        .expect_err("in-scope historical miss must not look complete");
    let scoped = client
        .request_fill_reports(account_id, Some(instrument_id), None, None)
        .await
        .expect("cached instrument request");
    let uncached = client
        .request_fill_reports(
            account_id,
            Some(InstrumentId::from("ETH-PERPETUAL.DERIBIT")),
            None,
            None,
        )
        .await
        .expect_err("targeted in-scope historical miss must fail");

    let unscoped_message = unscoped.to_string();
    assert!(
        unscoped_message.contains("unresolved historical instruments"),
        "error was: {unscoped_message}"
    );
    assert!(
        unscoped_message.contains("ETH-PERPETUAL.DERIBIT"),
        "error was: {unscoped_message}"
    );
    assert_eq!(scoped.len(), 1);
    assert_valid_fill(&scoped[0]);
    assert!(uncached.to_string().contains("ETH-PERPETUAL.DERIBIT"));
}

#[rstest]
#[case::missing_price("price", None, "missing field `price`")]
#[case::missing_amount("amount", None, "missing field `amount`")]
#[case::missing_fee("fee", None, "missing field `fee`")]
#[case::invalid_fee("fee", Some("bad"), INVALID_DECIMAL_SIGNIFICAND)]
#[case::rounded_amount("amount", Some("0.4"), "rounds to zero at precision 0")]
#[tokio::test]
async fn test_invalid_trade_economics_fail_fill_reports(
    #[case] field: &str,
    #[case] value: Option<&str>,
    #[case] reason: &str,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let client = cached_http_client(addr).await;
    let mut invalid = bad_btc_trade(CORRECTED_FEE);
    match value {
        Some(value) => invalid[field] = json!(value),
        None => {
            invalid.as_object_mut().unwrap().remove(field).unwrap();
        }
    }

    *state.user_trades_result.lock().await = trades_result(&[valid_btc_trade(), invalid]);

    for instrument in [Some(test_instrument_id()), None] {
        let error = client
            .request_fill_reports(AccountId::from("DERIBIT-001"), instrument, None, None)
            .await
            .expect_err("a malformed required trade must fail the whole request");

        assert!(
            error.root_cause().to_string().contains(reason),
            "error was {error:#}"
        );
    }
}

#[rstest]
#[case::empty_order_id("order_id", "")]
#[case::empty_trade_id("trade_id", "")]
#[case::whitespace_label("label", " ")]
#[tokio::test]
async fn test_invalid_trade_identifier_fails_fill_reports(
    #[case] field: &str,
    #[case] value: &str,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let client = cached_http_client(addr).await;
    let account_id = AccountId::from("DERIBIT-001");
    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    let corrected = bad_btc_trade(CORRECTED_FEE);
    let mut invalid = corrected.clone();
    invalid[field] = json!(value);
    let trade_id = invalid["trade_id"].as_str().unwrap();
    let expected_request_error = format!("failed to parse trade {trade_id} for BTC-PERPETUAL");
    let expected_parse_error = format!("invalid Deribit fill {field}");

    *state.user_trades_result.lock().await = trades_result(&[valid_btc_trade(), invalid.clone()]);

    for instrument in [Some(instrument_id), None] {
        let error = client
            .request_fill_reports(account_id, instrument, None, None)
            .await
            .expect_err("a required malformed trade must fail the whole fill request");

        assert_eq!(error.to_string(), expected_request_error);
        assert_eq!(
            error.chain().nth(1).unwrap().to_string(),
            expected_parse_error
        );
    }

    invalid["instrument_name"] = json!("BTC-27DEC24");
    *state.user_trades_result.lock().await = trades_result(&[valid_btc_trade(), invalid]);
    state
        .unfiltered_instrument_trades
        .store(true, Ordering::Relaxed);
    let filtered = client
        .request_fill_reports(account_id, Some(instrument_id), None, None)
        .await
        .expect("a trade for another instrument must be filtered before parsing");

    assert_eq!(filtered.len(), 1);
    assert_valid_fill(&filtered[0]);

    *state.user_trades_result.lock().await = trades_result(&[valid_btc_trade(), corrected]);
    let recovered = client
        .request_fill_reports(account_id, Some(instrument_id), None, None)
        .await
        .expect("a request with the corrected trade must succeed");

    assert_eq!(recovered.len(), 2);
    assert_valid_fill(&recovered[0]);
    assert_corrected_fill(&recovered[1]);
}

#[tokio::test]
async fn test_fill_history_accepts_omitted_classification_and_zero_fee() {
    let (addr, state) = start_test_server().await.unwrap();
    let account_id = AccountId::from("DERIBIT-001");
    let instrument_id = test_instrument_id();
    let order_id = VenueOrderId::from("BTC-104817402615");
    let timestamp = now_millis();
    let mut fill = load_json("ws_user_trades_extra_fields.json")["params"]["data"][0].clone();
    fill["timestamp"] = json!(timestamp);
    fill["label"] = json!("O-HISTORY");
    fill.as_object_mut().unwrap().remove("order_type").unwrap();
    fill.as_object_mut().unwrap().remove("liquidity").unwrap();
    let mut zero_fee = fill.clone();
    zero_fee["trade_id"] = json!("307519207");
    zero_fee["amount"] = json!(30);
    zero_fee["price"] = json!(46513.5);
    zero_fee["fee"] = json!(0);
    *state.user_trades_result.lock().await = trades_result(&[fill, zero_fee]);
    *state.positions_result.lock().await = Some(json!([]));

    let mut order = reconciliation_order(order_id.as_str(), "BTC-PERPETUAL", "filled", timestamp);
    order["amount"] = json!(280);
    order["filled_amount"] = json!(280);
    state.order_lookup_responses.lock().await.insert(
        "private/get_order_history_by_currency".to_owned(),
        (StatusCode::OK, json!({"result": [order]})),
    );
    let http = cached_http_client(addr).await;
    let mut exec = connect_scoped_client(addr, Some(vec![instrument_id])).await;

    let direct = http
        .request_fill_reports(account_id, Some(instrument_id), None, None)
        .await
        .unwrap();
    let targeted = exec
        .generate_fill_reports(fill_command(None, Some(order_id)))
        .await
        .unwrap();
    let mass = exec.generate_mass_status(Some(10)).await.unwrap().unwrap();
    let bounded = mass.fill_reports();

    assert!(mass.reports_complete());
    assert_eq!(bounded.len(), 1);

    for reports in [&direct, &targeted, &bounded[&order_id]] {
        assert_eq!(reports.len(), 2);

        for (report, (trade_id, amount, price, fee)) in reports.iter().zip([
            ("307519206", dec!(250), dec!(46512.5), dec!(0.00000269)),
            ("307519207", dec!(30), dec!(46513.5), dec!(0)),
        ]) {
            assert_eq!(report.account_id, account_id);
            assert_eq!(report.instrument_id, instrument_id);
            assert_eq!(report.venue_order_id, order_id);
            assert_eq!(report.trade_id, TradeId::from(trade_id));
            assert_eq!(
                report.client_order_id,
                Some(ClientOrderId::from("O-HISTORY"))
            );
            assert_eq!(report.order_side, OrderSide::Buy);
            assert_eq!(report.last_qty.as_decimal(), amount);
            assert_eq!(report.last_px.as_decimal(), price);
            assert_eq!(report.commission.as_decimal(), fee);
            assert_eq!(report.commission.currency, Currency::BTC());
            assert_eq!(report.liquidity_side, LiquiditySide::NoLiquiditySide);
            assert_eq!(report.ts_event, UnixNanos::from(timestamp * 1_000_000));
        }
    }

    exec.disconnect().await.unwrap();
}

#[rstest]
#[case::null_fee("fee", Some(Value::Null), INVALID_DECIMAL_SIGNIFICAND)]
#[case::empty_fee("fee", Some(json!("")), INVALID_DECIMAL_SIGNIFICAND)]
#[case::invalid_fee("fee", Some(json!("invalid")), INVALID_DECIMAL_SIGNIFICAND)]
#[case::null_price("price", Some(Value::Null), INVALID_DECIMAL_SIGNIFICAND)]
#[case::empty_amount("amount", Some(json!("")), INVALID_DECIMAL_SIGNIFICAND)]
#[case::unreadable_order_id("order_id", Some(json!(123)), "invalid Deribit fill order_id")]
#[case::null_order_id("order_id", Some(Value::Null), "invalid Deribit fill order_id")]
#[case::blank_order_id("order_id", Some(json!(" ")), "invalid Deribit fill order_id")]
#[case::absent_order_id("order_id", None, "invalid Deribit fill order_id")]
#[tokio::test]
async fn test_fill_history_checks_required_values_after_scope(
    #[case] field: &str,
    #[case] value: Option<Value>,
    #[case] expected: &str,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let instrument_id = test_instrument_id();
    let account_id = AccountId::from("DERIBIT-001");
    let good_order = VenueOrderId::from("BTC-ORDER-VALID");
    let invalid_order = VenueOrderId::from("BTC-ORDER-BAD");
    let timestamp = now_millis();
    let mut good = valid_btc_trade();
    good["timestamp"] = json!(timestamp);
    let mut invalid = bad_btc_trade(CORRECTED_FEE);
    invalid["timestamp"] = json!(timestamp);

    if let Some(value) = value {
        invalid[field] = value;
    } else {
        invalid.as_object_mut().unwrap().remove(field).unwrap();
    }

    *state.user_trades_result.lock().await = trades_result(&[good, invalid]);
    let http = cached_http_client(addr).await;
    let mut exec = connect_scoped_client(addr, Some(vec![instrument_id])).await;

    let target = if field == "order_id" {
        good_order
    } else {
        invalid_order
    };

    let direct = http
        .request_fill_reports(account_id, Some(instrument_id), None, None)
        .await
        .unwrap_err();
    let targeted = exec
        .generate_fill_reports(fill_command(None, Some(target)))
        .await
        .unwrap_err();
    let bounded = exec.generate_mass_status(Some(60)).await.unwrap_err();
    for error in [direct, targeted, bounded] {
        let message = format!("{error:#}");
        assert!(message.contains("BTC-BAD"), "error was {message}");
        assert!(message.contains(expected), "error was {message}");
    }

    if field != "order_id" {
        let targeted = exec
            .generate_fill_reports(fill_command(Some(instrument_id), Some(good_order)))
            .await
            .unwrap();
        assert_eq!(targeted.len(), 1);
        assert_valid_fill(&targeted[0]);
    }

    exec.disconnect().await.unwrap();
}

#[rstest]
#[case::single_page(false, json!("BTC-VALID"))]
#[case::replayed_boundary(true, json!("BTC-VALID"))]
#[case::replayed_unreadable_other_id(true, Value::Null)]
#[tokio::test]
async fn test_targeted_fill_history_excludes_other_order_before_deduplication(
    #[case] paginated: bool,
    #[case] unrelated_trade_id: Value,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let instrument_id = test_instrument_id();
    let mut unrelated = bad_btc_trade(CORRECTED_FEE);
    unrelated["trade_id"] = unrelated_trade_id;
    unrelated["fee"] = Value::Null;
    let timestamp = unrelated["timestamp"].as_u64().unwrap();
    let terminal = trades_result(&[unrelated.clone(), valid_btc_trade()]);
    *state.user_trades_result.lock().await = if paginated {
        json!({
            "pages": {"BTC-PERPETUAL": {
                "0": {"has_more": true, "trades": [unrelated]},
                (timestamp.to_string()): terminal,
            }},
        })
    } else {
        terminal
    };
    let mut exec = connect_scoped_client(addr, Some(vec![instrument_id])).await;

    let reports = exec
        .generate_fill_reports(fill_command(
            Some(instrument_id),
            Some(VenueOrderId::from("BTC-ORDER-VALID")),
        ))
        .await
        .unwrap();

    assert_eq!(reports.len(), 1);
    assert_valid_fill(&reports[0]);
    exec.disconnect().await.unwrap();
}

#[rstest]
#[case::requested_order(false, json!("BTC-VALID"))]
#[case::excluded_order(true, json!("BTC-VALID"))]
#[case::excluded_unreadable_trade_id(true, Value::Null)]
#[tokio::test]
async fn test_targeted_fill_history_requires_its_inclusive_boundary_trade(
    #[case] excluded: bool,
    #[case] trade_id: Value,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let instrument_id = test_instrument_id();
    let mut first = valid_btc_trade();
    first["trade_id"] = trade_id;
    if excluded {
        first["order_id"] = json!("BTC-ORDER-EXCLUDED");
        first["fee"] = Value::Null;
    }
    let timestamp = first["timestamp"].as_u64().unwrap();
    let mut other = bad_btc_trade(CORRECTED_FEE);
    other["trade_id"] = json!("BTC-VALID");
    other["fee"] = Value::Null;
    *state.user_trades_result.lock().await = json!({
        "pages": {"BTC-PERPETUAL": {
            "0": {"has_more": true, "trades": [first]},
            (timestamp.to_string()): trades_result(&[other]),
        }},
    });
    let mut exec = connect_scoped_client(addr, Some(vec![instrument_id])).await;

    let error = exec
        .generate_fill_reports(fill_command(
            Some(instrument_id),
            Some(VenueOrderId::from("BTC-ORDER-VALID")),
        ))
        .await
        .expect_err("a different order at the boundary does not replay an observed fill");
    exec.disconnect().await.unwrap();

    assert!(
        error
            .to_string()
            .contains("continuation lacks an observed fill")
    );
}

#[tokio::test]
async fn test_fill_history_rejects_conflicting_copies_of_missing_instrument() {
    let (addr, state) = start_test_server().await.unwrap();
    let http = cached_http_client(addr).await;
    let instrument_id = InstrumentId::from("ETH-PERPETUAL.DERIBIT");
    let mut first = uncached_eth_trade();
    first["timestamp"] = json!(now_millis());
    first.as_object_mut().unwrap().remove("order_type").unwrap();
    first.as_object_mut().unwrap().remove("liquidity").unwrap();

    let mut conflict = first.clone();
    conflict["fee"] = json!("0.00030000000000001");
    *state.user_trades_result.lock().await = trades_result(&[first, conflict]);
    let mut exec = connect_scoped_client(addr, None).await;

    let direct = http
        .request_fill_reports(
            AccountId::from("DERIBIT-001"),
            Some(instrument_id),
            None,
            None,
        )
        .await
        .expect_err("conflicting fees must fail before instrument resolution");
    let targeted = exec
        .generate_fill_reports(fill_command(
            Some(instrument_id),
            Some(VenueOrderId::from("ETH-ORDER-BAD")),
        ))
        .await
        .expect_err("targeted history must detect conflicting fees on an uncached fill");
    let bounded = exec
        .generate_mass_status(Some(15))
        .await
        .expect_err("bounded history must detect conflicting fees on an uncached fill");
    exec.disconnect().await.unwrap();

    for error in [direct, targeted, bounded] {
        assert!(
            error
                .to_string()
                .contains("conflicting Deribit trade ETH-BAD for order ETH-ORDER-BAD"),
            "error was {error:#}",
        );
    }
}

#[rstest]
#[case::fee("fee", json!(UNREPRESENTABLE_FEE), "Overflow when scaling mantissa to fixed precision")]
#[case::trade_id("trade_id", json!(""), "invalid Deribit fill trade_id")]
#[case::direction("direction", json!("sideways"), "Unknown trade direction")]
#[case::amount("amount", json!(0), "cannot be represented as a positive quantity")]
#[case::price("price", json!(UNREPRESENTABLE_FEE), "invalid Deribit fill price")]
#[case::label("label", json!(" "), "invalid Deribit fill label")]
#[tokio::test]
async fn test_invalid_fill_value_cannot_be_reported_as_missing_instrument(
    #[case] field: &str,
    #[case] invalid_value: Value,
    #[case] expected: &str,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let http = cached_http_client(addr).await;
    let instrument_id = InstrumentId::from("ETH-PERPETUAL.DERIBIT");
    let timestamp = now_millis();
    let mut invalid = uncached_eth_trade();
    invalid["timestamp"] = json!(timestamp);
    invalid[field] = invalid_value;
    invalid
        .as_object_mut()
        .unwrap()
        .remove("order_type")
        .unwrap();
    invalid
        .as_object_mut()
        .unwrap()
        .remove("liquidity")
        .unwrap();
    *state.user_trades_result.lock().await = trades_result(&[valid_btc_trade(), invalid]);
    let mut exec = connect_scoped_client(addr, None).await;

    let direct = http
        .request_fill_reports(
            AccountId::from("DERIBIT-001"),
            Some(instrument_id),
            None,
            None,
        )
        .await
        .expect_err("a cache miss must not replace a required fill error");
    let targeted = exec
        .generate_fill_reports(fill_command(
            None,
            Some(VenueOrderId::from("ETH-ORDER-BAD")),
        ))
        .await
        .expect_err("a targeted cache miss must not replace a required fill error");
    let bounded = exec
        .generate_mass_status(Some(15))
        .await
        .expect_err("a bounded cache miss must not replace a required fill error");
    let other_order = exec
        .generate_fill_reports(fill_command(
            None,
            Some(VenueOrderId::from("BTC-ORDER-VALID")),
        ))
        .await
        .unwrap();
    let after_trade = http
        .request_fill_reports(
            AccountId::from("DERIBIT-001"),
            Some(instrument_id),
            Some(UnixNanos::from_millis(timestamp + 1)),
            Some(UnixNanos::from_millis(timestamp + 2)),
        )
        .await
        .unwrap();
    exec.disconnect().await.unwrap();

    for error in [direct, targeted, bounded] {
        let message = format!("{error:#}");
        assert!(message.contains("ETH-PERPETUAL"), "error was {message}");
        assert!(
            message.contains(expected)
                || (field == "fee" && message.contains("exceeds MoneyRaw range")),
            "error was {message}",
        );
    }
    assert_eq!(other_order.len(), 1);
    assert_valid_fill(&other_order[0]);
    assert!(after_trade.is_empty());
}

#[rstest]
#[case::known_currency("EURR", "0.0003", None)]
#[case::unknown_currency("UNKNOWN", "0.0003", Some("Unknown currency: UNKNOWN"))]
#[case::currency_selector("ANY", "0.0003", Some("Unknown currency: ANY"))]
#[case::unrepresentable_fee(
    "EURR",
    UNREPRESENTABLE_FEE,
    Some("Overflow when scaling mantissa to fixed precision")
)]
#[tokio::test]
async fn test_fill_history_checks_unregistered_fee_currencies_on_an_instrument_miss(
    #[case] fee_currency: &str,
    #[case] fee: &str,
    #[case] expected_error: Option<&str>,
) {
    assert!(Currency::try_from_str("EURR").is_none());
    let (addr, state) = start_test_server().await.unwrap();
    let http = cached_http_client(addr).await;
    let instrument_id = InstrumentId::from("BTC_EURR.DERIBIT");
    let order_id = VenueOrderId::from("EURR-ORDER");
    let mut trade = uncached_eth_trade();
    trade["instrument_name"] = json!("BTC_EURR");
    trade["order_id"] = json!(order_id.as_str());
    trade["fee_currency"] = json!(fee_currency);
    trade["fee"] = json!(fee);
    trade["timestamp"] = json!(now_millis());
    trade.as_object_mut().unwrap().remove("order_type").unwrap();
    trade.as_object_mut().unwrap().remove("liquidity").unwrap();
    *state.user_trades_result.lock().await = trades_result(&[trade]);
    let mut exec = connect_scoped_client(addr, None).await;

    let direct = http
        .request_fill_reports(
            AccountId::from("DERIBIT-001"),
            Some(instrument_id),
            None,
            None,
        )
        .await
        .unwrap_err();
    let targeted = exec
        .generate_fill_reports(fill_command(Some(instrument_id), Some(order_id)))
        .await
        .unwrap_err();
    let bounded = exec.generate_mass_status(Some(15)).await;
    exec.disconnect().await.unwrap();

    let mut errors = vec![direct, targeted];
    if expected_error.is_some() {
        errors.push(bounded.unwrap_err());
    } else {
        let bounded = bounded.unwrap().unwrap();
        assert!(bounded.fill_reports().is_empty());
        assert!(!bounded.reports_complete());
    }

    let expected_error = expected_error.unwrap_or("unresolved historical instruments");

    for error in errors {
        let message = format!("{error:#}");
        assert!(message.contains("BTC_EURR"), "error was {message}");
        assert!(
            message.contains(expected_error)
                || (fee == UNREPRESENTABLE_FEE && message.contains("exceeds MoneyRaw range")),
            "error was {message}",
        );
    }
    assert!(Currency::try_from_str("EURR").is_none());
}

#[rstest]
#[case::instrument(Some(test_instrument_id()), "BTC-PERPETUAL")]
#[case::currency(None, "BTC")]
#[tokio::test]
async fn test_fill_history_replays_inclusive_boundary(
    #[case] instrument_id: Option<InstrumentId>,
    #[case] scope: &str,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let http = cached_http_client(addr).await;
    let first = valid_btc_trade();
    let timestamp = first["timestamp"].as_u64().unwrap();
    let start = timestamp - 10;
    let mut second = bad_btc_trade(CORRECTED_FEE);
    second["trade_id"] = first["trade_id"].clone();
    *state.user_trades_result.lock().await = json!({
        "pages": {(scope): {
            (start.to_string()): {"has_more": true, "trades": [first.clone()]},
            (timestamp.to_string()): trades_result(&[first, second]),
        }},
    });

    let reports = http
        .request_fill_reports(
            AccountId::from("DERIBIT-001"),
            instrument_id,
            Some(UnixNanos::from(start * 1_000_000)),
            Some(UnixNanos::from(timestamp * 1_000_000)),
        )
        .await
        .unwrap();
    let requests = state.user_trades_requests.lock().await;

    let scoped_requests = requests
        .iter()
        .filter(|request| request["instrument_name"] == scope || request["currency"] == scope)
        .map(|request| {
            (
                &request["start_timestamp"],
                &request["end_timestamp"],
                &request["sorting"],
            )
        })
        .collect::<Vec<_>>();

    assert_eq!(
        scoped_requests,
        vec![
            (&json!(start), &json!(timestamp), &json!("asc")),
            (&json!(timestamp), &json!(timestamp), &json!("asc")),
        ]
    );
    assert_eq!(reports.len(), 2);
    assert_valid_fill(&reports[0]);
    assert_eq!(
        reports[1].venue_order_id,
        VenueOrderId::from("BTC-ORDER-BAD")
    );
    assert_eq!(reports[1].trade_id, TradeId::from("BTC-VALID"));
    assert_eq!(reports[1].last_qty.as_decimal(), dec!(30));
    assert_eq!(reports[1].last_px.as_decimal(), dec!(50123.5));
    assert_eq!(reports[1].commission, Money::from("0.00036801 BTC"));
    assert_eq!(reports[1].ts_event, reports[0].ts_event);
}

#[tokio::test]
async fn test_fill_history_deduplicates_across_currencies() {
    let (addr, state) = start_test_server().await.unwrap();
    let http = cached_http_client(addr).await;
    let instrument_id = InstrumentId::from("BTC_USDC.DERIBIT");
    let instrument = http.request_instrument(instrument_id).await.unwrap();
    http.cache_instruments(&[instrument]);
    let mut fill = spot_trade();
    fill["price"] = json!(50000.5);
    let mut first = fill.clone();
    first["label"] = json!("");
    first.as_object_mut().unwrap().remove("liquidity").unwrap();
    *state.user_trades_result.lock().await = json!({
        "pages": {
            "BTC": {"0": trades_result(&[first])},
            "USDC": {"0": trades_result(&[fill])},
        },
    });

    let reports = http
        .request_fill_reports(AccountId::from("DERIBIT-001"), None, None, None)
        .await
        .unwrap();

    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].instrument_id, instrument_id);
    assert_eq!(reports[0].venue_order_id, VenueOrderId::from("SPOT-OPEN"));
    assert_eq!(reports[0].trade_id, TradeId::from("SPOT-VALID"));
    assert_eq!(
        reports[0].client_order_id,
        Some(ClientOrderId::from("O-VALID"))
    );
    assert_eq!(reports[0].last_qty.as_decimal(), dec!(0.0002));
    assert_eq!(reports[0].last_px.as_decimal(), dec!(50000.5));
    assert_eq!(reports[0].commission, Money::from("0.00010000 USDC"));
    assert_eq!(reports[0].liquidity_side, LiquiditySide::Taker);
}

#[rstest]
#[case::native_spot(
    "BTC_USDT.DERIBIT",
    user_trade("NATIVE-SPOT-1", "NATIVE-ORDER-1", "BTC_USDT", "buy", "46512", "0.0001", "0", "T", "O-NATIVE"),
    dec!(0.0001), dec!(46512), "0 USDT"
)]
#[case::linear_option_combo(
    "ETH_USDC-IBUT-29JAN27-1000_1400_1700.DERIBIT",
    load_json("ws_user_trades_option_combo.json")["params"]["data"][0].clone(),
    dec!(0.3), dec!(-192.6), "0.0138 USDC"
)]
#[case::zero_price_combo(
    "ETH_USDC-IBUT-29JAN27-1000_1400_1700.DERIBIT",
    {
        let mut fill = load_json("ws_user_trades_option_combo.json")["params"]["data"][0].clone();
        fill["price"] = json!(0);
        fill
    },
    dec!(0.3), dec!(0), "0.0138 USDC"
)]
#[case::inverse_option_combo(
    "BTC-CS-19MAY26-70000_75000.DERIBIT",
    user_trade(
        "BTC-INVERSE-COMBO-1", "BTC-INVERSE-ORDER-1", "BTC-CS-19MAY26-70000_75000",
        "sell", "0.0639", "0.1", "0.000031", "T", "O-INVERSE-COMBO",
    ),
    dec!(0.1), dec!(0.0639), "0.000031 BTC"
)]
#[tokio::test]
async fn test_fill_history_uses_product_precision_without_classification(
    #[case] instrument_id: &str,
    #[case] mut fill: Value,
    #[case] quantity: rust_decimal::Decimal,
    #[case] price: rust_decimal::Decimal,
    #[case] commission: &str,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let http = cached_http_client(addr).await;
    let instrument_id = InstrumentId::from(instrument_id);
    let instrument = http.request_instrument(instrument_id).await.unwrap();
    http.cache_instruments(&[instrument]);
    fill["fee_currency"] = json!(Money::from(commission).currency.code.as_str());
    fill.as_object_mut().unwrap().remove("liquidity").unwrap();
    fill.as_object_mut().unwrap().remove("order_type").unwrap();
    let order_id = VenueOrderId::from(fill["order_id"].as_str().unwrap());
    let trade_id = TradeId::from(fill["trade_id"].as_str().unwrap());
    *state.user_trades_result.lock().await = trades_result(&[fill]);
    let account_id = AccountId::from("DERIBIT-001");

    let reports = http
        .request_fill_reports(account_id, Some(instrument_id), None, None)
        .await
        .unwrap();
    let uncached = cached_http_client(addr)
        .await
        .request_fill_reports(account_id, Some(instrument_id), None, None)
        .await
        .expect_err("a valid fill without its cached instrument must report a historical miss");

    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].instrument_id, instrument_id);
    assert_eq!(reports[0].venue_order_id, order_id);
    assert_eq!(reports[0].trade_id, trade_id);
    assert_eq!(reports[0].last_qty.as_decimal(), quantity);
    assert_eq!(reports[0].last_px.as_decimal(), price);
    assert_eq!(reports[0].commission, Money::from(commission));
    assert_eq!(reports[0].liquidity_side, LiquiditySide::NoLiquiditySide);
    let uncached = uncached.to_string();
    assert!(uncached.contains("unresolved historical instruments"));
    assert!(uncached.contains(&instrument_id.to_string()));
}

#[tokio::test]
async fn test_fill_history_preserves_exact_numeric_tokens() {
    let (addr, state) = start_test_server().await.unwrap();
    let http = cached_http_client(addr).await;
    let mut definition = load_json("http_get_instruments.json")["result"][0].clone();
    definition["tick_size"] = json!("0.000000001");
    definition["min_trade_amount"] = json!("0.000000001");
    let definition: DeribitInstrument = serde_json::from_str(&definition.to_string()).unwrap();
    let now = UnixNanos::default();
    let instrument = parse_deribit_instrument_any(&definition, now, now)
        .unwrap()
        .unwrap();
    http.cache_instruments(&[instrument]);

    let source = std::fs::read_to_string(data_path().join("ws_user_trades_exact.json")).unwrap();
    let fixture: DeribitSubscriptionNotification<Box<RawValue>> =
        serde_json::from_str(&source).unwrap();
    let no_more = serde_json::value::to_raw_value(&false).unwrap();

    let response = DeribitJsonRpcResponse {
        jsonrpc: "2.0".to_string(),
        id: Some(1),
        result: Some(HashMap::from([
            ("trades", fixture.params.data.as_ref()),
            ("has_more", no_more.as_ref()),
        ])),
        error: None,
        testnet: true,
        us_in: None,
        us_out: None,
        us_diff: None,
    };

    *state.user_trades_result.lock().await =
        Value::String(serde_json::to_string(&response).unwrap());

    let reports = http
        .request_fill_reports(
            AccountId::from("DERIBIT-001"),
            Some(test_instrument_id()),
            None,
            None,
        )
        .await
        .unwrap();

    assert_eq!(reports.len(), 3);

    for (report, (trade_id, value, fee)) in reports.iter().zip([
        (
            "BTC-1",
            dec!(100000000.123456789),
            dec!(1000000000.12345678),
        ),
        (
            "BTC-2",
            dec!(100000000.123456788),
            dec!(1000000000.12345679),
        ),
        ("BTC-3", dec!(100000000.005000001), dec!(0.00011403)),
    ]) {
        assert_eq!(report.trade_id, TradeId::from(trade_id));
        assert_eq!(report.last_qty.as_decimal(), value);
        assert_eq!(report.last_px.as_decimal(), value);
        assert_eq!(report.commission.as_decimal(), fee);
    }
}

#[rstest]
#[case::amount("amount")]
#[case::price("price")]
#[case::fee("fee")]
#[tokio::test]
async fn test_fill_history_rejects_numeric_tokens_that_require_rounding(#[case] field: &str) {
    let (addr, state) = start_test_server().await.unwrap();
    let http = cached_http_client(addr).await;
    let instrument_id = test_instrument_id();
    let mut first = valid_btc_trade();
    first["timestamp"] = json!(now_millis());
    first.as_object_mut().unwrap().remove("order_type").unwrap();
    first.as_object_mut().unwrap().remove("liquidity").unwrap();
    first[field] = json!("EXACT");
    let mut duplicate = first.clone();
    duplicate[field] = json!("ROUNDED");

    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "result": trades_result(&[first, duplicate]),
        "testnet": true,
    })
    .to_string()
    .replace("\"EXACT\"", "1.1234567890123456789012345679")
    .replace("\"ROUNDED\"", "1.12345678901234567890123456789");
    *state.user_trades_result.lock().await = Value::String(body);
    let mut exec = connect_scoped_client(addr, Some(vec![instrument_id])).await;

    let direct = http
        .request_fill_reports(
            AccountId::from("DERIBIT-001"),
            Some(instrument_id),
            None,
            None,
        )
        .await
        .expect_err("direct history must reject an unrepresentable token in a replay");
    let targeted = exec
        .generate_fill_reports(fill_command(
            Some(instrument_id),
            Some(VenueOrderId::from("BTC-ORDER-VALID")),
        ))
        .await
        .expect_err("targeted history must reject an unrepresentable token in a replay");
    let bounded = exec
        .generate_mass_status(Some(15))
        .await
        .expect_err("bounded history must reject an unrepresentable token in a replay");
    exec.disconnect().await.unwrap();

    for error in [direct, targeted, bounded] {
        let message = format!("{error:#}");
        assert!(message.contains("BTC-VALID"), "error was {message}");
        assert!(
            message.contains("high precision that can not be represented"),
            "error was {message}",
        );
    }
}

#[rstest]
#[case::empty_continuation(trades_result(&[]), "continuation lacks trades")]
#[case::stalled(json!({"has_more": true, "trades": [valid_btc_trade()]}), "cannot advance")]
#[case::unreadable_result(Value::Null, "neither result nor error")]
#[case::invalid_duplicate(
    trades_result(&[history_trade_with("fee", Value::Null)]), INVALID_DECIMAL_SIGNIFICAND
)]
#[case::conflicting_duplicate(
    trades_result(&[history_trade_with("fee", json!("0.000100001"))]), "conflicting Deribit trade"
)]
#[case::unreadable_cursor(
    json!({"has_more": true, "trades": [valid_btc_trade(), ({
        let mut other = history_trade_with("timestamp", Value::Null);
        other["instrument_name"] = json!("ETH-PERPETUAL");
        other
    })]}),
    "has no continuation timestamp",
)]
#[case::out_of_order_terminal(
    trades_result(&[valid_btc_trade(), {
        let mut trade = bad_btc_trade(CORRECTED_FEE);
        trade["timestamp"] = json!(1_700_000_000_002_u64);
        trade
    }, {
        let mut trade = history_trade_with("trade_id", json!("BTC-LATE"));
        trade["timestamp"] = json!(1_700_000_000_001_u64);
        trade
    }]),
    "out-of-order or out-of-window timestamp",
)]
#[case::conflicting_client_order_id(
    trades_result(&[history_trade_with("label", json!("O-OTHER"))]), "conflicting Deribit trade label"
)]
#[case::conflicting_liquidity(
    trades_result(&[history_trade_with("liquidity", json!("M"))]), "conflicting Deribit trade liquidity"
)]
#[tokio::test]
async fn test_fill_history_fails_incomplete_or_invalid_continuation(
    #[case] continuation: Value,
    #[case] expected: &str,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let instrument_id = test_instrument_id();
    let http = cached_http_client(addr).await;
    let first = valid_btc_trade();
    let timestamp = first["timestamp"].as_u64().unwrap();
    let start = timestamp - 10;
    *state.user_trades_result.lock().await = json!({
        "pages": {"BTC-PERPETUAL": {
            (start.to_string()): {"has_more": true, "trades": [first]},
            (timestamp.to_string()): continuation,
            ((timestamp + 1).to_string()): trades_result(&[]),
        }},
    });

    let error = http
        .request_fill_reports(
            AccountId::from("DERIBIT-001"),
            Some(instrument_id),
            Some(UnixNanos::from(start * 1_000_000)),
            None,
        )
        .await
        .unwrap_err();

    let message = format!("{error:#}");
    assert!(message.contains(expected), "error was {message}");
}

fn history_trade_with(field: &str, value: Value) -> Value {
    let mut trade = valid_btc_trade();
    trade[field] = value;
    trade
}

#[rstest]
#[case::empty_terminal(trades_result(&[]), true)]
#[case::out_of_window_terminal(trades_result(&[valid_btc_trade()]), false)]
#[tokio::test]
async fn test_fill_history_crosses_only_out_of_window_stalled_timestamp(
    #[case] page: Value,
    #[case] complete: bool,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let http = cached_http_client(addr).await;
    let fill = history_trade_with("order_id", Value::Null);
    let timestamp = fill["timestamp"].as_u64().unwrap();
    *state.user_trades_result.lock().await = json!({
        "pages": {"BTC-PERPETUAL": {
            (timestamp.to_string()): {"has_more": true, "trades": [fill]},
            ((timestamp + 1).to_string()): page,
        }},
    });

    let reports = http
        .request_fill_reports(
            AccountId::from("DERIBIT-001"),
            Some(test_instrument_id()),
            Some(UnixNanos::from(timestamp * 1_000_000 + 1)),
            Some(UnixNanos::from((timestamp + 10) * 1_000_000)),
        )
        .await;

    if complete {
        assert!(reports.unwrap().is_empty());
    } else {
        assert!(
            reports
                .unwrap_err()
                .to_string()
                .contains("out-of-window timestamp")
        );
    }
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_millis() as u64
}

fn reconciliation_order(
    order_id: &str,
    instrument_name: &str,
    order_state: &str,
    ts_ms: u64,
) -> Value {
    json!({
        "label": order_id,
        "price": "50000.0",
        "amount": "10",
        "direction": "buy",
        "time_in_force": "good_til_cancelled",
        "instrument_name": instrument_name,
        "api": true,
        "order_id": order_id,
        "creation_timestamp": ts_ms,
        "filled_amount": 0.0,
        "last_update_timestamp": ts_ms,
        "post_only": false,
        "reduce_only": false,
        "average_price": 0.0,
        "order_state": order_state,
        "order_type": "limit",
    })
}

fn reconciliation_position(instrument_name: &str, size: i64) -> Value {
    let mut position = load_json("http_get_positions.json")["result"][0].clone();
    position["instrument_name"] = json!(instrument_name);
    position["size"] = json!(size);
    position
}

fn btc_scope() -> Vec<InstrumentId> {
    vec![InstrumentId::from("BTC-PERPETUAL.DERIBIT")]
}

async fn set_open_orders(state: &TestServerState, orders: &[Value]) {
    state.order_lookup_responses.lock().await.insert(
        "private/get_open_orders".to_string(),
        (StatusCode::OK, json!({"result": orders})),
    );
}

fn trade_notification(trades: &[Value]) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "subscription",
        "params": {"channel": "user.trades.any.any.raw", "data": trades},
    })
}

async fn send_trade_notification(state: &TestServerState, trades: &[Value]) {
    *state.notification.lock().await = Some(trade_notification(trades));
}

fn spot_trade() -> Value {
    let mut trade = valid_btc_trade();
    trade["instrument_name"] = json!("BTC_USDC");
    trade["trade_id"] = json!("SPOT-VALID");
    trade["order_id"] = json!("SPOT-OPEN");
    trade["price"] = json!("50000.123");
    trade["amount"] = json!("0.0002");
    trade["fee_currency"] = json!("USDC");
    trade
}

async fn connect_scoped_client(
    addr: SocketAddr,
    load_ids: Option<Vec<InstrumentId>>,
) -> DeribitExecutionClient {
    let mut config = create_test_exec_config(addr);
    config.load_ids = load_ids;
    let (mut client, _rx, cache) = create_test_execution_client_with_config(config);
    add_test_account_to_cache(&cache, AccountId::from("DERIBIT-001"));
    client.connect().await.expect("connect");
    client
}

fn order_reports_command(open_only: bool) -> GenerateOrderStatusReports {
    GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        open_only,
        None,
        None,
        None,
        None,
        None,
        None,
    )
}

fn position_reports_command(instrument_id: Option<InstrumentId>) -> GeneratePositionStatusReports {
    GeneratePositionStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        instrument_id,
        None,
        None,
        None,
        None,
        None,
    )
}

#[rstest]
#[tokio::test]
async fn test_bulk_reconciliation_classifies_mixed_instrument_misses() {
    let (addr, state) = start_test_server().await.unwrap();
    let btc = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    let ts_ms = now_millis();

    let open_orders = [
        reconciliation_order("BTC-OPEN", "BTC-PERPETUAL", "open", ts_ms),
        reconciliation_order("ETH-OPEN", "ETH-PERPETUAL", "open", ts_ms),
    ];

    let positions_result = json!([
        reconciliation_position("BTC-PERPETUAL", 50),
        reconciliation_position("ETH-PERPETUAL", 2),
    ]);
    set_open_orders(&state, &open_orders).await;
    *state.positions_result.lock().await = Some(positions_result.clone());
    let mut recent_btc = valid_btc_trade();
    recent_btc["timestamp"] = json!(ts_ms);
    let mut recent_eth = uncached_eth_trade();
    recent_eth["timestamp"] = json!(ts_ms);
    *state.user_trades_result.lock().await = trades_result(&[recent_btc, recent_eth]);
    let mut closed = reconciliation_order("BTC-ORDER-VALID", "BTC-PERPETUAL", "filled", ts_ms);
    closed["filled_amount"] = json!(10);
    state.order_lookup_responses.lock().await.insert(
        "private/get_order_history_by_currency".to_owned(),
        (StatusCode::OK, json!({"result": [closed]})),
    );

    let mut scoped = connect_scoped_client(addr, Some(btc_scope())).await;
    let orders = scoped
        .generate_order_status_reports(&order_reports_command(true))
        .await
        .expect("out-of-scope open order is omitted");
    let fills = scoped
        .generate_fill_reports(fill_command(None, None))
        .await
        .expect("out-of-scope fill is omitted");
    let positions = scoped
        .generate_position_status_reports(&position_reports_command(None))
        .await
        .expect("out-of-scope position is omitted");
    let mass_status = scoped
        .generate_mass_status(Some(15))
        .await
        .expect("complete scoped mass status")
        .expect("mass status");
    scoped.disconnect().await.unwrap();

    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].instrument_id, btc);
    assert_eq!(orders[0].venue_order_id, VenueOrderId::from("BTC-OPEN"));
    assert_eq!(fills.len(), 1);
    assert_valid_fill(&fills[0]);
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].instrument_id, btc);
    assert!(mass_status.reports_complete());
    assert_eq!(
        mass_status.lookback_start(),
        Some(mass_status.ts_init - DurationNanos::from_mins(15)),
    );

    set_open_orders(&state, &[]).await;
    *state.positions_result.lock().await = Some(json!([]));
    let mut open_miss = connect_scoped_client(addr, None).await;
    set_open_orders(&state, &open_orders).await;
    *state.positions_result.lock().await = Some(positions_result);

    let open_error = open_miss
        .generate_order_status_reports(&order_reports_command(true))
        .await
        .expect_err("in-scope open miss fails the request");
    let position_error = open_miss
        .generate_position_status_reports(&position_reports_command(None))
        .await
        .expect_err("in-scope position miss fails the request");
    let targeted = open_miss
        .generate_position_status_reports(&position_reports_command(Some(btc)))
        .await
        .expect("unrelated position miss does not poison a targeted query");
    let fill_error = open_miss
        .generate_fill_reports(fill_command(None, None))
        .await
        .expect_err("in-scope historical fill miss fails a direct request");
    *state.positions_result.lock().await =
        Some(json!([reconciliation_position("BTC-PERPETUAL", 50)]));
    set_open_orders(&state, &[]).await;
    let mass_status = open_miss
        .generate_mass_status(Some(15))
        .await
        .expect("bounded historical miss returns the other reports")
        .expect("mass status");
    open_miss.disconnect().await.unwrap();

    let open_message = open_error.to_string();
    assert!(
        open_message
            .contains("Open order ETH-OPEN has unresolved instrument ETH-PERPETUAL.DERIBIT"),
        "error was: {open_message}"
    );
    assert!(
        position_error
            .to_string()
            .contains("Position has unresolved instrument ETH-PERPETUAL.DERIBIT")
    );
    assert_eq!(targeted.len(), 1);
    assert_eq!(targeted[0].instrument_id, btc);
    assert!(
        fill_error
            .to_string()
            .contains("unresolved historical instruments: ETH-PERPETUAL.DERIBIT"),
        "error was: {fill_error}"
    );
    assert!(!mass_status.reports_complete());
    assert_eq!(
        mass_status.lookback_start(),
        Some(mass_status.ts_init - DurationNanos::from_mins(15)),
    );
    assert_eq!(
        mass_status
            .fill_reports()
            .get(&VenueOrderId::from("BTC-ORDER-VALID"))
            .map(Vec::len),
        Some(1)
    );
    assert!(
        mass_status
            .fill_reports()
            .get(&VenueOrderId::from("ETH-ORDER-BAD"))
            .is_none()
    );
}

#[rstest]
#[tokio::test]
async fn test_explicit_scope_omits_cached_out_of_scope_orders() {
    let (addr, state) = start_test_server().await.unwrap();
    let ts_ms = now_millis();
    let mut outside_scope = reconciliation_order("BTC-DATED", "BTC-27DEC24", "open", ts_ms);
    outside_scope["order_state"] = json!("future_state");
    set_open_orders(
        &state,
        &[
            reconciliation_order("BTC-OPEN", "BTC-PERPETUAL", "open", ts_ms),
            outside_scope,
        ],
    )
    .await;
    let mut client = connect_scoped_client(addr, Some(btc_scope())).await;

    let orders = client
        .generate_order_status_reports(&order_reports_command(true))
        .await
        .expect("cached out-of-scope order is omitted");
    client.disconnect().await.unwrap();

    assert_eq!(orders.len(), 1);
    assert_eq!(
        orders[0].instrument_id,
        InstrumentId::from("BTC-PERPETUAL.DERIBIT")
    );
    assert_eq!(orders[0].venue_order_id, VenueOrderId::from("BTC-OPEN"));
}

#[rstest]
#[case::open_endpoint("private/get_open_orders", "open", "order_type", "trailing_stop", true)]
#[case::open_endpoint_full_history(
    "private/get_open_orders",
    "open",
    "time_in_force",
    "future_tif",
    false
)]
#[case::history_endpoint(
    "private/get_order_history_by_currency",
    "triggered",
    "order_type",
    "trailing_stop",
    false
)]
#[case::unknown_state_in_history(
    "private/get_order_history_by_currency",
    "open",
    "order_state",
    "future_state",
    false
)]
#[tokio::test]
async fn test_unmappable_required_order_fails_periodic_and_startup_reads(
    #[case] method: &str,
    #[case] order_state: &str,
    #[case] field: &str,
    #[case] value: &str,
    #[case] open_only: bool,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let mut client = connect_scoped_client(addr, Some(btc_scope())).await;
    let now = now_millis();
    let mut bad = reconciliation_order(
        "BTC-UNMAPPABLE",
        "BTC-PERPETUAL",
        order_state,
        now - 7_200_000,
    );
    bad[field] = value.into();
    state.order_lookup_responses.lock().await.insert(
        method.to_owned(),
        (StatusCode::OK, json!({"result": [bad]})),
    );
    let mut command = order_reports_command(open_only);
    command.start = Some(UnixNanos::from_millis(now - 3_600_000));

    let periodic = client
        .generate_order_status_reports(&command)
        .await
        .unwrap_err();
    let startup = client.generate_mass_status(Some(60)).await.unwrap_err();
    client.disconnect().await.unwrap();

    for e in [periodic, startup] {
        assert_eq!(
            e.to_string(),
            "failed to parse Deribit order BTC-UNMAPPABLE for BTC-PERPETUAL.DERIBIT"
        );
        assert!(format!("{e:#}").contains(&format!("{field} '{value}'")));
    }
}

#[rstest]
#[case::in_window(Some(0), "Unknown Deribit time_in_force 'future_tif'", true, false)]
#[case::out_of_window(
    Some(7_200_000),
    "Unknown Deribit time_in_force 'future_tif'",
    false,
    true
)]
#[case::unrepresentable_timestamp(
    None,
    "Deribit order last_update_timestamp overflows nanoseconds",
    true,
    true
)]
#[tokio::test]
async fn test_unmappable_closed_order_marks_only_bounded_history_incomplete(
    #[case] age_ms: Option<u64>,
    #[case] reason: &str,
    #[case] incomplete: bool,
    #[case] retains_open_order: bool,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let mut client = connect_scoped_client(addr, Some(btc_scope())).await;
    let now = now_millis();
    let old = now - 10_800_000;
    set_open_orders(
        &state,
        &[reconciliation_order(
            "BTC-HISTORY-BAD",
            "BTC-PERPETUAL",
            "open",
            old,
        )],
    )
    .await;
    let mut bad = reconciliation_order("BTC-HISTORY-BAD", "BTC-PERPETUAL", "cancelled", now);
    if let Some(age_ms) = age_ms {
        bad["time_in_force"] = json!("future_tif");
        bad["last_update_timestamp"] = json!(now - age_ms);
    } else {
        bad["last_update_timestamp"] = json!(u64::MAX);
    }

    let mut good = reconciliation_order("BTC-ORDER-VALID", "BTC-PERPETUAL", "filled", now);
    good["filled_amount"] = json!(10);
    let mut trade = valid_btc_trade();
    trade["timestamp"] = json!(now);
    *state.user_trades_result.lock().await = trades_result(&[trade]);
    state.order_lookup_responses.lock().await.insert(
        "private/get_order_history_by_currency".to_owned(),
        (StatusCode::OK, json!({"result": [bad, good]})),
    );

    let mass = client
        .generate_mass_status(Some(15))
        .await
        .unwrap()
        .unwrap();
    let direct = client
        .generate_order_status_reports(&order_reports_command(false))
        .await
        .unwrap_err();
    let unbounded = client.generate_mass_status(None).await.unwrap_err();
    client.disconnect().await.unwrap();

    let orders = mass.order_reports();
    assert_eq!(
        orders
            .get(&VenueOrderId::from("BTC-HISTORY-BAD"))
            .map(|report| (report.order_status, report.ts_last)),
        retains_open_order.then_some((OrderStatus::Accepted, UnixNanos::from_millis(old))),
    );
    assert_eq!(orders.len(), 1 + usize::from(retains_open_order));
    let report = &orders[&VenueOrderId::from("BTC-ORDER-VALID")];
    assert_eq!(report.instrument_id, test_instrument_id());
    assert_eq!(report.order_status, OrderStatus::Filled);
    assert_eq!(report.order_type, OrderType::Limit);
    assert_eq!(report.time_in_force, TimeInForce::Gtc);
    assert_eq!(report.filled_qty, Quantity::from("10"));
    let fills = mass.fill_reports();
    assert_eq!(fills.len(), 1);
    let reports = &fills[&VenueOrderId::from("BTC-ORDER-VALID")];
    assert_eq!(reports.len(), 1);
    assert_valid_fill(&reports[0]);
    assert_eq!(mass.reports_complete(), !incomplete);
    assert_eq!(
        mass.lookback_start(),
        Some(mass.ts_init - DurationNanos::from_mins(15)),
    );

    for e in [direct, unbounded] {
        assert_eq!(
            e.to_string(),
            "failed to parse Deribit order BTC-HISTORY-BAD for BTC-PERPETUAL.DERIBIT"
        );
        assert!(format!("{e:#}").contains(reason));
    }
}

#[rstest]
#[case::complete(15, true, true)]
#[case::beyond_recent_retention(60, true, false)]
#[case::missing_fill_order(15, false, false)]
#[tokio::test]
async fn test_bounded_mass_status_retains_active_orders_and_checks_history_coverage(
    #[case] lookback_mins: u64,
    #[case] linked: bool,
    #[case] complete: bool,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let now = now_millis();
    let old = now - 7_200_000;
    let mut trade = valid_btc_trade();
    trade["timestamp"] = json!(now);
    *state.user_trades_result.lock().await = trades_result(&[trade]);

    set_open_orders(
        &state,
        &[
            reconciliation_order("OLD-OPEN", "BTC-PERPETUAL", "open", old),
            reconciliation_order("CLOSED-DURING-READ", "BTC-PERPETUAL", "open", old),
        ],
    )
    .await;

    let mut canceled =
        reconciliation_order("CLOSED-DURING-READ", "BTC-PERPETUAL", "cancelled", old);
    canceled["last_update_timestamp"] = json!(now);
    let mut history = vec![
        reconciliation_order("OLD-HISTORY-OPEN", "BTC-PERPETUAL", "open", old),
        reconciliation_order("OLD-CLOSED", "BTC-PERPETUAL", "cancelled", old),
        canceled,
    ];

    if linked {
        let mut order = reconciliation_order("BTC-ORDER-VALID", "BTC-PERPETUAL", "filled", old);
        order["last_update_timestamp"] = json!(now);
        order["filled_amount"] = json!(10);
        history.push(order);
    }

    state.order_lookup_responses.lock().await.insert(
        "private/get_order_history_by_currency".to_owned(),
        (StatusCode::OK, json!({"result": history})),
    );
    let mut client = connect_scoped_client(addr, Some(btc_scope())).await;
    let mass = client
        .generate_mass_status(Some(lookback_mins))
        .await
        .unwrap()
        .unwrap();
    let unbounded = client.generate_mass_status(None).await.unwrap().unwrap();
    client.disconnect().await.unwrap();

    let start = mass.ts_init - DurationNanos::from_mins(lookback_mins);
    assert_eq!(mass.lookback_start(), Some(start));
    assert_eq!(mass.reports_complete(), complete);
    let orders = mass.order_reports();
    assert_eq!(orders.len(), 3 + usize::from(linked));

    for id in ["OLD-OPEN", "OLD-HISTORY-OPEN"] {
        let report = &orders[&VenueOrderId::from(id)];
        assert_eq!(report.order_status, OrderStatus::Accepted);
        assert_eq!(report.ts_last, UnixNanos::from_millis(old));
    }

    let canceled = &orders[&VenueOrderId::from("CLOSED-DURING-READ")];
    assert_eq!(canceled.order_status, OrderStatus::Canceled);
    assert_eq!(canceled.ts_last, UnixNanos::from_millis(now));

    if linked {
        let updated = &orders[&VenueOrderId::from("BTC-ORDER-VALID")];
        assert_eq!(updated.ts_accepted, UnixNanos::from_millis(old));
        assert_eq!(updated.ts_last, UnixNanos::from_millis(now));
    }

    let fills = mass.fill_reports();
    assert_eq!(fills.len(), 1);
    assert_eq!(fills[&VenueOrderId::from("BTC-ORDER-VALID")].len(), 1);
    assert_valid_fill(&fills[&VenueOrderId::from("BTC-ORDER-VALID")][0]);
    assert_eq!(unbounded.lookback_start(), None);
    assert!(unbounded.reports_complete());
    assert_eq!(
        unbounded.order_reports()[&VenueOrderId::from("OLD-CLOSED")].order_status,
        OrderStatus::Canceled,
    );
    assert_eq!(
        unbounded.order_reports()[&VenueOrderId::from("CLOSED-DURING-READ")].order_status,
        OrderStatus::Accepted,
    );
}

#[rstest]
#[case::currency(None)]
#[case::instrument(Some(test_instrument_id()))]
#[tokio::test]
async fn test_fill_reports_filter_exact_start_after_millisecond_query(
    #[case] instrument_id: Option<InstrumentId>,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let client = cached_http_client(addr).await;
    let floor_ms = now_millis() - 1_000;
    let floor = UnixNanos::from_millis(floor_ms);
    let mut before = bad_btc_trade(UNREPRESENTABLE_FEE);
    before["timestamp"] = json!(floor_ms);
    let mut inside = valid_btc_trade();
    inside["timestamp"] = json!(floor_ms + 1);
    *state.user_trades_result.lock().await = trades_result(&[before, inside]);

    let reports = client
        .request_fill_reports(
            AccountId::from("DERIBIT-001"),
            instrument_id,
            Some(floor + DurationNanos::new(1)),
            None,
        )
        .await
        .unwrap();
    let required = client
        .request_fill_reports(
            AccountId::from("DERIBIT-001"),
            instrument_id,
            Some(floor),
            None,
        )
        .await
        .unwrap_err();

    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].ts_event, UnixNanos::from_millis(floor_ms + 1));
    assert_valid_fill(&reports[0]);
    assert_commission_failure(&required);
}

#[rstest]
#[tokio::test]
async fn test_order_report_instrument_filter_omits_unmappable_history_row() {
    let (addr, state) = start_test_server().await.unwrap();
    let client = cached_http_client(addr).await;
    let now = now_millis();
    let bad = reconciliation_order("BTC-DATED", "BTC-27DEC24", "future_state", now);
    let good = reconciliation_order("BTC-HISTORY-VALID", "BTC-PERPETUAL", "cancelled", now);
    state.order_lookup_responses.lock().await.insert(
        "private/get_order_history_by_instrument".to_owned(),
        (StatusCode::OK, json!({"result": [bad, good]})),
    );

    let reports = client
        .request_order_status_reports(
            AccountId::from("DERIBIT-001"),
            Some(test_instrument_id()),
            Some(UnixNanos::from_millis(now)),
            Some(UnixNanos::from_millis(now)),
            false,
        )
        .await
        .unwrap();

    assert_eq!(reports.len(), 1);
    assert_eq!(
        reports[0].venue_order_id,
        VenueOrderId::from("BTC-HISTORY-VALID")
    );
    assert_eq!(reports[0].instrument_id, test_instrument_id());
    assert_eq!(reports[0].order_status, OrderStatus::Canceled);
}

#[rstest]
#[tokio::test]
async fn test_unreadable_position_fails_the_report_request() {
    let (addr, state) = start_test_server().await.unwrap();
    let mut position = reconciliation_position("BTC-PERPETUAL", 1);
    position["direction"] = json!("zero");
    *state.positions_result.lock().await = Some(json!([position]));
    let mut client = connect_scoped_client(addr, None).await;

    let error = client
        .generate_position_status_reports(&position_reports_command(None))
        .await
        .expect_err("zero direction with a non-zero size fails the request");
    client.disconnect().await.unwrap();

    let source = error.source().map_or_default(ToString::to_string);

    assert_eq!(
        error.to_string(),
        "failed to parse position BTC-PERPETUAL.DERIBIT"
    );
    assert!(source.contains("has non-zero size"), "source was {source}");
}

#[rstest]
#[tokio::test]
async fn test_linear_futures_position_reports_use_base_size() {
    let (addr, state) = start_test_server().await.unwrap();
    let perpetual = InstrumentId::from("BTC_USDC-PERPETUAL.DERIBIT");
    let future = InstrumentId::from("BTC_USDC-1JAN27.DERIBIT");
    let inverse = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    let option = InstrumentId::from("BTC_USDC-29JAN27-48000-C.DERIBIT");

    let mut long = reconciliation_position("BTC_USDC-PERPETUAL", 0);
    long["size"] = serde_json::from_str("5.108286").unwrap();
    long["size_currency"] = serde_json::from_str("0.00010000").unwrap();
    long["average_price"] = json!("51017.912345678123456789");
    let mut short = reconciliation_position("BTC_USDC-1JAN27", 0);
    short["direction"] = json!("sell");
    short["size"] = serde_json::from_str("-10.221898").unwrap();
    short["size_currency"] = serde_json::from_str("-0.0002").unwrap();
    short["average_price"] = serde_json::from_str("51108.8891").unwrap();
    let mut option_position = reconciliation_position("BTC_USDC-29JAN27-48000-C", 0);
    option_position["kind"] = json!("option");
    option_position["size"] = serde_json::from_str("0.25").unwrap();
    let mut flat = reconciliation_position("BTC_USDC-PERPETUAL", 0);
    flat["direction"] = json!("zero");
    flat["size_currency"] = Value::Null;

    *state.positions_result.lock().await = Some(json!([
        long,
        short,
        reconciliation_position("BTC-PERPETUAL", 50),
        option_position,
        flat,
    ]));
    let mut client =
        connect_scoped_client(addr, Some(vec![perpetual, future, inverse, option])).await;
    let direct = client
        .generate_position_status_reports(&position_reports_command(None))
        .await
        .unwrap();
    let mass = client
        .generate_mass_status(Some(15))
        .await
        .unwrap()
        .unwrap();
    client.disconnect().await.unwrap();

    let mass_positions = mass.position_reports();
    assert_eq!(direct.len(), 4);
    assert_eq!(mass_positions.len(), 4);

    for (id, side, signed_qty, precision, avg_px) in [
        (
            perpetual,
            PositionSide::Long,
            dec!(0.0001),
            4,
            dec!(51017.912345678123456789),
        ),
        (
            future,
            PositionSide::Short,
            dec!(-0.0002),
            4,
            dec!(51108.8891),
        ),
        (inverse, PositionSide::Long, dec!(50), 0, dec!(7440.18)),
        (option, PositionSide::Long, dec!(0.25), 2, dec!(7440.18)),
    ] {
        let direct_report = direct
            .iter()
            .find(|report| report.instrument_id == id)
            .unwrap();
        assert_eq!(mass_positions[&id].len(), 1);

        for report in [direct_report, &mass_positions[&id][0]] {
            assert_eq!(report.account_id, client.account_id());
            assert_eq!(report.instrument_id, id);
            assert_eq!(report.position_side, side);
            assert_eq!(report.quantity.as_decimal(), signed_qty.abs());
            assert_eq!(report.quantity.precision, precision);
            assert_eq!(report.signed_decimal_qty, signed_qty);
            assert_eq!(report.avg_px_open, Some(avg_px));
        }
    }
}

#[rstest]
#[case::missing(None, "size_currency is missing or zero")]
#[case::zero(Some("0"), "size_currency is missing or zero")]
#[case::rounds_to_zero(Some("0.00001"), "rounds to zero")]
#[case::rounds_to_nonzero(Some("0.00015"), "is not exact")]
#[case::out_of_range(Some("10000000000000000000000000"), "is not representable")]
#[tokio::test]
async fn test_unusable_linear_base_size_fails_the_position_report_read(
    #[case] size_currency: Option<&str>,
    #[case] expected_cause: &str,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let inverse = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    let linear = InstrumentId::from("BTC_USDC-PERPETUAL.DERIBIT");
    let mut position = reconciliation_position("BTC_USDC-PERPETUAL", 6);
    if let Some(size_currency) = size_currency {
        position["size_currency"] = serde_json::from_str(size_currency).unwrap();
    } else {
        position.as_object_mut().unwrap().remove("size_currency");
    }

    *state.positions_result.lock().await = Some(json!([
        reconciliation_position("BTC-PERPETUAL", 50),
        position,
    ]));
    let mut client = connect_scoped_client(addr, Some(vec![inverse, linear])).await;

    let direct = client
        .generate_position_status_reports(&position_reports_command(None))
        .await
        .unwrap_err();
    let mass = client.generate_mass_status(Some(15)).await.unwrap_err();
    let targeted = client
        .generate_position_status_reports(&position_reports_command(Some(inverse)))
        .await
        .unwrap();
    client.disconnect().await.unwrap();

    for error in [direct, mass] {
        assert_eq!(
            error.to_string(),
            "failed to parse position BTC_USDC-PERPETUAL.DERIBIT"
        );
        let cause = error.source().map_or_default(ToString::to_string);
        assert!(cause.contains(expected_cause), "cause was {cause}");
    }

    assert_eq!(targeted.len(), 1);
    assert_eq!(targeted[0].instrument_id, inverse);
    assert_eq!(targeted[0].quantity.as_decimal(), dec!(50));
}

#[rstest]
#[tokio::test]
async fn test_flat_uncached_position_does_not_fail_reconciliation() {
    let (addr, state) = start_test_server().await.unwrap();
    *state.positions_result.lock().await =
        Some(json!([reconciliation_position("ETH-PERPETUAL", 0)]));
    let mut client = connect_scoped_client(addr, None).await;

    let reports = client
        .generate_position_status_reports(&position_reports_command(None))
        .await
        .expect("flat position is omitted before instrument resolution");
    client.disconnect().await.unwrap();

    assert!(reports.is_empty());
}

#[rstest]
#[tokio::test]
async fn test_incomplete_window_emits_flat_report_for_closed_cached_position() {
    let (addr, state) = start_test_server().await.unwrap();
    let ts_ms = now_millis();
    let mut recent_btc = valid_btc_trade();
    recent_btc["timestamp"] = json!(ts_ms);
    let mut recent_eth = uncached_eth_trade();
    recent_eth["timestamp"] = json!(ts_ms);
    *state.user_trades_result.lock().await = trades_result(&[recent_btc, recent_eth]);
    *state.positions_result.lock().await = Some(json!([]));
    let mut client = connect_scoped_client(addr, None).await;

    let mass_status = client
        .generate_mass_status(Some(60))
        .await
        .expect("bounded historical miss keeps the cached fill")
        .expect("mass status");
    client.disconnect().await.unwrap();

    let btc = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    let reports = mass_status.position_reports();
    let report = &reports[&btc][0];
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[&btc].len(), 1);
    assert_eq!(report.account_id, client.account_id());
    assert_eq!(report.instrument_id, btc);
    assert_eq!(report.position_side, PositionSide::Flat);
    assert_eq!(report.quantity, Quantity::from("0"));
    assert!(!mass_status.reports_complete());
    assert_eq!(
        mass_status.lookback_start(),
        Some(mass_status.ts_init - DurationNanos::from_mins(60)),
    );
}

#[rstest]
#[tokio::test]
async fn test_bounded_mass_status_fails_when_positions_result_is_null() {
    let (addr, state) = start_test_server().await.unwrap();
    let mut client = connect_scoped_client(addr, Some(btc_scope())).await;
    *state.positions_result.lock().await = Some(Value::Null);

    let error = client.generate_mass_status(Some(15)).await.unwrap_err();
    client.disconnect().await.unwrap();

    assert_eq!(
        error.to_string(),
        "JSON error: Response contains neither result nor error"
    );
}

#[rstest]
#[case::future_empty(DeribitProductType::Future, false)]
#[case::future_retained(DeribitProductType::Future, true)]
#[case::spot_empty(DeribitProductType::Spot, false)]
#[case::spot_retained(DeribitProductType::Spot, true)]
#[tokio::test]
async fn test_complete_window_reconciles_close_without_opening_fill(
    #[case] product: DeribitProductType,
    #[case] retained: bool,
) {
    let (addr, state) = start_test_server().await.unwrap();

    let (symbol, instrument_json, qty, fee_currency) = if product == DeribitProductType::Spot {
        (
            "BTC_USDC",
            "http_get_instrument_routed_spot.json",
            "0.0002",
            "USDC",
        )
    } else {
        ("BTC-PERPETUAL", "http_get_instrument.json", "10", "BTC")
    };

    let instrument_id = InstrumentId::from(format!("{symbol}.DERIBIT").as_str());
    let account_id = AccountId::from("DERIBIT-001");
    let trader_id = TraderId::from("TESTER-001");
    let closing_id = ClientOrderId::from("O-VALID");
    let trade_id = TradeId::from("BTC-VALID");
    let venue_order_id = VenueOrderId::from("BTC-ORDER-VALID");
    let opening_trade_id = TradeId::from("BTC-OPENING");
    let position_id = PositionId::from("P-RETAINED");
    let now = now_millis();
    let opening_ts = UnixNanos::from_millis(now - 1_200_000);
    let commission = Money::from(format!("0.0001 {fee_currency}").as_str());

    *state.positions_result.lock().await = Some(json!([]));
    let mut trade = valid_btc_trade();
    trade["instrument_name"] = json!(symbol);
    trade["timestamp"] = json!(now);
    trade["direction"] = json!("sell");
    trade["amount"] = json!(qty);
    trade["fee_currency"] = json!(fee_currency);
    trade["reduce_only"] = json!(product != DeribitProductType::Spot);
    *state.user_trades_result.lock().await = trades_result(&[trade]);
    let mut closed = reconciliation_order(venue_order_id.as_str(), symbol, "filled", now);
    closed["direction"] = json!("sell");
    closed["label"] = json!(closing_id.as_str());
    closed["amount"] = json!(qty);
    closed["filled_amount"] = json!(qty);
    closed["reduce_only"] = json!(product != DeribitProductType::Spot);
    closed["average_price"] = json!("50000.0");
    state.order_lookup_responses.lock().await.insert(
        "private/get_order_history_by_currency".to_owned(),
        (StatusCode::OK, json!({"result": [closed]})),
    );

    let qty = Quantity::from(qty);
    let mut exec_config = create_test_exec_config(addr);
    exec_config.product_types = vec![product];

    let mut node = LiveNodeBuilder::new(trader_id, Environment::Live)
        .unwrap()
        .with_delay_post_stop_secs(0)
        .with_exec_engine_config(LiveExecutionEngineConfig {
            reconciliation: true,
            reconciliation_lookback_mins: Some(15),
            ..Default::default()
        })
        .add_exec_client(
            None,
            Box::new(DeribitExecutionClientFactory::new()),
            Box::new(exec_config),
        )
        .unwrap()
        .build()
        .unwrap();

    let cache = node.kernel().cache.clone();
    let definition = load_json(instrument_json);
    let definition = definition.get("result").unwrap_or(&definition).to_string();
    let instrument = parse_deribit_instrument_any(
        &serde_json::from_str(&definition).unwrap(),
        opening_ts,
        opening_ts,
    )
    .unwrap()
    .unwrap();
    cache
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();
    add_test_account_to_cache(&cache, account_id);

    if retained {
        let opening = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(trader_id)
            .strategy_id(test_strategy_id())
            .instrument_id(instrument_id)
            .side(OrderSide::Buy)
            .quantity(qty)
            .price(Price::from("49900.0"))
            .build();
        let opening_fill = TestOrderEventStubs::filled(
            &opening,
            &instrument,
            Some(opening_trade_id),
            Some(position_id),
            Some(Price::from("49900.0")),
            Some(qty),
            Some(LiquiditySide::Taker),
            Some(Money::from_decimal(dec!(0.0002), commission.currency).unwrap()),
            Some(opening_ts),
            Some(account_id),
        );
        let position = Position::new(&instrument, opening_fill.into());
        let closing = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(trader_id)
            .strategy_id(test_strategy_id())
            .instrument_id(instrument_id)
            .client_order_id(closing_id)
            .side(OrderSide::Sell)
            .quantity(qty)
            .price(Price::from("50000.0"))
            .build();
        let submitted = TestOrderEventStubs::submitted(&closing, account_id);
        let accepted = TestOrderEventStubs::accepted(&closing, account_id, venue_order_id);
        let mut cache = cache.borrow_mut();
        cache
            .add_position_without_order(&position, OmsType::Netting)
            .unwrap();
        cache
            .add_order(closing, Some(position_id), Some(*DERIBIT_CLIENT_ID), false)
            .unwrap();
        cache.update_order(&submitted).unwrap();
        cache.update_order(&accepted).unwrap();
    }

    node.start().await.unwrap();
    node.stop().await.unwrap();

    let cache = cache.borrow();
    let closing = cache.order(&closing_id).unwrap();
    assert_eq!(closing.status(), OrderStatus::Filled);
    assert_eq!(closing.filled_qty(), qty);
    assert_eq!(closing.trade_ids(), vec![&trade_id]);
    let positions = cache.positions_refs(None, Some(&instrument_id), None, Some(&account_id), None);
    assert_eq!(positions.len(), usize::from(retained));

    if retained {
        let position = &positions[0];
        assert_eq!(position.id, position_id);
        assert_eq!(position.side, PositionSide::Flat);
        assert_eq!(position.quantity, Quantity::from("0"));
        assert_eq!(position.trade_ids(), vec![opening_trade_id, trade_id]);
        assert_eq!(position.events[1].last_px, Price::from("50000.0"));
        assert_eq!(position.events[1].last_qty, qty);
        assert_eq!(position.events[1].commission, Some(commission));
        assert_eq!(position.events[1].ts_event, UnixNanos::from_millis(now));
    }
}

#[rstest]
#[tokio::test]
async fn test_incomplete_window_does_not_flatten_spot() {
    let (addr, state) = start_test_server().await.unwrap();
    let ts_ms = now_millis();
    let mut spot = valid_btc_trade();
    spot["instrument_name"] = json!("BTC_USDC");
    spot["trade_id"] = json!("SPOT-1");
    spot["order_id"] = json!("SPOT-ORDER");
    spot["timestamp"] = json!(ts_ms);
    let mut recent_eth = uncached_eth_trade();
    recent_eth["timestamp"] = json!(ts_ms);
    *state.user_trades_result.lock().await = trades_result(&[spot, recent_eth]);
    *state.positions_result.lock().await = Some(json!([]));
    let mut config = create_test_exec_config(addr);
    config.product_types = vec![DeribitProductType::Future, DeribitProductType::Spot];
    let (mut client, _rx, cache) = create_test_execution_client_with_config(config);
    add_test_account_to_cache(&cache, AccountId::from("DERIBIT-001"));
    client.connect().await.expect("connect");

    let mass_status = client
        .generate_mass_status(Some(60))
        .await
        .expect("spot fill stays in the incomplete window")
        .expect("mass status");
    client.disconnect().await.unwrap();

    let spot_id = InstrumentId::from("BTC_USDC.DERIBIT");
    let spot_fills = mass_status
        .fill_reports()
        .values()
        .flatten()
        .filter(|fill| fill.instrument_id == spot_id)
        .count();
    assert_eq!(spot_fills, 1);
    assert!(mass_status.position_reports().get(&spot_id).is_none());
    assert!(!mass_status.reports_complete());
}

#[rstest]
#[tokio::test]
async fn test_historical_miss_outside_window_and_commission_stay_distinct() {
    let (addr, state) = start_test_server().await.unwrap();
    *state.user_trades_result.lock().await =
        trades_result(&[uncached_eth_trade(), bad_btc_trade(UNREPRESENTABLE_FEE)]);
    let mut client = connect_scoped_client(addr, None).await;

    let commission_error = client
        .generate_fill_reports(fill_command(None, None))
        .await
        .expect_err("commission failure still fails the request");
    let unbounded = client
        .generate_mass_status(None)
        .await
        .expect_err("commission failure is not incomplete history");
    client.disconnect().await.unwrap();

    assert_commission_failure(&commission_error);
    assert_commission_failure(&unbounded);

    *state.user_trades_result.lock().await = trades_result(&[uncached_eth_trade()]);
    let mut client = connect_scoped_client(addr, None).await;
    let mass_status = client
        .generate_mass_status(Some(15))
        .await
        .expect("old historical miss is outside the bounded window")
        .expect("mass status");
    let unbounded = client
        .generate_mass_status(None)
        .await
        .expect("unbounded historical miss stays a warning")
        .expect("mass status");
    client.disconnect().await.unwrap();

    assert!(mass_status.reports_complete());
    assert_eq!(
        mass_status.lookback_start(),
        Some(mass_status.ts_init - DurationNanos::from_mins(15)),
    );
    assert!(unbounded.reports_complete());
    assert_eq!(unbounded.lookback_start(), None);
}

#[rstest]
#[tokio::test]
async fn test_expired_order_miss_is_historical() {
    let (addr, state) = start_test_server().await.unwrap();
    let client = cached_http_client(addr).await;
    state.order_lookup_responses.lock().await.insert(
        "private/get_order_history_by_currency".to_string(),
        (
            StatusCode::OK,
            json!({"result": [reconciliation_order(
                "ETH-EXPIRED",
                "ETH-PERPETUAL",
                "expired",
                now_millis(),
            )]}),
        ),
    );

    let error = client
        .request_order_status_reports(AccountId::from("DERIBIT-001"), None, None, None, false)
        .await
        .expect_err("expired miss is historical");

    let message = error.to_string();
    assert!(
        message.contains("unresolved historical instruments: ETH-PERPETUAL.DERIBIT"),
        "error was: {message}"
    );
    assert!(!message.contains("Open order"));
}

#[rstest]
#[tokio::test]
async fn test_connect_loads_required_instruments_before_reports() {
    let (addr, state) = start_test_server().await.unwrap();
    let mut client = connect_scoped_client(
        addr,
        Some(vec![InstrumentId::from("ETH-PERPETUAL.DERIBIT")]),
    )
    .await;
    let loaded = state.instrument_requests.load(Ordering::Relaxed);

    let _ = client
        .generate_position_status_reports(&position_reports_command(None))
        .await;
    client.disconnect().await.unwrap();

    assert_eq!(loaded, 1);
    assert_eq!(state.instrument_requests.load(Ordering::Relaxed), loaded);
}

#[rstest]
#[case::unrestricted(false)]
#[case::scoped(true)]
#[tokio::test]
async fn test_connect_loads_and_publishes_account_instruments(#[case] scoped: bool) {
    let (addr, state) = start_test_server().await.unwrap();
    let ts_ms = now_millis();
    let eth_order = reconciliation_order("ETH-OPEN", "ETH-PERPETUAL", "open", ts_ms);
    let spot_order = reconciliation_order("SPOT-OPEN", "BTC_USDC", "open", ts_ms);
    set_open_orders(
        &state,
        &[
            eth_order.clone(),
            spot_order.clone(),
            reconciliation_order("OLD", "ETH-27DEC24", "filled", ts_ms),
        ],
    )
    .await;
    *state.positions_result.lock().await = Some(json!([
        reconciliation_position("ETH-PERPETUAL", 20),
        reconciliation_position("SOL-PERPETUAL", 30),
        reconciliation_position("XRP-PERPETUAL", 0),
    ]));
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    replace_data_event_sender(sender);
    let mut client = connect_scoped_client(addr, scoped.then(btc_scope)).await;

    let mut published = Vec::new();
    while let Ok(DataEvent::Data(Data::Instrument(instrument))) = receiver.try_recv() {
        published.push(instrument.id());
    }

    published.sort_unstable();
    set_open_orders(&state, &[eth_order, spot_order]).await;

    let orders = client
        .generate_order_status_reports(&order_reports_command(true))
        .await
        .unwrap();
    let positions = client
        .generate_position_status_reports(&position_reports_command(None))
        .await
        .unwrap();
    client.disconnect().await.unwrap();

    let eth = InstrumentId::from("ETH-PERPETUAL.DERIBIT");
    let sol = InstrumentId::from("SOL-PERPETUAL.DERIBIT");
    let spot = InstrumentId::from("BTC_USDC.DERIBIT");

    if scoped {
        assert!(published.is_empty());
        assert!(orders.is_empty());
        assert!(positions.is_empty());
        assert_eq!(state.instrument_requests.load(Ordering::SeqCst), 0);
    } else {
        assert_eq!(published, [spot, eth, sol]);
        assert_eq!(state.instrument_requests.load(Ordering::SeqCst), 3);
        let open = orders
            .into_iter()
            .map(|report| (report.instrument_id, report.venue_order_id))
            .collect::<Vec<_>>();
        assert_eq!(
            open,
            [
                (eth, VenueOrderId::from("ETH-OPEN")),
                (spot, VenueOrderId::from("SPOT-OPEN"))
            ]
        );
        let holdings = positions
            .into_iter()
            .map(|report| (report.instrument_id, report.quantity))
            .collect::<Vec<_>>();
        assert_eq!(
            holdings,
            [(eth, Quantity::from("20")), (sol, Quantity::from("30"))]
        );
    }
}

#[tokio::test]
async fn test_connect_loads_open_order_instrument_while_positions_are_pending() {
    let (addr, state) = start_test_server().await.unwrap();
    let (release, gate) = tokio::sync::oneshot::channel();
    *state.positions_response_gate.lock().await = Some(gate);
    set_open_orders(
        &state,
        &[reconciliation_order(
            "SPOT-OPEN",
            "BTC_USDC",
            "open",
            now_millis(),
        )],
    )
    .await;
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    replace_data_event_sender(sender);
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, client.account_id());

    {
        let mut connect = std::pin::pin!(client.connect());
        let event = tokio::select! {
            biased;
            result = connect.as_mut() => panic!("connect returned while positions were pending: {result:?}"),
            event = tokio::time::timeout(Duration::from_secs(4), receiver.recv()) => event.unwrap().unwrap(),
        };

        let DataEvent::Data(Data::Instrument(definition)) = event else {
            panic!("expected account instrument, received {event:?}");
        };

        assert_eq!(definition.id(), InstrumentId::from("BTC_USDC.DERIBIT"));
        release.send(()).unwrap();
        connect.await.unwrap();
    }

    assert_eq!(state.instrument_requests.load(Ordering::SeqCst), 1);
    client.disconnect().await.unwrap();
}

#[tokio::test]
async fn test_connect_publishes_cached_account_instrument_while_lookups_are_pending() {
    let (addr, state) = start_test_server().await.unwrap();
    let (release_orders, orders_gate) = tokio::sync::oneshot::channel();
    *state.open_orders_response_gate.lock().await = Some(orders_gate);
    let permits = Arc::new(tokio::sync::Semaphore::new(0));
    *state.instrument_response_permits.lock().await = Some(Arc::clone(&permits));

    let positions = [
        "ETH-PERPETUAL",
        "SOL-PERPETUAL",
        "XRP-PERPETUAL",
        "DOGE-PERPETUAL",
    ]
    .map(|name| reconciliation_position(name, 20));
    *state.positions_result.lock().await = Some(json!(positions));
    set_open_orders(
        &state,
        &[reconciliation_order(
            "BTC-OPEN",
            "BTC-PERPETUAL",
            "open",
            now_millis(),
        )],
    )
    .await;

    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    replace_data_event_sender(sender);
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, client.account_id());

    {
        let mut connect = std::pin::pin!(client.connect());
        tokio::select! {
            biased;
            result = connect.as_mut() => panic!("connect returned during stalled metadata requests: {result:?}"),
            () = wait_until_async(
                || async { state.instrument_requests.load(Ordering::Relaxed) == positions.len() },
                Duration::from_secs(2),
            ) => {},
        }
        release_orders.send(()).unwrap();
        let event = tokio::select! {
            biased;
            result = connect.as_mut() => panic!("connect returned before publishing the cached definition: {result:?}"),
            event = tokio::time::timeout(Duration::from_secs(2), receiver.recv()) => event.unwrap().unwrap(),
        };

        let DataEvent::Data(Data::Instrument(instrument)) = event else {
            panic!("expected cached account instrument, received {event:?}");
        };

        assert_eq!(instrument.id(), InstrumentId::from("BTC-PERPETUAL.DERIBIT"));
        assert_eq!(
            state.instrument_requests.load(Ordering::Relaxed),
            positions.len()
        );
        permits.add_permits(positions.len());
        connect.await.unwrap();
    }

    client.disconnect().await.unwrap();
}

#[tokio::test]
async fn test_connect_reuses_engine_definition_for_account_instrument() {
    let (addr, state) = start_test_server().await.unwrap();
    let mut order = reconciliation_order("SPOT-OPEN", "BTC_USDC", "open", now_millis());
    order["price"] = json!("50000.123");
    set_open_orders(&state, &[order]).await;
    *state.positions_result.lock().await = Some(json!([]));
    *state.instrument_response_permits.lock().await =
        Some(Arc::new(tokio::sync::Semaphore::new(0)));

    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, client.account_id());
    let definition =
        serde_json::from_str(&load_json("http_get_instrument_routed_spot.json").to_string())
            .unwrap();
    let instrument =
        parse_deribit_instrument_any(&definition, UnixNanos::default(), UnixNanos::default())
            .unwrap()
            .unwrap();
    cache.borrow_mut().add_instrument(instrument).unwrap();

    tokio::time::timeout(Duration::from_secs(3), client.connect())
        .await
        .expect("startup should use the definition already in the engine")
        .unwrap();
    let orders = client
        .generate_order_status_reports(&order_reports_command(true))
        .await
        .unwrap();
    send_trade_notification(&state, &[spot_trade()]).await;

    let event = recv_until(&mut rx, |event| {
        matches!(event, ExecutionEvent::Report(ExecutionReport::Fill(_)))
    })
    .await;

    let ExecutionEvent::Report(ExecutionReport::Fill(fill)) = event else {
        unreachable!();
    };

    assert_eq!(state.instrument_requests.load(Ordering::SeqCst), 0);
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].price, Some(Price::from("50000.12")));
    assert_eq!(fill.trade_id, TradeId::from("SPOT-VALID"));
    assert_eq!(fill.last_px, Price::from("50000.12"));
    client.disconnect().await.unwrap();
}

#[tokio::test]
async fn test_account_lookup_preserves_newer_definition_during_reset() {
    let (addr, state) = start_test_server().await.unwrap();
    *state.positions_result.lock().await = Some(json!([]));
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, client.account_id());
    client.connect().await.unwrap();

    let permits = Arc::new(tokio::sync::Semaphore::new(0));
    *state.instrument_response_permits.lock().await = Some(Arc::clone(&permits));
    let symbol = "ETH-PERPETUAL";
    let mut order = reconciliation_order("ETH-OPEN", symbol, "open", now_millis());
    order["price"] = json!("50000.123");
    set_open_orders(&state, &[order]).await;
    client.reset().unwrap();

    {
        let mut connect = std::pin::pin!(client.connect());
        tokio::select! {
            biased;
            result = connect.as_mut() => panic!("connect returned before starting the metadata lookup: {result:?}"),
            () = wait_until_async(
                || async { state.instrument_requests.load(Ordering::SeqCst) == 1 },
                Duration::from_secs(3),
            ) => {},
        }

        let mut definition = load_json("http_get_instrument.json")["result"].clone();
        definition["instrument_name"] = json!(symbol);
        definition["tick_size"] = json!(0.001);
        let definition = serde_json::from_str(&definition.to_string()).unwrap();
        let ts = get_atomic_clock_realtime().get_time_ns();
        let instrument = parse_deribit_instrument_any(&definition, ts, ts)
            .unwrap()
            .unwrap();
        publish_instrument(get_instrument_topic(instrument.id()), &instrument);
        permits.add_permits(1);
        connect.await.unwrap();
    }

    let orders = client
        .generate_order_status_reports(&order_reports_command(true))
        .await
        .unwrap();
    let mut trade = valid_btc_trade();
    trade["instrument_name"] = json!(symbol);
    trade["price"] = json!("50000.123");
    send_trade_notification(&state, &[trade]).await;

    let event = recv_until(&mut rx, |event| {
        matches!(event, ExecutionEvent::Report(ExecutionReport::Fill(_)))
    })
    .await;

    let ExecutionEvent::Report(ExecutionReport::Fill(fill)) = event else {
        unreachable!();
    };

    assert_eq!(state.instrument_requests.load(Ordering::SeqCst), 1);
    assert_eq!(state.ws_upgrade_attempts.load(Ordering::SeqCst), 1);
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].price, Some(Price::from("50000.123")));
    assert_eq!(
        fill.instrument_id,
        InstrumentId::from("ETH-PERPETUAL.DERIBIT")
    );
    assert_eq!(fill.last_px, Price::from("50000.123"));
    client.disconnect().await.unwrap();
}

#[tokio::test]
async fn test_exec_reset_republishes_prefetched_instrument_without_reconnecting_socket() {
    let (addr, state) = start_test_server().await.unwrap();
    *state.positions_result.lock().await = Some(json!([]));
    set_open_orders(
        &state,
        &[reconciliation_order(
            "SPOT-OPEN",
            "BTC_USDC",
            "open",
            now_millis(),
        )],
    )
    .await;
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    replace_data_event_sender(sender);
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, client.account_id());
    client.connect().await.unwrap();

    let DataEvent::Data(Data::Instrument(initial)) = receiver.try_recv().unwrap() else {
        panic!("expected prefetched spot instrument");
    };

    cache.borrow_mut().add_instrument(*initial.clone()).unwrap();
    client.reset().unwrap();
    cache.borrow_mut().reset();
    add_test_account_to_cache(&cache, client.account_id());
    let (release, gate) = tokio::sync::oneshot::channel();
    *state.open_orders_response_gate.lock().await = Some(gate);

    let republished = {
        let mut connect = std::pin::pin!(client.connect());
        let event = tokio::select! {
            biased;
            result = connect.as_mut() => panic!("connect returned while open orders were pending: {result:?}"),
            event = tokio::time::timeout(Duration::from_secs(4), receiver.recv()) => event.unwrap().unwrap(),
        };

        let DataEvent::Data(Data::Instrument(definition)) = event else {
            panic!("expected spot instrument after reset");
        };

        release.send(()).unwrap();
        connect.await.unwrap();
        definition
    };

    assert_eq!(republished.id(), InstrumentId::from("BTC_USDC.DERIBIT"));
    assert!(republished.same_definition(&initial));
    assert_eq!(state.instrument_requests.load(Ordering::SeqCst), 1);
    assert_eq!(state.ws_upgrade_attempts.load(Ordering::SeqCst), 1);
    client.disconnect().await.unwrap();
}

#[tokio::test]
async fn test_exec_repeated_connect_retries_timed_out_account_instrument() {
    let (addr, state) = start_test_server().await.unwrap();
    let mut order = reconciliation_order("SPOT-OPEN", "BTC_USDC", "open", now_millis());
    order["price"] = json!("50000.123");
    set_open_orders(&state, &[order]).await;
    *state.positions_result.lock().await = Some(json!([]));
    *state.instrument_response_permits.lock().await =
        Some(Arc::new(tokio::sync::Semaphore::new(0)));
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, client.account_id());

    {
        let mut connect = std::pin::pin!(client.connect());
        tokio::select! {
            biased;
            result = connect.as_mut() => panic!("startup returned before requesting the account definition: {result:?}"),
            () = wait_until_async(
                || async { state.instrument_requests.load(Ordering::SeqCst) == 1 },
                Duration::from_secs(3),
            ) => {},
        }

        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(5)).await;
        tokio::time::resume();
        connect.await.unwrap();
    }

    let cmd = order_reports_command(true);
    let missing = client
        .generate_order_status_reports(&cmd)
        .await
        .unwrap_err();
    assert!(missing.to_string().contains("BTC_USDC"));

    *state.instrument_response_permits.lock().await = None;
    client.connect().await.unwrap();
    let reports = client.generate_order_status_reports(&cmd).await.unwrap();

    assert_eq!(state.instrument_requests.load(Ordering::SeqCst), 2);
    assert_eq!(state.ws_upgrade_attempts.load(Ordering::SeqCst), 1);
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].price, Some(Price::from("50000.12")));
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::first_attempt(false)]
#[case::failed_account_snapshot(true)]
#[tokio::test]
async fn test_exec_stop_refreshes_prefetched_instrument(#[case] fail_account_snapshot: bool) {
    let (addr, state) = start_test_server().await.unwrap();
    *state.positions_result.lock().await = Some(json!([]));
    let mut order = reconciliation_order("SPOT-OPEN", "BTC_USDC", "open", now_millis());
    order["price"] = json!("50000.123");
    set_open_orders(&state, &[order]).await;
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    replace_data_event_sender(sender);
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, client.account_id());
    client.connect().await.unwrap();

    let DataEvent::Data(Data::Instrument(prefetched)) = receiver.try_recv().unwrap() else {
        panic!("expected prefetched spot instrument");
    };

    let InstrumentAny::CurrencyPair(mut definition) = *prefetched else {
        panic!("expected a currency pair");
    };

    definition.ts_init = UnixNanos::from(definition.ts_init.as_u64() + 1);
    definition.price_precision = 3;
    definition.price_increment = Price::from("0.001");
    let stale = InstrumentAny::CurrencyPair(definition);
    cache.borrow_mut().add_instrument(stale.clone()).unwrap();
    client.on_instrument(stale);
    let request = order_reports_command(true);
    let before = client
        .generate_order_status_reports(&request)
        .await
        .unwrap();

    client.stop().unwrap();

    if fail_account_snapshot {
        state.fail_account_snapshot.store(true, Ordering::SeqCst);
        let error = client.connect().await.unwrap_err();
        assert!(
            format!("{error:#}").contains("probe_account_snapshot_failed"),
            "unexpected error: {error:#}"
        );
    }

    client.connect().await.unwrap();
    let after = client
        .generate_order_status_reports(&request)
        .await
        .unwrap();

    assert_eq!(before[0].price, Some(Price::from("50000.123")));
    assert_eq!(after[0].price, Some(Price::from("50000.12")));
    assert_eq!(state.instrument_requests.load(Ordering::SeqCst), 2);
    assert_eq!(state.ws_upgrade_attempts.load(Ordering::SeqCst), 2);
    client.disconnect().await.unwrap();
}

#[tokio::test]
async fn test_prefetched_spot_instrument_accepts_definition_updates() {
    let (addr, state) = start_test_server().await.unwrap();
    *state.positions_result.lock().await = Some(json!([]));
    let mut order = reconciliation_order("SPOT-OPEN", "BTC_USDC", "open", now_millis());
    order["price"] = json!("50000.123");
    set_open_orders(&state, &[order]).await;
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    replace_data_event_sender(sender);
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, client.account_id());
    client.connect().await.unwrap();

    let DataEvent::Data(Data::Instrument(prefetched)) = receiver.try_recv().unwrap() else {
        panic!("expected prefetched spot instrument");
    };

    let InstrumentAny::CurrencyPair(mut definition) = *prefetched else {
        panic!("expected a currency pair");
    };

    definition.ts_init = UnixNanos::from(definition.ts_init.as_u64() + 1);
    definition.price_precision = 3;
    definition.price_increment = Price::from("0.001");
    client.on_instrument(definition.into());

    let orders = client
        .generate_order_status_reports(&order_reports_command(true))
        .await
        .unwrap();
    send_trade_notification(&state, &[spot_trade()]).await;

    let event = recv_until(&mut rx, |event| {
        matches!(event, ExecutionEvent::Report(ExecutionReport::Fill(_)))
    })
    .await;

    let ExecutionEvent::Report(ExecutionReport::Fill(fill)) = event else {
        unreachable!();
    };

    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].price, Some(Price::from("50000.123")));
    assert_eq!(fill.trade_id, TradeId::from("SPOT-VALID"));
    assert_eq!(fill.last_px, Price::from("50000.123"));
    client.disconnect().await.unwrap();
}

#[tokio::test]
async fn test_disconnected_reset_drops_stale_websocket_instrument() {
    let (addr, state) = start_test_server().await.unwrap();
    set_open_orders(
        &state,
        &[reconciliation_order(
            "SPOT-OPEN",
            "BTC_USDC",
            "open",
            now_millis(),
        )],
    )
    .await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, client.account_id());
    client.connect().await.unwrap();
    client.disconnect().await.unwrap();
    set_open_orders(&state, &[]).await;

    client.reset().unwrap();
    client.connect().await.unwrap();
    send_trade_notification(&state, &[spot_trade(), valid_btc_trade()]).await;

    let event = recv_until(&mut rx, |event| {
        matches!(event, ExecutionEvent::Report(ExecutionReport::Fill(_)))
    })
    .await;

    let ExecutionEvent::Report(ExecutionReport::Fill(fill)) = event else {
        unreachable!();
    };

    assert_eq!(state.instrument_requests.load(Ordering::SeqCst), 1);
    assert_valid_fill(&fill);
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::amount_out_of_range(None)]
#[case::blank_currency(Some(""))]
#[case::unknown_currency(Some("UNREGISTERED-FEE"))]
#[tokio::test]
async fn test_commission_failure_fails_direct_targeted_and_mass_status_then_recovers(
    #[case] fee_currency: Option<&str>,
) {
    let (addr, state) = start_test_server().await.unwrap();

    let mut invalid_trade = if let Some(code) = fee_currency {
        let mut trade = bad_btc_trade(CORRECTED_FEE);
        trade["fee_currency"] = json!(code);
        trade
    } else {
        bad_btc_trade(UNREPRESENTABLE_FEE)
    };

    *state.user_trades_result.lock().await =
        trades_result(&[valid_btc_trade(), invalid_trade.clone()]);
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("DERIBIT-001"));
    client.connect().await.expect("connect");
    wait_until_async(
        || async { state.authenticated.load(Ordering::Relaxed) },
        Duration::from_secs(10),
    )
    .await;

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    let bad_order = VenueOrderId::from("BTC-ORDER-BAD");
    let direct_error = client
        .generate_fill_reports(fill_command(Some(instrument_id), None))
        .await
        .expect_err("direct fill request must fail as a unit");
    let targeted_other = client
        .generate_fill_reports(fill_command(
            Some(instrument_id),
            Some(VenueOrderId::from("BTC-ORDER-VALID")),
        ))
        .await
        .expect("an unrelated commission failure must not fail a targeted request");
    let targeted_error = client
        .generate_fill_reports(fill_command(Some(instrument_id), Some(bad_order)))
        .await
        .expect_err("targeted fill request must not omit the failed fill");
    let mass_error = client
        .generate_mass_status(None)
        .await
        .expect_err("mass status must not omit the failed fill");

    assert_eq!(targeted_other.len(), 1);
    assert_valid_fill(&targeted_other[0]);

    for error in [direct_error, targeted_error, mass_error] {
        if let Some(code) = fee_currency {
            assert_eq!(
                error.to_string(),
                "failed to parse trade BTC-BAD for BTC-PERPETUAL",
            );
            assert_eq!(
                error.downcast_ref::<CurrencyLookupError>(),
                Some(&CurrencyLookupError::UnknownCode {
                    code: code.to_owned()
                }),
            );
        } else {
            assert_commission_failure(&error);
        }
    }

    while let Ok(event) = rx.try_recv() {
        let is_fill = matches!(
            &event,
            ExecutionEvent::Report(ExecutionReport::Fill(_))
                | ExecutionEvent::Order(OrderEventAny::Filled(_))
        );
        assert!(
            !is_fill,
            "commission failure must not emit a fallback fill, was {event:?}"
        );
    }

    *state.user_trades_result.lock().await =
        trades_result(&[valid_btc_trade(), bad_btc_trade(CORRECTED_FEE)]);
    let recovered = client
        .generate_fill_reports(fill_command(Some(instrument_id), None))
        .await
        .expect("corrected direct request");
    let targeted = client
        .generate_fill_reports(fill_command(Some(instrument_id), Some(bad_order)))
        .await
        .expect("corrected targeted request");
    let mass_status = client
        .generate_mass_status(None)
        .await
        .expect("corrected mass status")
        .expect("mass status present");

    assert_eq!(recovered.len(), 2);
    assert_valid_fill(
        recovered
            .iter()
            .find(|report| report.trade_id.as_str() == "BTC-VALID")
            .unwrap(),
    );
    assert_corrected_fill(
        recovered
            .iter()
            .find(|report| report.trade_id.as_str() == "BTC-BAD")
            .unwrap(),
    );
    assert_eq!(targeted.len(), 1);
    assert_corrected_fill(&targeted[0]);
    let fills = mass_status.fill_reports();
    assert_eq!(fills.len(), 2);
    assert_eq!(fills.get(&bad_order).expect("corrected mass fill").len(), 1);
    assert_corrected_fill(&fills[&bad_order][0]);
    let valid = &fills[&VenueOrderId::from("BTC-ORDER-VALID")];
    assert_eq!(valid.len(), 1);
    assert_valid_fill(&valid[0]);

    invalid_trade["instrument_name"] = json!("BTC-27DEC24");
    *state.user_trades_result.lock().await = trades_result(&[valid_btc_trade(), invalid_trade]);
    state
        .unfiltered_instrument_trades
        .store(true, Ordering::Relaxed);
    let filtered = client
        .generate_fill_reports(fill_command(Some(instrument_id), None))
        .await
        .expect("trades for a different instrument must be omitted");

    assert_eq!(filtered.len(), 1);
    assert_valid_fill(&filtered[0]);

    client.disconnect().await.expect("disconnect");
}
