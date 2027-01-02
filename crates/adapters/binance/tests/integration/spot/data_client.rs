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

//! Integration tests for the Binance Spot data client.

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
    body::Body,
    extract::{
        Query, RawQuery, State,
        ws::{Message, WebSocket},
    },
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use nautilus_common::{
    clients::DataClient,
    live::runner::{replace_system_event_sender, set_data_event_sender},
    messages::{
        DataEvent, SystemEvent,
        data::{
            DataResponse, RequestBars, RequestBookSnapshot, RequestCustomData, RequestInstrument,
            RequestInstruments, RequestTrades,
            subscribe::{
                SubscribeBars, SubscribeBookDeltas, SubscribeBookDepth, SubscribeCustomData,
                SubscribeQuotes, SubscribeTrades,
            },
            unsubscribe::{
                UnsubscribeBookDeltas, UnsubscribeBookDepth, UnsubscribeQuotes, UnsubscribeTrades,
            },
        },
        system::SocketState,
    },
    testing::wait_until_async,
};
use nautilus_core::{Params, UUID4, UnixNanos};
use nautilus_live::{SocketReconnectRegistry, SocketReconnectRequestOutcome};
use nautilus_model::{
    data::{
        BarType, BookOrder, CustomData, Data, DataType, InstrumentStatus, OrderBookDelta,
        OrderBookDeltas, QuoteTick,
    },
    enums::{BookAction, BookType, MarketStatusAction, OrderSide, RecordFlag},
    identifiers::{ClientId, InstrumentId},
    instruments::Instrument,
    orderbook::OrderBook,
};
use nautilus_network::{RECONNECTED, http::HttpClient};
use parking_lot::Mutex;
use rstest::rstest;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::json;

use super::SpotWsClient;
use crate::{
    common::{
        bar::BinanceBar,
        consts::{BINANCE_CLIENT_ID, BINANCE_VENUE},
        enums::BinanceEnvironment,
        testing::{advance_instrument_clock, publish_instrument_snapshots, spawn_instrument_timer},
    },
    config::{BinanceDataClientConfig, BinanceInstrumentProviderConfig, BinanceSpotMarketDataMode},
    data_types::BinanceSpotTicker,
    spot::{
        BinanceSpotDataClient,
        http::client::BinanceRawSpotHttpClient,
        sbe::{
            generated::symbol_status::SymbolStatus,
            spot::{SBE_SCHEMA_ID, SBE_SCHEMA_VERSION},
            stream::{STREAM_SCHEMA_ID, template_id},
        },
    },
};

const TEST_API_KEY: &str = "test-api-key";
const TEST_API_SECRET: &str = "MC4CAQAwBQYDK2VwBCIEIJ1hsZ3v/VpguoRK9JLsLMREScVpezJpGXA7rAMcrn9g";
const PING_TEMPLATE_ID: u16 = 101;
const EXCHANGE_INFO_TEMPLATE_ID: u16 = 103;
const DEPTH_TEMPLATE_ID: u16 = 200;
const AGG_TRADES_TEMPLATE_ID: u16 = 202;
const KLINES_TEMPLATE_ID: u16 = 203;
const SYMBOL_BLOCK_LENGTH: u16 = 19;
const PRICE_FILTER_TEMPLATE_ID: u16 = 1;
const LOT_SIZE_FILTER_TEMPLATE_ID: u16 = 4;

#[derive(Clone)]
struct DataTestServerConfig {
    exchange_info_requests:
        Option<tokio::sync::mpsc::UnboundedSender<tokio::sync::oneshot::Sender<Response>>>,
    depth_diff_first_update_id: i64,
    depth_diff_last_update_id: i64,
    depth_diff_repetitions: usize,
    depth_diff_update_stride: i64,
    depth_diff_delay: Duration,
    depth_snapshot_last_update_ids: Vec<i64>,
    depth_snapshot_levels: usize,
    depth_snapshot_price_exponent: i8,
    depth_requests: Arc<AtomicUsize>,
    depth_queries: Arc<Mutex<Vec<HashMap<String, String>>>>,
    depth_request_times: Arc<Mutex<Vec<tokio::time::Instant>>>,
    json_ws_streams: bool,
    reconnect_signals_remaining: Arc<AtomicUsize>,
    subscriptions: Arc<Mutex<Vec<Vec<String>>>>,
    unsubscriptions: Arc<Mutex<Vec<Vec<String>>>>,
    agg_trade_queries: Arc<Mutex<Vec<HashMap<String, String>>>>,
    kline_queries: Arc<Mutex<Vec<HashMap<String, String>>>>,
    empty_klines: bool,
}

impl Default for DataTestServerConfig {
    fn default() -> Self {
        Self {
            exchange_info_requests: None,
            depth_diff_first_update_id: 101,
            depth_diff_last_update_id: 101,
            depth_diff_repetitions: 1,
            depth_diff_update_stride: 1,
            depth_diff_delay: Duration::from_millis(50),
            depth_snapshot_last_update_ids: vec![100],
            depth_snapshot_levels: 1,
            depth_snapshot_price_exponent: -2,
            depth_requests: Arc::new(AtomicUsize::new(0)),
            depth_queries: Arc::default(),
            depth_request_times: Arc::default(),
            json_ws_streams: false,
            reconnect_signals_remaining: Arc::new(AtomicUsize::new(0)),
            subscriptions: Arc::new(Mutex::new(Vec::new())),
            unsubscriptions: Arc::new(Mutex::new(Vec::new())),
            agg_trade_queries: Arc::new(Mutex::new(Vec::new())),
            kline_queries: Arc::new(Mutex::new(Vec::new())),
            empty_klines: false,
        }
    }
}

fn create_sbe_header(block_length: u16, template_id: u16) -> [u8; 8] {
    let mut header = [0_u8; 8];
    header[0..2].copy_from_slice(&block_length.to_le_bytes());
    header[2..4].copy_from_slice(&template_id.to_le_bytes());
    header[4..6].copy_from_slice(&SBE_SCHEMA_ID.to_le_bytes());
    header[6..8].copy_from_slice(&SBE_SCHEMA_VERSION.to_le_bytes());
    header
}

fn create_group_header(block_length: u16, count: u32) -> [u8; 6] {
    let mut header = [0_u8; 6];
    header[0..2].copy_from_slice(&block_length.to_le_bytes());
    header[2..6].copy_from_slice(&count.to_le_bytes());
    header
}

fn write_var_string(buf: &mut Vec<u8>, s: &str) {
    buf.push(s.len() as u8);
    buf.extend_from_slice(s.as_bytes());
}

fn write_var_bytes(buf: &mut Vec<u8>, data: &[u8]) {
    buf.push(data.len() as u8);
    buf.extend_from_slice(data);
}

fn build_ping_response() -> Vec<u8> {
    create_sbe_header(0, PING_TEMPLATE_ID).to_vec()
}

fn build_depth_response(
    last_update_id: i64,
    price_exponent: i8,
    bids: &[(i64, i64)],
    asks: &[(i64, i64)],
) -> Vec<u8> {
    let header = create_sbe_header(10, DEPTH_TEMPLATE_ID);
    let mut buf = Vec::new();
    buf.extend_from_slice(&header);
    buf.extend_from_slice(&last_update_id.to_le_bytes());
    buf.push(price_exponent as u8);
    buf.push((-5_i8) as u8);

    buf.extend_from_slice(&create_group_header(16, bids.len() as u32));
    for (price, qty) in bids {
        buf.extend_from_slice(&price.to_le_bytes());
        buf.extend_from_slice(&qty.to_le_bytes());
    }

    buf.extend_from_slice(&create_group_header(16, asks.len() as u32));
    for (price, qty) in asks {
        buf.extend_from_slice(&price.to_le_bytes());
        buf.extend_from_slice(&qty.to_le_bytes());
    }

    buf
}

fn build_agg_trades_response(time_ms: i64) -> Vec<u8> {
    let mut buf = create_sbe_header(2, AGG_TRADES_TEMPLATE_ID).to_vec();
    buf.push((-2_i8) as u8);
    buf.push((-5_i8) as u8);
    buf.extend_from_slice(&create_group_header(50, 1));
    buf.extend_from_slice(&101_i64.to_le_bytes());
    buf.extend_from_slice(&4_200_123_i64.to_le_bytes());
    buf.extend_from_slice(&12_345_i64.to_le_bytes());
    buf.extend_from_slice(&201_i64.to_le_bytes());
    buf.extend_from_slice(&207_i64.to_le_bytes());
    buf.extend_from_slice(&(time_ms * 1_000).to_le_bytes());
    buf.push(0);
    buf.push(1);
    buf
}

fn build_empty_klines_response() -> Vec<u8> {
    let mut buf = create_sbe_header(2, KLINES_TEMPLATE_ID).to_vec();
    buf.push((-2_i8) as u8);
    buf.push((-5_i8) as u8);
    buf.extend_from_slice(&create_group_header(120, 0));
    buf
}

fn build_klines_response(close_time_us: i64, span_us: i64) -> Vec<u8> {
    let mut buf = create_sbe_header(2, KLINES_TEMPLATE_ID).to_vec();
    buf.push((-2_i8) as u8);
    buf.push((-5_i8) as u8);
    buf.extend_from_slice(&create_group_header(120, 1));
    buf.extend_from_slice(&(close_time_us - span_us).to_le_bytes());
    buf.extend_from_slice(&4_200_000_i64.to_le_bytes());
    buf.extend_from_slice(&4_200_300_i64.to_le_bytes());
    buf.extend_from_slice(&4_199_900_i64.to_le_bytes());
    buf.extend_from_slice(&4_200_200_i64.to_le_bytes());
    buf.extend_from_slice(&750_000_i128.to_le_bytes());
    buf.extend_from_slice(&close_time_us.to_le_bytes());
    buf.extend_from_slice(&31_500_750_i128.to_le_bytes());
    buf.extend_from_slice(&7_i64.to_le_bytes());
    buf.extend_from_slice(&325_000_i128.to_le_bytes());
    buf.extend_from_slice(&13_650_125_i128.to_le_bytes());
    buf
}

fn build_sbe_price_filter(exponent: i8, min_price: i64, max_price: i64, tick_size: i64) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.extend_from_slice(&25_u16.to_le_bytes());
    buf.extend_from_slice(&PRICE_FILTER_TEMPLATE_ID.to_le_bytes());
    buf.extend_from_slice(&SBE_SCHEMA_ID.to_le_bytes());
    buf.extend_from_slice(&SBE_SCHEMA_VERSION.to_le_bytes());
    buf.push(exponent as u8);
    buf.extend_from_slice(&min_price.to_le_bytes());
    buf.extend_from_slice(&max_price.to_le_bytes());
    buf.extend_from_slice(&tick_size.to_le_bytes());
    buf
}

fn build_sbe_lot_size_filter(exponent: i8, min_qty: i64, max_qty: i64, step_size: i64) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.extend_from_slice(&25_u16.to_le_bytes());
    buf.extend_from_slice(&LOT_SIZE_FILTER_TEMPLATE_ID.to_le_bytes());
    buf.extend_from_slice(&SBE_SCHEMA_ID.to_le_bytes());
    buf.extend_from_slice(&SBE_SCHEMA_VERSION.to_le_bytes());
    buf.push(exponent as u8);
    buf.extend_from_slice(&min_qty.to_le_bytes());
    buf.extend_from_slice(&max_qty.to_le_bytes());
    buf.extend_from_slice(&step_size.to_le_bytes());
    buf
}

fn build_exchange_info_response(symbols: &[(&str, &str, &str, SymbolStatus)]) -> Vec<u8> {
    build_exchange_info_response_with_step_size(symbols, -5, 1)
}

fn build_exchange_info_response_with_step_size(
    symbols: &[(&str, &str, &str, SymbolStatus)],
    qty_exponent: i8,
    step_size: i64,
) -> Vec<u8> {
    let header = create_sbe_header(0, EXCHANGE_INFO_TEMPLATE_ID);
    let mut buf = Vec::new();
    buf.extend_from_slice(&header);

    // Empty rate_limits group
    buf.extend_from_slice(&create_group_header(11, 0));

    // Empty exchange_filters group
    buf.extend_from_slice(&create_group_header(0, 0));

    // Symbols group
    buf.extend_from_slice(&create_group_header(
        SYMBOL_BLOCK_LENGTH,
        symbols.len() as u32,
    ));

    for (symbol, base, quote, status) in symbols {
        buf.push((*status).into());
        buf.push(8); // base_asset_precision
        buf.push(8); // quote_asset_precision
        buf.push(8); // base_commission_precision
        buf.push(8); // quote_commission_precision
        buf.extend_from_slice(&0b0000_0111_u16.to_le_bytes()); // order_types
        buf.push(1); // iceberg_allowed
        buf.push(1); // oco_allowed
        buf.push(0); // oto_allowed
        buf.push(1); // quote_order_qty_market_allowed
        buf.push(1); // allow_trailing_stop
        buf.push(1); // cancel_replace_allowed
        buf.push(0); // amend_allowed
        buf.push(1); // is_spot_trading_allowed
        buf.push(0); // is_margin_trading_allowed
        buf.push(0); // default_self_trade_prevention_mode
        buf.push(0); // allowed_self_trade_prevention_modes
        buf.push(0); // peg_instructions_allowed

        // Filters nested group
        buf.extend_from_slice(&create_group_header(0, 2));
        let price_filter = build_sbe_price_filter(-2, 1, 10_000_000, 1);
        write_var_bytes(&mut buf, &price_filter);
        let lot_filter = build_sbe_lot_size_filter(qty_exponent, 1, 900_000_000, step_size);
        write_var_bytes(&mut buf, &lot_filter);

        // Empty permission sets
        buf.extend_from_slice(&create_group_header(0, 0));

        write_var_string(&mut buf, symbol);
        write_var_string(&mut buf, base);
        write_var_string(&mut buf, quote);
    }

    buf
}

