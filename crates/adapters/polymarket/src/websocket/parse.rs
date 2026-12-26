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

//! Parse functions for converting Polymarket WebSocket messages to Nautilus data types.

use ahash::AHashMap;
use aws_lc_rs::digest::{SHA1_FOR_LEGACY_USE_ONLY, digest};
use nautilus_core::{
    UnixNanos,
    correctness::{CorrectnessError, CorrectnessResult},
    datetime::NANOSECONDS_IN_MILLISECOND,
    hex,
};
use nautilus_model::{
    data::{BookOrder, OrderBookDelta, OrderBookDeltas, QuoteTick, TradeTick},
    enums::{AggressorSide, BookAction, OrderSide, RecordFlag},
    identifiers::InstrumentId,
    types::{Price, Quantity, quantity::check_positive_quantity},
};
use rust_decimal::Decimal;
use serde::Serialize;

use super::messages::{
    PolymarketBestBidAsk, PolymarketBookLevel, PolymarketBookSnapshot, PolymarketQuote,
    PolymarketTrade,
};
use crate::common::{
    enums::PolymarketOrderSide,
    parse::{determine_trade_id, parse_decimal_exact},
};

/// Parses a millisecond epoch timestamp string into [`UnixNanos`].
pub fn parse_timestamp_ms(ts: &str) -> anyhow::Result<UnixNanos> {
    let ms: u64 = ts
        .parse()
        .map_err(|e| anyhow::anyhow!("Invalid timestamp '{ts}': {e}"))?;
    let ns = ms
        .checked_mul(NANOSECONDS_IN_MILLISECOND)
        .ok_or_else(|| anyhow::anyhow!("Timestamp overflow for '{ts}'"))?;
    Ok(UnixNanos::from(ns))
}

pub(crate) fn parse_price(s: &str, precision: u8) -> CorrectnessResult<Price> {
    let value = parse_decimal_exact(s).map_err(|e| CorrectnessError::PredicateViolation {
        message: format!("Invalid price '{s}': {e}"),
    })?;

    Price::from_decimal_dp(value, precision)
}

pub(crate) fn parse_quantity(s: &str, precision: u8) -> CorrectnessResult<Quantity> {
    let value = parse_decimal_exact(s).map_err(|e| CorrectnessError::PredicateViolation {
        message: format!("Invalid quantity '{s}': {e}"),
    })?;

    Quantity::from_decimal_dp(value, precision)
}

pub(crate) fn verify_book_snapshot_hash(
    snap: &PolymarketBookSnapshot,
    min_order_size: Option<&str>,
    neg_risk: Option<bool>,
) -> anyhow::Result<bool> {
    let Some(expected) = snap.hash.as_deref().filter(|hash| !hash.is_empty()) else {
        return Ok(false);
    };

    let Some(computed) = book_snapshot_hash(snap, min_order_size, neg_risk)? else {
        return Ok(false);
    };

    if computed != expected {
        anyhow::bail!(
            "Book snapshot hash mismatch for {}: expected {expected}, computed {computed}",
            snap.asset_id
        );
    }

    Ok(true)
}

pub(crate) fn book_snapshot_hash(
    snap: &PolymarketBookSnapshot,
    min_order_size: Option<&str>,
    neg_risk: Option<bool>,
) -> anyhow::Result<Option<String>> {
    let Some(min_order_size) = snap.min_order_size.as_deref().or(min_order_size) else {
        return Ok(None);
    };

    let Some(tick_size) = snap.tick_size.as_deref() else {
        return Ok(None);
    };

    let Some(neg_risk) = snap.neg_risk.or(neg_risk) else {
        return Ok(None);
    };

    let Some(last_trade_price) = snap.last_trade_price.as_deref() else {
        return Ok(None);
    };

    // V2 appends the wire version; unversioned books retain the SDK field order
    // Polymarket/py-clob-client-v2@215fc63a8fd6ec3a10c7edb73997c9772d8686d3:utilities.py
    let preimage = BookSnapshotHashPreimage {
        market: snap.market.as_str(),
        asset_id: snap.asset_id.as_str(),
        timestamp: &snap.timestamp,
        hash: "",
        bids: &snap.bids,
        asks: &snap.asks,
        min_order_size,
        tick_size,
        neg_risk,
        last_trade_price,
        version: snap.version.as_deref(),
    };

    let serialized = serde_json::to_vec(&preimage)?;
    let hash = digest(&SHA1_FOR_LEGACY_USE_ONLY, &serialized);

    Ok(Some(hex::encode(hash)))
}

#[derive(Serialize)]
struct BookSnapshotHashPreimage<'a> {
    market: &'a str,
    asset_id: &'a str,
    timestamp: &'a str,
    hash: &'static str,
    bids: &'a [PolymarketBookLevel],
    asks: &'a [PolymarketBookLevel],
    min_order_size: &'a str,
    tick_size: &'a str,
    neg_risk: bool,
    last_trade_price: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<&'a str>,
}

/// Parses a book snapshot into [`OrderBookDeltas`] (CLEAR + ADD).
///
/// A book with no resting orders is a valid snapshot: it parses to a lone
/// CLEAR so the baseline is accepted instead of burning recovery budget.
pub fn parse_book_snapshot(
    snap: &PolymarketBookSnapshot,
    instrument_id: InstrumentId,
    price_precision: u8,
    size_precision: u8,
    ts_init: UnixNanos,
) -> anyhow::Result<OrderBookDeltas> {
    let ts_event = parse_timestamp_ms(&snap.timestamp)?;

    let bids_len = snap.bids.len();
    let asks_len = snap.asks.len();

    let total = bids_len + asks_len;
    let mut deltas = Vec::with_capacity(total + 1);

    // Every snapshot delta (including the opening CLEAR) carries F_SNAPSHOT so
    // downstream consumers can recognize the rebuild; F_LAST closes the batch
    // on the final delta. `OrderBookDelta::clear` already sets F_SNAPSHOT.
    let snapshot_flag = RecordFlag::F_SNAPSHOT as u8;
    let mut clear = OrderBookDelta::clear(instrument_id, 0, ts_event, ts_init);
    if total == 0 {
        clear.flags |= RecordFlag::F_LAST as u8;
    }

    deltas.push(clear);

    let mut count = 0;

    for (side, levels) in [(OrderSide::Buy, &snap.bids), (OrderSide::Sell, &snap.asks)] {
        for level in levels {
            count += 1;
            let price = parse_price(&level.price, price_precision)?;
            let size = parse_quantity(&level.size, size_precision)?;
            let order = BookOrder::new(side, price, size, 0);

            let mut flags = snapshot_flag;
            if count == total {
                flags |= RecordFlag::F_LAST as u8;
            }

            deltas.push(OrderBookDelta::new_checked(
                instrument_id,
                BookAction::Add,
                order,
                flags,
                0,
                ts_event,
                ts_init,
            )?);
        }
    }

    Ok(OrderBookDeltas::new(instrument_id, deltas))
}

