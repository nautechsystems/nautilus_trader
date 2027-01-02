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

//! Integration tests for the OKX HTTP client using a mock Axum server.

use std::{
    collections::HashMap,
    net::SocketAddr,
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicI64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use axum::{
    Router,
    body::Bytes,
    extract::{Query, Request},
    http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header::RETRY_AFTER},
    middleware::map_request,
    response::{IntoResponse, Json},
    routing::{get, post},
};
use jiff::{SignedDuration, Timestamp};
use nautilus_common::{
    cache::InstrumentLookupError,
    messages::{DataResponse, data::BarsResponse},
    testing::wait_until_async,
};
use nautilus_core::{UUID4, UnixNanos};
use nautilus_live::execution::failure::CommandFailure;
use nautilus_model::{
    data::{Bar, BarType},
    enums::{
        AccountType, BookAction, BookType, LiquiditySide, OrderSide, OrderStatus, OrderType,
        PositionSide, RecordFlag, TimeInForce, TriggerType,
    },
    events::account::state::BALANCES_SNAPSHOT_COMPLETE_INFO_KEY,
    identifiers::{AccountId, ClientId, ClientOrderId, InstrumentId, PositionId, VenueOrderId},
    instruments::{Instrument, InstrumentAny},
    types::{Currency, Money, Price, Quantity, money::MONEY_RAW_MAX},
};
use nautilus_network::http::{HttpClient, HttpClientError};
use nautilus_okx::{
    common::{
        consts::{OKX_FEATURE_USDC_ORDER_BOOK, OKX_NAUTILUS_BROKER_ID},
        credential::Credential,
        enums::{
            OKXAccountLevel, OKXAlgoOrderStatus, OKXApiKeyPermission, OKXEnvironment, OKXFeeType,
            OKXInstrumentType, OKXOrderStatus, OKXOrderType, OKXPositionMode, OKXPositionSide,
            OKXRpiPermission, OKXSide, OKXTradeMode, OKXTriggerType, OKXVipLevel,
        },
        failure::classify_okx_http_failure,
        models::OKXInstrument,
        parse::parse_instrument_any,
    },
    http::{
        client::{OKXHistoryCoverage, OKXHttpClient, OKXRawHttpClient, OKXResponse},
        error::OKXHttpError,
        models::{
            OKXAmendOrderRequest, OKXAttachAlgoOrdRequest, OKXCancelAlgoOrderRequest,
            OKXCancelOrderRequest, OKXCancelSpreadOrderRequest, OKXDeltaHedgeCurrency,
            OKXPlaceOrderRequest,
        },
        query::{
            ActivateFeatureParams, GetAlgoOrdersParamsBuilder, GetDeltaHedgeCurrenciesParams,
            GetDeltaHedgeCurrenciesParamsBuilder, GetEventContractMarketsParamsBuilder,
            GetEventContractSeriesParamsBuilder, GetFundingRateHistoryParamsBuilder,
            GetInstrumentsParamsBuilder, GetOptionSummaryParamsBuilder, GetOrderHistoryParams,
            GetOrderListParams, GetOrderParamsBuilder, GetPositionTiersParamsBuilder,
            GetPositionsParamsBuilder, GetPriceLimitParamsBuilder, GetRpiOrderBookParams,
            GetSpreadsParamsBuilder, GetTradeFeeParamsBuilder, GetTransactionDetailsParamsBuilder,
            SetPositionModeParamsBuilder,
        },
    },
};
use nautilus_testkit::http::assert_http_redirect_rejected;
use rstest::rstest;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};
use ustr::Ustr;

#[derive(Clone, Default)]
struct TestServerState {
    account_configuration_request: Arc<tokio::sync::Mutex<Option<(HeaderMap, Uri, Bytes)>>>,
    account_configuration_response: Arc<tokio::sync::Mutex<Option<(StatusCode, String)>>>,
    trade_fee_request: Arc<tokio::sync::Mutex<Option<(HeaderMap, Uri, Bytes)>>>,
    trade_fee_response: Arc<tokio::sync::Mutex<Option<Value>>>,
    request_count: Arc<tokio::sync::Mutex<usize>>,
    last_history_trades_query: Arc<tokio::sync::Mutex<Option<HashMap<String, String>>>>,
    last_pending_orders_query: Arc<tokio::sync::Mutex<Option<HashMap<String, String>>>>,
    last_order_history_query: Arc<tokio::sync::Mutex<Option<HashMap<String, String>>>>,
    last_order_detail_query: Arc<tokio::sync::Mutex<Option<HashMap<String, String>>>>,
    order_history_response: Arc<tokio::sync::Mutex<Option<Value>>>,
    mark_price_queries: Arc<tokio::sync::Mutex<Vec<HashMap<String, String>>>>,
    option_summary_queries: Arc<tokio::sync::Mutex<Vec<HashMap<String, String>>>>,
    price_limit_queries: Arc<tokio::sync::Mutex<Vec<HashMap<String, String>>>>,
    instrument_queries: Arc<tokio::sync::Mutex<Vec<HashMap<String, String>>>>,
    ignore_instrument_id_filters: bool,
    spread_queries: Arc<tokio::sync::Mutex<Vec<HashMap<String, String>>>>,
    spread_order_queries: Arc<tokio::sync::Mutex<Vec<HashMap<String, String>>>>,
    spread_orders_pending_queries: Arc<tokio::sync::Mutex<Vec<HashMap<String, String>>>>,
    spread_orders_history_queries: Arc<tokio::sync::Mutex<Vec<HashMap<String, String>>>>,
    spread_trade_queries: Arc<tokio::sync::Mutex<Vec<HashMap<String, String>>>>,
    spread_orders_pending_response: Arc<tokio::sync::Mutex<Option<Value>>>,
    spread_orders_history_response: Arc<tokio::sync::Mutex<Option<Value>>>,
    spread_trades_response: Arc<tokio::sync::Mutex<Option<Value>>>,
    event_series_queries: Arc<tokio::sync::Mutex<Vec<HashMap<String, String>>>>,
    event_market_queries: Arc<tokio::sync::Mutex<Vec<HashMap<String, String>>>>,
    algo_details_queries: Arc<tokio::sync::Mutex<Vec<HashMap<String, String>>>>,
    algo_pending_queries: Arc<tokio::sync::Mutex<Vec<HashMap<String, String>>>>,
    algo_history_queries: Arc<tokio::sync::Mutex<Vec<HashMap<String, String>>>>,
    algo_pending_response: Arc<tokio::sync::Mutex<Option<Value>>>,
    algo_history_responses: Arc<tokio::sync::Mutex<HashMap<String, Value>>>,
    last_order_body: Arc<tokio::sync::Mutex<Option<Value>>>,
    place_order_response: Arc<tokio::sync::Mutex<Option<Value>>>,
    last_cancel_order_body: Arc<tokio::sync::Mutex<Option<Value>>>,
    cancel_order_response: Arc<tokio::sync::Mutex<Option<Value>>>,
    last_spread_order_body: Arc<tokio::sync::Mutex<Option<Value>>>,
    last_cancel_spread_order_body: Arc<tokio::sync::Mutex<Option<Value>>>,
    last_cancel_all_spread_orders_body: Arc<tokio::sync::Mutex<Option<Value>>>,
    last_algo_order_body: Arc<tokio::sync::Mutex<Option<Value>>>,
    positions_response: Arc<tokio::sync::Mutex<Option<Value>>>,
}

#[derive(Clone, Copy, Debug)]
enum RequiredInstrumentCachePath {
    BookSnapshot,
    OrderbookSnapshot,
    Trades,
    Bars,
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

fn load_test_data(filename: &str) -> Value {
    crate::common::load_test_json(filename)
}

fn okx_response(data: &[Value]) -> Value {
    json!({
        "code": "0",
        "msg": "",
        "data": data,
    })
}

fn spread_order_response(count: usize) -> Value {
    let data: Vec<Value> = (0..count)
        .map(|index| {
            json!({
                "sprdId": "ETH-USD-SWAP_ETH-USD-231229",
                "ordId": format!("{}", 100_000 + index),
                "clOrdId": format!("O-spread-entry-{index}"),
                "tag": "nautilus",
                "side": "buy",
                "ordType": "limit",
                "sz": "10",
                "px": "1.25",
                "avgPx": "1.20",
                "state": "filled",
                "accFillSz": "10",
                "fillSz": "10",
                "fillPx": "1.20",
                "tradeId": format!("{}", 900_000 + index),
                "cTime": "1700000000000",
                "uTime": "1700000001000"
            })
        })
        .collect();

    okx_response(&data)
}

fn spread_trade_response(count: usize) -> Value {
    let data: Vec<Value> = (0..count)
        .map(|index| {
            json!({
                "sprdId": "ETH-USD-SWAP_ETH-USD-231229",
                "tradeId": format!("{}", 900_000 + index),
                "ordId": format!("{}", 100_000 + index),
                "clOrdId": format!("O-spread-entry-{index}"),
                "fillPx": "1.20",
                "fillSz": "5",
                "side": "buy",
                "execType": "T",
                "feeCcy": "USDT",
                "fee": "-0.01",
                "ts": "1700000001000"
            })
        })
        .collect();

    okx_response(&data)
}

fn has_auth_headers(headers: &HeaderMap) -> bool {
    headers.contains_key("ok-access-key")
        && headers.contains_key("ok-access-passphrase")
        && headers.contains_key("ok-access-timestamp")
        && headers.contains_key("ok-access-sign")
}

fn load_instruments_any() -> Vec<InstrumentAny> {
    load_instruments_from("http_get_instruments_spot.json")
}

fn load_swap_instruments_any() -> Vec<InstrumentAny> {
    load_instruments_from("http_get_instruments_swap.json")
}

fn load_instruments_from(filename: &str) -> Vec<InstrumentAny> {
    let payload = load_test_data(filename);
    let response: OKXResponse<OKXInstrument> = serde_json::from_value(payload).unwrap();
    let ts_init = UnixNanos::default();
    response
        .data
        .iter()
        .filter_map(|raw| {
            nautilus_okx::common::parse::parse_instrument_any(raw, None, None, ts_init)
                .ok()
                .flatten()
        })
        .collect()
}

fn event_contract_series_response() -> Value {
    json!({
        "code": "0",
        "msg": "",
        "data": [
            {
                "seriesId": "BTC-ABOVE-DAILY",
                "freq": "daily",
                "title": "BTC above daily",
                "category": "1",
                "settlement": {
                    "method": "cash",
                    "closeEarly": false,
                    "srcName": "OKX BTC/USD Index",
                    "underlying": "BTC-USD"
                }
            },
            {
                "seriesId": "ETH-ABOVE-DAILY",
                "freq": "daily",
                "title": "ETH above daily",
                "category": "1",
                "settlement": {
                    "method": "cash",
                    "closeEarly": false,
                    "srcName": "OKX ETH/USD Index",
                    "underlying": "ETH-USD"
                }
            }
        ],
    })
}

fn event_instrument_payload(series_id: &str, inst_id: &str, inst_id_code: u64) -> Value {
    json!({
        "instType": "EVENTS",
        "instId": inst_id,
        "instIdCode": inst_id_code,
        "uly": "",
        "instFamily": "",
        "seriesId": series_id,
        "instCategory": "1",
        "baseCcy": "",
        "quoteCcy": "USDT",
        "settleCcy": "USDT",
        "ctVal": "",
        "ctMult": "",
        "ctValCcy": "",
        "optType": "",
        "stk": "",
        "listTime": "1769697132335",
        "expTime": "1769700732335",
        "lever": "",
        "tickSz": "0.001",
        "lotSz": "1",
        "minSz": "1",
        "ctType": "",
        "state": "live",
        "ruleType": "normal",
        "maxLmtSz": "1000000",
        "maxMktSz": "1000000",
    })
}

fn event_instruments_response(params: &HashMap<String, String>, ignore_inst_id: bool) -> Value {
    let Some(series_id) = params.get("seriesId").map(String::as_str) else {
        return json!({"code": "0", "msg": "", "data": []});
    };

    let (inst_id, inst_id_code) = match series_id {
        "BTC-ABOVE-DAILY" => ("BTC-ABOVE-DAILY-260224-1600-65000", 1_000_000_001),
        "ETH-ABOVE-DAILY" => ("ETH-ABOVE-DAILY-260224-1600-3500", 1_000_000_002),
        _ => return json!({"code": "0", "msg": "", "data": []}),
    };

    if !ignore_inst_id
        && params
            .get("instId")
            .is_some_and(|requested| requested != inst_id)
    {
        return json!({"code": "0", "msg": "", "data": []});
    }

    json!({
        "code": "0",
        "msg": "",
        "data": [event_instrument_payload(series_id, inst_id, inst_id_code)],
    })
}

fn spread_response(params: &HashMap<String, String>, ignore_sprd_id: bool) -> Value {
    let mut payload = load_test_data("http_get_spreads.json");

    if !ignore_sprd_id
        && let Some(sprd_id) = params.get("sprdId")
        && let Some(data) = payload.get_mut("data").and_then(Value::as_array_mut)
    {
        data.retain(|item| item.get("sprdId").and_then(Value::as_str) == Some(sprd_id));
    }

    payload
}

fn event_contract_series_fixture_response(params: &HashMap<String, String>) -> Value {
    let mut payload = load_test_data("http_get_event_contract_series.json");

    if let Some(series_id) = params.get("seriesId")
        && let Some(data) = payload.get_mut("data").and_then(Value::as_array_mut)
    {
        data.retain(|item| item.get("seriesId").and_then(Value::as_str) == Some(series_id));
    }

    payload
}

fn event_contract_markets_response(params: &HashMap<String, String>) -> Value {
    let mut payload = load_test_data("http_get_event_contract_markets.json");

    if let Some(series_id) = params.get("seriesId")
        && let Some(data) = payload.get_mut("data").and_then(Value::as_array_mut)
    {
        data.retain(|item| item.get("seriesId").and_then(Value::as_str) == Some(series_id));
    }

    payload
}

fn create_router(state: Arc<TestServerState>) -> Router {
    let account_configuration_state = state.clone();
    let trade_fee_state = state.clone();
    let instruments_state = state.clone();
    let spreads_state = state.clone();
    let spread_order_query_state = state.clone();
    let spread_order_place_state = state.clone();
    let spread_cancel_state = state.clone();
    let spread_mass_cancel_state = state.clone();
    let spread_pending_state = state.clone();
    let spread_history_state = state.clone();
    let spread_trades_state = state.clone();
    let event_series_state = state.clone();
    let event_market_state = state.clone();
    let history_state = state.clone();
    let option_summary_state = state.clone();
    let price_limit_state = state.clone();
    let pending_state = state.clone();
    let order_history_state = state.clone();
    let order_detail_state = state.clone();
    let order_place_state = state.clone();
    let order_cancel_state = state.clone();
    let mark_price_state = state.clone();
    let algo_details_state = state.clone();
    let algo_pending_state = state.clone();
    let algo_history_state = state.clone();
    let positions_state = state.clone();
    let algo_order_state = state;
    Router::new()
        .route(
            "/api/v5/public/instruments",
            get(move |Query(params): Query<HashMap<String, String>>| {
                let state = instruments_state.clone();
                async move {
                    state.instrument_queries.lock().await.push(params.clone());

                    if params.get("instType").map(String::as_str) == Some("EVENTS") {
                        return Json(event_instruments_response(
                            &params,
                            state.ignore_instrument_id_filters,
                        ))
                        .into_response();
                    }

                    let mut count = state.request_count.lock().await;
                    *count += 1;

                    if *count > 3 {
                        return (
                            StatusCode::TOO_MANY_REQUESTS,
                            Json(json!({
                                "code": "50011",
                                "msg": "Rate limit reached",
                                "data": [],
                            })),
                        )
                            .into_response();
                    }

                    Json(load_test_data("http_get_instruments_spot.json")).into_response()
                }
            }),
        )
        .route(
            "/api/v5/sprd/spreads",
            get(move |Query(params): Query<HashMap<String, String>>| {
                let state = spreads_state.clone();
                async move {
                    state.spread_queries.lock().await.push(params.clone());
                    Json(spread_response(&params, state.ignore_instrument_id_filters))
                        .into_response()
                }
            }),
        )
        .route(
            "/api/v5/sprd/order",
            get(
                move |headers: HeaderMap, Query(params): Query<HashMap<String, String>>| {
                    let state = spread_order_query_state.clone();

                    async move {
                        if !has_auth_headers(&headers) {
                            return (
                                StatusCode::UNAUTHORIZED,
                                Json(json!({
                                    "code": "401",
                                    "msg": "Missing authentication headers",
                                    "data": [],
                                })),
                            )
                                .into_response();
                        }

                        state.spread_order_queries.lock().await.push(params);
                        Json(load_test_data("http_get_spread_orders.json")).into_response()
                    }
                },
            )
            .post(move |headers: HeaderMap, Json(payload): Json<Value>| {
                let state = spread_order_place_state.clone();

                async move {
                    if !has_auth_headers(&headers) {
                        return (
                            StatusCode::UNAUTHORIZED,
                            Json(json!({
                                "code": "401",
                                "msg": "Missing authentication headers",
                                "data": [],
                            })),
                        )
                            .into_response();
                    }

                    *state.last_spread_order_body.lock().await = Some(payload);
                    Json(json!({
                        "code": "0",
                        "msg": "",
                        "data": [
                            {
                                "ordId": "12345",
                                "clOrdId": "O-spread-entry",
                                "tag": "nautilus",
                                "sCode": "0",
                                "sMsg": "",
                            }
                        ],
                    }))
                    .into_response()
                }
            }),
        )
        .route(
            "/api/v5/sprd/cancel-order",
            post(move |headers: HeaderMap, Json(payload): Json<Value>| {
                let state = spread_cancel_state.clone();

                async move {
                    if !has_auth_headers(&headers) {
                        return (
                            StatusCode::UNAUTHORIZED,
                            Json(json!({
                                "code": "401",
                                "msg": "Missing authentication headers",
                                "data": [],
                            })),
                        )
                            .into_response();
                    }

                    *state.last_cancel_spread_order_body.lock().await = Some(payload);
                    Json(json!({
                        "code": "0",
                        "msg": "",
                        "data": [
                            {
                                "ordId": "12345",
                                "clOrdId": "O-spread-entry",
                                "sCode": "0",
                                "sMsg": "",
                                "ts": "1700000000000"
                            }
                        ],
                    }))
                    .into_response()
                }
            }),
        )
        .route(
            "/api/v5/sprd/mass-cancel",
            post(move |headers: HeaderMap, Json(payload): Json<Value>| {
                let state = spread_mass_cancel_state.clone();

                async move {
                    if !has_auth_headers(&headers) {
                        return (
                            StatusCode::UNAUTHORIZED,
                            Json(json!({
                                "code": "401",
                                "msg": "Missing authentication headers",
                                "data": [],
                            })),
                        )
                            .into_response();
                    }

                    *state.last_cancel_all_spread_orders_body.lock().await = Some(payload);
                    Json(json!({
                        "code": "0",
                        "msg": "",
                        "data": [],
                    }))
                    .into_response()
                }
            }),
        )
        .route(
            "/api/v5/sprd/orders-pending",
            get(
                move |headers: HeaderMap, Query(params): Query<HashMap<String, String>>| {
                    let state = spread_pending_state.clone();

                    async move {
                        if !has_auth_headers(&headers) {
                            return (
                                StatusCode::UNAUTHORIZED,
                                Json(json!({
                                    "code": "401",
                                    "msg": "Missing authentication headers",
                                    "data": [],
                                })),
                            )
                                .into_response();
                        }

                        let is_paged = params.contains_key("endId");
                        state
                            .spread_orders_pending_queries
                            .lock()
                            .await
                            .push(params);

                        let response = if is_paged {
                            okx_response(&[])
                        } else {
                            state
                                .spread_orders_pending_response
                                .lock()
                                .await
                                .clone()
                                .unwrap_or_else(|| load_test_data("http_get_spread_orders.json"))
                        };

                        Json(response).into_response()
                    }
                },
            ),
        )
        .route(
            "/api/v5/sprd/orders-history",
            get(
                move |headers: HeaderMap, Query(params): Query<HashMap<String, String>>| {
                    let state = spread_history_state.clone();

                    async move {
                        if !has_auth_headers(&headers) {
                            return (
                                StatusCode::UNAUTHORIZED,
                                Json(json!({
                                    "code": "401",
                                    "msg": "Missing authentication headers",
                                    "data": [],
                                })),
                            )
                                .into_response();
                        }

                        let is_paged = params.contains_key("endId");
                        state
                            .spread_orders_history_queries
                            .lock()
                            .await
                            .push(params);

                        let response = if is_paged {
                            okx_response(&[])
                        } else {
                            state
                                .spread_orders_history_response
                                .lock()
                                .await
                                .clone()
                                .unwrap_or_else(|| load_test_data("http_get_spread_orders.json"))
                        };

                        Json(response).into_response()
                    }
                },
            ),
        )
        .route(
            "/api/v5/sprd/trades",
            get(
                move |headers: HeaderMap, Query(params): Query<HashMap<String, String>>| {
                    let state = spread_trades_state.clone();

                    async move {
                        if !has_auth_headers(&headers) {
                            return (
                                StatusCode::UNAUTHORIZED,
                                Json(json!({
                                    "code": "401",
                                    "msg": "Missing authentication headers",
                                    "data": [],
                                })),
                            )
                                .into_response();
                        }

                        let is_paged = params.contains_key("endId");
                        state.spread_trade_queries.lock().await.push(params);

                        let response = if is_paged {
                            okx_response(&[])
                        } else {
                            state
                                .spread_trades_response
                                .lock()
                                .await
                                .clone()
                                .unwrap_or_else(|| load_test_data("http_get_spread_trades.json"))
                        };

                        Json(response).into_response()
                    }
                },
            ),
        )
        .route(
            "/api/v5/public/event-contract/series",
            get(move |Query(params): Query<HashMap<String, String>>| {
                let state = event_series_state.clone();
                async move {
                    state.event_series_queries.lock().await.push(params.clone());
                    if params.contains_key("seriesId") {
                        return Json(event_contract_series_fixture_response(&params))
                            .into_response();
                    }

                    Json(event_contract_series_response()).into_response()
                }
            }),
        )
        .route(
            "/api/v5/public/event-contract/markets",
            get(move |Query(params): Query<HashMap<String, String>>| {
                let state = event_market_state.clone();
                async move {
                    state.event_market_queries.lock().await.push(params.clone());
                    Json(event_contract_markets_response(&params)).into_response()
                }
            }),
        )
        .route(
            "/api/v5/public/mark-price",
            get(move |Query(params): Query<HashMap<String, String>>| {
                let state = mark_price_state.clone();
                async move {
                    state.mark_price_queries.lock().await.push(params.clone());

                    if params.get("instType").map(String::as_str) != Some("SWAP") {
                        return Json(json!({
                            "code": "51000",
                            "msg": "Parameter instType error",
                            "data": [],
                        }));
                    }

                    Json(load_test_data("http_get_mark_price.json"))
                }
            }),
        )
        .route(
            "/api/v5/public/opt-summary",
            get(move |Query(params): Query<HashMap<String, String>>| {
                let state = option_summary_state.clone();
                async move {
                    state.option_summary_queries.lock().await.push(params);
                    Json(load_test_data("http_get_option_summary.json")).into_response()
                }
            }),
        )
        .route(
            "/api/v5/public/price-limit",
            get(move |Query(params): Query<HashMap<String, String>>| {
                let state = price_limit_state.clone();
                async move {
                    state.price_limit_queries.lock().await.push(params);
                    Json(load_test_data("http_get_price_limit.json"))
                }
            }),
        )
        .route(
            "/api/v5/market/history-trades",
            get(move |Query(params): Query<HashMap<String, String>>| {
                let state = history_state.clone();
                async move {
                    *state.last_history_trades_query.lock().await = Some(params);
                    Json(json!({
                        "code": "0",
                        "msg": "",
                        "data": [],
                    }))
                }
            }),
        )
        .route(
            "/api/v5/account/config",
            get(move |headers: HeaderMap, uri: Uri, body: Bytes| {
                let state = account_configuration_state.clone();
                async move {
                    *state.account_configuration_request.lock().await = Some((headers, uri, body));
                    state
                        .account_configuration_response
                        .lock()
                        .await
                        .clone()
                        .unwrap_or_else(|| {
                            (
                                StatusCode::OK,
                                load_test_data("http_get_account_configuration.json").to_string(),
                            )
                        })
                }
            }),
        )
        .route(
            "/api/v5/account/balance",
            get(|headers: HeaderMap| async move {
                if !has_auth_headers(&headers) {
                    return (
                        StatusCode::UNAUTHORIZED,
                        Json(json!({
                            "code": "401",
                            "msg": "Missing authentication headers",
                            "data": [],
                        })),
                    )
                        .into_response();
                }

                Json(load_test_data("http_get_account_balance.json")).into_response()
            }),
        )
        .route(
            "/api/v5/trade/orders-pending",
            get(
                move |headers: HeaderMap, Query(params): Query<HashMap<String, String>>| {
                    let state = pending_state.clone();

                    async move {
                        if !has_auth_headers(&headers) {
                            return (
                                StatusCode::UNAUTHORIZED,
                                Json(json!({
                                    "code": "401",
                                    "msg": "Missing authentication headers",
                                    "data": [],
                                })),
                            )
                                .into_response();
                        }

                        let fixture =
                            if params.get("instId").map(String::as_str) == Some("ETH-USDT-SWAP") {
                                "http_get_orders_pending_with_attached_tp_sl.json"
                            } else {
                                "http_get_orders_pending.json"
                            };

                        *state.last_pending_orders_query.lock().await = Some(params);
                        Json(load_test_data(fixture)).into_response()
                    }
                },
            ),
        )
        .route(
            "/api/v5/trade/orders-history",
            get(
                move |headers: HeaderMap, Query(params): Query<HashMap<String, String>>| {
                    let state = order_history_state.clone();

                    async move {
                        if !has_auth_headers(&headers) {
                            return (
                                StatusCode::UNAUTHORIZED,
                                Json(json!({
                                    "code": "401",
                                    "msg": "Missing authentication headers",
                                    "data": [],
                                })),
                            )
                                .into_response();
                        }

                        *state.last_order_history_query.lock().await = Some(params);
                        let response = state
                            .order_history_response
                            .lock()
                            .await
                            .clone()
                            .unwrap_or_else(|| load_test_data("http_get_orders_history.json"));
                        Json(response).into_response()
                    }
                },
            ),
        )
        .route(
            "/api/v5/trade/order",
            get(
                move |headers: HeaderMap, Query(params): Query<HashMap<String, String>>| {
                    let state = order_detail_state.clone();

                    async move {
                        if !has_auth_headers(&headers) {
                            return (
                                StatusCode::UNAUTHORIZED,
                                Json(json!({
                                    "code": "401",
                                    "msg": "Missing authentication headers",
                                    "data": [],
                                })),
                            )
                                .into_response();
                        }

                        if params.get("clOrdId").map(String::as_str) == Some("O-missing-regular") {
                            return Json(json!({
                                "code": "51603",
                                "msg": "Order does not exist",
                                "data": [],
                            }))
                            .into_response();
                        }

                        *state.last_order_detail_query.lock().await = Some(params);
                        let response = state
                            .order_history_response
                            .lock()
                            .await
                            .clone()
                            .unwrap_or_else(|| load_test_data("http_get_orders_history.json"));
                        Json(response).into_response()
                    }
                },
            )
            .post(move |headers: HeaderMap, Json(payload): Json<Value>| {
                let state = order_place_state.clone();

                async move {
                    if !has_auth_headers(&headers) {
                        return (
                            StatusCode::UNAUTHORIZED,
                            Json(json!({
                                "code": "401",
                                "msg": "Missing authentication headers",
                                "data": [],
                            })),
                        )
                            .into_response();
                    }

                    *state.last_order_body.lock().await = Some(payload);

                    let response = state
                        .place_order_response
                        .lock()
                        .await
                        .clone()
                        .unwrap_or_else(|| {
                            json!({
                                "code": "0",
                                "msg": "",
                                "data": [
                                    {
                                        "ordId": "12345",
                                        "clOrdId": "O-bracket-entry",
                                        "sCode": "0",
                                        "sMsg": "Order placed",
                                    }
                                ],
                            })
                        });

                    Json(response).into_response()
                }
            }),
        )
        .route(
            "/api/v5/trade/cancel-batch-orders",
            post(move |headers: HeaderMap, Json(payload): Json<Value>| {
                let state = order_cancel_state.clone();

                async move {
                    if !has_auth_headers(&headers) {
                        return (
                            StatusCode::UNAUTHORIZED,
                            Json(json!({
                                "code": "401",
                                "msg": "Missing authentication headers",
                                "data": [],
                            })),
                        )
                            .into_response();
                    }

                    *state.last_cancel_order_body.lock().await = Some(payload);

                    let response = state
                        .cancel_order_response
                        .lock()
                        .await
                        .clone()
                        .unwrap_or_else(|| {
                            json!({
                                "code": "0",
                                "msg": "",
                                "data": [
                                    {
                                        "ordId": "12345",
                                        "clOrdId": "O-cancel",
                                        "sCode": "0",
                                        "sMsg": "",
                                        "ts": "1700000000000"
                                    }
                                ],
                            })
                        });

                    Json(response).into_response()
                }
            }),
        )
        .route(
            "/api/v5/trade/orders-algo-pending",
            get(
                move |headers: HeaderMap, Query(params): Query<HashMap<String, String>>| {
                    let state = algo_pending_state.clone();

                    async move {
                        if !has_auth_headers(&headers) {
                            return (
                                StatusCode::UNAUTHORIZED,
                                Json(json!({
                                    "code": "401",
                                    "msg": "Missing authentication headers",
                                    "data": [],
                                })),
                            )
                                .into_response();
                        }

                        state.algo_pending_queries.lock().await.push(params.clone());

                        if params.contains_key("state") {
                            return Json(json!({
                                "code": "51000",
                                "msg": "Parameter state error",
                                "data": [],
                            }))
                            .into_response();
                        }

                        if params.get("algoClOrdId").map(String::as_str) == Some("O-attached-oco") {
                            if params.get("ordType").map(String::as_str) != Some("oco") {
                                return (
                                    StatusCode::BAD_REQUEST,
                                    Json(json!({
                                        "code": "51000",
                                        "msg": "Parameter ordType error",
                                        "data": [],
                                    })),
                                )
                                    .into_response();
                            }

                            return Json(load_test_data(
                                "http_get_orders_algo_pending_attached_oco.json",
                            ))
                            .into_response();
                        }

                        if let Some(response) = state.algo_pending_response.lock().await.clone() {
                            return Json(response).into_response();
                        }

                        let fixture = if params.get("algoClOrdId").map(String::as_str)
                            == Some("O-close-frac-status")
                        {
                            "http_get_orders_algo_pending_close_fraction.json"
                        } else {
                            "http_get_orders_algo_pending.json"
                        };

                        Json(load_test_data(fixture)).into_response()
                    }
                },
            ),
        )
        .route(
            "/api/v5/trade/orders-algo-history",
            get(
                move |headers: HeaderMap, Query(params): Query<HashMap<String, String>>| {
                    let state = algo_history_state.clone();

                    async move {
                        if !has_auth_headers(&headers) {
                            return (
                                StatusCode::UNAUTHORIZED,
                                Json(json!({
                                    "code": "401",
                                    "msg": "Missing authentication headers",
                                    "data": [],
                                })),
                            )
                                .into_response();
                        }

                        state.algo_history_queries.lock().await.push(params.clone());
                        if params.get("algoClOrdId").map(String::as_str) == Some("O-attached-oco") {
                            if params.get("ordType").map(String::as_str) != Some("oco") {
                                return (
                                    StatusCode::BAD_REQUEST,
                                    Json(json!({
                                        "code": "51000",
                                        "msg": "Parameter ordType error",
                                        "data": [],
                                    })),
                                )
                                    .into_response();
                            }

                            return Json(json!({
                                "code": "0",
                                "msg": "",
                                "data": [],
                            }))
                            .into_response();
                        }

                        if params.get("algoClOrdId").map(String::as_str)
                            == Some("O-close-frac-status")
                        {
                            return Json(json!({
                                "code": "0",
                                "msg": "",
                                "data": [],
                            }))
                            .into_response();
                        }

                        if let Some(requested_state) = params.get("state")
                            && let Some(response) = state
                                .algo_history_responses
                                .lock()
                                .await
                                .get(requested_state)
                                .cloned()
                        {
                            return Json(response).into_response();
                        }

                        let mut response = load_test_data("http_get_orders_algo_history.json");
                        if let Some(requested_state) = params.get("state") {
                            response["data"][0]["state"] = json!(requested_state);
                        }

                        Json(response).into_response()
                    }
                },
            ),
        )
        .route(
            "/api/v5/trade/order-algo",
            get(
                move |headers: HeaderMap, Query(params): Query<HashMap<String, String>>| {
                    let state = algo_details_state.clone();

                    async move {
                        if !has_auth_headers(&headers) {
                            return (
                                StatusCode::UNAUTHORIZED,
                                Json(json!({
                                    "code": "401",
                                    "msg": "Missing authentication headers",
                                    "data": [],
                                })),
                            )
                                .into_response();
                        }

                        if params.get("algoClOrdId").map(String::as_str) == Some("O-missing") {
                            return Json(json!({
                                "code": "51603",
                                "msg": "Order does not exist",
                                "data": [],
                            }))
                            .into_response();
                        }

                        let fixture = match params.get("algoClOrdId").map(String::as_str) {
                            Some("O-attached-oco") => {
                                "http_get_orders_algo_pending_attached_oco.json"
                            }
                            Some("O-close-frac-status") => {
                                "http_get_orders_algo_pending_close_fraction.json"
                            }
                            _ => "http_get_orders_algo_history.json",
                        };

                        state.algo_details_queries.lock().await.push(params);
                        Json(load_test_data(fixture)).into_response()
                    }
                },
            )
            .post(move |headers: HeaderMap, Json(payload): Json<Value>| {
                let state = algo_order_state.clone();

                async move {
                    if !has_auth_headers(&headers) {
                        return (
                            StatusCode::UNAUTHORIZED,
                            Json(json!({
                                "code": "401",
                                "msg": "Missing authentication headers",
                                "data": [],
                            })),
                        )
                            .into_response();
                    }

                    *state.last_algo_order_body.lock().await = Some(payload);
                    Json(load_test_data("http_place_algo_order_response.json")).into_response()
                }
            }),
        )
        .route(
            "/api/v5/trade/cancel-algos",
            post(|headers: HeaderMap| async move {
                if !has_auth_headers(&headers) {
                    return (
                        StatusCode::UNAUTHORIZED,
                        Json(json!({
                            "code": "401",
                            "msg": "Missing authentication headers",
                            "data": [],
                        })),
                    )
                        .into_response();
                }

                Json(load_test_data("http_cancel_algo_order_response.json")).into_response()
            }),
        )
        .route(
            "/api/v5/account/set-position-mode",
            post(|headers: HeaderMap| async move {
                if !has_auth_headers(&headers) {
                    return (
                        StatusCode::UNAUTHORIZED,
                        Json(json!({
                            "code": "401",
                            "msg": "Missing authentication headers",
                            "data": [],
                        })),
                    )
                        .into_response();
                }

                Json(load_test_data("http_set_position_mode_response.json")).into_response()
            }),
        )
        .route(
            "/api/v5/account/trade-fee",
            get(move |headers: HeaderMap, uri: Uri, body: Bytes| {
                let state = trade_fee_state.clone();

                async move {
                    let authenticated = has_auth_headers(&headers);
                    *state.trade_fee_request.lock().await = Some((headers, uri, body));

                    if !authenticated {
                        return (
                            StatusCode::UNAUTHORIZED,
                            Json(json!({
                                "code": "401",
                                "msg": "Missing authentication headers",
                                "data": [],
                            })),
                        )
                            .into_response();
                    }

                    Json(
                        state
                            .trade_fee_response
                            .lock()
                            .await
                            .clone()
                            .unwrap_or_else(|| load_test_data("http_get_trade_fee_response.json")),
                    )
                    .into_response()
                }
            }),
        )
        .route(
            "/api/v5/account/positions",
            get(move |headers: HeaderMap| {
                let state = positions_state.clone();

                async move {
                    if !has_auth_headers(&headers) {
                        return (
                            StatusCode::UNAUTHORIZED,
                            Json(json!({
                                "code": "401",
                                "msg": "Missing authentication headers",
                                "data": [],
                            })),
                        )
                            .into_response();
                    }

                    let response = state
                        .positions_response
                        .lock()
                        .await
                        .clone()
                        .unwrap_or_else(|| load_test_data("http_get_positions.json"));
                    Json(response).into_response()
                }
            }),
        )
        .route(
            "/api/v5/trade/fills",
            get(|headers: HeaderMap| async move {
                if !has_auth_headers(&headers) {
                    return (
                        StatusCode::UNAUTHORIZED,
                        Json(json!({
                            "code": "401",
                            "msg": "Missing authentication headers",
                            "data": [],
                        })),
                    )
                        .into_response();
                }

                Json(json!({
                    "code": "0",
                    "msg": "",
                    "data": [load_test_data("http_transaction_detail.json")],
                }))
                .into_response()
            }),
        )
        .route(
            "/api/v5/public/position-tiers",
            get(|| async { Json(load_test_data("http_get_position_tiers.json")) }),
        )
}

async fn start_test_server(state: Arc<TestServerState>) -> SocketAddr {
    let router = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    wait_for_server(addr, "/api/v5/public/instruments").await;
    addr
}

#[rstest]
#[case::book_snapshot(RequiredInstrumentCachePath::BookSnapshot)]
#[case::orderbook_snapshot(RequiredInstrumentCachePath::OrderbookSnapshot)]
#[case::trades(RequiredInstrumentCachePath::Trades)]
#[case::bars(RequiredInstrumentCachePath::Bars)]
#[tokio::test]
async fn test_public_market_data_request_missing_cached_instrument_returns_lookup_error(
    #[case] path: RequiredInstrumentCachePath,
) {
    let client = OKXHttpClient::new(
        Some("http://127.0.0.1:9".to_string()),
        1,
        0,
        1,
        1,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();
    let instrument_id = InstrumentId::from("BTC-USDT-SWAP.OKX");

    let result = match path {
        RequiredInstrumentCachePath::BookSnapshot => client
            .request_book_snapshot(instrument_id, None)
            .await
            .map(|_| ()),
        RequiredInstrumentCachePath::OrderbookSnapshot => client
            .request_orderbook_snapshot(instrument_id, None)
            .await
            .map(|_| ()),
        RequiredInstrumentCachePath::Trades => client
            .request_trades(instrument_id, None, None, None)
            .await
            .map(|_| ()),
        RequiredInstrumentCachePath::Bars => {
            let bar_type = BarType::from("BTC-USDT-SWAP.OKX-1-MINUTE-LAST-EXTERNAL");
            client
                .request_bars(bar_type, None, None, None)
                .await
                .map(|_| ())
        }
    };

    assert_eq!(
        result.unwrap_err().to_string(),
        InstrumentLookupError::not_found(instrument_id).to_string()
    );
}

#[rstest]
#[tokio::test]
async fn test_request_instrument_missing_instrument_returns_lookup_error() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let client = OKXHttpClient::new(
        Some(format!("http://{addr}")),
        1,
        0,
        1,
        1,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();
    let instrument_id = InstrumentId::from("BTC-ABOVE-DAILY-260224-1600-99999.OKX");

    let message = client
        .request_instrument(instrument_id)
        .await
        .unwrap_err()
        .to_string();

    assert!(
        message.contains(&InstrumentLookupError::not_found(instrument_id).to_string()),
        "expected canonical lookup error, was {message}"
    );
}

#[rstest]
#[tokio::test]
async fn test_request_instrument_selects_exact_spot_row() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let client = OKXHttpClient::new(
        Some(format!("http://{addr}")),
        1,
        0,
        1,
        1,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();
    let requested = InstrumentId::from("ETH-USD.OKX");

    let returned = client.request_instrument(requested).await.unwrap();

    assert_eq!(returned.id(), requested);
    assert_eq!(
        client
            .get_instrument(&requested.symbol.inner())
            .map(|inst| inst.id()),
        Some(requested)
    );
    assert!(client.get_instrument(&Ustr::from("BTC-USD")).is_none());
}

#[rstest]
#[tokio::test]
async fn test_http_get_instruments_returns_data() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");

    let params = GetInstrumentsParamsBuilder::default()
        .inst_type(OKXInstrumentType::Spot)
        .build()
        .unwrap();
    let client = OKXRawHttpClient::new(
        Some(base_url.clone()),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let instruments = client.get_instruments(params).await.unwrap();

    assert_eq!(instruments.len(), 5);
    assert_eq!(instruments[0].inst_type, OKXInstrumentType::Spot);
    assert_eq!(instruments[0].rpi_min_level, Some(5));
    assert_eq!(instruments[0].rpi_min_px_band, Some(Decimal::from(20)));
}

#[rstest]
#[tokio::test]
async fn test_http_get_spreads_returns_data() {
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let base_url = format!("http://{addr}");

    let params = GetSpreadsParamsBuilder::default()
        .state("live")
        .sprd_id("ETH-USD-SWAP_ETH-USD-231229")
        .build()
        .unwrap();
    let client = OKXRawHttpClient::new(
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let spreads = client.get_spreads(params).await.unwrap();
    let queries = state.spread_queries.lock().await;

    assert_eq!(spreads.len(), 1);
    assert_eq!(spreads[0].sprd_id, "ETH-USD-SWAP_ETH-USD-231229");
    assert_eq!(spreads[0].legs.len(), 2);
    assert_eq!(queries[0].get("state").map(String::as_str), Some("live"));
    assert_eq!(
        queries[0].get("sprdId").map(String::as_str),
        Some("ETH-USD-SWAP_ETH-USD-231229")
    );
}

#[rstest]
#[tokio::test]
async fn test_http_request_spread_instruments_parses_and_caches() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");

    let client = OKXHttpClient::new(
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let instruments = client
        .request_spread_instruments(
            GetSpreadsParamsBuilder::default()
                .state("live")
                .build()
                .unwrap(),
        )
        .await
        .unwrap();
    client.cache_instruments(&instruments);
    let cached = client
        .get_instrument(&Ustr::from("ETH-USD-SWAP_ETH-USD-231229"))
        .expect("spread must be cached");

    assert_eq!(instruments.len(), 2);
    assert!(matches!(
        instruments[0],
        InstrumentAny::CryptoFuturesSpread(_)
    ));
    assert!(matches!(cached, InstrumentAny::CryptoFuturesSpread(_)));
}

#[rstest]
#[case::exact_after_unrelated("BTC-USDT_BTC-USDT-SWAP.OKX", true, None)]
#[case::unrelated_only(
    "SOL-USDT_SOL-USDT-SWAP.OKX",
    true,
    Some(
        "expected instrument SOL-USDT_SOL-USDT-SWAP.OKX, received ETH-USD-SWAP_ETH-USD-231229.OKX"
    )
)]
#[case::empty(
    "SOL-USDT_SOL-USDT-SWAP.OKX",
    false,
    Some("Spread instrument SOL-USDT_SOL-USDT-SWAP not found")
)]
#[tokio::test]
async fn test_http_request_spread_instrument_by_id(
    #[case] requested: &str,
    #[case] ignore_instrument_id_filters: bool,
    #[case] expected_error: Option<&str>,
) {
    let state = Arc::new(TestServerState {
        ignore_instrument_id_filters,
        ..Default::default()
    });

    let addr = start_test_server(state.clone()).await;
    let base_url = format!("http://{addr}");

    let client = OKXHttpClient::new(
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let instrument_id = InstrumentId::from(requested);
    let result = client.request_instrument(instrument_id).await;
    let queries = state.spread_queries.lock().await;

    if let Some(expected_error) = expected_error {
        let error = result.unwrap_err();
        assert!(error.to_string().contains(expected_error), "{error}");
        assert!(
            client
                .get_instrument(&instrument_id.symbol.inner())
                .is_none()
        );
    } else {
        let instrument = result.unwrap();
        assert!(matches!(instrument, InstrumentAny::CryptoFuturesSpread(_)));
        assert_eq!(instrument.id(), instrument_id);
        assert_eq!(
            client
                .get_instrument(&instrument_id.symbol.inner())
                .map(|inst| inst.id()),
            Some(instrument_id)
        );
    }

    assert!(
        client
            .get_instrument(&Ustr::from("ETH-USD-SWAP_ETH-USD-231229"))
            .is_none()
    );
    assert_eq!(queries.len(), 1);
    assert_eq!(
        queries[0].get("sprdId").map(String::as_str),
        Some(instrument_id.symbol.as_str())
    );
}

#[rstest]
#[case("BTC-USD_UM_XPERP-310404")]
#[case("BTC-USD_UM-261030")]
#[tokio::test]
async fn test_usd_margined_futures_use_regular_http_endpoints(#[case] symbol: &str) {
    let mut instruments = load_test_data("http_get_instruments_futures.json");
    instruments["data"].as_array_mut().unwrap().truncate(1);
    instruments["data"][0]["instId"] = json!(symbol);
    let requests = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let captured = requests.clone();
    let router = Router::new().fallback(
        move |uri: Uri, Query(params): Query<HashMap<String, String>>, body: Bytes| {
            let requests = captured.clone();
            let instruments = instruments.clone();

            async move {
                let body = if body.is_empty() {
                    Value::Null
                } else {
                    serde_json::from_slice(&body).unwrap()
                };

                requests
                    .lock()
                    .await
                    .push((uri.path().to_string(), params, body));

                let response = match uri.path() {
                    "/api/v5/public/instruments" => instruments,
                    "/api/v5/trade/order" | "/api/v5/trade/cancel-batch-orders" => {
                        json!({"code": "0", "msg": "", "data": [load_test_data("http_place_order_response.json")]})
                    }
                    "/api/v5/trade/orders-pending"
                    | "/api/v5/trade/orders-history"
                    | "/api/v5/trade/fills" => json!({"code": "0", "msg": "", "data": []}),
                    path => panic!("unexpected endpoint: {path}"),
                };

                Json(response)
            }
        },
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let client = OKXHttpClient::with_credentials(
        Some("test_key".into()),
        Some("test_secret".into()),
        Some("test_passphrase".into()),
        Some(format!("http://{addr}")),
        2,
        0,
        1,
        1,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();
    let instrument_id = InstrumentId::from(format!("{symbol}.OKX").as_str());
    let instrument = client.request_instrument(instrument_id).await.unwrap();
    let placed = client
        .place_order_with_domain_types(
            instrument_id,
            OKXTradeMode::Cross,
            ClientOrderId::from("OFUTUREHTTP"),
            OrderSide::Buy,
            OrderType::Limit,
            Quantity::from("3"),
            Some(TimeInForce::Gtc),
            Some(Price::from("65000.1")),
            None,
            Some(true),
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
        )
        .await
        .unwrap();
    let canceled = client
        .cancel_order(
            instrument_id,
            Some(ClientOrderId::from("OFUTUREHTTP")),
            None,
        )
        .await
        .unwrap();
    let canceled_all = client.cancel_all_orders(instrument_id).await.unwrap();
    let reports = client
        .request_order_status_reports(
            AccountId::from("OKX-001"),
            None,
            Some(instrument_id),
            None,
            None,
            false,
            None,
        )
        .await
        .unwrap();
    let fills = client
        .request_fill_reports(
            AccountId::from("OKX-001"),
            None,
            Some(instrument_id),
            None,
            None,
            None,
        )
        .await
        .unwrap();
    let requests = requests.lock().await;
    server.abort();
    let mut paths = requests
        .iter()
        .map(|(path, _, _)| path.as_str())
        .collect::<Vec<_>>();
    paths.sort_unstable();

    assert!(matches!(instrument, InstrumentAny::CryptoFuture(_)));
    assert_eq!(placed.ord_id, Some(Ustr::from("12345678901234567890")));
    assert_eq!(canceled.ord_id, "12345678901234567890");
    assert_eq!(canceled_all.len(), 0);
    assert_eq!(reports.len(), 0);
    assert_eq!(fills.len(), 0);
    assert_eq!(
        paths,
        vec![
            "/api/v5/public/instruments",
            "/api/v5/trade/cancel-batch-orders",
            "/api/v5/trade/fills",
            "/api/v5/trade/order",
            "/api/v5/trade/orders-history",
            "/api/v5/trade/orders-pending",
            "/api/v5/trade/orders-pending",
        ]
    );
    assert_eq!(
        requests[0].1,
        HashMap::from([
            ("instType".to_string(), "FUTURES".to_string()),
            ("instId".to_string(), symbol.to_string())
        ])
    );
    assert_eq!(
        requests[1].2,
        json!({
            "instId": symbol, "tdMode": "cross", "clOrdId": "OFUTUREHTTP",
            "tag": OKX_NAUTILUS_BROKER_ID, "side": "buy", "ordType": "limit",
            "sz": "3", "px": "65000.1", "reduceOnly": true, "posSide": "net",
        })
    );
    assert_eq!(
        requests[2].2,
        json!([{"instId": symbol, "clOrdId": "OFUTUREHTTP"}])
    );

    for (_, params, _) in &requests[3..] {
        assert_eq!(params.get("instType").map(String::as_str), Some("FUTURES"));
        assert_eq!(params.get("instId").map(String::as_str), Some(symbol));
    }
}

#[rstest]
#[tokio::test]
async fn test_http_place_order_with_domain_types_routes_spread_request() {
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let base_url = format!("http://{addr}");

    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let response = client
        .place_order_with_domain_types(
            InstrumentId::from("ETH-USD-SWAP_ETH-USD-231229.OKX"),
            OKXTradeMode::Cross,
            ClientOrderId::from("O-spread-entry"),
            OrderSide::Buy,
            OrderType::Limit,
            Quantity::from("10"),
            Some(TimeInForce::Gtc),
            Some(Price::from("1.25")),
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
            None,
        )
        .await
        .unwrap();
    let body = state
        .last_spread_order_body
        .lock()
        .await
        .clone()
        .expect("spread order body must be captured");

    assert_eq!(response.ord_id, Some(Ustr::from("12345")));
    assert_eq!(body["sprdId"], "ETH-USD-SWAP_ETH-USD-231229");
    assert_eq!(body["clOrdId"], "O-spread-entry");
    assert_eq!(body["side"], "buy");
    assert_eq!(body["ordType"], "limit");
    assert_eq!(body["sz"], "10");
    assert_eq!(body["px"], "1.25");
}

#[rstest]
#[tokio::test]
async fn test_http_cancel_order_routes_spread_request() {
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let base_url = format!("http://{addr}");

    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let response = client
        .cancel_order(
            InstrumentId::from("ETH-USD-SWAP_ETH-USD-231229.OKX"),
            Some(ClientOrderId::from("O-spread-entry")),
            None,
        )
        .await
        .unwrap();
    let body = state
        .last_cancel_spread_order_body
        .lock()
        .await
        .clone()
        .expect("spread cancel body must be captured");

    assert_eq!(response.ord_id, "12345");
    assert_eq!(body["clOrdId"], "O-spread-entry");
    assert!(body.get("ordId").is_none());
}

#[rstest]
#[tokio::test]
async fn test_http_cancel_all_orders_routes_spread_request() {
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let base_url = format!("http://{addr}");

    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let response = client
        .cancel_all_orders(InstrumentId::from("ETH-USD-SWAP_ETH-USD-231229.OKX"))
        .await
        .unwrap();
    let body = state
        .last_cancel_all_spread_orders_body
        .lock()
        .await
        .clone()
        .expect("spread mass cancel body must be captured");

    assert!(response.is_empty());
    assert_eq!(body["sprdId"], "ETH-USD-SWAP_ETH-USD-231229");
}

#[rstest]
#[case::market_order(
    InstrumentId::from("ETH-USD-SWAP_ETH-USD-231229.OKX"),
    OrderSide::Buy,
    OrderType::Market,
    Some(TimeInForce::Gtc),
    Some(Price::from("1.25")),
    "OKX spread orders support Limit orders only"
)]
#[case::fok_time_in_force(
    InstrumentId::from("ETH-USD-SWAP_ETH-USD-231229.OKX"),
    OrderSide::Buy,
    OrderType::Limit,
    Some(TimeInForce::Fok),
    Some(Price::from("1.25")),
    "OKX spread orders do not support FOK time-in-force"
)]
#[case::missing_price(
    InstrumentId::from("ETH-USD-SWAP_ETH-USD-231229.OKX"),
    OrderSide::Buy,
    OrderType::Limit,
    Some(TimeInForce::Gtc),
    None,
    "OKX spread orders require a limit price"
)]
#[tokio::test]
async fn test_http_place_order_with_domain_types_rejects_invalid_spread_inputs(
    #[case] instrument_id: InstrumentId,
    #[case] order_side: OrderSide,
    #[case] order_type: OrderType,
    #[case] time_in_force: Option<TimeInForce>,
    #[case] price: Option<Price>,
    #[case] expected_message: &str,
) {
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let base_url = format!("http://{addr}");

    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let error = client
        .place_order_with_domain_types(
            instrument_id,
            OKXTradeMode::Cross,
            ClientOrderId::from("O-spread-entry"),
            order_side,
            order_type,
            Quantity::from("10"),
            time_in_force,
            price,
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
            None,
        )
        .await
        .unwrap_err();
    let captured_body = state.last_spread_order_body.lock().await;

    match error {
        OKXHttpError::ValidationError(message) => {
            assert!(
                message.contains(expected_message),
                "expected validation message containing {expected_message:?}, was {message:?}"
            );
        }
        other => panic!("Expected validation error, was {other:?}"),
    }

    assert!(captured_body.is_none());
}

#[rstest]
#[tokio::test]
async fn test_http_request_order_status_reports_routes_spread_request() {
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let base_url = format!("http://{addr}");

    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let instruments = client
        .request_spread_instruments(GetSpreadsParamsBuilder::default().build().unwrap())
        .await
        .unwrap();
    client.cache_instruments(&instruments);
    let start = Timestamp::from_millisecond(1_700_000_000_000).unwrap();
    let end = Timestamp::from_millisecond(1_700_000_002_000).unwrap();

    let reports = client
        .request_order_status_reports(
            AccountId::new("OKX-001"),
            None,
            Some(InstrumentId::from("ETH-USD-SWAP_ETH-USD-231229.OKX")),
            Some(start),
            Some(end),
            false,
            Some(50),
        )
        .await
        .unwrap();
    let pending_queries = state.spread_orders_pending_queries.lock().await;
    let history_queries = state.spread_orders_history_queries.lock().await;
    let report = reports.first().expect("expected spread order report");

    assert_eq!(reports.len(), 1);
    assert_eq!(
        report.instrument_id,
        InstrumentId::from("ETH-USD-SWAP_ETH-USD-231229.OKX")
    );
    assert_eq!(
        report.client_order_id,
        Some(ClientOrderId::from("O-spread-entry"))
    );
    assert_eq!(report.order_status, OrderStatus::PartiallyFilled);
    assert_eq!(report.quantity, Quantity::from("10"));
    assert_eq!(report.filled_qty, Quantity::from("5"));
    assert_eq!(
        pending_queries[0].get("sprdId").map(String::as_str),
        Some("ETH-USD-SWAP_ETH-USD-231229")
    );
    assert_eq!(
        history_queries[0].get("sprdId").map(String::as_str),
        Some("ETH-USD-SWAP_ETH-USD-231229")
    );
    assert_eq!(
        history_queries[0].get("begin").map(String::as_str),
        Some("1700000000000")
    );
    assert_eq!(
        history_queries[0].get("end").map(String::as_str),
        Some("1700000002000")
    );
    assert_eq!(
        history_queries[0].get("limit").map(String::as_str),
        Some("50")
    );
    assert!(!pending_queries[0].contains_key("begin"));
    assert!(!pending_queries[0].contains_key("end"));
}

#[rstest]
#[tokio::test]
async fn test_http_request_order_status_reports_without_filters_routes_spread_request() {
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let base_url = format!("http://{addr}");

    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let instruments = client
        .request_spread_instruments(GetSpreadsParamsBuilder::default().build().unwrap())
        .await
        .unwrap();
    client.cache_instruments(&instruments);

    let reports = client
        .request_order_status_reports(
            AccountId::new("OKX-001"),
            None,
            None,
            None,
            None,
            false,
            None,
        )
        .await
        .unwrap();
    let pending_queries = state.spread_orders_pending_queries.lock().await;
    let history_queries = state.spread_orders_history_queries.lock().await;

    assert_eq!(reports.len(), 1);
    assert!(!pending_queries[0].contains_key("sprdId"));
    assert!(!history_queries[0].contains_key("sprdId"));
}

#[rstest]
#[tokio::test]
async fn test_http_request_order_status_reports_paginates_spread_history() {
    let state = Arc::new(TestServerState::default());
    *state.spread_orders_history_response.lock().await = Some(spread_order_response(100));
    let addr = start_test_server(state.clone()).await;
    let base_url = format!("http://{addr}");

    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let instruments = client
        .request_spread_instruments(GetSpreadsParamsBuilder::default().build().unwrap())
        .await
        .unwrap();
    client.cache_instruments(&instruments);

    let reports = client
        .request_order_status_reports(
            AccountId::new("OKX-001"),
            None,
            Some(InstrumentId::from("ETH-USD-SWAP_ETH-USD-231229.OKX")),
            None,
            None,
            false,
            Some(150),
        )
        .await
        .unwrap();
    let history_queries = state.spread_orders_history_queries.lock().await;

    assert_eq!(reports.len(), 101);
    assert_eq!(history_queries.len(), 2);
    assert_eq!(
        history_queries[0].get("limit").map(String::as_str),
        Some("100")
    );
    assert!(!history_queries[0].contains_key("endId"));
    assert_eq!(
        history_queries[1].get("endId").map(String::as_str),
        Some("100099")
    );
}

#[rstest]
#[tokio::test]
async fn test_http_request_order_status_reports_paginates_pending_spreads() {
    let state = Arc::new(TestServerState::default());
    *state.spread_orders_pending_response.lock().await = Some(spread_order_response(100));
    let addr = start_test_server(state.clone()).await;
    let base_url = format!("http://{addr}");

    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let instruments = client
        .request_spread_instruments(GetSpreadsParamsBuilder::default().build().unwrap())
        .await
        .unwrap();
    client.cache_instruments(&instruments);

    let reports = client
        .request_order_status_reports(
            AccountId::new("OKX-001"),
            None,
            Some(InstrumentId::from("ETH-USD-SWAP_ETH-USD-231229.OKX")),
            None,
            None,
            true,
            Some(150),
        )
        .await
        .unwrap();
    let pending_queries = state.spread_orders_pending_queries.lock().await;

    assert_eq!(reports.len(), 100);
    assert_eq!(pending_queries.len(), 2);
    assert_eq!(
        pending_queries[0].get("limit").map(String::as_str),
        Some("100")
    );
    assert!(!pending_queries[0].contains_key("endId"));
    assert_eq!(
        pending_queries[1].get("endId").map(String::as_str),
        Some("100099")
    );
}

#[rstest]
#[case::generic(false)]
#[case::spread(true)]
#[tokio::test]
async fn test_http_request_fill_reports_routes_spread_request(#[case] spread_endpoint: bool) {
    let state = Arc::new(TestServerState::default());
    let mut response = load_test_data("http_get_spread_trades.json");
    for (trade_id, ts) in [("9000", "1699999999999"), ("9002", "1700000002001")] {
        let mut outside = response["data"][0].clone();
        outside["tradeId"] = json!(trade_id);
        outside["ts"] = json!(ts);
        outside["legs"][0]["fee"] = json!("");
        response["data"].as_array_mut().unwrap().push(outside);
    }

    *state.spread_trades_response.lock().await = Some(response);
    let addr = start_test_server(state.clone()).await;
    let base_url = format!("http://{addr}");

    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let start = Timestamp::from_millisecond(1_700_000_000_000).unwrap();
    let end = Timestamp::from_millisecond(1_700_000_002_000).unwrap();

    let instrument_id = InstrumentId::from("ETH-USD-SWAP_ETH-USD-231229.OKX");

    let reports = if spread_endpoint {
        client
            .request_spread_fill_reports(
                AccountId::new("OKX-001"),
                Some(instrument_id),
                Some(start),
                Some(end),
                Some(50),
            )
            .await
            .unwrap()
    } else {
        client
            .request_fill_reports(
                AccountId::new("OKX-001"),
                None,
                Some(instrument_id),
                Some(start),
                Some(end),
                Some(50),
            )
            .await
            .unwrap()
    };

    let trade_queries = state.spread_trade_queries.lock().await;
    let report = reports.first().expect("expected spread fill report");

    let lookups = state.spread_queries.lock().await;
    assert_eq!(lookups.len(), 1);
    assert_eq!(
        lookups[0].get("sprdId").map(String::as_str),
        Some("ETH-USD-SWAP_ETH-USD-231229")
    );
    assert_eq!(
        client
            .get_instrument(&instrument_id.symbol.inner())
            .unwrap()
            .id(),
        instrument_id
    );
    assert_eq!(reports.len(), 1);
    assert_eq!(
        report.client_order_id,
        Some(ClientOrderId::from("O-spread-entry"))
    );
    assert_eq!(
        report.instrument_id,
        InstrumentId::from("ETH-USD-SWAP_ETH-USD-231229.OKX")
    );
    assert_eq!(report.last_qty, Quantity::from("5"));
    assert_eq!(report.last_px, Price::from("1.20"));
    assert_eq!(report.liquidity_side, LiquiditySide::Taker);
    assert_eq!(
        trade_queries[0].get("sprdId").map(String::as_str),
        Some("ETH-USD-SWAP_ETH-USD-231229")
    );
    assert_eq!(
        trade_queries[0].get("begin").map(String::as_str),
        Some("1700000000000")
    );
    assert_eq!(
        trade_queries[0].get("end").map(String::as_str),
        Some("1700000002000")
    );
    assert_eq!(
        trade_queries[0].get("limit").map(String::as_str),
        Some("50")
    );
}

#[rstest]
#[case::warm(true, 1)]
#[case::cold(false, 0)]
#[tokio::test]
async fn test_http_request_fill_reports_without_filters_routes_spread_request(
    #[case] cached: bool,
    #[case] expected_reports: usize,
) {
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let base_url = format!("http://{addr}");

    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    if cached {
        let instruments = client
            .request_spread_instruments(GetSpreadsParamsBuilder::default().build().unwrap())
            .await
            .unwrap();
        client.cache_instruments(&instruments);
    }

    let reports = client
        .request_fill_reports(AccountId::new("OKX-001"), None, None, None, None, None)
        .await
        .unwrap();
    let trade_queries = state.spread_trade_queries.lock().await;

    assert_eq!(reports.len(), expected_reports);
    assert_eq!(state.spread_queries.lock().await.len(), usize::from(cached));
    assert!(!trade_queries[0].contains_key("sprdId"));
}

#[rstest]
#[tokio::test]
async fn test_http_request_fill_reports_paginates_spread_trades() {
    let state = Arc::new(TestServerState::default());
    *state.spread_trades_response.lock().await = Some(spread_trade_response(100));
    let addr = start_test_server(state.clone()).await;
    let base_url = format!("http://{addr}");

    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let instruments = client
        .request_spread_instruments(GetSpreadsParamsBuilder::default().build().unwrap())
        .await
        .unwrap();
    client.cache_instruments(&instruments);

    let reports = client
        .request_fill_reports(
            AccountId::new("OKX-001"),
            None,
            Some(InstrumentId::from("ETH-USD-SWAP_ETH-USD-231229.OKX")),
            None,
            None,
            Some(150),
        )
        .await
        .unwrap();
    let trade_queries = state.spread_trade_queries.lock().await;

    assert_eq!(reports.len(), 100);
    assert_eq!(trade_queries.len(), 2);
    assert_eq!(
        trade_queries[0].get("limit").map(String::as_str),
        Some("100")
    );
    assert!(!trade_queries[0].contains_key("endId"));
    assert_eq!(
        trade_queries[1].get("endId").map(String::as_str),
        Some("900099")
    );
}

#[rstest]
#[tokio::test]
async fn test_http_request_event_instruments_fetches_all_series() {
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let base_url = format!("http://{addr}");

    let client = OKXHttpClient::new(
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let (instruments, inst_id_codes) = client
        .request_instruments(OKXInstrumentType::Events, None)
        .await
        .unwrap();

    let event_queries: Vec<_> = state
        .instrument_queries
        .lock()
        .await
        .iter()
        .filter(|params| params.get("instType").map(String::as_str) == Some("EVENTS"))
        .cloned()
        .collect();

    assert_eq!(instruments.len(), 2);
    assert!(matches!(instruments[0], InstrumentAny::BinaryOption(_)));
    assert!(matches!(instruments[1], InstrumentAny::BinaryOption(_)));
    assert_eq!(
        inst_id_codes,
        vec![
            (
                Ustr::from("BTC-ABOVE-DAILY-260224-1600-65000"),
                1_000_000_001
            ),
            (
                Ustr::from("ETH-ABOVE-DAILY-260224-1600-3500"),
                1_000_000_002
            ),
        ]
    );
    assert_eq!(state.event_series_queries.lock().await.len(), 1);
    assert_eq!(event_queries.len(), 2);
    assert_eq!(
        event_queries
            .iter()
            .map(|params| params.get("seriesId").map(String::as_str))
            .collect::<Vec<_>>(),
        vec![Some("BTC-ABOVE-DAILY"), Some("ETH-ABOVE-DAILY")]
    );
    assert!(
        event_queries
            .iter()
            .all(|params| !params.contains_key("instFamily"))
    );
}

#[rstest]
#[tokio::test]
async fn test_http_request_option_instruments_requires_family() {
    let client = OKXHttpClient::new(
        Some("http://127.0.0.1:1".to_string()),
        60,
        0,
        1,
        1,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let error = client
        .request_instruments(OKXInstrumentType::Option, None)
        .await
        .unwrap_err();
    let message = error.to_string();

    assert!(message.contains("instrument_family"), "was {message}");
    assert!(message.contains("BTC-USD"), "was {message}");
    assert!(
        !message.contains("error sending request"),
        "must not reach HTTP, was {message}"
    );
}

#[rstest]
#[case::match_in_later_series(true)]
#[case::no_match(false)]
#[tokio::test]
async fn test_http_request_event_instrument_scans_series_until_match(#[case] matching: bool) {
    let state = Arc::new(TestServerState {
        ignore_instrument_id_filters: true,
        ..Default::default()
    });

    let addr = start_test_server(state.clone()).await;
    let base_url = format!("http://{addr}");

    let client = OKXHttpClient::new(
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let requested = if matching {
        "ETH-ABOVE-DAILY-260224-1600-3500.OKX"
    } else {
        "ETH-ABOVE-DAILY-260224-1600-99999.OKX"
    };

    let instrument_id = InstrumentId::from(requested);
    let unrelated = Ustr::from("BTC-ABOVE-DAILY-260224-1600-65000");

    let result = client.request_instrument(instrument_id).await;

    let event_queries: Vec<_> = state
        .instrument_queries
        .lock()
        .await
        .iter()
        .filter(|params| params.get("instType").map(String::as_str) == Some("EVENTS"))
        .cloned()
        .collect();

    if matching {
        let InstrumentAny::BinaryOption(binary) = result.unwrap() else {
            panic!("expected binary option");
        };

        assert_eq!(binary.id, instrument_id);
    } else {
        let error = result.unwrap_err();
        assert!(error.downcast_ref::<InstrumentLookupError>().is_none());
        assert!(
            error.to_string().contains(&format!(
                "expected instrument {requested}, received {unrelated}.OKX"
            )),
            "{error}"
        );
        assert!(
            client
                .get_instrument(&Ustr::from("ETH-ABOVE-DAILY-260224-1600-3500"))
                .is_none()
        );
    }

    assert!(client.get_instrument(&unrelated).is_none());
    assert_eq!(state.event_series_queries.lock().await.len(), 1);
    assert_eq!(event_queries.len(), 2);
    assert_eq!(
        event_queries
            .iter()
            .map(|params| {
                (
                    params.get("seriesId").map(String::as_str),
                    params.get("instId").map(String::as_str),
                )
            })
            .collect::<Vec<_>>(),
        vec![
            (Some("BTC-ABOVE-DAILY"), Some(instrument_id.symbol.as_str())),
            (Some("ETH-ABOVE-DAILY"), Some(instrument_id.symbol.as_str())),
        ]
    );
}

#[rstest]
#[tokio::test]
async fn test_http_request_event_contract_series_preserves_settlement_methods() {
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let base_url = format!("http://{addr}");

    let client = OKXHttpClient::new(
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let mut hit_params = GetEventContractSeriesParamsBuilder::default();
    hit_params.series_id("BTC-HIT-MONTHLY");
    let hit_series = client
        .request_event_contract_series(hit_params.build().unwrap())
        .await
        .unwrap();

    let mut between_params = GetEventContractSeriesParamsBuilder::default();
    between_params.series_id("BTC-BETWEEN-DAILY");
    let between_series = client
        .request_event_contract_series(between_params.build().unwrap())
        .await
        .unwrap();

    assert_eq!(hit_series.len(), 1);
    assert_eq!(hit_series[0].series_id, "BTC-HIT-MONTHLY");
    assert_eq!(hit_series[0].freq, "monthly");
    assert_eq!(hit_series[0].settlement.method, "hit");
    assert_eq!(between_series.len(), 1);
    assert_eq!(between_series[0].series_id, "BTC-BETWEEN-DAILY");
    assert_eq!(between_series[0].freq, "daily");
    assert_eq!(between_series[0].settlement.method, "between");
    assert_eq!(state.event_series_queries.lock().await.len(), 2);
}

#[rstest]
#[tokio::test]
async fn test_http_request_event_contract_markets_preserves_settlement_boundaries() {
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let base_url = format!("http://{addr}");

    let client = OKXHttpClient::new(
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let mut hit_params = GetEventContractMarketsParamsBuilder::default();
    hit_params.series_id("BTC-HIT-MONTHLY");
    let hit_markets = client
        .request_event_contract_markets(hit_params.build().unwrap())
        .await
        .unwrap();

    let mut between_params = GetEventContractMarketsParamsBuilder::default();
    between_params.series_id("BTC-BETWEEN-DAILY");
    let between_markets = client
        .request_event_contract_markets(between_params.build().unwrap())
        .await
        .unwrap();

    assert_eq!(hit_markets.len(), 2);

    let up_market = hit_markets.iter().find(|m| m.hit_dir == "up").unwrap();
    assert_eq!(
        up_market.inst_id,
        Ustr::from("BTC-HIT-MONTHLY-260831-1600-85000")
    );
    assert_eq!(up_market.floor_strike, "85000");
    assert_eq!(up_market.cap_strike, "");

    let dn_market = hit_markets.iter().find(|m| m.hit_dir == "dn").unwrap();
    assert_eq!(
        dn_market.inst_id,
        Ustr::from("BTC-HIT-MONTHLY-260831-1600-37500")
    );
    assert_eq!(dn_market.floor_strike, "37500");
    assert_eq!(dn_market.cap_strike, "");

    assert_eq!(between_markets.len(), 1);
    assert_eq!(
        between_markets[0].inst_id,
        Ustr::from("BTC-BETWEEN-DAILY-260901-1600-84000-INF")
    );
    assert_eq!(between_markets[0].floor_strike, "84000");
    assert_eq!(between_markets[0].cap_strike, "INF");
    assert_eq!(between_markets[0].hit_dir, "");
    assert_eq!(state.event_market_queries.lock().await.len(), 2);
}

async fn account_configuration_client(
    state: Arc<TestServerState>,
    environment: OKXEnvironment,
) -> OKXRawHttpClient {
    let addr = start_test_server(state).await;
    OKXRawHttpClient::with_credentials(
        "test_key".to_string(),
        "test_secret".to_string(),
        "passphrase".to_string(),
        format!("http://{addr}"),
        5,
        0,
        1,
        1,
        environment,
        None,
    )
    .unwrap()
}

#[rstest]
#[case(OKXEnvironment::Live)]
#[case(OKXEnvironment::Demo)]
#[tokio::test]
async fn test_http_account_configuration_authenticated_request(
    #[case] environment: OKXEnvironment,
) {
    let state = Arc::new(TestServerState::default());
    let client = account_configuration_client(state.clone(), environment).await;

    let accounts = client.get_account_configuration().await.unwrap();

    assert_eq!(accounts.len(), 1);
    let account = &accounts[0];
    assert_eq!(account.account_level, OKXAccountLevel::Futures);
    assert_eq!(account.position_mode, OKXPositionMode::LongShortMode);
    assert!(!account.auto_loan);
    assert_eq!(account.fee_type, OKXFeeType::ReceivedCurrency);
    assert_eq!(
        account.permissions,
        vec![
            OKXApiKeyPermission::ReadOnly,
            OKXApiKeyPermission::Withdraw,
            OKXApiKeyPermission::Trade
        ]
    );

    let (headers, uri, body) = state
        .account_configuration_request
        .lock()
        .await
        .clone()
        .unwrap();
    assert_eq!(uri.path(), "/api/v5/account/config");
    assert_eq!(uri.query(), None);
    assert!(body.is_empty());
    assert!(has_auth_headers(&headers));
    assert_eq!(headers["ok-access-key"], "test_key");
    assert_eq!(headers["ok-access-passphrase"], "passphrase");
    assert_eq!(
        headers
            .get("x-simulated-trading")
            .map(|value| value.to_str().unwrap()),
        (environment == OKXEnvironment::Demo).then_some("1")
    );
    let timestamp = headers["ok-access-timestamp"].to_str().unwrap();
    assert_eq!(
        timestamp,
        format!("{:.3}", timestamp.parse::<Timestamp>().unwrap())
    );

    let credential = Credential::new(
        "test_key".to_string(),
        "test_secret".to_string(),
        "passphrase".to_string(),
    );

    assert_eq!(
        headers["ok-access-sign"],
        credential.sign_bytes(timestamp, "GET", "/api/v5/account/config", None)
    );
}

#[rstest]
#[tokio::test]
async fn test_http_account_configuration_requires_credentials() {
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let client = OKXRawHttpClient::new(
        Some(format!("http://{addr}")),
        5,
        0,
        1,
        1,
        OKXEnvironment::Demo,
        None,
    )
    .unwrap();

    assert!(matches!(
        client.get_account_configuration().await,
        Err(OKXHttpError::MissingCredentials)
    ));
    assert!(state.account_configuration_request.lock().await.is_none());
}

#[rstest]
#[case("1", OKXAccountLevel::Spot)]
#[case("2", OKXAccountLevel::Futures)]
#[case("3", OKXAccountLevel::MultiCurrencyMargin)]
#[case("4", OKXAccountLevel::PortfolioMargin)]
#[tokio::test]
async fn test_http_account_configuration_documented_values(
    #[case] account_level: &str,
    #[case] expected_level: OKXAccountLevel,
    #[values(("net_mode", OKXPositionMode::NetMode), ("long_short_mode", OKXPositionMode::LongShortMode))]
    position: (&str, OKXPositionMode),
    #[values(("0", OKXFeeType::ReceivedCurrency), ("1", OKXFeeType::QuoteCurrency))] fee: (
        &str,
        OKXFeeType,
    ),
    #[values(false, true)] auto_loan: bool,
) {
    let state = Arc::new(TestServerState::default());
    let mut response = load_test_data("http_get_account_configuration.json");
    let account = &mut response["data"][0];
    account["acctLv"] = json!(account_level);
    account["posMode"] = json!(position.0);
    account["feeType"] = json!(fee.0);
    account["autoLoan"] = json!(auto_loan);
    *state.account_configuration_response.lock().await =
        Some((StatusCode::OK, response.to_string()));
    let client = account_configuration_client(state, OKXEnvironment::Demo).await;

    let accounts = client.get_account_configuration().await.unwrap();

    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].account_level, expected_level);
    assert_eq!(accounts[0].position_mode, position.1);
    assert_eq!(accounts[0].auto_loan, auto_loan);
    assert_eq!(accounts[0].fee_type, fee.1);
    let serialized = serde_json::to_value(&accounts[0]).unwrap();

    for field in ["acctLv", "posMode", "autoLoan", "feeType", "perm"] {
        assert_eq!(serialized[field], response["data"][0][field]);
    }
}

#[rstest]
#[case("read_only", vec![OKXApiKeyPermission::ReadOnly])]
#[case("trade", vec![OKXApiKeyPermission::Trade])]
#[case("withdraw", vec![OKXApiKeyPermission::Withdraw])]
#[case("read_only,trade", vec![OKXApiKeyPermission::ReadOnly, OKXApiKeyPermission::Trade])]
#[case("read_only,withdraw", vec![OKXApiKeyPermission::ReadOnly, OKXApiKeyPermission::Withdraw])]
#[case("trade,withdraw", vec![OKXApiKeyPermission::Trade, OKXApiKeyPermission::Withdraw])]
#[case("read_only,withdraw,trade", vec![OKXApiKeyPermission::ReadOnly, OKXApiKeyPermission::Withdraw, OKXApiKeyPermission::Trade])]
#[case("trade,read_only", vec![OKXApiKeyPermission::Trade, OKXApiKeyPermission::ReadOnly])]
#[case("read_only,read_only", vec![OKXApiKeyPermission::ReadOnly, OKXApiKeyPermission::ReadOnly])]
#[tokio::test]
async fn test_http_account_configuration_permissions(
    #[case] permissions: &str,
    #[case] expected: Vec<OKXApiKeyPermission>,
) {
    let state = Arc::new(TestServerState::default());
    let mut response = load_test_data("http_get_account_configuration.json");
    response["data"][0]["perm"] = json!(permissions);
    *state.account_configuration_response.lock().await =
        Some((StatusCode::OK, response.to_string()));
    let client = account_configuration_client(state, OKXEnvironment::Demo).await;

    let accounts = client.get_account_configuration().await.unwrap();

    assert_eq!(accounts[0].permissions, expected);
    assert_eq!(
        serde_json::to_value(&accounts[0]).unwrap()["perm"],
        permissions
    );
}

#[rstest]
#[tokio::test]
async fn test_http_account_configuration_missing_fields(
    #[values("acctLv", "posMode", "autoLoan", "feeType", "perm")] field: &str,
) {
    let state = Arc::new(TestServerState::default());
    let mut response = load_test_data("http_get_account_configuration.json");
    response["data"][0].as_object_mut().unwrap().remove(field);
    *state.account_configuration_response.lock().await =
        Some((StatusCode::OK, response.to_string()));
    let client = account_configuration_client(state, OKXEnvironment::Demo).await;

    assert!(matches!(
        client.get_account_configuration().await,
        Err(OKXHttpError::ResponseDecoding(_))
    ));
}

#[rstest]
#[case("acctLv", json!("5"))]
#[case("acctLv", json!(1))]
#[case("acctLv", json!({"1": null}))]
#[case("posMode", json!("hedge_mode"))]
#[case("posMode", json!({"net_mode": null}))]
#[case("feeType", json!("2"))]
#[case("feeType", json!(0))]
#[case("feeType", json!({"0": null}))]
#[case("autoLoan", json!("true"))]
#[case("autoLoan", json!("false"))]
#[case("autoLoan", json!(1))]
#[case("perm", json!("read_only,admin"))]
#[case("perm", json!("read_only,,trade"))]
#[case("perm", json!("read_only,"))]
#[case("perm", json!(",trade"))]
#[case("perm", json!("read_only, trade"))]
#[case("perm", json!("READ_ONLY"))]
#[case("perm", json!(["read_only", "trade"]))]
#[tokio::test]
async fn test_http_account_configuration_invalid_values(#[case] field: &str, #[case] value: Value) {
    let state = Arc::new(TestServerState::default());
    let mut response = load_test_data("http_get_account_configuration.json");
    response["data"][0][field] = value;
    *state.account_configuration_response.lock().await =
        Some((StatusCode::OK, response.to_string()));
    let client = account_configuration_client(state, OKXEnvironment::Demo).await;

    assert!(matches!(
        client.get_account_configuration().await,
        Err(OKXHttpError::ResponseDecoding(_))
    ));
}

#[rstest]
#[tokio::test]
async fn test_http_account_configuration_empty_or_wrong_types(
    #[values("acctLv", "posMode", "autoLoan", "feeType", "perm")] field: &str,
    #[values(json!(null), json!(""), json!([]), json!({}))] value: Value,
) {
    let state = Arc::new(TestServerState::default());
    let mut response = load_test_data("http_get_account_configuration.json");
    response["data"][0][field] = value;
    *state.account_configuration_response.lock().await =
        Some((StatusCode::OK, response.to_string()));
    let client = account_configuration_client(state, OKXEnvironment::Demo).await;

    assert!(matches!(
        client.get_account_configuration().await,
        Err(OKXHttpError::ResponseDecoding(_))
    ));
}

#[rstest]
#[tokio::test]
async fn test_http_account_configuration_malformed_response(
    #[values("not JSON", "{", r#"{"code":"0","msg":"","data":["#)] body: &str,
) {
    let state = Arc::new(TestServerState::default());
    *state.account_configuration_response.lock().await = Some((StatusCode::OK, body.to_string()));
    let client = account_configuration_client(state, OKXEnvironment::Demo).await;

    assert!(matches!(
        client.get_account_configuration().await,
        Err(OKXHttpError::MalformedResponse(_))
    ));
}

#[rstest]
#[tokio::test]
async fn test_http_account_configuration_invalid_envelope(
    #[values(json!({}), json!({"code":"0","msg":""}), json!({"code":"0","msg":"","data":null}), json!({"code":"0","msg":"","data":[{}]}))]
    response: Value,
) {
    let state = Arc::new(TestServerState::default());
    *state.account_configuration_response.lock().await =
        Some((StatusCode::OK, response.to_string()));
    let client = account_configuration_client(state, OKXEnvironment::Demo).await;

    assert!(matches!(
        client.get_account_configuration().await,
        Err(OKXHttpError::ResponseDecoding(_))
    ));
}

#[rstest]
#[tokio::test]
async fn test_http_account_configuration_empty_response() {
    let state = Arc::new(TestServerState::default());
    *state.account_configuration_response.lock().await =
        Some((StatusCode::OK, okx_response(&[]).to_string()));
    let client = account_configuration_client(state.clone(), OKXEnvironment::Demo).await;

    assert!(client.get_account_configuration().await.unwrap().is_empty());

    *state.account_configuration_response.lock().await = Some((StatusCode::OK, String::new()));

    assert!(matches!(
        client.get_account_configuration().await,
        Err(OKXHttpError::EmptyResponse)
    ));
}

#[rstest]
#[tokio::test]
async fn test_http_account_configuration_structured_error(
    #[values(StatusCode::OK, StatusCode::UNAUTHORIZED)] status: StatusCode,
) {
    let state = Arc::new(TestServerState::default());
    let response = json!({"code":"50113", "msg":"Invalid signature", "data":[]});
    *state.account_configuration_response.lock().await = Some((status, response.to_string()));
    let client = account_configuration_client(state, OKXEnvironment::Demo).await;
    match client.get_account_configuration().await {
        Err(OKXHttpError::OkxError {
            error_code,
            message,
        }) => {
            assert_eq!(error_code, "50113");
            assert_eq!(message, "Invalid signature");
        }
        other => panic!("expected OkxError: {other:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_http_get_balance_requires_credentials() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");

    let client = OKXRawHttpClient::new(
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let result = client.get_balance().await;
    match result {
        Err(OKXHttpError::MissingCredentials) => {}
        other => panic!("expected MissingCredentials error: {other:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_http_get_balance_with_credentials_succeeds() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");

    let client = OKXRawHttpClient::with_credentials(
        "test_key".to_string(),
        "test_secret".to_string(),
        "passphrase".to_string(),
        base_url.clone(),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let accounts = client.get_balance().await.unwrap();

    assert!(!accounts.is_empty());
}

#[rstest]
#[tokio::test]
async fn test_http_get_instruments_handles_rate_limit_error() {
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let base_url = format!("http://{addr}");

    let params = GetInstrumentsParamsBuilder::default()
        .inst_type(OKXInstrumentType::Spot)
        .build()
        .unwrap();
    let client = OKXRawHttpClient::new(
        Some(base_url.clone()),
        60,
        0,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let mut last_error = None;

    for _ in 0..5 {
        match client.get_instruments(params.clone()).await {
            Ok(_) => {}
            Err(e) => {
                last_error = Some(e);
                break;
            }
        }
    }

    match last_error.unwrap() {
        OKXHttpError::RetryableOkxError { error_code, .. } => {
            assert_eq!(error_code, "50011");
        }
        other => panic!("expected RetryableOkxError: {other:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_http_get_pending_orders_requires_credentials() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");

    let client = OKXRawHttpClient::new(
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let params = GetOrderListParams {
        inst_type: Some(OKXInstrumentType::Swap),
        inst_id: Some("BTC-USDT-SWAP".to_string()),
        inst_family: None,
        state: None,
        after: None,
        before: None,
        limit: None,
    };

    match client.get_orders_pending(params).await {
        Err(OKXHttpError::MissingCredentials) => {}
        other => panic!("expected MissingCredentials error: {other:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_http_get_pending_orders_returns_live_orders() {
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let base_url = format!("http://{addr}");

    let client = OKXRawHttpClient::with_credentials(
        "key".to_string(),
        "secret".to_string(),
        "pass".to_string(),
        base_url.clone(),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let params = GetOrderListParams {
        inst_type: Some(OKXInstrumentType::Swap),
        inst_id: Some("BTC-USDT-SWAP".to_string()),
        inst_family: None,
        state: None,
        after: None,
        before: None,
        limit: None,
    };

    let orders = client.get_orders_pending(params).await.unwrap();

    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].state, OKXOrderStatus::Live);
    assert_eq!(orders[0].inst_id, "BTC-USDT-SWAP");

    let query = state
        .last_pending_orders_query
        .lock()
        .await
        .clone()
        .unwrap();
    assert_eq!(query.get("instType"), Some(&"SWAP".to_string()));
    assert_eq!(query.get("instId"), Some(&"BTC-USDT-SWAP".to_string()));
}

#[rstest]
#[tokio::test]
async fn test_http_get_order_history_applies_filters() {
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let base_url = format!("http://{addr}");

    let client = OKXRawHttpClient::with_credentials(
        "key".to_string(),
        "secret".to_string(),
        "pass".to_string(),
        base_url.clone(),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let params = GetOrderHistoryParams {
        inst_type: OKXInstrumentType::Swap,
        uly: None,
        inst_family: None,
        inst_id: Some("BTC-USDT-SWAP".to_string()),
        ord_type: None,
        state: Some("filled".to_string()),
        after: None,
        before: None,
        limit: Some(50),
    };

    let orders = client.get_orders_history(params).await.unwrap();
    assert!(!orders.is_empty());

    let query = state.last_order_history_query.lock().await.clone().unwrap();
    assert_eq!(query.get("instType"), Some(&"SWAP".to_string()));
    assert_eq!(query.get("instId"), Some(&"BTC-USDT-SWAP".to_string()));
    assert_eq!(query.get("state"), Some(&"filled".to_string()));
    assert_eq!(query.get("limit"), Some(&"50".to_string()));
}

#[rstest]
#[tokio::test]
async fn test_http_get_order_by_client_and_exchange_ids() {
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let base_url = format!("http://{addr}");

    let client = OKXRawHttpClient::with_credentials(
        "key".to_string(),
        "secret".to_string(),
        "pass".to_string(),
        base_url.clone(),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let params = GetOrderParamsBuilder::default()
        .inst_type(OKXInstrumentType::Swap)
        .inst_id("BTC-USDT-SWAP")
        .ord_id("1234567890123456789")
        .cl_ord_id("client-order-1")
        .pos_side(OKXPositionSide::Net)
        .build()
        .unwrap();

    let orders = client.get_order(params).await.unwrap();
    assert_eq!(orders.len(), 1);

    let query = state.last_order_detail_query.lock().await.clone().unwrap();
    assert_eq!(query.len(), 3);
    assert_eq!(query.get("instId"), Some(&"BTC-USDT-SWAP".to_string()));
    assert_eq!(query.get("ordId"), Some(&"1234567890123456789".to_string()));
    assert_eq!(query.get("clOrdId"), Some(&"client-order-1".to_string()));
}

#[rstest]
#[tokio::test]
async fn test_http_request_order_status_report_uses_client_order_id_and_handles_missing_order() {
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let base_url = format!("http://{addr}");
    let client = OKXHttpClient::with_credentials(
        Some("key".to_string()),
        Some("secret".to_string()),
        Some("pass".to_string()),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    for instrument in load_swap_instruments_any() {
        client.cache_instrument(instrument);
    }

    let report = client
        .request_order_status_report(
            AccountId::new("OKX-001"),
            InstrumentId::from("BTC-USDT-SWAP.OKX"),
            ClientOrderId::from("O-recover"),
        )
        .await
        .unwrap()
        .expect("expected regular order report");

    assert_eq!(report.venue_order_id.as_str(), "2497956918703120384");
    let query = state.last_order_detail_query.lock().await.clone().unwrap();
    assert_eq!(
        query.get("instId").map(String::as_str),
        Some("BTC-USDT-SWAP")
    );
    assert_eq!(query.get("clOrdId").map(String::as_str), Some("O-recover"));
    assert!(!query.contains_key("ordId"));

    let missing = client
        .request_order_status_report(
            AccountId::new("OKX-001"),
            InstrumentId::from("BTC-USDT-SWAP.OKX"),
            ClientOrderId::from("O-missing-regular"),
        )
        .await
        .unwrap();
    assert!(missing.is_none());
}

#[tokio::test]
async fn test_request_trades_pagination_parameters() {
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let base_url = format!("http://{addr}");

    let client = OKXHttpClient::new(
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    for instrument in load_instruments_any() {
        client.cache_instrument(instrument);
    }

    let start = Timestamp::now() - SignedDuration::from_mins(5);
    let end = Timestamp::now();

    let trades = client
        .request_trades(
            InstrumentId::from("BTC-USD.OKX"),
            Some(start),
            Some(end),
            Some(150),
        )
        .await
        .unwrap();
    assert!(trades.is_empty());

    let query = state
        .last_history_trades_query
        .lock()
        .await
        .clone()
        .unwrap();

    assert_eq!(query.get("instId"), Some(&"BTC-USD".to_string()));
    assert!(
        !query.contains_key("before"),
        "First request should fetch latest trades (no before parameter)"
    );
    assert_eq!(query.get("limit"), Some(&"100".to_string()));
    assert_eq!(
        query.get("type"),
        Some(&"1".to_string()),
        "Should use trade ID pagination"
    );
}

#[tokio::test]
async fn test_request_trades_latest_mode() {
    let router = Router::new()
        .route(
            "/api/v5/public/instruments",
            get({
                move || async move {
                    Json(load_test_data("http_get_instruments_spot.json")).into_response()
                }
            }),
        )
        .route(
            "/api/v5/market/history-trades",
            get({
                move |Query(_params): Query<HashMap<String, String>>| async move {
                    let data = vec![
                        json!({
                            "instId": "BTC-USD",
                            "side": "buy",
                            "sz": "0.01",
                            "px": "100000.0",
                            "tradeId": "999999",
                            "ts": "1747087163557",
                        }),
                        json!({
                            "instId": "BTC-USD",
                            "side": "sell",
                            "sz": "0.01",
                            "px": "100000.0",
                            "tradeId": "999998",
                            "ts": "1747087163556",
                        }),
                    ];

                    Json(json!({
                        "code": "0",
                        "msg": "",
                        "data": data,
                    }))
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

    wait_for_server(addr, "/api/v5/public/instruments").await;

    let base_url = format!("http://{addr}");
    let client = OKXHttpClient::new(
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    for instrument in load_instruments_any() {
        client.cache_instrument(instrument);
    }

    let trades = client
        .request_trades(InstrumentId::from("BTC-USD.OKX"), None, None, None)
        .await
        .unwrap();

    assert!(!trades.is_empty(), "Should retrieve latest trades");
    assert_eq!(trades.len(), 2, "Should return all trades from API");

    for i in 1..trades.len() {
        assert!(
            trades[i].ts_event >= trades[i - 1].ts_event,
            "Trades should be in chronological order"
        );
    }
}

#[tokio::test]
async fn test_request_trades_chronological_order() {
    let router = Router::new()
        .route(
            "/api/v5/public/instruments",
            get({
                move || async move {
                    Json(load_test_data("http_get_instruments_spot.json")).into_response()
                }
            }),
        )
        .route(
            "/api/v5/market/history-trades",
            get({
                move |Query(_params): Query<HashMap<String, String>>| async move {
                    let data = vec![
                        json!({
                            "instId": "BTC-USD",
                            "side": "buy",
                            "sz": "0.01",
                            "px": "100000.0",
                            "tradeId": "1005",
                            "ts": "1747087165000",
                        }),
                        json!({
                            "instId": "BTC-USD",
                            "side": "sell",
                            "sz": "0.01",
                            "px": "100000.0",
                            "tradeId": "1004",
                            "ts": "1747087164000",
                        }),
                        json!({
                            "instId": "BTC-USD",
                            "side": "buy",
                            "sz": "0.01",
                            "px": "100000.0",
                            "tradeId": "1003",
                            "ts": "1747087163000",
                        }),
                        json!({
                            "instId": "BTC-USD",
                            "side": "sell",
                            "sz": "0.01",
                            "px": "100000.0",
                            "tradeId": "1002",
                            "ts": "1747087162000",
                        }),
                        json!({
                            "instId": "BTC-USD",
                            "side": "buy",
                            "sz": "0.01",
                            "px": "100000.0",
                            "tradeId": "1001",
                            "ts": "1747087161000",
                        }),
                    ];

                    Json(json!({
                        "code": "0",
                        "msg": "",
                        "data": data,
                    }))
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

    wait_for_server(addr, "/api/v5/public/instruments").await;

    let base_url = format!("http://{addr}");
    let client = OKXHttpClient::new(
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    for instrument in load_instruments_any() {
        client.cache_instrument(instrument);
    }

    let trades = client
        .request_trades(InstrumentId::from("BTC-USD.OKX"), None, None, None)
        .await
        .unwrap();

    assert_eq!(trades.len(), 5, "Should return all 5 trades");

    // Verify trades are in ASCENDING chronological order (oldest first)
    assert!(
        trades[0].ts_event < trades[1].ts_event,
        "First trade should be older than second. Got: {} < {}",
        trades[0].ts_event,
        trades[1].ts_event
    );
    assert!(
        trades[1].ts_event < trades[2].ts_event,
        "Second trade should be older than third"
    );
    assert!(
        trades[2].ts_event < trades[3].ts_event,
        "Third trade should be older than fourth"
    );
    assert!(
        trades[3].ts_event < trades[4].ts_event,
        "Fourth trade should be older than fifth"
    );

    let oldest_ts = trades.iter().map(|t| t.ts_event).min().unwrap();
    assert_eq!(
        trades[0].ts_event, oldest_ts,
        "First trade should be the oldest"
    );

    let newest_ts = trades.iter().map(|t| t.ts_event).max().unwrap();
    assert_eq!(
        trades[4].ts_event, newest_ts,
        "Last trade should be the newest"
    );
}

#[tokio::test]
async fn test_request_trades_range_mode_pagination() {
    let router = Router::new()
        .route(
            "/api/v5/public/instruments",
            get({
                move || async move {
                    Json(load_test_data("http_get_instruments_spot.json")).into_response()
                }
            }),
        )
        .route(
            "/api/v5/market/history-trades",
            get({
                move |Query(params): Query<HashMap<String, String>>| async move {
                    let now_ms = Timestamp::now().as_millisecond();
                    // OKX backwards semantics: 'after' is used for backward pagination (get older trades)
                    let after_trade_id = params.get("after").and_then(|s| s.parse::<i64>().ok());
                    let data = if let Some(after_id) = after_trade_id {
                        let mut trades = Vec::new();

                        for i in 0..100 {
                            let trade_id = after_id - i - 1;
                            if trade_id <= 0 {
                                break;
                            }

                            // Calculate timestamp: trade IDs > 999900 are recent (< 1 hour ago)
                            // trade IDs <= 999900 are historical (90+ minutes ago, within 1-2 hour range)
                            let ts_ms = if trade_id > 999_900 {
                                // Recent: 1-10 seconds ago (will be filtered out)
                                now_ms - ((999_999 - trade_id) * 100)
                            } else {
                                // Historical: 90-92 minutes ago (within 1-2 hour range)
                                let offset_from_boundary = 999_900 - trade_id;
                                now_ms - (90 * 60 * 1000) - (offset_from_boundary * 1000)
                            };

                            trades.push(json!({
                                "instId": "BTC-USD",
                                "side": if i % 2 == 0 { "buy" } else { "sell" },
                                "sz": "0.01",
                                "px": "100000.0",
                                "tradeId": trade_id.to_string(),
                                "ts": ts_ms.to_string(),
                            }));
                        }

                        trades
                    } else {
                        // First request with no 'after' - return latest trades
                        vec![
                            json!({
                                "instId": "BTC-USD",
                                "side": "buy",
                                "sz": "0.01",
                                "px": "100000.0",
                                "tradeId": "999999",
                                "ts": (now_ms - 1000).to_string(),
                            }),
                            json!({
                                "instId": "BTC-USD",
                                "side": "sell",
                                "sz": "0.01",
                                "px": "100000.0",
                                "tradeId": "999998",
                                "ts": (now_ms - 2000).to_string(),
                            }),
                        ]
                    };

                    Json(json!({
                        "code": "0",
                        "msg": "",
                        "data": data,
                    }))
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

    wait_for_server(addr, "/api/v5/public/instruments").await;

    let base_url = format!("http://{addr}");
    let client = OKXHttpClient::new(
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    for instrument in load_instruments_any() {
        client.cache_instrument(instrument);
    }

    // Regression test for issue #2997 where Range mode pagination could get stuck
    // when all trades on a page are filtered out
    let start = Timestamp::now() - SignedDuration::from_hours(2);
    let end = Timestamp::now() - SignedDuration::from_hours(1);

    let trades = client
        .request_trades(
            InstrumentId::from("BTC-USD.OKX"),
            Some(start),
            Some(end),
            Some(100),
        )
        .await
        .unwrap();

    assert!(!trades.is_empty(), "Should retrieve trades in Range mode");

    for trade in &trades {
        let trade_ts = trade.ts_event.as_i64();
        let start_ns = i64::try_from(start.as_nanosecond()).unwrap();
        let end_ns = i64::try_from(end.as_nanosecond()).unwrap();
        assert!(
            trade_ts >= start_ns && trade_ts <= end_ns,
            "Trade timestamp should be within requested range"
        );
    }

    for i in 1..trades.len() {
        assert!(
            trades[i].ts_event >= trades[i - 1].ts_event,
            "Trades should be in chronological order"
        );
    }
}

const CANDLES: &str = "/api/v5/market/candles";
const HISTORY_CANDLES: &str = "/api/v5/market/history-candles";

#[tokio::test]
async fn test_request_bars_latest_mode_pagination() {
    let first: Timestamp = "2024-02-01T00:00:00Z".parse().unwrap();
    let mut candles = minute_candles(first, 301);
    candles.reverse();
    let history = candles.split_off(300);

    let (bars, requests) = request_latest_bars(301, vec![candles, history]).await;

    let cursor = first.as_millisecond() + 60_000;
    assert_eq!(
        requests,
        [
            (CANDLES.to_string(), None, 300),
            (HISTORY_CANDLES.to_string(), Some(cursor), 1)
        ]
    );
    assert_minute_bars(&bars, first, 301);
}

#[rstest]
#[case::history(false)]
#[case::regular_retry(true)]
#[tokio::test]
async fn test_request_bars_latest_retries_empty_page_with_same_cursor(#[case] empty_history: bool) {
    let first = Timestamp::now() - SignedDuration::from_mins(5);
    let second = first + SignedDuration::from_mins(1);
    let third = first + SignedDuration::from_mins(2);
    let cursor = Some(third.as_millisecond());
    let mut pages = vec![minute_candles(third, 1), Vec::new()];
    let mut expected = vec![
        (CANDLES.to_string(), None, 3),
        (CANDLES.to_string(), cursor, 2),
        (HISTORY_CANDLES.to_string(), cursor, 2),
    ];

    if empty_history {
        pages.push(Vec::new());
        expected.push((CANDLES.to_string(), cursor, 2));
    }

    pages.extend([minute_candles(second, 1), minute_candles(first, 1)]);
    expected.push((CANDLES.to_string(), Some(second.as_millisecond()), 1));

    let (bars, requests) = request_latest_bars(3, pages).await;

    assert_eq!(requests, expected);
    assert_minute_bars(&bars, first, 3);
}

#[tokio::test]
async fn test_request_bars_latest_empty_first_page_uses_history() {
    let first = Timestamp::now() - SignedDuration::from_hours(3);
    let mut history = minute_candles(first, 101);
    history.reverse();
    let oldest = history.split_off(100);

    let (bars, requests) = request_latest_bars(101, vec![Vec::new(), history, oldest]).await;

    let cursor = first.as_millisecond() + 60_000;
    assert_eq!(
        requests,
        [
            (CANDLES.to_string(), None, 101),
            (HISTORY_CANDLES.to_string(), None, 100),
            (HISTORY_CANDLES.to_string(), Some(cursor), 1),
        ]
    );
    assert_minute_bars(&bars, first, 101);
}

#[tokio::test]
async fn test_request_bars_latest_stops_after_empty_first_page_and_history() {
    let (bars, requests) = request_latest_bars(7, vec![Vec::new(), Vec::new()]).await;

    assert_eq!(
        requests,
        [
            (CANDLES.to_string(), None, 7),
            (HISTORY_CANDLES.to_string(), None, 7),
        ]
    );
    assert!(bars.is_empty());
}

#[rstest]
#[case::empty(true)]
#[case::repeated(false)]
#[tokio::test]
async fn test_request_bars_latest_stops_without_progress(#[case] empty: bool) {
    let open = Timestamp::now() - SignedDuration::from_mins(5);
    let candle = minute_candles(open, 1);

    let pages = if empty { vec![candle] } else { vec![candle; 4] };

    let (bars, requests) = request_latest_bars(3, pages).await;

    let mut expected = vec![(CANDLES.to_string(), None, 3)];

    let cursor = Some(open.as_millisecond());
    for _ in 0..3 {
        expected.push((CANDLES.to_string(), cursor, 2));
        if empty {
            expected.push((HISTORY_CANDLES.to_string(), cursor, 2));
        }
    }

    assert_eq!(requests, expected);
    assert_eq!(bars.len(), 1);
    assert_eq!(bars[0].ts_event.as_i64() / 1_000_000, open.as_millisecond());
}

async fn request_bar_pages(
    bar_type: BarType,
    start: Option<Timestamp>,
    end: Option<Timestamp>,
    limit: Option<u32>,
    pages: Vec<Vec<Value>>,
) -> (
    Vec<Bar>,
    OKXHistoryCoverage,
    Vec<(String, HashMap<String, String>)>,
) {
    let requests = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let captured = requests.clone();
    let pages = Arc::new(pages);

    let route = get(
        move |uri: Uri, Query(params): Query<HashMap<String, String>>| {
            let requests = captured.clone();
            let pages = pages.clone();

            async move {
                let mut requests = requests.lock().await;
                let page = pages.get(requests.len()).cloned().unwrap_or_default();
                let path = uri.path().to_string();
                requests.push((path, params));
                Json(okx_response(&page))
            }
        },
    );

    let router = Router::new()
        .route(CANDLES, route.clone())
        .route(HISTORY_CANDLES, route);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let client = OKXHttpClient::new(
        Some(format!("http://{addr}")),
        2,
        0,
        1,
        1,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();
    client.cache_instruments(&load_instruments_any());
    client.cache_instruments(&load_swap_instruments_any());
    client.cache_instruments(&load_instruments_from("http_get_instruments_futures.json"));
    client.cache_instruments(&load_instruments_from("http_get_instruments_option.json"));

    let request = client.request_bars_with_coverage(bar_type, start, end, limit);
    let (bars, coverage) = tokio::time::timeout(Duration::from_secs(5), request)
        .await
        .expect("bar pagination did not stop")
        .unwrap();
    server.abort();

    let requests = requests.lock().await.drain(..).collect();
    (bars, coverage, requests)
}

async fn request_latest_bars(
    limit: u32,
    pages: Vec<Vec<Value>>,
) -> (Vec<Bar>, Vec<(String, Option<i64>, u32)>) {
    let bar_type = BarType::from("BTC-USD.OKX-1-MINUTE-LAST-EXTERNAL");
    let (bars, coverage, requests) =
        request_bar_pages(bar_type, None, None, Some(limit), pages).await;

    assert_eq!(coverage, OKXHistoryCoverage::Unverified);

    let requests = requests
        .into_iter()
        .map(|(path, params)| {
            assert_eq!(params["instId"], "BTC-USD");
            assert_eq!(params["bar"], "1m");
            assert!(!params.contains_key("before"));
            let after = params.get("after").map(|ts| ts.parse().unwrap());
            (path, after, params["limit"].parse().unwrap())
        })
        .collect();

    (bars, requests)
}

fn assert_minute_bars(bars: &[Bar], first: Timestamp, count: usize) {
    assert_eq!(bars.len(), count);

    for (index, bar) in bars.iter().enumerate() {
        let open_ms = first.as_millisecond() + index as i64 * 60_000;
        assert_eq!(bar.ts_event.as_i64(), open_ms * 1_000_000);
        assert_eq!(bar.ts_init.as_i64(), (open_ms + 60_000) * 1_000_000);
    }
}

#[tokio::test]
async fn test_request_bars_one_minute_recent_end_only() {
    let bar_type = BarType::from("BTC-USD.OKX-1-MINUTE-LAST-EXTERNAL");
    let end = Timestamp::now();

    let (bars, coverage, requests) =
        request_bar_pages(bar_type, None, Some(end), Some(1), Vec::new()).await;
    let after = requests[0].1["after"].parse::<i64>().unwrap();
    let request_ms = end.as_millisecond()..=Timestamp::now().as_millisecond();

    assert!(request_ms.contains(&(after + 60_000)));
    assert!(bars.is_empty());
    assert_eq!(coverage, OKXHistoryCoverage::Unverified);
}

#[rstest]
#[case::exact(0, 5)]
#[case::between(500_000_000, 1)]
#[case::before_next_close(999_999_999, 5)]
#[tokio::test]
async fn test_request_bars_one_second_recent_end_only(#[case] offset_ns: i64, #[case] limit: u32) {
    let bar_type = BarType::from("BTC-USD.OKX-1-SECOND-LAST-EXTERNAL");
    let close = Timestamp::from_second(Timestamp::now().as_second() - 15).unwrap();
    let end = close + SignedDuration::from_nanos(offset_ns);
    let first = close - SignedDuration::from_secs(i64::from(limit));
    let mut rows = candles(first, i64::from(limit), 1_000);
    rows.reverse();

    let (bars, coverage, requests) =
        request_bar_pages(bar_type, None, Some(end), Some(limit), vec![rows]).await;

    let after = Some(close.as_millisecond() - 1);
    assert_second_bar_requests(&requests, &[(CANDLES, after, None, limit)]);
    assert_eq!(coverage, OKXHistoryCoverage::Unverified);
    assert_second_bars(&bars, first, limit as usize);
}

#[rstest]
#[case::spot("BTC-USD.OKX-1-SECOND-LAST-EXTERNAL")]
#[case::option("BTC-USD-241217-92000-C.OKX-1-SECOND-LAST-EXTERNAL")]
#[tokio::test]
async fn test_request_bars_one_second_future_end_only(#[case] bar_type: &str) {
    let bar_type = BarType::from(bar_type);
    let now = Timestamp::now();
    let end = now + SignedDuration::from_hours(1);
    let open = Timestamp::from_second(now.as_second() - 1).unwrap();
    let pages = vec![candles(open, 1, 1_000)];

    let (bars, coverage, requests) =
        request_bar_pages(bar_type, None, Some(end), Some(1), pages).await;
    let close_ms = requests[0].1["after"].parse::<i64>().unwrap() + 1;
    let seconds = now.as_second()..=Timestamp::now().as_second();

    assert_eq!(close_ms % 1_000, 0);
    assert!(seconds.contains(&(close_ms / 1_000)));
    assert_eq!(coverage, OKXHistoryCoverage::Unverified);
    assert_second_bars(&bars, open, 1);
}

#[rstest]
#[case::end_recent(false, true, 5)]
#[case::end_crossing(false, true, 2)]
#[case::end_older(false, true, 0)]
#[case::start_recent(true, false, 5)]
#[case::start_crossing(true, false, 2)]
#[case::start_empty_recent(true, false, 0)]
#[case::range_recent(true, true, 5)]
#[case::range_crossing(true, true, 2)]
#[case::range_older(true, true, 0)]
#[tokio::test]
async fn test_request_bars_one_second_across_recent_depth(
    #[case] has_start: bool,
    #[case] has_end: bool,
    #[case] recent: usize,
) {
    let bar_type = BarType::from("BTC-USD.OKX-1-SECOND-LAST-EXTERNAL");
    let first =
        Timestamp::from_second(Timestamp::now().as_second() - 1_445 + recent as i64).unwrap();
    let start = has_start.then_some(first + SignedDuration::from_secs(1));
    let end = has_end.then_some(first + SignedDuration::from_secs(5));
    let limit = (!has_start).then_some(5);
    let mut rows = candles(first, 5, 1_000);
    rows.reverse();
    let history = rows.split_off(recent);
    let mut pages = vec![rows];

    let range = has_start && has_end;
    let before = range.then_some(first.as_millisecond() - 1);
    let mut after = end.map(|t| t.as_millisecond() - i64::from(!range));
    let mut expected = vec![(CANDLES, after, before, limit.unwrap_or(300))];

    if !history.is_empty() {
        let remaining = limit.map(|n| n - recent as u32);

        if recent > 0 {
            pages.push(Vec::new());
            after = Some(first.as_millisecond() + (5 - recent as i64) * 1_000 - i64::from(!range));
            expected.push((CANDLES, after, before, remaining.unwrap_or(300)));
        }

        pages.push(history);
        expected.push((HISTORY_CANDLES, after, before, remaining.unwrap_or(100)));
    }

    let (bars, coverage, requests) = request_bar_pages(bar_type, start, end, limit, pages).await;

    assert_second_bar_requests(&requests, &expected);

    let expected_coverage = if has_start {
        OKXHistoryCoverage::Complete
    } else {
        OKXHistoryCoverage::Unverified
    };

    assert_eq!(coverage, expected_coverage);
    assert_second_bars(&bars, first, 5);
}

fn assert_second_bars(bars: &[Bar], first: Timestamp, count: usize) {
    assert_eq!(bars.len(), count);

    for (index, bar) in bars.iter().enumerate() {
        let open = first + SignedDuration::from_secs(index as i64);
        assert_eq!(bar.ts_event, UnixNanos::from(open));
        assert_eq!(
            bar.ts_init,
            UnixNanos::from(open + SignedDuration::from_secs(1))
        );
    }
}

#[rstest]
#[case::one_second("BTC-USD.OKX-1-SECOND-LAST-EXTERNAL", &[CANDLES, HISTORY_CANDLES])]
#[case::swap("BTC-USDT-SWAP.OKX-1-SECOND-LAST-EXTERNAL", &[CANDLES, HISTORY_CANDLES])]
#[case::futures("BTC-USD-241220.OKX-1-SECOND-LAST-EXTERNAL", &[CANDLES, HISTORY_CANDLES])]
#[case::minute("BTC-USD.OKX-1-MINUTE-LAST-EXTERNAL", &[CANDLES])]
#[case::option("BTC-USD-241217-92000-C.OKX-1-SECOND-LAST-EXTERNAL", &[CANDLES])]
#[tokio::test]
async fn test_request_bars_end_only_empty_pages(#[case] bar_type: &str, #[case] expected: &[&str]) {
    let end = Timestamp::now() - SignedDuration::from_hours(1);
    let (bars, coverage, requests) = request_bar_pages(
        BarType::from(bar_type),
        None,
        Some(end),
        Some(3),
        Vec::new(),
    )
    .await;

    let paths: Vec<_> = requests.iter().map(|(path, _)| path.as_str()).collect();
    assert_eq!(paths, expected);
    assert!(bars.is_empty());
    assert_eq!(coverage, OKXHistoryCoverage::Unverified);
}

#[tokio::test]
async fn test_request_bars_one_second_continues_history_to_limit() {
    let first = Timestamp::from_second(Timestamp::now().as_second() - 3_600).unwrap();
    let end = first + SignedDuration::from_secs(101);
    let mut history = candles(first, 101, 1_000);
    history.reverse();
    let oldest = history.split_off(100);
    let bar_type = BarType::from("BTC-USD.OKX-1-SECOND-LAST-EXTERNAL");

    let (bars, coverage, requests) = request_bar_pages(
        bar_type,
        None,
        Some(end),
        Some(101),
        vec![Vec::new(), history, oldest],
    )
    .await;

    let after = Some(end.as_millisecond() - 1);
    assert_second_bar_requests(
        &requests,
        &[
            (CANDLES, after, None, 101),
            (HISTORY_CANDLES, after, None, 100),
            (HISTORY_CANDLES, Some(first.as_millisecond() + 999), None, 1),
        ],
    );
    assert_eq!(coverage, OKXHistoryCoverage::Unverified);
    assert_eq!(bars.len(), 101);
    assert_eq!(bars[0].ts_event, UnixNanos::from(first));
    assert_eq!(bars[100].ts_init, UnixNanos::from(end));
}

#[tokio::test]
async fn test_request_bars_one_second_latest_returns_to_recent_after_fallback() {
    let first = Timestamp::from_second(Timestamp::now().as_second() - 300).unwrap();
    let second = first + SignedDuration::from_secs(1);
    let third = first + SignedDuration::from_secs(2);
    let bar_type = BarType::from("BTC-USD.OKX-1-SECOND-LAST-EXTERNAL");
    let pages = vec![
        candles(third, 1, 1_000),
        Vec::new(),
        candles(second, 1, 1_000),
        candles(first, 1, 1_000),
    ];

    let (bars, coverage, requests) = request_bar_pages(bar_type, None, None, Some(3), pages).await;

    assert_second_bar_requests(
        &requests,
        &[
            (CANDLES, None, None, 3),
            (CANDLES, Some(third.as_millisecond()), None, 2),
            (HISTORY_CANDLES, Some(third.as_millisecond()), None, 2),
            (CANDLES, Some(second.as_millisecond()), None, 1),
        ],
    );
    assert_eq!(coverage, OKXHistoryCoverage::Unverified);
    assert_eq!(bars.len(), 3);
    assert_eq!(bars[0].ts_event, UnixNanos::from(first));
    assert_eq!(bars[2].ts_event, UnixNanos::from(third));
}

fn assert_second_bar_requests(
    requests: &[(String, HashMap<String, String>)],
    expected: &[(&str, Option<i64>, Option<i64>, u32)],
) {
    let actual: Vec<_> = requests
        .iter()
        .map(|(path, params)| {
            assert_eq!(params["instId"], "BTC-USD");
            assert_eq!(params["bar"], "1s");
            let after = params.get("after").map(|v| v.parse::<i64>().unwrap());
            let before = params.get("before").map(|v| v.parse::<i64>().unwrap());

            (
                path.as_str(),
                after,
                before,
                params["limit"].parse::<u32>().unwrap(),
            )
        })
        .collect();

    assert_eq!(actual, expected);
}

#[rstest]
#[case::unlimited(None, 1_440, 0, 86_400)]
#[case::zero_limit(Some(0), 1_440, 0, 86_400)]
#[case::limited(Some(150), 150, 0, 86_400)]
#[case::single(Some(1), 1, 0, 86_400)]
#[case::one_candle_closes_at_the_start(None, 1, 85_800, 85_830)]
#[case::unaligned_start_single_page(None, 10, 85_830, 86_400)]
#[case::unaligned_start_multiple_pages(None, 120, 30, 7_200)]
#[tokio::test]
async fn test_request_bars_range_mode_pagination(
    #[case] limit: Option<u32>,
    #[case] count: usize,
    #[case] start_seconds: i64,
    #[case] end_seconds: i64,
) {
    let start: Timestamp = "2026-09-01T00:00:00Z".parse().unwrap();
    let end = start + SignedDuration::from_secs(end_seconds);
    let bar_type = BarType::from("BTC-USD.OKX-1-MINUTE-LAST-EXTERNAL");
    let template = load_test_data("http_get_candlesticks.json")["data"][0].clone();
    let candles = (0..1_440)
        .map(|index| {
            let mut candle = template.clone();
            candle[0] = json!((start.as_millisecond() + index * 60_000).to_string());
            candle[3] = json!("33500.1");
            candle[8] = json!("1");
            candle
        })
        .collect();

    let addr = start_candlestick_server(candles).await;
    let client = OKXHttpClient::new(
        Some(format!("http://{addr}")),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();
    let instrument = load_instruments_any()
        .into_iter()
        .find(|instrument| instrument.id() == bar_type.instrument_id())
        .unwrap();
    let price_precision = instrument.price_precision();
    let size_precision = instrument.size_precision();
    client.cache_instrument(instrument);

    let request_start = start + SignedDuration::from_secs(start_seconds);
    let bars = client
        .request_bars(bar_type, Some(request_start), Some(end), limit)
        .await
        .unwrap();

    let end_index = usize::try_from(end_seconds / 60).unwrap();

    let expected: Vec<Bar> = (end_index - count..end_index)
        .map(|index| {
            let open = start + SignedDuration::from_mins(index as i64);
            let close = open + SignedDuration::from_mins(1);

            Bar::new(
                bar_type,
                Price::from_decimal_dp(
                    Decimal::from_str_exact("33528.6").unwrap(),
                    price_precision,
                )
                .unwrap(),
                Price::from_decimal_dp(
                    Decimal::from_str_exact("33870.0").unwrap(),
                    price_precision,
                )
                .unwrap(),
                Price::from_decimal_dp(
                    Decimal::from_str_exact("33500.1").unwrap(),
                    price_precision,
                )
                .unwrap(),
                Price::from_decimal_dp(
                    Decimal::from_str_exact("33783.9").unwrap(),
                    price_precision,
                )
                .unwrap(),
                Quantity::from_decimal_dp(
                    Decimal::from_str_exact("778.838").unwrap(),
                    size_precision,
                )
                .unwrap(),
                UnixNanos::from(open),
                UnixNanos::from(close),
            )
        })
        .collect();

    let mut response = DataResponse::Bars(BarsResponse::new(
        UUID4::new(),
        ClientId::from("OKX"),
        bar_type,
        bars.clone(),
        Some(UnixNanos::from(request_start)),
        Some(UnixNanos::from(end)),
        UnixNanos::default(),
        None,
    ));
    response.trim_to_bounds();

    let DataResponse::Bars(response) = response else {
        panic!("expected bars response");
    };

    assert_eq!(bars, expected);
    assert_eq!(response.data.as_ref(), &expected);
}

#[rstest]
#[case::minute("1-MINUTE", "2024-02-01T00:00:00Z", "2024-02-01T00:01:00Z")]
#[case::hour("1-HOUR", "2024-02-01T00:00:00Z", "2024-02-01T01:00:00Z")]
#[case::month_leap("1-MONTH", "2024-01-31T16:00:00Z", "2024-02-29T16:00:00Z")]
#[case::month_short("1-MONTH", "2025-01-31T16:00:00Z", "2025-02-28T16:00:00Z")]
#[case::quarter("3-MONTH", "2024-12-31T16:00:00Z", "2025-03-31T16:00:00Z")]
#[tokio::test]
async fn test_request_bars_historical_close_time(
    #[case] specification: &str,
    #[case] open: Timestamp,
    #[case] close: Timestamp,
    #[values("range", "start", "end", "latest", "range_partial", "end_partial")] bounds: &str,
) {
    let bar_type = BarType::from(format!("BTC-USD.OKX-{specification}-LAST-EXTERNAL").as_str());
    let mut candle = load_test_data("http_get_candlesticks.json")["data"][0].clone();
    candle[0] = json!(open.as_millisecond().to_string());
    let mut candles = vec![candle.clone()];

    if matches!(bounds, "range" | "end" | "range_partial" | "end_partial") {
        candle[0] = json!(close.as_millisecond().to_string());
        candles.push(candle);
    }

    let addr = start_candlestick_server(candles).await;
    let client = OKXHttpClient::new(
        Some(format!("http://{addr}")),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();
    client.cache_instruments(&load_instruments_any());

    let start = match bounds {
        "range" | "start" | "range_partial" => Some(open - SignedDuration::from_secs(1)),
        _ => None,
    };

    let end = match bounds {
        "range" | "end" => Some(close),
        "range_partial" | "end_partial" => Some(close + SignedDuration::from_secs(30)),
        _ => None,
    };

    let bars = client
        .request_bars(bar_type, start, end, Some(1))
        .await
        .unwrap();

    assert_eq!(bars.len(), 1);
    assert_eq!(bars[0].ts_event, UnixNanos::from(open));
    assert_eq!(bars[0].ts_init, UnixNanos::from(close));
}

#[tokio::test]
async fn test_request_bars_monthly_range_stops_at_empty_page() {
    let bar_type = BarType::from("BTC-USD.OKX-1-MONTH-LAST-EXTERNAL");
    let start: Timestamp = "2024-02-28T00:00:00Z".parse().unwrap();
    let end: Timestamp = "2024-05-15T00:00:00Z".parse().unwrap();
    let template = load_test_data("http_get_candlesticks.json")["data"][0].clone();

    let candles = [
        "2020-01-31T16:00:00Z",
        "2024-02-29T16:00:00Z",
        "2024-03-31T16:00:00Z",
        "2024-04-30T16:00:00Z",
        "2026-01-31T16:00:00Z",
    ]
    .into_iter()
    .map(|open| {
        let open: Timestamp = open.parse().unwrap();
        let mut candle = template.clone();
        candle[0] = json!(open.as_millisecond().to_string());
        candle
    })
    .collect();

    let addr = start_candlestick_server(candles).await;
    let client = OKXHttpClient::new(
        Some(format!("http://{addr}")),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();
    client.cache_instruments(&load_instruments_any());

    let bars = client
        .request_bars(bar_type, Some(start), Some(end), None)
        .await
        .unwrap();
    let timestamps: Vec<_> = bars.iter().map(|bar| (bar.ts_event, bar.ts_init)).collect();

    let expected: Vec<_> = [
        ("2024-02-29T16:00:00Z", "2024-03-31T16:00:00Z"),
        ("2024-03-31T16:00:00Z", "2024-04-30T16:00:00Z"),
    ]
    .into_iter()
    .map(|(open, close)| {
        let open: Timestamp = open.parse().unwrap();
        let close: Timestamp = close.parse().unwrap();
        (UnixNanos::from(open), UnixNanos::from(close))
    })
    .collect();

    assert_eq!(timestamps, expected);
}

async fn start_candlestick_server(mut candles: Vec<Value>) -> SocketAddr {
    candles.sort_by_key(|candle| {
        std::cmp::Reverse(candle[0].as_str().unwrap().parse::<i64>().unwrap())
    });

    let route = get(move |Query(params): Query<HashMap<String, String>>| {
        let candles = candles.clone();

        async move {
            let after = params
                .get("after")
                .map(|value| value.parse::<i64>().unwrap());
            let before = params
                .get("before")
                .map(|value| value.parse::<i64>().unwrap());
            let limit = params
                .get("limit")
                .map_or(100, |value| value.parse::<usize>().unwrap());

            let data: Vec<Value> = candles
                .into_iter()
                .filter(|candle| {
                    let ts = candle[0].as_str().unwrap().parse::<i64>().unwrap();
                    after.is_none_or(|after| ts < after) && before.is_none_or(|before| ts > before)
                })
                .take(limit)
                .collect();

            Json(okx_response(&data))
        }
    });

    let router = Router::new()
        .route("/api/v5/market/candles", route.clone())
        .route("/api/v5/market/history-candles", route);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    wait_for_server(addr, "/api/v5/market/candles").await;
    addr
}

#[tokio::test]
async fn test_request_trades_multi_page_chronological_order() {
    // Regression test: verify chronological order is maintained when pagination
    // fetches multiple pages (each page contains older trades than the previous)
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let base_url = format!("http://{addr}");

    let client = OKXHttpClient::new(
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    for instrument in load_instruments_any() {
        client.cache_instrument(instrument);
    }

    // Request range that spans multiple pages (typical page = 100 trades)
    let start = Timestamp::now() - SignedDuration::from_mins(10);
    let end = Timestamp::now();

    let trades = client
        .request_trades(
            InstrumentId::from("BTC-USD.OKX"),
            Some(start),
            Some(end),
            Some(250), // Request more than one page
        )
        .await
        .unwrap();

    if trades.len() > 100 {
        // Verify strict monotonic order across page boundary
        for i in 1..trades.len() {
            assert!(
                trades[i].ts_event >= trades[i - 1].ts_event,
                "Trade timestamps must be monotonically increasing. \
                 Found ts[{}]={} < ts[{}]={} (likely page boundary issue)",
                i,
                trades[i].ts_event,
                i - 1,
                trades[i - 1].ts_event
            );
        }
    }
}

#[tokio::test]
async fn test_request_trades_overlapping_pages_chronological_order() {
    // Regression test: verify that overlapping trades across pages are handled correctly
    // This simulates the real OKX API behavior where pages might have overlapping trades
    // when the pagination cursor points to the middle of a timestamp cluster
    let call_count = Arc::new(AtomicUsize::new(0));
    let call_count_clone = call_count.clone();

    let router = Router::new()
        .route(
            "/api/v5/public/instruments",
            get({
                move || async move {
                    Json(load_test_data("http_get_instruments_spot.json")).into_response()
                }
            }),
        )
        .route(
            "/api/v5/market/history-trades",
            get({
                move |Query(_params): Query<HashMap<String, String>>| {
                    let count = call_count_clone.clone();
                    async move {
                        let call_num = count.fetch_add(1, Ordering::SeqCst);
                        let data = match call_num {
                            0 => {
                                // Page 1: Latest trades (newest first as OKX returns)
                                vec![
                                    json!({"instId": "BTC-USD", "side": "buy", "sz": "0.01", "px": "100000.0", "tradeId": "1010", "ts": "1747087170000"}),
                                    json!({"instId": "BTC-USD", "side": "sell", "sz": "0.01", "px": "100000.0", "tradeId": "1009", "ts": "1747087169000"}),
                                    json!({"instId": "BTC-USD", "side": "buy", "sz": "0.01", "px": "100000.0", "tradeId": "1008", "ts": "1747087168000"}),
                                ]
                            },
                            1 => {
                                // Page 2: Older trades, BUT with one overlapping trade ID
                                vec![
                                    json!({"instId": "BTC-USD", "side": "buy", "sz": "0.01", "px": "100000.0", "tradeId": "1008", "ts": "1747087168000"}), // Same as page 1 last trade!
                                    json!({"instId": "BTC-USD", "side": "sell", "sz": "0.01", "px": "100000.0", "tradeId": "1007", "ts": "1747087168000"}),
                                    json!({"instId": "BTC-USD", "side": "buy", "sz": "0.01", "px": "100000.0", "tradeId": "1006", "ts": "1747087166000"}),
                                ]
                            },
                            _ => vec![],
                        };

                        Json(json!({
                            "code": "0",
                            "msg": "",
                            "data": data,
                        }))
                    }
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

    wait_for_server(addr, "/api/v5/public/instruments").await;

    let base_url = format!("http://{addr}");
    let client = OKXHttpClient::new(
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    for instrument in load_instruments_any() {
        client.cache_instrument(instrument);
    }

    let end = Timestamp::now();
    let trades = client
        .request_trades(InstrumentId::from("BTC-USD.OKX"), None, Some(end), Some(10))
        .await
        .unwrap();

    let trade_keys: Vec<_> = trades
        .iter()
        .map(|trade| (trade.trade_id.as_str(), trade.ts_event.as_i64()))
        .collect();
    assert_eq!(
        trade_keys,
        [
            ("1006", 1_747_087_166_000_000_000),
            ("1007", 1_747_087_168_000_000_000),
            ("1008", 1_747_087_168_000_000_000),
            ("1009", 1_747_087_169_000_000_000),
            ("1010", 1_747_087_170_000_000_000),
        ]
    );
}

#[tokio::test]
async fn test_request_trades_default_limit_with_end_only() {
    // Regression test: verify that limit=None defaults to 100 trades
    // and doesn't paginate forever when only end timestamp is provided
    let call_count = Arc::new(AtomicI64::new(0));
    let call_count_clone = call_count.clone();

    let router = Router::new()
        .route(
            "/api/v5/public/instruments",
            get({
                move || async move {
                    Json(load_test_data("http_get_instruments_spot.json")).into_response()
                }
            }),
        )
        .route(
            "/api/v5/market/history-trades",
            get({
                move |Query(_params): Query<HashMap<String, String>>| {
                    let count = call_count_clone.clone();
                    async move {
                        let call_num = count.fetch_add(1, Ordering::SeqCst);

                        // Mock returns 100 trades per page
                        let mut data = Vec::new();
                        let base_id = 2000 - (call_num * 100);
                        let base_ts = 1_747_087_170_000_i64 - (call_num * 10000);

                        for i in 0..100 {
                            data.push(json!({
                                "instId": "BTC-USD",
                                "side": if i % 2 == 0 { "buy" } else { "sell" },
                                "sz": "0.01",
                                "px": "100000.0",
                                "tradeId": (base_id - i).to_string(),
                                "ts": (base_ts - (i * 100)).to_string(),
                            }));
                        }

                        Json(json!({
                            "code": "0",
                            "msg": "",
                            "data": data,
                        }))
                    }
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

    wait_for_server(addr, "/api/v5/public/instruments").await;

    let base_url = format!("http://{addr}");
    let client = OKXHttpClient::new(
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    for instrument in load_instruments_any() {
        client.cache_instrument(instrument);
    }

    // Request with end timestamp but no limit (should default to 100)
    let end = Timestamp::now();
    let trades = client
        .request_trades(
            InstrumentId::from("BTC-USD.OKX"),
            None,
            Some(end),
            None, // No explicit limit
        )
        .await
        .unwrap();

    // Should stop at default limit of 100, not paginate forever
    assert_eq!(
        trades.len(),
        100,
        "Expected exactly 100 trades with limit=None (default)"
    );

    // Should only make 1 API call (not multiple pages)
    assert_eq!(
        call_count.load(Ordering::SeqCst),
        1,
        "Should only fetch one page with default limit"
    );
}

#[tokio::test]
async fn test_request_trades_historical_with_filtered_pages() {
    // Regression test: historical queries must paginate through pages where all
    // trades fall outside the requested range until reaching valid trades,
    // rather than stopping early based on zero contribution
    let router = Router::new()
        .route(
            "/api/v5/public/instruments",
            get({
                move || async move {
                    Json(load_test_data("http_get_instruments_spot.json")).into_response()
                }
            }),
        )
        .route(
            "/api/v5/market/history-trades",
            get({
                move |Query(params): Query<HashMap<String, String>>| async move {
                    let now_ms = Timestamp::now().as_millisecond();
                    // OKX backwards semantics: 'after' is used for backward pagination
                    let after_trade_id = params.get("after").and_then(|s| s.parse::<i64>().ok());
                    let data = if let Some(after_id) = after_trade_id {
                        match after_id {
                            3102 => {
                                // Return 2 trades within 1.5-2.5 hour historical range
                                let historical_ms = now_ms - (2 * 3600 * 1000) - (10 * 60 * 1000);
                                vec![
                                    json!({
                                        "instId": "BTC-USD",
                                        "side": "buy",
                                        "sz": "0.01",
                                        "px": "100000.0",
                                        "tradeId": "3000",
                                        "ts": (historical_ms + 1000).to_string(),
                                    }),
                                    json!({
                                        "instId": "BTC-USD",
                                        "side": "sell",
                                        "sz": "0.01",
                                        "px": "100000.0",
                                        "tradeId": "2999",
                                        "ts": historical_ms.to_string(),
                                    }),
                                ]
                            }
                            id if id < 3102 => vec![],
                            _ => {
                                let mut trades = Vec::new();

                                for i in 0..100 {
                                    let trade_id = after_id - i - 1;
                                    if trade_id < 3102 {
                                        break;
                                    }

                                    trades.push(json!({
                                        "instId": "BTC-USD",
                                        "side": if i % 2 == 0 { "buy" } else { "sell" },
                                        "sz": "0.01",
                                        "px": "100000.0",
                                        "tradeId": trade_id.to_string(),
                                        "ts": (now_ms - ((trade_id - 3100) * 10)).to_string(),
                                    }));
                                }

                                trades
                            }
                        }
                    } else {
                        vec![
                            json!({
                                "instId": "BTC-USD",
                                "side": "buy",
                                "sz": "0.01",
                                "px": "100000.0",
                                "tradeId": "3203",
                                "ts": (now_ms - 1000).to_string(),
                            }),
                            json!({
                                "instId": "BTC-USD",
                                "side": "sell",
                                "sz": "0.01",
                                "px": "100000.0",
                                "tradeId": "3202",
                                "ts": (now_ms - 2000).to_string(),
                            }),
                        ]
                    };

                    Json(json!({
                        "code": "0",
                        "msg": "",
                        "data": data,
                    }))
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

    wait_for_server(addr, "/api/v5/public/instruments").await;

    let base_url = format!("http://{addr}");
    let client = OKXHttpClient::new(
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    for instrument in load_instruments_any() {
        client.cache_instrument(instrument);
    }

    // Request trades from 2.5 hours ago to 1.5 hours ago
    let now = Timestamp::now();
    let start = now - SignedDuration::from_millis(2 * 3600 * 1000 + 1800 * 1000);
    let end = now - SignedDuration::from_millis(3600 * 1000 + 1800 * 1000);

    let trades = client
        .request_trades(
            InstrumentId::from("BTC-USD.OKX"),
            Some(start),
            Some(end),
            None,
        )
        .await
        .unwrap();

    assert_eq!(
        trades.len(),
        2,
        "Should retrieve trades after paginating through filtered pages"
    );

    for i in 1..trades.len() {
        assert!(trades[i].ts_event >= trades[i - 1].ts_event);
    }
}

#[tokio::test]
async fn test_request_trades_multiple_trades_same_id() {
    // Regression test: When multiple trades share the same trade ID (e.g., block trades
    // or trades at the same millisecond), pagination cursor must use the deduplicated
    // trade ID to avoid re-fetching the same trades and getting stuck in a loop

    let call_count = Arc::new(AtomicUsize::new(0));
    let call_count_clone = Arc::clone(&call_count);

    let router = Router::new()
        .route(
            "/api/v5/public/instruments",
            get({
                move || async move {
                    Json(load_test_data("http_get_instruments_spot.json")).into_response()
                }
            }),
        )
        .route(
            "/api/v5/market/history-trades",
            get({
                move |Query(params): Query<HashMap<String, String>>| async move {
                    call_count_clone.fetch_add(1, Ordering::SeqCst);

                    // OKX backwards semantics: 'after' is used for backward pagination
                    let after_id = params.get("after");
                    let now_ms = Timestamp::now().as_millisecond();

                    let data = if after_id.is_none() {
                        vec![
                            json!({"instId": "BTC-USD", "side": "buy", "sz": "1.0", "px": "50000.0", "tradeId": "1005", "ts": (now_ms - 5000).to_string()}),
                            json!({"instId": "BTC-USD", "side": "sell", "sz": "2.0", "px": "50001.0", "tradeId": "1004", "ts": (now_ms - 6000).to_string()}),
                            json!({"instId": "BTC-USD", "side": "buy", "sz": "0.5", "px": "50002.0", "tradeId": "1003", "ts": (now_ms - 7000).to_string()}),
                            json!({"instId": "BTC-USD", "side": "sell", "sz": "0.3", "px": "50003.0", "tradeId": "1003", "ts": (now_ms - 8000).to_string()}),
                            json!({"instId": "BTC-USD", "side": "buy", "sz": "0.2", "px": "50004.0", "tradeId": "1003", "ts": (now_ms - 9000).to_string()}),
                        ]
                    } else if after_id == Some(&"1003".to_string()) {
                        vec![
                            json!({"instId": "BTC-USD", "side": "sell", "sz": "1.5", "px": "49999.0", "tradeId": "1002", "ts": (now_ms - 10000).to_string()}),
                            json!({"instId": "BTC-USD", "side": "buy", "sz": "0.8", "px": "49998.0", "tradeId": "1001", "ts": (now_ms - 11000).to_string()}),
                        ]
                    } else {
                        vec![]
                    };

                    Json(json!({
                        "code": "0",
                        "msg": "",
                        "data": data,
                    }))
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

    let base_url = format!("http://{addr}");
    let client = OKXHttpClient::new(
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    for instrument in load_instruments_any() {
        client.cache_instrument(instrument);
    }

    // Request with time range to trigger multi-page pagination
    let start = Timestamp::now() - SignedDuration::from_hours(1);
    let end = Timestamp::now();
    let trades = client
        .request_trades(
            InstrumentId::from("BTC-USD.OKX"),
            Some(start),
            Some(end),
            None,
        )
        .await
        .unwrap();

    // Should get 7 unique trades (5 from page 1 + 2 from page 2)
    // Even though 3 trades on page 1 share trade ID "1003"
    assert_eq!(trades.len(), 7, "Should collect all trades from both pages");
    assert_eq!(
        call_count.load(Ordering::SeqCst),
        3,
        "Should make 3 API calls (page 1, page 2, and empty confirmation)"
    );

    // Verify chronological order
    for i in 1..trades.len() {
        assert!(
            trades[i].ts_event >= trades[i - 1].ts_event,
            "Trades should be in chronological order"
        );
    }

    // Verify the 3 trades with same ID are all present (different timestamps)
    let id_1003_count = trades
        .iter()
        .filter(|t| t.trade_id.to_string() == "1003")
        .count();
    assert_eq!(id_1003_count, 3, "Should have all 3 trades with ID 1003");
}

#[rstest]
#[tokio::test]
async fn test_http_get_order_algo_pending_requires_credentials() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");

    let client = OKXRawHttpClient::new(
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let params = GetAlgoOrdersParamsBuilder::default()
        .inst_type(OKXInstrumentType::Swap)
        .build()
        .unwrap();

    let result = client.get_order_algo_pending(params).await;
    match result {
        Err(OKXHttpError::MissingCredentials) => {}
        other => panic!("expected MissingCredentials error: {other:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_http_get_order_algo_pending_returns_data() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");

    let params = GetAlgoOrdersParamsBuilder::default()
        .inst_type(OKXInstrumentType::Swap)
        .build()
        .unwrap();
    let client = OKXRawHttpClient::with_credentials(
        "test_key".to_string(),
        "test_secret".to_string(),
        "test_passphrase".to_string(),
        base_url,
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let orders = client.get_order_algo_pending(params).await.unwrap();

    assert!(!orders.is_empty());
    assert_eq!(orders[0].algo_id, "123456789");
    assert_eq!(orders[0].inst_type, OKXInstrumentType::Swap);
}

#[rstest]
#[tokio::test]
async fn test_http_get_order_algo_history_returns_data() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");

    let params = GetAlgoOrdersParamsBuilder::default()
        .inst_type(OKXInstrumentType::Swap)
        .build()
        .unwrap();
    let client = OKXRawHttpClient::with_credentials(
        "test_key".to_string(),
        "test_secret".to_string(),
        "test_passphrase".to_string(),
        base_url,
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let orders = client.get_order_algo_history(params).await.unwrap();

    assert!(!orders.is_empty());
    assert_eq!(orders[0].algo_id, "987654321");
    assert_eq!(orders[0].state, OKXAlgoOrderStatus::Effective);
}

#[rstest]
#[case::empty(0, &[], false)]
#[case::one(1, &[1], false)]
#[case::split(21, &[20, 1], false)]
#[case::later_failure(101, &[20, 20], true)]
#[case::full_window(300, &[20; 15], false)]
#[case::next_window(320, &[20; 16], false)]
#[case::last_batch_before_wait_fails(320, &[20; 15], true)]
#[tokio::test]
async fn test_http_cancel_all_orders_batches_pending_snapshot(
    #[case] order_count: usize,
    #[case] batch_sizes: &[usize],
    #[case] later_failure: bool,
) {
    let instrument_id = InstrumentId::from("BTC-USDT-SWAP.OKX");
    let symbol = instrument_id.symbol.as_str();
    let CancelAllWireFixture {
        expected_wire,
        replies,
        expected_results,
    } = cancel_all_wire_fixture(symbol, order_count, batch_sizes, later_failure);
    let captured = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let requests = Arc::clone(&captured);
    let replies = Arc::new(replies);

    let router = Router::new().fallback(
        move |method: Method,
              uri: Uri,
              Query(params): Query<HashMap<String, String>>,
              body: Bytes| {
            let requests = Arc::clone(&requests);
            let replies = Arc::clone(&replies);

            async move {
                let body = if body.is_empty() {
                    Value::Null
                } else {
                    serde_json::from_slice(&body).unwrap()
                };

                let mut requests = requests.lock().await;

                let index = requests.len();
                let reply = replies.get(index).cloned().unwrap_or((
                    StatusCode::BAD_REQUEST,
                    r#"{"code":"51000","msg":"Unexpected request","data":[]}"#.to_string(),
                ));
                requests.push((method, uri.path().to_string(), params, body));
                reply
            }
        },
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let client = OKXHttpClient::with_credentials(
        Some("test_key".into()),
        Some("test_secret".into()),
        Some("test_passphrase".into()),
        Some(format!("http://{addr}")),
        2,
        3,
        1,
        1,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();
    client.cache_instruments(&load_swap_instruments_any());

    let result = client.cancel_all_orders(instrument_id).await;
    server.abort();

    assert_eq!(*captured.lock().await, expected_wire);

    if later_failure {
        let error = result.unwrap_err();
        assert!(matches!(
            &error,
            OKXHttpError::RetryableStatus { status, body, retry_after }
                if status.as_u16() == 503 && body == CANCEL_ALL_TEST_FAILURE && retry_after.is_none()
        ));
        assert_eq!(
            classify_okx_http_failure(&error),
            CommandFailure::Ambiguous(error.to_string())
        );
    } else {
        assert_eq!(
            serde_json::to_value(result.unwrap()).unwrap(),
            json!(expected_results)
        );
    }
}

const CANCEL_ALL_TEST_FAILURE: &str = "later cancellation unavailable";

struct CancelAllWireFixture {
    expected_wire: Vec<(Method, String, HashMap<String, String>, Value)>,
    replies: Vec<(StatusCode, String)>,
    expected_results: Vec<Value>,
}

fn cancel_all_wire_fixture(
    symbol: &str,
    order_count: usize,
    batch_sizes: &[usize],
    later_failure: bool,
) -> CancelAllWireFixture {
    let (orders, cancel_requests) = cancel_all_orders_fixtures(symbol, order_count);

    let pending_path = "/api/v5/trade/orders-pending";
    let cancel_path = "/api/v5/trade/cancel-batch-orders";
    let mut expected_wire = Vec::new();
    let mut replies = Vec::new();
    let mut pending_params = HashMap::from([
        ("instType".to_string(), "SWAP".to_string()),
        ("instId".to_string(), symbol.to_string()),
    ]);

    for start in (0..=order_count).step_by(100) {
        if start > 0 {
            pending_params.insert("after".to_string(), (10_001 - start).to_string());
        }

        expected_wire.push((
            Method::GET,
            pending_path.to_string(),
            pending_params.clone(),
            Value::Null,
        ));
        replies.push((
            StatusCode::OK,
            okx_response(&orders[start..(start + 100).min(order_count)]).to_string(),
        ));
    }

    let mut expected_results = Vec::new();
    let mut start = 0;
    for (batch, &size) in batch_sizes.iter().enumerate() {
        let end = start + size;
        expected_wire.push((
            Method::POST,
            cancel_path.to_string(),
            HashMap::new(),
            json!(cancel_requests[start..end]),
        ));

        if later_failure && batch + 1 == batch_sizes.len() {
            replies.push((
                StatusCode::SERVICE_UNAVAILABLE,
                CANCEL_ALL_TEST_FAILURE.to_string(),
            ));
        } else {
            let results = cancel_all_response_items(&orders, start..end);

            let code = if (start..end).contains(&1) { "2" } else { "0" };
            replies.push((
                StatusCode::OK,
                json!({"code": code, "msg": "", "data": results}).to_string(),
            ));
            expected_results.extend(results);
        }

        start = end;
    }

    CancelAllWireFixture {
        expected_wire,
        replies,
        expected_results,
    }
}

fn cancel_all_orders_fixtures(symbol: &str, count: usize) -> (Vec<Value>, Vec<Value>) {
    let fixture = &load_test_data("http_get_orders_pending.json")["data"][0];
    (0..count)
        .map(|index| {
            let mut order = fixture.clone();
            let client_id = format!("O-cancel-all-{index}");
            order["clOrdId"] = json!(client_id);
            let request = if index == 20 {
                order["ordId"] = json!("");
                json!({"instId": symbol, "clOrdId": client_id})
            } else {
                let venue_id = (10_000 - index).to_string();
                order["ordId"] = json!(venue_id);
                json!({"instId": symbol, "ordId": venue_id})
            };

            (order, request)
        })
        .unzip()
}

fn cancel_all_response_items(orders: &[Value], indices: Range<usize>) -> Vec<Value> {
    indices
        .rev()
        .map(|index| {
            let (code, message) = if index == 1 {
                ("51400", "Order does not exist")
            } else {
                ("0", "")
            };

            json!({
                "ordId": (10_000 - index).to_string(),
                "clOrdId": orders[index]["clOrdId"],
                "sCode": code,
                "sMsg": message,
                "ts": (1_700_000_000_000_u64 + index as u64).to_string(),
            })
        })
        .collect()
}

#[cfg(all(feature = "simulation", madsim))]
mod cancel_all_dst {
    use nautilus_common::live::dst::time;
    use nautilus_network::dst::net::{TcpListener, TcpStream};
    use tokio::io::{AsyncBufReadExt, BufReader};

    use super::*;

    const ACK_DELAY: Duration = Duration::from_millis(250);

    #[rstest]
    #[case::full_window(300, &[20; 15], false)]
    #[case::next_window(320, &[20; 16], false)]
    #[case::last_batch_before_wait_fails(320, &[20; 15], true)]
    #[madsim::test]
    async fn test_cancel_all_window_pacing(
        #[case] order_count: usize,
        #[case] batch_sizes: &[usize],
        #[case] later_failure: bool,
    ) {
        let instrument_id = InstrumentId::from("BTC-USDT-SWAP.OKX");
        let fixture = cancel_all_wire_fixture(
            instrument_id.symbol.as_str(),
            order_count,
            batch_sizes,
            later_failure,
        );

        let address = "127.0.0.1:18070";
        let listener = TcpListener::bind(address).await.unwrap();

        let server = madsim::task::spawn(serve_cancel_all_fixture(
            listener,
            fixture.expected_wire,
            fixture.replies,
        ));

        let client = OKXHttpClient::with_credentials(
            Some("test_key".into()),
            Some("test_secret".into()),
            Some("test_passphrase".into()),
            Some(format!("http://{address}")),
            2,
            0,
            1,
            1,
            OKXEnvironment::Live,
            None,
        )
        .unwrap();
        client.cache_instruments(&load_swap_instruments_any());

        let result = client.cancel_all_orders(instrument_id).await;
        let finished = time::Instant::now();
        let send_times = time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
        let wait = Duration::from_secs(2);

        assert_eq!(send_times.len(), batch_sizes.len());
        let ack_delay = send_times[14].1 - send_times[14].0;
        assert!((ACK_DELAY..ACK_DELAY + Duration::from_millis(1)).contains(&ack_delay));
        assert!(finished - send_times.last().unwrap().1 < wait);

        if send_times.len() > 15 {
            let timer_gap = send_times[15].0 - send_times[14].1;
            assert!(
                (wait..wait + Duration::from_millis(100)).contains(&timer_gap),
                "next batch arrived {timer_gap:?} after the previous acknowledgment"
            );
        }

        if later_failure {
            assert!(
                matches!(result, Err(OKXHttpError::RetryableStatus { body, .. })
                if body == CANCEL_ALL_TEST_FAILURE)
            );
        } else {
            assert_eq!(
                serde_json::to_value(result.unwrap()).unwrap(),
                json!(fixture.expected_results)
            );
        }
    }

    async fn serve_cancel_all_fixture(
        listener: TcpListener,
        expected_wire: Vec<(Method, String, HashMap<String, String>, Value)>,
        replies: Vec<(StatusCode, String)>,
    ) -> Vec<(time::Instant, time::Instant)> {
        let mut send_times = Vec::new();

        for ((method, path, _, expected_body), (status, response)) in
            expected_wire.into_iter().zip(replies)
        {
            let (mut stream, _) = listener.accept().await.unwrap();
            read_fixture_request(&mut stream, &method, &path, &expected_body).await;
            let received = time::Instant::now();

            if method == Method::POST && send_times.len() == 14 {
                time::sleep(ACK_DELAY).await;
            }

            let acknowledged = time::Instant::now();
            if method == Method::POST {
                send_times.push((received, acknowledged));
            }

            let headers = format!(
                "HTTP/1.1 {} {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                status.as_u16(),
                status.canonical_reason().unwrap_or(""),
                response.len()
            );
            stream.write_all(headers.as_bytes()).await.unwrap();
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.flush().await.unwrap();
        }

        send_times
    }

    async fn read_fixture_request(
        stream: &mut TcpStream,
        method: &Method,
        path: &str,
        expected_body: &Value,
    ) {
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        assert!(reader.read_line(&mut line).await.unwrap() > 0);
        let mut parts = line.split_whitespace();
        assert_eq!(parts.next(), Some(method.as_str()));
        assert_eq!(parts.next().unwrap().split('?').next(), Some(path));
        let mut length = 0;

        loop {
            line.clear();
            assert!(reader.read_line(&mut line).await.unwrap() > 0);

            if line == "\r\n" {
                break;
            }

            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                length = value.trim().parse().unwrap();
            }
        }

        let mut body = vec![0; length];
        reader.read_exact(&mut body).await.unwrap();

        let actual = if body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&body).unwrap()
        };

        assert_eq!(&actual, expected_body);
    }
}

#[rstest]
#[tokio::test]
async fn test_http_cancel_orders_sends_batch_request() {
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let base_url = format!("http://{addr}");

    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let responses = client
        .cancel_orders(vec![
            OKXCancelOrderRequest {
                inst_id: "ETH-USDT-SWAP".to_string(),
                inst_id_code: None,
                ord_id: Some("12345".to_string()),
                cl_ord_id: None,
            },
            OKXCancelOrderRequest {
                inst_id: "BTC-USDT-SWAP".to_string(),
                inst_id_code: Some(42),
                ord_id: None,
                cl_ord_id: Some("O-cancel-by-client".to_string()),
            },
        ])
        .await
        .unwrap();
    let body = state
        .last_cancel_order_body
        .lock()
        .await
        .clone()
        .expect("cancel order body must be captured");
    let requests = body
        .as_array()
        .expect("cancel request body must be an array");

    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0].ord_id, "12345");
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0]["instId"].as_str(), Some("ETH-USDT-SWAP"));
    assert_eq!(requests[0]["ordId"].as_str(), Some("12345"));
    assert!(requests[0].get("clOrdId").is_none());
    assert_eq!(requests[1]["instId"].as_str(), Some("BTC-USDT-SWAP"));
    assert_eq!(requests[1]["instIdCode"].as_u64(), Some(42));
    assert_eq!(requests[1]["clOrdId"].as_str(), Some("O-cancel-by-client"));
    assert!(requests[1].get("ordId").is_none());
}

#[rstest]
#[tokio::test]
async fn test_http_cancel_orders_empty_request_does_not_call_endpoint() {
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let base_url = format!("http://{addr}");

    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let responses = client.cancel_orders(Vec::new()).await.unwrap();
    let body = state.last_cancel_order_body.lock().await.clone();

    assert!(responses.is_empty());
    assert!(body.is_none());
}

#[rstest]
#[tokio::test]
async fn test_http_cancel_orders_preserves_mixed_results() {
    let state = Arc::new(TestServerState::default());
    let results = json!([
        {
            "ordId": "12344",
            "clOrdId": "O-canceled",
            "sCode": "0",
            "sMsg": "",
            "ts": "1700000000000"
        },
        {
            "ordId": "12345",
            "clOrdId": "O-already-gone",
            "sCode": "51400",
            "sMsg": "Order does not exist",
            "ts": "1700000000001"
        }
    ]);
    *state.cancel_order_response.lock().await = Some(json!({
        "code": "2",
        "msg": "Partial success",
        "data": results.clone(),
    }));
    let addr = start_test_server(state.clone()).await;
    let base_url = format!("http://{addr}");

    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let responses = client
        .cancel_orders(
            ["12344", "12345"]
                .into_iter()
                .map(|id| OKXCancelOrderRequest {
                    inst_id: "ETH-USDT-SWAP".to_string(),
                    inst_id_code: None,
                    ord_id: Some(id.to_string()),
                    cl_ord_id: None,
                })
                .collect(),
        )
        .await
        .unwrap();

    assert_eq!(serde_json::to_value(responses).unwrap(), results);
}

#[rstest]
#[case::venue_timeout(
    Some((StatusCode::GATEWAY_TIMEOUT, r#"{"code":"50004","msg":"timeout","data":[]}"#)),
    Some("Temporary OKX error 50004: timeout")
)]
#[case::service_unavailable(
    Some((StatusCode::SERVICE_UNAVAILABLE, "service unavailable")),
    Some("Temporary HTTP status code 503 Service Unavailable: service unavailable")
)]
#[case::lost_response(None, None)]
#[tokio::test]
async fn test_http_cancel_orders_preserves_ambiguous_first_attempt(
    #[case] first_response: Option<(StatusCode, &'static str)>,
    #[case] expected_error: Option<&str>,
) {
    let attempt_count = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&attempt_count);
    let router = Router::new().route(
        "/api/v5/trade/cancel-batch-orders",
        post(move |_: Bytes| {
            let counter = Arc::clone(&counter);
            async move {
                if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                    match first_response {
                        Some(response) => response,
                        None => std::future::pending().await,
                    }
                } else {
                    (
                        StatusCode::BAD_REQUEST,
                        r#"{"code":"51400","msg":"order does not exist","data":[]}"#,
                    )
                }
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let client = OKXHttpClient::with_credentials(
        Some("test_key".into()),
        Some("test_secret".into()),
        Some("test_passphrase".into()),
        Some(format!("http://{addr}")),
        1,
        3,
        1,
        1,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let error = client
        .cancel_orders(vec![OKXCancelOrderRequest {
            inst_id: "ETH-USDT-SWAP".to_string(),
            inst_id_code: None,
            ord_id: Some("12345".to_string()),
            cl_ord_id: None,
        }])
        .await
        .unwrap_err();
    server.abort();

    assert_eq!(attempt_count.load(Ordering::SeqCst), 1);

    if let Some(expected) = expected_error {
        assert_eq!(error.to_string(), expected);
    } else {
        assert!(matches!(
            error,
            OKXHttpError::HttpClientError(HttpClientError::TimeoutError(_))
                | OKXHttpError::OperationTimeout { timeout_ms: 1_000 }
        ));
    }

    assert_eq!(
        classify_okx_http_failure(&error),
        CommandFailure::Ambiguous(error.to_string())
    );
}

#[rstest]
#[case::linked_position("http_get_positions_close_order_algo.json", "0.05")]
#[case::unlinked_position("http_get_positions.json", "0.00")]
#[tokio::test]
async fn test_http_request_algo_order_status_report_parses_close_fraction_conditional_order(
    #[case] positions_fixture: &str,
    #[case] expected_quantity: &str,
) {
    let state = Arc::new(TestServerState::default());
    *state.positions_response.lock().await = Some(load_test_data(positions_fixture));
    let addr = start_test_server(state).await;
    let base_url = format!("http://{addr}");

    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    for instrument in load_swap_instruments_any() {
        client.cache_instrument(instrument);
    }

    let report = client
        .request_algo_order_status_report(
            AccountId::new("OKX-001"),
            InstrumentId::from("BTC-USDT-SWAP.OKX"),
            ClientOrderId::from("O-close-frac-status"),
        )
        .await
        .unwrap()
        .expect("expected algo report");

    assert_eq!(report.venue_order_id, VenueOrderId::from("close-frac-algo"));
    assert_eq!(report.order_status, OrderStatus::Accepted);
    assert_eq!(report.order_type, OrderType::StopMarket);
    assert_eq!(report.trigger_price, Some(Price::from("50000")));
    assert_eq!(report.trigger_type, Some(TriggerType::LastPrice));
    assert_eq!(report.price, None);
    assert_eq!(report.quantity, Quantity::from(expected_quantity));
    assert!(report.reduce_only);
}

#[rstest]
#[tokio::test]
async fn test_http_request_algo_order_status_report_rejects_invalid_close_fraction_position_size() {
    let state = Arc::new(TestServerState::default());
    let mut positions = load_test_data("http_get_positions_close_order_algo.json");
    positions["data"][0]["pos"] = json!("invalid");
    *state.positions_response.lock().await = Some(positions);
    let addr = start_test_server(state).await;
    let base_url = format!("http://{addr}");

    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    for instrument in load_swap_instruments_any() {
        client.cache_instrument(instrument);
    }

    let error = client
        .request_algo_order_status_report(
            AccountId::new("OKX-001"),
            InstrumentId::from("BTC-USDT-SWAP.OKX"),
            ClientOrderId::from("O-close-frac-status"),
        )
        .await
        .unwrap_err();

    assert!(
        format!("{error:#}").contains("invalid position size for algo order close-frac-algo"),
        "was {error:#}"
    );
}

#[rstest]
#[tokio::test]
async fn test_http_request_algo_order_status_report_treats_missing_order_as_none() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");
    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    for instrument in load_swap_instruments_any() {
        client.cache_instrument(instrument);
    }

    let report = client
        .request_algo_order_status_report(
            AccountId::new("OKX-001"),
            InstrumentId::from("BTC-USDT-SWAP.OKX"),
            ClientOrderId::from("O-missing"),
        )
        .await
        .unwrap();

    assert!(report.is_none());
}

#[rstest]
#[tokio::test]
async fn test_http_request_algo_order_status_report_queries_attached_oco_details() {
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let base_url = format!("http://{addr}");

    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    for instrument in load_swap_instruments_any() {
        client.cache_instrument(instrument);
    }

    let report = client
        .request_algo_order_status_report(
            AccountId::new("OKX-001"),
            InstrumentId::from("ETH-USDT-SWAP.OKX"),
            ClientOrderId::from("O-attached-oco"),
        )
        .await
        .unwrap()
        .expect("expected attached OCO algo report");

    assert_eq!(
        report.client_order_id,
        Some(ClientOrderId::from("O-attached-oco"))
    );
    assert_eq!(report.trigger_price, Some(Price::from("41000")));

    let details_queries = state.algo_details_queries.lock().await.clone();
    let pending_queries = state.algo_pending_queries.lock().await.clone();
    let history_queries = state.algo_history_queries.lock().await.clone();

    assert_eq!(details_queries.len(), 1);
    assert_eq!(
        details_queries[0].get("algoClOrdId").map(String::as_str),
        Some("O-attached-oco")
    );
    assert!(pending_queries.is_empty());
    assert!(history_queries.is_empty());
}

#[rstest]
#[tokio::test]
async fn test_http_request_algo_order_status_reports_routes_live_state_to_pending() {
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let base_url = format!("http://{addr}");

    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    for instrument in load_swap_instruments_any() {
        client.cache_instrument(instrument);
    }

    let reports = client
        .request_algo_order_status_reports(
            AccountId::new("OKX-001"),
            Some(OKXInstrumentType::Swap),
            None,
            None,
            None,
            Some(OKXAlgoOrderStatus::Live),
            Some(100),
        )
        .await
        .unwrap();
    let pending_queries = state.algo_pending_queries.lock().await.clone();
    let history_queries = state.algo_history_queries.lock().await.clone();

    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].order_status, OrderStatus::Accepted);
    assert!(!pending_queries.is_empty());
    assert!(
        pending_queries
            .iter()
            .all(|query| !query.contains_key("state"))
    );
    assert!(history_queries.is_empty());
}

#[rstest]
#[tokio::test]
async fn test_http_request_algo_order_status_reports_queries_all_states_without_filter() {
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let base_url = format!("http://{addr}");

    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    for instrument in load_swap_instruments_any() {
        client.cache_instrument(instrument);
    }

    let reports = client
        .request_algo_order_status_reports(
            AccountId::new("OKX-001"),
            Some(OKXInstrumentType::Swap),
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
    let pending_queries = state.algo_pending_queries.lock().await.clone();
    let history_queries = state.algo_history_queries.lock().await.clone();

    let mut actual_history: Vec<_> = history_queries
        .iter()
        .map(|query| {
            (
                query.get("ordType").unwrap().clone(),
                query.get("state").unwrap().clone(),
            )
        })
        .collect();

    actual_history.sort();

    let mut expected_history = Vec::new();

    for ord_type in ["conditional", "move_order_stop", "oco", "trigger"] {
        for state in ["canceled", "effective", "order_failed"] {
            expected_history.push((ord_type.to_string(), state.to_string()));
        }
    }

    expected_history.sort();

    assert_eq!(reports.len(), 2);
    assert_eq!(pending_queries.len(), 4);
    assert!(
        pending_queries
            .iter()
            .all(|query| !query.contains_key("state"))
    );
    assert_eq!(actual_history, expected_history);
}

#[rstest]
#[tokio::test]
async fn test_http_request_algo_order_status_reports_unknown_state_queries_nothing() {
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let base_url = format!("http://{addr}");

    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    for instrument in load_swap_instruments_any() {
        client.cache_instrument(instrument);
    }

    let reports = client
        .request_algo_order_status_reports(
            AccountId::new("OKX-001"),
            Some(OKXInstrumentType::Swap),
            None,
            None,
            None,
            Some(OKXAlgoOrderStatus::Unknown),
            None,
        )
        .await
        .unwrap();

    // An unrecognized state cannot be queried by name: no venue requests, no reports
    assert!(reports.is_empty());
    assert!(state.algo_pending_queries.lock().await.is_empty());
    assert!(state.algo_history_queries.lock().await.is_empty());
}

#[rstest]
#[tokio::test]
async fn test_http_request_algo_order_status_reports_prefers_triggered_child_over_pending_parent() {
    let state = Arc::new(TestServerState::default());
    let mut pending = load_test_data("http_get_orders_algo_pending.json");
    pending["data"][0]["algoId"] = json!("987654321");
    pending["data"][0]["algoClOrdId"] = json!("client_algo_2");
    pending["data"][0]["instId"] = json!("ETH-USDT-SWAP");
    pending["data"][0]["uTime"] = json!("1622559930237");
    *state.algo_pending_response.lock().await = Some(pending);

    let empty = json!({"code": "0", "msg": "", "data": []});
    state.algo_history_responses.lock().await.extend([
        (
            "effective".to_string(),
            load_test_data("http_get_orders_algo_history.json"),
        ),
        ("canceled".to_string(), empty.clone()),
        ("order_failed".to_string(), empty),
    ]);

    let addr = start_test_server(state).await;
    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(format!("http://{addr}")),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    for instrument in load_swap_instruments_any() {
        client.cache_instrument(instrument);
    }

    let reports = client
        .request_algo_order_status_reports(
            AccountId::new("OKX-001"),
            Some(OKXInstrumentType::Swap),
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();

    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].order_status, OrderStatus::Triggered);
    assert_eq!(
        reports[0].client_order_id,
        Some(ClientOrderId::from("client_algo_2"))
    );
    assert_eq!(reports[0].venue_order_id, VenueOrderId::from("ord_456"));
}

#[rstest]
#[tokio::test]
async fn test_http_request_algo_order_status_reports_routes_canceled_state_to_history() {
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let base_url = format!("http://{addr}");

    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    for instrument in load_swap_instruments_any() {
        client.cache_instrument(instrument);
    }

    let reports = client
        .request_algo_order_status_reports(
            AccountId::new("OKX-001"),
            Some(OKXInstrumentType::Swap),
            None,
            None,
            None,
            Some(OKXAlgoOrderStatus::Canceled),
            Some(100),
        )
        .await
        .unwrap();
    let pending_queries = state.algo_pending_queries.lock().await.clone();
    let history_queries = state.algo_history_queries.lock().await.clone();

    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].order_status, OrderStatus::Canceled);
    assert!(pending_queries.is_empty());
    assert!(!history_queries.is_empty());
    assert!(
        history_queries
            .iter()
            .all(|query| { query.get("state").map(String::as_str) == Some("canceled") })
    );
}

#[rstest]
#[tokio::test]
async fn test_http_request_algo_order_status_reports_uses_details_for_exact_lookup() {
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let base_url = format!("http://{addr}");

    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    for instrument in load_swap_instruments_any() {
        client.cache_instrument(instrument);
    }

    let reports = client
        .request_algo_order_status_reports(
            AccountId::new("OKX-001"),
            None,
            Some(InstrumentId::from("ETH-USDT-SWAP.OKX")),
            Some("987654321".to_string()),
            Some(ClientOrderId::from("client_algo_2")),
            None,
            Some(1),
        )
        .await
        .unwrap();
    let details_queries = state.algo_details_queries.lock().await.clone();
    let pending_queries = state.algo_pending_queries.lock().await.clone();
    let history_queries = state.algo_history_queries.lock().await.clone();

    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].venue_order_id.as_str(), "ord_456");
    assert_eq!(
        reports[0].client_order_id,
        Some(ClientOrderId::from("client_algo_2"))
    );
    assert_eq!(reports[0].order_status, OrderStatus::Triggered);
    assert_eq!(details_queries.len(), 1);
    assert_eq!(
        details_queries[0].get("algoId").map(String::as_str),
        Some("987654321")
    );
    assert_eq!(
        details_queries[0].get("algoClOrdId").map(String::as_str),
        Some("client_algo_2")
    );
    assert!(pending_queries.is_empty());
    assert!(history_queries.is_empty());
}

#[rstest]
#[tokio::test]
async fn test_http_request_account_state_marks_complete_balance_snapshot() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(format!("http://{addr}")),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let state = client
        .request_account_state(AccountId::new("OKX-001"), AccountType::Cash)
        .await
        .unwrap();

    assert_eq!(state.balances.len(), 1);
    assert_eq!(
        state
            .info
            .as_ref()
            .and_then(|info| info.get_bool(BALANCES_SNAPSHOT_COMPLETE_INFO_KEY)),
        Some(true),
    );
}

#[rstest]
#[tokio::test]
async fn test_http_request_order_status_reports_preserves_attached_tp_sl_child_ids() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");

    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    for instrument in load_swap_instruments_any() {
        client.cache_instrument(instrument);
    }

    let reports = client
        .request_order_status_reports(
            AccountId::new("OKX-001"),
            Some(OKXInstrumentType::Swap),
            Some(InstrumentId::from("ETH-USDT-SWAP.OKX")),
            None,
            None,
            true,
            Some(50),
        )
        .await
        .unwrap();

    let report = reports
        .into_iter()
        .find(|report| report.client_order_id == Some(ClientOrderId::from("O-attached-entry")))
        .expect("expected attached entry report");

    let linked_order_ids = report
        .linked_order_ids
        .expect("expected linked child order ids");
    assert!(linked_order_ids.contains(&ClientOrderId::from("O-attached-sl")));
    assert!(linked_order_ids.contains(&ClientOrderId::from("O-attached-tp")));
}

#[rstest]
#[tokio::test]
async fn test_http_order_status_report_paths_map_post_only_cancel_to_rejected() {
    let state = Arc::new(TestServerState::default());
    let order = load_test_data("ws_orders_post_only_canceled_first.json")["data"][0].clone();
    *state.order_history_response.lock().await = Some(okx_response(&[order]));
    let addr = start_test_server(state.clone()).await;
    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(format!("http://{addr}")),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    for instrument in load_swap_instruments_any() {
        client.cache_instrument(instrument);
    }

    let instrument_id = InstrumentId::from("ETH-USDT-SWAP.OKX");
    let client_order_id = ClientOrderId::from("OPOSTONLYCANCEL001");
    let reports = client
        .request_order_status_reports(
            AccountId::new("OKX-001"),
            Some(OKXInstrumentType::Swap),
            Some(instrument_id),
            None,
            None,
            false,
            Some(50),
        )
        .await
        .unwrap();
    let detail_query_after_sweep = state.last_order_detail_query.lock().await.clone();
    let mass_report = reports
        .into_iter()
        .find(|report| report.client_order_id == Some(client_order_id))
        .expect("post-only order must appear in the mass-status sweep");
    let single_report = client
        .request_order_status_report(AccountId::new("OKX-001"), instrument_id, client_order_id)
        .await
        .unwrap()
        .expect("post-only order must appear in the single-order query");

    for report in [&mass_report, &single_report] {
        assert_eq!(report.order_status, OrderStatus::Rejected);
        assert_eq!(report.filled_qty.as_decimal(), Decimal::ZERO);
        assert!(report.post_only);
        assert_eq!(
            report.cancel_reason.as_deref(),
            Some("POST_ONLY would take liquidity"),
        );
    }

    assert!(detail_query_after_sweep.is_none());
}

#[rstest]
#[case(OrderType::StopMarket, "slTriggerPx", "slOrdPx", "slTriggerPxType")]
#[case(
    OrderType::MarketIfTouched,
    "tpTriggerPx",
    "tpOrdPx",
    "tpTriggerPxType"
)]
#[tokio::test]
async fn test_http_place_algo_order_spot_buy_preserves_denomination(
    #[case] order_type: OrderType,
    #[case] trigger_field: &str,
    #[case] price_field: &str,
    #[case] trigger_type_field: &str,
    #[values(false, true)] quote_quantity: bool,
    #[values(
        (OKXTradeMode::Cash, TriggerType::LastPrice, "last"),
        (OKXTradeMode::Cross, TriggerType::LastPrice, "last"),
        (OKXTradeMode::Isolated, TriggerType::LastPrice, "last"),
        (OKXTradeMode::Cross, TriggerType::MarkPrice, "mark"),
        (OKXTradeMode::Cross, TriggerType::IndexPrice, "index"),
        (OKXTradeMode::Isolated, TriggerType::MarkPrice, "mark"),
        (OKXTradeMode::Isolated, TriggerType::IndexPrice, "index")
    )]
    feed: (OKXTradeMode, TriggerType, &str),
) {
    let (trade_mode, trigger_type, wire_feed) = feed;
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(format!("http://{addr}")),
        60,
        0,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let response = client
        .place_algo_order_with_domain_types(
            InstrumentId::from("BTC-USDT.OKX"),
            trade_mode,
            ClientOrderId::from("OSPOTBUY"),
            OrderSide::Buy,
            order_type,
            Quantity::from("0.01234567"),
            quote_quantity,
            Some(Price::from("51234.5")),
            Some(trigger_type),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
    let body = state.last_algo_order_body.lock().await.clone().unwrap();
    let mut expected = json!({
        "instId": "BTC-USDT", "tdMode": trade_mode.to_string().to_lowercase(), "side": "buy",
        "ordType": "conditional", "sz": "0.01234567", "algoClOrdId": "OSPOTBUY",
        "tgtCcy": if quote_quantity { "quote_ccy" } else { "base_ccy" },
        "tag": OKX_NAUTILUS_BROKER_ID,
        trigger_field: "51234.5", price_field: "-1", trigger_type_field: wire_feed,
    });

    if trade_mode != OKXTradeMode::Cash {
        expected["ccy"] = json!("USDT");
    }

    assert_eq!(response.algo_id, "12345");
    assert_eq!(body, expected);
}

#[rstest]
#[tokio::test]
async fn test_http_place_algo_order_cash_spot_buy_requires_trigger(
    #[values(OrderType::StopMarket, OrderType::MarketIfTouched)] order_type: OrderType,
) {
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(format!("http://{addr}")),
        60,
        0,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();
    let result = client
        .place_algo_order_with_domain_types(
            InstrumentId::from("BTC-USDT.OKX"),
            OKXTradeMode::Cash,
            ClientOrderId::from("OSPOTNOTRIGGER"),
            OrderSide::Buy,
            order_type,
            Quantity::from("0.01234567"),
            false,
            None,
            Some(TriggerType::LastPrice),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await;

    assert!(
        matches!(result, Err(OKXHttpError::ValidationError(ref detail))
        if detail == "OKX conditional orders require trigger_price")
    );
    assert_eq!(*state.last_algo_order_body.lock().await, None);
}

#[rstest]
#[case(
    "BTC-USDT.OKX",
    OrderSide::Sell,
    OrderType::StopMarket,
    true,
    TriggerType::LastPrice,
    "UNSUPPORTED_QUOTE_QUANTITY"
)]
#[case(
    "BTC-USDT.OKX",
    OrderSide::Buy,
    OrderType::TrailingStopMarket,
    false,
    TriggerType::LastPrice,
    "OKX Spot TRAILING_STOP_MARKET algo buys require quote quantity"
)]
#[case(
    "BTC-USDT.OKX",
    OrderSide::Buy,
    OrderType::StopLimit,
    true,
    TriggerType::LastPrice,
    "UNSUPPORTED_QUOTE_QUANTITY"
)]
#[case(
    "BTC-USDT-SWAP.OKX",
    OrderSide::Buy,
    OrderType::StopMarket,
    true,
    TriggerType::LastPrice,
    "UNSUPPORTED_QUOTE_QUANTITY"
)]
#[case(
    "BTC-USDT.OKX",
    OrderSide::Buy,
    OrderType::StopMarket,
    false,
    TriggerType::BidAsk,
    "OKX Spot STOP_MARKET algo orders do not support BID_ASK triggers"
)]
#[case(
    "BTC-USDT.OKX",
    OrderSide::Buy,
    OrderType::MarketIfTouched,
    false,
    TriggerType::MidPoint,
    "OKX Spot MARKET_IF_TOUCHED algo orders do not support MID_POINT triggers"
)]
#[tokio::test]
async fn test_http_place_algo_order_unsupported_terms_are_not_sent(
    #[case] instrument: &str,
    #[case] side: OrderSide,
    #[case] order_type: OrderType,
    #[case] quote_quantity: bool,
    #[case] trigger_type: TriggerType,
    #[case] reason: &str,
    #[values(OKXTradeMode::Cash, OKXTradeMode::Cross, OKXTradeMode::Isolated)]
    trade_mode: OKXTradeMode,
) {
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(format!("http://{addr}")),
        60,
        0,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();
    let result = client
        .place_algo_order_with_domain_types(
            InstrumentId::from(instrument),
            trade_mode,
            ClientOrderId::from("OSPOTSELL"),
            side,
            order_type,
            Quantity::from("12.34"),
            quote_quantity,
            Some(Price::from("51234.5")),
            Some(trigger_type),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await;

    let expected = if reason == "UNSUPPORTED_QUOTE_QUANTITY" || reason.ends_with("triggers") {
        reason.to_string()
    } else {
        format!("{reason} in {trade_mode} mode")
    };

    assert!(
        matches!(result, Err(OKXHttpError::ValidationError(ref detail)) if detail == &expected)
    );
    assert_eq!(*state.last_algo_order_body.lock().await, None);
}

#[rstest]
#[case(
    "BTC-USDT.OKX",
    OKXTradeMode::Cash,
    OrderSide::Sell,
    OrderType::StopMarket,
    false,
    "-1"
)]
#[case(
    "BTC-USDT.OKX",
    OKXTradeMode::Cash,
    OrderSide::Buy,
    OrderType::StopLimit,
    false,
    "50234.1"
)]
#[case(
    "BTC-USDT.OKX",
    OKXTradeMode::Cash,
    OrderSide::Buy,
    OrderType::LimitIfTouched,
    false,
    "50234.1"
)]
#[case(
    "BTC-USDT-SWAP.OKX",
    OKXTradeMode::Cross,
    OrderSide::Buy,
    OrderType::MarketIfTouched,
    false,
    "-1"
)]
#[case(
    "BTC-USDT.OKX",
    OKXTradeMode::Cash,
    OrderSide::Buy,
    OrderType::TrailingStopMarket,
    true,
    ""
)]
#[tokio::test]
async fn test_http_place_algo_order_preserves_algo_routes(
    #[case] instrument: &str,
    #[case] trade_mode: OKXTradeMode,
    #[case] side: OrderSide,
    #[case] order_type: OrderType,
    #[case] quote_quantity: bool,
    #[case] order_px: &str,
) {
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(format!("http://{addr}")),
        60,
        0,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();
    let instrument_id = InstrumentId::from(instrument);
    let trailing = order_type == OrderType::TrailingStopMarket;
    client
        .place_algo_order_with_domain_types(
            instrument_id,
            trade_mode,
            ClientOrderId::from("OPRESERVED"),
            side,
            order_type,
            Quantity::from("0.01234567"),
            quote_quantity,
            (!trailing).then(|| Price::from("51234.5")),
            Some(TriggerType::LastPrice),
            (!trailing).then(|| Price::from("50234.1")),
            None,
            None,
            None,
            trailing.then(|| "0.012".to_string()),
            None,
            trailing.then(|| Price::from("51234.5")),
        )
        .await
        .unwrap();
    let body = state.last_algo_order_body.lock().await.clone().unwrap();

    let expected = if trailing {
        json!({
            "instId": "BTC-USDT", "tdMode": "cash", "side": "buy",
            "ordType": "move_order_stop", "sz": "0.01234567", "algoClOrdId": "OPRESERVED",
            "triggerPxType": "last", "callbackRatio": "0.012", "activePx": "51234.5",
            "tag": OKX_NAUTILUS_BROKER_ID,
        })
    } else {
        json!({
            "instId": instrument_id.symbol.as_str(), "tdMode": if trade_mode == OKXTradeMode::Cash { "cash" } else { "cross" },
            "side": if side == OrderSide::Buy { "buy" } else { "sell" },
            "ordType": "trigger", "sz": "0.01234567", "algoClOrdId": "OPRESERVED",
            "triggerPx": "51234.5", "triggerPxType": "last", "orderPx": order_px,
            "tag": OKX_NAUTILUS_BROKER_ID,
        })
    };

    assert_eq!(body, expected);
}

#[rstest]
#[case(None, OrderSide::Sell, "net")]
#[case(Some(PositionSide::Long), OrderSide::Sell, "long")]
#[case(Some(PositionSide::Short), OrderSide::Buy, "short")]
#[tokio::test]
async fn test_http_place_algo_order_with_close_fraction_uses_conditional_close_order_payload(
    #[case] position_side: Option<PositionSide>,
    #[case] order_side: OrderSide,
    #[case] expected_side: &str,
) {
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let base_url = format!("http://{addr}");

    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    for instrument in load_swap_instruments_any() {
        client.cache_instrument(instrument);
    }

    let response = client
        .place_algo_order_with_domain_types(
            InstrumentId::from("BTC-USDT-SWAP.OKX"),
            OKXTradeMode::Cross,
            ClientOrderId::from("O-close-frac"),
            order_side,
            OrderType::StopMarket,
            Quantity::from("0.01"),
            false,
            Some(Price::from("50000")),
            Some(TriggerType::Default),
            None,
            None,
            position_side,
            Some("1".to_string()),
            None,
            None,
            None,
        )
        .await
        .unwrap();

    assert_eq!(response.algo_id, "12345");

    let body = state
        .last_algo_order_body
        .lock()
        .await
        .clone()
        .expect("expected algo order payload");

    assert_eq!(body["ordType"], "conditional");
    assert_eq!(body["closeFraction"], "1");
    assert_eq!(
        body.get("reduceOnly"),
        position_side.is_none().then_some(&json!(true))
    );
    assert_eq!(body["posSide"], expected_side);
    assert_eq!(
        body["side"],
        if order_side == OrderSide::Buy {
            "buy"
        } else {
            "sell"
        }
    );
    assert_eq!(body["slTriggerPx"], "50000");
    assert_eq!(body["slOrdPx"], "-1");
    assert_eq!(body["slTriggerPxType"], "last");
    assert!(body.get("sz").is_none());
    assert!(body.get("triggerPx").is_none());
    assert!(body.get("orderPx").is_none());
}

#[rstest]
#[case::limit_yes(false, "yes", "limit")]
#[case::post_only_no(true, "no", "post_only")]
#[tokio::test]
async fn test_http_place_event_order_omits_speed_bump(
    #[case] post_only: bool,
    #[case] outcome: &str,
    #[case] ord_type: &str,
) {
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(format!("http://{addr}")),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();
    let (instruments, _) = client
        .request_instruments(OKXInstrumentType::Events, None)
        .await
        .unwrap();
    let instrument_id = instruments[0].id();
    client.cache_instruments(&instruments);

    let response = client
        .place_order_with_domain_types(
            instrument_id,
            OKXTradeMode::Cash,
            ClientOrderId::from("Oeventhttp"),
            OrderSide::Buy,
            OrderType::Limit,
            Quantity::from("7"),
            Some(TimeInForce::Gtc),
            Some(Price::from("0.420")),
            Some(post_only),
            None,
            None,
            None,
            None,
            None,
            None,
            Some(outcome.to_string()),
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
    let body = state.last_order_body.lock().await.clone().unwrap();

    assert_eq!(response.ord_id, Some(Ustr::from("12345")));
    assert_eq!(
        body,
        serde_json::json!({
            "instId": instrument_id.symbol.as_str(),
            "tdMode": "cash",
            "clOrdId": "Oeventhttp",
            "tag": OKX_NAUTILUS_BROKER_ID,
            "side": "buy",
            "ordType": ord_type,
            "sz": "7",
            "px": "0.420",
            "outcome": outcome,
        })
    );
}

#[rstest]
#[case::limit(false)]
#[case::post_only(true)]
#[tokio::test]
async fn test_http_place_event_order_requires_outcome(#[case] post_only: bool) {
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(format!("http://{addr}")),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();
    let (instruments, _) = client
        .request_instruments(OKXInstrumentType::Events, None)
        .await
        .unwrap();
    let instrument_id = instruments[0].id();
    client.cache_instruments(&instruments);

    let error = client
        .place_order_with_domain_types(
            instrument_id,
            OKXTradeMode::Cash,
            ClientOrderId::from("Oeventhttp"),
            OrderSide::Buy,
            OrderType::Limit,
            Quantity::from("7"),
            Some(TimeInForce::Gtc),
            Some(Price::from("0.420")),
            Some(post_only),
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
        )
        .await
        .unwrap_err();

    match error {
        OKXHttpError::ValidationError(message) => {
            assert_eq!(message, "OKX event contract orders require `outcome`");
        }
        other => panic!("Expected outcome validation error, was {other:?}"),
    }

    assert_eq!(*state.last_order_body.lock().await, None);
}

#[rstest]
#[case::option("http_get_instruments_option.json", OKXTradeMode::Cross)]
#[case::spot("http_get_instruments_spot.json", OKXTradeMode::Cash)]
#[case::swap("http_get_instruments_swap.json", OKXTradeMode::Cross)]
#[tokio::test]
async fn test_http_place_limit_fok_order_uses_fok_on_wire(
    #[case] fixture: &str,
    #[case] td_mode: OKXTradeMode,
) {
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(format!("http://{addr}")),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();
    let instruments = load_instruments_from(fixture);
    let instrument_id = instruments[0].id();
    client.cache_instruments(&instruments);

    let response = client
        .place_order_with_domain_types(
            instrument_id,
            td_mode,
            ClientOrderId::from("Ofokwire002"),
            OrderSide::Buy,
            OrderType::Limit,
            Quantity::from("3"),
            Some(TimeInForce::Fok),
            Some(Price::from("0.0002")),
            Some(false),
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
        )
        .await
        .unwrap();
    let body = state.last_order_body.lock().await.clone().unwrap();
    let mut expected = json!({
        "instId": instrument_id.symbol.as_str(),
        "tdMode": td_mode,
        "clOrdId": "Ofokwire002",
        "tag": OKX_NAUTILUS_BROKER_ID,
        "side": "buy",
        "ordType": "fok",
        "sz": "3",
        "px": "0.0002",
    });

    if td_mode == OKXTradeMode::Cross {
        expected["posSide"] = json!("net");
    }

    assert_eq!(response.ord_id, Some(Ustr::from("12345")));
    assert_eq!(body, expected);
}

#[rstest]
#[tokio::test]
async fn test_http_place_order_with_attached_tp_sl_uses_single_oco_payload() {
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let base_url = format!("http://{addr}");

    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    for instrument in load_swap_instruments_any() {
        client.cache_instrument(instrument);
    }

    let response = client
        .place_order_with_domain_types(
            InstrumentId::from("ETH-USDT-SWAP.OKX"),
            OKXTradeMode::Cross,
            ClientOrderId::from("O-bracket-entry"),
            OrderSide::Buy,
            OrderType::Market,
            Quantity::from("0.01"),
            None,
            None,
            None,
            None,
            None,
            None,
            Some(vec![OKXAttachAlgoOrdRequest {
                attach_algo_cl_ord_id: Some("O-bracket-sl".to_string()),
                sl_trigger_px: Some("39000.00".to_string()),
                sl_ord_px: Some("-1".to_string()),
                sl_trigger_px_type: Some(OKXTriggerType::Last),
                tp_trigger_px: Some("41000.00".to_string()),
                tp_ord_px: Some("-1".to_string()),
                tp_trigger_px_type: Some(OKXTriggerType::Last),
                callback_ratio: None,
                callback_spread: None,
                active_px: None,
                new_callback_ratio: None,
                new_callback_spread: None,
                new_active_px: None,
            }]),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();

    assert_eq!(response.ord_id, Some(Ustr::from("12345")));

    let body = state
        .last_order_body
        .lock()
        .await
        .clone()
        .expect("expected order payload");

    assert_eq!(body["instId"], "ETH-USDT-SWAP");
    assert_eq!(body["tdMode"], "cross");
    assert_eq!(body["clOrdId"], "O-bracket-entry");
    assert_eq!(body["side"], "buy");
    assert_eq!(body["ordType"], "market");
    assert_eq!(body["sz"], "0.01");

    let attach_algo_ords = body["attachAlgoOrds"]
        .as_array()
        .expect("expected attachAlgoOrds array");
    assert_eq!(attach_algo_ords.len(), 1);
    assert_eq!(attach_algo_ords[0]["attachAlgoClOrdId"], "O-bracket-sl");
    assert_eq!(attach_algo_ords[0]["slTriggerPx"], "39000.00");
    assert_eq!(attach_algo_ords[0]["slOrdPx"], "-1");
    assert_eq!(attach_algo_ords[0]["tpTriggerPx"], "41000.00");
    assert_eq!(attach_algo_ords[0]["tpOrdPx"], "-1");
}

// Note: place_algo_order and cancel_algo_order are on OKXHttpClient (not Raw),
// and will be tested via WebSocket client tests instead.

#[rstest]
#[tokio::test]
async fn test_http_set_position_mode_requires_credentials() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");

    let client = OKXRawHttpClient::new(
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let params = SetPositionModeParamsBuilder::default()
        .pos_mode(OKXPositionMode::LongShortMode)
        .build()
        .unwrap();

    let result = client.set_position_mode(params).await;
    match result {
        Err(OKXHttpError::MissingCredentials) => {}
        other => panic!("expected MissingCredentials error: {other:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_http_set_position_mode_returns_response() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");

    let client = OKXRawHttpClient::with_credentials(
        "test_key".to_string(),
        "test_secret".to_string(),
        "test_passphrase".to_string(),
        base_url,
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let params = SetPositionModeParamsBuilder::default()
        .pos_mode(OKXPositionMode::LongShortMode)
        .build()
        .unwrap();

    let response = client.set_position_mode(params).await.unwrap();

    assert!(!response.is_empty());
}

#[rstest]
#[tokio::test]
async fn test_http_get_position_tiers_returns_data() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");

    let params = GetPositionTiersParamsBuilder::default()
        .inst_type(OKXInstrumentType::Spot)
        .inst_id("BTC-USDT")
        .build()
        .unwrap();
    let client = OKXRawHttpClient::with_credentials(
        "test_key".to_string(),
        "test_secret".to_string(),
        "test_passphrase".to_string(),
        base_url,
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let tiers = client.get_position_tiers(params).await.unwrap();

    assert!(!tiers.is_empty());
    assert_eq!(tiers[0].inst_id, Ustr::from("BTC-USDT"));
}

async fn trade_fee_client(
    state: Arc<TestServerState>,
    environment: OKXEnvironment,
) -> OKXRawHttpClient {
    let addr = start_test_server(state).await;
    OKXRawHttpClient::with_credentials(
        "test_key".to_string(),
        "test_secret".to_string(),
        "passphrase".to_string(),
        format!("http://{addr}"),
        5,
        0,
        1,
        1,
        environment,
        None,
    )
    .unwrap()
}

#[rstest]
#[case::unscoped(OKXInstrumentType::Spot, None, None, None, None, "instType=SPOT")]
#[case::spot(
    OKXInstrumentType::Spot,
    Some("BTC-USDT"),
    None,
    None,
    None,
    "instType=SPOT&instId=BTC-USDT"
)]
#[case::margin(
    OKXInstrumentType::Margin,
    Some("BTC-USDT"),
    None,
    None,
    None,
    "instType=MARGIN&instId=BTC-USDT"
)]
#[case::swap(
    OKXInstrumentType::Swap,
    None,
    Some("BTC-USD"),
    None,
    None,
    "instType=SWAP&instFamily=BTC-USD"
)]
#[case::futures(
    OKXInstrumentType::Futures,
    None,
    Some("BTC-USD"),
    None,
    None,
    "instType=FUTURES&instFamily=BTC-USD"
)]
#[case::option(
    OKXInstrumentType::Option,
    None,
    Some("BTC-USD"),
    None,
    None,
    "instType=OPTION&instFamily=BTC-USD"
)]
#[case::group(
    OKXInstrumentType::Spot,
    None,
    None,
    Some("1"),
    None,
    "instType=SPOT&groupId=1"
)]
#[case::events_group(
    OKXInstrumentType::Events,
    None,
    None,
    Some("0"),
    None,
    "instType=EVENTS&groupId=0"
)]
#[case::legacy(
    OKXInstrumentType::Swap,
    None,
    Some("BTC-USD"),
    None,
    Some("BTC-USD"),
    "instType=SWAP&uly=BTC-USD&instFamily=BTC-USD"
)]
#[tokio::test]
async fn test_http_trade_fee_authenticated_scoped_request(
    #[case] inst_type: OKXInstrumentType,
    #[case] inst_id: Option<&str>,
    #[case] inst_family: Option<&str>,
    #[case] group_id: Option<&str>,
    #[case] uly: Option<&str>,
    #[case] expected_query: &str,
    #[values(OKXEnvironment::Live, OKXEnvironment::Demo)] environment: OKXEnvironment,
) {
    let state = Arc::new(TestServerState::default());
    let client = trade_fee_client(state.clone(), environment).await;
    let mut builder = GetTradeFeeParamsBuilder::default();
    builder.inst_type(inst_type);
    if let Some(value) = inst_id {
        builder.inst_id(value);
    }

    if let Some(value) = inst_family {
        builder.inst_family(value);
    }

    if let Some(value) = group_id {
        builder.group_id(value);
    }

    if let Some(value) = uly {
        builder.uly(value);
    }

    let fees = client
        .get_trade_fee(builder.build().unwrap())
        .await
        .unwrap();

    assert_eq!(fees.len(), 1);
    assert_eq!(fees[0].maker, "-0.0008");
    assert_eq!(fees[0].taker, "-0.001");
    assert!(fees[0].fee_group.is_empty());
    let (headers, uri, body) = state.trade_fee_request.lock().await.clone().unwrap();
    assert_eq!(uri.path(), "/api/v5/account/trade-fee");
    assert_eq!(uri.query(), Some(expected_query));
    assert!(body.is_empty());
    assert!(has_auth_headers(&headers));
    assert_eq!(headers["ok-access-key"], "test_key");
    assert_eq!(headers["ok-access-passphrase"], "passphrase");
    assert_eq!(
        headers
            .get("x-simulated-trading")
            .map(|value| value.to_str().unwrap()),
        (environment == OKXEnvironment::Demo).then_some("1"),
    );
    let timestamp = headers["ok-access-timestamp"].to_str().unwrap();
    assert_eq!(
        timestamp,
        format!("{:.3}", timestamp.parse::<Timestamp>().unwrap())
    );

    let credential = Credential::new(
        "test_key".to_string(),
        "test_secret".to_string(),
        "passphrase".to_string(),
    );

    assert_eq!(
        headers["ok-access-sign"],
        credential.sign_bytes(
            timestamp,
            "GET",
            uri.path_and_query().unwrap().as_str(),
            None
        ),
    );
}

#[rstest]
#[case::instrument(Some("BTC-USDT"), None)]
#[case::family(None, Some("BTC-USD"))]
#[case::both(Some("BTC-USDT"), Some("BTC-USD"))]
#[tokio::test]
async fn test_http_trade_fee_rejects_conflicting_scope_before_request(
    #[case] inst_id: Option<&str>,
    #[case] inst_family: Option<&str>,
) {
    let state = Arc::new(TestServerState::default());
    let client = trade_fee_client(state.clone(), OKXEnvironment::Demo).await;
    let mut params = GetTradeFeeParamsBuilder::default()
        .inst_type(OKXInstrumentType::Spot)
        .group_id("1")
        .build()
        .unwrap();
    params.inst_id = inst_id.map(str::to_string);
    params.inst_family = inst_family.map(str::to_string);

    let result = client.get_trade_fee(params).await;

    assert!(matches!(result, Err(OKXHttpError::ValidationError(_))));
    assert!(state.trade_fee_request.lock().await.is_none());
}

#[tokio::test]
async fn test_http_trade_fee_documented_response() {
    let state = Arc::new(TestServerState::default());
    *state.trade_fee_response.lock().await = Some(
        serde_json::from_str(include_str!(
            "../../test_data/http_get_trade_fee_grouped_response.json"
        ))
        .unwrap(),
    );
    let client = trade_fee_client(state, OKXEnvironment::Demo).await;
    let params = GetTradeFeeParamsBuilder::default()
        .inst_type(OKXInstrumentType::Spot)
        .build()
        .unwrap();

    let fees = client.get_trade_fee(params).await.unwrap();

    assert_eq!(fees.len(), 1);
    let fee = &fees[0];
    assert_eq!(fee.level, OKXVipLevel::Vip1);
    assert_eq!(fee.inst_type, OKXInstrumentType::Spot);
    assert_eq!(fee.category, "1");
    assert_eq!(fee.ts, 1_763_979_985_847);
    assert_eq!(fee.maker, "-0.0008");
    assert_eq!(fee.taker, "-0.001");
    assert!(fee.maker_u.is_empty());
    assert!(fee.taker_u.is_empty());
    assert!(fee.delivery.is_empty());
    assert!(fee.exercise.is_empty());
    assert!(fee.settle.is_empty());
    assert_eq!(fee.rpi_maker, None);
    assert_eq!(fee.fee_group.len(), 1);
    let group = &fee.fee_group[0];
    assert_eq!(group.group_id, "1");
    assert_eq!(
        group.maker,
        Some(Decimal::from_str_exact("-0.0008").unwrap())
    );
    assert_eq!(
        group.taker,
        Some(Decimal::from_str_exact("-0.001").unwrap())
    );
    assert_eq!(
        group.rpi_maker,
        Some(Decimal::from_str_exact("-0.0008").unwrap())
    );
    assert_eq!(
        group.elp_maker,
        Some(Decimal::from_str_exact("-0.0008").unwrap())
    );
}

#[rstest]
#[case::rpi_only(Some("-0.00015"), None)]
#[case::elp_only(None, Some("-0.00016"))]
#[case::both_equal(Some("-0.00015"), Some("-0.00015"))]
#[case::both_distinct(Some("-0.00015"), Some("-0.00016"))]
#[case::empty_rpi(Some(""), Some("-0.00016"))]
#[case::empty_elp(Some("-0.00015"), Some(""))]
#[tokio::test]
async fn test_http_trade_fee_grouped_response_without_legacy_scalars(
    #[case] rpi: Option<&str>,
    #[case] elp: Option<&str>,
) {
    let state = Arc::new(TestServerState::default());
    let mut response: Value = serde_json::from_str(include_str!(
        "../../test_data/http_get_trade_fee_grouped_response.json"
    ))
    .unwrap();
    let fee = response["data"][0].as_object_mut().unwrap();

    // Derive grouped-only and edge-rate cases from the documented response
    for field in [
        "maker",
        "taker",
        "makerU",
        "takerU",
        "makerUSDC",
        "takerUSDC",
    ] {
        fee.remove(field);
    }

    let groups = fee.get_mut("feeGroup").unwrap().as_array_mut().unwrap();
    let first_group = groups[0].as_object_mut().unwrap();
    first_group.insert("maker".to_string(), json!("0.0002"));
    first_group.remove("rpiMaker");
    first_group.remove("elpMaker");
    if let Some(value) = rpi {
        first_group.insert("rpiMaker".to_string(), json!(value));
    }

    if let Some(value) = elp {
        first_group.insert("elpMaker".to_string(), json!(value));
    }

    groups.push(json!({"groupId": "2", "maker": "0", "taker": "", "rpiMaker": ""}));
    *state.trade_fee_response.lock().await = Some(response);
    let client = trade_fee_client(state, OKXEnvironment::Demo).await;
    let params = GetTradeFeeParamsBuilder::default()
        .inst_type(OKXInstrumentType::Spot)
        .build()
        .unwrap();

    let fees = client.get_trade_fee(params).await.unwrap();

    assert_eq!(fees.len(), 1);
    let fee = &fees[0];
    assert!(fee.maker.is_empty());
    assert!(fee.taker.is_empty());
    assert!(fee.maker_u.is_empty());
    assert!(fee.taker_u.is_empty());
    assert_eq!(fee.fee_group.len(), 2);
    let first = &fee.fee_group[0];
    assert_eq!(first.group_id, "1");
    assert_eq!(
        first.maker,
        Some(Decimal::from_str_exact("0.0002").unwrap())
    );
    assert_eq!(
        first.taker,
        Some(Decimal::from_str_exact("-0.001").unwrap())
    );
    assert_eq!(
        first.rpi_maker,
        rpi.filter(|value| !value.is_empty())
            .map(|value| Decimal::from_str_exact(value).unwrap())
    );
    assert_eq!(
        first.elp_maker,
        elp.filter(|value| !value.is_empty())
            .map(|value| Decimal::from_str_exact(value).unwrap())
    );
    let second = &fee.fee_group[1];
    assert_eq!(second.group_id, "2");
    assert_eq!(second.maker, Some(Decimal::ZERO));
    assert_eq!(second.taker, None);
    assert_eq!(second.rpi_maker, None);
    assert_eq!(second.elp_maker, None);
}

#[rstest]
#[tokio::test]
async fn test_http_get_trade_fee_requires_credentials() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");

    let client = OKXRawHttpClient::new(
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let params = GetTradeFeeParamsBuilder::default()
        .inst_type(OKXInstrumentType::Spot)
        .uly("")
        .inst_family("")
        .build()
        .unwrap();

    let result = client.get_trade_fee(params).await;
    match result {
        Err(OKXHttpError::MissingCredentials) => {}
        other => panic!("expected MissingCredentials error: {other:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_http_get_trade_fee_returns_data() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");

    let params = GetTradeFeeParamsBuilder::default()
        .inst_type(OKXInstrumentType::Spot)
        .uly("")
        .inst_family("")
        .build()
        .unwrap();
    let client = OKXRawHttpClient::with_credentials(
        "test_key".to_string(),
        "test_secret".to_string(),
        "test_passphrase".to_string(),
        base_url,
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let fees = client.get_trade_fee(params).await.unwrap();

    assert!(!fees.is_empty());
    assert_eq!(fees[0].inst_type, OKXInstrumentType::Spot);
}

#[rstest]
#[tokio::test]
async fn test_http_get_positions_requires_credentials() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");

    let client = OKXRawHttpClient::new(
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let params = GetPositionsParamsBuilder::default().build().unwrap();

    let result = client.get_positions(params).await;
    match result {
        Err(OKXHttpError::MissingCredentials) => {}
        other => panic!("expected MissingCredentials error: {other:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_http_get_positions_returns_data() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");

    let params = GetPositionsParamsBuilder::default().build().unwrap();
    let client = OKXRawHttpClient::with_credentials(
        "test_key".to_string(),
        "test_secret".to_string(),
        "test_passphrase".to_string(),
        base_url,
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let positions = client.get_positions(params).await.unwrap();

    assert!(!positions.is_empty());
    assert_eq!(positions[0].inst_id, Ustr::from("BTC-USDT-SWAP"));
}

#[rstest]
#[case("5.00", "2.00", None, "30000")]
#[case("0.00", "2.00", Some("2.00"), "31000")]
#[case("5.00", "0.00", Some("5.00"), "30000")]
#[case("0.00", "0.00", Some("0.00"), "30000")]
#[tokio::test]
async fn test_http_position_reports_reject_mixed_margin_legs(
    #[case] isolated_qty: &str,
    #[case] cross_qty: &str,
    #[case] expected_qty: Option<&str>,
    #[case] expected_price: &str,
) {
    let state = Arc::new(TestServerState::default());
    let mut payload = load_test_data("http_get_positions_long_short.json");
    let mut isolated = payload["data"][0].clone();
    isolated["pos"] = serde_json::json!(isolated_qty);
    let mut cross = isolated.clone();
    cross["pos"] = serde_json::json!(cross_qty);
    cross["mgnMode"] = serde_json::json!("cross");
    cross["posId"] = serde_json::json!("98765");
    cross["avgPx"] = serde_json::json!("31000");
    payload["data"] = serde_json::json!([isolated, cross]);
    *state.positions_response.lock().await = Some(payload);
    let address = start_test_server(state).await;
    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(format!("http://{address}")),
        5,
        0,
        1,
        1,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    for instrument in load_swap_instruments_any() {
        client.cache_instrument(instrument);
    }

    let account_id = AccountId::from("OKX-001");
    let instrument_id = InstrumentId::from("BTC-USDT-SWAP.OKX");
    let result = client
        .request_position_status_reports(
            account_id,
            Some(OKXInstrumentType::Swap),
            Some(instrument_id),
        )
        .await;

    if let Some(qty) = expected_qty {
        let reports = result.unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].account_id, account_id);
        assert_eq!(reports[0].instrument_id, instrument_id);
        assert_eq!(
            reports[0].venue_position_id,
            Some(PositionId::from("BTC-USDT-SWAP.OKX-LONG"))
        );
        assert_eq!(reports[0].position_side, PositionSide::Long);
        assert_eq!(reports[0].quantity, Quantity::from(qty));
        assert_eq!(
            reports[0].avg_px_open,
            Some(expected_price.parse::<Decimal>().unwrap())
        );
    } else {
        assert_eq!(
            result.unwrap_err().to_string(),
            "Multiple OKX positions map to BTC-USDT-SWAP.OKX-LONG; mixed margin modes are not supported"
        );
    }
}

#[rstest]
#[tokio::test]
async fn test_http_request_position_status_reports_preserves_long_short_legs() {
    let state = Arc::new(TestServerState::default());
    *state.positions_response.lock().await =
        Some(load_test_data("http_get_positions_long_short.json"));
    let addr = start_test_server(state).await;
    let base_url = format!("http://{addr}");
    let account_id = AccountId::new("OKX-001");
    let instrument_id = InstrumentId::from("BTC-USDT-SWAP.OKX");
    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    for instrument in load_swap_instruments_any() {
        client.cache_instrument(instrument);
    }

    let reports = client
        .request_position_status_reports(account_id, Some(OKXInstrumentType::Swap), None)
        .await
        .unwrap();

    assert_eq!(reports.len(), 2);
    assert_eq!(reports[0].account_id, account_id);
    assert_eq!(reports[0].instrument_id, instrument_id);
    assert_eq!(reports[0].position_side, PositionSide::Long);
    assert_eq!(reports[0].quantity, Quantity::from("5.00"));
    assert_eq!(
        reports[0].signed_decimal_qty,
        rust_decimal_macros::dec!(5.00)
    );
    assert_eq!(
        reports[0].venue_position_id,
        Some(PositionId::new("BTC-USDT-SWAP.OKX-LONG")),
    );
    assert_eq!(
        reports[0].avg_px_open,
        Some(rust_decimal_macros::dec!(30000)),
    );
    assert_eq!(
        reports[0].ts_last,
        UnixNanos::from(1_622_559_930_237_000_000),
    );

    assert_eq!(reports[1].account_id, account_id);
    assert_eq!(reports[1].instrument_id, instrument_id);
    assert_eq!(reports[1].position_side, PositionSide::Short);
    assert_eq!(reports[1].quantity, Quantity::from("2.00"));
    assert_eq!(
        reports[1].signed_decimal_qty,
        rust_decimal_macros::dec!(-2.00),
    );
    assert_eq!(
        reports[1].venue_position_id,
        Some(PositionId::new("BTC-USDT-SWAP.OKX-SHORT")),
    );
    assert_eq!(
        reports[1].avg_px_open,
        Some(rust_decimal_macros::dec!(31000)),
    );
    assert_eq!(
        reports[1].ts_last,
        UnixNanos::from(1_622_559_931_237_000_000),
    );
    assert_eq!(reports[0].ts_init, reports[1].ts_init);
}

#[rstest]
#[tokio::test]
async fn test_http_get_fills_requires_credentials() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");

    let client = OKXRawHttpClient::new(
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let params = GetTransactionDetailsParamsBuilder::default()
        .build()
        .unwrap();

    let result = client.get_fills(params).await;
    match result {
        Err(OKXHttpError::MissingCredentials) => {}
        other => panic!("expected MissingCredentials error: {other:?}"),
    }
}

#[rstest]
#[case::recent(false, "/api/v5/trade/fills")]
#[case::extended(true, "/api/v5/trade/fills-history")]
#[tokio::test]
async fn test_http_get_fills_returns_data(#[case] extended: bool, #[case] path: &str) {
    let mut row = load_test_data("http_transaction_detail.json");
    row["fillTime"] = json!("1625097599990");

    let router = Router::new().route(
        path,
        get(move |headers: HeaderMap| {
            let response = okx_response(std::slice::from_ref(&row));

            async move {
                assert!(has_auth_headers(&headers));
                Json(response)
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

    let params = GetTransactionDetailsParamsBuilder::default()
        .build()
        .unwrap();
    let client = OKXRawHttpClient::with_credentials(
        "test_key".to_string(),
        "test_secret".to_string(),
        "test_passphrase".to_string(),
        format!("http://{addr}"),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let fills = if extended {
        client.get_fills_history(params).await.unwrap()
    } else {
        client.get_fills(params).await.unwrap()
    };

    let [fill] = fills.as_slice() else {
        panic!("expected one transaction detail");
    };

    assert_eq!(fill.trade_id.as_str(), "123456789");
    assert_eq!(fill.ts, 1_625_097_600_000);
    assert!(
        serde_json::to_value(fill)
            .unwrap()
            .get("fillTime")
            .is_none()
    );
}

// Error Handling Tests

#[rstest]
#[tokio::test]
async fn test_http_network_error_connection_closed() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test listener");
    let addr = listener.local_addr().expect("test listener address");
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept test connection");
        drop(stream);
    });

    let base_url = format!("http://{addr}");

    let client = OKXRawHttpClient::new(
        Some(base_url),
        1,
        0,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let params = GetInstrumentsParamsBuilder::default()
        .inst_type(OKXInstrumentType::Spot)
        .build()
        .unwrap();

    let result = client.get_instruments(params).await;

    server.await.expect("test server task");

    assert!(result.is_err());

    match result {
        Err(OKXHttpError::HttpClientError(HttpClientError::TransportError(_))) => {}
        other => panic!("expected transport error: {other:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_http_okx_error_response() {
    let router = Router::new().route(
        "/api/v5/public/instruments",
        get(|| async {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "code": "51000",
                    "msg": "Parameter instType can not be empty",
                    "data": [],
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

    wait_for_server(addr, "/api/v5/public/instruments").await;

    let base_url = format!("http://{addr}");
    let client = OKXRawHttpClient::new(
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let params = GetInstrumentsParamsBuilder::default()
        .inst_type(OKXInstrumentType::Spot)
        .build()
        .unwrap();

    let result = client.get_instruments(params).await;

    assert!(result.is_err());

    match result {
        Err(OKXHttpError::OkxError {
            error_code,
            message,
        }) => {
            assert_eq!(error_code, "51000");
            assert!(message.contains("instType"));
        }
        other => panic!("expected OkxError: {other:?}"),
    }
}

#[rstest]
#[case::permanent("51000", "Parameter state error", false)]
#[case::retryable("50013", "System busy, please try again later", true)]
#[tokio::test]
async fn test_place_order_venue_error_preserves_submit_retry_gate(
    #[case] response_code: &'static str,
    #[case] response_message: &'static str,
    #[case] retryable: bool,
) {
    let attempt_count = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&attempt_count);
    let route_response_code = response_code.to_string();
    let route_response_message = response_message.to_string();

    let router = Router::new().route(
        "/api/v5/trade/order",
        post(move || {
            let counter = Arc::clone(&counter);
            let response_code = route_response_code.clone();
            let response_message = route_response_message.clone();

            async move {
                counter.fetch_add(1, Ordering::SeqCst);

                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({
                        "code": response_code,
                        "msg": response_message,
                        "data": [],
                    })),
                )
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

    wait_for_server(addr, "/api/v5/trade/order").await;

    let base_url = format!("http://{addr}");
    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(base_url),
        2,
        3,
        1,
        1,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let request = OKXPlaceOrderRequest {
        inst_id: "BTC-USDT-SWAP".to_string(),
        td_mode: OKXTradeMode::Cross,
        ccy: None,
        cl_ord_id: Some("Oplaceorderretrycounte".to_string()),
        tag: None,
        side: OKXSide::Sell,
        pos_side: None,
        ord_type: OKXOrderType::Limit,
        sz: "1".to_string(),
        px: Some("65000.1".to_string()),
        px_usd: None,
        px_vol: None,
        reduce_only: None,
        tgt_ccy: None,
        trade_quote_ccy: None,
        attach_algo_ords: None,
        outcome: None,
        slippage_pct: None,
        rpi_taker_access: None,
        rpi_px_round: None,
    };

    let error = client.place_order(request).await.unwrap_err();

    assert_eq!(
        attempt_count.load(Ordering::SeqCst),
        1,
        "order placement must be sent once; a retry could double-place the order"
    );

    match (&error, retryable) {
        (OKXHttpError::RetryableOkxError { error_code, .. }, true)
        | (OKXHttpError::OkxError { error_code, .. }, false) => {
            assert_eq!(error_code, response_code);
        }
        _ => panic!("unexpected OKX error classification: {error:?}"),
    }

    let expected = if retryable {
        CommandFailure::Ambiguous(error.to_string())
    } else {
        CommandFailure::VenueRejected(error.to_string())
    };

    assert_eq!(classify_okx_http_failure(&error), expected);
}

#[rstest]
#[case::regular("/api/v5/trade/amend-order")]
#[case::batch("/api/v5/trade/amend-batch-orders")]
#[case::algo("/api/v5/trade/amend-algos")]
#[tokio::test]
async fn test_amend_order_preserves_ambiguous_first_attempt(
    #[case] path: &str,
    #[values(false, true)] lose_response: bool,
) {
    let attempt_count = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&attempt_count);
    let router = Router::new().route(
        path,
        post(move || {
            let counter = Arc::clone(&counter);
            async move {
                if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                    if lose_response {
                        return std::future::pending().await;
                    }

                    (
                        StatusCode::GATEWAY_TIMEOUT,
                        Json(json!({"code": "50004", "msg": "timeout", "data": []})),
                    )
                } else {
                    (
                        StatusCode::BAD_REQUEST,
                        Json(json!({"code": "51503", "msg": "order already filled", "data": []})),
                    )
                }
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let client = OKXHttpClient::with_credentials(
        Some("test_key".into()),
        Some("test_secret".into()),
        Some("test_passphrase".into()),
        Some(format!("http://{addr}")),
        1,
        3,
        1,
        1,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let request = OKXAmendOrderRequest {
        inst_id: "BTC-USDT-SWAP".to_string(),
        ord_id: Some("7003".to_string()),
        new_px: Some("54000.0".to_string()),
        ..Default::default()
    };

    let error = match path {
        "/api/v5/trade/amend-order" => client.amend_order(request).await.unwrap_err(),
        "/api/v5/trade/amend-batch-orders" => client.amend_orders(vec![request]).await.unwrap_err(),
        _ => client
            .amend_algo_order_with_domain_types(
                InstrumentId::from("BTC-USDT-SWAP.OKX"),
                "7003".into(),
                Some(Price::from("54000.0")),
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
            )
            .await
            .unwrap_err(),
    };

    assert_eq!(attempt_count.load(Ordering::SeqCst), 1);

    if lose_response {
        assert!(matches!(
            error,
            OKXHttpError::HttpClientError(HttpClientError::TimeoutError(_))
                | OKXHttpError::OperationTimeout { timeout_ms: 1_000 }
        ));
    } else {
        assert_eq!(error.to_string(), "Temporary OKX error 50004: timeout");
    }

    assert_eq!(
        classify_okx_http_failure(&error),
        CommandFailure::Ambiguous(error.to_string())
    );
    server.abort();
}

#[rstest]
#[case::algo("/api/v5/trade/cancel-algos")]
#[case::advance_algo("/api/v5/trade/cancel-advance-algos")]
#[case::spread("/api/v5/sprd/cancel-order")]
#[case::spread_mass("/api/v5/sprd/mass-cancel")]
#[tokio::test]
async fn test_cancel_http_commands_send_once_on_transient_failure(
    #[case] path: &'static str,
    #[values(None, Some(429), Some(503))] status: Option<u16>,
) {
    let attempts = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&attempts);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let received = read_post_request(&mut stream).await;
            let request_line = format!("POST {path} HTTP/1.1\r\n");
            assert!(received.starts_with(request_line.as_bytes()));
            counter.fetch_add(1, Ordering::SeqCst);

            if let Some(status) = status {
                let response = format!(
                    "HTTP/1.1 {status} Transient failure\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        }
    });

    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(format!("http://{addr}")),
        2,
        2,
        1,
        1,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let request = OKXCancelAlgoOrderRequest {
        inst_id: "BTC-USDT-SWAP".to_string(),
        inst_id_code: None,
        algo_id: Some("7003".to_string()),
        algo_cl_ord_id: None,
    };

    let error = match path {
        "/api/v5/trade/cancel-algos" => client.cancel_algo_orders(vec![request]).await.unwrap_err(),
        "/api/v5/trade/cancel-advance-algos" => client
            .cancel_advance_algo_orders(vec![request])
            .await
            .unwrap_err(),
        "/api/v5/sprd/cancel-order" => client
            .cancel_spread_order(OKXCancelSpreadOrderRequest {
                ord_id: Some("7004".to_string()),
                cl_ord_id: None,
            })
            .await
            .unwrap_err(),
        "/api/v5/sprd/mass-cancel" => client
            .cancel_all_spread_orders(InstrumentId::from("BTC-USDT_BTC-USDT-SWAP.OKX"))
            .await
            .unwrap_err(),
        _ => unreachable!(),
    };

    server.abort();
    assert_eq!(attempts.load(Ordering::SeqCst), 1);

    match (&error, status) {
        (OKXHttpError::HttpClientError(HttpClientError::TransportError(_)), None) => {}
        (
            OKXHttpError::RetryableStatus {
                status: actual,
                body,
                retry_after,
            },
            Some(expected),
        ) => {
            assert_eq!(actual.as_u16(), expected);
            assert_eq!(body, "");
            assert_eq!(*retry_after, None);
        }
        _ => panic!("unexpected failure: {error:?}"),
    }

    assert_eq!(
        classify_okx_http_failure(&error),
        CommandFailure::Ambiguous(error.to_string())
    );
}

#[rstest]
#[tokio::test]
async fn test_place_order_truncated_response_is_ambiguous_transport_failure() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let received = read_post_request(&mut stream).await;

        assert!(received.starts_with(b"POST /api/v5/trade/order HTTP/1.1\r\n"));
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 128\r\n\
                  connection: close\r\n\r\n{\"code\":\"0\"",
            )
            .await
            .unwrap();
    });

    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(format!("http://{addr}")),
        2,
        3,
        1,
        1,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let request = OKXPlaceOrderRequest {
        inst_id: "BTC-USDT-SWAP".to_string(),
        td_mode: OKXTradeMode::Cross,
        ccy: None,
        cl_ord_id: Some("Otruncatedresponse000001".to_string()),
        tag: None,
        side: OKXSide::Sell,
        pos_side: None,
        ord_type: OKXOrderType::Limit,
        sz: "1".to_string(),
        px: Some("65000.1".to_string()),
        px_usd: None,
        px_vol: None,
        reduce_only: None,
        tgt_ccy: None,
        trade_quote_ccy: None,
        attach_algo_ords: None,
        outcome: None,
        slippage_pct: None,
        rpi_taker_access: None,
        rpi_px_round: None,
    };

    let error = client.place_order(request).await.unwrap_err();
    server.await.unwrap();

    assert!(matches!(
        &error,
        OKXHttpError::HttpClientError(HttpClientError::TransportError(_))
    ));
    assert!(matches!(
        classify_okx_http_failure(&error),
        CommandFailure::Ambiguous(_)
    ));
}

async fn read_post_request(stream: &mut TcpStream) -> Vec<u8> {
    let mut received = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        let count = stream.read(&mut buffer).await.unwrap();
        assert_ne!(count, 0, "request ended before its declared body");
        received.extend_from_slice(&buffer[..count]);

        let Some(header_end) = received.windows(4).position(|window| window == b"\r\n\r\n") else {
            continue;
        };

        let headers = std::str::from_utf8(&received[..header_end]).unwrap();

        let content_length = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().unwrap())
            })
            .unwrap();

        if received.len() >= header_end + 4 + content_length {
            break;
        }
    }

    received
}

#[rstest]
#[tokio::test]
async fn test_http_okx_error_falls_back_to_s_msg_on_http_200() {
    let router = Router::new().route(
        "/api/v5/account/set-position-mode",
        post(|headers: HeaderMap| async move {
            if !has_auth_headers(&headers) {
                return (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({
                        "code": "401",
                        "msg": "Missing authentication headers",
                        "data": [],
                    })),
                )
                    .into_response();
            }

            Json(json!({
                "code": "1",
                "msg": "",
                "data": [{
                    "sCode": "51000",
                    "sMsg": "Parameter triggerPx error",
                }],
            }))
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

    wait_for_server(addr, "/api/v5/account/set-position-mode").await;

    let base_url = format!("http://{addr}");
    let client = OKXRawHttpClient::with_credentials(
        "test_key".to_string(),
        "test_secret".to_string(),
        "test_passphrase".to_string(),
        base_url,
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let params = SetPositionModeParamsBuilder::default()
        .pos_mode(OKXPositionMode::LongShortMode)
        .build()
        .unwrap();
    let result = client.set_position_mode(params).await;
    match result {
        Err(OKXHttpError::OkxError {
            error_code,
            message,
        }) => {
            assert_eq!(error_code, "51000");
            assert_eq!(message, "Parameter triggerPx error");
        }
        other => panic!("expected OkxError: {other:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_http_okx_error_falls_back_to_s_msg_on_http_400() {
    let router = Router::new().route(
        "/api/v5/account/set-position-mode",
        post(|headers: HeaderMap| async move {
            if !has_auth_headers(&headers) {
                return (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({
                        "code": "401",
                        "msg": "Missing authentication headers",
                        "data": [],
                    })),
                )
                    .into_response();
            }

            (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "code": "1",
                    "msg": "",
                    "data": [{
                        "sCode": "51000",
                        "sMsg": "Parameter triggerPx error",
                    }],
                })),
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

    wait_for_server(addr, "/api/v5/account/set-position-mode").await;

    let base_url = format!("http://{addr}");
    let client = OKXRawHttpClient::with_credentials(
        "test_key".to_string(),
        "test_secret".to_string(),
        "test_passphrase".to_string(),
        base_url,
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let params = SetPositionModeParamsBuilder::default()
        .pos_mode(OKXPositionMode::LongShortMode)
        .build()
        .unwrap();
    let result = client.set_position_mode(params).await;
    match result {
        Err(OKXHttpError::OkxError {
            error_code,
            message,
        }) => {
            assert_eq!(error_code, "51000");
            assert_eq!(message, "Parameter triggerPx error");
        }
        other => panic!("expected OkxError: {other:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_http_okx_error_falls_back_to_s_code_when_s_msg_empty() {
    let router = Router::new().route(
        "/api/v5/account/set-position-mode",
        post(|headers: HeaderMap| async move {
            if !has_auth_headers(&headers) {
                return (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({
                        "code": "401",
                        "msg": "Missing authentication headers",
                        "data": [],
                    })),
                )
                    .into_response();
            }

            Json(json!({
                "code": "1",
                "msg": "",
                "data": [{
                    "sCode": "51008",
                    "sMsg": "",
                }],
            }))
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

    wait_for_server(addr, "/api/v5/account/set-position-mode").await;

    let base_url = format!("http://{addr}");
    let client = OKXRawHttpClient::with_credentials(
        "test_key".to_string(),
        "test_secret".to_string(),
        "test_passphrase".to_string(),
        base_url,
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let params = SetPositionModeParamsBuilder::default()
        .pos_mode(OKXPositionMode::LongShortMode)
        .build()
        .unwrap();
    let result = client.set_position_mode(params).await;
    match result {
        Err(OKXHttpError::OkxError {
            error_code,
            message,
        }) => {
            assert_eq!(error_code, "51008");
            assert_eq!(message, "51008");
        }
        other => panic!("expected OkxError: {other:?}"),
    }
}

#[rstest]
#[case::invalid_access_key(
    StatusCode::UNAUTHORIZED,
    "http_error_invalid_access_key.json",
    "50111",
    "Invalid OK-ACCESS-KEY",
    "OKX error 50111: Invalid OK-ACCESS-KEY",
    false,
    1
)]
#[case::rate_limit(
    StatusCode::TOO_MANY_REQUESTS,
    "http_error_rate_limit.json",
    "50011",
    "Too Many Requests",
    "Temporary OKX error 50011: Too Many Requests",
    true,
    3
)]
#[tokio::test]
async fn test_http_okx_error_without_data_on_non_2xx(
    #[case] status: StatusCode,
    #[case] fixture: &'static str,
    #[case] expected_code: &str,
    #[case] expected_message: &str,
    #[case] expected_display: &str,
    #[case] retryable: bool,
    #[case] expected_attempts: usize,
) {
    let attempt_count = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&attempt_count);
    let router = Router::new().route(
        "/api/v5/account/balance",
        get(move || {
            let counter = Arc::clone(&counter);
            async move {
                counter.fetch_add(1, Ordering::SeqCst);
                (status, Json(load_test_data(fixture))).into_response()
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

    let client = OKXRawHttpClient::with_credentials(
        "test_key".to_string(),
        "test_secret".to_string(),
        "test_passphrase".to_string(),
        format!("http://{addr}"),
        60,
        2,
        1,
        1,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let error = client.get_balance().await.unwrap_err();
    match (&error, retryable) {
        (
            OKXHttpError::RetryableOkxError {
                error_code,
                message,
                retry_after: None,
            },
            true,
        )
        | (
            OKXHttpError::OkxError {
                error_code,
                message,
            },
            false,
        ) => {
            assert_eq!(error_code, expected_code);
            assert_eq!(message, expected_message);
        }
        _ => panic!("unexpected OKX error classification: {error:?}"),
    }

    assert_eq!(error.to_string(), expected_display);

    let expected_failure = if retryable {
        CommandFailure::Ambiguous(expected_display.to_string())
    } else {
        CommandFailure::VenueRejected(expected_display.to_string())
    };

    assert_eq!(classify_okx_http_failure(&error), expected_failure);
    assert_eq!(attempt_count.load(Ordering::SeqCst), expected_attempts);
}

#[rstest]
#[tokio::test]
async fn test_http_not_found_json_body_is_unexpected_status() {
    let router = Router::new().route(
        "/api/v5/trade/orders-algo-pending",
        get(|| async {
            (
                StatusCode::NOT_FOUND,
                Json(load_test_data("http_error_not_found.json")),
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

    let client = OKXRawHttpClient::with_credentials(
        "test_key".to_string(),
        "test_secret".to_string(),
        "test_passphrase".to_string(),
        format!("http://{addr}"),
        60,
        2,
        1,
        1,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let params = GetAlgoOrdersParamsBuilder::default()
        .inst_type(OKXInstrumentType::Swap)
        .build()
        .unwrap();

    let error = client.get_order_algo_pending(params).await.unwrap_err();
    match error {
        OKXHttpError::UnexpectedStatus { status, body } => {
            assert_eq!(status, StatusCode::NOT_FOUND);
            assert_eq!(
                serde_json::from_str::<Value>(&body).unwrap(),
                load_test_data("http_error_not_found.json")
            );
        }
        other => panic!("expected UnexpectedStatus: {other:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_http_malformed_json_response() {
    let router = Router::new().route(
        "/api/v5/public/instruments",
        get(|| async { "not valid json" }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    wait_for_server(addr, "/api/v5/public/instruments").await;

    let base_url = format!("http://{addr}");
    let client = OKXRawHttpClient::new(
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let params = GetInstrumentsParamsBuilder::default()
        .inst_type(OKXInstrumentType::Spot)
        .build()
        .unwrap();

    let result = client.get_instruments(params).await;

    assert!(result.is_err());

    match result {
        Err(OKXHttpError::MalformedResponse(_)) => {}
        other => panic!("expected MalformedResponse: {other:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_http_500_with_permanent_okx_code_is_not_retryable() {
    let attempt_count = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&attempt_count);

    let router = Router::new().route(
        "/api/v5/public/instruments",
        get(move || async move {
            counter.fetch_add(1, Ordering::SeqCst);

            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({
                    "code": "51000",
                    "msg": "Parameter state error",
                    "data": [],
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

    wait_for_server(addr, "/api/v5/public/instruments").await;
    attempt_count.store(0, Ordering::SeqCst);

    let base_url = format!("http://{addr}");
    let client = OKXRawHttpClient::new(
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let params = GetInstrumentsParamsBuilder::default()
        .inst_type(OKXInstrumentType::Spot)
        .build()
        .unwrap();

    let result = client.get_instruments(params).await;

    assert!(result.is_err());

    match result {
        Err(OKXHttpError::OkxError { error_code, .. }) => {
            assert_eq!(error_code, "51000");
        }
        other => panic!("expected OkxError: {other:?}"),
    }

    assert_eq!(attempt_count.load(Ordering::SeqCst), 1);
}

#[rstest]
#[tokio::test]
async fn test_http_503_service_unavailable() {
    let router = Router::new().route(
        "/api/v5/public/instruments",
        get(|| async {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "Service temporarily unavailable",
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

    wait_for_server(addr, "/api/v5/public/instruments").await;

    let base_url = format!("http://{addr}");
    let client = OKXRawHttpClient::new(
        Some(base_url),
        60,
        0,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let params = GetInstrumentsParamsBuilder::default()
        .inst_type(OKXInstrumentType::Spot)
        .build()
        .unwrap();

    let result = client.get_instruments(params).await;

    assert!(result.is_err());

    match result {
        Err(OKXHttpError::RetryableStatus { status, .. }) => {
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        }
        other => panic!("expected RetryableStatus: {other:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_http_invalid_response_structure() {
    let router = Router::new().route(
        "/api/v5/public/instruments",
        get(|| async {
            Json(json!({
                "code": "0",
                "msg": "",
                "data": [
                    {
                        "instId": "BTC-USDT",
                        "missing_required_field": "value"
                    }
                ],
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

    wait_for_server(addr, "/api/v5/public/instruments").await;

    let base_url = format!("http://{addr}");
    let client = OKXRawHttpClient::new(
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let params = GetInstrumentsParamsBuilder::default()
        .inst_type(OKXInstrumentType::Spot)
        .build()
        .unwrap();

    let result = client.get_instruments(params).await;

    assert!(result.is_err());

    match result {
        Err(OKXHttpError::ResponseDecoding(msg)) => {
            assert!(msg.contains("missing field") || msg.contains("UninitializedField"));
        }
        other => panic!("expected ResponseDecoding: {other:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_http_rate_limit_error_different_code() {
    let router = Router::new().route(
        "/api/v5/account/balance",
        get(|| async {
            (
                StatusCode::TOO_MANY_REQUESTS,
                Json(json!({
                    "code": "50011",
                    "msg": "Request too frequent",
                    "data": [],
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

    wait_for_server(addr, "/api/v5/public/instruments").await;

    let base_url = format!("http://{addr}");
    let client = OKXRawHttpClient::with_credentials(
        "test_key".to_string(),
        "test_secret".to_string(),
        "test_passphrase".to_string(),
        base_url,
        60,
        0,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let result = client.get_balance().await;

    assert!(result.is_err());

    match result {
        Err(OKXHttpError::RetryableOkxError {
            error_code,
            message,
            ..
        }) => {
            assert_eq!(error_code, "50011");
            assert!(message.contains("frequent"));
        }
        other => panic!("expected RetryableOkxError: {other:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_retry_after_delays_retry_and_preserves_query_bytes() {
    let attempt_count = Arc::new(AtomicUsize::new(0));
    let attempts = Arc::clone(&attempt_count);
    let queries = Arc::new(tokio::sync::Mutex::new(Vec::<String>::new()));
    let captured_queries = Arc::clone(&queries);

    let router = Router::new().route(
        "/api/v5/public/instruments",
        get(move |uri: Uri| {
            let attempts = Arc::clone(&attempts);
            let queries = Arc::clone(&captured_queries);
            async move {
                queries
                    .lock()
                    .await
                    .push(uri.query().unwrap_or_default().to_string());

                if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    let mut response = (
                        StatusCode::TOO_MANY_REQUESTS,
                        Json(json!({
                            "code": "50011",
                            "msg": "Request too frequent",
                            "data": [],
                        })),
                    )
                        .into_response();
                    response
                        .headers_mut()
                        .insert(RETRY_AFTER, HeaderValue::from_static("1"));
                    response
                } else {
                    Json(load_test_data("http_get_instruments_spot.json")).into_response()
                }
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

    let client = OKXRawHttpClient::new(
        Some(format!("http://{addr}")),
        60,
        1,
        1,
        1,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();
    let params = GetInstrumentsParamsBuilder::default()
        .inst_type(OKXInstrumentType::Spot)
        .build()
        .unwrap();
    let start = Instant::now();

    let instruments = client.get_instruments(params).await.unwrap();

    assert_eq!(instruments.len(), 5);
    assert_eq!(attempt_count.load(Ordering::SeqCst), 2);
    assert!(start.elapsed() >= Duration::from_secs(1));
    assert_eq!(
        *queries.lock().await,
        vec!["instType=SPOT".to_string(), "instType=SPOT".to_string()]
    );
}

#[rstest]
#[tokio::test]
async fn test_http_empty_response_data() {
    let router = Router::new().route(
        "/api/v5/public/instruments",
        get(|| async {
            Json(json!({
                "code": "0",
                "msg": "",
                "data": [],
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

    wait_for_server(addr, "/api/v5/public/instruments").await;

    let base_url = format!("http://{addr}");
    let client = OKXRawHttpClient::new(
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let params = GetInstrumentsParamsBuilder::default()
        .inst_type(OKXInstrumentType::Spot)
        .build()
        .unwrap();

    let result = client.get_instruments(params).await.unwrap();

    assert!(result.is_empty());
}

async fn book_snapshot_client(books: Value, rpi: Value) -> OKXHttpClient {
    let router = Router::new()
        .route(
            "/api/v5/market/books",
            get(move || async move { Json(books) }),
        )
        .route(
            "/api/v5/market/books-rpi",
            get(move || async move { Json(rpi) }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    let base_url = format!("http://{addr}");
    OKXHttpClient::new(
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap()
}

#[tokio::test]
async fn test_request_book_snapshot_without_sequence() {
    let response = load_test_data("http_get_order_book.json");
    let client = book_snapshot_client(response, okx_response(&[])).await;
    for instrument in load_swap_instruments_any() {
        client.cache_instrument(instrument);
    }

    let instrument_id = InstrumentId::from("BTC-USDT-SWAP.OKX");
    let book = client
        .request_book_snapshot(instrument_id, Some(5))
        .await
        .unwrap();
    let batch = client
        .request_orderbook_snapshot(instrument_id, Some(5))
        .await
        .unwrap();

    assert_eq!(book.bids(None).count(), 3);
    assert_eq!(book.asks(None).count(), 3);
    assert_eq!(book.sequence, 0);
    assert_eq!(book.ts_last, UnixNanos::from(1_704_067_200_000_000_000));
    assert_eq!(batch.sequence, 0);
    assert_eq!(batch.deltas.len(), 7);
    assert!(batch.deltas.iter().all(|delta| delta.sequence == 0));
}

#[rstest]
#[case::both_sides(2, 2)]
#[case::bids_only(3, 0)]
#[case::asks_only(0, 2)]
#[case::empty(0, 0)]
#[tokio::test]
async fn test_request_book_snapshot_metadata(#[case] bids: usize, #[case] asks: usize) {
    let mut response = load_test_data("http_get_order_book.json");
    let snapshot = &mut response["data"][0];
    let sequence = 370_394_879_112_u64;
    snapshot["seqId"] = json!(sequence);
    snapshot["ts"] = json!("1798487316107");
    snapshot["bids"].as_array_mut().unwrap().truncate(bids);
    snapshot["asks"].as_array_mut().unwrap().truncate(asks);
    let mut rpi = response.clone();
    rpi["data"][0]["seqId"] = json!(1);
    rpi["data"][0]["ts"] = json!("1798487316407");
    let client = book_snapshot_client(response, rpi).await;
    let instrument = load_instruments_any().remove(0);
    let instrument_id = instrument.id();
    client.cache_instrument(instrument);

    let standard = client
        .request_book_snapshot(instrument_id, Some(3))
        .await
        .unwrap();
    let rpi = client
        .request_rpi_book_snapshot(instrument_id, Some(3))
        .await
        .unwrap();
    let batch = client
        .request_orderbook_snapshot(instrument_id, Some(3))
        .await
        .unwrap();

    let ts = UnixNanos::from(1_798_487_316_107_000_000);
    let rpi_ts = UnixNanos::from(1_798_487_316_407_000_000);

    let bid_levels = [
        (OrderSide::Buy, "41006.7", "0.48792100"),
        (OrderSide::Buy, "41006.6", "0.23970000"),
        (OrderSide::Buy, "41006.5", "1.12500000"),
    ];

    let ask_levels = [
        (OrderSide::Sell, "41006.8", "0.60038921"),
        (OrderSide::Sell, "41006.9", "0.30178218"),
    ];

    let levels = bid_levels[..bids].iter().chain(&ask_levels[..asks]);

    for (book, sequence, ts) in [(standard, sequence, ts), (rpi, 1, rpi_ts)] {
        assert_eq!(book.instrument_id, instrument_id);
        assert_eq!(book.book_type, BookType::L2_MBP);
        assert_eq!(book.sequence, sequence);
        assert_eq!(book.ts_last, ts);
        assert_eq!(book.update_count, (bids + asks) as u64);
        assert_eq!(book.bids(None).count(), bids);
        assert_eq!(book.asks(None).count(), asks);
        let actual = book.bids(None).chain(book.asks(None));
        for (level, &(side, price, size)) in actual.zip(levels.clone()) {
            assert_eq!(level.side(), side);
            assert_eq!(level.price.value, Price::from(price));
            assert_eq!(level.price.value.precision, 1);
            assert_eq!(level.size_decimal(), Quantity::from(size).as_decimal());
            assert_eq!(level.first().unwrap().size.precision, 8);
        }
    }

    let snapshot = RecordFlag::F_SNAPSHOT as u8;
    let last = snapshot | RecordFlag::F_LAST as u8;
    assert_eq!(batch.instrument_id, instrument_id);
    assert_eq!(batch.sequence, sequence);
    assert_eq!(batch.ts_event, ts);
    assert_eq!(batch.ts_init, ts);
    assert_eq!(batch.flags, last);
    assert_eq!(batch.deltas.len(), bids + asks + 1);

    for (i, delta) in batch.deltas.iter().enumerate() {
        assert_eq!(delta.instrument_id, instrument_id);
        assert_eq!(delta.sequence, sequence);
        assert_eq!(delta.ts_event, ts);
        assert_eq!(delta.ts_init, ts);
        assert_eq!(delta.flags, if i == bids + asks { last } else { snapshot });
    }

    let clear = &batch.deltas[0];
    assert_eq!(clear.action, BookAction::Clear);
    assert_eq!(clear.order.side, None);
    assert_eq!(clear.order.order_id, 0);

    for (i, (delta, &(side, price, size))) in batch.deltas[1..].iter().zip(levels).enumerate() {
        assert_eq!(delta.action, BookAction::Add);
        assert_eq!(delta.order.order_id, i as u64);
        assert_eq!(delta.order.side, Some(side));
        assert_eq!(delta.order.price, Price::from(price));
        assert_eq!(delta.order.price.precision, 1);
        assert_eq!(delta.order.size, Quantity::from(size));
        assert_eq!(delta.order.size.precision, 8);
    }
}

#[tokio::test]
async fn test_request_book_snapshot_empty_response() {
    let empty = okx_response(&[]);
    let client = book_snapshot_client(empty.clone(), empty).await;
    let instrument = load_instruments_any().remove(0);
    let instrument_id = instrument.id();
    client.cache_instrument(instrument);

    let standard = client
        .request_book_snapshot(instrument_id, None)
        .await
        .unwrap_err();
    let rpi = client
        .request_rpi_book_snapshot(instrument_id, None)
        .await
        .unwrap_err();
    let deltas = client
        .request_orderbook_snapshot(instrument_id, None)
        .await
        .unwrap_err();

    assert_eq!(standard.to_string(), "No order book returned from OKX");
    assert_eq!(rpi.to_string(), "No RPI order book returned from OKX");
    assert_eq!(deltas.to_string(), "No order book returned from OKX");
}

#[tokio::test]
async fn test_rpi_rest_book_fixture_and_reachable_client_paths() {
    let queries = Arc::new(tokio::sync::Mutex::new(
        Vec::<HashMap<String, String>>::new(),
    ));

    let captured_queries = queries.clone();
    let router = Router::new().route(
        "/api/v5/market/books-rpi",
        get(move |Query(params): Query<HashMap<String, String>>| {
            let queries = captured_queries.clone();
            async move {
                queries.lock().await.push(params);
                Json(load_test_data("http_get_rpi_order_book.json")).into_response()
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

    wait_for_server(addr, "/api/v5/market/books-rpi?instId=BTC-USD&sz=2").await;

    let base_url = format!("http://{addr}");
    let raw = OKXRawHttpClient::new(
        Some(base_url.clone()),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let snapshots = raw
        .get_rpi_order_book(GetRpiOrderBookParams {
            inst_id: "BTC-USD".to_string(),
            sz: Some(2),
        })
        .await
        .unwrap();

    let snapshot = &snapshots[0];
    assert_eq!(snapshots.len(), 1);
    assert_eq!(snapshot.asks.len(), 2);
    assert_eq!(snapshot.bids.len(), 2);
    assert_eq!(snapshot.asks[0].0.to_string(), "64620");
    assert_eq!(snapshot.asks[0].1.to_string(), "0.1652224");
    assert_eq!(snapshot.asks[0].2.to_string(), "0.1652224");
    assert_eq!(snapshot.asks[0].3, 5);
    assert_eq!(snapshot.bids[0].0.to_string(), "64619.9");
    assert_eq!(snapshot.bids[0].1.to_string(), "3.48451281");
    assert_eq!(snapshot.bids[0].2.to_string(), "3.48451281");
    assert_eq!(snapshot.bids[0].3, 26);
    assert_eq!(snapshot.ts, 1_785_406_077_001);
    assert_eq!(snapshot.seq_id, 79_377_292_848);

    let client = OKXHttpClient::new(
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();
    client.cache_instrument(load_instruments_any().remove(0));
    let book = client
        .request_rpi_book_snapshot(InstrumentId::from("BTC-USD.OKX"), Some(2))
        .await
        .unwrap();
    let queries = queries.lock().await;

    assert_eq!(book.bids(None).count(), 2);
    assert_eq!(book.asks(None).count(), 2);
    assert_eq!(book.best_bid_price(), Some(Price::from("64619.9")));
    assert_eq!(book.best_ask_price(), Some(Price::from("64620")));
    assert_eq!(queries.len(), 3);
    assert_eq!(
        queries[1].get("instId").map(String::as_str),
        Some("BTC-USD")
    );
    assert_eq!(queries[1].get("sz").map(String::as_str), Some("2"));
    assert_eq!(
        queries[2].get("instId").map(String::as_str),
        Some("BTC-USD")
    );
    assert_eq!(queries[2].get("sz").map(String::as_str), Some("2"));
}

#[tokio::test]
async fn test_rpi_rest_single_batch_place_and_amend_client_paths() {
    let bodies = Arc::new(tokio::sync::Mutex::new(HashMap::<String, Value>::new()));

    let response = || {
        Json(json!({
            "code": "0",
            "msg": "",
            "data": [{
                "ordId": "2500000000000000001",
                "clOrdId": "ORPI001",
                "ordType": "rpi",
                "sCode": "0",
                "sMsg": ""
            }]
        }))
    };

    let place_bodies = bodies.clone();
    let batch_place_bodies = bodies.clone();
    let amend_bodies = bodies.clone();
    let batch_amend_bodies = bodies.clone();

    let router = Router::new()
        .route(
            "/api/v5/trade/order",
            post(move |Json(body): Json<Value>| {
                let bodies = place_bodies.clone();
                async move {
                    bodies.lock().await.insert("place".to_string(), body);
                    response()
                }
            }),
        )
        .route(
            "/api/v5/trade/batch-orders",
            post(move |Json(body): Json<Value>| {
                let bodies = batch_place_bodies.clone();
                async move {
                    bodies.lock().await.insert("batch-place".to_string(), body);
                    response()
                }
            }),
        )
        .route(
            "/api/v5/trade/amend-order",
            post(move |Json(body): Json<Value>| {
                let bodies = amend_bodies.clone();
                async move {
                    bodies.lock().await.insert("amend".to_string(), body);
                    response()
                }
            }),
        )
        .route(
            "/api/v5/trade/amend-batch-orders",
            post(move |Json(body): Json<Value>| {
                let bodies = batch_amend_bodies.clone();
                async move {
                    bodies.lock().await.insert("batch-amend".to_string(), body);
                    response()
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

    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(format!("http://{addr}")),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();
    client.cache_instrument(load_instruments_any().remove(0));

    let error = client
        .place_order_with_domain_types(
            InstrumentId::from("BTC-USD.OKX"),
            OKXTradeMode::Cash,
            ClientOrderId::from("ORPI-MARKET"),
            OrderSide::Sell,
            OrderType::Market,
            Quantity::from("0.25"),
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
            Some(true),
            None,
            None,
        )
        .await
        .unwrap_err();

    match error {
        OKXHttpError::ValidationError(message) => {
            assert_eq!(message, "OKX RPI orders require a limit order");
        }
        other => panic!("Expected RPI validation error, was {other:?}"),
    }

    let place = OKXPlaceOrderRequest {
        inst_id: "OMI-USD".to_string(),
        td_mode: OKXTradeMode::Cash,
        ccy: None,
        cl_ord_id: Some("ORPI001".to_string()),
        tag: None,
        side: OKXSide::Sell,
        pos_side: None,
        ord_type: OKXOrderType::Rpi,
        sz: "250000".to_string(),
        px: Some("0.0001600".to_string()),
        px_usd: None,
        px_vol: None,
        reduce_only: None,
        tgt_ccy: None,
        trade_quote_ccy: None,
        attach_algo_ords: None,
        outcome: None,
        slippage_pct: None,
        rpi_taker_access: Some(true),
        rpi_px_round: Some(false),
    };

    let amend = OKXAmendOrderRequest {
        inst_id: "OMI-USD".to_string(),
        ord_id: Some("2500000000000000001".to_string()),
        cl_ord_id: None,
        req_id: Some("RPI-AMEND-1".to_string()),
        new_sz: Some("275000".to_string()),
        new_px: Some("0.0001599".to_string()),
        rpi_taker_access: Some(false),
        rpi_px_round: Some(true),
    };

    let single_place = client.place_order(place.clone()).await.unwrap();
    let batch_place = client.place_orders(vec![place]).await.unwrap();
    let single_amend = client.amend_order(amend.clone()).await.unwrap();
    let batch_amend = client.amend_orders(vec![amend]).await.unwrap();
    let bodies = bodies.lock().await;

    assert_eq!(single_place.ord_type, Some(OKXOrderType::Rpi));
    assert_eq!(batch_place[0].ord_type, Some(OKXOrderType::Rpi));
    assert_eq!(single_amend.ord_type, Some(OKXOrderType::Rpi));
    assert_eq!(batch_amend[0].ord_type, Some(OKXOrderType::Rpi));
    assert_eq!(bodies["place"]["ordType"], "rpi");
    assert_eq!(bodies["place"]["rpiTakerAccess"], true);
    assert_eq!(bodies["place"]["rpiPxRound"], false);
    assert_eq!(bodies["batch-place"][0], bodies["place"]);
    assert_eq!(bodies["amend"]["rpiTakerAccess"], false);
    assert_eq!(bodies["amend"]["rpiPxRound"], true);
    assert_eq!(bodies["batch-amend"][0], bodies["amend"]);
}

#[tokio::test]
async fn test_rpi_rest_batch_preserves_partial_success_items() {
    let router = Router::new()
        .route(
            "/api/v5/trade/batch-orders",
            post(|| async {
                Json(json!({
                    "code": "2",
                    "msg": "Bulk operation partially successful",
                    "data": [
                        {
                            "ordId": "2500000000000000001",
                            "clOrdId": "ORPI001",
                            "sCode": "0",
                            "sMsg": "Order placed"
                        },
                        {
                            "ordId": "",
                            "clOrdId": "ORPI002",
                            "sCode": "51000",
                            "sMsg": "Parameter rpiPxRound error"
                        }
                    ]
                }))
            }),
        )
        .route(
            "/api/v5/trade/amend-batch-orders",
            post(|| async {
                Json(json!({
                    "code": "2",
                    "msg": "Bulk operation partially successful",
                    "data": [
                        {
                            "ordId": "2500000000000000001",
                            "clOrdId": "ORPI001",
                            "reqId": "RPI-AMEND-1",
                            "sCode": "0",
                            "sMsg": "Order amended"
                        },
                        {
                            "ordId": "2500000000000000002",
                            "clOrdId": "ORPI002",
                            "reqId": "RPI-AMEND-2",
                            "sCode": "51000",
                            "sMsg": "Parameter rpiPxRound error"
                        }
                    ]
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

    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(format!("http://{addr}")),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let place = |client_order_id: &str| OKXPlaceOrderRequest {
        inst_id: "OMI-USD".to_string(),
        td_mode: OKXTradeMode::Cash,
        ccy: None,
        cl_ord_id: Some(client_order_id.to_string()),
        tag: None,
        side: OKXSide::Sell,
        pos_side: None,
        ord_type: OKXOrderType::Rpi,
        sz: "250000".to_string(),
        px: Some("0.0001600".to_string()),
        px_usd: None,
        px_vol: None,
        reduce_only: None,
        tgt_ccy: None,
        trade_quote_ccy: None,
        attach_algo_ords: None,
        outcome: None,
        slippage_pct: None,
        rpi_taker_access: Some(false),
        rpi_px_round: Some(true),
    };

    let amend = |client_order_id: &str, request_id: &str| OKXAmendOrderRequest {
        inst_id: "OMI-USD".to_string(),
        ord_id: None,
        cl_ord_id: Some(client_order_id.to_string()),
        req_id: Some(request_id.to_string()),
        new_sz: Some("275000".to_string()),
        new_px: Some("0.0001599".to_string()),
        rpi_taker_access: Some(false),
        rpi_px_round: Some(true),
    };

    let place_responses = client
        .place_orders(vec![place("ORPI001"), place("ORPI002")])
        .await
        .unwrap();
    let amend_responses = client
        .amend_orders(vec![
            amend("ORPI001", "RPI-AMEND-1"),
            amend("ORPI002", "RPI-AMEND-2"),
        ])
        .await
        .unwrap();

    assert_eq!(place_responses.len(), 2);
    assert_eq!(place_responses[0].cl_ord_id, Some(Ustr::from("ORPI001")));
    assert_eq!(place_responses[0].s_code.as_deref(), Some("0"));
    assert_eq!(place_responses[0].s_msg.as_deref(), Some("Order placed"));
    assert_eq!(place_responses[1].cl_ord_id, Some(Ustr::from("ORPI002")));
    assert_eq!(place_responses[1].s_code.as_deref(), Some("51000"));
    assert_eq!(
        place_responses[1].s_msg.as_deref(),
        Some("Parameter rpiPxRound error"),
    );
    assert_eq!(amend_responses.len(), 2);
    assert_eq!(amend_responses[0].req_id, Some(Ustr::from("RPI-AMEND-1")));
    assert_eq!(amend_responses[0].s_code.as_deref(), Some("0"));
    assert_eq!(amend_responses[0].s_msg.as_deref(), Some("Order amended"),);
    assert_eq!(amend_responses[1].req_id, Some(Ustr::from("RPI-AMEND-2")));
    assert_eq!(amend_responses[1].s_code.as_deref(), Some("51000"));
    assert_eq!(
        amend_responses[1].s_msg.as_deref(),
        Some("Parameter rpiPxRound error"),
    );
}

#[rstest]
#[case("order", false)]
#[case("amend-order", false)]
#[case("batch-orders", false)]
#[case("batch-orders", true)]
#[case("batch-amend-orders", false)]
#[case("batch-amend-orders", true)]
#[case("order-code", false)]
#[case("amend-order-code", false)]
#[tokio::test]
async fn test_rpi_minimum_notional_rest_rejections(#[case] case: &str, #[case] reverse: bool) {
    let fixture = load_test_data("rpi_minimum_notional.json")[case].clone();
    assert_rpi_order_response(fixture, reverse).await;
}

#[rstest]
#[case::spot("SPOT", "500")]
#[case::futures("FUTURES", "2000")]
#[case::swap("SWAP", "5000")]
#[tokio::test]
async fn test_rpi_minimum_notional_rest_boundaries(
    #[case] product: &str,
    #[case] minimum_notional: &str,
    #[values("order", "amend-order", "batch-orders", "batch-amend-orders")] op: &str,
    #[values(("below", -1), ("at", 0), ("above", 1))] boundary: (&str, i32),
) {
    let fixtures = load_test_data("rpi_minimum_notional.json");
    let product = &fixtures["boundaries"][product];
    let (boundary, offset) = boundary;
    let qty = &product["quantities"][boundary];
    let decimal = |value: &Value| Decimal::from_str_exact(value.as_str().unwrap()).unwrap();
    let unit_notional = decimal(&product["px"]) * decimal(&product["baseUnitsPerContract"]);
    let step = unit_notional * decimal(&product["lotSz"]);
    let minimum = Decimal::from_str_exact(minimum_notional).unwrap();
    assert_eq!(decimal(&product["minimumNotional"]), minimum);
    assert_eq!(
        decimal(qty) * unit_notional,
        minimum + Decimal::from(offset) * step
    );

    let mut fixture = fixtures[op].clone();
    let amend = op.contains("amend");

    let requests = if let Some(items) = fixture["request"].as_array_mut() {
        items.iter_mut().collect::<Vec<_>>()
    } else {
        vec![&mut fixture["request"]]
    };

    for request in requests {
        request["instId"] = product["instId"].clone();
        let request_qty = if request["clOrdId"] == "ORPI001" {
            &product["quantities"]["at"]
        } else {
            qty
        };

        if amend {
            request["newSz"] = request_qty.clone();
            request.as_object_mut().unwrap().remove("newPx");
        } else {
            request["tdMode"] = product["tdMode"].clone();
            request["sz"] = request_qty.clone();
            request["px"] = product["px"].clone();
        }
    }

    let response = &mut fixture["response"];
    let item = response["data"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|item| item["clOrdId"] == "ORPI002")
        .unwrap();

    if offset < 0 {
        item["sMsg"] = product["sMsg"].clone();
    } else {
        item["ordId"] = json!("2500000000000000002");
        item["sCode"] = json!("0");
        item["sMsg"] = json!("");
        response["code"] = json!("0");
        response["msg"] = json!("");
    }

    assert_rpi_order_response(fixture, false).await;
}

async fn assert_rpi_order_response(mut fixture: Value, reverse: bool) {
    if reverse {
        fixture["request"].as_array_mut().unwrap().reverse();
        fixture["response"]["data"]
            .as_array_mut()
            .unwrap()
            .reverse();
    }

    let response = fixture["response"].clone();
    let mut expected_request = fixture["request"].clone();
    let requests = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let captured = requests.clone();
    let op = response["op"].as_str().unwrap();
    if op == "order" {
        expected_request["tag"] = json!(OKX_NAUTILUS_BROKER_ID);
    } else if op == "batch-orders" {
        for request in expected_request.as_array_mut().unwrap() {
            request["tag"] = json!(OKX_NAUTILUS_BROKER_ID);
        }
    }

    let path = match op {
        "batch-amend-orders" => "/api/v5/trade/amend-batch-orders".to_string(),
        _ => format!("/api/v5/trade/{op}"),
    };

    let reply = response.clone();

    let router = Router::new().route(
        &path,
        post(move |Json(body): Json<Value>| {
            let captured = captured.clone();
            let reply = reply.clone();

            async move {
                captured.lock().await.push(body);
                Json(reply)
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

    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(format!("http://{addr}")),
        5,
        0,
        100,
        100,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();
    let request = fixture["request"].clone();

    let result = match op {
        "order" => client
            .place_order(serde_json::from_value(request).unwrap())
            .await
            .map(|item| vec![item]),
        "amend-order" => client
            .amend_order(serde_json::from_value(request).unwrap())
            .await
            .map(|item| vec![item]),
        "batch-orders" => {
            client
                .place_orders(serde_json::from_value(request).unwrap())
                .await
        }
        "batch-amend-orders" => {
            client
                .amend_orders(serde_json::from_value(request).unwrap())
                .await
        }
        _ => panic!("Unexpected fixture operation: {op}"),
    };

    server.abort();

    let requests = requests.lock().await;
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0], expected_request);

    if op.starts_with("batch-") || response["code"] == "0" {
        let items = result.unwrap();
        assert_eq!(items.len(), response["data"].as_array().unwrap().len());

        for (item, expected) in items.iter().zip(response["data"].as_array().unwrap()) {
            assert_eq!(
                item.cl_ord_id.as_ref().map(Ustr::as_str),
                expected["clOrdId"].as_str()
            );
            assert_eq!(
                item.ord_id.as_ref().map(Ustr::as_str),
                expected["ordId"].as_str()
            );
            assert_eq!(item.s_code.as_deref(), expected["sCode"].as_str());
            assert_eq!(item.s_msg.as_deref(), expected["sMsg"].as_str());
            assert_eq!(
                item.req_id.as_ref().map(Ustr::as_str),
                expected["reqId"].as_str()
            );
        }
    } else {
        let error = result.unwrap_err();
        assert!(matches!(
            classify_okx_http_failure(&error),
            CommandFailure::VenueRejected(_)
        ));

        let OKXHttpError::OkxError {
            error_code,
            message,
        } = error
        else {
            panic!("Expected explicit venue rejection");
        };

        assert_eq!(error_code, "54051");

        let expected = if response["data"].as_array().unwrap().is_empty() {
            &response["msg"]
        } else {
            &response["data"][0]["sMsg"]
        };

        assert_eq!(message, expected.as_str().unwrap());
    }
}

#[tokio::test]
async fn test_rpi_account_instrument_permission_reachable() {
    let mut response = load_test_data("http_get_instruments_spot.json");
    response["data"][0]["instId"] = json!("ADA-USDT");
    response["data"][0]["rpi"] = json!("2");
    response["data"][0]["elp"] = json!("1");

    let router = Router::new().route(
        "/api/v5/account/instruments",
        get(
            move |headers: HeaderMap, Query(query): Query<HashMap<String, String>>| {
                let response = response.clone();

                async move {
                    assert!(has_auth_headers(&headers));
                    assert_eq!(query.get("instType").map(String::as_str), Some("SPOT"));
                    assert_eq!(query.get("instId").map(String::as_str), Some("ADA-USDT"));
                    Json(response)
                }
            },
        ),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    let client = OKXRawHttpClient::with_credentials(
        "test_key".to_string(),
        "test_secret".to_string(),
        "test_passphrase".to_string(),
        format!("http://{addr}"),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let instruments = client
        .get_account_instruments(
            GetInstrumentsParamsBuilder::default()
                .inst_type(OKXInstrumentType::Spot)
                .inst_id("ADA-USDT")
                .build()
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(instruments[0].inst_id, "ADA-USDT");
    assert_eq!(instruments[0].rpi, Some(OKXRpiPermission::Permitted));
}

#[tokio::test]
async fn test_request_funding_rates() {
    let router = Router::new()
        .route(
            "/api/v5/public/instruments",
            get(|| async {
                Json(load_test_data("http_get_instruments_swap.json")).into_response()
            }),
        )
        .route(
            "/api/v5/public/funding-rate-history",
            get(|| async {
                Json(load_test_data("http_get_funding_rate_history.json")).into_response()
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    wait_for_server(addr, "/api/v5/public/instruments").await;

    let base_url = format!("http://{addr}");
    let client = OKXHttpClient::new(
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    for instrument in load_swap_instruments_any() {
        client.cache_instrument(instrument);
    }

    let raw = client
        .raw_client()
        .get_funding_rate_history(
            GetFundingRateHistoryParamsBuilder::default()
                .inst_id("BTC-USDT-SWAP")
                .limit(10_u32)
                .build()
                .unwrap(),
        )
        .await
        .unwrap();
    let instrument_id = InstrumentId::from("BTC-USDT-SWAP.OKX");
    let rates = client
        .request_funding_rates(instrument_id, None, None, Some(10))
        .await
        .unwrap();

    assert_eq!(raw.len(), 2);
    assert_eq!(raw[0].funding_rate, "0.0001515032");
    assert_eq!(raw[0].realized_rate, "0.00015");
    assert_eq!(raw[1].funding_rate, "-0.0000236017");
    assert_eq!(raw[1].realized_rate, "-0.00002");
    assert_eq!(rates.len(), 2);

    for (rate, (value, interval, time)) in rates.iter().zip([
        (dec!(-0.00002), None, 1_704_038_400_000_000_000_u64),
        (dec!(0.00015), Some(480), 1_704_067_200_000_000_000_u64),
    ]) {
        assert_eq!(rate.instrument_id, instrument_id);
        assert_eq!(rate.rate, value);
        assert_eq!(rate.interval, interval);
        assert_eq!(rate.next_funding_ns, None);
        assert_eq!(rate.ts_event, UnixNanos::from(time));
        assert_eq!(rate.ts_init, UnixNanos::from(time));
    }
}

#[rstest]
#[tokio::test]
async fn test_http_get_price_limit_returns_data() {
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let base_url = format!("http://{addr}");
    let client = OKXRawHttpClient::new(
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let params = GetPriceLimitParamsBuilder::default()
        .inst_id("BTC-USDT-SWAP")
        .build()
        .unwrap();
    let limits = client.get_price_limit(params).await.unwrap();

    assert_eq!(limits.len(), 1);
    assert_eq!(limits[0].inst_type, OKXInstrumentType::Swap);
    assert_eq!(limits[0].inst_id, Ustr::from("BTC-USDT-SWAP"));
    assert_eq!(limits[0].buy_lmt, "17057.9");
    assert_eq!(limits[0].sell_lmt, "16388.9");
    assert_eq!(limits[0].ts, 1_597_026_383_085);
    assert!(limits[0].enabled);

    let queries = state.price_limit_queries.lock().await;
    assert_eq!(queries.len(), 1);
    assert_eq!(queries[0].get("instId"), Some(&"BTC-USDT-SWAP".to_string()));
}

#[rstest]
#[case::without_credentials(false)]
#[case::with_credentials(true)]
#[tokio::test]
async fn test_http_get_delta_hedge_currencies_returns_all_or_filtered(
    #[case] with_credentials: bool,
) {
    let router = Router::new().route(
        "/api/v5/public/delta-hedge-currencies",
        get(|headers: HeaderMap, uri: Uri| async move {
            if headers
                .keys()
                .any(|name| name.as_str().starts_with("ok-access-"))
            {
                return StatusCode::UNAUTHORIZED.into_response();
            }

            let mut response = load_test_data("http_get_delta_hedge_currencies.json");

            match uri.query() {
                None => {}
                Some("ccy=AAPL") => response["data"]
                    .as_array_mut()
                    .unwrap()
                    .retain(|entry| entry["ccy"] == "AAPL"),
                Some(_) => return StatusCode::BAD_REQUEST.into_response(),
            }

            Json(response).into_response()
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    let base_url = format!("http://{addr}");

    let client = if with_credentials {
        OKXRawHttpClient::with_credentials(
            "test-key".to_string(),
            "test-secret".to_string(),
            "test-passphrase".to_string(),
            base_url,
            2,
            0,
            1000,
            10_000,
            OKXEnvironment::Live,
            None,
        )
    } else {
        OKXRawHttpClient::new(
            Some(base_url),
            2,
            0,
            1000,
            10_000,
            OKXEnvironment::Live,
            None,
        )
    }
    .unwrap();

    let filter = GetDeltaHedgeCurrenciesParamsBuilder::default()
        .ccy("AAPL")
        .build()
        .unwrap();

    let all = client
        .get_delta_hedge_currencies(GetDeltaHedgeCurrenciesParams::default())
        .await
        .unwrap();
    let filtered = client.get_delta_hedge_currencies(filter).await.unwrap();

    let apple = OKXDeltaHedgeCurrency {
        ccy: "AAPL".to_string(),
        hedge_ccy: vec!["XAAPL".to_string()],
    };

    let gold = OKXDeltaHedgeCurrency {
        ccy: "XAU".to_string(),
        hedge_ccy: vec!["XAUT".to_string(), "PAXG".to_string()],
    };

    assert_eq!(all, [gold, apple.clone()]);
    assert_eq!(filtered, [apple]);
}

#[rstest]
#[tokio::test]
async fn test_http_request_price_limit_uses_instrument_symbol() {
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let base_url = format!("http://{addr}");
    let client = OKXHttpClient::new(
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let limit = client
        .request_price_limit(InstrumentId::from("BTC-USDT-SWAP.OKX"))
        .await
        .unwrap();

    assert_eq!(limit.inst_id, Ustr::from("BTC-USDT-SWAP"));
    assert!(limit.enabled);

    let queries = state.price_limit_queries.lock().await;
    assert_eq!(queries.len(), 1);
    assert_eq!(queries[0].get("instId"), Some(&"BTC-USDT-SWAP".to_string()));
}

#[rstest]
#[tokio::test]
async fn test_http_request_mark_price_uses_instrument_type_and_symbol() {
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let base_url = format!("http://{addr}");
    let client = OKXHttpClient::new(
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    for instrument in load_swap_instruments_any() {
        client.cache_instrument(instrument);
    }

    let mark = client
        .request_mark_price(InstrumentId::from("BTC-USDT-SWAP.OKX"))
        .await
        .unwrap();

    assert_eq!(mark.instrument_id, InstrumentId::from("BTC-USDT-SWAP.OKX"));
    assert_eq!(mark.value, Price::from("84660.1"));
    assert_eq!(mark.ts_event, UnixNanos::from(1_744_590_349_506_000_000));

    let queries = state.mark_price_queries.lock().await;
    assert_eq!(queries.len(), 1);
    assert_eq!(queries[0].get("instType"), Some(&"SWAP".to_string()));
    assert_eq!(queries[0].get("instId"), Some(&"BTC-USDT-SWAP".to_string()));
}

#[rstest]
#[tokio::test]
async fn test_http_get_option_summary_returns_data() {
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let base_url = format!("http://{addr}");
    let client = OKXRawHttpClient::new(
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let params = GetOptionSummaryParamsBuilder::default()
        .inst_family("BTC-USD")
        .exp_time("241217")
        .build()
        .unwrap();
    let summaries = client.get_option_summary(params).await.unwrap();

    assert_eq!(summaries.len(), 4);
    assert_eq!(summaries[0].inst_id, Ustr::from("BTC-USD-241217-92000-C"));

    let queries = state.option_summary_queries.lock().await;
    assert_eq!(queries.len(), 1);
    assert_eq!(queries[0].get("instFamily"), Some(&"BTC-USD".to_string()));
    assert_eq!(queries[0].get("expTime"), Some(&"241217".to_string()));
}

#[rstest]
#[case::row_error("0", StatusCode::OK)]
#[case::envelope_error("1", StatusCode::OK)]
#[case::http_error("1", StatusCode::BAD_REQUEST)]
#[tokio::test]
async fn test_http_place_algo_order_returns_error_on_nonzero_scode(
    #[case] code: &'static str,
    #[case] status: StatusCode,
) {
    let router = Router::new()
        .route(
            "/api/v5/public/instruments",
            get(|| async { Json(load_test_data("http_get_instruments_swap.json")) }),
        )
        .route(
            "/api/v5/trade/order-algo",
            post(move || async move {
                let mut response = load_test_data("http_place_algo_order_rejected.json");
                response["code"] = code.into();
                (status, Json(response))
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    wait_for_server(addr, "/api/v5/public/instruments").await;

    let base_url = format!("http://{addr}");
    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(base_url),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    for instrument in load_swap_instruments_any() {
        client.cache_instrument(instrument);
    }

    let result = client
        .place_algo_order_with_domain_types(
            InstrumentId::from("BTC-USDT-SWAP.OKX"),
            OKXTradeMode::Cross,
            ClientOrderId::from("Orejtest"),
            OrderSide::Sell,
            OrderType::StopMarket,
            Quantity::from("0.01"),
            false,
            Some(Price::from("50000")),
            Some(TriggerType::Default),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await;

    assert!(matches!(
        result,
        Err(OKXHttpError::OkxError { error_code, message })
            if error_code == "51000" && message == "Parameter instId error"
    ));
}

/// Returns a client that reads `balance` and has spot, margin, and swap instruments cached, so
/// BTC is the base of `BTC-USD`, `BTC-USDT`, and `BTC-USDT-SWAP`.
async fn create_spot_position_report_client(balance: Value) -> OKXHttpClient {
    let router = Router::new().route(
        "/api/v5/account/balance",
        get(move |headers: HeaderMap| {
            let body = balance.clone();

            async move {
                if !has_auth_headers(&headers) {
                    return (
                        StatusCode::UNAUTHORIZED,
                        Json(json!({"code": "401", "msg": "", "data": []})),
                    )
                        .into_response();
                }

                Json(body).into_response()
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

    wait_until_async(
        || async move { tokio::net::TcpStream::connect(addr).await.is_ok() },
        Duration::from_secs(5),
    )
    .await;

    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(format!("http://{addr}")),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    for instrument in load_instruments_any()
        .into_iter()
        .chain(load_instruments_from("http_get_instruments_margin.json"))
        .chain(load_swap_instruments_any())
    {
        client.cache_instrument(instrument);
    }

    client
}

#[rstest]
#[case::usdt("USDT", vec![("BTC-USDT.OKX", PositionSide::Long, "1.23456789"), ("ETH-USDT.OKX", PositionSide::Short, "2.500000")])]
#[case::usd(
    "USD",
    vec![
        ("BTC-USD.OKX", PositionSide::Long, "1.23456789"),
        ("ETH-USD.OKX", PositionSide::Short, "2.500000"),
        ("USDT-USD.OKX", PositionSide::Long, "5000.0000"),
    ]
)]
#[tokio::test]
async fn test_http_request_spot_position_reports_bulk(
    #[case] quote_currency: &str,
    #[case] expected: Vec<(&str, PositionSide, &str)>,
) {
    let client = create_spot_position_report_client(crate::common::balance_response(&[
        ("BTC", "1.234567899", ""),
        ("ETH", "-2.5", "2.5"),
        ("SOL", "-0.0000009", "0.0000009"),
        ("OKB", "0", "0"),
        ("USDT", "5000", ""),
    ]))
    .await;
    let account_id = AccountId::new("OKX-001");

    let mut reports = client
        .request_spot_position_reports(account_id, None, Ustr::from(quote_currency))
        .await
        .unwrap();
    reports.sort_by_key(|report| report.instrument_id.to_string());

    assert_eq!(reports.len(), expected.len());

    for (report, (instrument_id, position_side, quantity)) in reports.iter().zip(expected) {
        assert_eq!(report.account_id, account_id);
        assert_eq!(report.instrument_id, InstrumentId::from(instrument_id));
        assert_eq!(report.position_side, position_side);
        assert_eq!(report.quantity, Quantity::from(quantity));
        assert_eq!(
            report.quantity.precision,
            Quantity::from(quantity).precision
        );
        assert_eq!(report.avg_px_open, None);
        assert_eq!(report.venue_position_id, None);
    }
}

#[rstest]
#[case::long("BTC-USDT.OKX", Some((PositionSide::Long, "1.23456789")))]
#[case::flat_zero_balance("OKB-USDT.OKX", Some((PositionSide::Flat, "0.000000")))]
#[case::flat_dust("SOL-USDT.OKX", Some((PositionSide::Flat, "0.000000")))]
#[case::flat_no_balance_row("ETH-USDT.OKX", Some((PositionSide::Flat, "0.000000")))]
#[case::other_quote("BTC-USD.OKX", None)]
#[case::derivative("BTC-USDT-SWAP.OKX", None)]
#[case::uncached("DOGE-USDT.OKX", None)]
#[tokio::test]
async fn test_http_request_spot_position_reports_scoped(
    #[case] instrument_id: &str,
    #[case] expected: Option<(PositionSide, &str)>,
) {
    let client = create_spot_position_report_client(crate::common::balance_response(&[
        ("BTC", "1.234567899", ""),
        ("SOL", "0.0000009", ""),
        ("OKB", "0", ""),
    ]))
    .await;
    let instrument_id = InstrumentId::from(instrument_id);

    let reports = client
        .request_spot_position_reports(
            AccountId::new("OKX-001"),
            Some(instrument_id),
            Ustr::from("USDT"),
        )
        .await
        .unwrap();

    let actual: Vec<_> = reports
        .iter()
        .map(|report| (report.instrument_id, report.position_side, report.quantity))
        .collect();
    let expected: Vec<_> = expected
        .into_iter()
        .map(|(position_side, quantity)| (instrument_id, position_side, Quantity::from(quantity)))
        .collect();
    assert_eq!(actual, expected);
}

#[rstest]
#[case::long(&[("BTC", "5", "2")], PositionSide::Long, "5.00000000")]
#[case::short(&[("BTC", "-3", "3")], PositionSide::Short, "3.00000000")]
#[case::flat(&[("BTC", "0", "0")], PositionSide::Flat, "0.00000000")]
#[case::negative_cash(&[("BTC", "-1", "0")], PositionSide::Short, "1.00000000")]
#[case::negative_cash_with_liab(&[("BTC", "-1", "1")], PositionSide::Short, "1.00000000")]
#[case::long_round_down(&[("BTC", "1.234567899", "0")], PositionSide::Long, "1.23456789")]
#[case::short_round_down(&[("BTC", "-1.234567899", "1.234567899")], PositionSide::Short, "1.23456789")]
#[case::short_dust(&[("BTC", "-0.000000009", "0.000000009")], PositionSide::Flat, "0.00000000")]
#[case::liability_not_subtracted(&[("BTC", "1.000000001", "0.000000009")], PositionSide::Long, "1.00000000")]
#[case::aggregate_before_rounding(
    &[("BTC", "1.000000009", "0"), ("BTC", "0.000000009", "0")],
    PositionSide::Long,
    "1.00000001"
)]
#[case::aggregate_signed_rows(
    &[("BTC", "-2", "2"), ("BTC", "0.25", "0")],
    PositionSide::Short,
    "1.75000000"
)]
#[case::aggregate_exact_carry(
    &[("BTC", "4.9999999999999999999999999999", "0"), ("BTC", "5.0000000000000000000000000001", "0")],
    PositionSide::Long,
    "10.00000000"
)]
#[case::aggregate_exact_cancellation(
    &[("BTC", "4.9999999999999999999999999999", "0"), ("BTC", "-4", "0")],
    PositionSide::Long,
    "0.99999999"
)]
#[tokio::test]
async fn test_http_request_spot_position_reports_net_balance(
    #[case] details: &[(&str, &str, &str)],
    #[case] position_side: PositionSide,
    #[case] quantity: &str,
) {
    let client = create_spot_position_report_client(crate::common::balance_response(details)).await;
    let account_id = AccountId::new("OKX-001");
    let instrument_id = InstrumentId::from("BTC-USDT.OKX");

    let reports = client
        .request_spot_position_reports(account_id, Some(instrument_id), Ustr::from("USDT"))
        .await
        .unwrap();

    assert_eq!(reports.len(), 1);
    let report = &reports[0];
    assert_eq!(report.account_id, account_id);
    assert_eq!(report.instrument_id, instrument_id);
    assert_eq!(report.position_side, position_side);
    assert_eq!(report.quantity, Quantity::from(quantity));
    assert_eq!(report.quantity.precision, 8);
    assert_eq!(report.avg_px_open, None);
    assert_eq!(report.venue_position_id, None);
    assert_eq!(report.ts_last, report.ts_init);
}

#[rstest]
#[case::invalid_liab(&[("BTC", "1", "x")], "invalid liab 'x' for BTC")]
#[case::invalid_cash_bal(&[("BTC", "x", "")], "invalid cashBal 'x' for BTC")]
#[case::empty_cash_bal(&[("BTC", "", "")], "invalid cashBal '' for BTC")]
#[case::inexact_liab(
    &[("BTC", "1", "0.00000000000000000000000000001")],
    "invalid liab '0.00000000000000000000000000001' for BTC"
)]
#[case::inexact_cash_bal(
    &[("BTC", "0.99999999999999999999999999999", "")],
    "invalid cashBal '0.99999999999999999999999999999' for BTC"
)]
#[case::later_row_unreadable(&[("ETH", "2", ""), ("BTC", "1", "x")], "invalid liab 'x' for BTC")]
#[case::sum_overflow(
    &[("BTC", "79228162514264337593543950335", "0"), ("BTC", "1", "0")],
    "net balance overflowed for BTC"
)]
#[case::positive_precision_loss(
    &[("BTC", "4.9999999999999999999999999999", "0"), ("BTC", "5", "0")],
    "net balance lost precision for BTC"
)]
#[case::negative_precision_loss(
    &[("BTC", "-4.9999999999999999999999999999", "0"), ("BTC", "-5", "0")],
    "net balance lost precision for BTC"
)]
// Final cancellation exposes lost balances instead of a quantity-range failure
#[case::large_first_precision_loss(
    &[("BTC", "7922816251426433759354395033", "0"), ("BTC", "0.04", "0"), ("BTC", "-7922816251426433759354395033", "0")],
    "net balance lost precision for BTC"
)]
#[case::small_first_precision_loss(
    &[("BTC", "0.04", "0"), ("BTC", "7922816251426433759354395033", "0"), ("BTC", "-7922816251426433759354395033", "0")],
    "net balance lost precision for BTC"
)]
#[case::quantity_unrepresentable(&[("BTC", "100000000000000", "0")], "Quantity")]
#[tokio::test]
async fn test_http_request_spot_position_reports_fails_closed(
    #[case] details: &[(&str, &str, &str)],
    #[case] expected: &str,
) {
    let client = create_spot_position_report_client(crate::common::balance_response(details)).await;

    let error = client
        .request_spot_position_reports(AccountId::new("OKX-001"), None, Ustr::from("USDT"))
        .await
        .unwrap_err();

    assert!(error.to_string().contains(expected), "{error}");
}

#[rstest]
#[tokio::test]
async fn test_http_request_spot_position_reports_fails_without_account() {
    let client = create_spot_position_report_client(okx_response(&[])).await;

    let error = client
        .request_spot_position_reports(AccountId::new("OKX-001"), None, Ustr::from("USDT"))
        .await
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "OKX balance response contained no account"
    );
}

#[rstest]
#[case::derivative("BTC-USDT-SWAP.OKX")]
#[case::other_quote("BTC-USD.OKX")]
#[tokio::test]
async fn test_http_request_spot_position_reports_skips_balance_without_covered_instrument(
    #[case] instrument_id: &str,
) {
    // A balance read would fail here: the response contains no account
    let client = create_spot_position_report_client(okx_response(&[])).await;

    let reports = client
        .request_spot_position_reports(
            AccountId::new("OKX-001"),
            Some(InstrumentId::from(instrument_id)),
            Ustr::from("USDT"),
        )
        .await
        .unwrap();

    assert_eq!(reports, vec![]);
}

#[rstest]
#[tokio::test]
async fn test_http_request_spot_position_reports_ignores_unreported_currencies() {
    let client = create_spot_position_report_client(crate::common::balance_response(&[
        ("BTC", "1", ""),
        ("USDT", "-250", "250"),
        ("XYZ", "", "x"),
    ]))
    .await;

    let reports = client
        .request_spot_position_reports(AccountId::new("OKX-001"), None, Ustr::from("USDT"))
        .await
        .unwrap();

    let actual: Vec<_> = reports
        .iter()
        .map(|report| (report.instrument_id, report.quantity))
        .collect();
    assert_eq!(
        actual,
        vec![(
            InstrumentId::from("BTC-USDT.OKX"),
            Quantity::from("1.00000000")
        )]
    );
}

#[rstest]
#[case::missing_fee("http_transaction_detail_empty_fee.json", None, "missing fee")]
#[case::fill_time_overflow(
    "http_transaction_detail.json",
    Some(("fillTime", "18446744073710".to_string())),
    "fill time exceeds Unix nanoseconds range"
)]
#[case::commission_overflow(
    "http_transaction_detail.json",
    Some(("fee", (-Money::from_raw(MONEY_RAW_MAX, Currency::USDT()).as_decimal()
        - Decimal::new(1, 1))
        .to_string())),
    "exceeded bounds"
)]
#[tokio::test]
async fn test_http_request_fill_reports_rejects_invalid_details(
    #[case] fixture: &str,
    #[case] field: Option<(&str, String)>,
    #[case] expected_error: &str,
) {
    let mut fill = load_test_data(fixture);
    fill["instType"] = json!("SWAP");
    fill["instId"] = json!("ETH-USDT-SWAP");
    fill["fillSz"] = json!("0.01");

    if let Some((name, value)) = field {
        fill[name] = json!(value);
    }

    let router = Router::new().route(
        "/api/v5/trade/fills",
        get(move || {
            let fill = fill.clone();
            async move { Json(okx_response(&[fill])) }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(format!("http://{addr}")),
        60,
        0,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();
    let instrument = load_swap_instruments_any()
        .into_iter()
        .find(|instrument| instrument.id() == InstrumentId::from("ETH-USDT-SWAP.OKX"))
        .expect("ETH-USDT-SWAP fixture");
    client.cache_instrument(instrument);

    let error = client
        .request_fill_reports(
            AccountId::new("OKX-001"),
            Some(OKXInstrumentType::Swap),
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap_err();

    assert!(
        format!("{error:#}").contains(expected_error),
        "was {error:#}"
    );
}

#[rstest]
#[tokio::test]
async fn test_http_request_fill_reports_skips_out_of_window_missing_fee() {
    let mut fill = load_test_data("http_transaction_detail_empty_fee.json");
    fill["instType"] = json!("SWAP");
    fill["instId"] = json!("ETH-USDT-SWAP");
    fill["fillSz"] = json!("0.01");
    fill["ts"] = json!("1");

    let router = Router::new().route(
        "/api/v5/trade/fills",
        get(move || {
            let fill = fill.clone();
            async move { Json(okx_response(&[fill])) }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(format!("http://{addr}")),
        60,
        0,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();
    let instrument = load_swap_instruments_any()
        .into_iter()
        .find(|instrument| instrument.id() == InstrumentId::from("ETH-USDT-SWAP.OKX"))
        .expect("ETH-USDT-SWAP fixture");
    client.cache_instrument(instrument);

    let reports = client
        .request_fill_reports(
            AccountId::new("OKX-001"),
            Some(OKXInstrumentType::Swap),
            None,
            Some(Timestamp::now()),
            None,
            None,
        )
        .await
        .unwrap();

    assert!(reports.is_empty());
}

#[rstest]
#[tokio::test]
async fn test_http_request_fill_reports_filters_by_generation_time() {
    let template = load_test_data("http_transaction_detail.json");
    let records = [
        ("at-start", "1625097600000", Some("1625097599990")),
        ("legacy", "1625097600001", None),
        ("at-end", "1625097600002", Some("1625097600010")),
        ("before", "1625097599999", Some("1625097600001")),
        ("after", "1625097600003", Some("1625097600001")),
    ]
    .map(|(trade_id, ts, fill_time)| {
        let mut row = template.clone();
        row["instId"] = json!("ETH-USDT-SWAP");
        row["instType"] = json!("SWAP");
        row["tradeId"] = json!(trade_id);
        row["ts"] = json!(ts);

        if let Some(fill_time) = fill_time {
            row["fillTime"] = json!(fill_time);
        }

        row
    });

    let router = Router::new().route(
        "/api/v5/trade/fills",
        get(move |Query(params): Query<HashMap<String, String>>| {
            let response = okx_response(&records);

            async move {
                assert_eq!(params["begin"], "1625097600000");
                assert_eq!(params["end"], "1625097600002");
                Json(response)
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

    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(format!("http://{addr}")),
        60,
        0,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();
    let instrument = load_swap_instruments_any()
        .into_iter()
        .find(|instrument| instrument.id() == InstrumentId::from("ETH-USDT-SWAP.OKX"))
        .expect("ETH-USDT-SWAP fixture");
    client.cache_instrument(instrument);

    let reports = client
        .request_fill_reports(
            AccountId::new("OKX-001"),
            Some(OKXInstrumentType::Swap),
            None,
            Some(Timestamp::from_millisecond(1_625_097_600_000).unwrap()),
            Some(Timestamp::from_millisecond(1_625_097_600_002).unwrap()),
            None,
        )
        .await
        .unwrap();

    assert_eq!(
        reports
            .iter()
            .map(|report| (report.trade_id.as_str(), report.ts_event.as_u64()))
            .collect::<Vec<_>>(),
        [
            ("at-start", 1_625_097_599_990_000_000),
            ("legacy", 1_625_097_600_001_000_000),
            ("at-end", 1_625_097_600_010_000_000),
        ]
    );
}

fn load_usdc_spot_instrument() -> (InstrumentAny, OKXInstrument) {
    let payload = load_test_data("http_get_instruments_spot_usdc.json");
    let response: OKXResponse<OKXInstrument> =
        serde_json::from_value(payload).expect("invalid USDC instrument payload");
    let raw = response.data.into_iter().next().expect("USDC instrument");
    let instrument = parse_instrument_any(&raw, None, None, UnixNanos::default())
        .expect("USDC instrument parses")
        .expect("USDC instrument supported");
    (instrument, raw)
}

#[rstest]
#[tokio::test]
async fn test_http_activate_feature_sends_usdc_order_book_feature() {
    let captured = Arc::new(tokio::sync::Mutex::new(None));
    let captured_for_server = captured.clone();
    let router = Router::new().route(
        "/api/v5/account/activate-feature",
        post(move |Json(payload): Json<Value>| {
            let captured = captured_for_server.clone();
            async move {
                *captured.lock().await = Some(payload);
                Json(json!({"code": "0", "msg": "", "data": []}))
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

    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(format!("http://{addr}")),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    client
        .activate_feature(OKX_FEATURE_USDC_ORDER_BOOK)
        .await
        .unwrap();

    let body = captured
        .lock()
        .await
        .clone()
        .expect("activate-feature body");
    assert_eq!(
        body,
        json!({
            "feature": OKX_FEATURE_USDC_ORDER_BOOK,
        })
    );
}

#[rstest]
#[tokio::test]
async fn test_http_activate_feature_raw_client_serializes_feature() {
    let captured = Arc::new(tokio::sync::Mutex::new(None));
    let captured_for_server = captured.clone();
    let router = Router::new().route(
        "/api/v5/account/activate-feature",
        post(move |Json(payload): Json<Value>| {
            let captured = captured_for_server.clone();
            async move {
                *captured.lock().await = Some(payload);
                Json(json!({"code": "0", "msg": "", "data": []}))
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

    let client = OKXRawHttpClient::with_credentials(
        "test_key".to_string(),
        "test_secret".to_string(),
        "test_passphrase".to_string(),
        format!("http://{addr}"),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let params = ActivateFeatureParams {
        feature: OKX_FEATURE_USDC_ORDER_BOOK.to_string(),
    };

    let response = client.activate_feature(params).await.unwrap();
    assert!(response.is_empty());

    let body = captured
        .lock()
        .await
        .clone()
        .expect("activate-feature body");
    assert_eq!(body["feature"], OKX_FEATURE_USDC_ORDER_BOOK);
}

#[rstest]
#[tokio::test]
async fn test_http_place_order_serializes_usd_trade_quote_ccy() {
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(format!("http://{addr}")),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let (instrument, raw) = load_usdc_spot_instrument();
    client.cache_instruments(std::slice::from_ref(&instrument));
    client.cache_trade_quote_ccy_lists([(raw.inst_id, raw.trade_quote_ccy_list.clone())]);
    client.set_spot_trade_quote_ccy(Some("USD".to_string()));

    client
        .place_order_with_domain_types(
            instrument.id(),
            OKXTradeMode::Cash,
            ClientOrderId::from("Ousdquote001"),
            OrderSide::Buy,
            OrderType::Limit,
            Quantity::from("0.01"),
            Some(TimeInForce::Gtc),
            Some(Price::from("100000.0")),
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
            None,
        )
        .await
        .unwrap();

    let body = state.last_order_body.lock().await.clone().unwrap();
    assert_eq!(body["instId"], "BTC-USDC");
    assert_eq!(body["tradeQuoteCcy"], "USD");
}

#[rstest]
#[case::buy_base(OrderSide::Buy, Some(false), Some("base_ccy"))]
#[case::buy_quote(OrderSide::Buy, Some(true), Some("quote_ccy"))]
#[case::buy_default(OrderSide::Buy, None, None)]
#[case::sell_base(OrderSide::Sell, Some(false), None)]
#[case::sell_quote(OrderSide::Sell, Some(true), Some("quote_ccy"))]
#[case::sell_default(OrderSide::Sell, None, None)]
#[tokio::test]
async fn test_http_spot_market_quantity_units(
    #[case] side: OrderSide,
    #[case] quote_quantity: Option<bool>,
    #[case] target: Option<&str>,
    #[values(
        OKXTradeMode::Cash,
        OKXTradeMode::Cross,
        OKXTradeMode::Isolated,
        OKXTradeMode::SpotIsolated
    )]
    mode: OKXTradeMode,
) {
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let client = OKXHttpClient::with_credentials(
        Some("test_key".into()),
        Some("test_secret".into()),
        Some("test_passphrase".into()),
        Some(format!("http://{addr}")),
        5,
        0,
        1,
        1,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();
    let (instrument, _) = load_usdc_spot_instrument();
    let instrument_id = instrument.id();
    client.cache_instrument(instrument);

    let quantity = Quantity::from(if quote_quantity == Some(true) {
        "123.45"
    } else {
        "0.01234567"
    });

    client
        .place_order_with_domain_types(
            instrument_id,
            mode,
            ClientOrderId::from("OUNITS"),
            side,
            OrderType::Market,
            quantity,
            Some(TimeInForce::Gtc),
            None,
            Some(false),
            None,
            quote_quantity,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();

    let body = state.last_order_body.lock().await.clone().unwrap();
    let mut expected = json!({
        "instId": "BTC-USDC", "tdMode": mode.to_string().to_lowercase(),
        "clOrdId": "OUNITS", "side": side.to_string().to_lowercase(),
        "ordType": "market", "sz": quantity.to_string(), "tag": OKX_NAUTILUS_BROKER_ID,
    });

    if let Some(target) = target {
        expected["tgtCcy"] = json!(target);
    }

    assert_eq!(body, expected);
}

#[rstest]
#[tokio::test]
async fn test_http_place_order_omits_trade_quote_ccy_by_default() {
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(format!("http://{addr}")),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let (instrument, raw) = load_usdc_spot_instrument();
    client.cache_instruments(std::slice::from_ref(&instrument));
    client.cache_trade_quote_ccy_lists([(raw.inst_id, raw.trade_quote_ccy_list)]);

    client
        .place_order_with_domain_types(
            instrument.id(),
            OKXTradeMode::Cash,
            ClientOrderId::from("Ousdcdefault01"),
            OrderSide::Buy,
            OrderType::Limit,
            Quantity::from("0.01"),
            Some(TimeInForce::Gtc),
            Some(Price::from("100000.0")),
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
            None,
        )
        .await
        .unwrap();

    let body = state.last_order_body.lock().await.clone().unwrap();
    assert_eq!(body["instId"], "BTC-USDC");
    assert!(body.get("tradeQuoteCcy").is_none());
}

#[rstest]
#[tokio::test]
async fn test_http_place_order_rejects_unlisted_trade_quote_ccy() {
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(format!("http://{addr}")),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let (instrument, raw) = load_usdc_spot_instrument();
    client.cache_instruments(std::slice::from_ref(&instrument));
    client.cache_trade_quote_ccy_lists([(raw.inst_id, raw.trade_quote_ccy_list)]);
    client.set_spot_trade_quote_ccy(Some("EUR".to_string()));

    let error = client
        .place_order_with_domain_types(
            instrument.id(),
            OKXTradeMode::Cash,
            ClientOrderId::from("Obadquote0001"),
            OrderSide::Buy,
            OrderType::Limit,
            Quantity::from("0.01"),
            Some(TimeInForce::Gtc),
            Some(Price::from("100000.0")),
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
            None,
        )
        .await
        .unwrap_err();

    match error {
        OKXHttpError::ValidationError(message) => {
            assert!(message.contains("tradeQuoteCcy 'EUR'"));
            assert!(message.contains("was [USD, USDC]"));
        }
        other => panic!("expected validation error, was {other:?}"),
    }

    assert!(state.last_order_body.lock().await.is_none());
}

#[rstest]
#[tokio::test]
async fn test_http_place_order_preserves_usdc_activation_error_code() {
    let rejection = load_test_data("http_place_order_rejected.json");
    let expected_message = rejection["data"][0]["sMsg"].as_str().unwrap().to_string();
    let state = Arc::new(TestServerState::default());
    *state.place_order_response.lock().await = Some(rejection);
    let addr = start_test_server(state.clone()).await;
    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(format!("http://{addr}")),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let (instrument, raw) = load_usdc_spot_instrument();
    client.cache_instruments(std::slice::from_ref(&instrument));
    client.cache_trade_quote_ccy_lists([(raw.inst_id, raw.trade_quote_ccy_list)]);

    let error = client
        .place_order_with_domain_types(
            instrument.id(),
            OKXTradeMode::Cash,
            ClientOrderId::from("Ousdcnotactive1"),
            OrderSide::Buy,
            OrderType::Limit,
            Quantity::from("0.01"),
            Some(TimeInForce::Gtc),
            Some(Price::from("100000.0")),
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
            None,
        )
        .await
        .unwrap_err();

    let body = state.last_order_body.lock().await.clone().unwrap();
    assert_eq!(body["instId"], "BTC-USDC");

    match &error {
        OKXHttpError::OkxError {
            error_code,
            message,
        } => {
            assert_eq!(error_code, "54109");
            assert_eq!(message, &expected_message);
        }
        other => panic!("expected OkxError, was {other:?}"),
    }

    assert_eq!(
        classify_okx_http_failure(&error),
        CommandFailure::VenueRejected(format!("OKX error 54109: {expected_message}"))
    );
}

#[rstest]
#[tokio::test]
async fn test_http_refresh_account_trade_quote_ccy_lists_from_private_instruments() {
    let router = Router::new().route(
        "/api/v5/account/instruments",
        get(|| async { Json(load_test_data("http_get_instruments_spot_usdc.json")) }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(format!("http://{addr}")),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    client
        .refresh_account_trade_quote_ccy_lists(OKXInstrumentType::Spot, None)
        .await
        .unwrap();

    let lists = client.trade_quote_ccy_lists_snapshot();
    assert_eq!(lists.len(), 1);
    assert_eq!(lists[0].0, Ustr::from("BTC-USDC"));
    assert_eq!(lists[0].1, vec![Ustr::from("USD"), Ustr::from("USDC")]);
}

#[rstest]
#[tokio::test]
async fn test_http_request_instruments_caches_usdc_inst_id_code_and_trade_quote_list() {
    let router = Router::new().route(
        "/api/v5/public/instruments",
        get(|| async { Json(load_test_data("http_get_instruments_spot_usdc.json")) }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    let client = OKXHttpClient::new(
        Some(format!("http://{addr}")),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let (instruments, inst_id_codes) = client
        .request_instruments(OKXInstrumentType::Spot, None)
        .await
        .unwrap();

    assert_eq!(instruments.len(), 1);
    assert_eq!(instruments[0].id(), InstrumentId::from("BTC-USDC.OKX"));
    assert_eq!(inst_id_codes, vec![(Ustr::from("BTC-USDC"), 20459)]);
    assert_eq!(
        client.trade_quote_ccy_lists_snapshot(),
        vec![(
            Ustr::from("BTC-USDC"),
            vec![Ustr::from("USD"), Ustr::from("USDC")]
        )]
    );
}

const NEWEST_TRADE_ID: i64 = 1_000_000;

/// History trades where trade `id` is `spacing_ms` older than trade `id + 1`, the newest one second
/// ago; ids at or below `oldest_id` do not exist, so the history ends there.
fn history_trades_router(spacing_ms: i64, oldest_id: i64) -> Router {
    history_trades_router_with_bad_trade(spacing_ms, oldest_id, None)
}

/// Like `history_trades_router`, with the trade `bad_id` (if any) carrying a price that does
/// not parse.
fn history_trades_router_with_bad_trade(
    spacing_ms: i64,
    oldest_id: i64,
    bad_id: Option<i64>,
) -> Router {
    let now_ms = Timestamp::now().as_millisecond();
    Router::new()
        .route(
            "/api/v5/public/instruments",
            get(|| async { Json(load_test_data("http_get_instruments_spot.json")).into_response() }),
        )
        .route(
            "/api/v5/market/history-trades",
            get(move |Query(params): Query<HashMap<String, String>>| async move {
                let below = params
                    .get("after")
                    .and_then(|s| s.parse::<i64>().ok())
                    .unwrap_or(NEWEST_TRADE_ID + 1);
                let limit = params
                    .get("limit")
                    .and_then(|s| s.parse::<i64>().ok())
                    .unwrap_or(100);

                let data: Vec<Value> = (1..=limit)
                    .map(|i| below - i)
                    .filter(|id| *id > oldest_id)
                    .map(|id| {
                        json!({
                            "instId": "BTC-USD",
                            "side": "buy",
                            "sz": "0.01",
                            "px": if Some(id) == bad_id { "not-a-price" } else { "100000.0" },
                            "tradeId": id.to_string(),
                            "ts": (now_ms - 1_000 - (NEWEST_TRADE_ID - id) * spacing_ms).to_string(),
                        })
                    })
                    .collect();

                Json(json!({"code": "0", "msg": "", "data": data}))
            }),
        )
}

async fn history_trades_client(router: Router) -> OKXHttpClient {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    wait_for_server(addr, "/api/v5/public/instruments").await;
    let client = OKXHttpClient::new(
        Some(format!("http://{addr}")),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    for instrument in load_instruments_any() {
        client.cache_instrument(instrument);
    }

    client
}

const LATEST_TRADES_ONE_PAGE: &[&str] = &["instId=BTC-USD&limit=100"];
const LATEST_TRADES_TWO_PAGES: &[&str] = &[
    "instId=BTC-USD&type=1&limit=100",
    "instId=BTC-USD&type=1&after=999901&limit=1",
];

#[rstest]
#[case::default(None, 1, LATEST_TRADES_ONE_PAGE)]
#[case::zero(Some(0), 1, LATEST_TRADES_ONE_PAGE)]
#[case::one_page(Some(100), 0, LATEST_TRADES_ONE_PAGE)]
#[case::two_pages(Some(101), 1, LATEST_TRADES_TWO_PAGES)]
#[case::same_millisecond(Some(101), 0, LATEST_TRADES_TWO_PAGES)]
#[tokio::test]
async fn test_request_trades_latest_mode_pagination(
    #[case] limit: Option<u32>,
    #[case] spacing_ms: i64,
    #[case] expected_queries: &[&str],
) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

    let router =
        history_trades_router(spacing_ms, 0).layer(map_request(move |request: Request| {
            if let Some(query) = request.uri().query() {
                let query = query.to_string();
                tx.send(query).unwrap();
            }

            async move { request }
        }));

    let client = history_trades_client(router).await;
    let instrument_id = InstrumentId::from("BTC-USD.OKX");

    let (trades, coverage) = client
        .request_trades_with_coverage(instrument_id, None, None, limit)
        .await
        .unwrap();

    let queries: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
    let count = limit.filter(|&n| n != 0).unwrap_or(100) as usize;
    assert_eq!(queries, expected_queries);
    assert_eq!(coverage, OKXHistoryCoverage::Unverified);
    assert_eq!(trades.len(), count);

    let newest = trades.last().unwrap().ts_event.as_i64();

    for (offset, trade) in (0_i64..).zip(trades.iter().rev()) {
        let id = (NEWEST_TRADE_ID - offset).to_string();
        let ts = newest - offset * spacing_ms * 1_000_000;
        assert_eq!(trade.trade_id.as_str(), id);
        assert_eq!(trade.ts_event.as_i64(), ts);
        assert_eq!(trade.ts_init, trade.ts_event);
    }
}

#[rstest]
#[case::exact_start(0, 2)]
#[case::one_nanosecond_later(1, 1)]
#[tokio::test]
async fn test_request_trades_filters_at_the_exact_start(
    #[case] offset_ns: i64,
    #[case] expected_count: usize,
) {
    let client = history_trades_client(history_trades_router(1, 0)).await;
    let instrument_id = InstrumentId::from("BTC-USD.OKX");
    let latest = client
        .request_trades(instrument_id, None, None, Some(2))
        .await
        .unwrap();
    let start = latest[0].ts_event.to_datetime_utc() + SignedDuration::from_nanos(offset_ns);
    let end = latest[1].ts_event.to_datetime_utc();

    let (trades, coverage) = client
        .request_trades_with_coverage(instrument_id, Some(start), Some(end), None)
        .await
        .unwrap();

    assert_eq!(coverage, OKXHistoryCoverage::Complete);
    assert_eq!(trades, latest[2 - expected_count..]);
}

#[rstest]
#[tokio::test]
async fn test_request_trades_coverage_is_complete_when_the_walk_crosses_the_start() {
    // One trade a minute: the start three hours back is crossed on the second page
    let client = history_trades_client(history_trades_router(60_000, 0)).await;
    let start = Timestamp::now() - SignedDuration::from_hours(3);

    let (trades, coverage) = client
        .request_trades_with_coverage(InstrumentId::from("BTC-USD.OKX"), Some(start), None, None)
        .await
        .unwrap();

    assert_eq!(coverage, OKXHistoryCoverage::Complete);
    assert!((179..=181).contains(&trades.len()), "{}", trades.len());
}

#[rstest]
#[tokio::test]
async fn test_request_trades_coverage_is_unverified_when_a_trade_does_not_parse() {
    // The walk crosses the start, but one trade inside the window was dropped
    let router = history_trades_router_with_bad_trade(60_000, 0, Some(NEWEST_TRADE_ID - 10));
    let client = history_trades_client(router).await;
    let start = Timestamp::now() - SignedDuration::from_hours(3);

    let (trades, coverage) = client
        .request_trades_with_coverage(InstrumentId::from("BTC-USD.OKX"), Some(start), None, None)
        .await
        .unwrap();

    assert_eq!(coverage, OKXHistoryCoverage::Unverified);
    assert!((178..=180).contains(&trades.len()), "{}", trades.len());
}

#[rstest]
#[tokio::test]
async fn test_request_trades_without_bounds_keep_their_own_time_as_ts_init() {
    let client = history_trades_client(history_trades_router(60_000, 0)).await;

    let (trades, coverage) = client
        .request_trades_with_coverage(InstrumentId::from("BTC-USD.OKX"), None, None, Some(50))
        .await
        .unwrap();

    assert_eq!(trades.len(), 50);
    assert_eq!(coverage, OKXHistoryCoverage::Unverified);

    for trade in &trades {
        assert_eq!(trade.ts_init, trade.ts_event);
    }
}

#[rstest]
#[tokio::test]
async fn test_request_trades_in_a_past_window_keep_their_own_time_as_ts_init() {
    // The data engine trims responses on ts_init, so it must fall inside the window
    let client = history_trades_client(history_trades_router(60_000, 0)).await;
    let start = Timestamp::now() - SignedDuration::from_hours(3);
    let end = Timestamp::now() - SignedDuration::from_mins(30);

    let (trades, _) = client
        .request_trades_with_coverage(
            InstrumentId::from("BTC-USD.OKX"),
            Some(start),
            Some(end),
            None,
        )
        .await
        .unwrap();

    let start_ns = UnixNanos::from(u64::try_from(start.as_nanosecond()).unwrap());
    let end_ns = UnixNanos::from(u64::try_from(end.as_nanosecond()).unwrap());
    assert!(!trades.is_empty());

    for trade in &trades {
        assert_eq!(trade.ts_init, trade.ts_event);
        assert!(trade.ts_init >= start_ns && trade.ts_init <= end_ns);
    }
}

#[rstest]
#[tokio::test]
async fn test_request_trades_coverage_is_unverified_when_history_ends_before_the_start() {
    // Only 50 trades exist, the last 50 minutes: OKX has nothing older to give
    let client = history_trades_client(history_trades_router(60_000, NEWEST_TRADE_ID - 50)).await;
    let start = Timestamp::now() - SignedDuration::from_hours(3);

    let (trades, coverage) = client
        .request_trades_with_coverage(InstrumentId::from("BTC-USD.OKX"), Some(start), None, None)
        .await
        .unwrap();

    assert_eq!(coverage, OKXHistoryCoverage::Unverified);
    assert_eq!(trades.len(), 50);
}

fn minute_candles(first: Timestamp, count: i64) -> Vec<Value> {
    candles(first, count, 60_000)
}

fn candles(first: Timestamp, count: i64, interval_ms: i64) -> Vec<Value> {
    let template = load_test_data("http_get_candlesticks.json")["data"][0].clone();
    (0..count)
        .map(|index| {
            let mut candle = template.clone();
            candle[0] = json!((first.as_millisecond() + index * interval_ms).to_string());
            candle[3] = json!("33500.1");
            candle[8] = json!("1");
            candle
        })
        .collect()
}

#[rstest]
#[case::start_reached(30, None, OKXHistoryCoverage::Complete)]
#[case::history_starts_after_the_start(-60, None, OKXHistoryCoverage::Unverified)]
#[case::limited(30, Some(10), OKXHistoryCoverage::Unverified)]
#[tokio::test]
async fn test_request_bars_coverage(
    #[case] start_minutes: i64,
    #[case] limit: Option<u32>,
    #[case] expected: OKXHistoryCoverage,
) {
    // Minute candles exist from `first` for a day; the window ends two hours in
    let first: Timestamp = "2026-09-01T00:00:00Z".parse().unwrap();
    let addr = start_candlestick_server(minute_candles(first, 1_440)).await;
    let client = OKXHttpClient::new(
        Some(format!("http://{addr}")),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    for instrument in load_instruments_any() {
        client.cache_instrument(instrument);
    }

    let bar_type = BarType::from("BTC-USD.OKX-1-MINUTE-LAST-EXTERNAL");
    let start = first + SignedDuration::from_mins(start_minutes);
    let end = first + SignedDuration::from_hours(2);

    let (bars, coverage) = client
        .request_bars_with_coverage(bar_type, Some(start), Some(end), limit)
        .await
        .unwrap();

    assert_eq!(coverage, expected);
    assert!(!bars.is_empty());
}

#[rstest]
#[case::aligned_start(1_800, 1_800, 91)]
#[case::unaligned_start(1_830, 1_860, 90)]
#[tokio::test]
async fn test_request_bars_window_follows_the_bar_close_time(
    #[case] start_secs: i64,
    #[case] first_close_secs: i64,
    #[case] expected_len: usize,
) {
    // The data engine trims bars to the window on ts_init (the close), so the bar that
    // closes at the start of the window opens before it and must still be returned
    let first: Timestamp = "2026-09-01T00:00:00Z".parse().unwrap();
    let addr = start_candlestick_server(minute_candles(first, 1_440)).await;
    let client = OKXHttpClient::new(
        Some(format!("http://{addr}")),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    for instrument in load_instruments_any() {
        client.cache_instrument(instrument);
    }

    let bar_type = BarType::from("BTC-USD.OKX-1-MINUTE-LAST-EXTERNAL");
    let start = first + SignedDuration::from_secs(start_secs);
    let end = first + SignedDuration::from_hours(2);

    let (bars, coverage) = client
        .request_bars_with_coverage(bar_type, Some(start), Some(end), None)
        .await
        .unwrap();

    let to_nanos = |ts: Timestamp| UnixNanos::from(u64::try_from(ts.as_nanosecond()).unwrap());
    let first_close = first + SignedDuration::from_secs(first_close_secs);
    assert_eq!(bars.first().unwrap().ts_init, to_nanos(first_close));
    assert_eq!(bars.last().unwrap().ts_init, to_nanos(end));
    assert_eq!(bars.len(), expected_len);
    assert_eq!(coverage, OKXHistoryCoverage::Complete);
}

#[rstest]
#[tokio::test]
async fn test_request_bars_day_window_keeps_the_bar_that_opened_the_day_before() {
    // OKX day candles open at 16:00 UTC (midnight UTC+8) and close a day later
    let template = load_test_data("http_get_candlesticks.json")["data"][0].clone();
    let first: Timestamp = "2026-09-01T16:00:00Z".parse().unwrap();

    let candles: Vec<Value> = (0..30)
        .map(|index| {
            let mut candle = template.clone();
            candle[0] = json!((first.as_millisecond() + index * 86_400_000).to_string());
            candle[8] = json!("1");
            candle
        })
        .collect();

    let addr = start_candlestick_server(candles).await;
    let client = OKXHttpClient::new(
        Some(format!("http://{addr}")),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    for instrument in load_instruments_any() {
        client.cache_instrument(instrument);
    }

    let bar_type = BarType::from("BTC-USD.OKX-1-DAY-LAST-EXTERNAL");
    let start: Timestamp = "2026-09-10T00:00:00Z".parse().unwrap();
    let end: Timestamp = "2026-09-20T00:00:00Z".parse().unwrap();

    let (bars, coverage) = client
        .request_bars_with_coverage(bar_type, Some(start), Some(end), None)
        .await
        .unwrap();

    let to_nanos = |ts: Timestamp| UnixNanos::from(u64::try_from(ts.as_nanosecond()).unwrap());
    let first_open: Timestamp = "2026-09-09T16:00:00Z".parse().unwrap();
    assert_eq!(bars.first().unwrap().ts_event, to_nanos(first_open));
    assert_eq!(bars.len(), 10);
    assert_eq!(coverage, OKXHistoryCoverage::Complete);
}

#[rstest]
#[tokio::test]
async fn test_request_bars_window_with_an_unconfirmed_candle_is_not_covered() {
    // The newest candle in the window is still forming at OKX (confirm = 0)
    let first: Timestamp = "2026-09-01T00:00:00Z".parse().unwrap();
    let mut candles = minute_candles(first, 1_440);
    candles[119][8] = json!("0");
    let addr = start_candlestick_server(candles).await;
    let client = OKXHttpClient::new(
        Some(format!("http://{addr}")),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    for instrument in load_instruments_any() {
        client.cache_instrument(instrument);
    }

    let bar_type = BarType::from("BTC-USD.OKX-1-MINUTE-LAST-EXTERNAL");
    let start = first + SignedDuration::from_mins(30);
    let end = first + SignedDuration::from_hours(2);

    let (bars, coverage) = client
        .request_bars_with_coverage(bar_type, Some(start), Some(end), None)
        .await
        .unwrap();

    assert_eq!(bars.len(), 91);
    assert_eq!(coverage, OKXHistoryCoverage::Unverified);
}

#[rstest]
#[tokio::test]
async fn test_request_bars_month_window_keeps_the_bar_that_closes_after_a_31_day_month() {
    // OKX month candles open at midnight UTC+8 on the 1st; August 2021 has 31 days
    let template = load_test_data("http_get_candlesticks.json")["data"][0].clone();
    let utc8 = jiff::tz::TimeZone::fixed(jiff::tz::offset(8));

    let candles: Vec<Value> = (0..18)
        .map(|index| {
            let open = jiff::civil::date(2021, 1, 1)
                .checked_add(jiff::Span::new().months(index))
                .unwrap()
                .at(0, 0, 0, 0)
                .to_zoned(utc8.clone())
                .unwrap()
                .timestamp();
            let mut candle = template.clone();
            candle[0] = json!(open.as_millisecond().to_string());
            candle[8] = json!("1");
            candle
        })
        .collect();

    let addr = start_candlestick_server(candles).await;
    let client = OKXHttpClient::new(
        Some(format!("http://{addr}")),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    for instrument in load_instruments_any() {
        client.cache_instrument(instrument);
    }

    let bar_type = BarType::from("BTC-USD.OKX-1-MONTH-LAST-EXTERNAL");
    let start: Timestamp = "2021-08-31T00:00:00Z".parse().unwrap();
    let end: Timestamp = "2022-03-01T00:00:00Z".parse().unwrap();

    let (bars, coverage) = client
        .request_bars_with_coverage(bar_type, Some(start), Some(end), None)
        .await
        .unwrap();

    let august_close: Timestamp = "2021-08-31T16:00:00Z".parse().unwrap();
    let to_nanos = |ts: Timestamp| UnixNanos::from(u64::try_from(ts.as_nanosecond()).unwrap());
    assert_eq!(bars.first().unwrap().ts_init, to_nanos(august_close));
    assert_eq!(bars.len(), 7);
    // Month lengths vary, so a month window is never certified as covered
    assert_eq!(coverage, OKXHistoryCoverage::Unverified);
}

#[rstest]
#[tokio::test]
async fn test_request_bars_month_window_does_not_stop_on_a_short_february() {
    // A full history page ends with February 2018, whose bar closes 28 days after January's
    let template = load_test_data("http_get_candlesticks.json")["data"][0].clone();
    let utc8 = jiff::tz::TimeZone::fixed(jiff::tz::offset(8));

    let candles: Vec<Value> = (0..103)
        .map(|index| {
            let open = jiff::civil::date(2017, 11, 1)
                .checked_add(jiff::Span::new().months(index))
                .unwrap()
                .at(0, 0, 0, 0)
                .to_zoned(utc8.clone())
                .unwrap()
                .timestamp();
            let mut candle = template.clone();
            candle[0] = json!(open.as_millisecond().to_string());
            candle[8] = json!("1");
            candle
        })
        .collect();

    let addr = start_candlestick_server(candles).await;
    let client = OKXHttpClient::new(
        Some(format!("http://{addr}")),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    for instrument in load_instruments_any() {
        client.cache_instrument(instrument);
    }

    let bar_type = BarType::from("BTC-USD.OKX-1-MONTH-LAST-EXTERNAL");
    let start: Timestamp = "2018-01-31T12:00:00Z".parse().unwrap();
    let end: Timestamp = "2026-05-31T16:00:00Z".parse().unwrap();

    let (bars, _) = client
        .request_bars_with_coverage(bar_type, Some(start), Some(end), None)
        .await
        .unwrap();

    let january_close: Timestamp = "2018-01-31T16:00:00Z".parse().unwrap();
    let to_nanos = |ts: Timestamp| UnixNanos::from(u64::try_from(ts.as_nanosecond()).unwrap());
    assert_eq!(bars.first().unwrap().ts_init, to_nanos(january_close));
    assert_eq!(bars.len(), 101);
}

/// Funding records every eight hours for the last `days`, answered as OKX does: newest first,
/// `before` and `after` as exclusive bounds, at most 400 a page, which is also the default.
async fn start_funding_rate_server(days: i64) -> SocketAddr {
    let now_ms = Timestamp::now().as_millisecond();
    let interval_ms = 8 * 3_600_000;
    let newest_ms = now_ms - now_ms % interval_ms;
    let records: Vec<i64> = (0..days * 3).map(|i| newest_ms - i * interval_ms).collect();

    let router = Router::new()
        .route(
            "/api/v5/public/instruments",
            get(|| async {
                Json(load_test_data("http_get_instruments_swap.json")).into_response()
            }),
        )
        .route(
            "/api/v5/public/funding-rate-history",
            get(move |Query(params): Query<HashMap<String, String>>| {
                let records = records.clone();

                async move {
                    let before = params.get("before").map(|v| v.parse::<i64>().unwrap());
                    let after = params.get("after").map(|v| v.parse::<i64>().unwrap());
                    let limit = params
                        .get("limit")
                        .map_or(400, |v| v.parse::<usize>().unwrap());

                    let data: Vec<Value> = records
                        .into_iter()
                        .filter(|ts| {
                            before.is_none_or(|b| *ts > b) && after.is_none_or(|a| *ts < a)
                        })
                        .take(limit)
                        .map(|ts| {
                            json!({
                                "instType": "SWAP",
                                "instId": "BTC-USDT-SWAP",
                                "fundingRate": "0.0001",
                                "realizedRate": "0.0001",
                                "fundingTime": ts.to_string(),
                            })
                        })
                        .collect();

                    Json(okx_response(&data))
                }
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    wait_for_server(addr, "/api/v5/public/instruments").await;
    addr
}

#[rstest]
#[case::covered(60, 10, OKXHistoryCoverage::Complete)]
#[case::history_starts_after_the_start(5, 10, OKXHistoryCoverage::Unverified)]
#[case::full_page_before_the_start(150, 150, OKXHistoryCoverage::Truncated)]
#[case::more_than_a_hundred_records_from_between_settlements(60, 40, OKXHistoryCoverage::Complete)]
#[tokio::test]
async fn test_request_funding_rates_coverage(
    #[case] history_days: i64,
    #[case] window_days: i64,
    #[case] expected: OKXHistoryCoverage,
) {
    let addr = start_funding_rate_server(history_days).await;
    let client = OKXHttpClient::new(
        Some(format!("http://{addr}")),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    for instrument in load_swap_instruments_any() {
        client.cache_instrument(instrument);
    }

    let start = Timestamp::now() - SignedDuration::from_hours(window_days * 24);

    let (rates, coverage) = client
        .request_funding_rates_with_coverage(
            InstrumentId::from("BTC-USDT-SWAP.OKX"),
            Some(start),
            None,
            None,
        )
        .await
        .unwrap();

    assert_eq!(coverage, expected);
    assert!(!rates.is_empty());
}

#[rstest]
#[tokio::test]
async fn test_request_funding_rates_keeps_records_on_the_window_bounds() {
    let addr = start_funding_rate_server(10).await;
    let client = OKXHttpClient::new(
        Some(format!("http://{addr}")),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    for instrument in load_swap_instruments_any() {
        client.cache_instrument(instrument);
    }

    // Both bounds land exactly on funding times, which OKX treats as exclusive
    let interval_ms = 8 * 3_600_000;
    let now_ms = Timestamp::now().as_millisecond();
    let newest_ms = now_ms - now_ms % interval_ms;
    let start = Timestamp::from_millisecond(newest_ms - 10 * interval_ms).unwrap();
    let end = Timestamp::from_millisecond(newest_ms - 2 * interval_ms).unwrap();

    let (rates, coverage) = client
        .request_funding_rates_with_coverage(
            InstrumentId::from("BTC-USDT-SWAP.OKX"),
            Some(start),
            Some(end),
            None,
        )
        .await
        .unwrap();

    let to_nanos = |ts: Timestamp| UnixNanos::from(u64::try_from(ts.as_nanosecond()).unwrap());
    assert_eq!(rates.first().unwrap().ts_event, to_nanos(start));
    assert_eq!(rates.last().unwrap().ts_event, to_nanos(end));
    assert_eq!(rates.len(), 9);
    assert_eq!(coverage, OKXHistoryCoverage::Complete);
}

#[rstest]
#[tokio::test]
async fn test_request_funding_rates_respects_a_start_with_sub_millisecond_precision() {
    let addr = start_funding_rate_server(10).await;
    let client = OKXHttpClient::new(
        Some(format!("http://{addr}")),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    for instrument in load_swap_instruments_any() {
        client.cache_instrument(instrument);
    }

    // The start falls 1 ns after a funding time, the end exactly on one
    let interval_ms = 8 * 3_600_000;
    let now_ms = Timestamp::now().as_millisecond();
    let newest_ms = now_ms - now_ms % interval_ms;
    let settlement = Timestamp::from_millisecond(newest_ms - 10 * interval_ms).unwrap();
    let start = Timestamp::from_nanosecond(settlement.as_nanosecond() + 1).unwrap();
    let end = Timestamp::from_millisecond(newest_ms - 2 * interval_ms).unwrap();

    let (rates, coverage) = client
        .request_funding_rates_with_coverage(
            InstrumentId::from("BTC-USDT-SWAP.OKX"),
            Some(start),
            Some(end),
            None,
        )
        .await
        .unwrap();

    let to_nanos = |ts: Timestamp| UnixNanos::from(u64::try_from(ts.as_nanosecond()).unwrap());
    let next = Timestamp::from_millisecond(newest_ms - 9 * interval_ms).unwrap();
    assert_eq!(rates.first().unwrap().ts_event, to_nanos(next));
    assert_eq!(rates.last().unwrap().ts_event, to_nanos(end));
    assert_eq!(rates.len(), 8);
    assert_eq!(coverage, OKXHistoryCoverage::Complete);
}

#[rstest]
#[case::one_record_left_after_the_trim(10, 1, 1, OKXHistoryCoverage::Complete)]
#[case::full_page_holding_the_trimmed_record(150, 399, 399, OKXHistoryCoverage::Complete)]
#[tokio::test]
async fn test_request_funding_rates_judges_coverage_on_the_page_before_the_trim(
    #[case] history_days: i64,
    #[case] settlements_after_start: i64,
    #[case] expected_rows: usize,
    #[case] expected: OKXHistoryCoverage,
) {
    let addr = start_funding_rate_server(history_days).await;
    let client = OKXHttpClient::new(
        Some(format!("http://{addr}")),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    for instrument in load_swap_instruments_any() {
        client.cache_instrument(instrument);
    }

    // The start falls 1 ns after a settlement, as for a catalog gap that follows stored data;
    // the page proves the window is covered with that settlement, which is then trimmed
    let interval_ms = 8 * 3_600_000;
    let now_ms = Timestamp::now().as_millisecond();
    let newest_ms = now_ms - now_ms % interval_ms;
    let settlement_ms = newest_ms - settlements_after_start * interval_ms;
    let settlement = Timestamp::from_millisecond(settlement_ms).unwrap();
    let start = Timestamp::from_nanosecond(settlement.as_nanosecond() + 1).unwrap();

    let end = (settlements_after_start == 1).then(|| {
        Timestamp::from_millisecond(settlement_ms + interval_ms + interval_ms / 2).unwrap()
    });

    let (rates, coverage) = client
        .request_funding_rates_with_coverage(
            InstrumentId::from("BTC-USDT-SWAP.OKX"),
            Some(start),
            end,
            None,
        )
        .await
        .unwrap();

    let to_nanos = |ts: Timestamp| UnixNanos::from(u64::try_from(ts.as_nanosecond()).unwrap());
    let first = Timestamp::from_millisecond(settlement_ms + interval_ms).unwrap();
    assert_eq!(rates.first().unwrap().ts_event, to_nanos(first));
    assert_eq!(rates.len(), expected_rows);
    assert_eq!(coverage, expected);
}

#[rstest]
#[tokio::test]
async fn test_request_funding_rates_is_unverified_when_the_record_at_the_start_is_missing() {
    let addr = start_funding_rate_server(10).await;
    let client = OKXHttpClient::new(
        Some(format!("http://{addr}")),
        60,
        3,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    for instrument in load_swap_instruments_any() {
        client.cache_instrument(instrument);
    }

    // History ends one interval after the start, which falls on a funding time
    let interval_ms = 8 * 3_600_000;
    let now_ms = Timestamp::now().as_millisecond();
    let oldest_ms = now_ms - now_ms % interval_ms - 29 * interval_ms;
    let start = Timestamp::from_millisecond(oldest_ms - interval_ms).unwrap();

    let (rates, coverage) = client
        .request_funding_rates_with_coverage(
            InstrumentId::from("BTC-USDT-SWAP.OKX"),
            Some(start),
            None,
            None,
        )
        .await
        .unwrap();

    assert_eq!(rates.len(), 30);
    assert_eq!(coverage, OKXHistoryCoverage::Unverified);
}

#[tokio::test]
async fn test_authenticated_client_rejects_redirects() {
    assert_http_redirect_rejected(|url| async move {
        let client = OKXRawHttpClient::with_credentials(
            "key".into(),
            "secret".into(),
            "pass".into(),
            url,
            3,
            0,
            1,
            1,
            OKXEnvironment::Demo,
            None,
        )
        .unwrap();
        let error = client.get_account_configuration().await.unwrap_err();

        let OKXHttpError::UnexpectedStatus { status, .. } = error else {
            panic!("expected rejected redirect, received {error:?}");
        };

        status.as_u16()
    })
    .await;
}

#[rstest]
#[case::public(false)]
#[case::authenticated(true)]
#[tokio::test]
async fn test_configured_http_timeout_exceeds_sixty_seconds(#[case] authenticated: bool) {
    let arrived = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let arrived_handler = Arc::clone(&arrived);
    let release_handler = Arc::clone(&release);

    let router = Router::new().route(
        "/api/v5/public/instruments",
        get(move || {
            let arrived = Arc::clone(&arrived_handler);
            let release = Arc::clone(&release_handler);

            async move {
                arrived.notify_one();
                release.notified().await;
                Json(load_test_data("http_get_instruments_spot.json"))
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    let base_url = format!("http://{address}");

    let client = if authenticated {
        OKXRawHttpClient::with_credentials(
            "timeout-key".to_string(),
            "timeout-secret".to_string(),
            "timeout-passphrase".to_string(),
            base_url,
            90,
            0,
            1,
            1,
            OKXEnvironment::Demo,
            None,
        )
        .unwrap()
    } else {
        OKXRawHttpClient::new(Some(base_url), 90, 0, 1, 1, OKXEnvironment::Demo, None).unwrap()
    };

    let params = GetInstrumentsParamsBuilder::default()
        .inst_type(OKXInstrumentType::Spot)
        .build()
        .unwrap();
    let mut request = Box::pin(client.get_instruments(params));
    tokio::select! {
        () = arrived.notified() => {},
        result = &mut request => panic!("Request completed before response gate: {result:?}"),
    }
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(61)).await;
    assert!(
        futures_util::poll!(&mut request).is_pending(),
        "configured 90-second request must survive 61 seconds"
    );
    tokio::time::resume();
    release.notify_one();
    let instruments = request.await.unwrap();
    assert_eq!(instruments[0].inst_id.as_str(), "BTC-USD");
    server.abort();
}

#[rstest]
#[tokio::test]
async fn test_option_instrument_recovery_includes_family() {
    let router = Router::new().route(
        "/api/v5/public/instruments",
        get(|Query(params): Query<HashMap<String, String>>| async move {
            assert_eq!(params.get("instType").map(String::as_str), Some("OPTION"));
            assert_eq!(
                params.get("instFamily").map(String::as_str),
                Some("BTC-USD")
            );
            assert_eq!(
                params.get("instId").map(String::as_str),
                Some("BTC-USD-241217-92000-C")
            );
            let mut response = load_test_data("http_get_instruments_option.json");
            response["data"]
                .as_array_mut()
                .unwrap()
                .retain(|row| row["instId"] == "BTC-USD-241217-92000-C");
            Json(response)
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let client = OKXHttpClient::new(
        Some(format!("http://{address}")),
        2,
        0,
        1,
        1,
        OKXEnvironment::Demo,
        None,
    )
    .unwrap();
    let instrument_id = InstrumentId::from("BTC-USD-241217-92000-C.OKX");
    let instrument = client.request_instrument(instrument_id).await.unwrap();
    assert_eq!(instrument.id(), instrument_id);
    assert_eq!(
        client.get_instrument(&instrument_id.symbol.inner()),
        Some(instrument)
    );
    server.abort();
}

#[rstest]
#[case(None)]
#[case(Some(OKXInstrumentType::Swap))]
#[tokio::test]
async fn test_targeted_fill_recovers_missing_instrument(
    #[case] instrument_type: Option<OKXInstrumentType>,
) {
    let lookups = Arc::new(AtomicUsize::new(0));
    let lookup_count = Arc::clone(&lookups);
    let router = Router::new()
        .route(
            "/api/v5/public/instruments",
            get(move |Query(params): Query<HashMap<String, String>>| {
                lookup_count.fetch_add(1, Ordering::Relaxed);

                async move {
                    assert_eq!(
                        params.get("instId").map(String::as_str),
                        Some("BTC-USDT-SWAP")
                    );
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
            "/api/v5/trade/fills",
            get(|Query(params): Query<HashMap<String, String>>| async move {
                assert_eq!(params.get("instType").map(String::as_str), Some("SWAP"));
                assert_eq!(
                    params.get("instId").map(String::as_str),
                    Some("BTC-USDT-SWAP")
                );
                let mut fill = load_test_data("http_transaction_detail.json");
                fill["instType"] = json!("SWAP");
                fill["instId"] = json!("BTC-USDT-SWAP");
                fill["fillSz"] = json!("1");
                Json(json!({"code":"0","msg":"","data":[fill]}))
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let client = OKXHttpClient::with_credentials(
        Some("key".into()),
        Some("secret".into()),
        Some("passphrase".into()),
        Some(format!("http://{address}")),
        2,
        0,
        1,
        1,
        OKXEnvironment::Demo,
        None,
    )
    .unwrap();
    let instrument_id = InstrumentId::from("BTC-USDT-SWAP.OKX");
    let reports = client
        .request_fill_reports(
            AccountId::from("OKX-001"),
            instrument_type,
            Some(instrument_id),
            None,
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].instrument_id, instrument_id);
    assert_eq!(reports[0].trade_id, "123456789".into());
    assert_eq!(reports[0].last_qty, Quantity::from("1"));
    assert_eq!(lookups.load(Ordering::Relaxed), 1);
    server.abort();
}
