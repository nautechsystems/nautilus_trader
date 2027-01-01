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

use std::{cell::RefCell, error::Error as _, rc::Rc, sync::Arc, time::Duration};

use ahash::AHashMap;
use axum::http::{StatusCode, Uri};
use jiff::tz::Offset;
use nautilus_common::{
    cache::Cache,
    clients::ExecutionClient,
    messages::execution::{
        GenerateFillReportsBuilder, GenerateOrderStatusReportBuilder,
        GenerateOrderStatusReportsBuilder, GeneratePositionStatusReportsBuilder,
    },
};
use nautilus_core::{DurationNanos, UnixNanos, time::get_atomic_clock_realtime};
use nautilus_live::ExecutionClientCore;
use nautilus_model::{
    enums::{
        AccountType, LiquiditySide, OmsType, OrderSide, OrderStatus, OrderType, PositionSide,
        TimeInForce,
    },
    identifiers::{
        AccountId, ClientId, ClientOrderId, InstrumentId, TradeId, TraderId, VenueOrderId,
    },
    reports::{FillReport, OrderStatusReport},
    types::{Money, Price, Quantity},
};
use parking_lot::Mutex;
use rstest::rstest;
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use tokio::task::JoinHandle;
use url::form_urlencoded;

use crate::{
    CoinbaseExecutionClient, CoinbaseExecutionClientConfig,
    common::{
        consts::{COINBASE_VENUE, REST_API_PATH},
        testing::load_test_fixture,
    },
    http::{
        error::{Error as CoinbaseHttpError, FillPageError},
        parse::{CoinbaseFillCommissionError, parse_instrument, parse_rfc3339_timestamp},
        query::{FillListQuery, OrderListQuery},
    },
};

pub(super) const CASH_PRODUCT: &str = "BTC-USD";
pub(super) const CFM_PRODUCT: &str = "BIP-20DEC30-CDE";
const UNSUPPORTED_PRODUCT: &str = "STOCKS-20DEC30-CDE";
pub(super) const ORDER_ID: &str = "venue-order-1";
const CLIENT_ORDER_ID: &str = "client-order-1";
const ACTIVE_ORDER_PATHS: [&str; 5] = [
    "/orders/historical/batch?order_status=OPEN",
    "/orders/historical/batch?order_status=PENDING",
    "/orders/historical/batch?order_status=QUEUED",
    "/orders/historical/batch?order_status=CANCEL_QUEUED",
    "/orders/historical/batch?order_status=EDIT_QUEUED",
];

pub(super) struct ReportsVenue {
    pub(super) client: CoinbaseExecutionClient,
    responses: Arc<Mutex<AHashMap<String, Value>>>,
    pub(super) requests: Arc<Mutex<Vec<String>>>,
    server: JoinHandle<()>,
}

