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

//! Integration tests for the Ax HTTP client using a mock Axum server.

use std::{
    collections::HashMap,
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{Router, extract::Query, http::StatusCode, response::Json, routing::get};
use jiff::civil::Date;
use nautilus_architect_ax::{
    common::{
        enums::{AxCandleWidth, AxEnvironment, AxOrderStatus, AxTimeInForce},
        parse::ax_timestamp_stn_to_unix_nanos,
    },
    http::{
        client::{AxHttpClient, AxRawHttpClient},
        error::AxHttpError,
        query::{
            GetFillsParams, GetFundingRatesParams, GetFundingSlotsParams, GetOrdersParams,
            GetUnderlyingPricesParams,
        },
    },
};
use nautilus_common::{
    messages::data::{DataResponse, TradesResponse},
    testing::wait_until_async,
};
use nautilus_core::{UUID4, UnixNanos};
use nautilus_model::{
    enums::{OrderSide, OrderStatus, OrderType, TimeInForce},
    identifiers::{AccountId, ClientId, ClientOrderId, InstrumentId, VenueOrderId},
    instruments::{Instrument, InstrumentAny},
    types::{Currency, Price},
};
use nautilus_network::http::HttpClient;
use nautilus_testkit::http::assert_http_redirect_rejected;
use rstest::rstest;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use ustr::Ustr;

use crate::common::server::{
    create_test_instrument, start_test_server as start_common_test_server,
};

#[derive(Clone, Copy, Debug)]
enum RequiredInstrumentCachePath {
    BookSnapshot,
    Trades,
    Bars,
}

#[derive(Clone, Copy, Debug)]
enum ReportFamily {
    OpenOrders,
    HistoricalOrders,
    Fills,
    Positions,
}

async fn set_report_payload(
    state: &crate::common::server::TestServerState,
    family: ReportFamily,
    symbol: &str,
) {
    match family {
        ReportFamily::OpenOrders => {
            let first = json!({
                "tn": 500_000_000,
                "ts": 1_704_067_200,
                "d": "B",
                "o": "ACCEPTED",
                "oid": "OID-UNCACHED-1",
                "p": "1.08400",
                "q": 100,
                "rq": 100,
                "s": symbol,
                "tif": "GTC",
                "u": "u",
                "xq": 0,
                "cid": null,
                "tag": null,
                "po": true
            });
            let mut second = first.clone();
            second["oid"] = json!("OID-UNCACHED-2");
            second["tn"] = json!(600_000_000);
            *state.open_orders_payload.lock().await = Some(json!({
                "orders": [first, second]
            }));
        }
        ReportFamily::HistoricalOrders => {
            let first = json!({
                "ts": 1_704_067_200,
                "tn": 500_000_000,
                "oid": "OID-UNCACHED-1",
                "aid": "account-1",
                "u": "u",
                "s": symbol,
                "p": "1.08400",
                "q": 100,
                "xq": 100,
                "rq": 0,
                "o": "FILLED",
                "d": "B",
                "tif": "IOC",
                "cid": null,
                "r": null,
                "tag": null,
                "txt": null,
                "po": false
            });
            let mut second = first.clone();
            second["oid"] = json!("OID-UNCACHED-2");
            second["tn"] = json!(600_000_000);
            *state.orders_payload.lock().await = Some(json!({
                "orders": [first, second]
            }));
        }
        ReportFamily::Fills => {
            let first = json!({
                "trade_id": "T-UNCACHED-1",
                "order_id": "OID-UNCACHED-1",
                "fee": "0.10",
                "is_taker": true,
                "is_block_trade": false,
                "is_final_settlement": false,
                "price": "1.08410",
                "quantity": 100,
                "side": "B",
                "symbol": symbol,
                "timestamp": "2024-01-01T00:00:00Z",
                "account_id": "account-1"
            });
            let mut second = first.clone();
            second["trade_id"] = json!("T-UNCACHED-2");
            second["order_id"] = json!("OID-UNCACHED-2");
            *state.fills_payload.lock().await = Some(json!({
                "fills": [first, second]
            }));
        }
        ReportFamily::Positions => {
            let first = json!({
                "account_id": "account-1",
                "symbol": symbol,
                "signed_quantity": 100,
                "signed_cost_basis": "108.40",
                "timestamp": "2024-01-01T00:00:00Z",
                "realized_pnl": "1.25"
            });
            let mut second = first.clone();
            second["signed_quantity"] = json!(-50);
            second["signed_cost_basis"] = json!("-54.20");
            *state.positions_payload.lock().await = Some(json!({
                "positions": [first, second]
            }));
        }
    }
}

async fn request_report_instrument_ids(
    client: &AxHttpClient,
    family: ReportFamily,
) -> anyhow::Result<Vec<InstrumentId>> {
    let account_id = AccountId::from("AX-001");
    let instrument_ids = match family {
        ReportFamily::OpenOrders => client
            .request_order_status_reports(account_id, None::<fn(u64) -> Option<ClientOrderId>>)
            .await?
            .into_iter()
            .map(|report| report.instrument_id)
            .collect(),
        ReportFamily::HistoricalOrders => client
            .request_historical_order_status_reports(
                account_id,
                None,
                None,
                None::<fn(u64) -> Option<ClientOrderId>>,
            )
            .await?
            .into_iter()
            .map(|report| report.instrument_id)
            .collect(),
        ReportFamily::Fills => client
            .request_fill_reports(account_id, None, None)
            .await?
            .into_iter()
            .map(|report| report.instrument_id)
            .collect(),
        ReportFamily::Positions => client
            .request_position_reports(account_id)
            .await?
            .into_iter()
            .map(|report| report.instrument_id)
            .collect(),
    };
    Ok(instrument_ids)
}

/// Wait for the test server to be ready by polling a health endpoint.
async fn wait_for_server(addr: SocketAddr, path: &str) {
    let health_url = format!("http://{addr}{path}");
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
}

fn manifest_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn load_test_data(filename: &str) -> Value {
    let path = manifest_path().join("test_data").join(filename);
    let content = std::fs::read_to_string(path).unwrap();
    serde_json::from_str(&content).unwrap()
}

async fn handle_underlying_prices(
    Query(params): Query<GetUnderlyingPricesParams>,
) -> Result<Json<Value>, StatusCode> {
    if params.limit != Some(1) || params.sort_ts.as_deref() != Some("desc") {
        return Err(StatusCode::BAD_REQUEST);
    }

    let mut payload = load_test_data("http_get_underlying_prices.json");
    match params.symbol.as_str() {
        "XAU-PERP" => payload["underlying_prices"] = json!([]),
        // Keeps the captured SPY-PERP rows to model a response for another symbol
        "NVDA-PERP" => {}
        symbol => {
            for row in payload["underlying_prices"].as_array_mut().unwrap() {
                row["symbol"] = json!(symbol);
            }
        }
    }

    Ok(Json(payload))
}

async fn handle_funding_rates(
    Query(params): Query<GetFundingRatesParams>,
) -> Json<serde_json::Value> {
    let mut rates = (0..101)
        .map(|index| {
            json!({
                "symbol": params.symbol,
                "timestamp_ns": index,
                "funding_rate": "0.0001",
                "funding_amount": "0.10",
                "benchmark_price": "1.0845",
                "settlement_price": "1.0846"
            })
        })
        .collect::<Vec<_>>();

    if params.sort_ts.as_deref() == Some("desc") {
        rates.reverse();
    }
    let total_count = rates.len();
    let offset = params
        .cursor
        .as_deref()
        .and_then(|cursor| cursor.parse::<usize>().ok())
        .unwrap_or(0);
    let limit = params.limit.unwrap_or(100).max(0) as usize;
    let page = rates
        .into_iter()
        .skip(offset)
        .take(limit)
        .collect::<Vec<_>>();
    let next_offset = offset + page.len();
    let next_cursor = (next_offset < total_count).then(|| next_offset.to_string());

    Json(json!({
        "funding_rates": page,
        "total_count": total_count,
        "limit": limit,
        "next_cursor": next_cursor,
    }))
}

async fn handle_repeated_funding_cursor(
    Query(params): Query<GetFundingRatesParams>,
) -> Json<serde_json::Value> {
    let timestamp_ns = i64::from(params.cursor.is_some());

    Json(json!({
        "funding_rates": [{
            "symbol": params.symbol,
            "timestamp_ns": timestamp_ns,
            "funding_rate": "0.0001",
            "funding_amount": "0.10",
            "benchmark_price": "1.0845",
            "settlement_price": "1.0846"
        }],
        "limit": 1,
        "next_cursor": "same",
    }))
}

async fn handle_funding_slots(Query(params): Query<GetFundingSlotsParams>) -> Json<Value> {
    let mut payload = load_test_data("http_get_funding_slots.json");
    payload["symbol"] = json!(params.symbol.as_str());
    if let Some(date) = params.date {
        payload["date"] = json!(date);
    }
    Json(payload)
}

async fn handle_empty_open_orders_page() -> Json<serde_json::Value> {
    Json(json!({
        "orders": [],
        "total_count": 1,
        "limit": 100,
        "offset": 0,
    }))
}

fn create_base_router() -> Router {
    Router::new()
        .route(
            "/instruments",
            get(|| async { Json(load_test_data("http_get_instruments.json")) }),
        )
        .route(
            "/instrument",
            get(|| async {
                let data = load_test_data("http_get_instruments.json");
                let instruments = data["instruments"].as_array().unwrap();
                Json(instruments[0].clone())
            }),
        )
        .route(
            "/balances",
            get(|| async { Json(load_test_data("http_get_balances.json")) }),
        )
        .route(
            "/positions",
            get(|| async { Json(load_test_data("http_get_positions.json")) }),
        )
        .route(
            "/whoami",
            get(|| async { Json(load_test_data("http_get_whoami.json")) }),
        )
        .route(
            "/book",
            get(|| async { Json(load_test_data("http_get_book.json")) }),
        )
        .route(
            "/tickers",
            get(|| async {
                Json(json!({
                    "limit": 100,
                    "offset": 0,
                    "total_count": 1,
                    "tickers": [
                        {
                            "s": "BTC-PERP",
                            "bp": "45000.00",
                            "ap": "45001.00",
                            "p": "45000.50",
                            "m": "45000.25",
                            "q": 1,
                            "v": 1_000_000,
                            "oi": 10,
                            "ts": 1_705_314_600,
                            "tn": 0
                        }
                    ]
                }))
            }),
        )
        .route(
            "/ticker",
            get(|| async {
                Json(json!({
                    "ticker": {
                        "s": "BTC-PERP",
                        "bp": "45000.00",
                        "ap": "45001.00",
                        "p": "45000.50",
                        "m": "45000.25",
                        "q": 1,
                        "v": 1_000_000,
                        "oi": 10,
                        "ts": 1_705_314_600,
                        "tn": 0
                    }
                }))
            }),
        )
        .route("/underlying-prices", get(handle_underlying_prices))
        .route("/funding-rates", get(handle_funding_rates))
        .route("/funding-slots", get(handle_funding_slots))
}

fn create_router() -> Router {
    create_base_router().route(
        "/risk-snapshot",
        get(|| async { Json(load_test_data("http_get_risk_snapshot.json")) }),
    )
}

async fn start_test_server() -> SocketAddr {
    let addr = start_server(create_router()).await;
    wait_for_server(addr, "/instruments").await;
    addr
}

async fn start_test_server_without_risk_snapshot() -> SocketAddr {
    let router = create_base_router().route(
        "/risk-snapshot",
        get(|| async {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "risk engine unavailable"})),
            )
        }),
    );

    let addr = start_server(router).await;
    wait_for_server(addr, "/instruments").await;
    addr
}

