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

//! Integration tests for the Binance Spot HTTP client using a mock Axum server with SBE encoding.

use std::{collections::HashMap, net::SocketAddr, sync::Arc, time::Duration};

use axum::{
    Router,
    body::Body,
    extract::Query,
    http::{HeaderMap, StatusCode, header},
    response::IntoResponse,
    routing::{delete, get, post},
};
use nautilus_binance::{
    common::enums::{BinanceEnvironment, BinanceSide, BinanceTimeInForce},
    config::BinanceInstrumentProviderConfig,
    spot::{
        enums::BinanceSpotOrderType,
        http::{
            client::{BinanceRawSpotHttpClient, BinanceSpotHttpClient},
            error::BinanceSpotHttpError,
            models::BinanceCancelOpenOrdersResponse,
            query::{AccountInfoParams, DepthParams},
        },
        sbe::spot::{
            SBE_SCHEMA_ID, SBE_SCHEMA_VERSION, order_status::OrderStatus as SbeOrderStatus,
            self_trade_prevention_mode::SelfTradePreventionMode,
        },
    },
};
use nautilus_common::{cache::InstrumentLookupError, testing::wait_until_async};
use nautilus_core::time::get_atomic_clock_realtime;
use nautilus_model::{
    data::BarType,
    enums::{AggregationSource, OrderSide, OrderType, TimeInForce},
    identifiers::{AccountId, ClientOrderId, InstrumentId, VenueOrderId},
    instruments::Instrument,
    types::{Price, Quantity},
};
use nautilus_network::http::HttpClient;
use rstest::rstest;
use ustr::Ustr;

const PING_TEMPLATE_ID: u16 = 101;
const SERVER_TIME_TEMPLATE_ID: u16 = 102;
const DEPTH_TEMPLATE_ID: u16 = 200;
const TRADES_TEMPLATE_ID: u16 = 201;
const KLINES_TEMPLATE_ID: u16 = 203;
const EXCHANGE_INFO_TEMPLATE_ID: u16 = 103;
const NEW_ORDER_FULL_TEMPLATE_ID: u16 = 302;
const ORDER_TEMPLATE_ID: u16 = 304;
const CANCEL_ORDER_TEMPLATE_ID: u16 = 305;
const CANCEL_OPEN_ORDERS_TEMPLATE_ID: u16 = 306;
const CANCEL_ORDER_LIST_TEMPLATE_ID: u16 = 312;
const CANCEL_REPLACE_TEMPLATE_ID: u16 = 307;
const ACCOUNT_TEMPLATE_ID: u16 = 400;
const ORDERS_TEMPLATE_ID: u16 = 308;
const ACCOUNT_TRADES_TEMPLATE_ID: u16 = 401;
const SYMBOL_BLOCK_LENGTH: u16 = 19;
const ORDERS_GROUP_BLOCK_LENGTH: u16 = 162;
const ORDER_BLOCK_LENGTH: u16 = 162;
const KLINES_BLOCK_LENGTH: u16 = 120;
const ACCOUNT_BLOCK_LENGTH: u16 = 64;
const BALANCE_BLOCK_LENGTH: u16 = 17;
const ACCOUNT_TRADE_BLOCK_LENGTH: u16 = 70;
const NEW_ORDER_FULL_BLOCK_LENGTH: u16 = 154;
const CANCEL_ORDER_BLOCK_LENGTH: u16 = 137;

// Filter template IDs (from Binance SBE schema)
const PRICE_FILTER_TEMPLATE_ID: u16 = 1;
const LOT_SIZE_FILTER_TEMPLATE_ID: u16 = 4;