impl ReportsVenue {
    pub(super) async fn new<'a>(
        account_type: AccountType,
        responses: impl IntoIterator<Item = (&'a str, Value)>,
    ) -> Self {
        let responses: AHashMap<_, _> = responses
            .into_iter()
            .map(|(path, body)| (path.to_string(), body))
            .collect();
        let responses = Arc::new(Mutex::new(responses));
        let requests = Arc::new(Mutex::new(Vec::new()));

        let router = axum::Router::new().fallback(axum::routing::get({
            let responses = responses.clone();
            let requests = requests.clone();
            move |uri: Uri| {
                let path_and_query = uri.path_and_query().unwrap().as_str();
                let request = path_and_query.strip_prefix(REST_API_PATH).unwrap();
                requests.lock().push(request.to_string());
                let path = uri.path().strip_prefix(REST_API_PATH).unwrap();
                let responses = responses.lock();
                let response = responses
                    .get(request)
                    .or_else(|| responses.get(path))
                    .cloned();

                async move {
                    response.map_or((StatusCode::NOT_FOUND, axum::Json(Value::Null)), |body| {
                        (StatusCode::OK, axum::Json(body))
                    })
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
            responses,
            requests,
            server,
        }
    }

    pub(super) fn load_spot(&mut self) {
        let product = serde_json::from_str(&load_test_fixture("http_product.json")).unwrap();
        self.client
            .on_instrument(parse_instrument(&product, UnixNanos::default()).unwrap());
    }

    pub(super) fn load_future(&mut self) {
        let products: Value =
            serde_json::from_str(&load_test_fixture("http_products_future.json")).unwrap();
        let product = serde_json::from_value(products["products"][0].clone()).unwrap();
        self.client
            .on_instrument(parse_instrument(&product, UnixNanos::default()).unwrap());
    }

    fn load_eth_spot(&mut self) {
        let mut product: Value =
            serde_json::from_str(&load_test_fixture("http_product.json")).unwrap();
        product["product_id"] = json!("ETH-USD");
        product["base_currency_id"] = json!("ETH");
        let product = serde_json::from_value(product).unwrap();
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
#[case::not_found(None, None)]
#[case::malformed(Some(json!({})), Some("missing field `order`"))]
#[case::wrong_id(
    Some(json!({"order": order(CASH_PRODUCT, "SPOT", "OPEN", "different-order")})),
    Some("Coinbase Get Order response venue order ID mismatch for venue-order-1: returned different-order")
)]
#[tokio::test]
async fn test_targeted_order_report_distinguishes_absence_from_failure(
    #[case] response: Option<Value>,
    #[case] expected_error: Option<&str>,
) {
    let path = "/orders/historical/venue-order-1";
    let venue = ReportsVenue::new(AccountType::Cash, response.map(|body| (path, body))).await;
    let cmd = GenerateOrderStatusReportBuilder::default()
        .venue_order_id(Some(VenueOrderId::from(ORDER_ID)))
        .ts_init(UnixNanos::default())
        .build()
        .unwrap();

    let result = venue.client.generate_order_status_report(&cmd).await;

    if let Some(expected_error) = expected_error {
        assert_eq!(result.unwrap_err().to_string(), expected_error);
    } else {
        assert_eq!(result.unwrap(), None);
    }

    assert_eq!(*venue.requests.lock(), [path]);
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
        [(path, json!({"fills": [fill], "cursor": "next"}))]
            .into_iter()
            .chain(
                active_order_pages(json!({"orders": []}))
                    .into_iter()
                    .skip(1),
            ),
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
    let requests = venue.requests.lock();

    for expected in [
        "/orders/historical/venue-order-1",
        ACTIVE_ORDER_PATHS[0],
        "/orders/historical/fills?product_types=SPOT",
        path,
        "/orders/historical/fills?order_ids=venue-order-1&product_types=SPOT&cursor=next",
    ] {
        assert!(
            requests.iter().any(|request| request == expected),
            "{expected}"
        );
    }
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
#[tokio::test]
async fn test_sandbox_order_history_reports_every_row() {
    let page = serde_json::from_str(&load_test_fixture("http_orders_sandbox.json")).unwrap();
    let mut venue =
        ReportsVenue::new(AccountType::Cash, [("/orders/historical/batch", page)]).await;
    venue.load_spot();
    let account_id = venue.client.account_id();

    let reports = venue
        .client
        .http_client
        .request_order_status_reports(account_id, None, false, None, None, None)
        .await
        .unwrap();

    let expected = [
        (
            "spot_order_1",
            "aa934bbb-1261-4d9f-8556-f7273aa0f5b3",
            OrderSide::Sell,
            OrderStatus::Canceled,
            ("1.00000000", "0.00000000"),
            ("70000.44", None),
            ("2024-07-18T19:06:32.135980Z", "2024-07-18T19:06:32.135980Z"),
            Some("User requested cancel"),
        ),
        (
            "spot_order_2",
            "ff6e8dad-22c4-422d-bbf2-3c55b70e42d2",
            OrderSide::Sell,
            OrderStatus::Accepted,
            ("1.00000000", "0.00000000"),
            ("70000.44", None),
            ("2024-06-28T15:16:47.696748Z", "2024-06-28T15:16:47.696748Z"),
            None,
        ),
        (
            "originating_order",
            "c6981abf-a8b4-4209-b33f-2aa6ee8cd72f",
            OrderSide::Buy,
            OrderStatus::PartiallyFilled,
            ("0.05000000", "0.01000000"),
            ("99900.83", Some(dec!(99900.83))),
            ("2024-12-11T18:36:12.323813Z", "2024-12-11T18:36:14.410774Z"),
            None,
        ),
        (
            "attached_order",
            "3daff354-c513-4c9d-869e-6ebf223364f4",
            OrderSide::Sell,
            OrderStatus::Filled,
            ("0.05000000", "0.05000000"),
            ("99990.00", Some(dec!(99990))),
            ("2024-12-11T18:36:18.184309Z", "2024-12-11T18:36:23.430757Z"),
            None,
        ),
    ];

    assert_eq!(reports.len(), expected.len());

    for (report, row) in reports.into_iter().zip(expected) {
        let (client_order_id, venue_order_id, side, status, sizes, prices, times, reason) = row;
        let mut expected = OrderStatusReport::new(
            account_id,
            instrument_id(CASH_PRODUCT),
            Some(ClientOrderId::from(client_order_id)),
            VenueOrderId::from(venue_order_id),
            Some(side),
            OrderType::Limit,
            TimeInForce::Gtc,
            status,
            Quantity::from(sizes.0),
            Quantity::from(sizes.1),
            parse_rfc3339_timestamp(times.0).unwrap(),
            parse_rfc3339_timestamp(times.1).unwrap(),
            report.ts_init,
            Some(report.report_id),
        )
        .with_price(Price::from(prices.0));
        expected.avg_px = prices.1;
        expected.cancel_reason = reason.map(ToString::to_string);

        assert_eq!(report, expected);
    }
}

#[rstest]
#[tokio::test]
async fn test_sandbox_fill_history_reports_every_row() {
    let page = serde_json::from_str(&load_test_fixture("http_fills_sandbox.json")).unwrap();
    let mut venue =
        ReportsVenue::new(AccountType::Cash, [("/orders/historical/fills", page)]).await;
    venue.load_spot();
    let account_id = venue.client.account_id();

    let reports = venue
        .client
        .http_client
        .request_fill_reports(account_id, None, None, None, None, None)
        .await
        .unwrap();

    let expected = [
        (
            "37f17b89-cd9e-41eb-9187-2df6aa72f895",
            "d006d1e0-cf64-4cdf-8fe1-8441221cd96f",
            OrderSide::Sell,
            ("0.00137199", "70000.44", "0.38 USD"),
            LiquiditySide::Maker,
            "2024-06-27T20:32:06.568973Z",
        ),
        (
            "439e8aa4-47ab-48f6-bb44-33907960e92f",
            "0b639999-60d1-4b9c-bf2e-90b3b5f48dfd",
            OrderSide::Buy,
            ("1.00000000", "60000.44", "480.00 USD"),
            LiquiditySide::NoLiquiditySide,
            "2024-06-18T19:59:10.102220957Z",
        ),
        (
            "48c3142a-3601-40b0-bb42-ac88872fe40a",
            "2a013f5a-f8e1-4f73-b15b-336fcf4d88d6",
            OrderSide::Buy,
            ("1.00000000", "61000.44", "488.00 USD"),
            LiquiditySide::NoLiquiditySide,
            "2024-06-18T19:58:42.263681859Z",
        ),
    ];

    assert_eq!(reports.len(), expected.len());

    for (report, row) in reports.into_iter().zip(expected) {
        let (venue_order_id, trade_id, side, (qty, px, commission), liquidity_side, time) = row;

        let expected = FillReport::new(
            account_id,
            instrument_id(CASH_PRODUCT),
            VenueOrderId::from(venue_order_id),
            TradeId::from(trade_id),
            side,
            Quantity::from(qty),
            Price::from(px),
            Money::from(commission),
            liquidity_side,
            None,
            None,
            parse_rfc3339_timestamp(time).unwrap(),
            report.ts_init,
            Some(report.report_id),
        );

        assert_eq!(report, expected);
    }
}

#[rstest]
#[case::trigger_status("trigger_status")]
#[case::placement_source("order_placement_source")]
#[tokio::test]
async fn test_order_history_ignores_unrecognized_annotation(
    #[case] field: &str,
    #[values(AccountType::Cash, AccountType::Margin)] account_type: AccountType,
) {
    let (product_id, product_type) = match account_type {
        AccountType::Margin => (CFM_PRODUCT, "FUTURE"),
        _ => (CASH_PRODUCT, "SPOT"),
    };

    let supported = order(product_id, product_type, "OPEN", ORDER_ID);
    let sibling = order(product_id, product_type, "CANCELLED", "sibling");
    let mut unrecognized = supported.clone();
    unrecognized[field] = json!("NEW_VALUE");
    let mut pages = Vec::new();

    for row in [supported, unrecognized] {
        let page = json!({"orders": [row, sibling.clone()]});
        let mut venue = ReportsVenue::new(account_type, [("/orders/historical/batch", page)]).await;
        venue.load_spot();
        venue.load_future();
        let reports = venue
            .client
            .http_client
            .request_order_status_reports(venue.client.account_id(), None, false, None, None, None)
            .await
            .unwrap();
        pages.push(reports);
    }

    let mut expected = pages.remove(0);
    let reports = pages.remove(0);
    for (expected, report) in expected.iter_mut().zip(&reports) {
        expected.report_id = report.report_id;
        expected.ts_init = report.ts_init;
    }

    assert_eq!(expected.len(), 2);
    assert_eq!(reports, expected);
}

#[rstest]
#[tokio::test]
async fn test_order_history_isolates_invalid_order_ids(
    #[values(AccountType::Cash, AccountType::Margin)] account_type: AccountType,
) {
    let (product_id, product_type) = match account_type {
        AccountType::Margin => (CFM_PRODUCT, "FUTURE"),
        _ => (CASH_PRODUCT, "SPOT"),
    };

    let mut external = order(product_id, product_type, "OPEN", "external");
    external["client_order_id"] = json!("client-é");
    let page = json!({"orders": [
        order(product_id, product_type, "FILLED", ""),
        external,
        order(product_id, product_type, "OPEN", ORDER_ID),
    ]});
    let mut venue = ReportsVenue::new(account_type, [("/orders/historical/batch", page)]).await;
    venue.load_spot();
    venue.load_future();
    let cmd = GenerateOrderStatusReportsBuilder::default()
        .open_only(false)
        .ts_init(UnixNanos::default())
        .build()
        .unwrap();

    let requested = venue
        .client
        .http_client
        .request_order_status_reports(venue.client.account_id(), None, false, None, None, None)
        .await
        .unwrap();
    let generated = venue
        .client
        .generate_order_status_reports(&cmd)
        .await
        .unwrap();

    for reports in [requested, generated] {
        let ids: Vec<_> = reports
            .iter()
            .map(|report| (report.venue_order_id, report.client_order_id))
            .collect();
        assert_eq!(
            ids,
            [
                (VenueOrderId::from("external"), None),
                (
                    VenueOrderId::from(ORDER_ID),
                    Some(ClientOrderId::from(CLIENT_ORDER_ID))
                ),
            ]
        );
    }
}

#[rstest]
#[tokio::test]
async fn test_targeted_order_report_omits_invalid_client_order_id() {
    let mut row = order(CASH_PRODUCT, "SPOT", "OPEN", ORDER_ID);
    let mut reports = Vec::new();

    for client_order_id in [CLIENT_ORDER_ID, " "] {
        row["client_order_id"] = json!(client_order_id);
        let response = json!({"order": row});

        let mut venue = ReportsVenue::new(
            AccountType::Cash,
            [("/orders/historical/venue-order-1", response)],
        )
        .await;

        venue.load_spot();
        let cmd = GenerateOrderStatusReportBuilder::default()
            .venue_order_id(Some(VenueOrderId::from(ORDER_ID)))
            .ts_init(UnixNanos::default())
            .build()
            .unwrap();
        let report = venue
            .client
            .generate_order_status_report(&cmd)
            .await
            .unwrap()
            .unwrap();
        reports.push(report);
    }

    let [mut expected, report] = <[OrderStatusReport; 2]>::try_from(reports).unwrap();
    expected.client_order_id = None;
    expected.report_id = report.report_id;
    expected.ts_init = report.ts_init;
    assert_eq!(report, expected);
}

#[rstest]
#[case::order_id("order_id", "")]
#[case::trade_id("trade_id", "1111111111111111111111111111111111111")]
#[tokio::test]
async fn test_fill_history_skips_invalid_id(
    #[case] field: &str,
    #[case] value: &str,
    #[values(AccountType::Cash, AccountType::Margin)] account_type: AccountType,
) {
    let (product_id, product_type) = match account_type {
        AccountType::Margin => (CFM_PRODUCT, "FUTURE"),
        _ => (CASH_PRODUCT, "SPOT"),
    };

    let now = get_atomic_clock_realtime().get_time_ns();
    let mut page: Value = serde_json::from_str(&load_test_fixture("http_fills.json")).unwrap();
    for fill in page["fills"].as_array_mut().unwrap() {
        fill["order_id"] = json!(ORDER_ID);
        fill["product_id"] = json!(product_id);
        fill["side"] = json!("BUY");
        fill["size"] = json!("3");
        fill["price"] = json!("45125");
        fill["trade_time"] = json!(now.to_datetime_utc().to_string());
    }

    page["fills"][0][field] = json!(value);
    let row = order(product_id, product_type, "OPEN", ORDER_ID);
    let responses = [
        ("/orders/historical/batch", json!({"orders": []})),
        ("/orders/historical/fills", page),
        ("/cfm/positions", json!({"positions": []})),
    ]
    .into_iter()
    .chain(active_order_pages(json!({"orders": [row]})));
    let mut venue = ReportsVenue::new(account_type, responses).await;
    venue.load_spot();
    venue.load_future();

    let reports = venue
        .client
        .http_client
        .request_fill_reports(venue.client.account_id(), None, None, None, None, None)
        .await
        .unwrap();
    let status = venue
        .client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();

    let trade_id = TradeId::from("1111-11111-111112");
    let requested: Vec<_> = reports.iter().map(|fill| fill.trade_id).collect();
    let fills = status.fill_reports();
    let generated: Vec<_> = fills.values().flatten().map(|fill| fill.trade_id).collect();
    assert_eq!(requested, [trade_id]);
    assert_eq!(generated, [trade_id]);
    assert!(!status.reports_complete());
}

#[rstest]
#[case::documented("UNKNOWN_LIQUIDITY_INDICATOR")]
#[case::existing("UNKNOWN")]
#[case::unrecognized("NEW_VALUE")]
#[tokio::test]
async fn test_fill_history_keeps_fill_without_liquidity_side(
    #[case] indicator: &str,
    #[values(AccountType::Cash, AccountType::Margin)] account_type: AccountType,
) {
    let product_id = match account_type {
        AccountType::Margin => CFM_PRODUCT,
        _ => CASH_PRODUCT,
    };

    let mut supported: Value = serde_json::from_str(&load_test_fixture("http_fills.json")).unwrap();
    for fill in supported["fills"].as_array_mut().unwrap() {
        fill["product_id"] = json!(product_id);
        fill["size"] = json!("3");
        fill["price"] = json!("45125");
    }

    let mut changed = supported.clone();
    changed["fills"][0]["liquidity_indicator"] = json!(indicator);
    let mut pages = Vec::new();

    for page in [supported, changed] {
        let mut venue = ReportsVenue::new(account_type, [("/orders/historical/fills", page)]).await;
        venue.load_spot();
        venue.load_future();
        let reports = venue
            .client
            .http_client
            .request_fill_reports(venue.client.account_id(), None, None, None, None, None)
            .await
            .unwrap();
        pages.push(reports);
    }

    let mut expected = pages.remove(0);
    let reports = pages.remove(0);
    for (expected, report) in expected.iter_mut().zip(&reports) {
        expected.report_id = report.report_id;
        expected.ts_init = report.ts_init;
    }

    assert_eq!(expected.len(), 2);
    assert_eq!(expected[0].liquidity_side, LiquiditySide::Maker);
    expected[0].liquidity_side = LiquiditySide::NoLiquiditySide;
    assert_eq!(reports, expected);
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
        active_order_pages(json!({"orders": [
            order(product_id, product_type, "OPEN", ORDER_ID)
        ]})),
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

    let mut requests = venue.requests.lock().clone();
    requests.sort();
    let mut expected = ACTIVE_ORDER_PATHS;
    expected.sort_unstable();
    assert_eq!(requests, expected);
}

#[rstest]
#[case::open_only(true, Some("2024-01-01T00:00:00Z"), Some("2025-01-01T00:00:00Z"))]
#[case::bounded(false, Some("2024-01-01T00:00:00Z"), Some("2025-01-01T00:00:00Z"))]
#[case::end_only(false, None, Some("2025-01-01T00:00:00Z"))]
#[tokio::test]
async fn test_bulk_order_reports_apply_dates_only_to_closed_orders(
    #[case] open_only: bool,
    #[case] start: Option<&str>,
    #[case] end: Option<&str>,
) {
    let mut working = order(CASH_PRODUCT, "SPOT", "OPEN", "working");
    working["filled_size"] = json!("0.0002");
    let mut working_earlier = working.clone();
    working_earlier["filled_size"] = json!("0.0001");
    let mut pending = order(CASH_PRODUCT, "SPOT", "PENDING", "pending");
    pending["created_time"] = json!("2026-01-01T00:00:00Z");
    let mut closed = order(CASH_PRODUCT, "SPOT", "CANCELLED", "closed");
    closed["created_time"] = json!("2024-01-01T00:00:00Z");
    let mut closed_after = order(CASH_PRODUCT, "SPOT", "FILLED", "closed-after");
    closed_after["created_time"] = json!("2025-01-01T00:00:00Z");
    let mut closed_without_date = order(CASH_PRODUCT, "SPOT", "CANCELLED", "closed-without-date");
    closed_without_date
        .as_object_mut()
        .unwrap()
        .remove("created_time");
    let mut closed_invalid_date = order(CASH_PRODUCT, "SPOT", "FILLED", "closed-invalid-date");
    closed_invalid_date["created_time"] = json!("invalid");
    let mut unbounded_closed = order(CASH_PRODUCT, "SPOT", "FILLED", "unbounded-closed");
    unbounded_closed["created_time"] = json!("invalid");

    let mut history_path = "/orders/historical/batch?product_ids=BTC-USD".to_owned();
    if start.is_some() {
        history_path.push_str("&start_date=2024-01-01T00%3A00%3A00%2B00%3A00");
    }

    history_path.push_str("&end_date=2025-01-01T00%3A00%3A00%2B00%3A00");

    let responses = [
        (
            "/orders/historical/batch?product_ids=BTC-USD&order_status=OPEN",
            json!({
                "orders": [working, order("ETH-USD", "SPOT", "OPEN", "different-symbol")],
                "has_next": true,
                "cursor": "second",
            }),
        ),
        (
            "/orders/historical/batch?product_ids=BTC-USD&order_status=OPEN&cursor=second",
            json!({"orders": [
                order(CASH_PRODUCT, "SPOT", "OPEN", "second-page"),
                working_earlier,
                unbounded_closed,
            ]}),
        ),
        (
            "/orders/historical/batch?product_ids=BTC-USD&order_status=PENDING",
            json!({"orders": [pending]}),
        ),
        (
            "/orders/historical/batch?product_ids=BTC-USD&order_status=QUEUED",
            json!({"orders": [order(CASH_PRODUCT, "SPOT", "QUEUED", "queued")]}),
        ),
        (
            "/orders/historical/batch?product_ids=BTC-USD&order_status=CANCEL_QUEUED",
            json!({"orders": [order(CASH_PRODUCT, "SPOT", "CANCEL_QUEUED", "cancel-queued")]}),
        ),
        (
            "/orders/historical/batch?product_ids=BTC-USD&order_status=EDIT_QUEUED",
            json!({"orders": [order(CASH_PRODUCT, "SPOT", "EDIT_QUEUED", "edit-queued")]}),
        ),
        (
            history_path.as_str(),
            json!({"orders": [
                working_earlier,
                closed,
                order(CASH_PRODUCT, "SPOT", "FILLED", "closed-before"),
                closed_after,
                closed_without_date,
                closed_invalid_date,
            ]}),
        ),
    ];

    let mut expected_requests: Vec<_> = responses
        .iter()
        .map(|(path, _)| *path)
        .filter(|path| !open_only || *path != history_path.as_str())
        .collect();
    let mut venue = ReportsVenue::new(AccountType::Cash, responses).await;
    venue.load_spot();
    let instrument = instrument_id(CASH_PRODUCT);
    let cmd = GenerateOrderStatusReportsBuilder::default()
        .instrument_id(Some(instrument))
        .open_only(open_only)
        .start(start.map(|value| parse_rfc3339_timestamp(value).unwrap()))
        .end(end.map(|value| parse_rfc3339_timestamp(value).unwrap()))
        .ts_init(UnixNanos::default())
        .build()
        .unwrap();

    let reports = venue
        .client
        .generate_order_status_reports(&cmd)
        .await
        .unwrap();

    let mut summary: Vec<_> = reports
        .iter()
        .map(|report| (report.venue_order_id.as_str(), report.order_status))
        .collect();
    summary.sort_unstable_by_key(|(id, _)| *id);
    let mut expected = vec![
        ("cancel-queued", OrderStatus::PendingCancel),
        ("edit-queued", OrderStatus::PendingUpdate),
        ("pending", OrderStatus::Accepted),
        ("queued", OrderStatus::Accepted),
        ("second-page", OrderStatus::Accepted),
        ("working", OrderStatus::PartiallyFilled),
    ];

    if !open_only {
        expected.push(("closed", OrderStatus::Canceled));
        expected.push(("closed-without-date", OrderStatus::Canceled));
        expected.push(("closed-invalid-date", OrderStatus::Filled));
        if start.is_none() {
            expected.push(("closed-before", OrderStatus::Filled));
        }
    }

    expected.sort_unstable_by_key(|(id, _)| *id);
    assert_eq!(summary, expected);

    for report in &reports {
        assert_eq!(report.instrument_id, instrument);
        assert_eq!(report.account_id, AccountId::from("COINBASE-001"));
    }

    let working = reports
        .iter()
        .find(|report| report.venue_order_id == VenueOrderId::from("working"))
        .unwrap();
    assert_eq!(
        working.ts_accepted,
        parse_rfc3339_timestamp("2021-05-31T09:59:59Z").unwrap()
    );
    assert_eq!(working.filled_qty, Quantity::from("0.0002"));
    let mut actual_requests = venue.requests.lock().clone();
    actual_requests.sort();
    expected_requests.sort_unstable();
    assert_eq!(actual_requests, expected_requests);
}

#[rstest]
#[tokio::test]
async fn test_bulk_order_reports_prefer_confirmed_terminal_status(
    #[values(true, false)] open_only: bool,
    #[values("0.0002", "invalid")] closed_filled_size: &str,
) {
    let mut open = order(CASH_PRODUCT, "SPOT", "OPEN", ORDER_ID);
    open["filled_size"] = json!("0.0002");
    let mut closed = order(CASH_PRODUCT, "SPOT", "CANCELLED", ORDER_ID);
    closed["filled_size"] = json!(closed_filled_size);
    closed["last_fill_time"] = Value::Null;
    let mut pages = active_order_pages(json!({"orders": [open]}));
    pages[3].1 = json!({"orders": [closed]});

    let history = [(
        "/orders/historical/batch?start_date=2024-01-01T00%3A00%3A00%2B00%3A00",
        json!({"orders": []}),
    )];

    let mut venue = ReportsVenue::new(AccountType::Cash, pages.into_iter().chain(history)).await;
    venue.load_spot();
    let start = parse_rfc3339_timestamp("2024-01-01T00:00:00Z").unwrap();
    let cmd = GenerateOrderStatusReportsBuilder::default()
        .open_only(open_only)
        .start(Some(start))
        .ts_init(UnixNanos::default())
        .build()
        .unwrap();

    let reports = venue
        .client
        .generate_order_status_reports(&cmd)
        .await
        .unwrap();

    assert!(reports.is_empty());
}

#[rstest]
#[case::failed_request(None, "Failed to fetch orders: HTTP error 404: null")]
#[case::missing_cursor(
    Some(json!({"orders": [], "has_next": true})),
    "Failed to fetch orders: decode error: Coinbase order list cursor did not advance"
)]
#[case::missing_has_next(
    Some(json!({"orders": [], "cursor": "second"})),
    "Failed to fetch orders: decode error: Coinbase order list returned a cursor without has_next"
)]
#[case::proof_token_required(
    Some(json!({"orders": [], "proof_token_required": true})),
    "Failed to fetch orders: decode error: Coinbase order list requires a proof token"
)]
#[case::unknown_status(
    Some(json!({"orders": [order(CASH_PRODUCT, "SPOT", "UNKNOWN_ORDER_STATUS", ORDER_ID)]})),
    "Coinbase order venue-order-1 has unknown status"
)]
#[case::invalid_filled_size(
    {
        let mut order = order(CASH_PRODUCT, "SPOT", "EDIT_QUEUED", ORDER_ID);
        order["filled_size"] = json!("invalid");
        Some(json!({"orders": [order]}))
    },
    "Failed to parse Coinbase order venue-order-1 for BTC-USD"
)]
#[case::invalid_order_id(
    Some(json!({"orders": [order(CASH_PRODUCT, "SPOT", "EDIT_QUEUED", "")]})),
    "Failed to parse Coinbase order  for BTC-USD"
)]
#[tokio::test]
async fn test_bulk_order_reports_fail_when_active_coverage_is_unavailable(
    #[values(true, false)] open_only: bool,
    #[case] active_page: Option<Value>,
    #[case] expected: &str,
) {
    let mut pages = active_order_pages(json!({"orders": []})).to_vec();
    let (path, _) = pages.remove(4);
    if let Some(page) = active_page {
        pages.push((path, page));
    }

    pages.push((
        "/orders/historical/batch?start_date=2024-01-01T00%3A00%3A00%2B00%3A00",
        json!({"orders": []}),
    ));
    let mut venue = ReportsVenue::new(AccountType::Cash, pages).await;
    venue.load_spot();
    let ts = parse_rfc3339_timestamp("2024-01-01T00:00:00Z").unwrap();
    let cmd = GenerateOrderStatusReportsBuilder::default()
        .open_only(open_only)
        .start(Some(ts))
        .ts_init(UnixNanos::default())
        .build()
        .unwrap();

    let result = venue.client.generate_order_status_reports(&cmd).await;

    assert_eq!(result.unwrap_err().to_string(), expected);
    assert!(venue.requests.lock().iter().any(|request| request == path));
}

