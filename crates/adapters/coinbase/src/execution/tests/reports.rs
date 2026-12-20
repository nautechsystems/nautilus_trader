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

use std::{cell::RefCell, error::Error as _, rc::Rc, sync::Arc};

use ahash::AHashMap;
use axum::http::{StatusCode, Uri};
use nautilus_common::{
    cache::Cache,
    clients::ExecutionClient,
    messages::execution::{
        GenerateFillReportsBuilder, GenerateOrderStatusReportBuilder,
        GenerateOrderStatusReportsBuilder, GeneratePositionStatusReportsBuilder,
    },
};
use nautilus_core::{DurationNanos, UnixNanos};
use nautilus_live::ExecutionClientCore;
use nautilus_model::{
    enums::{AccountType, LiquiditySide, OmsType, OrderSide, OrderStatus, PositionSide},
    identifiers::{AccountId, ClientId, ClientOrderId, InstrumentId, TraderId, VenueOrderId},
    types::{Money, Price, Quantity},
};
use parking_lot::Mutex;
use rstest::rstest;
use serde_json::{Value, json};
use tokio::task::JoinHandle;

use crate::{
    CoinbaseExecutionClient, CoinbaseExecutionClientConfig,
    common::{
        consts::{COINBASE_VENUE, REST_API_PATH},
        testing::load_test_fixture,
    },
    http::{
        error::Error as CoinbaseHttpError,
        parse::{CoinbaseFillCommissionError, parse_instrument, parse_rfc3339_timestamp},
        query::FillListQuery,
    },
};

const CASH_PRODUCT: &str = "BTC-USD";
const CFM_PRODUCT: &str = "BIP-20DEC30-CDE";
const UNSUPPORTED_PRODUCT: &str = "STOCKS-20DEC30-CDE";
const ORDER_ID: &str = "venue-order-1";
const CLIENT_ORDER_ID: &str = "client-order-1";

struct ReportsVenue {
    client: CoinbaseExecutionClient,
    requests: Arc<Mutex<Vec<String>>>,
    server: JoinHandle<()>,
}

impl ReportsVenue {
    async fn new<const N: usize>(account_type: AccountType, responses: [(&str, Value); N]) -> Self {
        let responses: AHashMap<_, _> = responses
            .into_iter()
            .map(|(path, body)| (path.to_string(), body))
            .collect();
        let requests = Arc::new(Mutex::new(Vec::new()));

        let router = axum::Router::new().fallback(axum::routing::get({
            let requests = requests.clone();
            move |uri: Uri| {
                let path_and_query = uri.path_and_query().unwrap().as_str();
                let request = path_and_query.strip_prefix(REST_API_PATH).unwrap();
                requests.lock().push(request.to_string());
                let path = uri.path().strip_prefix(REST_API_PATH).unwrap();
                let response = responses
                    .get(request)
                    .or_else(|| responses.get(path))
                    .cloned();

                async move {
                    response.map_or_else(
                        || (StatusCode::NOT_FOUND, axum::Json(Value::Null)),
                        |body| (StatusCode::OK, axum::Json(body)),
                    )
                }
            }
        }));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let rng = aws_lc_rs::rand::SystemRandom::new();
        let key = aws_lc_rs::signature::EcdsaKeyPair::generate_pkcs8(
            &aws_lc_rs::signature::ECDSA_P256_SHA256_FIXED_SIGNING,
            &rng,
        )
        .unwrap();
        let pem = pem::encode(&pem::Pem::new("PRIVATE KEY", key.as_ref().to_vec()));

        let config = CoinbaseExecutionClientConfig {
            api_key: Some("test-key".into()),
            api_secret: Some(pem.into()),
            base_url_rest: Some(format!("http://{addr}")),
            max_retries: 0,
            account_type,
            ..Default::default()
        };

        let core = ExecutionClientCore::new(
            TraderId::from("TRADER-001"),
            ClientId::from("COINBASE-TEST"),
            *COINBASE_VENUE,
            OmsType::Netting,
            config.account_id,
            account_type,
            None,
            Rc::new(RefCell::new(Cache::default())),
        );

        let client = CoinbaseExecutionClient::new(core, config).unwrap();

        Self {
            client,
            requests,
            server,
        }
    }

