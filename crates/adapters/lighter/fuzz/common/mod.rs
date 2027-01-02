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

//! Shared fixtures and invariant checks for Lighter fuzz targets.
//!
//! Each target compiles this module separately and uses a subset of it.

#![allow(dead_code)]

use std::sync::LazyLock;

use nautilus_core::UnixNanos;
use nautilus_lighter::{
    common::{
        enums::{LighterOrderTimeInForce, LighterTradeType},
        symbol::MarketRegistry,
    },
    http::{
        models::{
            LighterBinaryOptionPosition, LighterEvents, LighterOrder, LighterOrderBookDetails,
            LighterTrade,
        },
        parse::{
            parse_binary_option_events_instruments_with_status,
            parse_order_book_details_instruments_with_status,
        },
    },
    websocket::{
        messages::{
            LighterAsset, LighterPosition, LighterTicker, LighterUserStats, LighterWsOrderBook,
        },
        parse::{
            account_balance_from_lighter_asset, margin_balance_from_user_stats_with_currency,
            parse_ws_binary_option_position_status_report, parse_ws_fill_report,
            parse_ws_order_status_report, parse_ws_position_status_report,
        },
    },
};
use nautilus_model::{
    data::{Bar, OrderBookDelta, OrderBookDeltas, OrderBookDepth, QuoteTick, depth::DEPTH10_LEN},
    enums::{BookAction, OrderSide, PositionSide, RecordFlag},
    identifiers::{AccountId, InstrumentId},
    instruments::{CurrencyPair, Instrument, InstrumentAny},
    types::{AccountBalance, Currency, MarginBalance, Money, Price, Quantity},
};
use rust_decimal::Decimal;

// Sized so all captured JSON fixtures in `test_data/` fit without truncation
pub(crate) const MAX_INPUT: usize = 16_384;

pub(crate) const TS_INIT: UnixNanos = UnixNanos::new(1_700_000_000_000_000_000);

pub(crate) fn capped(data: &[u8]) -> Option<&[u8]> {
    (data.len() <= MAX_INPUT).then_some(data)
}

pub(crate) fn account_id() -> AccountId {
    AccountId::from("LIGHTER-001")
}

pub(crate) struct FixtureInstruments {
    pub(crate) perp: InstrumentAny,
    pub(crate) spot: InstrumentAny,
    pub(crate) binary_option: InstrumentAny,
}

static FIXTURE_INSTRUMENTS: LazyLock<FixtureInstruments> = LazyLock::new(|| {
    let details: LighterOrderBookDetails =
        serde_json::from_str(include_str!("../../test_data/http_order_book_details.json"))
            .expect("order book details fixture must deserialize");
    let perp_registry = MarketRegistry::new();
    let perp_items = parse_order_book_details_instruments_with_status(
        &perp_registry,
        &details.order_book_details,
        &details.spot_order_book_details,
        TS_INIT,
    )
    .expect("order book details fixture must parse");
    let perp = perp_items
        .into_iter()
        .next()
        .expect("order book details fixture must contain a perp")
        .0;

    let spot_id = InstrumentId::from("ETH/USDC-SPOT.LIGHTER");
    let spot_price_inc = Price::from_decimal_dp(Decimal::new(1, 2), 2).unwrap();
    let spot_size_inc = Quantity::from_decimal_dp(Decimal::new(1, 4), 4).unwrap();
    let spot = InstrumentAny::CurrencyPair(
        CurrencyPair::builder()
            .instrument_id(spot_id)
            .raw_symbol(spot_id.symbol)
            .base_currency(Currency::ETH())
            .quote_currency(Currency::USDC())
            .price_precision(2)
            .size_precision(4)
            .price_increment(spot_price_inc)
            .size_increment(spot_size_inc)
            .ts_event(TS_INIT)
            .ts_init(TS_INIT)
            .build()
            .expect("spot fixture must build"),
    );

    let events: LighterEvents = serde_json::from_str(include_str!(
        "../../test_data/http_binary_option_events.json"
    ))
    .expect("binary option events fixture must deserialize");
    let bo_registry = MarketRegistry::new();
    let bo_items = parse_binary_option_events_instruments_with_status(
        &bo_registry,
        &events.events,
        None,
        TS_INIT,
    )
    .expect("binary option events fixture must parse");
    let binary_option = bo_items
        .into_iter()
        .next()
        .expect("binary option events fixture must contain a binary option")
        .0;

    FixtureInstruments {
        perp,
        spot,
        binary_option,
    }
});