#[rstest]
#[tokio::test]
async fn test_bulk_order_reports_reject_reused_pagination_cursor() {
    let page = json!({"orders": [], "has_next": true, "cursor": "second"});

    let venue = ReportsVenue::new(
        AccountType::Cash,
        [
            ("/orders/historical/batch", page.clone()),
            ("/orders/historical/batch?cursor=second", page),
        ],
    )
    .await;

    let cmd = GenerateOrderStatusReportsBuilder::default()
        .open_only(false)
        .ts_init(UnixNanos::default())
        .build()
        .unwrap();

    let result = tokio::time::timeout(
        Duration::from_secs(5),
        venue.client.generate_order_status_reports(&cmd),
    )
    .await
    .unwrap();

    assert_eq!(
        result.unwrap_err().to_string(),
        "Failed to fetch orders: decode error: Coinbase order list cursor did not advance"
    );
    assert_eq!(
        *venue.requests.lock(),
        [
            "/orders/historical/batch",
            "/orders/historical/batch?cursor=second"
        ]
    );
}

#[rstest]
#[case::repeated(&["next", "next"], true, None, true)]
#[case::cycle(&["next", "later", "next"], true, None, true)]
#[case::terminal(&["next", "next"], false, None, false)]
#[case::missing_cursor(&["next", ""], true, None, false)]
#[case::limit(&["next", "next"], true, Some(2), false)]
#[tokio::test]
async fn test_order_history_requires_cursor_progress_when_continuing(
    #[case] cursors: &[&str],
    #[case] last_has_next: bool,
    #[case] limit: Option<u32>,
    #[case] fails: bool,
) {
    let path = "/orders/historical/batch";
    let mut requests = Vec::new();
    let mut responses = Vec::new();
    let mut order_ids = Vec::new();

    for (index, cursor) in cursors.iter().enumerate() {
        let query = match (limit, index.checked_sub(1)) {
            (Some(limit), Some(previous)) => format!("?limit={limit}&cursor={}", cursors[previous]),
            (Some(limit), None) => format!("?limit={limit}"),
            (None, Some(previous)) => format!("?cursor={}", cursors[previous]),
            (None, None) => String::new(),
        };

        requests.push(format!("{path}{query}"));
        let id = format!("order-{index}");
        let row = order(CASH_PRODUCT, "SPOT", "FILLED", &id);
        responses.push(json!({
            "orders": [row],
            "has_next": index + 1 < cursors.len() || last_has_next,
            "cursor": cursor,
        }));
        order_ids.push(id);
    }

    let venue = ReportsVenue::new(
        AccountType::Cash,
        requests.iter().map(String::as_str).zip(responses),
    )
    .await;

    let query = OrderListQuery {
        limit,
        ..Default::default()
    };

    let result = tokio::time::timeout(
        Duration::from_secs(5),
        venue.client.http_client.inner.fetch_all_orders(&query),
    )
    .await
    .expect("order history pagination terminates");

    if fails {
        assert_eq!(
            result.unwrap_err().to_string(),
            "decode error: Coinbase order list cursor did not advance"
        );
    } else {
        let ids: Vec<_> = result
            .unwrap()
            .into_iter()
            .map(|order| order.order_id)
            .collect();
        assert_eq!(ids, order_ids);
    }

    assert_eq!(*venue.requests.lock(), requests);
}