async fn start_test_server_with_rejected_order_status() -> SocketAddr {
    let router = create_base_router().route(
        "/order-status",
        get(|| async {
            Json(json!({
                "status": {
                    "symbol": "EURUSD-PERP",
                    "order_id": "O-REJECTED-1",
                    "state": "REJECTED",
                    "clord_id": null,
                    "filled_quantity": 0,
                    "remaining_quantity": 100,
                    "reject_reason": "PRICE_OUT_OF_BOUNDS",
                    "reject_message": null
                }
            }))
        }),
    );

    let addr = start_server(router).await;
    wait_for_server(addr, "/instruments").await;
    addr
}

async fn start_server(router: Router) -> SocketAddr {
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
async fn test_raw_http_get_instruments_returns_data() {
    let addr = start_test_server().await;
    let base_url = format!("http://{addr}");

    let client = AxRawHttpClient::new(Some(base_url), None, 60, 3, 1000, 10_000, None).unwrap();

    let response = client.get_instruments().await.unwrap();

    assert_eq!(response.instruments.len(), 3);
    assert_eq!(response.instruments[0].symbol, "EURUSD-PERP");
    assert_eq!(response.instruments[1].symbol, "XAU-PERP");
    assert_eq!(response.instruments[2].symbol, "NVDA-PERP");
}

#[rstest]
#[tokio::test]
async fn test_raw_http_get_instrument_returns_data() {
    let addr = start_test_server().await;
    let base_url = format!("http://{addr}");

    let client = AxRawHttpClient::new(Some(base_url), None, 60, 3, 1000, 10_000, None).unwrap();

    // Mock server returns first instrument from list (EURUSD-PERP)
    let instrument = client
        .get_instrument(Ustr::from("EURUSD-PERP"))
        .await
        .unwrap();

    assert_eq!(instrument.symbol, "EURUSD-PERP");
    assert_eq!(instrument.tick_size, dec!(0.0001));
}

#[rstest]
#[tokio::test]
async fn test_raw_http_get_balances_returns_data() {
    let addr = start_test_server().await;
    let base_url = format!("http://{addr}");

    let client = AxRawHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        None,
        60,
        3,
        1000,
        10_000,
        None,
    )
    .unwrap();
    client.set_session_token("test_session_token".into());

    let response = client.get_balances().await.unwrap();

    assert_eq!(response.balances.len(), 3);
    assert_eq!(response.balances[0].symbol, "USD");
    assert_eq!(response.balances[0].amount, dec!(100000.50));
    assert_eq!(response.balances[1].symbol, "BTC");
    assert_eq!(response.balances[1].amount, dec!(1.25));
    assert_eq!(response.balances[2].symbol, "ETH");
    assert_eq!(response.balances[2].amount, dec!(15.5));
}

#[rstest]
#[tokio::test]
async fn test_raw_http_get_positions_returns_data() {
    let addr = start_test_server().await;
    let base_url = format!("http://{addr}");

    let client = AxRawHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        None,
        60,
        3,
        1000,
        10_000,
        None,
    )
    .unwrap();
    client.set_session_token("test_session_token".into());

    let response = client.get_positions().await.unwrap();

    assert_eq!(response.positions.len(), 2);
    assert_eq!(response.positions[0].symbol, "BTC-PERP");
    assert_eq!(response.positions[0].signed_quantity, 2);
    assert_eq!(response.positions[0].signed_cost_basis, dec!(90000.00));
    assert_eq!(response.positions[1].symbol, "ETH-PERP");
    assert_eq!(response.positions[1].signed_quantity, -5);
}

#[rstest]
#[tokio::test]
async fn test_raw_http_get_tickers_returns_data() {
    let addr = start_test_server().await;
    let base_url = format!("http://{addr}");

    let client = AxRawHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        None,
        60,
        3,
        1000,
        10_000,
        None,
    )
    .unwrap();
    client.set_session_token("test_session_token".into());

    let response = client.get_tickers().await.unwrap();

    assert_eq!(response.tickers.len(), 1);
    assert_eq!(response.total_count, 1);
    let ticker = &response.tickers[0];
    assert_eq!(ticker.symbol, "BTC-PERP");
    assert_eq!(ticker.bid, Some(dec!(45000.00)));
    assert_eq!(ticker.ask, Some(dec!(45001.00)));
    assert_eq!(ticker.last, Some(dec!(45000.50)));
    assert_eq!(ticker.mark, Some(dec!(45000.25)));
}

#[rstest]
#[tokio::test]
async fn test_raw_http_get_ticker_returns_data() {
    let addr = start_test_server().await;
    let base_url = format!("http://{addr}");

    let client = AxRawHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(base_url),
        None,
        60,
        3,
        1000,
        10_000,
        None,
    )
    .unwrap();
    client.set_session_token("test_session_token".into());

    let ticker = client.get_ticker(Ustr::from("BTC-PERP")).await.unwrap();

    assert_eq!(ticker.symbol, "BTC-PERP");
    assert_eq!(ticker.bid, Some(dec!(45000.00)));
    assert_eq!(ticker.ask, Some(dec!(45001.00)));
}

#[rstest]
#[case::credentials(true)]
#[case::session_token(false)]
#[tokio::test]
async fn test_raw_http_client_rejects_redirects(#[case] credentials: bool) {
    assert_http_redirect_rejected(|url| async move {
        let client = if credentials {
            AxRawHttpClient::with_credentials(
                "key".into(),
                "secret".into(),
                Some(url),
                None,
                3,
                0,
                1,
                1,
                None,
            )
            .unwrap()
        } else {
            AxRawHttpClient::new(Some(url), None, 3, 0, 1, 1, None).unwrap()
        };

        match client.get_instruments().await {
            Err(AxHttpError::UnexpectedStatus { status, .. }) => status,
            Ok(_) => panic!("Expected redirect response to be rejected"),
            Err(e) => panic!("Expected unexpected-status error, was {e}"),
        }
    })
    .await;
}