pub(crate) fn fixture_instruments() -> &'static FixtureInstruments {
    &FIXTURE_INSTRUMENTS
}

pub(crate) fn all_instruments() -> [&'static InstrumentAny; 3] {
    let fixtures = fixture_instruments();
    [&fixtures.perp, &fixtures.spot, &fixtures.binary_option]
}

pub(crate) fn assert_ws_book_deltas(
    book: &LighterWsOrderBook,
    instrument: &InstrumentAny,
    deltas: &OrderBookDeltas,
    is_snapshot: bool,
) {
    let expected_levels = book.bids.len() + book.asks.len();
    let expected_len = expected_levels + usize::from(is_snapshot);
    let expected_seq =
        u64::try_from(book.nonce).expect("accepted book must have non-negative nonce");

    assert_eq!(deltas.instrument_id, instrument.id());
    assert_eq!(deltas.sequence, expected_seq);
    assert_eq!(deltas.deltas.len(), expected_len);

    assert_delta_framing(&deltas.deltas, instrument.id(), expected_seq, is_snapshot);

    let level_deltas = if is_snapshot {
        &deltas.deltas[1..]
    } else {
        &deltas.deltas[..]
    };

    for (idx, delta) in level_deltas.iter().enumerate() {
        assert_level_delta(delta, idx < book.bids.len(), is_snapshot);
    }
}

fn assert_delta_framing(
    deltas: &[OrderBookDelta],
    instrument_id: InstrumentId,
    expected_seq: u64,
    is_snapshot: bool,
) {
    let snapshot_flag = if is_snapshot {
        RecordFlag::F_SNAPSHOT as u8
    } else {
        0
    };

    let last_idx = deltas.len() - 1;
    for (idx, delta) in deltas.iter().enumerate() {
        let last_flag = if idx == last_idx {
            RecordFlag::F_LAST as u8
        } else {
            0
        };

        assert_eq!(delta.instrument_id, instrument_id);
        assert_eq!(delta.sequence, expected_seq);
        assert_eq!(delta.flags, snapshot_flag | last_flag);

        let expect_clear = is_snapshot && idx == 0;
        assert_eq!(delta.action == BookAction::Clear, expect_clear);
    }
}

fn assert_level_delta(delta: &OrderBookDelta, is_bid: bool, is_snapshot: bool) {
    let expected_side = if is_bid {
        OrderSide::Buy
    } else {
        OrderSide::Sell
    };

    let expected_action = if is_snapshot {
        BookAction::Add
    } else if delta.order.size.is_zero() {
        BookAction::Delete
    } else {
        BookAction::Update
    };

    assert_eq!(delta.order.side, Some(expected_side));
    assert_eq!(delta.order.order_id, 0);
    assert_eq!(delta.action, expected_action);
}

pub(crate) fn assert_ws_book_depth(
    book: &LighterWsOrderBook,
    instrument: &InstrumentAny,
    depth: &OrderBookDepth,
) {
    let expected_seq =
        u64::try_from(book.nonce).expect("accepted depth must have non-negative nonce");
    let expected_bids = book.bids.len().min(DEPTH10_LEN);
    let expected_asks = book.asks.len().min(DEPTH10_LEN);

    assert_eq!(depth.instrument_id, instrument.id());
    assert_eq!(depth.sequence, expected_seq);
    assert_eq!(depth.flags, RecordFlag::F_SNAPSHOT as u8);

    for (idx, count) in depth.bid_counts.iter().enumerate() {
        let expected_count = u32::from(idx < expected_bids);
        assert_eq!(*count, expected_count);
    }

    for (idx, count) in depth.ask_counts.iter().enumerate() {
        let expected_count = u32::from(idx < expected_asks);
        assert_eq!(*count, expected_count);
    }
}

