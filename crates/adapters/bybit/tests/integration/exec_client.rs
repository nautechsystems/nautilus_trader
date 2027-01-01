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

//! Integration tests for `BybitExecutionClient`.
//!
//! These tests verify execution client operations including connection,
//! order submission, cancellation, and event handling.

use std::{
    cell::RefCell,
    collections::{BTreeMap, VecDeque},
    net::SocketAddr,
    rc::Rc,
    sync::{Arc, LazyLock, atomic::Ordering},
    time::Duration,
};

use axum::{
    Json, Router,
    extract::Query,
    http::{HeaderMap, StatusCode},
    routing::get,
};
use nautilus_common::{
    cache::Cache,
    clients::ExecutionClient,
    live::runner::{replace_system_event_sender, set_exec_event_sender},
    messages::{
        ExecutionEvent, SystemEvent,
        execution::{
            BatchCancelOrders, BatchModifyOrders, CancelAllOrders, CancelOrder, ExecutionReport,
            GenerateFillReports, GenerateOrderStatusReports, GeneratePositionStatusReports,
            ModifyOrder, QueryAccount, SubmitOrder, SubmitOrderList,
        },
        system::SocketState,
    },
    testing::wait_until_async,
};
use nautilus_core::{UUID4, UnixNanos, params::Params, time::AtomicTime};
use nautilus_live::{ExecutionClientCore, SocketReconnectRegistry, SocketReconnectRequestOutcome};
use nautilus_model::{
    accounts::{AccountAny, MarginAccount},
    data::CustomData,
    enums::{
        AccountType, LiquiditySide, OmsType, OrderSide, OrderStatus, OrderType, PositionSide,
        TimeInForce, TrailingOffsetType, TriggerType,
    },
    events::{
        AccountState, OrderCanceled, OrderDenied, OrderEventAny,
        order::spec::OrderPendingCancelSpec,
    },
    identifiers::{
        AccountId, ClientOrderId, InstrumentId, OrderListId, StrategyId, Symbol, TradeId, TraderId,
        VenueOrderId,
    },
    instruments::{Instrument, stubs::crypto_perpetual_ethusdt},
    orders::{
        LimitIfTouchedOrder, MarketIfTouchedOrder, MarketOrder, Order, OrderAny, OrderList,
        StopLimitOrder, StopMarketOrder, TrailingStopMarketOrder, builder::OrderTestBuilder,
        stubs::TestOrderEventStubs,
    },
    reports::{FillReport, PositionStatusReport},
    types::{AccountBalance, Currency, Money, Price, Quantity, fixed::FIXED_PRECISION},
};
use nautilus_network::{http::HttpClient, websocket::TransportBackend};
use rstest::rstest;
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use ustr::Ustr;

use crate::{
    common::{
        consts::{BYBIT_CLIENT_ID, BYBIT_VENUE},
        enums::{
            BybitEnvironment, BybitMarginMode, BybitOrderSmpType, BybitPositionMode,
            BybitProductType,
        },
        testing::eth_option_instrument,
    },
    config::BybitExecutionClientConfig,
    data_types::{BybitMarginBorrowResult, BybitMarginRepayResult, BybitMarginStatusResult},
    execution::BybitExecutionClient,
    http::{client::BybitHttpClient, error::BybitCancelOrderError},
};

#[path = "../../../../network/tests/integration/common/client_logging.rs"]
#[allow(dead_code, reason = "these tests reuse only the shared log capture")]
mod client_logging;

#[path = "../common/mock_venue.rs"]
mod mock_venue;

use mock_venue::{TestServerState, create_test_exec_config, create_test_router, load_test_data};

async fn start_test_server()
-> Result<(SocketAddr, TestServerState), Box<dyn std::error::Error + Send + Sync>> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let state = TestServerState::default();
    let router = create_test_router(state.clone());

    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    let health_url = format!("http://{addr}/v3/public/time");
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

fn create_test_demo_exec_config(addr: SocketAddr) -> BybitExecutionClientConfig {
    let mut config = create_test_exec_config(addr);
    config.environment = BybitEnvironment::Demo;
    config.max_retries = 0;
    config
}

fn create_test_execution_client(
    addr: SocketAddr,
) -> (
    BybitExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
) {
    create_test_execution_client_with_config(create_test_exec_config(addr))
}

fn create_test_execution_client_with_config(
    config: BybitExecutionClientConfig,
) -> (
    BybitExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
) {
    let trader_id = TraderId::from("TESTER-001");
    let account_id = AccountId::from("BYBIT-001");
    let client_id = *BYBIT_CLIENT_ID;

    let cache = Rc::new(RefCell::new(Cache::default()));

    let core = ExecutionClientCore::new(
        trader_id,
        client_id,
        *BYBIT_VENUE,
        OmsType::Netting,
        account_id,
        AccountType::Margin,
        None,
        cache.clone(),
    );

    // Event channel must be set before creating client due to thread-local storage
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    set_exec_event_sender(tx);

    let client = BybitExecutionClient::new(core, config).unwrap();

    (client, rx, cache)
}

#[rstest]
#[case(true)]
#[case(false)]
#[tokio::test]
async fn test_exec_client_scoped_spot_position_reports_follow_config(
    #[case] use_spot_position_reports: bool,
) {
    let (addr, _state) = start_test_server().await.unwrap();
    let mut config = create_test_exec_config(addr);
    config.product_types = vec![BybitProductType::Spot];
    config.use_spot_position_reports = use_spot_position_reports;
    let (mut client, _rx, cache) = create_test_execution_client_with_config(config);
    add_test_account_to_cache(&cache, AccountId::from("BYBIT-001"));
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("ETHUSDT-SPOT.BYBIT");

    let command = GeneratePositionStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(instrument_id),
        None,
        None,
        None,
        None,
        None,
    );

    let inline = client
        .generate_position_status_reports(&command)
        .await
        .unwrap();
    let task = client
        .generate_position_status_reports_task(&command)
        .unwrap();

    tokio::spawn(task.collection).await.unwrap();

    for reports in [inline, (task.finish)().unwrap()] {
        if use_spot_position_reports {
            let [report] = reports.as_slice() else {
                panic!("Expected one Spot position report, found {reports:?}");
            };

            assert_eq!(
                *report,
                PositionStatusReport::new(
                    AccountId::from("BYBIT-001"),
                    instrument_id,
                    PositionSide::Short,
                    Quantity::from("0.06142"),
                    report.ts_init,
                    report.ts_init,
                    Some(report.report_id),
                    None,
                    None,
                ),
            );
        } else {
            assert_eq!(reports, vec![]);
        }
    }

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_exec_client_mixed_unscoped_position_reports_omit_spot() {
    let (addr, state) = start_test_server().await.unwrap();
    let mut config = create_test_exec_config(addr);
    config.product_types = vec![BybitProductType::Linear, BybitProductType::Spot];
    config.use_spot_position_reports = true;
    let (mut client, _rx, cache) = create_test_execution_client_with_config(config);
    add_test_account_to_cache(&cache, AccountId::from("BYBIT-001"));
    client.connect().await.unwrap();

    // Measure against a post-connect baseline, since connect issues requests of its own.
    let positions_before = state.position_requests.load(Ordering::Relaxed);
    let wallet_before = state.wallet_balance_requests.load(Ordering::Relaxed);

    let reports = client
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
        .expect("derivative reports must succeed when SPOT coverage is unavailable");

    assert!(
        reports
            .iter()
            .any(|report| report.instrument_id == "BTCUSDT-LINEAR.BYBIT".into())
    );
    // An unscoped LINEAR query is one request per settle coin (USDT, USDC); SPOT adds none.
    assert_eq!(
        state.position_requests.load(Ordering::Relaxed) - positions_before,
        2,
        "the LINEAR product type should still be requested"
    );
    // SPOT is served from wallet balances, so this is what proves it was omitted.
    assert_eq!(
        state.wallet_balance_requests.load(Ordering::Relaxed) - wallet_before,
        0,
        "no SPOT wallet balance request should be issued for a bulk report"
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[case(vec![], "BTCUSDT-LINEAR.BYBIT", true)]
#[case(vec![], "BTCUSD-INVERSE.BYBIT", false)]
#[case(vec![], "ETHUSDT-SPOT.BYBIT", false)]
#[case(vec![], "BTCUSDT.BYBIT", false)]
#[case(vec![BybitProductType::Spot], "BTCUSDT-LINEAR.BYBIT", false)]
#[case(vec![BybitProductType::Spot], "BTCUSD-INVERSE.BYBIT", false)]
#[case(vec![BybitProductType::Spot], "ETHUSDT-SPOT.BYBIT", false)]
#[case(vec![BybitProductType::Spot], "BTCUSDT.BYBIT", false)]
#[case(
    vec![BybitProductType::Linear, BybitProductType::Spot],
    "BTCUSDT-LINEAR.BYBIT",
    true
)]
#[case(
    vec![BybitProductType::Linear, BybitProductType::Spot],
    "BTCUSD-INVERSE.BYBIT",
    false
)]
#[case(
    vec![BybitProductType::Linear, BybitProductType::Spot],
    "ETHUSDT-SPOT.BYBIT",
    false
)]
#[case(
    vec![BybitProductType::Linear, BybitProductType::Spot],
    "BTCUSDT.BYBIT",
    false
)]
#[case(
    vec![BybitProductType::Inverse, BybitProductType::Spot],
    "BTCUSDT-LINEAR.BYBIT",
    false
)]
#[case(
    vec![BybitProductType::Inverse, BybitProductType::Spot],
    "BTCUSD-INVERSE.BYBIT",
    true
)]
#[case(
    vec![BybitProductType::Inverse, BybitProductType::Spot],
    "ETHUSDT-SPOT.BYBIT",
    false
)]
#[case(
    vec![BybitProductType::Inverse, BybitProductType::Spot],
    "BTCUSDT.BYBIT",
    false
)]
#[tokio::test]
async fn test_exec_client_bulk_position_coverage_by_product_type(
    #[case] product_types: Vec<BybitProductType>,
    #[case] instrument_id: &str,
    #[case] expected: bool,
) {
    let (addr, _state) = start_test_server().await.unwrap();
    let mut config = create_test_exec_config(addr);
    config.product_types = product_types;
    let (client, _rx, _cache) = create_test_execution_client_with_config(config);

    // An identifier carrying no recognized product-type suffix must fail closed: absence of a
    // report from a bulk request is not evidence the position is flat.
    assert_eq!(
        client.provides_bulk_position_coverage(InstrumentId::from(instrument_id)),
        expected
    );
}

#[rstest]
#[case::excluded(
    true,
    log::Level::Debug,
    "Skipping out-of-scope fill report for UNLOADEDUSDT-LINEAR.BYBIT"
)]
#[case::missing(
    false,
    log::Level::Warn,
    "Instrument UNLOADEDUSDT-LINEAR.BYBIT missing from reconciliation cache, history is incomplete"
)]
#[tokio::test]
async fn test_reconciliation_instrument_miss_log_level(
    #[case] scoped: bool,
    #[case] level: log::Level,
    #[case] message: &str,
    #[values(false, true)] owned: bool,
) {
    let _capture = client_logging::capture_logs().await;
    let (addr, state) = start_test_server().await.unwrap();
    let mut config = create_test_exec_config(addr);
    if scoped {
        config.load_ids = Some(vec![InstrumentId::from("ETHUSDT-LINEAR.BYBIT")]);
    }

    let (mut client, _rx, cache) = create_test_execution_client_with_config(config);
    add_test_account_to_cache(&cache, AccountId::from("BYBIT-001"));
    client.connect().await.unwrap();
    let mut response = load_test_data("http_get_executions.json");
    response["result"]["nextPageCursor"] = json!("");
    response["result"]["list"]
        .as_array_mut()
        .unwrap()
        .truncate(1);
    response["result"]["list"][0]["symbol"] = json!("UNLOADEDUSDT");
    *state.execution_response.lock().await = Some(response);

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

    let result = if owned {
        let task = client.generate_fill_reports_task(&command).unwrap();
        tokio::spawn(task.collection).await.unwrap();
        (task.finish)()
    } else {
        client.generate_fill_reports(command).await
    };

    if scoped {
        assert_eq!(result.unwrap(), vec![]);
    } else {
        assert_eq!(
            result.unwrap_err().to_string(),
            "in-scope historical instruments missing from reconciliation cache"
        );
    }

    let relevant: Vec<_> = client_logging::messages()
        .into_iter()
        .filter(|(_, text)| text == message)
        .collect();
    assert_eq!(relevant, vec![(level, message.to_string())]);
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::spot(BybitProductType::Spot, "spot", "BTCUSDT", Currency::BTC())]
#[case::linear(BybitProductType::Linear, "linear", "BTCUSDT", Currency::USDT())]
#[case::inverse(BybitProductType::Inverse, "inverse", "BTCUSD", Currency::BTC())]
#[case::option(
    BybitProductType::Option,
    "option",
    "ETH-26JUN26-16000-P",
    Currency::USDC()
)]
#[tokio::test]
async fn test_exec_client_fill_history_scope(
    #[case] product_type: BybitProductType,
    #[case] category: &str,
    #[case] symbol: &str,
    #[case] currency: Currency,
    #[values(false, true)] targeted: bool,
    #[values(false, true)] instrument_scoped: bool,
) {
    let mut first_page = load_test_data("http_get_executions.json");
    let mut second_page = first_page.clone();
    let mut first = first_page["result"]["list"][0].take();
    let mut second = second_page["result"]["list"][1].take();
    let order_id = "8c065341-7b52-4ca9-ac2c-37e31ac55c94";
    first["symbol"] = json!(symbol);
    first["execQty"] = json!("1");
    first["feeCurrency"] = json!(currency.code.as_str());
    second["symbol"] = json!(symbol);
    second["execQty"] = json!("2");
    second["feeCurrency"] = json!(currency.code.as_str());

    if targeted {
        second["orderId"] = first["orderId"].clone();
        second["orderLinkId"] = first["orderLinkId"].clone();
        second["side"] = first["side"].clone();
    }

    let mut other_symbol = first.clone();
    other_symbol["symbol"] = json!("UNLOADED");
    other_symbol["execFee"] = json!("invalid fee");
    let mut before_start = first.clone();
    before_start["execTime"] = json!("1672282722428");
    before_start["execFee"] = json!("invalid fee");
    let mut after_end = second.clone();
    after_end["execTime"] = json!("1672282822530");
    after_end["execFee"] = json!("invalid fee");
    let mut funding = first.clone();
    funding["execType"] = json!("Funding");
    funding["orderId"] = json!("funding-order");
    funding["execFee"] = json!("invalid fee");
    first_page["result"]["category"] = json!(category);
    first_page["result"]["nextPageCursor"] = json!("fills-next");
    first_page["result"]["list"] = json!([first, other_symbol, before_start, funding]);
    second_page["result"]["category"] = json!(category);
    second_page["result"]["nextPageCursor"] = json!("");
    second_page["result"]["list"] = json!([second, after_end]);

    let (client, instrument_id, mut requests) =
        start_fill_history_server(product_type, category, symbol, [first_page, second_page]).await;
    let start = UnixNanos::from(1_672_282_722_429_000_000);
    let end = UnixNanos::from(1_672_282_822_529_000_000);
    let venue_order_id = VenueOrderId::from(order_id);

    let command = GenerateFillReports::new(
        UUID4::new(),
        UnixNanos::default(),
        instrument_scoped.then_some(instrument_id),
        targeted.then_some(venue_order_id),
        Some(start),
        Some(end),
        None,
        None,
        None,
    );

    let task = client.generate_fill_reports_task(&command).unwrap();
    task.collection.await;
    let reports = (task.finish)().unwrap();

    let mut query = BTreeMap::from([
        ("category".to_string(), category.to_string()),
        ("startTime".to_string(), "1672282722429".to_string()),
        ("endTime".to_string(), "1672282822529".to_string()),
        ("limit".to_string(), "100".to_string()),
    ]);

    if targeted {
        query.insert("orderId".to_string(), order_id.to_string());
    }

    if instrument_scoped {
        query.insert("symbol".to_string(), symbol.to_string());
    } else if !targeted && product_type == BybitProductType::Option {
        query.insert("baseCoin".to_string(), "ETH".to_string());
    }

    assert_eq!(requests.try_recv().unwrap(), query);
    query.insert("cursor".to_string(), "fills-next".to_string());
    assert_eq!(requests.try_recv().unwrap(), query);
    assert!(requests.try_recv().is_err());

    let [first, second] = reports.as_slice() else {
        panic!("Expected two in-scope fills across both execution history pages");
    };

    let account_id = AccountId::from("BYBIT-001");

    let expected_first = FillReport::new(
        account_id,
        instrument_id,
        venue_order_id,
        TradeId::from("e0cbe81d-0f18-5866-9415-cf319b5dab3b"),
        OrderSide::Buy,
        Quantity::from("1"),
        Price::from("50000"),
        Money::from_decimal(dec!(0.015), currency).unwrap(),
        LiquiditySide::Maker,
        Some(ClientOrderId::from("test-order-001")),
        None,
        start,
        first.ts_init,
        Some(first.report_id),
    );

    let (second_order_id, second_client_id, second_side) = if targeted {
        (venue_order_id, "test-order-001", OrderSide::Buy)
    } else {
        (
            VenueOrderId::from("7b954230-6a41-3ba8-bc20-26d20ab44b83"),
            "test-order-002",
            OrderSide::Sell,
        )
    };

    let expected_second = FillReport::new(
        account_id,
        instrument_id,
        second_order_id,
        TradeId::from("f1dce92e-1g29-6977-a526-dg420c6ecb4c"),
        second_side,
        Quantity::from("2"),
        Price::from("3000"),
        Money::from_decimal(dec!(0.90), currency).unwrap(),
        LiquiditySide::Taker,
        Some(ClientOrderId::from(second_client_id)),
        None,
        end,
        second.ts_init,
        Some(second.report_id),
    );

    assert_eq!(reports, [expected_first, expected_second]);
}

#[rstest]
#[case::empty(false)]
#[case::wrong_order(true)]
#[tokio::test]
async fn test_exec_client_targeted_fill_history_unmatched(#[case] wrong_order: bool) {
    let mut page = load_test_data("http_get_executions.json");
    if wrong_order {
        page["result"]["list"][1]["symbol"] = json!("BTCUSDT");
    } else {
        page["result"]["list"] = json!([]);
    }

    page["result"]["nextPageCursor"] = json!("");
    let (client, instrument_id, mut requests) =
        start_fill_history_server(BybitProductType::Linear, "linear", "BTCUSDT", [page]).await;

    let command = GenerateFillReports::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(instrument_id),
        Some(VenueOrderId::from("8c065341-7b52-4ca9-ac2c-37e31ac55c94")),
        None,
        None,
        None,
        None,
        None,
    );

    let result = client.generate_fill_reports(command).await;

    if wrong_order {
        assert_eq!(
            result.unwrap_err().to_string(),
            "execution does not match requested order",
        );
    } else {
        assert_eq!(result.unwrap(), []);
    }

    assert_eq!(
        requests.try_recv().unwrap(),
        BTreeMap::from([
            ("category".to_string(), "linear".to_string()),
            ("symbol".to_string(), "BTCUSDT".to_string()),
            (
                "orderId".to_string(),
                "8c065341-7b52-4ca9-ac2c-37e31ac55c94".to_string(),
            ),
            ("limit".to_string(), "100".to_string()),
        ]),
    );
    assert!(requests.try_recv().is_err());
}

async fn start_fill_history_server(
    product_type: BybitProductType,
    category: &str,
    symbol: &str,
    pages: impl IntoIterator<Item = Value>,
) -> (
    BybitExecutionClient,
    InstrumentId,
    tokio::sync::mpsc::UnboundedReceiver<BTreeMap<String, String>>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let pages = Arc::new(tokio::sync::Mutex::new(VecDeque::from_iter(pages)));
    let instruments = load_test_data(&format!("http_get_instruments_{category}.json"));
    let router = Router::new()
        .route(
            "/v5/market/instruments-info",
            get(move || async move { Json(instruments) }),
        )
        .route(
            "/v5/execution/list",
            get(move |Query(query), headers: HeaderMap| async move {
                assert_eq!(headers["x-bapi-api-key"], "test_api_key");
                tx.send(query).unwrap();
                Json(
                    pages
                        .lock()
                        .await
                        .pop_front()
                        .expect("Unexpected extra execution page"),
                )
            }),
        );

    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let config = create_test_exec_config(addr);
    let metadata =
        BybitHttpClient::new(config.base_url_http.clone(), 5, 0, 10, 10, 5000, None).unwrap();
    let instrument = metadata
        .request_instruments(product_type, Some(symbol.to_string()), None)
        .await
        .unwrap()
        .into_iter()
        .find(|instrument| instrument.raw_symbol().as_str() == symbol)
        .unwrap();
    let instrument_id = instrument.id();

    let config = BybitExecutionClientConfig {
        product_types: vec![product_type],
        load_ids: Some(vec![instrument_id]),
        max_retries: 0,
        ..config
    };

    let (mut client, _, _) = create_test_execution_client_with_config(config);
    client.on_instrument(instrument);

    (client, instrument_id, rx)
}

