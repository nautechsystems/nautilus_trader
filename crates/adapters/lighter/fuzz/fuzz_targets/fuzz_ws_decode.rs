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

#![no_main]

//! Fuzz Lighter WebSocket frame decoding and streaming payload conversion.

use nautilus_lighter::{
    common::enums::{LighterCandleResolution, LighterTradeType},
    http::models::{LighterBinaryOptionPositions, LighterTrade},
    websocket::{
        messages::{
            LighterBinaryOptionMarketStatsFrame, LighterMarketStatsPayload,
            LighterSpotMarketStatsPayload, LighterTicker, LighterWsCandle, LighterWsChannelKind,
            LighterWsFrame, LighterWsOrderBook,
        },
        parse::{
            parse_ws_bar, parse_ws_funding_rate_update, parse_ws_index_price_update,
            parse_ws_mark_price_update, parse_ws_order_book_deltas, parse_ws_order_book_depth,
            parse_ws_quote_tick, parse_ws_spot_index_price_update, parse_ws_trade_tick,
        },
    },
};
use nautilus_live::fuzz::fuzz_target;

#[path = "../common/mod.rs"]
mod common;

fn check_order_book(book: &LighterWsOrderBook, timestamp: u64, is_snapshot: bool) {
    for instrument in common::all_instruments() {
        let first =
            parse_ws_order_book_deltas(book, instrument, timestamp, is_snapshot, common::TS_INIT);
        let second =
            parse_ws_order_book_deltas(book, instrument, timestamp, is_snapshot, common::TS_INIT);

        match (&first, &second) {
            (Ok(deltas), Ok(repeat)) => {
                common::assert_ws_book_deltas(book, instrument, deltas, is_snapshot);
                common::assert_deltas_equal(deltas, repeat);
            }
            (Err(_), Err(_)) => {}
            _ => panic!("parse_ws_order_book_deltas must be deterministic"),
        }

        if is_snapshot {
            let depth = parse_ws_order_book_depth(book, instrument, timestamp, common::TS_INIT);
            if let Ok(depth) = depth {
                common::assert_ws_book_depth(book, instrument, &depth);
            }
        }
    }
}

fn check_frame(frame: &LighterWsFrame) {
    let fixtures = common::fixture_instruments();

    match frame {
        LighterWsFrame::OrderBookSnapshot {
            order_book,
            timestamp,
            ..
        } => check_order_book(order_book, *timestamp, true),
        LighterWsFrame::OrderBook {
            order_book,
            timestamp,
            ..
        } => check_order_book(order_book, *timestamp, false),
        LighterWsFrame::TickerSnapshot {
            ticker, timestamp, ..
        }
        | LighterWsFrame::Ticker {
            ticker, timestamp, ..
        } => check_ticker(ticker, *timestamp),
        LighterWsFrame::TradeSnapshot {
            trades,
            liquidation_trades,
            ..
        }
        | LighterWsFrame::Trade {
            trades,
            liquidation_trades,
            ..
        } => check_trades(trades.iter().chain(liquidation_trades)),
        LighterWsFrame::CandleSnapshot { candles, .. } | LighterWsFrame::Candle { candles, .. } => {
            check_candles(candles);
        }
        LighterWsFrame::MarketStats {
            market_stats,
            timestamp,
            ..
        } => {
            let check_stats = |stats| {
                let _ =
                    parse_ws_mark_price_update(stats, &fixtures.perp, *timestamp, common::TS_INIT);
                let _ =
                    parse_ws_index_price_update(stats, &fixtures.perp, *timestamp, common::TS_INIT);
                let _ = parse_ws_funding_rate_update(
                    stats,
                    &fixtures.perp,
                    *timestamp,
                    common::TS_INIT,
                );
            };

            match market_stats {
                LighterMarketStatsPayload::All(map) => map.values().for_each(check_stats),
                LighterMarketStatsPayload::One(one) => check_stats(one.as_ref()),
            }
        }
        LighterWsFrame::SpotMarketStats {
            spot_market_stats,
            timestamp,
            ..
        } => {
            let check_spot = |stats| {
                let _ = parse_ws_spot_index_price_update(
                    stats,
                    &fixtures.spot,
                    *timestamp,
                    common::TS_INIT,
                );
            };

            match spot_market_stats {
                LighterSpotMarketStatsPayload::All(map) => map.values().for_each(check_spot),
                LighterSpotMarketStatsPayload::One(one) => check_spot(one.as_ref()),
            }
        }
        LighterWsFrame::AccountOrders { orders, .. }
        | LighterWsFrame::AccountAllOrdersSnapshot { orders, .. }
        | LighterWsFrame::AccountAllOrders { orders, .. } => {
            orders
                .values()
                .flatten()
                .for_each(common::check_order_report);
        }
        LighterWsFrame::AccountAllTradesSnapshot { trades, .. } => {
            trades.iter().for_each(common::check_fill_report);
        }
        LighterWsFrame::AccountAllTrades { trades, .. } => {
            trades
                .values()
                .flatten()
                .for_each(common::check_fill_report);
        }
        LighterWsFrame::AccountAllPositionsSnapshot {
            positions,
            bo_positions,
            ..
        }
        | LighterWsFrame::AccountAllPositions {
            positions,
            bo_positions,
            ..
        } => {
            positions.values().for_each(common::check_position_report);

            if let Some(LighterBinaryOptionPositions::Positions(map)) = bo_positions {
                map.values()
                    .for_each(common::check_binary_option_position_report);
            }
        }
        LighterWsFrame::AccountAllAssets { assets, .. } => {
            for asset in assets.values() {
                let _ = common::check_asset_balance(asset);
            }
        }
        LighterWsFrame::UserStats { stats, .. } => {
            let _ = common::check_user_stats_margin(stats);
        }
        LighterWsFrame::Shutdown { .. }
        | LighterWsFrame::AccountTxSubscribed { .. }
        | LighterWsFrame::AccountTx { .. }
        | LighterWsFrame::AccountAllSnapshot { .. }
        | LighterWsFrame::AccountAll { .. }
        | LighterWsFrame::AccountMarketSnapshot { .. }
        | LighterWsFrame::AccountMarket { .. }
        | LighterWsFrame::Height { .. } => {}
    }
}

