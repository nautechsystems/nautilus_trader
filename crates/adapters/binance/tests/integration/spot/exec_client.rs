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

//! Integration tests for the Binance Spot execution client.

use std::{
    cell::RefCell,
    collections::HashMap,
    net::SocketAddr,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::{
    Router,
    body::Body,
    extract::{
        Query, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures_util::{SinkExt, stream};
#[cfg(feature = "python")]
use nautilus_binance::common::enums::BinanceProductType;
use nautilus_binance::{
    common::{
        consts::{
            BINANCE_CLIENT_ID, BINANCE_NAUTILUS_SPOT_BROKER_ID, BINANCE_STATUS_UNKNOWN_CODE,
            BINANCE_UNEXPECTED_RESPONSE_CODE, BINANCE_VENUE,
        },
        encoder::encode_broker_id,
        enums::BinanceEnvironment,
    },
    config::{BinanceExecutionClientConfig, BinanceInstrumentProviderConfig},
    spot::{
        execution::BinanceSpotExecutionClient,
        http::client::BinanceRawSpotHttpClient,
        sbe::spot::{SBE_SCHEMA_ID, SBE_SCHEMA_VERSION},
    },
};
use nautilus_common::{
    cache::Cache,
    clients::ExecutionClient,
    clock::VirtualClock,
    live::runner::{replace_system_event_sender, set_exec_event_sender},
    messages::{
        ExecutionEvent, ExecutionReport, SystemEvent,
        execution::{
            BatchCancelOrders, CancelAllOrders, CancelOrder, GenerateFillReports,
            GenerateOrderStatusReportBuilder, GenerateOrderStatusReports, ModifyOrder,
            QueryAccount, QueryOrder, SubmitOrder, SubmitOrderList,
        },
        system::SocketState,
    },
    testing::wait_until_async,
};
use nautilus_core::{DurationNanos, UnixNanos};
use nautilus_live::{
    ExecutionClientCore, SocketReconnectRegistry, SocketReconnectRequestOutcome,
    manager::{ExecutionManager, ExecutionManagerConfig},
};
use nautilus_model::{
    accounts::{Account, AccountAny, CashAccount},
    enums::{
        AccountType, ContingencyType, LiquiditySide, OmsType, OrderSide, OrderStatus, OrderType,
        TimeInForce, TriggerType,
    },
    events::{
        AccountState, OrderAccepted, OrderCanceled, OrderEventAny, OrderFilled, OrderUpdated,
        order::spec::{
            OrderFilledSpec, OrderPendingCancelSpec, OrderPendingUpdateSpec, OrderUpdatedSpec,
        },
    },
    identifiers::{
        AccountId, ClientOrderId, InstrumentId, OrderListId, PositionId, StrategyId, TradeId,
        TraderId, VenueOrderId,
    },
    instruments::{
        Instrument,
        any::InstrumentAny,
        stubs::{crypto_perpetual_ethusdt, currency_pair_btcusdt},
    },
    orders::{
        LimitOrder, Order, OrderAny, OrderList, OrderTestBuilder, StopLimitOrder,
        stubs::TestOrderEventStubs,
    },
    position::Position,
    types::{AccountBalance, Currency, Money, Price, Quantity},
};
use nautilus_network::http::HttpClient;
use rstest::rstest;
use serde_json::json;

use super::http::build_single_order_response;
use crate::run_report_task;

const SEED_CLIENT_ORDER_ID: &str = "completed-seed";
const ORDER_RATE_LIMIT_CODE: i64 = -1015;

// SBE template IDs and block lengths from Binance schema
const PING_TEMPLATE_ID: u16 = 101;
const EXCHANGE_INFO_TEMPLATE_ID: u16 = 103;
const NEW_ORDER_FULL_TEMPLATE_ID: u16 = 302;
const CANCEL_ORDER_TEMPLATE_ID: u16 = 305;
const CANCEL_OPEN_ORDERS_TEMPLATE_ID: u16 = 306;
const CANCEL_ORDER_LIST_TEMPLATE_ID: u16 = 312;
const ACCOUNT_TEMPLATE_ID: u16 = 400;
const ACCOUNT_TRADES_TEMPLATE_ID: u16 = 401;
const ORDERS_TEMPLATE_ID: u16 = 308;
const SYMBOL_BLOCK_LENGTH: u16 = 19;
const ACCOUNT_BLOCK_LENGTH: u16 = 64;
const BALANCE_BLOCK_LENGTH: u16 = 17;
const ACCOUNT_TRADE_BLOCK_LENGTH: u16 = 70;
const NEW_ORDER_FULL_BLOCK_LENGTH: u16 = 154;
const CANCEL_ORDER_BLOCK_LENGTH: u16 = 137;
const ORDERS_GROUP_BLOCK_LENGTH: u16 = 162;
const PRICE_FILTER_TEMPLATE_ID: u16 = 1;
const LOT_SIZE_FILTER_TEMPLATE_ID: u16 = 4;

/// WS trading setup timeout for the tests that exercise setup expiry.
///
/// Sized to expire quickly while leaving room for the request to reach the
/// loopback server and be recorded: the timer starts when the command is
/// queued on the handler channel, not when the frame hits the socket.
const TEST_WS_SETUP_TIMEOUT_MS: u64 = 250;

fn create_sbe_header(block_length: u16, template_id: u16) -> [u8; 8] {
    let mut header = [0_u8; 8];
    header[0..2].copy_from_slice(&block_length.to_le_bytes());
    header[2..4].copy_from_slice(&template_id.to_le_bytes());
    header[4..6].copy_from_slice(&SBE_SCHEMA_ID.to_le_bytes());
    header[6..8].copy_from_slice(&SBE_SCHEMA_VERSION.to_le_bytes());
    header
}

fn create_group_header(block_length: u16, count: u32) -> [u8; 6] {
    let mut header = [0_u8; 6];
    header[0..2].copy_from_slice(&block_length.to_le_bytes());
    header[2..6].copy_from_slice(&count.to_le_bytes());
    header
}

fn write_var_string(buf: &mut Vec<u8>, s: &str) {
    buf.push(s.len() as u8);
    buf.extend_from_slice(s.as_bytes());
}

fn write_var_bytes(buf: &mut Vec<u8>, data: &[u8]) {
    buf.push(data.len() as u8);
    buf.extend_from_slice(data);
}

fn build_ping_response() -> Vec<u8> {
    create_sbe_header(0, PING_TEMPLATE_ID).to_vec()
}

fn build_sbe_price_filter(exponent: i8, min_price: i64, max_price: i64, tick_size: i64) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.extend_from_slice(&25_u16.to_le_bytes());
    buf.extend_from_slice(&PRICE_FILTER_TEMPLATE_ID.to_le_bytes());
    buf.extend_from_slice(&SBE_SCHEMA_ID.to_le_bytes());
    buf.extend_from_slice(&SBE_SCHEMA_VERSION.to_le_bytes());
    buf.push(exponent as u8);
    buf.extend_from_slice(&min_price.to_le_bytes());
    buf.extend_from_slice(&max_price.to_le_bytes());
    buf.extend_from_slice(&tick_size.to_le_bytes());
    buf
}

fn build_sbe_lot_size_filter(exponent: i8, min_qty: i64, max_qty: i64, step_size: i64) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.extend_from_slice(&25_u16.to_le_bytes());
    buf.extend_from_slice(&LOT_SIZE_FILTER_TEMPLATE_ID.to_le_bytes());
    buf.extend_from_slice(&SBE_SCHEMA_ID.to_le_bytes());
    buf.extend_from_slice(&SBE_SCHEMA_VERSION.to_le_bytes());
    buf.push(exponent as u8);
    buf.extend_from_slice(&min_qty.to_le_bytes());
    buf.extend_from_slice(&max_qty.to_le_bytes());
    buf.extend_from_slice(&step_size.to_le_bytes());
    buf
}

fn build_exchange_info_response(symbols: &[(&str, &str, &str)]) -> Vec<u8> {
    let header = create_sbe_header(0, EXCHANGE_INFO_TEMPLATE_ID);
    let mut buf = Vec::new();
    buf.extend_from_slice(&header);

    // Empty rate_limits group
    buf.extend_from_slice(&create_group_header(11, 0));

    // Empty exchange_filters group
    buf.extend_from_slice(&create_group_header(0, 0));

    // Symbols group
    buf.extend_from_slice(&create_group_header(
        SYMBOL_BLOCK_LENGTH,
        symbols.len() as u32,
    ));

    for (symbol, base, quote) in symbols {
        buf.push(0); // status (Trading)
        buf.push(8); // base_asset_precision
        buf.push(8); // quote_asset_precision
        buf.push(8); // base_commission_precision
        buf.push(8); // quote_commission_precision
        buf.extend_from_slice(&0b0000_0111_u16.to_le_bytes()); // order_types
        buf.push(1); // iceberg_allowed
        buf.push(1); // oco_allowed
        buf.push(0); // oto_allowed
        buf.push(1); // quote_order_qty_market_allowed
        buf.push(1); // allow_trailing_stop
        buf.push(1); // cancel_replace_allowed
        buf.push(0); // amend_allowed
        buf.push(1); // is_spot_trading_allowed
        buf.push(0); // is_margin_trading_allowed
        buf.push(0); // default_self_trade_prevention_mode
        buf.push(0); // allowed_self_trade_prevention_modes
        buf.push(0); // peg_instructions_allowed

        // Filters nested group
        buf.extend_from_slice(&create_group_header(0, 2));
        let price_filter = build_sbe_price_filter(-2, 1, 10_000_000, 1);
        write_var_bytes(&mut buf, &price_filter);
        let lot_filter = build_sbe_lot_size_filter(-5, 1, 900_000_000, 1);
        write_var_bytes(&mut buf, &lot_filter);

        // Empty permission sets
        buf.extend_from_slice(&create_group_header(0, 0));

        write_var_string(&mut buf, symbol);
        write_var_string(&mut buf, base);
        write_var_string(&mut buf, quote);
    }

    buf
}

fn build_account_response(balances: &[(&str, i64, i64)]) -> Vec<u8> {
    let header = create_sbe_header(ACCOUNT_BLOCK_LENGTH, ACCOUNT_TEMPLATE_ID);
    let mut buf = Vec::new();
    buf.extend_from_slice(&header);

    buf.push((-8_i8) as u8); // commission_exponent
    buf.extend_from_slice(&100_i64.to_le_bytes()); // maker_commission
    buf.extend_from_slice(&100_i64.to_le_bytes()); // taker_commission
    buf.extend_from_slice(&100_i64.to_le_bytes()); // buyer_commission
    buf.extend_from_slice(&100_i64.to_le_bytes()); // seller_commission
    buf.push(1); // can_trade
    buf.push(1); // can_withdraw
    buf.push(1); // can_deposit
    buf.push(0); // brokered
    buf.push(0); // require_self_trade_prevention
    buf.push(0); // prevent_sor
    buf.extend_from_slice(&1_734_300_000_000_i64.to_le_bytes()); // update_time
    buf.push(1); // account_type (SPOT)

    while buf.len() < 8 + ACCOUNT_BLOCK_LENGTH as usize {
        buf.push(0);
    }

    buf.extend_from_slice(&create_group_header(
        BALANCE_BLOCK_LENGTH,
        balances.len() as u32,
    ));

    for (asset, free, locked) in balances {
        buf.push((-8_i8) as u8);
        buf.extend_from_slice(&free.to_le_bytes());
        buf.extend_from_slice(&locked.to_le_bytes());
        write_var_string(&mut buf, asset);
    }

    buf
}

fn build_new_order_response(
    order_id: i64,
    symbol: &str,
    client_order_id: &str,
    price: i64,
    qty: i64,
    executed_qty: i64,
    status: u8,
) -> Vec<u8> {
    let header = create_sbe_header(NEW_ORDER_FULL_BLOCK_LENGTH, NEW_ORDER_FULL_TEMPLATE_ID);
    let mut buf = Vec::new();
    buf.extend_from_slice(&header);

    buf.push((-8_i8) as u8); // price_exponent
    buf.push((-8_i8) as u8); // qty_exponent
    buf.extend_from_slice(&order_id.to_le_bytes());
    buf.extend_from_slice(&i64::MIN.to_le_bytes()); // order_list_id (None)
    buf.extend_from_slice(&1_734_300_000_000_i64.to_le_bytes()); // transact_time
    buf.extend_from_slice(&price.to_le_bytes());
    buf.extend_from_slice(&qty.to_le_bytes());
    buf.extend_from_slice(&executed_qty.to_le_bytes());
    buf.extend_from_slice(&(price * executed_qty).to_le_bytes()); // cummulative_quote_qty
    buf.push(status);
    buf.push(1); // time_in_force (GTC)
    buf.push(1); // order_type (LIMIT)
    buf.push(1); // side (BUY)
    buf.extend_from_slice(&i64::MIN.to_le_bytes()); // stop_price (None)
    buf.extend_from_slice(&[0_u8; 16]); // trailing_delta + trailing_time
    buf.extend_from_slice(&1_734_300_000_000_i64.to_le_bytes()); // working_time
    buf.extend_from_slice(&[0_u8; 22]); // iceberg_qty to working_floor
    buf.push(3); // self_trade_prevention_mode (EXPIRE_MAKER)
    buf.extend_from_slice(&[0_u8; 36]); // trade_group_id to pegged_price
    buf.push(0xff); // expiry_reason (null)

    // Empty fills group
    buf.extend_from_slice(&create_group_header(42, 0));

    // Empty prevented matches group
    buf.extend_from_slice(&create_group_header(40, 0));

    write_var_string(&mut buf, symbol);
    write_var_string(&mut buf, client_order_id);

    buf
}

fn build_cancel_order_response(
    order_id: i64,
    symbol: &str,
    client_order_id: &str,
    orig_client_order_id: &str,
    price: i64,
    qty: i64,
    executed_qty: i64,
) -> Vec<u8> {
    let header = create_sbe_header(CANCEL_ORDER_BLOCK_LENGTH, CANCEL_ORDER_TEMPLATE_ID);
    let mut buf = Vec::new();
    buf.extend_from_slice(&header);

    buf.push((-8_i8) as u8); // price_exponent
    buf.push((-8_i8) as u8); // qty_exponent
    buf.extend_from_slice(&order_id.to_le_bytes());
    buf.extend_from_slice(&i64::MIN.to_le_bytes()); // order_list_id (None)
    buf.extend_from_slice(&1_734_300_000_000_i64.to_le_bytes()); // transact_time
    buf.extend_from_slice(&price.to_le_bytes());
    buf.extend_from_slice(&qty.to_le_bytes());
    buf.extend_from_slice(&executed_qty.to_le_bytes());
    buf.extend_from_slice(&(price * executed_qty).to_le_bytes()); // cummulative_quote_qty
    buf.push(3); // status (CANCELED)
    buf.push(0); // time_in_force (GTC)
    buf.push(1); // order_type (LIMIT)
    buf.push(1); // side (BUY)
    buf.extend_from_slice(&i64::MIN.to_le_bytes()); // stop_price (None)
    buf.extend_from_slice(&[0_u8; 38]); // trailing_delta to working_floor
    buf.push(3); // self_trade_prevention_mode (EXPIRE_MAKER)
    buf.extend_from_slice(&[0_u8; 28]); // prevented_quantity to pegged_price

    write_var_string(&mut buf, symbol);
    write_var_string(&mut buf, orig_client_order_id);
    write_var_string(&mut buf, client_order_id);

    buf
}

fn build_cancel_open_orders_response(orders: &[(i64, &str, &str, &str, i64, i64)]) -> Vec<u8> {
    let header = create_sbe_header(0, CANCEL_OPEN_ORDERS_TEMPLATE_ID);
    let mut buf = Vec::new();
    buf.extend_from_slice(&header);

    buf.extend_from_slice(&create_group_header(0, orders.len() as u32));

    for (order_id, symbol, client_order_id, orig_client_order_id, price, qty) in orders {
        let embedded = build_cancel_order_response(
            *order_id,
            symbol,
            client_order_id,
            orig_client_order_id,
            *price,
            *qty,
            0,
        );
        buf.extend_from_slice(&(embedded.len() as u16).to_le_bytes());
        buf.extend_from_slice(&embedded);
    }

    buf
}

fn build_cancel_order_list_response(
    order_list_id: i64,
    symbol: &str,
    orders: &[(i64, &str)],
) -> Vec<u8> {
    const REPORT_BLOCK_LENGTH: usize = 135;

    let mut buf = Vec::new();
    buf.extend_from_slice(&create_sbe_header(21, CANCEL_ORDER_LIST_TEMPLATE_ID));
    buf.extend_from_slice(&order_list_id.to_le_bytes());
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
        write_var_string(&mut buf, symbol);
        write_var_string(&mut buf, client_order_id);
    }

    buf.extend_from_slice(&(REPORT_BLOCK_LENGTH as u16).to_le_bytes());
    buf.extend_from_slice(&(orders.len() as u16).to_le_bytes());
    for (order_id, orig_client_order_id) in orders {
        let report_start = buf.len();
        buf.extend_from_slice(&order_id.to_le_bytes());
        buf.extend_from_slice(&order_list_id.to_le_bytes());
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
        write_var_string(&mut buf, symbol);
        write_var_string(&mut buf, orig_client_order_id);
        write_var_string(&mut buf, "cancel-list");
    }

    write_var_string(&mut buf, "list-cancel");
    write_var_string(&mut buf, symbol);
    buf
}

fn build_mixed_cancel_open_orders_response(
    orders: &[(i64, &str, &str, &str, i64, i64)],
    order_list: &[u8],
) -> Vec<u8> {
    let ordinary = build_cancel_open_orders_response(orders);
    let mut buf = ordinary[..8].to_vec();
    buf.extend_from_slice(&create_group_header(0, orders.len() as u32 + 1));
    buf.extend_from_slice(&ordinary[14..]);
    buf.extend_from_slice(&(order_list.len() as u16).to_le_bytes());
    buf.extend_from_slice(order_list);
    buf
}

fn build_orders_response(orders: &[(i64, &str, &str, i64, i64)]) -> Vec<u8> {
    build_orders_response_with_execution(orders, 1, 0, 1_734_300_000_000, 1, 1)
}

fn build_orders_response_with_execution(
    orders: &[(i64, &str, &str, i64, i64)],
    status: u8,
    executed_qty: i64,
    time_micros: i64,
    side: u8,
    time_in_force: u8,
) -> Vec<u8> {
    let header = create_sbe_header(0, ORDERS_TEMPLATE_ID);
    let mut buf = Vec::new();
    buf.extend_from_slice(&header);

    buf.extend_from_slice(&create_group_header(
        ORDERS_GROUP_BLOCK_LENGTH,
        orders.len() as u32,
    ));

    for (order_id, symbol, client_order_id, price, qty) in orders {
        let order_start = buf.len();

        buf.push((-8_i8) as u8); // price_exponent
        buf.push((-8_i8) as u8); // qty_exponent
        buf.extend_from_slice(&order_id.to_le_bytes());
        buf.extend_from_slice(&i64::MIN.to_le_bytes()); // order_list_id (None)
        buf.extend_from_slice(&price.to_le_bytes());
        buf.extend_from_slice(&qty.to_le_bytes());
        buf.extend_from_slice(&executed_qty.to_le_bytes());
        let quote_qty = price.checked_mul(executed_qty).unwrap();
        buf.extend_from_slice(&quote_qty.to_le_bytes());
        buf.push(status);
        buf.push(time_in_force);
        buf.push(1); // order_type (LIMIT)
        buf.push(side);
        buf.extend_from_slice(&i64::MIN.to_le_bytes()); // stop_price (None)
        buf.extend_from_slice(&[0_u8; 16]); // trailing_delta + trailing_time
        buf.extend_from_slice(&i64::MIN.to_le_bytes()); // iceberg_qty (None)
        buf.extend_from_slice(&time_micros.to_le_bytes());
        buf.extend_from_slice(&time_micros.to_le_bytes());
        buf.push(1); // is_working
        buf.extend_from_slice(&1_734_300_000_000_i64.to_le_bytes()); // working_time
        buf.extend_from_slice(&0_i64.to_le_bytes()); // orig_quote_order_qty
        while buf.len() - order_start < ORDERS_GROUP_BLOCK_LENGTH as usize {
            buf.push(0);
        }

        write_var_string(&mut buf, symbol);
        write_var_string(&mut buf, client_order_id);
    }

    buf
}

fn has_auth_headers(headers: &HeaderMap) -> bool {
    headers.contains_key("x-mbx-apikey")
}

fn accepts_json(headers: &HeaderMap) -> bool {
    headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("application/json"))
}

fn sbe_response(body: Vec<u8>) -> impl IntoResponse {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/sbe")],
        Body::from(body),
    )
}

fn unauthorized_response() -> impl IntoResponse {
    (
        StatusCode::UNAUTHORIZED,
        [(header::CONTENT_TYPE, "application/json")],
        Body::from(r#"{"code":-2015,"msg":"Invalid API-key, IP, or permissions for action"}"#),
    )
}

fn no_such_order_response() -> impl IntoResponse {
    (
        StatusCode::BAD_REQUEST,
        [(header::CONTENT_TYPE, "application/json")],
        Body::from(r#"{"code":-2013,"msg":"Order does not exist."}"#),
    )
}

fn json_response(body: &serde_json::Value) -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

fn ambiguous_failure_response() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [(header::CONTENT_TYPE, "text/plain")],
        "temporary gateway failure",
    )
        .into_response()
}

fn venue_reject_response(code: i64, msg: &str) -> Response {
    let status = if code == ORDER_RATE_LIMIT_CODE {
        StatusCode::TOO_MANY_REQUESTS
    } else {
        StatusCode::BAD_REQUEST
    };

    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        json!({"code": code, "msg": msg}).to_string(),
    )
        .into_response()
}

fn command_response(response: CommandResponse, success: impl IntoResponse) -> Response {
    match response {
        CommandResponse::Success => success.into_response(),
        CommandResponse::AmbiguousFailure => ambiguous_failure_response(),
        CommandResponse::MalformedSuccess => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/sbe")],
            Body::from(vec![0_u8; 4]),
        )
            .into_response(),
        CommandResponse::VenueReject { code, msg } => venue_reject_response(code, msg),
    }
}

#[derive(Clone, Copy)]
enum CommandResponse {
    Success,
    AmbiguousFailure,
    MalformedSuccess,
    VenueReject { code: i64, msg: &'static str },
}

#[derive(Clone, Copy)]
struct CommandResponses {
    submit: CommandResponse,
    cancel: CommandResponse,
    modify: CommandResponse,
}

impl Default for CommandResponses {
    fn default() -> Self {
        Self {
            submit: CommandResponse::Success,
            cancel: CommandResponse::Success,
            modify: CommandResponse::Success,
        }
    }
}

#[derive(Clone)]
struct CommandResponseState {
    responses: CommandResponses,
    request_count: Arc<AtomicUsize>,
}

#[derive(Clone, Copy, Debug)]
enum FillFixtureMode {
    Completed,
    CompletedPaged,
    HistoryFailure,
    Empty,
    Invalid,
    Paginated,
    PaginatedWithWindowSpill,
    Stable,
    StableWithOpenOrder,
}

#[derive(Clone)]
struct FillFixtureState {
    mode: FillFixtureMode,
    captured_queries: Option<CapturedQueries>,
    trade_time_micros: i64,
}

#[derive(Clone)]
struct CapturedQuery {
    path: &'static str,
    query: HashMap<String, String>,
}

type CapturedQueries = Arc<parking_lot::Mutex<Vec<CapturedQuery>>>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum WsSetupBehavior {
    CompleteSetup,
    ReconnectAfterUserDataSubscribe,
    ReconnectRejectSessionLogon,
    ReconnectRejectUserDataSubscribe,
    ReconnectThenIgnoreExplicitSessionLogon,
    RejectFirstSessionLogon,
    RejectSessionLogon,
    IgnoreSessionLogon,
    RejectUserDataSubscribe,
    IgnoreUserDataSubscribe,
}

#[derive(Clone)]
struct WsSetupState {
    behavior: WsSetupBehavior,
    received_methods: Arc<tokio::sync::Mutex<Vec<String>>>,
    session_logon_requests: Arc<AtomicUsize>,
    user_data_subscription_rejections: Arc<AtomicUsize>,
    user_data_subscription_acks: Arc<AtomicUsize>,
    user_data_subscription_release: Arc<tokio::sync::Notify>,
    execution_reports: Vec<serde_json::Value>,
}

impl WsSetupState {
    fn new(behavior: WsSetupBehavior) -> Self {
        Self {
            behavior,
            received_methods: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            session_logon_requests: Arc::new(AtomicUsize::new(0)),
            user_data_subscription_rejections: Arc::new(AtomicUsize::new(0)),
            user_data_subscription_acks: Arc::new(AtomicUsize::new(0)),
            user_data_subscription_release: Arc::new(tokio::sync::Notify::new()),
            execution_reports: Vec::new(),
        }
    }

