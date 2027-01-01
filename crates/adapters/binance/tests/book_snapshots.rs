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

use std::{collections::HashSet, num::NonZeroUsize, time::Duration};

use axum::{
    Router,
    http::{StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::get,
};
use nautilus_binance::{
    common::{
        consts::BINANCE_CLIENT_ID,
        enums::BinanceProductType::{self, CoinM, Spot, UsdM},
    },
    config::{BinanceDataClientConfig, BinanceSpotMarketDataMode},
    futures::data::BinanceFuturesDataClient,
    spot::{
        data::BinanceSpotDataClient,
        sbe::spot::{
            SBE_SCHEMA_ID, SBE_SCHEMA_VERSION,
            depth_response_codec::{SBE_BLOCK_LENGTH, SBE_TEMPLATE_ID},
        },
    },
};
use nautilus_common::{
    clients::DataClient,
    live::runner::replace_data_event_sender,
    messages::{
        DataEvent,
        data::{DataResponse, RequestBookSnapshot, RequestInstrument},
    },
};
use nautilus_core::{Params, UUID4, UnixNanos, time::get_atomic_clock_realtime};
use nautilus_model::{
    data::Data,
    enums::BookType,
    identifiers::{ClientId, InstrumentId},
    orderbook::BookLevel,
};
use rstest::rstest;
use rust_decimal_macros::dec;
use serde_json::json;

struct SnapshotPeer {
    client: Box<dyn DataClient>,
    instrument_id: InstrumentId,
    events: tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    requests: tokio::sync::mpsc::UnboundedReceiver<(Uri, tokio::sync::oneshot::Sender<Response>)>,
    server: tokio::task::JoinHandle<()>,
}

impl SnapshotPeer {
    async fn start(product: BinanceProductType) -> Self {
        let (instrument_id, prefix, info) = match product {
            Spot => (
                "ETHUSDT.BINANCE",
                "/api/v3",
                (
                    "application/sbe",
                    include_bytes!("../test_data/spot/http_sbe/notional_min.sbe").as_slice(),
                ),
            ),
            UsdM => (
                "BTCUSDT-PERP.BINANCE",
                "/fapi/v1",
                (
                    "application/json",
                    include_bytes!("../test_data/futures/http_json/exchange_info_usdm.json")
                        .as_slice(),
                ),
            ),
            CoinM => (
                "BTCUSD_260925.BINANCE",
                "/dapi/v1",
                (
                    "application/json",
                    include_bytes!(
                        "../test_data/futures/http_json/exchange_info_delivery_coinm.json"
                    )
                    .as_slice(),
                ),
            ),
            _ => unreachable!(),
        };

        let (request_tx, requests) = tokio::sync::mpsc::unbounded_channel();

        let server = Router::new()
            .route(
                &format!("{prefix}/exchangeInfo"),
                get(move || async move { ([(header::CONTENT_TYPE, info.0)], info.1) }),
            )
            .route(
                &format!("{prefix}/depth"),
                get(move |uri: Uri| {
                    let request_tx = request_tx.clone();

                    async move {
                        let (send, response) = tokio::sync::oneshot::channel();
                        request_tx.send((uri, send)).unwrap();
                        response.await.unwrap()
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(sender);

        let config = BinanceDataClientConfig {
            product_type: product,
            spot_market_data_mode: BinanceSpotMarketDataMode::Json,
            base_url_http: Some(format!("http://{addr}")),
            base_url_ws: Some(format!("ws://{addr}/ws")),
            ..Default::default()
        };

        let client: Box<dyn DataClient> = match product {
            Spot => Box::new(BinanceSpotDataClient::new(*BINANCE_CLIENT_ID, config).unwrap()),
            _ => Box::new(
                BinanceFuturesDataClient::new(*BINANCE_CLIENT_ID, config, product).unwrap(),
            ),
        };

        let instrument_id = InstrumentId::from(instrument_id);
        let request_id = UUID4::new();
        client
            .request_instrument(RequestInstrument::new(
                instrument_id,
                None,
                None,
                None,
                request_id,
                UnixNanos::default(),
                None,
            ))
            .unwrap();

        assert!(matches!(
            recv(&mut events).await,
            DataEvent::Data(Data::Instrument(_))
        ));

        let DataEvent::Response(DataResponse::Instrument(instrument)) = recv(&mut events).await
        else {
            panic!("Expected an instrument response");
        };

        assert_eq!(instrument.correlation_id, request_id);
        assert_eq!(instrument.instrument_id, instrument_id);

        Self {
            client,
            instrument_id,
            events,
            requests,
            server,
        }
    }

    fn request(&self) -> RequestBookSnapshot {
        let params = Params::new([("test_param".to_owned(), json!("original"))].into());

        RequestBookSnapshot::new(
            self.instrument_id,
            NonZeroUsize::new(5),
            Some(ClientId::from("SNAPSHOT-TEST")),
            UUID4::new(),
            UnixNanos::from(321_u64),
            Some(params),
        )
    }

    async fn finish(&mut self) {
        self.client.disconnect().await.unwrap();
        assert_eq!(
            self.events.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty,
        );
        assert_eq!(
            self.requests.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty,
        );
        self.server.abort();
    }
}

async fn recv<T>(receiver: &mut tokio::sync::mpsc::UnboundedReceiver<T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), receiver.recv())
        .await
        .expect("Timed out waiting for the test channel")
        .expect("Test channel closed")
}

fn snapshot(product: BinanceProductType) -> Response {
    if product == Spot {
        let mut bytes = Vec::new();
        for value in [
            SBE_BLOCK_LENGTH,
            SBE_TEMPLATE_ID,
            SBE_SCHEMA_ID,
            SBE_SCHEMA_VERSION,
        ] {
            bytes.extend_from_slice(&value.to_le_bytes());
        }

        bytes.extend_from_slice(&456_i64.to_le_bytes());
        bytes.extend_from_slice(&[0, 0]);
        for (price, qty) in [(42000_i64, 2_i64), (42001_i64, 3_i64)] {
            bytes.extend_from_slice(&16_u16.to_le_bytes());
            bytes.extend_from_slice(&1_u32.to_le_bytes());
            bytes.extend_from_slice(&price.to_le_bytes());
            bytes.extend_from_slice(&qty.to_le_bytes());
        }

        ([(header::CONTENT_TYPE, "application/sbe")], bytes).into_response()
    } else {
        axum::Json(json!({
            "lastUpdateId": 456,
            "bids": [["42000", "2"]],
            "asks": [["42001", "3"]],
        }))
        .into_response()
    }
}

#[rstest]
#[case::spot(Spot, "ETHUSDT")]
#[case::usd_m(UsdM, "BTCUSDT")]
#[case::coin_m(CoinM, "BTCUSD_260925")]
#[tokio::test]
async fn test_book_snapshot_completes_with_the_original_response(
    #[case] product: BinanceProductType,
    #[case] symbol: &str,
) {
    let mut peer = SnapshotPeer::start(product).await;
    let request = peer.request();
    let request_id = request.request_id;
    let client_id = request.client_id.unwrap();
    let params = request.params.clone();
    peer.client.request_book_snapshot(request).unwrap();

    let (uri, send) = recv(&mut peer.requests).await;
    let before = get_atomic_clock_realtime().get_time_ns();
    send.send(snapshot(product)).unwrap();

    let DataEvent::Response(DataResponse::Book(response)) = recv(&mut peer.events).await else {
        panic!("Expected a book snapshot response");
    };

    let after = get_atomic_clock_realtime().get_time_ns();
    peer.finish().await;

    let queries = uri
        .query()
        .unwrap()
        .split('&')
        .map(str::to_owned)
        .collect::<HashSet<_>>();
    assert_eq!(
        queries,
        HashSet::from(["symbol=".to_owned() + symbol, "limit=5".to_owned()])
    );
    assert_eq!(response.correlation_id, request_id);
    assert_eq!(response.client_id, client_id);
    assert_eq!(response.instrument_id, peer.instrument_id);
    assert_eq!(response.params, params);
    assert_eq!(response.start, None);
    assert_eq!(response.end, None);
    assert!((before..=after).contains(&response.ts_init));

    let book = response.data;
    assert_eq!(book.instrument_id, peer.instrument_id);
    assert_eq!(book.book_type, BookType::L2_MBP);
    assert_eq!(book.sequence, 456);
    assert_eq!(book.update_count, 2);
    assert!((before..=response.ts_init).contains(&book.ts_last));
    let levels = |level: &BookLevel| (level.price.value.as_decimal(), level.size_decimal());
    assert_eq!(
        book.bids(None).map(levels).collect::<Vec<_>>(),
        [(dec!(42000), dec!(2))]
    );
    assert_eq!(
        book.asks(None).map(levels).collect::<Vec<_>>(),
        [(dec!(42001), dec!(3))]
    );
}

#[rstest]
#[case::spot(Spot)]
#[case::usd_m(UsdM)]
#[case::coin_m(CoinM)]
#[tokio::test]
async fn test_book_snapshot_completes_on_fetch_and_decode_failure(
    #[case] product: BinanceProductType,
    #[values(false, true)] malformed: bool,
) {
    let mut peer = SnapshotPeer::start(product).await;
    let request = peer.request();
    let request_id = request.request_id;
    peer.client.request_book_snapshot(request).unwrap();
    let (_, send) = recv(&mut peer.requests).await;

    let response = if malformed {
        "{".into_response()
    } else {
        (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({"code": -1121, "msg": "Invalid symbol."})),
        )
            .into_response()
    };

    send.send(response).unwrap();

    let DataEvent::RequestFailed(failure) = recv(&mut peer.events).await else {
        panic!("Expected a failed book snapshot request");
    };

    peer.finish().await;

    let reason = match (malformed, product) {
        (false, _) => "Binance error -1121 (HTTP 400): Invalid symbol.",
        (true, Spot) => "SBE decode error: Buffer too short: expected 8 bytes, was 1",
        (true, _) => "JSON error: EOF while parsing an object at line 1 column 1",
    };

    assert_eq!(failure.request_id, request_id);
    assert_eq!(
        failure.reason,
        format!(
            "book snapshot request failed for {}: {reason}",
            peer.instrument_id
        ),
    );
    assert!(failure.response.is_none());
}

#[rstest]
#[case::spot(Spot)]
#[case::usd_m(UsdM)]
#[case::coin_m(CoinM)]
#[tokio::test]
async fn test_stop_and_reset_complete_each_in_flight_book_snapshot(
    #[case] product: BinanceProductType,
    #[values(false, true)] reset: bool,
) {
    let mut peer = SnapshotPeer::start(product).await;
    let mut expected_ids = HashSet::new();

    for _ in 0..2 {
        let request = peer.request();
        expected_ids.insert(request.request_id);
        peer.client.request_book_snapshot(request).unwrap();
    }

    let (_, first) = recv(&mut peer.requests).await;
    let (_, second) = recv(&mut peer.requests).await;

    if reset {
        peer.client.reset().unwrap();
    } else {
        peer.client.stop().unwrap();
    }

    let error = peer
        .client
        .request_book_snapshot(peer.request())
        .unwrap_err();

    let mut actual_ids = HashSet::new();

    for _ in 0..2 {
        let DataEvent::RequestFailed(failure) = recv(&mut peer.events).await else {
            panic!("Expected a cancelled book snapshot request");
        };

        actual_ids.insert(failure.request_id);
        assert_eq!(failure.reason, "Binance book snapshot request cancelled");
        assert!(failure.response.is_none());
    }

    let _ = first.send(snapshot(product));
    let _ = second.send(snapshot(product));
    peer.finish().await;

    assert_eq!(actual_ids, expected_ids);
    assert_eq!(error.to_string(), "task group admission is closed");
}

#[rstest]
#[case::spot(Spot, 7501, "Binance Spot order-book depth must be between 1 and 7500")]
#[case::usd_m(
    UsdM,
    6,
    "invalid Binance Futures order-book depth 6; valid values are [5, 10, 20, 50, 100, 500, 1000]"
)]
#[case::coin_m(
    CoinM,
    6,
    "invalid Binance Futures order-book depth 6; valid values are [5, 10, 20, 50, 100, 500, 1000]"
)]
#[tokio::test]
async fn test_invalid_book_snapshot_is_refused_without_a_completion(
    #[case] product: BinanceProductType,
    #[case] depth: usize,
    #[case] expected: &str,
) {
    let mut peer = SnapshotPeer::start(product).await;
    let mut request = peer.request();
    request.depth = NonZeroUsize::new(depth);
    let error = peer.client.request_book_snapshot(request).unwrap_err();
    peer.finish().await;

    assert_eq!(error.to_string(), expected);
}