#[rstest]
#[tokio::test]
async fn test_domain_http_request_account_state_applies_risk_snapshot() {
    let addr = start_test_server().await;
    let base_url = format!("http://{addr}");

    let client = AxHttpClient::new(Some(base_url), None, 60, 3, 1000, 10_000, None).unwrap();
    client.set_session_token("test_session_token".into());

    let state = client
        .request_account_state(AccountId::from("AX-001"))
        .await
        .unwrap();

    let usd = state
        .balances
        .iter()
        .find(|b| b.total.currency == Currency::USD())
        .unwrap();
    assert_eq!(usd.total.as_decimal(), dec!(100000.50));
    assert_eq!(usd.locked.as_decimal(), dec!(7000.00));
    assert_eq!(usd.free.as_decimal(), dec!(93000.50));

    assert_eq!(state.margins.len(), 1);
    assert_eq!(state.margins[0].initial.as_decimal(), dec!(7000.00));
    assert_eq!(state.margins[0].maintenance.as_decimal(), dec!(3500.00));
}

#[rstest]
#[tokio::test]
async fn test_domain_http_request_account_state_falls_back_without_risk_snapshot() {
    let addr = start_test_server_without_risk_snapshot().await;
    let base_url = format!("http://{addr}");

    let client = AxHttpClient::new(Some(base_url), None, 60, 0, 1000, 10_000, None).unwrap();
    client.set_session_token("test_session_token".into());

    let state = client
        .request_account_state(AccountId::from("AX-001"))
        .await
        .unwrap();

    let usd = state
        .balances
        .iter()
        .find(|b| b.total.currency == Currency::USD())
        .unwrap();
    assert_eq!(usd.total.as_decimal(), dec!(100000.50));
    assert_eq!(usd.locked.as_decimal(), Decimal::ZERO);
    assert_eq!(usd.free.as_decimal(), dec!(100000.50));
    assert!(state.margins.is_empty());
}

#[rstest]
#[tokio::test]
async fn test_domain_http_request_order_status_carries_reject_reason() {
    let addr = start_test_server_with_rejected_order_status().await;
    let base_url = format!("http://{addr}");

    let client = AxHttpClient::new(
        Some(base_url.clone()),
        Some(base_url),
        60,
        0,
        1000,
        10_000,
        None,
    )
    .unwrap();
    client.set_session_token("test_session_token".into());

    let report = client
        .request_order_status(
            AccountId::from("AX-001"),
            InstrumentId::from("EURUSD-PERP.AX"),
            None,
            Some(VenueOrderId::from("O-REJECTED-1")),
            Some(OrderSide::Buy),
            OrderType::Limit,
            TimeInForce::Gtc,
        )
        .await
        .unwrap();

    assert_eq!(report.order_status, OrderStatus::Rejected);
    assert_eq!(
        report.cancel_reason,
        Some("PRICE_OUT_OF_BOUNDS".to_string())
    );
}

#[rstest]
#[case("CANCELED", 0, true, OrderStatus::Canceled)]
#[case("CANCELED", 50, true, OrderStatus::Canceled)]
#[case("EXPIRED", 0, true, OrderStatus::Expired)]
#[case("REJECTED", 0, true, OrderStatus::Rejected)]
#[case("REPLACED", 0, true, OrderStatus::Canceled)]
#[case("CANCELED", 0, false, OrderStatus::Canceled)]
#[tokio::test]
async fn test_domain_http_terminal_order_status_preserves_original_quantity(
    #[case] state: &str,
    #[case] filled: u64,
    #[case] history_available: bool,
    #[case] expected_status: OrderStatus,
) {
    let mut status = load_test_data("captured/order-status-canceled.json");
    status["status"]["state"] = state.into();
    status["status"]["filled_quantity"] = filled.into();
    let order_id = status["status"]["order_id"].as_str().unwrap().to_string();
    let mut history = load_test_data("captured/orders-live.json");
    history["orders"]
        .as_array_mut()
        .unwrap()
        .retain(|order| history_available && order["oid"].as_str() == Some(order_id.as_str()));

    if history_available {
        assert_eq!(history["orders"].as_array().unwrap().len(), 1);
        history["orders"][0]["q"] = 200.into();
        history["orders"][0]["xq"] = filled.into();
    }

    let expected_order_id = order_id.clone();

    let router = create_base_router()
        .route("/order-status", get(move || async move { Json(status) }))
        .route(
            "/orders",
            get(
                move |Query(params): Query<HashMap<String, String>>| async move {
                    assert_eq!(params.get("order_id"), Some(&expected_order_id));
                    assert_eq!(params.get("limit").map(String::as_str), Some("1"));
                    Json(history)
                },
            ),
        );

    let addr = start_server(router).await;
    let base_url = format!("http://{addr}");
    let client = AxHttpClient::new(
        Some(base_url.clone()),
        Some(base_url),
        60,
        0,
        1000,
        10_000,
        None,
    )
    .unwrap();
    client.set_session_token("test_session_token".into());

    let result = client
        .request_order_status(
            AccountId::from("AX-001"),
            InstrumentId::from("EURUSD-PERP.AX"),
            Some(ClientOrderId::from("O-TERMINAL")),
            Some(VenueOrderId::from(order_id)),
            Some(OrderSide::Buy),
            OrderType::Limit,
            TimeInForce::Gtc,
        )
        .await;

    if history_available {
        let report = result.unwrap();
        assert_eq!(report.order_status, expected_status);
        assert_eq!(report.quantity.as_decimal(), dec!(200));
        assert_eq!(report.filled_qty.as_decimal(), Decimal::from(filled));
        assert_eq!(
            report.client_order_id,
            Some(ClientOrderId::from("O-TERMINAL"))
        );
    } else {
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("original quantity")
        );
    }
}

#[rstest]
#[tokio::test]
async fn test_domain_http_request_account_fees_uses_first_of_several_accounts() {
    // AX resolves the first account when a request carries no explicit selector
    let client = start_whoami_server(json!([
        whoami_account("01JBXR-7QK2-0000", "0.0002", "0.0025"),
        whoami_account("01JBXR-7QK2-0001", "0.0009", "0.0009"),
    ]))
    .await;

    let (maker_fee, taker_fee) = client.request_account_fees().await.unwrap();

    assert_eq!(maker_fee, dec!(0.0002));
    assert_eq!(taker_fee, dec!(0.0025));
}

#[rstest]
#[tokio::test]
async fn test_domain_http_request_account_fees_rejects_empty_accounts() {
    let client = start_whoami_server(json!([])).await;

    let error = client.request_account_fees().await.unwrap_err();

    assert_eq!(
        error.to_string(),
        "AX whoami returned no accounts to resolve fees from"
    );
}

#[rstest]
#[tokio::test]
async fn test_domain_http_request_account_fees_rejects_absent_rates() {
    // An absent rate must abort rather than resolve to zero, which is a valid rate
    let mut account = whoami_account("01JBXR-7QK2-0000", "0.0002", "0.0025");
    account["taker_fee"] = json!("");
    let client = start_whoami_server(json!([account])).await;

    let error = client.request_account_fees().await.unwrap_err();

    assert_eq!(
        error.to_string(),
        "AX whoami account 01JBXR-7QK2-0000 supplied no fee rates"
    );
}

#[rstest]
#[tokio::test]
async fn test_domain_http_request_account_fees_accepts_zero_rates() {
    // A promotional account can legitimately carry a zero maker rate
    let client =
        start_whoami_server(json!([whoami_account("01JBXR-7QK2-0000", "0", "0.0025")])).await;

    let (maker_fee, taker_fee) = client.request_account_fees().await.unwrap();

    assert_eq!(maker_fee, Decimal::ZERO);
    assert_eq!(taker_fee, dec!(0.0025));
}

async fn start_whoami_server(accounts: Value) -> AxHttpClient {
    let response = json!({
        "id": "01JBXR-7QK2-0000",
        "username": "trader@example.com",
        "created_at": "2025-12-18T02:20:42.675817Z",
        "is_admin": false,
        "require_2fa": false,
        "accounts": accounts,
    });
    let router = Router::new().route("/whoami", get(|| async move { Json(response) }));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    wait_for_server(addr, "/whoami").await;

    let base_url = format!("http://{addr}");
    let client = AxHttpClient::new(Some(base_url), None, 60, 0, 1000, 10_000, None).unwrap();
    client.set_session_token("test_session_token".into());
    client
}