    fn load_spot(&mut self) {
        let product = serde_json::from_str(&load_test_fixture("http_product.json")).unwrap();
        self.client
            .on_instrument(parse_instrument(&product, UnixNanos::default()).unwrap());
    }
}

impl Drop for ReportsVenue {
    fn drop(&mut self) {
        self.server.abort();
    }
}

#[rstest]
#[case::cash_drops_future(AccountType::Cash, CFM_PRODUCT, "FUTURE", "OPEN", false)]
#[case::margin_drops_spot(AccountType::Margin, CASH_PRODUCT, "SPOT", "OPEN", false)]
#[case::cash_missing_open(AccountType::Cash, CASH_PRODUCT, "SPOT", "OPEN", true)]
#[case::margin_missing_queued(AccountType::Margin, CFM_PRODUCT, "FUTURE", "QUEUED", true)]
#[case::cash_missing_closed(AccountType::Cash, CASH_PRODUCT, "SPOT", "FILLED", true)]
#[tokio::test]
async fn test_targeted_order_report_scope(
    #[case] account_type: AccountType,
    #[case] product_id: &str,
    #[case] product_type: &str,
    #[case] status: &str,
    #[case] error: bool,
) {
    let venue = ReportsVenue::new(
        account_type,
        [(
            "/orders/historical/venue-order-1",
            json!({"order": order(product_id, product_type, status, ORDER_ID)}),
        )],
    )
    .await;

    let cmd = GenerateOrderStatusReportBuilder::default()
        .venue_order_id(Some(VenueOrderId::from(ORDER_ID)))
        .ts_init(UnixNanos::default())
        .build()
        .unwrap();

    let result = venue.client.generate_order_status_report(&cmd).await;

    if error {
        assert_eq!(
            result.unwrap_err().to_string(),
            format!("Coinbase order instrument {product_id} is not loaded")
        );
    } else {
        assert_eq!(result.unwrap(), None);
    }

    assert_eq!(*venue.requests.lock(), ["/orders/historical/venue-order-1"]);
}

#[rstest]
#[case::not_found("/orders/historical/unrelated", false)]
#[case::malformed("/orders/historical/venue-order-1", true)]
#[tokio::test]
async fn test_targeted_order_report_distinguishes_absence_from_failure(
    #[case] path: &str,
    #[case] error: bool,
) {
    let venue = ReportsVenue::new(AccountType::Cash, [(path, json!({}))]).await;
    let cmd = GenerateOrderStatusReportBuilder::default()
        .venue_order_id(Some(VenueOrderId::from(ORDER_ID)))
        .ts_init(UnixNanos::default())
        .build()
        .unwrap();

    let result = venue.client.generate_order_status_report(&cmd).await;

    if error {
        assert_eq!(result.unwrap_err().to_string(), "missing field `order`");
    } else {
        assert_eq!(result.unwrap(), None);
    }

    assert_eq!(*venue.requests.lock(), ["/orders/historical/venue-order-1"]);
}