#[rstest]
#[case::targeted(false)]
#[case::mass_status(true)]
#[tokio::test]
async fn test_exec_client_commission_failure_and_recovery(#[case] mass_status: bool) {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("BYBIT-001"));
    client.connect().await.unwrap();
    let mut response = load_test_data("http_get_executions.json");
    response["result"]["nextPageCursor"] = json!("");

    if !mass_status {
        let execution = response["result"]["list"][1].take();
        response["result"]["list"] = json!([execution]);
    }

    let target_index = usize::from(mass_status);
    response["result"]["list"][target_index]["execFee"] = json!("9999999999999999999999999999");
    *state.execution_response.lock().await = Some(response.clone());
    let instrument_id = InstrumentId::from("ETHUSDT-LINEAR.BYBIT");
    let venue_order_id = VenueOrderId::from("7b954230-6a41-3ba8-bc20-26d20ab44b83");

    let cmd = GenerateFillReports::new(
        UUID4::new(),
        UnixNanos::default(),
        Some(instrument_id),
        Some(venue_order_id),
        None,
        None,
        None,
        None,
        None,
    );

    let e = if mass_status {
        client.generate_mass_status(None).await.unwrap_err()
    } else {
        client.generate_fill_reports(cmd.clone()).await.unwrap_err()
    };

    assert!(
        e.to_string()
            .contains("Failed to create commission from execFee=")
    );

    if !mass_status {
        let task = client.generate_fill_reports_task(&cmd).unwrap();
        tokio::spawn(task.collection).await.unwrap();
        let owned_error = (task.finish)().unwrap_err();
        assert_eq!(format!("{owned_error:#}"), format!("{e:#}"));
    }

    response["result"]["list"][target_index]["execFee"] = json!("0.01234567");
    *state.execution_response.lock().await = Some(response);

    let reports = if mass_status {
        client
            .generate_mass_status(None)
            .await
            .unwrap()
            .unwrap()
            .fill_reports()
            .shift_remove(&venue_order_id)
            .unwrap()
    } else {
        client.generate_fill_reports(cmd).await.unwrap()
    };

    assert_eq!(reports.len(), 1);

    let expected = FillReport::new(
        AccountId::from("BYBIT-001"),
        instrument_id,
        venue_order_id,
        TradeId::from("f1dce92e-1g29-6977-a526-dg420c6ecb4c"),
        OrderSide::Sell,
        Quantity::from("0.50"),
        Price::from("3000.00"),
        Money::from_decimal(dec!(0.01234567), Currency::USDT()).unwrap(),
        LiquiditySide::Taker,
        Some(ClientOrderId::from("test-order-002")),
        None,
        UnixNanos::from(1_672_282_822_529_000_000),
        reports[0].ts_init,
        Some(reports[0].report_id),
    );

    assert_eq!(reports, vec![expected]);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_exec_client_mass_status_omits_spot_and_preserves_derivative_positions() {
    let (addr, state) = start_test_server().await.unwrap();
    let mut config = create_test_exec_config(addr);
    config.product_types = vec![BybitProductType::Linear, BybitProductType::Spot];
    config.use_spot_position_reports = true;
    let (mut client, _rx, cache) = create_test_execution_client_with_config(config);
    add_test_account_to_cache(&cache, AccountId::from("BYBIT-001"));
    client.connect().await.unwrap();
    state.wallet_balance_requests.store(0, Ordering::Relaxed);

    let mass_status = client
        .generate_mass_status(None)
        .await
        .expect("mass status must not fail when SPOT coverage is unavailable")
        .expect("mass status must be populated");

    assert!(
        mass_status
            .position_reports()
            .contains_key(&InstrumentId::from("BTCUSDT-LINEAR.BYBIT"))
    );
    assert_eq!(state.wallet_balance_requests.load(Ordering::Relaxed), 0);

    client.disconnect().await.unwrap();
}

fn create_test_demo_execution_client(
    addr: SocketAddr,
) -> (
    BybitExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    Rc<RefCell<Cache>>,
) {
    let trader_id = TraderId::from("TESTER-001");
    let account_id = AccountId::from("BYBIT-001");
    let client_id = *BYBIT_CLIENT_ID;

    let cache = Rc::new(RefCell::new(Cache::default()));

    let core = ExecutionClientCore::new(
        trader_id,
        client_id,
        *BYBIT_VENUE,
        OmsType::Netting,
        account_id,
        AccountType::Margin,
        None,
        cache.clone(),
    );

    let config = create_test_demo_exec_config(addr);

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    set_exec_event_sender(tx);

    let client = BybitExecutionClient::new(core, config).unwrap();

    (client, rx, cache)
}

fn add_test_account_to_cache(cache: &Rc<RefCell<Cache>>, account_id: AccountId) {
    let account_state = AccountState::new(
        account_id,
        AccountType::Margin,
        vec![AccountBalance::new(
            Money::from("10000.0 USDT"),
            Money::from("0 USDT"),
            Money::from("10000.0 USDT"),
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

async fn drain_execution_events(rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>) {
    while tokio::time::timeout(Duration::from_millis(200), rx.recv())
        .await
        .is_ok()
    {}
}

async fn assert_no_cancel_rejected(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    duration: Duration,
) {
    let reject_window = tokio::time::sleep(duration);
    tokio::pin!(reject_window);

    loop {
        tokio::select! {
            () = &mut reject_window => break,
            event = rx.recv() => {
                let event = event.expect("channel closed");
                assert!(
                    !matches!(event, ExecutionEvent::Order(OrderEventAny::CancelRejected(_))),
                    "Ambiguous cancel outcome must not emit OrderCancelRejected: {event:?}",
                );
            }
        }
    }
}

async fn assert_no_modify_rejected(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    duration: Duration,
) {
    let reject_window = tokio::time::sleep(duration);
    tokio::pin!(reject_window);

    loop {
        tokio::select! {
            () = &mut reject_window => break,
            event = rx.recv() => {
                let event = event.expect("channel closed");
                assert!(
                    !matches!(event, ExecutionEvent::Order(OrderEventAny::ModifyRejected(_))),
                    "Ambiguous modify outcome must not emit OrderModifyRejected: {event:?}",
                );
            }
        }
    }
}

#[rstest]
#[tokio::test]
async fn test_exec_client_creation() {
    let (addr, _state) = start_test_server().await.unwrap();
    let (client, _rx, _cache) = create_test_execution_client(addr);

    assert_eq!(client.client_id(), *BYBIT_CLIENT_ID);
    assert_eq!(client.venue(), *BYBIT_VENUE);
    assert_eq!(client.oms_type(), OmsType::Netting);
    assert!(!client.is_connected());
}

#[rstest]
#[case::standard(false, "execution")]
#[case::fast(true, "execution.fast")]
#[tokio::test]
async fn test_exec_client_connect_disconnect(
    #[case] use_ws_execution_fast: bool,
    #[case] expected_execution_topic: &str,
) {
    let (system_tx, mut system_rx) = tokio::sync::mpsc::unbounded_channel();
    replace_system_event_sender(system_tx);
    let (addr, state) = start_test_server().await.unwrap();
    let registry = SocketReconnectRegistry::default();
    let mut config = create_test_exec_config(addr);
    config.use_ws_execution_fast = use_ws_execution_fast;
    let (mut client, _rx, cache) =
        registry.scope(|| create_test_execution_client_with_config(config));
    add_test_account_to_cache(&cache, AccountId::from("BYBIT-001"));

    client.connect().await.unwrap();

    wait_until_async(
        || async { *state.ws_connection_count.lock().await >= 2 },
        Duration::from_secs(10),
    )
    .await;
    wait_until_async(
        || async { state.subscriptions.lock().await.len() >= 4 },
        Duration::from_secs(10),
    )
    .await;

    let mut connected = Vec::new();
    while connected.len() < 2 {
        let event = tokio::time::timeout(Duration::from_secs(2), system_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let SystemEvent::SocketState(change) = event;
        if change.state == SocketState::Connected {
            connected.push(change.endpoint);
        }
    }
    connected.sort_unstable();
    let expected = vec![
        Ustr::from("bybit-trading"),
        Ustr::from("bybit-user-streams"),
    ];
    assert!(client.is_connected());
    assert!(state.authenticated.load(Ordering::Relaxed));
    assert_eq!(connected, expected);

    for endpoint in &expected {
        let handle = registry.handle(*BYBIT_CLIENT_ID, *endpoint).unwrap();
        assert_eq!(
            handle.request_reconnect(),
            SocketReconnectRequestOutcome::Accepted
        );
    }

    let mut disconnected = Vec::new();
    while disconnected.len() < 2 {
        let event = tokio::time::timeout(Duration::from_secs(2), system_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let SystemEvent::SocketState(change) = event;
        if change.state == SocketState::Disconnected {
            disconnected.push(change.endpoint);
        }
    }
    disconnected.sort_unstable();
    assert_eq!(disconnected, expected);

    let subs = state.subscriptions.lock().await;
    assert_eq!(
        *subs,
        vec![
            "order".to_string(),
            expected_execution_topic.to_string(),
            "position".to_string(),
            "wallet".to_string(),
        ]
    );
    drop(subs);

    assert_eq!(state.fee_rate_requests.load(Ordering::Relaxed), 1);

    client.disconnect().await.unwrap();
    assert!(!client.is_connected());
    assert!(
        expected
            .iter()
            .all(|endpoint| registry.handle(*BYBIT_CLIENT_ID, *endpoint).is_none())
    );
}

#[rstest]
#[case::venue_error(false)]
#[case::timeout(true)]
#[tokio::test]
async fn test_connect_awaits_concurrent_fee_requests_and_tolerates_category_failure(
    #[case] stall_spot: bool,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let mut config = create_test_exec_config(addr);
    config.product_types = vec![BybitProductType::Spot, BybitProductType::Linear];
    let (mut client, _rx, cache) = create_test_execution_client_with_config(config);
    add_test_account_to_cache(&cache, AccountId::from("BYBIT-001"));

    let http = client.http_client.clone();
    let spot_gate = Arc::new(tokio::sync::Semaphore::new(0));
    *state.spot_fee_rate_gate.lock().await = Some(spot_gate.clone());
    let mut fees = load_test_data("http_get_fee_rate.json");
    fees["result"]["list"][0]["makerFeeRate"] = json!("-0.0001");
    let denied = json!({"retCode":10005, "retMsg":"Permission denied", "result":{}});
    state.fee_rate_responses.lock().await.extend([
        (
            "spot".to_string(),
            if stall_spot { fees.clone() } else { denied },
        ),
        ("linear".to_string(), fees),
    ]);

    {
        let mut connect = std::pin::pin!(client.connect());
        tokio::select! {
            result = &mut connect => panic!("Connection completed while spot fee request was pending: {result:?}"),
            () = wait_until_async(
                || async {
                    state.fee_rate_requests.load(Ordering::Relaxed) == 2
                        && http.has_maker_rebate(BybitProductType::Linear, "BTCUSDT")
                },
                Duration::from_secs(5),
            ) => {}
        }

        if stall_spot {
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(5)).await;
            tokio::time::resume();
        } else {
            spot_gate.add_permits(1);
        }

        tokio::time::timeout(Duration::from_secs(3), connect)
            .await
            .expect("fee lookup held startup past its deadline")
            .unwrap();
    }

    assert!(client.is_connected());
    assert!(
        client
            .http_client
            .has_maker_rebate(BybitProductType::Linear, "BTCUSDT")
    );
    assert!(
        !client
            .http_client
            .has_maker_rebate(BybitProductType::Spot, "BTCUSDT")
    );

    if stall_spot {
        spot_gate.add_permits(1);
        wait_until_async(
            || async { http.has_maker_rebate(BybitProductType::Spot, "BTCUSDT") },
            Duration::from_secs(3),
        )
        .await;
    }

    assert_eq!(state.fee_rate_requests.load(Ordering::Relaxed), 2);
    client.disconnect().await.unwrap();
}

#[tokio::test]
async fn test_fast_connect_rejects_missing_fees_while_sibling_lookup_is_pending() {
    let (addr, state) = start_test_server().await.unwrap();
    let mut config = create_test_exec_config(addr);
    config.product_types = vec![BybitProductType::Spot, BybitProductType::Linear];
    config.use_ws_execution_fast = true;
    let (mut client, _rx, cache) = create_test_execution_client_with_config(config);
    add_test_account_to_cache(&cache, AccountId::from("BYBIT-001"));
    *state.spot_fee_rate_gate.lock().await = Some(Arc::new(tokio::sync::Semaphore::new(0)));
    state.fee_rate_responses.lock().await.insert(
        "linear".to_string(),
        json!({"retCode":10005, "retMsg":"Permission denied", "result":{}}),
    );

    let error = tokio::time::timeout(Duration::from_secs(3), client.connect())
        .await
        .expect("failed fast fee lookup waited for stalled spot response")
        .unwrap_err();

    assert!(
        error
            .to_string()
            .starts_with("failed to request Linear execution fee rates: "),
        "{error}"
    );
    assert!(!client.is_connected());
}

#[rstest]
#[case::stop(ExecutionClient::stop)]
#[case::reset(ExecutionClient::reset)]
#[case::dispose(ExecutionClient::dispose)]
#[tokio::test]
async fn test_exec_client_shutdown_after_direct_connect(
    #[case] shutdown: fn(&mut BybitExecutionClient) -> anyhow::Result<()>,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("BYBIT-001"));
    client.connect().await.unwrap();

    shutdown(&mut client).unwrap();
    shutdown(&mut client).unwrap();

    assert!(!client.is_connected());
    assert!(!client.pending_tasks.is_open());
    assert!(!client.session_tasks.is_open());
    assert!(!client.ws_private.is_active());
    assert!(!client.ws_trade.is_active());
    client.disconnect().await.unwrap();
    wait_until_async(
        || async { *state.ws_connection_count.lock().await == 0 },
        Duration::from_secs(2),
    )
    .await;
}

#[tokio::test]
async fn test_exec_client_restart_reloads_instruments() {
    let (addr, state) = start_test_server().await.unwrap();
    let mut config = create_test_exec_config(addr);
    config.product_types = vec![BybitProductType::Spot, BybitProductType::Linear];
    let (mut client, mut rx, cache) = create_test_execution_client_with_config(config);
    add_test_account_to_cache(&cache, AccountId::from("BYBIT-001"));
    state.instruments_empty.store(true, Ordering::Relaxed);
    client.start().unwrap();
    client.connect().await.unwrap();
    assert!(client.http_client.instruments_cache.is_empty());

    client.stop().unwrap();
    client.disconnect().await.unwrap();
    state.instruments_empty.store(false, Ordering::Relaxed);
    let execution = load_test_data("ws_account_execution.json");
    *state.subscription_execution.lock().await = Some(execution);
    client.start().unwrap();
    client.connect().await.unwrap();

    let fill = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let ExecutionEvent::Report(ExecutionReport::Fill(fill)) = rx.recv().await.unwrap() {
                break fill;
            }
        }
    })
    .await
    .unwrap();

    let instruments = client.http_client.instruments_cache.load();
    let mut symbols: Vec<_> = instruments.keys().map(Ustr::as_str).collect();
    symbols.sort_unstable();
    assert_eq!(
        state
            .private_connections_at_instrument_request
            .lock()
            .await
            .as_slice(),
        [0, 0, 1, 1]
    );
    assert_eq!(
        fill.instrument_id,
        InstrumentId::from("BTCUSDT-LINEAR.BYBIT")
    );
    assert_eq!(
        fill.trade_id,
        TradeId::from("0ab1bdf7-4219-438b-b30a-32ec863018f7")
    );
    assert_eq!(
        symbols,
        [
            "BTCUSDT-LINEAR",
            "BTCUSDT-SPOT",
            "ETHUSDT-LINEAR",
            "ETHUSDT-SPOT",
            "SOLUSDT-LINEAR"
        ]
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_exec_client_reconnect_installs_repay_sender_before_execution_subscription() {
    let _capture = client_logging::capture_logs().await;
    let (addr, state) = start_test_server().await.unwrap();
    let mut config = create_test_exec_config(addr);
    config.product_types = vec![BybitProductType::Spot];
    config.auto_repay_spot_borrows = true;
    let (mut client, mut rx, cache) = create_test_execution_client_with_config(config);
    add_test_account_to_cache(&cache, AccountId::from("BYBIT-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let trader_id = TraderId::from("TESTER-001");
    let strategy_id = StrategyId::from("S-001");
    let instrument_id = InstrumentId::from("ETHUSDT-SPOT.BYBIT");
    let client_order_id = ClientOrderId::from("spot-repay-reconnect");
    let order = OrderAny::Market(MarketOrder::new(
        trader_id,
        strategy_id,
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Quantity::from("0.01"),
        TimeInForce::Ioc,
        UUID4::new(),
        UnixNanos::default(),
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
    ));
    let init = order.init_event().clone();
    cache
        .borrow_mut()
        .add_order(order, None, Some(*BYBIT_CLIENT_ID), false)
        .unwrap();
    client
        .submit_order(SubmitOrder::new(
            trader_id,
            Some(*BYBIT_CLIENT_ID),
            strategy_id,
            instrument_id,
            client_order_id,
            init,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();
    wait_until_async(
        || async { state.trade_order_payloads.lock().await.len() == 1 },
        Duration::from_secs(5),
    )
    .await;
    client.disconnect().await.unwrap();

    let mut execution = load_test_data("ws_account_execution.json");
    execution["data"][0]["category"] = json!("spot");
    execution["data"][0]["symbol"] = json!("ETHUSDT");
    execution["data"][0]["orderId"] = json!("spot-repay-order");
    execution["data"][0]["orderLinkId"] = json!(client_order_id.as_str());
    execution["data"][0]["execPrice"] = json!("3000");
    execution["data"][0]["execQty"] = json!("0.01");
    execution["data"][0]["execValue"] = json!("30");
    execution["data"][0]["execFee"] = json!("0.00001");
    execution["data"][0]["feeCurrency"] = json!("ETH");
    execution["data"][0]["orderPrice"] = json!("3000");
    execution["data"][0]["orderQty"] = json!("0.01");
    execution["data"][0]["side"] = json!("Buy");
    *state.subscription_execution.lock().await = Some(execution);

    client.connect().await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match rx.recv().await {
                Some(ExecutionEvent::Order(OrderEventAny::Filled(filled)))
                    if filled.client_order_id == client_order_id =>
                {
                    break;
                }
                Some(_) => {}
                None => panic!("execution event channel closed"),
            }
        }
    })
    .await
    .unwrap();

    wait_until_async(
        || async { state.repay_requests.load(Ordering::Relaxed) == 1 },
        Duration::from_secs(95),
    )
    .await;
    assert!(
        !client_logging::messages()
            .into_iter()
            .any(|(_, message)| message.contains("Failed to enqueue spot borrow repayment"))
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_generate_order_status_reports_spot_stop_once_across_filters() {
    let (addr, state) = start_test_server().await.unwrap();
    let mut config = create_test_demo_exec_config(addr);
    config.product_types = vec![BybitProductType::Spot];
    let (mut client, _rx, cache) = create_test_execution_client_with_config(config);
    let account_id = AccountId::from("BYBIT-001");
    add_test_account_to_cache(&cache, account_id);
    client.connect().await.unwrap();
    let mut response = load_test_data("http_get_orders_realtime.json");
    let orders = response["result"]["list"].as_array_mut().unwrap();
    orders.truncate(1);
    let order = &mut orders[0];
    order["symbol"] = json!("BTCUSDT");
    order["orderStatus"] = json!("Untriggered");
    order["stopOrderType"] = json!("Stop");
    order["triggerPrice"] = json!("51234.5");
    order["triggerBy"] = json!("");
    order["lastPriceOnCreated"] = json!("");
    order["basePrice"] = json!("49000.1");
    order["price"] = json!("50100.2");
    let empty = load_test_data("http_get_orders_history_empty.json");
    state.order_query_responses.lock().await.insert(
        String::new(),
        VecDeque::from([response.clone(), response, empty.clone(), empty]),
    );

    let instrument_id = InstrumentId::from("BTCUSDT-SPOT.BYBIT");

    let command = GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        true,
        Some(instrument_id),
        None,
        None,
        None,
        None,
        None,
    );

    let reports = client
        .generate_order_status_reports(&command)
        .await
        .unwrap();

    assert_eq!(reports.len(), 1);
    let report = &reports[0];
    assert_eq!(report.account_id, account_id);
    assert_eq!(report.instrument_id, instrument_id);
    assert_eq!(report.venue_order_id, VenueOrderId::from("open-order-1"));
    assert_eq!(
        report.client_order_id,
        Some(ClientOrderId::from("client-open-1"))
    );
    assert_eq!(report.order_type, OrderType::StopLimit);
    assert_eq!(report.order_status, OrderStatus::Accepted);
    assert_eq!(report.trigger_price, Some(Price::from("51234.5")));
    assert_eq!(report.trigger_type, Some(TriggerType::Default));
    assert_eq!(report.price, Some(Price::from("50100.2")));
    assert_eq!(report.quantity, Quantity::from("0.010"));
    assert_eq!(report.filled_qty, Quantity::from("0.000"));
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_generate_order_status_reports_open_only_retains_recent_closed() {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, _rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("BYBIT-001"));
    client.connect().await.unwrap();
    state
        .rejected_orders_realtime
        .store(true, Ordering::Relaxed);
    let history_before = state.orders_history_requests.load(Ordering::Relaxed);

    let command = GenerateOrderStatusReports::new(
        UUID4::new(),
        UnixNanos::default(),
        true,
        Some(InstrumentId::from("ETHUSDT-LINEAR.BYBIT")),
        None,
        None,
        None,
        None,
        None,
    );
    let reports = client
        .generate_order_status_reports(&command)
        .await
        .unwrap();

    assert_eq!(reports.len(), 2);
    assert_eq!(reports[0].venue_order_id, "test-order-id-12345".into());
    assert_eq!(reports[0].order_status, OrderStatus::Rejected);
    assert_eq!(reports[1].venue_order_id, "open-order-2".into());
    assert_eq!(reports[1].order_status, OrderStatus::Accepted);
    assert_eq!(
        state.orders_history_requests.load(Ordering::Relaxed),
        history_before
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_exec_client_failed_startup_rolls_back_private_stream() {
    let (addr, state) = start_test_server().await.unwrap();
    state.reject_trade_websocket.store(true, Ordering::Relaxed);
    let registry = SocketReconnectRegistry::default();
    let (mut client, _rx, cache) = registry.scope(|| create_test_execution_client(addr));
    add_test_account_to_cache(&cache, AccountId::from("BYBIT-001"));

    let error = client.connect().await.unwrap_err();

    wait_until_async(
        || async { *state.ws_connection_count.lock().await == 0 },
        Duration::from_secs(2),
    )
    .await;
    assert!(
        error.to_string().contains("WebSocket transport error"),
        "unexpected startup error: {error:#}",
    );
    assert_eq!(state.private_ws_connections.load(Ordering::Relaxed), 1);
    assert!(!client.is_connected());
    assert!(
        ["bybit-user-streams", "bybit-trading"]
            .into_iter()
            .all(|endpoint| registry
                .handle(*BYBIT_CLIENT_ID, Ustr::from(endpoint))
                .is_none())
    );
}

#[rstest]
#[tokio::test]
async fn test_exec_client_connect_applies_position_mode_for_derivative_symbols() {
    let (addr, state) = start_test_server().await.unwrap();
    let trader_id = TraderId::from("TESTER-001");
    let account_id = AccountId::from("BYBIT-001");
    let client_id = *BYBIT_CLIENT_ID;

    let cache = Rc::new(RefCell::new(Cache::default()));
    add_test_account_to_cache(&cache, account_id);

    let core = ExecutionClientCore::new(
        trader_id,
        client_id,
        *BYBIT_VENUE,
        OmsType::Netting,
        account_id,
        AccountType::Margin,
        None,
        cache,
    );

    let mut position_mode = std::collections::HashMap::new();
    position_mode.insert("ETHUSDT-LINEAR".to_string(), BybitPositionMode::BothSides);
    position_mode.insert(
        "BTCUSD-INVERSE".to_string(),
        BybitPositionMode::MergedSingle,
    );
    // Spot symbol must be filtered out (Bybit rejects switch-mode on Spot).
    position_mode.insert("BTCUSDT-SPOT".to_string(), BybitPositionMode::MergedSingle);

    let mut config = create_test_exec_config(addr);
    config.position_mode = Some(position_mode);

    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    set_exec_event_sender(tx);

    let mut client = BybitExecutionClient::new(core, config).unwrap();

    client.connect().await.unwrap();

    wait_until_async(
        || async { state.switch_mode_requests.lock().await.len() >= 2 },
        Duration::from_secs(10),
    )
    .await;

    let requests = state.switch_mode_requests.lock().await;
    assert_eq!(
        requests.len(),
        2,
        "switch-mode should be called for Linear+Inverse only, not Spot",
    );

    let symbols: Vec<&str> = requests
        .iter()
        .filter_map(|r| r.get("symbol").and_then(|v| v.as_str()))
        .collect();
    assert!(symbols.contains(&"ETHUSDT"));
    assert!(symbols.contains(&"BTCUSD"));

    let categories: Vec<&str> = requests
        .iter()
        .filter_map(|r| r.get("category").and_then(|v| v.as_str()))
        .collect();
    assert!(categories.contains(&"linear"));
    assert!(categories.contains(&"inverse"));

    drop(requests);
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::regular(BybitMarginMode::RegularMargin)]
#[case::isolated(BybitMarginMode::IsolatedMargin)]
#[tokio::test]
async fn test_exec_client_connect_applies_leverage_and_margin_mode(#[case] mode: BybitMarginMode) {
    let (addr, state) = start_test_server().await.unwrap();
    let mut account_info = load_test_data("http_get_account_info.json");
    account_info["result"]["marginMode"] = json!(mode);
    *state.account_info_response.lock().await = Some((StatusCode::OK, account_info));

    let mut config = create_test_exec_config(addr);
    config.futures_leverages = Some([("ETHUSDT-LINEAR".to_owned(), 5)].into());
    config.margin_mode = Some(mode);
    let (mut client, _rx, cache) = create_test_execution_client_with_config(config);
    add_test_account_to_cache(&cache, AccountId::from("BYBIT-001"));

    client.connect().await.unwrap();

    assert_eq!(
        *state.account_configuration_requests.lock().await,
        ["set-margin-mode", "account-info", "set-leverage"],
    );
    assert_eq!(
        *state.set_leverage_requests.lock().await,
        [json!({
            "category": "linear",
            "symbol": "ETHUSDT",
            "buyLeverage": "5",
            "sellLeverage": "5",
        })],
    );
    assert_eq!(
        *state.set_margin_mode_requests.lock().await,
        [json!({"setMarginMode": mode})],
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::switched(
    BybitMarginMode::IsolatedMargin,
    StatusCode::OK,
    json!({"retCode": 0, "retMsg": "Request accepted", "result": {"reasons": []}}),
    None,
    Some((log::Level::Info, "Effective Bybit account margin mode: ISOLATED_MARGIN")),
)]
#[case::unchanged(
    BybitMarginMode::RegularMargin,
    StatusCode::OK,
    json!({"retCode": 0, "retMsg": "Request accepted", "result": {"reasons": []}}),
    None,
    Some((log::Level::Info, "Effective Bybit account margin mode: REGULAR_MARGIN")),
)]
#[case::low_equity(
    BybitMarginMode::PortfolioMargin,
    StatusCode::OK,
    json!({
        "retCode": 3_400_045,
        "retMsg": "Set margin mode failed",
        "result": {"reasons": [{
            "reasonCode": "3400000",
            "reasonMsg": "Equity needs to be equal to or greater than 1000 USDC",
        }]},
    }),
    Some("Bybit error 3400045: Set margin mode failed; 3400000: Equity needs to be equal to or greater than 1000 USDC"),
    Some((log::Level::Error, "Bybit rejected the account margin mode request with code 3400045; 3400000: Equity needs to be equal to or greater than 1000 USDC")),
)]
#[case::open_option_order(
    BybitMarginMode::IsolatedMargin,
    StatusCode::OK,
    json!({
        "retCode": 110_073,
        "retMsg": "Set margin mode failed",
        "result": {"reasons": [
            {"reasonCode": "3400111", "reasonMsg": "Your account currently has negative equity."},
            {"reasonCode": "3400129", "reasonMsg": "You currently have open Options positions or orders."},
        ]},
    }),
    Some("Bybit error 110073: Set margin mode failed; 3400111: Your account currently has negative equity.; 3400129: You currently have open Options positions or orders."),
    Some((log::Level::Error, "Bybit rejected the account margin mode request with code 110073; 3400111: Your account currently has negative equity.; 3400129: You currently have open Options positions or orders.")),
)]
#[case::unrelated_error(
    BybitMarginMode::RegularMargin,
    StatusCode::OK,
    json!({"retCode": 110_025, "retMsg": "Position mode has not been modified", "result": null}),
    Some("Bybit error 110025: Position mode has not been modified"),
    Some((log::Level::Error, "Bybit rejected the account margin mode request with code 110025")),
)]
#[case::unauthorized(
    BybitMarginMode::RegularMargin,
    StatusCode::UNAUTHORIZED,
    json!({"retCode": 10_003, "retMsg": "Invalid API key", "result": {}}),
    Some("Bybit error 10003: Invalid API key"),
    Some((log::Level::Error, "Bybit rejected the account margin mode request with code 10003")),
)]
#[case::bad_gateway(
    BybitMarginMode::RegularMargin,
    StatusCode::BAD_GATEWAY,
    json!({"retCode": 0, "retMsg": "OK", "result": {}}),
    Some("failed to set margin mode"),
    None,
)]
#[tokio::test]
async fn test_exec_client_connect_margin_mode_response(
    #[case] mode: BybitMarginMode,
    #[case] status: StatusCode,
    #[case] response: Value,
    #[case] expected_error: Option<&str>,
    #[case] expected_log: Option<(log::Level, &str)>,
) {
    let _capture = client_logging::capture_logs().await;
    let (addr, state) = start_test_server().await.unwrap();
    *state.set_margin_mode_response.lock().await = Some((status, response));
    let mut account_info = load_test_data("http_get_account_info.json");
    account_info["result"]["marginMode"] = json!(mode);
    *state.account_info_response.lock().await = Some((StatusCode::OK, account_info));

    let mut config = create_test_exec_config(addr);
    config.margin_mode = Some(mode);

    let (mut client, _rx, cache) = create_test_execution_client_with_config(config);
    add_test_account_to_cache(&cache, AccountId::from("BYBIT-001"));

    let connect = client.connect().await;

    assert_eq!(
        connect.err().map(|e| e.to_string()).as_deref(),
        expected_error,
    );
    assert_eq!(client.is_connected(), expected_error.is_none());
    assert_eq!(
        *state.set_margin_mode_requests.lock().await,
        vec![json!({"setMarginMode": mode})],
    );

    let expected_requests: &[_] = if expected_error.is_some() {
        &["set-margin-mode"]
    } else {
        &["set-margin-mode", "account-info"]
    };

    assert_eq!(
        state.account_configuration_requests.lock().await.as_slice(),
        expected_requests,
    );

    let margin_logs: Vec<_> = client_logging::messages()
        .into_iter()
        .filter(|(_, message)| {
            message.starts_with("Effective Bybit account margin mode")
                || message.starts_with("Bybit rejected the account margin mode request")
        })
        .collect();

    assert_eq!(
        margin_logs,
        expected_log
            .map(|(level, message)| (level, message.to_owned()))
            .as_slice(),
    );

    if expected_error.is_some() {
        assert!(!client.ws_private.is_active());
        assert!(!client.ws_trade.is_active());
        assert_eq!(state.wallet_balance_requests.load(Ordering::Relaxed), 0);
    }

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::account_default(None, &["account-info"])]
#[case::configured(Some(BybitMarginMode::PortfolioMargin), &["set-margin-mode", "account-info"])]
#[tokio::test]
async fn test_exec_client_connect_portfolio_margin_skips_leverage(
    #[case] margin_mode: Option<BybitMarginMode>,
    #[case] expected_requests: &[&str],
) {
    let _capture = client_logging::capture_logs().await;
    let (addr, state) = start_test_server().await.unwrap();
    let mut account_info = load_test_data("http_get_account_info.json");
    account_info["result"]["marginMode"] = json!("PORTFOLIO_MARGIN");
    *state.account_info_response.lock().await = Some((StatusCode::OK, account_info));

    let mut config = create_test_exec_config(addr);
    config.margin_mode = margin_mode;
    config.futures_leverages = Some([("ETHUSDT-LINEAR".to_owned(), 5)].into());
    let (mut client, _rx, cache) = create_test_execution_client_with_config(config);
    add_test_account_to_cache(&cache, AccountId::from("BYBIT-001"));

    client.connect().await.unwrap();

    assert!(client.is_connected());
    assert_eq!(
        state.account_configuration_requests.lock().await.as_slice(),
        expected_requests,
    );

    let logs: Vec<_> = client_logging::messages()
        .into_iter()
        .filter(|(_, message)| {
            message.starts_with("Effective Bybit account margin mode")
                || message.starts_with("Skipping Bybit futures_leverages")
        })
        .collect();

    assert_eq!(
        logs,
        [
            (
                log::Level::Info,
                "Effective Bybit account margin mode: PORTFOLIO_MARGIN".to_owned()
            ),
            (
                log::Level::Warn,
                "Skipping Bybit futures_leverages in PORTFOLIO_MARGIN mode".to_owned()
            ),
        ],
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::mismatch(
    Some(BybitMarginMode::IsolatedMargin),
    None,
    &["set-margin-mode", "account-info"],
    "Bybit account margin mode REGULAR_MARGIN differs from configured mode ISOLATED_MARGIN",
)]
#[case::unavailable(
    None,
    Some((StatusCode::BAD_GATEWAY, json!({"retCode": 0, "retMsg": "OK", "result": {}}))),
    &["account-info"],
    "failed to read Bybit account margin mode",
)]
#[tokio::test]
async fn test_exec_client_connect_margin_mode_readback_failure(
    #[case] margin_mode: Option<BybitMarginMode>,
    #[case] account_info_response: Option<(StatusCode, Value)>,
    #[case] expected_requests: &[&str],
    #[case] expected_error: &str,
) {
    let _capture = client_logging::capture_logs().await;
    let (addr, state) = start_test_server().await.unwrap();
    *state.account_info_response.lock().await = account_info_response;

    let mut config = create_test_exec_config(addr);
    config.max_retries = 0;
    config.margin_mode = margin_mode;
    config.futures_leverages = Some([("ETHUSDT-LINEAR".to_owned(), 5)].into());
    config.position_mode =
        Some([("ETHUSDT-LINEAR".to_owned(), BybitPositionMode::BothSides)].into());
    let (mut client, _rx, cache) = create_test_execution_client_with_config(config);
    add_test_account_to_cache(&cache, AccountId::from("BYBIT-001"));

    let error = client.connect().await.unwrap_err();

    assert_eq!(error.to_string(), expected_error);
    assert!(!client.is_connected());
    assert!(!client.ws_private.is_active());
    assert!(!client.ws_trade.is_active());
    assert_eq!(state.wallet_balance_requests.load(Ordering::Relaxed), 0);
    assert_eq!(
        state.account_configuration_requests.lock().await.as_slice(),
        expected_requests,
    );
    assert!(
        client_logging::messages()
            .iter()
            .any(|(level, message)| *level == log::Level::Error && message == expected_error),
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_exec_client_demo_mode_skips_trade_ws() {
    let (addr, state) = start_test_server().await.unwrap();
    let trader_id = TraderId::from("TESTER-001");
    let account_id = AccountId::from("BYBIT-001");
    let client_id = *BYBIT_CLIENT_ID;

    let cache = Rc::new(RefCell::new(Cache::default()));
    add_test_account_to_cache(&cache, account_id);

    let core = ExecutionClientCore::new(
        trader_id,
        client_id,
        *BYBIT_VENUE,
        OmsType::Netting,
        account_id,
        AccountType::Margin,
        None,
        cache,
    );

    let config = BybitExecutionClientConfig {
        api_key: Some("test_api_key".into()),
        api_secret: Some("test_api_secret".into()),
        product_types: vec![BybitProductType::Linear],
        environment: BybitEnvironment::Demo,
        base_url_http: Some(format!("http://{addr}")),
        base_url_ws_private: Some(format!("ws://{addr}/v5/private")),
        base_url_ws_trade: Some(format!("ws://{addr}/v5/trade")),
        proxy_url: None,
        http_timeout_secs: 10,
        max_retries: 1,
        retry_delay_initial_ms: 100,
        retry_delay_max_ms: 1000,
        heartbeat_interval_secs: 5,
        recv_window_ms: 5000,
        account_id: None,
        use_spot_position_reports: false,
        auto_repay_spot_borrows: false,
        futures_leverages: None,
        position_mode: None,
        margin_mode: None,
        transport_backend: TransportBackend::default(),
        ..Default::default()
    };

    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    set_exec_event_sender(tx);

    let mut client = BybitExecutionClient::new(core, config).unwrap();
    client.connect().await.unwrap();

    // Wait for subscriptions to confirm connection phase is complete
    wait_until_async(
        || async { state.private_ws_connections.load(Ordering::Relaxed) >= 1 },
        Duration::from_secs(10),
    )
    .await;
    wait_until_async(
        || async { state.subscriptions.lock().await.len() >= 4 },
        Duration::from_secs(10),
    )
    .await;

    let private_count = state.private_ws_connections.load(Ordering::Relaxed);
    let trade_count = state.trade_ws_connections.load(Ordering::Relaxed);
    assert_eq!(private_count, 1, "Demo mode should connect to private WS");
    assert_eq!(trade_count, 0, "Demo mode should NOT connect to trade WS");

    assert!(client.is_connected());
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_exec_client_query_order() {
    use nautilus_common::messages::execution::QueryOrder;

    let (addr, _state) = start_test_server().await.unwrap();
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("BYBIT-001"));

    client.connect().await.unwrap();
    client.start().unwrap();

    wait_until_async(|| async { client.is_connected() }, Duration::from_secs(10)).await;

    // Drain connection events (account state, subscriptions)
    while tokio::time::timeout(Duration::from_millis(200), rx.recv())
        .await
        .is_ok()
    {}

    let cmd = QueryOrder::new(
        TraderId::from("TESTER-001"),
        Some(*BYBIT_CLIENT_ID),
        StrategyId::from("S-001"),
        InstrumentId::new(Symbol::from("ETHUSDT-LINEAR"), *BYBIT_VENUE),
        ClientOrderId::from("client-open-1"),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    );

    client.query_order(cmd).unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timed out waiting for query_order event")
        .expect("channel closed");

    match event {
        ExecutionEvent::Report(ExecutionReport::Order(report)) => {
            assert_eq!(
                report.client_order_id,
                Some(ClientOrderId::from("client-open-1")),
            );
        }
        other => panic!("Expected OrderStatusReport, was {other:?}"),
    }

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::derivatives_config_default(
    "ETHUSDT-LINEAR",
    Some(BybitOrderSmpType::CancelMaker),
    None,
    Some("CancelMaker")
)]
#[case::spot_param_overrides_config(
    "BTCUSDT-SPOT",
    Some(BybitOrderSmpType::CancelMaker),
    Some("CancelBoth"),
    Some("CancelBoth")
)]
#[case::spot_param_without_config("BTCUSDT-SPOT", None, Some("CancelTaker"), Some("CancelTaker"))]
#[case::unset_omits_field("ETHUSDT-LINEAR", None, None, None)]
#[tokio::test]
async fn test_exec_client_submit_order_sends_configured_smp_type(
    #[case] symbol: &str,
    #[case] configured: Option<BybitOrderSmpType>,
    #[case] param: Option<&str>,
    #[case] expected: Option<&str>,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let mut config = create_test_exec_config(addr);
    config.product_types = vec![BybitProductType::Linear, BybitProductType::Spot];
    config.smp_type = configured;

    let (mut client, mut rx, cache) = create_test_execution_client_with_config(config);
    add_test_account_to_cache(&cache, AccountId::from("BYBIT-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    wait_until_async(
        || async { state.subscriptions.lock().await.len() >= 4 },
        Duration::from_secs(10),
    )
    .await;
    drain_execution_events(&mut rx).await;

    let trader_id = TraderId::from("TESTER-001");
    let strategy_id = StrategyId::from("S-001");
    let client_id = *BYBIT_CLIENT_ID;
    let instrument_id = InstrumentId::new(Symbol::from(symbol), *BYBIT_VENUE);
    let client_order_id = ClientOrderId::from("test-smp-submit");
    let order = OrderAny::Market(MarketOrder::new(
        trader_id,
        strategy_id,
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Quantity::from("0.01"),
        TimeInForce::Gtc,
        UUID4::new(),
        UnixNanos::default(),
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
    ));
    let init = order.init_event().clone();
    cache
        .borrow_mut()
        .add_order(order, None, Some(client_id), false)
        .unwrap();

    let params = param.map(|value| Params::new([("smp_type".to_string(), json!(value))].into()));

    let command = SubmitOrder::new(
        trader_id,
        Some(client_id),
        strategy_id,
        instrument_id,
        client_order_id,
        init,
        None,
        None,
        params,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    client.submit_order(command).unwrap();

    wait_until_async(
        || async { state.trade_order_payloads.lock().await.len() == 1 },
        Duration::from_secs(5),
    )
    .await;

    let payloads = state.trade_order_payloads.lock().await;
    assert_eq!(payloads.len(), 1);
    assert_eq!(payloads[0]["op"].as_str(), Some("order.create"));

    let order_args = &payloads[0]["args"][0];

    assert_eq!(
        order_args.get("orderLinkId").and_then(Value::as_str),
        Some(client_order_id.as_str())
    );
    assert_eq!(order_args.get("smpType").and_then(Value::as_str), expected);
    assert!(order_args.get("orderFilter").is_none());

    drop(payloads);
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::stop_market(OrderType::StopMarket, "Market", "51000.25")]
#[case::stop_limit(OrderType::StopLimit, "Limit", "51000.25")]
#[case::market_if_touched(OrderType::MarketIfTouched, "Market", "49000.75")]
#[case::limit_if_touched(OrderType::LimitIfTouched, "Limit", "49000.75")]
#[tokio::test]
async fn test_exec_client_submit_spot_conditional_order(
    #[case] order_type: OrderType,
    #[case] wire_type: &str,
    #[case] trigger: &str,
    #[values(false, true)] demo: bool,
    #[values(false, true)] batch: bool,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let mut config = if demo {
        create_test_demo_exec_config(addr)
    } else {
        create_test_exec_config(addr)
    };

    config.product_types = vec![BybitProductType::Spot];
    let (mut client, _rx, cache) = create_test_execution_client_with_config(config);
    add_test_account_to_cache(&cache, AccountId::from("BYBIT-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let trader_id = TraderId::from("TESTER-001");
    let strategy_id = StrategyId::from("S-001");
    let client_id = *BYBIT_CLIENT_ID;
    let instrument_id = InstrumentId::from("BTCUSDT-SPOT.BYBIT");
    let cid = ClientOrderId::from("spot-stop");
    let order = OrderTestBuilder::new(order_type)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument_id)
        .client_order_id(cid)
        .quantity(Quantity::from("0.02"))
        .side(OrderSide::Buy)
        .price(Price::from("50000.50"))
        .trigger_price(Price::from(trigger))
        .trigger_type(TriggerType::LastPrice)
        .build();
    let init = order.init_event().clone();
    cache
        .borrow_mut()
        .add_order(order, None, Some(client_id), false)
        .unwrap();
    let ts = client.clock.get_time_ns();

    if batch {
        let list = OrderList::new(
            OrderListId::from("spot-stop-list"),
            instrument_id,
            strategy_id,
            vec![cid],
            ts,
        );

        let cmd = SubmitOrderList::new(
            trader_id,
            Some(client_id),
            strategy_id,
            list,
            vec![init],
            None,
            None,
            None,
            UUID4::new(),
            ts,
            None,
            None,
        );

        client.submit_order_list(cmd).unwrap();
    } else {
        let cmd = SubmitOrder::new(
            trader_id,
            Some(client_id),
            strategy_id,
            instrument_id,
            cid,
            init,
            None,
            None,
            None,
            UUID4::new(),
            ts,
            None,
            None,
        );

        client.submit_order(cmd).unwrap();
    }

    let requests = if demo {
        &state.place_order_payloads
    } else {
        &state.trade_order_payloads
    };

    wait_until_async(
        || async { !requests.lock().await.is_empty() },
        Duration::from_secs(5),
    )
    .await;
    let requests = requests.lock().await;
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    let args = if demo { request } else { &request["args"][0] };
    assert_eq!(args["category"], "spot");

    let payload = if batch && !demo {
        assert_eq!(request["op"], "order.create-batch");
        assert_eq!(args["request"].as_array().unwrap().len(), 1);
        &args["request"][0]
    } else {
        if !demo {
            assert_eq!(request["op"], "order.create");
        }

        args
    };

    assert_eq!(payload["symbol"], "BTCUSDT");
    assert_eq!(payload["orderLinkId"], cid.as_str());
    assert_eq!(payload["orderType"], wire_type);
    assert_eq!(payload["side"], "Buy");
    assert_eq!(payload["qty"], "0.02");
    assert_eq!(payload["triggerPrice"], trigger);
    assert_eq!(payload["orderFilter"], "StopOrder");
    assert!(payload.get("triggerBy").is_none());
    assert!(payload.get("triggerDirection").is_none());

    if wire_type == "Limit" {
        assert_eq!(payload["price"], "50000.50");
        assert!(payload.get("marketUnit").is_none());
    } else {
        assert_eq!(payload["marketUnit"], "baseCoin");
        assert!(payload.get("price").is_none());
    }

    drop(requests);
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::ws_single(false, false, "4.79", None, true)]
#[case::ws_single_off_grid(false, false, "5.01", None, false)]
#[case::ws_batch(false, true, "4.79", None, true)]
#[case::ws_batch_off_grid(false, true, "5.01", None, false)]
#[case::ws_iv_batch(false, true, "5.01", Some("0.5"), true)]
#[case::demo_single(true, false, "4.79", None, true)]
#[case::demo_batch(true, true, "4.79", None, true)]
#[case::demo_batch_off_grid(true, true, "5.01", None, false)]
#[tokio::test]
async fn test_exec_client_option_submit_uses_price_steps(
    #[case] demo: bool,
    #[case] batch: bool,
    #[case] price: &str,
    #[case] order_iv: Option<&str>,
    #[case] sent: bool,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let mut config = if demo {
        create_test_demo_exec_config(addr)
    } else {
        create_test_exec_config(addr)
    };

    config.product_types = vec![BybitProductType::Option];
    let (mut client, mut rx, cache) = create_test_execution_client_with_config(config);
    add_test_account_to_cache(&cache, AccountId::from("BYBIT-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let ts = client.clock.get_time_ns();
    let instrument = eth_option_instrument(ts);
    let instrument_id = instrument.id();
    let symbol = instrument.raw_symbol();
    client.on_instrument(instrument);
    let trader_id = TraderId::from("TESTER-001");
    let strategy_id = StrategyId::from("S-001");
    let client_id = *BYBIT_CLIENT_ID;
    let client_order_id = ClientOrderId::from("option-price-test");
    let order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .quantity(Quantity::from("0.5"))
        .price(Price::from(price))
        .build();
    let init = order.init_event().clone();
    cache
        .borrow_mut()
        .add_order(order, None, Some(client_id), false)
        .unwrap();
    let params = order_iv.map(|iv| Params::new([("order_iv".to_string(), json!(iv))].into()));

    if batch {
        let list = OrderList::new(
            OrderListId::from("option-price-list"),
            instrument_id,
            strategy_id,
            vec![client_order_id],
            ts,
        );

        let cmd = SubmitOrderList::new(
            trader_id,
            Some(client_id),
            strategy_id,
            list,
            vec![init],
            None,
            None,
            params,
            UUID4::new(),
            ts,
            None,
            None,
        );

        client.submit_order_list(cmd).unwrap();
    } else {
        let cmd = SubmitOrder::new(
            trader_id,
            Some(client_id),
            strategy_id,
            instrument_id,
            client_order_id,
            init,
            None,
            None,
            params,
            UUID4::new(),
            ts,
            None,
            None,
        );

        client.submit_order(cmd).unwrap();
    }

    let outcome = std::iter::from_fn(|| rx.try_recv().ok())
        .find_map(|event| match event {
            ExecutionEvent::Order(
                event @ (OrderEventAny::Submitted(_) | OrderEventAny::Denied(_)),
            ) if event.client_order_id() == client_order_id => Some(event),
            _ => None,
        })
        .expect("expected a submission outcome");

    if sent {
        assert!(matches!(outcome, OrderEventAny::Submitted(_)));

        let requests = if demo {
            &state.place_order_payloads
        } else {
            &state.trade_order_payloads
        };

        wait_until_async(
            || async { requests.lock().await.len() == 1 },
            Duration::from_secs(5),
        )
        .await;

        let request = requests.lock().await[0].clone();

        let payload = if demo {
            assert_eq!(request["category"], "option");
            &request
        } else {
            ws_option_order_entry(&request, batch, ["order.create", "order.create-batch"])
        };

        assert_eq!(payload["symbol"], symbol.as_str());
        assert_eq!(payload["orderLinkId"], client_order_id.as_str());
        assert_eq!(payload["qty"], "0.5");
        assert_eq!(payload["price"], price);
        assert_eq!(payload.get("orderIv").and_then(Value::as_str), order_iv);
    } else {
        let OrderEventAny::Denied(denied) = outcome else {
            panic!("expected local price denial, found {outcome:?}");
        };

        assert!(
            denied
                .reason
                .contains("Bybit option price 5.01 must be a multiple of tick size 0.1")
        );
        assert!(state.place_order_payloads.lock().await.is_empty());
        assert!(state.trade_order_payloads.lock().await.is_empty());
    }

    client.disconnect().await.unwrap();
}

fn ws_option_order_entry<'a>(payload: &'a Value, batch: bool, operations: [&str; 2]) -> &'a Value {
    let args = &payload["args"][0];
    assert_eq!(args["category"], "option");

    if batch {
        assert_eq!(payload["op"], operations[1]);
        let orders = args["request"].as_array().unwrap();
        assert_eq!(orders.len(), 1);
        return &orders[0];
    }

    assert_eq!(payload["op"], operations[0]);
    args
}

#[rstest]
#[tokio::test]
async fn test_exec_client_trade_rate_limit_emits_no_terminal_rejection() {
    let _capture = client_logging::capture_logs().await;
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("BYBIT-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    wait_until_async(
        || async { state.subscriptions.lock().await.len() >= 4 },
        Duration::from_secs(10),
    )
    .await;
    drain_execution_events(&mut rx).await;
    state.trade_order_ret_code.store(10006, Ordering::Relaxed);

    let trader_id = TraderId::from("TESTER-001");
    let strategy_id = StrategyId::from("S-001");
    let client_id = *BYBIT_CLIENT_ID;
    let instrument_id = InstrumentId::new(Symbol::from("ETHUSDT-LINEAR"), *BYBIT_VENUE);
    let client_order_id = ClientOrderId::from("test-ws-rate-limit-reject");
    let order = OrderAny::Market(MarketOrder::new(
        trader_id,
        strategy_id,
        instrument_id,
        client_order_id,
        OrderSide::Buy,
        Quantity::from("0.01"),
        TimeInForce::Gtc,
        UUID4::new(),
        UnixNanos::default(),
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
    ));
    let init = order.init_event().clone();
    cache
        .borrow_mut()
        .add_order(order, None, Some(client_id), false)
        .unwrap();
    let command = SubmitOrder::new(
        trader_id,
        Some(client_id),
        strategy_id,
        instrument_id,
        client_order_id,
        init,
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    client.submit_order(command).unwrap();

    let submitted = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timed out waiting for OrderSubmitted")
        .expect("channel closed");
    assert!(
        matches!(submitted, ExecutionEvent::Order(OrderEventAny::Submitted(ref event))
            if event.client_order_id == client_order_id),
        "Expected OrderSubmitted for {client_order_id}, was {submitted:?}",
    );
    wait_until_async(
        || async {
            client_logging::messages().iter().any(|(_, message)| {
                message.contains("Ambiguous order response failure") && message.contains("10006")
            })
        },
        Duration::from_secs(5),
    )
    .await;

    assert_eq!(state.trade_order_requests.load(Ordering::Relaxed), 1);
    assert!(state.trade_order_req_id_present.load(Ordering::Relaxed));

    let reject_window = tokio::time::sleep(Duration::from_millis(200));
    tokio::pin!(reject_window);

    loop {
        tokio::select! {
            () = &mut reject_window => break,
            event = rx.recv() => {
                let event = event.expect("channel closed");
                assert!(
                    !matches!(
                        event,
                        ExecutionEvent::Order(
                            OrderEventAny::Rejected(_)
                                | OrderEventAny::CancelRejected(_)
                                | OrderEventAny::ModifyRejected(_)
                        )
                    ),
                    "Rate-limit response must not emit a terminal rejection: {event:?}",
                );
            }
        }
    }

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_query_account_does_not_block_within_runtime() {
    use nautilus_common::messages::execution::QueryAccount;

    let (addr, _state) = start_test_server().await.unwrap();
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("BYBIT-001"));

    client.connect().await.unwrap();
    client.start().unwrap();

    wait_until_async(|| async { client.is_connected() }, Duration::from_secs(10)).await;

    // Drain connection events (account state, subscriptions)
    while tokio::time::timeout(Duration::from_millis(200), rx.recv())
        .await
        .is_ok()
    {}

    let cmd = QueryAccount::new(
        TraderId::from("TESTER-001"),
        Some(*BYBIT_CLIENT_ID),
        AccountId::from("BYBIT-001"),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    );

    client.query_account(cmd).unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timed out waiting for query_account event")
        .expect("channel closed");

    assert!(
        matches!(event, ExecutionEvent::Account(_)),
        "Expected ExecutionEvent::Account, was {event:?}"
    );

    client.disconnect().await.unwrap();
}

fn margin_query_account(params: Params) -> QueryAccount {
    QueryAccount::new(
        TraderId::from("TESTER-001"),
        Some(*BYBIT_CLIENT_ID),
        AccountId::from("BYBIT-001"),
        UUID4::new(),
        UnixNanos::default(),
        Some(params),
        None, // correlation_id
        None, // causation_id
    )
}

fn margin_params(entries: &[(&str, Value)]) -> Params {
    Params::new(
        entries
            .iter()
            .map(|(key, value)| (key.to_string(), value.clone()))
            .collect(),
    )
}

fn as_margin_data(event: &ExecutionEvent) -> &CustomData {
    let ExecutionEvent::Data(data) = event else {
        panic!("Expected ExecutionEvent::Data, was {event:?}");
    };

    data
}

async fn start_connected_client() -> (
    BybitExecutionClient,
    tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    TestServerState,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("BYBIT-001"));

    client.connect().await.unwrap();
    client.start().unwrap();
    wait_until_async(|| async { client.is_connected() }, Duration::from_secs(10)).await;

    (client, rx, state)
}

#[rstest]
#[case::string_amount(json!("1.500"), "1.500")]
#[case::number_amount(json!(1500), "1500")]
#[tokio::test]
async fn test_query_account_borrow_action_borrows_and_publishes_result(
    #[case] amount: Value,
    #[case] expected_qty: &str,
) {
    let (mut client, mut rx, state) = start_connected_client().await;

    // Drain connection events (account state, subscriptions)
    while tokio::time::timeout(Duration::from_millis(200), rx.recv())
        .await
        .is_ok()
    {}

    let params = margin_params(&[
        ("action", json!("BORROW")),
        ("coin", json!("ETH")),
        ("amount", amount),
    ]);
    client.query_account(margin_query_account(params)).unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timed out waiting for borrow result")
        .expect("channel closed");

    let data = as_margin_data(&event);
    assert_eq!(data.data_type.topic(), "BybitMarginBorrowResult");
    let result = data
        .data
        .as_any()
        .downcast_ref::<BybitMarginBorrowResult>()
        .expect("borrow result payload");
    assert_eq!(result.coin, "ETH");
    assert_eq!(result.amount, expected_qty);
    assert!(result.success, "borrow failed: {}", result.message);
    assert_eq!(result.message, "");

    let bodies = state.borrow_bodies.lock().await;
    assert_eq!(bodies.len(), 1, "expected exactly one borrow request");
    assert_eq!(bodies[0]["coin"], json!("ETH"));
    assert_eq!(bodies[0]["amount"], json!(expected_qty));

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_query_account_borrow_action_without_amount_publishes_failed_result() {
    let (mut client, mut rx, state) = start_connected_client().await;

    while tokio::time::timeout(Duration::from_millis(200), rx.recv())
        .await
        .is_ok()
    {}

    let params = margin_params(&[("action", json!("BORROW")), ("coin", json!("ETH"))]);
    client.query_account(margin_query_account(params)).unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timed out waiting for borrow result")
        .expect("channel closed");

    let data = as_margin_data(&event);
    let result = data
        .data
        .as_any()
        .downcast_ref::<BybitMarginBorrowResult>()
        .expect("borrow result payload");
    assert_eq!(result.coin, "ETH");
    assert!(!result.success);
    assert!(
        result.message.contains("'amount'"),
        "was: {}",
        result.message
    );

    assert!(
        state.borrow_bodies.lock().await.is_empty(),
        "a borrow without an amount must not reach the venue",
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::zero(json!(0))]
#[case::negative(json!("-5"))]
#[case::not_a_number(json!("abc"))]
#[case::not_a_numeric_type(json!(true))]
#[tokio::test]
async fn test_query_account_borrow_action_rejects_invalid_amount(#[case] amount: Value) {
    let (mut client, mut rx, state) = start_connected_client().await;

    while tokio::time::timeout(Duration::from_millis(200), rx.recv())
        .await
        .is_ok()
    {}

    let params = margin_params(&[
        ("action", json!("BORROW")),
        ("coin", json!("ETH")),
        ("amount", amount),
    ]);
    client.query_account(margin_query_account(params)).unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timed out waiting for borrow result")
        .expect("channel closed");

    let data = as_margin_data(&event);
    let result = data
        .data
        .as_any()
        .downcast_ref::<BybitMarginBorrowResult>()
        .expect("borrow result payload");
    assert_eq!(result.coin, "ETH");
    assert!(!result.success);
    assert!(
        result.message.contains("'amount'"),
        "was: {}",
        result.message
    );

    assert!(
        state.borrow_bodies.lock().await.is_empty(),
        "a borrow with an invalid amount must not reach the venue",
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_query_account_borrow_action_without_coin_publishes_no_result() {
    let (mut client, mut rx, state) = start_connected_client().await;

    while tokio::time::timeout(Duration::from_millis(200), rx.recv())
        .await
        .is_ok()
    {}

    let params = margin_params(&[("action", json!("BORROW")), ("amount", json!("1.5"))]);
    client.query_account(margin_query_account(params)).unwrap();

    let received = tokio::time::timeout(Duration::from_millis(300), rx.recv()).await;
    assert!(
        received.is_err(),
        "a borrow without a coin must not publish a result, was {received:?}",
    );

    assert!(
        state.borrow_bodies.lock().await.is_empty(),
        "a borrow without a coin must not reach the venue",
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::explicit_amount_su(Some("0.500"), json!("0.500"), "SU")]
#[case::repay_all_processing(None, Value::Null, "P")]
#[tokio::test]
async fn test_query_account_repay_action_uses_no_convert_repay(
    #[case] amount: Option<&str>,
    #[case] expected_body_amount: Value,
    #[case] result_status: &'static str,
) {
    static CLOCK: LazyLock<AtomicTime> =
        LazyLock::new(|| AtomicTime::new(false, UnixNanos::new(1_704_067_200_000_000_000)));
    let (mut client, mut rx, state) = start_connected_client().await;

    // Keep repayment outside the hourly blackout without waiting for wall-clock time
    client.clock = &CLOCK;

    *state.no_convert_result_status.lock().await = result_status;

    while tokio::time::timeout(Duration::from_millis(200), rx.recv())
        .await
        .is_ok()
    {}

    let mut entries = vec![("action", json!("REPAY")), ("coin", json!("ETH"))];
    if let Some(amount) = amount {
        entries.push(("amount", json!(amount)));
    }

    let params = margin_params(&entries);
    client.query_account(margin_query_account(params)).unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timed out waiting for repay result")
        .expect("channel closed");

    let data = as_margin_data(&event);
    assert_eq!(data.data_type.topic(), "BybitMarginRepayResult");
    let result = data
        .data
        .as_any()
        .downcast_ref::<BybitMarginRepayResult>()
        .expect("repay result payload");
    assert_eq!(result.coin, "ETH");
    assert!(result.success, "repay failed: {}", result.message);
    assert_eq!(result.result_status, result_status);
    assert_eq!(result.amount.as_deref(), amount);
    assert_eq!(result.message, "");
    assert_eq!(result.ts_event, CLOCK.get_time_ns());
    assert_eq!(result.ts_init, CLOCK.get_time_ns());

    let bodies = state.no_convert_repay_bodies.lock().await;
    assert_eq!(bodies.len(), 1, "expected exactly one no-convert repay");
    assert_eq!(bodies[0]["coin"], json!("ETH"));
    assert_eq!(bodies[0]["amount"], expected_body_amount);
    drop(bodies);

    assert_eq!(
        state.repay_requests.load(Ordering::Relaxed),
        0,
        "manual repay must not use the converting repay endpoint",
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_query_account_get_borrow_amount_publishes_status_result() {
    let (mut client, mut rx, _state) = start_connected_client().await;

    while tokio::time::timeout(Duration::from_millis(200), rx.recv())
        .await
        .is_ok()
    {}

    // The wallet balance fixture carries spotBorrow=0.06142 for ETH.
    let params = margin_params(&[
        ("action", json!("GET_BORROW_AMOUNT")),
        ("coin", json!("ETH")),
    ]);
    client.query_account(margin_query_account(params)).unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timed out waiting for borrow amount result")
        .expect("channel closed");

    let data = as_margin_data(&event);
    assert_eq!(data.data_type.topic(), "BybitMarginStatusResult");
    let result = data
        .data
        .as_any()
        .downcast_ref::<BybitMarginStatusResult>()
        .expect("status result payload");
    assert_eq!(result.coin, "ETH");
    assert_eq!(result.borrow_amount, "0.06142");

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_query_account_unknown_action_refreshes_account_state() {
    let (mut client, mut rx, _addr) = start_connected_client().await;

    while tokio::time::timeout(Duration::from_millis(200), rx.recv())
        .await
        .is_ok()
    {}

    let params = margin_params(&[("action", json!("LEND")), ("coin", json!("ETH"))]);
    client.query_account(margin_query_account(params)).unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timed out waiting for account state")
        .expect("channel closed");

    assert!(
        matches!(event, ExecutionEvent::Account(_)),
        "Expected ExecutionEvent::Account, was {event:?}",
    );

    client.disconnect().await.unwrap();
}

#[tokio::test]
async fn test_submit_order_list_correlates_rejection_in_split_rebate_batch() {
    use nautilus_common::messages::execution::SubmitOrderList;
    use nautilus_model::orders::OrderList;

    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    let mut fees = load_test_data("http_get_fee_rate.json");
    fees["result"]["list"][0]["makerFeeRate"] = json!("-0.0001");
    state
        .fee_rate_responses
        .lock()
        .await
        .insert("linear".to_string(), fees);
    state.create_batch_results.lock().await.extend([
        json!([{"code":0,"msg":"OK"}]),
        json!([{"code":0,"msg":"OK"},{"code":110_017,"msg":"Reduce-only rule not satisfied"}]),
    ]);
    add_test_account_to_cache(&cache, AccountId::from("BYBIT-001"));
    client.connect().await.unwrap();
    client.start().unwrap();
    let instrument = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
    let ids = ["limit", "market-first", "market-rejected"].map(ClientOrderId::from);
    let strategy = StrategyId::from("S-001");
    let mut inits = Vec::new();

    for (id, order_type) in
        ids.into_iter()
            .zip([OrderType::Limit, OrderType::Market, OrderType::Market])
    {
        let mut builder = OrderTestBuilder::new(order_type);
        builder
            .instrument_id(instrument)
            .client_order_id(id)
            .strategy_id(strategy)
            .quantity(Quantity::from("0.01"))
            .side(OrderSide::Buy);

        if order_type == OrderType::Limit {
            builder.price(Price::from("50000"));
        }

        let order = builder.build();
        inits.push(order.init_event().clone());
        cache
            .borrow_mut()
            .add_order(order, None, Some(*BYBIT_CLIENT_ID), false)
            .unwrap();
    }

    let list = OrderList::new(
        OrderListId::from("split-fees"),
        instrument,
        strategy,
        ids.to_vec(),
        UnixNanos::default(),
    );

    client
        .submit_order_list(SubmitOrderList::new(
            TraderId::from("TESTER-001"),
            Some(*BYBIT_CLIENT_ID),
            strategy,
            list,
            inits,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();

    let rejection = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let ExecutionEvent::Order(OrderEventAny::Rejected(event)) = rx.recv().await.unwrap()
            {
                break event;
            }
        }
    })
    .await
    .unwrap();

    assert_eq!(rejection.client_order_id, ids[2]);
    assert_eq!(rejection.reason.as_str(), "Reduce-only rule not satisfied");
    let payloads = state.trade_order_payloads.lock().await;
    assert_eq!(payloads.len(), 2);
    assert!(payloads[0]["header"].get("Referer").is_none());
    assert_eq!(payloads[1]["header"]["Referer"], "Qy000878");
    drop(payloads);
    assert!(client.dispatch_state.order_identities.contains_key(&ids[0]));
    assert!(client.dispatch_state.order_identities.contains_key(&ids[1]));
    assert!(!client.dispatch_state.order_identities.contains_key(&ids[2]));
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_exec_client_submit_order_list_demo() {
    use nautilus_common::messages::execution::SubmitOrderList;
    use nautilus_model::orders::OrderList;

    let (addr, state) = start_test_server().await.unwrap();
    let trader_id = TraderId::from("TESTER-001");
    let account_id = AccountId::from("BYBIT-001");
    let client_id = *BYBIT_CLIENT_ID;
    let strategy_id = StrategyId::from("S-001");
    let instrument_id = InstrumentId::new(Symbol::from("ETHUSDT-LINEAR"), *BYBIT_VENUE);

    let cache = Rc::new(RefCell::new(Cache::default()));
    add_test_account_to_cache(&cache, account_id);

    let core = ExecutionClientCore::new(
        trader_id,
        client_id,
        *BYBIT_VENUE,
        OmsType::Netting,
        account_id,
        AccountType::Margin,
        None,
        cache.clone(),
    );

    let config = BybitExecutionClientConfig {
        api_key: Some("test_api_key".into()),
        api_secret: Some("test_api_secret".into()),
        product_types: vec![BybitProductType::Linear],
        environment: BybitEnvironment::Demo,
        base_url_http: Some(format!("http://{addr}")),
        base_url_ws_private: Some(format!("ws://{addr}/v5/private")),
        base_url_ws_trade: Some(format!("ws://{addr}/v5/trade")),
        proxy_url: None,
        http_timeout_secs: 10,
        max_retries: 1,
        retry_delay_initial_ms: 100,
        retry_delay_max_ms: 1000,
        heartbeat_interval_secs: 5,
        recv_window_ms: 5000,
        account_id: None,
        use_spot_position_reports: false,
        auto_repay_spot_borrows: false,
        futures_leverages: None,
        position_mode: None,
        margin_mode: None,
        transport_backend: TransportBackend::default(),
        ..Default::default()
    };

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_exec_event_sender(tx);

    let mut client = BybitExecutionClient::new(core, config).unwrap();
    client.connect().await.unwrap();
    client.start().unwrap();

    wait_until_async(
        || async { state.subscriptions.lock().await.len() >= 4 },
        Duration::from_secs(10),
    )
    .await;

    // Drain connection events (account state, subscriptions)
    while tokio::time::timeout(Duration::from_millis(200), rx.recv())
        .await
        .is_ok()
    {}

    let cid1 = ClientOrderId::from("test-list-order-1");
    let cid2 = ClientOrderId::from("test-list-order-2");

    let order1 = OrderAny::Market(MarketOrder::new(
        trader_id,
        strategy_id,
        instrument_id,
        cid1,
        OrderSide::Buy,
        Quantity::from("0.01"),
        TimeInForce::Gtc,
        UUID4::new(),
        UnixNanos::default(),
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
    ));
    let order2 = OrderAny::Market(MarketOrder::new(
        trader_id,
        strategy_id,
        instrument_id,
        cid2,
        OrderSide::Sell,
        Quantity::from("0.01"),
        TimeInForce::Gtc,
        UUID4::new(),
        UnixNanos::default(),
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
    ));

    let init1 = order1.init_event().clone();
    let init2 = order2.init_event().clone();

    cache
        .borrow_mut()
        .add_order(order1, None, Some(client_id), false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(order2, None, Some(client_id), false)
        .unwrap();

    let order_list = OrderList::new(
        OrderListId::from("test-list-1"),
        instrument_id,
        strategy_id,
        vec![cid1, cid2],
        UnixNanos::default(),
    );

    let cmd = SubmitOrderList::new(
        trader_id,
        Some(client_id),
        strategy_id,
        order_list,
        vec![init1, init2],
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None, // correlation_id
        None, // causation_id
    );

    client.submit_order_list(cmd).unwrap();

    let mut submitted_count = 0;

    for _ in 0..2 {
        let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("timed out waiting for OrderSubmitted")
            .expect("channel closed");

        if let ExecutionEvent::Order(ref order_event) = event
            && order_event.to_string().contains("OrderSubmitted")
        {
            submitted_count += 1;
        }
    }

    assert_eq!(submitted_count, 2, "Expected 2 OrderSubmitted events");

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_exec_client_spot_cancel_payload(
    #[values(false, true)] batch: bool,
    #[values(false, true)] link_only: bool,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let mut config = create_test_exec_config(addr);
    config.product_types = vec![BybitProductType::Spot];
    let (mut client, _rx, cache) = create_test_execution_client_with_config(config);
    add_test_account_to_cache(&cache, AccountId::from("BYBIT-001"));
    client.start().unwrap();
    client.connect().await.unwrap();

    let trader_id = TraderId::from("TESTER-001");
    let strategy_id = StrategyId::from("S-001");
    let instrument_id = InstrumentId::from("BTCUSDT-SPOT.BYBIT");
    let venue_order_id = (!link_only).then(|| VenueOrderId::from("spot-venue"));

    let cancel = CancelOrder::new(
        trader_id,
        Some(*BYBIT_CLIENT_ID),
        strategy_id,
        instrument_id,
        ClientOrderId::from("spot-stop"),
        venue_order_id,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    if batch {
        client
            .batch_cancel_orders(BatchCancelOrders::new(
                trader_id,
                Some(*BYBIT_CLIENT_ID),
                strategy_id,
                instrument_id,
                vec![cancel],
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap();
    } else {
        client.cancel_order(cancel).unwrap();
    }

    wait_until_async(
        || async { !state.trade_order_payloads.lock().await.is_empty() },
        Duration::from_secs(5),
    )
    .await;
    let requests = state.trade_order_payloads.lock().await;
    let mut entry = json!({"symbol":"BTCUSDT", "orderLinkId":"spot-stop"});
    if !link_only {
        entry["orderId"] = json!("spot-venue");
    }

    assert_eq!(requests.len(), 1);

    if batch {
        assert_eq!(requests[0]["op"], "order.cancel-batch");
        assert_eq!(
            requests[0]["args"],
            json!([{"category":"spot", "request":[entry]}])
        );
    } else {
        entry["category"] = json!("spot");
        assert_eq!(requests[0]["op"], "order.cancel");
        assert_eq!(requests[0]["args"], json!([entry]));
    }

    drop(requests);
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_exec_client_demo_cancel_confirms_without_order_stream(
    #[values(false, true)] batch: bool,
    #[values(false, true)] partial_fill: bool,
) {
    let _capture = client_logging::capture_logs().await;
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, mut rx, cache) = create_test_demo_execution_client(addr);
    let account_id = AccountId::from("BYBIT-001");
    add_test_account_to_cache(&cache, account_id);
    client.connect().await.unwrap();
    client.start().unwrap();
    drain_execution_events(&mut rx).await;

    let instrument_id = InstrumentId::from("ETHUSDT-LINEAR.BYBIT");

    let count = if batch { 2 } else { 1 };
    let mut cancels = Vec::new();

    for index in 1..=count {
        let client_order_id = ClientOrderId::from(format!("client-cancel-{index}"));
        let venue_order_id = VenueOrderId::from(format!("venue-cancel-{index}"));
        let strategy_id = StrategyId::from(format!("S-{index}"));
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument_id)
            .client_order_id(client_order_id)
            .strategy_id(strategy_id)
            .quantity(Quantity::from("0.01"))
            .price(Price::from("3930.41"))
            .build();
        let accepted = TestOrderEventStubs::accepted(&order, account_id, venue_order_id);
        let pending = OrderPendingCancelSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(strategy_id)
            .instrument_id(instrument_id)
            .client_order_id(client_order_id)
            .account_id(account_id)
            .venue_order_id(venue_order_id)
            .build();
        cache
            .borrow_mut()
            .add_order(order, None, Some(*BYBIT_CLIENT_ID), false)
            .unwrap();
        cache.borrow_mut().update_order(&accepted).unwrap();
        cache
            .borrow_mut()
            .update_order(&OrderEventAny::PendingCancel(pending))
            .unwrap();

        let empty = load_test_data("http_get_orders_history_empty.json");
        let mut open = load_test_data("http_get_orders_realtime.json");
        open["result"]["list"].as_array_mut().unwrap().truncate(1);
        let entry = &mut open["result"]["list"][0];
        entry["orderId"] = json!(venue_order_id.to_string());
        entry["orderLinkId"] = json!("");
        let mut canceled = open.clone();
        canceled["result"]["list"][0]["orderStatus"] = json!("Cancelled");
        canceled["result"]["list"][0]["updatedTime"] = json!("1761355906606");
        if partial_fill {
            canceled["result"]["list"][0]["orderStatus"] = json!("PartiallyFilledCanceled");
            canceled["result"]["list"][0]["cumExecQty"] = json!("0.003");
            canceled["result"]["list"][0]["avgPrice"] = json!("3930.41");
        }

        state.order_query_responses.lock().await.insert(
            venue_order_id.to_string(),
            VecDeque::from([empty.clone(), empty, open, canceled]),
        );
        cancels.push(CancelOrder::new(
            TraderId::from("TESTER-001"),
            Some(*BYBIT_CLIENT_ID),
            strategy_id,
            instrument_id,
            client_order_id,
            Some(venue_order_id),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ));
    }

    let history_before = state.orders_history_requests.load(Ordering::Relaxed);

    if batch {
        client
            .batch_cancel_orders(BatchCancelOrders::new(
                TraderId::from("TESTER-001"),
                Some(*BYBIT_CLIENT_ID),
                StrategyId::from("S-1"),
                instrument_id,
                cancels.clone(),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap();
    } else {
        client.cancel_order(cancels[0].clone()).unwrap();
    }

    let mut canceled = Vec::new();

    for _ in 0..count {
        let event = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("timed out waiting for OrderCanceled")
            .expect("channel closed");

        match event {
            ExecutionEvent::Order(OrderEventAny::Canceled(event)) => canceled.push(event),
            event => panic!("expected OrderCanceled, was {event:?}"),
        }
    }

    canceled.sort_by_key(|event| event.client_order_id);
    let trade_id = TradeId::from("native-partial");

    for (event, cmd) in canceled.iter().zip(&cancels) {
        let expected = OrderCanceled::new(
            cmd.trader_id,
            cmd.strategy_id,
            instrument_id,
            cmd.client_order_id,
            event.event_id,
            UnixNanos::from(1_761_355_906_606_000_000),
            event.ts_init,
            false,
            cmd.venue_order_id,
            Some(account_id),
            None,
            None,
        );
        assert_eq!(*event, expected);
        cache
            .borrow_mut()
            .update_order(&OrderEventAny::Canceled(*event))
            .unwrap();

        if partial_fill {
            let order = cache.borrow().order(&cmd.client_order_id).unwrap().clone();
            let mut instrument = crypto_perpetual_ethusdt();
            instrument.id = instrument_id;
            let filled = TestOrderEventStubs::filled(
                &order,
                &instrument.into(),
                Some(trade_id),
                None,
                Some(Price::from("3930.41")),
                Some(Quantity::from("0.003")),
                None,
                None,
                None,
                Some(account_id),
            );
            cache.borrow_mut().update_order(&filled).unwrap();
        }

        let cache = cache.borrow();
        let order = cache.order(&cmd.client_order_id).unwrap();
        assert_eq!(order.status(), OrderStatus::Canceled);
        assert_eq!(
            order.filled_qty(),
            Quantity::from(if partial_fill { "0.003" } else { "0.000" })
        );
        assert_eq!(
            order.trade_ids(),
            if partial_fill {
                vec![&trade_id]
            } else {
                vec![]
            }
        );
    }

    assert_eq!(state.cancel_order_requests.load(Ordering::Relaxed), count);
    assert_eq!(
        state.orders_history_requests.load(Ordering::Relaxed) - history_before,
        count * 2
    );
    assert!(rx.try_recv().is_err());
    assert!(
        !client_logging::messages()
            .iter()
            .any(|(_, message)| message.contains("Ambiguous HTTP cancel failure"))
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::missing(true)]
#[case::open(false)]
#[tokio::test]
async fn test_http_cancel_confirmation_timeout(#[case] missing: bool) {
    let (addr, state) = start_test_server().await.unwrap();
    state
        .empty_orders_realtime
        .store(missing, Ordering::Relaxed);
    let client = BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(format!("http://{addr}")),
        1,
        0,
        10,
        100,
        5000,
        None,
    )
    .unwrap();
    let instrument_id = InstrumentId::from("ETHUSDT-LINEAR.BYBIT");
    let mut instrument = crypto_perpetual_ethusdt();
    instrument.id = instrument_id;
    client.cache_instrument(instrument.into());
    let result = tokio::time::timeout(
        Duration::from_secs(3),
        client.cancel_order(
            AccountId::from("BYBIT-001"),
            BybitProductType::Linear,
            instrument_id,
            Some(ClientOrderId::from("client-open-1")),
            Some(VenueOrderId::from("open-order-1")),
        ),
    )
    .await
    .expect("cancel confirmation must remain bounded");
    let error = result.unwrap_err();

    let Some(BybitCancelOrderError::PostCancelLookup { source }) = error.downcast_ref() else {
        panic!("expected PostCancelLookup, was {error:?}");
    };

    assert_eq!(
        source.to_string(),
        "timed out confirming Bybit order cancellation"
    );
    assert_eq!(state.cancel_order_requests.load(Ordering::Relaxed), 1);
    assert!(state.orders_realtime_requests.load(Ordering::Relaxed) > 1);
}

#[rstest]
#[tokio::test]
async fn test_exec_client_demo_cancel_filled_confirmation_emits_no_event() {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, mut rx, cache) = create_test_demo_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("BYBIT-001"));
    client.connect().await.unwrap();
    client.start().unwrap();
    drain_execution_events(&mut rx).await;
    let mut response = load_test_data("http_get_orders_realtime.json");
    response["result"]["list"]
        .as_array_mut()
        .unwrap()
        .truncate(1);
    let order = &mut response["result"]["list"][0];
    order["orderStatus"] = json!("Filled");
    order["cumExecQty"] = json!("0.010");
    order["avgPrice"] = json!("3930.41");
    order["leavesQty"] = json!("0");
    state
        .order_query_responses
        .lock()
        .await
        .insert("open-order-1".to_string(), VecDeque::from([response]));
    let before = state.orders_realtime_requests.load(Ordering::Relaxed);
    client
        .cancel_order(CancelOrder::new(
            TraderId::from("TESTER-001"),
            Some(*BYBIT_CLIENT_ID),
            StrategyId::from("S-001"),
            InstrumentId::from("ETHUSDT-LINEAR.BYBIT"),
            ClientOrderId::from("client-open-1"),
            Some(VenueOrderId::from("open-order-1")),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();
    wait_until_async(
        || async { state.orders_realtime_requests.load(Ordering::Relaxed) > before },
        Duration::from_secs(3),
    )
    .await;
    let event = tokio::time::timeout(Duration::from_millis(300), rx.recv()).await;
    assert!(
        event.is_err(),
        "filled confirmation must not emit an inferred event: {event:?}"
    );
    assert_eq!(state.cancel_order_requests.load(Ordering::Relaxed), 1);
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
#[allow(clippy::unreadable_literal, reason = "Bybit error codes")]
async fn test_exec_client_demo_batch_cancel_failure_preserves_owning_strategies() {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, mut rx, cache) = create_test_demo_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("BYBIT-001"));
    state.cancel_order_ret_code.store(110001, Ordering::Relaxed);

    client.connect().await.unwrap();
    client.start().unwrap();

    wait_until_async(
        || async { state.subscriptions.lock().await.len() >= 4 },
        Duration::from_secs(10),
    )
    .await;
    drain_execution_events(&mut rx).await;

    let instrument_id = InstrumentId::new(Symbol::from("ETHUSDT-LINEAR"), *BYBIT_VENUE);
    let cancels: Vec<CancelOrder> = ["S-001", "S-002"]
        .into_iter()
        .enumerate()
        .map(|(index, owner)| {
            CancelOrder::new(
                TraderId::from("TESTER-001"),
                Some(*BYBIT_CLIENT_ID),
                StrategyId::from(owner),
                instrument_id,
                ClientOrderId::from(format!("O-DEMO-BATCH-{index}")),
                Some(VenueOrderId::from(format!("venue-batch-{index}"))),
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
            TraderId::from("TESTER-001"),
            Some(*BYBIT_CLIENT_ID),
            StrategyId::from("S-001"),
            instrument_id,
            cancels.clone(),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();

    let mut actual = Vec::new();

    for _ in &cancels {
        let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("timed out waiting for OrderCancelRejected")
            .expect("channel closed");

        match event {
            ExecutionEvent::Order(OrderEventAny::CancelRejected(rejected)) => {
                actual.push((rejected.client_order_id, rejected.strategy_id));
            }
            event => panic!("expected OrderCancelRejected, was {event:?}"),
        }
    }

    let mut expected: Vec<_> = cancels
        .iter()
        .map(|cancel| (cancel.client_order_id, cancel.strategy_id))
        .collect();
    actual.sort();
    expected.sort();

    assert_eq!(actual, expected);
    assert_eq!(state.cancel_order_requests.load(Ordering::Relaxed), 2);
    assert!(rx.try_recv().is_err());

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_exec_client_demo_sided_cancel_all_with_empty_cache_sends_nothing() {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, mut rx, cache) = create_test_demo_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("BYBIT-001"));
    state.empty_orders_realtime.store(true, Ordering::Relaxed);

    client.connect().await.unwrap();
    client.start().unwrap();

    wait_until_async(
        || async { state.subscriptions.lock().await.len() >= 4 },
        Duration::from_secs(10),
    )
    .await;
    drain_execution_events(&mut rx).await;

    let instrument_id = InstrumentId::new(Symbol::from("ETHUSDT-LINEAR"), *BYBIT_VENUE);
    assert!(
        cache
            .borrow()
            .orders_open(None, Some(&instrument_id), None, None, None)
            .is_empty()
    );

    let cancel_all_before = state.cancel_all_requests.load(Ordering::Relaxed);
    let cancel_before = state.cancel_order_requests.load(Ordering::Relaxed);

    client
        .cancel_all_orders(CancelAllOrders::new(
            TraderId::from("TESTER-001"),
            Some(*BYBIT_CLIENT_ID),
            StrategyId::from("S-001"),
            instrument_id,
            Some(OrderSide::Buy),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();

    assert_no_cancel_rejected(&mut rx, Duration::from_millis(300)).await;
    assert_eq!(
        state.cancel_all_requests.load(Ordering::Relaxed),
        cancel_all_before
    );
    assert_eq!(
        state.cancel_order_requests.load(Ordering::Relaxed),
        cancel_before
    );
    assert!(rx.try_recv().is_err());

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::demo(BybitEnvironment::Demo, false, false, 0, 3)]
#[case::mainnet(BybitEnvironment::Mainnet, false, false, 0, 3)]
#[case::demo_partial_fill(BybitEnvironment::Demo, true, false, 0, 3)]
#[case::mainnet_partial_fill(BybitEnvironment::Mainnet, true, false, 0, 3)]
#[case::demo_history(BybitEnvironment::Demo, false, true, 0, 0)]
#[case::mainnet_history(BybitEnvironment::Mainnet, false, true, 0, 0)]
#[case::demo_history_miss(BybitEnvironment::Demo, false, false, 2, 6)]
#[tokio::test]
async fn test_exec_client_cancel_all_confirms_cancellations(
    #[case] environment: BybitEnvironment,
    #[case] partial_fill: bool,
    #[case] history: bool,
    #[case] empty_realtime_responses: usize,
    #[case] expected_realtime_queries: usize,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let mut config = create_test_exec_config(addr);
    config.environment = environment;
    config.retry_delay_initial_ms = 10;
    let (mut client, mut rx, cache) = create_test_execution_client_with_config(config);
    let account_id = AccountId::from("BYBIT-001");
    add_test_account_to_cache(&cache, account_id);
    client.connect().await.unwrap();
    client.start().unwrap();
    drain_execution_events(&mut rx).await;

    let instrument_id = InstrumentId::from("ETHUSDT-LINEAR.BYBIT");
    let empty = load_test_data("http_get_orders_history_empty.json");

    for (index, side) in [OrderSide::Buy, OrderSide::Sell].into_iter().enumerate() {
        let client_order_id = ClientOrderId::from(format!("client-open-{}", index + 1));
        let venue_order_id = VenueOrderId::from(format!("open-order-{}", index + 1));
        let mut builder = OrderTestBuilder::new(OrderType::Limit);
        let order = builder
            .instrument_id(instrument_id)
            .client_order_id(client_order_id)
            .strategy_id(StrategyId::from(format!("S-{}", index + 1)))
            .side(side)
            .quantity(Quantity::from("0.01"))
            .price(Price::from("3930.41"))
            .build();
        let accepted = TestOrderEventStubs::accepted(&order, account_id, venue_order_id);
        cache
            .borrow_mut()
            .add_order(order, None, Some(*BYBIT_CLIENT_ID), false)
            .unwrap();
        cache.borrow_mut().update_order(&accepted).unwrap();

        let responses = std::iter::repeat_n(empty.clone(), empty_realtime_responses).collect();
        state
            .order_query_responses
            .lock()
            .await
            .insert(venue_order_id.to_string(), responses);
    }

    state.orders_realtime_requests.store(0, Ordering::Relaxed);
    state
        .cancel_all_delayed_reports
        .store(true, Ordering::Relaxed);
    state
        .cancel_all_partial_fills
        .store(partial_fill, Ordering::Relaxed);
    state.cancel_all_history.store(history, Ordering::Relaxed);
    let cancel_all_command_id = UUID4::new();
    client
        .cancel_all_orders(CancelAllOrders::new(
            TraderId::from("TESTER-001"),
            Some(*BYBIT_CLIENT_ID),
            StrategyId::from("S-1"),
            instrument_id,
            None,
            cancel_all_command_id,
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();

    let mut canceled = Vec::new();

    for _ in 0..2 {
        let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("timed out waiting for order cancellation")
            .expect("channel closed");

        match event {
            ExecutionEvent::Order(OrderEventAny::Canceled(event)) => canceled.push(event),
            event => panic!("expected OrderCanceled, was {event:?}"),
        }
    }

    canceled.sort_by_key(|event| event.client_order_id);

    for (index, event) in canceled.iter().enumerate() {
        let client_order_id = ClientOrderId::from(format!("client-open-{}", index + 1));

        let expected = OrderCanceled::new(
            TraderId::from("TESTER-001"),
            StrategyId::from(format!("S-{}", index + 1)),
            instrument_id,
            client_order_id,
            event.event_id,
            UnixNanos::from(1_761_355_906_606_000_000),
            event.ts_init,
            false,
            Some(VenueOrderId::from(format!("open-order-{}", index + 1))),
            Some(account_id),
            None,
            None,
        );

        assert_eq!(*event, expected);
        cache
            .borrow_mut()
            .update_order(&OrderEventAny::Canceled(*event))
            .unwrap();

        if partial_fill {
            let order = cache.borrow().order(&client_order_id).unwrap().clone();
            let mut instrument = crypto_perpetual_ethusdt();
            instrument.id = instrument_id;
            let trade_id = TradeId::from(format!("native-fill-{}", index + 1));
            let quantity = Quantity::from(if index == 0 { "0.003" } else { "0.004" });
            let filled = TestOrderEventStubs::filled(
                &order,
                &instrument.into(),
                Some(trade_id),
                None,
                Some(Price::from(if index == 0 { "3930.41" } else { "3940.42" })),
                Some(quantity),
                None,
                None,
                None,
                Some(account_id),
            );
            cache.borrow_mut().update_order(&filled).unwrap();
            let cache = cache.borrow();
            let order = cache.order(&client_order_id).unwrap();

            assert_eq!(order.status(), OrderStatus::Canceled);
            assert_eq!(order.filled_qty(), quantity);
            assert_eq!(order.trade_ids(), vec![&trade_id]);
            assert_eq!(order.strategy_id(), expected.strategy_id);
        }
    }

    assert_eq!(state.cancel_all_requests.load(Ordering::Relaxed), 1);

    assert_eq!(
        state.orders_realtime_requests.load(Ordering::Relaxed),
        expected_realtime_queries
    );
    assert!(rx.try_recv().is_err());
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::trigger_only(None, None, Some("1732.45"))]
#[case::combined(Some("0.023"), Some("1741.23"), Some("1732.45"))]
#[case::limit(Some("0.023"), Some("1741.23"), None)]
#[tokio::test]
async fn test_exec_client_modify_order_payload(
    #[values(true, false)] demo: bool,
    #[values(false, true)] spot: bool,
    #[case] quantity: Option<&str>,
    #[case] price: Option<&str>,
    #[case] trigger_price: Option<&str>,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let mut config = if demo {
        create_test_demo_exec_config(addr)
    } else {
        create_test_exec_config(addr)
    };

    let (product, category, symbol, instrument_id) = if spot {
        (
            BybitProductType::Spot,
            "spot",
            "BTCUSDT",
            InstrumentId::from("BTCUSDT-SPOT.BYBIT"),
        )
    } else {
        (
            BybitProductType::Linear,
            "linear",
            "ETHUSDT",
            InstrumentId::from("ETHUSDT-LINEAR.BYBIT"),
        )
    };

    config.product_types = vec![product];
    let (mut client, mut rx, cache) = create_test_execution_client_with_config(config);
    add_test_account_to_cache(&cache, AccountId::from("BYBIT-001"));
    client.connect().await.unwrap();
    client.start().unwrap();
    drain_execution_events(&mut rx).await;

    let cmd = ModifyOrder::new(
        TraderId::from("TESTER-001"),
        Some(*BYBIT_CLIENT_ID),
        StrategyId::from("S-001"),
        instrument_id,
        ClientOrderId::from("test-amend-trigger"),
        Some(VenueOrderId::from("open-order-1")),
        quantity.map(Quantity::from),
        price.map(Price::from),
        trigger_price.map(Price::from),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );
    client.modify_order(cmd).unwrap();

    wait_until_async(
        || async {
            if demo {
                !state.amend_order_payloads.lock().await.is_empty()
            } else {
                !state.trade_order_payloads.lock().await.is_empty()
            }
        },
        Duration::from_secs(5),
    )
    .await;

    let mut expected = json!({
        "category": category,
        "symbol": symbol,
        "orderId": "open-order-1",
    });

    for (key, value) in [
        ("qty", quantity),
        ("price", price),
        ("triggerPrice", trigger_price),
    ] {
        if let Some(value) = value {
            expected[key] = json!(value);
        }
    }

    if demo {
        assert_eq!(*state.amend_order_payloads.lock().await, vec![expected]);
        assert_eq!(state.trade_order_requests.load(Ordering::Relaxed), 0);
    } else {
        expected["orderLinkId"] = json!("test-amend-trigger");
        let payloads = state.trade_order_payloads.lock().await;
        assert_eq!(payloads.len(), 1);
        assert_eq!(payloads[0]["op"], "order.amend");
        assert_eq!(payloads[0]["args"], json!([expected]));
        assert!(state.amend_order_payloads.lock().await.is_empty());
    }

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::demo_single(true, false, Some("4.79"), None, None)]
#[case::demo_batch(true, true, Some("4.79"), None, None)]
#[case::demo_quantity_only(true, false, None, Some("0.5"), None)]
#[case::ws_single(false, false, Some("4.79"), None, None)]
#[case::ws_batch(false, true, Some("4.79"), None, None)]
#[case::ws_iv_only(false, true, None, None, Some("0.5"))]
#[tokio::test]
async fn test_exec_client_option_amends_use_price_steps(
    #[case] demo: bool,
    #[case] batch: bool,
    #[case] price: Option<&str>,
    #[case] qty: Option<&str>,
    #[case] order_iv: Option<&str>,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let mut config = if demo {
        create_test_demo_exec_config(addr)
    } else {
        create_test_exec_config(addr)
    };

    config.product_types = vec![BybitProductType::Option];
    let (mut client, mut rx, cache) = create_test_execution_client_with_config(config);
    add_test_account_to_cache(&cache, AccountId::from("BYBIT-001"));
    client.connect().await.unwrap();
    client.start().unwrap();

    let ts = client.clock.get_time_ns();
    let instrument = eth_option_instrument(ts);
    let instrument_id = instrument.id();
    let symbol = instrument.raw_symbol();
    client.on_instrument(instrument);
    let trader_id = TraderId::from("TESTER-001");
    let strategy_id = StrategyId::from("S-001");
    let client_id = *BYBIT_CLIENT_ID;
    let invalid_order = ClientOrderId::from("invalid-option-amend");
    let valid_order = ClientOrderId::from("valid-option-amend");

    let amend = |order_id, venue_id, price: Option<Price>, qty, order_iv: Option<&str>| {
        let params = order_iv.map(|iv| Params::new([("order_iv".to_string(), json!(iv))].into()));

        ModifyOrder::new(
            trader_id,
            Some(client_id),
            strategy_id,
            instrument_id,
            order_id,
            Some(VenueOrderId::from(venue_id)),
            qty,
            price,
            None,
            UUID4::new(),
            ts,
            params,
            None,
            None,
        )
    };

    let invalid = amend(
        invalid_order,
        "venue-invalid",
        Some(Price::from("5.01")),
        None,
        None,
    );
    let valid = amend(
        valid_order,
        "venue-valid",
        price.map(Price::from),
        qty.map(Quantity::from),
        order_iv,
    );
    let denied_command_id = invalid.command_id;

    if batch {
        let cmd = BatchModifyOrders::new(
            trader_id,
            Some(client_id),
            strategy_id,
            instrument_id,
            vec![invalid, valid],
            UUID4::new(),
            ts,
            None,
            None,
            None,
        );

        client.batch_modify_orders(cmd).unwrap();
    } else {
        client.modify_order(invalid).unwrap();
        client.modify_order(valid).unwrap();
    }

    let denied = std::iter::from_fn(|| rx.try_recv().ok())
        .find_map(|event| match event {
            ExecutionEvent::Order(OrderEventAny::ModifyDenied(denied)) => Some(denied),
            _ => None,
        })
        .expect("expected a local modify denial");

    let requests = if demo {
        &state.amend_order_payloads
    } else {
        &state.trade_order_payloads
    };

    wait_until_async(
        || async { requests.lock().await.len() == 1 },
        Duration::from_secs(5),
    )
    .await;

    let request = requests.lock().await[0].clone();

    let payload = if demo {
        assert_eq!(request["category"], "option");
        &request
    } else {
        ws_option_order_entry(&request, batch, ["order.amend", "order.amend-batch"])
    };

    assert_eq!(denied.instrument_id, instrument_id);
    assert_eq!(denied.client_order_id, invalid_order);
    assert_eq!(denied.causation_id, Some(denied_command_id));
    assert_eq!(
        denied.reason.as_str(),
        "Bybit option price 5.01 must be a multiple of tick size 0.1"
    );
    assert_eq!(payload["symbol"], symbol.as_str());
    assert_eq!(payload["orderId"], "venue-valid");
    assert_eq!(payload.get("price").and_then(Value::as_str), price);
    assert_eq!(payload.get("qty").and_then(Value::as_str), qty);
    assert_eq!(payload.get("orderIv").and_then(Value::as_str), order_iv);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_exec_client_batch_modify_orders_payload(#[values(true, false)] demo: bool) {
    let (addr, state) = start_test_server().await.unwrap();
    let config = if demo {
        create_test_demo_exec_config(addr)
    } else {
        create_test_exec_config(addr)
    };

    let (mut client, mut rx, cache) = create_test_execution_client_with_config(config);
    add_test_account_to_cache(&cache, AccountId::from("BYBIT-001"));
    client.connect().await.unwrap();
    client.start().unwrap();
    drain_execution_events(&mut rx).await;

    let instrument_id = InstrumentId::from("ETHUSDT-LINEAR.BYBIT");
    let trader_id = TraderId::from("TESTER-001");

    let modifies = [
        (
            "S-001",
            "batch-modify-1",
            "venue-mod-1",
            Some("0.021"),
            Some("1741.23"),
            None,
            None,
        ),
        (
            "S-002",
            "batch-modify-2",
            "venue-mod-2",
            Some("0.033"),
            Some("1755.50"),
            Some("1732.45"),
            (!demo).then_some("0.42"),
        ),
    ]
    .into_iter()
    .map(
        |(owner, client_order_id, venue_order_id, quantity, price, trigger_price, order_iv)| {
            let params = order_iv
                .map(|order_iv| Params::new([("order_iv".to_string(), json!(order_iv))].into()));

            ModifyOrder::new(
                trader_id,
                Some(*BYBIT_CLIENT_ID),
                StrategyId::from(owner),
                instrument_id,
                ClientOrderId::from(client_order_id),
                Some(VenueOrderId::from(venue_order_id)),
                quantity.map(Quantity::from),
                price.map(Price::from),
                trigger_price.map(Price::from),
                UUID4::new(),
                UnixNanos::default(),
                params,
                None,
                None,
            )
        },
    )
    .collect::<Vec<_>>();

    client
        .batch_modify_orders(BatchModifyOrders::new(
            trader_id,
            Some(*BYBIT_CLIENT_ID),
            StrategyId::from("S-001"),
            instrument_id,
            modifies,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();

    wait_until_async(
        || async {
            if demo {
                state.amend_order_payloads.lock().await.len() == 2
            } else {
                state.trade_order_payloads.lock().await.len() == 1
            }
        },
        Duration::from_secs(5),
    )
    .await;

    if demo {
        let mut expected_http = vec![
            json!({
                "category": "linear",
                "symbol": "ETHUSDT",
                "orderId": "venue-mod-1",
                "qty": "0.021",
                "price": "1741.23",
            }),
            json!({
                "category": "linear",
                "symbol": "ETHUSDT",
                "orderId": "venue-mod-2",
                "qty": "0.033",
                "price": "1755.50",
                "triggerPrice": "1732.45",
            }),
        ];
        let mut payloads = state.amend_order_payloads.lock().await.clone();
        payloads.sort_by(|left, right| left["orderId"].as_str().cmp(&right["orderId"].as_str()));
        expected_http
            .sort_by(|left, right| left["orderId"].as_str().cmp(&right["orderId"].as_str()));
        assert_eq!(payloads, expected_http);
        assert_eq!(state.trade_order_requests.load(Ordering::Relaxed), 0);
    } else {
        let request = json!({
            "category": "linear",
            "request": [
                {
                    "symbol": "ETHUSDT",
                    "orderId": "venue-mod-1",
                    "orderLinkId": "batch-modify-1",
                    "qty": "0.021",
                    "price": "1741.23",
                },
                {
                    "symbol": "ETHUSDT",
                    "orderId": "venue-mod-2",
                    "orderLinkId": "batch-modify-2",
                    "qty": "0.033",
                    "price": "1755.50",
                    "triggerPrice": "1732.45",
                    "orderIv": "0.42",
                },
            ],
        });
        let payloads = state.trade_order_payloads.lock().await;
        assert_eq!(payloads.len(), 1);
        assert_eq!(payloads[0]["op"], "order.amend-batch");
        assert!(
            payloads[0]["reqId"]
                .as_str()
                .is_some_and(|req_id| !req_id.is_empty())
        );
        assert_eq!(payloads[0]["args"], json!([request]));
        assert!(state.amend_order_payloads.lock().await.is_empty());
        assert_eq!(state.trade_order_requests.load(Ordering::Relaxed), 1);
    }

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
#[allow(clippy::unreadable_literal, reason = "Bybit error codes")]
async fn test_exec_client_batch_modify_venue_rejection_uses_amend_correlation() {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, mut rx, cache) = create_test_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("BYBIT-001"));
    client.start().unwrap();
    client.connect().await.unwrap();
    wait_until_async(
        || async { state.subscriptions.lock().await.len() >= 4 },
        Duration::from_secs(10),
    )
    .await;
    drain_execution_events(&mut rx).await;

    let trader_id = TraderId::from("TESTER-001");
    let instrument_id = InstrumentId::from("ETHUSDT-LINEAR.BYBIT");
    let orders = [
        ("S-001", "batch-reject-1", "venue-reject-1"),
        ("S-002", "batch-reject-2", "venue-reject-2"),
    ];

    for (owner, client_order_id, _) in orders {
        let strategy_id = StrategyId::from(owner);
        let client_order_id = ClientOrderId::from(client_order_id);
        let order = OrderAny::Market(MarketOrder::new(
            trader_id,
            strategy_id,
            instrument_id,
            client_order_id,
            OrderSide::Buy,
            Quantity::from("0.01"),
            TimeInForce::Gtc,
            UUID4::new(),
            UnixNanos::default(),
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
        ));
        let init = order.init_event().clone();
        cache
            .borrow_mut()
            .add_order(order, None, Some(*BYBIT_CLIENT_ID), false)
            .unwrap();
        client
            .submit_order(SubmitOrder::new(
                trader_id,
                Some(*BYBIT_CLIENT_ID),
                strategy_id,
                instrument_id,
                client_order_id,
                init,
                None,
                None,
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .unwrap();
    }

    wait_until_async(
        || async { state.trade_order_payloads.lock().await.len() == 2 },
        Duration::from_secs(5),
    )
    .await;

    for _ in 0..2 {
        let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("timed out waiting for OrderSubmitted")
            .expect("channel closed");
        assert!(
            matches!(event, ExecutionEvent::Order(OrderEventAny::Submitted(_))),
            "expected OrderSubmitted, was {event:?}",
        );
    }

    state.trade_batch_ret_code.store(10404, Ordering::Relaxed);

    let modifies = orders
        .into_iter()
        .map(|(owner, client_order_id, venue_order_id)| {
            ModifyOrder::new(
                trader_id,
                Some(*BYBIT_CLIENT_ID),
                StrategyId::from(owner),
                instrument_id,
                ClientOrderId::from(client_order_id),
                Some(VenueOrderId::from(venue_order_id)),
                Some(Quantity::from("0.02")),
                Some(Price::from("1600.00")),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            )
        })
        .collect::<Vec<_>>();

    client
        .batch_modify_orders(BatchModifyOrders::new(
            trader_id,
            Some(*BYBIT_CLIENT_ID),
            StrategyId::from("S-001"),
            instrument_id,
            modifies.clone(),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();

    let mut actual = Vec::new();

    for _ in &modifies {
        let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("timed out waiting for OrderModifyRejected")
            .expect("channel closed");

        match event {
            ExecutionEvent::Order(OrderEventAny::ModifyRejected(rejected)) => {
                actual.push((
                    rejected.client_order_id,
                    rejected.strategy_id,
                    rejected.venue_order_id,
                    rejected.reason.to_string(),
                    rejected.causation_id,
                ));
            }
            event => panic!("expected OrderModifyRejected, was {event:?}"),
        }
    }

    actual.sort_by_key(|entry| entry.0);

    let mut expected: Vec<_> = modifies
        .iter()
        .map(|modify| {
            (
                modify.client_order_id,
                modify.strategy_id,
                modify.venue_order_id,
                "Category is not supported".to_string(),
                Some(modify.command_id),
            )
        })
        .collect();

    expected.sort_by_key(|entry| entry.0);
    assert_eq!(actual, expected);

    let payloads = state.trade_order_payloads.lock().await;
    let batch_payloads: Vec<_> = payloads
        .iter()
        .filter(|payload| payload["op"] == "order.amend-batch")
        .collect();
    assert_eq!(batch_payloads.len(), 1);
    assert_eq!(
        batch_payloads[0]["args"][0]["request"]
            .as_array()
            .map(Vec::len),
        Some(2)
    );
    assert!(rx.try_recv().is_err());
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_exec_client_demo_modify_whole_http_failure_does_not_reject() {
    let (addr, state) = start_test_server().await.unwrap();
    let (mut client, mut rx, cache) = create_test_demo_execution_client(addr);
    add_test_account_to_cache(&cache, AccountId::from("BYBIT-001"));

    client.connect().await.unwrap();
    client.start().unwrap();

    wait_until_async(
        || async { state.subscriptions.lock().await.len() >= 4 },
        Duration::from_secs(10),
    )
    .await;
    drain_execution_events(&mut rx).await;

    let cmd = ModifyOrder::new(
        TraderId::from("TESTER-001"),
        Some(*BYBIT_CLIENT_ID),
        StrategyId::from("S-001"),
        InstrumentId::new(Symbol::from("ETHUSDT-LINEAR"), *BYBIT_VENUE),
        ClientOrderId::from("test-modify-http-ambiguous"),
        Some(VenueOrderId::from("test-order-id-12345")),
        Some(Quantity::from("0.02")),
        Some(Price::from("1600.00")),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    client.modify_order(cmd).unwrap();

    assert_no_modify_rejected(&mut rx, Duration::from_millis(300)).await;

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_exec_client_demo_option_amend_report_parse_failure_stays_in_flight() {
    let (addr, state) = start_test_server().await.unwrap();
    let mut config = create_test_demo_exec_config(addr);
    config.product_types = vec![BybitProductType::Option];
    let (mut client, mut events, cache) = create_test_execution_client_with_config(config);
    add_test_account_to_cache(&cache, AccountId::from("BYBIT-001"));
    client.connect().await.unwrap();
    client.start().unwrap();
    let ts = client.clock.get_time_ns();
    let instrument = eth_option_instrument(ts);
    let instrument_id = instrument.id();
    let raw_symbol = instrument.raw_symbol();
    client.on_instrument(instrument);

    let venue_order_id = VenueOrderId::from("option-amend-acknowledged");
    let client_order_id = ClientOrderId::from("option-amend-report-failure");
    let mut report = load_test_data("http_get_orders_realtime.json");
    report["result"]["category"] = json!("option");
    report["result"]["list"].as_array_mut().unwrap().truncate(1);
    let entry = &mut report["result"]["list"][0];
    entry["symbol"] = json!(raw_symbol.as_str());
    entry["orderId"] = json!(venue_order_id.as_str());
    entry["orderLinkId"] = json!(client_order_id.as_str());
    let excess = "0".repeat(usize::from(FIXED_PRECISION) - 2);
    entry["price"] = json!(format!("4.79{excess}1"));
    state.acknowledge_amend_order.store(true, Ordering::Relaxed);
    state
        .order_query_responses
        .lock()
        .await
        .insert(venue_order_id.to_string(), VecDeque::from([report]));
    let queries = state.orders_realtime_requests.load(Ordering::Relaxed);

    let cmd = ModifyOrder::new(
        TraderId::from("TESTER-001"),
        Some(*BYBIT_CLIENT_ID),
        StrategyId::from("S-001"),
        instrument_id,
        client_order_id,
        Some(venue_order_id),
        None,
        Some(Price::from("4.79")),
        None,
        UUID4::new(),
        ts,
        None,
        None,
        None,
    );

    client.modify_order(cmd).unwrap();
    wait_until_async(
        || async { client.pending_tasks.all_finished() },
        Duration::from_secs(5),
    )
    .await;

    assert_eq!(
        state.amend_order_payloads.lock().await.as_slice(),
        &[json!({
            "category": "option",
            "symbol": raw_symbol.as_str(),
            "orderId": venue_order_id.as_str(),
            "price": "4.79",
        })]
    );
    assert_eq!(
        state.orders_realtime_requests.load(Ordering::Relaxed),
        queries + 1
    );

    for event in std::iter::from_fn(|| events.try_recv().ok()) {
        if let ExecutionEvent::Order(event) = event {
            assert_ne!(event.client_order_id(), client_order_id, "{event:?}");
        }
    }

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_exec_client_demo_submit_post_lookup_failure_does_not_reject() {
    let (addr, state) = start_test_server().await.unwrap();

    let trader_id = TraderId::from("TESTER-001");
    let account_id = AccountId::from("BYBIT-001");
    let client_id = *BYBIT_CLIENT_ID;
    let strategy_id = StrategyId::from("S-001");
    let instrument_id = InstrumentId::new(Symbol::from("ETHUSDT-LINEAR"), *BYBIT_VENUE);

    let cache = Rc::new(RefCell::new(Cache::default()));
    add_test_account_to_cache(&cache, account_id);

    let core = ExecutionClientCore::new(
        trader_id,
        client_id,
        *BYBIT_VENUE,
        OmsType::Netting,
        account_id,
        AccountType::Margin,
        None,
        cache.clone(),
    );

    let config = create_test_demo_exec_config(addr);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_exec_event_sender(tx);

    let mut client = BybitExecutionClient::new(core, config).unwrap();
    client.connect().await.unwrap();
    client.start().unwrap();

    wait_until_async(
        || async { state.subscriptions.lock().await.len() >= 4 },
        Duration::from_secs(10),
    )
    .await;

    while tokio::time::timeout(Duration::from_millis(200), rx.recv())
        .await
        .is_ok()
    {}

    state.empty_orders_realtime.store(true, Ordering::Relaxed);
    let order_lookup_requests = state.orders_realtime_requests.load(Ordering::Relaxed);

    let cid = ClientOrderId::from("test-unknown-submit-outcome");
    let order = OrderAny::Market(MarketOrder::new(
        trader_id,
        strategy_id,
        instrument_id,
        cid,
        OrderSide::Buy,
        Quantity::from("0.01"),
        TimeInForce::Gtc,
        UUID4::new(),
        UnixNanos::default(),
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
    ));
    let init = order.init_event().clone();

    cache
        .borrow_mut()
        .add_order(order, None, Some(client_id), false)
        .unwrap();

    let cmd = SubmitOrder::new(
        trader_id,
        Some(client_id),
        strategy_id,
        instrument_id,
        cid,
        init,
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None, // correlation_id
        None, // causation_id
    );

    client.submit_order(cmd).unwrap();

    let submitted = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timed out waiting for OrderSubmitted")
        .expect("channel closed");
    assert!(
        matches!(submitted, ExecutionEvent::Order(ref event) if event.to_string().contains("OrderSubmitted")),
        "Expected OrderSubmitted, was {submitted:?}",
    );

    wait_until_async(
        || async { state.orders_realtime_requests.load(Ordering::Relaxed) > order_lookup_requests },
        Duration::from_secs(5),
    )
    .await;

    let reject_window = tokio::time::sleep(Duration::from_millis(300));
    tokio::pin!(reject_window);

    loop {
        tokio::select! {
            () = &mut reject_window => break,
            event = rx.recv() => {
                let event = event.expect("channel closed");
                assert!(
                    !matches!(event, ExecutionEvent::Order(ref order_event) if order_event.to_string().contains("OrderRejected")),
                    "Unknown submit outcome must not emit OrderRejected: {event:?}",
                );
            }
        }
    }

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_exec_client_demo_submit_tp_trigger_price_emits_order_denied() {
    let (addr, state) = start_test_server().await.unwrap();

    let trader_id = TraderId::from("TESTER-001");
    let account_id = AccountId::from("BYBIT-001");
    let client_id = *BYBIT_CLIENT_ID;
    let strategy_id = StrategyId::from("S-001");
    let instrument_id = InstrumentId::new(Symbol::from("ETHUSDT-LINEAR"), *BYBIT_VENUE);

    let cache = Rc::new(RefCell::new(Cache::default()));
    add_test_account_to_cache(&cache, account_id);

    let core = ExecutionClientCore::new(
        trader_id,
        client_id,
        *BYBIT_VENUE,
        OmsType::Netting,
        account_id,
        AccountType::Margin,
        None,
        cache.clone(),
    );

    let config = create_test_demo_exec_config(addr);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_exec_event_sender(tx);

    let mut client = BybitExecutionClient::new(core, config).unwrap();
    client.connect().await.unwrap();
    client.start().unwrap();

    wait_until_async(
        || async { state.subscriptions.lock().await.len() >= 4 },
        Duration::from_secs(10),
    )
    .await;

    while tokio::time::timeout(Duration::from_millis(200), rx.recv())
        .await
        .is_ok()
    {}

    let cid = ClientOrderId::from("test-tp-trigger-denied");
    let order = OrderAny::Market(MarketOrder::new(
        trader_id,
        strategy_id,
        instrument_id,
        cid,
        OrderSide::Buy,
        Quantity::from("0.01"),
        TimeInForce::Gtc,
        UUID4::new(),
        UnixNanos::default(),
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
    ));
    let init = order.init_event().clone();

    cache
        .borrow_mut()
        .add_order(order, None, Some(client_id), false)
        .unwrap();

    let params = Params::new(
        [
            ("take_profit".to_string(), json!("3000")),
            ("tp_trigger_price".to_string(), json!("2950")),
        ]
        .into(),
    );

    let cmd = SubmitOrder::new(
        trader_id,
        Some(client_id),
        strategy_id,
        instrument_id,
        cid,
        init,
        None,
        None,
        Some(params),
        UUID4::new(),
        UnixNanos::default(),
        None, // correlation_id
        None, // causation_id
    );

    client.submit_order(cmd).unwrap();

    // The demo path cannot carry TP/SL trigger prices, so the first event must be OrderDenied
    // (no OrderSubmitted, no HTTP submission).
    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timed out waiting for OrderDenied")
        .expect("channel closed");
    let text = match event {
        ExecutionEvent::Order(ref order_event) => order_event.to_string(),
        other => panic!("Expected OrderDenied, was {other:?}"),
    };
    assert!(
        text.contains("OrderDenied")
            && text.contains("UNSUPPORTED_TP_SL")
            && text.contains("TP/SL trigger prices are not supported in demo mode"),
        "Expected OrderDenied with trigger-price reason, was {text}",
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_exec_client_demo_submit_confirmed_rejection_emits_order_rejected() {
    let (addr, state) = start_test_server().await.unwrap();

    let trader_id = TraderId::from("TESTER-001");
    let account_id = AccountId::from("BYBIT-001");
    let client_id = *BYBIT_CLIENT_ID;
    let strategy_id = StrategyId::from("S-001");
    let instrument_id = InstrumentId::new(Symbol::from("ETHUSDT-LINEAR"), *BYBIT_VENUE);

    let cache = Rc::new(RefCell::new(Cache::default()));
    add_test_account_to_cache(&cache, account_id);

    let core = ExecutionClientCore::new(
        trader_id,
        client_id,
        *BYBIT_VENUE,
        OmsType::Netting,
        account_id,
        AccountType::Margin,
        None,
        cache.clone(),
    );

    let config = create_test_demo_exec_config(addr);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_exec_event_sender(tx);

    let mut client = BybitExecutionClient::new(core, config).unwrap();
    client.connect().await.unwrap();
    client.start().unwrap();

    wait_until_async(
        || async { state.subscriptions.lock().await.len() >= 4 },
        Duration::from_secs(10),
    )
    .await;

    while tokio::time::timeout(Duration::from_millis(200), rx.recv())
        .await
        .is_ok()
    {}

    state
        .rejected_orders_realtime
        .store(true, Ordering::Relaxed);
    let order_lookup_requests = state.orders_realtime_requests.load(Ordering::Relaxed);

    let cid = ClientOrderId::from("test-confirmed-submit-reject");
    let order = OrderAny::Market(MarketOrder::new(
        trader_id,
        strategy_id,
        instrument_id,
        cid,
        OrderSide::Buy,
        Quantity::from("0.01"),
        TimeInForce::Gtc,
        UUID4::new(),
        UnixNanos::default(),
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
    ));
    let init = order.init_event().clone();

    cache
        .borrow_mut()
        .add_order(order, None, Some(client_id), false)
        .unwrap();

    let cmd = SubmitOrder::new(
        trader_id,
        Some(client_id),
        strategy_id,
        instrument_id,
        cid,
        init,
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None, // correlation_id
        None, // causation_id
    );

    client.submit_order(cmd).unwrap();

    let submitted = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timed out waiting for OrderSubmitted")
        .expect("channel closed");
    assert!(
        matches!(submitted, ExecutionEvent::Order(OrderEventAny::Submitted(ref event)) if event.client_order_id == cid),
        "Expected OrderSubmitted for {cid}, was {submitted:?}",
    );

    wait_until_async(
        || async { state.orders_realtime_requests.load(Ordering::Relaxed) > order_lookup_requests },
        Duration::from_secs(5),
    )
    .await;

    let rejected = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timed out waiting for OrderRejected")
        .expect("channel closed");
    let ExecutionEvent::Order(OrderEventAny::Rejected(event)) = rejected else {
        panic!("Expected OrderRejected, was {rejected:?}");
    };

    assert_eq!(event.client_order_id, cid);
    assert_eq!(event.reason.to_string(), "EC_PostOnlyWillTakeLiquidity");
    assert!(!event.reconciliation);
    assert!(event.due_post_only);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_exec_client_submit_order_list_denies_all_on_invalid_leg() {
    use nautilus_common::messages::execution::SubmitOrderList;
    use nautilus_model::orders::OrderList;

    let (addr, state) = start_test_server().await.unwrap();
    let trader_id = TraderId::from("TESTER-001");
    let account_id = AccountId::from("BYBIT-001");
    let client_id = *BYBIT_CLIENT_ID;
    let strategy_id = StrategyId::from("S-001");
    let instrument_id = InstrumentId::new(Symbol::from("ETHUSDT-LINEAR"), *BYBIT_VENUE);

    let cache = Rc::new(RefCell::new(Cache::default()));
    add_test_account_to_cache(&cache, account_id);

    let core = ExecutionClientCore::new(
        trader_id,
        client_id,
        *BYBIT_VENUE,
        OmsType::Netting,
        account_id,
        AccountType::Margin,
        None,
        cache.clone(),
    );

    let config = BybitExecutionClientConfig {
        api_key: Some("test_api_key".into()),
        api_secret: Some("test_api_secret".into()),
        product_types: vec![BybitProductType::Linear],
        environment: BybitEnvironment::Demo,
        base_url_http: Some(format!("http://{addr}")),
        base_url_ws_private: Some(format!("ws://{addr}/v5/private")),
        base_url_ws_trade: Some(format!("ws://{addr}/v5/trade")),
        proxy_url: None,
        http_timeout_secs: 10,
        max_retries: 1,
        retry_delay_initial_ms: 100,
        retry_delay_max_ms: 1000,
        heartbeat_interval_secs: 5,
        recv_window_ms: 5000,
        account_id: None,
        use_spot_position_reports: false,
        auto_repay_spot_borrows: false,
        futures_leverages: None,
        position_mode: None,
        margin_mode: None,
        transport_backend: TransportBackend::default(),
        ..Default::default()
    };

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_exec_event_sender(tx);

    let mut client = BybitExecutionClient::new(core, config).unwrap();
    client.connect().await.unwrap();
    client.start().unwrap();

    wait_until_async(
        || async { state.subscriptions.lock().await.len() >= 4 },
        Duration::from_secs(10),
    )
    .await;

    // Drain connection events (account state, subscriptions)
    while tokio::time::timeout(Duration::from_millis(200), rx.recv())
        .await
        .is_ok()
    {}

    // Valid market order + unsupported TrailingStopMarket order
    let cid1 = ClientOrderId::from("test-deny-order-1");
    let cid2 = ClientOrderId::from("test-deny-order-2");

    let order1 = OrderAny::Market(MarketOrder::new(
        trader_id,
        strategy_id,
        instrument_id,
        cid1,
        OrderSide::Buy,
        Quantity::from("0.01"),
        TimeInForce::Gtc,
        UUID4::new(),
        UnixNanos::default(),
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
    ));

    let order2 = OrderAny::TrailingStopMarket(TrailingStopMarketOrder::new(
        trader_id,
        strategy_id,
        instrument_id,
        cid2,
        OrderSide::Sell,
        Quantity::from("0.01"),
        None,
        Price::from("1500.00"),
        TriggerType::LastPrice,
        rust_decimal::Decimal::new(100, 0),
        TrailingOffsetType::BasisPoints,
        TimeInForce::Gtc,
        None,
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

    let init1 = order1.init_event().clone();
    let init2 = order2.init_event().clone();

    cache
        .borrow_mut()
        .add_order(order1, None, Some(client_id), false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(order2, None, Some(client_id), false)
        .unwrap();

    let order_list = OrderList::new(
        OrderListId::from("test-deny-list-1"),
        instrument_id,
        strategy_id,
        vec![cid1, cid2],
        UnixNanos::default(),
    );

    let cmd = SubmitOrderList::new(
        trader_id,
        Some(client_id),
        strategy_id,
        order_list,
        vec![init1, init2],
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None, // correlation_id
        None, // causation_id
    );

    client.submit_order_list(cmd).unwrap();

    // The whole list is denied: the offending TrailingStopMarket leg carries the specific
    // UNSUPPORTED_ORDER_TYPE reason while the valid leg renders ORDER_LIST_DENIED.
    let mut denied = Vec::new();

    for _ in 0..2 {
        match tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
            Ok(Some(ExecutionEvent::Order(ref event)))
                if event.to_string().contains("OrderDenied") =>
            {
                denied.push(event.to_string());
            }
            _ => break,
        }
    }

    assert_eq!(
        denied.len(),
        2,
        "Both orders should be denied when one leg is invalid"
    );

    let offender = denied
        .iter()
        .find(|text| text.contains("client_order_id=test-deny-order-2"))
        .expect("missing denied event for invalid leg");
    assert!(
        offender.contains("UNSUPPORTED_ORDER_TYPE"),
        "offender reason was: {offender}"
    );

    let sibling = denied
        .iter()
        .find(|text| text.contains("client_order_id=test-deny-order-1"))
        .expect("missing denied event for valid leg");
    assert!(
        sibling.contains("ORDER_LIST_DENIED"),
        "sibling reason was: {sibling}"
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_exec_client_submit_order_unsupported_order_type_emits_order_denied() {
    let (addr, state) = start_test_server().await.unwrap();

    let trader_id = TraderId::from("TESTER-001");
    let account_id = AccountId::from("BYBIT-001");
    let client_id = *BYBIT_CLIENT_ID;
    let strategy_id = StrategyId::from("S-001");
    let instrument_id = InstrumentId::new(Symbol::from("ETHUSDT-LINEAR"), *BYBIT_VENUE);

    let cache = Rc::new(RefCell::new(Cache::default()));
    add_test_account_to_cache(&cache, account_id);

    let core = ExecutionClientCore::new(
        trader_id,
        client_id,
        *BYBIT_VENUE,
        OmsType::Netting,
        account_id,
        AccountType::Margin,
        None,
        cache.clone(),
    );

    let config = create_test_demo_exec_config(addr);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_exec_event_sender(tx);

    let mut client = BybitExecutionClient::new(core, config).unwrap();
    client.connect().await.unwrap();
    client.start().unwrap();

    wait_until_async(
        || async { state.subscriptions.lock().await.len() >= 4 },
        Duration::from_secs(10),
    )
    .await;

    while tokio::time::timeout(Duration::from_millis(200), rx.recv())
        .await
        .is_ok()
    {}

    // Bybit does not support TrailingStopMarket, so the single-order path denies before submit
    let cid = ClientOrderId::from("test-unsupported-order-type");
    let order = OrderAny::TrailingStopMarket(TrailingStopMarketOrder::new(
        trader_id,
        strategy_id,
        instrument_id,
        cid,
        OrderSide::Buy,
        Quantity::from("0.01"),
        None,
        Price::from("1500.00"),
        TriggerType::LastPrice,
        rust_decimal::Decimal::new(100, 0),
        TrailingOffsetType::BasisPoints,
        TimeInForce::Gtc,
        None,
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
    let init = order.init_event().clone();

    cache
        .borrow_mut()
        .add_order(order, None, Some(client_id), false)
        .unwrap();

    let cmd = SubmitOrder::new(
        trader_id,
        Some(client_id),
        strategy_id,
        instrument_id,
        cid,
        init,
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None, // correlation_id
        None, // causation_id
    );

    client.submit_order(cmd).unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timed out waiting for OrderDenied")
        .expect("channel closed");
    let text = match event {
        ExecutionEvent::Order(ref order_event) => order_event.to_string(),
        other => panic!("Expected OrderDenied, was {other:?}"),
    };
    assert!(
        text.contains("OrderDenied") && text.contains("UNSUPPORTED_ORDER_TYPE"),
        "Expected OrderDenied with unsupported-order-type reason, was {text}",
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_exec_client_submit_conditional_order_on_option_denied() {
    let (addr, state) = start_test_server().await.unwrap();

    let trader_id = TraderId::from("TESTER-001");
    let account_id = AccountId::from("BYBIT-001");
    let client_id = *BYBIT_CLIENT_ID;
    let strategy_id = StrategyId::from("S-001");
    let instrument_id = InstrumentId::new(
        Symbol::from("BTC-25SEP26-86500-C-USDT-OPTION"),
        *BYBIT_VENUE,
    );

    let cache = Rc::new(RefCell::new(Cache::default()));
    add_test_account_to_cache(&cache, account_id);

    let core = ExecutionClientCore::new(
        trader_id,
        client_id,
        *BYBIT_VENUE,
        OmsType::Netting,
        account_id,
        AccountType::Margin,
        None,
        cache.clone(),
    );

    let config = create_test_demo_exec_config(addr);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_exec_event_sender(tx);

    let mut client = BybitExecutionClient::new(core, config).unwrap();
    client.connect().await.unwrap();
    client.start().unwrap();

    wait_until_async(
        || async { state.subscriptions.lock().await.len() >= 4 },
        Duration::from_secs(10),
    )
    .await;

    while tokio::time::timeout(Duration::from_millis(200), rx.recv())
        .await
        .is_ok()
    {}

    let stop_market = OrderAny::StopMarket(StopMarketOrder::new(
        trader_id,
        strategy_id,
        instrument_id,
        ClientOrderId::from("test-option-conditional-1"),
        OrderSide::Buy,
        Quantity::from("0.01"),
        Price::from("1500.00"),
        TriggerType::LastPrice,
        TimeInForce::Gtc,
        None,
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

    let stop_limit = OrderAny::StopLimit(StopLimitOrder::new(
        trader_id,
        strategy_id,
        instrument_id,
        ClientOrderId::from("test-option-conditional-2"),
        OrderSide::Buy,
        Quantity::from("0.01"),
        Price::from("1490.00"),
        Price::from("1500.00"),
        TriggerType::LastPrice,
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

    let market_if_touched = OrderAny::MarketIfTouched(MarketIfTouchedOrder::new(
        trader_id,
        strategy_id,
        instrument_id,
        ClientOrderId::from("test-option-conditional-3"),
        OrderSide::Sell,
        Quantity::from("0.01"),
        Price::from("1600.00"),
        TriggerType::LastPrice,
        TimeInForce::Gtc,
        None,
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
        UUID4::new(),
        UnixNanos::default(),
    ));

    let limit_if_touched = OrderAny::LimitIfTouched(LimitIfTouchedOrder::new(
        trader_id,
        strategy_id,
        instrument_id,
        ClientOrderId::from("test-option-conditional-4"),
        OrderSide::Sell,
        Quantity::from("0.01"),
        Price::from("1590.00"),
        Price::from("1600.00"),
        TriggerType::LastPrice,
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

    // Bybit does not support conditional orders for options, so each order is
    // denied before submission without an OrderSubmitted event
    for order in [stop_market, stop_limit, market_if_touched, limit_if_touched] {
        let cid = order.client_order_id();
        let init = order.init_event().clone();

        cache
            .borrow_mut()
            .add_order(order, None, Some(client_id), false)
            .unwrap();

        let cmd = SubmitOrder::new(
            trader_id,
            Some(client_id),
            strategy_id,
            instrument_id,
            cid,
            init,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
            None, // correlation_id
            None, // causation_id
        );

        client.submit_order(cmd).unwrap();

        let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("timed out waiting for OrderDenied")
            .expect("channel closed");
        let text = match event {
            ExecutionEvent::Order(ref order_event) => order_event.to_string(),
            other => panic!("Expected OrderDenied, was {other:?}"),
        };
        assert!(
            text.contains("OrderDenied") && text.contains("UNSUPPORTED_ORDER_TYPE"),
            "Expected OrderDenied with unsupported-order-type reason, was {text}",
        );
    }

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_exec_client_submit_order_list_denies_conditional_leg_on_option() {
    use nautilus_common::messages::execution::SubmitOrderList;
    use nautilus_model::orders::OrderList;

    let (addr, state) = start_test_server().await.unwrap();

    let trader_id = TraderId::from("TESTER-001");
    let account_id = AccountId::from("BYBIT-001");
    let client_id = *BYBIT_CLIENT_ID;
    let strategy_id = StrategyId::from("S-001");
    let instrument_id = InstrumentId::new(
        Symbol::from("BTC-25SEP26-86500-C-USDT-OPTION"),
        *BYBIT_VENUE,
    );

    let cache = Rc::new(RefCell::new(Cache::default()));
    add_test_account_to_cache(&cache, account_id);

    let core = ExecutionClientCore::new(
        trader_id,
        client_id,
        *BYBIT_VENUE,
        OmsType::Netting,
        account_id,
        AccountType::Margin,
        None,
        cache.clone(),
    );

    let config = create_test_demo_exec_config(addr);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_exec_event_sender(tx);

    let mut client = BybitExecutionClient::new(core, config).unwrap();
    client.connect().await.unwrap();
    client.start().unwrap();

    wait_until_async(
        || async { state.subscriptions.lock().await.len() >= 4 },
        Duration::from_secs(10),
    )
    .await;

    while tokio::time::timeout(Duration::from_millis(200), rx.recv())
        .await
        .is_ok()
    {}

    // Valid market leg + StopMarket leg on an option instrument
    let cid1 = ClientOrderId::from("test-option-list-order-1");
    let cid2 = ClientOrderId::from("test-option-list-order-2");

    let order1 = OrderAny::Market(MarketOrder::new(
        trader_id,
        strategy_id,
        instrument_id,
        cid1,
        OrderSide::Buy,
        Quantity::from("0.01"),
        TimeInForce::Gtc,
        UUID4::new(),
        UnixNanos::default(),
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
    ));
    let order2 = OrderAny::StopMarket(StopMarketOrder::new(
        trader_id,
        strategy_id,
        instrument_id,
        cid2,
        OrderSide::Sell,
        Quantity::from("0.01"),
        Price::from("1400.00"),
        TriggerType::LastPrice,
        TimeInForce::Gtc,
        None,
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

    let init1 = order1.init_event().clone();
    let init2 = order2.init_event().clone();

    cache
        .borrow_mut()
        .add_order(order1, None, Some(client_id), false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(order2, None, Some(client_id), false)
        .unwrap();

    let order_list = OrderList::new(
        OrderListId::from("test-option-list-1"),
        instrument_id,
        strategy_id,
        vec![cid1, cid2],
        UnixNanos::default(),
    );

    let cmd = SubmitOrderList::new(
        trader_id,
        Some(client_id),
        strategy_id,
        order_list,
        vec![init1, init2],
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None, // correlation_id
        None, // causation_id
    );

    client.submit_order_list(cmd).unwrap();

    // The whole list is denied: the offending StopMarket leg carries the specific
    // UNSUPPORTED_ORDER_TYPE reason while the valid leg renders ORDER_LIST_DENIED.
    let mut denied = Vec::new();

    for _ in 0..2 {
        match tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
            Ok(Some(ExecutionEvent::Order(ref event)))
                if event.to_string().contains("OrderDenied") =>
            {
                denied.push(event.to_string());
            }
            _ => break,
        }
    }

    assert_eq!(
        denied.len(),
        2,
        "Both orders should be denied when one leg is invalid"
    );

    let offender = denied
        .iter()
        .find(|text| text.contains("client_order_id=test-option-list-order-2"))
        .expect("missing denied event for invalid leg");
    assert!(
        offender.contains("UNSUPPORTED_ORDER_TYPE"),
        "offender reason was: {offender}"
    );

    let sibling = denied
        .iter()
        .find(|text| text.contains("client_order_id=test-option-list-order-1"))
        .expect("missing denied event for valid leg");
    assert!(
        sibling.contains("ORDER_LIST_DENIED"),
        "sibling reason was: {sibling}"
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_exec_client_submit_order_list_denies_incomplete_when_leg_missing() {
    use nautilus_common::messages::execution::SubmitOrderList;
    use nautilus_model::orders::OrderList;

    let (addr, state) = start_test_server().await.unwrap();
    let trader_id = TraderId::from("TESTER-001");
    let account_id = AccountId::from("BYBIT-001");
    let client_id = *BYBIT_CLIENT_ID;
    let strategy_id = StrategyId::from("S-001");
    let instrument_id = InstrumentId::new(Symbol::from("ETHUSDT-LINEAR"), *BYBIT_VENUE);

    let cache = Rc::new(RefCell::new(Cache::default()));
    add_test_account_to_cache(&cache, account_id);

    let core = ExecutionClientCore::new(
        trader_id,
        client_id,
        *BYBIT_VENUE,
        OmsType::Netting,
        account_id,
        AccountType::Margin,
        None,
        cache.clone(),
    );

    let config = create_test_demo_exec_config(addr);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_exec_event_sender(tx);

    let mut client = BybitExecutionClient::new(core, config).unwrap();
    client.connect().await.unwrap();
    client.start().unwrap();

    wait_until_async(
        || async { state.subscriptions.lock().await.len() >= 4 },
        Duration::from_secs(10),
    )
    .await;

    while tokio::time::timeout(Duration::from_millis(200), rx.recv())
        .await
        .is_ok()
    {}

    // Only the first leg is cached; the second is absent, so the whole list is incomplete
    let cid_present = ClientOrderId::from("test-incomplete-present");
    let cid_missing = ClientOrderId::from("test-incomplete-missing");

    let order_present = OrderAny::Market(MarketOrder::new(
        trader_id,
        strategy_id,
        instrument_id,
        cid_present,
        OrderSide::Buy,
        Quantity::from("0.01"),
        TimeInForce::Gtc,
        UUID4::new(),
        UnixNanos::default(),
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
    ));
    let order_missing = OrderAny::Market(MarketOrder::new(
        trader_id,
        strategy_id,
        instrument_id,
        cid_missing,
        OrderSide::Sell,
        Quantity::from("0.01"),
        TimeInForce::Gtc,
        UUID4::new(),
        UnixNanos::default(),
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
    ));

    let init_present = order_present.init_event().clone();
    let init_missing = order_missing.init_event().clone();

    cache
        .borrow_mut()
        .add_order(order_present, None, Some(client_id), false)
        .unwrap();

    let order_list = OrderList::new(
        OrderListId::from("test-incomplete-list"),
        instrument_id,
        strategy_id,
        vec![cid_present, cid_missing],
        UnixNanos::default(),
    );

    let cmd = SubmitOrderList::new(
        trader_id,
        Some(client_id),
        strategy_id,
        order_list,
        vec![init_present, init_missing],
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None, // correlation_id
        None, // causation_id
    );

    client.submit_order_list(cmd).unwrap();

    // The missing leg cannot emit (absent from the cache); the cached leg reports the list cause
    let event = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("timed out waiting for OrderDenied")
        .expect("channel closed");
    let text = match event {
        ExecutionEvent::Order(ref order_event) => order_event.to_string(),
        other => panic!("Expected OrderDenied, was {other:?}"),
    };
    assert!(
        text.contains("client_order_id=test-incomplete-present")
            && text.contains("ORDER_LIST_INCOMPLETE"),
        "Expected ORDER_LIST_INCOMPLETE for the cached leg, was {text}",
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_exec_client_submit_order_list_denies_closed_leg() {
    use nautilus_common::messages::execution::SubmitOrderList;
    use nautilus_model::orders::OrderList;

    let (addr, state) = start_test_server().await.unwrap();
    let trader_id = TraderId::from("TESTER-001");
    let account_id = AccountId::from("BYBIT-001");
    let client_id = *BYBIT_CLIENT_ID;
    let strategy_id = StrategyId::from("S-001");
    let instrument_id = InstrumentId::new(Symbol::from("ETHUSDT-LINEAR"), *BYBIT_VENUE);

    let cache = Rc::new(RefCell::new(Cache::default()));
    add_test_account_to_cache(&cache, account_id);

    let core = ExecutionClientCore::new(
        trader_id,
        client_id,
        *BYBIT_VENUE,
        OmsType::Netting,
        account_id,
        AccountType::Margin,
        None,
        cache.clone(),
    );

    let config = create_test_demo_exec_config(addr);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_exec_event_sender(tx);

    let mut client = BybitExecutionClient::new(core, config).unwrap();
    client.connect().await.unwrap();
    client.start().unwrap();

    wait_until_async(
        || async { state.subscriptions.lock().await.len() >= 4 },
        Duration::from_secs(10),
    )
    .await;

    while tokio::time::timeout(Duration::from_millis(200), rx.recv())
        .await
        .is_ok()
    {}

    let cid_open = ClientOrderId::from("test-closed-leg-open");
    let cid_closed = ClientOrderId::from("test-closed-leg-closed");

    let order_open = OrderAny::Market(MarketOrder::new(
        trader_id,
        strategy_id,
        instrument_id,
        cid_open,
        OrderSide::Buy,
        Quantity::from("0.01"),
        TimeInForce::Gtc,
        UUID4::new(),
        UnixNanos::default(),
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
    ));
    let mut order_closed = OrderAny::Market(MarketOrder::new(
        trader_id,
        strategy_id,
        instrument_id,
        cid_closed,
        OrderSide::Sell,
        Quantity::from("0.01"),
        TimeInForce::Gtc,
        UUID4::new(),
        UnixNanos::default(),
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
    ));

    let init_open = order_open.init_event().clone();
    let init_closed = order_closed.init_event().clone();

    // Deny the second leg before submission so it is closed when the list is processed
    order_closed
        .apply(OrderEventAny::Denied(OrderDenied::new(
            trader_id,
            strategy_id,
            instrument_id,
            cid_closed,
            Ustr::from("closed before submission"),
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        )))
        .unwrap();

    cache
        .borrow_mut()
        .add_order(order_open, None, Some(client_id), false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(order_closed, None, Some(client_id), false)
        .unwrap();

    let order_list = OrderList::new(
        OrderListId::from("test-closed-leg-list"),
        instrument_id,
        strategy_id,
        vec![cid_open, cid_closed],
        UnixNanos::default(),
    );

    let cmd = SubmitOrderList::new(
        trader_id,
        Some(client_id),
        strategy_id,
        order_list,
        vec![init_open, init_closed],
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None, // correlation_id
        None, // causation_id
    );

    client.submit_order_list(cmd).unwrap();

    let mut denied = Vec::new();

    for _ in 0..2 {
        match tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
            Ok(Some(ExecutionEvent::Order(ref event)))
                if event.to_string().contains("OrderDenied") =>
            {
                denied.push(event.to_string());
            }
            _ => break,
        }
    }

    assert_eq!(denied.len(), 2, "Both legs should be denied: {denied:?}");

    let offender = denied
        .iter()
        .find(|text| text.contains("client_order_id=test-closed-leg-closed"))
        .expect("missing denied event for closed leg");
    assert!(
        offender.contains("VALIDATION_FAILED") && offender.contains("cannot submit closed order"),
        "closed-leg reason was: {offender}"
    );

    let sibling = denied
        .iter()
        .find(|text| text.contains("client_order_id=test-closed-leg-open"))
        .expect("missing denied event for open leg");
    assert!(
        sibling.contains("ORDER_LIST_DENIED"),
        "sibling reason was: {sibling}"
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::boolean(json!(true), "was not a string or number")]
#[case::null(json!(null), "was not a string or number")]
#[case::zero(json!(0), "was not a positive value")]
#[case::not_a_number(json!("abc"), "invalid 'amount'")]
#[tokio::test]
async fn test_query_account_repay_action_rejects_invalid_amount(
    #[case] amount: Value,
    #[case] expected_message: &str,
) {
    let (mut client, mut rx, state) = start_connected_client().await;

    while tokio::time::timeout(Duration::from_millis(200), rx.recv())
        .await
        .is_ok()
    {}

    let params = margin_params(&[
        ("action", json!("REPAY")),
        ("coin", json!("ETH")),
        ("amount", amount),
    ]);
    client.query_account(margin_query_account(params)).unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timed out waiting for repay result")
        .expect("channel closed");

    let data = as_margin_data(&event);
    let result = data
        .data
        .as_any()
        .downcast_ref::<BybitMarginRepayResult>()
        .expect("repay result payload");
    assert_eq!(result.coin, "ETH");
    assert!(!result.success);
    assert!(
        result.message.contains(expected_message),
        "was: {}",
        result.message
    );

    assert!(
        state.no_convert_repay_bodies.lock().await.is_empty(),
        "a repay with an invalid amount must not reach the venue or repay all",
    );

    client.disconnect().await.unwrap();
}