#[derive(Clone, Copy, Debug)]
enum RequiredInstrumentCachePath {
    Trades,
    Bars,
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

/// Builds SBE binary data for a `PRICE_FILTER`.
fn build_sbe_price_filter(exponent: i8, min_price: i64, max_price: i64, tick_size: i64) -> Vec<u8> {
    let mut buf = Vec::new();

    // SBE message header (8 bytes)
    buf.extend_from_slice(&25_u16.to_le_bytes()); // block_length (1 + 8 + 8 + 8 = 25)
    buf.extend_from_slice(&PRICE_FILTER_TEMPLATE_ID.to_le_bytes());
    buf.extend_from_slice(&SBE_SCHEMA_ID.to_le_bytes());
    buf.extend_from_slice(&SBE_SCHEMA_VERSION.to_le_bytes());

    // Filter body
    buf.push(exponent as u8);
    buf.extend_from_slice(&min_price.to_le_bytes());
    buf.extend_from_slice(&max_price.to_le_bytes());
    buf.extend_from_slice(&tick_size.to_le_bytes());

    buf
}

/// Builds SBE binary data for a `LOT_SIZE` filter.
fn build_sbe_lot_size_filter(exponent: i8, min_qty: i64, max_qty: i64, step_size: i64) -> Vec<u8> {
    let mut buf = Vec::new();

    // SBE message header (8 bytes)
    buf.extend_from_slice(&25_u16.to_le_bytes()); // block_length (1 + 8 + 8 + 8 = 25)
    buf.extend_from_slice(&LOT_SIZE_FILTER_TEMPLATE_ID.to_le_bytes());
    buf.extend_from_slice(&SBE_SCHEMA_ID.to_le_bytes());
    buf.extend_from_slice(&SBE_SCHEMA_VERSION.to_le_bytes());

    // Filter body
    buf.push(exponent as u8);
    buf.extend_from_slice(&min_qty.to_le_bytes());
    buf.extend_from_slice(&max_qty.to_le_bytes());
    buf.extend_from_slice(&step_size.to_le_bytes());

    buf
}

fn build_ping_response() -> Vec<u8> {
    create_sbe_header(0, PING_TEMPLATE_ID).to_vec()
}

fn build_server_time_response(time_us: i64) -> Vec<u8> {
    let header = create_sbe_header(8, SERVER_TIME_TEMPLATE_ID);
    let mut buf = Vec::new();
    buf.extend_from_slice(&header);
    buf.extend_from_slice(&time_us.to_le_bytes());
    buf
}

fn build_depth_response(last_update_id: i64, bids: &[(i64, i64)], asks: &[(i64, i64)]) -> Vec<u8> {
    let header = create_sbe_header(10, DEPTH_TEMPLATE_ID);
    let mut buf = Vec::new();
    buf.extend_from_slice(&header);

    // Fixed block: last_update_id, price_exponent, qty_exponent (total 10 bytes)
    buf.extend_from_slice(&last_update_id.to_le_bytes());
    buf.push((-8_i8) as u8); // price_exponent
    buf.push((-8_i8) as u8); // qty_exponent

    // Bids group
    buf.extend_from_slice(&create_group_header(16, bids.len() as u32));
    for (price, qty) in bids {
        buf.extend_from_slice(&price.to_le_bytes());
        buf.extend_from_slice(&qty.to_le_bytes());
    }

    // Asks group
    buf.extend_from_slice(&create_group_header(16, asks.len() as u32));
    for (price, qty) in asks {
        buf.extend_from_slice(&price.to_le_bytes());
        buf.extend_from_slice(&qty.to_le_bytes());
    }

    buf
}

fn build_trades_response(trades: &[(i64, i64, i64, i64, bool)]) -> Vec<u8> {
    let header = create_sbe_header(2, TRADES_TEMPLATE_ID);
    let mut buf = Vec::new();
    buf.extend_from_slice(&header);

    // Fixed block
    buf.push((-8_i8) as u8); // price_exponent
    buf.push((-8_i8) as u8); // qty_exponent

    // Trades group (block_length=42 for trade entries)
    buf.extend_from_slice(&create_group_header(42, trades.len() as u32));
    for (id, price, qty, quote_qty, is_buyer_maker) in trades {
        buf.extend_from_slice(&id.to_le_bytes()); // id
        buf.extend_from_slice(&price.to_le_bytes()); // price
        buf.extend_from_slice(&qty.to_le_bytes()); // qty
        buf.extend_from_slice(&quote_qty.to_le_bytes()); // quoteQty
        buf.extend_from_slice(&1_734_300_000_000_i64.to_le_bytes()); // time
        buf.push(u8::from(*is_buyer_maker)); // isBuyerMaker
        buf.push(1); // isBestMatch
    }

    buf
}

fn build_klines_response(klines: &[(i64, i64, i64, i64, i64, i64, i64)]) -> Vec<u8> {
    // Each tuple: (open_time, open, high, low, close, volume, close_time)
    let header = create_sbe_header(2, KLINES_TEMPLATE_ID);
    let mut buf = Vec::new();
    buf.extend_from_slice(&header);

    buf.push((-8_i8) as u8); // price_exponent
    buf.push((-8_i8) as u8); // qty_exponent

    buf.extend_from_slice(&create_group_header(
        KLINES_BLOCK_LENGTH,
        klines.len() as u32,
    ));

    for (open_time, open, high, low, close, volume, close_time) in klines {
        buf.extend_from_slice(&open_time.to_le_bytes()); // open_time
        buf.extend_from_slice(&open.to_le_bytes()); // open_price
        buf.extend_from_slice(&high.to_le_bytes()); // high_price
        buf.extend_from_slice(&low.to_le_bytes()); // low_price
        buf.extend_from_slice(&close.to_le_bytes()); // close_price
        buf.extend_from_slice(&(*volume as i128).to_le_bytes()); // volume (i128)
        buf.extend_from_slice(&close_time.to_le_bytes()); // close_time
        buf.extend_from_slice(&(*volume as i128).to_le_bytes()); // quote_volume (i128)
        buf.extend_from_slice(&100_i64.to_le_bytes()); // num_trades
        buf.extend_from_slice(&((*volume / 2) as i128).to_le_bytes()); // taker_buy_base_volume
        buf.extend_from_slice(&((*volume / 2) as i128).to_le_bytes()); // taker_buy_quote_volume
    }

    buf
}

pub(super) fn build_single_order_response(
    order_id: i64,
    symbol: &str,
    client_order_id: &str,
    price: i64,
    qty: i64,
) -> Vec<u8> {
    build_single_order_response_with_execution(
        order_id,
        symbol,
        client_order_id,
        price,
        qty,
        0,
        SbeOrderStatus::PartiallyFilled,
    )
}

pub(super) fn build_single_order_response_with_execution(
    order_id: i64,
    symbol: &str,
    client_order_id: &str,
    price: i64,
    qty: i64,
    executed_qty: i64,
    status: SbeOrderStatus,
) -> Vec<u8> {
    let header = create_sbe_header(ORDER_BLOCK_LENGTH, ORDER_TEMPLATE_ID);
    let mut buf = Vec::new();
    buf.extend_from_slice(&header);

    buf.push((-8_i8) as u8); // price_exponent
    buf.push((-8_i8) as u8); // qty_exponent
    buf.extend_from_slice(&order_id.to_le_bytes()); // order_id
    buf.extend_from_slice(&i64::MIN.to_le_bytes()); // order_list_id (None)
    buf.extend_from_slice(&price.to_le_bytes()); // price_mantissa
    buf.extend_from_slice(&qty.to_le_bytes()); // orig_qty
    buf.extend_from_slice(&executed_qty.to_le_bytes());
    let quote_qty = price.checked_mul(executed_qty).unwrap();
    buf.extend_from_slice(&quote_qty.to_le_bytes());
    buf.push(status.into());
    buf.push(1); // time_in_force (GTC)
    buf.push(1); // order_type (LIMIT)
    buf.push(1); // side (BUY)
    buf.extend_from_slice(&i64::MIN.to_le_bytes()); // stop_price (None)
    buf.extend_from_slice(&[0_u8; 16]); // trailing_delta + trailing_time
    buf.extend_from_slice(&i64::MIN.to_le_bytes()); // iceberg_qty (None)
    buf.extend_from_slice(&1_734_300_000_000_i64.to_le_bytes()); // time
    buf.extend_from_slice(&1_734_300_000_000_i64.to_le_bytes()); // update_time
    buf.push(1); // is_working
    buf.extend_from_slice(&1_734_300_000_000_i64.to_le_bytes()); // working_time
    buf.extend_from_slice(&0_i64.to_le_bytes()); // orig_quote_order_qty

    // Pad to block length
    while buf.len() - 8 < ORDER_BLOCK_LENGTH as usize {
        buf.push(0);
    }

    write_var_string(&mut buf, symbol);
    write_var_string(&mut buf, client_order_id);

    buf
}

fn build_exchange_info_response(symbols: &[(&str, &str, &str)]) -> Vec<u8> {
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

    for (symbol, base, quote) in symbols {
        // Fixed block (19 bytes)
        buf.push(0); // status (Trading)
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

        // Filters nested group: 2 SBE-encoded filters (PRICE_FILTER and LOT_SIZE)
        buf.extend_from_slice(&create_group_header(0, 2));

        // PRICE_FILTER: exponent=-2, min=1 (0.01), max=10_000_000 (100000), tick=1 (0.01)
        let price_filter = build_sbe_price_filter(-2, 1, 10_000_000, 1);
        write_var_bytes(&mut buf, &price_filter);

        // LOT_SIZE: exponent=-5, min=1 (0.00001), max=900_000_000 (9000), step=1 (0.00001)
        let lot_filter = build_sbe_lot_size_filter(-5, 1, 900_000_000, 1);
        write_var_bytes(&mut buf, &lot_filter);

        // Empty permission sets nested group
        buf.extend_from_slice(&create_group_header(0, 0));

        // Variable-length strings
        write_var_string(&mut buf, symbol);
        write_var_string(&mut buf, base);
        write_var_string(&mut buf, quote);
    }

    buf
}

fn build_account_response(balances: &[(&str, i64, i64)]) -> Vec<u8> {
    let header = create_sbe_header(ACCOUNT_BLOCK_LENGTH, ACCOUNT_TEMPLATE_ID);
    let mut buf = Vec::new();
    buf.extend_from_slice(&header);

    // Fixed block
    buf.push((-8_i8) as u8); // commission_exponent
    buf.extend_from_slice(&100_i64.to_le_bytes()); // maker_commission
    buf.extend_from_slice(&100_i64.to_le_bytes()); // taker_commission
    buf.extend_from_slice(&100_i64.to_le_bytes()); // buyer_commission
    buf.extend_from_slice(&100_i64.to_le_bytes()); // seller_commission
    buf.push(1); // can_trade
    buf.push(1); // can_withdraw
    buf.push(1); // can_deposit
    buf.push(0); // brokered
    buf.push(0); // require_self_trade_prevention
    buf.push(0); // prevent_sor
    buf.extend_from_slice(&1_734_300_000_000_i64.to_le_bytes()); // update_time
    buf.push(1); // account_type (SPOT)

    // Pad to 64 bytes
    while buf.len() < 8 + ACCOUNT_BLOCK_LENGTH as usize {
        buf.push(0);
    }

    // Balances group
    buf.extend_from_slice(&create_group_header(
        BALANCE_BLOCK_LENGTH,
        balances.len() as u32,
    ));

    for (asset, free, locked) in balances {
        buf.push((-8_i8) as u8); // exponent
        buf.extend_from_slice(&free.to_le_bytes()); // free
        buf.extend_from_slice(&locked.to_le_bytes()); // locked
        write_var_string(&mut buf, asset);
    }

    buf
}

fn build_orders_response(orders: &[(i64, &str, &str, i64, i64)]) -> Vec<u8> {
    let header = create_sbe_header(0, ORDERS_TEMPLATE_ID);
    let mut buf = Vec::new();
    buf.extend_from_slice(&header);

    // Group header
    buf.extend_from_slice(&create_group_header(
        ORDERS_GROUP_BLOCK_LENGTH,
        orders.len() as u32,
    ));

    for (order_id, symbol, client_order_id, price, qty) in orders {
        let order_start = buf.len();

        buf.push((-8_i8) as u8); // price_exponent
        buf.push((-8_i8) as u8); // qty_exponent
        buf.extend_from_slice(&order_id.to_le_bytes()); // order_id
        buf.extend_from_slice(&i64::MIN.to_le_bytes()); // order_list_id (None)
        buf.extend_from_slice(&price.to_le_bytes()); // price_mantissa
        buf.extend_from_slice(&qty.to_le_bytes()); // orig_qty
        buf.extend_from_slice(&0_i64.to_le_bytes()); // executed_qty
        buf.extend_from_slice(&0_i64.to_le_bytes()); // cummulative_quote_qty
        buf.push(1); // status (NEW)
        buf.push(1); // time_in_force (GTC)
        buf.push(1); // order_type (LIMIT)
        buf.push(1); // side (BUY)
        buf.extend_from_slice(&i64::MIN.to_le_bytes()); // stop_price (None)
        buf.extend_from_slice(&[0_u8; 16]); // trailing_delta + trailing_time
        buf.extend_from_slice(&i64::MIN.to_le_bytes()); // iceberg_qty (None)
        buf.extend_from_slice(&1_734_300_000_000_i64.to_le_bytes()); // time
        buf.extend_from_slice(&1_734_300_000_000_i64.to_le_bytes()); // update_time
        buf.push(1); // is_working
        buf.extend_from_slice(&1_734_300_000_000_i64.to_le_bytes()); // working_time
        buf.extend_from_slice(&0_i64.to_le_bytes()); // orig_quote_order_qty

        // Pad to block length
        while buf.len() - order_start < ORDERS_GROUP_BLOCK_LENGTH as usize {
            buf.push(0);
        }

        write_var_string(&mut buf, symbol);
        write_var_string(&mut buf, client_order_id);
    }

    buf
}

#[expect(clippy::type_complexity)]
fn build_account_trades_response(
    trades: &[(i64, i64, &str, &str, i64, i64, i64, bool, bool)],
) -> Vec<u8> {
    let header = create_sbe_header(0, ACCOUNT_TRADES_TEMPLATE_ID);
    let mut buf = Vec::new();
    buf.extend_from_slice(&header);

    // Group header
    buf.extend_from_slice(&create_group_header(
        ACCOUNT_TRADE_BLOCK_LENGTH,
        trades.len() as u32,
    ));

    for (id, order_id, symbol, commission_asset, price, qty, commission, is_buyer, is_maker) in
        trades
    {
        buf.push((-8_i8) as u8); // price_exponent
        buf.push((-8_i8) as u8); // qty_exponent
        buf.push((-8_i8) as u8); // commission_exponent
        buf.extend_from_slice(&id.to_le_bytes()); // id
        buf.extend_from_slice(&order_id.to_le_bytes()); // order_id
        buf.extend_from_slice(&i64::MIN.to_le_bytes()); // order_list_id (None)
        buf.extend_from_slice(&price.to_le_bytes()); // price
        buf.extend_from_slice(&qty.to_le_bytes()); // qty
        buf.extend_from_slice(&(price * qty / 100_000_000).to_le_bytes()); // quote_qty
        buf.extend_from_slice(&commission.to_le_bytes()); // commission
        buf.extend_from_slice(&1_734_300_000_000_i64.to_le_bytes()); // time
        buf.push(u8::from(*is_buyer)); // is_buyer
        buf.push(u8::from(*is_maker)); // is_maker
        buf.push(1); // is_best_match
        write_var_string(&mut buf, symbol);
        write_var_string(&mut buf, commission_asset);
    }

    buf
}

fn build_new_order_response(
    order_id: i64,
    symbol: &str,
    client_order_id: &str,
    price: i64,
    qty: i64,
    executed_qty: i64,
    status: u8,
) -> Vec<u8> {
    let header = create_sbe_header(NEW_ORDER_FULL_BLOCK_LENGTH, NEW_ORDER_FULL_TEMPLATE_ID);
    let mut buf = Vec::new();
    buf.extend_from_slice(&header);

    // Fixed block (154 bytes)
    buf.push((-8_i8) as u8); // price_exponent
    buf.push((-8_i8) as u8); // qty_exponent
    buf.extend_from_slice(&order_id.to_le_bytes()); // order_id
    buf.extend_from_slice(&i64::MIN.to_le_bytes()); // order_list_id (None)
    buf.extend_from_slice(&1_734_300_000_000_i64.to_le_bytes()); // transact_time
    buf.extend_from_slice(&price.to_le_bytes()); // price_mantissa
    buf.extend_from_slice(&qty.to_le_bytes()); // orig_qty_mantissa
    buf.extend_from_slice(&executed_qty.to_le_bytes()); // executed_qty_mantissa
    buf.extend_from_slice(&(price * executed_qty).to_le_bytes()); // cummulative_quote_qty
    buf.push(status); // status (1=NEW, 2=FILLED)
    buf.push(1); // time_in_force (GTC)
    buf.push(1); // order_type (LIMIT)
    buf.push(1); // side (BUY)
    buf.extend_from_slice(&i64::MIN.to_le_bytes()); // stop_price (None)
    buf.extend_from_slice(&[0_u8; 16]); // trailing_delta + trailing_time
    buf.extend_from_slice(&1_734_300_000_000_i64.to_le_bytes()); // working_time
    buf.extend_from_slice(&[0_u8; 22]); // iceberg_qty to working_floor
    buf.push(3); // self_trade_prevention_mode (EXPIRE_MAKER)
    buf.extend_from_slice(&[0_u8; 36]); // trade_group_id to pegged_price
    buf.push(0xff); // expiry_reason (null)

    // Fills group (empty) - block length is 42
    buf.extend_from_slice(&create_group_header(42, 0));

    // Prevented matches group (empty) - block length is 40
    buf.extend_from_slice(&create_group_header(40, 0));

    // Variable strings
    write_var_string(&mut buf, symbol);
    write_var_string(&mut buf, client_order_id);

    buf
}

fn build_cancel_order_response(
    order_id: i64,
    symbol: &str,
    client_order_id: &str,
    orig_client_order_id: &str,
    price: i64,
    qty: i64,
    executed_qty: i64,
) -> Vec<u8> {
    let header = create_sbe_header(CANCEL_ORDER_BLOCK_LENGTH, CANCEL_ORDER_TEMPLATE_ID);
    let mut buf = Vec::new();
    buf.extend_from_slice(&header);

    // Fixed block (137 bytes)
    buf.push((-8_i8) as u8); // price_exponent
    buf.push((-8_i8) as u8); // qty_exponent
    buf.extend_from_slice(&order_id.to_le_bytes()); // order_id
    buf.extend_from_slice(&i64::MIN.to_le_bytes()); // order_list_id (None)
    buf.extend_from_slice(&1_734_300_000_000_i64.to_le_bytes()); // transact_time
    buf.extend_from_slice(&price.to_le_bytes()); // price_mantissa
    buf.extend_from_slice(&qty.to_le_bytes()); // orig_qty_mantissa
    buf.extend_from_slice(&executed_qty.to_le_bytes()); // executed_qty_mantissa
    buf.extend_from_slice(&(price * executed_qty).to_le_bytes()); // cummulative_quote_qty
    buf.push(3); // status (CANCELED)
    buf.push(0); // time_in_force (GTC)
    buf.push(1); // order_type (LIMIT)
    buf.push(1); // side (BUY)
    buf.extend_from_slice(&i64::MIN.to_le_bytes()); // stop_price (None)
    buf.extend_from_slice(&[0_u8; 38]); // trailing_delta to working_floor
    buf.push(3); // self_trade_prevention_mode (EXPIRE_MAKER)
    buf.extend_from_slice(&[0_u8; 28]); // prevented_quantity to pegged_price

    // Variable strings
    write_var_string(&mut buf, symbol);
    write_var_string(&mut buf, orig_client_order_id);
    write_var_string(&mut buf, client_order_id);

    buf
}

fn build_cancel_open_orders_response(orders: &[(i64, &str, &str, &str, i64, i64)]) -> Vec<u8> {
    let header = create_sbe_header(0, CANCEL_OPEN_ORDERS_TEMPLATE_ID);
    let mut buf = Vec::new();
    buf.extend_from_slice(&header);

    // Group header with block_length=0 (embedded messages)
    buf.extend_from_slice(&create_group_header(0, orders.len() as u32));

    // Each item is: u16 length prefix + embedded cancel_order SBE message
    for (order_id, symbol, client_order_id, orig_client_order_id, price, qty) in orders {
        let embedded = build_cancel_order_response(
            *order_id,
            symbol,
            client_order_id,
            orig_client_order_id,
            *price,
            *qty,
            0, // executed_qty
        );
        buf.extend_from_slice(&(embedded.len() as u16).to_le_bytes());
        buf.extend_from_slice(&embedded);
    }

    buf
}

fn build_cancel_order_list_response(
    order_list_id: i64,
    symbol: &str,
    orders: &[(i64, &str)],
) -> Vec<u8> {
    const REPORT_BLOCK_LENGTH: usize = 135;

    let mut buf = Vec::new();
    buf.extend_from_slice(&create_sbe_header(21, CANCEL_ORDER_LIST_TEMPLATE_ID));
    buf.extend_from_slice(&order_list_id.to_le_bytes());
    buf.push(1); // contingency_type (OCO)
    buf.push(2); // list_status_type (ALL_DONE)
    buf.push(2); // list_order_status (ALL_DONE)
    buf.extend_from_slice(&1_734_300_000_000_000_i64.to_le_bytes());
    buf.push((-8_i8) as u8);
    buf.push((-8_i8) as u8);

    buf.extend_from_slice(&8_u16.to_le_bytes());
    buf.extend_from_slice(&(orders.len() as u16).to_le_bytes());
    for (order_id, client_order_id) in orders {
        buf.extend_from_slice(&order_id.to_le_bytes());
        write_var_string(&mut buf, symbol);
        write_var_string(&mut buf, client_order_id);
    }

    buf.extend_from_slice(&(REPORT_BLOCK_LENGTH as u16).to_le_bytes());
    buf.extend_from_slice(&(orders.len() as u16).to_le_bytes());
    for (order_id, orig_client_order_id) in orders {
        let report_start = buf.len();
        buf.extend_from_slice(&order_id.to_le_bytes());
        buf.extend_from_slice(&order_list_id.to_le_bytes());
        buf.extend_from_slice(&1_734_300_000_000_000_i64.to_le_bytes());
        buf.extend_from_slice(&100_000_000_000_i64.to_le_bytes());
        buf.extend_from_slice(&10_000_000_i64.to_le_bytes());
        buf.extend_from_slice(&0_i64.to_le_bytes());
        buf.extend_from_slice(&0_i64.to_le_bytes());
        buf.push(3); // status (CANCELED)
        buf.push(0); // time_in_force (GTC)
        buf.push(1); // order_type (LIMIT)
        buf.push(1); // side (SELL)
        while buf.len() - report_start < REPORT_BLOCK_LENGTH {
            buf.push(0);
        }
        write_var_string(&mut buf, symbol);
        write_var_string(&mut buf, orig_client_order_id);
        write_var_string(&mut buf, "cancel-list");
    }

    write_var_string(&mut buf, "list-cancel");
    write_var_string(&mut buf, symbol);
    buf
}

fn build_mixed_cancel_open_orders_response(
    orders: &[(i64, &str, &str, &str, i64, i64)],
    order_list: &[u8],
) -> Vec<u8> {
    let ordinary = build_cancel_open_orders_response(orders);
    let mut buf = ordinary[..8].to_vec();
    buf.extend_from_slice(&create_group_header(0, orders.len() as u32 + 1));
    buf.extend_from_slice(&ordinary[14..]);
    buf.extend_from_slice(&(order_list.len() as u16).to_le_bytes());
    buf.extend_from_slice(order_list);
    buf
}

#[derive(Clone, Default)]
struct TestServerState {
    request_count: Arc<parking_lot::Mutex<usize>>,
    rate_limit_after: usize,
    cancel_replace_params: Arc<parking_lot::Mutex<Option<HashMap<String, String>>>>,
    new_order_params: Arc<parking_lot::Mutex<Option<HashMap<String, String>>>>,
}

impl TestServerState {
    fn with_rate_limit(limit: usize) -> Self {
        Self {
            request_count: Arc::new(parking_lot::Mutex::new(0)),
            rate_limit_after: limit,
            cancel_replace_params: Arc::default(),
            new_order_params: Arc::default(),
        }
    }