pub(crate) fn assert_deltas_equal(left: &OrderBookDeltas, right: &OrderBookDeltas) {
    assert_eq!(left.instrument_id, right.instrument_id);
    assert_eq!(left.sequence, right.sequence);
    assert_eq!(left.flags, right.flags);
    assert_eq!(left.ts_event, right.ts_event);
    assert_eq!(left.ts_init, right.ts_init);
    assert_eq!(left.deltas.len(), right.deltas.len());

    for (lhs, rhs) in left.deltas.iter().zip(&right.deltas) {
        assert_eq!(lhs.instrument_id, rhs.instrument_id);
        assert_eq!(lhs.action, rhs.action);
        assert_eq!(lhs.order.side, rhs.order.side);
        assert_eq!(lhs.order.price, rhs.order.price);
        assert_eq!(lhs.order.price.precision, rhs.order.price.precision);
        assert_eq!(lhs.order.size, rhs.order.size);
        assert_eq!(lhs.order.size.precision, rhs.order.size.precision);
        assert_eq!(lhs.order.order_id, rhs.order.order_id);
        assert_eq!(lhs.flags, rhs.flags);
        assert_eq!(lhs.sequence, rhs.sequence);
        assert_eq!(lhs.ts_event, rhs.ts_event);
        assert_eq!(lhs.ts_init, rhs.ts_init);
    }
}

pub(crate) fn assert_quote_tick(
    ticker: &LighterTicker,
    quote: &QuoteTick,
    instrument: &InstrumentAny,
) {
    let price_precision = instrument.price_precision();
    let size_precision = instrument.size_precision();

    assert_eq!(quote.instrument_id, instrument.id());
    assert_eq!(quote.bid_price.precision, price_precision);
    assert_eq!(quote.ask_price.precision, price_precision);
    assert_eq!(quote.bid_size.precision, size_precision);
    assert_eq!(quote.ask_size.precision, size_precision);
    assert_eq!(
        quote.bid_price,
        Price::from_decimal_dp(ticker.b.price, price_precision).unwrap(),
    );
    assert_eq!(
        quote.ask_price,
        Price::from_decimal_dp(ticker.a.price, price_precision).unwrap(),
    );
    assert_eq!(
        quote.bid_size,
        Quantity::from_decimal_dp(ticker.b.size, size_precision).unwrap(),
    );
    assert_eq!(
        quote.ask_size,
        Quantity::from_decimal_dp(ticker.a.size, size_precision).unwrap(),
    );
}

pub(crate) fn assert_bar_ohlc(bar: &Bar) {
    assert!(bar.high >= bar.low);
    assert!(bar.high >= bar.open);
    assert!(bar.high >= bar.close);
    assert!(bar.low <= bar.open);
    assert!(bar.low <= bar.close);
}

pub(crate) fn check_order_report(order: &LighterOrder) {
    let fixtures = fixture_instruments();
    let account_id = account_id();
    for instrument in [&fixtures.perp, &fixtures.binary_option] {
        let first = parse_ws_order_status_report(order, instrument, account_id, TS_INIT);
        let second = parse_ws_order_status_report(order, instrument, account_id, TS_INIT);
        assert_eq!(
            first.is_ok(),
            second.is_ok(),
            "parse_ws_order_status_report must be deterministic",
        );

        if let Ok(report) = first {
            assert_eq!(report.account_id, account_id);
            assert_eq!(report.instrument_id, instrument.id());
            assert_eq!(report.venue_order_id.as_str(), order.order_id.as_str());
            assert_eq!(
                report.post_only,
                order.time_in_force == LighterOrderTimeInForce::PostOnly,
            );
            assert_eq!(report.reduce_only, order.reduce_only);

            if order.client_order_id.is_empty() || order.client_order_id == "0" {
                assert!(report.client_order_id.is_none());
            } else {
                assert_eq!(
                    report.client_order_id.as_ref().map(|id| id.as_str()),
                    Some(order.client_order_id.as_str()),
                );
            }
        }
    }
}

pub(crate) fn check_fill_report(trade: &LighterTrade) {
    let fixtures = fixture_instruments();
    let account_id = account_id();
    let unrelated = trade.bid_account_id.wrapping_add(1).wrapping_add(i64::from(
        trade.bid_account_id.wrapping_add(1) == trade.ask_account_id,
    ));

    for instrument in [&fixtures.perp, &fixtures.binary_option] {
        if unrelated != trade.bid_account_id && unrelated != trade.ask_account_id {
            let skipped = parse_ws_fill_report(trade, unrelated, instrument, account_id, TS_INIT);
            assert!(
                matches!(skipped, Ok(None)),
                "unrelated account must return Ok(None), was {skipped:?}",
            );
        }

        check_fill_for_side(
            trade,
            trade.bid_account_id,
            OrderSide::Buy,
            instrument,
            account_id,
        );

        if trade.ask_account_id != trade.bid_account_id {
            check_fill_for_side(
                trade,
                trade.ask_account_id,
                OrderSide::Sell,
                instrument,
                account_id,
            );
        }
    }
}