fn sbe_response(body: Vec<u8>) -> impl IntoResponse {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/sbe")],
        Body::from(body),
    )
}

fn build_sbe_trades_stream_event(symbol: &str) -> Vec<u8> {
    let trade_block_len = 25_u16;
    let num_trades = 1_usize;
    let body_size = 18 + 6 + (num_trades * trade_block_len as usize) + 1 + symbol.len();
    let mut buf = vec![0_u8; 8 + body_size];

    // Header (stream schema)
    buf[0..2].copy_from_slice(&18_u16.to_le_bytes()); // block_length
    buf[2..4].copy_from_slice(&template_id::TRADES_STREAM_EVENT.to_le_bytes());
    buf[4..6].copy_from_slice(&STREAM_SCHEMA_ID.to_le_bytes());
    buf[6..8].copy_from_slice(&0_u16.to_le_bytes()); // version

    // Body
    let body = &mut buf[8..];
    body[0..8].copy_from_slice(&1_000_000_i64.to_le_bytes()); // event_time_us
    body[8..16].copy_from_slice(&1_000_001_i64.to_le_bytes()); // transact_time_us
    body[16] = (-2_i8) as u8; // price_exponent
    body[17] = (-8_i8) as u8; // qty_exponent

    // Group header (trades)
    body[18..20].copy_from_slice(&trade_block_len.to_le_bytes());
    body[20..24].copy_from_slice(&(num_trades as u32).to_le_bytes());

    // Trade entry
    let offset = 24;
    body[offset..offset + 8].copy_from_slice(&1_i64.to_le_bytes()); // id
    body[offset + 8..offset + 16].copy_from_slice(&4_200_000_i64.to_le_bytes()); // price
    body[offset + 16..offset + 24].copy_from_slice(&100_000_000_i64.to_le_bytes()); // qty
    body[offset + 24] = 1; // is_buyer_maker

    // Symbol varString8
    let sym_offset = offset + trade_block_len as usize;
    body[sym_offset] = symbol.len() as u8;
    body[sym_offset + 1..sym_offset + 1 + symbol.len()].copy_from_slice(symbol.as_bytes());

    buf
}

fn build_sbe_depth_snapshot_stream_event(symbol: &str) -> Vec<u8> {
    let level_block_len = 16_u16; // price i64 + qty i64
    let num_bids = 2_u16;
    let num_asks = 2_u16;

    // Body: 18 fixed + 2 group headers (4 bytes each, u16+u16) + levels + symbol var
    let body_size = 18
        + 4
        + (num_bids as usize * level_block_len as usize)
        + 4
        + (num_asks as usize * level_block_len as usize)
        + 1
        + symbol.len();
    let mut buf = vec![0_u8; 8 + body_size];

    // Header (stream schema)
    buf[0..2].copy_from_slice(&18_u16.to_le_bytes()); // block_length
    buf[2..4].copy_from_slice(&template_id::DEPTH_SNAPSHOT_STREAM_EVENT.to_le_bytes());
    buf[4..6].copy_from_slice(&STREAM_SCHEMA_ID.to_le_bytes());
    buf[6..8].copy_from_slice(&0_u16.to_le_bytes()); // version

    // Body
    let body = &mut buf[8..];
    body[0..8].copy_from_slice(&1_000_000_i64.to_le_bytes()); // event_time_us
    body[8..16].copy_from_slice(&99999_i64.to_le_bytes()); // book_update_id
    body[16] = (-2_i8) as u8; // price_exponent
    body[17] = (-8_i8) as u8; // qty_exponent

    // Bids group header (u16 block_length + u16 num_in_group)
    let mut off = 18;
    body[off..off + 2].copy_from_slice(&level_block_len.to_le_bytes());
    body[off + 2..off + 4].copy_from_slice(&num_bids.to_le_bytes());
    off += 4;

    // Bid 1: price 42000.00, qty 1.00000000
    body[off..off + 8].copy_from_slice(&4_200_000_i64.to_le_bytes());
    body[off + 8..off + 16].copy_from_slice(&100_000_000_i64.to_le_bytes());
    off += level_block_len as usize;

    // Bid 2: price 41999.00, qty 2.00000000
    body[off..off + 8].copy_from_slice(&4_199_900_i64.to_le_bytes());
    body[off + 8..off + 16].copy_from_slice(&200_000_000_i64.to_le_bytes());
    off += level_block_len as usize;

    // Asks group header
    body[off..off + 2].copy_from_slice(&level_block_len.to_le_bytes());
    body[off + 2..off + 4].copy_from_slice(&num_asks.to_le_bytes());
    off += 4;

    // Ask 1: price 42001.00, qty 0.50000000
    body[off..off + 8].copy_from_slice(&4_200_100_i64.to_le_bytes());
    body[off + 8..off + 16].copy_from_slice(&50_000_000_i64.to_le_bytes());
    off += level_block_len as usize;

    // Ask 2: price 42002.00, qty 1.50000000
    body[off..off + 8].copy_from_slice(&4_200_200_i64.to_le_bytes());
    body[off + 8..off + 16].copy_from_slice(&150_000_000_i64.to_le_bytes());
    off += level_block_len as usize;

    // Symbol varString8
    body[off] = symbol.len() as u8;
    body[off + 1..off + 1 + symbol.len()].copy_from_slice(symbol.as_bytes());

    buf
}

fn build_sbe_depth_diff_stream_event(
    symbol: &str,
    first_update_id: i64,
    last_update_id: i64,
) -> Vec<u8> {
    let level_block_len = 16_u16;
    let num_bids = 1_u16;
    let num_asks = 0_u16;
    let body_size = 26 + 4 + (num_bids as usize * level_block_len as usize) + 4 + 1 + symbol.len();
    let mut buf = vec![0_u8; 8 + body_size];

    buf[0..2].copy_from_slice(&26_u16.to_le_bytes());
    buf[2..4].copy_from_slice(&template_id::DEPTH_DIFF_STREAM_EVENT.to_le_bytes());
    buf[4..6].copy_from_slice(&STREAM_SCHEMA_ID.to_le_bytes());
    buf[6..8].copy_from_slice(&0_u16.to_le_bytes());

    let body = &mut buf[8..];
    body[0..8].copy_from_slice(&1_000_100_i64.to_le_bytes());
    body[8..16].copy_from_slice(&first_update_id.to_le_bytes());
    body[16..24].copy_from_slice(&last_update_id.to_le_bytes());
    body[24] = (-2_i8) as u8;
    body[25] = (-5_i8) as u8;

    let mut off = 26;
    body[off..off + 2].copy_from_slice(&level_block_len.to_le_bytes());
    body[off + 2..off + 4].copy_from_slice(&num_bids.to_le_bytes());
    off += 4;

    body[off..off + 8].copy_from_slice(&4_199_900_i64.to_le_bytes());
    body[off + 8..off + 16].copy_from_slice(&125_000_i64.to_le_bytes());
    off += level_block_len as usize;

    body[off..off + 2].copy_from_slice(&level_block_len.to_le_bytes());
    body[off + 2..off + 4].copy_from_slice(&num_asks.to_le_bytes());
    off += 4;

    body[off] = symbol.len() as u8;
    body[off + 1..off + 1 + symbol.len()].copy_from_slice(symbol.as_bytes());

    buf
}

fn build_json_depth_diff_stream_event(
    symbol: &str,
    first_update_id: i64,
    last_update_id: i64,
) -> String {
    json!({
        "e": "depthUpdate",
        "E": 1_001,
        "s": symbol,
        "U": first_update_id,
        "u": last_update_id,
        "b": [["41999.00", "1.25000"]],
        "a": [],
    })
    .to_string()
}

fn build_json_partial_depth_stream_event(stream: &str) -> String {
    json!({
        "stream": stream,
        "data": {
            "lastUpdateId": 99_999,
            "bids": [["42000.00", "1.00000"]],
            "asks": [["42001.00", "0.50000"]],
        },
    })
    .to_string()
}

fn build_json_book_ticker_stream_event(symbol: &str) -> String {
    json!({
        "stream": format!("{}@bookTicker", symbol.to_lowercase()),
        "data": {
            "u": 12345,
            "s": symbol,
            "b": "42000.00",
            "B": "1.25000",
            "a": "42001.00",
            "A": "2.50000"
        }
    })
    .to_string()
}

fn build_json_kline_stream_event(symbol: &str) -> String {
    json!({
        "stream": format!("{}@kline_1s", symbol.to_lowercase()),
        "data": {
            "e": "kline",
            "E": 1_700_000_000_999_i64,
            "s": symbol,
            "k": {
                "t": 1_700_000_000_000_i64,
                "T": 1_700_000_000_999_i64,
                "s": symbol,
                "i": "1s",
                "f": 201,
                "L": 207,
                "o": "42000.00",
                "c": "42002.00",
                "h": "42003.00",
                "l": "41999.00",
                "v": "7.50000",
                "n": 7,
                "x": true,
                "q": "315007.50",
                "V": "3.25000",
                "Q": "136501.25"
            }
        }
    })
    .to_string()
}

fn build_json_ticker_stream_event(symbol: &str) -> String {
    json!({
        "stream": format!("{}@ticker", symbol.to_lowercase()),
        "data": {
            "e": "24hrTicker",
            "E": 1_700_000_000_999_i64,
            "s": symbol,
            "p": "100.01",
            "P": "0.25",
            "w": "41950.50",
            "x": "41900.00",
            "c": "42000.01",
            "Q": "0.01000",
            "b": "42000.00",
            "B": "1.25000",
            "a": "42000.02",
            "A": "2.50000",
            "o": "41900.00",
            "h": "42500.00",
            "l": "41500.00",
            "v": "1234.50000",
            "q": "51777172.50",
            "O": 1_699_913_600_999_i64,
            "C": 1_700_000_000_998_i64,
            "F": 301,
            "L": 399,
            "n": 99
        }
    })
    .to_string()
}

fn build_sbe_best_bid_ask_stream_event(symbol: &str) -> Vec<u8> {
    let body_size = 50 + 1 + symbol.len();
    let mut buf = vec![0_u8; 8 + body_size];

    // Header (stream schema)
    buf[0..2].copy_from_slice(&50_u16.to_le_bytes()); // block_length
    buf[2..4].copy_from_slice(&template_id::BEST_BID_ASK_STREAM_EVENT.to_le_bytes());
    buf[4..6].copy_from_slice(&STREAM_SCHEMA_ID.to_le_bytes());
    buf[6..8].copy_from_slice(&0_u16.to_le_bytes()); // version

    // Body
    let body = &mut buf[8..];
    body[0..8].copy_from_slice(&1_000_000_i64.to_le_bytes()); // event_time_us
    body[8..16].copy_from_slice(&12345_i64.to_le_bytes()); // book_update_id
    body[16] = (-2_i8) as u8; // price_exponent
    body[17] = (-8_i8) as u8; // qty_exponent
    body[18..26].copy_from_slice(&4_200_000_i64.to_le_bytes()); // bid_price
    body[26..34].copy_from_slice(&100_000_000_i64.to_le_bytes()); // bid_qty
    body[34..42].copy_from_slice(&4_200_100_i64.to_le_bytes()); // ask_price
    body[42..50].copy_from_slice(&200_000_000_i64.to_le_bytes()); // ask_qty

    // Symbol varString8
    body[50] = symbol.len() as u8;
    body[51..51 + symbol.len()].copy_from_slice(symbol.as_bytes());

    buf
}

async fn handle_ws(
    State(config): State<DataTestServerConfig>,
    ws: axum::extract::WebSocketUpgrade,
) -> Response {
    ws.on_upgrade(move |socket| handle_ws_connection(socket, config))
}