/// Parses price change quotes into incremental book deltas.
///
/// Each result corresponds to one quote. The final successful delta carries
/// [`RecordFlag::F_LAST`], including when later quotes fail to parse.
pub fn parse_book_deltas(
    quotes: &[&PolymarketQuote],
    instrument_id: InstrumentId,
    price_precision: u8,
    size_precision: u8,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
) -> Vec<anyhow::Result<OrderBookDelta>> {
    let mut deltas = quotes
        .iter()
        .map(|change| {
            parse_book_delta_with_price(
                change,
                instrument_id,
                price_precision,
                size_precision,
                ts_event,
                ts_init,
            )
            .map(|(_, delta)| delta)
        })
        .collect::<Vec<_>>();

    if let Some(delta) = deltas
        .iter_mut()
        .rev()
        .find_map(|result| result.as_mut().ok())
    {
        delta.flags |= RecordFlag::F_LAST as u8;
    }

    deltas
}

pub(crate) fn parse_book_delta_with_price(
    change: &PolymarketQuote,
    instrument_id: InstrumentId,
    price_precision: u8,
    size_precision: u8,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
) -> anyhow::Result<(Decimal, OrderBookDelta)> {
    let price_dec =
        parse_decimal_exact(&change.price).map_err(|e| CorrectnessError::PredicateViolation {
            message: format!("Invalid price '{}': {e}", change.price),
        })?;
    let price = Price::from_decimal_dp(price_dec, price_precision)?;
    let size = parse_quantity(&change.size, size_precision)?;
    let side = match change.side {
        PolymarketOrderSide::Buy => OrderSide::Buy,
        PolymarketOrderSide::Sell => OrderSide::Sell,
    };

    let (action, order_size) = if size.is_zero() {
        (BookAction::Delete, Quantity::zero(size_precision))
    } else {
        (BookAction::Update, size)
    };

    let order = BookOrder::new(side, price, order_size, 0);
    let delta = OrderBookDelta::new_checked(instrument_id, action, order, 0, 0, ts_event, ts_init)?;

    Ok((price_dec, delta))
}

/// Parses a public trade into a [`TradeTick`] and advances its ID suffix.
///
/// # Errors
///
/// Returns an error if the price, size, or timestamp is invalid or the parsed size is zero.
pub fn parse_trade(
    trade: &PolymarketTrade,
    instrument_id: InstrumentId,
    price_precision: u8,
    size_precision: u8,
    trade_id_suffixes: &mut AHashMap<u64, u32>,
    ts_init: UnixNanos,
) -> anyhow::Result<TradeTick> {
    let price = parse_price(&trade.price, price_precision)?;
    let size = parse_quantity(&trade.size, size_precision)?;
    let aggressor_side = match trade.side {
        PolymarketOrderSide::Buy => AggressorSide::Buy,
        PolymarketOrderSide::Sell => AggressorSide::Sell,
    };

    let ts_event = parse_timestamp_ms(&trade.timestamp)?;
    check_positive_quantity(size, stringify!(size))?;

    let trade_id = determine_trade_id(
        &trade.asset_id,
        trade.side,
        &trade.price,
        &trade.size,
        &trade.timestamp,
        trade_id_suffixes,
    );

    Ok(TradeTick {
        instrument_id,
        price,
        size,
        aggressor_side,
        trade_id,
        ts_event,
        ts_init,
    })
}

/// Extracts a top-of-book [`QuoteTick`] from a book snapshot.
///
/// Returns `None` if either side is empty and `drop_quotes_missing_side` is enabled.
pub fn parse_quote_from_snapshot(
    snap: &PolymarketBookSnapshot,
    instrument_id: InstrumentId,
    price_precision: u8,
    size_precision: u8,
    price_increment: Price,
    drop_quotes_missing_side: bool,
    ts_init: UnixNanos,
) -> anyhow::Result<Option<QuoteTick>> {
    if drop_quotes_missing_side && (snap.bids.is_empty() || snap.asks.is_empty()) {
        return Ok(None);
    }

    let ts_event = parse_timestamp_ms(&snap.timestamp)?;
    let (min_price, max_price) = quote_price_bounds(price_increment, price_increment.as_decimal())?;

    // Polymarket sends bids ascending and asks descending, so best-of-book is last.
    let (bid_price, bid_size) = match snap.bids.last() {
        Some(best_bid) => (
            parse_price(&best_bid.price, price_precision)?,
            parse_quantity(&best_bid.size, size_precision)?,
        ),
        None => (min_price, Quantity::zero(size_precision)),
    };

    let (ask_price, ask_size) = match snap.asks.last() {
        Some(best_ask) => (
            parse_price(&best_ask.price, price_precision)?,
            parse_quantity(&best_ask.size, size_precision)?,
        ),
        None => (max_price, Quantity::zero(size_precision)),
    };

    Ok(Some(QuoteTick::new_checked(
        instrument_id,
        bid_price,
        ask_price,
        bid_size,
        ask_size,
        ts_event,
        ts_init,
    )?))
}