    fn increment_and_check(&self) -> bool {
        let mut count = self.request_count.lock();
        *count += 1;
        self.rate_limit_after > 0 && *count > self.rate_limit_after
    }
}

fn has_auth_headers(headers: &HeaderMap) -> bool {
    headers.contains_key("x-mbx-apikey")
}

async fn wait_for_server(addr: SocketAddr, path: &str) {
    let health_url = format!("http://{addr}{path}");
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
}

fn sbe_response(body: Vec<u8>) -> impl IntoResponse {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/sbe")],
        Body::from(body),
    )
}

fn rate_limit_response() -> impl IntoResponse {
    (
        StatusCode::TOO_MANY_REQUESTS,
        [(header::CONTENT_TYPE, "application/json")],
        Body::from(r#"{"code":-1015,"msg":"Too many requests"}"#),
    )
}

fn unauthorized_response() -> impl IntoResponse {
    (
        StatusCode::UNAUTHORIZED,
        [(header::CONTENT_TYPE, "application/json")],
        Body::from(r#"{"code":-2015,"msg":"Invalid API-key, IP, or permissions for action"}"#),
    )
}

fn no_such_order_response() -> impl IntoResponse {
    (
        StatusCode::BAD_REQUEST,
        [(header::CONTENT_TYPE, "application/json")],
        Body::from(r#"{"code":-2013,"msg":"Order does not exist."}"#),
    )
}

fn create_router(state: Arc<TestServerState>) -> Router {
    let ping_state = state.clone();
    let time_state = state.clone();
    let depth_state = state.clone();
    let trades_state = state.clone();
    let klines_state = state.clone();
    let exchange_info_state = state.clone();
    let account_state = state.clone();
    let account_commission_state = state.clone();
    let open_orders_state = state.clone();
    let all_orders_state = state.clone();
    let order_query_state = state.clone();
    let my_trades_state = state.clone();
    let new_order_state = state.clone();
    let cancel_order_state = state.clone();
    let cancel_replace_state = state.clone();
    let cancel_all_orders_state = state;

    Router::new()
        .route(
            "/api/v3/ping",
            get(move || {
                let state = ping_state.clone();
                async move {
                    if state.increment_and_check() {
                        return rate_limit_response().into_response();
                    }
                    sbe_response(build_ping_response()).into_response()
                }
            }),
        )
        .route(
            "/api/v3/time",
            get(move || {
                let state = time_state.clone();
                async move {
                    if state.increment_and_check() {
                        return rate_limit_response().into_response();
                    }
                    // Current time in microseconds
                    let time_us = jiff::Timestamp::now().as_microsecond();
                    sbe_response(build_server_time_response(time_us)).into_response()
                }
            }),
        )
        .route(
            "/api/v3/depth",
            get(move |Query(params): Query<HashMap<String, String>>| {
                let state = depth_state.clone();
                async move {
                    if state.increment_and_check() {
                        return rate_limit_response().into_response();
                    }

                    let _symbol = params.get("symbol").cloned().unwrap_or_default();
                    let bids = vec![
                        (100_000_000_000_i64, 10_000_000_i64), // 1000.00 @ 0.1
                        (99_900_000_000_i64, 20_000_000_i64),  // 999.00 @ 0.2
                    ];
                    let asks = vec![
                        (100_100_000_000_i64, 15_000_000_i64), // 1001.00 @ 0.15
                        (100_200_000_000_i64, 25_000_000_i64), // 1002.00 @ 0.25
                    ];
                    sbe_response(build_depth_response(12345, &bids, &asks)).into_response()
                }
            }),
        )
        .route(
            "/api/v3/trades",
            get(move |Query(params): Query<HashMap<String, String>>| {
                let state = trades_state.clone();
                async move {
                    if state.increment_and_check() {
                        return rate_limit_response().into_response();
                    }

                    let _symbol = params.get("symbol").cloned().unwrap_or_default();
                    let trades = vec![
                        (
                            1001_i64,
                            100_000_000_000_i64,
                            10_000_000_i64,
                            1_000_000_000_000_i64,
                            true,
                        ),
                        (
                            1002_i64,
                            100_100_000_000_i64,
                            5_000_000_i64,
                            500_500_000_000_i64,
                            false,
                        ),
                    ];
                    sbe_response(build_trades_response(&trades)).into_response()
                }
            }),
        )
        .route(
            "/api/v3/klines",
            get(move |Query(params): Query<HashMap<String, String>>| {
                let state = klines_state.clone();
                async move {
                    if state.increment_and_check() {
                        return rate_limit_response().into_response();
                    }
                    let _symbol = params.get("symbol").cloned().unwrap_or_default();
                    let _interval = params.get("interval").cloned().unwrap_or_default();

                    // Two 1-minute bars: open_time, open, high, low, close, volume, close_time
                    let klines = vec![
                        (
                            1_734_300_000_000_i64, // open_time
                            100_000_000_000_i64,   // open
                            101_000_000_000_i64,   // high
                            99_000_000_000_i64,    // low
                            100_500_000_000_i64,   // close
                            1_000_000_000_i64,     // volume
                            1_734_300_059_999_i64, // close_time
                        ),
                        (
                            1_734_300_060_000_i64,
                            100_500_000_000_i64,
                            102_000_000_000_i64,
                            100_000_000_000_i64,
                            101_500_000_000_i64,
                            1_500_000_000_i64,
                            1_734_300_119_999_i64,
                        ),
                    ];
                    sbe_response(build_klines_response(&klines)).into_response()
                }
            }),
        )
        .route(
            "/api/v3/exchangeInfo",
            get(move || {
                let state = exchange_info_state.clone();
                async move {
                    if state.increment_and_check() {
                        return rate_limit_response().into_response();
                    }
                    let symbols = vec![
                        ("BTCUSDT", "BTC", "USDT"),
                        ("ETHUSDT", "ETH", "USDT"),
                        ("SOLUSDT", "SOL", "USDT"),
                    ];
                    sbe_response(build_exchange_info_response(&symbols)).into_response()
                }
            }),
        )
        .route(
            "/api/v3/account",
            get(move |headers: HeaderMap| {
                let state = account_state.clone();
                async move {
                    if !has_auth_headers(&headers) {
                        return unauthorized_response().into_response();
                    }

                    if state.increment_and_check() {
                        return rate_limit_response().into_response();
                    }
                    let balances = vec![
                        ("BTC", 100_000_000_i64, 50_000_000_i64), // 1.0 free, 0.5 locked
                        ("USDT", 1_000_000_000_000_i64, 0_i64),   // 10000 free, 0 locked
                    ];
                    sbe_response(build_account_response(&balances)).into_response()
                }
            }),
        )
        .route(
            "/api/v3/openOrders",
            get(
                move |headers: HeaderMap, Query(params): Query<HashMap<String, String>>| {
                    let state = open_orders_state.clone();
                    async move {
                        if !has_auth_headers(&headers) {
                            return unauthorized_response().into_response();
                        }

                        if state.increment_and_check() {
                            return rate_limit_response().into_response();
                        }
                        let _symbol = params.get("symbol").cloned().unwrap_or_default();
                        let orders = vec![
                            (
                                12345_i64,
                                "BTCUSDT",
                                "order-1",
                                100_000_000_000_i64,
                                10_000_000_i64,
                            ),
                            (
                                12346_i64,
                                "BTCUSDT",
                                "order-2",
                                99_000_000_000_i64,
                                20_000_000_i64,
                            ),
                        ];
                        sbe_response(build_orders_response(&orders)).into_response()
                    }
                },
            ),
        )
        .route(
            "/api/v3/account/commission",
            get(
                move |headers: HeaderMap, Query(params): Query<HashMap<String, String>>| {
                    let state = account_commission_state.clone();
                    async move {
                        if !has_auth_headers(&headers) {
                            return unauthorized_response().into_response();
                        }

                        if state.increment_and_check() {
                            return rate_limit_response().into_response();
                        }

                        let symbol = params.get("symbol").cloned().unwrap_or_default();
                        let response = serde_json::json!({
                            "symbol": symbol,
                            "standardCommission": {
                                "maker": "0.000123",
                                "taker": "0.000456"
                            }
                        });
                        (
                            StatusCode::OK,
                            [(header::CONTENT_TYPE, "application/json")],
                            Body::from(response.to_string()),
                        )
                            .into_response()
                    }
                },
            ),
        )
        .route(
            "/api/v3/myTrades",
            get(
                move |headers: HeaderMap, Query(params): Query<HashMap<String, String>>| {
                    let state = my_trades_state.clone();
                    async move {
                        if !has_auth_headers(&headers) {
                            return unauthorized_response().into_response();
                        }

                        if state.increment_and_check() {
                            return rate_limit_response().into_response();
                        }
                        let _symbol = params.get("symbol").cloned().unwrap_or_default();
                        let trades = vec![
                            (
                                1001_i64,
                                12345_i64,
                                "BTCUSDT",
                                "BNB",
                                100_000_000_000_i64,
                                10_000_000_i64,
                                100_000_i64,
                                true,
                                false,
                            ),
                            (
                                1002_i64,
                                12345_i64,
                                "BTCUSDT",
                                "BNB",
                                100_000_000_000_i64,
                                5_000_000_i64,
                                50_000_i64,
                                true,
                                true,
                            ),
                        ];
                        sbe_response(build_account_trades_response(&trades)).into_response()
                    }
                },
            ),
        )
        .route(
            "/api/v3/allOrders",
            get(
                move |headers: HeaderMap, Query(params): Query<HashMap<String, String>>| {
                    let state = all_orders_state.clone();
                    async move {
                        if !has_auth_headers(&headers) {
                            return unauthorized_response().into_response();
                        }

                        if state.increment_and_check() {
                            return rate_limit_response().into_response();
                        }
                        let _symbol = params.get("symbol").cloned().unwrap_or_default();

                        // Return a mix of open and filled orders for history
                        let orders = vec![
                            (
                                12345_i64,
                                "BTCUSDT",
                                "order-1",
                                100_000_000_000_i64,
                                10_000_000_i64,
                            ),
                            (
                                12346_i64,
                                "BTCUSDT",
                                "order-2",
                                99_000_000_000_i64,
                                20_000_000_i64,
                            ),
                            (
                                12347_i64,
                                "BTCUSDT",
                                "order-3",
                                101_000_000_000_i64,
                                15_000_000_i64,
                            ),
                        ];
                        sbe_response(build_orders_response(&orders)).into_response()
                    }
                },
            ),
        )
        .route(
            "/api/v3/order/cancelReplace",
            post(
                move |headers: HeaderMap, Query(params): Query<HashMap<String, String>>| {
                    let state = cancel_replace_state.clone();
                    async move {
                        if !has_auth_headers(&headers) {
                            return unauthorized_response().into_response();
                        }

                        let symbol = params
                            .get("symbol")
                            .cloned()
                            .unwrap_or_else(|| "BTCUSDT".to_string());
                        let client_order_id = params
                            .get("newClientOrderId")
                            .cloned()
                            .unwrap_or_else(|| "replace-order".to_string());
                        *state.cancel_replace_params.lock() = Some(params);
                        let canceled = build_cancel_order_response(
                            12345,
                            &symbol,
                            "CR-test",
                            "original-order",
                            100_000_000_000,
                            10_000_000,
                            0,
                        );
                        let replacement = build_new_order_response(
                            99998,
                            &symbol,
                            &client_order_id,
                            100_000_000_000,
                            10_000_000,
                            0,
                            1,
                        );
                        let mut response =
                            create_sbe_header(2, CANCEL_REPLACE_TEMPLATE_ID).to_vec();
                        response.extend_from_slice(&[0, 0]);
                        response.extend_from_slice(
                            &u16::try_from(canceled.len()).unwrap().to_le_bytes(),
                        );
                        response.extend_from_slice(&canceled);
                        response.extend_from_slice(
                            &u32::try_from(replacement.len()).unwrap().to_le_bytes(),
                        );
                        response.extend_from_slice(&replacement);
                        sbe_response(response).into_response()
                    }
                },
            ),
        )
        .route(
            "/api/v3/order",
            post(
                move |headers: HeaderMap, Query(params): Query<HashMap<String, String>>| {
                    let state = new_order_state.clone();
                    async move {
                        if !has_auth_headers(&headers) {
                            return unauthorized_response().into_response();
                        }

                        if state.increment_and_check() {
                            return rate_limit_response().into_response();
                        }

                        let symbol = params
                            .get("symbol")
                            .cloned()
                            .unwrap_or_else(|| "BTCUSDT".to_string());
                        let client_order_id = params
                            .get("newClientOrderId")
                            .cloned()
                            .unwrap_or_else(|| "test-order-1".to_string());
                        *state.new_order_params.lock() = Some(params);
                        sbe_response(build_new_order_response(
                            99999,
                            &symbol,
                            &client_order_id,
                            100_000_000_000, // price: 1000.00
                            10_000_000,      // qty: 0.1
                            0,               // executed: 0
                            1,               // status: NEW
                        ))
                        .into_response()
                    }
                },
            )
            .get(
                move |headers: HeaderMap, Query(params): Query<HashMap<String, String>>| {
                    let state = order_query_state.clone();
                    async move {
                        if !has_auth_headers(&headers) {
                            return unauthorized_response().into_response();
                        }

                        if state.increment_and_check() {
                            return rate_limit_response().into_response();
                        }

                        let symbol = params
                            .get("symbol")
                            .cloned()
                            .unwrap_or_else(|| "BTCUSDT".to_string());
                        let order_id = params
                            .get("orderId")
                            .and_then(|s| s.parse().ok())
                            .unwrap_or(12345);

                        if order_id == 99999 {
                            return no_such_order_response().into_response();
                        }

                        let client_order_id = params
                            .get("origClientOrderId")
                            .cloned()
                            .unwrap_or_else(|| "order-1".to_string());
                        sbe_response(build_single_order_response(
                            order_id,
                            &symbol,
                            &client_order_id,
                            100_000_000_000, // price
                            10_000_000,      // qty
                        ))
                        .into_response()
                    }
                },
            )
            .delete(
                move |headers: HeaderMap, Query(params): Query<HashMap<String, String>>| {
                    let state = cancel_order_state.clone();
                    async move {
                        if !has_auth_headers(&headers) {
                            return unauthorized_response().into_response();
                        }

                        if state.increment_and_check() {
                            return rate_limit_response().into_response();
                        }

                        let symbol = params
                            .get("symbol")
                            .cloned()
                            .unwrap_or_else(|| "BTCUSDT".to_string());
                        let order_id = params
                            .get("orderId")
                            .and_then(|s| s.parse().ok())
                            .unwrap_or(12345);
                        let orig_client_order_id = params
                            .get("origClientOrderId")
                            .cloned()
                            .unwrap_or_else(|| "orig-order-1".to_string());
                        sbe_response(build_cancel_order_response(
                            order_id,
                            &symbol,
                            "cancel-req-1",
                            &orig_client_order_id,
                            100_000_000_000, // price
                            10_000_000,      // qty
                            0,               // executed
                        ))
                        .into_response()
                    }
                },
            ),
        )
        .route(
            "/api/v3/openOrders",
            delete(
                move |headers: HeaderMap, Query(params): Query<HashMap<String, String>>| {
                    let state = cancel_all_orders_state.clone();
                    async move {
                        if !has_auth_headers(&headers) {
                            return unauthorized_response().into_response();
                        }

                        if state.increment_and_check() {
                            return rate_limit_response().into_response();
                        }

                        let symbol = params
                            .get("symbol")
                            .cloned()
                            .unwrap_or_else(|| "BTCUSDT".to_string());
                        let orders = vec![
                            (
                                12345_i64,
                                symbol.as_str(),
                                "cancel-1",
                                "order-1",
                                100_000_000_000_i64,
                                10_000_000_i64,
                            ),
                            (
                                12346_i64,
                                symbol.as_str(),
                                "cancel-2",
                                "order-2",
                                99_000_000_000_i64,
                                20_000_000_i64,
                            ),
                        ];
                        let order_list = build_cancel_order_list_response(
                            9001,
                            symbol.as_str(),
                            &[(12347, "order-3"), (12348, "order-4")],
                        );
                        sbe_response(build_mixed_cancel_open_orders_response(
                            &orders,
                            &order_list,
                        ))
                        .into_response()
                    }
                },
            ),
        )
}

async fn start_test_server(state: Arc<TestServerState>) -> SocketAddr {
    let router = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });

    wait_for_server(addr, "/api/v3/ping").await;
    addr
}

#[rstest]
#[tokio::test]
async fn test_ping_returns_success() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");

    let client = BinanceRawSpotHttpClient::new(
        BinanceEnvironment::Live,
        None,
        None,
        Some(base_url),
        None,
        Some(60),
        None,
    )
    .unwrap();

    let result = client.ping().await;
    result.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_server_time_returns_valid_timestamp() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");

    let client = BinanceRawSpotHttpClient::new(
        BinanceEnvironment::Live,
        None,
        None,
        Some(base_url),
        None,
        Some(60),
        None,
    )
    .unwrap();

    let time = client.server_time().await.unwrap();
    assert!(time > 0);
}

