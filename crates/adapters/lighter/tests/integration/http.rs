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

//! Integration tests for the Lighter HTTP client using a mock Axum server.

use std::{
    collections::HashMap,
    num::NonZeroU32,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use axum::{
    Router,
    body::Bytes,
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use jiff::Timestamp;
use nautilus_core::{UnixNanos, string::secret::SecretString};
use nautilus_lighter::{
    common::enums::{
        LighterCandleResolution, LighterEnvironment, LighterFundingResolution, LighterMarketStatus,
        LighterOrderBookFilter, LighterTxType,
    },
    config::LighterBinaryOptionsConfig,
    http::{
        client::{
            LIGHTER_CANDLES_MAX_LIMIT, LIGHTER_EVENTS_MAX_IDS, LIGHTER_FUNDINGS_MAX_LIMIT,
            LIGHTER_REST_PAGE_SIZE, LighterHttpClient, LighterRawHttpClient,
        },
        error::LighterHttpError,
        models::{LighterSendTxBatchRequest, LighterSendTxRequest},
        query::{
            LighterAccountActiveOrdersQuery, LighterAccountActiveOrdersQueryBuilder,
            LighterAccountInactiveOrdersQuery, LighterAccountInactiveOrdersQueryBuilder,
            LighterAccountLookup, LighterAccountOrdersQuery, LighterAccountOrdersQueryBuilder,
            LighterAccountQuery, LighterCandlesQuery, LighterCandlesQueryBuilder, LighterEventKind,
            LighterEventsQuery, LighterFundingsQuery, LighterMakerOnlyApiKeysQuery,
            LighterMakerOnlyApiKeysQueryBuilder, LighterNextNonceQuery,
            LighterOrderBookDetailsQuery, LighterOrderBookDetailsQueryBuilder,
            LighterOrderBookOrdersQuery, LighterOrderBooksQuery, LighterOrderBooksQueryBuilder,
            LighterRecentTradesQuery, LighterSortDirection, LighterTradeQueryType,
            LighterTradeRole, LighterTradeSortBy, LighterTradesQuery, LighterTradesQueryBuilder,
        },
    },
};
use nautilus_model::{
    data::{Bar, BarSpecification, BarType, FundingRateUpdate},
    enums::{
        AggregationSource, AggressorSide, BarAggregation, BookAction, OrderSide, PriceType,
        RecordFlag,
    },
    identifiers::{InstrumentId, Symbol, Venue},
    instruments::{CryptoPerpetual, Instrument, InstrumentAny},
    types::{Price, Quantity, currency::Currency},
};
use nautilus_network::{
    ratelimiter::quota::Quota,
    retry::{RetryConfig, RetryManager},
};
use nautilus_testkit::http::assert_http_redirect_rejected;
use rstest::rstest;
use rust_decimal::Decimal;

const HTTP_NEXT_NONCE: &str = include_str!("../../test_data/http_next_nonce.json");
const HTTP_ORDER_BOOK_DETAILS: &str = include_str!("../../test_data/http_order_book_details.json");
const HTTP_ORDER_BOOK_ORDERS: &str = include_str!("../../test_data/http_order_book_orders.json");
const HTTP_ORDER_BOOKS: &str = include_str!("../../test_data/http_order_books.json");
const HTTP_ORDERS: &str = include_str!("../../test_data/http_orders.json");
const HTTP_RECENT_TRADES: &str = include_str!("../../test_data/http_recent_trades.json");
const HTTP_CANDLES: &str = include_str!("../../test_data/http_candles.json");
const HTTP_FUNDINGS: &str = include_str!("../../test_data/http_fundings.json");
const HTTP_ACCOUNT: &str = include_str!("../../test_data/http_account.json");
const HTTP_BINARY_OPTION_EVENTS: &str =
    include_str!("../../test_data/http_binary_option_events.json");
const MINUTE_MS: i64 = 60_000;
const HISTORY_REQUEST_PAGE_CAP: usize = 500;

#[derive(Clone)]
struct IncompleteCandlesState {
    completed_start_ms: i64,
    incomplete_start_ms: i64,
}

#[derive(Clone)]
struct LatestCandlesState {
    end_ms: i64,
}

#[derive(Clone)]
struct PaginatedCandlesState {
    start_ms: i64,
    calls: Arc<AtomicUsize>,
}

#[derive(Clone)]
struct PaginatedFundingsState {
    start_ms: i64,
    calls: Arc<AtomicUsize>,
}

#[derive(Clone)]
struct LatestFundingsState {
    end_ms: i64,
}

#[derive(Clone)]
struct CappedHistoryState {
    calls: Arc<AtomicUsize>,
    page_count: usize,
    row_page: Option<usize>,
}

#[tokio::test]
async fn test_authenticated_client_rejects_redirects() {
    assert_http_redirect_rejected(|url| async move {
        let client =
            LighterRawHttpClient::new(LighterEnvironment::Testnet, Some(url), 3, None).unwrap();
        let query = LighterOrderBooksQuery::default();
        let error = client.get_order_books(&query).await.unwrap_err();

        let LighterHttpError::Http { status, .. } = error else {
            panic!("expected HTTP redirect status, was {error:?}");
        };

        status
    })
    .await;
}

#[tokio::test]
async fn raw_client_get_order_books_sends_query_and_parses_response() {
    let base_url =
        spawn_server(Router::new().route("/api/v1/orderBooks", get(handle_order_books))).await;
    let client =
        LighterRawHttpClient::new(LighterEnvironment::Mainnet, Some(base_url), 10, None).unwrap();
    let query = LighterOrderBooksQueryBuilder::default()
        .market_id(0)
        .filter(LighterOrderBookFilter::Perp)
        .build()
        .unwrap();

    let response = client.get_order_books(&query).await.unwrap();

    assert_eq!(response.code, 200);
    assert_eq!(response.order_books.len(), 1);
    assert_eq!(response.order_books[0].market_id, 0);
}

#[tokio::test]
async fn raw_client_get_order_book_details_sends_query_and_parses_response() {
    let base_url = spawn_server(Router::new().route(
        "/api/v1/orderBookDetails",
        get(handle_order_book_details_filtered),
    ))
    .await;
    let client = raw_client(base_url);
    let query = LighterOrderBookDetailsQueryBuilder::default()
        .market_id(0)
        .filter(LighterOrderBookFilter::Perp)
        .build()
        .unwrap();

    let response = client.get_order_book_details(&query).await.unwrap();

    assert_eq!(response.code, 200);
    assert_eq!(response.order_book_details.len(), 1);
    assert_eq!(response.order_book_details[0].order_book.market_id, 0);
}

#[tokio::test]
async fn raw_client_get_order_book_orders_sends_query_and_parses_response() {
    let base_url =
        spawn_server(Router::new().route("/api/v1/orderBookOrders", get(handle_order_book_orders)))
            .await;
    let client = raw_client(base_url);

    let query = LighterOrderBookOrdersQuery {
        market_id: 0,
        limit: 25,
    };

    let response = client.get_order_book_orders(&query).await.unwrap();

    assert_eq!(response.code, 200);
    assert_eq!(response.asks.len(), 1);
    assert_eq!(response.bids.len(), 1);
}

#[tokio::test]
async fn raw_client_get_trades_sends_paginated_query_and_parses_response() {
    let base_url = spawn_server(Router::new().route("/api/v1/trades", get(handle_trades))).await;
    let client = raw_client(base_url);
    let query = LighterTradesQueryBuilder::default()
        .authorization("bearer-token")
        .market_id(0)
        .account_index(712_440)
        .order_index(281_476_929_510_110)
        .sort_by(LighterTradeSortBy::Timestamp)
        .sort_dir(LighterSortDirection::Desc)
        .cursor("cursor-1")
        .from_timestamp(1_700_000_000_000)
        .ask_filter(1)
        .role(LighterTradeRole::Maker)
        .trade_type(LighterTradeQueryType::Trade)
        .limit(50)
        .aggregate(true)
        .build()
        .unwrap();

    let response = client.get_trades(&query).await.unwrap();

    assert_eq!(response.code, 200);
    assert_eq!(response.trades.len(), 1);
}

#[rstest]
#[case::trades("trades")]
#[case::active("accountActiveOrders")]
#[case::inactive("accountInactiveOrders")]
#[case::orders("accountOrders")]
#[case::maker_only("getMakerOnlyApiKeys")]
#[tokio::test]
async fn raw_client_sends_auth_only_in_header(
    #[case] endpoint: &str,
    #[values(None, Some("header-token"))] authorization: Option<&'static str>,
    #[values(None, Some("legacy-token"))] auth: Option<&'static str>,
) {
    let expected_header = authorization.or(auth);
    let mut expected_params = HashMap::from([("account_index".to_string(), "712440".to_string())]);

    match endpoint {
        "trades" => {
            expected_params.extend([
                ("market_id".to_string(), "3".to_string()),
                ("sort_by".to_string(), "timestamp".to_string()),
                ("limit".to_string(), "25".to_string()),
            ]);
        }
        "accountActiveOrders" => {
            expected_params.insert("market_id".to_string(), "3".to_string());
        }
        "accountInactiveOrders" => {
            expected_params.insert("limit".to_string(), "25".to_string());
        }
        "accountOrders" => {
            expected_params.insert("client_order_indexes".to_string(), "42,43".to_string());
        }
        "getMakerOnlyApiKeys" => {}
        _ => unreachable!(),
    }

    let body = match endpoint {
        "trades" => HTTP_RECENT_TRADES.to_string(),
        "getMakerOnlyApiKeys" => {
            serde_json::json!({"code": 200, "api_key_indexes": [5]}).to_string()
        }
        _ => HTTP_ORDERS.to_string(),
    };

    let path = format!("/api/v1/{endpoint}");

    let base_url = spawn_server(Router::new().route(
        &path,
        get(
            move |headers: HeaderMap, Query(params): Query<HashMap<String, String>>| {
                let expected_params = expected_params.clone();
                let body = body.clone();

                async move {
                    assert_eq!(
                        headers
                            .get("authorization")
                            .map(|value| value.to_str().unwrap()),
                        expected_header
                    );
                    assert_eq!(params, expected_params);
                    (StatusCode::OK, body).into_response()
                }
            },
        ),
    ))
    .await;

    let client = raw_client(base_url);
    let authorization = authorization.map(SecretString::from);
    let auth = auth.map(SecretString::from);

    let code = match endpoint {
        "trades" => {
            client
                .get_trades(&LighterTradesQuery {
                    authorization,
                    auth,
                    market_id: Some(3),
                    account_index: Some(712_440),
                    sort_by: LighterTradeSortBy::Timestamp,
                    limit: 25,
                    ..Default::default()
                })
                .await
                .unwrap()
                .code
        }
        "accountActiveOrders" => {
            client
                .get_account_active_orders(&LighterAccountActiveOrdersQuery {
                    authorization,
                    auth,
                    account_index: 712_440,
                    market_id: 3,
                    market_type: None,
                })
                .await
                .unwrap()
                .code
        }
        "accountInactiveOrders" => {
            client
                .get_account_inactive_orders(&LighterAccountInactiveOrdersQuery {
                    authorization,
                    auth,
                    account_index: 712_440,
                    market_id: None,
                    market_type: None,
                    ask_filter: None,
                    between_timestamps: None,
                    cursor: None,
                    limit: 25,
                })
                .await
                .unwrap()
                .code
        }
        "accountOrders" => {
            client
                .get_account_orders(&LighterAccountOrdersQuery {
                    authorization,
                    auth,
                    account_index: 712_440,
                    client_order_indexes: vec![42, 43],
                })
                .await
                .unwrap()
                .code
        }
        "getMakerOnlyApiKeys" => {
            client
                .get_maker_only_api_keys(&LighterMakerOnlyApiKeysQuery {
                    authorization,
                    auth,
                    account_index: 712_440,
                })
                .await
                .unwrap()
                .code
        }
        _ => unreachable!(),
    };

    assert_eq!(code, 200);
}

#[tokio::test]
async fn raw_client_get_candles_sends_query_and_parses_response() {
    let base_url = spawn_server(Router::new().route("/api/v1/candles", get(handle_candles))).await;
    let client = raw_client(base_url);
    let query = LighterCandlesQueryBuilder::default()
        .market_id(0)
        .resolution(LighterCandleResolution::OneMinute)
        .start_timestamp(1_700_000_000_000)
        .end_timestamp(1_700_000_120_000)
        .count_back(i64::from(LIGHTER_CANDLES_MAX_LIMIT))
        .set_timestamp_to_end(false)
        .build()
        .unwrap();

    let response = client.get_candles(&query).await.unwrap();

    assert_eq!(response.code, 200);
    assert_eq!(response.resolution, LighterCandleResolution::OneMinute);
    assert_eq!(response.candles.len(), 2);
    assert_eq!(response.candles[0].timestamp, 1_700_000_000_000);
}

#[tokio::test]
async fn raw_client_get_fundings_sends_query_and_parses_response() {
    let base_url =
        spawn_server(Router::new().route("/api/v1/fundings", get(handle_fundings))).await;
    let client = raw_client(base_url);

    let query = LighterFundingsQuery {
        market_id: 0,
        resolution: LighterFundingResolution::OneHour,
        start_timestamp: 1_778_702_400_000,
        end_timestamp: 1_778_706_000_000,
        count_back: 2,
    };

    let response = client.get_fundings(&query).await.unwrap();

    assert_eq!(response.code, 200);
    assert_eq!(response.resolution, LighterFundingResolution::OneHour);
    assert_eq!(response.fundings.len(), 2);
}

#[tokio::test]
async fn raw_client_get_trades_serializes_lighter_rest_page_size() {
    // Anchors the venue's `limit <= 100` contract through URL serialization.
    let base_url = spawn_server(
        Router::new().route("/api/v1/trades", get(handle_trades_with_page_size_limit)),
    )
    .await;
    let client = raw_client(base_url);
    let query = LighterTradesQueryBuilder::default()
        .auth("auth-token")
        .market_id(0)
        .account_index(712_440)
        .sort_by(LighterTradeSortBy::Timestamp)
        .sort_dir(LighterSortDirection::Desc)
        .limit(LIGHTER_REST_PAGE_SIZE)
        .build()
        .unwrap();

    let response = client.get_trades(&query).await.unwrap();

    assert_eq!(response.code, 200);
    assert_eq!(LIGHTER_REST_PAGE_SIZE, 100); // venue contract.
}

#[tokio::test]
async fn raw_client_get_account_orders_sends_auth_headers_and_parses_response() {
    let base_url = spawn_server(
        Router::new()
            .route(
                "/api/v1/accountActiveOrders",
                get(handle_account_active_orders),
            )
            .route(
                "/api/v1/accountInactiveOrders",
                get(handle_account_inactive_orders),
            ),
    )
    .await;
    let client = raw_client(base_url);
    let active_query = LighterAccountActiveOrdersQueryBuilder::default()
        .auth("auth-token")
        .account_index(712_440)
        .market_id(0)
        .build()
        .unwrap();
    let inactive_query = LighterAccountInactiveOrdersQueryBuilder::default()
        .authorization("bearer-token")
        .account_index(712_440)
        .market_id(0)
        .ask_filter(1)
        .between_timestamps("1700000000-1700003600")
        .cursor("cursor-1")
        .limit(50)
        .build()
        .unwrap();

    let active = client
        .get_account_active_orders(&active_query)
        .await
        .unwrap();
    let inactive = client
        .get_account_inactive_orders(&inactive_query)
        .await
        .unwrap();

    assert_eq!(active.orders.len(), 1);
    assert_eq!(inactive.next_cursor.as_deref(), Some("cursor-1"));
}

#[rstest]
#[case::single(vec![42])]
#[case::multiple(vec![42, 43, 44])]
#[tokio::test]
async fn raw_client_get_account_orders_serializes_client_order_indexes(#[case] indexes: Vec<i64>) {
    let expected_indexes = indexes.clone();
    let base_url = spawn_server(Router::new().route(
        "/api/v1/accountOrders",
        get(
            move |headers: HeaderMap,
                  Query(params): Query<HashMap<String, String>>,
                  Query(query): Query<LighterAccountOrdersQuery>| {
                let expected_indexes = expected_indexes.clone();

                async move {
                    assert_eq!(
                        headers
                            .get("authorization")
                            .map(|value| value.to_str().unwrap()),
                        Some("auth-token")
                    );
                    assert!(!params.contains_key("authorization"));
                    assert!(!params.contains_key("auth"));
                    assert_eq!(query.account_index, 712_440);
                    assert_eq!(query.client_order_indexes, expected_indexes);
                    (StatusCode::OK, HTTP_ORDERS).into_response()
                }
            },
        ),
    ))
    .await;

    let client = raw_client(base_url);
    let query = LighterAccountOrdersQueryBuilder::default()
        .auth("auth-token")
        .account_index(712_440)
        .client_order_indexes(indexes)
        .build()
        .unwrap();

    let response = client.get_account_orders(&query).await.unwrap();

    assert_eq!(response.code, 200);
    assert_eq!(response.message, None);
    assert_eq!(response.next_cursor.as_deref(), Some("cursor-1"));
    assert_eq!(response.orders.len(), 1);
    assert_eq!(response.orders[0].client_order_index, 42);
}

#[rstest]
#[case::empty(vec![])]
#[case::too_many((1..=21).collect::<Vec<i64>>())]
#[tokio::test]
async fn raw_client_get_account_orders_rejects_invalid_index_counts_before_request(
    #[case] indexes: Vec<i64>,
) {
    let calls = Arc::new(AtomicUsize::new(0));
    let requests = Arc::clone(&calls);
    let base_url = spawn_server(Router::new().route(
        "/api/v1/accountOrders",
        get(move || {
            let calls = Arc::clone(&requests);
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                (StatusCode::OK, HTTP_ORDERS).into_response()
            }
        }),
    ))
    .await;

    let client = raw_client(base_url);
    let query = LighterAccountOrdersQueryBuilder::default()
        .account_index(712_440)
        .client_order_indexes(indexes)
        .build()
        .unwrap();

    let error = client.get_account_orders(&query).await.unwrap_err();

    assert!(
        matches!(error, LighterHttpError::Parse(message) if message.contains("between 1 and 20"))
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn raw_client_get_next_nonce_sends_query_and_parses_response() {
    let base_url =
        spawn_server(Router::new().route("/api/v1/nextNonce", get(handle_next_nonce))).await;
    let client = raw_client(base_url);

    let query = LighterNextNonceQuery {
        account_index: 12_345,
        api_key_index: 5,
    };

    let response = client.get_next_nonce(&query).await.unwrap();

    assert_eq!(response.code, 200);
    assert_eq!(response.nonce, 1_234_567_890);
}

#[tokio::test]
async fn domain_client_single_instrument_only_registers_the_requested_market() {
    let base_url = spawn_server(Router::new().route(
        "/api/v1/orderBookDetails",
        get(|| async {
            let mut payload: serde_json::Value =
                serde_json::from_str(HTTP_ORDER_BOOK_DETAILS).unwrap();
            let mut unrelated = payload["order_book_details"][0].clone();
            unrelated["market_id"] = serde_json::json!(1);
            unrelated["symbol"] = serde_json::json!("BTC");
            payload["order_book_details"]
                .as_array_mut()
                .unwrap()
                .push(unrelated);
            axum::Json(payload)
        }),
    ))
    .await;

    let client =
        LighterHttpClient::new(LighterEnvironment::Mainnet, Some(base_url), 10, None).unwrap();
    let id = InstrumentId::from("ETH-PERP.LIGHTER");

    let instrument = client.request_instrument(id).await.unwrap();

    assert_eq!(instrument.id(), id);
    assert_eq!(client.market_registry().market_index(&id), Some(0));
    assert_eq!(client.market_registry().instrument_id(1), None);
}

#[tokio::test]
async fn domain_client_get_maker_only_api_keys_sends_authorization_header() {
    let base_url = spawn_server(Router::new().route(
        "/api/v1/getMakerOnlyApiKeys",
        get(handle_maker_only_api_keys),
    ))
    .await;
    let client =
        LighterHttpClient::new(LighterEnvironment::Mainnet, Some(base_url), 10, None).unwrap();

    let response = client
        .get_maker_only_api_keys(712_440, "auth-token")
        .await
        .unwrap();

    assert_eq!(response.code, 200);
    assert_eq!(response.api_key_indexes, vec![5]);
}

#[tokio::test]
async fn raw_client_get_maker_only_api_keys_maps_auth_query_field_to_authorization_header() {
    let base_url = spawn_server(Router::new().route(
        "/api/v1/getMakerOnlyApiKeys",
        get(handle_maker_only_api_keys),
    ))
    .await;
    let client = raw_client(base_url);
    let query = LighterMakerOnlyApiKeysQueryBuilder::default()
        .auth("auth-token")
        .account_index(712_440)
        .build()
        .unwrap();

    let response = client.get_maker_only_api_keys(&query).await.unwrap();

    assert_eq!(response.code, 200);
    assert_eq!(response.api_key_indexes, vec![5]);
}

#[tokio::test]
async fn raw_client_use_referral_posts_urlencoded_form_with_authorization_header() {
    let base_url =
        spawn_server(Router::new().route("/api/v1/referral/use", post(handle_referral_use))).await;
    let client = raw_client(base_url);

    let response = client
        .use_referral(
            "0x0000000000000000000000000000000000000000",
            "NAUTILUS",
            "auth-token",
        )
        .await
        .unwrap();

    assert_eq!(response.code, 200);
    assert_eq!(response.message, None);
}

#[tokio::test]
async fn raw_client_send_tx_posts_form_and_parses_response() {
    let base_url = spawn_server(Router::new().route("/api/v1/sendTx", post(handle_send_tx))).await;
    let client = raw_client(base_url);
    let request = LighterSendTxRequest::new(
        LighterTxType::CreateOrder as u8,
        r#"{"AccountIndex":1,"Nonce":2,"Sig":"0xsig"}"#,
    )
    .with_price_protection(true);

    let response = client.send_tx(&request).await.unwrap();

    assert_eq!(response.code, 200);
    assert_eq!(response.tx_hash, "0xabc");
    assert_eq!(response.predicted_execution_time_ms, 1_751_465_474);
    assert_eq!(response.volume_quota_remaining, Some(123));
}

#[tokio::test]
async fn raw_client_send_tx_posts_false_price_protection() {
    let base_url = spawn_server(Router::new().route(
        "/api/v1/sendTx",
        post(handle_send_tx_false_price_protection),
    ))
    .await;
    let client = raw_client(base_url);
    let request = LighterSendTxRequest::new(
        LighterTxType::CreateOrder as u8,
        r#"{"AccountIndex":1,"Nonce":2,"Sig":"0xsig"}"#,
    )
    .with_price_protection(false);

    let response = client.send_tx(&request).await.unwrap();

    assert_eq!(response.code, 200);
    assert_eq!(response.tx_hash, "0xabc");
    assert_eq!(response.predicted_execution_time_ms, 1_751_465_474);
    assert_eq!(response.volume_quota_remaining, Some(123));
}

#[tokio::test]
async fn raw_client_send_tx_batch_posts_form_and_parses_response() {
    let base_url =
        spawn_server(Router::new().route("/api/v1/sendTxBatch", post(handle_send_tx_batch))).await;
    let client = raw_client(base_url);

    let request = LighterSendTxBatchRequest::new(
        format!(
            "[{},{}]",
            LighterTxType::CreateOrder as u8,
            LighterTxType::CancelOrder as u8,
        ),
        r#"[{"AccountIndex":1},{"AccountIndex":1}]"#,
    );

    let response = client.send_tx_batch(&request).await.unwrap();

    assert_eq!(response.code, 200);
    assert_eq!(
        response.tx_hash,
        vec!["0xabc".to_string(), "0xdef".to_string()]
    );
    assert_eq!(response.predicted_execution_time_ms, 1_751_465_475);
    assert_eq!(response.volume_quota_remaining, Some(122));
}

#[tokio::test]
async fn raw_client_send_tx_batch_parses_missing_volume_quota_remaining() {
    let base_url = spawn_server(Router::new().route(
        "/api/v1/sendTxBatch",
        post(handle_send_tx_batch_without_volume_quota),
    ))
    .await;
    let client = raw_client(base_url);

    let request = LighterSendTxBatchRequest::new(
        format!(
            "[{},{}]",
            LighterTxType::CreateOrder as u8,
            LighterTxType::CancelOrder as u8
        ),
        r#"[{"AccountIndex":1},{"AccountIndex":1}]"#,
    );

    let response = client.send_tx_batch(&request).await.unwrap();

    assert_eq!(response.code, 200);
    assert_eq!(response.volume_quota_remaining, None);
}

#[tokio::test]
async fn raw_client_send_tx_maps_success_body_errors() {
    let base_url = spawn_server(
        Router::new()
            .route(
                "/api/v1/sendTx",
                post(handle_send_tx_success_body_venue_error),
            )
            .route(
                "/api/v1/sendTxBatch",
                post(handle_send_tx_batch_success_body_rate_limit),
            ),
    )
    .await;
    let client = raw_client(base_url);

    let request = LighterSendTxRequest::new(
        LighterTxType::CreateOrder as u8,
        r#"{"AccountIndex":1,"Nonce":2,"Sig":"0xsig"}"#,
    );

    let batch_request = LighterSendTxBatchRequest::new("[14,15]", "[]");

    let venue_error = client.send_tx(&request).await.unwrap_err();
    let rate_limit_error = client.send_tx_batch(&batch_request).await.unwrap_err();

    assert!(matches!(
        venue_error,
        LighterHttpError::Venue { code: 1001, message } if message == "invalid tx"
    ));
    assert!(matches!(
        rate_limit_error,
        LighterHttpError::RateLimit { message, .. } if message == "slow down"
    ));
}

#[tokio::test]
async fn raw_client_maps_rate_limit_status() {
    let base_url =
        spawn_server(Router::new().route("/api/v1/recentTrades", get(handle_rate_limit))).await;
    let client = raw_client(base_url);

    let query = LighterRecentTradesQuery {
        market_id: 0,
        limit: 10,
    };

    let error = client.get_recent_trades(&query).await.unwrap_err();

    assert!(matches!(error, LighterHttpError::RateLimit { .. }));
}

#[tokio::test]
async fn raw_client_maps_structured_venue_error() {
    let base_url =
        spawn_server(Router::new().route("/api/v1/orderBooks", get(handle_venue_error))).await;
    let client = raw_client(base_url);
    let query = LighterOrderBooksQueryBuilder::default().build().unwrap();

    let error = client.get_order_books(&query).await.unwrap_err();

    assert!(matches!(
        error,
        LighterHttpError::Venue { code: 1001, message } if message == "invalid market"
    ));
}

#[tokio::test]
async fn raw_client_maps_405_status_as_rate_limit() {
    // Lighter uses HTTP 405 as a rate-limit status alongside 429 (per the
    // rate-limits API docs), so the client maps it to a retryable RateLimit.
    let base_url =
        spawn_server(Router::new().route("/api/v1/orderBooks", get(handle_method_not_allowed)))
            .await;
    let client = raw_client(base_url);
    let query = LighterOrderBooksQueryBuilder::default().build().unwrap();

    let error = client.get_order_books(&query).await.unwrap_err();

    assert!(matches!(error, LighterHttpError::RateLimit { .. }));
}

#[tokio::test]
async fn raw_client_maps_structured_rate_limit_code() {
    let base_url =
        spawn_server(Router::new().route("/api/v1/orderBooks", get(handle_body_rate_limit))).await;
    let client = raw_client(base_url);
    let query = LighterOrderBooksQueryBuilder::default().build().unwrap();

    let error = client.get_order_books(&query).await.unwrap_err();

    assert!(matches!(
        error,
        LighterHttpError::RateLimit { message, .. } if message == "slow down"
    ));
}

#[tokio::test]
async fn raw_client_maps_success_body_errors() {
    let base_url = spawn_server(
        Router::new()
            .route("/api/v1/orderBooks", get(handle_success_body_venue_error))
            .route("/api/v1/recentTrades", get(handle_success_body_rate_limit)),
    )
    .await;
    let client = raw_client(base_url);
    let order_books_query = LighterOrderBooksQueryBuilder::default().build().unwrap();

    let recent_trades_query = LighterRecentTradesQuery {
        market_id: 0,
        limit: 10,
    };

    let venue_error = client
        .get_order_books(&order_books_query)
        .await
        .unwrap_err();
    let rate_limit_error = client
        .get_recent_trades(&recent_trades_query)
        .await
        .unwrap_err();

    assert!(matches!(
        venue_error,
        LighterHttpError::Venue { code: 1001, message } if message == "invalid market"
    ));
    assert!(matches!(
        rate_limit_error,
        LighterHttpError::RateLimit { message, .. } if message == "slow down"
    ));
}

#[tokio::test]
async fn raw_client_retries_transient_5xx_then_succeeds() {
    let calls = Arc::new(AtomicUsize::new(0));

    let state = TransientFailureState {
        calls: calls.clone(),
        fail_until: 2,
        fail_status: StatusCode::SERVICE_UNAVAILABLE,
        success_body: HTTP_ORDER_BOOKS,
    };

    let base_url = spawn_server(
        Router::new()
            .route("/api/v1/orderBooks", get(handle_transient_failure))
            .with_state(state),
    )
    .await;
    let client = raw_client(base_url);
    let query = LighterOrderBooksQueryBuilder::default().build().unwrap();

    let response = client.get_order_books(&query).await.unwrap();

    assert_eq!(response.code, 200);
    assert_eq!(calls.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn raw_client_returns_persistent_503_after_retry_exhaustion() {
    let calls = Arc::new(AtomicUsize::new(0));

    let state = TransientFailureState {
        calls: calls.clone(),
        fail_until: u32::MAX,
        fail_status: StatusCode::SERVICE_UNAVAILABLE,
        success_body: HTTP_ORDER_BOOKS,
    };

    let base_url = spawn_server(
        Router::new()
            .route("/api/v1/orderBooks", get(handle_transient_failure))
            .with_state(state),
    )
    .await;
    let client = raw_client(base_url);
    let query = LighterOrderBooksQueryBuilder::default().build().unwrap();

    let error = client.get_order_books(&query).await.unwrap_err();

    assert!(matches!(error, LighterHttpError::Http { status: 503, .. }));
    assert_eq!(calls.load(Ordering::SeqCst), 4);
}

#[tokio::test]
async fn raw_client_retries_429_rate_limit_then_succeeds() {
    let calls = Arc::new(AtomicUsize::new(0));

    let state = TransientFailureState {
        calls: calls.clone(),
        fail_until: 1,
        fail_status: StatusCode::TOO_MANY_REQUESTS,
        success_body: HTTP_ORDER_BOOKS,
    };

    let base_url = spawn_server(
        Router::new()
            .route("/api/v1/orderBooks", get(handle_transient_failure))
            .with_state(state),
    )
    .await;
    let client = raw_client(base_url);
    let query = LighterOrderBooksQueryBuilder::default().build().unwrap();

    let response = client.get_order_books(&query).await.unwrap();

    assert_eq!(response.code, 200);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn raw_client_does_not_retry_4xx_other_than_429() {
    let calls = Arc::new(AtomicUsize::new(0));

    let state = TransientFailureState {
        calls: calls.clone(),
        fail_until: u32::MAX,
        fail_status: StatusCode::BAD_REQUEST,
        success_body: HTTP_ORDER_BOOKS,
    };

    let base_url = spawn_server(
        Router::new()
            .route("/api/v1/orderBooks", get(handle_transient_failure))
            .with_state(state),
    )
    .await;
    let client = raw_client(base_url);
    let query = LighterOrderBooksQueryBuilder::default().build().unwrap();

    let error = client.get_order_books(&query).await.unwrap_err();

    assert!(matches!(error, LighterHttpError::Http { status: 400, .. }));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn raw_client_retries_5xx_carrying_structured_venue_body() {
    // Pins the status-first guard: a 5xx with a `{code,message}` body
    // must not collapse to non-retryable Venue.
    let calls = Arc::new(AtomicUsize::new(0));

    let state = StructuredFailureState {
        calls: calls.clone(),
        fail_until: 2,
        fail_status: StatusCode::SERVICE_UNAVAILABLE,
        fail_body: r#"{"code":50001,"message":"server busy"}"#,
        success_body: HTTP_ORDER_BOOKS,
    };

    let base_url = spawn_server(
        Router::new()
            .route("/api/v1/orderBooks", get(handle_structured_failure))
            .with_state(state),
    )
    .await;
    let client = raw_client(base_url);
    let query = LighterOrderBooksQueryBuilder::default().build().unwrap();

    let response = client.get_order_books(&query).await.unwrap();

    assert_eq!(response.code, 200);
    assert_eq!(calls.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn raw_client_retries_429_carrying_unrelated_venue_body() {
    // Same shape as the 5xx case: 429 must classify by status, not by a
    // non-429 venue code in the body.
    let calls = Arc::new(AtomicUsize::new(0));

    let state = StructuredFailureState {
        calls: calls.clone(),
        fail_until: 1,
        fail_status: StatusCode::TOO_MANY_REQUESTS,
        fail_body: r#"{"code":1001,"message":"slow down"}"#,
        success_body: HTTP_ORDER_BOOKS,
    };

    let base_url = spawn_server(
        Router::new()
            .route("/api/v1/orderBooks", get(handle_structured_failure))
            .with_state(state),
    )
    .await;
    let client = raw_client(base_url);
    let query = LighterOrderBooksQueryBuilder::default().build().unwrap();

    let response = client.get_order_books(&query).await.unwrap();

    assert_eq!(response.code, 200);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn raw_client_send_tx_post_is_single_shot_on_5xx() {
    // sendTx POST must not auto-retry: signed-nonce idempotency.
    let calls = Arc::new(AtomicUsize::new(0));

    let state = TransientFailureState {
        calls: calls.clone(),
        fail_until: u32::MAX,
        fail_status: StatusCode::SERVICE_UNAVAILABLE,
        success_body: "",
    };

    let base_url = spawn_server(
        Router::new()
            .route("/api/v1/sendTx", post(handle_transient_post))
            .with_state(state),
    )
    .await;
    let client = raw_client(base_url);
    let request = LighterSendTxRequest::new(LighterTxType::CreateOrder as u8, "{}".to_string());

    let error = client.send_tx(&request).await.unwrap_err();

    assert!(matches!(error, LighterHttpError::Http { status: 503, .. }));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[rstest]
#[case::rate_limit(StatusCode::TOO_MANY_REQUESTS, false)]
#[case::firewall(StatusCode::METHOD_NOT_ALLOWED, false)]
#[case::server_busy(StatusCode::SERVICE_UNAVAILABLE, false)]
#[case::venue_rate_limit(StatusCode::OK, true)]
#[tokio::test]
async fn raw_client_honors_retry_after_before_retrying(
    #[case] status: StatusCode,
    #[case] venue_rate_limit: bool,
) {
    let calls = Arc::new(AtomicUsize::new(0));
    let requests = Arc::clone(&calls);
    let router = Router::new().route(
        "/api/v1/orderBooks",
        get(move || {
            let calls = Arc::clone(&requests);
            async move {
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    let body = if venue_rate_limit {
                        include_str!("../../test_data/http_rate_limit_synthetic.json")
                    } else {
                        "busy"
                    };

                    (status, [("retry-after", "1")], body).into_response()
                } else {
                    (StatusCode::OK, HTTP_ORDER_BOOKS).into_response()
                }
            }
        }),
    );

    let base_url = spawn_server(router).await;
    let client = raw_client(base_url);
    let query = LighterOrderBooksQueryBuilder::default().build().unwrap();
    let started = Instant::now();

    let response = client.get_order_books(&query).await.unwrap();

    assert_eq!(response.code, 200);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(started.elapsed() >= Duration::from_secs(1));
}

#[rstest]
#[case::rate_limit(StatusCode::TOO_MANY_REQUESTS)]
#[case::firewall(StatusCode::METHOD_NOT_ALLOWED)]
#[case::server_busy(StatusCode::SERVICE_UNAVAILABLE)]
#[tokio::test]
async fn raw_client_stops_when_retry_after_exceeds_budget(#[case] status: StatusCode) {
    let calls = Arc::new(AtomicUsize::new(0));
    let requests = Arc::clone(&calls);
    let router = Router::new().route(
        "/api/v1/orderBooks",
        get(move || {
            let calls = Arc::clone(&requests);
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                (status, [("retry-after", "120")], "busy").into_response()
            }
        }),
    );

    let base_url = spawn_server(router).await;
    let client = raw_client(base_url);
    let query = LighterOrderBooksQueryBuilder::default().build().unwrap();

    let error = client.get_order_books(&query).await.unwrap_err();
    let retry_after = match error {
        LighterHttpError::RateLimit {
            message,
            retry_after,
        } => {
            assert_eq!(message, "busy");
            retry_after
        }
        LighterHttpError::Http {
            status: actual,
            body,
            retry_after,
        } => {
            assert_eq!(actual, status.as_u16());
            assert_eq!(body, "busy");
            retry_after
        }
        other => panic!("expected response error, was {other:?}"),
    };

    assert_eq!(retry_after, Some(Duration::from_secs(120)));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[rstest]
#[case::send_tx("/api/v1/sendTx")]
#[case::send_tx_batch("/api/v1/sendTxBatch")]
#[case::referral("/api/v1/referral/use")]
#[tokio::test]
async fn raw_client_writes_remain_single_shot_with_retry_after(#[case] endpoint: &str) {
    let calls = Arc::new(AtomicUsize::new(0));
    let requests = Arc::clone(&calls);
    let router = Router::new().route(
        endpoint,
        post(move || {
            let calls = Arc::clone(&requests);
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    [("retry-after", "1")],
                    "busy",
                )
                    .into_response()
            }
        }),
    );

    let base_url = spawn_server(router).await;
    let client = raw_client(base_url);

    let error = match endpoint {
        "/api/v1/sendTx" => {
            let request = LighterSendTxRequest::new(LighterTxType::CreateOrder as u8, "{}");
            client.send_tx(&request).await.unwrap_err()
        }
        "/api/v1/sendTxBatch" => {
            let tx_types = serde_json::to_string(&[LighterTxType::CreateOrder as u8]).unwrap();
            let tx_infos = serde_json::to_string(&["{}"]).unwrap();
            let request = LighterSendTxBatchRequest::new(tx_types, tx_infos);
            client.send_tx_batch(&request).await.unwrap_err()
        }
        "/api/v1/referral/use" => client
            .use_referral("address", "referral", "token")
            .await
            .unwrap_err(),
        _ => unreachable!("unsupported write endpoint"),
    };

    assert!(
        matches!(error, LighterHttpError::RateLimit { message, retry_after: Some(delay) } if message == "busy" && delay == Duration::from_secs(1))
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn domain_client_registers_markets_and_parses_recent_trades() {
    let base_url = spawn_server(
        Router::new()
            .route("/api/v1/orderBookDetails", get(handle_order_book_details))
            .route("/api/v1/orderBookOrders", get(handle_order_book_orders))
            .route("/api/v1/recentTrades", get(handle_recent_trades)),
    )
    .await;
    let client =
        LighterHttpClient::new(LighterEnvironment::Mainnet, Some(base_url), 10, None).unwrap();
    let instrument = create_test_instrument();

    client
        .get_order_book_details(&LighterOrderBookDetailsQuery::default())
        .await
        .unwrap();
    let instruments = client.request_instruments().await.unwrap();
    let instruments_with_status = client.request_instruments_with_status().await.unwrap();
    let requested_instrument = client.request_instrument(instrument.id()).await.unwrap();
    let (requested_with_status, requested_status) = client
        .request_instrument_with_status(instrument.id())
        .await
        .unwrap();
    let ticks = client.request_recent_trades(&instrument, 10).await.unwrap();
    let deltas = client
        .request_order_book_snapshot(&instrument, 25)
        .await
        .unwrap();

    assert_eq!(client.market_registry().len(), 1);
    assert_eq!(instruments.len(), 1);
    assert_eq!(instruments[0].id(), instrument.id());
    assert_eq!(instruments_with_status.len(), 1);
    assert_eq!(instruments_with_status[0].0.id(), instrument.id());
    assert_eq!(instruments_with_status[0].1, LighterMarketStatus::Active);
    assert_eq!(requested_instrument.id(), instrument.id());
    assert_eq!(requested_with_status.id(), instrument.id());
    assert_eq!(requested_status, LighterMarketStatus::Active);

    match &instruments[0] {
        InstrumentAny::CryptoPerpetual(perp) => {
            assert_eq!(perp.raw_symbol.as_str(), "ETH");
            assert_eq!(perp.base_currency, Currency::from("ETH"));
            assert_eq!(perp.quote_currency, Currency::from("USDC"));
            assert_eq!(perp.settlement_currency, Currency::from("USDC"));
            assert_eq!(perp.price_increment, Price::from("0.01"));
            assert_eq!(perp.size_increment, Quantity::from("0.0001"));
            assert_eq!(perp.min_quantity, Some(Quantity::from("0.0050")));
        }
        other => panic!("expected crypto perpetual, was {other:?}"),
    }

    assert_eq!(ticks.len(), 1);
    assert_eq!(ticks[0].instrument_id, instrument.id());
    assert_eq!(ticks[0].price, Price::from("2361.31"));
    assert_eq!(ticks[0].size, Quantity::from("0.0005"));
    assert_eq!(ticks[0].ts_event, millis_to_unix_nanos(1_777_945_103_092));
    assert_eq!(ticks[0].ts_init, ticks[0].ts_event);
    assert_eq!(deltas.instrument_id, instrument.id());
    assert_eq!(deltas.deltas.len(), 3);
    assert_eq!(deltas.deltas[0].action, BookAction::Clear);
    assert_eq!(deltas.deltas[0].sequence, 0);
    assert_eq!(deltas.deltas[1].action, BookAction::Add);
    assert_eq!(deltas.deltas[1].order.side, Some(OrderSide::Buy));
    assert_eq!(deltas.deltas[1].order.price, Price::from("2361.17"));
    assert_eq!(deltas.deltas[1].order.size, Quantity::from("3.4125"));
    assert_eq!(deltas.deltas[1].sequence, 1);
    assert_eq!(deltas.deltas[2].action, BookAction::Add);
    assert_eq!(deltas.deltas[2].order.side, Some(OrderSide::Sell));
    assert_eq!(deltas.deltas[2].order.price, Price::from("2361.32"));
    assert_eq!(deltas.deltas[2].order.size, Quantity::from("0.0317"));
    assert_eq!(deltas.deltas[2].sequence, 2);
    assert_eq!(
        deltas.deltas[2].flags & RecordFlag::F_LAST as u8,
        RecordFlag::F_LAST as u8
    );
}

#[tokio::test]
async fn domain_client_request_trades_fills_market_id_and_parses_ticks() {
    let base_url = spawn_server(
        Router::new()
            .route("/api/v1/orderBookDetails", get(handle_order_book_details))
            .route("/api/v1/trades", get(handle_domain_trades)),
    )
    .await;
    let client =
        LighterHttpClient::new(LighterEnvironment::Mainnet, Some(base_url), 10, None).unwrap();
    let instrument = create_test_instrument();

    client
        .get_order_book_details(&LighterOrderBookDetailsQuery::default())
        .await
        .unwrap();
    let ticks = client
        .request_trades(
            &instrument,
            LighterTradesQueryBuilder::default()
                .limit(50)
                .build()
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(ticks.len(), 1);
    assert_eq!(ticks[0].instrument_id, instrument.id());
    assert_eq!(ticks[0].price, Price::from("2361.31"));
    assert_eq!(ticks[0].size, Quantity::from("0.0005"));
    assert_eq!(ticks[0].aggressor_side, AggressorSide::Sell);
    assert_eq!(ticks[0].trade_id.to_string(), "19211490282");
}

#[tokio::test]
async fn domain_client_request_bars_fills_market_id_and_parses_bars() {
    let base_url = spawn_server(
        Router::new()
            .route("/api/v1/orderBookDetails", get(handle_order_book_details))
            .route("/api/v1/candles", get(handle_domain_candles)),
    )
    .await;
    let client =
        LighterHttpClient::new(LighterEnvironment::Mainnet, Some(base_url), 10, None).unwrap();
    let instrument = create_test_instrument();

    let bar_type = BarType::new(
        instrument.id(),
        BarSpecification::new(1, BarAggregation::Minute, PriceType::Last),
        AggregationSource::External,
    );

    let start = Timestamp::from_millisecond(1_700_000_060_000).unwrap();
    let end = Timestamp::from_millisecond(1_700_000_120_000).unwrap();

    client
        .get_order_book_details(&LighterOrderBookDetailsQuery::default())
        .await
        .unwrap();
    let bars = client
        .request_bars(&instrument, bar_type, Some(start), Some(end), Some(2))
        .await
        .unwrap();

    assert_eq!(bars.len(), 2);
    assert_eq!(bars[0].bar_type, bar_type);
    assert_eq!(bars[0].open, Price::from("2361.11"));
    assert_eq!(bars[0].high, Price::from("2362.22"));
    assert_eq!(bars[0].low, Price::from("2360.00"));
    assert_eq!(bars[0].close, Price::from("2361.31"));
    assert_eq!(bars[0].volume, Quantity::from("1.2345"));
    assert_eq!(bars[0].ts_event, millis_to_unix_nanos(1_700_000_000_000));
    assert_eq!(bars[0].ts_init, millis_to_unix_nanos(1_700_000_060_000));
    assert_eq!(bars[1].ts_event, millis_to_unix_nanos(1_700_000_060_000));
    assert_eq!(bars[1].ts_init, millis_to_unix_nanos(1_700_000_120_000));
}

#[rstest]
#[case::just_before(-1_000_000_000, -1, (-1_000, 0), false)]
#[case::ends_at_close(-1, 0, (0, 1_000), true)]
#[case::single_instant(0, 0, (0, 1_000), true)]
#[case::starts_at_close(0, 1, (0, 1_000), true)]
#[case::just_after(1, 1_000_000_000, (1, 2_000), false)]
#[tokio::test]
async fn domain_client_request_bars_uses_exact_close_bounds(
    #[case] start_offset_ns: i128,
    #[case] end_offset_ns: i128,
    #[case] query_offsets_ms: (i64, i64),
    #[case] includes_candle: bool,
) {
    let open_ms = 1_700_000_000_000;

    let base_url = spawn_server(
        Router::new()
            .route("/api/v1/orderBookDetails", get(handle_order_book_details))
            .route(
                "/api/v1/candles",
                get(move |Query(query): Query<LighterCandlesQuery>| async move {
                    assert_candles_query_common(&query);
                    assert_eq!(query.start_timestamp, open_ms + query_offsets_ms.0);
                    assert_eq!(query.end_timestamp, open_ms + query_offsets_ms.1);
                    HTTP_CANDLES
                }),
            ),
    )
    .await;

    let client = history_http_client(base_url);
    let instrument = create_test_instrument();
    let bar_type = one_minute_bar_type(instrument.id());
    let close_ns = 1_700_000_060_000_000_000;
    let start = Timestamp::from_nanosecond(close_ns + start_offset_ns).unwrap();
    let end = Timestamp::from_nanosecond(close_ns + end_offset_ns).unwrap();

    client
        .get_order_book_details(&LighterOrderBookDetailsQuery::default())
        .await
        .unwrap();
    let bars = client
        .request_bars(&instrument, bar_type, Some(start), Some(end), Some(1))
        .await
        .unwrap();

    assert_eq!(bars.len(), usize::from(includes_candle));

    if let [bar] = bars.as_slice() {
        assert_eq!(bar.ts_event, millis_to_unix_nanos(open_ms));
        assert_eq!(bar.ts_init, millis_to_unix_nanos(open_ms + MINUTE_MS));
        assert_eq!(bar.close, Price::from("2361.31"));
    }
}

#[tokio::test]
async fn domain_client_request_bars_skips_gap_candle_and_keeps_valid_rows() {
    let base_url = spawn_server(
        Router::new()
            .route("/api/v1/orderBookDetails", get(handle_order_book_details))
            .route("/api/v1/candles", get(handle_domain_candles_with_gap)),
    )
    .await;
    let client =
        LighterHttpClient::new(LighterEnvironment::Mainnet, Some(base_url), 10, None).unwrap();
    let instrument = create_test_instrument();
    let bar_type = one_minute_bar_type(instrument.id());
    let start = Timestamp::from_millisecond(1_700_000_060_000).unwrap();
    let end = Timestamp::from_millisecond(1_700_000_120_000).unwrap();

    client
        .get_order_book_details(&LighterOrderBookDetailsQuery::default())
        .await
        .unwrap();
    let bars = client
        .request_bars(&instrument, bar_type, Some(start), Some(end), Some(3))
        .await
        .unwrap();

    assert_eq!(bars.len(), 2);
    assert!(bars.iter().all(|bar| bar.open > Price::from("0.00")));
}

#[tokio::test]
async fn domain_client_request_funding_rates_parses_signed_rates() {
    let base_url = spawn_server(
        Router::new()
            .route("/api/v1/orderBookDetails", get(handle_order_book_details))
            .route("/api/v1/fundings", get(handle_domain_fundings)),
    )
    .await;
    let client =
        LighterHttpClient::new(LighterEnvironment::Mainnet, Some(base_url), 10, None).unwrap();
    let instrument = create_test_instrument();
    let start = Timestamp::from_millisecond(1_778_702_400_000).unwrap();
    let end = Timestamp::from_millisecond(1_778_706_000_000).unwrap();

    client
        .get_order_book_details(&LighterOrderBookDetailsQuery::default())
        .await
        .unwrap();
    let funding_rates = client
        .request_funding_rates(&instrument, Some(start), Some(end), Some(2))
        .await
        .unwrap();

    assert_eq!(funding_rates.len(), 2);
    assert_eq!(funding_rates[0].instrument_id, instrument.id());
    assert_eq!(funding_rates[0].rate, Decimal::new(12, 6));
    assert_eq!(funding_rates[0].interval, Some(60));
    assert_eq!(
        funding_rates[0].ts_event,
        UnixNanos::from(1_778_702_400_000_000_000),
    );
    assert_eq!(funding_rates[1].rate, Decimal::new(-2, 6));
    assert_eq!(funding_rates[0].ts_init, funding_rates[0].ts_event);
    assert_eq!(
        funding_rates[1].ts_event,
        millis_to_unix_nanos(1_778_706_000_000)
    );
    assert_eq!(funding_rates[1].ts_init, funding_rates[1].ts_event);
}

#[tokio::test]
async fn domain_client_request_funding_rates_paginates_range() {
    let calls = Arc::new(AtomicUsize::new(0));
    let interval_ms = LighterFundingResolution::OneHour.interval_millis();

    let state = PaginatedFundingsState {
        start_ms: 1_778_702_400_000,
        calls: Arc::clone(&calls),
    };

    let page_span_ms = i64::from(LIGHTER_FUNDINGS_MAX_LIMIT - 1) * interval_ms;
    let boundary_ms = state.start_ms + page_span_ms;
    let end_ms = boundary_ms + interval_ms;
    let base_url = spawn_server(
        Router::new()
            .route("/api/v1/orderBookDetails", get(handle_order_book_details))
            .route("/api/v1/fundings", get(handle_paginated_fundings))
            .with_state(state.clone()),
    )
    .await;
    let client =
        LighterHttpClient::new(LighterEnvironment::Mainnet, Some(base_url), 10, None).unwrap();
    let instrument = create_test_instrument();
    let start = Timestamp::from_millisecond(state.start_ms).unwrap();
    let end = Timestamp::from_millisecond(end_ms).unwrap();

    client
        .get_order_book_details(&LighterOrderBookDetailsQuery::default())
        .await
        .unwrap();
    let funding_rates = client
        .request_funding_rates(&instrument, Some(start), Some(end), None)
        .await
        .unwrap();

    // Two pages cover the range; the row on the page boundary is stitched once.
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(funding_rates.len(), 3);
    assert_eq!(
        funding_rates[0].ts_event,
        millis_to_unix_nanos(state.start_ms)
    );
    assert_eq!(funding_rates[0].rate, Decimal::new(12, 6));
    assert_eq!(funding_rates[1].ts_event, millis_to_unix_nanos(boundary_ms));
    assert_eq!(funding_rates[1].rate, Decimal::new(-2, 6));
    assert_eq!(funding_rates[2].ts_event, millis_to_unix_nanos(end_ms));
    assert_eq!(funding_rates[2].rate, Decimal::new(1, 6));
}

#[tokio::test]
async fn domain_client_request_funding_rates_uses_the_full_wire_page() {
    let start_ms = 1_778_702_400_000;
    let interval_ms = LighterFundingResolution::OneHour.interval_millis();
    let boundary_ms = start_ms + i64::from(LIGHTER_FUNDINGS_MAX_LIMIT - 1) * interval_ms;
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_server = Arc::clone(&calls);
    let base_url = spawn_server(
        Router::new()
            .route("/api/v1/orderBookDetails", get(handle_order_book_details))
            .route(
                "/api/v1/fundings",
                get(move |Query(query): Query<LighterFundingsQuery>| {
                    let calls_server = Arc::clone(&calls_server);
                    async move {
                        calls_server.fetch_add(1, Ordering::SeqCst);
                        assert_eq!(query.start_timestamp, start_ms + 1);
                        assert_eq!(query.end_timestamp, boundary_ms + 1_000);
                        (
                            StatusCode::OK,
                            fundings_response(&[
                                ((boundary_ms + 1_000) / 1_000, "0.0099", "short"),
                                (boundary_ms / 1_000, "0.0002", "short"),
                                (start_ms / 1_000, "0.0099", "long"),
                            ]),
                        )
                            .into_response()
                    }
                }),
            ),
    )
    .await;

    let client = history_http_client(base_url);
    let instrument = create_test_instrument();
    let start = Timestamp::from_nanosecond(i128::from(start_ms) * 1_000_000 + 1).unwrap();
    let end = Timestamp::from_millisecond(boundary_ms + 500).unwrap();

    client
        .get_order_book_details(&LighterOrderBookDetailsQuery::default())
        .await
        .unwrap();
    let rates = client
        .request_funding_rates(&instrument, Some(start), Some(end), None)
        .await
        .unwrap();

    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(rates.len(), 1);
    assert_eq!(rates[0].rate, Decimal::new(-2, 6));
    assert_eq!(rates[0].ts_event, millis_to_unix_nanos(boundary_ms));
    assert_eq!(rates[0].ts_init, rates[0].ts_event);
}

#[tokio::test]
async fn domain_client_request_funding_rates_caps_to_limit_across_pages() {
    let calls = Arc::new(AtomicUsize::new(0));
    let interval_ms = LighterFundingResolution::OneHour.interval_millis();

    let state = PaginatedFundingsState {
        start_ms: 1_778_702_400_000,
        calls: Arc::clone(&calls),
    };

    let page_span_ms = i64::from(LIGHTER_FUNDINGS_MAX_LIMIT - 1) * interval_ms;
    let end_ms = state.start_ms + page_span_ms + interval_ms;
    let base_url = spawn_server(
        Router::new()
            .route("/api/v1/orderBookDetails", get(handle_order_book_details))
            .route("/api/v1/fundings", get(handle_limit_paginated_fundings))
            .with_state(state.clone()),
    )
    .await;
    let client =
        LighterHttpClient::new(LighterEnvironment::Mainnet, Some(base_url), 10, None).unwrap();
    let instrument = create_test_instrument();
    let start = Timestamp::from_millisecond(state.start_ms).unwrap();
    let end = Timestamp::from_millisecond(end_ms).unwrap();

    client
        .get_order_book_details(&LighterOrderBookDetailsQuery::default())
        .await
        .unwrap();
    let funding_rates = client
        .request_funding_rates(&instrument, Some(start), Some(end), Some(2))
        .await
        .unwrap();

    // The limit is reached inside the first page, so the second page is never fetched
    // and the rows beyond the limit are dropped.
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(funding_rates.len(), 2);
    assert_eq!(
        funding_rates[0].ts_event,
        millis_to_unix_nanos(state.start_ms)
    );
    assert_eq!(funding_rates[0].rate, Decimal::new(12, 6));
    assert_eq!(
        funding_rates[1].ts_event,
        millis_to_unix_nanos(state.start_ms + interval_ms)
    );
    assert_eq!(funding_rates[1].rate, Decimal::new(3, 6));
}

#[tokio::test]
async fn domain_client_request_funding_rates_without_start_returns_latest_limit() {
    let interval_ms = LighterFundingResolution::OneHour.interval_millis();

    let state = LatestFundingsState {
        end_ms: 1_778_706_000_000,
    };

    let base_url = spawn_server(
        Router::new()
            .route("/api/v1/orderBookDetails", get(handle_order_book_details))
            .route("/api/v1/fundings", get(handle_latest_fundings))
            .with_state(state.clone()),
    )
    .await;
    let client =
        LighterHttpClient::new(LighterEnvironment::Mainnet, Some(base_url), 10, None).unwrap();
    let instrument = create_test_instrument();
    let end = Timestamp::from_millisecond(state.end_ms).unwrap();

    client
        .get_order_book_details(&LighterOrderBookDetailsQuery::default())
        .await
        .unwrap();
    let funding_rates = client
        .request_funding_rates(&instrument, None, Some(end), Some(2))
        .await
        .unwrap();

    // The latest two settled rows are kept when no start is given.
    assert_eq!(funding_rates.len(), 2);
    assert_eq!(
        funding_rates[0].ts_event,
        millis_to_unix_nanos(state.end_ms - interval_ms)
    );
    assert_eq!(funding_rates[0].rate, Decimal::new(7, 6));
    assert_eq!(
        funding_rates[1].ts_event,
        millis_to_unix_nanos(state.end_ms)
    );
    assert_eq!(funding_rates[1].rate, Decimal::new(-8, 6));
}

#[tokio::test]
async fn domain_client_request_funding_rates_reports_incomplete_after_page_cap() {
    let (result, calls) =
        request_funding_history_pages(HISTORY_REQUEST_PAGE_CAP + 1, None, None).await;

    match result.unwrap_err() {
        LighterHttpError::HistoryIncomplete { data_type, pages } => {
            assert_eq!(data_type, "funding rate");
            assert_eq!(pages, HISTORY_REQUEST_PAGE_CAP);
        }
        e => panic!("expected incomplete funding-rate history error, was {e:?}"),
    }

    assert_eq!(calls, HISTORY_REQUEST_PAGE_CAP);
}

#[tokio::test]
async fn domain_client_request_funding_rates_completes_exactly_at_page_cap() {
    let (result, calls) = request_funding_history_pages(HISTORY_REQUEST_PAGE_CAP, None, None).await;
    let funding_rates = result.unwrap();
    let end_ms = i64::try_from(HISTORY_REQUEST_PAGE_CAP).unwrap()
        * i64::from(LIGHTER_FUNDINGS_MAX_LIMIT - 1)
        * LighterFundingResolution::OneHour.interval_millis();

    assert_eq!(calls, HISTORY_REQUEST_PAGE_CAP);
    assert_eq!(funding_rates.len(), 1);
    assert_eq!(funding_rates[0].rate, Decimal::new(-2, 6));
    assert_eq!(funding_rates[0].ts_event, millis_to_unix_nanos(end_ms));
    assert_eq!(funding_rates[0].ts_init, funding_rates[0].ts_event);
}

#[tokio::test]
async fn domain_client_request_funding_rates_accepts_limit_on_final_capped_page() {
    let final_page = HISTORY_REQUEST_PAGE_CAP - 1;
    let (result, calls) =
        request_funding_history_pages(HISTORY_REQUEST_PAGE_CAP + 1, Some(final_page), Some(1))
            .await;
    let funding_rates = result.unwrap();
    let interval_ms = LighterFundingResolution::OneHour.interval_millis();
    let page_span_ms = i64::from(LIGHTER_FUNDINGS_MAX_LIMIT - 1) * interval_ms;
    let expected_ts = millis_to_unix_nanos(i64::try_from(final_page).unwrap() * page_span_ms);

    assert_eq!(calls, HISTORY_REQUEST_PAGE_CAP);
    assert_eq!(funding_rates.len(), 1);
    assert_eq!(
        funding_rates[0].instrument_id,
        create_test_instrument().id()
    );
    assert_eq!(funding_rates[0].rate, Decimal::new(12, 6));
    assert_eq!(funding_rates[0].interval, Some(60));
    assert_eq!(funding_rates[0].next_funding_ns, None);
    assert_eq!(funding_rates[0].ts_event, expected_ts);
}

#[tokio::test]
async fn domain_client_request_bars_filters_incomplete_candle() {
    let now_ms = Timestamp::now().as_millisecond();

    let state = IncompleteCandlesState {
        completed_start_ms: now_ms - 2 * MINUTE_MS,
        incomplete_start_ms: now_ms - MINUTE_MS / 2,
    };

    let base_url = spawn_server(
        Router::new()
            .route("/api/v1/orderBookDetails", get(handle_order_book_details))
            .route("/api/v1/candles", get(handle_incomplete_candles))
            .with_state(state.clone()),
    )
    .await;
    let client =
        LighterHttpClient::new(LighterEnvironment::Mainnet, Some(base_url), 10, None).unwrap();
    let instrument = create_test_instrument();
    let bar_type = one_minute_bar_type(instrument.id());
    let start = Timestamp::from_millisecond(state.completed_start_ms).unwrap();
    let end = Timestamp::from_millisecond(now_ms + MINUTE_MS).unwrap();

    client
        .get_order_book_details(&LighterOrderBookDetailsQuery::default())
        .await
        .unwrap();
    let bars = client
        .request_bars(&instrument, bar_type, Some(start), Some(end), Some(2))
        .await
        .unwrap();

    assert_eq!(bars.len(), 1);
    assert_eq!(
        bars[0].ts_event,
        millis_to_unix_nanos(state.completed_start_ms),
    );
    assert_eq!(bars[0].close, Price::from("10.25"));
}

#[tokio::test]
async fn domain_client_request_bars_without_start_returns_latest_completed_limit() {
    let state = LatestCandlesState {
        end_ms: 1_700_000_180_000,
    };

    let base_url = spawn_server(
        Router::new()
            .route("/api/v1/orderBookDetails", get(handle_order_book_details))
            .route("/api/v1/candles", get(handle_latest_candles))
            .with_state(state.clone()),
    )
    .await;
    let client =
        LighterHttpClient::new(LighterEnvironment::Mainnet, Some(base_url), 10, None).unwrap();
    let instrument = create_test_instrument();
    let bar_type = one_minute_bar_type(instrument.id());
    let end = Timestamp::from_millisecond(state.end_ms).unwrap();

    client
        .get_order_book_details(&LighterOrderBookDetailsQuery::default())
        .await
        .unwrap();
    let bars = client
        .request_bars(&instrument, bar_type, None, Some(end), Some(2))
        .await
        .unwrap();

    assert_eq!(bars.len(), 2);
    assert_eq!(
        bars[0].ts_event,
        millis_to_unix_nanos(state.end_ms - 2 * MINUTE_MS)
    );
    assert_eq!(bars[0].close, Price::from("11.25"));
    assert_eq!(
        bars[1].ts_event,
        millis_to_unix_nanos(state.end_ms - MINUTE_MS)
    );
    assert_eq!(bars[1].close, Price::from("12.25"));
}

#[tokio::test]
async fn domain_client_request_bars_paginates_range() {
    let calls = Arc::new(AtomicUsize::new(0));

    let state = PaginatedCandlesState {
        start_ms: 1_700_000_000_000,
        calls: Arc::clone(&calls),
    };

    let end_ms = state.start_ms + (i64::from(LIGHTER_CANDLES_MAX_LIMIT) + 1) * MINUTE_MS;
    let base_url = spawn_server(
        Router::new()
            .route("/api/v1/orderBookDetails", get(handle_order_book_details))
            .route("/api/v1/candles", get(handle_paginated_candles))
            .with_state(state.clone()),
    )
    .await;
    let client =
        LighterHttpClient::new(LighterEnvironment::Mainnet, Some(base_url), 10, None).unwrap();
    let instrument = create_test_instrument();
    let bar_type = one_minute_bar_type(instrument.id());
    let start = Timestamp::from_millisecond(state.start_ms + MINUTE_MS).unwrap();
    let end = Timestamp::from_millisecond(end_ms).unwrap();

    client
        .get_order_book_details(&LighterOrderBookDetailsQuery::default())
        .await
        .unwrap();
    let bars = client
        .request_bars(&instrument, bar_type, Some(start), Some(end), None)
        .await
        .unwrap();

    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(bars.len(), 2);
    assert_eq!(bars[0].ts_event, millis_to_unix_nanos(state.start_ms));
    assert_eq!(
        bars[1].ts_event,
        millis_to_unix_nanos(state.start_ms + i64::from(LIGHTER_CANDLES_MAX_LIMIT) * MINUTE_MS),
    );
    assert_eq!(bars[0].close, Price::from("10.25"));
    assert_eq!(bars[1].close, Price::from("11.25"));
}

#[tokio::test]
async fn domain_client_request_bars_reports_incomplete_after_page_cap() {
    let (result, calls) = request_bar_history_pages(HISTORY_REQUEST_PAGE_CAP + 1, None, None).await;
    match result.unwrap_err() {
        LighterHttpError::HistoryIncomplete { data_type, pages } => {
            assert_eq!(data_type, "bar");
            assert_eq!(pages, HISTORY_REQUEST_PAGE_CAP);
        }
        e => panic!("expected incomplete bar history error, was {e:?}"),
    }

    assert_eq!(calls, HISTORY_REQUEST_PAGE_CAP);
}

#[tokio::test]
async fn domain_client_request_bars_completes_exactly_at_page_cap() {
    let (result, calls) = request_bar_history_pages(HISTORY_REQUEST_PAGE_CAP, None, None).await;
    let bars = result.unwrap();

    assert_eq!(calls, HISTORY_REQUEST_PAGE_CAP);
    assert_eq!(bars.len(), 0);
}

#[rstest]
#[case::sparse_offset(1_000, true, 1, Some(2))]
#[case::sparse_aligned(0, false, 1, Some(1))]
#[case::empty_aligned(0, false, 0, Some(0))]
#[case::empty_offset(1_000, false, 0, Some(0))]
#[case::saturated_aligned(0, false, usize::from(LIGHTER_CANDLES_MAX_LIMIT), None)]
#[case::saturated_offset(
    1_000,
    false,
    usize::from(LIGHTER_CANDLES_MAX_LIMIT),
    Some(usize::from(LIGHTER_CANDLES_MAX_LIMIT))
)]
#[tokio::test]
async fn domain_client_request_bars_covers_the_inclusive_final_page(
    #[case] start_offset_ms: i64,
    #[case] first_page_row: bool,
    #[case] last_page_rows: usize,
    #[case] expected_rows: Option<usize>,
) {
    let open_ms = 1_700_000_040_000;
    let page_span_ms = i64::from(LIGHTER_CANDLES_MAX_LIMIT) * MINUTE_MS;
    let start_ms = open_ms + start_offset_ms;
    let end_ms = start_ms + i64::try_from(HISTORY_REQUEST_PAGE_CAP).unwrap() * page_span_ms;
    let last_open_ms = end_ms - MINUTE_MS - start_offset_ms;
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_server = Arc::clone(&calls);
    let base_url = spawn_server(
        Router::new()
            .route("/api/v1/orderBookDetails", get(handle_order_book_details))
            .route(
                "/api/v1/candles",
                get(move |Query(query): Query<LighterCandlesQuery>| {
                    let calls_server = Arc::clone(&calls_server);

                    async move {
                        assert_candles_query_common(&query);
                        let page = calls_server.fetch_add(1, Ordering::SeqCst);
                        let body = if page == 0 && first_page_row {
                            assert_eq!(query.start_timestamp, start_ms - MINUTE_MS);
                            candles_response(&[(open_ms, "10.25")])
                        } else if page == HISTORY_REQUEST_PAGE_CAP - 1 {
                            assert_eq!(query.end_timestamp, end_ms - MINUTE_MS + 1_000);

                            let rows: Vec<_> = (0..last_page_rows)
                                .map(|offset| {
                                    (
                                        last_open_ms - i64::try_from(offset).unwrap() * MINUTE_MS,
                                        "11.25",
                                    )
                                })
                                .collect();

                            candles_response(&rows)
                        } else {
                            candles_response(&[])
                        };

                        (StatusCode::OK, body).into_response()
                    }
                }),
            ),
    )
    .await;

    let client = history_http_client(base_url);
    let instrument = create_test_instrument();
    let bar_type = one_minute_bar_type(instrument.id());
    let start = Timestamp::from_millisecond(start_ms).unwrap();
    let end = Timestamp::from_millisecond(end_ms).unwrap();

    client
        .get_order_book_details(&LighterOrderBookDetailsQuery::default())
        .await
        .unwrap();
    let result = client
        .request_bars(&instrument, bar_type, Some(start), Some(end), None)
        .await;

    assert_eq!(calls.load(Ordering::SeqCst), HISTORY_REQUEST_PAGE_CAP);

    if let Some(expected_rows) = expected_rows {
        let bars = result.unwrap();
        assert_eq!(bars.len(), expected_rows);
        assert!(
            bars.windows(2)
                .all(|pair| pair[0].ts_init < pair[1].ts_init)
        );

        if let Some(last) = bars.last() {
            assert_eq!(last.ts_init, millis_to_unix_nanos(end_ms - start_offset_ms));
            assert_eq!(last.close, Price::from("11.25"));
        }

        if first_page_row {
            assert_eq!(bars[0].ts_init, millis_to_unix_nanos(open_ms + MINUTE_MS));
            assert_eq!(bars[0].close, Price::from("10.25"));
        }
    } else {
        assert!(matches!(
            result,
            Err(LighterHttpError::HistoryIncomplete {
                data_type: "bar",
                pages: HISTORY_REQUEST_PAGE_CAP,
            })
        ));
    }
}

#[tokio::test]
async fn domain_client_request_bars_accepts_limit_on_final_capped_page() {
    let final_page = HISTORY_REQUEST_PAGE_CAP - 1;
    let (result, calls) =
        request_bar_history_pages(HISTORY_REQUEST_PAGE_CAP + 1, Some(final_page), Some(1)).await;
    let bars = result.unwrap();
    let page_span_ms = i64::from(LIGHTER_CANDLES_MAX_LIMIT) * MINUTE_MS;
    let expected_ts = millis_to_unix_nanos(i64::try_from(final_page).unwrap() * page_span_ms);

    assert_eq!(calls, HISTORY_REQUEST_PAGE_CAP);
    assert_eq!(bars.len(), 1);
    assert_eq!(
        bars[0].bar_type,
        one_minute_bar_type(create_test_instrument().id())
    );
    assert_eq!(bars[0].open, Price::from("1.00"));
    assert_eq!(bars[0].high, Price::from("1.00"));
    assert_eq!(bars[0].low, Price::from("1.00"));
    assert_eq!(bars[0].close, Price::from("1.00"));
    assert_eq!(bars[0].volume, Quantity::from("1.0000"));
    assert_eq!(bars[0].ts_event, expected_ts);
}

#[tokio::test]
async fn domain_client_request_bars_rejects_unsupported_bar_type() {
    let base_url = spawn_server(
        Router::new().route("/api/v1/orderBookDetails", get(handle_order_book_details)),
    )
    .await;
    let client =
        LighterHttpClient::new(LighterEnvironment::Mainnet, Some(base_url), 10, None).unwrap();
    let instrument = create_test_instrument();
    let bar_type = unsupported_three_minute_bar_type(instrument.id());
    let start = Timestamp::from_millisecond(1_700_000_000_000).unwrap();
    let end = Timestamp::from_millisecond(1_700_000_060_000).unwrap();

    client
        .get_order_book_details(&LighterOrderBookDetailsQuery::default())
        .await
        .unwrap();
    let error = client
        .request_bars(&instrument, bar_type, Some(start), Some(end), Some(1))
        .await
        .unwrap_err();

    assert!(matches!(
        error,
        LighterHttpError::Parse(message)
            if message == "unsupported Lighter candle minute step: 3"
    ));
}

#[tokio::test]
async fn domain_client_request_instrument_errors_when_not_found() {
    let base_url = spawn_server(
        Router::new().route("/api/v1/orderBookDetails", get(handle_order_book_details)),
    )
    .await;
    let client =
        LighterHttpClient::new(LighterEnvironment::Mainnet, Some(base_url), 10, None).unwrap();
    let instrument_id = InstrumentId::new(Symbol::new("BTC-PERP"), Venue::new("LIGHTER"));

    let error = client.request_instrument(instrument_id).await.unwrap_err();

    assert!(matches!(
        error,
        LighterHttpError::Parse(message)
            if message == "instrument BTC-PERP.LIGHTER not found"
    ));
}

#[tokio::test]
async fn raw_client_get_account_preserves_pagination() {
    let cursor = "page+/ token=&";

    let base_url = spawn_server(Router::new().route(
        "/api/v1/account",
        get(
            move |Query(params): Query<HashMap<String, String>>| async move {
                let expected = HashMap::from([
                    ("by".to_string(), "l1_address".to_string()),
                    (
                        "value".to_string(),
                        "0x0000000000000000000000000000000000000000".to_string(),
                    ),
                    ("active_only".to_string(), "false".to_string()),
                ]);

                if params.contains_key("cursor") {
                    let mut expected = expected;
                    expected.insert("cursor".to_string(), cursor.to_string());
                    assert_eq!(params, expected);
                    serde_json::json!({"code": 200, "total": 0, "accounts": []}).to_string()
                } else {
                    assert_eq!(params, expected);
                    let mut body: serde_json::Value = serde_json::from_str(HTTP_ACCOUNT).unwrap();
                    body["next_cursor"] = cursor.into();
                    body.to_string()
                }
            },
        ),
    ))
    .await;

    let client = raw_client(base_url);

    let mut query = LighterAccountQuery {
        by: LighterAccountLookup::L1Address,
        value: "0x0000000000000000000000000000000000000000".to_string(),
        cursor: None,
        active_only: Some(false),
    };

    let first = client.get_account(&query).await.unwrap();
    query.cursor = first.next_cursor.clone();
    let last = client.get_account(&query).await.unwrap();

    assert_eq!(first.accounts[0].account_index, 123_456);
    assert_eq!(first.next_cursor.as_deref(), Some(cursor));
    assert!(last.accounts.is_empty());
    assert_eq!(last.next_cursor, None);
}

#[tokio::test]
async fn domain_client_get_account_detail_queries_by_index_and_parses_first_account() {
    let base_url = spawn_server(Router::new().route("/api/v1/account", get(handle_account))).await;
    let client =
        LighterHttpClient::new(LighterEnvironment::Mainnet, Some(base_url), 10, None).unwrap();

    let detail = client.get_account_detail(123_456).await.unwrap();

    assert_eq!(detail.account_index, 123_456);
    assert_eq!(detail.account_type, 0);
    assert_eq!(detail.status, 1);
    assert_eq!(
        detail.l1_address,
        "0x0000000000000000000000000000000000000000"
    );
}

#[tokio::test]
async fn domain_client_get_account_detail_errors_on_empty_accounts() {
    let base_url =
        spawn_server(Router::new().route("/api/v1/account", get(handle_account_empty))).await;
    let client =
        LighterHttpClient::new(LighterEnvironment::Mainnet, Some(base_url), 10, None).unwrap();

    let error = client.get_account_detail(123_456).await.unwrap_err();

    assert!(matches!(
        error,
        LighterHttpError::Parse(message)
            if message == "no account returned for index 123456"
    ));
}

async fn request_funding_history_pages(
    page_count: usize,
    row_page: Option<usize>,
    limit: Option<usize>,
) -> (Result<Vec<FundingRateUpdate>, LighterHttpError>, usize) {
    let calls = Arc::new(AtomicUsize::new(0));

    let state = CappedHistoryState {
        calls: Arc::clone(&calls),
        page_count,
        row_page,
    };

    let base_url = spawn_server(
        Router::new()
            .route("/api/v1/orderBookDetails", get(handle_order_book_details))
            .route("/api/v1/fundings", get(handle_capped_fundings))
            .with_state(state),
    )
    .await;
    let client = history_http_client(base_url);
    let instrument = create_test_instrument();
    let start = Timestamp::from_millisecond(0).unwrap();
    let interval_ms = LighterFundingResolution::OneHour.interval_millis();
    let page_span_ms = i64::from(LIGHTER_FUNDINGS_MAX_LIMIT - 1) * interval_ms;
    let end_ms = i64::try_from(page_count).unwrap() * page_span_ms;
    let end = Timestamp::from_millisecond(end_ms).unwrap();

    client
        .get_order_book_details(&LighterOrderBookDetailsQuery::default())
        .await
        .unwrap();
    let result = client
        .request_funding_rates(&instrument, Some(start), Some(end), limit)
        .await;

    (result, calls.load(Ordering::SeqCst))
}

async fn request_bar_history_pages(
    page_count: usize,
    row_page: Option<usize>,
    limit: Option<u32>,
) -> (Result<Vec<Bar>, LighterHttpError>, usize) {
    let calls = Arc::new(AtomicUsize::new(0));

    let state = CappedHistoryState {
        calls: Arc::clone(&calls),
        page_count,
        row_page,
    };

    let base_url = spawn_server(
        Router::new()
            .route("/api/v1/orderBookDetails", get(handle_order_book_details))
            .route("/api/v1/candles", get(handle_capped_candles))
            .with_state(state),
    )
    .await;
    let client = history_http_client(base_url);
    let instrument = create_test_instrument();
    let bar_type = one_minute_bar_type(instrument.id());
    let start = Timestamp::from_millisecond(0).unwrap();
    let page_span_ms = i64::from(LIGHTER_CANDLES_MAX_LIMIT) * MINUTE_MS;
    let end_ms = i64::try_from(page_count).unwrap() * page_span_ms + MINUTE_MS - 1;
    let end = Timestamp::from_millisecond(end_ms).unwrap();

    client
        .get_order_book_details(&LighterOrderBookDetailsQuery::default())
        .await
        .unwrap();
    let result = client
        .request_bars(&instrument, bar_type, Some(start), Some(end), limit)
        .await;

    (result, calls.load(Ordering::SeqCst))
}

fn history_http_client(base_url: String) -> LighterHttpClient {
    let quota = Quota::per_second(NonZeroU32::new(10_000).unwrap())
        .unwrap()
        .allow_burst(NonZeroU32::new(10_000).unwrap());
    let raw_client = LighterRawHttpClient::new_with_quotas(
        LighterEnvironment::Mainnet,
        Some(base_url),
        10,
        None,
        quota,
        None,
    )
    .unwrap();

    LighterHttpClient::from_raw(raw_client)
}

async fn handle_next_nonce(Query(query): Query<LighterNextNonceQuery>) -> Response {
    assert_eq!(query.account_index, 12_345);
    assert_eq!(query.api_key_index, 5);
    (StatusCode::OK, HTTP_NEXT_NONCE).into_response()
}

async fn handle_maker_only_api_keys(
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let authorization = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok());

    if authorization != Some("auth-token")
        || query.get("account_index").map(String::as_str) != Some("712440")
        || query.contains_key("auth")
        || query.contains_key("authorization")
    {
        return (
            StatusCode::BAD_REQUEST,
            r#"{"code":400,"message":"unexpected maker-only request"}"#,
        )
            .into_response();
    }

    (StatusCode::OK, r#"{"code":200,"api_key_indexes":[5]}"#).into_response()
}

async fn handle_referral_use(headers: HeaderMap, body: Bytes) -> Response {
    let authorization = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok());
    let content_type = headers
        .get("content-type")
        .and_then(|value| value.to_str().ok());
    let fields = url::form_urlencoded::parse(&body)
        .into_owned()
        .collect::<HashMap<String, String>>();

    if authorization != Some("auth-token")
        || content_type != Some("application/x-www-form-urlencoded")
        || fields.len() != 2
        || fields.get("l1_address").map(String::as_str)
            != Some("0x0000000000000000000000000000000000000000")
        || fields.get("referral_code").map(String::as_str) != Some("NAUTILUS")
    {
        return (
            StatusCode::BAD_REQUEST,
            r#"{"code":400,"message":"unexpected referral use request"}"#,
        )
            .into_response();
    }

    (StatusCode::OK, r#"{"code":200,"message":null}"#).into_response()
}

async fn handle_send_tx(headers: HeaderMap, body: Bytes) -> Response {
    let body = assert_lighter_multipart_body(&headers, &body);
    assert!(body.contains("name=\"tx_type\"\r\n\r\n14\r\n"));
    assert!(body.contains(
        "name=\"tx_info\"\r\n\r\n{\"AccountIndex\":1,\"Nonce\":2,\"Sig\":\"0xsig\"}\r\n"
    ));
    assert!(body.contains("name=\"price_protection\"\r\n\r\ntrue\r\n"));
    (
        StatusCode::OK,
        r#"{"code":200,"tx_hash":"0xabc","predicted_execution_time_ms":1751465474,"volume_quota_remaining":123}"#,
    )
        .into_response()
}

async fn handle_send_tx_false_price_protection(headers: HeaderMap, body: Bytes) -> Response {
    let body = assert_lighter_multipart_body(&headers, &body);
    assert!(body.contains("name=\"tx_type\"\r\n\r\n14\r\n"));
    assert!(body.contains(
        "name=\"tx_info\"\r\n\r\n{\"AccountIndex\":1,\"Nonce\":2,\"Sig\":\"0xsig\"}\r\n"
    ));
    assert!(body.contains("name=\"price_protection\"\r\n\r\nfalse\r\n"));
    (
        StatusCode::OK,
        r#"{"code":200,"tx_hash":"0xabc","predicted_execution_time_ms":1751465474,"volume_quota_remaining":123}"#,
    )
        .into_response()
}

async fn handle_send_tx_batch(headers: HeaderMap, body: Bytes) -> Response {
    let body = assert_lighter_multipart_body(&headers, &body);
    assert!(body.contains("name=\"tx_types\"\r\n\r\n[14,15]\r\n"));
    assert!(
        body.contains("name=\"tx_infos\"\r\n\r\n[{\"AccountIndex\":1},{\"AccountIndex\":1}]\r\n")
    );
    (
        StatusCode::OK,
        concat!(
            r#"{"code":200,"tx_hash":["0xabc","0xdef"],"#,
            r#""predicted_execution_time_ms":1751465475,"volume_quota_remaining":122}"#,
        ),
    )
        .into_response()
}

async fn handle_send_tx_batch_without_volume_quota(headers: HeaderMap, body: Bytes) -> Response {
    let body = assert_lighter_multipart_body(&headers, &body);
    assert!(body.contains("name=\"tx_types\"\r\n\r\n[14,15]\r\n"));
    (
        StatusCode::OK,
        r#"{"code":200,"tx_hash":["0xabc","0xdef"],"predicted_execution_time_ms":1751465475}"#,
    )
        .into_response()
}

async fn handle_send_tx_success_body_venue_error(headers: HeaderMap, body: Bytes) -> Response {
    let body = assert_lighter_multipart_body(&headers, &body);
    assert!(body.contains("name=\"tx_type\"\r\n\r\n14\r\n"));
    assert!(body.contains("name=\"tx_info\"\r\n\r\n"));
    assert!(!body.contains("name=\"price_protection\""));
    (StatusCode::OK, r#"{"code":1001,"message":"invalid tx"}"#).into_response()
}

async fn handle_send_tx_batch_success_body_rate_limit(headers: HeaderMap, body: Bytes) -> Response {
    let body = assert_lighter_multipart_body(&headers, &body);
    assert!(body.contains("name=\"tx_types\"\r\n\r\n[14,15]\r\n"));
    assert!(body.contains("name=\"tx_infos\"\r\n\r\n[]\r\n"));
    (StatusCode::OK, r#"{"code":429,"message":"slow down"}"#).into_response()
}

async fn handle_order_books(Query(query): Query<LighterOrderBooksQuery>) -> Response {
    assert_eq!(query.market_id, Some(0));
    assert_eq!(query.filter, Some(LighterOrderBookFilter::Perp));
    (StatusCode::OK, HTTP_ORDER_BOOKS).into_response()
}

async fn handle_order_book_details_filtered(
    Query(query): Query<LighterOrderBookDetailsQuery>,
) -> Response {
    assert_eq!(query.market_id, Some(0));
    assert_eq!(query.filter, Some(LighterOrderBookFilter::Perp));
    (StatusCode::OK, HTTP_ORDER_BOOK_DETAILS).into_response()
}

async fn handle_order_book_details() -> Response {
    (StatusCode::OK, HTTP_ORDER_BOOK_DETAILS).into_response()
}

async fn handle_order_book_orders(Query(query): Query<LighterOrderBookOrdersQuery>) -> Response {
    assert_eq!(query.market_id, 0);
    assert_eq!(query.limit, 25);
    (StatusCode::OK, HTTP_ORDER_BOOK_ORDERS).into_response()
}

async fn handle_recent_trades(Query(query): Query<LighterRecentTradesQuery>) -> Response {
    assert_eq!(query.market_id, 0);
    assert_eq!(query.limit, 10);
    (StatusCode::OK, HTTP_RECENT_TRADES).into_response()
}

async fn handle_domain_trades(Query(query): Query<LighterTradesQuery>) -> Response {
    assert_eq!(query.authorization, None);
    assert_eq!(query.auth, None);
    assert_eq!(query.market_id, Some(0));
    assert_eq!(query.account_index, None);
    assert_eq!(query.order_index, None);
    assert_eq!(query.sort_by, LighterTradeSortBy::TradeId);
    assert_eq!(query.sort_dir, None);
    assert_eq!(query.cursor, None);
    assert_eq!(query.from_timestamp, None);
    assert_eq!(query.ask_filter, None);
    assert_eq!(query.role, None);
    assert_eq!(query.trade_type, None);
    assert_eq!(query.limit, 50);
    assert_eq!(query.aggregate, None);
    (StatusCode::OK, HTTP_RECENT_TRADES).into_response()
}

async fn handle_candles(Query(query): Query<LighterCandlesQuery>) -> Response {
    assert_eq!(query.market_id, 0);
    assert_eq!(query.resolution, LighterCandleResolution::OneMinute);
    assert_eq!(query.start_timestamp, 1_700_000_000_000);
    assert_eq!(query.end_timestamp, 1_700_000_120_000);
    assert_eq!(query.count_back, i64::from(LIGHTER_CANDLES_MAX_LIMIT));
    assert_eq!(query.set_timestamp_to_end, Some(false));
    (StatusCode::OK, HTTP_CANDLES).into_response()
}

async fn handle_fundings(Query(query): Query<LighterFundingsQuery>) -> Response {
    assert_eq!(query.market_id, 0);
    assert_eq!(query.resolution, LighterFundingResolution::OneHour);
    assert_eq!(query.start_timestamp, 1_778_702_400_000);
    assert_eq!(query.end_timestamp, 1_778_706_000_000);
    assert_eq!(query.count_back, 2);
    (StatusCode::OK, HTTP_FUNDINGS).into_response()
}

async fn handle_domain_fundings(Query(query): Query<LighterFundingsQuery>) -> Response {
    assert_eq!(query.market_id, 0);
    assert_eq!(query.resolution, LighterFundingResolution::OneHour);
    assert_eq!(query.start_timestamp, 1_778_702_400_000);
    assert_eq!(query.end_timestamp, 1_778_706_001_000);
    assert_eq!(query.count_back, i64::from(LIGHTER_FUNDINGS_MAX_LIMIT));
    (StatusCode::OK, HTTP_FUNDINGS).into_response()
}

async fn handle_paginated_fundings(
    State(state): State<PaginatedFundingsState>,
    Query(query): Query<LighterFundingsQuery>,
) -> Response {
    assert_eq!(query.market_id, 0);
    assert_eq!(query.resolution, LighterFundingResolution::OneHour);
    assert_eq!(query.count_back, i64::from(LIGHTER_FUNDINGS_MAX_LIMIT));
    let page = state.calls.fetch_add(1, Ordering::SeqCst);
    let interval_ms = LighterFundingResolution::OneHour.interval_millis();
    let page_span_ms = i64::from(LIGHTER_FUNDINGS_MAX_LIMIT - 1) * interval_ms;
    // Each window spans at most `cap - 1` intervals so `count_back == cap` keeps
    // the window's first row (the endpoint excludes end_timestamp).
    assert!(query.end_timestamp - query.start_timestamp <= page_span_ms);
    let boundary_ms = state.start_ms + page_span_ms;
    let end_ms = boundary_ms + interval_ms;

    match page {
        0 => {
            assert_eq!(query.start_timestamp, state.start_ms);
            assert_eq!(query.end_timestamp, boundary_ms);
            let body = fundings_response(&[
                (state.start_ms / 1000, "0.0012", "long"),
                (boundary_ms / 1000, "0.0099", "short"),
            ]);
            (StatusCode::OK, body).into_response()
        }
        1 => {
            assert_eq!(query.start_timestamp, boundary_ms);
            assert_eq!(query.end_timestamp, end_ms + 1_000);
            let body = fundings_response(&[
                (boundary_ms / 1000, "0.0002", "short"),
                (end_ms / 1000, "0.0001", "long"),
            ]);
            (StatusCode::OK, body).into_response()
        }
        _ => (StatusCode::INTERNAL_SERVER_ERROR, "unexpected funding page").into_response(),
    }
}

async fn handle_limit_paginated_fundings(
    State(state): State<PaginatedFundingsState>,
    Query(query): Query<LighterFundingsQuery>,
) -> Response {
    assert_eq!(query.market_id, 0);
    assert_eq!(query.resolution, LighterFundingResolution::OneHour);
    assert_eq!(query.count_back, i64::from(LIGHTER_FUNDINGS_MAX_LIMIT));
    let page = state.calls.fetch_add(1, Ordering::SeqCst);
    let interval_ms = LighterFundingResolution::OneHour.interval_millis();
    let page_span_ms = i64::from(LIGHTER_FUNDINGS_MAX_LIMIT - 1) * interval_ms;
    let boundary_ms = state.start_ms + page_span_ms;
    let end_ms = boundary_ms + interval_ms;

    match page {
        0 => {
            assert_eq!(query.start_timestamp, state.start_ms);
            assert_eq!(query.end_timestamp, boundary_ms);
            let body = fundings_response(&[
                ((state.start_ms + interval_ms) / 1000, "0.0003", "long"),
                (state.start_ms / 1000, "0.0012", "long"),
                (boundary_ms / 1000, "0.0002", "short"),
            ]);
            (StatusCode::OK, body).into_response()
        }
        1 => {
            assert_eq!(query.start_timestamp, boundary_ms);
            assert_eq!(query.end_timestamp, end_ms + 1_000);
            let body = fundings_response(&[
                (boundary_ms / 1000, "0.0002", "short"),
                (end_ms / 1000, "0.0001", "long"),
            ]);
            (StatusCode::OK, body).into_response()
        }
        _ => (StatusCode::INTERNAL_SERVER_ERROR, "unexpected funding page").into_response(),
    }
}

async fn handle_latest_fundings(
    State(state): State<LatestFundingsState>,
    Query(query): Query<LighterFundingsQuery>,
) -> Response {
    assert_eq!(query.market_id, 0);
    assert_eq!(query.resolution, LighterFundingResolution::OneHour);
    assert_eq!(query.count_back, i64::from(LIGHTER_FUNDINGS_MAX_LIMIT));
    let interval_ms = LighterFundingResolution::OneHour.interval_millis();
    // No start: the lookback spans `limit + 1` intervals (limit is 2 in this test).
    assert_eq!(query.start_timestamp, state.end_ms - 3 * interval_ms);
    assert_eq!(query.end_timestamp, state.end_ms + 1_000);
    let body = fundings_response(&[
        ((state.end_ms - 3 * interval_ms) / 1000, "0.0005", "long"),
        ((state.end_ms - 2 * interval_ms) / 1000, "0.0006", "long"),
        ((state.end_ms - interval_ms) / 1000, "0.0007", "long"),
        (state.end_ms / 1000, "0.0008", "short"),
    ]);
    (StatusCode::OK, body).into_response()
}

async fn handle_capped_fundings(
    State(state): State<CappedHistoryState>,
    Query(query): Query<LighterFundingsQuery>,
) -> Response {
    let page = state.calls.fetch_add(1, Ordering::SeqCst);
    let interval_ms = LighterFundingResolution::OneHour.interval_millis();
    let page_span_ms = i64::from(LIGHTER_FUNDINGS_MAX_LIMIT - 1) * interval_ms;
    let expected_start_ms = i64::try_from(page).unwrap() * page_span_ms;
    let end_ms = expected_start_ms + page_span_ms;
    let last_page = page + 1 == state.page_count;

    assert_eq!(query.market_id, 0);
    assert_eq!(query.resolution, LighterFundingResolution::OneHour);
    assert_eq!(query.start_timestamp, expected_start_ms);
    assert_eq!(query.end_timestamp, end_ms + 1_000 * i64::from(last_page));
    assert_eq!(query.count_back, i64::from(LIGHTER_FUNDINGS_MAX_LIMIT));

    let body = if state.row_page == Some(page) {
        fundings_response(&[(expected_start_ms / 1000, "0.0012", "long")])
    } else if last_page {
        fundings_response(&[(end_ms / 1000, "0.0002", "short")])
    } else {
        fundings_response(&[])
    };

    (StatusCode::OK, body).into_response()
}

async fn handle_domain_candles(Query(query): Query<LighterCandlesQuery>) -> Response {
    assert_eq!(query.market_id, 0);
    assert_eq!(query.resolution, LighterCandleResolution::OneMinute);
    assert_eq!(query.start_timestamp, 1_700_000_000_000);
    assert_eq!(query.end_timestamp, 1_700_000_061_000);
    assert_eq!(query.count_back, i64::from(LIGHTER_CANDLES_MAX_LIMIT));
    assert_eq!(query.set_timestamp_to_end, Some(false));
    let mut response: serde_json::Value = serde_json::from_str(HTTP_CANDLES).unwrap();
    response["c"].as_array_mut().unwrap().reverse();
    (StatusCode::OK, response.to_string()).into_response()
}

async fn handle_capped_candles(
    State(state): State<CappedHistoryState>,
    Query(query): Query<LighterCandlesQuery>,
) -> Response {
    let page = state.calls.fetch_add(1, Ordering::SeqCst);
    let page_span_ms = i64::from(LIGHTER_CANDLES_MAX_LIMIT) * MINUTE_MS;
    let expected_start_ms = i64::try_from(page).unwrap() * page_span_ms;

    assert_eq!(query.market_id, 0);
    assert_eq!(query.resolution, LighterCandleResolution::OneMinute);
    assert_eq!(query.start_timestamp, expected_start_ms);
    assert_eq!(query.end_timestamp, expected_start_ms + page_span_ms);
    assert_eq!(query.count_back, i64::from(LIGHTER_CANDLES_MAX_LIMIT));
    assert_eq!(query.set_timestamp_to_end, Some(false));

    let body = if state.row_page == Some(page) {
        candles_response(&[(expected_start_ms, "1.00")])
    } else {
        candles_response(&[])
    };

    (StatusCode::OK, body).into_response()
}

async fn handle_domain_candles_with_gap(Query(query): Query<LighterCandlesQuery>) -> Response {
    assert_eq!(query.market_id, 0);
    assert_eq!(query.resolution, LighterCandleResolution::OneMinute);
    assert_eq!(query.start_timestamp, 1_700_000_000_000);
    assert_eq!(query.end_timestamp, 1_700_000_061_000);
    assert_eq!(query.count_back, i64::from(LIGHTER_CANDLES_MAX_LIMIT));
    assert_eq!(query.set_timestamp_to_end, Some(false));

    let mut response: serde_json::Value = serde_json::from_str(HTTP_CANDLES).unwrap();
    let candles = response["c"].as_array_mut().unwrap();
    let mut gap = candles[0].clone();
    gap.as_object_mut().unwrap().remove("o");
    candles.insert(1, gap);

    (StatusCode::OK, response.to_string()).into_response()
}

async fn handle_incomplete_candles(
    State(state): State<IncompleteCandlesState>,
    Query(query): Query<LighterCandlesQuery>,
) -> Response {
    assert_candles_query_common(&query);
    assert_eq!(query.start_timestamp, state.completed_start_ms - MINUTE_MS);
    let body = candles_response(&[
        (state.completed_start_ms, "10.25"),
        (state.incomplete_start_ms, "99.99"),
    ]);
    (StatusCode::OK, body).into_response()
}

async fn handle_latest_candles(
    State(state): State<LatestCandlesState>,
    Query(query): Query<LighterCandlesQuery>,
) -> Response {
    assert_candles_query_common(&query);
    assert_eq!(query.start_timestamp, state.end_ms - 3 * MINUTE_MS);
    assert_eq!(query.end_timestamp, state.end_ms - MINUTE_MS + 1_000);
    let body = candles_response(&[
        (state.end_ms - 3 * MINUTE_MS, "10.25"),
        (state.end_ms - 2 * MINUTE_MS, "11.25"),
        (state.end_ms - MINUTE_MS, "12.25"),
    ]);
    (StatusCode::OK, body).into_response()
}

async fn handle_paginated_candles(
    State(state): State<PaginatedCandlesState>,
    Query(query): Query<LighterCandlesQuery>,
) -> Response {
    assert_candles_query_common(&query);
    let page = state.calls.fetch_add(1, Ordering::SeqCst);
    let page_span_ms = i64::from(LIGHTER_CANDLES_MAX_LIMIT) * MINUTE_MS;

    match page {
        0 => {
            assert_eq!(query.start_timestamp, state.start_ms);
            assert_eq!(query.end_timestamp, state.start_ms + page_span_ms);
            let body = candles_response(&[
                (state.start_ms, "10.25"),
                (state.start_ms + page_span_ms, "99.99"),
            ]);
            (StatusCode::OK, body).into_response()
        }
        1 => {
            assert_eq!(query.start_timestamp, state.start_ms + page_span_ms);
            assert_eq!(query.end_timestamp, state.start_ms + page_span_ms + 1_000);
            let body = candles_response(&[
                (state.start_ms, "99.99"),
                (state.start_ms + page_span_ms, "11.25"),
            ]);
            (StatusCode::OK, body).into_response()
        }
        _ => (StatusCode::INTERNAL_SERVER_ERROR, "unexpected candle page").into_response(),
    }
}

async fn handle_trades(
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    Query(query): Query<LighterTradesQuery>,
) -> Response {
    assert_eq!(
        headers
            .get("authorization")
            .map(|value| value.to_str().unwrap()),
        Some("bearer-token")
    );
    assert!(!params.contains_key("authorization"));
    assert!(!params.contains_key("auth"));
    assert_eq!(query.market_id, Some(0));
    assert_eq!(query.account_index, Some(712_440));
    assert_eq!(query.order_index, Some(281_476_929_510_110));
    assert_eq!(query.sort_by, LighterTradeSortBy::Timestamp);
    assert_eq!(query.sort_dir, Some(LighterSortDirection::Desc));
    assert_eq!(query.cursor.as_deref(), Some("cursor-1"));
    assert_eq!(query.from_timestamp, Some(1_700_000_000_000));
    assert_eq!(query.ask_filter, Some(1));
    assert_eq!(query.role, Some(LighterTradeRole::Maker));
    assert_eq!(query.trade_type, Some(LighterTradeQueryType::Trade));
    assert_eq!(query.limit, 50);
    assert_eq!(query.aggregate, Some(true));
    (StatusCode::OK, HTTP_RECENT_TRADES).into_response()
}

async fn handle_trades_with_page_size_limit(Query(query): Query<LighterTradesQuery>) -> Response {
    assert_eq!(query.limit, LIGHTER_REST_PAGE_SIZE);
    (StatusCode::OK, HTTP_RECENT_TRADES).into_response()
}

async fn handle_account_active_orders(
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    Query(query): Query<LighterAccountActiveOrdersQuery>,
) -> Response {
    assert_eq!(
        headers
            .get("authorization")
            .map(|value| value.to_str().unwrap()),
        Some("auth-token")
    );
    assert!(!params.contains_key("authorization"));
    assert!(!params.contains_key("auth"));
    assert_eq!(query.account_index, 712_440);
    assert_eq!(query.market_id, 0);
    (StatusCode::OK, HTTP_ORDERS).into_response()
}

async fn handle_account_inactive_orders(
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    Query(query): Query<LighterAccountInactiveOrdersQuery>,
) -> Response {
    assert_eq!(
        headers
            .get("authorization")
            .map(|value| value.to_str().unwrap()),
        Some("bearer-token")
    );
    assert!(!params.contains_key("authorization"));
    assert!(!params.contains_key("auth"));
    assert_eq!(query.account_index, 712_440);
    assert_eq!(query.market_id, Some(0));
    assert_eq!(query.ask_filter, Some(1));
    assert_eq!(
        query.between_timestamps.as_deref(),
        Some("1700000000-1700003600"),
    );
    assert_eq!(query.cursor.as_deref(), Some("cursor-1"));
    assert_eq!(query.limit, 50);
    (StatusCode::OK, HTTP_ORDERS).into_response()
}

async fn handle_account(Query(query): Query<LighterAccountQuery>) -> Response {
    assert_eq!(query.by, LighterAccountLookup::Index);
    assert_eq!(query.value, "123456");
    assert_eq!(query.cursor, None);
    assert_eq!(query.active_only, None);
    (StatusCode::OK, HTTP_ACCOUNT).into_response()
}

async fn handle_account_empty() -> Response {
    (StatusCode::OK, r#"{"code":200,"total":0,"accounts":[]}"#).into_response()
}

async fn handle_rate_limit() -> Response {
    (StatusCode::TOO_MANY_REQUESTS, "too many requests").into_response()
}

#[derive(Clone)]
struct TransientFailureState {
    calls: Arc<AtomicUsize>,
    fail_until: u32,
    fail_status: StatusCode,
    success_body: &'static str,
}

async fn handle_transient_failure(State(state): State<TransientFailureState>) -> Response {
    let call = state.calls.fetch_add(1, Ordering::SeqCst) as u32;
    if call < state.fail_until {
        (state.fail_status, "").into_response()
    } else {
        (StatusCode::OK, state.success_body).into_response()
    }
}

async fn handle_transient_post(State(state): State<TransientFailureState>) -> Response {
    let call = state.calls.fetch_add(1, Ordering::SeqCst) as u32;
    if call < state.fail_until {
        (state.fail_status, "").into_response()
    } else {
        (StatusCode::OK, state.success_body).into_response()
    }
}

#[derive(Clone)]
struct StructuredFailureState {
    calls: Arc<AtomicUsize>,
    fail_until: u32,
    fail_status: StatusCode,
    fail_body: &'static str,
    success_body: &'static str,
}

async fn handle_structured_failure(State(state): State<StructuredFailureState>) -> Response {
    let call = state.calls.fetch_add(1, Ordering::SeqCst) as u32;
    if call < state.fail_until {
        (state.fail_status, state.fail_body).into_response()
    } else {
        (StatusCode::OK, state.success_body).into_response()
    }
}

async fn handle_venue_error() -> Response {
    (
        StatusCode::BAD_REQUEST,
        r#"{"code":1001,"message":"invalid market"}"#,
    )
        .into_response()
}

async fn handle_method_not_allowed() -> Response {
    (StatusCode::METHOD_NOT_ALLOWED, "method not allowed").into_response()
}

async fn handle_body_rate_limit() -> Response {
    (
        StatusCode::BAD_REQUEST,
        r#"{"code":429,"message":"slow down"}"#,
    )
        .into_response()
}

async fn handle_success_body_venue_error() -> Response {
    (
        StatusCode::OK,
        r#"{"code":1001,"message":"invalid market","order_books":[]}"#,
    )
        .into_response()
}

async fn handle_success_body_rate_limit() -> Response {
    (
        StatusCode::OK,
        r#"{"code":429,"message":"slow down","next_cursor":null,"trades":[]}"#,
    )
        .into_response()
}

fn raw_client(base_url: String) -> LighterRawHttpClient {
    let mut client =
        LighterRawHttpClient::new(LighterEnvironment::Mainnet, Some(base_url), 10, None).unwrap();
    client.set_retry_manager(fast_retry_manager(3));
    client
}

// Compressed retry timings keep retry-path assertions in the millisecond range.
fn fast_retry_manager(max_retries: u32) -> RetryManager<LighterHttpError> {
    RetryManager::new(RetryConfig {
        max_retries,
        initial_delay_ms: 1,
        max_delay_ms: 1,
        backoff_factor: 1.0,
        jitter_ms: 0,
        operation_timeout_ms: Some(60_000),
        immediate_first: true,
        max_elapsed_ms: Some(60_000),
    })
}

fn assert_lighter_multipart_body<'a>(headers: &HeaderMap, body: &'a Bytes) -> &'a str {
    let content_type = headers
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    assert!(content_type.starts_with("multipart/form-data; boundary="));

    let body = std::str::from_utf8(body).unwrap();
    assert!(body.contains("--nautilus-lighter-form-boundary\r\n"));
    assert!(body.ends_with("--nautilus-lighter-form-boundary--\r\n"));
    body
}

fn assert_candles_query_common(query: &LighterCandlesQuery) {
    assert_eq!(query.market_id, 0);
    assert_eq!(query.resolution, LighterCandleResolution::OneMinute);
    assert_eq!(query.count_back, i64::from(LIGHTER_CANDLES_MAX_LIMIT));
    assert_eq!(query.set_timestamp_to_end, Some(false));
}

fn candles_response(candles: &[(i64, &str)]) -> String {
    let entries = candles
        .iter()
        .map(|(timestamp, close)| {
            format!(
                r#"{{"t":{timestamp},"o":{close},"h":{close},"l":{close},"c":{close},"v":1.0000,"V":100.0,"i":1}}"#
            )
        })
        .collect::<Vec<_>>()
        .join(",");

    format!(r#"{{"code":200,"r":"1m","c":[{entries}]}}"#)
}

fn fundings_response(rows: &[(i64, &str, &str)]) -> String {
    let entries = rows
        .iter()
        .map(|(timestamp, rate, direction)| {
            format!(
                r#"{{"timestamp":{timestamp},"value":"0.0","rate":"{rate}","direction":"{direction}"}}"#
            )
        })
        .collect::<Vec<_>>()
        .join(",");

    format!(r#"{{"code":200,"resolution":"1h","fundings":[{entries}]}}"#)
}

fn one_minute_bar_type(instrument_id: InstrumentId) -> BarType {
    BarType::new(
        instrument_id,
        BarSpecification::new(1, BarAggregation::Minute, PriceType::Last),
        AggregationSource::External,
    )
}

fn unsupported_three_minute_bar_type(instrument_id: InstrumentId) -> BarType {
    BarType::new(
        instrument_id,
        BarSpecification::new(3, BarAggregation::Minute, PriceType::Last),
        AggregationSource::External,
    )
}

fn millis_to_unix_nanos(timestamp_ms: i64) -> UnixNanos {
    let timestamp_ms = u64::try_from(timestamp_ms).unwrap();
    UnixNanos::from(timestamp_ms * 1_000_000)
}

async fn spawn_server(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    format!("http://{addr}")
}

fn create_test_instrument() -> InstrumentAny {
    let instrument_id = InstrumentId::new(Symbol::new("ETH-PERP"), Venue::new("LIGHTER"));

    InstrumentAny::CryptoPerpetual(
        CryptoPerpetual::builder()
            .instrument_id(instrument_id)
            .raw_symbol(Symbol::new("ETH-PERP"))
            .base_currency(Currency::from("ETH"))
            .quote_currency(Currency::from("USDC"))
            .settlement_currency(Currency::from("USDC"))
            .is_inverse(false)
            .price_precision(2)
            .size_precision(4)
            .price_increment(Price::from("0.01"))
            .size_increment(Quantity::from("0.0001"))
            .ts_event(UnixNanos::default())
            .ts_init(UnixNanos::default())
            .build()
            .unwrap(),
    )
}

#[tokio::test]
async fn test_request_events_paginates_cursors_and_filters_operator_separately_from_creator() {
    let fixture: serde_json::Value = serde_json::from_str(HTTP_BINARY_OPTION_EVENTS).unwrap();
    let event_one = fixture["events"][0].clone();
    let event_two = fixture["events"][1].clone();
    let calls = Arc::new(AtomicUsize::new(0));

    let seen_queries = Arc::new(tokio::sync::Mutex::new(
        Vec::<HashMap<String, String>>::new(),
    ));

    let calls_handler = Arc::clone(&calls);
    let queries_handler = Arc::clone(&seen_queries);

    let router = Router::new().route(
        "/api/v1/events",
        get(move |Query(params): Query<HashMap<String, String>>| {
            let calls_handler = Arc::clone(&calls_handler);
            let queries_handler = Arc::clone(&queries_handler);
            let event_one = event_one.clone();
            let event_two = event_two.clone();

            async move {
                let page = calls_handler.fetch_add(1, Ordering::SeqCst);
                queries_handler.lock().await.push(params.clone());

                let body = match page {
                    0 => serde_json::json!({
                        "code": 200,
                        "next_cursor": 92,
                        "events": [event_one],
                    }),
                    1 => serde_json::json!({
                        "code": 200,
                        "next_cursor": 13780,
                        "events": [event_two],
                    }),
                    _ => serde_json::json!({
                        "code": 200,
                        "next_cursor": 0,
                        "events": [],
                    }),
                };

                (StatusCode::OK, body.to_string()).into_response()
            }
        }),
    );

    let base_url = spawn_server(router).await;
    let client =
        LighterHttpClient::new(LighterEnvironment::Testnet, Some(base_url), 10, None).unwrap();

    let events = client
        .request_events(&LighterEventsQuery {
            active: Some(true),
            limit: Some(1),
            ..Default::default()
        })
        .await
        .unwrap();

    assert_eq!(events.len(), 2);
    assert_eq!(calls.load(Ordering::SeqCst), 3);

    let queries = seen_queries.lock().await;
    assert_eq!(queries[0].get("cursor"), None);
    assert_eq!(queries[1].get("cursor").map(String::as_str), Some("92"));
    assert_eq!(queries[2].get("cursor").map(String::as_str), Some("13780"));
    drop(queries);

    // Reset page counter and verify creator + separate operator filter via discovery config.
    calls.store(0, Ordering::SeqCst);
    let bo_config = LighterBinaryOptionsConfig::builder()
        .creator_account_index(11)
        .operator_account_index(17)
        .active(None)
        .build();
    let instruments = client
        .request_binary_option_instruments(&bo_config)
        .await
        .unwrap();

    assert_eq!(instruments.len(), 1);
    assert_eq!(
        instruments[0].id(),
        InstrumentId::from("EXAMPLE-A-4331-BO.LIGHTER")
    );
    assert_eq!(
        client.market_registry().instrument_id(4331),
        Some(instruments[0].id())
    );
    assert_eq!(client.market_registry().instrument_id(4332), None);
}

#[tokio::test]
async fn test_request_binary_option_single_market_lookup_filters_multi_book_event_without_extra_page()
 {
    let fixture: serde_json::Value = serde_json::from_str(HTTP_BINARY_OPTION_EVENTS).unwrap();
    let multi_book_event = fixture["events"][0].clone();
    let calls = Arc::new(AtomicUsize::new(0));

    let seen_queries = Arc::new(tokio::sync::Mutex::new(
        Vec::<HashMap<String, String>>::new(),
    ));

    let calls_handler = Arc::clone(&calls);
    let queries_handler = Arc::clone(&seen_queries);

    let router = Router::new().route(
        "/api/v1/events",
        get(move |Query(params): Query<HashMap<String, String>>| {
            let calls_handler = Arc::clone(&calls_handler);
            let queries_handler = Arc::clone(&queries_handler);
            let multi_book_event = multi_book_event.clone();

            async move {
                calls_handler.fetch_add(1, Ordering::SeqCst);
                queries_handler.lock().await.push(params);
                // Live venue returns next_cursor = event_id and every book of the event.
                let body = serde_json::json!({
                    "code": 200,
                    "next_cursor": 92,
                    "events": [multi_book_event],
                });
                (StatusCode::OK, body.to_string()).into_response()
            }
        }),
    );

    let base_url = spawn_server(router).await;
    let client =
        LighterHttpClient::new(LighterEnvironment::Testnet, Some(base_url), 10, None).unwrap();

    let recovered = client
        .request_binary_option_instruments_by_market_ids(&[4331])
        .await
        .unwrap();

    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(recovered.len(), 1);
    assert_eq!(
        recovered[0].0.id(),
        InstrumentId::from("EXAMPLE-A-4331-BO.LIGHTER")
    );
    assert_eq!(recovered[0].1, LighterMarketStatus::Settled);
    assert_eq!(client.market_registry().instrument_id(4332), None);

    let queries = seen_queries.lock().await;
    assert_eq!(
        queries[0].get("market_ids").map(String::as_str),
        Some("4331")
    );
    assert_eq!(queries[0].get("active"), None);
}

#[tokio::test]
async fn test_request_events_chunks_market_ids_above_fifty() {
    let seen_chunks = Arc::new(tokio::sync::Mutex::new(Vec::<usize>::new()));
    let chunks_handler = Arc::clone(&seen_chunks);
    let router = Router::new().route(
        "/api/v1/events",
        get(move |Query(params): Query<HashMap<String, String>>| {
            let chunks_handler = Arc::clone(&chunks_handler);

            async move {
                let count = params
                    .get("market_ids")
                    .map_or(0, |ids| ids.split(',').count());
                chunks_handler.lock().await.push(count);
                let body = serde_json::json!({
                    "code": 200,
                    "next_cursor": 0,
                    "events": [],
                });
                (StatusCode::OK, body.to_string()).into_response()
            }
        }),
    );

    let base_url = spawn_server(router).await;
    let client =
        LighterHttpClient::new(LighterEnvironment::Testnet, Some(base_url), 10, None).unwrap();

    let market_ids: Vec<i64> = (1..=65).collect();

    let events = client
        .request_events(&LighterEventsQuery {
            market_ids,
            event_kind: Some(LighterEventKind::OneOff),
            ..Default::default()
        })
        .await
        .unwrap();

    assert!(events.is_empty());
    assert_eq!(*seen_chunks.lock().await, vec![LIGHTER_EVENTS_MAX_IDS, 15]);
}

#[tokio::test]
async fn test_request_events_validates_inputs_chunks_event_ids_and_stops_on_repeated_cursor() {
    let fixture: serde_json::Value = serde_json::from_str(HTTP_BINARY_OPTION_EVENTS).unwrap();
    let event0 = fixture["events"][0].clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let seen_event_chunks = Arc::new(tokio::sync::Mutex::new(Vec::<usize>::new()));

    let calls_handler = Arc::clone(&calls);
    let chunks_handler = Arc::clone(&seen_event_chunks);

    let router = Router::new().route(
        "/api/v1/events",
        get(move |Query(params): Query<HashMap<String, String>>| {
            let calls_handler = Arc::clone(&calls_handler);
            let chunks_handler = Arc::clone(&chunks_handler);
            let event0 = event0.clone();

            async move {
                calls_handler.fetch_add(1, Ordering::SeqCst);

                if let Some(ids) = params.get("event_ids") {
                    chunks_handler.lock().await.push(ids.split(',').count());
                    let body = serde_json::json!({"code": 200, "next_cursor": 0, "events": []});
                    return (StatusCode::OK, body.to_string()).into_response();
                }

                // Always repeat cursor 92 to verify repeated-cursor guard halts pagination.
                let body = serde_json::json!({
                    "code": 200,
                    "next_cursor": 92,
                    "events": [event0],
                });
                (StatusCode::OK, body.to_string()).into_response()
            }
        }),
    );

    let base_url = spawn_server(router).await;
    let client =
        LighterHttpClient::new(LighterEnvironment::Testnet, Some(base_url), 10, None).unwrap();

    // Mutually exclusive event_ids and market_ids rejected without any HTTP call.
    let err = client
        .request_events(&LighterEventsQuery {
            event_ids: vec![92],
            market_ids: vec![4331],
            ..Default::default()
        })
        .await
        .unwrap_err();

    assert!(err.to_string().contains("mutually exclusive"));

    // Non-positive market_id rejected without any HTTP call.
    let recovery_err = client
        .request_binary_option_instruments_by_market_ids(&[0])
        .await
        .unwrap_err();
    assert!(recovery_err.to_string().contains("must be positive"));
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // Chunks event_ids above 50 into [50, 15].
    let event_ids: Vec<i64> = (1..=65).collect();

    let chunked = client
        .request_events(&LighterEventsQuery {
            event_ids,
            ..Default::default()
        })
        .await
        .unwrap();

    assert!(chunked.is_empty());
    assert_eq!(
        *seen_event_chunks.lock().await,
        vec![LIGHTER_EVENTS_MAX_IDS, 15]
    );

    // Repeated cursor stops after 2 requests and deduplicates returned events.
    calls.store(0, Ordering::SeqCst);
    let events = client
        .request_events(&LighterEventsQuery::default())
        .await
        .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].event_id, 92);
}
