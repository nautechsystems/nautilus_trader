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

//! Tests historical bar completion through the Binance data clients and kline routes.

use std::{collections::HashMap, num::NonZeroUsize, time::Duration};

use axum::{
    Json, Router,
    body::{Body, to_bytes},
    http::{StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::get,
};
use jiff::Timestamp;
use nautilus_binance::{
    common::{
        bar::BinanceBar,
        consts::{BINANCE_CLIENT_ID, BINANCE_VENUE},
        enums::BinanceProductType::{self, CoinM, Spot, UsdM},
    },
    config::{BinanceDataClientConfig, BinanceSpotMarketDataMode},
    futures::data::BinanceFuturesDataClient,
    spot::{
        data::BinanceSpotDataClient,
        sbe::spot::{
            WriteBuf,
            klines_response_codec::{KlinesResponseEncoder, encoder::KlinesEncoder},
        },
    },
};
use nautilus_common::{
    clients::DataClient,
    live::runner::replace_data_event_sender,
    messages::{
        DataEvent,
        data::{DataResponse, RequestBars, RequestCustomData, RequestInstrument},
    },
};
use nautilus_core::{Params, UUID4, UnixNanos, time::get_atomic_clock_realtime};
use nautilus_model::{
    data::{Bar, BarType, Data, DataType, custom::CustomData},
    identifiers::{ClientId, InstrumentId},
    instruments::Instrument,
    types::{Price, Quantity},
};
use rstest::rstest;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::{Value, json};

const MINUTE_MS: i64 = 60_000;
const PEER_CLIENT_ID: &str = "BAR-FIXTURE-CLIENT";
const HISTORICAL_OPEN_MS: i64 = 1_699_999_980_000;

type KlineHttpRequest = (Uri, tokio::sync::oneshot::Sender<Response>);

struct KlinePeer {
    client: Box<dyn DataClient>,
    instrument_id: InstrumentId,
    price_precision: u8,
    size_precision: u8,
    path: String,
    symbol: &'static str,
    events: tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    requests: tokio::sync::mpsc::UnboundedReceiver<KlineHttpRequest>,
    server: tokio::task::JoinHandle<()>,
}

impl KlinePeer {
    async fn start(product: BinanceProductType) -> Self {
        Self::start_with_us(product, false).await
    }

    async fn start_with_us(product: BinanceProductType, us: bool) -> Self {
        let (instrument_id, symbol, prefix, content_type, info) = match product {
            Spot if us => (
                "ETHBTC.BINANCE",
                "ETHBTC",
                "/api/v3",
                "application/json",
                include_bytes!("../test_data/spot/http_json/exchange_info_response.json")
                    .as_slice(),
            ),
            Spot => (
                "ETHUSDT.BINANCE",
                "ETHUSDT",
                "/api/v3",
                "application/sbe",
                include_bytes!("../test_data/spot/http_sbe/notional_min.sbe").as_slice(),
            ),
            UsdM => (
                "BTCUSDT-PERP.BINANCE",
                "BTCUSDT",
                "/fapi/v1",
                "application/json",
                include_bytes!("../test_data/futures/http_json/exchange_info_usdm.json").as_slice(),
            ),
            CoinM => (
                "BTCUSD_260925.BINANCE",
                "BTCUSD_260925",
                "/dapi/v1",
                "application/json",
                include_bytes!("../test_data/futures/http_json/exchange_info_delivery_coinm.json")
                    .as_slice(),
            ),
            _ => unreachable!(),
        };

        let info = if us {
            let mut info: Value = serde_json::from_slice(info).unwrap();
            info["symbols"][0]["filters"] = json!([
                {"filterType": "PRICE_FILTER", "minPrice": "0.00001", "maxPrice": "1000", "tickSize": "0.00001"},
                {"filterType": "LOT_SIZE", "minQty": "0.00001", "maxQty": "9000", "stepSize": "0.00001"}
            ]);
            serde_json::to_vec(&info).unwrap()
        } else {
            info.to_vec()
        };

        let (request_tx, requests) = tokio::sync::mpsc::unbounded_channel();
        let path = format!("{prefix}/klines");

        let server = Router::new()
            .route(
                &format!("{prefix}/exchangeInfo"),
                get(move || {
                    let info = info.clone();
                    async move { ([(header::CONTENT_TYPE, content_type)], info) }
                }),
            )
            .route(
                &path,
                get(move |uri: Uri| {
                    let request_tx = request_tx.clone();

                    async move {
                        let (send, reply) = tokio::sync::oneshot::channel();
                        request_tx.send((uri, send)).unwrap();
                        reply
                            .await
                            .unwrap_or_else(|_| StatusCode::SERVICE_UNAVAILABLE.into_response())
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
            us,
            spot_market_data_mode: BinanceSpotMarketDataMode::Json,
            base_url_http: Some(format!("http://{addr}")),
            max_retries: 0,
            ..Default::default()
        };

        let client_id = ClientId::from(PEER_CLIENT_ID);
        let client: Box<dyn DataClient> = match product {
            Spot => Box::new(BinanceSpotDataClient::new(client_id, config).unwrap()),
            _ => Box::new(BinanceFuturesDataClient::new(client_id, config, product).unwrap()),
        };

        let instrument_id = InstrumentId::from(instrument_id);
        let request_id = UUID4::new();

        let request = RequestInstrument::new(
            instrument_id,
            None,
            None,
            None,
            request_id,
            UnixNanos::default(),
            None,
        );

        client.request_instrument(request).unwrap();

        let publication = recv(&mut events).await;
        assert!(
            matches!(publication, DataEvent::Data(Data::Instrument(_))),
            "Expected an instrument update, received {publication:?}",
        );

        let DataEvent::Response(DataResponse::Instrument(response)) = recv(&mut events).await
        else {
            panic!("Expected an instrument response");
        };

        assert_eq!(response.correlation_id, request_id);
        assert_eq!(response.data.id(), instrument_id);

        Self {
            client,
            instrument_id,
            price_precision: response.data.price_precision(),
            size_precision: response.data.size_precision(),
            path,
            symbol,
            events,
            requests,
            server,
        }
    }

    fn bar_type(&self, spec: &str) -> BarType {
        format!("{}-{spec}", self.instrument_id).parse().unwrap()
    }

    async fn receive_request(
        &mut self,
        spec: &BarRequest,
    ) -> tokio::sync::oneshot::Sender<Response> {
        let (uri, send) = recv(&mut self.requests).await;
        let mut expected = HashMap::from([
            ("symbol", self.symbol.to_string()),
            ("interval", "1m".to_string()),
        ]);

        if let Some(start) = spec.start {
            expected.insert("startTime", start.as_millisecond().to_string());
        }

        if let Some(end) = spec.end {
            expected.insert("endTime", end.as_millisecond().to_string());
        }

        if let Some(limit) = spec.limit {
            expected.insert("limit", limit.to_string());
        }

        let query: HashMap<&str, String> =
            serde_urlencoded::from_str(uri.query().unwrap()).unwrap();
        assert_eq!(uri.path(), self.path);
        assert_eq!(query, expected);
        send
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
        assert!((&mut self.server).await.unwrap_err().is_cancelled());
    }
}

#[derive(Clone, Copy)]
enum BarKind {
    Core,
    Custom,
}

struct BarRequest {
    bar_type: BarType,
    client_id: Option<ClientId>,
    start: Option<Timestamp>,
    end: Option<Timestamp>,
    limit: Option<NonZeroUsize>,
    params: Option<Params>,
}

impl BarRequest {
    fn new(bar_type: BarType) -> Self {
        Self {
            bar_type,
            client_id: Some(ClientId::from("BAR-REQUEST-TEST")),
            start: None,
            end: None,
            limit: None,
            params: Some(Params::new(
                [("origin".to_owned(), json!("fixture"))].into(),
            )),
        }
    }

    fn data_type(&self) -> DataType {
        let metadata = Params::new(
            [
                ("bar_type".to_string(), json!(self.bar_type.to_string())),
                ("origin".to_string(), json!("custom-request")),
            ]
            .into(),
        );

        DataType::new(
            "BinanceBar",
            Some(metadata),
            Some("request-bars".to_string()),
        )
    }

    fn submit(&self, client: &dyn DataClient, kind: BarKind) -> (UUID4, anyhow::Result<()>) {
        let request_id = UUID4::new();
        let ts_init = UnixNanos::from(123_u64);

        let result = match kind {
            BarKind::Core => {
                let request = RequestBars::new(
                    self.bar_type,
                    self.start,
                    self.end,
                    self.limit,
                    self.client_id,
                    request_id,
                    ts_init,
                    self.params.clone(),
                );

                client.request_bars(request)
            }
            BarKind::Custom => {
                let request = RequestCustomData::new(
                    self.client_id.unwrap_or(*BINANCE_CLIENT_ID),
                    self.data_type(),
                    self.start,
                    self.end,
                    self.limit,
                    request_id,
                    ts_init,
                    self.params.clone(),
                );

                client.request_data(request)
            }
        };

        (request_id, result)
    }

    fn assert_response(
        &self,
        event: DataEvent,
        kind: BarKind,
        request_id: UUID4,
        oldest_response_time: UnixNanos,
        expected: &[BinanceBar],
    ) {
        let start = self
            .start
            .map(|value| UnixNanos::from(value.as_nanosecond() as u64));
        let end = self
            .end
            .map(|value| UnixNanos::from(value.as_nanosecond() as u64));

        let client_id = self.client_id.unwrap_or_else(|| match kind {
            BarKind::Core => ClientId::from(PEER_CLIENT_ID),
            BarKind::Custom => *BINANCE_CLIENT_ID,
        });

        let newest_response_time = get_atomic_clock_realtime().get_time_ns();

        let response_time = match (kind, event) {
            (BarKind::Core, DataEvent::Response(DataResponse::Bars(response))) => {
                let bars: Vec<_> = expected
                    .iter()
                    .map(|bar| Bar {
                        bar_type: bar.bar_type,
                        open: bar.open,
                        high: bar.high,
                        low: bar.low,
                        close: bar.close,
                        volume: bar.volume,
                        ts_event: bar.ts_event,
                        ts_init: bar.ts_init,
                    })
                    .collect();

                assert_eq!(response.correlation_id, request_id);
                assert_eq!(response.client_id, client_id);
                assert_eq!(response.bar_type, self.bar_type);
                assert_eq!(response.start, start);
                assert_eq!(response.end, end);
                assert_eq!(response.params, self.params);
                assert_eq!(response.data.as_ref(), bars.as_slice());
                response.ts_init
            }
            (BarKind::Custom, DataEvent::Response(DataResponse::Data(response))) => {
                let data_type = self.data_type();
                let rows = response.data.downcast_ref::<Vec<CustomData>>().unwrap();
                let instrument_id = self.bar_type.instrument_id().to_string();
                let bar_type = self.bar_type.to_string();
                assert_eq!(response.correlation_id, request_id);
                assert_eq!(response.client_id, client_id);
                assert_eq!(response.venue, Some(*BINANCE_VENUE));
                assert_eq!(response.data_type.type_name(), data_type.type_name());
                assert_eq!(response.data_type.metadata(), data_type.metadata());
                assert_eq!(response.data_type.identifier(), data_type.identifier());
                assert_eq!(response.start, start);
                assert_eq!(response.end, end);
                assert_eq!(response.params, self.params);
                assert_eq!(rows.len(), expected.len());

                for (row, bar) in rows.iter().zip(expected) {
                    assert_eq!(row.data.as_any().downcast_ref::<BinanceBar>(), Some(bar));
                    let metadata = row.data_type.metadata().unwrap();
                    assert_eq!(row.data_type.type_name(), "BinanceBar");
                    assert_eq!(row.data_type.identifier(), Some(bar_type.as_str()));
                    assert_eq!(metadata.get("bar_type"), Some(&json!(bar_type)));
                    assert_eq!(metadata.get("instrument_id"), Some(&json!(instrument_id)));
                }

                response.ts_init
            }
            (_, other) => panic!("Expected a bar response, received {other:?}"),
        };

        assert!((oldest_response_time..=newest_response_time).contains(&response_time));
    }
}

async fn recv<T>(receiver: &mut tokio::sync::mpsc::UnboundedReceiver<T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), receiver.recv())
        .await
        .expect("Timed out waiting for a test event")
        .expect("Test channel closed")
}

struct Kline {
    open_ms: i64,
    high: i64,
    low: i64,
    count: i64,
    quote_volume: i128,
}

impl Kline {
    fn new(open_ms: i64) -> Self {
        Self {
            open_ms,
            high: 13_050,
            low: 12_030,
            count: 31,
            quote_volume: 987_654,
        }
    }

    fn expected(&self, peer: &KlinePeer, bar_type: BarType, sbe: bool) -> BinanceBar {
        let boundary = ((self.open_ms + MINUTE_MS) * 1_000_000) as u64;
        let ts_event = UnixNanos::from(boundary - if sbe { 1_000 } else { 1_000_000 });
        let ts_init = UnixNanos::from(boundary);
        let open = Price::from_decimal_dp(dec!(123.4), peer.price_precision).unwrap();
        let high = Price::from_decimal_dp(dec!(130.5), peer.price_precision).unwrap();
        let low = Price::from_decimal_dp(dec!(120.3), peer.price_precision).unwrap();
        let close = Price::from_decimal_dp(dec!(128.7), peer.price_precision).unwrap();
        let volume = Quantity::from_decimal_dp(dec!(123), peer.size_precision).unwrap();

        BinanceBar::new(
            bar_type,
            open,
            high,
            low,
            close,
            volume,
            dec!(9876.54),
            31,
            dec!(53),
            dec!(4321.09),
            ts_event,
            ts_init,
        )
    }
}

fn kline_reply(sbe: bool, klines: &[Kline]) -> Response {
    if sbe {
        let mut bytes = vec![0_u8; 16 + 120 * klines.len()];
        let encoder = KlinesResponseEncoder::default().wrap(WriteBuf::new(&mut bytes), 8);
        let mut header = encoder.header(0);
        let mut encoder = header.parent().unwrap();
        encoder.price_exponent(-2);
        encoder.qty_exponent(-2);
        let mut rows = encoder.klines_encoder(klines.len() as u32, KlinesEncoder::default());
        for kline in klines {
            rows.advance().unwrap();
            rows.open_time(kline.open_ms * 1_000);
            rows.open_price(12_340);
            rows.high_price(kline.high);
            rows.low_price(kline.low);
            rows.close_price(12_870);
            rows.volume(&12_300_i128.to_le_bytes());
            rows.close_time((kline.open_ms + MINUTE_MS) * 1_000 - 1);
            rows.quote_volume(&kline.quote_volume.to_le_bytes());
            rows.num_trades(kline.count);
            rows.taker_buy_base_volume(&5_300_i128.to_le_bytes());
            rows.taker_buy_quote_volume(&432_109_i128.to_le_bytes());
        }

        ([(header::CONTENT_TYPE, "application/sbe")], bytes).into_response()
    } else {
        let rows: Vec<_> = klines.iter().map(kline_json).collect();

        Json(rows).into_response()
    }
}

fn kline_json(kline: &Kline) -> Value {
    let high = Decimal::new(kline.high, 2).to_string();
    let low = Decimal::new(kline.low, 2).to_string();
    json!([
        kline.open_ms,
        "123.4",
        high,
        low,
        "128.7",
        "123",
        kline.open_ms + MINUTE_MS - 1,
        "9876.54",
        kline.count,
        "53",
        "4321.09",
        "0"
    ])
}

fn failure_response(event: DataEvent, request_id: UUID4, reason: &str) -> Option<DataResponse> {
    let DataEvent::RequestFailed(failure) = event else {
        panic!("Expected a terminal request failure, received {event:?}");
    };

    assert_eq!(failure.request_id, request_id);
    assert!(
        failure.reason.contains(reason),
        "Expected {reason:?} in {:?}",
        failure.reason,
    );
    failure.response
}

#[rstest]
#[case::spot_sbe(Spot, false, 1000)]
#[case::spot_json(Spot, true, 1000)]
#[case::usd_m(UsdM, false, 1500)]
#[case::coin_m(CoinM, false, 1500)]
#[tokio::test]
async fn test_historical_bars_complete_with_rows_and_metadata(
    #[case] product: BinanceProductType,
    #[case] us: bool,
    #[case] limit: usize,
) {
    let mut peer = KlinePeer::start_with_us(product, us).await;
    let mut spec = BarRequest::new(peer.bar_type("1-MINUTE-LAST-EXTERNAL"));
    let start_ms = HISTORICAL_OPEN_MS + 2 * MINUTE_MS;
    let start_ns = start_ms as u64 * 1_000_000;
    let end_ns = (HISTORICAL_OPEN_MS + 3 * MINUTE_MS) as u64 * 1_000_000;
    spec.limit = NonZeroUsize::new(limit);

    let klines = [
        Kline::new(start_ms - 2 * MINUTE_MS),
        Kline::new(start_ms - MINUTE_MS),
        Kline::new(start_ms),
        Kline::new(start_ms + MINUTE_MS),
    ];

    let sbe = product == Spot && !us;
    let expected: Vec<_> = klines[1..3]
        .iter()
        .map(|kline| kline.expected(&peer, spec.bar_type, sbe))
        .collect();
    let clock = get_atomic_clock_realtime();

    for (now, start, end, rows) in [
        (end_ns - 1, start_ns, end_ns, &expected[..1]),
        (end_ns, start_ns, end_ns - 1, &expected[..1]),
        (end_ns, start_ns, end_ns, expected.as_slice()),
        (end_ns, start_ns + 1, end_ns, &expected[1..]),
    ] {
        spec.start = Some(Timestamp::from_nanosecond(i128::from(start)).unwrap());
        spec.end = Some(Timestamp::from_nanosecond(i128::from(end)).unwrap());
        let now = UnixNanos::from(now);
        clock.make_static();
        clock.set_time(now);

        for kind in [BarKind::Core, BarKind::Custom] {
            let (request_id, result) = spec.submit(peer.client.as_ref(), kind);
            result.unwrap();
            let reply = peer.receive_request(&spec).await;
            reply.send(kline_reply(sbe, &klines)).unwrap();

            let event = recv(&mut peer.events).await;
            spec.assert_response(event, kind, request_id, now, rows);
        }

        clock.make_realtime();
    }

    peer.finish().await;
}

#[rstest]
#[case(Spot)]
#[case(UsdM)]
#[case(CoinM)]
#[tokio::test]
async fn test_empty_historical_bars_complete_successfully(#[case] product: BinanceProductType) {
    let mut peer = KlinePeer::start(product).await;
    let mut spec = BarRequest::new(peer.bar_type("1-MINUTE-LAST-EXTERNAL"));
    spec.client_id = None;

    for kind in [BarKind::Core, BarKind::Custom] {
        let oldest_response_time = get_atomic_clock_realtime().get_time_ns();
        let (request_id, result) = spec.submit(peer.client.as_ref(), kind);
        result.unwrap();
        let reply = peer.receive_request(&spec).await;
        reply.send(kline_reply(product == Spot, &[])).unwrap();

        let event = recv(&mut peer.events).await;
        spec.assert_response(event, kind, request_id, oldest_response_time, &[]);
    }

    peer.finish().await;
}

#[rstest]
#[case(Spot)]
#[case(UsdM)]
#[case(CoinM)]
#[tokio::test]
async fn test_historical_bar_failures_complete_with_original_id(
    #[case] product: BinanceProductType,
) {
    let mut peer = KlinePeer::start(product).await;
    let spec = BarRequest::new(peer.bar_type("1-MINUTE-LAST-EXTERNAL"));

    let wire_error = if product == Spot {
        "SBE decode error"
    } else {
        "JSON error"
    };

    for kind in [BarKind::Core, BarKind::Custom] {
        let mut bad_row = Kline::new(HISTORICAL_OPEN_MS);
        bad_row.count = -1;

        let complete_wire = kline_reply(
            product == Spot,
            &[
                Kline::new(HISTORICAL_OPEN_MS),
                Kline::new(HISTORICAL_OPEN_MS + MINUTE_MS),
            ],
        );
        let (parts, body) = complete_wire.into_parts();
        let bytes = to_bytes(body, 2_048).await.unwrap();
        let truncated_wire =
            Response::from_parts(parts, Body::from(bytes.slice(..bytes.len() - 3)));

        let failures = [
            (
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"code": -1120, "msg": "Invalid fixture interval"})),
                )
                    .into_response(),
                "Invalid fixture interval",
            ),
            (b"malformed".as_slice().into_response(), wire_error),
            (truncated_wire, wire_error),
            (kline_reply(product == Spot, &[bad_row]), "negative"),
        ];

        for (response, reason) in failures {
            let (request_id, result) = spec.submit(peer.client.as_ref(), kind);
            result.unwrap();
            let reply = peer.receive_request(&spec).await;
            reply.send(response).unwrap();

            let event = recv(&mut peer.events).await;
            assert!(failure_response(event, request_id, reason).is_none());
        }
    }

    peer.finish().await;
}