#[rstest]
#[tokio::test]
async fn test_depth_returns_order_book() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");

    let client = BinanceRawSpotHttpClient::new(
        BinanceEnvironment::Live,
        None,
        None,
        Some(base_url),
        None,
        Some(60),
        None,
    )
    .unwrap();

    let params = DepthParams {
        symbol: "BTCUSDT".to_string(),
        limit: Some(5),
    };
    let depth = client.depth(&params).await.unwrap();

    assert_eq!(depth.last_update_id, 12345);
    assert_eq!(depth.bids.len(), 2);
    assert_eq!(depth.asks.len(), 2);
    assert_eq!(depth.bids[0].price_mantissa, 100_000_000_000);
    assert_eq!(depth.asks[0].price_mantissa, 100_100_000_000);
}

#[rstest]
#[tokio::test]
async fn test_trades_returns_recent_trades() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");

    let client = BinanceRawSpotHttpClient::new(
        BinanceEnvironment::Live,
        None,
        None,
        Some(base_url),
        None,
        Some(60),
        None,
    )
    .unwrap();

    let trades = client.trades("BTCUSDT", Some(10)).await.unwrap();

    assert_eq!(trades.trades.len(), 2);
    assert_eq!(trades.trades[0].id, 1001);
    assert!(trades.trades[0].is_buyer_maker);
    assert_eq!(trades.trades[1].id, 1002);
    assert!(!trades.trades[1].is_buyer_maker);
}

