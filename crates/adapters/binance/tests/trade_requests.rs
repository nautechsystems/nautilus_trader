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

//! Tests historical trade requests through the Binance data client and public REST routes.

use std::{
    collections::{HashMap, HashSet},
    num::NonZeroUsize,
    time::Duration,
};

use axum::{
    Json, Router,
    http::{StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::get,
};
use jiff::SignedDuration;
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
            SBE_SCHEMA_ID, SBE_SCHEMA_VERSION, agg_trades_response_codec, trades_response_codec,
        },
    },
};
use nautilus_common::{
    clients::DataClient,
    live::runner::replace_data_event_sender,
    messages::{
        DataEvent,
        data::{DataResponse, RequestInstrument, RequestTrades},
    },
};
use nautilus_core::{Params, UUID4, UnixNanos, time::get_atomic_clock_realtime};
use nautilus_model::{
    data::{Data, TradeTick},
    enums::AggressorSide,
    identifiers::{ClientId, InstrumentId, TradeId},
    instruments::Instrument,
    types::{Price, Quantity},
};
use rstest::rstest;
use rust_decimal_macros::dec;
use serde_json::json;

type TradeHttpRequest = (Uri, tokio::sync::oneshot::Sender<Response>);

struct TradePeer {
    client: Box<dyn DataClient>,
    instrument_id: InstrumentId,
    price_precision: u8,
    size_precision: u8,
    prefix: &'static str,
    symbol: &'static str,
    events: tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    requests: tokio::sync::mpsc::UnboundedReceiver<TradeHttpRequest>,
    server: tokio::task::JoinHandle<()>,
}

impl TradePeer {
    async fn start(product: BinanceProductType) -> Self {
        let (instrument_id, symbol, prefix, content_type, info) = match product {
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

        let (request_tx, requests) = tokio::sync::mpsc::unbounded_channel();

        let trades = get(move |uri: Uri| {
            let request_tx = request_tx.clone();

            async move {
                let (send, reply) = tokio::sync::oneshot::channel();
                request_tx.send((uri, send)).unwrap();
                reply
                    .await
                    .unwrap_or_else(|_| StatusCode::SERVICE_UNAVAILABLE.into_response())
            }
        });

        let server = Router::new()
            .route(
                &format!("{prefix}/exchangeInfo"),
                get(move || async move { ([(header::CONTENT_TYPE, content_type)], info) }),
            )
            .route(&format!("{prefix}/trades"), trades.clone())
            .route(&format!("{prefix}/aggTrades"), trades);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(sender);

        let config = BinanceDataClientConfig {
            product_type: product,
            spot_market_data_mode: BinanceSpotMarketDataMode::Json,
            base_url_http: Some(format!("http://{addr}")),
            max_retries: 0,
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

        let DataEvent::Response(DataResponse::Instrument(response)) = recv(&mut events).await
        else {
            panic!("Expected an instrument response");
        };

        assert_eq!(response.correlation_id, request_id);
        assert_eq!(response.instrument_id, instrument_id);

        Self {
            client,
            instrument_id,
            price_precision: response.data.price_precision(),
            size_precision: response.data.size_precision(),
            prefix,
            symbol,
            events,
            requests,
            server,
        }
    }

    fn request(&self, limit: usize) -> RequestTrades {
        RequestTrades::new(
            self.instrument_id,
            None,
            None,
            NonZeroUsize::new(limit),
            Some(ClientId::from("TRADE-REQUEST-TEST")),
            UUID4::new(),
            UnixNanos::from(321_u64),
            Some(Params::new(
                [("test_param".to_owned(), json!("original"))].into(),
            )),
        )
    }

    async fn finish(&mut self) {
        self.client.disconnect().await.unwrap();
        assert_eq!(
            self.events.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty
        );
        assert_eq!(
            self.requests.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty,
        );
        self.server.abort();
        assert!((&mut self.server).await.unwrap_err().is_cancelled());
    }
}

async fn recv<T>(receiver: &mut tokio::sync::mpsc::UnboundedReceiver<T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), receiver.recv())
        .await
        .expect("Timed out waiting for a test event")
        .expect("Test channel closed")
}

