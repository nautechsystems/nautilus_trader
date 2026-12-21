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

use std::{
    collections::HashMap,
    fmt::Debug,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    Router,
    http::{HeaderMap, Method, StatusCode, Uri},
    routing::{any, get},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use nautilus_binance::{
    common::{
        consts::{BINANCE_NAUTILUS_FUTURES_BROKER_ID, BINANCE_NAUTILUS_SPOT_BROKER_ID},
        credential::SigningCredential,
        encoder::encode_broker_id,
        enums::{
            BinanceAlgoStatus, BinanceAlgoType, BinanceEnvironment, BinanceFuturesOrderType,
            BinancePositionSide, BinancePriceMatch, BinanceProductType,
            BinanceSelfTradePreventionMode, BinanceSide, BinanceTimeInForce, BinanceWorkingType,
        },
    },
    futures::http::{
        client::{BinanceFuturesHttpClient, BinanceRawFuturesHttpClient},
        error::BinanceFuturesHttpError,
        models::BatchOrderResult,
        query::{
            BatchCancelItem, BatchModifyItem, BinanceAlgoOrderQueryParams, BinanceCancelOrderParams,
        },
    },
    papi::http::{
        BinancePapiHttpError, BinancePapiHttpResult, BinanceRawPapiHttpClient,
        models::{
            BinancePapiAccountInfo, BinancePapiBalanceResponse, BinancePapiCmAccount,
            BinancePapiCmAccountTrade, BinancePapiCmOrder, BinancePapiCmPositionRisk,
            BinancePapiFuturesAlgoOrder, BinancePapiMarginAccountOrder,
            BinancePapiMarginAccountTrade, BinancePapiMarginForceOrder,
            BinancePapiMarginForceOrdersResponse, BinancePapiUmAccount, BinancePapiUmAccountTrade,
            BinancePapiUmAccountV2, BinancePapiUmOrder, BinancePapiUmPositionRisk,
        },
    },
    spot::{
        enums::BinanceSpotOrderType,
        http::{client::BinanceRawSpotHttpClient, error::BinanceSpotHttpError},
    },
};
use nautilus_model::{identifiers::ClientOrderId, instruments::Instrument, types::Price};
use parking_lot::Mutex;
use rstest::{fixture, rstest};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde::de::DeserializeOwned;
use serde_json::value::RawValue;
use ustr::Ustr;

const PAPI_ACCOUNT_DECIMAL_ERRORS: [&str; 2] = ["high precision", "expected a string"];

#[rstest]
#[case::spot(BinanceProductType::Spot)]
#[case::usdm(BinanceProductType::UsdM)]
#[case::coinm(BinanceProductType::CoinM)]
#[tokio::test]
async fn test_signed_query_assembly(
    #[case] product: BinanceProductType,
    #[values(false, true)] ed25519: bool,
) {
    let captured = Arc::new(Mutex::new(Vec::new()));
    let requests = captured.clone();
    let app = Router::new().fallback(get(move |uri: Uri, headers: HeaderMap| {
        let requests = requests.clone();
        async move {
            requests.lock().push((uri, headers));
            include_str!("../../test_data/spot/http_json/ping_response.json")
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let secret = if ed25519 {
        let mut der = vec![
            0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22,
            0x04, 0x20,
        ];
        der.extend_from_slice(&[0xab_u8; 32]);
        STANDARD.encode(der)
    } else {
        "test-secret".to_string()
    };
    let credential = SigningCredential::new("test-key".to_string(), secret.clone());
    let params = [("symbol", "BTCUSDT"), ("origClientOrderId", "a b+/=")];
    let before = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis();

    if product == BinanceProductType::Spot {
        let client = BinanceRawSpotHttpClient::new_with_json_responses(
            BinanceEnvironment::Live,
            Some("test-key".to_string()),
            Some(secret),
            Some(url),
            Some(4321),
            Some(5),
            None,
            true,
        )
        .unwrap();
        client.get_signed("order", Some(&params)).await.unwrap();
    } else {
        let client = BinanceRawFuturesHttpClient::new(
            product,
            BinanceEnvironment::Live,
            Some("test-key".to_string()),
            Some(secret),
            Some(url),
            Some(4321),
            Some(5),
            None,
        )
        .unwrap();
        client
            .get::<_, serde_json::Value>("order", Some(&params), true, false)
            .await
            .unwrap();
    }
    let after = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis();
    server.abort();
    let requests = captured.lock();
    assert_eq!(requests.len(), 1);
    let (uri, headers) = &requests[0];
    let (signed, signature) = uri.query().unwrap().rsplit_once("&signature=").unwrap();
    let prefix = "symbol=BTCUSDT&origClientOrderId=a+b%2B%2F%3D&timestamp=";
    let timestamp = signed
        .strip_prefix(prefix)
        .unwrap()
        .strip_suffix("&recvWindow=4321")
        .unwrap()
        .parse::<u128>()
        .unwrap();
    let expected_signature =
        serde_urlencoded::to_string([("signature", credential.sign(signed))]).unwrap();

    assert!(timestamp >= before && timestamp <= after);
    assert_eq!(headers.get("X-MBX-APIKEY").unwrap(), "test-key");
    assert_eq!(format!("signature={signature}"), expected_signature);
    assert_eq!(credential.is_ed25519(), ed25519);
    assert_eq!(
        uri.path(),
        match product {
            BinanceProductType::Spot => "/api/v3/order",
            BinanceProductType::UsdM => "/fapi/v1/order",
            BinanceProductType::CoinM => "/dapi/v1/order",
            _ => unreachable!(),
        }
    );
}

#[fixture]
fn account_decimal_edge_cases() -> HashMap<&'static str, &'static RawValue> {
    serde_json::from_str(include_str!(
        "../../test_data/papi/http_json/account_decimal_edge_cases.json"
    ))
    .unwrap()
}

#[rstest]
#[case::list(
    None,
    include_str!("../../test_data/papi/http_json/balance_list_response.json"),
    "balance_list"
)]
#[case::single(
    Some(&[("asset", "USDT")] as &[_]),
    include_str!("../../test_data/papi/http_json/balance_single_response.json"),
    "balance_single"
)]
#[tokio::test]
async fn test_signed_papi_balance(
    #[case] params: Option<&[(&str, &str)]>,
    #[case] body: &'static str,
    #[case] fixture: &str,
    account_decimal_edge_cases: HashMap<&'static str, &'static RawValue>,
) {
    assert_signed_papi_account_response::<BinancePapiBalanceResponse>(
        "/papi/v1/balance",
        params,
        body,
        &account_decimal_edge_cases,
        &[fixture],
        ["did not match any variant"; 2],
    )
    .await;
}

#[rstest]
#[tokio::test]
async fn test_signed_papi_account_information(
    account_decimal_edge_cases: HashMap<&'static str, &'static RawValue>,
) {
    assert_signed_papi_account_response::<BinancePapiAccountInfo>(
        "/papi/v1/account",
        None,
        include_str!("../../test_data/papi/http_json/account_information_response.json"),
        &account_decimal_edge_cases,
        &["account"],
        PAPI_ACCOUNT_DECIMAL_ERRORS,
    )
    .await;
}

#[rstest]
#[tokio::test]
async fn test_signed_papi_um_account_v1(
    account_decimal_edge_cases: HashMap<&'static str, &'static RawValue>,
) {
    assert_signed_papi_account_response::<BinancePapiUmAccount>(
        "/papi/v1/um/account",
        None,
        include_str!("../../test_data/papi/http_json/um_account_detail_v1_response.json"),
        &account_decimal_edge_cases,
        &["futures_asset", "um_position"],
        PAPI_ACCOUNT_DECIMAL_ERRORS,
    )
    .await;
}

#[rstest]
#[tokio::test]
async fn test_signed_papi_um_account_v2(
    account_decimal_edge_cases: HashMap<&'static str, &'static RawValue>,
) {
    assert_signed_papi_account_response::<BinancePapiUmAccountV2>(
        "/papi/v2/um/account",
        None,
        include_str!("../../test_data/papi/http_json/um_account_detail_v2_response.json"),
        &account_decimal_edge_cases,
        &["futures_asset", "um_position_v2"],
        PAPI_ACCOUNT_DECIMAL_ERRORS,
    )
    .await;
}

#[rstest]
#[tokio::test]
async fn test_signed_papi_cm_account(
    account_decimal_edge_cases: HashMap<&'static str, &'static RawValue>,
) {
    assert_signed_papi_account_response::<BinancePapiCmAccount>(
        "/papi/v1/cm/account",
        None,
        include_str!("../../test_data/papi/http_json/cm_account_detail_response.json"),
        &account_decimal_edge_cases,
        &["futures_asset", "cm_position"],
        PAPI_ACCOUNT_DECIMAL_ERRORS,
    )
    .await;
}

async fn assert_signed_papi_account_response<T: DeserializeOwned + Debug + PartialEq>(
    path: &str,
    params: Option<&[(&str, &str)]>,
    body: &'static str,
    fixtures: &HashMap<&str, &'static RawValue>,
    cases: &[&str],
    messages: [&str; 2],
) {
    let response = get_signed_papi::<T>(path, params, body).await.unwrap();
    let expected: T = serde_json::from_str(body).unwrap();

    assert_eq!(response, expected);

    for case in cases {
        for (suffix, message) in ["inexact", "numeric"].into_iter().zip(messages) {
            let name = format!("{case}_{suffix}");
            let body = fixtures[name.as_str()].get();
            let e = get_signed_papi::<T>(path, params, body).await.unwrap_err();

            let BinancePapiHttpError::JsonError(actual) = e else {
                panic!("Expected JSON error for {name}, received {e:?}");
            };

            assert!(actual.contains(message), "{name}: {actual}");
        }
    }
}

#[rstest]
#[tokio::test]
async fn test_signed_papi_um_position_risk() {
    let positions: Vec<BinancePapiUmPositionRisk> = get_signed_papi(
        "/papi/v1/um/positionRisk",
        None,
        include_str!("../../test_data/papi/http_json/um_position_risk_response.json"),
    )
    .await
    .unwrap();

    assert_eq!(
        positions,
        [BinancePapiUmPositionRisk {
            symbol: Ustr::from("ETHUSDT"),
            position_side: Ustr::from("BOTH"),
            position_amt: Some(dec!(-1.250000000000000001)),
            entry_price: Some(dec!(1731.125)),
            mark_price: Some(dec!(1728.000000000000000003)),
            unrealized_profit: Some(dec!(3.90625)),
            liquidation_price: Some(dec!(1856.275)),
            leverage: Some(dec!(8)),
            notional: Some(dec!(-2160.000000000000001)),
            max_notional_value: Some(dec!(47500)),
            update_time: Some(1_730_712_345_678),
        }]
    );
}

#[rstest]
#[tokio::test]
async fn test_signed_papi_cm_position_risk() {
    let positions: Vec<BinancePapiCmPositionRisk> = get_signed_papi(
        "/papi/v1/cm/positionRisk",
        None,
        include_str!("../../test_data/papi/http_json/cm_position_risk_response.json"),
    )
    .await
    .unwrap();

    assert_eq!(
        positions,
        [
            BinancePapiCmPositionRisk {
                symbol: Ustr::from("ETHUSD_PERP"),
                position_side: Ustr::from("LONG"),
                position_amt: Some(dec!(17)),
                entry_price: Some(dec!(1852.0625)),
                mark_price: Some(dec!(1778.125)),
                unrealized_profit: Some(dec!(-0.006781234567890123)),
                liquidation_price: Some(dec!(1514.75)),
                leverage: Some(dec!(12)),
                notional_value: Some(dec!(0.095606231987654321)),
                max_qty: Some(dec!(125.5)),
                update_time: Some(1_730_723_456_789),
            },
            BinancePapiCmPositionRisk {
                symbol: Ustr::from("ETHUSD_PERP"),
                position_side: Ustr::from("SHORT"),
                position_amt: Some(dec!(-9)),
                entry_price: Some(dec!(1761.375)),
                mark_price: Some(dec!(1778.125)),
                unrealized_profit: Some(dec!(-0.0004765)),
                liquidation_price: Some(Decimal::ZERO),
                leverage: Some(dec!(12)),
                notional_value: Some(dec!(-0.050614284)),
                max_qty: Some(dec!(125.5)),
                update_time: Some(1_730_734_567_890),
            },
        ]
    );
}

#[rstest]
#[tokio::test]
async fn test_signed_papi_um_order() {
    let order: BinancePapiUmOrder = get_signed_papi(
        "/papi/v1/um/order",
        Some(&[("symbol", "SOLUSDT"), ("origClientOrderId", "um-gtd-49")]),
        include_str!("../../test_data/papi/http_json/um_order_response.json"),
    )
    .await
    .unwrap();

    assert_eq!(
        order,
        BinancePapiUmOrder {
            symbol: Ustr::from("SOLUSDT"),
            order_id: 9_007_199_254_741_049,
            client_order_id: "um-gtd-49".to_string(),
            orig_qty: dec!(20.125),
            executed_qty: dec!(4.375),
            cum_quote: dec!(701.640625000000000001),
            price: dec!(160.875),
            avg_price: dec!(160.375),
            side: BinanceSide::Buy,
            position_side: Ustr::from("BOTH"),
            status: Ustr::from("PARTIALLY_FILLED"),
            time_in_force: Ustr::from("GTD"),
            order_type: Ustr::from("LIMIT"),
            orig_type: Ustr::from("STOP"),
            reduce_only: true,
            self_trade_prevention_mode: Some(Ustr::from("EXPIRE_MAKER")),
            good_till_date: Some(1_790_000_997_000),
            price_match: Some(Ustr::from("QUEUE_5")),
            time: 1_790_000_049_537,
            update_time: 1_790_000_054_928,
        },
    );
}

#[rstest]
#[tokio::test]
async fn test_signed_papi_cm_order() {
    let order: BinancePapiCmOrder = get_signed_papi(
        "/papi/v1/cm/order",
        Some(&[("symbol", "ETHUSD_PERP"), ("orderId", "9007199254741051")]),
        include_str!("../../test_data/papi/http_json/cm_order_response.json"),
    )
    .await
    .unwrap();

    assert_eq!(
        order,
        BinancePapiCmOrder {
            symbol: Ustr::from("ETHUSD_PERP"),
            order_id: 9_007_199_254_741_051,
            client_order_id: "cm-order-51".to_string(),
            pair: Ustr::from("ETHUSD"),
            orig_qty: dec!(14),
            executed_qty: dec!(7),
            cum_base: dec!(0.022507528393490001),
            price: dec!(3110.25),
            avg_price: dec!(3110.07),
            side: BinanceSide::Buy,
            position_side: Ustr::from("LONG"),
            status: Ustr::from("PARTIALLY_FILLED"),
            time_in_force: Ustr::from("GTC"),
            order_type: Ustr::from("LIMIT"),
            orig_type: Ustr::from("TAKE_PROFIT"),
            reduce_only: false,
            time: 1_790_000_051_842,
            update_time: 1_790_000_052_906,
        },
    );
}

#[rstest]
#[tokio::test]
async fn test_signed_papi_margin_account_order() {
    let order: BinancePapiMarginAccountOrder = get_signed_papi(
        "/papi/v1/margin/order",
        Some(&[("symbol", "BNBFDUSD"), ("orderId", "9007199254741043")]),
        include_str!("../../test_data/papi/http_json/margin_account_order_response.json"),
    )
    .await
    .unwrap();

    assert_eq!(
        order,
        BinancePapiMarginAccountOrder {
            symbol: Ustr::from("BNBFDUSD"),
            order_id: 9_007_199_254_741_043,
            client_order_id: "margin-iceberg-43".to_string(),
            orig_qty: dec!(1.25),
            executed_qty: dec!(0.500000000000000001),
            cumulative_quote_qty: dec!(312.625),
            iceberg_qty: Some(dec!(0.125)),
            price: dec!(625.25),
            stop_price: Some(dec!(621.75)),
            side: BinanceSide::Sell,
            status: Ustr::from("EXPIRED_IN_MATCH"),
            time_in_force: Ustr::from("GTC"),
            order_type: Ustr::from("STOP_LOSS_LIMIT"),
            is_working: false,
            account_id: Some(50_043),
            self_trade_prevention_mode: Some(Ustr::from("EXPIRE_TAKER")),
            prevented_match_id: Some("9007199254741099".to_string()),
            prevented_qty: Some(dec!(0.750000000000000002)),
            time: 1_790_000_043_126,
            update_time: 1_790_000_044_239,
        },
    );
}

#[fixture]
fn order_query_edge_cases() -> HashMap<&'static str, &'static RawValue> {
    serde_json::from_str(include_str!(
        "../../test_data/papi/http_json/order_query_edge_cases.json"
    ))
    .unwrap()
}

#[rstest]
#[tokio::test]
async fn test_signed_papi_um_order_without_metadata(
    order_query_edge_cases: HashMap<&'static str, &'static RawValue>,
) {
    let order: BinancePapiUmOrder = get_signed_papi(
        "/papi/v1/um/order",
        Some(&[("symbol", "SOLUSDT"), ("orderId", "9007199254741047")]),
        order_query_edge_cases["um_without_metadata"].get(),
    )
    .await
    .unwrap();

    assert_eq!(order.self_trade_prevention_mode, None);
    assert_eq!(order.good_till_date, None);
    assert_eq!(order.price_match, None);
}

#[rstest]
#[case::literal_null("literal_null", dec!(-1.250000000000000001), false)]
#[case::json_null("json_null", Decimal::ZERO, true)]
#[case::omitted("omitted", dec!(2.75), true)]
#[tokio::test]
async fn test_signed_papi_margin_account_order_without_prevention_values(
    order_query_edge_cases: HashMap<&'static str, &'static RawValue>,
    #[case] name: &str,
    #[case] cumulative_quote_qty: Decimal,
    #[case] is_working: bool,
) {
    let order: BinancePapiMarginAccountOrder = get_signed_papi(
        "/papi/v1/margin/order",
        Some(&[
            ("symbol", "BNBFDUSD"),
            ("origClientOrderId", "margin-sparse-41"),
        ]),
        order_query_edge_cases[name].get(),
    )
    .await
    .unwrap();

    assert_eq!(order.cumulative_quote_qty, cumulative_quote_qty);
    assert_eq!(order.is_working, is_working);
    assert_eq!(order.iceberg_qty, None);
    assert_eq!(order.stop_price, None);
    assert_eq!(order.account_id, None);
    assert_eq!(order.self_trade_prevention_mode, None);
    assert_eq!(order.prevented_match_id, None);
    assert_eq!(order.prevented_qty, None);
}

#[rstest]
#[case::missing_order_id("missing_order_id", "missing field `orderId`")]
#[case::empty_order_list("empty_order_list", "invalid length 0")]
#[case::numeric_qty("numeric_prevented_qty", "expected a string")]
#[case::excess_precision("inexact_prevented_qty", "high precision")]
#[tokio::test]
async fn test_signed_papi_margin_account_order_rejects_malformed_response(
    order_query_edge_cases: HashMap<&'static str, &'static RawValue>,
    #[case] name: &str,
    #[case] expected: &str,
) {
    let e = get_signed_papi::<BinancePapiMarginAccountOrder>(
        "/papi/v1/margin/order",
        Some(&[
            ("symbol", "BNBFDUSD"),
            ("origClientOrderId", "margin-sparse-41"),
        ]),
        order_query_edge_cases[name].get(),
    )
    .await
    .unwrap_err();

    let BinancePapiHttpError::JsonError(message) = e else {
        panic!("Expected JSON error, received {e:?}");
    };

    assert!(message.contains(expected), "{message}");
}

#[rstest]
#[case::um(
    "/papi/v1/um/algo/algoOrder",
    ("algoId", "9007199254740997"),
    include_str!("../../test_data/papi/http_json/um_algo_order_response.json"),
    expected_papi_um_algo_order(),
)]
#[case::cm(
    "/papi/v1/cm/algo/algoOrder",
    ("clientAlgoId", "btc-perp-trigger-67"),
    include_str!("../../test_data/papi/http_json/cm_algo_order_response.json"),
    expected_papi_cm_algo_order(),
)]
#[tokio::test]
async fn test_signed_papi_algo_order(
    #[case] path: &str,
    #[case] param: (&str, &str),
    #[case] body: &'static str,
    #[case] expected: BinancePapiFuturesAlgoOrder,
) {
    let order: BinancePapiFuturesAlgoOrder =
        get_signed_papi(path, Some(&[param]), body).await.unwrap();

    assert_eq!(order, expected);
}