#[rstest]
#[case(Spot)]
#[case(UsdM)]
#[case(CoinM)]
#[tokio::test]
async fn test_invalid_historical_ohlc_completes_both_requests_with_decode_failure(
    #[case] product: BinanceProductType,
) {
    let mut peer = KlinePeer::start(product).await;
    let spec = BarRequest::new(peer.bar_type("1-MINUTE-LAST-EXTERNAL"));

    for kind in [BarKind::Core, BarKind::Custom] {
        let mut bad_row = Kline::new(HISTORICAL_OPEN_MS);
        bad_row.high = 12_200;
        let (request_id, result) = spec.submit(peer.client.as_ref(), kind);
        result.unwrap();
        let reply = peer.receive_request(&spec).await;
        reply
            .send(kline_reply(product == Spot, &[bad_row]))
            .unwrap();

        let event = recv(&mut peer.events).await;
        assert!(failure_response(event, request_id, "high >= open").is_none());
    }

    peer.finish().await;
}

#[tokio::test]
async fn test_unrepresentable_spot_kline_volume_completes_both_requests_with_decode_failure() {
    let mut peer = KlinePeer::start(Spot).await;
    let spec = BarRequest::new(peer.bar_type("1-MINUTE-LAST-EXTERNAL"));

    for kind in [BarKind::Core, BarKind::Custom] {
        let mut bad_row = Kline::new(HISTORICAL_OPEN_MS);
        bad_row.quote_volume = i128::MAX;
        let (request_id, result) = spec.submit(peer.client.as_ref(), kind);
        result.unwrap();
        let reply = peer.receive_request(&spec).await;
        reply.send(kline_reply(true, &[bad_row])).unwrap();

        let event = recv(&mut peer.events).await;
        assert!(failure_response(event, request_id, "invalid Spot kline quote volume").is_none());
    }

    peer.finish().await;
}