fn trade_reply(
    product: BinanceProductType,
    bounded: bool,
    time_millis: i64,
    sizes: &[i64],
) -> Response {
    match product {
        Spot => spot_trade_reply(bounded, time_millis, sizes),
        _ => futures_trade_reply(product, bounded, time_millis, sizes),
    }
}

fn spot_trade_reply(bounded: bool, time_millis: i64, sizes: &[i64]) -> Response {
    let (block_len, template, entry_len) = if bounded {
        (
            agg_trades_response_codec::SBE_BLOCK_LENGTH,
            agg_trades_response_codec::SBE_TEMPLATE_ID,
            50_u16,
        )
    } else {
        (
            trades_response_codec::SBE_BLOCK_LENGTH,
            trades_response_codec::SBE_TEMPLATE_ID,
            42_u16,
        )
    };

    let mut bytes = Vec::new();
    for value in [block_len, template, SBE_SCHEMA_ID, SBE_SCHEMA_VERSION] {
        bytes.extend_from_slice(&value.to_le_bytes());
    }

    bytes.extend_from_slice(&[(-1_i8).cast_unsigned(), 0]);
    bytes.extend_from_slice(&entry_len.to_le_bytes());
    bytes.extend_from_slice(&u32::try_from(sizes.len()).unwrap().to_le_bytes());

    let rows = [(51_i64, 420_112_i64, true), (52, 420_123, false)];
    for (index, ((id, price, buyer_maker), size)) in rows.into_iter().zip(sizes).enumerate() {
        let index = i64::try_from(index).unwrap();
        bytes.extend_from_slice(&id.to_le_bytes());
        bytes.extend_from_slice(&price.to_le_bytes());
        bytes.extend_from_slice(&size.to_le_bytes());
        bytes.extend_from_slice(&981_i64.to_le_bytes());
        if bounded {
            bytes.extend_from_slice(&982_i64.to_le_bytes());
        }

        bytes.extend_from_slice(&((time_millis + index) * 1000 + 789).to_le_bytes());
        bytes.extend_from_slice(&[u8::from(buyer_maker), 1]);
    }

    ([(header::CONTENT_TYPE, "application/sbe")], bytes).into_response()
}

fn futures_trade_reply(
    product: BinanceProductType,
    bounded: bool,
    time_millis: i64,
    sizes: &[i64],
) -> Response {
    let (extra_quantity_field, extra_quantity) = if product == CoinM {
        ("baseQty", "0.123")
    } else {
        ("quoteQty", "97531.13")
    };

    let rows: Vec<_> = [(51, "42011.2", true), (52, "42012.3", false)]
        .into_iter()
        .zip(sizes)
        .enumerate()
        .map(|(index, ((id, price, buyer_maker), size))| {
            let time = time_millis + i64::try_from(index).unwrap();

            if bounded {
                json!({
                    "a": id, "p": price, "q": size.to_string(),
                    "f": 981, "l": 982, "T": time, "m": buyer_maker,
                })
            } else {
                json!({
                    "id": id, "price": price, "qty": size.to_string(),
                    "time": time, "isBuyerMaker": buyer_maker,
                    extra_quantity_field: extra_quantity,
                })
            }
        })
        .collect();

    Json(rows).into_response()
}

