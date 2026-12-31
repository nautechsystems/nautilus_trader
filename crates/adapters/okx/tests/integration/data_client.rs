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

//! Integration tests for `OKXDataClient`.

use std::{
    collections::HashMap,
    net::SocketAddr,
    num::NonZeroUsize,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Router,
    extract::{
        Query, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::StatusCode,
    response::{IntoResponse, Json, Response},
    routing::get,
};
use futures_util::StreamExt;
use nautilus_common::{
    clients::DataClient,
    live::runner::replace_data_event_sender,
    messages::{
        DataEvent, DataResponse,
        data::{
            BookResponse, InstrumentResponse, InstrumentsResponse, RequestBars,
            RequestBookSnapshot, RequestFundingRates, RequestInstrument, RequestInstruments,
            RequestOptionChainReferencePrice, RequestTrades, SubscribeBookDepth,
            SubscribeInstrument, SubscribeInstrumentStatus, SubscribeQuotes, SubscribeTrades,
            UnsubscribeBookDepth, UnsubscribeQuotes, UnsubscribeTrades,
        },
    },
    testing::wait_until_async,
};
use nautilus_core::{Params, UUID4, UnixNanos, time::get_atomic_clock_realtime};
use nautilus_model::{
    data::{Bar, BarType, Data, TradeTick},
    enums::{AggressorSide, BookType},
    identifiers::{ClientId, InstrumentId, OptionSeriesId, TradeId},
    instruments::{Instrument, InstrumentAny},
    types::{Price, Quantity},
};
use nautilus_okx::{
    common::{
        consts::{OKX_CLIENT_ID, OKX_VENUE, resolve_book_depth},
        enums::{OKXContractType, OKXEnvironment, OKXInstrumentType},
    },
    config::OKXDataClientConfig,
    data::OKXDataClient,
};
use nautilus_testkit::events::collect_data_events_until_response;
use rstest::rstest;
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use ustr::Ustr;

#[derive(Clone, Default)]
struct TestServerState {
    instrument_queries: Arc<tokio::sync::Mutex<Vec<HashMap<String, String>>>>,
    option_summary_queries: Arc<tokio::sync::Mutex<Vec<HashMap<String, String>>>>,
    rpi_book_queries: Arc<tokio::sync::Mutex<Vec<HashMap<String, String>>>>,
    spread_queries: Arc<tokio::sync::Mutex<Vec<HashMap<String, String>>>>,
    fail_spreads: bool,
    fail_instruments: bool,
    fail_rpi_book: bool,
    instrument_response: Option<Value>,
    option_summary_response: Option<Value>,
    spread_response: Option<Value>,
}

fn load_test_data(filename: &str) -> Value {
    crate::common::load_test_json(filename)
}

fn spread_response(params: &HashMap<String, String>) -> Value {
    let mut payload = load_test_data("http_get_spreads.json");

    if let Some(sprd_id) = params.get("sprdId")
        && let Some(data) = payload.get_mut("data").and_then(Value::as_array_mut)
    {
        data.retain(|item| item.get("sprdId").and_then(Value::as_str) == Some(sprd_id));
    }

    payload
}

fn create_router(state: TestServerState) -> Router {
    let instruments_state = state.clone();
    let option_summary_state = state.clone();
    let rpi_book_state = state.clone();
    let spreads_state = state;

    Router::new()
        .route(
            "/api/v5/public/instruments",
            get(move |Query(params): Query<HashMap<String, String>>| {
                let state = instruments_state.clone();
                async move {
                    state.instrument_queries.lock().await.push(params);

                    if state.fail_instruments {
                        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                    }

                    let response = state
                        .instrument_response
                        .unwrap_or_else(|| load_test_data("http_get_instruments_spot.json"));
                    Json(response).into_response()
                }
            }),
        )
        .route(
            "/api/v5/public/opt-summary",
            get(move |Query(params): Query<HashMap<String, String>>| {
                let state = option_summary_state.clone();
                async move {
                    state.option_summary_queries.lock().await.push(params);

                    match state.option_summary_response {
                        Some(response) => Json(response).into_response(),
                        None => (StatusCode::INTERNAL_SERVER_ERROR, "unavailable").into_response(),
                    }
                }
            }),
        )
        .route(
            "/api/v5/market/books-rpi",
            get(move |Query(params): Query<HashMap<String, String>>| {
                let state = rpi_book_state.clone();
                async move {
                    state.rpi_book_queries.lock().await.push(params);

                    if state.fail_rpi_book {
                        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                    }

                    Json(load_test_data("http_get_rpi_order_book.json")).into_response()
                }
            }),
        )
        .route(
            "/api/v5/sprd/spreads",
            get(move |Query(params): Query<HashMap<String, String>>| {
                let state = spreads_state.clone();
                async move {
                    state.spread_queries.lock().await.push(params.clone());

                    if state.fail_spreads {
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(json!({
                                "code": "50000",
                                "msg": "spread endpoint unavailable",
                                "data": []
                            })),
                        )
                            .into_response();
                    }

                    let response = state
                        .spread_response
                        .unwrap_or_else(|| spread_response(&params));
                    Json(response).into_response()
                }
            }),
        )
        .route("/api/v5/market/candles", candles_route())
        .route("/api/v5/market/history-candles", candles_route())
}

/// Closed minute candles for `CANDLES_FIRST` and the day after, answered as OKX does:
/// newest first, `before` and `after` as exclusive bounds on the open time.
fn candles_route() -> axum::routing::MethodRouter {
    get(|Query(params): Query<HashMap<String, String>>| async move {
        let template = load_test_data("http_get_candlesticks.json")["data"][0].clone();
        let first_ms = CANDLES_FIRST
            .parse::<jiff::Timestamp>()
            .unwrap()
            .as_millisecond();
        let after = params.get("after").map(|v| v.parse::<i64>().unwrap());
        let before = params.get("before").map(|v| v.parse::<i64>().unwrap());
        let limit = params
            .get("limit")
            .map_or(100, |v| v.parse::<usize>().unwrap());

        let data: Vec<Value> = (0..1_440)
            .rev()
            .map(|index| first_ms + index * 60_000)
            .filter(|ts| after.is_none_or(|a| *ts < a) && before.is_none_or(|b| *ts > b))
            .take(limit)
            .map(|ts| {
                let mut candle = template.clone();
                candle[0] = json!(ts.to_string());
                candle[8] = json!("1");
                candle
            })
            .collect();

        Json(json!({"code": "0", "msg": "", "data": data}))
    })
}

const CANDLES_FIRST: &str = "2026-09-01T00:00:00Z";

async fn start_test_server(state: TestServerState) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind failed");
    let addr = listener.local_addr().expect("local_addr");
    let router = create_router(state);
    tokio::spawn(async move { axum::serve(listener, router).await.expect("serve failed") });
    addr
}

#[derive(Clone, Default)]
struct WsTeardownState {
    opened: Arc<AtomicUsize>,
    closed: Arc<AtomicUsize>,
}

async fn handle_public_ws_upgrade(
    ws: WebSocketUpgrade,
    State(state): State<Arc<WsTeardownState>>,
) -> Response {
    ws.on_upgrade(move |socket| handle_public_ws_socket(socket, state))
}

async fn handle_public_ws_socket(mut socket: WebSocket, state: Arc<WsTeardownState>) {
    state.opened.fetch_add(1, Ordering::Relaxed);

    while socket.next().await.is_some() {}
    state.closed.fetch_add(1, Ordering::Relaxed);
}