/// Parses a quote tick from a price change message using its `best_bid/best_ask` fields.
///
/// Returns `None` when either top-of-book side is absent or at the resolution
/// boundary and `drop_quotes_missing_side` is enabled.
/// Returns `None` for locked or crossed top-of-book prices.
/// Uses the changed level's size when it matches the reported top on that side.
/// Otherwise, carries each previous size only when its price still matches the
/// reported top; moved or unknown sides have zero size.
#[expect(clippy::too_many_arguments)]
pub fn parse_quote_from_price_change(
    quote: &PolymarketQuote,
    instrument_id: InstrumentId,
    price_precision: u8,
    size_precision: u8,
    price_increment: Price,
    drop_quotes_missing_side: bool,
    last_quote: Option<&QuoteTick>,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
) -> anyhow::Result<Option<QuoteTick>> {
    let bid_top = parse_bid_top(quote.best_bid.as_deref(), price_precision)?;
    let ask_top = parse_ask_top(quote.best_ask.as_deref(), price_precision)?;
    if drop_quotes_missing_side && (bid_top.is_none() || ask_top.is_none()) {
        return Ok(None);
    }

    let (min_price, max_price) = quote_price_bounds(price_increment, price_increment.as_decimal())?;
    let bid_missing = bid_top.is_none();
    let ask_missing = ask_top.is_none();

    let bid_price = match bid_top {
        Some(price) => price,
        None => min_price,
    };

    let ask_price = match ask_top {
        Some(price) => price,
        None => max_price,
    };

    if !bid_missing && !ask_missing && bid_price >= ask_price {
        return Ok(None);
    }

    let changed_price = parse_price(&quote.price, price_precision)?;

    let size = parse_quantity(&quote.size, size_precision)?;
    let zero = || Quantity::zero(size_precision);

    let bid_size = if bid_missing {
        zero()
    } else if quote.side == PolymarketOrderSide::Buy && changed_price == bid_price {
        size
    } else {
        last_quote
            .filter(|q| q.bid_price == bid_price)
            .map_or_else(zero, |q| q.bid_size)
    };

    let ask_size = if ask_missing {
        zero()
    } else if quote.side == PolymarketOrderSide::Sell && changed_price == ask_price {
        size
    } else {
        last_quote
            .filter(|q| q.ask_price == ask_price)
            .map_or_else(zero, |q| q.ask_size)
    };

    Ok(Some(QuoteTick::new_checked(
        instrument_id,
        bid_price,
        ask_price,
        bid_size,
        ask_size,
        ts_event,
        ts_init,
    )?))
}

enum BestBidAskTop {
    Missing,
    Invalid,
    Price(Price),
}

/// Parses a quote tick from a best bid/ask message.
///
/// The payload carries top-of-book prices only. Each side's size comes from the supplied known
/// level when its price matches the message and is zero otherwise.
///
/// Returns `None` when a side is missing and `drop_quotes_missing_side` is enabled. When missing
/// sides are allowed, the quote uses the current tick-relative venue bounds. Returns `None` for
/// locked, crossed, out-of-range, or off-grid prices.
#[expect(clippy::too_many_arguments)]
pub fn parse_quote_from_best_bid_ask(
    bba: &PolymarketBestBidAsk,
    instrument_id: InstrumentId,
    price_precision: u8,
    size_precision: u8,
    price_increment: Price,
    drop_quotes_missing_side: bool,
    bid_top: Option<(Price, Quantity)>,
    ask_top: Option<(Price, Quantity)>,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
) -> anyhow::Result<Option<QuoteTick>> {
    let tick_size = price_increment.as_decimal();
    let bid = parse_best_bid_ask_top(
        non_empty(&bba.best_bid),
        price_precision,
        tick_size,
        |value| value <= Decimal::ZERO,
    )?;
    let ask = parse_best_bid_ask_top(
        non_empty(&bba.best_ask),
        price_precision,
        tick_size,
        |value| value >= Decimal::ONE,
    )?;

    let (bid, ask) = match (bid, ask) {
        (BestBidAskTop::Invalid, _) | (_, BestBidAskTop::Invalid) => return Ok(None),
        (BestBidAskTop::Missing, BestBidAskTop::Missing) => (None, None),
        (BestBidAskTop::Missing, BestBidAskTop::Price(ask)) => (None, Some(ask)),
        (BestBidAskTop::Price(bid), BestBidAskTop::Missing) => (Some(bid), None),
        (BestBidAskTop::Price(bid), BestBidAskTop::Price(ask)) => (Some(bid), Some(ask)),
    };

    if drop_quotes_missing_side && (bid.is_none() || ask.is_none()) {
        return Ok(None);
    }

    let (min_price, max_price) = quote_price_bounds(price_increment, tick_size)?;
    let bid_price = bid.unwrap_or(min_price);
    let ask_price = ask.unwrap_or(max_price);
    if bid_price < min_price || ask_price > max_price || bid_price >= ask_price {
        return Ok(None);
    }

    let size_at = |price: Option<Price>, top: Option<(Price, Quantity)>| match (price, top) {
        (Some(price), Some((top_price, top_size))) if top_price == price => top_size,
        _ => Quantity::zero(size_precision),
    };

    Ok(Some(QuoteTick::new_checked(
        instrument_id,
        bid_price,
        ask_price,
        size_at(bid, bid_top),
        size_at(ask, ask_top),
        ts_event,
        ts_init,
    )?))
}

fn quote_price_bounds(
    price_increment: Price,
    tick_size: Decimal,
) -> anyhow::Result<(Price, Price)> {
    let max_price = Price::from_decimal_dp(Decimal::ONE - tick_size, price_increment.precision)?;
    Ok((price_increment, max_price))
}

fn parse_best_bid_ask_top(
    value: Option<&str>,
    precision: u8,
    tick_size: Decimal,
    is_missing: impl FnOnce(Decimal) -> bool,
) -> CorrectnessResult<BestBidAskTop> {
    let Some(value) = value else {
        return Ok(BestBidAskTop::Missing);
    };

    let decimal = parse_decimal_exact(value).map_err(|e| CorrectnessError::PredicateViolation {
        message: format!("Invalid price '{value}': {e}"),
    })?;

    if is_missing(decimal) {
        return Ok(BestBidAskTop::Missing);
    }

    let price = Price::from_decimal_dp(decimal, precision)?;
    if price.as_decimal() != decimal || decimal % tick_size != Decimal::ZERO {
        return Ok(BestBidAskTop::Invalid);
    }

    Ok(BestBidAskTop::Price(price))
}

fn non_empty(value: &str) -> Option<&str> {
    let value = value.trim();
    (!value.is_empty()).then_some(value)
}

fn parse_bid_top(value: Option<&str>, precision: u8) -> CorrectnessResult<Option<Price>> {
    parse_top_price(value, precision, |value| value <= Decimal::ZERO)
}