#[rstest]
#[tokio::test]
async fn test_report_requests_preserve_venue_error_details() {
    let path = "/orders/historical/fills?order_ids=venue-order-1&product_types=SPOT";
    let fills: Value = serde_json::from_str(&load_test_fixture("http_fills.json")).unwrap();
    let mut fill = fills["fills"][0].clone();
    fill["order_id"] = json!(ORDER_ID);

    let mut venue = ReportsVenue::new(
        AccountType::Cash,
        [(path, json!({"fills": [fill], "cursor": "next"}))],
    )
    .await;

    venue.load_spot();
    let single_order = venue
        .client
        .http_client
        .request_order_status_report(
            venue.client.account_id(),
            None,
            Some(VenueOrderId::from(ORDER_ID)),
        )
        .await
        .unwrap_err();
    let orders = GenerateOrderStatusReportsBuilder::default()
        .open_only(true)
        .ts_init(UnixNanos::default())
        .build()
        .unwrap();
    let fills = GenerateFillReportsBuilder::default()
        .ts_init(UnixNanos::default())
        .build()
        .unwrap();
    let targeted_fills = GenerateFillReportsBuilder::default()
        .instrument_id(Some(instrument_id(CASH_PRODUCT)))
        .venue_order_id(Some(VenueOrderId::from(ORDER_ID)))
        .ts_init(UnixNanos::default())
        .build()
        .unwrap();

    let orders = venue.client.generate_order_status_reports(&orders).await;
    let fills = venue.client.generate_fill_reports(fills).await;
    let targeted_fills = venue.client.generate_fill_reports(targeted_fills).await;

    assert_eq!(
        single_order.to_string(),
        "Failed to fetch order: HTTP error 404: null"
    );
    assert!(matches!(
        single_order.downcast_ref::<CoinbaseHttpError>(),
        Some(CoinbaseHttpError::Http { status: 404, .. })
    ));
    assert_eq!(
        orders.unwrap_err().to_string(),
        "Failed to fetch orders: HTTP error 404: null"
    );
    assert_eq!(
        fills.unwrap_err().to_string(),
        "Failed to fetch fills: HTTP error 404: null"
    );
    assert_eq!(
        targeted_fills.unwrap_err().to_string(),
        "Failed to fetch fills: HTTP error 404: null"
    );
    assert_eq!(
        *venue.requests.lock(),
        [
            "/orders/historical/venue-order-1",
            "/orders/historical/batch?order_status=OPEN",
            "/orders/historical/fills?product_types=SPOT",
            path,
            "/orders/historical/fills?order_ids=venue-order-1&product_types=SPOT&cursor=next",
        ]
    );
}

#[rstest]
#[tokio::test]
async fn test_targeted_client_order_id_skips_sibling_before_selecting_report() {
    let mut venue = ReportsVenue::new(
        AccountType::Cash,
        [(
            "/orders/historical/batch",
            json!({"orders": [
                order(CFM_PRODUCT, "FUTURE", "OPEN", "sibling"),
                order(CASH_PRODUCT, "SPOT", "OPEN", ORDER_ID)
            ]}),
        )],
    )
    .await;

    venue.load_spot();
    let cmd = GenerateOrderStatusReportBuilder::default()
        .client_order_id(Some(ClientOrderId::from(CLIENT_ORDER_ID)))
        .ts_init(UnixNanos::default())
        .build()
        .unwrap();

    let report = venue
        .client
        .generate_order_status_report(&cmd)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(report.instrument_id, instrument_id(CASH_PRODUCT));
    assert_eq!(report.account_id, AccountId::from("COINBASE-001"));
    assert_eq!(report.venue_order_id, VenueOrderId::from(ORDER_ID));
    assert_eq!(
        report.client_order_id,
        Some(ClientOrderId::from(CLIENT_ORDER_ID))
    );
    assert_eq!(report.order_status, OrderStatus::Accepted);
    assert_eq!(*venue.requests.lock(), ["/orders/historical/batch"]);
}

#[rstest]
#[case::sibling(AccountType::Margin, instrument_id(CASH_PRODUCT))]
#[case::foreign(AccountType::Margin, InstrumentId::from("BIP-20DEC30-CDE.OTHER"))]
#[case::cash(AccountType::Cash, instrument_id(CFM_PRODUCT))]
#[tokio::test]
async fn test_report_target_outside_scope_is_skipped_before_request(
    #[case] account_type: AccountType,
    #[case] instrument: InstrumentId,
) {
    let venue = ReportsVenue::new(account_type, []).await;
    let ts_init = UnixNanos::default();
    let target = GenerateOrderStatusReportBuilder::default()
        .instrument_id(Some(instrument))
        .venue_order_id(Some(VenueOrderId::from(ORDER_ID)))
        .ts_init(ts_init)
        .build()
        .unwrap();
    let fills = GenerateFillReportsBuilder::default()
        .instrument_id(Some(instrument))
        .ts_init(ts_init)
        .build()
        .unwrap();
    let positions = GeneratePositionStatusReportsBuilder::default()
        .instrument_id(Some(instrument))
        .ts_init(ts_init)
        .build()
        .unwrap();

    let order = venue
        .client
        .generate_order_status_report(&target)
        .await
        .unwrap();
    let fills = venue.client.generate_fill_reports(fills).await.unwrap();
    let positions = venue
        .client
        .generate_position_status_reports(&positions)
        .await
        .unwrap();

    assert!(!venue.client.supports_order_status_query(instrument));
    assert_eq!(order, None);
    assert_eq!(fills, []);
    assert_eq!(positions, []);
    assert!(venue.requests.lock().is_empty());
}