#[rstest]
#[case::um_open(
    "/papi/v1/um/algo/openAlgoOrders",
    include_str!("../../test_data/papi/http_json/um_open_algo_orders_response.json"),
    BinancePapiFuturesAlgoOrder {
        algo_status: BinanceAlgoStatus::New,
        actual_price: None,
        self_trade_prevention_mode: None,
        price_match: None,
        update_time: 1_783_123_101_007,
        ..expected_papi_um_algo_order()
    },
)]
#[case::cm_open(
    "/papi/v1/cm/algo/openAlgoOrders",
    include_str!("../../test_data/papi/http_json/cm_open_algo_orders_response.json"),
    BinancePapiFuturesAlgoOrder {
        algo_status: BinanceAlgoStatus::New,
        actual_order_id: None,
        actual_price: None,
        update_time: 1_783_299_101_009,
        trigger_time: 0,
        good_till_date: None,
        ..expected_papi_cm_algo_order()
    },
)]
#[case::um_history(
    "/papi/v1/um/algo/allAlgoOrders",
    include_str!("../../test_data/papi/http_json/um_all_algo_orders_response.json"),
    BinancePapiFuturesAlgoOrder {
        algo_id: 9_007_199_254_741_001,
        client_algo_id: "eth-close-304".to_string(),
        order_type: BinanceFuturesOrderType::StopMarket,
        position_side: BinancePositionSide::Both,
        time_in_force: BinanceTimeInForce::Gtc,
        quantity: Decimal::ZERO,
        price: Decimal::ZERO,
        close_position: true,
        create_time: 1_783_123_103_011,
        update_time: 1_783_123_104_670,
        good_till_date: Some(0),
        ..expected_papi_um_algo_order()
    },
)]
#[case::cm_history(
    "/papi/v1/cm/algo/allAlgoOrders",
    include_str!("../../test_data/papi/http_json/cm_all_algo_orders_response.json"),
    BinancePapiFuturesAlgoOrder {
        algo_status: BinanceAlgoStatus::Finished,
        update_time: 1_783_299_194_123,
        ..expected_papi_cm_algo_order()
    },
)]
#[tokio::test]
async fn test_signed_papi_algo_order_list(
    #[case] path: &str,
    #[case] body: &'static str,
    #[case] expected: BinancePapiFuturesAlgoOrder,
) {
    let params = [("symbol", expected.symbol.as_str())];
    let orders: Vec<BinancePapiFuturesAlgoOrder> =
        get_signed_papi(path, Some(&params), body).await.unwrap();

    assert_eq!(orders, [expected]);
}