fn parse_ask_top(value: Option<&str>, precision: u8) -> CorrectnessResult<Option<Price>> {
    parse_top_price(value, precision, |value| value >= Decimal::ONE)
}

fn parse_top_price(
    value: Option<&str>,
    precision: u8,
    is_missing: impl FnOnce(Decimal) -> bool,
) -> CorrectnessResult<Option<Price>> {
    let Some(value) = value else {
        return Ok(None);
    };

    let decimal = parse_decimal_exact(value).map_err(|e| CorrectnessError::PredicateViolation {
        message: format!("Invalid price '{value}': {e}"),
    })?;

    if is_missing(decimal) {
        return Ok(None);
    }

    Ok(Some(Price::from_decimal_dp(decimal, precision)?))
}

#[cfg(test)]
mod tests {
    use nautilus_core::UnixNanos;
    use nautilus_model::instruments::{Instrument, InstrumentAny};
    use rstest::rstest;
    use ustr::Ustr;

    use super::*;
    use crate::{
        http::parse::{
            create_instrument_from_def, parse_gamma_market, rebuild_instrument_with_tick_size,
        },
        websocket::messages::PolymarketQuotes,
    };

    fn load<T: serde::de::DeserializeOwned>(filename: &str) -> T {
        let content =
            std::fs::read_to_string(format!("test_data/{filename}")).expect("test data missing");
        serde_json::from_str(&content).expect("parse failed")
    }

    fn test_instrument() -> InstrumentAny {
        let market: crate::http::models::GammaMarket = load("gamma_market.json");
        let defs = parse_gamma_market(&market).unwrap();
        create_instrument_from_def(&defs[0], UnixNanos::from(1_000_000_000_u64)).unwrap()
    }

    fn test_instrument_with_tick(tick_size: &str) -> InstrumentAny {
        let instrument = test_instrument();
        let ts = UnixNanos::from(1_000_000_000_u64);
        rebuild_instrument_with_tick_size(&instrument, tick_size, ts, ts).unwrap()
    }

    #[rstest]
    fn test_parse_timestamp_ms() {
        let ns = parse_timestamp_ms("1703875200000").unwrap();
        assert_eq!(ns, UnixNanos::from(1_703_875_200_000_000_000_u64));
    }

    #[rstest]
    fn test_parse_timestamp_ms_invalid() {
        assert!(parse_timestamp_ms("not_a_number").is_err());
    }

    #[rstest]
    fn test_book_snapshot_hash_matches_captured_v2_snapshot() {
        let snap: PolymarketBookSnapshot = load("ws_book_snapshot_v2_captured.json");

        assert_eq!(snap.version.as_deref(), Some("v2"));
        assert_eq!(
            book_snapshot_hash(&snap, None, None).unwrap(),
            Some("8a112445c8ac8c7fc9e66d9a404e3530a4668d88".to_string())
        );
        assert!(verify_book_snapshot_hash(&snap, None, None).unwrap());
    }

    #[rstest]
    fn test_book_snapshot_hash_matches_captured_snapshot() {
        let snap: PolymarketBookSnapshot = load("ws_book_snapshot_captured.json");

        assert_eq!(snap.min_order_size, None);
        assert_eq!(snap.neg_risk, None);
        assert_eq!(snap.tick_size.as_deref(), Some("0.01"));
        assert_eq!(snap.last_trade_price.as_deref(), Some("0.920"));
        assert_eq!(
            book_snapshot_hash(&snap, Some("5"), Some(false)).unwrap(),
            Some("ed47eb91f3c7985fac1cb18cb7c19535eddd3c0a".to_string())
        );
        assert!(verify_book_snapshot_hash(&snap, Some("5"), Some(false)).unwrap());
    }

    #[rstest]
    fn test_book_snapshot_hash_rejects_mismatch() {
        let mut snap: PolymarketBookSnapshot = load("ws_book_snapshot_captured.json");
        snap.bids[0].size = "3149725.71".to_string();

        let error = verify_book_snapshot_hash(&snap, Some("5"), Some(false)).unwrap_err();

        assert_eq!(
            error.to_string(),
            concat!(
                "Book snapshot hash mismatch for ",
                "350977769852917329387037893294763093471844346281449484439085576212613048126: ",
                "expected ed47eb91f3c7985fac1cb18cb7c19535eddd3c0a, ",
                "computed 6402b534c270a1ce46a75c62f1d7e3651182cc75"
            )
        );
    }

    #[rstest]
    #[case::missing(None, "87898258384b99c2c750cffe88735ff1017aaca7")]
    #[case::changed(Some("v1"), "baf7e0f98650e72eec1ae9f158f901731416b189")]
    fn test_book_snapshot_hash_v2_requires_captured_version(
        #[case] version: Option<&str>,
        #[case] computed: &str,
    ) {
        let mut snap: PolymarketBookSnapshot = load("ws_book_snapshot_v2_captured.json");
        snap.version = version.map(str::to_string);

        assert_eq!(
            book_snapshot_hash(&snap, None, None).unwrap(),
            Some(computed.to_string())
        );
        assert_eq!(
            verify_book_snapshot_hash(&snap, None, None)
                .unwrap_err()
                .to_string(),
            format!(
                "Book snapshot hash mismatch for {}: expected {}, computed {computed}",
                snap.asset_id,
                snap.hash.as_deref().unwrap()
            )
        );
    }

    #[rstest]
    fn test_book_snapshot_hash_v2_rejects_corrupted_book() {
        let mut snap: PolymarketBookSnapshot = load("ws_book_snapshot_v2_captured.json");
        snap.bids[0].size = "32".to_string();

        assert_eq!(
            verify_book_snapshot_hash(&snap, None, None)
                .unwrap_err()
                .to_string(),
            format!(
                "Book snapshot hash mismatch for {}: expected {}, computed a000d2ac896d14ce413a2f164eb6fb94dc98bf4a",
                snap.asset_id,
                snap.hash.as_deref().unwrap()
            )
        );
    }

    #[rstest]
    fn test_book_snapshot_hash_allows_missing_hash() {
        let snap: PolymarketBookSnapshot = load("ws_book_snapshot_missing_hash.json");

        assert!(!verify_book_snapshot_hash(&snap, None, None).unwrap());
    }