#[rstest]
#[case::first_page(false, json!([]))]
#[case::later_page(true, json!([]))]
#[case::malformed_later_page(true, json!([{}]))]
#[tokio::test]
async fn test_order_history_rejects_proof_required_page(
    #[case] later_page: bool,
    #[case] blocked_orders: Value,
) {
    let path = "/orders/historical/batch";
    let next = "/orders/historical/batch?cursor=next";
    let blocked = json!({
        "orders": blocked_orders,
        "has_next": true,
        "cursor": "blocked",
        "proof_token_required": true,
    });
    let row = order(CASH_PRODUCT, "SPOT", "FILLED", ORDER_ID);

    let first = if later_page {
        json!({"orders": [row], "has_next": true, "cursor": "next"})
    } else {
        blocked.clone()
    };

    let venue =
        ReportsVenue::new(AccountType::Cash, [(path, first.clone()), (next, blocked)]).await;
    let http = &venue.client.http_client.inner;
    let query = OrderListQuery::default();

    let error = http.fetch_all_orders(&query).await.unwrap_err();

    assert!(matches!(error, CoinbaseHttpError::Decode(_)));
    assert_eq!(
        error.to_string(),
        "decode error: Coinbase order list requires a proof token"
    );
    let mut requests = vec![path];
    requests.extend(later_page.then_some(next));
    assert_eq!(*venue.requests.lock(), requests);
    assert_eq!(http.get_orders("").await.unwrap(), first);

    venue.responses.lock().extend([
        (
            path.to_owned(),
            json!({"orders": [], "has_next": true, "cursor": "next", "proof_token_required": false}),
        ),
        (next.to_owned(), json!({"orders": [row], "cursor": "ignored"})),
    ]);

    let orders = http.fetch_all_orders(&query).await.unwrap();

    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].order_id, ORDER_ID);
    requests.extend([path, path, next]);
    assert_eq!(*venue.requests.lock(), requests);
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
                "/cfm/positions",
                json!({"positions": [
                    position(UNSUPPORTED_PRODUCT),
                    position(CFM_PRODUCT)
                ]}),
            ),
        ]
        .into_iter()
        .chain(active_order_pages(json!({"orders": [
            order(UNSUPPORTED_PRODUCT, "FUTURE", "OPEN", "unsupported"),
            order("INVALID-20DEC30-CDE", "FUTURE", "OPEN", ORDER_ID)
        ]}))),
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
    let mut requests = venue.requests.lock().clone();
    requests.sort();
    let mut expected = ACTIVE_ORDER_PATHS.to_vec();
    expected.extend(["/market/products?product_type=FUTURE", "/cfm/positions"]);
    expected.sort_unstable();
    assert_eq!(requests, expected);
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
    fills["fills"][0]["order_id"] = json!(ORDER_ID);
    fills["fills"][1]["order_id"] = json!(ORDER_ID);
    fills["fills"][1]["side"] = json!("BUY");
    fills["fills"][1]["product_id"] = json!(historical_fill_product);
    let mut historical = order(historical_order_product, "SPOT", "FILLED", "historical");
    let now = get_atomic_clock_realtime().get_time_ns();

    for fill in fills["fills"].as_array_mut().unwrap() {
        fill["trade_time"] = json!(now.to_datetime_utc().to_string());
    }

    historical["created_time"] = json!(now.to_datetime_utc().to_string());

    let mut venue = ReportsVenue::new(
        AccountType::Cash,
        [
            (
                "/orders/historical/batch",
                json!({"orders": [
                    order(CASH_PRODUCT, "SPOT", "OPEN", ORDER_ID),
                    historical,
                ]}),
            ),
            ("/orders/historical/fills", fills),
        ]
        .into_iter()
        .chain(active_order_pages(json!({"orders": [
            order(CASH_PRODUCT, "SPOT", "OPEN", ORDER_ID)
        ]}))),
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
    assert_eq!(requests.len(), 2 + ACTIVE_ORDER_PATHS.len());
    assert!(
        requests
            .iter()
            .any(|request| request.starts_with("/orders/historical/batch?start_date="))
    );
    assert!(requests.iter().any(|request| {
        request.starts_with("/orders/historical/fills?product_types=SPOT&start_sequence_timestamp=")
    }));

    for path in ACTIVE_ORDER_PATHS {
        assert!(requests.iter().any(|request| request == path), "{path}");
    }
}

#[rstest]
#[case::lookup(false, false, None, false)]
#[case::listed_terminal(true, false, None, false)]
#[case::startup(false, true, None, false)]
#[case::recover_listed_side(true, false, Some("OPEN"), false)]
#[case::recover_terminal_side_from_stale_working(true, false, Some("FILLED"), false)]
#[case::withhold_contradictory_fill(false, false, None, true)]
#[tokio::test]
async fn test_bounded_mass_status_links_recent_fills_to_older_closed_order(
    #[case] listed_terminal: bool,
    #[case] startup: bool,
    #[case] listed_without_side: Option<&str>,
    #[case] side_conflict: bool,
) {
    let older_id = "older-closed";
    let lookup = "/orders/historical/older-closed";
    let now = get_atomic_clock_realtime().get_time_ns();
    let now_rfc3339 = now.to_datetime_utc().to_string();
    let mut fills: Value = serde_json::from_str(&load_test_fixture("http_fills.json")).unwrap();
    let mut covered = fills["fills"][0].clone();
    covered["order_id"] = json!(ORDER_ID);
    covered["trade_id"] = json!("covered-trade");
    covered["trade_time"] = json!(now_rfc3339);

    for fill in fills["fills"].as_array_mut().unwrap() {
        fill["order_id"] = json!(older_id);
        fill["product_id"] = json!(CASH_PRODUCT);
        fill["side"] = json!("BUY");
        fill["trade_time"] = json!(now_rfc3339);
    }

    let fills = fills["fills"].as_array_mut().unwrap();
    let mut older_fill = fills[0].clone();
    older_fill["trade_id"] = json!("before-cutoff");
    older_fill["product_id"] = json!("ETH-USD");
    older_fill["trade_time"] = json!(
        now.saturating_sub(DurationNanos::from_mins(120))
            .to_datetime_utc()
            .to_string()
    );
    fills.push(older_fill);

    if startup {
        let mut excluded = covered.clone();
        excluded["order_id"] = json!("excluded");
        excluded["product_id"] = json!("ETH-USD");
        fills.push(excluded);
    }

    fills.push(covered);
    if side_conflict {
        let mut wrong_side = fills[0].clone();
        wrong_side["trade_id"] = json!("wrong-side");
        wrong_side["side"] = json!("SELL");
        let mut wrong_product = fills[0].clone();
        wrong_product["trade_id"] = json!("wrong-product");
        wrong_product["product_id"] = json!("ETH-USD");
        fills.insert(0, wrong_side);
        fills.insert(0, wrong_product);
    }

    let mut closed = order(CASH_PRODUCT, "SPOT", "FILLED", older_id);
    closed["filled_size"] = json!("0.04");
    closed["order_configuration"]["limit_limit_gtc"]["base_size"] = json!("0.04");
    closed["number_of_fills"] = json!("3");
    closed["last_fill_time"] = json!(now_rfc3339);
    let mut working = closed.clone();
    working["status"] = json!("OPEN");
    working["filled_size"] = json!("0.01");
    let (mut listed, lookup_order) = match listed_without_side {
        Some("OPEN") => (working, closed),
        Some(_) => (closed, working),
        None => (closed.clone(), closed),
    };

    if listed_without_side.is_some() {
        listed["side"] = json!("UNKNOWN_ORDER_SIDE");
    }

    let mut active = active_order_pages(json!({"orders": [
        order(CASH_PRODUCT, "SPOT", "OPEN", ORDER_ID)
    ]}));

    if listed_terminal {
        active[2].1 = json!({"orders": [listed]});
    }

    let responses = [
        ("/orders/historical/batch", json!({"orders": []})),
        ("/orders/historical/fills", json!({"fills": fills})),
        (lookup, json!({"order": lookup_order})),
    ]
    .into_iter()
    .chain(active);
    let mut venue = ReportsVenue::new(AccountType::Cash, responses).await;
    venue.load_spot();
    if side_conflict {
        venue.load_eth_spot();
    }

    let instrument = instrument_id(CASH_PRODUCT);

    let status = if startup {
        venue
            .client
            .generate_startup_mass_status(Some(60), &[instrument])
            .await
    } else {
        venue.client.generate_mass_status(Some(60)).await
    }
    .unwrap()
    .unwrap();

    let start = status.ts_init.saturating_sub(DurationNanos::from_mins(60));
    assert_eq!(status.lookback_start(), Some(start));
    assert_eq!(status.reports_complete(), !side_conflict);

    let orders = status.order_reports();
    let fills = status.fill_reports();
    let older_id = VenueOrderId::from(older_id);
    let covered_id = VenueOrderId::from(ORDER_ID);
    assert_eq!(
        orders.keys().copied().collect::<Vec<_>>(),
        [covered_id, older_id]
    );
    assert_eq!(orders[&covered_id].order_status, OrderStatus::Accepted);
    let order = &orders[&older_id];
    assert_eq!(order.account_id, venue.client.account_id());
    assert_eq!(order.instrument_id, instrument);
    assert_eq!(
        order.client_order_id,
        Some(ClientOrderId::from(CLIENT_ORDER_ID))
    );
    assert_eq!(order.order_side, Some(OrderSide::Buy));
    assert_eq!(order.order_status, OrderStatus::Filled);
    assert_eq!(order.filled_qty, Quantity::from("0.04"));
    assert_eq!(
        order.ts_accepted,
        parse_rfc3339_timestamp("2021-05-31T09:59:59Z").unwrap()
    );
    assert_eq!(order.ts_last, now);
    assert_eq!(fills.len(), 2);
    assert_eq!(fills[&covered_id][0].trade_id.as_str(), "covered-trade");
    assert_eq!(
        fills[&older_id]
            .iter()
            .map(|fill| (fill.trade_id.as_str(), fill.last_qty, fill.ts_event))
            .collect::<Vec<_>>(),
        [
            ("1111-11111-111111", Quantity::from("0.005"), now),
            ("1111-11111-111112", Quantity::from("0.0325"), now),
        ]
    );

    let requests = venue.requests.lock();
    let lookups: Vec<_> = requests
        .iter()
        .filter(|request| !request.contains('?'))
        .map(String::as_str)
        .collect();

    let expected_lookups = if !listed_terminal || listed_without_side.is_some() {
        vec![lookup]
    } else {
        vec![]
    };

    assert_eq!(lookups, expected_lookups);

    for (path, parameter) in [
        ("/orders/historical/batch?", "start_date"),
        ("/orders/historical/fills?", "start_sequence_timestamp"),
    ] {
        let query_start = requests
            .iter()
            .filter_map(|request| request.strip_prefix(path))
            .flat_map(|query| form_urlencoded::parse(query.as_bytes()))
            .find(|(key, _)| key == parameter)
            .unwrap()
            .1;
        assert_eq!(parse_rfc3339_timestamp(&query_start).unwrap(), start);
    }
}