#[tokio::test]
async fn test_null_spot_kline_price_completes_both_requests_with_decode_failure() {
    let mut peer = KlinePeer::start(Spot).await;
    let spec = BarRequest::new(peer.bar_type("1-MINUTE-LAST-EXTERNAL"));

    for kind in [BarKind::Core, BarKind::Custom] {
        let mut bad_row = Kline::new(HISTORICAL_OPEN_MS);
        bad_row.low = i64::MIN;
        let (request_id, result) = spec.submit(peer.client.as_ref(), kind);
        result.unwrap();
        let reply = peer.receive_request(&spec).await;
        reply.send(kline_reply(true, &[bad_row])).unwrap();

        let event = recv(&mut peer.events).await;
        assert!(failure_response(event, request_id, "null price in Spot kline").is_none());
    }

    peer.finish().await;
}

#[rstest]
#[case(Spot, false)]
#[case(Spot, true)]
#[case(UsdM, false)]
#[case(UsdM, true)]
#[case(CoinM, false)]
#[case(CoinM, true)]
#[tokio::test]
async fn test_historical_bar_failure_includes_usable_rows_before_failed_conversion(
    #[case] product: BinanceProductType,
    #[case] invalid_ohlc: bool,
) {
    let mut peer = KlinePeer::start(product).await;
    let mut spec = BarRequest::new(peer.bar_type("1-MINUTE-LAST-EXTERNAL"));
    let end_ms = HISTORICAL_OPEN_MS + 3 * MINUTE_MS;
    spec.start = Some(Timestamp::from_millisecond(HISTORICAL_OPEN_MS + MINUTE_MS).unwrap());
    spec.end = Some(Timestamp::from_millisecond(end_ms).unwrap());
    spec.limit = NonZeroUsize::new(4);
    let first = Kline::new(HISTORICAL_OPEN_MS);
    let expected = [first.expected(&peer, spec.bar_type, product == Spot)];
    let mut bad_row = Kline::new(HISTORICAL_OPEN_MS + MINUTE_MS);
    let reason = if invalid_ohlc {
        bad_row.high = 12_200;
        "high >= open"
    } else {
        bad_row.count = -1;
        "negative"
    };

    let rows = [
        Kline::new(HISTORICAL_OPEN_MS - MINUTE_MS),
        first,
        bad_row,
        Kline::new(HISTORICAL_OPEN_MS + 2 * MINUTE_MS),
    ];

    for kind in [BarKind::Core, BarKind::Custom] {
        let oldest_response_time = get_atomic_clock_realtime().get_time_ns();
        let (request_id, result) = spec.submit(peer.client.as_ref(), kind);
        result.unwrap();
        let reply = peer.receive_request(&spec).await;
        reply.send(kline_reply(product == Spot, &rows)).unwrap();

        let event = recv(&mut peer.events).await;
        let partial = failure_response(event, request_id, reason).unwrap();
        spec.assert_response(
            DataEvent::Response(partial),
            kind,
            request_id,
            oldest_response_time,
            &expected,
        );
    }

    peer.finish().await;
}