fn whoami_account(id: &str, maker_fee: &str, taker_fee: &str) -> Value {
    json!({
        "id": id,
        "name": "trader@example.com",
        "is_close_only": false,
        "maker_fee": maker_fee,
        "taker_fee": taker_fee,
        "can_list": true,
        "can_read": true,
        "can_set_limits": true,
        "can_reduce_or_close": true,
        "can_trade": true,
    })
}

#[rstest]
#[tokio::test]
async fn test_domain_http_request_book_snapshot_composes_event_timestamp() {
    let addr = start_test_server().await;
    let base_url = format!("http://{addr}");

    let client = AxHttpClient::new(Some(base_url), None, 60, 3, 1000, 10_000, None).unwrap();
    client.set_session_token("test_session_token".into());

    let symbol = Ustr::from("EURUSD-PERP");
    let instrument = client.request_instrument(symbol).await.unwrap();
    client.cache_instrument(instrument);

    let book = client.request_book_snapshot(symbol, None).await.unwrap();

    // Fixture carries ts=1704067200 and tn=500000000
    assert_eq!(book.ts_last, UnixNanos::from(1_704_067_200_500_000_000_u64));
    assert_eq!(book.instrument_id, InstrumentId::from("EURUSD-PERP.AX"));
}

#[rstest]
#[tokio::test]
async fn test_domain_http_request_book_snapshot_rejects_unrepresentable_price() {
    // A price beyond the fixed-point range must surface an error rather than silently
    // falling back to a wire-precision price
    let router = Router::new()
        .route(
            "/instrument",
            get(|| async {
                let data = load_test_data("http_get_instruments.json");
                Json(data["instruments"][0].clone())
            }),
        )
        .route(
            "/book",
            get(|| async {
                let mut data = load_test_data("http_get_book.json");
                data["book"]["b"][0]["p"] = json!("999999999999999999999999999");
                Json(data)
            }),
        );
    let addr = start_server(router).await;
    let base_url = format!("http://{addr}");

    let client = AxHttpClient::new(Some(base_url), None, 60, 3, 1000, 10_000, None).unwrap();
    client.set_session_token("test_session_token".into());
    let symbol = Ustr::from("EURUSD-PERP");
    let instrument = client.request_instrument(symbol).await.unwrap();
    client.cache_instrument(instrument);

    let error = client
        .request_book_snapshot(symbol, None)
        .await
        .expect_err("unrepresentable price should error");

    assert!(
        error
            .to_string()
            .contains("Failed to convert AX book bid price"),
        "unexpected error: {error}"
    );
}

#[rstest]
#[tokio::test]
async fn test_domain_http_request_instrument_returns_nautilus_type() {
    let addr = start_test_server().await;
    let base_url = format!("http://{addr}");

    let client = AxHttpClient::new(Some(base_url), None, 60, 3, 1000, 10_000, None).unwrap();

    // Mock server returns first instrument (EURUSD-PERP) regardless of request
    let instrument = client
        .request_instrument(Ustr::from("EURUSD-PERP"))
        .await
        .unwrap();

    match instrument {
        InstrumentAny::PerpetualContract(perp) => {
            assert_eq!(perp.id.symbol.as_str(), "EURUSD-PERP");
            assert_eq!(perp.id.venue.as_str(), "AX");
            assert_eq!(perp.price_precision, 4);
            assert_eq!(perp.price_increment.as_decimal(), dec!(0.0001));
            assert_eq!(perp.quote_currency.code, "USD");
            assert_eq!(perp.margin_init, dec!(0.08));
            assert_eq!(perp.margin_maint, dec!(0.04));
        }
        _ => panic!("Expected PerpetualContract instrument"),
    }
}

#[rstest]
#[tokio::test]
async fn test_domain_http_cache_instruments() {
    let addr = start_test_server().await;
    let base_url = format!("http://{addr}");

    let client = AxHttpClient::new(Some(base_url), None, 60, 3, 1000, 10_000, None).unwrap();

    assert!(!client.is_initialized());

    let instruments = client.request_instruments().await.unwrap();
    client.cache_instruments(&instruments);

    assert!(client.is_initialized());

    let cached_symbols = client.get_cached_symbols();
    assert_eq!(cached_symbols.len(), 3);
    assert!(cached_symbols.iter().any(|i| i == "EURUSD-PERP"));
    assert!(cached_symbols.iter().any(|i| i == "XAU-PERP"));
    assert!(cached_symbols.iter().any(|i| i == "NVDA-PERP"));
}

#[rstest]
#[tokio::test]
async fn test_domain_http_request_instruments_skips_delisted() {
    let (addr, state) = start_common_test_server().await.unwrap();
    let mut payload = load_test_data("http_get_instruments.json");
    payload["instruments"][1]["delisted_at"] = json!("2026-11-30T21:00:00Z");
    *state.instruments_payload.lock().await = Some(payload);
    let base_url = format!("http://{addr}");
    let client = AxHttpClient::new(Some(base_url), None, 60, 3, 1000, 10_000, None).unwrap();

    let instruments = client.request_instruments().await.unwrap();

    let instrument_ids: Vec<InstrumentId> = instruments.iter().map(|i| i.id()).collect();
    assert_eq!(
        instrument_ids,
        vec![
            InstrumentId::from("EURUSD-PERP.AX"),
            InstrumentId::from("NVDA-PERP.AX")
        ]
    );
}

#[rstest]
#[tokio::test]
async fn test_domain_http_get_cached_instrument() {
    let addr = start_test_server().await;
    let base_url = format!("http://{addr}");

    let client = AxHttpClient::new(Some(base_url), None, 60, 3, 1000, 10_000, None).unwrap();

    let instruments = client.request_instruments().await.unwrap();
    client.cache_instruments(&instruments);

    let eurusd_symbol = Ustr::from("EURUSD-PERP");
    let cached = client.get_instrument(&eurusd_symbol);
    assert!(cached.is_some());

    let xau_symbol = Ustr::from("XAU-PERP");
    let cached = client.get_instrument(&xau_symbol);
    assert!(cached.is_some());

    let unknown_symbol = Ustr::from("UNKNOWN-PERP");
    let cached = client.get_instrument(&unknown_symbol);
    assert!(cached.is_none());
}

#[rstest]
#[tokio::test]
async fn test_domain_http_request_index_price_returns_latest() {
    let addr = start_test_server().await;
    let base_url = format!("http://{addr}");
    let client = AxHttpClient::new(Some(base_url), None, 60, 3, 1000, 10_000, None).unwrap();
    client.set_session_token("test_session_token".into());
    let instruments = client.request_instruments().await.unwrap();
    client.cache_instruments(&instruments);
    let instrument_id = InstrumentId::from("EURUSD-PERP.AX");

    let update = client
        .request_index_price(instrument_id)
        .await
        .unwrap()
        .expect("latest underlying price");
    let missing = client
        .request_index_price(InstrumentId::from("XAU-PERP.AX"))
        .await
        .unwrap();

    assert_eq!(update.instrument_id, instrument_id);
    assert_eq!(update.value, Price::from("739.1600"));
    assert_eq!(update.ts_event.as_u64(), 1_796_160_840_000_000_000);
    assert!(missing.is_none());
}

#[rstest]
#[tokio::test]
async fn test_domain_http_request_index_price_uses_instrument_cached_at_response() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());

    let router = Router::new()
        .route(
            "/instruments",
            get(|| async { Json(load_test_data("http_get_instruments.json")) }),
        )
        .route(
            "/underlying-prices",
            get({
                let entered = Arc::clone(&entered);
                let release = Arc::clone(&release);
                move |query: Query<GetUnderlyingPricesParams>| async move {
                    entered.notify_one();
                    release.notified().await;
                    handle_underlying_prices(query).await
                }
            }),
        );

    let addr = start_server(router).await;
    let base_url = format!("http://{addr}");
    let client = AxHttpClient::new(Some(base_url), None, 60, 3, 1000, 10_000, None).unwrap();
    client.set_session_token("test_session_token".into());
    let instruments = client.request_instruments().await.unwrap();
    client.cache_instruments(&instruments);
    let instrument_id = InstrumentId::from("EURUSD-PERP.AX");

    let request = tokio::spawn({
        let client = client.clone();
        async move { client.request_index_price(instrument_id).await }
    });

    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("Timeout waiting for the underlying price request");

    // A refresh changes the price precision from 4 to 2 while the request is in flight
    client.cache_instrument(create_test_instrument("EURUSD-PERP"));
    release.notify_one();
    let update = request
        .await
        .unwrap()
        .unwrap()
        .expect("latest underlying price");

    assert_eq!(update.value, Price::from("739.16"));
    assert_eq!(update.value.precision, 2);
}