#[rstest]
#[case::sibling(CFM_PRODUCT, "FUTURE", false)]
#[case::missing(CASH_PRODUCT, "SPOT", true)]
#[tokio::test]
async fn test_bulk_open_order_report_scope(
    #[case] product_id: &str,
    #[case] product_type: &str,
    #[case] error: bool,
) {
    let venue = ReportsVenue::new(
        AccountType::Cash,
        [(
            "/orders/historical/batch",
            json!({"orders": [
                order(product_id, product_type, "OPEN", ORDER_ID)
            ]}),
        )],
    )
    .await;

    let cmd = GenerateOrderStatusReportsBuilder::default()
        .open_only(true)
        .ts_init(UnixNanos::default())
        .build()
        .unwrap();

    let result = venue.client.generate_order_status_reports(&cmd).await;

    if error {
        assert_eq!(
            result.unwrap_err().to_string(),
            "Coinbase order instrument BTC-USD is not loaded"
        );
    } else {
        assert_eq!(result.unwrap(), []);
    }

    assert_eq!(
        *venue.requests.lock(),
        ["/orders/historical/batch?order_status=OPEN"]
    );
}

#[rstest]
#[case::targeted(Some(instrument_id(CFM_PRODUCT)), "/cfm/positions/BIP-20DEC30-CDE")]
#[case::bulk(None, "/cfm/positions")]
#[tokio::test]
async fn test_position_report_missing_instrument_errors(
    #[case] target: Option<InstrumentId>,
    #[case] path: &str,
) {
    let position = position(CFM_PRODUCT);

    let response = if target.is_some() {
        json!({"position": position})
    } else {
        json!({"positions": [position]})
    };

    let venue = ReportsVenue::new(AccountType::Margin, [(path, response)]).await;
    let cmd = GeneratePositionStatusReportsBuilder::default()
        .instrument_id(target)
        .ts_init(UnixNanos::default())
        .build()
        .unwrap();

    let result = venue.client.generate_position_status_reports(&cmd).await;

    assert_eq!(
        result.unwrap_err().to_string(),
        "Coinbase position instrument BIP-20DEC30-CDE is not loaded"
    );
    assert_eq!(*venue.requests.lock(), [path]);
}

#[rstest]
#[tokio::test]
async fn test_margin_bootstrap_excludes_only_known_unsupported_futures() {
    let mut catalog: Value =
        serde_json::from_str(&load_test_fixture("http_products_future.json")).unwrap();
    let products = catalog["products"].as_array_mut().unwrap();
    let mut updated_product = products[0].clone();
    updated_product["product_id"] = json!(UNSUPPORTED_PRODUCT);
    let mut unsupported = updated_product.clone();
    unsupported["future_product_details"]["non_crypto"] = json!(true);
    products.push(unsupported);
    let mut invalid = products[1].clone();
    invalid["product_id"] = json!("INVALID-20DEC30-CDE");
    invalid["future_product_details"]["contract_expiry"] = json!("");
    products.push(invalid);

    let mut venue = ReportsVenue::new(
        AccountType::Margin,
        [
            ("/market/products?product_type=FUTURE", catalog),
            (
                "/orders/historical/batch",
                json!({"orders": [
                    order(UNSUPPORTED_PRODUCT, "FUTURE", "OPEN", "unsupported"),
                    order("INVALID-20DEC30-CDE", "FUTURE", "OPEN", ORDER_ID)
                ]}),
            ),
            (
                "/cfm/positions",
                json!({"positions": [
                    position(UNSUPPORTED_PRODUCT),
                    position(CFM_PRODUCT)
                ]}),
            ),
        ],
    )
    .await;

    venue.client.load_instruments().await.unwrap();
    let updated = serde_json::from_value(updated_product).unwrap();
    venue
        .client
        .on_instrument(parse_instrument(&updated, UnixNanos::default()).unwrap());
    let positions_cmd = GeneratePositionStatusReportsBuilder::default()
        .ts_init(UnixNanos::default())
        .build()
        .unwrap();
    let orders_cmd = GenerateOrderStatusReportsBuilder::default()
        .open_only(true)
        .ts_init(UnixNanos::default())
        .build()
        .unwrap();

    let positions = venue
        .client
        .generate_position_status_reports(&positions_cmd)
        .await
        .unwrap();
    let orders = venue
        .client
        .generate_order_status_reports(&orders_cmd)
        .await;

    assert!(
        !venue
            .client
            .provides_bulk_position_coverage(instrument_id(UNSUPPORTED_PRODUCT))
    );
    assert!(
        venue
            .client
            .provides_bulk_position_coverage(instrument_id(CFM_PRODUCT))
    );
    assert!(
        !venue
            .client
            .supports_order_status_query(instrument_id(UNSUPPORTED_PRODUCT))
    );
    assert!(
        venue
            .client
            .supports_order_status_query(instrument_id("INVALID-20DEC30-CDE"))
    );
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].instrument_id, instrument_id(CFM_PRODUCT));
    assert_eq!(positions[0].account_id, AccountId::from("COINBASE-001"));
    assert_eq!(positions[0].position_side, PositionSide::Short);
    assert_eq!(positions[0].quantity, Quantity::from(3));
    assert_eq!(
        orders.unwrap_err().to_string(),
        "Coinbase order instrument INVALID-20DEC30-CDE is not loaded"
    );
    assert_eq!(
        *venue.requests.lock(),
        [
            "/market/products?product_type=FUTURE",
            "/cfm/positions",
            "/orders/historical/batch?order_status=OPEN",
        ]
    );
}

