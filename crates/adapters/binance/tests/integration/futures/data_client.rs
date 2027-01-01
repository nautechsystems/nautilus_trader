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

//! Integration tests for the Binance Futures data client.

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

use ahash::AHashSet;
use axum::{
    Router,
    body::to_bytes,
    extract::{
        Query, RawQuery, State,
        ws::{Message, WebSocket},
    },
    http::{StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use jiff::{SignedDuration, Timestamp};
use nautilus_common::{
    clients::DataClient,
    live::runner::{set_data_event_sender, set_system_event_sender},
    messages::{
        DataEvent, SystemEvent,
        data::{
            CustomDataResponse, DataRequestFailed, DataResponse, FundingRatesResponse, RequestBars,
            RequestBookSnapshot, RequestCustomData, RequestFundingRates, RequestInstrument,
            RequestInstruments, RequestTrades, SubscriptionError,
            subscribe::{
                SubscribeBars, SubscribeBookDeltas, SubscribeBookDepth, SubscribeCustomData,
                SubscribeInstrumentStatus, SubscribeMarkPrices, SubscribeQuotes, SubscribeTrades,
            },
            unsubscribe::{
                UnsubscribeBookDeltas, UnsubscribeBookDepth, UnsubscribeCustomData,
                UnsubscribeQuotes, UnsubscribeTrades,
            },
        },
        system::SocketState,
    },
    testing::wait_until_async,
};
use nautilus_core::{Params, UUID4, UnixNanos, time::get_atomic_clock_realtime};
use nautilus_live::{SocketReconnectRegistry, SocketReconnectRequestOutcome};
use nautilus_model::{
    data::{
        BarType, BookOrder, CustomData, Data, DataType, FundingRateUpdate, InstrumentStatus,
        OrderBookDelta, OrderBookDeltas, QuoteTick,
    },
    enums::{AggressorSide, BookAction, BookType, MarketStatusAction, OrderSide, RecordFlag},
    identifiers::{ClientId, InstrumentId, TradeId},
    instruments::{Instrument, InstrumentAny},
    orderbook::OrderBook,
};
use nautilus_network::http::HttpClient;
use parking_lot::Mutex;
use rstest::rstest;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use ustr::Ustr;

use crate::{
    common::{
        bar::BinanceBar,
        consts::{BINANCE_CLIENT_ID, BINANCE_VENUE},
        enums::{BinanceEnvironment, BinanceProductType},
        testing::{advance_instrument_clock, publish_instrument_snapshots, spawn_instrument_timer},
    },
    config::{BinanceDataClientConfig, BinanceInstrumentProviderConfig},
    data_types::{
        BinanceFuturesLiquidation, BinanceFuturesMarkPriceUpdate, BinanceFuturesOpenInterest,
        BinanceFuturesOpenInterestHist, BinanceFuturesOpenInterestHistPoint, BinanceFuturesTicker,
    },
    futures::{
        BinanceFuturesDataClient,
        http::{
            client::BinanceRawFuturesHttpClient, error::BinanceFuturesHttpError,
            models::BinanceFundingRate,
        },
    },
};

type MarketQuery = (String, HashMap<String, String>);
type MarketQueries = Arc<Mutex<Vec<MarketQuery>>>;

// Captured USD-M raw trade stream messages: a zero-quantity NA message, then a trade
const RAW_TRADE_STREAM_MESSAGES: [&str; 2] = [
    include_str!("../../../test_data/futures/market_data_json/trade_stream_na.json"),
    include_str!("../../../test_data/futures/market_data_json/trade_stream.json"),
];

const OPEN_INTEREST_HISTORY_USD_M: [BinanceFuturesOpenInterestHistPoint; 2] = [
    BinanceFuturesOpenInterestHistPoint {
        sum_open_interest: dec!(20403.12345678),
        sum_open_interest_value: dec!(176196512.12345678),
        ts_event: UnixNanos::from_millis(1_700_000_000_000),
    },
    BinanceFuturesOpenInterestHistPoint {
        sum_open_interest: dec!(101.0),
        sum_open_interest_value: dec!(1005.0),
        ts_event: UnixNanos::from_millis(1_700_000_300_000),
    },
];

const OPEN_INTEREST_HISTORY_COIN_M: [BinanceFuturesOpenInterestHistPoint; 2] = [
    BinanceFuturesOpenInterestHistPoint {
        sum_open_interest: dec!(200.0),
        sum_open_interest_value: dec!(1500.0),
        ts_event: UnixNanos::from_millis(1_700_000_600_000),
    },
    BinanceFuturesOpenInterestHistPoint {
        sum_open_interest: dec!(201.0),
        sum_open_interest_value: dec!(1510.0),
        ts_event: UnixNanos::from_millis(1_700_000_900_000),
    },
];

#[derive(Clone)]
struct DataTestServerState {
    exchange_info_requests:
        Option<tokio::sync::mpsc::UnboundedSender<tokio::sync::oneshot::Sender<Response>>>,
    depth_failures_before_success: usize,
    depth_requests: Arc<AtomicUsize>,
    depth_request_times: Arc<Mutex<Vec<tokio::time::Instant>>>,
    depth_response_delay: Duration,
    depth_snapshot_last_update_ids: Vec<u64>,
    depth_update_delay: Duration,
    depth_update_first_update_id: u64,
    depth_update_final_update_id: u64,
    depth_update_prev_final_update_id: u64,
    second_depth_update_prev_final_update_id: Option<u64>,
    empty_depth_update_index: Option<usize>,
    depth_update_repetitions: usize,
    stale_depth_updates_on_unsubscribe: usize,
    unsubscribe_failures_before_success: usize,
    unsubscribe_requests: Arc<AtomicUsize>,
    connection_count: Arc<AtomicUsize>,
    send_ticker_on_connect: bool,
    subscriptions: Arc<Mutex<Vec<Vec<String>>>>,
    unsubscriptions: Arc<Mutex<Vec<Vec<String>>>>,
    market_queries: MarketQueries,
    empty_klines: bool,
}

impl Default for DataTestServerState {
    fn default() -> Self {
        Self {
            exchange_info_requests: None,
            depth_failures_before_success: 0,
            depth_requests: Arc::new(AtomicUsize::new(0)),
            depth_request_times: Arc::default(),
            depth_response_delay: Duration::ZERO,
            depth_snapshot_last_update_ids: vec![1_027_024],
            depth_update_delay: Duration::from_millis(50),
            depth_update_first_update_id: 1_027_024,
            depth_update_final_update_id: 1_027_025,
            depth_update_prev_final_update_id: 1_027_023,
            second_depth_update_prev_final_update_id: None,
            empty_depth_update_index: None,
            depth_update_repetitions: 1,
            stale_depth_updates_on_unsubscribe: 0,
            unsubscribe_failures_before_success: 0,
            unsubscribe_requests: Arc::new(AtomicUsize::new(0)),
            connection_count: Arc::new(AtomicUsize::new(0)),
            send_ticker_on_connect: false,
            subscriptions: Arc::new(Mutex::new(Vec::new())),
            unsubscriptions: Arc::new(Mutex::new(Vec::new())),
            market_queries: Arc::new(Mutex::new(Vec::new())),
            empty_klines: false,
        }
    }
}

fn stream_depth_levels(stream: &str) -> Option<usize> {
    stream
        .split("@depth")
        .nth(1)
        .and_then(|suffix| suffix.split('@').next())
        .and_then(|value| value.parse::<usize>().ok())
}

/// A delayed unsubscribe confirmation holding stale in-flight depth frames,
/// released when the next subscribe arrives.
#[derive(Clone)]
struct StaleUnsubscribe {
    id: u64,
    stream: String,
    count: usize,
}

fn stale_depth_update(state: &DataTestServerState, stream: &str) -> serde_json::Value {
    let mut update = json!({
        "e": "depthUpdate",
        "E": 1_700_000_000_000_i64,
        "T": 1_700_000_000_000_i64,
        "s": "BTCUSDT",
        "U": state.depth_update_first_update_id,
        "u": state.depth_update_final_update_id,
        "pu": state.depth_update_prev_final_update_id,
        "b": [["100.00", "999.000"], ["99.00", "999.000"]],
        "a": [["200.00", "999.000"], ["201.00", "999.000"]]
    });

    if let Some(depth) = stream_depth_levels(stream) {
        update["b"] = serde_json::to_value(
            (0..depth)
                .map(|i| [(100 - i).to_string(), "999.000".to_string()])
                .collect::<Vec<_>>(),
        )
        .unwrap();
        update["a"] = serde_json::to_value(
            (0..depth)
                .map(|i| [(200 + i).to_string(), "999.000".to_string()])
                .collect::<Vec<_>>(),
        )
        .unwrap();
    }
    update
}

fn liquidation_data_type_for_instrument(instrument_id: InstrumentId) -> DataType {
    let metadata = Params::new(
        [(
            "instrument_id".to_string(),
            serde_json::Value::String(instrument_id.to_string()),
        )]
        .into(),
    );
    DataType::new(
        "BinanceFuturesLiquidation",
        Some(metadata),
        Some(instrument_id.to_string()),
    )
}

fn open_interest_data_type_for_instrument(instrument_id: InstrumentId) -> DataType {
    let metadata = Params::new(
        [(
            "instrument_id".to_string(),
            serde_json::Value::String(instrument_id.to_string()),
        )]
        .into(),
    );
    DataType::new(
        "BinanceFuturesOpenInterest",
        Some(metadata),
        Some(instrument_id.to_string()),
    )
}

fn open_interest_hist_data_type_for_instrument(
    instrument_id: InstrumentId,
    period: &str,
) -> DataType {
    let metadata = Params::new(
        [
            (
                "instrument_id".to_string(),
                serde_json::Value::String(instrument_id.to_string()),
            ),
            (
                "period".to_string(),
                serde_json::Value::String(period.to_string()),
            ),
        ]
        .into(),
    );
    DataType::new(
        "BinanceFuturesOpenInterestHist",
        Some(metadata),
        Some(instrument_id.to_string()),
    )
}

fn binance_bar_data_type(bar_type: BarType) -> DataType {
    let metadata = Params::new(
        [(
            "bar_type".to_string(),
            serde_json::Value::String(bar_type.to_string()),
        )]
        .into(),
    );
    DataType::new("BinanceBar", Some(metadata), Some(bar_type.to_string()))
}

fn binance_bar_item_data_type(bar_type: BarType) -> DataType {
    let metadata = Params::new(
        [
            (
                "bar_type".to_string(),
                serde_json::Value::String(bar_type.to_string()),
            ),
            (
                "instrument_id".to_string(),
                serde_json::Value::String(bar_type.instrument_id().to_string()),
            ),
        ]
        .into(),
    );
    DataType::new("BinanceBar", Some(metadata), Some(bar_type.to_string()))
}

fn json_response(body: &serde_json::Value) -> Response {
    (
        StatusCode::OK,
        [("content-type", "application/json")],
        body.to_string(),
    )
        .into_response()
}

fn load_fixture(name: &str) -> serde_json::Value {
    let path = format!(
        "{}/test_data/futures/http_json/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    let content = std::fs::read_to_string(&path).expect("Failed to read fixture");
    serde_json::from_str(&content).expect("Failed to parse fixture JSON")
}

async fn handle_ws(
    State(state): State<DataTestServerState>,
    ws: axum::extract::WebSocketUpgrade,
) -> Response {
    ws.on_upgrade(move |socket| handle_ws_connection(socket, state))
}

async fn handle_ws_connection(mut socket: WebSocket, state: DataTestServerState) {
    state.connection_count.fetch_add(1, Ordering::Relaxed);

    // A delayed unsubscribe confirmation is connection-scoped: a reconnect discards
    // it like a dead connection discards in-flight frames
    let mut stale_pending: Option<StaleUnsubscribe> = None;

    if state.send_ticker_on_connect {
        tokio::time::sleep(Duration::from_millis(200)).await;
        let ticker = ticker_stream_payload();
        let _result = socket.send(Message::Text(ticker.to_string().into())).await;
    }

    while let Some(Ok(msg)) = socket.recv().await {
        if let Message::Text(text) = msg
            && let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&text)
        {
            let method = parsed.get("method").and_then(|m| m.as_str());
            let id = parsed.get("id").and_then(|v| v.as_u64()).unwrap_or(1);

            if method == Some("SUBSCRIBE") {
                // Release any delayed unsubscribe confirmation first: its stale frames
                // were in flight before the confirmation and reach the client before
                // the new stream's frames
                if let Some(stale) = stale_pending.take() {
                    for _ in 0..stale.count {
                        let update = stale_depth_update(&state, &stale.stream);
                        let _result = socket.send(Message::Text(update.to_string().into())).await;
                    }
                    let resp = json!({"result": null, "id": stale.id});
                    let _result = socket.send(Message::Text(resp.to_string().into())).await;
                }

                let resp = json!({"result": null, "id": id});
                let _result = socket.send(Message::Text(resp.to_string().into())).await;

                let streams = parsed
                    .get("params")
                    .and_then(|p| p.as_array())
                    .map_or_default(|params| {
                        params
                            .iter()
                            .filter_map(|param| param.as_str().map(str::to_string))
                            .collect::<Vec<_>>()
                    });

                if !streams.is_empty() {
                    state.subscriptions.lock().push(streams.clone());
                }

                for stream in streams {
                    let symbol = stream
                        .split_once('@')
                        .map_or(stream.as_str(), |(symbol, _)| symbol)
                        .to_ascii_uppercase();

                    if stream.contains("@aggTrade") {
                        let trade = json!({
                            "e": "aggTrade",
                            "E": 1_700_000_000_000_i64,
                            "s": symbol,
                            "a": 1,
                            "p": "50000.00",
                            "q": "0.001",
                            "f": 1,
                            "l": 1,
                            "T": 1_700_000_000_000_i64,
                            "m": false
                        });
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        let _result = socket.send(Message::Text(trade.to_string().into())).await;
                    } else if stream.ends_with("@trade") {
                        tokio::time::sleep(Duration::from_millis(50)).await;

                        for trade in RAW_TRADE_STREAM_MESSAGES {
                            let _result =
                                socket.send(Message::Text(trade.to_string().into())).await;
                        }
                    } else if stream.contains("@bookTicker") {
                        let quote = json!({
                            "e": "bookTicker",
                            "u": 12345,
                            "E": 1_700_000_000_000_i64,
                            "T": 1_700_000_000_000_i64,
                            "s": symbol,
                            "b": "50000.00",
                            "B": "1.000",
                            "a": "50001.00",
                            "A": "0.500"
                        });
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        let _result = socket.send(Message::Text(quote.to_string().into())).await;
                    } else if stream.contains("@ticker") {
                        let ticker = ticker_stream_payload();
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        let _result = socket.send(Message::Text(ticker.to_string().into())).await;
                    } else if stream.contains("@kline_") {
                        let kline = json!({
                            "e": "kline",
                            "E": 1_700_000_059_999_i64,
                            "s": symbol,
                            "k": {
                                "t": 1_700_000_000_000_i64,
                                "T": 1_700_000_059_999_i64,
                                "s": "BTCUSDT",
                                "i": "1m",
                                "f": 201,
                                "L": 207,
                                "o": "50000.00",
                                "c": "50002.00",
                                "h": "50003.00",
                                "l": "49999.00",
                                "v": "7.500",
                                "n": 7,
                                "x": true,
                                "q": "375007.50",
                                "V": "3.250",
                                "Q": "162501.25",
                                "B": "0"
                            }
                        });
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        let _result = socket.send(Message::Text(kline.to_string().into())).await;
                    } else if stream.contains("@depth") {
                        for index in 0..state.depth_update_repetitions {
                            let depth_update = depth_update_message(&state, &stream, index);
                            tokio::time::sleep(state.depth_update_delay).await;
                            let _result = socket
                                .send(Message::Text(depth_update.to_string().into()))
                                .await;
                        }
                    } else if stream.contains("@markPrice") {
                        let mark_price = json!({
                            "e": "markPriceUpdate",
                            "E": 1_700_000_000_000_i64,
                            "s": "BTCUSDT",
                            "p": "50000.50",
                            "i": "50000.25",
                            "P": "50000.75",
                            "r": "0.00010000",
                            "T": 1_700_028_800_000_i64
                        });
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        let _result = socket
                            .send(Message::Text(mark_price.to_string().into()))
                            .await;
                    } else if stream.contains("@forceOrder") || stream.contains("!forceOrder@arr") {
                        let last_filled_qty = if stream.contains("!forceOrder@arr") {
                            "0.002"
                        } else {
                            "0.001"
                        };
                        let liquidation = json!({
                            "e": "forceOrder",
                            "E": 1_700_000_000_000_i64,
                            "o": {
                                "s": "BTCUSDT",
                                "S": "SELL",
                                "o": "LIMIT",
                                "f": "IOC",
                                "q": "0.003",
                                "p": "50000.10",
                                "ap": "50000.20",
                                "X": "FILLED",
                                "l": last_filled_qty,
                                "z": "0.003",
                                "T": 1_700_000_000_000_i64
                            }
                        });
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        let _result = socket
                            .send(Message::Text(liquidation.to_string().into()))
                            .await;
                    }
                }
            } else if method == Some("UNSUBSCRIBE") {
                let streams = parsed
                    .get("params")
                    .and_then(|p| p.as_array())
                    .map_or_default(|params| {
                        params
                            .iter()
                            .filter_map(|param| param.as_str().map(str::to_string))
                            .collect::<Vec<_>>()
                    });

                let stale_stream = streams
                    .iter()
                    .find(|stream| {
                        stream.contains("@depth") && state.stale_depth_updates_on_unsubscribe > 0
                    })
                    .cloned();

                let unsubscribe_request =
                    state.unsubscribe_requests.fetch_add(1, Ordering::Relaxed);
                if unsubscribe_request < state.unsubscribe_failures_before_success {
                    let resp = json!({"code": -1003, "msg": "Unsubscribe rejected", "id": id});
                    let _result = socket.send(Message::Text(resp.to_string().into())).await;
                } else if let Some(stream) = stale_stream {
                    // Delay the confirmation and the stale in-flight frames until the
                    // next subscribe arrives
                    stale_pending = Some(StaleUnsubscribe {
                        id,
                        stream,
                        count: state.stale_depth_updates_on_unsubscribe,
                    });
                } else {
                    let resp = json!({"result": null, "id": id});
                    let _result = socket.send(Message::Text(resp.to_string().into())).await;
                }

                if !streams.is_empty() {
                    state.unsubscriptions.lock().push(streams);
                }
            }
        }
    }
}

fn depth_update_message(
    state: &DataTestServerState,
    stream: &str,
    index: usize,
) -> serde_json::Value {
    let update_offset = index as u64;

    let first_update_id = if index == 0 {
        state.depth_update_first_update_id
    } else {
        state.depth_update_final_update_id + update_offset
    };

    let prev_final_update_id = if index == 0 {
        state.depth_update_prev_final_update_id
    } else if index == 1 {
        state
            .second_depth_update_prev_final_update_id
            .unwrap_or(state.depth_update_final_update_id)
    } else {
        state.depth_update_final_update_id + update_offset - 1
    };

    let mut depth_update = json!({
        "e": "depthUpdate",
        "E": 1_700_000_000_000_i64,
        "T": 1_700_000_000_000_i64,
        "s": "BTCUSDT",
        "U": first_update_id,
        "u": state.depth_update_final_update_id + update_offset,
        "pu": prev_final_update_id,
        "b": [["50000.00", "1.000"], ["49999.00", "2.000"]],
        "a": [["50001.00", "0.500"], ["50002.00", "1.500"]]
    });

    if state.empty_depth_update_index == Some(index) {
        depth_update["b"] = json!([]);
        depth_update["a"] = json!([]);
    }

    if let Some(depth) = stream_depth_levels(stream) {
        let offset = index * depth;
        depth_update["b"] = serde_json::to_value(
            (0..depth)
                .map(|i| [(50000 - offset - i).to_string(), "2.000".to_string()])
                .collect::<Vec<_>>(),
        )
        .unwrap();
        depth_update["a"] = serde_json::to_value(
            (0..depth)
                .map(|i| [(50001 + offset + i).to_string(), "3.000".to_string()])
                .collect::<Vec<_>>(),
        )
        .unwrap();
    }

    depth_update
}

async fn handle_depth(
    State(state): State<DataTestServerState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let coin_m = query
        .get("symbol")
        .is_some_and(|symbol| symbol.starts_with("BTCUSD_"));
    state
        .depth_request_times
        .lock()
        .push(tokio::time::Instant::now());
    let request = state.depth_requests.fetch_add(1, Ordering::Relaxed);
    if request < state.depth_failures_before_success {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            [("content-type", "application/json")],
            json!({"code": -1000, "msg": "Transient depth failure"}).to_string(),
        )
            .into_response();
    }

    let successful_request = request - state.depth_failures_before_success;
    let last_update_id = state
        .depth_snapshot_last_update_ids
        .get(successful_request)
        .copied()
        .or_else(|| state.depth_snapshot_last_update_ids.last().copied())
        .unwrap_or(1_027_024);

    tokio::time::sleep(state.depth_response_delay).await;

    json_response(&json!({
        "lastUpdateId": last_update_id,
        "E": 1_700_000_000_000_i64,
        "T": 1_700_000_000_000_i64,
        "bids": [["50000.00", "1.000"], ["49999.00", "2.000"]],
        "asks": [["50001.00", if coin_m { "1" } else { "0.500" }], ["50002.00", if coin_m { "2" } else { "1.500" }]]
    }))
}

async fn handle_open_interest() -> Response {
    json_response(&json!({
        "symbol": "BTCUSDT",
        "openInterest": "12345.678",
        "time": 1_700_000_000_000_i64
    }))
}

async fn handle_open_interest_coinm() -> Response {
    json_response(&json!({
        "symbol": "BTCUSD_PERP",
        "openInterest": "987.654",
        "time": 1_700_000_005_000_i64
    }))
}

async fn handle_open_interest_hist(raw_query: RawQuery) -> Response {
    let query = raw_query.0.unwrap_or_default();
    let params: HashMap<String, String> = serde_urlencoded::from_str(&query).unwrap_or_default();

    if params
        .get("symbol")
        .is_some_and(|symbol| symbol == "BTCUSDT")
        && params.get("period").is_some_and(|period| period == "5m")
    {
        return json_response(&json!([
            {
                "symbol": "BTCUSDT",
                "sumOpenInterest": "20403.12345678",
                "sumOpenInterestValue": "176196512.12345678",
                "timestamp": 1_700_000_000_000_i64,
                "CMCCirculatingSupply": "123"
            },
            {
                "symbol": "BTCUSDT",
                "sumOpenInterest": "101.0",
                "sumOpenInterestValue": "1005.0",
                "timestamp": 1_700_000_300_000_i64,
                "CMCCirculatingSupply": "123"
            }
        ]));
    }

    if params.get("pair").is_some_and(|pair| pair == "BTCUSD")
        && params
            .get("contractType")
            .is_some_and(|contract_type| contract_type == "PERPETUAL")
        && params.get("period").is_some_and(|period| period == "5m")
    {
        return json_response(&json!([
            {
                "pair": "BTCUSD",
                "contractType": "PERPETUAL",
                "sumOpenInterest": "200.0",
                "sumOpenInterestValue": "1500.0",
                "timestamp": 1_700_000_600_000_i64
            },
            {
                "pair": "BTCUSD",
                "contractType": "PERPETUAL",
                "sumOpenInterest": "201.0",
                "sumOpenInterestValue": "1510.0",
                "timestamp": 1_700_000_900_000_i64
            }
        ]));
    }

    if params.get("pair").is_some_and(|pair| pair == "BTCUSD")
        && params
            .get("contractType")
            .is_some_and(|contract_type| contract_type == "CURRENT_QUARTER")
        && params.get("period").is_some_and(|period| period == "5m")
    {
        return json_response(&json!([
            {
                "pair": "BTCUSD",
                "contractType": "CURRENT_QUARTER",
                "sumOpenInterest": "300.0",
                "sumOpenInterestValue": "2500.0",
                "timestamp": 1_700_001_200_000_i64
            }
        ]));
    }

    (
        StatusCode::BAD_REQUEST,
        [("content-type", "application/json")],
        json!({"code": -1102, "msg": "Unexpected open interest history params"}).to_string(),
    )
        .into_response()
}

fn futures_agg_trades_response(
    state: &DataTestServerState,
    raw_query: &RawQuery,
    path: &str,
) -> Response {
    let query = serde_urlencoded::from_str::<HashMap<String, String>>(
        raw_query.0.as_deref().unwrap_or_default(),
    )
    .unwrap();
    let time = query
        .get("startTime")
        .or_else(|| query.get("endTime"))
        .and_then(|value| value.parse().ok())
        .unwrap_or_else(|| Timestamp::now().as_millisecond());
    state.market_queries.lock().push((path.to_string(), query));
    let quantity = if path.starts_with("/dapi") {
        "2"
    } else {
        "0.123"
    };
    json_response(&json!([{
        "a": 101,
        "p": "50001.23",
        "q": quantity,
        "f": 201,
        "l": 207,
        "T": time,
        "m": false
    }]))
}

async fn handle_usdm_agg_trades(
    State(state): State<DataTestServerState>,
    raw_query: RawQuery,
) -> Response {
    futures_agg_trades_response(&state, &raw_query, "/fapi/v1/aggTrades")
}

async fn handle_coinm_agg_trades(
    State(state): State<DataTestServerState>,
    raw_query: RawQuery,
) -> Response {
    futures_agg_trades_response(&state, &raw_query, "/dapi/v1/aggTrades")
}

fn futures_klines_response(
    state: &DataTestServerState,
    raw_query: &RawQuery,
    path: &str,
) -> Response {
    let query = serde_urlencoded::from_str::<HashMap<String, String>>(
        raw_query.0.as_deref().unwrap_or_default(),
    )
    .unwrap();
    let close_time = query
        .get("endTime")
        .and_then(|value| value.parse::<i64>().ok())
        .map_or_else(|| Timestamp::now().as_millisecond() - 1_000, |end| end - 1);
    state.market_queries.lock().push((path.to_string(), query));

    if state.empty_klines {
        return json_response(&json!([]));
    }

    json_response(&json!([[
        close_time - 59_999,
        "50000.00",
        "50003.00",
        "49999.00",
        "50002.00",
        "8",
        close_time,
        "375007.50",
        7,
        "3",
        "162501.25",
        "0"
    ]]))
}

async fn handle_usdm_klines(
    State(state): State<DataTestServerState>,
    raw_query: RawQuery,
) -> Response {
    futures_klines_response(&state, &raw_query, "/fapi/v1/klines")
}

async fn handle_coinm_klines(
    State(state): State<DataTestServerState>,
    raw_query: RawQuery,
) -> Response {
    futures_klines_response(&state, &raw_query, "/dapi/v1/klines")
}

async fn exchange_info_response(state: DataTestServerState, fixture: &str) -> Response {
    if let Some(requests) = state.exchange_info_requests {
        let (tx, rx) = tokio::sync::oneshot::channel();
        requests.send(tx).unwrap();
        return rx.await.unwrap();
    }

    json_response(&load_fixture(fixture))
}

fn create_data_test_router(state: DataTestServerState) -> Router {
    Router::new()
        .route("/fapi/v1/ping", get(|| async { json_response(&json!({})) }))
        .route("/dapi/v1/ping", get(|| async { json_response(&json!({})) }))
        .route(
            "/fapi/v1/exchangeInfo",
            get(|State(state): State<DataTestServerState>| async move {
                exchange_info_response(state, "exchange_info_usdm.json").await
            }),
        )
        .route(
            "/dapi/v1/exchangeInfo",
            get(|State(state): State<DataTestServerState>| async move {
                exchange_info_response(state, "exchange_info_delivery_coinm.json").await
            }),
        )
        .route("/fapi/v1/depth", get(handle_depth))
        .route("/dapi/v1/depth", get(handle_depth))
        .route(
            "/fapi/v1/cooldown",
            post(|Query(query): Query<HashMap<String, String>>| async move {
                if let Some(hold) = query.get("hold") {
                    tokio::time::sleep(Duration::from_secs(hold.parse().unwrap())).await;
                }

                (
                    StatusCode::TOO_MANY_REQUESTS,
                    [("Retry-After", query["seconds"].clone())],
                    json!({"code": -1003, "msg": "test cooldown"}).to_string(),
                )
            }),
        )
        .route("/fapi/v1/aggTrades", get(handle_usdm_agg_trades))
        .route("/dapi/v1/aggTrades", get(handle_coinm_agg_trades))
        .route("/fapi/v1/klines", get(handle_usdm_klines))
        .route("/dapi/v1/klines", get(handle_coinm_klines))
        .route("/fapi/v1/openInterest", get(handle_open_interest))
        .route("/dapi/v1/openInterest", get(handle_open_interest_coinm))
        .route(
            "/futures/data/openInterestHist",
            get(handle_open_interest_hist),
        )
        .route("/ws", get(handle_ws))
        .with_state(state)
}

async fn start_data_test_server() -> SocketAddr {
    start_data_test_server_with_state(DataTestServerState::default()).await
}

async fn start_data_test_server_with_state(state: DataTestServerState) -> SocketAddr {
    let router = create_data_test_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();

    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    let health_url = format!("http://{addr}/fapi/v1/ping");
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

    addr
}

async fn recv_data(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    timeout: Duration,
) -> Option<Data> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.checked_duration_since(tokio::time::Instant::now())?;
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Some(DataEvent::Data(Data::Instrument(_)))) => {}
            Ok(Some(DataEvent::Data(data))) => return Some(data),
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => return None,
        }
    }
}