async fn handle_ws_connection(mut socket: WebSocket, config: DataTestServerConfig) {
    while let Some(Ok(msg)) = socket.recv().await {
        let Message::Text(text) = msg else {
            continue;
        };

        let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };

        let method = parsed.get("method").and_then(|m| m.as_str());

        if !matches!(method, Some("SUBSCRIBE" | "UNSUBSCRIBE")) {
            continue;
        }

        let id = parsed.get("id").and_then(|v| v.as_u64()).unwrap_or(1);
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

        if streams.is_empty() {
            continue;
        }

        if method == Some("UNSUBSCRIBE") {
            config.unsubscriptions.lock().push(streams);
            continue;
        }

        config.subscriptions.lock().push(streams.clone());
        for stream in streams {
            send_stream_event(&mut socket, &config, &stream).await;
        }
    }
}

async fn send_stream_event(socket: &mut WebSocket, config: &DataTestServerConfig, stream: &str) {
    let symbol = stream.split('@').next().unwrap_or("BTCUSDT").to_uppercase();
    let message = if stream.contains("@trade") {
        Message::Binary(build_sbe_trades_stream_event(&symbol).into())
    } else if stream.contains("@bestBidAsk") {
        Message::Binary(build_sbe_best_bid_ask_stream_event(&symbol).into())
    } else if stream.contains("@bookTicker") {
        Message::Text(build_json_book_ticker_stream_event(&symbol).into())
    } else if stream.contains("@kline_") {
        Message::Text(build_json_kline_stream_event(&symbol).into())
    } else if stream.contains("@ticker") {
        Message::Text(build_json_ticker_stream_event(&symbol).into())
    } else if stream.contains("@depth") {
        if stream.split('@').nth(1) == Some("depth") {
            send_depth_diffs(socket, config, &symbol).await;
            return;
        }

        tokio::time::sleep(Duration::from_millis(50)).await;

        let message = if config.json_ws_streams {
            Message::Text(build_json_partial_depth_stream_event(stream).into())
        } else {
            Message::Binary(build_sbe_depth_snapshot_stream_event(&symbol).into())
        };

        let _result = socket.send(message).await;
        return;
    } else {
        return;
    };

    tokio::time::sleep(Duration::from_millis(50)).await;
    let _result = socket.send(message).await;
}

async fn send_depth_diffs(socket: &mut WebSocket, config: &DataTestServerConfig, symbol: &str) {
    for index in 0..config.depth_diff_repetitions {
        let update_offset = index as i64 * config.depth_diff_update_stride;
        tokio::time::sleep(config.depth_diff_delay).await;

        let message = if config.json_ws_streams {
            Message::Text(
                build_json_depth_diff_stream_event(
                    symbol,
                    config.depth_diff_first_update_id + update_offset,
                    config.depth_diff_last_update_id + update_offset,
                )
                .into(),
            )
        } else {
            Message::Binary(
                build_sbe_depth_diff_stream_event(
                    symbol,
                    config.depth_diff_first_update_id + update_offset,
                    config.depth_diff_last_update_id + update_offset,
                )
                .into(),
            )
        };

        let _result = socket.send(message).await;
    }

    if config
        .reconnect_signals_remaining
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |remaining| {
            remaining.checked_sub(1)
        })
        .is_ok()
    {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let _result = socket.send(Message::Text(RECONNECTED.into())).await;
    }
}

async fn handle_depth(
    State(config): State<DataTestServerConfig>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    config.depth_queries.lock().push(query);
    config
        .depth_request_times
        .lock()
        .push(tokio::time::Instant::now());
    let request = config.depth_requests.fetch_add(1, Ordering::Relaxed);
    let last_update_id = config
        .depth_snapshot_last_update_ids
        .get(request)
        .copied()
        .or_else(|| config.depth_snapshot_last_update_ids.last().copied())
        .unwrap_or(100);

    // Distinct SBE mantissas let tests detect omitted levels, side swaps, and wrong precision
    let offsets = 0..config.depth_snapshot_levels as i64;
    let bids: Vec<_> = offsets
        .clone()
        .map(|offset| (4_200_000 - offset, 100_000 + offset))
        .collect();
    let asks: Vec<_> = offsets
        .map(|offset| (4_200_100 + offset, 200_000 + offset))
        .collect();
    sbe_response(build_depth_response(
        last_update_id,
        config.depth_snapshot_price_exponent,
        &bids,
        &asks,
    ))
    .into_response()
}

async fn handle_agg_trades(
    State(config): State<DataTestServerConfig>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let query = serde_urlencoded::from_str::<HashMap<String, String>>(
        raw_query.as_deref().unwrap_or_default(),
    )
    .unwrap();
    let time_ms = query
        .get("startTime")
        .and_then(|value| value.parse().ok())
        .unwrap_or(1_700_000_000_123);
    config.agg_trade_queries.lock().push(query);
    sbe_response(build_agg_trades_response(time_ms)).into_response()
}

async fn handle_klines(
    State(config): State<DataTestServerConfig>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let query = serde_urlencoded::from_str::<HashMap<String, String>>(
        raw_query.as_deref().unwrap_or_default(),
    )
    .unwrap();
    let close_time_us = query
        .get("endTime")
        .and_then(|value| value.parse::<i64>().ok())
        .map_or_else(
            || jiff::Timestamp::now().as_microsecond() - 1_000_000,
            |value| value * 1_000 - 1,
        );

    let span_us = match query.get("interval").map(String::as_str) {
        Some("1s") => 999_999,
        _ => 59_999_999,
    };
    config.kline_queries.lock().push(query);

    if config.empty_klines {
        return sbe_response(build_empty_klines_response()).into_response();
    }

    sbe_response(build_klines_response(close_time_us, span_us)).into_response()
}