#[rstest]
#[tokio::test]
async fn test_exchange_info_returns_symbols() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");

    let client = BinanceRawSpotHttpClient::new(
        BinanceEnvironment::Live,
        None,
        None,
        Some(base_url),
        None,
        Some(60),
        None,
    )
    .unwrap();

    let info = client.exchange_info().await.unwrap();

    assert_eq!(info.symbols.len(), 3);
    assert_eq!(info.symbols[0].symbol, "BTCUSDT");
    assert_eq!(info.symbols[0].base_asset, "BTC");
    assert_eq!(info.symbols[0].quote_asset, "USDT");
    assert_eq!(info.symbols[1].symbol, "ETHUSDT");
    assert_eq!(info.symbols[2].symbol, "SOLUSDT");
}

#[rstest]
#[tokio::test]
async fn test_account_requires_credentials() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");

    let client = BinanceRawSpotHttpClient::new(
        BinanceEnvironment::Live,
        None,
        None,
        Some(base_url),
        None,
        Some(60),
        None,
    )
    .unwrap();

    let params = AccountInfoParams {
        omit_zero_balances: None,
    };
    let result = client.account(&params).await;

    result.unwrap_err();
}

#[rstest]
#[tokio::test]
async fn test_account_with_credentials_succeeds() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");

    let client = BinanceRawSpotHttpClient::new(
        BinanceEnvironment::Live,
        Some("test_api_key".to_string()),
        Some("test_api_secret".to_string()),
        Some(base_url),
        None,
        Some(60),
        None,
    )
    .unwrap();

    let params = AccountInfoParams {
        omit_zero_balances: None,
    };
    let account = client.account(&params).await.unwrap();

    assert!(account.can_trade);
    assert!(account.can_withdraw);
    assert!(account.can_deposit);
    assert_eq!(account.balances.len(), 2);
    assert_eq!(account.balances[0].asset, "BTC");
    assert_eq!(account.balances[1].asset, "USDT");
}