async fn start_data_session_failure_server() -> (SocketAddr, Arc<WsTeardownState>) {
    let ws_state = Arc::new(WsTeardownState::default());
    let router = create_router(TestServerState::default()).route(
        "/ws/public",
        get(handle_public_ws_upgrade).with_state(Arc::clone(&ws_state)),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind failed");
    let addr = listener.local_addr().expect("local_addr");
    tokio::spawn(async move { axum::serve(listener, router).await.expect("serve failed") });
    (addr, ws_state)
}

fn create_test_data_client(
    addr: SocketAddr,
    load_spreads: bool,
) -> (
    OKXDataClient,
    tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) {
    create_test_data_client_with_config(
        addr,
        OKXDataClientConfig {
            load_spreads,
            ..OKXDataClientConfig::default()
        },
    )
}

fn create_test_data_client_with_config(
    addr: SocketAddr,
    config: OKXDataClientConfig,
) -> (
    OKXDataClient,
    tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    replace_data_event_sender(tx);

    let base_url = format!("http://{addr}");

    let config = OKXDataClientConfig {
        base_url_http: Some(base_url),
        base_url_ws_public: Some(format!("ws://{addr}/ws/public")),
        base_url_ws_business: Some(format!("ws://{addr}/ws/business")),
        environment: OKXEnvironment::Live,
        http_timeout_secs: 5,
        max_retries: 0,
        retry_delay_initial_ms: 1,
        retry_delay_max_ms: 1,
        ..config
    };

    let client = OKXDataClient::new(*OKX_CLIENT_ID, config).expect("OKX data client");
    (client, rx)
}

#[tokio::test]
async fn test_failed_connect_tears_down_public_websocket_before_retry() {
    let (addr, ws_state) = start_data_session_failure_server().await;
    let (mut client, _rx) = create_test_data_client(addr, true);
    for attempt in 1..=2 {
        let error = client.connect().await.unwrap_err();
        assert!(
            error.to_string().contains("business websocket"),
            "expected business WebSocket failure after public transport started: {error}"
        );

        wait_until_async(
            || {
                let ws_state = Arc::clone(&ws_state);
                async move { ws_state.closed.load(Ordering::Relaxed) >= attempt }
            },
            Duration::from_secs(5),
        )
        .await;

        assert_eq!(
            ws_state.opened.load(Ordering::Relaxed),
            attempt,
            "each connect attempt must open a fresh public WebSocket"
        );
        assert_eq!(
            ws_state.closed.load(Ordering::Relaxed),
            attempt,
            "failed connect must close the public WebSocket before retry"
        );
    }
}

fn request_instruments() -> RequestInstruments {
    RequestInstruments::new(
        None,
        None,
        Some(*OKX_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
    )
}

fn request_instrument(instrument_id: &str) -> RequestInstrument {
    RequestInstrument::new(
        InstrumentId::from(instrument_id),
        None,
        None,
        Some(*OKX_CLIENT_ID),
        UUID4::new(),
        UnixNanos::default(),
        None,
    )
}

fn instruments_response(events: &[DataEvent]) -> &InstrumentsResponse {
    events
        .iter()
        .find_map(|event| match completed_response(event) {
            Some(DataResponse::Instruments(response)) => Some(response),
            _ => None,
        })
        .unwrap_or_else(|| {
            panic!("expected a completed DataResponse::Instruments, received {events:?}")
        })
}

fn instrument_response(events: &[DataEvent]) -> Option<&InstrumentResponse> {
    events
        .iter()
        .find_map(|event| match completed_response(event) {
            Some(DataResponse::Instrument(response)) => Some(response.as_ref()),
            _ => None,
        })
}

fn completed_response(event: &DataEvent) -> Option<&DataResponse> {
    match event {
        DataEvent::ResponseEnvelope(envelope) if envelope.completed() => envelope.response(),
        _ => None,
    }
}

fn book_response(events: &[DataEvent]) -> Option<&BookResponse> {
    events.iter().find_map(|event| match event {
        DataEvent::Response(DataResponse::Book(response)) => Some(response),
        _ => None,
    })
}

#[rstest]
#[case::depth_0_passes_through(0, 0)]
#[case::depth_400_passes_through(400, 400)]
#[case::depth_50_passes_through(50, 50)]
#[case::depth_1_clamps_to_50(1, 50)]
#[case::depth_51_clamps_to_400(51, 400)]
#[case::depth_500_clamps_to_400(500, 400)]
fn test_resolve_book_depth(#[case] raw_depth: usize, #[case] expected: usize) {
    assert_eq!(resolve_book_depth(raw_depth), expected);
}

#[rstest]
#[tokio::test]
async fn test_request_instruments_includes_spreads_when_enabled() {
    let state = TestServerState::default();
    let addr = start_test_server(state.clone()).await;
    let (client, mut rx) = create_test_data_client(addr, true);

    let request = request_instruments();
    let request_id = request.request_id;
    client
        .request_instruments(request)
        .expect("request_instruments");

    let events =
        collect_data_events_until_response(&mut rx, request_id, Duration::from_secs(5)).await;
    let response = instruments_response(&events);

    let published: Vec<_> = events
        .iter()
        .take_while(|event| completed_response(event).is_none())
        .filter_map(|event| match event {
            DataEvent::Data(Data::Instrument(instrument)) => {
                Some((instrument.id(), instrument.price_increment()))
            }
            _ => None,
        })
        .collect();

    let returned: Vec<_> = response
        .data
        .iter()
        .map(|instrument| (instrument.id(), instrument.price_increment()))
        .collect();
    assert_eq!(published, returned);
    let rpi_instrument = response
        .data
        .iter()
        .find(|instrument| instrument.id() == InstrumentId::from("BTC-USD.OKX"))
        .expect("BTC-USD instrument");

    let InstrumentAny::CurrencyPair(rpi_pair) = rpi_instrument else {
        panic!("expected BTC-USD currency pair");
    };

    let rpi_info = rpi_pair.info.as_ref().expect("RPI spacing info");

    let spread_ids = response
        .data
        .iter()
        .filter_map(|instrument| match instrument {
            InstrumentAny::CryptoFuturesSpread(spread) => Some(spread.id.to_string()),
            _ => None,
        })
        .collect::<Vec<_>>();

    let instrument_queries = state.instrument_queries.lock().await;
    let spread_queries = state.spread_queries.lock().await;

    assert_eq!(spread_ids.len(), 2);
    assert_eq!(rpi_info.get_u64("okx_rpi_min_level"), Some(5));
    assert_eq!(rpi_info.get_str("okx_rpi_min_px_band"), Some("20"));
    assert!(
        spread_ids
            .iter()
            .any(|i: &String| i == "ETH-USD-SWAP_ETH-USD-231229.OKX")
    );
    assert!(
        spread_ids
            .iter()
            .any(|i: &String| i == "BTC-USDT_BTC-USDT-SWAP.OKX")
    );
    assert_eq!(instrument_queries.len(), 1);
    assert_eq!(
        instrument_queries[0].get("instType").map(String::as_str),
        Some("SPOT")
    );
    assert_eq!(spread_queries.len(), 1);
    assert_eq!(
        spread_queries[0].get("state").map(String::as_str),
        Some("live")
    );
}

#[rstest]
#[tokio::test]
async fn test_request_instruments_fails_with_the_rows_when_spread_endpoint_fails() {
    let state = TestServerState {
        fail_spreads: true,
        ..TestServerState::default()
    };

    let addr = start_test_server(state.clone()).await;
    let (client, mut rx) = create_test_data_client(addr, true);

    let request = request_instruments();
    let request_id = request.request_id;
    client
        .request_instruments(request)
        .expect("request_instruments");

    let event = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = rx.recv().await.expect("data event channel closed");
            if !matches!(event, DataEvent::Data(Data::Instrument(_))) {
                break event;
            }
        }
    })
    .await
    .expect("the failed instruments request was never completed");

    let DataEvent::RequestFailed(failure) = event else {
        panic!("expected instruments request failure, received {event:?}");
    };

    let Some(DataResponse::Instruments(response)) = &failure.response else {
        panic!("expected the fetched instruments, received {failure:?}");
    };

    let spread_count = response
        .data
        .iter()
        .filter(|instrument| matches!(instrument, InstrumentAny::CryptoFuturesSpread(_)))
        .count();
    let spot_count = response
        .data
        .iter()
        .filter(|instrument| matches!(instrument, InstrumentAny::CurrencyPair(_)))
        .count();
    let spread_queries = state.spread_queries.lock().await;

    assert_eq!(failure.request_id, request_id);
    assert!(failure.reason.contains("spread"), "{}", failure.reason);
    assert_eq!(spread_count, 0);
    assert_eq!(spot_count, 5);
    assert_eq!(spread_queries.len(), 1);
}

#[rstest]
#[case::instrument(
    TestServerState {
        instrument_response: Some(with_unparsable_first_definition(
            "http_get_instruments_spot.json",
        )),
        ..TestServerState::default()
    },
    "BTC-USD",
    &[
        "ETH-USD.OKX",
        "SOL-USD.OKX",
        "XRP-USD.OKX",
        "USDT-USD.OKX",
        "ETH-USD-SWAP_ETH-USD-231229.OKX",
        "BTC-USDT_BTC-USDT-SWAP.OKX",
    ],
)]
#[case::spread(
    TestServerState {
        spread_response: Some(with_unparsable_first_definition("http_get_spreads.json")),
        ..TestServerState::default()
    },
    "ETH-USD-SWAP_ETH-USD-231229",
    &[
        "BTC-USD.OKX",
        "ETH-USD.OKX",
        "SOL-USD.OKX",
        "XRP-USD.OKX",
        "USDT-USD.OKX",
        "BTC-USDT_BTC-USDT-SWAP.OKX",
    ],
)]
#[tokio::test]
async fn test_request_instruments_fails_with_the_rows_when_a_definition_fails_to_parse(
    #[case] state: TestServerState,
    #[case] unparsable: &str,
    #[case] expected_ids: &[&str],
    #[values(false, true)] bounded: bool,
) {
    let addr = start_test_server(state).await;
    let (client, mut rx) = create_test_data_client(addr, true);

    let start = bounded.then(|| "2026-12-26T22:00:00Z".parse().unwrap());
    let mut request = request_instruments();
    request.start = start;
    let request_id = request.request_id;
    client
        .request_instruments(request)
        .expect("request_instruments");

    let event = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = rx.recv().await.expect("data event channel closed");
            if !matches!(event, DataEvent::Data(Data::Instrument(_))) {
                break event;
            }

            assert!(!bounded, "dated request published {event:?}");
        }
    })
    .await
    .expect("the failed instruments request was never completed");

    let DataEvent::RequestFailed(failure) = event else {
        panic!("expected instruments request failure, received {event:?}");
    };

    let Some(DataResponse::Instruments(response)) = &failure.response else {
        panic!("expected the usable instruments, received {failure:?}");
    };

    let ids = response
        .data
        .iter()
        .map(|instrument| instrument.id().to_string())
        .collect::<Vec<_>>();

    assert_eq!(failure.request_id, request_id);
    assert!(failure.reason.contains(unparsable), "{}", failure.reason);
    assert_eq!(response.correlation_id, request_id);
    assert_eq!(response.start, start.map(UnixNanos::from));
    assert_eq!(ids, expected_ids);
}

// Synthetic malformed input: blanks the tick size of a fixture definition
fn with_unparsable_first_definition(filename: &str) -> Value {
    let mut payload = load_test_data(filename);
    payload["data"][0]["tickSz"] = json!("");
    payload
}

#[rstest]
#[tokio::test]
async fn test_request_instrument_returns_spread_when_enabled() {
    let state = TestServerState::default();
    let addr = start_test_server(state.clone()).await;
    let (client, mut rx) = create_test_data_client(addr, true);

    let request = request_instrument("BTC-USDT_BTC-USDT-SWAP.OKX");
    let request_id = request.request_id;
    client
        .request_instrument(request)
        .expect("request_instrument");

    let events =
        collect_data_events_until_response(&mut rx, request_id, Duration::from_secs(5)).await;
    let response = instrument_response(&events).expect("spread response must be emitted");

    let DataEvent::Data(Data::Instrument(published)) = &events[0] else {
        panic!("expected spread instrument update before the response");
    };

    assert_eq!(published.id(), response.instrument_id);
    assert_eq!(published.price_increment(), response.data.price_increment());
    let spread_queries = state.spread_queries.lock().await;

    assert_eq!(
        response.instrument_id,
        InstrumentId::from("BTC-USDT_BTC-USDT-SWAP.OKX")
    );
    assert!(matches!(
        response.data,
        InstrumentAny::CryptoFuturesSpread(_)
    ));
    assert_eq!(spread_queries.len(), 1);
    assert_eq!(
        spread_queries[0].get("sprdId").map(String::as_str),
        Some("BTC-USDT_BTC-USDT-SWAP")
    );
}