#[fixture]
fn algo_order_query_edge_cases() -> HashMap<&'static str, &'static RawValue> {
    serde_json::from_str(include_str!(
        "../../test_data/papi/http_json/algo_order_query_edge_cases.json"
    ))
    .unwrap()
}

#[rstest]
#[case::um_open("/papi/v1/um/algo/openAlgoOrders", "ETHUSDT")]
#[case::cm_open("/papi/v1/cm/algo/openAlgoOrders", "BTCUSD_PERP")]
#[case::um_history("/papi/v1/um/algo/allAlgoOrders", "ETHUSDT")]
#[case::cm_history("/papi/v1/cm/algo/allAlgoOrders", "BTCUSD_PERP")]
#[tokio::test]
async fn test_signed_papi_algo_order_list_accepts_empty_response(
    algo_order_query_edge_cases: HashMap<&'static str, &'static RawValue>,
    #[case] path: &str,
    #[case] symbol: &str,
) {
    let orders: Vec<BinancePapiFuturesAlgoOrder> = get_signed_papi(
        path,
        Some(&[("symbol", symbol)]),
        algo_order_query_edge_cases["empty"].get(),
    )
    .await
    .unwrap();

    assert!(orders.is_empty());
}

#[rstest]
#[case::array("empty", "invalid length 0")]
#[case::missing_algo_id("missing_algo_id", "missing field `algoId`")]
#[case::numeric_quantity("numeric_quantity", "expected a string")]
#[case::inexact_actual_price("inexact_actual_price", "high precision")]
#[case::invalid_child_id("invalid_child_id", "Invalid PAPI child order ID")]
#[tokio::test]
async fn test_signed_papi_algo_order_rejects_malformed_response(
    algo_order_query_edge_cases: HashMap<&'static str, &'static RawValue>,
    #[case] name: &str,
    #[case] expected: &str,
) {
    let e = get_signed_papi::<BinancePapiFuturesAlgoOrder>(
        "/papi/v1/um/algo/algoOrder",
        Some(&[("algoId", "9007199254740997")]),
        algo_order_query_edge_cases[name].get(),
    )
    .await
    .unwrap_err();

    let BinancePapiHttpError::JsonError(message) = e else {
        panic!("Expected JSON error, received {e:?}");
    };

    assert!(message.contains(expected), "{message}");
}