fn create_test_data_client(
    base_url_http: String,
    base_url_ws: String,
) -> (
    BinanceFuturesDataClient,
    tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);

    let config = BinanceDataClientConfig {
        product_type: BinanceProductType::UsdM,
        base_url_http: Some(base_url_http),
        base_url_ws: Some(base_url_ws),
        ..Default::default()
    };

    let client =
        BinanceFuturesDataClient::new(*BINANCE_CLIENT_ID, config, BinanceProductType::UsdM)
            .unwrap();

    (client, rx)
}

fn create_test_data_client_for_product_type(
    base_url_http: String,
    base_url_ws: String,
    product_type: BinanceProductType,
) -> (
    BinanceFuturesDataClient,
    tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);

    let config = BinanceDataClientConfig {
        product_type,
        base_url_http: Some(base_url_http),
        base_url_ws: Some(base_url_ws),
        ..Default::default()
    };

    let client = BinanceFuturesDataClient::new(*BINANCE_CLIENT_ID, config, product_type).unwrap();

    (client, rx)
}

fn create_test_data_client_with_raw_trades(
    base_url_http: String,
    base_url_ws: String,
) -> (
    BinanceFuturesDataClient,
    tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);

    let config = BinanceDataClientConfig {
        product_type: BinanceProductType::UsdM,
        base_url_http: Some(base_url_http),
        base_url_ws: Some(base_url_ws),
        use_usdm_raw_trades: true,
        ..Default::default()
    };

    let client =
        BinanceFuturesDataClient::new(*BINANCE_CLIENT_ID, config, BinanceProductType::UsdM)
            .unwrap();

    (client, rx)
}

#[rstest]
#[tokio::test]
async fn test_client_creation() {
    let addr = start_data_test_server().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (client, _rx) = create_test_data_client(base_url_http, base_url_ws);

    assert_eq!(client.client_id(), *BINANCE_CLIENT_ID);
    assert_eq!(DataClient::venue(&client), Some(*BINANCE_VENUE));
    assert!(!client.is_connected());
}

#[derive(Clone, Copy)]
enum AggregateTradeBounds {
    Start,
    End,
    Both,
}

#[rstest]
#[case::usdm(
    BinanceProductType::UsdM,
    "BTCUSDT_260925.BINANCE",
    "btcusdt_260925@bookTicker"
)]
#[case::coinm(
    BinanceProductType::CoinM,
    "BTCUSD_260925.BINANCE",
    "btcusd_260925@bookTicker"
)]
#[tokio::test]
async fn test_delivery_instrument_connects_and_subscribes_with_raw_symbol(
    #[case] product_type: BinanceProductType,
    #[case] expected_id: &str,
    #[case] expected_stream: &str,
) {
    let state = DataTestServerState::default();
    let addr = start_data_test_server_with_state(state.clone()).await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");
    let (mut client, mut rx) =
        create_test_data_client_for_product_type(base_url_http, base_url_ws, product_type);
    let instrument_id = InstrumentId::from(expected_id);

    client.connect().await.unwrap();

    wait_until_async(
        || {
            let found = rx.try_recv().is_ok_and(|event| {
                matches!(
                    event,
                    DataEvent::Data(Data::Instrument(instrument))
                        if matches!(instrument.as_ref(), InstrumentAny::CryptoFuture(future)
                            if future.id == instrument_id)
                )
            });
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    client
        .subscribe_quotes(SubscribeQuotes::new(
            instrument_id,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();

    wait_until_async(
        || {
            let found = recorded_streams_include(&state.subscriptions, expected_stream);
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    wait_until_async(
        || {
            let found = rx.try_recv().is_ok_and(|event| {
                matches!(event, DataEvent::Data(Data::Quote(quote)) if quote.instrument_id == instrument_id)
            });
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;
}

#[rstest]
#[tokio::test]
async fn test_connect_emits_instruments() {
    let addr = start_data_test_server().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, mut rx) = create_test_data_client(base_url_http, base_url_ws);

    client.connect().await.unwrap();
    assert!(client.is_connected());

    wait_until_async(
        || {
            let found = rx
                .try_recv()
                .is_ok_and(|e| matches!(e, DataEvent::Data(Data::Instrument(_))));
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;
}

#[rstest]
#[tokio::test]
async fn test_connect_emits_socket_state_changes() {
    let addr = start_data_test_server().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");
    let (system_tx, mut system_rx) = tokio::sync::mpsc::unbounded_channel();
    set_system_event_sender(system_tx);
    let registry = SocketReconnectRegistry::default();
    let (mut client, _data_rx) =
        registry.scope(|| create_test_data_client(base_url_http, base_url_ws));

    client.connect().await.unwrap();

    let mut changes = Vec::new();
    wait_until_async(
        || {
            while let Ok(event) = system_rx.try_recv() {
                let SystemEvent::SocketState(change) = event;
                changes.push(change);
            }
            let done = changes.len() == 2;
            async move { done }
        },
        Duration::from_secs(5),
    )
    .await;

    assert_eq!(changes.len(), 2);
    assert_eq!(changes[0].client_id, *BINANCE_CLIENT_ID);
    assert_eq!(changes[0].venue, Some(*BINANCE_VENUE));
    assert_eq!(
        changes[0].endpoint,
        ustr::Ustr::from("binance-futures-market-streams")
    );
    assert_eq!(changes[0].state, SocketState::Connected);
    assert_eq!(changes[1].client_id, *BINANCE_CLIENT_ID);
    assert_eq!(changes[1].venue, Some(*BINANCE_VENUE));
    assert_eq!(
        changes[1].endpoint,
        ustr::Ustr::from("binance-futures-public-streams")
    );
    assert_eq!(changes[1].state, SocketState::Connected);

    let market_endpoint = ustr::Ustr::from("binance-futures-market-streams");
    let public_endpoint = ustr::Ustr::from("binance-futures-public-streams");
    let market_handle = registry
        .handle(*BINANCE_CLIENT_ID, market_endpoint)
        .unwrap();
    let public_handle = registry
        .handle(*BINANCE_CLIENT_ID, public_endpoint)
        .unwrap();
    assert_eq!(
        market_handle.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted
    );
    assert_eq!(
        public_handle.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted
    );

    let mut disconnected = std::collections::HashSet::new();
    wait_until_async(
        || {
            while let Ok(event) = system_rx.try_recv() {
                let SystemEvent::SocketState(change) = event;
                if change.state == SocketState::Disconnected {
                    disconnected.insert(change.endpoint);
                }
            }
            let done =
                disconnected.contains(&market_endpoint) && disconnected.contains(&public_endpoint);
            async move { done }
        },
        Duration::from_secs(5),
    )
    .await;

    client.disconnect().await.unwrap();
    assert!(
        registry
            .handle(*BINANCE_CLIENT_ID, market_endpoint)
            .is_none()
    );
    assert!(
        registry
            .handle(*BINANCE_CLIENT_ID, public_endpoint)
            .is_none()
    );
}

#[rstest]
#[tokio::test]
async fn test_disconnect_sets_state() {
    let addr = start_data_test_server().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, _rx) = create_test_data_client(base_url_http, base_url_ws);

    client.connect().await.unwrap();
    assert!(client.is_connected());

    client.disconnect().await.unwrap();
    assert!(!client.is_connected());
}

#[rstest]
#[case::usd_m(
    BinanceProductType::UsdM,
    "BTCUSDT-PERP.BINANCE",
    "/fapi/v1/openInterest?symbol=BTCUSDT",
    dec!(12345.678),
    1_700_000_000_000,
)]
#[case::coin_m(
    BinanceProductType::CoinM,
    "BTCUSD_PERP.BINANCE",
    "/dapi/v1/openInterest?symbol=BTCUSD_PERP",
    dec!(987.654),
    1_700_000_005_000,
)]
#[tokio::test]
async fn test_request_open_interest_current_preserves_metadata_and_symbol_routing(
    #[case] product: BinanceProductType,
    #[case] instrument: &str,
    #[case] path: &str,
    #[case] open_interest: Decimal,
    #[case] event_ms: u64,
) {
    let mut peer = FuturesRequestPeer::start_open_interest(product).await;
    let clock = get_atomic_clock_realtime();
    let instrument_id = InstrumentId::from(instrument);
    let request = open_interest_request(open_interest_data_type_for_instrument(instrument_id));
    let before = clock.get_time_ns();

    peer.client.request_data(request.clone()).unwrap();
    let (uri, reply) = peer.receive_request().await;
    assert_eq!(uri.path_and_query().unwrap(), path);

    let wire = if product == BinanceProductType::UsdM {
        handle_open_interest().await
    } else {
        handle_open_interest_coinm().await
    };

    reply.send(wire).unwrap();

    let event = peer.receive_event().await;

    let DataEvent::Response(DataResponse::Data(response)) = event else {
        panic!("Expected current open interest snapshot, received {event:?}");
    };

    let custom = assert_open_interest_response(&response, &request);
    let snapshot = custom
        .data
        .as_any()
        .downcast_ref::<BinanceFuturesOpenInterest>()
        .unwrap();

    let expected = BinanceFuturesOpenInterest::new(
        instrument_id,
        open_interest,
        UnixNanos::from_millis(event_ms),
        response.ts_init,
    );

    assert_eq!(*snapshot, expected);
    assert!((before..=clock.get_time_ns()).contains(&response.ts_init));

    peer.finish().await;
}

#[rstest]
#[case::usd_m(
    BinanceProductType::UsdM,
    "BTCUSDT-PERP.BINANCE",
    "symbol=BTCUSDT",
    OPEN_INTEREST_HISTORY_USD_M
)]
#[case::coin_m(
    BinanceProductType::CoinM,
    "BTCUSD_PERP.BINANCE",
    "pair=BTCUSD&contractType=PERPETUAL",
    OPEN_INTEREST_HISTORY_COIN_M
)]
#[tokio::test]
async fn test_request_open_interest_history_preserves_batch_and_product_routing(
    #[case] product: BinanceProductType,
    #[case] instrument: &str,
    #[case] routing: &str,
    #[case] points: [BinanceFuturesOpenInterestHistPoint; 2],
) {
    let mut peer = FuturesRequestPeer::start_open_interest(product).await;
    let clock = get_atomic_clock_realtime();
    let instrument_id = InstrumentId::from(instrument);
    let request = open_interest_request(open_interest_hist_data_type_for_instrument(
        instrument_id,
        "5m",
    ));
    let before = clock.get_time_ns();

    peer.client.request_data(request.clone()).unwrap();
    let (uri, reply) = peer.receive_request().await;
    assert_eq!(uri.path(), "/futures/data/openInterestHist");
    let query = uri.query().unwrap().to_string();
    let expected_query =
        format!("{routing}&period=5m&startTime=1699999700000&endTime=1700001000000&limit=2");
    let query_fields: HashMap<String, String> = serde_urlencoded::from_str(&query).unwrap();
    let expected_fields: HashMap<String, String> =
        serde_urlencoded::from_str(&expected_query).unwrap();
    assert_eq!(query_fields, expected_fields);
    reply
        .send(handle_open_interest_hist(RawQuery(Some(query))).await)
        .unwrap();

    let event = peer.receive_event().await;

    let DataEvent::Response(DataResponse::Data(response)) = event else {
        panic!("Expected open interest history batch, received {event:?}");
    };

    let batch = assert_open_interest_history(&response, &request);

    assert_eq!(batch.instrument_id, instrument_id);
    assert_eq!(batch.period, "5m");
    assert_eq!(batch.points, points);
    assert_eq!(batch.ts_event, points[1].ts_event);
    assert!((before..=clock.get_time_ns()).contains(&response.ts_init));

    peer.finish().await;
}

#[rstest]
#[tokio::test]
async fn test_request_open_interest_hist_coinm_delivery_uses_exchange_contract_type() {
    let addr = start_data_test_server().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");
    let (mut client, mut rx) = create_test_data_client_for_product_type(
        base_url_http,
        base_url_ws,
        BinanceProductType::CoinM,
    );
    let instrument_id = InstrumentId::from("BTCUSD_260925.BINANCE");
    let data_type = open_interest_hist_data_type_for_instrument(instrument_id, "5m");

    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    client
        .request_data(RequestCustomData::new(
            *BINANCE_CLIENT_ID,
            data_type.clone(),
            None,
            None,
            Some(NonZeroUsize::new(1).unwrap()),
            UUID4::new(),
            UnixNanos::default(),
            None,
        ))
        .unwrap();

    wait_until_async(
        || {
            let found = rx.try_recv().is_ok_and(|event| {
                let DataEvent::Response(DataResponse::Data(resp)) = event else {
                    return false;
                };
                let Some(custom) = resp.data.as_ref().downcast_ref::<CustomData>() else {
                    return false;
                };

                custom
                    .data
                    .as_any()
                    .downcast_ref::<BinanceFuturesOpenInterestHist>()
                    .is_some_and(|payload| {
                        payload.instrument_id == instrument_id
                            && payload.points.len() == 1
                            && payload.points[0].sum_open_interest == Decimal::from(300)
                            && custom.data_type == data_type
                    })
            });
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;
}

#[rstest]
#[tokio::test]
async fn test_request_open_interest_requires_instrument_id_metadata() {
    let addr = start_data_test_server().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (client, _rx) = create_test_data_client(base_url_http, base_url_ws);
    let data_type = DataType::new("BinanceFuturesOpenInterest", None, None);

    let result = client.request_data(RequestCustomData::new(
        *BINANCE_CLIENT_ID,
        data_type,
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
    ));

    assert!(result.is_err());
}

#[rstest]
#[case(BinanceProductType::UsdM, "BTCUSDT-PERP.BINANCE")]
#[case(BinanceProductType::CoinM, "BTCUSD_PERP.BINANCE")]
#[tokio::test]
async fn test_request_open_interest_refuses_unsupported_type_and_oversized_history(
    #[case] product: BinanceProductType,
    #[case] instrument: &str,
) {
    let mut peer = FuturesRequestPeer::start_open_interest(product).await;
    let data_type = DataType::new("UnsupportedBinanceCustomData", None, None);
    let error = peer
        .client
        .request_data(open_interest_request(data_type))
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Unsupported Binance Futures custom data request: UnsupportedBinanceCustomData"
    );

    let data_type =
        open_interest_hist_data_type_for_instrument(InstrumentId::from(instrument), "5m");
    let limits = std::iter::once(501).chain(usize::try_from(u64::from(u32::MAX) + 2));
    for limit in limits {
        let mut request = open_interest_request(data_type.clone());
        request.limit = NonZeroUsize::new(limit);
        let error = peer.client.request_data(request).unwrap_err();
        assert_eq!(
            error.to_string(),
            "Binance Futures historical open interest limit must not exceed 500",
        );
    }

    peer.finish().await;
}

#[rstest]
#[tokio::test]
async fn test_request_open_interest_history_empty_batch_and_metadata() {
    let mut peer = FuturesRequestPeer::start_open_interest(BinanceProductType::UsdM).await;
    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let data_type = open_interest_hist_data_type_for_instrument(instrument_id, "5m");
    let mut request = open_interest_request(data_type);
    request.limit = NonZeroUsize::new(500);

    peer.client.request_data(request.clone()).unwrap();
    let (uri, reply) = peer.receive_request().await;
    let query: HashMap<String, String> = serde_urlencoded::from_str(uri.query().unwrap()).unwrap();
    assert_eq!(uri.path(), "/futures/data/openInterestHist");
    assert_eq!(
        query,
        HashMap::from([
            ("symbol".to_string(), "BTCUSDT".to_string()),
            ("period".to_string(), "5m".to_string()),
            ("startTime".to_string(), "1699999700000".to_string()),
            ("endTime".to_string(), "1700001000000".to_string()),
            ("limit".to_string(), "500".to_string()),
        ])
    );
    reply.send(json_response(&json!([]))).unwrap();

    let event = peer.receive_event().await;

    let DataEvent::Response(DataResponse::Data(response)) = event else {
        panic!("Expected empty open interest history batch, received {event:?}");
    };

    let batch = assert_open_interest_history(&response, &request);
    assert_eq!(batch.instrument_id, instrument_id);
    assert_eq!(batch.period, "5m");
    assert!(batch.points.is_empty());
    assert_eq!(batch.ts_event, response.ts_init);

    peer.finish().await;
}

#[rstest]
#[case::current(false, "failed to request current Binance Futures open interest")]
#[case::history(true, "failed to request Binance Futures open interest history")]
#[tokio::test]
async fn test_request_open_interest_completes_http_failure(
    #[case] historical: bool,
    #[case] reason: &str,
) {
    let mut peer = FuturesRequestPeer::start_open_interest(BinanceProductType::UsdM).await;
    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let data_type = if historical {
        open_interest_hist_data_type_for_instrument(instrument_id, "5m")
    } else {
        open_interest_data_type_for_instrument(instrument_id)
    };

    let request = open_interest_request(data_type);
    let request_id = request.request_id;

    peer.client.request_data(request).unwrap();
    let (_, reply) = peer.receive_request().await;
    let response = (
        StatusCode::BAD_REQUEST,
        [("content-type", "application/json")],
        json!({"code": -1121, "msg": "Invalid symbol."}).to_string(),
    )
        .into_response();
    reply.send(response).unwrap();

    let failure = peer.receive_failure(request_id).await;
    assert_eq!(
        failure.reason,
        format!("{reason} for {instrument_id}: Binance error -1121 (HTTP 400): Invalid symbol.")
    );
    assert!(failure.response.is_none());

    peer.finish().await;
}

#[rstest]
#[case::current_decimal(false, "openInterest", json!("invalid-decimal"), "invalid Binance open interest `open_interest`")]
#[case::current_time(false, "time", json!(-1), "Futures open interest time")]
#[case::history_decimal(true, "sumOpenInterestValue", json!("invalid-decimal"), "invalid Binance open interest `sum_open_interest_value`")]
#[case::history_time(true, "timestamp", json!(-1), "Futures historical open interest timestamp")]
#[case::history_json(true, "sumOpenInterest", json!(null), "failed to decode Binance Futures open interest history row")]
#[tokio::test]
async fn test_request_open_interest_completes_conversion_failure(
    #[case] historical: bool,
    #[case] field: &str,
    #[case] value: Value,
    #[case] reason: &str,
) {
    let mut peer = FuturesRequestPeer::start_open_interest(BinanceProductType::UsdM).await;
    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let data_type = if historical {
        open_interest_hist_data_type_for_instrument(instrument_id, "5m")
    } else {
        open_interest_data_type_for_instrument(instrument_id)
    };

    let request = open_interest_request(data_type);
    let request_id = request.request_id;

    peer.client.request_data(request).unwrap();
    let (uri, reply) = peer.receive_request().await;
    let mut record: Value = if historical {
        open_interest_history_payload(uri).await.remove(0)
    } else {
        let body = to_bytes(handle_open_interest().await.into_body(), 4096)
            .await
            .unwrap();
        serde_json::from_slice(&body).unwrap()
    };

    record[field] = value;

    let payload = if historical { json!([record]) } else { record };
    reply.send(json_response(&payload)).unwrap();

    let failure = peer.receive_failure(request_id).await;
    assert!(failure.reason.contains(reason), "{}", failure.reason);
    assert!(failure.response.is_none());

    peer.finish().await;
}

#[rstest]
#[case::usd_m_decimal(
    BinanceProductType::UsdM, "BTCUSDT-PERP.BINANCE", 1, "sumOpenInterest", Some(json!("invalid-decimal")),
    "invalid Binance open interest `sum_open_interest`", OPEN_INTEREST_HISTORY_USD_M,
)]
#[case::usd_m_json(
    BinanceProductType::UsdM, "BTCUSDT-PERP.BINANCE", 1, "sumOpenInterest", Some(json!(null)),
    "invalid type: null", OPEN_INTEREST_HISTORY_USD_M,
)]
#[case::coin_m_first_row_json(
    BinanceProductType::CoinM,
    "BTCUSD_PERP.BINANCE",
    0,
    "timestamp",
    None,
    "missing field `timestamp`",
    OPEN_INTEREST_HISTORY_COIN_M
)]
#[tokio::test]
async fn test_request_open_interest_history_failure_includes_all_usable_points(
    #[case] product: BinanceProductType,
    #[case] instrument: &str,
    #[case] index: usize,
    #[case] field: &str,
    #[case] value: Option<Value>,
    #[case] reason: &str,
    #[case] points: [BinanceFuturesOpenInterestHistPoint; 2],
) {
    let mut peer = FuturesRequestPeer::start_open_interest(product).await;
    let instrument_id = InstrumentId::from(instrument);
    let data_type = open_interest_hist_data_type_for_instrument(instrument_id, "5m");
    let mut request = open_interest_request(data_type);
    request.limit = NonZeroUsize::new(3);

    peer.client.request_data(request.clone()).unwrap();
    let (uri, reply) = peer.receive_request().await;
    let mut rows = open_interest_history_payload(uri).await;
    let mut malformed = rows[0].as_object().unwrap().clone();
    if let Some(value) = value {
        malformed.insert(field.to_string(), value).unwrap();
    } else {
        malformed.remove(field).unwrap();
    }

    rows.insert(index, Value::Object(malformed));
    reply.send(json_response(&json!(rows))).unwrap();

    let failure = peer.receive_failure(request.request_id).await;
    assert!(failure.reason.contains(reason), "{}", failure.reason);

    let Some(DataResponse::Data(response)) = failure.response else {
        panic!("Expected usable open interest rows in the request failure");
    };

    let batch = assert_open_interest_history(&response, &request);
    assert_eq!(batch.instrument_id, instrument_id);
    assert_eq!(batch.period, "5m");
    assert_eq!(batch.points, points);
    assert_eq!(batch.ts_event, points[1].ts_event);

    peer.finish().await;
}