    #[rstest]
    fn test_book_snapshot_hash_allows_empty_hash() {
        let mut snap: PolymarketBookSnapshot = load("ws_book_snapshot_v2_captured.json");
        snap.hash = Some(String::new());

        assert!(!verify_book_snapshot_hash(&snap, None, None).unwrap());
    }

    #[rstest]
    fn test_book_snapshot_hash_allows_incomplete_preimage() {
        let mut snap: PolymarketBookSnapshot = load("ws_book_snapshot_captured.json");
        snap.tick_size = None;
        snap.last_trade_price = None;

        assert!(!verify_book_snapshot_hash(&snap, Some("5"), Some(false)).unwrap());
    }

    #[rstest]
    fn test_parse_book_snapshot() {
        let snap: PolymarketBookSnapshot = load("ws_book_snapshot.json");
        let instrument = test_instrument();
        let ts_init = UnixNanos::from(1_000_000_000_u64);

        let deltas = parse_book_snapshot(
            &snap,
            instrument.id(),
            instrument.price_precision(),
            instrument.size_precision(),
            ts_init,
        )
        .unwrap();

        // CLEAR + 3 bids + 3 asks = 7 deltas
        assert_eq!(deltas.deltas.len(), 7);
        assert_eq!(deltas.deltas[0].action, BookAction::Clear);
        assert_eq!(deltas.deltas[1].action, BookAction::Add);
        assert_eq!(deltas.deltas[1].order.side, Some(OrderSide::Buy));
        assert_eq!(deltas.deltas[4].action, BookAction::Add);
        assert_eq!(deltas.deltas[4].order.side, Some(OrderSide::Sell));

        // Every snapshot delta carries F_SNAPSHOT
        for delta in &deltas.deltas {
            assert_ne!(delta.flags & RecordFlag::F_SNAPSHOT as u8, 0);
        }

        // Exactly one delta carries F_LAST, and it must be the last one
        let f_last_count = deltas
            .deltas
            .iter()
            .filter(|d| d.flags & RecordFlag::F_LAST as u8 != 0)
            .count();
        assert_eq!(f_last_count, 1);
        assert_ne!(
            deltas.deltas.last().unwrap().flags & RecordFlag::F_LAST as u8,
            0
        );
    }

    #[rstest]
    #[case::bids_only(OrderSide::Buy, "0.48", "500.00")]
    #[case::asks_only(OrderSide::Sell, "0.53", "400.00")]
    fn test_parse_book_snapshot_single_side(
        #[case] side: OrderSide,
        #[case] price: &str,
        #[case] size: &str,
    ) {
        let mut snap: PolymarketBookSnapshot = load("ws_book_snapshot.json");

        match side {
            OrderSide::Buy => {
                snap.bids.truncate(1);
                snap.asks.clear();
            }
            OrderSide::Sell => {
                snap.bids.clear();
                snap.asks.truncate(1);
            }
        }

        let instrument_id = InstrumentId::from("test.POLYMARKET");
        let ts_event = UnixNanos::from(1_703_875_200_000_000_000_u64);
        let ts_init = UnixNanos::from(1_000_000_000_u64);
        let deltas = parse_book_snapshot(&snap, instrument_id, 2, 2, ts_init).unwrap();
        let order = BookOrder::new(side, Price::from(price), Quantity::from(size), 0);
        let last = OrderBookDelta::new_checked(
            instrument_id,
            BookAction::Add,
            order,
            RecordFlag::F_SNAPSHOT as u8 | RecordFlag::F_LAST as u8,
            0,
            ts_event,
            ts_init,
        )
        .unwrap();

        assert_eq!(
            deltas.deltas,
            vec![
                OrderBookDelta::clear(instrument_id, 0, ts_event, ts_init),
                last
            ]
        );
    }

    #[rstest]
    fn test_parse_book_snapshot_empty_book_parses_to_lone_clear() {
        let mut snap: PolymarketBookSnapshot = load("ws_book_snapshot.json");
        snap.bids.clear();
        snap.asks.clear();
        let instrument = test_instrument();
        let ts_init = UnixNanos::from(1_000_000_000_u64);

        let deltas = parse_book_snapshot(
            &snap,
            instrument.id(),
            instrument.price_precision(),
            instrument.size_precision(),
            ts_init,
        )
        .unwrap();

        assert_eq!(deltas.deltas.len(), 1);
        assert_eq!(deltas.deltas[0].action, BookAction::Clear);
        assert_ne!(deltas.deltas[0].flags & RecordFlag::F_SNAPSHOT as u8, 0);
        assert_ne!(deltas.deltas[0].flags & RecordFlag::F_LAST as u8, 0);
    }

    #[rstest]
    fn test_parse_book_deltas() {
        let quotes: PolymarketQuotes = load("ws_quotes.json");
        let instrument = test_instrument();
        let ts_event = parse_timestamp_ms(&quotes.timestamp).unwrap();
        let ts_init = UnixNanos::from(1_000_000_000_u64);
        let changes = quotes.price_changes.iter().collect::<Vec<_>>();

        let deltas = parse_book_deltas(
            &changes,
            instrument.id(),
            instrument.price_precision(),
            instrument.size_precision(),
            ts_event,
            ts_init,
        )
        .into_iter()
        .collect::<anyhow::Result<Vec<_>>>()
        .unwrap();

        assert_eq!(deltas.len(), 2);

        // Exactly one delta carries F_LAST, and it must be the last one
        let f_last_count = deltas
            .iter()
            .filter(|d| d.flags & RecordFlag::F_LAST as u8 != 0)
            .count();
        assert_eq!(f_last_count, 1);
        assert_ne!(deltas.last().unwrap().flags & RecordFlag::F_LAST as u8, 0);
    }

    #[rstest]
    fn test_parse_book_deltas_zero_size_is_delete() {
        let mut quotes: PolymarketQuotes = load("ws_quotes.json");
        quotes.price_changes[0].size = "0".to_string();
        let instrument = test_instrument();
        let ts_event = parse_timestamp_ms(&quotes.timestamp).unwrap();
        let ts_init = UnixNanos::from(1_000_000_000_u64);
        let changes = quotes.price_changes.iter().collect::<Vec<_>>();

        let deltas = parse_book_deltas(
            &changes,
            instrument.id(),
            instrument.price_precision(),
            instrument.size_precision(),
            ts_event,
            ts_init,
        )
        .into_iter()
        .collect::<anyhow::Result<Vec<_>>>()
        .unwrap();

        assert_eq!(deltas[0].action, BookAction::Delete);
    }