#[tokio::test]
async fn test_signed_papi_algo_order_list_rejects_object_response() {
    let e = get_signed_papi::<Vec<BinancePapiFuturesAlgoOrder>>(
        "/papi/v1/cm/algo/allAlgoOrders",
        Some(&[("symbol", "BTCUSD_PERP")]),
        include_str!("../../test_data/papi/http_json/cm_algo_order_response.json"),
    )
    .await
    .unwrap_err();

    let BinancePapiHttpError::JsonError(message) = e else {
        panic!("Expected JSON error, received {e:?}");
    };

    assert!(message.contains("expected a sequence"), "{message}");
}

fn expected_papi_um_algo_order() -> BinancePapiFuturesAlgoOrder {
    BinancePapiFuturesAlgoOrder {
        algo_id: 9_007_199_254_740_997,
        client_algo_id: "eth-stop-271".to_string(),
        algo_type: BinanceAlgoType::Conditional,
        order_type: BinanceFuturesOrderType::Stop,
        symbol: Ustr::from("ETHUSDT"),
        side: BinanceSide::Buy,
        position_side: BinancePositionSide::Short,
        time_in_force: BinanceTimeInForce::Gtd,
        quantity: dec!(0.072),
        algo_status: BinanceAlgoStatus::Canceled,
        actual_order_id: None,
        actual_price: Some(Decimal::ZERO),
        trigger_price: dec!(2175.12),
        price: dec!(2175.17),
        self_trade_prevention_mode: Some(BinanceSelfTradePreventionMode::ExpireBoth),
        working_type: BinanceWorkingType::MarkPrice,
        price_match: Some(BinancePriceMatch::None),
        close_position: false,
        price_protect: true,
        reduce_only: false,
        create_time: 1_783_123_101_007,
        update_time: 1_783_123_102_781,
        trigger_time: 0,
        good_till_date: Some(1_783_124_101_000),
    }
}

fn expected_papi_cm_algo_order() -> BinancePapiFuturesAlgoOrder {
    BinancePapiFuturesAlgoOrder {
        algo_id: 9_007_199_254_741_153,
        client_algo_id: "btc-perp-trigger-67".to_string(),
        algo_type: BinanceAlgoType::Conditional,
        order_type: BinanceFuturesOrderType::TakeProfit,
        symbol: Ustr::from("BTCUSD_PERP"),
        side: BinanceSide::Sell,
        position_side: BinancePositionSide::Both,
        time_in_force: BinanceTimeInForce::Gtc,
        quantity: dec!(17),
        algo_status: BinanceAlgoStatus::Triggered,
        actual_order_id: Some(9_007_199_254_741_197),
        actual_price: Some(dec!(61948.123456789012345678)),
        trigger_price: dec!(61942.7),
        price: Decimal::ZERO,
        self_trade_prevention_mode: Some(BinanceSelfTradePreventionMode::ExpireTaker),
        working_type: BinanceWorkingType::ContractPrice,
        price_match: Some(BinancePriceMatch::Opponent5),
        close_position: false,
        price_protect: false,
        reduce_only: true,
        create_time: 1_783_299_101_009,
        update_time: 1_783_299_174_141,
        trigger_time: 1_783_299_174_127,
        good_till_date: Some(0),
    }
}

#[rstest]
#[tokio::test]
async fn test_signed_papi_um_force_orders() {
    let orders: Vec<BinancePapiUmOrder> = get_signed_papi(
        "/papi/v1/um/forceOrders",
        Some(&[
            ("symbol", "ETHUSDT"),
            ("autoCloseType", "LIQUIDATION"),
            ("startTime", "1790810400000"),
            ("endTime", "1790810800000"),
            ("limit", "17"),
        ]),
        include_str!("../../test_data/papi/http_json/um_force_orders_response.json"),
    )
    .await
    .unwrap();

    assert_eq!(
        orders,
        [BinancePapiUmOrder {
            symbol: Ustr::from("ETHUSDT"),
            order_id: 9_007_199_254_741_117,
            client_order_id: "autoclose-1790810400123000023".to_string(),
            orig_qty: dec!(0.081),
            executed_qty: dec!(0.034),
            cum_quote: dec!(123.241500000000000019),
            price: dec!(3625.50),
            avg_price: dec!(3624.75),
            side: BinanceSide::Buy,
            position_side: Ustr::from("BOTH"),
            status: Ustr::from("EXPIRED"),
            time_in_force: Ustr::from("IOC"),
            order_type: Ustr::from("LIMIT"),
            orig_type: Ustr::from("LIMIT"),
            reduce_only: true,
            self_trade_prevention_mode: None,
            good_till_date: None,
            price_match: None,
            time: 1_790_810_400_126,
            update_time: 1_790_810_400_158,
        }],
    );
}

#[rstest]
#[tokio::test]
async fn test_signed_papi_cm_force_orders() {
    let orders: Vec<BinancePapiCmOrder> = get_signed_papi(
        "/papi/v1/cm/forceOrders",
        Some(&[
            ("symbol", "ETHUSD_PERP"),
            ("startTime", "1790810405000"),
            ("endTime", "1790810850000"),
            ("limit", "29"),
        ]),
        include_str!("../../test_data/papi/http_json/cm_force_orders_response.json"),
    )
    .await
    .unwrap();

    assert_eq!(
        orders,
        [BinancePapiCmOrder {
            symbol: Ustr::from("ETHUSD_PERP"),
            order_id: 9_007_199_254_741_129,
            client_order_id: "autoclose-1790810460226000037".to_string(),
            pair: Ustr::from("ETHUSD"),
            orig_qty: dec!(11),
            executed_qty: dec!(5),
            cum_base: dec!(0.013840830449826989),
            price: dec!(3611.25),
            avg_price: dec!(3612.50),
            side: BinanceSide::Sell,
            position_side: Ustr::from("LONG"),
            status: Ustr::from("EXPIRED"),
            time_in_force: Ustr::from("IOC"),
            order_type: Ustr::from("LIMIT"),
            orig_type: Ustr::from("LIMIT"),
            reduce_only: false,
            time: 1_790_810_460_229,
            update_time: 1_790_810_460_271,
        }],
    );
}