fn create_data_test_router(config: DataTestServerConfig) -> Router {
    Router::new()
        .route(
            "/api/v3/ping",
            get(|| async { sbe_response(build_ping_response()).into_response() }),
        )
        .route(
            "/api/v3/exchangeInfo",
            get(|State(config): State<DataTestServerConfig>| async move {
                if let Some(requests) = config.exchange_info_requests {
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    requests.send(tx).unwrap();
                    return rx.await.unwrap();
                }

                let symbols = vec![("BTCUSDT", "BTC", "USDT", SymbolStatus::Trading)];
                sbe_response(build_exchange_info_response(&symbols)).into_response()
            }),
        )
        .route("/api/v3/depth", get(handle_depth))
        .route(
            "/api/v3/cooldown",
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
        .route("/api/v3/aggTrades", get(handle_agg_trades))
        .route("/api/v3/klines", get(handle_klines))
        .route("/ws", get(handle_ws))
        .route("/stream", get(handle_ws))
        .with_state(config)
}

async fn start_data_test_server() -> SocketAddr {
    start_data_test_server_with_config(DataTestServerConfig::default()).await
}

async fn start_data_test_server_with_config(config: DataTestServerConfig) -> SocketAddr {
    let router = create_data_test_router(config);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    let health_url = format!("http://{addr}/api/v3/ping");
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

fn create_test_data_client(
    base_url_http: String,
    base_url_ws: String,
) -> (
    BinanceSpotDataClient,
    tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) {
    create_test_data_client_with_mode(base_url_http, base_url_ws, BinanceSpotMarketDataMode::Sbe)
}

fn create_test_data_client_with_mode(
    base_url_http: String,
    base_url_ws: String,
    spot_market_data_mode: BinanceSpotMarketDataMode,
) -> (
    BinanceSpotDataClient,
    tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) {
    let config = BinanceDataClientConfig {
        base_url_http: Some(base_url_http),
        base_url_ws: Some(base_url_ws),
        api_key: Some(TEST_API_KEY.into()),
        api_secret: Some(TEST_API_SECRET.into()),
        spot_market_data_mode,
        ..Default::default()
    };

    create_test_data_client_with_config(config)
}

fn create_test_data_client_with_config(
    config: BinanceDataClientConfig,
) -> (
    BinanceSpotDataClient,
    tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);

    let client = BinanceSpotDataClient::new(*BINANCE_CLIENT_ID, config).unwrap();

    (client, rx)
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

fn recorded_streams_include(records: &Arc<Mutex<Vec<Vec<String>>>>, stream: &str) -> bool {
    records
        .lock()
        .iter()
        .any(|streams| streams.iter().any(|recorded| recorded == stream))
}

fn spot_ticker_data_type(instrument_id: InstrumentId) -> DataType {
    let metadata = Params::new(
        [(
            "instrument_id".to_string(),
            serde_json::Value::String(instrument_id.to_string()),
        )]
        .into(),
    );
    DataType::new(
        "BinanceSpotTicker",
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

    let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");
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

    let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");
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
async fn test_subscribe_one_second_bars_emits_core_and_binance_bars() {
    let state = DataTestServerConfig {
        json_ws_streams: true,
        ..Default::default()
    };
    let addr = start_data_test_server_with_config(state.clone()).await;
    let (mut client, mut rx) = create_test_data_client_with_mode(
        format!("http://{addr}"),
        format!("ws://{addr}/ws"),
        BinanceSpotMarketDataMode::Json,
    );
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let bar_type = BarType::from("BTCUSDT.BINANCE-1-SECOND-LAST-EXTERNAL");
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

    wait_until_async(
        || {
            let found = recorded_streams_include(&state.subscriptions, "btcusdt@kline_1s");
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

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
    assert_eq!(core.bar_type, bar_type);
    assert_eq!(core.open.as_decimal(), dec!(42000.00));
    assert_eq!(core.high.as_decimal(), dec!(42003.00));
    assert_eq!(core.low.as_decimal(), dec!(41999.00));
    assert_eq!(core.close.as_decimal(), dec!(42002.00));
    assert_eq!(core.volume.as_decimal(), dec!(7.50000));
    assert_eq!(payload.bar_type, bar_type);
    assert_eq!(payload.open, core.open);
    assert_eq!(payload.high, core.high);
    assert_eq!(payload.low, core.low);
    assert_eq!(payload.close, core.close);
    assert_eq!(payload.volume, core.volume);
    assert_eq!(payload.quote_volume, dec!(315007.50));
    assert_eq!(payload.count, 7);
    assert_eq!(payload.taker_buy_base_volume, dec!(3.25000));
    assert_eq!(payload.taker_buy_quote_volume, dec!(136501.25));
    assert_eq!(payload.ts_event, core.ts_event);
    assert_eq!(payload.ts_init, core.ts_init);
}

#[rstest]
#[tokio::test]
async fn test_subscribe_bars_rejects_spot_sbe_transport() {
    let addr = start_data_test_server().await;
    let (mut client, _rx) =
        create_test_data_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    let bar_type = BarType::from("BTCUSDT.BINANCE-1-SECOND-LAST-EXTERNAL");

    let error = client
        .subscribe_bars(SubscribeBars::new(
            bar_type,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "Binance Spot kline subscriptions require JSON market-data mode"
    );
}

#[rstest]
#[tokio::test]
async fn test_subscribe_spot_ticker_emits_custom_data() {
    let state = DataTestServerConfig {
        json_ws_streams: true,
        ..Default::default()
    };
    let addr = start_data_test_server_with_config(state.clone()).await;
    let (mut client, mut rx) = create_test_data_client_with_mode(
        format!("http://{addr}"),
        format!("ws://{addr}/ws"),
        BinanceSpotMarketDataMode::Json,
    );
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");
    let data_type = spot_ticker_data_type(instrument_id);
    client
        .subscribe(SubscribeCustomData::new(
            Some(*BINANCE_CLIENT_ID),
            None,
            data_type.clone(),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();

    let data = recv_data(&mut rx, Duration::from_secs(5))
        .await
        .expect("expected Spot ticker custom data");
    let Data::Custom(custom) = data else {
        panic!("expected Spot ticker custom data");
    };
    let ticker = custom
        .data
        .as_any()
        .downcast_ref::<BinanceSpotTicker>()
        .expect("expected BinanceSpotTicker payload");

    assert!(recorded_streams_include(
        &state.subscriptions,
        "btcusdt@ticker"
    ));
    assert_eq!(custom.data_type, data_type);
    assert_eq!(ticker.instrument_id, instrument_id);
    assert_eq!(ticker.last_price, dec!(42000.01));
    assert_eq!(ticker.bid_price, dec!(42000.00));
    assert_eq!(ticker.ask_price, dec!(42000.02));
    assert_eq!(ticker.volume, dec!(1234.50000));
    assert_eq!(ticker.quote_volume, dec!(51777172.50));
    assert_eq!(ticker.num_trades, 99);
}

#[rstest]
#[tokio::test]
async fn test_subscribe_spot_ticker_rejects_sbe_transport() {
    let addr = start_data_test_server().await;
    let (mut client, _rx) =
        create_test_data_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    let data_type = spot_ticker_data_type(InstrumentId::from("BTCUSDT.BINANCE"));

    let error = client
        .subscribe(SubscribeCustomData::new(
            Some(*BINANCE_CLIENT_ID),
            None,
            data_type,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "Binance Spot 24-hour ticker custom data requires JSON market-data mode"
    );
}

#[rstest]
#[tokio::test]
async fn test_request_bounded_aggregate_trades_routes_spot_bounds() {
    let state = DataTestServerConfig::default();
    let addr = start_data_test_server_with_config(state.clone()).await;
    let (mut client, mut rx) =
        create_test_data_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}
    let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");
    let start = jiff::Timestamp::from_millisecond(1_700_000_000_123).unwrap();
    let end = jiff::Timestamp::from_millisecond(1_700_000_000_999).unwrap();

    client
        .request_trades(RequestTrades::new(
            instrument_id,
            Some(start),
            Some(end),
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
    let query = state.agg_trade_queries.lock()[0].clone();
    assert_eq!(query.get("symbol").map(String::as_str), Some("BTCUSDT"));
    assert_eq!(
        query.get("startTime").map(String::as_str),
        Some("1700000000123")
    );
    assert_eq!(
        query.get("endTime").map(String::as_str),
        Some("1700000000999")
    );
    assert_eq!(query.get("limit").map(String::as_str), Some("456"));
    assert_eq!(response.instrument_ids, vec![instrument_id]);
    assert_eq!(response.data.len(), 1);
    assert_eq!(response.data[0].price.as_decimal(), dec!(42001.23));
    assert_eq!(response.data[0].size.as_decimal(), dec!(0.12345));
    assert_eq!(response.data[0].trade_id.to_string(), "101");
    assert_eq!(
        response.data[0].ts_event,
        UnixNanos::from_millis(1_700_000_000_123)
    );
    assert_eq!(response.data[0].ts_init, response.data[0].ts_event);
}

#[rstest]
#[tokio::test]
async fn test_request_historical_one_second_binance_bars_preserves_fields() {
    let state = DataTestServerConfig::default();
    let addr = start_data_test_server_with_config(state.clone()).await;
    let (mut client, mut rx) =
        create_test_data_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}
    let bar_type = BarType::from("BTCUSDT.BINANCE-1-SECOND-LAST-EXTERNAL");
    let data_type = binance_bar_data_type(bar_type);
    let start = jiff::Timestamp::from_millisecond(1_700_000_000_000).unwrap();
    let end = jiff::Timestamp::from_millisecond(1_700_000_001_000).unwrap();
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
    let query = state.kline_queries.lock()[0].clone();
    assert_eq!(query.get("symbol").map(String::as_str), Some("BTCUSDT"));
    assert_eq!(query.get("interval").map(String::as_str), Some("1s"));
    assert_eq!(
        query.get("startTime").map(String::as_str),
        Some("1700000000000")
    );
    assert_eq!(
        query.get("endTime").map(String::as_str),
        Some("1700000001000")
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
        Some(UnixNanos::from_millis(1_700_000_001_000))
    );
    assert_eq!(data.len(), 1);
    assert_eq!(data[0].data_type, binance_bar_item_data_type(bar_type));
    assert_eq!(bars[0].bar_type, bar_type);
    assert_eq!(bars[0].open.as_decimal(), dec!(42000.00));
    assert_eq!(bars[0].high.as_decimal(), dec!(42003.00));
    assert_eq!(bars[0].low.as_decimal(), dec!(41999.00));
    assert_eq!(bars[0].close.as_decimal(), dec!(42002.00));
    assert_eq!(bars[0].volume.as_decimal(), dec!(7.50000));
    assert_eq!(bars[0].quote_volume, dec!(315007.50));
    assert_eq!(bars[0].count, 7);
    assert_eq!(bars[0].taker_buy_base_volume, dec!(3.25000));
    assert_eq!(bars[0].taker_buy_quote_volume, dec!(136501.25));
    assert_eq!(
        bars[0].ts_event,
        UnixNanos::from_micros(1_700_000_000_999_999)
    );
    assert_eq!(bars[0].ts_init, UnixNanos::from_millis(1_700_000_001_000));
    let expected_bar = bars[0].clone();

    client
        .request_bars(RequestBars::new(
            bar_type,
            Some(start),
            Some(end),
            Some(NonZeroUsize::new(123).unwrap()),
            Some(*BINANCE_CLIENT_ID),
            UUID4::new(),
            UnixNanos::default(),
            None,
        ))
        .unwrap();
    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timeout waiting for core bar history")
        .expect("data channel closed");
    let DataEvent::Response(DataResponse::Bars(response)) = event else {
        panic!("expected core bars response");
    };
    let queries = state.kline_queries.lock();
    assert_eq!(queries.len(), 2);
    assert_eq!(queries[1].get("interval").map(String::as_str), Some("1s"));
    assert_eq!(queries[1].get("limit").map(String::as_str), Some("123"));
    assert_eq!(response.bar_type, bar_type);
    assert_eq!(response.data.len(), 1);
    assert_eq!(response.data[0], expected_bar.bar());
}

#[rstest]
#[tokio::test]
async fn test_request_historical_binance_bars_empty_response_emits_empty_batch() {
    let config = DataTestServerConfig {
        empty_klines: true,
        ..Default::default()
    };
    let addr = start_data_test_server_with_config(config).await;
    let (mut client, mut rx) =
        create_test_data_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}
    let bar_type = BarType::from("BTCUSDT.BINANCE-1-MINUTE-LAST-EXTERNAL");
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
#[tokio::test]
async fn test_request_unsupported_custom_data_refuses_without_an_event() {
    let (mut client, mut events) = create_test_data_client(
        "http://127.0.0.1:1".to_string(),
        "ws://127.0.0.1:1/ws".to_string(),
    );
    let data_type = DataType::new("BinanceFuturesOpenInterest", None, None);

    let request = RequestCustomData::new(
        *BINANCE_CLIENT_ID,
        data_type,
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
    );

    let error = client.request_data(request).unwrap_err();
    client.disconnect().await.unwrap();

    assert_eq!(
        error.to_string(),
        "Unsupported Binance Spot custom data request: BinanceFuturesOpenInterest"
    );
    assert_eq!(
        events.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty,
    );
}

#[rstest]
#[case(
    "BTCUSDT.BINANCE-1-MINUTE-BID-EXTERNAL",
    "historical BinanceBar requests require LAST price type"
)]
#[case(
    "BTCUSDT.BINANCE-1-TICK-LAST-EXTERNAL",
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
    "BTCUSDT.BINANCE-1-MINUTE-LAST-INTERNAL",
    "Binance historical bars require EXTERNAL aggregation"
)]
#[case(
    "BTCUSDT.BINANCE-1-TICK-LAST-EXTERNAL",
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
async fn test_subscribe_l1_mbp_uses_sbe_best_bid_ask() {
    let state = DataTestServerConfig::default();
    let addr = start_data_test_server_with_config(state.clone()).await;
    let (mut client, mut rx) =
        create_test_data_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}
    let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");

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
        .expect("expected SBE top-of-book quote");
    let Data::Quote(quote) = data else {
        panic!("expected top-of-book quote");
    };
    assert!(recorded_streams_include(
        &state.subscriptions,
        "btcusdt@bestBidAsk"
    ));
    assert_eq!(quote.instrument_id, instrument_id);
    assert_eq!(quote.bid_price.as_decimal(), dec!(42000.00));
    assert_eq!(quote.bid_size.as_decimal(), dec!(1.00000));
    assert_eq!(quote.ask_price.as_decimal(), dec!(42001.00));
    assert_eq!(quote.ask_size.as_decimal(), dec!(2.00000));

    let data = recv_data(&mut rx, Duration::from_secs(5))
        .await
        .expect("expected SBE L1 deltas");
    let Data::BookDeltas(deltas) = data else {
        panic!("expected SBE L1 deltas");
    };
    assert_eq!(*deltas, expected_l1_deltas(quote, 12345));
}

#[rstest]
#[tokio::test]
async fn test_subscribe_l1_mbp_uses_json_top_of_book_and_rejects_invalid_depth() {
    let state = DataTestServerConfig {
        json_ws_streams: true,
        ..Default::default()
    };
    let addr = start_data_test_server_with_config(state.clone()).await;
    let (mut client, mut rx) = create_test_data_client_with_mode(
        format!("http://{addr}"),
        format!("ws://{addr}/ws"),
        BinanceSpotMarketDataMode::Json,
    );
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}
    let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");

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
    assert_eq!(quote.bid_price.as_decimal(), dec!(42000.00));
    assert_eq!(quote.bid_size.as_decimal(), dec!(1.25000));
    assert_eq!(quote.ask_price.as_decimal(), dec!(42001.00));
    assert_eq!(quote.ask_size.as_decimal(), dec!(2.50000));

    let data = recv_data(&mut rx, Duration::from_secs(5))
        .await
        .expect("expected JSON L1 deltas");
    let Data::BookDeltas(deltas) = data else {
        panic!("expected JSON L1 deltas");
    };
    assert_eq!(*deltas, expected_l1_deltas(quote, 12345));

    let invalid = client.subscribe_book_deltas(SubscribeBookDeltas::new(
        InstrumentId::from("ETHUSDT.BINANCE"),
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
        "Binance Spot L1_MBP supports depth 1 only"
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
        "cannot subscribe L1_MBP and L2_MBP for the same Binance Spot instrument"
    );
}

#[rstest]
#[case(1)]
#[case(5)]
#[case(10)]
#[case(21)]
#[tokio::test]
async fn test_subscribe_book_deltas_rejects_unsupported_sbe_depth(#[case] depth: usize) {
    let (mut client, _rx) = create_test_data_client(
        "http://127.0.0.1:1".to_string(),
        "ws://127.0.0.1:1/ws".to_string(),
    );
    let cmd = SubscribeBookDeltas::new(
        InstrumentId::from("BTCUSDT.BINANCE"),
        BookType::L2_MBP,
        Some(*BINANCE_CLIENT_ID),
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        NonZeroUsize::new(depth),
        false,
        None,
        None,
    );

    let error = client.subscribe_book_deltas(cmd).unwrap_err();

    assert_eq!(
        error.to_string(),
        "Binance Spot SBE partial books support depth 20 only; use JSON market data for other depths",
    );
}

#[rstest]
#[case(1)]
#[case(4)]
#[case(6)]
#[case(7)]
#[case(9)]
#[case(11)]
#[case(19)]
#[case(21)]
#[case(50)]
#[case(100)]
#[case(500)]
#[case(1000)]
#[case(usize::MAX)]
#[tokio::test]
async fn test_subscribe_book_deltas_rejects_unsupported_json_depth(#[case] depth: usize) {
    let (mut client, _rx) = create_test_data_client_with_mode(
        "http://127.0.0.1:1".to_string(),
        "ws://127.0.0.1:1/ws".to_string(),
        BinanceSpotMarketDataMode::Json,
    );
    let cmd = SubscribeBookDeltas::new(
        InstrumentId::from("BTCUSDT.BINANCE"),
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

    let error = client.subscribe_book_deltas(cmd).unwrap_err();

    assert_eq!(
        error.to_string(),
        format!(
            "Invalid depth {depth} for Binance Spot JSON order book. Valid values: [5, 10, 20]"
        ),
    );

    client
        .subscribe_book_deltas(SubscribeBookDeltas::new(
            InstrumentId::from("BTCUSDT.BINANCE"),
            BookType::L1_MBP,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            NonZeroUsize::new(1),
            false,
            None,
            None,
        ))
        .unwrap();
}

#[rstest]
#[case(5)]
#[case(10)]
#[case(20)]
#[tokio::test]
async fn test_subscribe_book_deltas_json_partial_depth_stream(
    #[case] depth: usize,
    #[values(None, Some(100), Some(1000))] interval_ms: Option<u64>,
) {
    let config = DataTestServerConfig {
        json_ws_streams: true,
        ..Default::default()
    };
    let subscriptions = config.subscriptions.clone();
    let unsubscriptions = config.unsubscriptions.clone();
    let addr = start_data_test_server_with_config(config).await;

    let (mut client, mut rx) = create_test_data_client_with_config(BinanceDataClientConfig {
        base_url_http: Some(format!("http://{addr}")),
        base_url_ws: Some(format!("ws://{addr}/ws")),
        spot_market_data_mode: BinanceSpotMarketDataMode::Json,
        ..Default::default()
    });

    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");
    client
        .subscribe_book_deltas(SubscribeBookDeltas::new(
            instrument_id,
            BookType::L2_MBP,
            Some(*BINANCE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            NonZeroUsize::new(depth),
            false,
            None,
            interval_ms.map(|speed| Params::new([("update_speed".into(), json!(speed))].into())),
        ))
        .unwrap();

    let data = recv_data(&mut rx, Duration::from_secs(5))
        .await
        .expect("expected JSON partial depth snapshot");
    let Data::BookDeltas(deltas) = data else {
        panic!("expected order book deltas");
    };
    let ts_init = deltas.ts_init;
    let expected = OrderBookDeltas::new(
        instrument_id,
        vec![
            OrderBookDelta::clear(instrument_id, 0, ts_init, ts_init),
            OrderBookDelta::new(
                instrument_id,
                BookAction::Add,
                BookOrder::new(OrderSide::Buy, "42000.00".into(), "1.00000".into(), 0),
                0,
                0,
                ts_init,
                ts_init,
            ),
            OrderBookDelta::new(
                instrument_id,
                BookAction::Add,
                BookOrder::new(OrderSide::Sell, "42001.00".into(), "0.50000".into(), 0),
                RecordFlag::F_LAST as u8,
                0,
                ts_init,
                ts_init,
            ),
        ],
    );

    let suffix = if interval_ms == Some(1000) {
        ""
    } else {
        "@100ms"
    };

    let expected_stream = format!("btcusdt@depth{depth}{suffix}");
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
        || async { !unsubscriptions.lock().is_empty() },
        Duration::from_secs(5),
    )
    .await;

    assert_eq!(*unsubscriptions.lock(), vec![vec![expected_stream.clone()]]);
    assert_eq!(*subscriptions.lock(), vec![vec![expected_stream.clone()]]);
    assert_eq!(*deltas, expected);
}

#[rstest]
#[case(100)]
#[case(1000)]
#[tokio::test]
async fn test_subscribe_book_deltas_with_partial_depth_stream(#[case] interval_ms: u64) {
    let config = DataTestServerConfig::default();
    let subscriptions = config.subscriptions.clone();
    let addr = start_data_test_server_with_config(config).await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");

    let (mut client, mut rx) = create_test_data_client_with_config(BinanceDataClientConfig {
        base_url_http: Some(base_url_http),
        base_url_ws: Some(base_url_ws),
        api_key: Some(TEST_API_KEY.into()),
        api_secret: Some(TEST_API_SECRET.into()),
        ..Default::default()
    });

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

    let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");
    let cmd = SubscribeBookDeltas::new(
        instrument_id,
        BookType::L2_MBP,
        Some(*BINANCE_CLIENT_ID),
        None,
        nautilus_core::UUID4::new(),
        UnixNanos::default(),
        Some(NonZeroUsize::new(20).unwrap()),
        false,
        None,
        Some(Params::new(
            [("update_speed".into(), json!(interval_ms))].into(),
        )),
    );

    client.subscribe_book_deltas(cmd).unwrap();

    let data = recv_data(&mut rx, Duration::from_secs(5))
        .await
        .expect("expected partial depth snapshot data");
    let Data::BookDeltas(deltas) = data else {
        panic!("expected order book deltas");
    };

    assert_eq!(
        *subscriptions.lock(),
        vec![vec!["btcusdt@depth20".to_string()]]
    );
    assert_eq!(deltas.sequence, 99_999);
    assert_eq!(deltas.deltas[0].action, BookAction::Clear);
    assert_eq!(deltas.deltas[1].action, BookAction::Add);
    assert_eq!(deltas.deltas[1].order.side, Some(OrderSide::Buy));
    assert_eq!(deltas.deltas[1].order.price.as_decimal(), dec!(42000.00));
    assert_eq!(deltas.deltas[1].order.size.as_decimal(), dec!(1.00000));
    assert_eq!(
        deltas.deltas.last().unwrap().flags,
        RecordFlag::F_SNAPSHOT as u8 | RecordFlag::F_LAST as u8
    );
}

#[rstest]
#[case::omitted(None, 1)]
#[case::minimum(Some(1), 1)]
#[case::previous_maximum(Some(5000), 1)]
#[case::higher_weight_tier(Some(5001), 5001)]
#[case::maximum(Some(7500), 7500)]
#[tokio::test]
async fn test_request_book_snapshot_returns_exact_spot_book(
    #[case] depth: Option<usize>,
    #[case] levels: usize,
) {
    let config = DataTestServerConfig {
        depth_snapshot_levels: levels,
        ..Default::default()
    };

    let depth_queries = config.depth_queries.clone();
    let addr = start_data_test_server_with_config(config).await;
    let (mut client, mut rx) =
        create_test_data_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}
    let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");
    let request_id = UUID4::new();
    let mut expected_query = HashMap::from([("symbol".into(), "BTCUSDT".into())]);
    if let Some(depth) = depth {
        expected_query.insert("limit".into(), depth.to_string());
    }

    client
        .request_book_snapshot(RequestBookSnapshot::new(
            instrument_id,
            depth.and_then(NonZeroUsize::new),
            Some(*BINANCE_CLIENT_ID),
            request_id,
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

    assert_eq!(*depth_queries.lock(), [expected_query]);
    assert_eq!(response.correlation_id, request_id);
    assert_eq!(response.client_id, *BINANCE_CLIENT_ID);
    assert_eq!(response.instrument_id, instrument_id);
    assert_eq!(response.data.instrument_id, instrument_id);
    assert_eq!(response.data.book_type, BookType::L2_MBP);
    assert_eq!(response.data.sequence, 100);
    assert_spot_snapshot_levels(&response.data, levels);
}

#[rstest]
#[tokio::test]
async fn test_request_book_snapshot_direct_uses_deep_limit() {
    let config = DataTestServerConfig {
        depth_snapshot_levels: 7500,
        ..Default::default()
    };

    let depth_queries = config.depth_queries.clone();
    let addr = start_data_test_server_with_config(config).await;
    let (mut client, _rx) =
        create_test_data_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");
    let book = client
        .http_client
        .request_book_snapshot(instrument_id, Some(7500))
        .await
        .unwrap();

    assert_eq!(
        *depth_queries.lock(),
        [HashMap::from([
            ("symbol".into(), "BTCUSDT".into()),
            ("limit".into(), "7500".into()),
        ])]
    );
    assert_eq!(book.instrument_id, instrument_id);
    assert_eq!(book.sequence, 100);
    assert_spot_snapshot_levels(&book, 7500);
}

fn assert_spot_snapshot_levels(book: &OrderBook, levels: usize) {
    assert_eq!(book.bids(None).count(), levels);
    assert_eq!(book.asks(None).count(), levels);

    for (index, (bid, ask)) in book.bids(None).zip(book.asks(None)).enumerate() {
        let price_offset = Decimal::new(index as i64, 2);
        let size_offset = Decimal::new(index as i64, 5);
        assert_eq!(bid.price.value.as_decimal(), dec!(42000.00) - price_offset);
        assert_eq!(bid.size_decimal(), dec!(1.00000) + size_offset);
        assert_eq!(ask.price.value.as_decimal(), dec!(42001.00) + price_offset);
        assert_eq!(ask.size_decimal(), dec!(2.00000) + size_offset);
    }
}

#[rstest]
#[case::global(false, 7501, 7500)]
#[case::us(true, 5001, 5000)]
#[cfg_attr(
    target_pointer_width = "64",
    case::would_wrap_to_one(false, 4_294_967_297, 7500)
)]
#[tokio::test]
async fn test_request_book_snapshot_rejects_invalid_depth(
    #[case] us: bool,
    #[case] depth: usize,
    #[case] max: u32,
) {
    let (client, _rx) = create_test_data_client_with_config(BinanceDataClientConfig {
        base_url_http: Some("http://127.0.0.1:1".into()),
        spot_market_data_mode: BinanceSpotMarketDataMode::Json,
        us,
        ..Default::default()
    });

    let error = client
        .request_book_snapshot(RequestBookSnapshot::new(
            InstrumentId::from("BTCUSDT.BINANCE"),
            Some(NonZeroUsize::new(depth).unwrap()),
            Some(*BINANCE_CLIENT_ID),
            UUID4::new(),
            UnixNanos::default(),
            None,
        ))
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        format!("Binance Spot order-book depth must be between 1 and {max}")
    );
}

#[rstest]
#[case::recovery_tier(5000, 6)]
#[case::higher_weight_tier(7500, 3)]
#[tokio::test]
async fn test_request_book_snapshot_paces_requests_by_weight(
    #[case] depth: usize,
    #[case] burst_requests: usize,
) {
    let config = DataTestServerConfig::default();
    let depth_requests = config.depth_requests.clone();
    let addr = start_data_test_server_with_config(config).await;
    let (mut client, mut rx) =
        create_test_data_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}
    let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");

    for _ in 0..=burst_requests {
        client
            .request_book_snapshot(RequestBookSnapshot::new(
                instrument_id,
                Some(NonZeroUsize::new(depth).unwrap()),
                Some(*BINANCE_CLIENT_ID),
                UUID4::new(),
                UnixNanos::default(),
                None,
            ))
            .unwrap();
    }

    for _ in 0..burst_requests {
        let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap();
        assert!(matches!(
            event,
            Some(DataEvent::Response(DataResponse::Book(_)))
        ));
    }

    assert!(
        tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .is_err()
    );
    assert_eq!(depth_requests.load(Ordering::Relaxed), burst_requests);
}

#[rstest]
#[tokio::test]
async fn test_request_book_snapshot_waits_for_extended_cooldown() {
    let config = DataTestServerConfig::default();
    let times = config.depth_request_times.clone();
    let addr = start_data_test_server_with_config(config).await;
    let url = format!("http://{addr}");
    let (mut client, mut rx) = create_test_data_client(url.clone(), format!("ws://{addr}/ws"));
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}
    let throttle = BinanceRawSpotHttpClient::new_with_json_responses(
        BinanceEnvironment::Live,
        Some("test-key".into()),
        Some("test-secret".into()),
        Some(url),
        None,
        None,
        None,
        true,
    )
    .unwrap();

    let started = tokio::time::Instant::now();

    // Exceed the initial burst; the pacing tests cover a full rolling minute with paused time
    let request_count = 7;

    let initial_and_queue = async {
        let initial = throttle
            .post_signed("cooldown", Some(&HashMap::from([("seconds", 11)])))
            .await;

        for _ in 0..request_count {
            client
                .request_book_snapshot(RequestBookSnapshot::new(
                    InstrumentId::from("BTCUSDT.BINANCE"),
                    Some(NonZeroUsize::new(5000).unwrap()),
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
    let extension = throttle.post_signed("cooldown", Some(&extension_params));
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
    assert_eq!(
        times
            .iter()
            .filter(|time| **time < started + Duration::from_secs(30))
            .count(),
        6
    );
}

#[rstest]
#[tokio::test]
async fn test_subscribe_book_deltas_snapshot_keeps_prices_finer_than_tick_separate() {
    let addr = start_data_test_server_with_config(DataTestServerConfig {
        depth_snapshot_levels: 3,
        depth_snapshot_price_exponent: -3,
        ..Default::default()
    })
    .await;
    let (mut client, mut rx) =
        create_test_data_client(format!("http://{addr}"), format!("ws://{addr}/ws"));
    client.connect().await.unwrap();

    client
        .subscribe_book_deltas(SubscribeBookDeltas::new(
            InstrumentId::from("BTCUSDT.BINANCE"),
            BookType::L2_MBP,
            Some(*BINANCE_CLIENT_ID),
            None,
            nautilus_core::UUID4::new(),
            UnixNanos::default(),
            None,
            false,
            None,
            None,
        ))
        .unwrap();

    let Some(Data::BookDeltas(snapshot)) = recv_data(&mut rx, Duration::from_secs(5)).await else {
        panic!("expected REST depth snapshot data");
    };
    let prices: Vec<_> = snapshot.deltas[1..]
        .iter()
        .map(|delta| delta.order.price.as_decimal())
        .collect();
    assert_eq!(
        prices,
        [
            dec!(4200.000),
            dec!(4199.999),
            dec!(4199.998),
            dec!(4200.100),
            dec!(4200.101),
            dec!(4200.102),
        ]
    );
}

#[rstest]
#[tokio::test]
async fn test_subscribe_book_deltas_full_depth_replays_buffered_diff_after_snapshot() {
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

    let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");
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

    assert_eq!(snapshot.sequence, 100);
    assert_eq!(snapshot.ts_event, replayed.ts_event);
    assert_eq!(snapshot.deltas[0].action, BookAction::Clear);
    assert_eq!(snapshot.deltas[1].action, BookAction::Add);
    assert_eq!(snapshot.deltas[1].order.side, Some(OrderSide::Buy));
    assert_eq!(snapshot.deltas[1].order.price.as_decimal(), dec!(42000.00));
    assert_eq!(snapshot.deltas[1].order.size.as_decimal(), dec!(1.00000));
    assert_eq!(
        snapshot.deltas.last().unwrap().flags,
        RecordFlag::F_SNAPSHOT as u8 | RecordFlag::F_LAST as u8
    );

    assert_eq!(replayed.sequence, 101);
    assert_eq!(replayed.deltas[0].action, BookAction::Update);
    assert_eq!(replayed.deltas[0].order.side, Some(OrderSide::Buy));
    assert_eq!(replayed.deltas[0].order.price.as_decimal(), dec!(41999.00));
    assert_eq!(replayed.deltas[0].order.size.as_decimal(), dec!(1.25000));
    assert_eq!(replayed.deltas[0].flags, RecordFlag::F_LAST as u8);
}

#[rstest]
#[case(None)]
#[case(Some(100))]
#[case(Some(1000))]
#[tokio::test]
async fn test_subscribe_book_deltas_json_full_depth_replays_buffered_diff_after_snapshot(
    #[case] interval_ms: Option<u64>,
) {
    let config = DataTestServerConfig {
        json_ws_streams: true,
        ..Default::default()
    };

    let subscriptions = config.subscriptions.clone();
    let unsubscriptions = config.unsubscriptions.clone();
    let addr = start_data_test_server_with_config(config).await;

    let (mut client, mut rx) = create_test_data_client_with_config(BinanceDataClientConfig {
        base_url_http: Some(format!("http://{addr}")),
        base_url_ws: Some(format!("ws://{addr}/ws")),
        spot_market_data_mode: BinanceSpotMarketDataMode::Json,
        ..Default::default()
    });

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

    let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");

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
        interval_ms.map(|speed| Params::new([("update_speed".into(), json!(speed))].into())),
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
        .expect("expected replayed JSON depth diff data");
    let Data::BookDeltas(replayed) = replayed else {
        panic!("expected order book deltas");
    };

    let suffix = if interval_ms == Some(1000) {
        ""
    } else {
        "@100ms"
    };

    let expected_stream = format!("btcusdt@depth{suffix}");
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
        || async { !unsubscriptions.lock().is_empty() },
        Duration::from_secs(5),
    )
    .await;

    assert_eq!(*unsubscriptions.lock(), vec![vec![expected_stream.clone()]]);
    assert_eq!(*subscriptions.lock(), vec![vec![expected_stream]]);
    assert_eq!(snapshot.sequence, 100);
    assert_eq!(snapshot.ts_event, replayed.ts_event);
    assert_eq!(snapshot.deltas[0].action, BookAction::Clear);
    assert_eq!(snapshot.deltas[1].order.price.as_decimal(), dec!(42000.00));
    assert_eq!(snapshot.deltas[1].order.size.as_decimal(), dec!(1.00000));
    assert_eq!(replayed.sequence, 101);
    assert_eq!(replayed.deltas[0].action, BookAction::Update);
    assert_eq!(replayed.deltas[0].order.side, Some(OrderSide::Buy));
    assert_eq!(replayed.deltas[0].order.price.as_decimal(), dec!(41999.00));
    assert_eq!(replayed.deltas[0].order.size.as_decimal(), dec!(1.25000));
    assert_eq!(replayed.deltas[0].flags, RecordFlag::F_LAST as u8);
}

#[rstest]
#[case(None)]
#[case(Some(100))]
#[case(Some(1000))]
#[tokio::test]
async fn test_subscribe_book_deltas_json_full_depth_rebuilds_after_reconnect(
    #[case] interval_ms: Option<u64>,
) {
    let config = DataTestServerConfig {
        depth_snapshot_last_update_ids: vec![100, 100],
        json_ws_streams: true,
        reconnect_signals_remaining: Arc::new(AtomicUsize::new(1)),
        ..Default::default()
    };
    let depth_requests = config.depth_requests.clone();
    let subscriptions = config.subscriptions.clone();
    let unsubscriptions = config.unsubscriptions.clone();
    let addr = start_data_test_server_with_config(config).await;

    let (mut client, mut rx) = create_test_data_client_with_config(BinanceDataClientConfig {
        base_url_http: Some(format!("http://{addr}")),
        base_url_ws: Some(format!("ws://{addr}/ws")),
        spot_market_data_mode: BinanceSpotMarketDataMode::Json,
        ..Default::default()
    });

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

    let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");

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
        interval_ms.map(|speed| Params::new([("update_speed".into(), json!(speed))].into())),
    );

    client.subscribe_book_deltas(cmd).unwrap();

    let first_snapshot = recv_data(&mut rx, Duration::from_secs(5))
        .await
        .expect("expected initial REST depth snapshot data");
    let Data::BookDeltas(first_snapshot) = first_snapshot else {
        panic!("expected order book deltas");
    };

    let first_replayed = recv_data(&mut rx, Duration::from_secs(5))
        .await
        .expect("expected initial replayed JSON depth diff data");
    let Data::BookDeltas(first_replayed) = first_replayed else {
        panic!("expected order book deltas");
    };

    let second_snapshot = recv_data(&mut rx, Duration::from_secs(5))
        .await
        .expect("expected reconnect REST depth snapshot data");
    let Data::BookDeltas(second_snapshot) = second_snapshot else {
        panic!("expected order book deltas");
    };

    let second_replayed = recv_data(&mut rx, Duration::from_secs(5))
        .await
        .expect("expected reconnect replayed JSON depth diff data");
    let Data::BookDeltas(second_replayed) = second_replayed else {
        panic!("expected order book deltas");
    };

    let suffix = if interval_ms == Some(1000) {
        ""
    } else {
        "@100ms"
    };

    let expected_stream = format!("btcusdt@depth{suffix}");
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
        || async { !unsubscriptions.lock().is_empty() },
        Duration::from_secs(5),
    )
    .await;

    assert_eq!(*unsubscriptions.lock(), vec![vec![expected_stream.clone()]]);
    assert_eq!(*subscriptions.lock(), vec![vec![expected_stream]; 2]);
    assert_eq!(first_snapshot.sequence, 100);
    assert_eq!(first_replayed.sequence, 101);
    assert_eq!(second_snapshot.sequence, 100);
    assert_eq!(second_replayed.sequence, 101);
    assert_eq!(depth_requests.load(Ordering::Relaxed), 2);
}

#[rstest]
#[tokio::test]
async fn test_subscribe_book_deltas_full_depth_waits_for_first_diff_before_snapshot() {
    let config = DataTestServerConfig {
        depth_diff_delay: Duration::from_millis(500),
        ..Default::default()
    };
    let depth_requests = config.depth_requests.clone();
    let addr = start_data_test_server_with_config(config).await;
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

    let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");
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

    assert_eq!(snapshot.sequence, 100);
    assert_eq!(snapshot.deltas[0].action, BookAction::Clear);
    assert_eq!(replayed.sequence, 101);
    assert_eq!(replayed.deltas[0].action, BookAction::Update);
}

#[rstest]
#[tokio::test]
async fn test_subscribe_book_deltas_full_depth_keeps_buffered_diffs_across_overlap_retry() {
    let config = DataTestServerConfig {
        depth_snapshot_last_update_ids: vec![99, 100],
        ..Default::default()
    };
    let depth_requests = config.depth_requests.clone();
    let addr = start_data_test_server_with_config(config).await;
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

    let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");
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

    assert_eq!(snapshot.sequence, 100);
    assert_eq!(replayed.sequence, 101);
    assert_eq!(replayed.deltas[0].action, BookAction::Update);
    assert_eq!(depth_requests.load(Ordering::Relaxed), 2);
}

#[rstest]
#[tokio::test]
async fn test_subscribe_book_deltas_full_depth_recovers_live_sequence_gap() {
    let config = DataTestServerConfig {
        depth_diff_repetitions: 2,
        depth_diff_update_stride: 2,
        depth_diff_delay: Duration::from_millis(300),
        depth_snapshot_last_update_ids: vec![100, 103],
        ..Default::default()
    };

    let depth_requests = config.depth_requests.clone();
    let depth_queries = config.depth_queries.clone();
    let addr = start_data_test_server_with_config(config).await;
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

    let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");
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

    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);
    book.apply_deltas(&received[0]).unwrap();
    book.apply_deltas(&received[1]).unwrap();
    let bids_before_recovery = book
        .bids(None)
        .map(|level| (level.price.value.as_decimal(), level.size_decimal()))
        .collect::<Vec<_>>();
    book.apply_deltas(&received[2]).unwrap();
    let bids_after_recovery = book
        .bids(None)
        .map(|level| (level.price.value.as_decimal(), level.size_decimal()))
        .collect::<Vec<_>>();

    assert_eq!(
        received.iter().map(|d| d.sequence).collect::<Vec<_>>(),
        vec![100, 101, 103]
    );
    assert_eq!(received[0].deltas[0].action, BookAction::Clear);
    assert_eq!(received[1].deltas[0].action, BookAction::Update);
    assert_eq!(received[2].deltas[0].action, BookAction::Clear);
    assert_eq!(received[2].deltas.len(), 3);
    assert_eq!(
        bids_before_recovery,
        [
            (dec!(42000.00), dec!(1.00000)),
            (dec!(41999.00), dec!(1.25000))
        ]
    );
    assert_eq!(bids_after_recovery, [(dec!(42000.00), dec!(1.00000))]);
    assert_eq!(book.instrument_id, instrument_id);
    assert_eq!(book.sequence, 103);
    assert_eq!(depth_requests.load(Ordering::Relaxed), 2);
    assert_eq!(
        *depth_queries.lock(),
        vec![
            HashMap::from([
                ("symbol".into(), "BTCUSDT".into()),
                ("limit".into(), "5000".into())
            ]);
            2
        ]
    );
    assert!(
        recv_data(&mut rx, Duration::from_millis(200))
            .await
            .is_none()
    );
}

#[rstest]
#[tokio::test]
async fn test_subscribe_book_deltas_full_depth_resyncs_after_resubscribe() {
    let config = DataTestServerConfig::default();
    let unsubscriptions = config.unsubscriptions.clone();
    let addr = start_data_test_server_with_config(config).await;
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

    let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");

    let subscribe = || {
        SubscribeBookDeltas::new(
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
        )
    };

    client.subscribe_book_deltas(subscribe()).unwrap();

    let mut received = Vec::new();

    for _ in 0..2 {
        let Some(Data::BookDeltas(deltas)) = recv_data(&mut rx, Duration::from_secs(5)).await
        else {
            panic!("expected order book deltas");
        };

        received.push(deltas);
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
    client.subscribe_book_deltas(subscribe()).unwrap();

    for _ in 0..2 {
        let Some(Data::BookDeltas(deltas)) = recv_data(&mut rx, Duration::from_secs(5)).await
        else {
            panic!("expected resynced order book deltas");
        };

        received.push(deltas);
    }

    assert_eq!(
        received.iter().map(|d| d.sequence).collect::<Vec<_>>(),
        vec![100, 101, 100, 101]
    );
    assert_eq!(received[0].deltas[0].action, BookAction::Clear);
    assert_eq!(received[2].deltas[0].action, BookAction::Clear);
    assert_eq!(
        *unsubscriptions.lock(),
        vec![vec!["btcusdt@depth".to_string()]]
    );
}

#[rstest]
#[tokio::test]
async fn test_subscribe_book_deltas_full_depth_rejects_non_overlapping_first_diff() {
    let addr = start_data_test_server_with_config(DataTestServerConfig {
        depth_diff_first_update_id: 103,
        depth_diff_last_update_id: 103,
        depth_diff_repetitions: 4,
        ..Default::default()
    })
    .await;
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

    let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");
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

    assert!(recv_data(&mut rx, Duration::from_secs(1)).await.is_none());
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

    let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");

    // Subscribe first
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

    // Wait for data to arrive
    wait_until_async(
        || {
            let found = rx.try_recv().is_ok_and(|e| matches!(e, DataEvent::Data(_)));
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    while rx.try_recv().is_ok() {}

    // Unsubscribe (should not error)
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

    let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");

    // Subscribe first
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

    // Wait for data to arrive
    wait_until_async(
        || {
            let found = rx.try_recv().is_ok_and(|e| matches!(e, DataEvent::Data(_)));
            async move { found }
        },
        Duration::from_secs(5),
    )
    .await;

    while rx.try_recv().is_ok() {}

    // Unsubscribe (should not error)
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
#[case::sbe(BinanceSpotMarketDataMode::Sbe, "binance-spot-sbe-data-streams")]
#[case::json(BinanceSpotMarketDataMode::Json, "binance-spot-json-data-streams")]
#[tokio::test]
async fn test_connect_emits_socket_state_and_registers_reconnect(
    #[case] mode: BinanceSpotMarketDataMode,
    #[case] endpoint: &str,
) {
    let addr = start_data_test_server().await;
    let base_url_http = format!("http://{addr}");
    let base_url_ws = format!("ws://{addr}/ws");
    let (system_tx, mut system_rx) = tokio::sync::mpsc::unbounded_channel();
    replace_system_event_sender(system_tx);

    let registry = SocketReconnectRegistry::default();
    let (mut client, _rx) =
        registry.scope(|| create_test_data_client_with_mode(base_url_http, base_url_ws, mode));
    client.connect().await.unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), system_rx.recv())
        .await
        .expect("timed out waiting for socket state change")
        .expect("system event channel closed");
    let SystemEvent::SocketState(change) = event;
    let endpoint = ustr::Ustr::from(endpoint);
    let handle = registry.handle(*BINANCE_CLIENT_ID, endpoint).unwrap();

    assert_eq!(change.client_id, *BINANCE_CLIENT_ID);
    assert_eq!(change.venue, Some(*BINANCE_VENUE));
    assert_eq!(change.endpoint, endpoint);
    assert_eq!(change.state, SocketState::Connected);
    assert_eq!(
        handle.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted
    );

    let event = tokio::time::timeout(Duration::from_secs(5), system_rx.recv())
        .await
        .expect("timed out waiting for socket state change")
        .expect("system event channel closed");
    let SystemEvent::SocketState(change) = event;
    assert_eq!(change.client_id, *BINANCE_CLIENT_ID);
    assert_eq!(change.venue, Some(*BINANCE_VENUE));
    assert_eq!(change.endpoint, endpoint);
    assert_eq!(change.state, SocketState::Disconnected);

    client.disconnect().await.unwrap();
    assert!(registry.handle(*BINANCE_CLIENT_ID, endpoint).is_none());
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

    let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");

    // Subscribe to both trades and quotes for the same instrument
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

    // Should receive data events for both subscriptions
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
#[case::single(false, false, false, false)]
#[case::us_single(false, false, false, true)]
#[case::bulk(true, false, false, false)]
#[case::us_bulk(true, false, false, true)]
#[case::bulk_start_bounded(true, true, false, false)]
#[case::bulk_end_bounded(true, false, true, false)]
#[case::start_bounded(false, true, false, false)]
#[case::end_bounded(false, false, true, false)]
#[tokio::test]
async fn test_instrument_request_publication(
    #[case] bulk: bool,
    #[case] has_start: bool,
    #[case] has_end: bool,
    #[case] us: bool,
) {
    let (request_tx, mut requests) = tokio::sync::mpsc::unbounded_channel();

    let addr = start_data_test_server_with_config(DataTestServerConfig {
        exchange_info_requests: Some(request_tx),
        ..Default::default()
    })
    .await;

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);

    let id = InstrumentId::from("BTCUSDT.BINANCE");

    let config = BinanceDataClientConfig {
        us,
        base_url_http: Some(format!("http://{addr}")),
        base_url_ws: Some(format!("ws://{addr}/ws")),
        spot_market_data_mode: BinanceSpotMarketDataMode::Json,
        instrument_status_poll_secs: 0,
        update_instruments_interval_mins: 0,
        instrument_provider: BinanceInstrumentProviderConfig {
            load_all: false,
            load_ids: bulk.then(|| vec![id.to_string()]),
            ..Default::default()
        },
        ..Default::default()
    };

    let mut client = BinanceSpotDataClient::new(*BINANCE_CLIENT_ID, config).unwrap();
    let request_id = UUID4::new();
    let start = has_start.then(|| "2263-01-01T00:00:00Z".parse().unwrap());
    let end = has_end.then(|| "2025-01-01T00:00:00Z".parse().unwrap());
    let bounded = start.is_some() || end.is_some();
    let client_id = ClientId::from("BULK-TEST");
    let params = Params::new([("probe".to_owned(), json!("spot"))].into());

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

    let exchange_info = tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await
        .unwrap()
        .unwrap();

    let response = if us {
        let mut info: serde_json::Value = serde_json::from_str(include_str!(
            "../../../test_data/spot/http_json/exchange_info_response.json"
        ))
        .unwrap();
        let symbol = &mut info["symbols"][0];
        symbol["symbol"] = json!("BTCUSDT");
        symbol["baseAsset"] = json!("BTC");
        symbol["quoteAsset"] = json!("USDT");
        symbol["filters"] = json!([
            {"filterType": "PRICE_FILTER", "minPrice": "0.01", "maxPrice": "100000", "tickSize": "0.01"},
            {"filterType": "LOT_SIZE", "minQty": "0.00001", "maxQty": "9000", "stepSize": "0.00001"}
        ]);
        let mut excluded = symbol.clone();
        excluded["symbol"] = json!("ETHUSDT");
        excluded["baseAsset"] = json!("ETH");
        info["symbols"].as_array_mut().unwrap().push(excluded);
        axum::Json(info).into_response()
    } else {
        sbe_response(build_exchange_info_response(&[
            ("BTCUSDT", "BTC", "USDT", SymbolStatus::Trading),
            ("ETHUSDT", "ETH", "USDT", SymbolStatus::Trading),
        ]))
        .into_response()
    };

    exchange_info.send(response).unwrap();

    let published = if bounded {
        None
    } else {
        let Some(DataEvent::Data(Data::Instrument(instrument))) =
            tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .unwrap()
        else {
            panic!("expected instrument update before the response");
        };

        Some(instrument)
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
    assert_eq!(returned.price_precision(), 8);
    assert_eq!(returned.min_price_increment_precision(), 2);
    assert_eq!(returned.price_increment().as_decimal(), dec!(0.01));
    assert_eq!(returned.size_increment().as_decimal(), dec!(0.00001));
    assert_eq!(returned.min_quantity().unwrap().as_decimal(), dec!(0.00001));
    assert_eq!(returned.max_quantity().unwrap().as_decimal(), dec!(9000));
    assert_eq!(returned.min_price().unwrap().as_decimal(), dec!(0.01));
    assert_eq!(returned.max_price().unwrap().as_decimal(), dec!(100000));

    if let Some(published) = published {
        assert_eq!(published.id(), id);
        assert_eq!(published.ts_init(), returned.ts_init());
        assert_eq!(published.price_increment(), returned.price_increment());
        assert_eq!(published.size_increment(), returned.size_increment());
    }

    client.disconnect().await.unwrap();
    let instruments = client.instruments.load();
    let raw_symbol = id.symbol.inner();
    let http_cached = client.http_client.get_instrument(&raw_symbol);

    let SpotWsClient::JsonPublic(ws) = &client.ws_client else {
        panic!("expected JSON public stream client");
    };

    let ws_cache = ws.instruments_cache();
    let ws_instruments = ws_cache.load();
    let excluded_id = InstrumentId::from("ETHUSDT.BINANCE");
    let excluded_symbol = excluded_id.symbol.inner();

    if bounded {
        assert!(instruments.get(&id).is_none());
        assert!(http_cached.is_none());
        assert!(ws_instruments.get(&raw_symbol).is_none());
    } else {
        for cached in [
            instruments.get(&id).unwrap(),
            http_cached.as_ref().unwrap(),
            ws_instruments.get(&raw_symbol).unwrap(),
        ] {
            assert!(cached.same_definition(&returned));
            assert_eq!(cached.ts_init(), returned.ts_init());
        }
    }

    assert!(instruments.get(&excluded_id).is_none());
    assert!(
        client
            .http_client
            .get_instrument(&excluded_symbol)
            .is_none()
    );
    assert!(ws_instruments.get(&excluded_symbol).is_none());
    assert!(matches!(
        rx.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
}

#[rstest]
#[case::missing(
    "MISSING.BINANCE",
    None,
    false,
    (-5, 1),
    "BTC",
    "Binance instrument MISSING.BINANCE not found"
)]
#[case::excluded(
    "BTCUSDT.BINANCE",
    Some("ETH"),
    false,
    (-5, 1),
    "BTC",
    "Binance instrument BTCUSDT.BINANCE is excluded by the configured venue filters"
)]
#[case::fetch_error("BTCUSDT.BINANCE", None, true, (-5, 1), "BTC", "mock exchangeInfo failure")]
#[case::zero_step_size("BTCUSDT.BINANCE", None, false, (-5, 0), "BTC", "size_increment")]
#[case::blank_base_asset("BTCUSDT.BINANCE", None, false, (-5, 1), " ", "asset code")]
#[case::negative_step_size("BTCUSDT.BINANCE", None, false, (-8, -1), "BTC", "Invalid SBE LOT_SIZE stepSize")]
#[tokio::test]
async fn test_instrument_request_failure(
    #[case] requested: &str,
    #[case] base_filter: Option<&str>,
    #[case] fetch_error: bool,
    #[case] lot_size: (i8, i64),
    #[case] base_asset: &str,
    #[case] expected_reason: &str,
) {
    let (request_tx, mut requests) = tokio::sync::mpsc::unbounded_channel();

    let addr = start_data_test_server_with_config(DataTestServerConfig {
        exchange_info_requests: Some(request_tx),
        ..Default::default()
    })
    .await;

    let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(sender);

    let mut client = BinanceSpotDataClient::new(
        *BINANCE_CLIENT_ID,
        BinanceDataClientConfig {
            base_url_http: Some(format!("http://{addr}")),
            instrument_provider: BinanceInstrumentProviderConfig {
                load_all: false,
                filters: base_filter
                    .map_or_default(|base| HashMap::from([("bases".to_string(), json!(base))])),
                ..Default::default()
            },
            ..Default::default()
        },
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

    let response = if fetch_error {
        (
            StatusCode::BAD_REQUEST,
            [(header::CONTENT_TYPE, "application/json")],
            json!({"code": -1121, "msg": "mock exchangeInfo failure"}).to_string(),
        )
            .into_response()
    } else {
        let (qty_exponent, step_size) = lot_size;
        sbe_response(build_exchange_info_response_with_step_size(
            &[("BTCUSDT", base_asset, "USDT", SymbolStatus::Trading)],
            qty_exponent,
            step_size,
        ))
        .into_response()
    };

    request.send(response).unwrap();

    let Some(DataEvent::RequestFailed(failure)) =
        tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .unwrap()
    else {
        panic!("expected a terminal instrument request failure");
    };

    assert_eq!(failure.request_id, request_id);
    assert!(
        failure.reason.contains(expected_reason),
        "{}",
        failure.reason
    );
    assert!(failure.response.is_none());
    client.disconnect().await.unwrap();
    assert_eq!(client.instruments.load().len(), 0);
    assert!(
        client
            .http_client
            .get_instrument(&instrument_id.symbol.inner())
            .is_none()
    );
    assert!(matches!(
        events.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
}

#[rstest]
#[case::negative(
    Some("1969-12-31T23:59:59Z"),
    None,
    "DateTime timestamp cannot be negative: -1000000000"
)]
#[case::overflow(
    None,
    Some("3000-01-01T00:00:00Z"),
    "DateTime timestamp out of range for UnixNanos: 32503680000000000000"
)]
fn test_instrument_request_refuses_unrepresentable_bounds(
    #[case] start: Option<&str>,
    #[case] end: Option<&str>,
    #[case] expected: &str,
) {
    let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(sender);

    let client = BinanceSpotDataClient::new(
        *BINANCE_CLIENT_ID,
        BinanceDataClientConfig {
            base_url_http: Some("http://127.0.0.1:1".to_string()),
            ..Default::default()
        },
    )
    .unwrap();

    let err = client
        .request_instrument(RequestInstrument::new(
            InstrumentId::from("BTCUSDT.BINANCE"),
            start.map(|bound| bound.parse().unwrap()),
            end.map(|bound| bound.parse().unwrap()),
            Some(*BINANCE_CLIENT_ID),
            UUID4::new(),
            UnixNanos::default(),
            None,
        ))
        .unwrap_err();

    assert_eq!(err.to_string(), expected);
    assert!(matches!(
        events.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
}

#[rstest]
#[case::fetch(
    (StatusCode::BAD_REQUEST, axum::Json(json!({"code": -1121, "msg": "exchange info unavailable"}))).into_response(),
    "Binance error -1121 (HTTP 400): exchange info unavailable"
)]
#[case::decode(sbe_response(Vec::new()).into_response(), "SBE decode error:")]
#[tokio::test]
async fn test_bulk_instrument_request_fails(#[case] reply: Response, #[case] cause: &str) {
    let (request_tx, mut requests) = tokio::sync::mpsc::unbounded_channel();

    let addr = start_data_test_server_with_config(DataTestServerConfig {
        exchange_info_requests: Some(request_tx),
        ..Default::default()
    })
    .await;

    let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(sender);

    let mut client = BinanceSpotDataClient::new(
        *BINANCE_CLIENT_ID,
        BinanceDataClientConfig {
            base_url_http: Some(format!("http://{addr}")),
            ..Default::default()
        },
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
            "failed to fetch Binance Spot instruments: {cause}"
        )),
        "{failure:?}"
    );
    assert_eq!(
        events.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty
    );
}