#[rstest]
#[case::timestamp_overflow(6, json!(i64::MAX), "timestamp overflows microseconds")]
#[case::invalid_price(1, json!("invalid"), "Invalid decimal")]
#[case::invalid_volume(5, json!("invalid"), "Invalid decimal")]
#[tokio::test]
async fn test_spot_json_bar_failure_includes_rows_before_normalization_failure(
    #[case] index: usize,
    #[case] value: Value,
    #[case] reason: &str,
) {
    let mut peer = KlinePeer::start_with_us(Spot, true).await;
    let mut spec = BarRequest::new(peer.bar_type("1-MINUTE-LAST-EXTERNAL"));
    let end_ms = HISTORICAL_OPEN_MS + 3 * MINUTE_MS;
    spec.start = Some(Timestamp::from_millisecond(HISTORICAL_OPEN_MS).unwrap());
    spec.end = Some(Timestamp::from_millisecond(end_ms).unwrap());
    spec.limit = NonZeroUsize::new(3);
    let first = Kline::new(HISTORICAL_OPEN_MS);
    let expected = [first.expected(&peer, spec.bar_type, false)];

    let mut rows = [
        kline_json(&first),
        kline_json(&Kline::new(HISTORICAL_OPEN_MS + MINUTE_MS)),
        kline_json(&Kline::new(HISTORICAL_OPEN_MS + 2 * MINUTE_MS)),
    ];

    rows[1][index] = value;

    for kind in [BarKind::Core, BarKind::Custom] {
        let oldest_response_time = get_atomic_clock_realtime().get_time_ns();
        let (request_id, result) = spec.submit(peer.client.as_ref(), kind);
        result.unwrap();
        let reply = peer.receive_request(&spec).await;
        reply.send(Json(&rows).into_response()).unwrap();

        let event = recv(&mut peer.events).await;
        let partial = failure_response(event, request_id, reason).unwrap();
        spec.assert_response(
            DataEvent::Response(partial),
            kind,
            request_id,
            oldest_response_time,
            &expected,
        );
    }

    peer.finish().await;
}

