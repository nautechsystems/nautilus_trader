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

//! Integration tests for the Polymarket execution client.

use std::{cell::RefCell, collections::HashSet, rc::Rc, sync::atomic::Ordering, time::Duration};

use axum::{
    Json, Router,
    http::{HeaderMap, HeaderName, Method, StatusCode, Uri},
};
use indexmap::IndexMap;
use nautilus_common::{
    cache::Cache,
    clients::{ExecutionClient, ExecutionReportTask},
    clock::VirtualClock,
    enums::LogLevel,
    live::runner::{replace_data_event_sender, replace_system_event_sender, set_exec_event_sender},
    messages::{
        DataEvent, ExecutionEvent, ExecutionReport, SystemEvent,
        execution::{
            BatchCancelOrders, CancelAllOrders, CancelOrder, GenerateFillReports,
            GenerateFillReportsBuilder, GenerateOrderStatusReport,
            GenerateOrderStatusReportBuilder, GenerateOrderStatusReports,
            GenerateOrderStatusReportsBuilder, GeneratePositionStatusReports,
            GeneratePositionStatusReportsBuilder, ModifyOrder, QueryAccount, QueryOrder,
            SubmitOrder, SubmitOrderList, TradingCommand,
        },
        system::SocketState,
    },
    msgbus::{self, MessageBus},
    testing::wait_until_async,
};
use nautilus_core::{DurationNanos, Params, UUID4, UnixNanos, time::get_atomic_clock_realtime};
use nautilus_execution::{
    engine::{ExecutionEngine, config::ExecutionEngineConfig},
    reconciliation::generate_reconciliation_order_snapshot_events,
};
use nautilus_live::{
    ExecutionClientCore, SocketReconnectRegistry, SocketReconnectRequestOutcome,
    manager::{ExecutionManager, ExecutionManagerConfig},
};
use nautilus_model::{
    accounts::{AccountAny, cash::CashAccount},
    data::{Data, InstrumentClose},
    enums::{
        AccountType, AssetClass, InstrumentCloseType, LiquiditySide, OmsType, OrderSide,
        OrderStatus, OrderType, PositionSide, TimeInForce, TriggerType,
    },
    events::{
        AccountState, OrderDeniedReason, OrderEventAny, OrderFilled, OrderPendingCancel,
        OrderPendingUpdate, OrderUpdated,
        order::spec::{OrderFillVoidedSpec, OrderFilledSpec, OrderUpdatedSpec},
    },
    identifiers::{
        AccountId, ClientOrderId, InstrumentId, OrderListId, PositionId, StrategyId, Symbol,
        TradeId, TraderId, VenueOrderId,
    },
    instruments::{BinaryOption, Instrument, InstrumentAny},
    orders::{
        LimitOrder, MarketOrder, Order, OrderAny, OrderList, OrderTestBuilder,
        stubs::{OrderFilledTestBuilder, TestOrderEventStubs},
    },
    position::Position,
    reports::{ExecutionMassStatus, FillReport, OrderStatusReport, PositionStatusReport},
    types::{AccountBalance, Currency, Money, Price, Quantity},
};
use nautilus_polymarket::{
    common::{
        consts::{
            BATCH_ORDER_LIMIT, POLYMARKET_CLIENT_ID, POLYMARKET_PRICE_PRECISION, POLYMARKET_VENUE,
        },
        credential::Credential,
        enums::{PolymarketSignatureType, PolymarketSignerType},
    },
    config::{PolymarketExecutionClientConfig, PolymarketInstrumentProviderConfig},
    execution::{PolymarketExecutionClient, parse::make_composite_trade_id},
    http::{
        clob::PolymarketClobHttpClient, models::PolymarketOrder, query::GetBalanceAllowanceParams,
    },
    signing::eip712::{CTF_EXCHANGE, OrderSigningContext, order_hash, order_hash_with_context},
};
use rstest::rstest;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use ustr::Ustr;

use crate::mock_venue::{
    DEFAULT_ACCEPTED_ORDER_ID, TEST_CONDITION_ID, TEST_SIGNER_ADDRESS, TEST_TOKEN_ID,
    TestServerState, execution_config as create_test_exec_config,
    execution_config_with_retries as create_test_exec_config_with_retries, load_json,
    start_mock_server,
};

const OTHER_INSTRUMENT_ID: &str =
    "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-1.POLYMARKET";
const TEST_CHUNK_PRIVATE_KEY: &str =
    "0x2234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef";
const TEST_CHUNK_FAILURE_PRIVATE_KEY: &str =
    "0x4234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef";
const TEST_CHUNK_DOWNGRADE_PRIVATE_KEY: &str =
    "0x5234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef";
const TEST_CHUNK_DOWNGRADE_FAILURE_PRIVATE_KEY: &str =
    "0x6234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef";
const CANCEL_ALREADY_DONE_ORDER_ID: &str =
    "0xb816482a1234567890abcdef1234567890abcdef1234567890abcdef12345678";
const FAK_NO_MATCH_REASON: &str = concat!(
    "no orders found to match with FAK order. ",
    "FAK orders are partially filled or killed if no match is found.",
);

#[derive(Clone, Copy, Debug)]
enum ReportMode {
    Inline,
    Worker,
}

impl ReportMode {
    async fn order_status_report(
        self,
        client: &PolymarketExecutionClient,
        cmd: &GenerateOrderStatusReport,
    ) -> anyhow::Result<Option<OrderStatusReport>> {
        match self {
            Self::Inline => client.generate_order_status_report(cmd).await,
            Self::Worker => {
                finish_report_task(client.generate_order_status_report_task(cmd).unwrap()).await
            }
        }
    }

    async fn order_status_reports(
        self,
        client: &PolymarketExecutionClient,
        cmd: &GenerateOrderStatusReports,
    ) -> anyhow::Result<Vec<OrderStatusReport>> {
        match self {
            Self::Inline => client.generate_order_status_reports(cmd).await,
            Self::Worker => {
                finish_report_task(client.generate_order_status_reports_task(cmd).unwrap()).await
            }
        }
    }

    async fn fill_reports(
        self,
        client: &PolymarketExecutionClient,
        cmd: GenerateFillReports,
    ) -> anyhow::Result<Vec<FillReport>> {
        match self {
            Self::Inline => client.generate_fill_reports(cmd).await,
            Self::Worker => {
                finish_report_task(client.generate_fill_reports_task(&cmd).unwrap()).await
            }
        }
    }

    async fn position_status_reports(
        self,
        client: &PolymarketExecutionClient,
        cmd: &GeneratePositionStatusReports,
    ) -> anyhow::Result<Vec<PositionStatusReport>> {
        match self {
            Self::Inline => client.generate_position_status_reports(cmd).await,
            Self::Worker => {
                finish_report_task(client.generate_position_status_reports_task(cmd).unwrap()).await
            }
        }
    }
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

#[derive(Clone, Copy, Debug)]
enum ShutdownCancelMode {
    Individual,
    CancelAll,
    Batch,
}

#[derive(Clone, Copy, Debug)]
enum CancelChunkRetry {
    Succeeds,
    Exhausts,
    Downgrades,
}

#[derive(Clone, Copy, Debug)]
enum ShutdownAction {
    Stop,
    Disconnect,
}

fn constructed_order_response(status: &str) -> Value {
    json!({
        "errorMsg": "",
        "orderID": DEFAULT_ACCEPTED_ORDER_ID,
        "takingAmount": "",
        "makingAmount": "",
        "status": status,
        "success": true
    })
}

fn canceled_order_response(
    venue_order_id: &str,
    original_size: &str,
    size_matched: &str,
    price: &str,
) -> Value {
    json!({
        "associate_trades": [],
        "id": venue_order_id,
        "status": "CANCELED",
        "market": TEST_CONDITION_ID,
        "original_size": original_size,
        "outcome": "Yes",
        "maker_address": TEST_SIGNER_ADDRESS,
        "owner": "00000000-0000-0000-0000-000000000001",
        "price": price,
        "side": "BUY",
        "size_matched": size_matched,
        "asset_id": TEST_TOKEN_ID,
        "expiration": null,
        "order_type": "GTC",
        "created_at": 1_703_875_200_i64
    })
}

fn confirmed_taker_trade_response(
    venue_order_id: &str,
    trade_id: &str,
    size: &str,
    price: &str,
) -> Value {
    json!({
        "data": [{
            "id": trade_id,
            "taker_order_id": venue_order_id,
            "market": TEST_CONDITION_ID,
            "asset_id": TEST_TOKEN_ID,
            "side": "BUY",
            "size": size,
            "fee_rate_bps": "0",
            "price": price,
            "status": "CONFIRMED",
            "match_time": "2024-01-01T00:00:00Z",
            "last_update": "2024-01-01T00:00:10Z",
            "outcome": "Yes",
            "bucket_index": 0,
            "owner": "00000000-0000-0000-0000-000000000001",
            "maker_address": TEST_SIGNER_ADDRESS,
            "transaction_hash": "0xabc123",
            "maker_orders": [],
            "trader_side": "TAKER"
        }],
        "next_cursor": "LTE="
    })
}

fn create_test_execution_client(
    addr: std::net::SocketAddr,
) -> (
    PolymarketExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
) {
    create_test_execution_client_from_config(create_test_exec_config(addr))
}

fn create_test_execution_client_with_heartbeat(
    addr: std::net::SocketAddr,
    heartbeat_enabled: bool,
) -> (
    PolymarketExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
) {
    let mut config = create_test_exec_config(addr);
    config.heartbeat_enabled = heartbeat_enabled;
    create_test_execution_client_from_config(config)
}

fn create_test_execution_client_from_config(
    config: PolymarketExecutionClientConfig,
) -> (
    PolymarketExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
) {
    let trader_id = TraderId::from("TESTER-001");
    let account_id = AccountId::from("POLYMARKET-001");
    let client_id = *POLYMARKET_CLIENT_ID;

    let cache = Rc::new(RefCell::new(Cache::default()));

    let core = ExecutionClientCore::new(
        trader_id,
        client_id,
        *POLYMARKET_VENUE,
        OmsType::Netting,
        account_id,
        AccountType::Cash,
        None,
        cache.clone(),
    );

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    set_exec_event_sender(tx);

    let client = PolymarketExecutionClient::new(core, config).unwrap();

    (client, rx, cache)
}

fn create_test_execution_client_with_retries(
    addr: std::net::SocketAddr,
    max_retries: u32,
) -> (
    PolymarketExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
) {
    let config = create_test_exec_config_with_retries(addr, max_retries);
    create_test_execution_client_from_config(config)
}

fn add_test_account_to_cache(cache: &Rc<RefCell<Cache>>, account_id: AccountId) {
    let account_state = AccountState::new(
        account_id,
        AccountType::Cash,
        vec![AccountBalance::new(
            Money::from("1000.0 USDC"),
            Money::from("0 USDC"),
            Money::from("1000.0 USDC"),
        )],
        vec![],
        true,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        None,
    );

    let account = AccountAny::Cash(CashAccount::new(account_state, true, false));
    cache.borrow_mut().add_account(account).unwrap();
}

#[rstest]
#[tokio::test]
async fn test_report_tasks_match_inline_fields() {
    let state = TestServerState::default();
    let mut order = load_json("http_open_order.json");
    order["size_matched"] = json!("0.0000");
    *state.single_order_response.lock().await = Some(order.clone());
    *state.orders_response_override.lock().await =
        Some(json!({"data": [order], "next_cursor": "LTE="}));
    *state.trades_response_override.lock().await =
        Some(json!({"data": [load_json("http_trade_report.json")], "next_cursor": "LTE="}));
    *state.positions_response_override.lock().await = Some(json!([{
        "token_id": TEST_TOKEN_ID, "condition_id": TEST_CONDITION_ID,
        "current_size": "25.0000", "avg_price": "0.5000",
    }]));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    let instrument_id =
        InstrumentId::from(format!("{TEST_CONDITION_ID}-{TEST_TOKEN_ID}.POLYMARKET").as_str());
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    client.on_instrument(cache.borrow().instrument(&instrument_id).unwrap().clone());
    let single = GenerateOrderStatusReportBuilder::default()
        .ts_init(UnixNanos::from(1))
        .instrument_id(Some(instrument_id))
        .venue_order_id(Some(VenueOrderId::from(DEFAULT_ACCEPTED_ORDER_ID)))
        .build()
        .unwrap();
    let bulk = GenerateOrderStatusReportsBuilder::default()
        .ts_init(UnixNanos::from(1))
        .open_only(false)
        .build()
        .unwrap();
    let fills = GenerateFillReportsBuilder::default()
        .ts_init(UnixNanos::from(1))
        .build()
        .unwrap();
    let positions = GeneratePositionStatusReportsBuilder::default()
        .ts_init(UnixNanos::from(1))
        .build()
        .unwrap();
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

#[rstest]
#[case(false)]
#[case(true)]
#[tokio::test]
async fn test_report_task_recovery_uses_current_cache_after_collection(#[case] abort: bool) {
    let state = TestServerState::default();
    *state.single_order_response.lock().await = Some(Value::Null);
    *state.trades_response_override.lock().await = Some(load_json("http_empty_page.json"));
    state.single_order_request_gate.enable();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument.clone());
    let mut order = make_limit_order_at_price_and_quantity(
        "O-TASK-CURRENT",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
        Price::from("0.5000"),
        Quantity::from("10.0000"),
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, DEFAULT_ACCEPTED_ORDER_ID);

    let command = GenerateOrderStatusReport::new(
        UUID4::new(),
        UnixNanos::from(1),
        Some(instrument_id),
        Some(order.client_order_id()),
        Some(VenueOrderId::from(DEFAULT_ACCEPTED_ORDER_ID)),
        None,
        None,
        None,
    );

    let task = client.generate_order_status_report_task(&command).unwrap();
    let worker = nautilus_common::live::get_runtime().spawn(task.collection);
    wait_until_async(
        || async { state.single_order_request_gate.started() == 1 },
        Duration::from_secs(5),
    )
    .await;
    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::from("F-DURING-COLLECTION")),
        None,
        Some(Price::from("0.5000")),
        Some(Quantity::from("3.0000")),
        Some(LiquiditySide::Taker),
        Some(Money::zero(Currency::pUSD())),
        None,
        Some(client.account_id()),
    );
    cache.borrow_mut().update_order(&fill).unwrap();

    let report = if abort {
        worker.abort();
        assert!(worker.await.unwrap_err().is_cancelled());
        assert_eq!(
            (task.finish)().unwrap_err().to_string(),
            "report collection stopped without a result"
        );
        state.single_order_request_gate.release();
        state.single_order_request_gate.release();
        finish_report_task(client.generate_order_status_report_task(&command).unwrap())
            .await
            .unwrap()
            .unwrap()
    } else {
        state.single_order_request_gate.release();
        worker.await.unwrap();
        (task.finish)().unwrap().unwrap()
    };

    assert_eq!(report.client_order_id, Some(order.client_order_id()));
    assert_eq!(
        report.venue_order_id,
        VenueOrderId::from(DEFAULT_ACCEPTED_ORDER_ID)
    );
    assert_eq!(report.order_status, OrderStatus::Canceled);
    assert_eq!(report.quantity, Quantity::from("10.0000"));
    assert_eq!(report.filled_qty, Quantity::from("3.0000"));
    assert_eq!(
        report.cancel_reason.as_deref(),
        Some("ORDER_NOT_FOUND_AT_VENUE")
    );
}

#[rstest]
#[case::active(false, 6)]
#[case::terminal(true, 6)]
#[case::inexact_terminal(true, 4)]
#[tokio::test]
async fn test_report_task_reads_instrument_update_during_collection(
    #[case] terminal: bool,
    #[case] final_precision: u8,
) {
    let state = TestServerState::default();
    let mut response = load_json("http_open_order.json");
    response["size_matched"] = json!("0.0000");
    *state.single_order_response.lock().await = Some(if terminal { Value::Null } else { response });
    *state.trades_response_override.lock().await = Some(confirmed_taker_trade_response(
        DEFAULT_ACCEPTED_ORDER_ID,
        "PRECISION-FILL",
        "1.234567",
        "0.5000",
    ));
    state.single_order_request_gate.enable();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    client.on_instrument(cache.borrow().instrument(&instrument_id).unwrap().clone());

    let mut order = make_limit_order_at_price_and_quantity(
        "O-PRECISION",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
        Price::from("0.5000"),
        Quantity::from("10.0000"),
    );

    if terminal {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        submit_and_accept_order(&cache, &mut order, DEFAULT_ACCEPTED_ORDER_ID);
    }

    let command = GenerateOrderStatusReport::new(
        UUID4::new(),
        UnixNanos::from(1),
        Some(instrument_id),
        terminal.then_some(order.client_order_id()),
        Some(VenueOrderId::from(DEFAULT_ACCEPTED_ORDER_ID)),
        None,
        None,
        None,
    );

    let task = client.generate_order_status_report_task(&command).unwrap();
    let worker = nautilus_common::live::get_runtime().spawn(task.collection);
    wait_until_async(
        || async { state.single_order_request_gate.started() == 1 },
        Duration::from_secs(5),
    )
    .await;
    add_instrument_to_cache_with_tick(&cache, instrument_id, "0.01", 6);
    client.on_instrument(cache.borrow().instrument(&instrument_id).unwrap().clone());
    state.single_order_request_gate.release();
    worker.await.unwrap();

    if final_precision == 4 {
        add_instrument_to_cache_with_tick(&cache, instrument_id, "0.01", 4);
        client.on_instrument(cache.borrow().instrument(&instrument_id).unwrap().clone());
        assert_eq!(
            (task.finish)().unwrap_err().to_string(),
            "recovered fills cannot be represented exactly"
        );
        return;
    }

    let report = (task.finish)().unwrap().unwrap();
    assert_eq!(
        report.quantity,
        if terminal {
            Quantity::from("10.0000")
        } else {
            Quantity::from("100.000000")
        }
    );
    assert_eq!(
        report.filled_qty,
        if terminal {
            Quantity::from("1.234567")
        } else {
            Quantity::from("0.000000")
        }
    );
    assert_eq!(report.price, Some(Price::from("0.50")));
}

#[rstest]
#[tokio::test]
async fn test_position_report_task_uses_current_settlement_scope() {
    let state = TestServerState::default();
    *state.positions_response_override.lock().await = Some(json!([{
        "token_id": TEST_TOKEN_ID, "condition_id": TEST_CONDITION_ID,
        "current_size": "25.0000", "avg_price": "0.5000",
    }]));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    let instrument_id =
        InstrumentId::from(format!("{TEST_CONDITION_ID}-{TEST_TOKEN_ID}.POLYMARKET").as_str());
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    client.on_instrument(cache.borrow().instrument(&instrument_id).unwrap().clone());
    let command = GeneratePositionStatusReportsBuilder::default()
        .ts_init(UnixNanos::from(1))
        .build()
        .unwrap();
    let task = client
        .generate_position_status_reports_task(&command)
        .unwrap();

    nautilus_common::live::get_runtime()
        .spawn(task.collection)
        .await
        .unwrap();
    cache
        .borrow_mut()
        .add_instrument_close(InstrumentClose::new(
            instrument_id,
            Price::from("1.0000"),
            InstrumentCloseType::ContractExpired,
            UnixNanos::from(2),
            UnixNanos::from(2),
        ))
        .unwrap();
    assert_eq!((task.finish)().unwrap(), vec![]);
}

#[rstest]
#[tokio::test]
async fn test_bulk_report_task_caps_fills_using_cache_updated_after_collection() {
    let state = TestServerState::default();
    let mut response = load_json("http_open_order.json");
    response["original_size"] = json!("100.0000");
    response["size_matched"] = json!("25.0000");
    *state.orders_response_override.lock().await =
        Some(json!({"data": [response], "next_cursor": "LTE="}));
    *state.trades_response_override.lock().await = Some(load_json("http_empty_page.json"));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument.clone());
    let mut order = make_limit_order_at_price_and_quantity(
        "O-BULK-CURRENT",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
        Price::from("0.5000"),
        Quantity::from("100.0000"),
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, DEFAULT_ACCEPTED_ORDER_ID);
    let command = GenerateOrderStatusReportsBuilder::default()
        .ts_init(UnixNanos::from(1))
        .open_only(false)
        .build()
        .unwrap();
    let task = client.generate_order_status_reports_task(&command).unwrap();

    nautilus_common::live::get_runtime()
        .spawn(task.collection)
        .await
        .unwrap();
    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::from("BULK-LATE-FILL")),
        None,
        Some(Price::from("0.5000")),
        Some(Quantity::from("7.0000")),
        Some(LiquiditySide::Taker),
        Some(Money::zero(Currency::pUSD())),
        None,
        Some(client.account_id()),
    );
    cache.borrow_mut().update_order(&fill).unwrap();
    let reports = (task.finish)().unwrap();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].client_order_id, Some(order.client_order_id()));
    assert_eq!(
        reports[0].venue_order_id,
        VenueOrderId::from(DEFAULT_ACCEPTED_ORDER_ID)
    );
    assert_eq!(reports[0].quantity, Quantity::from("100.0000"));
    assert_eq!(reports[0].filled_qty, Quantity::from("7.0000"));
    assert_eq!(reports[0].order_status, OrderStatus::PartiallyFilled);
}

#[rstest]
#[case::in_scope(false, false)]
#[case::instrument_filter(true, false)]
#[case::load_ids(false, true)]
#[tokio::test]
async fn test_position_report_task_rejects_balance_that_becomes_reportable(
    #[case] filtered: bool,
    #[case] load_ids: bool,
) {
    let state = TestServerState::default();
    *state.positions_response_override.lock().await = Some(json!([{
        "token_id": TEST_TOKEN_ID, "condition_id": TEST_CONDITION_ID,
        "current_size": "25.0000", "avg_price": "0.5000", "redeemable": true,
    }]));
    let addr = start_mock_server(state).await;
    let other = InstrumentId::from(format!("{TEST_CONDITION_ID}-999.POLYMARKET").as_str());
    let mut config = create_test_exec_config(addr);
    if load_ids {
        config.instrument_config = Some(PolymarketInstrumentProviderConfig {
            load_ids: Some(vec![other]),
            ..Default::default()
        });
    }

    let (mut client, _rx, cache) = create_test_execution_client_from_config(config);
    let instrument_id =
        InstrumentId::from(format!("{TEST_CONDITION_ID}-{TEST_TOKEN_ID}.POLYMARKET").as_str());
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument.clone());
    let command = GeneratePositionStatusReportsBuilder::default()
        .ts_init(UnixNanos::from(1))
        .instrument_id(filtered.then_some(other))
        .build()
        .unwrap();
    let task = client
        .generate_position_status_reports_task(&command)
        .unwrap();

    nautilus_common::live::get_runtime()
        .spawn(task.collection)
        .await
        .unwrap();
    let order = make_limit_order_at_price_and_quantity(
        "O-REOPENED-POSITION",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
        Price::from("0.5000"),
        Quantity::from("25.0000"),
    );
    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::from("POSITION-LATE-FILL")),
        None,
        Some(Price::from("0.5000")),
        Some(Quantity::from("25.0000")),
        Some(LiquiditySide::Taker),
        Some(Money::zero(Currency::pUSD())),
        None,
        Some(client.account_id()),
    );

    let OrderEventAny::Filled(fill) = fill else {
        panic!("expected fill")
    };

    let position = Position::new(&instrument, fill);
    cache
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();
    let result = (task.finish)();

    if filtered || load_ids {
        assert_eq!(result.unwrap(), vec![]);
    } else {
        assert_eq!(
            result.unwrap_err().to_string(),
            "Polymarket balance became reportable during collection; retry position reports"
        );
    }
}

#[rstest]
#[tokio::test]
async fn test_exec_client_creation() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (client, _rx, _cache) = create_test_execution_client(addr);

    assert_eq!(client.client_id(), *POLYMARKET_CLIENT_ID);
    assert_eq!(client.account_id(), AccountId::from("POLYMARKET-001"));
    assert_eq!(client.venue(), *POLYMARKET_VENUE);
    assert_eq!(client.oms_type(), OmsType::Netting);
}

#[rstest]
#[tokio::test]
async fn test_exec_client_does_not_provide_bulk_position_coverage() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (client, _rx, _cache) = create_test_execution_client(addr);

    assert!(!client.provides_bulk_position_coverage(InstrumentId::from("TEST-TOKEN.POLYMARKET")));
}

#[rstest]
#[tokio::test]
async fn test_exec_client_poly1271_requires_distinct_funder() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let trader_id = TraderId::from("TESTER-001");
    let account_id = AccountId::from("POLYMARKET-001");
    let cache = Rc::new(RefCell::new(Cache::default()));

    let core = ExecutionClientCore::new(
        trader_id,
        *POLYMARKET_CLIENT_ID,
        *POLYMARKET_VENUE,
        OmsType::Netting,
        account_id,
        AccountType::Cash,
        None,
        cache,
    );

    let mut config = create_test_exec_config(addr);
    config.signature_type = PolymarketSignatureType::Poly1271;
    config.funder = Some(TEST_SIGNER_ADDRESS.to_string());

    let error = PolymarketExecutionClient::new(core, config).unwrap_err();

    assert!(
        error.to_string().contains(
            "Poly1271 signature type requires a funder distinct from the signing address"
        )
    );
}

#[rstest]
#[tokio::test]
async fn test_exec_client_poly1271_uses_signer_for_api_auth() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let trader_id = TraderId::from("TESTER-001");
    let account_id = AccountId::from("POLYMARKET-001");
    let cache = Rc::new(RefCell::new(Cache::default()));

    let core = ExecutionClientCore::new(
        trader_id,
        *POLYMARKET_CLIENT_ID,
        *POLYMARKET_VENUE,
        OmsType::Netting,
        account_id,
        AccountType::Cash,
        None,
        cache,
    );

    let mut config = create_test_exec_config(addr);
    let funder = "0x1111111111111111111111111111111111111111".to_string();
    config.signature_type = PolymarketSignatureType::Poly1271;
    config.funder = Some(funder.clone());

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_exec_event_sender(tx);
    let mut client = PolymarketExecutionClient::new(core, config).unwrap();
    client.start().unwrap();

    let cmd = QueryAccount::new(
        TraderId::from("TESTER-001"),
        Some(*POLYMARKET_CLIENT_ID),
        AccountId::from("POLYMARKET-001"),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    client.query_account(cmd).unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    let headers = state.last_headers.lock().await;

    assert!(
        matches!(event, ExecutionEvent::Account(_)),
        "Expected Account event, was {event:?}"
    );
    assert_eq!(
        headers.get("poly_address").map(String::as_str),
        Some(TEST_SIGNER_ADDRESS),
    );
}

#[rstest]
#[tokio::test]
async fn test_exec_client_not_connected_initially() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (client, _rx, _cache) = create_test_execution_client(addr);

    assert!(!client.is_connected());
}

#[rstest]
#[tokio::test]
async fn test_connect_emits_user_socket_state_change() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (system_tx, mut system_rx) = tokio::sync::mpsc::unbounded_channel();
    replace_system_event_sender(system_tx);
    let registry = SocketReconnectRegistry::default();
    let (mut client, _exec_rx, cache) = registry.scope(|| create_test_execution_client(addr));
    add_test_account_to_cache(&cache, AccountId::from("POLYMARKET-001"));
    client.start().expect("start execution client");

    client.connect().await.expect("connect execution client");

    let event = tokio::time::timeout(Duration::from_secs(5), system_rx.recv())
        .await
        .expect("wait for socket state change")
        .expect("system event channel closed");
    let SystemEvent::SocketState(change) = event;
    let endpoint = ustr::Ustr::from("polymarket-user-streams");
    let handle = registry.handle(*POLYMARKET_CLIENT_ID, endpoint).unwrap();

    assert_eq!(change.client_id, *POLYMARKET_CLIENT_ID);
    assert_eq!(change.venue, Some(*POLYMARKET_VENUE));
    assert_eq!(change.endpoint, endpoint);
    assert_eq!(change.state, SocketState::Connected);
    assert_eq!(
        handle.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted
    );

    let event = tokio::time::timeout(Duration::from_secs(5), system_rx.recv())
        .await
        .expect("wait for socket state change")
        .expect("system event channel closed");
    let SystemEvent::SocketState(change) = event;
    assert_eq!(change.client_id, *POLYMARKET_CLIENT_ID);
    assert_eq!(change.venue, Some(*POLYMARKET_VENUE));
    assert_eq!(change.endpoint, endpoint);
    assert_eq!(change.state, SocketState::Disconnected);

    client
        .disconnect()
        .await
        .expect("disconnect execution client");
    assert!(registry.handle(*POLYMARKET_CLIENT_ID, endpoint).is_none());
}

#[rstest]
#[case::taker(LiquiditySide::Taker, "0.224 pUSD")]
#[case::maker(LiquiditySide::Maker, "0 pUSD")]
fn test_calculate_commission_returns_fee_in_quote_currency(
    #[case] liquidity_side: LiquiditySide,
    #[case] expected: &str,
) {
    let (client, _rx, _cache) = create_test_execution_client("127.0.0.1:1".parse().unwrap());
    let mut binary = nautilus_model::instruments::stubs::binary_option();
    binary.currency = Currency::pUSD();

    let info = Params::new(
        [(
            "fee_schedule".into(),
            json!({"rate": "0.07", "exponent": "2"}),
        )]
        .into(),
    );

    binary.info = Some(info);
    let instrument = InstrumentAny::BinaryOption(binary);

    let commission = client
        .calculate_commission(
            &instrument,
            Quantity::from("125.000000"),
            Price::from("0.2000"),
            liquidity_side,
        )
        .unwrap();

    assert_eq!(commission, Some(Money::from(expected)));
}

#[rstest]
#[case::malformed_spender(json!({
    "balance": "37506152",
    "allowances": {"exchange": "1000"},
}))]
#[case::missing_allowance_metadata(json!({"balance": "37506152"}))]
#[case::legacy_singular_allowance(json!({
    "balance": "37506152",
    "allowance": "1000",
}))]
#[tokio::test]
async fn test_connect_checks_v2_before_websocket_and_uses_balance_projection(
    #[case] balance_response: Value,
) {
    let state = TestServerState::default();
    *state.balance_response.lock().await = balance_response;
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("POLYMARKET-001"));
    client.start().unwrap();

    client.connect().await.unwrap();

    assert!(client.is_connected());
    assert_eq!(
        state.startup_request_paths.lock().await.as_slice(),
        ["/version", "/ws", "/balance-allowance"]
    );
    assert_eq!(
        state.balance_queries.lock().await.as_slice(),
        [std::collections::HashMap::from([
            ("asset_type".to_string(), "COLLATERAL".to_string()),
            ("signature_type".to_string(), "0".to_string()),
        ])]
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_connect_rejects_unexpected_clob_version_before_startup() {
    let state = TestServerState::default();
    *state.version_response.lock().await = json!({"version": 1});
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, _cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let error = client.connect().await.unwrap_err();

    assert_eq!(
        error.to_string(),
        "Polymarket CLOB service version 1 is unsupported; expected service version 2"
    );
    assert!(!client.is_connected());
    assert_eq!(
        state.startup_request_paths.lock().await.as_slice(),
        ["/version"]
    );
}

#[rstest]
#[case::invalid_shape(StatusCode::OK, json!({"version": "2"}), "invalid type")]
#[case::http_error(
    StatusCode::SERVICE_UNAVAILABLE,
    json!({"error": "version unavailable"}),
    "HTTP error 503: version unavailable"
)]
#[tokio::test]
async fn test_connect_fails_closed_on_invalid_version_response(
    #[case] status: StatusCode,
    #[case] response: Value,
    #[case] expected_error: &str,
) {
    let state = TestServerState::default();
    *state.version_response_status.lock().await = status;
    *state.version_response.lock().await = response;
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, _cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let error = client.connect().await.unwrap_err();
    let error = format!("{error:#}");

    assert!(error.contains("failed to query Polymarket CLOB service version"));
    assert!(error.contains(expected_error), "unexpected error: {error}");
    assert!(!client.is_connected());
    assert_eq!(
        state.startup_request_paths.lock().await.as_slice(),
        ["/version"]
    );
}

#[rstest]
#[tokio::test]
async fn test_heartbeat_disabled_preserves_connection_behavior() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("POLYMARKET-001"));
    client.start().unwrap();

    client.connect().await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;

    assert!(client.is_connected());
    assert_eq!(state.heartbeat_post_count.load(Ordering::Acquire), 0);

    client.disconnect().await.unwrap();
    assert!(!client.is_connected());
}

#[rstest]
#[tokio::test]
async fn test_heartbeat_starts_after_readiness_and_prevents_duplicate_tasks() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client_with_heartbeat(addr, true);
    client.start().unwrap();

    let mut connect = Box::pin(client.connect());
    assert!(
        tokio::time::timeout(Duration::from_millis(100), connect.as_mut())
            .await
            .is_err()
    );
    assert_eq!(state.heartbeat_post_count.load(Ordering::Acquire), 0);

    add_test_account_to_cache(&cache, AccountId::from("POLYMARKET-001"));
    connect.await.unwrap();
    await_heartbeat_posts(&state, 1, Duration::from_secs(1)).await;
    await_execution_healthy(&client, Duration::from_secs(1)).await;
    assert!(client.is_connected());
    assert_eq!(
        state.last_body.lock().await.as_ref(),
        Some(&json!({"heartbeat_id": ""})),
    );

    client.connect().await.unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(state.heartbeat_post_count.load(Ordering::Acquire), 1);

    await_heartbeat_posts(&state, 2, Duration::from_secs(5)).await;
    assert_eq!(state.heartbeat_post_count.load(Ordering::Acquire), 2);
    assert_eq!(
        state.last_body.lock().await.as_ref(),
        Some(&json!({"heartbeat_id": "heartbeat-next"})),
    );

    client.disconnect().await.unwrap();
    assert!(!client.is_connected());

    client.connect().await.unwrap();
    await_heartbeat_posts(&state, 3, Duration::from_secs(1)).await;
    await_execution_healthy(&client, Duration::from_secs(1)).await;
    assert!(client.is_connected());
    assert_eq!(state.heartbeat_post_count.load(Ordering::Acquire), 3);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_heartbeat_resynchronizes_immediately_with_replacement_id() {
    let state = TestServerState::default();
    state
        .heartbeat_resynchronize_remaining
        .store(1, Ordering::Release);
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client_with_heartbeat(addr, true);
    add_test_account_to_cache(&cache, AccountId::from("POLYMARKET-001"));
    client.start().unwrap();

    client.connect().await.unwrap();
    await_heartbeat_posts(&state, 2, Duration::from_secs(1)).await;
    await_execution_healthy(&client, Duration::from_secs(1)).await;

    assert!(client.is_connected());
    assert_eq!(state.heartbeat_post_count.load(Ordering::Acquire), 2);
    assert_eq!(
        state.last_body.lock().await.as_ref(),
        Some(&json!({"heartbeat_id": "heartbeat-resynchronized"})),
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_repeated_heartbeat_resynchronization_marks_execution_unhealthy() {
    let state = TestServerState::default();
    state
        .heartbeat_resynchronize_remaining
        .store(2, Ordering::Release);
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client_with_heartbeat(addr, true);
    add_test_account_to_cache(&cache, AccountId::from("POLYMARKET-001"));
    client.start().unwrap();

    client.connect().await.unwrap();
    await_heartbeat_posts(&state, 2, Duration::from_secs(1)).await;
    await_execution_unhealthy(&client, Duration::from_secs(1)).await;

    assert_eq!(state.heartbeat_post_count.load(Ordering::Acquire), 2);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_disconnect_cancels_and_awaits_in_flight_heartbeat() {
    let state = TestServerState::default();
    state.heartbeat_request_gate.enable();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client_with_heartbeat(addr, true);
    add_test_account_to_cache(&cache, AccountId::from("POLYMARKET-001"));
    client.start().unwrap();
    client.connect().await.unwrap();
    wait_until_async(
        || {
            let state = state.clone();
            async move { state.heartbeat_request_gate.started() == 1 }
        },
        Duration::from_secs(1),
    )
    .await;

    assert!(!client.is_connected());

    let result = tokio::time::timeout(Duration::from_secs(1), client.disconnect()).await;
    state.heartbeat_request_gate.release();

    assert!(result.is_ok());
    assert!(result.unwrap().is_ok());
    assert!(!client.is_connected());
    assert_eq!(state.heartbeat_post_count.load(Ordering::Acquire), 1);
}

#[rstest]
#[tokio::test]
async fn test_heartbeat_authentication_failure_marks_execution_unhealthy() {
    let state = TestServerState::default();
    *state.heartbeat_response_status.lock().await = StatusCode::UNAUTHORIZED;
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client_with_heartbeat(addr, true);
    add_test_account_to_cache(&cache, AccountId::from("POLYMARKET-001"));
    client.start().unwrap();

    client.connect().await.unwrap();
    await_heartbeat_posts(&state, 1, Duration::from_secs(1)).await;
    await_execution_unhealthy(&client, Duration::from_secs(1)).await;

    assert_eq!(state.heartbeat_post_count.load(Ordering::Acquire), 1);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_heartbeat_venue_rejection_marks_execution_unhealthy() {
    let state = TestServerState::default();
    *state.heartbeat_response.lock().await = json!({"status": "rejected"});
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client_with_heartbeat(addr, true);
    add_test_account_to_cache(&cache, AccountId::from("POLYMARKET-001"));
    client.start().unwrap();

    client.connect().await.unwrap();
    await_heartbeat_posts(&state, 1, Duration::from_secs(1)).await;
    await_execution_unhealthy(&client, Duration::from_secs(1)).await;

    assert_eq!(state.heartbeat_post_count.load(Ordering::Acquire), 1);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_repeated_heartbeat_request_failure_marks_execution_unhealthy() {
    let state = TestServerState::default();
    *state.heartbeat_response_status.lock().await = StatusCode::INTERNAL_SERVER_ERROR;
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client_with_heartbeat(addr, true);
    add_test_account_to_cache(&cache, AccountId::from("POLYMARKET-001"));
    client.start().unwrap();

    client.connect().await.unwrap();
    await_heartbeat_posts(&state, 2, Duration::from_secs(1)).await;
    await_execution_unhealthy(&client, Duration::from_secs(1)).await;

    assert_eq!(state.heartbeat_post_count.load(Ordering::Acquire), 2);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_heartbeat_success_resets_consecutive_request_failures() {
    let state = TestServerState::default();
    state.heartbeat_response_statuses.lock().await.extend([
        StatusCode::INTERNAL_SERVER_ERROR,
        StatusCode::OK,
        StatusCode::INTERNAL_SERVER_ERROR,
        StatusCode::OK,
    ]);
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client_with_heartbeat(addr, true);
    add_test_account_to_cache(&cache, AccountId::from("POLYMARKET-001"));
    client.start().unwrap();

    client.connect().await.unwrap();
    await_heartbeat_posts(&state, 4, Duration::from_secs(6)).await;
    await_execution_healthy(&client, Duration::from_secs(1)).await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    assert!(client.is_connected());
    assert_eq!(state.heartbeat_post_count.load(Ordering::Acquire), 4);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_heartbeat_rate_limit_waits_for_retry_after() {
    let state = TestServerState::default();
    state.heartbeat_response_statuses.lock().await.extend([
        StatusCode::OK,
        StatusCode::TOO_MANY_REQUESTS,
        StatusCode::OK,
    ]);
    let mut response_headers = HeaderMap::new();
    response_headers.insert(HeaderName::from_static("retry-after"), "2".parse().unwrap());
    *state.heartbeat_response_headers.lock().await = response_headers;
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client_with_heartbeat(addr, true);
    add_test_account_to_cache(&cache, AccountId::from("POLYMARKET-001"));
    client.start().unwrap();
    client.connect().await.unwrap();
    await_heartbeat_posts(&state, 1, Duration::from_secs(1)).await;
    await_execution_healthy(&client, Duration::from_secs(1)).await;

    await_heartbeat_posts(&state, 2, Duration::from_secs(6)).await;
    await_heartbeat_posts(&state, 3, Duration::from_secs(3)).await;
    await_execution_healthy(&client, Duration::from_secs(1)).await;
    let post_times = state.heartbeat_post_times.lock().await.clone();

    assert_eq!(post_times.len(), 3);
    assert!(post_times[2].duration_since(post_times[1]) >= Duration::from_secs(2));
    assert_eq!(state.heartbeat_post_count.load(Ordering::Acquire), 3);
    assert!(client.is_connected());

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_heartbeat_rate_limit_past_safety_deadline_marks_execution_unhealthy() {
    let state = TestServerState::default();
    state
        .heartbeat_response_statuses
        .lock()
        .await
        .extend([StatusCode::OK, StatusCode::TOO_MANY_REQUESTS]);
    let mut response_headers = HeaderMap::new();
    response_headers.insert(HeaderName::from_static("retry-after"), "6".parse().unwrap());
    *state.heartbeat_response_headers.lock().await = response_headers;
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client_with_heartbeat(addr, true);
    add_test_account_to_cache(&cache, AccountId::from("POLYMARKET-001"));
    client.start().unwrap();
    client.connect().await.unwrap();
    await_heartbeat_posts(&state, 1, Duration::from_secs(1)).await;
    await_execution_healthy(&client, Duration::from_secs(1)).await;

    await_heartbeat_posts(&state, 2, Duration::from_secs(6)).await;
    await_execution_unhealthy(&client, Duration::from_secs(1)).await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    assert!(!client.is_connected());
    assert_eq!(state.heartbeat_post_count.load(Ordering::Acquire), 2);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_repeated_heartbeat_request_timeout_marks_execution_unhealthy() {
    let state = TestServerState::default();
    state.heartbeat_request_gate.enable();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client_with_heartbeat(addr, true);
    add_test_account_to_cache(&cache, AccountId::from("POLYMARKET-001"));
    client.start().unwrap();

    client.connect().await.unwrap();
    await_heartbeat_posts(&state, 2, Duration::from_secs(5)).await;
    tokio::time::sleep(Duration::from_secs(5)).await;

    let started = state.heartbeat_request_gate.started();
    for _ in 0..started {
        state.heartbeat_request_gate.release();
    }

    assert_eq!(started, 2);
    assert_eq!(state.heartbeat_post_count.load(Ordering::Acquire), 2);
    assert!(!client.is_connected());

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_heartbeat_request_deadline_marks_execution_unhealthy() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client_with_heartbeat(addr, true);
    add_test_account_to_cache(&cache, AccountId::from("POLYMARKET-001"));
    client.start().unwrap();
    client.connect().await.unwrap();
    await_heartbeat_posts(&state, 1, Duration::from_secs(1)).await;
    await_execution_healthy(&client, Duration::from_secs(1)).await;
    state.heartbeat_request_gate.enable();

    await_heartbeat_posts(&state, 2, Duration::from_secs(6)).await;
    await_execution_unhealthy(&client, Duration::from_secs(6)).await;

    let started = state.heartbeat_request_gate.started();
    for _ in 0..started {
        state.heartbeat_request_gate.release();
    }

    assert_eq!(started, 1);
    assert_eq!(state.heartbeat_post_count.load(Ordering::Acquire), 2);
    assert!(!client.is_connected());

    client.disconnect().await.unwrap();
}

async fn await_heartbeat_posts(state: &TestServerState, expected: usize, timeout: Duration) {
    wait_until_async(
        || {
            let state = state.clone();
            async move { state.heartbeat_post_count.load(Ordering::Acquire) >= expected }
        },
        timeout,
    )
    .await;
}

async fn await_execution_unhealthy(client: &PolymarketExecutionClient, timeout: Duration) {
    wait_until_async(|| async { !client.is_connected() }, timeout).await;
}

async fn await_execution_healthy(client: &PolymarketExecutionClient, timeout: Duration) {
    wait_until_async(|| async { client.is_connected() }, timeout).await;
}

#[rstest]
#[tokio::test]
async fn test_exec_client_get_account_none_initially() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (client, _rx, _cache) = create_test_execution_client(addr);

    assert!(client.get_account().is_none());
}

#[rstest]
#[tokio::test]
async fn test_exec_client_get_account_after_cache_add() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (client, _rx, cache) = create_test_execution_client(addr);

    add_test_account_to_cache(&cache, AccountId::from("POLYMARKET-001"));

    assert!(client.get_account().is_some());
}

#[rstest]
#[tokio::test]
async fn test_generate_order_status_reports_errors_on_in_scope_unmapped_order(
    #[values(ReportMode::Inline, ReportMode::Worker)] mode: ReportMode,
) {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (client, _rx, _cache) = create_test_execution_client(addr);

    let cmd = GenerateOrderStatusReports {
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        open_only: false,
        instrument_id: None,
        start: None,
        end: None,
        params: None,
        log_receipt_level: LogLevel::Info,
        correlation_id: None,
        causation_id: None,
    };

    let error = mode
        .order_status_reports(&client, &cmd)
        .await
        .expect_err("in-scope open-order miss must fail");

    assert!(error.to_string().contains("unmapped in-scope open order"));
}

#[rstest]
#[case(None, false, false)]
#[case(Some("unknown"), false, false)]
#[case(Some("v2"), true, false)]
#[case(Some("v2"), true, true)]
#[tokio::test]
async fn test_mass_status_skips_unsupported_markets(
    #[case] version: Option<&str>,
    #[case] combo: bool,
    #[case] cached: bool,
    #[values(false, true)] same_condition: bool,
) {
    let state = TestServerState::default();

    let unsupported_condition = if same_condition {
        TEST_CONDITION_ID
    } else {
        "0xunsupported"
    };

    let unsupported_asset = if combo {
        "1356938545749799165119972480570561420155507632800475359837393562592731987968"
    } else {
        "999"
    };

    let mut market = load_json("clob_market_response.json");
    market["condition_id"] = json!(unsupported_condition);
    market["version"] = json!(version);
    if combo {
        market["tokens"][0]["token_id"] = json!(unsupported_asset);
    }

    state
        .market_responses
        .lock()
        .await
        .insert(unsupported_condition.into(), (StatusCode::OK, market));
    let supported_order = load_json("http_open_orders_page.json")["data"][0].clone();
    let mut unsupported_order = supported_order.clone();
    unsupported_order["id"] = json!("unsupported-order");
    unsupported_order["market"] = json!(unsupported_condition);
    unsupported_order["asset_id"] = json!(unsupported_asset);
    *state.orders_response_override.lock().await =
        Some(json!({"data": [unsupported_order, supported_order], "next_cursor": "LTE="}));
    *state.trades_response_override.lock().await = Some(json!({"data": [], "next_cursor": "LTE="}));
    *state.positions_response_override.lock().await = Some(json!([
        {"token_id": unsupported_asset, "condition_id": unsupported_condition, "current_size": "7.125", "avg_price": "0.37"},
        {"token_id": TEST_TOKEN_ID, "condition_id": TEST_CONDITION_ID, "current_size": "13.25", "avg_price": "0.625"}
    ]));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    let instrument_id =
        InstrumentId::from(format!("{TEST_CONDITION_ID}-{TEST_TOKEN_ID}.POLYMARKET").as_str());
    add_instrument_to_cache_with_binding(
        &cache,
        instrument_id,
        (TEST_TOKEN_ID, TEST_CONDITION_ID, "Yes"),
        "0.0001",
        6,
    );
    client.on_instrument(cache.borrow().instrument(&instrument_id).unwrap().clone());

    if cached {
        let unsupported_id = InstrumentId::from(
            format!("{unsupported_condition}-{unsupported_asset}.POLYMARKET").as_str(),
        );
        add_instrument_to_cache_with_binding(
            &cache,
            unsupported_id,
            (unsupported_asset, unsupported_condition, "Yes"),
            "0.0001",
            6,
        );
        configure_market_protocol(&mut client, &cache, &state, unsupported_id, "v2").await;
    }

    let report = client.generate_mass_status(None).await.unwrap().unwrap();
    let orders = report.order_reports();
    let positions = report.position_reports();
    assert_eq!(orders.len(), 1);
    assert_eq!(orders.values().next().unwrap().instrument_id, instrument_id);
    assert_eq!(positions.len(), 1);
    let positions = positions.values().flatten().collect::<Vec<_>>();
    assert_eq!(positions.len(), 1);
    let position = positions[0];
    assert_eq!(position.instrument_id, instrument_id);
    assert_eq!(position.quantity.as_decimal(), dec!(13.25));
    assert_eq!(position.avg_px_open, Some(dec!(0.625)));

    let orders = client
        .generate_order_status_reports(&GenerateOrderStatusReports {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            open_only: true,
            instrument_id: None,
            start: None,
            end: None,
            params: None,
            log_receipt_level: LogLevel::Info,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .unwrap();

    let positions = client
        .generate_position_status_reports(&GeneratePositionStatusReports {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: None,
            start: None,
            end: None,
            params: None,
            log_receipt_level: LogLevel::Info,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .unwrap();

    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].instrument_id, instrument_id);
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].instrument_id, instrument_id);
    assert_eq!(positions[0].quantity.as_decimal(), dec!(13.25));
    assert_eq!(positions[0].avg_px_open, Some(dec!(0.625)));
    assert_eq!(
        *state.market_queries.lock().await,
        if cached {
            vec![]
        } else {
            vec![unsupported_condition; 4]
        }
    );
}

#[rstest]
#[case::transport(
    StatusCode::INTERNAL_SERVER_ERROR,
    "0xunknown",
    "failed to check market protocol for 0xunknown"
)]
#[case::mismatched(
    StatusCode::OK,
    "0xwrong",
    "CLOB market condition 0xwrong does not match requested condition 0xunknown"
)]
#[tokio::test]
async fn test_unknown_market_protocol_lookup_fails_closed(
    #[case] status: StatusCode,
    #[case] returned_condition: &str,
    #[case] expected: &str,
    #[values(false, true)] position: bool,
) {
    let state = TestServerState::default();
    let mut market = load_json("clob_market_response.json");
    market["version"] = json!("v2");
    market["condition_id"] = json!(returned_condition);
    state
        .market_responses
        .lock()
        .await
        .insert("0xunknown".into(), (status, market));
    let mut order = load_json("http_open_orders_page.json")["data"][0].clone();
    order["market"] = json!("0xunknown");
    order["asset_id"] = json!("999");
    *state.orders_response_override.lock().await =
        Some(json!({"data": if position { vec![] } else { vec![order] }, "next_cursor": "LTE="}));
    *state.trades_response_override.lock().await = Some(json!({"data": [], "next_cursor": "LTE="}));
    *state.positions_response_override.lock().await = Some(if position {
        json!([
            {"token_id": "999", "condition_id": "0xunknown", "current_size": "7.125", "avg_price": "0.37"}
        ])
    } else {
        json!([])
    });

    let addr = start_mock_server(state.clone()).await;
    let (client, _rx, _cache) = create_test_execution_client(addr);
    let error = client.generate_mass_status(None).await.unwrap_err();
    assert_eq!(error.to_string(), expected);
    assert_eq!(*state.market_queries.lock().await, vec!["0xunknown"]);
}

#[rstest]
#[tokio::test]
async fn test_generate_order_status_reports_drops_foreign_open_order(
    #[values(ReportMode::Inline, ReportMode::Worker)] mode: ReportMode,
) {
    let state = TestServerState::default();
    let mut order = load_json("http_open_orders_page.json")["data"][0].clone();
    order["maker_address"] = json!("0x1111111111111111111111111111111111111111");
    order["owner"] = json!("foreign-api-key");
    order["asset_id"] = json!("foreign-unmapped-token");
    *state.orders_response_override.lock().await = Some(json!({
        "data": [order],
        "next_cursor": "LTE=",
    }));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let reports = mode
        .order_status_reports(
            &client,
            &GenerateOrderStatusReports {
                command_id: UUID4::new(),
                ts_init: UnixNanos::default(),
                open_only: false,
                instrument_id: None,
                start: None,
                end: None,
                params: None,
                log_receipt_level: LogLevel::Info,
                correlation_id: None,
                causation_id: None,
            },
        )
        .await
        .expect("foreign open order is outside local report scope");

    assert!(reports.is_empty());
    assert!(state.market_queries.lock().await.is_empty());
}

#[rstest]
#[tokio::test]
async fn test_generate_order_status_reports_explicit_target_ignores_load_ids_scope(
    #[values(ReportMode::Inline, ReportMode::Worker)] mode: ReportMode,
) {
    let state = TestServerState::default();
    let mut order = load_json("http_open_orders_page.json")["data"][0].clone();
    order["size_matched"] = json!("0.0000");
    *state.orders_response_override.lock().await = Some(json!({
        "data": [order],
        "next_cursor": "LTE=",
    }));
    let addr = start_mock_server(state).await;
    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    let mut config = create_test_exec_config(addr);
    config.instrument_config = Some(PolymarketInstrumentProviderConfig {
        load_ids: Some(vec![InstrumentId::from(OTHER_INSTRUMENT_ID)]),
        ..Default::default()
    });

    let (mut client, _rx, cache) = create_test_execution_client_from_config(config);
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let reports = mode
        .order_status_reports(
            &client,
            &GenerateOrderStatusReports {
                command_id: UUID4::new(),
                ts_init: UnixNanos::default(),
                open_only: false,
                instrument_id: Some(instrument_id),
                start: None,
                end: None,
                params: None,
                log_receipt_level: LogLevel::Info,
                correlation_id: None,
                causation_id: None,
            },
        )
        .await
        .expect("an explicit order target is independent of collection load_ids scope");

    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].instrument_id, instrument_id);
}

#[rstest]
#[tokio::test]
async fn test_generate_fill_reports_explicit_target_ignores_load_ids_scope(
    #[values(ReportMode::Inline, ReportMode::Worker)] mode: ReportMode,
) {
    let state = TestServerState::default();
    *state.trades_response_override.lock().await = Some(json!({
        "data": [load_json("http_trade_report.json")],
        "next_cursor": "LTE=",
    }));
    let addr = start_mock_server(state.clone()).await;
    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    let mut config = create_test_exec_config(addr);
    config.instrument_config = Some(PolymarketInstrumentProviderConfig {
        load_ids: Some(vec![InstrumentId::from(OTHER_INSTRUMENT_ID)]),
        ..Default::default()
    });

    let (mut client, _rx, cache) = create_test_execution_client_from_config(config);
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let reports = mode
        .fill_reports(
            &client,
            GenerateFillReports {
                command_id: UUID4::new(),
                ts_init: UnixNanos::default(),
                instrument_id: Some(instrument_id),
                venue_order_id: None,
                start: None,
                end: None,
                params: None,
                log_receipt_level: LogLevel::Info,
                correlation_id: None,
                causation_id: None,
            },
        )
        .await
        .expect("an explicit fill target is independent of collection load_ids scope");

    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].instrument_id, instrument_id);
    assert_market_trades_query(&state).await;
}

// A resting BUY whose earlier crossing fill beat its limit has fills above its signed size while
// still live, so the cached quantity was raised to those fills.
#[rstest]
#[tokio::test]
async fn test_generate_order_status_reports_accepts_raised_buy_qty(
    #[values(ReportMode::Inline, ReportMode::Worker)] mode: ReportMode,
) {
    let state = TestServerState::default();
    let mut venue_order = load_json("http_open_orders_page.json")["data"][0].clone();
    venue_order["original_size"] = json!("9.0000");
    venue_order["size_matched"] = json!("9.0400");
    let venue_order_id = venue_order["id"].as_str().unwrap().to_string();
    *state.orders_response_override.lock().await = Some(json!({
        "data": [venue_order],
        "next_cursor": "LTE=",
    }));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument.clone());

    let mut order = make_limit_order_at_price_and_quantity(
        "O-RAISED-BUY",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
        Price::from("0.6000"),
        Quantity::from("9.0000"),
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, &venue_order_id);

    let raised = OrderEventAny::Updated(OrderUpdated::new(
        order.trader_id(),
        order.strategy_id(),
        instrument_id,
        order.client_order_id(),
        Quantity::from("9.0400"),
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        false,
        order.venue_order_id(),
        order.account_id(),
        None,
        None,
        None,
        false,
        None,
    ));
    order = cache.borrow_mut().update_order(&raised).unwrap();
    let filled = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::from("raised-buy-fill")),
        None,
        Some(Price::from("0.5800")),
        Some(Quantity::from("9.0400")),
        Some(LiquiditySide::Taker),
        None,
        None,
        Some(AccountId::from("POLYMARKET-001")),
    );
    cache.borrow_mut().update_order(&filled).unwrap();

    let reports = mode
        .order_status_reports(
            &client,
            &GenerateOrderStatusReports {
                command_id: UUID4::new(),
                ts_init: UnixNanos::default(),
                open_only: false,
                instrument_id: Some(instrument_id),
                start: None,
                end: None,
                params: None,
                log_receipt_level: LogLevel::Info,
                correlation_id: None,
                causation_id: None,
            },
        )
        .await
        .expect("a raised BUY quantity must not fail the collection");

    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].quantity, Quantity::from("9.0400"));
    assert_eq!(reports[0].filled_qty, Quantity::from("9.0400"));
}

#[rstest]
#[tokio::test]
async fn test_generate_order_status_reports_rejects_wrong_condition(
    #[values(ReportMode::Inline, ReportMode::Worker)] mode: ReportMode,
) {
    let state = TestServerState::default();
    let mut order = load_json("http_open_orders_page.json")["data"][0].clone();
    order["market"] = json!("0x1111111111111111111111111111111111111111111111111111111111111111");
    *state.orders_response_override.lock().await = Some(json!({
        "data": [order],
        "next_cursor": "LTE=",
    }));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let error = mode
        .order_status_reports(
            &client,
            &GenerateOrderStatusReports {
                command_id: UUID4::new(),
                ts_init: UnixNanos::default(),
                open_only: false,
                instrument_id: Some(instrument_id),
                start: None,
                end: None,
                params: None,
                log_receipt_level: LogLevel::Info,
                correlation_id: None,
                causation_id: None,
            },
        )
        .await
        .expect_err("owned open order with contradictory condition must fail");

    assert!(error.to_string().contains("condition"));
}

#[rstest]
#[case::zero("0.0000")]
#[case::one("1.0000")]
#[case::overprecision("0.50001")]
#[tokio::test]
async fn test_generate_order_status_reports_rejects_invalid_price(
    #[case] price: &str,
    #[values(ReportMode::Inline, ReportMode::Worker)] mode: ReportMode,
) {
    let state = TestServerState::default();
    let mut order = load_json("http_open_orders_page.json")["data"][0].clone();
    order["price"] = json!(price);
    *state.orders_response_override.lock().await = Some(json!({
        "data": [order],
        "next_cursor": "LTE=",
    }));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let error = mode
        .order_status_reports(
            &client,
            &GenerateOrderStatusReports {
                command_id: UUID4::new(),
                ts_init: UnixNanos::default(),
                open_only: false,
                instrument_id: Some(instrument_id),
                start: None,
                end: None,
                params: None,
                log_receipt_level: LogLevel::Info,
                correlation_id: None,
                causation_id: None,
            },
        )
        .await
        .expect_err("invalid selected order price must fail the complete operation");

    assert!(
        error.to_string().contains("price"),
        "unexpected error: {error}"
    );
}

#[rstest]
#[tokio::test]
async fn test_generate_order_status_reports_rejects_created_at_overflow() {
    let state = TestServerState::default();
    let mut order = load_json("http_open_orders_page.json")["data"][0].clone();
    order["created_at"] = json!(u64::MAX);
    *state.orders_response_override.lock().await = Some(json!({
        "data": [order],
        "next_cursor": "LTE=",
    }));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let error = client
        .generate_order_status_reports(&GenerateOrderStatusReports {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            open_only: false,
            instrument_id: Some(instrument_id),
            start: None,
            end: None,
            params: None,
            log_receipt_level: LogLevel::Info,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .expect_err("overflowing selected order created_at must fail the complete operation");

    assert!(
        error.to_string().contains("created_at"),
        "unexpected error: {error}"
    );
}

#[rstest]
#[tokio::test]
async fn test_generate_order_status_reports_rejects_invalid_selected_order_id() {
    let state = TestServerState::default();
    let mut order = load_json("http_open_orders_page.json")["data"][0].clone();
    order["id"] = json!("invalid-🦀-order");
    *state.orders_response_override.lock().await = Some(json!({
        "data": [order],
        "next_cursor": "LTE=",
    }));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let error = client
        .generate_order_status_reports(&GenerateOrderStatusReports {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            open_only: false,
            instrument_id: Some(instrument_id),
            start: None,
            end: None,
            params: None,
            log_receipt_level: LogLevel::Info,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .expect_err("invalid selected order ID must return an error instead of panicking");

    assert!(error.to_string().contains("venue order ID"));
}

#[rstest]
#[tokio::test]
async fn test_generate_order_status_reports_reconciles_identical_duplicate_order_id(
    #[values(ReportMode::Inline, ReportMode::Worker)] mode: ReportMode,
) {
    let state = TestServerState::default();
    let order = load_json("http_open_orders_page.json")["data"][0].clone();
    *state.orders_response_override.lock().await = Some(json!({
        "data": [order.clone(), order],
        "next_cursor": "LTE=",
    }));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let reports = mode
        .order_status_reports(
            &client,
            &GenerateOrderStatusReports {
                command_id: UUID4::new(),
                ts_init: UnixNanos::default(),
                open_only: false,
                instrument_id: Some(instrument_id),
                start: None,
                end: None,
                params: None,
                log_receipt_level: LogLevel::Info,
                correlation_id: None,
                causation_id: None,
            },
        )
        .await
        .expect("an identical repeated order row is idempotent");

    assert_eq!(reports.len(), 1);
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_rejects_contradictory_duplicate_order_id() {
    let state = TestServerState::default();
    let order = load_json("http_open_orders_page.json")["data"][0].clone();
    let mut duplicate = order.clone();
    duplicate["price"] = json!("0.7000");
    *state.orders_response_override.lock().await = Some(json!({
        "data": [order, duplicate],
        "next_cursor": "LTE=",
    }));
    *state.trades_response_override.lock().await = Some(json!({
        "data": [],
        "next_cursor": "LTE=",
    }));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let error = client
        .generate_mass_status(None)
        .await
        .expect_err("mass status must reject contradictory duplicate order identity");

    assert!(error.to_string().contains("contradictory evidence"));
}

#[rstest]
#[tokio::test]
async fn test_generate_order_status_reports_ignores_unselected_duplicate_order_id() {
    let other_token = "99999999999999999999999999999999999999999999999999999999999999999";
    let other_condition = "0x9999999999999999999999999999999999999999999999999999999999999999";
    let state = TestServerState::default();
    let order = load_json("http_open_orders_page.json")["data"][0].clone();
    let mut foreign = order.clone();
    foreign["maker_address"] = json!("0x1111111111111111111111111111111111111111");
    foreign["owner"] = json!("foreign-api-key");
    let mut wrong_instrument = order.clone();
    wrong_instrument["asset_id"] = json!(other_token);
    wrong_instrument["market"] = json!(other_condition);
    let mut unmapped = order.clone();
    unmapped["asset_id"] =
        json!("88888888888888888888888888888888888888888888888888888888888888888");
    unmapped["market"] =
        json!("0x8888888888888888888888888888888888888888888888888888888888888888");
    *state.orders_response_override.lock().await = Some(json!({
        "data": [foreign, wrong_instrument, unmapped, order],
        "next_cursor": "LTE=",
    }));
    let addr = start_mock_server(state.clone()).await;
    let instrument_id =
        InstrumentId::from(format!("{TEST_CONDITION_ID}-{TEST_TOKEN_ID}.POLYMARKET"));
    let mut config = create_test_exec_config(addr);
    config.instrument_config = Some(PolymarketInstrumentProviderConfig {
        load_ids: Some(vec![instrument_id]),
        ..Default::default()
    });

    let (mut client, _rx, cache) = create_test_execution_client_from_config(config);
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let other_instrument_id = InstrumentId::from("OTHER-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_binding(
        &cache,
        other_instrument_id,
        (other_token, other_condition, "Yes"),
        "0.0001",
        4,
    );
    let other = cache
        .borrow()
        .instrument(&other_instrument_id)
        .unwrap()
        .clone();
    client.on_instrument(other);

    let reports = client
        .generate_order_status_reports(&GenerateOrderStatusReports {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            open_only: false,
            instrument_id: Some(instrument_id),
            start: None,
            end: None,
            params: None,
            log_receipt_level: LogLevel::Info,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .expect("foreign, unmapped, and filtered rows must not poison local order identity");

    assert_eq!(reports.len(), 1);
    assert!(state.market_queries.lock().await.is_empty());
}

#[rstest]
#[tokio::test]
async fn test_generate_order_status_reports_recovers_confirmed_rest_fill(
    #[values(ReportMode::Inline, ReportMode::Worker)] mode: ReportMode,
) {
    let venue_order_id_str = "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12";
    let state = TestServerState::default();
    let mut order = load_json("http_open_orders_page.json")["data"][0].clone();
    order["id"] = Value::String(venue_order_id_str.to_string());
    order["status"] = Value::String("MATCHED".to_string());
    order["original_size"] = Value::String("10.0000".to_string());
    order["size_matched"] = Value::String("10.0000".to_string());
    *state.orders_response_override.lock().await = Some(json!({
        "data": [order],
        "next_cursor": "LTE=",
    }));
    *state.trades_response_override.lock().await = Some(recovery_trades_response(
        venue_order_id_str,
        "10.0000",
        "0.5000",
    ));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);
    let mut cached_order = make_limit_order(
        "O-OPEN-CHECK-CONFIRMED",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(cached_order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut cached_order, venue_order_id_str);

    let cmd = GenerateOrderStatusReports {
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        open_only: false,
        instrument_id: Some(instrument_id),
        start: Some(UnixNanos::from(2_000_000_000_000_000_000_u64)),
        end: Some(UnixNanos::from(2_000_000_100_000_000_000_u64)),
        params: None,
        log_receipt_level: LogLevel::Info,
        correlation_id: None,
        causation_id: None,
    };

    let reports = mode.order_status_reports(&client, &cmd).await.unwrap();

    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].order_status, OrderStatus::Filled);
    assert_eq!(reports[0].filled_qty, Quantity::from("10.0000"));
    assert_market_trades_query(&state).await;
}

#[rstest]
#[tokio::test]
async fn test_generate_order_status_reports_rejects_contradictory_confirmed_rest_fill(
    #[values(ReportMode::Inline, ReportMode::Worker)] mode: ReportMode,
) {
    let venue_order_id_str = "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12";
    let state = TestServerState::default();
    let mut order = load_json("http_open_orders_page.json")["data"][0].clone();
    order["id"] = Value::String(venue_order_id_str.to_string());
    order["status"] = Value::String("MATCHED".to_string());
    order["original_size"] = Value::String("10.0000".to_string());
    order["size_matched"] = Value::String("10.0000".to_string());
    *state.orders_response_override.lock().await = Some(json!({
        "data": [order],
        "next_cursor": "LTE=",
    }));
    let mut trades = recovery_trades_response(venue_order_id_str, "10.0000", "0.5000");
    let mut contradictory = trades["data"][0].clone();
    contradictory["id"] = json!("trade-contradictory-condition");
    contradictory["market"] =
        json!("0x1111111111111111111111111111111111111111111111111111111111111111");
    trades["data"]
        .as_array_mut()
        .expect("trade page data array")
        .push(contradictory);
    *state.trades_response_override.lock().await = Some(trades);
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let error = mode
        .order_status_reports(
            &client,
            &GenerateOrderStatusReports {
                command_id: UUID4::new(),
                ts_init: UnixNanos::default(),
                open_only: false,
                instrument_id: Some(instrument_id),
                start: None,
                end: None,
                params: None,
                log_receipt_level: LogLevel::Info,
                correlation_id: None,
                causation_id: None,
            },
        )
        .await
        .expect_err("contradictory owned fill evidence must fail the plural report operation");

    assert!(error.to_string().contains("condition"));
}

#[rstest]
#[case::taker_buy(
    false,
    OrderSide::Buy,
    false,
    "0.050000",
    ("7.000000", "11.000000"),
    true,
    None
)]
#[case::maker_buy(
    true,
    OrderSide::Buy,
    false,
    "0.000000",
    ("7.000000", "11.000000"),
    true,
    Some(Value::Null)
)]
#[case::taker_sell(
    false,
    OrderSide::Sell,
    false,
    "0.050000",
    ("7.000000", "3.000000"),
    true,
    Some(json!([]))
)]
#[case::maker_sell(
    true,
    OrderSide::Sell,
    false,
    "0.000000",
    ("7.000000", "3.000000"),
    true,
    None
)]
#[case::session_taker(
    false,
    OrderSide::Buy,
    true,
    "0.050000",
    ("0.000000", "4.000000"),
    true,
    Some(json!(["trade-recovery", "trade-recovery"]))
)]
#[case::session_maker(
    true,
    OrderSide::Buy,
    true,
    "0.000000",
    ("0.000000", "4.000000"),
    true,
    Some(json!(["trade-recovery", "trade-recovery"]))
)]
#[case::in_window(
    false,
    OrderSide::Buy,
    false,
    "0.050000",
    ("7.000000", "11.000000"),
    false,
    Some(json!([]))
)]
#[tokio::test]
async fn test_generate_mass_status_recovers_open_order_history_before_completion(
    #[case] maker: bool,
    #[case] side: OrderSide,
    #[case] session: bool,
    #[case] commission: &str,
    #[case] position_quantities: (&str, &str),
    #[case] pre_window: bool,
    #[case] associations: Option<Value>,
) {
    let (startup_qty, completed_qty) = position_quantities;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let match_secs = now - if pre_window { 7200 } else { 30 };
    let state = TestServerState::default();
    state.trades_filter_after.store(true, Ordering::Release);
    let mut order = load_json("http_open_orders_page.json")["data"][0].clone();
    if !session {
        order["maker_address"] = json!(TEST_SIGNER_ADDRESS);
    }

    order["original_size"] = json!("8.000000");
    order["size_matched"] = json!("4.000000");
    order["side"] = json!(side.to_string());
    order["created_at"] = json!(now - 10800);
    let has_associations = associations
        .as_ref()
        .and_then(Value::as_array)
        .is_some_and(|ids| !ids.is_empty());
    let fields = order.as_object_mut().unwrap();
    fields.remove("associate_trades");
    fields.extend(associations.map(|ids| ("associate_trades".to_string(), ids)));
    let venue_order_id = order["id"].as_str().unwrap().to_string();
    let mut trades = recovery_trades_response(&venue_order_id, "4.000000", "0.5000");
    trades["data"][0]["match_time"] = json!(match_secs.to_string());
    trades["data"][0]["side"] = json!(side.to_string());
    if maker {
        set_recovery_trade_role(&mut trades, &venue_order_id, true);
        trades["data"][0]["side"] = json!(match side {
            OrderSide::Buy => "SELL",
            OrderSide::Sell => "BUY",
        });
        trades["data"][0]["maker_orders"][0]["side"] = json!(side.to_string());
        trades["data"][0]["maker_orders"][0]["matched_amount"] = json!("4.000000");
    }

    if pre_window {
        let duplicate = trades["data"][0].clone();
        let mut unrelated = duplicate.clone();
        unrelated["id"] = json!("unrelated-history");
        unrelated["taker_order_id"] = json!("unrelated-taker");
        if maker {
            unrelated["maker_orders"][0]["order_id"] = json!("unrelated-maker");
        }

        trades["data"]
            .as_array_mut()
            .unwrap()
            .extend([duplicate, unrelated]);
    }

    *state.orders_response_override.lock().await = Some(json!({
        "data": [order.clone()], "next_cursor": "LTE=",
    }));
    *state.trades_response_override.lock().await = Some(trades.clone());
    // Three shares belong to other, older orders
    *state.positions_response_override.lock().await = Some(json!([{
        "token_id": TEST_TOKEN_ID, "condition_id": TEST_CONDITION_ID,
        "current_size": "7.000000", "avg_price": "0.5000",
    }]));
    let addr = start_mock_server(state.clone()).await;
    let mut config = create_test_exec_config(addr);
    if session {
        config.signer_type = PolymarketSignerType::Session;
        config.signature_type = PolymarketSignatureType::Poly1271;
        config.funder = Some(order["maker_address"].as_str().unwrap().to_string());
    }

    let (mut client, _rx, cache) = create_test_execution_client_from_config(config);
    let account_id = AccountId::from("POLYMARKET-001");
    add_test_account_to_cache(&cache, account_id);
    let instrument_id =
        InstrumentId::from(format!("{TEST_CONDITION_ID}-{TEST_TOKEN_ID}.POLYMARKET").as_str());
    add_instrument_to_cache_with_tick_and_taker_fee(&cache, instrument_id, "0.01", 6, dec!(0.05));
    client.on_instrument(cache.borrow().instrument(&instrument_id).unwrap().clone());
    let mass_status = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();
    let queries = state.trade_queries.lock().await.clone();

    let wallet = if session {
        order["maker_address"].as_str().unwrap()
    } else {
        TEST_SIGNER_ADDRESS
    };

    assert_eq!(queries.len(), if pre_window { 2 } else { 1 });
    assert!(queries[0].contains_key("after"));
    assert_eq!(queries[0]["maker_address"], wallet);

    if pre_window && has_associations {
        assert_eq!(
            queries[1].get("id").map(String::as_str),
            Some("trade-recovery")
        );
        assert!(!queries[1].contains_key("after"));
        assert!(!queries[1].contains_key("before"));
    } else if pre_window {
        assert!(!queries[1].contains_key("maker_address"));
        assert_eq!(queries[1]["market"], TEST_CONDITION_ID);
        assert_eq!(queries[1]["after"], (now - 10801).to_string());
        assert_eq!(
            queries[1]["before"].parse::<u64>().unwrap(),
            queries[0]["after"].parse::<u64>().unwrap() + 2,
        );
        assert!(!queries[1].contains_key("id"));
    }

    assert_eq!(mass_status.position_reports().is_empty(), session);
    assert_eq!(
        mass_status.fill_reports()[&VenueOrderId::from(venue_order_id.as_str())].len(),
        1
    );
    let old_fill =
        mass_status.fill_reports()[&VenueOrderId::from(venue_order_id.as_str())][0].clone();
    assert_eq!(
        old_fill.trade_id,
        TradeId::from(if maker {
            "trade-recovery-00000001"
        } else {
            "trade-recovery"
        })
    );
    assert_eq!(old_fill.order_side, side);
    assert_eq!(old_fill.last_qty, Quantity::from("4.000000"));
    assert_eq!(old_fill.last_px, Price::from("0.5000"));
    assert_eq!(
        old_fill.commission,
        Money::from(format!("{commission} pUSD").as_str())
    );
    assert_eq!(
        old_fill.ts_event,
        UnixNanos::from(match_secs * 1_000_000_000)
    );
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let mut manager = ExecutionManager::new(
        clock.clone(),
        cache.clone(),
        ExecutionManagerConfig::default(),
    )
    .unwrap();
    let mut engine = ExecutionEngine::new(clock, cache.clone(), None);
    engine.register_client(Box::new(client)).unwrap();
    let engine = Rc::new(RefCell::new(engine));
    let result = manager.reconcile_execution_mass_status(&mass_status, &engine);
    assert!(result.unresolved_positions.is_empty());
    let client_order_id = ClientOrderId::from(venue_order_id.as_str());

    {
        let cache = cache.borrow();
        let order = cache.order(&client_order_id).unwrap();
        assert_eq!(order.filled_qty(), Quantity::from("4.000000"));
        assert_eq!(order.status(), OrderStatus::PartiallyFilled);
        assert_eq!(order.avg_px(), Some(dec!(0.5)));
        assert_eq!(order.trade_ids(), vec![&old_fill.trade_id]);
        assert_eq!(
            order.commissions().values().copied().collect::<Vec<_>>(),
            vec![old_fill.commission]
        );
        let positions =
            cache.positions_open(None, Some(&instrument_id), None, Some(&account_id), None);

        if session {
            assert_eq!(positions.len(), 0);
        } else {
            assert_eq!(positions.len(), 1);
            assert_eq!(positions[0].quantity, Quantity::from(startup_qty));
        }
    }

    let mut engine = Rc::try_unwrap(engine)
        .unwrap_or_else(|_| panic!("test owns the engine outside synchronous reconciliation"))
        .into_inner();
    let replay = engine
        .generate_mass_status(&POLYMARKET_CLIENT_ID, Some(60))
        .await
        .unwrap()
        .unwrap();
    assert!(replay.reports_complete());
    assert_eq!(state.trade_queries.lock().await.len(), queries.len() + 1);
    let engine = Rc::new(RefCell::new(engine));
    let mut restarted = ExecutionManager::new(
        Rc::new(RefCell::new(VirtualClock::new())),
        cache.clone(),
        ExecutionManagerConfig::default(),
    )
    .unwrap();
    assert!(
        restarted
            .reconcile_execution_mass_status(&replay, &engine)
            .unresolved_positions
            .is_empty()
    );
    let mut engine = Rc::try_unwrap(engine)
        .unwrap_or_else(|_| panic!("test owns the engine outside synchronous reconciliation"))
        .into_inner();
    order["status"] = json!("MATCHED");
    order["size_matched"] = json!("8.000000");
    let mut completion = trades["data"][0].clone();
    completion["id"] = json!("trade-completion");
    completion["match_time"] = json!((now - 1).to_string());
    completion["price"] = json!("0.6000");
    if maker {
        completion["maker_orders"][0]["price"] = json!("0.6000");
    }

    trades["data"].as_array_mut().unwrap().push(completion);
    *state.orders_response_override.lock().await =
        Some(json!({"data": [order], "next_cursor": "LTE="}));
    *state.trades_response_override.lock().await = Some(trades);
    let completed = engine
        .generate_mass_status(&POLYMARKET_CLIENT_ID, Some(60))
        .await
        .unwrap()
        .unwrap();
    let report = completed.order_reports()[&VenueOrderId::from(venue_order_id.as_str())].clone();
    let fills = completed.fill_reports()[&VenueOrderId::from(venue_order_id.as_str())].clone();

    let completion_id = TradeId::from(if maker {
        "trade-completion-00000001"
    } else {
        "trade-completion"
    });

    let completion_fill = fills
        .iter()
        .find(|fill| fill.trade_id == completion_id)
        .unwrap();
    assert_eq!(completion_fill.last_qty, Quantity::from("4.000000"));
    assert_eq!(completion_fill.last_px, Price::from("0.6000"));
    assert_eq!(
        completion_fill.commission,
        Money::from(if maker {
            "0.000000 pUSD"
        } else {
            "0.048000 pUSD"
        })
    );

    engine.reconcile_order_with_fills(&report, &fills);
    engine.reconcile_order_with_fills(&report, &fills);
    engine.reconcile_fill_report(&old_fill);
    let cache = cache.borrow();
    let order = cache.order(&client_order_id).unwrap();
    assert_eq!(order.quantity(), Quantity::from("8.000000"));
    assert_eq!(order.filled_qty(), Quantity::from("8.000000"));
    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(order.avg_px(), Some(dec!(0.55)));
    assert_eq!(order.trade_ids(), vec![&old_fill.trade_id, &completion_id]);
    assert_eq!(
        order.commissions().values().copied().collect::<Vec<_>>(),
        vec![old_fill.commission + completion_fill.commission]
    );
    let positions = cache.positions_open(None, Some(&instrument_id), None, Some(&account_id), None);
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].quantity, Quantity::from(completed_qty));
    assert_eq!(
        positions[0].commissions(),
        vec![if session {
            completion_fill.commission
        } else {
            old_fill.commission + completion_fill.commission
        }]
    );
}

#[rstest]
#[case::window_taker(false, "4.000000", "2.000000", "2.000000", "0.6000", false)]
#[case::window_maker(true, "4.000000", "2.000000", "2.000000", "0.6000", false)]
#[case::combined_taker(false, "4.000000", "2.000000", "6.000000", "0.5333", true)]
#[case::combined_precision(true, "0.000050", "1.000000", "1.0000", "0.6000", true)]
#[tokio::test]
async fn test_generate_mass_status_preserves_closed_order_alignment_with_recovered_history(
    #[case] maker: bool,
    #[case] historical_qty: &str,
    #[case] current_qty: &str,
    #[case] wallet_qty: &str,
    #[case] wallet_avg: &str,
    #[case] combined: bool,
) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let state = TestServerState::default();
    state.trades_filter_after.store(true, Ordering::Release);
    let mut order = load_json("http_open_orders_page.json")["data"][0].clone();
    order["original_size"] = json!("8.000000");
    order["size_matched"] = json!(historical_qty);
    order["created_at"] = json!(now - 10800);
    order["associate_trades"] = json!(["trade-recovery"]);
    let order_id = order["id"].as_str().unwrap().to_string();
    let mut history = recovery_trades_response(&order_id, historical_qty, "0.5000");
    history["data"][0]["match_time"] = json!((now - 7200).to_string());
    if maker {
        set_recovery_trade_role(&mut history, &order_id, true);
        history["data"][0]["side"] = json!("SELL");
        history["data"][0]["maker_orders"][0]["side"] = json!("BUY");
        history["data"][0]["maker_orders"][0]["matched_amount"] = json!(historical_qty);
    }

    let mut current =
        recovery_trades_response("closed-buy", current_qty, "0.6000")["data"][0].clone();
    current["id"] = json!("trade-current");
    current["match_time"] = json!((now - 30).to_string());
    history["data"].as_array_mut().unwrap().push(current);
    *state.orders_response_override.lock().await =
        Some(json!({"data": [order], "next_cursor": "LTE="}));
    *state.trades_response_override.lock().await = Some(history);
    *state.positions_response_override.lock().await = Some(json!([{
        "token_id": TEST_TOKEN_ID, "condition_id": TEST_CONDITION_ID,
        "current_size": wallet_qty, "avg_price": wallet_avg,
    }]));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    let account_id = AccountId::from("POLYMARKET-001");
    add_test_account_to_cache(&cache, account_id);
    let instrument_id =
        InstrumentId::from(format!("{TEST_CONDITION_ID}-{TEST_TOKEN_ID}.POLYMARKET").as_str());
    add_instrument_to_cache_with_tick_and_taker_fee(&cache, instrument_id, "0.01", 6, dec!(0.05));
    client.on_instrument(cache.borrow().instrument(&instrument_id).unwrap().clone());
    let historical_qty = Quantity::from(historical_qty);
    let current_qty = Quantity::from(current_qty);
    let position_qty = if combined {
        historical_qty + current_qty
    } else {
        current_qty
    };

    let position_avg = if combined {
        (historical_qty.as_decimal() * dec!(0.5) + current_qty.as_decimal() * dec!(0.6))
            / position_qty.as_decimal()
    } else {
        dec!(0.6)
    };

    let old_id = if maker {
        make_composite_trade_id("trade-recovery", &order_id)
    } else {
        TradeId::from("trade-recovery")
    };

    let old_fee = Money::from(if maker {
        "0.000000 pUSD"
    } else {
        "0.050000 pUSD"
    });

    let current_id = TradeId::from("trade-current");

    let current_fee = Money::from(if current_qty == Quantity::from("2.000000") {
        "0.024000 pUSD"
    } else {
        "0.012000 pUSD"
    });

    let mass = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(mass.order_reports().len(), 2);
    assert_eq!(
        mass.order_reports()[&VenueOrderId::from("closed-buy")].filled_qty,
        current_qty
    );
    assert_eq!(
        mass.position_reports()[&instrument_id][0].quantity,
        position_qty
    );
    assert_eq!(
        mass.position_reports()[&instrument_id][0].avg_px_open,
        Some(position_avg)
    );
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let mut engine = ExecutionEngine::new(clock.clone(), cache.clone(), None);
    engine.register_client(Box::new(client)).unwrap();
    let engine = Rc::new(RefCell::new(engine));
    let mut manager = ExecutionManager::new(
        clock.clone(),
        cache.clone(),
        ExecutionManagerConfig::default(),
    )
    .unwrap();
    assert!(
        manager
            .reconcile_execution_mass_status(&mass, &engine)
            .unresolved_positions
            .is_empty()
    );
    let mut restarted =
        ExecutionManager::new(clock, cache.clone(), ExecutionManagerConfig::default()).unwrap();
    assert!(
        restarted
            .reconcile_execution_mass_status(&mass, &engine)
            .unresolved_positions
            .is_empty()
    );
    let cache = cache.borrow();
    for (venue_id, qty, trade_id, fee, price) in [
        (
            order_id.as_str(),
            historical_qty,
            old_id,
            old_fee,
            dec!(0.5),
        ),
        (
            "closed-buy",
            current_qty,
            current_id,
            current_fee,
            dec!(0.6),
        ),
    ] {
        let order = cache.order(&ClientOrderId::from(venue_id)).unwrap();
        assert_eq!(order.filled_qty(), qty);
        assert_eq!(order.trade_ids(), vec![&trade_id]);
        assert_eq!(order.avg_px(), Some(price));
        assert_eq!(
            order.commissions().values().copied().collect::<Vec<_>>(),
            vec![fee]
        );
    }

    let positions = cache.positions_open(None, Some(&instrument_id), None, Some(&account_id), None);
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].quantity, position_qty);
    let mut trade_ids = positions[0].trade_ids();
    trade_ids.sort();

    let mut expected_ids = if combined {
        vec![old_id, current_id]
    } else {
        vec![current_id]
    };

    expected_ids.sort();
    assert_eq!(trade_ids, expected_ids);
    assert_eq!(
        positions[0].commissions(),
        vec![
            current_fee
                + if combined {
                    old_fee
                } else {
                    Money::zero(Currency::pUSD())
                }
        ]
    );
}

#[rstest]
#[case::bounded(true)]
#[case::unbounded(false)]
#[tokio::test]
async fn test_generate_mass_status_recovers_distinct_maker_legs_once(#[case] bounded: bool) {
    let state = TestServerState::default();
    state.trades_filter_after.store(true, Ordering::Release);
    let mut first = load_json("http_open_orders_page.json")["data"][0].clone();
    first["maker_address"] = json!(TEST_SIGNER_ADDRESS);
    first["size_matched"] = json!("4.0000");
    first["associate_trades"] = json!(["trade-recovery"]);
    let first_id = first["id"].as_str().unwrap().to_string();
    let mut second = first.clone();
    second["id"] = json!("0xaaaa000000000000000000000000000000000000000000000000000000000002");
    second["size_matched"] = json!("3.0000");
    let second_id = second["id"].as_str().unwrap().to_string();
    let mut foreign = first.clone();
    foreign["id"] = json!("foreign-order");
    foreign["owner"] = json!("foreign-owner");
    foreign["maker_address"] = json!("foreign-maker");
    foreign["associate_trades"] = json!(["missing-foreign-trade"]);
    let mut trades = recovery_trades_response(&first_id, "7.0000", "0.5000");
    set_recovery_trade_role(&mut trades, &first_id, true);
    trades["data"][0]["side"] = json!("SELL");
    let mut leg = trades["data"][0]["maker_orders"][0].clone();
    leg["side"] = json!("BUY");
    leg["matched_amount"] = json!("4.0000");
    let mut other = leg.clone();
    other["order_id"] = json!(second_id);
    other["matched_amount"] = json!("3.0000");
    other["price"] = json!("0.6000");
    trades["data"][0]["maker_orders"] = json!([leg, other]);
    *state.orders_response_override.lock().await =
        Some(json!({"data": [first, second, foreign], "next_cursor": "LTE="}));
    *state.trades_response_override.lock().await = Some(trades);
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    client.on_instrument(cache.borrow().instrument(&instrument_id).unwrap().clone());
    let mass = client
        .generate_mass_status(bounded.then_some(60))
        .await
        .unwrap()
        .unwrap();
    let queries = state.trade_queries.lock().await;
    assert_eq!(queries.len(), if bounded { 2 } else { 1 });
    assert_eq!(mass.order_reports().len(), 2);
    assert_eq!(mass.fill_reports().len(), 2);
    let fills = mass.fill_reports();

    for (order_id, quantity, price, trade_id) in [
        (first_id, "4.0000", "0.5000", "trade-recovery-00000001"),
        (second_id, "3.0000", "0.6000", "trade-recovery-00000002"),
    ] {
        let venue_order_id = VenueOrderId::from(order_id);
        let leg = &fills[&venue_order_id];
        assert_eq!(leg.len(), 1);
        let fill = &leg[0];
        assert_eq!(fill.account_id, AccountId::from("POLYMARKET-001"));
        assert_eq!(fill.instrument_id, instrument_id);
        assert_eq!(fill.venue_order_id, venue_order_id);
        assert_eq!(fill.trade_id, TradeId::from(trade_id));
        assert_eq!(fill.order_side, OrderSide::Buy);
        assert_eq!(fill.last_qty, Quantity::from(quantity));
        assert_eq!(fill.last_px, Price::from(price));
        assert_eq!(fill.commission, Money::zero(Currency::pUSD()));
        assert_eq!(fill.liquidity_side, LiquiditySide::Maker);
        assert_eq!(fill.ts_event, UnixNanos::from(1_704_067_200_000_000_000));
        assert_eq!(
            mass.order_reports()[&venue_order_id].filled_qty,
            Quantity::from(quantity)
        );
    }
}

#[rstest]
#[case::taker_pre_window(false, true)]
#[case::maker_pre_window(true, true)]
#[case::taker_in_window(false, false)]
#[case::maker_in_window(true, false)]
#[tokio::test]
async fn test_generate_mass_status_preserves_cached_closed_lifecycle(
    #[case] maker: bool,
    #[case] pre_window: bool,
) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();

    let old_age = if pre_window { 7200 } else { 400 };
    let close_age = if pre_window { 5400 } else { 300 };
    let state = TestServerState::default();
    state.trades_filter_after.store(true, Ordering::Release);
    let mut order = load_json("http_open_orders_page.json")["data"][0].clone();
    order["maker_address"] = json!(TEST_SIGNER_ADDRESS);
    order["original_size"] = json!("8.000000");
    order["size_matched"] = json!("6.000000");
    order["created_at"] = json!(now - 10800);
    order["associate_trades"] = json!(["trade-recovery", "trade-reopened"]);
    let order_id = order["id"].as_str().unwrap().to_string();
    let mut history = recovery_trades_response(&order_id, "4.000000", "0.5000");
    history["data"][0]["match_time"] = json!((now - old_age).to_string());
    if maker {
        set_recovery_trade_role(&mut history, &order_id, true);
        history["data"][0]["side"] = json!("SELL");
        history["data"][0]["maker_orders"][0]["side"] = json!("BUY");
        history["data"][0]["maker_orders"][0]["matched_amount"] = json!("4.000000");
    }

    let mut reopened = history["data"][0].clone();
    reopened["id"] = json!("trade-reopened");
    reopened["size"] = json!("2.000000");
    reopened["price"] = json!("0.6000");
    reopened["match_time"] = json!((now - 60).to_string());
    if maker {
        reopened["maker_orders"][0]["matched_amount"] = json!("2.000000");
        reopened["maker_orders"][0]["price"] = json!("0.6000");
    }

    let mut closing =
        recovery_trades_response("closed-sell", "4.000000", "0.5000")["data"][0].clone();
    closing["id"] = json!("trade-closing");
    closing["side"] = json!("SELL");
    closing["match_time"] = json!((now - close_age).to_string());
    history["data"]
        .as_array_mut()
        .unwrap()
        .extend([closing, reopened]);
    *state.orders_response_override.lock().await =
        Some(json!({"data": [order], "next_cursor": "LTE="}));
    *state.trades_response_override.lock().await = Some(history);
    *state.positions_response_override.lock().await = Some(json!([{
        "token_id": TEST_TOKEN_ID, "condition_id": TEST_CONDITION_ID,
        "current_size": "2.000000", "avg_price": "0.6000",
    }]));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    let account_id = AccountId::from("POLYMARKET-001");
    add_test_account_to_cache(&cache, account_id);
    let instrument_id =
        InstrumentId::from(format!("{TEST_CONDITION_ID}-{TEST_TOKEN_ID}.POLYMARKET").as_str());
    add_instrument_to_cache_with_tick_and_taker_fee(&cache, instrument_id, "0.01", 6, dec!(0.05));
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument.clone());
    let position_id = PositionId::from("P-CLOSED");

    let old_id = if maker {
        make_composite_trade_id("trade-recovery", &order_id)
    } else {
        TradeId::from("trade-recovery")
    };

    let old_fee = Money::from(if maker {
        "0.000000 pUSD"
    } else {
        "0.050000 pUSD"
    });

    let new_fee = Money::from(if maker {
        "0.000000 pUSD"
    } else {
        "0.024000 pUSD"
    });

    let mut fills = Vec::new();

    for (client_id, venue_id, side, quantity, trade_id, commission, age) in [
        (
            "O-RESTING",
            order_id.as_str(),
            OrderSide::Buy,
            "8.000000",
            old_id,
            old_fee,
            old_age,
        ),
        (
            "O-CLOSING",
            "closed-sell",
            OrderSide::Sell,
            "4.000000",
            TradeId::from("trade-closing"),
            Money::from("0.050000 pUSD"),
            close_age,
        ),
    ] {
        let mut cached = make_limit_order_at_price_and_quantity(
            client_id,
            instrument_id,
            side,
            false,
            false,
            false,
            TimeInForce::Gtc,
            Price::from("0.5000"),
            Quantity::from(quantity),
        );
        cached
            .apply(TestOrderEventStubs::submitted(&cached, account_id))
            .unwrap();
        cached
            .apply(TestOrderEventStubs::accepted(
                &cached,
                account_id,
                VenueOrderId::from(venue_id),
            ))
            .unwrap();

        let filled = OrderFilledSpec::builder()
            .trader_id(cached.trader_id())
            .strategy_id(cached.strategy_id())
            .instrument_id(instrument_id)
            .client_order_id(cached.client_order_id())
            .venue_order_id(VenueOrderId::from(venue_id))
            .account_id(account_id)
            .trade_id(trade_id)
            .order_side(side)
            .order_type(OrderType::Limit)
            .liquidity_side(if maker && side == OrderSide::Buy {
                LiquiditySide::Maker
            } else {
                LiquiditySide::Taker
            })
            .last_qty(Quantity::from("4.000000"))
            .last_px(Price::from("0.5000"))
            .currency(Currency::pUSD())
            .position_id(position_id)
            .commission(commission)
            .ts_event(UnixNanos::from((now - age) * 1_000_000_000))
            .build();

        cached.apply(OrderEventAny::Filled(filled.clone())).unwrap();
        cache
            .borrow_mut()
            .add_order(
                cached,
                Some(position_id),
                Some(*POLYMARKET_CLIENT_ID),
                false,
            )
            .unwrap();
        fills.push(filled);
    }

    let mut closed = Position::new(&instrument, fills[0].clone());
    cache
        .borrow_mut()
        .add_position(&closed, OmsType::Netting)
        .unwrap();
    closed.apply(&fills[1]);
    assert!(closed.is_closed());
    cache.borrow_mut().update_position(&closed).unwrap();
    cache.borrow_mut().build_index();
    assert_eq!(
        cache
            .borrow()
            .positions_open(None, Some(&instrument_id), None, Some(&account_id), None)
            .len(),
        0
    );
    let mass = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();
    let query_count = state.trade_queries.lock().await.len();
    assert_eq!(
        mass.order_reports()[&VenueOrderId::from(order_id.as_str())].filled_qty,
        Quantity::from("6.000000")
    );
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let mut engine = ExecutionEngine::new(clock.clone(), cache.clone(), None);
    engine.register_client(Box::new(client)).unwrap();
    let engine = Rc::new(RefCell::new(engine));
    let mut manager = ExecutionManager::new(
        clock.clone(),
        cache.clone(),
        ExecutionManagerConfig::default(),
    )
    .unwrap();
    assert!(
        manager
            .reconcile_execution_mass_status(&mass, &engine)
            .unresolved_positions
            .is_empty()
    );
    assert_eq!(
        cache
            .borrow()
            .order(&ClientOrderId::from("O-RESTING"))
            .unwrap()
            .status(),
        OrderStatus::PartiallyFilled
    );
    let mut restarted =
        ExecutionManager::new(clock, cache.clone(), ExecutionManagerConfig::default()).unwrap();
    assert!(
        restarted
            .reconcile_execution_mass_status(&mass, &engine)
            .unresolved_positions
            .is_empty()
    );
    let cache = cache.borrow();

    let reopened_id = if maker {
        make_composite_trade_id("trade-reopened", &order_id)
    } else {
        TradeId::from("trade-reopened")
    };

    let cached = cache.order(&ClientOrderId::from("O-RESTING")).unwrap();
    assert_eq!(cached.quantity(), Quantity::from("8.000000"));
    assert_eq!(cached.filled_qty(), Quantity::from("6.000000"));
    assert_eq!(cached.trade_ids(), vec![&old_id, &reopened_id]);
    assert_eq!(cached.avg_px(), Some(dec!(3.2) / dec!(6)));
    assert_eq!(
        cached.commissions().values().copied().collect::<Vec<_>>(),
        vec![old_fee + new_fee]
    );
    assert_eq!(
        cache
            .orders(None, Some(&instrument_id), None, Some(&account_id), None)
            .len(),
        2
    );
    let open = cache.positions_open(None, Some(&instrument_id), None, Some(&account_id), None);
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].quantity, Quantity::from("2.000000"));
    assert_eq!(open[0].side, PositionSide::Long);
    assert_eq!(
        open[0].trade_ids.iter().copied().collect::<HashSet<_>>(),
        HashSet::from([reopened_id])
    );
    assert_eq!(open[0].commissions(), vec![new_fee]);
    assert_eq!(
        cache
            .positions(None, Some(&instrument_id), None, Some(&account_id), None)
            .len(),
        1
    );
    assert_eq!(open[0].id, position_id);
    assert_eq!(query_count, 1);
}

#[rstest]
#[case::missing("missing", "associated trade trade-recovery is missing")]
#[case::wrong_id("wrong_id", "query returned trade wrong-id")]
#[case::wrong_order("wrong_order", "contains no leg for order")]
#[case::wrong_side("wrong_side", "side SELL does not match known order side BUY")]
#[case::wrong_condition("wrong_condition", "condition")]
#[case::unowned("unowned", "not owned")]
#[case::invalid_time("invalid_time", "match_time")]
#[case::contradiction("contradiction", "contradictory evidence")]
#[case::historical_conflict(
    "historical_conflict",
    "historical trade trade-recovery conflicts with earlier trade evidence"
)]
#[case::request_failure("request_failure", "failed to recover associated trade trade-recovery")]
#[case::zero_missing("zero_missing", "associated trade trade-recovery is missing")]
#[case::zero_wrong_side("zero_wrong_side", "side SELL does not match known order side BUY")]
#[case::zero_confirmed("zero_confirmed", "confirmed fills exceeding matched quantity")]
#[case::positive_undercount("positive_undercount", "confirmed fills exceeding matched quantity")]
#[case::positive_in_window("positive_in_window", "confirmed fills exceeding matched quantity")]
#[case::cumulative_undercount(
    "cumulative_undercount",
    "confirmed fills exceeding matched quantity"
)]
#[case::cached_undercount("cached_undercount", "confirmed fills exceeding matched quantity")]
#[case::unicode_id("unicode_id", "ASCII")]
#[tokio::test]
async fn test_generate_mass_status_rejects_invalid_associated_history(
    #[case] fault: &str,
    #[case] message: &str,
) {
    let state = TestServerState::default();
    let mut order = load_json("http_open_orders_page.json")["data"][0].clone();
    order["size_matched"] = json!(if fault.starts_with("zero_") {
        "0.0000"
    } else if fault.starts_with("positive_") {
        "1.0000"
    } else if matches!(
        fault,
        "cumulative_undercount" | "cached_undercount" | "historical_conflict"
    ) {
        "5.0000"
    } else {
        "4.0000"
    });

    let trade_id = if fault == "unicode_id" {
        "01234567890123456789012345é"
    } else {
        "trade-recovery"
    };

    order["associate_trades"] = if fault == "cumulative_undercount" {
        json!([trade_id, trade_id, "trade-extra"])
    } else {
        json!([trade_id])
    };

    let venue_order_id = order["id"].as_str().unwrap().to_string();
    *state.orders_response_override.lock().await =
        Some(json!({"data": [order], "next_cursor": "LTE="}));
    *state.trades_response_override.lock().await = Some(json!({"data": [], "next_cursor": "LTE="}));
    let mut evidence = recovery_trades_response(&venue_order_id, "4.0000", "0.5000");
    let mut status = axum::http::StatusCode::OK;

    match fault {
        "missing" | "zero_missing" => evidence["data"] = json!([]),
        "wrong_id" => evidence["data"][0]["id"] = json!("wrong-id"),
        "wrong_order" => evidence["data"][0]["taker_order_id"] = json!("other-order"),
        "wrong_side" | "zero_wrong_side" => evidence["data"][0]["side"] = json!("SELL"),
        "zero_confirmed"
        | "positive_undercount"
        | "cumulative_undercount"
        | "cached_undercount" => {}
        "positive_in_window" => {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs();
            evidence["data"][0]["match_time"] = json!((now - 30).to_string());
            *state.trades_response_override.lock().await = Some(evidence.clone());
        }
        "unicode_id" => evidence["data"][0]["id"] = json!(trade_id),
        "wrong_condition" => evidence["data"][0]["market"] = json!("wrong-condition"),
        "unowned" => evidence["data"][0]["owner"] = json!("foreign-owner"),
        "invalid_time" => evidence["data"][0]["match_time"] = json!("invalid"),
        "contradiction" => {
            let mut duplicate = evidence["data"][0].clone();
            duplicate["size"] = json!("5.0000");
            evidence["data"].as_array_mut().unwrap().push(duplicate);
        }
        "historical_conflict" => {
            state.trades_filter_after.store(true, Ordering::Release);
            evidence["data"][0]["match_time"] = json!("1704067200");
            let mut historical = evidence.clone();
            historical["data"][0]["status"] = json!("FAILED");
            *state.trades_response_override.lock().await = Some(historical);
        }
        "request_failure" => status = axum::http::StatusCode::BAD_REQUEST,
        _ => unreachable!(),
    }

    if fault == "cumulative_undercount" {
        let mut extra = evidence.clone();
        extra["data"][0]["id"] = json!("trade-extra");
        state
            .trades_response_by_id
            .lock()
            .await
            .insert("trade-extra".to_string(), (status, extra));
    }

    state
        .trades_response_by_id
        .lock()
        .await
        .insert(trade_id.to_string(), (status, evidence));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument.clone());
    let cached_id = ClientOrderId::from("O-CACHED");
    let cached_trade_id = TradeId::from("trade-cached");
    let cached_fee = Money::from("0.003000 pUSD");

    if fault == "cached_undercount" {
        let mut cached = make_limit_order(
            cached_id.as_str(),
            instrument_id,
            OrderSide::Buy,
            false,
            false,
            false,
            TimeInForce::Gtc,
        );
        cache
            .borrow_mut()
            .add_order(cached.clone(), None, None, false)
            .unwrap();
        submit_and_accept_order(&cache, &mut cached, &venue_order_id);
        let filled = TestOrderEventStubs::filled(
            &cached,
            &instrument,
            Some(cached_trade_id),
            None,
            Some(Price::from("0.5000")),
            Some(Quantity::from("2.0000")),
            Some(LiquiditySide::Taker),
            Some(cached_fee),
            None,
            Some(AccountId::from("POLYMARKET-001")),
        );
        cache.borrow_mut().update_order(&filled).unwrap();
    }

    let error = client
        .generate_mass_status(Some(60))
        .await
        .expect_err("invalid associated evidence must stop startup");
    assert!(format!("{error:#}").contains(message), "{error:#}");
    let cache = cache.borrow();
    assert_eq!(
        cache.orders(None, None, None, None, None).len(),
        usize::from(fault == "cached_undercount")
    );
    assert_eq!(cache.positions(None, None, None, None, None).len(), 0);

    if fault == "cached_undercount" {
        let cached = cache.order(&cached_id).unwrap();
        assert_eq!(cached.status(), OrderStatus::PartiallyFilled);
        assert_eq!(cached.filled_qty(), Quantity::from("2.0000"));
        assert_eq!(cached.trade_ids(), vec![&cached_trade_id]);
        assert_eq!(cached.avg_px(), Some(dec!(0.5)));
        assert_eq!(
            cached.commissions().values().copied().collect::<Vec<_>>(),
            vec![cached_fee]
        );
    }
}

#[rstest]
#[case::matched("MATCHED")]
#[case::mined("MINED")]
#[case::retrying("RETRYING")]
#[case::failed("FAILED")]
#[tokio::test]
async fn test_generate_mass_status_associated_unsettled_trade_does_not_book_wallet_holding(
    #[case] status: &str,
    #[values(false, true)] zero_matched: bool,
) {
    let state = TestServerState::default();
    state.trades_filter_after.store(true, Ordering::Release);
    let mut order = load_json("http_open_orders_page.json")["data"][0].clone();
    order["maker_address"] = json!(TEST_SIGNER_ADDRESS);
    order["size_matched"] = json!(if zero_matched { "0.0000" } else { "4.0000" });
    order["associate_trades"] = json!(["trade-recovery"]);
    let venue_order_id = order["id"].as_str().unwrap().to_string();
    let mut trades = recovery_trades_response(&venue_order_id, "4.0000", "0.5000");
    trades["data"][0]["status"] = json!(status);
    *state.orders_response_override.lock().await =
        Some(json!({"data": [order], "next_cursor": "LTE="}));
    *state.trades_response_override.lock().await = Some(trades);
    *state.positions_response_override.lock().await = Some(json!([{
        "token_id": TEST_TOKEN_ID, "condition_id": TEST_CONDITION_ID,
        "current_size": "4.0000", "avg_price": "0.5000",
    }]));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    let instrument_id =
        InstrumentId::from(format!("{TEST_CONDITION_ID}-{TEST_TOKEN_ID}.POLYMARKET").as_str());
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    client.on_instrument(cache.borrow().instrument(&instrument_id).unwrap().clone());
    let mass = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        state.trade_queries.lock().await.len(),
        if zero_matched { 2 } else { 3 }
    );
    assert_eq!(mass.reports_complete(), zero_matched);
    let report = mass.order_reports()[&VenueOrderId::from(venue_order_id)].clone();
    assert_eq!(report.filled_qty, Quantity::from("0.0000"));
    assert_eq!(report.order_status, OrderStatus::Accepted);
    assert_eq!(mass.fill_reports().len(), 0);
    assert_eq!(
        mass.position_reports()[&instrument_id][0].quantity,
        Quantity::from("4.0000")
    );
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_rejects_discarded_open_order_history() {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let state = TestServerState::default();
    state.trades_filter_after.store(true, Ordering::Release);
    let mut order = load_json("http_open_orders_page.json")["data"][0].clone();
    order["original_size"] = json!("8.0000");
    order["size_matched"] = json!("4.0000");
    order["associate_trades"] = json!(["trade-recovery"]);
    let venue_order_id = order["id"].as_str().unwrap().to_string();
    let mut history = recovery_trades_response(&venue_order_id, "4.0000", "0.5000");
    history["data"][0]["match_time"] = json!((now - 7200).to_string());
    let mut sell = recovery_trades_response("closed-sell", "4.0000", "0.5000")["data"][0].clone();
    sell["id"] = json!("trade-sell");
    sell["side"] = json!("SELL");
    sell["match_time"] = json!((now - 200).to_string());
    let mut buy = recovery_trades_response("closed-buy", "2.0000", "0.5000")["data"][0].clone();
    buy["id"] = json!("trade-buy");
    buy["match_time"] = json!((now - 100).to_string());
    history["data"].as_array_mut().unwrap().extend([sell, buy]);
    *state.orders_response_override.lock().await =
        Some(json!({"data": [order], "next_cursor": "LTE="}));
    *state.trades_response_override.lock().await = Some(history);
    *state.positions_response_override.lock().await = Some(json!([{
        "token_id": TEST_TOKEN_ID, "condition_id": TEST_CONDITION_ID,
        "current_size": "2.0000", "avg_price": "0.5000",
    }]));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    let instrument_id =
        InstrumentId::from(format!("{TEST_CONDITION_ID}-{TEST_TOKEN_ID}.POLYMARKET").as_str());
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    client.on_instrument(cache.borrow().instrument(&instrument_id).unwrap().clone());
    let error = client
        .generate_mass_status(Some(60))
        .await
        .expect_err("lifecycle filtering must not erase working order history");
    assert!(
        error
            .to_string()
            .contains("open order history would be discarded")
    );
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_preserves_order_history_when_replacing_position_lifecycle() {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let state = TestServerState::default();
    state.trades_filter_after.store(true, Ordering::Release);
    let mut order = load_json("http_open_orders_page.json")["data"][0].clone();
    order["original_size"] = json!("8.0000");
    order["size_matched"] = json!("4.0000");
    order["associate_trades"] = json!(["trade-recovery"]);
    let venue_order_id = order["id"].as_str().unwrap().to_string();
    let mut history = recovery_trades_response(&venue_order_id, "4.0000", "0.5000");
    history["data"][0]["match_time"] = json!((now - 7200).to_string());
    let mut sell = recovery_trades_response("closed-sell", "4.0000", "0.5000")["data"][0].clone();
    sell["id"] = json!("trade-sell");
    sell["side"] = json!("SELL");
    sell["match_time"] = json!((now - 200).to_string());
    let mut buy = recovery_trades_response("closed-buy", "2.0000", "0.5000")["data"][0].clone();
    buy["id"] = json!("trade-buy");
    buy["match_time"] = json!((now - 100).to_string());
    history["data"].as_array_mut().unwrap().extend([sell, buy]);
    *state.orders_response_override.lock().await =
        Some(json!({"data": [order], "next_cursor": "LTE="}));
    *state.trades_response_override.lock().await = Some(history);
    *state.positions_response_override.lock().await = Some(json!([{
        "token_id": TEST_TOKEN_ID, "condition_id": TEST_CONDITION_ID,
        "current_size": "2.0000", "avg_price": "0.6000",
    }]));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    let instrument_id =
        InstrumentId::from(format!("{TEST_CONDITION_ID}-{TEST_TOKEN_ID}.POLYMARKET").as_str());
    let account_id = AccountId::from("POLYMARKET-001");
    add_test_account_to_cache(&cache, account_id);
    add_instrument_to_cache_with_tick_and_taker_fee(&cache, instrument_id, "0.01", 6, dec!(0.05));
    client.on_instrument(cache.borrow().instrument(&instrument_id).unwrap().clone());
    let mass = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let mut engine = ExecutionEngine::new(clock.clone(), cache.clone(), None);
    engine.register_client(Box::new(client)).unwrap();
    let engine = Rc::new(RefCell::new(engine));
    let mut manager =
        ExecutionManager::new(clock, cache.clone(), ExecutionManagerConfig::default()).unwrap();
    assert!(
        manager
            .reconcile_execution_mass_status(&mass, &engine)
            .unresolved_positions
            .is_empty()
    );
    let cache = cache.borrow();
    let order = cache
        .order(&ClientOrderId::from(venue_order_id.as_str()))
        .unwrap();
    assert_eq!(order.quantity(), Quantity::from("8.0000"));
    assert_eq!(order.filled_qty(), Quantity::from("4.0000"));
    assert_eq!(order.avg_px(), Some(dec!(0.5)));
    assert_eq!(order.trade_ids(), vec![&TradeId::from("trade-recovery")]);
    assert_eq!(
        order.commissions().values().copied().collect::<Vec<_>>(),
        vec![Money::from("0.050000 pUSD")]
    );
    let positions = cache.positions_open(None, Some(&instrument_id), None, Some(&account_id), None);
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].quantity, Quantity::from("2.000000"));
    assert_eq!(
        positions[0].commissions(),
        vec![Money::zero(Currency::pUSD())]
    );
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_lookback_sets_report_window() {
    let state = TestServerState::default();
    let order = load_json("http_open_orders_page.json")["data"][0].clone();
    *state.orders_response_override.lock().await = Some(json!({
        "data": [order],
        "next_cursor": "LTE=",
    }));
    *state.trades_response_override.lock().await = Some(json!({
        "data": [],
        "next_cursor": "LTE=",
    }));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let mass_status = client
        .generate_mass_status(Some(60))
        .await
        .expect("mass status")
        .expect("mass status available");

    assert!(mass_status.lookback_start().is_some());
    assert!(mass_status.reports_complete());
    assert_eq!(mass_status.order_reports().len(), 1);
    let query = state.last_query.lock().await;
    assert!(query.contains_key("after"));
    assert!(query.contains_key("before"));
    let after: u64 = query["after"].parse().expect("after unix seconds");
    let before: u64 = query["before"].parse().expect("before unix seconds");
    assert!(before > after);
}

#[rstest]
#[case::unbounded_server_error(
    None,
    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
    "failed to fetch trades for mass status; set or reduce reconciliation_lookback_mins to request \
     less history: HTTP error 500: Internal Server Error"
)]
#[case::bounded_server_error(
    Some(60),
    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
    "failed to fetch trades for mass status; set or reduce reconciliation_lookback_mins to request \
     less history: HTTP error 500: Internal Server Error"
)]
#[case::client_error(
    None,
    axum::http::StatusCode::BAD_REQUEST,
    "failed to fetch trades for mass status: HTTP error 400: Bad Request"
)]
#[tokio::test]
async fn test_generate_mass_status_reports_failed_trades_request(
    #[case] lookback_mins: Option<u64>,
    #[case] status: axum::http::StatusCode,
    #[case] expected: &str,
) {
    let state = TestServerState::default();
    *state.orders_response_override.lock().await = Some(json!({"data": [], "next_cursor": "LTE="}));
    *state.trades_response_status.lock().await = status;
    let addr = start_mock_server(state.clone()).await;
    let (client, _rx, _cache) = create_test_execution_client(addr);

    let error = client
        .generate_mass_status(lookback_mins)
        .await
        .unwrap_err();

    let queries = state.trade_queries.lock().await;
    assert_eq!(format!("{error:#}"), expected);
    assert_eq!(queries[0]["maker_address"], TEST_SIGNER_ADDRESS);
}

const OTHER_WALLET_ADDRESS: &str = "0x1111111111111111111111111111111111111111";
const SECOND_ORDER_ID: &str = "0xbbbb000000000000000000000000000000000000000000000000000000000002";

// Returns the open orders of an API key with a partly filled order in the configured wallet and a
// second order, plus the trades that the wallet and market requests return
fn api_key_history(second_maker: &str) -> (Value, Value, Value) {
    let match_time = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        - 30;
    let mut first = load_json("http_open_orders_page.json")["data"][0].clone();
    first["maker_address"] = json!(TEST_SIGNER_ADDRESS);
    first["size_matched"] = json!("4.0000");
    let mut second = first.clone();
    second["id"] = json!(SECOND_ORDER_ID);
    second["maker_address"] = json!(second_maker);
    second["size_matched"] = json!("3.0000");

    let mut wallet_trades =
        recovery_trades_response(first["id"].as_str().unwrap(), "4.0000", "0.5000");
    wallet_trades["data"][0]["match_time"] = json!(match_time.to_string());
    let mut market_trades = wallet_trades.clone();

    for (id, order_id, size) in [
        ("trade-second", SECOND_ORDER_ID, "3.0000"),
        ("trade-closed", "0xcccc", "2.0000"),
    ] {
        let mut trade = wallet_trades["data"][0].clone();
        trade["id"] = json!(id);
        trade["taker_order_id"] = json!(order_id);
        trade["maker_address"] = json!(second_maker);
        trade["size"] = json!(size);
        trade["price"] = json!("0.4000");
        market_trades["data"].as_array_mut().unwrap().push(trade);
    }

    let orders = json!({"data": [first, second], "next_cursor": "LTE="});
    (orders, wallet_trades, market_trades)
}

async fn generate_api_key_mass_status(
    state: &TestServerState,
    lookback_mins: Option<u64>,
    (orders, wallet_trades, market_trades): (Value, Value, Value),
    market_status: axum::http::StatusCode,
) -> anyhow::Result<Option<ExecutionMassStatus>> {
    *state.orders_response_override.lock().await = Some(orders);
    *state.trades_response_override.lock().await = Some(wallet_trades);
    state.trades_response_by_market.lock().await.insert(
        TEST_CONDITION_ID.to_string(),
        (market_status, market_trades),
    );
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    client.on_instrument(cache.borrow().instrument(&instrument_id).unwrap().clone());
    client.generate_mass_status(lookback_mins).await
}

#[rstest]
#[case::full_history(None, "CONFIRMED", "3.0000", json!([]), OrderStatus::PartiallyFilled)]
#[case::bounded(Some(60), "CONFIRMED", "3.0000", json!([]), OrderStatus::PartiallyFilled)]
#[case::settles_between_requests(
    None,
    "MINED",
    "3.0000",
    json!([]),
    OrderStatus::PartiallyFilled
)]
#[case::matched_size_lags(
    None,
    "CONFIRMED",
    "0.0000",
    json!(["trade-second"]),
    OrderStatus::Accepted
)]
#[tokio::test]
async fn test_generate_mass_status_includes_other_wallet_open_order_fills(
    #[case] lookback_mins: Option<u64>,
    #[case] wallet_trade_status: &str,
    #[case] size_matched: &str,
    #[case] associate_trades: Value,
    #[case] expected_status: OrderStatus,
) {
    let state = TestServerState::default();
    let mut history = api_key_history(OTHER_WALLET_ADDRESS);
    history.0["data"][1]["size_matched"] = json!(size_matched);
    history.0["data"][1]["associate_trades"] = associate_trades;
    history.1["data"][0]["status"] = json!(wallet_trade_status);
    let first_id = VenueOrderId::from(history.0["data"][0]["id"].as_str().unwrap());
    let second_id = VenueOrderId::from(SECOND_ORDER_ID);

    let mass_status =
        generate_api_key_mass_status(&state, lookback_mins, history, axum::http::StatusCode::OK)
            .await
            .unwrap()
            .unwrap();

    let queries = state.trade_queries.lock().await;
    let mut market_query = queries[0].clone();
    let wallet = market_query.remove("maker_address");
    market_query.insert("market".to_string(), TEST_CONDITION_ID.to_string());
    let orders = mass_status.order_reports();

    let fills: Vec<_> = mass_status
        .fill_reports()
        .into_values()
        .flatten()
        .map(|fill| {
            (
                fill.venue_order_id,
                fill.trade_id,
                fill.last_qty,
                fill.last_px,
            )
        })
        .collect();

    assert_eq!(wallet.as_deref(), Some(TEST_SIGNER_ADDRESS));
    assert_eq!(market_query.contains_key("after"), lookback_mins.is_some());
    assert_eq!(queries[1..], [market_query]);
    assert_eq!(orders[&first_id].filled_qty, Quantity::from("4.0000"));
    assert_eq!(orders[&second_id].order_status, expected_status);
    assert_eq!(orders[&second_id].filled_qty, Quantity::from(size_matched));
    assert_eq!(
        fills,
        [
            (
                first_id,
                TradeId::from("trade-recovery"),
                Quantity::from("4.0000"),
                Price::from("0.5000"),
            ),
            (
                second_id,
                TradeId::from("trade-second"),
                Quantity::from("3.0000"),
                Price::from("0.4000"),
            ),
        ]
    );
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_sends_one_trades_request_for_one_wallet() {
    let state = TestServerState::default();
    let history = api_key_history(TEST_SIGNER_ADDRESS);

    generate_api_key_mass_status(&state, None, history, axum::http::StatusCode::OK)
        .await
        .unwrap();

    assert_eq!(state.trade_queries.lock().await.len(), 1);
}

#[rstest]
#[case::request_fails(
    None,
    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
    "4.0000",
    "CONFIRMED",
    "trade-closed",
    "failed to fetch trades for mass status; set or reduce reconciliation_lookback_mins to request \
     less history: HTTP error 500"
)]
#[case::copies_conflict(
    None,
    axum::http::StatusCode::OK,
    "4.5000",
    "CONFIRMED",
    "trade-closed",
    "historical trade trade-recovery conflicts with earlier trade evidence"
)]
#[case::unlinked_copy_conflicts(
    None,
    axum::http::StatusCode::OK,
    "4.0000",
    "CONFIRMED",
    "trade-second",
    "provider trade trade-second repeats with contradictory evidence"
)]
#[case::unlinked_copy_conflicts_bounded(
    Some(60),
    axum::http::StatusCode::OK,
    "4.0000",
    "CONFIRMED",
    "trade-second",
    "provider trade trade-second repeats with contradictory evidence"
)]
#[case::unlinked_copy_conflicts_with_pending(
    None,
    axum::http::StatusCode::OK,
    "4.0000",
    "MINED",
    "trade-second",
    "provider trade trade-second repeats with contradictory evidence"
)]
#[tokio::test]
async fn test_generate_mass_status_rejects_invalid_other_wallet_trades(
    #[case] lookback_mins: Option<u64>,
    #[case] market_status: axum::http::StatusCode,
    #[case] wallet_trade_size: &str,
    #[case] second_trade_status: &str,
    #[case] closed_trade_id: &str,
    #[case] expected: &str,
) {
    let state = TestServerState::default();
    let mut history = api_key_history(OTHER_WALLET_ADDRESS);
    history.2["data"][0]["size"] = json!(wallet_trade_size);
    history.2["data"][1]["status"] = json!(second_trade_status);
    history.2["data"][2]["id"] = json!(closed_trade_id);

    let error = generate_api_key_mass_status(&state, lookback_mins, history, market_status)
        .await
        .unwrap_err();

    assert!(format!("{error:#}").starts_with(expected), "{error:#}");
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_lookback_drops_trades_matched_after_ts_init() {
    let state = TestServerState::default();
    let order = load_json("http_open_orders_page.json")["data"][0].clone();
    let venue_order_id = order["id"].as_str().unwrap().to_string();
    // The mock ignores `before`, so a later match stands in for one in the final second
    let match_time = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 60;
    let mut trades = recovery_trades_response(&venue_order_id, "4.0000", "0.5000");
    trades["data"][0]["match_time"] = json!(match_time.to_string());
    trades["data"][0]["match_time_micro"] = json!(format!("{match_time}250000"));
    *state.orders_response_override.lock().await =
        Some(json!({"data": [order], "next_cursor": "LTE="}));
    *state.trades_response_override.lock().await = Some(trades);
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let mass_status = client
        .generate_mass_status(Some(60))
        .await
        .expect("mass status")
        .expect("mass status available");

    assert!(mass_status.fill_reports().is_empty());
}

#[rstest]
#[case::settlement_progresses("progresses")]
#[case::bulk_copy_conflicts("conflicts")]
#[case::unlinked_copy_conflicts("unlinked_copy")]
#[case::history_read_fails("unavailable")]
#[case::history_has_invalid_timestamp("invalid_timestamp")]
#[case::history_has_invalid_timestamp_and_fee("invalid_fee")]
#[tokio::test]
async fn test_generate_mass_status_handles_older_market_evidence(#[case] scenario: &str) {
    let state = TestServerState::default();
    let mut order = load_json("http_open_orders_page.json")["data"][0].clone();
    order["maker_address"] = json!(TEST_SIGNER_ADDRESS);
    order["size_matched"] = json!("4.0000");
    let venue_order_id = order["id"].as_str().unwrap().to_string();
    let mut confirmed = recovery_trades_response(&venue_order_id, "4.0000", "0.5000");
    let mut window = json!({"data": [], "next_cursor": "LTE="});
    let mut older_status = axum::http::StatusCode::OK;

    match scenario {
        "progresses" => {
            order["associate_trades"] = json!(["trade-recovery"]);
            let mut mined = confirmed.clone();
            mined["data"][0]["status"] = json!("MINED");
            mined["data"][0]["last_update"] = json!("2024-01-01T00:00:01Z");
            mined["data"][0]["transaction_hash"] = Value::Null;
            state
                .trades_response_by_id
                .lock()
                .await
                .insert("trade-recovery".to_string(), (older_status, mined));
        }
        "conflicts" => {
            window = confirmed.clone();
            window["data"][0]["status"] = json!("FAILED");
        }
        "unlinked_copy" => {
            let mut unlinked = confirmed["data"][0].clone();
            unlinked["taker_order_id"] =
                json!("0x2222222222222222222222222222222222222222222222222222222222222222");
            confirmed["data"].as_array_mut().unwrap().push(unlinked);
        }
        "unavailable" => older_status = axum::http::StatusCode::BAD_REQUEST,
        "invalid_timestamp" => {
            confirmed = recovery_trades_response(&venue_order_id, "1.0000", "0.5000");
            let mut invalid = confirmed["data"][0].clone();
            invalid["id"] = json!("trade-invalid-time");
            invalid["size"] = json!("3.0000");
            invalid["match_time"] = json!("invalid");
            confirmed["data"].as_array_mut().unwrap().push(invalid);
        }
        "invalid_fee" => confirmed["data"][0]["match_time"] = json!("invalid"),
        other => panic!("unexpected history scenario {other}"),
    }

    *state.orders_response_override.lock().await =
        Some(json!({"data": [order], "next_cursor": "LTE="}));
    *state.trades_response_override.lock().await = Some(window);
    state
        .trades_response_by_market
        .lock()
        .await
        .insert(TEST_CONDITION_ID.to_string(), (older_status, confirmed));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _, cache) = create_test_execution_client(addr);
    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    if scenario == "invalid_fee" {
        replace_fee_schedule(&cache, instrument_id, "-0.01", "1");
    }

    client.on_instrument(cache.borrow().instrument(&instrument_id).unwrap().clone());

    let result = client.generate_mass_status(Some(60)).await;
    let queries = state.trade_queries.lock().await;
    assert_eq!(queries.len(), if scenario == "progresses" { 3 } else { 2 });
    assert_eq!(queries.last().unwrap()["market"], TEST_CONDITION_ID);

    if scenario == "invalid_fee" {
        let error = result.unwrap_err();
        assert!(format!("{error:#}").contains("fee rate must be non-negative"));
        return;
    }

    if matches!(scenario, "conflicts" | "unlinked_copy") {
        let error = result.unwrap_err();

        let expected = if scenario == "conflicts" {
            "historical trade trade-recovery conflicts with earlier trade evidence"
        } else {
            "provider trade trade-recovery repeats with contradictory evidence"
        };

        assert!(format!("{error:#}").contains(expected));
        return;
    }

    let mass = result.unwrap().unwrap();
    let venue_order_id = VenueOrderId::from(venue_order_id);
    let orders = mass.order_reports();
    let report = &orders[&venue_order_id];
    let fills = mass.fill_reports();

    if matches!(scenario, "progresses" | "invalid_timestamp") {
        let complete = scenario == "progresses";
        let qty = Quantity::from(if complete { "4.0000" } else { "1.0000" });
        assert_eq!(mass.reports_complete(), complete);
        assert_eq!(report.order_status, OrderStatus::PartiallyFilled);
        assert_eq!(report.filled_qty, qty);
        assert_eq!(fills[&venue_order_id].len(), 1);
        assert_eq!(
            fills[&venue_order_id][0].trade_id,
            TradeId::from("trade-recovery")
        );
        assert_eq!(fills[&venue_order_id][0].last_qty, qty);
        assert_eq!(fills[&venue_order_id][0].last_px, Price::from("0.5000"));
    } else {
        assert!(!mass.reports_complete());
        assert_eq!(report.order_status, OrderStatus::Accepted);
        assert_eq!(report.filled_qty, Quantity::from("0.0000"));
        assert!(fills.is_empty());
    }
}

#[rstest]
#[case::observed(true)]
#[case::unobserved(false)]
#[tokio::test]
async fn test_generate_mass_status_lookback_keeps_open_order_filled_qty(#[case] observed: bool) {
    let state = TestServerState::default();
    let mut order = load_json("http_open_orders_page.json")["data"][0].clone();
    order["size_matched"] = json!("4.0000");
    let venue_order_id = order["id"].as_str().unwrap().to_string();
    *state.orders_response_override.lock().await = Some(json!({
        "data": [order],
        "next_cursor": "LTE=",
    }));
    *state.trades_response_override.lock().await = Some(json!({
        "data": [],
        "next_cursor": "LTE=",
    }));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument.clone());

    if observed {
        seed_observed_fill(
            &cache,
            &instrument,
            &venue_order_id,
            Quantity::from("4.0000"),
        );
        add_test_account_to_cache(&cache, AccountId::from("POLYMARKET-001"));
        client.start().unwrap();
        client.connect().await.unwrap();
    }

    let mass_status = client
        .generate_mass_status(Some(60))
        .await
        .expect("mass status")
        .expect("mass status available");
    let reports = mass_status.order_reports();
    let report = reports.values().next().expect("open order report");

    assert_eq!(
        report.filled_qty,
        Quantity::from(if observed { "4.0000" } else { "0.0000" })
    );
    assert!(mass_status.lookback_start().is_some());
    assert_eq!(mass_status.reports_complete(), observed);
}

#[rstest]
#[case::observed(true)]
#[case::unobserved(false)]
#[tokio::test]
async fn test_generate_mass_status_lookback_raises_filled_buy_overfill_qty(#[case] observed: bool) {
    let state = TestServerState::default();
    let mut order = load_json("http_open_orders_page.json")["data"][0].clone();
    order["status"] = json!("MATCHED");
    order["original_size"] = json!("10.0000");
    order["size_matched"] = json!("10.0040");
    let venue_order_id = order["id"].as_str().unwrap().to_string();
    *state.orders_response_override.lock().await = Some(json!({
        "data": [order],
        "next_cursor": "LTE=",
    }));
    *state.trades_response_override.lock().await = Some(json!({
        "data": [],
        "next_cursor": "LTE=",
    }));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument.clone());

    if observed {
        seed_observed_fill(
            &cache,
            &instrument,
            &venue_order_id,
            Quantity::from("10.0040"),
        );
        add_test_account_to_cache(&cache, AccountId::from("POLYMARKET-001"));
        client.start().unwrap();
        client.connect().await.unwrap();
    }

    let mass_status = client
        .generate_mass_status(Some(60))
        .await
        .expect("mass status")
        .expect("mass status available");
    let reports = mass_status.order_reports();
    let report = reports.values().next().expect("matched order report");

    assert_eq!(report.order_status, OrderStatus::Filled);
    assert_eq!(
        report.quantity,
        Quantity::from(if observed { "10.0040" } else { "10.0000" })
    );
    assert_eq!(
        report.filled_qty,
        Quantity::from(if observed { "10.0040" } else { "0.0000" })
    );
}

#[rstest]
#[tokio::test]
#[allow(
    clippy::await_holding_refcell_ref,
    reason = "single-threaded test only runs mock venue tasks during the await"
)]
async fn test_startup_reconciliation_applies_closed_order_fills_with_commissions() {
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system time after epoch")
        .as_secs();

    let closed_fills = [
        (
            "0xbuy1",
            "trade-buy-1",
            OrderSide::Buy,
            "8.928572",
            "0.5600",
            "0.110000",
            300,
        ),
        (
            "0xsell",
            "trade-sell",
            OrderSide::Sell,
            "8.920000",
            "0.5500",
            "0.110380",
            200,
        ),
        (
            "0xbuy2",
            "trade-buy-2",
            OrderSide::Buy,
            "8.928572",
            "0.5600",
            "0.110000",
            100,
        ),
    ];

    let trades: Vec<Value> = closed_fills
        .iter()
        .map(
            |(venue_order_id, trade_id, side, size, price, _, age_secs)| {
                let mut trade =
                    recovery_trades_response(venue_order_id, size, price)["data"][0].clone();
                trade["id"] = json!(trade_id);
                trade["side"] = json!(side.to_string());
                trade["match_time"] = json!((now_secs - age_secs).to_string());
                trade
            },
        )
        .collect();

    let state = TestServerState::default();
    *state.orders_response_override.lock().await = Some(json!({
        "data": [],
        "next_cursor": "LTE=",
    }));
    *state.trades_response_override.lock().await = Some(json!({
        "data": trades,
        "next_cursor": "LTE=",
    }));
    // Data API truncation of the 8.937144 balance and its 5 / 8.928572 cost basis
    *state.positions_response_override.lock().await = Some(json!([{
        "token_id": TEST_TOKEN_ID,
        "condition_id": TEST_CONDITION_ID,
        "current_size": "8.9371",
        "avg_price": "0.5599",
    }]));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    let account_id = AccountId::from("POLYMARKET-001");
    add_test_account_to_cache(&cache, account_id);
    let instrument_id =
        InstrumentId::from(format!("{TEST_CONDITION_ID}-{TEST_TOKEN_ID}.POLYMARKET").as_str());
    add_instrument_to_cache_with_tick_and_taker_fee(&cache, instrument_id, "0.01", 6, dec!(0.05));
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let mass_status = client
        .generate_mass_status(Some(120))
        .await
        .expect("mass status")
        .expect("mass status available");
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let mut manager = ExecutionManager::new(
        clock.clone(),
        cache.clone(),
        ExecutionManagerConfig::default(),
    )
    .unwrap();
    let mut engine = ExecutionEngine::new(clock, cache.clone(), None);
    engine.register_client(Box::new(client)).unwrap();
    let engine = Rc::new(RefCell::new(engine));

    let result = manager.reconcile_execution_mass_status(&mass_status, &engine);

    assert!(mass_status.reports_complete());
    assert_eq!(mass_status.order_reports().len(), 3);
    let position_report = &mass_status.position_reports()[&instrument_id][0];
    assert_eq!(position_report.quantity, Quantity::from("8.937144"));
    assert_eq!(position_report.avg_px_open, Some(dec!(0.56)));
    assert!(result.unresolved_positions.is_empty());

    // A restart with a persisted cache reconciles the same venue state against the rebuilt orders
    let replay_status = engine
        .borrow_mut()
        .generate_mass_status(&POLYMARKET_CLIENT_ID, Some(120))
        .await
        .expect("replay mass status")
        .expect("replay mass status available");
    let mut replay_manager = ExecutionManager::new(
        Rc::new(RefCell::new(VirtualClock::new())),
        cache.clone(),
        ExecutionManagerConfig::default(),
    )
    .unwrap();

    let replay = replay_manager.reconcile_execution_mass_status(&replay_status, &engine);

    let replay_position_report = &replay_status.position_reports()[&instrument_id][0];
    assert!(replay_status.order_reports().is_empty());
    assert_eq!(replay_position_report.quantity, Quantity::from("8.937144"));
    assert_eq!(replay_position_report.avg_px_open, Some(dec!(0.56)));
    assert!(replay.unresolved_positions.is_empty());

    let cache = cache.borrow();
    assert_eq!(cache.orders(None, None, None, None, None).len(), 3);

    for (venue_order_id, trade_id, side, size, price, commission, _) in closed_fills {
        let order = cache
            .order(&ClientOrderId::from(venue_order_id))
            .expect("closed venue order is reconciled");
        assert_eq!(
            order.venue_order_id(),
            Some(VenueOrderId::from(venue_order_id))
        );
        assert_eq!(order.order_side(), side);
        assert_eq!(order.status(), OrderStatus::Filled);
        assert_eq!(order.quantity(), Quantity::from(size));
        assert_eq!(order.filled_qty(), Quantity::from(size));
        assert_eq!(order.avg_px(), Some(price.parse::<Decimal>().unwrap()));
        assert_eq!(order.trade_ids(), vec![&TradeId::from(trade_id)]);
        assert_eq!(
            order.commissions().values().copied().collect::<Vec<_>>(),
            vec![Money::from(format!("{commission} pUSD").as_str())],
        );
        assert_eq!(order.tags(), Some([Ustr::from("VENUE")].as_slice()));
    }

    let positions = cache.positions_open(None, Some(&instrument_id), None, Some(&account_id), None);
    assert_eq!(positions.len(), 1);
    let position = &positions[0];
    assert_eq!(position.quantity, Quantity::from("8.937144"));
    assert_eq!(position.avg_px_open, dec!(0.56));
    assert_eq!(position.events.len(), 3);
    assert_eq!(
        position.trade_ids.iter().copied().collect::<HashSet<_>>(),
        HashSet::from([
            TradeId::from("trade-buy-1"),
            TradeId::from("trade-sell"),
            TradeId::from("trade-buy-2"),
        ]),
    );
    assert_eq!(position.commissions(), vec![Money::from("0.330380 pUSD")]);
}

#[rstest]
#[case::fresh_cache(false)]
#[case::retained_cache(true)]
#[tokio::test]
async fn test_startup_cancel_replace_recovers_exposure_and_successor(#[case] retained: bool) {
    let state = cancel_replace_recovery_state(60).await;
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    let account_id = AccountId::from("POLYMARKET-001");
    add_test_account_to_cache(&cache, account_id);
    let instrument_id =
        InstrumentId::from(format!("{TEST_CONDITION_ID}-{TEST_TOKEN_ID}.POLYMARKET").as_str());
    add_instrument_to_cache_with_tick_and_taker_fee(&cache, instrument_id, "0.01", 4, dec!(0.05));
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument.clone());
    client.start().unwrap();

    let client_order_id = if retained {
        let order = cache_replaced_order(&cache, &instrument, "2.0000", "3.0000", false);

        let fills: Vec<_> = order
            .events()
            .into_iter()
            .filter_map(|event| match event {
                OrderEventAny::Filled(fill) => Some(fill.clone()),
                _ => None,
            })
            .collect();

        let mut position = Position::new(&instrument, fills[0].clone());
        position.apply(&fills[1]);
        cache
            .borrow_mut()
            .add_position(&position, OmsType::Netting)
            .unwrap();
        order.client_order_id()
    } else {
        assert!(
            cache
                .borrow()
                .orders(None, None, None, None, None)
                .is_empty()
        );
        assert!(
            cache
                .borrow()
                .positions(None, None, None, None, None)
                .is_empty()
        );
        ClientOrderId::from("0xreplacement")
    };

    let mass = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let mut engine = ExecutionEngine::new(clock.clone(), cache.clone(), None);
    engine.register_client(Box::new(client)).unwrap();
    let engine = Rc::new(RefCell::new(engine));
    let mut recovered = None;

    for _ in 0..2 {
        let mut manager = ExecutionManager::new(
            clock.clone(),
            cache.clone(),
            ExecutionManagerConfig::default(),
        )
        .unwrap();
        assert!(mass.reports_complete());
        let reports = mass.order_reports();
        let report = &reports[&VenueOrderId::from("0xreplacement")];
        assert_eq!(report.order_status, OrderStatus::PartiallyFilled);
        assert_eq!(
            report.quantity,
            Quantity::from(if retained { "12.0000" } else { "9.0000" })
        );
        assert_eq!(
            report.filled_qty,
            Quantity::from(if retained { "5.0000" } else { "2.0000" })
        );
        assert_eq!(report.client_order_id, retained.then_some(client_order_id));
        let result = manager.reconcile_execution_mass_status(&mass, &engine);
        assert!(result.unresolved_positions.is_empty());
        let events = reconciliation_events(&cache.borrow());

        if let Some(expected) = &recovered {
            assert_eq!(&events, expected);
        } else {
            recovered = Some(events);
        }
    }

    let strategy_id = {
        let cache = cache.borrow();
        assert_eq!(
            cache.orders(None, None, None, None, None).len(),
            if retained { 1 } else { 2 }
        );
        let order = cache.order(&client_order_id).unwrap();
        assert_eq!(
            order.venue_order_id(),
            Some(VenueOrderId::from("0xreplacement"))
        );
        assert_eq!(order.status(), OrderStatus::PartiallyFilled);
        assert_eq!(
            order.quantity(),
            Quantity::from(if retained { "12.0000" } else { "9.0000" })
        );
        assert_eq!(
            order.filled_qty(),
            Quantity::from(if retained { "5.0000" } else { "2.0000" })
        );
        assert_eq!(order.price(), Some(Price::from("0.6000")));
        assert_eq!(
            order.trade_ids().into_iter().copied().collect::<Vec<_>>(),
            if retained {
                vec![TradeId::from("prior-leg"), TradeId::from("current-leg")]
            } else {
                vec![TradeId::from("current-leg")]
            }
        );

        if !retained {
            let prior = cache.order(&ClientOrderId::from("0xoriginal")).unwrap();
            assert_eq!(
                prior.venue_order_id(),
                Some(VenueOrderId::from("0xoriginal"))
            );
            assert_eq!(prior.status(), OrderStatus::Filled);
            assert_eq!(prior.quantity(), Quantity::from("3.0000"));
            assert_eq!(prior.filled_qty(), Quantity::from("3.0000"));
            assert_eq!(prior.trade_ids(), vec![&TradeId::from("prior-leg")]);
            assert_eq!(prior.order_type(), OrderType::Market);
            assert_eq!(
                prior.commissions().values().copied().collect::<Vec<_>>(),
                vec![Money::from("0.037500 pUSD")]
            );
        }

        assert_eq!(
            order.commissions().values().copied().collect::<Vec<_>>(),
            vec![Money::from(if retained {
                "0.066990 pUSD"
            } else {
                "0.024000 pUSD"
            })]
        );
        let positions =
            cache.positions_open(None, Some(&instrument_id), None, Some(&account_id), None);
        assert_eq!(positions.len(), 1);
        let position = &positions[0];
        assert_eq!(position.quantity, Quantity::from("5.0000"));
        assert_eq!(position.avg_px_open, dec!(0.54));
        assert_eq!(position.events.len(), 2);
        assert_eq!(
            position.trade_ids.iter().copied().collect::<HashSet<_>>(),
            HashSet::from([TradeId::from("prior-leg"), TradeId::from("current-leg"),])
        );
        assert_eq!(
            position.commissions(),
            vec![Money::from(if retained {
                "0.066990 pUSD"
            } else {
                "0.061500 pUSD"
            })]
        );
        order.strategy_id()
    };

    let query = QueryOrder::new(
        TraderId::from("TESTER-001"),
        Some(*POLYMARKET_CLIENT_ID),
        strategy_id,
        instrument_id,
        client_order_id,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    state.single_order_request_gate.enable();
    engine.borrow().execute(TradingCommand::QueryOrder(query));
    wait_until_async(
        || async { state.single_order_request_gate.started() == 1 },
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(*state.last_path.lock().await, "/data/order/0xreplacement");
    state.single_order_request_gate.release();
    let report = recv_execution_event(&mut rx).await;

    let ExecutionEvent::Report(ExecutionReport::Order(report)) = report else {
        panic!("Expected order status report");
    };

    assert_eq!(report.client_order_id, Some(client_order_id));
    assert_eq!(report.venue_order_id, VenueOrderId::from("0xreplacement"));
    assert_eq!(report.order_status, OrderStatus::PartiallyFilled);
    assert_eq!(
        report.quantity,
        Quantity::from(if retained { "12.0000" } else { "9.0000" })
    );
    assert_eq!(
        report.filled_qty,
        Quantity::from(if retained { "5.0000" } else { "2.0000" })
    );
    assert_eq!(state.single_order_get_count.load(Ordering::Acquire), 1);
    engine
        .borrow_mut()
        .reconcile_execution_report(&ExecutionReport::Order(report));
    assert_eq!(reconciliation_events(&cache.borrow()), recovered.unwrap());

    let mut cancel = make_cancel_cmd(client_order_id.as_str(), instrument_id);
    cancel.strategy_id = strategy_id;
    engine.borrow().execute(TradingCommand::CancelOrder(cancel));
    let canceled = assert_order_event(recv_execution_event(&mut rx).await, "Canceled");
    assert_eq!(canceled.client_order_id(), client_order_id);
    assert_eq!(
        state.last_body.lock().await.as_ref().unwrap()["orderID"],
        "0xreplacement"
    );
    assert_eq!(*state.cancel_delete_count.lock().await, 1);
    engine.borrow_mut().process(&canceled);
    let cache = cache.borrow();
    let order = cache.order(&client_order_id).unwrap();
    assert_eq!(
        order.venue_order_id(),
        Some(VenueOrderId::from("0xreplacement"))
    );
    assert_eq!(order.status(), OrderStatus::Canceled);
    assert_eq!(
        order.filled_qty(),
        Quantity::from(if retained { "5.0000" } else { "2.0000" })
    );
}

#[rstest]
#[tokio::test]
async fn test_startup_cancel_replace_incomplete_history_does_not_invent_predecessor() {
    let state = cancel_replace_recovery_state(7200).await;
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    let account_id = AccountId::from("POLYMARKET-001");
    add_test_account_to_cache(&cache, account_id);
    let instrument_id =
        InstrumentId::from(format!("{TEST_CONDITION_ID}-{TEST_TOKEN_ID}.POLYMARKET").as_str());
    add_instrument_to_cache_with_tick_and_taker_fee(&cache, instrument_id, "0.01", 4, dec!(0.05));
    client.on_instrument(cache.borrow().instrument(&instrument_id).unwrap().clone());
    let mass = client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();
    let reports = mass.order_reports();
    assert!(mass.reports_complete());
    assert_eq!(reports.len(), 1);
    let report = &reports[&VenueOrderId::from("0xreplacement")];
    assert_eq!(report.client_order_id, None);
    assert_eq!(report.quantity, Quantity::from("9.0000"));
    assert_eq!(report.filled_qty, Quantity::from("2.0000"));
    let fills = mass.fill_reports();
    assert_eq!(fills.len(), 1);
    assert_eq!(fills[&VenueOrderId::from("0xreplacement")].len(), 1);
    assert_eq!(
        fills[&VenueOrderId::from("0xreplacement")][0].trade_id,
        TradeId::from("current-leg")
    );

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let mut engine = ExecutionEngine::new(clock.clone(), cache.clone(), None);
    engine.register_client(Box::new(client)).unwrap();
    let engine = Rc::new(RefCell::new(engine));

    let mut recovered = None;

    for _ in 0..2 {
        let mut manager = ExecutionManager::new(
            clock.clone(),
            cache.clone(),
            ExecutionManagerConfig::default(),
        )
        .unwrap();
        let result = manager.reconcile_execution_mass_status(&mass, &engine);
        assert!(result.unresolved_positions.is_empty());
        let events = reconciliation_events(&cache.borrow());

        if let Some(expected) = &recovered {
            assert_eq!(&events, expected);
        } else {
            recovered = Some(events);
        }
    }

    let cache = cache.borrow();
    let order = cache.order(&ClientOrderId::from("0xreplacement")).unwrap();
    assert_eq!(
        order.venue_order_id(),
        Some(VenueOrderId::from("0xreplacement"))
    );
    assert_eq!(order.status(), OrderStatus::PartiallyFilled);
    assert_eq!(order.quantity(), Quantity::from("9.0000"));
    assert_eq!(order.filled_qty(), Quantity::from("2.0000"));
    assert!(
        cache
            .client_order_id(&VenueOrderId::from("0xoriginal"))
            .is_none()
    );
    assert!(
        cache
            .order(&ClientOrderId::from("O-REPLACED-RESTART"))
            .is_none()
    );
    let positions = cache.positions_open(None, Some(&instrument_id), None, Some(&account_id), None);
    assert_eq!(positions.len(), 1);
    let position = &positions[0];
    assert_eq!(position.quantity, Quantity::from("5.0000"));
    assert_eq!(position.avg_px_open, dec!(0.54));
    assert!(!position.trade_ids.contains(&TradeId::from("prior-leg")));
    assert_eq!(position.events.len(), 2);
    assert_eq!(position.trade_ids.len(), 2);
    assert!(position.trade_ids.contains(&TradeId::from("current-leg")));
    assert_eq!(
        position
            .events
            .iter()
            .map(|fill| fill.commission)
            .collect::<Vec<_>>(),
        vec![
            Some(Money::zero(Currency::pUSD())),
            Some(Money::from("0.024000 pUSD")),
        ]
    );
}

fn reconciliation_events(
    cache: &Cache,
) -> (
    IndexMap<ClientOrderId, Vec<OrderEventAny>>,
    IndexMap<PositionId, Vec<OrderFilled>>,
) {
    let orders = cache
        .orders(None, None, None, None, None)
        .iter()
        .map(|order| {
            (
                order.client_order_id(),
                order.events().into_iter().cloned().collect(),
            )
        })
        .collect();

    let positions = cache
        .positions(None, None, None, None, None)
        .iter()
        .map(|position| (position.id, position.events.clone()))
        .collect();
    (orders, positions)
}

async fn cancel_replace_recovery_state(predecessor_age: u64) -> TestServerState {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let state = TestServerState::default();
    state.trades_filter_after.store(true, Ordering::Release);
    let mut successor = load_json("http_open_orders_page.json")["data"][0].clone();
    successor["id"] = json!("0xreplacement");
    successor["original_size"] = json!("9.0000");
    successor["size_matched"] = json!("2.0000");
    successor["associate_trades"] = json!(["current-leg"]);
    successor["created_at"] = json!(now - 40);

    let trades: Vec<Value> = [
        (
            "0xoriginal",
            "prior-leg",
            "3.0000",
            "0.5000",
            predecessor_age,
        ),
        ("0xreplacement", "current-leg", "2.0000", "0.6000", 20),
    ]
    .into_iter()
    .map(|(venue_order_id, trade_id, qty, price, age)| {
        let mut trade = recovery_trades_response(venue_order_id, qty, price)["data"][0].clone();
        trade["id"] = json!(trade_id);
        trade["match_time"] = json!((now - age).to_string());
        trade
    })
    .collect();

    *state.orders_response_override.lock().await =
        Some(json!({"data": [successor.clone()], "next_cursor": "LTE="}));
    *state.single_order_response.lock().await = Some(successor);
    *state.trades_response_override.lock().await =
        Some(json!({"data": trades, "next_cursor": "LTE="}));
    *state.positions_response_override.lock().await = Some(json!([{
        "token_id": TEST_TOKEN_ID,
        "condition_id": TEST_CONDITION_ID,
        "current_size": "5.0000",
        "avg_price": "0.5400",
    }]));
    *state.cancel_response.lock().await = Some(json!({
        "canceled": ["0xreplacement"], "not_canceled": {},
    }));
    state
}

#[rstest]
#[case::built_from_report("S-RETAINED-TRADE", "8.928500", "0.5599", "8.928500", "0.5599", 0)]
#[case::built_from_fills("trade-recovery", "8.928572", "0.5600", "8.928572", "0.56", 1)]
#[tokio::test]
async fn test_generate_mass_status_aligns_retained_position_only_to_its_fills(
    #[case] retained_trade_id: &str,
    #[case] retained_qty: &str,
    #[case] retained_px: &str,
    #[case] expected_qty: &str,
    #[case] expected_avg_px: &str,
    #[case] expected_order_count: usize,
) {
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system time after epoch")
        .as_secs();
    let mut trade = recovery_trades_response("0xclosed", "8.928572", "0.5600")["data"][0].clone();
    trade["match_time"] = json!((now_secs - 60).to_string());
    let state = TestServerState::default();
    *state.orders_response_override.lock().await = Some(json!({
        "data": [],
        "next_cursor": "LTE=",
    }));
    *state.trades_response_override.lock().await = Some(json!({
        "data": [trade],
        "next_cursor": "LTE=",
    }));
    *state.positions_response_override.lock().await = Some(json!([{
        "token_id": TEST_TOKEN_ID,
        "condition_id": TEST_CONDITION_ID,
        "current_size": "8.9285",
        "avg_price": "0.5599",
    }]));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    let account_id = AccountId::from("POLYMARKET-001");
    let instrument_id =
        InstrumentId::from(format!("{TEST_CONDITION_ID}-{TEST_TOKEN_ID}.POLYMARKET").as_str());
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 6);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument.clone());

    // A position retained by an earlier session, built from the report or from the venue trade
    let retained_fill = OrderFilledSpec::builder()
        .instrument_id(instrument_id)
        .client_order_id(ClientOrderId::from("O-RETAINED"))
        .account_id(account_id)
        .trade_id(TradeId::from(retained_trade_id))
        .last_qty(Quantity::from(retained_qty))
        .last_px(Price::from(retained_px))
        .currency(Currency::pUSD())
        .position_id(PositionId::from("P-RETAINED"))
        .build();
    let retained = Position::new(&instrument, retained_fill);
    cache
        .borrow_mut()
        .add_position(&retained, OmsType::Netting)
        .unwrap();

    let mass_status = client
        .generate_mass_status(Some(60))
        .await
        .expect("mass status")
        .expect("mass status available");

    let position_report = &mass_status.position_reports()[&instrument_id][0];
    assert_eq!(mass_status.order_reports().len(), expected_order_count);
    assert_eq!(position_report.quantity, Quantity::from(expected_qty));
    assert_eq!(
        position_report.avg_px_open,
        Some(expected_avg_px.parse::<Decimal>().unwrap()),
    );
}

#[rstest]
#[case::current_venue_order(false)]
#[case::replaced_venue_order(true)]
#[tokio::test]
async fn test_generate_mass_status_leaves_cached_closed_order_to_its_fills(#[case] replaced: bool) {
    let venue_order_id = "0xcached";
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system time after epoch")
        .as_secs();
    let mut trade = recovery_trades_response(venue_order_id, "6.0000", "0.5000")["data"][0].clone();
    trade["match_time"] = json!((now_secs - 60).to_string());
    let state = TestServerState::default();
    *state.orders_response_override.lock().await = Some(json!({
        "data": [],
        "next_cursor": "LTE=",
    }));
    *state.trades_response_override.lock().await = Some(json!({
        "data": [trade],
        "next_cursor": "LTE=",
    }));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    let account_id = AccountId::from("POLYMARKET-001");
    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument.clone());
    let mut order = make_limit_order(
        "O-CACHED-IOC",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Ioc,
    );

    if replaced {
        order
            .apply(TestOrderEventStubs::submitted(&order, account_id))
            .unwrap();
        order
            .apply(TestOrderEventStubs::accepted(
                &order,
                account_id,
                VenueOrderId::from(venue_order_id),
            ))
            .unwrap();
        order
            .apply(TestOrderEventStubs::filled(
                &order,
                &instrument,
                Some(TradeId::from("trade-recovery")),
                None,
                Some(Price::from("0.5000")),
                Some(Quantity::from("6.0000")),
                Some(LiquiditySide::Taker),
                None,
                None,
                Some(account_id),
            ))
            .unwrap();
        order
            .apply(OrderEventAny::Updated(OrderUpdated::new(
                order.trader_id(),
                order.strategy_id(),
                instrument_id,
                order.client_order_id(),
                order.quantity(),
                UUID4::new(),
                UnixNanos::default(),
                UnixNanos::default(),
                false,
                Some(VenueOrderId::from("0xreplacement")),
                Some(account_id),
                order.price(),
                None,
                None,
                false,
                None,
            )))
            .unwrap();
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        cache.borrow_mut().build_index();
        assert_eq!(
            cache
                .borrow()
                .client_order_id(&VenueOrderId::from(venue_order_id)),
            Some(&order.client_order_id()),
        );
        assert_eq!(
            cache.borrow().venue_order_id(&order.client_order_id()),
            Some(&VenueOrderId::from("0xreplacement")),
        );
    } else {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        submit_and_accept_order(&cache, &mut order, venue_order_id);
    }

    let mass_status = client
        .generate_mass_status(Some(60))
        .await
        .expect("mass status")
        .expect("mass status available");

    let fills = mass_status.fill_reports();
    assert!(mass_status.order_reports().is_empty());
    assert_eq!(fills.len(), 1);
    let fill = &fills[&VenueOrderId::from(venue_order_id)][0];
    assert_eq!(fill.last_qty, Quantity::from("6.0000"));
    assert_eq!(fill.commission, Money::zero(Currency::pUSD()));
    assert!(mass_status.reports_complete());
}

#[rstest]
#[case::unbounded_unfilled(None, "0.0000", "3.0000", "0.0000")]
#[case::bounded_unfilled(Some(60), "0.0000", "3.0000", "0.0000")]
#[case::unbounded_filled(None, "2.0000", "3.0000", "2.0000")]
#[case::bounded_filled(Some(60), "2.0000", "3.0000", "2.0000")]
#[case::unbounded_pending_without_prior_fill(None, "0.0000", "0.0000", "4.0000")]
#[case::bounded_pending_without_prior_fill(Some(60), "0.0000", "0.0000", "4.0000")]
#[tokio::test]
async fn test_mass_status_replacement_preserves_logical_order(
    #[case] lookback: Option<u64>,
    #[case] leg_filled: &str,
    #[case] prior_filled: &str,
    #[case] matched: &str,
) {
    let state = TestServerState::default();
    let mut row = load_json("http_open_orders_page.json")["data"][0].clone();
    row["id"] = json!("0xreplacement");
    row["original_size"] = json!((dec!(12) - prior_filled.parse::<Decimal>().unwrap()).to_string());
    row["size_matched"] = json!(matched);
    *state.orders_response_override.lock().await = Some(json!({
        "data": [row],
        "next_cursor": "LTE=",
    }));
    *state.trades_response_override.lock().await = Some(json!({
        "data": [],
        "next_cursor": "LTE=",
    }));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument.clone());
    let order = cache_replaced_order(&cache, &instrument, leg_filled, prior_filled, false);

    let mass_status = client
        .generate_mass_status(lookback)
        .await
        .unwrap()
        .unwrap();
    let reports = mass_status.order_reports();
    let report = reports.get(&VenueOrderId::from("0xreplacement")).unwrap();
    let events = generate_reconciliation_order_snapshot_events(
        &order,
        report,
        Some(&instrument),
        UnixNanos::from(1),
    );

    assert_eq!(reports.len(), 1);
    assert_eq!(report.client_order_id, Some(order.client_order_id()));
    assert_eq!(report.quantity, Quantity::from("12.0000"));
    assert_eq!(report.filled_qty, order.filled_qty());
    assert_eq!(
        report.order_status,
        if order.filled_qty().is_zero() {
            OrderStatus::Accepted
        } else {
            OrderStatus::PartiallyFilled
        }
    );
    assert!(
        events.is_empty(),
        "Unexpected reconciliation events: {events:?}"
    );
    assert_eq!(
        cache.borrow().order(&order.client_order_id()).unwrap(),
        &order
    );
}

#[rstest]
#[tokio::test]
async fn test_open_order_replacement_fetches_new_logical_fills() {
    let state = TestServerState::default();
    let mut row = load_json("http_open_orders_page.json")["data"][0].clone();
    row["id"] = json!("0xreplacement");
    row["original_size"] = json!("9.0000");
    row["size_matched"] = json!("4.0000");
    *state.orders_response_override.lock().await = Some(json!({
        "data": [row],
        "next_cursor": "LTE=",
    }));
    *state.trades_response_override.lock().await = Some(recovery_trades_response(
        "0xreplacement",
        "2.0000",
        "0.6000",
    ));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument.clone());
    let order = cache_replaced_order(&cache, &instrument, "2.0000", "3.0000", false);

    let reports = client
        .generate_order_status_reports(&GenerateOrderStatusReports {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(instrument_id),
            open_only: true,
            start: None,
            end: None,
            params: None,
            log_receipt_level: LogLevel::Info,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .unwrap();

    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].client_order_id, Some(order.client_order_id()));
    assert_eq!(reports[0].quantity, Quantity::from("12.0000"));
    assert_eq!(reports[0].filled_qty, Quantity::from("7.0000"));
}

#[rstest]
#[case::confirmed_unbounded(None, "CONFIRMED", "7.0000")]
#[case::confirmed_bounded(Some(60), "CONFIRMED", "7.0000")]
#[case::pending_unbounded(None, "MINED", "5.0000")]
#[case::pending_bounded(Some(60), "MINED", "5.0000")]
#[tokio::test]
async fn test_mass_status_replacement_caps_only_current_leg_fills(
    #[case] lookback: Option<u64>,
    #[case] trade_status: &str,
    #[case] expected_filled: &str,
) {
    let state = TestServerState::default();
    let mut row = load_json("http_open_orders_page.json")["data"][0].clone();
    row["id"] = json!("0xreplacement");
    row["original_size"] = json!("9.0000");
    row["size_matched"] = json!("4.0000");
    *state.orders_response_override.lock().await = Some(json!({
        "data": [row],
        "next_cursor": "LTE=",
    }));
    let mut trades = recovery_trades_response("0xreplacement", "2.0000", "0.6000");
    trades["data"][0]["status"] = json!(trade_status);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    trades["data"][0]["match_time"] = json!(now.to_string());
    *state.trades_response_override.lock().await = Some(trades);
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument.clone());
    let order = cache_replaced_order(&cache, &instrument, "2.0000", "3.0000", false);

    let mass_status = client
        .generate_mass_status(lookback)
        .await
        .unwrap()
        .unwrap();
    let reports = mass_status.order_reports();
    let report = reports.get(&VenueOrderId::from("0xreplacement")).unwrap();
    let events = generate_reconciliation_order_snapshot_events(
        &order,
        report,
        Some(&instrument),
        UnixNanos::from(1),
    );

    assert_eq!(report.quantity, Quantity::from("12.0000"));
    assert_eq!(report.filled_qty, Quantity::from(expected_filled));
    assert_eq!(report.order_status, OrderStatus::PartiallyFilled);
    assert!(
        events
            .iter()
            .all(|event| matches!(event, OrderEventAny::Filled(_))),
        "Unexpected reconciliation events: {events:?}"
    );
    assert_eq!(events.len(), usize::from(trade_status == "CONFIRMED"));
}

#[rstest]
#[case::partial("2.0000", OrderStatus::Canceled, "5.0000", false)]
#[case::filled("9.0000", OrderStatus::Filled, "12.0000", false)]
#[case::filled_after_prior_void("9.0000", OrderStatus::Filled, "11.0000", true)]
#[tokio::test]
async fn test_terminal_replacement_recovery_preserves_prior_fills(
    #[values("v1", "v2")] version: &str,
    #[case] leg_filled: &str,
    #[case] status: OrderStatus,
    #[case] filled_qty: &str,
    #[case] void_prior_fill: bool,
) {
    let state = TestServerState::default();
    *state.single_order_response.lock().await = Some(Value::Null);
    *state.trades_response_override.lock().await = Some(recovery_trades_response(
        "0xreplacement",
        leg_filled,
        "0.6000",
    ));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    configure_market_protocol(&mut client, &cache, &state, instrument_id, version).await;
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument.clone());
    let order = cache_replaced_order(&cache, &instrument, "0.0000", "3.0000", void_prior_fill);

    let report = client
        .generate_order_status_report(&GenerateOrderStatusReport {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(instrument_id),
            client_order_id: Some(order.client_order_id()),
            venue_order_id: Some(VenueOrderId::from("0xreplacement")),
            params: None,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .unwrap()
        .unwrap();

    assert_eq!(report.quantity, Quantity::from("12.0000"));
    assert_eq!(report.filled_qty, Quantity::from(filled_qty));
    assert_eq!(report.order_status, status);
    assert_eq!(report.avg_px, None);
}

fn cache_replaced_order(
    cache: &Rc<RefCell<Cache>>,
    instrument: &InstrumentAny,
    leg_filled: &str,
    prior_filled: &str,
    void_prior_fill: bool,
) -> OrderAny {
    let account_id = AccountId::from("POLYMARKET-001");
    let mut order = make_limit_order_at_price_and_quantity(
        "O-REPLACED-RESTART",
        instrument.id(),
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
        Price::from("0.5000"),
        Quantity::from("12.0000"),
    );
    order
        .apply(TestOrderEventStubs::submitted(&order, account_id))
        .unwrap();
    order
        .apply(TestOrderEventStubs::accepted(
            &order,
            account_id,
            VenueOrderId::from("0xoriginal"),
        ))
        .unwrap();

    if Quantity::from(prior_filled).is_positive() {
        order
            .apply(TestOrderEventStubs::filled(
                &order,
                instrument,
                Some(TradeId::from("prior-leg")),
                None,
                Some(Price::from("0.5000")),
                Some(Quantity::from(prior_filled)),
                Some(LiquiditySide::Taker),
                Some(Money::from("0.047490 pUSD")),
                None,
                Some(account_id),
            ))
            .unwrap();
    }

    if void_prior_fill {
        let fill = order
            .events()
            .into_iter()
            .find_map(|event| match event {
                OrderEventAny::Filled(fill) => Some(fill.clone()),
                _ => None,
            })
            .unwrap();

        let voided = OrderFillVoidedSpec::builder()
            .trader_id(fill.trader_id)
            .strategy_id(fill.strategy_id)
            .instrument_id(fill.instrument_id)
            .client_order_id(fill.client_order_id)
            .venue_order_id(fill.venue_order_id)
            .account_id(fill.account_id)
            .trade_id(fill.trade_id)
            .voided_qty(Quantity::from("1.0000"))
            .order_side(fill.order_side)
            .order_type(fill.order_type)
            .last_px(fill.last_px)
            .currency(fill.currency)
            .liquidity_side(fill.liquidity_side)
            .maybe_position_id(fill.position_id)
            .build();
        order.apply(OrderEventAny::FillVoided(voided)).unwrap();
    }

    order
        .apply(OrderEventAny::Updated(OrderUpdated::new(
            order.trader_id(),
            order.strategy_id(),
            instrument.id(),
            order.client_order_id(),
            order.quantity(),
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
            false,
            Some(VenueOrderId::from("0xreplacement")),
            Some(account_id),
            Some(Price::from("0.6000")),
            None,
            None,
            false,
            None,
        )))
        .unwrap();

    if Quantity::from(leg_filled).is_positive() {
        order
            .apply(TestOrderEventStubs::filled(
                &order,
                instrument,
                Some(TradeId::from("current-leg")),
                None,
                Some(Price::from("0.6000")),
                Some(Quantity::from(leg_filled)),
                Some(LiquiditySide::Taker),
                Some(Money::from("0.019500 pUSD")),
                None,
                Some(account_id),
            ))
            .unwrap();
    }

    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    cache.borrow_mut().build_index();
    assert_eq!(
        cache
            .borrow()
            .client_order_id(&VenueOrderId::from("0xoriginal")),
        Some(&order.client_order_id())
    );
    assert_eq!(
        cache
            .borrow()
            .client_order_id(&VenueOrderId::from("0xreplacement")),
        Some(&order.client_order_id())
    );
    assert_eq!(
        cache.borrow().venue_order_id(&order.client_order_id()),
        Some(&VenueOrderId::from("0xreplacement"))
    );
    order
}

#[rstest]
#[tokio::test]
async fn test_cached_closed_order_restart_does_not_rewrite_fill_quantity_or_commission(
    #[values("v1", "v2")] version: &str,
) {
    let venue_order_id = "0xcached";
    let commission = Money::from("0.047490 pUSD");
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system time after epoch")
        .as_secs();
    let mut trade = recovery_trades_response(venue_order_id, "6.0000", "0.5000")["data"][0].clone();
    trade["match_time"] = json!((now_secs - 60).to_string());
    let state = TestServerState::default();
    *state.orders_response_override.lock().await = Some(json!({
        "data": [],
        "next_cursor": "LTE=",
    }));
    *state.trades_response_override.lock().await = Some(json!({
        "data": [trade],
        "next_cursor": "LTE=",
    }));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    let account_id = AccountId::from("POLYMARKET-001");
    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    configure_market_protocol(&mut client, &cache, &state, instrument_id, version).await;
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument.clone());
    let mut order = make_limit_order(
        "O-CACHED-RESTART",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Ioc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, venue_order_id);
    let applied = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::from("trade-recovery")),
        None,
        Some(Price::from("0.5000")),
        Some(Quantity::from("6.0000")),
        Some(LiquiditySide::Taker),
        Some(commission),
        None,
        Some(account_id),
    );
    order = cache.borrow_mut().update_order(&applied).unwrap();

    let mass_status = client
        .generate_mass_status(Some(60))
        .await
        .expect("mass status")
        .expect("mass status available");
    assert!(mass_status.reports_complete());
    assert!(mass_status.order_reports().is_empty());
    let fill = &mass_status.fill_reports()[&VenueOrderId::from(venue_order_id)][0];
    assert_eq!(fill.last_qty, Quantity::from("6.0000"));
    assert_eq!(fill.commission, Money::zero(Currency::pUSD()));

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let mut manager = ExecutionManager::new(
        clock.clone(),
        cache.clone(),
        ExecutionManagerConfig::default(),
    )
    .unwrap();
    let mut engine = ExecutionEngine::new(clock, cache.clone(), None);
    engine.register_client(Box::new(client)).unwrap();
    let engine = Rc::new(RefCell::new(engine));
    manager.reconcile_execution_mass_status(&mass_status, &engine);

    let cached = cache
        .borrow()
        .order(&order.client_order_id())
        .unwrap()
        .clone();
    assert_eq!(cached.filled_qty(), Quantity::from("6.0000"));
    assert_eq!(cached.trade_ids(), vec![&TradeId::from("trade-recovery")]);
    assert_eq!(
        cached.commissions().values().copied().collect::<Vec<_>>(),
        vec![commission],
    );
}

#[rstest]
#[tokio::test]
async fn test_foreign_cached_order_does_not_complete_bounded_fill() {
    let venue_order_id = "0xcached";
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system time after epoch")
        .as_secs();
    let mut trade = recovery_trades_response(venue_order_id, "6.0000", "0.5000")["data"][0].clone();
    trade["match_time"] = json!((now_secs - 60).to_string());
    let state = TestServerState::default();
    *state.orders_response_override.lock().await = Some(json!({
        "data": [],
        "next_cursor": "LTE=",
    }));
    *state.trades_response_override.lock().await = Some(json!({
        "data": [trade],
        "next_cursor": "LTE=",
    }));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    let foreign_account = AccountId::from("POLYMARKET-002");
    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);
    let mut order = make_limit_order(
        "O-FOREIGN",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Ioc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    let submitted = TestOrderEventStubs::submitted(&order, foreign_account);
    order = cache.borrow_mut().update_order(&submitted).unwrap();
    let accepted =
        TestOrderEventStubs::accepted(&order, foreign_account, VenueOrderId::from(venue_order_id));
    cache.borrow_mut().update_order(&accepted).unwrap();

    let mass_status = client
        .generate_mass_status(Some(60))
        .await
        .expect("mass status")
        .expect("mass status available");

    let fill = &mass_status.fill_reports()[&VenueOrderId::from(venue_order_id)][0];
    assert!(mass_status.order_reports().is_empty());
    assert_eq!(fill.last_qty, Quantity::from("6.0000"));
    assert_eq!(fill.commission, Money::zero(Currency::pUSD()));
    assert!(!mass_status.reports_complete());
}

#[rstest]
#[tokio::test]
async fn test_cached_order_does_not_conceal_unmapped_in_scope_history() {
    let venue_order_id = "0xcached";
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system time after epoch")
        .as_secs();
    let mut mapped =
        recovery_trades_response(venue_order_id, "6.0000", "0.5000")["data"][0].clone();
    mapped["match_time"] = json!((now_secs - 60).to_string());
    let mut unmapped = mapped.clone();
    unmapped["id"] = json!("trade-unmapped");
    unmapped["asset_id"] = json!("999");
    unmapped["taker_order_id"] = json!("0xunmapped");
    let unmapped_instrument_id = InstrumentId::from(
        "0xdd22472e552920b8438158ea7238bfadfa4f736aa4cee91a6b86c39ead110917-999.POLYMARKET",
    );
    let state = TestServerState::default();
    *state.orders_response_override.lock().await = Some(json!({
        "data": [],
        "next_cursor": "LTE=",
    }));
    *state.trades_response_override.lock().await = Some(json!({
        "data": [mapped, unmapped],
        "next_cursor": "LTE=",
    }));
    let addr = start_mock_server(state).await;
    let instrument_id =
        InstrumentId::from(format!("{TEST_CONDITION_ID}-{TEST_TOKEN_ID}.POLYMARKET"));
    let mut config = create_test_exec_config(addr);
    config.instrument_config = Some(PolymarketInstrumentProviderConfig {
        load_ids: Some(vec![instrument_id, unmapped_instrument_id]),
        ..Default::default()
    });

    let (mut client, _rx, cache) = create_test_execution_client_from_config(config);
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);
    let mut order = make_limit_order(
        "O-CACHED-UNMAPPED",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Ioc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, venue_order_id);

    let mass_status = client
        .generate_mass_status(Some(60))
        .await
        .expect("mass status")
        .expect("mass status available");

    let fill = &mass_status.fill_reports()[&VenueOrderId::from(venue_order_id)][0];
    assert_eq!(mass_status.fill_reports().len(), 1);
    assert!(mass_status.order_reports().is_empty());
    assert_eq!(fill.last_qty, Quantity::from("6.0000"));
    assert_eq!(fill.commission, Money::zero(Currency::pUSD()));
    assert!(!mass_status.reports_complete());
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_lookback_marks_unparsable_trade_time_incomplete() {
    let state = TestServerState::default();
    *state.orders_response_override.lock().await = Some(json!({
        "data": [],
        "next_cursor": "LTE=",
    }));
    let mut trade = load_json("http_trades_page.json")["data"][0].clone();
    trade["match_time"] = json!("not-a-timestamp");
    *state.trades_response_override.lock().await = Some(json!({
        "data": [trade],
        "next_cursor": "LTE=",
    }));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let mass_status = client
        .generate_mass_status(Some(60))
        .await
        .expect("mass status")
        .expect("mass status available");

    assert!(mass_status.lookback_start().is_some());
    assert!(!mass_status.reports_complete());
    assert!(mass_status.fill_reports().is_empty());
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_validates_owned_binding_before_lookback_time() {
    let state = TestServerState::default();
    *state.orders_response_override.lock().await = Some(json!({
        "data": [],
        "next_cursor": "LTE=",
    }));
    let mut trade = load_json("http_trades_page.json")["data"][0].clone();
    trade["market"] = json!("0x1111111111111111111111111111111111111111111111111111111111111111");
    trade["match_time"] = json!("not-a-timestamp");
    *state.trades_response_override.lock().await = Some(json!({
        "data": [trade],
        "next_cursor": "LTE=",
    }));
    let addr = start_mock_server(state).await;
    let instrument_id =
        InstrumentId::from(format!("{TEST_CONDITION_ID}-{TEST_TOKEN_ID}.POLYMARKET"));
    let mut config = create_test_exec_config(addr);
    config.instrument_config = Some(PolymarketInstrumentProviderConfig {
        load_ids: Some(vec![instrument_id]),
        ..Default::default()
    });

    let (mut client, _rx, cache) = create_test_execution_client_from_config(config);
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let error = client
        .generate_mass_status(Some(60))
        .await
        .expect_err("owned contradictory evidence must fail before lookback exclusion");

    assert!(error.to_string().contains("condition"));
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_validates_owned_maker_binding_before_lookback_time() {
    let state = TestServerState::default();
    *state.orders_response_override.lock().await = Some(json!({
        "data": [],
        "next_cursor": "LTE=",
    }));
    let mut trade = load_json("http_trade_report.json");
    trade["trader_side"] = json!("MAKER");
    trade["maker_orders"][0]["owner"] = json!("00000000-0000-0000-0000-000000000001");
    trade["market"] = json!("0x1111111111111111111111111111111111111111111111111111111111111111");
    trade["match_time"] = json!("not-a-timestamp");
    *state.trades_response_override.lock().await = Some(json!({
        "data": [trade],
        "next_cursor": "LTE=",
    }));
    let addr = start_mock_server(state).await;
    let instrument_id =
        InstrumentId::from(format!("{TEST_CONDITION_ID}-{TEST_TOKEN_ID}.POLYMARKET"));
    let mut config = create_test_exec_config(addr);
    config.instrument_config = Some(PolymarketInstrumentProviderConfig {
        load_ids: Some(vec![instrument_id]),
        ..Default::default()
    });

    let (mut client, _rx, cache) = create_test_execution_client_from_config(config);
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let error = client
        .generate_mass_status(Some(60))
        .await
        .expect_err("owned maker contradiction must fail before lookback exclusion");

    assert!(error.to_string().contains("condition"));
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_ignores_foreign_unparsable_trade_time() {
    let state = TestServerState::default();
    *state.orders_response_override.lock().await = Some(json!({
        "data": [],
        "next_cursor": "LTE=",
    }));
    let mut trade = load_json("http_trades_page.json")["data"][0].clone();
    trade["maker_address"] = json!("0x1111111111111111111111111111111111111111");
    trade["owner"] = json!("foreign-api-key");
    trade["match_time"] = json!("not-a-timestamp");
    *state.trades_response_override.lock().await = Some(json!({
        "data": [trade],
        "next_cursor": "LTE=",
    }));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let mass_status = client
        .generate_mass_status(Some(60))
        .await
        .expect("foreign trade is outside account scope")
        .expect("mass status available");

    assert!(mass_status.reports_complete());
    assert!(mass_status.fill_reports().is_empty());
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_ignores_out_of_scope_unparsable_maker_trade() {
    let state = TestServerState::default();
    *state.orders_response_override.lock().await = Some(json!({
        "data": [],
        "next_cursor": "LTE=",
    }));
    let mut trade = load_json("http_trades_page.json")["data"][0].clone();
    trade["trader_side"] = json!("MAKER");
    trade["market"] = json!("0x1111111111111111111111111111111111111111111111111111111111111111");
    trade["match_time"] = json!("not-a-timestamp");
    *state.trades_response_override.lock().await = Some(json!({
        "data": [trade],
        "next_cursor": "LTE=",
    }));
    let addr = start_mock_server(state).await;
    let instrument_id =
        InstrumentId::from(format!("{TEST_CONDITION_ID}-{TEST_TOKEN_ID}.POLYMARKET"));
    let mut config = create_test_exec_config(addr);
    config.instrument_config = Some(PolymarketInstrumentProviderConfig {
        load_ids: Some(vec![instrument_id]),
        ..Default::default()
    });

    let (mut client, _rx, cache) = create_test_execution_client_from_config(config);
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let mass_status = client
        .generate_mass_status(Some(60))
        .await
        .expect("out-of-scope trade is outside the bounded report")
        .expect("mass status available");

    assert!(mass_status.reports_complete());
    assert!(mass_status.fill_reports().is_empty());
}

#[rstest]
#[case::valid_taker("TAKER", false)]
#[case::invalid_taker("TAKER", true)]
#[case::valid_maker("MAKER", false)]
#[case::invalid_maker("MAKER", true)]
#[tokio::test]
async fn test_generate_mass_status_ignores_loaded_out_of_scope_trade_before_validation(
    #[case] trader_side: &str,
    #[case] invalid_binding: bool,
) {
    let state = TestServerState::default();
    *state.orders_response_override.lock().await = Some(json!({
        "data": [],
        "next_cursor": "LTE=",
    }));
    let mut trade = load_json("http_trade_report.json");
    trade["trader_side"] = json!(trader_side);
    if invalid_binding {
        trade["market"] =
            json!("0x1111111111111111111111111111111111111111111111111111111111111111");
    }

    if trader_side == "MAKER" {
        trade["maker_orders"][0]["owner"] = json!("00000000-0000-0000-0000-000000000001");
    }

    *state.trades_response_override.lock().await = Some(json!({
        "data": [trade],
        "next_cursor": "LTE=",
    }));
    let addr = start_mock_server(state).await;
    let loaded_instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    let mut config = create_test_exec_config(addr);
    config.instrument_config = Some(PolymarketInstrumentProviderConfig {
        load_ids: Some(vec![InstrumentId::from(OTHER_INSTRUMENT_ID)]),
        ..Default::default()
    });

    let (mut client, _rx, cache) = create_test_execution_client_from_config(config);
    add_instrument_to_cache_with_size_precision(&cache, loaded_instrument_id, 4);
    let instrument = cache
        .borrow()
        .instrument(&loaded_instrument_id)
        .unwrap()
        .clone();
    client.on_instrument(instrument);

    let mass_status = client
        .generate_mass_status(None)
        .await
        .expect("loaded out-of-scope trade is excluded before validation")
        .expect("mass status available");

    assert!(mass_status.reports_complete());
    assert!(mass_status.fill_reports().is_empty());
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_applies_load_ids_to_all_report_types() {
    let state = TestServerState::default();
    let order = load_json("http_open_orders_page.json")["data"][0].clone();
    let mut invalid_order = order.clone();
    invalid_order["id"] =
        json!("0xbbbb000000000000000000000000000000000000000000000000000000000002");
    invalid_order["market"] =
        json!("0x1111111111111111111111111111111111111111111111111111111111111111");
    let mut unmapped_order = invalid_order.clone();
    unmapped_order["id"] =
        json!("0xbbbb000000000000000000000000000000000000000000000000000000000003");
    unmapped_order["asset_id"] = json!("unmapped-out-of-scope-token");
    *state.orders_response_override.lock().await = Some(json!({
        "data": [order, invalid_order, unmapped_order],
        "next_cursor": "LTE=",
    }));
    *state.trades_response_override.lock().await = Some(json!({
        "data": [load_json("http_trade_report.json")],
        "next_cursor": "LTE=",
    }));
    let position = json!({
        "token_id": TEST_TOKEN_ID,
        "condition_id": TEST_CONDITION_ID,
        "current_size": "25.0000",
        "avg_price": "0.5000",
    });
    let mut unmapped_position = position.clone();
    unmapped_position["token_id"] = json!("unmapped-out-of-scope-token");
    *state.positions_response_override.lock().await = Some(json!([position, unmapped_position]));
    let addr = start_mock_server(state.clone()).await;
    let loaded_instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    let mut config = create_test_exec_config(addr);
    config.instrument_config = Some(PolymarketInstrumentProviderConfig {
        load_ids: Some(vec![InstrumentId::from(OTHER_INSTRUMENT_ID)]),
        ..Default::default()
    });

    let (mut client, _rx, cache) = create_test_execution_client_from_config(config);
    add_instrument_to_cache_with_size_precision(&cache, loaded_instrument_id, 4);
    let instrument = cache
        .borrow()
        .instrument(&loaded_instrument_id)
        .unwrap()
        .clone();
    client.on_instrument(instrument);

    let mass_status = client
        .generate_mass_status(Some(60))
        .await
        .expect("loaded out-of-scope evidence is excluded consistently")
        .expect("mass status available");

    assert!(mass_status.reports_complete());
    assert!(mass_status.order_reports().is_empty());
    assert!(mass_status.fill_reports().is_empty());
    assert!(mass_status.position_reports().is_empty());
    assert!(state.market_queries.lock().await.is_empty());
}

#[rstest]
#[tokio::test]
async fn test_generate_position_status_reports_drops_unmapped_dust_before_mapping() {
    let state = TestServerState::default();
    *state.positions_response_override.lock().await = Some(json!([
        {
            "token_id": "11111111111111111111111111111111111111111111111111111111111111111",
            "condition_id": "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "current_size": "0.0000",
            "avg_price": "0.5000",
        },
        {
            "token_id": "22222222222222222222222222222222222222222222222222222222222222222",
            "condition_id": "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "current_size": "0.0050",
            "avg_price": "0.5000",
        },
    ]));
    let addr = start_mock_server(state.clone()).await;
    let (client, _rx, _cache) = create_test_execution_client(addr);

    let reports = client
        .generate_position_status_reports(&GeneratePositionStatusReports {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: None,
            start: None,
            end: None,
            params: None,
            log_receipt_level: LogLevel::Info,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .expect("zero and dust positions are discarded before instrument mapping");

    assert!(reports.is_empty());
    assert!(state.market_queries.lock().await.is_empty());
}

#[rstest]
#[case::redeemable(true, false)]
#[case::settled(false, true)]
#[tokio::test]
async fn test_generate_mass_status_omits_unloaded_resolved_position(
    #[case] redeemable: bool,
    #[case] settled: bool,
) {
    let state = TestServerState::default();
    *state.orders_response_override.lock().await = Some(json!({
        "data": [],
        "next_cursor": "LTE=",
    }));
    *state.trades_response_override.lock().await = Some(json!({
        "data": [],
        "next_cursor": "LTE=",
    }));
    let condition_id = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let token_id = "99999999999999999999999999999999999999999999999999999999999999999";
    *state.positions_response_override.lock().await = Some(json!([{
        "token_id": token_id,
        "condition_id": condition_id,
        "current_size": "5.952300",
        "avg_price": "0.4200",
        "redeemable": redeemable,
    }]));
    let addr = start_mock_server(state.clone()).await;
    let (client, _rx, cache) = create_test_execution_client(addr);

    if settled {
        let instrument_id =
            InstrumentId::from(format!("{condition_id}-{token_id}.POLYMARKET").as_str());
        cache
            .borrow_mut()
            .add_instrument_close(InstrumentClose::new(
                instrument_id,
                Price::from("1.0000"),
                InstrumentCloseType::ContractExpired,
                UnixNanos::from(1),
                UnixNanos::from(1),
            ))
            .unwrap();
    }

    let mass_status = client
        .generate_mass_status(Some(60))
        .await
        .expect("a resolved balance is omitted before instrument mapping")
        .expect("mass status available");

    assert!(mass_status.position_reports().is_empty());
    assert!(state.market_queries.lock().await.is_empty());
}

#[rstest]
#[case::redeemable(true, false)]
#[case::settled(false, true)]
#[tokio::test]
async fn test_generate_position_status_reports_omit_unloaded_resolved_position(
    #[case] redeemable: bool,
    #[case] settled: bool,
    #[values(ReportMode::Inline, ReportMode::Worker)] mode: ReportMode,
) {
    let state = TestServerState::default();
    let condition_id = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let token_id = "99999999999999999999999999999999999999999999999999999999999999999";
    *state.positions_response_override.lock().await = Some(json!([{
        "token_id": token_id,
        "condition_id": condition_id,
        "current_size": "5.952300",
        "avg_price": "0.4200",
        "redeemable": redeemable,
    }]));
    let addr = start_mock_server(state.clone()).await;
    let (client, _rx, cache) = create_test_execution_client(addr);

    if settled {
        let instrument_id =
            InstrumentId::from(format!("{condition_id}-{token_id}.POLYMARKET").as_str());
        cache
            .borrow_mut()
            .add_instrument_close(InstrumentClose::new(
                instrument_id,
                Price::from("1.0000"),
                InstrumentCloseType::ContractExpired,
                UnixNanos::from(1),
                UnixNanos::from(1),
            ))
            .unwrap();
    }

    let reports = mode
        .position_status_reports(
            &client,
            &GeneratePositionStatusReports {
                command_id: UUID4::new(),
                ts_init: UnixNanos::default(),
                instrument_id: None,
                start: None,
                end: None,
                params: None,
                log_receipt_level: LogLevel::Info,
                correlation_id: None,
                causation_id: None,
            },
        )
        .await
        .expect("a resolved balance is omitted before instrument mapping");

    assert!(reports.is_empty());
    assert!(state.market_queries.lock().await.is_empty());
}

#[rstest]
#[case::loaded(true, Some(true))]
#[case::missing(false, Some(true))]
#[case::no_sender(true, None)]
#[case::closed_receiver(true, Some(false))]
#[tokio::test]
async fn test_connect_loads_wallet_instruments(
    #[case] metadata_available: bool,
    #[case] receiver_open: Option<bool>,
) {
    let state = TestServerState::default();
    let market = load_json("gamma_market_past_end_date_open.json");
    let condition = market["conditionId"].as_str().unwrap().to_string();
    let tokens: Vec<String> =
        serde_json::from_str(market["clobTokenIds"].as_str().unwrap()).unwrap();
    let instrument_id =
        InstrumentId::from(format!("{condition}-{}.POLYMARKET", tokens[0]).as_str());
    let mut order = load_json("http_open_order.json");
    order["market"] = json!(condition);
    order["asset_id"] = json!(tokens[0]);
    order["maker_address"] = json!(TEST_SIGNER_ADDRESS);
    order["size_matched"] = json!("0");
    let mut second_order = order.clone();
    second_order["id"] = json!("wallet-order-2");
    *state.orders_response_override.lock().await =
        Some(json!({"data": [order, second_order], "next_cursor": "LTE="}));
    *state.trades_response_override.lock().await = Some(json!({"data": [], "next_cursor": "LTE="}));
    *state.positions_response_override.lock().await = Some(json!([{
        "token_id": tokens[0], "condition_id": condition,
        "current_size": "7.1234", "avg_price": "0.321",
    }]));

    *state.gamma_response.lock().await = metadata_available.then(|| json!([market]));

    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("POLYMARKET-001"));
    let (data_tx, mut data_rx) = tokio::sync::mpsc::unbounded_channel();
    if let Some(open) = receiver_open {
        replace_data_event_sender(data_tx);

        if !open {
            data_rx.close();
        }
    }

    client.start().unwrap();

    client.connect().await.unwrap();
    let mut emitted = Vec::new();
    while let Ok(event) = data_rx.try_recv() {
        emitted.push(event);
    }

    let result = client.generate_mass_status(None).await;
    client.disconnect().await.unwrap();

    let queries = state.gamma_queries.lock().await;
    assert_eq!(queries.len(), if metadata_available { 1 } else { 2 });
    assert_eq!(queries[0]["condition_ids"], condition);

    if !metadata_available || receiver_open != Some(true) {
        assert!(emitted.is_empty());
        result.expect_err("Unemitted wallet instruments must prevent reconciliation");
        return;
    }

    assert_eq!(emitted.len(), 1);

    let DataEvent::Data(Data::Instrument(instrument)) = &emitted[0] else {
        panic!("expected wallet instrument event, was {:?}", emitted[0]);
    };

    assert_eq!(instrument.id(), instrument_id);
    let mass_status = result.unwrap().unwrap();
    assert_eq!(mass_status.order_reports().len(), 2);
    assert_eq!(mass_status.position_reports().len(), 1);
}

#[rstest]
#[case::out_of_scope(false)]
#[case::lookup_failure(true)]
#[tokio::test]
async fn test_connect_skips_wallet_instruments(#[case] lookup_fails: bool) {
    let state = TestServerState::default();
    let market = load_json("gamma_market_past_end_date_open.json");
    let tokens: Vec<String> =
        serde_json::from_str(market["clobTokenIds"].as_str().unwrap()).unwrap();
    let mut order = load_json("http_open_order.json");
    order["market"] = market["conditionId"].clone();
    order["asset_id"] = json!(tokens[0]);
    order["maker_address"] = json!(TEST_SIGNER_ADDRESS);
    *state.orders_response_override.lock().await =
        Some(json!({"data": [order], "next_cursor": "LTE="}));
    *state.gamma_response.lock().await = Some(json!([market]));
    if lookup_fails {
        *state.orders_response_status.lock().await = StatusCode::INTERNAL_SERVER_ERROR;
    }

    let addr = start_mock_server(state.clone()).await;
    let mut config = create_test_exec_config(addr);
    if !lookup_fails {
        config.instrument_config = Some(PolymarketInstrumentProviderConfig {
            load_ids: Some(vec![InstrumentId::from(OTHER_INSTRUMENT_ID)]),
            ..Default::default()
        });
    }

    let (mut client, _rx, cache) = create_test_execution_client_from_config(config);
    add_test_account_to_cache(&cache, AccountId::from("POLYMARKET-001"));
    let (data_tx, mut data_rx) = tokio::sync::mpsc::unbounded_channel();
    replace_data_event_sender(data_tx);
    client.start().unwrap();

    client.connect().await.unwrap();
    client.disconnect().await.unwrap();

    assert!(state.gamma_queries.lock().await.is_empty());
    assert!(data_rx.try_recv().is_err());
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_rejects_malformed_in_scope_unmapped_position() {
    let state = TestServerState::default();
    *state.orders_response_override.lock().await = Some(json!({
        "data": [],
        "next_cursor": "LTE=",
    }));
    *state.trades_response_override.lock().await = Some(json!({
        "data": [],
        "next_cursor": "LTE=",
    }));
    let condition_id = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let token_id = "99999999999999999999999999999999999999999999999999999999999999999";
    *state.positions_response_override.lock().await = Some(json!([{
        "token_id": token_id,
        "condition_id": condition_id,
        "current_size": "79228162514264337593543950335",
        "avg_price": "0.5000",
    }]));
    let addr = start_mock_server(state).await;
    let position_instrument_id =
        InstrumentId::from(format!("{condition_id}-{token_id}.POLYMARKET").as_str());
    let mut config = create_test_exec_config(addr);
    config.instrument_config = Some(PolymarketInstrumentProviderConfig {
        load_ids: Some(vec![position_instrument_id]),
        ..Default::default()
    });

    let (client, _rx, _cache) = create_test_execution_client_from_config(config);

    let error = client
        .generate_mass_status(Some(60))
        .await
        .expect_err("an in-scope unmapped position must fail before size conversion");

    assert!(
        error.to_string().contains("unmapped in-scope position"),
        "unexpected error: {error:#}"
    );
}

#[rstest]
#[case(Some("v1"))]
#[case(Some("v2"))]
#[case(None)]
#[case(Some("unknown"))]
#[tokio::test]
async fn test_generate_position_reports_reject_malformed_position_with_wrong_loaded_condition(
    #[case] version: Option<&str>,
    #[values(false, true)] direct_report: bool,
) {
    let state = TestServerState::default();
    *state.orders_response_override.lock().await = Some(json!({
        "data": [],
        "next_cursor": "LTE=",
    }));
    *state.trades_response_override.lock().await = Some(json!({
        "data": [],
        "next_cursor": "LTE=",
    }));
    let loaded_condition = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let reported_condition = "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let token_id = "99999999999999999999999999999999999999999999999999999999999999999";
    *state.positions_response_override.lock().await = Some(json!([{
        "token_id": token_id,
        "condition_id": reported_condition,
        "current_size": "79228162514264337593543950335",
        "avg_price": "0.5000",
    }]));
    let mut market = load_json("clob_market_response.json");
    market["version"] = json!(version);
    market["condition_id"] = json!(reported_condition);
    state
        .market_responses
        .lock()
        .await
        .insert(reported_condition.into(), (StatusCode::OK, market));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    let loaded_instrument_id =
        InstrumentId::from(format!("{loaded_condition}-{token_id}.POLYMARKET").as_str());
    add_instrument_to_cache_with_binding(
        &cache,
        loaded_instrument_id,
        (token_id, loaded_condition, "Yes"),
        "0.0001",
        4,
    );
    let instrument = cache
        .borrow()
        .instrument(&loaded_instrument_id)
        .unwrap()
        .clone();
    client.on_instrument(instrument);
    let error = if direct_report {
        client
            .generate_position_status_reports(&GeneratePositionStatusReports {
                command_id: UUID4::new(),
                ts_init: UnixNanos::default(),
                instrument_id: None,
                start: None,
                end: None,
                params: None,
                log_receipt_level: LogLevel::Info,
                correlation_id: None,
                causation_id: None,
            })
            .await
            .expect_err("a token match cannot authorize a contradictory condition")
    } else {
        client
            .generate_mass_status(Some(60))
            .await
            .expect_err("a token match cannot authorize a contradictory condition")
    };

    assert!(
        error.to_string().contains("unmapped in-scope position"),
        "unexpected error: {error:#}"
    );
    assert!(state.market_queries.lock().await.is_empty());
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_lookback_marks_in_scope_historical_incomplete() {
    let state = TestServerState::default();
    *state.orders_response_override.lock().await = Some(json!({
        "data": [],
        "next_cursor": "LTE=",
    }));
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system time after epoch")
        .as_secs();
    let mut trade = load_json("http_trades_page.json")["data"][0].clone();
    trade["match_time"] = json!(now_secs.to_string());
    *state.trades_response_override.lock().await = Some(json!({
        "data": [trade],
        "next_cursor": "LTE=",
    }));
    let addr = start_mock_server(state).await;
    let (client, _rx, _cache) = create_test_execution_client(addr);

    let mass_status = client
        .generate_mass_status(Some(60))
        .await
        .expect("mass status")
        .expect("mass status available");

    assert!(mass_status.lookback_start().is_some());
    assert!(!mass_status.reports_complete());
    assert!(mass_status.fill_reports().is_empty());
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_treats_condition_hex_case_as_same_load_scope() {
    let state = TestServerState::default();
    *state.orders_response_override.lock().await = Some(json!({
        "data": [],
        "next_cursor": "LTE=",
    }));
    let mut trade = load_json("http_trades_page.json")["data"][0].clone();
    let token_id = trade["asset_id"].as_str().unwrap().to_string();
    trade["market"] = json!(TEST_CONDITION_ID.to_ascii_uppercase());
    *state.trades_response_override.lock().await = Some(json!({
        "data": [trade],
        "next_cursor": "LTE=",
    }));
    let addr = start_mock_server(state).await;
    let configured_id =
        InstrumentId::from(format!("{TEST_CONDITION_ID}-{token_id}.POLYMARKET").as_str());
    let mut config = create_test_exec_config(addr);
    config.instrument_config = Some(PolymarketInstrumentProviderConfig {
        load_ids: Some(vec![configured_id]),
        ..Default::default()
    });

    let (client, _rx, _cache) = create_test_execution_client_from_config(config);

    let mass_status = client
        .generate_mass_status(Some(60))
        .await
        .expect("case-equivalent condition remains in configured reconciliation scope")
        .expect("mass status available");

    assert!(!mass_status.reports_complete());
    assert!(mass_status.fill_reports().is_empty());
}

#[rstest]
#[tokio::test]
async fn test_generate_fill_reports_drops_foreign_taker_trade() {
    let state = TestServerState::default();
    let mut trade = load_json("http_trade_report.json");
    trade["market"] = json!(TEST_CONDITION_ID);
    trade["maker_address"] = json!("0x1111111111111111111111111111111111111111");
    trade["owner"] = json!("foreign-api-key");
    *state.trades_response_override.lock().await = Some(json!({
        "data": [trade],
        "next_cursor": "LTE=",
    }));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let reports = client
        .generate_fill_reports(GenerateFillReports {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(instrument_id),
            venue_order_id: None,
            start: None,
            end: None,
            params: None,
            log_receipt_level: LogLevel::Info,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .expect("foreign taker trade is outside local report scope");

    assert!(reports.is_empty());
}

#[rstest]
#[case("TAKER")]
#[case("MAKER")]
#[tokio::test]
async fn test_generate_fill_reports_scopes_venue_order_before_binding(#[case] trader_side: &str) {
    let target_order_id = "0x1111111111111111111111111111111111111111111111111111111111111111";
    let unrelated_order_id = "0x2222222222222222222222222222222222222222222222222222222222222222";
    let state = TestServerState::default();
    let mut target = load_json("http_trade_report.json");
    target["market"] = json!(TEST_CONDITION_ID);
    target["trader_side"] = json!(trader_side);
    let (trades, contradiction_field) = if trader_side == "MAKER" {
        let mut target_leg = target["maker_orders"][0].clone();
        target_leg["owner"] = json!("00000000-0000-0000-0000-000000000001");
        target_leg["order_id"] = json!(target_order_id);

        let mut contradictory_leg = target_leg.clone();
        contradictory_leg["order_id"] = json!(unrelated_order_id);
        contradictory_leg["outcome"] = json!("No");
        target["maker_orders"] = json!([target_leg, contradictory_leg]);
        (vec![target], "outcome")
    } else {
        target["taker_order_id"] = json!(target_order_id);
        let mut contradictory = target.clone();
        contradictory["id"] = json!("trade-unrelated-condition");
        contradictory["market"] =
            json!("0x3333333333333333333333333333333333333333333333333333333333333333");
        contradictory["taker_order_id"] = json!(unrelated_order_id);
        (vec![target, contradictory], "condition")
    };

    *state.trades_response_override.lock().await = Some(json!({
        "data": trades,
        "next_cursor": "LTE=",
    }));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let command = |venue_order_id| GenerateFillReports {
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        instrument_id: Some(instrument_id),
        venue_order_id,
        start: None,
        end: None,
        params: None,
        log_receipt_level: LogLevel::Info,
        correlation_id: None,
        causation_id: None,
    };

    let error = client
        .generate_fill_reports(command(None))
        .await
        .expect_err("unscoped contradictory evidence must fail closed");
    assert!(error.to_string().contains(contradiction_field));

    let reports = client
        .generate_fill_reports(command(Some(VenueOrderId::from(target_order_id))))
        .await
        .expect("unrelated order evidence is outside the requested scope");

    assert_eq!(reports.len(), 1);
    assert_eq!(
        reports[0].venue_order_id,
        VenueOrderId::from(target_order_id)
    );
    assert_eq!(
        reports[0].last_qty,
        Quantity::from(if trader_side == "MAKER" {
            "20.0000"
        } else {
            "25.0000"
        })
    );
    assert_eq!(reports[0].last_px, Price::from("0.5000"));
}

#[rstest]
#[tokio::test]
async fn test_generate_fill_reports_rejects_duplicate_owned_maker_order() {
    let target_order_id = "0x1111111111111111111111111111111111111111111111111111111111111111";
    let state = TestServerState::default();
    let mut trade = load_json("http_trade_report.json");
    trade["market"] = json!(TEST_CONDITION_ID);
    trade["trader_side"] = json!("MAKER");
    let mut target_leg = trade["maker_orders"][0].clone();
    target_leg["owner"] = json!("00000000-0000-0000-0000-000000000001");
    target_leg["order_id"] = json!(target_order_id);
    trade["maker_orders"] = json!([target_leg.clone(), target_leg]);
    *state.trades_response_override.lock().await = Some(json!({
        "data": [trade],
        "next_cursor": "LTE=",
    }));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let error = client
        .generate_fill_reports(GenerateFillReports {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(instrument_id),
            venue_order_id: None,
            start: None,
            end: None,
            params: None,
            log_receipt_level: LogLevel::Info,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .expect_err("duplicate owned maker order must fail the complete operation");

    assert!(error.to_string().contains("appears more than once"));
}

#[rstest]
#[case::collection_taker(false, false, "CONFIRMED", 1)]
#[case::collection_maker(true, false, "CONFIRMED", 1)]
#[case::target_confirmed(false, true, "CONFIRMED", 1)]
#[case::target_pending(false, true, "MINED", 0)]
#[case::target_failed(false, true, "FAILED", 0)]
#[tokio::test]
async fn test_generate_fill_reports_reconciles_identical_duplicate_trade_id(
    #[case] maker: bool,
    #[case] targeted: bool,
    #[case] status: &str,
    #[case] expected_reports: usize,
    #[values(ReportMode::Inline, ReportMode::Worker)] mode: ReportMode,
) {
    let target_order_id = "0x1111111111111111111111111111111111111111111111111111111111111111";
    let state = TestServerState::default();
    let mut trades = recovery_trades_response(target_order_id, "10.0000", "0.5000");
    set_recovery_trade_role(&mut trades, target_order_id, maker);
    trades["data"][0]["status"] = json!(status);
    let duplicate = trades["data"][0].clone();
    trades["data"]
        .as_array_mut()
        .expect("trade page data array")
        .push(duplicate);
    *state.trades_response_override.lock().await = Some(trades);
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let reports = mode
        .fill_reports(
            &client,
            GenerateFillReports {
                command_id: UUID4::new(),
                ts_init: UnixNanos::default(),
                instrument_id: Some(instrument_id),
                venue_order_id: targeted.then(|| VenueOrderId::from(target_order_id)),
                start: None,
                end: None,
                params: None,
                log_receipt_level: LogLevel::Info,
                correlation_id: None,
                causation_id: None,
            },
        )
        .await
        .expect("an identical repeated selected trade row is idempotent");

    assert_eq!(reports.len(), expected_reports);
}

#[rstest]
#[case::collection_taker(false, false, "CONFIRMED")]
#[case::collection_maker(true, false, "CONFIRMED")]
#[case::target_confirmed(false, true, "CONFIRMED")]
#[case::target_pending(false, true, "MINED")]
#[case::target_failed(false, true, "FAILED")]
#[tokio::test]
async fn test_generate_fill_reports_rejects_contradictory_duplicate_trade_id(
    #[case] maker: bool,
    #[case] targeted: bool,
    #[case] status: &str,
    #[values(ReportMode::Inline, ReportMode::Worker)] mode: ReportMode,
) {
    let target_order_id = "0x1111111111111111111111111111111111111111111111111111111111111111";
    let state = TestServerState::default();
    let mut trades = recovery_trades_response(target_order_id, "10.0000", "0.5000");
    set_recovery_trade_role(&mut trades, target_order_id, maker);
    trades["data"][0]["status"] = json!(status);
    let mut duplicate = trades["data"][0].clone();
    duplicate["price"] = json!("0.7000");
    trades["data"]
        .as_array_mut()
        .expect("trade page data array")
        .push(duplicate);
    *state.trades_response_override.lock().await = Some(trades);
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let error = mode
        .fill_reports(
            &client,
            GenerateFillReports {
                command_id: UUID4::new(),
                ts_init: UnixNanos::default(),
                instrument_id: Some(instrument_id),
                venue_order_id: targeted.then(|| VenueOrderId::from(target_order_id)),
                start: None,
                end: None,
                params: None,
                log_receipt_level: LogLevel::Info,
                correlation_id: None,
                causation_id: None,
            },
        )
        .await
        .expect_err("contradictory repeated selected trade evidence must fail the operation");

    assert!(error.to_string().contains("contradictory evidence"));
}

#[rstest]
#[tokio::test]
async fn test_generate_fill_reports_ignores_duplicate_unrelated_target_trade_id() {
    let target_order_id = "0x1111111111111111111111111111111111111111111111111111111111111111";
    let unrelated_order_id = "0x2222222222222222222222222222222222222222222222222222222222222222";
    let state = TestServerState::default();
    let mut trades = recovery_trades_response(target_order_id, "10.0000", "0.5000");
    let mut unrelated = trades["data"][0].clone();
    unrelated["taker_order_id"] = json!(unrelated_order_id);
    trades["data"]
        .as_array_mut()
        .expect("trade page data array")
        .insert(0, unrelated);
    *state.trades_response_override.lock().await = Some(trades);
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let reports = client
        .generate_fill_reports(GenerateFillReports {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(instrument_id),
            venue_order_id: Some(VenueOrderId::from(target_order_id)),
            start: None,
            end: None,
            params: None,
            log_receipt_level: LogLevel::Info,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .expect("an unrelated row must not poison target trade identity");

    assert_eq!(reports.len(), 1);
    assert_eq!(
        reports[0].venue_order_id,
        VenueOrderId::from(target_order_id)
    );
}

#[rstest]
#[tokio::test]
async fn test_generate_fill_reports_ignores_duplicate_unselected_collection_trade_id() {
    let target_order_id = "0x1111111111111111111111111111111111111111111111111111111111111111";
    let other_token = "99999999999999999999999999999999999999999999999999999999999999999";
    let other_condition = "0x9999999999999999999999999999999999999999999999999999999999999999";
    let state = TestServerState::default();
    let mut trades = recovery_trades_response(target_order_id, "10.0000", "0.5000");
    let selected = trades["data"][0].clone();
    let mut foreign = selected.clone();
    foreign["maker_address"] = json!("0x1111111111111111111111111111111111111111");
    foreign["owner"] = json!("foreign-api-key");
    let mut wrong_instrument = selected.clone();
    wrong_instrument["asset_id"] = json!(other_token);
    wrong_instrument["market"] = json!(other_condition);
    trades["data"] = json!([foreign, wrong_instrument, selected]);
    *state.trades_response_override.lock().await = Some(trades);
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let other_instrument_id = InstrumentId::from("OTHER-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_binding(
        &cache,
        other_instrument_id,
        (other_token, other_condition, "Yes"),
        "0.0001",
        4,
    );
    let other = cache
        .borrow()
        .instrument(&other_instrument_id)
        .unwrap()
        .clone();
    client.on_instrument(other);

    let reports = client
        .generate_fill_reports(GenerateFillReports {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(instrument_id),
            venue_order_id: None,
            start: None,
            end: None,
            params: None,
            log_receipt_level: LogLevel::Info,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .expect("foreign and instrument-filtered rows must not poison selected trade identity");

    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].instrument_id, instrument_id);
}

#[rstest]
#[tokio::test]
async fn test_generate_mass_status_ignores_duplicate_out_of_window_trade_id() {
    let target_order_id = "0x1111111111111111111111111111111111111111111111111111111111111111";
    let state = TestServerState::default();
    *state.orders_response_override.lock().await = Some(json!({
        "data": [],
        "next_cursor": "LTE=",
    }));
    let mut trades = recovery_trades_response(target_order_id, "10.0000", "0.5000");
    let duplicate = trades["data"][0].clone();
    trades["data"]
        .as_array_mut()
        .expect("trade page data array")
        .push(duplicate);
    *state.trades_response_override.lock().await = Some(trades);
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let mass_status = client
        .generate_mass_status(Some(60))
        .await
        .expect("out-of-window duplicates remain outside selected report output")
        .expect("mass status available");

    assert!(mass_status.fill_reports().is_empty());
}

#[rstest]
#[tokio::test]
async fn test_generate_fill_reports_keeps_distinct_maker_legs_with_long_provider_trade_id() {
    let first_order_id = "0x1111111111111111111111111111111111111111111111111111111111111111";
    let second_order_id = "0x2222222222222222222222222222222222222222222222222222222222222222";
    let state = TestServerState::default();
    let mut trades = recovery_trades_response(first_order_id, "10.0000", "0.5000");
    set_recovery_trade_role(&mut trades, first_order_id, true);
    trades["data"][0]["id"] = json!("provider-trade-id-longer-than-thirty-six-characters");
    let mut second_leg = trades["data"][0]["maker_orders"][0].clone();
    second_leg["order_id"] = json!(second_order_id);
    trades["data"][0]["maker_orders"]
        .as_array_mut()
        .expect("maker orders array")
        .push(second_leg);
    *state.trades_response_override.lock().await = Some(trades);
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let reports = client
        .generate_fill_reports(GenerateFillReports {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(instrument_id),
            venue_order_id: None,
            start: None,
            end: None,
            params: None,
            log_receipt_level: LogLevel::Info,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .expect("one provider trade may contain multiple distinct owned maker legs");

    assert_eq!(reports.len(), 2);
    assert_ne!(reports[0].trade_id, reports[1].trade_id);
}

#[rstest]
#[tokio::test]
async fn test_generate_fill_reports_normalizes_nex_taker_trade_id() {
    let order_id = "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12";
    let state = TestServerState::default();
    let mut trades = recovery_trades_response(order_id, "10.0000", "0.5000");
    trades["data"][0]["id"] =
        json!("0x18f111d20c52b5175062b50475d9668371bbc5f6572e656d2be3ccb8d09ecd10");
    *state.trades_response_override.lock().await = Some(trades);
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let venue_order_id = VenueOrderId::from(order_id);

    let reports = client
        .generate_fill_reports(GenerateFillReports {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(instrument_id),
            venue_order_id: Some(venue_order_id),
            start: None,
            end: None,
            params: None,
            log_receipt_level: LogLevel::Info,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .unwrap();

    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].venue_order_id, venue_order_id);
    assert_eq!(
        reports[0].trade_id,
        TradeId::from("0x18f111d20c52b5175062b5047-abcdef12")
    );
}

#[rstest]
#[case::taker_trade_id(false, "ttttttttttttttttttttttttttttttttttttt", None, "trade ID")]
#[case::taker_non_hex_nex_id(
    false,
    "0x18f111d20c52b5175062b50475d9668371bbc5f6572e656d2be3ccb8d09ecd1g",
    None,
    "trade ID"
)]
#[case::maker_order_id(true, "maker-trade", Some("invalid-🦀-order"), "venue order ID")]
#[case::maker_order_id_nul(true, "maker-trade", Some("maker\0id"), "trade ID")]
#[case::maker_trade_id(true, "invalid-🦀-trade", None, "trade ID source")]
#[tokio::test]
async fn test_generate_fill_reports_rejects_invalid_selected_identifiers(
    #[case] maker: bool,
    #[case] trade_id: &str,
    #[case] maker_order_id: Option<&str>,
    #[case] expected_error: &str,
) {
    let target_order_id = "0x1111111111111111111111111111111111111111111111111111111111111111";
    let state = TestServerState::default();
    let mut trade = load_json("http_trade_report.json");
    trade["id"] = json!(trade_id);
    trade["market"] = json!(TEST_CONDITION_ID);
    trade["trader_side"] = json!(if maker { "MAKER" } else { "TAKER" });
    if maker {
        let mut target_leg = trade["maker_orders"][0].clone();
        target_leg["owner"] = json!("00000000-0000-0000-0000-000000000001");
        target_leg["order_id"] = json!(maker_order_id.unwrap_or(target_order_id));
        trade["maker_orders"] = json!([target_leg]);
    } else {
        trade["taker_order_id"] = json!(target_order_id);
    }

    let data = if !maker && trade_id.len() == 37 {
        let mut valid_prefix = trade.clone();
        valid_prefix["id"] = json!("valid-prefix-trade");
        vec![valid_prefix, trade]
    } else {
        vec![trade]
    };

    *state.trades_response_override.lock().await = Some(json!({
        "data": data,
        "next_cursor": "LTE=",
    }));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let error = client
        .generate_fill_reports(GenerateFillReports {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(instrument_id),
            venue_order_id: if maker_order_id.is_some() {
                None
            } else {
                Some(VenueOrderId::from(target_order_id))
            },
            start: None,
            end: None,
            params: None,
            log_receipt_level: LogLevel::Info,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .expect_err("invalid selected identifier must return an error instead of panicking");

    assert!(
        error.to_string().contains(expected_error),
        "unexpected error: {error:#}"
    );
}

#[rstest]
#[case::taker_order_id(true, "venue order ID")]
#[case::taker_trade_id(false, "trade ID")]
#[tokio::test]
async fn test_generate_fill_reports_rejects_invalid_unscoped_taker_identifiers(
    #[case] invalid_order_id: bool,
    #[case] expected_error: &str,
) {
    let state = TestServerState::default();
    let mut trade = load_json("http_trade_report.json");
    trade["market"] = json!(TEST_CONDITION_ID);
    trade["trader_side"] = json!("TAKER");
    if invalid_order_id {
        trade["taker_order_id"] = json!("invalid-🦀-order");
    } else {
        trade["id"] = json!("ttttttttttttttttttttttttttttttttttttt");
    }

    *state.trades_response_override.lock().await = Some(json!({
        "data": [trade],
        "next_cursor": "LTE=",
    }));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let error = client
        .generate_fill_reports(GenerateFillReports {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(instrument_id),
            venue_order_id: None,
            start: None,
            end: None,
            params: None,
            log_receipt_level: LogLevel::Info,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .expect_err("invalid selected unscoped taker evidence must fail admission");

    assert!(
        error.to_string().contains(expected_error),
        "unexpected error: {error:#}"
    );
}

#[rstest]
#[case::pending("MINED")]
#[case::confirmed("CONFIRMED")]
#[case::failed("FAILED")]
#[tokio::test]
async fn test_generate_fill_reports_rejects_nul_maker_composite_source(#[case] status: &str) {
    let target_order_id = "0x1111111111111111111111111111111111111111111111111111111111111111";
    let state = TestServerState::default();
    let mut trade = load_json("http_trade_report.json");
    trade["id"] = json!("maker\0trade");
    trade["market"] = json!(TEST_CONDITION_ID);
    trade["status"] = json!(status);
    trade["trader_side"] = json!("MAKER");
    let mut target_leg = trade["maker_orders"][0].clone();
    target_leg["owner"] = json!("00000000-0000-0000-0000-000000000001");
    target_leg["order_id"] = json!(target_order_id);
    trade["maker_orders"] = json!([target_leg]);
    *state.trades_response_override.lock().await = Some(json!({
        "data": [trade],
        "next_cursor": "LTE=",
    }));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let error = client
        .generate_fill_reports(GenerateFillReports {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(instrument_id),
            venue_order_id: Some(VenueOrderId::from(target_order_id)),
            start: None,
            end: None,
            params: None,
            log_receipt_level: LogLevel::Info,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .expect_err("a NUL-bearing maker composite source must fail admission");

    assert!(
        error.to_string().contains("trade ID"),
        "unexpected error: {error:#}"
    );
}

#[rstest]
#[tokio::test]
async fn test_generate_fill_reports_rejects_unscoped_nul_maker_suffix_atomically() {
    let target_order_id = "0x1111111111111111111111111111111111111111111111111111111111111111";
    let state = TestServerState::default();
    let mut invalid = load_json("http_trade_report.json");
    invalid["id"] = json!("maker\0trade");
    invalid["market"] = json!(TEST_CONDITION_ID);
    invalid["trader_side"] = json!("MAKER");
    let mut target_leg = invalid["maker_orders"][0].clone();
    target_leg["owner"] = json!("00000000-0000-0000-0000-000000000001");
    target_leg["order_id"] = json!(target_order_id);
    invalid["maker_orders"] = json!([target_leg]);
    let mut valid_prefix = invalid.clone();
    valid_prefix["id"] = json!("valid-prefix-trade");
    *state.trades_response_override.lock().await = Some(json!({
        "data": [valid_prefix, invalid],
        "next_cursor": "LTE=",
    }));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let error = client
        .generate_fill_reports(GenerateFillReports {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(instrument_id),
            venue_order_id: None,
            start: None,
            end: None,
            params: None,
            log_receipt_level: LogLevel::Info,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .expect_err("an invalid suffix must fail the complete unscoped batch");

    assert!(
        error.to_string().contains("trade ID"),
        "unexpected error: {error:#}"
    );
}

#[rstest]
#[case::taker(false)]
#[case::maker(true)]
#[tokio::test]
async fn test_generate_fill_reports_ignores_invalid_identifiers_on_unrelated_target_evidence(
    #[case] maker: bool,
) {
    let target_order_id = "0x1111111111111111111111111111111111111111111111111111111111111111";
    let unrelated_order_id = "invalid-🦀-unrelated-order";
    let state = TestServerState::default();
    let mut target = load_json("http_trade_report.json");
    target["market"] = json!(TEST_CONDITION_ID);
    target["trader_side"] = json!(if maker { "MAKER" } else { "TAKER" });
    let trades = if maker {
        let mut target_leg = target["maker_orders"][0].clone();
        target_leg["owner"] = json!("00000000-0000-0000-0000-000000000001");
        target_leg["order_id"] = json!(target_order_id);
        let mut unrelated_leg = target_leg.clone();
        unrelated_leg["order_id"] = json!(unrelated_order_id);
        target["maker_orders"] = json!([target_leg, unrelated_leg]);
        vec![target]
    } else {
        target["taker_order_id"] = json!(target_order_id);
        let mut unrelated = target.clone();
        unrelated["id"] = json!("invalid-🦀-unrelated-trade");
        unrelated["taker_order_id"] = json!(unrelated_order_id);
        vec![target, unrelated]
    };

    *state.trades_response_override.lock().await = Some(json!({
        "data": trades,
        "next_cursor": "LTE=",
    }));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let reports = client
        .generate_fill_reports(GenerateFillReports {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(instrument_id),
            venue_order_id: Some(VenueOrderId::from(target_order_id)),
            start: None,
            end: None,
            params: None,
            log_receipt_level: LogLevel::Info,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .expect("unrelated malformed identifiers are outside target authority");

    assert_eq!(reports.len(), 1);
    assert_eq!(
        reports[0].venue_order_id,
        VenueOrderId::from(target_order_id)
    );
}

#[rstest]
#[tokio::test]
async fn test_generate_fill_reports_validates_venue_only_failed_target_authority() {
    let target_order_id = "0x1111111111111111111111111111111111111111111111111111111111111111";
    let state = TestServerState::default();
    let mut trade = load_json("http_trade_report.json");
    trade["market"] = json!(TEST_CONDITION_ID);
    trade["status"] = json!("FAILED");
    trade["taker_order_id"] = json!(target_order_id);
    trade["maker_address"] = json!("0x1111111111111111111111111111111111111111");
    trade["owner"] = json!("foreign-api-key");
    *state.trades_response_override.lock().await = Some(json!({
        "data": [trade],
        "next_cursor": "LTE=",
    }));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let error = client
        .generate_fill_reports(GenerateFillReports {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: None,
            venue_order_id: Some(VenueOrderId::from(target_order_id)),
            start: None,
            end: None,
            params: None,
            log_receipt_level: LogLevel::Info,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .expect_err("venue-only failed target evidence must validate account authority");

    assert!(error.to_string().contains("not owned by the account"));
}

#[rstest]
#[case::contradictory(Some("BUY"))]
#[case::missing(None)]
#[tokio::test]
async fn test_generate_fill_reports_rejects_invalid_rest_maker_side(
    #[case] provider_side: Option<&str>,
) {
    let target_order_id = "0x1111111111111111111111111111111111111111111111111111111111111111";
    let state = TestServerState::default();
    let mut trade = load_json("http_trade_report.json");
    trade["market"] = json!(TEST_CONDITION_ID);
    trade["trader_side"] = json!("MAKER");
    let mut target_leg = trade["maker_orders"][0].clone();
    target_leg["owner"] = json!("00000000-0000-0000-0000-000000000001");
    target_leg["order_id"] = json!(target_order_id);
    if let Some(provider_side) = provider_side {
        target_leg["side"] = json!(provider_side);
    } else {
        target_leg
            .as_object_mut()
            .expect("maker leg fixture should be an object")
            .remove("side");
    }

    trade["maker_orders"] = json!([target_leg]);
    *state.trades_response_override.lock().await = Some(json!({
        "data": [trade],
        "next_cursor": "LTE=",
    }));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let error = client
        .generate_fill_reports(GenerateFillReports {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(instrument_id),
            venue_order_id: Some(VenueOrderId::from(target_order_id)),
            start: None,
            end: None,
            params: None,
            log_receipt_level: LogLevel::Info,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .expect_err("invalid REST maker side must fail the complete operation");

    assert!(error.to_string().contains("side"));
}

#[rstest]
#[case::taker(false, "size")]
#[case::maker(true, "matched amount")]
#[tokio::test]
async fn test_generate_fill_reports_rejects_negative_selected_quantity(
    #[case] maker: bool,
    #[case] expected_error: &str,
) {
    let target_order_id = "0x1111111111111111111111111111111111111111111111111111111111111111";
    let state = TestServerState::default();
    let mut trades = recovery_trades_response(target_order_id, "10.0000", "0.5000");
    set_recovery_trade_role(&mut trades, target_order_id, maker);
    let mut invalid = trades["data"][0].clone();
    invalid["id"] = json!("trade-invalid-quantity");
    if maker {
        invalid["maker_orders"][0]["matched_amount"] = json!("-1.0000");
    } else {
        invalid["size"] = json!("-1.0000");
    }

    trades["data"]
        .as_array_mut()
        .expect("trade page data array")
        .push(invalid);
    *state.trades_response_override.lock().await = Some(trades);
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let error = client
        .generate_fill_reports(GenerateFillReports {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(instrument_id),
            venue_order_id: Some(VenueOrderId::from(target_order_id)),
            start: None,
            end: None,
            params: None,
            log_receipt_level: LogLevel::Info,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .expect_err("negative selected quantity must fail the complete fill operation");

    assert!(
        error.to_string().contains(expected_error),
        "unexpected error: {error}"
    );
}

#[rstest]
#[case::taker_malformed(false, "not-a-timestamp")]
#[case::taker_overflow(false, "999999999999")]
#[case::maker_malformed(true, "not-a-timestamp")]
#[case::maker_overflow(true, "999999999999")]
#[tokio::test]
async fn test_generate_fill_reports_rejects_invalid_selected_match_time(
    #[case] maker: bool,
    #[case] match_time: &str,
) {
    let target_order_id = "0x1111111111111111111111111111111111111111111111111111111111111111";
    let state = TestServerState::default();
    let mut trades = recovery_trades_response(target_order_id, "10.0000", "0.5000");
    set_recovery_trade_role(&mut trades, target_order_id, maker);
    let mut invalid = trades["data"][0].clone();
    invalid["id"] = json!("trade-invalid-match-time");
    invalid["match_time"] = json!(match_time);
    trades["data"]
        .as_array_mut()
        .expect("trade page data array")
        .push(invalid);
    *state.trades_response_override.lock().await = Some(trades);
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let error = client
        .generate_fill_reports(GenerateFillReports {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(instrument_id),
            venue_order_id: Some(VenueOrderId::from(target_order_id)),
            start: None,
            end: None,
            params: None,
            log_receipt_level: LogLevel::Info,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .expect_err("invalid selected match_time must fail the complete fill operation");

    assert!(
        error.to_string().contains("match_time"),
        "unexpected error: {error}"
    );
}

#[rstest]
#[case::taker_zero(false, "0.0000")]
#[case::taker_one(false, "1.0000")]
#[case::taker_negative(false, "-0.1000")]
#[case::taker_model_overprecision(false, "0.12345678901234567")]
#[case::maker_zero(true, "0.0000")]
#[case::maker_one(true, "1.0000")]
#[case::maker_negative(true, "-0.1000")]
#[case::maker_model_overprecision(true, "0.12345678901234567")]
#[tokio::test]
async fn test_generate_fill_reports_rejects_invalid_selected_price(
    #[case] maker: bool,
    #[case] price: &str,
) {
    let target_order_id = "0x1111111111111111111111111111111111111111111111111111111111111111";
    let state = TestServerState::default();
    let mut trades = recovery_trades_response(target_order_id, "10.0000", "0.5000");
    set_recovery_trade_role(&mut trades, target_order_id, maker);
    let mut invalid = trades["data"][0].clone();
    invalid["id"] = json!("trade-invalid-price");
    if maker {
        invalid["maker_orders"][0]["price"] = json!(price);
    } else {
        invalid["price"] = json!(price);
    }

    trades["data"]
        .as_array_mut()
        .expect("trade page data array")
        .push(invalid);
    *state.trades_response_override.lock().await = Some(trades);
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let error = client
        .generate_fill_reports(GenerateFillReports {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(instrument_id),
            venue_order_id: Some(VenueOrderId::from(target_order_id)),
            start: None,
            end: None,
            params: None,
            log_receipt_level: LogLevel::Info,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .expect_err("invalid selected price must fail the complete fill operation");

    assert!(
        error.to_string().contains("price"),
        "unexpected error: {error}"
    );
}

#[rstest]
#[case::taker_collection(false, false, "0.123", "0.123", 3)]
#[case::maker_collection(true, false, "0.123", "0.123", 3)]
#[case::taker_target(false, true, "0.123", "0.123", 3)]
#[case::maker_target(true, true, "0.123", "0.123", 3)]
#[case::padded_wire_value(false, false, "0.5000000000", "0.5", 1)]
#[tokio::test]
async fn test_generate_fill_reports_preserves_exact_historical_price(
    #[case] maker: bool,
    #[case] targeted: bool,
    #[case] wire_price: &str,
    #[case] expected_price: &str,
    #[case] expected_precision: u8,
    #[values(ReportMode::Inline, ReportMode::Worker)] mode: ReportMode,
) {
    let target_order_id = "0x1111111111111111111111111111111111111111111111111111111111111111";
    let state = TestServerState::default();
    let mut trades = recovery_trades_response(target_order_id, "10.0000", "0.5000");
    set_recovery_trade_role(&mut trades, target_order_id, maker);
    if maker {
        trades["data"][0]["maker_orders"][0]["price"] = json!(wire_price);
    } else {
        trades["data"][0]["price"] = json!(wire_price);
    }

    *state.trades_response_override.lock().await = Some(trades);
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_tick(&cache, instrument_id, "0.01", 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let reports = mode
        .fill_reports(
            &client,
            GenerateFillReports {
                command_id: UUID4::new(),
                ts_init: UnixNanos::default(),
                instrument_id: Some(instrument_id),
                venue_order_id: targeted.then(|| VenueOrderId::from(target_order_id)),
                start: None,
                end: None,
                params: None,
                log_receipt_level: LogLevel::Info,
                correlation_id: None,
                causation_id: None,
            },
        )
        .await
        .expect("confirmed historical price must not be constrained by the current tick");

    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].last_px, Price::from(expected_price));
    assert_eq!(reports[0].last_px.precision, expected_precision);
}

#[rstest]
#[case::taker(false)]
#[case::maker(true)]
#[tokio::test]
async fn test_generate_mass_status_preserves_exact_historical_price(#[case] maker: bool) {
    let target_order_id = "0x1111111111111111111111111111111111111111111111111111111111111111";
    let state = TestServerState::default();
    *state.orders_response_override.lock().await = Some(json!({
        "data": [],
        "next_cursor": "LTE=",
    }));
    let mut trades = recovery_trades_response(target_order_id, "10.0000", "0.5000");
    set_recovery_trade_role(&mut trades, target_order_id, maker);
    if maker {
        trades["data"][0]["maker_orders"][0]["price"] = json!("0.123");
    } else {
        trades["data"][0]["price"] = json!("0.123");
    }

    *state.trades_response_override.lock().await = Some(trades);
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_tick(&cache, instrument_id, "0.01", 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let mass_status = client
        .generate_mass_status(None)
        .await
        .expect("unbounded mass status must admit an exact historical price")
        .expect("mass status available");
    let fills = mass_status.fill_reports();
    let report = fills
        .values()
        .flat_map(|reports| reports.iter())
        .next()
        .expect("historical fill report");

    assert_eq!(report.last_px, Price::from("0.123"));
    assert_eq!(report.last_px.precision, 3);
}

#[rstest]
#[tokio::test]
async fn test_generate_fill_reports_rejects_known_target_order_side_contradiction(
    #[values(ReportMode::Inline, ReportMode::Worker)] mode: ReportMode,
) {
    let target_order_id = "0x1111111111111111111111111111111111111111111111111111111111111111";
    let state = TestServerState::default();
    let mut trade = load_json("http_trade_report.json");
    trade["market"] = json!(TEST_CONDITION_ID);
    trade["taker_order_id"] = json!(target_order_id);
    trade["side"] = json!("SELL");
    for maker in trade["maker_orders"].as_array_mut().unwrap() {
        maker["side"] = json!("BUY");
    }

    *state.trades_response_override.lock().await = Some(json!({
        "data": [trade],
        "next_cursor": "LTE=",
    }));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);
    let mut cached_order = make_limit_order(
        "O-TARGET-SIDE",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(cached_order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut cached_order, target_order_id);

    let error = mode
        .fill_reports(
            &client,
            GenerateFillReports {
                command_id: UUID4::new(),
                ts_init: UnixNanos::default(),
                instrument_id: Some(instrument_id),
                venue_order_id: Some(VenueOrderId::from(target_order_id)),
                start: None,
                end: None,
                params: None,
                log_receipt_level: LogLevel::Info,
                correlation_id: None,
                causation_id: None,
            },
        )
        .await
        .expect_err("known target side contradiction must fail direct fill reporting");

    assert!(error.to_string().contains("known order side"));
}

#[rstest]
#[tokio::test]
async fn test_generate_fill_reports_rejects_known_target_instrument_without_command_filter() {
    let target_order_id = "0x1111111111111111111111111111111111111111111111111111111111111111";
    let other_token = "99999999999999999999999999999999999999999999999999999999999999999";
    let other_condition = "0x9999999999999999999999999999999999999999999999999999999999999999";
    let state = TestServerState::default();
    let mut trade = load_json("http_trade_report.json");
    trade["market"] = json!(other_condition);
    trade["asset_id"] = json!(other_token);
    trade["taker_order_id"] = json!(target_order_id);
    for maker in trade["maker_orders"].as_array_mut().unwrap() {
        maker["asset_id"] = json!(other_token);
    }

    *state.trades_response_override.lock().await = Some(json!({
        "data": [trade],
        "next_cursor": "LTE=",
    }));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let known_instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, known_instrument_id, 4);
    let known = cache
        .borrow()
        .instrument(&known_instrument_id)
        .unwrap()
        .clone();
    client.on_instrument(known);

    let provider_instrument_id = InstrumentId::from("OTHER-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_binding(
        &cache,
        provider_instrument_id,
        (other_token, other_condition, "Yes"),
        "0.0001",
        4,
    );
    let provider = cache
        .borrow()
        .instrument(&provider_instrument_id)
        .unwrap()
        .clone();
    client.on_instrument(provider);

    let mut cached_order = make_limit_order(
        "O-TARGET-INSTRUMENT",
        known_instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(cached_order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut cached_order, target_order_id);

    let error = client
        .generate_fill_reports(GenerateFillReports {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: None,
            venue_order_id: Some(VenueOrderId::from(target_order_id)),
            start: None,
            end: None,
            params: None,
            log_receipt_level: LogLevel::Info,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .expect_err("known target instrument must constrain venue-only fill reports");

    assert!(error.to_string().contains("requested instrument"));
    assert_market_trades_query(&state).await;
}

#[rstest]
#[tokio::test]
async fn test_generate_fill_reports_rejects_registry_cache_client_conflict() {
    let state = TestServerState::default();
    let submit_response = load_json("http_order_response_ok.json");
    let venue_order_id = submit_response["orderID"]
        .as_str()
        .expect("submit fixture should contain orderID")
        .to_string();
    *state.order_response.lock().await = Some(submit_response);
    let mut trade = load_json("http_trade_report.json");
    trade["market"] = json!(TEST_CONDITION_ID);
    trade["taker_order_id"] = json!(venue_order_id);
    *state.trades_response_override.lock().await = Some(json!({
        "data": [trade],
        "next_cursor": "LTE=",
    }));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let registered_order = make_limit_order(
        "O-REGISTERED-AUTHORITY",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(registered_order.clone(), None, None, false)
        .unwrap();
    client
        .submit_order(make_submit_cmd(&registered_order, instrument_id))
        .unwrap();
    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.order_post_count.lock().await == 1 }
        },
        Duration::from_secs(5),
    )
    .await;

    let mut conflicting_order = make_limit_order(
        "O-CACHED-AUTHORITY",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(conflicting_order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut conflicting_order, &venue_order_id);

    let error = client
        .generate_fill_reports(GenerateFillReports {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(instrument_id),
            venue_order_id: Some(VenueOrderId::from(venue_order_id.as_str())),
            start: None,
            end: None,
            params: None,
            log_receipt_level: LogLevel::Info,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .expect_err("registry and cache client associations must agree");

    assert!(
        error
            .to_string()
            .contains("contradictory client associations")
    );
}

#[rstest]
#[case::taker("TAKER")]
#[case::maker("MAKER")]
#[tokio::test]
async fn test_generate_fill_reports_rejects_target_order_on_wrong_loaded_instrument(
    #[case] trader_side: &str,
) {
    let target_order_id = "0x1111111111111111111111111111111111111111111111111111111111111111";
    let other_token = "99999999999999999999999999999999999999999999999999999999999999999";
    let other_condition = "0x9999999999999999999999999999999999999999999999999999999999999999";
    let state = TestServerState::default();
    let mut target = load_json("http_trade_report.json");
    target["market"] = json!(other_condition);
    target["asset_id"] = json!(other_token);
    target["trader_side"] = json!(trader_side);
    if trader_side == "MAKER" {
        let mut leg = target["maker_orders"][0].clone();
        leg["owner"] = json!("00000000-0000-0000-0000-000000000001");
        leg["order_id"] = json!(target_order_id);
        leg["asset_id"] = json!(other_token);
        leg["outcome"] = json!("Yes");
        target["maker_orders"] = json!([leg]);
    } else {
        target["taker_order_id"] = json!(target_order_id);
        for maker in target["maker_orders"].as_array_mut().unwrap() {
            maker["asset_id"] = json!(other_token);
        }
    }

    *state.trades_response_override.lock().await = Some(json!({
        "data": [target],
        "next_cursor": "LTE=",
    }));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let requested_instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, requested_instrument_id, 4);
    let requested = cache
        .borrow()
        .instrument(&requested_instrument_id)
        .unwrap()
        .clone();
    client.on_instrument(requested);

    let other_instrument_id = InstrumentId::from("OTHER-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_binding(
        &cache,
        other_instrument_id,
        (other_token, other_condition, "Yes"),
        "0.0001",
        4,
    );
    let other = cache
        .borrow()
        .instrument(&other_instrument_id)
        .unwrap()
        .clone();
    client.on_instrument(other);

    let error = client
        .generate_fill_reports(GenerateFillReports {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(requested_instrument_id),
            venue_order_id: Some(VenueOrderId::from(target_order_id)),
            start: None,
            end: None,
            params: None,
            log_receipt_level: LogLevel::Info,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .expect_err("target evidence cannot resolve to another loaded instrument");

    assert!(error.to_string().contains("requested instrument"));
}

#[rstest]
#[tokio::test]
async fn test_generate_fill_reports_drops_out_of_scope_unmapped_history() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let mut config = create_test_exec_config(addr);
    config.instrument_config = Some(PolymarketInstrumentProviderConfig {
        load_ids: Some(vec![InstrumentId::from(OTHER_INSTRUMENT_ID)]),
        ..Default::default()
    });

    let (client, _rx, _cache) = create_test_execution_client_from_config(config);

    let reports = client
        .generate_fill_reports(GenerateFillReports {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: None,
            venue_order_id: None,
            start: None,
            end: None,
            params: None,
            log_receipt_level: LogLevel::Info,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .expect("out-of-scope historical misses must not fail");

    assert!(reports.is_empty());
}

#[rstest]
#[tokio::test]
async fn test_generate_fill_reports_empty_without_instruments(
    #[values(ReportMode::Inline, ReportMode::Worker)] mode: ReportMode,
) {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (client, _rx, _cache) = create_test_execution_client(addr);

    let cmd = GenerateFillReports {
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        instrument_id: None,
        venue_order_id: None,
        start: None,
        end: None,
        params: None,
        log_receipt_level: LogLevel::Info,
        correlation_id: None,
        causation_id: None,
    };

    let reports = mode.fill_reports(&client, cmd).await.unwrap();

    assert!(reports.is_empty());
}

#[rstest]
#[tokio::test]
async fn test_commission_failure_errors_direct_mass_and_targeted_rest_requests() {
    let venue_order_id =
        VenueOrderId::from("0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12");
    let state = TestServerState::default();
    *state.single_order_response.lock().await = Some(Value::Null);
    *state.orders_response_override.lock().await = Some(json!({
        "data": [],
        "next_cursor": "LTE=",
    }));
    *state.trades_response_override.lock().await = Some(recovery_trades_response(
        venue_order_id.as_str(),
        "10.0000",
        "0.5000",
    ));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    let out_of_range_fee =
        Decimal::from_i128_with_scale(100_000_000_000_000_000_000_000_000_i128, 0);
    add_instrument_to_cache_with_tick_and_taker_fee(
        &cache,
        instrument_id,
        "0.0001",
        4,
        out_of_range_fee,
    );
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let client_order_id = ClientOrderId::from("O-COMMISSION-FAILURE");
    let mut order = make_limit_order(
        client_order_id.as_str(),
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, venue_order_id.as_str());

    let fill_error = client
        .generate_fill_reports(GenerateFillReports {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(instrument_id),
            venue_order_id: Some(venue_order_id),
            start: None,
            end: None,
            params: None,
            log_receipt_level: LogLevel::Info,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .expect_err("direct fill request must fail as a unit");

    let mass_error = client
        .generate_mass_status(None)
        .await
        .expect_err("mass status must not omit the failed fill");

    let targeted_error = client
        .generate_order_status_report(&GenerateOrderStatusReport {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(instrument_id),
            client_order_id: Some(client_order_id),
            venue_order_id: Some(venue_order_id),
            params: None,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .expect_err("targeted recovery must not omit the failed fill");

    for error in [fill_error, mass_error, targeted_error] {
        assert!(format!("{error:#}").contains("failed to represent commission"));
    }
}

#[rstest]
#[case::external(false, false)]
#[case::cached(true, false)]
#[case::cached_partial(true, true)]
fn test_status_waits_for_authoritative_fill_after_commission_failure(
    #[case] cached: bool,
    #[case] prior_fill: bool,
) {
    let (mut client, _rx, cache) = create_test_execution_client("127.0.0.1:1".parse().unwrap());
    let account_id = AccountId::from("POLYMARKET-001");
    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    let venue_order_id = VenueOrderId::from("V-INFERRED-COMMISSION");

    let client_order_id = ClientOrderId::from(if cached {
        "O-INFERRED-COMMISSION"
    } else {
        venue_order_id.as_str()
    });

    add_test_account_to_cache(&cache, account_id);
    add_instrument_to_cache_with_tick_and_taker_fee(&cache, instrument_id, "0.0001", 4, None);
    let invalid_rate = Decimal::MAX / dec!(1000);
    replace_fee_schedule(&cache, instrument_id, &invalid_rate.to_string(), "2");
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument.clone());
    let error = client
        .calculate_commission(
            &instrument,
            Quantity::from("10.0000"),
            Price::from("0.4300"),
            LiquiditySide::Taker,
        )
        .expect_err("venue commission must be unrepresentable");
    assert!(format!("{error:#}").contains("failed to represent commission"));

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let mut engine = ExecutionEngine::new(clock.clone(), cache.clone(), None);
    engine.register_client(Box::new(client)).unwrap();

    if cached {
        let mut order = OrderTestBuilder::new(OrderType::Market)
            .trader_id(TraderId::from("TESTER-001"))
            .strategy_id(StrategyId::from("S-001"))
            .instrument_id(instrument_id)
            .client_order_id(client_order_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10.0000"))
            .time_in_force(TimeInForce::Ioc)
            .build();
        cache
            .borrow_mut()
            .add_order(order.clone(), None, Some(*POLYMARKET_CLIENT_ID), false)
            .unwrap();
        submit_and_accept_order(&cache, &mut order, venue_order_id.as_str());

        if prior_fill {
            let fill = OrderFilledSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(order.strategy_id())
                .instrument_id(instrument_id)
                .client_order_id(client_order_id)
                .venue_order_id(venue_order_id)
                .account_id(account_id)
                .trade_id(TradeId::from("T-PRIOR-COMMISSION"))
                .order_side(OrderSide::Buy)
                .order_type(OrderType::Market)
                .last_qty(Quantity::from("4.0000"))
                .last_px(Price::from("0.2000"))
                .currency(Currency::pUSD())
                .commission(Money::from("0.000700 pUSD"))
                .liquidity_side(LiquiditySide::Taker)
                .ts_event(UnixNanos::from(1_000_000_000))
                .build();
            engine.process(&OrderEventAny::Filled(fill));
        }
    }

    let engine = RefCell::new(engine);
    let mut manager =
        ExecutionManager::new(clock, cache.clone(), ExecutionManagerConfig::default()).unwrap();
    let report = OrderStatusReport::new(
        account_id,
        instrument_id,
        cached.then_some(client_order_id),
        venue_order_id,
        Some(OrderSide::Buy),
        OrderType::Market,
        TimeInForce::Ioc,
        OrderStatus::Filled,
        Quantity::from("10.0000"),
        Quantity::from("10.0000"),
        UnixNanos::from(1_000_000_000),
        UnixNanos::from(2_000_000_000),
        UnixNanos::from(3_000_000_000),
        None,
    )
    .with_avg_px(if prior_fill { dec!(0.38) } else { dec!(0.43) });

    let mut mass = ExecutionMassStatus::new(
        *POLYMARKET_CLIENT_ID,
        account_id,
        *POLYMARKET_VENUE,
        UnixNanos::from(4_000_000_000),
        None,
    );

    mass.add_order_reports(vec![report]);

    let snapshot = || {
        cache.borrow().order(&client_order_id).map(|order| {
            (
                order.status(),
                order.quantity(),
                order.filled_qty(),
                order.avg_px(),
                order.commissions().clone(),
                order.events().into_iter().cloned().collect::<Vec<_>>(),
            )
        })
    };

    let before = snapshot();

    let deferred = manager.reconcile_execution_mass_status(&mass, &engine);
    assert!(deferred.unresolved_positions.is_empty());

    if cached {
        assert!(deferred.events.is_empty());
        assert!(deferred.external_orders.is_empty());
        assert_eq!(snapshot(), before);
    } else {
        assert!(matches!(
            deferred.events.as_slice(),
            [OrderEventAny::Accepted(_)]
        ));
        assert_eq!(deferred.external_orders.len(), 1);
    }

    // Even a valid fee schedule cannot turn a status-only report into a trade
    replace_fee_schedule(&cache, instrument_id, "0.07", "2");
    let pending = snapshot();
    assert!(
        manager
            .reconcile_execution_mass_status(&mass, &engine)
            .events
            .is_empty()
    );
    assert_eq!(snapshot(), pending);

    let last_qty = Quantity::from(if prior_fill { "6.0000" } else { "10.0000" });
    let last_px = Price::from(if prior_fill { "0.5000" } else { "0.4300" });
    let commission = engine
        .borrow()
        .get_client(&POLYMARKET_CLIENT_ID)
        .unwrap()
        .calculate_commission(
            cache.borrow().instrument(&instrument_id).unwrap(),
            last_qty,
            last_px,
            LiquiditySide::Taker,
        )
        .unwrap()
        .unwrap();
    let trade_id = TradeId::from("T-RECOVERED-COMMISSION");
    mass.add_fill_reports(vec![FillReport::new(
        account_id,
        instrument_id,
        venue_order_id,
        trade_id,
        OrderSide::Buy,
        last_qty,
        last_px,
        commission,
        LiquiditySide::Taker,
        cached.then_some(client_order_id),
        None,
        UnixNanos::from(2_000_000_000),
        UnixNanos::from(3_000_000_000),
        None,
    )]);

    let recovered = manager.reconcile_execution_mass_status(&mass, &engine);
    let [OrderEventAny::Filled(fill)] = recovered.events.as_slice() else {
        panic!("expected one recovered fill, was {:?}", recovered.events);
    };
    assert_eq!(fill.trade_id, trade_id);
    assert_eq!(
        fill.trader_id,
        TraderId::from(if cached { "TESTER-001" } else { "TRADER-001" })
    );
    assert_eq!(
        fill.strategy_id,
        StrategyId::from(if cached { "S-001" } else { "EXTERNAL" })
    );
    assert_eq!(fill.account_id, account_id);
    assert_eq!(fill.instrument_id, instrument_id);
    assert_eq!(fill.client_order_id, client_order_id);
    assert_eq!(fill.venue_order_id, venue_order_id);
    assert_eq!(fill.order_side, OrderSide::Buy);
    assert_eq!(fill.order_type, OrderType::Market);
    assert_eq!(fill.liquidity_side, LiquiditySide::Taker);
    assert_eq!(fill.last_qty, last_qty);
    assert_eq!(fill.last_px, last_px);
    assert_eq!(fill.currency, Currency::pUSD());
    assert_eq!(fill.ts_event, UnixNanos::from(2_000_000_000));
    assert_eq!(fill.ts_init, UnixNanos::default());
    assert!(fill.reconciliation);
    assert_eq!(
        fill.commission,
        Some(Money::from(if prior_fill {
            "0.026250 pUSD"
        } else {
            "0.042050 pUSD"
        }))
    );
    let recovered_order = cache.borrow().order(&client_order_id).unwrap().clone();
    assert_eq!(recovered_order.status(), OrderStatus::Filled);
    assert_eq!(recovered_order.filled_qty(), Quantity::from("10.0000"));
    assert_eq!(
        recovered_order.avg_px(),
        Some(if prior_fill { dec!(0.38) } else { dec!(0.43) })
    );
    assert_eq!(
        recovered_order
            .commissions()
            .values()
            .copied()
            .collect::<Vec<_>>(),
        vec![Money::from(if prior_fill {
            "0.026950 pUSD"
        } else {
            "0.042050 pUSD"
        })]
    );

    let recovered_snapshot = snapshot();
    let replay = manager.reconcile_execution_mass_status(&mass, &engine);
    assert!(replay.events.is_empty());
    assert_eq!(snapshot(), recovered_snapshot);
}

#[rstest]
#[tokio::test]
async fn test_generate_position_status_reports_always_empty() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (client, _rx, _cache) = create_test_execution_client(addr);

    let cmd = GeneratePositionStatusReports {
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        instrument_id: None,
        start: None,
        end: None,
        params: None,
        log_receipt_level: LogLevel::Info,
        correlation_id: None,
        causation_id: None,
    };

    let reports = client.generate_position_status_reports(&cmd).await.unwrap();

    // Polymarket has no position endpoint
    assert!(reports.is_empty());
}

#[rstest]
#[tokio::test]
async fn test_generate_position_status_reports_explicit_target_ignores_load_ids_scope(
    #[values(ReportMode::Inline, ReportMode::Worker)] mode: ReportMode,
) {
    let state = TestServerState::default();
    *state.positions_response_override.lock().await = Some(json!([{
        "token_id": TEST_TOKEN_ID,
        "condition_id": TEST_CONDITION_ID,
        "current_size": "25.0000",
        "avg_price": "0.5000",
    }]));
    let addr = start_mock_server(state).await;
    let instrument_id =
        InstrumentId::from(format!("{TEST_CONDITION_ID}-{TEST_TOKEN_ID}.POLYMARKET").as_str());
    let mut config = create_test_exec_config(addr);
    config.instrument_config = Some(PolymarketInstrumentProviderConfig {
        load_ids: Some(vec![InstrumentId::from(OTHER_INSTRUMENT_ID)]),
        ..Default::default()
    });

    let (mut client, _rx, cache) = create_test_execution_client_from_config(config);
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let reports = mode
        .position_status_reports(
            &client,
            &GeneratePositionStatusReports {
                command_id: UUID4::new(),
                ts_init: UnixNanos::default(),
                instrument_id: Some(instrument_id),
                start: None,
                end: None,
                params: None,
                log_receipt_level: LogLevel::Info,
                correlation_id: None,
                causation_id: None,
            },
        )
        .await
        .expect("an explicit position target is independent of collection load_ids scope");

    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].instrument_id, instrument_id);
}

#[rstest]
#[tokio::test]
async fn test_generate_order_status_report_single_requires_venue_order_id(
    #[values(ReportMode::Inline, ReportMode::Worker)] mode: ReportMode,
) {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (client, _rx, _cache) = create_test_execution_client(addr);

    let cmd = GenerateOrderStatusReport {
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        instrument_id: None,
        client_order_id: None,
        venue_order_id: None,
        params: None,
        correlation_id: None,
        causation_id: None,
    };

    let error = mode
        .order_status_report(&client, &cmd)
        .await
        .expect_err("missing venue_order_id is not venue absence");

    assert!(error.to_string().contains("requires venue_order_id"));
}

#[rstest]
#[tokio::test]
async fn test_generate_order_status_report_single_requires_instrument_id(
    #[values(ReportMode::Inline, ReportMode::Worker)] mode: ReportMode,
) {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (client, _rx, _cache) = create_test_execution_client(addr);

    let cmd = GenerateOrderStatusReport {
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        instrument_id: None,
        client_order_id: None,
        venue_order_id: Some(VenueOrderId::from("0x123")),
        params: None,
        correlation_id: None,
        causation_id: None,
    };

    let error = mode
        .order_status_report(&client, &cmd)
        .await
        .expect_err("missing instrument_id is not venue absence");

    assert!(error.to_string().contains("requires instrument_id"));
}

#[rstest]
#[tokio::test]
async fn test_generate_order_status_report_single_returns_report(
    #[values(ReportMode::Inline, ReportMode::Worker)] mode: ReportMode,
) {
    let state = TestServerState::default();
    let mut response = load_json("http_open_order.json");
    response["size_matched"] = json!("0.0000");
    *state.single_order_response.lock().await = Some(response);
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let cmd = GenerateOrderStatusReport {
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        instrument_id: Some(instrument_id),
        client_order_id: None,
        venue_order_id: Some(VenueOrderId::from(
            "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12",
        )),
        params: None,
        correlation_id: None,
        causation_id: None,
    };

    let result = mode.order_status_report(&client, &cmd).await.unwrap();

    let report = result.unwrap();
    assert_eq!(report.instrument_id, instrument_id);
    assert_eq!(report.account_id, AccountId::from("POLYMARKET-001"));
    assert_eq!(report.order_side, Some(OrderSide::Buy));
    assert_eq!(report.order_type, OrderType::Limit,);
    assert_eq!(report.filled_qty, Quantity::zero(4));
    assert!(report.price.is_some());
}

#[rstest]
#[case::missing(None)]
#[case::zero(Some("0"))]
#[case::zero_padded(Some("00"))]
#[case::malformed(Some("not-a-timestamp"))]
#[case::overflow(Some("99999999999999999999"))]
#[tokio::test]
async fn test_rest_order_reports_reject_invalid_generic_gtd_expiration(
    #[case] expiration: Option<&str>,
) {
    let venue_order_id =
        VenueOrderId::from("0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12");
    let state = TestServerState::default();
    let mut response = load_json("http_open_order.json");
    response["size_matched"] = json!("0.0000");
    response["order_type"] = json!("GTD");
    response["expiration"] = expiration.map_or(Value::Null, |value| json!(value));
    *state.single_order_response.lock().await = Some(response.clone());
    *state.orders_response_override.lock().await = Some(json!({
        "data": [response],
        "next_cursor": "LTE=",
    }));
    *state.trades_response_override.lock().await = Some(json!({
        "data": [],
        "next_cursor": "LTE=",
    }));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let singular_error = client
        .generate_order_status_report(&GenerateOrderStatusReport {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(instrument_id),
            client_order_id: None,
            venue_order_id: Some(venue_order_id),
            params: None,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .expect_err("venue-only GTD evidence requires a valid positive expiration");

    let plural_error = client
        .generate_order_status_reports(&GenerateOrderStatusReports {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            open_only: false,
            instrument_id: Some(instrument_id),
            start: None,
            end: None,
            params: None,
            log_receipt_level: LogLevel::Info,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .expect_err("plural GTD evidence requires a valid positive expiration");

    let bounded_mass_error = client
        .generate_mass_status(Some(60))
        .await
        .expect_err("bounded mass status must reject invalid GTD expiration");
    let unbounded_mass_error = client
        .generate_mass_status(None)
        .await
        .expect_err("unbounded mass status must reject invalid GTD expiration");

    for error in [
        singular_error,
        plural_error,
        bounded_mass_error,
        unbounded_mass_error,
    ] {
        assert!(
            error.to_string().contains("expiration"),
            "unexpected error: {error:#}"
        );
    }
}

#[rstest]
#[tokio::test]
async fn test_venue_only_gtc_order_report_accepts_numeric_zero_expiration() {
    let venue_order_id =
        VenueOrderId::from("0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12");
    let state = TestServerState::default();
    let mut response = load_json("http_open_order.json");
    response["size_matched"] = json!("0.0000");
    response["order_type"] = json!("GTC");
    response["expiration"] = json!("00");
    *state.single_order_response.lock().await = Some(response);
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let report = client
        .generate_order_status_report(&GenerateOrderStatusReport {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(instrument_id),
            client_order_id: None,
            venue_order_id: Some(venue_order_id),
            params: None,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .expect("numeric-zero GTC expiration is valid metadata")
        .expect("provider returned an active order");

    assert_eq!(report.expire_time, None);
}

#[rstest]
#[tokio::test]
async fn test_venue_only_gtc_order_report_rejects_malformed_expiration() {
    let venue_order_id =
        VenueOrderId::from("0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12");
    let state = TestServerState::default();
    let mut response = load_json("http_open_order.json");
    response["size_matched"] = json!("0.0000");
    response["order_type"] = json!("GTC");
    response["expiration"] = json!("not-a-timestamp");
    *state.single_order_response.lock().await = Some(response);
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let error = client
        .generate_order_status_report(&GenerateOrderStatusReport {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(instrument_id),
            client_order_id: None,
            venue_order_id: Some(venue_order_id),
            params: None,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .expect_err("malformed non-GTD expiration must fail admission");

    assert!(
        error.to_string().contains("expiration"),
        "unexpected error: {error:#}"
    );
}

#[rstest]
#[tokio::test]
async fn test_venue_only_order_report_accepts_provider_overfill() {
    let venue_order_id =
        VenueOrderId::from("0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12");
    let state = TestServerState::default();
    let mut response = load_json("http_open_order.json");
    response["status"] = json!("MATCHED");
    response["original_size"] = json!("10.0000");
    response["size_matched"] = json!("12.0000");
    *state.single_order_response.lock().await = Some(response);
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let report = client
        .generate_order_status_report(&GenerateOrderStatusReport {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(instrument_id),
            client_order_id: None,
            venue_order_id: Some(venue_order_id),
            params: None,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .expect("provider overfill is legitimate evidence")
        .expect("provider returned an active order");

    assert_eq!(report.quantity, Quantity::from("10.0000"));
    assert_eq!(report.filled_qty, Quantity::from("10.0000"));
    assert_eq!(report.order_status, OrderStatus::Filled);
}

#[rstest]
#[tokio::test]
async fn test_venue_only_buy_order_report_raises_qty_to_confirmed_overfill() {
    let venue_order_id =
        VenueOrderId::from("0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12");
    let state = TestServerState::default();
    let mut response = load_json("http_open_order.json");
    response["status"] = json!("MATCHED");
    response["original_size"] = json!("10.0000");
    response["size_matched"] = json!("10.0040");
    *state.single_order_response.lock().await = Some(response);
    let mut trade = load_json("http_trade_report.json");
    trade["size"] = json!("10.0040");
    trade["maker_orders"][0]["matched_amount"] = json!("5.0040");
    *state.trades_response_override.lock().await = Some(json!({
        "data": [trade],
        "next_cursor": "LTE=",
    }));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let report = client
        .generate_order_status_report(&GenerateOrderStatusReport {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(instrument_id),
            client_order_id: None,
            venue_order_id: Some(venue_order_id),
            params: None,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .expect("confirmed BUY overfill is legitimate evidence")
        .expect("provider returned an active order");

    assert_eq!(report.quantity, Quantity::from("10.0040"));
    assert_eq!(report.filled_qty, Quantity::from("10.0040"));
    assert_eq!(report.order_status, OrderStatus::Filled);
}

#[rstest]
#[tokio::test]
async fn test_venue_only_gtd_order_report_carries_valid_expiration() {
    let venue_order_id =
        VenueOrderId::from("0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12");
    let state = TestServerState::default();
    let mut response = load_json("http_open_order.json");
    response["size_matched"] = json!("0.0000");
    response["order_type"] = json!("GTD");
    response["expiration"] = json!("2000000000");
    *state.single_order_response.lock().await = Some(response);
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let report = client
        .generate_order_status_report(&GenerateOrderStatusReport {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(instrument_id),
            client_order_id: None,
            venue_order_id: Some(venue_order_id),
            params: None,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .expect("valid venue-only GTD evidence")
        .expect("provider returned an active order");

    assert_eq!(
        report.expire_time,
        Some(UnixNanos::from(2_000_000_000_000_000_000_u64))
    );
}

#[rstest]
#[case::wrong_venue_order_id(
    "id",
    "0x2222222222222222222222222222222222222222222222222222222222222222",
    "venue order"
)]
#[case::foreign_owner("owner", "foreign-owner", "not owned")]
#[case::wrong_condition(
    "market",
    "0x3333333333333333333333333333333333333333333333333333333333333333",
    "condition"
)]
#[case::wrong_outcome("outcome", "No", "outcome")]
#[case::unmapped_token("asset_id", "UNMAPPED-TOKEN", "instrument")]
#[tokio::test]
async fn test_generate_order_status_report_rejects_unbound_target_order_response(
    #[case] field: &str,
    #[case] value: &str,
    #[case] expected_error: &str,
) {
    let venue_order_id =
        VenueOrderId::from("0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12");
    let state = TestServerState::default();
    let mut response = load_json("http_open_order.json");
    response[field] = json!(value);
    if field == "owner" {
        response["maker_address"] = json!("0x0000000000000000000000000000000000000000");
    }

    *state.single_order_response.lock().await = Some(response);
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let error = client
        .generate_order_status_report(&GenerateOrderStatusReport {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(instrument_id),
            client_order_id: None,
            venue_order_id: Some(venue_order_id),
            params: None,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .expect_err("target order response must be bound before conversion");

    assert!(
        error.to_string().contains(expected_error),
        "unexpected error: {error}"
    );
}

#[rstest]
#[tokio::test]
async fn test_generate_order_status_report_rejects_target_order_on_wrong_loaded_instrument() {
    let venue_order_id =
        VenueOrderId::from("0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12");
    let other_token = "99999999999999999999999999999999999999999999999999999999999999999";
    let other_condition = "0x9999999999999999999999999999999999999999999999999999999999999999";
    let state = TestServerState::default();
    let mut response = load_json("http_open_order.json");
    response["asset_id"] = json!(other_token);
    response["market"] = json!(other_condition);
    *state.single_order_response.lock().await = Some(response);
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let requested_instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, requested_instrument_id, 4);
    let requested = cache
        .borrow()
        .instrument(&requested_instrument_id)
        .unwrap()
        .clone();
    client.on_instrument(requested);

    let other_instrument_id = InstrumentId::from("OTHER-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_binding(
        &cache,
        other_instrument_id,
        (other_token, other_condition, "Yes"),
        "0.0001",
        4,
    );
    let other = cache
        .borrow()
        .instrument(&other_instrument_id)
        .unwrap()
        .clone();
    client.on_instrument(other);

    let error = client
        .generate_order_status_report(&GenerateOrderStatusReport {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(requested_instrument_id),
            client_order_id: None,
            venue_order_id: Some(venue_order_id),
            params: None,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .expect_err("target order evidence cannot resolve to another loaded instrument");

    assert!(error.to_string().contains("requested instrument"));
}

#[rstest]
#[case::side("side", "SELL", "side")]
#[case::time_in_force("order_type", "FOK", "time in force")]
#[case::quantity("original_size", "11.0000", "quantity")]
#[case::price("price", "0.6000", "price")]
#[case::negative_filled("size_matched", "-1.0000", "matched quantity")]
#[case::overprecision_filled("size_matched", "0.00001", "matched quantity")]
#[tokio::test]
async fn test_generate_order_status_report_rejects_client_bound_economic_mismatch(
    #[case] field: &str,
    #[case] value: &str,
    #[case] expected_error: &str,
    #[values(ReportMode::Inline, ReportMode::Worker)] mode: ReportMode,
) {
    let venue_order_id_str = "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12";
    let state = TestServerState::default();
    let mut response = load_json("http_open_order.json");
    response["original_size"] = json!("10.0000");
    response["size_matched"] = json!("0.0000");
    response[field] = json!(value);
    *state.single_order_response.lock().await = Some(response);
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);
    let client_order_id = ClientOrderId::from("O-BOUND-ECONOMICS");
    let venue_order_id = VenueOrderId::from(venue_order_id_str);
    let mut cached_order = make_limit_order(
        client_order_id.as_str(),
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(cached_order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut cached_order, venue_order_id_str);

    for command_client_order_id in [Some(client_order_id), None] {
        let error = mode
            .order_status_report(
                &client,
                &GenerateOrderStatusReport {
                    command_id: UUID4::new(),
                    ts_init: UnixNanos::default(),
                    instrument_id: Some(instrument_id),
                    client_order_id: command_client_order_id,
                    venue_order_id: Some(venue_order_id),
                    params: None,
                    correlation_id: None,
                    causation_id: None,
                },
            )
            .await
            .expect_err("known provider economics must agree with the cached order");

        assert!(
            error.to_string().contains(expected_error),
            "unexpected error: {error}"
        );
    }
}

#[rstest]
#[case::buy(OrderSide::Buy)]
#[case::sell(OrderSide::Sell)]
#[tokio::test]
async fn test_limit_submit_normalizes_signed_quantity_for_reporting(#[case] side: OrderSide) {
    let venue_order_id_str = "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12";
    let state = TestServerState::default();
    *state.order_response.lock().await = Some(constructed_order_response("live"));
    let mut response = load_json("http_open_order.json");
    response["original_size"] = json!("23.4500");
    response["size_matched"] = json!("0.0000");
    response["side"] = json!(match side {
        OrderSide::Buy => "BUY",
        OrderSide::Sell => "SELL",
    });
    *state.single_order_response.lock().await = Some(response);
    let mut trade = load_json("http_trade_report.json");
    trade["taker_order_id"] = json!(venue_order_id_str);
    trade["size"] = json!("23.4550");
    trade["maker_orders"][0]["matched_amount"] = json!("18.4550");
    *state.trades_response_override.lock().await = Some(json!({
        "data": [trade],
        "next_cursor": "LTE=",
    }));
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);
    let client_order_id = ClientOrderId::from("O-SIGNED-QUANTITY");
    let venue_order_id = VenueOrderId::from(venue_order_id_str);
    let order = make_limit_order_at_price_and_quantity(
        client_order_id.as_str(),
        instrument_id,
        side,
        false,
        false,
        false,
        TimeInForce::Gtc,
        Price::new(0.50, 4),
        Quantity::from("23.456"),
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();

    for expected in ["Submitted", "Updated", "Accepted"] {
        let event = assert_order_event(recv_execution_event(&mut rx).await, expected);
        if let OrderEventAny::Updated(updated) = &event {
            assert_eq!(updated.quantity.as_decimal(), dec!(23.45));
            assert!(!updated.is_quote_quantity);
        }

        cache.borrow_mut().update_order(&event).unwrap();
    }

    assert_eq!(
        cache
            .borrow()
            .order(&client_order_id)
            .unwrap()
            .quantity()
            .as_decimal(),
        dec!(23.45),
    );

    for command_client_order_id in [Some(client_order_id), None] {
        let report = client
            .generate_order_status_report(&GenerateOrderStatusReport {
                command_id: UUID4::new(),
                ts_init: UnixNanos::default(),
                instrument_id: Some(instrument_id),
                client_order_id: command_client_order_id,
                venue_order_id: Some(venue_order_id),
                params: None,
                correlation_id: None,
                causation_id: None,
            })
            .await
            .expect("provider quantity must match the signed limit-order quantity")
            .expect("provider returned an active order");

        assert_eq!(report.quantity.as_decimal(), dec!(23.45));
    }

    client
        .query_order(QueryOrder::new(
            TraderId::from("TESTER-001"),
            Some(*POLYMARKET_CLIENT_ID),
            StrategyId::from("S-001"),
            instrument_id,
            client_order_id,
            Some(venue_order_id),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();

    match recv_execution_event(&mut rx).await {
        ExecutionEvent::Report(ExecutionReport::Order(report)) => {
            assert_eq!(report.order_status, OrderStatus::Accepted);
            assert_eq!(report.quantity.as_decimal(), dec!(23.45));
        }
        other => panic!("Expected Order report, was {other:?}"),
    }

    if side == OrderSide::Buy {
        let fills = client
            .generate_fill_reports(GenerateFillReports {
                command_id: UUID4::new(),
                ts_init: UnixNanos::default(),
                instrument_id: Some(instrument_id),
                venue_order_id: Some(venue_order_id),
                start: None,
                end: None,
                params: None,
                log_receipt_level: LogLevel::Info,
                correlation_id: None,
                causation_id: None,
            })
            .await
            .expect("fill report must build for the signed order");

        // The fill keeps the venue quantity above the signed quantity
        assert_eq!(fills.len(), 1);
        assert_eq!(fills[0].last_qty.as_decimal(), dec!(23.4550));
    }
}

#[rstest]
#[case::market(false, OrderType::Market)]
#[case::quote_limit(true, OrderType::Limit)]
#[tokio::test]
async fn test_generate_order_status_report_rejects_ambiguous_client_bound_order_form(
    #[case] quote_quantity: bool,
    #[case] order_type: OrderType,
) {
    let venue_order_id_str = "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12";
    let state = TestServerState::default();
    let mut response = load_json("http_open_order.json");
    response["original_size"] = json!("10.0000");
    response["size_matched"] = json!("0.0000");
    *state.single_order_response.lock().await = Some(response);
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);
    let client_order_id = ClientOrderId::from("O-AMBIGUOUS-AUTHORITY");
    let venue_order_id = VenueOrderId::from(venue_order_id_str);

    let mut cached_order = if order_type == OrderType::Market {
        make_market_order(
            client_order_id.as_str(),
            instrument_id,
            OrderSide::Buy,
            quote_quantity,
        )
    } else {
        make_limit_order(
            client_order_id.as_str(),
            instrument_id,
            OrderSide::Buy,
            false,
            quote_quantity,
            false,
            TimeInForce::Gtc,
        )
    };

    cache
        .borrow_mut()
        .add_order(cached_order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut cached_order, venue_order_id_str);

    let error = client
        .generate_order_status_report(&GenerateOrderStatusReport {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(instrument_id),
            client_order_id: Some(client_order_id),
            venue_order_id: Some(venue_order_id),
            params: None,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .expect_err("ambiguous client-bound order forms must fail closed");

    assert!(error.to_string().contains("base-denominated Limit"));
}

#[rstest]
#[case::matching("2000000000", false)]
#[case::mismatched("2000000001", true)]
#[tokio::test]
async fn test_generate_order_status_report_validates_gtd_expiration_at_wire_seconds(
    #[case] provider_expiration: &str,
    #[case] should_error: bool,
) {
    let venue_order_id_str = "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12";
    let state = TestServerState::default();
    let mut response = load_json("http_open_order.json");
    response["original_size"] = json!("10.0000");
    response["size_matched"] = json!("0.0000");
    response["order_type"] = json!("GTD");
    response["expiration"] = json!(provider_expiration);
    *state.single_order_response.lock().await = Some(response);
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);
    let client_order_id = ClientOrderId::from("O-BOUND-GTD");
    let venue_order_id = VenueOrderId::from(venue_order_id_str);
    let mut cached_order = make_gtd_limit_order_expiring_at(
        client_order_id.as_str(),
        instrument_id,
        OrderSide::Buy,
        UnixNanos::from(2_000_000_000_500_000_000_u64),
    );
    cache
        .borrow_mut()
        .add_order(cached_order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut cached_order, venue_order_id_str);

    let result = client
        .generate_order_status_report(&GenerateOrderStatusReport {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(instrument_id),
            client_order_id: Some(client_order_id),
            venue_order_id: Some(venue_order_id),
            params: None,
            correlation_id: None,
            causation_id: None,
        })
        .await;

    if should_error {
        let error = result.expect_err("mismatched GTD expiration must fail closed");
        assert!(error.to_string().contains("expiration seconds"));
        return;
    }

    let report = result
        .expect("provider expiry should match the wire-seconds authority")
        .expect("active order should produce a report");

    assert_eq!(
        report.expire_time,
        Some(UnixNanos::from(2_000_000_000_000_000_000_u64))
    );
}

#[rstest]
#[tokio::test]
async fn test_generate_order_status_report_accepts_fok_expiration_metadata() {
    let mut response = load_json("http_open_order_sell_fok.json");
    response["status"] = json!("LIVE");
    response["size_matched"] = json!("0.0000");
    let venue_order_id = VenueOrderId::from(response["id"].as_str().unwrap());
    let token_id = response["asset_id"].as_str().unwrap().to_string();
    let state = TestServerState::default();
    *state.single_order_response.lock().await = Some(response);
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("FOK-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_binding(
        &cache,
        instrument_id,
        (&token_id, TEST_CONDITION_ID, "No"),
        "0.0001",
        4,
    );
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);
    let client_order_id = ClientOrderId::from("O-BOUND-FOK-EXPIRATION");
    let mut cached_order = make_limit_order_at_price_and_quantity(
        client_order_id.as_str(),
        instrument_id,
        OrderSide::Sell,
        false,
        false,
        false,
        TimeInForce::Fok,
        Price::from("0.5000"),
        Quantity::from("50.0000"),
    );
    cache
        .borrow_mut()
        .add_order(cached_order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut cached_order, venue_order_id.as_str());

    let report = client
        .generate_order_status_report(&GenerateOrderStatusReport {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(instrument_id),
            client_order_id: Some(client_order_id),
            venue_order_id: Some(venue_order_id),
            params: None,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .expect("non-GTD provider expiration is metadata, not cached form authority")
        .expect("active FOK order should produce a report");

    assert_eq!(report.time_in_force, TimeInForce::Fok);
    assert_eq!(
        report.expire_time,
        Some(UnixNanos::from(1_735_689_600_000_000_000_u64))
    );
}

#[rstest]
#[case::matching("BUY", "0.5000", false)]
#[case::finer_than_current_tick("BUY", "0.50001", false)]
#[case::wrong_known_side("SELL", "0.5000", true)]
#[tokio::test]
async fn test_generate_order_status_report_validates_pending_trade_side(
    #[case] trade_side: &str,
    #[case] trade_price: &str,
    #[case] should_error: bool,
) {
    let venue_order_id_str = "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12";
    let state = TestServerState::default();
    *state.single_order_response.lock().await = Some(Value::Null);
    let mut trades = recovery_trades_response(venue_order_id_str, "10.0000", trade_price);
    trades["data"][0]["status"] = Value::String("MINED".to_string());
    trades["data"][0]["side"] = json!(trade_side);
    *state.trades_response_override.lock().await = Some(trades);
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let venue_order_id = VenueOrderId::from(venue_order_id_str);
    let client_order_id = ClientOrderId::from("O-RECOVERY-PENDING");
    let mut order = make_limit_order(
        client_order_id.as_str(),
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, venue_order_id_str);

    let cmd = GenerateOrderStatusReport {
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        instrument_id: Some(instrument_id),
        client_order_id: Some(client_order_id),
        venue_order_id: Some(venue_order_id),
        params: None,
        correlation_id: None,
        causation_id: None,
    };

    let result = client.generate_order_status_report(&cmd).await;
    if should_error {
        let error = result.expect_err("pending target side contradiction must fail recovery");
        assert!(error.to_string().contains("known order side"));
        return;
    }

    let report = result.unwrap().unwrap();

    assert_eq!(report.order_status, OrderStatus::Accepted);
    assert_eq!(report.filled_qty, Quantity::zero(4));
}

#[rstest]
#[case::matched_taker_zero_quantity(
    false,
    "MATCHED",
    "0.0000",
    "0.5000",
    "2024-01-01T00:00:00Z",
    "positive"
)]
#[case::retrying_maker_invalid_price(
    true,
    "RETRYING",
    "10.0000",
    "1.5000",
    "2024-01-01T00:00:00Z",
    "less than one"
)]
#[case::mined_taker_invalid_timestamp(
    false,
    "MINED",
    "10.0000",
    "0.5000",
    "not-a-timestamp",
    "match_time"
)]
#[tokio::test]
async fn test_generate_order_status_report_rejects_invalid_pending_target_values(
    #[case] maker: bool,
    #[case] status: &str,
    #[case] quantity: &str,
    #[case] price: &str,
    #[case] match_time: &str,
    #[case] expected_error: &str,
) {
    let venue_order_id_str = "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12";
    let state = TestServerState::default();
    *state.single_order_response.lock().await = Some(Value::Null);
    let mut trades = recovery_trades_response(venue_order_id_str, quantity, price);
    trades["data"][0]["status"] = json!(status);
    trades["data"][0]["match_time"] = json!(match_time);
    set_recovery_trade_role(&mut trades, venue_order_id_str, maker);
    if maker {
        trades["data"][0]["maker_orders"][0]["matched_amount"] = json!(quantity);
        trades["data"][0]["maker_orders"][0]["price"] = json!(price);
    }

    *state.trades_response_override.lock().await = Some(trades);
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);
    let venue_order_id = VenueOrderId::from(venue_order_id_str);
    let client_order_id = ClientOrderId::from("O-RECOVERY-PENDING-VALUES");

    let mut order = make_limit_order(
        client_order_id.as_str(),
        instrument_id,
        if maker {
            OrderSide::Sell
        } else {
            OrderSide::Buy
        },
        false,
        false,
        false,
        TimeInForce::Gtc,
    );

    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, venue_order_id_str);

    let error = client
        .generate_order_status_report(&GenerateOrderStatusReport {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(instrument_id),
            client_order_id: Some(client_order_id),
            venue_order_id: Some(venue_order_id),
            params: None,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .expect_err("invalid pending target values must fail recovery");

    assert!(
        error.to_string().contains(expected_error),
        "unexpected error: {error}"
    );
}

#[rstest]
#[tokio::test]
async fn test_generate_order_status_report_rejects_pending_rest_maker_side_contradiction() {
    let venue_order_id_str = "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12";
    let state = TestServerState::default();
    *state.single_order_response.lock().await = Some(Value::Null);
    let mut trades = recovery_trades_response(venue_order_id_str, "10.0000", "0.5000");
    trades["data"][0]["status"] = json!("MINED");
    set_recovery_trade_role(&mut trades, venue_order_id_str, true);
    trades["data"][0]["maker_orders"][0]["side"] = json!("BUY");
    *state.trades_response_override.lock().await = Some(trades);
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);
    let venue_order_id = VenueOrderId::from(venue_order_id_str);
    let client_order_id = ClientOrderId::from("O-RECOVERY-PENDING-MAKER-SIDE");
    let mut order = make_limit_order(
        client_order_id.as_str(),
        instrument_id,
        OrderSide::Sell,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, venue_order_id_str);

    let error = client
        .generate_order_status_report(&GenerateOrderStatusReport {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(instrument_id),
            client_order_id: Some(client_order_id),
            venue_order_id: Some(venue_order_id),
            params: None,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .expect_err("pending REST maker side contradiction must fail recovery");

    assert!(error.to_string().contains("provider maker order"));
}

#[rstest]
#[case::pending_target_in_taker_declared_maker("MINED", true)]
#[case::pending_target_in_maker_declared_taker("MINED", false)]
#[case::confirmed_target_in_taker_declared_maker("CONFIRMED", true)]
#[case::confirmed_target_in_maker_declared_taker("CONFIRMED", false)]
#[tokio::test]
async fn test_generate_order_status_report_rejects_target_participant_role_contradiction(
    #[case] status: &str,
    #[case] target_is_taker: bool,
) {
    let venue_order_id_str = "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12";
    let unrelated_order_id = "0x2222222222222222222222222222222222222222222222222222222222222222";
    let state = TestServerState::default();
    *state.single_order_response.lock().await = Some(Value::Null);
    let mut trades = recovery_trades_response(venue_order_id_str, "10.0000", "0.5000");
    trades["data"][0]["status"] = json!(status);
    if target_is_taker {
        trades["data"][0]["trader_side"] = json!("MAKER");
        trades["data"][0]["maker_orders"] = json!([]);
    } else {
        set_recovery_trade_role(&mut trades, venue_order_id_str, true);
        trades["data"][0]["trader_side"] = json!("TAKER");
        trades["data"][0]["taker_order_id"] = json!(unrelated_order_id);
    }

    *state.trades_response_override.lock().await = Some(trades);
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);
    let venue_order_id = VenueOrderId::from(venue_order_id_str);
    let client_order_id = ClientOrderId::from("O-RECOVERY-ROLE-CONTRADICTION");
    let mut order = make_limit_order(
        client_order_id.as_str(),
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, venue_order_id_str);

    let error = client
        .generate_order_status_report(&GenerateOrderStatusReport {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(instrument_id),
            client_order_id: Some(client_order_id),
            venue_order_id: Some(venue_order_id),
            params: None,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .expect_err("target participant role contradiction must fail recovery");

    assert!(error.to_string().contains("trader_side"));
}

#[rstest]
#[case::duplicate_maker(true)]
#[case::taker_and_maker(false)]
#[tokio::test]
async fn test_generate_order_status_report_rejects_ambiguous_target_occurrence(
    #[case] duplicate_maker: bool,
) {
    let venue_order_id_str = "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12";
    let state = TestServerState::default();
    *state.single_order_response.lock().await = Some(Value::Null);
    let mut trades = recovery_trades_response(venue_order_id_str, "10.0000", "0.5000");
    set_recovery_trade_role(&mut trades, venue_order_id_str, true);
    if duplicate_maker {
        let duplicate = trades["data"][0]["maker_orders"][0].clone();
        trades["data"][0]["maker_orders"]
            .as_array_mut()
            .expect("maker orders array")
            .push(duplicate);
    } else {
        trades["data"][0]["taker_order_id"] = json!(venue_order_id_str);
    }

    *state.trades_response_override.lock().await = Some(trades);
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);
    let venue_order_id = VenueOrderId::from(venue_order_id_str);
    let client_order_id = ClientOrderId::from("O-RECOVERY-DUPLICATE-MAKER");
    let mut order = make_limit_order(
        client_order_id.as_str(),
        instrument_id,
        OrderSide::Sell,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, venue_order_id_str);

    let error = client
        .generate_order_status_report(&GenerateOrderStatusReport {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(instrument_id),
            client_order_id: Some(client_order_id),
            venue_order_id: Some(venue_order_id),
            params: None,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .expect_err("ambiguous target occurrence must fail recovery");

    assert!(error.to_string().contains("appears more than once"));
}

#[rstest]
#[case::target_confirmed_contradiction(true, "CONFIRMED")]
#[case::unrelated_confirmed_contradiction(false, "CONFIRMED")]
#[case::target_failed_contradiction(true, "FAILED")]
#[case::unrelated_failed_contradiction(false, "FAILED")]
#[tokio::test]
async fn test_generate_order_status_report_validates_all_target_evidence_before_pending_return(
    #[case] target_contradiction: bool,
    #[case] status: &str,
    #[values(ReportMode::Inline, ReportMode::Worker)] mode: ReportMode,
) {
    let venue_order_id_str = "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12";
    let unrelated_order_id = "0x2222222222222222222222222222222222222222222222222222222222222222";
    let state = TestServerState::default();
    *state.single_order_response.lock().await = Some(Value::Null);
    let mut trades = recovery_trades_response(venue_order_id_str, "10.0000", "0.5000");
    trades["data"][0]["status"] = json!("MINED");
    let mut contradictory = trades["data"][0].clone();
    contradictory["id"] = json!("trade-confirmed-contradiction");
    contradictory["status"] = json!(status);
    contradictory["market"] =
        json!("0x3333333333333333333333333333333333333333333333333333333333333333");

    if !target_contradiction {
        contradictory["taker_order_id"] = json!(unrelated_order_id);
    }

    trades["data"].as_array_mut().unwrap().push(contradictory);
    *state.trades_response_override.lock().await = Some(trades);
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);
    let venue_order_id = VenueOrderId::from(venue_order_id_str);
    let client_order_id = ClientOrderId::from("O-RECOVERY-MIXED-STATUS");
    let mut order = make_limit_order(
        client_order_id.as_str(),
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, venue_order_id_str);

    let result = mode
        .order_status_report(
            &client,
            &GenerateOrderStatusReport {
                command_id: UUID4::new(),
                ts_init: UnixNanos::default(),
                instrument_id: Some(instrument_id),
                client_order_id: Some(client_order_id),
                venue_order_id: Some(venue_order_id),
                params: None,
                correlation_id: None,
                causation_id: None,
            },
        )
        .await;

    if target_contradiction {
        let error = result.expect_err("confirmed target contradiction must precede pending return");
        assert!(error.to_string().contains("condition"));
    } else {
        let report = result
            .expect("unrelated confirmed evidence is outside target scope")
            .expect("pending target evidence should produce a report");
        assert_eq!(report.order_status, OrderStatus::Accepted);
    }
}

#[rstest]
#[case::taker(false)]
#[case::maker(true)]
#[tokio::test]
async fn test_generate_order_status_report_rejects_pending_target_binding_contradiction(
    #[case] maker: bool,
) {
    let venue_order_id_str = "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12";
    let state = TestServerState::default();
    *state.single_order_response.lock().await = Some(Value::Null);
    let mut trades = recovery_trades_response(venue_order_id_str, "10.0000", "0.5000");
    trades["data"][0]["status"] = json!("MINED");
    set_recovery_trade_role(&mut trades, venue_order_id_str, maker);
    trades["data"][0]["market"] =
        json!("0x3333333333333333333333333333333333333333333333333333333333333333");
    *state.trades_response_override.lock().await = Some(trades);
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);
    let venue_order_id = VenueOrderId::from(venue_order_id_str);
    let client_order_id = ClientOrderId::from("O-RECOVERY-PENDING-CONTRADICTION");
    let mut order = make_limit_order(
        client_order_id.as_str(),
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, venue_order_id_str);

    let error = client
        .generate_order_status_report(&GenerateOrderStatusReport {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(instrument_id),
            client_order_id: Some(client_order_id),
            venue_order_id: Some(venue_order_id),
            params: None,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .expect_err("owned pending target contradiction must fail recovery");

    assert!(error.to_string().contains("condition"));
}

#[rstest]
#[case::pending_taker(false, "MINED")]
#[case::pending_maker(true, "MINED")]
#[case::confirmed_taker(false, "CONFIRMED")]
#[case::confirmed_maker(true, "CONFIRMED")]
#[case::failed_taker(false, "FAILED")]
#[case::failed_maker(true, "FAILED")]
#[tokio::test]
async fn test_generate_order_status_report_rejects_foreign_target_trade(
    #[case] maker: bool,
    #[case] status: &str,
) {
    let venue_order_id_str = "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12";
    let state = TestServerState::default();
    *state.single_order_response.lock().await = Some(Value::Null);
    let mut trades = recovery_trades_response(venue_order_id_str, "10.0000", "0.5000");
    trades["data"][0]["status"] = json!(status);
    set_recovery_trade_role(&mut trades, venue_order_id_str, maker);
    if maker {
        trades["data"][0]["maker_orders"][0]["owner"] = json!("foreign-owner");
        trades["data"][0]["maker_orders"][0]["maker_address"] =
            json!("0x0000000000000000000000000000000000000000");
    } else {
        trades["data"][0]["owner"] = json!("foreign-owner");
        trades["data"][0]["maker_address"] = json!("0x0000000000000000000000000000000000000000");
    }

    *state.trades_response_override.lock().await = Some(trades);
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);
    let venue_order_id = VenueOrderId::from(venue_order_id_str);
    let client_order_id = ClientOrderId::from("O-RECOVERY-PENDING-FOREIGN");
    let mut order = make_limit_order(
        client_order_id.as_str(),
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, venue_order_id_str);

    let error = client
        .generate_order_status_report(&GenerateOrderStatusReport {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(instrument_id),
            client_order_id: Some(client_order_id),
            venue_order_id: Some(venue_order_id),
            params: None,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .expect_err("exact target ownership contradiction must fail recovery");

    assert!(error.to_string().contains("not owned"));
}

#[rstest]
#[tokio::test]
async fn test_generate_active_order_report_scopes_confirmed_rest_fill_by_venue_order() {
    let venue_order_id_str = "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12";
    let state = TestServerState::default();
    let mut order = load_json("http_open_order.json");
    order["id"] = Value::String(venue_order_id_str.to_string());
    order["status"] = Value::String("MATCHED".to_string());
    order["original_size"] = Value::String("10.0000".to_string());
    order["size_matched"] = Value::String("10.0000".to_string());
    *state.single_order_response.lock().await = Some(order);
    *state.trades_response_override.lock().await =
        Some(recovery_trades_response_with_unrelated_contradiction(
            venue_order_id_str,
            "10.0000",
            "0.5000",
        ));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);
    let venue_order_id = VenueOrderId::from(venue_order_id_str);
    let client_order_id = ClientOrderId::from("O-ACTIVE-CONFIRMED");
    let mut cached_order = make_limit_order(
        client_order_id.as_str(),
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(cached_order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut cached_order, venue_order_id_str);

    let cmd = GenerateOrderStatusReport {
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        instrument_id: Some(instrument_id),
        client_order_id: Some(client_order_id),
        venue_order_id: Some(venue_order_id),
        params: None,
        correlation_id: None,
        causation_id: None,
    };

    let report = client
        .generate_order_status_report(&cmd)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(report.order_status, OrderStatus::Filled);
    assert_eq!(report.filled_qty, Quantity::from("10.0000"));
}

#[rstest]
#[case::binding(false, "condition")]
#[case::known_side(true, "known order side")]
#[tokio::test]
async fn test_generate_active_order_report_rejects_target_fill_contradiction(
    #[case] wrong_side: bool,
    #[case] expected_error: &str,
) {
    let venue_order_id_str = "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12";
    let state = TestServerState::default();
    let mut order = load_json("http_open_order.json");
    order["id"] = Value::String(venue_order_id_str.to_string());
    order["status"] = Value::String("MATCHED".to_string());
    order["original_size"] = Value::String("10.0000".to_string());
    order["size_matched"] = Value::String("10.0000".to_string());
    *state.single_order_response.lock().await = Some(order);

    let mut trades = if wrong_side {
        recovery_trades_response(venue_order_id_str, "10.0000", "0.5000")
    } else {
        recovery_trades_response_with_target_contradiction(venue_order_id_str, "10.0000", "0.5000")
    };

    if wrong_side {
        trades["data"][0]["side"] = json!("SELL");
    }

    *state.trades_response_override.lock().await = Some(trades);
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);
    let venue_order_id = VenueOrderId::from(venue_order_id_str);
    let client_order_id = ClientOrderId::from("O-ACTIVE-CONTRADICTORY");
    let mut cached_order = make_limit_order(
        client_order_id.as_str(),
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(cached_order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut cached_order, venue_order_id_str);

    let cmd = GenerateOrderStatusReport {
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        instrument_id: Some(instrument_id),
        client_order_id: Some(client_order_id),
        venue_order_id: Some(venue_order_id),
        params: None,
        correlation_id: None,
        causation_id: None,
    };

    let error = client
        .generate_order_status_report(&cmd)
        .await
        .expect_err("contradictory target fill evidence must fail the singular report operation");

    assert!(error.to_string().contains(expected_error));
}

#[rstest]
#[tokio::test]
async fn test_generate_venue_only_active_order_report_rejects_target_fill_side_contradiction() {
    let venue_order_id_str = "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12";
    let state = TestServerState::default();
    let mut order = load_json("http_open_order.json");
    order["id"] = json!(venue_order_id_str);
    order["status"] = json!("MATCHED");
    order["original_size"] = json!("10.0000");
    order["size_matched"] = json!("10.0000");
    *state.single_order_response.lock().await = Some(order);

    let mut trades = recovery_trades_response(venue_order_id_str, "10.0000", "0.5000");
    trades["data"][0]["side"] = json!("SELL");
    *state.trades_response_override.lock().await = Some(trades);

    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let error = client
        .generate_order_status_report(&GenerateOrderStatusReport {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(instrument_id),
            client_order_id: None,
            venue_order_id: Some(VenueOrderId::from(venue_order_id_str)),
            params: None,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .expect_err("admitted venue-only order side must constrain target fill evidence");

    assert!(error.to_string().contains("known order side"));
}

#[rstest]
#[case::matching("BUY", false)]
#[case::wrong_known_side("SELL", true)]
#[tokio::test]
async fn test_generate_order_status_report_validates_confirmed_recovery_side(
    #[case] trade_side: &str,
    #[case] should_error: bool,
) {
    // A terminal order can be absent from an individual lookup after a fill,
    // so trade history must resolve the local `ACCEPTED` state to `Filled`.
    let state = TestServerState::default();
    *state.single_order_response.lock().await = Some(Value::Null);
    let venue_order_id_str = "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12";
    let mut trades = recovery_trades_response(venue_order_id_str, "10.0000", "0.5000");
    trades["data"][0]["side"] = json!(trade_side);
    *state.trades_response_override.lock().await = Some(trades);
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let venue_order_id = VenueOrderId::from(venue_order_id_str);
    let client_order_id = ClientOrderId::from("O-RECOVERY-FILLED");
    let mut order = OrderAny::Limit(LimitOrder::new(
        TraderId::from("TESTER-001"),
        StrategyId::from("S-001"),
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Quantity::new(10.0, 4),
        Price::from("0.5000"),
        TimeInForce::Gtc,
        None,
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
        UUID4::new(),
        UnixNanos::default(),
    ));
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, venue_order_id.as_str());

    let cmd = GenerateOrderStatusReport {
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        instrument_id: Some(instrument_id),
        client_order_id: Some(client_order_id),
        venue_order_id: Some(venue_order_id),
        params: None,
        correlation_id: None,
        causation_id: None,
    };

    let result = client.generate_order_status_report(&cmd).await;
    if should_error {
        let error = result.expect_err("confirmed target side contradiction must fail recovery");
        assert!(error.to_string().contains("known order side"));
        return;
    }

    let report = result.unwrap().expect("recovery should produce a report");

    assert_eq!(report.order_status, OrderStatus::Filled);
    assert_eq!(report.venue_order_id, venue_order_id);
    assert_eq!(report.filled_qty, Quantity::new(10.0, 4));
    assert_eq!(report.quantity, Quantity::new(10.0, 4));
    assert_eq!(report.order_side, Some(OrderSide::Buy));
    assert_eq!(report.avg_px, Some(dec!(0.5)));
}

#[rstest]
#[tokio::test]
async fn test_generate_order_status_report_preserves_exact_historical_average_price(
    #[values(ReportMode::Inline, ReportMode::Worker)] mode: ReportMode,
) {
    let venue_order_id =
        VenueOrderId::from("0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12");
    let state = TestServerState::default();
    *state.single_order_response.lock().await = Some(Value::Null);
    *state.trades_response_override.lock().await = Some(recovery_trades_response(
        venue_order_id.as_str(),
        "10.0000",
        "0.123",
    ));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_tick(&cache, instrument_id, "0.01", 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);
    let client_order_id = ClientOrderId::from("O-RECOVERY-HISTORICAL-PRICE");
    let mut order = make_limit_order(
        client_order_id.as_str(),
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, venue_order_id.as_str());

    let report = mode
        .order_status_report(
            &client,
            &GenerateOrderStatusReport {
                command_id: UUID4::new(),
                ts_init: UnixNanos::default(),
                instrument_id: Some(instrument_id),
                client_order_id: Some(client_order_id),
                venue_order_id: Some(venue_order_id),
                params: None,
                correlation_id: None,
                causation_id: None,
            },
        )
        .await
        .expect("terminal recovery must admit an exact historical price")
        .expect("cached order produces a terminal report");

    assert_eq!(report.order_status, OrderStatus::Filled);
    assert_eq!(report.avg_px, Some(dec!(0.123)));
}

#[rstest]
#[tokio::test]
async fn test_generate_order_status_report_reconciles_identical_duplicate_trade_id() {
    let venue_order_id =
        VenueOrderId::from("0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12");
    let state = TestServerState::default();
    *state.single_order_response.lock().await = Some(Value::Null);
    let mut trades = recovery_trades_response(venue_order_id.as_str(), "10.0000", "0.5000");
    let duplicate = trades["data"][0].clone();
    trades["data"]
        .as_array_mut()
        .expect("trade page data array")
        .push(duplicate);
    *state.trades_response_override.lock().await = Some(trades);
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);
    let client_order_id = ClientOrderId::from("O-RECOVERY-DUPLICATE-TRADE");
    let mut order = make_limit_order(
        client_order_id.as_str(),
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, venue_order_id.as_str());

    let report = client
        .generate_order_status_report(&GenerateOrderStatusReport {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(instrument_id),
            client_order_id: Some(client_order_id),
            venue_order_id: Some(venue_order_id),
            params: None,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .expect("identical repeated terminal trade evidence is idempotent")
        .expect("cached order produces a terminal report");

    assert_eq!(report.order_status, OrderStatus::Filled);
    assert_eq!(report.filled_qty, Quantity::from("10.0000"));
}

#[rstest]
#[tokio::test]
async fn test_stalled_submit_query_deduplicates_acceptance_before_cache_delivery() {
    let state = TestServerState::default();
    state.configure_default_order_success().await;
    state.order_response_gate.enable();
    state
        .order_response_uses_request_hash
        .store(true, Ordering::Release);
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);
    let order = make_limit_order(
        "O-QUERY-UNKNOWN",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();

    let ExecutionEvent::Order(submitted) = recv_execution_event(&mut rx).await else {
        panic!("Expected submitted order event");
    };

    cache.borrow_mut().update_order(&submitted).unwrap();
    wait_until_async(
        || async { state.order_response_gate.started() == 1 },
        Duration::from_secs(5),
    )
    .await;

    let venue_order_id = state
        .open_order_ids
        .lock()
        .await
        .iter()
        .next()
        .cloned()
        .unwrap();
    let mut venue_order = load_json("http_open_order.json");
    venue_order["id"] = json!(venue_order_id);
    venue_order["asset_id"] = json!(crate::mock_venue::TEST_TOKEN_ID);
    venue_order["market"] = json!(crate::mock_venue::TEST_CONDITION_ID);
    venue_order["size_matched"] = json!("0");
    venue_order["original_size"] = json!(order.quantity().to_string());
    *state.single_order_response.lock().await = Some(venue_order);
    *state.trades_response_override.lock().await = Some(load_json("http_empty_page.json"));
    client
        .query_order(QueryOrder::new(
            order.trader_id(),
            None,
            order.strategy_id(),
            instrument_id,
            order.client_order_id(),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();
    let first = recv_execution_event(&mut rx).await;
    state.order_response_gate.release();
    let second = tokio::time::timeout(Duration::from_millis(200), rx.recv()).await;

    let ExecutionEvent::Order(OrderEventAny::Accepted(accepted)) = first else {
        panic!("Expected one accepted event, received {first:?}");
    };

    assert_eq!(accepted.client_order_id, order.client_order_id());
    assert_eq!(
        accepted.venue_order_id,
        VenueOrderId::from(venue_order_id.as_str())
    );
    assert!(second.is_err(), "duplicate event: {second:?}");
    assert_eq!(
        cache
            .borrow()
            .order(&order.client_order_id())
            .unwrap()
            .status(),
        OrderStatus::Submitted
    );
}

#[rstest]
#[tokio::test]
async fn test_missing_order_and_trades_do_not_close_unacknowledged_submit() {
    let state = TestServerState::default();
    state.configure_default_order_success().await;
    state.order_response_gate.enable();
    *state.single_order_response.lock().await = Some(Value::Null);
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);
    let order = make_limit_order(
        "O-QUERY-UNKNOWN",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();

    let ExecutionEvent::Order(submitted) = recv_execution_event(&mut rx).await else {
        panic!("Expected submitted order event");
    };

    cache.borrow_mut().update_order(&submitted).unwrap();
    wait_until_async(
        || async { state.order_response_gate.started() == 1 },
        Duration::from_secs(5),
    )
    .await;

    let report = client
        .generate_order_status_report(&GenerateOrderStatusReport {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(instrument_id),
            client_order_id: Some(order.client_order_id()),
            venue_order_id: None,
            params: None,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .unwrap();

    state.order_response_gate.release();

    assert_eq!(report, None);
    assert_eq!(state.single_order_get_count.load(Ordering::Acquire), 1);
    assert_eq!(
        cache
            .borrow()
            .order(&order.client_order_id())
            .unwrap()
            .status(),
        OrderStatus::Submitted
    );
}

#[rstest]
#[tokio::test]
async fn test_generate_order_status_report_recovers_canceled_when_no_trades(
    #[values(ReportMode::Inline, ReportMode::Worker)] mode: ReportMode,
) {
    // When the venue has no record of the order and no trades exist for it,
    // surface `Canceled` (not `Rejected`) so the engine retires the local entry
    // gracefully instead of dropping it via the not-found-at-venue path.
    let state = TestServerState::default();
    *state.single_order_response.lock().await = Some(Value::Null);
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let venue_order_id =
        VenueOrderId::from("0xnotrade000000000000000000000000000000000000000000000000000000ff");
    let client_order_id = ClientOrderId::from("O-RECOVERY-CANCELED");
    let mut order = OrderAny::Limit(LimitOrder::new(
        TraderId::from("TESTER-001"),
        StrategyId::from("S-001"),
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Quantity::new(10.0, 4),
        Price::from("0.5000"),
        TimeInForce::Gtc,
        None,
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
        UUID4::new(),
        UnixNanos::default(),
    ));
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, venue_order_id.as_str());

    let cmd = GenerateOrderStatusReport {
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        instrument_id: Some(instrument_id),
        client_order_id: Some(client_order_id),
        venue_order_id: Some(venue_order_id),
        params: None,
        correlation_id: None,
        causation_id: None,
    };

    let report = mode
        .order_status_report(&client, &cmd)
        .await
        .unwrap()
        .expect("recovery should produce a report");

    assert_eq!(report.order_status, OrderStatus::Canceled);
    assert_eq!(report.venue_order_id, venue_order_id);
    assert_eq!(
        report.cancel_reason.as_deref(),
        Some("ORDER_NOT_FOUND_AT_VENUE"),
    );
    assert_market_trades_query(&state).await;
}

#[rstest]
#[case::hash(Some(json!("0xabc123")))]
#[case::missing(None)]
#[case::null(Some(Value::Null))]
#[case::empty(Some(json!("")))]
#[tokio::test]
async fn test_generate_order_status_report_keeps_terminal_recovery_for_valid_failed_trade(
    #[case] hash: Option<Value>,
) {
    let venue_order_id =
        VenueOrderId::from("0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12");
    let state = TestServerState::default();
    *state.single_order_response.lock().await = Some(Value::Null);
    let mut trades = recovery_trades_response(venue_order_id.as_str(), "10.0000", "0.5000");
    trades["data"][0]["status"] = json!("FAILED");
    trades["data"][0]
        .as_object_mut()
        .unwrap()
        .remove("transaction_hash");

    if let Some(hash) = hash {
        trades["data"][0]["transaction_hash"] = hash;
    }

    *state.trades_response_override.lock().await = Some(trades);
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);
    let client_order_id = ClientOrderId::from("O-RECOVERY-VALID-FAILED");
    let mut order = make_limit_order(
        client_order_id.as_str(),
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, venue_order_id.as_str());

    let report = client
        .generate_order_status_report(&GenerateOrderStatusReport {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(instrument_id),
            client_order_id: Some(client_order_id),
            venue_order_id: Some(venue_order_id),
            params: None,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .expect("valid FAILED evidence retains terminal recovery")
        .expect("cached order produces a terminal report");

    assert_eq!(report.order_status, OrderStatus::Canceled);
    assert_eq!(
        report.cancel_reason.as_deref(),
        Some("ORDER_NOT_FOUND_AT_VENUE")
    );
}

#[rstest]
#[tokio::test]
async fn test_generate_order_status_report_returns_none_without_cached_order() {
    // No trades, no cached order: nothing to recover. Defer to the engine's
    // existing not-found-at-venue path (matches docs and Python behavior).
    let state = TestServerState::default();
    *state.single_order_response.lock().await = Some(Value::Null);
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let venue_order_id =
        VenueOrderId::from("0xnocache000000000000000000000000000000000000000000000000000000ff");

    let cmd = GenerateOrderStatusReport {
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        instrument_id: Some(instrument_id),
        client_order_id: None,
        venue_order_id: Some(venue_order_id),
        params: None,
        correlation_id: None,
        causation_id: None,
    };

    let result = client.generate_order_status_report(&cmd).await.unwrap();
    assert!(result.is_none());
}

async fn assert_market_trades_query(state: &TestServerState) {
    let expected = std::collections::HashMap::from([
        ("market".to_string(), "TEST".to_string()),
        ("next_cursor".to_string(), "MA==".to_string()),
    ]);
    assert_eq!(state.trade_queries.lock().await.last(), Some(&expected));
}

fn recovery_trades_response(venue_order_id: &str, size: &str, price: &str) -> Value {
    json!({
        "data": [{
            "id": "trade-recovery",
            "taker_order_id": venue_order_id,
            "market": "0xdd22472e552920b8438158ea7238bfadfa4f736aa4cee91a6b86c39ead110917",
            "asset_id": TEST_TOKEN_ID,
            "side": "BUY",
            "size": size,
            "fee_rate_bps": "0",
            "price": price,
            "status": "CONFIRMED",
            "match_time": "2024-01-01T00:00:00Z",
            "last_update": "2024-01-01T00:00:10Z",
            "outcome": "Yes",
            "bucket_index": 0,
            "owner": "00000000-0000-0000-0000-000000000001",
            "maker_address": "0x70997970c51812dc3a010c7d01b50e0d17dc79c8",
            "transaction_hash": "0xabc123",
            "maker_orders": [],
            "trader_side": "TAKER",
        }],
        "next_cursor": "LTE=",
    })
}

fn set_recovery_trade_role(trades: &mut Value, venue_order_id: &str, maker: bool) {
    if !maker {
        return;
    }

    let trade = &mut trades["data"][0];
    let asset_id = trade["asset_id"].clone();
    trade["trader_side"] = json!("MAKER");
    trade["taker_order_id"] =
        json!("0x2222222222222222222222222222222222222222222222222222222222222222");
    trade["maker_orders"] = json!([{
        "asset_id": asset_id,
        "fee_rate_bps": "0",
        "maker_address": "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266",
        "matched_amount": "10.0000",
        "order_id": venue_order_id,
        "outcome": "Yes",
        "owner": "00000000-0000-0000-0000-000000000001",
        "price": "0.5000",
        "side": "SELL",
    }]);
}

fn recovery_trades_response_with_unrelated_contradiction(
    venue_order_id: &str,
    size: &str,
    price: &str,
) -> Value {
    let mut trades = recovery_trades_response(venue_order_id, size, price);
    let mut contradictory = trades["data"][0].clone();
    contradictory["id"] = json!("trade-unrelated-condition");
    contradictory["taker_order_id"] =
        json!("0x2222222222222222222222222222222222222222222222222222222222222222");
    contradictory["market"] =
        json!("0x3333333333333333333333333333333333333333333333333333333333333333");
    trades["data"]
        .as_array_mut()
        .expect("trade page data array")
        .push(contradictory);
    trades
}

fn recovery_trades_response_with_target_contradiction(
    venue_order_id: &str,
    size: &str,
    price: &str,
) -> Value {
    let mut trades = recovery_trades_response(venue_order_id, size, price);
    trades["data"][0]["market"] =
        json!("0x3333333333333333333333333333333333333333333333333333333333333333");
    trades
}

#[rstest]
#[tokio::test]
async fn test_generate_order_status_report_recovers_filled_with_dust_snap() {
    // CLOB cent-tick truncation leaves the confirmed trade within DUST_SNAP_THRESHOLD below the
    // cached quantity. Recovery must preserve the economic fill and normalize only order quantity.
    let venue_order_id_str = "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12";
    let state = TestServerState::default();
    *state.single_order_response.lock().await = Some(Value::Null);
    *state.trades_response_override.lock().await = Some(recovery_trades_response(
        venue_order_id_str,
        "9.9950",
        "0.5000",
    ));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let venue_order_id = VenueOrderId::from(venue_order_id_str);
    let client_order_id = ClientOrderId::from("O-RECOVERY-DUST");
    let mut order = OrderAny::Limit(LimitOrder::new(
        TraderId::from("TESTER-001"),
        StrategyId::from("S-001"),
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Quantity::new(10.0, 4),
        Price::from("0.5000"),
        TimeInForce::Gtc,
        None,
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
        UUID4::new(),
        UnixNanos::default(),
    ));
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, venue_order_id_str);

    let cmd = GenerateOrderStatusReport {
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        instrument_id: Some(instrument_id),
        client_order_id: Some(client_order_id),
        venue_order_id: Some(venue_order_id),
        params: None,
        correlation_id: None,
        causation_id: None,
    };

    let report = client
        .generate_order_status_report(&cmd)
        .await
        .unwrap()
        .expect("recovery should produce a report");

    assert_eq!(report.order_status, OrderStatus::Filled);
    assert_eq!(report.filled_qty, Quantity::from("9.9950"));
    assert_eq!(report.quantity, Quantity::from("9.9950"));
}

#[rstest]
#[tokio::test]
async fn test_generate_order_status_report_scopes_terminal_recovery_by_venue_order() {
    let venue_order_id_str = "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12";
    let state = TestServerState::default();
    *state.single_order_response.lock().await = Some(Value::Null);
    *state.trades_response_override.lock().await =
        Some(recovery_trades_response_with_unrelated_contradiction(
            venue_order_id_str,
            "10.0000",
            "0.5000",
        ));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let venue_order_id = VenueOrderId::from(venue_order_id_str);
    let client_order_id = ClientOrderId::from("O-RECOVERY-SCOPED");
    let mut order = make_limit_order(
        client_order_id.as_str(),
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, venue_order_id_str);

    let report = client
        .generate_order_status_report(&GenerateOrderStatusReport {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(instrument_id),
            client_order_id: Some(client_order_id),
            venue_order_id: Some(venue_order_id),
            params: None,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .expect("unrelated order evidence is outside terminal recovery scope")
        .expect("target order should recover from its confirmed trade");

    assert_eq!(report.order_status, OrderStatus::Filled);
    assert_eq!(report.filled_qty, Quantity::from("10.0000"));
}

#[rstest]
#[tokio::test]
async fn test_generate_order_status_report_recovers_canceled_with_partial_fill(
    #[values(ReportMode::Inline, ReportMode::Worker)] mode: ReportMode,
) {
    // Recovered fills fall short of cached quantity by more than dust:
    // surface Canceled with the partial filled_qty preserved.
    let venue_order_id_str = "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12";
    let state = TestServerState::default();
    *state.single_order_response.lock().await = Some(Value::Null);
    *state.trades_response_override.lock().await = Some(recovery_trades_response(
        venue_order_id_str,
        "5.0000",
        "0.5000",
    ));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let venue_order_id = VenueOrderId::from(venue_order_id_str);
    let client_order_id = ClientOrderId::from("O-RECOVERY-PARTIAL");
    let mut order = OrderAny::Limit(LimitOrder::new(
        TraderId::from("TESTER-001"),
        StrategyId::from("S-001"),
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Quantity::new(10.0, 4),
        Price::from("0.5400"),
        TimeInForce::Gtc,
        None,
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
        UUID4::new(),
        UnixNanos::default(),
    ));
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, venue_order_id_str);

    let cmd = GenerateOrderStatusReport {
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        instrument_id: Some(instrument_id),
        client_order_id: Some(client_order_id),
        venue_order_id: Some(venue_order_id),
        params: None,
        correlation_id: None,
        causation_id: None,
    };

    let before = get_atomic_clock_realtime().get_time_ns();
    let report = mode
        .order_status_report(&client, &cmd)
        .await
        .unwrap()
        .expect("recovery should produce a report");

    let after = get_atomic_clock_realtime().get_time_ns();
    let match_time = UnixNanos::from(1_704_067_200_000_000_000);

    assert_eq!(report.account_id, client.account_id());
    assert_eq!(report.instrument_id, instrument_id);
    assert_eq!(report.client_order_id, Some(client_order_id));
    assert_eq!(report.venue_order_id, venue_order_id);
    assert_eq!(report.order_side, Some(OrderSide::Buy));
    assert_eq!(report.order_type, OrderType::Limit);
    assert_eq!(report.time_in_force, TimeInForce::Gtc);
    assert_eq!(report.order_status, OrderStatus::Canceled);
    assert_eq!(report.filled_qty, Quantity::new(5.0, 4));
    assert_eq!(report.quantity, Quantity::new(10.0, 4));
    assert_eq!(report.price, Some(Price::from("0.5400")));
    assert_eq!(report.avg_px, Some(dec!(0.5)));
    assert!(report.cancel_reason.is_none());
    assert_eq!(report.ts_accepted, match_time);
    assert_eq!(report.ts_last, match_time);
    assert!((before..=after).contains(&report.ts_init));
}

#[rstest]
#[tokio::test]
async fn test_generate_order_status_report_resolves_via_venue_order_id_index(
    #[values(ReportMode::Inline, ReportMode::Worker)] mode: ReportMode,
) {
    // Command supplies only `venue_order_id`; recovery must look up the
    // cached order through the cache's venue->client index instead of
    // synthesizing an external order or returning None.
    let venue_order_id_str = "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12";
    let state = TestServerState::default();
    *state.single_order_response.lock().await = Some(Value::Null);
    *state.trades_response_override.lock().await = Some(recovery_trades_response(
        venue_order_id_str,
        "10.0000",
        "0.5000",
    ));
    let addr = start_mock_server(state).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);

    let venue_order_id = VenueOrderId::from(venue_order_id_str);
    let client_order_id = ClientOrderId::from("O-RECOVERY-VENUE-ONLY");
    let mut order = OrderAny::Limit(LimitOrder::new(
        TraderId::from("TESTER-001"),
        StrategyId::from("S-001"),
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Quantity::new(10.0, 4),
        Price::from("0.5000"),
        TimeInForce::Gtc,
        None,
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
        UUID4::new(),
        UnixNanos::default(),
    ));
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, venue_order_id_str);

    let cmd = GenerateOrderStatusReport {
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        instrument_id: Some(instrument_id),
        client_order_id: None,
        venue_order_id: Some(venue_order_id),
        params: None,
        correlation_id: None,
        causation_id: None,
    };

    let report = mode
        .order_status_report(&client, &cmd)
        .await
        .unwrap()
        .expect("recovery should produce a report");

    assert_eq!(report.order_status, OrderStatus::Filled);
    assert_eq!(report.client_order_id, Some(client_order_id));
    assert_eq!(report.quantity, Quantity::new(10.0, 4));
    assert_eq!(report.filled_qty, Quantity::new(10.0, 4));
}

#[rstest]
#[tokio::test]
async fn test_generate_account_state_emits_event() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, _cache) = create_test_execution_client(addr);

    client.start().unwrap();

    let pusd = Currency::pUSD();
    let balances = vec![AccountBalance::new(
        Money::new(1000.0, pusd),
        Money::new(0.0, pusd),
        Money::new(1000.0, pusd),
    )];
    client
        .generate_account_state(balances, vec![], true, UnixNanos::default(), None)
        .unwrap();

    let event = rx.try_recv().unwrap();
    assert!(matches!(event, ExecutionEvent::Account(_)));
}

#[rstest]
#[tokio::test]
async fn test_modify_order_emits_rejection() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);

    client.start().unwrap();
    add_test_account_to_cache(&cache, AccountId::from("POLYMARKET-001"));

    // Add a test order to cache so modify can find it
    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    let client_order_id = ClientOrderId::from("O-001");
    let order = OrderAny::Limit(LimitOrder::new(
        TraderId::from("TESTER-001"),
        StrategyId::from("S-001"),
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Quantity::from("100"),
        Price::from("0.50"),
        TimeInForce::Gtc,
        None,  // expire_time
        false, // post_only
        false, // reduce_only
        false, // quote_quantity
        None,  // display_qty
        None,  // emulation_trigger
        None,  // trigger_instrument_id
        None,  // contingency_type
        None,  // order_list_id
        None,  // linked_order_ids
        None,  // parent_order_id
        None,  // exec_algorithm_id
        None,  // exec_algorithm_params
        None,  // exec_spawn_id
        None,  // tags
        UUID4::new(),
        UnixNanos::default(),
    ));
    cache
        .borrow_mut()
        .add_order(order, None, None, false)
        .unwrap();

    let cmd = ModifyOrder {
        trader_id: TraderId::from("TESTER-001"),
        client_id: Some(*POLYMARKET_CLIENT_ID),
        strategy_id: StrategyId::from("S-001"),
        instrument_id,
        client_order_id,
        venue_order_id: None,
        quantity: Some(Quantity::from("50")),
        price: None,
        trigger_price: None,
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        params: None,
        correlation_id: None,
        causation_id: None,
    };

    client.modify_order(cmd).unwrap();

    let event = rx.try_recv().unwrap();
    match event {
        ExecutionEvent::Order(order_event) => {
            assert!(
                matches!(order_event, OrderEventAny::ModifyDenied(_)),
                "Expected ModifyDenied, was {order_event:?}"
            );
        }
        other => panic!("Expected Order event, was {other:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_modify_order_cancel_replace_uses_final_fills_and_rotates_venue_id(
    #[values("v1", "v2")] version: &str,
) {
    let state = TestServerState::default();
    let old_venue_order_id = "0xmodify-old-partial";
    *state.cancel_response.lock().await = Some(json!({
        "canceled": [old_venue_order_id],
        "not_canceled": {}
    }));
    *state.single_order_response.lock().await = Some(canceled_order_response(
        old_venue_order_id,
        "10.0000",
        "3.0000",
        "0.5000",
    ));
    *state.trades_response_override.lock().await = Some(confirmed_taker_trade_response(
        old_venue_order_id,
        "modify-fill-1",
        "3.0000",
        "0.5000",
    ));
    state
        .order_response_uses_request_hash
        .store(true, Ordering::Release);

    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    configure_market_protocol(&mut client, &cache, &state, instrument_id, version).await;
    let mut order = make_limit_order_at_price_and_quantity(
        "O-MODIFY-PARTIAL",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
        Price::from("0.5000"),
        Quantity::from("10.0000"),
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, old_venue_order_id);
    state
        .open_order_ids
        .lock()
        .await
        .insert(old_venue_order_id.to_string());

    client
        .modify_order(make_modify_cmd(
            "O-MODIFY-PARTIAL",
            instrument_id,
            Some(Quantity::from("12.0000")),
            Some(Price::from("0.6000")),
        ))
        .unwrap();

    let fill = recv_execution_event(&mut rx).await;
    match fill {
        ExecutionEvent::Report(ExecutionReport::Fill(fill)) => {
            assert_eq!(fill.client_order_id, Some(order.client_order_id()));
            assert_eq!(fill.venue_order_id, VenueOrderId::from(old_venue_order_id));
            assert_eq!(fill.last_qty, Quantity::from("3.0000"));
            assert_eq!(fill.last_px, Price::from("0.5000"));
        }
        other => panic!("Expected reconciled fill report, was {other:?}"),
    }

    let updated_event = assert_order_event(recv_execution_event(&mut rx).await, "Updated");

    let OrderEventAny::Updated(updated) = &updated_event else {
        unreachable!("assert_order_event checked the variant")
    };

    let new_venue_order_id = updated.venue_order_id.expect("replacement venue order ID");
    assert_eq!(updated.client_order_id, order.client_order_id());
    assert_ne!(new_venue_order_id, VenueOrderId::from(old_venue_order_id));
    assert_eq!(updated.quantity, Quantity::from("12.0000"));
    assert_eq!(updated.price, Some(Price::from("0.6000")));

    let request = state.last_body.lock().await.clone().expect("order request");
    let signed_order = request.get("order").expect("signed order");
    assert_eq!(
        signed_order.get("makerAmount").and_then(Value::as_str),
        Some("5400000")
    );
    assert_eq!(
        signed_order.get("takerAmount").and_then(Value::as_str),
        Some("9000000")
    );
    assert_eq!(
        *state.open_order_ids.lock().await,
        HashSet::from([new_venue_order_id.to_string()])
    );
    assert_market_trades_query(&state).await;
    assert_no_execution_event(&mut rx).await;

    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    let old_fill = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::from("modify-fill-1")),
        None,
        Some(Price::from("0.5000")),
        Some(Quantity::from("3.0000")),
        Some(LiquiditySide::Taker),
        None,
        None,
        Some(AccountId::from("POLYMARKET-001")),
    );
    cache.borrow_mut().update_order(&old_fill).unwrap();
    order = cache.borrow_mut().update_order(&updated_event).unwrap();
    assert_eq!(order.venue_order_id(), Some(new_venue_order_id));

    *state.cancel_response.lock().await = Some(json!({
        "canceled": [new_venue_order_id.as_str()],
        "not_canceled": {}
    }));
    *state.single_order_response.lock().await = Some(canceled_order_response(
        new_venue_order_id.as_str(),
        "9.0000",
        "2.0000",
        "0.6000",
    ));
    *state.trades_response_override.lock().await = Some(confirmed_taker_trade_response(
        new_venue_order_id.as_str(),
        "modify-fill-2",
        "2.0000",
        "0.6000",
    ));

    client
        .modify_order(make_modify_cmd(
            "O-MODIFY-PARTIAL",
            instrument_id,
            Some(Quantity::from("15.0090")),
            Some(Price::from("0.7000")),
        ))
        .unwrap();

    let fill = recv_execution_event(&mut rx).await;
    match fill {
        ExecutionEvent::Report(ExecutionReport::Fill(fill)) => {
            assert_eq!(fill.client_order_id, Some(order.client_order_id()));
            assert_eq!(fill.venue_order_id, new_venue_order_id);
            assert_eq!(fill.last_qty, Quantity::from("2.0000"));
            assert_eq!(fill.last_px, Price::from("0.6000"));
        }
        other => panic!("Expected reconciled fill report, was {other:?}"),
    }

    let final_updated_event = assert_order_event(recv_execution_event(&mut rx).await, "Updated");

    let OrderEventAny::Updated(updated) = &final_updated_event else {
        unreachable!("assert_order_event checked the variant")
    };

    let final_venue_order_id = updated.venue_order_id.expect("replacement venue order ID");
    assert_ne!(final_venue_order_id, new_venue_order_id);
    assert_eq!(updated.quantity, Quantity::from("15.0000"));
    assert_eq!(updated.price, Some(Price::from("0.7000")));

    let request = state.last_body.lock().await.clone().expect("order request");
    let signed_order = request.get("order").expect("signed order");
    assert_eq!(
        signed_order.get("makerAmount").and_then(Value::as_str),
        Some("7000000")
    );
    assert_eq!(
        signed_order.get("takerAmount").and_then(Value::as_str),
        Some("10000000")
    );
    assert_eq!(
        *state.open_order_ids.lock().await,
        HashSet::from([final_venue_order_id.to_string()])
    );
    assert_no_execution_event(&mut rx).await;

    let replacement_fill = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::from("modify-fill-2")),
        None,
        Some(Price::from("0.6000")),
        Some(Quantity::from("2.0000")),
        Some(LiquiditySide::Taker),
        None,
        None,
        Some(AccountId::from("POLYMARKET-001")),
    );
    cache.borrow_mut().update_order(&replacement_fill).unwrap();
    order = cache
        .borrow_mut()
        .update_order(&final_updated_event)
        .unwrap();
    assert_eq!(order.venue_order_id(), Some(final_venue_order_id));

    let mut current_leg =
        canceled_order_response(final_venue_order_id.as_str(), "10.0000", "1.0000", "0.7000");
    current_leg["status"] = json!("LIVE");
    *state.single_order_response.lock().await = Some(current_leg);
    *state.trades_response_override.lock().await = Some(confirmed_taker_trade_response(
        final_venue_order_id.as_str(),
        "modify-fill-3",
        "1.0000",
        "0.7000",
    ));

    let report = client
        .generate_order_status_report(&GenerateOrderStatusReport {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(instrument_id),
            client_order_id: Some(order.client_order_id()),
            venue_order_id: Some(final_venue_order_id),
            params: None,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .unwrap()
        .expect("current replacement leg should reconcile");

    assert_eq!(report.quantity, Quantity::from("15.0000"));
    assert_eq!(report.filled_qty, Quantity::from("6.0000"));
}

/// A non-reopened `FillVoided` on the order shrinks the cancel-replace size, the same as if that
/// quantity had been filled (2 filled + 1 non-reopened voided sizes the replacement identically
/// to 3 filled, reusing this suite's known-good 12.0000 @ 0.6000 -> 9.0000 numbers). A reopened
/// void does not: the replacement stays sized at 10.0000, the full unfilled remainder, and a
/// target of the 2 filled plus the 1 reopened still leaves a replacement of 1.0000.
#[rstest]
#[case::non_reopened_void_excluded(false, "12.0000", "5400000", "9000000")]
#[case::reopened_void_included(true, "12.0000", "6000000", "10000000")]
#[case::reopened_void_at_filled_plus_voided(true, "3.0000", "600000", "1000000")]
#[tokio::test]
async fn test_modify_order_replacement_size_accounts_for_fill_void(
    #[case] is_reopened: bool,
    #[case] target_quantity: &str,
    #[case] expected_maker_amount: &str,
    #[case] expected_taker_amount: &str,
) {
    let state = TestServerState::default();
    let venue_order_id = "0xmodify-void";
    *state.cancel_response.lock().await = Some(json!({
        "canceled": [venue_order_id],
        "not_canceled": {}
    }));
    *state.single_order_response.lock().await = Some(canceled_order_response(
        venue_order_id,
        "10.0000",
        "2.0000",
        "0.5000",
    ));
    *state.trades_response_override.lock().await = Some(confirmed_taker_trade_response(
        venue_order_id,
        "modify-void-fill-1",
        "2.0000",
        "0.5000",
    ));
    state
        .order_response_uses_request_hash
        .store(true, Ordering::Release);

    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let mut order = make_limit_order_at_price_and_quantity(
        "O-MODIFY-VOID",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
        Price::from("0.5000"),
        Quantity::from("10.0000"),
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, venue_order_id);
    state
        .open_order_ids
        .lock()
        .await
        .insert(venue_order_id.to_string());

    // A fill of 3.0000 with 1.0000 of it voided nets to the same 2.0000 filled_qty as the
    // sibling cancel-replace test's plain 3.0000 fill.
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    let filled_event = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::from("modify-void-fill-1")),
        None,
        Some(Price::from("0.5000")),
        Some(Quantity::from("3.0000")),
        Some(LiquiditySide::Taker),
        None,
        None,
        Some(AccountId::from("POLYMARKET-001")),
    );
    cache.borrow_mut().update_order(&filled_event).unwrap();

    let OrderEventAny::Filled(fill) = &filled_event else {
        unreachable!("TestOrderEventStubs::filled always returns Filled")
    };

    let fill_voided = OrderFillVoidedSpec::builder()
        .trader_id(fill.trader_id)
        .strategy_id(fill.strategy_id)
        .instrument_id(fill.instrument_id)
        .client_order_id(fill.client_order_id)
        .venue_order_id(fill.venue_order_id)
        .account_id(fill.account_id)
        .trade_id(fill.trade_id)
        .voided_qty(Quantity::from("1.0000"))
        .order_side(fill.order_side)
        .order_type(fill.order_type)
        .last_px(fill.last_px)
        .currency(fill.currency)
        .liquidity_side(fill.liquidity_side)
        .maybe_position_id(fill.position_id)
        .is_reopened(is_reopened)
        .build();
    order = cache
        .borrow_mut()
        .update_order(&OrderEventAny::FillVoided(fill_voided))
        .unwrap();
    assert_eq!(order.filled_qty(), Quantity::from("2.0000"));
    assert_eq!(
        order.non_reopened_voided_qty(),
        if is_reopened {
            Quantity::from("0.0000")
        } else {
            Quantity::from("1.0000")
        }
    );

    client
        .modify_order(make_modify_cmd(
            "O-MODIFY-VOID",
            instrument_id,
            Some(Quantity::from(target_quantity)),
            Some(Price::from("0.6000")),
        ))
        .unwrap();

    let fill = recv_execution_event(&mut rx).await;
    match fill {
        ExecutionEvent::Report(ExecutionReport::Fill(fill)) => {
            assert_eq!(fill.client_order_id, Some(order.client_order_id()));
            assert_eq!(fill.venue_order_id, VenueOrderId::from(venue_order_id));
            assert_eq!(fill.last_qty, Quantity::from("2.0000"));
        }
        other => panic!("Expected reconciled fill report, was {other:?}"),
    }

    let updated_event = assert_order_event(recv_execution_event(&mut rx).await, "Updated");

    let OrderEventAny::Updated(updated) = &updated_event else {
        unreachable!("assert_order_event checked the variant")
    };

    assert_eq!(updated.quantity, Quantity::from(target_quantity));

    let request = state.last_body.lock().await.clone().expect("order request");
    let signed_order = request.get("order").expect("signed order");
    assert_eq!(
        signed_order.get("makerAmount").and_then(Value::as_str),
        Some(expected_maker_amount)
    );
    assert_eq!(
        signed_order.get("takerAmount").and_then(Value::as_str),
        Some(expected_taker_amount)
    );
    assert_no_execution_event(&mut rx).await;
}

/// After a non-reopened void and a first modify, a second modify sizes its replacement from the
/// first replacement's venue leg (12.0000 less 2.0000 filled and 1.0000 voided is 9.0000), so it
/// replaces the order rather than rejecting the modify and canceling it.
#[rstest]
#[tokio::test]
async fn test_modify_order_twice_after_fill_void_replaces_order() {
    let state = TestServerState::default();
    let venue_order_id = "0xmodify-twice-void";
    *state.cancel_response.lock().await = Some(json!({
        "canceled": [venue_order_id],
        "not_canceled": {}
    }));
    *state.single_order_response.lock().await = Some(canceled_order_response(
        venue_order_id,
        "10.0000",
        "2.0000",
        "0.5000",
    ));
    *state.trades_response_override.lock().await = Some(confirmed_taker_trade_response(
        venue_order_id,
        "modify-twice-fill-1",
        "2.0000",
        "0.5000",
    ));
    state
        .order_response_uses_request_hash
        .store(true, Ordering::Release);

    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let mut order = make_limit_order_at_price_and_quantity(
        "O-MODIFY-TWICE-VOID",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
        Price::from("0.5000"),
        Quantity::from("10.0000"),
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, venue_order_id);
    state
        .open_order_ids
        .lock()
        .await
        .insert(venue_order_id.to_string());

    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    let filled_event = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::from("modify-twice-fill-1")),
        None,
        Some(Price::from("0.5000")),
        Some(Quantity::from("3.0000")),
        Some(LiquiditySide::Taker),
        None,
        None,
        Some(AccountId::from("POLYMARKET-001")),
    );
    cache.borrow_mut().update_order(&filled_event).unwrap();

    let OrderEventAny::Filled(fill) = &filled_event else {
        unreachable!("TestOrderEventStubs::filled always returns Filled")
    };

    let fill_voided = OrderFillVoidedSpec::builder()
        .trader_id(fill.trader_id)
        .strategy_id(fill.strategy_id)
        .instrument_id(fill.instrument_id)
        .client_order_id(fill.client_order_id)
        .venue_order_id(fill.venue_order_id)
        .account_id(fill.account_id)
        .trade_id(fill.trade_id)
        .voided_qty(Quantity::from("1.0000"))
        .order_side(fill.order_side)
        .order_type(fill.order_type)
        .last_px(fill.last_px)
        .currency(fill.currency)
        .liquidity_side(fill.liquidity_side)
        .maybe_position_id(fill.position_id)
        .build();
    cache
        .borrow_mut()
        .update_order(&OrderEventAny::FillVoided(fill_voided))
        .unwrap();

    client
        .modify_order(make_modify_cmd(
            "O-MODIFY-TWICE-VOID",
            instrument_id,
            Some(Quantity::from("12.0000")),
            Some(Price::from("0.6000")),
        ))
        .unwrap();

    match recv_execution_event(&mut rx).await {
        ExecutionEvent::Report(ExecutionReport::Fill(fill)) => {
            assert_eq!(fill.last_qty, Quantity::from("2.0000"));
        }
        other => panic!("Expected reconciled fill report, was {other:?}"),
    }

    let first_update = assert_order_event(recv_execution_event(&mut rx).await, "Updated");

    let OrderEventAny::Updated(updated) = &first_update else {
        unreachable!("assert_order_event checked the variant")
    };

    assert_eq!(updated.quantity, Quantity::from("12.0000"));
    let replacement_venue_order_id = updated.venue_order_id.expect("replacement venue order ID");
    cache.borrow_mut().update_order(&first_update).unwrap();

    *state.cancel_response.lock().await = Some(json!({
        "canceled": [replacement_venue_order_id.as_str()],
        "not_canceled": {}
    }));
    *state.single_order_response.lock().await = Some(canceled_order_response(
        replacement_venue_order_id.as_str(),
        "9.0000",
        "0.0000",
        "0.6000",
    ));
    *state.trades_response_override.lock().await = Some(json!({"data": [], "next_cursor": "LTE="}));

    client
        .modify_order(make_modify_cmd(
            "O-MODIFY-TWICE-VOID",
            instrument_id,
            Some(Quantity::from("14.0000")),
            None,
        ))
        .unwrap();

    let second_update = assert_order_event(recv_execution_event(&mut rx).await, "Updated");

    let OrderEventAny::Updated(updated) = &second_update else {
        unreachable!("assert_order_event checked the variant")
    };

    assert_eq!(updated.quantity, Quantity::from("14.0000"));
    assert_ne!(updated.venue_order_id, Some(replacement_venue_order_id));

    let request = state.last_body.lock().await.clone().expect("order request");
    let signed_order = request.get("order").expect("signed order");
    assert_eq!(
        signed_order.get("takerAmount").and_then(Value::as_str),
        Some("11000000")
    );
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_modify_order_waits_for_canceled_status_before_replacing() {
    let state = TestServerState::default();
    let old_venue_order_id = "0xmodify-stale-cancel-status";
    *state.cancel_response.lock().await = Some(json!({
        "canceled": [old_venue_order_id],
        "not_canceled": {}
    }));
    let mut accepted_order =
        canceled_order_response(old_venue_order_id, "10.0000", "0.0000", "0.5000");
    accepted_order["status"] = json!("LIVE");
    state.single_order_responses.lock().await.extend([
        accepted_order,
        canceled_order_response(old_venue_order_id, "10.0000", "0.0000", "0.5000"),
    ]);
    *state.trades_response_override.lock().await = Some(json!({"data": [], "next_cursor": "LTE="}));
    state
        .order_response_uses_request_hash
        .store(true, Ordering::Release);

    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client_with_retries(addr, 1);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let mut order = make_limit_order_at_price_and_quantity(
        "O-MODIFY-STALE-CANCEL-STATUS",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
        Price::from("0.5000"),
        Quantity::from("10.0000"),
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, old_venue_order_id);
    let modify_cmd = make_modify_cmd(
        "O-MODIFY-STALE-CANCEL-STATUS",
        instrument_id,
        Some(Quantity::from("12.0000")),
        None,
    );
    mark_order_pending_update(&cache, &mut order, modify_cmd.command_id);

    client.modify_order(modify_cmd).unwrap();

    let updated = assert_order_event(recv_execution_event(&mut rx).await, "Updated");

    let OrderEventAny::Updated(updated) = updated else {
        unreachable!("assert_order_event checked the variant")
    };

    assert_eq!(updated.client_order_id, order.client_order_id());
    assert_ne!(
        updated.venue_order_id,
        Some(VenueOrderId::from(old_venue_order_id))
    );
    assert_eq!(updated.quantity, Quantity::from("12.0000"));
    assert_eq!(state.single_order_get_count.load(Ordering::Acquire), 2);
    assert_eq!(*state.order_post_count.lock().await, 1);
    assert_no_execution_event(&mut rx).await;
}

enum CancelStatusReply {
    Missing,
    Live,
    WrongOrder,
    HttpError,
}

#[rstest]
#[case::missing(
    CancelStatusReply::Missing,
    2,
    "Canceled order is unavailable for final fill reconciliation"
)]
#[case::nonterminal(
    CancelStatusReply::Live,
    2,
    "Canceled order reconciliation returned Accepted; replacement not submitted"
)]
#[case::wrong_order(
    CancelStatusReply::WrongOrder,
    1,
    "Canceled order reconciliation failed: provider venue order 0xwrong-order does not match requested venue order 0xmodify-unverified-cancel"
)]
#[case::lookup_error(
    CancelStatusReply::HttpError,
    1,
    "Failed to reconcile canceled order: Failed to fetch order status: HTTP error 400: order lookup failed"
)]
#[tokio::test]
async fn test_modify_order_rejects_unverified_terminal_status(
    #[case] reply: CancelStatusReply,
    #[case] expected_lookups: usize,
    #[case] expected_reason: &str,
) {
    let state = TestServerState::default();
    state.single_order_request_gate.enable();
    let old_venue_order_id = "0xmodify-unverified-cancel";
    *state.cancel_response.lock().await = Some(json!({
        "canceled": [old_venue_order_id],
        "not_canceled": {}
    }));

    let response = match reply {
        CancelStatusReply::Missing => Value::Null,
        CancelStatusReply::Live => {
            let mut order =
                canceled_order_response(old_venue_order_id, "10.0000", "0.0000", "0.5000");
            order["status"] = json!("LIVE");
            order
        }
        CancelStatusReply::WrongOrder => {
            canceled_order_response("0xwrong-order", "10.0000", "0.0000", "0.5000")
        }
        CancelStatusReply::HttpError => {
            state
                .single_order_response_statuses
                .lock()
                .await
                .push_back(StatusCode::BAD_REQUEST);
            Value::Null
        }
    };

    *state.single_order_response.lock().await = Some(response);

    let addr = start_mock_server(state.clone()).await;
    let mut config = create_test_exec_config_with_retries(addr, 1);
    config.http_timeout_secs = 30;
    let (mut client, mut rx, cache) = create_test_execution_client_from_config(config);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let quantity = Quantity::from("10.0000");
    let mut order = make_limit_order_at_price_and_quantity(
        "O-MODIFY-UNVERIFIED-CANCEL",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
        Price::from("0.5000"),
        quantity,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, old_venue_order_id);

    let venue_order_id = Some(VenueOrderId::from(old_venue_order_id));
    let modify_cmd = make_modify_cmd(
        "O-MODIFY-UNVERIFIED-CANCEL",
        instrument_id,
        Some(Quantity::from("12.0000")),
        None,
    );
    let cause = modify_cmd.command_id;
    mark_order_pending_update(&cache, &mut order, cause);

    client.modify_order(modify_cmd).unwrap();

    let status_path = format!("/data/order/{old_venue_order_id}");

    for lookup in 1..=expected_lookups {
        wait_until_async(
            || async { state.single_order_request_gate.started() == lookup },
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(*state.last_path.lock().await, status_path);
        state.single_order_request_gate.release();
    }

    let rejected = assert_order_event(recv_execution_event(&mut rx).await, "ModifyRejected");

    let OrderEventAny::ModifyRejected(event) = &rejected else {
        unreachable!("assert_order_event checked the variant");
    };

    assert_eq!(event.client_order_id, order.client_order_id());
    assert_eq!(event.instrument_id, instrument_id);
    assert_eq!(event.venue_order_id, venue_order_id);
    assert_eq!(event.causation_id, Some(cause));
    assert_eq!(event.reason.as_str(), expected_reason);
    cache.borrow_mut().update_order(&rejected).unwrap();

    let canceled = assert_order_event(recv_execution_event(&mut rx).await, "Canceled");
    let order = cache.borrow_mut().update_order(&canceled).unwrap();

    assert_eq!(order.status(), OrderStatus::Canceled);
    assert_eq!(order.venue_order_id(), venue_order_id);
    assert_eq!(order.quantity(), quantity);
    assert_eq!(order.filled_qty(), Quantity::from("0.0000"));
    assert_eq!(*state.cancel_delete_count.lock().await, 1);
    assert_eq!(
        *state.last_body.lock().await,
        Some(json!({"orderID": old_venue_order_id}))
    );
    assert_eq!(
        state.single_order_get_count.load(Ordering::Acquire),
        expected_lookups
    );
    assert_eq!(*state.order_post_count.lock().await, 0);
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_cancel_order_before_replacement_preserves_pending_cancel_through_modify_rejection() {
    let state = TestServerState::default();
    let old_venue_order_id = "0xmodify-cancel-before-replacement";
    *state.cancel_response.lock().await = Some(json!({
        "canceled": [old_venue_order_id],
        "not_canceled": {}
    }));
    let mut accepted_order =
        canceled_order_response(old_venue_order_id, "10.0000", "0.0000", "0.5000");
    accepted_order["status"] = json!("LIVE");
    let mut order_responses = vec![accepted_order; 50];
    order_responses.push(canceled_order_response(
        old_venue_order_id,
        "10.0000",
        "0.0000",
        "0.5000",
    ));
    state
        .single_order_responses
        .lock()
        .await
        .extend(order_responses);
    *state.trades_response_override.lock().await = Some(json!({"data": [], "next_cursor": "LTE="}));

    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client_with_retries(addr, 50);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let mut order = make_limit_order_at_price_and_quantity(
        "O-CANCEL-BEFORE-REPLACEMENT",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
        Price::from("0.5000"),
        Quantity::from("10.0000"),
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, old_venue_order_id);
    let modify_cmd = make_modify_cmd(
        "O-CANCEL-BEFORE-REPLACEMENT",
        instrument_id,
        Some(Quantity::from("12.0000")),
        None,
    );
    mark_order_pending_update(&cache, &mut order, modify_cmd.command_id);

    client.modify_order(modify_cmd).unwrap();
    wait_until_async(
        || {
            let state = state.clone();
            async move { state.single_order_get_count.load(Ordering::Acquire) > 0 }
        },
        Duration::from_secs(5),
    )
    .await;

    let pending_cancel = OrderPendingCancel::new(
        order.trader_id(),
        order.strategy_id(),
        instrument_id,
        order.client_order_id(),
        order.account_id(),
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        false,
        order.venue_order_id(),
        None,
    );

    order = cache
        .borrow_mut()
        .update_order(&OrderEventAny::PendingCancel(pending_cancel))
        .unwrap();
    assert_eq!(order.status(), OrderStatus::PendingCancel);
    client
        .cancel_order(make_cancel_cmd(
            "O-CANCEL-BEFORE-REPLACEMENT",
            instrument_id,
        ))
        .unwrap();

    let rejected = assert_order_event(recv_execution_event(&mut rx).await, "ModifyRejected");
    assert_eq!(
        order_event_reason(&rejected),
        "Modification superseded by cancellation"
    );
    order = cache.borrow_mut().update_order(&rejected).unwrap();
    assert_eq!(order.status(), OrderStatus::PendingCancel);

    let canceled = assert_order_event(recv_execution_event(&mut rx).await, "Canceled");
    order = cache.borrow_mut().update_order(&canceled).unwrap();

    assert_eq!(order.status(), OrderStatus::Canceled);
    assert_eq!(
        order.venue_order_id(),
        Some(VenueOrderId::from(old_venue_order_id))
    );
    assert_eq!(*state.cancel_delete_count.lock().await, 1);
    assert_eq!(*state.order_post_count.lock().await, 0);
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_modify_order_definitive_cancel_failure_does_not_submit_replacement() {
    let state = TestServerState::default();
    let old_venue_order_id = "0xmodify-cancel-rejected";
    *state.cancel_response.lock().await = Some(json!({
        "canceled": [],
        "not_canceled": {(old_venue_order_id): "order is not cancelable"}
    }));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let mut order = make_limit_order_at_price_and_quantity(
        "O-MODIFY-CANCEL-REJECTED",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
        Price::from("0.5000"),
        Quantity::from("10.0000"),
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, old_venue_order_id);
    let modify_cmd = make_modify_cmd(
        "O-MODIFY-CANCEL-REJECTED",
        instrument_id,
        Some(Quantity::from("12.0000")),
        None,
    );
    mark_order_pending_update(&cache, &mut order, modify_cmd.command_id);
    state
        .open_order_ids
        .lock()
        .await
        .insert(old_venue_order_id.to_string());

    client.modify_order(modify_cmd).unwrap();

    let rejected = assert_order_event(recv_execution_event(&mut rx).await, "ModifyRejected");
    assert!(order_event_reason(&rejected).contains("Cancel not confirmed"));
    order = cache.borrow_mut().update_order(&rejected).unwrap();

    assert_eq!(order.status(), OrderStatus::Accepted);
    assert_eq!(
        order.venue_order_id(),
        Some(VenueOrderId::from(old_venue_order_id))
    );
    assert_eq!(order.quantity(), Quantity::from("10.0000"));
    assert_eq!(order.price(), Some(Price::from("0.5000")));
    assert_eq!(*state.order_post_count.lock().await, 0);
    assert_eq!(state.single_order_get_count.load(Ordering::Acquire), 0);
    assert_eq!(
        *state.open_order_ids.lock().await,
        HashSet::from([old_venue_order_id.to_string()])
    );
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_modify_order_ambiguous_cancel_failure_does_not_submit_replacement() {
    let state = TestServerState::default();
    *state.cancel_response_status.lock().await = StatusCode::INTERNAL_SERVER_ERROR;
    *state.cancel_response.lock().await = Some(json!({"error": "cancel uncertain"}));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let mut order = make_limit_order_at_price_and_quantity(
        "O-MODIFY-CANCEL-UNKNOWN",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
        Price::from("0.5000"),
        Quantity::from("10.0000"),
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, "0xmodify-cancel-unknown");
    let modify_cmd = make_modify_cmd(
        "O-MODIFY-CANCEL-UNKNOWN",
        instrument_id,
        Some(Quantity::from("12.0000")),
        None,
    );
    mark_order_pending_update(&cache, &mut order, modify_cmd.command_id);

    client.modify_order(modify_cmd).unwrap();

    wait_until_async(
        || async { *state.cancel_delete_count.lock().await == 1 },
        Duration::from_secs(5),
    )
    .await;
    assert_no_execution_event(&mut rx).await;
    assert_eq!(
        cache
            .borrow()
            .order(&order.client_order_id())
            .unwrap()
            .status(),
        OrderStatus::PendingUpdate
    );
    let mut response = load_json("http_open_order.json");
    response["id"] = json!("0xmodify-cancel-unknown");
    response["original_size"] = json!("10.0000");
    response["size_matched"] = json!("0.0000");
    response["status"] = json!("CANCELED");
    *state.single_order_response.lock().await = Some(response);

    let report = client
        .generate_order_status_report(&GenerateOrderStatusReport {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(instrument_id),
            client_order_id: Some(order.client_order_id()),
            venue_order_id: order.venue_order_id(),
            params: None,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .unwrap()
        .expect("an uncertain cancel must remain visible to reconciliation");

    assert_eq!(report.order_status, OrderStatus::Canceled);
    assert_eq!(report.client_order_id, Some(order.client_order_id()));
    assert_eq!(*state.order_post_count.lock().await, 0);
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_modify_order_rejected_while_cancel_is_in_flight() {
    let state = TestServerState::default();
    let old_venue_order_id = "0xmodify-cancel-in-flight";
    *state.cancel_response.lock().await = Some(json!({
        "canceled": [old_venue_order_id],
        "not_canceled": {}
    }));
    state.cancel_request_gate.enable();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let mut order = make_limit_order_at_price_and_quantity(
        "O-MODIFY-CANCEL-IN-FLIGHT",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
        Price::from("0.5000"),
        Quantity::from("10.0000"),
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, old_venue_order_id);

    client
        .cancel_order(make_cancel_cmd("O-MODIFY-CANCEL-IN-FLIGHT", instrument_id))
        .unwrap();
    wait_until_async(
        || {
            let gate = state.cancel_request_gate.clone();
            async move { gate.started() == 1 }
        },
        Duration::from_secs(5),
    )
    .await;

    client
        .modify_order(make_modify_cmd(
            "O-MODIFY-CANCEL-IN-FLIGHT",
            instrument_id,
            Some(Quantity::from("12.0000")),
            None,
        ))
        .unwrap();

    let rejected = assert_order_event(recv_execution_event(&mut rx).await, "ModifyDenied");
    assert!(order_event_reason(&rejected).contains("cancellation is already in flight"));
    assert_eq!(*state.cancel_delete_count.lock().await, 1);
    assert_eq!(*state.order_post_count.lock().await, 0);
    state.cancel_request_gate.release();
    assert_untracked_cancels(&mut rx, &["O-MODIFY-CANCEL-IN-FLIGHT"]).await;
}

#[rstest]
#[case::during_submission(true)]
#[case::after_submission(false)]
#[tokio::test]
async fn test_cancel_order_uses_replacement_before_cache_update(#[case] during_submission: bool) {
    let state = TestServerState::default();
    let old_venue_order_id = "0xmodify-cancel-replacement";
    *state.cancel_response.lock().await = Some(json!({
        "canceled": [old_venue_order_id],
        "not_canceled": {}
    }));
    *state.single_order_response.lock().await = Some(canceled_order_response(
        old_venue_order_id,
        "10.0000",
        "0.0000",
        "0.5000",
    ));
    *state.trades_response_override.lock().await = Some(json!({"data": [], "next_cursor": "LTE="}));
    state
        .order_response_uses_request_hash
        .store(true, Ordering::Release);
    state.order_request_gate.enable();

    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let mut order = make_limit_order_at_price_and_quantity(
        "O-CANCEL-DURING-MODIFY",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
        Price::from("0.5000"),
        Quantity::from("10.0000"),
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, old_venue_order_id);
    let modify_cmd = make_modify_cmd(
        "O-CANCEL-DURING-MODIFY",
        instrument_id,
        Some(Quantity::from("12.0000")),
        None,
    );
    mark_order_pending_update(&cache, &mut order, modify_cmd.command_id);

    client.modify_order(modify_cmd).unwrap();
    wait_until_async(
        || {
            let gate = state.order_request_gate.clone();
            async move { gate.started() == 1 }
        },
        Duration::from_secs(5),
    )
    .await;

    let request = state.last_body.lock().await.clone().expect("order request");
    let signed_order: PolymarketOrder =
        serde_json::from_value(request.get("order").cloned().expect("signed order")).unwrap();
    let replacement_venue_order_id = format!("{:#x}", order_hash(&signed_order, false).unwrap());
    *state.cancel_response.lock().await = Some(json!({
        "canceled": [&replacement_venue_order_id],
        "not_canceled": {}
    }));

    let updated = if during_submission {
        None
    } else {
        state.order_request_gate.release();
        Some(assert_order_event(
            recv_execution_event(&mut rx).await,
            "Updated",
        ))
    };

    assert_eq!(
        cache
            .borrow()
            .order(&order.client_order_id())
            .unwrap()
            .venue_order_id(),
        Some(VenueOrderId::from(old_venue_order_id))
    );

    client
        .cancel_order(make_cancel_cmd("O-CANCEL-DURING-MODIFY", instrument_id))
        .unwrap();

    if during_submission {
        assert_no_execution_event(&mut rx).await;
        state.order_request_gate.release();
    }

    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.cancel_delete_count.lock().await == 2 }
        },
        Duration::from_secs(5),
    )
    .await;

    assert_eq!(*state.cancel_delete_count.lock().await, 2);
    assert_eq!(
        state
            .last_body
            .lock()
            .await
            .as_ref()
            .and_then(|body| body.get("orderID"))
            .and_then(Value::as_str),
        Some(replacement_venue_order_id.as_str()),
    );

    let updated = match updated {
        Some(updated) => updated,
        None => assert_order_event(recv_execution_event(&mut rx).await, "Updated"),
    };

    let OrderEventAny::Updated(updated) = updated else {
        unreachable!("assert_order_event checked the variant")
    };

    assert_eq!(
        updated.venue_order_id,
        Some(VenueOrderId::from(replacement_venue_order_id.as_str()))
    );
    assert_eq!(*state.cancel_delete_count.lock().await, 2);
    assert_eq!(*state.order_post_count.lock().await, 1);
    assert!(state.open_order_ids.lock().await.is_empty());
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_modify_order_fill_during_cancel_does_not_submit_replacement() {
    let state = TestServerState::default();
    let old_venue_order_id = "0xmodify-filled-during-cancel";
    *state.cancel_response.lock().await = Some(json!({
        "canceled": [old_venue_order_id],
        "not_canceled": {}
    }));
    let mut filled_order =
        canceled_order_response(old_venue_order_id, "10.0000", "10.0000", "0.5000");
    filled_order["status"] = json!("MATCHED");
    *state.single_order_response.lock().await = Some(filled_order);
    *state.trades_response_override.lock().await = Some(confirmed_taker_trade_response(
        old_venue_order_id,
        "modify-terminal-fill",
        "10.0000",
        "0.5000",
    ));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let mut order = make_limit_order_at_price_and_quantity(
        "O-MODIFY-FILLED-DURING-CANCEL",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
        Price::from("0.5000"),
        Quantity::from("10.0000"),
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, old_venue_order_id);
    state
        .open_order_ids
        .lock()
        .await
        .insert(old_venue_order_id.to_string());

    client
        .modify_order(make_modify_cmd(
            "O-MODIFY-FILLED-DURING-CANCEL",
            instrument_id,
            Some(Quantity::from("12.0000")),
            None,
        ))
        .unwrap();

    match recv_execution_event(&mut rx).await {
        ExecutionEvent::Report(ExecutionReport::Fill(fill)) => {
            assert_eq!(fill.client_order_id, Some(order.client_order_id()));
            assert_eq!(fill.venue_order_id, VenueOrderId::from(old_venue_order_id));
            assert_eq!(fill.last_qty, Quantity::from("10.0000"));
        }
        other => panic!("Expected reconciled fill report, was {other:?}"),
    }

    let rejected = assert_order_event(recv_execution_event(&mut rx).await, "ModifyRejected");
    assert!(order_event_reason(&rejected).contains("filled while cancellation was in flight"));
    assert_eq!(*state.order_post_count.lock().await, 0);
    assert!(state.open_order_ids.lock().await.is_empty());
    assert_no_execution_event(&mut rx).await;
}

// The venue order of 10 fills before the cancel lands, which leaves the modify nothing it can
// replace: less than the 0.01 lot size, nothing, or less than nothing
#[rstest]
#[case::below_lot_size(
    None,
    "9.9950",
    "Polymarket replacement amount 0.0050 shares truncates to zero at 2 decimal places"
)]
#[case::equal(
    Some("6.0000"),
    "6.0000",
    "Modify quantity 6.0000 equals final filled quantity 6.0000 plus non-reopened voided quantity 0.0000"
)]
#[case::below(
    Some("6.0000"),
    "7.0000",
    "Modify quantity 6.0000 is not greater than final filled quantity 7.0000 plus non-reopened voided quantity 0.0000"
)]
#[tokio::test]
async fn test_modify_order_fill_during_cancel_leaving_no_replacement_is_not_submitted(
    #[case] target: Option<&str>,
    #[case] final_filled: &str,
    #[case] expected_reason: &str,
) {
    let state = TestServerState::default();
    let old_venue_order_id = "0xmodify-no-replacement";
    *state.cancel_response.lock().await = Some(json!({
        "canceled": [old_venue_order_id],
        "not_canceled": {}
    }));
    *state.single_order_response.lock().await = Some(canceled_order_response(
        old_venue_order_id,
        "10.0000",
        final_filled,
        "0.5000",
    ));
    *state.trades_response_override.lock().await = Some(confirmed_taker_trade_response(
        old_venue_order_id,
        "modify-late-fill",
        final_filled,
        "0.5000",
    ));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let mut order = make_limit_order_at_price_and_quantity(
        "O-MODIFY-NO-REPLACEMENT",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
        Price::from("0.5000"),
        Quantity::from("10.0000"),
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, old_venue_order_id);
    state
        .open_order_ids
        .lock()
        .await
        .insert(old_venue_order_id.to_string());

    client
        .modify_order(make_modify_cmd(
            "O-MODIFY-NO-REPLACEMENT",
            instrument_id,
            target.map(Quantity::from),
            Some(Price::from("0.6000")),
        ))
        .unwrap();

    match recv_execution_event(&mut rx).await {
        ExecutionEvent::Report(ExecutionReport::Fill(fill)) => {
            assert_eq!(fill.venue_order_id, VenueOrderId::from(old_venue_order_id));
            assert_eq!(fill.last_qty, Quantity::from(final_filled));
        }
        other => panic!("Expected reconciled fill report, was {other:?}"),
    }

    let rejected = assert_order_event(recv_execution_event(&mut rx).await, "ModifyRejected");
    assert_eq!(order_event_reason(&rejected), expected_reason);
    assert_order_event(recv_execution_event(&mut rx).await, "Canceled");
    assert_eq!(*state.order_post_count.lock().await, 0);
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_modify_order_definitive_replacement_failure_closes_canceled_order() {
    let state = TestServerState::default();
    let old_venue_order_id = "0xmodify-replacement-rejected";
    *state.cancel_response.lock().await = Some(json!({
        "canceled": [old_venue_order_id],
        "not_canceled": {}
    }));
    *state.single_order_response.lock().await = Some(canceled_order_response(
        old_venue_order_id,
        "10.0000",
        "0.0000",
        "0.5000",
    ));
    *state.trades_response_override.lock().await = Some(json!({"data": [], "next_cursor": "LTE="}));
    *state.order_response_status.lock().await = StatusCode::BAD_REQUEST;
    *state.order_response.lock().await = Some(json!({"error": "replacement rejected"}));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let mut order = make_limit_order_at_price_and_quantity(
        "O-MODIFY-REPLACEMENT-REJECTED",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
        Price::from("0.5000"),
        Quantity::from("10.0000"),
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, old_venue_order_id);
    let modify_cmd = make_modify_cmd(
        "O-MODIFY-REPLACEMENT-REJECTED",
        instrument_id,
        Some(Quantity::from("12.0000")),
        None,
    );
    mark_order_pending_update(&cache, &mut order, modify_cmd.command_id);
    state
        .open_order_ids
        .lock()
        .await
        .insert(old_venue_order_id.to_string());

    client.modify_order(modify_cmd).unwrap();

    let rejected = assert_order_event(recv_execution_event(&mut rx).await, "ModifyRejected");
    assert_eq!(order_event_reason(&rejected), "replacement rejected");
    order = cache.borrow_mut().update_order(&rejected).unwrap();
    assert_eq!(order.status(), OrderStatus::Accepted);

    let canceled_event = assert_order_event(recv_execution_event(&mut rx).await, "Canceled");

    let OrderEventAny::Canceled(canceled) = &canceled_event else {
        unreachable!("assert_order_event checked the variant")
    };

    order = cache.borrow_mut().update_order(&canceled_event).unwrap();

    assert_eq!(
        canceled.venue_order_id,
        Some(VenueOrderId::from(old_venue_order_id))
    );
    assert_eq!(order.status(), OrderStatus::Canceled);
    assert_eq!(
        order.venue_order_id(),
        Some(VenueOrderId::from(old_venue_order_id))
    );
    assert_eq!(*state.order_post_count.lock().await, 1);
    assert!(state.open_order_ids.lock().await.is_empty());
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_modify_order_ambiguous_replacement_is_recovered_by_order_reconciliation(
    #[values("v1", "v2")] version: &str,
) {
    let state = TestServerState::default();
    let old_venue_order_id = "0xmodify-replacement-unknown";
    *state.cancel_response.lock().await = Some(json!({
        "canceled": [old_venue_order_id],
        "not_canceled": {}
    }));
    *state.single_order_response.lock().await = Some(canceled_order_response(
        old_venue_order_id,
        "10.0000",
        "0.0000",
        "0.5000",
    ));
    *state.trades_response_override.lock().await = Some(json!({"data": [], "next_cursor": "LTE="}));
    *state.order_response_status.lock().await = StatusCode::INTERNAL_SERVER_ERROR;
    state
        .order_response_uses_request_hash
        .store(true, Ordering::Release);
    let addr = start_mock_server(state.clone()).await;
    let mut config = create_test_exec_config(addr);
    config.http_timeout_secs = 1;
    let (mut client, mut rx, cache) = create_test_execution_client_from_config(config);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    configure_market_protocol(&mut client, &cache, &state, instrument_id, version).await;
    let mut order = make_limit_order_at_price_and_quantity(
        "O-MODIFY-REPLACEMENT-UNKNOWN",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
        Price::from("0.5000"),
        Quantity::from("10.0000"),
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, old_venue_order_id);
    let modify_cmd = make_modify_cmd(
        "O-MODIFY-REPLACEMENT-UNKNOWN",
        instrument_id,
        Some(Quantity::from("12.0000")),
        None,
    );
    mark_order_pending_update(&cache, &mut order, modify_cmd.command_id);
    state
        .open_order_ids
        .lock()
        .await
        .insert(old_venue_order_id.to_string());

    client.modify_order(modify_cmd).unwrap();

    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.order_post_count.lock().await == 1 }
        },
        Duration::from_secs(5),
    )
    .await;

    let open_order_ids = state.open_order_ids.lock().await.clone();
    assert_eq!(open_order_ids.len(), 1);
    assert!(!open_order_ids.contains(old_venue_order_id));
    let replacement_venue_order_id = open_order_ids.into_iter().next().unwrap();
    *state.cancel_response.lock().await = Some(json!({
        "canceled": [&replacement_venue_order_id],
        "not_canceled": {}
    }));
    client
        .cancel_order(make_cancel_cmd(
            "O-MODIFY-REPLACEMENT-UNKNOWN",
            instrument_id,
        ))
        .unwrap();
    client
        .cancel_order(make_cancel_cmd(
            "O-MODIFY-REPLACEMENT-UNKNOWN",
            instrument_id,
        ))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    assert_no_execution_event(&mut rx).await;
    assert_eq!(order.status(), OrderStatus::PendingUpdate);
    assert_eq!(
        order.venue_order_id(),
        Some(VenueOrderId::from(old_venue_order_id))
    );
    assert_eq!(order.quantity(), Quantity::from("10.0000"));
    assert_no_execution_event(&mut rx).await;

    let old_leg = canceled_order_response(old_venue_order_id, "10.0000", "0.0000", "0.5000");
    let mut replacement =
        canceled_order_response(&replacement_venue_order_id, "12.0000", "0.0000", "0.5000");
    replacement["status"] = json!("LIVE");
    *state.orders_response_override.lock().await = Some(json!({
        "data": [old_leg, replacement],
        "next_cursor": "LTE=",
    }));

    let reports = client
        .generate_order_status_reports(&GenerateOrderStatusReports {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            open_only: false,
            instrument_id: Some(instrument_id),
            start: None,
            end: None,
            params: None,
            log_receipt_level: LogLevel::Info,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .unwrap();

    let updated_event = assert_order_event(recv_execution_event(&mut rx).await, "Updated");

    let OrderEventAny::Updated(updated) = &updated_event else {
        unreachable!("assert_order_event checked the variant")
    };

    assert_eq!(updated.client_order_id, order.client_order_id());
    assert_eq!(
        updated.venue_order_id,
        Some(VenueOrderId::from(replacement_venue_order_id.as_str()))
    );
    assert_eq!(updated.quantity, Quantity::from("12.0000"));
    assert_eq!(reports.len(), 1);
    assert_eq!(
        reports[0].venue_order_id,
        VenueOrderId::from(replacement_venue_order_id.as_str())
    );
    assert_eq!(reports[0].client_order_id, Some(order.client_order_id()));
    assert_eq!(reports[0].quantity, Quantity::from("12.0000"));
    assert_eq!(reports[0].filled_qty, Quantity::from("0.0000"));
    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.cancel_delete_count.lock().await == 2 }
        },
        Duration::from_secs(5),
    )
    .await;

    assert_eq!(
        state
            .last_body
            .lock()
            .await
            .as_ref()
            .and_then(|body| body.get("orderID"))
            .and_then(Value::as_str),
        Some(replacement_venue_order_id.as_str()),
    );
    assert!(state.open_order_ids.lock().await.is_empty());
    assert_no_execution_event(&mut rx).await;
}

/// A non-reopened void on the first venue order stays out of both the promoted replacement's
/// filled quantity and the venue-leg quantity later reports expect (3 filled + 1 voided of 12
/// leaves the replacement 8), also when the replacement has a confirmed fill of its own.
#[rstest]
#[case::replacement_unfilled("0.0000", "3.0000")]
#[case::replacement_filled("2.0000", "5.0000")]
#[tokio::test]
async fn test_modify_order_ambiguous_replacement_after_fill_void_reconciles_leg(
    #[case] replacement_filled: &str,
    #[case] expected_filled: &str,
) {
    let state = TestServerState::default();
    let old_venue_order_id = "0xmodify-replacement-void";
    *state.cancel_response.lock().await = Some(json!({
        "canceled": [old_venue_order_id],
        "not_canceled": {}
    }));
    *state.single_order_response.lock().await = Some(canceled_order_response(
        old_venue_order_id,
        "10.0000",
        "3.0000",
        "0.5000",
    ));
    *state.trades_response_override.lock().await = Some(confirmed_taker_trade_response(
        old_venue_order_id,
        "modify-void-kept",
        "3.0000",
        "0.5000",
    ));
    *state.order_response_status.lock().await = StatusCode::INTERNAL_SERVER_ERROR;
    state
        .order_response_uses_request_hash
        .store(true, Ordering::Release);
    let addr = start_mock_server(state.clone()).await;
    let mut config = create_test_exec_config(addr);
    config.http_timeout_secs = 1;
    let (mut client, mut rx, cache) = create_test_execution_client_from_config(config);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let mut order = make_limit_order_at_price_and_quantity(
        "O-MODIFY-REPLACEMENT-VOID",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
        Price::from("0.5000"),
        Quantity::from("10.0000"),
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, old_venue_order_id);
    state
        .open_order_ids
        .lock()
        .await
        .insert(old_venue_order_id.to_string());

    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();

    for (trade_id, quantity) in [
        ("modify-void-kept", "3.0000"),
        ("modify-void-failed", "1.0000"),
    ] {
        let filled = TestOrderEventStubs::filled(
            &order,
            &instrument,
            Some(TradeId::from(trade_id)),
            None,
            Some(Price::from("0.5000")),
            Some(Quantity::from(quantity)),
            Some(LiquiditySide::Taker),
            None,
            None,
            Some(AccountId::from("POLYMARKET-001")),
        );
        order = cache.borrow_mut().update_order(&filled).unwrap();
    }

    let Some(OrderEventAny::Filled(fill)) = order.events().last().copied() else {
        panic!("expected the failed trade's fill");
    };

    let fill_voided = OrderFillVoidedSpec::builder()
        .trader_id(fill.trader_id)
        .strategy_id(fill.strategy_id)
        .instrument_id(fill.instrument_id)
        .client_order_id(fill.client_order_id)
        .venue_order_id(fill.venue_order_id)
        .account_id(fill.account_id)
        .trade_id(fill.trade_id)
        .voided_qty(fill.last_qty)
        .order_side(fill.order_side)
        .order_type(fill.order_type)
        .last_px(fill.last_px)
        .currency(fill.currency)
        .liquidity_side(fill.liquidity_side)
        .maybe_position_id(fill.position_id)
        .build();
    order = cache
        .borrow_mut()
        .update_order(&OrderEventAny::FillVoided(fill_voided))
        .unwrap();
    assert_eq!(order.filled_qty(), Quantity::from("3.0000"));
    assert_eq!(order.non_reopened_voided_qty(), Quantity::from("1.0000"));
    let modify_cmd = make_modify_cmd(
        "O-MODIFY-REPLACEMENT-VOID",
        instrument_id,
        Some(Quantity::from("12.0000")),
        None,
    );
    mark_order_pending_update(&cache, &mut order, modify_cmd.command_id);

    client.modify_order(modify_cmd).unwrap();

    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.order_post_count.lock().await == 1 }
        },
        Duration::from_secs(5),
    )
    .await;

    let open_order_ids = state.open_order_ids.lock().await.clone();
    assert!(!open_order_ids.contains(old_venue_order_id));
    let replacement_venue_order_id = open_order_ids.into_iter().next().unwrap();
    tokio::time::sleep(Duration::from_millis(1_100)).await;

    match recv_execution_event(&mut rx).await {
        ExecutionEvent::Report(ExecutionReport::Fill(fill)) => {
            assert_eq!(fill.trade_id, TradeId::from("modify-void-kept"));
            assert_eq!(fill.last_qty, Quantity::from("3.0000"));
        }
        other => panic!("Expected reconciled fill report, was {other:?}"),
    }

    assert_no_execution_event(&mut rx).await;

    let old_leg = canceled_order_response(old_venue_order_id, "10.0000", "3.0000", "0.5000");
    let mut replacement = canceled_order_response(
        &replacement_venue_order_id,
        "8.0000",
        replacement_filled,
        "0.5000",
    );
    replacement["status"] = json!("LIVE");
    let mut trades =
        confirmed_taker_trade_response(old_venue_order_id, "modify-void-kept", "3.0000", "0.5000");

    if Quantity::from(replacement_filled).is_positive() {
        let replacement_trade = confirmed_taker_trade_response(
            &replacement_venue_order_id,
            "modify-void-replacement",
            replacement_filled,
            "0.5000",
        );
        trades["data"]
            .as_array_mut()
            .unwrap()
            .push(replacement_trade["data"][0].clone());
    }

    *state.trades_response_override.lock().await = Some(trades);
    *state.orders_response_override.lock().await = Some(json!({
        "data": [old_leg, replacement],
        "next_cursor": "LTE=",
    }));

    let generate = GenerateOrderStatusReports {
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        open_only: false,
        instrument_id: Some(instrument_id),
        start: None,
        end: None,
        params: None,
        log_receipt_level: LogLevel::Info,
        correlation_id: None,
        causation_id: None,
    };

    let reports = client
        .generate_order_status_reports(&generate)
        .await
        .unwrap();

    let updated_event = assert_order_event(recv_execution_event(&mut rx).await, "Updated");

    let OrderEventAny::Updated(updated) = &updated_event else {
        unreachable!("assert_order_event checked the variant")
    };

    assert_eq!(updated.quantity, Quantity::from("12.0000"));
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].quantity, Quantity::from("12.0000"));
    assert_eq!(reports[0].filled_qty, Quantity::from(expected_filled));
    assert_no_execution_event(&mut rx).await;

    // Once the cache holds the replacement, its venue leg is expected to be the 8 submitted
    cache.borrow_mut().update_order(&updated_event).unwrap();
    let reports = client
        .generate_order_status_reports(&generate)
        .await
        .unwrap();

    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].quantity, Quantity::from("12.0000"));
    assert_eq!(reports[0].filled_qty, Quantity::from(expected_filled));
}

#[rstest]
#[case::reported(false)]
#[case::recovered(true)]
#[tokio::test]
async fn test_modify_order_suppresses_old_leg_rest_cancel_during_replacement_submission(
    #[case] recover_missing_order: bool,
) {
    let state = TestServerState::default();
    let old_venue_order_id = "0xmodify-rest-cancel";
    *state.cancel_response.lock().await = Some(json!({
        "canceled": [old_venue_order_id],
        "not_canceled": {}
    }));
    *state.single_order_response.lock().await = Some(canceled_order_response(
        old_venue_order_id,
        "10.0000",
        "0.0000",
        "0.5000",
    ));
    *state.trades_response_override.lock().await = Some(json!({"data": [], "next_cursor": "LTE="}));
    state
        .order_response_uses_request_hash
        .store(true, Ordering::Release);
    state.order_request_gate.enable();

    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let mut order = make_limit_order_at_price_and_quantity(
        "O-MODIFY-REST-CANCEL",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
        Price::from("0.5000"),
        Quantity::from("10.0000"),
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, old_venue_order_id);

    client
        .modify_order(make_modify_cmd(
            "O-MODIFY-REST-CANCEL",
            instrument_id,
            Some(Quantity::from("12.0000")),
            None,
        ))
        .unwrap();
    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.order_post_count.lock().await == 1 }
        },
        Duration::from_secs(5),
    )
    .await;

    if recover_missing_order {
        *state.single_order_response.lock().await = Some(Value::Null);
    }

    let generated = client
        .generate_order_status_report(&GenerateOrderStatusReport {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(instrument_id),
            client_order_id: Some(order.client_order_id()),
            venue_order_id: Some(VenueOrderId::from(old_venue_order_id)),
            params: None,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .unwrap();

    client
        .query_order(QueryOrder::new(
            TraderId::from("TESTER-001"),
            Some(*POLYMARKET_CLIENT_ID),
            StrategyId::from("S-001"),
            instrument_id,
            order.client_order_id(),
            Some(VenueOrderId::from(old_venue_order_id)),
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
            async move { state.single_order_get_count.load(Ordering::Acquire) == 3 }
        },
        Duration::from_secs(5),
    )
    .await;

    let query_event = tokio::time::timeout(Duration::from_millis(100), rx.recv()).await;

    state.order_request_gate.release();
    let updated = assert_order_event(recv_execution_event(&mut rx).await, "Updated");

    let OrderEventAny::Updated(updated) = updated else {
        unreachable!("assert_order_event checked the variant")
    };

    assert!(
        generated.is_none(),
        "old-leg status generation returned {generated:?}"
    );
    assert!(
        query_event.is_err(),
        "old-leg query emitted {query_event:?}"
    );
    assert_eq!(updated.client_order_id, order.client_order_id());
    assert_ne!(
        updated.venue_order_id,
        Some(VenueOrderId::from(old_venue_order_id))
    );
    assert_eq!(updated.quantity, Quantity::from("12.0000"));
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[case::filled("MATCHED", "12.0000", OrderStatus::Filled)]
#[case::canceled("CANCELED", "0.0000", OrderStatus::Canceled)]
#[tokio::test]
async fn test_modify_order_ambiguous_terminal_replacement_is_recovered_by_order_reconciliation(
    #[case] venue_status: &str,
    #[case] venue_filled: &str,
    #[case] expected_status: OrderStatus,
) {
    let state = TestServerState::default();
    let old_venue_order_id = "0xmodify-terminal-unknown";
    *state.cancel_response.lock().await = Some(json!({
        "canceled": [old_venue_order_id],
        "not_canceled": {}
    }));
    *state.single_order_response.lock().await = Some(canceled_order_response(
        old_venue_order_id,
        "10.0000",
        "0.0000",
        "0.5000",
    ));
    *state.trades_response_override.lock().await = Some(json!({"data": [], "next_cursor": "LTE="}));
    *state.order_response_status.lock().await = StatusCode::INTERNAL_SERVER_ERROR;
    state
        .order_response_uses_request_hash
        .store(true, Ordering::Release);
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let mut order = make_limit_order_at_price_and_quantity(
        "O-MODIFY-TERMINAL-UNKNOWN",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
        Price::from("0.5000"),
        Quantity::from("10.0000"),
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, old_venue_order_id);

    client
        .modify_order(make_modify_cmd(
            "O-MODIFY-TERMINAL-UNKNOWN",
            instrument_id,
            Some(Quantity::from("12.0000")),
            None,
        ))
        .unwrap();
    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.order_post_count.lock().await == 1 }
        },
        Duration::from_secs(5),
    )
    .await;

    let replacement_venue_order_id = state
        .open_order_ids
        .lock()
        .await
        .iter()
        .next()
        .cloned()
        .expect("ambiguous submission should record its signed hash");
    assert_no_execution_event(&mut rx).await;

    let mut replacement = canceled_order_response(
        &replacement_venue_order_id,
        "12.0000",
        venue_filled,
        "0.5000",
    );
    replacement["status"] = json!(venue_status);
    *state.single_order_response.lock().await = Some(replacement);
    *state.orders_response_override.lock().await = Some(json!({
        "data": [],
        "next_cursor": "LTE=",
    }));

    *state.trades_response_override.lock().await = if venue_filled == "0.0000" {
        Some(json!({"data": [], "next_cursor": "LTE="}))
    } else {
        Some(confirmed_taker_trade_response(
            &replacement_venue_order_id,
            "modify-terminal-replacement-fill",
            venue_filled,
            "0.5000",
        ))
    };

    let reports = client
        .generate_order_status_reports(&GenerateOrderStatusReports {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            open_only: true,
            instrument_id: Some(instrument_id),
            start: None,
            end: None,
            params: None,
            log_receipt_level: LogLevel::Info,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .unwrap();

    let updated = assert_order_event(recv_execution_event(&mut rx).await, "Updated");

    let OrderEventAny::Updated(updated) = updated else {
        unreachable!("assert_order_event checked the variant")
    };

    assert_eq!(updated.client_order_id, order.client_order_id());
    assert_eq!(
        updated.venue_order_id,
        Some(VenueOrderId::from(replacement_venue_order_id.as_str()))
    );
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].client_order_id, Some(order.client_order_id()));
    assert_eq!(reports[0].order_status, expected_status);
    assert_eq!(reports[0].quantity, Quantity::from("12.0000"));
    assert_eq!(reports[0].filled_qty, Quantity::from(venue_filled));
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_modify_order_terminal_order_rejected_without_venue_requests() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    let order = make_closed_limit_order("O-MODIFY-CLOSED", instrument_id, OrderSide::Buy);
    cache
        .borrow_mut()
        .add_order(order, None, None, false)
        .unwrap();

    client
        .modify_order(make_modify_cmd(
            "O-MODIFY-CLOSED",
            instrument_id,
            Some(Quantity::from("12")),
            None,
        ))
        .unwrap();

    assert_order_event(recv_execution_event(&mut rx).await, "ModifyDenied");
    assert_eq!(*state.cancel_delete_count.lock().await, 0);
    assert_eq!(*state.order_post_count.lock().await, 0);
    assert_no_execution_event(&mut rx).await;
}

#[derive(Clone, Copy, Debug)]
enum ModifyGuard {
    OrderNotCached,
    NotOpen,
    MarketOrder,
    QuoteQuantity,
    TriggerPrice,
    VenueOrderIdMismatch,
    InstrumentNotCached,
    PriceOffTick,
    GtdExpiryTooSoon,
    QuantityNotAboveFilled,
    QuantityEqualsFilledPlusVoided,
    QuantityBelowFilledPlusVoided,
    ReplacementBelowLotSize,
    NoChange,
}

#[rstest]
#[case::order_not_cached(ModifyGuard::OrderNotCached, "Order not found in cache")]
#[case::not_open(ModifyGuard::NotOpen, "Cannot modify an order that is not open")]
#[case::market_order(
    ModifyGuard::MarketOrder,
    "Polymarket modification requires a Limit order"
)]
#[case::quote_quantity(
    ModifyGuard::QuoteQuantity,
    "Polymarket modification requires a base-denominated order"
)]
#[case::trigger_price(
    ModifyGuard::TriggerPrice,
    "Polymarket Limit orders do not support trigger price modification"
)]
#[case::venue_order_id_mismatch(
    ModifyGuard::VenueOrderIdMismatch,
    "Modify command venue order ID does not match the current order leg"
)]
#[case::instrument_not_cached(ModifyGuard::InstrumentNotCached, "Instrument not found in cache")]
#[case::price_off_tick(
    ModifyGuard::PriceOffTick,
    "VALIDATION_FAILED: Limit order price 0.5050 does not conform to Polymarket tick size 0.01"
)]
#[case::gtd_expiry_too_soon(
    ModifyGuard::GtdExpiryTooSoon,
    "VALIDATION_FAILED: Polymarket GTD expiry must be at least 180 seconds in the future"
)]
#[case::quantity_not_above_filled(
    ModifyGuard::QuantityNotAboveFilled,
    "Modify quantity 5 must be greater than filled quantity 5"
)]
#[case::quantity_equals_filled_plus_voided(
    ModifyGuard::QuantityEqualsFilledPlusVoided,
    "Modify quantity 40.0000 must be greater than filled quantity 30.0000 plus non-reopened voided quantity 10.0000"
)]
#[case::quantity_below_filled_plus_voided(
    ModifyGuard::QuantityBelowFilledPlusVoided,
    "Modify quantity 35.0000 must be greater than filled quantity 30.0000 plus non-reopened voided quantity 10.0000"
)]
#[case::replacement_below_lot_size(
    ModifyGuard::ReplacementBelowLotSize,
    "Polymarket replacement amount 0.0050 shares truncates to zero at 2 decimal places"
)]
#[case::no_change(
    ModifyGuard::NoChange,
    "Modify command does not change price or quantity"
)]
#[tokio::test]
async fn test_modify_order_guard_rejects_without_venue_requests(
    #[case] guard: ModifyGuard,
    #[case] expected_reason: &str,
) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();
    add_test_account_to_cache(&cache, AccountId::from("POLYMARKET-001"));
    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    if !matches!(guard, ModifyGuard::InstrumentNotCached) {
        add_instrument_to_cache_with_tick(&cache, instrument_id, "0.01", 0);
    }

    let client_order_id = "O-MODIFY-GUARD";
    let voided = matches!(
        guard,
        ModifyGuard::QuantityEqualsFilledPlusVoided
            | ModifyGuard::QuantityBelowFilledPlusVoided
            | ModifyGuard::ReplacementBelowLotSize
    );

    let mut order = match guard {
        ModifyGuard::MarketOrder => {
            make_market_order(client_order_id, instrument_id, OrderSide::Buy, true)
        }
        ModifyGuard::QuoteQuantity => make_limit_order(
            client_order_id,
            instrument_id,
            OrderSide::Buy,
            false,
            true,
            false,
            TimeInForce::Gtc,
        ),
        ModifyGuard::GtdExpiryTooSoon => {
            let expire_time = get_atomic_clock_realtime()
                .get_time_ns()
                .saturating_add(DurationNanos::from_secs(10));
            make_gtd_limit_order_expiring_at(
                client_order_id,
                instrument_id,
                OrderSide::Buy,
                expire_time,
            )
        }
        _ => make_limit_order_at_price_and_quantity(
            client_order_id,
            instrument_id,
            OrderSide::Buy,
            false,
            false,
            false,
            TimeInForce::Gtc,
            Price::from("0.5000"),
            Quantity::from(if voided { "100.0000" } else { "10" }),
        ),
    };

    if !matches!(guard, ModifyGuard::OrderNotCached) {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    if !matches!(guard, ModifyGuard::OrderNotCached | ModifyGuard::NotOpen) {
        submit_and_accept_order(&cache, &mut order, "0xmodifyguard");
    }

    let fills: &[(&str, &str)] = match guard {
        ModifyGuard::QuantityNotAboveFilled => &[("T-MODIFY-GUARD", "5")],
        _ if voided => &[("T-MODIFY-KEPT", "30.0000"), ("T-MODIFY-VOIDED", "10.0000")],
        _ => &[],
    };

    for (trade_id, quantity) in fills {
        let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
        let fill = TestOrderEventStubs::filled(
            &order,
            &instrument,
            Some(TradeId::from(*trade_id)),
            None,
            Some(Price::from("0.5000")),
            Some(Quantity::from(*quantity)),
            Some(LiquiditySide::Maker),
            None,
            None,
            Some(AccountId::from("POLYMARKET-001")),
        );
        cache.borrow_mut().update_order(&fill).unwrap();

        // The last fill's trade fails, and its quantity is voided without reopening
        if voided && *trade_id == "T-MODIFY-VOIDED" {
            let OrderEventAny::Filled(fill) = &fill else {
                unreachable!("TestOrderEventStubs::filled always returns Filled")
            };

            let fill_voided = OrderFillVoidedSpec::builder()
                .trader_id(fill.trader_id)
                .strategy_id(fill.strategy_id)
                .instrument_id(fill.instrument_id)
                .client_order_id(fill.client_order_id)
                .venue_order_id(fill.venue_order_id)
                .account_id(fill.account_id)
                .trade_id(fill.trade_id)
                .voided_qty(fill.last_qty)
                .order_side(fill.order_side)
                .order_type(fill.order_type)
                .last_px(fill.last_px)
                .currency(fill.currency)
                .liquidity_side(fill.liquidity_side)
                .maybe_position_id(fill.position_id)
                .build();
            cache
                .borrow_mut()
                .update_order(&OrderEventAny::FillVoided(fill_voided))
                .unwrap();
        }
    }

    let (quantity, price) = match guard {
        ModifyGuard::PriceOffTick => (None, Some(Price::from("0.5050"))),
        ModifyGuard::QuantityNotAboveFilled => (Some(Quantity::from("5")), None),
        ModifyGuard::QuantityEqualsFilledPlusVoided => (Some(Quantity::from("40.0000")), None),
        ModifyGuard::QuantityBelowFilledPlusVoided => (Some(Quantity::from("35.0000")), None),
        ModifyGuard::ReplacementBelowLotSize => (Some(Quantity::from("40.0050")), None),
        ModifyGuard::NoChange => (Some(Quantity::from("10")), None),
        _ => (Some(Quantity::from("12")), None),
    };

    let mut cmd = make_modify_cmd(client_order_id, instrument_id, quantity, price);
    match guard {
        ModifyGuard::TriggerPrice => cmd.trigger_price = Some(Price::from("0.4500")),
        ModifyGuard::VenueOrderIdMismatch => {
            cmd.venue_order_id = Some(VenueOrderId::from("0xotherleg"));
        }
        _ => {}
    }

    client.modify_order(cmd).unwrap();

    let rejected = assert_order_event(recv_execution_event(&mut rx).await, "ModifyDenied");
    assert_eq!(order_event_reason(&rejected), expected_reason);
    assert_eq!(
        rejected.client_order_id(),
        ClientOrderId::from(client_order_id)
    );
    assert_eq!(*state.cancel_delete_count.lock().await, 0);
    assert_eq!(*state.order_post_count.lock().await, 0);
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[case::below_minimum(
    Some(json!("5")),
    ("0.01", TimeInForce::Gtc, "10.0000", "0.5000", Some("7.0000"), "0.6000"),
    "Polymarket replacement amount 3 shares is below the market minimum order size 5"
)]
#[case::non_string_minimum(
    Some(json!(5)),
    ("0.01", TimeInForce::Gtc, "10.0000", "0.5000", None, "0.6000"),
    "Polymarket market minimum order size 5 is not a positive decimal quantity"
)]
#[case::immediate_buy_below_signed_shares(
    Some(json!("5")),
    ("0.001", TimeInForce::Fok, "5.0000", "0.226", None, "0.227"),
    "Polymarket replacement amount 4.97797 shares is below the market minimum order size 5"
)]
#[case::immediate_buy_zero_budget(
    Some(json!("5")),
    ("0.01", TimeInForce::Ioc, "0.0100", "0.0100", None, "0.0200"),
    "Polymarket FAK BUY maker amount 0.0002 pUSD truncates to zero at 2 decimal places"
)]
#[tokio::test]
async fn test_modify_order_market_minimum_rejects_without_cancel(
    #[case] min_order_size: Option<Value>,
    #[case] order: (&str, TimeInForce, &str, &str, Option<&str>, &str),
    #[case] expected_reason: &str,
) {
    let (tick_size, time_in_force, quantity, price, filled, new_price) = order;
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_tick(&cache, instrument_id, tick_size, 4);
    set_min_order_size(&cache, instrument_id, min_order_size);
    let venue_order_id = "0xmodify-min-size";
    let mut order = make_limit_order_at_price_and_quantity(
        "O-MODIFY-MIN-SIZE",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        time_in_force,
        Price::from(price),
        Quantity::from(quantity),
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, venue_order_id);
    if let Some(filled) = filled {
        let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
        let fill = TestOrderEventStubs::filled(
            &order,
            &instrument,
            Some(TradeId::from("T-MODIFY-MIN-SIZE")),
            None,
            Some(Price::from(price)),
            Some(Quantity::from(filled)),
            Some(LiquiditySide::Maker),
            None,
            None,
            Some(AccountId::from("POLYMARKET-001")),
        );
        order = cache.borrow_mut().update_order(&fill).unwrap();
    }

    client
        .modify_order(make_modify_cmd(
            "O-MODIFY-MIN-SIZE",
            instrument_id,
            None,
            Some(Price::from(new_price)),
        ))
        .unwrap();

    let rejected = assert_order_event(recv_execution_event(&mut rx).await, "ModifyDenied");
    assert_eq!(order_event_reason(&rejected), expected_reason);
    assert_eq!(
        cache
            .borrow()
            .order(&order.client_order_id())
            .unwrap()
            .status(),
        order.status()
    );
    assert_eq!(
        cache
            .borrow()
            .order(&order.client_order_id())
            .unwrap()
            .venue_order_id(),
        Some(VenueOrderId::from(venue_order_id))
    );
    assert_eq!(*state.cancel_delete_count.lock().await, 0);
    assert_eq!(*state.order_post_count.lock().await, 0);
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_modify_order_fill_during_cancel_below_market_minimum_is_not_submitted() {
    let state = TestServerState::default();
    let old_venue_order_id = "0xmodify-min-after-cancel";
    *state.cancel_response.lock().await = Some(json!({
        "canceled": [old_venue_order_id],
        "not_canceled": {}
    }));
    *state.single_order_response.lock().await = Some(canceled_order_response(
        old_venue_order_id,
        "10.0000",
        "7.0000",
        "0.5000",
    ));
    *state.trades_response_override.lock().await = Some(confirmed_taker_trade_response(
        old_venue_order_id,
        "modify-min-late-fill",
        "7.0000",
        "0.5000",
    ));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    set_min_order_size(&cache, instrument_id, Some(json!("5")));
    let mut order = make_limit_order_at_price_and_quantity(
        "O-MODIFY-MIN-AFTER-CANCEL",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
        Price::from("0.5000"),
        Quantity::from("10.0000"),
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, old_venue_order_id);
    state
        .open_order_ids
        .lock()
        .await
        .insert(old_venue_order_id.to_string());

    client
        .modify_order(make_modify_cmd(
            "O-MODIFY-MIN-AFTER-CANCEL",
            instrument_id,
            None,
            Some(Price::from("0.6000")),
        ))
        .unwrap();

    match recv_execution_event(&mut rx).await {
        ExecutionEvent::Report(ExecutionReport::Fill(fill)) => {
            assert_eq!(fill.venue_order_id, VenueOrderId::from(old_venue_order_id));
            assert_eq!(fill.last_qty, Quantity::from("7.0000"));
        }
        other => panic!("Expected reconciled fill report, was {other:?}"),
    }

    let rejected = assert_order_event(recv_execution_event(&mut rx).await, "ModifyRejected");
    assert_eq!(
        order_event_reason(&rejected),
        "Polymarket replacement amount 3 shares is below the market minimum order size 5"
    );
    assert_order_event(recv_execution_event(&mut rx).await, "Canceled");
    assert_eq!(*state.cancel_delete_count.lock().await, 1);
    assert_eq!(*state.order_post_count.lock().await, 0);
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_modify_order_at_market_minimum_submits_replacement() {
    let state = TestServerState::default();
    let old_venue_order_id = "0xmodify-at-minimum";
    *state.cancel_response.lock().await = Some(json!({
        "canceled": [old_venue_order_id],
        "not_canceled": {}
    }));
    *state.single_order_response.lock().await = Some(canceled_order_response(
        old_venue_order_id,
        "5.0000",
        "0.0000",
        "0.5000",
    ));
    *state.trades_response_override.lock().await = Some(json!({"data": [], "next_cursor": "LTE="}));
    state
        .order_response_uses_request_hash
        .store(true, Ordering::Release);
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    set_min_order_size(&cache, instrument_id, Some(json!("5")));
    let mut order = make_limit_order_at_price_and_quantity(
        "O-MODIFY-AT-MINIMUM",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
        Price::from("0.5000"),
        Quantity::from("5.0000"),
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, old_venue_order_id);
    state
        .open_order_ids
        .lock()
        .await
        .insert(old_venue_order_id.to_string());

    client
        .modify_order(make_modify_cmd(
            "O-MODIFY-AT-MINIMUM",
            instrument_id,
            None,
            Some(Price::from("0.6000")),
        ))
        .unwrap();

    let updated = assert_order_event(recv_execution_event(&mut rx).await, "Updated");

    let OrderEventAny::Updated(updated) = updated else {
        unreachable!("assert_order_event checked the variant")
    };

    assert_eq!(updated.quantity, Quantity::from("5.0000"));
    assert_eq!(updated.price, Some(Price::from("0.6000")));
    assert_ne!(
        updated.venue_order_id,
        Some(VenueOrderId::from(old_venue_order_id))
    );
    assert_eq!(*state.order_post_count.lock().await, 1);
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_cancel_order_task_admission_failure_clears_pending_state() {
    let state = TestServerState::default();
    state.cancel_request_gate.enable();
    let venue_order_id = "0xcancel-stopped";
    *state.cancel_response.lock().await = Some(json!({
        "canceled": [],
        "not_canceled": {venue_order_id: "order is not cancelable"}
    }));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let mut order = make_limit_order_at_price_and_quantity(
        "O-CANCEL-STOPPED",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
        Price::from("0.5000"),
        Quantity::from("10.0000"),
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, venue_order_id);
    let modify_cmd = make_modify_cmd(
        "O-CANCEL-STOPPED",
        instrument_id,
        Some(Quantity::from("12.0000")),
        None,
    );
    mark_order_pending_update(&cache, &mut order, modify_cmd.command_id);
    client.modify_order(modify_cmd).unwrap();
    client.stop().unwrap();
    for _ in 0..2 {
        client
            .cancel_order(make_cancel_cmd("O-CANCEL-STOPPED", instrument_id))
            .unwrap();
        let rejected = assert_order_event(rx.try_recv().unwrap(), "CancelDenied");
        assert_eq!(rejected.client_order_id(), order.client_order_id());
        assert_eq!(
            rejected.venue_order_id(),
            Some(VenueOrderId::from(venue_order_id))
        );
        assert_eq!(
            order_event_reason(&rejected),
            "Polymarket execution client is shutting down"
        );
    }

    state.cancel_request_gate.release();
    let rejected = assert_order_event(recv_execution_event(&mut rx).await, "ModifyRejected");
    client.disconnect().await.unwrap();

    assert_eq!(rejected.client_order_id(), order.client_order_id());
    assert_eq!(
        rejected.venue_order_id(),
        Some(VenueOrderId::from(venue_order_id))
    );
    assert_eq!(
        order_event_reason(&rejected),
        "Cancel not confirmed; replacement not submitted: order is not cancelable"
    );
    assert_eq!(*state.cancel_delete_count.lock().await, 1);
    assert_eq!(*state.order_post_count.lock().await, 0);
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_modify_order_task_admission_failure_clears_pending_state() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let mut order = make_limit_order_at_price_and_quantity(
        "O-MODIFY-STOPPED",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
        Price::from("0.5000"),
        Quantity::from("10.0000"),
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, "0xmodify-stopped");
    client.stop().unwrap();

    for _ in 0..2 {
        let modify_cmd = make_modify_cmd(
            "O-MODIFY-STOPPED",
            instrument_id,
            Some(Quantity::from("12.0000")),
            None,
        );
        mark_order_pending_update(&cache, &mut order, modify_cmd.command_id);
        client.modify_order(modify_cmd).unwrap();
        let rejected = assert_order_event(recv_execution_event(&mut rx).await, "ModifyDenied");
        assert_eq!(
            order_event_reason(&rejected),
            "Polymarket execution client is shutting down",
        );
        order = cache.borrow_mut().update_order(&rejected).unwrap();
        assert_eq!(order.status(), OrderStatus::Accepted);
        assert_eq!(
            order.venue_order_id(),
            Some(VenueOrderId::from("0xmodify-stopped"))
        );
        assert_eq!(order.quantity(), Quantity::from("10.0000"));
        assert_eq!(order.price(), Some(Price::from("0.5000")));
    }

    assert_eq!(*state.cancel_delete_count.lock().await, 0);
    assert_eq!(*state.order_post_count.lock().await, 0);
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_submit_market_order_denied_buy_without_quote_quantity() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);

    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    let client_order_id = ClientOrderId::from("O-002");
    let order = OrderAny::Market(MarketOrder::new(
        TraderId::from("TESTER-001"),
        StrategyId::from("S-001"),
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Quantity::from("100"),
        TimeInForce::Ioc,
        UUID4::new(),
        UnixNanos::default(),
        false, // reduce_only
        false, // quote_quantity - BUY requires true
        None,  // contingency_type
        None,  // order_list_id
        None,  // linked_order_ids
        None,  // parent_order_id
        None,  // exec_algorithm_id
        None,  // exec_algorithm_params
        None,  // exec_spawn_id
        None,  // tags
    ));

    let init_event = order.init_event().clone();
    cache
        .borrow_mut()
        .add_order(order, None, None, false)
        .unwrap();

    let cmd = SubmitOrder::new(
        TraderId::from("TESTER-001"),
        Some(*POLYMARKET_CLIENT_ID),
        StrategyId::from("S-001"),
        instrument_id,
        client_order_id,
        init_event,
        None, // exec_algorithm_id
        None, // position_id
        None, // params
        UUID4::new(),
        UnixNanos::default(),
        None, // correlation_id
        None, // causation_id
    );

    client.submit_order(cmd).unwrap();

    let event = rx.try_recv().unwrap();
    assert_order_event(event, "Denied");
}

#[rstest]
#[tokio::test]
async fn test_submit_market_order_denied_sell_with_quote_quantity() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);

    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    let client_order_id = ClientOrderId::from("O-MKT-SELL-QQ");
    let order = OrderAny::Market(MarketOrder::new(
        TraderId::from("TESTER-001"),
        StrategyId::from("S-001"),
        instrument_id,
        client_order_id,
        OrderSide::Sell,
        Quantity::from("100"),
        TimeInForce::Ioc,
        UUID4::new(),
        UnixNanos::default(),
        false, // reduce_only
        true,  // quote_quantity - SELL requires false
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    ));

    let init_event = order.init_event().clone();
    cache
        .borrow_mut()
        .add_order(order, None, None, false)
        .unwrap();

    let cmd = SubmitOrder::new(
        TraderId::from("TESTER-001"),
        Some(*POLYMARKET_CLIENT_ID),
        StrategyId::from("S-001"),
        instrument_id,
        client_order_id,
        init_event,
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None, // correlation_id
        None, // causation_id
    );

    client.submit_order(cmd).unwrap();

    let event = rx.try_recv().unwrap();
    let denied = assert_order_event(event, "Denied");
    assert_eq!(order_event_reason(&denied), "UNSUPPORTED_QUOTE_QUANTITY");
}

fn make_market_order(
    client_order_id: &str,
    instrument_id: InstrumentId,
    side: OrderSide,
    quote_quantity: bool,
) -> OrderAny {
    make_market_order_with_time_in_force(
        client_order_id,
        instrument_id,
        side,
        quote_quantity,
        TimeInForce::Ioc,
    )
}

fn make_market_order_with_time_in_force(
    client_order_id: &str,
    instrument_id: InstrumentId,
    side: OrderSide,
    quote_quantity: bool,
    time_in_force: TimeInForce,
) -> OrderAny {
    OrderTestBuilder::new(OrderType::Market)
        .trader_id(TraderId::from("TESTER-001"))
        .strategy_id(StrategyId::from("S-001"))
        .instrument_id(instrument_id)
        .client_order_id(ClientOrderId::from(client_order_id))
        .side(side)
        .quantity(Quantity::new(10.0, 0))
        .time_in_force(time_in_force)
        .quote_quantity(quote_quantity)
        .build()
}

fn make_market_order_with_quantity(
    client_order_id: &str,
    instrument_id: InstrumentId,
    quantity: Quantity,
) -> OrderAny {
    OrderTestBuilder::new(OrderType::Market)
        .trader_id(TraderId::from("TESTER-001"))
        .strategy_id(StrategyId::from("S-001"))
        .instrument_id(instrument_id)
        .client_order_id(ClientOrderId::from(client_order_id))
        .side(OrderSide::Buy)
        .quantity(quantity)
        .time_in_force(TimeInForce::Ioc)
        .quote_quantity(true)
        .build()
}

#[rstest]
#[tokio::test]
async fn test_submit_market_order_denied_unsupported_time_in_force() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    let order = make_market_order_with_time_in_force(
        "O-MKT-GTC",
        instrument_id,
        OrderSide::Sell,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    let cmd = make_submit_cmd(&order, instrument_id);

    client.submit_order(cmd).unwrap();

    let event = rx.try_recv().unwrap();
    assert_order_event(event, "Denied");
    assert_eq!(*state.order_post_count.lock().await, 0);
}

#[rstest]
#[case::ioc(TimeInForce::Ioc, "FAK")]
#[case::fok(TimeInForce::Fok, "FOK")]
#[tokio::test]
async fn test_submit_market_order_posts_order_type_from_time_in_force(
    #[values("v1", "v2")] version: &str,
    #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
    #[case] time_in_force: TimeInForce,
    #[case] expected_order_type: &str,
) {
    let state = TestServerState::default();
    *state.order_response.lock().await = Some(constructed_order_response("live"));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    configure_market_protocol(&mut client, &cache, &state, instrument_id, version).await;

    let order = make_market_order_with_time_in_force(
        "O-MKT-TIF",
        instrument_id,
        side,
        side == OrderSide::Buy,
        time_in_force,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    let cmd = make_submit_cmd(&order, instrument_id);

    client.submit_order(cmd).unwrap();

    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    if side == OrderSide::Buy {
        assert_order_event(recv_execution_event(&mut rx).await, "Updated");
    }

    assert_order_event(recv_execution_event(&mut rx).await, "Accepted");

    let body = state.last_body.lock().await.clone().unwrap();
    let signed: PolymarketOrder = serde_json::from_value(body["order"].clone()).unwrap();
    let context = OrderSigningContext::new(Some(version), false).unwrap();
    let hash = order_hash_with_context(&signed, context).unwrap();
    let signature: alloy_primitives::Signature = signed.signature.expose_secret().parse().unwrap();
    assert_eq!(
        format!(
            "{:#x}",
            signature.recover_address_from_prehash(&hash).unwrap()
        ),
        TEST_SIGNER_ADDRESS,
    );
    assert_eq!(
        body.get("orderType").and_then(Value::as_str),
        Some(expected_order_type),
    );
}

#[rstest]
#[tokio::test]
async fn test_submit_market_order_fak_no_match_rejects_immediately(
    #[values("v1", "v2")] version: &str,
) {
    let state = TestServerState::default();
    *state.order_response.lock().await = Some(json!({
        "success": true,
        "orderID": "0xmarket-fak-rejected",
        "errorMsg": FAK_NO_MATCH_REASON,
    }));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    configure_market_protocol(&mut client, &cache, &state, instrument_id, version).await;
    let order = make_market_order("O-MKT-FAK-NO-MATCH", instrument_id, OrderSide::Buy, true);
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();

    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    assert_order_event(recv_execution_event(&mut rx).await, "Updated");
    let rejected = assert_order_event(recv_execution_event(&mut rx).await, "Rejected");

    assert_eq!(rejected.client_order_id(), order.client_order_id());
    assert_eq!(order_event_reason(&rejected), FAK_NO_MATCH_REASON);
    assert_eq!(state.single_order_get_count.load(Ordering::Acquire), 0);
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_submit_market_order_buy_uses_balance_projection() {
    let state = TestServerState::default();
    *state.balance_response.lock().await = json!({
        "balance": "37506152",
        "allowances": {"exchange": "1000"},
    });
    *state.order_response.lock().await = Some(constructed_order_response("live"));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);

    let order = make_market_order("O-MKT-BUY", instrument_id, OrderSide::Buy, true);
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    let cmd = make_submit_cmd(&order, instrument_id);

    client.submit_order(cmd).unwrap();

    // Market orders: Submitted comes from the async task (after book fetch)
    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_order_event(event, "Submitted");

    // Updated (quote-to-base conversion for BUY quote_quantity orders)
    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_order_event(event, "Updated");

    // Accepted (async, after HTTP post)
    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_order_event(event, "Accepted");
    assert_eq!(
        state.balance_queries.lock().await.as_slice(),
        [std::collections::HashMap::from([
            ("asset_type".to_string(), "COLLATERAL".to_string()),
            ("signature_type".to_string(), "0".to_string()),
        ])]
    );
}

#[rstest]
#[tokio::test]
async fn test_submit_market_order_balance_failure_is_denied_before_submission() {
    let state = TestServerState::default();
    *state.balance_response_status.lock().await = StatusCode::INTERNAL_SERVER_ERROR;
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let order = make_market_order("O-MKT-BALANCE", instrument_id, OrderSide::Buy, true);
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();

    assert_order_event(recv_execution_event(&mut rx).await, "Denied");
    assert_eq!(*state.order_post_count.lock().await, 0);
}

#[rstest]
#[tokio::test]
async fn test_submit_market_order_buy_quote_to_base_conversion() {
    let state = TestServerState::default();
    *state.order_response.lock().await = Some(constructed_order_response("live"));
    // Book with a single ask at 0.50 so crossing price is exactly 0.50
    *state.book_response.lock().await = Some(json!({
        "bids": [{"price": "0.48", "size": "100.00"}],
        "asks": [{"price": "0.50", "size": "100.00"}],
        "tick_size": "0.0001"
    }));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);

    // BUY 10 USDC worth with quote_quantity=true
    let order = make_market_order("O-MKT-QTY", instrument_id, OrderSide::Buy, true);
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    let cmd = make_submit_cmd(&order, instrument_id);

    client.submit_order(cmd).unwrap();

    // Submitted
    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_order_event(event, "Submitted");

    // Updated: quote-to-base conversion
    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    let updated = assert_order_event(event, "Updated");

    // Verify the Updated event has the correct base quantity and is_quote_quantity=false
    if let OrderEventAny::Updated(ref u) = updated {
        // 10 USDC / 0.50 price = 20 shares (instrument has size_precision=0)
        assert_eq!(u.quantity, Quantity::from(20));
        assert!(
            !u.is_quote_quantity,
            "is_quote_quantity should be false after conversion"
        );
    } else {
        panic!("Expected Updated event");
    }

    // Accepted
    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_order_event(event, "Accepted");
}

#[rstest]
#[case::buy(OrderSide::Buy, true, "0.005", "0.5059", "10000000", "19801980")]
#[case::sell(OrderSide::Sell, false, "0.0025", "0.50259", "10000000", "5025000")]
#[tokio::test]
async fn test_submit_market_order_normalizes_crossing_price_before_signing(
    #[case] side: OrderSide,
    #[case] quote_quantity: bool,
    #[case] tick_size: &str,
    #[case] crossing_price: &str,
    #[case] expected_maker_amount: &str,
    #[case] expected_taker_amount: &str,
) {
    let state = TestServerState::default();
    *state.order_response.lock().await = Some(constructed_order_response("live"));
    *state.book_response.lock().await = Some(json!({
        "bids": [{"price": crossing_price, "size": "100.00"}],
        "asks": [{"price": crossing_price, "size": "100.00"}],
        "tick_size": tick_size
    }));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN-NORMALIZE.POLYMARKET");
    add_instrument_to_cache_with_tick(&cache, instrument_id, tick_size, 2);
    let order = make_market_order("O-MKT-NORMALIZE", instrument_id, side, quote_quantity);
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();

    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    if side == OrderSide::Buy {
        assert_order_event(recv_execution_event(&mut rx).await, "Updated");
    }

    assert_order_event(recv_execution_event(&mut rx).await, "Accepted");

    assert_eq!(*state.order_post_count.lock().await, 1);
    let body = state.last_body.lock().await.clone().unwrap();
    let signed_order = body.get("order").unwrap();
    assert_eq!(
        signed_order.get("makerAmount").and_then(Value::as_str),
        Some(expected_maker_amount),
    );
    assert_eq!(
        signed_order.get("takerAmount").and_then(Value::as_str),
        Some(expected_taker_amount),
    );
}

#[rstest]
#[case::buy(OrderSide::Buy, true, "10000000", "19801980")]
#[case::sell(OrderSide::Sell, false, "10000000", "5050000")]
#[tokio::test]
async fn test_submit_market_order_signs_book_tick_not_cached_tick(
    #[case] side: OrderSide,
    #[case] quote_quantity: bool,
    #[case] expected_maker_amount: &str,
    #[case] expected_taker_amount: &str,
) {
    let state = TestServerState::default();
    *state.order_response.lock().await = Some(constructed_order_response("live"));
    *state.book_response.lock().await = Some(json!({
        "bids": [{"price": "0.505", "size": "100.00"}],
        "asks": [{"price": "0.505", "size": "100.00"}],
        "tick_size": "0.001"
    }));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN-STALE-TICK.POLYMARKET");
    add_instrument_to_cache_with_tick(&cache, instrument_id, "0.01", 2);
    let order = make_market_order("O-MKT-STALE-TICK", instrument_id, side, quote_quantity);
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();

    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    if side == OrderSide::Buy {
        assert_order_event(recv_execution_event(&mut rx).await, "Updated");
    }

    assert_order_event(recv_execution_event(&mut rx).await, "Accepted");

    let body = state.last_body.lock().await.clone().unwrap();
    let signed_order = body.get("order").unwrap();
    assert_eq!(
        signed_order.get("makerAmount").and_then(Value::as_str),
        Some(expected_maker_amount),
    );
    assert_eq!(
        signed_order.get("takerAmount").and_then(Value::as_str),
        Some(expected_taker_amount),
    );
}

#[rstest]
#[case::free(None, "9340000", "11675000")]
#[case::reserved(Some(OrderStatus::Accepted), "7470000", "9337500")]
#[case::unsettled(Some(OrderStatus::Filled), "7470000", "9337500")]
#[tokio::test]
async fn test_submit_market_buy_two_price_book_signs_fee_bound(
    #[case] earlier_order_status: Option<OrderStatus>,
    #[case] expected_maker_amount: &str,
    #[case] expected_taker_amount: &str,
) {
    let state = TestServerState::default();
    state.balance_response.lock().await["balance"] = Value::String("10000000".to_string());
    *state.order_response.lock().await = Some(constructed_order_response("live"));
    *state.book_response.lock().await = Some(json!({
        "bids": [{"price": "0.10", "size": "100.00"}],
        "asks": [
            {"price": "0.20", "size": "25.00"},
            {"price": "0.80", "size": "100.00"}
        ],
        "tick_size": "0.01"
    }));
    let addr = start_mock_server(state.clone()).await;
    let registry = SocketReconnectRegistry::default();
    let (mut client, mut rx, cache) = registry.scope(|| create_test_execution_client(addr));
    let account_id = client.account_id();
    add_test_account_to_cache(&cache, account_id);
    let instrument_id = InstrumentId::from("TEST-TOKEN-TWO-PRICE.POLYMARKET");
    add_instrument_to_cache_with_tick_and_taker_fee(&cache, instrument_id, "0.01", 2, dec!(0.07));
    client.start().unwrap();
    client.connect().await.unwrap();
    assert!(matches!(
        recv_execution_event(&mut rx).await,
        ExecutionEvent::Account(_)
    ));

    if let Some(status) = earlier_order_status {
        let limit_order = make_limit_order_at_price_and_quantity(
            "O-LIMIT-2-PUSD",
            instrument_id,
            OrderSide::Buy,
            true,
            false,
            false,
            TimeInForce::Gtc,
            Price::from("0.50"),
            Quantity::from("4"),
        );
        cache
            .borrow_mut()
            .add_order(limit_order.clone(), None, None, false)
            .unwrap();
        let submitted = TestOrderEventStubs::submitted(&limit_order, account_id);
        cache.borrow_mut().update_order(&submitted).unwrap();
        let accepted =
            TestOrderEventStubs::accepted(&limit_order, account_id, VenueOrderId::from("V-LIMIT"));
        let limit_order = cache.borrow_mut().update_order(&accepted).unwrap();
        let topic = msgbus::switchboard::get_event_order_topic(limit_order.strategy_id());
        msgbus::publish_order_event(topic, &accepted);

        if status == OrderStatus::Filled {
            let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
            let filled = TestOrderEventStubs::filled(
                &limit_order,
                &instrument,
                Some(TradeId::from("UNSETTLED-BUY")),
                None,
                Some(Price::from("0.50")),
                Some(Quantity::from("4")),
                Some(LiquiditySide::Maker),
                Some(Money::from("0 pUSD")),
                Some(UnixNanos::from(1_u64)),
                Some(account_id),
            );
            cache.borrow_mut().update_order(&filled).unwrap();
            msgbus::publish_order_event(topic, &filled);
        }
    }

    let order =
        make_market_order_with_quantity("O-MKT-TWO-PRICE", instrument_id, Quantity::from("10"));
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();

    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    assert_order_event(recv_execution_event(&mut rx).await, "Updated");
    assert_order_event(recv_execution_event(&mut rx).await, "Accepted");

    let body = state.last_body.lock().await.clone().unwrap();
    let signed_order = body.get("order").unwrap();
    assert_eq!(
        signed_order.get("makerAmount").and_then(Value::as_str),
        Some(expected_maker_amount),
    );
    assert_eq!(
        signed_order.get("takerAmount").and_then(Value::as_str),
        Some(expected_taker_amount),
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_submit_market_buy_retries_balance_after_account_refresh() {
    let state = TestServerState::default();
    state.balance_response.lock().await["balance"] = json!("10000000");
    *state.order_response.lock().await = Some(constructed_order_response("live"));
    *state.book_response.lock().await = Some(json!({
        "bids": [],
        "asks": [{"price": "0.80", "size": "100.00"}],
        "tick_size": "0.01"
    }));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN-BALANCE-REFRESH.POLYMARKET");
    add_instrument_to_cache_with_tick_and_taker_fee(&cache, instrument_id, "0.01", 2, dec!(0.07));
    let order = make_market_order_with_quantity(
        "O-MKT-BALANCE-REFRESH",
        instrument_id,
        Quantity::from("10"),
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    let gate = &state.balance_response_gate;
    gate.enable();
    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();
    wait_until_async(|| async { gate.started() == 1 }, Duration::from_secs(5)).await;

    state.balance_response.lock().await["balance"] = json!("8000000");
    gate.disable();
    client
        .query_account(QueryAccount::new(
            order.trader_id(),
            Some(*POLYMARKET_CLIENT_ID),
            client.account_id(),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();

    let ExecutionEvent::Account(account) = recv_execution_event(&mut rx).await else {
        panic!("Expected account refresh before releasing the older balance reply");
    };

    gate.release();

    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    assert_order_event(recv_execution_event(&mut rx).await, "Updated");
    assert_order_event(recv_execution_event(&mut rx).await, "Accepted");

    assert_eq!(
        account.balances,
        [AccountBalance::new(
            Money::from("8 pUSD"),
            Money::from("0 pUSD"),
            Money::from("8 pUSD"),
        )]
    );
    let body = state.last_body.lock().await.clone().unwrap();
    let signed_order = body.get("order").unwrap();
    assert_eq!(signed_order["makerAmount"].as_str(), Some("7470000"));
    assert_eq!(signed_order["takerAmount"].as_str(), Some("9337500"));
}

#[rstest]
#[tokio::test]
async fn test_submit_market_buy_uses_normalized_price_for_fee_adjustment() {
    let state = TestServerState::default();
    *state.order_response.lock().await = Some(constructed_order_response("live"));
    *state.book_response.lock().await = Some(json!({
        "bids": [{"price": "0.48", "size": "100.00"}],
        "asks": [{"price": "0.5059", "size": "100.00"}],
        "tick_size": "0.005"
    }));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN-FEE-NORMALIZE.POLYMARKET");
    add_instrument_to_cache_with_tick_and_taker_fee(&cache, instrument_id, "0.005", 2, dec!(0.1));
    let order =
        make_market_order_with_quantity("O-MKT-FEE-NORMALIZE", instrument_id, Quantity::from("40"));
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();

    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    assert_order_event(recv_execution_event(&mut rx).await, "Updated");
    assert_order_event(recv_execution_event(&mut rx).await, "Accepted");

    let body = state.last_body.lock().await.clone().unwrap();
    let signed_order = body.get("order").unwrap();
    assert_eq!(
        signed_order.get("makerAmount").and_then(Value::as_str),
        Some("34090000"),
    );
    assert_eq!(
        signed_order.get("takerAmount").and_then(Value::as_str),
        Some("67504950"),
    );
}

#[rstest]
#[case::buy_below_range(
    OrderSide::Buy,
    true,
    Some("0.005"),
    "0.0049",
    "Derived market price 0.004 outside Polymarket range [0.005, 0.995]"
)]
#[case::sell_above_range(
    OrderSide::Sell,
    false,
    Some("0.0025"),
    "1.0000",
    "market-book price must be in (0, 1)"
)]
#[case::buy_off_half_cent(
    OrderSide::Buy,
    true,
    Some("0.005"),
    "0.5019",
    "Derived market price 0.501 does not conform to Polymarket tick size 0.005"
)]
#[case::sell_off_quarter_cent(
    OrderSide::Sell,
    false,
    Some("0.0025"),
    "0.50129",
    "Derived market price 0.5012 does not conform to Polymarket tick size 0.0025"
)]
#[case::missing_tick(
    OrderSide::Buy,
    true,
    None,
    "0.505",
    "market book is missing tick_size"
)]
#[tokio::test]
async fn test_submit_market_order_denies_invalid_derived_price_before_post(
    #[case] side: OrderSide,
    #[case] quote_quantity: bool,
    #[case] tick_size: Option<&str>,
    #[case] crossing_price: &str,
    #[case] expected_reason: &str,
) {
    let state = TestServerState::default();
    *state.book_response.lock().await = Some(json!({
        "bids": [{"price": crossing_price, "size": "100.00"}],
        "asks": [{"price": crossing_price, "size": "100.00"}],
        "tick_size": tick_size
    }));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN-INVALID-PRICE.POLYMARKET");
    add_instrument_to_cache_with_tick(&cache, instrument_id, tick_size.unwrap_or("0.01"), 2);
    let order = make_market_order("O-MKT-INVALID-PRICE", instrument_id, side, quote_quantity);
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();

    let denied = assert_order_event(recv_execution_event(&mut rx).await, "Denied");
    assert_eq!(
        order_event_reason(&denied),
        OrderDeniedReason::ValidationFailed {
            detail: expected_reason.to_string(),
        }
        .to_string()
    );
    assert_eq!(*state.order_post_count.lock().await, 0);
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_submit_market_buy_quote_to_base_uses_signed_taker_amount() {
    // Regression: a multi-level book walk produces a larger total than the
    // signed taker_amount (which divides at a single crossing price). The
    // OrderUpdated must reflect what the venue can actually fill, i.e. the
    // signed amount, otherwise the order is over-stated for callers and the
    // fill tracker.
    //
    // 10 pUSD BUY into asks [(0.50, 10 shares), (0.99, 100 shares)]:
    //   Book walk: 10 @ 0.50 (5 pUSD) + 5/0.99 = 5.05 @ 0.99 -> 15.05 shares
    //   Signed:    10 / 0.99 = 10.10 shares
    // size_precision=0 truncates: book walk = 15, signed = 10.
    let state = TestServerState::default();
    *state.book_response.lock().await = Some(json!({
        "bids": [{"price": "0.48", "size": "100.00"}],
        "asks": [
            {"price": "0.50", "size": "10.00"},
            {"price": "0.99", "size": "100.00"},
        ],
        "tick_size": "0.0001"
    }));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);

    let order = make_market_order("O-MKT-MULTI", instrument_id, OrderSide::Buy, true);
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    let cmd = make_submit_cmd(&order, instrument_id);

    client.submit_order(cmd).unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_order_event(event, "Submitted");

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    let updated = assert_order_event(event, "Updated");
    if let OrderEventAny::Updated(ref u) = updated {
        // 10 pUSD / 0.99 crossing = 10.10 shares -> 10 at size_precision=0.
        // Book walk would have produced 15 shares; we must emit 10 since
        // that is what the signed order will fill against at the venue.
        assert_eq!(u.quantity, Quantity::from(10));
        assert!(!u.is_quote_quantity);
    } else {
        panic!("Expected Updated event");
    }
}

#[rstest]
#[tokio::test]
async fn test_submit_market_buy_quote_to_base_at_size_precision_two() {
    // Multi-precision regression for the signed-base-qty derivation.
    // size_precision=0 truncates everything to integers, so an off-by-one
    // rounding bug or a wrong precision argument to `from_decimal_dp` would
    // not be observable. Re-running the multi-level walk at size_precision=2
    // exercises decimal places that the integer-precision test cannot reach.
    //
    // 10 pUSD BUY into asks [(0.50, 10 shares), (0.55, 100 shares)]:
    //   Book walk: 10 @ 0.50 (5 pUSD) + 5/0.55 = 9.0909 @ 0.55 -> 19.0909 shares
    //   Signed:    10 / 0.55 = 18.181818 shares (truncated to 18.1818 by builder)
    // At size_precision=2: book walk = 19.09, signed = 18.18.
    let state = TestServerState::default();
    *state.book_response.lock().await = Some(json!({
        "bids": [{"price": "0.48", "size": "100.00"}],
        "asks": [
            {"price": "0.50", "size": "10.00"},
            {"price": "0.55", "size": "100.00"},
        ],
        "tick_size": "0.0001"
    }));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN-PREC2.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 2);

    let order = make_market_order("O-MKT-PREC2", instrument_id, OrderSide::Buy, true);
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    let cmd = make_submit_cmd(&order, instrument_id);

    client.submit_order(cmd).unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_order_event(event, "Submitted");

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    let updated = assert_order_event(event, "Updated");
    if let OrderEventAny::Updated(ref u) = updated {
        // Signed taker_amount = 10/0.55 truncated to (price_prec + lot_scale)=4
        // decimals = 18.1818, then expressed at size_precision=2 -> 18.18.
        assert_eq!(u.quantity, Quantity::from("18.18"));
        assert!(!u.is_quote_quantity);
    } else {
        panic!("Expected Updated event");
    }
}

#[rstest]
#[tokio::test]
async fn test_submit_market_order_sell_does_not_require_collateral_or_update_quantity() {
    let state = TestServerState::default();
    *state.order_response.lock().await = Some(constructed_order_response("live"));
    *state.balance_response_status.lock().await = StatusCode::INTERNAL_SERVER_ERROR;
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);

    // SELL 10 shares with quote_quantity=false (no conversion needed)
    let order = make_market_order("O-MKT-SELL", instrument_id, OrderSide::Sell, false);
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    let cmd = make_submit_cmd(&order, instrument_id);

    client.submit_order(cmd).unwrap();

    // Submitted
    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_order_event(event, "Submitted");

    // Accepted (no Updated event for SELL orders)
    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_order_event(event, "Accepted");
    assert_eq!(*state.order_post_count.lock().await, 1);
    assert!(state.balance_queries.lock().await.is_empty());
}

#[rstest]
#[case::whole_shares(0, Quantity::from("18"))]
#[case::fractional_shares(2, Quantity::from("18.18"))]
#[tokio::test]
async fn test_submit_market_order_http_5xx_submit_outcome_unknown(
    #[case] size_precision: u8,
    #[case] expected_base_qty: Quantity,
) {
    let state = TestServerState::default();
    *state.order_response_status.lock().await = StatusCode::INTERNAL_SERVER_ERROR;
    *state.order_response.lock().await = Some(load_json("http_order_response_error_500.json"));
    *state.book_response.lock().await = Some(json!({
        "bids": [{"price": "0.48", "size": "100.00"}],
        "asks": [
            {"price": "0.50", "size": "10.00"},
            {"price": "0.55", "size": "100.00"},
        ],
        "tick_size": "0.0001"
    }));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, size_precision);

    let order = make_market_order("O-MKT-UNKNOWN", instrument_id, OrderSide::Buy, true);
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    let cmd = make_submit_cmd(&order, instrument_id);

    client.submit_order(cmd).unwrap();

    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    let updated = assert_order_event(recv_execution_event(&mut rx).await, "Updated");

    let OrderEventAny::Updated(updated) = updated else {
        panic!("Expected Updated event");
    };

    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.order_post_count.lock().await == 1 }
        },
        Duration::from_secs(5),
    )
    .await;

    assert_no_execution_event(&mut rx).await;
    assert_eq!(updated.quantity, expected_base_qty);
    assert!(!updated.is_quote_quantity);
}

#[rstest]
#[tokio::test]
async fn test_submit_market_order_ambiguous_retry_then_bad_request_remains_unknown() {
    let state = TestServerState::default();
    *state.order_post_500_remaining.lock().await = 1;
    *state.order_response_status.lock().await = StatusCode::BAD_REQUEST;
    *state.order_response.lock().await = Some(json!({"error": "order already exists"}));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client_with_retries(addr, 1);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let order = make_market_order(
        "O-MKT-RETRY-AMBIGUOUS-THEN-DUPLICATE",
        instrument_id,
        OrderSide::Buy,
        true,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();
    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    assert_order_event(recv_execution_event(&mut rx).await, "Updated");

    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.order_post_count.lock().await == 2 }
        },
        Duration::from_secs(5),
    )
    .await;

    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_submit_market_order_ambiguous_retry_then_fak_no_match_remains_unknown() {
    let state = TestServerState::default();
    *state.order_post_500_remaining.lock().await = 1;
    state
        .order_response_uses_request_hash
        .store(true, Ordering::Release);
    *state.order_response.lock().await = Some(json!({
        "errorMsg": FAK_NO_MATCH_REASON,
        "orderID": DEFAULT_ACCEPTED_ORDER_ID,
        "success": true
    }));

    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client_with_retries(addr, 1);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let order = make_market_order(
        "O-MKT-RETRY-AMBIGUOUS-THEN-NO-MATCH",
        instrument_id,
        OrderSide::Buy,
        true,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();
    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    assert_order_event(recv_execution_event(&mut rx).await, "Updated");

    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.order_post_count.lock().await == 2 }
        },
        Duration::from_secs(5),
    )
    .await;

    assert_no_execution_event(&mut rx).await;

    let body = state.last_body.lock().await.clone().unwrap();
    let signed_order: PolymarketOrder = serde_json::from_value(body["order"].clone()).unwrap();
    let expected_venue_order_id = format!("{:#x}", order_hash(&signed_order, false).unwrap());

    assert_ne!(DEFAULT_ACCEPTED_ORDER_ID, expected_venue_order_id);
    assert_eq!(
        *state.open_order_ids.lock().await,
        HashSet::from([expected_venue_order_id])
    );
}

#[rstest]
#[case::buy(OrderSide::Buy, true)]
#[case::sell(OrderSide::Sell, false)]
#[tokio::test]
async fn test_submit_market_order_denied_empty_book(
    #[case] side: OrderSide,
    #[case] quote_quantity: bool,
) {
    let state = TestServerState::default();
    *state.book_response.lock().await =
        Some(json!({"bids": [], "asks": [], "tick_size": "0.0001"}));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let order = make_market_order("O-MKT-EMPTY", instrument_id, side, quote_quantity);
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();

    let denied = assert_order_event(recv_execution_event(&mut rx).await, "Denied");
    assert_eq!(denied.client_order_id(), order.client_order_id());
    assert_eq!(
        order_event_reason(&denied),
        OrderDeniedReason::ValidationFailed {
            detail: "Market price calculation failed: Empty order book: no liquidity available for market order".to_string(),
        }.to_string()
    );
    assert_eq!(*state.order_post_count.lock().await, 0);
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[case::book_fetch(
    StatusCode::BAD_REQUEST,
    "missing book",
    "Failed to fetch order book: HTTP error 400: missing book"
)]
#[case::book_unavailable(
    StatusCode::SERVICE_UNAVAILABLE,
    "book unavailable",
    "Failed to fetch order book: HTTP error 503: book unavailable"
)]
#[tokio::test]
async fn test_submit_market_order_denied_book_fetch_failure(
    #[case] status: StatusCode,
    #[case] message: &str,
    #[case] expected_detail: &str,
) {
    let state = TestServerState::default();
    *state.book_response_status.lock().await = status;
    *state.book_response.lock().await = Some(json!({"error": message}));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();
    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let order = make_market_order("O-MKT-BOOK-FAILURE", instrument_id, OrderSide::Sell, false);
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();

    let denied = assert_order_event(recv_execution_event(&mut rx).await, "Denied");
    assert_eq!(denied.client_order_id(), order.client_order_id());
    assert_eq!(
        order_event_reason(&denied),
        OrderDeniedReason::ValidationFailed {
            detail: expected_detail.to_string(),
        }
        .to_string()
    );
    assert_eq!(*state.order_post_count.lock().await, 0);
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_submit_market_order_denied_decode_error_is_bounded() {
    let state = TestServerState::default();
    *state.book_response.lock().await = Some(json!({"bids": "x".repeat(1024), "asks": []}));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();
    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let order = make_market_order(
        "O-MKT-DECODE-FAILURE",
        instrument_id,
        OrderSide::Sell,
        false,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();

    let denied = assert_order_event(recv_execution_event(&mut rx).await, "Denied");
    let expected_detail = format!(
        "Failed to fetch order book: serde error: invalid type: string \"{} ... [truncated]",
        "x".repeat(433),
    );
    assert_eq!(denied.client_order_id(), order.client_order_id());
    assert_eq!(
        order_event_reason(&denied),
        OrderDeniedReason::ValidationFailed {
            detail: expected_detail,
        }
        .to_string()
    );
    assert_eq!(*state.order_post_count.lock().await, 0);
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[case::zero_balance(
    "0",
    Quantity::from("10"),
    "market-buy available collateral must be positive"
)]
#[case::sub_cent(
    "100000000",
    Quantity::from("0.009"),
    "market-buy principal 0.009 pUSD truncates to zero at 2 decimal places"
)]
#[tokio::test]
async fn test_submit_market_order_denied_preparation_failure(
    #[case] balance: &str,
    #[case] quantity: Quantity,
    #[case] expected_detail: &str,
) {
    let state = TestServerState::default();
    state.balance_response.lock().await["balance"] = Value::String(balance.to_string());
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();
    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let order = make_market_order_with_quantity("O-MKT-PREPARE-FAILURE", instrument_id, quantity);
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();

    let denied = assert_order_event(recv_execution_event(&mut rx).await, "Denied");
    assert_eq!(denied.client_order_id(), order.client_order_id());
    assert_eq!(
        order_event_reason(&denied),
        OrderDeniedReason::ValidationFailed {
            detail: expected_detail.to_string(),
        }
        .to_string()
    );
    assert_eq!(*state.order_post_count.lock().await, 0);
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_submit_market_order_submitted_before_post_response() {
    let state = TestServerState::default();
    state.order_request_gate.enable();
    *state.order_response.lock().await = Some(constructed_order_response("live"));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();
    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let order = make_market_order("O-MKT-SUBMITTED", instrument_id, OrderSide::Sell, false);
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();

    wait_until_async(
        || async { state.order_request_gate.started() == 1 },
        Duration::from_secs(5),
    )
    .await;
    let submitted = assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    assert_eq!(submitted.client_order_id(), order.client_order_id());
    assert_eq!(*state.order_post_count.lock().await, 1);
    state.order_request_gate.release();
    let accepted = assert_order_event(recv_execution_event(&mut rx).await, "Accepted");
    assert_eq!(accepted.client_order_id(), order.client_order_id());
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_submit_market_order_executes_cancel_deferred_during_post() {
    let state = TestServerState::default();
    *state.book_response.lock().await = Some(json!({
        "bids": [{"price": "0.48", "size": "100.00"}],
        "asks": [{"price": "0.50", "size": "100.00"}],
        "tick_size": "0.0001"
    }));
    *state.order_response.lock().await = Some(constructed_order_response("live"));
    *state.cancel_response.lock().await = Some(json!({
        "canceled": [DEFAULT_ACCEPTED_ORDER_ID],
        "not_canceled": {}
    }));
    state.order_request_gate.enable();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();
    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 2);
    let mut order = make_market_order("O-MKT-DEFERRED-CANCEL", instrument_id, OrderSide::Buy, true);
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();

    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    wait_until_async(
        || async { state.order_request_gate.started() == 1 },
        Duration::from_secs(5),
    )
    .await;
    submit_and_pending_cancel(&cache, &mut order);
    client
        .cancel_order(make_cancel_cmd("O-MKT-DEFERRED-CANCEL", instrument_id))
        .unwrap();
    let before_release = *state.cancel_delete_count.lock().await;
    state.order_request_gate.release();
    let updated = assert_order_event(recv_execution_event(&mut rx).await, "Updated");
    cache.borrow_mut().update_order(&updated).unwrap();
    let accepted = assert_order_event(recv_execution_event(&mut rx).await, "Accepted");
    order = cache.borrow_mut().update_order(&accepted).unwrap();
    wait_until_async(
        || async { *state.cancel_delete_count.lock().await == 1 },
        Duration::from_secs(5),
    )
    .await;

    assert_eq!(before_release, 0);
    assert_eq!(order.status(), OrderStatus::Accepted);
    assert_eq!(order.quantity(), Quantity::from("20.00"));
    assert!(!order.is_quote_quantity());
    assert_eq!(
        order.venue_order_id(),
        Some(VenueOrderId::from(DEFAULT_ACCEPTED_ORDER_ID))
    );
    assert_eq!(*state.order_post_count.lock().await, 1);
    assert_eq!(*state.cancel_delete_count.lock().await, 1);
    assert_eq!(
        state.last_body.lock().await.clone(),
        Some(json!({"orderID": DEFAULT_ACCEPTED_ORDER_ID}))
    );
    assert_no_execution_event(&mut rx).await;
}

// The CLOB rejects a killed FOK with HTTP 400 and a structured body, so the strategy must receive
// the venue's own text without the JSON envelope or the `orderID` that body also carries.
#[rstest]
#[tokio::test]
async fn test_submit_market_order_rejected_reason_carries_venue_error_text() {
    let state = TestServerState::default();
    *state.order_response_status.lock().await = StatusCode::BAD_REQUEST;
    *state.order_response.lock().await = Some(json!({
        "error": "order couldn't be fully filled. FOK orders are fully filled or killed.",
        "orderID": "0x3776d59db9ea1e4bbedf33f6f79ca677cfa6c93c2a44801f5a10516d822cc502",
    }));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);

    let order = make_market_order_with_time_in_force(
        "O-FOK-KILLED",
        instrument_id,
        OrderSide::Buy,
        true,
        TimeInForce::Fok,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();

    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    let rejected = assert_order_event(recv_execution_event(&mut rx).await, "Rejected");

    assert_eq!(
        order_event_reason(&rejected),
        "order couldn't be fully filled. FOK orders are fully filled or killed."
    );
    assert_eq!(*state.order_post_count.lock().await, 1);
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_submit_post_only_order_http_rejection_is_clean_and_classified() {
    let state = TestServerState::default();
    let reason = "invalid post-only order: order crosses book";

    *state.order_response_status.lock().await = StatusCode::BAD_REQUEST;
    *state.order_response.lock().await = Some(json!({"error": reason}));

    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let order = make_limit_order(
        "O-POST-ONLY-CROSS",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        true,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();

    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    let rejected = assert_order_event(recv_execution_event(&mut rx).await, "Rejected");

    let OrderEventAny::Rejected(rejected) = rejected else {
        unreachable!("assert_order_event checked the variant")
    };

    assert_eq!(rejected.reason, reason);
    assert!(rejected.due_post_only);
}

#[rstest]
#[tokio::test]
async fn test_submit_order_version_mismatch_emits_actionable_rejection() {
    let state = TestServerState::default();
    *state.order_response_status.lock().await = StatusCode::BAD_REQUEST;
    *state.order_response.lock().await = Some(json!({"error": "order_version_mismatch"}));
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let order = make_limit_order(
        "O-VERSION-MISMATCH",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();

    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    let rejected = assert_order_event(recv_execution_event(&mut rx).await, "Rejected");

    assert_eq!(
        order_event_reason(&rejected),
        "Polymarket CLOB order format mismatch; expected CTFExchangeV2 orders"
    );
    assert_no_execution_event(&mut rx).await;
}

fn assert_order_status_report(event: ExecutionEvent, expected_status: OrderStatus) {
    match event {
        ExecutionEvent::Report(report) => match report {
            ExecutionReport::Order(r) => {
                assert_eq!(
                    r.order_status, expected_status,
                    "Expected {expected_status:?}, was {:?}",
                    r.order_status
                );
            }
            other => panic!("Expected Order report, was {other:?}"),
        },
        other => panic!("Expected Report event, was {other:?}"),
    }
}

#[rstest]
#[case("UNMATCHED", "Rejected", false)]
#[case("CANCELED", "Canceled", true)]
#[case("CANCELED_MARKET_RESOLVED", "Expired", true)]
#[tokio::test]
async fn test_fok_deferred_check_emits_terminal_event(
    #[case] venue_status: &str,
    #[case] expected_event: &str,
    #[case] expect_accepted: bool,
) {
    let state = TestServerState::default();
    // REST resolves the unfilled FOK order to a terminal status for the deferred check.
    *state.single_order_response.lock().await = Some(json!({
        "associate_trades": [],
        "id": "test-fok-order-id",
        "status": venue_status,
        "market": "0xtest",
        "original_size": "10.0000",
        "outcome": "Yes",
        "maker_address": "0xtest",
        "owner": "test-owner",
        "price": "0.5100",
        "side": "BUY",
        "size_matched": "0.0000",
        "asset_id": "TEST-TOKEN",
        "expiration": null,
        "order_type": "FOK",
        "created_at": 1_703_875_200_000_i64
    }));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);

    let order = make_market_order_with_time_in_force(
        "O-FOK-UNMATCHED",
        instrument_id,
        OrderSide::Buy,
        true,
        TimeInForce::Fok,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    let cmd = make_submit_cmd(&order, instrument_id);

    client.submit_order(cmd).unwrap();

    // Submitted
    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_order_event(event, "Submitted");

    // Updated (quote-to-base conversion)
    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_order_event(event, "Updated");

    if expect_accepted {
        let event = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_order_event(event, "Accepted");
    }

    // Deferred FOK check: after ~5s, the own order resolves via REST to a terminal state and
    // emits the matching order event (the order was submitted through this client, so it is
    // tracked).
    let event = tokio::time::timeout(Duration::from_secs(10), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_order_event(event, expected_event);
}

#[rstest]
#[tokio::test]
async fn test_limit_fok_absent_submit_status_uses_deferred_check() {
    let state = TestServerState::default();
    *state.order_response.lock().await = Some(json!({
        "errorMsg": "",
        "orderID": "test-limit-fok-order-id",
        "success": true
    }));
    *state.single_order_response.lock().await = Some(json!({
        "associate_trades": [],
        "id": "test-limit-fok-order-id",
        "status": "UNMATCHED",
        "market": "0xtest",
        "original_size": "10.0000",
        "outcome": "Yes",
        "maker_address": "0xtest",
        "owner": "test-owner",
        "price": "0.5100",
        "side": "BUY",
        "size_matched": "0.0000",
        "asset_id": "TEST-TOKEN",
        "expiration": null,
        "order_type": "FOK",
        "created_at": 1_703_875_200_000_i64
    }));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let order = make_limit_order(
        "O-LIMIT-FOK-ABSENT",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Fok,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();

    for expected in ["Submitted", "Accepted"] {
        assert_order_event(recv_execution_event(&mut rx).await, expected);
    }

    let rejected = tokio::time::timeout(Duration::from_secs(10), rx.recv())
        .await
        .expect("FOK status check should finish")
        .expect("execution event channel should remain open");
    assert_order_event(rejected, "Rejected");
    assert_eq!(state.single_order_get_count.load(Ordering::Acquire), 1);
}

#[rstest]
#[case::replacement_confirmed(true)]
#[case::cancel_rejected(false)]
#[tokio::test]
async fn test_modify_order_suppresses_deferred_fok_terminal_status(
    #[case] replacement_confirmed: bool,
) {
    let state = TestServerState::default();
    let old_venue_order_id = "0xfok-modify-old";
    *state.order_response.lock().await = Some(json!({
        "errorMsg": "",
        "orderID": old_venue_order_id,
        "success": true
    }));
    let mut old_order = canceled_order_response(old_venue_order_id, "10.0000", "0.0000", "0.5000");
    old_order["order_type"] = json!("FOK");
    *state.single_order_response.lock().await = Some(old_order);
    *state.cancel_response.lock().await = Some(if replacement_confirmed {
        json!({
            "canceled": [old_venue_order_id],
            "not_canceled": {}
        })
    } else {
        json!({
            "canceled": [],
            "not_canceled": {(old_venue_order_id): "cancel rejected"}
        })
    });

    *state.trades_response_override.lock().await = Some(json!({
        "data": [],
        "next_cursor": "LTE="
    }));

    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let mut order = make_limit_order_at_price_and_quantity(
        "O-FOK-MODIFY",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Fok,
        Price::from("0.5000"),
        Quantity::from("10.0000"),
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();

    for expected in ["Submitted", "Accepted"] {
        let event = assert_order_event(recv_execution_event(&mut rx).await, expected);
        order = cache.borrow_mut().update_order(&event).unwrap();
    }

    tokio::time::sleep(Duration::from_secs(3)).await;

    if replacement_confirmed {
        state
            .order_response_uses_request_hash
            .store(true, Ordering::Release);
        state.order_request_gate.enable();
    } else {
        state.cancel_request_gate.enable();
    }

    let modify_cmd = make_modify_cmd(
        "O-FOK-MODIFY",
        instrument_id,
        Some(Quantity::from("12.0000")),
        None,
    );
    mark_order_pending_update(&cache, &mut order, modify_cmd.command_id);
    client.modify_order(modify_cmd).unwrap();

    if replacement_confirmed {
        wait_until_async(
            || {
                let state = state.clone();
                async move { *state.order_post_count.lock().await == 2 }
            },
            Duration::from_secs(5),
        )
        .await;
    } else {
        wait_until_async(
            || {
                let gate = state.cancel_request_gate.clone();
                async move { gate.started() == 1 }
            },
            Duration::from_secs(5),
        )
        .await;
    }

    let expected_get_count = if replacement_confirmed { 2 } else { 1 };
    wait_until_async(
        || {
            let state = state.clone();
            async move {
                state.single_order_get_count.load(Ordering::Acquire) == expected_get_count
            }
        },
        Duration::from_secs(7),
    )
    .await;

    assert_no_execution_event(&mut rx).await;

    if replacement_confirmed {
        state.order_request_gate.release();
        let updated = assert_order_event(recv_execution_event(&mut rx).await, "Updated");

        let OrderEventAny::Updated(updated) = updated else {
            unreachable!("assert_order_event checked the variant")
        };

        assert_eq!(updated.client_order_id, order.client_order_id());
        assert_ne!(
            updated.venue_order_id,
            Some(VenueOrderId::from(old_venue_order_id))
        );
        assert_eq!(updated.quantity, Quantity::from("12.0000"));
    } else {
        state.cancel_request_gate.release();
        let rejected = assert_order_event(recv_execution_event(&mut rx).await, "ModifyRejected");
        assert!(order_event_reason(&rejected).contains("Cancel not confirmed"));
        let canceled = assert_order_event(recv_execution_event(&mut rx).await, "Canceled");

        let OrderEventAny::Canceled(canceled) = canceled else {
            unreachable!("assert_order_event checked the variant")
        };

        assert_eq!(canceled.client_order_id, order.client_order_id());
        assert_eq!(canceled.venue_order_id, order.venue_order_id());
    }

    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_limit_fok_deferred_check_rejects_contradictory_signed_quantity() {
    let state = TestServerState::default();
    *state.order_response.lock().await = Some(json!({
        "errorMsg": "",
        "orderID": "test-limit-fok-quantity-mismatch",
        "success": true
    }));
    *state.single_order_response.lock().await = Some(json!({
        "associate_trades": [],
        "id": "test-limit-fok-quantity-mismatch",
        "status": "MATCHED",
        "market": "0xtest",
        "original_size": "23.4600",
        "outcome": "Yes",
        "maker_address": "0xtest",
        "owner": "test-owner",
        "price": "0.4000",
        "side": "BUY",
        "size_matched": "23.4600",
        "asset_id": "TEST-TOKEN",
        "expiration": null,
        "order_type": "FOK",
        "created_at": 1_703_875_200_000_i64
    }));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let order = make_limit_order_at_price_and_quantity(
        "O-LIMIT-FOK-QUANTITY-MISMATCH",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Fok,
        Price::new(0.40, 4),
        Quantity::from("23.456"),
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();

    for expected in ["Submitted", "Updated", "Accepted"] {
        assert_order_event(recv_execution_event(&mut rx).await, expected);
    }

    tokio::time::timeout(Duration::from_secs(7), async {
        wait_until_async(
            || {
                let state = state.clone();
                async move { state.single_order_get_count.load(Ordering::Acquire) == 1 }
            },
            Duration::from_secs(7),
        )
        .await;
    })
    .await
    .expect("deferred FOK status check should complete");

    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[case::market(OrderType::Market)]
#[case::base_limit(OrderType::Limit)]
#[tokio::test]
async fn test_fok_deferred_check_filled_report_requires_base_limit(#[case] order_type: OrderType) {
    let price = Price::from("0.5100");
    let state = TestServerState::default();
    *state.single_order_response.lock().await = Some(json!({
        "associate_trades": [],
        "id": "test-fok-order-id",
        "status": "MATCHED",
        "market": "0xtest",
        "original_size": "10.0000",
        "outcome": "Yes",
        "maker_address": "0xtest",
        "owner": "test-owner",
        "price": price.to_string(),
        "side": "BUY",
        "size_matched": "10.0000",
        "asset_id": "TEST-TOKEN",
        "expiration": null,
        "order_type": "FOK",
        "created_at": 1_703_875_200_000_i64
    }));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);

    let order = if order_type == OrderType::Limit {
        make_limit_order_at_price(
            "O-FOK-MATCHED",
            instrument_id,
            OrderSide::Buy,
            false,
            false,
            false,
            TimeInForce::Fok,
            price,
        )
    } else {
        make_market_order_with_time_in_force(
            "O-FOK-MATCHED",
            instrument_id,
            OrderSide::Buy,
            true,
            TimeInForce::Fok,
        )
    };

    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    let cmd = make_submit_cmd(&order, instrument_id);

    client.submit_order(cmd).unwrap();

    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    if order_type == OrderType::Market {
        assert_order_event(recv_execution_event(&mut rx).await, "Updated");
    }

    let accepted = tokio::time::timeout(Duration::from_secs(10), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_order_event(accepted, "Accepted");

    if order_type == OrderType::Limit {
        // A MATCHED FOK report excludes provisional quantity until the trade confirms
        let event = recv_execution_event(&mut rx).await;
        match event {
            ExecutionEvent::Report(ExecutionReport::Order(report)) => {
                assert_eq!(report.client_order_id, Some(order.client_order_id()));
                assert_eq!(report.order_type, OrderType::Limit);
                assert_eq!(report.order_status, OrderStatus::Filled);
                assert_eq!(report.quantity, Quantity::from("10"));
                assert_eq!(report.filled_qty, Quantity::zero(0));
                assert_eq!(report.price, Some(price));
            }
            other => panic!("Expected Order report, was {other:?}"),
        }
    }

    assert_eq!(state.single_order_get_count.load(Ordering::Acquire), 1);
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_matched_fok_submit_response_skips_deferred_check() {
    let state = TestServerState::default();
    // Constructed submit status: the captured mainnet fixture is `delayed`.
    *state.order_response.lock().await = Some(json!({
        "errorMsg": "",
        "orderID": "0x1111111111111111111111111111111111111111111111111111111111111111",
        "takingAmount": "",
        "makingAmount": "",
        "status": "matched",
        "success": true
    }));
    // A mistakenly scheduled REST check would emit Rejected from this response.
    *state.single_order_response.lock().await = Some(json!({
        "associate_trades": [],
        "id": "0x1111111111111111111111111111111111111111111111111111111111111111",
        "status": "UNMATCHED",
        "market": "0xtest",
        "original_size": "10.0000",
        "outcome": "Yes",
        "maker_address": "0xtest",
        "owner": "test-owner",
        "price": "0.5100",
        "side": "BUY",
        "size_matched": "0.0000",
        "asset_id": "TEST-TOKEN",
        "expiration": null,
        "order_type": "FOK",
        "created_at": 1_703_875_200_000_i64
    }));
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);

    let order = make_market_order_with_time_in_force(
        "O-FOK-MATCHED-NO-CHECK",
        instrument_id,
        OrderSide::Buy,
        true,
        TimeInForce::Fok,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();

    for expected in ["Submitted", "Updated", "Accepted"] {
        assert_order_event(recv_execution_event(&mut rx).await, expected);
    }

    assert!(
        tokio::time::timeout(Duration::from_millis(5_500), rx.recv())
            .await
            .is_err(),
        "matched submit status must not schedule the five-second FOK REST check",
    );
}

fn make_stop_market_order(
    client_order_id: &str,
    instrument_id: InstrumentId,
    side: OrderSide,
) -> OrderAny {
    OrderTestBuilder::new(OrderType::StopMarket)
        .trader_id(TraderId::from("TESTER-001"))
        .strategy_id(StrategyId::from("S-001"))
        .instrument_id(instrument_id)
        .client_order_id(ClientOrderId::from(client_order_id))
        .side(side)
        .quantity(Quantity::new(10.0, 0))
        .trigger_price(Price::new(0.50, 4))
        .trigger_type(TriggerType::LastPrice)
        .build()
}

fn make_closed_limit_order(
    client_order_id: &str,
    instrument_id: InstrumentId,
    side: OrderSide,
) -> OrderAny {
    let account_id = AccountId::from("POLYMARKET-001");
    let venue_order_id = VenueOrderId::from("V-CLOSED-1");
    let mut order = make_limit_order(
        client_order_id,
        instrument_id,
        side,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    let submitted = TestOrderEventStubs::submitted(&order, account_id);
    order.apply(submitted).unwrap();
    let accepted = TestOrderEventStubs::accepted(&order, account_id, venue_order_id);
    order.apply(accepted).unwrap();
    let canceled = TestOrderEventStubs::canceled(&order, account_id, Some(venue_order_id));
    order.apply(canceled).unwrap();
    assert!(
        order.is_closed(),
        "make_closed_limit_order must produce a closed order"
    );
    order
}

fn make_limit_order(
    client_order_id: &str,
    instrument_id: InstrumentId,
    side: OrderSide,
    reduce_only: bool,
    quote_quantity: bool,
    post_only: bool,
    time_in_force: TimeInForce,
) -> OrderAny {
    make_limit_order_at_price(
        client_order_id,
        instrument_id,
        side,
        reduce_only,
        quote_quantity,
        post_only,
        time_in_force,
        Price::new(0.50, 4),
    )
}

#[expect(clippy::too_many_arguments)]
fn make_limit_order_at_price(
    client_order_id: &str,
    instrument_id: InstrumentId,
    side: OrderSide,
    reduce_only: bool,
    quote_quantity: bool,
    post_only: bool,
    time_in_force: TimeInForce,
    price: Price,
) -> OrderAny {
    make_limit_order_at_price_and_quantity(
        client_order_id,
        instrument_id,
        side,
        reduce_only,
        quote_quantity,
        post_only,
        time_in_force,
        price,
        Quantity::new(10.0, 0),
    )
}

#[expect(clippy::too_many_arguments)]
fn make_limit_order_at_price_and_quantity(
    client_order_id: &str,
    instrument_id: InstrumentId,
    side: OrderSide,
    reduce_only: bool,
    quote_quantity: bool,
    post_only: bool,
    time_in_force: TimeInForce,
    price: Price,
    quantity: Quantity,
) -> OrderAny {
    let expire_time = if time_in_force == TimeInForce::Gtd {
        Some(UnixNanos::from(2_000_000_000_000_000_000_u64))
    } else {
        None
    };

    let mut builder = OrderTestBuilder::new(OrderType::Limit);
    builder
        .trader_id(TraderId::from("TESTER-001"))
        .strategy_id(StrategyId::from("S-001"))
        .instrument_id(instrument_id)
        .client_order_id(ClientOrderId::from(client_order_id))
        .side(side)
        .quantity(quantity)
        .price(price)
        .time_in_force(time_in_force)
        .post_only(post_only)
        .reduce_only(reduce_only)
        .quote_quantity(quote_quantity);

    if let Some(expire_time) = expire_time {
        builder.expire_time(expire_time);
    }

    builder.build()
}

fn make_gtd_limit_order_expiring_at(
    client_order_id: &str,
    instrument_id: InstrumentId,
    side: OrderSide,
    expire_time: UnixNanos,
) -> OrderAny {
    let mut builder = OrderTestBuilder::new(OrderType::Limit);
    builder
        .trader_id(TraderId::from("TESTER-001"))
        .strategy_id(StrategyId::from("S-001"))
        .instrument_id(instrument_id)
        .client_order_id(ClientOrderId::from(client_order_id))
        .side(side)
        .quantity(Quantity::new(10.0, 0))
        .price(Price::new(0.50, 4))
        .time_in_force(TimeInForce::Gtd)
        .expire_time(expire_time);
    builder.build()
}

fn make_submit_cmd(order: &OrderAny, instrument_id: InstrumentId) -> SubmitOrder {
    SubmitOrder::new(
        TraderId::from("TESTER-001"),
        Some(*POLYMARKET_CLIENT_ID),
        StrategyId::from("S-001"),
        instrument_id,
        order.client_order_id(),
        order.init_event().clone(),
        None, // exec_algorithm_id
        None, // position_id
        None, // params
        UUID4::new(),
        UnixNanos::default(),
        None, // correlation_id
        None, // causation_id
    )
}

fn make_submit_order_list_cmd(instrument_id: InstrumentId, orders: &[OrderAny]) -> SubmitOrderList {
    let strategy_id = StrategyId::from("S-001");

    let order_list = OrderList::new(
        OrderListId::from("OL-001"),
        instrument_id,
        strategy_id,
        orders.iter().map(Order::client_order_id).collect(),
        UnixNanos::default(),
    );

    let order_inits = orders
        .iter()
        .map(|order| order.init_event().clone())
        .collect();

    SubmitOrderList::new(
        TraderId::from("TESTER-001"),
        Some(*POLYMARKET_CLIENT_ID),
        strategy_id,
        order_list,
        order_inits,
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None, // correlation_id
        None, // causation_id
    )
}

fn make_cancel_cmd(client_order_id: &str, instrument_id: InstrumentId) -> CancelOrder {
    CancelOrder::new(
        TraderId::from("TESTER-001"),
        Some(*POLYMARKET_CLIENT_ID),
        StrategyId::from("S-001"),
        instrument_id,
        ClientOrderId::from(client_order_id),
        None, // venue_order_id
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    )
}

fn make_modify_cmd(
    client_order_id: &str,
    instrument_id: InstrumentId,
    quantity: Option<Quantity>,
    price: Option<Price>,
) -> ModifyOrder {
    ModifyOrder {
        trader_id: TraderId::from("TESTER-001"),
        client_id: Some(*POLYMARKET_CLIENT_ID),
        strategy_id: StrategyId::from("S-001"),
        instrument_id,
        client_order_id: ClientOrderId::from(client_order_id),
        venue_order_id: None,
        quantity,
        price,
        trigger_price: None,
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        params: None,
        correlation_id: None,
        causation_id: None,
    }
}

fn make_cancel_all_cmd(
    strategy_id: StrategyId,
    instrument_id: InstrumentId,
    order_side: Option<OrderSide>,
) -> CancelAllOrders {
    CancelAllOrders::new(
        TraderId::from("TESTER-001"),
        Some(*POLYMARKET_CLIENT_ID),
        strategy_id,
        instrument_id,
        order_side,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    )
}

fn add_instrument_to_cache(cache: &Rc<RefCell<Cache>>, instrument_id: InstrumentId) {
    add_instrument_to_cache_with_size_precision(cache, instrument_id, 0);
}

fn add_instrument_to_cache_with_size_precision(
    cache: &Rc<RefCell<Cache>>,
    instrument_id: InstrumentId,
    size_precision: u8,
) {
    add_instrument_to_cache_with_tick(cache, instrument_id, "0.0001", size_precision);
}

fn add_instrument_to_cache_with_tick(
    cache: &Rc<RefCell<Cache>>,
    instrument_id: InstrumentId,
    tick_size: &str,
    size_precision: u8,
) {
    add_instrument_to_cache_with_tick_and_taker_fee(
        cache,
        instrument_id,
        tick_size,
        size_precision,
        None,
    );
}

fn add_instrument_to_cache_with_tick_and_taker_fee(
    cache: &Rc<RefCell<Cache>>,
    instrument_id: InstrumentId,
    tick_size: &str,
    size_precision: u8,
    taker_fee: impl Into<Option<Decimal>>,
) {
    add_instrument_to_cache_with_values(
        cache,
        instrument_id,
        TEST_TOKEN_ID,
        Some((TEST_CONDITION_ID, "Yes")),
        tick_size,
        size_precision,
        taker_fee.into(),
    );
}

fn replace_fee_schedule(
    cache: &Rc<RefCell<Cache>>,
    instrument_id: InstrumentId,
    rate: &str,
    exponent: &str,
) {
    let mut instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();

    let InstrumentAny::BinaryOption(binary) = &mut instrument else {
        panic!("expected binary option test instrument");
    };

    let mut info = binary.info.as_deref().cloned().unwrap_or_default();
    info.insert(
        "fee_schedule".into(),
        json!({
            "exponent": exponent,
            "rate": rate,
            "takerOnly": true,
            "rebateRate": "0",
        }),
    );
    binary.info = Some(Params::new(info));
    cache.borrow_mut().add_instrument(instrument).unwrap();
}

fn set_min_order_size(
    cache: &Rc<RefCell<Cache>>,
    instrument_id: InstrumentId,
    min_order_size: Option<Value>,
) {
    let mut instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();

    let InstrumentAny::BinaryOption(binary) = &mut instrument else {
        panic!("expected binary option test instrument");
    };

    let mut info = binary.info.as_deref().cloned().unwrap_or_default();

    match min_order_size {
        Some(value) => {
            info.insert("min_order_size".into(), value);
        }
        None => {
            info.shift_remove("min_order_size");
        }
    }

    binary.info = Some(Params::new(info));
    cache.borrow_mut().add_instrument(instrument).unwrap();
}

fn add_instrument_to_cache_with_binding(
    cache: &Rc<RefCell<Cache>>,
    instrument_id: InstrumentId,
    binding: (&str, &str, &str),
    tick_size: &str,
    size_precision: u8,
) {
    let (token_id, condition_id, outcome) = binding;
    add_instrument_to_cache_with_values(
        cache,
        instrument_id,
        token_id,
        Some((condition_id, outcome)),
        tick_size,
        size_precision,
        None,
    );
}

fn add_instrument_to_cache_with_token(
    cache: &Rc<RefCell<Cache>>,
    instrument_id: InstrumentId,
    token_id: &str,
) {
    add_instrument_to_cache_with_values(cache, instrument_id, token_id, None, "0.0001", 0, None);
}

fn add_instrument_to_cache_with_values(
    cache: &Rc<RefCell<Cache>>,
    instrument_id: InstrumentId,
    token_id: &str,
    binding: Option<(&str, &str)>,
    tick_size: &str,
    size_precision: u8,
    taker_fee: Option<Decimal>,
) {
    let price_increment =
        Price::from_decimal_dp(tick_size.parse().unwrap(), POLYMARKET_PRICE_PRECISION).unwrap();

    let size_increment = if size_precision == 0 {
        Quantity::from("1")
    } else {
        Quantity::from(format!(
            "0.{}1",
            "0".repeat((size_precision as usize).saturating_sub(1))
        ))
    };

    let raw_symbol = Symbol::from(token_id);
    let outcome = binding.map(|(_, outcome)| Ustr::from(outcome));

    let info: Option<Params> = Some({
        let mut value = json!({"market_version": "v1"});
        if let Some((condition_id, _)) = binding {
            value["condition_id"] = json!(condition_id);
            value["token_id"] = json!(token_id);
        }

        if let Some(rate) = taker_fee {
            value["fee_schedule"] = json!({
                "exponent": "1",
                "rate": rate.to_string(),
                "takerOnly": true,
                "rebateRate": "0",
            });
        }

        serde_json::from_value(value).expect("valid test instrument metadata")
    });

    let instrument = BinaryOption::builder()
        .instrument_id(instrument_id)
        .raw_symbol(raw_symbol)
        .asset_class(AssetClass::Alternative)
        .currency(Currency::pUSD())
        .activation_ns(UnixNanos::default())
        .expiration_ns(UnixNanos::default())
        .price_precision(POLYMARKET_PRICE_PRECISION)
        .size_precision(size_precision)
        .price_increment(price_increment)
        .size_increment(size_increment)
        .maybe_outcome(outcome)
        .maybe_info(info)
        .ts_event(UnixNanos::default())
        .ts_init(UnixNanos::default())
        .build()
        .unwrap();
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::BinaryOption(instrument))
        .unwrap();
}

fn submit_and_accept_order(cache: &Rc<RefCell<Cache>>, order: &mut OrderAny, venue_order_id: &str) {
    let account_id = AccountId::from("POLYMARKET-001");
    let vid = VenueOrderId::from(venue_order_id);
    let submitted = TestOrderEventStubs::submitted(order, account_id);
    *order = cache.borrow_mut().update_order(&submitted).unwrap();
    let accepted = TestOrderEventStubs::accepted(order, account_id, vid);
    *order = cache.borrow_mut().update_order(&accepted).unwrap();
}

fn seed_observed_fill(
    cache: &Rc<RefCell<Cache>>,
    instrument: &InstrumentAny,
    venue_order_id: &str,
    filled: Quantity,
) {
    let mut order = make_limit_order_at_price_and_quantity(
        "O-OBSERVED-LOOKBACK",
        instrument.id(),
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
        Price::from("0.5000"),
        filled.max(Quantity::from("10.0000")),
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(cache, &mut order, venue_order_id);
    let fill = TestOrderEventStubs::filled(
        &order,
        instrument,
        Some(TradeId::from("trade-observed-lookback")),
        None,
        Some(Price::from("0.5000")),
        Some(filled),
        Some(LiquiditySide::Taker),
        Some(Money::zero(Currency::pUSD())),
        None,
        Some(AccountId::from("POLYMARKET-001")),
    );
    cache.borrow_mut().update_order(&fill).unwrap();
}

fn mark_order_pending_update(cache: &Rc<RefCell<Cache>>, order: &mut OrderAny, command_id: UUID4) {
    let pending_update = OrderPendingUpdate::new(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        order.account_id(),
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        false,
        order.venue_order_id(),
        None,
        Some(command_id),
    );

    *order = cache
        .borrow_mut()
        .update_order(&OrderEventAny::PendingUpdate(pending_update))
        .unwrap();
}

fn assert_order_event(event: ExecutionEvent, expected: &str) -> OrderEventAny {
    match event {
        ExecutionEvent::Order(order_event) => {
            let variant = format!("{order_event:?}");
            assert!(
                variant.starts_with(expected),
                "Expected {expected}, was {variant}"
            );
            order_event
        }
        other => panic!("Expected Order event, was {other:?}"),
    }
}

fn order_event_reason(event: &OrderEventAny) -> String {
    match event {
        OrderEventAny::Rejected(e) => e.reason.to_string(),
        OrderEventAny::Denied(e) => e.reason.to_string(),
        OrderEventAny::ModifyDenied(e) => e.reason.to_string(),
        OrderEventAny::CancelDenied(e) => e.reason.to_string(),
        OrderEventAny::ModifyRejected(e) => e.reason.to_string(),
        OrderEventAny::CancelRejected(e) => e.reason.to_string(),
        other => panic!("Expected rejection/denial event with a reason, was {other:?}"),
    }
}

async fn recv_execution_event(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
) -> ExecutionEvent {
    tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap()
}

async fn assert_no_execution_event(rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>) {
    match tokio::time::timeout(Duration::from_millis(100), rx.recv()).await {
        Err(_) => {}
        Ok(Some(event)) => panic!("Expected no execution event, was {event:?}"),
        Ok(None) => panic!("Execution event channel closed"),
    }
}

async fn assert_untracked_cancels(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    expected: &[&str],
) {
    let mut seen = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while seen.len() < expected.len() && tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(250), rx.recv()).await {
            Ok(Some(event)) => {
                let canceled = assert_order_event(event, "Canceled");
                seen.push(canceled.client_order_id().to_string());
            }
            Ok(None) => panic!("Execution event channel closed"),
            Err(_) => break,
        }
    }

    seen.sort();
    let mut expected_ids: Vec<_> = expected.iter().map(|id| (*id).to_string()).collect();
    expected_ids.sort();
    assert_eq!(seen, expected_ids);
    assert_no_execution_event(rx).await;
}

#[rstest]
#[tokio::test]
async fn test_submit_gtd_order_denied_below_expiry_buffer_before_post() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN-GTD.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let expire_time = get_atomic_clock_realtime()
        .get_time_ns()
        .saturating_add(DurationNanos::from_secs(179));
    let order = make_gtd_limit_order_expiring_at(
        "O-GTD-BELOW-BUFFER",
        instrument_id,
        OrderSide::Buy,
        expire_time,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();

    let denied = assert_order_event(rx.try_recv().unwrap(), "Denied");
    assert_eq!(
        order_event_reason(&denied),
        OrderDeniedReason::ValidationFailed {
            detail: "Polymarket GTD expiry must be at least 180 seconds in the future".to_string(),
        }
        .to_string(),
    );
    assert_eq!(*state.order_post_count.lock().await, 0);
    assert_eq!(*state.batch_order_post_count.lock().await, 0);
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_submit_gtd_order_list_denies_invalid_legs_before_batch_post() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN-GTD-LIST-INVALID.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let expire_time = get_atomic_clock_realtime()
        .get_time_ns()
        .saturating_add(DurationNanos::from_secs(179));

    let orders = [
        make_gtd_limit_order_expiring_at(
            "O-GTD-LIST-INVALID-1",
            instrument_id,
            OrderSide::Buy,
            expire_time,
        ),
        make_gtd_limit_order_expiring_at(
            "O-GTD-LIST-INVALID-2",
            instrument_id,
            OrderSide::Sell,
            expire_time,
        ),
    ];

    for order in &orders {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    client
        .submit_order_list(make_submit_order_list_cmd(instrument_id, &orders))
        .unwrap();

    for _ in &orders {
        let denied = assert_order_event(rx.try_recv().unwrap(), "Denied");
        assert_eq!(
            order_event_reason(&denied),
            OrderDeniedReason::ValidationFailed {
                detail: "Polymarket GTD expiry must be at least 180 seconds in the future"
                    .to_string(),
            }
            .to_string(),
        );
    }

    assert_eq!(*state.order_post_count.lock().await, 0);
    assert_eq!(*state.batch_order_post_count.lock().await, 0);
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_submit_gtd_order_list_preserves_valid_legs() {
    let state = TestServerState::default();
    *state.batch_order_response.lock().await = Some(json!([
        {"success": true, "orderID": "0xgtd-valid-1", "errorMsg": ""},
        {"success": true, "orderID": "0xgtd-valid-2", "errorMsg": ""}
    ]));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN-GTD-LIST-MIXED.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let ts_now = get_atomic_clock_realtime().get_time_ns();
    let invalid_expire_time = ts_now.saturating_add(DurationNanos::from_secs(179));
    let valid_expire_time = ts_now.saturating_add(DurationNanos::from_secs(181));

    let orders = [
        make_gtd_limit_order_expiring_at(
            "O-GTD-LIST-BELOW-BUFFER",
            instrument_id,
            OrderSide::Buy,
            invalid_expire_time,
        ),
        make_gtd_limit_order_expiring_at(
            "O-GTD-LIST-VALID-1",
            instrument_id,
            OrderSide::Buy,
            valid_expire_time,
        ),
        make_gtd_limit_order_expiring_at(
            "O-GTD-LIST-VALID-2",
            instrument_id,
            OrderSide::Sell,
            valid_expire_time,
        ),
    ];

    for order in &orders {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    client
        .submit_order_list(make_submit_order_list_cmd(instrument_id, &orders))
        .unwrap();

    let denied = assert_order_event(rx.try_recv().unwrap(), "Denied");
    assert_eq!(
        order_event_reason(&denied),
        OrderDeniedReason::ValidationFailed {
            detail: "Polymarket GTD expiry must be at least 180 seconds in the future".to_string(),
        }
        .to_string(),
    );
    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    assert_order_event(recv_execution_event(&mut rx).await, "Accepted");
    assert_order_event(recv_execution_event(&mut rx).await, "Accepted");

    assert_eq!(*state.order_post_count.lock().await, 0);
    assert_eq!(*state.batch_order_post_count.lock().await, 1);
    let body = state.last_body.lock().await.clone().unwrap();
    assert_eq!(body.as_array().unwrap().len(), 2);
}

#[rstest]
#[tokio::test]
async fn test_submit_order_denied_for_reduce_only() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    let order = make_limit_order(
        "O-REDUCE",
        instrument_id,
        OrderSide::Buy,
        true,  // reduce_only
        false, // quote_quantity
        false, // post_only
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    let cmd = make_submit_cmd(&order, instrument_id);

    client.submit_order(cmd).unwrap();

    let event = rx.try_recv().unwrap();
    assert_order_event(event, "Denied");
}

#[rstest]
#[tokio::test]
async fn test_submit_collateral_limit_buy_signs_and_normalizes_exact_quantity(
    #[values(
        TimeInForce::Gtc,
        TimeInForce::Gtd,
        TimeInForce::Ioc,
        TimeInForce::Fok
    )]
    time_in_force: TimeInForce,
) {
    let state = TestServerState::default();
    *state.order_response.lock().await = Some(constructed_order_response("live"));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_tick(&cache, instrument_id, "0.005", 6);
    let order = make_limit_order_at_price_and_quantity(
        "O-COLLATERAL-LIMIT-BUY",
        instrument_id,
        OrderSide::Buy,
        false, // reduce_only
        true,  // quote_quantity
        false, // post_only
        time_in_force,
        Price::from("0.505"),
        Quantity::from("10.109"),
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    let cmd = make_submit_cmd(&order, instrument_id);

    client.submit_order(cmd).unwrap();

    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    let updated = assert_order_event(recv_execution_event(&mut rx).await, "Updated");

    let OrderEventAny::Updated(updated) = updated else {
        unreachable!()
    };

    assert_eq!(updated.quantity.as_decimal(), dec!(20));
    assert!(!updated.is_quote_quantity);
    assert_order_event(recv_execution_event(&mut rx).await, "Accepted");

    assert_eq!(*state.order_post_count.lock().await, 1);
    let body = state.last_body.lock().await.clone().unwrap();
    let signed_order = body.get("order").unwrap();
    assert_eq!(
        signed_order.get("makerAmount").and_then(Value::as_str),
        Some("10100000"),
    );
    assert_eq!(
        signed_order.get("takerAmount").and_then(Value::as_str),
        Some("20000000"),
    );
    assert_eq!(
        body.get("orderType").and_then(Value::as_str),
        Some(polymarket_order_type(time_in_force)),
    );
}

#[rstest]
#[tokio::test]
async fn test_submit_collateral_limit_sell_is_denied_before_post() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    let order = make_limit_order(
        "O-COLLATERAL-LIMIT-SELL",
        instrument_id,
        OrderSide::Sell,
        false,
        true,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();

    let denied = assert_order_event(rx.try_recv().unwrap(), "Denied");
    assert_eq!(order_event_reason(&denied), "UNSUPPORTED_QUOTE_QUANTITY");
    assert_eq!(*state.order_post_count.lock().await, 0);
}

#[rstest]
#[tokio::test]
async fn test_submit_collateral_limit_buy_below_cent_is_denied_before_post() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    let order = make_limit_order_at_price_and_quantity(
        "O-COLLATERAL-LIMIT-BELOW-CENT",
        instrument_id,
        OrderSide::Buy,
        false,
        true,
        false,
        TimeInForce::Gtc,
        Price::from("0.50"),
        Quantity::from("0.009"),
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();

    let denied = assert_order_event(rx.try_recv().unwrap(), "Denied");
    assert_eq!(
        order_event_reason(&denied),
        "VALIDATION_FAILED: Polymarket limit order amount 0.009 pUSD truncates to zero at 2 decimal places",
    );
    assert_eq!(*state.order_post_count.lock().await, 0);
}

#[rstest]
#[tokio::test]
async fn test_submit_collateral_limit_buy_denies_inexact_signed_price_before_post() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_tick(&cache, instrument_id, "0.001", 6);
    let order = make_limit_order_at_price_and_quantity(
        "O-COLLATERAL-LIMIT-INEXACT-PRICE",
        instrument_id,
        OrderSide::Buy,
        false,
        true,
        false,
        TimeInForce::Gtc,
        Price::from("0.989"),
        Quantity::from("5"),
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();

    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    let rejected = assert_order_event(recv_execution_event(&mut rx).await, "Rejected");
    assert_eq!(
        order_event_reason(&rejected),
        "Polymarket collateral-sized limit BUY amount 5 pUSD cannot preserve limit price 0.989 after venue quantization",
    );
    assert_eq!(*state.order_post_count.lock().await, 0);
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_submit_collateral_limit_buy_rejects_inexact_local_quantity_before_post() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_tick(&cache, instrument_id, "0.01", 2);
    let order = make_limit_order_at_price_and_quantity(
        "O-COLLATERAL-LIMIT-INEXACT-LOCAL",
        instrument_id,
        OrderSide::Buy,
        false,
        true,
        false,
        TimeInForce::Gtc,
        Price::from("0.56"),
        Quantity::from("0.07"),
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();

    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    let rejected = assert_order_event(recv_execution_event(&mut rx).await, "Rejected");
    assert_eq!(
        order_event_reason(&rejected),
        "Signed limit order share quantity 0.125 cannot be represented exactly at instrument size precision 2",
    );
    assert_eq!(*state.order_post_count.lock().await, 0);
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_submit_order_denied_for_post_only_with_ioc() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    let order = make_limit_order(
        "O-POST-IOC",
        instrument_id,
        OrderSide::Buy,
        false, // reduce_only
        false, // quote_quantity
        true,  // post_only
        TimeInForce::Ioc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    let cmd = make_submit_cmd(&order, instrument_id);

    client.submit_order(cmd).unwrap();

    let event = rx.try_recv().unwrap();
    let denied = assert_order_event(event, "Denied");
    assert_eq!(order_event_reason(&denied), "UNSUPPORTED_POST_ONLY");
    assert_eq!(*state.order_post_count.lock().await, 0);
}

#[rstest]
#[case("-0.01")]
#[case("1.01")]
#[tokio::test]
async fn test_submit_order_denied_for_price_out_of_range(#[case] price: &str) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let order = make_limit_order_at_price(
        "O-PRICE-RANGE",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
        Price::from(price),
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();

    let denied = assert_order_event(rx.try_recv().unwrap(), "Denied");
    assert_eq!(
        order_event_reason(&denied),
        OrderDeniedReason::ValidationFailed {
            detail: format!("Limit order price {price} outside Polymarket range [0.0001, 0.9999]"),
        }
        .to_string()
    );
    assert_eq!(*state.order_post_count.lock().await, 0);
}

#[rstest]
#[case("0.005", "0.501")]
#[case("0.0025", "0.501")]
#[tokio::test]
async fn test_submit_order_denied_for_price_misaligned(
    #[case] tick_size: &str,
    #[case] price: &str,
) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_tick(&cache, instrument_id, tick_size, 2);
    let order = make_limit_order_at_price(
        "O-PRICE-MISALIGNED",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
        Price::from(price),
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();

    let denied = assert_order_event(rx.try_recv().unwrap(), "Denied");
    assert_eq!(
        order_event_reason(&denied),
        OrderDeniedReason::ValidationFailed {
            detail: format!(
                "Limit order price {price} does not conform to Polymarket tick size {tick_size}"
            ),
        }
        .to_string()
    );
    assert_eq!(*state.order_post_count.lock().await, 0);
}

#[rstest]
#[case("0.0001")]
#[case("0.9999")]
#[tokio::test]
async fn test_submit_order_accepts_price_at_tick_relative_bound(#[case] price: &str) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let order = make_limit_order_at_price(
        "O-PRICE-BOUND",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
        Price::from(price),
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();

    // A price at the tick-relative bound (tick=0.0001 -> range [0.0001, 0.9999], the value a
    // consumer clamps to) is not locally denied; the single-submit path emits Submitted.
    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
}

#[rstest]
#[case::ioc(TimeInForce::Ioc, "FAK")]
#[case::fok(TimeInForce::Fok, "FOK")]
#[tokio::test]
async fn test_submit_immediate_limit_buy_quantizes_fractional_cent_maker_amount(
    #[case] time_in_force: TimeInForce,
    #[case] order_type: &str,
) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_tick(&cache, instrument_id, "0.001", 6);
    let order = make_limit_order_at_price_and_quantity(
        "O-IOC-FRACTIONAL-CENT",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        time_in_force,
        Price::from("0.961"),
        Quantity::from("5.00"),
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();
    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.order_post_count.lock().await == 1 }
        },
        Duration::from_secs(5),
    )
    .await;

    let body = state.last_body.lock().await.clone().unwrap();
    let signed_order = body.get("order").unwrap();
    assert_eq!(
        signed_order.get("makerAmount").and_then(Value::as_str),
        Some("4800000"),
    );
    assert_eq!(
        signed_order.get("takerAmount").and_then(Value::as_str),
        Some("4994790"),
    );
    assert_eq!(
        body.get("orderType").and_then(Value::as_str),
        Some(order_type)
    );
}

#[rstest]
#[case::ioc(TimeInForce::Ioc, "FAK")]
#[case::fok(TimeInForce::Fok, "FOK")]
#[tokio::test]
async fn test_submit_immediate_limit_sell_preserves_fractional_cent_taker_amount(
    #[case] time_in_force: TimeInForce,
    #[case] order_type: &str,
) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_tick(&cache, instrument_id, "0.001", 2);
    let order = make_limit_order_at_price_and_quantity(
        "O-SELL-FRACTIONAL-CENT",
        instrument_id,
        OrderSide::Sell,
        false,
        false,
        false,
        time_in_force,
        Price::from("0.961"),
        Quantity::from("5.00"),
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();
    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.order_post_count.lock().await == 1 }
        },
        Duration::from_secs(5),
    )
    .await;

    let body = state.last_body.lock().await.clone().unwrap();
    let signed_order = body.get("order").unwrap();
    assert_eq!(
        signed_order.get("makerAmount").and_then(Value::as_str),
        Some("5000000"),
    );
    assert_eq!(
        signed_order.get("takerAmount").and_then(Value::as_str),
        Some("4805000"),
    );
    assert_eq!(
        body.get("orderType").and_then(Value::as_str),
        Some(order_type)
    );
}

#[rstest]
#[case::tick_tenth("0.1", "0.5", "10", "5000000", "10000000")]
#[case::tick_hundredth("0.01", "0.56", "10", "5600000", "10000000")]
#[case::tick_half_cent("0.005", "0.505", "10", "5050000", "10000000")]
#[case::tick_quarter_cent("0.0025", "0.5025", "20", "10050000", "20000000")]
#[case::tick_thousandth("0.001", "0.961", "10", "9610000", "10000000")]
#[case::tick_ten_thousandth("0.0001", "0.9612", "25", "24030000", "25000000")]
#[tokio::test]
async fn test_submit_limit_order_serializes_amount_matrix(
    #[case] tick_size: &str,
    #[case] price: &str,
    #[case] quantity: &str,
    #[case] notional_amount: &str,
    #[case] quantity_amount: &str,
    #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
    #[values(
        TimeInForce::Gtc,
        TimeInForce::Gtd,
        TimeInForce::Ioc,
        TimeInForce::Fok
    )]
    time_in_force: TimeInForce,
) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_tick(&cache, instrument_id, tick_size, 2);
    let order = make_limit_order_at_price_and_quantity(
        "O-AMOUNT-MATRIX",
        instrument_id,
        side,
        false,
        false,
        false,
        time_in_force,
        Price::from(price),
        Quantity::from(quantity),
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();
    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.order_post_count.lock().await == 1 }
        },
        Duration::from_secs(5),
    )
    .await;

    let body = state.last_body.lock().await.clone().unwrap();
    let signed_order = body.get("order").unwrap();

    let (expected_maker, expected_taker) = match side {
        OrderSide::Buy => (notional_amount, quantity_amount),
        OrderSide::Sell => (quantity_amount, notional_amount),
    };

    assert_eq!(
        signed_order.get("makerAmount").and_then(Value::as_str),
        Some(expected_maker),
    );
    assert_eq!(
        signed_order.get("takerAmount").and_then(Value::as_str),
        Some(expected_taker),
    );
    assert_eq!(
        body.get("orderType").and_then(Value::as_str),
        Some(polymarket_order_type(time_in_force)),
    );
}

fn polymarket_order_type(time_in_force: TimeInForce) -> &'static str {
    match time_in_force {
        TimeInForce::Gtc => "GTC",
        TimeInForce::Gtd => "GTD",
        TimeInForce::Ioc => "FAK",
        TimeInForce::Fok => "FOK",
        _ => unreachable!(),
    }
}

#[rstest]
#[case("0.0001")]
#[case("0.9999")]
#[tokio::test]
async fn test_submit_order_allows_tick_relative_price_boundary(#[case] price: &str) {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let order = make_limit_order_at_price(
        "O-PRICE-BOUNDARY",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
        Price::from(price),
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();

    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
}

#[rstest]
#[tokio::test]
async fn test_submit_order_denied_for_missing_cached_instrument() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    // Order references an instrument that is never loaded into the cache.
    let instrument_id = InstrumentId::from("MISSING-TOKEN.POLYMARKET");
    let order = make_limit_order(
        "O-MISSING",
        instrument_id,
        OrderSide::Buy,
        false, // reduce_only
        false, // quote_quantity
        false, // post_only
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    let cmd = make_submit_cmd(&order, instrument_id);

    client.submit_order(cmd).unwrap();

    let event = rx.try_recv().unwrap();
    let denied = assert_order_event(event, "Denied");
    let reason = order_event_reason(&denied);

    assert_eq!(
        reason,
        OrderDeniedReason::InstrumentNotFound { instrument_id }.to_string()
    );
}

#[rstest]
#[case(None, false)]
#[case(Some("unknown"), false)]
#[case(Some("v2"), true)]
#[tokio::test]
async fn test_order_commands_refuse_unsupported_protocol(
    #[case] version: Option<&str>,
    #[case] combo: bool,
    #[values("limit", "market", "batch", "modify")] operation: &str,
) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();
    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);

    let InstrumentAny::BinaryOption(mut binary) =
        cache.borrow().instrument(&instrument_id).unwrap().clone()
    else {
        unreachable!()
    };

    if combo {
        binary.raw_symbol = Symbol::from(
            "1356938545749799165119972480570561420155507632800475359837393562592731987968",
        );
    }

    binary.info =
        Some(serde_json::from_value(json!({"market_version": version, "neg_risk": true})).unwrap());
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::BinaryOption(binary))
        .unwrap();

    let mut order = if operation == "market" {
        make_market_order("O-PROTOCOL", instrument_id, OrderSide::Buy, true)
    } else {
        make_limit_order(
            "O-PROTOCOL",
            instrument_id,
            OrderSide::Buy,
            false,
            false,
            false,
            TimeInForce::Gtc,
        )
    };

    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    match operation {
        "batch" => client
            .submit_order_list(make_submit_order_list_cmd(instrument_id, &[order]))
            .unwrap(),
        "modify" => {
            submit_and_accept_order(&cache, &mut order, "old-order");
            client
                .modify_order(make_modify_cmd(
                    "O-PROTOCOL",
                    instrument_id,
                    None,
                    Some(Price::from("0.6")),
                ))
                .unwrap();
        }
        _ => client
            .submit_order(make_submit_cmd(&order, instrument_id))
            .unwrap(),
    }

    let event = recv_execution_event(&mut rx).await;

    let denied = assert_order_event(
        event,
        if operation == "modify" {
            "ModifyDenied"
        } else {
            "Denied"
        },
    );

    assert_eq!(
        order_event_reason(&denied),
        if combo {
            "Unsupported Polymarket Combo execution".to_string()
        } else {
            format!(
                "Unsupported Polymarket data protocol {}; expected v1 or v2",
                version.unwrap_or("missing")
            )
        }
    );
    assert_eq!(*state.order_post_count.lock().await, 0);
    assert_eq!(*state.batch_order_post_count.lock().await, 0);
    assert_eq!(*state.cancel_delete_count.lock().await, 0);
}

#[derive(Clone, Copy, Debug)]
enum SubmitDenial {
    NegativeFeeRate,
    NegativeFeeExponent,
    MarketInstrumentNotCached,
    UnsupportedOrderType,
    UnsupportedOrderTypeInList,
}

#[rstest]
#[case::negative_fee_rate(SubmitDenial::NegativeFeeRate)]
#[case::negative_fee_exponent(SubmitDenial::NegativeFeeExponent)]
#[case::market_instrument_not_cached(SubmitDenial::MarketInstrumentNotCached)]
#[case::unsupported_order_type(SubmitDenial::UnsupportedOrderType)]
#[case::unsupported_order_type_in_list(SubmitDenial::UnsupportedOrderTypeInList)]
#[tokio::test]
async fn test_submit_order_denied_before_post(#[case] denial: SubmitDenial) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();
    add_test_account_to_cache(&cache, AccountId::from("POLYMARKET-001"));
    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");

    if !matches!(denial, SubmitDenial::MarketInstrumentNotCached) {
        add_instrument_to_cache_with_tick_and_taker_fee(
            &cache,
            instrument_id,
            "0.01",
            2,
            Some(dec!(0.05)),
        );
    }

    let (order, expected_reason) = match denial {
        SubmitDenial::NegativeFeeRate => {
            replace_fee_schedule(&cache, instrument_id, "-0.01", "1");

            (
                make_market_order("O-DENY-RATE", instrument_id, OrderSide::Buy, true),
                "fee rate must be non-negative".to_string(),
            )
        }
        SubmitDenial::NegativeFeeExponent => {
            replace_fee_schedule(&cache, instrument_id, "0.05", "-1");

            (
                make_market_order("O-DENY-EXPONENT", instrument_id, OrderSide::Buy, true),
                "fee exponent must be non-negative".to_string(),
            )
        }
        SubmitDenial::MarketInstrumentNotCached => (
            make_market_order("O-DENY-INSTRUMENT", instrument_id, OrderSide::Buy, true),
            OrderDeniedReason::InstrumentNotFound { instrument_id }.to_string(),
        ),
        SubmitDenial::UnsupportedOrderType | SubmitDenial::UnsupportedOrderTypeInList => (
            make_stop_market_order("O-DENY-TYPE", instrument_id, OrderSide::Buy),
            OrderDeniedReason::UnsupportedOrderType {
                order_type: OrderType::StopMarket,
            }
            .to_string(),
        ),
    };

    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    if matches!(denial, SubmitDenial::UnsupportedOrderTypeInList) {
        client
            .submit_order_list(make_submit_order_list_cmd(
                instrument_id,
                std::slice::from_ref(&order),
            ))
            .unwrap();
    } else {
        client
            .submit_order(make_submit_cmd(&order, instrument_id))
            .unwrap();
    }

    let denied = assert_order_event(recv_execution_event(&mut rx).await, "Denied");
    assert_eq!(order_event_reason(&denied), expected_reason);
    assert_eq!(denied.client_order_id(), order.client_order_id());
    assert_eq!(*state.order_post_count.lock().await, 0);
    assert_eq!(*state.batch_order_post_count.lock().await, 0);
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_submit_closed_order_is_ignored_without_post() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();
    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let order = make_closed_limit_order("O-SUBMIT-CLOSED", instrument_id, OrderSide::Buy);
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();

    assert_no_execution_event(&mut rx).await;
    assert_eq!(*state.order_post_count.lock().await, 0);
}

#[rstest]
#[tokio::test]
async fn test_submit_order_post_only_with_gtc_allowed() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);

    let order = make_limit_order(
        "O-POST-GTC",
        instrument_id,
        OrderSide::Buy,
        false, // reduce_only
        false, // quote_quantity
        true,  // post_only
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    let cmd = make_submit_cmd(&order, instrument_id);

    client.submit_order(cmd).unwrap();

    // First event should be Submitted (not Denied)
    let event = recv_execution_event(&mut rx).await;
    assert_order_event(event, "Submitted");
}

#[rstest]
#[tokio::test]
async fn test_submit_order_accepted_on_http_success() {
    let state = TestServerState::default();
    *state.order_response.lock().await = Some(constructed_order_response("live"));
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);

    let order = make_limit_order(
        "O-ACCEPT",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    let cmd = make_submit_cmd(&order, instrument_id);

    client.submit_order(cmd).unwrap();

    // Submitted event
    let event = recv_execution_event(&mut rx).await;
    assert_order_event(event, "Submitted");

    // Accepted event (async, need to wait)
    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_order_event(event, "Accepted");
}

#[rstest]
#[tokio::test]
async fn test_submit_order_rejected_on_http_failure_response() {
    let state = TestServerState::default();
    *state.order_response.lock().await = Some(load_json("http_order_response_failed.json"));
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);

    let order = make_limit_order(
        "O-REJECT-RESP",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    let cmd = make_submit_cmd(&order, instrument_id);

    client.submit_order(cmd).unwrap();

    // Submitted
    let event = recv_execution_event(&mut rx).await;
    assert_order_event(event, "Submitted");

    // Rejected (async)
    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_order_event(event, "Rejected");
}

#[rstest]
#[case::single("/order", &["O-APPROVAL-1"])]
#[case::batch("/orders", &["O-APPROVAL-1", "O-APPROVAL-2"])]
#[tokio::test]
async fn test_submit_missing_approval_rejects_without_retry(
    #[case] path: &str,
    #[case] client_order_ids: &[&str],
) {
    let reason = format!(
        "not enough balance / allowance: the allowance is not enough -> spender: {CTF_EXCHANGE:#x}, missing approvals: [pUSD]"
    );
    let response = json!({"error": reason});
    let (requests, mut captured) = tokio::sync::mpsc::unbounded_channel();

    let router = Router::new().fallback(move |method: Method, uri: Uri| {
        let response = response.clone();
        requests.send((method, uri.path().to_string())).unwrap();
        async move { (StatusCode::BAD_REQUEST, Json(response)) }
    });

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let (mut client, mut rx, cache) = create_test_execution_client_with_retries(addr, 2);
    client.start().unwrap();
    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);

    let orders: Vec<_> = client_order_ids
        .iter()
        .zip([OrderSide::Buy, OrderSide::Sell])
        .map(|(id, side)| {
            make_limit_order(
                id,
                instrument_id,
                side,
                false,
                false,
                false,
                TimeInForce::Gtc,
            )
        })
        .collect();

    for order in &orders {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    if let [order] = orders.as_slice() {
        client
            .submit_order(make_submit_cmd(order, instrument_id))
            .unwrap();
    } else {
        client
            .submit_order_list(make_submit_order_list_cmd(instrument_id, &orders))
            .unwrap();
    }

    for order in &orders {
        let submitted = assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
        assert_eq!(submitted.client_order_id(), order.client_order_id());
    }

    for order in &orders {
        let rejected = assert_order_event(recv_execution_event(&mut rx).await, "Rejected");
        assert_eq!(rejected.client_order_id(), order.client_order_id());
        assert_eq!(order_event_reason(&rejected), reason);
    }

    client.disconnect().await.unwrap();
    assert_eq!(
        captured.try_recv().unwrap(),
        (Method::POST, path.to_string())
    );
    assert!(captured.try_recv().is_err());
    assert!(rx.try_recv().is_err());
    server.abort();
}

#[rstest]
#[tokio::test]
async fn test_submit_order_fak_no_match_rejects_immediately(#[values("v1", "v2")] version: &str) {
    let state = TestServerState::default();
    *state.order_response.lock().await = Some(json!({
        "success": true,
        "orderID": "0xfak-rejected",
        "errorMsg": FAK_NO_MATCH_REASON,
    }));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    configure_market_protocol(&mut client, &cache, &state, instrument_id, version).await;
    let order = make_limit_order(
        "O-FAK-NO-MATCH",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Ioc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();

    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    let rejected = assert_order_event(recv_execution_event(&mut rx).await, "Rejected");

    assert_eq!(rejected.client_order_id(), order.client_order_id());
    assert_eq!(order_event_reason(&rejected), FAK_NO_MATCH_REASON);
    assert_eq!(state.single_order_get_count.load(Ordering::Acquire), 0);
    assert_no_execution_event(&mut rx).await;
}

const POST_ONLY_MODE_REFUSAL: &str =
    "post-only mode: only post-only orders and cancels are allowed";

#[rstest]
#[case::legacy(json!({"error": POST_ONLY_MODE_REFUSAL}))]
#[case::structured(json!({
    "error": POST_ONLY_MODE_REFUSAL,
    "code": "post_only_mode",
    "retry_after_seconds": 79,
}))]
#[tokio::test]
async fn test_standalone_ioc_rejects_post_only_mode_refusal_without_retry(
    #[case] body: serde_json::Value,
) {
    let state = TestServerState::default();
    *state.order_response_status.lock().await = StatusCode::SERVICE_UNAVAILABLE;
    *state.order_response.lock().await = Some(body);

    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client_with_retries(addr, 1);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let order = make_limit_order(
        "O-IOC-MODE-REFUSAL",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Ioc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();

    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    let rejected = assert_order_event(recv_execution_event(&mut rx).await, "Rejected");

    let OrderEventAny::Rejected(event) = rejected else {
        unreachable!();
    };

    assert_eq!(event.client_order_id, order.client_order_id());
    assert_eq!(event.reason, POST_ONLY_MODE_REFUSAL);
    assert!(!event.due_post_only);
    assert_eq!(*state.order_post_count.lock().await, 1);
    assert_eq!(state.single_order_get_count.load(Ordering::Acquire), 0);
}

#[rstest]
#[case::earlier_unknown(TimeInForce::Ioc, false, POST_ONLY_MODE_REFUSAL, 1, 2)]
#[case::singleton_list(TimeInForce::Ioc, true, POST_ONLY_MODE_REFUSAL, 0, 3)]
#[case::fok(TimeInForce::Fok, false, POST_ONLY_MODE_REFUSAL, 0, 3)]
#[case::generic_503(TimeInForce::Ioc, false, "service unavailable", 0, 3)]
#[tokio::test]
async fn test_post_only_mode_503_preserves_unknown_submission(
    #[case] time_in_force: TimeInForce,
    #[case] order_list: bool,
    #[case] reason: &str,
    #[case] prior_failures: usize,
    #[case] expected_posts: usize,
) {
    let state = TestServerState::default();
    *state.order_post_500_remaining.lock().await = prior_failures;
    *state.order_response_status.lock().await = StatusCode::SERVICE_UNAVAILABLE;
    *state.order_response.lock().await = Some(json!({"error": reason}));

    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client_with_retries(addr, 2);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let order = make_limit_order(
        "O-503-UNKNOWN",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        time_in_force,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    if order_list {
        client
            .submit_order_list(make_submit_order_list_cmd(instrument_id, &[order]))
            .unwrap();
    } else {
        client
            .submit_order(make_submit_cmd(&order, instrument_id))
            .unwrap();
    }

    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    wait_until_async(
        || async {
            client.generate_mass_status(None).await.is_err_and(|e| {
                e.to_string()
                    == "cannot generate mass status: 1 Polymarket order(s) have an unknown submit outcome"
            })
        },
        Duration::from_secs(5),
    )
    .await;

    assert!(matches!(
        rx.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
    assert_eq!(*state.order_post_count.lock().await, expected_posts);
}

#[rstest]
#[case::base(false)]
#[case::collateral(true)]
#[tokio::test]
async fn test_submit_order_http_5xx_submit_outcome_unknown(#[case] quote_quantity: bool) {
    let state = TestServerState::default();
    *state.order_response_status.lock().await = StatusCode::INTERNAL_SERVER_ERROR;
    *state.order_response.lock().await = Some(load_json("http_order_response_error_500.json"));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_tick(&cache, instrument_id, "0.005", 6);

    let order = make_limit_order_at_price_and_quantity(
        "O-REJECT-500",
        instrument_id,
        OrderSide::Buy,
        false,
        quote_quantity,
        false,
        TimeInForce::Gtc,
        Price::from("0.505"),
        Quantity::from("10.10"),
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    let cmd = make_submit_cmd(&order, instrument_id);

    client.submit_order(cmd).unwrap();

    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    if quote_quantity {
        let updated = assert_order_event(recv_execution_event(&mut rx).await, "Updated");

        let OrderEventAny::Updated(updated) = updated else {
            unreachable!()
        };

        assert_eq!(updated.quantity.as_decimal(), dec!(20));
        assert!(!updated.is_quote_quantity);
    }

    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.order_post_count.lock().await == 1 }
        },
        Duration::from_secs(5),
    )
    .await;

    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_submit_order_malformed_success_response_remains_unknown() {
    let state = TestServerState::default();
    *state.order_response.lock().await = Some(json!({"unexpected": true}));

    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let order = make_limit_order(
        "O-MALFORMED-SUCCESS",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();

    let submitted = assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    cache.borrow_mut().update_order(&submitted).unwrap();
    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.order_post_count.lock().await == 1 }
        },
        Duration::from_secs(5),
    )
    .await;

    assert_no_execution_event(&mut rx).await;

    let body = state.last_body.lock().await.clone().unwrap();
    let signed_order: PolymarketOrder = serde_json::from_value(body["order"].clone()).unwrap();
    let expected_venue_order_id =
        VenueOrderId::from(format!("{:#x}", order_hash(&signed_order, false).unwrap()).as_str());

    *state.cancel_response.lock().await = Some(json!({
        "canceled": [expected_venue_order_id.to_string()],
        "not_canceled": {}
    }));

    let pending_cancel = OrderPendingCancel::new(
        order.trader_id(),
        order.strategy_id(),
        instrument_id,
        order.client_order_id(),
        Some(AccountId::from("POLYMARKET-001")),
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        false,
        None,
        None,
    );

    cache
        .borrow_mut()
        .update_order(&OrderEventAny::PendingCancel(pending_cancel))
        .unwrap();

    client
        .cancel_order(make_cancel_cmd("O-MALFORMED-SUCCESS", instrument_id))
        .unwrap();
    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.cancel_delete_count.lock().await == 1 }
        },
        Duration::from_secs(1),
    )
    .await;

    let cancel_body = state.last_body.lock().await.clone().unwrap();
    assert_eq!(
        cancel_body["orderID"],
        Value::String(expected_venue_order_id.to_string()),
    );
}

#[rstest]
#[tokio::test]
async fn test_submit_order_too_early_retries_then_remains_unknown() {
    let state = TestServerState::default();
    *state.order_response_status.lock().await = StatusCode::TOO_EARLY;
    *state.order_response.lock().await =
        Some(json!({"error": "the market is not yet ready to process new orders"}));

    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client_with_retries(addr, 1);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let order = make_limit_order(
        "O-TOO-EARLY",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();

    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.order_post_count.lock().await == 2 }
        },
        Duration::from_secs(5),
    )
    .await;

    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_submit_order_bare_429_retries_then_remains_unknown() {
    let state = TestServerState::default();
    *state.order_response_status.lock().await = StatusCode::TOO_MANY_REQUESTS;
    *state.order_response.lock().await = Some(json!({"error": "Rate limit exceeded"}));
    let mut response_headers = HeaderMap::new();
    response_headers.insert(HeaderName::from_static("retry-after"), "0".parse().unwrap());
    *state.order_response_headers.lock().await = response_headers;

    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client_with_retries(addr, 1);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let order = make_limit_order(
        "O-BARE-429",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();

    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.order_post_count.lock().await == 2 }
        },
        Duration::from_secs(5),
    )
    .await;

    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_submit_order_signer_429_retries_then_rejects() {
    let state = TestServerState::default();
    *state.order_response_status.lock().await = StatusCode::TOO_MANY_REQUESTS;
    *state.order_response.lock().await = Some(json!({"error": "Rate limit exceeded"}));
    let mut response_headers = HeaderMap::new();
    response_headers.insert(
        HeaderName::from_static("poly-ratelimit-remaining"),
        "0".parse().unwrap(),
    );
    response_headers.insert(
        HeaderName::from_static("poly-ratelimit-tier"),
        "Standard".parse().unwrap(),
    );
    *state.order_response_headers.lock().await = response_headers;

    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client_with_retries(addr, 1);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let order = make_limit_order(
        "O-SIGNER-429",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();

    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    let rejected = assert_order_event(recv_execution_event(&mut rx).await, "Rejected");
    assert_eq!(order_event_reason(&rejected), "Rate limit exceeded");
    assert_eq!(*state.order_post_count.lock().await, 2);
}

#[rstest]
#[tokio::test]
async fn test_submit_order_retries_5xx_and_accepts_when_recovered() {
    // Server returns 500 twice, then 200 on the third attempt. With
    // max_retries=2 the submitter should consume both retries and accept
    // on the third call.
    let state = TestServerState::default();
    *state.order_post_500_remaining.lock().await = 2;
    state
        .order_response_uses_request_hash
        .store(true, Ordering::Release);
    *state.order_response.lock().await = Some(constructed_order_response("live"));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client_with_retries(addr, 2);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);

    let order = make_limit_order(
        "O-RETRY-RECOVER",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    let cmd = make_submit_cmd(&order, instrument_id);

    client.submit_order(cmd).unwrap();

    // Submitted before the HTTP roundtrip.
    let event = recv_execution_event(&mut rx).await;
    assert_order_event(event, "Submitted");

    // Accepted after the retries succeed.
    let event = tokio::time::timeout(Duration::from_secs(10), rx.recv())
        .await
        .expect("expected accept within timeout")
        .unwrap();
    assert_order_event(event, "Accepted");

    // Three POSTs total: two failed retries plus the recovered call.
    assert_eq!(*state.order_post_count.lock().await, 3);
}

#[rstest]
#[tokio::test]
async fn test_submit_order_ambiguous_retry_then_bad_request_remains_unknown() {
    let state = TestServerState::default();
    *state.order_post_500_remaining.lock().await = 1;
    *state.order_response_status.lock().await = StatusCode::BAD_REQUEST;
    *state.order_response.lock().await = Some(json!({"error": "order already exists"}));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client_with_retries(addr, 1);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let order = make_limit_order(
        "O-RETRY-AMBIGUOUS-THEN-DUPLICATE",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();
    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");

    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.order_post_count.lock().await == 2 }
        },
        Duration::from_secs(5),
    )
    .await;

    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_submit_order_ambiguous_retry_then_response_rejection_remains_unknown() {
    let state = TestServerState::default();
    *state.order_post_500_remaining.lock().await = 1;
    *state.order_response.lock().await = Some(load_json("http_order_response_failed.json"));

    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client_with_retries(addr, 1);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let order = make_limit_order(
        "O-RETRY-AMBIGUOUS-THEN-RESPONSE-REJECTION",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();
    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");

    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.order_post_count.lock().await == 2 }
        },
        Duration::from_secs(5),
    )
    .await;

    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_submit_order_ambiguous_retry_then_mismatched_order_id_remains_unknown() {
    let state = TestServerState::default();
    *state.order_post_500_remaining.lock().await = 1;
    *state.order_response.lock().await = Some(constructed_order_response("live"));

    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client_with_retries(addr, 1);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let order = make_limit_order(
        "O-RETRY-AMBIGUOUS-THEN-MISMATCHED-ID",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();
    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");

    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.order_post_count.lock().await == 2 }
        },
        Duration::from_secs(5),
    )
    .await;

    let body = state.last_body.lock().await.clone().unwrap();
    let signed_order: PolymarketOrder = serde_json::from_value(body["order"].clone()).unwrap();
    let expected_venue_order_id = format!("{:#x}", order_hash(&signed_order, false).unwrap());
    assert_ne!(DEFAULT_ACCEPTED_ORDER_ID, expected_venue_order_id);
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[case::fok_unfilled(
    TimeInForce::Fok,
    "O-FOK-RETRY-AMBIGUOUS-THEN-UNFILLED",
    "order couldn't be fully filled. FOK orders are fully filled or killed."
)]
#[case::fak_no_match(
    TimeInForce::Ioc,
    "O-FAK-RETRY-AMBIGUOUS-THEN-NO-MATCH",
    FAK_NO_MATCH_REASON
)]
#[tokio::test]
async fn test_submit_order_ambiguous_retry_then_immediate_rejection_remains_unknown(
    #[case] time_in_force: TimeInForce,
    #[case] client_order_id: &str,
    #[case] reason: &str,
) {
    let state = TestServerState::default();
    *state.order_post_500_remaining.lock().await = 1;
    state
        .order_response_uses_request_hash
        .store(true, Ordering::Release);
    *state.order_response.lock().await = Some(json!({
        "errorMsg": reason,
        "orderID": DEFAULT_ACCEPTED_ORDER_ID,
        "success": true
    }));

    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client_with_retries(addr, 1);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let order = make_limit_order(
        client_order_id,
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        time_in_force,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();
    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");

    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.order_post_count.lock().await == 2 }
        },
        Duration::from_secs(5),
    )
    .await;

    assert_no_execution_event(&mut rx).await;

    let body = state.last_body.lock().await.clone().unwrap();
    let signed_order: PolymarketOrder = serde_json::from_value(body["order"].clone()).unwrap();
    let expected_venue_order_id = format!("{:#x}", order_hash(&signed_order, false).unwrap());

    assert_ne!(DEFAULT_ACCEPTED_ORDER_ID, expected_venue_order_id);
    assert_eq!(
        *state.open_order_ids.lock().await,
        HashSet::from([expected_venue_order_id])
    );
}

#[rstest]
#[tokio::test]
async fn test_submit_order_5xx_exhausts_retries_submit_outcome_unknown() {
    // Server returns 500 three times. With max_retries=2 the submitter
    // exhausts retries on the third attempt and leaves the submit outcome unknown.
    let state = TestServerState::default();
    *state.order_post_500_remaining.lock().await = 3;
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client_with_retries(addr, 2);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);

    let order = make_limit_order(
        "O-RETRY-EXHAUST",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    let cmd = make_submit_cmd(&order, instrument_id);

    client.submit_order(cmd).unwrap();

    let event = recv_execution_event(&mut rx).await;
    assert_order_event(event, "Submitted");

    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.order_post_count.lock().await == 3 }
        },
        Duration::from_secs(5),
    )
    .await;

    assert_no_execution_event(&mut rx).await;

    // Initial attempt + 2 retries = 3 POSTs, then give up.
    assert_eq!(*state.order_post_count.lock().await, 3);
}

#[rstest]
#[case::tick_tenth("0.1", "0.5", "10", "5000000", "10000000")]
#[case::tick_hundredth("0.01", "0.56", "10", "5600000", "10000000")]
#[case::tick_half_cent("0.005", "0.505", "10", "5050000", "10000000")]
#[case::tick_quarter_cent("0.0025", "0.5025", "20", "10050000", "20000000")]
#[case::tick_thousandth("0.001", "0.961", "10", "9610000", "10000000")]
#[case::tick_ten_thousandth("0.0001", "0.9612", "25", "24030000", "25000000")]
#[tokio::test]
async fn test_submit_order_list_serializes_amount_matrix(
    #[case] tick_size: &str,
    #[case] price: &str,
    #[case] quantity: &str,
    #[case] notional_amount: &str,
    #[case] quantity_amount: &str,
    #[values(
        TimeInForce::Gtc,
        TimeInForce::Gtd,
        TimeInForce::Ioc,
        TimeInForce::Fok
    )]
    time_in_force: TimeInForce,
) {
    let state = TestServerState::default();
    *state.batch_order_response.lock().await = Some(json!([
        {"success": true, "orderID": "0xbatch-order-1", "errorMsg": ""},
        {"success": true, "orderID": "0xbatch-order-2", "errorMsg": ""}
    ]));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_tick(&cache, instrument_id, tick_size, 2);
    let buy = make_limit_order_at_price_and_quantity(
        "O-LIST-AMOUNT-BUY",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        time_in_force,
        Price::from(price),
        Quantity::from(quantity),
    );
    let sell = make_limit_order_at_price_and_quantity(
        "O-LIST-AMOUNT-SELL",
        instrument_id,
        OrderSide::Sell,
        false,
        false,
        false,
        time_in_force,
        Price::from(price),
        Quantity::from(quantity),
    );

    for order in [&buy, &sell] {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    client
        .submit_order_list(make_submit_order_list_cmd(instrument_id, &[buy, sell]))
        .unwrap();
    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.batch_order_post_count.lock().await == 1 }
        },
        Duration::from_secs(5),
    )
    .await;

    let body = state.last_body.lock().await.clone().unwrap();
    let entries = body.as_array().unwrap();
    assert_eq!(entries.len(), 2);

    for (entry, side) in entries.iter().zip([OrderSide::Buy, OrderSide::Sell]) {
        let signed_order = entry.get("order").unwrap();

        let (expected_maker, expected_taker) = match side {
            OrderSide::Buy => (notional_amount, quantity_amount),
            OrderSide::Sell => (quantity_amount, notional_amount),
        };

        assert_eq!(
            signed_order.get("makerAmount").and_then(Value::as_str),
            Some(expected_maker),
        );
        assert_eq!(
            signed_order.get("takerAmount").and_then(Value::as_str),
            Some(expected_taker),
        );
        assert_eq!(
            entry.get("orderType").and_then(Value::as_str),
            Some(polymarket_order_type(time_in_force)),
        );
    }
}

#[rstest]
#[tokio::test]
async fn test_submit_order_list_quantizes_immediate_buys_before_post() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_tick(&cache, instrument_id, "0.001", 6);

    let orders = [
        make_limit_order_at_price_and_quantity(
            "O-LIST-FAK-FRACTIONAL-CENT",
            instrument_id,
            OrderSide::Buy,
            false,
            false,
            false,
            TimeInForce::Ioc,
            Price::from("0.961"),
            Quantity::from("5.00"),
        ),
        make_limit_order_at_price_and_quantity(
            "O-LIST-FOK-FRACTIONAL-CENT",
            instrument_id,
            OrderSide::Buy,
            false,
            false,
            false,
            TimeInForce::Fok,
            Price::from("0.961"),
            Quantity::from("5.00"),
        ),
    ];

    for order in &orders {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    client
        .submit_order_list(make_submit_order_list_cmd(instrument_id, &orders))
        .unwrap();
    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.batch_order_post_count.lock().await == 1 }
        },
        Duration::from_secs(5),
    )
    .await;

    let body = state.last_body.lock().await.clone().unwrap();
    let entries = body.as_array().unwrap();
    assert_eq!(entries.len(), 2);

    for entry in entries {
        let signed_order = entry.get("order").unwrap();
        assert_eq!(
            signed_order.get("makerAmount").and_then(Value::as_str),
            Some("4800000"),
        );
        assert_eq!(
            signed_order.get("takerAmount").and_then(Value::as_str),
            Some("4994790"),
        );
    }
}

#[rstest]
#[tokio::test]
async fn test_submit_order_list_posts_batch_and_accepts_orders(
    #[values("v1", "v2")] version: &str,
) {
    let state = TestServerState::default();
    *state.batch_order_response.lock().await = Some(json!([
        {"success": true, "orderID": "0xbatch-order-1", "errorMsg": ""},
        {"success": true, "orderID": "0xbatch-order-2", "errorMsg": ""}
    ]));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    configure_market_protocol(&mut client, &cache, &state, instrument_id, version).await;
    let other_id = InstrumentId::from(OTHER_INSTRUMENT_ID);
    add_instrument_to_cache_with_token(&cache, other_id, "1");

    let other_version = if version == "v1" { "v2" } else { "v1" };
    configure_market_protocol(&mut client, &cache, &state, other_id, other_version).await;

    let order1 = make_limit_order(
        "O-LIST-1",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    let order2 = make_limit_order(
        "O-LIST-2",
        other_id,
        OrderSide::Sell,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order1.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(order2.clone(), None, None, false)
        .unwrap();

    let cmd = make_submit_order_list_cmd(instrument_id, &[order1, order2]);
    client.submit_order_list(cmd).unwrap();

    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    assert_order_event(recv_execution_event(&mut rx).await, "Accepted");
    assert_order_event(recv_execution_event(&mut rx).await, "Accepted");

    assert_eq!(*state.batch_order_post_count.lock().await, 1);
    assert_eq!(state.last_path.lock().await.as_str(), "/orders");
    let body = state.last_body.lock().await.clone().unwrap();
    let entries = body.as_array().unwrap();
    assert_eq!(entries.len(), 2);

    for entry in entries {
        let signed: PolymarketOrder = serde_json::from_value(entry["order"].clone()).unwrap();
        let protocol = if signed.token_id.as_str() == "1" {
            other_version
        } else {
            version
        };

        let context = OrderSigningContext::new(Some(protocol), false).unwrap();
        let hash = order_hash_with_context(&signed, context).unwrap();
        let signature: alloy_primitives::Signature =
            signed.signature.expose_secret().parse().unwrap();
        assert_eq!(
            format!(
                "{:#x}",
                signature.recover_address_from_prehash(&hash).unwrap()
            ),
            TEST_SIGNER_ADDRESS
        );
        let obj = entry.as_object().unwrap();
        assert!(obj.contains_key("order"), "entry missing `order` field");
        assert!(obj.contains_key("owner"), "entry missing `owner` field");
        assert_eq!(
            obj.get("orderType").and_then(Value::as_str),
            Some("GTC"),
            "entry orderType should be GTC"
        );
        let order = obj.get("order").unwrap().as_object().unwrap();
        assert!(order.contains_key("salt"), "signed order missing `salt`");
        assert!(
            order.contains_key("signature"),
            "signed order missing `signature`"
        );
    }
}

#[rstest]
#[tokio::test]
async fn test_submit_order_list_fok_absent_status_checks_each_leg_concurrently() {
    let state = TestServerState::default();
    *state.batch_order_response.lock().await = Some(json!([
        {"success": true, "orderID": "0xbatch-fok-1", "errorMsg": ""},
        {"success": true, "orderID": "0xbatch-fok-2", "errorMsg": ""}
    ]));
    *state.single_order_response.lock().await = Some(Value::Null);
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);

    let orders: Vec<OrderAny> = (0..2)
        .map(|index| {
            make_limit_order(
                &format!("O-BATCH-FOK-{index}"),
                instrument_id,
                OrderSide::Buy,
                false,
                false,
                false,
                TimeInForce::Fok,
            )
        })
        .collect();

    for order in &orders {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    client
        .submit_order_list(make_submit_order_list_cmd(instrument_id, &orders))
        .unwrap();

    for expected in ["Submitted", "Submitted", "Accepted", "Accepted"] {
        assert_order_event(recv_execution_event(&mut rx).await, expected);
    }

    tokio::time::timeout(Duration::from_secs(7), async {
        wait_until_async(
            || {
                let state = state.clone();
                async move { state.single_order_get_count.load(Ordering::Acquire) == 2 }
            },
            Duration::from_secs(7),
        )
        .await;
    })
    .await
    .expect("batch FOK checks should run concurrently");

    assert_eq!(state.single_order_get_count.load(Ordering::Acquire), 2);
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[case::fok(TimeInForce::Fok)]
#[case::deferred_cancel(TimeInForce::Gtc)]
#[tokio::test]
async fn test_submit_order_list_posts_next_chunk_while_follow_up_pending(
    #[case] time_in_force: TimeInForce,
) {
    let state = TestServerState::default();
    state.batch_order_request_gate.enable();

    let follow_up_gate = if time_in_force == TimeInForce::Fok {
        let mut response = canceled_order_response("0xauto-1-0", "10.0000", "0.0000", "0.5000");
        response["order_type"] = json!("FOK");
        *state.single_order_response.lock().await = Some(response);
        state.single_order_request_gate.clone()
    } else {
        *state.cancel_response.lock().await = Some(json!({
            "canceled": [],
            "not_canceled": {"0xauto-1-0": "cancel refused"}
        }));
        state.cancel_request_gate.clone()
    };

    follow_up_gate.enable();
    let addr = start_mock_server(state.clone()).await;
    let mut config = create_test_exec_config(addr);
    config.http_timeout_secs = 20;
    let (mut client, mut rx, cache) = create_test_execution_client_from_config(config);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);

    let mut orders: Vec<OrderAny> = (0..BATCH_ORDER_LIMIT + 2)
        .map(|index| {
            make_limit_order(
                &format!("O-CHUNK-FOLLOW-UP-{index}"),
                instrument_id,
                OrderSide::Buy,
                false,
                false,
                false,
                if index == 0 {
                    time_in_force
                } else {
                    TimeInForce::Gtc
                },
            )
        })
        .collect();

    for order in &orders {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    client
        .submit_order_list(make_submit_order_list_cmd(instrument_id, &orders))
        .unwrap();

    for order in &orders {
        let submitted = assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
        assert_eq!(submitted.client_order_id(), order.client_order_id());
    }

    wait_until_async(
        || {
            let gate = state.batch_order_request_gate.clone();
            async move { gate.started() == 1 }
        },
        Duration::from_secs(5),
    )
    .await;

    if time_in_force == TimeInForce::Gtc {
        submit_and_pending_cancel(&cache, &mut orders[0]);
        client
            .cancel_order(make_cancel_cmd(
                orders[0].client_order_id().as_str(),
                instrument_id,
            ))
            .unwrap();
    }

    state.batch_order_request_gate.release();

    for (index, order) in orders[..BATCH_ORDER_LIMIT].iter().enumerate() {
        let accepted = assert_order_event(recv_execution_event(&mut rx).await, "Accepted");
        assert_eq!(accepted.client_order_id(), order.client_order_id());
        assert_eq!(
            accepted.venue_order_id(),
            Some(VenueOrderId::from(format!("0xauto-1-{index}")))
        );
    }

    wait_until_async(
        || {
            let post_gate = state.batch_order_request_gate.clone();
            let follow_up_gate = follow_up_gate.clone();
            async move { post_gate.started() == 2 && follow_up_gate.started() == 1 }
        },
        Duration::from_secs(8),
    )
    .await;

    assert_eq!(*state.batch_order_post_count.lock().await, 2);
    assert_no_execution_event(&mut rx).await;
    follow_up_gate.release();

    let expected = if time_in_force == TimeInForce::Fok {
        "Canceled"
    } else {
        "CancelRejected"
    };

    let terminal = assert_order_event(recv_execution_event(&mut rx).await, expected);
    assert_eq!(terminal.client_order_id(), orders[0].client_order_id());
    assert_eq!(
        terminal.venue_order_id(),
        Some(VenueOrderId::from("0xauto-1-0"))
    );

    if let OrderEventAny::CancelRejected(event) = terminal {
        assert_eq!(event.reason.as_str(), "cancel refused");
    }

    state.batch_order_request_gate.release();

    for (index, order) in orders[BATCH_ORDER_LIMIT..].iter().enumerate() {
        let accepted = assert_order_event(recv_execution_event(&mut rx).await, "Accepted");
        assert_eq!(accepted.client_order_id(), order.client_order_id());
        assert_eq!(
            accepted.venue_order_id(),
            Some(VenueOrderId::from(format!("0xauto-2-{index}")))
        );
    }

    assert_no_execution_event(&mut rx).await;
    client.disconnect().await.unwrap();
    assert_eq!(*state.batch_order_post_count.lock().await, 2);
    assert_eq!(
        state.single_order_get_count.load(Ordering::Acquire),
        usize::from(time_in_force == TimeInForce::Fok)
    );
    assert_eq!(
        *state.cancel_delete_count.lock().await,
        usize::from(time_in_force == TimeInForce::Gtc)
    );
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_submit_order_list_posts_next_chunk_while_ambiguous_cancel_pending() {
    let state = TestServerState::default();
    *state.batch_order_response_status.lock().await = StatusCode::INTERNAL_SERVER_ERROR;
    state.batch_order_request_gate.enable();
    state.cancel_request_gate.enable();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);

    let mut orders: Vec<OrderAny> = (0..BATCH_ORDER_LIMIT + 2)
        .map(|index| {
            make_limit_order(
                &format!("O-CHUNK-AMBIGUOUS-{index}"),
                instrument_id,
                OrderSide::Buy,
                false,
                false,
                false,
                TimeInForce::Gtc,
            )
        })
        .collect();

    for order in &orders {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    client
        .submit_order_list(make_submit_order_list_cmd(instrument_id, &orders))
        .unwrap();

    for order in &orders {
        let submitted = assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
        assert_eq!(submitted.client_order_id(), order.client_order_id());
    }

    wait_until_async(
        || {
            let gate = state.batch_order_request_gate.clone();
            async move { gate.started() == 1 }
        },
        Duration::from_secs(5),
    )
    .await;

    let body = state.last_body.lock().await.clone().unwrap();
    let signed_order: PolymarketOrder = serde_json::from_value(body[0]["order"].clone()).unwrap();
    let expected_venue_order_id =
        VenueOrderId::from(format!("{:#x}", order_hash(&signed_order, false).unwrap()));
    *state.cancel_response.lock().await = Some(json!({
        "canceled": [],
        "not_canceled": {(expected_venue_order_id.to_string()): "cancel refused"}
    }));
    submit_and_pending_cancel(&cache, &mut orders[0]);
    client
        .cancel_order(make_cancel_cmd(
            orders[0].client_order_id().as_str(),
            instrument_id,
        ))
        .unwrap();
    state.batch_order_request_gate.release();
    wait_until_async(
        || {
            let state = state.clone();
            async move {
                state.batch_order_request_gate.started() == 2
                    && state.cancel_request_gate.started() == 1
            }
        },
        Duration::from_secs(3),
    )
    .await;

    *state.batch_order_response_status.lock().await = StatusCode::OK;
    state.batch_order_request_gate.release();

    for (index, order) in orders[BATCH_ORDER_LIMIT..].iter().enumerate() {
        let accepted = assert_order_event(recv_execution_event(&mut rx).await, "Accepted");
        assert_eq!(accepted.client_order_id(), order.client_order_id());
        assert_eq!(
            accepted.venue_order_id(),
            Some(VenueOrderId::from(format!("0xauto-2-{index}")))
        );
    }

    let disconnect = client.disconnect();
    tokio::pin!(disconnect);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut disconnect)
            .await
            .is_err()
    );
    state.cancel_request_gate.release();

    let rejected = assert_order_event(recv_execution_event(&mut rx).await, "CancelRejected");
    assert_eq!(rejected.client_order_id(), orders[0].client_order_id());
    assert_eq!(rejected.venue_order_id(), Some(expected_venue_order_id));
    assert_eq!(order_event_reason(&rejected), "cancel refused");
    disconnect.await.unwrap();
    assert_eq!(*state.batch_order_post_count.lock().await, 2);
    assert_eq!(*state.cancel_delete_count.lock().await, 1);
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_submit_order_list_fok_unfilled_error_rejects_immediately() {
    let state = TestServerState::default();
    let reason = "order couldn't be fully filled. FOK orders are fully filled or killed.";
    *state.batch_order_response.lock().await = Some(json!([
        {"success": true, "orderID": "0xbatch-fok-1", "errorMsg": reason},
        {"success": true, "orderID": "0xbatch-fok-2", "errorMsg": reason}
    ]));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);

    let orders: Vec<OrderAny> = (0..2)
        .map(|index| {
            make_limit_order(
                &format!("O-BATCH-FOK-REJECT-{index}"),
                instrument_id,
                OrderSide::Buy,
                false,
                false,
                false,
                TimeInForce::Fok,
            )
        })
        .collect();

    for order in &orders {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    client
        .submit_order_list(make_submit_order_list_cmd(instrument_id, &orders))
        .unwrap();

    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    for _ in 0..2 {
        let rejected = assert_order_event(recv_execution_event(&mut rx).await, "Rejected");
        assert_eq!(order_event_reason(&rejected), reason);
    }

    assert_eq!(state.single_order_get_count.load(Ordering::Acquire), 0);
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_submit_order_list_fak_no_match_rejects_only_failed_leg() {
    let state = TestServerState::default();
    *state.batch_order_response.lock().await = Some(json!([
        {"success": true, "orderID": "0xbatch-fak-rejected", "errorMsg": FAK_NO_MATCH_REASON},
        {
            "success": true,
            "orderID": "0xbatch-fak-matched",
            "status": "matched",
            "errorMsg": FAK_NO_MATCH_REASON
        }
    ]));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);

    let orders: Vec<OrderAny> = ["O-BATCH-FAK-REJECTED", "O-BATCH-FAK-MATCHED"]
        .into_iter()
        .map(|client_order_id| {
            make_limit_order(
                client_order_id,
                instrument_id,
                OrderSide::Buy,
                false,
                false,
                false,
                TimeInForce::Ioc,
            )
        })
        .collect();

    for order in &orders {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    client
        .submit_order_list(make_submit_order_list_cmd(instrument_id, &orders))
        .unwrap();

    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    let rejected = assert_order_event(recv_execution_event(&mut rx).await, "Rejected");
    let accepted = assert_order_event(recv_execution_event(&mut rx).await, "Accepted");

    assert_eq!(
        rejected.client_order_id(),
        ClientOrderId::from("O-BATCH-FAK-REJECTED")
    );
    assert_eq!(order_event_reason(&rejected), FAK_NO_MATCH_REASON);
    assert_eq!(
        accepted.client_order_id(),
        ClientOrderId::from("O-BATCH-FAK-MATCHED")
    );
    assert_eq!(state.single_order_get_count.load(Ordering::Acquire), 0);
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_submit_order_list_matched_fok_status_overrides_error_and_skips_checks() {
    let state = TestServerState::default();
    *state.batch_order_response.lock().await = Some(json!([
        {
            "success": true,
            "orderID": "0xbatch-matched-fok-1",
            "status": "matched",
            "errorMsg": "order couldn't be fully filled. FOK orders are fully filled or killed."
        },
        {
            "success": true,
            "orderID": "0xbatch-matched-fok-2",
            "status": "matched",
            "errorMsg": "order couldn't be fully filled. FOK orders are fully filled or killed."
        }
    ]));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);

    let orders: Vec<OrderAny> = (0..2)
        .map(|index| {
            make_limit_order(
                &format!("O-BATCH-MATCHED-FOK-{index}"),
                instrument_id,
                OrderSide::Buy,
                false,
                false,
                false,
                TimeInForce::Fok,
            )
        })
        .collect();

    for order in &orders {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    client
        .submit_order_list(make_submit_order_list_cmd(instrument_id, &orders))
        .unwrap();

    for expected in ["Submitted", "Submitted", "Accepted", "Accepted"] {
        assert_order_event(recv_execution_event(&mut rx).await, expected);
    }

    assert!(
        tokio::time::timeout(Duration::from_millis(5_500), rx.recv())
            .await
            .is_err(),
        "matched batch FOK statuses must not schedule deferred checks",
    );
    assert_eq!(state.single_order_get_count.load(Ordering::Acquire), 0);
}

#[rstest]
#[case::unsupported_instruction(false)]
#[case::out_of_range_price(true)]
#[tokio::test]
async fn test_submit_order_list_denies_invalid_orders_before_batch_post(
    #[case] out_of_range_price: bool,
) {
    let state = TestServerState::default();
    *state.batch_order_response.lock().await = Some(json!([
        {"success": true, "orderID": "0xbatch-order-1", "errorMsg": ""},
        {"success": true, "orderID": "0xbatch-order-2", "errorMsg": ""}
    ]));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);

    let valid1 = make_limit_order(
        "O-LIST-VALID-1",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );

    let invalid = if out_of_range_price {
        make_limit_order_at_price(
            "O-LIST-INVALID",
            instrument_id,
            OrderSide::Sell,
            false,
            false,
            false,
            TimeInForce::Gtc,
            Price::from("1.01"),
        )
    } else {
        make_limit_order(
            "O-LIST-INVALID",
            instrument_id,
            OrderSide::Sell,
            false,
            false,
            true,
            TimeInForce::Ioc,
        )
    };

    let valid2 = make_limit_order(
        "O-LIST-VALID-2",
        instrument_id,
        OrderSide::Sell,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(valid1.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(invalid.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(valid2.clone(), None, None, false)
        .unwrap();

    let cmd = make_submit_order_list_cmd(instrument_id, &[valid1, invalid, valid2]);
    client.submit_order_list(cmd).unwrap();

    assert_order_event(recv_execution_event(&mut rx).await, "Denied");
    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    assert_order_event(recv_execution_event(&mut rx).await, "Accepted");
    assert_order_event(recv_execution_event(&mut rx).await, "Accepted");

    assert_eq!(*state.batch_order_post_count.lock().await, 1);
    assert_eq!(state.last_path.lock().await.as_str(), "/orders");
    let body = state.last_body.lock().await.clone().unwrap();
    assert_eq!(body.as_array().unwrap().len(), 2);
}

#[rstest]
#[tokio::test]
async fn test_submit_order_list_accepts_prices_at_tick_relative_bounds() {
    let state = TestServerState::default();
    *state.batch_order_response.lock().await = Some(json!([
        {"success": true, "orderID": "0xbatch-order-1", "errorMsg": ""},
        {"success": true, "orderID": "0xbatch-order-2", "errorMsg": ""}
    ]));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);

    // tick=0.0001 -> tick-relative bounds [0.0001, 0.9999]; orders at both bounds submit through
    // the batch path without a local denial and reach the venue POST.
    let at_min = make_limit_order_at_price(
        "O-LIST-MIN",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
        Price::from("0.0001"),
    );
    let at_max = make_limit_order_at_price(
        "O-LIST-MAX",
        instrument_id,
        OrderSide::Sell,
        false,
        false,
        false,
        TimeInForce::Gtc,
        Price::from("0.9999"),
    );
    cache
        .borrow_mut()
        .add_order(at_min.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(at_max.clone(), None, None, false)
        .unwrap();

    let cmd = make_submit_order_list_cmd(instrument_id, &[at_min, at_max]);
    client.submit_order_list(cmd).unwrap();

    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    assert_order_event(recv_execution_event(&mut rx).await, "Accepted");
    assert_order_event(recv_execution_event(&mut rx).await, "Accepted");

    assert_eq!(*state.batch_order_post_count.lock().await, 1);
    let body = state.last_body.lock().await.clone().unwrap();
    assert_eq!(body.as_array().unwrap().len(), 2);
}

#[rstest]
#[tokio::test]
async fn test_submit_order_list_singleton_routes_through_single_order_path() {
    let state = TestServerState::default();
    *state.order_response.lock().await = Some(constructed_order_response("live"));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);

    let valid = make_limit_order(
        "O-LIST-SINGLE-VALID",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    let invalid = make_limit_order(
        "O-LIST-SINGLE-INVALID",
        instrument_id,
        OrderSide::Sell,
        false,
        false,
        true,
        TimeInForce::Ioc,
    );
    cache
        .borrow_mut()
        .add_order(valid.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(invalid.clone(), None, None, false)
        .unwrap();

    let cmd = make_submit_order_list_cmd(instrument_id, &[valid, invalid]);
    client.submit_order_list(cmd).unwrap();

    assert_order_event(recv_execution_event(&mut rx).await, "Denied");
    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    assert_order_event(recv_execution_event(&mut rx).await, "Accepted");

    assert_eq!(*state.batch_order_post_count.lock().await, 0);
    assert_eq!(state.last_path.lock().await.as_str(), "/order");
}

// The leg past the batch limit posts alone to `/order` after the full chunk is accepted
async fn submit_single_leg_order_list(
    client: &PolymarketExecutionClient,
    cache: &Rc<RefCell<Cache>>,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    client_order_id: &str,
    time_in_force: TimeInForce,
) -> OrderAny {
    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(cache, instrument_id);

    let mut orders: Vec<OrderAny> = (0..BATCH_ORDER_LIMIT)
        .map(|i| {
            make_limit_order(
                &format!("O-SINGLE-LEG-BATCH-{i}"),
                instrument_id,
                OrderSide::Buy,
                false,
                false,
                false,
                TimeInForce::Gtc,
            )
        })
        .collect();

    let trailing = make_limit_order(
        client_order_id,
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        time_in_force,
    );
    orders.push(trailing.clone());
    for order in &orders {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    client
        .submit_order_list(make_submit_order_list_cmd(instrument_id, &orders))
        .unwrap();

    for _ in 0..orders.len() {
        assert_order_event(recv_execution_event(rx).await, "Submitted");
    }

    let mut accepted = Vec::with_capacity(BATCH_ORDER_LIMIT);
    for _ in 0..BATCH_ORDER_LIMIT {
        accepted
            .push(assert_order_event(recv_execution_event(rx).await, "Accepted").client_order_id());
    }

    let batch_ids: Vec<ClientOrderId> = orders[..BATCH_ORDER_LIMIT]
        .iter()
        .map(|order| order.client_order_id())
        .collect();
    assert_eq!(accepted, batch_ids);
    trailing
}

#[derive(Clone, Copy, Debug)]
enum SingleLegFailure {
    Ambiguous,
    VenueRejected,
}

#[rstest]
#[case::ambiguous(SingleLegFailure::Ambiguous)]
#[case::venue_rejected(SingleLegFailure::VenueRejected)]
#[tokio::test]
async fn test_submit_order_list_single_leg_http_failure_is_classified(
    #[case] failure: SingleLegFailure,
) {
    let state = TestServerState::default();

    match failure {
        SingleLegFailure::Ambiguous => {
            *state.order_response_status.lock().await = StatusCode::INTERNAL_SERVER_ERROR;
        }
        SingleLegFailure::VenueRejected => {
            *state.order_response_status.lock().await = StatusCode::BAD_REQUEST;
            *state.order_response.lock().await =
                Some(json!({"error": "not enough balance / allowance"}));
        }
    }

    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let order = submit_single_leg_order_list(
        &client,
        &cache,
        &mut rx,
        "O-SINGLE-LEG-FAILURE",
        TimeInForce::Gtc,
    )
    .await;

    match failure {
        SingleLegFailure::Ambiguous => {
            // The outcome stays unknown: no rejection, and reports fail until it resolves
            assert_no_execution_event(&mut rx).await;
            let mass_status = client.generate_mass_status(None).await;
            assert_eq!(
                mass_status.unwrap_err().to_string(),
                "cannot generate mass status: 1 Polymarket order(s) have an unknown submit outcome"
            );
        }
        SingleLegFailure::VenueRejected => {
            let rejected = assert_order_event(recv_execution_event(&mut rx).await, "Rejected");
            assert_eq!(
                order_event_reason(&rejected),
                "not enough balance / allowance"
            );
            assert_eq!(rejected.client_order_id(), order.client_order_id());
            assert_no_execution_event(&mut rx).await;
        }
    }

    assert_eq!(*state.order_post_count.lock().await, 1);
    assert_eq!(*state.batch_order_post_count.lock().await, 1);
}

#[rstest]
#[tokio::test]
async fn test_submit_order_list_completes_cancel_while_single_chunk_pending() {
    let state = TestServerState::default();
    *state.order_response.lock().await = Some(constructed_order_response("live"));
    *state.cancel_response.lock().await = Some(json!({
        "canceled": [],
        "not_canceled": {"0xauto-1-0": "cancel refused"}
    }));
    state.batch_order_request_gate.enable();
    state.order_request_gate.enable();
    state.cancel_request_gate.enable();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();
    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");

    let trailing = {
        let submit = submit_single_leg_order_list(
            &client,
            &cache,
            &mut rx,
            "O-CHUNK-SINGLE-CANCEL",
            TimeInForce::Gtc,
        );
        tokio::pin!(submit);
        tokio::select! {
            _ = &mut submit => panic!("first chunk must stay blocked before acknowledgment"),
            () = wait_until_async(
                || {
                    let gate = state.batch_order_request_gate.clone();
                    async move { gate.started() == 1 }
                },
                Duration::from_secs(5),
            ) => {}
        }
        let mut first = cache
            .borrow()
            .order_owned(&ClientOrderId::from("O-SINGLE-LEG-BATCH-0"))
            .unwrap();
        submit_and_pending_cancel(&cache, &mut first);
        client
            .cancel_order(make_cancel_cmd("O-SINGLE-LEG-BATCH-0", instrument_id))
            .unwrap();
        state.batch_order_request_gate.release();
        submit.await
    };

    wait_until_async(
        || {
            let state = state.clone();
            async move {
                state.order_request_gate.started() == 1 && state.cancel_request_gate.started() == 1
            }
        },
        Duration::from_secs(3),
    )
    .await;

    state.cancel_request_gate.release();

    let rejected = assert_order_event(recv_execution_event(&mut rx).await, "CancelRejected");
    assert_eq!(
        rejected.client_order_id(),
        ClientOrderId::from("O-SINGLE-LEG-BATCH-0")
    );
    assert_eq!(
        rejected.venue_order_id(),
        Some(VenueOrderId::from("0xauto-1-0"))
    );
    assert_eq!(order_event_reason(&rejected), "cancel refused");
    assert_no_execution_event(&mut rx).await;
    state.order_request_gate.release();

    let accepted = assert_order_event(recv_execution_event(&mut rx).await, "Accepted");
    assert_eq!(accepted.client_order_id(), trailing.client_order_id());
    assert_eq!(
        accepted.venue_order_id(),
        Some(VenueOrderId::from(DEFAULT_ACCEPTED_ORDER_ID))
    );
    client.disconnect().await.unwrap();
    assert_eq!(*state.batch_order_post_count.lock().await, 1);
    assert_eq!(*state.order_post_count.lock().await, 1);
    assert_eq!(*state.cancel_delete_count.lock().await, 1);
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_submit_order_list_single_leg_executes_cancel_deferred_during_post() {
    let state = TestServerState::default();
    *state.order_response.lock().await = Some(constructed_order_response("live"));
    *state.cancel_response.lock().await = Some(json!({
        "canceled": [DEFAULT_ACCEPTED_ORDER_ID],
        "not_canceled": {}
    }));
    state.order_request_gate.enable();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let mut order = submit_single_leg_order_list(
        &client,
        &cache,
        &mut rx,
        "O-SINGLE-LEG-DEFERRED-CANCEL",
        TimeInForce::Gtc,
    )
    .await;
    wait_until_async(
        || {
            let gate = state.order_request_gate.clone();
            async move { gate.started() == 1 }
        },
        Duration::from_secs(5),
    )
    .await;

    // The engine marks the order pending cancel before the adapter defers the request
    submit_and_pending_cancel(&cache, &mut order);
    client
        .cancel_order(make_cancel_cmd(
            "O-SINGLE-LEG-DEFERRED-CANCEL",
            InstrumentId::from("TEST-TOKEN.POLYMARKET"),
        ))
        .unwrap();
    let before_release = *state.cancel_delete_count.lock().await;
    state.order_request_gate.release();

    let accepted = assert_order_event(recv_execution_event(&mut rx).await, "Accepted");
    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.cancel_delete_count.lock().await == 1 }
        },
        Duration::from_secs(5),
    )
    .await;

    // A successful cancel emits nothing here; the venue's WebSocket update closes the order
    assert_eq!(before_release, 0);
    assert_eq!(
        accepted.venue_order_id(),
        Some(VenueOrderId::from(DEFAULT_ACCEPTED_ORDER_ID))
    );
    assert_eq!(*state.cancel_delete_count.lock().await, 1);
    assert_eq!(
        state.last_body.lock().await.clone(),
        Some(json!({"orderID": DEFAULT_ACCEPTED_ORDER_ID})),
    );
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[case::standalone(false)]
#[case::batch_remainder(true)]
#[tokio::test]
async fn test_unknown_limit_submit_executes_deferred_cancel(#[case] batch_remainder: bool) {
    let state = TestServerState::default();
    *state.order_response_status.lock().await = StatusCode::INTERNAL_SERVER_ERROR;
    state.order_request_gate.enable();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();
    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");

    let mut order = if batch_remainder {
        submit_single_leg_order_list(
            &client,
            &cache,
            &mut rx,
            "O-UNKNOWN-DEFERRED-CANCEL",
            TimeInForce::Gtc,
        )
        .await
    } else {
        add_instrument_to_cache(&cache, instrument_id);
        let order = make_limit_order(
            "O-UNKNOWN-DEFERRED-CANCEL",
            instrument_id,
            OrderSide::Buy,
            false,
            false,
            false,
            TimeInForce::Gtc,
        );
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        client
            .submit_order(make_submit_cmd(&order, instrument_id))
            .unwrap();
        let submitted = assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
        assert_eq!(submitted.client_order_id(), order.client_order_id());
        order
    };

    wait_until_async(
        || {
            let gate = state.order_request_gate.clone();
            async move { gate.started() == 1 }
        },
        Duration::from_secs(5),
    )
    .await;

    let request = state.last_body.lock().await.clone().unwrap();
    let signed_order: PolymarketOrder = serde_json::from_value(request["order"].clone()).unwrap();
    let expected_venue_order_id = format!("{:#x}", order_hash(&signed_order, false).unwrap());
    *state.cancel_response.lock().await = Some(json!({
        "canceled": [expected_venue_order_id],
        "not_canceled": {}
    }));
    submit_and_pending_cancel(&cache, &mut order);
    client
        .cancel_order(make_cancel_cmd(
            order.client_order_id().as_str(),
            instrument_id,
        ))
        .unwrap();
    let cancels_before_response = *state.cancel_delete_count.lock().await;
    state.order_request_gate.release();
    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.cancel_delete_count.lock().await == 1 }
        },
        Duration::from_secs(5),
    )
    .await;

    client.disconnect().await.unwrap();

    assert_eq!(cancels_before_response, 0);
    assert_eq!(*state.order_post_count.lock().await, 1);
    assert_eq!(
        *state.batch_order_post_count.lock().await,
        usize::from(batch_remainder)
    );
    assert_eq!(*state.cancel_delete_count.lock().await, 1);
    assert_eq!(
        state.last_body.lock().await.clone(),
        Some(json!({"orderID": expected_venue_order_id})),
    );
    assert_eq!(
        client
            .generate_mass_status(None)
            .await
            .unwrap_err()
            .to_string(),
        "cannot generate mass status: 1 Polymarket order(s) have an unknown submit outcome",
    );
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_submit_order_list_single_leg_fok_checks_order_status() {
    let state = TestServerState::default();
    *state.order_response.lock().await = Some(json!({
        "success": true,
        "orderID": DEFAULT_ACCEPTED_ORDER_ID,
        "errorMsg": ""
    }));
    *state.single_order_response.lock().await = Some(Value::Null);
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let order = submit_single_leg_order_list(
        &client,
        &cache,
        &mut rx,
        "O-SINGLE-LEG-FOK",
        TimeInForce::Fok,
    )
    .await;
    let accepted = assert_order_event(recv_execution_event(&mut rx).await, "Accepted");
    wait_until_async(
        || {
            let state = state.clone();
            async move { state.single_order_get_count.load(Ordering::Acquire) == 1 }
        },
        Duration::from_secs(7),
    )
    .await;

    assert_eq!(accepted.client_order_id(), order.client_order_id());
    assert_eq!(state.single_order_get_count.load(Ordering::Acquire), 1);
    assert_eq!(*state.batch_order_post_count.lock().await, 1);
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_submit_order_list_normalizes_signed_limit_quantities() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);

    let orders = [
        make_limit_order_at_price_and_quantity(
            "O-LIST-SIGNED-BUY",
            instrument_id,
            OrderSide::Buy,
            false,
            false,
            false,
            TimeInForce::Gtc,
            Price::new(0.50, 4),
            Quantity::from("23.456"),
        ),
        make_limit_order_at_price_and_quantity(
            "O-LIST-SIGNED-SELL",
            instrument_id,
            OrderSide::Sell,
            false,
            false,
            false,
            TimeInForce::Gtc,
            Price::new(0.50, 4),
            Quantity::from("23.456"),
        ),
    ];

    for order in &orders {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    client
        .submit_order_list(make_submit_order_list_cmd(instrument_id, &orders))
        .unwrap();

    for expected in [
        "Submitted",
        "Submitted",
        "Updated",
        "Updated",
        "Accepted",
        "Accepted",
    ] {
        let event = assert_order_event(recv_execution_event(&mut rx).await, expected);
        if let OrderEventAny::Updated(updated) = &event {
            assert_eq!(updated.quantity.as_decimal(), dec!(23.45));
            assert!(!updated.is_quote_quantity);
        }

        cache.borrow_mut().update_order(&event).unwrap();
    }

    for order in &orders {
        assert_eq!(
            cache
                .borrow()
                .order(&order.client_order_id())
                .unwrap()
                .quantity()
                .as_decimal(),
            dec!(23.45),
        );
    }
}

#[rstest]
#[tokio::test]
async fn test_submit_order_list_signs_and_normalizes_collateral_limit_buys() {
    let state = TestServerState::default();
    *state.batch_order_response.lock().await = Some(json!([
        {"success": true, "orderID": "0xcollateral-batch-1", "errorMsg": ""},
        {"success": true, "orderID": "0xcollateral-batch-2", "errorMsg": ""}
    ]));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_tick(&cache, instrument_id, "0.0025", 6);

    let orders = [
        make_limit_order_at_price_and_quantity(
            "O-LIST-COLLATERAL-1",
            instrument_id,
            OrderSide::Buy,
            false,
            true,
            false,
            TimeInForce::Gtc,
            Price::from("0.5025"),
            Quantity::from("10.059"),
        ),
        make_limit_order_at_price_and_quantity(
            "O-LIST-COLLATERAL-2",
            instrument_id,
            OrderSide::Buy,
            false,
            true,
            false,
            TimeInForce::Gtc,
            Price::from("0.5025"),
            Quantity::from("4.029"),
        ),
    ];

    for order in &orders {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    client
        .submit_order_list(make_submit_order_list_cmd(instrument_id, &orders))
        .unwrap();

    for expected in ["Submitted", "Submitted"] {
        let event = assert_order_event(recv_execution_event(&mut rx).await, expected);
        cache.borrow_mut().update_order(&event).unwrap();
    }

    for expected_quantity in [dec!(20), dec!(8)] {
        let event = assert_order_event(recv_execution_event(&mut rx).await, "Updated");

        let OrderEventAny::Updated(updated) = &event else {
            unreachable!()
        };

        assert_eq!(updated.quantity.as_decimal(), expected_quantity);
        assert!(!updated.is_quote_quantity);
        cache.borrow_mut().update_order(&event).unwrap();
    }

    for expected in ["Accepted", "Accepted"] {
        let event = assert_order_event(recv_execution_event(&mut rx).await, expected);
        cache.borrow_mut().update_order(&event).unwrap();
    }

    for (order, expected_quantity) in orders.iter().zip([dec!(20), dec!(8)]) {
        let cached_order = cache
            .borrow()
            .order(&order.client_order_id())
            .unwrap()
            .clone();
        assert_eq!(cached_order.quantity().as_decimal(), expected_quantity);
        assert!(!cached_order.is_quote_quantity());
    }

    assert_eq!(*state.batch_order_post_count.lock().await, 1);
    let body = state.last_body.lock().await.clone().unwrap();
    let entries = body.as_array().unwrap();
    assert_eq!(entries.len(), 2);

    for (entry, (expected_maker, expected_taker)) in entries
        .iter()
        .zip([("10050000", "20000000"), ("4020000", "8000000")])
    {
        let signed_order = entry.get("order").unwrap();
        assert_eq!(
            signed_order.get("makerAmount").and_then(Value::as_str),
            Some(expected_maker),
        );
        assert_eq!(
            signed_order.get("takerAmount").and_then(Value::as_str),
            Some(expected_taker),
        );
    }
}

#[rstest]
#[tokio::test]
async fn test_submit_order_list_preserves_valid_orders_after_preparation_failure() {
    let state = TestServerState::default();
    *state.batch_order_response.lock().await = Some(json!([
        {"success": true, "orderID": "0xprepared-first", "errorMsg": ""},
        {"success": true, "orderID": "0xprepared-last", "errorMsg": ""}
    ]));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();
    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_tick(&cache, instrument_id, "0.01", 2);

    let orders = [
        ("O-PREPARED-FIRST", OrderSide::Buy, false, "0.50", "10.00"),
        ("O-PREPARE-FAILURE", OrderSide::Buy, true, "0.56", "0.07"),
        ("O-PREPARED-LAST", OrderSide::Sell, false, "0.60", "20.00"),
    ]
    .map(|(client_order_id, side, quote_quantity, price, quantity)| {
        make_limit_order_at_price_and_quantity(
            client_order_id,
            instrument_id,
            side,
            false,
            quote_quantity,
            false,
            TimeInForce::Gtc,
            Price::from(price),
            Quantity::from(quantity),
        )
    });

    for order in &orders {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    client
        .submit_order_list(make_submit_order_list_cmd(instrument_id, &orders))
        .unwrap();

    for order in &orders {
        let submitted = assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
        assert_eq!(submitted.client_order_id(), order.client_order_id());
    }

    let rejected = assert_order_event(recv_execution_event(&mut rx).await, "Rejected");
    let first = assert_order_event(recv_execution_event(&mut rx).await, "Accepted");
    let last = assert_order_event(recv_execution_event(&mut rx).await, "Accepted");

    assert_eq!(rejected.client_order_id(), orders[1].client_order_id());
    assert_eq!(
        order_event_reason(&rejected),
        "Signed limit order share quantity 0.125 cannot be represented exactly at instrument size precision 2",
    );
    assert_eq!(first.client_order_id(), orders[0].client_order_id());
    assert_eq!(
        first.venue_order_id(),
        Some(VenueOrderId::from("0xprepared-first"))
    );
    assert_eq!(last.client_order_id(), orders[2].client_order_id());
    assert_eq!(
        last.venue_order_id(),
        Some(VenueOrderId::from("0xprepared-last"))
    );
    assert_eq!(*state.order_post_count.lock().await, 0);
    assert_eq!(*state.batch_order_post_count.lock().await, 1);
    let body = state.last_body.lock().await.clone().unwrap();
    let entries = body.as_array().unwrap();
    assert_eq!(entries.len(), 2);

    for (entry, (maker_amount, taker_amount, side)) in entries.iter().zip([
        ("5000000", "10000000", "BUY"),
        ("20000000", "12000000", "SELL"),
    ]) {
        assert_eq!(entry["order"]["makerAmount"], maker_amount);
        assert_eq!(entry["order"]["takerAmount"], taker_amount);
        assert_eq!(entry["order"]["side"], side);
    }

    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_submit_order_list_denies_invalid_collateral_limit_orders_before_post() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");

    let orders = [
        make_limit_order_at_price_and_quantity(
            "O-LIST-COLLATERAL-SELL",
            instrument_id,
            OrderSide::Sell,
            false,
            true,
            false,
            TimeInForce::Gtc,
            Price::from("0.50"),
            Quantity::from("10"),
        ),
        make_limit_order_at_price_and_quantity(
            "O-LIST-COLLATERAL-BELOW-CENT",
            instrument_id,
            OrderSide::Buy,
            false,
            true,
            false,
            TimeInForce::Gtc,
            Price::from("0.50"),
            Quantity::from("0.009"),
        ),
    ];

    for order in &orders {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    client
        .submit_order_list(make_submit_order_list_cmd(instrument_id, &orders))
        .unwrap();

    let denied = assert_order_event(rx.try_recv().unwrap(), "Denied");
    assert_eq!(order_event_reason(&denied), "UNSUPPORTED_QUOTE_QUANTITY");
    let denied = assert_order_event(rx.try_recv().unwrap(), "Denied");
    assert_eq!(
        order_event_reason(&denied),
        "VALIDATION_FAILED: Polymarket limit order amount 0.009 pUSD truncates to zero at 2 decimal places",
    );
    assert_eq!(*state.order_post_count.lock().await, 0);
    assert_eq!(*state.batch_order_post_count.lock().await, 0);
}

#[rstest]
#[tokio::test]
async fn test_submit_order_list_rejects_failed_batch_response_entry() {
    let state = TestServerState::default();
    *state.batch_order_response.lock().await = Some(json!([
        {"success": false, "orderID": null, "errorMsg": "batch rejection"},
        {"success": true, "orderID": "0xbatch-order-2", "errorMsg": ""}
    ]));
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);

    let order1 = make_limit_order(
        "O-LIST-REJECT-1",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    let order2 = make_limit_order(
        "O-LIST-REJECT-2",
        instrument_id,
        OrderSide::Sell,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order1.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(order2.clone(), None, None, false)
        .unwrap();

    let cmd = make_submit_order_list_cmd(instrument_id, &[order1, order2]);
    client.submit_order_list(cmd).unwrap();

    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    assert_order_event(recv_execution_event(&mut rx).await, "Rejected");
    assert_order_event(recv_execution_event(&mut rx).await, "Accepted");
}

#[rstest]
#[case::omitted(&["first"], true, false)]
#[case::empty_id(&["first", ""], true, false)]
#[case::whitespace_id(&["first", " \t"], true, false)]
#[case::duplicate(&["first", "first"], true, false)]
#[case::missing_first(&["second"], false, false)]
#[case::swapped(&["second", "first"], false, false)]
#[case::short_opaque(&["opaque"], false, false)]
#[case::duplicate_opaque(&["opaque", "opaque"], false, false)]
#[case::short_rejection(&["reject"], false, false)]
#[case::misaligned_rejection(&["reject", "first"], false, false)]
#[case::cancel_before_reply(&["second"], false, true)]
#[tokio::test]
async fn test_submit_order_list_leaves_ambiguous_batch_orders_submitted(
    #[case] reply_ids: &[&str],
    #[case] first_accepted: bool,
    #[case] cancel_before_reply: bool,
) {
    let state = TestServerState::default();
    state.batch_order_request_gate.enable();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);

    let order1 = make_limit_order(
        "O-LIST-MISSING-1",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    let order2 = make_limit_order(
        "O-LIST-MISSING-2",
        instrument_id,
        OrderSide::Sell,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order1.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(order2.clone(), None, None, false)
        .unwrap();

    let cmd = make_submit_order_list_cmd(instrument_id, &[order1, order2]);
    client.submit_order_list(cmd).unwrap();

    let submitted1 = assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    let submitted2 = assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    cache.borrow_mut().update_order(&submitted1).unwrap();
    let submitted_order2 = cache.borrow_mut().update_order(&submitted2).unwrap();
    wait_until_async(
        || async { state.batch_order_request_gate.started() == 1 },
        Duration::from_secs(5),
    )
    .await;
    let body = state.last_body.lock().await.clone().unwrap();
    let signed_id = |index: usize| {
        let order: PolymarketOrder = serde_json::from_value(body[index]["order"].clone()).unwrap();
        VenueOrderId::from(format!("{:#x}", order_hash(&order, false).unwrap()).as_str())
    };

    let first_id = signed_id(0);
    let expected_venue_order_id = signed_id(1);

    let responses = reply_ids
        .iter()
        .map(|id| match *id {
            "reject" => json!({"success": false, "orderID": "", "errorMsg": "order rejected"}),
            id => {
                let order_id = match id {
                    "first" => first_id.as_str(),
                    "second" => expected_venue_order_id.as_str(),
                    value => value,
                };

                json!({"success": true, "orderID": order_id, "errorMsg": ""})
            }
        })
        .collect();

    *state.batch_order_response.lock().await = Some(Value::Array(responses));
    *state.cancel_response.lock().await = Some(json!({
        "canceled": [expected_venue_order_id.to_string()],
        "not_canceled": {}
    }));

    let cancel_second_order = || {
        let pending_cancel = OrderPendingCancel::new(
            submitted_order2.trader_id(),
            submitted_order2.strategy_id(),
            submitted_order2.instrument_id(),
            submitted_order2.client_order_id(),
            Some(AccountId::from("POLYMARKET-001")),
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
            false,
            None,
            None,
        );

        cache
            .borrow_mut()
            .update_order(&OrderEventAny::PendingCancel(pending_cancel))
            .unwrap();

        client
            .cancel_order(make_cancel_cmd("O-LIST-MISSING-2", instrument_id))
            .unwrap();
    };

    if cancel_before_reply {
        cancel_second_order();
        assert_eq!(*state.cancel_delete_count.lock().await, 0);
    }

    state.batch_order_request_gate.release();

    if first_accepted {
        let accepted = assert_order_event(recv_execution_event(&mut rx).await, "Accepted");
        assert_eq!(accepted.client_order_id(), submitted1.client_order_id());
        assert_eq!(accepted.venue_order_id(), Some(first_id));
    }

    let unknown_count = if first_accepted { 1 } else { 2 };
    let expected_error = format!(
        "cannot generate mass status: {unknown_count} Polymarket order(s) have an unknown submit outcome"
    );
    wait_until_async(
        || async {
            client
                .generate_mass_status(None)
                .await
                .is_err_and(|e| e.to_string() == expected_error)
        },
        Duration::from_secs(5),
    )
    .await;

    let pending_event = rx.try_recv();
    assert!(
        matches!(
            pending_event,
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ),
        "Expected no execution event, was {pending_event:?}"
    );

    if !cancel_before_reply {
        cancel_second_order();
    }

    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.cancel_delete_count.lock().await == 1 }
        },
        Duration::from_secs(1),
    )
    .await;

    client.disconnect().await.unwrap();
    assert_eq!(*state.cancel_delete_count.lock().await, 1);

    let cancel_body = state.last_body.lock().await.clone().unwrap();
    assert_eq!(
        cancel_body["orderID"],
        Value::String(expected_venue_order_id.to_string()),
    );
}

#[rstest]
#[tokio::test]
async fn test_submit_order_list_does_not_retry_batch_post_on_http_error() {
    let state = TestServerState::default();
    *state.batch_order_response_status.lock().await = StatusCode::INTERNAL_SERVER_ERROR;
    *state.batch_order_response.lock().await = Some(json!({"error": "batch submit failed"}));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client_with_retries(addr, 2);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);

    let order1 = make_limit_order(
        "O-LIST-ERR-1",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    let order2 = make_limit_order(
        "O-LIST-ERR-2",
        instrument_id,
        OrderSide::Sell,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order1.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(order2.clone(), None, None, false)
        .unwrap();

    let cmd = make_submit_order_list_cmd(instrument_id, &[order1, order2]);
    client.submit_order_list(cmd).unwrap();

    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");

    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.batch_order_post_count.lock().await == 1 }
        },
        Duration::from_secs(5),
    )
    .await;

    assert_no_execution_event(&mut rx).await;

    // Confirm no background retry fires after the unknown outcome.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(*state.batch_order_post_count.lock().await, 1);
    assert!(
        rx.try_recv().is_err(),
        "no further events expected after unknown batch outcome"
    );
}

#[rstest]
#[tokio::test]
async fn test_submit_order_list_transport_failure_stays_unknown() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (requests, mut captured) = tokio::sync::mpsc::unbounded_channel();

    let peer = tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                assert_ne!(stream.read_line(&mut headers).await.unwrap(), 0);
            }

            let request_line = headers.lines().next().unwrap();
            if !request_line.starts_with("POST ") {
                continue;
            }

            let content_length: usize = headers
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .unwrap()
                .1
                .trim()
                .parse()
                .unwrap();
            let mut body = vec![0; content_length];
            stream.read_exact(&mut body).await.unwrap();
            let orders: Vec<Value> = serde_json::from_slice(&body).unwrap();
            requests
                .send((request_line.to_owned(), orders.len()))
                .unwrap();
        }
    });

    let (mut client, mut rx, cache) = create_test_execution_client_with_retries(addr, 2);
    client.start().unwrap();
    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);

    let orders = [("O-LOST-1", OrderSide::Buy), ("O-LOST-2", OrderSide::Sell)].map(|(id, side)| {
        make_limit_order(
            id,
            instrument_id,
            side,
            false,
            false,
            false,
            TimeInForce::Gtc,
        )
    });

    for order in &orders {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    client
        .submit_order_list(make_submit_order_list_cmd(instrument_id, &orders))
        .unwrap();

    for order in &orders {
        let submitted = assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
        assert_eq!(submitted.client_order_id(), order.client_order_id());
        cache.borrow_mut().update_order(&submitted).unwrap();
    }

    let request = tokio::time::timeout(Duration::from_secs(5), captured.recv())
        .await
        .unwrap()
        .unwrap();
    let expected =
        "cannot generate mass status: 2 Polymarket order(s) have an unknown submit outcome";
    wait_until_async(
        || async {
            client
                .generate_mass_status(None)
                .await
                .is_err_and(|e| e.to_string() == expected)
        },
        Duration::from_secs(5),
    )
    .await;

    client.disconnect().await.unwrap();

    assert_eq!(request, ("POST /orders HTTP/1.1".to_string(), 2));
    assert!(matches!(
        captured.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
    assert!(matches!(
        rx.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
    peer.abort();
}

#[rstest]
#[tokio::test]
async fn test_submit_order_list_routes_market_order_through_single_path() {
    let state = TestServerState::default();
    *state.order_response.lock().await = Some(constructed_order_response("live"));
    *state.batch_order_response.lock().await = Some(json!([
        {"success": true, "orderID": "0xmix-limit-1", "errorMsg": ""},
        {"success": true, "orderID": "0xmix-limit-2", "errorMsg": ""}
    ]));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);

    let market = make_market_order("O-MIX-MKT", instrument_id, OrderSide::Sell, false);
    let limit1 = make_limit_order(
        "O-MIX-LIM-1",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    let limit2 = make_limit_order(
        "O-MIX-LIM-2",
        instrument_id,
        OrderSide::Sell,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );

    for order in [&market, &limit1, &limit2] {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    let cmd = make_submit_order_list_cmd(
        instrument_id,
        &[market.clone(), limit1.clone(), limit2.clone()],
    );
    client.submit_order_list(cmd).unwrap();

    // Market and batch paths spawn independent tasks, so collect events and
    // group them rather than asserting a total order across both tasks.
    let mut submitted = Vec::new();
    let mut accepted = Vec::new();

    for _ in 0..6 {
        let event = recv_execution_event(&mut rx).await;
        match event {
            ExecutionEvent::Order(OrderEventAny::Submitted(e)) => submitted.push(e),
            ExecutionEvent::Order(OrderEventAny::Accepted(e)) => accepted.push(e),
            other => panic!("Unexpected event: {other:?}"),
        }
    }

    assert_eq!(submitted.len(), 3, "one Submitted per order in the list");
    assert_eq!(accepted.len(), 3, "one Accepted per order in the list");

    let submitted_ids: HashSet<String> = submitted
        .iter()
        .map(|e| e.client_order_id.to_string())
        .collect();
    assert!(submitted_ids.contains("O-MIX-MKT"));
    assert!(submitted_ids.contains("O-MIX-LIM-1"));
    assert!(submitted_ids.contains("O-MIX-LIM-2"));

    assert_eq!(
        *state.order_post_count.lock().await,
        1,
        "market order must go through POST /order"
    );
    assert_eq!(
        *state.batch_order_post_count.lock().await,
        1,
        "limit orders must go through POST /orders"
    );
    let body = state.last_body.lock().await.clone().unwrap();
    // last_body races between the two handlers; either handler's body is
    // valid, so assert whichever shape we got is well-formed.
    match body {
        Value::Array(ref entries) => assert_eq!(entries.len(), 2),
        Value::Object(ref obj) => assert!(obj.contains_key("order")),
        other => panic!("unexpected last_body shape: {other:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_submit_order_list_preserves_rejected_reason_from_batch_response() {
    let state = TestServerState::default();
    *state.batch_order_response.lock().await = Some(json!([
        {"success": false, "orderID": null, "errorMsg": "insufficient balance"},
        {"success": true, "orderID": "0xreason-2", "errorMsg": ""}
    ]));
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);

    let order1 = make_limit_order(
        "O-LIST-REASON-1",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    let order2 = make_limit_order(
        "O-LIST-REASON-2",
        instrument_id,
        OrderSide::Sell,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order1.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(order2.clone(), None, None, false)
        .unwrap();

    let cmd = make_submit_order_list_cmd(instrument_id, &[order1, order2]);
    client.submit_order_list(cmd).unwrap();

    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    let rejected = assert_order_event(recv_execution_event(&mut rx).await, "Rejected");
    assert_order_event(recv_execution_event(&mut rx).await, "Accepted");

    let reason = order_event_reason(&rejected);
    assert!(
        reason.contains("insufficient balance"),
        "Rejected reason should preserve errorMsg, was {reason}"
    );
}

#[rstest]
#[tokio::test]
async fn test_submit_order_list_version_mismatch_response_is_actionable() {
    let state = TestServerState::default();
    *state.batch_order_response.lock().await = Some(json!([
        {"success": false, "orderID": null, "errorMsg": "order_version_mismatch"},
        {"success": true, "orderID": "0xversion-match-2", "errorMsg": ""}
    ]));
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let order1 = make_limit_order(
        "O-LIST-VERSION-MISMATCH-1",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    let order2 = make_limit_order(
        "O-LIST-VERSION-MISMATCH-2",
        instrument_id,
        OrderSide::Sell,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order1.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(order2.clone(), None, None, false)
        .unwrap();

    client
        .submit_order_list(make_submit_order_list_cmd(instrument_id, &[order1, order2]))
        .unwrap();

    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    let rejected = assert_order_event(recv_execution_event(&mut rx).await, "Rejected");
    assert_order_event(recv_execution_event(&mut rx).await, "Accepted");

    assert_eq!(
        order_event_reason(&rejected),
        "Polymarket CLOB order format mismatch; expected CTFExchangeV2 orders"
    );
}

#[rstest]
#[tokio::test]
async fn test_submit_order_list_http_version_mismatch_rejects_every_order() {
    let state = TestServerState::default();
    *state.batch_order_response_status.lock().await = StatusCode::BAD_REQUEST;
    *state.batch_order_response.lock().await = Some(json!({"error": "order_version_mismatch"}));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let order1 = make_limit_order(
        "O-LIST-HTTP-VERSION-MISMATCH-1",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    let order2 = make_limit_order(
        "O-LIST-HTTP-VERSION-MISMATCH-2",
        instrument_id,
        OrderSide::Sell,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order1.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(order2.clone(), None, None, false)
        .unwrap();

    client
        .submit_order_list(make_submit_order_list_cmd(instrument_id, &[order1, order2]))
        .unwrap();

    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    let rejected1 = assert_order_event(recv_execution_event(&mut rx).await, "Rejected");
    let rejected2 = assert_order_event(recv_execution_event(&mut rx).await, "Rejected");

    assert_eq!(
        order_event_reason(&rejected1),
        "Polymarket CLOB order format mismatch; expected CTFExchangeV2 orders"
    );
    assert_eq!(
        order_event_reason(&rejected2),
        "Polymarket CLOB order format mismatch; expected CTFExchangeV2 orders"
    );
    assert_eq!(*state.batch_order_post_count.lock().await, 1);
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[case::unknown_client_id("unknown")]
#[case::closed_order("closed")]
#[case::unsupported_order_type("unsupported")]
#[case::missing_instrument("missing_instrument")]
#[tokio::test]
async fn test_submit_order_list_filters_out_ineligible_entries(#[case] kind: &str) {
    let state = TestServerState::default();
    *state.batch_order_response.lock().await = Some(json!([
        {"success": true, "orderID": "0xfilter-1", "errorMsg": ""},
        {"success": true, "orderID": "0xfilter-2", "errorMsg": ""}
    ]));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);

    let valid1 = make_limit_order(
        "O-FILTER-VALID-1",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    let valid2 = make_limit_order(
        "O-FILTER-VALID-2",
        instrument_id,
        OrderSide::Sell,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(valid1.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(valid2.clone(), None, None, false)
        .unwrap();

    let ineligible = match kind {
        "unknown" => {
            // Build an order without inserting it into the cache.
            make_limit_order(
                "O-FILTER-UNKNOWN",
                instrument_id,
                OrderSide::Buy,
                false,
                false,
                false,
                TimeInForce::Gtc,
            )
        }
        "closed" => {
            let closed = make_closed_limit_order("O-FILTER-CLOSED", instrument_id, OrderSide::Buy);
            cache
                .borrow_mut()
                .add_order(closed.clone(), None, None, false)
                .unwrap();
            closed
        }
        "unsupported" => {
            let stop = make_stop_market_order("O-FILTER-STOP", instrument_id, OrderSide::Buy);
            cache
                .borrow_mut()
                .add_order(stop.clone(), None, None, false)
                .unwrap();
            stop
        }
        "missing_instrument" => {
            let other_instrument = InstrumentId::from("OTHER-TOKEN.POLYMARKET");
            let order = make_limit_order(
                "O-FILTER-MISSING",
                other_instrument,
                OrderSide::Buy,
                false,
                false,
                false,
                TimeInForce::Gtc,
            );
            cache
                .borrow_mut()
                .add_order(order.clone(), None, None, false)
                .unwrap();
            order
        }
        other => panic!("unknown case: {other}"),
    };

    let cmd =
        make_submit_order_list_cmd(instrument_id, &[valid1.clone(), ineligible, valid2.clone()]);
    client.submit_order_list(cmd).unwrap();

    // Entries that require an explicit Denied event before the batch fires.
    let expect_denied_first = matches!(kind, "unsupported" | "missing_instrument");
    if expect_denied_first {
        let denied = assert_order_event(recv_execution_event(&mut rx).await, "Denied");
        let reason = order_event_reason(&denied);

        match kind {
            "unsupported" => assert!(
                reason.contains("UNSUPPORTED_ORDER_TYPE"),
                "reason was {reason}"
            ),
            "missing_instrument" => {
                assert!(
                    reason.contains("INSTRUMENT_NOT_FOUND"),
                    "reason was {reason}"
                );
            }
            _ => unreachable!(),
        }
    }

    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    assert_order_event(recv_execution_event(&mut rx).await, "Accepted");
    assert_order_event(recv_execution_event(&mut rx).await, "Accepted");

    assert_eq!(*state.batch_order_post_count.lock().await, 1);
    let body = state.last_body.lock().await.clone().unwrap();
    assert_eq!(
        body.as_array().unwrap().len(),
        2,
        "ineligible entry must not appear in the batch body"
    );
}

#[rstest]
#[tokio::test]
async fn test_submit_order_list_routes_remainder_singleton_through_single_order_path() {
    const TOTAL: usize = 16;

    let state = TestServerState::default();
    *state.order_response.lock().await = Some(constructed_order_response("live"));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);

    let orders: Vec<OrderAny> = (0..TOTAL)
        .map(|i| {
            let order = make_limit_order(
                &format!("O-REM-{i}"),
                instrument_id,
                OrderSide::Buy,
                false,
                false,
                false,
                TimeInForce::Gtc,
            );
            cache
                .borrow_mut()
                .add_order(order.clone(), None, None, false)
                .unwrap();
            order
        })
        .collect();

    let cmd = make_submit_order_list_cmd(instrument_id, &orders);
    client.submit_order_list(cmd).unwrap();

    for _ in 0..TOTAL {
        assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    }

    for _ in 0..TOTAL {
        assert_order_event(recv_execution_event(&mut rx).await, "Accepted");
    }

    assert_eq!(
        *state.batch_order_post_count.lock().await,
        1,
        "the first 15 orders use POST /orders"
    );
    assert_eq!(
        *state.order_post_count.lock().await,
        1,
        "the remainder singleton must use the retrying POST /order path"
    );
}

#[rstest]
#[tokio::test]
async fn test_submit_order_list_chunks_beyond_batch_order_limit() {
    const TOTAL: usize = 17;

    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);

    let orders: Vec<OrderAny> = (0..TOTAL)
        .map(|i| {
            let order = make_limit_order(
                &format!("O-CHUNK-{i}"),
                instrument_id,
                if i % 2 == 0 {
                    OrderSide::Buy
                } else {
                    OrderSide::Sell
                },
                false,
                false,
                false,
                TimeInForce::Gtc,
            );

            cache
                .borrow_mut()
                .add_order(order.clone(), None, None, false)
                .unwrap();
            order
        })
        .collect();

    let cmd = make_submit_order_list_cmd(instrument_id, &orders);
    client.submit_order_list(cmd).unwrap();

    for _ in 0..TOTAL {
        assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    }

    for _ in 0..TOTAL {
        assert_order_event(recv_execution_event(&mut rx).await, "Accepted");
    }

    assert_eq!(
        *state.batch_order_post_count.lock().await,
        2,
        "17 orders must split into two POST /orders calls (15 + 2)"
    );
    // last_body reflects the most recent chunk; confirm it's the remainder.
    let body = state.last_body.lock().await.clone().unwrap();
    assert_eq!(body.as_array().unwrap().len(), 2);
}

#[rstest]
#[tokio::test]
async fn test_cancel_order_local_validation_failure_does_not_emit_cancel_rejected() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    let order = make_limit_order(
        "O-CANCEL-INIT",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );

    // Order is in Initialized state (not open), just add it
    cache
        .borrow_mut()
        .add_order(order, None, None, false)
        .unwrap();

    let cmd = make_cancel_cmd("O-CANCEL-INIT", instrument_id);
    client.cancel_order(cmd).unwrap();

    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_cancel_order_success_no_rejection_event() {
    let state = TestServerState::default();
    *state.cancel_response.lock().await = Some(json!({
        "canceled": ["0xvenue-cancel-ok"],
        "not_canceled": {}
    }));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    let mut order = make_limit_order(
        "O-CANCEL-OK",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );

    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, "0xvenue-cancel-ok");

    let cmd = make_cancel_cmd("O-CANCEL-OK", instrument_id);
    client.cancel_order(cmd).unwrap();

    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.cancel_delete_count.lock().await == 1 }
        },
        Duration::from_secs(5),
    )
    .await;

    assert_untracked_cancels(&mut rx, &["O-CANCEL-OK"]).await;
}

#[rstest]
#[tokio::test]
async fn test_cancel_order_ambiguous_http_failure_does_not_emit_cancel_rejected() {
    let state = TestServerState::default();
    *state.cancel_response_status.lock().await = StatusCode::INTERNAL_SERVER_ERROR;
    *state.cancel_response.lock().await = Some(json!({"error": "cancel failed"}));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client_with_retries(addr, 2);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    let mut order = make_limit_order(
        "O-CANCEL-AMBIGUOUS",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );

    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, "0xvenue-cancel-ambiguous");

    let cmd = make_cancel_cmd("O-CANCEL-AMBIGUOUS", instrument_id);
    client.cancel_order(cmd).unwrap();

    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.cancel_delete_count.lock().await == 3 }
        },
        Duration::from_secs(5),
    )
    .await;

    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_cancel_order_http_400_emits_cancel_rejected() {
    let state = TestServerState::default();
    *state.cancel_response_status.lock().await = StatusCode::BAD_REQUEST;
    *state.cancel_response.lock().await = Some(json!({"error": "order does not exist"}));
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    let mut order = make_limit_order(
        "O-CANCEL-400",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );

    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, "0xvenue-cancel-400");

    let cmd = make_cancel_cmd("O-CANCEL-400", instrument_id);
    client.cancel_order(cmd).unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    let rejected = assert_order_event(event, "CancelRejected");
    assert_eq!(order_event_reason(&rejected), "order does not exist");
}

#[rstest]
#[tokio::test]
async fn test_cancel_order_parse_failure_after_send_does_not_emit_cancel_rejected() {
    let state = TestServerState::default();
    *state.cancel_response.lock().await = Some(json!("not a cancel response"));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    let mut order = make_limit_order(
        "O-CANCEL-PARSE",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );

    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, "0xvenue-cancel-parse");

    let cmd = make_cancel_cmd("O-CANCEL-PARSE", instrument_id);
    client.cancel_order(cmd).unwrap();

    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.cancel_delete_count.lock().await == 1 }
        },
        Duration::from_secs(5),
    )
    .await;

    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_cancel_order_already_done_suppresses_rejection() {
    let state = TestServerState::default();
    *state.cancel_response.lock().await = Some(load_json("http_cancel_response_failed.json"));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    let mut order = make_limit_order(
        "O-CANCEL-DONE",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );

    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, CANCEL_ALREADY_DONE_ORDER_ID);

    let cmd = make_cancel_cmd("O-CANCEL-DONE", instrument_id);
    client.cancel_order(cmd).unwrap();

    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.cancel_delete_count.lock().await == 1 }
        },
        Duration::from_secs(5),
    )
    .await;

    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_cancel_order_explicit_structured_rejection_emits_cancel_rejected() {
    let state = TestServerState::default();
    *state.cancel_response.lock().await = Some(json!({
        "canceled": [],
        "not_canceled": {
            "0xvenue-cancel-fail": "  venue cancel\nrejected  "
        }
    }));
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    let mut order = make_limit_order(
        "O-CANCEL-FAIL",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );

    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, "0xvenue-cancel-fail");

    let cmd = make_cancel_cmd("O-CANCEL-FAIL", instrument_id);
    client.cancel_order(cmd).unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    let rejected = assert_order_event(event, "CancelRejected");
    assert_eq!(order_event_reason(&rejected), "venue cancel rejected");
}

#[rstest]
#[tokio::test]
async fn test_batch_cancel_orders_with_partial_failure() {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");

    // Create 3 orders, matching the fixture:
    // - 0x111...111 and 0x222...222 are canceled (success)
    // - 0x333...333 is not_canceled (already canceled or matched)
    let mut order1 = make_limit_order(
        "O-BATCH-1",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order1.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(
        &cache,
        &mut order1,
        "0x1111111111111111111111111111111111111111111111111111111111111111",
    );

    let mut order2 = make_limit_order(
        "O-BATCH-2",
        instrument_id,
        OrderSide::Sell,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order2.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(
        &cache,
        &mut order2,
        "0x2222222222222222222222222222222222222222222222222222222222222222",
    );

    let mut order3 = make_limit_order(
        "O-BATCH-3",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order3.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(
        &cache,
        &mut order3,
        "0x3333333333333333333333333333333333333333333333333333333333333333",
    );

    let cancels = vec![
        make_cancel_cmd("O-BATCH-1", instrument_id),
        make_cancel_cmd("O-BATCH-2", instrument_id),
        make_cancel_cmd("O-BATCH-3", instrument_id),
    ];

    let cmd = BatchCancelOrders::new(
        TraderId::from("TESTER-001"),
        Some(*POLYMARKET_CLIENT_ID),
        StrategyId::from("S-001"),
        instrument_id,
        cancels,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    );

    client.batch_cancel_orders(cmd).unwrap();

    // Order 3 is already canceled, so it stays silent. The listed orders have no
    // stream context, so HTTP success closes them.
    assert_untracked_cancels(&mut rx, &["O-BATCH-1", "O-BATCH-2"]).await;
}

#[rstest]
#[tokio::test]
async fn test_cancel_all_without_side_uses_selected_token_with_empty_order_cache() {
    let state = TestServerState::default();
    *state.market_cancel_response.lock().await = Some(json!({"canceled": [], "not_canceled": {}}));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    let other_instrument_id = InstrumentId::from("OTHER-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    add_instrument_to_cache_with_token(&cache, other_instrument_id, "999999");

    client
        .cancel_all_orders(make_cancel_all_cmd(
            StrategyId::from("S-001"),
            instrument_id,
            None,
        ))
        .unwrap();

    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.market_cancel_delete_count.lock().await == 1 }
        },
        Duration::from_secs(1),
    )
    .await;

    assert_eq!(
        state.last_path.lock().await.as_str(),
        "/cancel-market-orders"
    );
    assert_eq!(
        state.last_body.lock().await.as_ref(),
        Some(&json!({"asset_id": TEST_TOKEN_ID}))
    );
    assert_eq!(state.orders_get_count.load(Ordering::Acquire), 0);
    assert_eq!(*state.batch_cancel_delete_count.lock().await, 0);
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_cancel_all_without_side_proceeds_during_order_cancel() {
    let state = TestServerState::default();
    let venue_order_id = "0xvenue-overlapping-cancel-all";
    *state.cancel_response.lock().await = Some(json!({
        "canceled": [venue_order_id],
        "not_canceled": {}
    }));
    *state.market_cancel_response.lock().await = Some(json!({
        "canceled": [],
        "not_canceled": {}
    }));
    state.cancel_request_gate.enable();

    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let mut order = make_limit_order(
        "O-OVERLAPPING-CANCEL-ALL",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, venue_order_id);

    client
        .cancel_order(make_cancel_cmd("O-OVERLAPPING-CANCEL-ALL", instrument_id))
        .unwrap();
    wait_until_async(
        || {
            let gate = state.cancel_request_gate.clone();
            async move { gate.started() == 1 }
        },
        Duration::from_secs(1),
    )
    .await;

    let cancel_all_result = client.cancel_all_orders(make_cancel_all_cmd(
        StrategyId::from("S-001"),
        instrument_id,
        None,
    ));
    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.market_cancel_delete_count.lock().await == 1 }
        },
        Duration::from_secs(1),
    )
    .await;

    assert!(cancel_all_result.is_ok(), "{cancel_all_result:?}");
    assert_eq!(
        state.last_body.lock().await.as_ref(),
        Some(&json!({"asset_id": TEST_TOKEN_ID}))
    );
    assert_no_execution_event(&mut rx).await;

    state.cancel_request_gate.release();
    assert_untracked_cancels(&mut rx, &["O-OVERLAPPING-CANCEL-ALL"]).await;
}

#[tokio::test]
async fn test_batch_cancel_duplicate_targets_preserve_causes_when_busy() {
    let state = TestServerState::default();
    state.cancel_request_gate.enable();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();
    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let mut order = make_limit_order(
        "O-DUPLICATE-BUSY",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, "0xduplicatebusy");
    client
        .cancel_order(make_cancel_cmd("O-DUPLICATE-BUSY", instrument_id))
        .unwrap();
    wait_until_async(
        || {
            let gate = state.cancel_request_gate.clone();
            async move { gate.started() == 1 }
        },
        Duration::from_secs(5),
    )
    .await;

    let cancels = [
        make_cancel_cmd("O-DUPLICATE-BUSY", instrument_id),
        make_cancel_cmd("O-DUPLICATE-BUSY", instrument_id),
    ];

    let causes = cancels.each_ref().map(|command| command.command_id);
    client
        .batch_cancel_orders(BatchCancelOrders::new(
            TraderId::from("TESTER-001"),
            Some(*POLYMARKET_CLIENT_ID),
            StrategyId::from("S-001"),
            instrument_id,
            cancels.to_vec(),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();

    for cause in causes {
        let event = recv_execution_event(&mut rx).await;

        let ExecutionEvent::Order(OrderEventAny::CancelDenied(denied)) = event else {
            panic!("expected local cancel denial, was {event:?}");
        };

        assert_eq!(denied.client_order_id, order.client_order_id());
        assert_eq!(denied.strategy_id, order.strategy_id());
        assert_eq!(denied.instrument_id, instrument_id);
        assert_eq!(denied.causation_id, Some(cause));
        assert_eq!(
            denied.reason.as_str(),
            "Polymarket modification or cancellation is in flight"
        );
    }

    assert_eq!(*state.batch_cancel_delete_count.lock().await, 0);
    assert!(rx.try_recv().is_err());
    state.cancel_request_gate.release();
}

#[derive(Clone, Copy, Debug)]
enum ConflictingCancel {
    SameOrder,
    BatchWithOrderInFlight,
    SecondCancelAll,
}

#[rstest]
#[case::same_order(ConflictingCancel::SameOrder)]
#[case::batch_with_order_in_flight(ConflictingCancel::BatchWithOrderInFlight)]
#[case::second_cancel_all(ConflictingCancel::SecondCancelAll)]
#[tokio::test]
async fn test_cancel_rejected_while_cancellation_in_flight(#[case] conflict: ConflictingCancel) {
    const IN_FLIGHT_REASON: &str = "Polymarket modification or cancellation is in flight";
    let state = TestServerState::default();
    *state.market_cancel_response.lock().await = Some(json!({"canceled": [], "not_canceled": {}}));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();
    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let mut orders = Vec::new();

    for (client_order_id, venue_order_id) in [
        ("O-CANCEL-CONFLICT-A", "0xcancelconflicta"),
        ("O-CANCEL-CONFLICT-B", "0xcancelconflictb"),
    ] {
        let mut order = make_limit_order(
            client_order_id,
            instrument_id,
            OrderSide::Buy,
            false,
            false,
            false,
            TimeInForce::Gtc,
        );
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        submit_and_accept_order(&cache, &mut order, venue_order_id);
        orders.push(order);
    }

    // Hold the first cancellation at the venue so the conflicting command overlaps it
    let cancel_all_cmd = || make_cancel_all_cmd(StrategyId::from("S-001"), instrument_id, None);

    if matches!(conflict, ConflictingCancel::SecondCancelAll) {
        state.market_cancel_request_gate.enable();
        client.cancel_all_orders(cancel_all_cmd()).unwrap();
        let gate = state.market_cancel_request_gate.clone();
        wait_until_async(
            || {
                let gate = gate.clone();
                async move { gate.started() == 1 }
            },
            Duration::from_secs(5),
        )
        .await;
    } else {
        state.cancel_request_gate.enable();
        client
            .cancel_order(make_cancel_cmd("O-CANCEL-CONFLICT-A", instrument_id))
            .unwrap();
        let gate = state.cancel_request_gate.clone();
        wait_until_async(
            || {
                let gate = gate.clone();
                async move { gate.started() == 1 }
            },
            Duration::from_secs(5),
        )
        .await;
    }

    match conflict {
        ConflictingCancel::SameOrder => {
            client
                .cancel_order(make_cancel_cmd("O-CANCEL-CONFLICT-A", instrument_id))
                .unwrap();
            let rejected = assert_order_event(recv_execution_event(&mut rx).await, "CancelDenied");
            assert_eq!(order_event_reason(&rejected), IN_FLIGHT_REASON);
            assert_eq!(
                rejected.client_order_id(),
                ClientOrderId::from("O-CANCEL-CONFLICT-A")
            );
            assert_eq!(*state.cancel_delete_count.lock().await, 1);
        }
        ConflictingCancel::BatchWithOrderInFlight => {
            client
                .batch_cancel_orders(BatchCancelOrders::new(
                    TraderId::from("TESTER-001"),
                    Some(*POLYMARKET_CLIENT_ID),
                    StrategyId::from("S-001"),
                    instrument_id,
                    vec![
                        make_cancel_cmd("O-CANCEL-CONFLICT-A", instrument_id),
                        make_cancel_cmd("O-CANCEL-CONFLICT-B", instrument_id),
                    ],
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                    None,
                ))
                .unwrap();
            let mut rejected = Vec::new();

            for _ in 0..2 {
                let event = assert_order_event(recv_execution_event(&mut rx).await, "CancelDenied");
                rejected.push((event.client_order_id(), order_event_reason(&event)));
            }

            assert_eq!(
                rejected,
                vec![
                    (
                        ClientOrderId::from("O-CANCEL-CONFLICT-A"),
                        IN_FLIGHT_REASON.to_string()
                    ),
                    (
                        ClientOrderId::from("O-CANCEL-CONFLICT-B"),
                        IN_FLIGHT_REASON.to_string()
                    ),
                ]
            );
            assert_eq!(*state.batch_cancel_delete_count.lock().await, 0);
        }
        ConflictingCancel::SecondCancelAll => {
            let result = client.cancel_all_orders(cancel_all_cmd());
            assert_eq!(
                result.unwrap_err().to_string(),
                "Cannot cancel Polymarket orders while a modification or cancellation is in flight"
            );
            assert_eq!(*state.market_cancel_delete_count.lock().await, 1);
        }
    }

    assert_no_execution_event(&mut rx).await;
    state.cancel_request_gate.release();
    state.market_cancel_request_gate.release();
}

#[rstest]
#[tokio::test]
async fn test_cancel_all_with_side_skips_order_cancel_in_flight() {
    let state = TestServerState::default();
    let pending_venue_order_id = "0xvenue-pending-side-cancel";
    let available_venue_order_id = "0xvenue-available-side-cancel";
    *state.cancel_response.lock().await = Some(json!({
        "canceled": [pending_venue_order_id],
        "not_canceled": {}
    }));
    *state.batch_cancel_response.lock().await = Some(json!({
        "canceled": [available_venue_order_id],
        "not_canceled": {}
    }));
    state.cancel_request_gate.enable();

    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let mut pending_order = make_limit_order(
        "O-PENDING-SIDE-CANCEL",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    let mut available_order = make_limit_order(
        "O-AVAILABLE-SIDE-CANCEL",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );

    for order in [&mut pending_order, &mut available_order] {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    submit_and_accept_order(&cache, &mut pending_order, pending_venue_order_id);
    submit_and_accept_order(&cache, &mut available_order, available_venue_order_id);

    client
        .cancel_order(make_cancel_cmd("O-PENDING-SIDE-CANCEL", instrument_id))
        .unwrap();
    wait_until_async(
        || {
            let gate = state.cancel_request_gate.clone();
            async move { gate.started() == 1 }
        },
        Duration::from_secs(1),
    )
    .await;

    client
        .cancel_all_orders(make_cancel_all_cmd(
            StrategyId::from("S-001"),
            instrument_id,
            Some(OrderSide::Buy),
        ))
        .unwrap();
    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.batch_cancel_delete_count.lock().await == 1 }
        },
        Duration::from_secs(1),
    )
    .await;

    assert_eq!(
        state.batch_cancel_bodies.lock().await.as_slice(),
        [json!([available_venue_order_id])]
    );
    assert_untracked_cancels(&mut rx, &["O-AVAILABLE-SIDE-CANCEL"]).await;

    state.cancel_request_gate.release();
    assert_untracked_cancels(&mut rx, &["O-PENDING-SIDE-CANCEL"]).await;
}

#[rstest]
#[tokio::test]
async fn test_cancel_all_without_side_processes_cross_strategy_rejection() {
    let state = TestServerState::default();
    let venue_order_id = "0xvenue-cross-strategy";
    *state.market_cancel_response.lock().await = Some(json!({
        "canceled": [],
        "not_canceled": {(venue_order_id): "cancel rejected"}
    }));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    let sibling_strategy_id = StrategyId::from("S-002");
    add_instrument_to_cache(&cache, instrument_id);
    let mut builder = OrderTestBuilder::new(OrderType::Limit);
    builder
        .trader_id(TraderId::from("TESTER-001"))
        .strategy_id(sibling_strategy_id)
        .instrument_id(instrument_id)
        .client_order_id(ClientOrderId::from("O-CROSS-STRATEGY"))
        .side(OrderSide::Buy)
        .quantity(Quantity::new(10.0, 0))
        .price(Price::new(0.50, 4))
        .time_in_force(TimeInForce::Gtc);
    let mut order = builder.build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, venue_order_id);

    client
        .cancel_all_orders(make_cancel_all_cmd(
            StrategyId::from("S-001"),
            instrument_id,
            None,
        ))
        .unwrap();

    let event = assert_order_event(recv_execution_event(&mut rx).await, "CancelRejected");

    let OrderEventAny::CancelRejected(event) = event else {
        unreachable!();
    };

    assert_eq!(event.strategy_id, sibling_strategy_id);
    assert_eq!(
        event.client_order_id,
        ClientOrderId::from("O-CROSS-STRATEGY")
    );
    assert_eq!(
        event.venue_order_id,
        Some(VenueOrderId::from(venue_order_id))
    );
    assert_eq!(*state.market_cancel_delete_count.lock().await, 1);
    assert_eq!(*state.batch_cancel_delete_count.lock().await, 0);
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[case(OrderSide::Buy, OrderSide::Sell)]
#[case(OrderSide::Sell, OrderSide::Buy)]
#[tokio::test]
async fn test_cancel_all_with_side_uses_cached_matching_orders(
    #[case] order_side: OrderSide,
    #[case] other_side: OrderSide,
) {
    let state = TestServerState::default();
    let matching_order_id = "0xmatching-side";
    *state.orders_response_status.lock().await = StatusCode::INTERNAL_SERVER_ERROR;
    *state.batch_cancel_response.lock().await = Some(json!({
        "canceled": [matching_order_id],
        "not_canceled": {}
    }));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    let other_instrument_id = InstrumentId::from("OTHER-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    add_instrument_to_cache_with_token(&cache, other_instrument_id, "999999");

    let mut builder = OrderTestBuilder::new(OrderType::Limit);
    builder
        .trader_id(TraderId::from("TESTER-001"))
        .strategy_id(StrategyId::from("S-002"))
        .instrument_id(instrument_id)
        .client_order_id(ClientOrderId::from("O-MATCHING-SIDE"))
        .side(order_side)
        .quantity(Quantity::new(10.0, 0))
        .price(Price::new(0.50, 4))
        .time_in_force(TimeInForce::Gtc);
    let mut matching_order = builder.build();
    cache
        .borrow_mut()
        .add_order(matching_order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut matching_order, matching_order_id);

    for (client_order_id, order_instrument_id, side, venue_order_id) in [
        ("O-OTHER-SIDE", instrument_id, other_side, "0xother-side"),
        (
            "O-OTHER-TOKEN",
            other_instrument_id,
            order_side,
            "0xother-token",
        ),
    ] {
        let mut order = make_limit_order(
            client_order_id,
            order_instrument_id,
            side,
            false,
            false,
            false,
            TimeInForce::Gtc,
        );
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        submit_and_accept_order(&cache, &mut order, venue_order_id);
    }

    client
        .cancel_all_orders(make_cancel_all_cmd(
            StrategyId::from("S-001"),
            instrument_id,
            Some(order_side),
        ))
        .unwrap();

    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.batch_cancel_delete_count.lock().await == 1 }
        },
        Duration::from_secs(1),
    )
    .await;

    assert_eq!(
        state.batch_cancel_bodies.lock().await.as_slice(),
        [json!([matching_order_id])]
    );
    assert_eq!(state.orders_get_count.load(Ordering::Acquire), 0);
    assert_eq!(*state.market_cancel_delete_count.lock().await, 0);
    assert_untracked_cancels(&mut rx, &["O-MATCHING-SIDE"]).await;
}

#[rstest]
#[tokio::test]
async fn test_session_cancel_all_without_side_uses_only_cached_ids() {
    let state = TestServerState::default();
    let venue_order_id = "0xsession-cached";
    *state.batch_cancel_response.lock().await = Some(json!({
        "canceled": [venue_order_id], "not_canceled": {}
    }));
    let addr = start_mock_server(state.clone()).await;
    let mut config = create_test_exec_config(addr);
    config.signer_type = PolymarketSignerType::Session;
    config.signature_type = PolymarketSignatureType::Poly1271;
    config.funder = Some("0x1111111111111111111111111111111111111111".to_string());
    let (mut client, mut rx, cache) = create_test_execution_client_from_config(config);
    client.start().unwrap();
    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let mut order = make_limit_order(
        "O-SESSION-CACHED",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, venue_order_id);
    client
        .cancel_all_orders(make_cancel_all_cmd(
            StrategyId::from("S-001"),
            instrument_id,
            None,
        ))
        .unwrap();
    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.batch_cancel_delete_count.lock().await == 1 }
        },
        Duration::from_secs(1),
    )
    .await;

    assert_eq!(
        state.batch_cancel_bodies.lock().await.as_slice(),
        [json!([venue_order_id])]
    );
    assert_eq!(*state.market_cancel_delete_count.lock().await, 0);
    assert_eq!(state.orders_get_count.load(Ordering::Acquire), 0);
    assert_untracked_cancels(&mut rx, &["O-SESSION-CACHED"]).await;
}

#[rstest]
#[case("session signer expired")]
#[case("session signer revoked")]
#[tokio::test]
async fn test_session_rejection_is_reported_without_owner_fallback(#[case] reason: &str) {
    let state = TestServerState::default();
    *state.order_response_status.lock().await = StatusCode::BAD_REQUEST;
    *state.order_response.lock().await = Some(json!({"error":reason}));
    let addr = start_mock_server(state.clone()).await;
    let mut config = create_test_exec_config(addr);
    config.signer_type = PolymarketSignerType::Session;
    config.signature_type = PolymarketSignatureType::Poly1271;
    config.funder = Some("0x1111111111111111111111111111111111111111".to_string());
    let (mut client, mut rx, cache) = create_test_execution_client_from_config(config);
    client.start().unwrap();
    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let order = make_limit_order(
        "O-SESSION-REJECT",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();
    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    let rejected = assert_order_event(recv_execution_event(&mut rx).await, "Rejected");
    assert_eq!(order_event_reason(&rejected), reason);
    assert_eq!(*state.order_post_count.lock().await, 1);
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_session_position_query_fails_instead_of_reporting_flat(
    #[values(ReportMode::Inline, ReportMode::Worker)] mode: ReportMode,
) {
    let state = TestServerState::default();
    let addr = start_mock_server(state).await;
    let mut config = create_test_exec_config(addr);
    config.signer_type = PolymarketSignerType::Session;
    config.signature_type = PolymarketSignatureType::Poly1271;
    config.funder = Some("0x1111111111111111111111111111111111111111".to_string());
    let (client, _rx, _cache) = create_test_execution_client_from_config(config);

    let cmd = GeneratePositionStatusReports {
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        instrument_id: None,
        start: None,
        end: None,
        params: None,
        log_receipt_level: LogLevel::Info,
        correlation_id: None,
        causation_id: None,
    };

    let error = mode
        .position_status_reports(&client, &cmd)
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Session positions cannot be inferred from wallet-wide holdings"
    );
}

#[rstest]
#[case(PolymarketSignerType::Owner, true)]
#[case(PolymarketSignerType::Session, false)]
#[tokio::test]
async fn test_mass_status_shared_wallet_order_ownership(
    #[case] signer_type: PolymarketSignerType,
    #[case] expected_order: bool,
) {
    let state = TestServerState::default();
    let funder = "0x1111111111111111111111111111111111111111";
    let mut order = load_json("http_open_orders_page.json")["data"][0].clone();
    let venue_order_id = VenueOrderId::from(order["id"].as_str().unwrap());
    order["maker_address"] = json!(funder);
    order["owner"] = json!("foreign-api-key");
    *state.orders_response_override.lock().await = Some(json!({
        "data": [order], "next_cursor": "LTE="
    }));
    *state.trades_response_override.lock().await = Some(json!({
        "data": [], "next_cursor": "LTE="
    }));
    *state.positions_response_override.lock().await = Some(json!([]));
    let addr = start_mock_server(state).await;
    let mut config = create_test_exec_config(addr);
    config.signer_type = signer_type;
    config.signature_type = PolymarketSignatureType::Poly1271;
    config.funder = Some(funder.to_string());
    let (mut client, _rx, cache) = create_test_execution_client_from_config(config);
    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    client.on_instrument(cache.borrow().instrument(&instrument_id).unwrap().clone());

    let report = client.generate_mass_status(None).await.unwrap().unwrap();
    let ids = report.order_reports().keys().copied().collect::<Vec<_>>();

    let expected_ids = if expected_order {
        vec![venue_order_id]
    } else {
        vec![]
    };

    assert_eq!(ids, expected_ids);
    assert_eq!(report.fill_reports().len(), 0);
    assert_eq!(report.position_reports().len(), 0);
    assert!(report.reports_complete());
}

#[rstest]
#[tokio::test]
async fn test_session_mass_status_omits_wallet_positions() {
    let state = TestServerState::default();
    *state.orders_response_override.lock().await = Some(json!({"data":[], "next_cursor":"LTE="}));
    *state.trades_response_override.lock().await = Some(json!({"data":[], "next_cursor":"LTE="}));
    *state.positions_response_override.lock().await =
        Some(json!({"invalid":"wallet positions must not be requested"}));
    let addr = start_mock_server(state).await;
    let mut config = create_test_exec_config(addr);
    config.signer_type = PolymarketSignerType::Session;
    config.signature_type = PolymarketSignatureType::Poly1271;
    config.funder = Some("0x1111111111111111111111111111111111111111".to_string());
    let (client, _rx, _cache) = create_test_execution_client_from_config(config);
    let report = client.generate_mass_status(None).await.unwrap().unwrap();
    assert_eq!(report.order_reports().len(), 0);
    assert_eq!(report.fill_reports().len(), 0);
    assert_eq!(report.position_reports().len(), 0);
}

#[rstest]
#[tokio::test]
async fn test_cancel_all_with_side_empty_local_cache_is_noop() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);

    client
        .cancel_all_orders(make_cancel_all_cmd(
            StrategyId::from("S-001"),
            instrument_id,
            Some(OrderSide::Sell),
        ))
        .unwrap();

    assert_no_execution_event(&mut rx).await;
    assert_eq!(state.orders_get_count.load(Ordering::Acquire), 0);
    assert_eq!(*state.batch_cancel_delete_count.lock().await, 0);
    assert_eq!(*state.market_cancel_delete_count.lock().await, 0);
}

#[rstest]
#[tokio::test]
async fn test_cancel_all_market_ambiguous_failure_retries_without_rejection() {
    let state = TestServerState::default();
    *state.market_cancel_response_status.lock().await = StatusCode::INTERNAL_SERVER_ERROR;
    *state.market_cancel_response.lock().await = Some(json!({"error": "cancel failed"}));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client_with_retries(addr, 2);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let mut order = make_limit_order(
        "O-CANCEL-ALL-AMBIGUOUS",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, "0xvenue-cancel-all-ambiguous");

    client
        .cancel_all_orders(make_cancel_all_cmd(
            StrategyId::from("S-001"),
            instrument_id,
            None,
        ))
        .unwrap();

    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.market_cancel_delete_count.lock().await == 3 }
        },
        Duration::from_secs(5),
    )
    .await;

    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_cancel_all_market_definitive_failure_emits_rejection() {
    let state = TestServerState::default();
    *state.market_cancel_response_status.lock().await = StatusCode::BAD_REQUEST;
    *state.market_cancel_response.lock().await = Some(json!({"error": "order does not exist"}));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client_with_retries(addr, 2);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let mut order = make_limit_order(
        "O-CANCEL-ALL-REJECTED",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, "0xvenue-cancel-all-rejected");

    client
        .cancel_all_orders(make_cancel_all_cmd(
            StrategyId::from("S-001"),
            instrument_id,
            None,
        ))
        .unwrap();

    let rejected = assert_order_event(recv_execution_event(&mut rx).await, "CancelRejected");
    assert_eq!(
        rejected.client_order_id(),
        ClientOrderId::from("O-CANCEL-ALL-REJECTED")
    );
    assert_eq!(order_event_reason(&rejected), "order does not exist");
    assert_eq!(*state.market_cancel_delete_count.lock().await, 1);
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[case::listed(true)]
#[case::omitted(false)]
#[tokio::test]
async fn test_cancel_all_terminal_event_follows_listed_untracked_order(#[case] listed: bool) {
    let venue_order_id = "0xvenue-external-cancel";
    let state = TestServerState::default();

    let canceled_ids: Vec<&str> = if listed { vec![venue_order_id] } else { vec![] };
    *state.market_cancel_response.lock().await = Some(json!({
        "canceled": canceled_ids,
        "not_canceled": {}
    }));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let mut order = make_limit_order(
        "O-EXTERNAL-CANCEL",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, venue_order_id);

    client
        .cancel_all_orders(make_cancel_all_cmd(
            StrategyId::from("S-001"),
            instrument_id,
            None,
        ))
        .unwrap();

    if listed {
        let canceled = assert_order_event(recv_execution_event(&mut rx).await, "Canceled");
        assert_eq!(
            canceled.client_order_id(),
            ClientOrderId::from("O-EXTERNAL-CANCEL")
        );
    }

    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_cancel_all_side_failure_rejects_only_cached_side_targets() {
    let state = TestServerState::default();
    let targeted_venue_order_id = "0xvenue-side-targeted";
    *state.batch_cancel_response_status.lock().await = StatusCode::BAD_REQUEST;
    *state.batch_cancel_response.lock().await = Some(json!({"error": "batch cancel rejected"}));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client_with_retries(addr, 2);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);

    for (client_order_id, side, venue_order_id) in [
        ("O-SIDE-TARGETED", OrderSide::Buy, targeted_venue_order_id),
        ("O-OTHER-SIDE", OrderSide::Sell, "0xvenue-other-side"),
    ] {
        let mut order = make_limit_order(
            client_order_id,
            instrument_id,
            side,
            false,
            false,
            false,
            TimeInForce::Gtc,
        );
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        submit_and_accept_order(&cache, &mut order, venue_order_id);
    }

    client
        .cancel_all_orders(make_cancel_all_cmd(
            StrategyId::from("S-001"),
            instrument_id,
            Some(OrderSide::Buy),
        ))
        .unwrap();

    let rejected = assert_order_event(recv_execution_event(&mut rx).await, "CancelRejected");
    assert_eq!(
        rejected.client_order_id(),
        ClientOrderId::from("O-SIDE-TARGETED")
    );
    assert_eq!(order_event_reason(&rejected), "batch cancel rejected");
    assert_eq!(
        state.batch_cancel_bodies.lock().await.as_slice(),
        [json!([targeted_venue_order_id])]
    );
    assert_eq!(state.orders_get_count.load(Ordering::Acquire), 0);
    assert_eq!(*state.batch_cancel_delete_count.lock().await, 1);
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_cancel_all_with_side_uses_cached_order_without_instrument() {
    let state = TestServerState::default();
    let venue_order_id = "0xvenue-missing-instrument";
    *state.batch_cancel_response.lock().await = Some(json!({
        "canceled": [venue_order_id],
        "not_canceled": {}
    }));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("MISSING-TOKEN.POLYMARKET");
    let mut order = make_limit_order(
        "O-MISSING-INSTRUMENT",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, venue_order_id);

    client
        .cancel_all_orders(make_cancel_all_cmd(
            StrategyId::from("S-001"),
            instrument_id,
            Some(OrderSide::Buy),
        ))
        .unwrap();

    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.batch_cancel_delete_count.lock().await == 1 }
        },
        Duration::from_secs(1),
    )
    .await;

    assert_eq!(
        state.batch_cancel_bodies.lock().await.as_slice(),
        [json!([venue_order_id])]
    );
    assert_eq!(state.orders_get_count.load(Ordering::Acquire), 0);
    assert_eq!(*state.market_cancel_delete_count.lock().await, 0);
    assert_untracked_cancels(&mut rx, &["O-MISSING-INSTRUMENT"]).await;
}

#[rstest]
#[tokio::test]
async fn test_cancel_all_missing_instrument_returns_error_without_request() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, _cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("MISSING-TOKEN.POLYMARKET");
    let error = client
        .cancel_all_orders(make_cancel_all_cmd(
            StrategyId::from("S-001"),
            instrument_id,
            None,
        ))
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "Cannot cancel all orders: instrument not found in cache for MISSING-TOKEN.POLYMARKET"
    );
    assert_eq!(state.orders_get_count.load(Ordering::Acquire), 0);
    assert_eq!(*state.batch_cancel_delete_count.lock().await, 0);
    assert_eq!(*state.market_cancel_delete_count.lock().await, 0);
}

#[rstest]
#[tokio::test]
async fn test_group_cancel_preserves_unknown_suffix_after_tier_downgrade() {
    let state = TestServerState::default();
    state
        .batch_cancel_echo_rejections
        .store(true, Ordering::Release);
    state.batch_cancel_response_statuses.lock().await.extend([
        StatusCode::OK,
        StatusCode::INTERNAL_SERVER_ERROR,
        StatusCode::BAD_REQUEST,
    ]);

    for tier in ["Gold", "Standard"] {
        let mut headers = HeaderMap::new();
        headers.insert("poly-ratelimit-tier", tier.parse().unwrap());
        state
            .batch_cancel_response_headers
            .lock()
            .await
            .push_back(headers);
    }

    let addr = start_mock_server(state.clone()).await;
    let mut config = create_test_exec_config_with_retries(addr, 1);
    config.private_key = Some(TEST_CHUNK_DOWNGRADE_FAILURE_PRIVATE_KEY.into());
    let (mut client, mut rx, cache) = create_test_execution_client_from_config(config);
    client.start().unwrap();
    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    let mut cancels = Vec::new();

    for index in 0..241 {
        let client_order_id = format!("O-DOWNGRADE-FAILURE-{index}");
        let venue_order_id = format!("0x{index:064x}");
        let mut order = make_limit_order(
            &client_order_id,
            instrument_id,
            OrderSide::Buy,
            false,
            false,
            false,
            TimeInForce::Gtc,
        );
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        submit_and_accept_order(&cache, &mut order, &venue_order_id);
        cancels.push(make_cancel_cmd(&client_order_id, instrument_id));
    }

    client
        .batch_cancel_orders(BatchCancelOrders::new(
            TraderId::from("TESTER-001"),
            Some(*POLYMARKET_CLIENT_ID),
            StrategyId::from("S-001"),
            instrument_id,
            cancels,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();
    let mut rejected = HashSet::new();

    for _ in 0..240 {
        let event = assert_order_event(recv_execution_event(&mut rx).await, "CancelRejected");
        assert!(rejected.insert(event.client_order_id().to_string()));
    }

    assert_no_execution_event(&mut rx).await;
    let bodies = state.batch_cancel_bodies.lock().await;
    assert_eq!(
        bodies
            .iter()
            .map(|body| body.as_array().unwrap().len())
            .collect::<Vec<_>>(),
        [120, 121, 120]
    );
    assert_eq!(
        rejected,
        (0..240)
            .map(|index| format!("O-DOWNGRADE-FAILURE-{index}"))
            .collect()
    );
    assert_eq!(
        bodies[1].as_array().unwrap()[..120],
        bodies[2].as_array().unwrap()[..]
    );
    assert_eq!(*state.batch_cancel_delete_count.lock().await, 3);
}

#[rstest]
#[case::batch_rejected(false, StatusCode::BAD_REQUEST, None)]
#[case::all_by_id_rejected(true, StatusCode::BAD_REQUEST, None)]
#[case::batch_ambiguous(false, StatusCode::INTERNAL_SERVER_ERROR, None)]
#[case::all_by_id_ambiguous(true, StatusCode::INTERNAL_SERVER_ERROR, None)]
#[case::batch_signer_limited(false, StatusCode::TOO_MANY_REQUESTS, None)]
#[case::all_by_id_signer_limited(true, StatusCode::TOO_MANY_REQUESTS, None)]
#[case::duplicate_completed_id(false, StatusCode::BAD_REQUEST, Some((0, 120)))]
#[case::duplicate_failed_suffix_ambiguous(false, StatusCode::INTERNAL_SERVER_ERROR, Some((120, 240)))]
#[case::duplicate_failed_suffix_rejected(false, StatusCode::BAD_REQUEST, Some((120, 240)))]
#[case::duplicate_unattempted_suffix(false, StatusCode::BAD_REQUEST, Some((240, 241)))]
#[tokio::test]
async fn test_group_cancel_preserves_completed_chunks_on_later_failure(
    #[case] cancel_all: bool,
    #[case] failure_status: StatusCode,
    #[case] duplicate: Option<(usize, usize)>,
) {
    let state = TestServerState::default();
    state
        .batch_cancel_echo_cancellations
        .store(true, Ordering::Release);
    state
        .batch_cancel_response_statuses
        .lock()
        .await
        .extend([StatusCode::OK, failure_status]);
    let mut headers = HeaderMap::new();
    headers.insert("poly-ratelimit-tier", "Standard".parse().unwrap());
    state
        .batch_cancel_response_headers
        .lock()
        .await
        .extend([HeaderMap::new(), headers]);
    let addr = start_mock_server(state.clone()).await;
    let mut config = create_test_exec_config_with_retries(addr, 0);
    config.private_key = Some(TEST_CHUNK_FAILURE_PRIVATE_KEY.into());
    let (mut client, mut rx, cache) = create_test_execution_client_from_config(config);
    client.start().unwrap();
    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    let mut cancels = Vec::new();
    let mut client_ids = std::collections::HashMap::new();

    for index in 0..241 {
        let client_order_id = format!("O-PRESERVE-{index}");
        let venue_order_id = format!("0x{index:064x}");
        let mut order = make_limit_order(
            &client_order_id,
            instrument_id,
            OrderSide::Buy,
            false,
            false,
            false,
            TimeInForce::Gtc,
        );
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        submit_and_accept_order(&cache, &mut order, &venue_order_id);
        cancels.push(make_cancel_cmd(&client_order_id, instrument_id));
        client_ids.insert(
            venue_order_id,
            ClientOrderId::from(client_order_id.as_str()),
        );
    }

    if let Some((source, position)) = duplicate {
        let client_order_id = format!("O-PRESERVE-{source}");
        cancels.insert(position, make_cancel_cmd(&client_order_id, instrument_id));
    }

    let cancel_all_cmd = make_cancel_all_cmd(
        StrategyId::from("S-001"),
        instrument_id,
        Some(OrderSide::Buy),
    );

    let cancel_all_id = cancel_all_cmd.command_id;
    let root_cause = cancel_all.then_some(cancel_all_id);

    let expected_pairs: Vec<_> = cancels
        .iter()
        .map(|cancel| {
            (
                cancel.client_order_id,
                Some(root_cause.unwrap_or(cancel.command_id)),
            )
        })
        .collect();

    let expected_unsent: HashSet<_> = cancels
        .iter()
        .skip(240)
        .map(|cancel| cancel.client_order_id)
        .collect();
    let command_count = cancels.len();

    if cancel_all {
        client.cancel_all_orders(cancel_all_cmd).unwrap();
    } else {
        client
            .batch_cancel_orders(BatchCancelOrders::new(
                TraderId::from("TESTER-001"),
                Some(*POLYMARKET_CLIENT_ID),
                StrategyId::from("S-001"),
                instrument_id,
                cancels,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap();
    }

    let ambiguous = failure_status == StatusCode::INTERNAL_SERVER_ERROR;
    let expected_count = if ambiguous {
        command_count - 120
    } else {
        command_count
    };

    let mut seen_pairs = HashSet::new();
    let mut canceled = HashSet::new();
    let mut rejected = HashSet::new();
    let mut unsent = HashSet::new();

    for _ in 0..expected_count {
        let ExecutionEvent::Order(event) = recv_execution_event(&mut rx).await else {
            panic!("expected order event");
        };

        match event {
            OrderEventAny::Canceled(event) => {
                assert!(canceled.insert(event.client_order_id));
            }
            OrderEventAny::CancelDenied(event) => {
                let pair = (event.client_order_id, event.causation_id);
                assert!(expected_pairs.contains(&pair));
                assert!(seen_pairs.insert(pair));
                assert_eq!(
                    event.reason.as_str(),
                    "Cancel not sent because an earlier chunk failed"
                );
                unsent.insert(event.client_order_id);
            }
            OrderEventAny::CancelRejected(event) => {
                let pair = (event.client_order_id, event.causation_id);
                assert!(expected_pairs.contains(&pair));
                assert!(seen_pairs.insert(pair));
                rejected.insert(event.client_order_id);
            }
            event => panic!("unexpected order event: {event:?}"),
        }
    }

    assert_no_execution_event(&mut rx).await;
    let bodies = state.batch_cancel_bodies.lock().await;
    let completed_ids = bodies[0]
        .as_array()
        .unwrap()
        .iter()
        .map(|id| client_ids[id.as_str().unwrap()])
        .collect::<HashSet<_>>();
    let failed_ids = bodies[1]
        .as_array()
        .unwrap()
        .iter()
        .map(|id| client_ids[id.as_str().unwrap()])
        .collect::<HashSet<_>>();
    let unsent_ids = client_ids
        .values()
        .copied()
        .filter(|id| !completed_ids.contains(id) && !failed_ids.contains(id))
        .collect::<HashSet<_>>();

    assert_eq!(
        bodies
            .iter()
            .map(|body| body.as_array().unwrap().len())
            .collect::<Vec<_>>(),
        [120, 120],
    );

    let expected_pairs = root_cause.map_or(expected_pairs, |cause| {
        bodies
            .iter()
            .flat_map(|body| body.as_array().unwrap())
            .map(|id| (client_ids[id.as_str().unwrap()], Some(cause)))
            .chain(unsent_ids.iter().map(|id| (*id, Some(cause))))
            .collect::<Vec<_>>()
    });

    let expected_outcomes = expected_pairs
        .into_iter()
        .skip(if ambiguous { 240 } else { 120 })
        .collect::<HashSet<_>>();
    assert_eq!(seen_pairs, expected_outcomes);
    assert_eq!(canceled, completed_ids);
    assert_eq!(
        rejected,
        if ambiguous {
            HashSet::new()
        } else {
            failed_ids
        }
    );
    assert_eq!(unsent, root_cause.map_or(expected_unsent, |_| unsent_ids));
    assert_eq!(*state.batch_cancel_delete_count.lock().await, 2);
}

#[rstest]
#[case::batch(1_121, TEST_CHUNK_PRIVATE_KEY, CancelChunkRetry::Succeeds)]
#[case::late_failure(121, TEST_CHUNK_FAILURE_PRIVATE_KEY, CancelChunkRetry::Exhausts)]
#[case::tier_downgrade(241, TEST_CHUNK_DOWNGRADE_PRIVATE_KEY, CancelChunkRetry::Downgrades)]
#[tokio::test]
async fn test_group_cancel_orders_bounds_retries_and_result_processing(
    #[case] order_count: usize,
    #[case] private_key: &str,
    #[case] chunk_retry: CancelChunkRetry,
) {
    let state = TestServerState::default();
    state
        .batch_cancel_echo_rejections
        .store(true, Ordering::Release);

    match chunk_retry {
        CancelChunkRetry::Succeeds => {
            state.batch_cancel_response_statuses.lock().await.extend([
                StatusCode::OK,
                StatusCode::INTERNAL_SERVER_ERROR,
                StatusCode::OK,
                StatusCode::OK,
            ]);
            let mut headers = HeaderMap::new();
            headers.insert("poly-ratelimit-tier", "Gold".parse().unwrap());
            state
                .batch_cancel_response_headers
                .lock()
                .await
                .push_back(headers);
        }
        CancelChunkRetry::Exhausts => {
            state.batch_cancel_response_statuses.lock().await.extend([
                StatusCode::OK,
                StatusCode::INTERNAL_SERVER_ERROR,
                StatusCode::INTERNAL_SERVER_ERROR,
            ]);
        }
        CancelChunkRetry::Downgrades => {
            state.batch_cancel_response_statuses.lock().await.extend([
                StatusCode::OK,
                StatusCode::INTERNAL_SERVER_ERROR,
                StatusCode::OK,
                StatusCode::OK,
            ]);
            let mut headers = state.batch_cancel_response_headers.lock().await;

            for tier in ["Gold", "Standard"] {
                let mut response_headers = HeaderMap::new();
                response_headers.insert("poly-ratelimit-tier", tier.parse().unwrap());
                headers.push_back(response_headers);
            }
        }
    }

    let addr = start_mock_server(state.clone()).await;
    let mut config = create_test_exec_config_with_retries(addr, 1);
    config.private_key = Some(private_key.into());
    let (mut client, mut rx, cache) = create_test_execution_client_from_config(config);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    let mut cancels = Vec::with_capacity(order_count);
    let mut expected_client_order_ids = HashSet::with_capacity(order_count);
    let mut venue_order_ids = Vec::with_capacity(order_count);
    for index in 0..order_count {
        let client_order_id = format!("O-CHUNK-{index}");
        let venue_order_id = format!("0x{index:064x}");
        let mut order = make_limit_order(
            &client_order_id,
            instrument_id,
            OrderSide::Buy,
            false,
            false,
            false,
            TimeInForce::Gtc,
        );
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        submit_and_accept_order(&cache, &mut order, &venue_order_id);
        cancels.push(make_cancel_cmd(&client_order_id, instrument_id));
        expected_client_order_ids.insert(client_order_id);
        venue_order_ids.push(venue_order_id);
    }

    client
        .batch_cancel_orders(BatchCancelOrders::new(
            TraderId::from("TESTER-001"),
            Some(*POLYMARKET_CLIENT_ID),
            StrategyId::from("S-001"),
            instrument_id,
            cancels,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();

    let mut processed_client_order_ids = HashSet::with_capacity(order_count);

    let expected_processed_count = if matches!(chunk_retry, CancelChunkRetry::Exhausts) {
        120
    } else {
        order_count
    };

    for _ in 0..expected_processed_count {
        let event = assert_order_event(recv_execution_event(&mut rx).await, "CancelRejected");

        let OrderEventAny::CancelRejected(event) = event else {
            unreachable!();
        };

        assert!(processed_client_order_ids.insert(event.client_order_id.to_string()));
    }

    assert_no_execution_event(&mut rx).await;

    let bodies = state.batch_cancel_bodies.lock().await;
    let body_lengths = bodies
        .iter()
        .map(|body| body.as_array().unwrap().len())
        .collect::<Vec<_>>();

    match chunk_retry {
        CancelChunkRetry::Succeeds => {
            assert_eq!(body_lengths, vec![120, 1_000, 1_000, 1]);
            assert_eq!(bodies[1], bodies[2]);
        }
        CancelChunkRetry::Exhausts => {
            assert_eq!(body_lengths, vec![120, 1, 1]);
            assert_eq!(bodies[1], bodies[2]);
        }
        CancelChunkRetry::Downgrades => {
            assert_eq!(body_lengths, vec![120, 121, 120, 1]);
        }
    }

    let successful_body_indices: &[usize] = match chunk_retry {
        CancelChunkRetry::Succeeds => &[0, 2, 3],
        CancelChunkRetry::Exhausts => &[0],
        CancelChunkRetry::Downgrades => &[0, 2, 3],
    };

    let successful_order_ids = bodies
        .iter()
        .enumerate()
        .filter(|(index, _)| successful_body_indices.contains(index))
        .flat_map(|(_, body)| body.as_array().unwrap())
        .map(|order_id| order_id.as_str().unwrap().to_string())
        .collect::<HashSet<_>>();

    let expected_successful_order_ids = if matches!(chunk_retry, CancelChunkRetry::Exhausts) {
        venue_order_ids[..120].iter().cloned().collect()
    } else {
        venue_order_ids.iter().cloned().collect()
    };

    assert_eq!(successful_order_ids, expected_successful_order_ids);

    let expected_processed_ids = if matches!(chunk_retry, CancelChunkRetry::Exhausts) {
        (0..120).map(|index| format!("O-CHUNK-{index}")).collect()
    } else {
        expected_client_order_ids
    };

    assert_eq!(processed_client_order_ids, expected_processed_ids);
    assert_eq!(*state.batch_cancel_delete_count.lock().await, bodies.len());
}

#[rstest]
#[tokio::test]
async fn test_batch_cancel_orders_whole_http_failure_does_not_emit_cancel_rejected_per_order() {
    let state = TestServerState::default();
    *state.batch_cancel_response_status.lock().await = StatusCode::INTERNAL_SERVER_ERROR;
    *state.batch_cancel_response.lock().await = Some(json!({"error": "batch cancel failed"}));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client_with_retries(addr, 2);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");

    let mut order1 = make_limit_order(
        "O-BATCH-FAIL-1",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order1.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order1, "0xvenue-batch-fail-1");

    let mut order2 = make_limit_order(
        "O-BATCH-FAIL-2",
        instrument_id,
        OrderSide::Sell,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order2.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order2, "0xvenue-batch-fail-2");

    let cancels = vec![
        make_cancel_cmd("O-BATCH-FAIL-1", instrument_id),
        make_cancel_cmd("O-BATCH-FAIL-2", instrument_id),
    ];

    let cmd = BatchCancelOrders::new(
        TraderId::from("TESTER-001"),
        Some(*POLYMARKET_CLIENT_ID),
        StrategyId::from("S-001"),
        instrument_id,
        cancels,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    client.batch_cancel_orders(cmd).unwrap();

    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.batch_cancel_delete_count.lock().await == 3 }
        },
        Duration::from_secs(5),
    )
    .await;

    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[case(ShutdownCancelMode::Individual)]
#[case(ShutdownCancelMode::CancelAll)]
#[case(ShutdownCancelMode::Batch)]
#[tokio::test]
async fn test_stop_does_not_abort_shutdown_cancel_response(#[case] mode: ShutdownCancelMode) {
    let state = TestServerState::default();
    let venue_order_id = "0xvenue-shutdown-cancel";
    let rejection = json!({
        "canceled": [],
        "not_canceled": {(venue_order_id): "order not found"}
    });
    *state.cancel_response.lock().await = Some(rejection.clone());
    *state.batch_cancel_response.lock().await = Some(rejection.clone());
    *state.market_cancel_response.lock().await = Some(rejection);
    state.cancel_request_gate.enable();
    state.batch_cancel_request_gate.enable();
    state.market_cancel_request_gate.enable();

    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let mut order = make_limit_order(
        "O-SHUTDOWN-CANCEL",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, venue_order_id);

    let cancel = make_cancel_cmd("O-SHUTDOWN-CANCEL", instrument_id);
    match mode {
        ShutdownCancelMode::Individual => client.cancel_order(cancel).unwrap(),
        ShutdownCancelMode::CancelAll => client
            .cancel_all_orders(CancelAllOrders::new(
                TraderId::from("TESTER-001"),
                Some(*POLYMARKET_CLIENT_ID),
                StrategyId::from("S-001"),
                instrument_id,
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap(),
        ShutdownCancelMode::Batch => client
            .batch_cancel_orders(BatchCancelOrders::new(
                TraderId::from("TESTER-001"),
                Some(*POLYMARKET_CLIENT_ID),
                StrategyId::from("S-001"),
                instrument_id,
                vec![cancel],
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap(),
    }

    let gate = match mode {
        ShutdownCancelMode::Individual => state.cancel_request_gate.clone(),
        ShutdownCancelMode::CancelAll => state.market_cancel_request_gate.clone(),
        ShutdownCancelMode::Batch => state.batch_cancel_request_gate.clone(),
    };

    wait_until_async(
        || {
            let gate = gate.clone();
            async move { gate.started() == 1 }
        },
        Duration::from_secs(1),
    )
    .await;

    client.stop().unwrap();
    gate.release();

    let event = tokio::time::timeout(Duration::from_secs(1), rx.recv())
        .await
        .expect("shutdown cancel response should be processed")
        .expect("execution event channel should remain open");
    assert_order_event(event, "CancelRejected");
}

#[rstest]
#[tokio::test]
async fn test_disconnect_waits_for_shutdown_cancel_response() {
    let state = TestServerState::default();
    let venue_order_id = "0xvenue-disconnect-cancel";
    *state.cancel_response.lock().await = Some(json!({
        "canceled": [],
        "not_canceled": {(venue_order_id): "order not found"}
    }));
    state.cancel_request_gate.enable();

    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("POLYMARKET-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    let mut order = make_limit_order(
        "O-DISCONNECT-CANCEL",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, venue_order_id);
    client
        .cancel_order(make_cancel_cmd("O-DISCONNECT-CANCEL", instrument_id))
        .unwrap();

    wait_until_async(
        || {
            let gate = state.cancel_request_gate.clone();
            async move { gate.started() == 1 }
        },
        Duration::from_secs(1),
    )
    .await;

    let mut disconnect = Box::pin(client.disconnect());
    assert!(
        tokio::time::timeout(Duration::from_millis(1_200), disconnect.as_mut())
            .await
            .is_err(),
        "disconnect should preserve the in-flight cancel through its configured request timeout"
    );

    state.cancel_request_gate.release();
    disconnect.await.unwrap();

    let event = tokio::time::timeout(Duration::from_secs(1), rx.recv())
        .await
        .expect("disconnect cancel response should be processed")
        .expect("execution event channel should remain open");
    assert_order_event(event, "CancelRejected");
}

#[rstest]
#[tokio::test]
async fn test_disconnect_applies_cancel_response_inside_shutdown_budget() {
    let state = TestServerState::default();
    let venue_order_id = "0xvenue-disconnect-budget-applied";
    *state.cancel_response.lock().await = Some(json!({
        "canceled": [],
        "not_canceled": {(venue_order_id): "order not found"}
    }));
    state.cancel_request_gate.enable();

    let addr = start_mock_server(state.clone()).await;
    let mut config = create_test_exec_config(addr);
    config.http_timeout_secs = 60;
    let (mut client, mut rx, cache) = create_test_execution_client_from_config(config);
    add_test_account_to_cache(&cache, AccountId::from("POLYMARKET-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    let mut order = make_limit_order(
        "O-DISCONNECT-BUDGET-APPLIED",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, venue_order_id);
    mark_pending_cancel(&cache, &mut order);
    client
        .cancel_order(make_cancel_cmd(
            "O-DISCONNECT-BUDGET-APPLIED",
            instrument_id,
        ))
        .unwrap();
    wait_until_async(
        || {
            let gate = state.cancel_request_gate.clone();
            async move { gate.started() == 1 }
        },
        Duration::from_secs(1),
    )
    .await;

    let mut disconnect = Box::pin(client.disconnect());
    assert!(
        tokio::time::timeout(Duration::from_millis(200), disconnect.as_mut())
            .await
            .is_err(),
        "disconnect should still be waiting when the cancel response is released"
    );
    let started = tokio::time::Instant::now();
    state.cancel_request_gate.release();
    disconnect.await.unwrap();

    assert!(
        started.elapsed() < Duration::from_secs(3),
        "a cancel response inside the shutdown budget should be applied, elapsed {:?}",
        started.elapsed()
    );
    assert!(!client.is_connected());
    let event = tokio::time::timeout(Duration::from_secs(1), rx.recv())
        .await
        .expect("in-budget cancel response should be processed")
        .expect("execution event channel should remain open");
    assert_order_event(event, "CancelRejected");
}

#[rstest]
#[tokio::test]
async fn test_disconnect_bounds_unconfirmed_cancel() {
    let state = TestServerState::default();
    let venue_order_id = "0xvenue-disconnect-budget-held";
    *state.cancel_response.lock().await = Some(json!({
        "canceled": [venue_order_id],
        "not_canceled": {}
    }));
    state.cancel_request_gate.enable();

    let addr = start_mock_server(state.clone()).await;
    let mut config = create_test_exec_config(addr);
    config.http_timeout_secs = 60;
    let (mut client, mut rx, cache) = create_test_execution_client_from_config(config);
    add_test_account_to_cache(&cache, AccountId::from("POLYMARKET-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    let mut order = make_limit_order(
        "O-DISCONNECT-BUDGET-HELD",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, venue_order_id);
    mark_pending_cancel(&cache, &mut order);
    client
        .cancel_order(make_cancel_cmd("O-DISCONNECT-BUDGET-HELD", instrument_id))
        .unwrap();
    wait_until_async(
        || {
            let gate = state.cancel_request_gate.clone();
            async move { gate.started() == 1 }
        },
        Duration::from_secs(1),
    )
    .await;

    let started = tokio::time::Instant::now();
    tokio::time::timeout(Duration::from_secs(12), client.disconnect())
        .await
        .expect("disconnect should finish inside the node disconnect timeout")
        .unwrap();
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_secs(9),
        "disconnect took {elapsed:?}, past the bounded shutdown budget"
    );
    assert!(
        elapsed >= Duration::from_secs(5),
        "disconnect returned in {elapsed:?}, before the shutdown budget"
    );
    assert!(!client.is_connected());
    assert_eq!(
        cache
            .borrow()
            .order(&order.client_order_id())
            .expect("order should remain cached")
            .status(),
        OrderStatus::PendingCancel
    );
    state.cancel_request_gate.release();
    tokio::task::yield_now().await;
    assert_no_terminal_cancel(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_dropped_disconnect_marks_client_disconnected_without_cancel() {
    let state = TestServerState::default();
    let venue_order_id = "0xvenue-disconnect-dropped";
    *state.cancel_response.lock().await = Some(json!({
        "canceled": [venue_order_id],
        "not_canceled": {}
    }));
    state.cancel_request_gate.enable();

    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("POLYMARKET-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    let mut order = make_limit_order(
        "O-DISCONNECT-DROPPED",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, venue_order_id);
    mark_pending_cancel(&cache, &mut order);
    client
        .cancel_order(make_cancel_cmd("O-DISCONNECT-DROPPED", instrument_id))
        .unwrap();
    wait_until_async(
        || {
            let gate = state.cancel_request_gate.clone();
            async move { gate.started() == 1 }
        },
        Duration::from_secs(1),
    )
    .await;

    let mut disconnect = Box::pin(client.disconnect());
    assert!(
        tokio::time::timeout(Duration::from_millis(1_200), disconnect.as_mut())
            .await
            .is_err(),
        "disconnect should still be waiting when the future is dropped"
    );
    drop(disconnect);

    assert!(!client.is_connected());
    state.cancel_request_gate.release();
    tokio::task::yield_now().await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_no_terminal_cancel(&mut rx).await;
    assert_eq!(
        cache
            .borrow()
            .order(&order.client_order_id())
            .expect("order should remain cached")
            .status(),
        OrderStatus::PendingCancel
    );
}

fn mark_pending_cancel(cache: &Rc<RefCell<Cache>>, order: &mut OrderAny) {
    let pending_cancel = OrderPendingCancel::new(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        Some(AccountId::from("POLYMARKET-001")),
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        false,
        order.venue_order_id(),
        None,
    );

    *order = cache
        .borrow_mut()
        .update_order(&OrderEventAny::PendingCancel(pending_cancel))
        .unwrap();
}

async fn assert_no_terminal_cancel(rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>) {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(200);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return;
        }

        match tokio::time::timeout(remaining, rx.recv()).await {
            Err(_) => return,
            Ok(None) => panic!("execution event channel closed"),
            Ok(Some(ExecutionEvent::Order(OrderEventAny::Canceled(event)))) => {
                panic!("unconfirmed cancel was reported as canceled: {event:?}")
            }
            Ok(Some(ExecutionEvent::Order(OrderEventAny::CancelRejected(event)))) => {
                panic!("unconfirmed cancel was reported as rejected: {event:?}")
            }
            Ok(Some(_)) => {}
        }
    }
}

fn submit_and_pending_cancel(cache: &Rc<RefCell<Cache>>, order: &mut OrderAny) {
    let account_id = AccountId::from("POLYMARKET-001");
    let submitted = TestOrderEventStubs::submitted(order, account_id);
    *order = cache.borrow_mut().update_order(&submitted).unwrap();

    let pending_cancel = OrderPendingCancel::new(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        Some(account_id),
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        false,
        None, // No venue_order_id yet
        None,
    );

    *order = cache
        .borrow_mut()
        .update_order(&OrderEventAny::PendingCancel(pending_cancel))
        .unwrap();
}

#[rstest]
#[tokio::test]
async fn test_cancel_order_deferred_when_no_venue_order_id() {
    let state = TestServerState::default();
    *state.order_response.lock().await = Some(constructed_order_response("live"));
    *state.cancel_response.lock().await = Some(json!({
        "canceled": [DEFAULT_ACCEPTED_ORDER_ID],
        "not_canceled": {}
    }));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);

    let mut order = make_limit_order(
        "O-DEFERRED-CANCEL",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );

    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    // Transition order to PENDING_CANCEL without a venue_order_id
    submit_and_pending_cancel(&cache, &mut order);

    // Cancel should be deferred (no venue_order_id available)
    let cmd = make_cancel_cmd("O-DEFERRED-CANCEL", instrument_id);
    client.cancel_order(cmd).unwrap();

    // No events emitted yet
    assert!(rx.try_recv().is_err());

    // Submit the order, triggering the HTTP response with a venue_order_id.
    // handle_order_response detects the pending cancel and issues the deferred cancel.
    let submit_cmd = make_submit_cmd(&order, instrument_id);
    client.submit_order(submit_cmd).unwrap();

    let event = recv_execution_event(&mut rx).await;
    assert_order_event(event, "Submitted");

    // Accepted event (async, from HTTP response)
    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_order_event(event, "Accepted");

    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.cancel_delete_count.lock().await == 1 }
        },
        Duration::from_secs(5),
    )
    .await;

    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[case(ShutdownCancelMode::CancelAll, true)]
#[case(ShutdownCancelMode::Batch, true)]
#[case(ShutdownCancelMode::CancelAll, false)]
#[case(ShutdownCancelMode::Batch, false)]
#[tokio::test]
async fn test_group_cancel_around_batch_submit_ack_is_not_lost(
    #[case] mode: ShutdownCancelMode,
    #[case] cancel_before_ack: bool,
) {
    let state = TestServerState::default();
    let venue_order_ids = ["0xvenue-group-deferred-1", "0xvenue-group-deferred-2"];
    *state.batch_order_response.lock().await = Some(json!([
        {"success": true, "orderID": venue_order_ids[0], "errorMsg": null},
        {"success": true, "orderID": venue_order_ids[1], "errorMsg": null}
    ]));
    *state.cancel_response.lock().await = Some(json!({
        "canceled": venue_order_ids,
        "not_canceled": {}
    }));
    *state.batch_cancel_response.lock().await = Some(json!({
        "canceled": venue_order_ids,
        "not_canceled": {}
    }));
    state.batch_order_request_gate.enable();

    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);

    let mut orders: Vec<OrderAny> = (0..2)
        .map(|index| {
            make_limit_order(
                &format!("O-GROUP-DEFERRED-{index}"),
                instrument_id,
                OrderSide::Buy,
                false,
                false,
                false,
                TimeInForce::Gtc,
            )
        })
        .collect();

    for order in &orders {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    client
        .submit_order_list(make_submit_order_list_cmd(instrument_id, &orders))
        .unwrap();
    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");

    wait_until_async(
        || {
            let gate = state.batch_order_request_gate.clone();
            async move { gate.started() == 1 }
        },
        Duration::from_secs(1),
    )
    .await;

    for order in &mut orders {
        submit_and_pending_cancel(&cache, order);
    }

    if !cancel_before_ack {
        state.batch_order_request_gate.release();
        assert_order_event(recv_execution_event(&mut rx).await, "Accepted");
        assert_order_event(recv_execution_event(&mut rx).await, "Accepted");
    }

    match mode {
        ShutdownCancelMode::CancelAll => client
            .cancel_all_orders(CancelAllOrders::new(
                TraderId::from("TESTER-001"),
                Some(*POLYMARKET_CLIENT_ID),
                StrategyId::from("S-001"),
                instrument_id,
                Some(OrderSide::Buy),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap(),
        ShutdownCancelMode::Batch => client
            .batch_cancel_orders(BatchCancelOrders::new(
                TraderId::from("TESTER-001"),
                Some(*POLYMARKET_CLIENT_ID),
                StrategyId::from("S-001"),
                instrument_id,
                orders
                    .iter()
                    .map(|order| make_cancel_cmd(order.client_order_id().as_str(), instrument_id))
                    .collect(),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap(),
        ShutdownCancelMode::Individual => unreachable!(),
    }

    if cancel_before_ack {
        state.batch_order_request_gate.release();
        assert_order_event(recv_execution_event(&mut rx).await, "Accepted");
        assert_order_event(recv_execution_event(&mut rx).await, "Accepted");
    }

    wait_until_async(
        || {
            let state = state.clone();

            async move {
                if cancel_before_ack {
                    *state.cancel_delete_count.lock().await == 2
                } else {
                    *state.batch_cancel_delete_count.lock().await == 1
                }
            }
        },
        Duration::from_secs(1),
    )
    .await;

    assert!(state.open_order_ids.lock().await.is_empty());
}

#[rstest]
#[tokio::test]
async fn test_submit_cancel_stop_cancels_order_accepted_after_stop() {
    let state = TestServerState::default();
    *state.order_response.lock().await = Some(json!({
        "success": true,
        "orderID": DEFAULT_ACCEPTED_ORDER_ID,
        "errorMsg": null
    }));
    *state.cancel_response.lock().await = Some(json!({
        "canceled": [DEFAULT_ACCEPTED_ORDER_ID],
        "not_canceled": {}
    }));
    state.order_request_gate.enable();

    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let mut order = make_limit_order(
        "O-SUBMIT-CANCEL-STOP",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        true,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_pending_cancel(&cache, &mut order);

    client
        .cancel_order(make_cancel_cmd("O-SUBMIT-CANCEL-STOP", instrument_id))
        .unwrap();
    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();
    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");

    wait_until_async(
        || {
            let gate = state.order_request_gate.clone();
            async move { gate.started() == 1 }
        },
        Duration::from_secs(1),
    )
    .await;

    client.stop().unwrap();
    state.order_request_gate.release();

    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.cancel_delete_count.lock().await == 1 }
        },
        Duration::from_secs(1),
    )
    .await;

    assert!(state.open_order_ids.lock().await.is_empty());
}

#[rstest]
#[tokio::test]
async fn test_repeated_submit_cancel_shutdown_interleavings_leave_no_open_orders() {
    const ITERATIONS: usize = 16;

    let state = TestServerState::default();
    state.order_request_gate.enable();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    add_test_account_to_cache(&cache, AccountId::from("POLYMARKET-001"));

    for index in 0..ITERATIONS {
        let client_order_id = format!("O-SHUTDOWN-STRESS-{index}");
        let venue_order_id = format!("0xvenue-shutdown-stress-{index}");
        *state.order_response.lock().await = Some(json!({
            "success": true,
            "orderID": venue_order_id,
            "errorMsg": null
        }));
        *state.cancel_response.lock().await = Some(json!({
            "canceled": [venue_order_id],
            "not_canceled": {}
        }));

        client.start().unwrap();
        client.connect().await.unwrap();

        while rx.try_recv().is_ok() {}

        let mut order = make_limit_order(
            &client_order_id,
            instrument_id,
            OrderSide::Buy,
            false,
            false,
            true,
            TimeInForce::Gtc,
        );
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        submit_and_pending_cancel(&cache, &mut order);

        client
            .cancel_order(make_cancel_cmd(&client_order_id, instrument_id))
            .unwrap();
        client
            .submit_order(make_submit_cmd(&order, instrument_id))
            .unwrap();
        assert_order_event(recv_execution_event(&mut rx).await, "Submitted");

        wait_until_async(
            || {
                let gate = state.order_request_gate.clone();
                async move { gate.started() == index + 1 }
            },
            Duration::from_secs(1),
        )
        .await;

        if index % 2 == 0 {
            client.stop().unwrap();
            state.order_request_gate.release();
        } else {
            let mut disconnect = Box::pin(client.disconnect());
            assert!(
                tokio::time::timeout(Duration::from_millis(20), disconnect.as_mut())
                    .await
                    .is_err(),
                "disconnect should wait for the held submit and its deferred cancel"
            );
            state.order_request_gate.release();
            disconnect.await.unwrap();
            client.stop().unwrap();
        }

        wait_until_async(
            || {
                let state = state.clone();
                async move { *state.cancel_delete_count.lock().await == index + 1 }
            },
            Duration::from_secs(1),
        )
        .await;

        assert_order_event(recv_execution_event(&mut rx).await, "Accepted");
        assert!(state.open_order_ids.lock().await.is_empty());
    }
}

#[rstest]
#[case(ShutdownAction::Stop)]
#[case(ShutdownAction::Disconnect)]
#[tokio::test]
async fn test_batch_submit_cancel_shutdown_cancels_orders_accepted_during_shutdown(
    #[case] action: ShutdownAction,
) {
    let state = TestServerState::default();
    let venue_order_ids = ["0xvenue-batch-stop-1", "0xvenue-batch-stop-2"];
    *state.batch_order_response.lock().await = Some(json!([
        {
            "success": true,
            "orderID": venue_order_ids[0],
            "errorMsg": null
        },
        {
            "success": true,
            "orderID": venue_order_ids[1],
            "errorMsg": null
        }
    ]));
    *state.cancel_response.lock().await = Some(json!({
        "canceled": venue_order_ids,
        "not_canceled": {}
    }));
    state.batch_order_request_gate.enable();

    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("POLYMARKET-001"));
    client.start().unwrap();
    if matches!(action, ShutdownAction::Disconnect) {
        client.connect().await.unwrap();

        while rx.try_recv().is_ok() {}
    }

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);

    let mut orders: Vec<OrderAny> = (0..2)
        .map(|index| {
            make_limit_order(
                &format!("O-BATCH-SUBMIT-CANCEL-STOP-{index}"),
                instrument_id,
                OrderSide::Buy,
                false,
                false,
                true,
                TimeInForce::Gtc,
            )
        })
        .collect();

    for order in &mut orders {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        submit_and_pending_cancel(&cache, order);
        client
            .cancel_order(make_cancel_cmd(
                order.client_order_id().as_str(),
                instrument_id,
            ))
            .unwrap();
    }

    client
        .submit_order_list(make_submit_order_list_cmd(instrument_id, &orders))
        .unwrap();
    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");

    wait_until_async(
        || {
            let gate = state.batch_order_request_gate.clone();
            async move { gate.started() == 1 }
        },
        Duration::from_secs(1),
    )
    .await;

    match action {
        ShutdownAction::Stop => {
            client.stop().unwrap();
            state.batch_order_request_gate.release();
        }
        ShutdownAction::Disconnect => {
            let mut disconnect = Box::pin(client.disconnect());
            assert!(
                tokio::time::timeout(Duration::from_millis(50), disconnect.as_mut())
                    .await
                    .is_err(),
                "disconnect should wait for the held batch submit and deferred cancels"
            );
            state.batch_order_request_gate.release();
            disconnect.await.unwrap();
            assert_eq!(*state.cancel_delete_count.lock().await, 2);
            assert!(state.open_order_ids.lock().await.is_empty());
            client.stop().unwrap();
        }
    }

    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.cancel_delete_count.lock().await == 2 }
        },
        Duration::from_secs(1),
    )
    .await;

    assert!(state.open_order_ids.lock().await.is_empty());
}

#[rstest]
#[tokio::test]
async fn test_cancel_order_deferred_with_already_done_response() {
    let state = TestServerState::default();
    // Mock server returns "already canceled or matched" for the cancel
    *state.order_response.lock().await = Some(json!({
        "success": true,
        "orderID": CANCEL_ALREADY_DONE_ORDER_ID,
        "errorMsg": null
    }));
    *state.cancel_response.lock().await = Some(load_json("http_cancel_response_failed.json"));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);

    let mut order = make_limit_order(
        "O-DEFERRED-DONE",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );

    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    submit_and_pending_cancel(&cache, &mut order);

    let cmd = make_cancel_cmd("O-DEFERRED-DONE", instrument_id);
    client.cancel_order(cmd).unwrap();

    let submit_cmd = make_submit_cmd(&order, instrument_id);
    client.submit_order(submit_cmd).unwrap();

    // Submitted
    let event = recv_execution_event(&mut rx).await;
    assert_order_event(event, "Submitted");

    // Accepted
    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_order_event(event, "Accepted");

    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.cancel_delete_count.lock().await == 1 }
        },
        Duration::from_secs(5),
    )
    .await;

    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_cancel_order_deferred_ambiguous_http_failure_does_not_emit_cancel_rejected() {
    let state = TestServerState::default();
    *state.order_response.lock().await = Some(json!({
        "success": true,
        "orderID": "0xvenue-deferred-ambiguous",
        "errorMsg": null
    }));
    *state.cancel_response_status.lock().await = StatusCode::INTERNAL_SERVER_ERROR;
    *state.cancel_response.lock().await = Some(json!({"error": "deferred cancel failed"}));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client_with_retries(addr, 2);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);

    let mut order = make_limit_order(
        "O-DEFERRED-AMBIGUOUS",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );

    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    submit_and_pending_cancel(&cache, &mut order);

    let cmd = make_cancel_cmd("O-DEFERRED-AMBIGUOUS", instrument_id);
    client.cancel_order(cmd).unwrap();

    let submit_cmd = make_submit_cmd(&order, instrument_id);
    client.submit_order(submit_cmd).unwrap();

    let event = recv_execution_event(&mut rx).await;
    assert_order_event(event, "Submitted");

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_order_event(event, "Accepted");

    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.cancel_delete_count.lock().await == 3 }
        },
        Duration::from_secs(5),
    )
    .await;

    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[case::ambiguous_http_failure(
    StatusCode::INTERNAL_SERVER_ERROR,
    json!({"error": "cancel uncertain"})
)]
#[case::response_omits_order(
    StatusCode::OK,
    json!({"canceled": [], "not_canceled": {}})
)]
#[tokio::test]
async fn test_cancel_order_deferred_unresolved_outcome_releases_pending_cancel(
    #[case] cancel_status: StatusCode,
    #[case] cancel_body: Value,
) {
    let venue_order_id = "0xvenue-deferred-unresolved";
    let state = TestServerState::default();
    *state.order_response.lock().await = Some(json!({
        "success": true,
        "orderID": venue_order_id,
        "errorMsg": null
    }));
    *state.cancel_response_status.lock().await = cancel_status;
    *state.cancel_response.lock().await = Some(cancel_body);
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let mut order = make_limit_order_at_price_and_quantity(
        "O-DEFERRED-UNRESOLVED",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
        Price::from("0.5000"),
        Quantity::from("10.0000"),
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_pending_cancel(&cache, &mut order);

    client
        .cancel_order(make_cancel_cmd("O-DEFERRED-UNRESOLVED", instrument_id))
        .unwrap();
    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();

    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    let accepted = assert_order_event(recv_execution_event(&mut rx).await, "Accepted");
    order = cache.borrow_mut().update_order(&accepted).unwrap();
    assert_eq!(order.status(), OrderStatus::Accepted);

    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.cancel_delete_count.lock().await == 1 }
        },
        Duration::from_secs(5),
    )
    .await;

    assert_no_execution_event(&mut rx).await;
    let modify_cmd = make_modify_cmd(
        "O-DEFERRED-UNRESOLVED",
        instrument_id,
        Some(Quantity::from("12.0000")),
        None,
    );
    mark_order_pending_update(&cache, &mut order, modify_cmd.command_id);
    client.modify_order(modify_cmd).unwrap();
    wait_until_async(
        || async { *state.cancel_delete_count.lock().await == 2 },
        Duration::from_secs(5),
    )
    .await;
    assert_no_execution_event(&mut rx).await;
    let after = cache
        .borrow()
        .try_order_owned(&order.client_order_id())
        .unwrap();
    assert_eq!(after.status(), OrderStatus::PendingUpdate);
    assert_eq!(after.quantity(), Quantity::from("10.0000"));
    assert_eq!(
        after.venue_order_id(),
        Some(VenueOrderId::from(venue_order_id))
    );
    assert_eq!(*state.cancel_delete_count.lock().await, 2);
    assert_eq!(*state.order_post_count.lock().await, 1);
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_cancel_order_deferred_definitive_failure_releases_pending_cancel() {
    let venue_order_id = "0xvenue-deferred-definitive";
    let state = TestServerState::default();
    *state.order_response.lock().await = Some(json!({
        "success": true,
        "orderID": venue_order_id,
        "errorMsg": null
    }));
    *state.cancel_response_status.lock().await = StatusCode::BAD_REQUEST;
    *state.cancel_response.lock().await = Some(json!({"error": "order does not exist"}));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let mut order = make_limit_order_at_price_and_quantity(
        "O-DEFERRED-DEFINITIVE",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
        Price::from("0.5000"),
        Quantity::from("10.0000"),
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_pending_cancel(&cache, &mut order);

    client
        .cancel_order(make_cancel_cmd("O-DEFERRED-DEFINITIVE", instrument_id))
        .unwrap();
    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();

    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    let accepted = assert_order_event(recv_execution_event(&mut rx).await, "Accepted");
    cache.borrow_mut().update_order(&accepted).unwrap();

    let cancel_rejected = assert_order_event(recv_execution_event(&mut rx).await, "CancelRejected");
    assert_eq!(order_event_reason(&cancel_rejected), "order does not exist");
    order = cache.borrow_mut().update_order(&cancel_rejected).unwrap();
    assert_eq!(order.status(), OrderStatus::Accepted);

    let modify_cmd = make_modify_cmd(
        "O-DEFERRED-DEFINITIVE",
        instrument_id,
        Some(Quantity::from("12.0000")),
        None,
    );
    let cause = modify_cmd.command_id;
    mark_order_pending_update(&cache, &mut order, cause);
    client.modify_order(modify_cmd).unwrap();
    let rejected = assert_order_event(recv_execution_event(&mut rx).await, "ModifyRejected");

    let OrderEventAny::ModifyRejected(event) = &rejected else {
        unreachable!()
    };

    assert_eq!(event.causation_id, Some(cause));
    assert_eq!(event.reason.as_str(), "order does not exist");
    order = cache.borrow_mut().update_order(&rejected).unwrap();
    assert_eq!(order.status(), OrderStatus::Accepted);
    assert_eq!(order.quantity(), Quantity::from("10.0000"));
    assert_eq!(
        order.venue_order_id(),
        Some(VenueOrderId::from(venue_order_id))
    );
    assert_eq!(*state.cancel_delete_count.lock().await, 2);
    assert_eq!(*state.order_post_count.lock().await, 1);
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[case::single(false)]
#[case::batch_repeated(true)]
#[tokio::test]
async fn test_cancel_order_deferred_explicit_structured_rejection_emits_cancel_rejected(
    #[case] batch: bool,
) {
    let state = TestServerState::default();
    // Mock server returns an unexpected cancel failure
    *state.order_response.lock().await = Some(json!({
        "success": true,
        "orderID": "0xvenue-deferred-reject",
        "errorMsg": null
    }));
    *state.cancel_response.lock().await = Some(json!({
        "canceled": [],
        "not_canceled": {
            "0xvenue-deferred-reject": "order not found"
        }
    }));
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);

    let mut order = make_limit_order(
        "O-DEFERRED-REJECT",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );

    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    submit_and_pending_cancel(&cache, &mut order);

    let cmd = make_cancel_cmd("O-DEFERRED-REJECT", instrument_id);
    let first_id = cmd.command_id;
    let second = make_cancel_cmd("O-DEFERRED-REJECT", instrument_id);
    let second_id = second.command_id;

    if batch {
        client
            .batch_cancel_orders(BatchCancelOrders::new(
                TraderId::from("TESTER-001"),
                Some(*POLYMARKET_CLIENT_ID),
                StrategyId::from("S-001"),
                instrument_id,
                vec![cmd, second],
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap();
    } else {
        client.cancel_order(cmd).unwrap();
        client.cancel_order(second).unwrap();
    }

    let submit_cmd = make_submit_cmd(&order, instrument_id);
    client.submit_order(submit_cmd).unwrap();

    // Submitted
    let event = recv_execution_event(&mut rx).await;
    assert_order_event(event, "Submitted");

    // Accepted
    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_order_event(event, "Accepted");

    // Deferred cancel gets "order not found" which emits CancelRejected
    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    let first = assert_order_event(event, "CancelRejected");
    let second = assert_order_event(recv_execution_event(&mut rx).await, "CancelRejected");

    let OrderEventAny::CancelRejected(first) = first else {
        unreachable!()
    };

    let OrderEventAny::CancelRejected(second) = second else {
        unreachable!()
    };

    assert_eq!(first.causation_id, Some(first_id));
    assert_eq!(second.causation_id, Some(second_id));
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_cancel_order_uses_cache_index_fallback() {
    // Simulates the window where _post_signed_order completed (venue_order_id
    // cached in the index) but OrderAccepted has not yet been applied to the
    // order object. cancel_order should find the ID via the cache index and
    // proceed with the cancel directly, bypassing the deferred mechanism.
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");

    let mut order = make_limit_order(
        "O-CACHE-FALLBACK",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );

    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    // Transition to PENDING_CANCEL (no venue_order_id on the order object)
    submit_and_pending_cancel(&cache, &mut order);

    // Add venue_order_id to the cache INDEX only, simulating what
    // handle_order_response does via emit_order_accepted -> cache update.
    // The order object itself still has venue_order_id = None.
    let vid = VenueOrderId::from("0xvenue-cache-fallback");
    cache
        .borrow_mut()
        .add_venue_order_id(&ClientOrderId::from("O-CACHE-FALLBACK"), &vid, false)
        .unwrap();

    // cancel_order should find the venue_order_id in the cache index
    // and send the cancel HTTP request directly (no deferred mechanism)
    let cmd = make_cancel_cmd("O-CACHE-FALLBACK", instrument_id);
    client.cancel_order(cmd).unwrap();

    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.cancel_delete_count.lock().await == 1 }
        },
        Duration::from_secs(5),
    )
    .await;

    client.disconnect().await.unwrap();

    assert_eq!(*state.cancel_delete_count.lock().await, 1);
    assert_eq!(
        state.last_body.lock().await.clone(),
        Some(json!({"orderID": vid.as_str()})),
    );
    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_cancel_order_cache_fallback_with_rejection() {
    // Same cache index fallback path, but the venue returns an error so we
    // can verify a CancelRejected event is emitted.
    let state = TestServerState::default();
    *state.cancel_response.lock().await = Some(json!({
        "canceled": [],
        "not_canceled": {
            "0xvenue-cache-reject": "order not found"
        }
    }));
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");

    let mut order = make_limit_order(
        "O-CACHE-REJECT",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );

    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    submit_and_pending_cancel(&cache, &mut order);

    let vid = VenueOrderId::from("0xvenue-cache-reject");
    cache
        .borrow_mut()
        .add_venue_order_id(&ClientOrderId::from("O-CACHE-REJECT"), &vid, false)
        .unwrap();

    let cmd = make_cancel_cmd("O-CACHE-REJECT", instrument_id);
    client.cancel_order(cmd).unwrap();

    // The cancel hit the venue, received "order not found", emits CancelRejected
    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_order_event(event, "CancelRejected");
}

#[rstest]
#[tokio::test]
async fn test_query_order_does_not_block_within_runtime() {
    let state = TestServerState::default();
    let mut response = load_json("http_open_order.json");
    response["original_size"] = json!("10.0000");
    response["size_matched"] = json!("0.0000");
    *state.single_order_response.lock().await = Some(response);
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);
    let client_order_id = ClientOrderId::from("O-QUERY-001");
    let venue_order_id = "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12";
    let mut order = make_limit_order(
        client_order_id.as_str(),
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, venue_order_id);

    let cmd = QueryOrder::new(
        TraderId::from("TESTER-001"),
        Some(*POLYMARKET_CLIENT_ID),
        StrategyId::from("S-001"),
        instrument_id,
        client_order_id,
        Some(VenueOrderId::from(venue_order_id)),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    );

    // This must not panic with "Cannot start a runtime from within a runtime"
    client.query_order(cmd).unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_order_status_report(event, OrderStatus::Accepted);
}

#[rstest]
#[tokio::test]
async fn test_query_order_requires_cached_client_order_authority() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    client
        .query_order(QueryOrder::new(
            TraderId::from("TESTER-001"),
            Some(*POLYMARKET_CLIENT_ID),
            StrategyId::from("S-001"),
            instrument_id,
            ClientOrderId::from("O-QUERY-CACHELESS"),
            Some(VenueOrderId::from(
                "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12",
            )),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();

    assert_no_execution_event(&mut rx).await;
    assert_eq!(state.single_order_get_count.load(Ordering::Acquire), 0);
}

#[rstest]
#[tokio::test]
async fn test_query_order_rejects_mismatched_returned_venue_order_id() {
    let requested_venue_order_id =
        "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12";
    let state = TestServerState::default();
    let mut response = load_json("http_open_order.json");
    response["id"] = json!("0x2222222222222222222222222222222222222222222222222222222222222222");
    response["original_size"] = json!("10");
    *state.single_order_response.lock().await = Some(response);
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);
    let client_order_id = ClientOrderId::from("O-QUERY-WRONG-RESPONSE-ID");
    let mut order = make_limit_order(
        client_order_id.as_str(),
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, requested_venue_order_id);
    client.start().unwrap();

    client
        .query_order(QueryOrder::new(
            TraderId::from("TESTER-001"),
            Some(*POLYMARKET_CLIENT_ID),
            StrategyId::from("S-001"),
            instrument_id,
            client_order_id,
            Some(VenueOrderId::from(requested_venue_order_id)),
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
            async move { state.single_order_get_count.load(Ordering::Acquire) > 0 }
        },
        Duration::from_secs(5),
    )
    .await;

    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[tokio::test]
async fn test_query_order_rejects_mismatched_client_venue_pair_before_http() {
    let cached_venue_order_id =
        "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12";
    let requested_venue_order_id =
        "0x2222222222222222222222222222222222222222222222222222222222222222";
    let state = TestServerState::default();
    let mut response = load_json("http_open_order.json");
    response["id"] = json!(requested_venue_order_id);
    response["original_size"] = json!("10.0000");
    *state.single_order_response.lock().await = Some(response);
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);
    let client_order_id = ClientOrderId::from("O-QUERY-MISMATCHED-PAIR");
    let mut order = make_limit_order(
        client_order_id.as_str(),
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, cached_venue_order_id);
    client.start().unwrap();

    client
        .query_order(QueryOrder::new(
            TraderId::from("TESTER-001"),
            Some(*POLYMARKET_CLIENT_ID),
            StrategyId::from("S-001"),
            instrument_id,
            client_order_id,
            Some(VenueOrderId::from(requested_venue_order_id)),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();

    assert_no_execution_event(&mut rx).await;
    assert_eq!(state.single_order_get_count.load(Ordering::Acquire), 0);
}

#[rstest]
#[tokio::test]
async fn test_order_queries_use_registered_identity_after_delayed_submit() {
    let state = TestServerState::default();
    let delayed_response = load_json("http_order_response_ok.json");
    let venue_order_id = delayed_response
        .get("orderID")
        .and_then(Value::as_str)
        .expect("captured delayed response should include orderID")
        .to_string();
    *state.order_response.lock().await = Some(delayed_response);
    *state.single_order_response.lock().await = Some(json!({
        "associate_trades": [],
        "id": venue_order_id.clone(),
        "status": "LIVE",
        "market": TEST_CONDITION_ID,
        "original_size": "10.0000",
        "outcome": "Yes",
        "maker_address": "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266",
        "owner": "00000000-0000-0000-0000-000000000001",
        "price": "0.5000",
        "side": "BUY",
        "size_matched": "0.0000",
        "asset_id": "71321045679252212594626385532706912750332728571942532289631379312455583992563",
        "expiration": null,
        "order_type": "GTC",
        "created_at": 1_703_875_200_i64
    }));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache(&cache, instrument_id);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);
    let order = make_limit_order(
        "O-QUERY-DELAYED",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    client
        .submit_order(make_submit_cmd(&order, instrument_id))
        .unwrap();
    assert_order_event(recv_execution_event(&mut rx).await, "Submitted");
    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.order_post_count.lock().await == 1 }
        },
        Duration::from_secs(5),
    )
    .await;

    assert_no_execution_event(&mut rx).await;

    let query = QueryOrder::new(
        TraderId::from("TESTER-001"),
        Some(*POLYMARKET_CLIENT_ID),
        StrategyId::from("S-001"),
        instrument_id,
        order.client_order_id(),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    client.query_order(query).unwrap();

    match recv_execution_event(&mut rx).await {
        ExecutionEvent::Report(ExecutionReport::Order(report)) => {
            assert_eq!(report.client_order_id, Some(order.client_order_id()));
            assert_eq!(
                report.venue_order_id,
                VenueOrderId::from(venue_order_id.as_str())
            );
            assert_eq!(report.order_status, OrderStatus::Accepted);
        }
        other => panic!("Expected Order report, was {other:?}"),
    }

    assert_eq!(
        *state.last_path.lock().await,
        format!("/data/order/{venue_order_id}")
    );

    let report = client
        .generate_order_status_report(&GenerateOrderStatusReport {
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            instrument_id: Some(instrument_id),
            client_order_id: Some(order.client_order_id()),
            venue_order_id: None,
            params: None,
            correlation_id: None,
            causation_id: None,
        })
        .await
        .unwrap()
        .expect("registered venue order ID should resolve the report");

    assert_eq!(report.client_order_id, Some(order.client_order_id()));
    assert_eq!(
        report.venue_order_id,
        VenueOrderId::from(venue_order_id.as_str())
    );
    assert_eq!(report.order_status, OrderStatus::Accepted);
}

#[rstest]
#[tokio::test]
async fn test_query_order_excludes_unconfirmed_matched_quantity() {
    let state = TestServerState::default();
    *state.trades_response_override.lock().await = Some(json!({
        "data": [],
        "next_cursor": "LTE=",
    }));
    *state.single_order_response.lock().await = Some(json!({
        "associate_trades": ["pending-trade"],
        "id": "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12",
        "status": "MATCHED",
        "market": TEST_CONDITION_ID,
        "original_size": "10.0000",
        "outcome": "Yes",
        "maker_address": "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266",
        "owner": "00000000-0000-0000-0000-000000000001",
        "price": "0.5000",
        "side": "BUY",
        "size_matched": "10.0000",
        "asset_id": "71321045679252212594626385532706912750332728571942532289631379312455583992563",
        "expiration": null,
        "order_type": "GTC",
        "created_at": 1_703_875_200_i64
    }));
    let addr = start_mock_server(state).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);
    let client_order_id = ClientOrderId::from("O-QUERY-PENDING");
    let venue_order_id = "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12";
    let mut order = make_limit_order(
        client_order_id.as_str(),
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut order, venue_order_id);

    let cmd = QueryOrder::new(
        TraderId::from("TESTER-001"),
        Some(*POLYMARKET_CLIENT_ID),
        StrategyId::from("S-001"),
        instrument_id,
        client_order_id,
        Some(VenueOrderId::from(venue_order_id)),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    client.query_order(cmd).unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();

    match event {
        ExecutionEvent::Report(ExecutionReport::Order(report)) => {
            assert_eq!(report.order_status, OrderStatus::Filled);
            assert_eq!(report.filled_qty, Quantity::zero(4));
        }
        other => panic!("Expected Order report, was {other:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_query_order_scopes_confirmed_rest_fills_by_venue_order() {
    let venue_order_id_str = "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12";
    let state = TestServerState::default();
    let mut order = load_json("http_open_order.json");
    order["id"] = json!(venue_order_id_str);
    order["status"] = json!("MATCHED");
    order["original_size"] = json!("10.0000");
    order["size_matched"] = json!("10.0000");
    *state.single_order_response.lock().await = Some(order);
    *state.trades_response_override.lock().await =
        Some(recovery_trades_response_with_unrelated_contradiction(
            venue_order_id_str,
            "10.0000",
            "0.5000",
        ));
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);
    let client_order_id = ClientOrderId::from("O-QUERY-SCOPED");
    let mut cached_order = make_limit_order(
        client_order_id.as_str(),
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(cached_order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut cached_order, venue_order_id_str);
    client.start().unwrap();

    client
        .query_order(QueryOrder::new(
            TraderId::from("TESTER-001"),
            Some(*POLYMARKET_CLIENT_ID),
            StrategyId::from("S-001"),
            instrument_id,
            client_order_id,
            Some(VenueOrderId::from(venue_order_id_str)),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();

    match event {
        ExecutionEvent::Report(ExecutionReport::Order(report)) => {
            assert_eq!(report.order_status, OrderStatus::Filled);
            assert_eq!(report.filled_qty, Quantity::from("10.0000"));
        }
        other => panic!("Expected Order report, was {other:?}"),
    }

    assert_market_trades_query(&state).await;
}

#[rstest]
#[case::binding(false)]
#[case::known_side(true)]
#[tokio::test]
async fn test_query_order_does_not_emit_report_for_target_fill_contradiction(
    #[case] wrong_side: bool,
) {
    let venue_order_id_str = "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef12";
    let state = TestServerState::default();
    let mut order = load_json("http_open_order.json");
    order["id"] = json!(venue_order_id_str);
    order["status"] = json!("MATCHED");
    order["original_size"] = json!("10.0000");
    order["size_matched"] = json!("10.0000");
    *state.single_order_response.lock().await = Some(order);

    let mut trades = if wrong_side {
        recovery_trades_response(venue_order_id_str, "10.0000", "0.5000")
    } else {
        recovery_trades_response_with_target_contradiction(venue_order_id_str, "10.0000", "0.5000")
    };

    if wrong_side {
        trades["data"][0]["side"] = json!("SELL");
    }

    *state.trades_response_override.lock().await = Some(trades);
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);

    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 4);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument);
    let client_order_id = ClientOrderId::from("O-QUERY-CONTRADICTORY");
    let mut cached_order = make_limit_order(
        client_order_id.as_str(),
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Gtc,
    );
    cache
        .borrow_mut()
        .add_order(cached_order.clone(), None, None, false)
        .unwrap();
    submit_and_accept_order(&cache, &mut cached_order, venue_order_id_str);
    client.start().unwrap();

    client
        .query_order(QueryOrder::new(
            TraderId::from("TESTER-001"),
            Some(*POLYMARKET_CLIENT_ID),
            StrategyId::from("S-001"),
            instrument_id,
            client_order_id,
            Some(VenueOrderId::from(venue_order_id_str)),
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
            async move { state.last_path.lock().await.as_str() == "/data/trades" }
        },
        Duration::from_secs(5),
    )
    .await;

    assert_no_execution_event(&mut rx).await;
}

#[rstest]
#[case::single(false)]
#[case::batch(true)]
#[tokio::test]
async fn test_auto_redeem_refreshes_account_balance(#[case] batch: bool) {
    let state = TestServerState::default();
    state.balance_response.lock().await["balance"] = Value::String("100000000".into());
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    let account_id = AccountId::from("POLYMARKET-001");
    add_test_account_to_cache(&cache, account_id);
    client.start().unwrap();
    client.connect().await.unwrap();
    let initial = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();

    let ExecutionEvent::Account(initial) = initial else {
        panic!("Expected initial account state");
    };

    assert_eq!(
        initial.balances,
        vec![AccountBalance::new(
            Money::from("100 pUSD"),
            Money::from("0 pUSD"),
            Money::from("100 pUSD"),
        )],
    );

    state.balance_response.lock().await["balance"] = Value::String("107250000".into());
    let redemption = load_json("ws_user_auto_redeem.json");

    let message = if batch {
        Value::Array(vec![redemption])
    } else {
        redemption
    };

    state.send_user(message).await;
    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("Auto-redeem should refresh the account without another trade or query")
        .unwrap();

    let ExecutionEvent::Account(event) = event else {
        panic!("Expected account state after auto-redeem");
    };

    assert_eq!(event.account_id, account_id);
    assert_eq!(
        event.balances,
        vec![AccountBalance::new(
            Money::from("107.25 pUSD"),
            Money::from("0 pUSD"),
            Money::from("107.25 pUSD"),
        )],
    );
    assert!(event.margins.is_empty());
    assert!(event.is_reported);
    assert_eq!(
        state.startup_request_paths.lock().await.as_slice(),
        [
            "/version",
            "/ws",
            "/balance-allowance",
            "/balance-allowance"
        ],
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::cancel(false)]
#[case::fill(true)]
#[tokio::test]
async fn test_account_refresh_uses_own_order_reservations(#[case] fill_remaining: bool) {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();
    let state = TestServerState::default();
    state.balance_response.lock().await["balance"] = Value::String("100000000".into());
    let addr = start_mock_server(state.clone()).await;
    let registry = SocketReconnectRegistry::default();
    let (mut client, mut rx, cache) = registry.scope(|| create_test_execution_client(addr));
    let account_id = AccountId::from("POLYMARKET-001");
    let instrument_id = InstrumentId::from("RESERVATIONS.POLYMARKET");
    add_test_account_to_cache(&cache, account_id);
    add_instrument_to_cache(&cache, instrument_id);
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    let mut buy = None;

    for (id, side, owner) in [
        ("BUY-1", OrderSide::Buy, account_id),
        ("SELL-1", OrderSide::Sell, account_id),
        (
            "FOREIGN-1",
            OrderSide::Buy,
            AccountId::from("POLYMARKET-OTHER"),
        ),
    ] {
        let order = make_limit_order_at_price_and_quantity(
            id,
            instrument_id,
            side,
            false,
            false,
            false,
            TimeInForce::Gtc,
            Price::from("0.4000"),
            Quantity::from("10.00"),
        );
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        cache
            .borrow_mut()
            .update_order(&TestOrderEventStubs::submitted(&order, owner))
            .unwrap();

        if id == "FOREIGN-1" {
            continue;
        }

        let accepted = TestOrderEventStubs::accepted(&order, owner, VenueOrderId::from(id));
        let order = cache.borrow_mut().update_order(&accepted).unwrap();
        if id == "BUY-1" {
            buy = Some(order);
        }
    }

    client.start().unwrap();
    client.connect().await.unwrap();
    // Connect reads open orders to load wallet instruments
    state.orders_get_count.store(0, Ordering::Release);

    let mut engine = ExecutionEngine::new(
        Rc::new(RefCell::new(VirtualClock::new())),
        Rc::clone(&cache),
        None,
    );

    let mut order = buy.unwrap();
    let initial = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();

    let ExecutionEvent::Account(initial) = initial else {
        panic!("Expected account state");
    };

    assert_eq!(
        initial.balances,
        vec![AccountBalance::new(
            Money::from("100 pUSD"),
            Money::from("4 pUSD"),
            Money::from("96 pUSD"),
        )]
    );
    assert!(initial.is_reported);
    assert_eq!(initial.account_id, account_id);
    assert_eq!(initial.account_type, AccountType::Cash);
    assert_eq!(initial.base_currency, Some(Currency::pUSD()));

    let foreign = cache
        .borrow()
        .order_owned(&ClientOrderId::from("FOREIGN-1"))
        .unwrap();
    engine.process(&TestOrderEventStubs::accepted(
        &foreign,
        AccountId::from("POLYMARKET-OTHER"),
        VenueOrderId::from("FOREIGN-1"),
    ));

    let partial = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::from("PARTIAL")),
        None,
        Some(Price::from("0.4000")),
        Some(Quantity::from("4.00")),
        None,
        Some(Money::from("0 pUSD")),
        None,
        Some(account_id),
    );
    engine.process(&partial);
    order = cache
        .borrow()
        .order_owned(&order.client_order_id())
        .unwrap();
    assert!(matches!(
        rx.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));

    for (total, expected_locked) in [("1000000", "1 pUSD"), ("98400000", "2.4 pUSD")] {
        state.balance_response.lock().await["balance"] = Value::String(total.into());
        client
            .query_account(QueryAccount::new(
                order.trader_id(),
                Some(*POLYMARKET_CLIENT_ID),
                account_id,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap();
        let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();

        let ExecutionEvent::Account(event) = event else {
            panic!("Expected account state");
        };

        let total = Money::from_decimal(
            total.parse::<Decimal>().unwrap() / dec!(1000000),
            Currency::pUSD(),
        )
        .unwrap();
        let locked = Money::from(expected_locked);
        assert_eq!(
            event.balances,
            vec![AccountBalance::new(total, locked, total - locked)]
        );
        assert!(event.is_reported);
    }

    let terminal = if fill_remaining {
        TestOrderEventStubs::filled(
            &order,
            &instrument,
            Some(TradeId::from("FINAL")),
            None,
            Some(Price::from("0.4000")),
            Some(Quantity::from("6.00")),
            None,
            Some(Money::from("0 pUSD")),
            None,
            Some(account_id),
        )
    } else {
        TestOrderEventStubs::canceled(&order, account_id, order.venue_order_id())
    };

    let balance_guard = state.balance_response.lock().await;
    let requests_before = state.startup_request_paths.lock().await.len();
    client
        .query_account(QueryAccount::new(
            order.trader_id(),
            Some(*POLYMARKET_CLIENT_ID),
            account_id,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();
    wait_until_async(
        || async { state.startup_request_paths.lock().await.len() == requests_before + 1 },
        Duration::from_secs(5),
    )
    .await;
    engine.process(&terminal);
    assert!(matches!(
        rx.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
    drop(balance_guard);
    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();

    let ExecutionEvent::Account(event) = event else {
        panic!("Expected account state");
    };

    let expected_locked = if fill_remaining {
        Money::from("2.4 pUSD")
    } else {
        Money::from("0 pUSD")
    };

    let expected_balance = AccountBalance::new(
        Money::from("98.4 pUSD"),
        expected_locked,
        Money::from("98.4 pUSD") - expected_locked,
    );

    assert_eq!(event.balances, vec![expected_balance]);
    let handle = registry
        .handle(*POLYMARKET_CLIENT_ID, Ustr::from("polymarket-user-streams"))
        .unwrap();
    assert_eq!(
        handle.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted
    );
    let event = tokio::time::timeout(Duration::from_secs(10), rx.recv())
        .await
        .unwrap()
        .unwrap();

    let ExecutionEvent::Account(event) = event else {
        panic!("Expected reconnect account state");
    };

    assert_eq!(event.balances, vec![expected_balance]);
    assert_eq!(state.orders_get_count.load(Ordering::Acquire), 0);
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_query_account_does_not_block_within_runtime() {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let (mut client, mut rx, _cache) = create_test_execution_client(addr);
    client.start().unwrap();

    let cmd = QueryAccount::new(
        TraderId::from("TESTER-001"),
        Some(*POLYMARKET_CLIENT_ID),
        AccountId::from("POLYMARKET-001"),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    );

    // This must not panic with "Cannot start a runtime from within a runtime"
    client.query_account(cmd).unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(event, ExecutionEvent::Account(_)),
        "Expected Account event, was {event:?}"
    );
    assert_eq!(state.orders_get_count.load(Ordering::Acquire), 0);
}

#[expect(clippy::too_many_arguments)]
fn recovered_fill_report(
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
    venue_order_id: VenueOrderId,
    trade_id: &str,
    side: OrderSide,
    qty: &str,
    px: &str,
    commission: &str,
) -> FillReport {
    FillReport::new(
        AccountId::from("POLYMARKET-001"),
        instrument_id,
        venue_order_id,
        TradeId::from(trade_id),
        side,
        Quantity::from(qty),
        Price::from(px),
        Money::from(commission),
        LiquiditySide::Taker,
        Some(client_order_id),
        None,
        UnixNanos::from(1_000_000_000),
        UnixNanos::from(1_000_000_000),
        None,
    )
}

fn recovered_filled_report(
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
    venue_order_id: VenueOrderId,
    qty: &str,
    filled: &str,
) -> OrderStatusReport {
    let mut report = OrderStatusReport::new(
        AccountId::from("POLYMARKET-001"),
        instrument_id,
        Some(client_order_id),
        venue_order_id,
        OrderSide::Buy.into(),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Filled,
        Quantity::from(qty),
        Quantity::from(filled),
        UnixNanos::from(1_000_000_000),
        UnixNanos::from(1_000_000_000),
        UnixNanos::from(1_000_000_000),
        None,
    );

    report.price = Some(Price::from("0.5800"));
    report.avg_px = Some(dec!(0.56));
    report
}

fn seed_polymarket_order(
    cache: &Rc<RefCell<Cache>>,
    client_order_id: &str,
    venue_order_id: &str,
    side: OrderSide,
    quote_quantity: bool,
    quantity: &str,
) -> OrderAny {
    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    let mut order = make_limit_order_at_price_and_quantity(
        client_order_id,
        instrument_id,
        side,
        false,
        quote_quantity,
        false,
        TimeInForce::Gtc,
        Price::from("0.5800"),
        Quantity::from(quantity),
    );
    cache
        .borrow_mut()
        .add_order(order.clone(), None, Some(*POLYMARKET_CLIENT_ID), false)
        .unwrap();
    submit_and_accept_order(cache, &mut order, venue_order_id);
    cache
        .borrow()
        .order(&order.client_order_id())
        .unwrap()
        .clone()
}

fn mark_pending(cache: &Rc<RefCell<Cache>>, order: &mut OrderAny, pending: OrderStatus) {
    let event = match pending {
        OrderStatus::PendingCancel => OrderEventAny::PendingCancel(OrderPendingCancel::new(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            order.account_id(),
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
            false,
            order.venue_order_id(),
            None,
        )),
        OrderStatus::PendingUpdate => OrderEventAny::PendingUpdate(OrderPendingUpdate::new(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            order.account_id(),
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
            false,
            order.venue_order_id(),
            None,
            None,
        )),
        _ => panic!("pending status required, was {pending:?}"),
    };

    *order = cache.borrow_mut().update_order(&event).unwrap();
}

#[rstest]
#[case::targeted(false, false, None)]
#[case::startup(true, false, None)]
#[case::startup_retained(true, true, None)]
#[case::startup_bounded(true, false, Some(60))]
#[tokio::test]
async fn test_recovery_raises_signed_buy_before_confirmed_fill(
    #[case] startup: bool,
    #[case] retained: bool,
    #[case] lookback: Option<u64>,
) {
    let state = TestServerState::default();
    *state.orders_response_override.lock().await = Some(load_json("http_empty_page.json"));
    *state.single_order_response.lock().await = Some(Value::Null);
    *state.positions_response_override.lock().await = Some(json!([{
        "token_id": TEST_TOKEN_ID,
        "condition_id": TEST_CONDITION_ID,
        "current_size": "5.4254",
        "avg_price": "0.9989",
    }]));
    let mut trades = recovery_trades_response(DEFAULT_ACCEPTED_ORDER_ID, "5.425426", "0.999");
    let match_secs = get_atomic_clock_realtime().get_time_ns().as_u64() / 1_000_000_000 - 60;
    trades["data"][0]["match_time"] = json!(match_secs.to_string());
    trades["data"][0]["last_update"] = json!((match_secs + 10).to_string());
    let mut maker = load_json("http_trade_report.json")["maker_orders"][0].clone();
    maker["matched_amount"] = json!("5.425426");
    maker["price"] = json!("0.9989998942018562");
    trades["data"][0]["maker_orders"] = json!([maker]);
    *state.trades_response_override.lock().await = Some(trades);
    let addr = start_mock_server(state.clone()).await;
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    let account_id = AccountId::from("POLYMARKET-001");
    let instrument_id =
        InstrumentId::from(format!("{TEST_CONDITION_ID}-{TEST_TOKEN_ID}.POLYMARKET").as_str());
    add_test_account_to_cache(&cache, account_id);
    add_instrument_to_cache_with_tick_and_taker_fee(&cache, instrument_id, "0.001", 6, dec!(0.05));
    let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
    client.on_instrument(instrument.clone());

    let mut order = make_limit_order_at_price_and_quantity(
        "O-RECOVERY-RAISE",
        instrument_id,
        OrderSide::Buy,
        false,
        false,
        false,
        TimeInForce::Ioc,
        Price::from("0.999"),
        Quantity::from("5.430000"),
    );
    let client_order_id = order.client_order_id();
    let venue_order_id = VenueOrderId::from(DEFAULT_ACCEPTED_ORDER_ID);
    order
        .apply(TestOrderEventStubs::submitted(&order, account_id))
        .unwrap();

    // The venue match predates the local signing update by one second
    let signed_at = UnixNanos::from((match_secs + 1) * 1_000_000_000);
    let signed = OrderUpdatedSpec::builder()
        .trader_id(order.trader_id())
        .strategy_id(order.strategy_id())
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .account_id(account_id)
        .quantity(Quantity::from("5.425420"))
        .maybe_price(order.price())
        .ts_event(signed_at)
        .ts_init(signed_at)
        .build();
    order.apply(OrderEventAny::Updated(signed)).unwrap();
    order
        .apply(TestOrderEventStubs::accepted(
            &order,
            account_id,
            venue_order_id,
        ))
        .unwrap();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, Some(*POLYMARKET_CLIENT_ID), false)
        .unwrap();

    assert_eq!(order.status(), OrderStatus::Accepted);
    assert_eq!(order.quantity(), Quantity::from("5.425420"));

    let trade_id = TradeId::from("trade-recovery");
    let matched_at = UnixNanos::from(match_secs * 1_000_000_000);
    let commission = Money::from("0.000270 pUSD");

    if retained {
        let prior = OrderFilledTestBuilder::new(&order, &instrument)
            .trade_id(trade_id)
            .position_id(PositionId::from("P-RETAINED"))
            .last_qty(Quantity::from("5.425426"))
            .last_px(Price::from("0.999"))
            .commission(commission)
            .liquidity_side(LiquiditySide::Taker)
            .ts_event(matched_at)
            .build();
        let position = Position::new(&instrument, prior.into());
        cache
            .borrow_mut()
            .add_position(&position, OmsType::Netting)
            .unwrap();
    }

    let clock = Rc::new(RefCell::new(VirtualClock::new()));

    let mut manager = ExecutionManager::new(
        clock.clone(),
        cache.clone(),
        ExecutionManagerConfig {
            open_check_missing_retries: 1,
            ..Default::default()
        },
    )
    .unwrap();

    let config = ExecutionEngineConfig {
        allow_overfills: false,
        ..Default::default()
    };
    let mut engine = ExecutionEngine::new(clock, cache.clone(), Some(config));

    let (mass, events) = if startup {
        let mass = client
            .generate_mass_status(lookback)
            .await
            .unwrap()
            .unwrap();
        let reports = mass.order_reports();
        assert_eq!(reports.len(), 1);
        assert_eq!(
            reports[&venue_order_id].client_order_id,
            Some(client_order_id)
        );
        assert_eq!(mass.fill_reports()[&venue_order_id].len(), 1);
        (Some(mass), Vec::new())
    } else {
        let events = manager.check_open_orders(&[&client]).await;
        assert_eq!(state.single_order_get_count.load(Ordering::Acquire), 1);
        (None, events)
    };

    engine.register_client(Box::new(client)).unwrap();
    let engine = RefCell::new(engine);

    if let Some(mass) = &mass {
        manager
            .try_reconcile_execution_mass_status(mass, &engine)
            .unwrap();
    } else {
        for event in &events {
            assert!(manager.process_order_event(event, &engine), "{event:?}");
        }
    }

    let recovered = cache.borrow().order_owned(&client_order_id).unwrap();
    let history = recovered.events();
    let [
        OrderEventAny::Updated(raise),
        OrderEventAny::Filled(execution),
    ] = &history[order.events().len()..]
    else {
        panic!(
            "expected quantity raise before fill, was {:?}",
            &history[order.events().len()..]
        );
    };
    assert_eq!(raise.quantity, Quantity::from("5.425426"));
    assert_eq!(execution.last_qty, raise.quantity);
    assert_eq!(execution.trade_id, trade_id);
    assert_eq!(execution.ts_event, matched_at);
    assert!(execution.ts_event < signed_at);
    assert_eq!(execution.liquidity_side, LiquiditySide::Taker);
    assert_eq!(execution.commission, Some(commission));
    assert_eq!(recovered.status(), OrderStatus::Filled);
    assert_eq!(recovered.quantity(), raise.quantity);
    assert_eq!(recovered.filled_qty(), raise.quantity);

    let before = reconciliation_events(&cache.borrow());

    if let Some(mass) = &mass {
        manager
            .try_reconcile_execution_mass_status(mass, &engine)
            .unwrap();
    }

    let mut engine = engine.into_inner();
    let replay = engine
        .get_client(&POLYMARKET_CLIENT_ID)
        .unwrap()
        .generate_fill_reports(
            GenerateFillReportsBuilder::default()
                .ts_init(UnixNanos::default())
                .instrument_id(Some(instrument_id))
                .venue_order_id(Some(venue_order_id))
                .build()
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(replay.len(), 1);
    assert_eq!(replay[0].trade_id, execution.trade_id);
    engine.reconcile_fill_report(&replay[0]);
    let cache = cache.borrow();
    assert_eq!(reconciliation_events(&cache), before);
    let positions = cache.positions_open(None, Some(&instrument_id), None, Some(&account_id), None);
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].quantity, raise.quantity);
    assert_eq!(positions[0].commissions(), vec![commission]);
    assert_eq!(positions[0].events.len(), 1);
}

#[rstest]
#[tokio::test]
async fn test_recovered_buy_overfill_applies_exact_fill_through_engine() {
    let addr = start_mock_server(TestServerState::default()).await;
    let (client, _rx, cache) = create_test_execution_client(addr);
    let account_id = AccountId::from("POLYMARKET-001");
    add_test_account_to_cache(&cache, account_id);
    let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
    add_instrument_to_cache_with_size_precision(&cache, instrument_id, 6);

    let dust = seed_polymarket_order(
        &cache,
        "O-DUST",
        "0xdust",
        OrderSide::Buy,
        false,
        "100.000000",
    );
    let dust_fill = recovered_fill_report(
        instrument_id,
        dust.client_order_id(),
        dust.venue_order_id().unwrap(),
        "trade-dust",
        OrderSide::Buy,
        "100.004000",
        "0.5600",
        "0.110000 pUSD",
    );
    assert!(client.allows_reconciliation_overfill(&dust, &dust_fill));

    let sell = seed_polymarket_order(
        &cache,
        "O-SELL",
        "0xsell",
        OrderSide::Sell,
        false,
        "10.000000",
    );
    let sell_fill = recovered_fill_report(
        instrument_id,
        sell.client_order_id(),
        sell.venue_order_id().unwrap(),
        "trade-sell",
        OrderSide::Sell,
        "10.004000",
        "0.5600",
        "0.110000 pUSD",
    );
    assert!(!client.allows_reconciliation_overfill(&sell, &sell_fill));

    let quote = seed_polymarket_order(
        &cache,
        "O-QUOTE",
        "0xquote",
        OrderSide::Buy,
        true,
        "5.000000",
    );
    let quote_fill = recovered_fill_report(
        instrument_id,
        quote.client_order_id(),
        quote.venue_order_id().unwrap(),
        "trade-quote",
        OrderSide::Buy,
        "5.004000",
        "0.5600",
        "0.050000 pUSD",
    );
    assert!(!client.allows_reconciliation_overfill(&quote, &quote_fill));

    let open_buy = seed_polymarket_order(
        &cache,
        "O-OPEN",
        "0xopen",
        OrderSide::Buy,
        false,
        "100.000000",
    );
    let wrong_venue = recovered_fill_report(
        instrument_id,
        open_buy.client_order_id(),
        VenueOrderId::from("0xother"),
        "trade-other",
        OrderSide::Buy,
        "100.004000",
        "0.5600",
        "0.110000 pUSD",
    );
    assert!(!client.allows_reconciliation_overfill(&open_buy, &wrong_venue));

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let mut engine = ExecutionEngine::new(clock, cache.clone(), None);
    engine.register_client(Box::new(client)).unwrap();

    engine.reconcile_fill_report(&dust_fill);
    engine.reconcile_fill_report(&dust_fill);

    {
        let order = cache
            .borrow()
            .order(&dust.client_order_id())
            .unwrap()
            .clone();
        let dust_trade = TradeId::from("trade-dust");
        assert_eq!(order.quantity(), Quantity::from("100.004000"));
        assert_eq!(order.filled_qty(), Quantity::from("100.004000"));
        assert_eq!(order.status(), OrderStatus::Filled);
        assert_eq!(order.trade_ids(), vec![&dust_trade]);
        assert_eq!(
            order.commissions().values().copied().collect::<Vec<_>>(),
            vec![Money::from("0.110000 pUSD")]
        );
        let updated_before_fill = order
            .events()
            .iter()
            .position(|event| matches!(event, OrderEventAny::Updated(_)))
            .expect("quantity update");
        let filled_at = order
            .events()
            .iter()
            .position(
                |event| matches!(event, OrderEventAny::Filled(fill) if fill.trade_id == dust_trade),
            )
            .expect("fill");
        assert!(updated_before_fill < filled_at);
    }

    let improved = seed_polymarket_order(
        &cache,
        "O-IMPROVED",
        "0ximproved",
        OrderSide::Buy,
        false,
        "9.000000",
    );
    let improved_fill = recovered_fill_report(
        instrument_id,
        improved.client_order_id(),
        improved.venue_order_id().unwrap(),
        "trade-improved",
        OrderSide::Buy,
        "9.321429",
        "0.5600",
        "0.261000 pUSD",
    );
    engine.reconcile_fill_report(&improved_fill);

    {
        let order = cache
            .borrow()
            .order(&improved.client_order_id())
            .unwrap()
            .clone();
        assert_eq!(order.quantity(), Quantity::from("9.321429"));
        assert_eq!(order.filled_qty(), Quantity::from("9.321429"));
        assert_eq!(
            order.commissions().values().copied().collect::<Vec<_>>(),
            vec![Money::from("0.261000 pUSD")]
        );
    }

    engine.reconcile_fill_report(&sell_fill);
    engine.reconcile_fill_report(&quote_fill);
    engine.reconcile_fill_report(&wrong_venue);

    {
        let cache = cache.borrow();
        assert_eq!(
            cache.order(&sell.client_order_id()).unwrap().quantity(),
            Quantity::from("10.000000")
        );
        assert_eq!(
            cache.order(&quote.client_order_id()).unwrap().quantity(),
            Quantity::from("5.000000")
        );
        assert!(
            cache
                .order(&dust.client_order_id())
                .unwrap()
                .trade_ids()
                .len()
                == 1
        );
        let open = cache.order(&open_buy.client_order_id()).unwrap();
        assert_eq!(open.quantity(), Quantity::from("100.000000"));
        assert_eq!(open.status(), OrderStatus::Accepted);
        assert!(open.trade_ids().is_empty());
    }

    let fitting = seed_polymarket_order(
        &cache,
        "O-FITTING",
        "0xfitting",
        OrderSide::Buy,
        false,
        "8.000000",
    );
    let fitting_fill = recovered_fill_report(
        instrument_id,
        fitting.client_order_id(),
        fitting.venue_order_id().unwrap(),
        "trade-fitting",
        OrderSide::Buy,
        "3.000000",
        "0.5800",
        "0.030000 pUSD",
    );
    engine.reconcile_fill_report(&fitting_fill);

    {
        let order = cache
            .borrow()
            .order(&fitting.client_order_id())
            .unwrap()
            .clone();
        assert_eq!(order.quantity(), Quantity::from("8.000000"));
        assert_eq!(order.filled_qty(), Quantity::from("3.000000"));
        assert_eq!(order.status(), OrderStatus::PartiallyFilled);
    }

    for (pending, client_order_id, venue_order_id, signed, filled, trade_id, commission) in [
        (
            OrderStatus::PendingCancel,
            "O-CANCEL-DUST",
            "0xcancel-dust",
            "100.000000",
            "100.004000",
            "trade-cancel-dust",
            "0.110000 pUSD",
        ),
        (
            OrderStatus::PendingUpdate,
            "O-UPDATE-DUST",
            "0xupdate-dust",
            "100.000000",
            "100.004000",
            "trade-update-dust",
            "0.110000 pUSD",
        ),
        (
            OrderStatus::PendingCancel,
            "O-CANCEL-IMPROVED",
            "0xcancel-improved",
            "9.000000",
            "9.321429",
            "trade-cancel-improved",
            "0.261000 pUSD",
        ),
        (
            OrderStatus::PendingUpdate,
            "O-UPDATE-IMPROVED",
            "0xupdate-improved",
            "9.000000",
            "9.321429",
            "trade-update-improved",
            "0.261000 pUSD",
        ),
    ] {
        let mut order = seed_polymarket_order(
            &cache,
            client_order_id,
            venue_order_id,
            OrderSide::Buy,
            false,
            signed,
        );
        mark_pending(&cache, &mut order, pending);
        let fill = recovered_fill_report(
            instrument_id,
            order.client_order_id(),
            order.venue_order_id().unwrap(),
            trade_id,
            OrderSide::Buy,
            filled,
            "0.5600",
            commission,
        );
        let report = recovered_filled_report(
            instrument_id,
            order.client_order_id(),
            order.venue_order_id().unwrap(),
            filled,
            filled,
        );
        engine.reconcile_order_with_fills(&report, std::slice::from_ref(&fill));
        engine.reconcile_order_with_fills(&report, std::slice::from_ref(&fill));
        let applied = cache
            .borrow()
            .order(&order.client_order_id())
            .unwrap()
            .clone();
        assert_eq!(
            applied.quantity(),
            Quantity::from(filled),
            "{client_order_id}"
        );
        assert_eq!(
            applied.filled_qty(),
            Quantity::from(filled),
            "{client_order_id}"
        );
        let trade = TradeId::from(trade_id);
        assert_eq!(applied.status(), OrderStatus::Filled, "{client_order_id}");
        assert_eq!(applied.trade_ids(), vec![&trade], "{client_order_id}");
        assert_eq!(
            applied.commissions().values().copied().collect::<Vec<_>>(),
            vec![Money::from(commission)],
            "{client_order_id}"
        );
        let events = applied.events();
        let updated_at = events
            .iter()
            .position(|event| matches!(event, OrderEventAny::Updated(_)))
            .unwrap();
        let filled_at = events
            .iter()
            .position(|event| matches!(event, OrderEventAny::Filled(_)))
            .unwrap();
        assert!(updated_at < filled_at, "{client_order_id}");
        let cache_ref = cache.borrow();
        let position =
            cache_ref.positions_open(None, Some(&instrument_id), None, Some(&account_id), None);
        assert!(
            position
                .iter()
                .any(|position| position.trade_ids.contains(&trade)),
            "{client_order_id}"
        );
    }

    let mut within = seed_polymarket_order(
        &cache,
        "O-WITHIN",
        "0xwithin",
        OrderSide::Buy,
        false,
        "10.000000",
    );
    mark_pending(&cache, &mut within, OrderStatus::PendingCancel);
    let within_fill = recovered_fill_report(
        instrument_id,
        within.client_order_id(),
        within.venue_order_id().unwrap(),
        "trade-within",
        OrderSide::Buy,
        "4.000000",
        "0.5800",
        "0.040000 pUSD",
    );
    let within_report = recovered_filled_report(
        instrument_id,
        within.client_order_id(),
        within.venue_order_id().unwrap(),
        "10.000000",
        "4.000000",
    );
    engine.reconcile_order_with_fills(&within_report, &[within_fill]);

    {
        let order = cache
            .borrow()
            .order(&within.client_order_id())
            .unwrap()
            .clone();
        assert_eq!(order.quantity(), Quantity::from("10.000000"));
        assert_eq!(order.filled_qty(), Quantity::from("4.000000"));
        assert!(
            order
                .events()
                .iter()
                .all(|event| !matches!(event, OrderEventAny::Updated(_)))
        );
    }
}

async fn configure_market_protocol(
    client: &mut PolymarketExecutionClient,
    cache: &Rc<RefCell<Cache>>,
    state: &TestServerState,
    instrument_id: InstrumentId,
    version: &str,
) {
    let InstrumentAny::BinaryOption(mut binary) =
        cache.borrow().instrument(&instrument_id).unwrap().clone()
    else {
        unreachable!()
    };

    let mut info = IndexMap::clone(binary.info.as_ref().unwrap());
    info.insert("market_version".into(), json!(version));
    binary.info = Some(Params::new(info));
    let instrument = InstrumentAny::BinaryOption(binary);
    cache
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();
    state
        .order_market_versions
        .lock()
        .await
        .insert(instrument.raw_symbol().to_string(), version.to_string());
    client.on_instrument(instrument);
}

#[rstest]
#[case("v1", "CONDITIONAL")]
#[case("v2", "CONDITIONAL-V2")]
#[tokio::test]
async fn test_position_balance_allowance_routes_validated_protocol_and_wallet(
    #[case] version: &str,
    #[case] asset_type: &str,
) {
    let state = TestServerState::default();
    let addr = start_mock_server(state.clone()).await;
    let credential = Credential::new(
        "test_api_key".into(),
        "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".into(),
        "test_passphrase".into(),
    )
    .unwrap();
    let client = PolymarketClobHttpClient::new(
        credential,
        TEST_SIGNER_ADDRESS.to_string(),
        Some(format!("http://{addr}")),
        5,
    )
    .unwrap();
    let context = OrderSigningContext::new(Some(version), true).unwrap();

    let params = GetBalanceAllowanceParams {
        asset_type: Some(context.position_asset_type()),
        token_id: Some("123456789".to_string()),
        signature_type: Some(PolymarketSignatureType::Poly1271),
    };

    client
        .update_balance_allowance(params.clone())
        .await
        .unwrap();
    client.get_balance_allowance(params).await.unwrap();
    let expected = std::collections::HashMap::from([
        ("asset_type".to_string(), asset_type.to_string()),
        ("token_id".to_string(), "123456789".to_string()),
        ("signature_type".to_string(), "3".to_string()),
    ]);
    assert_eq!(
        *state.balance_queries.lock().await,
        vec![expected.clone(), expected]
    );
    assert_eq!(
        state
            .last_headers
            .lock()
            .await
            .get("poly_address")
            .map(String::as_str),
        Some(TEST_SIGNER_ADDRESS)
    );
}
