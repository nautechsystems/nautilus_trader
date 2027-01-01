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

//! Integration tests for `OKXExecutionClient`.

use std::{
    cell::RefCell,
    collections::HashMap,
    future::Future,
    net::SocketAddr,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use ahash::AHashMap;
use axum::{
    Json, Router,
    extract::{
        Query, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures_util::StreamExt;
use nautilus_common::{
    cache::Cache,
    clients::{ExecutionClient, ExecutionReportTask},
    clock::VirtualClock,
    live::runner::{replace_data_event_sender, set_exec_event_sender},
    messages::{
        DataEvent, ExecutionEvent,
        execution::{
            CancelOrder, ExecutionReport as CommonExecutionReport, GeneratePositionStatusReports,
            ModifyOrder, QueryAccount, QueryOrder, SubmitOrder, SubmitOrderList, TradingCommand,
            report::{
                GenerateFillReports, GenerateFillReportsBuilder, GenerateOrderStatusReport,
                GenerateOrderStatusReports, GenerateOrderStatusReportsBuilder,
                GeneratePositionStatusReportsBuilder,
            },
        },
    },
    msgbus::{self, MessagingSwitchboard, ShareableMessageHandler, TypedIntoHandler},
    testing::wait_until_async,
};
use nautilus_core::{
    AtomicMap, DurationNanos, UUID4, UnixNanos, params::Params, time::get_atomic_clock_realtime,
};
use nautilus_live::{
    ExecutionClientCore, ExecutionEventEmitter,
    execution::context::OrderIdentity,
    manager::{ExecutionManager, ExecutionManagerConfig},
    runner::AsyncRunner,
};
use nautilus_model::{
    accounts::{AccountAny, MarginAccount},
    data::Data,
    enums::{
        AccountType, LiquiditySide, OmsType, OrderSide, OrderStatus, OrderType, PositionSide,
        TimeInForce, TrailingOffsetType, TriggerType,
    },
    events::{
        AccountState, OrderEventAny, OrderInitialized,
        order::spec::{
            OrderPendingCancelSpec, OrderPendingUpdateSpec, OrderTriggeredSpec, OrderUpdatedSpec,
        },
    },
    identifiers::{
        AccountId, ClientOrderId, InstrumentId, OrderListId, PositionId, StrategyId, Symbol,
        TradeId, TraderId, VenueOrderId,
    },
    instruments::{
        CryptoFuturesSpread, Instrument, InstrumentAny,
        stubs::{
            binary_option, crypto_option_btc_deribit, crypto_perpetual_ethusdt,
            currency_pair_btcusdt, currency_pair_ethusdt,
        },
    },
    orders::{Order, OrderAny, OrderList, OrderTestBuilder, stubs::TestOrderEventStubs},
    position::Position,
    reports::{FillReport, OrderStatusReport, PositionStatusReport},
    types::{AccountBalance, Currency, Money, Price, Quantity},
};
use nautilus_network::http::HttpClient;
use nautilus_okx::{
    common::{
        consts::{
            OKX_CLIENT_ID, OKX_POST_ONLY_CANCEL_REASON, OKX_POST_ONLY_CANCEL_SOURCE,
            OKX_RECONCILIATION_LOOKBACK_DEFAULT_MINS, OKX_RECONCILIATION_LOOKBACK_MAX_MINS,
            OKX_VENUE,
        },
        enums::{
            OKXContractType, OKXEnvironment, OKXInstrumentType, OKXMarginMode, OKXOrderStatus,
            OKXOrderType, OKXSide, OKXTradeMode,
        },
        models::OKXInstrument,
        parse::{parse_instrument_any, parse_spread_instrument},
    },
    config::OKXExecutionClientConfig,
    execution::OKXExecutionClient,
    http::{
        client::{OKXHttpClient, OKXResponse},
        error::OKXHttpError,
        models::{OKXCancelAlgoOrderResponse, OKXSpread, OKXSpreadOrder},
    },
    websocket::{
        dispatch::{
            AlgoCancelContext, WsDispatchState, dispatch_execution_reports, dispatch_ws_message,
            emit_algo_cancel_rejections, emit_batch_cancel_failure,
        },
        enums::{OKXWsChannel, OKXWsOperation},
        error::OKXWsError,
        messages::{
            ExecutionReport, OKXLiquidationWarningMsg, OKXOrderMsg, OKXWebSocketArg, OKXWsFrame,
            OKXWsMessage,
        },
        parse::{FeeCache, FilledQtyCache, OrderStateSnapshot},
    },
};
use rstest::rstest;
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use ustr::Ustr;

const MARGIN_SPOT_PARENT_CLIENT_ORDER_ID: &str = "OEEADEMOSTOPLIMIT001";
const MARGIN_SPOT_PARENT_VENUE_ORDER_ID: &str = "2497956918703120500";
const MARGIN_SPOT_CHILD_VENUE_ORDER_ID: &str = "2497956918703120501";
const MARGIN_SPOT_TRADE_ID: &str = "1518905600";

fn test_emitter() -> (
    ExecutionEventEmitter,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
) {
    let clock = get_atomic_clock_realtime();

    let mut emitter = ExecutionEventEmitter::new(
        clock,
        TraderId::from("TESTER-001"),
        AccountId::from("OKX-001"),
        AccountType::Margin,
        None,
    );

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    emitter.set_sender(tx);
    (emitter, rx)
}

fn make_fill_report(cid: &str) -> FillReport {
    make_fill_report_with_trade_id(cid, "t-1")
}

fn make_order_status_report(cid: &str, status: OrderStatus) -> OrderStatusReport {
    OrderStatusReport::new(
        AccountId::from("OKX-001"),
        InstrumentId::from("ETH-USDT-SWAP.OKX"),
        Some(ClientOrderId::new(cid)),
        VenueOrderId::new("v-1"),
        OrderSide::Buy.into(),
        OrderType::StopMarket,
        TimeInForce::Gtc,
        status,
        Quantity::new(1.0, 0),
        Quantity::zero(0),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        None,
    )
}

fn make_spread_instrument() -> InstrumentAny {
    let instrument = CryptoFuturesSpread::builder()
        .instrument_id(InstrumentId::from("BCH-USDT_BCH-USDT-SWAP.OKX"))
        .raw_symbol(Symbol::from("BCH-USDT_BCH-USDT-SWAP"))
        .underlying(Currency::get_or_create_crypto("BCH"))
        .quote_currency(Currency::USDT())
        .settlement_currency(Currency::USDT())
        .is_inverse(false)
        .strategy_type(Ustr::from("linear"))
        .activation_ns(UnixNanos::default())
        .expiration_ns(UnixNanos::default())
        .price_precision(1)
        .size_precision(2)
        .price_increment(Price::from("0.1"))
        .size_increment(Quantity::from("0.01"))
        .lot_size(Quantity::from("0.01"))
        .min_quantity(Quantity::from("0.01"))
        .ts_event(UnixNanos::default())
        .ts_init(UnixNanos::default())
        .build()
        .unwrap();

    InstrumentAny::CryptoFuturesSpread(instrument)
}

fn spread_instruments_cache() -> AtomicMap<Ustr, InstrumentAny> {
    let instruments = AtomicMap::new();
    instruments.insert(
        Ustr::from("BCH-USDT_BCH-USDT-SWAP"),
        make_spread_instrument(),
    );
    instruments
}

fn load_order_messages(fixture: &str) -> (OKXWebSocketArg, Vec<OKXOrderMsg>) {
    let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("test_data")
        .join(fixture);
    let content = std::fs::read_to_string(path).unwrap();
    let frame: OKXWsFrame = serde_json::from_str(&content).unwrap();

    let OKXWsFrame::Data { arg, data } = frame else {
        panic!("Expected private order data frame");
    };

    let order_msgs = serde_json::from_value(data).unwrap();
    (arg, order_msgs)
}

fn make_spread_order_msg(
    state: OKXOrderStatus,
    client_order_id: ClientOrderId,
    venue_order_id: &str,
) -> OKXSpreadOrder {
    OKXSpreadOrder {
        sprd_id: Ustr::from("BCH-USDT_BCH-USDT-SWAP"),
        ord_id: Ustr::from(venue_order_id),
        cl_ord_id: client_order_id.inner(),
        tag: String::new(),
        side: OKXSide::Buy,
        ord_type: OKXOrderType::Limit,
        sz: "0.01".to_string(),
        px: "1.0".to_string(),
        avg_px: String::new(),
        state,
        acc_fill_sz: "0".to_string(),
        pending_fill_sz: "0".to_string(),
        pending_settle_sz: "0".to_string(),
        canceled_sz: "0".to_string(),
        fill_sz: String::new(),
        fill_px: String::new(),
        trade_id: Ustr::default(),
        cancel_source: String::new(),
        req_id: String::new(),
        amend_result: String::new(),
        code: String::new(),
        msg: String::new(),
        c_time: Some(1_779_648_154_000),
        u_time: Some(1_779_648_155_000),
    }
}

fn dispatch_spread_message(
    message: OKXSpreadOrder,
    emitter: &ExecutionEventEmitter,
    state: &WsDispatchState,
    instruments: &AtomicMap<Ustr, InstrumentAny>,
    filled_qty_cache: &mut FilledQtyCache,
    order_state_cache: &mut AHashMap<ClientOrderId, OrderStateSnapshot>,
) {
    let mut fee_cache = FeeCache::new();
    dispatch_ws_message(
        OKXWsMessage::SpreadOrders(vec![message]),
        emitter,
        state,
        AccountId::from("OKX-001"),
        AccountType::Margin,
        instruments,
        &mut fee_cache,
        filled_qty_cache,
        order_state_cache,
        get_atomic_clock_realtime(),
    );
}

fn track_spread_order(state: &WsDispatchState, client_order_id: ClientOrderId) {
    state.order_identities.insert(
        client_order_id,
        OrderIdentity {
            client_order_id,
            instrument_id: InstrumentId::from("BCH-USDT_BCH-USDT-SWAP.OKX"),
            strategy_id: StrategyId::from("STRATEGY-001"),
            order_side: OrderSide::Buy,
            order_type: OrderType::Limit,
        },
    );
}

fn drain_events(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
) -> Vec<ExecutionEvent> {
    let mut events = Vec::new();
    while let Ok(e) = rx.try_recv() {
        events.push(e);
    }

    events
}

async fn recv_query_order_report(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    expected_client_order_id: Option<ClientOrderId>,
) -> OrderStatusReport {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);

    loop {
        tokio::select! {
            event = rx.recv() => {
                let Some(event) = event else {
                    panic!("event stream closed before query order report");
                };

                if let ExecutionEvent::Report(CommonExecutionReport::Order(report)) = event {
                    assert_eq!(report.client_order_id, expected_client_order_id);
                    return *report;
                }
            }
            () = tokio::time::sleep_until(deadline) => {
                panic!("timed out waiting for query order report for {expected_client_order_id:?}");
            }
        }
    }
}

#[rstest]
fn test_ambiguous_submit_send_failure_does_not_emit_order_rejected() {
    let cid = ClientOrderId::new("O-submit-send-failure");
    let (events, state) = dispatch_send_failed_response(
        OKXWsOperation::Order,
        cid,
        OKXWsError::SendFailed("send failed after retries".to_string()),
    );

    assert!(
        !contains_order_event(&events, |event| matches!(event, OrderEventAny::Rejected(_))),
        "ambiguous submit failure should not emit OrderRejected: {events:?}"
    );
    assert!(state.order_identities.contains_key(&cid));
}

#[rstest]
fn test_unsent_submit_send_failure_emits_order_rejected() {
    let cid = ClientOrderId::new("O-submit-handler-unavailable");
    let (events, state) = dispatch_send_failed_response(
        OKXWsOperation::Order,
        cid,
        OKXWsError::HandlerUnavailable("channel closed".to_string()),
    );

    assert!(
        contains_order_event(&events, |event| matches!(
            event,
            OrderEventAny::Rejected(rejected) if rejected.client_order_id == cid
        )),
        "unsent submit failure should emit OrderRejected: {events:?}"
    );
    assert!(!state.order_identities.contains_key(&cid));
}

#[rstest]
fn test_unsent_batch_submit_send_failure_resolves_every_order() {
    let cid_1 = ClientOrderId::new("O-batch-send-failure-1");
    let cid_2 = ClientOrderId::new("O-batch-send-failure-2");
    let (emitter, mut rx) = test_emitter();
    let state = WsDispatchState::default();
    for cid in [cid_1, cid_2] {
        state.order_identities.insert(
            cid,
            OrderIdentity {
                client_order_id: cid,
                instrument_id: InstrumentId::from("ETH-USDT-SWAP.OKX"),
                strategy_id: StrategyId::from("STRATEGY-001"),
                order_side: OrderSide::Buy,
                order_type: OrderType::Limit,
            },
        );
    }

    dispatch_command_response(
        OKXWsMessage::SendFailed {
            request_id: "req-batch-send-failure".to_string(),
            client_order_ids: vec![cid_1, cid_2],
            op: Some(OKXWsOperation::BatchOrders),
            error: OKXWsError::NoActiveClient,
        },
        &emitter,
        &state,
    );

    let events = drain_events(&mut rx);

    for cid in [cid_1, cid_2] {
        assert!(
            contains_order_event(&events, |event| matches!(
                event,
                OrderEventAny::Rejected(rejected) if rejected.client_order_id == cid
            )),
            "unsent batch submit should reject {cid}: {events:?}"
        );
        assert!(!state.order_identities.contains_key(&cid));
    }
}

#[rstest]
fn test_ambiguous_batch_submit_send_failure_emits_no_rejections() {
    let cid_1 = ClientOrderId::new("O-batch-ambiguous-1");
    let cid_2 = ClientOrderId::new("O-batch-ambiguous-2");
    let (emitter, mut rx) = test_emitter();
    let state = WsDispatchState::default();
    for cid in [cid_1, cid_2] {
        state.order_identities.insert(
            cid,
            OrderIdentity {
                client_order_id: cid,
                instrument_id: InstrumentId::from("ETH-USDT-SWAP.OKX"),
                strategy_id: StrategyId::from("STRATEGY-001"),
                order_side: OrderSide::Buy,
                order_type: OrderType::Limit,
            },
        );
    }

    dispatch_command_response(
        OKXWsMessage::SendFailed {
            request_id: "req-batch-ambiguous".to_string(),
            client_order_ids: vec![cid_1, cid_2],
            op: Some(OKXWsOperation::BatchOrders),
            error: OKXWsError::SendFailed("connection reset".to_string()),
        },
        &emitter,
        &state,
    );

    let events = drain_events(&mut rx);
    assert!(
        !contains_order_event(&events, |event| matches!(event, OrderEventAny::Rejected(_))),
        "ambiguous batch submit failure should not emit rejections: {events:?}"
    );

    for cid in [cid_1, cid_2] {
        assert!(state.order_identities.contains_key(&cid));
    }
}

#[rstest]
fn test_unsent_modify_send_failure_emits_order_modify_denied() {
    let cid = ClientOrderId::new("O-modify-handler-unavailable");
    let (events, state) = dispatch_send_failed_response(
        OKXWsOperation::AmendOrder,
        cid,
        OKXWsError::HandlerUnavailable("channel closed".to_string()),
    );

    assert!(
        contains_order_event(&events, |event| matches!(
            event,
            OrderEventAny::ModifyDenied(rejected) if rejected.client_order_id == cid
        )),
        "unsent modify failure should emit OrderModifyDenied: {events:?}"
    );
    assert!(state.order_identities.contains_key(&cid));
}

#[rstest]
fn test_explicit_venue_submit_rejection_emits_order_rejected() {
    let cid = ClientOrderId::new("O-submit-explicit-reject");
    let events = dispatch_explicit_rejection_response(OKXWsOperation::Order, cid);

    assert!(
        contains_order_event(&events, |event| matches!(event, OrderEventAny::Rejected(_))),
        "explicit venue submit rejection should emit OrderRejected: {events:?}"
    );
}

#[rstest]
fn test_retryable_venue_submit_code_does_not_emit_order_rejected() {
    let cid = ClientOrderId::new("O-submit-system-busy");
    let events = dispatch_venue_code_response(OKXWsOperation::Order, cid, "50013", "System busy");

    assert!(
        !contains_order_event(&events, |event| matches!(
            event,
            OrderEventAny::Rejected(rejected) if rejected.client_order_id == cid
        )),
        "retryable venue submit code should not emit OrderRejected: {events:?}"
    );
}

#[rstest]
fn test_missing_venue_submit_code_does_not_emit_order_rejected() {
    let cid = ClientOrderId::new("O-submit-missing-scode");
    let events =
        dispatch_venue_code_response(OKXWsOperation::Order, cid, "", "All operations failed");

    assert!(
        !contains_order_event(&events, |event| matches!(
            event,
            OrderEventAny::Rejected(rejected) if rejected.client_order_id == cid
        )),
        "missing venue sCode should not emit OrderRejected: {events:?}"
    );
}

#[rstest]
fn test_ambiguous_cancel_send_failure_does_not_emit_order_cancel_rejected() {
    let cid = ClientOrderId::new("O-cancel-send-failure");
    let (events, state) = dispatch_send_failed_response(
        OKXWsOperation::CancelOrder,
        cid,
        OKXWsError::SendFailed("send failed after retries".to_string()),
    );

    assert!(
        !contains_order_event(&events, |event| matches!(
            event,
            OrderEventAny::CancelRejected(_)
        )),
        "ambiguous cancel failure should not emit OrderCancelRejected: {events:?}"
    );
    assert!(state.order_identities.contains_key(&cid));
}

#[rstest]
fn test_explicit_venue_cancel_rejection_emits_order_cancel_rejected() {
    let cid = ClientOrderId::new("O-cancel-explicit-reject");
    let events = dispatch_explicit_rejection_response(OKXWsOperation::CancelOrder, cid);

    assert!(
        contains_order_event(&events, |event| matches!(
            event,
            OrderEventAny::CancelRejected(_)
        )),
        "explicit venue cancel rejection should emit OrderCancelRejected: {events:?}"
    );
}

#[rstest]
fn test_ambiguous_modify_send_failure_does_not_emit_order_modify_rejected() {
    let cid = ClientOrderId::new("O-modify-send-failure");
    let (events, state) = dispatch_send_failed_response(
        OKXWsOperation::AmendOrder,
        cid,
        OKXWsError::SendFailed("send failed after retries".to_string()),
    );

    assert!(
        !contains_order_event(&events, |event| matches!(
            event,
            OrderEventAny::ModifyRejected(_)
        )),
        "ambiguous modify failure should not emit OrderModifyRejected: {events:?}"
    );
    assert!(state.order_identities.contains_key(&cid));
}

#[rstest]
fn test_explicit_venue_modify_rejection_emits_order_modify_rejected() {
    let cid = ClientOrderId::new("O-modify-explicit-reject");
    let events = dispatch_explicit_rejection_response(OKXWsOperation::AmendOrder, cid);

    assert!(
        contains_order_event(&events, |event| matches!(
            event,
            OrderEventAny::ModifyRejected(_)
        )),
        "explicit venue modify rejection should emit OrderModifyRejected: {events:?}"
    );
}

#[rstest]
#[tokio::test]
async fn test_local_submit_validation_failure_emits_order_rejected() {
    let addr = start_exec_test_server().await;
    let base_url = format!("http://{addr}");
    let (mut client, mut rx, cache) = create_test_execution_client(&base_url);

    client.start().unwrap();
    let _ = drain_events(&mut rx);

    let client_order_id = ClientOrderId::new("OLOCALSUBMITREJECT1");
    let order = cache_limit_order(&cache, client_order_id);
    let cmd = SubmitOrder::from_order(
        &order,
        TraderId::from("TESTER-001"),
        Some(*OKX_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );

    client.submit_order(cmd).unwrap();

    match recv_order_event_matching(&mut rx, |event| {
        matches!(
            event,
            OrderEventAny::Rejected(rejected) if rejected.client_order_id == client_order_id
        )
    })
    .await
    {
        OrderEventAny::Rejected(rejected) => {
            assert_eq!(rejected.client_order_id, client_order_id);
            assert!(
                rejected.reason.contains("No instIdCode cached"),
                "reason was: {}",
                rejected.reason
            );
        }
        other => panic!("expected OrderRejected event, was {other:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_local_modify_validation_failure_emits_order_modify_denied() {
    let addr = start_exec_test_server().await;
    let base_url = format!("http://{addr}");
    let (mut client, mut rx, cache) = create_test_execution_client(&base_url);

    client.start().unwrap();
    let _ = drain_events(&mut rx);

    let client_order_id = ClientOrderId::new("OLOCALMODIFYREJECT1");
    let order = cache_limit_order(&cache, client_order_id);

    let cmd = ModifyOrder::new(
        TraderId::from("TESTER-001"),
        Some(*OKX_CLIENT_ID),
        order.strategy_id(),
        order.instrument_id(),
        client_order_id,
        Some(VenueOrderId::new("v-1")),
        Some(Quantity::from("2")),
        Some(Price::from("2001.00")),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    client.modify_order(cmd).unwrap();

    match recv_order_event_matching(&mut rx, |event| {
        matches!(
            event,
            OrderEventAny::ModifyDenied(rejected) if rejected.client_order_id == client_order_id
        )
    })
    .await
    {
        OrderEventAny::ModifyDenied(rejected) => {
            assert_eq!(rejected.client_order_id, client_order_id);
            assert!(
                rejected.reason.contains("No instIdCode cached"),
                "reason was: {}",
                rejected.reason
            );
        }
        other => panic!("expected OrderModifyDenied event, was {other:?}"),
    }
}

fn dispatch_send_failed_response(
    op: OKXWsOperation,
    client_order_id: ClientOrderId,
    error: OKXWsError,
) -> (Vec<ExecutionEvent>, WsDispatchState) {
    let (emitter, mut rx) = test_emitter();
    let state = state_with_order_identity(client_order_id, InstrumentId::from("ETH-USDT-SWAP.OKX"));

    dispatch_command_response(
        OKXWsMessage::SendFailed {
            request_id: "req-send-failure".to_string(),
            client_order_ids: vec![client_order_id],
            op: Some(op),
            error,
        },
        &emitter,
        &state,
    );

    (drain_events(&mut rx), state)
}

fn dispatch_explicit_rejection_response(
    op: OKXWsOperation,
    client_order_id: ClientOrderId,
) -> Vec<ExecutionEvent> {
    dispatch_venue_code_response(op, client_order_id, "51000", "Order rejected by venue")
}

fn dispatch_venue_code_response(
    op: OKXWsOperation,
    client_order_id: ClientOrderId,
    s_code: &str,
    s_msg: &str,
) -> Vec<ExecutionEvent> {
    let (emitter, mut rx) = test_emitter();
    let state = state_with_order_identity(client_order_id, InstrumentId::from("ETH-USDT-SWAP.OKX"));

    dispatch_command_response(
        OKXWsMessage::OrderResponse {
            id: Some("req-explicit-reject".to_string()),
            op,
            code: "1".to_string(),
            msg: "All operations failed".to_string(),
            client_order_ids: Vec::new(),
            data: vec![json!({
                "sCode": s_code,
                "sMsg": s_msg,
                "clOrdId": client_order_id.as_str(),
                "ordId": "12345",
            })],
        },
        &emitter,
        &state,
    );

    drain_events(&mut rx)
}

fn dispatch_command_response(
    message: OKXWsMessage,
    emitter: &ExecutionEventEmitter,
    state: &WsDispatchState,
) {
    let instruments = AtomicMap::new();
    let mut fee_cache = FeeCache::new();
    let mut filled_qty_cache = FilledQtyCache::new();
    let mut order_state_cache: AHashMap<ClientOrderId, OrderStateSnapshot> = AHashMap::new();

    dispatch_ws_message(
        message,
        emitter,
        state,
        AccountId::from("OKX-001"),
        AccountType::Margin,
        &instruments,
        &mut fee_cache,
        &mut filled_qty_cache,
        &mut order_state_cache,
        get_atomic_clock_realtime(),
    );
}

fn state_with_order_identity(
    client_order_id: ClientOrderId,
    instrument_id: InstrumentId,
) -> WsDispatchState {
    let state = WsDispatchState::default();
    state.order_identities.insert(
        client_order_id,
        OrderIdentity {
            client_order_id,
            instrument_id,
            strategy_id: StrategyId::from("STRATEGY-001"),
            order_side: OrderSide::Buy,
            order_type: OrderType::Limit,
        },
    );

    state
}

fn contains_order_event<F>(events: &[ExecutionEvent], predicate: F) -> bool
where
    F: Fn(&OrderEventAny) -> bool,
{
    events.iter().any(|event| {
        matches!(
            event,
            ExecutionEvent::Order(order_event) if predicate(order_event)
        )
    })
}

async fn recv_order_event_matching<F>(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    predicate: F,
) -> OrderEventAny
where
    F: Fn(&OrderEventAny) -> bool,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut seen = Vec::new();

    loop {
        tokio::select! {
            event = rx.recv() => {
                let Some(event) = event else {
                    panic!("event stream closed before matching order event, seen: {seen:?}");
                };

                if let ExecutionEvent::Order(order_event) = event {
                    if predicate(&order_event) {
                        return order_event;
                    }

                    seen.push(format!("{order_event:?}"));
                }
            }
            () = tokio::time::sleep_until(deadline) => {
                panic!("timed out waiting for matching order event, seen: {seen:?}");
            }
        }
    }
}

fn cache_limit_order(cache: &Rc<RefCell<Cache>>, client_order_id: ClientOrderId) -> OrderAny {
    let order = build_test_limit_order(InstrumentId::from("ETH-USDT-SWAP.OKX"), client_order_id);
    cache
        .borrow_mut()
        .add_order(order.clone(), None, Some(*OKX_CLIENT_ID), false)
        .unwrap();

    order
}

#[rstest]
fn test_dispatch_order_accepted_passes_through() {
    let (emitter, mut rx) = test_emitter();
    let state = WsDispatchState::default();
    let reports = vec![ExecutionReport::Order(make_order_status_report(
        "O-001",
        OrderStatus::Accepted,
    ))];

    dispatch_execution_reports(reports, &emitter, &state);

    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 1);
    assert!(matches!(events[0], ExecutionEvent::Report(_)));
    assert!(state.contains_accepted(&ClientOrderId::new("O-001")));

    dispatch_execution_reports(
        vec![ExecutionReport::Order(make_order_status_report(
            "O-001",
            OrderStatus::Accepted,
        ))],
        &emitter,
        &state,
    );
    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 1);
    assert!(matches!(events[0], ExecutionEvent::Report(_)));
}

#[rstest]
fn test_dispatch_order_triggered_passes_through() {
    let (emitter, mut rx) = test_emitter();
    let state = WsDispatchState::default();
    let reports = vec![ExecutionReport::Order(make_order_status_report(
        "O-001",
        OrderStatus::Triggered,
    ))];

    dispatch_execution_reports(reports, &emitter, &state);

    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 1);
    assert!(matches!(events[0], ExecutionEvent::Report(_)));
    assert!(state.contains_triggered(&ClientOrderId::new("O-001")));
}

#[rstest]
fn test_dispatch_fill_report_passes_through() {
    let (emitter, mut rx) = test_emitter();
    let state = WsDispatchState::default();
    let reports = vec![ExecutionReport::Fill(make_fill_report("O-001"))];

    dispatch_execution_reports(reports, &emitter, &state);

    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 1);
    assert!(matches!(events[0], ExecutionEvent::Report(_)));
    assert!(state.contains_filled(&ClientOrderId::new("O-001")));
}

#[rstest]
fn test_dispatch_order_accepted_skipped_when_already_triggered() {
    let (emitter, mut rx) = test_emitter();
    let state = WsDispatchState::default();
    state.insert_triggered(ClientOrderId::new("O-001"));

    let reports = vec![ExecutionReport::Order(make_order_status_report(
        "O-001",
        OrderStatus::Accepted,
    ))];
    dispatch_execution_reports(reports, &emitter, &state);

    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 0);
}

#[rstest]
fn test_dispatch_order_accepted_skipped_when_already_filled() {
    let (emitter, mut rx) = test_emitter();
    let state = WsDispatchState::default();
    state.insert_filled(ClientOrderId::new("O-001"));

    let reports = vec![ExecutionReport::Order(make_order_status_report(
        "O-001",
        OrderStatus::Accepted,
    ))];
    dispatch_execution_reports(reports, &emitter, &state);

    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 0);
}

#[rstest]
fn test_dispatch_order_triggered_skipped_when_already_filled() {
    let (emitter, mut rx) = test_emitter();
    let state = WsDispatchState::default();
    state.insert_filled(ClientOrderId::new("O-001"));

    let reports = vec![ExecutionReport::Order(make_order_status_report(
        "O-001",
        OrderStatus::Triggered,
    ))];
    dispatch_execution_reports(reports, &emitter, &state);

    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 0);
}

#[rstest]
fn test_dispatch_status_report_filled_records_state() {
    let (emitter, mut rx) = test_emitter();
    let state = WsDispatchState::default();

    let reports = vec![ExecutionReport::Order(make_order_status_report(
        "O-001",
        OrderStatus::Filled,
    ))];
    dispatch_execution_reports(reports, &emitter, &state);

    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 1);
    assert!(state.contains_filled(&ClientOrderId::new("O-001")));
}

#[rstest]
fn test_dispatch_dedup_does_not_affect_different_orders() {
    let (emitter, mut rx) = test_emitter();
    let state = WsDispatchState::default();
    state.insert_filled(ClientOrderId::new("O-001"));

    let reports = vec![ExecutionReport::Order(make_order_status_report(
        "O-002",
        OrderStatus::Accepted,
    ))];
    dispatch_execution_reports(reports, &emitter, &state);

    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 1);
}

#[rstest]
fn test_dispatch_full_lifecycle_stale_accepted_skipped() {
    let (emitter, mut rx) = test_emitter();
    let state = WsDispatchState::default();

    // 1. Triggered arrives first (from business WS)
    dispatch_execution_reports(
        vec![ExecutionReport::Order(make_order_status_report(
            "O-001",
            OrderStatus::Triggered,
        ))],
        &emitter,
        &state,
    );

    // 2. Fill arrives (from private WS)
    dispatch_execution_reports(
        vec![ExecutionReport::Fill(make_fill_report("O-001"))],
        &emitter,
        &state,
    );

    // 3. Stale Accepted arrives late (from private WS)
    dispatch_execution_reports(
        vec![ExecutionReport::Order(make_order_status_report(
            "O-001",
            OrderStatus::Accepted,
        ))],
        &emitter,
        &state,
    );

    // 4. Stale Triggered arrives late (from private WS)
    dispatch_execution_reports(
        vec![ExecutionReport::Order(make_order_status_report(
            "O-001",
            OrderStatus::Triggered,
        ))],
        &emitter,
        &state,
    );

    let events = drain_events(&mut rx);
    // Only the first Triggered report and the Fill should have been emitted
    assert_eq!(events.len(), 2);
}

#[rstest]
fn test_dispatch_status_report_accepted_skipped_when_canceled() {
    let (emitter, mut rx) = test_emitter();
    let state = WsDispatchState::default();

    dispatch_execution_reports(
        vec![ExecutionReport::Order(make_order_status_report(
            "O-001",
            OrderStatus::Canceled,
        ))],
        &emitter,
        &state,
    );

    // Stale Accepted replayed after cancel must be dropped, not forwarded.
    dispatch_execution_reports(
        vec![ExecutionReport::Order(make_order_status_report(
            "O-001",
            OrderStatus::Accepted,
        ))],
        &emitter,
        &state,
    );

    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 1);
    assert!(state.contains_terminal(&ClientOrderId::new("O-001")));
}

#[rstest]
fn test_dispatch_spread_order_accept_then_cancel() {
    let (emitter, mut rx) = test_emitter();
    let state = WsDispatchState::default();
    let instruments = spread_instruments_cache();
    let mut filled_qty_cache = FilledQtyCache::new();
    let mut order_state_cache = AHashMap::new();
    let cid = ClientOrderId::new("OSPRD001");
    let venue_order_id = "3386544889978159104";
    track_spread_order(&state, cid);
    assert_eq!(
        state.order_identities.get(&cid).map(|entry| *entry),
        Some(OrderIdentity {
            client_order_id: cid,
            instrument_id: InstrumentId::from("BCH-USDT_BCH-USDT-SWAP.OKX"),
            strategy_id: StrategyId::from("STRATEGY-001"),
            order_side: OrderSide::Buy,
            order_type: OrderType::Limit,
        })
    );

    dispatch_spread_message(
        make_spread_order_msg(OKXOrderStatus::Live, cid, venue_order_id),
        &emitter,
        &state,
        &instruments,
        &mut filled_qty_cache,
        &mut order_state_cache,
    );

    let accepted = drain_events(&mut rx);
    assert_eq!(accepted.len(), 1);

    match &accepted[0] {
        ExecutionEvent::Order(OrderEventAny::Accepted(event)) => {
            assert_eq!(event.client_order_id, cid);
            assert_eq!(event.venue_order_id, VenueOrderId::new(venue_order_id));
            assert_eq!(
                event.instrument_id,
                InstrumentId::from("BCH-USDT_BCH-USDT-SWAP.OKX")
            );
        }
        other => panic!("Expected Accepted spread order event, was {other:?}"),
    }

    dispatch_spread_message(
        make_spread_order_msg(OKXOrderStatus::Canceled, cid, venue_order_id),
        &emitter,
        &state,
        &instruments,
        &mut filled_qty_cache,
        &mut order_state_cache,
    );

    let canceled = drain_events(&mut rx);
    assert_eq!(canceled.len(), 1);

    match &canceled[0] {
        ExecutionEvent::Order(OrderEventAny::Canceled(event)) => {
            assert_eq!(event.client_order_id, cid);
            assert_eq!(
                event.venue_order_id,
                Some(VenueOrderId::new(venue_order_id))
            );
        }
        other => panic!("Expected Canceled spread order event, was {other:?}"),
    }

    assert!(state.order_identities.get(&cid).is_none());
    assert!(!state.contains_accepted(&cid));
}

#[rstest]
fn test_dispatch_spread_order_cancel_synthesizes_accepted() {
    let (emitter, mut rx) = test_emitter();
    let state = WsDispatchState::default();
    let instruments = spread_instruments_cache();
    let mut filled_qty_cache = FilledQtyCache::new();
    let mut order_state_cache = AHashMap::new();
    let cid = ClientOrderId::new("OSPRD002");
    let venue_order_id = "3386544889978159105";
    track_spread_order(&state, cid);

    dispatch_spread_message(
        make_spread_order_msg(OKXOrderStatus::Canceled, cid, venue_order_id),
        &emitter,
        &state,
        &instruments,
        &mut filled_qty_cache,
        &mut order_state_cache,
    );

    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 2);

    match (&events[0], &events[1]) {
        (
            ExecutionEvent::Order(OrderEventAny::Accepted(accepted)),
            ExecutionEvent::Order(OrderEventAny::Canceled(canceled)),
        ) => {
            assert_eq!(accepted.client_order_id, cid);
            assert_eq!(accepted.venue_order_id, VenueOrderId::new(venue_order_id));
            assert_eq!(canceled.client_order_id, cid);
            assert_eq!(
                canceled.venue_order_id,
                Some(VenueOrderId::new(venue_order_id))
            );
        }
        other => panic!("Expected Accepted then Canceled spread events, was {other:?}"),
    }

    assert!(state.order_identities.get(&cid).is_none());
}

#[rstest]
fn test_dispatch_spread_order_live_update_emits_updated() {
    let (emitter, mut rx) = test_emitter();
    let state = WsDispatchState::default();
    let instruments = spread_instruments_cache();
    let mut filled_qty_cache = FilledQtyCache::new();
    let mut order_state_cache = AHashMap::new();
    let cid = ClientOrderId::new("OSPRD003");
    let venue_order_id = "3386544889978159106";
    track_spread_order(&state, cid);

    dispatch_spread_message(
        make_spread_order_msg(OKXOrderStatus::Live, cid, venue_order_id),
        &emitter,
        &state,
        &instruments,
        &mut filled_qty_cache,
        &mut order_state_cache,
    );

    let accepted = drain_events(&mut rx);
    assert_eq!(accepted.len(), 1);
    assert!(matches!(
        &accepted[0],
        ExecutionEvent::Order(OrderEventAny::Accepted(_))
    ));

    let mut updated = make_spread_order_msg(OKXOrderStatus::Live, cid, venue_order_id);
    updated.px = "1.1".to_string();
    updated.sz = "0.02".to_string();

    dispatch_spread_message(
        updated,
        &emitter,
        &state,
        &instruments,
        &mut filled_qty_cache,
        &mut order_state_cache,
    );

    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 1);

    match &events[0] {
        ExecutionEvent::Order(OrderEventAny::Updated(event)) => {
            assert_eq!(event.client_order_id, cid);
            assert_eq!(
                event.venue_order_id,
                Some(VenueOrderId::new(venue_order_id))
            );
            assert_eq!(event.quantity, Quantity::from("0.02"));
            assert_eq!(event.price, Some(Price::from("1.1")));
        }
        other => panic!("Expected Updated spread order event, was {other:?}"),
    }

    assert!(state.order_identities.get(&cid).is_some());
}

#[rstest]
fn test_dispatch_spread_order_fill_fails_closed_without_fee() {
    let (emitter, mut rx) = test_emitter();
    let state = WsDispatchState::default();
    let instruments = spread_instruments_cache();
    let mut filled_qty_cache = FilledQtyCache::new();
    let mut order_state_cache = AHashMap::new();
    let cid = ClientOrderId::new("OSPRD004");
    let venue_order_id = "3386544889978159107";
    track_spread_order(&state, cid);

    let mut fill = make_spread_order_msg(OKXOrderStatus::Filled, cid, venue_order_id);
    fill.fill_sz = "0.01".to_string();
    fill.fill_px = "1.0".to_string();
    fill.acc_fill_sz = "0.01".to_string();
    fill.trade_id = Ustr::from("TSPRD001");

    dispatch_spread_message(
        fill.clone(),
        &emitter,
        &state,
        &instruments,
        &mut filled_qty_cache,
        &mut order_state_cache,
    );

    let events = drain_events(&mut rx);
    assert!(
        events.is_empty(),
        "WS sprd-orders omit fee so the fill must stay unprocessed, was {events:?}"
    );
    assert!(state.order_identities.get(&cid).is_some());
    assert!(!state.contains_filled(&cid));
    assert!(!state.check_and_insert_trade(
        InstrumentId::from("BCH-USDT_BCH-USDT-SWAP.OKX"),
        TradeId::new("TSPRD001")
    ));

    dispatch_spread_message(
        fill,
        &emitter,
        &state,
        &instruments,
        &mut filled_qty_cache,
        &mut order_state_cache,
    );

    let replay_events = drain_events(&mut rx);
    assert!(replay_events.is_empty());
    assert!(state.order_identities.get(&cid).is_some());
}

#[rstest]
#[case::live_then_filled(true)]
#[case::filled_only(false)]
fn test_dispatch_tracked_algo_child_fill_with_empty_client_order_id(#[case] send_live: bool) {
    // OKX reports cross-margin child orders as SPOT with the parent algo client ID,
    // while the child client ID may be empty
    let (arg, order_msgs) = load_order_messages("ws_orders_algo_child_filled_empty_cl_ord_id.json");
    assert_eq!(order_msgs.len(), 1);
    let message = &order_msgs[0];
    let client_order_id = ClientOrderId::new("OEEADEMOSTOPLIMIT001");
    let instrument_id = InstrumentId::from("ETH-USDT.OKX");
    let venue_order_id = VenueOrderId::new("2497956918703120501");

    assert_eq!(arg.channel, OKXWsChannel::Orders);
    assert_eq!(arg.inst_type, Some(OKXInstrumentType::Spot));
    assert_eq!(message.inst_id, Ustr::from("ETH-USDT"));
    assert_eq!(message.inst_type, OKXInstrumentType::Spot);
    assert_eq!(message.td_mode, OKXTradeMode::Cross);
    assert_eq!(message.state, OKXOrderStatus::Filled);
    assert_eq!(message.cl_ord_id, "");
    assert_eq!(
        message.algo_cl_ord_id.as_deref(),
        Some(client_order_id.as_str())
    );
    assert_eq!(message.fill_sz, "0.003");
    assert_eq!(message.fill_px, "1886.00");
    assert_eq!(message.trade_id, "1518905600");
    assert_eq!(message.fee.as_deref(), Some("-0.000006"));
    assert_eq!(message.fee_ccy, Ustr::from("ETH"));

    let (emitter, mut rx) = test_emitter();
    let state = WsDispatchState::default();
    state.order_identities.insert(
        client_order_id,
        OrderIdentity {
            client_order_id,
            instrument_id,
            strategy_id: StrategyId::from("STRATEGY-001"),
            order_side: OrderSide::Buy,
            order_type: OrderType::StopLimit,
        },
    );

    state.insert_accepted(client_order_id, VenueOrderId::new("2497956918703120500"));
    state.insert_triggered(client_order_id);

    let mut instrument = currency_pair_ethusdt();
    instrument.id = instrument_id;
    instrument.raw_symbol = Symbol::from("ETH-USDT");
    let instruments = AtomicMap::new();
    instruments.insert(
        Ustr::from("ETH-USDT"),
        InstrumentAny::CurrencyPair(instrument),
    );
    let mut fee_cache = FeeCache::new();
    let mut filled_qty_cache = FilledQtyCache::new();
    let mut order_state_cache = AHashMap::new();

    let assert_venue_order_id_update = |event: &ExecutionEvent| match event {
        ExecutionEvent::Order(OrderEventAny::Updated(updated)) => {
            assert_eq!(updated.client_order_id, client_order_id);
            assert_eq!(updated.venue_order_id, Some(venue_order_id));
            assert_eq!(updated.quantity, Quantity::from("0.003"));
            assert_eq!(updated.price, Some(Price::from("1886.00")));
            assert_eq!(updated.trigger_price, None);
            assert_eq!(updated.account_id, Some(AccountId::from("OKX-001")));
        }
        other => panic!("Expected child venue order ID update, was {other:?}"),
    };

    if send_live {
        let mut live = order_msgs[0].clone();
        live.state = OKXOrderStatus::Live;
        live.acc_fill_sz = Some("0".to_string());
        live.fill_sz.clear();
        live.fill_px.clear();
        live.trade_id.clear();
        live.fee = None;
        live.fill_fee = None;

        dispatch_ws_message(
            OKXWsMessage::Orders(vec![live]),
            &emitter,
            &state,
            AccountId::from("OKX-001"),
            AccountType::Margin,
            &instruments,
            &mut fee_cache,
            &mut filled_qty_cache,
            &mut order_state_cache,
            get_atomic_clock_realtime(),
        );

        let updated = drain_events(&mut rx);
        assert_eq!(updated.len(), 1);
        assert_venue_order_id_update(&updated[0]);
    }

    dispatch_ws_message(
        OKXWsMessage::Orders(order_msgs.clone()),
        &emitter,
        &state,
        AccountId::from("OKX-001"),
        AccountType::Margin,
        &instruments,
        &mut fee_cache,
        &mut filled_qty_cache,
        &mut order_state_cache,
        get_atomic_clock_realtime(),
    );

    let events = drain_events(&mut rx);
    assert_eq!(events.len(), if send_live { 1 } else { 2 });
    let filled_index = usize::from(!send_live);

    if !send_live {
        assert_venue_order_id_update(&events[0]);
    }

    match &events[filled_index] {
        ExecutionEvent::Order(OrderEventAny::Filled(filled)) => {
            assert_eq!(filled.trader_id, TraderId::from("TESTER-001"));
            assert_eq!(filled.strategy_id, StrategyId::from("STRATEGY-001"));
            assert_eq!(filled.instrument_id, instrument_id);
            assert_eq!(filled.client_order_id, client_order_id);
            assert_eq!(filled.venue_order_id, venue_order_id);
            assert_eq!(filled.account_id, AccountId::from("OKX-001"));
            assert_eq!(filled.trade_id, TradeId::new("1518905600"));
            assert_eq!(filled.order_side, OrderSide::Buy);
            assert_eq!(filled.order_type, OrderType::StopLimit);
            assert_eq!(filled.last_qty, Quantity::from("0.003"));
            assert_eq!(filled.last_px, Price::from("1886.00"));
            assert_eq!(filled.currency, Currency::USDT());
            assert_eq!(filled.liquidity_side, LiquiditySide::Taker);
            assert_eq!(filled.commission, Some(Money::from("0.000006 ETH")));
            assert!(!filled.reconciliation);
        }
        other => panic!("Expected tracked OrderFilled, was {other:?}"),
    }

    assert!(state.order_identities.get(&client_order_id).is_none());
    assert!(state.contains_filled(&client_order_id));
    assert!(state.contains_terminal(&client_order_id));
    assert!(!state.contains_triggered(&client_order_id));

    dispatch_ws_message(
        OKXWsMessage::Orders(order_msgs),
        &emitter,
        &state,
        AccountId::from("OKX-001"),
        AccountType::Margin,
        &instruments,
        &mut fee_cache,
        &mut filled_qty_cache,
        &mut order_state_cache,
        get_atomic_clock_realtime(),
    );

    assert!(drain_events(&mut rx).is_empty());
}

#[rstest]
#[case::filled("0.003", OKXOrderStatus::Filled, OrderStatus::Filled)]
#[case::partial("0.004", OKXOrderStatus::PartiallyFilled, OrderStatus::PartiallyFilled)]
fn test_dispatch_untracked_algo_child_fill_with_empty_client_order_id_as_report(
    #[case] order_qty: &str,
    #[case] venue_status: OKXOrderStatus,
    #[case] expected_status: OrderStatus,
) {
    let (_, mut order_msgs) =
        load_order_messages("ws_orders_algo_child_filled_empty_cl_ord_id.json");
    order_msgs[0].sz = order_qty.to_string();
    order_msgs[0].state = venue_status;
    let client_order_id = ClientOrderId::new("OEEADEMOSTOPLIMIT001");
    let instrument_id = InstrumentId::from("ETH-USDT.OKX");
    let venue_order_id = VenueOrderId::new("2497956918703120501");
    let (emitter, mut rx) = test_emitter();
    let state = WsDispatchState::default();
    let mut instrument = currency_pair_ethusdt();
    instrument.id = instrument_id;
    instrument.raw_symbol = Symbol::from("ETH-USDT");
    let instruments = AtomicMap::new();
    instruments.insert(
        Ustr::from("ETH-USDT"),
        InstrumentAny::CurrencyPair(instrument),
    );
    let mut fee_cache = FeeCache::new();
    let mut filled_qty_cache = FilledQtyCache::new();
    let mut order_state_cache = AHashMap::new();

    dispatch_ws_message(
        OKXWsMessage::Orders(order_msgs.clone()),
        &emitter,
        &state,
        AccountId::from("OKX-001"),
        AccountType::Margin,
        &instruments,
        &mut fee_cache,
        &mut filled_qty_cache,
        &mut order_state_cache,
        get_atomic_clock_realtime(),
    );

    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 1);

    match &events[0] {
        ExecutionEvent::Report(CommonExecutionReport::OrderWithFills(order, fills)) => {
            assert_eq!(order.account_id, AccountId::from("OKX-001"));
            assert_eq!(order.instrument_id, instrument_id);
            assert_eq!(order.client_order_id, Some(client_order_id));
            assert_eq!(order.venue_order_id, venue_order_id);
            assert_eq!(order.order_side, Some(OrderSide::Buy));
            assert_eq!(order.order_type, OrderType::Limit);
            assert_eq!(order.time_in_force, TimeInForce::Gtc);
            assert_eq!(order.order_status, expected_status);
            assert_eq!(order.quantity, Quantity::from(order_qty));
            assert_eq!(order.filled_qty, Quantity::from("0.003"));
            assert_eq!(order.price, Some(Price::from("1886.00")));
            assert!(!order.reduce_only);

            assert_eq!(fills.len(), 1);
            let fill = &fills[0];
            assert_eq!(fill.account_id, AccountId::from("OKX-001"));
            assert_eq!(fill.instrument_id, instrument_id);
            assert_eq!(fill.client_order_id, Some(client_order_id));
            assert_eq!(fill.venue_order_id, venue_order_id);
            assert_eq!(fill.trade_id, TradeId::new("1518905600"));
            assert_eq!(fill.order_side, OrderSide::Buy);
            assert_eq!(fill.last_qty, Quantity::from("0.003"));
            assert_eq!(fill.last_px, Price::from("1886.00"));
            assert_eq!(fill.commission, Money::from("0.000006 ETH"));
            assert_eq!(fill.liquidity_side, LiquiditySide::Taker);
            assert_eq!(fill.venue_position_id, None);
        }
        other => panic!("Expected untracked child order with fills, was {other:?}"),
    }

    assert!(state.order_identities.is_empty());
    assert!(state.contains_filled(&client_order_id));
    assert_eq!(
        state.contains_terminal(&client_order_id),
        expected_status == OrderStatus::Filled,
    );

    dispatch_ws_message(
        OKXWsMessage::Orders(order_msgs),
        &emitter,
        &state,
        AccountId::from("OKX-001"),
        AccountType::Margin,
        &instruments,
        &mut fee_cache,
        &mut filled_qty_cache,
        &mut order_state_cache,
        get_atomic_clock_realtime(),
    );

    assert!(drain_events(&mut rx).is_empty());
}

struct VenueFillCase {
    fixture: &'static str,
    raw_symbol: &'static str,
    instrument_id: InstrumentId,
    venue_order_id: &'static str,
    trade_id: &'static str,
    side: OrderSide,
    qty: &'static str,
    px: &'static str,
    fee: &'static str,
}

#[allow(
    clippy::too_many_arguments,
    reason = "case constructor mirrors the venue fill fields"
)]
fn venue_fill_case(
    fixture: &'static str,
    raw_symbol: &'static str,
    venue_order_id: &'static str,
    trade_id: &'static str,
    side: OrderSide,
    qty: &'static str,
    px: &'static str,
    fee: &'static str,
) -> VenueFillCase {
    VenueFillCase {
        fixture,
        raw_symbol,
        instrument_id: InstrumentId::from(format!("{raw_symbol}.OKX").as_str()),
        venue_order_id,
        trade_id,
        side,
        qty,
        px,
        fee,
    }
}

#[rstest]
#[case::liquidation(venue_fill_case(
    "ws_orders_liquidation.json",
    "BTC-USDT-SWAP",
    "2497956918703120999",
    "1518905999",
    OrderSide::Sell,
    "0.500",
    "40000.00",
    "20 USDT"
))]
#[case::adl(venue_fill_case(
    "ws_orders_adl.json",
    "ETH-USDT-SWAP",
    "2497956918703121000",
    "1518906000",
    OrderSide::Buy,
    "0.300",
    "41000.00",
    "12.3 USDT"
))]
fn test_dispatch_venue_initiated_order_fill_as_report(#[case] case: VenueFillCase) {
    let (_, order_msgs) = load_order_messages(case.fixture);
    let (emitter, mut rx) = test_emitter();
    let state = WsDispatchState::default();
    let instruments = AtomicMap::new();
    instruments.insert(
        Ustr::from(case.raw_symbol),
        order_instrument(OKXInstrumentType::Swap, case.instrument_id, case.raw_symbol),
    );
    let mut fee_cache = FeeCache::new();
    let mut filled_qty_cache = FilledQtyCache::new();
    let mut order_state_cache = AHashMap::new();

    dispatch_ws_message(
        OKXWsMessage::Orders(order_msgs),
        &emitter,
        &state,
        AccountId::from("OKX-001"),
        AccountType::Margin,
        &instruments,
        &mut fee_cache,
        &mut filled_qty_cache,
        &mut order_state_cache,
        get_atomic_clock_realtime(),
    );

    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 1);

    match &events[0] {
        ExecutionEvent::Report(CommonExecutionReport::OrderWithFills(order, fills)) => {
            assert_eq!(order.account_id, AccountId::from("OKX-001"));
            assert_eq!(order.instrument_id, case.instrument_id);
            assert_eq!(order.client_order_id, None);
            assert_eq!(order.venue_order_id, VenueOrderId::new(case.venue_order_id));
            assert_eq!(order.order_status, OrderStatus::Filled);
            assert_eq!(order.quantity, Quantity::from(case.qty));
            assert_eq!(order.filled_qty, Quantity::from(case.qty));
            assert_eq!(fills.len(), 1);
            let report = &fills[0];
            assert_eq!(report.account_id, AccountId::from("OKX-001"));
            assert_eq!(report.instrument_id, case.instrument_id);
            assert_eq!(report.client_order_id, None);
            assert_eq!(
                report.venue_order_id,
                VenueOrderId::new(case.venue_order_id)
            );
            assert_eq!(report.trade_id, TradeId::new(case.trade_id));
            assert_eq!(report.order_side, case.side);
            assert_eq!(report.last_qty, Quantity::from(case.qty));
            assert_eq!(report.last_px, Price::from(case.px));
            assert_eq!(report.commission, Money::from(case.fee));
            assert_eq!(report.liquidity_side, LiquiditySide::Taker);
        }
        other => panic!("Expected venue-initiated order with fills, was {other:?}"),
    }
}

#[rstest]
#[case::tracked(true)]
#[case::untracked(false)]
fn test_dispatch_order_fills_with_shared_trade_id_across_instruments(#[case] tracked: bool) {
    // OKX scopes trade IDs per instrument, see #6009
    let trade_id = TradeId::new("100003");
    let btc_id = InstrumentId::from("BTC-USDT-SWAP.OKX");
    let eth_id = InstrumentId::from("ETH-USDT-SWAP.OKX");
    let client_order_id = ClientOrderId::new("OSHAREDTRADEID001");
    let (_, mut btc_msgs) = load_order_messages("ws_orders_liquidation.json");
    let (_, mut eth_msgs) = load_order_messages("ws_orders_adl.json");
    btc_msgs[0].trade_id = trade_id.to_string();
    eth_msgs[0].trade_id = trade_id.to_string();

    let (emitter, mut rx) = test_emitter();
    let state = WsDispatchState::default();

    if tracked {
        eth_msgs[0].cl_ord_id = client_order_id.to_string();
        state.order_identities.insert(
            client_order_id,
            OrderIdentity {
                client_order_id,
                instrument_id: eth_id,
                strategy_id: StrategyId::from("STRATEGY-001"),
                order_side: OrderSide::Buy,
                order_type: OrderType::Market,
            },
        );

        state.insert_accepted(client_order_id, VenueOrderId::new("2497956918703121000"));
    }

    let instruments = AtomicMap::new();
    for (instrument_id, raw_symbol) in [(btc_id, "BTC-USDT-SWAP"), (eth_id, "ETH-USDT-SWAP")] {
        instruments.insert(
            Ustr::from(raw_symbol),
            order_instrument(OKXInstrumentType::Swap, instrument_id, raw_symbol),
        );
    }

    // Fresh parser caches per delivery leave the trade ID as the only replay guard
    let dispatch = |msgs: &[OKXOrderMsg]| {
        dispatch_ws_message(
            OKXWsMessage::Orders(msgs.to_vec()),
            &emitter,
            &state,
            AccountId::from("OKX-001"),
            AccountType::Margin,
            &instruments,
            &mut FeeCache::new(),
            &mut FilledQtyCache::new(),
            &mut AHashMap::new(),
            get_atomic_clock_realtime(),
        );
    };

    dispatch(&btc_msgs);
    dispatch(&eth_msgs);
    let events = drain_events(&mut rx);

    dispatch(&btc_msgs);
    dispatch(&eth_msgs);
    let replay_events = drain_events(&mut rx);

    let fills: Vec<_> = events
        .iter()
        .map(|event| match event {
            ExecutionEvent::Order(OrderEventAny::Filled(fill)) => (
                Some(fill.client_order_id),
                fill.instrument_id,
                fill.trade_id,
                fill.last_qty,
            ),
            ExecutionEvent::Report(CommonExecutionReport::OrderWithFills(_, fills)) => {
                assert_eq!(fills.len(), 1);
                let fill = &fills[0];

                (
                    fill.client_order_id,
                    fill.instrument_id,
                    fill.trade_id,
                    fill.last_qty,
                )
            }
            other => panic!("Expected fill, was {other:?}"),
        })
        .collect();

    assert_eq!(
        fills,
        vec![
            (None, btc_id, trade_id, Quantity::from("0.500")),
            (
                tracked.then_some(client_order_id),
                eth_id,
                trade_id,
                Quantity::from("0.300")
            ),
        ]
    );
    assert_eq!(
        matches!(events[1], ExecutionEvent::Order(OrderEventAny::Filled(_))),
        tracked
    );
    assert!(replay_events.is_empty(), "was {replay_events:?}");
}

#[rstest]
fn test_dispatch_positions_channel_emits_position_report() {
    let content = std::fs::read_to_string(
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("test_data")
            .join("ws_positions.json"),
    )
    .unwrap();
    let frame: OKXWsFrame = serde_json::from_str(&content).unwrap();

    let OKXWsFrame::Data { arg, data } = frame else {
        panic!("Expected data frame");
    };

    assert_eq!(arg.channel, OKXWsChannel::Positions);

    let instrument_id = InstrumentId::from("BTC-USDT-SWAP.OKX");
    let (emitter, mut rx) = test_emitter();
    let state = WsDispatchState::default();
    let instruments = AtomicMap::new();
    instruments.insert(
        Ustr::from("BTC-USDT-SWAP"),
        order_instrument(OKXInstrumentType::Swap, instrument_id, "BTC-USDT-SWAP"),
    );
    let mut fee_cache = FeeCache::new();
    let mut filled_qty_cache = FilledQtyCache::new();
    let mut order_state_cache = AHashMap::new();

    dispatch_ws_message(
        OKXWsMessage::Positions(data),
        &emitter,
        &state,
        AccountId::from("OKX-001"),
        AccountType::Margin,
        &instruments,
        &mut fee_cache,
        &mut filled_qty_cache,
        &mut order_state_cache,
        get_atomic_clock_realtime(),
    );

    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 1);

    match &events[0] {
        ExecutionEvent::Report(CommonExecutionReport::Position(report)) => {
            assert_eq!(report.account_id, AccountId::from("OKX-001"));
            assert_eq!(report.instrument_id, instrument_id);
            assert_eq!(report.position_side, PositionSide::Long);
            assert_eq!(report.quantity, Quantity::from("0.500"));
            assert_eq!(
                report.venue_position_id,
                Some(PositionId::new("BTC-USDT-SWAP.OKX-LONG"))
            );
        }
        other => panic!("Expected position report, was {other:?}"),
    }
}

#[rstest]
fn test_dispatch_liquidation_warning_logs_only() {
    let content = std::fs::read_to_string(
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("test_data")
            .join("ws_liquidation_warning.json"),
    )
    .unwrap();
    let frame: OKXWsFrame = serde_json::from_str(&content).unwrap();

    let OKXWsFrame::Data { arg, data } = frame else {
        panic!("Expected data frame");
    };

    assert_eq!(arg.channel, OKXWsChannel::LiquidationWarning);

    let warnings: Vec<OKXLiquidationWarningMsg> = serde_json::from_value(data).unwrap();
    assert_eq!(warnings.len(), 1);
    assert_eq!(warnings[0].inst_id, Ustr::from("BTC-USDT-SWAP"));

    let (emitter, mut rx) = test_emitter();
    let state = WsDispatchState::default();
    let instruments = AtomicMap::new();
    let mut fee_cache = FeeCache::new();
    let mut filled_qty_cache = FilledQtyCache::new();
    let mut order_state_cache = AHashMap::new();

    dispatch_ws_message(
        OKXWsMessage::LiquidationWarnings(warnings),
        &emitter,
        &state,
        AccountId::from("OKX-001"),
        AccountType::Margin,
        &instruments,
        &mut fee_cache,
        &mut filled_qty_cache,
        &mut order_state_cache,
        get_atomic_clock_realtime(),
    );

    // Risk warnings surface as logs only; no execution events
    assert!(drain_events(&mut rx).is_empty());
}

#[rstest]
#[case(
    "ws_orders_post_only_canceled_first.json",
    OKXInstrumentType::Swap,
    OKXOrderType::PostOnly,
    "ETH-USDT-SWAP",
    "ETH-USDT-SWAP.OKX",
    "OPOSTONLYCANCEL001",
    "2497956918703120600"
)]
#[case(
    "ws_orders_mmp_and_post_only_canceled_first.json",
    OKXInstrumentType::Option,
    OKXOrderType::MmpAndPostOnly,
    "BTC-USD-260828-100000-C",
    "BTC-USD-260828-100000-C.OKX",
    "OMMPPOSTONLYCANCEL001",
    "2497956918703120601"
)]
fn test_dispatch_tracked_post_only_cancel_from_fixture(
    #[case] fixture: &str,
    #[case] expected_instrument_type: OKXInstrumentType,
    #[case] expected_order_type: OKXOrderType,
    #[case] raw_symbol: &str,
    #[case] instrument_id: InstrumentId,
    #[case] client_order_id: &str,
    #[case] venue_order_id: &str,
) {
    let client_order_id = ClientOrderId::new(client_order_id);
    let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("test_data")
        .join(fixture);
    let content = std::fs::read_to_string(path).unwrap();
    let frame: OKXWsFrame = serde_json::from_str(&content).unwrap();

    let OKXWsFrame::Data { arg, data } = frame else {
        panic!("Expected private order data frame");
    };

    assert_eq!(arg.channel, OKXWsChannel::Orders);
    assert_eq!(arg.inst_type, Some(expected_instrument_type));

    let order_msgs: Vec<OKXOrderMsg> = serde_json::from_value(data).unwrap();
    assert_eq!(order_msgs.len(), 1);
    let message = order_msgs.into_iter().next().unwrap();
    assert_eq!(message.inst_type, expected_instrument_type);
    assert_eq!(message.ord_type, expected_order_type);
    assert_eq!(message.state, OKXOrderStatus::Canceled);
    assert_eq!(message.acc_fill_sz.as_deref(), Some("0"));
    assert_eq!(message.fill_sz, "0");
    assert_eq!(
        message.cancel_source.as_deref(),
        Some(OKX_POST_ONLY_CANCEL_SOURCE),
    );
    assert_eq!(
        message.cancel_source_reason.as_deref(),
        Some(OKX_POST_ONLY_CANCEL_REASON),
    );
    assert_eq!(message.cl_ord_id, client_order_id.as_str());
    assert_eq!(message.ord_id, Ustr::from(venue_order_id));

    let (emitter, mut rx) = test_emitter();
    let state = state_with_order_identity(client_order_id, instrument_id);
    let instruments = AtomicMap::new();
    instruments.insert(
        Ustr::from(raw_symbol),
        order_instrument(expected_instrument_type, instrument_id, raw_symbol),
    );

    let (untracked_emitter, mut untracked_rx) = test_emitter();
    let untracked_state = WsDispatchState::default();
    let mut untracked_fee_cache = FeeCache::new();
    let mut untracked_filled_qty_cache = FilledQtyCache::new();
    let mut untracked_order_state_cache = AHashMap::new();

    dispatch_ws_message(
        OKXWsMessage::Orders(vec![message.clone()]),
        &untracked_emitter,
        &untracked_state,
        AccountId::from("OKX-001"),
        AccountType::Margin,
        &instruments,
        &mut untracked_fee_cache,
        &mut untracked_filled_qty_cache,
        &mut untracked_order_state_cache,
        get_atomic_clock_realtime(),
    );

    let untracked_events = drain_events(&mut untracked_rx);
    assert_eq!(untracked_events.len(), 1);

    match &untracked_events[0] {
        ExecutionEvent::Report(CommonExecutionReport::Order(report)) => {
            assert_eq!(report.account_id, AccountId::from("OKX-001"));
            assert_eq!(report.instrument_id, instrument_id);
            assert_eq!(report.client_order_id, Some(client_order_id));
            assert_eq!(report.venue_order_id, VenueOrderId::new(venue_order_id));
            assert_eq!(report.order_side, Some(OrderSide::Buy));
            assert_eq!(report.order_type, OrderType::Limit);
            assert_eq!(report.time_in_force, TimeInForce::Gtc);
            assert_eq!(report.order_status, OrderStatus::Canceled);
            assert!(report.post_only);
            assert_eq!(
                report.cancel_reason.as_deref(),
                Some(OKX_POST_ONLY_CANCEL_REASON),
            );
        }
        other => panic!("Expected first-seen untracked order status report, was {other:?}"),
    }

    let venue_order_id_key = Ustr::from(venue_order_id);
    let mut fee_cache = FeeCache::new();
    fee_cache.record(
        venue_order_id_key,
        Money::new(1.25, Currency::from("USDT")),
        false,
    );
    let mut filled_qty_cache = FilledQtyCache::new();
    filled_qty_cache.record(venue_order_id_key, Quantity::from("0.5"), false);
    let mut order_state_cache = AHashMap::new();
    order_state_cache.insert(
        client_order_id,
        OrderStateSnapshot {
            venue_order_id: VenueOrderId::new(venue_order_id),
            quantity: Quantity::from("2"),
            price: Some(Price::from("1.25")),
        },
    );

    dispatch_ws_message(
        OKXWsMessage::Orders(vec![message.clone()]),
        &emitter,
        &state,
        AccountId::from("OKX-001"),
        AccountType::Margin,
        &instruments,
        &mut fee_cache,
        &mut filled_qty_cache,
        &mut order_state_cache,
        get_atomic_clock_realtime(),
    );

    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 1);

    match events[0] {
        ExecutionEvent::Order(OrderEventAny::Rejected(rejected)) => {
            assert_eq!(rejected.trader_id, TraderId::from("TESTER-001"));
            assert_eq!(rejected.strategy_id, StrategyId::from("STRATEGY-001"));
            assert_eq!(rejected.instrument_id, instrument_id);
            assert_eq!(rejected.client_order_id, client_order_id);
            assert_eq!(rejected.account_id, AccountId::from("OKX-001"));
            assert_eq!(
                rejected.reason,
                Ustr::from("Post-only order would have taken liquidity"),
            );
            assert!(!rejected.reconciliation);
            assert!(rejected.due_post_only);
        }
        ref other => panic!("Expected one OrderRejected, was {other:?}"),
    }

    assert!(!state.order_identities.contains_key(&client_order_id));
    assert!(!order_state_cache.contains_key(&client_order_id));
    assert!(fee_cache.get(&venue_order_id_key).is_none());
    assert!(filled_qty_cache.get(&venue_order_id_key).is_none());

    dispatch_ws_message(
        OKXWsMessage::Orders(vec![message]),
        &emitter,
        &state,
        AccountId::from("OKX-001"),
        AccountType::Margin,
        &instruments,
        &mut fee_cache,
        &mut filled_qty_cache,
        &mut order_state_cache,
        get_atomic_clock_realtime(),
    );

    let replay_events = drain_events(&mut rx);
    assert_eq!(
        replay_events.len(),
        0,
        "replay should not emit another execution event: {replay_events:?}",
    );
}

#[rstest]
fn test_dispatch_rpi_canceled_first_emits_rejection_without_acceptance() {
    let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("test_data")
        .join("ws_orders_rpi_canceled_first.json");
    let content = std::fs::read_to_string(path).unwrap();
    let frame: OKXWsFrame = serde_json::from_str(&content).unwrap();

    let OKXWsFrame::Data { arg, data } = frame else {
        panic!("Expected private RPI order data frame");
    };

    let order_msgs: Vec<OKXOrderMsg> = serde_json::from_value(data).unwrap();
    let message = &order_msgs[0];
    let client_order_id = ClientOrderId::new("ORPICANCEL001");
    let instrument_id = InstrumentId::from("OMI-USD.OKX");

    assert_eq!(arg.channel, OKXWsChannel::Orders);
    assert_eq!(arg.inst_type, Some(OKXInstrumentType::Spot));
    assert_eq!(order_msgs.len(), 1);
    assert_eq!(message.inst_id, Ustr::from("OMI-USD"));
    assert_eq!(message.inst_type, OKXInstrumentType::Spot);
    assert_eq!(message.ord_type, OKXOrderType::Rpi);
    assert_eq!(message.state, OKXOrderStatus::Canceled);
    assert_eq!(message.acc_fill_sz.as_deref(), Some("0"));
    assert_eq!(message.fill_sz, "0");
    assert_eq!(message.cancel_source.as_deref(), Some(""));
    assert_eq!(message.cancel_source_reason.as_deref(), Some(""));
    assert_eq!(message.cl_ord_id, client_order_id.as_str());
    assert_eq!(message.ord_id, Ustr::from("2500000000000000001"));

    let (emitter, mut rx) = test_emitter();
    let state = state_with_order_identity(client_order_id, instrument_id);
    let instruments = AtomicMap::new();
    instruments.insert(
        Ustr::from("OMI-USD"),
        order_instrument(OKXInstrumentType::Spot, instrument_id, "OMI-USD"),
    );
    let mut fee_cache = FeeCache::new();
    let mut filled_qty_cache = FilledQtyCache::new();
    let mut order_state_cache = AHashMap::new();

    dispatch_ws_message(
        OKXWsMessage::Orders(order_msgs),
        &emitter,
        &state,
        AccountId::from("OKX-001"),
        AccountType::Margin,
        &instruments,
        &mut fee_cache,
        &mut filled_qty_cache,
        &mut order_state_cache,
        get_atomic_clock_realtime(),
    );

    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 1);

    match &events[0] {
        ExecutionEvent::Order(OrderEventAny::Rejected(rejected)) => {
            assert_eq!(rejected.trader_id, TraderId::from("TESTER-001"));
            assert_eq!(rejected.strategy_id, StrategyId::from("STRATEGY-001"));
            assert_eq!(rejected.instrument_id, instrument_id);
            assert_eq!(rejected.client_order_id, client_order_id);
            assert_eq!(rejected.account_id, AccountId::from("OKX-001"));
            assert_eq!(
                rejected.reason,
                Ustr::from("RPI order canceled before acceptance")
            );
            assert!(!rejected.reconciliation);
            assert!(rejected.due_post_only);
        }
        other => panic!("Expected one OrderRejected, was {other:?}"),
    }

    assert!(!events.iter().any(|event| matches!(
        event,
        ExecutionEvent::Order(OrderEventAny::Accepted(_) | OrderEventAny::Canceled(_))
    )));
    assert!(!state.contains_accepted(&client_order_id));
    assert!(!state.order_identities.contains_key(&client_order_id));
}

fn order_instrument(
    instrument_type: OKXInstrumentType,
    instrument_id: InstrumentId,
    raw_symbol: &str,
) -> InstrumentAny {
    match instrument_type {
        OKXInstrumentType::Spot => {
            let mut instrument = currency_pair_btcusdt();
            instrument.id = instrument_id;
            instrument.raw_symbol = Symbol::from(raw_symbol);
            InstrumentAny::CurrencyPair(instrument)
        }
        OKXInstrumentType::Swap => {
            let mut instrument = crypto_perpetual_ethusdt();
            instrument.id = instrument_id;
            instrument.raw_symbol = Symbol::from(raw_symbol);
            InstrumentAny::CryptoPerpetual(instrument)
        }
        OKXInstrumentType::Option => {
            let mut instrument =
                crypto_option_btc_deribit(3, 1, Price::from("0.001"), Quantity::from("0.1"));
            instrument.id = instrument_id;
            instrument.raw_symbol = Symbol::from(raw_symbol);
            InstrumentAny::CryptoOption(instrument)
        }
        other => panic!("Unsupported test instrument type: {other}"),
    }
}

#[rstest]
fn test_dispatch_spread_post_only_cancel_emits_rejected() {
    let (emitter, mut rx) = test_emitter();
    let state = WsDispatchState::default();
    let instruments = spread_instruments_cache();
    let mut filled_qty_cache = FilledQtyCache::new();
    let mut order_state_cache = AHashMap::new();
    let cid = ClientOrderId::new("OSPRD005");
    let venue_order_id = "3386544889978159108";
    track_spread_order(&state, cid);

    let mut canceled = make_spread_order_msg(OKXOrderStatus::Canceled, cid, venue_order_id);
    canceled.cancel_source = OKX_POST_ONLY_CANCEL_SOURCE.to_string();

    dispatch_spread_message(
        canceled,
        &emitter,
        &state,
        &instruments,
        &mut filled_qty_cache,
        &mut order_state_cache,
    );

    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 1);

    match &events[0] {
        ExecutionEvent::Order(OrderEventAny::Rejected(event)) => {
            assert_eq!(event.client_order_id, cid);
            assert!(event.due_post_only);
        }
        other => panic!("Expected Rejected spread order event, was {other:?}"),
    }

    assert!(state.order_identities.get(&cid).is_none());
}

#[rstest]
fn test_dispatch_untracked_spread_order_emits_status_report() {
    let (emitter, mut rx) = test_emitter();
    let state = WsDispatchState::default();
    let instruments = spread_instruments_cache();
    let mut filled_qty_cache = FilledQtyCache::new();
    let mut order_state_cache = AHashMap::new();
    let cid = ClientOrderId::new("OSPRD006");
    let venue_order_id = "3386544889978159109";

    dispatch_spread_message(
        make_spread_order_msg(OKXOrderStatus::Live, cid, venue_order_id),
        &emitter,
        &state,
        &instruments,
        &mut filled_qty_cache,
        &mut order_state_cache,
    );

    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 1);

    match &events[0] {
        ExecutionEvent::Report(CommonExecutionReport::Order(report)) => {
            assert_eq!(report.client_order_id, Some(cid));
            assert_eq!(report.venue_order_id, VenueOrderId::new(venue_order_id));
            assert_eq!(
                report.instrument_id,
                InstrumentId::from("BCH-USDT_BCH-USDT-SWAP.OKX")
            );
            assert_eq!(report.order_status, OrderStatus::Accepted);
        }
        other => panic!("Expected untracked spread order status report, was {other:?}"),
    }
}

fn make_algo_cancel_response(
    algo_id: &str,
    s_code: &str,
    s_msg: &str,
) -> OKXCancelAlgoOrderResponse {
    OKXCancelAlgoOrderResponse {
        algo_id: algo_id.to_string(),
        s_code: Some(s_code.to_string()),
        s_msg: Some(s_msg.to_string()),
    }
}

fn make_algo_cancel_context(cid: &str) -> AlgoCancelContext {
    AlgoCancelContext {
        causation_id: None,
        client_order_id: ClientOrderId::new(cid),
        instrument_id: InstrumentId::from("ETH-USDT-SWAP.OKX"),
        strategy_id: StrategyId::from("STRATEGY-001"),
        venue_order_id: Some(VenueOrderId::new("v-algo-1")),
    }
}

fn make_fill_report_with_trade_id(cid: &str, trade_id: &str) -> FillReport {
    FillReport::new(
        AccountId::from("OKX-001"),
        InstrumentId::from("ETH-USDT-SWAP.OKX"),
        VenueOrderId::new("v-1"),
        TradeId::new(trade_id),
        OrderSide::Buy,
        Quantity::new(1.0, 0),
        Price::new(2000.0, 2),
        Money::new(0.01, Currency::USDT()),
        LiquiditySide::Taker,
        Some(ClientOrderId::new(cid)),
        None,
        UnixNanos::default(),
        UnixNanos::default(),
        None,
    )
}

#[rstest]
fn test_trade_dedup_state_sequence() {
    let state = WsDispatchState::default();
    let instrument_id = InstrumentId::from("ETH-USDT-SWAP.OKX");
    let trade_id = TradeId::new("t-100");

    assert!(!state.check_and_insert_trade(instrument_id, trade_id));
    assert!(state.check_and_insert_trade(instrument_id, trade_id));
    assert!(!state.check_and_insert_trade(instrument_id, TradeId::new("t-200")));
}

#[rstest]
fn test_dispatch_duplicate_fill_report_is_suppressed() {
    let (emitter, mut rx) = test_emitter();
    let state = WsDispatchState::default();

    let fill = make_fill_report_with_trade_id("O-001", "t-dup-1");
    dispatch_execution_reports(vec![ExecutionReport::Fill(fill.clone())], &emitter, &state);
    dispatch_execution_reports(vec![ExecutionReport::Fill(fill)], &emitter, &state);

    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 1, "duplicate fill should be suppressed");
}

#[rstest]
fn test_dispatch_fills_with_different_trade_ids_both_emitted() {
    let (emitter, mut rx) = test_emitter();
    let state = WsDispatchState::default();

    let fill1 = make_fill_report_with_trade_id("O-001", "t-1");
    let fill2 = make_fill_report_with_trade_id("O-001", "t-2");
    dispatch_execution_reports(
        vec![ExecutionReport::Fill(fill1), ExecutionReport::Fill(fill2)],
        &emitter,
        &state,
    );

    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 2, "different trade_ids should both emit");
}

#[rstest]
fn test_algo_cancel_rejection_emits_for_nonzero_scode() {
    let (emitter, mut rx) = test_emitter();
    let clock = get_atomic_clock_realtime();

    let responses = vec![make_algo_cancel_response(
        "algo-1",
        "51000",
        "Order not found",
    )];
    let contexts = vec![make_algo_cancel_context("O-001")];

    emit_algo_cancel_rejections(&responses, &contexts, &emitter, clock);

    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 1);

    match &events[0] {
        ExecutionEvent::Order(OrderEventAny::CancelRejected(event)) => {
            assert_eq!(event.client_order_id, ClientOrderId::new("O-001"));
            assert_eq!(event.venue_order_id, Some(VenueOrderId::new("v-algo-1")));
            assert_eq!(event.reason, Ustr::from("OKX error 51000: Order not found"));
        }
        other => panic!("Expected one OrderCancelRejected, was {other:?}"),
    }
}

#[rstest]
#[case(false)]
#[case(true)]
#[tokio::test(start_paused = true)]
async fn test_algo_cancel_rejection_preserves_other_command(#[case] reverse: bool) {
    let (emitter, mut rx) = test_emitter();
    let clock = get_atomic_clock_realtime();
    let cache = Rc::new(RefCell::new(Cache::default()));
    let context = make_algo_cancel_context("O-OVERLAPPING-ALGO");
    let account_id = AccountId::from("OKX-001");
    let venue_order_id = context.venue_order_id.unwrap();
    let order = OrderTestBuilder::new(OrderType::StopMarket)
        .trader_id(TraderId::from("TESTER-001"))
        .strategy_id(context.strategy_id)
        .instrument_id(context.instrument_id)
        .client_order_id(context.client_order_id)
        .quantity(Quantity::from("2.500"))
        .trigger_price(Price::from("2317.25"))
        .build();
    let accepted = TestOrderEventStubs::accepted(&order, account_id, venue_order_id);
    cache
        .borrow_mut()
        .add_order(order, None, None, false)
        .unwrap();
    cache.borrow_mut().update_order(&accepted).unwrap();

    let mut manager = ExecutionManager::new(
        Rc::new(RefCell::new(VirtualClock::new())),
        Rc::clone(&cache),
        ExecutionManagerConfig {
            inflight_threshold_ms: 100,
            ..Default::default()
        },
    )
    .unwrap();

    let mut causes = [UUID4::new(), UUID4::new()];
    for cause in causes {
        let mut pending = OrderPendingCancelSpec::builder()
            .trader_id(TraderId::from("TESTER-001"))
            .strategy_id(context.strategy_id)
            .instrument_id(context.instrument_id)
            .client_order_id(context.client_order_id)
            .account_id(account_id)
            .venue_order_id(venue_order_id)
            .event_id(UUID4::new())
            .build();
        pending.causation_id = Some(cause);
        cache
            .borrow_mut()
            .update_order(&OrderEventAny::PendingCancel(pending))
            .unwrap();
        manager.register_inflight(context.client_order_id, cause);
    }

    if reverse {
        causes.reverse();
    }

    for (index, cause) in causes.into_iter().enumerate() {
        let context = AlgoCancelContext {
            causation_id: Some(cause),
            ..context.clone()
        };

        emit_algo_cancel_rejections(
            &[make_algo_cancel_response(
                "algo-overlap",
                "51000",
                "Order not found",
            )],
            std::slice::from_ref(&context),
            &emitter,
            clock,
        );
        let events = drain_events(&mut rx);
        assert_eq!(events.len(), 1);

        let ExecutionEvent::Order(event @ OrderEventAny::CancelRejected(rejected)) = &events[0]
        else {
            panic!("Expected cancel rejection, was {:?}", events[0]);
        };

        assert_eq!(rejected.causation_id, Some(cause));
        assert_eq!(rejected.client_order_id, context.client_order_id);
        assert_eq!(rejected.venue_order_id, Some(venue_order_id));
        assert_eq!(rejected.reason, "OKX error 51000: Order not found");
        cache.borrow_mut().update_order(event).unwrap();
        manager.observe_order_event(event);
        tokio::time::advance(Duration::from_millis(101)).await;
        let result = manager.check_inflight_orders();
        let cached = cache
            .borrow()
            .try_order_owned(&context.client_order_id)
            .unwrap();

        assert_eq!(cached.quantity(), Quantity::from("2.500"));
        assert_eq!(cached.trigger_price(), Some(Price::from("2317.25")));
        assert_eq!(cached.has_pending_cancel_command(), index == 0);
        assert_eq!(
            cached.status(),
            if index == 0 {
                OrderStatus::PendingCancel
            } else {
                OrderStatus::Accepted
            }
        );
        assert!(result.events.is_empty());
        assert_eq!(result.queries.len(), usize::from(index == 0));

        if index == 0 {
            let TradingCommand::QueryOrder(query) = &result.queries[0] else {
                panic!("Expected query for remaining cancel");
            };

            assert_eq!(query.client_order_id, context.client_order_id);
            assert_eq!(query.venue_order_id, Some(venue_order_id));
        }
    }
}

#[rstest]
fn test_algo_cancel_rejection_skips_success_scode() {
    let (emitter, mut rx) = test_emitter();
    let clock = get_atomic_clock_realtime();

    let responses = vec![make_algo_cancel_response("algo-1", "0", "")];
    let contexts = vec![make_algo_cancel_context("O-001")];

    emit_algo_cancel_rejections(&responses, &contexts, &emitter, clock);

    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 0, "sCode=0 should not emit rejection");
}

#[rstest]
fn test_algo_cancel_rejection_mixed_batch() {
    let (emitter, mut rx) = test_emitter();
    let clock = get_atomic_clock_realtime();

    let responses = vec![
        make_algo_cancel_response("algo-1", "0", ""),
        make_algo_cancel_response("algo-2", "51000", "Not found"),
        make_algo_cancel_response("algo-3", "0", ""),
    ];
    let contexts = vec![
        make_algo_cancel_context("O-001"),
        make_algo_cancel_context("O-002"),
        make_algo_cancel_context("O-003"),
    ];

    emit_algo_cancel_rejections(&responses, &contexts, &emitter, clock);

    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 1, "only one rejection in the batch");
}

#[rstest]
fn test_algo_cancel_rejection_missing_context_does_not_panic() {
    let (emitter, mut rx) = test_emitter();
    let clock = get_atomic_clock_realtime();

    // More responses than contexts
    let responses = vec![
        make_algo_cancel_response("algo-1", "51000", "error"),
        make_algo_cancel_response("algo-2", "51000", "error"),
    ];
    let contexts = vec![make_algo_cancel_context("O-001")];

    emit_algo_cancel_rejections(&responses, &contexts, &emitter, clock);

    let events = drain_events(&mut rx);
    // First item has context -> emits rejection; second has no context -> logs warning
    assert_eq!(events.len(), 1);
}

#[rstest]
#[tokio::test]
async fn test_cancel_algo_order_venue_rejection_emits_order_cancel_rejected() {
    let router = Router::new()
        .route(
            "/api/v5/account/balance",
            get(|| async { Json(load_test_data("http_get_account_balance.json")).into_response() }),
        )
        .route(
            "/api/v5/trade/cancel-algos",
            post(|| async {
                Json(load_test_data("http_cancel_algo_order_rejected.json")).into_response()
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    let base_url = format!("http://{addr}");
    let (mut client, mut rx, cache) = create_test_execution_client(&base_url);
    client.start().unwrap();
    let _ = drain_events(&mut rx);

    let trader_id = TraderId::from("TESTER-001");
    let client_order_id = ClientOrderId::new("OALGOCANCELREJECT1");
    let venue_order_id = VenueOrderId::new("algo-1");
    let command_id = UUID4::new();
    let order = build_test_stop_order(client_order_id);
    cache
        .borrow_mut()
        .add_order(order.clone(), None, Some(*OKX_CLIENT_ID), false)
        .unwrap();

    let cmd = CancelOrder {
        trader_id,
        client_id: Some(*OKX_CLIENT_ID),
        strategy_id: order.strategy_id(),
        instrument_id: order.instrument_id(),
        client_order_id,
        venue_order_id: Some(venue_order_id),
        command_id,
        ts_init: UnixNanos::default(),
        params: None,
        correlation_id: None,
        causation_id: None,
    };

    client.cancel_order(cmd).unwrap();

    match recv_order_event_matching(&mut rx, |event| {
        matches!(
            event,
            OrderEventAny::CancelRejected(rejected) if rejected.client_order_id == client_order_id
        )
    })
    .await
    {
        OrderEventAny::CancelRejected(rejected) => {
            assert_eq!(rejected.client_order_id, client_order_id);
            assert_eq!(rejected.venue_order_id, Some(venue_order_id));
            assert_eq!(
                rejected.reason,
                Ustr::from("OKX error 51000: Parameter algoId error")
            );
        }
        other => panic!("Expected OrderCancelRejected event, was {other:?}"),
    }
}

#[rstest]
#[case::regular(OrderType::StopMarket, "/api/v5/trade/cancel-algos")]
#[case::advance(OrderType::TrailingStopMarket, "/api/v5/trade/cancel-advance-algos")]
#[tokio::test]
async fn test_cancel_algo_order_transient_failure_emits_no_rejection(
    #[case] order_type: OrderType,
    #[case] path: &'static str,
    #[values(StatusCode::TOO_MANY_REQUESTS, StatusCode::SERVICE_UNAVAILABLE)] status: StatusCode,
) {
    let attempts = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&attempts);

    let router = Router::new()
        .route(
            "/api/v5/account/balance",
            get(|| async { Json(load_test_data("http_get_account_balance.json")).into_response() }),
        )
        .route(
            path,
            post(move || {
                let counter = Arc::clone(&counter);
                async move {
                    if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                        status.into_response()
                    } else {
                        Json(load_test_data("http_cancel_algo_order_rejected.json")).into_response()
                    }
                }
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    let base_url = format!("http://{addr}");

    let (mut client, mut rx, cache) =
        create_test_execution_client_configured(&base_url, |config| {
            config.max_retries = 2;
            config.retry_delay_initial_ms = 1;
            config.retry_delay_max_ms = 1;
        });

    client.start().unwrap();
    let _ = drain_events(&mut rx);
    let client_order_id = ClientOrderId::new("OALGOCANCELAMBIGUOUS1");
    let order = OrderTestBuilder::new(order_type)
        .trader_id(TraderId::from("TESTER-001"))
        .strategy_id(StrategyId::from("STRATEGY-001"))
        .instrument_id(InstrumentId::from("ETH-USDT-SWAP.OKX"))
        .client_order_id(client_order_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from("1"))
        .trigger_price(Price::from("1000.00"))
        .trigger_type(TriggerType::MarkPrice)
        .trailing_offset(dec!(1))
        .trailing_offset_type(TrailingOffsetType::Price)
        .time_in_force(TimeInForce::Gtc)
        .build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, Some(*OKX_CLIENT_ID), false)
        .unwrap();
    client
        .cancel_order(CancelOrder {
            trader_id: order.trader_id(),
            client_id: Some(*OKX_CLIENT_ID),
            strategy_id: order.strategy_id(),
            instrument_id: order.instrument_id(),
            client_order_id,
            venue_order_id: Some(VenueOrderId::new("algo-1")),
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            params: None,
            correlation_id: None,
            causation_id: None,
        })
        .unwrap();

    wait_until_async(
        || async { attempts.load(Ordering::SeqCst) != 0 },
        Duration::from_secs(5),
    )
    .await;
    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await;
    client.disconnect().await.unwrap();
    server.abort();
    assert!(
        event.is_err(),
        "ambiguous cancel emitted an event: {event:?}"
    );
    assert!(drain_events(&mut rx).is_empty());
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
}

#[rstest]
fn test_batch_cancel_failure_does_not_emit_rejections() {
    let (emitter, mut rx) = test_emitter();
    let clock = get_atomic_clock_realtime();

    let contexts = vec![
        make_algo_cancel_context("O-001"),
        make_algo_cancel_context("O-002"),
        make_algo_cancel_context("O-003"),
    ];

    emit_batch_cancel_failure(&contexts, "network timeout", &emitter, clock);

    let events = drain_events(&mut rx);
    assert_eq!(
        events.len(),
        0,
        "whole batch failure should not emit per-order rejection"
    );
}

#[rstest]
fn test_batch_cancel_failure_empty_contexts() {
    let (emitter, mut rx) = test_emitter();
    let clock = get_atomic_clock_realtime();

    emit_batch_cancel_failure(&[], "error", &emitter, clock);

    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 0);
}

#[rstest]
#[tokio::test]
async fn test_trade_dedup_concurrent_inserts_only_one_wins() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let state = Arc::new(WsDispatchState::default());
    let instrument_id = InstrumentId::from("ETH-USDT-SWAP.OKX");
    let trade_id = TradeId::new("t-race");
    let new_count = Arc::new(AtomicUsize::new(0));

    let mut handles = Vec::new();

    for _ in 0..10 {
        let state = Arc::clone(&state);
        let counter = Arc::clone(&new_count);

        handles.push(tokio::spawn(async move {
            if !state.check_and_insert_trade(instrument_id, trade_id) {
                counter.fetch_add(1, Ordering::SeqCst);
            }
        }));
    }

    for h in handles {
        h.await.unwrap();
    }

    assert_eq!(
        new_count.load(Ordering::SeqCst),
        1,
        "exactly one task should see the trade as new"
    );
}

#[rstest]
#[tokio::test]
async fn test_dispatch_fill_reports_claim_trade_id_across_tasks() {
    let (emitter, mut rx) = test_emitter();
    let state = Arc::new(WsDispatchState::default());
    let fill = make_fill_report_with_trade_id("O-001", "t-race-dispatch");
    let (instrument_id, trade_id) = (fill.instrument_id, fill.trade_id);
    let mut handles = Vec::new();

    for _ in 0..8 {
        let emitter = emitter.clone();
        let state = Arc::clone(&state);
        let fill = fill.clone();

        handles.push(tokio::spawn(async move {
            dispatch_execution_reports(vec![ExecutionReport::Fill(fill)], &emitter, &state);
        }));
    }

    for handle in handles {
        handle.await.unwrap();
    }

    let events = drain_events(&mut rx);

    assert_eq!(events.len(), 1, "exactly one fill should be emitted");
    assert!(state.contains_trade(instrument_id, trade_id));
}

fn load_test_data(filename: &str) -> serde_json::Value {
    crate::common::load_test_json(filename)
}

fn swap_instrument(symbol: &str) -> InstrumentAny {
    let raw = swap_instrument_definition(symbol);
    parse_instrument_any(&raw, None, None, UnixNanos::default())
        .unwrap()
        .unwrap_or_else(|| panic!("expected parsed {symbol} instrument"))
}

fn swap_instrument_definition(symbol: &str) -> OKXInstrument {
    let response: OKXResponse<OKXInstrument> =
        serde_json::from_value(load_test_data("http_get_instruments_swap.json")).unwrap();
    response
        .data
        .into_iter()
        .find(|instrument| instrument.inst_id == Ustr::from(symbol))
        .unwrap_or_else(|| panic!("expected {symbol} fixture"))
}

fn regular_order_detail_response(params: &HashMap<String, String>) -> serde_json::Value {
    let mut response = load_test_data("http_get_orders_history.json");
    let order = &mut response["data"][0];
    let query_id = params
        .get("clOrdId")
        .or_else(|| params.get("ordId"))
        .map(String::as_str)
        .expect("expected clOrdId or ordId query parameter");

    let (algo_client_order_id, client_order_id, venue_order_id, order_type, state, price) =
        match query_id {
            "regular-venue-id" => (
                "",
                "OQUERYREGULAR1",
                "regular-venue-id",
                "limit",
                "live",
                "2000.00",
            ),
            "OQUERYREGULAR1" => (
                "",
                "OQUERYREGULAR1",
                "reused-regular-venue-id",
                "limit",
                "live",
                "2000.00",
            ),
            "market-child-venue-id" => (
                "OQUERYMARKETCHILD1",
                "",
                "market-child-venue-id",
                "market",
                "filled",
                "1000.00",
            ),
            "triggered-child-venue-id" => (
                "OQUERYTRIGGERED1",
                "",
                "triggered-child-venue-id",
                "limit",
                "filled",
                "900.00",
            ),
            "missed-child-venue-id" => (
                "OQUERYMISSEDCHILD1",
                "",
                "missed-child-venue-id",
                "limit",
                "filled",
                "850.00",
            ),
            "missed-accept-child-venue-id" => (
                "OQUERYMISSEDACCEPT1",
                "",
                "missed-accept-child-venue-id",
                "limit",
                "filled",
                "825.00",
            ),
            "single-child-venue-id" => (
                "OQUERYSINGLECHILD1",
                "",
                "single-child-venue-id",
                "limit",
                "filled",
                "800.00",
            ),
            "mass-triggered-child-venue-id" => (
                "",
                "",
                "mass-triggered-child-venue-id",
                "limit",
                "filled",
                "850.00",
            ),
            other if other.starts_with("mass-cap-child-") => {
                ("", "", other, "limit", "filled", "850.00")
            }
            "external-venue-id" => ("", "", "external-venue-id", "limit", "live", "2000.00"),
            other => panic!("unexpected regular order detail query: {other}"),
        };

    let is_filled = state == "filled";

    order["accFillSz"] = json!(if is_filled { "1" } else { "0" });
    order["algoClOrdId"] = json!(algo_client_order_id);
    order["avgPx"] = json!(if is_filled { price } else { "" });
    order["clOrdId"] = json!(client_order_id);
    order["fillPx"] = json!(if is_filled { price } else { "" });
    order["fillSz"] = json!(if is_filled { "1" } else { "" });
    order["instId"] = json!("ETH-USDT-SWAP");
    order["ordId"] = json!(venue_order_id);
    order["ordType"] = json!(order_type);
    order["posSide"] = json!("net");
    order["px"] = json!(if order_type == "market" { "" } else { price });
    order["state"] = json!(state);
    order["sz"] = json!("1");
    order["tdMode"] = json!("cross");
    response
}

fn algo_order_detail_response(params: &HashMap<String, String>) -> serde_json::Value {
    let mut response = load_test_data("http_get_orders_algo_pending_close_fraction.json");
    let order = &mut response["data"][0];
    order["algoId"] = json!(
        params
            .get("algoId")
            .map_or("unknown-algo-id", String::as_str)
    );
    order["algoClOrdId"] = json!(
        params
            .get("algoClOrdId")
            .map_or("unknown-algo-client-id", String::as_str)
    );
    order["instId"] = json!("ETH-USDT-SWAP");

    match params.get("algoClOrdId").map(String::as_str) {
        Some("OQUERYALGO1") => {
            order["algoId"] = json!("algo-venue-id");
            order["ordId"] = json!("");
            order["state"] = json!("live");
        }
        Some("OQUERYMARKETCHILD1") => {
            order["algoId"] = json!("parent-market-algo-id");
            order["ordId"] = json!("market-child-venue-id");
            order["state"] = json!("effective");
        }
        Some("OQUERYTRIGGERED1") => {
            order["algoId"] = json!("parent-algo-id");
            order["ordId"] = json!("triggered-child-venue-id");
            order["ordIdList"] = json!(["triggered-child-venue-id"]);
            order["slOrdPx"] = json!("900.00");
            order["state"] = json!("effective");
        }
        Some("OQUERYMISSEDCHILD1") => {
            order["algoId"] = json!("parent-missed-algo-id");
            order["ordId"] = json!("missed-child-venue-id");
            order["ordIdList"] = json!(["missed-child-venue-id"]);
            order["slOrdPx"] = json!("850.00");
            order["state"] = json!("effective");
        }
        Some("OQUERYMISSEDACCEPT1") => {
            order["algoId"] = json!("parent-missed-accept-algo-id");
            order["ordId"] = json!("missed-accept-child-venue-id");
            order["ordIdList"] = json!(["missed-accept-child-venue-id"]);
            order["slOrdPx"] = json!("825.00");
            order["state"] = json!("effective");
        }
        Some("OQUERYSINGLECHILD1") => {
            order["algoId"] = json!("parent-single-algo-id");
            order["ordId"] = json!("single-child-venue-id");
            order["ordIdList"] = json!(["single-child-venue-id"]);
            order["slOrdPx"] = json!("800.00");
            order["state"] = json!("effective");
        }
        None if params.get("algoId").map(String::as_str) == Some("algo-venue-id") => {
            order["algoClOrdId"] = json!("OQUERYALGO1");
            order["ordId"] = json!("");
            order["state"] = json!("live");
        }
        _ => {}
    }

    response
}

#[derive(Default)]
struct QueryOrderRouteState {
    regular_queries: tokio::sync::Mutex<Vec<HashMap<String, String>>>,
    algo_queries: tokio::sync::Mutex<Vec<HashMap<String, String>>>,
    sequence: tokio::sync::Mutex<Vec<String>>,
}

async fn start_exec_query_order_test_server(state: Arc<QueryOrderRouteState>) -> SocketAddr {
    let regular_state = Arc::clone(&state);
    let algo_state = state;

    let router = create_exec_test_router()
        .route(
            "/api/v5/public/instruments",
            get(|| async { Json(load_test_data("http_get_instruments_swap.json")) }),
        )
        .route(
            "/api/v5/account/positions",
            get(|| async { Json(json!({"code": "0", "msg": "", "data": []})) }),
        )
        .route(
            "/api/v5/trade/order",
            get(move |Query(params): Query<HashMap<String, String>>| {
                let state = Arc::clone(&regular_state);

                async move {
                    let query_id = params
                        .get("clOrdId")
                        .or_else(|| params.get("ordId"))
                        .cloned()
                        .unwrap_or_default();
                    state
                        .sequence
                        .lock()
                        .await
                        .push(format!("regular:{query_id}"));

                    if matches!(query_id.as_str(), "OQUERYUNKNOWN1" | "algo-venue-id") {
                        state.regular_queries.lock().await.push(params);
                        return Json(json!({
                            "code": "51603",
                            "msg": "Order does not exist",
                            "data": [],
                        }))
                        .into_response();
                    }

                    let response = regular_order_detail_response(&params);
                    state.regular_queries.lock().await.push(params);
                    Json(response).into_response()
                }
            }),
        )
        .route(
            "/api/v5/trade/order-algo",
            get(move |Query(params): Query<HashMap<String, String>>| {
                let state = Arc::clone(&algo_state);

                async move {
                    let query_id = params
                        .get("algoClOrdId")
                        .or_else(|| params.get("algoId"))
                        .cloned()
                        .unwrap_or_default();
                    state.sequence.lock().await.push(format!("algo:{query_id}"));
                    state.algo_queries.lock().await.push(params.clone());

                    Json(algo_order_detail_response(&params))
                }
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    addr
}

async fn create_query_order_test_client() -> (
    OKXExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
    Arc<QueryOrderRouteState>,
) {
    let state = Arc::new(QueryOrderRouteState::default());
    let addr = start_exec_query_order_test_server(Arc::clone(&state)).await;
    let base_url = format!("http://{addr}");

    let (mut client, mut rx, cache) =
        create_test_execution_client_configured(&base_url, |config| {
            config.instrument_types = vec![OKXInstrumentType::Swap];
        });

    client.on_instrument(swap_instrument("ETH-USDT-SWAP"));
    client.start().unwrap();
    let _ = drain_events(&mut rx);

    (client, rx, cache, state)
}

fn create_exec_test_router() -> Router {
    Router::new()
        .route(
            "/api/v5/account/config",
            get(|| async { Json(load_test_data("http_get_account_configuration.json")) }),
        )
        .route(
            "/api/v5/account/balance",
            get(|_headers: HeaderMap| async {
                axum::Json(load_test_data("http_get_account_balance.json")).into_response()
            }),
        )
}

#[derive(Clone, Default)]
struct WsTeardownState {
    opened: Arc<AtomicUsize>,
    closed: Arc<AtomicUsize>,
    messages: Option<tokio::sync::broadcast::Sender<serde_json::Value>>,
    order_requests: Option<tokio::sync::mpsc::UnboundedSender<Value>>,
    subscriptions: Arc<tokio::sync::Mutex<Vec<(String, Value)>>>,
    startup_messages: Arc<tokio::sync::Mutex<Vec<Value>>>,
}

async fn handle_exec_ws_upgrade(
    ws: WebSocketUpgrade,
    uri: Uri,
    State(state): State<Arc<WsTeardownState>>,
) -> Response {
    ws.on_upgrade(move |socket| handle_exec_ws_socket(socket, uri.path().to_string(), state))
}

async fn handle_exec_ws_socket(mut socket: WebSocket, path: String, state: Arc<WsTeardownState>) {
    state.opened.fetch_add(1, Ordering::Relaxed);

    let mut messages = state
        .messages
        .as_ref()
        .map(tokio::sync::broadcast::Sender::subscribe);

    loop {
        let message = tokio::select! {
            message = socket.next() => match message {
                Some(Ok(message)) => message,
                _ => break,
            },
            message = async {
                match &mut messages {
                    Some(rx) => rx.recv().await.unwrap(),
                    None => std::future::pending().await,
                }
            } => {
                if message.is_null() {
                    let _ = socket.send(Message::Close(None)).await;
                    break;
                }

                if socket
                    .send(Message::Text(message.to_string().into()))
                    .await
                    .is_err()
                {
                    break;
                }

                continue;
            }
        };

        if let Message::Text(text) = &message
            && let Ok(request) = serde_json::from_str::<Value>(text)
        {
            if request["op"] == "subscribe" {
                state
                    .subscriptions
                    .lock()
                    .await
                    .push((path.clone(), request.clone()));

                if request["args"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|arg| arg["channel"] == "positions")
                {
                    let messages = std::mem::take(&mut *state.startup_messages.lock().await);
                    for message in messages {
                        let text = message.to_string();
                        socket.send(Message::Text(text.into())).await.unwrap();
                    }
                }
            }

            if matches!(request["op"].as_str(), Some("order" | "batch-orders"))
                && let Some(tx) = &state.order_requests
            {
                tx.send(request).unwrap();
            }
        }

        if let Message::Text(text) = message
            && text.contains("\"op\":\"login\"")
            && socket
                .send(Message::Text(
                    "{\"event\":\"login\",\"code\":\"0\",\"msg\":\"\",\"connId\":\"test\"}"
                        .to_string()
                        .into(),
                ))
                .await
                .is_err()
        {
            break;
        }
    }

    state.closed.fetch_add(1, Ordering::Relaxed);
}

/// Serves instrument fixtures, a failing account balance endpoint, and
/// WebSocket endpoints that stay open until the client closes them.
async fn start_exec_session_failure_server() -> (SocketAddr, Arc<WsTeardownState>) {
    let ws_state = Arc::new(WsTeardownState::default());
    let router = Router::new()
        .route(
            "/api/v5/account/config",
            get(|| async { Json(load_test_data("http_get_account_configuration.json")) }),
        )
        .route(
            "/api/v5/account/positions",
            get(|| async { Json(json!({"code": "0", "msg": "", "data": []})) }),
        )
        .route(
            "/ws/v5/private",
            get(handle_exec_ws_upgrade).with_state(Arc::clone(&ws_state)),
        )
        .route(
            "/ws/v5/business",
            get(handle_exec_ws_upgrade).with_state(Arc::clone(&ws_state)),
        )
        .route(
            "/api/v5/public/instruments",
            get(|| async { Json(load_test_data("http_get_instruments_swap.json")) }),
        )
        .route(
            "/api/v5/account/balance",
            get(|| async { StatusCode::INTERNAL_SERVER_ERROR }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    (addr, ws_state)
}

#[derive(Default)]
#[allow(
    clippy::struct_field_names,
    reason = "field names document which report route each captured query belongs to"
)]
struct ReportRouteState {
    include_regular_orders: bool,
    regular_child_response: Option<serde_json::Value>,
    regular_pending_response: Option<serde_json::Value>,
    balance_response: Option<serde_json::Value>,
    regular_fill_pages: HashMap<String, Value>,
    spread_order_history_response: Option<Value>,
    spread_trade_response: Option<Value>,
    position_response: Option<serde_json::Value>,
    position_queries: tokio::sync::Mutex<Vec<HashMap<String, String>>>,
    regular_order_detail_queries: tokio::sync::Mutex<Vec<HashMap<String, String>>>,
    regular_order_pending_queries: tokio::sync::Mutex<Vec<HashMap<String, String>>>,
    regular_order_history_queries: tokio::sync::Mutex<Vec<HashMap<String, String>>>,
    algo_order_pending_queries: tokio::sync::Mutex<Vec<HashMap<String, String>>>,
    algo_order_history_queries: tokio::sync::Mutex<Vec<HashMap<String, String>>>,
    spread_order_pending_queries: tokio::sync::Mutex<Vec<HashMap<String, String>>>,
    spread_order_history_queries: tokio::sync::Mutex<Vec<HashMap<String, String>>>,
    regular_fill_queries: tokio::sync::Mutex<Vec<HashMap<String, String>>>,
    regular_fill_history_queries: tokio::sync::Mutex<Vec<HashMap<String, String>>>,
    spread_trade_queries: tokio::sync::Mutex<Vec<HashMap<String, String>>>,
}

impl ReportRouteState {
    fn regular_fill_page(&self, params: &HashMap<String, String>) -> Option<Value> {
        let cursor = params.get("after").map_or("", String::as_str);
        self.regular_fill_pages.get(cursor).cloned()
    }
}

async fn start_exec_test_server() -> SocketAddr {
    let router = create_exec_test_router();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    let health_url = format!("http://{addr}/api/v5/account/balance");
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

async fn start_exec_report_test_server(state: Arc<ReportRouteState>) -> SocketAddr {
    let router = create_exec_report_test_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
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

    addr
}

fn create_exec_report_test_router(state: Arc<ReportRouteState>) -> Router {
    let regular_detail_state = Arc::clone(&state);
    let regular_pending_state = Arc::clone(&state);
    let regular_history_state = Arc::clone(&state);
    let algo_pending_state = Arc::clone(&state);
    let algo_history_state = Arc::clone(&state);
    let spread_pending_state = Arc::clone(&state);
    let spread_history_state = Arc::clone(&state);
    let regular_fill_state = Arc::clone(&state);
    let regular_fill_history_state = Arc::clone(&state);
    let spread_trade_state = Arc::clone(&state);
    let position_state = Arc::clone(&state);
    let balance_state = state;

    Router::new()
        .route("/health", get(|| async { Json(json!({"ok": true})) }))
        .route(
            "/api/v5/trade/order",
            get(move |Query(params): Query<HashMap<String, String>>| {
                let state = Arc::clone(&regular_detail_state);
                async move {
                    state.regular_order_detail_queries.lock().await.push(params);
                    Json(
                        state
                            .regular_child_response
                            .clone()
                            .unwrap_or_else(|| json!({"code": "0", "msg": "", "data": []})),
                    )
                    .into_response()
                }
            }),
        )
        .route(
            "/api/v5/trade/orders-pending",
            get(move |Query(params): Query<HashMap<String, String>>| {
                let state = Arc::clone(&regular_pending_state);

                async move {
                    let is_swap = params.get("instType").is_some_and(|value| value == "SWAP");
                    let is_spot = params.get("instType").is_some_and(|value| value == "SPOT");
                    state
                        .regular_order_pending_queries
                        .lock()
                        .await
                        .push(params);

                    if state.include_regular_orders && is_swap {
                        return Json(load_test_data("http_get_orders_pending.json"))
                            .into_response();
                    }

                    if is_spot && let Some(response) = &state.regular_pending_response {
                        return Json(response.clone()).into_response();
                    }

                    Json(json!({"code": "0", "msg": "", "data": []})).into_response()
                }
            }),
        )
        .route(
            "/api/v5/trade/orders-history",
            get(move |Query(params): Query<HashMap<String, String>>| {
                let state = Arc::clone(&regular_history_state);

                async move {
                    let is_spot = params.get("instType").is_some_and(|value| value == "SPOT");
                    let is_swap = params.get("instType").is_some_and(|value| value == "SWAP");
                    state
                        .regular_order_history_queries
                        .lock()
                        .await
                        .push(params);

                    if state.include_regular_orders && is_swap {
                        return Json(load_test_data("http_get_orders_history.json"))
                            .into_response();
                    }

                    if !is_spot {
                        return Json(json!({"code": "0", "msg": "", "data": []})).into_response();
                    }

                    let mut response =
                        load_test_data("ws_orders_algo_child_filled_empty_cl_ord_id.json");
                    response["code"] = json!("0");
                    response["msg"] = json!("");
                    Json(response).into_response()
                }
            }),
        )
        .route(
            "/api/v5/trade/orders-algo-pending",
            get(move |Query(params): Query<HashMap<String, String>>| {
                let state = Arc::clone(&algo_pending_state);
                async move {
                    state.algo_order_pending_queries.lock().await.push(params);
                    Json(json!({"code": "0", "msg": "", "data": []})).into_response()
                }
            }),
        )
        .route(
            "/api/v5/trade/orders-algo-history",
            get(move |Query(params): Query<HashMap<String, String>>| {
                let state = Arc::clone(&algo_history_state);

                async move {
                    let returns_parent =
                        params.get("instType").is_some_and(|value| value == "SPOT")
                            && params
                                .get("ordType")
                                .is_some_and(|value| value == "trigger")
                            && params
                                .get("state")
                                .is_some_and(|value| value == "effective");
                    state.algo_order_history_queries.lock().await.push(params);

                    if !returns_parent {
                        return Json(json!({"code": "0", "msg": "", "data": []})).into_response();
                    }

                    let mut response = load_test_data("http_get_orders_algo_history.json");
                    let order = &mut response["data"][0];
                    order["actualPx"] = json!("1886.00");
                    order["actualSide"] = json!("buy");
                    order["actualSz"] = json!("0.003");
                    order["algoClOrdId"] = json!(MARGIN_SPOT_PARENT_CLIENT_ORDER_ID);
                    order["algoId"] = json!(MARGIN_SPOT_PARENT_VENUE_ORDER_ID);
                    order["clOrdId"] = json!("");
                    order["instId"] = json!("ETH-USDT");
                    order["instType"] = json!("SPOT");
                    order["ordId"] = json!(MARGIN_SPOT_CHILD_VENUE_ORDER_ID);
                    order["ordPx"] = json!("1886.00");
                    order["posSide"] = json!("net");
                    order["side"] = json!("buy");
                    order["sz"] = json!("0.003");
                    order["tdMode"] = json!("cross");
                    order["triggerPx"] = json!("1887.00");
                    Json(response).into_response()
                }
            }),
        )
        .route(
            "/api/v5/sprd/orders-pending",
            get(move |Query(params): Query<HashMap<String, String>>| {
                let state = Arc::clone(&spread_pending_state);
                async move {
                    state.spread_order_pending_queries.lock().await.push(params);
                    Json(load_test_data("http_get_spread_orders.json")).into_response()
                }
            }),
        )
        .route(
            "/api/v5/sprd/orders-history",
            get(move |Query(params): Query<HashMap<String, String>>| {
                let state = Arc::clone(&spread_history_state);
                async move {
                    state.spread_order_history_queries.lock().await.push(params);

                    if let Some(response) = &state.spread_order_history_response {
                        return Json(response.clone()).into_response();
                    }

                    let mut response = load_test_data("http_get_spread_orders.json");
                    response["data"][0]["ordId"] = json!("12346");
                    response["data"][0]["clOrdId"] = json!("O-spread-closed");
                    response["data"][0]["state"] = json!("canceled");
                    Json(response).into_response()
                }
            }),
        )
        .route(
            "/api/v5/trade/fills",
            get(move |Query(params): Query<HashMap<String, String>>| {
                let state = Arc::clone(&regular_fill_state);

                async move {
                    let is_spot = params.get("instType").is_some_and(|value| value == "SPOT");
                    let page = state.regular_fill_page(&params).or_else(|| {
                        is_spot.then(|| {
                            let mut response =
                                load_test_data("ws_orders_algo_child_filled_empty_cl_ord_id.json");
                            response["code"] = json!("0");
                            response["msg"] = json!("");
                            response["data"][0]["billId"] = json!("bill-margin-spot-1");
                            response["data"][0]["ts"] = json!("1786550400100");
                            response
                        })
                    });

                    state.regular_fill_queries.lock().await.push(params);
                    let page = page.unwrap_or_else(|| json!({"code": "0", "msg": "", "data": []}));
                    Json(page).into_response()
                }
            }),
        )
        .route(
            "/api/v5/trade/fills-history",
            get(move |Query(params): Query<HashMap<String, String>>| {
                let state = Arc::clone(&regular_fill_history_state);
                async move {
                    let page = state.regular_fill_page(&params);
                    state.regular_fill_history_queries.lock().await.push(params);
                    let page = page.unwrap_or_else(|| json!({"code": "0", "msg": "", "data": []}));
                    Json(page).into_response()
                }
            }),
        )
        .route(
            "/api/v5/sprd/trades",
            get(move |Query(params): Query<HashMap<String, String>>| {
                let state = Arc::clone(&spread_trade_state);
                async move {
                    state.spread_trade_queries.lock().await.push(params);
                    Json(
                        state
                            .spread_trade_response
                            .clone()
                            .unwrap_or_else(|| load_test_data("http_get_spread_trades.json")),
                    )
                    .into_response()
                }
            }),
        )
        .route(
            "/api/v5/account/positions",
            get(move |Query(params): Query<HashMap<String, String>>| {
                let state = Arc::clone(&position_state);
                async move {
                    state.position_queries.lock().await.push(params);
                    Json(
                        state
                            .position_response
                            .clone()
                            .unwrap_or_else(|| json!({"code": "0", "msg": "", "data": []})),
                    )
                    .into_response()
                }
            }),
        )
        .route(
            "/api/v5/account/balance",
            get(move || {
                let state = Arc::clone(&balance_state);

                async move {
                    Json(
                        state
                            .balance_response
                            .clone()
                            .unwrap_or_else(|| load_test_data("http_get_account_balance.json")),
                    )
                    .into_response()
                }
            }),
        )
}

fn create_test_execution_client(
    base_url: &str,
) -> (
    OKXExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
) {
    create_test_execution_client_configured(base_url, |_| {})
}

fn create_test_execution_client_configured(
    base_url: &str,
    configure: impl FnOnce(&mut OKXExecutionClientConfig),
) -> (
    OKXExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
) {
    let trader_id = TraderId::from("TESTER-001");
    let account_id = AccountId::from("OKX-001");
    let client_id = *OKX_CLIENT_ID;

    let cache = Rc::new(RefCell::new(Cache::default()));

    let mut config = OKXExecutionClientConfig {
        account_id,
        base_url_http: Some(base_url.to_string()),
        base_url_ws_private: Some("ws://127.0.0.1:19999/ws/v5/private".to_string()),
        base_url_ws_business: Some("ws://127.0.0.1:19999/ws/v5/business".to_string()),
        api_key: Some("test_key".into()),
        api_secret: Some("test_secret".into()),
        api_passphrase: Some("test_passphrase".into()),
        ..Default::default()
    };

    configure(&mut config);

    let core = ExecutionClientCore::new(
        trader_id,
        client_id,
        *OKX_VENUE,
        config.oms_type.unwrap_or(OmsType::Hedging),
        account_id,
        AccountType::Margin,
        None,
        cache.clone(),
    );

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    set_exec_event_sender(tx);

    let client = OKXExecutionClient::new(core, config).unwrap();

    (client, rx, cache)
}

#[rstest]
#[case::default(vec![], "BTC-USDT.OKX", false)]
#[case::spot(vec![OKXInstrumentType::Spot], "BTC-USDT.OKX", false)]
#[case::margin(vec![OKXInstrumentType::Margin], "BTC-USDT.OKX", false)]
#[case::mixed_spot(vec![OKXInstrumentType::Spot, OKXInstrumentType::Swap], "BTC-USDT.OKX", false)]
#[case::swap(vec![OKXInstrumentType::Swap], "BTC-USDT-SWAP.OKX", true)]
#[case::future(vec![OKXInstrumentType::Futures], "BTC-USDT-301220.OKX", true)]
#[case::option(vec![OKXInstrumentType::Option], "BTC-USD-301220-50000-C.OKX", true)]
#[case::unconfigured(vec![OKXInstrumentType::Spot], "BTC-USDT-SWAP.OKX", false)]
#[case::other_derivative(vec![OKXInstrumentType::Swap], "BTC-USDT-301220.OKX", false)]
#[case::unknown(vec![OKXInstrumentType::Swap], "UNKNOWN.OKX", false)]
#[case::spread(vec![OKXInstrumentType::Swap], "BTC-USDT-SWAP_BTC-USDT-301220.OKX", false)]
fn test_bulk_position_coverage(
    #[case] instrument_types: Vec<OKXInstrumentType>,
    #[case] instrument_id: &str,
    #[case] expected: bool,
) {
    let (client, _rx, _cache) =
        create_test_execution_client_configured("http://127.0.0.1:1", |config| {
            config.instrument_types = instrument_types;
            if config.instrument_types.contains(&OKXInstrumentType::Option) {
                config.instrument_families = Some(vec!["BTC-USD".to_string()]);
            }
        });

    assert_eq!(
        client.provides_bulk_position_coverage(InstrumentId::from(instrument_id)),
        expected
    );
}

#[rstest]
#[case::default(vec![])]
#[case::spot(vec![OKXInstrumentType::Spot])]
#[case::margin(vec![OKXInstrumentType::Margin])]
#[case::mixed(vec![OKXInstrumentType::Spot, OKXInstrumentType::Swap])]
#[tokio::test]
async fn test_position_check_preserves_spot_position_without_reports(
    #[case] instrument_types: Vec<OKXInstrumentType>,
) {
    let state = Arc::new(ReportRouteState::default());
    let addr = start_exec_report_test_server(state).await;

    let (mut client, _rx, cache) =
        create_test_execution_client_configured(&format!("http://{addr}"), |config| {
            config.instrument_types = instrument_types;
        });

    let position = add_open_spot_position(&mut client, &cache);
    let position_id = position.id;
    let mut manager = position_check_manager(cache.clone());

    let mut events = Vec::new();
    for _ in 0..2 {
        events.extend(manager.check_positions_consistency(&[&client]).await);
    }

    assert!(
        events.is_empty(),
        "Unexpected reconciliation events: {events:?}"
    );
    let cache = cache.borrow();
    assert!(cache.orders_refs(None, None, None, None, None).is_empty());
    assert_eq!(cache.positions_open(None, None, None, None, None).len(), 1);
    let retained = cache.position(&position_id).unwrap();
    assert_eq!(retained.quantity, position.quantity);
    assert_eq!(retained.signed_decimal_qty(), position.signed_decimal_qty());
    assert_eq!(retained.side, position.side);
    assert_eq!(retained.avg_px_open, position.avg_px_open);
    assert_eq!(retained.event_count(), position.event_count());
}

/// Adds a margin account and an open LONG `ETH-USDT` position of 1 ETH at 50,000 to `cache`.
fn add_open_spot_position(client: &mut OKXExecutionClient, cache: &Rc<RefCell<Cache>>) -> Position {
    let instrument = make_margin_spot_report_instrument();
    client.on_instrument(instrument.clone());

    let account_state = AccountState::new(
        client.account_id(),
        AccountType::Margin,
        vec![AccountBalance::new(
            Money::from("100000 USDT"),
            Money::from("0 USDT"),
            Money::from("100000 USDT"),
        )],
        vec![],
        true,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        None,
    );

    cache
        .borrow_mut()
        .add_account(AccountAny::Margin(MarginAccount::new(account_state, true)))
        .unwrap();
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000000"))
        .build();
    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::from("T-SPOT-OPEN")),
        Some(PositionId::from("P-SPOT-RETAINED")),
        Some(Price::from("50000.00")),
        None,
        None,
        None,
        None,
        Some(client.account_id()),
    );
    let position = Position::new(&instrument, fill.into());
    cache.borrow_mut().add_instrument(instrument).unwrap();
    cache
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();

    position
}

fn position_check_manager(cache: Rc<RefCell<Cache>>) -> ExecutionManager {
    ExecutionManager::new(
        Rc::new(RefCell::new(VirtualClock::new())),
        cache,
        ExecutionManagerConfig {
            position_check_threshold_ns: DurationNanos::ZERO,
            ..Default::default()
        },
    )
    .unwrap()
}

#[rstest]
#[case::matching(&[("ETH", "1", "")], "USDT", vec![])]
#[case::reduced(&[("ETH", "0.4", "")], "USDT", vec!["0.600000"])]
#[case::zero_balance(&[("ETH", "0", "")], "USDT", vec![])]
#[case::no_balance_row(&[("USDT", "100", "")], "USDT", vec![])]
#[case::borrowed_long(&[("ETH", "0.4", "0.1")], "USDT", vec!["0.600000"])]
#[case::borrowed_short_closes_long_without_entry_price(&[("ETH", "-1", "1")], "USDT", vec!["1.000000"])]
#[case::unreadable(&[("ETH", "0.4", "x")], "USDT", vec![])]
#[case::other_quote(&[("ETH", "0.4", "")], "USDC", vec![])]
#[tokio::test]
async fn test_position_check_reconciles_spot_position_reports(
    #[case] details: &[(&str, &str, &str)],
    #[case] quote_currency: &str,
    #[case] expected_sells: Vec<&str>,
) {
    let state = Arc::new(ReportRouteState {
        balance_response: Some(crate::common::balance_response(details)),
        ..Default::default()
    });

    let addr = start_exec_report_test_server(state).await;

    let (mut client, _rx, cache) =
        create_test_execution_client_configured(&format!("http://{addr}"), |config| {
            config.oms_type = Some(OmsType::Netting);
            config.use_spot_position_reports = true;
            config.spot_positions_quote_currency = quote_currency.to_string();
        });

    add_open_spot_position(&mut client, &cache);
    let mut manager = position_check_manager(cache);

    let events = manager.check_positions_consistency(&[&client]).await;

    let sells: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some((fill.order_side, fill.last_qty, fill.last_px)),
            _ => None,
        })
        .collect();

    let expected_sells: Vec<_> = expected_sells
        .into_iter()
        .map(|quantity| {
            (
                OrderSide::Sell,
                Quantity::from(quantity),
                Price::from("50000.00"),
            )
        })
        .collect();

    assert_eq!(sells, expected_sells, "{events:?}");
}

#[rstest]
#[case::hedging(true, OmsType::Hedging, false)]
#[case::unspecified(true, OmsType::Unspecified, false)]
#[case::netting(true, OmsType::Netting, true)]
#[case::disabled_hedging(false, OmsType::Hedging, true)]
fn test_spot_position_reports_require_netting_oms(
    #[case] use_spot_position_reports: bool,
    #[case] oms_type: OmsType,
    #[case] expected: bool,
) {
    let account_id = AccountId::from("OKX-001");

    let core = ExecutionClientCore::new(
        TraderId::from("TESTER-001"),
        *OKX_CLIENT_ID,
        *OKX_VENUE,
        oms_type,
        account_id,
        AccountType::Cash,
        None,
        Rc::new(RefCell::new(Cache::default())),
    );

    let config = OKXExecutionClientConfig {
        account_id,
        api_key: Some("test_key".into()),
        api_secret: Some("test_secret".into()),
        api_passphrase: Some("test_passphrase".into()),
        use_spot_position_reports,
        ..Default::default()
    };

    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    set_exec_event_sender(tx);

    let error = OKXExecutionClient::new(core, config)
        .err()
        .map(|e| e.to_string());

    let expected = (!expected).then(|| {
        format!(
            "`use_spot_position_reports` requires a NETTING OMS, was {oms_type}; set `oms_type` to NETTING"
        )
    });

    assert_eq!(error, expected);
}

#[rstest]
#[case::spot(vec![OKXInstrumentType::Spot], "ETH-USDT.OKX", false)]
#[case::mixed_spot(vec![OKXInstrumentType::Spot, OKXInstrumentType::Swap], "ETH-USDT.OKX", false)]
#[case::mixed_swap(vec![OKXInstrumentType::Spot, OKXInstrumentType::Swap], "BTC-USDT-SWAP.OKX", true)]
fn test_bulk_position_coverage_with_spot_position_reports(
    #[case] instrument_types: Vec<OKXInstrumentType>,
    #[case] instrument_id: &str,
    #[case] expected: bool,
) {
    let (mut client, _rx, _cache) =
        create_test_execution_client_configured("http://127.0.0.1:1", |config| {
            config.oms_type = Some(OmsType::Netting);
            config.instrument_types = instrument_types;
            config.use_spot_position_reports = true;
        });

    client.on_instrument(make_margin_spot_report_instrument());

    assert_eq!(
        client.provides_bulk_position_coverage(InstrumentId::from(instrument_id)),
        expected
    );
}

#[rstest]
#[case::enabled(true, None, vec![("ETH-USDT.OKX", PositionSide::Long, "1.500000")])]
#[case::enabled_scoped(true, Some("ETH-USDT.OKX"), vec![("ETH-USDT.OKX", PositionSide::Long, "1.500000")])]
#[case::enabled_scoped_derivative(true, Some("ETH-USDT-SWAP.OKX"), vec![])]
#[case::disabled(false, None, vec![])]
#[case::disabled_scoped(false, Some("ETH-USDT.OKX"), vec![])]
#[tokio::test]
async fn test_generate_position_status_reports_with_spot_position_reports(
    #[case] use_spot_position_reports: bool,
    #[case] instrument_id: Option<&str>,
    #[case] expected: Vec<(&str, PositionSide, &str)>,
) {
    let state = Arc::new(ReportRouteState {
        balance_response: Some(crate::common::balance_response(&[("ETH", "1.5", "")])),
        ..Default::default()
    });

    let addr = start_exec_report_test_server(state).await;

    let (mut client, _rx, _cache) =
        create_test_execution_client_configured(&format!("http://{addr}"), |config| {
            config.oms_type = Some(OmsType::Netting);
            config.instrument_types = vec![OKXInstrumentType::Spot, OKXInstrumentType::Swap];
            config.use_spot_position_reports = use_spot_position_reports;
        });

    client.on_instrument(make_margin_spot_report_instrument());
    client.on_instrument(swap_instrument("ETH-USDT-SWAP"));

    let command = GeneratePositionStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        instrument_id.map(InstrumentId::from),
        None,
        None,
        None,
        None,
        None,
    );

    let reports = client
        .generate_position_status_reports(&command)
        .await
        .unwrap();

    let actual: Vec<_> = reports
        .iter()
        .map(|report| {
            (
                report.instrument_id,
                report.position_side,
                report.quantity,
                report.avg_px_open,
            )
        })
        .collect();

    let expected: Vec<_> = expected
        .into_iter()
        .map(|(instrument_id, position_side, quantity)| {
            (
                InstrumentId::from(instrument_id),
                position_side,
                Quantity::from(quantity),
                None,
            )
        })
        .collect();

    assert_eq!(actual, expected);
}

#[rstest]
#[case::spot(false, OKXInstrumentType::Spot)]
#[case::spot_margin(true, OKXInstrumentType::Spot)]
#[case::margin_type(false, OKXInstrumentType::Margin)]
#[tokio::test]
async fn test_generate_spot_position_reports_with_borrowing(
    #[case] use_spot_margin: bool,
    #[case] instrument_type: OKXInstrumentType,
    #[values(None, Some("ETH-USDT.OKX"))] instrument_id: Option<&str>,
) {
    let state = Arc::new(ReportRouteState {
        balance_response: Some(crate::common::balance_response(&[("ETH", "-1.5", "1.5")])),
        ..Default::default()
    });

    let addr = start_exec_report_test_server(state).await;

    let (mut client, _rx, _cache) =
        create_test_execution_client_configured(&format!("http://{addr}"), |config| {
            config.oms_type = Some(OmsType::Netting);
            config.instrument_types = vec![instrument_type];
            config.use_spot_position_reports = true;
            config.use_spot_margin = use_spot_margin;
        });

    client.on_instrument(make_margin_spot_report_instrument());

    let command = GeneratePositionStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        instrument_id.map(InstrumentId::from),
        None,
        None,
        None,
        None,
        None,
    );

    let reports = client
        .generate_position_status_reports(&command)
        .await
        .unwrap();

    assert_eq!(reports.len(), 1);
    let report = &reports[0];
    assert_eq!(report.account_id, AccountId::from("OKX-001"));
    assert_eq!(report.instrument_id, InstrumentId::from("ETH-USDT.OKX"));
    assert_eq!(report.position_side, PositionSide::Short);
    assert_eq!(report.quantity, Quantity::from("1.500000"));
    assert_eq!(report.avg_px_open, None);
    assert_eq!(report.venue_position_id, None);
    assert_eq!(report.ts_last, report.ts_init);
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_fails_on_spot_position_report_error() {
    let state = Arc::new(ReportRouteState {
        balance_response: Some(crate::common::balance_response(&[("ETH", "1", "x")])),
        position_response: Some(load_test_data("http_get_positions.json")),
        ..Default::default()
    });

    let addr = start_exec_report_test_server(state).await;

    let (mut client, _rx, _cache) =
        create_test_execution_client_configured(&format!("http://{addr}"), |config| {
            config.oms_type = Some(OmsType::Netting);
            config.instrument_types = vec![OKXInstrumentType::Spot, OKXInstrumentType::Swap];
            config.use_spot_position_reports = true;
        });

    client.on_instrument(make_margin_spot_report_instrument());
    client.on_instrument(swap_instrument("BTC-USDT-SWAP"));

    let error = client.generate_mass_status(None).await.unwrap_err();

    assert_eq!(error.to_string(), "invalid liab 'x' for ETH");
}

fn make_margin_spot_report_instrument() -> InstrumentAny {
    let mut instrument = currency_pair_ethusdt();
    instrument.id = InstrumentId::from("ETH-USDT.OKX");
    instrument.raw_symbol = Symbol::from("ETH-USDT");
    InstrumentAny::CurrencyPair(instrument)
}

fn assert_margin_spot_queries(queries: &[HashMap<String, String>]) {
    let margin_count = queries
        .iter()
        .filter(|query| query.get("instType").is_some_and(|value| value == "MARGIN"))
        .count();
    let spot_count = queries
        .iter()
        .filter(|query| query.get("instType").is_some_and(|value| value == "SPOT"))
        .count();

    assert!(margin_count > 0);
    assert_eq!(margin_count, spot_count);
    assert_eq!(queries.len(), margin_count + spot_count);
}

#[rstest]
#[tokio::test]
async fn test_query_account_does_not_block_within_runtime() {
    let addr = start_exec_test_server().await;
    let base_url = format!("http://{addr}");

    let (mut client, mut rx, _cache) = create_test_execution_client(&base_url);

    client.start().unwrap();

    let cmd = QueryAccount::new(
        TraderId::from("TESTER-001"),
        Some(*OKX_CLIENT_ID),
        AccountId::from("OKX-001"),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    );

    let result = client.query_account(cmd);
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
async fn test_margin_only_restart_recovers_spot_order_status_reports() {
    let state = Arc::new(ReportRouteState::default());
    let addr = start_exec_report_test_server(Arc::clone(&state)).await;
    let base_url = format!("http://{addr}");

    let (mut client, _rx, _cache) = create_test_execution_client_configured(&base_url, |config| {
        config.instrument_types = vec![OKXInstrumentType::Margin];
        config.margin_mode = Some(OKXMarginMode::Cross);
        config.use_spot_margin = true;
    });

    client.on_instrument(make_margin_spot_report_instrument());

    let cmd = GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        false,
        None,
        None,
        None,
        None,
        None,
        None,
    );

    let reports = client.generate_order_status_reports(&cmd).await.unwrap();
    let regular_pending_queries = state.regular_order_pending_queries.lock().await;
    let regular_history_queries = state.regular_order_history_queries.lock().await;
    let algo_pending_queries = state.algo_order_pending_queries.lock().await;
    let algo_history_queries = state.algo_order_history_queries.lock().await;

    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].instrument_id, InstrumentId::from("ETH-USDT.OKX"));
    assert_eq!(
        reports[0].client_order_id,
        Some(ClientOrderId::from(MARGIN_SPOT_PARENT_CLIENT_ORDER_ID))
    );
    assert_eq!(
        reports[0].venue_order_id,
        VenueOrderId::from(MARGIN_SPOT_CHILD_VENUE_ORDER_ID)
    );
    assert_eq!(reports[0].order_status, OrderStatus::Filled);
    assert_eq!(reports[0].filled_qty, Quantity::from("0.003"));
    assert_margin_spot_queries(&regular_pending_queries);
    assert_margin_spot_queries(&regular_history_queries);
    assert_margin_spot_queries(&algo_pending_queries);
    assert_margin_spot_queries(&algo_history_queries);
}

#[rstest]
#[tokio::test]
async fn test_margin_only_restart_recovers_spot_fill_reports() {
    let state = Arc::new(ReportRouteState::default());
    let addr = start_exec_report_test_server(Arc::clone(&state)).await;
    let base_url = format!("http://{addr}");

    let (mut client, _rx, _cache) = create_test_execution_client_configured(&base_url, |config| {
        config.instrument_types = vec![OKXInstrumentType::Margin];
        config.margin_mode = Some(OKXMarginMode::Cross);
        config.use_spot_margin = true;
    });

    client.on_instrument(make_margin_spot_report_instrument());

    let cmd = GenerateFillReports::new(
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

    let reports = client.generate_fill_reports(cmd).await.unwrap();
    let regular_fill_queries = state.regular_fill_queries.lock().await;

    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].instrument_id, InstrumentId::from("ETH-USDT.OKX"));
    assert_eq!(reports[0].client_order_id, None);
    assert_eq!(
        reports[0].venue_order_id,
        VenueOrderId::from(MARGIN_SPOT_CHILD_VENUE_ORDER_ID)
    );
    assert_eq!(reports[0].trade_id, TradeId::new(MARGIN_SPOT_TRADE_ID));
    assert_eq!(reports[0].last_qty, Quantity::from("0.003"));
    assert_eq!(reports[0].last_px, Price::from("1886.00"));
    assert_margin_spot_queries(&regular_fill_queries);
}

#[rstest]
#[tokio::test]
async fn test_query_order_routes_cached_regular_pretrigger_algo_and_unknown_orders() {
    let (client, mut rx, cache, state) = create_query_order_test_client().await;

    let regular_client_order_id = ClientOrderId::from("OQUERYREGULAR1");
    let regular_venue_order_id = VenueOrderId::from("regular-venue-id");
    let regular_order =
        build_test_regular_order_with_venue_id(regular_client_order_id, regular_venue_order_id);
    cache
        .borrow_mut()
        .add_order(regular_order, None, Some(*OKX_CLIENT_ID), false)
        .unwrap();
    client
        .query_order(query_order_command(
            regular_client_order_id,
            Some(VenueOrderId::from("stale-regular-venue-id")),
        ))
        .unwrap();
    let regular_report = recv_query_order_report(&mut rx, Some(regular_client_order_id)).await;
    assert_eq!(regular_report.order_type, OrderType::Limit);
    assert_eq!(regular_report.venue_order_id, regular_venue_order_id);

    let algo_client_order_id = ClientOrderId::from("OQUERYALGO1");
    let algo_venue_order_id = VenueOrderId::from("algo-venue-id");
    let algo_order = build_test_conditional_order_with_single_venue_id(
        algo_client_order_id,
        algo_venue_order_id,
    );
    cache
        .borrow_mut()
        .add_order(algo_order, None, Some(*OKX_CLIENT_ID), false)
        .unwrap();
    client
        .query_order(query_order_command(
            algo_client_order_id,
            Some(algo_venue_order_id),
        ))
        .unwrap();
    let algo_report = recv_query_order_report(&mut rx, Some(algo_client_order_id)).await;
    assert_eq!(algo_report.order_type, OrderType::StopMarket);

    let unknown_client_order_id = ClientOrderId::from("OQUERYUNKNOWN1");
    client
        .query_order(query_order_command(unknown_client_order_id, None))
        .unwrap();
    let unknown_report = recv_query_order_report(&mut rx, Some(unknown_client_order_id)).await;
    assert_eq!(unknown_report.order_type, OrderType::StopMarket);

    let unexpected_reports: Vec<_> = drain_events(&mut rx)
        .into_iter()
        .filter(|event| {
            matches!(
                event,
                ExecutionEvent::Report(CommonExecutionReport::Order(_))
            )
        })
        .collect();

    assert!(
        unexpected_reports.is_empty(),
        "query_order emitted duplicate reports: {unexpected_reports:?}"
    );

    let regular_queries = state.regular_queries.lock().await;
    let algo_queries = state.algo_queries.lock().await;
    let sequence = state.sequence.lock().await;

    assert_eq!(regular_queries.len(), 2);
    assert_eq!(
        regular_queries[0].get("ordId").map(String::as_str),
        Some("regular-venue-id")
    );
    assert!(!regular_queries[0].contains_key("clOrdId"));
    assert_eq!(
        regular_queries[1].get("clOrdId").map(String::as_str),
        Some("OQUERYUNKNOWN1")
    );
    assert!(!regular_queries[1].contains_key("ordId"));
    assert_eq!(algo_queries.len(), 2);
    assert_eq!(
        algo_queries[0].get("algoClOrdId").map(String::as_str),
        Some("OQUERYALGO1")
    );
    assert!(!algo_queries[0].contains_key("algoId"));
    assert_eq!(
        algo_queries[1].get("algoClOrdId").map(String::as_str),
        Some("OQUERYUNKNOWN1")
    );
    assert!(!algo_queries[1].contains_key("algoId"));
    assert_eq!(
        sequence.as_slice(),
        [
            "regular:regular-venue-id",
            "algo:OQUERYALGO1",
            "regular:OQUERYUNKNOWN1",
            "algo:OQUERYUNKNOWN1",
        ]
    );
}

#[rstest]
#[tokio::test]
async fn test_query_order_market_conditional_with_child_id_queries_child_and_parent() {
    let (client, mut rx, cache, state) = create_query_order_test_client().await;

    // Market-style conditional orders can receive a regular child venue ID
    // without transitioning their cached triggered flag.
    let client_order_id = ClientOrderId::from("OQUERYMARKETCHILD1");
    let child_venue_order_id = VenueOrderId::from("market-child-venue-id");
    let order =
        build_test_market_conditional_order_with_child(client_order_id, child_venue_order_id);
    cache
        .borrow_mut()
        .add_order(order, None, Some(*OKX_CLIENT_ID), false)
        .unwrap();

    client
        .query_order(query_order_command(
            client_order_id,
            Some(child_venue_order_id),
        ))
        .unwrap();
    let report = recv_query_order_report(&mut rx, Some(client_order_id)).await;

    assert_eq!(report.order_type, OrderType::Market);
    assert_eq!(report.order_status, OrderStatus::Filled);
    assert_eq!(report.filled_qty, Quantity::from("1"));
    assert_eq!(report.venue_order_id, child_venue_order_id);

    let regular_queries = state.regular_queries.lock().await;
    let algo_queries = state.algo_queries.lock().await;
    let sequence = state.sequence.lock().await;
    assert_eq!(regular_queries.len(), 1);
    assert_eq!(
        regular_queries[0].get("ordId").map(String::as_str),
        Some("market-child-venue-id")
    );
    assert!(!regular_queries[0].contains_key("clOrdId"));
    assert_eq!(algo_queries.len(), 1);
    assert_eq!(
        algo_queries[0].get("algoClOrdId").map(String::as_str),
        Some("OQUERYMARKETCHILD1")
    );
    assert!(!algo_queries[0].contains_key("algoId"));
    assert_eq!(
        sequence.as_slice(),
        ["algo:OQUERYMARKETCHILD1", "regular:market-child-venue-id",]
    );
}

#[rstest]
#[tokio::test]
async fn test_query_order_triggered_conditional_recovers_missed_child_fill() {
    let (client, mut rx, cache, state) = create_query_order_test_client().await;

    let client_order_id = ClientOrderId::from("OQUERYTRIGGERED1");
    let child_venue_order_id = VenueOrderId::from("triggered-child-venue-id");
    let order = build_test_triggered_conditional_order(client_order_id, child_venue_order_id);
    cache
        .borrow_mut()
        .add_order(order, None, Some(*OKX_CLIENT_ID), false)
        .unwrap();

    client
        .query_order(query_order_command(
            client_order_id,
            Some(child_venue_order_id),
        ))
        .unwrap();
    let report = recv_query_order_report(&mut rx, Some(client_order_id)).await;

    // The algo parent is only Triggered, while the regular child is Filled.
    assert_eq!(report.order_type, OrderType::Limit);
    assert_eq!(report.order_status, OrderStatus::Filled);
    assert_eq!(report.filled_qty, Quantity::from("1"));
    assert_eq!(report.venue_order_id, child_venue_order_id);

    let regular_queries = state.regular_queries.lock().await;
    let algo_queries = state.algo_queries.lock().await;
    let sequence = state.sequence.lock().await;
    assert_eq!(regular_queries.len(), 1);
    assert_eq!(
        regular_queries[0].get("ordId").map(String::as_str),
        Some("triggered-child-venue-id")
    );
    assert!(!regular_queries[0].contains_key("clOrdId"));
    assert_eq!(algo_queries.len(), 1);
    assert_eq!(
        algo_queries[0].get("algoClOrdId").map(String::as_str),
        Some("OQUERYTRIGGERED1")
    );
    assert!(!algo_queries[0].contains_key("algoId"));
    assert_eq!(
        sequence.as_slice(),
        ["algo:OQUERYTRIGGERED1", "regular:triggered-child-venue-id",]
    );
}

#[rstest]
#[tokio::test]
async fn test_query_order_recovers_fill_when_child_event_was_completely_missed() {
    let (client, mut rx, cache, state) = create_query_order_test_client().await;

    let client_order_id = ClientOrderId::from("OQUERYMISSEDCHILD1");
    let parent_venue_order_id = VenueOrderId::from("parent-missed-algo-id");
    let child_venue_order_id = VenueOrderId::from("missed-child-venue-id");
    let order =
        build_test_conditional_order_with_single_venue_id(client_order_id, parent_venue_order_id);
    cache
        .borrow_mut()
        .add_order(order, None, Some(*OKX_CLIENT_ID), false)
        .unwrap();

    client
        .query_order(query_order_command(
            client_order_id,
            Some(parent_venue_order_id),
        ))
        .unwrap();
    let report = recv_query_order_report(&mut rx, Some(client_order_id)).await;

    assert_eq!(report.order_type, OrderType::Limit);
    assert_eq!(report.order_status, OrderStatus::Filled);
    assert_eq!(report.filled_qty, Quantity::from("1"));
    assert_eq!(report.venue_order_id, child_venue_order_id);

    let regular_queries = state.regular_queries.lock().await;
    let algo_queries = state.algo_queries.lock().await;
    let sequence = state.sequence.lock().await;
    assert_eq!(regular_queries.len(), 1);
    assert_eq!(
        regular_queries[0].get("ordId").map(String::as_str),
        Some("missed-child-venue-id")
    );
    assert!(!regular_queries[0].contains_key("clOrdId"));
    assert_eq!(algo_queries.len(), 1);
    assert_eq!(
        algo_queries[0].get("algoClOrdId").map(String::as_str),
        Some("OQUERYMISSEDCHILD1")
    );
    assert!(!algo_queries[0].contains_key("algoId"));
    assert_eq!(
        sequence.as_slice(),
        ["algo:OQUERYMISSEDCHILD1", "regular:missed-child-venue-id",]
    );
}

#[rstest]
#[tokio::test]
async fn test_query_order_recovers_fill_when_acceptance_and_child_events_were_missed() {
    let (client, mut rx, cache, state) = create_query_order_test_client().await;

    let client_order_id = ClientOrderId::from("OQUERYMISSEDACCEPT1");
    let child_venue_order_id = VenueOrderId::from("missed-accept-child-venue-id");
    let order = build_test_submitted_conditional_order(client_order_id);
    cache
        .borrow_mut()
        .add_order(order, None, Some(*OKX_CLIENT_ID), false)
        .unwrap();

    client
        .query_order(query_order_command(client_order_id, None))
        .unwrap();
    let report = recv_query_order_report(&mut rx, Some(client_order_id)).await;

    assert_eq!(report.order_type, OrderType::Limit);
    assert_eq!(report.order_status, OrderStatus::Filled);
    assert_eq!(report.filled_qty, Quantity::from("1"));
    assert_eq!(report.venue_order_id, child_venue_order_id);

    let regular_queries = state.regular_queries.lock().await;
    let algo_queries = state.algo_queries.lock().await;
    let sequence = state.sequence.lock().await;
    assert_eq!(regular_queries.len(), 1);
    assert_eq!(
        regular_queries[0].get("ordId").map(String::as_str),
        Some("missed-accept-child-venue-id")
    );
    assert!(!regular_queries[0].contains_key("clOrdId"));
    assert_eq!(algo_queries.len(), 1);
    assert_eq!(
        algo_queries[0].get("algoClOrdId").map(String::as_str),
        Some("OQUERYMISSEDACCEPT1")
    );
    assert!(!algo_queries[0].contains_key("algoId"));
    assert_eq!(
        sequence.as_slice(),
        [
            "algo:OQUERYMISSEDACCEPT1",
            "regular:missed-accept-child-venue-id",
        ]
    );
}

#[rstest]
#[tokio::test]
async fn test_query_order_recovers_fill_when_only_cached_id_is_child() {
    let (client, mut rx, cache, state) = create_query_order_test_client().await;

    let client_order_id = ClientOrderId::from("OQUERYSINGLECHILD1");
    let child_venue_order_id = VenueOrderId::from("single-child-venue-id");
    let order =
        build_test_conditional_order_with_single_venue_id(client_order_id, child_venue_order_id);
    cache
        .borrow_mut()
        .add_order(order, None, Some(*OKX_CLIENT_ID), false)
        .unwrap();

    client
        .query_order(query_order_command(
            client_order_id,
            Some(child_venue_order_id),
        ))
        .unwrap();
    let report = recv_query_order_report(&mut rx, Some(client_order_id)).await;

    assert_eq!(report.order_type, OrderType::Limit);
    assert_eq!(report.order_status, OrderStatus::Filled);
    assert_eq!(report.filled_qty, Quantity::from("1"));
    assert_eq!(report.venue_order_id, child_venue_order_id);

    let regular_queries = state.regular_queries.lock().await;
    let algo_queries = state.algo_queries.lock().await;
    let sequence = state.sequence.lock().await;
    assert_eq!(regular_queries.len(), 1);
    assert_eq!(
        regular_queries[0].get("ordId").map(String::as_str),
        Some("single-child-venue-id")
    );
    assert!(!regular_queries[0].contains_key("clOrdId"));
    assert_eq!(algo_queries.len(), 1);
    assert_eq!(
        algo_queries[0].get("algoClOrdId").map(String::as_str),
        Some("OQUERYSINGLECHILD1")
    );
    assert!(!algo_queries[0].contains_key("algoId"));
    assert_eq!(
        sequence.as_slice(),
        ["algo:OQUERYSINGLECHILD1", "regular:single-child-venue-id",]
    );
}

#[rstest]
#[case(None)]
#[case(Some("stale-external-venue-id"))]
#[tokio::test]
async fn test_query_order_adopted_external_regular_uses_cached_venue_order_id(
    #[case] command_venue_order_id: Option<&str>,
) {
    let (client, mut rx, cache, state) = create_query_order_test_client().await;

    // Adopted external regular orders synthesize their local client ID from
    // ordId when OKX reports no clOrdId.
    let venue_order_id = VenueOrderId::from("external-venue-id");
    let client_order_id = ClientOrderId::from(venue_order_id.as_str());
    let order = build_test_regular_order_with_venue_id(client_order_id, venue_order_id);
    cache
        .borrow_mut()
        .add_order(order, None, Some(*OKX_CLIENT_ID), false)
        .unwrap();

    client
        .query_order(query_order_command(
            client_order_id,
            command_venue_order_id.map(VenueOrderId::from),
        ))
        .unwrap();
    let report = recv_query_order_report(&mut rx, None).await;

    assert_eq!(report.order_type, OrderType::Limit);
    assert_eq!(report.order_status, OrderStatus::Accepted);
    assert_eq!(report.venue_order_id, venue_order_id);

    let regular_queries = state.regular_queries.lock().await;
    let algo_queries = state.algo_queries.lock().await;
    let sequence = state.sequence.lock().await;
    assert_eq!(regular_queries.len(), 1);
    assert_eq!(
        regular_queries[0].get("ordId").map(String::as_str),
        Some("external-venue-id")
    );
    assert!(!regular_queries[0].contains_key("clOrdId"));
    assert!(algo_queries.is_empty());
    assert_eq!(sequence.as_slice(), ["regular:external-venue-id"]);
}

#[rstest]
#[case::instrument(Some("BTC-USDT-SWAP.OKX"))]
#[case::instrument_type(None)]
#[tokio::test]
async fn test_generate_order_status_reports_honors_open_only(
    #[case] instrument_id: Option<&str>,
    #[values(true, false)] open_only: bool,
    #[values(false, true)] worker: bool,
) {
    let state = Arc::new(ReportRouteState {
        include_regular_orders: true,
        ..Default::default()
    });

    let addr = start_exec_report_test_server(Arc::clone(&state)).await;

    let (mut client, _rx, _cache) =
        create_test_execution_client_configured(&format!("http://{addr}"), |config| {
            config.instrument_types = vec![OKXInstrumentType::Swap];
        });

    client.on_instrument(swap_instrument("BTC-USDT-SWAP"));

    let cmd = GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        open_only,
        instrument_id.map(InstrumentId::from),
        None,
        None,
        None,
        None,
        None,
    );

    let mut reports = if worker {
        let task = client.generate_order_status_reports_task(&cmd).unwrap();

        nautilus_common::live::get_runtime()
            .spawn(task.collection)
            .await
            .unwrap();
        (task.finish)().unwrap()
    } else {
        client.generate_order_status_reports(&cmd).await.unwrap()
    };

    reports.sort_by_key(|report| report.venue_order_id);
    let pending_queries = state.regular_order_pending_queries.lock().await;
    let history_queries = state.regular_order_history_queries.lock().await;
    let mut expected_query = HashMap::from([("instType".to_string(), "SWAP".to_string())]);
    if instrument_id.is_some() {
        expected_query.insert("instId".to_string(), "BTC-USDT-SWAP".to_string());
    }

    let expected_reports = if open_only { 1 } else { 2 };
    assert_eq!(reports.len(), expected_reports);
    assert_eq!(pending_queries.as_slice(), [expected_query.clone()]);
    assert_eq!(history_queries.len(), usize::from(!open_only));

    if !open_only {
        assert_eq!(history_queries.as_slice(), [expected_query]);
    }

    assert_eq!(state.spread_order_pending_queries.lock().await.len(), 0);
    assert_eq!(state.spread_order_history_queries.lock().await.len(), 0);

    let pending = &reports[0];
    let mut expected_pending = OrderStatusReport::new(
        AccountId::from("OKX-001"),
        InstrumentId::from("BTC-USDT-SWAP.OKX"),
        Some(ClientOrderId::from("client-order-1")),
        VenueOrderId::from("1234567890123456789"),
        Some(OrderSide::Buy),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Accepted,
        Quantity::from("0.10"),
        Quantity::from("0"),
        UnixNanos::from(1_746_947_317_000_000_000),
        UnixNanos::from(1_746_947_317_000_000_000),
        pending.ts_init,
        Some(pending.report_id),
    )
    .with_price(Price::from("103500"));
    expected_pending.avg_px = Some(dec!(0));
    expected_pending.venue_position_id = Some(PositionId::from("BTC-USDT-SWAP.OKX-LONG"));
    assert_eq!(pending, &expected_pending);

    if !open_only {
        let historical = &reports[1];

        let mut expected_historical = OrderStatusReport::new(
            AccountId::from("OKX-001"),
            InstrumentId::from("BTC-USDT-SWAP.OKX"),
            None,
            VenueOrderId::from("2497956918703120384"),
            Some(OrderSide::Buy),
            OrderType::Market,
            TimeInForce::Gtc,
            OrderStatus::Filled,
            Quantity::from("0.03"),
            Quantity::from("0.03"),
            UnixNanos::from(1_746_947_317_401_000_000),
            UnixNanos::from(1_746_947_317_402_000_000),
            historical.ts_init,
            Some(historical.report_id),
        );

        expected_historical.avg_px = Some(dec!(103698.9));
        expected_historical.venue_position_id = Some(PositionId::from("BTC-USDT-SWAP.OKX-LONG"));
        assert_eq!(historical, &expected_historical);
    }
}

#[rstest]
#[case::filled("filled", None)]
#[case::canceled("canceled", None)]
#[case::live("live", Some(OrderStatus::Triggered))]
#[case::partially_filled("partially_filled", Some(OrderStatus::PartiallyFilled))]
#[tokio::test]
async fn test_generate_open_order_reports_recovers_triggered_child(
    #[case] child_state: &str,
    #[case] expected_status: Option<OrderStatus>,
    #[values(Some("ETH-USDT.OKX"), None)] instrument_id: Option<&str>,
    #[values(false, true)] child_in_pending: bool,
) {
    let mut response = load_test_data("ws_orders_algo_child_filled_empty_cl_ord_id.json");
    response["code"] = json!("0");
    response["msg"] = json!("");
    response["data"][0]["state"] = json!(child_state);
    response["data"][0]["sz"] = json!("0.007");
    response["data"][0]["px"] = json!("1901.25");
    response["data"][0]["reduceOnly"] = json!("true");
    response["data"][0]["accFillSz"] = json!(match child_state {
        "filled" => "0.007",
        "partially_filled" => "0.002",
        _ => "0",
    });
    response["data"][0]["avgPx"] = json!(if child_state == "partially_filled" {
        "1900.75"
    } else {
        "0"
    });

    let regular_pending_response = child_in_pending.then(|| {
        let mut pending = response.clone();
        pending["data"][0]["state"] = json!("live");
        pending["data"][0]["accFillSz"] = json!("0");
        pending["data"][0]["avgPx"] = json!("0");
        pending
    });

    let state = Arc::new(ReportRouteState {
        regular_child_response: Some(response),
        regular_pending_response,
        ..Default::default()
    });

    let addr = start_exec_report_test_server(Arc::clone(&state)).await;

    let (mut client, _rx, _cache) =
        create_test_execution_client_configured(&format!("http://{addr}"), |config| {
            config.instrument_types = vec![OKXInstrumentType::Margin];
            config.margin_mode = Some(OKXMarginMode::Cross);
            config.use_spot_margin = true;
        });

    client.on_instrument(make_margin_spot_report_instrument());

    let cmd = GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        true,
        instrument_id.map(InstrumentId::from),
        None,
        None,
        None,
        None,
        None,
    );

    let reports = client.generate_order_status_reports(&cmd).await.unwrap();
    let detail_queries = state.regular_order_detail_queries.lock().await;
    assert_eq!(
        detail_queries.as_slice(),
        [HashMap::from([
            ("instId".to_string(), "ETH-USDT".to_string()),
            (
                "ordId".to_string(),
                MARGIN_SPOT_CHILD_VENUE_ORDER_ID.to_string()
            ),
        ])],
    );
    assert_eq!(state.regular_order_history_queries.lock().await.len(), 0);
    assert_eq!(state.spread_order_history_queries.lock().await.len(), 0);
    assert_eq!(
        state.regular_order_pending_queries.lock().await.len(),
        if instrument_id.is_some() { 1 } else { 2 },
    );
    assert_eq!(reports.len(), usize::from(expected_status.is_some()));

    if let Some(order_status) = expected_status {
        let report = &reports[0];
        let triggered = order_status == OrderStatus::Triggered;

        let mut expected = OrderStatusReport::new(
            AccountId::from("OKX-001"),
            InstrumentId::from("ETH-USDT.OKX"),
            Some(ClientOrderId::from(MARGIN_SPOT_PARENT_CLIENT_ORDER_ID)),
            VenueOrderId::from(MARGIN_SPOT_CHILD_VENUE_ORDER_ID),
            Some(OrderSide::Buy),
            if triggered {
                OrderType::StopLimit
            } else {
                OrderType::Limit
            },
            TimeInForce::Gtc,
            order_status,
            Quantity::from("0.007"),
            Quantity::from(if triggered { "0" } else { "0.002" }),
            UnixNanos::from(if triggered {
                1_622_559_930_237_000_000
            } else {
                1_786_550_400_000_000_000
            }),
            UnixNanos::from(1_786_550_400_100_000_000),
            report.ts_init,
            Some(report.report_id),
        )
        .with_price(Price::from("1901.25"));

        expected.reduce_only = true;
        if triggered {
            expected.trigger_price = Some(Price::from("1887.00"));
            expected.trigger_type = Some(TriggerType::MarkPrice);
        } else {
            expected.avg_px = Some(dec!(1900.75));
        }

        assert_eq!(report, &expected);
    }
}

#[rstest]
#[case::not_found(json!({"code": "0", "msg": "", "data": []}))]
#[case::error(json!({"code": "50000", "msg": "Order detail unavailable", "data": []}))]
#[case::unknown_state({
    let mut response = load_test_data("ws_orders_algo_child_filled_empty_cl_ord_id.json");
    response["code"] = json!("0");
    response["msg"] = json!("");
    response["data"][0]["state"] = json!("future_state");
    response
})]
#[tokio::test]
async fn test_generate_open_order_reports_omits_unresolved_triggered_child(
    #[case] response: serde_json::Value,
    #[values(Some("ETH-USDT.OKX"), None)] instrument_id: Option<&str>,
    #[values(false, true)] child_in_pending: bool,
) {
    let regular_pending_response = child_in_pending.then(|| {
        let mut pending = load_test_data("ws_orders_algo_child_filled_empty_cl_ord_id.json");
        pending["code"] = json!("0");
        pending["msg"] = json!("");
        pending["data"][0]["state"] = json!("live");
        pending["data"][0]["accFillSz"] = json!("0");
        pending["data"][0]["avgPx"] = json!("0");
        pending
    });

    let state = Arc::new(ReportRouteState {
        regular_child_response: Some(response),
        regular_pending_response,
        ..Default::default()
    });

    let addr = start_exec_report_test_server(Arc::clone(&state)).await;

    let (mut client, _rx, _cache) =
        create_test_execution_client_configured(&format!("http://{addr}"), |config| {
            config.instrument_types = vec![OKXInstrumentType::Margin];
            config.margin_mode = Some(OKXMarginMode::Cross);
            config.use_spot_margin = true;
            config.max_retries = 0;
        });

    client.on_instrument(make_margin_spot_report_instrument());

    let cmd = GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        true,
        instrument_id.map(InstrumentId::from),
        None,
        None,
        None,
        None,
        None,
    );

    let reports = client.generate_order_status_reports(&cmd).await.unwrap();
    let detail_queries = state.regular_order_detail_queries.lock().await;
    assert_eq!(reports.len(), usize::from(child_in_pending));

    if child_in_pending {
        let report = &reports[0];
        let mut expected = OrderStatusReport::new(
            AccountId::from("OKX-001"),
            InstrumentId::from("ETH-USDT.OKX"),
            Some(ClientOrderId::from(MARGIN_SPOT_PARENT_CLIENT_ORDER_ID)),
            VenueOrderId::from(MARGIN_SPOT_CHILD_VENUE_ORDER_ID),
            Some(OrderSide::Buy),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Accepted,
            Quantity::from("0.003"),
            Quantity::from("0"),
            UnixNanos::from(1_786_550_400_000_000_000),
            UnixNanos::from(1_786_550_400_100_000_000),
            report.ts_init,
            Some(report.report_id),
        )
        .with_price(Price::from("1886.00"));

        expected.avg_px = Some(dec!(0));

        assert_eq!(report, &expected);
    }

    assert_eq!(
        detail_queries.as_slice(),
        [HashMap::from([
            ("instId".to_string(), "ETH-USDT".to_string()),
            (
                "ordId".to_string(),
                MARGIN_SPOT_CHILD_VENUE_ORDER_ID.to_string()
            ),
        ])],
    );
    assert_eq!(state.regular_order_history_queries.lock().await.len(), 0);
    assert_eq!(state.spread_order_history_queries.lock().await.len(), 0);
}

#[rstest]
#[case::unscoped(None)]
#[case::instrument(Some("ETH-USD-SWAP_ETH-USD-231229.OKX"))]
#[tokio::test]
async fn test_generate_order_status_reports_includes_spreads_when_enabled(
    #[case] instrument_id: Option<&str>,
    #[values(true, false)] open_only: bool,
) {
    let state = Arc::new(ReportRouteState::default());
    let addr = start_exec_report_test_server(Arc::clone(&state)).await;
    let base_url = format!("http://{addr}");

    let (mut client, _rx, _cache) = create_test_execution_client_configured(&base_url, |config| {
        config.instrument_types = vec![OKXInstrumentType::Swap];
        config.load_spreads = true;
    });

    client.on_instrument(make_report_spread_instrument());

    let cmd = GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        open_only,
        instrument_id.map(InstrumentId::from),
        None,
        None,
        None,
        None,
        None,
    );

    let mut reports = client.generate_order_status_reports(&cmd).await.unwrap();
    reports.sort_by_key(|report| report.venue_order_id);
    let regular_pending_queries = state.regular_order_pending_queries.lock().await;
    let regular_history_queries = state.regular_order_history_queries.lock().await;
    let spread_pending_queries = state.spread_order_pending_queries.lock().await;
    let spread_history_queries = state.spread_order_history_queries.lock().await;

    assert_eq!(reports.len(), if open_only { 1 } else { 2 });
    assert_eq!(
        regular_pending_queries.len(),
        usize::from(instrument_id.is_none())
    );
    assert_eq!(
        regular_history_queries.len(),
        usize::from(instrument_id.is_none() && !open_only)
    );
    assert_eq!(spread_pending_queries.len(), 1);
    assert_eq!(spread_history_queries.len(), usize::from(!open_only));

    let expected_query = if instrument_id.is_some() {
        HashMap::from([(
            "sprdId".to_string(),
            "ETH-USD-SWAP_ETH-USD-231229".to_string(),
        )])
    } else {
        HashMap::new()
    };

    assert_eq!(
        spread_pending_queries.as_slice(),
        std::slice::from_ref(&expected_query)
    );

    if !open_only {
        assert_eq!(spread_history_queries.as_slice(), [expected_query]);
    }

    for (index, report) in reports.iter().enumerate() {
        let (client_order_id, venue_order_id, status) = if index == 0 {
            ("O-spread-entry", "12345", OrderStatus::PartiallyFilled)
        } else {
            ("O-spread-closed", "12346", OrderStatus::Canceled)
        };

        let mut expected = OrderStatusReport::new(
            AccountId::from("OKX-001"),
            InstrumentId::from("ETH-USD-SWAP_ETH-USD-231229.OKX"),
            Some(ClientOrderId::from(client_order_id)),
            VenueOrderId::from(venue_order_id),
            Some(OrderSide::Buy),
            OrderType::Limit,
            TimeInForce::Gtc,
            status,
            Quantity::from("10"),
            Quantity::from("5"),
            UnixNanos::from(1_700_000_000_000_000_000),
            UnixNanos::from(1_700_000_001_000_000_000),
            report.ts_init,
            Some(report.report_id),
        )
        .with_price(Price::from("1.25"));
        expected.avg_px = Some(dec!(1.20));
        assert_eq!(report, &expected);
    }
}

#[rstest]
#[tokio::test]
async fn test_generate_fill_reports_includes_spreads_when_enabled(
    #[values(false, true)] worker: bool,
) {
    let state = Arc::new(ReportRouteState::default());
    let addr = start_exec_report_test_server(Arc::clone(&state)).await;
    let base_url = format!("http://{addr}");

    let (mut client, _rx, _cache) = create_test_execution_client_configured(&base_url, |config| {
        config.instrument_types = vec![OKXInstrumentType::Swap];
        config.load_spreads = true;
    });

    client.on_instrument(make_report_spread_instrument());

    let cmd = GenerateFillReports::new(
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

    let reports = if worker {
        let task = client.generate_fill_reports_task(&cmd).unwrap();

        nautilus_common::live::get_runtime()
            .spawn(task.collection)
            .await
            .unwrap();
        (task.finish)().unwrap()
    } else {
        client.generate_fill_reports(cmd).await.unwrap()
    };

    let regular_fill_queries = state.regular_fill_queries.lock().await;
    let spread_trade_queries = state.spread_trade_queries.lock().await;

    assert_eq!(reports.len(), 1);
    assert_eq!(
        reports[0].instrument_id,
        InstrumentId::from("ETH-USD-SWAP_ETH-USD-231229.OKX")
    );
    assert_eq!(
        reports[0].client_order_id,
        Some(ClientOrderId::from("O-spread-entry"))
    );
    assert_eq!(reports[0].trade_id, TradeId::new("9001"));
    assert_eq!(regular_fill_queries.len(), 1);
    assert_eq!(spread_trade_queries.len(), 1);
    assert!(!spread_trade_queries[0].contains_key("sprdId"));
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_reports_filled_spread_and_ignores_rejected_trades() {
    let now = jiff::Timestamp::now().as_millisecond();
    let mut spread_fills = load_test_data("http_get_spread_trades.json");
    let filled = &mut spread_fills["data"][0];
    filled["ts"] = json!(now.to_string());
    filled["ordId"] = json!("12347");
    filled["clOrdId"] = json!("O-spread-filled");
    filled["side"] = json!("sell");
    let mut rejected = filled.clone();
    rejected["state"] = json!("rejected");
    rejected["tradeId"] = json!("9002");
    rejected["ordId"] = json!("12348");
    rejected["clOrdId"] = json!("O-spread-rejected");
    rejected["sprdId"] = json!("ETH-USD-SWAP_ETH-USD-240329");
    rejected["legs"] = json!([]);
    spread_fills["data"]
        .as_array_mut()
        .unwrap()
        .insert(0, rejected);

    let mut spread_orders = load_test_data("http_get_spread_orders.json");
    let closed = &mut spread_orders["data"][0];
    closed["ordId"] = json!("12347");
    closed["clOrdId"] = json!("O-spread-filled");
    closed["ordType"] = json!("ioc");
    closed["px"] = json!("0");
    closed["sz"] = json!("5");
    closed["side"] = json!("sell");
    closed["state"] = json!("filled");
    closed["uTime"] = json!(now.to_string());

    let state = Arc::new(ReportRouteState {
        spread_order_history_response: Some(spread_orders),
        spread_trade_response: Some(spread_fills),
        ..Default::default()
    });

    let addr = start_exec_report_test_server(state).await;

    let (mut client, _rx, _cache) =
        create_test_execution_client_configured(&format!("http://{addr}"), |config| {
            config.instrument_types = vec![OKXInstrumentType::Swap];
            config.load_spreads = true;
        });

    let instrument = make_report_spread_instrument();
    let instrument_id = instrument.id();
    client.on_instrument(instrument);

    let mass = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();

    assert!(mass.reports_complete());
    let venue_order_id = VenueOrderId::from("12347");
    let client_order_id = ClientOrderId::from("O-spread-filled");
    let order = &mass.order_reports()[&venue_order_id];
    assert_eq!(order.client_order_id, Some(client_order_id));
    assert_eq!(order.instrument_id, instrument_id);
    assert_eq!(order.order_type, OrderType::Limit);
    assert_eq!(order.order_side, Some(OrderSide::Sell));
    assert_eq!(order.time_in_force, TimeInForce::Ioc);
    assert_eq!(order.order_status, OrderStatus::Filled);
    assert_eq!(order.price, Some(Price::from("0.00")));
    assert_eq!(order.filled_qty, Quantity::from("5"));

    let fills = mass.fill_reports();
    assert_eq!(fills.len(), 1);

    let [fill] = fills[&venue_order_id].as_slice() else {
        panic!("expected exactly one spread fill");
    };

    assert_eq!(fill.client_order_id, Some(client_order_id));
    assert_eq!(fill.instrument_id, instrument_id);
    assert_eq!(fill.trade_id, TradeId::new("9001"));
    assert_eq!(fill.order_side, OrderSide::Sell);
    assert_eq!(fill.last_px, Price::from("1.20"));
    assert_eq!(fill.last_qty, Quantity::from("5"));
    assert_eq!(
        fill.commission,
        Money::from_decimal_exact(dec!(0.00000304), Currency::ETH()).unwrap()
    );
}

fn make_report_spread_instrument() -> InstrumentAny {
    let response: OKXResponse<OKXSpread> =
        serde_json::from_value(load_test_data("http_get_spreads.json")).unwrap();
    let raw = response
        .data
        .iter()
        .find(|spread| spread.sprd_id == Ustr::from("ETH-USD-SWAP_ETH-USD-231229"))
        .expect("expected ETH-USD-SWAP_ETH-USD-231229 fixture");

    parse_spread_instrument(raw, None, None, UnixNanos::default()).unwrap()
}

fn build_test_limit_order(instrument_id: InstrumentId, client_order_id: ClientOrderId) -> OrderAny {
    OrderTestBuilder::new(OrderType::Limit)
        .trader_id(TraderId::from("TESTER-001"))
        .strategy_id(StrategyId::from("STRATEGY-001"))
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .price(Price::from("2000.00"))
        .quantity(Quantity::from("1"))
        .time_in_force(TimeInForce::Gtc)
        .build()
}

fn build_test_stop_order(client_order_id: ClientOrderId) -> OrderAny {
    OrderTestBuilder::new(OrderType::StopMarket)
        .trader_id(TraderId::from("TESTER-001"))
        .strategy_id(StrategyId::from("STRATEGY-001"))
        .instrument_id(InstrumentId::from("ETH-USDT-SWAP.OKX"))
        .client_order_id(client_order_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from("1"))
        .trigger_price(Price::from("1000.00"))
        .trigger_type(TriggerType::MarkPrice)
        .time_in_force(TimeInForce::Gtc)
        .build()
}

fn build_test_conditional_order_with_single_venue_id(
    client_order_id: ClientOrderId,
    venue_order_id: VenueOrderId,
) -> OrderAny {
    let account_id = AccountId::from("OKX-001");
    let mut order = build_test_submitted_conditional_order(client_order_id);
    let accepted = TestOrderEventStubs::accepted(&order, account_id, venue_order_id);

    order.apply(accepted).unwrap();

    assert_eq!(order.is_triggered(), Some(false));
    assert_eq!(order.venue_order_ids(), vec![&venue_order_id]);
    assert_eq!(order.venue_order_id(), Some(venue_order_id));
    order
}

fn build_test_submitted_conditional_order(client_order_id: ClientOrderId) -> OrderAny {
    let trader_id = TraderId::from("TESTER-001");
    let strategy_id = StrategyId::from("STRATEGY-001");
    let instrument_id = InstrumentId::from("ETH-USDT-SWAP.OKX");
    let account_id = AccountId::from("OKX-001");
    let mut order = OrderTestBuilder::new(OrderType::StopLimit)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .side(OrderSide::Sell)
        .price(Price::from("850.00"))
        .quantity(Quantity::from("1"))
        .trigger_price(Price::from("1000.00"))
        .trigger_type(TriggerType::MarkPrice)
        .time_in_force(TimeInForce::Gtc)
        .build();
    let submitted = TestOrderEventStubs::submitted(&order, account_id);

    order.apply(submitted).unwrap();

    assert_eq!(order.is_triggered(), Some(false));
    assert_eq!(order.status(), OrderStatus::Submitted);
    assert_eq!(order.venue_order_id(), None);
    order
}

fn build_test_triggered_conditional_order(
    client_order_id: ClientOrderId,
    child_venue_order_id: VenueOrderId,
) -> OrderAny {
    let trader_id = TraderId::from("TESTER-001");
    let strategy_id = StrategyId::from("STRATEGY-001");
    let instrument_id = InstrumentId::from("ETH-USDT-SWAP.OKX");
    let account_id = AccountId::from("OKX-001");
    let mut order = OrderTestBuilder::new(OrderType::StopLimit)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .side(OrderSide::Sell)
        .price(Price::from("900.00"))
        .quantity(Quantity::from("1"))
        .trigger_price(Price::from("1000.00"))
        .trigger_type(TriggerType::MarkPrice)
        .time_in_force(TimeInForce::Gtc)
        .build();
    let submitted = TestOrderEventStubs::submitted(&order, account_id);
    let accepted =
        TestOrderEventStubs::accepted(&order, account_id, VenueOrderId::from("parent-algo-id"));
    let triggered = OrderTriggeredSpec::builder()
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .venue_order_id(child_venue_order_id)
        .account_id(account_id)
        .build();
    let updated = OrderUpdatedSpec::builder()
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .venue_order_id(child_venue_order_id)
        .account_id(account_id)
        .quantity(Quantity::from("1"))
        .build();

    order.apply(submitted).unwrap();
    order.apply(accepted).unwrap();
    order.apply(OrderEventAny::Triggered(triggered)).unwrap();
    order.apply(OrderEventAny::Updated(updated)).unwrap();

    assert_eq!(order.is_triggered(), Some(true));
    assert_eq!(order.venue_order_id(), Some(child_venue_order_id));
    order
}

fn build_test_market_conditional_order_with_child(
    client_order_id: ClientOrderId,
    child_venue_order_id: VenueOrderId,
) -> OrderAny {
    let trader_id = TraderId::from("TESTER-001");
    let strategy_id = StrategyId::from("STRATEGY-001");
    let instrument_id = InstrumentId::from("ETH-USDT-SWAP.OKX");
    let account_id = AccountId::from("OKX-001");
    let mut order = build_test_stop_order(client_order_id);
    let submitted = TestOrderEventStubs::submitted(&order, account_id);
    let accepted = TestOrderEventStubs::accepted(
        &order,
        account_id,
        VenueOrderId::from("parent-market-algo-id"),
    );
    let updated = OrderUpdatedSpec::builder()
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .venue_order_id(child_venue_order_id)
        .account_id(account_id)
        .quantity(Quantity::from("1"))
        .build();

    order.apply(submitted).unwrap();
    order.apply(accepted).unwrap();
    order.apply(OrderEventAny::Updated(updated)).unwrap();

    assert_eq!(order.is_triggered(), Some(false));
    assert_eq!(order.venue_order_ids().len(), 2);
    assert_eq!(order.venue_order_id(), Some(child_venue_order_id));
    order
}

fn build_test_regular_order_with_venue_id(
    client_order_id: ClientOrderId,
    venue_order_id: VenueOrderId,
) -> OrderAny {
    let instrument_id = InstrumentId::from("ETH-USDT-SWAP.OKX");
    let account_id = AccountId::from("OKX-001");
    let mut order = build_test_limit_order(instrument_id, client_order_id);
    let submitted = TestOrderEventStubs::submitted(&order, account_id);
    let accepted = TestOrderEventStubs::accepted(&order, account_id, venue_order_id);

    order.apply(submitted).unwrap();
    order.apply(accepted).unwrap();

    assert_eq!(order.venue_order_id(), Some(venue_order_id));
    order
}

fn query_order_command(
    client_order_id: ClientOrderId,
    venue_order_id: Option<VenueOrderId>,
) -> QueryOrder {
    QueryOrder::new(
        TraderId::from("TESTER-001"),
        Some(*OKX_CLIENT_ID),
        StrategyId::from("STRATEGY-001"),
        InstrumentId::from("ETH-USDT-SWAP.OKX"),
        client_order_id,
        venue_order_id,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    )
}

fn collect_order_denied_events(events: Vec<ExecutionEvent>) -> HashMap<ClientOrderId, String> {
    let mut by_cid = HashMap::new();

    for event in events {
        if let ExecutionEvent::Order(OrderEventAny::Denied(denied)) = event {
            by_cid.insert(denied.client_order_id, denied.reason.to_string());
        }
    }

    by_cid
}

#[rstest]
#[case::gtd(
    OrderType::Limit,
    TimeInForce::Gtd,
    false,
    None,
    "ETH-USDT-SWAP.OKX",
    "Unsupported time in force: Gtd"
)]
#[case::market_fok(
    OrderType::Market,
    TimeInForce::Fok,
    false,
    None,
    "ETH-USDT-SWAP.OKX",
    "Market orders with FOK time-in-force are not supported by OKX. Use Limit order with FOK instead."
)]
#[case::rpi_market(
    OrderType::Market,
    TimeInForce::Gtc,
    true,
    None,
    "ETH-USDT-SWAP.OKX",
    "OKX RPI orders require a limit order"
)]
#[case::event_no(
    OrderType::Limit,
    TimeInForce::Gtc,
    false,
    Some("no"),
    "BTC-ABOVE-DAILY-260224-1600-65000.OKX",
    "OKX EVENTS execution is disabled"
)]
#[case::cached_event_yes(
    OrderType::Limit,
    TimeInForce::Gtc,
    false,
    Some("yes"),
    "EVENT.OKX",
    "OKX EVENTS execution is disabled"
)]
#[tokio::test]
async fn test_submit_order_denies_invalid_request_before_submitted(
    #[case] order_type: OrderType,
    #[case] time_in_force: TimeInForce,
    #[case] rpi: bool,
    #[case] outcome: Option<&str>,
    #[case] instrument_id: &str,
    #[case] reason: &str,
) {
    let addr = start_exec_test_server().await;
    let base_url = format!("http://{addr}");
    let (mut client, mut rx, cache) = create_test_execution_client(&base_url);
    client.start().unwrap();
    let _ = drain_events(&mut rx);
    let instrument_id = InstrumentId::from(instrument_id);
    if instrument_id.symbol.as_str() == "EVENT" {
        let mut instrument = binary_option();
        instrument.id = instrument_id;
        instrument.raw_symbol = instrument_id.symbol;
        client.on_instrument(InstrumentAny::BinaryOption(instrument));
    }

    let client_order_id = ClientOrderId::from("OLOCALINVALID001");

    let order = OrderTestBuilder::new(order_type)
        .trader_id(TraderId::from("TESTER-001"))
        .strategy_id(StrategyId::from("STRATEGY-001"))
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .price(Price::from(if outcome.is_some() {
            "0.42"
        } else {
            "2000.00"
        }))
        .quantity(Quantity::from("1"))
        .time_in_force(time_in_force)
        .expire_time(UnixNanos::from(1_900_000_000_000_000_000))
        .build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, Some(*OKX_CLIENT_ID), false)
        .unwrap();
    let mut cmd = SubmitOrder::from_order(
        &order,
        TraderId::from("TESTER-001"),
        Some(*OKX_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );
    let mut params = indexmap::IndexMap::from([
        ("rpi".to_string(), json!(rpi)),
        ("td_mode".to_string(), json!("isolated")),
    ]);

    if let Some(outcome) = outcome {
        params.insert("outcome".to_string(), json!(outcome));
    }

    cmd.params = Some(Params::new(params));

    let command_id = cmd.command_id;
    client.submit_order(cmd).unwrap();

    let events = drain_events(&mut rx);

    let [ExecutionEvent::Order(OrderEventAny::Denied(denied))] = events.as_slice() else {
        panic!("Expected only OrderDenied, was {events:?}");
    };

    assert_eq!(denied.trader_id, TraderId::from("TESTER-001"));
    assert_eq!(denied.strategy_id, StrategyId::from("STRATEGY-001"));
    assert_eq!(denied.instrument_id, instrument_id);
    assert_eq!(denied.client_order_id, client_order_id);
    assert_eq!(denied.reason, format!("VALIDATION_FAILED: {reason}"));
    assert_eq!(denied.causation_id, Some(command_id));
}

#[rstest]
#[case::rpi(None, None)]
#[case::event_yes(Some("yes"), None)]
#[case::event_no(Some("no"), None)]
#[case::event_destination(Some("no"), Some("ETH-USDT-SWAP.OKX"))]
#[tokio::test]
async fn test_submit_order_list_denies_invalid_request_before_submitted(
    #[case] outcome: Option<&str>,
    #[case] member_instrument_id: Option<&str>,
) {
    let addr = start_exec_test_server().await;
    let base_url = format!("http://{addr}");
    let (mut client, mut rx, cache) = create_test_execution_client(&base_url);
    client.start().unwrap();

    let event = outcome.is_some();
    let (instrument_id, price, order_types, reasons) = if event {
        (
            "BTC-ABOVE-DAILY-260224-1600-65000.OKX",
            "0.42",
            [OrderType::Limit; 2],
            ["VALIDATION_FAILED: OKX EVENTS execution is disabled"; 2],
        )
    } else {
        (
            "ETH-USDT-SWAP.OKX",
            "2000.00",
            [OrderType::Limit, OrderType::Market],
            [
                "ORDER_LIST_DENIED: OLINVALID",
                "VALIDATION_FAILED: OKX RPI orders require a limit order",
            ],
        )
    };

    let member_instrument_id = InstrumentId::from(member_instrument_id.unwrap_or(instrument_id));
    let instrument_id = InstrumentId::from(instrument_id);

    let trader_id = TraderId::from("TESTER-001");
    let strategy_id = StrategyId::from("STRATEGY-001");

    let ids = [
        ClientOrderId::from("OLISTVALID001"),
        ClientOrderId::from("OLISTINVALID002"),
    ];

    let orders: Vec<_> = ids
        .iter()
        .zip(order_types)
        .map(|(id, order_type)| {
            OrderTestBuilder::new(order_type)
                .trader_id(trader_id)
                .strategy_id(strategy_id)
                .instrument_id(member_instrument_id)
                .client_order_id(*id)
                .side(OrderSide::Buy)
                .price(Price::from(price))
                .quantity(Quantity::from("2"))
                .time_in_force(TimeInForce::Gtc)
                .build()
        })
        .collect();

    for order in &orders {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, Some(*OKX_CLIENT_ID), false)
            .unwrap();
    }

    let order_list = OrderList::new(
        OrderListId::from("OLINVALID"),
        instrument_id,
        strategy_id,
        ids.to_vec(),
        UnixNanos::default(),
    );

    let mut params = indexmap::IndexMap::from([
        ("rpi".to_string(), json!(!event)),
        ("td_mode".to_string(), json!("isolated")),
    ]);

    if let Some(outcome) = outcome {
        params.insert("outcome".to_string(), json!(outcome));
    }

    let cmd = SubmitOrderList::new(
        trader_id,
        Some(*OKX_CLIENT_ID),
        strategy_id,
        order_list,
        orders.iter().map(OrderInitialized::from).collect(),
        None,
        None,
        Some(Params::new(params)),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    let command_id = cmd.command_id;
    client.submit_order_list(cmd).unwrap();

    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 2);

    for ((emitted, client_order_id), reason) in events.iter().zip(ids).zip(reasons) {
        let ExecutionEvent::Order(OrderEventAny::Denied(denied)) = emitted else {
            panic!("Expected only OrderDenied, was {events:?}");
        };

        assert_eq!(denied.trader_id, trader_id);
        assert_eq!(denied.strategy_id, strategy_id);
        assert_eq!(denied.instrument_id, member_instrument_id);
        assert_eq!(denied.client_order_id, client_order_id);
        assert_eq!(denied.reason, reason);
        assert_eq!(denied.causation_id, Some(command_id));
    }
}

#[rstest]
#[case::zero(Some(false), "0.0", "PRICE_NOT_POSITIVE: field=PRICE, price=0.0")]
#[case::negative(Some(false), "-0.2", "PRICE_NOT_POSITIVE: field=PRICE, price=-0.2")]
#[case::option_zero(Some(true), "0.0", "PRICE_NOT_POSITIVE: field=PRICE, price=0.0")]
#[case::option_negative(Some(true), "-0.2", "PRICE_NOT_POSITIVE: field=PRICE, price=-0.2")]
#[case::uncached_zero(None, "0.0", "PRICE_NOT_POSITIVE: field=PRICE, price=0.0")]
#[case::precision(
    Some(false),
    "1.23",
    "VALIDATION_FAILED: `price` requires rounding to instrument price precision 1, was 1.23"
)]
#[case::increment(
    Some(false),
    "1.1",
    "VALIDATION_FAILED: `price` is not aligned to price increment 0.2, was 1.1"
)]
#[tokio::test]
async fn test_submit_order_denies_invalid_limit_price_before_submitted(
    #[case] option: Option<bool>,
    #[case] price: &str,
    #[case] reason: &str,
    #[values(false, true)] batch: bool,
) {
    let (mut client, mut rx, cache) = create_test_execution_client("http://127.0.0.1:1");
    client.start().unwrap();

    let instrument_id = if option == Some(true) {
        let mut instrument =
            crypto_option_btc_deribit(4, 0, Price::from("0.0001"), Quantity::from("1"));
        instrument.id = InstrumentId::from("BTC-USD-241217-92000-C.OKX");
        instrument.raw_symbol = instrument.id.symbol;
        let instrument_id = instrument.id;
        client.on_instrument(InstrumentAny::CryptoOption(instrument));
        instrument_id
    } else {
        let mut instrument = crypto_perpetual_ethusdt();
        instrument.id = InstrumentId::from("ETH-USDT-SWAP.OKX");
        instrument.raw_symbol = instrument.id.symbol;
        instrument.price_precision = 1;
        instrument.price_increment = Price::from("0.2");
        let instrument_id = instrument.id;
        if option.is_some() {
            client.on_instrument(InstrumentAny::CryptoPerpetual(instrument));
        }

        instrument_id
    };

    let trader_id = TraderId::from("TESTER-001");
    let strategy_id = StrategyId::from("STRATEGY-001");

    let ids = [
        ClientOrderId::from("OPRICEINVALID"),
        ClientOrderId::from("OPRICEVALID"),
    ];

    let orders: Vec<_> = ids[..if batch { 2 } else { 1 }]
        .iter()
        .enumerate()
        .map(|(index, id)| {
            OrderTestBuilder::new(OrderType::Limit)
                .trader_id(trader_id)
                .strategy_id(strategy_id)
                .instrument_id(instrument_id)
                .client_order_id(*id)
                .side(OrderSide::Buy)
                .price(Price::from(if index == 0 { price } else { "2.0" }))
                .quantity(Quantity::from("1"))
                .build()
        })
        .collect();

    for order in &orders {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, Some(*OKX_CLIENT_ID), false)
            .unwrap();
    }

    let command_id = UUID4::new();

    if batch {
        let order_list = OrderList::new(
            OrderListId::from("OLPRICE"),
            instrument_id,
            strategy_id,
            ids.to_vec(),
            UnixNanos::default(),
        );

        let params = Params::new([("px_usd".to_string(), json!(100.5))].into());
        client
            .submit_order_list(SubmitOrderList::new(
                trader_id,
                Some(*OKX_CLIENT_ID),
                strategy_id,
                order_list,
                orders.iter().map(OrderInitialized::from).collect(),
                None,
                None,
                Some(params),
                command_id,
                UnixNanos::default(),
                None,
                None,
            ))
            .unwrap();
    } else {
        let mut command = SubmitOrder::from_order(
            &orders[0],
            trader_id,
            Some(*OKX_CLIENT_ID),
            None,
            command_id,
            UnixNanos::default(),
        );
        command.params = Some(Params::new([("px_usd".to_string(), Value::Null)].into()));
        client.submit_order(command).unwrap();
    }

    let events = drain_events(&mut rx);
    assert_eq!(events.len(), orders.len());

    for (index, event) in events.iter().enumerate() {
        let ExecutionEvent::Order(OrderEventAny::Denied(denied)) = event else {
            panic!("Expected only OrderDenied, was {events:?}");
        };

        assert_eq!(denied.trader_id, trader_id);
        assert_eq!(denied.strategy_id, strategy_id);
        assert_eq!(denied.instrument_id, instrument_id);
        assert_eq!(denied.client_order_id, ids[index]);
        assert_eq!(
            denied.reason,
            if index == 0 {
                reason
            } else {
                "ORDER_LIST_DENIED: OLPRICE"
            }
        );
        assert_eq!(denied.causation_id, Some(command_id));
    }
}

#[rstest]
#[case::swap("http_get_instruments_swap.json", None, "0.1")]
#[case::option("http_get_instruments_option.json", None, "0.0001")]
#[case::usd("http_get_instruments_option.json", Some(("px_usd", json!(100.5))), "0")]
#[case::iv("http_get_instruments_option.json", Some(("px_vol", json!("0.55"))), "0")]
#[tokio::test]
async fn test_submit_order_preserves_valid_limit_price_on_wire(
    #[case] fixture: &str,
    #[case] pricing: Option<(&str, Value)>,
    #[case] price: &str,
) {
    let (tx, mut requests) = tokio::sync::mpsc::unbounded_channel();

    let state = Arc::new(WsTeardownState {
        order_requests: Some(tx),
        ..Default::default()
    });

    let mut instruments = load_test_data(fixture);
    let definition = &mut instruments["data"][0];
    definition["instIdCode"] = json!(10458);
    let raw: OKXInstrument = serde_json::from_value(definition.clone()).unwrap();
    let instrument = parse_instrument_any(&raw, None, None, UnixNanos::default())
        .unwrap()
        .unwrap();
    instruments["data"] = json!([definition.clone()]);
    let instrument_id = instrument.id();

    let router = create_exec_test_router()
        .route(
            "/api/v5/public/instruments",
            get(move || {
                let response = instruments.clone();
                async move { Json(response) }
            }),
        )
        .route(
            "/api/v5/account/positions",
            get(|| async { Json(json!({"code":"0", "msg":"", "data":[]})) }),
        )
        .route(
            "/api/v5/trade/orders-pending",
            get(|| async { Json(json!({"code":"0", "msg":"", "data":[]})) }),
        )
        .route(
            "/api/v5/trade/orders-algo-pending",
            get(|| async { Json(json!({"code":"0", "msg":"", "data":[]})) }),
        )
        .route(
            "/ws/v5/private",
            get(handle_exec_ws_upgrade).with_state(Arc::clone(&state)),
        )
        .route(
            "/ws/v5/business",
            get(handle_exec_ws_upgrade).with_state(state),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let (data_tx, _data_rx) = tokio::sync::mpsc::unbounded_channel();
    replace_data_event_sender(data_tx);

    let (mut client, mut rx, cache) =
        create_test_execution_client_configured(&format!("http://{addr}"), |config| {
            config.instrument_types = vec![raw.inst_type];
            if raw.inst_type == OKXInstrumentType::Option {
                config.instrument_families = Some(vec!["BTC-USD".to_string()]);
            }

            config.base_url_ws_private = Some(format!("ws://{addr}/ws/v5/private"));
            config.base_url_ws_business = Some(format!("ws://{addr}/ws/v5/business"));
            config.max_retries = 0;
        });

    client.start().unwrap();
    finish_bootstrap_connect(client.connect(), &mut rx, &cache)
        .await
        .unwrap();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(TraderId::from("TESTER-001"))
        .strategy_id(StrategyId::from("STRATEGY-001"))
        .instrument_id(instrument_id)
        .client_order_id(ClientOrderId::from("OPRICEWIRE"))
        .side(OrderSide::Buy)
        .price(Price::from(price))
        .quantity(Quantity::from("1"))
        .post_only(true)
        .build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, Some(*OKX_CLIENT_ID), false)
        .unwrap();
    let mut command = SubmitOrder::from_order(
        &order,
        order.trader_id(),
        Some(*OKX_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );

    if let Some((key, value)) = &pricing {
        command.params = Some(Params::new([(key.to_string(), value.clone())].into()));
    }

    client.submit_order(command).unwrap();
    let request = tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await
        .unwrap()
        .unwrap();
    let event = recv_order_event_matching(&mut rx, |_| true).await;
    client.disconnect().await.unwrap();
    server.abort();

    let OrderEventAny::Submitted(submitted) = event else {
        panic!("Expected OrderSubmitted, was {event:?}");
    };

    assert_eq!(submitted.trader_id, order.trader_id());
    assert_eq!(submitted.strategy_id, order.strategy_id());
    assert_eq!(submitted.instrument_id, instrument_id);
    assert_eq!(submitted.client_order_id, order.client_order_id());
    assert_eq!(submitted.account_id, AccountId::from("OKX-001"));
    assert_eq!(request["op"], "order");
    let args = &request["args"][0];
    assert_eq!(args["clOrdId"], "OPRICEWIRE");
    assert_eq!(args["instIdCode"], 10458);
    assert_eq!(args["ordType"], "post_only");
    assert_eq!(args["sz"], "1");

    match pricing {
        Some(("px_usd", _)) => {
            assert_eq!(args["pxUsd"], "100.5");
            assert_eq!(args.get("px"), None);
        }
        Some(("px_vol", _)) => {
            assert_eq!(args["pxVol"], "0.55");
            assert_eq!(args.get("px"), None);
        }
        None => assert_eq!(args["px"], price),
        _ => panic!("unexpected pricing mode"),
    }
}

#[rstest]
#[case::gtc(TimeInForce::Gtc, false)]
#[case::ioc(TimeInForce::Ioc, false)]
#[case::fok(TimeInForce::Fok, false)]
#[case::rpi(TimeInForce::Gtc, true)]
#[tokio::test]
async fn test_submit_order_preserves_supported_params(
    #[case] time_in_force: TimeInForce,
    #[case] rpi: bool,
) {
    let addr = start_exec_test_server().await;
    let base_url = format!("http://{addr}");
    let (mut client, mut rx, cache) = create_test_execution_client(&base_url);
    client.start().unwrap();
    let instrument_id = InstrumentId::from("ETH-USDT-SWAP.OKX");
    let client_order_id = ClientOrderId::from("OVALIDTIF001");
    let order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(TraderId::from("TESTER-001"))
        .strategy_id(StrategyId::from("STRATEGY-001"))
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .price(Price::from("2000.00"))
        .quantity(Quantity::from("1"))
        .time_in_force(time_in_force)
        .build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, Some(*OKX_CLIENT_ID), false)
        .unwrap();
    let mut cmd = SubmitOrder::from_order(
        &order,
        TraderId::from("TESTER-001"),
        Some(*OKX_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );

    cmd.params = Some(Params::new(
        [
            ("rpi".to_string(), json!(rpi)),
            ("td_mode".to_string(), json!("isolated")),
        ]
        .into(),
    ));
    client.submit_order(cmd).unwrap();

    let event = recv_order_event_matching(&mut rx, |_| true).await;

    let OrderEventAny::Submitted(submitted) = event else {
        panic!("Expected OrderSubmitted, was {event:?}");
    };

    assert_eq!(submitted.trader_id, TraderId::from("TESTER-001"));
    assert_eq!(submitted.strategy_id, StrategyId::from("STRATEGY-001"));
    assert_eq!(submitted.instrument_id, instrument_id);
    assert_eq!(submitted.client_order_id, client_order_id);
    assert_eq!(submitted.account_id, AccountId::from("OKX-001"));
}

#[rstest]
#[tokio::test]
async fn test_submit_spread_order_denies_reduce_only() {
    let addr = start_exec_test_server().await;
    let base_url = format!("http://{addr}");
    let (mut client, mut rx, cache) = create_test_execution_client(&base_url);
    client.start().unwrap();
    let _ = drain_events(&mut rx);
    let instrument_id = InstrumentId::from("BCH-USDT_BCH-USDT-SWAP.OKX");
    let client_order_id = ClientOrderId::from("OREDUCESPREAD1");
    let order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(TraderId::from("TESTER-001"))
        .strategy_id(StrategyId::from("STRATEGY-001"))
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .side(OrderSide::Sell)
        .price(Price::from("2000.00"))
        .quantity(Quantity::from("1"))
        .time_in_force(TimeInForce::Gtc)
        .reduce_only(true)
        .build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, Some(*OKX_CLIENT_ID), false)
        .unwrap();
    let cmd = SubmitOrder::from_order(
        &order,
        TraderId::from("TESTER-001"),
        Some(*OKX_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );

    client.submit_order(cmd).unwrap();

    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 1, "events: {events:?}");

    let ExecutionEvent::Order(OrderEventAny::Denied(denied)) = &events[0] else {
        panic!("Expected OrderDenied, was {:?}", events[0]);
    };

    assert_eq!(denied.client_order_id, client_order_id);
    assert_eq!(denied.reason, "UNSUPPORTED_REDUCE_ONLY");
}

#[rstest]
#[case::cash(None)]
#[case::cross(Some(OKXMarginMode::Cross))]
#[case::isolated(Some(OKXMarginMode::Isolated))]
#[tokio::test]
async fn test_submit_spot_order_denies_reduce_only(
    #[case] margin_mode: Option<OKXMarginMode>,
    #[values(OrderType::Market, OrderType::Limit)] order_type: OrderType,
) {
    let addr = start_exec_test_server().await;
    let base_url = format!("http://{addr}");

    let (mut client, mut rx, cache) =
        create_test_execution_client_configured(&base_url, |config| {
            config.margin_mode = margin_mode;
            config.use_spot_margin = margin_mode.is_some();
        });

    client.start().unwrap();
    let _ = drain_events(&mut rx);
    let instrument_id = InstrumentId::from("BTC-USDT.OKX");
    let client_order_id = ClientOrderId::from("OREDUCECASH1");
    let order = OrderTestBuilder::new(order_type)
        .trader_id(TraderId::from("TESTER-001"))
        .strategy_id(StrategyId::from("STRATEGY-001"))
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .side(OrderSide::Sell)
        .price(Price::from("2000.00"))
        .quantity(Quantity::from("1"))
        .time_in_force(TimeInForce::Gtc)
        .reduce_only(true)
        .build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, Some(*OKX_CLIENT_ID), false)
        .unwrap();
    let cmd = SubmitOrder::from_order(
        &order,
        TraderId::from("TESTER-001"),
        Some(*OKX_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );

    client.submit_order(cmd).unwrap();

    let events = drain_events(&mut rx);
    assert_eq!(events.len(), 1, "events: {events:?}");

    let ExecutionEvent::Order(OrderEventAny::Denied(denied)) = &events[0] else {
        panic!("Expected OrderDenied, was {:?}", events[0]);
    };

    assert_eq!(denied.client_order_id, client_order_id);
    assert_eq!(denied.reason, "UNSUPPORTED_REDUCE_ONLY");
}

#[rstest]
#[tokio::test]
async fn test_submit_order_denies_when_clord_id_exceeds_32_chars() {
    let addr = start_exec_test_server().await;
    let base_url = format!("http://{addr}");
    let (mut client, mut rx, cache) = create_test_execution_client(&base_url);

    client.start().unwrap();
    // Clear any startup events emitted by the background bootstrap task.
    let _ = drain_events(&mut rx);

    let instrument_id = InstrumentId::from("ETH-USDT-SWAP.OKX");
    // 35-char compact ID matching the shape from the original bug report.
    let invalid_cid = ClientOrderId::from("O20260522145501532392555aceLTCUSDT5");
    let order = build_test_limit_order(instrument_id, invalid_cid);

    cache
        .borrow_mut()
        .add_order(order.clone(), None, Some(*OKX_CLIENT_ID), false)
        .unwrap();

    let cmd = SubmitOrder::from_order(
        &order,
        TraderId::from("TESTER-001"),
        Some(*OKX_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );

    client
        .submit_order(cmd)
        .expect("submit_order should not error");

    let denied = collect_order_denied_events(drain_events(&mut rx));
    assert_eq!(denied.len(), 1, "denied: {denied:?}");
    let reason = denied.get(&invalid_cid).expect("missing denied event");
    assert!(
        reason.contains("INVALID_CLIENT_ORDER_ID"),
        "reason was: {reason}"
    );
    assert!(reason.contains("at most 32"), "reason was: {reason}");
    assert!(reason.contains("was 35"), "reason was: {reason}");
    assert!(
        reason.contains("use_uuid_client_order_ids"),
        "reason was: {reason}"
    );
}

#[rstest]
#[tokio::test]
async fn test_submit_order_list_denies_every_leg_when_any_clord_id_invalid() {
    let addr = start_exec_test_server().await;
    let base_url = format!("http://{addr}");
    let (mut client, mut rx, cache) = create_test_execution_client(&base_url);

    client.start().unwrap();
    let _ = drain_events(&mut rx);

    let trader_id = TraderId::from("TESTER-001");
    let strategy_id = StrategyId::from("STRATEGY-001");
    let instrument_id = InstrumentId::from("ETH-USDT-SWAP.OKX");

    let cid_valid_a = ClientOrderId::from("O20260522145501ABCDEF1");
    let cid_invalid = ClientOrderId::from("O20260522145501532392555aceLTCUSDT5"); // 35 chars
    let cid_valid_b = ClientOrderId::from("O20260522145501ABCDEF3");

    let order_a = build_test_limit_order(instrument_id, cid_valid_a);
    let order_invalid = build_test_limit_order(instrument_id, cid_invalid);
    let order_b = build_test_limit_order(instrument_id, cid_valid_b);
    for order in [&order_a, &order_invalid, &order_b] {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, Some(*OKX_CLIENT_ID), false)
            .unwrap();
    }

    let order_list = OrderList::new(
        OrderListId::new("OL-001"),
        instrument_id,
        strategy_id,
        vec![cid_valid_a, cid_invalid, cid_valid_b],
        UnixNanos::default(),
    );

    let order_inits = vec![
        OrderInitialized::from(&order_a),
        OrderInitialized::from(&order_invalid),
        OrderInitialized::from(&order_b),
    ];

    let cmd = SubmitOrderList::new(
        trader_id,
        Some(*OKX_CLIENT_ID),
        strategy_id,
        order_list,
        order_inits,
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    client
        .submit_order_list(cmd)
        .expect("submit_order_list should not error");

    let mut denied = collect_order_denied_events(drain_events(&mut rx));
    assert_eq!(denied.len(), 3, "denied: {denied:?}");

    let reason_invalid = denied.remove(&cid_invalid).expect("missing invalid leg");
    assert!(
        reason_invalid.contains("INVALID_CLIENT_ORDER_ID")
            && reason_invalid.contains("at most 32")
            && reason_invalid.contains("was 35"),
        "invalid-leg reason was: {reason_invalid}"
    );

    // Sibling legs are denied as part of the list; the offending leg carries the specific reason.
    let reason_a = denied.remove(&cid_valid_a).expect("missing valid leg A");
    assert!(
        reason_a.contains("ORDER_LIST_DENIED") && reason_a.contains("OL-001"),
        "sibling A reason was: {reason_a}"
    );

    let reason_b = denied.remove(&cid_valid_b).expect("missing valid leg B");
    assert!(
        reason_b.contains("ORDER_LIST_DENIED") && reason_b.contains("OL-001"),
        "sibling B reason was: {reason_b}"
    );
}

#[rstest]
#[case::swap("ETH-USDT-SWAP.OKX")]
#[case::event("BTC-ABOVE-DAILY-260224-1600-65000.OKX")]
#[tokio::test]
async fn test_submit_order_list_errors_before_events_when_order_is_missing(
    #[case] instrument_id: &str,
) {
    let addr = start_exec_test_server().await;
    let base_url = format!("http://{addr}");
    let (mut client, mut rx, cache) = create_test_execution_client(&base_url);

    client.start().unwrap();
    let _ = drain_events(&mut rx);

    let trader_id = TraderId::from("TESTER-001");
    let strategy_id = StrategyId::from("STRATEGY-001");
    let instrument_id = InstrumentId::from(instrument_id);
    let cached_id = ClientOrderId::from("OCACHED1");
    let missing_id = ClientOrderId::from("OMISSING1");
    let cached_order = build_test_limit_order(instrument_id, cached_id);
    let missing_order = build_test_limit_order(instrument_id, missing_id);

    cache
        .borrow_mut()
        .add_order(cached_order.clone(), None, Some(*OKX_CLIENT_ID), false)
        .unwrap();

    let order_list = OrderList::new(
        OrderListId::new("OL-MISSING"),
        instrument_id,
        strategy_id,
        vec![cached_id, missing_id],
        UnixNanos::default(),
    );

    let cmd = SubmitOrderList::new(
        trader_id,
        Some(*OKX_CLIENT_ID),
        strategy_id,
        order_list,
        vec![
            OrderInitialized::from(&cached_order),
            OrderInitialized::from(&missing_order),
        ],
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    let error = client
        .submit_order_list(cmd)
        .expect_err("missing order should fail the list submission");

    assert!(error.to_string().contains(missing_id.as_str()));
    assert!(drain_events(&mut rx).is_empty());
}

#[rstest]
#[tokio::test]
async fn test_submit_order_list_denies_spread_instrument() {
    let addr = start_exec_test_server().await;
    let base_url = format!("http://{addr}");
    let (mut client, mut rx, cache) = create_test_execution_client(&base_url);

    client.start().unwrap();
    let _ = drain_events(&mut rx);

    let trader_id = TraderId::from("TESTER-001");
    let strategy_id = StrategyId::from("STRATEGY-001");
    // Spread symbols deny the whole list regardless of clOrdId validity, so use valid IDs.
    let instrument_id = InstrumentId::from("BCH-USDT_BCH-USDT-SWAP.OKX");

    let cid_a = ClientOrderId::from("O20260522145501ABCDEF1");
    let cid_b = ClientOrderId::from("O20260522145501ABCDEF3");

    let order_a = build_test_limit_order(instrument_id, cid_a);
    let order_b = build_test_limit_order(instrument_id, cid_b);
    for order in [&order_a, &order_b] {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, Some(*OKX_CLIENT_ID), false)
            .unwrap();
    }

    let order_list = OrderList::new(
        OrderListId::new("OL-002"),
        instrument_id,
        strategy_id,
        vec![cid_a, cid_b],
        UnixNanos::default(),
    );

    let order_inits = vec![
        OrderInitialized::from(&order_a),
        OrderInitialized::from(&order_b),
    ];

    let cmd = SubmitOrderList::new(
        trader_id,
        Some(*OKX_CLIENT_ID),
        strategy_id,
        order_list,
        order_inits,
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    client
        .submit_order_list(cmd)
        .expect("submit_order_list should not error");

    let denied = collect_order_denied_events(drain_events(&mut rx));
    assert_eq!(denied.len(), 2, "denied: {denied:?}");

    for cid in [&cid_a, &cid_b] {
        let reason = denied.get(cid).expect("missing denied leg");
        assert!(
            reason.contains("UNSUPPORTED_ORDER_LIST"),
            "reason was: {reason}"
        );
    }
}

fn generate_order_status_report_cmd(
    instrument_id: Option<InstrumentId>,
    client_order_id: Option<ClientOrderId>,
    venue_order_id: Option<VenueOrderId>,
) -> GenerateOrderStatusReport {
    GenerateOrderStatusReport::new(
        UUID4::new(),
        UnixNanos::default(),
        instrument_id,
        client_order_id,
        venue_order_id,
        None,
        None,
        None,
    )
}

#[rstest]
#[case::uncached("BTC-ABOVE-DAILY-260224-1600-65000.OKX", false)]
#[case::data_instrument("EVENT.OKX", true)]
#[tokio::test]
async fn test_targeted_event_execution_reports_fail_before_network(
    #[case] instrument_id: &str,
    #[case] cached: bool,
) {
    async fn report_error<T: std::fmt::Debug>(task: ExecutionReportTask<T>) -> String {
        task.collection.await;
        (task.finish)().unwrap_err().to_string()
    }

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());

    let (mut client, mut rx, _) = create_test_execution_client_configured(&base_url, |config| {
        config.http_timeout_secs = 1;
        config.max_retries = 0;
    });

    let instrument_id = InstrumentId::from(instrument_id);

    if cached {
        let mut instrument = binary_option();
        instrument.id = instrument_id;
        instrument.raw_symbol = instrument_id.symbol;
        client.on_instrument(InstrumentAny::BinaryOption(instrument));
    }

    let client_order_id = ClientOrderId::from("OEVENTACTIVE1");
    let venue_order_id = VenueOrderId::from("VEVENTACTIVE1");
    let command = generate_order_status_report_cmd(
        Some(instrument_id),
        Some(client_order_id),
        Some(venue_order_id),
    );
    let orders = GenerateOrderStatusReportsBuilder::default()
        .ts_init(UnixNanos::default())
        .instrument_id(Some(instrument_id))
        .open_only(false)
        .build()
        .unwrap();
    let fills = GenerateFillReportsBuilder::default()
        .ts_init(UnixNanos::default())
        .instrument_id(Some(instrument_id))
        .venue_order_id(Some(venue_order_id))
        .build()
        .unwrap();
    let positions = GeneratePositionStatusReportsBuilder::default()
        .ts_init(UnixNanos::default())
        .instrument_id(Some(instrument_id))
        .build()
        .unwrap();

    let query = QueryOrder::new(
        TraderId::from("TESTER-001"),
        Some(*OKX_CLIENT_ID),
        StrategyId::from("STRATEGY-001"),
        instrument_id,
        client_order_id,
        Some(venue_order_id),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    let errors = [
        client.query_order(query).unwrap_err().to_string(),
        report_error(client.generate_order_status_report_task(&command).unwrap()).await,
        report_error(client.generate_order_status_reports_task(&orders).unwrap()).await,
        report_error(client.generate_fill_reports_task(&fills).unwrap()).await,
        report_error(
            client
                .generate_position_status_reports_task(&positions)
                .unwrap(),
        )
        .await,
    ];

    let expected = format!("OKX EVENTS execution is disabled: {instrument_id}");

    for error in errors {
        assert_eq!(error, expected);
    }

    assert!(!client.supports_order_status_query(instrument_id));
    assert!(drain_events(&mut rx).is_empty());
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[rstest]
fn test_modify_denies_event_order_and_preserves_cached_state() {
    let (mut client, mut rx, cache) = create_test_execution_client("http://127.0.0.1:1");
    client.start().unwrap();
    let instrument_id = InstrumentId::from("EVENT.OKX");
    let mut instrument = binary_option();
    instrument.id = instrument_id;
    instrument.raw_symbol = instrument_id.symbol;
    client.on_instrument(InstrumentAny::BinaryOption(instrument));
    let client_order_id = ClientOrderId::from("OEVENTACTIVE1");
    let venue_order_id = VenueOrderId::from("VEVENTACTIVE1");
    let order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(TraderId::from("TESTER-001"))
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .quantity(Quantity::from("1"))
        .price(Price::from("0.42"))
        .build();
    let accepted = TestOrderEventStubs::accepted(&order, client.account_id(), venue_order_id);
    cache
        .borrow_mut()
        .add_order(order.clone(), None, Some(*OKX_CLIENT_ID), false)
        .unwrap();
    cache.borrow_mut().update_order(&accepted).unwrap();

    let command = ModifyOrder::new(
        order.trader_id(),
        Some(*OKX_CLIENT_ID),
        order.strategy_id(),
        instrument_id,
        client_order_id,
        Some(venue_order_id),
        Some(Quantity::from("2")),
        Some(Price::from("0.51")),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    let command_id = command.command_id;
    client.modify_order(command).unwrap();

    let events = drain_events(&mut rx);

    let [ExecutionEvent::Order(OrderEventAny::ModifyDenied(denied))] = events.as_slice() else {
        panic!("Expected only OrderModifyDenied, was {events:?}");
    };

    assert_eq!(denied.trader_id, order.trader_id());
    assert_eq!(denied.strategy_id, order.strategy_id());
    assert_eq!(denied.account_id, Some(client.account_id()));
    assert_eq!(denied.instrument_id, instrument_id);
    assert_eq!(denied.client_order_id, client_order_id);
    assert_eq!(denied.venue_order_id, Some(venue_order_id));
    assert_eq!(denied.causation_id, Some(command_id));
    assert_eq!(denied.reason, "OKX EVENTS execution is disabled");
    let cache = cache.borrow();
    let order = cache.order(&client_order_id).unwrap();
    assert_eq!(order.status(), OrderStatus::Accepted);
    assert_eq!(order.quantity(), Quantity::from("1"));
    assert_eq!(order.price(), Some(Price::from("0.42")));
}

#[rstest]
#[tokio::test]
async fn test_generate_order_status_report_requires_instrument_id() {
    let (client, _rx, _cache, _state) = create_query_order_test_client().await;
    let error = client
        .generate_order_status_report(&generate_order_status_report_cmd(
            None,
            Some(ClientOrderId::from("OQUERYREGULAR1")),
            None,
        ))
        .await
        .unwrap_err();

    assert!(error.to_string().contains("requires instrument_id"));
}

#[rstest]
#[tokio::test]
async fn test_generate_order_status_report_uses_targeted_lookup(
    #[values(false, true)] worker: bool,
) {
    let (client, _rx, _cache, state) = create_query_order_test_client().await;
    let client_order_id = ClientOrderId::from("OQUERYREGULAR1");
    let command = generate_order_status_report_cmd(
        Some(InstrumentId::from("ETH-USDT-SWAP.OKX")),
        Some(client_order_id),
        None,
    );

    let report = if worker {
        let task = client.generate_order_status_report_task(&command).unwrap();

        nautilus_common::live::get_runtime()
            .spawn(task.collection)
            .await
            .unwrap();
        (task.finish)().unwrap()
    } else {
        client.generate_order_status_report(&command).await.unwrap()
    }
    .unwrap();

    let regular_queries = state.regular_queries.lock().await;
    let sequence = state.sequence.lock().await;

    assert_eq!(report.client_order_id, Some(client_order_id));
    assert!(
        regular_queries
            .iter()
            .any(|query| query.get("clOrdId").map(String::as_str) == Some("OQUERYREGULAR1"))
    );
    assert!(sequence.iter().any(|entry| entry.starts_with("regular:")));
    assert!(
        !sequence
            .iter()
            .any(|entry| entry.contains("orders-history"))
    );
}

#[rstest]
#[tokio::test]
async fn test_generate_order_status_report_venue_only_queries_algo_after_regular_miss() {
    let (client, _rx, _cache, state) = create_query_order_test_client().await;
    let venue_order_id = VenueOrderId::from("algo-venue-id");
    let report = client
        .generate_order_status_report(&generate_order_status_report_cmd(
            Some(InstrumentId::from("ETH-USDT-SWAP.OKX")),
            None,
            Some(venue_order_id),
        ))
        .await
        .unwrap()
        .unwrap();
    let regular_queries = state.regular_queries.lock().await;
    let algo_queries = state.algo_queries.lock().await;
    let sequence = state.sequence.lock().await;

    assert_eq!(report.venue_order_id, venue_order_id);
    assert_eq!(
        report.client_order_id,
        Some(ClientOrderId::from("OQUERYALGO1"))
    );
    assert_eq!(report.order_status, OrderStatus::Accepted);
    assert_eq!(
        regular_queries[0].get("ordId").map(String::as_str),
        Some("algo-venue-id")
    );
    assert!(!regular_queries[0].contains_key("clOrdId"));
    assert_eq!(
        algo_queries[0].get("algoId").map(String::as_str),
        Some("algo-venue-id")
    );
    assert!(!algo_queries[0].contains_key("algoClOrdId"));
    assert_eq!(
        sequence.as_slice(),
        ["regular:algo-venue-id", "algo:algo-venue-id"]
    );
}

#[rstest]
#[case(Some(60), 60)]
#[case(None, OKX_RECONCILIATION_LOOKBACK_DEFAULT_MINS)]
#[case(Some(5 * 24 * 60), 5 * 24 * 60)]
#[case(
    Some(8 * 24 * 60),
    OKX_RECONCILIATION_LOOKBACK_MAX_MINS
)]
#[tokio::test]
async fn test_generate_mass_status_sets_report_window(
    #[case] lookback_mins: Option<u64>,
    #[case] expected_mins: u64,
) {
    let state = Arc::new(ReportRouteState::default());
    let addr = start_exec_report_test_server(Arc::clone(&state)).await;
    let base_url = format!("http://{addr}");

    let (mut client, _rx, _cache) = create_test_execution_client_configured(&base_url, |config| {
        config.instrument_types = vec![OKXInstrumentType::Swap];
    });

    client.on_instrument(swap_instrument("ETH-USDT-SWAP"));

    let mass_status = client
        .generate_mass_status(lookback_mins)
        .await
        .unwrap()
        .unwrap();
    let expected_start = mass_status
        .ts_init
        .saturating_sub(DurationNanos::from_mins(expected_mins));
    let recent_fill_queries = state.regular_fill_queries.lock().await.clone();
    let extended_fill_queries = state.regular_fill_history_queries.lock().await.clone();
    let expected_begin = (expected_start.as_u64() / 1_000_000).to_string();

    assert_eq!(mass_status.lookback_start(), Some(expected_start));
    assert!(mass_status.reports_complete());
    let expected_order_query = HashMap::from([("instType".to_string(), "SWAP".to_string())]);
    assert_eq!(
        state.regular_order_pending_queries.lock().await.as_slice(),
        std::slice::from_ref(&expected_order_query)
    );
    assert_eq!(
        state.regular_order_history_queries.lock().await.as_slice(),
        [expected_order_query]
    );

    let fill_query = if expected_mins <= OKX_RECONCILIATION_LOOKBACK_DEFAULT_MINS {
        assert_eq!(recent_fill_queries.len(), 1);
        assert!(extended_fill_queries.is_empty());
        &recent_fill_queries[0]
    } else {
        assert!(recent_fill_queries.is_empty());
        assert_eq!(extended_fill_queries.len(), 1);
        &extended_fill_queries[0]
    };

    assert_eq!(
        fill_query.get("begin").map(String::as_str),
        Some(expected_begin.as_str())
    );
    assert!(!fill_query.contains_key("end"));
}

#[rstest]
#[case::service_unavailable(StatusCode::SERVICE_UNAVAILABLE, 2)]
#[case::not_found(StatusCode::NOT_FOUND, 1)]
#[tokio::test]
async fn test_generate_mass_status_fails_when_pending_algo_orders_are_unavailable(
    #[case] failure_status: StatusCode,
    #[case] expected_attempts: usize,
) {
    let pending_attempts = Arc::new(AtomicUsize::new(0));
    let handler_attempts = Arc::clone(&pending_attempts);
    let empty = get(|| async { Json(json!({"code": "0", "msg": "", "data": []})).into_response() });

    let router = Router::new()
        .route("/api/v5/trade/orders-pending", empty.clone())
        .route("/api/v5/trade/orders-history", empty.clone())
        .route(
            "/api/v5/trade/orders-algo-pending",
            get(move || {
                let attempts = Arc::clone(&handler_attempts);
                async move {
                    attempts.fetch_add(1, Ordering::Relaxed);
                    failure_status.into_response()
                }
            }),
        )
        .route("/api/v5/trade/orders-algo-history", empty.clone())
        .route("/api/v5/trade/fills", empty.clone())
        .route("/api/v5/account/positions", empty.clone())
        .route(
            "/api/v5/account/balance",
            get(|| async { Json(load_test_data("http_get_account_balance.json")).into_response() }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    let (client, _rx, _cache) =
        create_test_execution_client_configured(&format!("http://{addr}"), |config| {
            config.instrument_types = vec![OKXInstrumentType::Swap];
            config.max_retries = 1;
            config.retry_delay_initial_ms = 1;
            config.retry_delay_max_ms = 1;
        });

    let error = client.generate_mass_status(None).await.unwrap_err();

    assert!(
        format!("{error:#}").contains("Failed to fetch pending algo order reports"),
        "was {error:#}"
    );
    assert_eq!(pending_attempts.load(Ordering::Relaxed), expected_attempts);
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_fails_when_pending_algo_pagination_is_incomplete() {
    let pending_attempts = Arc::new(AtomicUsize::new(0));
    let handler_attempts = Arc::clone(&pending_attempts);
    let pending_order = load_test_data("http_get_orders_algo_pending.json")["data"][0].clone();
    let pending_page = json!({
        "code": "0",
        "msg": "",
        "data": vec![pending_order; 100],
    });
    let empty = get(|| async { Json(json!({"code": "0", "msg": "", "data": []})).into_response() });

    let router = Router::new()
        .route("/api/v5/trade/orders-pending", empty.clone())
        .route("/api/v5/trade/orders-history", empty.clone())
        .route(
            "/api/v5/trade/orders-algo-pending",
            get(move || {
                let attempts = Arc::clone(&handler_attempts);
                let page = pending_page.clone();

                async move {
                    attempts.fetch_add(1, Ordering::Relaxed);
                    Json(page).into_response()
                }
            }),
        )
        .route("/api/v5/trade/orders-algo-history", empty.clone())
        .route("/api/v5/trade/fills", empty.clone())
        .route("/api/v5/account/positions", empty.clone())
        .route(
            "/api/v5/account/balance",
            get(|| async { Json(load_test_data("http_get_account_balance.json")).into_response() }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    let (client, _rx, _cache) =
        create_test_execution_client_configured(&format!("http://{addr}"), |config| {
            config.instrument_types = vec![OKXInstrumentType::Swap];
        });

    let error = client.generate_mass_status(None).await.unwrap_err();

    assert!(
        format!("{error:#}").contains("did not establish complete coverage"),
        "was {error:#}"
    );
    assert_eq!(pending_attempts.load(Ordering::Relaxed), 50);
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_fails_when_pending_algo_report_conversion_is_incomplete() {
    let empty = get(|| async { Json(json!({"code": "0", "msg": "", "data": []})).into_response() });

    let router = Router::new()
        .route("/api/v5/trade/orders-pending", empty.clone())
        .route("/api/v5/trade/orders-history", empty.clone())
        .route(
            "/api/v5/trade/orders-algo-pending",
            get(|Query(params): Query<HashMap<String, String>>| async move {
                if params
                    .get("ordType")
                    .is_some_and(|value| value == "trigger")
                {
                    let mut response = load_test_data("http_get_orders_algo_pending.json");
                    response["data"][0]["sz"] = json!("invalid");
                    Json(response).into_response()
                } else {
                    Json(json!({"code": "0", "msg": "", "data": []})).into_response()
                }
            }),
        )
        .route("/api/v5/trade/orders-algo-history", empty.clone())
        .route("/api/v5/trade/fills", empty.clone())
        .route("/api/v5/account/positions", empty.clone())
        .route(
            "/api/v5/account/balance",
            get(|| async { Json(load_test_data("http_get_account_balance.json")).into_response() }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    let (mut client, _rx, _cache) =
        create_test_execution_client_configured(&format!("http://{addr}"), |config| {
            config.instrument_types = vec![OKXInstrumentType::Swap];
        });

    client.on_instrument(swap_instrument("BTC-USDT-SWAP"));

    let error = client.generate_mass_status(None).await.unwrap_err();

    assert!(
        format!("{error:#}").contains("could not be completely converted"),
        "was {error:#}"
    );
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_fails_when_old_pending_algo_state_is_unknown() {
    let empty = get(|| async { Json(json!({"code": "0", "msg": "", "data": []})).into_response() });

    let router = Router::new()
        .route("/api/v5/trade/orders-pending", empty.clone())
        .route("/api/v5/trade/orders-history", empty.clone())
        .route(
            "/api/v5/trade/orders-algo-pending",
            get(|Query(params): Query<HashMap<String, String>>| async move {
                if params
                    .get("ordType")
                    .is_some_and(|value| value == "trigger")
                {
                    let mut response = load_test_data("http_get_orders_algo_pending.json");
                    response["data"][0]["state"] = json!("future_state");
                    response["data"][0]["uTime"] = json!("1");
                    Json(response).into_response()
                } else {
                    Json(json!({"code": "0", "msg": "", "data": []})).into_response()
                }
            }),
        )
        .route("/api/v5/trade/orders-algo-history", empty.clone())
        .route("/api/v5/trade/fills", empty.clone())
        .route("/api/v5/account/positions", empty.clone())
        .route(
            "/api/v5/account/balance",
            get(|| async { Json(load_test_data("http_get_account_balance.json")).into_response() }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    let (mut client, _rx, _cache) =
        create_test_execution_client_configured(&format!("http://{addr}"), |config| {
            config.instrument_types = vec![OKXInstrumentType::Swap];
        });

    client.on_instrument(swap_instrument("BTC-USDT-SWAP"));

    let error = client.generate_mass_status(None).await.unwrap_err();

    assert!(
        format!("{error:#}").contains("could not be completely converted"),
        "was {error:#}"
    );
}

#[rstest]
#[tokio::test]
async fn test_public_algo_report_request_preserves_http_error_identity() {
    let router = Router::new().route(
        "/api/v5/trade/orders-algo-pending",
        get(|| async { StatusCode::FORBIDDEN.into_response() }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    let client = OKXHttpClient::with_credentials(
        Some("api_key".to_string()),
        Some("api_secret".to_string()),
        Some("passphrase".to_string()),
        Some(format!("http://{addr}")),
        60,
        0,
        1,
        1,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let error = client
        .request_algo_order_status_reports(
            AccountId::from("OKX-001"),
            Some(OKXInstrumentType::Swap),
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap_err();

    assert!(
        error.downcast_ref::<OKXHttpError>().is_some(),
        "was {error:#}"
    );
}

#[rstest]
#[tokio::test]
async fn test_generate_order_status_reports_fails_after_pending_not_found(
    #[values(false, true)] open_only: bool,
    #[values(false, true)] task: bool,
) {
    let empty = get(|| async { Json(json!({"code": "0", "msg": "", "data": []})).into_response() });

    let router = Router::new()
        .route("/api/v5/trade/orders-pending", empty.clone())
        .route("/api/v5/trade/orders-history", empty.clone())
        .route(
            "/api/v5/trade/orders-algo-pending",
            get(|| async { StatusCode::NOT_FOUND.into_response() }),
        )
        .route(
            "/api/v5/trade/orders-algo-history",
            get(|Query(params): Query<HashMap<String, String>>| async move {
                let is_target = params
                    .get("ordType")
                    .is_some_and(|value| value == "trigger")
                    && params
                        .get("state")
                        .is_some_and(|value| value == "effective");

                if is_target {
                    Json(load_test_data("http_get_orders_algo_history.json")).into_response()
                } else {
                    Json(json!({"code": "0", "msg": "", "data": []})).into_response()
                }
            }),
        )
        .route(
            "/api/v5/account/balance",
            get(|| async { Json(load_test_data("http_get_account_balance.json")).into_response() }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    let (mut client, _rx, _cache) =
        create_test_execution_client_configured(&format!("http://{addr}"), |config| {
            config.instrument_types = vec![OKXInstrumentType::Swap];
        });

    client.on_instrument(swap_instrument("ETH-USDT-SWAP"));

    let cmd = GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        open_only,
        None,
        None,
        None,
        None,
        None,
        None,
    );

    let error = if task {
        let collection = client.generate_order_status_reports_task(&cmd).unwrap();
        collection.collection.await;
        (collection.finish)().unwrap_err()
    } else {
        client
            .generate_order_status_reports(&cmd)
            .await
            .unwrap_err()
    };

    assert!(
        format!("{error:#}").contains("Failed to fetch pending algo order reports"),
        "was {error:#}"
    );
}

#[rstest]
#[tokio::test]
async fn test_generate_order_status_reports_preserves_pending_after_history_not_found() {
    let empty = get(|| async { Json(json!({"code": "0", "msg": "", "data": []})).into_response() });

    let router = Router::new()
        .route("/api/v5/trade/orders-pending", empty.clone())
        .route("/api/v5/trade/orders-history", empty.clone())
        .route(
            "/api/v5/trade/orders-algo-pending",
            get(|Query(params): Query<HashMap<String, String>>| async move {
                if params
                    .get("ordType")
                    .is_some_and(|value| value == "trigger")
                {
                    Json(load_test_data("http_get_orders_algo_pending.json")).into_response()
                } else {
                    Json(json!({"code": "0", "msg": "", "data": []})).into_response()
                }
            }),
        )
        .route(
            "/api/v5/trade/orders-algo-history",
            get(|Query(params): Query<HashMap<String, String>>| async move {
                let is_target = params
                    .get("ordType")
                    .is_some_and(|value| value == "trigger")
                    && params
                        .get("state")
                        .is_some_and(|value| value == "effective");

                if is_target {
                    StatusCode::NOT_FOUND.into_response()
                } else {
                    Json(json!({"code": "0", "msg": "", "data": []})).into_response()
                }
            }),
        )
        .route(
            "/api/v5/account/balance",
            get(|| async { Json(load_test_data("http_get_account_balance.json")).into_response() }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    let (mut client, _rx, _cache) =
        create_test_execution_client_configured(&format!("http://{addr}"), |config| {
            config.instrument_types = vec![OKXInstrumentType::Swap];
        });

    client.on_instrument(swap_instrument("BTC-USDT-SWAP"));

    let cmd = GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        false,
        None,
        None,
        None,
        None,
        None,
        None,
    );

    let reports = client.generate_order_status_reports(&cmd).await.unwrap();

    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].venue_order_id, VenueOrderId::from("123456789"));
    assert_eq!(reports[0].order_status, OrderStatus::Accepted);
}

#[rstest]
#[case::regular(
    "/api/v5/trade/orders-pending",
    "http_get_orders_pending.json",
    "sz",
    "invalid"
)]
#[case::regular_type(
    "/api/v5/trade/orders-pending",
    "http_get_orders_pending.json",
    "ordType",
    "future_type"
)]
#[case::regular_state(
    "/api/v5/trade/orders-pending",
    "http_get_orders_pending.json",
    "state",
    "future_state"
)]
#[case::spread(
    "/api/v5/sprd/orders-pending",
    "http_get_spread_orders.json",
    "sz",
    "invalid"
)]
#[case::spread_type(
    "/api/v5/sprd/orders-pending",
    "http_get_spread_orders.json",
    "ordType",
    "future_type"
)]
#[case::spread_state(
    "/api/v5/sprd/orders-pending",
    "http_get_spread_orders.json",
    "state",
    "future_state"
)]
#[case::algo(
    "/api/v5/trade/orders-algo-pending",
    "http_get_orders_algo_pending.json",
    "sz",
    "invalid"
)]
#[case::algo_state(
    "/api/v5/trade/orders-algo-pending",
    "http_get_orders_algo_pending.json",
    "state",
    "future_state"
)]
#[tokio::test]
async fn test_active_order_conversion_fails_report_request(
    #[case] path: &'static str,
    #[case] fixture: &str,
    #[case] field: &str,
    #[case] value: &str,
    #[values(false, true)] open_only: bool,
    #[values(false, true)] task: bool,
    #[values(false, true)] scoped: bool,
) {
    let mut response = load_test_data(fixture);
    response["data"][0][field] = json!(value);
    response["data"][0]["uTime"] = json!("1");
    let (addr, _) = start_order_report_response_server(path, StatusCode::OK, response).await;

    let (mut client, _rx, _cache) =
        create_test_execution_client_configured(&format!("http://{addr}"), |config| {
            config.instrument_types = vec![OKXInstrumentType::Swap];
            config.load_spreads = true;
        });

    client.on_instrument(swap_instrument("BTC-USDT-SWAP"));
    let spread = make_report_spread_instrument();
    let instrument_id = if path.contains("sprd") {
        spread.id()
    } else {
        swap_instrument("BTC-USDT-SWAP").id()
    };

    client.on_instrument(spread);

    let cmd = GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        open_only,
        scoped.then_some(instrument_id),
        Some(UnixNanos::from(2_000_000_u64)),
        None,
        None,
        None,
        None,
    );

    let result = if task {
        let collection = client.generate_order_status_reports_task(&cmd).unwrap();
        collection.collection.await;
        (collection.finish)()
    } else {
        client.generate_order_status_reports(&cmd).await
    };

    assert!(
        result.is_err(),
        "malformed active {field} must fail: {result:?}"
    );
    let error = format!("{:#}", result.unwrap_err());

    let expected = if path.contains("algo") {
        "Failed to fetch pending algo order reports"
    } else {
        match field {
            "sz" => "decimal",
            "ordType" => "Unsupported OKX order type",
            "state" => "Unsupported OKX order status",
            _ => unreachable!(),
        }
    };

    assert!(error.contains(expected), "was {error}");
}

#[rstest]
#[case::regular("/api/v5/trade/orders-pending")]
#[case::algo("/api/v5/trade/orders-algo-pending")]
#[case::spread("/api/v5/sprd/orders-pending")]
#[tokio::test]
async fn test_active_source_failure_fails_report_request(
    #[case] path: &'static str,
    #[values(false, true)] open_only: bool,
    #[values(false, true)] task: bool,
) {
    let (addr, _) =
        start_order_report_response_server(path, StatusCode::NOT_FOUND, json!({})).await;

    let (client, _rx, _cache) =
        create_test_execution_client_configured(&format!("http://{addr}"), |config| {
            config.instrument_types = vec![OKXInstrumentType::Swap];
            config.load_spreads = true;
            config.max_retries = 0;
        });

    let cmd = GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        open_only,
        None,
        None,
        None,
        None,
        None,
        None,
    );

    let error = if task {
        let collection = client.generate_order_status_reports_task(&cmd).unwrap();
        collection.collection.await;
        (collection.finish)().unwrap_err()
    } else {
        client
            .generate_order_status_reports(&cmd)
            .await
            .unwrap_err()
    };

    assert!(format!("{error:#}").contains("404"), "was {error:#}");
}

#[rstest]
#[case::source_failure(true)]
#[case::conversion_failure(false)]
#[tokio::test]
async fn test_failed_active_coverage_preserves_missing_cached_order(
    #[case] source_failure: bool,
    #[values(false, true)] open_only: bool,
) {
    let mut response = load_test_data("http_get_orders_pending.json");
    response["data"][0]["sz"] = json!("invalid");

    let path = if source_failure {
        "/api/v5/trade/orders-algo-pending"
    } else {
        "/api/v5/trade/orders-pending"
    };

    let status = if source_failure {
        StatusCode::NOT_FOUND
    } else {
        StatusCode::OK
    };

    let (addr, detail_queries) = start_order_report_response_server(path, status, response).await;

    let (mut client, _rx, cache) =
        create_test_execution_client_configured(&format!("http://{addr}"), |config| {
            config.instrument_types = vec![OKXInstrumentType::Swap];
            config.max_retries = 0;
        });

    let instrument = swap_instrument("BTC-USDT-SWAP");
    client.on_instrument(instrument.clone());
    cache
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("OMISSINGACTIVE"))
        .quantity(Quantity::from("2"))
        .price(Price::from("42000.0"))
        .build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, Some(*OKX_CLIENT_ID), false)
        .unwrap();
    let submitted = TestOrderEventStubs::submitted(&order, client.account_id());
    order = cache.borrow_mut().update_order(&submitted).unwrap();
    let accepted = TestOrderEventStubs::accepted(
        &order,
        client.account_id(),
        VenueOrderId::from("missing-active"),
    );
    order = cache.borrow_mut().update_order(&accepted).unwrap();
    let client_order_id = order.client_order_id();
    let clock = Rc::new(RefCell::new(VirtualClock::new()));

    let mut manager = ExecutionManager::new(
        clock,
        cache.clone(),
        ExecutionManagerConfig {
            open_check_open_only: open_only,
            open_check_lookback_mins: None,
            open_check_threshold_ns: DurationNanos::ZERO,
            open_check_missing_retries: 0,
            single_order_query_delay_ms: 0,
            ..Default::default()
        },
    )
    .unwrap();

    assert_eq!(manager.check_open_order_queries().len(), 1);

    let mut events = Vec::new();
    for _ in 0..2 {
        events.extend(manager.check_open_orders(&[&client]).await);
    }

    assert!(
        events.is_empty(),
        "failed coverage generated events: {events:?}"
    );
    assert_eq!(detail_queries.load(Ordering::Relaxed), 0);
    assert_eq!(cache.borrow().order_owned(&client_order_id).unwrap(), order);
}

#[rstest]
#[case::regular_size("/api/v5/trade/orders-pending", "http_get_orders_pending.json", "sz")]
#[case::regular_state(
    "/api/v5/trade/orders-pending",
    "http_get_orders_pending.json",
    "state"
)]
#[case::spread_size("/api/v5/sprd/orders-pending", "http_get_spread_orders.json", "sz")]
#[case::spread_state("/api/v5/sprd/orders-pending", "http_get_spread_orders.json", "state")]
#[tokio::test]
async fn test_active_order_conversion_fails_mass_status(
    #[case] path: &'static str,
    #[case] fixture: &str,
    #[case] field: &str,
) {
    let mut response = load_test_data(fixture);
    response["data"][0][field] = json!("invalid");
    response["data"][0]["uTime"] = json!("1");
    let (addr, _) = start_order_report_response_server(path, StatusCode::OK, response).await;

    let (mut client, _rx, _cache) =
        create_test_execution_client_configured(&format!("http://{addr}"), |config| {
            config.instrument_types = vec![OKXInstrumentType::Swap];
            config.load_spreads = true;
        });

    client.on_instrument(swap_instrument("BTC-USDT-SWAP"));
    client.on_instrument(make_report_spread_instrument());

    let error = client.generate_mass_status(None).await.unwrap_err();

    let expected = if field == "state" {
        "Unsupported OKX order status"
    } else {
        "decimal"
    };

    assert!(format!("{error:#}").contains(expected), "was {error:#}");
}

#[rstest]
#[case::regular("/api/v5/trade/orders-pending", "http_get_orders_pending.json")]
#[case::algo(
    "/api/v5/trade/orders-algo-pending",
    "http_get_orders_algo_pending.json"
)]
#[case::spread("/api/v5/sprd/orders-pending", "http_get_spread_orders.json")]
#[tokio::test]
async fn test_pending_order_pagination_incomplete_fails_report_request(
    #[case] path: &'static str,
    #[case] fixture: &str,
    #[values(false, true)] open_only: bool,
) {
    let mut response = load_test_data(fixture);
    let order = response["data"][0].clone();
    response["data"] = json!(vec![order; 100]);
    let (addr, _) = start_order_report_response_server(path, StatusCode::OK, response).await;

    let (client, _rx, _cache) =
        create_test_execution_client_configured(&format!("http://{addr}"), |config| {
            config.instrument_types = vec![OKXInstrumentType::Swap];
            config.load_spreads = true;
        });

    let cmd = GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        open_only,
        None,
        None,
        None,
        None,
        None,
        None,
    );

    let error = client
        .generate_order_status_reports(&cmd)
        .await
        .unwrap_err();

    assert!(
        format!("{error:#}").contains("did not establish complete coverage"),
        "was {error:#}"
    );
}

#[rstest]
#[case::regular(
    "/api/v5/trade/orders-pending",
    "/api/v5/trade/orders-history",
    "http_get_orders_pending.json"
)]
#[case::spread(
    "/api/v5/sprd/orders-pending",
    "/api/v5/sprd/orders-history",
    "http_get_spread_orders.json"
)]
#[tokio::test]
async fn test_partial_order_history_preserves_authoritative_pending_reports(
    #[case] pending_path: &'static str,
    #[case] history_path: &'static str,
    #[case] fixture: &'static str,
    #[values("http", "quantity", "state", "instrument", "old_state")] failure: &'static str,
) {
    let mut pending = load_test_data(fixture);
    pending["data"][0]["uTime"] = json!("1");
    let mut history = pending.clone();
    history["data"][0]["ordId"] = json!("999999");
    history["data"][0]["clOrdId"] = json!("OHISTORYINVALID");
    history["data"][0]["state"] = json!("canceled");
    history["data"][0]["sz"] = json!("invalid");
    history["data"][0]["uTime"] =
        json!((get_atomic_clock_realtime().get_time_ns().as_u64() / 1_000_000).to_string());

    if matches!(failure, "state" | "instrument" | "old_state") {
        history["data"][0]["state"] = json!("future_state");
    }

    let symbol_field = if pending_path.contains("sprd") {
        "sprdId"
    } else {
        "instId"
    };

    if failure == "instrument" {
        history["data"][0][symbol_field] = json!("UNKNOWN-HISTORY");
    }

    if failure == "old_state" {
        history["data"][0]["uTime"] = json!("1");
    }

    let router = Router::new().fallback(get(move |uri: Uri| {
        let pending = pending.clone();
        let history = history.clone();

        async move {
            if uri.path() == pending_path {
                return Json(pending).into_response();
            }

            if uri.path() == history_path {
                return if failure == "http" {
                    StatusCode::NOT_FOUND.into_response()
                } else {
                    Json(history).into_response()
                };
            }

            if uri.path() == "/api/v5/account/balance" {
                return Json(load_test_data("http_get_account_balance.json")).into_response();
            }

            Json(json!({"code": "0", "msg": "", "data": []})).into_response()
        }
    }));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    let (mut client, _rx, _cache) =
        create_test_execution_client_configured(&format!("http://{addr}"), |config| {
            config.instrument_types = vec![OKXInstrumentType::Swap];
            config.load_spreads = true;
            config.max_retries = 0;
        });

    client.on_instrument(swap_instrument("BTC-USDT-SWAP"));
    client.on_instrument(make_report_spread_instrument());

    let status = client.generate_mass_status(None).await.unwrap().unwrap();

    assert_eq!(status.reports_complete(), failure == "old_state");
    assert_eq!(status.order_reports().len(), 1);
    let reports = status.order_reports();
    let report = reports.values().next().unwrap();
    assert_eq!(
        report.order_status,
        if pending_path.contains("sprd") {
            OrderStatus::PartiallyFilled
        } else {
            OrderStatus::Accepted
        }
    );
    assert_eq!(
        report.venue_order_id.as_str(),
        if pending_path.contains("sprd") {
            "12345"
        } else {
            "1234567890123456789"
        }
    );
}

#[rstest]
#[tokio::test]
async fn test_active_child_conversion_fails_recovery() {
    let mut response = load_test_data("ws_orders_algo_child_filled_empty_cl_ord_id.json");
    response["code"] = json!("0");
    response["msg"] = json!("");
    response["data"][0]["state"] = json!("live");
    response["data"][0]["sz"] = json!("invalid");

    let state = Arc::new(ReportRouteState {
        regular_child_response: Some(response),
        ..Default::default()
    });

    let addr = start_exec_report_test_server(state).await;

    let (mut client, _rx, _cache) =
        create_test_execution_client_configured(&format!("http://{addr}"), |config| {
            config.instrument_types = vec![OKXInstrumentType::Margin];
            config.margin_mode = Some(OKXMarginMode::Cross);
            config.use_spot_margin = true;
        });

    client.on_instrument(make_margin_spot_report_instrument());

    let cmd = GenerateOrderStatusReports::new(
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

    let error = client
        .generate_order_status_reports(&cmd)
        .await
        .unwrap_err();

    assert!(
        format!("{error:#}").contains("Failed to parse active order report"),
        "was {error:#}"
    );
}

#[rstest]
#[case::placed("order_placed")]
#[case::partially_effective("partially_effective")]
#[tokio::test]
async fn test_active_algo_history_conversion_fails_report_request(
    #[case] state: &str,
    #[values(false, true)] task: bool,
) {
    let mut response = load_test_data("http_get_orders_algo_pending.json");
    response["data"][0]["state"] = json!(state);
    response["data"][0]["sz"] = json!("invalid");
    let (addr, _) = start_order_report_response_server(
        "/api/v5/trade/orders-algo-history",
        StatusCode::OK,
        response,
    )
    .await;

    let (mut client, _rx, _cache) =
        create_test_execution_client_configured(&format!("http://{addr}"), |config| {
            config.instrument_types = vec![OKXInstrumentType::Swap];
        });

    client.on_instrument(swap_instrument("BTC-USDT-SWAP"));

    let cmd = GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        false,
        None,
        None,
        None,
        None,
        None,
        None,
    );

    let error = if task {
        let collection = client.generate_order_status_reports_task(&cmd).unwrap();
        collection.collection.await;
        (collection.finish)().unwrap_err()
    } else {
        client
            .generate_order_status_reports(&cmd)
            .await
            .unwrap_err()
    };

    assert!(format!("{error:#}").contains("decimal"), "was {error:#}");
}

#[rstest]
#[case::regular(
    "/api/v5/trade/orders-pending",
    "/api/v5/trade/orders-history",
    "http_get_orders_pending.json"
)]
#[case::spread(
    "/api/v5/sprd/orders-pending",
    "/api/v5/sprd/orders-history",
    "http_get_spread_orders.json"
)]
#[tokio::test]
async fn test_malformed_pending_order_is_not_hidden_by_terminal_history(
    #[case] pending_path: &'static str,
    #[case] history_path: &'static str,
    #[case] fixture: &str,
) {
    let pending = load_test_data(fixture);
    let mut history = pending.clone();
    history["data"][0]["state"] = json!("canceled");
    let mut pending = pending;
    pending["data"][0]["sz"] = json!("invalid");

    let router = Router::new().fallback(get(move |uri: Uri| {
        let pending = pending.clone();
        let history = history.clone();

        async move {
            if uri.path() == pending_path {
                return Json(pending).into_response();
            }

            if uri.path() == history_path {
                return Json(history).into_response();
            }

            Json(json!({"code": "0", "msg": "", "data": []})).into_response()
        }
    }));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    let (mut client, _rx, _cache) =
        create_test_execution_client_configured(&format!("http://{addr}"), |config| {
            config.instrument_types = vec![OKXInstrumentType::Swap];
            config.load_spreads = true;
        });

    client.on_instrument(swap_instrument("BTC-USDT-SWAP"));
    client.on_instrument(make_report_spread_instrument());

    let cmd = GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        false,
        None,
        None,
        None,
        None,
        None,
        None,
    );

    let error = client
        .generate_order_status_reports(&cmd)
        .await
        .unwrap_err();

    assert!(format!("{error:#}").contains("decimal"), "was {error:#}");
}

#[rstest]
#[case::regular("/api/v5/trade/orders-history", false)]
#[case::spread("/api/v5/sprd/orders-history", true)]
#[tokio::test]
async fn test_public_order_reports_preserve_history_fetch_error(
    #[case] path: &'static str,
    #[case] spread: bool,
) {
    let (addr, _) =
        start_order_report_response_server(path, StatusCode::NOT_FOUND, json!({})).await;
    let client = OKXHttpClient::with_credentials(
        Some("api_key".to_string()),
        Some("api_secret".to_string()),
        Some("passphrase".to_string()),
        Some(format!("http://{addr}")),
        60,
        0,
        1,
        1,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();
    let account_id = AccountId::from("OKX-001");

    let error = if spread {
        client
            .request_spread_order_status_reports(account_id, None, None, None, false, None)
            .await
            .unwrap_err()
    } else {
        client
            .request_order_status_reports(
                account_id,
                Some(OKXInstrumentType::Swap),
                None,
                None,
                None,
                false,
                None,
            )
            .await
            .unwrap_err()
    };

    let error = error.downcast_ref::<OKXHttpError>().unwrap();
    assert!(
        matches!(error, OKXHttpError::UnexpectedStatus { status, .. } if status.as_u16() == 404)
    );
}

async fn start_order_report_response_server(
    path: &'static str,
    status: StatusCode,
    response: serde_json::Value,
) -> (SocketAddr, Arc<AtomicUsize>) {
    let detail_queries = Arc::new(AtomicUsize::new(0));
    let queries = Arc::clone(&detail_queries);

    let router = Router::new().fallback(get(move |uri: Uri| {
        let response = response.clone();
        let queries = Arc::clone(&queries);

        async move {
            if uri.path() == "/api/v5/trade/order" {
                queries.fetch_add(1, Ordering::Relaxed);
            }

            if uri.path() == path {
                return (status, Json(response)).into_response();
            }

            if uri.path() == "/api/v5/account/balance" {
                return Json(load_test_data("http_get_account_balance.json")).into_response();
            }

            Json(json!({"code": "0", "msg": "", "data": []})).into_response()
        }
    }));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    (addr, detail_queries)
}

#[rstest]
#[tokio::test]
async fn test_generate_order_status_reports_excludes_old_terminal_pending_record() {
    let empty = get(|| async { Json(json!({"code": "0", "msg": "", "data": []})).into_response() });

    let router = Router::new()
        .route("/api/v5/trade/orders-pending", empty.clone())
        .route("/api/v5/trade/orders-history", empty.clone())
        .route(
            "/api/v5/trade/orders-algo-pending",
            get(|Query(params): Query<HashMap<String, String>>| async move {
                if params
                    .get("ordType")
                    .is_some_and(|value| value == "trigger")
                {
                    let mut response = load_test_data("http_get_orders_algo_pending.json");
                    response["data"][0]["state"] = json!("effective");
                    response["data"][0]["uTime"] = json!("1");
                    Json(response).into_response()
                } else {
                    Json(json!({"code": "0", "msg": "", "data": []})).into_response()
                }
            }),
        )
        .route("/api/v5/trade/orders-algo-history", empty.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    let (mut client, _rx, _cache) =
        create_test_execution_client_configured(&format!("http://{addr}"), |config| {
            config.instrument_types = vec![OKXInstrumentType::Swap];
        });

    client.on_instrument(swap_instrument("BTC-USDT-SWAP"));

    let cmd = GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        false,
        None,
        Some(UnixNanos::from(2_000_000_u64)),
        None,
        None,
        None,
        None,
    );

    let reports = client.generate_order_status_reports(&cmd).await.unwrap();

    assert!(reports.is_empty());
}

#[rstest]
#[case::service_unavailable(StatusCode::SERVICE_UNAVAILABLE, 2)]
#[case::not_found(StatusCode::NOT_FOUND, 1)]
#[tokio::test]
async fn test_generate_mass_status_preserves_reports_when_algo_history_is_unavailable(
    #[case] failure_status: StatusCode,
    #[case] expected_attempts: usize,
) {
    let pending_attempts = Arc::new(AtomicUsize::new(0));
    let pending_handler_attempts = Arc::clone(&pending_attempts);
    let history_attempts = Arc::new(AtomicUsize::new(0));
    let history_handler_attempts = Arc::clone(&history_attempts);
    let empty = get(|| async { Json(json!({"code": "0", "msg": "", "data": []})).into_response() });

    let router = Router::new()
        .route("/api/v5/trade/orders-pending", empty.clone())
        .route("/api/v5/trade/orders-history", empty.clone())
        .route(
            "/api/v5/trade/orders-algo-pending",
            get(move |Query(params): Query<HashMap<String, String>>| {
                let attempts = Arc::clone(&pending_handler_attempts);
                async move {
                    attempts.fetch_add(1, Ordering::Relaxed);

                    if params
                        .get("ordType")
                        .is_some_and(|value| value == "trigger")
                    {
                        Json(load_test_data("http_get_orders_algo_pending.json")).into_response()
                    } else {
                        Json(json!({"code": "0", "msg": "", "data": []})).into_response()
                    }
                }
            }),
        )
        .route(
            "/api/v5/trade/orders-algo-history",
            get(move |Query(params): Query<HashMap<String, String>>| {
                let attempts = Arc::clone(&history_handler_attempts);

                async move {
                    let is_target = params
                        .get("ordType")
                        .is_some_and(|value| value == "trigger")
                        && params
                            .get("state")
                            .is_some_and(|value| value == "effective");

                    if is_target {
                        attempts.fetch_add(1, Ordering::Relaxed);
                        failure_status.into_response()
                    } else {
                        Json(json!({"code": "0", "msg": "", "data": []})).into_response()
                    }
                }
            }),
        )
        .route("/api/v5/trade/fills", empty.clone())
        .route("/api/v5/account/positions", empty.clone())
        .route(
            "/api/v5/account/balance",
            get(|| async { Json(load_test_data("http_get_account_balance.json")).into_response() }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    let (mut client, _rx, _cache) =
        create_test_execution_client_configured(&format!("http://{addr}"), |config| {
            config.instrument_types = vec![OKXInstrumentType::Swap];
            config.max_retries = 1;
            config.retry_delay_initial_ms = 1;
            config.retry_delay_max_ms = 1;
        });

    client.on_instrument(swap_instrument("BTC-USDT-SWAP"));

    let mass_status = client.generate_mass_status(None).await.unwrap().unwrap();

    assert!(!mass_status.reports_complete());
    assert!(
        mass_status
            .order_reports()
            .contains_key(&VenueOrderId::from("123456789"))
    );
    assert_eq!(pending_attempts.load(Ordering::Relaxed), 4);
    assert_eq!(history_attempts.load(Ordering::Relaxed), expected_attempts);
}

#[rstest]
#[case::spot_unqueried_swap(OKXInstrumentType::Spot, "swap", false, None, OmsType::Netting)]
#[case::swap_flat(
    OKXInstrumentType::Swap,
    "swap",
    false,
    Some(PositionSide::Flat),
    OmsType::Netting
)]
#[case::swap_open(
    OKXInstrumentType::Swap,
    "swap",
    true,
    Some(PositionSide::Short),
    OmsType::Netting
)]
#[case::futures_flat(
    OKXInstrumentType::Futures,
    "futures",
    false,
    Some(PositionSide::Flat),
    OmsType::Netting
)]
#[case::option_flat(
    OKXInstrumentType::Option,
    "option",
    false,
    Some(PositionSide::Flat),
    OmsType::Netting
)]
#[case::cached_hedge(OKXInstrumentType::Swap, "swap", false, None, OmsType::Hedging)]
#[tokio::test]
async fn test_generate_mass_status_position_coverage(
    #[case] configured_type: OKXInstrumentType,
    #[case] fixture_type: &str,
    #[case] venue_reports_position: bool,
    #[case] expected_side: Option<PositionSide>,
    #[case] cached_oms_type: OmsType,
) {
    let definitions = load_test_data(&format!("http_get_instruments_{fixture_type}.json"));
    let definition: OKXInstrument = serde_json::from_value(definitions["data"][0].clone()).unwrap();
    let instrument = parse_instrument_any(&definition, None, None, UnixNanos::default())
        .unwrap()
        .unwrap();
    let instrument_id = instrument.id();
    let account_id = AccountId::from("OKX-001");

    let state = Arc::new(ReportRouteState {
        position_response: venue_reports_position.then(|| {
            let mut response = load_test_data("http_get_positions.json");
            let row = &mut response["data"][0];
            row["instId"] = json!(instrument_id.symbol.as_str());
            row["posSide"] = json!("net");
            row["pos"] = json!("-7");
            response
        }),
        ..Default::default()
    });

    let addr = start_exec_report_test_server(Arc::clone(&state)).await;

    let (mut client, _rx, cache) =
        create_test_execution_client_configured(&format!("http://{addr}"), |config| {
            config.instrument_types = vec![configured_type];
            config.oms_type = Some(cached_oms_type);
            if configured_type == OKXInstrumentType::Option {
                config.instrument_families = Some(vec!["BTC-USD".to_string()]);
            }
        });

    client.on_instrument(instrument.clone());

    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_id)
        .side(OrderSide::Buy)
        .quantity(instrument.size_increment())
        .build();
    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::from("T-POSITION-001")),
        Some(PositionId::from("P-POSITION-001")),
        Some(instrument.price_increment()),
        Some(instrument.size_increment()),
        Some(LiquiditySide::Taker),
        None,
        None,
        Some(account_id),
    );
    let position = Position::new(&instrument, fill.into());
    cache
        .borrow_mut()
        .add_position(&position, cached_oms_type)
        .unwrap();

    let mass_status = client.generate_mass_status(None).await.unwrap().unwrap();

    assert!(mass_status.reports_complete());
    let position_queries = state.position_queries.lock().await;

    if configured_type == OKXInstrumentType::Spot {
        assert!(position_queries.is_empty());
    } else {
        assert_eq!(
            position_queries.as_slice(),
            [HashMap::from([(
                "instType".to_string(),
                configured_type.to_string().to_uppercase()
            )])],
        );
    }

    let reports = mass_status.position_reports();

    let Some(expected_side) = expected_side else {
        assert!(reports.is_empty());
        return;
    };

    assert_eq!(reports.len(), 1);

    let [report] = reports[&instrument_id].as_slice() else {
        panic!("expected one position report");
    };

    let (quantity, ts_last, ts_init, avg_px_open) = if venue_reports_position {
        (
            Quantity::from_decimal_dp(dec!(7), instrument.size_precision()).unwrap(),
            UnixNanos::from(1_622_559_930_237_000_000),
            report.ts_init,
            Some(dec!(10000)),
        )
    } else {
        (
            Quantity::zero(0),
            mass_status.ts_init,
            mass_status.ts_init,
            None,
        )
    };

    assert_eq!(report.quantity.precision, quantity.precision);
    assert_eq!(
        *report,
        PositionStatusReport::new(
            account_id,
            instrument_id,
            expected_side,
            quantity,
            ts_last,
            ts_init,
            Some(report.report_id),
            None,
            avg_px_open,
        ),
    );
}

fn swap_fill_row(ts_ms: i64) -> Value {
    let mut row = load_test_data("http_transaction_detail.json");
    row["instId"] = json!("BTC-USDT-SWAP");
    row["instType"] = json!("SWAP");
    row["fillSz"] = json!("2.04");
    row["fillTime"] = json!("1625097599990");
    row["ts"] = json!(ts_ms.to_string());
    row["fee"] = json!("-0.042");
    row
}

fn block_trade_row(fill: &Value) -> Value {
    // OKX v5 documents empty order IDs and subtype 206 for a block trade that opens a long position
    let mut row = fill.clone();
    row["ordId"] = json!("");
    row["clOrdId"] = json!("");
    row["subType"] = json!("206");
    row["tradeId"] = json!("872648");
    row
}

#[rstest]
#[case::valid_only(None, false)]
#[case::mixed(Some("BTC-USDT-SWAP"), false)]
#[case::uncached(Some("ETH-USDT-SWAP"), false)]
#[case::irrelevant(None, true)]
#[tokio::test]
async fn test_generate_mass_status_with_block_trade_fills(
    #[case] block_instrument: Option<&str>,
    #[case] include_irrelevant_rows: bool,
    #[values(None, Some(OKX_RECONCILIATION_LOOKBACK_DEFAULT_MINS + 60))] lookback_mins: Option<u64>,
) {
    let fill = swap_fill_row(jiff::Timestamp::now().as_millisecond());
    let mut block_trade = block_trade_row(&fill);
    let mut omitted_rows = Vec::new();

    if let Some(symbol) = block_instrument {
        block_trade["instId"] = json!(symbol);
        omitted_rows.push(block_trade);
    } else if include_irrelevant_rows {
        for qty in ["", "0", "-1"] {
            let mut row = block_trade.clone();
            row["fillSz"] = json!(qty);
            omitted_rows.push(row);
        }

        let mut outside_window = block_trade.clone();
        outside_window["ts"] = json!("1625097600000");
        omitted_rows.push(outside_window);

        let mut outside_scope = block_trade;
        outside_scope["instType"] = json!("SPOT");
        outside_scope["instId"] = json!("BTC-USDT");
        omitted_rows.push(outside_scope);
    }

    let first_page_size = 100;
    let first_page_fill_count = first_page_size - omitted_rows.len();
    let first_trade_id = 815_000;
    let first_bill_id = 781_000;

    let first_page: Vec<_> = (0..first_page_size)
        .map(|index| {
            let mut row = omitted_rows.get(index).unwrap_or(&fill).clone();
            row["tradeId"] = json!((first_trade_id + index).to_string());
            row["billId"] = json!((first_bill_id + index).to_string());
            row
        })
        .rev()
        .collect();

    let cursor = first_bill_id.to_string();
    let mut older_fill = fill;
    older_fill["ordId"] = json!("987654300");
    older_fill["tradeId"] = json!("814999");
    older_fill["billId"] = json!("780999");

    let state = Arc::new(ReportRouteState {
        regular_fill_pages: HashMap::from([
            (
                String::new(),
                json!({"code": "0", "msg": "", "data": first_page}),
            ),
            (
                cursor.clone(),
                json!({"code": "0", "msg": "", "data": [older_fill]}),
            ),
        ]),
        position_response: Some(load_test_data("http_get_positions.json")),
        ..Default::default()
    });

    let addr = start_exec_report_test_server(Arc::clone(&state)).await;

    let (mut client, _rx, _cache) =
        create_test_execution_client_configured(&format!("http://{addr}"), |config| {
            config.instrument_types = vec![OKXInstrumentType::Swap];
        });

    let instrument = swap_instrument("BTC-USDT-SWAP");
    let instrument_id = instrument.id();
    client.on_instrument(instrument);

    let status = client
        .generate_mass_status(lookback_mins)
        .await
        .unwrap()
        .unwrap();
    let fills = status.fill_reports();
    let positions = status.position_reports();
    let recent_queries = state.regular_fill_queries.lock().await;
    let historical_queries = state.regular_fill_history_queries.lock().await;
    let (queries, unused_queries) = if lookback_mins.is_some() {
        (&historical_queries, &recent_queries)
    } else {
        (&recent_queries, &historical_queries)
    };

    assert_eq!(status.reports_complete(), block_instrument.is_none());
    assert!(unused_queries.is_empty());
    assert_eq!(queries.len(), 2);
    assert!(!queries[0].contains_key("after"));
    assert_eq!(queries[1]["after"], cursor);
    assert_eq!(fills.len(), 2);
    let first_page_fills = &fills[&VenueOrderId::from("987654321")];
    assert_eq!(first_page_fills.len(), first_page_fill_count);
    let actual_trade_ids: Vec<_> = first_page_fills.iter().map(|fill| fill.trade_id).collect();
    let expected_trade_ids: Vec<_> = (first_trade_id + omitted_rows.len()
        ..first_trade_id + first_page_size)
        .rev()
        .map(|id| TradeId::new(id.to_string()))
        .collect();
    assert_eq!(actual_trade_ids, expected_trade_ids);
    let older_fills = &fills[&VenueOrderId::from("987654300")];
    assert_eq!(older_fills.len(), 1);
    assert_eq!(older_fills[0].trade_id, TradeId::new("814999"));
    assert_eq!(positions.len(), 1);

    let [position] = positions[&instrument_id].as_slice() else {
        panic!("expected one explicit position report");
    };

    assert_eq!(
        *position,
        PositionStatusReport::new(
            AccountId::from("OKX-001"),
            instrument_id,
            PositionSide::Long,
            Quantity::from("0.50"),
            UnixNanos::from(1_622_559_930_237_000_000),
            position.ts_init,
            Some(position.report_id),
            Some(PositionId::new("BTC-USDT-SWAP.OKX-LONG")),
            Some(dec!(10000)),
        ),
    );
}

#[rstest]
#[case::ordinary(false)]
#[case::targeted(true)]
#[tokio::test]
async fn test_generate_fill_reports_with_block_trade(#[case] targeted: bool) {
    let fill = swap_fill_row(1_625_097_600_000);
    let block_trade = block_trade_row(&fill);
    let mut other_fill = fill.clone();
    other_fill["ordId"] = json!("987654300");
    other_fill["tradeId"] = json!("872649");
    other_fill["billId"] = json!("bill_455");

    let state = Arc::new(ReportRouteState {
        regular_fill_pages: HashMap::from([(
            String::new(),
            json!({"code": "0", "msg": "", "data": [fill, block_trade, other_fill]}),
        )]),
        ..Default::default()
    });

    let addr = start_exec_report_test_server(Arc::clone(&state)).await;

    let (mut client, _rx, _cache) =
        create_test_execution_client_configured(&format!("http://{addr}"), |config| {
            config.instrument_types = vec![OKXInstrumentType::Swap];
        });

    let instrument = swap_instrument("BTC-USDT-SWAP");
    let instrument_id = instrument.id();
    client.on_instrument(instrument);

    let venue_order_id = VenueOrderId::from("987654321");

    let cmd = GenerateFillReports::new(
        UUID4::new(),
        UnixNanos::default(),
        targeted.then_some(instrument_id),
        targeted.then_some(venue_order_id),
        None,
        None,
        None,
        None,
        None,
    );

    let reports = if targeted {
        let task = client.generate_fill_reports_task(&cmd).unwrap();

        nautilus_common::live::get_runtime()
            .spawn(task.collection)
            .await
            .unwrap();
        (task.finish)().unwrap()
    } else {
        client.generate_fill_reports(cmd).await.unwrap()
    };

    let queries = state.regular_fill_queries.lock().await;

    assert_eq!(queries.len(), 1);
    assert_eq!(queries[0]["instType"], "SWAP");
    assert_eq!(
        queries[0].get("instId").map(String::as_str),
        targeted.then_some("BTC-USDT-SWAP")
    );
    assert!(state.regular_fill_history_queries.lock().await.is_empty());
    assert_eq!(reports.len(), if targeted { 1 } else { 2 });

    let report = &reports[0];
    assert_eq!(
        *report,
        FillReport::new(
            AccountId::from("OKX-001"),
            instrument_id,
            venue_order_id,
            TradeId::new("123456789"),
            OrderSide::Buy,
            Quantity::from("2.04"),
            Price::from("42000.5"),
            Money::from("0.042 USDT"),
            LiquiditySide::Taker,
            Some(ClientOrderId::from("client_123")),
            None,
            UnixNanos::from(1_625_097_599_990_000_000),
            report.ts_init,
            Some(report.report_id),
        ),
    );

    if !targeted {
        assert_eq!(reports[1].venue_order_id, VenueOrderId::from("987654300"));
        assert_eq!(reports[1].trade_id, TradeId::new("872649"));
    }
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_fails_on_malformed_fill_quantity() {
    let mut fill = load_test_data("http_transaction_detail.json");
    fill["fillSz"] = json!("invalid");
    fill["instId"] = json!("ETH-USDT-SWAP");
    fill["instType"] = json!("SWAP");
    fill["ts"] = json!(jiff::Timestamp::now().as_millisecond().to_string());
    let empty = get(|| async { Json(json!({"code": "0", "msg": "", "data": []})).into_response() });

    let router = Router::new()
        .route("/api/v5/trade/orders-pending", empty.clone())
        .route("/api/v5/trade/orders-history", empty.clone())
        .route("/api/v5/trade/orders-algo-pending", empty.clone())
        .route("/api/v5/trade/orders-algo-history", empty.clone())
        .route(
            "/api/v5/trade/fills",
            get(move || {
                let fill = fill.clone();
                async move { Json(json!({"code": "0", "msg": "", "data": [fill]})) }
            }),
        )
        .route("/api/v5/account/positions", empty.clone())
        .route(
            "/api/v5/account/balance",
            get(|| async { Json(load_test_data("http_get_account_balance.json")).into_response() }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    let (mut client, _rx, _cache) =
        create_test_execution_client_configured(&format!("http://{addr}"), |config| {
            config.instrument_types = vec![OKXInstrumentType::Swap];
        });

    client.on_instrument(swap_instrument("ETH-USDT-SWAP"));

    let error = client.generate_mass_status(None).await.unwrap_err();

    assert!(error.to_string().contains("failed to parse fill quantity"));
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_recovers_historical_triggered_child_status() {
    let detail_queries = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let addr = start_mass_status_triggered_child_server(
        Arc::clone(&detail_queries),
        "effective",
        Some("filled"),
        "1",
        "OMASSTRIGGERED1",
        "",
        "ETH-USDT-SWAP",
        None,
        1,
        false,
        &["mass-triggered-child-venue-id"],
    )
    .await;
    let base_url = format!("http://{addr}");

    let (mut client, _rx, _cache) = create_test_execution_client_configured(&base_url, |config| {
        config.instrument_types = vec![OKXInstrumentType::Swap];
    });

    client.on_instrument(swap_instrument("ETH-USDT-SWAP"));

    let mass_status = client.generate_mass_status(None).await.unwrap().unwrap();
    let reports = mass_status.order_reports();
    let report = reports
        .get(&VenueOrderId::from("mass-triggered-child-venue-id"))
        .expect("expected recovered triggered child report");
    let detail_queries = detail_queries.lock().await;

    assert!(mass_status.reports_complete());
    assert!(mass_status.lookback_start().is_some());
    assert_eq!(reports.len(), 1);
    let position_reports = mass_status.position_reports();
    let position_report = position_reports
        .get(&InstrumentId::from("ETH-USDT-SWAP.OKX"))
        .and_then(|reports| reports.first())
        .expect("expected explicit flat position report");
    assert_eq!(detail_queries.len(), 1);
    assert_eq!(
        detail_queries[0].get("ordId").map(String::as_str),
        Some("mass-triggered-child-venue-id")
    );
    assert_eq!(
        detail_queries[0].get("instId").map(String::as_str),
        Some("ETH-USDT-SWAP")
    );
    assert_eq!(
        report.client_order_id,
        Some(ClientOrderId::from("OMASSTRIGGERED1"))
    );
    assert_eq!(report.order_status, OrderStatus::Filled);
    assert_eq!(report.quantity, Quantity::from("1"));
    assert_eq!(report.filled_qty, Quantity::from("1"));
    assert_eq!(position_reports.len(), 1);
    assert_eq!(position_report.position_side, PositionSide::Flat);
    assert_eq!(position_report.quantity, Quantity::from("0"));
}

#[rstest]
#[case("live", "0", OrderStatus::Triggered, Quantity::from("0"))]
#[case(
    "partially_filled",
    "0.5",
    OrderStatus::PartiallyFilled,
    Quantity::from("0.5")
)]
#[case("canceled", "0", OrderStatus::Canceled, Quantity::from("0"))]
#[case("post_only_rejected", "0", OrderStatus::Rejected, Quantity::from("0"))]
#[tokio::test]
async fn test_generate_mass_status_preserves_triggered_child_status(
    #[case] child_state: &'static str,
    #[case] filled_qty: &'static str,
    #[case] expected_status: OrderStatus,
    #[case] expected_filled_qty: Quantity,
) {
    let detail_queries = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let addr = start_mass_status_triggered_child_server(
        Arc::clone(&detail_queries),
        "effective",
        Some(child_state),
        filled_qty,
        "OMASSTRIGGERED1",
        "",
        "ETH-USDT-SWAP",
        None,
        1,
        false,
        &["mass-triggered-child-venue-id"],
    )
    .await;
    let base_url = format!("http://{addr}");

    let (mut client, _rx, _cache) = create_test_execution_client_configured(&base_url, |config| {
        config.instrument_types = vec![OKXInstrumentType::Swap];
    });

    client.on_instrument(swap_instrument("ETH-USDT-SWAP"));

    let mass_status = client.generate_mass_status(None).await.unwrap().unwrap();
    let reports = mass_status.order_reports();
    let report = reports
        .get(&VenueOrderId::from("mass-triggered-child-venue-id"))
        .expect("expected recovered triggered child report");
    let detail_queries = detail_queries.lock().await;

    assert!(mass_status.reports_complete());
    assert_eq!(reports.len(), 1);
    assert_eq!(detail_queries.len(), 1);
    assert_eq!(report.order_status, expected_status);
    assert_eq!(report.filled_qty, expected_filled_qty);
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_uses_live_child_quantity_for_close_fraction_parent() {
    let detail_queries = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let addr = start_mass_status_triggered_child_server(
        Arc::clone(&detail_queries),
        "effective",
        Some("live"),
        "0",
        "OMASSCLOSEFRACTION1",
        "",
        "ETH-USDT-SWAP",
        None,
        1,
        false,
        &["mass-triggered-child-venue-id"],
    )
    .await;
    let base_url = format!("http://{addr}");

    let (mut client, _rx, _cache) = create_test_execution_client_configured(&base_url, |config| {
        config.instrument_types = vec![OKXInstrumentType::Swap];
    });

    client.on_instrument(swap_instrument("ETH-USDT-SWAP"));

    let mass_status = client.generate_mass_status(None).await.unwrap().unwrap();
    let reports = mass_status.order_reports();
    let report = reports
        .get(&VenueOrderId::from("mass-triggered-child-venue-id"))
        .expect("expected recovered close-fraction child report");

    assert_eq!(detail_queries.lock().await.len(), 1);
    assert_eq!(report.order_status, OrderStatus::Triggered);
    assert_eq!(report.quantity, Quantity::from("1"));
    assert_eq!(report.filled_qty, Quantity::from("0"));
}

#[rstest]
#[case::net_long("sell", "0.05", OrderSide::Sell)]
#[case::net_short("buy", "-0.05", OrderSide::Buy)]
#[tokio::test]
async fn test_generate_mass_status_uses_linked_position_size_for_pending_close_fraction_order(
    #[case] order_side: &'static str,
    #[case] position_size: &'static str,
    #[case] expected_side: OrderSide,
) {
    let empty = get(|| async { Json(json!({"code": "0", "msg": "", "data": []})).into_response() });

    let router = Router::new()
        .route("/api/v5/trade/orders-pending", empty.clone())
        .route("/api/v5/trade/orders-history", empty.clone())
        .route(
            "/api/v5/trade/orders-algo-pending",
            get(
                move |Query(params): Query<HashMap<String, String>>| async move {
                    if params.get("ordType").map(String::as_str) != Some("conditional") {
                        return Json(json!({"code": "0", "msg": "", "data": []})).into_response();
                    }

                    let mut response =
                        load_test_data("http_get_orders_algo_pending_close_fraction.json");
                    response["data"][0]["side"] = json!(order_side);
                    Json(response).into_response()
                },
            ),
        )
        .route("/api/v5/trade/orders-algo-history", empty.clone())
        .route("/api/v5/trade/fills", empty.clone())
        .route(
            "/api/v5/account/positions",
            get(move || async move {
                let mut response = load_test_data("http_get_positions_close_order_algo.json");
                response["data"][0]["pos"] = json!(position_size);
                Json(response).into_response()
            }),
        )
        .route(
            "/api/v5/account/balance",
            get(|| async { Json(load_test_data("http_get_account_balance.json")).into_response() }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    let (mut client, _rx, _cache) =
        create_test_execution_client_configured(&format!("http://{addr}"), |config| {
            config.instrument_types = vec![OKXInstrumentType::Swap];
        });

    client.on_instrument(swap_instrument("BTC-USDT-SWAP"));

    let mass_status = client.generate_mass_status(None).await.unwrap().unwrap();
    let reports = mass_status.order_reports();
    let report = reports
        .get(&VenueOrderId::from("close-frac-algo"))
        .expect("expected close-fraction algo report");

    assert_eq!(
        report.client_order_id,
        Some(ClientOrderId::from("O-close-frac-status"))
    );
    assert_eq!(report.order_side, Some(expected_side));
    assert_eq!(report.order_type, OrderType::StopMarket);
    assert_eq!(report.order_status, OrderStatus::Accepted);
    assert_eq!(report.quantity, Quantity::from("0.05"));
    assert_eq!(report.filled_qty, Quantity::from("0.00"));
    assert_eq!(report.trigger_price, Some(Price::from("50000.0")));
    assert!(report.reduce_only);
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_fails_when_close_fraction_position_lookup_is_unavailable() {
    let empty = get(|| async { Json(json!({"code": "0", "msg": "", "data": []})).into_response() });

    let router = Router::new()
        .route("/api/v5/trade/orders-pending", empty.clone())
        .route("/api/v5/trade/orders-history", empty.clone())
        .route(
            "/api/v5/trade/orders-algo-pending",
            get(|Query(params): Query<HashMap<String, String>>| async move {
                if params.get("ordType").map(String::as_str) != Some("conditional") {
                    return Json(json!({"code": "0", "msg": "", "data": []})).into_response();
                }

                Json(load_test_data(
                    "http_get_orders_algo_pending_close_fraction.json",
                ))
                .into_response()
            }),
        )
        .route("/api/v5/trade/orders-algo-history", empty.clone())
        .route("/api/v5/trade/fills", empty.clone())
        .route(
            "/api/v5/account/positions",
            get(|Query(params): Query<HashMap<String, String>>| async move {
                // Position reports query by instrument type; only the close-fraction lookup fails
                if params.contains_key("instType") {
                    Json(json!({"code": "0", "msg": "", "data": []})).into_response()
                } else {
                    StatusCode::SERVICE_UNAVAILABLE.into_response()
                }
            }),
        )
        .route(
            "/api/v5/account/balance",
            get(|| async { Json(load_test_data("http_get_account_balance.json")).into_response() }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    let (mut client, _rx, _cache) =
        create_test_execution_client_configured(&format!("http://{addr}"), |config| {
            config.instrument_types = vec![OKXInstrumentType::Swap];
            config.max_retries = 1;
            config.retry_delay_initial_ms = 1;
            config.retry_delay_max_ms = 1;
        });

    client.on_instrument(swap_instrument("BTC-USDT-SWAP"));

    let error = client.generate_mass_status(None).await.unwrap_err();

    assert!(
        format!("{error:#}").contains("Failed to fetch pending algo order reports"),
        "was {error:#}"
    );
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_preserves_external_triggered_child_identity() {
    let detail_queries = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let addr = start_mass_status_triggered_child_server(
        Arc::clone(&detail_queries),
        "effective",
        Some("filled"),
        "1",
        "",
        "OCHILDGENERATED1",
        "ETH-USDT-SWAP",
        None,
        1,
        false,
        &["mass-triggered-child-venue-id"],
    )
    .await;
    let base_url = format!("http://{addr}");

    let (mut client, _rx, _cache) = create_test_execution_client_configured(&base_url, |config| {
        config.instrument_types = vec![OKXInstrumentType::Swap];
    });

    client.on_instrument(swap_instrument("ETH-USDT-SWAP"));

    let mass_status = client.generate_mass_status(None).await.unwrap().unwrap();
    let reports = mass_status.order_reports();
    let report = reports
        .get(&VenueOrderId::from("mass-triggered-child-venue-id"))
        .expect("expected recovered external child report");

    assert!(mass_status.reports_complete());
    assert_eq!(report.client_order_id, None);
    assert_eq!(report.order_status, OrderStatus::Filled);
}

#[rstest]
#[case::missing_child(
    "effective",
    None,
    "ETH-USDT-SWAP",
    None,
    1,
    &["mass-triggered-child-venue-id"],
    1
)]
#[case::multiple_children(
    "effective",
    Some("filled"),
    "ETH-USDT-SWAP",
    None,
    1,
    &["mass-triggered-child-venue-id", "other-child-venue-id"],
    0
)]
#[case::mismatched_instrument(
    "effective",
    Some("filled"),
    "BTC-USDT-SWAP",
    None,
    1,
    &["mass-triggered-child-venue-id"],
    1
)]
#[case::mismatched_venue_order_id(
    "effective",
    Some("filled"),
    "ETH-USDT-SWAP",
    Some("other-child-venue-id"),
    1,
    &["mass-triggered-child-venue-id"],
    1
)]
#[case::inconsistent_child_order_id(
    "effective",
    Some("filled"),
    "ETH-USDT-SWAP",
    None,
    1,
    &["other-child-venue-id"],
    0
)]
#[case::child_algo_order(
    "effective",
    Some("filled"),
    "ETH-USDT-SWAP",
    None,
    1,
    &["sub-algo-id"],
    0
)]
#[case::excess_order_details(
    "effective",
    Some("filled"),
    "ETH-USDT-SWAP",
    None,
    2,
    &["mass-triggered-child-venue-id"],
    1
)]
#[tokio::test]
async fn test_generate_mass_status_omits_unresolved_triggered_child(
    #[case] parent_state: &'static str,
    #[case] child_state: Option<&'static str>,
    #[case] response_instrument_id: &'static str,
    #[case] response_venue_order_id: Option<&'static str>,
    #[case] detail_record_count: usize,
    #[case] child_order_ids: &'static [&'static str],
    #[case] expected_detail_queries: usize,
) {
    let detail_queries = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let addr = start_mass_status_triggered_child_server(
        Arc::clone(&detail_queries),
        parent_state,
        child_state,
        "0",
        "OMASSTRIGGERED1",
        "",
        response_instrument_id,
        response_venue_order_id,
        detail_record_count,
        false,
        child_order_ids,
    )
    .await;
    let base_url = format!("http://{addr}");

    let (mut client, _rx, _cache) = create_test_execution_client_configured(&base_url, |config| {
        config.instrument_types = vec![OKXInstrumentType::Swap];
    });

    client.on_instrument(swap_instrument("ETH-USDT-SWAP"));

    let mass_status = client.generate_mass_status(None).await.unwrap().unwrap();
    let detail_queries = detail_queries.lock().await;

    assert!(!mass_status.reports_complete());
    assert!(mass_status.order_reports().is_empty());
    assert_eq!(detail_queries.len(), expected_detail_queries);
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_preserves_rejected_algo_parent() {
    let detail_queries = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let addr = start_mass_status_triggered_child_server(
        Arc::clone(&detail_queries),
        "order_failed",
        Some("filled"),
        "0",
        "OMASSREJECTED1",
        "",
        "ETH-USDT-SWAP",
        None,
        1,
        false,
        &["mass-triggered-child-venue-id"],
    )
    .await;
    let base_url = format!("http://{addr}");

    let (mut client, _rx, _cache) = create_test_execution_client_configured(&base_url, |config| {
        config.instrument_types = vec![OKXInstrumentType::Swap];
    });

    client.on_instrument(swap_instrument("ETH-USDT-SWAP"));

    let mass_status = client.generate_mass_status(None).await.unwrap().unwrap();
    let reports = mass_status.order_reports();
    let report = reports
        .get(&VenueOrderId::from("mass-triggered-child-venue-id"))
        .expect("expected rejected algo report");
    let detail_queries = detail_queries.lock().await;

    assert!(mass_status.reports_complete());
    assert_eq!(reports.len(), 1);
    assert!(detail_queries.is_empty());
    assert_eq!(report.order_status, OrderStatus::Rejected);
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_preserves_regular_child_for_ambiguous_algo_parent() {
    let detail_queries = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let addr = start_mass_status_triggered_child_server(
        Arc::clone(&detail_queries),
        "effective",
        Some("live"),
        "0",
        "OMASSTRIGGERED1",
        "",
        "ETH-USDT-SWAP",
        None,
        1,
        true,
        &["mass-triggered-child-venue-id", "other-child-venue-id"],
    )
    .await;
    let base_url = format!("http://{addr}");

    let (mut client, _rx, _cache) = create_test_execution_client_configured(&base_url, |config| {
        config.instrument_types = vec![OKXInstrumentType::Swap];
    });

    client.on_instrument(swap_instrument("ETH-USDT-SWAP"));

    let mass_status = client.generate_mass_status(None).await.unwrap().unwrap();
    let reports = mass_status.order_reports();
    let report = reports
        .get(&VenueOrderId::from("mass-triggered-child-venue-id"))
        .expect("expected authoritative regular child report");
    let detail_queries = detail_queries.lock().await;

    assert!(!mass_status.reports_complete());
    assert_eq!(reports.len(), 1);
    assert!(detail_queries.is_empty());
    assert_eq!(report.order_status, OrderStatus::Accepted);
    assert_eq!(report.filled_qty, Quantity::from("0"));
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_preserves_external_regular_child_when_detail_missing() {
    let detail_queries = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let addr = start_mass_status_triggered_child_server(
        Arc::clone(&detail_queries),
        "effective",
        None,
        "0",
        "OMASSTRIGGERED1",
        "",
        "ETH-USDT-SWAP",
        None,
        1,
        true,
        &["mass-triggered-child-venue-id"],
    )
    .await;
    let base_url = format!("http://{addr}");

    let (mut client, _rx, _cache) = create_test_execution_client_configured(&base_url, |config| {
        config.instrument_types = vec![OKXInstrumentType::Swap];
    });

    client.on_instrument(swap_instrument("ETH-USDT-SWAP"));

    let mass_status = client.generate_mass_status(None).await.unwrap().unwrap();
    let reports = mass_status.order_reports();
    let report = reports
        .get(&VenueOrderId::from("mass-triggered-child-venue-id"))
        .expect("expected regular child fallback report");
    let detail_queries = detail_queries.lock().await;

    assert!(!mass_status.reports_complete());
    assert_eq!(reports.len(), 1);
    assert_eq!(detail_queries.len(), 1);
    assert_eq!(report.order_status, OrderStatus::Accepted);
    assert_eq!(report.filled_qty, Quantity::from("0"));
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_recovers_sole_listed_child_order_id() {
    let detail_queries = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let addr = start_mass_status_triggered_child_server(
        Arc::clone(&detail_queries),
        "effective",
        Some("filled"),
        "1",
        "OMASSLISTONLY1",
        "",
        "ETH-USDT-SWAP",
        None,
        1,
        false,
        &["mass-triggered-child-venue-id"],
    )
    .await;
    let base_url = format!("http://{addr}");

    let (mut client, _rx, _cache) = create_test_execution_client_configured(&base_url, |config| {
        config.instrument_types = vec![OKXInstrumentType::Swap];
    });

    client.on_instrument(swap_instrument("ETH-USDT-SWAP"));

    let mass_status = client.generate_mass_status(None).await.unwrap().unwrap();
    let reports = mass_status.order_reports();
    let report = reports
        .get(&VenueOrderId::from("mass-triggered-child-venue-id"))
        .expect("expected recovered listed child report");
    let detail_queries = detail_queries.lock().await;

    assert!(mass_status.reports_complete());
    assert_eq!(reports.len(), 1);
    assert_eq!(detail_queries.len(), 1);
    assert_eq!(report.order_status, OrderStatus::Filled);
    assert_eq!(report.filled_qty, Quantity::from("1"));
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_bounds_triggered_child_recovery() {
    let detail_query_count = Arc::new(AtomicUsize::new(0));
    let addr = start_mass_status_recovery_cap_server(Arc::clone(&detail_query_count)).await;
    let base_url = format!("http://{addr}");

    let (mut client, _rx, _cache) = create_test_execution_client_configured(&base_url, |config| {
        config.instrument_types = vec![OKXInstrumentType::Swap];
    });

    client.on_instrument(swap_instrument("ETH-USDT-SWAP"));

    let mass_status = client.generate_mass_status(None).await.unwrap().unwrap();
    let reports = mass_status.order_reports();

    assert!(!mass_status.reports_complete());
    assert_eq!(reports.len(), 100);
    assert_eq!(detail_query_count.load(Ordering::Relaxed), 100);
    assert!(reports.values().all(|report| {
        report.order_status == OrderStatus::Filled && report.filled_qty == Quantity::from("1")
    }));
    assert!(reports.contains_key(&VenueOrderId::from("mass-cap-child-99")));
    assert!(!reports.contains_key(&VenueOrderId::from("mass-cap-child-100")));
}

#[expect(clippy::too_many_arguments)]
async fn start_mass_status_triggered_child_server(
    detail_queries: Arc<tokio::sync::Mutex<Vec<HashMap<String, String>>>>,
    parent_state: &'static str,
    child_state: Option<&'static str>,
    filled_qty: &'static str,
    parent_client_order_id: &'static str,
    child_client_order_id: &'static str,
    response_instrument_id: &'static str,
    response_venue_order_id: Option<&'static str>,
    detail_record_count: usize,
    bulk_regular_child: bool,
    child_order_ids: &'static [&'static str],
) -> SocketAddr {
    let algo_history = get(
        move |Query(params): Query<HashMap<String, String>>| async move {
            let returns_parent = params
                .get("ordType")
                .is_some_and(|value| value == "trigger")
                && params
                    .get("state")
                    .is_some_and(|value| value == parent_state);

            if !returns_parent {
                return Json(json!({"code": "0", "msg": "", "data": []})).into_response();
            }

            let mut response = load_test_data("http_get_orders_algo_history.json");
            let order = &mut response["data"][0];
            order["actualPx"] = json!("850.00");
            order["actualSide"] = json!("buy");
            order["actualSz"] = json!(filled_qty);
            order["algoClOrdId"] = json!(parent_client_order_id);
            order["algoId"] = json!("mass-triggered-parent-venue-id");
            order["clOrdId"] = json!("");
            order["instId"] = json!("ETH-USDT-SWAP");
            order["instType"] = json!("SWAP");
            order["ordId"] = json!(if parent_client_order_id == "OMASSLISTONLY1" {
                ""
            } else {
                "mass-triggered-child-venue-id"
            });

            if child_order_ids
                .first()
                .is_some_and(|order_id| order_id.starts_with("sub-algo-"))
            {
                order["ordIdList"] = json!([]);
                order["subAlgoIdList"] = json!(child_order_ids);
            } else {
                order["ordIdList"] = json!(child_order_ids);
            }

            order["ordPx"] = json!("850.00");
            order["posSide"] = json!("net");
            order["side"] = json!("buy");
            order["state"] = json!(parent_state);
            if parent_client_order_id == "OMASSCLOSEFRACTION1" {
                order["closeFraction"] = json!("1");
                order["sz"] = json!("");
            } else {
                order["sz"] = json!("1");
            }

            order["tdMode"] = json!("cross");
            order["triggerPx"] = json!("900.00");
            let now_ms = jiff::Timestamp::now().as_millisecond().to_string();
            order["cTime"] = json!(&now_ms);
            order["triggerTime"] = json!(&now_ms);
            order["uTime"] = json!(now_ms);
            Json(response).into_response()
        },
    );

    let order_detail = get(move |Query(params): Query<HashMap<String, String>>| {
        let detail_queries = Arc::clone(&detail_queries);
        async move {
            detail_queries.lock().await.push(params.clone());

            let Some(child_state) = child_state else {
                return Json(json!({"code": "0", "msg": "", "data": []})).into_response();
            };

            let mut response = regular_order_detail_response(&params);
            let order = &mut response["data"][0];
            order["accFillSz"] = json!(filled_qty);
            order["algoClOrdId"] = json!("");
            order["avgPx"] = json!(if filled_qty == "0" { "" } else { "850.00" });
            order["clOrdId"] = json!(child_client_order_id);
            order["fillPx"] = json!(if filled_qty == "0" { "" } else { "850.00" });
            order["fillSz"] = json!(filled_qty);
            order["instId"] = json!(response_instrument_id);
            let state = if child_state == "post_only_rejected" {
                order["cancelSource"] = json!(OKX_POST_ONLY_CANCEL_SOURCE);
                order["cancelSourceReason"] = json!(OKX_POST_ONLY_CANCEL_REASON);
                order["ordType"] = json!("post_only");
                "canceled"
            } else {
                child_state
            };

            if let Some(response_venue_order_id) = response_venue_order_id {
                order["ordId"] = json!(response_venue_order_id);
            }

            order["state"] = json!(state);
            let now_ms = jiff::Timestamp::now().as_millisecond().to_string();
            order["cTime"] = json!(&now_ms);
            order["uTime"] = json!(now_ms);
            if detail_record_count > 1 {
                let duplicate = order.clone();
                response["data"]
                    .as_array_mut()
                    .unwrap()
                    .resize(detail_record_count, duplicate);
            }

            Json(response).into_response()
        }
    });

    let regular_history = get(move || async move {
        if !bulk_regular_child {
            return Json(json!({"code": "0", "msg": "", "data": []})).into_response();
        }

        let mut response = load_test_data("http_get_orders_history.json");
        let order = &mut response["data"][0];
        order["accFillSz"] = json!("0");
        order["algoClOrdId"] = json!(parent_client_order_id);
        order["avgPx"] = json!("");
        order["clOrdId"] = json!("");
        order["fillPx"] = json!("");
        order["fillSz"] = json!("");
        order["instId"] = json!("ETH-USDT-SWAP");
        order["ordId"] = json!("mass-triggered-child-venue-id");
        order["ordType"] = json!("limit");
        order["posSide"] = json!("net");
        order["px"] = json!("850.00");
        order["side"] = json!("buy");
        order["state"] = json!("live");
        order["sz"] = json!("1");
        order["tdMode"] = json!("cross");
        let now_ms = jiff::Timestamp::now().as_millisecond().to_string();
        order["cTime"] = json!(&now_ms);
        order["uTime"] = json!(now_ms);
        Json(response).into_response()
    });

    let empty = get(|| async { Json(json!({"code": "0", "msg": "", "data": []})).into_response() });
    let router = Router::new()
        .route("/api/v5/trade/order", order_detail)
        .route("/api/v5/trade/orders-pending", empty.clone())
        .route("/api/v5/trade/orders-history", regular_history)
        .route("/api/v5/trade/orders-algo-pending", empty.clone())
        .route("/api/v5/trade/orders-algo-history", algo_history)
        .route("/api/v5/trade/fills", empty.clone())
        .route("/api/v5/trade/fills-history", empty.clone())
        .route("/api/v5/account/positions", empty)
        .route(
            "/api/v5/account/balance",
            get(|| async { Json(load_test_data("http_get_account_balance.json")).into_response() }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    addr
}

async fn start_mass_status_recovery_cap_server(detail_query_count: Arc<AtomicUsize>) -> SocketAddr {
    let algo_history = get(
        move |Query(params): Query<HashMap<String, String>>| async move {
            let returns_parents = params
                .get("ordType")
                .is_some_and(|value| value == "trigger")
                && params
                    .get("state")
                    .is_some_and(|value| value == "effective")
                && !params.contains_key("after");

            if !returns_parents {
                return Json(json!({"code": "0", "msg": "", "data": []})).into_response();
            }

            let template = load_test_data("http_get_orders_algo_history.json")["data"][0].clone();
            let now_ms = jiff::Timestamp::now().as_millisecond().to_string();

            let data: Vec<_> = (0..101)
                .map(|index| {
                    let mut order = template.clone();
                    let child_order_id = format!("mass-cap-child-{index}");
                    order["actualPx"] = json!("850.00");
                    order["actualSide"] = json!("buy");
                    order["actualSz"] = json!("1");
                    order["algoClOrdId"] = json!(format!("OMASSCAP{index}"));
                    order["algoId"] = json!(format!("mass-cap-parent-{index}"));
                    order["clOrdId"] = json!("");
                    order["instId"] = json!("ETH-USDT-SWAP");
                    order["instType"] = json!("SWAP");
                    order["ordId"] = json!(&child_order_id);
                    order["ordIdList"] = json!([child_order_id]);
                    order["ordPx"] = json!("850.00");
                    order["posSide"] = json!("net");
                    order["side"] = json!("buy");
                    order["sz"] = json!("1");
                    order["tdMode"] = json!("cross");
                    order["triggerPx"] = json!("900.00");
                    order["cTime"] = json!(&now_ms);
                    order["triggerTime"] = json!(&now_ms);
                    order["uTime"] = json!(&now_ms);
                    order
                })
                .collect();

            Json(json!({"code": "0", "msg": "", "data": data})).into_response()
        },
    );

    let order_detail = get(move |Query(params): Query<HashMap<String, String>>| {
        let detail_query_count = Arc::clone(&detail_query_count);
        async move {
            detail_query_count.fetch_add(1, Ordering::Relaxed);
            Json(regular_order_detail_response(&params)).into_response()
        }
    });

    let empty = get(|| async { Json(json!({"code": "0", "msg": "", "data": []})).into_response() });
    let router = Router::new()
        .route("/api/v5/trade/order", order_detail)
        .route("/api/v5/trade/orders-pending", empty.clone())
        .route("/api/v5/trade/orders-history", empty.clone())
        .route("/api/v5/trade/orders-algo-pending", empty.clone())
        .route("/api/v5/trade/orders-algo-history", algo_history)
        .route("/api/v5/trade/fills", empty.clone())
        .route("/api/v5/trade/fills-history", empty.clone())
        .route("/api/v5/account/positions", empty)
        .route(
            "/api/v5/account/balance",
            get(|| async { Json(load_test_data("http_get_account_balance.json")).into_response() }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    addr
}

async fn start_live_order_report_server(inst_type: &'static str) -> SocketAddr {
    let router = Router::new()
        .route("/health", get(|| async { Json(json!({"ok": true})) }))
        .route(
            "/api/v5/trade/orders-pending",
            get(move || async move {
                let mut response = load_test_data("http_get_orders_pending.json");
                response["data"][0]["instType"] = json!(inst_type);
                Json(response).into_response()
            }),
        )
        .route(
            "/api/v5/trade/orders-history",
            get(|| async { Json(json!({"code": "0", "msg": "", "data": []})).into_response() }),
        )
        .route(
            "/api/v5/trade/orders-algo-pending",
            get(|| async { Json(json!({"code": "0", "msg": "", "data": []})).into_response() }),
        )
        .route(
            "/api/v5/trade/orders-algo-history",
            get(|| async { Json(json!({"code": "0", "msg": "", "data": []})).into_response() }),
        )
        .route(
            "/api/v5/account/balance",
            get(|| async { Json(load_test_data("http_get_account_balance.json")).into_response() }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    addr
}

#[rstest]
#[tokio::test]
async fn test_in_scope_open_order_cache_miss_fails_report_request() {
    let addr = start_live_order_report_server("SWAP").await;
    let base_url = format!("http://{addr}");

    let (client, _rx, _cache) = create_test_execution_client_configured(&base_url, |config| {
        config.instrument_types = vec![OKXInstrumentType::Swap];
    });

    let cmd = GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        false,
        None,
        None,
        None,
        None,
        None,
        None,
    );

    let error = client
        .generate_order_status_reports(&cmd)
        .await
        .unwrap_err();

    assert!(error.to_string().contains("missing from cache"));
}

#[rstest]
#[tokio::test]
async fn test_margin_only_open_spot_cache_miss_fails_report_request() {
    let addr = start_live_order_report_server("SPOT").await;
    let base_url = format!("http://{addr}");

    let (client, _rx, _cache) = create_test_execution_client_configured(&base_url, |config| {
        config.instrument_types = vec![OKXInstrumentType::Margin];
        config.margin_mode = Some(OKXMarginMode::Cross);
        config.use_spot_margin = true;
    });

    let cmd = GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        false,
        None,
        None,
        None,
        None,
        None,
        None,
    );

    let error = client
        .generate_order_status_reports(&cmd)
        .await
        .unwrap_err();

    assert!(error.to_string().contains("missing from cache"));
}

async fn start_stale_pending_order_report_server() -> SocketAddr {
    let router = Router::new()
        .route("/health", get(|| async { Json(json!({"ok": true})) }))
        .route(
            "/api/v5/trade/orders-pending",
            get(|| async move {
                let mut response = load_test_data("http_get_orders_pending.json");
                response["data"][0]["uTime"] = json!("1600000000000");
                Json(response).into_response()
            }),
        )
        .route(
            "/api/v5/trade/orders-history",
            get(|| async move {
                // Closed history outside the report window must stay excluded.
                let mut response = load_test_data("http_get_orders_pending.json");
                response["data"][0]["uTime"] = json!("1600000000000");
                response["data"][0]["cTime"] = json!("1600000000000");
                response["data"][0]["state"] = json!("canceled");
                response["data"][0]["ordId"] = json!("9999999999999999999");
                response["data"][0]["clOrdId"] = json!("Ostaleclosedhistory0");
                Json(response).into_response()
            }),
        )
        .route(
            "/api/v5/trade/orders-algo-pending",
            get(|| async {
                Json(load_test_data("http_get_orders_algo_pending.json")).into_response()
            }),
        )
        .route(
            "/api/v5/trade/orders-algo-history",
            get(|| async {
                Json(load_test_data("http_get_orders_algo_history.json")).into_response()
            }),
        )
        .route(
            "/api/v5/account/balance",
            get(|| async { Json(load_test_data("http_get_account_balance.json")).into_response() }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    addr
}

#[rstest]
#[case::types(false)]
#[case::families(true)]
#[tokio::test]
async fn test_bootstrap_waits_for_every_scope(#[case] families: bool) {
    let mut server = BootstrapServer::start().await;
    let (mut client, mut rx, cache) = server.client(families);
    assert!(!client.is_connected());
    let mut connect = Box::pin(client.connect());
    for scope in 0..2 {
        let request = server.next_request(&mut connect).await;
        assert_eq!(request.params, bootstrap_scope(families, scope));
        assert_eq!(server.ws.opened.load(Ordering::Relaxed), 0);
        assert!(rx.try_recv().is_err());
        assert!(futures_util::poll!(&mut connect).is_pending());
        request.respond(bootstrap_response(families, scope));
    }

    finish_bootstrap_connect(connect, &mut rx, &cache)
        .await
        .unwrap();
    assert!(client.is_connected());
    assert_eq!(server.ws.opened.load(Ordering::Relaxed), 2);
    assert!(server.requests.try_recv().is_err());
    assert_bootstrap_reports(&client, families).await;
    server.assert_order_events(&mut rx, &cache, families).await;
    client.disconnect().await.unwrap();
    server.assert_closed().await;
}

#[rstest]
#[case::empty_type(false, 0, false)]
#[case::empty_second_type(false, 1, false)]
#[case::empty_family(true, 0, false)]
#[case::empty_second_family(true, 1, false)]
#[case::request_failure(false, 0, true)]
#[case::family_request_failure(true, 1, true)]
#[tokio::test]
async fn test_bootstrap_failure_retries_all_scopes(
    #[case] families: bool,
    #[case] failed_scope: usize,
    #[case] request_failure: bool,
) {
    let mut server = BootstrapServer::start().await;
    let (mut client, mut rx, cache) = server.client(families);
    let mut connect = Box::pin(client.connect());
    for scope in 0..=failed_scope {
        let request = server.next_request(&mut connect).await;
        assert_eq!(request.params, bootstrap_scope(families, scope));

        if scope == failed_scope {
            request.respond(if request_failure {
                StatusCode::BAD_REQUEST.into_response()
            } else {
                Json(json!({"code": "0", "msg": "", "data": []})).into_response()
            });
        } else {
            request.respond(bootstrap_response(families, scope));
        }
    }

    // Complete unexpected requests so a missing rejection cannot stall the assertion
    let error = loop {
        tokio::select! {
            result = &mut connect => break result.unwrap_err(),
            request = server.requests.recv() => {
                request.unwrap().respond(bootstrap_response(families, 1));
            }
            event = rx.recv() => {
                let ExecutionEvent::Account(state) =
                    event.expect("execution event channel closed during bootstrap")
                else {
                    panic!("unexpected bootstrap event");
                };
                cache
                    .borrow_mut()
                    .add_account(AccountAny::Margin(MarginAccount::new(state, true)))
                    .unwrap();
            }
        }
    };

    drop(connect);
    let scope = bootstrap_scope(families, failed_scope);

    let instrument_type = if families || failed_scope == 0 {
        "Swap"
    } else {
        "Spot"
    };

    let context = scope.get("instFamily").map_or_else(
        || instrument_type.to_string(),
        |family| format!("{instrument_type} family {family}"),
    );

    let expected = if request_failure {
        format!("failed to request OKX instruments for {context}")
    } else {
        format!("No usable instruments for {context}, cannot initialize execution client")
    };

    assert_eq!(error.to_string(), expected);
    assert!(!client.is_connected());
    assert_eq!(server.ws.opened.load(Ordering::Relaxed), 0);
    assert!(rx.try_recv().is_err());

    let mut connect = Box::pin(client.connect());
    for scope in 0..2 {
        let request = server.next_request(&mut connect).await;
        assert_eq!(request.params, bootstrap_scope(families, scope));
        request.respond(bootstrap_response(families, scope));
    }

    finish_bootstrap_connect(connect, &mut rx, &cache)
        .await
        .unwrap();
    assert!(client.is_connected());
    assert_bootstrap_reports(&client, families).await;
    server.assert_order_events(&mut rx, &cache, families).await;
    client.disconnect().await.unwrap();
    server.assert_closed().await;
}

#[rstest]
#[case::empty(false)]
#[case::preopen(true)]
#[tokio::test]
async fn test_bootstrap_wholly_empty_scope_stays_disconnected(#[case] preopen: bool) {
    let mut server = BootstrapServer::start().await;

    let (mut client, mut rx, _) =
        create_test_execution_client_configured(&format!("http://{}", server.addr), |config| {
            config.instrument_types = vec![OKXInstrumentType::Swap];
            config.max_retries = 0;
        });

    let mut connect = Box::pin(client.connect());
    let request = server.next_request(&mut connect).await;
    assert_eq!(request.params, bootstrap_scope(false, 0));
    let mut response = load_test_data("http_get_instruments_swap.json");
    if preopen {
        for instrument in response["data"].as_array_mut().unwrap() {
            instrument["state"] = json!("preopen");
        }
    } else {
        response["data"] = json!([]);
    }

    request.respond(Json(response).into_response());
    let error = connect.await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "No usable instruments for Swap, cannot initialize execution client"
    );
    assert!(!client.is_connected());
    assert_eq!(server.ws.opened.load(Ordering::Relaxed), 0);
    assert!(rx.try_recv().is_err());
}

#[rstest]
#[case::cancel(false)]
#[case::stop_restart(true)]
#[tokio::test]
async fn test_bootstrap_cancel_discards_late_response(#[case] restart: bool) {
    let mut server = BootstrapServer::start().await;
    let (mut client, mut rx, cache) = server.client(true);
    let mut connect = Box::pin(client.connect());
    let first = server.next_request(&mut connect).await;
    first.respond(bootstrap_response(true, 0));
    let mut stale = server.next_request(&mut connect).await;
    assert_eq!(stale.params, bootstrap_scope(true, 1));
    drop(connect);
    assert!(!client.is_connected());

    if restart {
        client.stop().unwrap();
        client.start().unwrap();
    }

    let mut connect = Box::pin(client.connect());
    let renewed = server.next_request(&mut connect).await;
    assert_eq!(renewed.params, bootstrap_scope(true, 0));
    tokio::time::timeout(Duration::from_secs(5), stale.response.closed())
        .await
        .expect("cancelled bootstrap response channel remained open");
    assert!(stale.response.send(bootstrap_response(true, 1)).is_err());
    assert!(futures_util::poll!(&mut connect).is_pending());
    assert_eq!(server.ws.opened.load(Ordering::Relaxed), 0);
    assert!(rx.try_recv().is_err());
    renewed.respond(bootstrap_response(true, 0));
    let last = server.next_request(&mut connect).await;
    assert_eq!(last.params, bootstrap_scope(true, 1));
    last.respond(bootstrap_response(true, 1));
    finish_bootstrap_connect(connect, &mut rx, &cache)
        .await
        .unwrap();
    assert!(client.is_connected());
    assert_bootstrap_reports(&client, true).await;
    server.assert_order_events(&mut rx, &cache, true).await;
    client.disconnect().await.unwrap();
    server.assert_closed().await;
}

#[rstest]
#[tokio::test]
async fn test_filtered_bootstrap_prepares_active_instrument_before_streams() {
    let mut server = BootstrapServer::start().await;

    let (mut client, mut rx, cache) =
        create_test_execution_client_configured(&format!("http://{}", server.addr), |config| {
            config.instrument_types = vec![OKXInstrumentType::Swap];
            config.instrument_families = Some(vec!["ETH-USDT".to_string()]);
            config.base_url_ws_private = Some(format!("ws://{}/ws/v5/private", server.addr));
            config.base_url_ws_business = Some(format!("ws://{}/ws/v5/business", server.addr));
            config.max_retries = 0;
        });

    client.start().unwrap();
    let mut connect = Box::pin(client.connect());
    let selected = server.next_request(&mut connect).await;
    assert_eq!(
        selected.params,
        HashMap::from([
            ("instType".to_string(), "SWAP".to_string()),
            ("instFamily".to_string(), "ETH-USDT".to_string())
        ])
    );
    selected.respond(bootstrap_response(true, 1));
    let recovered = server.next_request(&mut connect).await;
    assert_eq!(
        recovered.params,
        HashMap::from([
            ("instType".to_string(), "SWAP".to_string()),
            ("instId".to_string(), "BTC-USDT-SWAP".to_string())
        ])
    );
    assert_eq!(server.ws.opened.load(Ordering::Relaxed), 0);
    recovered.respond(bootstrap_response(true, 0));
    finish_bootstrap_connect(connect, &mut rx, &cache)
        .await
        .unwrap();

    server.assert_order_events(&mut rx, &cache, true).await;

    assert!(client.is_connected());
    assert!(server.requests.try_recv().is_err());
    client.disconnect().await.unwrap();
    server.assert_closed().await;
}

#[rstest]
#[tokio::test]
async fn test_filtered_stream_registers_metadata_before_replaying_orders_and_fills() {
    let mut server = BootstrapServer::start_with_active_orders(false).await;
    let (mut client, mut rx, cache) = server.connect_filtered().await;
    let target = InstrumentId::from("BTC-USDT-SWAP.OKX");
    let mut orders = external_stream_order("BTC-USDT-SWAP", "live");
    orders["data"][0]["ordId"] = json!("stream-first");
    let mut second = orders["data"][0].clone();
    second["ordId"] = json!("stream-second");
    orders["data"].as_array_mut().unwrap().push(second);
    server.ws.messages.as_ref().unwrap().send(orders).unwrap();
    let request = tokio::time::timeout(Duration::from_secs(5), server.requests.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        request.params,
        HashMap::from([
            ("instType".into(), "SWAP".into()),
            ("instId".into(), "BTC-USDT-SWAP".into())
        ])
    );
    assert!(rx.try_recv().is_err());
    assert!(cache.borrow().instrument(&target).is_none());

    server
        .ws
        .messages
        .as_ref()
        .unwrap()
        .send(external_stream_order("ETH-USDT-SWAP", "live"))
        .unwrap();
    let mut data_events = server.data_events.lock().await;

    let DataEvent::Data(Data::Instrument(unrelated)) =
        tokio::time::timeout(Duration::from_secs(5), data_events.recv())
            .await
            .unwrap()
            .unwrap()
    else {
        panic!("expected unrelated metadata");
    };

    assert_eq!(unrelated.id(), InstrumentId::from("ETH-USDT-SWAP.OKX"));
    register_stream_definition(&cache, &unrelated);

    for _ in 0..2 {
        let ExecutionEvent::Report(CommonExecutionReport::Order(report)) =
            tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .unwrap()
                .unwrap()
        else {
            panic!("expected unrelated report");
        };

        assert_eq!(report.instrument_id, unrelated.id());
    }

    request.respond(bootstrap_response(true, 0));

    let DataEvent::Data(Data::Instrument(recovered)) =
        tokio::time::timeout(Duration::from_secs(5), data_events.recv())
            .await
            .unwrap()
            .unwrap()
    else {
        panic!("expected recovered metadata");
    };

    assert_eq!(recovered.id(), target);
    assert!(cache.borrow().instrument(&target).is_none());
    let mut wrong = recovered.clone();

    let InstrumentAny::CryptoPerpetual(definition) = &mut *wrong else {
        panic!("expected perpetual definition");
    };

    definition.price_increment = Price::from("0.2");
    register_stream_definition(&cache, &wrong);
    server
        .ws
        .messages
        .as_ref()
        .unwrap()
        .send(external_stream_order("ETH-USDT-SWAP", "live"))
        .unwrap();

    for _ in 0..2 {
        let ExecutionEvent::Report(CommonExecutionReport::Order(report)) =
            tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .unwrap()
                .unwrap()
        else {
            panic!("expected unrelated report while registration is withheld");
        };

        assert_eq!(report.instrument_id, unrelated.id());
    }

    let mut fill = external_stream_order("BTC-USDT-SWAP", "filled");
    fill["data"][0]["ordId"] = json!("stream-first");
    server
        .ws
        .messages
        .as_ref()
        .unwrap()
        .send(fill.clone())
        .unwrap();
    server.ws.messages.as_ref().unwrap().send(fill).unwrap();
    register_stream_definition(&cache, &recovered);
    let mut order_ids = Vec::new();
    let mut fills = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        while order_ids.len() < 4 || fills.is_empty() {
            assert_eq!(
                serde_json::to_value(cache.borrow().instrument(&target).unwrap()).unwrap(),
                serde_json::to_value(&*recovered).unwrap()
            );

            match rx.recv().await.unwrap() {
                ExecutionEvent::Report(CommonExecutionReport::Order(report)) => {
                    assert_eq!(report.instrument_id, target);
                    assert_eq!(report.order_status, OrderStatus::Accepted);
                    order_ids.push(report.venue_order_id.to_string());
                }
                ExecutionEvent::Report(CommonExecutionReport::OrderWithFills(order, reports)) => {
                    assert_eq!(order.instrument_id, target);
                    assert_eq!(order.order_status, OrderStatus::Filled);
                    order_ids.push(order.venue_order_id.to_string());
                    assert_eq!(reports.len(), 1);
                    let report = &reports[0];
                    assert_eq!(report.instrument_id, target);
                    assert_eq!(report.trade_id, TradeId::from("stream-fill-17"));
                    assert_eq!(report.last_qty, Quantity::from("1"));
                    fills.push(report.clone());
                }
                event => panic!("unexpected recovered event: {event:?}"),
            }
        }
    })
    .await
    .unwrap();

    server
        .ws
        .messages
        .as_ref()
        .unwrap()
        .send(external_stream_order("ETH-USDT-SWAP", "live"))
        .unwrap();
    let mut controls = 0;
    tokio::time::timeout(Duration::from_secs(5), async {
        while controls < 2 {
            match rx.recv().await.unwrap() {
                ExecutionEvent::Report(CommonExecutionReport::Order(report))
                    if report.instrument_id == unrelated.id() =>
                {
                    controls += 1;
                }
                ExecutionEvent::Report(CommonExecutionReport::Fill(report)) => fills.push(*report),
                event => panic!("unexpected duplicate-stream outcome: {event:?}"),
            }
        }
    })
    .await
    .unwrap();

    client.disconnect().await.unwrap();
    assert!(rx.try_recv().is_err());
    assert_eq!(
        order_ids,
        [
            "stream-first",
            "stream-second",
            "stream-first",
            "stream-second",
            "stream-first"
        ]
    );
    assert_eq!(fills.len(), 1);
    assert!(server.requests.try_recv().is_err());
    server.assert_closed().await;
}

#[rstest]
#[case::positions("positions", false, false)]
#[case::cached_positions("positions", true, false)]
#[case::superseded_positions("positions", false, true)]
#[case::algo("algo", false, false)]
#[case::spread("spread", false, false)]
#[tokio::test]
async fn test_filtered_stream_recovers_other_instrument_messages(
    #[case] kind: &str,
    #[case] cached: bool,
    #[case] superseded: bool,
) {
    let mut server = BootstrapServer::start_with_active_orders(false).await;
    let endpoint = MessagingSwitchboard::data_engine_process();

    if superseded {
        msgbus::register_any(
            endpoint,
            ShareableMessageHandler::from_typed(msgbus::send_response_envelope),
        );
    }

    let (mut client, mut rx, cache) = server.connect_filtered_with_spreads(kind == "spread").await;

    let mut message = match kind {
        "positions" => {
            json!({"arg":{"channel":"positions","instType":"SWAP"},"data":load_test_data("http_get_positions.json")["data"]})
        }
        "algo" => {
            let mut frame = load_test_data("ws_orders_algo.json");
            frame["data"].as_array_mut().unwrap().truncate(1);
            frame["data"][0]["sz"] = json!("1");
            frame
        }
        "spread" => {
            let mut frame = load_test_data("ws_sprd_orders.json");
            frame["data"][0]["sprdId"] = json!("ETH-USD-SWAP_ETH-USD-231229");
            frame["data"][0]["sz"] = json!("10");
            frame
        }
        _ => unreachable!(),
    };

    if kind == "algo" {
        message["data"][0]["instId"] = json!("BTC-USDT-SWAP");
    }

    let target = InstrumentId::from(if kind == "spread" {
        "ETH-USD-SWAP_ETH-USD-231229.OKX"
    } else {
        "BTC-USDT-SWAP.OKX"
    });

    if cached {
        let response = load_test_data("http_get_instruments_swap.json");
        let mut raw: OKXInstrument = serde_json::from_value(
            response["data"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["instId"] == "BTC-USDT-SWAP")
                .unwrap()
                .clone(),
        )
        .unwrap();
        raw.inst_id_code = None;
        let instrument = parse_instrument_any(&raw, None, None, UnixNanos::default())
            .unwrap()
            .unwrap();
        client.on_instrument(instrument.clone());
        register_stream_definition(&cache, &instrument);
    }

    server.ws.messages.as_ref().unwrap().send(message).unwrap();
    let request = tokio::time::timeout(Duration::from_secs(5), server.requests.recv())
        .await
        .unwrap()
        .unwrap();

    if kind == "spread" {
        assert_eq!(
            request.params,
            HashMap::from([("sprdId".into(), "ETH-USD-SWAP_ETH-USD-231229".into())])
        );
        let mut response = load_test_data("http_get_spreads.json");
        response["data"].as_array_mut().unwrap().truncate(1);
        request.respond(Json(response).into_response());
    } else {
        request.respond(bootstrap_response(true, 0));
    }

    let mut data = server.data_events.lock().await;

    let DataEvent::Data(Data::Instrument(instrument)) =
        tokio::time::timeout(Duration::from_secs(5), data.recv())
            .await
            .unwrap()
            .unwrap()
    else {
        panic!("expected instrument registration");
    };

    assert_eq!(instrument.id(), target);
    assert!(rx.try_recv().is_err());
    let mut accepted = *instrument;
    if superseded {
        let InstrumentAny::CryptoPerpetual(definition) = &mut accepted else {
            panic!("expected swap instrument");
        };

        definition.ts_init = UnixNanos::from(definition.ts_init.as_u64() + 1);
        definition.price_precision = 2;
        definition.price_increment = Price::from("0.05");
        cache.borrow_mut().add_instrument(accepted.clone()).unwrap();

        let completion = tokio::time::timeout(Duration::from_secs(5), data.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(&completion, DataEvent::ResponseEnvelope(response)
            if response.completed() && response.response().is_none()));
        AsyncRunner::handle_data_event(completion);
    } else {
        register_stream_definition(&cache, &accepted);
    }

    for _ in 0..2 {
        let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();

        match event {
            ExecutionEvent::Report(CommonExecutionReport::Position(report))
                if kind == "positions" =>
            {
                assert_eq!(report.instrument_id, target);
                assert_eq!(report.quantity, Quantity::from("0.5"));
                assert_eq!(report.position_side, PositionSide::Long);
            }
            ExecutionEvent::Report(CommonExecutionReport::Order(report)) => {
                assert_eq!(report.instrument_id, target);
                assert_eq!(report.order_status, OrderStatus::Accepted);
                assert_eq!(
                    report.quantity,
                    Quantity::from(if kind == "spread" { "10" } else { "1" })
                );
            }
            event => panic!("unexpected stream report: {event:?}"),
        }

        assert_eq!(
            serde_json::to_value(cache.borrow().instrument(&target).unwrap()).unwrap(),
            serde_json::to_value(&accepted).unwrap()
        );
    }

    client.disconnect().await.unwrap();

    if superseded {
        msgbus::deregister_any(endpoint);
    }

    assert!(server.requests.try_recv().is_err());
    server.assert_closed().await;
}

#[rstest]
#[tokio::test]
async fn test_filtered_stream_recovery_failure_disconnects_client() {
    let mut server = BootstrapServer::start_with_active_orders(false).await;
    let (mut client, mut rx, _cache) = server.connect_filtered().await;
    server
        .ws
        .messages
        .as_ref()
        .unwrap()
        .send(external_stream_order("BTC-USDT-SWAP", "live"))
        .unwrap();
    let request = tokio::time::timeout(Duration::from_secs(5), server.requests.recv())
        .await
        .unwrap()
        .unwrap();
    request.respond(
        (
            StatusCode::BAD_REQUEST,
            Json(json!({"code":"51000","msg":"invalid instrument","data":[]})),
        )
            .into_response(),
    );
    wait_until_async(|| async { !client.is_connected() }, Duration::from_secs(5)).await;
    assert!(rx.try_recv().is_err());
    let error = client.disconnect().await.unwrap_err();
    assert!(
        error.to_string().contains(
            "required instrument BTC-USDT-SWAP.OKX could not be recovered and registered"
        )
    );
    server.assert_closed().await;
}

#[rstest]
#[case::empty("")]
#[case::blank(" \t")]
#[tokio::test]
async fn test_filtered_stream_invalid_symbol_disconnects_client(#[case] symbol: &str) {
    let mut server = BootstrapServer::start_with_active_orders(false).await;
    let (mut client, mut events, _cache) = server.connect_filtered().await;
    server
        .ws
        .messages
        .as_ref()
        .unwrap()
        .send(external_stream_order(symbol, "live"))
        .unwrap();
    wait_until_async(|| async { !client.is_connected() }, Duration::from_secs(5)).await;
    let error = client.disconnect().await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("invalid execution instrument symbol")
    );
    assert!(server.requests.try_recv().is_err());
    assert!(server.data_events.lock().await.try_recv().is_err());
    assert!(events.try_recv().is_err());
    server.assert_closed().await;
}

#[rstest]
#[case::lookup(false)]
#[case::registration(true)]
#[tokio::test]
async fn test_filtered_stream_shutdown_reports_incomplete_recovery(#[case] registration: bool) {
    let mut server = BootstrapServer::start_with_active_orders(false).await;
    let (mut client, mut rx, cache) = server.connect_filtered().await;
    server
        .ws
        .messages
        .as_ref()
        .unwrap()
        .send(external_stream_order("BTC-USDT-SWAP", "live"))
        .unwrap();
    let request = tokio::time::timeout(Duration::from_secs(5), server.requests.recv())
        .await
        .unwrap()
        .unwrap();

    let pending = if registration {
        request.respond(bootstrap_response(true, 0));
        let mut data = server.data_events.lock().await;

        let DataEvent::Data(Data::Instrument(instrument)) =
            tokio::time::timeout(Duration::from_secs(5), data.recv())
                .await
                .unwrap()
                .unwrap()
        else {
            panic!("expected pending registration");
        };

        Some(instrument)
    } else {
        None
    };

    let error = client.disconnect().await.unwrap_err();
    assert!(error.to_string().contains("incomplete stream recovery"));

    if let Some(instrument) = pending {
        register_stream_definition(&cache, &instrument);
    }

    assert!(!client.is_connected());
    assert!(rx.try_recv().is_err());
    server.assert_closed().await;
}

#[rstest]
#[case::reconnect_lookup(false, false)]
#[case::reconnect_registration(false, true)]
#[case::restart_lookup(true, false)]
#[case::restart_registration(true, true)]
#[tokio::test]
async fn test_filtered_stream_session_transition_preserves_generation(
    #[case] restart: bool,
    #[case] registration: bool,
) {
    let mut server = BootstrapServer::start_with_active_orders(false).await;
    let (mut client, mut rx, cache) = server.connect_filtered().await;
    let messages = server.ws.messages.as_ref().unwrap().clone();
    let mut old = external_stream_order("BTC-USDT-SWAP", "live");
    old["data"][0]["ordId"] = json!("old-generation");
    messages.send(old).unwrap();
    let mut request = tokio::time::timeout(Duration::from_secs(5), server.requests.recv())
        .await
        .unwrap()
        .unwrap();
    let mut metadata = None;

    if registration {
        request.respond(bootstrap_response(true, 0));
        let mut data = server.data_events.lock().await;

        let DataEvent::Data(Data::Instrument(instrument)) =
            tokio::time::timeout(Duration::from_secs(5), data.recv())
                .await
                .unwrap()
                .unwrap()
        else {
            panic!("expected metadata registration");
        };

        metadata = Some(instrument);
    } else if restart {
        client.stop().unwrap();
        assert!(
            client
                .disconnect()
                .await
                .unwrap_err()
                .to_string()
                .contains("incomplete stream recovery")
        );
        tokio::time::timeout(Duration::from_secs(5), request.response.closed())
            .await
            .unwrap();
        assert!(request.response.send(bootstrap_response(true, 0)).is_err());
    } else {
        request.respond(bootstrap_response(true, 0));
    }

    if restart {
        if registration {
            client.stop().unwrap();
            assert!(
                client
                    .disconnect()
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("incomplete stream recovery")
            );
        }

        client.start().unwrap();
        finish_bootstrap_connect(Box::pin(client.connect()), &mut rx, &cache)
            .await
            .unwrap();
    } else {
        messages.send(Value::Null).unwrap();
        wait_until_async(
            || async { server.ws.opened.load(Ordering::Relaxed) == 4 },
            Duration::from_secs(10),
        )
        .await;
    }

    let mut fresh = external_stream_order("BTC-USDT-SWAP", "live");
    fresh["data"][0]["ordId"] = json!("current-generation");
    messages.send(fresh).unwrap();

    if restart && !registration {
        tokio::time::timeout(Duration::from_secs(5), server.requests.recv())
            .await
            .unwrap()
            .unwrap()
            .respond(bootstrap_response(true, 0));
    }

    if let Some(instrument) = metadata {
        register_stream_definition(&cache, &instrument);
    }

    let mut old_reports = 0;
    let mut new_reports = 0;
    let mut data = server.data_events.lock().await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while new_reports < 2 {
            tokio::select! {
                event = rx.recv() => {
                    let event = event.unwrap();
                    if let ExecutionEvent::Account(account) = &event {
                        assert_eq!(account.account_id, AccountId::from("OKX-001"));
                        continue;
                    }
                    let ExecutionEvent::Report(CommonExecutionReport::Order(report)) = event
                    else { panic!("expected order report: {event:?}"); };
                    assert_eq!(report.instrument_id, InstrumentId::from("BTC-USDT-SWAP.OKX"));
                    match report.venue_order_id.as_str() {
                        "old-generation" => old_reports += 1,
                        "current-generation" => new_reports += 1,
                        id => panic!("unexpected venue order {id}"),
                    }
                }
                event = data.recv() => {
                    let DataEvent::Data(Data::Instrument(instrument)) = event.unwrap()
                    else { panic!("expected metadata registration"); };
                    register_stream_definition(&cache, &instrument);
                }
            }
        }
    })
    .await
    .unwrap();

    assert_eq!(new_reports, 2);

    if restart {
        assert_eq!(old_reports, 0);
    } else {
        assert!(old_reports >= 1);
    }

    assert!(client.is_connected());
    client.disconnect().await.unwrap();
    wait_until_async(
        || async { server.ws.closed.load(Ordering::Relaxed) == 4 },
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(server.ws.opened.load(Ordering::Relaxed), 4);
    assert_eq!(server.ws.closed.load(Ordering::Relaxed), 4);
}

fn external_stream_order(symbol: &str, status: &str) -> Value {
    let mut message = load_test_data("ws_orders.json");
    let row = &mut message["data"][0];
    row["instId"] = json!(symbol);
    row["state"] = json!(status);
    row["clOrdId"] = json!("");
    row["ordType"] = json!("limit");
    row["px"] = json!("103698.9");
    row["sz"] = json!("1");
    row["accFillSz"] = json!(if status == "filled" { "1" } else { "0" });
    row["fillSz"] = row["accFillSz"].clone();
    row["tradeId"] = json!(if status == "filled" {
        "stream-fill-17"
    } else {
        ""
    });
    message
}

fn register_stream_definition(cache: &Rc<RefCell<Cache>>, instrument: &InstrumentAny) {
    cache
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();
    let topic = nautilus_common::msgbus::switchboard::get_instrument_topic(instrument.id());
    msgbus::publish_instrument(topic, instrument);
}

#[rstest]
#[case::whole_type(false)]
#[case::family(true)]
#[tokio::test]
async fn test_bootstrap_rejects_scope_without_selected_contract_type(#[case] family: bool) {
    let mut server = BootstrapServer::start().await;

    let (mut client, _rx, _cache) =
        create_test_execution_client_configured(&format!("http://{}", server.addr), |config| {
            config.instrument_types = vec![OKXInstrumentType::Swap];
            config.contract_types = Some(vec![OKXContractType::Inverse]);
            config.instrument_families = family.then(|| vec!["BTC-USDT".to_string()]);
            config.base_url_ws_private = Some(format!("ws://{}/ws/v5/private", server.addr));
            config.base_url_ws_business = Some(format!("ws://{}/ws/v5/business", server.addr));
            config.max_retries = 0;
        });

    let mut connect = Box::pin(client.connect());
    let request = server.next_request(&mut connect).await;
    assert_eq!(
        request.params.get("instType").map(String::as_str),
        Some("SWAP")
    );
    assert_eq!(
        request.params.get("instFamily").map(String::as_str),
        family.then_some("BTC-USDT")
    );
    request.respond(bootstrap_response(true, 0));
    let error = tokio::time::timeout(Duration::from_secs(1), connect)
        .await
        .unwrap()
        .unwrap_err();
    assert!(error.to_string().contains("No usable instruments for Swap"));
    assert_eq!(server.ws.opened.load(Ordering::Relaxed), 0);
    assert!(!client.is_connected());
}

#[rstest]
#[case::default(vec![], false, vec![])]
#[case::spot(vec![OKXInstrumentType::Spot], false, vec![])]
#[case::spot_margin(vec![OKXInstrumentType::Spot], true, vec!["MARGIN"])]
#[case::margin(vec![OKXInstrumentType::Margin], false, vec!["MARGIN"])]
#[case::swap(vec![OKXInstrumentType::Swap], false, vec!["SWAP"])]
#[case::futures(vec![OKXInstrumentType::Futures], false, vec!["FUTURES"])]
#[case::option(vec![OKXInstrumentType::Option], false, vec!["OPTION"])]
#[case::mixed(
    vec![OKXInstrumentType::Spot, OKXInstrumentType::Margin, OKXInstrumentType::Swap, OKXInstrumentType::Futures],
    true,
    vec!["MARGIN", "SWAP", "FUTURES"],
)]
#[tokio::test]
async fn test_connect_subscribes_position_channels(
    #[case] instrument_types: Vec<OKXInstrumentType>,
    #[case] use_spot_margin: bool,
    #[case] expected_types: Vec<&str>,
) {
    let mut server = BootstrapServer::start_with_active_orders(false).await;

    let (mut client, mut rx, cache) =
        create_test_execution_client_configured(&format!("http://{}", server.addr), |config| {
            config.instrument_types = instrument_types.clone();
            config.use_spot_margin = use_spot_margin;
            if instrument_types.contains(&OKXInstrumentType::Option) {
                config.instrument_families = Some(vec!["BTC-USD".into()]);
            }

            config.base_url_ws_private = Some(format!("ws://{}/ws/v5/private", server.addr));
            config.base_url_ws_business = Some(format!("ws://{}/ws/v5/business", server.addr));
            config.max_retries = 0;
        });

    client.start().unwrap();
    let mut connect = Box::pin(client.connect());
    for _ in 0..instrument_types.len().max(1) {
        let request = server.next_request(&mut connect).await;
        let fixture = match request.params["instType"].as_str() {
            "SPOT" | "MARGIN" => "http_get_instruments_spot.json",
            "SWAP" => "http_get_instruments_swap.json",
            "FUTURES" => "http_get_instruments_futures.json",
            "OPTION" => "http_get_instruments_option.json",
            other => panic!("Unexpected instrument type: {other}"),
        };

        request.respond(Json(load_test_data(fixture)).into_response());
    }

    finish_bootstrap_connect(connect, &mut rx, &cache)
        .await
        .unwrap();
    client.disconnect().await.unwrap();
    server.assert_closed().await;

    let subscriptions = server.ws.subscriptions.lock().await;

    let actual: Vec<_> = subscriptions
        .iter()
        .flat_map(|(path, request)| {
            request["args"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|arg| {
                    (arg["channel"] == "positions").then_some((path.as_str(), arg.clone()))
                })
        })
        .collect();

    let expected: Vec<_> = expected_types
        .iter()
        .map(|inst_type| {
            (
                "/ws/v5/private",
                json!({
                    "channel":"positions",
                    "instType":inst_type,
                    "extraParams":json!({"updateInterval":"0"}).to_string(),
                }),
            )
        })
        .collect();

    assert_eq!(actual, expected);
}

#[rstest]
#[tokio::test]
async fn test_initial_position_snapshot_recovers_in_batches_without_blocking_connect() {
    let mut server = BootstrapServer::start_with_active_orders(false).await;
    let mut definitions = load_test_data("http_get_instruments_swap.json");
    let template = definitions["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["instId"] == "BTC-USDT-SWAP")
        .unwrap()
        .clone();
    let ready_definition = definitions["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["instId"] == "ETH-USDT-SWAP")
        .unwrap()
        .clone();
    let symbols: Vec<_> = (0..66)
        .map(|index| format!("ASSET{index}-USDT-SWAP"))
        .collect();

    let instruments: Vec<_> = symbols
        .iter()
        .enumerate()
        .map(|(index, symbol)| {
            let mut row = template.clone();
            row["instId"] = json!(symbol);
            row["instFamily"] = json!(format!("ASSET{index}-USDT"));
            row["instIdCode"] = json!(20_000 + index);
            row
        })
        .chain(std::iter::once(ready_definition))
        .collect();

    definitions["data"] = json!(instruments);

    let mut snapshot = load_test_data("ws_positions.json");
    let position = snapshot["data"][0].clone();
    let rows: Vec<_> = symbols[..65]
        .iter()
        .enumerate()
        .map(|(index, symbol)| {
            let mut row = position.clone();
            row["instId"] = json!(symbol);
            row["posSide"] = json!("net");
            row["pos"] = json!((index + 1).to_string());
            row
        })
        .collect();

    snapshot["data"] = json!(rows);
    let mut updated = snapshot.clone();
    updated["data"] = json!([snapshot["data"][64].clone()]);
    updated["data"][0]["pos"] = json!("100");
    let mut frames = vec![snapshot];

    for (symbol, order_id) in [(&symbols[65], "1000001"), (&symbols[64], "1000002")] {
        let mut order = external_stream_order(symbol, "live");
        order["data"][0]["ordId"] = json!(order_id);
        frames.push(order);
    }

    frames.push(updated);
    let mut ready_order = external_stream_order("ETH-USDT-SWAP", "live");
    ready_order["data"][0]["ordId"] = json!("1000003");
    frames.push(ready_order);
    *server.ws.startup_messages.lock().await = frames;

    let (mut client, mut events, cache) =
        create_test_execution_client_configured(&format!("http://{}", server.addr), |config| {
            config.instrument_types = vec![OKXInstrumentType::Swap];
            config.base_url_ws_private = Some(format!("ws://{}/ws/v5/private", server.addr));
            config.base_url_ws_business = Some(format!("ws://{}/ws/v5/business", server.addr));
            config.max_retries = 0;
        });

    let ready_id = InstrumentId::from("ETH-USDT-SWAP.OKX");
    cache
        .borrow_mut()
        .add_instrument(swap_instrument("ETH-USDT-SWAP"))
        .unwrap();
    client.start().unwrap();
    let mut connect = Box::pin(client.connect());
    server
        .next_request(&mut connect)
        .await
        .respond(Json(definitions).into_response());
    let mut data = server.data_events.lock().await;
    let mut registrations = Vec::new();
    let mut account = None;
    let mut orders = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        while registrations.len() < 64 || account.is_none() || orders.is_empty() {
            tokio::select! {
                result = &mut connect => panic!("connect completed before registration barrier: {result:?}"),
                event = data.recv() => {
                    let DataEvent::Data(Data::Instrument(instrument)) = event.unwrap() else {
                        panic!("expected instrument registration");
                    };
                    registrations.push(instrument);
                }
                event = events.recv() => match event.unwrap() {
                    ExecutionEvent::Account(state) => account = Some(state),
                    ExecutionEvent::Report(CommonExecutionReport::Order(report)) => {
                        assert_eq!(report.instrument_id, ready_id);
                        orders.push(report.instrument_id);
                    }
                    other => panic!("report emitted before instrument registration: {other:?}"),
                }
            }
        }
    }).await.expect("snapshot stalled before connect could finish");

    assert!(events.try_recv().is_err());
    let account = account.unwrap();
    let account = MarginAccount::new(account, true);
    cache
        .borrow_mut()
        .add_account(AccountAny::Margin(account))
        .unwrap();
    finish_bootstrap_connect(connect, &mut events, &cache)
        .await
        .unwrap();

    let mut registered = Vec::new();
    for instrument in registrations {
        registered.push(instrument.id());
        register_stream_definition(&cache, &instrument);
    }

    for _ in 0..2 {
        let event = tokio::time::timeout(Duration::from_secs(5), data.recv())
            .await
            .unwrap()
            .unwrap();

        let DataEvent::Data(Data::Instrument(instrument)) = event else {
            panic!("expected instrument registration");
        };

        registered.push(instrument.id());
        register_stream_definition(&cache, &instrument);
    }

    let last_id = InstrumentId::from(format!("{}.OKX", symbols[64]).as_str());
    let mut last_events = Vec::new();
    let mut positions = HashMap::<InstrumentId, Vec<Quantity>>::new();

    for _ in 0..68 {
        let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .unwrap()
            .unwrap();

        match event {
            ExecutionEvent::Report(CommonExecutionReport::Position(report)) => {
                assert_eq!(report.account_id, AccountId::from("OKX-001"));
                assert_eq!(report.position_side, PositionSide::Long);
                assert_eq!(report.signed_decimal_qty, report.quantity.as_decimal());
                assert_eq!(report.venue_position_id, None);
                assert_eq!(report.avg_px_open, Some(dec!(10000)));
                assert_eq!(report.ts_last, UnixNanos::from(1_622_559_930_237_000_000));

                if report.instrument_id == last_id {
                    last_events.push("position");
                }

                positions
                    .entry(report.instrument_id)
                    .or_default()
                    .push(report.quantity);
            }
            ExecutionEvent::Report(CommonExecutionReport::Order(report)) => {
                if report.instrument_id == last_id {
                    last_events.push("order");
                }

                orders.push(report.instrument_id);
            }
            other => panic!("unexpected execution event: {other:?}"),
        }
    }

    let mut expected: HashMap<_, _> = symbols[..65]
        .iter()
        .enumerate()
        .map(|(index, symbol)| {
            (
                InstrumentId::from(format!("{symbol}.OKX").as_str()),
                vec![Quantity::from((index + 1).to_string().as_str())],
            )
        })
        .collect();

    expected
        .get_mut(&last_id)
        .unwrap()
        .push(Quantity::from("100"));
    registered.sort();
    let mut expected_registered: Vec<_> = symbols
        .iter()
        .map(|symbol| InstrumentId::from(format!("{symbol}.OKX").as_str()))
        .collect();
    expected_registered.sort();
    orders.sort();

    let mut expected_orders = [
        ready_id,
        last_id,
        InstrumentId::from(format!("{}.OKX", symbols[65]).as_str()),
    ];

    expected_orders.sort();
    let connected = client.is_connected();
    client.disconnect().await.unwrap();
    server.assert_closed().await;

    assert!(connected);
    assert_eq!(registered, expected_registered);
    assert_eq!(positions, expected);
    assert_eq!(last_events, ["position", "order", "position"]);
    assert_eq!(orders, expected_orders);
    assert!(events.try_recv().is_err());
    assert!(server.requests.try_recv().is_err());
}

struct BootstrapRequest {
    params: HashMap<String, String>,
    response: tokio::sync::oneshot::Sender<Response>,
}

impl BootstrapRequest {
    fn respond(self, response: Response) {
        self.response.send(response).unwrap();
    }
}

struct BootstrapServer {
    addr: SocketAddr,
    ws: Arc<WsTeardownState>,
    requests: tokio::sync::mpsc::UnboundedReceiver<BootstrapRequest>,
    task: tokio::task::JoinHandle<()>,
    data_events: tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<DataEvent>>,
}

impl BootstrapServer {
    async fn start() -> Self {
        Self::start_with_active_orders(true).await
    }

    async fn start_with_active_orders(active: bool) -> Self {
        let (data_tx, data_events) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(data_tx);
        let (messages, _) = tokio::sync::broadcast::channel(16);

        let ws = Arc::new(WsTeardownState {
            messages: Some(messages),
            ..Default::default()
        });

        let (tx, requests) = tokio::sync::mpsc::unbounded_channel();

        let instruments_tx = tx.clone();

        let router = create_exec_test_router()
            .route(
                "/api/v5/account/positions",
                get(|| async { Json(json!({"code": "0", "msg": "", "data": []})) }),
            )
            .route(
                "/api/v5/trade/orders-pending",
                get(move || async move {
                    Json(if active {
                        load_test_data("http_get_orders_pending.json")
                    } else {
                        json!({"code":"0","msg":"","data":[]})
                    })
                }),
            )
            .route(
                "/api/v5/trade/orders-algo-pending",
                get(|| async { Json(json!({"code":"0","msg":"","data":[]})) }),
            )
            .route(
                "/api/v5/trade/orders-algo-history",
                get(|| async { Json(json!({"code":"0","msg":"","data":[]})) }),
            )
            .route(
                "/ws/v5/private",
                get(handle_exec_ws_upgrade).with_state(Arc::clone(&ws)),
            )
            .route(
                "/ws/v5/business",
                get(handle_exec_ws_upgrade).with_state(Arc::clone(&ws)),
            )
            .route(
                "/api/v5/public/instruments",
                get(move |Query(params): Query<HashMap<String, String>>| {
                    let tx = instruments_tx.clone();

                    async move {
                        let (response, rx) = tokio::sync::oneshot::channel();
                        tx.send(BootstrapRequest { params, response }).unwrap();
                        rx.await.unwrap()
                    }
                }),
            )
            .route(
                "/api/v5/sprd/orders-pending",
                get(|| async { Json(json!({"code":"0","msg":"","data":[]})) }),
            )
            .route(
                "/api/v5/sprd/spreads",
                get(move |Query(params): Query<HashMap<String, String>>| {
                    let tx = tx.clone();

                    async move {
                        let (response, rx) = tokio::sync::oneshot::channel();
                        tx.send(BootstrapRequest { params, response }).unwrap();
                        rx.await.unwrap()
                    }
                }),
            )
            .route(
                "/api/v5/account/trade-fee",
                get(|| async { Json(json!({"code": "0", "msg": "", "data": []})) }),
            )
            .route(
                "/api/v5/trade/order",
                get(|Query(params): Query<HashMap<String, String>>| async move {
                    let mut response = regular_order_detail_response(&params);
                    response["data"][0]["instId"] = json!(params["instId"]);
                    Json(response)
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            axum::serve(listener, router.into_make_service())
                .await
                .unwrap();
        });

        Self {
            addr,
            ws,
            requests,
            task,
            data_events: tokio::sync::Mutex::new(data_events),
        }
    }

    async fn connect_filtered(
        &mut self,
    ) -> (
        OKXExecutionClient,
        tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
        Rc<RefCell<Cache>>,
    ) {
        self.connect_filtered_with_spreads(false).await
    }

    async fn connect_filtered_with_spreads(
        &mut self,
        spreads: bool,
    ) -> (
        OKXExecutionClient,
        tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
        Rc<RefCell<Cache>>,
    ) {
        let (mut client, mut rx, cache) =
            create_test_execution_client_configured(&format!("http://{}", self.addr), |config| {
                config.instrument_types = vec![OKXInstrumentType::Swap];
                config.instrument_families = Some(vec!["ETH-USDT".into()]);
                config.base_url_ws_private = Some(format!("ws://{}/ws/v5/private", self.addr));
                config.base_url_ws_business = Some(format!("ws://{}/ws/v5/business", self.addr));
                config.max_retries = 0;
                config.load_spreads = spreads;
            });

        client.start().unwrap();
        let mut connect = Box::pin(client.connect());
        self.next_request(&mut connect)
            .await
            .respond(bootstrap_response(true, 1));
        finish_bootstrap_connect(connect, &mut rx, &cache)
            .await
            .unwrap();
        (client, rx, cache)
    }

    fn client(
        &self,
        families: bool,
    ) -> (
        OKXExecutionClient,
        tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
        Rc<RefCell<Cache>>,
    ) {
        let (mut client, rx, cache) =
            create_test_execution_client_configured(&format!("http://{}", self.addr), |config| {
                config.instrument_types = if families {
                    vec![OKXInstrumentType::Swap]
                } else {
                    vec![OKXInstrumentType::Swap, OKXInstrumentType::Spot]
                };

                config.instrument_families =
                    families.then(|| vec!["BTC-USDT".to_string(), "ETH-USDT".to_string()]);
                config.base_url_ws_private = Some(format!("ws://{}/ws/v5/private", self.addr));
                config.base_url_ws_business = Some(format!("ws://{}/ws/v5/business", self.addr));
                config.max_retries = 0;
            });

        client.start().unwrap();
        (client, rx, cache)
    }

    async fn next_request(
        &mut self,
        connect: &mut (impl Future<Output = anyhow::Result<()>> + Unpin),
    ) -> BootstrapRequest {
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                result = connect => panic!("connect completed before bootstrap request: {result:?}"),
                request = self.requests.recv() => request.unwrap(),
            }
        }).await.expect("bootstrap request timed out")
    }

    async fn assert_order_events(
        &self,
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
        cache: &Rc<RefCell<Cache>>,
        families: bool,
    ) {
        for symbol in [
            "BTC-USDT-SWAP",
            if families { "ETH-USDT-SWAP" } else { "BTC-USD" },
        ] {
            let mut message = load_test_data("ws_orders.json");
            let order = &mut message["data"][0];
            order["instId"] = json!(symbol);
            order["state"] = json!("live");
            order["accFillSz"] = json!("0");
            order["fillSz"] = json!("0");
            order["tradeId"] = json!("");
            self.ws.messages.as_ref().unwrap().send(message).unwrap();

            for _ in 0..2 {
                let mut data_events = self.data_events.lock().await;

                let event = tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        tokio::select! {
                            event = rx.recv() => return event.unwrap(),
                            data = data_events.recv() => {
                                let DataEvent::Data(Data::Instrument(instrument)) = data.unwrap() else { panic!("expected instrument registration"); };
                                cache.borrow_mut().add_instrument(*instrument.clone()).unwrap();
                                let topic = nautilus_common::msgbus::switchboard::get_instrument_topic(instrument.id());
                                msgbus::publish_instrument(topic, &instrument);
                            }
                        }
                    }
                }).await.unwrap();

                let ExecutionEvent::Report(CommonExecutionReport::Order(report)) = event else {
                    panic!("expected order report, received {event:?}");
                };

                assert_eq!(
                    report.instrument_id,
                    InstrumentId::from(format!("{symbol}.OKX").as_str())
                );
                assert!(cache.borrow().instrument(&report.instrument_id).is_some());
                assert_eq!(
                    report.venue_order_id,
                    VenueOrderId::from("2497956918703120384")
                );
            }
        }
    }

    async fn assert_closed(&self) {
        wait_until_async(
            || async { self.ws.closed.load(Ordering::Relaxed) == 2 },
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(self.ws.opened.load(Ordering::Relaxed), 2);
        assert_eq!(self.ws.closed.load(Ordering::Relaxed), 2);
    }
}

impl Drop for BootstrapServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn bootstrap_scope(families: bool, scope: usize) -> HashMap<String, String> {
    let mut params = HashMap::from([(
        "instType".to_string(),
        if families || scope == 0 {
            "SWAP"
        } else {
            "SPOT"
        }
        .to_string(),
    )]);

    if families {
        params.insert(
            "instFamily".to_string(),
            if scope == 0 { "BTC-USDT" } else { "ETH-USDT" }.to_string(),
        );
    }

    params
}

fn bootstrap_response(families: bool, scope: usize) -> Response {
    let mut response = load_test_data(if families || scope == 0 {
        "http_get_instruments_swap.json"
    } else {
        "http_get_instruments_spot.json"
    });

    if families {
        response["data"]
            .as_array_mut()
            .unwrap()
            .retain(|instrument| {
                instrument["instId"]
                    == if scope == 0 {
                        "BTC-USDT-SWAP"
                    } else {
                        "ETH-USDT-SWAP"
                    }
            });
    }

    if !families && scope == 1 {
        response["data"][0]["instIdCode"] = json!(20461);
    }

    Json(response).into_response()
}

async fn finish_bootstrap_connect(
    connect: impl Future<Output = anyhow::Result<()>>,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    cache: &Rc<RefCell<Cache>>,
) -> anyhow::Result<()> {
    tokio::pin!(connect);
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            tokio::select! {
                result = &mut connect => return result,
                event = rx.recv() => {
                    let ExecutionEvent::Account(state) =
                        event.expect("execution event channel closed")
                    else {
                        panic!("unexpected bootstrap event");
                    };
                    cache
                        .borrow_mut()
                        .add_account(AccountAny::Margin(MarginAccount::new(state, true)))
                        .unwrap();
                }
            }
        }
    })
    .await
    .expect("connect timed out")
}

async fn assert_bootstrap_reports(client: &OKXExecutionClient, families: bool) {
    for symbol in [
        "BTC-USDT-SWAP",
        if families { "ETH-USDT-SWAP" } else { "BTC-USD" },
    ] {
        let instrument_id = InstrumentId::from(format!("{symbol}.OKX").as_str());
        let report = client
            .generate_order_status_report(&generate_order_status_report_cmd(
                Some(instrument_id),
                None,
                Some(VenueOrderId::from("regular-venue-id")),
            ))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(report.instrument_id, instrument_id);
        assert_eq!(
            report.venue_order_id,
            VenueOrderId::from("regular-venue-id")
        );
    }
}

#[tokio::test]
async fn test_failed_connect_tears_down_websockets_before_retry() {
    let (addr, ws_state) = start_exec_session_failure_server().await;
    let ws_base = format!("ws://{addr}");

    let (mut client, _rx, _cache) =
        create_test_execution_client_configured(&format!("http://{addr}"), |config| {
            config.instrument_types = vec![OKXInstrumentType::Swap];
            config.base_url_ws_private = Some(format!("{ws_base}/ws/v5/private"));
            config.base_url_ws_business = Some(format!("{ws_base}/ws/v5/business"));
        });

    for attempt in 1..=2 {
        let error = client.connect().await.unwrap_err();
        assert!(
            error.to_string().contains("account state"),
            "expected account state failure after transports started: {error}"
        );

        let expected_connections = attempt * 2;
        wait_until_async(
            || {
                let ws_state = Arc::clone(&ws_state);
                async move { ws_state.closed.load(Ordering::Relaxed) >= expected_connections }
            },
            Duration::from_secs(5),
        )
        .await;

        assert_eq!(
            ws_state.opened.load(Ordering::Relaxed),
            expected_connections,
            "each connect attempt must open fresh private and business websockets"
        );
        assert_eq!(
            ws_state.closed.load(Ordering::Relaxed),
            expected_connections,
            "failed connect must close both started websockets before retry"
        );
    }
}

#[rstest]
#[case::older_than_start(Some(1_700_000_000_000_000_000), None)]
#[case::newer_than_end(None, Some(1_500_000_000_000_000_000))]
#[tokio::test]
async fn test_open_order_outside_report_window_is_reported(
    #[case] start_ns: Option<u64>,
    #[case] end_ns: Option<u64>,
) {
    let addr = start_stale_pending_order_report_server().await;
    let base_url = format!("http://{addr}");

    let (mut client, _rx, _cache) = create_test_execution_client_configured(&base_url, |config| {
        config.instrument_types = vec![OKXInstrumentType::Swap];
    });

    client.on_instrument(swap_instrument("BTC-USDT-SWAP"));

    let cmd = GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        false,
        None,
        start_ns.map(UnixNanos::from),
        end_ns.map(UnixNanos::from),
        None,
        None,
        None,
    );

    let reports = client.generate_order_status_reports(&cmd).await.unwrap();

    assert!(
        reports
            .iter()
            .any(|r| r.venue_order_id == VenueOrderId::from("1234567890123456789")),
        "a live order outside the report window must still be reported"
    );
    assert!(
        reports
            .iter()
            .any(|r| r.venue_order_id == VenueOrderId::from("123456789")),
        "a live algo order outside the report window must still be reported"
    );
    assert!(
        !reports
            .iter()
            .any(|r| r.venue_order_id == VenueOrderId::from("9999999999999999999")),
        "a closed order outside the report window must stay excluded"
    );
    assert!(
        !reports
            .iter()
            .any(|r| r.venue_order_id == VenueOrderId::from("987654321")),
        "a triggered algo parent outside the report window must stay excluded"
    );
}

#[rstest]
#[tokio::test]
async fn test_out_of_scope_open_order_cache_miss_is_dropped() {
    let addr = start_live_order_report_server("SWAP").await;
    let base_url = format!("http://{addr}");

    let (client, _rx, _cache) = create_test_execution_client_configured(&base_url, |config| {
        config.instrument_types = vec![OKXInstrumentType::Spot];
    });

    let cmd = GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        false,
        None,
        None,
        None,
        None,
        None,
        None,
    );

    let reports = client.generate_order_status_reports(&cmd).await.unwrap();

    assert!(reports.is_empty());
}

#[rstest]
#[tokio::test]
async fn test_generate_order_status_report_http_failure_is_error() {
    let router = Router::new()
        .route(
            "/api/v5/account/balance",
            get(|| async { Json(load_test_data("http_get_account_balance.json")).into_response() }),
        )
        .route(
            "/api/v5/trade/order",
            get(|| async {
                (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"code": "1", "msg": "internal", "data": []})),
                )
                    .into_response()
            }),
        )
        .route(
            "/api/v5/trade/order-algo",
            get(|| async {
                (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"code": "1", "msg": "internal", "data": []})),
                )
                    .into_response()
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    let (mut client, _rx, _cache) =
        create_test_execution_client_configured(&format!("http://{addr}"), |config| {
            config.instrument_types = vec![OKXInstrumentType::Swap];
        });

    client.on_instrument(swap_instrument("ETH-USDT-SWAP"));

    let error = client
        .generate_order_status_report(&generate_order_status_report_cmd(
            Some(InstrumentId::from("ETH-USDT-SWAP.OKX")),
            Some(ClientOrderId::from("OQUERYREGULAR1")),
            None,
        ))
        .await
        .unwrap_err();

    assert!(
        !error.to_string().is_empty(),
        "failed lookup must not become Ok(None)"
    );
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_marks_historical_cache_miss_incomplete() {
    let lookups = Arc::new(AtomicUsize::new(0));
    let lookup_count = Arc::clone(&lookups);
    let router = Router::new()
        .route(
            "/api/v5/public/instruments",
            get(move || {
                lookup_count.fetch_add(1, Ordering::Relaxed);
                async { Json(json!({"code":"0","msg":"","data":[]})) }
            }),
        )
        .route("/health", get(|| async { Json(json!({"ok": true})) }))
        .route(
            "/api/v5/trade/orders-pending",
            get(|| async { Json(json!({"code": "0", "msg": "", "data": []})).into_response() }),
        )
        .route(
            "/api/v5/trade/orders-history",
            get(|| async {
                let mut response = load_test_data("http_get_orders_history.json");
                response["data"][0]["uTime"] =
                    json!(jiff::Timestamp::now().as_millisecond().to_string());
                Json(response).into_response()
            }),
        )
        .route(
            "/api/v5/trade/orders-algo-pending",
            get(|| async { Json(json!({"code": "0", "msg": "", "data": []})).into_response() }),
        )
        .route(
            "/api/v5/trade/orders-algo-history",
            get(|| async { Json(json!({"code": "0", "msg": "", "data": []})).into_response() }),
        )
        .route(
            "/api/v5/trade/fills",
            get(|| async { Json(json!({"code": "0", "msg": "", "data": []})).into_response() }),
        )
        .route(
            "/api/v5/trade/fills-history",
            get(|| async { Json(json!({"code": "0", "msg": "", "data": []})).into_response() }),
        )
        .route(
            "/api/v5/account/positions",
            get(|| async { Json(json!({"code": "0", "msg": "", "data": []})).into_response() }),
        )
        .route(
            "/api/v5/account/balance",
            get(|| async { Json(load_test_data("http_get_account_balance.json")).into_response() }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    let (client, _rx, _cache) =
        create_test_execution_client_configured(&format!("http://{addr}"), |config| {
            config.instrument_types = vec![OKXInstrumentType::Swap];
        });

    let mass_status = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();

    assert!(mass_status.lookback_start().is_some());
    assert!(!mass_status.reports_complete());
    assert!(mass_status.order_reports().is_empty());
    assert_eq!(lookups.load(Ordering::Relaxed), 0);
}

#[rstest]
#[tokio::test]
async fn test_generate_order_status_reports_fails_on_open_algo_cache_miss() {
    let router = Router::new()
        .route(
            "/api/v5/trade/orders-pending",
            get(|| async { Json(json!({"code": "0", "msg": "", "data": []})).into_response() }),
        )
        .route(
            "/api/v5/trade/orders-history",
            get(|| async { Json(json!({"code": "0", "msg": "", "data": []})).into_response() }),
        )
        .route(
            "/api/v5/trade/orders-algo-pending",
            get(|| async {
                Json(load_test_data("http_get_orders_algo_pending.json")).into_response()
            }),
        )
        .route(
            "/api/v5/trade/orders-algo-history",
            get(|| async { Json(json!({"code": "0", "msg": "", "data": []})).into_response() }),
        )
        .route(
            "/api/v5/account/balance",
            get(|| async { Json(load_test_data("http_get_account_balance.json")).into_response() }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    let (client, _rx, _cache) =
        create_test_execution_client_configured(&format!("http://{addr}"), |config| {
            config.instrument_types = vec![OKXInstrumentType::Swap];
        });

    let cmd = GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        false,
        None,
        None,
        None,
        None,
        None,
        None,
    );

    let error = client
        .generate_order_status_reports(&cmd)
        .await
        .unwrap_err();

    assert!(error.to_string().contains("missing from cache"));
}

#[rstest]
#[tokio::test]
async fn test_fill_reports_and_mass_status_fail_on_missing_spread_leg_fee() {
    let mut fill = load_test_data("http_get_spread_trades.json");
    fill["data"][0]["legs"][0]["fee"] = json!("");
    fill["data"][0]["ts"] = json!(jiff::Timestamp::now().as_millisecond().to_string());

    let addr = start_exec_report_test_server(Arc::new(ReportRouteState {
        spread_trade_response: Some(fill),
        ..Default::default()
    }))
    .await;

    let (mut client, _rx, _cache) =
        create_test_execution_client_configured(&format!("http://{addr}"), |config| {
            config.instrument_types = vec![OKXInstrumentType::Swap];
            config.load_spreads = true;
        });

    client.on_instrument(make_report_spread_instrument());

    let cmd = GenerateFillReports::new(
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

    let fill_error = client.generate_fill_reports(cmd).await.unwrap_err();
    let mass_error = client.generate_mass_status(Some(60)).await.unwrap_err();

    assert!(
        format!("{fill_error:#}").contains("missing fee"),
        "was {fill_error:#}"
    );
    assert!(
        format!("{mass_error:#}").contains("missing fee"),
        "was {mass_error:#}"
    );
}

#[rstest]
fn test_dispatch_fill_claims_trade_id() {
    let (emitter, mut rx) = test_emitter();
    let state = WsDispatchState::default();
    let fill = make_fill_report("O-ROUTE-1");
    let (instrument_id, trade_id) = (fill.instrument_id, fill.trade_id);

    assert!(!state.contains_trade(instrument_id, trade_id));
    dispatch_execution_reports(vec![ExecutionReport::Fill(fill)], &emitter, &state);
    let events = drain_events(&mut rx);

    assert_eq!(events.len(), 1);
    assert!(state.contains_trade(instrument_id, trade_id));
}

#[rstest]
#[case::client_id(false, false)]
#[case::venue_id(true, false)]
#[case::with_fill(false, true)]
#[case::venue_id_with_fill(true, true)]
#[tokio::test]
async fn test_imported_order_first_amend_confirmation(
    #[case] empty_client_id: bool,
    #[case] with_fill: bool,
) {
    let mut server = BootstrapServer::start().await;
    let (mut client, mut rx, cache) = server.client(true);
    let mut connect = Box::pin(client.connect());
    for scope in 0..2 {
        let request = server.next_request(&mut connect).await;
        request.respond(bootstrap_response(true, scope));
    }

    finish_bootstrap_connect(connect, &mut rx, &cache)
        .await
        .unwrap();
    let cid = ClientOrderId::from("OIMPORTED001");
    let vid = VenueOrderId::from("2497956918703120384");
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(TraderId::from("TESTER-001"))
        .strategy_id(StrategyId::from("IMPORT-001"))
        .instrument_id(InstrumentId::from("BTC-USDT-SWAP.OKX"))
        .client_order_id(cid)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1"))
        .price(Price::from("50000.0"))
        .build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, Some(*OKX_CLIENT_ID), false)
        .unwrap();
    client.register_external_order(
        cid,
        vid,
        order.instrument_id(),
        order.strategy_id(),
        UnixNanos::default(),
    );
    order
        .apply(TestOrderEventStubs::submitted(&order, client.account_id()))
        .unwrap();
    order
        .apply(TestOrderEventStubs::accepted(
            &order,
            client.account_id(),
            vid,
        ))
        .unwrap();
    let pending = OrderPendingUpdateSpec::builder()
        .trader_id(order.trader_id())
        .strategy_id(order.strategy_id())
        .instrument_id(order.instrument_id())
        .client_order_id(cid)
        .account_id(client.account_id())
        .venue_order_id(vid)
        .build();
    order.apply(OrderEventAny::PendingUpdate(pending)).unwrap();
    let mut message = load_test_data("ws_orders.json");
    let msg = &mut message["data"][0];
    msg["clOrdId"] = json!(if empty_client_id { "" } else { "OIMPORTED001" });
    msg["ordType"] = json!("limit");
    msg["sz"] = json!("3");
    msg["px"] = json!("50100.0");
    msg["state"] = json!(if with_fill {
        "partially_filled"
    } else {
        "live"
    });
    msg["accFillSz"] = json!(if with_fill { "2" } else { "0" });
    msg["fillSz"] = json!(if with_fill { "2" } else { "0" });
    msg["fillPx"] = json!(if with_fill { "50100.0" } else { "" });
    msg["tradeId"] = json!(if with_fill { "1518905529" } else { "" });
    msg["fee"] = json!("0");
    server.ws.messages.as_ref().unwrap().send(message).unwrap();
    let mut data = server.data_events.lock().await;

    let first = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            tokio::select! {
                event = rx.recv() => return event.unwrap(),
                event = data.recv() => {
                    let DataEvent::Data(Data::Instrument(instrument)) = event.unwrap()
                    else { panic!("expected imported-order metadata registration"); };
                    register_stream_definition(&cache, &instrument);
                }
            }
        }
    })
    .await
    .unwrap();

    let ExecutionEvent::Order(OrderEventAny::Updated(updated)) = first else {
        panic!("expected imported amendment first, was {first:?}");
    };

    let expected = OrderUpdatedSpec::builder()
        .trader_id(order.trader_id())
        .strategy_id(order.strategy_id())
        .instrument_id(order.instrument_id())
        .client_order_id(cid)
        .quantity(Quantity::from("3"))
        .event_id(updated.event_id)
        .ts_event(UnixNanos::from(1_746_947_317_402_000_000))
        .ts_init(updated.ts_init)
        .reconciliation(false)
        .venue_order_id(vid)
        .account_id(client.account_id())
        .price(Price::from("50100.0"))
        .is_quote_quantity(false)
        .build();
    assert_eq!(updated, expected);
    order.apply(OrderEventAny::Updated(updated)).unwrap();

    if with_fill {
        let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();

        let ExecutionEvent::Order(OrderEventAny::Filled(fill)) = event else {
            panic!("expected fill after amendment, was {event:?}");
        };

        assert_eq!(fill.last_qty, Quantity::from("2"));
        order.apply(OrderEventAny::Filled(fill)).unwrap();
    }

    client.disconnect().await.unwrap();
    assert!(rx.try_recv().is_err());
    assert_eq!(
        order.status(),
        if with_fill {
            OrderStatus::PartiallyFilled
        } else {
            OrderStatus::Accepted
        }
    );
    assert_eq!(order.quantity(), Quantity::from("3"));
    assert_eq!(order.price(), Some(Price::from("50100.0")));
    assert_eq!(
        order.filled_qty(),
        Quantity::from(if with_fill { "2" } else { "0" })
    );
}

struct HistoryPageState {
    full_pages: usize,
    queries: tokio::sync::Mutex<HashMap<String, Vec<HashMap<String, String>>>>,
}

async fn start_history_page_test_server(state: Arc<HistoryPageState>) -> SocketAddr {
    let router = Router::new().fallback(get(
        move |uri: Uri, Query(params): Query<HashMap<String, String>>| {
            let state = Arc::clone(&state);

            async move {
                let path = uri.path();
                let key = format!(
                    "{path}:{}:{}",
                    params.get("ordType").map_or("", String::as_str),
                    params.get("state").map_or("", String::as_str),
                );

                let page = {
                    let mut queries = state.queries.lock().await;
                    let queries = queries.entry(key).or_default();
                    queries.push(params.clone());
                    queries.len() - 1
                };

                let pending = path.ends_with("pending");

                let fixture = match path {
                    "/api/v5/trade/orders-pending" => "http_get_orders_pending.json",
                    "/api/v5/trade/orders-history" => "http_get_orders_history.json",
                    "/api/v5/trade/orders-algo-pending" | "/api/v5/trade/orders-algo-history" => {
                        "http_get_orders_algo_pending.json"
                    }
                    "/api/v5/sprd/orders-pending" | "/api/v5/sprd/orders-history" => {
                        "http_get_spread_orders.json"
                    }
                    "/api/v5/trade/fills" | "/api/v5/trade/fills-history" => {
                        "http_transaction_detail.json"
                    }
                    "/api/v5/sprd/trades" => "http_get_spread_trades.json",
                    "/api/v5/account/positions" => {
                        return Json(load_test_data("http_get_positions.json"));
                    }
                    "/api/v5/account/balance" => {
                        return Json(load_test_data("http_get_account_balance.json"));
                    }
                    "/api/v5/trade/order" => {
                        let mut response = load_test_data("http_get_orders_pending.json");
                        response["data"][0]["ordId"] = json!(params["ordId"]);
                        return Json(response);
                    }
                    other => panic!("Unexpected request to {other}"),
                };

                let response = load_test_data(fixture);
                let template = response
                    .get("data")
                    .map_or_else(|| response.clone(), |data| data[0].clone());

                let count = if pending {
                    if path.contains("algo")
                        && params.get("ordType").map(String::as_str) != Some("trigger")
                    {
                        0
                    } else if page == 0 {
                        100
                    } else {
                        1
                    }
                } else if page < state.full_pages {
                    100
                } else {
                    0
                };

                let now_ms = get_atomic_clock_realtime().get_time_ns().as_u64() / 1_000_000;

                let records: Vec<_> = (0..count)
                    .map(|index| {
                        let mut record = template.clone();

                        let base = match path {
                            "/api/v5/trade/orders-pending" => 1_000_000,
                            "/api/v5/trade/orders-algo-pending" => 2_000_000,
                            "/api/v5/sprd/orders-pending" => 3_000_000,
                            "/api/v5/trade/orders-history" => 4_000_000,
                            "/api/v5/trade/orders-algo-history" => 5_000_000,
                            "/api/v5/sprd/orders-history" => 6_000_000,
                            _ => 7_000_000,
                        };

                        let id = (base + page * 100 + index).to_string();

                        for field in ["ordId", "billId", "tradeId"] {
                            if record.get(field).is_some() {
                                record[field] = json!(id);
                            }
                        }

                        if record.get("clOrdId").is_some() {
                            record["clOrdId"] = json!("");
                        }

                        if path.contains("algo") {
                            record["algoId"] = json!(id);
                            record["algoClOrdId"] = json!("");
                            record["ordId"] = json!("");
                            if !pending {
                                record["state"] = json!("canceled");
                            }
                        }

                        if path == "/api/v5/sprd/orders-history" {
                            record["state"] = json!("canceled");
                        }

                        if path == "/api/v5/trade/fills" || path == "/api/v5/trade/fills-history" {
                            record["instId"] = json!("BTC-USDT-SWAP");
                            record["instType"] = json!("SWAP");
                            record["tradeId"] = json!((9_000_000 + page * 100 + index).to_string());
                            record["fillTime"] = json!("1625097599990");
                        }

                        if !pending {
                            for field in ["uTime", "ts"] {
                                if record.get(field).is_some() {
                                    record[field] = json!(now_ms.to_string());
                                }
                            }
                        }

                        record
                    })
                    .collect();

                Json(json!({"code": "0", "msg": "", "data": records}))
            }
        },
    ));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    addr
}

#[rstest]
#[case::default(None, 2, 3, true)]
#[case::skip(Some(0), 2, 0, false)]
#[case::one_page(Some(1), 2, 1, false)]
#[case::two_pages(Some(2), 2, 2, false)]
#[case::exhausted(Some(3), 2, 3, true)]
#[case::empty(Some(1), 0, 1, true)]
#[tokio::test]
async fn test_generate_mass_status_history_page_limits(
    #[case] max_pages: Option<u32>,
    #[case] full_pages: usize,
    #[case] expected_queries: usize,
    #[case] complete: bool,
    #[values(None, Some(4_321))] lookback_mins: Option<u64>,
) {
    let state = Arc::new(HistoryPageState {
        full_pages,
        queries: tokio::sync::Mutex::new(HashMap::new()),
    });

    let addr = start_history_page_test_server(Arc::clone(&state)).await;

    let (mut client, _rx, _cache) =
        create_test_execution_client_configured(&format!("http://{addr}"), |config| {
            config.instrument_types = vec![OKXInstrumentType::Swap];
            config.load_spreads = true;
            config.max_reconciliation_history_pages = max_pages;
        });

    client.on_instrument(swap_instrument("BTC-USDT-SWAP"));
    client.on_instrument(make_report_spread_instrument());

    let status = client
        .generate_mass_status(lookback_mins)
        .await
        .unwrap()
        .unwrap();
    let queries = state.queries.lock().await;
    let count = |key: &str| queries.get(key).map_or(0, Vec::len);

    assert_eq!(status.reports_complete(), complete);

    for path in [
        "/api/v5/trade/orders-history",
        "/api/v5/sprd/orders-history",
        "/api/v5/sprd/trades",
    ] {
        assert_eq!(count(&format!("{path}::")), expected_queries, "{path}");
    }

    let (fill_path, unused_fill_path) = if lookback_mins.is_some() {
        ("/api/v5/trade/fills-history", "/api/v5/trade/fills")
    } else {
        ("/api/v5/trade/fills", "/api/v5/trade/fills-history")
    };

    assert_eq!(count(&format!("{fill_path}::")), expected_queries);
    assert_eq!(count(&format!("{unused_fill_path}::")), 0);

    if let Some(fill_queries) = queries.get(&format!("{fill_path}::")) {
        assert!(!fill_queries[0].contains_key("after"));

        for (page, query) in fill_queries.iter().skip(1).enumerate() {
            assert_eq!(query["after"], (7_000_099 + page * 100).to_string());
        }
    }

    for ord_type in ["oco", "conditional", "trigger", "move_order_stop"] {
        for state in ["effective", "canceled", "order_failed"] {
            assert_eq!(
                count(&format!(
                    "/api/v5/trade/orders-algo-history:{ord_type}:{state}"
                )),
                expected_queries
            );
        }

        assert_eq!(
            count(&format!("/api/v5/trade/orders-algo-pending:{ord_type}:")),
            if ord_type == "trigger" { 2 } else { 1 }
        );
    }

    assert_eq!(count("/api/v5/trade/orders-pending::"), 2);
    assert_eq!(count("/api/v5/sprd/orders-pending::"), 2);
    assert_eq!(count("/api/v5/account/positions::"), 1);
    let order_reports = status.order_reports();
    for instrument in ["BTC-USDT-SWAP.OKX", "ETH-USD-SWAP_ETH-USD-231229.OKX"] {
        let pending: Vec<_> = order_reports
            .values()
            .filter(|report| {
                report.instrument_id == InstrumentId::from(instrument)
                    && report.order_status.is_open()
                    && report.order_type == OrderType::Limit
            })
            .collect();

        assert_eq!(pending.len(), 101, "{instrument}");
        assert!(
            pending
                .iter()
                .all(|report| report.ts_last < status.lookback_start().unwrap())
        );
    }

    let algo = &order_reports[&VenueOrderId::from("2000100")];
    assert_eq!(algo.order_type, OrderType::StopLimit);
    assert_eq!(algo.quantity, Quantity::from("1"));
    assert_eq!(
        status.position_reports()[&InstrumentId::from("BTC-USDT-SWAP.OKX")][0].quantity,
        Quantity::from("0.5")
    );
    let history_pages = full_pages.min(max_pages.unwrap_or(50).min(50) as usize);
    let fill_reports = status.fill_reports();
    assert_eq!(
        fill_reports.values().map(Vec::len).sum::<usize>(),
        200 * history_pages
    );
    let ordinary_fills: Vec<_> = fill_reports
        .values()
        .flatten()
        .filter(|report| report.instrument_id == InstrumentId::from("BTC-USDT-SWAP.OKX"))
        .collect();
    assert_eq!(ordinary_fills.len(), 100 * history_pages);
    assert!(
        ordinary_fills
            .iter()
            .all(|report| report.ts_event.as_u64() == 1_625_097_599_990_000_000)
    );
    assert_eq!(
        order_reports
            .values()
            .filter(
                |report| report.order_type == OrderType::StopLimit && report.order_status.is_open()
            )
            .count(),
        101
    );

    if expected_queries > 0 && full_pages > 0 {
        let regular = &order_reports[&VenueOrderId::from("4000000")];
        assert_eq!(regular.order_status, OrderStatus::Filled);
        assert_eq!(regular.quantity, Quantity::from("0.03"));
        assert_eq!(regular.filled_qty, Quantity::from("0.03"));

        let terminal: Vec<_> = order_reports
            .values()
            .filter(|report| {
                report.order_status.is_closed()
                    && report.instrument_id == InstrumentId::from("BTC-USDT-SWAP.OKX")
            })
            .collect();

        assert_eq!(terminal.len(), 200 * history_pages);
        assert!(terminal.iter().all(|report| report.ts_accepted
            < status.lookback_start().unwrap()
            && report.ts_last >= status.lookback_start().unwrap()));
    }
}

#[rstest]
#[tokio::test]
async fn test_history_page_limit_leaves_standalone_reports_unchanged(
    #[values(0, 1)] max_pages: u32,
    #[values(false, true)] worker: bool,
) {
    let state = Arc::new(HistoryPageState {
        full_pages: 2,
        queries: tokio::sync::Mutex::new(HashMap::new()),
    });

    let addr = start_history_page_test_server(Arc::clone(&state)).await;

    let (mut client, _rx, _cache) =
        create_test_execution_client_configured(&format!("http://{addr}"), |config| {
            config.instrument_types = vec![OKXInstrumentType::Swap];
            config.load_spreads = true;
            config.max_reconciliation_history_pages = Some(max_pages);
        });

    client.on_instrument(swap_instrument("BTC-USDT-SWAP"));
    client.on_instrument(make_report_spread_instrument());

    let order_cmd = GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        false,
        None,
        None,
        None,
        None,
        None,
        None,
    );

    let fill_cmd = GenerateFillReports::new(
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

    let (orders, fills) = if worker {
        let orders = client
            .generate_order_status_reports_task(&order_cmd)
            .unwrap();
        let fills = client.generate_fill_reports_task(&fill_cmd).unwrap();

        nautilus_common::live::get_runtime()
            .spawn(orders.collection)
            .await
            .unwrap();

        nautilus_common::live::get_runtime()
            .spawn(fills.collection)
            .await
            .unwrap();
        ((orders.finish)().unwrap(), (fills.finish)().unwrap())
    } else {
        (
            client
                .generate_order_status_reports(&order_cmd)
                .await
                .unwrap(),
            client.generate_fill_reports(fill_cmd).await.unwrap(),
        )
    };

    let target = GenerateOrderStatusReport::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(InstrumentId::from("BTC-USDT-SWAP.OKX")),
        None,
        Some(VenueOrderId::from("1000001")),
        None,
        None,
        None,
    );

    let report = client
        .generate_order_status_report(&target)
        .await
        .unwrap()
        .unwrap();
    let queries = state.queries.lock().await;

    assert_eq!(orders.len(), 903);
    assert_eq!(fills.len(), 400);
    assert_eq!(report.venue_order_id, VenueOrderId::from("1000001"));
    assert_eq!(report.order_status, OrderStatus::Accepted);
    assert_eq!(queries["/api/v5/trade/order::"].len(), 1);

    for (key, queries) in queries.iter().filter(|(key, _)| {
        key.contains("history") || key.contains("fills:") || key.contains("trades:")
    }) {
        assert_eq!(queries.len(), 3, "{key}");

        let cursor = if key.contains("sprd") {
            "endId"
        } else {
            "after"
        };

        let expected = match key.split(':').next().unwrap() {
            "/api/v5/trade/orders-history" => ["4000099", "4000199"],
            "/api/v5/trade/orders-algo-history" => ["5000099", "5000199"],
            "/api/v5/sprd/orders-history" => ["6000099", "6000199"],
            "/api/v5/trade/fills" | "/api/v5/trade/fills-history" | "/api/v5/sprd/trades" => {
                ["7000099", "7000199"]
            }
            other => panic!("Unexpected history query {other}"),
        };

        assert!(!queries[0].contains_key(cursor), "{key}");
        assert_eq!(
            queries[1].get(cursor).map(String::as_str),
            Some(expected[0]),
            "{key}"
        );
        assert_eq!(
            queries[2].get(cursor).map(String::as_str),
            Some(expected[1]),
            "{key}"
        );

        if key.starts_with("/api/v5/trade/orders-history:") {
            assert!(
                !queries
                    .iter()
                    .any(|query| query.contains_key("begin") || query.contains_key("end"))
            );
        }
    }
}

#[rstest]
#[tokio::test]
async fn test_local_cancel_validation_emits_correlated_denial() {
    let (mut client, mut event_rx, cache) = create_test_execution_client("http://127.0.0.1:1");
    client.start().expect("start execution client");
    let client_order_id = ClientOrderId::from("OLOCALCANCELINVALID001");
    let strategy_id = StrategyId::from("S-LOCAL-CANCEL-INVALID-001");
    let instrument_id = InstrumentId::from("BTC-USDT.OKX");
    let order = OrderTestBuilder::new(OrderType::Limit)
        .client_order_id(client_order_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1"))
        .price(Price::from("100000"))
        .build();
    cache
        .borrow_mut()
        .add_order(order, None, Some(*OKX_CLIENT_ID), false)
        .expect("cache order");

    let command = CancelOrder {
        trader_id: TraderId::from("TESTER-001"),
        client_id: Some(*OKX_CLIENT_ID),
        strategy_id,
        instrument_id,
        client_order_id,
        venue_order_id: Some(VenueOrderId::from("v-1")),
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        params: None,
        correlation_id: None,
        causation_id: None,
    };

    let cause = command.command_id;
    let before =
        serde_json::to_value(cache.borrow().order_owned(&client_order_id).unwrap()).unwrap();
    client.cancel_order(command).expect("cancel order");
    let event = tokio::time::timeout(Duration::from_secs(5), event_rx.recv())
        .await
        .expect("cancel denial timeout")
        .expect("cancel denial event");
    client.disconnect().await.expect("disconnect");
    let events = [event];

    let [ExecutionEvent::Order(OrderEventAny::CancelDenied(event))] = events.as_slice() else {
        panic!("expected one cancel denial: {events:?}")
    };

    assert_eq!(event.client_order_id, client_order_id);
    assert_eq!(event.strategy_id, strategy_id);
    assert_eq!(event.instrument_id, instrument_id);
    assert_eq!(event.venue_order_id, Some(VenueOrderId::from("v-1")));
    assert_eq!(event.causation_id, Some(cause));
    assert_eq!(
        event_rx.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty
    );
    assert_eq!(
        serde_json::to_value(cache.borrow().order_owned(&client_order_id).unwrap()).unwrap(),
        before
    );
}

#[rstest]
#[case::regular("orders")]
#[case::algo("algo")]
#[case::position("positions")]
#[tokio::test]
async fn test_filtered_execution_recovers_current_instrument(
    #[case] kind: &'static str,
    #[values("direct", "accepted", "discarded")] delivery: &str,
    #[values(false, true)] cached_definition: bool,
) {
    let queries = Arc::new(AtomicUsize::new(0));
    let query_count = Arc::clone(&queries);
    let router = Router::new()
        .route(
            "/api/v5/public/instruments",
            get(move |Query(params): Query<HashMap<String, String>>| {
                let count = Arc::clone(&query_count);

                async move {
                    assert_eq!(
                        params.get("instId").map(String::as_str),
                        Some("BTC-USDT-SWAP")
                    );
                    count.fetch_add(1, Ordering::Relaxed);
                    let mut response = load_test_data("http_get_instruments_swap.json");
                    response["data"]
                        .as_array_mut()
                        .unwrap()
                        .retain(|row| row["instId"] == "BTC-USDT-SWAP");
                    Json(response)
                }
            }),
        )
        .route(
            "/api/v5/trade/orders-pending",
            get(move || async move {
                let response =
                    current_instrument_response(kind, "orders", "http_get_orders_pending.json");
                Json(response)
            }),
        )
        .route(
            "/api/v5/trade/orders-history",
            get(|| async { Json(json!({"code":"0","msg":"","data":[]})) }),
        )
        .route(
            "/api/v5/trade/orders-algo-pending",
            get(
                move |Query(params): Query<HashMap<String, String>>| async move {
                    Json(
                        if kind == "algo"
                            && params.get("ordType").map(String::as_str) == Some("conditional")
                        {
                            load_test_data("http_get_orders_algo_pending.json")
                        } else {
                            json!({"code":"0","msg":"","data":[]})
                        },
                    )
                },
            ),
        )
        .route(
            "/api/v5/trade/orders-algo-history",
            get(|| async { Json(json!({"code":"0","msg":"","data":[]})) }),
        )
        .route(
            "/api/v5/account/positions",
            get(move || async move {
                let response =
                    current_instrument_response(kind, "positions", "http_get_positions.json");
                Json(response)
            }),
        )
        .route(
            "/api/v5/account/balance",
            get(|| async { Json(load_test_data("http_get_account_balance.json")) }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    let (mut client, _rx, cache) =
        create_test_execution_client_configured(&format!("http://{address}"), |config| {
            config.instrument_types = vec![OKXInstrumentType::Swap];
            config.instrument_families = Some(vec!["ETH-USDT".to_string()]);
        });

    if cached_definition {
        let mut raw = swap_instrument_definition("BTC-USDT-SWAP");
        raw.inst_id_code = None;
        let instrument = parse_instrument_any(&raw, None, None, UnixNanos::default())
            .unwrap()
            .unwrap();
        client.on_instrument(instrument);
    }

    let cache_sink = Rc::clone(&cache);
    let endpoint = MessagingSwitchboard::data_engine_process_data();
    msgbus::register_data_endpoint(
        endpoint,
        TypedIntoHandler::from(move |data: Data| {
            let Data::Instrument(instrument) = data else {
                panic!("Expected instrument")
            };

            cache_sink.borrow_mut().add_instrument(*instrument).unwrap();
        }),
    );

    let expected = InstrumentId::from("BTC-USDT-SWAP.OKX");

    let actual: Vec<_> = if kind == "positions" {
        let command = GeneratePositionStatusReports::new(
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let reports = if delivery == "direct" {
            client
                .generate_position_status_reports(&command)
                .await
                .unwrap()
        } else {
            let task = client
                .generate_position_status_reports_task(&command)
                .unwrap();
            finish_recovered_report(task, &cache, expected, delivery == "accepted").await
        };

        assert_eq!(
            reports.first().map(|report| report.quantity),
            (delivery != "discarded").then(|| Quantity::from("0.5"))
        );

        reports
            .into_iter()
            .map(|report| report.instrument_id)
            .collect()
    } else {
        let command = GenerateOrderStatusReports::new(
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

        let reports = if delivery == "direct" {
            client
                .generate_order_status_reports(&command)
                .await
                .unwrap()
        } else {
            let task = client.generate_order_status_reports_task(&command).unwrap();
            finish_recovered_report(task, &cache, expected, delivery == "accepted").await
        };

        reports
            .into_iter()
            .map(|report| report.instrument_id)
            .collect()
    };

    assert_eq!(
        actual,
        if delivery == "discarded" {
            vec![]
        } else {
            vec![expected]
        }
    );
    assert_eq!(queries.load(Ordering::Relaxed), 1);
    assert_eq!(
        cache.borrow().instrument(&expected).map(Instrument::id),
        (delivery != "discarded").then_some(expected)
    );
    server.abort();
}

async fn finish_recovered_report<T: 'static>(
    task: ExecutionReportTask<Vec<T>>,
    cache: &Rc<RefCell<Cache>>,
    instrument_id: InstrumentId,
    accept: bool,
) -> Vec<T> {
    task.collection.await;
    assert_eq!(cache.borrow().instrument(&instrument_id), None);

    if accept {
        (task.finish)().unwrap()
    } else {
        drop(task.finish);
        Vec::new()
    }
}

fn current_instrument_response(kind: &str, requested: &str, fixture: &str) -> Value {
    if kind == requested {
        load_test_data(fixture)
    } else {
        json!({"code":"0","msg":"","data":[]})
    }
}