    #[rstest]
    fn test_parse_trade() {
        let trade: PolymarketTrade = load("ws_last_trade.json");
        let instrument = test_instrument();
        let ts_init = UnixNanos::from(1_000_000_000_u64);

        let tick = parse_trade(
            &trade,
            instrument.id(),
            instrument.price_precision(),
            instrument.size_precision(),
            &mut AHashMap::new(),
            ts_init,
        )
        .unwrap();

        assert_eq!(tick.instrument_id, instrument.id());
        assert_eq!(tick.aggressor_side, AggressorSide::Buy);
        assert_eq!(
            tick.ts_event,
            UnixNanos::from(1_703_875_202_000_000_000_u64)
        );
    }

    #[rstest]
    fn test_parse_trade_invalid_size_preserves_id_suffix() {
        let mut trade: PolymarketTrade = load("ws_last_trade.json");
        trade.size = "0.4".to_string();
        let instrument = test_instrument();
        let ts_init = UnixNanos::from(1_000_000_000_u64);
        let mut trade_id_suffixes = AHashMap::new();

        let result = parse_trade(
            &trade,
            instrument.id(),
            instrument.price_precision(),
            0,
            &mut trade_id_suffixes,
            ts_init,
        );
        let tick = parse_trade(
            &trade,
            instrument.id(),
            instrument.price_precision(),
            1,
            &mut trade_id_suffixes,
            ts_init,
        )
        .unwrap();

        assert_eq!(
            result.unwrap_err().downcast_ref::<CorrectnessError>(),
            Some(&CorrectnessError::NotPositive {
                param: "size".to_string(),
                value: "0".to_string(),
                type_name: "`Quantity`",
            }),
        );
        assert_eq!(tick.trade_id.as_str(), "abeeaa004e5c51a3-0");
    }

    #[rstest]
    fn test_parse_quote_from_snapshot() {
        let snap: PolymarketBookSnapshot = load("ws_book_snapshot.json");
        let instrument = test_instrument();
        let ts_init = UnixNanos::from(1_000_000_000_u64);

        let quote = parse_quote_from_snapshot(
            &snap,
            instrument.id(),
            instrument.price_precision(),
            instrument.size_precision(),
            instrument.price_increment(),
            true,
            ts_init,
        )
        .unwrap()
        .unwrap();

        assert_eq!(quote.instrument_id, instrument.id());
        assert_eq!(quote.bid_price, Price::from("0.50"));
        assert_eq!(quote.ask_price, Price::from("0.51"));
        assert_eq!(
            quote.ts_event,
            UnixNanos::from(1_703_875_200_000_000_000_u64)
        );
    }

    #[rstest]
    fn test_parse_quote_from_snapshot_empty_side_returns_none() {
        let mut snap: PolymarketBookSnapshot = load("ws_book_snapshot.json");
        snap.bids.clear();
        let instrument = test_instrument();
        let ts_init = UnixNanos::from(1_000_000_000_u64);

        let result = parse_quote_from_snapshot(
            &snap,
            instrument.id(),
            instrument.price_precision(),
            instrument.size_precision(),
            instrument.price_increment(),
            true,
            ts_init,
        )
        .unwrap();

        assert!(result.is_none());
    }

    #[rstest]
    fn test_parse_quote_from_snapshot_empty_side_uses_boundary_when_drop_disabled() {
        let mut snap: PolymarketBookSnapshot = load("ws_book_snapshot.json");
        snap.asks.clear();
        let instrument = test_instrument_with_tick("0.005");
        let ts_init = UnixNanos::from(1_000_000_000_u64);

        let quote = parse_quote_from_snapshot(
            &snap,
            instrument.id(),
            instrument.price_precision(),
            instrument.size_precision(),
            instrument.price_increment(),
            false,
            ts_init,
        )
        .unwrap()
        .expect("quote should use boundary ask when drop is disabled");

        assert_eq!(quote.bid_price, Price::from("0.50"));
        assert_eq!(quote.bid_size, Quantity::from("200.00"));
        assert_eq!(quote.ask_price, Price::from("0.995"));
        assert_eq!(quote.ask_size, Quantity::from("0.00"));
    }

    #[rstest]
    fn test_parse_quote_from_snapshot_empty_bid_uses_boundary_when_drop_disabled() {
        let mut snap: PolymarketBookSnapshot = load("ws_book_snapshot.json");
        snap.bids.clear();
        let instrument = test_instrument_with_tick("0.0025");
        let ts_init = UnixNanos::from(1_000_000_000_u64);

        let quote = parse_quote_from_snapshot(
            &snap,
            instrument.id(),
            instrument.price_precision(),
            instrument.size_precision(),
            instrument.price_increment(),
            false,
            ts_init,
        )
        .unwrap()
        .expect("quote should use boundary bid when drop is disabled");

        assert_eq!(quote.bid_price, Price::from("0.0025"));
        assert_eq!(quote.bid_size, Quantity::from("0.00"));
        assert_eq!(quote.ask_price, Price::from("0.51"));
        assert_eq!(quote.ask_size, Quantity::from("150.00"));
    }

    #[rstest]
    fn test_parse_quote_from_price_change() {
        let quotes: PolymarketQuotes = load("ws_quotes.json");
        let instrument = test_instrument();
        let ts_event = parse_timestamp_ms(&quotes.timestamp).unwrap();
        let ts_init = UnixNanos::from(1_000_000_000_u64);

        let quote = parse_quote_from_price_change(
            &quotes.price_changes[0],
            instrument.id(),
            instrument.price_precision(),
            instrument.size_precision(),
            instrument.price_increment(),
            true,
            None,
            ts_event,
            ts_init,
        )
        .unwrap()
        .expect("quote should be Some when best_bid/best_ask present");

        assert_eq!(quote.instrument_id, instrument.id());
    }