#[rstest]
#[tokio::test]
async fn test_request_open_interest_history_completes_malformed_body_failure() {
    let mut peer = FuturesRequestPeer::start_open_interest(BinanceProductType::UsdM).await;
    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let request = open_interest_request(open_interest_hist_data_type_for_instrument(
        instrument_id,
        "5m",
    ));
    let request_id = request.request_id;

    peer.client.request_data(request).unwrap();
    let (_, reply) = peer.receive_request().await;
    let response = (StatusCode::OK, [("content-type", "application/json")], "[{").into_response();
    reply.send(response).unwrap();

    let failure = peer.receive_failure(request_id).await;
    assert!(
        failure.reason.starts_with(
            "failed to request Binance Futures open interest history for BTCUSDT-PERP.BINANCE: JSON error:"
        ),
        "{}",
        failure.reason
    );
    assert!(failure.response.is_none());

    peer.finish().await;
}

#[rstest]
#[tokio::test]
async fn test_request_open_interest_history_completes_missing_coin_m_definition_failure() {
    let mut peer = FuturesRequestPeer::start_open_interest(BinanceProductType::CoinM).await;
    let instrument_id = InstrumentId::from("BTCUSD_260925.BINANCE");
    let data_type = open_interest_hist_data_type_for_instrument(instrument_id, "5m");
    let request = open_interest_request(data_type);
    let request_id = request.request_id;

    peer.client.request_data(request).unwrap();

    let failure = peer.receive_failure(request_id).await;
    assert_eq!(
        failure.reason,
        format!(
            "missing COIN-M definition for {instrument_id}: instrument not found in cache: {instrument_id}"
        )
    );
    assert!(failure.response.is_none());

    peer.finish().await;
}

#[rstest]
#[tokio::test]
async fn test_request_open_interest_shutdown_completes_current_and_history_once() {
    let mut peer = FuturesRequestPeer::start_open_interest(BinanceProductType::UsdM).await;
    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let current = open_interest_request(open_interest_data_type_for_instrument(instrument_id));
    let history = open_interest_request(open_interest_hist_data_type_for_instrument(
        instrument_id,
        "5m",
    ));

    peer.client.request_data(current.clone()).unwrap();
    let (current_uri, current_reply) = peer.receive_request().await;
    peer.client.request_data(history.clone()).unwrap();
    let (history_uri, history_reply) = peer.receive_request().await;
    peer.client.stop().unwrap();

    let refused = open_interest_request(current.data_type.clone());
    let error = peer.client.request_data(refused).unwrap_err();
    assert_eq!(error.to_string(), "task group admission is closed");

    let mut failures = AHashSet::new();

    for _ in 0..2 {
        let event = peer.receive_event().await;

        let DataEvent::RequestFailed(failure) = event else {
            panic!("Expected terminal open interest cancellation, received {event:?}");
        };

        assert_eq!(failure.reason, "Binance open interest request cancelled");
        assert!(failure.response.is_none());
        assert!(failures.insert(failure.request_id));
    }

    assert_eq!(
        failures,
        AHashSet::from([current.request_id, history.request_id])
    );
    assert_eq!(
        current_uri.path_and_query().unwrap(),
        "/fapi/v1/openInterest?symbol=BTCUSDT"
    );
    assert_eq!(history_uri.path(), "/futures/data/openInterestHist");

    peer.finish().await;
    drop((current_reply, history_reply));
}

fn open_interest_request(data_type: DataType) -> RequestCustomData {
    RequestCustomData::new(
        ClientId::from("OPEN-INTEREST-PEER"),
        data_type,
        Some(Timestamp::from_millisecond(1_699_999_700_000).unwrap()),
        Some(Timestamp::from_millisecond(1_700_001_000_000).unwrap()),
        NonZeroUsize::new(2),
        UUID4::new(),
        UnixNanos::from(1),
        Some(Params::new(
            [("purpose".into(), json!("completion"))].into(),
        )),
    )
}

async fn open_interest_history_payload(uri: Uri) -> Vec<Value> {
    let query = uri.query().map(str::to_owned);
    let response = handle_open_interest_hist(RawQuery(query)).await;
    let body = to_bytes(response.into_body(), 4096).await.unwrap();
    serde_json::from_slice(&body).unwrap()
}

fn assert_open_interest_history<'a>(
    response: &'a CustomDataResponse,
    request: &RequestCustomData,
) -> &'a BinanceFuturesOpenInterestHist {
    let custom = assert_open_interest_response(response, request);
    let batch = custom
        .data
        .as_any()
        .downcast_ref::<BinanceFuturesOpenInterestHist>()
        .unwrap();
    assert_eq!(batch.ts_init, response.ts_init);
    batch
}

fn assert_open_interest_response<'a>(
    response: &'a CustomDataResponse,
    request: &RequestCustomData,
) -> &'a CustomData {
    let custom = response.data.downcast_ref::<CustomData>().unwrap();

    assert_eq!(response.correlation_id, request.request_id);
    assert_eq!(response.client_id, request.client_id);
    assert_eq!(response.venue, Some(*BINANCE_VENUE));
    assert_eq!(response.data_type, request.data_type);
    assert_eq!(response.data_type.metadata(), request.data_type.metadata());
    assert_eq!(
        response.start,
        Some(UnixNanos::from_millis(1_699_999_700_000))
    );
    assert_eq!(
        response.end,
        Some(UnixNanos::from_millis(1_700_001_000_000))
    );
    assert_eq!(response.params, request.params);
    assert_eq!(custom.data_type, request.data_type);
    assert_eq!(custom.data_type.metadata(), request.data_type.metadata());

    custom
}

type FuturesHttpRequest = (Uri, tokio::sync::oneshot::Sender<Response>);

struct FuturesRequestPeer {
    client: BinanceFuturesDataClient,
    events: tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    requests: tokio::sync::mpsc::UnboundedReceiver<FuturesHttpRequest>,
}

impl FuturesRequestPeer {
    async fn start_open_interest(product: BinanceProductType) -> Self {
        Self::start(
            product,
            &[
                "/fapi/v1/openInterest",
                "/dapi/v1/openInterest",
                "/futures/data/openInterestHist",
            ],
        )
        .await
    }

    async fn start_funding_rates(product: BinanceProductType) -> Self {
        Self::start(product, &["/fapi/v1/fundingRate", "/dapi/v1/fundingRate"]).await
    }

    async fn start(product: BinanceProductType, paths: &[&str]) -> Self {
        let (sender, requests) = tokio::sync::mpsc::unbounded_channel();

        let route = get(move |uri: Uri| {
            let sender = sender.clone();

            async move {
                let (reply, response) = tokio::sync::oneshot::channel();
                sender.send((uri, reply)).unwrap();
                response
                    .await
                    .unwrap_or_else(|_| StatusCode::SERVICE_UNAVAILABLE.into_response())
            }
        });

        let mut router = Router::new();
        for path in paths {
            router = router.route(path, route.clone());
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let (client, events) = create_test_data_client_for_product_type(
            format!("http://{addr}"),
            format!("ws://{addr}/ws"),
            product,
        );

        Self {
            client,
            events,
            requests,
        }
    }

    async fn receive_request(&mut self) -> FuturesHttpRequest {
        tokio::time::timeout(Duration::from_secs(5), self.requests.recv())
            .await
            .unwrap()
            .unwrap()
    }

    async fn receive_event(&mut self) -> DataEvent {
        tokio::time::timeout(Duration::from_secs(5), self.events.recv())
            .await
            .unwrap()
            .unwrap()
    }

    async fn receive_failure(&mut self, request_id: UUID4) -> DataRequestFailed {
        let event = self.receive_event().await;

        let DataEvent::RequestFailed(failure) = event else {
            panic!("Expected a request failure, received {event:?}");
        };

        assert_eq!(failure.request_id, request_id);
        failure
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
    }
}

const USD_M_FUNDING_HISTORY: FundingHistoryFixture = FundingHistoryFixture {
    product: BinanceProductType::UsdM,
    instrument_id: "BTCUSDT-PERP.BINANCE",
    path: "/fapi/v1/fundingRate",
    symbol: "BTCUSDT",
    start: 1_797_724_800_000,
    end: 1_798_329_600_000,
    payload: "funding_rate_usdm.json",
    rows: [
        (1_797_724_800_000, dec!(0.00010000)),
        (1_797_753_600_000, dec!(0.00010000)),
        (1_797_782_400_000, dec!(-0.00008893)),
        (1_797_811_200_000, dec!(0.00010000)),
        (1_797_840_000_000, dec!(0.00007205)),
    ],
};

const COIN_M_FUNDING_HISTORY: FundingHistoryFixture = FundingHistoryFixture {
    product: BinanceProductType::CoinM,
    instrument_id: "BTCUSD_PERP.BINANCE",
    path: "/dapi/v1/fundingRate",
    symbol: "BTCUSD_PERP",
    start: 1_781_568_000_000,
    end: 1_781_913_600_000,
    payload: "funding_rate_coinm.json",
    rows: [
        (1_781_596_800_000, dec!(-0.00017203)),
        (1_781_625_600_000, dec!(-0.00104930)),
        (1_781_654_400_001, dec!(0.00033053)),
        (1_781_683_200_001, dec!(0.00010000)),
        (1_781_712_000_000, dec!(0.00010000)),
    ],
};

#[derive(Debug)]
struct FundingHistoryFixture {
    product: BinanceProductType,
    instrument_id: &'static str,
    path: &'static str,
    symbol: &'static str,
    start: i64,
    end: i64,
    payload: &'static str,
    rows: [(u64, Decimal); 5],
}

#[rstest]
#[case::populated(true, Some(1000))]
#[case::empty(false, None)]
#[tokio::test]
async fn test_request_funding_rates_completes_success(
    #[values(USD_M_FUNDING_HISTORY, COIN_M_FUNDING_HISTORY)] fixture: FundingHistoryFixture,
    #[case] populated: bool,
    #[case] limit: Option<usize>,
) {
    let mut peer = FuturesRequestPeer::start_funding_rates(fixture.product).await;
    let mut request = fixture.request(limit);
    if !populated {
        request.client_id = None;
    }

    let ts_before = get_atomic_clock_realtime().get_time_ns();

    peer.client.request_funding_rates(request.clone()).unwrap();
    let (uri, reply) = peer.receive_request().await;
    fixture.assert_query(&uri, limit);

    let body = if populated {
        load_fixture(fixture.payload)
    } else {
        json!([])
    };

    reply.send(json_response(&body)).unwrap();

    let event = peer.receive_event().await;

    let DataEvent::Response(DataResponse::FundingRates(response)) = event else {
        panic!("Expected a funding rates response, received {event:?}");
    };

    let rows = if populated { &fixture.rows[..] } else { &[] };
    fixture.assert_response(&response, &request, ts_before, rows);

    peer.finish().await;
}

#[rstest]
#[case::http(false, false)]
#[case::conversion(true, false)]
#[case::partial(true, true)]
#[tokio::test]
async fn test_request_funding_rates_completes_failure(
    #[values(USD_M_FUNDING_HISTORY, COIN_M_FUNDING_HISTORY)] fixture: FundingHistoryFixture,
    #[case] conversion: bool,
    #[case] partial: bool,
) {
    let mut peer = FuturesRequestPeer::start_funding_rates(fixture.product).await;
    let request = fixture.request(Some(5));
    let ts_before = get_atomic_clock_realtime().get_time_ns();

    peer.client.request_funding_rates(request.clone()).unwrap();
    let (uri, reply) = peer.receive_request().await;
    fixture.assert_query(&uri, Some(5));
    let (response, reason, rows) = fixture.failure_response(conversion, partial);
    reply.send(response).unwrap();

    let failure = peer.receive_failure(request.request_id).await;
    assert_eq!(failure.reason, reason);

    if partial {
        let Some(DataResponse::FundingRates(response)) = failure.response else {
            panic!("Expected usable funding rates in the partial response");
        };

        fixture.assert_response(&response, &request, ts_before, &rows);
    } else {
        assert!(failure.response.is_none());
    }

    peer.finish().await;
}

#[rstest]
#[case::row(true)]
#[case::payload(false)]
#[tokio::test]
async fn test_request_funding_rates_completes_decode_failure(
    #[values(USD_M_FUNDING_HISTORY, COIN_M_FUNDING_HISTORY)] fixture: FundingHistoryFixture,
    #[case] partial: bool,
) {
    let mut peer = FuturesRequestPeer::start_funding_rates(fixture.product).await;
    let request = fixture.request(Some(5));
    let ts_before = get_atomic_clock_realtime().get_time_ns();

    peer.client.request_funding_rates(request.clone()).unwrap();

    let (uri, reply) = peer.receive_request().await;
    fixture.assert_query(&uri, Some(5));

    let payload = if partial {
        fixture.malformed_row_payload()
    } else {
        Value::Null
    };

    reply.send(json_response(&payload)).unwrap();

    let failure = peer.receive_failure(request.request_id).await;
    let context = format!(
        "failed to request Binance Futures funding rates for {}",
        fixture.instrument_id,
    );

    if partial {
        let Some(DataResponse::FundingRates(response)) = failure.response else {
            panic!("Expected usable funding rates in the partial response");
        };

        let rows = fixture.rows_without_malformed_row();
        fixture.assert_response(&response, &request, ts_before, &rows);
        assert_eq!(
            failure.reason,
            format!(
                "{context}: failed to decode Binance Futures funding rate row: invalid type: null, expected struct BinanceFundingRate at line 1 column 4"
            ),
        );
    } else {
        assert_eq!(
            failure.reason,
            format!(
                "{context}: JSON error: invalid type: null, expected a sequence at line 1 column 4"
            ),
        );
        assert!(failure.response.is_none());
    }

    peer.finish().await;
}

#[rstest]
#[tokio::test]
async fn test_request_funding_rates_completes_shutdown(
    #[values(USD_M_FUNDING_HISTORY, COIN_M_FUNDING_HISTORY)] fixture: FundingHistoryFixture,
) {
    let mut peer = FuturesRequestPeer::start_funding_rates(fixture.product).await;
    let request = fixture.request(Some(5));

    peer.client.request_funding_rates(request.clone()).unwrap();
    let (uri, reply) = peer.receive_request().await;
    fixture.assert_query(&uri, Some(5));
    peer.client.stop().unwrap();

    let failure = peer.receive_failure(request.request_id).await;
    assert_eq!(failure.reason, "Binance funding rate request cancelled");
    assert!(failure.response.is_none());

    let refused = fixture.request(Some(5));
    let error = peer.client.request_funding_rates(refused).unwrap_err();
    assert_eq!(error.to_string(), "task group admission is closed");

    peer.finish().await;
    drop(reply);
}

#[rstest]
#[case::above_max(1001)]
#[cfg_attr(target_pointer_width = "64", case::wide(4_294_967_297))]
#[tokio::test]
async fn test_request_funding_rates_refuses_oversized_limit(
    #[values(USD_M_FUNDING_HISTORY, COIN_M_FUNDING_HISTORY)] fixture: FundingHistoryFixture,
    #[case] limit: usize,
) {
    let mut peer = FuturesRequestPeer::start_funding_rates(fixture.product).await;
    let request = fixture.request(Some(limit));

    let error = peer.client.request_funding_rates(request).unwrap_err();
    assert_eq!(
        error.to_string(),
        format!("Binance Futures funding rate limit {limit} exceeds 1000")
    );

    peer.finish().await;
}

#[rstest]
#[case::populated(false)]
#[case::partial(true)]
#[tokio::test]
async fn test_request_funding_rates_http_result(#[case] partial: bool) {
    let fixture = USD_M_FUNDING_HISTORY;
    let mut peer = FuturesRequestPeer::start_funding_rates(fixture.product).await;
    let http = peer.client.http_client.clone();
    let request = fixture.request(Some(5));
    let instrument_id = InstrumentId::from(fixture.instrument_id);

    let task = tokio::spawn(async move {
        http.request_funding_rates(instrument_id, request.start, request.end, Some(5))
            .await
    });

    let (uri, reply) = peer.receive_request().await;
    fixture.assert_query(&uri, Some(5));

    let (body, reason) = if partial {
        let (body, reason, _) = fixture.failure_response(true, true);
        (body, Some(reason))
    } else {
        let body = load_fixture(fixture.payload);
        (json_response(&body), None)
    };

    reply.send(body).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();

    if let Some(reason) = reason {
        let error = result.unwrap_err();
        assert_eq!(
            format!("failed to request Binance Futures funding rates for {instrument_id}: {error}"),
            reason,
        );
    } else {
        let rates = result.unwrap();
        FundingHistoryFixture::assert_rows(instrument_id, &rates, &fixture.rows);
    }

    peer.finish().await;
}

#[rstest]
#[tokio::test]
async fn test_request_funding_rates_http_rejects_malformed_row() {
    let fixture = USD_M_FUNDING_HISTORY;
    let mut peer = FuturesRequestPeer::start_funding_rates(fixture.product).await;
    let http = peer.client.http_client.clone();
    let request = fixture.request(Some(5));
    let instrument_id = InstrumentId::from(fixture.instrument_id);

    let task = tokio::spawn(async move {
        http.request_funding_rates(instrument_id, request.start, request.end, Some(5))
            .await
    });

    let (uri, reply) = peer.receive_request().await;
    fixture.assert_query(&uri, Some(5));
    let payload = fixture.malformed_row_payload();
    let expected_error = serde_json::from_str::<Vec<BinanceFundingRate>>(&payload.to_string())
        .unwrap_err()
        .to_string();
    reply.send(json_response(&payload)).unwrap();

    let error = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<BinanceFuturesHttpError>(),
        Some(BinanceFuturesHttpError::JsonError(reason)) if *reason == expected_error
    ));

    peer.finish().await;
}

impl FundingHistoryFixture {
    const MALFORMED_ROW_INDEX: usize = 1;

    fn request(&self, limit: Option<usize>) -> RequestFundingRates {
        RequestFundingRates::new(
            InstrumentId::from(self.instrument_id),
            Some(Timestamp::from_millisecond(self.start).unwrap()),
            Some(Timestamp::from_millisecond(self.end).unwrap()),
            limit.and_then(NonZeroUsize::new),
            Some(ClientId::from("FUNDING-PEER")),
            UUID4::new(),
            UnixNanos::from(1),
            Some(Params::new([("purpose".into(), json!("funding"))].into())),
        )
    }

    fn failure_response(
        &self,
        conversion: bool,
        partial: bool,
    ) -> (Response, String, Vec<(u64, Decimal)>) {
        let context = format!(
            "failed to request Binance Futures funding rates for {}",
            self.instrument_id,
        );

        if !conversion {
            let response = (
                StatusCode::BAD_REQUEST,
                axum::Json(json!({"code": -1121, "msg": "Invalid symbol."})),
            )
                .into_response();

            return (
                response,
                format!("{context}: Binance error -1121 (HTTP 400): Invalid symbol."),
                Vec::new(),
            );
        }

        let mut payload = load_fixture(self.payload);
        let payload = payload.as_array_mut().unwrap();
        // Keep valid rows on both sides of the malformed row
        let invalid_row = Self::MALFORMED_ROW_INDEX;
        payload[invalid_row]["fundingRate"] = json!("not-a-rate");
        let (time, _) = self.rows[invalid_row];
        let parse_error = "not-a-rate".parse::<Decimal>().unwrap_err();
        let reason = format!("{context}: invalid Futures funding rate at {time}: {parse_error}");

        if partial {
            let rows = self.rows_without_malformed_row();
            (axum::Json(payload).into_response(), reason, rows)
        } else {
            let payload = [payload.swap_remove(invalid_row)];
            (axum::Json(payload).into_response(), reason, Vec::new())
        }
    }

    fn malformed_row_payload(&self) -> Value {
        let mut payload = load_fixture(self.payload);
        payload[Self::MALFORMED_ROW_INDEX] = Value::Null;
        payload
    }

    fn rows_without_malformed_row(&self) -> Vec<(u64, Decimal)> {
        let mut rows = self.rows.to_vec();
        rows.remove(Self::MALFORMED_ROW_INDEX);
        rows
    }

    fn assert_query(&self, uri: &Uri, limit: Option<usize>) {
        assert_eq!(uri.path(), self.path);
        let query: HashMap<String, String> =
            serde_urlencoded::from_str(uri.query().unwrap()).unwrap();
        let mut expected = HashMap::from([
            ("symbol".to_string(), self.symbol.to_string()),
            ("startTime".to_string(), self.start.to_string()),
            ("endTime".to_string(), self.end.to_string()),
        ]);

        if let Some(limit) = limit {
            expected.insert("limit".to_string(), limit.to_string());
        }

        assert_eq!(query, expected);
    }

    fn assert_response(
        &self,
        response: &FundingRatesResponse,
        request: &RequestFundingRates,
        ts_before: UnixNanos,
        expected: &[(u64, Decimal)],
    ) {
        let instrument_id = InstrumentId::from(self.instrument_id);
        assert_eq!(response.correlation_id, request.request_id);
        assert_eq!(
            response.client_id,
            request.client_id.unwrap_or(*BINANCE_CLIENT_ID)
        );
        assert_eq!(response.instrument_id, instrument_id);
        assert_eq!(
            response.start,
            Some(UnixNanos::from_millis(self.start as u64))
        );
        assert_eq!(response.end, Some(UnixNanos::from_millis(self.end as u64)));
        assert_eq!(response.params, request.params);
        assert!(
            (ts_before..=get_atomic_clock_realtime().get_time_ns()).contains(&response.ts_init)
        );
        Self::assert_rows(instrument_id, &response.data, expected);
    }

    fn assert_rows(
        instrument_id: InstrumentId,
        rows: &[FundingRateUpdate],
        expected: &[(u64, Decimal)],
    ) {
        assert_eq!(rows.len(), expected.len());

        for (row, &(time, rate)) in rows.iter().zip(expected) {
            let timestamp = UnixNanos::from_millis(time);
            assert_eq!(row.instrument_id, instrument_id);
            assert_eq!(row.rate, rate);
            assert_eq!(row.interval, None);
            assert_eq!(row.next_funding_ns, None);
            assert_eq!(row.ts_event, timestamp);
            assert_eq!(row.ts_init, timestamp);
        }
    }
}

#[rstest]
#[case::usdm(
    BinanceProductType::UsdM,
    "BTCUSDT_260925.BINANCE",
    "/fapi/v1/aggTrades",
    "BTCUSDT_260925",
    dec!(0.123),
    AggregateTradeBounds::Both
)]
#[case::coinm(
    BinanceProductType::CoinM,
    "BTCUSD_260925.BINANCE",
    "/dapi/v1/aggTrades",
    "BTCUSD_260925",
    dec!(2),
    AggregateTradeBounds::Both
)]
#[case::start_only(
    BinanceProductType::UsdM,
    "BTCUSDT_260925.BINANCE",
    "/fapi/v1/aggTrades",
    "BTCUSDT_260925",
    dec!(0.123),
    AggregateTradeBounds::Start
)]
#[case::end_only(
    BinanceProductType::CoinM,
    "BTCUSD_260925.BINANCE",
    "/dapi/v1/aggTrades",
    "BTCUSD_260925",
    dec!(2),
    AggregateTradeBounds::End
)]
#[tokio::test]
async fn test_request_bounded_aggregate_trades_routes_futures_product(
    #[case] product_type: BinanceProductType,
    #[case] instrument: &str,
    #[case] expected_path: &str,
    #[case] expected_symbol: &str,
    #[case] expected_size: Decimal,
    #[case] bounds: AggregateTradeBounds,
    #[values(10, 2_160)] lookback_mins: i64,
) {
    let state = DataTestServerState::default();
    let addr = start_data_test_server_with_state(state.clone()).await;
    let (mut client, mut rx) = create_test_data_client_for_product_type(
        format!("http://{addr}"),
        format!("ws://{addr}/ws"),
        product_type,
    );
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}
    let instrument_id = InstrumentId::from(instrument);
    let start = Timestamp::now() - SignedDuration::from_mins(lookback_mins);
    let end = start + SignedDuration::from_mins(5);
    let (request_start, request_end) = match bounds {
        AggregateTradeBounds::Start => (Some(start), None),
        AggregateTradeBounds::End => (None, Some(end)),
        AggregateTradeBounds::Both => (Some(start), Some(end)),
    };
    let expected_start = request_start.map(|value| value.as_millisecond().to_string());
    let expected_end = request_end.map(|value| value.as_millisecond().to_string());
    let expected_event_time = request_start
        .as_ref()
        .or(request_end.as_ref())
        .unwrap()
        .as_millisecond();

    client
        .request_trades(RequestTrades::new(
            instrument_id,
            request_start,
            request_end,
            Some(NonZeroUsize::new(456).unwrap()),
            Some(*BINANCE_CLIENT_ID),
            UUID4::new(),
            UnixNanos::default(),
            None,
        ))
        .unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timeout waiting for aggregate trades")
        .expect("data channel closed");
    let DataEvent::Response(DataResponse::Trades(response)) = event else {
        panic!("expected trades response");
    };
    let queries = state.market_queries.lock();
    let (path, query) = &queries[0];
    assert_eq!(path, expected_path);
    assert_eq!(
        query.get("symbol").map(String::as_str),
        Some(expected_symbol)
    );
    assert_eq!(
        query.get("startTime").map(String::as_str),
        expected_start.as_deref()
    );
    assert_eq!(
        query.get("endTime").map(String::as_str),
        expected_end.as_deref()
    );
    assert_eq!(query.get("limit").map(String::as_str), Some("456"));
    assert_eq!(response.instrument_ids, vec![instrument_id]);
    assert_eq!(response.data.len(), 1);
    assert_eq!(response.data[0].price.as_decimal(), dec!(50001.2));
    assert_eq!(response.data[0].size.as_decimal(), expected_size);
    assert_eq!(response.data[0].trade_id.to_string(), "101");
    assert_eq!(
        response.data[0].ts_event,
        UnixNanos::from_millis(expected_event_time as u64)
    );
    assert_eq!(response.data[0].ts_init, response.data[0].ts_event);
}