#[rstest]
#[tokio::test]
async fn test_domain_http_request_index_price_rejects_other_symbol() {
    let addr = start_test_server().await;
    let base_url = format!("http://{addr}");
    let client = AxHttpClient::new(Some(base_url), None, 60, 3, 1000, 10_000, None).unwrap();
    client.set_session_token("test_session_token".into());
    let instruments = client.request_instruments().await.unwrap();
    client.cache_instruments(&instruments);

    let error = client
        .request_index_price(InstrumentId::from("NVDA-PERP.AX"))
        .await
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "AX underlying price for NVDA-PERP carried symbol SPY-PERP"
    );
}

#[rstest]
#[tokio::test]
async fn test_domain_http_request_funding_rates_reads_all_cursor_pages() {
    let addr = start_test_server().await;
    let base_url = format!("http://{addr}");
    let client = AxHttpClient::new(Some(base_url), None, 60, 3, 1000, 10_000, None).unwrap();
    client.set_session_token("test_session_token".into());

    let updates = client
        .request_funding_rates(InstrumentId::from("EURUSD-PERP.AX"), None, None)
        .await
        .unwrap();

    // AX pages newest first; the client returns ascending order
    let times: Vec<_> = updates.iter().map(|u| u.ts_event.as_u64()).collect();
    assert_eq!(times, (0..101).collect::<Vec<u64>>());
    assert!(updates.iter().all(|u| u.ts_init == u.ts_event));
}

// The fixture holds trades at 1704067200.5 and 1704067201.25
#[rstest]
#[case::end_before_the_newest(Some(1_704_067_200_500_000_000), Some(1), &[1_704_067_200_500_000_000])]
#[case::count_only(None, Some(1), &[1_704_067_201_250_000_000])]
#[case::unbounded(None, None, &[1_704_067_200_500_000_000, 1_704_067_201_250_000_000])]
#[tokio::test]
async fn test_domain_http_request_trades_filters_before_the_limit(
    #[case] end: Option<u64>,
    #[case] limit: Option<i32>,
    #[case] expected: &[u64],
) {
    // As AX does, serve the newest `limit` trades, ten unless asked
    let limits = Arc::new(Mutex::new(Vec::new()));
    let server_limits = Arc::clone(&limits);
    let router = create_router().route(
        "/trades",
        get(move |Query(params): Query<HashMap<String, String>>| {
            let limits = Arc::clone(&server_limits);

            async move {
                let limit = params
                    .get("limit")
                    .map_or(10, |value| value.parse::<usize>().unwrap());
                limits.lock().unwrap().push(params.get("limit").cloned());
                let mut payload = load_test_data("http_get_trades.json");
                let trades = payload["trades"].as_array_mut().unwrap();
                trades.reverse();
                trades.truncate(limit);
                Json(payload)
            }
        }),
    );
    let addr = start_server(router).await;
    wait_for_server(addr, "/instruments").await;
    let base_url = format!("http://{addr}");
    let client = AxHttpClient::new(Some(base_url), None, 60, 3, 1000, 10_000, None).unwrap();
    client.set_session_token("test_session_token".into());
    client.cache_instruments(&client.request_instruments().await.unwrap());
    let end = end.map(UnixNanos::from);

    let trades = client
        .request_trades(Ustr::from("EURUSD-PERP"), limit, None, end)
        .await
        .unwrap();

    let mut response = DataResponse::Trades(TradesResponse::new(
        UUID4::new(),
        ClientId::from("AX"),
        InstrumentId::from("EURUSD-PERP.AX"),
        trades,
        None,
        end,
        UnixNanos::default(),
        None,
    ));
    response.trim_to_bounds();
    let DataResponse::Trades(response) = response else {
        unreachable!();
    };
    let times: Vec<_> = response.data.iter().map(|t| t.ts_event.as_u64()).collect();
    assert_eq!(times, expected);
    assert_eq!(*limits.lock().unwrap(), [Some("100".to_string())]);
}

// The first row overflows as seconds to nanoseconds, the second only at the bar close
#[rstest]
#[tokio::test]
async fn test_domain_http_history_drops_rows_out_of_time_range() {
    const LAST_SECOND: u64 = u64::MAX / 1_000_000_000;
    let router = create_router()
        .route(
            "/trades",
            get(|| async {
                let mut payload = load_test_data("http_get_trades.json");
                payload["trades"][0]["ts"] = json!(i64::MAX);
                Json(payload)
            }),
        )
        .route(
            "/candles",
            get(|| async {
                let mut payload = load_test_data("http_get_candles.json");
                let candles = payload["candles"].as_array_mut().unwrap();
                let valid = candles[0].clone();

                for ts in [i64::MAX as u64, LAST_SECOND - 30] {
                    let mut candle = valid.clone();
                    candle["ts"] = json!(ts);
                    candles.push(candle);
                }
                Json(payload)
            }),
        );
    let addr = start_server(router).await;
    wait_for_server(addr, "/instruments").await;
    let base_url = format!("http://{addr}");
    let client = AxHttpClient::new(Some(base_url), None, 60, 3, 1000, 10_000, None).unwrap();
    client.set_session_token("test_session_token".into());
    client.cache_instruments(&client.request_instruments().await.unwrap());
    let symbol = Ustr::from("EURUSD-PERP");

    let trades = client
        .request_trades(symbol, None, None, None)
        .await
        .unwrap();
    let bars = client
        .request_bars(symbol, None, None, AxCandleWidth::Minutes1)
        .await
        .unwrap();

    let trade_times: Vec<_> = trades.iter().map(|t| t.ts_event.as_u64()).collect();
    let bar_times: Vec<_> = bars.iter().map(|b| b.ts_event.as_u64()).collect();
    assert_eq!(trade_times, [1_704_067_201_250_000_000]);
    assert_eq!(
        bar_times,
        [1_705_312_800_000_000_000, 1_705_312_860_000_000_000]
    );
}

#[rstest]
#[tokio::test]
async fn test_domain_http_history_rows_carry_their_own_time() {
    // Serve both newest first: the response must be in ascending order
    let router = create_router()
        .route(
            "/trades",
            get(|| async {
                let mut payload = load_test_data("http_get_trades.json");
                payload["trades"].as_array_mut().unwrap().reverse();
                Json(payload)
            }),
        )
        .route(
            "/candles",
            get(|| async {
                let mut payload = load_test_data("http_get_candles.json");
                payload["candles"].as_array_mut().unwrap().reverse();
                Json(payload)
            }),
        );
    let addr = start_server(router).await;
    wait_for_server(addr, "/instruments").await;
    let base_url = format!("http://{addr}");
    let client = AxHttpClient::new(Some(base_url), None, 60, 3, 1000, 10_000, None).unwrap();
    client.set_session_token("test_session_token".into());
    client.cache_instruments(&client.request_instruments().await.unwrap());
    let symbol = Ustr::from("EURUSD-PERP");

    // Rows carry their own time, so a past `end` keeps them in the response window
    let end = UnixNanos::from(1_705_312_920_000_000_000);
    let trades = client
        .request_trades(symbol, None, None, Some(end))
        .await
        .unwrap();
    let bars = client
        .request_bars(
            symbol,
            None,
            Some(end.to_datetime_utc()),
            AxCandleWidth::Minutes1,
        )
        .await
        .unwrap();

    let trade_times: Vec<_> = trades.iter().map(|t| (t.ts_event, t.ts_init)).collect();
    let bar_times: Vec<_> = bars.iter().map(|b| (b.ts_event, b.ts_init)).collect();
    assert_eq!(
        trade_times,
        [1_704_067_200_500_000_000, 1_704_067_201_250_000_000]
            .map(|ts: u64| (UnixNanos::from(ts), UnixNanos::from(ts)))
    );
    assert_eq!(
        bar_times,
        [1_705_312_800, 1_705_312_860].map(|open: u64| {
            (
                UnixNanos::from(open * 1_000_000_000),
                UnixNanos::from((open + 60) * 1_000_000_000),
            )
        })
    );
}

#[rstest]
#[tokio::test]
async fn test_domain_http_request_funding_rates_rejects_repeated_cursor() {
    let router = Router::new().route("/funding-rates", get(handle_repeated_funding_cursor));
    let addr = start_server(router).await;
    let base_url = format!("http://{addr}");
    let client = AxHttpClient::new(Some(base_url), None, 60, 3, 1000, 10_000, None).unwrap();
    client.set_session_token("test_session_token".into());

    let error = client
        .request_funding_rates(InstrumentId::from("EURUSD-PERP.AX"), None, None)
        .await
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "Parameter validation error: AX funding-rates pagination repeated cursor \"same\""
    );
}