#[rstest]
#[case::spread(
    "BTC-USDT_BTC-USDT-SWAP.OKX",
    OKXInstrumentType::Spot,
    None,
    "Instrument BTC-USDT_BTC-USDT-SWAP.OKX is a spread but load_spreads is false"
)]
#[case::product_type(
    "BTC-USD-SWAP.OKX",
    OKXInstrumentType::Spot,
    None,
    "Instrument BTC-USD-SWAP.OKX type Swap not in configured types [Spot]"
)]
#[case::contract_type(
    "BTC-USD-SWAP.OKX",
    OKXInstrumentType::Swap,
    Some(OKXContractType::Linear),
    "Instrument BTC-USD-SWAP.OKX filtered out by contract_types config"
)]
#[tokio::test]
async fn test_request_instrument_filter_completes_the_request(
    #[case] instrument_id: &str,
    #[case] instrument_type: OKXInstrumentType,
    #[case] contract_type: Option<OKXContractType>,
    #[case] reason: &str,
) {
    let state = TestServerState {
        instrument_response: Some(load_test_data("http_get_instruments_swap.json")),
        ..TestServerState::default()
    };

    let addr = start_test_server(state.clone()).await;

    let config = OKXDataClientConfig {
        instrument_types: vec![instrument_type],
        contract_types: contract_type.map(|contract_type| vec![contract_type]),
        ..OKXDataClientConfig::default()
    };

    let (mut client, mut rx) = create_test_data_client_with_config(addr, config);
    let request = request_instrument(instrument_id);
    let request_id = request.request_id;

    client.request_instrument(request).unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("the filtered instrument request was never completed")
        .expect("data event channel closed");

    let DataEvent::RequestFailed(failure) = event else {
        panic!("expected instrument request failure, received {event:?}");
    };

    client.disconnect().await.unwrap();

    assert_eq!(failure.request_id, request_id);
    assert_eq!(failure.reason, reason);
    assert!(failure.response.is_none());
    assert_eq!(
        rx.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty
    );
    assert_eq!(
        state.spread_queries.lock().await.len() + state.instrument_queries.lock().await.len(),
        1
    );
}

#[rstest]
#[case::valid(
    Some(option_summary("valid")),
    Ok(Some(Price::from_decimal(dec!(48291.85018936337323)).unwrap())),
)]
#[case::exact(
    Some(option_summary_with(1, "fwdPx", "97000.125")),
    Ok(Some(Price::from("97000.125")))
)]
#[case::invalid_other_option(
    Some(option_summary_with(0, "fwdPx", "not_a_number")),
    Ok(Some(Price::from_decimal(dec!(48291.85018936337323)).unwrap())),
)]
#[case::empty(Some(option_summary("empty")), Ok(None))]
#[case::unavailable(Some(option_summary_with(1, "fwdPx", "")), Ok(None))]
#[case::zero(Some(option_summary_with(1, "fwdPx", "0")), Ok(None))]
#[case::negative(Some(option_summary_with(1, "fwdPx", "-1")), Ok(None))]
#[case::non_option(Some(option_summary_with(1, "instType", "SWAP")), Ok(None))]
#[case::unmatched(
    Some(option_summary_with(1, "instId", "BTC-USD-261231-45500-P")),
    Ok(None)
)]
#[case::invalid(
    Some(option_summary_with(1, "fwdPx", "not_a_number")),
    Err("invalid fwdPx for BTC-USD-261230-45500-P.OKX: Invalid decimal: unknown character".to_string())
)]
#[case::whitespace(
    Some(option_summary_with(1, "fwdPx", " ")),
    Err("invalid fwdPx for BTC-USD-261230-45500-P.OKX: Invalid decimal: unknown character".to_string())
)]
#[case::overflow(
    Some(option_summary_with(1, "fwdPx", "999999999999999999")),
    Err(format!(
        "invalid fwdPx for BTC-USD-261230-45500-P.OKX: {}",
        Price::from_decimal(dec!(999999999999999999)).unwrap_err()
    ))
)]
#[case::provider_error(
    Some(option_summary("error")),
    Err("OKX error 51000: Parameter expTime error".to_string())
)]
#[case::http_failure(
    None,
    Err("Temporary HTTP status code 500 Internal Server Error: unavailable".to_string())
)]
#[tokio::test]
async fn test_option_chain_reference_price_response(
    #[case] option_summary_response: Option<Value>,
    #[case] expected: Result<Option<Price>, String>,
) {
    let state = TestServerState {
        option_summary_response,
        ..Default::default()
    };

    let addr = start_test_server(state.clone()).await;
    let (mut client, mut rx) = create_test_data_client(addr, false);
    let series_id =
        OptionSeriesId::from_expiry("OKX", "BTC", "USD", "2026-12-30T08:00:00Z", None).unwrap();
    let instrument_id = InstrumentId::from("BTC-USD-261230-45500-P.OKX");
    let client_id = ClientId::new("OKX-OPTIONS");
    let params = Params::new([("test-case".to_string(), json!("reference-price"))].into());
    let request_id = UUID4::new();

    let request = RequestOptionChainReferencePrice::new(
        series_id,
        instrument_id,
        Some(client_id),
        request_id,
        UnixNanos::from(42),
        Some(params.clone()),
    );

    let clock = get_atomic_clock_realtime();
    let before_ns = clock.get_time_ns();

    client
        .request_option_chain_reference_price(request)
        .unwrap();
    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("option-chain reference price request was never completed")
        .expect("data event channel closed");
    let after_ns = clock.get_time_ns();
    client.disconnect().await.unwrap();

    match (expected, event) {
        (Ok(price), DataEvent::Response(DataResponse::OptionChainReferencePrice(response))) => {
            assert_eq!(response.correlation_id, request_id);
            assert_eq!(response.client_id, client_id);
            assert_eq!(response.series_id, series_id);
            assert_eq!(response.price, price);
            assert_eq!(
                response.price.map(|p| p.precision),
                price.map(|p| p.precision)
            );
            assert!((before_ns..=after_ns).contains(&response.ts_init));
            assert_eq!(response.params, Some(params));
        }
        (Err(reason), DataEvent::RequestFailed(failure)) => {
            assert_eq!(failure.request_id, request_id);
            assert!(failure.response.is_none());
            let expected = format!(
                "failed to request OKX option-chain reference price for {series_id}: {reason}"
            );
            assert_eq!(failure.reason, expected);
        }
        (expected, event) => panic!("expected {expected:?}, received {event:?}"),
    }

    assert_eq!(
        rx.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty
    );
    let queries = state.option_summary_queries.lock().await;
    assert_eq!(
        *queries,
        [HashMap::from([
            ("instFamily".to_string(), "BTC-USD".to_string()),
            ("expTime".to_string(), "261230".to_string()),
        ])]
    );
}

fn option_summary(name: &str) -> Value {
    load_test_data("option_summary_responses.json")[name].take()
}

fn option_summary_with(row: usize, field: &str, value: &str) -> Value {
    let mut response = option_summary("valid");
    response["data"][row][field] = json!(value);
    response
}

#[rstest]
#[tokio::test]
async fn test_rpi_request_book_snapshot_routes_to_rpi_endpoint() {
    let state = TestServerState::default();
    let addr = start_test_server(state.clone()).await;
    let (client, mut rx) = create_test_data_client(addr, false);

    let instruments_request = request_instruments();
    let instruments_request_id = instruments_request.request_id;
    client
        .request_instruments(instruments_request)
        .expect("request instruments");
    let _ =
        collect_data_events_until_response(&mut rx, instruments_request_id, Duration::from_secs(5))
            .await;

    let params = Params::new([("rpi".to_string(), json!(true))].into());

    let request = RequestBookSnapshot::new(
        InstrumentId::from("BTC-USD.OKX"),
        NonZeroUsize::new(2),
        Some(*OKX_CLIENT_ID),
        UUID4::new(),
        UnixNanos::default(),
        Some(params),
    );

    let request_id = request.request_id;
    client
        .request_book_snapshot(request)
        .expect("request RPI book snapshot");

    let events =
        collect_data_events_until_response(&mut rx, request_id, Duration::from_secs(5)).await;
    let response = book_response(&events).expect("RPI book response");
    let queries = state.rpi_book_queries.lock().await;

    assert_eq!(response.instrument_id, InstrumentId::from("BTC-USD.OKX"));
    assert_eq!(response.data.bids(None).count(), 2);
    assert_eq!(response.data.asks(None).count(), 2);
    assert_eq!(response.data.best_bid_price(), Some(Price::from("64619.9")));
    assert_eq!(response.data.best_ask_price(), Some(Price::from("64620")));
    assert_eq!(
        response.data.best_bid_size().expect("best bid quantity"),
        Quantity::from("3.48451281")
    );
    assert_eq!(
        response
            .params
            .as_ref()
            .and_then(|params| params.get_bool("rpi")),
        Some(true)
    );
    assert_eq!(queries.len(), 1);
    assert_eq!(
        queries[0].get("instId").map(String::as_str),
        Some("BTC-USD")
    );
    assert_eq!(queries[0].get("sz").map(String::as_str), Some("2"));
}

#[rstest]
#[case::http(true, "500")]
#[case::definition(false, "instrument is in pre-open state")]
#[tokio::test]
async fn test_request_instrument_failure_completes_the_request(
    #[case] http_failure: bool,
    #[case] reason: &str,
) {
    let mut instrument_response = load_test_data("http_get_instruments_spot.json");
    instrument_response["data"][0]["state"] = json!("preopen");

    let state = TestServerState {
        fail_instruments: http_failure,
        instrument_response: Some(instrument_response),
        ..TestServerState::default()
    };

    let addr = start_test_server(state).await;
    let (client, mut rx) = create_test_data_client(addr, false);
    let request = request_instrument("BTC-USD.OKX");
    let request_id = request.request_id;

    client.request_instrument(request).unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("the failed instrument request was never completed")
        .expect("data event channel closed");

    let DataEvent::RequestFailed(failure) = event else {
        panic!("expected instrument request failure, received {event:?}");
    };

    assert_eq!(failure.request_id, request_id);
    assert!(failure.response.is_none());
    assert!(failure.reason.starts_with("fetch instrument from API:"));
    assert!(failure.reason.contains(reason), "{}", failure.reason);
    assert_eq!(
        rx.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty
    );
}

#[rstest]
#[case::standard(false)]
#[case::rpi(true)]
#[tokio::test]
async fn test_request_book_snapshot_http_failure_completes_the_request(#[case] rpi: bool) {
    let state = TestServerState {
        fail_rpi_book: true,
        ..TestServerState::default()
    };

    let addr = start_test_server(state).await;
    let (client, mut rx) = create_test_data_client(addr, false);
    let instruments_request = request_instruments();
    let instruments_request_id = instruments_request.request_id;
    client.request_instruments(instruments_request).unwrap();
    collect_data_events_until_response(&mut rx, instruments_request_id, Duration::from_secs(5))
        .await;

    let params = Params::new([("rpi".to_string(), json!(rpi))].into());
    let request_id = UUID4::new();
    client
        .request_book_snapshot(RequestBookSnapshot::new(
            InstrumentId::from("BTC-USD.OKX"),
            NonZeroUsize::new(2),
            Some(*OKX_CLIENT_ID),
            request_id,
            UnixNanos::default(),
            Some(params),
        ))
        .unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("the failed book request was never completed")
        .expect("data event channel closed");

    let DataEvent::RequestFailed(failure) = event else {
        panic!("expected book request failure, received {event:?}");
    };

    assert_eq!(failure.request_id, request_id);
    assert!(failure.response.is_none());
    assert!(
        failure
            .reason
            .starts_with("failed to request book snapshot from OKX:")
    );
    assert_eq!(
        rx.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty
    );
}