#[rstest]
#[tokio::test]
async fn test_signed_papi_margin_force_orders() {
    let page: BinancePapiMarginForceOrdersResponse = get_signed_papi(
        "/papi/v1/margin/forceOrders",
        Some(&[
            ("startTime", "1790810450000"),
            ("endTime", "1790810900000"),
            ("current", "3"),
            ("size", "23"),
        ]),
        include_str!("../../test_data/papi/http_json/margin_force_orders_response.json"),
    )
    .await
    .unwrap();

    assert_eq!(
        page,
        BinancePapiMarginForceOrdersResponse {
            rows: vec![BinancePapiMarginForceOrder {
                symbol: Some(Ustr::from("LTCETH")),
                order_id: Some(9_007_199_254_741_151),
                qty: dec!(3.625),
                executed_qty: dec!(2.375000000000000019),
                price: dec!(0.01843009),
                avg_price: dec!(0.01844237),
                side: BinanceSide::Sell,
                time_in_force: Ustr::from("GTC"),
                updated_time: 1_790_810_654_137,
            }],
            total: 47,
        },
    );
}

#[fixture]
fn force_order_edge_cases() -> HashMap<&'static str, &'static RawValue> {
    serde_json::from_str(include_str!(
        "../../test_data/papi/http_json/force_order_edge_cases.json"
    ))
    .unwrap()
}

#[rstest]
#[tokio::test]
async fn test_signed_papi_um_force_orders_empty(
    force_order_edge_cases: HashMap<&'static str, &'static RawValue>,
) {
    let orders: Vec<BinancePapiUmOrder> = get_signed_papi(
        "/papi/v1/um/forceOrders",
        None,
        force_order_edge_cases["empty_futures"].get(),
    )
    .await
    .unwrap();

    assert_eq!(orders, []);
}

#[rstest]
#[tokio::test]
async fn test_signed_papi_cm_force_orders_empty(
    force_order_edge_cases: HashMap<&'static str, &'static RawValue>,
) {
    let orders: Vec<BinancePapiCmOrder> = get_signed_papi(
        "/papi/v1/cm/forceOrders",
        Some(&[("autoCloseType", "ADL")]),
        force_order_edge_cases["empty_futures"].get(),
    )
    .await
    .unwrap();

    assert_eq!(orders, []);
}

#[rstest]
#[tokio::test]
async fn test_signed_papi_margin_force_orders_empty(
    force_order_edge_cases: HashMap<&'static str, &'static RawValue>,
) {
    let page: BinancePapiMarginForceOrdersResponse = get_signed_papi(
        "/papi/v1/margin/forceOrders",
        None,
        force_order_edge_cases["empty_margin"].get(),
    )
    .await
    .unwrap();

    assert_eq!(
        page,
        BinancePapiMarginForceOrdersResponse {
            rows: Vec::new(),
            total: 0,
        },
    );
}

#[rstest]
#[tokio::test]
async fn test_signed_papi_margin_force_orders_preserves_optional_identities(
    force_order_edge_cases: HashMap<&'static str, &'static RawValue>,
) {
    let page: BinancePapiMarginForceOrdersResponse = get_signed_papi(
        "/papi/v1/margin/forceOrders",
        Some(&[("current", "2"), ("size", "4")]),
        force_order_edge_cases["margin_optional_identities"].get(),
    )
    .await
    .unwrap();

    assert_eq!(
        page,
        BinancePapiMarginForceOrdersResponse {
            rows: vec![
                BinancePapiMarginForceOrder {
                    symbol: None,
                    order_id: None,
                    qty: dec!(6.375),
                    executed_qty: dec!(4.125),
                    price: dec!(0.026250),
                    avg_price: dec!(0.026275),
                    side: BinanceSide::Sell,
                    time_in_force: Ustr::from("GTC"),
                    updated_time: 1_790_810_658_231,
                },
                BinancePapiMarginForceOrder {
                    symbol: None,
                    order_id: None,
                    qty: dec!(8.875),
                    executed_qty: dec!(7.625),
                    price: dec!(0.016810),
                    avg_price: dec!(0.016782),
                    side: BinanceSide::Buy,
                    time_in_force: Ustr::from("IOC"),
                    updated_time: 1_790_810_682_019,
                },
                BinancePapiMarginForceOrder {
                    symbol: Some(Ustr::from("")),
                    order_id: Some(9_007_199_254_741_171),
                    qty: dec!(5.375),
                    executed_qty: dec!(3.125),
                    price: dec!(0.028402),
                    avg_price: dec!(0.028411),
                    side: BinanceSide::Sell,
                    time_in_force: Ustr::from("IOC"),
                    updated_time: 1_790_810_691_273,
                },
                BinancePapiMarginForceOrder {
                    symbol: Some(Ustr::from("   ")),
                    order_id: Some(9_007_199_254_741_173),
                    qty: dec!(2.125),
                    executed_qty: dec!(1.875),
                    price: dec!(0.021571),
                    avg_price: dec!(0.021534),
                    side: BinanceSide::Buy,
                    time_in_force: Ustr::from("GTC"),
                    updated_time: 1_790_810_693_127,
                },
            ],
            total: 53,
        },
    );
}

#[rstest]
#[tokio::test]
async fn test_signed_papi_um_force_orders_rejects_object(
    force_order_edge_cases: HashMap<&'static str, &'static RawValue>,
) {
    let e = get_signed_papi::<Vec<BinancePapiUmOrder>>(
        "/papi/v1/um/forceOrders",
        None,
        force_order_edge_cases["um_wrong_envelope"].get(),
    )
    .await
    .unwrap_err();

    let BinancePapiHttpError::JsonError(message) = e else {
        panic!("Expected JSON error, received {e:?}");
    };

    assert!(message.contains("expected a sequence"), "{message}");
}

#[rstest]
#[tokio::test]
async fn test_signed_papi_cm_force_orders_requires_cum_base(
    force_order_edge_cases: HashMap<&'static str, &'static RawValue>,
) {
    let e = get_signed_papi::<Vec<BinancePapiCmOrder>>(
        "/papi/v1/cm/forceOrders",
        None,
        force_order_edge_cases["cm_wrong_cumulative_field"].get(),
    )
    .await
    .unwrap_err();

    let BinancePapiHttpError::JsonError(message) = e else {
        panic!("Expected JSON error, received {e:?}");
    };

    assert!(message.contains("missing field `cumBase`"), "{message}");
}

#[rstest]
#[case::missing_total("margin_missing_total", "missing field `total`")]
#[case::timestamp("margin_wrong_timestamp_field", "missing field `updatedTime`")]
#[case::numeric_qty("margin_numeric_qty", "expected a string")]
#[case::inexact_qty("margin_inexact_qty", "high precision")]
#[tokio::test]
async fn test_signed_papi_margin_force_orders_rejects_malformed_response(
    force_order_edge_cases: HashMap<&'static str, &'static RawValue>,
    #[case] fixture_key: &str,
    #[case] expected_error: &str,
) {
    let e = get_signed_papi::<BinancePapiMarginForceOrdersResponse>(
        "/papi/v1/margin/forceOrders",
        None,
        force_order_edge_cases[fixture_key].get(),
    )
    .await
    .unwrap_err();

    let BinancePapiHttpError::JsonError(message) = e else {
        panic!("Expected JSON error, received {e:?}");
    };

    assert!(message.contains(expected_error), "{message}");
}

#[rstest]
#[tokio::test]
async fn test_signed_papi_um_account_trades() {
    let trades: Vec<BinancePapiUmAccountTrade> = get_signed_papi(
        "/papi/v1/um/userTrades",
        Some(&[("symbol", "ETHUSDT")]),
        include_str!("../../test_data/papi/http_json/um_account_trades_response.json"),
    )
    .await
    .unwrap();

    assert_eq!(
        trades,
        [
            BinancePapiUmAccountTrade {
                symbol: Ustr::from("ETHUSDT"),
                id: 9_007_199_254_740_993,
                order_id: 9_007_199_254_740_997,
                side: BinanceSide::Buy,
                price: dec!(3184.000000000000000008),
                qty: dec!(0.125),
                realized_pnl: dec!(-2.304000000000000007),
                quote_qty: dec!(398.000000000000000001),
                commission: Some(dec!(0.000000000000002041)),
                commission_asset: Some(Ustr::from("USDT")),
                time: 1_753_214_567_812,
                buyer: true,
                maker: false,
                position_side: Ustr::from("SHORT"),
            },
            BinancePapiUmAccountTrade {
                symbol: Ustr::from("ETHUSDT"),
                id: 9_007_199_254_741_003,
                order_id: 9_007_199_254_741_011,
                side: BinanceSide::Sell,
                price: dec!(3128.25),
                qty: dec!(0.047),
                realized_pnl: dec!(1.1738),
                quote_qty: dec!(147.02775),
                commission: Some(Decimal::ZERO),
                commission_asset: Some(Ustr::from("BNB")),
                time: 1_753_214_569_013,
                buyer: false,
                maker: true,
                position_side: Ustr::from("LONG"),
            },
        ]
    );
}