#[rstest]
#[case::closed_order("ETH-USD", CASH_PRODUCT)]
#[case::historical_fill(CASH_PRODUCT, "ETH-USD")]
#[tokio::test]
async fn test_bounded_mass_status_carries_historical_incompleteness(
    #[case] historical_order_product: &str,
    #[case] historical_fill_product: &str,
) {
    let mut fills: Value = serde_json::from_str(&load_test_fixture("http_fills.json")).unwrap();
    fills["fills"][1]["product_id"] = json!(historical_fill_product);

    let mut venue = ReportsVenue::new(
        AccountType::Cash,
        [
            (
                "/orders/historical/batch",
                json!({"orders": [
                    order(CASH_PRODUCT, "SPOT", "OPEN", ORDER_ID),
                    order(historical_order_product, "SPOT", "FILLED", "historical"),
                ]}),
            ),
            ("/orders/historical/fills", fills),
        ],
    )
    .await;

    venue.load_spot();

    let status = venue
        .client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();

    assert!(!status.reports_complete());
    assert_eq!(
        status.lookback_start(),
        Some(status.ts_init.saturating_sub(DurationNanos::from_mins(60)))
    );
    let mut order_ids = vec![VenueOrderId::from(ORDER_ID)];
    if historical_order_product == CASH_PRODUCT {
        order_ids.push(VenueOrderId::from("historical"));
    }

    let mut trade_ids = vec!["1111-11111-111111".to_owned()];
    if historical_fill_product == CASH_PRODUCT {
        trade_ids.push("1111-11111-111112".to_owned());
    }

    let reported_trades = status
        .fill_reports()
        .values()
        .flatten()
        .map(|fill| fill.trade_id.to_string())
        .collect::<Vec<_>>();
    assert_eq!(
        status.order_reports().into_keys().collect::<Vec<_>>(),
        order_ids
    );
    assert_eq!(reported_trades, trade_ids);
    let requests = venue.requests.lock();
    assert_eq!(requests.len(), 2);
    assert!(
        requests
            .iter()
            .any(|request| request.starts_with("/orders/historical/batch?start_date="))
    );
    assert!(requests.iter().any(|request| {
        request.starts_with("/orders/historical/fills?product_types=SPOT&start_sequence_timestamp=")
    }));
}