#[rstest]
#[tokio::test]
async fn test_request_trades_http_failure_completes_the_request() {
    let addr = start_test_server(TestServerState::default()).await;
    let (client, mut rx) = create_test_data_client(addr, false);
    let request = request_instruments();
    let instruments_request_id = request.request_id;
    client
        .request_instruments(request)
        .expect("request_instruments");
    collect_data_events_until_response(&mut rx, instruments_request_id, Duration::from_secs(5))
        .await;

    // The test server has no trades route, so the history fetch fails with HTTP 404
    let request_id = UUID4::new();
    client
        .request_trades(RequestTrades::new(
            InstrumentId::from("BTC-USD.OKX"),
            Some(jiff::Timestamp::now() - jiff::SignedDuration::from_hours(1)),
            None,
            None,
            Some(*OKX_CLIENT_ID),
            request_id,
            UnixNanos::default(),
            None,
        ))
        .expect("request_trades");

    let failure = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match rx.recv().await.expect("data event channel closed") {
                DataEvent::RequestFailed(failure) if failure.request_id == request_id => {
                    break failure;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("the failed trades request was never completed");

    assert!(failure.response.is_none());
    assert!(
        failure
            .reason
            .contains("Unexpected HTTP status code 404 Not Found"),
        "{}",
        failure.reason
    );
}

#[rstest]
#[case::window_covered(30, true)]
#[case::history_starts_after_the_start(-60, false)]
#[tokio::test]
async fn test_request_bars_sends_a_completed_envelope_only_for_a_covered_window(
    #[case] start_minutes: i64,
    #[case] covered: bool,
) {
    let addr = start_test_server(TestServerState::default()).await;
    let (client, mut rx) = create_test_data_client(addr, false);
    let request = request_instruments();
    let instruments_request_id = request.request_id;
    client
        .request_instruments(request)
        .expect("request_instruments");
    collect_data_events_until_response(&mut rx, instruments_request_id, Duration::from_secs(5))
        .await;

    let first: jiff::Timestamp = CANDLES_FIRST.parse().unwrap();
    let request_id = UUID4::new();
    client
        .request_bars(RequestBars::new(
            BarType::from("BTC-USD.OKX-1-MINUTE-LAST-EXTERNAL"),
            Some(first + jiff::SignedDuration::from_mins(start_minutes)),
            Some(first + jiff::SignedDuration::from_hours(2)),
            None,
            Some(*OKX_CLIENT_ID),
            request_id,
            UnixNanos::default(),
            None,
        ))
        .expect("request_bars");

    let event = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match rx.recv().await.expect("data event channel closed") {
                DataEvent::ResponseEnvelope(envelope)
                    if *envelope.correlation_id() == request_id =>
                {
                    break DataEvent::ResponseEnvelope(envelope);
                }
                DataEvent::Response(response) if *response.correlation_id() == request_id => {
                    break DataEvent::Response(response);
                }
                _ => {}
            }
        }
    })
    .await
    .expect("the bars request was never answered");

    match event {
        DataEvent::ResponseEnvelope(envelope) => {
            assert!(
                covered,
                "a window OKX history does not reach was marked completed"
            );
            assert!(envelope.completed());
            assert!(envelope.failure_reason().is_none());
            assert!(matches!(
                envelope.response(),
                Some(DataResponse::Bars(bars)) if !bars.data.is_empty()
            ));
        }
        DataEvent::Response(DataResponse::Bars(bars)) => {
            assert!(!covered, "a covered window was not marked completed");
            assert!(!bars.data.is_empty());
        }
        other => panic!("unexpected event {other:?}"),
    }
}

struct HistoryPage {
    query: HashMap<String, String>,
    reply: tokio::sync::oneshot::Sender<Response>,
}

impl HistoryPage {
    fn resolve(
        self,
        mut client: OKXDataClient,
        fault: &str,
        second: Value,
    ) -> Option<OKXDataClient> {
        match fault {
            "drop" => {
                drop(client);
                None
            }
            "cancel" => {
                client.stop().unwrap();
                Some(client)
            }
            _ => {
                let reply = if fault == "http" {
                    (StatusCode::BAD_REQUEST, "page refused").into_response()
                } else if fault == "trailing" {
                    format!("{second}!").into_response()
                } else {
                    Json(second).into_response()
                };

                self.reply.send(reply).unwrap();
                Some(client)
            }
        }
    }
}

struct HistoryRequest {
    pages: tokio::sync::mpsc::UnboundedReceiver<HistoryPage>,
    events: tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    server: tokio::task::JoinHandle<()>,
    request_id: UUID4,
    client_id: ClientId,
    params: Params,
    started: UnixNanos,
}

impl HistoryRequest {
    async fn start(path: &'static str) -> (OKXDataClient, Self) {
        let (sender, pages) = tokio::sync::mpsc::unbounded_channel();

        let router = Router::new()
            .route(
                "/api/v5/public/instruments",
                get(|| async { Json(load_test_data("http_get_instruments_spot.json")) }),
            )
            .route(
                path,
                get(
                    move |Query(query): Query<HashMap<String, String>>| async move {
                        let (reply, response) = tokio::sync::oneshot::channel();
                        sender.send(HistoryPage { query, reply }).unwrap();
                        response
                            .await
                            .unwrap_or_else(|_| StatusCode::GONE.into_response())
                    },
                ),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let (client, mut events) = create_test_data_client(addr, false);
        let request = request_instruments();
        let id = request.request_id;
        client.request_instruments(request).unwrap();
        collect_data_events_until_response(&mut events, id, Duration::from_secs(5)).await;

        let request = Self {
            pages,
            events,
            server,
            request_id: UUID4::new(),
            client_id: ClientId::new("HISTORY"),
            params: Params::new([("purpose".to_string(), json!("backfill"))].into()),
            started: get_atomic_clock_realtime().get_time_ns(),
        };

        (client, request)
    }

    async fn page(&mut self) -> HistoryPage {
        tokio::time::timeout(Duration::from_secs(5), self.pages.recv())
            .await
            .expect("history page must reach its HTTP gate")
            .unwrap()
    }

    async fn failure(
        self,
        client: Option<OKXDataClient>,
        start: Option<jiff::Timestamp>,
        end: Option<jiff::Timestamp>,
        reason: &str,
    ) -> DataResponse {
        let id = self.request_id;
        let started = self.started;
        let client_id = self.client_id;
        let params = self.params.clone();
        let event = self.finish(client).await;

        let DataEvent::RequestFailed(failure) = event else {
            panic!("expected a failed request, received {event:?}");
        };

        assert_eq!(failure.request_id, id);
        assert!(failure.reason.contains(reason), "{}", failure.reason);
        let response = failure.response.expect("missing partial history");
        assert_eq!(*response.correlation_id(), id);
        assert_eq!(*response.client_id(), client_id);
        assert_eq!(response.start(), start.map(UnixNanos::from));
        assert_eq!(response.end(), end.map(UnixNanos::from));
        assert_eq!(response.params(), Some(&params));
        assert!(
            (started..=get_atomic_clock_realtime().get_time_ns()).contains(&response.ts_init())
        );
        response
    }

    async fn finish(mut self, client: Option<OKXDataClient>) -> DataEvent {
        let event = tokio::time::timeout(Duration::from_secs(5), self.events.recv())
            .await
            .unwrap()
            .unwrap();
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        replace_data_event_sender(sender);
        drop(client);
        let duplicate = tokio::time::timeout(Duration::from_secs(5), self.events.recv())
            .await
            .expect("all request senders must be dropped");
        self.server.abort();
        assert!(duplicate.is_none(), "duplicate completion: {duplicate:?}");
        assert!(self.pages.try_recv().is_err());
        event
    }
}

fn trade_history() -> Value {
    let mut page = load_test_data("http_get_trades.json");
    for trade in page["data"].as_array_mut().unwrap() {
        trade["instId"] = json!("BTC-USD");
    }

    page
}

#[rstest]
#[case::http(
    "http",
    "Unexpected HTTP status code 400 Bad Request: page refused",
    false
)]
#[case::cancel("cancel", "OKX trades request cancelled", false)]
#[case::drop("drop", "OKX trades request cancelled", false)]
#[case::invalid_price("price", "Invalid decimal", true)]
#[case::blank_time("blank", "invalid trade timestamp", true)]
#[case::invalid_wire_row("wire", "Response decoding error", true)]
#[case::foreign_trade("foreign", "ETH-USD", true)]
#[case::after_start("after_start", "invalid trade timestamp", true)]
#[case::missing_msg("missing_msg", "Response decoding error", true)]
#[case::null_msg("null_msg", "Response decoding error", true)]
#[case::trailing("trailing", "Malformed response: trailing characters", true)]
#[case::failed_envelope("venue", "Response decoding error", false)]
#[tokio::test]
async fn trade_history_keeps_rows_after_page_one(
    #[case] fault: &str,
    #[case] reason: &str,
    #[case] keep_older: bool,
) {
    let (client, mut history) = HistoryRequest::start("/api/v5/market/history-trades").await;
    let instrument_id = InstrumentId::from("BTC-USD.OKX");
    let start = jiff::Timestamp::from_millisecond(1_747_087_159_000).unwrap();
    let end = jiff::Timestamp::from_millisecond(1_747_087_163_557).unwrap();

    let limit = if fault == "after_start" { 5 } else { 4 };

    let request = RequestTrades::new(
        instrument_id,
        Some(start),
        Some(end),
        NonZeroUsize::new(limit),
        Some(history.client_id),
        history.request_id,
        history.started,
        Some(history.params.clone()),
    );

    client.request_trades(request).unwrap();

    let first = history.page().await;
    assert_eq!(first.query["instId"], "BTC-USD");
    assert_eq!(first.query["limit"], limit.to_string());
    assert_eq!(first.query["type"], "1");
    assert!(!first.query.contains_key("after"));
    first
        .reply
        .send(Json(trade_history()).into_response())
        .unwrap();
    let next = history.page().await;
    assert_eq!(next.query["after"], "734864332");
    assert_eq!(next.query["limit"], (limit - 2).to_string());
    assert!(history.events.is_empty());

    let mut second = trade_history();
    second["data"][0]["tradeId"] = json!("734864331");
    second["data"][0]["ts"] = json!("1747087160000");
    second["data"][1]["tradeId"] = json!("734864330");
    second["data"][1]["ts"] = json!("1747087159000");

    match fault {
        "price" => second["data"][0]["px"] = json!("bad"),
        "foreign" => second["data"][0]["instId"] = json!("ETH-USD"),
        "blank" => second["data"][0]["ts"] = json!(""),
        "after_start" => {
            let mut early = second["data"][0].clone();
            early["ts"] = json!("1747087158999");
            early["tradeId"] = json!("734864329");
            second["data"][0]["ts"] = json!("");
            second["data"].as_array_mut().unwrap().insert(0, early);
        }
        "null_msg" | "missing_msg" | "trailing" => {
            second["data"].as_array_mut().unwrap().remove(0);

            if fault == "null_msg" {
                second["msg"] = Value::Null;
            } else if fault == "missing_msg" {
                second.as_object_mut().unwrap().remove("msg");
            }
        }
        "wire" => second["data"][0]["px"] = Value::Null,
        "venue" => {
            second["code"] = json!("51000");
            second["data"][0]["px"] = Value::Null;
        }
        _ => {}
    }

    let client = next.resolve(client, fault, second);
    let response = history
        .failure(client, Some(start), Some(end), reason)
        .await;

    let DataResponse::Trades(response) = response else {
        panic!("missing partial trades");
    };

    let trade = |id, time, side, size| {
        let timestamp = UnixNanos::from(time);

        TradeTick::new(
            instrument_id,
            Price::from("102537.9"),
            Quantity::from(size),
            side,
            TradeId::new(id),
            timestamp,
            timestamp,
        )
    };

    let expected = [
        trade(
            "734864330",
            1_747_087_159_000_000_000_u64,
            AggressorSide::Buy,
            "0.00001250",
        ),
        trade(
            "734864332",
            1_747_087_161_666_000_000_u64,
            AggressorSide::Buy,
            "0.00001250",
        ),
        trade(
            "734864333",
            1_747_087_163_557_000_000_u64,
            AggressorSide::Sell,
            "0.00013669",
        ),
    ];

    assert_eq!(response.instrument_ids, vec![instrument_id]);
    assert_eq!(&response.data[..], &expected[usize::from(!keep_older)..]);
}