#[rstest]
#[tokio::test]
async fn test_domain_http_request_funding_slots_returns_schedule() {
    let addr = start_test_server().await;
    let base_url = format!("http://{addr}");
    let client = AxHttpClient::new(Some(base_url), None, 60, 3, 1000, 10_000, None).unwrap();
    client.set_session_token("test_session_token".into());

    let date = Date::new(2026, 7, 6).unwrap();
    let response = client
        .request_funding_slots(InstrumentId::from("EURUSD-PERP.AX"), Some(date))
        .await
        .unwrap();

    assert_eq!(response.symbol, "EURUSD-PERP");
    assert_eq!(response.date, date);
    assert_eq!(response.slots.len(), 4);
    assert_eq!(response.realized_sum_bps, dec!(5.0921));
}

#[rstest]
#[tokio::test]
async fn test_domain_http_request_open_orders_rejects_empty_page_before_total() {
    let router = Router::new().route("/open-orders", get(handle_empty_open_orders_page));
    let addr = start_server(router).await;
    let base_url = format!("http://{addr}");
    let client = AxHttpClient::new(
        Some(base_url.clone()),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        None,
    )
    .unwrap();
    client.set_session_token("test_session_token".into());

    let error = client
        .request_order_status_reports(
            AccountId::from("AX-001"),
            None::<fn(u64) -> Option<ClientOrderId>>,
        )
        .await
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "AX open-orders returned an empty page before offset 0 reached total 1"
    );
}

#[rstest]
#[case::open_orders(ReportFamily::OpenOrders)]
#[case::historical_orders(ReportFamily::HistoricalOrders)]
#[case::fills(ReportFamily::Fills)]
#[case::positions(ReportFamily::Positions)]
#[tokio::test]
async fn test_domain_http_report_fetches_and_caches_uncached_instrument(
    #[case] family: ReportFamily,
) {
    let (addr, state) = start_common_test_server().await.unwrap();
    set_report_payload(&state, family, "GBPUSD-PERP").await;
    if matches!(family, ReportFamily::HistoricalOrders) {
        set_report_payload(&state, ReportFamily::Fills, "GBPUSD-PERP").await;
    }

    let base_url = format!("http://{addr}");
    let client =
        AxHttpClient::new(Some(base_url.clone()), Some(base_url), 60, 0, 1, 1, None).unwrap();
    client.set_session_token("test_session_token".into());
    client.request_account_fees().await.unwrap();

    let instrument_ids = request_report_instrument_ids(&client, family)
        .await
        .unwrap();
    let symbol = Ustr::from("GBPUSD-PERP");
    let instrument = client.get_instrument(&symbol).expect("cached instrument");

    assert_eq!(
        instrument_ids,
        vec![
            InstrumentId::from("GBPUSD-PERP.AX"),
            InstrumentId::from("GBPUSD-PERP.AX")
        ]
    );
    assert_eq!(instrument.id(), InstrumentId::from("GBPUSD-PERP.AX"));
    assert_eq!(
        request_report_instrument_ids(&client, family)
            .await
            .unwrap(),
        instrument_ids
    );
    let queries = state.instrument_queries.lock().await;
    assert_eq!(queries.len(), 1);
    assert_eq!(queries[0].symbol, symbol);
}

#[tokio::test]
async fn test_domain_http_report_hydration_preserves_live_definition() {
    let (addr, state) = start_common_test_server().await.unwrap();
    let symbol = "GBPUSD-PERP";
    set_report_payload(&state, ReportFamily::OpenOrders, symbol).await;
    state
        .instrument_response_delay
        .store(true, std::sync::atomic::Ordering::Relaxed);

    let base_url = format!("http://{addr}");
    let client =
        AxHttpClient::new(Some(base_url.clone()), Some(base_url), 60, 0, 1, 1, None).unwrap();
    client.set_session_token("test_session_token".into());
    client.request_account_fees().await.unwrap();

    let InstrumentAny::PerpetualContract(mut live) = create_test_instrument(symbol) else {
        panic!("expected perpetual contract");
    };

    live.price_precision = 3;
    live.price_increment = Price::from("0.001");
    let id = live.id;

    let publish = async {
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            state.instrument_response_entered.notified(),
        )
        .await
        .expect("report hydration should reach the mock server");
        client.cache_instrument(live.into());
        state.instrument_response_release.notify_one();
    };

    let pending = client.request_order_status_reports(
        AccountId::from("AX-001"),
        None::<fn(u64) -> Option<ClientOrderId>>,
    );

    let (reports, ()) = tokio::join!(pending, publish);
    let reports = reports.unwrap();
    let cached = client.get_instrument(&Ustr::from(symbol)).unwrap();

    assert_eq!(reports.len(), 2);
    assert_eq!(reports[0].instrument_id, id);
    assert_eq!(reports[0].price.unwrap().precision, 3);
    assert_eq!(cached.id(), id);
    assert_eq!(cached.price_increment(), Price::from("0.001"));
}

#[rstest]
#[case::start_overflow(Some(i64::MAX as u64 + 1), None, "start")]
#[case::start_max(Some(u64::MAX), None, "start")]
#[case::end_overflow(None, Some(i64::MAX as u64 + 1), "end")]
#[case::end_max(None, Some(u64::MAX), "end")]
#[tokio::test]
async fn test_domain_http_reports_reject_out_of_range_timestamps(
    #[values(ReportFamily::HistoricalOrders, ReportFamily::Fills)] family: ReportFamily,
    #[case] start: Option<u64>,
    #[case] end: Option<u64>,
    #[case] bound: &str,
) {
    let (addr, state) = start_common_test_server().await.unwrap();
    let base_url = format!("http://{addr}");
    let client =
        AxHttpClient::new(Some(base_url.clone()), Some(base_url), 60, 0, 1, 1, None).unwrap();
    client.set_session_token("test_session_token".into());
    let account_id = AccountId::from("AX-001");
    let start = start.map(UnixNanos::from);
    let end = end.map(UnixNanos::from);

    let error = match family {
        ReportFamily::HistoricalOrders => client
            .request_historical_order_status_reports(
                account_id,
                start,
                end,
                None::<fn(u64) -> Option<ClientOrderId>>,
            )
            .await
            .unwrap_err(),
        ReportFamily::Fills => client
            .request_fill_reports(account_id, start, end)
            .await
            .unwrap_err(),
        _ => unreachable!(),
    };

    assert_eq!(
        error.to_string(),
        format!("{bound} timestamp exceeds the signed nanosecond range")
    );
    assert_eq!(state.orders_queries.lock().await.len(), 0);
    assert_eq!(state.fills_queries.lock().await.len(), 0);
}

#[rstest]
#[case::orders(ReportFamily::HistoricalOrders)]
#[case::fills(ReportFamily::Fills)]
#[tokio::test]
async fn test_domain_http_reports_accept_signed_timestamp_limit(#[case] family: ReportFamily) {
    let (addr, state) = start_common_test_server().await.unwrap();
    let mut orders = load_test_data("http_get_orders.json");
    orders["orders"].as_array_mut().unwrap().clear();
    *state.orders_payload.lock().await = Some(orders);
    let mut fills = load_test_data("http_get_fills.json");
    fills["fills"].as_array_mut().unwrap().clear();
    *state.fills_payload.lock().await = Some(fills);
    let base_url = format!("http://{addr}");
    let client =
        AxHttpClient::new(Some(base_url.clone()), Some(base_url), 60, 0, 1, 1, None).unwrap();
    client.set_session_token("test_session_token".into());
    let account_id = AccountId::from("AX-001");
    let start = Some(UnixNanos::from(i64::MAX as u64 - 1));
    let end = Some(UnixNanos::from(i64::MAX as u64));

    match family {
        ReportFamily::HistoricalOrders => {
            let reports = client
                .request_historical_order_status_reports(
                    account_id,
                    start,
                    end,
                    None::<fn(u64) -> Option<ClientOrderId>>,
                )
                .await
                .unwrap();
            let queries = state.orders_queries.lock().await;

            assert_eq!(reports, Vec::new());
            assert_eq!(queries.len(), 1);
            assert_eq!(queries[0].start_timestamp_ns, Some(i64::MAX - 1));
            assert_eq!(queries[0].end_timestamp_ns, Some(i64::MAX));
        }
        ReportFamily::Fills => {
            let reports = client
                .request_fill_reports(account_id, start, end)
                .await
                .unwrap();
            let queries = state.fills_queries.lock().await;

            assert_eq!(reports, Vec::new());
            assert_eq!(queries.len(), 1);
            assert_eq!(queries[0].start_timestamp_ns, i64::MAX - 1);
            assert_eq!(queries[0].end_timestamp_ns, i64::MAX);
        }
        _ => unreachable!(),
    }
}