#[rstest]
#[case::usdm(
    BinanceProductType::UsdM,
    "BTCUSDT_260925.BINANCE-1-MINUTE-LAST-EXTERNAL",
    "/fapi/v1/klines",
    "BTCUSDT_260925"
)]
#[case::coinm(
    BinanceProductType::CoinM,
    "BTCUSD_260925.BINANCE-1-MINUTE-LAST-EXTERNAL",
    "/dapi/v1/klines",
    "BTCUSD_260925"
)]
#[tokio::test]
async fn test_request_historical_binance_bars_routes_futures_product(
    #[case] product_type: BinanceProductType,
    #[case] bar_type_raw: &str,
    #[case] expected_path: &str,
    #[case] expected_symbol: &str,
) {
    let state = DataTestServerState::default();
    let addr = start_data_test_server_with_state(state.clone()).await;
    let (mut client, mut rx) = create_test_data_client_for_product_type(
        format!("http://{addr}"),
        format!("ws://{addr}/ws"),
        product_type,
    );
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}
    let bar_type = BarType::from(bar_type_raw);
    let data_type = binance_bar_data_type(bar_type);
    let start = Timestamp::from_millisecond(1_700_000_000_000).unwrap();
    let end = Timestamp::from_millisecond(1_700_000_060_000).unwrap();
    let request_id = UUID4::new();

    client
        .request_data(RequestCustomData::new(
            *BINANCE_CLIENT_ID,
            data_type.clone(),
            Some(start),
            Some(end),
            Some(NonZeroUsize::new(321).unwrap()),
            request_id,
            UnixNanos::default(),
            None,
        ))
        .unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timeout waiting for BinanceBar history")
        .expect("data channel closed");
    let DataEvent::Response(DataResponse::Data(response)) = event else {
        panic!("expected custom data response");
    };
    let data = response
        .data
        .as_ref()
        .downcast_ref::<Vec<CustomData>>()
        .expect("expected BinanceBar custom data batch");
    let bars: Vec<&BinanceBar> = data
        .iter()
        .map(|custom| {
            custom
                .data
                .as_any()
                .downcast_ref::<BinanceBar>()
                .expect("expected BinanceBar payload")
        })
        .collect();
    let queries = state.market_queries.lock();
    let (path, query) = &queries[0];
    assert_eq!(path, expected_path);
    assert_eq!(
        query.get("symbol").map(String::as_str),
        Some(expected_symbol)
    );
    assert_eq!(query.get("interval").map(String::as_str), Some("1m"));
    assert_eq!(
        query.get("startTime").map(String::as_str),
        Some("1700000000000")
    );
    assert_eq!(
        query.get("endTime").map(String::as_str),
        Some("1700000060000")
    );
    assert_eq!(query.get("limit").map(String::as_str), Some("321"));
    assert_eq!(response.correlation_id, request_id);
    assert_eq!(response.data_type, data_type);
    assert_eq!(
        response.start,
        Some(UnixNanos::from_millis(1_700_000_000_000))
    );
    assert_eq!(
        response.end,
        Some(UnixNanos::from_millis(1_700_000_060_000))
    );
    assert_eq!(data.len(), 1);
    assert_eq!(data[0].data_type, binance_bar_item_data_type(bar_type));
    assert_eq!(bars[0].bar_type, bar_type);
    assert_eq!(bars[0].open.as_decimal(), dec!(50000));
    assert_eq!(bars[0].high.as_decimal(), dec!(50003));
    assert_eq!(bars[0].low.as_decimal(), dec!(49999));
    assert_eq!(bars[0].close.as_decimal(), dec!(50002));
    assert_eq!(bars[0].volume.as_decimal(), dec!(8));
    assert_eq!(bars[0].quote_volume, dec!(375007.50));
    assert_eq!(bars[0].count, 7);
    assert_eq!(bars[0].taker_buy_base_volume, dec!(3));
    assert_eq!(bars[0].taker_buy_quote_volume, dec!(162501.25));
    assert_eq!(bars[0].ts_event, UnixNanos::from_millis(1_700_000_059_999));
    assert_eq!(bars[0].ts_init, UnixNanos::from_millis(1_700_000_060_000));
}

#[rstest]
#[tokio::test]
async fn test_request_historical_binance_bars_empty_response_emits_empty_batch() {
    let state = DataTestServerState {
        empty_klines: true,
        ..Default::default()
    };
    let addr = start_data_test_server_with_state(state).await;
    let (mut client, mut rx) =
        create_test_data_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}
    let bar_type = BarType::from("BTCUSDT-PERP.BINANCE-1-MINUTE-LAST-EXTERNAL");
    let data_type = binance_bar_data_type(bar_type);
    let request_id = UUID4::new();

    client
        .request_data(RequestCustomData::new(
            *BINANCE_CLIENT_ID,
            data_type.clone(),
            None,
            None,
            None,
            request_id,
            UnixNanos::default(),
            None,
        ))
        .unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timeout waiting for BinanceBar history")
        .expect("data channel closed");
    let DataEvent::Response(DataResponse::Data(response)) = event else {
        panic!("expected custom data response");
    };
    let data = response
        .data
        .as_ref()
        .downcast_ref::<Vec<CustomData>>()
        .expect("expected BinanceBar custom data batch");
    assert!(data.is_empty());
    assert_eq!(response.correlation_id, request_id);
    assert_eq!(response.data_type, data_type);
    assert_eq!(response.start, None);
    assert_eq!(response.end, None);
}

#[rstest]
#[case(
    "BTCUSDT-PERP.BINANCE-1-MINUTE-BID-EXTERNAL",
    "historical BinanceBar requests require LAST price type"
)]
#[case(
    "BTCUSDT-PERP.BINANCE-1-TICK-LAST-EXTERNAL",
    "historical BinanceBar requests require time aggregation"
)]
fn test_request_historical_binance_bars_rejects_non_venue_bar_types(
    #[case] bar_type: &str,
    #[case] expected: &str,
) {
    let (client, _rx) = create_test_data_client(
        "http://127.0.0.1:1".to_string(),
        "ws://127.0.0.1:1/ws".to_string(),
    );
    let bar_type = BarType::from(bar_type);
    let request = RequestCustomData::new(
        *BINANCE_CLIENT_ID,
        binance_bar_data_type(bar_type),
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
    );

    let error = client.request_data(request).unwrap_err();

    assert_eq!(error.to_string(), expected);
}

#[rstest]
#[case(
    "BTCUSDT-PERP.BINANCE-1-MINUTE-LAST-INTERNAL",
    "Binance historical bars require EXTERNAL aggregation"
)]
#[case(
    "BTCUSDT-PERP.BINANCE-1-TICK-LAST-EXTERNAL",
    "Binance historical bars require time aggregation"
)]
fn test_request_bars_rejects_non_venue_bar_types(#[case] bar_type: &str, #[case] expected: &str) {
    let (client, _rx) = create_test_data_client(
        "http://127.0.0.1:1".to_string(),
        "ws://127.0.0.1:1/ws".to_string(),
    );
    let request = RequestBars::new(
        BarType::from(bar_type),
        None,
        None,
        None,
        Some(*BINANCE_CLIENT_ID),
        UUID4::new(),
        UnixNanos::default(),
        None,
    );

    let error = client.request_bars(request).unwrap_err();

    assert_eq!(error.to_string(), expected);
}