#[rstest]
#[case::empty("empty", None)]
#[case::outside("outside", None)]
#[case::reversed("reversed", None)]
#[case::invalid_outside("invalid_outside", None)]
#[case::wide_outside("wide_outside", None)]
#[case::malformed("malformed", Some("Invalid decimal"))]
#[case::latest("latest", Some("Invalid decimal"))]
#[case::invalid_id("id", Some("empty"))]
#[case::wire("wire", Some("Response decoding error"))]
#[tokio::test]
async fn trade_history_distinguishes_malformed_rows_from_empty_ranges(
    #[case] scenario: &str,
    #[case] reason: Option<&str>,
) {
    let (client, mut history) = HistoryRequest::start("/api/v5/market/history-trades").await;
    let instrument_id = InstrumentId::from("BTC-USD.OKX");
    let start = (scenario != "latest")
        .then(|| jiff::Timestamp::from_millisecond(1_747_087_163_557).unwrap());
    let end = (scenario != "latest")
        .then(|| jiff::Timestamp::from_millisecond(1_747_087_165_000).unwrap());
    let id = history.request_id;

    let request = RequestTrades::new(
        instrument_id,
        start,
        end,
        None,
        None,
        id,
        history.started,
        None,
    );

    client.request_trades(request).unwrap();
    let first = history.page().await;
    assert_eq!(first.query["limit"], "100");
    assert_eq!(first.query.contains_key("type"), scenario != "latest");
    let mut page = trade_history();
    match scenario {
        "empty" => page["data"] = json!([]),
        "outside" => page["data"][0]["ts"] = json!("1747087163556"),
        "reversed" => {
            let mut newest = page["data"][1].clone();
            newest["ts"] = json!("1747087165000");
            newest["tradeId"] = json!("734864334");
            let trades = page["data"].as_array_mut().unwrap();
            trades.reverse();
            trades.push(newest);
        }
        "invalid_outside" => {
            page["data"][0]["ts"] = json!("1747087165001");
            page["data"][0]["px"] = json!("bad");
        }
        "wide_outside" => page["data"][0]["ts"] = json!("9223372036855"),
        "id" => page["data"][0]["tradeId"] = json!(""),
        "wire" => page["data"][0]["px"] = Value::Null,
        "malformed" | "latest" => {
            page["data"].as_array_mut().unwrap().truncate(1);
            page["data"][0]["px"] = json!("bad");
        }
        _ => unreachable!(),
    }

    first.reply.send(Json(page).into_response()).unwrap();
    let event = history.finish(Some(client)).await;
    match event {
        DataEvent::RequestFailed(failure) => {
            assert_eq!(failure.request_id, id);
            assert!(
                failure.reason.contains(reason.unwrap()),
                "{}",
                failure.reason
            );
            assert!(failure.response.is_none());
        }
        DataEvent::Response(DataResponse::Trades(response)) if scenario == "reversed" => {
            let timestamp = UnixNanos::from(1_747_087_163_557_000_000_u64);

            let trade = TradeTick::new(
                instrument_id,
                Price::from("102537.9"),
                Quantity::from("0.00013669"),
                AggressorSide::Sell,
                TradeId::new("734864333"),
                timestamp,
                timestamp,
            );

            assert_eq!(response.correlation_id, id);
            let end = UnixNanos::from(1_747_087_165_000_000_000_u64);

            let newest = TradeTick::new(
                instrument_id,
                Price::from("102537.9"),
                Quantity::from("0.00001250"),
                AggressorSide::Buy,
                TradeId::new("734864334"),
                end,
                end,
            );

            assert_eq!(&response.data[..], &[trade, newest]);
        }
        DataEvent::Response(DataResponse::Trades(response)) => {
            assert_eq!(reason, None);
            assert_ne!(scenario, "outside");
            assert_eq!(response.correlation_id, id);
            assert_eq!(response.data.len(), 0);
        }
        DataEvent::ResponseEnvelope(envelope) => {
            assert_eq!(scenario, "outside");
            assert_eq!(*envelope.correlation_id(), id);
            assert!(envelope.completed());
            assert_eq!(envelope.failure_reason(), None);
            assert!(
                matches!(envelope.response(), Some(DataResponse::Trades(response)) if response.data.is_empty())
            );
        }
        other => panic!("unexpected trade completion: {other:?}"),
    }
}

// A continuous future request that starts at the roll asks the old contract for equal bounds
#[rstest]
#[case::second("1-SECOND", "1s", 1_747_094_100_000, 1_000, "1747094098999")]
#[case::minute("1-MINUTE", "1m", 1_747_094_100_000, 60_000, "1747094039999")]
// OKX daily candles open at 16:00 UTC
#[case::day("1-DAY", "1D", 1_747_065_600_000, 86_400_000, "1746921599999")]
#[tokio::test]
async fn test_request_bars_with_start_at_end_returns_the_bar_closing_then(
    #[case] spec: &str,
    #[case] bar: &str,
    #[case] close: i64,
    #[case] slot: i64,
    #[case] before: &str,
) {
    let (client, mut history) = HistoryRequest::start("/api/v5/market/history-candles").await;
    let bar_type = BarType::from(format!("BTC-USD.OKX-{spec}-LAST-EXTERNAL").as_str());
    let id = history.request_id;
    let bound = jiff::Timestamp::from_millisecond(close).unwrap();
    client
        .request_bars(RequestBars::new(
            bar_type,
            Some(bound),
            Some(bound),
            None,
            Some(history.client_id),
            id,
            history.started,
            None,
        ))
        .unwrap();

    let first = history.page().await;
    let expected_query = [
        ("instId", "BTC-USD".to_string()),
        ("bar", bar.to_string()),
        ("limit", "100".to_string()),
        ("after", close.to_string()),
        ("before", before.to_string()),
    ]
    .map(|(key, value)| (key.to_string(), value));
    assert_eq!(first.query, HashMap::from(expected_query));

    // The page also holds the candles closing one bar before and after the bound
    let mut page = load_test_data("http_get_candlesticks_full.json");
    let row = page["data"][0].clone();
    let rows = [close, close - slot, close - 2 * slot].map(|open| {
        let mut row = row.clone();
        row[0] = json!(open.to_string());
        row
    });
    page["data"] = json!(rows);
    first.reply.send(Json(page).into_response()).unwrap();

    let DataEvent::ResponseEnvelope(envelope) = history.finish(Some(client)).await else {
        panic!("expected a completed response");
    };

    assert_eq!(*envelope.correlation_id(), id);
    assert!(envelope.completed());
    assert_eq!(envelope.failure_reason(), None);

    let Some(DataResponse::Bars(response)) = envelope.response() else {
        panic!("expected bars");
    };

    let times: Vec<_> = response
        .data
        .iter()
        .map(|bar| (bar.ts_event, bar.ts_init))
        .collect();
    assert_eq!(
        times,
        [(
            UnixNanos::from_millis((close - slot) as u64),
            UnixNanos::from_millis(close as u64),
        )]
    );
}