    async fn received_methods(&self) -> Vec<String> {
        self.received_methods.lock().await.clone()
    }
}

fn create_exec_test_router(order_query_received: Option<Arc<tokio::sync::Notify>>) -> Router {
    create_exec_test_router_with_fill_fixture(order_query_received, FillFixtureMode::Stable, None)
}

fn create_exec_test_router_with_fill_fixture(
    order_query_received: Option<Arc<tokio::sync::Notify>>,
    mode: FillFixtureMode,
    captured_queries: Option<CapturedQueries>,
) -> Router {
    let order_query_received_for_order_route = order_query_received;
    let trade_time_micros = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_micros() as i64
        - 30_000_000;

    let state = FillFixtureState {
        mode,
        captured_queries,
        trade_time_micros,
    };

    Router::new()
        .route("/api/v3/allOrders", get(handle_all_orders))
        .route("/ws-api/v3", get(handle_ws_setup_complete))
        .route(
            "/api/v3/ping",
            get(|| async { sbe_response(build_ping_response()).into_response() }),
        )
        .route(
            "/api/v3/order/cancelReplace",
            post(
                |headers: HeaderMap, Query(params): Query<HashMap<String, String>>| async move {
                    if !has_auth_headers(&headers) {
                        return unauthorized_response().into_response();
                    }

                    let symbol = params
                        .get("symbol")
                        .cloned()
                        .unwrap_or_else(|| "BTCUSDT".to_string());
                    let client_order_id = params
                        .get("newClientOrderId")
                        .cloned()
                        .unwrap_or_else(|| "replace-order".to_string());
                    sbe_response(build_cancel_replace_response(&symbol, &client_order_id))
                        .into_response()
                },
            ),
        )
        .route(
            "/api/v3/exchangeInfo",
            get(|| async {
                let symbols = vec![("BTCUSDT", "BTC", "USDT")];
                sbe_response(build_exchange_info_response(&symbols)).into_response()
            }),
        )
        .route(
            "/api/v3/account",
            get(|headers: HeaderMap| async move {
                if !has_auth_headers(&headers) {
                    return unauthorized_response().into_response();
                }
                let balances = vec![
                    ("BTC", 100_000_000_i64, 0_i64),
                    ("USDT", 10_000_000_000_000_i64, 0_i64),
                ];
                sbe_response(build_account_response(&balances)).into_response()
            }),
        )
        .route(
            "/api/v3/openOrders",
            get(handle_open_orders).delete(
                |headers: HeaderMap, Query(params): Query<HashMap<String, String>>| async move {
                    if !has_auth_headers(&headers) {
                        return unauthorized_response().into_response();
                    }

                    let symbol = params
                        .get("symbol")
                        .cloned()
                        .unwrap_or_else(|| "BTCUSDT".to_string());
                    let orders = vec![(
                        12345_i64,
                        symbol.as_str(),
                        "cancel-1",
                        "order-1",
                        100_000_000_000_i64,
                        10_000_000_i64,
                    )];
                    let take_profit_id = encode_broker_id(
                        &ClientOrderId::new("spot-oco-tp"),
                        BINANCE_NAUTILUS_SPOT_BROKER_ID,
                    );
                    let stop_loss_id = encode_broker_id(
                        &ClientOrderId::new("spot-oco-sl"),
                        BINANCE_NAUTILUS_SPOT_BROKER_ID,
                    );
                    let order_list = build_cancel_order_list_response(
                        42,
                        symbol.as_str(),
                        &[
                            (12346, take_profit_id.as_str()),
                            (12347, stop_loss_id.as_str()),
                        ],
                    );
                    sbe_response(build_mixed_cancel_open_orders_response(
                        &orders,
                        &order_list,
                    ))
                    .into_response()
                },
            ),
        )
        .route("/api/v3/myTrades", get(handle_account_trades))
        .route(
            "/api/v3/order",
            post(
                |State(state): State<FillFixtureState>,
                 headers: HeaderMap,
                 Query(params): Query<HashMap<String, String>>| async move {
                    if !has_auth_headers(&headers) {
                        return unauthorized_response().into_response();
                    }

                    if let Some(captured_queries) = &state.captured_queries {
                        captured_queries.lock().push(CapturedQuery {
                            path: "order",
                            query: params.clone(),
                        });
                    }

                    let symbol = params
                        .get("symbol")
                        .cloned()
                        .unwrap_or_else(|| "BTCUSDT".to_string());
                    let client_order_id = params
                        .get("newClientOrderId")
                        .cloned()
                        .unwrap_or_else(|| "test-order".to_string());
                    sbe_response(build_new_order_response(
                        99999,
                        &symbol,
                        &client_order_id,
                        100_000_000_000,
                        10_000_000,
                        0,
                        1, // NEW
                    ))
                    .into_response()
                },
            )
            .get(
                move |State(state): State<FillFixtureState>,
                      headers: HeaderMap,
                      Query(query): Query<HashMap<String, String>>| {
                    let order_query_received = order_query_received_for_order_route.clone();

                    async move {
                        if !has_auth_headers(&headers) {
                            return unauthorized_response().into_response();
                        }

                        if let Some(received) = order_query_received {
                            received.notify_one();
                        }

                        if matches!(state.mode, FillFixtureMode::StableWithOpenOrder)
                            && query.get("orderId").map(String::as_str) == Some("12345")
                        {
                            let response = build_single_order_response(
                                12345,
                                "BTCUSDT",
                                "venue-open-order",
                                100_000_000_000,
                                10_000_000,
                            );
                            return sbe_response(response).into_response();
                        }

                        no_such_order_response().into_response()
                    }
                },
            )
            .delete(
                |headers: HeaderMap, Query(params): Query<HashMap<String, String>>| async move {
                    if !has_auth_headers(&headers) {
                        return unauthorized_response().into_response();
                    }

                    let symbol = params
                        .get("symbol")
                        .cloned()
                        .unwrap_or_else(|| "BTCUSDT".to_string());
                    let order_id = params
                        .get("orderId")
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(12345);
                    let orig_client_order_id = params
                        .get("origClientOrderId")
                        .cloned()
                        .unwrap_or_else(|| "orig-order".to_string());
                    sbe_response(build_cancel_order_response(
                        order_id,
                        &symbol,
                        "cancel-req",
                        &orig_client_order_id,
                        100_000_000_000,
                        10_000_000,
                        0,
                    ))
                    .into_response()
                },
            ),
        )
        .with_state(state)
}

async fn handle_open_orders(State(state): State<FillFixtureState>, headers: HeaderMap) -> Response {
    if !has_auth_headers(&headers) {
        return unauthorized_response().into_response();
    }

    let orders = if matches!(
        state.mode,
        FillFixtureMode::StableWithOpenOrder | FillFixtureMode::HistoryFailure
    ) {
        vec![(
            12345_i64,
            "BTCUSDT",
            "venue-open-order",
            100_000_000_000_i64,
            10_000_000_i64,
        )]
    } else {
        Vec::new()
    };
    sbe_response(build_orders_response(&orders)).into_response()
}

async fn handle_all_orders(
    State(state): State<FillFixtureState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !has_auth_headers(&headers) {
        return unauthorized_response().into_response();
    }

    if matches!(state.mode, FillFixtureMode::HistoryFailure) {
        return sbe_response(vec![0_u8; 4]).into_response();
    }

    if !matches!(
        state.mode,
        FillFixtureMode::Completed | FillFixtureMode::CompletedPaged
    ) {
        return sbe_response(build_orders_response(&[])).into_response();
    }

    let time_micros = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_micros() as i64
        - 30_000_000;
    assert_eq!(query.get("symbol").map(String::as_str), Some("BTCUSDT"));

    if matches!(state.mode, FillFixtureMode::CompletedPaged) {
        let first_page = query.get("orderId").is_none_or(|id| id == "0");
        assert!(!query.contains_key("orderId") || !query.contains_key("startTime"));
        state
            .captured_queries
            .as_ref()
            .unwrap()
            .lock()
            .push(CapturedQuery {
                path: "allOrders",
                query,
            });

        if first_page {
            let orders: Vec<_> = (1..=1_000)
                .map(|id| (id, "BTCUSDT", "canceled-order", 100_000_000_000, 10_000_000))
                .collect();
            return sbe_response(build_orders_response_with_execution(
                &orders,
                3,
                0,
                time_micros,
                0,
                0,
            ))
            .into_response();
        }
    }

    let cid = encode_broker_id(
        &ClientOrderId::from(SEED_CLIENT_ORDER_ID),
        BINANCE_NAUTILUS_SPOT_BROKER_ID,
    );
    sbe_response(build_orders_response_with_execution(
        &[(12345, "BTCUSDT", &cid, 100_000_000_000, 10_000_000)],
        2,
        10_000_000,
        time_micros,
        0,
        0,
    ))
    .into_response()
}

async fn handle_account_trades(
    State(state): State<FillFixtureState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !has_auth_headers(&headers) {
        return unauthorized_response().into_response();
    }
    let from_id = query
        .get("fromId")
        .and_then(|value| value.parse::<i64>().ok());

    if let Some(captured_queries) = &state.captured_queries {
        captured_queries.lock().push(CapturedQuery {
            path: "myTrades",
            query,
        });
    }

    let time_micros = state.trade_time_micros;
    let trades = match state.mode {
        FillFixtureMode::Empty => Vec::new(),
        FillFixtureMode::Invalid => {
            return sbe_response(vec![0_u8; 4]).into_response();
        }
        FillFixtureMode::Paginated | FillFixtureMode::PaginatedWithWindowSpill
            if from_id.is_none() || from_id == Some(0) =>
        {
            (1..=1_000).map(|id| (id, time_micros)).collect()
        }
        FillFixtureMode::Paginated if from_id == Some(1_001) => {
            vec![(1_001, time_micros)]
        }
        FillFixtureMode::PaginatedWithWindowSpill if from_id == Some(1_001) => {
            vec![(1_001, time_micros + 60_000_000)]
        }
        FillFixtureMode::Paginated => Vec::new(),
        FillFixtureMode::PaginatedWithWindowSpill => Vec::new(),
        FillFixtureMode::Completed
        | FillFixtureMode::CompletedPaged
        | FillFixtureMode::HistoryFailure
        | FillFixtureMode::Stable
        | FillFixtureMode::StableWithOpenOrder => {
            vec![(98_765_432, time_micros)]
        }
    };
    sbe_response(build_account_trade_response(&trades)).into_response()
}

fn build_account_trade_response(trades: &[(i64, i64)]) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.extend_from_slice(&create_sbe_header(0, ACCOUNT_TRADES_TEMPLATE_ID));
    buf.extend_from_slice(&create_group_header(
        ACCOUNT_TRADE_BLOCK_LENGTH,
        trades.len() as u32,
    ));

    for (id, time_micros) in trades {
        buf.push((-8_i8) as u8);
        buf.push((-8_i8) as u8);
        buf.push((-8_i8) as u8);
        buf.extend_from_slice(&id.to_le_bytes());
        buf.extend_from_slice(&12345_i64.to_le_bytes());
        buf.extend_from_slice(&i64::MIN.to_le_bytes());
        buf.extend_from_slice(&100_000_000_000_i64.to_le_bytes());
        buf.extend_from_slice(&10_000_000_i64.to_le_bytes());
        buf.extend_from_slice(&10_000_000_000_i64.to_le_bytes());
        buf.extend_from_slice(&100_000_i64.to_le_bytes());
        buf.extend_from_slice(&time_micros.to_le_bytes());
        buf.push(1);
        buf.push(0);
        buf.push(1);
        write_var_string(&mut buf, "BTCUSDT");
        write_var_string(&mut buf, "BNB");
    }
    buf
}

fn create_exec_test_router_with_command_responses(state: CommandResponseState) -> Router {
    Router::new()
        .route("/api/v3/cooldown", post(handle_cooldown))
        .route("/ws-api/v3", get(handle_ws_setup_complete))
        .route(
            "/api/v3/ping",
            get(|| async { sbe_response(build_ping_response()).into_response() }),
        )
        .route(
            "/api/v3/exchangeInfo",
            get(|headers: HeaderMap| async move {
                if accepts_json(&headers) {
                    let mut body = serde_json::from_str::<serde_json::Value>(include_str!(
                        "../../../test_data/spot/http_json/exchange_info_response.json"
                    ))
                    .expect("valid exchange info fixture");
                    let symbol = &mut body["symbols"][0];
                    symbol["symbol"] = json!("BTCUSDT");
                    symbol["baseAsset"] = json!("BTC");
                    symbol["quoteAsset"] = json!("USDT");
                    symbol["filters"] = json!([
                        {
                            "filterType": "PRICE_FILTER",
                            "minPrice": "0.01",
                            "maxPrice": "1000000.00",
                            "tickSize": "0.01"
                        },
                        {
                            "filterType": "LOT_SIZE",
                            "minQty": "0.00001",
                            "maxQty": "9000.00000",
                            "stepSize": "0.00001"
                        }
                    ]);
                    return json_response(&body);
                }
                let symbols = vec![("BTCUSDT", "BTC", "USDT")];
                sbe_response(build_exchange_info_response(&symbols)).into_response()
            }),
        )
        .route(
            "/api/v3/account",
            get(|headers: HeaderMap| async move {
                if !has_auth_headers(&headers) {
                    return unauthorized_response().into_response();
                }

                if accepts_json(&headers) {
                    return (
                        StatusCode::OK,
                        [(header::CONTENT_TYPE, "application/json")],
                        include_str!("../../../test_data/spot/http_json/account_response.json"),
                    )
                        .into_response();
                }
                let balances = vec![
                    ("BTC", 100_000_000_i64, 0_i64),
                    ("USDT", 10_000_000_000_000_i64, 0_i64),
                ];
                sbe_response(build_account_response(&balances)).into_response()
            }),
        )
        .route(
            "/api/v3/openOrders",
            get(|headers: HeaderMap| async move {
                if !has_auth_headers(&headers) {
                    return unauthorized_response().into_response();
                }
                let orders: Vec<(i64, &str, &str, i64, i64)> = vec![];
                sbe_response(build_orders_response(&orders)).into_response()
            }),
        )
        .route(
            "/api/v3/userDataStream",
            post(|headers: HeaderMap| async move {
                if !has_auth_headers(&headers) {
                    return unauthorized_response().into_response();
                }
                json_response(&json!({"listenKey": "test-listen-key"})).into_response()
            })
            .delete(|headers: HeaderMap| async move {
                if !has_auth_headers(&headers) {
                    return unauthorized_response().into_response();
                }
                StatusCode::OK.into_response()
            }),
        )
        .route("/ws/test-listen-key", get(handle_ws_setup_complete))
        .route("/api/v3/order/cancelReplace", post(handle_order_modify))
        .route(
            "/api/v3/order",
            post(handle_order_submit)
                .get(|headers: HeaderMap| async move {
                    if !has_auth_headers(&headers) {
                        return unauthorized_response().into_response();
                    }
                    no_such_order_response().into_response()
                })
                .delete(handle_order_cancel),
        )
        .route("/api/v3/orderList/oco", post(handle_oco_order_list_submit))
        .with_state(state)
}

async fn handle_cooldown(Query(query): Query<HashMap<String, String>>) -> Response {
    let status = query["status"].parse::<u16>().unwrap();
    let mut headers = HeaderMap::new();
    if !query.contains_key("unknown") {
        headers.insert("Retry-After", "2".parse().unwrap());
    }

    (
        StatusCode::from_u16(status).unwrap(),
        headers,
        json!({"code": if status == 429 { -1015 } else { -1003 }, "msg": "test cooldown"})
            .to_string(),
    )
        .into_response()
}

async fn handle_order_submit(
    State(state): State<CommandResponseState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if !has_auth_headers(&headers) {
        return unauthorized_response().into_response();
    }

    let symbol = params
        .get("symbol")
        .cloned()
        .unwrap_or_else(|| "BTCUSDT".to_string());
    let client_order_id = params
        .get("newClientOrderId")
        .cloned()
        .unwrap_or_else(|| "test-order".to_string());
    let success = if accepts_json(&headers) {
        json_response(&json!({
            "symbol": symbol,
            "orderId": 99999,
            "orderListId": -1,
            "clientOrderId": client_order_id,
            "transactTime": 1_710_485_608_839_i64,
            "price": "50000.00",
            "origQty": "0.001",
            "executedQty": "0.000",
            "origQuoteOrderQty": "0.000",
            "cummulativeQuoteQty": "0.000",
            "status": "NEW",
            "timeInForce": "GTC",
            "type": "LIMIT",
            "side": "BUY",
            "workingTime": 1_710_485_608_839_i64,
            "selfTradePreventionMode": "NONE",
            "fills": [],
        }))
    } else {
        sbe_response(build_new_order_response(
            99999,
            &symbol,
            &client_order_id,
            100_000_000_000,
            10_000_000,
            0,
            1,
        ))
        .into_response()
    };
    let response = command_response(state.responses.submit, success);
    state.request_count.fetch_add(1, Ordering::Relaxed);
    response
}

async fn handle_order_cancel(
    State(state): State<CommandResponseState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if !has_auth_headers(&headers) {
        return unauthorized_response().into_response();
    }

    state.request_count.fetch_add(1, Ordering::Relaxed);
    let symbol = params
        .get("symbol")
        .cloned()
        .unwrap_or_else(|| "BTCUSDT".to_string());
    let order_id = params
        .get("orderId")
        .and_then(|s| s.parse().ok())
        .unwrap_or(12345);
    let orig_client_order_id = params
        .get("origClientOrderId")
        .cloned()
        .unwrap_or_else(|| "orig-order".to_string());
    command_response(
        state.responses.cancel,
        sbe_response(build_cancel_order_response(
            order_id,
            &symbol,
            "cancel-req",
            &orig_client_order_id,
            100_000_000_000,
            10_000_000,
            0,
        )),
    )
}

fn build_cancel_replace_response(symbol: &str, client_order_id: &str) -> Vec<u8> {
    let canceled = build_cancel_order_response(
        12345,
        symbol,
        "cancel-request",
        client_order_id,
        100_000_000_000,
        10_000_000,
        0,
    );
    let replacement = build_new_order_response(
        99998,
        symbol,
        client_order_id,
        100_000_000_000,
        10_000_000,
        0,
        1,
    );
    let mut response = create_sbe_header(2, 307).to_vec();
    response.extend_from_slice(&[0, 0]);
    response.extend_from_slice(&(canceled.len() as u16).to_le_bytes());
    response.extend_from_slice(&canceled);
    response.extend_from_slice(&(replacement.len() as u32).to_le_bytes());
    response.extend_from_slice(&replacement);
    response
}

async fn handle_order_modify(
    State(state): State<CommandResponseState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if !has_auth_headers(&headers) {
        return unauthorized_response().into_response();
    }

    state.request_count.fetch_add(1, Ordering::Relaxed);
    let symbol = params
        .get("symbol")
        .cloned()
        .unwrap_or_else(|| "BTCUSDT".to_string());
    let client_order_id = params
        .get("newClientOrderId")
        .cloned()
        .unwrap_or_else(|| "replace-order".to_string());
    command_response(
        state.responses.modify,
        sbe_response(build_cancel_replace_response(&symbol, &client_order_id)),
    )
}

async fn handle_oco_order_list_submit(
    State(state): State<CommandResponseState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if !has_auth_headers(&headers) {
        return unauthorized_response().into_response();
    }
    let valid_oco = params.get("symbol").is_some_and(|value| value == "BTCUSDT")
        && params.get("side").is_some_and(|value| value == "SELL")
        && params.get("quantity").is_some_and(|value| value == "0.001")
        && params
            .get("aboveType")
            .is_some_and(|value| value == "LIMIT_MAKER")
        && params
            .get("belowType")
            .is_some_and(|value| value == "STOP_LOSS_LIMIT")
        && params
            .get("aboveClientOrderId")
            .is_some_and(|value| value.contains("spot-oco-tp"))
        && params
            .get("belowClientOrderId")
            .is_some_and(|value| value.contains("spot-oco-sl"));

    if !valid_oco {
        let response = venue_reject_response(-1102, "invalid OCO test request");
        state.request_count.fetch_add(1, Ordering::Relaxed);
        return response;
    }

    let above_client_order_id = params
        .get("aboveClientOrderId")
        .cloned()
        .unwrap_or_else(|| "above".to_string());
    let below_client_order_id = params
        .get("belowClientOrderId")
        .cloned()
        .unwrap_or_else(|| "below".to_string());
    let list_client_order_id = params
        .get("listClientOrderId")
        .cloned()
        .unwrap_or_else(|| "list".to_string());

    let response = command_response(
        state.responses.submit,
        json_response(&json!({
            "orderListId": 42,
            "contingencyType": "OCO",
            "listStatusType": "EXEC_STARTED",
            "listOrderStatus": "EXECUTING",
            "listClientOrderId": list_client_order_id,
            "transactionTime": 1_710_485_608_839_i64,
            "symbol": "BTCUSDT",
            "orders": [
                {
                    "symbol": "BTCUSDT",
                    "orderId": 1001,
                    "clientOrderId": above_client_order_id
                },
                {
                    "symbol": "BTCUSDT",
                    "orderId": 1002,
                    "clientOrderId": below_client_order_id
                }
            ]
        })),
    );
    state.request_count.fetch_add(1, Ordering::Relaxed);
    response
}

async fn handle_ws_setup(ws: WebSocketUpgrade, State(state): State<WsSetupState>) -> Response {
    ws.on_upgrade(|socket| handle_ws_setup_socket(socket, state))
}

async fn handle_ws_setup_complete(ws: WebSocketUpgrade) -> Response {
    let state = WsSetupState::new(WsSetupBehavior::CompleteSetup);
    ws.on_upgrade(|socket| handle_ws_setup_socket(socket, state))
}