#[rstest]
#[case::recent(false, false)]
#[case::bounded(true, false)]
#[case::recent_empty(false, true)]
#[case::bounded_empty(true, true)]
#[tokio::test]
async fn test_trade_request_completes_with_original_metadata_and_event_times(
    #[values(Spot, UsdM, CoinM)] product: BinanceProductType,
    #[case] bounded: bool,
    #[case] empty: bool,
) {
    let mut peer = TradePeer::start(product).await;
    let clock = get_atomic_clock_realtime();
    let time_millis =
        (clock.get_time_ns().to_datetime_utc() - SignedDuration::from_mins(5)).as_millisecond();
    let base_time = UnixNanos::from_millis(u64::try_from(time_millis).unwrap());
    let start = UnixNanos::from(base_time.as_u64() - 999_876);
    let end = UnixNanos::from(base_time.as_u64() + 2_000_999);
    let mut request = peer.request(1000);
    request.start = bounded.then(|| start.to_datetime_utc());
    request.end = bounded.then(|| end.to_datetime_utc());

    if empty {
        request.limit = None;
        request.client_id = None;
    }

    let request_id = request.request_id;
    let client_id = request.client_id.unwrap_or(*BINANCE_CLIENT_ID);
    let params = request.params.clone();
    peer.client.request_trades(request).unwrap();

    let (uri, reply) = recv(&mut peer.requests).await;
    let query =
        serde_urlencoded::from_str::<HashMap<String, String>>(uri.query().unwrap()).unwrap();

    let route = if bounded { "aggTrades" } else { "trades" };
    let mut expected_query = HashMap::from([("symbol".to_owned(), peer.symbol.to_owned())]);
    if !empty {
        expected_query.insert("limit".to_owned(), "1000".to_owned());
    }

    if bounded {
        expected_query.insert("startTime".to_owned(), (time_millis - 1).to_string());
        expected_query.insert("endTime".to_owned(), (time_millis + 2).to_string());
    }

    let response_start = clock.get_time_ns();

    let sizes: &[i64] = if empty { &[] } else { &[2, 3] };
    reply
        .send(trade_reply(product, bounded, time_millis, sizes))
        .unwrap();

    let DataEvent::Response(DataResponse::Trades(response)) = recv(&mut peer.events).await else {
        panic!("Expected a trades response");
    };

    let response_end = clock.get_time_ns();
    peer.finish().await;

    assert_eq!(uri.path(), format!("{}/{route}", peer.prefix));
    assert_eq!(query, expected_query);
    assert_eq!(response.correlation_id, request_id);
    assert_eq!(response.client_id, client_id);
    assert_eq!(response.instrument_ids, [peer.instrument_id]);
    assert_eq!(response.start, bounded.then_some(start));
    assert_eq!(response.end, bounded.then_some(end));
    assert_eq!(response.params, params);
    assert!(response_start < response.ts_init && response.ts_init < response_end);

    if empty {
        assert!(response.data.is_empty());
        return;
    }

    let spot_offset = if product == Spot { 789_000 } else { 0 };
    let expected = [
        ("51", dec!(42011.2), dec!(2), AggressorSide::Sell, 0),
        ("52", dec!(42012.3), dec!(3), AggressorSide::Buy, 1_000_000),
    ]
    .map(|(id, price, size, side, offset)| {
        let time = UnixNanos::from(base_time.as_u64() + offset + spot_offset);

        TradeTick::new(
            peer.instrument_id,
            Price::from_decimal_dp(price, peer.price_precision).unwrap(),
            Quantity::from_decimal_dp(size, peer.size_precision).unwrap(),
            side,
            TradeId::new(id),
            time,
            time,
        )
    });

    assert_eq!(response.data.as_ref(), expected.as_slice());

    for trade in response.data.iter() {
        assert_eq!(trade.price.precision, peer.price_precision);
        assert_eq!(trade.size.precision, peer.size_precision);
    }
}

#[rstest]
#[case::start("startTime", true)]
#[case::end("endTime", false)]
#[tokio::test]
async fn test_spot_trade_request_routes_each_one_sided_bound(
    #[case] bound_key: &str,
    #[case] start_bound: bool,
) {
    let mut peer = TradePeer::start(Spot).await;
    let boundary = UnixNanos::from_millis(1_700_000_000_123);
    let mut request = peer.request(17);
    request.start = start_bound.then(|| boundary.to_datetime_utc());
    request.end = (!start_bound).then(|| boundary.to_datetime_utc());
    let request_id = request.request_id;
    peer.client.request_trades(request).unwrap();

    let (uri, reply) = recv(&mut peer.requests).await;
    let query =
        serde_urlencoded::from_str::<HashMap<String, String>>(uri.query().unwrap()).unwrap();
    reply.send(spot_trade_reply(true, 0, &[])).unwrap();

    let DataEvent::Response(DataResponse::Trades(response)) = recv(&mut peer.events).await else {
        panic!("Expected a trades response");
    };

    peer.finish().await;

    assert_eq!(uri.path(), "/api/v3/aggTrades");
    assert_eq!(
        query,
        HashMap::from([
            ("symbol".to_owned(), peer.symbol.to_owned()),
            ("limit".to_owned(), "17".to_owned()),
            (bound_key.to_owned(), "1700000000123".to_owned()),
        ])
    );
    assert_eq!(response.correlation_id, request_id);
    assert_eq!(response.start, start_bound.then_some(boundary));
    assert_eq!(response.end, (!start_bound).then_some(boundary));
    assert!(response.data.is_empty());
}