fn check_ticker(ticker: &LighterTicker, timestamp: u64) {
    let one_sided = ticker.b.price.is_zero()
        || ticker.b.size.is_zero()
        || ticker.a.price.is_zero()
        || ticker.a.size.is_zero();

    for instrument in common::all_instruments() {
        let result = parse_ws_quote_tick(ticker, instrument, timestamp, common::TS_INIT);

        if one_sided {
            assert!(
                matches!(result, Ok(None)),
                "one-sided ticker must return Ok(None), was {result:?}",
            );
        } else if let Ok(Some(quote)) = result {
            common::assert_quote_tick(ticker, &quote, instrument);
        }
    }
}

fn check_trades<'a>(trades: impl Iterator<Item = &'a LighterTrade>) {
    for trade in trades {
        for instrument in common::all_instruments() {
            let result = parse_ws_trade_tick(trade, instrument, common::TS_INIT);

            if trade.trade_type == LighterTradeType::MarketSettlement {
                assert!(
                    result.is_err(),
                    "market-settlement row must not parse as TradeTick",
                );
            }
        }
    }
}

fn check_candles(candles: &[LighterWsCandle]) {
    let fixtures = common::fixture_instruments();

    for candle in candles {
        if let Ok(bar) = parse_ws_bar(
            &fixtures.perp,
            candle,
            LighterCandleResolution::OneMinute,
            common::TS_INIT,
        ) {
            common::assert_bar_ohlc(&bar);
        }
    }
}

fuzz_target!(|data: &[u8]| {
    let Some(data) = common::capped(data) else {
        return;
    };

    if let Ok(text) = std::str::from_utf8(data)
        && let Some(kind) = LighterWsChannelKind::from_wire_str(text)
    {
        assert_eq!(
            LighterWsChannelKind::from_wire_str(kind.as_wire_str()),
            Some(kind)
        );
    }

    if let Ok(frame) = serde_json::from_slice::<LighterWsFrame>(data) {
        check_frame(&frame);
    }

    if let Ok(bo_frame) = serde_json::from_slice::<LighterBinaryOptionMarketStatsFrame>(data)
        && let Ok(encoded) = serde_json::to_string(&bo_frame)
    {
        let decoded: LighterBinaryOptionMarketStatsFrame = serde_json::from_str(&encoded)
            .expect("re-serialized bo_market_stats frame must decode");
        assert_eq!(decoded, bo_frame);
    }

    if let Ok(book) = serde_json::from_slice::<LighterWsOrderBook>(data) {
        check_order_book(&book, book.last_updated_at, true);
        check_order_book(&book, book.last_updated_at, false);
    }
});