#[rstest]
#[tokio::test]
async fn test_fill_scope_repeats_on_every_page() {
    let fills: Value = serde_json::from_str(&load_test_fixture("http_fills.json")).unwrap();
    let mut sibling = fills["fills"][1].clone();
    sibling["product_id"] = json!(CFM_PRODUCT);

    let mut venue = ReportsVenue::new(
        AccountType::Cash,
        [
            (
                "/orders/historical/fills?product_types=SPOT",
                json!({
                    "fills": [sibling],
                    "cursor": "next"
                }),
            ),
            (
                "/orders/historical/fills?product_types=SPOT&cursor=next",
                json!({
                    "fills": [fills["fills"][0]],
                    "cursor": ""
                }),
            ),
        ],
    )
    .await;

    venue.load_spot();
    let cmd = GenerateFillReportsBuilder::default()
        .ts_init(UnixNanos::default())
        .build()
        .unwrap();

    let (reports, complete) = venue.client.collect_fill_reports(&cmd, None).await.unwrap();

    assert!(complete);
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].instrument_id, instrument_id(CASH_PRODUCT));
    assert_eq!(reports[0].last_qty, Quantity::from("0.005"));
    assert_eq!(
        *venue.requests.lock(),
        [
            "/orders/historical/fills?product_types=SPOT",
            "/orders/historical/fills?product_types=SPOT&cursor=next",
        ]
    );
}

#[rstest]
#[case::missing_instrument(false, Some("2024-01-15T10:30:00Z"), true)]
#[case::malformed_fill(true, Some("not-a-timestamp"), true)]
#[case::empty(false, None, false)]
#[tokio::test]
async fn test_targeted_fill_reports_distinguish_incomplete_from_empty(
    #[case] instrument_loaded: bool,
    #[case] trade_time: Option<&str>,
    #[case] incomplete: bool,
    #[values(false, true)] by_order: bool,
) {
    let rows = trade_time.map_or_else(Vec::new, |trade_time| {
        let fills: Value = serde_json::from_str(&load_test_fixture("http_fills.json")).unwrap();
        let mut fill = fills["fills"][0].clone();
        fill["order_id"] = json!(ORDER_ID);
        fill["trade_time"] = json!(trade_time);
        vec![fill]
    });

    let path = if by_order {
        "/orders/historical/fills?order_ids=venue-order-1&product_types=SPOT"
    } else {
        "/orders/historical/fills?product_ids=BTC-USD&product_types=SPOT"
    };

    let mut venue = ReportsVenue::new(AccountType::Cash, [(path, json!({"fills": rows}))]).await;
    if instrument_loaded {
        venue.load_spot();
    }

    let command = GenerateFillReportsBuilder::default()
        .instrument_id((!by_order).then(|| instrument_id(CASH_PRODUCT)))
        .venue_order_id(by_order.then(|| VenueOrderId::from(ORDER_ID)))
        .ts_init(UnixNanos::default())
        .build()
        .unwrap();
    let expected = format!("Coinbase targeted fill reports are incomplete: {command}");

    let reports = venue.client.generate_fill_reports(command).await;

    if incomplete {
        assert_eq!(reports.unwrap_err().to_string(), expected);
    } else {
        assert_eq!(reports.unwrap(), []);
    }

    assert_eq!(*venue.requests.lock(), [path]);
}