#[rstest]
#[tokio::test]
async fn test_request_trades_with_start_at_end_returns_the_trades_at_that_time() {
    let (client, mut history) = HistoryRequest::start("/api/v5/market/history-trades").await;
    let instrument_id = InstrumentId::from("BTC-USD.OKX");
    let id = history.request_id;
    let bound = jiff::Timestamp::from_millisecond(1_747_087_161_666).unwrap();
    client
        .request_trades(RequestTrades::new(
            instrument_id,
            Some(bound),
            Some(bound),
            None,
            Some(history.client_id),
            id,
            history.started,
            None,
        ))
        .unwrap();

    let first = history.page().await;
    let expected_query = [("instId", "BTC-USD"), ("limit", "100"), ("type", "1")]
        .map(|(key, value)| (key.to_string(), value.to_string()));
    assert_eq!(first.query, HashMap::from(expected_query));

    // One trade a millisecond after the bound, one at it, and one a millisecond before
    let mut page = trade_history();
    page["data"][0]["ts"] = json!("1747087161667");
    let mut early = page["data"][1].clone();
    early["ts"] = json!("1747087161665");
    early["tradeId"] = json!("734864331");
    page["data"].as_array_mut().unwrap().push(early);
    first.reply.send(Json(page).into_response()).unwrap();

    let DataEvent::ResponseEnvelope(envelope) = history.finish(Some(client)).await else {
        panic!("expected a completed response");
    };

    assert_eq!(*envelope.correlation_id(), id);
    assert!(envelope.completed());
    assert_eq!(envelope.failure_reason(), None);

    let Some(DataResponse::Trades(response)) = envelope.response() else {
        panic!("expected trades");
    };

    let timestamp = UnixNanos::from_millis(1_747_087_161_666);
    assert_eq!(
        &response.data[..],
        &[TradeTick::new(
            instrument_id,
            Price::from("102537.9"),
            Quantity::from("0.00001250"),
            AggressorSide::Buy,
            TradeId::new("734864332"),
            timestamp,
            timestamp,
        )]
    );
}

#[rstest]
#[case::bars("/api/v5/market/history-candles", "bars")]
#[case::trades("/api/v5/market/history-trades", "trades")]
#[tokio::test]
async fn test_request_history_with_start_after_end_fails(
    #[case] path: &'static str,
    #[case] kind: &str,
) {
    let (client, history) = HistoryRequest::start(path).await;
    let id = history.request_id;
    let start = jiff::Timestamp::from_millisecond(1_747_094_100_001).unwrap();
    let end = jiff::Timestamp::from_millisecond(1_747_094_100_000).unwrap();

    if kind == "bars" {
        client.request_bars(RequestBars::new(
            BarType::from("BTC-USD.OKX-1-MINUTE-LAST-EXTERNAL"),
            Some(start),
            Some(end),
            None,
            Some(history.client_id),
            id,
            history.started,
            None,
        ))
    } else {
        client.request_trades(RequestTrades::new(
            InstrumentId::from("BTC-USD.OKX"),
            Some(start),
            Some(end),
            None,
            Some(history.client_id),
            id,
            history.started,
            None,
        ))
    }
    .unwrap();

    let DataEvent::RequestFailed(failure) = history.finish(Some(client)).await else {
        panic!("expected a failed request");
    };

    assert_eq!(failure.request_id, id);
    assert_eq!(
        failure.reason,
        format!(
            "failed to request {kind} from OKX: Invalid time range: start={start:?} end={end:?}"
        )
    );
    assert!(failure.response.is_none());
}

#[rstest]
#[case::reordered(false, 1_747_093_680_000)]
#[case::duplicate(true, 1_747_093_920_000)]
#[tokio::test]
async fn test_request_bars_coverage_after_overlap(#[case] duplicate: bool, #[case] oldest: i64) {
    let (client, mut history) = HistoryRequest::start("/api/v5/market/history-candles").await;
    let bar_type = BarType::from("BTC-USD.OKX-1-MINUTE-LAST-EXTERNAL");
    let id = history.request_id;
    let start = jiff::Timestamp::from_millisecond(oldest + 60_000).unwrap();
    let end = jiff::Timestamp::from_millisecond(1_747_094_100_000).unwrap();
    client
        .request_bars(RequestBars::new(
            bar_type,
            Some(start),
            Some(end),
            None,
            Some(history.client_id),
            id,
            history.started,
            None,
        ))
        .unwrap();

    let mut page = load_test_data("http_get_candlesticks_full.json");
    let mut earliest = page["data"][1].clone();
    earliest[0] = json!(oldest.to_string());

    if duplicate {
        history
            .page()
            .await
            .reply
            .send(Json(page.clone()).into_response())
            .unwrap();
        page["data"].as_array_mut().unwrap().truncate(1);
    }

    page["data"].as_array_mut().unwrap().insert(1, earliest);
    history
        .page()
        .await
        .reply
        .send(Json(page).into_response())
        .unwrap();

    let event = history.finish(Some(client)).await;
    let response = match &event {
        DataEvent::Response(DataResponse::Bars(bars)) => {
            assert!(!duplicate);
            bars
        }
        DataEvent::ResponseEnvelope(envelope) => {
            assert!(duplicate);
            assert!(envelope.completed());
            assert_eq!(envelope.failure_reason(), None);
            assert_eq!(*envelope.correlation_id(), id);

            let Some(DataResponse::Bars(bars)) = envelope.response() else {
                panic!("expected bars");
            };

            bars
        }
        _ => panic!("expected bars, received {event:?}"),
    };

    assert_eq!(response.correlation_id, id);
    assert_eq!(response.bar_type, bar_type);
    assert_eq!(
        response
            .data
            .iter()
            .map(|bar| bar.ts_event.as_u64())
            .collect::<Vec<_>>(),
        [
            oldest as u64 * 1_000_000,
            1_747_093_980_000_000_000,
            1_747_094_040_000_000_000
        ]
    );
}

#[rstest]
#[case::http(
    "http",
    "Unexpected HTTP status code 400 Bad Request: page refused",
    false
)]
#[case::cancel("cancel", "OKX bars request cancelled", false)]
#[case::drop("drop", "OKX bars request cancelled", false)]
#[case::invalid_price("price", "Invalid decimal", true)]
#[case::epoch_open("epoch", "invalid candle timestamp", true)]
#[case::wide_open("wide", "invalid candle timestamp", true)]
#[case::wide_close("close", "invalid candle close time", true)]
#[case::invalid_wire_row("wire", "Response decoding error", true)]
#[case::invalid_high("high", "high >= open", true)]
#[case::cursor("cursor", "Invalid decimal", true)]
#[case::overlap("overlap", "Invalid decimal", true)]
#[case::duplicate("duplicate", "Invalid decimal", false)]
#[tokio::test]
async fn bar_history_keeps_rows_after_page_one(
    #[case] fault: &str,
    #[case] reason: &str,
    #[case] keep_older: bool,
) {
    let (client, mut history) = HistoryRequest::start("/api/v5/market/history-candles").await;
    let bar_type = BarType::from("BTC-USD.OKX-1-MINUTE-LAST-EXTERNAL");
    let start = jiff::Timestamp::from_millisecond(60_000).unwrap();
    let end = jiff::Timestamp::from_millisecond(1_747_094_100_000).unwrap();

    let request = RequestBars::new(
        bar_type,
        Some(start),
        Some(end),
        NonZeroUsize::new(4),
        Some(history.client_id),
        history.request_id,
        history.started,
        Some(history.params.clone()),
    );

    client.request_bars(request).unwrap();
    let first = history.page().await;
    assert_eq!(first.query["instId"], "BTC-USD");
    assert_eq!(first.query["bar"], "1m");
    assert_eq!(first.query["limit"], "4");
    assert_eq!(first.query["after"], "1747094100000");
    assert_eq!(first.query["before"], "-1");
    let mut page = load_test_data("http_get_candlesticks_full.json");

    let oldest = if matches!(fault, "overlap" | "cursor") {
        "1747093860000"
    } else {
        "1747093980000"
    };

    page["data"][1][0] = json!(oldest);
    first
        .reply
        .send(Json(page.clone()).into_response())
        .unwrap();
    let next = history.page().await;
    assert_eq!(next.query["after"], oldest);
    assert_eq!(next.query["limit"], "2");
    assert!(history.events.is_empty());

    let next = if fault == "cursor" {
        let mut overlap = page.clone();
        overlap["data"].as_array_mut().unwrap().remove(0);
        overlap["data"][0][0] = json!("1747093980000");
        next.reply.send(Json(overlap).into_response()).unwrap();
        let third = history.page().await;
        assert_eq!(third.query["after"], oldest);
        assert_eq!(third.query["limit"], "1");
        third
    } else {
        next
    };

    page["data"][0][0] = json!("1747093920000");
    page["data"][1][0] = json!("1747093860000");

    match fault {
        "price" => page["data"][0][1] = json!("bad"),
        "cursor" => {
            page["data"].as_array_mut().unwrap().truncate(1);
            page["data"][0][1] = json!("bad");
        }
        "overlap" | "duplicate" => {
            page["data"][0][1] = json!("bad");
            page["data"][1][0] = json!("1747093980000");
        }
        "epoch" => page["data"][0][0] = json!("0"),
        "wide" => page["data"][0][0] = json!("9223372036855"),
        "close" => page["data"][0][0] = json!("9223372036854"),
        "wire" => page["data"][0][1] = Value::Null,
        "high" => page["data"][0][2] = json!("0"),
        _ => {}
    }

    let client = next.resolve(client, fault, page);
    let response = history
        .failure(client, Some(start), Some(end), reason)
        .await;

    let DataResponse::Bars(response) = response else {
        panic!("missing partial bars");
    };

    let bar = |open, high, low, close, volume, time| {
        Bar::new(
            bar_type,
            Price::from(open),
            Price::from(high),
            Price::from(low),
            Price::from(close),
            Quantity::from(volume),
            UnixNanos::from(time),
            UnixNanos::from(time + 60_000_000_000_u64),
        )
    };

    let expected = [
        bar(
            "102806.0",
            "102820.5",
            "102783.1",
            "102806.1",
            "7164.04",
            1_747_093_860_000_000_000_u64,
        ),
        bar(
            "102806.0",
            "102820.5",
            "102783.1",
            "102806.1",
            "7164.04",
            1_747_093_980_000_000_000_u64,
        ),
        bar(
            "102806.1",
            "102820.4",
            "102806.1",
            "102820.4",
            "1040.37",
            1_747_094_040_000_000_000_u64,
        ),
    ];

    assert_eq!(response.bar_type, bar_type);
    assert_eq!(&response.data[..], &expected[usize::from(!keep_older)..]);
}