#[rstest]
#[case::missing(None, false)]
#[case::malformed(Some(json!({})), false)]
#[case::wrong_id(Some(json!({"order": order(CASH_PRODUCT, "SPOT", "FILLED", "different-order")})), false)]
#[case::wrong_product(Some(json!({"order": order("ETH-USD", "SPOT", "FILLED", ORDER_ID)})), false)]
#[case::unmappable_terminal({
    let mut closed = order(CASH_PRODUCT, "SPOT", "FILLED", ORDER_ID);
    closed["filled_size"] = json!("invalid");
    Some(json!({"order": closed}))
}, false)]
#[case::unknown_status(Some(json!({"order": order(CASH_PRODUCT, "SPOT", "UNKNOWN_ORDER_STATUS", ORDER_ID)})), false)]
#[case::conflicting_listed_order(None, true)]
#[tokio::test]
async fn test_bounded_mass_status_keeps_fills_with_unresolved_order(
    #[case] lookup: Option<Value>,
    #[case] conflicting_order: bool,
) {
    let path = "/orders/historical/venue-order-1";
    let mut fills: Value = serde_json::from_str(&load_test_fixture("http_fills.json")).unwrap();
    for fill in fills["fills"].as_array_mut().unwrap() {
        fill["order_id"] = json!(ORDER_ID);
        fill["trade_time"] = json!(
            get_atomic_clock_realtime()
                .get_time_ns()
                .to_datetime_utc()
                .to_string()
        );
        fill["side"] = json!("BUY");
        fill["product_id"] = json!(CASH_PRODUCT);
    }

    let listed_id = if conflicting_order {
        ORDER_ID
    } else {
        "working"
    };

    let listed_product = if conflicting_order {
        "ETH-USD"
    } else {
        CASH_PRODUCT
    };

    let mut venue = ReportsVenue::new(
        AccountType::Cash,
        [
            ("/orders/historical/batch", json!({"orders": []})),
            ("/orders/historical/fills", fills),
        ]
        .into_iter()
        .chain(active_order_pages(json!({"orders": [
            order(listed_product, "SPOT", "OPEN", listed_id)
        ]})))
        .chain(lookup.map(|body| (path, body))),
    )
    .await;

    venue.load_spot();
    if conflicting_order {
        venue.load_eth_spot();
    }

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
    let orders = status.order_reports();
    assert_eq!(orders.len(), 1);
    let listed = &orders[&VenueOrderId::from(listed_id)];
    assert_eq!(listed.order_status, OrderStatus::Accepted);
    assert_eq!(listed.instrument_id, instrument_id(listed_product));
    let reports = status.fill_reports();

    if conflicting_order {
        assert!(reports.is_empty());
    } else {
        assert_eq!(reports.len(), 1);
        assert_eq!(
            reports[&VenueOrderId::from(ORDER_ID)]
                .iter()
                .map(|fill| fill.trade_id.as_str())
                .collect::<Vec<_>>(),
            ["1111-11111-111111", "1111-11111-111112"]
        );
    }

    assert_eq!(
        venue
            .requests
            .lock()
            .iter()
            .filter(|request| *request == path)
            .count(),
        usize::from(!conflicting_order)
    );
}

#[rstest]
#[tokio::test]
async fn test_bounded_mass_status_rejects_unmappable_active_companion() {
    let fixture: Value = serde_json::from_str(&load_test_fixture("http_fills.json")).unwrap();
    let mut fill = fixture["fills"][0].clone();
    fill["order_id"] = json!(ORDER_ID);
    fill["trade_time"] = json!(
        get_atomic_clock_realtime()
            .get_time_ns()
            .to_datetime_utc()
            .to_string()
    );
    let mut order = order(CASH_PRODUCT, "SPOT", "OPEN", ORDER_ID);
    order["filled_size"] = json!("invalid");

    let mut venue = ReportsVenue::new(
        AccountType::Cash,
        [
            ("/orders/historical/batch", json!({"orders": []})),
            ("/orders/historical/fills", json!({"fills": [fill]})),
            ("/orders/historical/venue-order-1", json!({"order": order})),
        ]
        .into_iter()
        .chain(active_order_pages(json!({"orders": []}))),
    )
    .await;

    venue.load_spot();

    let status = venue.client.generate_mass_status(Some(60)).await;

    assert_eq!(
        status.unwrap_err().to_string(),
        "Failed to parse Coinbase order venue-order-1 for BTC-USD"
    );
}

#[rstest]
#[case::historical_orders("/orders/historical/batch", true)]
#[case::historical_fills("/orders/historical/fills", false)]
#[tokio::test]
async fn test_bounded_mass_status_keeps_successful_legs_after_history_failure(
    #[case] failed_path: &str,
    #[case] fills_succeed: bool,
) {
    let mut historical = order(CFM_PRODUCT, "FUTURE", "FILLED", "historical");
    historical["created_time"] = json!(
        get_atomic_clock_realtime()
            .get_time_ns()
            .to_datetime_utc()
            .to_string()
    );
    let fills: Value = serde_json::from_str(&load_test_fixture("http_fills.json")).unwrap();
    let mut fill = fills["fills"][0].clone();
    fill["order_id"] = json!("historical");
    fill["trade_time"] = json!(
        get_atomic_clock_realtime()
            .get_time_ns()
            .to_datetime_utc()
            .to_string()
    );
    fill["product_id"] = json!(CFM_PRODUCT);
    fill["size"] = json!("3");
    let responses = [
        (
            "/orders/historical/batch",
            json!({"orders": [historical.clone()]}),
        ),
        ("/orders/historical/fills", json!({"fills": [fill]})),
        (
            "/orders/historical/historical",
            json!({"order": historical}),
        ),
        (
            "/cfm/positions",
            json!({"positions": [position(CFM_PRODUCT)]}),
        ),
    ]
    .into_iter()
    .filter(|(path, _)| *path != failed_path)
    .chain(active_order_pages(json!({"orders": [
        order(CFM_PRODUCT, "FUTURE", "OPEN", ORDER_ID)
    ]})));
    let mut venue = ReportsVenue::new(AccountType::Margin, responses).await;
    let products: Value =
        serde_json::from_str(&load_test_fixture("http_products_future.json")).unwrap();
    let product = serde_json::from_value(products["products"][0].clone()).unwrap();
    venue
        .client
        .on_instrument(parse_instrument(&product, UnixNanos::default()).unwrap());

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
    let orders = status.order_reports();
    assert_eq!(orders.len(), 2);
    assert_eq!(
        orders[&VenueOrderId::from(ORDER_ID)].order_status,
        OrderStatus::Accepted
    );
    assert_eq!(
        orders[&VenueOrderId::from("historical")].order_status,
        OrderStatus::Filled
    );
    let positions = status.position_reports();
    assert_eq!(positions.len(), 1);
    let positions = &positions[&instrument_id(CFM_PRODUCT)];
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].position_side, PositionSide::Short);
    assert_eq!(positions[0].quantity, Quantity::from("3"));
    let fills = status.fill_reports();

    if fills_succeed {
        assert_eq!(fills.len(), 1);
        let fills = &fills[&VenueOrderId::from("historical")];
        assert_eq!(fills.len(), 1);
        assert_eq!(fills[0].last_qty, Quantity::from("3"));
    } else {
        assert!(fills.is_empty());
    }

    assert_eq!(
        venue
            .requests
            .lock()
            .iter()
            .filter(|request| *request == "/orders/historical/historical")
            .count(),
        usize::from(fills_succeed)
    );
}