    #[rstest]
    #[case::buy_top(PolymarketOrderSide::Buy, "0.50", "0.50", "0.52", "37", "37", "75")]
    #[case::sell_top(PolymarketOrderSide::Sell, "0.52", "0.50", "0.52", "37", "100", "37")]
    #[case::buy_deeper(PolymarketOrderSide::Buy, "0.49", "0.50", "0.52", "37", "100", "75")]
    #[case::sell_deeper(PolymarketOrderSide::Sell, "0.53", "0.50", "0.52", "37", "100", "75")]
    #[case::buy_removed(PolymarketOrderSide::Buy, "0.50", "0.49", "0.52", "0", "0", "75")]
    #[case::sell_removed(PolymarketOrderSide::Sell, "0.52", "0.50", "0.53", "0", "100", "0")]
    #[case::buy_opposite_moved(PolymarketOrderSide::Buy, "0.50", "0.50", "0.53", "37", "37", "0")]
    #[case::sell_opposite_moved(PolymarketOrderSide::Sell, "0.52", "0.49", "0.52", "37", "0", "37")]
    fn test_parse_quote_from_price_change_sizes_only_matching_tops(
        #[case] side: PolymarketOrderSide,
        #[case] changed_price: &str,
        #[case] best_bid: &str,
        #[case] best_ask: &str,
        #[case] changed_size: &str,
        #[case] bid_size: &str,
        #[case] ask_size: &str,
    ) {
        let instrument_id = InstrumentId::from("TEST.POLYMARKET");

        let last_quote = QuoteTick::new(
            instrument_id,
            Price::from("0.50"),
            Price::from("0.52"),
            Quantity::from("100.00"),
            Quantity::from("75.00"),
            UnixNanos::from(1_000_000_u64),
            UnixNanos::from(2_000_000_u64),
        );

        let change = PolymarketQuote {
            asset_id: Ustr::from("TEST"),
            price: changed_price.to_string(),
            size: changed_size.to_string(),
            side,
            hash: String::new(),
            epoch: None,
            seq: None,
            best_bid: Some(best_bid.to_string()),
            best_ask: Some(best_ask.to_string()),
        };

        let ts_event = UnixNanos::from(3_000_000_u64);
        let ts_init = UnixNanos::from(4_000_000_u64);
        let quote = parse_quote_from_price_change(
            &change,
            instrument_id,
            2,
            2,
            Price::from("0.01"),
            true,
            Some(&last_quote),
            ts_event,
            ts_init,
        )
        .unwrap()
        .unwrap();

        let expected = QuoteTick::new(
            instrument_id,
            Price::from(best_bid),
            Price::from(best_ask),
            quantity(bid_size, 2),
            quantity(ask_size, 2),
            ts_event,
            ts_init,
        );

        assert_eq!(quote, expected);
    }

    #[rstest]
    #[case(None)]
    #[case(Some("1"))]
    fn test_parse_quote_from_price_change_missing_side_drops_by_default(
        #[case] best_ask: Option<&str>,
    ) {
        let mut quotes: PolymarketQuotes = load("ws_quotes.json");
        quotes.price_changes[0].best_ask = best_ask.map(str::to_string);
        let instrument = test_instrument();
        let ts_event = parse_timestamp_ms(&quotes.timestamp).unwrap();
        let ts_init = UnixNanos::from(1_000_000_000_u64);

        let result = parse_quote_from_price_change(
            &quotes.price_changes[0],
            instrument.id(),
            instrument.price_precision(),
            instrument.size_precision(),
            instrument.price_increment(),
            true,
            None,
            ts_event,
            ts_init,
        )
        .unwrap();

        assert!(result.is_none());
    }

    #[rstest]
    #[case(None)]
    #[case(Some("1"))]
    fn test_parse_quote_from_price_change_missing_side_uses_boundary_when_drop_disabled(
        #[case] best_ask: Option<&str>,
    ) {
        let mut quotes: PolymarketQuotes = load("ws_quotes.json");
        quotes.price_changes[0].best_ask = best_ask.map(str::to_string);
        let instrument = test_instrument_with_tick("0.005");
        let ts_event = parse_timestamp_ms(&quotes.timestamp).unwrap();
        let ts_init = UnixNanos::from(1_000_000_000_u64);

        let quote = parse_quote_from_price_change(
            &quotes.price_changes[0],
            instrument.id(),
            instrument.price_precision(),
            instrument.size_precision(),
            instrument.price_increment(),
            false,
            None,
            ts_event,
            ts_init,
        )
        .unwrap()
        .expect("quote should use boundary ask when drop is disabled");

        assert_eq!(quote.bid_price, Price::from("0.51"));
        assert_eq!(quote.bid_size, Quantity::from("150.00"));
        assert_eq!(quote.ask_price, Price::from("0.995"));
        assert_eq!(quote.ask_size, Quantity::from("0.00"));
    }

    #[rstest]
    fn test_parse_quote_from_price_change_missing_bid_uses_boundary_when_drop_disabled() {
        let mut quotes: PolymarketQuotes = load("ws_quotes.json");
        quotes.price_changes[0].side = PolymarketOrderSide::Sell;
        quotes.price_changes[0].price = "0.52".to_string();
        quotes.price_changes[0].size = "75".to_string();
        quotes.price_changes[0].best_bid = Some("0".to_string());
        quotes.price_changes[0].best_ask = Some("0.52".to_string());
        let instrument = test_instrument_with_tick("0.0025");
        let ts_event = parse_timestamp_ms(&quotes.timestamp).unwrap();
        let ts_init = UnixNanos::from(1_000_000_000_u64);

        let quote = parse_quote_from_price_change(
            &quotes.price_changes[0],
            instrument.id(),
            instrument.price_precision(),
            instrument.size_precision(),
            instrument.price_increment(),
            false,
            None,
            ts_event,
            ts_init,
        )
        .unwrap()
        .expect("quote should use boundary bid when drop is disabled");

        assert_eq!(quote.bid_price, Price::from("0.0025"));
        assert_eq!(quote.bid_size, Quantity::from("0.00"));
        assert_eq!(quote.ask_price, Price::from("0.52"));
        assert_eq!(quote.ask_size, Quantity::from("75.00"));
    }