async fn handle_ws_setup_socket(mut socket: WebSocket, state: WsSetupState) {
    while let Some(Ok(msg)) = socket.recv().await {
        match msg {
            Message::Text(text) => {
                let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
                    continue;
                };
                let method = value
                    .get("method")
                    .and_then(|value| value.as_str())
                    .unwrap_or_default();
                let request_id = value
                    .get("id")
                    .and_then(|value| value.as_str())
                    .unwrap_or_default();

                state.received_methods.lock().await.push(method.to_string());
                let session_logon_index = if method == "session.logon" {
                    state.session_logon_requests.fetch_add(1, Ordering::Relaxed)
                } else {
                    0
                };

                match (method, state.behavior) {
                    ("session.logon", WsSetupBehavior::RejectFirstSessionLogon) => {
                        if session_logon_index == 0 {
                            if send_ws_setup_error(&mut socket, request_id, -2015, "auth rejected")
                                .await
                                .is_err()
                            {
                                break;
                            }
                        } else if send_ws_setup_result(&mut socket, request_id, json!({}))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    ("session.logon", WsSetupBehavior::ReconnectRejectSessionLogon)
                        if session_logon_index == 1 =>
                    {
                        if send_ws_setup_error(&mut socket, request_id, -1021, "timestamp rejected")
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    ("session.logon", WsSetupBehavior::ReconnectThenIgnoreExplicitSessionLogon)
                        if session_logon_index >= 2 => {}
                    ("session.logon", WsSetupBehavior::RejectSessionLogon) => {
                        if send_ws_setup_error(&mut socket, request_id, -2015, "auth rejected")
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    ("session.logon", WsSetupBehavior::IgnoreSessionLogon) => {}
                    ("session.logon", _) => {
                        if send_ws_setup_result(&mut socket, request_id, json!({}))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    ("userDataStream.subscribe", WsSetupBehavior::RejectUserDataSubscribe) => {
                        if send_ws_setup_error(&mut socket, request_id, -1000, "subscribe rejected")
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    ("userDataStream.subscribe", WsSetupBehavior::IgnoreUserDataSubscribe) => {}
                    ("userDataStream.subscribe", behavior)
                        if matches!(
                            behavior,
                            WsSetupBehavior::ReconnectAfterUserDataSubscribe
                                | WsSetupBehavior::ReconnectRejectSessionLogon
                                | WsSetupBehavior::ReconnectRejectUserDataSubscribe
                                | WsSetupBehavior::ReconnectThenIgnoreExplicitSessionLogon
                        ) =>
                    {
                        let subscription_index =
                            state.user_data_subscription_acks.load(Ordering::Relaxed);

                        if behavior == WsSetupBehavior::ReconnectRejectUserDataSubscribe
                            && subscription_index > 0
                            && state
                                .user_data_subscription_rejections
                                .fetch_add(1, Ordering::Relaxed)
                                == 0
                        {
                            if send_ws_setup_error(&mut socket, request_id, -1003, "rate limited")
                                .await
                                .is_err()
                            {
                                break;
                            }
                            continue;
                        }

                        if behavior == WsSetupBehavior::ReconnectAfterUserDataSubscribe
                            && subscription_index > 0
                        {
                            state.user_data_subscription_release.notified().await;
                        }

                        if send_ws_setup_result(
                            &mut socket,
                            request_id,
                            json!({"subscriptionId": 1}),
                        )
                        .await
                        .is_err()
                        {
                            break;
                        }

                        state
                            .user_data_subscription_acks
                            .fetch_add(1, Ordering::Relaxed);

                        if subscription_index == 0 {
                            let _ = socket.send(Message::Close(None)).await;
                            break;
                        }
                    }
                    ("userDataStream.subscribe", _) => {
                        match send_ws_setup_result(
                            &mut socket,
                            request_id,
                            json!({"subscriptionId": 1}),
                        )
                        .await
                        {
                            Ok(()) => {}
                            Err(_) => break,
                        }

                        let reports = state
                            .execution_reports
                            .iter()
                            .map(|report| {
                                let event = json!({"subscriptionId": 1, "event": report});
                                Ok(Message::Text(event.to_string().into()))
                            })
                            .collect::<Vec<_>>();

                        let mut reports = stream::iter(reports);

                        socket.send_all(&mut reports).await.unwrap();
                    }
                    _ => {}
                }
            }
            Message::Ping(payload) => {
                if socket.send(Message::Pong(payload)).await.is_err() {
                    break;
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }
}

async fn send_ws_setup_result(
    socket: &mut WebSocket,
    request_id: &str,
    result: serde_json::Value,
) -> Result<(), axum::Error> {
    socket
        .send(Message::Text(
            json!({"id": request_id, "result": result})
                .to_string()
                .into(),
        ))
        .await
}

async fn send_ws_setup_error(
    socket: &mut WebSocket,
    request_id: &str,
    code: i64,
    msg: &str,
) -> Result<(), axum::Error> {
    socket
        .send(Message::Text(
            json!({"id": request_id, "error": {"code": code, "msg": msg}})
                .to_string()
                .into(),
        ))
        .await
}

async fn start_exec_test_server() -> SocketAddr {
    start_exec_test_server_with_order_query_signal(None).await
}

async fn start_exec_test_server_with_order_query_signal(
    order_query_received: Option<Arc<tokio::sync::Notify>>,
) -> SocketAddr {
    let router = create_exec_test_router(order_query_received);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    // Wait for server to be ready
    let health_url = format!("http://{addr}/api/v3/ping");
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

    addr
}

async fn start_exec_test_server_with_fill_fixture(
    mode: FillFixtureMode,
) -> (SocketAddr, CapturedQueries) {
    let captured_queries = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let router =
        create_exec_test_router_with_fill_fixture(None, mode, Some(captured_queries.clone()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    let health_url = format!("http://{addr}/api/v3/ping");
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

    (addr, captured_queries)
}

async fn start_exec_test_server_with_command_responses(
    responses: CommandResponses,
) -> (SocketAddr, Arc<AtomicUsize>) {
    let request_count = Arc::new(AtomicUsize::new(0));
    let router = create_exec_test_router_with_command_responses(CommandResponseState {
        responses,
        request_count: request_count.clone(),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    let health_url = format!("http://{addr}/api/v3/ping");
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

    (addr, request_count)
}

async fn start_ws_setup_test_server(behavior: WsSetupBehavior) -> (SocketAddr, WsSetupState) {
    let state = WsSetupState::new(behavior);
    let addr = start_ws_setup_server(state.clone()).await;
    (addr, state)
}

async fn start_ws_setup_server(state: WsSetupState) -> SocketAddr {
    let router = Router::new()
        .route("/ws-api/v3", get(handle_ws_setup))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    addr
}

fn create_test_execution_client(
    base_url: String,
) -> (
    BinanceSpotExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
) {
    create_test_execution_client_with_transport(base_url, false, None)
}

fn create_test_execution_client_with_ws_trading(
    base_url_http: String,
    base_url_ws_trading: String,
) -> (
    BinanceSpotExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
) {
    create_test_execution_client_with_transport(base_url_http, true, Some(base_url_ws_trading))
}

fn create_test_execution_client_with_ws_trading_timeout(
    base_url_http: String,
    base_url_ws_trading: String,
    ws_trading_setup_timeout_ms: u64,
) -> (
    BinanceSpotExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
) {
    create_test_execution_client_with_transport_and_gtd_and_ws_setup_timeout(
        base_url_http,
        true,
        Some(base_url_ws_trading),
        true,
        ws_trading_setup_timeout_ms,
    )
}

fn create_test_execution_client_with_transport(
    base_url_http: String,
    use_ws_trading: bool,
    base_url_ws_trading: Option<String>,
) -> (
    BinanceSpotExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
) {
    create_test_execution_client_with_transport_and_gtd(
        base_url_http,
        use_ws_trading,
        base_url_ws_trading,
        true,
    )
}

fn create_test_execution_client_with_transport_and_gtd(
    base_url_http: String,
    use_ws_trading: bool,
    base_url_ws_trading: Option<String>,
    use_gtd: bool,
) -> (
    BinanceSpotExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
) {
    create_test_execution_client_with_transport_and_gtd_and_ws_setup_timeout(
        base_url_http,
        use_ws_trading,
        base_url_ws_trading,
        use_gtd,
        BinanceExecutionClientConfig::default().ws_trading_setup_timeout_ms,
    )
}

fn create_test_execution_client_with_transport_and_gtd_and_ws_setup_timeout(
    base_url_http: String,
    use_ws_trading: bool,
    base_url_ws_trading: Option<String>,
    use_gtd: bool,
    ws_trading_setup_timeout_ms: u64,
) -> (
    BinanceSpotExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
) {
    let base_url_ws_trading = Some(base_url_ws_trading.unwrap_or_else(|| {
        format!(
            "{}/ws-api/v3",
            base_url_http.replacen("http://", "ws://", 1)
        )
    }));
    let account_id = AccountId::from("BINANCE-001");
    let config = BinanceExecutionClientConfig {
        account_id,
        base_url_http: Some(base_url_http),
        base_url_ws_trading,
        use_ws_trading,
        ws_trading_setup_timeout_ms,
        use_gtd,
        api_key: Some("test_api_key".into()),
        api_secret: Some("test_api_secret".into()),
        ..Default::default()
    };

    create_test_execution_client_from_config(config)
}

fn create_test_execution_client_us(
    base_url_http: String,
    base_url_ws: String,
) -> (
    BinanceSpotExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
) {
    let account_id = AccountId::from("BINANCE-001");
    let config = BinanceExecutionClientConfig {
        account_id,
        base_url_http: Some(base_url_http),
        base_url_ws: Some(base_url_ws),
        use_ws_trading: true,
        us: true,
        api_key: Some("test_api_key".into()),
        api_secret: Some("test_api_secret".into()),
        ..Default::default()
    };

    create_test_execution_client_from_config(config)
}

fn create_test_execution_client_from_config(
    config: BinanceExecutionClientConfig,
) -> (
    BinanceSpotExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let core = ExecutionClientCore::new(
        TraderId::from("TESTER-001"),
        *BINANCE_CLIENT_ID,
        *BINANCE_VENUE,
        OmsType::Hedging,
        config.account_id,
        AccountType::Cash,
        None,
        cache.clone(),
    );

    // Set up event channel (must be set before creating client)
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    set_exec_event_sender(tx);

    let client = BinanceSpotExecutionClient::new(core, config).unwrap();

    (client, rx, cache)
}

fn add_test_account_to_cache(cache: &Rc<RefCell<Cache>>, account_id: AccountId) {
    let account_state = AccountState::new(
        account_id,
        AccountType::Cash,
        vec![AccountBalance::new(
            Money::from("1.0 BTC"),
            Money::from("0 BTC"),
            Money::from("1.0 BTC"),
        )],
        vec![],
        true,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        None,
    );

    let account = AccountAny::Cash(CashAccount::new(account_state, true, false));
    cache.borrow_mut().add_account(account).unwrap();
}

#[rstest]
#[case::spot(false)]
#[case::binance_us(true)]
#[tokio::test]
async fn test_position_check_preserves_spot_position_without_reports(#[case] us: bool) {
    let config = BinanceExecutionClientConfig {
        account_id: AccountId::from("BINANCE-001"),
        us,
        api_key: Some("test_api_key".into()),
        api_secret: Some("test_api_secret".into()),
        base_url_http: Some("http://127.0.0.1:1".to_string()),
        base_url_ws: Some("ws://127.0.0.1:1".to_string()),
        base_url_ws_trading: Some("ws://127.0.0.1:1".to_string()),
        ..Default::default()
    };
    let (client, _rx, cache) = create_test_execution_client_from_config(config);
    add_test_account_to_cache(&cache, client.account_id());
    let instrument = InstrumentAny::CurrencyPair(currency_pair_btcusdt());
    let position_id = PositionId::from("P-SPOT-RETAINED");
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000000"))
        .build();
    let fill: OrderFilled = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::from("T-SPOT-OPEN")),
        Some(position_id),
        Some(Price::from("50000.00")),
        None,
        None,
        None,
        None,
        Some(client.account_id()),
    )
    .into();
    let position = Position::new(&instrument, fill);
    cache.borrow_mut().add_instrument(instrument).unwrap();
    cache
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let config = ExecutionManagerConfig {
        position_check_threshold_ns: DurationNanos::ZERO,
        ..Default::default()
    };
    let mut manager = ExecutionManager::new(clock, cache.clone(), config).unwrap();

    // Empty spot reports cannot establish that a retained position is flat
    for _ in 0..2 {
        let events = manager.check_positions_consistency(&[&client]).await;
        assert!(
            events.is_empty(),
            "Unexpected reconciliation events: {events:?}"
        );
    }

    let cache = cache.borrow();
    assert!(cache.orders_refs(None, None, None, None, None).is_empty());
    assert_eq!(cache.positions_open(None, None, None, None, None).len(), 1);
    let cached_position = cache.position(&position_id).unwrap();
    assert_eq!(cached_position.quantity, position.quantity);
    assert_eq!(
        cached_position.signed_decimal_qty(),
        position.signed_decimal_qty()
    );
    assert_eq!(cached_position.side, position.side);
    assert_eq!(cached_position.avg_px_open, position.avg_px_open);
    assert_eq!(cached_position.event_count(), position.event_count());
}

#[rstest]
#[tokio::test]
async fn test_connect_restores_active_order_ownership(
    #[values(false, true)] partially_filled: bool,
) {
    let addr = start_exec_test_server().await;
    let account_id = AccountId::from("BINANCE-001");
    let cid = ClientOrderId::from("retained-owner");
    let mut state = WsSetupState::new(WsSetupBehavior::CompleteSetup);
    let mut report: serde_json::Value = serde_json::from_str(include_str!(
        "../../../test_data/spot/user_data_json/execution_report_new.json"
    ))
    .unwrap();
    report["s"] = json!("BTCUSDT");
    report["c"] = json!(encode_broker_id(&cid, BINANCE_NAUTILUS_SPOT_BROKER_ID));
    report["q"] = json!("0.00300000");
    report["p"] = json!("50000.00000000");
    if partially_filled {
        let mut replay = report.clone();
        replay["x"] = json!("TRADE");
        replay["X"] = json!("PARTIALLY_FILLED");
        replay["l"] = json!("0.00050000");
        replay["z"] = json!("0.00050000");
        replay["L"] = json!("50000.00000000");
        replay["t"] = json!(4242);
        state.execution_reports.push(replay);
    }

    state.execution_reports.push(report.clone());
    report["q"] = json!("0.00400000");
    report["p"] = json!("51000.00000000");
    state.execution_reports.push(report.clone());
    report["x"] = json!("TRADE");
    report["X"] = json!("PARTIALLY_FILLED");
    report["l"] = json!("0.00100000");
    report["z"] = json!("0.00100000");
    report["L"] = json!("51000.00000000");
    report["t"] = json!(98_765_432);
    state.execution_reports.push(report.clone());
    report["x"] = json!("CANCELED");
    report["X"] = json!("CANCELED");
    state.execution_reports.push(report.clone());
    for external in [
        "external-order",
        "retained-other-product",
        "retained-claimed",
    ] {
        report["c"] = json!(external);
        state.execution_reports.push(report.clone());
    }

    let ws_addr = start_ws_setup_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client_with_ws_trading(
        format!("http://{addr}"),
        format!("ws://{ws_addr}/ws-api/v3"),
    );
    add_test_account_to_cache(&cache, account_id);

    for (index, (id, instrument_id, reconciled)) in [
        (cid, test_instrument_id(), false),
        (
            ClientOrderId::from("retained-other-product"),
            InstrumentId::from("BTCUSDT-PERP.BINANCE"),
            false,
        ),
        (
            ClientOrderId::from("retained-claimed"),
            test_instrument_id(),
            true,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let order = OrderTestBuilder::new(OrderType::Limit)
            .client_order_id(id)
            .strategy_id(test_strategy_id())
            .instrument_id(instrument_id)
            .quantity(Quantity::from("0.00300000"))
            .price(Price::from("50000.00"))
            .build();

        let OrderEventAny::Accepted(mut accepted) = TestOrderEventStubs::accepted(
            &order,
            account_id,
            VenueOrderId::from((12_345_678 + index).to_string()),
        ) else {
            panic!("Expected acceptance stub")
        };

        accepted.reconciliation = reconciled;
        let accepted = OrderEventAny::Accepted(accepted);
        cache
            .borrow_mut()
            .add_order(order, None, Some(*BINANCE_CLIENT_ID), false)
            .unwrap();
        cache.borrow_mut().update_order(&accepted).unwrap();

        if id == cid && partially_filled {
            let fill = OrderFilledSpec::builder()
                .strategy_id(test_strategy_id())
                .instrument_id(instrument_id)
                .client_order_id(id)
                .account_id(account_id)
                .venue_order_id(VenueOrderId::from("12345678"))
                .order_type(OrderType::Limit)
                .trade_id(TradeId::from("4242"))
                .last_qty(Quantity::from("0.00050000"))
                .last_px(Price::from("50000.00"))
                .build();
            cache
                .borrow_mut()
                .update_order(&OrderEventAny::Filled(fill))
                .unwrap();
        }
    }

    client.start().unwrap();
    client.connect().await.unwrap();

    let expected_events = ["updated", "filled", "canceled"];

    for expected in expected_events {
        let event = recv_until(&mut rx, |event| {
            !matches!(event, ExecutionEvent::Account(_))
        })
        .await;

        let ExecutionEvent::Order(event) = event else {
            panic!("Expected typed {expected}, received {event:?}")
        };

        assert_eq!(event.strategy_id(), test_strategy_id());
        assert_eq!(event.client_order_id(), cid);
        assert_eq!(event.instrument_id(), test_instrument_id());
        assert_eq!(event.account_id(), Some(account_id));
        assert_eq!(event.venue_order_id(), Some(VenueOrderId::from("12345678")));

        match (expected, event) {
            ("updated", OrderEventAny::Updated(event)) => {
                let expected = OrderUpdated::new(
                    test_trader_id(),
                    test_strategy_id(),
                    test_instrument_id(),
                    cid,
                    Quantity::from("0.00400000"),
                    event.event_id,
                    UnixNanos::from_millis(1_709_654_400_000),
                    event.ts_init,
                    false,
                    Some(VenueOrderId::from("12345678")),
                    Some(account_id),
                    Some(Price::from("51000.00")),
                    None,
                    None,
                    false,
                );
                assert_eq!(event, expected);
            }
            ("filled", OrderEventAny::Filled(event)) => {
                let expected = OrderFilled::new(
                    test_trader_id(),
                    test_strategy_id(),
                    test_instrument_id(),
                    cid,
                    VenueOrderId::from("12345678"),
                    account_id,
                    TradeId::from("98765432"),
                    OrderSide::Buy,
                    OrderType::Limit,
                    Quantity::from("0.00100000"),
                    Price::from("51000.00"),
                    Currency::USDT(),
                    LiquiditySide::Taker,
                    event.event_id,
                    UnixNanos::from_millis(1_709_654_400_000),
                    event.ts_init,
                    false,
                    None,
                    Some(Money::from("0 USDT")),
                    None,
                );
                assert_eq!(event, expected);
            }
            ("canceled", OrderEventAny::Canceled(event)) => {
                let expected = OrderCanceled::new(
                    test_trader_id(),
                    test_strategy_id(),
                    test_instrument_id(),
                    cid,
                    event.event_id,
                    UnixNanos::from_millis(1_709_654_400_000),
                    event.ts_init,
                    false,
                    Some(VenueOrderId::from("12345678")),
                    Some(account_id),
                    None,
                );
                assert_eq!(event, expected);
            }
            (_, event) => panic!("Expected {expected}, received {event:?}"),
        }
    }

    for external in [
        "external-order",
        "retained-other-product",
        "retained-claimed",
    ] {
        let event = recv_until(&mut rx, |event| {
            !matches!(event, ExecutionEvent::Account(_))
        })
        .await;

        let ExecutionEvent::Report(ExecutionReport::Order(report)) = event else {
            panic!("Expected external report, received {event:?}")
        };

        assert_eq!(report.client_order_id, Some(ClientOrderId::from(external)));
        assert_eq!(report.account_id, account_id);
        assert_eq!(report.instrument_id, test_instrument_id());
    }

    assert_eq!(
        state.received_methods().await,
        vec!["session.logon", "userDataStream.subscribe"]
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_connect_restores_order_canceled_after_offline_replacement(
    #[values(false, true)] pending_update: bool,
) {
    let addr = start_exec_test_server().await;
    let cid = ClientOrderId::from("retained-replacement");
    let account_id = AccountId::from("BINANCE-001");
    let old_id = VenueOrderId::from("12345677");
    let current_id = VenueOrderId::from("12345678");
    let mut state = WsSetupState::new(WsSetupBehavior::CompleteSetup);
    let mut report: serde_json::Value = serde_json::from_str(include_str!(
        "../../../test_data/spot/user_data_json/execution_report_canceled.json"
    ))
    .unwrap();
    report["s"] = json!("BTCUSDT");
    report["c"] = json!(encode_broker_id(&cid, BINANCE_NAUTILUS_SPOT_BROKER_ID));
    report["C"] = report["c"].clone();
    state.execution_reports.push(report);
    let ws_addr = start_ws_setup_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client_with_ws_trading(
        format!("http://{addr}"),
        format!("ws://{ws_addr}/ws-api/v3"),
    );
    add_test_account_to_cache(&cache, account_id);
    let order = OrderTestBuilder::new(OrderType::Limit)
        .client_order_id(cid)
        .strategy_id(test_strategy_id())
        .instrument_id(test_instrument_id())
        .quantity(Quantity::from("0.00300000"))
        .price(Price::from("50000.00"))
        .build();
    let accepted = TestOrderEventStubs::accepted(&order, account_id, old_id);
    cache
        .borrow_mut()
        .add_order(order, None, Some(*BINANCE_CLIENT_ID), false)
        .unwrap();
    cache.borrow_mut().update_order(&accepted).unwrap();

    if pending_update {
        let pending = OrderPendingUpdateSpec::builder()
            .strategy_id(test_strategy_id())
            .instrument_id(test_instrument_id())
            .client_order_id(cid)
            .account_id(account_id)
            .venue_order_id(old_id)
            .build();
        cache
            .borrow_mut()
            .update_order(&OrderEventAny::PendingUpdate(pending))
            .unwrap();
    }

    client.start().unwrap();
    client.connect().await.unwrap();

    let event = recv_until(&mut rx, |event| {
        !matches!(event, ExecutionEvent::Account(_))
    })
    .await;

    let ExecutionEvent::Order(OrderEventAny::Canceled(event)) = event else {
        panic!("Expected retained replacement cancellation, received {event:?}")
    };

    let expected = OrderCanceled::new(
        test_trader_id(),
        test_strategy_id(),
        test_instrument_id(),
        cid,
        event.event_id,
        UnixNanos::from_millis(1_709_654_402_000),
        event.ts_init,
        false,
        Some(current_id),
        Some(account_id),
        None,
    );
    assert_eq!(event, expected);
    assert!(rx.try_recv().is_err());
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_connect_restores_replacement_history(
    #[values(false, true)] history_retained: bool,
    #[values(false, true)] partially_filled: bool,
) {
    let addr = start_exec_test_server().await;
    let cid = ClientOrderId::from("retained-history");
    let account_id = AccountId::from("BINANCE-001");
    let old_id = VenueOrderId::from("12345677");
    let current_id = VenueOrderId::from("12345678");
    let quantity = Quantity::from("0.00300000");
    let price = Price::from("50000.00");
    let mut state = WsSetupState::new(WsSetupBehavior::CompleteSetup);
    let mut report: serde_json::Value = serde_json::from_str(include_str!(
        "../../../test_data/spot/user_data_json/execution_report_new.json"
    ))
    .unwrap();
    report["s"] = json!("BTCUSDT");
    report["c"] = json!(encode_broker_id(&cid, BINANCE_NAUTILUS_SPOT_BROKER_ID));
    report["q"] = json!("0.00300000");
    report["p"] = json!("50000.00000000");
    state.execution_reports.push(report.clone());
    report["i"] = json!(12_345_677);
    report["q"] = json!("0.00400000");
    report["p"] = json!("49000.00000000");
    state.execution_reports.push(report.clone());
    report["x"] = json!("TRADE");
    report["X"] = json!("PARTIALLY_FILLED");
    report["l"] = json!("0.00100000");
    report["z"] = json!("0.00100000");
    report["L"] = json!("49000.00000000");
    report["t"] = json!(98_765_432);
    state.execution_reports.push(report.clone());
    report["x"] = json!("CANCELED");
    report["X"] = json!("CANCELED");
    report["C"] = report["c"].clone();
    state.execution_reports.push(report.clone());
    report["i"] = json!(12_345_678);
    state.execution_reports.push(report);
    let ws_addr = start_ws_setup_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client_with_ws_trading(
        format!("http://{addr}"),
        format!("ws://{ws_addr}/ws-api/v3"),
    );
    add_test_account_to_cache(&cache, account_id);
    let order = OrderTestBuilder::new(OrderType::Limit)
        .client_order_id(cid)
        .strategy_id(test_strategy_id())
        .instrument_id(test_instrument_id())
        .quantity(quantity)
        .price(price)
        .build();
    let accepted = TestOrderEventStubs::accepted(&order, account_id, old_id);
    cache
        .borrow_mut()
        .add_order(order, None, Some(*BINANCE_CLIENT_ID), false)
        .unwrap();
    cache.borrow_mut().update_order(&accepted).unwrap();

    if partially_filled {
        let fill = OrderFilledSpec::builder()
            .strategy_id(test_strategy_id())
            .instrument_id(test_instrument_id())
            .client_order_id(cid)
            .account_id(account_id)
            .venue_order_id(old_id)
            .order_type(OrderType::Limit)
            .trade_id(TradeId::from("4242"))
            .last_qty(Quantity::from("0.00050000"))
            .last_px(price)
            .build();
        cache
            .borrow_mut()
            .update_order(&OrderEventAny::Filled(fill))
            .unwrap();
    }

    let retained_event = if history_retained {
        OrderEventAny::Updated(
            OrderUpdatedSpec::builder()
                .strategy_id(test_strategy_id())
                .instrument_id(test_instrument_id())
                .client_order_id(cid)
                .account_id(account_id)
                .venue_order_id(current_id)
                .quantity(quantity)
                .price(price)
                .build(),
        )
    } else {
        OrderEventAny::PendingUpdate(
            OrderPendingUpdateSpec::builder()
                .strategy_id(test_strategy_id())
                .instrument_id(test_instrument_id())
                .client_order_id(cid)
                .account_id(account_id)
                .venue_order_id(old_id)
                .build(),
        )
    };

    cache.borrow_mut().update_order(&retained_event).unwrap();
    client.start().unwrap();
    client.connect().await.unwrap();

    let expected_events = if history_retained {
        vec!["filled", "canceled"]
    } else {
        vec!["updated", "filled", "canceled"]
    };

    for expected in expected_events {
        let event = recv_until(&mut rx, |event| {
            !matches!(event, ExecutionEvent::Account(_))
        })
        .await;

        let ExecutionEvent::Order(event) = event else {
            panic!("Expected typed {expected}, received {event:?}")
        };

        let expected_event = match (expected, &event) {
            ("updated", OrderEventAny::Updated(event)) => {
                OrderEventAny::Updated(OrderUpdated::new(
                    test_trader_id(),
                    test_strategy_id(),
                    test_instrument_id(),
                    cid,
                    quantity,
                    event.event_id,
                    UnixNanos::from_millis(1_709_654_400_000),
                    event.ts_init,
                    false,
                    Some(current_id),
                    Some(account_id),
                    Some(price),
                    None,
                    None,
                    false,
                ))
            }
            ("filled", OrderEventAny::Filled(event)) => OrderEventAny::Filled(OrderFilled::new(
                test_trader_id(),
                test_strategy_id(),
                test_instrument_id(),
                cid,
                old_id,
                account_id,
                TradeId::from("98765432"),
                OrderSide::Buy,
                OrderType::Limit,
                Quantity::from("0.00100000"),
                Price::from("49000.00"),
                Currency::USDT(),
                LiquiditySide::Taker,
                event.event_id,
                UnixNanos::from_millis(1_709_654_400_000),
                event.ts_init,
                false,
                None,
                Some(Money::from("0 USDT")),
                None,
            )),
            ("canceled", OrderEventAny::Canceled(event)) => {
                OrderEventAny::Canceled(OrderCanceled::new(
                    test_trader_id(),
                    test_strategy_id(),
                    test_instrument_id(),
                    cid,
                    event.event_id,
                    UnixNanos::from_millis(1_709_654_400_000),
                    event.ts_init,
                    false,
                    Some(current_id),
                    Some(account_id),
                    None,
                ))
            }
            (_, event) => panic!("Expected {expected}, received {event:?}"),
        };

        assert_eq!(event, expected_event);
        let order = cache.borrow_mut().update_order(&event).unwrap();
        assert_eq!(order.venue_order_id(), Some(current_id));
        assert_eq!(order.quantity(), quantity);
        assert_eq!(order.price(), Some(price));

        if expected == "updated" {
            assert_eq!(
                order.status(),
                if partially_filled {
                    OrderStatus::PartiallyFilled
                } else {
                    OrderStatus::Accepted
                }
            );
        }
    }

    assert!(rx.try_recv().is_err());
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::larger("0.00400000", "51000.00", "0.00300000")]
#[case::same_shape("0.00300000", "50000.00", "0.00100000")]
#[tokio::test]
async fn test_connect_restores_replacement_from_trade(
    #[case] venue_qty: &str,
    #[case] venue_price: &str,
    #[case] fill_qty: &str,
    #[values(false, true)] partially_filled: bool,
) {
    let addr = start_exec_test_server().await;
    let cid = ClientOrderId::from("retained-trade-first");
    let account_id = AccountId::from("BINANCE-001");
    let old_id = VenueOrderId::from("12345677");
    let current_id = VenueOrderId::from("12345678");
    let quantity = Quantity::from(venue_qty);
    let price = Price::from(venue_price);
    let last_qty = Quantity::from(fill_qty);
    let historical_qty = Quantity::from("0.00010000");

    let retained_qty = if partially_filled {
        Quantity::from("0.00050000")
    } else {
        Quantity::from("0.00000000")
    };

    let mut state = WsSetupState::new(WsSetupBehavior::CompleteSetup);
    let mut report: serde_json::Value = serde_json::from_str(include_str!(
        "../../../test_data/spot/user_data_json/execution_report_trade.json"
    ))
    .unwrap();
    report["s"] = json!("BTCUSDT");
    report["c"] = json!(encode_broker_id(&cid, BINANCE_NAUTILUS_SPOT_BROKER_ID));
    report["q"] = json!(venue_qty);
    report["p"] = json!(venue_price);
    report["l"] = json!(fill_qty);
    report["z"] = json!(fill_qty);
    report["L"] = json!(venue_price);
    report["X"] = json!("PARTIALLY_FILLED");
    report["n"] = json!("0.01");
    report["N"] = json!("USDT");
    report["m"] = json!(false);
    state
        .execution_reports
        .extend([report.clone(), report.clone()]);
    report["i"] = json!(12_345_677);
    report["q"] = json!("0.00300000");
    report["p"] = json!("50000.00");
    report["x"] = json!("NEW");
    report["X"] = json!("NEW");
    state.execution_reports.push(report.clone());
    report["x"] = json!("TRADE");
    report["X"] = json!("PARTIALLY_FILLED");
    report["l"] = json!("0.00010000");
    report["z"] = json!((retained_qty + historical_qty).to_string());
    report["L"] = json!("50000.00");
    report["t"] = json!(98_765_433);
    state.execution_reports.push(report.clone());
    report["x"] = json!("CANCELED");
    report["X"] = json!("CANCELED");
    report["C"] = report["c"].clone();
    state.execution_reports.push(report.clone());
    report["i"] = json!(12_345_678);
    report["q"] = json!(venue_qty);
    report["p"] = json!(venue_price);
    state.execution_reports.push(report);
    let ws_addr = start_ws_setup_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client_with_ws_trading(
        format!("http://{addr}"),
        format!("ws://{ws_addr}/ws-api/v3"),
    );
    add_test_account_to_cache(&cache, account_id);
    let order = OrderTestBuilder::new(OrderType::Limit)
        .client_order_id(cid)
        .strategy_id(test_strategy_id())
        .instrument_id(test_instrument_id())
        .quantity(Quantity::from("0.00300000"))
        .price(Price::from("50000.00"))
        .build();
    let accepted = TestOrderEventStubs::accepted(&order, account_id, old_id);
    cache
        .borrow_mut()
        .add_order(order, None, Some(*BINANCE_CLIENT_ID), false)
        .unwrap();
    cache.borrow_mut().update_order(&accepted).unwrap();

    if partially_filled {
        let fill = OrderFilledSpec::builder()
            .strategy_id(test_strategy_id())
            .instrument_id(test_instrument_id())
            .client_order_id(cid)
            .account_id(account_id)
            .venue_order_id(old_id)
            .order_type(OrderType::Limit)
            .trade_id(TradeId::from("4242"))
            .last_qty(retained_qty)
            .last_px(Price::from("50000.00"))
            .build();
        cache
            .borrow_mut()
            .update_order(&OrderEventAny::Filled(fill))
            .unwrap();
    }

    let pending = OrderPendingUpdateSpec::builder()
        .strategy_id(test_strategy_id())
        .instrument_id(test_instrument_id())
        .client_order_id(cid)
        .account_id(account_id)
        .venue_order_id(old_id)
        .build();
    cache
        .borrow_mut()
        .update_order(&OrderEventAny::PendingUpdate(pending))
        .unwrap();
    client.start().unwrap();
    client.connect().await.unwrap();

    for expected in ["updated", "replacement_fill", "historical_fill", "canceled"] {
        let event = recv_until(&mut rx, |event| {
            !matches!(event, ExecutionEvent::Account(_))
        })
        .await;

        let ExecutionEvent::Order(event) = event else {
            panic!("Expected typed {expected}, received {event:?}")
        };

        let expected_event = match (expected, &event) {
            ("updated", OrderEventAny::Updated(event)) => {
                OrderEventAny::Updated(OrderUpdated::new(
                    test_trader_id(),
                    test_strategy_id(),
                    test_instrument_id(),
                    cid,
                    quantity,
                    event.event_id,
                    UnixNanos::from_millis(1_709_654_401_000),
                    event.ts_init,
                    false,
                    Some(current_id),
                    Some(account_id),
                    Some(price),
                    None,
                    None,
                    false,
                ))
            }
            ("replacement_fill", OrderEventAny::Filled(event)) => {
                OrderEventAny::Filled(OrderFilled::new(
                    test_trader_id(),
                    test_strategy_id(),
                    test_instrument_id(),
                    cid,
                    current_id,
                    account_id,
                    TradeId::from("98765432"),
                    OrderSide::Buy,
                    OrderType::Limit,
                    last_qty,
                    price,
                    Currency::USDT(),
                    LiquiditySide::Taker,
                    event.event_id,
                    UnixNanos::from_millis(1_709_654_401_000),
                    event.ts_init,
                    false,
                    None,
                    Some(Money::from("0.01 USDT")),
                    None,
                ))
            }
            ("historical_fill", OrderEventAny::Filled(event)) => {
                OrderEventAny::Filled(OrderFilled::new(
                    test_trader_id(),
                    test_strategy_id(),
                    test_instrument_id(),
                    cid,
                    old_id,
                    account_id,
                    TradeId::from("98765433"),
                    OrderSide::Buy,
                    OrderType::Limit,
                    historical_qty,
                    Price::from("50000.00"),
                    Currency::USDT(),
                    LiquiditySide::Taker,
                    event.event_id,
                    UnixNanos::from_millis(1_709_654_401_000),
                    event.ts_init,
                    false,
                    None,
                    Some(Money::from("0.01 USDT")),
                    None,
                ))
            }
            ("canceled", OrderEventAny::Canceled(event)) => {
                OrderEventAny::Canceled(OrderCanceled::new(
                    test_trader_id(),
                    test_strategy_id(),
                    test_instrument_id(),
                    cid,
                    event.event_id,
                    UnixNanos::from_millis(1_709_654_401_000),
                    event.ts_init,
                    false,
                    Some(current_id),
                    Some(account_id),
                    None,
                ))
            }
            (_, event) => panic!("Expected {expected}, received {event:?}"),
        };

        assert_eq!(event, expected_event);
        let order = cache.borrow_mut().update_order(&event).unwrap();

        let expected_filled = match expected {
            "updated" => retained_qty,
            "replacement_fill" => retained_qty + last_qty,
            _ => retained_qty + last_qty + historical_qty,
        };

        let expected_status = match expected {
            "updated" if !partially_filled => OrderStatus::Accepted,
            "canceled" => OrderStatus::Canceled,
            _ => OrderStatus::PartiallyFilled,
        };

        assert_eq!(order.venue_order_id(), Some(current_id));
        assert_eq!(order.quantity(), quantity);
        assert_eq!(order.price(), Some(price));
        assert_eq!(order.filled_qty(), expected_filled);
        assert_eq!(order.status(), expected_status);
    }

    assert!(rx.try_recv().is_err());
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::equal_amount("10.00000000")]
#[case::different_amount("11.00000000")]
#[tokio::test]
async fn test_connect_restores_quote_qty_normalization(#[case] quote_qty: &str) {
    let addr = start_exec_test_server().await;
    let cid = ClientOrderId::from("retained-quote");
    let account_id = AccountId::from("BINANCE-001");
    let venue_order_id = VenueOrderId::from("12345678");
    let quantity = Quantity::from("10.00000000");
    let mut state = WsSetupState::new(WsSetupBehavior::CompleteSetup);
    let mut report: serde_json::Value = serde_json::from_str(include_str!(
        "../../../test_data/spot/user_data_json/execution_report_trade.json"
    ))
    .unwrap();
    report["s"] = json!("BTCUSDT");
    report["c"] = json!(encode_broker_id(&cid, BINANCE_NAUTILUS_SPOT_BROKER_ID));
    report["o"] = json!("MARKET");
    report["q"] = json!("10.00000000");
    report["p"] = json!("0.00000000");
    report["l"] = json!("10.00000000");
    report["z"] = json!("10.00000000");
    report["L"] = json!("1.00000000");
    report["n"] = json!("0.01000000");
    report["N"] = json!("USDT");
    report["m"] = json!(false);
    state.execution_reports.push(report);
    let ws_addr = start_ws_setup_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client_with_ws_trading(
        format!("http://{addr}"),
        format!("ws://{ws_addr}/ws-api/v3"),
    );
    add_test_account_to_cache(&cache, account_id);
    let order = OrderTestBuilder::new(OrderType::Market)
        .client_order_id(cid)
        .strategy_id(test_strategy_id())
        .instrument_id(test_instrument_id())
        .quantity(Quantity::from(quote_qty))
        .quote_quantity(true)
        .build();
    let accepted = TestOrderEventStubs::accepted(&order, account_id, venue_order_id);
    cache
        .borrow_mut()
        .add_order(order, None, Some(*BINANCE_CLIENT_ID), false)
        .unwrap();
    cache.borrow_mut().update_order(&accepted).unwrap();
    client.start().unwrap();
    client.connect().await.unwrap();

    let event = recv_until(&mut rx, |event| {
        !matches!(event, ExecutionEvent::Account(_))
    })
    .await;

    let ExecutionEvent::Order(OrderEventAny::Updated(event)) = event else {
        panic!("Expected quote-to-base update, received {event:?}")
    };

    let expected = OrderUpdated::new(
        test_trader_id(),
        test_strategy_id(),
        test_instrument_id(),
        cid,
        quantity,
        event.event_id,
        UnixNanos::from_millis(1_709_654_401_000),
        event.ts_init,
        false,
        Some(venue_order_id),
        Some(account_id),
        None,
        None,
        None,
        false,
    );
    assert_eq!(event, expected);
    let normalized = cache
        .borrow_mut()
        .update_order(&OrderEventAny::Updated(event))
        .unwrap();
    assert_eq!(normalized.quantity(), quantity);
    assert!(!normalized.is_quote_quantity());

    let event = recv_until(&mut rx, |event| {
        !matches!(event, ExecutionEvent::Account(_))
    })
    .await;

    let ExecutionEvent::Order(OrderEventAny::Filled(event)) = event else {
        panic!("Expected retained fill, received {event:?}")
    };

    let expected = OrderFilled::new(
        test_trader_id(),
        test_strategy_id(),
        test_instrument_id(),
        cid,
        venue_order_id,
        account_id,
        TradeId::from("98765432"),
        OrderSide::Buy,
        OrderType::Market,
        quantity,
        Price::from("1.00"),
        Currency::USDT(),
        LiquiditySide::Taker,
        event.event_id,
        UnixNanos::from_millis(1_709_654_401_000),
        event.ts_init,
        false,
        None,
        Some(Money::from("0.01 USDT")),
        None,
    );
    assert_eq!(event, expected);
    let filled = cache
        .borrow_mut()
        .update_order(&OrderEventAny::Filled(event))
        .unwrap();
    assert_eq!(filled.status(), OrderStatus::Filled);
    assert_eq!(filled.filled_qty(), quantity);
    assert!(!filled.is_quote_quantity());
    assert!(rx.try_recv().is_err());
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_client_creation() {
    let addr = start_exec_test_server().await;
    let base_url = format!("http://{addr}");

    let (client, _rx, _cache) = create_test_execution_client(base_url);

    assert_eq!(client.client_id(), *BINANCE_CLIENT_ID);
    assert_eq!(client.venue(), *BINANCE_VENUE);
    assert_eq!(client.oms_type(), OmsType::Hedging);
    assert!(!client.is_connected());
}

#[rstest]
#[tokio::test]
async fn test_connect_loads_instruments_and_account() {
    let addr = start_exec_test_server().await;
    let base_url = format!("http://{addr}");

    let (mut client, _rx, cache) = create_test_execution_client(base_url);

    // Pre-populate cache with account (simulates what runner does)
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.connect().await.unwrap();

    assert!(client.is_connected());
}

#[rstest]
#[case::linked("12345", true)]
#[case::unlinked("67890", false)]
#[tokio::test]
async fn test_generate_mass_status_uses_execution_instrument_for_retained_order(
    #[case] venue_order_id: &str,
    #[case] reports_complete: bool,
) {
    let (addr, captured_queries) =
        start_exec_test_server_with_fill_fixture(FillFixtureMode::Stable).await;
    let base_url = format!("http://{addr}");

    let (mut client, _rx, cache) = create_test_execution_client(base_url);
    let account_id = AccountId::from("BINANCE-001");
    add_test_account_to_cache(&cache, account_id);
    add_open_order_to_cache(
        &cache,
        test_instrument_id(),
        ClientOrderId::new("retained-spot-order"),
        account_id,
        VenueOrderId::from(venue_order_id),
    );

    let futures_instrument = crypto_perpetual_ethusdt();
    let futures_instrument_id = futures_instrument.id;
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CryptoPerpetual(futures_instrument))
        .unwrap();
    add_open_order_to_cache(
        &cache,
        futures_instrument_id,
        ClientOrderId::new("retained-futures-order"),
        account_id,
        VenueOrderId::from("12346"),
    );

    client.start().unwrap();
    client.connect().await.unwrap();

    assert!(cache.borrow().instrument(&test_instrument_id()).is_none());

    let mass_status = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();
    let fill_reports: Vec<_> = mass_status.fill_reports().into_values().flatten().collect();

    assert_eq!(mass_status.reports_complete(), reports_complete);
    assert!(mass_status.order_reports().is_empty());
    assert_eq!(fill_reports.len(), 1);
    assert_eq!(fill_reports[0].instrument_id, test_instrument_id());
    assert_eq!(fill_reports[0].trade_id, TradeId::new("98765432"));
    let queries = captured_queries.lock();
    assert_eq!(queries.len(), 1);
    assert_eq!(
        queries[0].query.get("symbol").map(String::as_str),
        Some("BTCUSDT")
    );
}

#[rstest]
#[case::explicit_scope(false, 0)]
#[case::load_all(true, 1)]
#[tokio::test]
async fn test_mass_status_respects_explicit_instrument_scope(
    #[case] load_all: bool,
    #[case] expected_orders: usize,
) {
    let (addr, captured_queries) =
        start_exec_test_server_with_fill_fixture(FillFixtureMode::StableWithOpenOrder).await;
    let config = BinanceExecutionClientConfig {
        account_id: AccountId::from("BINANCE-001"),
        base_url_http: Some(format!("http://{addr}")),
        base_url_ws_trading: Some(format!("ws://{addr}/ws-api/v3")),
        api_key: Some("test_api_key".into()),
        api_secret: Some("test_api_secret".into()),
        instrument_provider: BinanceInstrumentProviderConfig {
            load_all,
            load_ids: Some(vec!["ETHUSDT.BINANCE".to_string()]),
            ..Default::default()
        },
        ..Default::default()
    };
    let (mut client, _rx, cache) = create_test_execution_client_from_config(config);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let mass_status = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();

    assert_eq!(mass_status.order_reports().len(), expected_orders);
    assert_eq!(mass_status.fill_reports().len(), expected_orders);
    assert_eq!(captured_queries.lock().len(), expected_orders);
    assert!(mass_status.reports_complete());
}

#[rstest]
#[tokio::test]
async fn test_single_order_probe_rejects_excluded_instrument() {
    let config = BinanceExecutionClientConfig {
        api_key: Some("test_api_key".into()),
        api_secret: Some("test_api_secret".into()),
        instrument_provider: BinanceInstrumentProviderConfig {
            load_all: false,
            load_ids: Some(vec!["ETHUSDT.BINANCE".to_string()]),
            ..Default::default()
        },
        ..Default::default()
    };
    let (client, _rx, _cache) = create_test_execution_client_from_config(config);
    let cmd = GenerateOrderStatusReportBuilder::default()
        .ts_init(UnixNanos::default())
        .instrument_id(Some(test_instrument_id()))
        .client_order_id(Some(ClientOrderId::new("excluded-spot-order")))
        .venue_order_id(Some(VenueOrderId::new("98765")))
        .build()
        .unwrap();

    assert!(!client.supports_order_status_query(test_instrument_id()));
    assert!(client.supports_order_status_query(InstrumentId::from("ETHUSDT.BINANCE")));
    let inline = client.generate_order_status_report(&cmd).await;
    let task = client.generate_order_status_report_task(&cmd).unwrap();
    let worker = run_report_task(task).await;

    assert_eq!(
        inline.unwrap_err().to_string(),
        "Cannot query Binance Spot order for excluded instrument BTCUSDT.BINANCE"
    );
    assert_eq!(
        worker.unwrap_err().to_string(),
        "Cannot query Binance Spot order for excluded instrument BTCUSDT.BINANCE"
    );
}

#[rstest]
#[case::claim(0, false, Some(1))]
#[case::provider_ids(1, false, Some(1))]
#[case::provider_filter(2, false, Some(1))]
#[case::paged(0, true, Some(1))]
#[case::multiple_windows(0, true, Some(2 * 24 * 60 + 1))]
#[case::unbounded(0, true, None)]
#[tokio::test]
async fn test_generate_mass_status_restores_completed_seed_from_claimed_instrument(
    #[case] scope: u8,
    #[case] paged: bool,
    #[case] lookback: Option<u64>,
) {
    let mode = if paged {
        FillFixtureMode::CompletedPaged
    } else {
        FillFixtureMode::Completed
    };

    let (addr, captured_queries) = start_exec_test_server_with_fill_fixture(mode).await;

    let provider = match scope {
        1 => BinanceInstrumentProviderConfig {
            load_all: false,
            load_ids: Some(vec!["BTCUSDT.BINANCE".to_string()]),
            ..Default::default()
        },
        2 => BinanceInstrumentProviderConfig {
            load_all: true,
            filters: HashMap::from([("symbols".to_string(), json!(["BTCUSDT"]))]),
            ..Default::default()
        },
        _ => BinanceInstrumentProviderConfig::default(),
    };

    let config = BinanceExecutionClientConfig {
        account_id: AccountId::from("BINANCE-001"),
        base_url_http: Some(format!("http://{addr}")),
        base_url_ws_trading: Some(format!("ws://{addr}/ws-api/v3")),
        api_key: Some("test_api_key".into()),
        api_secret: Some("test_api_secret".into()),
        instrument_provider: provider,
        ..Default::default()
    };

    let (mut client, _rx, cache) = create_test_execution_client_from_config(config);
    let account_id = AccountId::from("BINANCE-001");
    let instrument_id = test_instrument_id();
    add_test_account_to_cache(&cache, account_id);
    if scope == 0 {
        cache
            .borrow_mut()
            .register_external_order_claims(test_strategy_id(), &[instrument_id])
            .unwrap();
    }

    client.start().unwrap();
    client.connect().await.unwrap();

    let mass_status = client
        .generate_mass_status(lookback)
        .await
        .unwrap()
        .unwrap();
    let orders = mass_status.order_reports();
    let fills = mass_status.fill_reports();
    let order = &orders[&VenueOrderId::from("12345")];
    let fill = &fills[&order.venue_order_id][0];

    assert_eq!(orders.len(), if paged { 1_001 } else { 1 });
    assert_eq!(order.account_id, account_id);
    assert_eq!(order.instrument_id, instrument_id);
    assert_eq!(
        order.client_order_id,
        Some(ClientOrderId::from(SEED_CLIENT_ORDER_ID))
    );
    assert_eq!(order.order_side, Some(OrderSide::Buy));
    assert_eq!(order.order_type, OrderType::Limit);
    assert_eq!(order.time_in_force, TimeInForce::Gtc);
    assert_eq!(order.order_status, OrderStatus::Filled);
    assert_eq!(order.quantity.as_decimal(), rust_decimal_macros::dec!(0.1));
    assert_eq!(order.filled_qty, order.quantity);
    assert_eq!(
        order.price.unwrap().as_decimal(),
        rust_decimal_macros::dec!(1000)
    );
    assert_eq!(order.avg_px, Some(rust_decimal_macros::dec!(1000)));
    assert_eq!(fills.len(), 1);
    assert_eq!(fills[&order.venue_order_id].len(), 1);
    assert_eq!(fill.account_id, account_id);
    assert_eq!(fill.instrument_id, instrument_id);
    assert_eq!(fill.trade_id, TradeId::from("98765432"));
    assert_eq!(fill.order_side, OrderSide::Buy);
    assert_eq!(fill.last_qty, order.filled_qty);
    assert_eq!(fill.last_px, order.price.unwrap());
    assert_eq!(fill.commission, Money::from("0.00100000 BNB"));
    assert_eq!(fill.liquidity_side, LiquiditySide::Taker);
    assert!(mass_status.position_reports().is_empty());
    assert!(mass_status.reports_complete());

    if paged {
        let queries = captured_queries.lock();
        let history: Vec<_> = queries
            .iter()
            .filter(|query| query.path == "allOrders")
            .collect();

        let window_count = if lookback == Some(2 * 24 * 60 + 1) {
            3
        } else {
            1
        };

        assert_eq!(history.len(), window_count + 1);
        let page = history[window_count];
        assert_eq!(
            history[0].query.get("orderId").map(String::as_str),
            lookback.is_none().then_some("0")
        );
        assert_eq!(page.query["orderId"], "1001");
        assert_eq!(
            history[0].query.contains_key("startTime"),
            lookback.is_some()
        );
        assert_eq!(history[0].query.contains_key("endTime"), lookback.is_some());
        assert!(!page.query.contains_key("startTime"));
        assert!(!page.query.contains_key("endTime"));
        assert_eq!(page.query["limit"], "1000");

        for (index, window) in history[..window_count].iter().enumerate() {
            assert_eq!(window.query["limit"], "1000");

            if index + 1 < window_count {
                let start: i64 = window.query["startTime"].parse().unwrap();
                let end: i64 = window.query["endTime"].parse().unwrap();
                assert_eq!(end - start, 86_400_000 - 1);
                assert_eq!(history[index + 1].query["startTime"], (end + 1).to_string());
            }
        }
    }

    assert!(
        cache
            .borrow()
            .orders(None, None, None, None, None)
            .is_empty()
    );
}

#[rstest]
#[case::bounded(Some(1))]
#[case::unbounded(None)]
#[tokio::test]
async fn test_startup_reconciliation_without_saved_spot_ownership(#[case] lookback: Option<u64>) {
    let (addr, _) = start_exec_test_server_with_fill_fixture(FillFixtureMode::Completed).await;
    let (mut client, _rx, cache) = create_test_execution_client(format!("http://{addr}"));
    let account_id = AccountId::from("BINANCE-001");
    add_test_account_to_cache(&cache, account_id);
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(currency_pair_btcusdt()))
        .unwrap();
    cache
        .borrow_mut()
        .register_external_order_claims(test_strategy_id(), &[test_instrument_id()])
        .unwrap();
    client.start().unwrap();
    client.connect().await.unwrap();
    let status = client
        .generate_mass_status(lookback)
        .await
        .unwrap()
        .unwrap();
    let (mut manager, engine) =
        super::super::execution_reconciliation(cache.clone(), test_trader_id(), Box::new(client));

    let first = manager.reconcile_execution_mass_status(&status, &engine);
    let replay = manager.reconcile_execution_mass_status(&status, &engine);
    let cache = cache.borrow();
    let order = cache
        .order(&ClientOrderId::from(SEED_CLIENT_ORDER_ID))
        .unwrap();

    assert_eq!(first.external_orders.len(), 1);
    assert!(replay.events.is_empty());
    assert_eq!(cache.orders(None, None, None, None, None).len(), 1);
    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(
        order.filled_qty().as_decimal(),
        rust_decimal_macros::dec!(0.1)
    );
    assert_eq!(order.trade_ids(), vec![&TradeId::from("98765432")]);
    assert!(cache.positions(None, None, None, None, None).is_empty());
    assert_eq!(
        cache.account(&account_id).unwrap().balances_total()[&Currency::BTC()],
        Money::from("1 BTC")
    );
}

#[rstest]
#[case("quotes", "USDT")]
#[case("bases", "BTC")]
#[tokio::test]
async fn test_broad_provider_filters_do_not_scan_spot_history(
    #[case] filter: &str,
    #[case] value: &str,
) {
    let (addr, captured) =
        start_exec_test_server_with_fill_fixture(FillFixtureMode::Completed).await;

    let config = BinanceExecutionClientConfig {
        account_id: AccountId::from("BINANCE-001"),
        base_url_http: Some(format!("http://{addr}")),
        base_url_ws_trading: Some(format!("ws://{addr}/ws-api/v3")),
        api_key: Some("test_api_key".into()),
        api_secret: Some("test_api_secret".into()),
        instrument_provider: BinanceInstrumentProviderConfig {
            filters: HashMap::from([(filter.to_string(), json!([value]))]),
            ..Default::default()
        },
        ..Default::default()
    };

    let (mut client, _rx, cache) = create_test_execution_client_from_config(config);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let status = client.generate_mass_status(Some(1)).await.unwrap().unwrap();

    assert!(status.order_reports().is_empty());
    assert!(status.fill_reports().is_empty());
    assert!(status.reports_complete());
    assert!(captured.lock().is_empty());
}

#[rstest]
#[tokio::test]
async fn test_mass_status_history_failure_preserves_open_orders_and_fills() {
    let (addr, _) = start_exec_test_server_with_fill_fixture(FillFixtureMode::HistoryFailure).await;
    let (mut client, _rx, cache) = create_test_execution_client(format!("http://{addr}"));
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let status = client.generate_mass_status(Some(1)).await.unwrap().unwrap();
    let orders = status.order_reports();
    let fills = status.fill_reports();

    assert!(!status.reports_complete());
    assert_eq!(orders.len(), 1);
    assert_eq!(
        orders[&VenueOrderId::from("12345")].client_order_id,
        Some(ClientOrderId::from("venue-open-order"))
    );
    assert_eq!(fills.len(), 1);
    assert_eq!(
        fills[&VenueOrderId::from("12345")][0].trade_id,
        TradeId::from("98765432")
    );
}

#[rstest]
#[case::bounded(Some(1), false)]
#[case::unbounded(None, false)]
#[case::stale_bounded(Some(1), true)]
#[case::stale_unbounded(None, true)]
#[tokio::test]
async fn test_startup_reconciliation_preserves_restored_spot_ownership(
    #[case] lookback: Option<u64>,
    #[case] stale: bool,
) {
    let (addr, _) = start_exec_test_server_with_fill_fixture(FillFixtureMode::Completed).await;
    let (client, _rx, cache) = create_test_execution_client(format!("http://{addr}"));
    let client: Box<dyn ExecutionClient> = Box::new(client);

    #[cfg(feature = "python")]
    let client = {
        drop(client);
        super::super::python::create_execution_client(
            BinanceProductType::Spot,
            &format!("http://{addr}"),
            &format!("ws://{addr}/ws-api/v3"),
            cache.clone(),
        )
    };

    let mut client = client;
    let account_id = AccountId::from("BINANCE-001");
    let client_order_id = ClientOrderId::from(SEED_CLIENT_ORDER_ID);
    let venue_order_id = VenueOrderId::from("12345");
    let position_id = PositionId::from("SAVED-SPOT-POSITION");
    let instrument = InstrumentAny::CurrencyPair(currency_pair_btcusdt());
    let instrument_id = instrument.id();

    let accepted_order = |client_order_id, venue_order_id, quantity| {
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(test_trader_id())
            .strategy_id(test_strategy_id())
            .instrument_id(instrument_id)
            .client_order_id(client_order_id)
            .side(OrderSide::Buy)
            .quantity(quantity)
            .price(Price::from("1000.00"))
            .build();
        let accepted = TestOrderEventStubs::accepted(&order, account_id, venue_order_id);
        order.apply(accepted).unwrap();
        order
    };

    let saved_client_order_id = if stale {
        ClientOrderId::from("prior-owned-order")
    } else {
        client_order_id
    };

    let saved_venue_order_id = if stale {
        VenueOrderId::from("12344")
    } else {
        venue_order_id
    };

    let saved_qty = Quantity::from(if stale { "0.050000" } else { "0.100000" });
    let mut order = accepted_order(saved_client_order_id, saved_venue_order_id, saved_qty);

    let fill = OrderFilledSpec::builder()
        .trader_id(test_trader_id())
        .strategy_id(test_strategy_id())
        .instrument_id(instrument_id)
        .client_order_id(saved_client_order_id)
        .venue_order_id(saved_venue_order_id)
        .account_id(account_id)
        .trade_id(TradeId::from(if stale { "98765431" } else { "98765432" }))
        .order_type(OrderType::Limit)
        .last_qty(saved_qty)
        .last_px(Price::from("1000.00"))
        .currency(Currency::USDT())
        .position_id(position_id)
        .commission(Money::from("0.001 BNB"))
        .build();
    order.apply(OrderEventAny::Filled(fill.clone())).unwrap();
    let position = Position::new(&instrument, fill);
    let saved_position = serde_json::to_vec(&position).unwrap();
    let mut orders = vec![order];
    if stale {
        orders.push(accepted_order(
            client_order_id,
            venue_order_id,
            Quantity::from("0.100000"),
        ));
    }

    add_test_account_to_cache(&cache, account_id);
    {
        let mut cache = cache.borrow_mut();
        cache.add_instrument(instrument).unwrap();

        for order in orders {
            let saved_order = serde_json::to_vec(&order).unwrap();
            let restored_order = serde_json::from_slice(&saved_order).unwrap();
            cache
                .add_order(
                    restored_order,
                    Some(position_id),
                    Some(*BINANCE_CLIENT_ID),
                    false,
                )
                .unwrap();
        }

        let restored_position = serde_json::from_slice(&saved_position).unwrap();
        cache
            .add_position(&restored_position, OmsType::Hedging)
            .unwrap();
        cache
            .register_external_order_claims(test_strategy_id(), &[instrument_id])
            .unwrap();
    }

    let account_before = cache
        .borrow()
        .account(&account_id)
        .unwrap()
        .balances_total();
    client.start().unwrap();
    client.connect().await.unwrap();
    let status = client
        .generate_mass_status(lookback)
        .await
        .unwrap()
        .unwrap();
    let (mut manager, engine) =
        super::super::execution_reconciliation(cache.clone(), test_trader_id(), client);

    let result = manager.reconcile_execution_mass_status(&status, &engine);
    let replay = manager.reconcile_execution_mass_status(&status, &engine);
    let cache = cache.borrow();
    let restored = cache.position(&position_id).unwrap();

    assert!(result.unresolved_positions.is_empty());
    assert!(replay.events.is_empty());
    assert_eq!(
        cache.orders(None, None, None, None, None).len(),
        if stale { 2 } else { 1 }
    );
    assert_eq!(
        cache.order(&client_order_id).unwrap().status(),
        OrderStatus::Filled
    );
    assert_eq!(
        cache.order(&client_order_id).unwrap().filled_qty(),
        Quantity::from("0.100000")
    );
    assert_eq!(cache.positions_open(None, None, None, None, None).len(), 1);
    assert_eq!(serde_json::to_vec(&*restored).unwrap(), saved_position);
    assert_eq!(
        cache.account(&account_id).unwrap().balances_total(),
        account_before
    );
    assert_eq!(account_before[&Currency::BTC()], Money::from("1 BTC"));
    assert_eq!(restored.strategy_id, test_strategy_id());
    assert_eq!(restored.quantity, saved_qty);
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_discovers_fill_instrument_from_venue_order() {
    let (addr, captured_queries) =
        start_exec_test_server_with_fill_fixture(FillFixtureMode::StableWithOpenOrder).await;
    let base_url = format!("http://{addr}");

    let (mut client, _rx, cache) = create_test_execution_client(base_url);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let mass_status = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();
    let fill_reports: Vec<_> = mass_status.fill_reports().into_values().flatten().collect();

    assert_eq!(fill_reports.len(), 1);
    assert_eq!(fill_reports[0].trade_id, TradeId::new("98765432"));
    assert_eq!(captured_queries.lock().len(), 1);
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_propagates_invalid_fill_response() {
    let (addr, _captured_queries) =
        start_exec_test_server_with_fill_fixture(FillFixtureMode::Invalid).await;
    let base_url = format!("http://{addr}");

    let (mut client, _rx, cache) = create_test_execution_client(base_url);
    let account_id = AccountId::from("BINANCE-001");
    add_test_account_to_cache(&cache, account_id);
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(currency_pair_btcusdt()))
        .unwrap();
    add_open_order_to_cache(
        &cache,
        test_instrument_id(),
        ClientOrderId::new("invalid-fill-order"),
        account_id,
        VenueOrderId::from("12345"),
    );
    client.start().unwrap();
    client.connect().await.unwrap();

    let error = client.generate_mass_status(Some(60)).await.unwrap_err();

    assert!(error.to_string().contains("SBE decode error"));
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_rejects_overflowing_lookback() {
    let addr = start_exec_test_server().await;
    let base_url = format!("http://{addr}");
    let (client, _rx, _cache) = create_test_execution_client(base_url);

    let error = client
        .generate_mass_status(Some(307_445_735))
        .await
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "duration 307445735 minutes exceeds the nanosecond range"
    );
}

#[rstest]
#[tokio::test]
async fn test_spot_order_report_tasks_match_inline() {
    let (addr, _) =
        start_exec_test_server_with_fill_fixture(FillFixtureMode::StableWithOpenOrder).await;
    let (mut client, _rx, cache) = create_test_execution_client(format!("http://{addr}"));
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let single = GenerateOrderStatusReportBuilder::default()
        .ts_init(UnixNanos::default())
        .instrument_id(Some(test_instrument_id()))
        .venue_order_id(Some(VenueOrderId::new("12345")))
        .build()
        .unwrap();
    let inline = client
        .generate_order_status_report(&single)
        .await
        .unwrap()
        .unwrap();
    let task = client.generate_order_status_report_task(&single).unwrap();
    let mut worker = run_report_task(task).await.unwrap().unwrap();

    assert_eq!(inline.venue_order_id, VenueOrderId::new("12345"));
    worker.report_id = inline.report_id;
    worker.ts_init = inline.ts_init;
    assert_eq!(worker, inline);

    let open = GenerateOrderStatusReports::new(
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        true,
        Some(test_instrument_id()),
        None,
        None,
        None,
        None,
    );

    let inline = client.generate_order_status_reports(&open).await.unwrap();
    let task = client.generate_order_status_reports_task(&open).unwrap();
    let mut worker = run_report_task(task).await.unwrap();

    assert_eq!(inline.len(), 1);
    assert_eq!(inline[0].venue_order_id, VenueOrderId::new("12345"));

    for (actual, expected) in worker.iter_mut().zip(&inline) {
        actual.report_id = expected.report_id;
        actual.ts_init = expected.ts_init;
    }

    assert_eq!(worker, inline);
}

#[rstest]
#[tokio::test]
async fn test_generate_fill_reports_uses_supported_order_cursor_query() {
    let (addr, captured_queries) =
        start_exec_test_server_with_fill_fixture(FillFixtureMode::Paginated).await;
    let base_url = format!("http://{addr}");

    let (mut client, _rx, cache) = create_test_execution_client(base_url);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let now_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64;
    let command = GenerateFillReports::new(
        nautilus_core::UUID4::new(),
        UnixNanos::from(now_ns),
        Some(test_instrument_id()),
        Some(VenueOrderId::from("12345")),
        Some(UnixNanos::from(now_ns - 60_000_000_000)),
        Some(UnixNanos::from(now_ns)),
        None,
        None,
    );

    let reports = client.generate_fill_reports(command.clone()).await.unwrap();
    let task = client.generate_fill_reports_task(&command).unwrap();
    let mut worker = run_report_task(task).await.unwrap();
    let queries = captured_queries.lock();

    assert_eq!(reports.len(), 1_001);
    assert_eq!(reports[997].trade_id, TradeId::new("998"));
    assert_eq!(reports[998].trade_id, TradeId::new("999"));
    assert_eq!(reports[999].trade_id, TradeId::new("1000"));
    assert_eq!(reports[1_000].trade_id, TradeId::new("1001"));

    for (actual, expected) in worker.iter_mut().zip(&reports) {
        actual.report_id = expected.report_id;
        actual.ts_init = expected.ts_init;
    }

    assert_eq!(worker, reports);
    assert_eq!(queries.len(), 4);

    for (inline, task) in queries[..2].iter().zip(&queries[2..]) {
        assert_eq!(inline.query.get("orderId"), task.query.get("orderId"));
        assert_eq!(inline.query.get("fromId"), task.query.get("fromId"));
        assert_eq!(inline.query.get("startTime"), task.query.get("startTime"));
        assert_eq!(inline.query.get("endTime"), task.query.get("endTime"));
    }

    assert_eq!(
        queries[0].query.get("orderId").map(String::as_str),
        Some("12345")
    );
    assert_eq!(
        queries[0].query.get("fromId").map(String::as_str),
        Some("0")
    );
    assert!(!queries[0].query.contains_key("startTime"));
    assert!(!queries[0].query.contains_key("endTime"));
    assert_eq!(
        queries[1].query.get("fromId").map(String::as_str),
        Some("1001")
    );
}

#[rstest]
#[tokio::test]
async fn test_generate_fill_reports_rejects_reversed_time_range() {
    let (addr, captured_queries) =
        start_exec_test_server_with_fill_fixture(FillFixtureMode::Stable).await;
    let base_url = format!("http://{addr}");

    let (mut client, _rx, cache) = create_test_execution_client(base_url);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let now_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64;
    let command = GenerateFillReports::new(
        nautilus_core::UUID4::new(),
        UnixNanos::from(now_ns),
        Some(test_instrument_id()),
        None,
        Some(UnixNanos::from(now_ns)),
        Some(UnixNanos::from(now_ns - 1_000_000)),
        None,
        None,
    );

    let inline = client
        .generate_fill_reports(command.clone())
        .await
        .unwrap_err();
    let task = client.generate_fill_reports_task(&command).unwrap();
    let worker = run_report_task(task).await.unwrap_err();

    assert_eq!(
        inline.to_string(),
        "fill report start time must not exceed end time"
    );
    assert_eq!(worker.to_string(), inline.to_string());
    assert!(captured_queries.lock().is_empty());
}

#[rstest]
#[case(Some(60), false, FillFixtureMode::Paginated, 1_001)]
#[case(None, true, FillFixtureMode::Paginated, 1_001)]
#[case(Some(60), false, FillFixtureMode::PaginatedWithWindowSpill, 1_000)]
#[tokio::test]
async fn test_generate_mass_status_paginates_fill_reports(
    #[case] lookback_mins: Option<u64>,
    #[case] maximum_history: bool,
    #[case] fixture_mode: FillFixtureMode,
    #[case] expected_reports: usize,
) {
    let (addr, captured_queries) = start_exec_test_server_with_fill_fixture(fixture_mode).await;
    let base_url = format!("http://{addr}");

    let (mut client, _rx, cache) = create_test_execution_client(base_url);
    let account_id = AccountId::from("BINANCE-001");
    add_test_account_to_cache(&cache, account_id);
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(currency_pair_btcusdt()))
        .unwrap();
    add_open_order_to_cache(
        &cache,
        test_instrument_id(),
        ClientOrderId::new("paginated-fill-order"),
        account_id,
        VenueOrderId::from("12345"),
    );
    client.start().unwrap();
    client.connect().await.unwrap();

    let mass_status = client
        .generate_mass_status(lookback_mins)
        .await
        .unwrap()
        .unwrap();
    let fill_reports: Vec<_> = mass_status.fill_reports().into_values().flatten().collect();
    let queries = captured_queries.lock();

    assert_eq!(
        mass_status.lookback_start(),
        Some(lookback_mins.map_or_default(|mins| UnixNanos::from(
            mass_status.ts_init.as_u64() - mins * 60_000_000_000
        ))),
    );
    assert!(mass_status.reports_complete());
    assert_eq!(fill_reports.len(), expected_reports);
    assert_eq!(fill_reports.first().unwrap().trade_id, TradeId::new("1"));
    assert_eq!(
        fill_reports.last().unwrap().trade_id,
        TradeId::new(expected_reports.to_string())
    );
    assert_eq!(queries.len(), 2);
    assert_eq!(
        queries[0].query.get("limit").map(String::as_str),
        Some("1000")
    );

    if maximum_history {
        assert_eq!(
            queries[0].query.get("fromId").map(String::as_str),
            Some("0")
        );
        assert!(!queries[0].query.contains_key("startTime"));
        assert!(!queries[0].query.contains_key("endTime"));
    } else {
        assert!(queries[0].query.contains_key("startTime"));
        assert_eq!(
            queries[0].query.get("endTime"),
            Some(&(mass_status.ts_init.as_u64() / 1_000_000).to_string()),
        );
    }
    assert_eq!(
        queries[1].query.get("fromId").map(String::as_str),
        Some("1001")
    );
    assert!(!queries[1].query.contains_key("startTime"));
    assert!(!queries[1].query.contains_key("endTime"));
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_splits_fill_lookback_into_supported_windows() {
    let (addr, captured_queries) =
        start_exec_test_server_with_fill_fixture(FillFixtureMode::Empty).await;
    let base_url = format!("http://{addr}");

    let (mut client, _rx, cache) = create_test_execution_client(base_url);
    let account_id = AccountId::from("BINANCE-001");
    add_test_account_to_cache(&cache, account_id);
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(currency_pair_btcusdt()))
        .unwrap();
    add_open_order_to_cache(
        &cache,
        test_instrument_id(),
        ClientOrderId::new("windowed-fill-order"),
        account_id,
        VenueOrderId::from("12345"),
    );
    client.start().unwrap();
    client.connect().await.unwrap();

    let mass_status = client
        .generate_mass_status(Some(25 * 60))
        .await
        .unwrap()
        .unwrap();
    let queries = captured_queries.lock();
    let first_start = queries[0].query["startTime"].parse::<i64>().unwrap();
    let first_end = queries[0].query["endTime"].parse::<i64>().unwrap();
    let second_start = queries[1].query["startTime"].parse::<i64>().unwrap();

    assert_eq!(
        mass_status.fill_reports().into_values().flatten().count(),
        0
    );
    assert_eq!(queries.len(), 2);
    assert_eq!(first_end - first_start, 24 * 60 * 60 * 1_000);
    assert_eq!(second_start, first_end + 1);
}

#[rstest]
#[tokio::test]
async fn test_ws_trading_success_routes_orders_over_ws() {
    let (http_addr, request_count) =
        start_exec_test_server_with_command_responses(CommandResponses::default()).await;
    let (ws_addr, ws_state) = start_ws_setup_test_server(WsSetupBehavior::CompleteSetup).await;
    let base_url_http = format!("http://{http_addr}");
    let base_url_ws_trading = format!("ws://{ws_addr}/ws-api/v3");

    let (mut client, _rx, cache) =
        create_test_execution_client_with_ws_trading(base_url_http, base_url_ws_trading);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.start().unwrap();
    client.connect().await.unwrap();
    assert!(client.is_connected());

    let client_order_id = ClientOrderId::new("ws-setup-success-test-001");
    let order_any = add_limit_order_to_cache(&cache, client_order_id);

    client
        .submit_order(submit_order_command(&order_any))
        .unwrap();

    wait_for_ws_method(&ws_state, "order.place").await;

    assert_eq!(request_count.load(Ordering::Relaxed), 0);
    assert_eq!(
        ws_state.received_methods().await,
        ["session.logon", "userDataStream.subscribe", "order.place"]
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>()
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_ws_trading_connect_retry_succeeds_after_setup_failure() {
    let (http_addr, request_count) =
        start_exec_test_server_with_command_responses(CommandResponses::default()).await;
    let (ws_addr, ws_state) =
        start_ws_setup_test_server(WsSetupBehavior::RejectFirstSessionLogon).await;
    let base_url_http = format!("http://{http_addr}");
    let base_url_ws_trading = format!("ws://{ws_addr}/ws-api/v3");

    let (mut client, _rx, cache) =
        create_test_execution_client_with_ws_trading(base_url_http, base_url_ws_trading);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.start().unwrap();
    let error = client.connect().await.unwrap_err();
    assert!(!client.is_connected());
    assert_eq!(error.to_string(), "code=-2015: auth rejected");

    client.connect().await.unwrap();

    let retry_order_id = ClientOrderId::new("ws-setup-retry-success-001");
    let retry_order = add_limit_order_to_cache(&cache, retry_order_id);

    client
        .submit_order(submit_order_command(&retry_order))
        .unwrap();

    wait_for_ws_method(&ws_state, "order.place").await;

    assert_eq!(request_count.load(Ordering::Relaxed), 0);
    assert_eq!(
        ws_state.received_methods().await,
        [
            "session.logon",
            "session.logon",
            "userDataStream.subscribe",
            "order.place",
        ]
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<_>>()
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_ws_trading_session_logon_rejection_fails_connect() {
    assert_ws_setup_failure_disconnects_client(
        WsSetupBehavior::RejectSessionLogon,
        &["session.logon"],
        None,
        "code=-2015: auth rejected",
    )
    .await;
}

#[rstest]
#[tokio::test]
async fn test_ws_trading_auth_timeout_fails_connect() {
    assert_ws_setup_failure_disconnects_client(
        WsSetupBehavior::IgnoreSessionLogon,
        &["session.logon"],
        Some(TEST_WS_SETUP_TIMEOUT_MS),
        "WS session authentication timed out",
    )
    .await;
}

#[rstest]
#[tokio::test]
async fn test_ws_trading_user_data_subscribe_rejection_fails_connect() {
    assert_ws_setup_failure_disconnects_client(
        WsSetupBehavior::RejectUserDataSubscribe,
        &["session.logon", "userDataStream.subscribe"],
        None,
        "code=-1000: subscribe rejected",
    )
    .await;
}

#[rstest]
#[tokio::test]
async fn test_ws_trading_user_data_subscribe_timeout_fails_connect() {
    assert_ws_setup_failure_disconnects_client(
        WsSetupBehavior::IgnoreUserDataSubscribe,
        &["session.logon", "userDataStream.subscribe"],
        Some(TEST_WS_SETUP_TIMEOUT_MS),
        "WS user data subscription timed out",
    )
    .await;
}

#[rstest]
#[tokio::test]
async fn test_disconnect_sets_state() {
    let addr = start_exec_test_server().await;
    let base_url = format!("http://{addr}");

    let (mut client, _rx, cache) = create_test_execution_client(base_url);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.connect().await.unwrap();
    assert!(client.is_connected());

    client.disconnect().await.unwrap();
    assert!(!client.is_connected());
}

#[rstest]
#[tokio::test]
async fn test_unknown_ban_rejects_submit_without_transmission() {
    let (addr, request_count) =
        start_exec_test_server_with_command_responses(CommandResponses::default()).await;
    let url = format!("http://{addr}");
    let (mut client, mut rx, cache) = create_test_execution_client(url.clone());
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let throttle = BinanceRawSpotHttpClient::new_with_json_responses(
        BinanceEnvironment::Live,
        Some("test_api_key".into()),
        Some("test_api_secret".into()),
        Some(url.clone()),
        None,
        None,
        None,
        true,
    )
    .unwrap();

    let blocked = throttle
        .post_signed(
            "cooldown",
            Some(&HashMap::from([("status", 418), ("unknown", 1)])),
        )
        .await;
    let client_order_id = ClientOrderId::from("unknown-ban-submit-001");
    let order = add_limit_order_to_cache(&cache, client_order_id);
    client.submit_order(submit_order_command(&order)).unwrap();
    let event = recv_until(&mut rx, |event| matches!(event,
        ExecutionEvent::Order(OrderEventAny::Rejected(event)) if event.client_order_id == client_order_id
    )).await;
    client.disconnect().await.unwrap();

    assert!(blocked.is_err());
    assert_eq!(request_count.load(Ordering::Relaxed), 0);

    let ExecutionEvent::Order(OrderEventAny::Rejected(event)) = event else {
        panic!("expected rejection")
    };

    assert_eq!(event.client_order_id, client_order_id);
    assert_eq!(event.instrument_id, order.instrument_id());
    assert_eq!(event.strategy_id, order.strategy_id());
    assert_eq!(
        event.reason,
        "submit-order-error: Request not sent: Binance cooldown or local quota blocks admission; wait for capacity or expiry, or verify clearance and restart if expiry is unknown"
    );
}

#[rstest]
#[case::cancel(false)]
#[case::modify(true)]
#[tokio::test]
async fn test_cooldown_denies_pending_command_without_closing_order(#[case] modify: bool) {
    let (addr, request_count) =
        start_exec_test_server_with_command_responses(CommandResponses::default()).await;
    let url = format!("http://{addr}");
    let (mut client, mut rx, cache) = create_test_execution_client(url.clone());
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let throttle = BinanceRawSpotHttpClient::new_with_json_responses(
        BinanceEnvironment::Live,
        Some("test_api_key".into()),
        Some("test_api_secret".into()),
        Some(url.clone()),
        None,
        None,
        None,
        true,
    )
    .unwrap();

    let clock = Rc::new(RefCell::new(VirtualClock::new()));

    let mut manager = ExecutionManager::new(
        clock,
        cache.clone(),
        ExecutionManagerConfig {
            inflight_threshold_ms: 500,
            inflight_max_retries: 1,
            ..Default::default()
        },
    )
    .unwrap();

    assert!(manager.check_open_orders(&[&client]).await.is_empty());
    let blocked = throttle
        .post_signed("cooldown", Some(&HashMap::from([("status", 418)])))
        .await;
    let expires = tokio::time::Instant::now() + Duration::from_millis(2100);
    let client_order_id = ClientOrderId::from("cooldown-pending-001");
    let order = add_limit_order_to_cache(&cache, client_order_id);
    let account_id = AccountId::from("BINANCE-001");
    let venue_order_id = VenueOrderId::from("12345");
    cache
        .borrow_mut()
        .update_order(&TestOrderEventStubs::submitted(&order, account_id))
        .unwrap();
    cache
        .borrow_mut()
        .update_order(&TestOrderEventStubs::accepted(
            &order,
            account_id,
            venue_order_id,
        ))
        .unwrap();

    let command_id = nautilus_core::UUID4::new();

    let pending = if modify {
        let mut event = OrderPendingUpdateSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(order.instrument_id())
            .client_order_id(client_order_id)
            .account_id(account_id)
            .venue_order_id(venue_order_id)
            .build();
        event.causation_id = Some(command_id);
        OrderEventAny::PendingUpdate(event)
    } else {
        let mut event = OrderPendingCancelSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(order.instrument_id())
            .client_order_id(client_order_id)
            .account_id(account_id)
            .venue_order_id(venue_order_id)
            .build();
        event.causation_id = Some(command_id);
        OrderEventAny::PendingCancel(event)
    };

    cache.borrow_mut().update_order(&pending).unwrap();
    manager.register_inflight(client_order_id, command_id);
    if modify {
        let mut command = modify_order_command(client_order_id);
        command.command_id = command_id;
        client.modify_order(command).unwrap();
    } else {
        let mut command = cancel_order_command(client_order_id);
        command.command_id = command_id;
        client.cancel_order(command).unwrap();
    }

    let denied = tokio::time::timeout(Duration::from_millis(250), recv_until(&mut rx, |event| matches!(event,
        ExecutionEvent::Order(OrderEventAny::ModifyDenied(event)) if event.client_order_id == client_order_id
    ) || matches!(event,
        ExecutionEvent::Order(OrderEventAny::CancelDenied(event)) if event.client_order_id == client_order_id
    ))).await.unwrap();

    let ExecutionEvent::Order(denied) = denied else {
        panic!("expected command denial")
    };

    cache.borrow_mut().update_order(&denied).unwrap();
    manager.observe_order_event(&denied);
    let before_expiry = request_count.load(Ordering::Relaxed);
    tokio::time::sleep(Duration::from_millis(600)).await;
    let exhausted = manager.check_inflight_orders();
    tokio::time::sleep_until(expires).await;
    client.disconnect().await.unwrap();
    let cached = cache.borrow().order_owned(&client_order_id).unwrap();

    assert!(blocked.is_err());
    assert!(!client.retain_unresolved_submissions());
    assert_eq!(before_expiry, 0);
    assert_eq!(request_count.load(Ordering::Relaxed), 0);
    assert!(exhausted.events.is_empty());
    assert!(exhausted.queries.is_empty());
    assert_eq!(cached.status(), OrderStatus::Accepted);
    assert_eq!(cached.venue_order_id(), Some(venue_order_id));
    assert_eq!(cached.price(), Some(Price::from("50000.00")));
    assert_eq!(cached.quantity(), Quantity::from("0.001"));

    match denied {
        OrderEventAny::ModifyDenied(event) if modify => {
            assert_eq!(event.causation_id, Some(command_id));
            assert_eq!(event.client_order_id, client_order_id);
            assert_eq!(event.instrument_id, order.instrument_id());
            assert_eq!(event.strategy_id, order.strategy_id());
            assert_eq!(
                event.reason,
                "modify-order-error: Request not sent: Binance cooldown or local quota blocks admission; wait for capacity or expiry, or verify clearance and restart if expiry is unknown"
            );
        }
        OrderEventAny::CancelDenied(event) if !modify => {
            assert_eq!(event.causation_id, Some(command_id));
            assert_eq!(event.client_order_id, client_order_id);
            assert_eq!(event.instrument_id, order.instrument_id());
            assert_eq!(event.strategy_id, order.strategy_id());
            assert_eq!(
                event.reason,
                "cancel-order-error: Request not sent: Binance cooldown or local quota blocks admission; wait for capacity or expiry, or verify clearance and restart if expiry is unknown"
            );
        }
        event => panic!("unexpected denial: {event:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_cooldown_rejects_submit_without_late_send(#[values(429_u16, 418)] status: u16) {
    let (addr, request_count) =
        start_exec_test_server_with_command_responses(CommandResponses::default()).await;
    let url = format!("http://{addr}");
    let (mut client, mut rx, cache) = create_test_execution_client(url.clone());
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let throttle = BinanceRawSpotHttpClient::new_with_json_responses(
        BinanceEnvironment::Live,
        Some("test_api_key".into()),
        Some("test_api_secret".into()),
        Some(url.clone()),
        None,
        None,
        None,
        true,
    )
    .unwrap();

    let blocked = throttle
        .post_signed("cooldown", Some(&HashMap::from([("status", status)])))
        .await;
    let expires = tokio::time::Instant::now() + Duration::from_millis(2100);
    let client_order_id = ClientOrderId::from("cooldown-submit-001");
    let order = add_limit_order_to_cache(&cache, client_order_id);
    client.submit_order(submit_order_command(&order)).unwrap();
    let submitted = recv_until(&mut rx, |event| matches!(event,
        ExecutionEvent::Order(OrderEventAny::Submitted(event)) if event.client_order_id == client_order_id
    )).await;

    let ExecutionEvent::Order(submitted) = submitted else {
        panic!("expected submitted event")
    };

    cache.borrow_mut().update_order(&submitted).unwrap();
    let rejected = tokio::time::timeout(Duration::from_millis(250), recv_until(&mut rx, |event| matches!(event,
        ExecutionEvent::Order(OrderEventAny::Rejected(event)) if event.client_order_id == client_order_id
    ))).await.unwrap();

    let ExecutionEvent::Order(rejected @ OrderEventAny::Rejected(_)) = rejected else {
        panic!("expected rejected event")
    };

    cache.borrow_mut().update_order(&rejected).unwrap();
    let before_expiry = request_count.load(Ordering::Relaxed);
    tokio::time::sleep_until(expires).await;
    let after_expiry = request_count.load(Ordering::Relaxed);
    let fresh = add_limit_order_to_cache(&cache, ClientOrderId::from("fresh-command-002"));
    client.submit_order(submit_order_command(&fresh)).unwrap();
    wait_for_command_requests(&request_count, 1).await;
    client.disconnect().await.unwrap();

    assert!(blocked.is_err());
    assert!(!client.retain_unresolved_submissions());
    assert_eq!(before_expiry, 0);
    assert_eq!(after_expiry, 0);
    assert_eq!(request_count.load(Ordering::Relaxed), 1);
    assert_eq!(
        cache.borrow().order(&client_order_id).unwrap().status(),
        OrderStatus::Rejected
    );

    let OrderEventAny::Rejected(rejected) = rejected else {
        unreachable!()
    };

    assert_eq!(rejected.client_order_id, client_order_id);
    assert_eq!(rejected.instrument_id, order.instrument_id());
    assert_eq!(rejected.strategy_id, order.strategy_id());
    assert_eq!(
        rejected.reason,
        "submit-order-error: Request not sent: Binance cooldown or local quota blocks admission; wait for capacity or expiry, or verify clearance and restart if expiry is unknown"
    );
}

#[rstest]
#[tokio::test]
async fn test_submit_order_http_success_waits_for_user_stream() {
    let (http_addr, request_count) =
        start_exec_test_server_with_command_responses(CommandResponses::default()).await;
    let (ws_addr, ws_state) = start_ws_setup_test_server(WsSetupBehavior::CompleteSetup).await;
    let base_url_http = format!("http://{http_addr}");
    let base_url_ws_trading = format!("ws://{ws_addr}/ws-api/v3");
    let (mut client, mut rx, cache) = create_test_execution_client_with_transport(
        base_url_http,
        false,
        Some(base_url_ws_trading),
    );
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    wait_for_ws_method(&ws_state, "userDataStream.subscribe").await;
    assert_eq!(
        ws_state.received_methods().await,
        ["session.logon", "userDataStream.subscribe"]
    );

    let client_order_id = ClientOrderId::new("test-order-001");
    let order = add_limit_order_to_cache(&cache, client_order_id);

    client.submit_order(submit_order_command(&order)).unwrap();

    wait_for_command_requests(&request_count, 1).await;

    assert_no_order_event_matching(&mut rx, |event| {
        is_submit_result_event(event, &[client_order_id])
    })
    .await;

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_submit_order_http_resubscribes_user_stream_after_reconnect() {
    let (http_addr, request_count) =
        start_exec_test_server_with_command_responses(CommandResponses::default()).await;
    let (ws_addr, ws_state) =
        start_ws_setup_test_server(WsSetupBehavior::ReconnectAfterUserDataSubscribe).await;
    let base_url_http = format!("http://{http_addr}");
    let base_url_ws_trading = format!("ws://{ws_addr}/ws-api/v3");
    let (mut client, mut rx, cache) = create_test_execution_client_with_transport(
        base_url_http,
        false,
        Some(base_url_ws_trading),
    );
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    wait_for_ws_method_count(&ws_state, "userDataStream.subscribe", 2).await;

    let blocked_order_id = ClientOrderId::new("test-order-reconnect-blocked-001");
    let blocked_order = add_limit_order_to_cache(&cache, blocked_order_id);
    let error = client
        .submit_order(submit_order_command(&blocked_order))
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Binance Spot user data stream is not active"
    );
    assert_eq!(request_count.load(Ordering::Relaxed), 0);

    ws_state.user_data_subscription_release.notify_one();

    let client_order_id = ClientOrderId::new("test-order-reconnect-ready-001");
    let order = add_limit_order_to_cache(&cache, client_order_id);
    submit_order_when_ready(&client, &order).await;

    wait_for_command_requests(&request_count, 1).await;

    assert_eq!(
        ws_state.user_data_subscription_acks.load(Ordering::Relaxed),
        2
    );
    assert_eq!(
        ws_state.received_methods().await,
        [
            "session.logon",
            "userDataStream.subscribe",
            "session.logon",
            "userDataStream.subscribe",
        ]
    );
    assert_no_order_event_matching(&mut rx, |event| {
        is_submit_result_event(event, &[client_order_id])
    })
    .await;

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::authentication(
    WsSetupBehavior::ReconnectRejectSessionLogon,
    "session.logon",
    2,
    [
        "session.logon",
        "userDataStream.subscribe",
        "session.logon",
        "session.logon",
        "userDataStream.subscribe",
    ],
)]
#[case::subscription(
    WsSetupBehavior::ReconnectRejectUserDataSubscribe,
    "userDataStream.subscribe",
    2,
    [
        "session.logon",
        "userDataStream.subscribe",
        "session.logon",
        "userDataStream.subscribe",
        "userDataStream.subscribe",
    ],
)]
#[tokio::test]
async fn test_submit_order_http_retries_rejected_reconnect_setup(
    #[case] behavior: WsSetupBehavior,
    #[case] rejected_method: &str,
    #[case] rejected_method_count: usize,
    #[case] expected_methods: [&str; 5],
) {
    let (http_addr, request_count) =
        start_exec_test_server_with_command_responses(CommandResponses::default()).await;
    let (ws_addr, ws_state) = start_ws_setup_test_server(behavior).await;
    let base_url_http = format!("http://{http_addr}");
    let base_url_ws_trading = format!("ws://{ws_addr}/ws-api/v3");
    let (mut client, _rx, cache) = create_test_execution_client_with_transport(
        base_url_http,
        false,
        Some(base_url_ws_trading),
    );
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    wait_for_ws_method_count(&ws_state, rejected_method, rejected_method_count).await;

    let client_order_id = ClientOrderId::new("test-order-reconnect-retry-001");
    let order = add_limit_order_to_cache(&cache, client_order_id);
    let error = client
        .submit_order(submit_order_command(&order))
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Binance Spot user data stream is not active"
    );
    assert_eq!(request_count.load(Ordering::Relaxed), 0);

    wait_until_async(
        || {
            let ready = ws_state.user_data_subscription_acks.load(Ordering::Relaxed) == 2;
            async move { ready }
        },
        Duration::from_secs(5),
    )
    .await;
    submit_order_when_ready(&client, &order).await;

    wait_for_command_requests(&request_count, 1).await;
    assert_eq!(
        ws_state.received_methods().await,
        expected_methods.into_iter().collect::<Vec<_>>()
    );
}

#[rstest]
#[tokio::test]
async fn test_explicit_connect_ignores_prior_reconnect_setup_acknowledgments() {
    let (http_addr, request_count) =
        start_exec_test_server_with_command_responses(CommandResponses::default()).await;
    let (ws_addr, ws_state) =
        start_ws_setup_test_server(WsSetupBehavior::ReconnectThenIgnoreExplicitSessionLogon).await;
    let base_url_http = format!("http://{http_addr}");
    let base_url_ws_trading = format!("ws://{ws_addr}/ws-api/v3");
    let (mut client, _rx, cache) =
        create_test_execution_client_with_transport_and_gtd_and_ws_setup_timeout(
            base_url_http,
            false,
            Some(base_url_ws_trading),
            true,
            TEST_WS_SETUP_TIMEOUT_MS,
        );
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    wait_until_async(
        || {
            let ready = ws_state.user_data_subscription_acks.load(Ordering::Relaxed) == 2;
            async move { ready }
        },
        Duration::from_secs(5),
    )
    .await;

    let client_order_id = ClientOrderId::new("test-order-before-explicit-reconnect-001");
    let order = add_limit_order_to_cache(&cache, client_order_id);
    submit_order_when_ready(&client, &order).await;
    wait_for_command_requests(&request_count, 1).await;

    client.disconnect().await.unwrap();
    let error = client.connect().await.unwrap_err();

    assert_eq!(error.to_string(), "WS session authentication timed out");
    assert!(!client.is_connected());
    assert_eq!(
        ws_state.received_methods().await,
        [
            "session.logon",
            "userDataStream.subscribe",
            "session.logon",
            "userDataStream.subscribe",
            "session.logon",
        ]
    );
}

#[rstest]
#[tokio::test]
async fn test_binance_us_submit_order_uses_http_transport() {
    let (addr, request_count) =
        start_exec_test_server_with_command_responses(CommandResponses::default()).await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}");
    let (system_tx, mut system_rx) = tokio::sync::mpsc::unbounded_channel();
    replace_system_event_sender(system_tx);
    let registry = SocketReconnectRegistry::default();
    let (mut client, mut rx, cache) =
        registry.scope(|| create_test_execution_client_us(base_url_http, base_url_ws));
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();
    let event = tokio::time::timeout(Duration::from_secs(5), system_rx.recv())
        .await
        .expect("timed out waiting for socket state change")
        .expect("system event channel closed");
    let SystemEvent::SocketState(change) = event;
    let endpoint = ustr::Ustr::from("binance-spot-user-streams");
    let handle = registry.handle(*BINANCE_CLIENT_ID, endpoint).unwrap();

    assert_eq!(change.client_id, *BINANCE_CLIENT_ID);
    assert_eq!(change.venue, Some(*BINANCE_VENUE));
    assert_eq!(change.endpoint, endpoint);
    assert_eq!(change.state, SocketState::Connected);

    let client_order_id = ClientOrderId::new("test-order-us-http-001");
    let order = add_limit_order_to_cache(&cache, client_order_id);
    client.submit_order(submit_order_command(&order)).unwrap();

    wait_for_command_requests(&request_count, 1).await;
    assert_no_order_event_matching(&mut rx, |event| {
        is_submit_result_event(event, &[client_order_id])
    })
    .await;

    assert_eq!(
        handle.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted
    );
    let event = tokio::time::timeout(Duration::from_secs(5), system_rx.recv())
        .await
        .expect("timed out waiting for socket state change")
        .expect("system event channel closed");
    let SystemEvent::SocketState(change) = event;
    assert_eq!(change.client_id, *BINANCE_CLIENT_ID);
    assert_eq!(change.venue, Some(*BINANCE_VENUE));
    assert_eq!(change.endpoint, endpoint);
    assert_eq!(change.state, SocketState::Disconnected);

    client.disconnect().await.unwrap();
    assert!(registry.handle(*BINANCE_CLIENT_ID, endpoint).is_none());
}

#[rstest]
#[tokio::test]
async fn test_submit_order_rejects_inactive_user_stream() {
    let (http_addr, request_count) =
        start_exec_test_server_with_command_responses(CommandResponses::default()).await;
    let base_url_http = format!("http://{http_addr}");
    let (client, mut rx, cache) =
        create_test_execution_client_with_transport(base_url_http, false, None);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    let client_order_id = ClientOrderId::new("test-order-inactive-stream-001");
    let order = add_limit_order_to_cache(&cache, client_order_id);
    let error = client
        .submit_order(submit_order_command(&order))
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "Binance Spot user data stream is not active"
    );
    assert_eq!(request_count.load(Ordering::Relaxed), 0);
    assert_no_order_event_matching(&mut rx, |event| {
        is_submit_result_event(event, &[client_order_id])
            || matches!(event, OrderEventAny::Submitted(event) if event.client_order_id == client_order_id)
    })
    .await;
}

#[rstest]
#[tokio::test]
async fn test_submit_spot_locally_managed_gtd_encodes_gtc() {
    let (addr, captured_queries) =
        start_exec_test_server_with_fill_fixture(FillFixtureMode::Empty).await;
    let base_url = format!("http://{addr}");
    let (mut client, _rx, cache) =
        create_test_execution_client_with_transport_and_gtd(base_url, false, None, false);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let order = add_gtd_limit_order_to_cache(&cache, ClientOrderId::new("spot-local-gtd-test-001"));
    client.submit_order(submit_order_command(&order)).unwrap();

    wait_until_async(
        || {
            let captured_queries = captured_queries.clone();
            async move { !captured_queries.lock().is_empty() }
        },
        Duration::from_secs(5),
    )
    .await;

    let queries = captured_queries.lock();
    assert_eq!(
        queries[0].query.get("timeInForce").map(String::as_str),
        Some("GTC"),
    );
    assert!(!queries[0].query.contains_key("goodTillDate"));
}

#[rstest]
#[tokio::test]
async fn test_submit_spot_native_gtd_rejects_before_submission() {
    let (addr, captured_queries) =
        start_exec_test_server_with_fill_fixture(FillFixtureMode::Empty).await;
    let base_url = format!("http://{addr}");
    let (mut client, mut rx, cache) = create_test_execution_client(base_url);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let order = add_gtd_limit_order_to_cache(&cache, ClientOrderId::new("spot-gtd-test-001"));
    client.submit_order(submit_order_command(&order)).unwrap();

    let ExecutionEvent::Order(OrderEventAny::Denied(denied)) = rx.try_recv().unwrap() else {
        panic!("Expected OrderDenied");
    };
    assert_eq!(denied.client_order_id, order.client_order_id());
    assert_eq!(denied.instrument_id, order.instrument_id());
    assert_eq!(denied.strategy_id, order.strategy_id());
    assert_eq!(denied.trader_id, order.trader_id());
    assert_eq!(denied.reason.as_str(), "UNSUPPORTED_TIME_IN_FORCE: GTD");
    assert!(captured_queries.lock().is_empty());
    assert!(rx.try_recv().is_err());
}

#[rstest]
#[tokio::test]
async fn test_submit_oco_order_list_http_success_waits_for_user_stream() {
    let (client, mut rx, cache, request_count) =
        connected_client_with_command_responses(CommandResponses::default()).await;

    let orders = add_spot_oco_orders_to_cache(&cache);
    let client_order_ids = orders
        .iter()
        .map(|order| order.client_order_id())
        .collect::<Vec<_>>();
    let submit_cmd = submit_order_list_command(&orders);

    client.submit_order_list(submit_cmd).unwrap();

    wait_for_command_requests(&request_count, 1).await;

    assert_no_order_event_matching(&mut rx, |event| {
        is_submit_result_event(event, &client_order_ids)
    })
    .await;
}

#[rstest]
#[tokio::test]
async fn test_oco_order_list_response_parse_failure_does_not_emit_order_rejected() {
    let (client, mut rx, cache, request_count) =
        connected_client_with_command_responses(CommandResponses {
            submit: CommandResponse::MalformedSuccess,
            ..Default::default()
        })
        .await;

    let orders = add_spot_oco_orders_to_cache(&cache);
    let submit_cmd = submit_order_list_command(&orders);
    let client_order_ids = orders
        .iter()
        .map(|order| order.client_order_id())
        .collect::<Vec<_>>();

    client.submit_order_list(submit_cmd).unwrap();

    wait_for_command_requests(&request_count, 1).await;

    assert_no_order_event_matching(&mut rx, |event| {
        matches!(
            event,
            OrderEventAny::Rejected(event) if client_order_ids.contains(&event.client_order_id)
        )
    })
    .await;
}

#[rstest]
#[tokio::test]
async fn test_submit_independent_order_list_is_denied_without_http_request() {
    let (client, mut rx, cache, request_count) =
        connected_client_with_command_responses(CommandResponses::default()).await;

    let orders = [
        add_limit_order_to_cache(&cache, ClientOrderId::new("spot-batch-001")),
        add_limit_order_to_cache(&cache, ClientOrderId::new("spot-batch-002")),
    ];
    let submit_cmd = submit_order_list_command(&orders);

    client.submit_order_list(submit_cmd).unwrap();

    let mut denied_count = 0;
    wait_until_async(
        || {
            while let Ok(event) = rx.try_recv() {
                if matches!(event, ExecutionEvent::Order(OrderEventAny::Denied(_))) {
                    denied_count += 1;
                }
            }
            let done = denied_count == 2;
            async move { done }
        },
        Duration::from_secs(5),
    )
    .await;

    assert_eq!(request_count.load(Ordering::Relaxed), 0);
}

#[rstest]
#[case::single(false, false)]
#[case::list(true, false)]
#[case::oco_builder(true, true)]
#[tokio::test]
async fn test_submit_quote_quantity_denied_before_request(
    #[case] as_list: bool,
    #[case] market_leg: bool,
) {
    let (client, mut rx, cache, request_count) =
        connected_client_with_command_responses(CommandResponses::default()).await;

    while rx.try_recv().is_ok() {}
    let mut orders = add_spot_oco_orders_to_cache(&cache);
    if market_leg {
        orders[1] = OrderTestBuilder::new(OrderType::Market)
            .trader_id(test_trader_id())
            .strategy_id(test_strategy_id())
            .instrument_id(test_instrument_id())
            .client_order_id(orders[1].client_order_id())
            .side(orders[1].order_side())
            .quantity(orders[1].quantity())
            .contingency_type(ContingencyType::Oco)
            .order_list_id(orders[1].order_list_id().unwrap())
            .linked_order_ids(vec![orders[0].client_order_id()])
            .build();
    }

    orders[1].set_is_quote_quantity(true);
    cache
        .borrow_mut()
        .add_order(orders[1].clone(), None, None, true)
        .unwrap();

    if as_list {
        client
            .submit_order_list(submit_order_list_command(&orders))
            .unwrap();
    } else {
        client
            .submit_order(submit_order_command(&orders[1]))
            .unwrap();
    }

    let expected_orders = if as_list { &orders[..] } else { &orders[1..] };
    for order in expected_orders {
        let ExecutionEvent::Order(OrderEventAny::Denied(denied)) = rx.try_recv().unwrap() else {
            panic!("Expected order denial");
        };

        assert_eq!(denied.client_order_id, order.client_order_id());
        assert_eq!(denied.reason.as_str(), "UNSUPPORTED_QUOTE_QUANTITY");
    }

    assert_eq!(
        rx.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty
    );
    assert_eq!(request_count.load(Ordering::Relaxed), 0);
}

#[rstest]
#[tokio::test]
async fn test_submit_order_list_denies_all_orders_when_reduce_only_is_present() {
    let (client, mut rx, cache, request_count) =
        connected_client_with_command_responses(CommandResponses::default()).await;

    while rx.try_recv().is_ok() {}

    let reduce_only_id = ClientOrderId::new("spot-reduce-only-001");
    let regular_id = ClientOrderId::new("spot-regular-001");
    let orders = [
        add_limit_order_for_instrument_to_cache(&cache, test_instrument_id(), reduce_only_id, true),
        add_limit_order_to_cache(&cache, regular_id),
    ];

    client
        .submit_order_list(submit_order_list_command(&orders))
        .unwrap();

    for client_order_id in [reduce_only_id, regular_id] {
        let event = rx.try_recv().expect("missing OrderDenied");
        let ExecutionEvent::Order(OrderEventAny::Denied(denied)) = event else {
            panic!("Expected OrderDenied, was {event:?}");
        };
        assert_eq!(denied.client_order_id, client_order_id);
        assert_eq!(denied.reason, "UNSUPPORTED_REDUCE_ONLY");
    }
    assert!(rx.try_recv().is_err());
    assert_eq!(request_count.load(Ordering::Relaxed), 0);
}

#[rstest]
#[tokio::test]
async fn test_cancel_all_orders_suppresses_terminal_response_replay() {
    let addr = start_exec_test_server().await;
    let (mut client, mut rx, cache) = create_test_execution_client(format!("http://{addr}"));
    let account_id = AccountId::from("BINANCE-001");
    add_test_account_to_cache(&cache, account_id);
    let cid = ClientOrderId::from("order-1");
    let order = OrderTestBuilder::new(OrderType::Limit)
        .client_order_id(cid)
        .strategy_id(test_strategy_id())
        .instrument_id(test_instrument_id())
        .quantity(Quantity::from("0.001"))
        .price(Price::from("50000.00"))
        .build();
    let accepted = TestOrderEventStubs::accepted(&order, account_id, VenueOrderId::from("12345"));
    cache
        .borrow_mut()
        .add_order(order, None, Some(*BINANCE_CLIENT_ID), false)
        .unwrap();
    cache.borrow_mut().update_order(&accepted).unwrap();
    client.start().unwrap();
    client.connect().await.unwrap();

    let command = || {
        CancelAllOrders::new(
            test_trader_id(),
            Some(*BINANCE_CLIENT_ID),
            test_strategy_id(),
            test_instrument_id(),
            None,
            nautilus_core::UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        )
    };

    client.cancel_all_orders(command()).unwrap();
    let event = recv_until(&mut rx, |event| matches!(event,
        ExecutionEvent::Order(OrderEventAny::Canceled(canceled)) if canceled.client_order_id == cid
    )).await;

    let ExecutionEvent::Order(OrderEventAny::Canceled(canceled)) = event else {
        unreachable!()
    };

    let expected = OrderCanceled::new(
        test_trader_id(),
        test_strategy_id(),
        test_instrument_id(),
        cid,
        canceled.event_id,
        UnixNanos::default(),
        canceled.ts_init,
        false,
        Some(VenueOrderId::from("12345")),
        Some(account_id),
        None,
    );
    assert_eq!(canceled, expected);
    client.cancel_all_orders(command()).unwrap();
    assert_no_order_event_matching(&mut rx, |event| {
        matches!(event,
            OrderEventAny::Canceled(canceled) if canceled.client_order_id == cid
        )
    })
    .await;

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_cancel_all_orders_generates_canceled_events() {
    let addr = start_exec_test_server().await;
    let base_url = format!("http://{addr}");

    let (mut client, mut rx, cache) = create_test_execution_client(base_url);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.start().unwrap();
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");
    let orders = add_spot_oco_orders_to_cache(&cache);
    let child_ids: Vec<_> = orders.iter().map(Order::client_order_id).collect();
    client
        .submit_order_list(submit_order_list_command(&orders))
        .unwrap();

    for client_order_id in &child_ids {
        let event = recv_until(&mut rx, |event| {
            matches!(
                event,
                ExecutionEvent::Order(OrderEventAny::Submitted(submitted))
                    if submitted.client_order_id == *client_order_id
            )
        })
        .await;
        let ExecutionEvent::Order(order_event) = event else {
            unreachable!();
        };
        cache.borrow_mut().update_order(&order_event).unwrap();
    }

    let cancel_all_cmd = CancelAllOrders::new(
        TraderId::from("TESTER-001"),
        Some(*BINANCE_CLIENT_ID),
        StrategyId::from("TEST-STRATEGY"),
        instrument_id,
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
    );

    client.cancel_all_orders(cancel_all_cmd).unwrap();

    let child_events = tokio::time::timeout(Duration::from_secs(5), async {
        let mut events = Vec::new();
        while events.len() < 4 {
            let event = rx.recv().await.expect("Execution event channel closed");
            let ExecutionEvent::Order(order_event) = event else {
                continue;
            };
            let client_order_id = match &order_event {
                OrderEventAny::Accepted(event) => event.client_order_id,
                OrderEventAny::Canceled(event) => event.client_order_id,
                _ => continue,
            };

            if child_ids.contains(&client_order_id) {
                cache.borrow_mut().update_order(&order_event).unwrap();
                events.push(order_event);
            }
        }
        events
    })
    .await
    .expect("Timed out waiting for order-list lifecycle events");

    for (index, client_order_id) in child_ids.iter().enumerate() {
        assert!(matches!(
            &child_events[index * 2],
            OrderEventAny::Accepted(event) if event.client_order_id == *client_order_id
        ));
        assert!(matches!(
            &child_events[index * 2 + 1],
            OrderEventAny::Canceled(event) if event.client_order_id == *client_order_id
        ));
        assert!(
            cache
                .borrow()
                .order(client_order_id)
                .expect("Cached OCO child")
                .is_closed()
        );
    }

    client
        .cancel_all_orders(CancelAllOrders::new(
            TraderId::from("TESTER-001"),
            Some(*BINANCE_CLIENT_ID),
            StrategyId::from("TEST-STRATEGY"),
            instrument_id,
            None,
            nautilus_core::UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();
    assert_no_order_event_matching(&mut rx, |event| {
        matches!(event, OrderEventAny::Canceled(event) if child_ids.contains(&event.client_order_id))
    })
    .await;
}

#[rstest]
#[tokio::test]
async fn test_cancel_order_generates_canceled_event() {
    let addr = start_exec_test_server().await;
    let base_url = format!("http://{addr}");

    let (mut client, mut rx, cache) = create_test_execution_client(base_url);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.start().unwrap();
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");
    let client_order_id = ClientOrderId::new("cancel-test-001");
    let trader_id = TraderId::from("TESTER-001");
    let strategy_id = StrategyId::from("TEST-STRATEGY");

    // Create and cache an order first (cancel needs it in cache)
    let order = LimitOrder::new(
        trader_id,
        strategy_id,
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Quantity::from("0.001"),
        Price::from("50000.00"),
        TimeInForce::Gtc,
        None,
        true,
        false,
        false,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
    );

    let order_any = OrderAny::Limit(order);
    cache
        .borrow_mut()
        .add_order(order_any, None, None, false)
        .unwrap();

    let cancel_cmd = CancelOrder::new(
        trader_id,
        Some(*BINANCE_CLIENT_ID),
        strategy_id,
        instrument_id,
        client_order_id,
        Some(VenueOrderId::from("12345")),
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
    );

    client.cancel_order(cancel_cmd).unwrap();

    wait_until_async(
        || {
            let found = rx
                .try_recv()
                .is_ok_and(|e| matches!(e, ExecutionEvent::Order(OrderEventAny::Canceled(_))));
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;
}

#[rstest]
#[tokio::test]
async fn test_modify_order_generates_events() {
    let addr = start_exec_test_server().await;
    let base_url = format!("http://{addr}");

    let (mut client, mut rx, cache) = create_test_execution_client(base_url);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.start().unwrap();
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");
    let client_order_id = ClientOrderId::new("modify-test-001");
    let trader_id = TraderId::from("TESTER-001");
    let strategy_id = StrategyId::from("TEST-STRATEGY");

    let order = LimitOrder::new(
        trader_id,
        strategy_id,
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Quantity::from("0.001"),
        Price::from("50000.00"),
        TimeInForce::Gtc,
        None,
        true,
        false,
        false,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
    );

    let order_any = OrderAny::Limit(order);
    cache
        .borrow_mut()
        .add_order(order_any, None, None, false)
        .unwrap();

    let modify_cmd = ModifyOrder::new(
        trader_id,
        Some(*BINANCE_CLIENT_ID),
        strategy_id,
        instrument_id,
        client_order_id,
        Some(VenueOrderId::from("12345")),
        Some(Quantity::from("0.002")),
        Some(Price::from("51000.00")),
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
    );

    client.modify_order(modify_cmd).unwrap();
    let event = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(ExecutionEvent::Order(OrderEventAny::Updated(event))) = rx.recv().await {
                break event;
            }
        }
    })
    .await
    .expect("Replacement update missing");
    assert_eq!(event.client_order_id, client_order_id);
    assert_eq!(event.venue_order_id, Some(VenueOrderId::from("99998")));
    assert_eq!(event.quantity, Quantity::from("0.1"));
    assert_eq!(event.price, Some(Price::from("1000.00")));
    assert_no_order_event_matching(&mut rx, |event| {
        matches!(
            event,
            OrderEventAny::Updated(_)
                | OrderEventAny::Canceled(_)
                | OrderEventAny::ModifyRejected(_)
        )
    })
    .await;
}

#[rstest]
#[tokio::test]
async fn test_ambiguous_submit_failure_does_not_emit_order_rejected() {
    let (client, mut rx, cache, request_count) =
        connected_client_with_command_responses(CommandResponses {
            submit: CommandResponse::AmbiguousFailure,
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new("ambiguous-submit-test-001");
    let order_any = add_limit_order_to_cache(&cache, client_order_id);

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
async fn test_order_rate_limit_rejection_emits_order_rejected() {
    let (client, mut rx, cache, request_count) =
        connected_client_with_command_responses(CommandResponses {
            submit: CommandResponse::VenueReject {
                code: ORDER_RATE_LIMIT_CODE,
                msg: "Too many new orders; current limit is 100 orders per 10 SECOND.",
            },
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new("order-rate-limit-test-001");
    let order_any = add_limit_order_to_cache(&cache, client_order_id);

    client
        .submit_order(submit_order_command(&order_any))
        .unwrap();

    wait_for_command_requests(&request_count, 1).await;

    let rejected = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(ExecutionEvent::Order(OrderEventAny::Rejected(event))) = rx.recv().await {
                break event;
            }
        }
    })
    .await
    .expect("Rate-limit rejection should emit OrderRejected immediately");

    assert_eq!(rejected.client_order_id, client_order_id);
    assert_eq!(rejected.account_id, AccountId::from("BINANCE-001"));
    assert_eq!(
        rejected.reason.as_str(),
        "submit-order-error: Binance error -1015 (HTTP 429): Too many new orders; current limit is 100 orders per 10 SECOND."
    );
}

#[rstest]
#[tokio::test]
async fn test_order_list_rate_limit_rejection_emits_order_rejected_for_each_child() {
    let (client, mut rx, cache, request_count) =
        connected_client_with_command_responses(CommandResponses {
            submit: CommandResponse::VenueReject {
                code: ORDER_RATE_LIMIT_CODE,
                msg: "Too many new orders; current limit is 100 orders per 10 SECOND.",
            },
            ..Default::default()
        })
        .await;

    let orders = add_spot_oco_orders_to_cache(&cache);
    client
        .submit_order_list(submit_order_list_command(&orders))
        .unwrap();

    wait_for_command_requests(&request_count, 1).await;

    let mut rejected = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        while rejected.len() < 2 {
            if let Some(ExecutionEvent::Order(OrderEventAny::Rejected(event))) = rx.recv().await {
                rejected.push(event);
            }
        }
    })
    .await
    .expect("OCO rate-limit rejection should emit OrderRejected for each child");

    assert_eq!(rejected.len(), 2);
    let ids: std::collections::BTreeSet<_> =
        rejected.iter().map(|event| event.client_order_id).collect();
    let expected: std::collections::BTreeSet<_> =
        orders.iter().map(|order| order.client_order_id()).collect();
    assert_eq!(ids, expected);
    assert!(rejected.iter().all(|event| {
        event.reason.as_str()
            == "submit-order-list-error: Binance error -1015 (HTTP 429): Too many new orders; current limit is 100 orders per 10 SECOND."
    }));
}

#[rstest]
#[case(
    BINANCE_UNEXPECTED_RESPONSE_CODE,
    "An unexpected response was received from the message bus"
)]
#[case(
    BINANCE_STATUS_UNKNOWN_CODE,
    "Timeout waiting for response from backend server"
)]
#[tokio::test]
async fn test_unknown_status_submit_rejection_does_not_emit_order_rejected(
    #[case] code: i64,
    #[case] msg: &'static str,
) {
    let (client, mut rx, cache, request_count) =
        connected_client_with_command_responses(CommandResponses {
            submit: CommandResponse::VenueReject { code, msg },
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new("status-unknown-submit-test-001");
    let order_any = add_limit_order_to_cache(&cache, client_order_id);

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
async fn test_submit_response_parse_failure_does_not_emit_order_rejected() {
    let (client, mut rx, cache, request_count) =
        connected_client_with_command_responses(CommandResponses {
            submit: CommandResponse::MalformedSuccess,
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new("parse-fail-submit-test-001");
    let order_any = add_limit_order_to_cache(&cache, client_order_id);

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
                code: -2010,
                msg: "Order would immediately match and take",
            },
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new("venue-submit-reject-test-001");
    let order_any = add_limit_order_to_cache(&cache, client_order_id);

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
            assert!(event.reason.contains("Order would immediately match"));
        }
        other => panic!("Expected Rejected event, was {other:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_submit_order_denies_reduce_only() {
    let (client, mut rx, cache, request_count) =
        connected_client_with_command_responses(CommandResponses::default()).await;

    while rx.try_recv().is_ok() {}

    let client_order_id = ClientOrderId::new("reduce-only-test-001");
    let order = add_limit_order_for_instrument_to_cache(
        &cache,
        test_instrument_id(),
        client_order_id,
        true,
    );

    client.submit_order(submit_order_command(&order)).unwrap();

    let event = rx.try_recv().expect("missing OrderDenied");
    let ExecutionEvent::Order(OrderEventAny::Denied(denied)) = event else {
        panic!("Expected OrderDenied, was {event:?}");
    };
    assert_eq!(denied.client_order_id, client_order_id);
    assert_eq!(denied.reason, "UNSUPPORTED_REDUCE_ONLY");
    assert!(rx.try_recv().is_err());
    assert_eq!(request_count.load(Ordering::Relaxed), 0);
}

#[rstest]
#[tokio::test]
async fn test_local_submit_failure_emits_order_rejected() {
    let (client, mut rx, cache, request_count) =
        connected_client_with_command_responses(CommandResponses::default()).await;

    let client_order_id = ClientOrderId::new("local-submit-reject-test-001");
    let order_any = add_limit_order_for_instrument_to_cache(
        &cache,
        InstrumentId::from("ETHUSDT.BINANCE"),
        client_order_id,
        false,
    );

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
            assert_eq!(
                event.reason,
                "submit-order-error: Validation error: Instrument ETHUSDT not in cache",
            );
        }
        other => panic!("Expected Rejected event, was {other:?}"),
    }

    assert_eq!(request_count.load(Ordering::Relaxed), 0);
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
    add_limit_order_to_cache(&cache, client_order_id);

    client
        .cancel_order(cancel_order_command(client_order_id))
        .unwrap();

    wait_for_command_requests(&request_count, 1).await;

    assert_no_order_event_matching(&mut rx, |event| {
        matches!(
            event,
            OrderEventAny::CancelRejected(event) if event.client_order_id == client_order_id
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
                code: -2011,
                msg: "Unknown order sent",
            },
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new("venue-cancel-reject-test-001");
    add_limit_order_to_cache(&cache, client_order_id);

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
            assert!(event.reason.contains("Unknown order sent"));
        }
        other => panic!("Expected CancelRejected event, was {other:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_local_cancel_failure_does_not_emit_cancel_rejected() {
    let (client, mut rx, cache, request_count) =
        connected_client_with_command_responses(CommandResponses::default()).await;

    let client_order_id = ClientOrderId::new("local-cancel-invalid-test-001");
    add_limit_order_to_cache(&cache, client_order_id);

    let cancel_cmd = CancelOrder::new(
        test_trader_id(),
        Some(*BINANCE_CLIENT_ID),
        test_strategy_id(),
        test_instrument_id(),
        client_order_id,
        Some(VenueOrderId::from("not-a-number")),
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    client.cancel_order(cancel_cmd).unwrap();

    wait_for_command_requests(&request_count, 1).await;

    assert_no_order_event_matching(&mut rx, |event| {
        matches!(
            event,
            OrderEventAny::CancelRejected(event) if event.client_order_id == client_order_id
        )
    })
    .await;
}

#[rstest]
#[tokio::test]
async fn test_ambiguous_modify_failure_does_not_emit_modify_rejected() {
    let (client, mut rx, cache, request_count) =
        connected_client_with_command_responses(CommandResponses {
            modify: CommandResponse::AmbiguousFailure,
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new("ambiguous-modify-test-001");
    add_limit_order_to_cache(&cache, client_order_id);

    client
        .modify_order(modify_order_command(client_order_id))
        .unwrap();

    wait_for_command_requests(&request_count, 1).await;

    assert_no_order_event_matching(&mut rx, |event| {
        matches!(
            event,
            OrderEventAny::ModifyRejected(event) if event.client_order_id == client_order_id
        )
    })
    .await;
}

#[rstest]
#[tokio::test]
async fn test_modify_response_parse_failure_does_not_emit_modify_rejected() {
    let (client, mut rx, cache, request_count) =
        connected_client_with_command_responses(CommandResponses {
            modify: CommandResponse::MalformedSuccess,
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new("parse-fail-modify-test-001");
    add_limit_order_to_cache(&cache, client_order_id);

    client
        .modify_order(modify_order_command(client_order_id))
        .unwrap();

    wait_for_command_requests(&request_count, 1).await;

    assert_no_order_event_matching(&mut rx, |event| {
        matches!(
            event,
            OrderEventAny::ModifyRejected(event) if event.client_order_id == client_order_id
        )
    })
    .await;
}

#[rstest]
#[tokio::test]
async fn test_explicit_venue_modify_rejection_emits_modify_rejected() {
    let (client, mut rx, cache, _request_count) =
        connected_client_with_command_responses(CommandResponses {
            modify: CommandResponse::VenueReject {
                code: -2010,
                msg: "Cancel replace order failed",
            },
            ..Default::default()
        })
        .await;

    let client_order_id = ClientOrderId::new("venue-modify-reject-test-001");
    add_limit_order_to_cache(&cache, client_order_id);

    client
        .modify_order(modify_order_command(client_order_id))
        .unwrap();

    match recv_until(&mut rx, |event| {
        matches!(
            event,
            ExecutionEvent::Order(OrderEventAny::ModifyRejected(event))
                if event.client_order_id == client_order_id
        )
    })
    .await
    {
        ExecutionEvent::Order(OrderEventAny::ModifyRejected(event)) => {
            assert_eq!(event.client_order_id, client_order_id);
            assert!(event.reason.contains("Cancel replace order failed"));
        }
        other => panic!("Expected ModifyRejected event, was {other:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_local_modify_failure_emits_modify_denied() {
    let (client, mut rx, cache, _request_count) =
        connected_client_with_command_responses(CommandResponses::default()).await;

    let client_order_id = ClientOrderId::new("local-modify-reject-test-001");
    add_limit_order_to_cache(&cache, client_order_id);

    let modify_cmd = ModifyOrder::new(
        test_trader_id(),
        Some(*BINANCE_CLIENT_ID),
        test_strategy_id(),
        test_instrument_id(),
        client_order_id,
        None,
        Some(Quantity::from("0.002")),
        Some(Price::from("51000.00")),
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    client.modify_order(modify_cmd).unwrap();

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
async fn test_batch_cancel_failure_preserves_owning_strategies() {
    let (client, mut rx, _cache, request_count) =
        connected_client_with_command_responses(CommandResponses {
            cancel: CommandResponse::VenueReject {
                code: -2011,
                msg: "Unknown order sent",
            },
            ..Default::default()
        })
        .await;

    while rx.try_recv().is_ok() {}

    let cancels = ["S-001", "S-002"]
        .into_iter()
        .enumerate()
        .map(|(index, owner)| {
            CancelOrder::new(
                test_trader_id(),
                Some(*BINANCE_CLIENT_ID),
                StrategyId::from(owner),
                test_instrument_id(),
                ClientOrderId::from(format!("O-SPOT-BATCH-{index}")),
                Some(VenueOrderId::from(format!("{}", 3000 + index))),
                nautilus_core::UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            )
        })
        .collect::<Vec<_>>();

    client
        .batch_cancel_orders(BatchCancelOrders::new(
            test_trader_id(),
            Some(*BINANCE_CLIENT_ID),
            StrategyId::from("S-001"),
            test_instrument_id(),
            cancels.clone(),
            nautilus_core::UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();

    // Spot has no batch cancel endpoint, so each cancel goes out individually.
    wait_for_command_requests(&request_count, 2).await;

    let mut actual = Vec::new();

    for _ in &cancels {
        match recv_until(&mut rx, |event| {
            matches!(
                event,
                ExecutionEvent::Order(OrderEventAny::CancelRejected(_))
            )
        })
        .await
        {
            ExecutionEvent::Order(OrderEventAny::CancelRejected(rejected)) => {
                actual.push((rejected.client_order_id, rejected.strategy_id));
            }
            other => panic!("Expected CancelRejected event, was {other:?}"),
        }
    }

    let mut expected = cancels
        .iter()
        .map(|cancel| (cancel.client_order_id, cancel.strategy_id))
        .collect::<Vec<_>>();

    actual.sort();
    expected.sort();

    assert_eq!(actual, expected);
    assert_eq!(request_count.load(Ordering::Relaxed), 2);
}

#[rstest]
#[case::buy(Some(OrderSide::Buy), vec![0, 2])]
#[case::sell(Some(OrderSide::Sell), vec![1, 3])]
#[tokio::test]
async fn test_sided_cancel_all_cancels_matching_side_individually(
    #[case] order_side: Option<OrderSide>,
    #[case] expected_indices: Vec<usize>,
) {
    let (client, mut rx, cache, request_count) =
        connected_client_with_command_responses(CommandResponses {
            cancel: CommandResponse::VenueReject {
                code: -2011,
                msg: "Unknown order sent",
            },
            ..Default::default()
        })
        .await;

    while rx.try_recv().is_ok() {}

    let instrument_id = test_instrument_id();
    let other_instrument_id = InstrumentId::from("ETHUSDT.BINANCE");
    let mut orders = Vec::new();

    for (index, (instrument, owner, side, open)) in [
        (instrument_id, "S-001", OrderSide::Buy, true),
        (instrument_id, "S-001", OrderSide::Sell, true),
        (instrument_id, "S-002", OrderSide::Buy, true),
        (instrument_id, "S-002", OrderSide::Sell, true),
        (other_instrument_id, "S-001", OrderSide::Buy, true),
        (other_instrument_id, "S-002", OrderSide::Sell, true),
        (instrument_id, "S-001", OrderSide::Buy, false),
        (instrument_id, "S-002", OrderSide::Sell, false),
    ]
    .into_iter()
    .enumerate()
    {
        orders.push(add_accepted_limit_order_to_cache(
            &cache,
            instrument,
            ClientOrderId::from(format!("O-SPOT-SIDED-{index}")),
            StrategyId::from(owner),
            side,
            VenueOrderId::from(format!("{}", 4000 + index)),
            open,
        ));
    }

    client
        .cancel_all_orders(CancelAllOrders::new(
            test_trader_id(),
            Some(*BINANCE_CLIENT_ID),
            StrategyId::from("S-001"),
            instrument_id,
            order_side,
            nautilus_core::UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();

    wait_for_command_requests(&request_count, 2).await;

    let mut actual = Vec::new();

    for _ in &expected_indices {
        match recv_until(&mut rx, |event| {
            matches!(
                event,
                ExecutionEvent::Order(OrderEventAny::CancelRejected(_))
            )
        })
        .await
        {
            ExecutionEvent::Order(OrderEventAny::CancelRejected(rejected)) => {
                actual.push((rejected.client_order_id, rejected.strategy_id));
            }
            other => panic!("Expected CancelRejected event, was {other:?}"),
        }
    }

    let mut expected = expected_indices
        .iter()
        .map(|&index| {
            let (client_order_id, strategy_id) = &orders[index];
            (*client_order_id, *strategy_id)
        })
        .collect::<Vec<_>>();

    actual.sort();
    expected.sort();

    assert_eq!(actual, expected);
    assert_eq!(request_count.load(Ordering::Relaxed), 2);
    assert_no_order_event_matching(&mut rx, |event| {
        matches!(event, OrderEventAny::CancelRejected(_))
    })
    .await;
}

#[rstest]
#[tokio::test]
async fn test_sided_cancel_all_with_empty_cache_sends_nothing() {
    let (client, mut rx, cache, request_count) =
        connected_client_with_command_responses(CommandResponses::default()).await;

    while rx.try_recv().is_ok() {}

    let instrument_id = test_instrument_id();
    assert!(
        cache
            .borrow()
            .orders_open(None, Some(&instrument_id), None, None, None)
            .is_empty()
    );

    client
        .cancel_all_orders(CancelAllOrders::new(
            test_trader_id(),
            Some(*BINANCE_CLIENT_ID),
            StrategyId::from("S-001"),
            instrument_id,
            Some(OrderSide::Buy),
            nautilus_core::UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();

    assert_no_order_event_matching(&mut rx, |event| {
        matches!(event, OrderEventAny::CancelRejected(_))
    })
    .await;
    assert_eq!(request_count.load(Ordering::Relaxed), 0);
    assert!(rx.try_recv().is_err());
}

fn add_accepted_limit_order_to_cache(
    cache: &Rc<RefCell<Cache>>,
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
    strategy_id: StrategyId,
    side: OrderSide,
    venue_order_id: VenueOrderId,
    open: bool,
) -> (ClientOrderId, StrategyId) {
    let order = LimitOrder::new(
        test_trader_id(),
        strategy_id,
        instrument_id,
        client_order_id,
        side,
        Quantity::from("0.001"),
        Price::from("50000.00"),
        TimeInForce::Gtc,
        None,
        true,
        false,
        false,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
    );

    let order_any = OrderAny::Limit(order);
    cache
        .borrow_mut()
        .add_order(order_any.clone(), None, None, false)
        .unwrap();

    let account_id = AccountId::from("BINANCE-001");
    let accepted = TestOrderEventStubs::accepted(&order_any, account_id, venue_order_id);
    let order_any = cache.borrow_mut().update_order(&accepted).unwrap();

    if !open {
        let canceled = TestOrderEventStubs::canceled(&order_any, account_id, Some(venue_order_id));
        cache.borrow_mut().update_order(&canceled).unwrap();
    }

    (client_order_id, strategy_id)
}

#[rstest]
#[case::disconnect("disconnect")]
#[case::reset("reset")]
#[case::dispose("dispose")]
#[tokio::test]
async fn test_connect_disconnect_reconnect(#[case] shutdown: &str) {
    let addr = start_exec_test_server().await;
    let base_url = format!("http://{addr}");
    let (system_tx, mut system_rx) = tokio::sync::mpsc::unbounded_channel();
    replace_system_event_sender(system_tx);

    let registry = SocketReconnectRegistry::default();
    let (mut client, _rx, cache) = registry.scope(|| create_test_execution_client(base_url));
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.connect().await.unwrap();
    let event = tokio::time::timeout(Duration::from_secs(5), system_rx.recv())
        .await
        .expect("timed out waiting for socket state change")
        .expect("system event channel closed");
    let SystemEvent::SocketState(change) = event;
    let endpoint = ustr::Ustr::from("binance-spot-trading");
    let handle = registry.handle(*BINANCE_CLIENT_ID, endpoint).unwrap();

    assert!(client.is_connected());
    assert_eq!(change.client_id, *BINANCE_CLIENT_ID);
    assert_eq!(change.venue, Some(*BINANCE_VENUE));
    assert_eq!(change.endpoint, endpoint);
    assert_eq!(change.state, SocketState::Connected);
    assert_eq!(
        handle.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted
    );
    let event = tokio::time::timeout(Duration::from_secs(5), system_rx.recv())
        .await
        .expect("timed out waiting for socket state change")
        .expect("system event channel closed");
    let SystemEvent::SocketState(change) = event;
    assert_eq!(change.client_id, *BINANCE_CLIENT_ID);
    assert_eq!(change.venue, Some(*BINANCE_VENUE));
    assert_eq!(change.endpoint, endpoint);
    assert_eq!(change.state, SocketState::Disconnected);

    match shutdown {
        "reset" => client.reset().unwrap(),
        "dispose" => client.dispose().unwrap(),
        "disconnect" => client.disconnect().await.unwrap(),
        _ => unreachable!(),
    }
    assert!(!client.is_connected());

    client.disconnect().await.unwrap();
    assert!(!client.is_connected());
    assert!(registry.handle(*BINANCE_CLIENT_ID, endpoint).is_none());

    // Reconnect
    client.connect().await.unwrap();
    assert!(client.is_connected());
}

#[rstest]
#[tokio::test]
async fn test_query_account_does_not_block_within_runtime() {
    let addr = start_exec_test_server().await;
    let base_url = format!("http://{addr}");

    let (mut client, mut rx, cache) = create_test_execution_client(base_url);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.start().unwrap();
    client.connect().await.unwrap();

    let query_cmd = QueryAccount::new(
        TraderId::from("TESTER-001"),
        Some(*BINANCE_CLIENT_ID),
        AccountId::from("BINANCE-001"),
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
    );

    let result = client.query_account(query_cmd);
    result.unwrap();

    wait_until_async(
        || {
            let found = rx
                .try_recv()
                .is_ok_and(|e| matches!(e, ExecutionEvent::Account(_)));
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;
}

#[rstest]
#[tokio::test]
async fn test_query_order_missing_order_emits_no_order_report() {
    let order_query_received = Arc::new(tokio::sync::Notify::new());
    let addr =
        start_exec_test_server_with_order_query_signal(Some(order_query_received.clone())).await;
    let base_url = format!("http://{addr}");

    let (mut client, mut rx, cache) = create_test_execution_client(base_url);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.start().unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let query_cmd = QueryOrder::new(
        TraderId::from("TESTER-001"),
        Some(*BINANCE_CLIENT_ID),
        StrategyId::from("TEST-STRATEGY"),
        InstrumentId::from("BTCUSDT.BINANCE"),
        ClientOrderId::new("missing-order-001"),
        Some(VenueOrderId::from("99999")),
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
    );

    client.query_order(query_cmd).unwrap();

    tokio::time::timeout(Duration::from_secs(10), order_query_received.notified())
        .await
        .expect("Timed out waiting for authenticated order query");

    assert_no_event_matching(&mut rx, |event| {
        matches!(event, ExecutionEvent::Report(ExecutionReport::Order(_)))
    })
    .await;
}

async fn connected_client_with_command_responses(
    responses: CommandResponses,
) -> (
    BinanceSpotExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
    Arc<AtomicUsize>,
) {
    let (addr, request_count) = start_exec_test_server_with_command_responses(responses).await;
    let base_url = format!("http://{addr}");

    let (mut client, rx, cache) = create_test_execution_client(base_url);
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.start().unwrap();
    client.connect().await.unwrap();

    (client, rx, cache, request_count)
}

fn add_limit_order_to_cache(
    cache: &Rc<RefCell<Cache>>,
    client_order_id: ClientOrderId,
) -> OrderAny {
    add_limit_order_for_instrument_to_cache(cache, test_instrument_id(), client_order_id, false)
}

fn add_limit_order_for_instrument_to_cache(
    cache: &Rc<RefCell<Cache>>,
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
    reduce_only: bool,
) -> OrderAny {
    let order = LimitOrder::new(
        test_trader_id(),
        test_strategy_id(),
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Quantity::from("0.001"),
        Price::from("50000.00"),
        TimeInForce::Gtc,
        None,
        true,
        reduce_only,
        false,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
    );

    let order_any = OrderAny::Limit(order);
    cache
        .borrow_mut()
        .add_order(order_any.clone(), None, None, false)
        .unwrap();
    order_any
}

fn add_gtd_limit_order_to_cache(
    cache: &Rc<RefCell<Cache>>,
    client_order_id: ClientOrderId,
) -> OrderAny {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let order = LimitOrder::new(
        test_trader_id(),
        test_strategy_id(),
        test_instrument_id(),
        client_order_id,
        OrderSide::Buy,
        Quantity::from("0.001"),
        Price::from("50000.00"),
        TimeInForce::Gtd,
        Some(UnixNanos::from_seconds(now.as_secs() + 1_200)),
        false,
        false,
        false,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
    );
    let order = OrderAny::Limit(order);
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    order
}

fn add_open_order_to_cache(
    cache: &Rc<RefCell<Cache>>,
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
    account_id: AccountId,
    venue_order_id: VenueOrderId,
) {
    add_limit_order_for_instrument_to_cache(cache, instrument_id, client_order_id, false);
    let accepted = OrderAccepted::new(
        test_trader_id(),
        test_strategy_id(),
        instrument_id,
        client_order_id,
        venue_order_id,
        account_id,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        false,
    );
    cache
        .borrow_mut()
        .update_order(&OrderEventAny::Accepted(accepted))
        .unwrap();
}

fn add_spot_oco_orders_to_cache(cache: &Rc<RefCell<Cache>>) -> Vec<OrderAny> {
    let order_list_id = OrderListId::from("OL-SPOT-OCO");
    let take_profit_id = ClientOrderId::new("spot-oco-tp");
    let stop_loss_id = ClientOrderId::new("spot-oco-sl");

    let take_profit = OrderAny::Limit(LimitOrder::new(
        test_trader_id(),
        test_strategy_id(),
        test_instrument_id(),
        take_profit_id,
        OrderSide::Sell,
        Quantity::from("0.001"),
        Price::from("60000.00"),
        TimeInForce::Gtc,
        None,
        true,
        false,
        false,
        None,
        None,
        None,
        Some(ContingencyType::Oco),
        Some(order_list_id),
        Some(vec![stop_loss_id]),
        None,
        None,
        None,
        None,
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
    ));

    let stop_loss = OrderAny::StopLimit(StopLimitOrder::new(
        test_trader_id(),
        test_strategy_id(),
        test_instrument_id(),
        stop_loss_id,
        OrderSide::Sell,
        Quantity::from("0.001"),
        Price::from("49000.00"),
        Price::from("50000.00"),
        TriggerType::Default,
        TimeInForce::Gtc,
        None,
        false,
        false,
        false,
        None,
        None,
        None,
        Some(ContingencyType::Oco),
        Some(order_list_id),
        Some(vec![take_profit_id]),
        None,
        None,
        None,
        None,
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
    ));

    let orders = vec![take_profit, stop_loss];
    for order in &orders {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    orders
}

fn submit_order_command(order: &OrderAny) -> SubmitOrder {
    SubmitOrder::new(
        test_trader_id(),
        Some(*BINANCE_CLIENT_ID),
        test_strategy_id(),
        test_instrument_id(),
        order.client_order_id(),
        order.init_event().clone(),
        None,
        None,
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None,
    )
}

async fn submit_order_when_ready(client: &BinanceSpotExecutionClient, order: &OrderAny) {
    wait_until_async(
        || {
            let result = client.submit_order(submit_order_command(order));
            async move {
                match result {
                    Ok(()) => true,
                    Err(e) if e.to_string() == "Binance Spot user data stream is not active" => {
                        false
                    }
                    Err(e) => panic!("Unexpected submit error after reconnect setup: {e}"),
                }
            }
        },
        Duration::from_secs(5),
    )
    .await;
}

fn submit_order_list_command(orders: &[OrderAny]) -> SubmitOrderList {
    let order_list = OrderList::new(
        OrderListId::from("OL-SPOT-TEST"),
        test_instrument_id(),
        test_strategy_id(),
        orders.iter().map(|order| order.client_order_id()).collect(),
        UnixNanos::default(),
    );
    let order_inits = orders
        .iter()
        .map(|order| order.init_event().clone())
        .collect();

    SubmitOrderList::new(
        test_trader_id(),
        Some(*BINANCE_CLIENT_ID),
        test_strategy_id(),
        order_list,
        order_inits,
        None,
        None,
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None,
    )
}

fn cancel_order_command(client_order_id: ClientOrderId) -> CancelOrder {
    CancelOrder::new(
        test_trader_id(),
        Some(*BINANCE_CLIENT_ID),
        test_strategy_id(),
        test_instrument_id(),
        client_order_id,
        Some(VenueOrderId::from("12345")),
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    )
}

fn modify_order_command(client_order_id: ClientOrderId) -> ModifyOrder {
    ModifyOrder::new(
        test_trader_id(),
        Some(*BINANCE_CLIENT_ID),
        test_strategy_id(),
        test_instrument_id(),
        client_order_id,
        Some(VenueOrderId::from("12345")),
        Some(Quantity::from("0.002")),
        Some(Price::from("51000.00")),
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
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

async fn wait_for_ws_method(state: &WsSetupState, expected_method: &str) {
    wait_until_async(
        || {
            let state = state.clone();
            async move {
                state
                    .received_methods()
                    .await
                    .iter()
                    .any(|method| method == expected_method)
            }
        },
        Duration::from_secs(5),
    )
    .await;
}

async fn wait_for_ws_method_count(state: &WsSetupState, expected_method: &str, expected: usize) {
    wait_until_async(
        || {
            let state = state.clone();
            async move {
                state
                    .received_methods()
                    .await
                    .iter()
                    .filter(|method| method.as_str() == expected_method)
                    .count()
                    >= expected
            }
        },
        Duration::from_secs(5),
    )
    .await;
}

async fn assert_ws_setup_failure_disconnects_client(
    behavior: WsSetupBehavior,
    expected_methods: &[&str],
    ws_trading_setup_timeout_ms: Option<u64>,
    expected_error: &str,
) {
    let (http_addr, request_count) =
        start_exec_test_server_with_command_responses(CommandResponses::default()).await;
    let (ws_addr, ws_state) = start_ws_setup_test_server(behavior).await;
    let base_url_http = format!("http://{http_addr}");
    let base_url_ws_trading = format!("ws://{ws_addr}/ws-api/v3");

    let (mut client, _rx, cache) = match ws_trading_setup_timeout_ms {
        Some(timeout_ms) => create_test_execution_client_with_ws_trading_timeout(
            base_url_http,
            base_url_ws_trading,
            timeout_ms,
        ),
        None => create_test_execution_client_with_ws_trading(base_url_http, base_url_ws_trading),
    };
    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));

    client.start().unwrap();
    let connect_timeout = match behavior {
        WsSetupBehavior::CompleteSetup
        | WsSetupBehavior::ReconnectAfterUserDataSubscribe
        | WsSetupBehavior::ReconnectRejectSessionLogon
        | WsSetupBehavior::ReconnectRejectUserDataSubscribe
        | WsSetupBehavior::ReconnectThenIgnoreExplicitSessionLogon
        | WsSetupBehavior::RejectFirstSessionLogon => {
            unreachable!("complete setup is not a setup failure")
        }
        WsSetupBehavior::IgnoreSessionLogon | WsSetupBehavior::IgnoreUserDataSubscribe => {
            Duration::from_secs(2)
        }
        WsSetupBehavior::RejectSessionLogon | WsSetupBehavior::RejectUserDataSubscribe => {
            Duration::from_secs(5)
        }
    };
    let error = tokio::time::timeout(connect_timeout, client.connect())
        .await
        .expect("Connect should finish before setup timeout")
        .unwrap_err();
    assert!(!client.is_connected());
    assert_eq!(error.to_string(), expected_error);
    assert_eq!(request_count.load(Ordering::Relaxed), 0);

    let expected_methods = expected_methods
        .iter()
        .map(|method| (*method).to_string())
        .collect::<Vec<_>>();
    assert_eq!(ws_state.received_methods().await, expected_methods);
}

async fn assert_no_order_event_matching<F>(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    predicate: F,
) where
    F: Fn(&OrderEventAny) -> bool,
{
    assert_no_event_matching(rx, |event| {
        if let ExecutionEvent::Order(order_event) = event {
            predicate(order_event)
        } else {
            false
        }
    })
    .await;
}

fn is_submit_result_event(event: &OrderEventAny, client_order_ids: &[ClientOrderId]) -> bool {
    match event {
        OrderEventAny::Accepted(event) => client_order_ids.contains(&event.client_order_id),
        OrderEventAny::Filled(event) => client_order_ids.contains(&event.client_order_id),
        OrderEventAny::Rejected(event) => client_order_ids.contains(&event.client_order_id),
        _ => false,
    }
}

async fn assert_no_event_matching<F>(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    predicate: F,
) where
    F: Fn(&ExecutionEvent) -> bool,
{
    let unexpected = tokio::time::timeout(Duration::from_millis(500), async {
        loop {
            let event = rx.recv().await.expect("Execution event channel closed");
            if predicate(&event) {
                return event;
            }
        }
    })
    .await;

    if let Ok(event) = unexpected {
        panic!("Unexpected execution event: {event:?}");
    }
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
    .expect("Timed out waiting for matching execution event")
}

fn test_trader_id() -> TraderId {
    TraderId::from("TESTER-001")
}

fn test_strategy_id() -> StrategyId {
    StrategyId::from("TEST-STRATEGY")
}

fn test_instrument_id() -> InstrumentId {
    InstrumentId::from("BTCUSDT.BINANCE")
}

#[rstest]
#[tokio::test]
async fn test_tagged_lookup_failure_is_denied_before_submission(
    #[values(false, true)] websocket: bool,
    #[values(false, true)] modify: bool,
    #[values(false, true)] invalid_response: bool,
) {
    let mutations = Arc::new(AtomicUsize::new(0));
    let captured = mutations.clone();

    let app = create_exec_test_router(None).layer(axum::middleware::from_fn(
        move |request: axum::extract::Request, next: axum::middleware::Next| {
            let captured = captured.clone();
            async move {
                if request.uri().path() == "/api/v3/order"
                    && request.method() == axum::http::Method::GET
                {
                    return if invalid_response {
                        axum::Json(serde_json::json!({"invalid": "order response"})).into_response()
                    } else {
                        unauthorized_response().into_response()
                    };
                }

                if request.uri().path() == "/api/v3/order/cancelReplace"
                    || (request.uri().path() == "/api/v3/order"
                        && request.method() == axum::http::Method::DELETE)
                {
                    captured.fetch_add(1, Ordering::Relaxed);
                }

                next.run(request).await
            }
        },
    ));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());

    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let (ws_addr, ws_state) = start_ws_setup_test_server(WsSetupBehavior::CompleteSetup).await;

    let (mut client, mut rx, cache) = if websocket {
        create_test_execution_client_with_ws_trading(base_url, format!("ws://{ws_addr}/ws-api/v3"))
    } else {
        create_test_execution_client(base_url)
    };

    add_test_account_to_cache(&cache, AccountId::from("BINANCE-001"));
    client.start().unwrap();
    client.connect().await.unwrap();
    let client_order_id = ClientOrderId::new("O-20260922-160119-V2-000-8");
    add_limit_order_to_cache(&cache, client_order_id);

    if modify {
        client
            .modify_order(modify_order_command(client_order_id))
            .unwrap();
    } else {
        let mut command = cancel_order_command(client_order_id);
        command.venue_order_id = None;
        client.cancel_order(command).unwrap();
    }

    let event = recv_until(&mut rx, |event| match event {
        ExecutionEvent::Order(OrderEventAny::ModifyDenied(event)) => {
            modify && event.client_order_id == client_order_id
        }
        ExecutionEvent::Order(OrderEventAny::CancelDenied(event)) => {
            !modify && event.client_order_id == client_order_id
        }
        _ => false,
    })
    .await;

    client.disconnect().await.unwrap();
    server.abort();

    let (actual_id, reason) = match event {
        ExecutionEvent::Order(OrderEventAny::ModifyDenied(event)) => {
            (event.client_order_id, event.reason)
        }
        ExecutionEvent::Order(OrderEventAny::CancelDenied(event)) => {
            (event.client_order_id, event.reason)
        }
        _ => panic!("Expected denial"),
    };

    assert_eq!(actual_id, client_order_id);
    assert!(reason.contains("before submission"));
    assert_eq!(mutations.load(Ordering::Relaxed), 0);
    assert!(
        !ws_state
            .received_methods()
            .await
            .iter()
            .any(|method| method == "order.cancelReplace" || method == "order.cancel")
    );
}