#[rstest]
#[case::active_orders(
    true,
    "Failed to fetch orders: decode error: Coinbase order list requires a proof token"
)]
#[case::positions(false, "Failed to request CFM positions")]
#[tokio::test]
async fn test_bounded_mass_status_requires_active_and_position_coverage(
    #[case] active_error: bool,
    #[case] expected: &str,
) {
    let mut active = active_order_pages(json!({"orders": []}));
    if active_error {
        active[2].1 = json!({"orders": [], "proof_token_required": true});
    }

    let venue = ReportsVenue::new(
        AccountType::Margin,
        [
            ("/orders/historical/batch", json!({"orders": []})),
            ("/orders/historical/fills", json!({"fills": []})),
        ]
        .into_iter()
        .chain(active)
        .chain(active_error.then(|| ("/cfm/positions", json!({"positions": []})))),
    )
    .await;

    let status = venue.client.generate_mass_status(Some(60)).await;

    assert_eq!(status.unwrap_err().to_string(), expected);
}

#[rstest]
#[case::repeated_cursor(None, false, false)]
#[case::proof_required_on_first_page(Some(1), false, false)]
#[case::proof_required_on_second_page(Some(2), false, false)]
#[case::commission_failure_on_first_page(None, true, false)]
#[case::commission_decode_failure_on_second_page(None, false, true)]
#[tokio::test]
async fn test_bounded_mass_status_retains_fill_evidence_when_pagination_fails(
    #[case] proof_required_on_page: Option<u8>,
    #[case] bad_commission: bool,
    #[case] bad_wire_commission: bool,
) {
    // This lookback saturates at the epoch, giving the venue a fixed query for page routing
    let lookback = 50_000_000;
    let query = form_urlencoded::Serializer::new(String::new())
        .append_pair("product_types", "SPOT")
        .append_pair(
            "start_sequence_timestamp",
            &UnixNanos::default()
                .to_datetime_utc()
                .display_with_offset(Offset::UTC)
                .to_string(),
        )
        .finish();
    let first_page = format!("/orders/historical/fills?{query}");
    let second_page = format!("{first_page}&cursor=second");
    let fixture: Value = serde_json::from_str(&load_test_fixture("http_fills.json")).unwrap();
    let mut fill = fixture["fills"][0].clone();
    fill["order_id"] = json!(ORDER_ID);
    if bad_commission {
        fill["commission"] = json!("9999999999999999999999999999");
    }

    let first_response = if proof_required_on_page == Some(1) {
        json!({"fills": [], "cursor": "second", "proof_token_required": true})
    } else {
        json!({"fills": [fill.clone()], "cursor": "second"})
    };

    let second_response = if proof_required_on_page == Some(2) {
        let mut blocked_fill = fill.clone();
        blocked_fill["trade_id"] = json!("blocked-page-trade");
        blocked_fill["commission"] = json!("79228162514264337593543950336");
        json!({"fills": [blocked_fill], "cursor": "blocked", "proof_token_required": true})
    } else {
        let mut next_fill = fill.clone();
        next_fill["trade_id"] = json!("second-page-trade");
        if bad_wire_commission {
            next_fill["commission"] = json!("79228162514264337593543950336");
        }

        json!({"fills": [fill, next_fill], "cursor": "second"})
    };

    let responses = [
        ("/orders/historical/batch", json!({"orders": []})),
        (first_page.as_str(), first_response),
        (second_page.as_str(), second_response),
    ]
    .into_iter()
    .chain(active_order_pages(json!({"orders": [
        order(CASH_PRODUCT, "SPOT", "OPEN", ORDER_ID)
    ]})));
    let mut venue = ReportsVenue::new(AccountType::Cash, responses).await;
    venue.load_spot();

    let status = tokio::time::timeout(
        Duration::from_secs(5),
        venue.client.generate_mass_status(Some(lookback)),
    )
    .await
    .unwrap();

    if bad_wire_commission {
        let error = status.unwrap_err();
        assert!(matches!(
            error.downcast_ref::<FillPageError>(),
            Some(FillPageError::Commission(_))
        ));
        assert_eq!(
            error.to_string(),
            "failed to decode Coinbase fill commission"
        );
    } else if bad_commission {
        let error = status.unwrap_err();
        let cause = error.downcast_ref::<CoinbaseFillCommissionError>().unwrap();
        assert_eq!(
            error.to_string(),
            format!(
                "Failed to report Coinbase fill 1111-11111-111111 for BTC-USD: {cause}: {}",
                cause.source().unwrap()
            )
        );
    } else {
        let status = status.unwrap().unwrap();
        assert_eq!(status.lookback_start(), Some(UnixNanos::default()));
        assert!(!status.reports_complete());
        assert_eq!(status.order_reports().len(), 1);
        assert_eq!(
            status.order_reports()[&VenueOrderId::from(ORDER_ID)].order_status,
            OrderStatus::Accepted
        );
        let fills = status.fill_reports();
        let trade_ids = fills
            .get(&VenueOrderId::from(ORDER_ID))
            .into_iter()
            .flatten()
            .map(|fill| fill.trade_id.as_str())
            .collect::<Vec<_>>();

        let expected: &[&str] = match proof_required_on_page {
            Some(1) => &[],
            Some(2) => &["1111-11111-111111"],
            _ => &["1111-11111-111111", "second-page-trade"],
        };

        assert_eq!(fills.len(), usize::from(!expected.is_empty()));
        assert_eq!(trade_ids, expected);
    }

    let requests = venue.requests.lock();
    let actual: Vec<_> = requests
        .iter()
        .filter(|request| request.starts_with("/orders/historical/fills"))
        .map(String::as_str)
        .collect();
    let mut expected = vec![first_page.as_str()];
    expected.extend((proof_required_on_page != Some(1)).then_some(second_page.as_str()));
    assert_eq!(actual, expected);
}

#[rstest]
#[case::cfm_commission(AccountType::Margin, Some(("commission", "1.15")), None)]
#[case::cfm_equivalent(AccountType::Margin, None, None)]
#[case::spot_commission(AccountType::Cash, Some(("commission", "1.15")), None)]
#[case::spot_price(AccountType::Cash, Some(("price", "45124.45")), None)]
#[case::spot_quantity(AccountType::Cash, Some(("size", "0.006")), None)]
#[case::spot_equivalent(AccountType::Cash, None, None)]
#[case::cfm_subcent_commission(AccountType::Margin, Some(("commission", "1.141")), None)]
#[case::spot_subtick_price(AccountType::Cash, Some(("price", "45123.451")), None)]
#[case::spot_subincrement_quantity(AccountType::Cash, Some(("size", "0.005000001")), None)]
#[case::mixed_quote_sizes(AccountType::Cash, Some(("size", "225.617251")), Some(true))]
#[case::mixed_base_sizes(AccountType::Cash, Some(("size", "0.005000001")), Some(false))]
#[case::equivalent_mixed_units(AccountType::Cash, None, Some(true))]
#[tokio::test]
async fn test_bounded_mass_status_validates_execution_copies(
    #[case] account_type: AccountType,
    #[case] conflict: Option<(&str, &str)>,
    #[case] alternate_in_quote: Option<bool>,
) {
    let now = get_atomic_clock_realtime()
        .get_time_ns()
        .to_datetime_utc()
        .to_string();
    let margin = account_type == AccountType::Margin;
    let (product, product_type, size, price) = if margin {
        (CFM_PRODUCT, "FUTURE", "1", "51000")
    } else {
        (CASH_PRODUCT, "SPOT", "0.005", "45123.45")
    };

    let fixture: Value = serde_json::from_str(&load_test_fixture("http_fills.json")).unwrap();
    let mut fill = fixture["fills"][0].clone();
    fill["order_id"] = json!(ORDER_ID);
    fill["product_id"] = json!(product);
    fill["trade_time"] = json!(now);
    fill["size"] = json!(size);
    fill["price"] = json!(price);
    let mut duplicate = fill.clone();
    duplicate["entry_id"] = json!("other-entry");
    duplicate["commission"] = json!("1.140");
    duplicate["price"] = json!(if margin { "51000.000" } else { "45123.450" });
    duplicate["size"] = json!(if margin { "1.000" } else { "0.0050" });

    let alternate = alternate_in_quote.map(|quote| {
        let mut alternate = fill.clone();

        let (first_size, alternate_size) = if quote {
            (size, "225.61725")
        } else {
            ("225.61725", size)
        };

        fill["size_in_quote"] = json!(!quote);
        fill["size"] = json!(first_size);
        alternate["size_in_quote"] = json!(quote);
        alternate["size"] = json!(alternate_size);
        duplicate["size_in_quote"] = json!(quote);
        duplicate["size"] = json!(format!("{alternate_size}0"));
        alternate
    });

    if let Some((field, value)) = conflict {
        duplicate[field] = json!(value);
    }

    let mut surviving = fill.clone();
    surviving["order_id"] = json!("other-order");
    if conflict.is_some() {
        surviving["trade_id"] = json!("other-trade");
    }

    let trade = fill["trade_id"].as_str().unwrap();
    let mut rows = vec![fill.clone()];
    rows.extend(alternate);
    rows.extend([duplicate, surviving]);

    let mut closed = order(product, product_type, "FILLED", ORDER_ID);
    closed["created_time"] = json!(now);
    closed["last_fill_time"] = json!(now);
    closed["number_of_fills"] = json!("1");
    closed["filled_size"] = json!(size);
    closed["average_filled_price"] = json!(price);
    closed["order_configuration"]["limit_limit_gtc"]["base_size"] = json!(size);
    let mut surviving_order = closed.clone();
    surviving_order["order_id"] = json!("other-order");
    surviving_order["client_order_id"] = json!("other-client-order");

    let mut position = position(product);
    position["side"] = json!("LONG");
    position["number_of_contracts"] = json!("2");
    let responses = [
        (
            "/orders/historical/batch",
            json!({"orders": [closed, surviving_order]}),
        ),
        ("/orders/historical/fills", json!({"fills": rows})),
        ("/cfm/positions", json!({"positions": [position]})),
    ]
    .into_iter()
    .chain(active_order_pages(json!({"orders": []})));
    let mut venue = ReportsVenue::new(account_type, responses).await;

    if margin {
        let products: Value =
            serde_json::from_str(&load_test_fixture("http_products_future.json")).unwrap();
        let product = serde_json::from_value(products["products"][0].clone()).unwrap();
        venue
            .client
            .on_instrument(parse_instrument(&product, UnixNanos::default()).unwrap());
    } else {
        venue.load_spot();
    }

    let instrument = instrument_id(product);

    let result = if margin {
        venue
            .client
            .generate_startup_mass_status(Some(60), &[instrument])
            .await
    } else {
        venue.client.generate_mass_status(Some(60)).await
    };

    if conflict.is_some() {
        let error = result.unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("Conflicting Coinbase fill {trade} for order {ORDER_ID}")
        );
        return;
    }

    let status = result.unwrap().unwrap();
    assert!(status.reports_complete());
    let orders = status.order_reports();
    let fills = status.fill_reports();
    let positions = status.position_reports();
    assert_eq!(orders.len(), 2);
    assert_eq!(fills.len(), 2);

    for id in [
        VenueOrderId::from(ORDER_ID),
        VenueOrderId::from("other-order"),
    ] {
        assert_eq!(orders[&id].order_status, OrderStatus::Filled);
        assert_eq!(orders[&id].filled_qty, Quantity::from(size));
        assert_eq!(fills[&id].len(), 1);
        assert_eq!(fills[&id][0].trade_id.as_str(), trade);
        assert_eq!(fills[&id][0].last_qty, Quantity::from(size));
        assert_eq!(fills[&id][0].last_px, Price::from(price));
        assert_eq!(fills[&id][0].commission, Money::from("1.14 USD"));
    }

    if margin {
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[&instrument].len(), 1);
        assert_eq!(positions[&instrument][0].position_side, PositionSide::Long);
        assert_eq!(positions[&instrument][0].quantity, Quantity::from("2"));
    } else {
        assert!(positions.is_empty());
    }
}