#[rstest]
#[tokio::test]
async fn test_fill_reports_by_order_and_product(#[values(false, true)] matching_fill: bool) {
    let fills: Value = serde_json::from_str(&load_test_fixture("http_fills.json")).unwrap();
    let mut matched = fills["fills"][0].clone();
    matched["order_id"] = json!(ORDER_ID);
    let mut other_product = fills["fills"][1].clone();
    other_product["order_id"] = json!(ORDER_ID);
    let other_order = &fills["fills"][0];
    let next_fills: Vec<_> = matching_fill.then_some(matched).into_iter().collect();
    let path = concat!(
        "/orders/historical/fills?order_ids=venue-order-1&product_types=SPOT",
        "&start_sequence_timestamp=2024-01-15T10%3A20%3A00%2B00%3A00",
        "&end_sequence_timestamp=2024-01-15T10%3A40%3A00%2B00%3A00",
    );
    let next = format!("{path}&cursor=next%2Bpage");

    let mut venue = ReportsVenue::new(
        AccountType::Cash,
        [
            (
                path,
                json!({"fills": [other_order, other_product], "cursor": "next+page"}),
            ),
            (next.as_str(), json!({"fills": next_fills})),
        ],
    )
    .await;

    venue.load_spot();
    let start = parse_rfc3339_timestamp("2024-01-15T10:20:00Z").unwrap();
    let end = parse_rfc3339_timestamp("2024-01-15T10:40:00Z").unwrap();
    let command = GenerateFillReportsBuilder::default()
        .instrument_id(Some(instrument_id(CASH_PRODUCT)))
        .venue_order_id(Some(VenueOrderId::from(ORDER_ID)))
        .start(Some(start))
        .end(Some(end))
        .ts_init(UnixNanos::default())
        .build()
        .unwrap();

    let reports = venue.client.generate_fill_reports(command).await;

    assert_eq!(*venue.requests.lock(), [path, next.as_str()]);
    let reports = reports.unwrap();
    assert_eq!(reports.len(), usize::from(matching_fill));

    if let Some(report) = reports.first() {
        assert_eq!(report.account_id, venue.client.account_id());
        assert_eq!(report.instrument_id, instrument_id(CASH_PRODUCT));
        assert_eq!(report.venue_order_id, VenueOrderId::from(ORDER_ID));
        assert_eq!(report.trade_id.as_str(), "1111-11111-111111");
        assert_eq!(report.order_side, OrderSide::Buy);
        assert_eq!(report.last_qty, Quantity::from("0.005"));
        assert_eq!(report.last_px, Price::from("45123.45"));
        assert_eq!(report.commission, Money::from("1.14 USD"));
        assert_eq!(report.liquidity_side, LiquiditySide::Maker);
        assert_eq!(
            report.ts_event,
            parse_rfc3339_timestamp("2024-01-15T10:30:00Z").unwrap()
        );
    }
}

#[rstest]
#[tokio::test]
async fn test_fill_limit_counts_only_matching_rows() {
    let fills: Value = serde_json::from_str(&load_test_fixture("http_fills.json")).unwrap();
    let mut matched = fills["fills"][0].clone();
    matched["order_id"] = json!(ORDER_ID);
    let path = "/orders/historical/fills?order_ids=venue-order-1&limit=1";
    let next = format!("{path}&cursor=next");

    let venue = ReportsVenue::new(
        AccountType::Cash,
        [
            (
                path,
                json!({"fills": [&fills["fills"][1]], "cursor": "next"}),
            ),
            (
                next.as_str(),
                json!({"fills": [matched], "cursor": "unused"}),
            ),
        ],
    )
    .await;

    let query = FillListQuery {
        product_id: Some(CASH_PRODUCT.to_owned()),
        venue_order_id: Some(ORDER_ID.to_owned()),
        limit: Some(1),
        ..Default::default()
    };

    let fills = venue
        .client
        .http_client
        .inner
        .fetch_all_fills(&query)
        .await
        .unwrap();

    assert_eq!(*venue.requests.lock(), [path, next.as_str()]);
    assert_eq!(fills.len(), 1);
    assert_eq!(fills[0].trade_id, "1111-11111-111111");
}

#[rstest]
#[tokio::test]
async fn test_unscoped_fill_reports_keep_loaded_history_after_a_miss() {
    let fills: Value = serde_json::from_str(&load_test_fixture("http_fills.json")).unwrap();
    let path = "/orders/historical/fills?product_types=SPOT";
    let mut venue = ReportsVenue::new(AccountType::Cash, [(path, fills)]).await;
    venue.load_spot();
    let command = GenerateFillReportsBuilder::default()
        .ts_init(UnixNanos::default())
        .build()
        .unwrap();

    let reports = venue.client.generate_fill_reports(command).await.unwrap();

    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].instrument_id, instrument_id(CASH_PRODUCT));
    assert_eq!(reports[0].trade_id.as_str(), "1111-11111-111111");
    assert_eq!(*venue.requests.lock(), [path]);
}