#[derive(Clone, Copy)]
enum Shutdown {
    Stop,
    Reset,
    Disconnect,
}

#[rstest]
#[case(Spot, Shutdown::Stop)]
#[case(Spot, Shutdown::Reset)]
#[case(Spot, Shutdown::Disconnect)]
#[case(UsdM, Shutdown::Stop)]
#[case(UsdM, Shutdown::Reset)]
#[case(UsdM, Shutdown::Disconnect)]
#[case(CoinM, Shutdown::Stop)]
#[case(CoinM, Shutdown::Reset)]
#[case(CoinM, Shutdown::Disconnect)]
#[tokio::test]
async fn test_historical_bars_complete_cancelled_requests_and_refuse_closed_admission(
    #[case] product: BinanceProductType,
    #[case] shutdown: Shutdown,
) {
    let mut peer = KlinePeer::start(product).await;
    let spec = BarRequest::new(peer.bar_type("1-MINUTE-LAST-EXTERNAL"));
    let (core_id, core_admission) = spec.submit(peer.client.as_ref(), BarKind::Core);
    core_admission.unwrap();
    let core_reply = peer.receive_request(&spec).await;
    let (custom_id, custom_admission) = spec.submit(peer.client.as_ref(), BarKind::Custom);
    custom_admission.unwrap();
    let custom_reply = peer.receive_request(&spec).await;

    match shutdown {
        Shutdown::Stop => peer.client.stop().unwrap(),
        Shutdown::Reset => peer.client.reset().unwrap(),
        Shutdown::Disconnect => peer.client.disconnect().await.unwrap(),
    }

    let expected = HashMap::from([
        (core_id, "Binance bar request cancelled"),
        (custom_id, "Binance custom bar request cancelled"),
    ]);
    let mut failures = HashMap::new();

    for _ in 0..expected.len() {
        let event = recv(&mut peer.events).await;

        let DataEvent::RequestFailed(failure) = event else {
            panic!("Expected cancellation failure, received {event:?}");
        };

        assert!(failure.response.is_none());
        assert!(
            failures
                .insert(failure.request_id, failure.reason)
                .is_none()
        );
    }

    assert_eq!(
        failures
            .iter()
            .map(|(id, reason)| (*id, reason.as_str()))
            .collect::<HashMap<_, _>>(),
        expected,
    );

    for kind in [BarKind::Core, BarKind::Custom] {
        let (_, result) = spec.submit(peer.client.as_ref(), kind);
        let reason = result.unwrap_err().to_string();
        assert_eq!(reason, "task group admission is closed");
    }

    peer.finish().await;
    drop((core_reply, custom_reply));
}