#[rstest]
#[case::single_reset(false, true)]
#[case::bulk_reset(true, true)]
#[case::bulk_stop(true, false)]
#[tokio::test]
async fn test_shutdown_cancels_instrument_requests(#[case] bulk: bool, #[case] reset: bool) {
    let (request_tx, mut requests) = tokio::sync::mpsc::unbounded_channel();

    let addr = start_data_test_server_with_config(DataTestServerConfig {
        exchange_info_requests: Some(request_tx),
        ..Default::default()
    })
    .await;

    let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(sender);

    let mut client = BinanceSpotDataClient::new(
        *BINANCE_CLIENT_ID,
        BinanceDataClientConfig {
            base_url_http: Some(format!("http://{addr}")),
            spot_market_data_mode: BinanceSpotMarketDataMode::Json,
            ..Default::default()
        },
    )
    .unwrap();

    let id = InstrumentId::from("BTCUSDT.BINANCE");
    let request_id = UUID4::new();

    let request = |id| {
        RequestInstruments::new(
            None,
            None,
            Some(*BINANCE_CLIENT_ID),
            Some(*BINANCE_VENUE),
            id,
            UnixNanos::default(),
            None,
        )
    };

    if bulk {
        client.request_instruments(request(request_id)).unwrap();
    } else {
        client
            .request_instrument(RequestInstrument::new(
                id,
                None,
                None,
                Some(*BINANCE_CLIENT_ID),
                request_id,
                UnixNanos::default(),
                None,
            ))
            .unwrap();
    }

    let blocked = tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await
        .unwrap()
        .unwrap();
    let mut pending = AHashSet::from([request_id]);

    if bulk {
        let queued_id = UUID4::new();
        client.request_instruments(request(queued_id)).unwrap();
        pending.insert(queued_id);
    }

    if reset {
        client.reset().unwrap();
    } else {
        client.stop().unwrap();
    }

    let admission = bulk.then(|| client.request_instruments(request(UUID4::new())));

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

    let _ = blocked.send(
        sbe_response(build_exchange_info_response(&[(
            "BTCUSDT",
            "BTC",
            "USDT",
            SymbolStatus::Trading,
        )]))
        .into_response(),
    );
    client.disconnect().await.unwrap();

    if let Some(admission) = admission {
        assert_eq!(
            admission.unwrap_err().to_string(),
            "task group admission is closed",
        );
    }

    let SpotWsClient::JsonPublic(ws) = &client.ws_client else {
        panic!("expected JSON public stream client");
    };

    assert!(client.instruments.load().is_empty());
    assert!(
        client
            .http_client
            .get_instrument(&id.symbol.inner())
            .is_none()
    );
    assert!(ws.instruments_cache().load().is_empty());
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
#[tokio::test]
async fn test_refresh_retains_halted_symbol_after_explicit_instrument_request() {
    let (request_tx, mut requests) = tokio::sync::mpsc::unbounded_channel();

    let addr = start_data_test_server_with_config(DataTestServerConfig {
        exchange_info_requests: Some(request_tx),
        ..Default::default()
    })
    .await;

    let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(sender);

    let mut client = BinanceSpotDataClient::new(
        *BINANCE_CLIENT_ID,
        BinanceDataClientConfig {
            base_url_http: Some(format!("http://{addr}")),
            base_url_ws: Some(format!("ws://{addr}/ws")),
            spot_market_data_mode: BinanceSpotMarketDataMode::Json,
            instrument_status_poll_secs: 0,
            update_instruments_interval_mins: 0,
            ..Default::default()
        },
    )
    .unwrap();

    let response = |status| {
        sbe_response(build_exchange_info_response(&[(
            "BTCUSDT", "BTC", "USDT", status,
        )]))
        .into_response()
    };

    let serve_bootstrap = async {
        let request = tokio::time::timeout(Duration::from_secs(5), requests.recv())
            .await
            .unwrap()
            .unwrap();
        request.send(response(SymbolStatus::Trading)).unwrap();
        requests
    };

    let (connected, mut requests) = tokio::join!(client.connect(), serve_bootstrap);
    connected.unwrap();

    let Some(DataEvent::Data(Data::Instrument(initial))) = events.recv().await else {
        panic!("expected bootstrap instrument");
    };

    client.config.update_instruments_interval_mins = 1;
    let mut timers = tokio::task::JoinSet::new();
    spawn_instrument_timer(
        &mut timers,
        client.instrument_refresh(Some(AHashSet::new())).unwrap(),
    )
    .await;
    advance_instrument_clock(Duration::from_secs(59)).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(100), requests.recv())
            .await
            .is_err(),
        "instrument refresh started before the configured minute elapsed",
    );
    advance_instrument_clock(Duration::from_secs(1)).await;

    let first = tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await
        .unwrap()
        .unwrap();
    first.send(response(SymbolStatus::Halt)).unwrap();
    let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .unwrap();

    let Some(DataEvent::Data(Data::InstrumentStatus(halted))) = event else {
        panic!("expected halt status, was {event:?}");
    };

    assert_eq!(halted.instrument_id, initial.id());
    assert_eq!(halted.action, MarketStatusAction::Halt);

    let request_id = UUID4::new();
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
    let explicit = tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await
        .unwrap()
        .unwrap();
    explicit.send(response(SymbolStatus::Halt)).unwrap();
    let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .unwrap();

    let Some(DataEvent::Response(DataResponse::Instruments(result))) = event else {
        panic!("expected instruments response, was {event:?}");
    };

    assert_eq!(result.correlation_id, request_id);
    assert!(result.data.is_empty());

    advance_instrument_clock(Duration::from_secs(60)).await;
    let next = tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await
        .unwrap()
        .unwrap();
    next.send(response(SymbolStatus::Halt)).unwrap();
    advance_instrument_clock(Duration::from_secs(60)).await;
    let barrier = tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        events.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty
    );
    client.reset().unwrap();
    let _ = barrier.send(response(SymbolStatus::Halt));
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::poll_first(true)]
#[case::refresh_first(false)]
#[tokio::test]
async fn test_instrument_status_updates_do_not_overlap(#[case] poll_first: bool) {
    let (request_tx, mut requests) = tokio::sync::mpsc::unbounded_channel();

    let addr = start_data_test_server_with_config(DataTestServerConfig {
        exchange_info_requests: Some(request_tx),
        ..Default::default()
    })
    .await;

    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);

    let config = BinanceDataClientConfig {
        base_url_http: Some(format!("http://{addr}")),
        base_url_ws: Some(format!("ws://{addr}/ws")),
        spot_market_data_mode: BinanceSpotMarketDataMode::Json,
        instrument_status_poll_secs: 0,
        update_instruments_interval_mins: 0,
        ..Default::default()
    };

    let mut client = BinanceSpotDataClient::new(*BINANCE_CLIENT_ID, config).unwrap();

    let response = |symbol: &str, base: &str, halt: bool| {
        let status = if halt {
            SymbolStatus::Halt
        } else {
            SymbolStatus::Trading
        };

        sbe_response(build_exchange_info_response(&[(
            symbol, base, "USDT", status,
        )]))
        .into_response()
    };

    let serve_initial = async {
        let request = tokio::time::timeout(Duration::from_secs(5), requests.recv())
            .await
            .unwrap()
            .unwrap();
        request.send(response("BTCUSDT", "BTC", false)).unwrap();
    };

    let mut previous_non_trading = None;
    let refresh = BinanceSpotDataClient::refresh_instrument_cache(
        &client.http_client,
        &client.config.instrument_provider,
        client.config.us,
        &client.instruments,
        &client.status_cache,
        &client.instrument_update_lock,
        (&client.instrument_publish_lock, &client.cancellation_token),
        &client.ws_client,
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

    let btc = InstrumentId::from("BTCUSDT.BINANCE");
    let eth = InstrumentId::from("ETHUSDT.BINANCE");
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
#[case(json!(0))]
#[case(json!(99))]
#[case(json!(101))]
#[case(json!(1001))]
#[case(json!(-100))]
#[case(json!(100.0))]
#[case(json!("100"))]
#[case(json!(true))]
#[case(json!(null))]
#[tokio::test]
async fn test_json_depth_rejects_invalid_update_speed(#[case] speed: serde_json::Value) {
    let (mut client, _rx) = create_test_data_client_with_config(BinanceDataClientConfig {
        spot_market_data_mode: BinanceSpotMarketDataMode::Json,
        ..Default::default()
    });

    let cmd = SubscribeBookDeltas::new(
        InstrumentId::from("BTCUSDT.BINANCE"),
        BookType::L2_MBP,
        Some(*BINANCE_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        NonZeroUsize::new(20),
        false,
        None,
        Some(Params::new([("update_speed".into(), speed.clone())].into())),
    );
    let error = client.subscribe_book_deltas(cmd).unwrap_err();
    assert_eq!(
        error.to_string(),
        format!("Binance Spot JSON update_speed must be 100 or 1000, was {speed}")
    );
}

#[rstest]
#[tokio::test]
async fn test_json_depth_update_speed_changes_after_unsubscribe() {
    let config = DataTestServerConfig {
        json_ws_streams: true,
        ..Default::default()
    };

    let subscriptions = config.subscriptions.clone();
    let unsubscriptions = config.unsubscriptions.clone();
    let addr = start_data_test_server_with_config(config).await;

    let (mut client, _rx) = create_test_data_client_with_config(BinanceDataClientConfig {
        base_url_http: Some(format!("http://{addr}")),
        base_url_ws: Some(format!("ws://{addr}/ws")),
        spot_market_data_mode: BinanceSpotMarketDataMode::Json,
        ..Default::default()
    });

    client.connect().await.unwrap();
    let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");

    let mut cmd = SubscribeBookDeltas::new(
        instrument_id,
        BookType::L2_MBP,
        Some(*BINANCE_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        NonZeroUsize::new(20),
        false,
        None,
        Some(Params::new([("update_speed".into(), json!(100))].into())),
    );
    client.subscribe_book_deltas(cmd.clone()).unwrap();
    client.subscribe_book_deltas(cmd.clone()).unwrap();
    cmd.params = Some(Params::new([("update_speed".into(), json!(1000))].into()));
    let error = client.subscribe_book_deltas(cmd.clone()).unwrap_err();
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
    client.subscribe_book_deltas(cmd).unwrap();
    wait_until_async(
        || async { subscriptions.lock().len() == 2 },
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(
        error.to_string(),
        "unsubscribe before changing Binance Spot book depth or update_speed"
    );
    assert_eq!(
        *subscriptions.lock(),
        vec![vec!["btcusdt@depth20@100ms"], vec!["btcusdt@depth20"]]
    );
    assert_eq!(*unsubscriptions.lock(), vec![vec!["btcusdt@depth20@100ms"]]);
}

#[rstest]
#[case::depth_first(true)]
#[case::deltas_first(false)]
#[tokio::test]
async fn test_subscribe_book_depth_shares_stream_with_deltas(
    #[case] depth_first: bool,
    #[values(false, true)] json: bool,
) {
    let config = DataTestServerConfig {
        json_ws_streams: json,
        ..Default::default()
    };

    let subscriptions = config.subscriptions.clone();
    let unsubscriptions = config.unsubscriptions.clone();
    let addr = start_data_test_server_with_config(config).await;

    let (mut client, mut rx) = create_test_data_client_with_config(BinanceDataClientConfig {
        base_url_http: Some(format!("http://{addr}")),
        base_url_ws: Some(format!("ws://{addr}/ws")),
        spot_market_data_mode: if json {
            BinanceSpotMarketDataMode::Json
        } else {
            BinanceSpotMarketDataMode::Sbe
        },
        api_key: Some(TEST_API_KEY.into()),
        api_secret: Some(TEST_API_SECRET.into()),
        ..Default::default()
    });

    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}
    let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");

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
    client.subscribe_book_depth(depth_cmd.clone()).unwrap();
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

    if json {
        let mut conflicting = depth_cmd;
        conflicting.params = Some(Params::new([("update_speed".into(), json!(1000))].into()));
        let error = client.subscribe_book_depth(conflicting).unwrap_err();
        assert_eq!(
            error.to_string(),
            "unsubscribe before changing Binance Spot book depth or update_speed"
        );
    }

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

    let stream = if json {
        "btcusdt@depth20@100ms"
    } else {
        "btcusdt@depth20"
    };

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
    assert_eq!(depth.bids[0].price.as_decimal(), dec!(42000));
    assert_eq!(depth.bids[0].size.as_decimal(), dec!(1));
    assert_eq!(depth.bids[0].order_id, 0);
    assert_eq!(depth.asks[0].side, Some(OrderSide::Sell));
    assert_eq!(depth.asks[0].price.as_decimal(), dec!(42001));
    assert_eq!(depth.asks[0].size.as_decimal(), dec!(0.5));
    assert_eq!(depth.asks[0].order_id, 0);
    assert_eq!(&depth.bid_counts[..], &[0]);
    assert_eq!(&depth.ask_counts[..], &[0]);
    assert_eq!(
        depth.flags,
        RecordFlag::F_SNAPSHOT as u8 | RecordFlag::F_LAST as u8
    );
    assert_eq!(depth.sequence, if json { 0 } else { 99999 });

    if json {
        assert_eq!(depth.ts_event, depth.ts_init);
    } else {
        assert_eq!(depth.ts_event, UnixNanos::from(1_000_000_000));
    }

    assert_eq!(depth.ts_init, deltas.ts_init);
    assert_eq!(*subscriptions.lock(), vec![vec![stream.to_string()]]);
    assert_eq!(*unsubscriptions.lock(), vec![vec![stream.to_string()]]);
    client.disconnect().await.unwrap();
}