#[cfg(target_pointer_width = "64")]
#[rstest]
#[case::usd_m(UsdM)]
#[case::coin_m(CoinM)]
#[tokio::test]
async fn test_oversized_futures_book_snapshot_is_refused_before_a_valid_request(
    #[case] product: BinanceProductType,
) {
    let mut peer = SnapshotPeer::start(product).await;
    let mut invalid = peer.request();
    invalid.depth = NonZeroUsize::new(4_294_967_301);
    let error = peer.client.request_book_snapshot(invalid).unwrap_err();

    let mut valid = peer.request();
    valid.depth = None;
    let request_id = valid.request_id;
    peer.client.request_book_snapshot(valid).unwrap();

    let (uri, send) = recv(&mut peer.requests).await;
    send.send(snapshot(product)).unwrap();

    let DataEvent::Response(DataResponse::Book(response)) = recv(&mut peer.events).await else {
        panic!("Expected a book snapshot response");
    };

    peer.finish().await;

    assert_eq!(
        error.to_string(),
        "invalid Binance Futures order-book depth 4294967301; valid values are [5, 10, 20, 50, 100, 500, 1000]"
    );
    assert_eq!(response.correlation_id, request_id);
    assert_eq!(response.instrument_id, peer.instrument_id);
    assert_eq!(response.data.sequence, 456);
    assert!(
        uri.query()
            .unwrap()
            .split('&')
            .any(|query| query == "limit=1000")
    );
}