#[rstest]
#[case::direct(true)]
#[case::unbounded(false)]
#[tokio::test]
async fn test_fill_reports_preserve_trade_copies_outside_bounded_mass_status(#[case] direct: bool) {
    let fixture: Value = serde_json::from_str(&load_test_fixture("http_fills.json")).unwrap();
    let fill = fixture["fills"][0].clone();
    let mut copy = fill.clone();
    copy["commission"] = json!("1.15");
    let responses = [
        ("/orders/historical/batch", json!({"orders": []})),
        ("/orders/historical/fills", json!({"fills": [fill, copy]})),
    ]
    .into_iter()
    .chain(active_order_pages(json!({"orders": []})));
    let mut venue = ReportsVenue::new(AccountType::Cash, responses).await;
    venue.load_spot();

    let fills = if direct {
        let cmd = GenerateFillReportsBuilder::default()
            .ts_init(UnixNanos::default())
            .start(Some(
                parse_rfc3339_timestamp("2024-01-01T00:00:00Z").unwrap(),
            ))
            .build()
            .unwrap();
        venue.client.generate_fill_reports(cmd).await.unwrap()
    } else {
        let status = venue
            .client
            .generate_mass_status(None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status.lookback_start(), None);
        status.fill_reports().into_values().flatten().collect()
    };

    assert_eq!(
        fills
            .iter()
            .map(|fill| (fill.trade_id.as_str(), fill.commission))
            .collect::<Vec<_>>(),
        [
            ("1111-11111-111111", Money::from("1.14 USD")),
            ("1111-11111-111111", Money::from("1.15 USD")),
        ],
    );
}

#[rstest]
#[case::missing_trade(false, false, None)]
#[case::newer_count_without_creation_time(true, false, None)]
#[case::zero_quantity(false, true, None)]
#[case::missing_quantity(false, false, Some("0.006"))]
#[tokio::test]
async fn test_bounded_mass_status_marks_missing_trades_for_in_window_order(
    #[case] newer_count: bool,
    #[case] zero_quantity: bool,
    #[case] filled_qty: Option<&str>,
) {
    let now = get_atomic_clock_realtime().get_time_ns();
    let fixture: Value = serde_json::from_str(&load_test_fixture("http_fills.json")).unwrap();
    let mut fill = fixture["fills"][0].clone();
    fill["order_id"] = json!(ORDER_ID);
    fill["trade_time"] = json!(now.to_datetime_utc().to_string());
    if zero_quantity {
        fill["size"] = json!("0");
    }

    let mut closed = order(CASH_PRODUCT, "SPOT", "FILLED", ORDER_ID);
    closed["created_time"] = json!(now.to_datetime_utc().to_string());
    closed["number_of_fills"] = json!(if zero_quantity || filled_qty.is_some() {
        "1"
    } else {
        "2"
    });

    if let Some(filled_qty) = filled_qty {
        closed["filled_size"] = json!(filled_qty);
        closed["order_configuration"]["limit_limit_gtc"]["base_size"] = json!(filled_qty);
    }

    let mut listed = closed.clone();
    if newer_count {
        listed["status"] = json!("OPEN");
        listed["side"] = json!("UNKNOWN_ORDER_SIDE");
        listed["number_of_fills"] = json!("1");
        closed.as_object_mut().unwrap().remove("created_time");
    }

    let responses = [
        ("/orders/historical/batch", json!({"orders": [listed]})),
        ("/orders/historical/venue-order-1", json!({"order": closed})),
        (
            "/orders/historical/fills",
            json!({"fills": [fill.clone(), fill]}),
        ),
    ]
    .into_iter()
    .chain(active_order_pages(json!({"orders": []})));
    let mut venue = ReportsVenue::new(AccountType::Cash, responses).await;
    venue.load_spot();

    let status = venue
        .client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();

    assert!(!status.reports_complete());
    let orders = status.order_reports();
    assert_eq!(orders.len(), 1);
    assert_eq!(
        orders[&VenueOrderId::from(ORDER_ID)].order_status,
        OrderStatus::Filled
    );
    assert_eq!(
        orders[&VenueOrderId::from(ORDER_ID)].filled_qty,
        Quantity::from(filled_qty.unwrap_or("0.001"))
    );
    let fills = status.fill_reports();
    let reported_trades = fills[&VenueOrderId::from(ORDER_ID)]
        .iter()
        .map(|fill| fill.trade_id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(reported_trades, ["1111-11111-111111"]);
    assert_eq!(
        fills[&VenueOrderId::from(ORDER_ID)][0].last_qty,
        Quantity::from(if zero_quantity { "0" } else { "0.005" }),
    );
}

#[rstest]
#[case::malformed_page(Value::Null, &[ORDER_ID])]
#[case::repeated_cursor(
    json!({
        "orders": [order(CASH_PRODUCT, "SPOT", "FILLED", "second-order")],
        "has_next": true,
        "cursor": "second",
    }),
    &[ORDER_ID, "second-order"],
)]
#[tokio::test]
async fn test_bounded_mass_status_retains_order_evidence_when_pagination_fails(
    #[case] second_response: Value,
    #[case] expected_orders: &[&str],
) {
    let query = form_urlencoded::Serializer::new(String::new())
        .append_pair(
            "start_date",
            &UnixNanos::default()
                .to_datetime_utc()
                .display_with_offset(Offset::UTC)
                .to_string(),
        )
        .finish();
    let first_page = format!("/orders/historical/batch?{query}");
    let second_page = format!("{first_page}&cursor=second");
    let responses = [
        (
            first_page.as_str(),
            json!({
                "orders": [order(CASH_PRODUCT, "SPOT", "FILLED", ORDER_ID)],
                "has_next": true,
                "cursor": "second"
            }),
        ),
        (second_page.as_str(), second_response),
        ("/orders/historical/fills", json!({"fills": []})),
    ]
    .into_iter()
    .chain(active_order_pages(json!({"orders": []})));
    let mut venue = ReportsVenue::new(AccountType::Cash, responses).await;
    venue.load_spot();

    let status = tokio::time::timeout(
        Duration::from_secs(5),
        venue.client.generate_mass_status(Some(50_000_000)),
    )
    .await
    .unwrap()
    .unwrap()
    .unwrap();

    assert_eq!(status.lookback_start(), Some(UnixNanos::default()));
    assert!(!status.reports_complete());
    let orders = status.order_reports();
    assert_eq!(orders.len(), expected_orders.len());

    for order_id in expected_orders {
        assert_eq!(
            orders[&VenueOrderId::from(*order_id)].order_status,
            OrderStatus::Filled
        );
    }

    let history_requests: Vec<_> = venue
        .requests
        .lock()
        .iter()
        .filter(|request| request.starts_with(&first_page))
        .cloned()
        .collect();
    assert_eq!(history_requests, [first_page, second_page]);
}