#[rstest]
#[tokio::test]
async fn test_signed_papi_cm_account_trades() {
    let trades: Vec<BinancePapiCmAccountTrade> = get_signed_papi(
        "/papi/v1/cm/userTrades",
        Some(&[("pair", "ETHUSD")]),
        include_str!("../../test_data/papi/http_json/cm_account_trades_response.json"),
    )
    .await
    .unwrap();

    assert_eq!(
        trades,
        [
            BinancePapiCmAccountTrade {
                symbol: Ustr::from("ETHUSD_PERP"),
                id: 9_007_199_254_740_993,
                order_id: 9_007_199_254_740_997,
                pair: Ustr::from("ETHUSD"),
                side: BinanceSide::Sell,
                price: dec!(2400.00),
                qty: dec!(7),
                realized_pnl: dec!(0.000570000000000097),
                margin_asset: Ustr::from("ETH"),
                base_qty: dec!(0.029166666666666667),
                commission: Some(dec!(-0.000008750000000003)),
                commission_asset: Some(Ustr::from("BNB")),
                time: 1_753_215_678_923,
                buyer: false,
                maker: true,
                position_side: Ustr::from("BOTH"),
            },
            BinancePapiCmAccountTrade {
                symbol: Ustr::from("ETHUSD_PERP"),
                id: 9_007_199_254_741_021,
                order_id: 9_007_199_254_741_037,
                pair: Ustr::from("ETHUSD"),
                side: BinanceSide::Buy,
                price: dec!(2560.00),
                qty: dec!(11),
                realized_pnl: dec!(-0.00083),
                margin_asset: Ustr::from("ETH"),
                base_qty: dec!(0.04296875),
                commission: None,
                commission_asset: None,
                time: 1_753_215_680_234,
                buyer: true,
                maker: false,
                position_side: Ustr::from("SHORT"),
            },
        ]
    );
}

#[rstest]
#[tokio::test]
async fn test_signed_papi_margin_account_trades() {
    let trades: Vec<BinancePapiMarginAccountTrade> = get_signed_papi(
        "/papi/v1/margin/myTrades",
        Some(&[("symbol", "ETHBTC")]),
        include_str!("../../test_data/papi/http_json/margin_account_trades_response.json"),
    )
    .await
    .unwrap();

    assert_eq!(
        trades,
        [
            BinancePapiMarginAccountTrade {
                symbol: Ustr::from("ETHBTC"),
                id: 9_007_199_254_740_993,
                order_id: 9_007_199_254_740_997,
                price: dec!(0.034567890123456789),
                qty: dec!(3.825),
                commission: Some(dec!(0.000132100000000003)),
                commission_asset: Some(Ustr::from("ETH")),
                time: 1_753_216_789_034,
                is_buyer: true,
                is_maker: false,
                is_best_match: true,
            },
            BinancePapiMarginAccountTrade {
                symbol: Ustr::from("ETHBTC"),
                id: 9_007_199_254_741_045,
                order_id: 9_007_199_254_741_057,
                price: dec!(0.030781),
                qty: dec!(0.19),
                commission: None,
                commission_asset: None,
                time: 1_753_216_790_145,
                is_buyer: false,
                is_maker: true,
                is_best_match: true,
            },
        ]
    );
}

#[fixture]
fn account_trade_edge_cases() -> HashMap<&'static str, &'static RawValue> {
    serde_json::from_str(include_str!(
        "../../test_data/papi/http_json/account_trade_edge_cases.json"
    ))
    .unwrap()
}

#[rstest]
#[tokio::test]
async fn test_signed_papi_account_trades_empty(
    account_trade_edge_cases: HashMap<&'static str, &'static RawValue>,
) {
    let trades: Vec<BinancePapiUmAccountTrade> = get_signed_papi(
        "/papi/v1/um/userTrades",
        Some(&[("symbol", "ETHUSDT")]),
        account_trade_edge_cases["empty"].get(),
    )
    .await
    .unwrap();

    assert_eq!(trades, []);
}

#[rstest]
#[tokio::test]
async fn test_signed_papi_account_trades_reject_malformed_response(
    account_trade_edge_cases: HashMap<&'static str, &'static RawValue>,
) {
    let e = get_signed_papi::<Vec<BinancePapiMarginAccountTrade>>(
        "/papi/v1/margin/myTrades",
        Some(&[("symbol", "LTCUSDT")]),
        account_trade_edge_cases["margin_invalid_commission"].get(),
    )
    .await
    .unwrap_err();

    let BinancePapiHttpError::JsonError(message) = e else {
        panic!("Expected JSON error, received {e:?}");
    };

    assert!(message.contains("Invalid decimal"), "{message}");
}

async fn get_signed_papi<T: DeserializeOwned>(
    path: &str,
    params: Option<&[(&str, &str)]>,
    body: &'static str,
) -> BinancePapiHttpResult<T> {
    let captured = Arc::new(Mutex::new(Vec::new()));
    let requests = captured.clone();

    let app = Router::new().route(
        path,
        get(
            move |method: Method, uri: Uri, headers: HeaderMap| async move {
                requests.lock().push((method, uri, headers));
                ([("content-type", "application/json")], body)
            },
        ),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());

    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    // Use the mock server as an explicit proxy to keep requests on loopback
    let client = BinanceRawPapiHttpClient::new(
        BinanceEnvironment::Live,
        Some("papi-test-key".to_string()),
        Some("papi-test-secret".to_string()),
        Some(url.clone()),
        Some(4321),
        None,
        Some(url),
    )
    .unwrap();

    let result = client.get(path, params, true, false).await;
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());

    let requests = captured.lock();
    assert_eq!(requests.len(), 1);
    let (method, uri, headers) = &requests[0];
    assert_eq!(*method, Method::GET);
    assert_eq!(uri.path(), path);
    assert_eq!(headers.get("X-MBX-APIKEY").unwrap(), "papi-test-key");
    let (signed, signature) = uri.query().unwrap().split_once("&signature=").unwrap();

    let prefix = match params {
        Some(params) => format!(
            "{}&timestamp=",
            serde_urlencoded::to_string(params).unwrap()
        ),
        None => "timestamp=".to_string(),
    };

    signed
        .strip_prefix(&prefix)
        .unwrap()
        .strip_suffix("&recvWindow=4321")
        .unwrap()
        .parse::<u64>()
        .unwrap();

    let credential =
        SigningCredential::new("papi-test-key".to_string(), "papi-test-secret".to_string());

    assert_eq!(signature, credential.sign(signed));
    result
}