fn check_fill_for_side(
    trade: &LighterTrade,
    acct_index: i64,
    expected_side: OrderSide,
    instrument: &InstrumentAny,
    account_id: AccountId,
) {
    let fill = match parse_ws_fill_report(trade, acct_index, instrument, account_id, TS_INIT) {
        Ok(Some(fill)) => fill,
        Ok(None) => panic!("participating account {acct_index} must not be skipped"),
        Err(_) => return,
    };

    assert_eq!(fill.order_side, expected_side);
    assert_eq!(fill.instrument_id, instrument.id());
    assert_eq!(fill.commission.currency, instrument.quote_currency());

    if trade.trade_type == LighterTradeType::MarketSettlement {
        assert!(
            fill.commission.is_zero(),
            "market-settlement fill must have zero commission, was {}",
            fill.commission,
        );
    }
}

pub(crate) fn check_position_report(pos: &LighterPosition) {
    let fixtures = fixture_instruments();
    let account_id = account_id();

    if let Ok(report) =
        parse_ws_position_status_report(pos, &fixtures.perp, account_id, TS_INIT, TS_INIT)
    {
        if report.quantity.is_zero() {
            assert_eq!(report.position_side, PositionSide::Flat);
            assert!(report.avg_px_open.is_none());
        } else if pos.sign < 0 {
            assert_eq!(report.position_side, PositionSide::Short);
        } else {
            assert_eq!(report.position_side, PositionSide::Long);
        }
    }
}

pub(crate) fn check_binary_option_position_report(pos: &LighterBinaryOptionPosition) {
    let fixtures = fixture_instruments();
    let account_id = account_id();

    let non_bo = parse_ws_binary_option_position_status_report(
        pos,
        &fixtures.perp,
        account_id,
        TS_INIT,
        TS_INIT,
    );
    assert!(
        non_bo.is_err(),
        "binary option position parser must reject non-BinaryOption instruments",
    );

    let result = parse_ws_binary_option_position_status_report(
        pos,
        &fixtures.binary_option,
        account_id,
        TS_INIT,
        TS_INIT,
    );

    if pos.sign != 1 && pos.sign != -1 {
        assert!(
            result.is_err(),
            "invalid sign {} must be rejected",
            pos.sign
        );
        return;
    }

    if pos.entry_quote < Decimal::ZERO || pos.size < Decimal::ZERO {
        assert!(
            result.is_err(),
            "negative size or entry_quote must be rejected"
        );
        return;
    }

    if let Ok(report) = result {
        assert_eq!(report.instrument_id, fixtures.binary_option.id());
        assert_eq!(report.quantity.as_decimal(), pos.size);

        if pos.size.is_zero() {
            assert_eq!(report.position_side, PositionSide::Flat);
            assert!(report.avg_px_open.is_none());
        } else if pos.sign > 0 {
            assert_eq!(report.position_side, PositionSide::Long);
            assert_eq!(report.avg_px_open, Some(pos.avg_entry_price));
        } else {
            assert_eq!(report.position_side, PositionSide::Short);
            let expected_yes = Decimal::ONE - pos.avg_entry_price;
            assert_eq!(report.avg_px_open, Some(expected_yes));
            assert!(expected_yes >= Decimal::ZERO && expected_yes <= Decimal::ONE);
        }
    }
}

pub(crate) fn check_asset_balance(asset: &LighterAsset) -> Option<AccountBalance> {
    let balance = account_balance_from_lighter_asset(asset).ok()?;
    assert_eq!(balance.total, balance.locked + balance.free);
    Some(balance)
}

pub(crate) fn check_user_stats_margin(stats: &LighterUserStats) -> Option<MarginBalance> {
    let margin = margin_balance_from_user_stats_with_currency(stats, Currency::USDC()).ok()?;
    assert!(margin.initial >= Money::zero(Currency::USDC()));
    assert!(margin.maintenance.is_zero());
    Some(margin)
}