#[rstest]
#[tokio::test]
async fn test_open_orders_requires_credentials() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");

    let client = BinanceRawSpotHttpClient::new(
        BinanceEnvironment::Live,
        None,
        None,
        Some(base_url),
        None,
        Some(60),
        None,
    )
    .unwrap();

    let result = client.open_orders(Some("BTCUSDT")).await;

    result.unwrap_err();
}

#[rstest]
#[tokio::test]
async fn test_open_orders_with_credentials_succeeds() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");

    let client = BinanceRawSpotHttpClient::new(
        BinanceEnvironment::Live,
        Some("test_api_key".to_string()),
        Some("test_api_secret".to_string()),
        Some(base_url),
        None,
        Some(60),
        None,
    )
    .unwrap();

    let orders = client.open_orders(Some("BTCUSDT")).await.unwrap();

    assert_eq!(orders.len(), 2);
    assert_eq!(orders[0].order_id, 12345);
    assert_eq!(orders[0].symbol, "BTCUSDT");
    assert_eq!(orders[0].client_order_id, "order-1");
    assert_eq!(orders[1].order_id, 12346);
}

#[rstest]
#[tokio::test]
async fn test_my_trades_requires_credentials() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");

    let client = BinanceRawSpotHttpClient::new(
        BinanceEnvironment::Live,
        None,
        None,
        Some(base_url),
        None,
        Some(60),
        None,
    )
    .unwrap();

    let result = client
        .account_trades("BTCUSDT", None, None, None, None)
        .await;

    result.unwrap_err();
}

#[rstest]
#[tokio::test]
async fn test_my_trades_with_credentials_succeeds() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");

    let client = BinanceRawSpotHttpClient::new(
        BinanceEnvironment::Live,
        Some("test_api_key".to_string()),
        Some("test_api_secret".to_string()),
        Some(base_url),
        None,
        Some(60),
        None,
    )
    .unwrap();

    let trades = client
        .account_trades("BTCUSDT", None, None, None, None)
        .await
        .unwrap();

    assert_eq!(trades.len(), 2);
    assert_eq!(trades[0].id, 1001);
    assert_eq!(trades[0].order_id, 12345);
    assert!(trades[0].is_buyer);
    assert!(!trades[0].is_maker);
    assert_eq!(trades[1].id, 1002);
    assert!(trades[1].is_maker);
}

#[rstest]
#[tokio::test]
async fn test_rate_limit_triggers_after_threshold() {
    // wait_for_server calls ping once, so limit=3 allows 2 test pings before rate limit
    let state = Arc::new(TestServerState::with_rate_limit(3));
    let addr = start_test_server(state).await;
    let base_url = format!("http://{addr}");

    let client = BinanceRawSpotHttpClient::new(
        BinanceEnvironment::Live,
        None,
        None,
        Some(base_url),
        None,
        Some(60),
        None,
    )
    .unwrap();

    client.ping().await.unwrap();
    client.ping().await.unwrap();

    let result = client.ping().await;
    assert!(result.is_err());
}

#[rstest]
#[tokio::test]
async fn test_instrument_requests_refresh_venue_symbols() {
    let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let captured = count.clone();
    let app = Router::new().route(
        "/api/v3/exchangeInfo",
        get(move || {
            let captured = captured.clone();
            async move {
                let symbols = if captured.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0 {
                    vec![("BTCUSDT", "BTC", "USDT")]
                } else {
                    vec![("ETHUSDT", "ETH", "USDT")]
                };
                sbe_response(build_exchange_info_response(&symbols))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = BinanceSpotHttpClient::new(
        BinanceEnvironment::Live,
        get_atomic_clock_realtime(),
        None,
        None,
        Some(url),
        None,
        Some(5),
        None,
    )
    .unwrap();

    let first = client.request_instruments().await.unwrap();
    let second = client.request_instruments().await.unwrap();
    server.abort();

    assert_eq!(count.load(std::sync::atomic::Ordering::Relaxed), 2);
    assert_eq!(first.len(), 1);
    assert_eq!(second.len(), 1);
    assert_eq!(first[0].id(), InstrumentId::from("BTCUSDT.BINANCE"));
    assert_eq!(second[0].id(), InstrumentId::from("ETHUSDT.BINANCE"));
}

#[rstest]
#[tokio::test]
async fn test_domain_client_request_instruments() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");

    let client = BinanceSpotHttpClient::new(
        BinanceEnvironment::Live,
        get_atomic_clock_realtime(),
        None,
        None,
        Some(base_url),
        None,
        Some(60),
        None,
    )
    .unwrap();

    let instruments = client.request_instruments().await.unwrap();

    assert_eq!(instruments.len(), 3);
}

#[rstest]
#[tokio::test]
async fn test_domain_client_applies_instrument_selection_fallback_fees_and_cache_replacement() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");
    let client = BinanceSpotHttpClient::new(
        BinanceEnvironment::Live,
        get_atomic_clock_realtime(),
        None,
        None,
        Some(base_url),
        None,
        Some(60),
        None,
    )
    .unwrap();
    let eth_only = BinanceInstrumentProviderConfig {
        load_all: false,
        load_ids: Some(vec!["ETHUSDT.BINANCE".to_string()]),
        filters: HashMap::from([
            ("bases".to_string(), serde_json::json!("ETH")),
            ("quotes".to_string(), serde_json::json!(["USDT"])),
        ]),
        ..Default::default()
    };

    let instruments = client
        .request_instruments_with_config(&eth_only, false)
        .await
        .unwrap();

    assert_eq!(instruments.len(), 1);
    assert_eq!(instruments[0].id(), InstrumentId::from("ETHUSDT.BINANCE"));
    assert!(client.get_instrument(&Ustr::from("ETHUSDT")).is_some());
    assert!(client.get_instrument(&Ustr::from("BTCUSDT")).is_none());

    let btc_only = BinanceInstrumentProviderConfig {
        load_all: false,
        load_ids: Some(vec!["BTCUSDT.BINANCE".to_string()]),
        ..Default::default()
    };
    let refreshed = client
        .request_instruments_with_config(&btc_only, false)
        .await
        .unwrap();

    assert_eq!(refreshed.len(), 1);
    assert_eq!(refreshed[0].id(), InstrumentId::from("BTCUSDT.BINANCE"));
    assert!(client.get_instrument(&Ustr::from("ETHUSDT")).is_none());
    assert!(client.get_instrument(&Ustr::from("BTCUSDT")).is_some());
}

#[rstest]
#[tokio::test]
async fn test_domain_client_uses_exact_spot_commission_rates_when_enabled() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");
    let client = BinanceSpotHttpClient::new(
        BinanceEnvironment::Live,
        get_atomic_clock_realtime(),
        Some("test-key".to_string()),
        Some("test-secret".to_string()),
        Some(base_url),
        None,
        Some(60),
        None,
    )
    .unwrap();
    let config = BinanceInstrumentProviderConfig {
        filters: HashMap::from([("symbols".to_string(), serde_json::json!("BTCUSDT"))]),
        query_commission_rates: true,
        ..Default::default()
    };

    let instruments = client
        .request_instruments_with_config(&config, false)
        .await
        .unwrap();

    assert_eq!(instruments.len(), 1);
    assert_eq!(instruments[0].id(), InstrumentId::from("BTCUSDT.BINANCE"));
}

#[rstest]
#[tokio::test]
async fn test_new_order_requires_credentials() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");

    let client = BinanceRawSpotHttpClient::new(
        BinanceEnvironment::Live,
        None,
        None,
        Some(base_url),
        None,
        Some(60),
        None,
    )
    .unwrap();

    let result = client
        .new_order(
            "BTCUSDT",
            BinanceSide::Buy,
            BinanceSpotOrderType::Limit,
            Some(BinanceTimeInForce::Gtc),
            Some("0.1"),
            Some("50000.00"),
            None,
            None,
        )
        .await;

    result.unwrap_err();
}