#[rstest]
#[case::usdm(BinanceProductType::UsdM)]
#[case::coinm(BinanceProductType::CoinM)]
#[tokio::test]
async fn test_instrument_requests_refresh_venue_values(#[case] product: BinanceProductType) {
    let fixture = match product {
        BinanceProductType::UsdM => {
            include_str!("../../test_data/futures/http_json/exchange_info_usdm.json")
        }
        BinanceProductType::CoinM => {
            include_str!("../../test_data/futures/http_json/exchange_info_delivery_coinm.json")
        }
        _ => unreachable!(),
    };
    let response: serde_json::Value = serde_json::from_str(fixture).unwrap();
    let requests = Arc::new(Mutex::new(0));
    let captured = requests.clone();
    let app = Router::new().fallback(get(move || {
        let captured = captured.clone();
        let mut response = response.clone();
        async move {
            let count = {
                let mut count = captured.lock();
                *count += 1;
                *count
            };
            let symbols = response["symbols"].as_array_mut().unwrap();
            symbols.truncate(1);
            let filter = symbols[0]["filters"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|filter| filter["filterType"] == "PRICE_FILTER")
                .unwrap();
            filter["tickSize"] =
                serde_json::Value::String(if count == 1 { "0.01" } else { "0.10" }.to_string());
            axum::Json(response)
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let clock = nautilus_core::time::get_atomic_clock_realtime();
    let client = BinanceFuturesHttpClient::new(
        product,
        BinanceEnvironment::Live,
        clock,
        None,
        None,
        Some(url),
        None,
        Some(5),
        None,
        false,
    )
    .unwrap();
    let first = client.request_instruments().await.unwrap();
    let second = client.request_instruments().await.unwrap();
    server.abort();

    assert_eq!(*requests.lock(), 2);
    assert_eq!(first.len(), 1);
    assert_eq!(second.len(), 1);
    assert_eq!(first[0].id(), second[0].id());
    assert_eq!(first[0].price_increment(), Price::from("0.01"));
    assert_eq!(second[0].price_increment(), Price::from("0.10"));
}

#[rstest]
#[case::historical(false, true, None, false, true)]
#[case::current(true, false, None, false, true)]
#[case::ambiguous(true, true, None, false, false)]
#[case::missing(false, false, None, false, false)]
#[case::auth(false, true, Some(-2015), false, false)]
#[case::known_venue_id(true, true, None, true, true)]
#[tokio::test]
async fn test_encoded_order_cancel_resolves_historical_identity(
    #[values((BinanceProductType::Spot, false), (BinanceProductType::UsdM, false), (BinanceProductType::UsdM, true))]
    venue: (BinanceProductType, bool),
    #[case] current_exists: bool,
    #[case] historical_exists: bool,
    #[case] lookup_error: Option<i64>,
    #[case] known_id: bool,
    #[case] expected_success: bool,
) {
    let (product, algo) = venue;

    let client_key = if algo {
        "clientAlgoId"
    } else {
        "origClientOrderId"
    };

    let order_key = if algo { "algoId" } else { "orderId" };
    let original = "O-20260922-160119-V2-000-8";

    let broker = if product == BinanceProductType::Spot {
        BINANCE_NAUTILUS_SPOT_BROKER_ID
    } else {
        BINANCE_NAUTILUS_FUTURES_BROKER_ID
    };

    let encoded = encode_broker_id(&ClientOrderId::new(original), broker);
    let wire = encoded.clone();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let requests = captured.clone();

    let app = Router::new().fallback(any(move |method: Method, uri: Uri| {
        let requests = requests.clone();
        let wire = wire.clone();
        async move {
            let query: std::collections::HashMap<String, String> =
                serde_urlencoded::from_str(uri.query().unwrap()).unwrap();
            requests.lock().push((method.clone(), query.clone()));
            let current = query.get(client_key) == Some(&wire);

            let exists = if current {
                current_exists
            } else {
                historical_exists
            };

            let error = lookup_error.or_else(|| (!exists).then_some(-2013));

            if method == Method::GET
                && let Some(code) = error
            {
                let mut value: serde_json::Value = serde_json::from_str(include_str!(
                    "../../test_data/spot/http_json/ping_response.json"
                ))
                .unwrap();
                value["code"] = code.into();
                value["msg"] = "Lookup rejected".into();
                return (StatusCode::BAD_REQUEST, axum::Json(value));
            }

            let fixture = if algo {
                include_str!("../../test_data/futures/http_json/algo_order_response.json")
            } else {
                match (product, method == Method::DELETE) {
                    (BinanceProductType::Spot, true) => {
                        include_str!("../../test_data/spot/http_json/cancel_order_response.json")
                    }
                    (BinanceProductType::Spot, false) => {
                        include_str!("../../test_data/spot/http_json/order_response.json")
                    }
                    _ => include_str!("../../test_data/futures/http_json/order_response.json"),
                }
            };

            let mut value: serde_json::Value = serde_json::from_str(fixture).unwrap();
            if product == BinanceProductType::Spot && method == Method::GET {
                value["symbol"] = query["symbol"].clone().into();
            }

            value[order_key] = if current { 101 } else { 202 }.into();
            value[if algo {
                "clientAlgoId"
            } else {
                "clientOrderId"
            }] = if current { wire } else { original.to_string() }.into();

            if algo {
                value["code"] = "200".into();
                value["msg"] = "success".into();
            }

            (StatusCode::OK, axum::Json(value))
        }
    }));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());

    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let order_id = known_id.then_some(303);

    let success = if product == BinanceProductType::Spot {
        let client = BinanceRawSpotHttpClient::new_with_json_responses(
            BinanceEnvironment::Live,
            Some("test-key".to_string()),
            Some("test-secret".to_string()),
            Some(url),
            Some(4321),
            Some(5),
            None,
            true,
        )
        .unwrap();
        client
            .cancel_order("BTCUSDT", order_id, Some(&encoded))
            .await
            .is_ok()
    } else {
        let client = BinanceRawFuturesHttpClient::new(
            product,
            BinanceEnvironment::Live,
            Some("test-key".to_string()),
            Some("test-secret".to_string()),
            Some(url),
            Some(4321),
            Some(5),
            None,
        )
        .unwrap();

        if algo {
            client
                .cancel_algo_order(&BinanceAlgoOrderQueryParams {
                    algo_id: order_id,
                    client_algo_id: Some(encoded.clone()),
                    recv_window: None,
                })
                .await
                .is_ok()
        } else {
            client
                .cancel_order(&BinanceCancelOrderParams {
                    symbol: "BTCUSDT".to_string(),
                    order_id,
                    orig_client_order_id: Some(encoded.clone()),
                    recv_window: None,
                })
                .await
                .is_ok()
        }
    };

    server.abort();
    let requests = captured.lock();

    let expected_queries = if known_id {
        0
    } else if lookup_error.is_some() {
        1
    } else {
        2
    };

    assert_eq!(success, expected_success);
    assert_eq!(
        requests.len(),
        expected_queries + usize::from(expected_success)
    );

    if !known_id {
        assert_eq!(requests[0].0, Method::GET);
        assert_eq!(requests[0].1.get(client_key).unwrap(), &encoded);

        if expected_queries == 2 {
            assert_eq!(requests[1].0, Method::GET);
            assert_eq!(requests[1].1.get(client_key).unwrap(), original);
        }
    }

    if expected_success {
        let (method, query) = requests.last().unwrap();

        let expected_id = if known_id {
            "303"
        } else if current_exists {
            "101"
        } else {
            "202"
        };

        assert_eq!(*method, Method::DELETE);
        assert_eq!(query.get(order_key).unwrap(), expected_id);
        assert_eq!(query.get(client_key), None);
    }
}

#[rstest]
#[tokio::test]
async fn test_encoded_batch_preserves_missing_order_result(#[values(false, true)] modify: bool) {
    let missing = ClientOrderId::new("O-20260922-160119-V2-000-8");
    let present = ClientOrderId::new("O-20260922-160119-V2-000-9");
    let encoded_missing = encode_broker_id(&missing, BINANCE_NAUTILUS_FUTURES_BROKER_ID);
    let encoded_present = encode_broker_id(&present, BINANCE_NAUTILUS_FUTURES_BROKER_ID);
    let captured = Arc::new(Mutex::new(Vec::new()));
    let requests = captured.clone();

    let app = Router::new().fallback(any(move |method: Method, uri: Uri| {
        let requests = requests.clone();
        async move {
            let query: std::collections::HashMap<String, String> =
                serde_urlencoded::from_str(uri.query().unwrap()).unwrap();
            requests.lock().push((method.clone(), query.clone()));
            let mut value: serde_json::Value = serde_json::from_str(include_str!(
                "../../test_data/futures/http_json/order_response.json"
            ))
            .unwrap();
            value["orderId"] = 202.into();
            value["clientOrderId"] = present.as_str().into();

            if method != Method::GET {
                return (
                    StatusCode::OK,
                    axum::Json(serde_json::Value::Array(vec![value])),
                );
            }

            if query.get("origClientOrderId").map(String::as_str) == Some(present.as_str()) {
                return (StatusCode::OK, axum::Json(value));
            }

            let mut error: serde_json::Value = serde_json::from_str(include_str!(
                "../../test_data/spot/http_json/ping_response.json"
            ))
            .unwrap();
            error["code"] = (-2013).into();
            error["msg"] = "Order does not exist".into();
            (StatusCode::BAD_REQUEST, axum::Json(error))
        }
    }));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());

    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = BinanceRawFuturesHttpClient::new(
        BinanceProductType::UsdM,
        BinanceEnvironment::Live,
        Some("test-key".to_string()),
        Some("test-secret".to_string()),
        Some(url),
        Some(4321),
        Some(5),
        None,
    )
    .unwrap();

    let result = if modify {
        let items = [encoded_missing, encoded_present].map(|id| BatchModifyItem {
            symbol: "BTCUSDT".to_string(),
            order_id: None,
            orig_client_order_id: Some(id),
            side: "BUY".to_string(),
            quantity: "0.002".to_string(),
            price: "42000".to_string(),
        });

        client.batch_modify_orders(&items).await.unwrap()
    } else {
        client
            .batch_cancel_orders(&[
                BatchCancelItem::by_client_order_id("BTCUSDT", encoded_missing),
                BatchCancelItem::by_client_order_id("BTCUSDT", encoded_present),
            ])
            .await
            .unwrap()
    };

    server.abort();
    assert_eq!(result.len(), 2);

    match &result[0] {
        BatchOrderResult::Error(error) => {
            assert_eq!(error.code, -2013);
            assert_eq!(error.msg, "Order does not exist");
            assert!(error.not_sent);
        }
        other => panic!("Expected missing-order error, received {other:?}"),
    }

    match &result[1] {
        BatchOrderResult::Success(order) => assert_eq!(order.order_id, 202),
        other => panic!("Expected successful sibling, received {other:?}"),
    }

    let requests = captured.lock();
    assert_eq!(requests.len(), 5);

    if modify {
        assert_eq!(requests[4].0, Method::PUT);
        let orders: serde_json::Value =
            serde_json::from_str(requests[4].1.get("batchOrders").unwrap()).unwrap();
        assert_eq!(
            orders,
            serde_json::json!([{
                "symbol": "BTCUSDT", "orderId": "202", "side": "BUY", "quantity": "0.002", "price": "42000",
            }])
        );
    } else {
        assert_eq!(requests[4].0, Method::DELETE);
        assert_eq!(requests[4].1.get("orderIdList").unwrap(), "[202]");
        assert_eq!(requests[4].1.get("origClientOrderIdList"), None);
    }
}

#[rstest]
#[case::historical(true, false, false)]
#[case::current(false, false, false)]
#[case::different_replacement(true, true, false)]
#[case::lookup_rejected(true, false, true)]
#[tokio::test]
async fn test_encoded_spot_replace_retains_wire_identity(
    #[case] historical: bool,
    #[case] different_replacement: bool,
    #[case] lookup_rejected: bool,
) {
    let original = ClientOrderId::new("O-20260922-160119-V2-000-8");
    let encoded = encode_broker_id(&original, BINANCE_NAUTILUS_SPOT_BROKER_ID);

    let wire = if historical {
        original.to_string()
    } else {
        encoded.clone()
    };

    let replacement = if different_replacement {
        encode_broker_id(
            &ClientOrderId::new("O-20260922-160119-V2-000-9"),
            BINANCE_NAUTILUS_SPOT_BROKER_ID,
        )
    } else {
        encoded.clone()
    };

    let queried_wire = wire.clone();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let requests = captured.clone();

    let app = Router::new().fallback(any(move |method: Method, uri: Uri| {
        let requests = requests.clone();
        let wire = queried_wire.clone();
        async move {
            let query: std::collections::HashMap<String, String> =
                serde_urlencoded::from_str(uri.query().unwrap()).unwrap();
            requests.lock().push((method.clone(), query.clone()));

            if lookup_rejected {
                return (
                    StatusCode::BAD_REQUEST,
                    axum::Json(serde_json::json!({"code": -2015, "msg": "Rejected"})),
                );
            }

            let mut order: serde_json::Value = serde_json::from_str(include_str!(
                "../../test_data/spot/http_json/order_response.json"
            ))
            .unwrap();
            order["orderId"] = 101.into();
            order["clientOrderId"] = wire.into();

            if method == Method::POST {
                order["orderId"] = 202.into();
                order["clientOrderId"] = query["newClientOrderId"].clone().into();
                return (
                    StatusCode::OK,
                    axum::Json(serde_json::json!({"newOrderResponse": order})),
                );
            }

            (StatusCode::OK, axum::Json(order))
        }
    }));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());

    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = BinanceRawSpotHttpClient::new_with_json_responses(
        BinanceEnvironment::Live,
        Some("test-key".to_string()),
        Some("test-secret".to_string()),
        Some(url),
        Some(4321),
        Some(5),
        None,
        true,
    )
    .unwrap();
    let result = client
        .cancel_replace_order(
            "BTCUSDT",
            BinanceSide::Buy,
            BinanceSpotOrderType::Limit,
            Some(BinanceTimeInForce::Gtc),
            Some("0.002"),
            Some("42000"),
            Some(101),
            Some(&encoded),
            Some("CR-test"),
            Some(&replacement),
        )
        .await;
    server.abort();
    let requests = captured.lock();
    assert_eq!(requests.len(), if lookup_rejected { 1 } else { 2 });
    assert_eq!(requests[0].0, Method::GET);
    assert_eq!(requests[0].1.get("orderId").unwrap(), "101");
    assert_eq!(requests[0].1.get("origClientOrderId"), None);

    if lookup_rejected {
        assert!(
            matches!(result.unwrap_err(), BinanceSpotHttpError::ValidationError(message) if message.contains("before submission"))
        );
    } else {
        let expected_wire = if different_replacement {
            &replacement
        } else {
            &wire
        };

        let order = result.unwrap();
        assert_eq!(order.order_id, 202);
        assert_eq!(&order.client_order_id, expected_wire);
        assert_eq!(requests[1].0, Method::POST);
        assert_eq!(
            requests[1].1.get("newClientOrderId").unwrap(),
            expected_wire
        );
        assert_eq!(requests[1].1.get("cancelOrderId").unwrap(), "101");
        assert_eq!(requests[1].1.get("cancelOrigClientOrderId"), None);
        assert_eq!(
            requests[1].1.get("cancelNewClientOrderId").unwrap(),
            "CR-test"
        );
    }
}

#[rstest]
#[tokio::test]
async fn test_algo_cancel_success_status_preserves_venue_error(
    #[values(-2011, -2013, -2015)] code: i64,
) {
    let app = Router::new().fallback(any(move || async move {
        axum::Json(serde_json::json!({"algoId": 123_456_789_i64, "clientAlgoId": "algo-test", "code": code.to_string(), "msg": "cancel rejected"}))
    }));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());

    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = BinanceFuturesHttpClient::new(
        BinanceProductType::UsdM,
        BinanceEnvironment::Live,
        nautilus_core::time::get_atomic_clock_realtime(),
        Some("test-key".to_string()),
        Some("test-secret".to_string()),
        Some(url),
        Some(4321),
        Some(5),
        None,
        false,
    )
    .unwrap();
    let error = client
        .cancel_algo_order(ClientOrderId::new("algo-test"))
        .await
        .unwrap_err();
    server.abort();

    let Some(BinanceFuturesHttpError::BinanceError {
        code: actual,
        message,
        status,
        retry_after,
    }) = error.downcast_ref::<BinanceFuturesHttpError>()
    else {
        panic!("Expected typed venue error: {error}");
    };

    assert_eq!(*actual, code);
    assert_eq!(message, "cancel rejected");
    assert_eq!(*status, 200);
    assert_eq!(*retry_after, None);
}