    #[rstest]
    fn test_parse_quote_from_price_change_crossed_top_returns_none() {
        let mut quotes: PolymarketQuotes = load("ws_quotes.json");
        quotes.price_changes[0].best_bid = Some("0.70".to_string());
        quotes.price_changes[0].best_ask = Some("0.60".to_string());
        let instrument = test_instrument();
        let ts_event = parse_timestamp_ms(&quotes.timestamp).unwrap();
        let ts_init = UnixNanos::from(1_000_000_000_u64);

        let result = parse_quote_from_price_change(
            &quotes.price_changes[0],
            instrument.id(),
            instrument.price_precision(),
            instrument.size_precision(),
            instrument.price_increment(),
            false,
            None,
            ts_event,
            ts_init,
        )
        .unwrap();

        assert!(result.is_none());
    }

    fn best_bid_ask(best_bid: &str, best_ask: &str) -> PolymarketBestBidAsk {
        PolymarketBestBidAsk {
            market: Ustr::from("0xMARKET"),
            asset_id: Ustr::from("0xTOKEN"),
            best_bid: best_bid.to_string(),
            best_ask: best_ask.to_string(),
            spread: String::new(),
            timestamp: "1700000003000".to_string(),
        }
    }

    fn quantity(value: &str, precision: u8) -> Quantity {
        Quantity::from_decimal_dp(value.parse().unwrap(), precision).unwrap()
    }

    #[rstest]
    fn test_parse_quote_from_best_bid_ask_sizes_only_matching_tops() {
        let instrument = test_instrument();
        let size_precision = instrument.size_precision();
        let ts_event = UnixNanos::from(1_700_000_003_000_000_000_u64);
        let ts_init = UnixNanos::from(1_000_000_000_u64);

        let quote = parse_quote_from_best_bid_ask(
            &best_bid_ask("0.50", "0.52"),
            instrument.id(),
            instrument.price_precision(),
            size_precision,
            instrument.price_increment(),
            true,
            Some((Price::from("0.50"), quantity("100.00", size_precision))),
            Some((Price::from("0.51"), quantity("75.00", size_precision))),
            ts_event,
            ts_init,
        )
        .unwrap()
        .unwrap();

        assert_eq!(quote.instrument_id, instrument.id());
        assert_eq!(quote.bid_price, Price::from("0.50"));
        assert_eq!(quote.ask_price, Price::from("0.52"));
        assert_eq!(quote.bid_size, quantity("100.00", size_precision));
        assert_eq!(quote.ask_size, Quantity::zero(size_precision));
        assert_eq!(quote.ts_event, ts_event);
        assert_eq!(quote.ts_init, ts_init);
    }

    #[rstest]
    #[case("0", "0.52")]
    #[case("0.50", "1")]
    #[case("", "0.52")]
    #[case("0.50", "")]
    fn test_parse_quote_from_best_bid_ask_missing_side_drops_by_default(
        #[case] best_bid: &str,
        #[case] best_ask: &str,
    ) {
        let instrument = test_instrument();

        let result = parse_quote_from_best_bid_ask(
            &best_bid_ask(best_bid, best_ask),
            instrument.id(),
            instrument.price_precision(),
            instrument.size_precision(),
            instrument.price_increment(),
            true,
            None,
            None,
            UnixNanos::default(),
            UnixNanos::default(),
        )
        .unwrap();

        assert!(result.is_none());
    }

    #[rstest]
    #[case("0", "0.52", "0.01", "0.52", "0.00", "75.00")]
    #[case("0.50", "1", "0.50", "0.99", "100.00", "0.00")]
    fn test_parse_quote_from_best_bid_ask_missing_side_uses_tick_bound(
        #[case] best_bid: &str,
        #[case] best_ask: &str,
        #[case] expected_bid: &str,
        #[case] expected_ask: &str,
        #[case] expected_bid_size: &str,
        #[case] expected_ask_size: &str,
    ) {
        let instrument = test_instrument_with_tick("0.01");
        let size_precision = instrument.size_precision();

        let quote = parse_quote_from_best_bid_ask(
            &best_bid_ask(best_bid, best_ask),
            instrument.id(),
            instrument.price_precision(),
            size_precision,
            instrument.price_increment(),
            false,
            Some((Price::from("0.50"), quantity("100.00", size_precision))),
            Some((Price::from("0.52"), quantity("75.00", size_precision))),
            UnixNanos::default(),
            UnixNanos::default(),
        )
        .unwrap()
        .unwrap();

        assert_eq!(quote.instrument_id, instrument.id());
        assert_eq!(quote.bid_price, Price::from(expected_bid));
        assert_eq!(quote.ask_price, Price::from(expected_ask));
        assert_eq!(quote.bid_size, quantity(expected_bid_size, size_precision));
        assert_eq!(quote.ask_size, quantity(expected_ask_size, size_precision));
        assert_eq!(quote.ts_event, UnixNanos::default());
        assert_eq!(quote.ts_init, UnixNanos::default());
    }

    #[rstest]
    #[case("0.60", "0.60")]
    #[case("0.70", "0.60")]
    #[case("1.10", "1")]
    #[case("0", "-0.10")]
    fn test_parse_quote_from_best_bid_ask_invalid_range_returns_none(
        #[case] best_bid: &str,
        #[case] best_ask: &str,
    ) {
        let instrument = test_instrument_with_tick("0.01");

        let result = parse_quote_from_best_bid_ask(
            &best_bid_ask(best_bid, best_ask),
            instrument.id(),
            instrument.price_precision(),
            instrument.size_precision(),
            instrument.price_increment(),
            false,
            None,
            None,
            UnixNanos::default(),
            UnixNanos::default(),
        )
        .unwrap();

        assert!(result.is_none());
    }

    #[rstest]
    #[case("0.505", "0.52")]
    #[case("0.50", "0.525")]
    fn test_parse_quote_from_best_bid_ask_off_grid_returns_none(
        #[case] best_bid: &str,
        #[case] best_ask: &str,
    ) {
        let instrument = test_instrument_with_tick("0.01");
        assert_eq!(instrument.price_precision(), 4);
        assert_eq!(instrument.price_increment(), Price::from("0.01"));
        assert_eq!(instrument.price_increment().precision, 4);

        let result = parse_quote_from_best_bid_ask(
            &best_bid_ask(best_bid, best_ask),
            instrument.id(),
            instrument.price_precision(),
            instrument.size_precision(),
            instrument.price_increment(),
            false,
            None,
            None,
            UnixNanos::default(),
            UnixNanos::default(),
        )
        .unwrap();

        assert!(result.is_none());
    }
}