#[rstest]
#[tokio::test]
async fn test_subscribe_trades() {
    let addr = start_data_test_server().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, mut rx) = create_test_data_client(base_url_http, base_url_ws);

    client.connect().await.unwrap();

    // Drain instrument events from connect
    wait_until_async(
        || {
            let found = rx
                .try_recv()
                .is_ok_and(|e| matches!(e, DataEvent::Data(Data::Instrument(_))));
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let cmd = SubscribeTrades::new(
        instrument_id,
        Some(*BINANCE_CLIENT_ID),
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    client.subscribe_trades(cmd).unwrap();

    wait_until_async(
        || {
            let found = rx.try_recv().is_ok_and(|e| matches!(e, DataEvent::Data(_)));
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;
}

#[rstest]
#[case::aggregate(
    false,
    "btcusdt@aggTrade",
    "1",
    dec!(50000.00),
    dec!(0.001),
    AggressorSide::Buy,
    1_700_000_000_000
)]
#[case::raw(
    true,
    "btcusdt@trade",
    "8251028467",
    dec!(75047.30),
    dec!(0.201),
    AggressorSide::Sell,
    1_794_270_806_233
)]
#[tokio::test]
async fn test_trades_follow_raw_trades_config(
    #[case] use_usdm_raw_trades: bool,
    #[case] expected_stream: &str,
    #[case] expected_trade_id: &str,
    #[case] expected_price: Decimal,
    #[case] expected_size: Decimal,
    #[case] expected_aggressor_side: AggressorSide,
    #[case] expected_ts_event_ms: u64,
) {
    let state = DataTestServerState::default();
    let addr = start_data_test_server_with_state(state.clone()).await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");
    let (mut client, mut rx) = if use_usdm_raw_trades {
        create_test_data_client_with_raw_trades(base_url_http, base_url_ws)
    } else {
        create_test_data_client(base_url_http, base_url_ws)
    };
    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    client.connect().await.unwrap();

    client
        .subscribe_trades(SubscribeTrades::new(
            instrument_id,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();

    // The mock raw stream sends a zero-quantity NA message ahead of the trade
    let Data::Trade(trade) = recv_data(&mut rx, Duration::from_secs(5))
        .await
        .expect("expected trade")
    else {
        panic!("expected trade");
    };

    client
        .unsubscribe_trades(&UnsubscribeTrades::new(
            instrument_id,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();
    wait_until_async(
        || {
            let found = !state.unsubscriptions.lock().is_empty();
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    assert_eq!(trade.instrument_id, instrument_id);
    assert_eq!(trade.price.as_decimal(), expected_price);
    assert_eq!(trade.size.as_decimal(), expected_size);
    assert_eq!(trade.aggressor_side, expected_aggressor_side);
    assert_eq!(trade.trade_id, TradeId::new(expected_trade_id));
    assert_eq!(trade.ts_event, UnixNanos::from_millis(expected_ts_event_ms));
    assert_eq!(
        *state.subscriptions.lock(),
        vec![vec![expected_stream.to_string()]]
    );
    assert_eq!(
        *state.unsubscriptions.lock(),
        vec![vec![expected_stream.to_string()]]
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_raw_trades_resubscribe_on_public_reconnect() {
    let state = DataTestServerState::default();
    let addr = start_data_test_server_with_state(state.clone()).await;
    let registry = SocketReconnectRegistry::default();
    let (mut client, _rx) = registry.scope(|| {
        create_test_data_client_with_raw_trades(format!("http://{addr}"), format!("ws://{addr}/ws"))
    });
    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let trade_stream = "btcusdt@trade";
    let mark_price_stream = "btcusdt@markPrice@1s";
    client.connect().await.unwrap();

    client
        .subscribe_trades(SubscribeTrades::new(
            instrument_id,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();
    client
        .subscribe_mark_prices(SubscribeMarkPrices::new(
            instrument_id,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();
    wait_until_async(
        || {
            let found = recorded_stream_count(&state.subscriptions, trade_stream) == 1
                && recorded_stream_count(&state.subscriptions, mark_price_stream) == 1;
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    // A connection replays its streams in one request, so the market connection
    // would restore the raw trade stream together with the mark price stream.
    let market_handle = registry
        .handle(
            *BINANCE_CLIENT_ID,
            ustr::Ustr::from("binance-futures-market-streams"),
        )
        .unwrap();
    assert_eq!(
        market_handle.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted
    );
    wait_until_async(
        || {
            let found = recorded_stream_count(&state.subscriptions, mark_price_stream) == 2;
            async move { found }
        },
        Duration::from_secs(10),
    )
    .await;
    assert_eq!(recorded_stream_count(&state.subscriptions, trade_stream), 1);

    let public_handle = registry
        .handle(
            *BINANCE_CLIENT_ID,
            ustr::Ustr::from("binance-futures-public-streams"),
        )
        .unwrap();
    assert_eq!(
        public_handle.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted
    );
    wait_until_async(
        || {
            let found = recorded_stream_count(&state.subscriptions, trade_stream) == 2;
            async move { found }
        },
        Duration::from_secs(10),
    )
    .await;

    assert_eq!(
        recorded_stream_count(&state.subscriptions, mark_price_stream),
        2
    );
    assert!(!recorded_streams_include(
        &state.subscriptions,
        "btcusdt@aggTrade"
    ));
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_subscribe_quotes() {
    let addr = start_data_test_server().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, mut rx) = create_test_data_client(base_url_http, base_url_ws);

    client.connect().await.unwrap();

    // Drain instrument events from connect
    wait_until_async(
        || {
            let found = rx
                .try_recv()
                .is_ok_and(|e| matches!(e, DataEvent::Data(Data::Instrument(_))));
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let cmd = SubscribeQuotes::new(
        instrument_id,
        Some(*BINANCE_CLIENT_ID),
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    client.subscribe_quotes(cmd).unwrap();

    wait_until_async(
        || {
            let found = rx.try_recv().is_ok_and(|e| matches!(e, DataEvent::Data(_)));
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;
}

#[rstest]
#[tokio::test]
async fn test_subscribe_l1_mbp_uses_book_ticker_and_rejects_invalid_depth() {
    let state = DataTestServerState::default();
    let addr = start_data_test_server_with_state(state.clone()).await;
    let (mut client, mut rx) =
        create_test_data_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}
    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");

    client
        .subscribe_book_deltas(SubscribeBookDeltas::new(
            instrument_id,
            BookType::L1_MBP,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            Some(NonZeroUsize::new(1).unwrap()),
            false,
            None,
            None,
        ))
        .unwrap();

    let data = recv_data(&mut rx, Duration::from_secs(5))
        .await
        .expect("expected top-of-book quote");
    let Data::Quote(quote) = data else {
        panic!("expected top-of-book quote");
    };
    assert!(recorded_streams_include(
        &state.subscriptions,
        "btcusdt@bookTicker"
    ));
    assert_eq!(quote.instrument_id, instrument_id);
    assert_eq!(quote.bid_price.as_decimal(), dec!(50000.00));
    assert_eq!(quote.bid_size.as_decimal(), dec!(1.000));
    assert_eq!(quote.ask_price.as_decimal(), dec!(50001.00));
    assert_eq!(quote.ask_size.as_decimal(), dec!(0.500));

    let data = recv_data(&mut rx, Duration::from_secs(5))
        .await
        .expect("expected L1 deltas");
    let Data::BookDeltas(deltas) = data else {
        panic!("expected L1 deltas");
    };
    assert_eq!(*deltas, expected_l1_deltas(quote, 12345));

    let invalid = client.subscribe_book_deltas(SubscribeBookDeltas::new(
        InstrumentId::from("ETHUSDT-PERP.BINANCE"),
        BookType::L1_MBP,
        Some(*BINANCE_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        Some(NonZeroUsize::new(2).unwrap()),
        false,
        None,
        None,
    ));
    assert_eq!(
        invalid.unwrap_err().to_string(),
        "Binance Futures L1_MBP supports depth 1 only"
    );

    let conflict = client.subscribe_book_deltas(SubscribeBookDeltas::new(
        instrument_id,
        BookType::L2_MBP,
        Some(*BINANCE_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        Some(NonZeroUsize::new(5).unwrap()),
        false,
        None,
        None,
    ));
    assert_eq!(
        conflict.unwrap_err().to_string(),
        "cannot subscribe L1_MBP and L2_MBP for the same Binance Futures instrument"
    );
}

#[rstest]
#[tokio::test]
async fn test_top_of_book_reference_count_shares_quote_and_l1_stream() {
    let state = DataTestServerState::default();
    let addr = start_data_test_server_with_state(state.clone()).await;
    let (mut client, mut rx) =
        create_test_data_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}
    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");

    client
        .subscribe_quotes(SubscribeQuotes::new(
            instrument_id,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();
    client
        .subscribe_book_deltas(SubscribeBookDeltas::new(
            instrument_id,
            BookType::L1_MBP,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            false,
            None,
            None,
        ))
        .unwrap();

    wait_until_async(
        || {
            let count = state
                .subscriptions
                .lock()
                .iter()
                .flatten()
                .filter(|stream| stream.as_str() == "btcusdt@bookTicker")
                .count();
            async move { count == 1 }
        },
        Duration::from_secs(5),
    )
    .await;

    client
        .unsubscribe_quotes(&UnsubscribeQuotes::new(
            instrument_id,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!recorded_streams_include(
        &state.unsubscriptions,
        "btcusdt@bookTicker"
    ));

    client
        .unsubscribe_book_deltas(&UnsubscribeBookDeltas::new(
            instrument_id,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();
    wait_until_async(
        || {
            let found = recorded_streams_include(&state.unsubscriptions, "btcusdt@bookTicker");
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;
}

#[rstest]
#[tokio::test]
async fn test_subscribe_bars_emits_core_and_binance_bars() {
    let state = DataTestServerState::default();
    let addr = start_data_test_server_with_state(state.clone()).await;
    let (mut client, mut rx) =
        create_test_data_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}
    let bar_type = BarType::from("BTCUSDT-PERP.BINANCE-1-MINUTE-LAST-EXTERNAL");

    client
        .subscribe_bars(SubscribeBars::new(
            bar_type,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();

    let core = recv_data(&mut rx, Duration::from_secs(5))
        .await
        .expect("expected core bar");
    let custom = recv_data(&mut rx, Duration::from_secs(5))
        .await
        .expect("expected BinanceBar custom data");
    let Data::Bar(core) = core else {
        panic!("expected core bar");
    };
    let Data::Custom(custom) = custom else {
        panic!("expected BinanceBar custom data");
    };
    let payload = custom
        .data
        .as_any()
        .downcast_ref::<BinanceBar>()
        .expect("expected BinanceBar payload");

    assert!(recorded_streams_include(
        &state.subscriptions,
        "btcusdt@kline_1m"
    ));
    assert_eq!(core.bar_type, bar_type);
    assert_eq!(core.open.as_decimal(), dec!(50000.00));
    assert_eq!(core.high.as_decimal(), dec!(50003.00));
    assert_eq!(core.low.as_decimal(), dec!(49999.00));
    assert_eq!(core.close.as_decimal(), dec!(50002.00));
    assert_eq!(core.volume.as_decimal(), dec!(7.500));
    assert_eq!(payload.bar_type, bar_type);
    assert_eq!(payload.open, core.open);
    assert_eq!(payload.high, core.high);
    assert_eq!(payload.low, core.low);
    assert_eq!(payload.close, core.close);
    assert_eq!(payload.volume, core.volume);
    assert_eq!(payload.quote_volume, dec!(375007.50));
    assert_eq!(payload.count, 7);
    assert_eq!(payload.taker_buy_base_volume, dec!(3.250));
    assert_eq!(payload.taker_buy_quote_volume, dec!(162501.25));
    assert_eq!(payload.ts_event, core.ts_event);
    assert_eq!(payload.ts_init, core.ts_init);

    let second_error = client
        .subscribe_bars(SubscribeBars::new(
            BarType::from("BTCUSDT-PERP.BINANCE-1-SECOND-LAST-EXTERNAL"),
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap_err();
    assert_eq!(
        second_error.to_string(),
        "Binance Futures does not support second-level kline intervals"
    );
}

#[rstest]
#[case::invalid(6)]
#[cfg_attr(target_pointer_width = "64", case::oversized(4_294_967_346))]
#[tokio::test]
async fn test_invalid_book_delta_depth_is_refused_before_a_valid_subscription(
    #[case] depth: usize,
) {
    let state = DataTestServerState::default();
    let addr = start_data_test_server_with_state(state.clone()).await;
    let (mut client, mut rx) =
        create_test_data_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");

    let subscribe = |depth| {
        SubscribeBookDeltas::new(
            instrument_id,
            BookType::L2_MBP,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            NonZeroUsize::new(depth),
            false,
            None,
            None,
        )
    };

    let error = client
        .subscribe_book_deltas(subscribe(depth))
        .unwrap_err()
        .downcast::<SubscriptionError>()
        .unwrap();
    client.subscribe_book_deltas(subscribe(5)).unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("Timed out waiting for partial book deltas")
        .expect("Data channel closed");

    let DataEvent::Data(Data::BookDeltas(deltas)) = event else {
        panic!("Expected partial book deltas");
    };

    client.disconnect().await.unwrap();

    assert_eq!(
        error.to_string(),
        format!(
            "Invalid depth {depth} for Binance Futures order book. Valid values: [5, 10, 20, 50, 100, 500, 1000]"
        )
    );
    assert!(error.instrument_ids_accepted.is_empty());
    assert!(error.bar_types_accepted.is_empty());
    assert_eq!(*state.subscriptions.lock(), [vec!["btcusdt@depth5@100ms"]]);
    assert_eq!(state.depth_requests.load(Ordering::Relaxed), 0);
    assert_eq!(deltas.instrument_id, instrument_id);
    assert_eq!(deltas.sequence, 1_027_025);
    assert_eq!(deltas.deltas.len(), 11);
    assert_eq!(deltas.deltas[0].action, BookAction::Clear);
    assert!(matches!(
        rx.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
}

#[rstest]
#[case::five(5)]
#[case::ten(10)]
#[case::twenty(20)]
#[tokio::test]
async fn test_subscribe_partial_book_deltas(#[case] depth: usize) {
    let state = DataTestServerState {
        depth_update_repetitions: 2,
        ..Default::default()
    };
    let addr = start_data_test_server_with_state(state.clone()).await;
    let registry = SocketReconnectRegistry::default();
    let (mut client, mut rx) = registry
        .scope(|| create_test_data_client(format!("http://{addr}"), format!("ws://{addr}/ws")));
    client.connect().await.unwrap();
    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let cmd = SubscribeBookDeltas::new(
        instrument_id,
        BookType::L2_MBP,
        Some(*BINANCE_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        NonZeroUsize::new(depth),
        false,
        None,
        None,
    );
    client.subscribe_book_deltas(cmd).unwrap();
    let error = client
        .subscribe_book_deltas(SubscribeBookDeltas::new(
            instrument_id,
            BookType::L2_MBP,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            NonZeroUsize::new(50),
            false,
            None,
            None,
        ))
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Binance Futures book depth cannot change while subscribed"
    );
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);
    let stream = format!("btcusdt@depth{depth}@100ms");

    for reconnect in [false, true] {
        if reconnect {
            let handle = registry
                .handle(
                    *BINANCE_CLIENT_ID,
                    ustr::Ustr::from("binance-futures-public-streams"),
                )
                .unwrap();
            assert_eq!(
                handle.request_reconnect(),
                SocketReconnectRequestOutcome::Accepted
            );
        }

        for index in 0..2 {
            let Data::BookDeltas(snapshot) = recv_data(&mut rx, Duration::from_secs(10))
                .await
                .expect("expected partial snapshot")
            else {
                panic!("expected book deltas");
            };
            book.apply_deltas(&snapshot).unwrap();
            assert_eq!(snapshot.deltas.len(), depth * 2 + 1);
            assert_eq!(snapshot.deltas[0].action, BookAction::Clear);
            assert_eq!(snapshot.deltas[1].action, BookAction::Add);
            assert_eq!(snapshot.sequence, 1_027_025 + index as u64);
            assert_eq!(
                snapshot.deltas.last().unwrap().flags,
                RecordFlag::F_SNAPSHOT as u8 | RecordFlag::F_LAST as u8
            );
            assert_eq!(book.bids(None).count(), depth);
            assert_eq!(book.asks(None).count(), depth);
            for (i, level) in book.bids(None).enumerate() {
                assert_eq!(
                    level.price.value.as_decimal(),
                    Decimal::from(50000 - index * depth - i)
                );
                assert_eq!(level.size_decimal(), dec!(2));
            }

            for (i, level) in book.asks(None).enumerate() {
                assert_eq!(
                    level.price.value.as_decimal(),
                    Decimal::from(50001 + index * depth + i)
                );
                assert_eq!(level.size_decimal(), dec!(3));
            }
        }
        assert_eq!(state.depth_requests.load(Ordering::Relaxed), 0);
        assert!(recorded_streams_include(&state.subscriptions, &stream));
    }
    client
        .unsubscribe_book_deltas(&UnsubscribeBookDeltas::new(
            instrument_id,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();
    wait_until_async(
        || {
            let found = recorded_streams_include(&state.unsubscriptions, &stream);
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(*state.unsubscriptions.lock(), vec![vec![stream]]);
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_partial_depth_change_drops_in_flight_frames() {
    let state = DataTestServerState {
        depth_update_repetitions: 2,
        stale_depth_updates_on_unsubscribe: 2,
        ..Default::default()
    };
    let addr = start_data_test_server_with_state(state.clone()).await;
    let (mut client, mut rx) =
        create_test_data_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    client.connect().await.unwrap();
    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let subscribe = |depth: usize| {
        SubscribeBookDeltas::new(
            instrument_id,
            BookType::L2_MBP,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            NonZeroUsize::new(depth),
            false,
            None,
            None,
        )
    };

    client.subscribe_book_deltas(subscribe(20)).unwrap();
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    for _ in 0..2 {
        let Data::BookDeltas(snapshot) = recv_data(&mut rx, Duration::from_secs(10))
            .await
            .expect("expected depth 20 snapshot")
        else {
            panic!("expected book deltas");
        };
        book.apply_deltas(&snapshot).unwrap();
        assert_eq!(book.bids(None).count(), 20);
        assert_eq!(book.asks(None).count(), 20);
    }

    client
        .unsubscribe_book_deltas(&UnsubscribeBookDeltas::new(
            instrument_id,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();
    wait_until_async(
        || {
            let state = state.clone();
            async move { recorded_streams_include(&state.unsubscriptions, "btcusdt@depth20@100ms") }
        },
        Duration::from_secs(5),
    )
    .await;

    client.subscribe_book_deltas(subscribe(5)).unwrap();

    for index in 0..2 {
        let Data::BookDeltas(snapshot) = recv_data(&mut rx, Duration::from_secs(10))
            .await
            .expect("expected depth 5 snapshot")
        else {
            panic!("expected book deltas");
        };
        assert_eq!(snapshot.deltas.len(), 5 * 2 + 1);
        assert_eq!(snapshot.deltas[0].action, BookAction::Clear);
        book.apply_deltas(&snapshot).unwrap();
        assert_eq!(book.bids(None).count(), 5);
        assert_eq!(book.asks(None).count(), 5);
        for (i, level) in book.bids(None).enumerate() {
            assert_eq!(
                level.price.value.as_decimal(),
                Decimal::from(50000 - index * 5 - i)
            );
            assert_eq!(level.size_decimal(), dec!(2));
        }

        for (i, level) in book.asks(None).enumerate() {
            assert_eq!(
                level.price.value.as_decimal(),
                Decimal::from(50001 + index * 5 + i)
            );
            assert_eq!(level.size_decimal(), dec!(3));
        }
    }

    // In-flight frames from the old stream were gated, so no further deltas arrive
    assert!(
        recv_data(&mut rx, Duration::from_millis(500))
            .await
            .is_none()
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_diff_to_partial_depth_change_drops_in_flight_frames() {
    let state = DataTestServerState {
        depth_update_repetitions: 2,
        stale_depth_updates_on_unsubscribe: 2,
        ..Default::default()
    };
    let addr = start_data_test_server_with_state(state.clone()).await;
    let (mut client, mut rx) =
        create_test_data_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    client.connect().await.unwrap();
    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");

    client
        .subscribe_book_deltas(SubscribeBookDeltas::new(
            instrument_id,
            BookType::L2_MBP,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            false,
            None,
            None,
        ))
        .unwrap();

    for _ in 0..3 {
        recv_data(&mut rx, Duration::from_secs(10))
            .await
            .expect("expected diff snapshot and updates");
    }

    client
        .unsubscribe_book_deltas(&UnsubscribeBookDeltas::new(
            instrument_id,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();
    wait_until_async(
        || {
            let state = state.clone();
            async move { recorded_streams_include(&state.unsubscriptions, "btcusdt@depth@0ms") }
        },
        Duration::from_secs(5),
    )
    .await;

    client
        .subscribe_book_deltas(SubscribeBookDeltas::new(
            instrument_id,
            BookType::L2_MBP,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            NonZeroUsize::new(5),
            false,
            None,
            None,
        ))
        .unwrap();
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    for index in 0..2 {
        let Data::BookDeltas(snapshot) = recv_data(&mut rx, Duration::from_secs(10))
            .await
            .expect("expected depth 5 snapshot")
        else {
            panic!("expected book deltas");
        };
        assert_eq!(snapshot.deltas.len(), 5 * 2 + 1);
        assert_eq!(snapshot.deltas[0].action, BookAction::Clear);
        book.apply_deltas(&snapshot).unwrap();
        assert_eq!(book.bids(None).count(), 5);
        assert_eq!(book.asks(None).count(), 5);
        for (i, level) in book.bids(None).enumerate() {
            assert_eq!(
                level.price.value.as_decimal(),
                Decimal::from(50000 - index * 5 - i)
            );
            assert_eq!(level.size_decimal(), dec!(2));
        }

        for (i, level) in book.asks(None).enumerate() {
            assert_eq!(
                level.price.value.as_decimal(),
                Decimal::from(50001 + index * 5 + i)
            );
            assert_eq!(level.size_decimal(), dec!(3));
        }
    }

    // In-flight diff frames were gated, so no further deltas arrive
    assert!(
        recv_data(&mut rx, Duration::from_millis(500))
            .await
            .is_none()
    );
    assert_eq!(state.depth_requests.load(Ordering::Relaxed), 1);
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_reconnect_during_pending_unsubscribe_clears_gate() {
    let state = DataTestServerState {
        depth_update_repetitions: 2,
        stale_depth_updates_on_unsubscribe: 2,
        ..Default::default()
    };
    let addr = start_data_test_server_with_state(state.clone()).await;
    let registry = SocketReconnectRegistry::default();
    let (mut client, mut rx) = registry
        .scope(|| create_test_data_client(format!("http://{addr}"), format!("ws://{addr}/ws")));
    client.connect().await.unwrap();
    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let subscribe = |depth: usize| {
        SubscribeBookDeltas::new(
            instrument_id,
            BookType::L2_MBP,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            NonZeroUsize::new(depth),
            false,
            None,
            None,
        )
    };

    client.subscribe_book_deltas(subscribe(20)).unwrap();
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    for _ in 0..2 {
        let Data::BookDeltas(snapshot) = recv_data(&mut rx, Duration::from_secs(10))
            .await
            .expect("expected depth 20 snapshot")
        else {
            panic!("expected book deltas");
        };
        book.apply_deltas(&snapshot).unwrap();
        assert_eq!(book.bids(None).count(), 20);
        assert_eq!(book.asks(None).count(), 20);
    }

    // The confirmation and stale frames stay pending on the old connection
    client
        .unsubscribe_book_deltas(&UnsubscribeBookDeltas::new(
            instrument_id,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();
    wait_until_async(
        || {
            let state = state.clone();
            async move { recorded_streams_include(&state.unsubscriptions, "btcusdt@depth20@100ms") }
        },
        Duration::from_secs(5),
    )
    .await;
    let handle = registry
        .handle(
            *BINANCE_CLIENT_ID,
            ustr::Ustr::from("binance-futures-public-streams"),
        )
        .unwrap();
    assert_eq!(
        handle.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted
    );
    wait_until_async(
        || {
            let state = state.clone();
            async move { state.connection_count.load(Ordering::Relaxed) == 3 }
        },
        Duration::from_secs(10),
    )
    .await;

    // The gate was cleared by the reconnect, so resubscribed frames flow
    client.subscribe_book_deltas(subscribe(5)).unwrap();

    for index in 0..2 {
        let Data::BookDeltas(snapshot) = recv_data(&mut rx, Duration::from_secs(10))
            .await
            .expect("expected depth 5 snapshot after reconnect")
        else {
            panic!("expected book deltas");
        };
        assert_eq!(snapshot.deltas.len(), 5 * 2 + 1);
        assert_eq!(snapshot.deltas[0].action, BookAction::Clear);
        book.apply_deltas(&snapshot).unwrap();
        assert_eq!(book.bids(None).count(), 5);
        assert_eq!(book.asks(None).count(), 5);
        for (i, level) in book.bids(None).enumerate() {
            assert_eq!(
                level.price.value.as_decimal(),
                Decimal::from(50000 - index * 5 - i)
            );
            assert_eq!(level.size_decimal(), dec!(2));
        }

        for (i, level) in book.asks(None).enumerate() {
            assert_eq!(
                level.price.value.as_decimal(),
                Decimal::from(50001 + index * 5 + i)
            );
            assert_eq!(level.size_decimal(), dec!(3));
        }
    }

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_failed_unsubscribe_keeps_gate_closed() {
    let state = DataTestServerState {
        depth_update_repetitions: 2,
        unsubscribe_failures_before_success: 1,
        ..Default::default()
    };
    let addr = start_data_test_server_with_state(state.clone()).await;
    let (mut client, mut rx) =
        create_test_data_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    client.connect().await.unwrap();
    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let subscribe = |depth: usize| {
        SubscribeBookDeltas::new(
            instrument_id,
            BookType::L2_MBP,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            NonZeroUsize::new(depth),
            false,
            None,
            None,
        )
    };

    client.subscribe_book_deltas(subscribe(5)).unwrap();

    recv_partial_snapshots(&mut rx, &state, 5).await;

    // A rejected unsubscribe yields no confirmation, so the gate fails closed
    client
        .unsubscribe_book_deltas(&UnsubscribeBookDeltas::new(
            instrument_id,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();
    wait_until_async(
        || {
            let state = state.clone();
            async move { recorded_streams_include(&state.unsubscriptions, "btcusdt@depth5@100ms") }
        },
        Duration::from_secs(5),
    )
    .await;

    client.subscribe_book_deltas(subscribe(10)).unwrap();
    assert!(
        recv_data(&mut rx, Duration::from_millis(500))
            .await
            .is_none()
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_resubscribe_same_depth_during_pending_unsubscribe_flows() {
    let state = DataTestServerState {
        depth_update_repetitions: 2,
        stale_depth_updates_on_unsubscribe: 2,
        ..Default::default()
    };
    let addr = start_data_test_server_with_state(state.clone()).await;
    let (mut client, mut rx) =
        create_test_data_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    client.connect().await.unwrap();
    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let subscribe = || {
        SubscribeBookDeltas::new(
            instrument_id,
            BookType::L2_MBP,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            NonZeroUsize::new(5),
            false,
            None,
            None,
        )
    };

    client.subscribe_book_deltas(subscribe()).unwrap();
    let Data::BookDeltas(snapshot) = recv_data(&mut rx, Duration::from_secs(10))
        .await
        .expect("expected depth 5 snapshot")
    else {
        panic!("expected book deltas");
    };
    assert_eq!(snapshot.deltas.len(), 5 * 2 + 1);

    // The identical resubscription releases the gate: its frames carry the same
    // semantics, and its subscribe would otherwise supersede the pending confirmation
    client
        .unsubscribe_book_deltas(&UnsubscribeBookDeltas::new(
            instrument_id,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();
    client.subscribe_book_deltas(subscribe()).unwrap();

    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);
    let mut snapshots = 0;
    while snapshots < 2 {
        let Data::BookDeltas(snapshot) = recv_data(&mut rx, Duration::from_secs(10))
            .await
            .expect("expected depth 5 snapshots after same-depth resubscribe")
        else {
            panic!("expected book deltas");
        };
        book.apply_deltas(&snapshot).unwrap();
        if book
            .bids(None)
            .next()
            .is_some_and(|level| level.price.value.as_decimal() > Decimal::from(1000))
        {
            snapshots += 1;
        }
    }
    assert_eq!(book.bids(None).count(), 5);
    assert_eq!(book.asks(None).count(), 5);
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_market_reconnect_does_not_clear_gate() {
    let state = DataTestServerState {
        depth_update_repetitions: 2,
        unsubscribe_failures_before_success: 1,
        ..Default::default()
    };
    let addr = start_data_test_server_with_state(state.clone()).await;
    let registry = SocketReconnectRegistry::default();
    let (mut client, mut rx) = registry
        .scope(|| create_test_data_client(format!("http://{addr}"), format!("ws://{addr}/ws")));
    client.connect().await.unwrap();
    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let subscribe = |depth: usize| {
        SubscribeBookDeltas::new(
            instrument_id,
            BookType::L2_MBP,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            NonZeroUsize::new(depth),
            false,
            None,
            None,
        )
    };

    client.subscribe_book_deltas(subscribe(5)).unwrap();

    recv_partial_snapshots(&mut rx, &state, 5).await;

    // A rejected depth-5 unsubscribe leaves the gate armed with no confirmation coming
    client
        .unsubscribe_book_deltas(&UnsubscribeBookDeltas::new(
            instrument_id,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();
    wait_until_async(
        || {
            let state = state.clone();
            async move { recorded_streams_include(&state.unsubscriptions, "btcusdt@depth5@100ms") }
        },
        Duration::from_secs(5),
    )
    .await;

    // Reconnecting the market connection must not clear the public connection's gate
    let market_handle = registry
        .handle(
            *BINANCE_CLIENT_ID,
            ustr::Ustr::from("binance-futures-market-streams"),
        )
        .unwrap();
    assert_eq!(
        market_handle.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted
    );
    wait_until_async(
        || {
            let state = state.clone();
            async move { state.connection_count.load(Ordering::Relaxed) == 3 }
        },
        Duration::from_secs(10),
    )
    .await;

    client.subscribe_book_deltas(subscribe(10)).unwrap();
    assert!(
        recv_data(&mut rx, Duration::from_millis(500))
            .await
            .is_none()
    );

    // Reconnecting the public connection clears the gate, and the replay flows
    let public_handle = registry
        .handle(
            *BINANCE_CLIENT_ID,
            ustr::Ustr::from("binance-futures-public-streams"),
        )
        .unwrap();
    assert_eq!(
        public_handle.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted
    );
    let Data::BookDeltas(snapshot) = recv_data(&mut rx, Duration::from_secs(10))
        .await
        .expect("expected depth 10 snapshot after public reconnect")
    else {
        panic!("expected book deltas");
    };
    assert_eq!(snapshot.deltas.len(), 10 * 2 + 1);
    assert_eq!(snapshot.deltas[0].action, BookAction::Clear);
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_failed_unsubscribe_stays_closed_across_transitions() {
    let state = DataTestServerState {
        depth_update_repetitions: 2,
        unsubscribe_failures_before_success: 1,
        ..Default::default()
    };
    let addr = start_data_test_server_with_state(state.clone()).await;
    let (mut client, mut rx) =
        create_test_data_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    client.connect().await.unwrap();
    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let subscribe = |depth: usize| {
        SubscribeBookDeltas::new(
            instrument_id,
            BookType::L2_MBP,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            NonZeroUsize::new(depth),
            false,
            None,
            None,
        )
    };

    client.subscribe_book_deltas(subscribe(20)).unwrap();

    recv_partial_snapshots(&mut rx, &state, 20).await;

    // The rejected depth-20 unsubscribe leaves its stream unresolved
    client
        .unsubscribe_book_deltas(&UnsubscribeBookDeltas::new(
            instrument_id,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();
    client.subscribe_book_deltas(subscribe(10)).unwrap();
    assert!(
        recv_data(&mut rx, Duration::from_millis(500))
            .await
            .is_none()
    );

    // Confirming the depth-10 unsubscribe must not resolve the failed depth-20 drain
    client
        .unsubscribe_book_deltas(&UnsubscribeBookDeltas::new(
            instrument_id,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();
    wait_until_async(
        || {
            let state = state.clone();
            async move { recorded_streams_include(&state.unsubscriptions, "btcusdt@depth10@100ms") }
        },
        Duration::from_secs(5),
    )
    .await;

    client.subscribe_book_deltas(subscribe(5)).unwrap();
    assert!(
        recv_data(&mut rx, Duration::from_millis(500))
            .await
            .is_none()
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_partial_to_diff_depth_change_drops_in_flight_frames() {
    let state = DataTestServerState {
        depth_update_repetitions: 2,
        stale_depth_updates_on_unsubscribe: 2,
        ..Default::default()
    };
    let addr = start_data_test_server_with_state(state.clone()).await;
    let (mut client, mut rx) =
        create_test_data_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    client.connect().await.unwrap();
    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");

    client
        .subscribe_book_deltas(SubscribeBookDeltas::new(
            instrument_id,
            BookType::L2_MBP,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            NonZeroUsize::new(5),
            false,
            None,
            None,
        ))
        .unwrap();

    recv_partial_snapshots(&mut rx, &state, 5).await;

    client
        .unsubscribe_book_deltas(&UnsubscribeBookDeltas::new(
            instrument_id,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();
    wait_until_async(
        || {
            let state = state.clone();
            async move { recorded_streams_include(&state.unsubscriptions, "btcusdt@depth5@100ms") }
        },
        Duration::from_secs(5),
    )
    .await;

    client
        .subscribe_book_deltas(SubscribeBookDeltas::new(
            instrument_id,
            BookType::L2_MBP,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            false,
            None,
            None,
        ))
        .unwrap();

    for _ in 0..3 {
        let Data::BookDeltas(batch) = recv_data(&mut rx, Duration::from_secs(10))
            .await
            .expect("expected diff snapshot and updates")
        else {
            panic!("expected book deltas");
        };
        assert!(
            batch
                .deltas
                .iter()
                .all(|delta| delta.order.size.as_decimal() != dec!(999))
        );
    }

    assert!(
        recv_data(&mut rx, Duration::from_millis(500))
            .await
            .is_none()
    );
    assert_eq!(state.depth_requests.load(Ordering::Relaxed), 1);
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_superseded_confirmation_still_resolves_drain() {
    let state = DataTestServerState {
        depth_update_repetitions: 1,
        stale_depth_updates_on_unsubscribe: 2,
        ..Default::default()
    };
    let addr = start_data_test_server_with_state(state.clone()).await;
    let (mut client, mut rx) =
        create_test_data_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    client.connect().await.unwrap();
    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let subscribe = |depth: usize| {
        SubscribeBookDeltas::new(
            instrument_id,
            BookType::L2_MBP,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            NonZeroUsize::new(depth),
            false,
            None,
            None,
        )
    };

    client.subscribe_book_deltas(subscribe(5)).unwrap();
    recv_data(&mut rx, Duration::from_secs(10))
        .await
        .expect("expected depth 5 snapshot");

    // The resubscribe supersedes the pending unsubscribe request, but the venue still
    // confirms it; the confirmation must resolve the drain or a later depth change
    // revives the orphan and blocks the book
    client
        .unsubscribe_book_deltas(&UnsubscribeBookDeltas::new(
            instrument_id,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();
    client.subscribe_book_deltas(subscribe(5)).unwrap();

    loop {
        let Data::BookDeltas(snapshot) = recv_data(&mut rx, Duration::from_secs(10))
            .await
            .expect("expected depth 5 snapshots after same-depth resubscribe")
        else {
            panic!("expected book deltas");
        };

        if snapshot
            .deltas
            .iter()
            .any(|delta| delta.order.size.as_decimal() == dec!(2))
        {
            break;
        }
    }

    client
        .unsubscribe_book_deltas(&UnsubscribeBookDeltas::new(
            instrument_id,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();
    client.subscribe_book_deltas(subscribe(10)).unwrap();
    let Data::BookDeltas(snapshot) = recv_data(&mut rx, Duration::from_secs(10))
        .await
        .expect("expected depth 10 snapshot after depth change")
    else {
        panic!("expected book deltas");
    };
    assert_eq!(snapshot.deltas.len(), 10 * 2 + 1);
    assert_eq!(snapshot.deltas[0].action, BookAction::Clear);
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_depth_change_revives_satisfied_drain() {
    let state = DataTestServerState {
        depth_update_repetitions: 1,
        unsubscribe_failures_before_success: 1,
        ..Default::default()
    };
    let addr = start_data_test_server_with_state(state.clone()).await;
    let (mut client, mut rx) =
        create_test_data_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    client.connect().await.unwrap();
    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let subscribe = |depth: usize| {
        SubscribeBookDeltas::new(
            instrument_id,
            BookType::L2_MBP,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            NonZeroUsize::new(depth),
            false,
            None,
            None,
        )
    };
    let unsubscribe = || {
        UnsubscribeBookDeltas::new(
            instrument_id,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        )
    };

    client.subscribe_book_deltas(subscribe(20)).unwrap();
    recv_data(&mut rx, Duration::from_secs(10))
        .await
        .expect("expected depth 20 snapshot");

    // The rejected unsubscribe leaves its drain unresolved; the same-depth
    // resubscribe satisfies it, so frames flow again
    client.unsubscribe_book_deltas(&unsubscribe()).unwrap();
    client.subscribe_book_deltas(subscribe(20)).unwrap();
    recv_data(&mut rx, Duration::from_secs(10))
        .await
        .expect("expected depth 20 snapshot after same-depth resubscribe");

    // The confirmed unsubscribe resolves only its own drain; the failed one must
    // revive when the subscription semantics change to depth 5
    client.unsubscribe_book_deltas(&unsubscribe()).unwrap();
    wait_until_async(
        || {
            let state = state.clone();
            async move { state.unsubscriptions.lock().len() == 2 }
        },
        Duration::from_secs(5),
    )
    .await;

    client.subscribe_book_deltas(subscribe(5)).unwrap();
    assert!(
        recv_data(&mut rx, Duration::from_millis(500))
            .await
            .is_none()
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_disconnect_clears_pending_unsubscribe_gate() {
    let state = DataTestServerState {
        depth_update_repetitions: 2,
        unsubscribe_failures_before_success: 1,
        ..Default::default()
    };
    let addr = start_data_test_server_with_state(state.clone()).await;
    let (mut client, mut rx) =
        create_test_data_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    client.connect().await.unwrap();
    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let subscribe = |depth: usize| {
        SubscribeBookDeltas::new(
            instrument_id,
            BookType::L2_MBP,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            NonZeroUsize::new(depth),
            false,
            None,
            None,
        )
    };

    client.subscribe_book_deltas(subscribe(20)).unwrap();

    recv_partial_snapshots(&mut rx, &state, 20).await;

    // The rejected unsubscribe leaves the gate armed across the teardown
    client
        .unsubscribe_book_deltas(&UnsubscribeBookDeltas::new(
            instrument_id,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();
    client.disconnect().await.unwrap();

    client.connect().await.unwrap();
    client.subscribe_book_deltas(subscribe(5)).unwrap();
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

    for index in 0..2 {
        let Data::BookDeltas(snapshot) = recv_data(&mut rx, Duration::from_secs(10))
            .await
            .expect("expected depth 5 snapshot after reconnect")
        else {
            panic!("expected book deltas");
        };
        assert_eq!(snapshot.deltas.len(), 5 * 2 + 1);
        assert_eq!(snapshot.deltas[0].action, BookAction::Clear);
        book.apply_deltas(&snapshot).unwrap();
        assert_eq!(book.bids(None).count(), 5);
        assert_eq!(book.asks(None).count(), 5);
        for (i, level) in book.bids(None).enumerate() {
            assert_eq!(
                level.price.value.as_decimal(),
                Decimal::from(50000 - index * 5 - i)
            );
            assert_eq!(level.size_decimal(), dec!(2));
        }

        for (i, level) in book.asks(None).enumerate() {
            assert_eq!(
                level.price.value.as_decimal(),
                Decimal::from(50001 + index * 5 + i)
            );
            assert_eq!(level.size_decimal(), dec!(3));
        }
    }
    client.disconnect().await.unwrap();
}

async fn recv_partial_snapshots(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    state: &DataTestServerState,
    depth: usize,
) {
    // Gates cannot retract snapshots already emitted before the subscription changes
    for index in 0..state.depth_update_repetitions {
        let Data::BookDeltas(snapshot) = recv_data(rx, Duration::from_secs(10))
            .await
            .expect("expected partial depth snapshot")
        else {
            panic!("expected book deltas");
        };

        assert_eq!(snapshot.deltas.len(), depth * 2 + 1);
        assert_eq!(snapshot.deltas[0].action, BookAction::Clear);
        assert_eq!(
            snapshot.sequence,
            state.depth_update_final_update_id + index as u64
        );
    }
}

#[rstest]
#[tokio::test]
async fn test_subscribe_book_deltas() {
    let addr = start_data_test_server().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, mut rx) = create_test_data_client(base_url_http, base_url_ws);

    client.connect().await.unwrap();

    // Drain instrument events from connect
    wait_until_async(
        || {
            let found = rx
                .try_recv()
                .is_ok_and(|e| matches!(e, DataEvent::Data(Data::Instrument(_))));
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let cmd = SubscribeBookDeltas::new(
        instrument_id,
        BookType::L2_MBP,
        Some(*BINANCE_CLIENT_ID),
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None,
        false,
        None,
        None,
    );

    client.subscribe_book_deltas(cmd).unwrap();

    let snapshot = recv_data(&mut rx, Duration::from_secs(5))
        .await
        .expect("expected REST depth snapshot data");
    let Data::BookDeltas(snapshot) = snapshot else {
        panic!("expected order book deltas");
    };

    let replayed = recv_data(&mut rx, Duration::from_secs(5))
        .await
        .expect("expected replayed depth diff data");
    let Data::BookDeltas(replayed) = replayed else {
        panic!("expected order book deltas");
    };

    assert_eq!(snapshot.sequence, 1_027_024);
    assert_eq!(snapshot.deltas.len(), 5);
    assert_eq!(snapshot.deltas[0].action, BookAction::Clear);
    assert_eq!(snapshot.deltas[1].action, BookAction::Add);
    assert_eq!(snapshot.deltas[1].order.side, Some(OrderSide::Buy));
    assert_eq!(snapshot.deltas[1].order.price.as_decimal(), dec!(50000.00));
    assert_eq!(snapshot.deltas[1].order.size.as_decimal(), dec!(1.000));
    assert_eq!(snapshot.deltas[4].action, BookAction::Add);
    assert_eq!(snapshot.deltas[4].order.side, Some(OrderSide::Sell));
    assert_eq!(snapshot.deltas[4].order.price.as_decimal(), dec!(50002.00));
    assert_eq!(snapshot.deltas[4].order.size.as_decimal(), dec!(1.500));
    assert_eq!(snapshot.deltas[1].flags, RecordFlag::F_SNAPSHOT as u8);
    assert_eq!(
        snapshot.deltas[4].flags,
        RecordFlag::F_SNAPSHOT as u8 | RecordFlag::F_LAST as u8
    );

    assert_eq!(replayed.sequence, 1_027_025);
    assert_eq!(replayed.deltas.len(), 4);
    assert_eq!(replayed.deltas[0].action, BookAction::Update);
    assert_eq!(replayed.deltas[0].order.side, Some(OrderSide::Buy));
    assert_eq!(replayed.deltas[0].order.price.as_decimal(), dec!(50000.00));
    assert_eq!(replayed.deltas[0].order.size.as_decimal(), dec!(1.000));
    assert_eq!(replayed.deltas[3].action, BookAction::Update);
    assert_eq!(replayed.deltas[3].order.side, Some(OrderSide::Sell));
    assert_eq!(replayed.deltas[3].order.price.as_decimal(), dec!(50002.00));
    assert_eq!(replayed.deltas[3].order.size.as_decimal(), dec!(1.500));
    assert_eq!(replayed.deltas[3].flags, RecordFlag::F_LAST as u8);
}

#[rstest]
#[case::usd_m(BinanceProductType::UsdM, "BTCUSDT-PERP.BINANCE")]
#[case::coin_m(BinanceProductType::CoinM, "BTCUSD_260925.BINANCE")]
#[tokio::test]
async fn test_request_book_snapshot_waits_for_extended_cooldown(
    #[case] product: BinanceProductType,
    #[case] instrument_id: &str,
) {
    let config = DataTestServerState::default();
    let times = config.depth_request_times.clone();
    let addr = start_data_test_server_with_state(config).await;
    let url = format!("http://{addr}");
    let (mut client, mut rx) =
        create_test_data_client_for_product_type(url.clone(), format!("ws://{addr}/ws"), product);
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}
    // USD-M and COIN-M share the IP cooldown scope.
    let throttle = BinanceRawFuturesHttpClient::new(
        BinanceProductType::UsdM,
        BinanceEnvironment::Live,
        Some("test-key".into()),
        Some("test-secret".into()),
        Some(url),
        None,
        None,
        None,
    )
    .unwrap();

    let started = tokio::time::Instant::now();

    // Exceed the initial burst; the pacing tests cover a full rolling minute with paused time
    let request_count = 31;

    let initial_and_queue = async {
        let initial = throttle
            .post::<_, serde_json::Value>(
                "cooldown",
                Some(&HashMap::from([("seconds", 11)])),
                None,
                true,
                false,
            )
            .await;

        for _ in 0..request_count {
            client
                .request_book_snapshot(RequestBookSnapshot::new(
                    InstrumentId::from(instrument_id),
                    Some(NonZeroUsize::new(1000).unwrap()),
                    Some(*BINANCE_CLIENT_ID),
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                ))
                .unwrap();
        }

        initial
    };

    let extension_params = HashMap::from([("seconds", 16), ("hold", 5)]);
    let extension = throttle.post::<_, serde_json::Value>(
        "cooldown",
        Some(&extension_params),
        None,
        true,
        false,
    );
    let (initial, extension) = tokio::join!(initial_and_queue, extension);

    let responses = tokio::time::timeout_at(started + Duration::from_secs(50), async {
        let mut responses = 0;
        while responses < request_count {
            let event = rx.recv().await.expect("data channel closed");

            if matches!(event, DataEvent::Response(DataResponse::Book(_))) {
                responses += 1;
            }
        }

        responses
    })
    .await
    .expect("snapshots must complete after the extended cooldown");

    let times = times.lock().clone();

    assert!(initial.is_err());
    assert!(extension.is_err());
    assert_eq!(times.len(), request_count);
    assert_eq!(responses, request_count);
    assert!(
        times
            .iter()
            .all(|time| *time >= started + Duration::from_secs(21))
    );
    assert!(
        times
            .iter()
            .any(|time| *time >= started + Duration::from_secs(23))
    );
}

#[rstest]
#[tokio::test]
async fn test_request_book_snapshot_returns_exact_futures_book() {
    let addr = start_data_test_server().await;
    let (mut client, mut rx) =
        create_test_data_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}
    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");

    client
        .request_book_snapshot(RequestBookSnapshot::new(
            instrument_id,
            Some(NonZeroUsize::new(5).unwrap()),
            Some(*BINANCE_CLIENT_ID),
            UUID4::new(),
            UnixNanos::default(),
            None,
        ))
        .unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timeout waiting for book snapshot")
        .expect("data channel closed");
    let DataEvent::Response(DataResponse::Book(response)) = event else {
        panic!("expected book snapshot response");
    };
    let bids = response.data.bids(None).collect::<Vec<_>>();
    let asks = response.data.asks(None).collect::<Vec<_>>();
    assert_eq!(response.instrument_id, instrument_id);
    assert_eq!(response.data.book_type, BookType::L2_MBP);
    assert_eq!(bids.len(), 2);
    assert_eq!(asks.len(), 2);
    assert_eq!(bids[0].price.value.as_decimal(), dec!(50000.00));
    assert_eq!(bids[0].size_decimal(), dec!(1.000));
    assert_eq!(bids[1].price.value.as_decimal(), dec!(49999.00));
    assert_eq!(bids[1].size_decimal(), dec!(2.000));
    assert_eq!(asks[0].price.value.as_decimal(), dec!(50001.00));
    assert_eq!(asks[0].size_decimal(), dec!(0.500));
    assert_eq!(asks[1].price.value.as_decimal(), dec!(50002.00));
    assert_eq!(asks[1].size_decimal(), dec!(1.500));

    let error = client
        .request_book_snapshot(RequestBookSnapshot::new(
            instrument_id,
            Some(NonZeroUsize::new(6).unwrap()),
            Some(*BINANCE_CLIENT_ID),
            UUID4::new(),
            UnixNanos::default(),
            None,
        ))
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "invalid Binance Futures order-book depth 6; valid values are [5, 10, 20, 50, 100, 500, 1000]"
    );
}

#[rstest]
#[tokio::test]
async fn test_subscribe_book_deltas_accepts_first_overlapping_diff_with_older_pu() {
    let state = DataTestServerState {
        depth_update_first_update_id: 1_027_020,
        depth_update_final_update_id: 1_027_025,
        depth_update_prev_final_update_id: 1_027_019,
        ..Default::default()
    };
    let addr = start_data_test_server_with_state(state).await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, mut rx) = create_test_data_client(base_url_http, base_url_ws);

    client.connect().await.unwrap();

    wait_until_async(
        || {
            let found = rx
                .try_recv()
                .is_ok_and(|e| matches!(e, DataEvent::Data(Data::Instrument(_))));
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let cmd = SubscribeBookDeltas::new(
        instrument_id,
        BookType::L2_MBP,
        Some(*BINANCE_CLIENT_ID),
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None,
        false,
        None,
        None,
    );

    client.subscribe_book_deltas(cmd).unwrap();

    let snapshot = recv_data(&mut rx, Duration::from_secs(5))
        .await
        .expect("expected REST depth snapshot data");
    let Data::BookDeltas(snapshot) = snapshot else {
        panic!("expected order book deltas");
    };

    let replayed = recv_data(&mut rx, Duration::from_secs(5))
        .await
        .expect("expected replayed depth diff data");
    let Data::BookDeltas(replayed) = replayed else {
        panic!("expected order book deltas");
    };

    assert_eq!(snapshot.sequence, 1_027_024);
    assert_eq!(snapshot.deltas[0].action, BookAction::Clear);
    assert_eq!(replayed.sequence, 1_027_025);
    assert_eq!(replayed.deltas[0].action, BookAction::Update);
}

#[rstest]
#[tokio::test]
async fn test_subscribe_book_deltas_rejects_gap_after_snapshot_seam_update() {
    let state = DataTestServerState {
        depth_update_first_update_id: 1_027_024,
        depth_update_final_update_id: 1_027_024,
        depth_update_prev_final_update_id: 1_027_023,
        second_depth_update_prev_final_update_id: Some(1_027_020),
        depth_update_repetitions: 2,
        depth_response_delay: Duration::from_millis(150),
        ..Default::default()
    };
    let depth_requests = state.depth_requests.clone();
    let addr = start_data_test_server_with_state(state).await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, mut rx) = create_test_data_client(base_url_http, base_url_ws);

    client.connect().await.unwrap();

    wait_until_async(
        || {
            let found = rx
                .try_recv()
                .is_ok_and(|e| matches!(e, DataEvent::Data(Data::Instrument(_))));
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let cmd = SubscribeBookDeltas::new(
        instrument_id,
        BookType::L2_MBP,
        Some(*BINANCE_CLIENT_ID),
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None,
        false,
        None,
        None,
    );

    client.subscribe_book_deltas(cmd).unwrap();

    wait_until_async(
        || {
            let request_count = depth_requests.load(Ordering::Relaxed);
            async move { request_count >= 1 }
        },
        Duration::from_secs(5),
    )
    .await;

    assert!(recv_data(&mut rx, Duration::from_secs(1)).await.is_none());
}

#[rstest]
#[tokio::test]
async fn test_subscribe_book_deltas_waits_for_first_depth_update_before_snapshot() {
    let state = DataTestServerState {
        depth_update_delay: Duration::from_millis(500),
        ..Default::default()
    };
    let depth_requests = state.depth_requests.clone();
    let addr = start_data_test_server_with_state(state).await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, mut rx) = create_test_data_client(base_url_http, base_url_ws);

    client.connect().await.unwrap();

    wait_until_async(
        || {
            let found = rx
                .try_recv()
                .is_ok_and(|e| matches!(e, DataEvent::Data(Data::Instrument(_))));
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let cmd = SubscribeBookDeltas::new(
        instrument_id,
        BookType::L2_MBP,
        Some(*BINANCE_CLIENT_ID),
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None,
        false,
        None,
        None,
    );

    client.subscribe_book_deltas(cmd).unwrap();

    assert!(
        recv_data(&mut rx, Duration::from_millis(150))
            .await
            .is_none()
    );
    assert_eq!(depth_requests.load(Ordering::Relaxed), 0);

    wait_until_async(
        || {
            let request_count = depth_requests.load(Ordering::Relaxed);
            async move { request_count >= 1 }
        },
        Duration::from_secs(5),
    )
    .await;

    let snapshot = recv_data(&mut rx, Duration::from_secs(5))
        .await
        .expect("expected REST depth snapshot data after first diff");
    let Data::BookDeltas(snapshot) = snapshot else {
        panic!("expected order book deltas");
    };

    let replayed = recv_data(&mut rx, Duration::from_secs(5))
        .await
        .expect("expected replayed depth diff data after first diff");
    let Data::BookDeltas(replayed) = replayed else {
        panic!("expected order book deltas");
    };

    assert_eq!(snapshot.sequence, 1_027_024);
    assert_eq!(snapshot.deltas[0].action, BookAction::Clear);
    assert_eq!(replayed.sequence, 1_027_025);
    assert_eq!(replayed.deltas[0].action, BookAction::Update);
}

#[rstest]
#[tokio::test]
async fn test_subscribe_book_deltas_keeps_buffered_diffs_across_overlap_retry() {
    let state = DataTestServerState {
        depth_snapshot_last_update_ids: vec![1_027_023, 1_027_024],
        depth_update_repetitions: 2,
        ..Default::default()
    };
    let depth_requests = state.depth_requests.clone();
    let addr = start_data_test_server_with_state(state).await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, mut rx) = create_test_data_client(base_url_http, base_url_ws);

    client.connect().await.unwrap();

    wait_until_async(
        || {
            let found = rx
                .try_recv()
                .is_ok_and(|e| matches!(e, DataEvent::Data(Data::Instrument(_))));
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let cmd = SubscribeBookDeltas::new(
        instrument_id,
        BookType::L2_MBP,
        Some(*BINANCE_CLIENT_ID),
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None,
        false,
        None,
        None,
    );

    client.subscribe_book_deltas(cmd).unwrap();

    wait_until_async(
        || {
            let request_count = depth_requests.load(Ordering::Relaxed);
            async move { request_count >= 2 }
        },
        Duration::from_secs(5),
    )
    .await;

    let snapshot = recv_data(&mut rx, Duration::from_secs(5))
        .await
        .expect("expected REST depth snapshot data after overlap retry");
    let Data::BookDeltas(snapshot) = snapshot else {
        panic!("expected order book deltas");
    };

    let replayed = recv_data(&mut rx, Duration::from_secs(5))
        .await
        .expect("expected retained replayed depth diff data");
    let Data::BookDeltas(replayed) = replayed else {
        panic!("expected order book deltas");
    };

    assert_eq!(snapshot.sequence, 1_027_024);
    assert_eq!(replayed.sequence, 1_027_025);
    assert_eq!(replayed.deltas[0].action, BookAction::Update);
    assert_eq!(depth_requests.load(Ordering::Relaxed), 2);
}

#[rstest]
#[tokio::test]
async fn test_subscribe_book_deltas_recovers_live_sequence_gap() {
    let state = DataTestServerState {
        depth_snapshot_last_update_ids: vec![1_027_024, 1_027_026],
        depth_update_delay: Duration::from_millis(300),
        depth_update_repetitions: 2,
        second_depth_update_prev_final_update_id: Some(1_027_020),
        ..Default::default()
    };

    let depth_requests = state.depth_requests.clone();
    let addr = start_data_test_server_with_state(state).await;
    let (mut client, mut rx) =
        create_test_data_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    client.connect().await.unwrap();

    wait_until_async(
        || {
            let found = rx
                .try_recv()
                .is_ok_and(|e| matches!(e, DataEvent::Data(Data::Instrument(_))));
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    client
        .subscribe_book_deltas(SubscribeBookDeltas::new(
            instrument_id,
            BookType::L2_MBP,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            false,
            None,
            None,
        ))
        .unwrap();

    let mut received = Vec::new();

    for _ in 0..3 {
        let Some(Data::BookDeltas(deltas)) = recv_data(&mut rx, Duration::from_secs(5)).await
        else {
            panic!("expected order book deltas");
        };

        received.push(deltas);
    }

    assert_eq!(
        received.iter().map(|d| d.sequence).collect::<Vec<_>>(),
        vec![1_027_024, 1_027_025, 1_027_026]
    );
    assert_eq!(received[0].deltas[0].action, BookAction::Clear);
    assert_eq!(received[1].deltas[0].action, BookAction::Update);
    assert_eq!(received[2].deltas[0].action, BookAction::Clear);
    assert_eq!(received[2].deltas.len(), 5);
    assert_eq!(depth_requests.load(Ordering::Relaxed), 2);
    assert!(
        recv_data(&mut rx, Duration::from_millis(200))
            .await
            .is_none()
    );
}

#[rstest]
#[tokio::test]
async fn test_subscribe_book_deltas_empty_diff_advances_sequence() {
    let state = DataTestServerState {
        depth_update_delay: Duration::from_millis(300),
        depth_update_repetitions: 3,
        empty_depth_update_index: Some(1),
        ..Default::default()
    };

    let depth_requests = state.depth_requests.clone();
    let addr = start_data_test_server_with_state(state).await;
    let (mut client, mut rx) =
        create_test_data_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    client.connect().await.unwrap();

    wait_until_async(
        || {
            let found = rx
                .try_recv()
                .is_ok_and(|e| matches!(e, DataEvent::Data(Data::Instrument(_))));
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    while rx.try_recv().is_ok() {}

    client
        .subscribe_book_deltas(SubscribeBookDeltas::new(
            InstrumentId::from("BTCUSDT-PERP.BINANCE"),
            BookType::L2_MBP,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            false,
            None,
            None,
        ))
        .unwrap();

    let mut sequences = Vec::new();

    for _ in 0..3 {
        let Some(Data::BookDeltas(deltas)) = recv_data(&mut rx, Duration::from_secs(5)).await
        else {
            panic!("expected order book deltas");
        };

        sequences.push(deltas.sequence);
    }

    assert_eq!(sequences, vec![1_027_024, 1_027_025, 1_027_027]);
    assert!(
        recv_data(&mut rx, Duration::from_millis(200))
            .await
            .is_none()
    );
    assert_eq!(depth_requests.load(Ordering::Relaxed), 1);
}

#[rstest]
#[tokio::test]
async fn test_subscribe_book_deltas_retries_transient_depth_snapshot_failure() {
    let state = DataTestServerState {
        depth_failures_before_success: 1,
        depth_update_delay: Duration::from_millis(500),
        depth_update_repetitions: 2,
        ..Default::default()
    };
    let depth_requests = state.depth_requests.clone();
    let addr = start_data_test_server_with_state(state).await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, mut rx) = create_test_data_client(base_url_http, base_url_ws);

    client.connect().await.unwrap();

    wait_until_async(
        || {
            let found = rx
                .try_recv()
                .is_ok_and(|e| matches!(e, DataEvent::Data(Data::Instrument(_))));
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let cmd = SubscribeBookDeltas::new(
        instrument_id,
        BookType::L2_MBP,
        Some(*BINANCE_CLIENT_ID),
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None,
        false,
        None,
        None,
    );

    client.subscribe_book_deltas(cmd).unwrap();

    wait_until_async(
        || {
            let request_count = depth_requests.load(Ordering::Relaxed);
            async move { request_count >= 2 }
        },
        Duration::from_secs(5),
    )
    .await;

    let snapshot = recv_data(&mut rx, Duration::from_secs(5))
        .await
        .expect("expected REST depth snapshot data after retry");
    let Data::BookDeltas(snapshot) = snapshot else {
        panic!("expected order book deltas");
    };

    let replayed = recv_data(&mut rx, Duration::from_secs(5))
        .await
        .expect("expected replayed depth diff data after retry");
    let Data::BookDeltas(replayed) = replayed else {
        panic!("expected order book deltas");
    };

    assert_eq!(snapshot.sequence, 1_027_024);
    assert_eq!(snapshot.deltas[0].action, BookAction::Clear);
    assert_eq!(replayed.sequence, 1_027_025);
    assert_eq!(replayed.deltas[0].action, BookAction::Update);
    assert_eq!(depth_requests.load(Ordering::Relaxed), 2);
}

#[rstest]
#[tokio::test]
async fn test_subscribe_mark_prices() {
    let addr = start_data_test_server().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, mut rx) = create_test_data_client(base_url_http, base_url_ws);

    client.connect().await.unwrap();

    // Drain instrument events from connect
    wait_until_async(
        || {
            let found = rx
                .try_recv()
                .is_ok_and(|e| matches!(e, DataEvent::Data(Data::Instrument(_))));
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let cmd = SubscribeMarkPrices::new(
        instrument_id,
        Some(*BINANCE_CLIENT_ID),
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    client.subscribe_mark_prices(cmd).unwrap();

    wait_until_async(
        || {
            let found = loop {
                match rx.try_recv() {
                    Ok(DataEvent::Data(Data::Custom(custom))) => {
                        let Some(update) = custom
                            .data
                            .as_any()
                            .downcast_ref::<BinanceFuturesMarkPriceUpdate>()
                        else {
                            continue;
                        };
                        break update.instrument_id == instrument_id
                            && update.mark_price.as_decimal() == dec!(50000.50)
                            && update.index_price.as_decimal() == dec!(50000.25)
                            && update.estimated_settle_price.as_decimal() == dec!(50000.75)
                            && update.funding_rate == dec!(0.00010000)
                            && update.next_funding_time
                                == Some(UnixNanos::from_millis(1_700_028_800_000));
                    }
                    Ok(_) => {}
                    Err(_) => break false,
                }
            };
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;
}

#[rstest]
#[tokio::test]
async fn test_subscribe_custom_ticker_for_instrument_emits_custom_data() {
    let state = DataTestServerState::default();
    let addr = start_data_test_server_with_state(state.clone()).await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, mut rx) = create_test_data_client(base_url_http, base_url_ws);
    client.connect().await.unwrap();

    wait_until_async(
        || {
            let found = rx
                .try_recv()
                .is_ok_and(|e| matches!(e, DataEvent::Data(Data::Instrument(_))));
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let data_type = ticker_data_type_for_instrument(instrument_id);
    let cmd = SubscribeCustomData::new(
        Some(*BINANCE_CLIENT_ID),
        None,
        data_type.clone(),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );
    client.subscribe(cmd).unwrap();

    wait_until_async(
        || {
            let found = recorded_streams_include(&state.subscriptions, "btcusdt@ticker");
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    wait_until_async(
        || {
            let found = rx.try_recv().is_ok_and(|event| {
                let DataEvent::Data(Data::Custom(custom)) = event else {
                    return false;
                };

                custom
                    .data
                    .as_any()
                    .downcast_ref::<BinanceFuturesTicker>()
                    .is_some_and(|ticker| {
                        ticker.instrument_id == instrument_id
                            && custom.data_type == data_type
                            && ticker.last_price == dec!(50000.10000000)
                            && ticker.volume == dec!(1234.567)
                            && ticker.num_trades == 101
                    })
            });
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;
}

#[rstest]
#[tokio::test]
async fn test_unsubscribed_custom_ticker_frame_is_ignored() {
    let state = DataTestServerState {
        send_ticker_on_connect: true,
        ..Default::default()
    };
    let addr = start_data_test_server_with_state(state).await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, mut rx) = create_test_data_client(base_url_http, base_url_ws);
    client.connect().await.unwrap();

    wait_until_async(
        || {
            let found = rx
                .try_recv()
                .is_ok_and(|e| matches!(e, DataEvent::Data(Data::Instrument(_))));
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    tokio::time::sleep(Duration::from_millis(500)).await;

    let mut emitted_ticker = false;

    while let Ok(event) = rx.try_recv() {
        let DataEvent::Data(Data::Custom(custom)) = event else {
            continue;
        };

        if custom
            .data
            .as_any()
            .downcast_ref::<BinanceFuturesTicker>()
            .is_some()
        {
            emitted_ticker = true;
        }
    }

    assert!(
        !emitted_ticker,
        "expected unsubscribed Binance Futures ticker frames to be ignored",
    );
}

#[rstest]
#[tokio::test]
async fn test_subscribe_custom_liquidations_for_instrument() {
    let addr = start_data_test_server().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, mut rx) = create_test_data_client(base_url_http, base_url_ws);
    client.connect().await.unwrap();

    wait_until_async(
        || {
            let found = rx
                .try_recv()
                .is_ok_and(|e| matches!(e, DataEvent::Data(Data::Instrument(_))));
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let data_type = liquidation_data_type_for_instrument(instrument_id);
    let cmd = SubscribeCustomData::new(
        Some(*BINANCE_CLIENT_ID),
        None,
        data_type.clone(),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );
    client.subscribe(cmd).unwrap();

    wait_until_async(
        || {
            let found = rx.try_recv().is_ok_and(|event| {
                let DataEvent::Data(Data::Custom(custom)) = event else {
                    return false;
                };

                custom
                    .data
                    .as_any()
                    .downcast_ref::<BinanceFuturesLiquidation>()
                    .is_some_and(|liq| {
                        liq.instrument_id == instrument_id
                            && custom.data_type == data_type
                            && liq.last_filled_qty.to_string() == "0.001"
                            && liq.accumulated_qty.to_string() == "0.003"
                    })
            });
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;
}

#[rstest]
#[tokio::test]
async fn test_subscribe_custom_liquidations_all_market() {
    let addr = start_data_test_server().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, mut rx) = create_test_data_client(base_url_http, base_url_ws);
    client.connect().await.unwrap();

    wait_until_async(
        || {
            let found = rx
                .try_recv()
                .is_ok_and(|e| matches!(e, DataEvent::Data(Data::Instrument(_))));
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    while rx.try_recv().is_ok() {}

    let data_type = DataType::new("BinanceFuturesLiquidation", None, None);
    let cmd = SubscribeCustomData::new(
        Some(*BINANCE_CLIENT_ID),
        None,
        data_type.clone(),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );
    client.subscribe(cmd).unwrap();

    wait_until_async(
        || {
            let found = rx.try_recv().is_ok_and(|event| {
                let DataEvent::Data(Data::Custom(custom)) = event else {
                    return false;
                };

                custom
                    .data
                    .as_any()
                    .downcast_ref::<BinanceFuturesLiquidation>()
                    .is_some_and(|liq| {
                        liq.instrument_id == InstrumentId::from("BTCUSDT-PERP.BINANCE")
                            && custom.data_type == data_type
                    })
            });
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;
}

#[rstest]
#[tokio::test]
async fn test_subscribe_custom_liquidations_overlap_routes_single_event() {
    let addr = start_data_test_server().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, mut rx) = create_test_data_client(base_url_http, base_url_ws);
    client.connect().await.unwrap();

    wait_until_async(
        || {
            let found = rx
                .try_recv()
                .is_ok_and(|e| matches!(e, DataEvent::Data(Data::Instrument(_))));
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let specific_data_type = liquidation_data_type_for_instrument(instrument_id);
    let all_market_data_type = DataType::new("BinanceFuturesLiquidation", None, None);

    client
        .subscribe(SubscribeCustomData::new(
            Some(*BINANCE_CLIENT_ID),
            None,
            specific_data_type.clone(),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();

    wait_until_async(
        || {
            let found = rx.try_recv().is_ok_and(|event| {
                let DataEvent::Data(Data::Custom(custom)) = event else {
                    return false;
                };
                custom.data_type == specific_data_type
            });
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    while rx.try_recv().is_ok() {}

    client
        .subscribe(SubscribeCustomData::new(
            Some(*BINANCE_CLIENT_ID),
            None,
            all_market_data_type.clone(),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();

    wait_until_async(
        || {
            let found = rx.try_recv().is_ok_and(|event| {
                let DataEvent::Data(Data::Custom(custom)) = event else {
                    return false;
                };
                custom.data_type == all_market_data_type
            });
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    tokio::time::sleep(Duration::from_millis(250)).await;

    let mut queued_custom_count = 0_u32;

    while let Ok(event) = rx.try_recv() {
        if matches!(event, DataEvent::Data(Data::Custom(_))) {
            queued_custom_count += 1;
        }
    }

    assert_eq!(
        queued_custom_count, 0,
        "expected overlap subscription to route a single liquidation event",
    );
}

#[rstest]
#[tokio::test]
async fn test_unsubscribe_all_market_restores_specific_liquidation_streams() {
    let addr = start_data_test_server().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, mut rx) = create_test_data_client(base_url_http, base_url_ws);
    client.connect().await.unwrap();

    wait_until_async(
        || {
            let found = rx
                .try_recv()
                .is_ok_and(|e| matches!(e, DataEvent::Data(Data::Instrument(_))));
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let specific_data_type = liquidation_data_type_for_instrument(instrument_id);
    let all_market_data_type = DataType::new("BinanceFuturesLiquidation", None, None);

    client
        .subscribe(SubscribeCustomData::new(
            Some(*BINANCE_CLIENT_ID),
            None,
            specific_data_type.clone(),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();

    wait_until_async(
        || {
            let found = rx.try_recv().is_ok_and(|event| {
                let DataEvent::Data(Data::Custom(custom)) = event else {
                    return false;
                };
                custom.data_type == specific_data_type
            });
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    while rx.try_recv().is_ok() {}

    client
        .subscribe(SubscribeCustomData::new(
            Some(*BINANCE_CLIENT_ID),
            None,
            all_market_data_type.clone(),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();

    wait_until_async(
        || {
            let found = rx.try_recv().is_ok_and(|event| {
                let DataEvent::Data(Data::Custom(custom)) = event else {
                    return false;
                };
                custom.data_type == all_market_data_type
            });
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    while rx.try_recv().is_ok() {}

    client
        .unsubscribe(&UnsubscribeCustomData::new(
            Some(*BINANCE_CLIENT_ID),
            None,
            all_market_data_type,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();

    wait_until_async(
        || {
            let found = rx.try_recv().is_ok_and(|event| {
                let DataEvent::Data(Data::Custom(custom)) = event else {
                    return false;
                };
                custom.data_type == specific_data_type
            });
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;
}

#[rstest]
#[tokio::test]
async fn test_rapid_all_market_unsubscribe_does_not_route_all_market_as_specific() {
    let addr = start_data_test_server().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, mut rx) = create_test_data_client(base_url_http, base_url_ws);
    client.connect().await.unwrap();

    wait_until_async(
        || {
            let found = rx
                .try_recv()
                .is_ok_and(|e| matches!(e, DataEvent::Data(Data::Instrument(_))));
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let specific_data_type = liquidation_data_type_for_instrument(instrument_id);
    let all_market_data_type = DataType::new("BinanceFuturesLiquidation", None, None);

    client
        .subscribe(SubscribeCustomData::new(
            Some(*BINANCE_CLIENT_ID),
            None,
            specific_data_type.clone(),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();

    wait_until_async(
        || {
            let found = rx.try_recv().is_ok_and(|event| {
                let DataEvent::Data(Data::Custom(custom)) = event else {
                    return false;
                };
                custom.data_type == specific_data_type
            });
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    while rx.try_recv().is_ok() {}

    client
        .subscribe(SubscribeCustomData::new(
            Some(*BINANCE_CLIENT_ID),
            None,
            all_market_data_type.clone(),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();

    wait_until_async(
        || {
            let found = rx.try_recv().is_ok_and(|event| {
                let DataEvent::Data(Data::Custom(custom)) = event else {
                    return false;
                };

                custom
                    .data
                    .as_any()
                    .downcast_ref::<BinanceFuturesLiquidation>()
                    .is_some_and(|liq| {
                        custom.data_type == all_market_data_type
                            && liq.last_filled_qty.to_string() == "0.002"
                    })
            });
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    while rx.try_recv().is_ok() {}

    client
        .unsubscribe(&UnsubscribeCustomData::new(
            Some(*BINANCE_CLIENT_ID),
            None,
            all_market_data_type,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();

    tokio::time::sleep(Duration::from_millis(500)).await;

    let mut routed_all_market_as_specific = false;

    while let Ok(event) = rx.try_recv() {
        let DataEvent::Data(Data::Custom(custom)) = event else {
            continue;
        };
        let Some(liq) = custom
            .data
            .as_any()
            .downcast_ref::<BinanceFuturesLiquidation>()
        else {
            continue;
        };

        if custom.data_type == specific_data_type && liq.last_filled_qty.to_string() == "0.002" {
            routed_all_market_as_specific = true;
        }
    }

    assert!(
        !routed_all_market_as_specific,
        "expected transient all-market frames to keep the all-market data type",
    );
}

#[rstest]
#[tokio::test]
async fn test_unsubscribe_trades() {
    let addr = start_data_test_server().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, mut rx) = create_test_data_client(base_url_http, base_url_ws);

    client.connect().await.unwrap();

    // Drain instrument events
    wait_until_async(
        || {
            let found = rx
                .try_recv()
                .is_ok_and(|e| matches!(e, DataEvent::Data(Data::Instrument(_))));
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");

    let sub_cmd = SubscribeTrades::new(
        instrument_id,
        Some(*BINANCE_CLIENT_ID),
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );
    client.subscribe_trades(sub_cmd).unwrap();

    wait_until_async(
        || {
            let found = rx.try_recv().is_ok_and(|e| matches!(e, DataEvent::Data(_)));
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    while rx.try_recv().is_ok() {}

    let unsub_cmd = UnsubscribeTrades::new(
        instrument_id,
        Some(*BINANCE_CLIENT_ID),
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );
    let result = client.unsubscribe_trades(&unsub_cmd);
    result.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_unsubscribe_quotes() {
    let addr = start_data_test_server().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, mut rx) = create_test_data_client(base_url_http, base_url_ws);

    client.connect().await.unwrap();

    // Drain instrument events
    wait_until_async(
        || {
            let found = rx
                .try_recv()
                .is_ok_and(|e| matches!(e, DataEvent::Data(Data::Instrument(_))));
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");

    let sub_cmd = SubscribeQuotes::new(
        instrument_id,
        Some(*BINANCE_CLIENT_ID),
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );
    client.subscribe_quotes(sub_cmd).unwrap();

    wait_until_async(
        || {
            let found = rx.try_recv().is_ok_and(|e| matches!(e, DataEvent::Data(_)));
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    while rx.try_recv().is_ok() {}

    let unsub_cmd = UnsubscribeQuotes::new(
        instrument_id,
        Some(*BINANCE_CLIENT_ID),
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );
    let result = client.unsubscribe_quotes(&unsub_cmd);
    result.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_unsubscribe_custom_ticker_for_instrument_sends_stream_unsubscribe() {
    let state = DataTestServerState::default();
    let addr = start_data_test_server_with_state(state.clone()).await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, mut rx) = create_test_data_client(base_url_http, base_url_ws);
    client.connect().await.unwrap();

    wait_until_async(
        || {
            let found = rx
                .try_recv()
                .is_ok_and(|e| matches!(e, DataEvent::Data(Data::Instrument(_))));
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let data_type = ticker_data_type_for_instrument(instrument_id);
    let sub_cmd = SubscribeCustomData::new(
        Some(*BINANCE_CLIENT_ID),
        None,
        data_type.clone(),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );
    client.subscribe(sub_cmd).unwrap();

    wait_until_async(
        || {
            let found = rx
                .try_recv()
                .is_ok_and(|e| matches!(e, DataEvent::Data(Data::Custom(_))));
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    while rx.try_recv().is_ok() {}

    let unsub_cmd = UnsubscribeCustomData::new(
        Some(*BINANCE_CLIENT_ID),
        None,
        data_type,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );
    client.unsubscribe(&unsub_cmd).unwrap();

    wait_until_async(
        || {
            let found = recorded_streams_include(&state.unsubscriptions, "btcusdt@ticker");
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;
}

fn ticker_data_type_for_instrument(instrument_id: InstrumentId) -> DataType {
    let metadata = Params::new(
        [(
            "instrument_id".to_string(),
            serde_json::Value::String(instrument_id.to_string()),
        )]
        .into(),
    );
    DataType::new(
        "BinanceFuturesTicker",
        Some(metadata),
        Some(instrument_id.to_string()),
    )
}

fn recorded_streams_include(records: &Arc<Mutex<Vec<Vec<String>>>>, stream: &str) -> bool {
    records
        .lock()
        .iter()
        .any(|streams| streams.iter().any(|recorded| recorded == stream))
}

fn recorded_stream_count(records: &Arc<Mutex<Vec<Vec<String>>>>, stream: &str) -> usize {
    records
        .lock()
        .iter()
        .flatten()
        .filter(|recorded| *recorded == stream)
        .count()
}

fn ticker_stream_payload() -> serde_json::Value {
    json!({
        "e": "24hrTicker",
        "E": 1_700_000_000_000_i64,
        "s": "BTCUSDT",
        "p": "-100.10000000",
        "P": "-0.200",
        "w": "50050.25000000",
        "c": "50000.10000000",
        "Q": "0.010",
        "o": "50100.20000000",
        "h": "50200.30000000",
        "l": "49900.40000000",
        "v": "1234.567",
        "q": "61734567.89000000",
        "O": 1_699_913_600_000_i64,
        "C": 1_700_000_000_000_i64,
        "F": 100,
        "L": 200,
        "n": 101
    })
}

#[rstest]
#[tokio::test]
async fn test_unsubscribe_custom_liquidations_for_instrument() {
    let addr = start_data_test_server().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, mut rx) = create_test_data_client(base_url_http, base_url_ws);
    client.connect().await.unwrap();

    wait_until_async(
        || {
            let found = rx
                .try_recv()
                .is_ok_and(|e| matches!(e, DataEvent::Data(Data::Instrument(_))));
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let data_type = liquidation_data_type_for_instrument(instrument_id);
    let sub_cmd = SubscribeCustomData::new(
        Some(*BINANCE_CLIENT_ID),
        None,
        data_type.clone(),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );
    client.subscribe(sub_cmd).unwrap();

    wait_until_async(
        || {
            let found = rx
                .try_recv()
                .is_ok_and(|e| matches!(e, DataEvent::Data(Data::Custom(_))));
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    while rx.try_recv().is_ok() {}

    let unsub_cmd = UnsubscribeCustomData::new(
        Some(*BINANCE_CLIENT_ID),
        None,
        data_type,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );
    client.unsubscribe(&unsub_cmd).unwrap();
}

#[rstest]
#[tokio::test]
async fn test_unsubscribe_custom_liquidations_all_market() {
    let addr = start_data_test_server().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, mut rx) = create_test_data_client(base_url_http, base_url_ws);
    client.connect().await.unwrap();

    wait_until_async(
        || {
            let found = rx
                .try_recv()
                .is_ok_and(|e| matches!(e, DataEvent::Data(Data::Instrument(_))));
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    while rx.try_recv().is_ok() {}

    let data_type = DataType::new("BinanceFuturesLiquidation", None, None);
    let sub_cmd = SubscribeCustomData::new(
        Some(*BINANCE_CLIENT_ID),
        None,
        data_type.clone(),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );
    client.subscribe(sub_cmd).unwrap();

    wait_until_async(
        || {
            let found = rx
                .try_recv()
                .is_ok_and(|e| matches!(e, DataEvent::Data(Data::Custom(_))));
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    while rx.try_recv().is_ok() {}

    let unsub_cmd = UnsubscribeCustomData::new(
        Some(*BINANCE_CLIENT_ID),
        None,
        data_type,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );
    client.unsubscribe(&unsub_cmd).unwrap();
}

#[rstest]
#[tokio::test]
async fn test_connect_disconnect_reconnect() {
    let addr = start_data_test_server().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, mut rx) = create_test_data_client(base_url_http, base_url_ws);

    client.connect().await.unwrap();
    assert!(client.is_connected());

    // Drain instrument events
    wait_until_async(
        || {
            let found = rx
                .try_recv()
                .is_ok_and(|e| matches!(e, DataEvent::Data(Data::Instrument(_))));
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    client.disconnect().await.unwrap();
    assert!(!client.is_connected());

    // Reconnect
    client.connect().await.unwrap();
    assert!(client.is_connected());

    // Should emit instruments again on reconnect
    wait_until_async(
        || {
            let found = rx
                .try_recv()
                .is_ok_and(|e| matches!(e, DataEvent::Data(Data::Instrument(_))));
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;
}

#[rstest]
#[tokio::test]
async fn test_subscribe_trades_and_quotes_simultaneously() {
    let addr = start_data_test_server().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, mut rx) = create_test_data_client(base_url_http, base_url_ws);

    client.connect().await.unwrap();

    // Drain instrument events
    wait_until_async(
        || {
            let found = rx
                .try_recv()
                .is_ok_and(|e| matches!(e, DataEvent::Data(Data::Instrument(_))));
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");

    let trades_cmd = SubscribeTrades::new(
        instrument_id,
        Some(*BINANCE_CLIENT_ID),
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );
    let quotes_cmd = SubscribeQuotes::new(
        instrument_id,
        Some(*BINANCE_CLIENT_ID),
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    client.subscribe_trades(trades_cmd).unwrap();
    client.subscribe_quotes(quotes_cmd).unwrap();

    let mut data_count = 0;
    wait_until_async(
        || {
            while rx.try_recv().is_ok_and(|e| matches!(e, DataEvent::Data(_))) {
                data_count += 1;
            }
            async move { data_count >= 2 }
        },
        Duration::from_secs(5),
    )
    .await;
}

fn expected_l1_deltas(quote: QuoteTick, sequence: u64) -> OrderBookDeltas {
    let bid = OrderBookDelta::new(
        quote.instrument_id,
        BookAction::Update,
        BookOrder::new(OrderSide::Buy, quote.bid_price, quote.bid_size, 0),
        RecordFlag::F_MBP as u8,
        sequence,
        quote.ts_event,
        quote.ts_init,
    );
    let ask = OrderBookDelta::new(
        quote.instrument_id,
        BookAction::Update,
        BookOrder::new(OrderSide::Sell, quote.ask_price, quote.ask_size, 0),
        RecordFlag::F_MBP as u8 | RecordFlag::F_LAST as u8,
        sequence,
        quote.ts_event,
        quote.ts_init,
    );

    OrderBookDeltas::new(quote.instrument_id, vec![bid, ask])
}

#[rstest]
#[tokio::test]
async fn test_subscribe_instrument_status_replays_scheduled_delisting() {
    let (request_tx, mut requests) = tokio::sync::mpsc::unbounded_channel();

    let addr = start_data_test_server_with_state(DataTestServerState {
        exchange_info_requests: Some(request_tx),
        ..Default::default()
    })
    .await;

    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);

    let config = BinanceDataClientConfig {
        base_url_http: Some(format!("http://{addr}")),
        base_url_ws: Some(format!("ws://{addr}/ws")),
        product_type: BinanceProductType::UsdM,
        instrument_status_poll_secs: 0,
        update_instruments_interval_mins: 0,
        ..Default::default()
    };

    let mut client =
        BinanceFuturesDataClient::new(*BINANCE_CLIENT_ID, config, BinanceProductType::UsdM)
            .unwrap();

    let mut info = load_fixture("exchange_info_usdm.json");
    info["symbols"][0]["deliveryDate"] = json!(1_793_178_000_000_i64);

    let serve_initial = async {
        let request = tokio::time::timeout(Duration::from_secs(5), requests.recv())
            .await
            .unwrap()
            .unwrap();
        request.send(json_response(&info)).unwrap();
    };

    let (connected, ()) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(5), client.connect()),
        serve_initial,
    );
    connected.unwrap().unwrap();

    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let mut definitions = 0;

    while let Ok(event) = events.try_recv() {
        match event {
            DataEvent::Data(Data::InstrumentStatus(status)) => {
                panic!("Unexpected status before subscribing: {status:?}");
            }
            DataEvent::Data(Data::Instrument(instrument)) if instrument.id() == instrument_id => {
                definitions += 1;
            }
            _ => {}
        }
    }

    assert_eq!(definitions, 1);

    let cmd = SubscribeInstrumentStatus::new(
        instrument_id,
        Some(*BINANCE_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    client.subscribe_instrument_status(cmd).unwrap();

    let event = recv_data(&mut events, Duration::from_secs(5)).await;
    client.disconnect().await.unwrap();

    let Some(Data::InstrumentStatus(status)) = event else {
        panic!("Expected an instrument status event, was {event:?}");
    };

    let expected = InstrumentStatus::new(
        instrument_id,
        MarketStatusAction::PreClose,
        status.ts_event,
        status.ts_event,
        None,
        None,
        Some(true),
        None,
        None,
    );

    assert_eq!(status, expected);
}

#[rstest]
#[case::usd_single(BinanceProductType::UsdM, "BTCUSDT-PERP.BINANCE", false, false, false)]
#[case::coin_single(
    BinanceProductType::CoinM,
    "BTCUSD_260925.BINANCE",
    false,
    false,
    false
)]
#[case::usd_bulk(BinanceProductType::UsdM, "BTCUSDT-PERP.BINANCE", true, false, false)]
#[case::coin_bulk(BinanceProductType::CoinM, "BTCUSD_260925.BINANCE", true, false, false)]
#[case::usd_bulk_start_bounded(BinanceProductType::UsdM, "BTCUSDT-PERP.BINANCE", true, true, false)]
#[case::coin_bulk_end_bounded(
    BinanceProductType::CoinM,
    "BTCUSD_260925.BINANCE",
    true,
    false,
    true
)]
#[case::usd_start_bounded(BinanceProductType::UsdM, "BTCUSDT-PERP.BINANCE", false, true, false)]
#[case::coin_end_bounded(BinanceProductType::CoinM, "BTCUSD_260925.BINANCE", false, false, true)]
#[tokio::test]
async fn test_instrument_request_publication(
    #[case] product_type: BinanceProductType,
    #[case] requested: &str,
    #[case] bulk: bool,
    #[case] has_start: bool,
    #[case] has_end: bool,
) {
    let addr = start_data_test_server().await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);

    let id = InstrumentId::from(requested);

    let config = BinanceDataClientConfig {
        base_url_http: Some(format!("http://{addr}")),
        base_url_ws: Some(format!("ws://{addr}/ws")),
        product_type,
        instrument_status_poll_secs: 0,
        update_instruments_interval_mins: 0,
        instrument_provider: BinanceInstrumentProviderConfig {
            load_all: false,
            load_ids: bulk.then(|| vec![id.to_string()]),
            ..Default::default()
        },
        ..Default::default()
    };

    let mut client =
        BinanceFuturesDataClient::new(*BINANCE_CLIENT_ID, config, product_type).unwrap();
    let request_id = UUID4::new();
    let start = has_start.then(|| "2263-01-01T00:00:00Z".parse().unwrap());
    let end = has_end.then(|| "2025-01-01T00:00:00Z".parse().unwrap());
    let bounded = start.is_some() || end.is_some();
    let client_id = ClientId::from("BULK-TEST");
    let params = Params::new([("probe".to_owned(), json!("futures"))].into());

    if bulk {
        client
            .request_instruments(RequestInstruments::new(
                start,
                end,
                Some(client_id),
                DataClient::venue(&client),
                request_id,
                UnixNanos::default(),
                Some(params.clone()),
            ))
            .unwrap();
    } else {
        client
            .request_instrument(RequestInstrument::new(
                id,
                start,
                end,
                Some(*BINANCE_CLIENT_ID),
                request_id,
                UnixNanos::default(),
                None,
            ))
            .unwrap();
    }

    let published = if bounded {
        None
    } else {
        let Some(DataEvent::Data(Data::Instrument(published))) =
            tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .unwrap()
        else {
            panic!("expected instrument update before the response");
        };

        Some(published)
    };

    let returned = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap();

    let (correlation_id, returned) = match returned {
        Some(DataEvent::Response(DataResponse::Instrument(response))) if !bulk => {
            assert_eq!(response.instrument_id, id);
            assert_eq!(response.client_id, *BINANCE_CLIENT_ID);
            assert_eq!(
                response.start,
                has_start.then(|| UnixNanos::from(9_246_182_400_000_000_000_u64))
            );
            assert_eq!(
                response.end,
                has_end.then(|| UnixNanos::from(1_735_689_600_000_000_000_u64))
            );
            (response.correlation_id, response.data)
        }
        Some(DataEvent::Response(DataResponse::Instruments(response))) if bulk => {
            assert_eq!(response.client_id, client_id);
            assert_eq!(response.venue, *BINANCE_VENUE);
            assert_eq!(
                response.start,
                has_start.then(|| UnixNanos::from(9_246_182_400_000_000_000_u64))
            );
            assert_eq!(
                response.end,
                has_end.then(|| UnixNanos::from(1_735_689_600_000_000_000_u64))
            );
            assert_eq!(response.params, Some(params));
            let [instrument]: [_; 1] = response.data.try_into().unwrap();
            assert!(response.ts_init >= instrument.ts_init());
            (response.correlation_id, instrument)
        }
        other => panic!("expected instrument response, was {other:?}"),
    };

    assert_eq!(correlation_id, request_id);
    assert_eq!(returned.id(), id);

    let (price_precision, size_increment) = if product_type == BinanceProductType::UsdM {
        (2, dec!(0.001))
    } else {
        (1, dec!(1))
    };

    assert_eq!(returned.price_precision(), price_precision);
    assert_eq!(returned.price_increment().as_decimal(), dec!(0.1));
    assert_eq!(returned.size_increment().as_decimal(), size_increment);
    assert_eq!(
        returned.min_quantity().unwrap().as_decimal(),
        size_increment
    );

    client.disconnect().await.unwrap();
    let instruments = client.instruments.load();
    let raw_symbol = returned.raw_symbol();
    let raw_cache = client.http_client.instruments_cache();
    let reconciled = client.http_client.instrument_reconciliation(&id);
    let ws = client.ws_client.get_instrument(raw_symbol.as_str());
    let ws_public = client.ws_public_client.get_instrument(raw_symbol.as_str());

    if let Some(published) = published {
        assert_eq!(raw_cache.get(&raw_symbol.inner()).unwrap().id(), id);

        for cached in [
            &published,
            instruments.get(&id).unwrap(),
            reconciled.as_ref().unwrap(),
            ws.as_ref().unwrap(),
            ws_public.as_ref().unwrap(),
        ] {
            assert!(cached.same_definition(&returned));
            assert_eq!(cached.ts_init(), returned.ts_init());
        }
    } else {
        assert!(raw_cache.get(&raw_symbol.inner()).is_none());
        assert!(instruments.get(&id).is_none());
        assert!(reconciled.is_none());
        assert!(ws.is_none());
        assert!(ws_public.is_none());
    }

    assert!(matches!(
        rx.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
}

#[rstest]
#[case::fetch(
    (StatusCode::BAD_REQUEST, axum::Json(json!({"code": -1121, "msg": "exchange info unavailable"}))).into_response(),
    "Binance error -1121 (HTTP 400): exchange info unavailable"
)]
#[case::decode(json_response(&json!({})), "JSON error: missing field")]
#[tokio::test]
async fn test_bulk_instrument_request_fails(
    #[values(BinanceProductType::UsdM, BinanceProductType::CoinM)] product_type: BinanceProductType,
    #[case] reply: Response,
    #[case] cause: &str,
) {
    let (request_tx, mut requests) = tokio::sync::mpsc::unbounded_channel();

    let addr = start_data_test_server_with_state(DataTestServerState {
        exchange_info_requests: Some(request_tx),
        ..Default::default()
    })
    .await;

    let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(sender);

    let mut client = BinanceFuturesDataClient::new(
        *BINANCE_CLIENT_ID,
        BinanceDataClientConfig {
            base_url_http: Some(format!("http://{addr}")),
            product_type,
            ..Default::default()
        },
        product_type,
    )
    .unwrap();

    let request_id = UUID4::new();

    client
        .request_instruments(RequestInstruments::new(
            None,
            None,
            None,
            Some(*BINANCE_VENUE),
            request_id,
            UnixNanos::default(),
            None,
        ))
        .unwrap();

    let request = tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await
        .unwrap()
        .unwrap();
    request.send(reply).unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .unwrap();
    client.disconnect().await.unwrap();

    let Some(DataEvent::RequestFailed(failure)) = event else {
        panic!("expected a bulk instrument request failure, was {event:?}");
    };

    assert_eq!(failure.request_id, request_id);
    assert!(failure.response.is_none());
    assert!(
        failure.reason.starts_with(&format!(
            "failed to fetch Binance Futures instruments: {cause}"
        )),
        "{failure:?}"
    );
    assert_eq!(
        events.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty
    );
}

#[rstest]
#[tokio::test]
async fn test_bulk_instrument_request_returns_empty_selection(
    #[values(BinanceProductType::UsdM, BinanceProductType::CoinM)] product_type: BinanceProductType,
) {
    let addr = start_data_test_server().await;
    let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(sender);

    let mut client = BinanceFuturesDataClient::new(
        *BINANCE_CLIENT_ID,
        BinanceDataClientConfig {
            base_url_http: Some(format!("http://{addr}")),
            product_type,
            instrument_provider: BinanceInstrumentProviderConfig {
                load_all: false,
                ..Default::default()
            },
            ..Default::default()
        },
        product_type,
    )
    .unwrap();

    let request_id = UUID4::new();

    client
        .request_instruments(RequestInstruments::new(
            None,
            None,
            None,
            Some(*BINANCE_VENUE),
            request_id,
            UnixNanos::default(),
            None,
        ))
        .unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .unwrap();
    client.disconnect().await.unwrap();

    let Some(DataEvent::Response(DataResponse::Instruments(response))) = event else {
        panic!("expected an empty instruments response, was {event:?}");
    };

    assert_eq!(response.correlation_id, request_id);
    assert_eq!(response.client_id, *BINANCE_CLIENT_ID);
    assert_eq!(response.venue, *BINANCE_VENUE);
    assert!(response.data.is_empty());
    assert_eq!(
        events.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty
    );
}

#[rstest]
#[case::usd(BinanceProductType::UsdM, "exchange_info_usdm.json")]
#[case::coin(BinanceProductType::CoinM, "exchange_info_delivery_coinm.json")]
#[tokio::test]
async fn test_shutdown_cancels_bulk_instrument_requests(
    #[case] product_type: BinanceProductType,
    #[case] fixture: &str,
    #[values(true, false)] reset: bool,
) {
    let (request_tx, mut requests) = tokio::sync::mpsc::unbounded_channel();

    let addr = start_data_test_server_with_state(DataTestServerState {
        exchange_info_requests: Some(request_tx),
        ..Default::default()
    })
    .await;

    let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(sender);

    let mut client = BinanceFuturesDataClient::new(
        *BINANCE_CLIENT_ID,
        BinanceDataClientConfig {
            base_url_http: Some(format!("http://{addr}")),
            product_type,
            ..Default::default()
        },
        product_type,
    )
    .unwrap();

    let request = |id| {
        RequestInstruments::new(
            None,
            None,
            None,
            Some(*BINANCE_VENUE),
            id,
            UnixNanos::default(),
            None,
        )
    };

    let in_flight = UUID4::new();
    let queued = UUID4::new();

    client.request_instruments(request(in_flight)).unwrap();
    let blocked = tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await
        .unwrap()
        .unwrap();
    client.request_instruments(request(queued)).unwrap();

    if reset {
        client.reset().unwrap();
    } else {
        client.stop().unwrap();
    }

    let admission = client.request_instruments(request(UUID4::new()));
    let mut pending = AHashSet::from([in_flight, queued]);
    while !pending.is_empty() {
        let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .unwrap();

        let Some(DataEvent::RequestFailed(failure)) = event else {
            panic!("expected the cancelled instrument request to fail");
        };

        assert!(
            pending.remove(&failure.request_id),
            "unexpected {failure:?}"
        );
        assert_eq!(failure.reason, "Binance instrument request cancelled");
        assert!(failure.response.is_none());
    }

    let _ = blocked.send(json_response(&load_fixture(fixture)));
    client.disconnect().await.unwrap();

    assert_eq!(
        admission.unwrap_err().to_string(),
        "task group admission is closed",
    );
    assert!(client.instruments.load().is_empty());
    assert!(client.http_client.instruments_cache().is_empty());
    assert_eq!(
        requests.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty
    );
    assert_eq!(
        events.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty
    );
}

#[rstest]
#[case::wrong_contract(BinanceProductType::UsdM, "BTCUSDT-PERP.BINANCE", "exchange_info_usdm.json", "/symbols/0/contractType", json!("CURRENT_QUARTER"), "contract type does not match")]
#[case::zero_step_size(BinanceProductType::UsdM, "BTCUSDT-PERP.BINANCE", "exchange_info_usdm.json", "/symbols/0/filters/1/stepSize", json!("0"), "size_increment")]
#[case::negative_contract_size(BinanceProductType::CoinM, "BTCUSD_260925.BINANCE", "exchange_info_delivery_coinm.json", "/symbols/0/contractSize", json!(-1), "COIN-M contractSize")]
#[case::malformed_notional(BinanceProductType::UsdM, "BTCUSDT-PERP.BINANCE", "exchange_info_usdm.json", "/symbols/0/filters/2/notional", json!("invalid"), "Invalid Futures MIN_NOTIONAL")]
#[case::unrepresentable_notional(BinanceProductType::UsdM, "BTCUSDT-PERP.BINANCE", "exchange_info_usdm.json", "/symbols/0/filters/2/notional", json!("1e100"), "Invalid Futures MIN_NOTIONAL")]
#[case::out_of_range_notional(BinanceProductType::UsdM, "BTCUSDT-PERP.BINANCE", "exchange_info_usdm.json", "/symbols/0/filters/2/notional", json!("17014118346047"), "Invalid Futures MIN_NOTIONAL")]
#[tokio::test]
async fn test_instrument_request_rejects_malformed_definition(
    #[case] product_type: BinanceProductType,
    #[case] requested: &str,
    #[case] fixture: &str,
    #[case] path: &str,
    #[case] value: serde_json::Value,
    #[case] expected_reason: &str,
) {
    let (request_tx, mut requests) = tokio::sync::mpsc::unbounded_channel();

    let addr = start_data_test_server_with_state(DataTestServerState {
        exchange_info_requests: Some(request_tx),
        ..Default::default()
    })
    .await;

    let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(sender);

    let mut client = BinanceFuturesDataClient::new(
        *BINANCE_CLIENT_ID,
        BinanceDataClientConfig {
            base_url_http: Some(format!("http://{addr}")),
            product_type,
            instrument_provider: BinanceInstrumentProviderConfig {
                load_all: false,
                ..Default::default()
            },
            ..Default::default()
        },
        product_type,
    )
    .unwrap();

    let instrument_id = InstrumentId::from(requested);
    let request_id = UUID4::new();
    client
        .request_instrument(RequestInstrument::new(
            instrument_id,
            None,
            None,
            Some(*BINANCE_CLIENT_ID),
            request_id,
            UnixNanos::default(),
            None,
        ))
        .unwrap();

    let request = tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await
        .unwrap()
        .unwrap();
    let mut info = load_fixture(fixture);
    *info.pointer_mut(path).unwrap() = value;
    request.send(json_response(&info)).unwrap();

    let Some(DataEvent::RequestFailed(failure)) =
        tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .unwrap()
    else {
        panic!("expected malformed definition to fail the request");
    };

    assert_eq!(failure.request_id, request_id);
    assert!(
        failure.reason.contains(expected_reason),
        "{}",
        failure.reason
    );
    assert!(failure.response.is_none());
    client.disconnect().await.unwrap();
    assert!(client.http_client.instruments_cache().is_empty());
    assert!(
        client
            .http_client
            .instrument_reconciliation(&instrument_id)
            .is_none()
    );
    assert!(client.instruments.load().is_empty());
    assert!(matches!(
        events.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn test_instrument_request_refreshes_cached_definition() {
    let (request_tx, mut requests) = tokio::sync::mpsc::unbounded_channel();

    let addr = start_data_test_server_with_state(DataTestServerState {
        exchange_info_requests: Some(request_tx),
        ..Default::default()
    })
    .await;

    let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(sender);

    let product_type = BinanceProductType::UsdM;

    let mut client = BinanceFuturesDataClient::new(
        *BINANCE_CLIENT_ID,
        BinanceDataClientConfig {
            base_url_http: Some(format!("http://{addr}")),
            product_type,
            instrument_provider: BinanceInstrumentProviderConfig {
                load_all: false,
                ..Default::default()
            },
            ..Default::default()
        },
        product_type,
    )
    .unwrap();

    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let raw_symbol = Ustr::from("BTCUSDT");
    let mut info = load_fixture("exchange_info_usdm.json");

    for (tick_size, precision) in [("0.10", 2), ("0.125", 3)] {
        let request_id = UUID4::new();
        client
            .request_instrument(RequestInstrument::new(
                instrument_id,
                None,
                None,
                Some(*BINANCE_CLIENT_ID),
                request_id,
                UnixNanos::default(),
                None,
            ))
            .unwrap();
        let exchange_info = tokio::time::timeout(Duration::from_secs(5), requests.recv())
            .await
            .unwrap()
            .unwrap();
        info["symbols"][0]["pricePrecision"] = json!(precision);
        info["symbols"][0]["filters"][0]["tickSize"] = json!(tick_size);
        exchange_info.send(json_response(&info)).unwrap();

        let Some(DataEvent::Data(Data::Instrument(published))) =
            tokio::time::timeout(Duration::from_secs(5), events.recv())
                .await
                .unwrap()
        else {
            panic!("expected updated instrument publication");
        };

        let Some(DataEvent::Response(DataResponse::Instrument(response))) =
            tokio::time::timeout(Duration::from_secs(5), events.recv())
                .await
                .unwrap()
        else {
            panic!("expected updated instrument response");
        };

        let raw_cache = client.http_client.instruments_cache();
        let data_cache = client.instruments.load();
        let reconciled = client
            .http_client
            .instrument_reconciliation(&instrument_id)
            .unwrap();
        let ws = client
            .ws_client
            .get_instrument(raw_symbol.as_str())
            .unwrap();
        let ws_public = client
            .ws_public_client
            .get_instrument(raw_symbol.as_str())
            .unwrap();

        assert_eq!(published.id(), instrument_id);
        assert_eq!(published.price_precision(), precision);
        assert_eq!(published.price_increment().to_string(), tick_size);
        assert_eq!(response.instrument_id, instrument_id);
        assert_eq!(response.correlation_id, request_id);
        assert_eq!(
            raw_cache.get(&raw_symbol).unwrap().precisions().unwrap(),
            (precision, 3)
        );

        for cached in [
            &response.data,
            data_cache.get(&instrument_id).unwrap(),
            &reconciled,
            &ws,
            &ws_public,
        ] {
            assert!(cached.same_definition(&published));
            assert_eq!(cached.ts_init(), published.ts_init());
        }
    }

    client.disconnect().await.unwrap();
    assert!(matches!(
        events.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
}

#[rstest]
#[case::success(false)]
#[case::cancelled(true)]
#[tokio::test]
async fn test_instrument_request_preserves_cached_definitions(#[case] cancelled: bool) {
    let (request_tx, mut requests) = tokio::sync::mpsc::unbounded_channel();

    let addr = start_data_test_server_with_state(DataTestServerState {
        exchange_info_requests: Some(request_tx),
        ..Default::default()
    })
    .await;

    let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(sender);

    let product_type = BinanceProductType::UsdM;

    let mut client = BinanceFuturesDataClient::new(
        *BINANCE_CLIENT_ID,
        BinanceDataClientConfig {
            base_url_http: Some(format!("http://{addr}")),
            product_type,
            instrument_provider: BinanceInstrumentProviderConfig {
                load_all: false,
                ..Default::default()
            },
            ..Default::default()
        },
        product_type,
    )
    .unwrap();

    let request = |id, request_id| {
        RequestInstrument::new(
            id,
            None,
            None,
            Some(*BINANCE_CLIENT_ID),
            request_id,
            UnixNanos::default(),
            None,
        )
    };

    let delivery_id = InstrumentId::from("BTCUSDT_260925.BINANCE");
    let delivery_request_id = UUID4::new();
    client
        .request_instrument(request(delivery_id, delivery_request_id))
        .unwrap();
    let first = tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await
        .unwrap()
        .unwrap();
    let mut info = load_fixture("exchange_info_usdm.json");
    first.send(json_response(&info)).unwrap();

    let Some(DataEvent::Data(Data::Instrument(delivery))) =
        tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .unwrap()
    else {
        panic!("expected delivery instrument publication");
    };

    let Some(DataEvent::Response(DataResponse::Instrument(delivery_response))) =
        tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .unwrap()
    else {
        panic!("expected delivery instrument response");
    };

    assert_eq!(delivery.id(), delivery_id);
    assert_eq!(delivery_response.correlation_id, delivery_request_id);

    let perpetual_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let perpetual_request_id = UUID4::new();
    client
        .request_instrument(request(perpetual_id, perpetual_request_id))
        .unwrap();
    let second = tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await
        .unwrap()
        .unwrap();
    info["symbols"].as_array_mut().unwrap().truncate(1);

    if cancelled {
        client.reset().unwrap();
    }

    let _ = second.send(json_response(&info));

    let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .unwrap();

    if cancelled {
        let Some(DataEvent::RequestFailed(failure)) = event else {
            panic!("expected cancelled perpetual request to fail");
        };

        assert_eq!(failure.request_id, perpetual_request_id);
        assert_eq!(failure.reason, "Binance instrument request cancelled");
        assert!(failure.response.is_none());
    } else {
        let Some(DataEvent::Data(Data::Instrument(perpetual))) = event else {
            panic!("expected perpetual instrument publication");
        };

        let Some(DataEvent::Response(DataResponse::Instrument(response))) =
            tokio::time::timeout(Duration::from_secs(5), events.recv())
                .await
                .unwrap()
        else {
            panic!("expected perpetual instrument response");
        };

        assert_eq!(perpetual.id(), perpetual_id);
        assert_eq!(response.correlation_id, perpetual_request_id);
        assert!(response.data.same_definition(&perpetual));
    }

    client.disconnect().await.unwrap();
    let raw_cache = client.http_client.instruments_cache();
    let raw_symbol = delivery.raw_symbol();
    let raw_delivery = raw_cache.get(&raw_symbol.inner()).unwrap();
    assert_eq!(raw_delivery.id(), delivery_id);
    assert_eq!(raw_delivery.precisions().unwrap(), (1, 3));
    let data_cache = client.instruments.load();
    let reconciled = client
        .http_client
        .instrument_reconciliation(&delivery_id)
        .unwrap();
    let ws = client
        .ws_client
        .get_instrument(raw_symbol.as_str())
        .unwrap();
    let ws_public = client
        .ws_public_client
        .get_instrument(raw_symbol.as_str())
        .unwrap();

    for cached in [
        data_cache.get(&delivery_id).unwrap(),
        &reconciled,
        &ws,
        &ws_public,
    ] {
        assert!(cached.same_definition(&delivery));
        assert_eq!(cached.ts_init(), delivery.ts_init());
    }

    assert_eq!(
        client
            .http_client
            .instrument_reconciliation(&perpetual_id)
            .is_some(),
        !cancelled
    );
    assert_eq!(data_cache.get(&perpetual_id).is_some(), !cancelled);
    assert_eq!(raw_cache.contains_key(&Ustr::from("BTCUSDT")), !cancelled);
    assert_eq!(
        client.ws_client.get_instrument("BTCUSDT").is_some(),
        !cancelled
    );
    assert_eq!(
        client.ws_public_client.get_instrument("BTCUSDT").is_some(),
        !cancelled
    );
    assert!(matches!(
        events.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
}

#[rstest]
#[case::poll_first(true)]
#[case::refresh_first(false)]
#[tokio::test]
async fn test_instrument_status_updates_do_not_overlap(#[case] poll_first: bool) {
    let (request_tx, mut requests) = tokio::sync::mpsc::unbounded_channel();

    let addr = start_data_test_server_with_state(DataTestServerState {
        exchange_info_requests: Some(request_tx),
        ..Default::default()
    })
    .await;

    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);

    let config = BinanceDataClientConfig {
        base_url_http: Some(format!("http://{addr}")),
        base_url_ws: Some(format!("ws://{addr}/ws")),
        product_type: BinanceProductType::UsdM,
        instrument_status_poll_secs: 0,
        update_instruments_interval_mins: 0,
        ..Default::default()
    };

    let mut client =
        BinanceFuturesDataClient::new(*BINANCE_CLIENT_ID, config, BinanceProductType::UsdM)
            .unwrap();

    let response = |symbol: &str, base: &str, halt: bool| {
        let mut info = load_fixture("exchange_info_usdm.json");
        let mut instrument = info["symbols"][0].clone();
        instrument["symbol"] = json!(symbol);
        instrument["pair"] = json!(symbol);
        instrument["baseAsset"] = json!(base);
        instrument["status"] = json!(if halt { "HALT" } else { "TRADING" });
        info["symbols"] = json!([instrument]);
        json_response(&info)
    };

    let serve_initial = async {
        let request = tokio::time::timeout(Duration::from_secs(5), requests.recv())
            .await
            .unwrap()
            .unwrap();
        request.send(response("BTCUSDT", "BTC", false)).unwrap();
    };

    let mut previous_non_trading = None;
    let refresh = BinanceFuturesDataClient::refresh_instrument_cache(
        &client.http_client,
        &client.config.instrument_provider,
        &client.instruments,
        &client.funding_intervals,
        &client.status_cache,
        &client.instrument_update_lock,
        (&client.instrument_publish_lock, &client.cancellation_token),
        &client.ws_client,
        &client.ws_public_client,
        &client.data_sender,
        client.clock,
        &mut previous_non_trading,
    );
    let (refreshed, ()) = tokio::join!(refresh, serve_initial);
    refreshed.unwrap();

    let poll_secs = if poll_first { 59 } else { 61 };
    client.config.instrument_status_poll_secs = poll_secs;
    client.config.update_instruments_interval_mins = 1;
    let mut timers = tokio::task::JoinSet::new();
    spawn_instrument_timer(&mut timers, client.instrument_status_poll().unwrap()).await;
    spawn_instrument_timer(
        &mut timers,
        client.instrument_refresh(previous_non_trading).unwrap(),
    )
    .await;
    advance_instrument_clock(Duration::from_secs(poll_secs.min(60))).await;

    let blocked = tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await
        .unwrap()
        .unwrap();

    let request_id = UUID4::new();

    if !poll_first {
        client
            .request_instruments(RequestInstruments::new(
                None,
                None,
                Some(*BINANCE_CLIENT_ID),
                DataClient::venue(&client),
                request_id,
                UnixNanos::default(),
                None,
            ))
            .unwrap();
    }

    // Hold the older response through the other task's next scheduled update
    advance_instrument_clock(Duration::from_secs(2)).await;
    let overlapping = tokio::time::timeout(Duration::from_millis(100), requests.recv()).await;
    assert!(overlapping.is_err(), "overlapping exchange info request");

    blocked.send(response("BTCUSDT", "BTC", true)).unwrap();

    let eth_snapshot = || response("ETHUSDT", "ETH", false);
    publish_instrument_snapshots(
        &mut requests,
        &client.instrument_update_lock,
        if poll_first { 1 } else { 2 },
        eth_snapshot,
    )
    .await;

    advance_instrument_clock(Duration::from_secs(62)).await;
    publish_instrument_snapshots(
        &mut requests,
        &client.instrument_update_lock,
        2,
        eth_snapshot,
    )
    .await;

    tokio::select! {
        result = client.disconnect() => result.unwrap(),
        () = async {
            while let Some(request) = requests.recv().await {
                let _ = request.send(response("ETHUSDT", "ETH", false));
            }
        } => panic!("exchange info request channel closed before disconnect"),
    }

    let btc = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let eth = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let mut statuses = Vec::new();
    let mut instruments = Vec::new();
    let mut instrument_responses = Vec::new();

    while let Ok(event) = events.try_recv() {
        match event {
            DataEvent::Data(Data::InstrumentStatus(status)) => statuses.push(status),
            DataEvent::Data(Data::Instrument(instrument)) => instruments.push(instrument.id()),
            DataEvent::Response(DataResponse::Instruments(response)) => {
                instrument_responses.push((response.correlation_id, response.data[0].id()));
            }
            _ => {}
        }
    }

    let mut changes = [
        (btc, MarketStatusAction::Halt),
        (eth, MarketStatusAction::Trading),
        (btc, MarketStatusAction::NotAvailableForTrading),
    ];

    assert_eq!(statuses.len(), 3);

    // The poll may remove BTC before the explicit request adds ETH to the instrument cache
    if !poll_first && statuses[1].instrument_id == btc {
        changes.swap(1, 2);
    }

    let expected = changes
        .into_iter()
        .zip(&statuses)
        .map(|((id, action), status)| {
            InstrumentStatus::new(
                id,
                action,
                status.ts_event,
                status.ts_event,
                None,
                None,
                Some(action == MarketStatusAction::Trading),
                None,
                None,
            )
        })
        .collect::<Vec<_>>();

    assert_eq!(statuses, expected);
    assert!(instruments.len() >= 2);
    assert_eq!(instruments[0], btc);
    assert!(instruments[1..].iter().all(|id| *id == eth));

    let expected_responses = if poll_first {
        vec![]
    } else {
        vec![(request_id, eth)]
    };

    assert_eq!(instrument_responses, expected_responses);
}

#[rstest]
#[case::depth_first(true)]
#[case::deltas_first(false)]
#[tokio::test]
async fn test_subscribe_book_depth_shares_stream_with_deltas(#[case] depth_first: bool) {
    let state = DataTestServerState::default();
    let subscriptions = state.subscriptions.clone();
    let unsubscriptions = state.unsubscriptions.clone();
    let addr = start_data_test_server_with_state(state).await;
    let (mut client, mut rx) =
        create_test_data_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}
    let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");

    let depth_cmd = SubscribeBookDepth::new(
        instrument_id,
        BookType::L2_MBP,
        Some(*BINANCE_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        NonZeroUsize::new(1),
        false,
        None,
        None,
    );
    client.subscribe_book_depth(depth_cmd).unwrap();
    client
        .subscribe_book_deltas(SubscribeBookDeltas::new(
            instrument_id,
            BookType::L2_MBP,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            NonZeroUsize::new(20),
            false,
            None,
            None,
        ))
        .unwrap();

    let Data::BookDepth(depth) = recv_data(&mut rx, Duration::from_secs(5)).await.unwrap() else {
        panic!("Expected native depth snapshot");
    };

    let Data::BookDeltas(deltas) = recv_data(&mut rx, Duration::from_secs(5)).await.unwrap() else {
        panic!("Expected companion snapshot deltas");
    };

    let unsub_depth = UnsubscribeBookDepth::new(
        instrument_id,
        Some(*BINANCE_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    let unsub_deltas = UnsubscribeBookDeltas::new(
        instrument_id,
        Some(*BINANCE_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    if depth_first {
        client.unsubscribe_book_depth(&unsub_depth).unwrap();
    } else {
        client.unsubscribe_book_deltas(&unsub_deltas).unwrap();
    }

    assert!(unsubscriptions.lock().is_empty());

    if depth_first {
        client.unsubscribe_book_deltas(&unsub_deltas).unwrap();
    } else {
        client.unsubscribe_book_depth(&unsub_depth).unwrap();
    }

    wait_until_async(
        || async { !unsubscriptions.lock().is_empty() },
        Duration::from_secs(5),
    )
    .await;

    assert_eq!(depth.instrument_id, instrument_id);
    assert_eq!(depth.bids.len(), 1);
    assert_eq!(depth.asks.len(), 1);
    assert_eq!(depth.bids[0].side, Some(OrderSide::Buy));
    assert_eq!(depth.bids[0].price.as_decimal(), dec!(50000));
    assert_eq!(depth.bids[0].size.as_decimal(), dec!(2));
    assert_eq!(depth.bids[0].order_id, 0);
    assert_eq!(depth.asks[0].side, Some(OrderSide::Sell));
    assert_eq!(depth.asks[0].price.as_decimal(), dec!(50001));
    assert_eq!(depth.asks[0].size.as_decimal(), dec!(3));
    assert_eq!(depth.asks[0].order_id, 0);
    assert_eq!(&depth.bid_counts[..], &[0]);
    assert_eq!(&depth.ask_counts[..], &[0]);
    assert_eq!(
        depth.flags,
        RecordFlag::F_SNAPSHOT as u8 | RecordFlag::F_LAST as u8
    );
    assert_eq!(depth.sequence, 1_027_025);
    assert_eq!(depth.ts_event, UnixNanos::from_millis(1_700_000_000_000));
    assert_eq!(depth.ts_init, deltas.ts_init);
    assert_eq!(
        *subscriptions.lock(),
        vec![vec!["btcusdt@depth20@100ms".to_string()]]
    );
    assert_eq!(
        *unsubscriptions.lock(),
        vec![vec!["btcusdt@depth20@100ms".to_string()]]
    );
    client.disconnect().await.unwrap();
}
