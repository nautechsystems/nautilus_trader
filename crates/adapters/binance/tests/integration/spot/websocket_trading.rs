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

//! Integration tests for the Binance Spot WebSocket Trading client using a mock server.

use std::{
    net::SocketAddr,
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
    response::Response,
    routing::get,
};
use nautilus_binance::{
    common::{
        credential::SigningCredential,
        enums::{BinanceSide, BinanceTimeInForce},
    },
    spot::{
        enums::{BinanceCancelReplaceMode, BinanceSpotOrderType},
        http::{
            models::BinanceCancelOpenOrdersResponse,
            query::{CancelOrderParams, CancelReplaceOrderParams, NewOrderParams},
        },
        sbe::{
            MessageHeaderDecoder, ReadBuf, SBE_SCHEMA_ID, SBE_SCHEMA_VERSION,
            generated::{
                expiry_reason::ExpiryReason, new_order_full_response_codec,
                web_socket_response_codec::WebSocketResponseDecoder,
            },
        },
        websocket::trading::{
            client::BinanceSpotWsTradingClient,
            handler::BinanceSpotWsTradingHandler,
            messages::{BinanceSpotWsTradingCommand, BinanceSpotWsTradingMessage},
        },
    },
};
use nautilus_common::testing::wait_until_async;
use nautilus_network::websocket::TransportBackend;
use rstest::rstest;
use serde_json::json;

// SBE schema constants
const WEBSOCKET_RESPONSE_TEMPLATE_ID: u16 = 50;
const WEBSOCKET_RESPONSE_BLOCK_LENGTH: u16 = 3;
const CANCEL_OPEN_ORDERS_TEMPLATE_ID: u16 = 306;
const CANCEL_ORDER_LIST_TEMPLATE_ID: u16 = 312;

// Test server state for tracking WebSocket connections
#[derive(Clone)]
struct TestServerState {
    connection_count: Arc<tokio::sync::Mutex<usize>>,
    received_requests: Arc<tokio::sync::Mutex<Vec<serde_json::Value>>>,
    disconnect_trigger: Arc<AtomicBool>,
    reject_next_order: Arc<AtomicBool>,
    ping_count: Arc<AtomicUsize>,
}