#[rstest]
#[tokio::test]
async fn test_fill_commission_failure_rejects_direct_and_mass_reports() {
    let fills: Value = serde_json::from_str(&load_test_fixture("http_fills.json")).unwrap();
    let mut fill = fills["fills"][0].clone();
    fill["commission"] = json!("9999999999999999999999999999");

    let mut venue = ReportsVenue::new(
        AccountType::Cash,
        [
            ("/orders/historical/batch", json!({"orders": []})),
            (
                "/orders/historical/fills",
                json!({"fills": [fill], "cursor": ""}),
            ),
        ],
    )
    .await;

    venue.load_spot();
    let cmd = GenerateFillReportsBuilder::default()
        .ts_init(UnixNanos::default())
        .build()
        .unwrap();

    let fills = venue.client.generate_fill_reports(cmd).await;
    let status = venue.client.generate_mass_status(Some(60)).await;
    for error in [fills.unwrap_err(), status.unwrap_err()] {
        let cause = error.downcast_ref::<CoinbaseFillCommissionError>().unwrap();
        let detail = cause.source().unwrap();
        assert_eq!(
            error.to_string(),
            format!(
                "Failed to report Coinbase fill 1111-11111-111111 for BTC-USD: {cause}: {detail}"
            )
        );
    }
}

#[rstest]
#[tokio::test]
async fn test_startup_mass_status_excludes_unloaded_instruments_outside_configured_ids() {
    let excluded = "EXCLUDED-20DEC30-CDE";
    let mut fills: Value = serde_json::from_str(&load_test_fixture("http_fills.json")).unwrap();
    fills["fills"][0]["product_id"] = json!(CFM_PRODUCT);
    fills["fills"][0]["size"] = json!("3");
    fills["fills"][1]["product_id"] = json!(excluded);

    let mut venue = ReportsVenue::new(
        AccountType::Margin,
        [
            (
                "/orders/historical/batch",
                json!({"orders": [
                    order(excluded, "FUTURE", "OPEN", "excluded-order"),
                    order(CFM_PRODUCT, "FUTURE", "OPEN", ORDER_ID)
                ]}),
            ),
            ("/orders/historical/fills?product_types=FUTURE", fills),
            (
                "/cfm/positions",
                json!({"positions": [position(excluded), position(CFM_PRODUCT)]}),
            ),
        ],
    )
    .await;

    let products: Value =
        serde_json::from_str(&load_test_fixture("http_products_future.json")).unwrap();
    let product = serde_json::from_value(products["products"][0].clone()).unwrap();
    venue
        .client
        .on_instrument(parse_instrument(&product, UnixNanos::default()).unwrap());
    let included = instrument_id(CFM_PRODUCT);

    let status = venue
        .client
        .generate_startup_mass_status(None, &[included])
        .await
        .unwrap()
        .unwrap();

    assert!(status.reports_complete());
    assert_eq!(
        status.order_reports().into_keys().collect::<Vec<_>>(),
        [VenueOrderId::from(ORDER_ID)]
    );
    let fills = status.fill_reports();
    let filled_instruments = fills
        .values()
        .flatten()
        .map(|fill| fill.instrument_id)
        .collect::<Vec<_>>();
    assert_eq!(filled_instruments, [included]);
    assert_eq!(
        status.position_reports().into_keys().collect::<Vec<_>>(),
        [included]
    );
    let mut requests = venue.requests.lock().clone();
    requests.sort();
    assert_eq!(
        requests,
        [
            "/cfm/positions",
            "/orders/historical/batch",
            "/orders/historical/fills?product_types=FUTURE",
        ]
    );
}

fn order(product_id: &str, product_type: &str, status: &str, order_id: &str) -> Value {
    let envelope: Value = serde_json::from_str(&load_test_fixture("http_order.json")).unwrap();
    let mut order = envelope["order"].clone();
    order["product_id"] = json!(product_id);
    order["product_type"] = json!(product_type);
    order["status"] = json!(status);
    order["order_id"] = json!(order_id);
    order["client_order_id"] = json!(CLIENT_ORDER_ID);
    order
}

fn position(product_id: &str) -> Value {
    let envelope: Value =
        serde_json::from_str(&load_test_fixture("http_cfm_position.json")).unwrap();
    let mut position = envelope["position"].clone();
    position["product_id"] = json!(product_id);
    position
}

fn instrument_id(product_id: &str) -> InstrumentId {
    InstrumentId::from(format!("{product_id}.COINBASE"))
}