#[rstest]
#[tokio::test]
async fn test_new_order_with_credentials_succeeds() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");

    let client = BinanceRawSpotHttpClient::new(
        BinanceEnvironment::Live,
        Some("test_api_key".to_string()),
        Some("test_api_secret".to_string()),
        Some(base_url),
        None,
        Some(60),
        None,
    )
    .unwrap();

    let order = client
        .new_order(
            "BTCUSDT",
            BinanceSide::Buy,
            BinanceSpotOrderType::Limit,
            Some(BinanceTimeInForce::Gtc),
            Some("0.1"),
            Some("50000.00"),
            Some("my-order-123"),
            None,
        )
        .await
        .unwrap();

    assert_eq!(order.order_id, 99999);
    assert_eq!(order.symbol, "BTCUSDT");
    assert_eq!(order.client_order_id, "my-order-123");
    assert_eq!(
        order.self_trade_prevention_mode,
        SelfTradePreventionMode::ExpireMaker
    );
}

#[rstest]
#[tokio::test]
async fn test_cancel_order_requires_credentials() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");

    let client = BinanceRawSpotHttpClient::new(
        BinanceEnvironment::Live,
        None,
        None,
        Some(base_url),
        None,
        Some(60),
        None,
    )
    .unwrap();

    let result = client.cancel_order("BTCUSDT", Some(12345), None).await;

    result.unwrap_err();
}

#[rstest]
#[tokio::test]
async fn test_cancel_order_with_credentials_succeeds() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");

    let client = BinanceRawSpotHttpClient::new(
        BinanceEnvironment::Live,
        Some("test_api_key".to_string()),
        Some("test_api_secret".to_string()),
        Some(base_url),
        None,
        Some(60),
        None,
    )
    .unwrap();

    let order = client
        .cancel_order("BTCUSDT", Some(12345), None)
        .await
        .unwrap();

    assert_eq!(order.order_id, 12345);
    assert_eq!(order.symbol, "BTCUSDT");
    assert_eq!(
        order.self_trade_prevention_mode,
        SelfTradePreventionMode::ExpireMaker
    );
}

#[rstest]
#[tokio::test]
async fn test_cancel_all_orders_requires_credentials() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");

    let client = BinanceRawSpotHttpClient::new(
        BinanceEnvironment::Live,
        None,
        None,
        Some(base_url),
        None,
        Some(60),
        None,
    )
    .unwrap();

    let result = client.cancel_open_orders("BTCUSDT").await;

    result.unwrap_err();
}

#[rstest]
#[tokio::test]
async fn test_cancel_all_orders_with_credentials_succeeds() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");

    let client = BinanceRawSpotHttpClient::new(
        BinanceEnvironment::Live,
        Some("test_api_key".to_string()),
        Some("test_api_secret".to_string()),
        Some(base_url),
        None,
        Some(60),
        None,
    )
    .unwrap();

    let orders = client.cancel_open_order_responses("BTCUSDT").await.unwrap();

    assert_eq!(orders.len(), 3);
    assert!(matches!(
        &orders[0],
        BinanceCancelOpenOrdersResponse::Order(order) if order.order_id == 12345
    ));
    assert!(matches!(
        &orders[1],
        BinanceCancelOpenOrdersResponse::Order(order) if order.order_id == 12346
    ));
    let BinanceCancelOpenOrdersResponse::OrderList(order_list) = &orders[2] else {
        panic!("Expected typed order-list response");
    };
    assert_eq!(order_list.order_list_id, 9001);
    assert_eq!(order_list.orders.len(), 2);
    assert_eq!(order_list.order_reports.len(), 2);

    let orders = client.cancel_open_orders("BTCUSDT").await.unwrap();

    assert_eq!(
        orders
            .iter()
            .map(|order| order.order_id)
            .collect::<Vec<_>>(),
        vec![12345, 12346, 12347, 12348],
    );
}

async fn create_domain_client_with_instruments(
    base_url: String,
    api_key: Option<String>,
    api_secret: Option<String>,
) -> BinanceSpotHttpClient {
    let client = BinanceSpotHttpClient::new(
        BinanceEnvironment::Live,
        get_atomic_clock_realtime(),
        api_key,
        api_secret,
        Some(base_url),
        None,
        Some(60),
        None,
    )
    .unwrap();

    // Cache instruments for domain methods
    client.request_instruments().await.unwrap();
    client
}

#[rstest]
#[case::trades(RequiredInstrumentCachePath::Trades)]
#[case::bars(RequiredInstrumentCachePath::Bars)]
#[tokio::test]
async fn test_public_market_data_request_missing_cached_instrument_returns_lookup_error(
    #[case] path: RequiredInstrumentCachePath,
) {
    let client = BinanceSpotHttpClient::new(
        BinanceEnvironment::Live,
        get_atomic_clock_realtime(),
        None,
        None,
        Some("http://127.0.0.1:9".to_string()),
        None,
        Some(1),
        None,
    )
    .unwrap();
    let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");

    let result = match path {
        RequiredInstrumentCachePath::Trades => {
            client.request_trades(instrument_id, None).await.map(|_| ())
        }
        RequiredInstrumentCachePath::Bars => {
            let bar_type = BarType::from("BTCUSDT.BINANCE-1-MINUTE-LAST-EXTERNAL");
            client
                .request_bars(bar_type, None, None, None)
                .await
                .map(|_| ())
        }
    };

    assert_eq!(
        result.unwrap_err().to_string(),
        InstrumentLookupError::not_found(instrument_id).to_string()
    );
}

#[rstest]
#[tokio::test]
async fn test_domain_request_trades() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");

    let client = create_domain_client_with_instruments(base_url, None, None).await;
    let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");

    let trades = client
        .request_trades(instrument_id, Some(10))
        .await
        .unwrap();

    assert_eq!(trades.len(), 2);
    assert_eq!(trades[0].instrument_id, instrument_id);
}

#[rstest]
#[tokio::test]
async fn test_domain_request_order_status_reports_open() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");

    let client = create_domain_client_with_instruments(
        base_url,
        Some("test_api_key".to_string()),
        Some("test_api_secret".to_string()),
    )
    .await;
    let account_id = AccountId::from("BINANCE-001");
    let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");

    let reports = client
        .request_order_status_reports(account_id, Some(instrument_id), None, None, true, None)
        .await
        .unwrap();

    assert_eq!(reports.len(), 2);
    assert_eq!(reports[0].venue_order_id, VenueOrderId::from("12345"));
    assert_eq!(reports[1].venue_order_id, VenueOrderId::from("12346"));
}

#[rstest]
#[tokio::test]
async fn test_domain_request_fill_reports() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");

    let client = create_domain_client_with_instruments(
        base_url,
        Some("test_api_key".to_string()),
        Some("test_api_secret".to_string()),
    )
    .await;
    let account_id = AccountId::from("BINANCE-001");
    let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");

    let reports = client
        .request_fill_reports(account_id, instrument_id, None, None, None, None)
        .await
        .unwrap();

    assert_eq!(reports.len(), 2);
    assert_eq!(reports[0].venue_order_id, VenueOrderId::from("12345"));
}