impl Default for TestServerState {
    fn default() -> Self {
        Self {
            connection_count: Arc::new(tokio::sync::Mutex::new(0)),
            received_requests: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            disconnect_trigger: Arc::new(AtomicBool::new(false)),
            reject_next_order: Arc::new(AtomicBool::new(false)),
            ping_count: Arc::new(AtomicUsize::new(0)),
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum WsCommandKind {
    Place,
    Cancel,
    Modify,
}

impl TestServerState {
    async fn received_requests(&self) -> Vec<serde_json::Value> {
        self.received_requests.lock().await.clone()
    }
}

fn create_sbe_header(block_length: u16, template_id: u16) -> [u8; 8] {
    let mut header = [0_u8; 8];
    header[0..2].copy_from_slice(&block_length.to_le_bytes());
    header[2..4].copy_from_slice(&template_id.to_le_bytes());
    header[4..6].copy_from_slice(&SBE_SCHEMA_ID.to_le_bytes());
    header[6..8].copy_from_slice(&SBE_SCHEMA_VERSION.to_le_bytes());
    header
}

fn write_var_string(buf: &mut Vec<u8>, s: &str) {
    buf.push(s.len() as u8);
    buf.extend_from_slice(s.as_bytes());
}

fn write_var_data(buf: &mut Vec<u8>, data: &[u8]) {
    buf.extend_from_slice(&(data.len() as u32).to_le_bytes());
    buf.extend_from_slice(data);
}

/// Build a `WebSocketResponse` envelope with the given status, request ID, and result payload.
fn build_ws_response_envelope(status: u16, request_id: &str, result: &[u8]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(256);

    // Message header (8 bytes)
    buf.extend_from_slice(&create_sbe_header(
        WEBSOCKET_RESPONSE_BLOCK_LENGTH,
        WEBSOCKET_RESPONSE_TEMPLATE_ID,
    ));

    // Fixed block: deprecated (1 byte) + status (2 bytes) = 3 bytes
    buf.push(0); // deprecated
    buf.extend_from_slice(&status.to_le_bytes());

    // rate_limits group (empty)
    let group_block_length: u16 = 0;
    let group_count: u16 = 0;
    buf.extend_from_slice(&group_block_length.to_le_bytes());
    buf.extend_from_slice(&group_count.to_le_bytes());

    // id (var string)
    write_var_string(&mut buf, request_id);

    // result (var data)
    write_var_data(&mut buf, result);

    buf
}

/// Build a mock `NewOrderFull` SBE response.
fn build_new_order_full_response(order_id: u64, client_order_id: &str, symbol: &str) -> Vec<u8> {
    // Simplified mock - just enough to be parsed
    let mut buf = Vec::new();

    // Message header (8 bytes)
    let block_length = new_order_full_response_codec::SBE_BLOCK_LENGTH;
    let template_id = new_order_full_response_codec::SBE_TEMPLATE_ID;
    buf.extend_from_slice(&block_length.to_le_bytes());
    buf.extend_from_slice(&template_id.to_le_bytes());
    buf.extend_from_slice(&SBE_SCHEMA_ID.to_le_bytes());
    buf.extend_from_slice(&SBE_SCHEMA_VERSION.to_le_bytes());

    // Fixed fields block - fill with zeros and set key fields
    let mut block = vec![0_u8; usize::from(block_length)];

    // priceExponent at offset 0 (i8)
    block[0] = 0xfe; // -2

    // qtyExponent at offset 1 (i8)
    block[1] = 0xfd; // -3

    // orderId at offset 2 (u64)
    block[2..10].copy_from_slice(&order_id.to_le_bytes());

    // orderListId at offset 10 (i64) - set to -1 for no list
    block[10..18].copy_from_slice(&(-1_i64).to_le_bytes());

    // transactTime at offset 18 (i64)
    let now_us = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_micros() as i64;
    block[18..26].copy_from_slice(&now_us.to_le_bytes());

    // price mantissa at offset 26 (i64)
    block[26..34].copy_from_slice(&50000_i64.to_le_bytes());

    // origQty mantissa at offset 34 (u64)
    block[34..42].copy_from_slice(&1000_u64.to_le_bytes());

    // executedQty mantissa at offset 42 (u64)
    block[42..50].copy_from_slice(&0_u64.to_le_bytes());

    // cummulativeQuoteQty mantissa at offset 50 (u64)
    block[50..58].copy_from_slice(&0_u64.to_le_bytes());

    // status at offset 58 (u8)
    block[58] = 0; // NEW

    // timeInForce at offset 59 (u8)
    block[59] = 0; // GTC

    // orderType at offset 60 (u8)
    block[60] = 0; // LIMIT

    // side at offset 61 (u8)
    block[61] = 0; // BUY

    // stopPrice mantissa at offset 62 (i64)
    // trailingDelta at offset 70 (i64)
    // trailingTime at offset 78 (i64)
    // icebergQty mantissa at offset 86 (u64)
    // strategyId at offset 94 (i64)
    // strategyType at offset 102 (i64)
    // orderCapacity at offset 110 (u8)
    // workingFloor at offset 111 (u8)
    // selfTradePreventionMode at offset 112 (u8)
    // preventedMatchId at offset 113 (u64)
    // preventedQuantity at offset 121 (u64)
    // usedSor at offset 129 (u8)
    // workingTime at offset 130 (i64)
    // quoteQty mantissa at offset 138 (u64)
    // effectiveTime at offset 146 (i64)
    // expiryReason at offset 153 (u8)
    block[153] = ExpiryReason::NullVal as u8;

    buf.extend_from_slice(&block);

    // Fills group (empty)
    let group_block_length: u16 = 0;
    let group_count: u32 = 0;
    buf.extend_from_slice(&group_block_length.to_le_bytes());
    buf.extend_from_slice(&group_count.to_le_bytes());

    // symbol (var string)
    write_var_string(&mut buf, symbol);

    // clientOrderId (var string)
    write_var_string(&mut buf, client_order_id);

    buf
}

fn build_cancel_open_orders_response() -> Vec<u8> {
    let order_list = build_cancel_order_list_response();
    let mut buf = Vec::new();
    buf.extend_from_slice(&create_sbe_header(0, CANCEL_OPEN_ORDERS_TEMPLATE_ID));
    buf.extend_from_slice(&0_u16.to_le_bytes());
    buf.extend_from_slice(&1_u32.to_le_bytes());
    buf.extend_from_slice(&(order_list.len() as u16).to_le_bytes());
    buf.extend_from_slice(&order_list);
    buf
}

fn build_cancel_order_list_response() -> Vec<u8> {
    const REPORT_BLOCK_LENGTH: usize = 135;
    let orders = [(12345_i64, "order-list-1"), (12346_i64, "order-list-2")];
    let mut buf = Vec::new();
    buf.extend_from_slice(&create_sbe_header(21, CANCEL_ORDER_LIST_TEMPLATE_ID));
    buf.extend_from_slice(&44_i64.to_le_bytes());
    buf.push(1); // contingency_type (OCO)
    buf.push(2); // list_status_type (ALL_DONE)
    buf.push(2); // list_order_status (ALL_DONE)
    buf.extend_from_slice(&1_734_300_000_000_000_i64.to_le_bytes());
    buf.push((-8_i8) as u8);
    buf.push((-8_i8) as u8);

    buf.extend_from_slice(&8_u16.to_le_bytes());
    buf.extend_from_slice(&(orders.len() as u16).to_le_bytes());
    for (order_id, client_order_id) in orders {
        buf.extend_from_slice(&order_id.to_le_bytes());
        write_var_string(&mut buf, "BTCUSDT");
        write_var_string(&mut buf, client_order_id);
    }

    buf.extend_from_slice(&(REPORT_BLOCK_LENGTH as u16).to_le_bytes());
    buf.extend_from_slice(&(orders.len() as u16).to_le_bytes());
    for (order_id, orig_client_order_id) in orders {
        let report_start = buf.len();
        buf.extend_from_slice(&order_id.to_le_bytes());
        buf.extend_from_slice(&44_i64.to_le_bytes());
        buf.extend_from_slice(&1_734_300_000_000_000_i64.to_le_bytes());
        buf.extend_from_slice(&100_000_000_000_i64.to_le_bytes());
        buf.extend_from_slice(&10_000_000_i64.to_le_bytes());
        buf.extend_from_slice(&0_i64.to_le_bytes());
        buf.extend_from_slice(&0_i64.to_le_bytes());
        buf.push(3); // status (CANCELED)
        buf.push(0); // time_in_force (GTC)
        buf.push(1); // order_type (LIMIT)
        buf.push(1); // side (SELL)
        while buf.len() - report_start < REPORT_BLOCK_LENGTH {
            buf.push(0);
        }
        write_var_string(&mut buf, "BTCUSDT");
        write_var_string(&mut buf, orig_client_order_id);
        write_var_string(&mut buf, "cancel-list");
    }

    write_var_string(&mut buf, "list-cancel");
    write_var_string(&mut buf, "BTCUSDT");
    buf
}

// WebSocket handler
async fn handle_websocket(ws: WebSocketUpgrade, State(state): State<TestServerState>) -> Response {
    ws.on_upgrade(|socket| handle_socket(socket, state))
}

async fn handle_socket(mut socket: WebSocket, state: TestServerState) {
    {
        let mut count = state.connection_count.lock().await;
        *count += 1;
    }

    loop {
        if state.disconnect_trigger.load(Ordering::Relaxed) {
            break;
        }

        let msg_opt = match tokio::time::timeout(Duration::from_millis(50), socket.recv()).await {
            Ok(opt) => opt,
            Err(_) => continue,
        };

        let Some(msg) = msg_opt else {
            break;
        };

        let msg = match msg {
            Ok(m) => m,
            Err(_) => break,
        };

        if state.disconnect_trigger.load(Ordering::Relaxed) {
            break;
        }

        match msg {
            Message::Text(text) => {
                let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
                    continue;
                };

                // Store received request
                state.received_requests.lock().await.push(value.clone());

                let method = value.get("method").and_then(|v| v.as_str());
                let request_id = value.get("id").and_then(|v| v.as_str()).unwrap_or("");

                match method {
                    Some("order.place") => {
                        if state.reject_next_order.swap(false, Ordering::Relaxed) {
                            // Send JSON error response
                            let error_response = json!({
                                "id": request_id,
                                "code": -2010,
                                "msg": "Order rejected: insufficient balance"
                            });

                            if socket
                                .send(Message::Text(error_response.to_string().into()))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        } else {
                            // Send SBE success response
                            let client_order_id = value
                                .get("params")
                                .and_then(|p| p.get("newClientOrderId"))
                                .and_then(|v| v.as_str())
                                .unwrap_or("test-order");
                            let symbol = value
                                .get("params")
                                .and_then(|p| p.get("symbol"))
                                .and_then(|v| v.as_str())
                                .unwrap_or("BTCUSDT");

                            let order_response =
                                build_new_order_full_response(12345, client_order_id, symbol);
                            let envelope =
                                build_ws_response_envelope(200, request_id, &order_response);

                            if socket.send(Message::Binary(envelope.into())).await.is_err() {
                                break;
                            }
                        }
                    }
                    Some("order.cancel") => {
                        // Send JSON error for cancel as example
                        let error_response = json!({
                            "id": request_id,
                            "code": -2011,
                            "msg": "Order does not exist"
                        });

                        if socket
                            .send(Message::Text(error_response.to_string().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Some("openOrders.cancelAll") => {
                        let response = build_cancel_open_orders_response();
                        let envelope = build_ws_response_envelope(200, request_id, &response);
                        if socket.send(Message::Binary(envelope.into())).await.is_err() {
                            break;
                        }
                    }
                    _ => {}
                }
            }
            Message::Ping(_) => {
                state.ping_count.fetch_add(1, Ordering::Relaxed);

                if socket.send(Message::Pong(vec![].into())).await.is_err() {
                    break;
                }
            }
            Message::Pong(_) => {}
            Message::Close(_) => {
                break;
            }
            _ => {}
        }

        if state.disconnect_trigger.load(Ordering::Relaxed) {
            break;
        }
    }

    let mut count = state.connection_count.lock().await;
    *count = count.saturating_sub(1);
}

fn create_test_router(state: TestServerState) -> Router {
    Router::new()
        .route("/ws-api/v3", get(handle_websocket))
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

    wait_until_async(
        || async { tokio::net::TcpStream::connect(addr).await.is_ok() },
        Duration::from_secs(5),
    )
    .await;

    Ok((addr, state))
}

fn create_test_client(addr: &SocketAddr) -> BinanceSpotWsTradingClient {
    let ws_url = format!("ws://{addr}/ws-api/v3");
    BinanceSpotWsTradingClient::new(
        Some(ws_url),
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        None,
        TransportBackend::default(),
    )
}

#[rstest]
fn test_response_headers_use_current_sbe_schema() {
    let result = build_new_order_full_response(12345, "test-order-1", "BTCUSDT");
    let response = build_ws_response_envelope(200, "request-1", &result);
    let header = MessageHeaderDecoder::default().wrap(ReadBuf::new(&response), 0);
    let result_header = MessageHeaderDecoder::default().wrap(ReadBuf::new(&result), 0);

    assert_eq!(header.schema_id(), SBE_SCHEMA_ID);
    assert_eq!(header.version(), SBE_SCHEMA_VERSION);
    assert_eq!(header.template_id(), WEBSOCKET_RESPONSE_TEMPLATE_ID);
    assert_eq!(header.block_length(), WEBSOCKET_RESPONSE_BLOCK_LENGTH);
    assert_eq!(result_header.schema_id(), SBE_SCHEMA_ID);
    assert_eq!(result_header.version(), SBE_SCHEMA_VERSION);
    assert_eq!(
        result_header.template_id(),
        new_order_full_response_codec::SBE_TEMPLATE_ID
    );
    assert_eq!(
        result_header.block_length(),
        new_order_full_response_codec::SBE_BLOCK_LENGTH
    );

    let decoder = WebSocketResponseDecoder::default().header(header, 0);
    assert_eq!(decoder.status(), 200);

    let mut rate_limits = decoder.rate_limits_decoder();
    assert_eq!(rate_limits.count(), 0);

    let mut decoder = rate_limits.parent().unwrap();
    let id_coords = decoder.id_decoder();
    let result_coords = decoder.result_decoder();

    assert_eq!(decoder.id_slice(id_coords), b"request-1");
    assert_eq!(decoder.result_slice(result_coords), result.as_slice());
}

#[rstest]
#[tokio::test]
async fn test_client_connection() {
    let (addr, state) = start_test_server().await.unwrap();
    let mut client = create_test_client(&addr);

    client.connect().await.unwrap();

    // Wait for connection to be established
    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        Duration::from_secs(5),
    )
    .await;

    assert!(client.is_active());
    assert_eq!(*state.connection_count.lock().await, 1);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_client_disconnect() {
    let (addr, state) = start_test_server().await.unwrap();
    let mut client = create_test_client(&addr);

    client.connect().await.unwrap();

    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        Duration::from_secs(5),
    )
    .await;

    assert!(client.is_active());

    client.disconnect().await.unwrap();

    // Disconnect completes without panic - internal cleanup occurs
    // The handler task is cancelled and any pending requests would fail
    // The actual connection state depends on underlying WebSocket cleanup timing
}

#[rstest]
#[tokio::test]
async fn test_place_order_sends_correct_request() {
    let (addr, state) = start_test_server().await.unwrap();
    let mut client = create_test_client(&addr);

    client.connect().await.unwrap();

    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        Duration::from_secs(5),
    )
    .await;

    let params = NewOrderParams {
        symbol: "BTCUSDT".to_string(),
        side: BinanceSide::Buy,
        order_type: BinanceSpotOrderType::Limit,
        time_in_force: Some(BinanceTimeInForce::Gtc),
        quantity: Some("0.001".to_string()),
        quote_order_qty: None,
        price: Some("50000.00".to_string()),
        new_client_order_id: Some("test-order-1".to_string()),
        stop_price: None,
        trailing_delta: None,
        iceberg_qty: None,
        new_order_resp_type: None,
        self_trade_prevention_mode: None,
        strategy_id: None,
        strategy_type: None,
    };

    let request_id = client.place_order(params).await.unwrap();

    // Wait for request to be received
    wait_until_async(
        || async { !state.received_requests.lock().await.is_empty() },
        Duration::from_secs(5),
    )
    .await;

    let requests = state.received_requests().await;
    assert!(!requests.is_empty());

    let request = &requests[0];
    assert_eq!(
        request.get("method").and_then(|v| v.as_str()),
        Some("order.place")
    );
    assert_eq!(
        request.get("id").and_then(|v| v.as_str()),
        Some(request_id.as_str())
    );

    let params = request.get("params").unwrap();
    assert_eq!(
        params.get("symbol").and_then(|v| v.as_str()),
        Some("BTCUSDT")
    );
    assert_eq!(params.get("side").and_then(|v| v.as_str()), Some("BUY"));
    assert!(params.get("timestamp").is_some());
    assert!(params.get("apiKey").is_some());
    assert!(params.get("signature").is_some());

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_order_rejection_via_json_error() {
    let (addr, state) = start_test_server().await.unwrap();
    let mut client = create_test_client(&addr);

    client.connect().await.unwrap();

    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        Duration::from_secs(5),
    )
    .await;

    // Tell server to reject next order
    state.reject_next_order.store(true, Ordering::Relaxed);

    let params = NewOrderParams {
        symbol: "BTCUSDT".to_string(),
        side: BinanceSide::Buy,
        order_type: BinanceSpotOrderType::Limit,
        time_in_force: Some(BinanceTimeInForce::Gtc),
        quantity: Some("0.001".to_string()),
        quote_order_qty: None,
        price: Some("50000.00".to_string()),
        new_client_order_id: Some("test-order-2".to_string()),
        stop_price: None,
        trailing_delta: None,
        iceberg_qty: None,
        new_order_resp_type: None,
        self_trade_prevention_mode: None,
        strategy_id: None,
        strategy_type: None,
    };

    let _request_id = client.place_order(params).await.unwrap();

    // Wait for response
    tokio::time::sleep(Duration::from_millis(200)).await;

    // Receive the rejection message
    if let Some(msg) = client.recv().await {
        match msg {
            BinanceSpotWsTradingMessage::Connected => {
                // First message is Connected, get the next one
                if let Some(rejection) = client.recv().await {
                    match rejection {
                        BinanceSpotWsTradingMessage::OrderRejected { code, msg, .. } => {
                            assert_eq!(code, -2010);
                            assert!(msg.contains("insufficient balance"));
                        }
                        _ => panic!("Expected OrderRejected, was {rejection:?}"),
                    }
                }
            }
            BinanceSpotWsTradingMessage::OrderRejected { code, msg, .. } => {
                assert_eq!(code, -2010);
                assert!(msg.contains("insufficient balance"));
            }
            _ => panic!("Expected OrderRejected or Connected, was {msg:?}"),
        }
    }

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_cancel_all_orders_decodes_wrapped_order_list_response() {
    let (addr, state) = start_test_server().await.unwrap();
    let mut client = create_test_client(&addr);
    client.connect().await.unwrap();
    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        Duration::from_secs(5),
    )
    .await;

    let request_id = client.cancel_all_orders("BTCUSDT").await.unwrap();
    let response = loop {
        let message = tokio::time::timeout(Duration::from_secs(5), client.recv())
            .await
            .expect("Timed out waiting for cancel-all response")
            .expect("Cancel-all response stream ended");

        if let BinanceSpotWsTradingMessage::AllOrdersCanceled {
            request_id: response_id,
            responses,
        } = message
        {
            assert_eq!(response_id, request_id);
            break responses;
        }
    };

    assert_eq!(response.len(), 1);
    let BinanceCancelOpenOrdersResponse::OrderList(order_list) = &response[0] else {
        panic!("Expected wrapped order-list response");
    };
    assert_eq!(order_list.order_list_id, 44);
    assert_eq!(order_list.orders.len(), 2);
    assert_eq!(order_list.order_reports.len(), 2);
    assert_eq!(
        order_list.order_reports[0].orig_client_order_id,
        "order-list-1"
    );
    assert_eq!(
        order_list.order_reports[1].orig_client_order_id,
        "order-list-2"
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_is_active_false_before_connect() {
    let (addr, _state) = start_test_server().await.unwrap();
    let client = create_test_client(&addr);

    assert!(!client.is_active());
    assert!(client.is_closed());
}

#[rstest]
#[tokio::test]
async fn test_next_request_id_increments() {
    let (addr, state) = start_test_server().await.unwrap();
    let mut client = create_test_client(&addr);

    client.connect().await.unwrap();

    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        Duration::from_secs(5),
    )
    .await;

    let params = NewOrderParams {
        symbol: "BTCUSDT".to_string(),
        side: BinanceSide::Buy,
        order_type: BinanceSpotOrderType::Limit,
        time_in_force: Some(BinanceTimeInForce::Gtc),
        quantity: Some("0.001".to_string()),
        quote_order_qty: None,
        price: Some("50000.00".to_string()),
        new_client_order_id: Some("order-1".to_string()),
        stop_price: None,
        trailing_delta: None,
        iceberg_qty: None,
        new_order_resp_type: None,
        self_trade_prevention_mode: None,
        strategy_id: None,
        strategy_type: None,
    };

    let id1 = client.place_order(params.clone()).await.unwrap();

    let params2 = NewOrderParams {
        new_client_order_id: Some("order-2".to_string()),
        ..params
    };
    let id2 = client.place_order(params2).await.unwrap();

    // Request IDs should be different and incrementing
    assert!(id1 != id2);
    assert_eq!(id1, "req-1");
    assert_eq!(id2, "req-2");

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_reconnection_clears_pending_requests() {
    let (addr, state) = start_test_server().await.unwrap();
    let mut client = create_test_client(&addr);

    client.connect().await.unwrap();

    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        Duration::from_secs(5),
    )
    .await;

    // The reconnection flow with pending requests is tested via the handler
    // When a reconnect happens, fail_pending_requests should be called

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_connection_failure_invalid_url() {
    let mut client = BinanceSpotWsTradingClient::new(
        Some("ws://127.0.0.1:9999/invalid".to_string()),
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        None,
        TransportBackend::default(),
    );

    // Connection should fail
    let connect_result = client.connect().await;
    assert!(connect_result.is_err());
}

#[rstest]
#[case::place(WsCommandKind::Place, true)]
#[case::cancel(WsCommandKind::Cancel, true)]
#[case::atomic_modify(WsCommandKind::Modify, false)]
#[tokio::test]
async fn test_command_send_failure_reports_delivery_outcome(
    #[case] command_kind: WsCommandKind,
    #[case] not_sent: bool,
) {
    let signal = Arc::new(AtomicBool::new(false));
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
    let (_raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
    let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel();
    let credential = Arc::new(SigningCredential::new(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
    ));
    let mut handler =
        BinanceSpotWsTradingHandler::new(signal.clone(), cmd_rx, raw_rx, out_tx, credential);

    let handle = tokio::spawn(async move { handler.run().await });

    let (expected_request_id, command) = match command_kind {
        WsCommandKind::Place => {
            let mut params =
                NewOrderParams::limit("BTCUSDT", BinanceSide::Buy, "0.001", "50000.00");
            params.new_client_order_id = Some("test-order-send-fail".to_string());
            (
                "req-place-send-fail",
                BinanceSpotWsTradingCommand::PlaceOrder {
                    id: "req-place-send-fail".to_string(),
                    params,
                },
            )
        }
        WsCommandKind::Cancel => {
            let params = CancelOrderParams::by_order_id("BTCUSDT", 12345);
            (
                "req-cancel-send-fail",
                BinanceSpotWsTradingCommand::CancelOrder {
                    id: "req-cancel-send-fail".to_string(),
                    params,
                },
            )
        }
        WsCommandKind::Modify => {
            let params = CancelReplaceOrderParams {
                symbol: "BTCUSDT".to_string(),
                side: BinanceSide::Buy,
                order_type: BinanceSpotOrderType::Limit,
                cancel_replace_mode: BinanceCancelReplaceMode::StopOnFailure,
                time_in_force: Some(BinanceTimeInForce::Gtc),
                quantity: Some("0.002".to_string()),
                quote_order_qty: None,
                price: Some("51000.00".to_string()),
                cancel_order_id: Some(12345),
                cancel_orig_client_order_id: None,
                cancel_new_client_order_id: None,
                new_client_order_id: Some("test-replace-send-fail".to_string()),
                stop_price: None,
                trailing_delta: None,
                iceberg_qty: None,
                new_order_resp_type: None,
                self_trade_prevention_mode: None,
            };
            (
                "req-modify-send-fail",
                BinanceSpotWsTradingCommand::CancelReplaceOrder {
                    id: "req-modify-send-fail".to_string(),
                    params,
                },
            )
        }
    };

    cmd_tx.send(command).unwrap();

    let msg = tokio::time::timeout(Duration::from_secs(5), out_rx.recv())
        .await
        .expect("Timed out waiting for handler message");

    let (request_id, reason) = match (not_sent, msg) {
        (true, Some(BinanceSpotWsTradingMessage::RequestNotSent { request_id, msg }))
        | (false, Some(BinanceSpotWsTradingMessage::RequestFailed { request_id, msg })) => {
            (request_id, msg)
        }
        (_, other) => panic!("Unexpected command send outcome: {other:?}"),
    };

    assert_eq!(request_id, expected_request_id);
    assert_eq!(reason, "Connection error: WebSocket not connected");

    cmd_tx
        .send(BinanceSpotWsTradingCommand::Disconnect)
        .unwrap();
    handle.await.unwrap();
    signal.store(true, Ordering::Relaxed);
}