#[rstest]
#[case::with_fills(
    100,
    false,
    1_704_067_200_508_000_123,
    1_704_067_199_500_000_000,
    1_704_067_199_500_000_000
)]
#[case::unfilled(
    0,
    true,
    1_704_067_200_500_000_000,
    1_704_067_199_500_000_000,
    1_704_067_199_500_000_000
)]
#[case::no_known_fills(
    100,
    true,
    1_704_067_200_500_000_000,
    1_704_067_199_500_000_000,
    1_704_067_199_500_000_000
)]
#[case::capped_window(
    100,
    false,
    1_704_067_200_508_000_123,
    1_703_376_001_000_000_000,
    1_703_462_401_000_000_000
)]
#[tokio::test]
async fn test_domain_http_historical_report_uses_latest_fill_timestamp(
    #[case] filled: u64,
    #[case] empty_fills: bool,
    #[case] expected_last: u64,
    #[case] start: u64,
    #[case] expected_fill_start: i64,
) {
    let (addr, state) = start_common_test_server().await.unwrap();
    let mut orders = load_test_data("http_get_orders_partial_canceled.json");
    orders["orders"][0]["xq"] = json!(filled);
    *state.orders_payload.lock().await = Some(orders);

    let fills = if empty_fills {
        json!({ "fills": [] })
    } else {
        load_test_data("http_get_fills_partial_canceled.json")
    };

    *state.fills_payload.lock().await = Some(fills);
    let base_url = format!("http://{addr}");
    let client =
        AxHttpClient::new(Some(base_url.clone()), Some(base_url), 60, 0, 1, 1, None).unwrap();
    client.set_session_token("test_session_token".into());

    let start = UnixNanos::from(start);
    let end = UnixNanos::from(1_704_067_201_000_000_000_u64);

    let reports = client
        .request_historical_order_status_reports(
            AccountId::from("AX-001"),
            Some(start),
            Some(end),
            None::<fn(u64) -> Option<ClientOrderId>>,
        )
        .await
        .unwrap();

    assert_eq!(reports.len(), 1);
    let report = &reports[0];
    assert_eq!(report.order_status, OrderStatus::Canceled);
    assert_eq!(
        report.ts_accepted,
        UnixNanos::from(1_704_067_200_500_000_000_u64)
    );
    assert_eq!(report.ts_last, UnixNanos::from(expected_last));
    assert_eq!(report.quantity.as_decimal(), dec!(200));
    assert_eq!(report.filled_qty.as_decimal(), Decimal::from(filled));
    let queries = state.fills_queries.lock().await;
    assert_eq!(queries.len(), usize::from(filled > 0));

    if let Some(query) = queries.first() {
        assert_eq!(query.start_timestamp_ns, expected_fill_start);
        assert_eq!(query.end_timestamp_ns, end.as_i64());
        assert_eq!(query.account_id, None);
        assert_eq!(query.symbol, None);
        assert_eq!(query.cursor, None);
        assert_eq!(query.limit, Some(100));
        assert_eq!(query.sort_ts.as_deref(), Some("desc"));
    }
}

#[rstest]
#[tokio::test]
async fn test_domain_http_report_reuses_pre_cached_instrument() {
    let (addr, state) = start_common_test_server().await.unwrap();
    set_report_payload(&state, ReportFamily::OpenOrders, "EURUSD-PERP").await;
    let base_url = format!("http://{addr}");
    let client =
        AxHttpClient::new(Some(base_url.clone()), Some(base_url), 60, 0, 1, 1, None).unwrap();
    client.set_session_token("test_session_token".into());
    client.request_account_fees().await.unwrap();
    let instruments = client.request_instruments().await.unwrap();
    client.cache_instruments(&instruments);

    let instrument_ids = request_report_instrument_ids(&client, ReportFamily::OpenOrders)
        .await
        .unwrap();

    assert_eq!(
        instrument_ids,
        vec![
            InstrumentId::from("EURUSD-PERP.AX"),
            InstrumentId::from("EURUSD-PERP.AX")
        ]
    );
    assert!(state.instrument_queries.lock().await.is_empty());
}

// Error handling tests

#[rstest]
#[case::book_snapshot(RequiredInstrumentCachePath::BookSnapshot)]
#[case::trades(RequiredInstrumentCachePath::Trades)]
#[case::bars(RequiredInstrumentCachePath::Bars)]
#[tokio::test]
async fn test_public_market_data_request_missing_cached_instrument_returns_error(
    #[case] path: RequiredInstrumentCachePath,
) {
    let client = AxHttpClient::new(
        Some("http://127.0.0.1:9".to_string()),
        None,
        1,
        0,
        1,
        1,
        None,
    )
    .unwrap();
    let symbol = Ustr::from("BTC-PERP");

    let result = match path {
        RequiredInstrumentCachePath::BookSnapshot => {
            client.request_book_snapshot(symbol, None).await.map(|_| ())
        }
        RequiredInstrumentCachePath::Trades => client
            .request_trades(symbol, None, None, None)
            .await
            .map(|_| ()),
        RequiredInstrumentCachePath::Bars => client
            .request_bars(symbol, None, None, AxCandleWidth::Minutes1)
            .await
            .map(|_| ()),
    };

    assert_eq!(
        result.unwrap_err().to_string(),
        format!("Instrument {symbol} not found in cache")
    );
}