enum TradeFailure {
    Fetch,
    Decode,
    InvalidQuantity,
}

#[rstest]
#[case::fetch(TradeFailure::Fetch)]
#[case::decode(TradeFailure::Decode)]
#[case::invalid_quantity(TradeFailure::InvalidQuantity)]
#[tokio::test]
async fn test_trade_request_completes_with_provider_failure(
    #[values(Spot, UsdM, CoinM)] product: BinanceProductType,
    #[case] cause: TradeFailure,
) {
    let mut peer = TradePeer::start(product).await;
    let request = peer.request(17);
    let request_id = request.request_id;
    peer.client.request_trades(request).unwrap();
    let (_, reply) = recv(&mut peer.requests).await;

    let (payload, expected) = match cause {
        TradeFailure::Fetch => (
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"code": -1121, "msg": "unknown symbol"})),
            )
                .into_response(),
            "unknown symbol",
        ),
        TradeFailure::Decode if product == Spot => (
            (
                [(header::CONTENT_TYPE, "application/sbe")],
                Vec::<u8>::new(),
            )
                .into_response(),
            "SBE decode",
        ),
        TradeFailure::Decode => (
            ([(header::CONTENT_TYPE, "application/json")], "[").into_response(),
            "JSON",
        ),
        TradeFailure::InvalidQuantity => {
            (trade_reply(product, false, 1_700_000_000_123, &[0]), "size")
        }
    };

    reply.send(payload).unwrap();

    let DataEvent::RequestFailed(failure) = recv(&mut peer.events).await else {
        panic!("Expected a trades failure");
    };

    peer.finish().await;

    assert_eq!(failure.request_id, request_id);
    assert!(failure.reason.contains(expected), "{failure:?}");
    assert!(failure.response.is_none());
}

#[rstest]
#[tokio::test]
async fn test_trade_request_refuses_original_limit_before_narrowing(
    #[values(Spot, UsdM, CoinM)] product: BinanceProductType,
) {
    let mut peer = TradePeer::start(product).await;
    let mut invalid_limits = vec![1001];
    if let Ok(wraps_to_one) = usize::try_from(u64::from(u32::MAX) + 2) {
        invalid_limits.push(wraps_to_one);
    }

    for limit in invalid_limits {
        let error = peer.client.request_trades(peer.request(limit)).unwrap_err();

        let product = if product == Spot { "Spot" } else { "Futures" };
        assert_eq!(
            error.to_string(),
            format!("Binance {product} trade limit must not exceed 1000")
        );
    }

    peer.finish().await;
}

#[rstest]
#[tokio::test]
async fn test_trade_request_shutdown_completes_active_and_refuses_new_requests(
    #[values(Spot, UsdM, CoinM)] product: BinanceProductType,
    #[values(false, true)] reset: bool,
) {
    let mut peer = TradePeer::start(product).await;
    let requests = [peer.request(17), peer.request(23)];
    let mut pending = HashSet::from(requests.each_ref().map(|request| request.request_id));
    let mut replies = Vec::new();

    for request in requests {
        peer.client.request_trades(request).unwrap();
        let (_, reply) = recv(&mut peer.requests).await;
        replies.push(reply);
    }

    if reset {
        peer.client.reset().unwrap();
    } else {
        peer.client.stop().unwrap();
    }

    for _ in 0..replies.len() {
        let DataEvent::RequestFailed(failure) = recv(&mut peer.events).await else {
            panic!("Expected a cancelled trades failure");
        };

        assert!(pending.remove(&failure.request_id), "{failure:?}");
        assert_eq!(failure.reason, "Binance trade request cancelled");
        assert!(failure.response.is_none());
    }

    let refused = peer.client.request_trades(peer.request(17)).unwrap_err();

    for reply in replies {
        let _ = reply.send(trade_reply(product, false, 1_700_000_000_123, &[2]));
    }

    peer.finish().await;

    assert_eq!(refused.to_string(), "task group admission is closed");
    assert!(pending.is_empty());
}