#[rstest]
#[case(Spot, 1000)]
#[case(UsdM, 1500)]
#[case(CoinM, 1500)]
#[tokio::test]
async fn test_historical_bars_refuse_invalid_limits_and_specs_without_events(
    #[case] product: BinanceProductType,
    #[case] max: usize,
) {
    let mut peer = KlinePeer::start(product).await;
    let mut spec = BarRequest::new(peer.bar_type("1-MINUTE-LAST-EXTERNAL"));

    for kind in [BarKind::Core, BarKind::Custom] {
        let mut invalid_limits = vec![max + 1];
        invalid_limits.extend(usize::try_from(u64::from(u32::MAX) + 2));

        for limit in invalid_limits {
            spec.limit = NonZeroUsize::new(limit);
            let (_, result) = spec.submit(peer.client.as_ref(), kind);
            assert_eq!(
                result.unwrap_err().to_string(),
                format!("Binance kline limit {limit} exceeds {max}"),
            );
        }

        spec.limit = NonZeroUsize::new(1);

        for (bar_spec, reason) in [
            ("1-MINUTE-LAST-INTERNAL", "EXTERNAL aggregation"),
            ("1-MINUTE-MARK-EXTERNAL", "LAST price type"),
            ("1-TICK-LAST-EXTERNAL", "time aggregation"),
        ] {
            spec.bar_type = peer.bar_type(bar_spec);
            let (_, result) = spec.submit(peer.client.as_ref(), kind);
            let actual = result.unwrap_err().to_string();
            assert!(actual.contains(reason), "Expected {reason:?} in {actual:?}");
        }

        spec.bar_type = peer.bar_type("1-MINUTE-LAST-EXTERNAL");
    }

    peer.finish().await;
}