#[rstest]
#[case::malformed_rate("rate", "invalid funding_rate value", Some(480))]
#[case::limited("limit", "invalid funding_rate value", Some(480))]
#[case::interval_overflow("interval", "interval milliseconds out of bounds", Some(480))]
#[case::blank_time("blank", "invalid funding timestamp", None)]
#[case::wide_time("wide", "invalid funding timestamp", None)]
#[case::wire_decode("wire", "Response decoding error", None)]
#[case::foreign_rate("foreign", "ETH-USDT-SWAP", None)]
#[case::null_msg("null_msg", "Response decoding error", Some(480))]
#[case::reordered("order", "funding rates out of order", None)]
#[tokio::test]
async fn funding_history_keeps_usable_settlements(
    #[case] fault: &str,
    #[case] reason: &str,
    #[case] interval: Option<u16>,
) {
    let (client, mut history) = HistoryRequest::start("/api/v5/public/funding-rate-history").await;
    let instrument_id = InstrumentId::from("BTC-USDT-SWAP.OKX");
    let start = jiff::Timestamp::from_millisecond(1_704_009_600_000).unwrap();
    let end = jiff::Timestamp::from_millisecond(1_704_067_200_000).unwrap();
    let limited = fault == "limit";

    let request = RequestFundingRates::new(
        instrument_id,
        Some(start),
        Some(end),
        limited.then_some(NonZeroUsize::MIN),
        Some(history.client_id),
        history.request_id,
        history.started,
        Some(history.params.clone()),
    );

    client.request_funding_rates(request).unwrap();
    let first = history.page().await;
    assert_eq!(first.query["instId"], "BTC-USDT-SWAP");
    assert_eq!(first.query["before"], "1704009599999");
    assert_eq!(first.query["after"], "1704067200001");
    assert_eq!(
        first.query.get("limit").map(String::as_str),
        limited.then_some("1")
    );

    let mut page = load_test_data("http_get_funding_rate_history.json");
    let mut oldest = page["data"][1].clone();
    oldest["fundingTime"] = json!("1704009600000");
    page["data"].as_array_mut().unwrap().push(oldest);

    match fault {
        "rate" => page["data"][1]["fundingRate"] = json!("bad"),
        "limit" => {
            page["data"][1]["fundingRate"] = json!("bad");
            let mut outside = page["data"][0].clone();
            outside["fundingTime"] = json!("1704067200001");
            page["data"].as_array_mut().unwrap().insert(0, outside);
        }
        "interval" => page["data"][2]["fundingTime"] = json!("1700000000000"),
        "blank" => page["data"][1]["fundingTime"] = json!(""),
        "wide" => page["data"][1]["fundingTime"] = json!("18446744073709551615"),
        "wire" => page["data"][1]["fundingRate"] = Value::Null,
        "foreign" => page["data"][1]["instId"] = json!("ETH-USDT-SWAP"),
        "null_msg" => page["msg"] = Value::Null,
        "order" => page["data"].as_array_mut().unwrap().swap(0, 1),
        _ => unreachable!(),
    }

    first.reply.send(Json(page).into_response()).unwrap();

    let response = history
        .failure(Some(client), Some(start), Some(end), reason)
        .await;

    let DataResponse::FundingRates(response) = response else {
        panic!("missing partial funding rates");
    };

    let mut expected = vec![
        (1_704_009_600_000_000_000_u64, dec!(-0.0000236017), None),
        (1_704_067_200_000_000_000_u64, dec!(0.0001515032), interval),
    ];

    let middle = (1_704_038_400_000_000_000_u64, dec!(-0.0000236017), None);
    match fault {
        "null_msg" => expected.insert(1, (middle.0, middle.1, Some(480))),
        "order" => expected.insert(1, middle),
        "interval" => expected[0] = middle,
        "limit" => {
            expected.remove(0);
        }
        _ => {}
    }

    assert_eq!(response.instrument_id, instrument_id);
    assert_eq!(response.data.len(), expected.len());

    for (rate, (time, value, interval)) in response.data.iter().zip(expected) {
        assert_eq!(rate.instrument_id, instrument_id);
        assert_eq!(rate.rate, value);
        assert_eq!(rate.interval, interval);
        assert_eq!(rate.next_funding_ns, None);
        assert_eq!(rate.ts_event, UnixNanos::from(time));
        assert_eq!(rate.ts_init, UnixNanos::from(time));
    }
}

const MARKET_DATA_ROUTES: [(&str, &str); 6] = [
    ("/api/v5/market/books", "http_get_order_book.json"),
    ("/api/v5/market/books-rpi", "http_get_rpi_order_book.json"),
    ("/api/v5/market/history-trades", "http_get_trades.json"),
    ("/api/v5/market/candles", "http_get_candlesticks.json"),
    (
        "/api/v5/public/funding-rate-history",
        "http_get_funding_rate_history.json",
    ),
    ("/api/v5/public/opt-summary", "http_get_option_summary.json"),
];

async fn start_gated_market_data_server(
    gate: Arc<tokio::sync::Semaphore>,
    entered: tokio::sync::mpsc::UnboundedSender<&'static str>,
) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let ws_state = Arc::new(WsTeardownState::default());
    let mut router = Router::new().route(
        "/api/v5/public/instruments",
        get(|| async { Json(load_test_data("http_get_instruments_spot.json")) }),
    );

    for path in ["/ws/public", "/ws/business"] {
        router = router.route(
            path,
            get(handle_public_ws_upgrade).with_state(ws_state.clone()),
        );
    }

    for (path, fixture) in MARKET_DATA_ROUTES {
        let gate = gate.clone();
        let entered = entered.clone();
        router = router.route(
            path,
            get(move || async move {
                entered.send(path).unwrap();
                gate.acquire().await.unwrap().forget();
                Json(match fixture {
                    "http_get_trades.json" => trade_history(),
                    _ => load_test_data(fixture),
                })
            }),
        );
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (addr, server)
}