#[rstest]
#[case::in_window(true, false)]
#[case::stale_working_companion(false, false)]
#[case::stale_unmapped_working_companion(false, true)]
#[tokio::test]
async fn test_bounded_mass_status_marks_unmapped_terminal_overlap_incomplete(
    #[case] within_window: bool,
    #[case] malformed_companion: bool,
) {
    let mut open = order(CASH_PRODUCT, "SPOT", "OPEN", ORDER_ID);
    let path = "/orders/historical/venue-order-1";
    let mut fills = Vec::new();

    if within_window {
        let now = get_atomic_clock_realtime().get_time_ns();
        open["created_time"] = json!(now.to_datetime_utc().to_string());
    } else {
        let fixture: Value = serde_json::from_str(&load_test_fixture("http_fills.json")).unwrap();
        let mut fill = fixture["fills"][0].clone();
        fill["order_id"] = json!(ORDER_ID);
        fill["trade_time"] = json!(
            get_atomic_clock_realtime()
                .get_time_ns()
                .to_datetime_utc()
                .to_string()
        );
        fills.push(fill);
    }

    let mut closed = order(CASH_PRODUCT, "SPOT", "CANCELLED", ORDER_ID);
    closed.as_object_mut().unwrap().remove("created_time");
    closed["filled_size"] = json!("invalid");
    let mut active = active_order_pages(json!({"orders": [open.clone()]}));
    active[3].1 = json!({"orders": [closed]});

    if malformed_companion {
        open["filled_size"] = json!("invalid");
    }

    let responses = [
        ("/orders/historical/batch", json!({"orders": []})),
        ("/orders/historical/fills", json!({"fills": fills})),
        (path, json!({"order": open})),
    ]
    .into_iter()
    .chain(active);
    let mut venue = ReportsVenue::new(AccountType::Cash, responses).await;
    venue.load_spot();

    let status = venue
        .client
        .generate_mass_status(Some(60))
        .await
        .unwrap()
        .unwrap();

    assert!(status.order_reports().is_empty());
    assert!(!status.reports_complete());
    assert_eq!(
        status.lookback_start(),
        Some(status.ts_init.saturating_sub(DurationNanos::from_mins(60)))
    );
    assert_eq!(status.fill_reports().len(), usize::from(!within_window));
    assert_eq!(
        venue
            .requests
            .lock()
            .iter()
            .filter(|request| *request == path)
            .count(),
        usize::from(!within_window)
    );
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

    let (reports, complete) = venue
        .client
        .collect_fill_reports(&cmd, None, false)
        .await
        .unwrap();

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
#[case::repeated(&["next", "next"])]
#[case::cycle(&["next", "later", "next"])]
#[tokio::test]
async fn test_complete_fill_reports_reject_reused_pagination_cursor(
    #[case] cursors: &[&str],
    #[values(false, true)] mass_status: bool,
) {
    let path = "/orders/historical/fills?product_types=SPOT";
    let mut requests = vec![path.to_owned()];
    requests.extend(
        cursors[..cursors.len() - 1]
            .iter()
            .map(|cursor| format!("{path}&cursor={cursor}")),
    );
    let fixture: Value = serde_json::from_str(&load_test_fixture("http_fills.json")).unwrap();
    let fill = &fixture["fills"][0];
    let pages = requests.iter().map(String::as_str).zip(
        cursors
            .iter()
            .map(|cursor| json!({"fills": [fill], "cursor": cursor})),
    );
    let responses = [("/orders/historical/batch", json!({"orders": []}))]
        .into_iter()
        .chain(pages);
    let mut venue = ReportsVenue::new(AccountType::Cash, responses).await;
    venue.load_spot();
    let cmd = GenerateFillReportsBuilder::default()
        .ts_init(UnixNanos::default())
        .build()
        .unwrap();

    let error = tokio::time::timeout(Duration::from_secs(5), async {
        if mass_status {
            venue.client.generate_mass_status(None).await.unwrap_err()
        } else {
            venue.client.generate_fill_reports(cmd).await.unwrap_err()
        }
    })
    .await
    .expect("fill history pagination terminates");

    assert_eq!(
        error.to_string(),
        "Failed to fetch fills: decode error: Coinbase fill list cursor did not advance"
    );
    let actual: Vec<_> = venue
        .requests
        .lock()
        .iter()
        .filter(|request| request.starts_with(path))
        .cloned()
        .collect();
    assert_eq!(actual, requests);
}

#[rstest]
#[case::first_page(false)]
#[case::later_page(true)]
#[tokio::test]
async fn test_complete_fill_reports_reject_proof_required_page(
    #[case] later_page: bool,
    #[values(false, true)] mass_status: bool,
) {
    let path = "/orders/historical/fills?product_types=SPOT";
    let next = "/orders/historical/fills?product_types=SPOT&cursor=next";
    let [first, blocked] = fill_pages_requiring_proof(later_page);

    let mut venue = ReportsVenue::new(
        AccountType::Cash,
        [
            ("/orders/historical/batch", json!({"orders": []})),
            (path, first),
            (next, blocked),
        ],
    )
    .await;

    venue.load_spot();
    let cmd = GenerateFillReportsBuilder::default()
        .ts_init(UnixNanos::default())
        .build()
        .unwrap();

    let error = if mass_status {
        venue.client.generate_mass_status(None).await.unwrap_err()
    } else {
        venue.client.generate_fill_reports(cmd).await.unwrap_err()
    };

    assert_eq!(
        error.to_string(),
        "Failed to fetch fills: decode error: Coinbase fill list requires a proof token"
    );
    let requests = venue.requests.lock();
    let actual: Vec<_> = requests
        .iter()
        .filter(|request| request.starts_with("/orders/historical/fills"))
        .map(String::as_str)
        .collect();
    let mut expected = vec![path];
    expected.extend(later_page.then_some(next));
    assert_eq!(actual, expected);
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
            (next.as_str(), json!({"fills": [matched], "cursor": "next"})),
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
#[case::first_page(false)]
#[case::later_page(true)]
#[tokio::test]
async fn test_fill_history_rejects_proof_required_page(#[case] later_page: bool) {
    let path = "/orders/historical/fills";
    let next = "/orders/historical/fills?cursor=next";
    let [first, blocked] = fill_pages_requiring_proof(later_page);

    let venue =
        ReportsVenue::new(AccountType::Cash, [(path, first.clone()), (next, blocked)]).await;
    let http = &venue.client.http_client;
    let query = FillListQuery::default();

    let error = http.inner.fetch_all_fills(&query).await.unwrap_err();
    let report_error = http
        .request_fill_reports(venue.client.account_id(), None, None, None, None, None)
        .await
        .unwrap_err();

    assert!(matches!(error, CoinbaseHttpError::Decode(_)));
    assert_eq!(
        error.to_string(),
        "decode error: Coinbase fill list requires a proof token"
    );
    assert_eq!(
        report_error.to_string(),
        "Failed to fetch fills: decode error: Coinbase fill list requires a proof token"
    );
    let mut requests = vec![path];
    requests.extend(later_page.then_some(next));
    let mut expected = requests.repeat(2);
    assert_eq!(*venue.requests.lock(), expected);
    assert_eq!(http.get_fills("").await.unwrap(), first);

    venue.responses.lock().extend([
        (
            path.to_owned(),
            json!({"fills": [], "cursor": "next", "proof_token_required": false}),
        ),
        (next.to_owned(), json!({"fills": []})),
    ]);

    let reports = http
        .request_fill_reports(venue.client.account_id(), None, None, None, None, None)
        .await
        .unwrap();

    assert!(reports.is_empty());
    expected.extend([path, path, next]);
    assert_eq!(*venue.requests.lock(), expected);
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
    fill["trade_time"] = json!(
        get_atomic_clock_realtime()
            .get_time_ns()
            .to_datetime_utc()
            .to_string()
    );
    fill["commission"] = json!("9999999999999999999999999999");

    let mut venue = ReportsVenue::new(
        AccountType::Cash,
        [
            ("/orders/historical/batch", json!({"orders": []})),
            (
                "/orders/historical/fills",
                json!({"fills": [fill], "cursor": ""}),
            ),
        ]
        .into_iter()
        .chain(active_order_pages(json!({"orders": []}))),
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
#[case::incomplete_page("1.14", None, false)]
#[case::fatal_commission("9999999999999999999999999999", None, true)]
#[case::conflicting_commission("1.14", Some("1.141"), true)]
#[tokio::test]
async fn test_bounded_mass_status_validates_fills_on_malformed_page(
    #[case] commission: &str,
    #[case] copy_commission: Option<&str>,
    #[case] fatal: bool,
) {
    let fixture: Value = serde_json::from_str(&load_test_fixture("http_fills.json")).unwrap();
    let mut fill = fixture["fills"][0].clone();
    fill["trade_time"] = json!(
        get_atomic_clock_realtime()
            .get_time_ns()
            .to_datetime_utc()
            .to_string()
    );
    fill["commission"] = json!(commission);
    let mut malformed = fixture["fills"][1].clone();
    malformed.as_object_mut().unwrap().remove("trade_time");
    let mut rows = vec![malformed];

    if let Some(commission) = copy_commission {
        let mut copy = fill.clone();
        copy["commission"] = json!(commission);
        rows.push(copy);
    }

    rows.push(fill);

    let responses = [
        ("/orders/historical/batch", json!({"orders": []})),
        ("/orders/historical/fills", json!({"fills": rows})),
    ]
    .into_iter()
    .chain(active_order_pages(json!({"orders": []})));
    let mut venue = ReportsVenue::new(AccountType::Cash, responses).await;
    venue.load_spot();

    let result = venue.client.generate_mass_status(Some(60)).await;
    if fatal {
        let error = result.unwrap_err();

        if copy_commission.is_some() {
            assert_eq!(
                error.to_string(),
                "Conflicting Coinbase fill 1111-11111-111111 for order 0000-000000-000000",
            );
        } else {
            assert!(error.is::<CoinbaseFillCommissionError>());
        }
    } else {
        let status = result.unwrap().unwrap();
        assert!(!status.reports_complete());
        assert!(status.fill_reports().is_empty());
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

#[rstest]
#[tokio::test]
async fn test_bounded_startup_mass_status_reports_older_open_and_queued_orders() {
    let mut pages = active_order_pages(json!({"orders": [
        order(CASH_PRODUCT, "SPOT", "OPEN", "working"),
        order("ETH-USD", "SPOT", "OPEN", "excluded"),
    ]}));
    pages[2].1 = json!({"orders": [order(CASH_PRODUCT, "SPOT", "QUEUED", "queued")]});
    let responses = [
        ("/orders/historical/batch", json!({"orders": []})),
        ("/orders/historical/fills", json!({"fills": []})),
    ]
    .into_iter()
    .chain(pages);
    let mut venue = ReportsVenue::new(AccountType::Cash, responses).await;
    venue.load_spot();

    let status = venue
        .client
        .generate_startup_mass_status(Some(60), &[instrument_id(CASH_PRODUCT)])
        .await
        .unwrap()
        .unwrap();

    let reports = status.order_reports();
    assert_eq!(
        reports.keys().copied().collect::<Vec<_>>(),
        [VenueOrderId::from("working"), VenueOrderId::from("queued")]
    );
    assert_eq!(
        reports[&VenueOrderId::from("working")].ts_accepted,
        parse_rfc3339_timestamp("2021-05-31T09:59:59Z").unwrap()
    );
    assert_eq!(
        reports[&VenueOrderId::from("queued")].order_status,
        OrderStatus::Accepted
    );
}

pub(super) fn order(product_id: &str, product_type: &str, status: &str, order_id: &str) -> Value {
    let envelope: Value = serde_json::from_str(&load_test_fixture("http_order.json")).unwrap();
    let mut order = envelope["order"].clone();
    order["product_id"] = json!(product_id);
    order["product_type"] = json!(product_type);
    order["status"] = json!(status);
    order["order_id"] = json!(order_id);
    order["client_order_id"] = json!(CLIENT_ORDER_ID);
    order
}

pub(super) fn active_order_pages(open: Value) -> [(&'static str, Value); 5] {
    let mut open = Some(open);
    ACTIVE_ORDER_PATHS.map(|path| (path, open.take().unwrap_or_else(|| json!({"orders": []}))))
}

fn fill_pages_requiring_proof(later_page: bool) -> [Value; 2] {
    let blocked = json!({"fills": [], "cursor": "blocked", "proof_token_required": true});

    let first = if later_page {
        let fixture: Value = serde_json::from_str(&load_test_fixture("http_fills.json")).unwrap();
        json!({"fills": [fixture["fills"][0]], "cursor": "next"})
    } else {
        blocked.clone()
    };

    [first, blocked]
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