#[rstest]
#[case::no_display_qty(OrderType::Limit, false, None, "LIMIT", None, None)]
#[case::below_quantity(OrderType::Limit, false, None, "LIMIT", Some("0.04"), Some("0.04"))]
#[case::equal_to_quantity(OrderType::Limit, false, None, "LIMIT", Some("0.1"), None)]
#[case::above_quantity(OrderType::Limit, false, None, "LIMIT", Some("0.2"), None)]
#[case::stop_limit(
    OrderType::StopLimit,
    false,
    Some("49000.00"),
    "STOP_LOSS_LIMIT",
    None,
    None
)]
#[case::limit_if_touched(
    OrderType::LimitIfTouched,
    false,
    Some("48000.00"),
    "TAKE_PROFIT_LIMIT",
    None,
    None
)]
#[case::limit_maker(OrderType::Limit, true, None, "LIMIT_MAKER", None, None)]
#[tokio::test]
async fn test_domain_submit_order(
    #[case] order_type: OrderType,
    #[case] post_only: bool,
    #[case] trigger_price: Option<&str>,
    #[case] expected_type: &str,
    #[case] display_qty: Option<&str>,
    #[case] expected_iceberg_qty: Option<&str>,
) {
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let base_url = format!("http://{addr}");

    let client = create_domain_client_with_instruments(
        base_url,
        Some("test_api_key".to_string()),
        Some("test_api_secret".to_string()),
    )
    .await;
    let account_id = AccountId::from("BINANCE-001");
    let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");
    let client_order_id = ClientOrderId::from("my-order-123");

    let report = client
        .submit_order(
            account_id,
            instrument_id,
            client_order_id,
            OrderSide::Buy,
            order_type,
            Quantity::from("0.1"),
            TimeInForce::Gtc,
            Some(Price::from("50000.00")),
            trigger_price.map(Price::from),
            post_only,
            false,
            display_qty.map(Quantity::from),
            true,
        )
        .await
        .unwrap();

    let params = state.new_order_params.lock().take().unwrap();
    assert_eq!(report.venue_order_id, VenueOrderId::from("99999"));
    assert_eq!(report.client_order_id, Some(client_order_id));
    assert_eq!(params["symbol"], "BTCUSDT");
    assert_eq!(params["type"], expected_type);
    assert_eq!(params["side"], "BUY");
    assert_eq!(params["price"], "50000.00");
    assert_eq!(params.get("stopPrice").map(String::as_str), trigger_price);
    assert_eq!(
        params.get("timeInForce").map(String::as_str),
        (!post_only).then_some("GTC")
    );
    assert_eq!(params["quantity"], "0.1");
    assert_eq!(
        params.get("icebergQty").map(String::as_str),
        expected_iceberg_qty
    );
}

#[rstest]
#[case::stop_limit_buy(OrderType::StopLimit, OrderSide::Buy, true, false)]
#[case::stop_limit_sell(OrderType::StopLimit, OrderSide::Sell, true, false)]
#[case::lit_buy(OrderType::LimitIfTouched, OrderSide::Buy, true, false)]
#[case::lit_sell(OrderType::LimitIfTouched, OrderSide::Sell, true, false)]
#[case::no_credentials(OrderType::StopLimit, OrderSide::Buy, false, false)]
#[case::quote_quantity(OrderType::StopLimit, OrderSide::Buy, false, true)]
#[tokio::test]
async fn test_domain_submit_conditional_post_only_denied_before_signing(
    #[case] order_type: OrderType,
    #[case] side: OrderSide,
    #[case] authenticated: bool,
    #[case] quote_quantity: bool,
) {
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let client = create_domain_client_with_instruments(
        format!("http://{addr}"),
        authenticated.then(|| "test_api_key".to_string()),
        authenticated.then(|| "test_api_secret".to_string()),
    )
    .await;
    let requests = *state.request_count.lock();

    let error = client
        .submit_order(
            AccountId::from("BINANCE-001"),
            InstrumentId::from("BTCUSDT.BINANCE"),
            ClientOrderId::from("conditional-post-only"),
            side,
            order_type,
            Quantity::from("0.1"),
            TimeInForce::Gtc,
            Some(Price::from("50000.00")),
            Some(Price::from("50000.00")),
            true,
            quote_quantity,
            None,
            true,
        )
        .await
        .unwrap_err();

    let expected = if quote_quantity {
        "quoteOrderQty is only supported for MARKET orders"
    } else {
        "UNSUPPORTED_POST_ONLY"
    };

    assert!(
        matches!(
            error.downcast_ref::<BinanceSpotHttpError>(),
            Some(BinanceSpotHttpError::ValidationError(reason)) if reason == expected
        ),
        "{error}"
    );
    assert_eq!(*state.request_count.lock(), requests);
    assert_eq!(*state.new_order_params.lock(), None);
}

#[rstest]
#[tokio::test]
async fn test_domain_cancel_order() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");

    let client = create_domain_client_with_instruments(
        base_url,
        Some("test_api_key".to_string()),
        Some("test_api_secret".to_string()),
    )
    .await;
    let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");

    let venue_order_id = client
        .cancel_order(instrument_id, Some(VenueOrderId::from("12345")), None)
        .await
        .unwrap();

    assert_eq!(venue_order_id, VenueOrderId::from("12345"));
}

#[rstest]
#[tokio::test]
async fn test_cancel_replace_order_sends_cancel_new_client_order_id() {
    let state = Arc::new(TestServerState::default());
    let addr = start_test_server(state.clone()).await;
    let base_url = format!("http://{addr}");

    let client = BinanceRawSpotHttpClient::new(
        BinanceEnvironment::Live,
        Some("test_api_key".to_string()),
        Some("test_api_secret".to_string()),
        Some(base_url),
        None,
        Some(60),
        None,
    )
    .unwrap();

    let response = client
        .cancel_replace_order(
            "BTCUSDT",
            BinanceSide::Buy,
            BinanceSpotOrderType::Limit,
            Some(BinanceTimeInForce::Gtc),
            Some("0.1"),
            Some("1000.00"),
            Some(12345),
            None,
            Some("CR-test"),
            Some("replace-1"),
        )
        .await
        .unwrap();

    assert_eq!(response.client_order_id, "replace-1");
    let params = state.cancel_replace_params.lock().clone().unwrap();
    assert_eq!(
        params.get("cancelOrderId").map(String::as_str),
        Some("12345")
    );
    assert_eq!(
        params.get("cancelNewClientOrderId").map(String::as_str),
        Some("CR-test")
    );
    assert_eq!(
        params.get("newClientOrderId").map(String::as_str),
        Some("replace-1")
    );
}

#[rstest]
#[tokio::test]
async fn test_domain_cancel_all_orders() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");

    let client = create_domain_client_with_instruments(
        base_url,
        Some("test_api_key".to_string()),
        Some("test_api_secret".to_string()),
    )
    .await;
    let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");

    let canceled_orders = client.cancel_all_orders(instrument_id).await.unwrap();

    assert_eq!(canceled_orders.len(), 4);
    assert_eq!(canceled_orders[0].0, VenueOrderId::from("12345"));
    assert_eq!(canceled_orders[1].0, VenueOrderId::from("12346"));
    assert_eq!(canceled_orders[2].0, VenueOrderId::from("12347"));
    assert_eq!(canceled_orders[3].0, VenueOrderId::from("12348"));
}

#[rstest]
#[tokio::test]
async fn test_domain_request_bars() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");

    let client = create_domain_client_with_instruments(base_url, None, None).await;
    let bar_type = BarType::from("BTCUSDT.BINANCE-1-MINUTE-LAST-EXTERNAL");

    assert_eq!(bar_type.aggregation_source(), AggregationSource::External);

    let bars = client
        .request_bars(bar_type, None, None, Some(2))
        .await
        .unwrap();

    assert_eq!(bars.len(), 2);
    assert_eq!(bars[0].bar_type, bar_type);
    assert_eq!(bars[1].bar_type, bar_type);
}

#[rstest]
#[tokio::test]
async fn test_domain_request_order_status() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");

    let client = create_domain_client_with_instruments(
        base_url,
        Some("test_api_key".to_string()),
        Some("test_api_secret".to_string()),
    )
    .await;
    let account_id = AccountId::from("BINANCE-001");
    let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");
    let venue_order_id = VenueOrderId::from("12345");

    let report = client
        .request_order_status_report(account_id, instrument_id, Some(venue_order_id), None)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(report.venue_order_id, venue_order_id);
    assert_eq!(report.instrument_id, instrument_id);
}

#[rstest]
#[tokio::test]
async fn test_domain_request_order_status_returns_none_for_missing_order() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");

    let client = create_domain_client_with_instruments(
        base_url,
        Some("test_api_key".to_string()),
        Some("test_api_secret".to_string()),
    )
    .await;
    let account_id = AccountId::from("BINANCE-001");
    let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");
    let venue_order_id = VenueOrderId::from("99999");

    let report = client
        .request_order_status_report(account_id, instrument_id, Some(venue_order_id), None)
        .await
        .unwrap();

    assert!(report.is_none());
}

#[rstest]
#[tokio::test]
async fn test_domain_request_order_status_reports_history() {
    let addr = start_test_server(Arc::new(TestServerState::default())).await;
    let base_url = format!("http://{addr}");

    let client = create_domain_client_with_instruments(
        base_url,
        Some("test_api_key".to_string()),
        Some("test_api_secret".to_string()),
    )
    .await;
    let account_id = AccountId::from("BINANCE-001");
    let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");

    // Request all orders (not just open ones)
    let reports = client
        .request_order_status_reports(account_id, Some(instrument_id), None, None, false, None)
        .await
        .unwrap();

    assert_eq!(reports.len(), 3);
    assert_eq!(reports[0].venue_order_id, VenueOrderId::from("12345"));
    assert_eq!(reports[1].venue_order_id, VenueOrderId::from("12346"));
    assert_eq!(reports[2].venue_order_id, VenueOrderId::from("12347"));
}