fn request_market_data(
    client: &OKXDataClient,
) -> [(UUID4, &'static str, anyhow::Result<()>); MARKET_DATA_ROUTES.len()] {
    let [book, rpi, trades, bars, funding, option] = std::array::from_fn(|_| UUID4::new());
    let spot_id = InstrumentId::from("BTC-USD.OKX");
    let swap_id = InstrumentId::from("BTC-USDT-SWAP.OKX");
    let option_id = InstrumentId::from("BTC-USD-241217-92000-C.OKX");
    let bar_type = BarType::from("BTC-USD.OKX-1-MINUTE-LAST-EXTERNAL");
    let series_id = OptionSeriesId::new_derived(
        *OKX_VENUE,
        Ustr::from("BTC"),
        Ustr::from("USD"),
        UnixNanos::from(1_734_393_600_000_000_000),
    );
    let ts_init = UnixNanos::from(42);
    let limit = NonZeroUsize::new(1);
    let params = Params::new([("rpi".to_string(), json!(true))].into());
    let snapshot = |id, params| RequestBookSnapshot::new(spot_id, limit, None, id, ts_init, params);
    let standard_request = snapshot(book, None);
    let rpi_request = snapshot(rpi, Some(params));
    let trades_request =
        RequestTrades::new(spot_id, None, None, limit, None, trades, ts_init, None);
    let bars_request = RequestBars::new(bar_type, None, None, limit, None, bars, ts_init, None);
    let funding_request =
        RequestFundingRates::new(swap_id, None, None, None, None, funding, ts_init, None);
    let option_request =
        RequestOptionChainReferencePrice::new(series_id, option_id, None, option, ts_init, None);

    [
        (
            book,
            "book snapshot request",
            client.request_book_snapshot(standard_request),
        ),
        (
            rpi,
            "book snapshot request",
            client.request_book_snapshot(rpi_request),
        ),
        (
            trades,
            "trades request",
            client.request_trades(trades_request),
        ),
        (bars, "bars request", client.request_bars(bars_request)),
        (
            funding,
            "funding rates request",
            client.request_funding_rates(funding_request),
        ),
        (
            option,
            "option-chain reference price request",
            client.request_option_chain_reference_price(option_request),
        ),
    ]
}

async fn assert_market_data_cancellations(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    mut expected: HashMap<UUID4, &'static str>,
) {
    for _ in 0..expected.len() {
        let event = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("pending market data request must complete at shutdown");

        let Some(DataEvent::RequestFailed(failure)) = event else {
            panic!("expected market data cancellation, received {event:?}");
        };

        let description = expected
            .remove(&failure.request_id)
            .expect("one event per request");
        assert_eq!(failure.reason, format!("OKX {description} cancelled"));
        assert!(failure.response.is_none());
    }
}

#[rstest]
#[case::stop("stop")]
#[case::reset("reset")]
#[case::disconnect("disconnect")]
#[case::dispose("dispose")]
#[tokio::test]
async fn shutdown_completes_gated_market_data_requests(#[case] boundary: &str) {
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let (entered, mut arrivals) = tokio::sync::mpsc::unbounded_channel();
    let (addr, server) = start_gated_market_data_server(gate.clone(), entered).await;
    let (mut client, mut rx) = create_test_data_client(addr, false);
    client.connect().await.unwrap();

    while let Ok(event) = rx.try_recv() {
        assert!(matches!(event, DataEvent::Data(Data::Instrument(_))));
    }

    let expected = request_market_data(&client).map(|(id, description, result)| {
        result.unwrap();
        (id, description)
    });

    let mut paths: Vec<_> = Vec::new();

    for _ in MARKET_DATA_ROUTES {
        let path = tokio::time::timeout(Duration::from_secs(3), arrivals.recv())
            .await
            .expect("request must reach its HTTP gate")
            .unwrap();
        paths.push(path);
    }

    let mut expected_paths = MARKET_DATA_ROUTES.map(|(path, _)| path);
    paths.sort_unstable();
    expected_paths.sort_unstable();
    assert_eq!(paths, expected_paths);

    let failures = assert_market_data_cancellations(&mut rx, expected.into());

    if boundary == "disconnect" {
        let mut disconnect = std::pin::pin!(client.disconnect());
        assert!(futures_util::poll!(disconnect.as_mut()).is_pending());
        failures.await;
        gate.add_permits(MARKET_DATA_ROUTES.len());
        disconnect.await.unwrap();
    } else {
        match boundary {
            "stop" => client.stop().unwrap(),
            "reset" => client.reset().unwrap(),
            "dispose" => client.dispose().unwrap(),
            _ => unreachable!(),
        }

        failures.await;
        gate.add_permits(MARKET_DATA_ROUTES.len());
    }

    for (_, _, result) in request_market_data(&client) {
        assert!(result.is_err());
    }

    client.disconnect().await.unwrap();
    assert_eq!(
        arrivals.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty
    );
    assert_eq!(
        rx.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty
    );

    client.connect().await.unwrap();

    let responses = [
        ("Book", None),
        ("Book", None),
        ("Trades", Some(1)),
        ("Bars", Some(1)),
        ("FundingRates", Some(2)),
        ("OptionChainReferencePrice", None),
    ];

    let mut expected: HashMap<_, _> = request_market_data(&client)
        .into_iter()
        .zip(responses)
        .map(|((id, _, result), response)| {
            result.unwrap();
            (id, response)
        })
        .collect();

    gate.add_permits(MARKET_DATA_ROUTES.len());
    tokio::time::timeout(Duration::from_secs(3), async {
        while !expected.is_empty() {
            match rx.recv().await.unwrap() {
                DataEvent::Response(response) => {
                    let summary = (response.kind(), response.record_count());
                    assert_eq!(expected.remove(response.correlation_id()), Some(summary));
                    assert_eq!(response.client_id(), &*OKX_CLIENT_ID);
                }
                DataEvent::Data(Data::Instrument(_)) => {}
                other => panic!("unexpected event after reconnect: {other:?}"),
            }
        }
    })
    .await
    .expect("new request generation must complete all six requests");

    client.disconnect().await.unwrap();
    assert_eq!(
        rx.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty
    );
    server.abort();
}

#[tokio::test]
async fn dropping_client_completes_pending_market_data_request() {
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let (entered, mut arrivals) = tokio::sync::mpsc::unbounded_channel();
    let (addr, server) = start_gated_market_data_server(gate.clone(), entered).await;
    let (client, mut rx) = create_test_data_client(addr, false);

    let request_id = UUID4::new();
    let instrument_id = InstrumentId::from("BTC-USDT-SWAP.OKX");

    let request = RequestFundingRates::new(
        instrument_id,
        None,
        None,
        None,
        None,
        request_id,
        UnixNanos::default(),
        None,
    );

    client.request_funding_rates(request).unwrap();

    let route = tokio::time::timeout(Duration::from_secs(3), arrivals.recv())
        .await
        .expect("request must reach its HTTP gate");
    assert_eq!(route, Some("/api/v5/public/funding-rate-history"));

    // Leave the admitted request as the only sender on the original channel
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
    replace_data_event_sender(sender);
    drop(client);

    let expected = HashMap::from([(request_id, "funding rates request")]);
    assert_market_data_cancellations(&mut rx, expected).await;
    gate.add_permits(1);

    let event = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .expect("all original senders must be dropped");
    assert!(
        event.is_none(),
        "unexpected duplicate completion: {event:?}"
    );
    server.abort();
}

#[rstest]
#[case::spot(vec![OKXInstrumentType::Spot], "BTC-USDT.OKX", "SPOT")]
#[case::mixed(vec![OKXInstrumentType::Margin, OKXInstrumentType::Spot], "BTC-USDT.OKX", "SPOT")]
#[case::margin(vec![OKXInstrumentType::Margin], "BTC-USDT.OKX", "MARGIN")]
#[case::swap(vec![OKXInstrumentType::Margin], "BTC-USDT-SWAP.OKX", "SWAP")]
#[tokio::test]
async fn individual_instrument_subscriptions_select_product(
    #[case] instrument_types: Vec<OKXInstrumentType>,
    #[case] symbol: &str,
    #[case] expected: &str,
) {
    let (mut client, mut received, server) = connect_captured_data_client(instrument_types).await;
    let instrument_id = InstrumentId::from(symbol);

    let definition = SubscribeInstrument::new(
        instrument_id,
        Some(*OKX_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    let status = SubscribeInstrumentStatus::new(
        instrument_id,
        Some(*OKX_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    client.subscribe_instrument(definition).unwrap();
    assert_instrument_subscription(&mut received, expected).await;

    client.subscribe_instrument_status(status).unwrap();
    assert_instrument_subscription(&mut received, expected).await;

    client.disconnect().await.unwrap();
    server.abort();
}

#[rstest]
#[case("BTC-USD_UM_XPERP-310404.OKX")]
#[case("BTC-USD_UM-261030.OKX")]
#[tokio::test]
async fn usd_margined_futures_use_regular_subscriptions(#[case] instrument_id: &str) {
    let (mut client, mut received, server) =
        connect_captured_data_client(vec![OKXInstrumentType::Futures]).await;
    let instrument_id = InstrumentId::from(instrument_id);
    client
        .subscribe_quotes(SubscribeQuotes::new(
            instrument_id,
            Some(*OKX_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();
    client
        .subscribe_trades(SubscribeTrades::new(
            instrument_id,
            Some(*OKX_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();
    client
        .subscribe_book_depth(SubscribeBookDepth::new(
            instrument_id,
            BookType::L2_MBP,
            Some(*OKX_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            false,
            None,
            None,
        ))
        .unwrap();
    let mut frames = Vec::new();
    for _ in 0..3 {
        frames.push(
            tokio::time::timeout(Duration::from_secs(5), received.recv())
                .await
                .unwrap()
                .unwrap(),
        );
    }

    client
        .unsubscribe_quotes(&UnsubscribeQuotes::new(
            instrument_id,
            Some(*OKX_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();
    client
        .unsubscribe_trades(&UnsubscribeTrades::new(
            instrument_id,
            Some(*OKX_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();
    client
        .unsubscribe_book_depth(&UnsubscribeBookDepth::new(
            instrument_id,
            Some(*OKX_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();

    for _ in 0..3 {
        frames.push(
            tokio::time::timeout(Duration::from_secs(5), received.recv())
                .await
                .unwrap()
                .unwrap(),
        );
    }

    client.disconnect().await.unwrap();
    server.abort();

    let mut actual = frames
        .iter()
        .map(|(endpoint, frame)| {
            (
                *endpoint,
                frame["op"].as_str().unwrap().to_string(),
                frame["args"].clone(),
            )
        })
        .collect::<Vec<_>>();

    let mut expected = ["subscribe", "unsubscribe"]
        .into_iter()
        .flat_map(|op| {
            ["bbo-tbt", "trades", "books5"]
                .into_iter()
                .map(move |channel| {
                    (
                        "/public",
                        op.to_string(),
                        json!([{"channel": channel, "instId": instrument_id.symbol.as_str()}]),
                    )
                })
        })
        .collect::<Vec<_>>();

    actual.sort_by_cached_key(|item| format!("{}{}{}", item.0, item.1, item.2));
    expected.sort_by_cached_key(|item| format!("{}{}{}", item.0, item.1, item.2));

    assert_eq!(actual, expected);
}

#[rstest]
#[case::public("BTC-USD_UM-261030.OKX", "/public", "bbo-tbt", "instId")]
#[case::business("BTC-USDT_BTC-USDT-SWAP.OKX", "/business", "sprd-bbo-tbt", "sprdId")]
#[tokio::test]
async fn quote_resubscribe_preserves_wire_order(
    #[case] instrument: &str,
    #[case] socket: &str,
    #[case] channel: &str,
    #[case] id_key: &str,
) {
    let (mut client, mut received, server) =
        connect_captured_data_client(vec![OKXInstrumentType::Futures]).await;
    let id = InstrumentId::from(instrument);

    let subscribe = SubscribeQuotes::new(
        id,
        Some(*OKX_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    let unsubscribe = UnsubscribeQuotes::new(
        id,
        Some(*OKX_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    client.subscribe_quotes(subscribe.clone()).unwrap();
    client.unsubscribe_quotes(&unsubscribe).unwrap();
    client.subscribe_quotes(subscribe).unwrap();

    let mut frames = Vec::new();

    for _ in 0..3 {
        let (endpoint, frame) = tokio::time::timeout(Duration::from_secs(5), received.recv())
            .await
            .unwrap()
            .unwrap();
        frames.push((endpoint, frame["op"].clone(), frame["args"].clone()));
    }

    client.disconnect().await.unwrap();
    server.abort();

    assert_eq!(
        frames,
        ["subscribe", "unsubscribe", "subscribe"].map(|operation| (
            socket,
            json!(operation),
            json!([{"channel": channel, (id_key): id.symbol.as_str()}]),
        )),
    );
}

async fn connect_captured_data_client(
    instrument_types: Vec<OKXInstrumentType>,
) -> (
    OKXDataClient,
    tokio::sync::mpsc::UnboundedReceiver<(&'static str, Value)>,
    tokio::task::JoinHandle<()>,
) {
    let (captured, mut received) = tokio::sync::mpsc::unbounded_channel();
    let mut router = Router::new();

    for endpoint in ["/public", "/business"] {
        let captured = captured.clone();
        router = router.route(
            endpoint,
            get(move |upgrade: WebSocketUpgrade| {
                let captured = captured.clone();

                async move {
                    upgrade.on_upgrade(move |socket| {
                        capture_subscription_frames(socket, endpoint, captured)
                    })
                }
            }),
        );
    }

    let router = router.route(
        "/api/v5/public/instruments",
        get(|Query(params): Query<HashMap<String, String>>| async move {
            let fixture = match params["instType"].as_str() {
                "FUTURES" => "http_get_instruments_futures.json",
                "MARGIN" => "http_get_instruments_margin.json",
                "SPOT" => "http_get_instruments_spot.json",
                product => panic!("unexpected instrument type {product}"),
            };

            Json(load_test_data(fixture))
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
    replace_data_event_sender(sender);
    let config = OKXDataClientConfig::builder()
        .instrument_types(instrument_types.clone())
        .base_url_http(format!("http://{addr}"))
        .base_url_ws_public(format!("ws://{addr}/public"))
        .base_url_ws_business(format!("ws://{addr}/business"))
        .book_stale_check_interval_secs(0)
        .update_instruments_interval_mins(0)
        .build();
    let mut client = OKXDataClient::new(*OKX_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    for inst_type in instrument_types {
        let expected = inst_type.as_ref().to_ascii_uppercase();
        assert_instrument_subscription(&mut received, &expected).await;
    }

    (client, received, server)
}

async fn assert_instrument_subscription(
    received: &mut tokio::sync::mpsc::UnboundedReceiver<(&'static str, Value)>,
    expected: &str,
) {
    let (endpoint, frame) = tokio::time::timeout(Duration::from_secs(5), received.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(endpoint, "/public");
    assert_eq!(frame["op"], "subscribe");
    assert_eq!(
        frame["args"],
        json!([{"channel": "instruments", "instType": expected}])
    );
}

async fn capture_subscription_frames(
    mut socket: WebSocket,
    endpoint: &'static str,
    captured: tokio::sync::mpsc::UnboundedSender<(&'static str, Value)>,
) {
    while let Some(Ok(Message::Text(text))) = socket.next().await {
        let request: Value = serde_json::from_str(&text).unwrap();
        let operation = &request["op"];
        if operation != "subscribe" && operation != "unsubscribe" {
            continue;
        }

        captured.send((endpoint, request.clone())).unwrap();

        for arg in request["args"].as_array().unwrap() {
            let response = json!({"event": operation, "arg": arg}).to_string();
            socket.send(Message::Text(response.into())).await.unwrap();
        }
    }
}