#[rstest]
#[tokio::test]
async fn test_http_network_error_invalid_port() {
    let base_url = "http://127.0.0.1:1".to_string();

    let client = AxRawHttpClient::new(Some(base_url), None, 1, 0, 1000, 10_000, None).unwrap();

    let result = client.get_instruments().await;

    assert!(result.is_err());
    match result {
        Err(AxHttpError::NetworkError(_)) => {}
        other => panic!("expected NetworkError: {other:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_http_500_internal_server_error() {
    let router = Router::new().route(
        "/instruments",
        get(|| async {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({
                    "error": "Internal server error"
                })),
            )
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    wait_for_server(addr, "/instruments").await;

    let base_url = format!("http://{addr}");
    let client = AxRawHttpClient::new(Some(base_url), None, 60, 0, 1000, 10_000, None).unwrap();

    let result = client.get_instruments().await;

    assert!(result.is_err());
    match result {
        Err(AxHttpError::UnexpectedStatus { status, .. }) => {
            assert_eq!(status, 500);
        }
        other => panic!("expected UnexpectedStatus: {other:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_http_malformed_json_response() {
    let router = Router::new().route("/instruments", get(|| async { "not valid json" }));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    wait_for_server(addr, "/instruments").await;

    let base_url = format!("http://{addr}");
    let client = AxRawHttpClient::new(Some(base_url), None, 60, 3, 1000, 10_000, None).unwrap();

    let result = client.get_instruments().await;

    assert!(result.is_err());
    match result {
        Err(AxHttpError::JsonError(_)) => {}
        other => panic!("expected JsonError: {other:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_http_empty_instruments_response() {
    let router = Router::new().route(
        "/instruments",
        get(|| async {
            Json(json!({
                "instruments": []
            }))
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    wait_for_server(addr, "/instruments").await;

    let base_url = format!("http://{addr}");
    let client = AxRawHttpClient::new(Some(base_url), None, 60, 3, 1000, 10_000, None).unwrap();

    let result = client.get_instruments().await.unwrap();

    assert!(result.instruments.is_empty());
}

#[rstest]
#[case::open_state(
    ReportFamily::OpenOrders,
    "o",
    "FUTURE_STATE",
    "Unmapped AX order status"
)]
#[case::historical_state(
    ReportFamily::HistoricalOrders,
    "o",
    "FUTURE_STATE",
    "Unmapped AX order status"
)]
#[case::open_tif(
    ReportFamily::OpenOrders,
    "tif",
    "FUTURE_TIF",
    "Unmapped AX time in force"
)]
#[case::historical_tif(
    ReportFamily::HistoricalOrders,
    "tif",
    "FUTURE_TIF",
    "Unmapped AX time in force"
)]
#[tokio::test]
async fn test_unknown_order_classification_aborts_complete_snapshot(
    #[case] family: ReportFamily,
    #[case] field: &str,
    #[case] wire: &str,
    #[case] expected: &str,
) {
    let (addr, state) = start_common_test_server().await.unwrap();
    set_report_payload(&state, family, "EURUSD-PERP").await;

    let payload = match family {
        ReportFamily::OpenOrders => &state.open_orders_payload,
        ReportFamily::HistoricalOrders => &state.orders_payload,
        _ => unreachable!(),
    };

    payload.lock().await.as_mut().unwrap()["orders"][1][field] = json!(wire);
    let base_url = format!("http://{addr}");
    let client =
        AxHttpClient::new(Some(base_url.clone()), Some(base_url), 60, 0, 1, 1, None).unwrap();
    client.set_session_token("test_session_token".into());

    let error = request_report_instrument_ids(&client, family)
        .await
        .unwrap_err();

    assert_eq!(error.to_string(), "failed to parse AX order OID-UNCACHED-2");
    assert_eq!(error.root_cause().to_string(), expected);
}

#[rstest]
#[case::negative_total(Some(-1), Some(100), None, 1, "AX orders total_count must be non-negative, was -1")]
#[case::truncated(
    Some(2),
    Some(100),
    None,
    1,
    "AX orders pagination returned 1 unique rows, expected 2"
)]
#[case::excess_rows(
    Some(0),
    Some(100),
    None,
    1,
    "AX orders pagination returned more unique rows (1) than total_count 0"
)]
#[case::negative_limit(Some(1), Some(-1), None, 1, "AX orders applied limit must be between 0 and 100, was -1")]
#[case::excess_limit(
    Some(1),
    Some(101),
    None,
    1,
    "AX orders applied limit must be between 0 and 100, was 101"
)]
#[case::small_limit(
    Some(1),
    Some(0),
    None,
    1,
    "AX orders page length 1 exceeds applied limit 0"
)]
#[case::empty_cursor(
    Some(1),
    Some(100),
    Some(""),
    1,
    "AX orders returned an empty next_cursor"
)]
#[tokio::test]
async fn test_order_history_rejects_invalid_page_metadata(
    #[case] total: Option<i64>,
    #[case] limit: Option<i32>,
    #[case] cursor: Option<&str>,
    #[case] rows: usize,
    #[case] expected: &str,
) {
    let mut payload = load_test_data("http_get_orders.json");
    payload["orders"].as_array_mut().unwrap().truncate(rows);
    payload["total_count"] = json!(total);
    payload["limit"] = json!(limit);
    payload["next_cursor"] = json!(cursor);
    let app = Router::new().route(
        "/orders",
        get(move || {
            let payload = payload.clone();
            async move { Json(payload) }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = AxHttpClient::new(
        Some(format!("http://{addr}")),
        Some(format!("http://{addr}")),
        5,
        0,
        1,
        1,
        None,
    )
    .unwrap();
    client.set_session_token("test-token".into());
    let error = client
        .request_historical_order_status_reports(
            AccountId::from("AX-001"),
            None,
            None,
            None::<fn(u64) -> Option<ClientOrderId>>,
        )
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), expected);
    server.abort();
}

#[rstest]
#[tokio::test]
async fn test_order_history_follows_cursor_through_empty_page() {
    let mut payload = load_test_data("http_get_orders.json");
    payload["orders"][1]["o"] = json!("CANCELED");
    payload["orders"][1]["xq"] = json!(0);

    let app = Router::new().route(
        "/orders",
        get(move |Query(query): Query<HashMap<String, String>>| {
            let payload = payload.clone();

            async move {
                let (orders, next_cursor) = match query.get("cursor").map(String::as_str) {
                    None => (vec![payload["orders"][0].clone()], Some("empty")),
                    Some("empty") => (vec![], Some("remaining")),
                    Some("remaining") => (vec![payload["orders"][1].clone()], None),
                    cursor => panic!("Unexpected orders cursor {cursor:?}"),
                };

                Json(json!({
                    "orders": orders,
                    "total_count": 2,
                    "limit": 100,
                    "next_cursor": next_cursor,
                }))
            }
        }),
    );

    let addr = start_server(app).await;
    let url = format!("http://{addr}");
    let client = AxHttpClient::new(Some(url.clone()), Some(url), 5, 0, 1, 1, None).unwrap();
    client.set_session_token("test-token".into());
    client.cache_instrument(create_test_instrument("EURUSD-PERP"));
    client.cache_instrument(create_test_instrument("GBPUSD-PERP"));

    let reports = client
        .request_historical_order_status_reports(
            AccountId::from("AX-001"),
            None,
            None,
            None::<fn(u64) -> Option<ClientOrderId>>,
        )
        .await
        .unwrap();

    let ids: Vec<_> = reports.iter().map(|report| report.venue_order_id).collect();
    assert_eq!(
        ids,
        [
            VenueOrderId::from("O-01ARZ3NDEKTSV4RRFFQ69G5FAV"),
            VenueOrderId::from("O-01ARZ3NDEKTSV4RRFFQ69G5FBW"),
        ]
    );
}

#[rstest]
#[tokio::test]
async fn test_order_history_rejects_changed_total() {
    let payload = load_test_data("http_get_orders.json");
    let first = json!({"orders": [payload["orders"][0]], "total_count": 2, "limit": 100, "next_cursor": "next"});
    let second = json!({"orders": [payload["orders"][1]], "total_count": 3, "limit": 100});

    let app = Router::new().route(
        "/orders",
        get(move |Query(query): Query<HashMap<String, String>>| {
            let response = if query.contains_key("cursor") {
                second.clone()
            } else {
                first.clone()
            };

            async move { Json(response) }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = AxHttpClient::new(
        Some(format!("http://{addr}")),
        Some(format!("http://{addr}")),
        5,
        0,
        1,
        1,
        None,
    )
    .unwrap();
    client.set_session_token("test-token".into());
    let error = client
        .request_historical_order_status_reports(
            AccountId::from("AX-001"),
            None,
            None,
            None::<fn(u64) -> Option<ClientOrderId>>,
        )
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "AX orders total_count changed during pagination: expected 2, was 3"
    );
    server.abort();
}

#[rstest]
#[tokio::test]
#[ignore = "requires AX sandbox credentials and a partially filled expired IOC in history"]
async fn test_live_closed_order_timestamps_sandbox() {
    let environment = AxEnvironment::Sandbox;
    let raw = AxRawHttpClient::new(
        Some(environment.http_url().to_string()),
        Some(environment.orders_url().to_string()),
        30,
        0,
        1,
        1,
        None,
    )
    .unwrap();
    raw.authenticate_auto(300).await.unwrap();
    let client = AxHttpClient::new(
        Some(environment.http_url().to_string()),
        Some(environment.orders_url().to_string()),
        30,
        0,
        1,
        1,
        None,
    )
    .unwrap();
    client.authenticate_auto(300).await.unwrap();

    let response = raw
        .get_orders(&GetOrdersParams {
            order_state: Some(AxOrderStatus::Expired),
            limit: Some(100),
            ..Default::default()
        })
        .await
        .unwrap();

    let order = response
        .orders
        .iter()
        .find(|order| order.xq > 0 && order.xq < order.q && order.tif == AxTimeInForce::Ioc)
        .expect("sandbox history contains a partially filled expired IOC");
    let created = ax_timestamp_stn_to_unix_nanos(order.ts, order.tn).unwrap();
    let start = UnixNanos::from(created.as_u64() - 1_000_000_000);
    let end = UnixNanos::from(created.as_u64() + 60_000_000_000);
    let mut params = GetFillsParams::new(start.as_i64(), end.as_i64());
    params.account_id = order.aid;
    params.limit = Some(100);
    let mut fills = Vec::new();

    loop {
        let page = raw.get_fills_page(&params).await.unwrap();
        fills.extend(page.fills);

        let Some(cursor) = page.next_cursor else {
            break;
        };

        assert_ne!(params.cursor.as_ref(), Some(&cursor));
        params.cursor = Some(cursor);
    }

    let ts_last_fill = fills
        .iter()
        .filter(|fill| fill.order_id.as_deref() == Some(order.oid.as_str()))
        .map(|fill| u64::try_from(fill.timestamp.as_nanosecond()).unwrap())
        .max()
        .map(UnixNanos::from)
        .expect("sandbox order has fills");
    assert!(ts_last_fill > created);
    assert!(ts_last_fill < end);

    let reports = client
        .request_historical_order_status_reports(
            AccountId::from("AX-001"),
            Some(start),
            Some(end),
            None::<fn(u64) -> Option<ClientOrderId>>,
        )
        .await
        .unwrap();
    let report = reports
        .iter()
        .find(|report| report.venue_order_id.as_str() == order.oid)
        .expect("sandbox order report");

    assert_eq!(report.order_status, OrderStatus::Canceled);
    assert_eq!(report.ts_accepted, created);
    assert_eq!(report.ts_last, ts_last_fill);
    assert_eq!(report.quantity.as_decimal(), Decimal::from(order.q));
    assert_eq!(report.filled_qty.as_decimal(), Decimal::from(order.xq));
    println!(
        "AX sandbox partial IOC timestamps passed, fill delay ns={}",
        ts_last_fill.as_u64() - created.as_u64()
    );
}
