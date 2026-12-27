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

//! Parsers from Lighter REST payloads to Nautilus domain types.

use ahash::{AHashMap, AHashSet};
use anyhow::Context;
use nautilus_core::{Params, UnixNanos};
use nautilus_model::{
    data::{
        Bar, BarType, BookOrder, FundingRateUpdate, OrderBookDelta, OrderBookDeltas, TradeTick,
    },
    enums::{AggressorSide, AssetClass, BookAction, BookType, OrderSide, RecordFlag},
    identifiers::{InstrumentId, Symbol, TradeId},
    instruments::{BinaryOption, CryptoPerpetual, CurrencyPair, Instrument, InstrumentAny},
    orderbook::OrderBook,
    types::{Currency, Money, Price, Quantity},
};
use rust_decimal::Decimal;
use ustr::Ustr;

use crate::{
    common::{
        enums::{LighterMarketStatus, LighterProductType, LighterTradeType},
        parse::{
            MAX_DECIMALS, funding_rate_from_percent, parse_millis_to_nanos, parse_secs_to_nanos,
            price_from_decimal, quantity_from_decimal,
        },
        symbol::{
            MARKET_ID_INFO_KEY, MarketRegistry, format_binary_option_instrument_id_with_venue,
            format_instrument_id_with_venue,
        },
    },
    config::LighterBinaryOptionsConfig,
    http::{
        models::{
            LighterBinaryOptionBook, LighterCandle, LighterEvent, LighterFunding,
            LighterFundingDirection, LighterOrderBook, LighterOrderBookOrders,
            LighterPerpOrderBookDetail, LighterSimpleOrder, LighterSpotOrderBookDetail,
            LighterTrade,
        },
        query::LighterEventKind,
    },
};

const LIGHTER_USDC_ASSET_ID: i16 = 3;
const BINARY_OPTION_SETTLEMENT_TYPE_DISCRETE: i32 = 0;
const BINARY_OPTION_SETTLEMENT_TYPE_CONTINUOUS: i32 = 1;

pub fn register_order_books(registry: &MarketRegistry, order_books: &[LighterOrderBook]) {
    let rows = order_books.iter().map(|row| (row, row));
    for order_book in preferred_order_books(registry, rows) {
        register_order_book(registry, order_book);
    }
}

pub fn register_perp_order_book_details(
    registry: &MarketRegistry,
    details: &[LighterPerpOrderBookDetail],
) {
    let rows = details.iter().map(|row| (&row.order_book, &row.order_book));
    for order_book in preferred_order_books(registry, rows) {
        register_order_book(registry, order_book);
    }
}

pub fn register_spot_order_book_details(
    registry: &MarketRegistry,
    details: &[LighterSpotOrderBookDetail],
) {
    let rows = details.iter().map(|row| (&row.order_book, &row.order_book));
    for order_book in preferred_order_books(registry, rows) {
        register_order_book(registry, order_book);
    }
}

/// Parses Lighter order book metadata into Nautilus instruments and registers their market ids.
///
/// Skips markets with an unsupported market type.
///
/// # Errors
///
/// Returns an error if supported markets are present but no instrument definition can be converted.
pub fn parse_order_book_details_instruments(
    registry: &MarketRegistry,
    perp_details: &[LighterPerpOrderBookDetail],
    spot_details: &[LighterSpotOrderBookDetail],
    ts_init: UnixNanos,
) -> anyhow::Result<Vec<InstrumentAny>> {
    parse_order_book_details_instruments_with_status(registry, perp_details, spot_details, ts_init)
        .map(|instruments| {
            instruments
                .into_iter()
                .map(|(instrument, _)| instrument)
                .collect()
        })
}

/// Parses Lighter order book metadata into Nautilus instruments and market statuses.
///
/// Skips markets with an unsupported market type.
///
/// # Errors
///
/// Returns an error if supported markets are present but no instrument definition can be converted.
pub fn parse_order_book_details_instruments_with_status(
    registry: &MarketRegistry,
    perp_details: &[LighterPerpOrderBookDetail],
    spot_details: &[LighterSpotOrderBookDetail],
    ts_init: UnixNanos,
) -> anyhow::Result<Vec<(InstrumentAny, LighterMarketStatus)>> {
    let mut instruments = Vec::with_capacity(perp_details.len() + spot_details.len());
    let mut first_error = None;
    let mut supported_len = 0_usize;

    let rows = perp_details.iter().map(|row| (&row.order_book, row));
    for detail in preferred_order_books(registry, rows) {
        supported_len += 1;

        match parse_perp_instrument(registry, detail, ts_init) {
            Ok(instrument) => instruments.push((instrument, detail.order_book.status)),
            Err(e) => {
                log::warn!(
                    "Skipping invalid Lighter perpetual instrument `{}`: {e}",
                    detail.order_book.symbol,
                );
                first_error.get_or_insert_with(|| e.to_string());
            }
        }
    }

    let rows = spot_details.iter().map(|row| (&row.order_book, row));
    for detail in preferred_order_books(registry, rows) {
        supported_len += 1;

        match parse_spot_instrument(registry, detail, ts_init) {
            Ok(instrument) => instruments.push((instrument, detail.order_book.status)),
            Err(e) => {
                log::warn!(
                    "Skipping invalid Lighter spot instrument `{}`: {e}",
                    detail.order_book.symbol,
                );
                first_error.get_or_insert_with(|| e.to_string());
            }
        }
    }

    if supported_len > 0 && instruments.is_empty() {
        anyhow::bail!(
            "failed to parse any of {supported_len} Lighter instruments: {}",
            first_error.as_deref().unwrap_or("unknown parse error"),
        );
    }

    Ok(instruments)
}

/// Parses Lighter binary option events into YES-priced Nautilus [`BinaryOption`] instruments
/// and registers eligible market IDs in `registry`.
///
/// Books outside `filter` or with unsupported payout caps, settlement types, assets, or invalid
/// parameters are skipped without registering them. `filter.active` applies only to REST event
/// queries and is not evaluated during parsing.
///
/// # Errors
///
/// Returns an error if `filter` fails validation.
pub fn parse_binary_option_events_instruments(
    registry: &MarketRegistry,
    events: &[LighterEvent],
    filter: Option<&LighterBinaryOptionsConfig>,
    ts_init: UnixNanos,
) -> anyhow::Result<Vec<InstrumentAny>> {
    parse_binary_option_events_instruments_with_status(registry, events, filter, ts_init).map(
        |instruments| {
            instruments
                .into_iter()
                .map(|(instrument, _)| instrument)
                .collect()
        },
    )
}

/// Lifecycle metadata parsed alongside a Lighter binary option instrument.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BinaryOptionBookLifecycle {
    pub market_id: i64,
    pub status: LighterMarketStatus,
    pub is_frozen: bool,
    pub start_ms: i64,
    pub end_ms: i64,
    pub price_decimals: u8,
    pub settlement_cap: i32,
    pub settlement_price_ticks: Option<i32>,
    pub taker_delay_ms: Option<u64>,
}

/// Parses Lighter binary option events into YES-priced Nautilus [`BinaryOption`] instruments
/// with their venue statuses and registers eligible market IDs in `registry`.
///
/// Books outside `filter` or with unsupported payout caps, settlement types, assets, or invalid
/// parameters are skipped without registering them. `filter.active` applies only to REST event
/// queries and is not evaluated during parsing.
///
/// # Errors
///
/// Returns an error if `filter` fails validation.
pub fn parse_binary_option_events_instruments_with_status(
    registry: &MarketRegistry,
    events: &[LighterEvent],
    filter: Option<&LighterBinaryOptionsConfig>,
    ts_init: UnixNanos,
) -> anyhow::Result<Vec<(InstrumentAny, LighterMarketStatus)>> {
    parse_binary_option_events_with_lifecycle(registry, events, filter, ts_init).map(|items| {
        items
            .into_iter()
            .map(|(instrument, lifecycle)| (instrument, lifecycle.status))
            .collect()
    })
}

pub(crate) fn parse_binary_option_events_with_lifecycle(
    registry: &MarketRegistry,
    events: &[LighterEvent],
    filter: Option<&LighterBinaryOptionsConfig>,
    ts_init: UnixNanos,
) -> anyhow::Result<Vec<(InstrumentAny, BinaryOptionBookLifecycle)>> {
    if let Some(filter) = filter {
        filter.validate()?;
    }

    let filter_index = filter.map(BinaryOptionFilterIndex::from_config);
    let mut instruments = Vec::new();
    let mut seen_markets = AHashSet::new();

    for event in events {
        if filter_index
            .as_ref()
            .is_some_and(|index| !index.matches_event(event))
        {
            continue;
        }

        let event_ctx = BinaryOptionEventContext::from_event(event);

        for book in &event.order_books {
            let market_id = book.order_book.market_id;

            if filter_index
                .as_ref()
                .is_some_and(|index| !index.matches_book(book))
            {
                continue;
            }

            if !seen_markets.insert(market_id) {
                continue;
            }

            match parse_binary_option_instrument(registry, &event_ctx, book, ts_init) {
                Ok((instrument, lifecycle)) => instruments.push((instrument, lifecycle)),
                Err(e) => {
                    log::debug!(
                        "Skipping Lighter binary option `{}` (market_id={market_id}): {e}",
                        book.order_book.symbol,
                    );
                }
            }
        }
    }

    Ok(instruments)
}

/// Parses a Lighter trade into a Nautilus [`TradeTick`].
///
/// # Errors
///
/// Returns an error if the row is a `market-settlement` entry or if the price,
/// size, timestamp, or trade id is invalid.
pub fn parse_trade_tick(
    trade: &LighterTrade,
    instrument: &InstrumentAny,
    ts_init: UnixNanos,
) -> anyhow::Result<TradeTick> {
    anyhow::ensure!(
        trade.trade_type != LighterTradeType::MarketSettlement,
        "Lighter market-settlement row {} cannot be parsed as a TradeTick",
        trade.trade_id,
    );

    let price = price_from_decimal(trade.price, instrument.price_precision())?;
    let size = quantity_from_decimal(trade.size, instrument.size_precision())?;
    let aggressor_side = aggressor_side_from_is_maker_ask(trade.is_maker_ask);

    let trade_id = match trade.trade_id_str.as_deref() {
        Some(s) => TradeId::new_checked(s),
        None => TradeId::new_checked(trade.trade_id.to_string()),
    }
    .context("invalid Lighter trade identifier")?;

    let timestamp_ms =
        u64::try_from(trade.timestamp).context("negative Lighter trade timestamp")?;
    let ts_event = parse_millis_to_nanos(timestamp_ms)?;

    TradeTick::new_checked(
        instrument.id(),
        price,
        size,
        aggressor_side,
        trade_id,
        ts_event,
        ts_init,
    )
    .context("failed to construct TradeTick from Lighter trade")
}

/// Parses a Lighter candle into a Nautilus [`Bar`].
///
/// # Errors
///
/// Returns an error if any price, volume, or timestamp field cannot be converted.
pub fn parse_candle_bar(
    candle: &LighterCandle,
    bar_type: BarType,
    instrument: &InstrumentAny,
    ts_init: UnixNanos,
) -> anyhow::Result<Bar> {
    anyhow::ensure!(
        candle.open > Decimal::ZERO,
        "non-positive candle open `{}`",
        candle.open
    );
    anyhow::ensure!(
        candle.high > Decimal::ZERO,
        "non-positive candle high `{}`",
        candle.high
    );
    anyhow::ensure!(
        candle.low > Decimal::ZERO,
        "non-positive candle low `{}`",
        candle.low
    );
    anyhow::ensure!(
        candle.close > Decimal::ZERO,
        "non-positive candle close `{}`",
        candle.close
    );

    let timestamp_ms =
        u64::try_from(candle.timestamp).context("negative Lighter candle timestamp")?;
    let ts_event = parse_millis_to_nanos(timestamp_ms)?;
    let price_precision = instrument.price_precision();
    let size_precision = instrument.size_precision();

    let open = Price::from_decimal_dp(candle.open, price_precision)
        .map_err(|e| anyhow::anyhow!("invalid candle open: {e}"))?;
    let high = Price::from_decimal_dp(candle.high, price_precision)
        .map_err(|e| anyhow::anyhow!("invalid candle high: {e}"))?;
    let low = Price::from_decimal_dp(candle.low, price_precision)
        .map_err(|e| anyhow::anyhow!("invalid candle low: {e}"))?;
    let close = Price::from_decimal_dp(candle.close, price_precision)
        .map_err(|e| anyhow::anyhow!("invalid candle close: {e}"))?;
    anyhow::ensure!(
        candle.volume_base.is_sign_positive(),
        "negative candle volume `{}`",
        candle.volume_base,
    );
    let volume = Quantity::from_decimal_dp(candle.volume_base, size_precision)
        .map_err(|e| anyhow::anyhow!("invalid candle volume: {e}"))?;

    Bar::new_checked(bar_type, open, high, low, close, volume, ts_event, ts_init)
        .context("failed to construct Bar from Lighter candle")
}

/// Parses a Lighter historical funding row into a Nautilus [`FundingRateUpdate`].
///
/// Lighter returns `rate` as a magnitude and `direction` as the side paying
/// the funding. Nautilus uses the conventional signed rate: positive when
/// longs pay shorts and negative when shorts pay longs.
///
/// # Errors
///
/// Returns an error if the timestamp cannot be converted.
pub fn parse_funding_rate_update(
    funding: &LighterFunding,
    instrument_id: InstrumentId,
    interval: Option<u16>,
    ts_init: UnixNanos,
) -> anyhow::Result<FundingRateUpdate> {
    let timestamp =
        u64::try_from(funding.timestamp).context("negative Lighter funding timestamp")?;
    let ts_event = parse_secs_to_nanos(timestamp)?;
    let magnitude = funding_rate_from_percent(funding.rate);
    let rate = match funding.direction {
        LighterFundingDirection::Long => magnitude,
        LighterFundingDirection::Short => -magnitude,
    };

    Ok(FundingRateUpdate::new(
        instrument_id,
        rate,
        interval,
        None,
        ts_event,
        ts_init,
    ))
}

/// Parses an HTTP order book snapshot response into Nautilus order book deltas.
///
/// # Errors
///
/// Returns an error if any price or size cannot be converted.
pub fn parse_order_book_snapshot(
    snapshot: &LighterOrderBookOrders,
    instrument_id: InstrumentId,
    price_precision: u8,
    size_precision: u8,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
) -> anyhow::Result<OrderBookDeltas> {
    let total_levels = snapshot.bids.len() + snapshot.asks.len();
    let mut deltas = Vec::with_capacity(total_levels + 1);
    let mut clear = OrderBookDelta::clear(instrument_id, 0, ts_event, ts_init);
    if total_levels == 0 {
        clear.flags |= RecordFlag::F_LAST as u8;
    }

    deltas.push(clear);

    let mut processed = 0_usize;

    for bid in &snapshot.bids {
        let price = price_from_decimal(bid.price, price_precision)?;
        let size = quantity_from_decimal(bid.remaining_base_amount, size_precision)?;
        let order_id =
            u64::try_from(bid.order_index).context("negative Lighter bid order index")?;
        let order = BookOrder::new(OrderSide::Buy, price, size, order_id);
        processed += 1;
        let sequence = processed as u64;
        let delta = OrderBookDelta::new_checked(
            instrument_id,
            BookAction::Add,
            order,
            snapshot_flags(processed, total_levels),
            sequence,
            ts_event,
            ts_init,
        )
        .context("failed to construct Lighter bid snapshot delta")?;
        deltas.push(delta);
    }

    for ask in &snapshot.asks {
        let price = price_from_decimal(ask.price, price_precision)?;
        let size = quantity_from_decimal(ask.remaining_base_amount, size_precision)?;
        let order_id =
            u64::try_from(ask.order_index).context("negative Lighter ask order index")?;
        let order = BookOrder::new(OrderSide::Sell, price, size, order_id);
        processed += 1;
        let sequence = processed as u64;
        let delta = OrderBookDelta::new_checked(
            instrument_id,
            BookAction::Add,
            order,
            snapshot_flags(processed, total_levels),
            sequence,
            ts_event,
            ts_init,
        )
        .context("failed to construct Lighter ask snapshot delta")?;
        deltas.push(delta);
    }

    OrderBookDeltas::new_checked(instrument_id, deltas)
        .context("failed to construct OrderBookDeltas from Lighter order book snapshot")
}

/// Parses an HTTP `orderBookOrders` snapshot into an aggregated [`OrderBook`].
///
/// The REST endpoint returns each resting order separately, while WebSocket
/// `order_book` updates carry already-aggregated price levels. To keep
/// snapshot semantics consistent with the live feed, sizes are summed per
/// price on each side and added as a single L2 entry per level.
///
/// The snapshot itself carries no venue timestamp (Lighter's `LighterSimpleOrder`
/// `transaction_time` is `0` for resting orders), so the constructed book's
/// `ts_last` is left at [`UnixNanos::default`]. The first WebSocket delta
/// applied after the snapshot will install a real venue timestamp and avoid
/// spurious "out-of-order" warnings against a wall-clock placeholder.
#[must_use]
pub fn parse_l2_order_book_snapshot(
    snapshot: &LighterOrderBookOrders,
    instrument_id: InstrumentId,
    price_precision: u8,
    size_precision: u8,
) -> OrderBook {
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);
    let mut sequence: u64 = 0;
    let ts_event = UnixNanos::default();

    let bid_levels = aggregate_order_levels(&snapshot.bids, price_precision, size_precision);
    let ask_levels = aggregate_order_levels(&snapshot.asks, price_precision, size_precision);

    sequence += 1;
    book.clear(sequence, ts_event);

    for (price, size) in bid_levels {
        sequence += 1;
        let order = BookOrder::new(OrderSide::Buy, price, size, 0);
        book.add(order, BookAction::Add as u8, sequence, ts_event);
    }

    for (price, size) in ask_levels {
        sequence += 1;
        let order = BookOrder::new(OrderSide::Sell, price, size, 0);
        book.add(order, BookAction::Add as u8, sequence, ts_event);
    }

    book
}

fn aggregate_order_levels(
    orders: &[LighterSimpleOrder],
    price_precision: u8,
    size_precision: u8,
) -> Vec<(Price, Quantity)> {
    use std::collections::BTreeMap;

    let mut levels: BTreeMap<Decimal, Decimal> = BTreeMap::new();

    for order in orders {
        if !order.remaining_base_amount.is_sign_positive() || order.remaining_base_amount.is_zero()
        {
            continue;
        }

        *levels.entry(order.price).or_insert(Decimal::ZERO) += order.remaining_base_amount;
    }

    levels
        .into_iter()
        .filter_map(|(price, size)| {
            let price = match Price::from_decimal_dp(price, price_precision) {
                Ok(p) => p,
                Err(e) => {
                    log::warn!("Skipping Lighter snapshot price `{price}`: {e}");
                    return None;
                }
            };

            let size = match Quantity::from_decimal_dp(size, size_precision) {
                Ok(q) => q,
                Err(e) => {
                    log::warn!("Skipping Lighter snapshot size `{size}`: {e}");
                    return None;
                }
            };

            Some((price, size))
        })
        .collect()
}

fn aggressor_side_from_is_maker_ask(is_maker_ask: bool) -> AggressorSide {
    if is_maker_ask {
        AggressorSide::Buy
    } else {
        AggressorSide::Sell
    }
}

fn snapshot_flags(processed: usize, total_levels: usize) -> u8 {
    let mut flags = RecordFlag::F_SNAPSHOT as u8;
    if processed == total_levels {
        flags |= RecordFlag::F_LAST as u8;
    }

    flags
}

fn preferred_order_books<'a, T>(
    registry: &MarketRegistry,
    rows: impl Iterator<Item = (&'a LighterOrderBook, T)>,
) -> impl Iterator<Item = T> {
    let mut indices = AHashMap::new();
    let mut selected: Vec<(LighterMarketStatus, T)> = Vec::new();

    for (order_book, row) in rows {
        if !is_supported_product(order_book) {
            continue;
        }

        let id = format_instrument_id_with_venue(
            order_book.symbol.as_str(),
            order_book.market_type,
            registry.venue(),
        );
        let status = order_book.status;

        if let Some(&index) = indices.get(&id) {
            let (previous, _) = &selected[index];
            if *previous != LighterMarketStatus::Active || status == LighterMarketStatus::Active {
                selected[index] = (status, row);
            }
        } else {
            indices.insert(id, selected.len());
            selected.push((status, row));
        }
    }

    selected.into_iter().map(|(_, row)| row)
}

fn register_order_book(registry: &MarketRegistry, order_book: &LighterOrderBook) {
    registry.insert(
        order_book.market_id,
        order_book.symbol.as_str(),
        order_book.market_type,
    );
}

fn is_supported_product(order_book: &LighterOrderBook) -> bool {
    let market_type = order_book.market_type;
    if market_type.is_supported() {
        return true;
    }

    let symbol = order_book.symbol;
    let market_id = order_book.market_id;

    if market_type == LighterProductType::Other {
        log::warn!(
            "Skipping Lighter market `{symbol}` (market_id={market_id}): unfamiliar market type"
        );
    } else {
        log::debug!(
            "Skipping Lighter market `{symbol}` (market_id={market_id}): unsupported market type `{market_type}`"
        );
    }

    false
}

fn parse_perp_instrument(
    registry: &MarketRegistry,
    detail: &LighterPerpOrderBookDetail,
    ts_init: UnixNanos,
) -> anyhow::Result<InstrumentAny> {
    let order_book = &detail.order_book;

    let instrument_id = format_instrument_id_with_venue(
        order_book.symbol.as_str(),
        order_book.market_type,
        registry.venue(),
    );

    let raw_symbol = Symbol::from_ustr_unchecked(order_book.symbol);
    let settlement_currency = registry.settlement_currency();

    let (base_currency, quote_currency) = symbol_currencies(
        order_book.symbol.as_str(),
        settlement_currency.code.as_str(),
    );

    let price_increment = price_increment(detail.price_decimals)?;
    let size_increment = quantity_increment(detail.size_decimals)?;

    let instrument = CryptoPerpetual::builder()
        .instrument_id(instrument_id)
        .raw_symbol(raw_symbol)
        .base_currency(base_currency)
        .quote_currency(quote_currency)
        .settlement_currency(settlement_currency)
        .is_inverse(false)
        .price_precision(detail.price_decimals)
        .size_precision(detail.size_decimals)
        .price_increment(price_increment)
        .size_increment(size_increment)
        .maybe_min_quantity(min_quantity(order_book, detail.size_decimals)?)
        .maybe_max_notional(max_notional(order_book, quote_currency)?)
        .maybe_min_notional(min_notional(order_book, quote_currency)?)
        .margin_init(margin_fraction(detail.default_initial_margin_fraction))
        .margin_maint(margin_fraction(detail.maintenance_margin_fraction))
        .info(Params::new(
            [(
                MARKET_ID_INFO_KEY.to_owned(),
                serde_json::Value::from(order_book.market_id),
            )]
            .into_iter()
            .collect(),
        ))
        .ts_event(ts_init)
        .ts_init(ts_init)
        .build()
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    registry.insert(
        order_book.market_id,
        order_book.symbol.as_str(),
        order_book.market_type,
    );

    Ok(InstrumentAny::CryptoPerpetual(instrument))
}

fn parse_spot_instrument(
    registry: &MarketRegistry,
    detail: &LighterSpotOrderBookDetail,
    ts_init: UnixNanos,
) -> anyhow::Result<InstrumentAny> {
    let order_book = &detail.order_book;

    let instrument_id = format_instrument_id_with_venue(
        order_book.symbol.as_str(),
        order_book.market_type,
        registry.venue(),
    );

    let raw_symbol = Symbol::from_ustr_unchecked(order_book.symbol);
    let (base_currency, quote_currency) = spot_symbol_currencies(order_book.symbol.as_str())?;
    let price_increment = price_increment(detail.price_decimals)?;
    let size_increment = quantity_increment(detail.size_decimals)?;

    let instrument = CurrencyPair::builder()
        .instrument_id(instrument_id)
        .raw_symbol(raw_symbol)
        .base_currency(base_currency)
        .quote_currency(quote_currency)
        .price_precision(detail.price_decimals)
        .size_precision(detail.size_decimals)
        .price_increment(price_increment)
        .size_increment(size_increment)
        .maybe_min_quantity(min_quantity(order_book, detail.size_decimals)?)
        .maybe_max_notional(max_notional(order_book, quote_currency)?)
        .maybe_min_notional(min_notional(order_book, quote_currency)?)
        .info(Params::new(
            [(
                MARKET_ID_INFO_KEY.to_owned(),
                serde_json::Value::from(order_book.market_id),
            )]
            .into_iter()
            .collect(),
        ))
        .ts_event(ts_init)
        .ts_init(ts_init)
        .build()
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    registry.insert(
        order_book.market_id,
        order_book.symbol.as_str(),
        order_book.market_type,
    );

    Ok(InstrumentAny::CurrencyPair(instrument))
}

struct BinaryOptionFilterIndex<'a> {
    creator_account_index: Option<i64>,
    operator_account_index: Option<i64>,
    market_deployer: Option<&'a str>,
    tag: Option<&'a str>,
    event_kind: Option<LighterEventKind>,
    event_ids: Option<AHashSet<i64>>,
    market_ids: Option<AHashSet<i64>>,
}

impl<'a> BinaryOptionFilterIndex<'a> {
    fn from_config(config: &'a LighterBinaryOptionsConfig) -> Self {
        let event_ids = (!config.event_ids.is_empty())
            .then(|| config.event_ids.iter().map(|&id| id as i64).collect());
        let market_ids = (!config.market_ids.is_empty())
            .then(|| config.market_ids.iter().map(|&id| id as i64).collect());

        Self {
            creator_account_index: config.creator_account_index.map(|v| v as i64),
            operator_account_index: config.operator_account_index.map(|v| v as i64),
            market_deployer: config.market_deployer.as_deref().map(str::trim),
            tag: config.tag.as_deref().map(str::trim),
            event_kind: config.event_kind,
            event_ids,
            market_ids,
        }
    }

    fn matches_event(&self, event: &LighterEvent) -> bool {
        if let Some(creator) = self.creator_account_index
            && event.creator_account_index != creator
        {
            return false;
        }

        if let Some(tag) = self.tag
            && event.tag != tag
        {
            return false;
        }

        if let Some(kind) = self.event_kind
            && event.event_kind != kind
        {
            return false;
        }

        if let Some(event_ids) = &self.event_ids
            && !event_ids.contains(&event.event_id)
        {
            return false;
        }

        true
    }

    fn matches_book(&self, book: &LighterBinaryOptionBook) -> bool {
        if let Some(operator) = self.operator_account_index
            && book.order_book.operator_account_index != Some(operator)
        {
            return false;
        }

        if let Some(deployer) = self.market_deployer
            && book.order_book.market_deployer.as_deref() != Some(deployer)
        {
            return false;
        }

        if let Some(market_ids) = &self.market_ids
            && !market_ids.contains(&book.order_book.market_id)
        {
            return false;
        }

        true
    }
}

fn index_event_outcomes(metadata: &serde_json::Value) -> AHashMap<i64, &serde_json::Value> {
    let Some(outcomes) = metadata
        .get("outcomes")
        .and_then(serde_json::Value::as_array)
    else {
        return AHashMap::new();
    };

    let mut by_market_id = AHashMap::with_capacity(outcomes.len());

    for entry in outcomes {
        if let Some(market_id) = json_market_id(entry.get("market_id")) {
            by_market_id.entry(market_id).or_insert(entry);
        }
    }

    by_market_id
}

fn json_market_id(value: Option<&serde_json::Value>) -> Option<i64> {
    let value = value?;
    if let Some(id) = value.as_i64() {
        return (id > 0).then_some(id);
    }

    value
        .as_str()
        .and_then(|s| s.trim().parse::<i64>().ok())
        .filter(|&id| id > 0)
}

const fn event_kind_label(event_kind: LighterEventKind) -> &'static str {
    match event_kind {
        LighterEventKind::OneOff => "one_off",
        LighterEventKind::Recurrent => "recurrent",
    }
}

struct BinaryOptionEventContext<'a> {
    event: &'a LighterEvent,
    event_id: Ustr,
    event_kind: &'static str,
    outcomes_by_market_id: AHashMap<i64, &'a serde_json::Value>,
    event_rules: Option<&'a serde_json::Value>,
    resolution: Option<&'a serde_json::Value>,
}

impl<'a> BinaryOptionEventContext<'a> {
    fn from_event(event: &'a LighterEvent) -> Self {
        Self {
            event,
            event_id: Ustr::from(&event.event_id.to_string()),
            event_kind: event_kind_label(event.event_kind),
            outcomes_by_market_id: index_event_outcomes(&event.metadata),
            event_rules: event.metadata.get("rules").filter(|v| !v.is_null()),
            resolution: event.metadata.get("resolution").filter(|v| !v.is_null()),
        }
    }

    fn outcome_metadata(&self, market_id: i64) -> BinaryOptionOutcomeMetadata<'a> {
        let entry = self.outcomes_by_market_id.get(&market_id).copied();
        let label = entry
            .and_then(|v| v.get("label"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let rules = entry.and_then(|v| v.get("rules")).filter(|v| !v.is_null());

        BinaryOptionOutcomeMetadata {
            label,
            entry,
            rules,
        }
    }
}

struct BinaryOptionOutcomeMetadata<'a> {
    label: Option<&'a str>,
    entry: Option<&'a serde_json::Value>,
    rules: Option<&'a serde_json::Value>,
}

struct ValidatedBinaryOptionBook {
    settlement_type: &'static str,
    settlement_cap: i32,
    full_payout: Decimal,
    default_price_ticks: i32,
    default_price: Decimal,
    start_ms: i64,
    end_ms: i64,
    activation_ns: UnixNanos,
    expiration_ns: UnixNanos,
}

fn validate_binary_option_book(
    currency: Currency,
    book: &LighterBinaryOptionBook,
) -> anyhow::Result<ValidatedBinaryOptionBook> {
    let order_book = &book.order_book;
    anyhow::ensure!(
        order_book.market_type == LighterProductType::BinaryOptions,
        "unexpected market_type `{}`",
        order_book.market_type,
    );
    anyhow::ensure!(
        order_book.market_id > 0,
        "non-positive market_id `{}`",
        order_book.market_id,
    );
    anyhow::ensure!(
        !order_book.symbol.trim().is_empty(),
        "empty binary option symbol",
    );
    anyhow::ensure!(
        currency == Currency::USDC(),
        "binary options require USDC settlement currency, was {}",
        currency.code,
    );
    anyhow::ensure!(
        order_book.base_asset_id == LIGHTER_USDC_ASSET_ID
            && order_book.quote_asset_id == LIGHTER_USDC_ASSET_ID,
        "unsupported binary option assets: base={}, quote={}",
        order_book.base_asset_id,
        order_book.quote_asset_id,
    );

    let price_decimals = book.price_decimals;
    let size_decimals = book.size_decimals;
    anyhow::ensure!(
        price_decimals > 0 && price_decimals <= MAX_DECIMALS,
        "binary option price_decimals `{price_decimals}` must be in [1, {MAX_DECIMALS}]",
    );
    anyhow::ensure!(
        size_decimals <= MAX_DECIMALS,
        "binary option size_decimals `{size_decimals}` must be in [0, {MAX_DECIMALS}]",
    );
    anyhow::ensure!(
        price_decimals == order_book.supported_price_decimals,
        "price_decimals {price_decimals} does not match supported_price_decimals {}",
        order_book.supported_price_decimals,
    );
    anyhow::ensure!(
        size_decimals == order_book.supported_size_decimals,
        "size_decimals {size_decimals} does not match supported_size_decimals {}",
        order_book.supported_size_decimals,
    );

    let settlement_type = match order_book.settlement_type {
        Some(BINARY_OPTION_SETTLEMENT_TYPE_DISCRETE) => "discrete",
        Some(BINARY_OPTION_SETTLEMENT_TYPE_CONTINUOUS) => "continuous",
        other => anyhow::bail!("unsupported settlement_type `{other:?}`"),
    };

    let settlement_cap = order_book
        .settlement_cap
        .context("missing settlement_cap")?;
    anyhow::ensure!(
        settlement_cap > 1,
        "settlement_cap `{settlement_cap}` must exceed 1 tick",
    );
    let full_payout = Decimal::new(i64::from(settlement_cap), u32::from(price_decimals));
    anyhow::ensure!(
        full_payout == Decimal::ONE,
        "unsupported full payout `{full_payout}` USDC (only 1 USDC is supported)",
    );

    let default_price_ticks = order_book.default_price.context("missing default_price")?;
    anyhow::ensure!(
        (0..=settlement_cap).contains(&default_price_ticks),
        "default_price `{default_price_ticks}` outside [0, {settlement_cap}]",
    );
    let default_price = Decimal::new(i64::from(default_price_ticks), u32::from(price_decimals));

    let start_ms = order_book
        .start_timestamp
        .context("missing start_timestamp")?;
    let end_ms = order_book.end_timestamp.context("missing end_timestamp")?;
    anyhow::ensure!(
        start_ms >= 0 && end_ms > 0 && start_ms < end_ms,
        "invalid trading window: start_timestamp={start_ms}, end_timestamp={end_ms}",
    );
    let activation_ns = parse_millis_to_nanos(start_ms as u64)?;
    let expiration_ns = parse_millis_to_nanos(end_ms as u64)?;

    Ok(ValidatedBinaryOptionBook {
        settlement_type,
        settlement_cap,
        full_payout,
        default_price_ticks,
        default_price,
        start_ms,
        end_ms,
        activation_ns,
        expiration_ns,
    })
}

fn parse_binary_option_instrument(
    registry: &MarketRegistry,
    event_ctx: &BinaryOptionEventContext<'_>,
    book: &LighterBinaryOptionBook,
    ts_init: UnixNanos,
) -> anyhow::Result<(InstrumentAny, BinaryOptionBookLifecycle)> {
    let order_book = &book.order_book;
    let currency = registry.settlement_currency();
    let validated = validate_binary_option_book(currency, book)?;

    let price_decimals = book.price_decimals;
    let size_decimals = book.size_decimals;
    let instrument_id = format_binary_option_instrument_id_with_venue(
        order_book.symbol.as_str(),
        order_book.market_id,
        registry.venue(),
    );
    let raw_symbol = Symbol::from_ustr_unchecked(order_book.symbol);
    let price_increment = price_increment(price_decimals)?;
    let size_increment = quantity_increment(size_decimals)?;
    let min_price = price_increment;
    let max_price = Price::from_decimal_dp(
        Decimal::new(
            i64::from(validated.settlement_cap - 1),
            u32::from(price_decimals),
        ),
        price_decimals,
    )
    .map_err(|e| anyhow::anyhow!("{e}"))?;

    let outcome_meta = event_ctx.outcome_metadata(order_book.market_id);
    let description = build_binary_option_description(event_ctx.event, outcome_meta.label);
    let outcome = Ustr::from("YES");
    let taker_delay_ms = event_ctx.event.active_taker_delay_ms();
    let info = build_binary_option_info(
        event_ctx,
        order_book,
        price_decimals,
        &validated,
        &outcome_meta,
        taker_delay_ms,
    );

    anyhow::ensure!(
        order_book.min_quote_amount >= Decimal::ZERO,
        "min_quote_amount must be non-negative, was {}",
        order_book.min_quote_amount,
    );
    anyhow::ensure!(
        order_book.order_quote_limit >= Decimal::ZERO,
        "order_quote_limit must be non-negative, was {}",
        order_book.order_quote_limit,
    );
    anyhow::ensure!(
        order_book.order_quote_limit.is_zero()
            || order_book.min_quote_amount <= order_book.order_quote_limit,
        "min_quote_amount {} exceeds order_quote_limit {}",
        order_book.min_quote_amount,
        order_book.order_quote_limit,
    );

    let min_qty = min_quantity(order_book, size_decimals)?;
    let max_notional_value = max_notional(order_book, currency)?;
    let min_notional_value = min_notional(order_book, currency)?;

    let instrument = BinaryOption::builder()
        .instrument_id(instrument_id)
        .raw_symbol(raw_symbol)
        .asset_class(AssetClass::Alternative)
        .currency(currency)
        .activation_ns(validated.activation_ns)
        .expiration_ns(validated.expiration_ns)
        .price_precision(price_decimals)
        .size_precision(size_decimals)
        .price_increment(price_increment)
        .size_increment(size_increment)
        .event_id(event_ctx.event_id)
        .outcome(outcome)
        .maybe_description(description)
        .maybe_min_quantity(min_qty)
        .maybe_max_notional(max_notional_value)
        .maybe_min_notional(min_notional_value)
        .max_price(max_price)
        .min_price(min_price)
        .info(info)
        .ts_event(ts_init)
        .ts_init(ts_init)
        .build()
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    registry.insert(
        order_book.market_id,
        order_book.symbol.as_str(),
        LighterProductType::BinaryOptions,
    );

    let lifecycle = BinaryOptionBookLifecycle {
        market_id: order_book.market_id,
        status: order_book.status,
        is_frozen: order_book.is_frozen.unwrap_or(false),
        start_ms: validated.start_ms,
        end_ms: validated.end_ms,
        price_decimals,
        settlement_cap: validated.settlement_cap,
        settlement_price_ticks: order_book.settlement_price,
        taker_delay_ms,
    };

    Ok((InstrumentAny::BinaryOption(instrument), lifecycle))
}

fn build_binary_option_description(
    event: &LighterEvent,
    outcome_label: Option<&str>,
) -> Option<Ustr> {
    let title = event.title.trim();
    match (title.is_empty(), outcome_label) {
        (false, Some(label)) => Some(Ustr::from(&format!("{title}: {label}"))),
        (true, Some(label)) => Some(Ustr::from(label)),
        (false, None) => Some(Ustr::from(title)),
        (true, None) => {
            let desc = event.description.trim();
            (!desc.is_empty()).then(|| Ustr::from(desc))
        }
    }
}

fn build_binary_option_info(
    event_ctx: &BinaryOptionEventContext<'_>,
    order_book: &LighterOrderBook,
    price_decimals: u8,
    validated: &ValidatedBinaryOptionBook,
    outcome: &BinaryOptionOutcomeMetadata<'_>,
    taker_delay_ms: Option<u64>,
) -> Params {
    let event = event_ctx.event;
    let mut entries = Vec::with_capacity(32);
    entries.push((
        MARKET_ID_INFO_KEY.to_owned(),
        serde_json::Value::from(order_book.market_id),
    ));
    entries.push((
        "event_id".to_owned(),
        serde_json::Value::from(event.event_id),
    ));
    entries.push((
        "event_title".to_owned(),
        serde_json::Value::from(event.title.clone()),
    ));
    entries.push((
        "event_description".to_owned(),
        serde_json::Value::from(event.description.clone()),
    ));
    entries.push(("tag".to_owned(), serde_json::Value::from(event.tag.clone())));
    entries.push((
        "event_kind".to_owned(),
        serde_json::Value::from(event_ctx.event_kind),
    ));
    entries.push((
        "recurrence_period_seconds".to_owned(),
        serde_json::Value::from(event.recurrence_period_seconds),
    ));
    entries.push((
        "creator_account_index".to_owned(),
        serde_json::Value::from(event.creator_account_index),
    ));
    entries.push((
        "event_start_at".to_owned(),
        serde_json::Value::from(event.start_at),
    ));
    entries.push((
        "event_end_at".to_owned(),
        serde_json::Value::from(event.end_at),
    ));
    entries.push((
        "start_timestamp".to_owned(),
        serde_json::Value::from(validated.start_ms),
    ));
    entries.push((
        "end_timestamp".to_owned(),
        serde_json::Value::from(validated.end_ms),
    ));
    entries.push((
        "settlement_type".to_owned(),
        serde_json::Value::from(validated.settlement_type),
    ));
    entries.push((
        "settlement_cap".to_owned(),
        serde_json::Value::from(validated.settlement_cap),
    ));
    entries.push((
        "full_payout".to_owned(),
        serde_json::Value::from(validated.full_payout.to_string()),
    ));
    entries.push((
        "default_price_ticks".to_owned(),
        serde_json::Value::from(validated.default_price_ticks),
    ));
    entries.push((
        "default_price".to_owned(),
        serde_json::Value::from(validated.default_price.to_string()),
    ));
    entries.push((
        "status".to_owned(),
        serde_json::Value::from(order_book.status.as_ref()),
    ));
    entries.push((
        "taker_fee".to_owned(),
        serde_json::Value::from(order_book.taker_fee.to_string()),
    ));
    entries.push((
        "maker_fee".to_owned(),
        serde_json::Value::from(order_book.maker_fee.to_string()),
    ));

    let mut push_opt = |key: &str, value: Option<serde_json::Value>| {
        if let Some(value) = value {
            entries.push((key.to_owned(), value));
        }
    };

    push_opt(
        "operator_account_index",
        order_book
            .operator_account_index
            .map(serde_json::Value::from),
    );
    push_opt(
        "fee_collector_account_index",
        order_book
            .fee_collector_account_index
            .map(serde_json::Value::from),
    );
    push_opt(
        "market_deployer",
        order_book
            .market_deployer
            .as_deref()
            .map(serde_json::Value::from),
    );
    push_opt(
        "is_frozen",
        order_book.is_frozen.map(serde_json::Value::from),
    );

    if order_book.status == LighterMarketStatus::Settled {
        push_opt("outcome", order_book.outcome.map(serde_json::Value::from));

        if let Some(ticks) = order_book
            .settlement_price
            .filter(|ticks| (0..=validated.settlement_cap).contains(ticks))
        {
            let settlement_price = Decimal::new(i64::from(ticks), u32::from(price_decimals));
            push_opt(
                "settlement_price_ticks",
                Some(serde_json::Value::from(ticks)),
            );
            push_opt(
                "settlement_price",
                Some(serde_json::Value::from(settlement_price.to_string())),
            );
        }
    }

    push_opt(
        "is_taker_fee_enabled",
        order_book.is_taker_fee_enabled.map(serde_json::Value::from),
    );
    push_opt(
        "is_maker_fee_enabled",
        order_book.is_maker_fee_enabled.map(serde_json::Value::from),
    );
    push_opt(
        "open_interest_limit",
        order_book
            .open_interest_limit
            .map(|limit| serde_json::Value::from(limit.to_string())),
    );
    push_opt("outcome_label", outcome.label.map(serde_json::Value::from));
    push_opt("outcome_metadata", outcome.entry.cloned());
    push_opt("rules", outcome.rules.or(event_ctx.event_rules).cloned());
    push_opt("event_rules", event_ctx.event_rules.cloned());
    push_opt("resolution", event_ctx.resolution.cloned());
    push_opt(
        "taker_delay_ms",
        taker_delay_ms.map(serde_json::Value::from),
    );
    push_opt(
        "event_metadata",
        (!event.metadata.is_null()).then(|| event.metadata.clone()),
    );

    Params::new(entries.into_iter().collect())
}

fn spot_symbol_currencies(symbol: &str) -> anyhow::Result<(Currency, Currency)> {
    let (base, quote) = symbol
        .split_once('/')
        .context("Lighter spot symbol must use BASE/QUOTE format")?;
    let base = base.trim();
    let quote = quote.trim();
    anyhow::ensure!(
        !base.is_empty() && !quote.is_empty() && !quote.contains('/'),
        "Lighter spot symbol must contain one nonempty BASE/QUOTE pair",
    );

    Ok((
        Currency::get_or_create_crypto(base),
        Currency::get_or_create_crypto(quote),
    ))
}

fn symbol_currencies(symbol: &str, default_quote: &str) -> (Currency, Currency) {
    let (base, quote) = symbol.split_once('/').unwrap_or((symbol, default_quote));

    (
        Currency::get_or_create_crypto(base),
        Currency::get_or_create_crypto(quote),
    )
}

fn price_increment(decimals: u8) -> anyhow::Result<Price> {
    Price::from_decimal_dp(decimal_increment(decimals), decimals)
        .map_err(|e| anyhow::anyhow!("{e}"))
}

fn quantity_increment(decimals: u8) -> anyhow::Result<Quantity> {
    Quantity::from_decimal_dp(decimal_increment(decimals), decimals)
        .map_err(|e| anyhow::anyhow!("{e}"))
}

// `10^-decimals` as an exact decimal (e.g. 3 -> 0.001, 0 -> 1).
fn decimal_increment(decimals: u8) -> Decimal {
    Decimal::new(1, u32::from(decimals))
}

fn min_quantity(
    order_book: &LighterOrderBook,
    size_decimals: u8,
) -> anyhow::Result<Option<Quantity>> {
    quantity_from_decimal(order_book.min_base_amount, size_decimals).map(Some)
}

fn min_notional(
    order_book: &LighterOrderBook,
    currency: Currency,
) -> anyhow::Result<Option<Money>> {
    money_from_decimal(order_book.min_quote_amount, currency).map(Some)
}

fn max_notional(
    order_book: &LighterOrderBook,
    currency: Currency,
) -> anyhow::Result<Option<Money>> {
    money_from_decimal(order_book.order_quote_limit, currency).map(Some)
}

fn money_from_decimal(value: Decimal, currency: Currency) -> anyhow::Result<Money> {
    Money::from_decimal(value, currency).map_err(|e| anyhow::anyhow!("{e}"))
}

fn margin_fraction(value: u16) -> Decimal {
    Decimal::from(value) / Decimal::from(10_000)
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, str::FromStr};

    use nautilus_model::{
        data::{BarSpecification, BarType},
        enums::{AggregationSource, BarAggregation, PriceType},
        identifiers::{InstrumentId, Symbol, Venue},
        instruments::CryptoPerpetual,
        types::{Money, Price, Quantity, currency::Currency},
    };
    use rstest::rstest;
    use rust_decimal::Decimal;
    use ustr::Ustr;

    use super::*;
    use crate::{
        common::enums::{LighterMarketStatus, LighterPositionMarginMode, LighterTradeType},
        http::models::{
            LighterCandles, LighterFunding, LighterFundingDirection, LighterMarketConfig,
            LighterOrderBookDetails, LighterSimpleOrder,
        },
    };

    const HTTP_CANDLES: &str = include_str!("../../test_data/http_candles.json");
    const HTTP_ORDER_BOOK_DETAILS_WIDENED_IDS: &str =
        include_str!("../../test_data/http_order_book_details_widened_ids.json");

    fn create_test_instrument() -> InstrumentAny {
        let instrument_id = InstrumentId::new(Symbol::new("ETH-PERP"), Venue::new("LIGHTER"));

        InstrumentAny::CryptoPerpetual(
            CryptoPerpetual::builder()
                .instrument_id(instrument_id)
                .raw_symbol(Symbol::new("ETH-PERP"))
                .base_currency(Currency::from("ETH"))
                .quote_currency(Currency::from("USDC"))
                .settlement_currency(Currency::from("USDC"))
                .is_inverse(false)
                .price_precision(2)
                .size_precision(4)
                .price_increment(Price::from("0.01"))
                .size_increment(Quantity::from("0.0001"))
                .ts_event(UnixNanos::default())
                .ts_init(UnixNanos::default())
                .build()
                .unwrap(),
        )
    }

    fn stub_trade(is_maker_ask: bool) -> LighterTrade {
        LighterTrade {
            trade_id: 19_209_006_902,
            trade_id_str: Some("19209006902".to_string()),
            tx_hash: "000000128b1ee814".to_string(),
            trade_type: LighterTradeType::Trade,
            market_id: 0,
            market_kind: None,
            market_symbol: None,
            size: Decimal::from_str("0.1336").unwrap(),
            price: Decimal::from_str("2352.73").unwrap(),
            usd_amount: Decimal::from_str("314.343").unwrap(),
            ask_id: 281_476_929_510_102,
            ask_id_str: Some("281476929510102".to_string()),
            ask_order_version: None,
            bid_id: 562_947_905_631_053,
            bid_id_str: Some("562947905631053".to_string()),
            bid_order_version: None,
            ask_client_id: 0,
            ask_client_id_str: Some("0".to_string()),
            bid_client_id: 7_001_011_966,
            bid_client_id_str: Some("7001011966".to_string()),
            ask_account_id: 91249,
            bid_account_id: 281_474_976_618_239,
            is_maker_ask,
            block_height: 227_535_535,
            timestamp: 1_777_941_384_181,
            taker_fee: Some(238),
            integrator_taker_fee: None,
            integrator_taker_fee_collector_index: None,
            taker_position_size_before: Some(Decimal::from_str("-31.5754").unwrap()),
            taker_entry_quote_before: Some(Decimal::from_str("72515.683629").unwrap()),
            taker_initial_margin_fraction_before: Some(200),
            taker_position_sign_changed: None,
            taker_allocated_margin_usdc_before: None,
            taker_allocated_margin_usdc_after: None,
            maker_fee: Some(34),
            integrator_maker_fee: None,
            integrator_maker_fee_collector_index: None,
            maker_position_size_before: Some(Decimal::from_str("-1.4442").unwrap()),
            maker_entry_quote_before: Some(Decimal::from_str("3399.343032").unwrap()),
            maker_initial_margin_fraction_before: Some(500),
            maker_position_sign_changed: None,
            maker_allocated_margin_usdc_before: None,
            maker_allocated_margin_usdc_after: None,
            transaction_time: 1_777_941_384_181_586,
            ask_account_pnl: None,
            bid_account_pnl: None,
        }
    }

    fn stub_order_book(
        symbol: &str,
        market_id: i64,
        market_type: LighterProductType,
    ) -> LighterOrderBook {
        LighterOrderBook {
            symbol: Ustr::from(symbol),
            market_id,
            market_type,
            base_asset_id: 0,
            quote_asset_id: 0,
            status: LighterMarketStatus::Active,
            taker_fee: Decimal::ZERO,
            maker_fee: Decimal::ZERO,
            liquidation_fee: Decimal::from_str("1.0000").unwrap(),
            min_base_amount: Decimal::from_str("0.0050").unwrap(),
            min_quote_amount: Decimal::from_str("10.000000").unwrap(),
            order_quote_limit: Decimal::from_str("281474976.710655").unwrap(),
            supported_size_decimals: 4,
            supported_price_decimals: 2,
            supported_quote_decimals: 6,
            created_at: None,
            default_price: None,
            end_timestamp: None,
            fee_collector_account_index: None,
            is_frozen: None,
            is_maker_fee_enabled: None,
            is_taker_fee_enabled: None,
            market_deployer: None,
            multiplier: None,
            open_interest: None,
            open_interest_limit: None,
            open_interest_usd: None,
            operator_account_index: None,
            outcome: None,
            settlement_cap: None,
            settlement_price: None,
            settlement_type: None,
            start_timestamp: None,
        }
    }

    fn stub_perp_detail(symbol: &str, market_id: i64) -> LighterPerpOrderBookDetail {
        LighterPerpOrderBookDetail {
            order_book: stub_order_book(symbol, market_id, LighterProductType::Perp),
            size_decimals: 4,
            price_decimals: 2,
            quote_multiplier: 1,
            default_initial_margin_fraction: 500,
            min_initial_margin_fraction: 200,
            maintenance_margin_fraction: 120,
            closeout_margin_fraction: 80,
            last_trade_price: Decimal::new(235_273, 2),
            daily_trades_count: 0,
            daily_base_token_volume: Decimal::ZERO,
            daily_quote_token_volume: Decimal::ZERO,
            daily_price_low: Decimal::ZERO,
            daily_price_high: Decimal::ZERO,
            daily_price_change: Decimal::ZERO,
            open_interest: Decimal::ZERO,
            daily_chart: BTreeMap::new(),
            market_config: LighterMarketConfig {
                market_margin_mode: LighterPositionMarginMode::Cross,
                insurance_fund_account_index: 281_474_976_710_655,
                liquidation_mode: 0,
                force_reduce_only: false,
                trading_hours: String::new(),
                funding_fee_discounts_enabled: Some(false),
                hidden: false,
                rfq_enabled: true,
            },
            strategy_index: 2,
            base_interest_rate: None,
            funding_clamp_big: None,
            funding_clamp_small: None,
            funding_premium_multiplier: None,
            index_price: None,
            mark_price: None,
            market_flags: None,
        }
    }

    fn stub_spot_detail(symbol: &str, market_id: i64) -> LighterSpotOrderBookDetail {
        LighterSpotOrderBookDetail {
            order_book: stub_order_book(symbol, market_id, LighterProductType::Spot),
            size_decimals: 6,
            price_decimals: 6,
            last_trade_price: Decimal::ONE,
            daily_trades_count: 0,
            daily_base_token_volume: Decimal::ZERO,
            daily_quote_token_volume: Decimal::ZERO,
            daily_price_low: Decimal::ZERO,
            daily_price_high: Decimal::ZERO,
            daily_price_change: Decimal::ZERO,
            daily_chart: BTreeMap::new(),
        }
    }

    #[rstest]
    fn test_parse_trade_tick_maps_aggressor_from_maker_side() {
        let instrument = create_test_instrument();
        let ts_init = UnixNanos::from(1);

        let seller = parse_trade_tick(&stub_trade(false), &instrument, ts_init).unwrap();
        let buyer = parse_trade_tick(&stub_trade(true), &instrument, ts_init).unwrap();

        assert_eq!(seller.aggressor_side, AggressorSide::Sell);
        assert_eq!(buyer.aggressor_side, AggressorSide::Buy);
        assert_eq!(seller.price, Price::from("2352.73"));
        assert_eq!(seller.size, Quantity::from("0.1336"));
        assert_eq!(seller.trade_id.to_string(), "19209006902");
        assert_eq!(seller.ts_event, UnixNanos::from(1_777_941_384_181_000_000),);
    }

    #[rstest]
    fn test_parse_trade_tick_uses_numeric_trade_id_when_string_missing() {
        let instrument = create_test_instrument();
        let mut trade = stub_trade(false);
        trade.trade_id_str = None;

        let tick = parse_trade_tick(&trade, &instrument, UnixNanos::from(1)).unwrap();

        assert_eq!(tick.trade_id.to_string(), "19209006902");
    }

    #[rstest]
    fn test_parse_trade_tick_rejects_negative_timestamp() {
        let instrument = create_test_instrument();
        let mut trade = stub_trade(false);
        trade.timestamp = -1;

        let err = parse_trade_tick(&trade, &instrument, UnixNanos::from(1)).unwrap_err();

        assert!(err.to_string().contains("negative Lighter trade timestamp"));
    }

    #[rstest]
    fn test_parse_trade_tick_propagates_invalid_price() {
        // With the Decimal model field invalid wire data is rejected at JSON
        // deserialize time, before parse_trade_tick ever runs. This guards
        // that a malformed `price` in the venue payload surfaces a parse error
        // rather than silently constructing a zero-priced tick.
        let payload = serde_json::json!({
            "trade_id": 1,
            "tx_hash": "deadbeef",
            "type": "trade",
            "market_id": 0,
            "size": "1.0",
            "price": "not-a-price",
            "usd_amount": "0",
            "ask_id": 0,
            "bid_id": 0,
            "ask_client_id": 0,
            "bid_client_id": 0,
            "ask_account_id": 0,
            "bid_account_id": 0,
            "is_maker_ask": false,
            "block_height": 0,
            "timestamp": 1,
            "transaction_time": 1,
        });

        let err = serde_json::from_value::<LighterTrade>(payload).unwrap_err();
        assert!(err.to_string().to_lowercase().contains("decimal"));
    }

    #[rstest]
    fn test_parse_funding_rate_update_maps_direction_to_signed_rate() {
        let instrument = create_test_instrument();
        let ts_init = UnixNanos::from(1);

        let long_pays = LighterFunding {
            timestamp: 1_778_702_400,
            value: Decimal::ZERO,
            rate: Decimal::new(12, 4),
            direction: LighterFundingDirection::Long,
        };

        let short_pays = LighterFunding {
            direction: LighterFundingDirection::Short,
            ..long_pays
        };

        let positive =
            parse_funding_rate_update(&long_pays, instrument.id(), Some(60), ts_init).unwrap();
        let negative =
            parse_funding_rate_update(&short_pays, instrument.id(), Some(60), ts_init).unwrap();

        assert_eq!(positive.instrument_id, instrument.id());
        assert_eq!(positive.rate, Decimal::new(12, 6));
        assert_eq!(positive.interval, Some(60));
        assert_eq!(
            positive.ts_event,
            UnixNanos::from(1_778_702_400_000_000_000)
        );
        assert_eq!(negative.rate, Decimal::new(-12, 6));
    }

    #[rstest]
    fn test_parse_funding_rate_update_rejects_negative_timestamp() {
        let instrument = create_test_instrument();

        let funding = LighterFunding {
            timestamp: -1,
            value: Decimal::ZERO,
            rate: Decimal::new(12, 4),
            direction: LighterFundingDirection::Long,
        };

        let err = parse_funding_rate_update(&funding, instrument.id(), None, UnixNanos::from(1))
            .unwrap_err();

        assert!(
            err.to_string()
                .contains("negative Lighter funding timestamp")
        );
    }

    fn test_bar_type(instrument_id: InstrumentId) -> BarType {
        BarType::new(
            instrument_id,
            BarSpecification::new(1, BarAggregation::Minute, PriceType::Last),
            AggregationSource::External,
        )
    }

    #[rstest]
    fn test_parse_candle_bar_loads_fixture() {
        let instrument = create_test_instrument();
        let bar_type = test_bar_type(instrument.id());
        let candles: LighterCandles = serde_json::from_str(HTTP_CANDLES).unwrap();
        let candle = &candles.candles[0];

        let bar = parse_candle_bar(candle, bar_type, &instrument, UnixNanos::from(42)).unwrap();

        assert_eq!(bar.bar_type, bar_type);
        assert_eq!(bar.open, Price::from("2361.11"));
        assert_eq!(bar.high, Price::from("2362.22"));
        assert_eq!(bar.low, Price::from("2360.00"));
        assert_eq!(bar.close, Price::from("2361.31"));
        assert_eq!(bar.volume, Quantity::from("1.2345"));
        assert_eq!(bar.ts_event, UnixNanos::from(1_700_000_000_000_000_000));
        assert_eq!(bar.ts_init, UnixNanos::from(42));
    }

    #[rstest]
    fn test_parse_candle_bar_rejects_negative_timestamp() {
        let instrument = create_test_instrument();
        let bar_type = test_bar_type(instrument.id());
        let candles: LighterCandles = serde_json::from_str(HTTP_CANDLES).unwrap();
        let mut candle = candles.candles[0].clone();
        candle.timestamp = -1;

        let err = parse_candle_bar(&candle, bar_type, &instrument, UnixNanos::from(1)).unwrap_err();

        assert!(
            err.to_string()
                .contains("negative Lighter candle timestamp")
        );
    }

    #[rstest]
    #[case("open", Decimal::ZERO)]
    #[case("open", Decimal::NEGATIVE_ONE)]
    #[case("high", Decimal::ZERO)]
    #[case("high", Decimal::NEGATIVE_ONE)]
    #[case("low", Decimal::ZERO)]
    #[case("low", Decimal::NEGATIVE_ONE)]
    #[case("close", Decimal::ZERO)]
    #[case("close", Decimal::NEGATIVE_ONE)]
    fn test_parse_candle_bar_rejects_non_positive_ohlc(
        #[case] field: &str,
        #[case] value: Decimal,
    ) {
        let instrument = create_test_instrument();
        let bar_type = test_bar_type(instrument.id());
        let candles: LighterCandles = serde_json::from_str(HTTP_CANDLES).unwrap();
        let mut candle = candles.candles[0].clone();
        match field {
            "open" => candle.open = value,
            "high" => candle.high = value,
            "low" => candle.low = value,
            "close" => candle.close = value,
            _ => unreachable!(),
        }

        let error =
            parse_candle_bar(&candle, bar_type, &instrument, UnixNanos::from(1)).unwrap_err();

        assert!(
            error
                .to_string()
                .contains(&format!("non-positive candle {field}")),
        );
    }

    // The previous string-roundtrip implementation rejected negative volume
    // implicitly via `parse_quantity`'s decimal sign check. The current
    // direct-Decimal implementation enforces the same constraint with an
    // explicit `is_sign_positive` ensure-clause; without this test a future
    // refactor could drop the guard silently and produce a malformed bar.
    #[rstest]
    fn test_parse_candle_bar_rejects_negative_volume() {
        let instrument = create_test_instrument();
        let bar_type = test_bar_type(instrument.id());
        let candles: LighterCandles = serde_json::from_str(HTTP_CANDLES).unwrap();
        let mut candle = candles.candles[0].clone();
        candle.volume_base = Decimal::new(-1, 0);

        let err = parse_candle_bar(&candle, bar_type, &instrument, UnixNanos::from(1)).unwrap_err();

        assert!(
            err.to_string().contains("negative candle volume"),
            "expected negative-volume error, was: {err}",
        );
    }

    #[rstest]
    fn test_parse_order_book_snapshot_includes_clear_and_last_flag() {
        let instrument = create_test_instrument();

        let snapshot = LighterOrderBookOrders {
            code: 200,
            message: None,
            total_asks: 1,
            asks: vec![LighterSimpleOrder {
                order_index: 281_476_929_510_110,
                order_id: "281476929510110".to_string(),
                owner_account_index: 712_440,
                initial_base_amount: Decimal::from_str("0.0050").unwrap(),
                remaining_base_amount: Decimal::from_str("0.0050").unwrap(),
                price: Decimal::from_str("2352.74").unwrap(),
                order_expiry: 1_780_360_584_479,
                transaction_time: 0,
            }],
            total_bids: 1,
            bids: vec![LighterSimpleOrder {
                order_index: 562_947_905_631_047,
                order_id: "562947905631047".to_string(),
                owner_account_index: 281_474_976_619_400,
                initial_base_amount: Decimal::from_str("0.2125").unwrap(),
                remaining_base_amount: Decimal::from_str("0.2125").unwrap(),
                price: Decimal::from_str("2352.71").unwrap(),
                order_expiry: 1_780_360_585_134,
                transaction_time: 0,
            }],
        };

        let ts_event = UnixNanos::from(10);
        let ts_init = UnixNanos::from(20);

        let deltas = parse_order_book_snapshot(
            &snapshot,
            instrument.id(),
            instrument.price_precision(),
            instrument.size_precision(),
            ts_event,
            ts_init,
        )
        .unwrap();

        assert_eq!(deltas.deltas.len(), 3);
        assert_eq!(deltas.deltas[0].action, BookAction::Clear);
        assert_eq!(deltas.deltas[1].order.side, OrderSide::Buy.into());
        assert_eq!(deltas.deltas[1].order.price, Price::from("2352.71"));
        assert_eq!(deltas.deltas[1].order.size, Quantity::from("0.2125"));
        assert_eq!(deltas.deltas[2].order.side, OrderSide::Sell.into());
        assert_eq!(deltas.deltas[2].order.price, Price::from("2352.74"));
        assert_eq!(deltas.deltas[2].order.size, Quantity::from("0.0050"));
        assert_eq!(deltas.deltas[0].sequence, 0);
        assert_eq!(deltas.deltas[1].sequence, 1);
        assert_eq!(deltas.deltas[2].sequence, 2);
        assert_eq!(deltas.sequence, 2);
        assert_eq!(
            deltas.deltas[2].flags & RecordFlag::F_LAST as u8,
            RecordFlag::F_LAST as u8
        );
    }

    #[rstest]
    fn test_parse_order_book_snapshot_marks_empty_clear_as_last() {
        let instrument = create_test_instrument();

        let snapshot = LighterOrderBookOrders {
            code: 200,
            message: None,
            total_asks: 0,
            asks: vec![],
            total_bids: 0,
            bids: vec![],
        };

        let deltas = parse_order_book_snapshot(
            &snapshot,
            instrument.id(),
            instrument.price_precision(),
            instrument.size_precision(),
            UnixNanos::from(10),
            UnixNanos::from(20),
        )
        .unwrap();

        assert_eq!(deltas.deltas.len(), 1);
        assert_eq!(deltas.deltas[0].action, BookAction::Clear);
        assert_eq!(
            deltas.deltas[0].flags & RecordFlag::F_LAST as u8,
            RecordFlag::F_LAST as u8,
        );
    }

    #[rstest]
    fn test_parse_order_book_snapshot_rejects_negative_order_index() {
        let instrument = create_test_instrument();

        let snapshot = LighterOrderBookOrders {
            code: 200,
            message: None,
            total_asks: 0,
            asks: vec![],
            total_bids: 1,
            bids: vec![LighterSimpleOrder {
                order_index: -1,
                order_id: "-1".to_string(),
                owner_account_index: 281_474_976_619_400,
                initial_base_amount: Decimal::from_str("0.2125").unwrap(),
                remaining_base_amount: Decimal::from_str("0.2125").unwrap(),
                price: Decimal::from_str("2352.71").unwrap(),
                order_expiry: 1_780_360_585_134,
                transaction_time: 0,
            }],
        };

        let err = parse_order_book_snapshot(
            &snapshot,
            instrument.id(),
            instrument.price_precision(),
            instrument.size_precision(),
            UnixNanos::from(10),
            UnixNanos::from(20),
        )
        .unwrap_err();

        assert!(err.to_string().contains("negative Lighter bid order index"));
    }

    #[rstest]
    fn test_parse_order_book_snapshot_rejects_zero_size_level() {
        let instrument = create_test_instrument();

        let snapshot = LighterOrderBookOrders {
            code: 200,
            message: None,
            total_asks: 0,
            asks: vec![],
            total_bids: 1,
            bids: vec![LighterSimpleOrder {
                order_index: 562_947_905_631_047,
                order_id: "562947905631047".to_string(),
                owner_account_index: 281_474_976_619_400,
                initial_base_amount: Decimal::from_str("0.2125").unwrap(),
                remaining_base_amount: Decimal::ZERO,
                price: Decimal::from_str("2352.71").unwrap(),
                order_expiry: 1_780_360_585_134,
                transaction_time: 0,
            }],
        };

        let err = parse_order_book_snapshot(
            &snapshot,
            instrument.id(),
            instrument.price_precision(),
            instrument.size_precision(),
            UnixNanos::from(10),
            UnixNanos::from(20),
        )
        .unwrap_err();

        assert!(
            err.to_string()
                .contains("failed to construct Lighter bid snapshot delta")
        );
    }

    fn stub_simple_order(price: &str, remaining_base_amount: &str) -> LighterSimpleOrder {
        let amount = Decimal::from_str(remaining_base_amount).unwrap();
        let price = Decimal::from_str(price).unwrap();

        LighterSimpleOrder {
            order_index: 0,
            order_id: "0".to_string(),
            owner_account_index: 0,
            initial_base_amount: amount,
            remaining_base_amount: amount,
            price,
            order_expiry: 0,
            transaction_time: 0,
        }
    }

    #[rstest]
    fn test_parse_l2_order_book_snapshot_two_sided_aggregates_per_price() {
        let instrument = create_test_instrument();

        let snapshot = LighterOrderBookOrders {
            code: 200,
            message: None,
            total_asks: 3,
            asks: vec![
                stub_simple_order("2352.74", "0.0050"),
                stub_simple_order("2353.00", "1.0000"),
                stub_simple_order("2354.00", "2.0000"),
            ],
            total_bids: 2,
            // Two orders at the same bid price must aggregate into one level.
            bids: vec![
                stub_simple_order("2000.00", "0.0100"),
                stub_simple_order("2000.00", "0.0200"),
            ],
        };

        let book = parse_l2_order_book_snapshot(
            &snapshot,
            instrument.id(),
            instrument.price_precision(),
            instrument.size_precision(),
        );

        assert_eq!(book.book_type, BookType::L2_MBP);
        assert_eq!(book.instrument_id, instrument.id());
        assert_eq!(book.best_bid_price(), Some(Price::from("2000.00")));
        assert_eq!(book.best_bid_size(), Some(Quantity::from("0.0300")));
        assert_eq!(book.best_ask_price(), Some(Price::from("2352.74")));
        assert_eq!(book.best_ask_size(), Some(Quantity::from("0.0050")));
        // Snapshot must not stamp a wall-clock ts_event so the first WS delta
        // can install a real venue timestamp without tripping the model's
        // out-of-order guard.
        assert_eq!(book.ts_last, UnixNanos::default());
    }

    #[rstest]
    fn test_parse_l2_order_book_snapshot_one_sided_only_populates_asks() {
        let instrument = create_test_instrument();

        let snapshot = LighterOrderBookOrders {
            code: 200,
            message: None,
            total_asks: 1,
            asks: vec![stub_simple_order("2352.74", "0.0050")],
            total_bids: 0,
            bids: vec![],
        };

        let book = parse_l2_order_book_snapshot(
            &snapshot,
            instrument.id(),
            instrument.price_precision(),
            instrument.size_precision(),
        );

        assert_eq!(book.best_bid_price(), None);
        assert_eq!(book.best_ask_price(), Some(Price::from("2352.74")));
        assert_eq!(book.best_ask_size(), Some(Quantity::from("0.0050")));
    }

    #[rstest]
    fn test_parse_l2_order_book_snapshot_empty_book_yields_empty_book() {
        let instrument = create_test_instrument();

        let snapshot = LighterOrderBookOrders {
            code: 200,
            message: None,
            total_asks: 0,
            asks: vec![],
            total_bids: 0,
            bids: vec![],
        };

        let book = parse_l2_order_book_snapshot(
            &snapshot,
            instrument.id(),
            instrument.price_precision(),
            instrument.size_precision(),
        );

        assert_eq!(book.best_bid_price(), None);
        assert_eq!(book.best_ask_price(), None);
        assert_eq!(book.ts_last, UnixNanos::default());
    }

    #[rstest]
    #[case::zero_size("0")]
    #[case::negative_size("-1.0")]
    fn test_parse_l2_order_book_snapshot_skips_unusable_orders(#[case] remaining: &str) {
        // The L2 snapshot aggregator drops orders whose size is zero or
        // negative (still constructable as `Decimal`) and keeps the remaining
        // valid orders; contrast with `parse_order_book_snapshot` (the deltas
        // variant) which errs. Non-numeric wire values are now rejected at
        // JSON deserialize time, so the whole `LighterOrderBookOrders`
        // payload errors before the aggregator runs. The Decimal model field
        // chose typed correctness over per-order resilience to garbage from
        // the venue.
        let instrument = create_test_instrument();

        let snapshot = LighterOrderBookOrders {
            code: 200,
            message: None,
            total_asks: 1,
            asks: vec![stub_simple_order("2400.00", "1.0000")],
            total_bids: 2,
            bids: vec![
                stub_simple_order("2000.00", remaining),
                stub_simple_order("1999.50", "0.5000"),
            ],
        };

        let book = parse_l2_order_book_snapshot(
            &snapshot,
            instrument.id(),
            instrument.price_precision(),
            instrument.size_precision(),
        );

        // Bad bid is dropped; the second valid bid still seeds the bid side.
        assert_eq!(book.best_bid_price(), Some(Price::from("1999.50")));
        assert_eq!(book.best_ask_price(), Some(Price::from("2400.00")));
    }

    #[rstest]
    fn test_parse_l2_order_book_snapshot_loads_fixture() {
        // End-to-end against the venue fixture: 1 bid + 1 ask, cross-checks
        // that the two-sided shape exercised by the rest of the test suite
        // round-trips through the L2 snapshot parser.
        const HTTP_ORDER_BOOK_ORDERS: &str =
            include_str!("../../test_data/http_order_book_orders.json");

        let instrument = create_test_instrument();
        let snapshot: LighterOrderBookOrders =
            serde_json::from_str(HTTP_ORDER_BOOK_ORDERS).expect("fixture deserializes");

        let book = parse_l2_order_book_snapshot(
            &snapshot,
            instrument.id(),
            instrument.price_precision(),
            instrument.size_precision(),
        );

        assert_eq!(book.best_bid_price(), Some(Price::from("2361.17")));
        assert_eq!(book.best_bid_size(), Some(Quantity::from("3.4125")));
        assert_eq!(book.best_ask_price(), Some(Price::from("2361.32")));
        assert_eq!(book.best_ask_size(), Some(Quantity::from("0.0317")));
    }

    #[rstest]
    fn test_register_order_books_populates_market_registry() {
        let registry = MarketRegistry::new();
        let order_books = vec![stub_order_book("ETH", 0, LighterProductType::Perp)];

        register_order_books(&registry, &order_books);

        assert_eq!(registry.market_index(&instrument_id("ETH-PERP")), Some(0));
    }

    #[rstest]
    fn test_register_perp_order_book_details_populates_market_registry() {
        let registry = MarketRegistry::new();
        let details = vec![LighterPerpOrderBookDetail {
            order_book: stub_order_book("ETH", 0, LighterProductType::Perp),
            size_decimals: 4,
            price_decimals: 2,
            quote_multiplier: 1,
            default_initial_margin_fraction: 500,
            min_initial_margin_fraction: 200,
            maintenance_margin_fraction: 120,
            closeout_margin_fraction: 80,
            last_trade_price: Decimal::new(235_273, 2),
            daily_trades_count: 0,
            daily_base_token_volume: Decimal::ZERO,
            daily_quote_token_volume: Decimal::ZERO,
            daily_price_low: Decimal::ZERO,
            daily_price_high: Decimal::ZERO,
            daily_price_change: Decimal::ZERO,
            open_interest: Decimal::ZERO,
            daily_chart: BTreeMap::new(),
            market_config: LighterMarketConfig {
                market_margin_mode: LighterPositionMarginMode::Cross,
                insurance_fund_account_index: 281_474_976_710_655,
                liquidation_mode: 0,
                force_reduce_only: false,
                trading_hours: String::new(),
                funding_fee_discounts_enabled: Some(false),
                hidden: false,
                rfq_enabled: true,
            },
            strategy_index: 2,
            base_interest_rate: None,
            funding_clamp_big: None,
            funding_clamp_small: None,
            funding_premium_multiplier: None,
            index_price: None,
            mark_price: None,
            market_flags: None,
        }];

        register_perp_order_book_details(&registry, &details);

        assert_eq!(registry.market_index(&instrument_id("ETH-PERP")), Some(0));
    }

    #[rstest]
    fn test_parse_order_book_details_instruments_rejects_invalid_min_quantity() {
        // A negative `min_base_amount` is unreachable from the wire (the venue
        // never sends one) but the parser must still reject it rather than
        // panic inside `Quantity::from_decimal_dp`.
        let registry = MarketRegistry::new();
        let mut order_book = stub_order_book("ETH", 0, LighterProductType::Perp);
        order_book.min_base_amount = Decimal::from_str("-0.0050").unwrap();
        let details = vec![LighterPerpOrderBookDetail {
            order_book,
            size_decimals: 4,
            price_decimals: 2,
            quote_multiplier: 1,
            default_initial_margin_fraction: 500,
            min_initial_margin_fraction: 200,
            maintenance_margin_fraction: 120,
            closeout_margin_fraction: 80,
            last_trade_price: Decimal::new(235_273, 2),
            daily_trades_count: 0,
            daily_base_token_volume: Decimal::ZERO,
            daily_quote_token_volume: Decimal::ZERO,
            daily_price_low: Decimal::ZERO,
            daily_price_high: Decimal::ZERO,
            daily_price_change: Decimal::ZERO,
            open_interest: Decimal::ZERO,
            daily_chart: BTreeMap::new(),
            market_config: LighterMarketConfig {
                market_margin_mode: LighterPositionMarginMode::Cross,
                insurance_fund_account_index: 281_474_976_710_655,
                liquidation_mode: 0,
                force_reduce_only: false,
                trading_hours: String::new(),
                funding_fee_discounts_enabled: Some(false),
                hidden: false,
                rfq_enabled: true,
            },
            strategy_index: 2,
            base_interest_rate: None,
            funding_clamp_big: None,
            funding_clamp_small: None,
            funding_premium_multiplier: None,
            index_price: None,
            mark_price: None,
            market_flags: None,
        }];

        let err =
            parse_order_book_details_instruments(&registry, &details, &[], UnixNanos::from(1))
                .unwrap_err();

        assert!(err.to_string().contains("negative quantity"));
        assert!(registry.is_empty());
    }

    #[rstest]
    #[case::active_first(false)]
    #[case::inactive_first(true)]
    fn test_instrument_details_prefer_active_market(#[case] reverse: bool) {
        let registry = MarketRegistry::new();
        let mut active = stub_perp_detail("ASELS", 10_635);
        active.order_book.status = LighterMarketStatus::Active;
        let mut inactive = stub_perp_detail("ASELS", 8_286);
        inactive.order_book.status = LighterMarketStatus::Inactive;
        let mut details = [active, inactive];
        if reverse {
            details.reverse();
        }

        let instruments = parse_order_book_details_instruments_with_status(
            &registry,
            &details,
            &[],
            UnixNanos::from(1),
        )
        .unwrap();

        let id = instrument_id("ASELS-PERP");

        let [(instrument, status)] = instruments.as_slice() else {
            panic!("expected a single definition for {id}");
        };

        assert_eq!(instrument.id(), id);
        assert_eq!(*status, LighterMarketStatus::Active);
        assert_eq!(
            instrument.info().unwrap().get_i64(MARKET_ID_INFO_KEY),
            Some(10_635)
        );
        assert_eq!(registry.market_index(&id), Some(10_635));
        assert_eq!(registry.instrument_id(8_286), None);
    }

    #[rstest]
    fn test_parse_order_book_details_instruments_skips_invalid_row_without_registry_pollution() {
        let registry = MarketRegistry::new();
        let mut invalid = stub_perp_detail("ETH", 0);
        invalid.order_book.min_base_amount = Decimal::NEGATIVE_ONE;
        let valid = stub_perp_detail("BTC", 1);

        let instruments = parse_order_book_details_instruments(
            &registry,
            &[invalid, valid],
            &[],
            UnixNanos::from(1),
        )
        .unwrap();

        assert_eq!(instruments.len(), 1);
        assert_eq!(instruments[0].id(), instrument_id("BTC-PERP"));
        assert_eq!(registry.market_index(&instrument_id("BTC-PERP")), Some(1));
        assert_eq!(registry.market_index(&instrument_id("ETH-PERP")), None);
    }

    #[rstest]
    fn test_parse_order_book_details_instruments_skips_invalid_spot_row() {
        let registry = MarketRegistry::new();
        let mut invalid = stub_spot_detail("ETH/USDC", 2048);
        invalid.order_book.min_base_amount = Decimal::NEGATIVE_ONE;
        let valid = stub_spot_detail("BTC/USDC", 2049);

        let instruments = parse_order_book_details_instruments(
            &registry,
            &[],
            &[invalid, valid],
            UnixNanos::from(1),
        )
        .unwrap();

        assert_eq!(instruments.len(), 1);
        assert_eq!(instruments[0].id(), instrument_id("BTC/USDC-SPOT"));
        assert_eq!(
            registry.market_index(&instrument_id("BTC/USDC-SPOT")),
            Some(2049),
        );
        assert_eq!(registry.market_index(&instrument_id("ETH/USDC-SPOT")), None);
    }

    #[rstest]
    fn test_parse_order_book_details_instruments_parses_spot_pair() {
        let registry = MarketRegistry::new();
        let details = vec![stub_spot_detail("ETH/USDC", 2048)];
        let instrument_id = instrument_id("ETH/USDC-SPOT");

        let instruments =
            parse_order_book_details_instruments(&registry, &[], &details, UnixNanos::from(1))
                .unwrap();

        assert_eq!(instruments.len(), 1);
        assert_eq!(registry.market_index(&instrument_id), Some(2048));

        match &instruments[0] {
            InstrumentAny::CurrencyPair(pair) => {
                assert_eq!(pair.id, instrument_id);
                assert_eq!(pair.raw_symbol.as_str(), "ETH/USDC");
                assert_eq!(pair.base_currency, Currency::from("ETH"));
                assert_eq!(pair.quote_currency, Currency::from("USDC"));
                assert_eq!(pair.price_precision, 6);
                assert_eq!(pair.size_precision, 6);
                assert_eq!(pair.price_increment, Price::from("0.000001"));
                assert_eq!(pair.size_increment, Quantity::from("0.000001"));
                assert_eq!(pair.min_quantity, Some(Quantity::from("0.005000")));
                assert_eq!(
                    pair.max_notional,
                    Some(Money::from("281474976.710655 USDC"))
                );
                assert_eq!(pair.min_notional, Some(Money::from("10.000000 USDC")));
            }
            other => panic!("expected currency pair, was {other:?}"),
        }
    }

    #[rstest]
    fn test_parse_perp_uses_registry_venue_and_settlement_currency() {
        let venue = Venue::new("LIGHTER_ROBINHOOD");
        let settlement_currency = Currency::USDG();
        let registry =
            MarketRegistry::new_with_venue_and_settlement_currency(venue, settlement_currency);

        let details = vec![stub_perp_detail("ETH", 0)];

        let instruments =
            parse_order_book_details_instruments(&registry, &details, &[], UnixNanos::from(1))
                .unwrap();

        assert_eq!(instruments.len(), 1);

        match &instruments[0] {
            InstrumentAny::CryptoPerpetual(perp) => {
                assert_eq!(perp.id.venue, venue);
                assert_eq!(perp.base_currency, Currency::from("ETH"));
                assert_eq!(perp.quote_currency, settlement_currency);
                assert_eq!(perp.settlement_currency, settlement_currency);
            }
            other => panic!("expected crypto perpetual, was {other:?}"),
        }
    }

    #[rstest]
    #[case::missing_quote_separator("ETH")]
    #[case::missing_base("/USDC")]
    #[case::missing_quote("ETH/")]
    #[case::extra_component("ETH/USDC/EXTRA")]
    fn test_parse_order_book_details_instruments_rejects_invalid_spot_pair(#[case] symbol: &str) {
        let registry = MarketRegistry::new();
        let details = vec![stub_spot_detail(symbol, 2048)];

        let error =
            parse_order_book_details_instruments(&registry, &[], &details, UnixNanos::from(1))
                .unwrap_err();

        assert!(error.to_string().contains("BASE/QUOTE"));
        assert!(registry.is_empty());
    }

    #[rstest]
    fn test_register_spot_order_book_details_populates_market_registry() {
        let registry = MarketRegistry::new();
        let details = vec![stub_spot_detail("ETH/USDC", 2048)];

        register_spot_order_book_details(&registry, &details);

        assert_eq!(
            registry.market_index(&instrument_id("ETH/USDC-SPOT")),
            Some(2048)
        );
    }

    fn instrument_id(symbol: &str) -> InstrumentId {
        InstrumentId::new(Symbol::new(symbol), Venue::new("LIGHTER"))
    }

    #[rstest]
    fn test_parse_order_book_details_instruments_routes_widened_ids_by_market_type() {
        let registry = MarketRegistry::new();
        let details: LighterOrderBookDetails =
            serde_json::from_str(HTTP_ORDER_BOOK_DETAILS_WIDENED_IDS).unwrap();

        let instruments = parse_order_book_details_instruments(
            &registry,
            &details.order_book_details,
            &details.spot_order_book_details,
            UnixNanos::from(1),
        )
        .unwrap();

        assert_eq!(instruments.len(), 4);

        let eth_perp = instrument_id("ETH-PERP");
        let future_perp = instrument_id("FUTURE-PERP");
        let eth_spot = instrument_id("ETH/USDC-SPOT");
        let future_spot = instrument_id("FUTURE/USDC-SPOT");

        assert_eq!(registry.market_index(&eth_perp), Some(4095));
        assert_eq!(registry.market_index(&future_perp), Some(40_000));
        assert_eq!(registry.market_index(&eth_spot), Some(4098));
        assert_eq!(registry.market_index(&future_spot), Some(50_000));

        let mut kinds: Vec<(&str, &str)> = instruments
            .iter()
            .map(|instrument| match instrument {
                InstrumentAny::CryptoPerpetual(perp) => (perp.id.symbol.as_str(), "perp"),
                InstrumentAny::CurrencyPair(pair) => (pair.id.symbol.as_str(), "spot"),
                other => panic!("unexpected instrument kind, was {other:?}"),
            })
            .collect();

        kinds.sort_unstable();
        assert_eq!(
            kinds,
            vec![
                ("ETH-PERP", "perp"),
                ("ETH/USDC-SPOT", "spot"),
                ("FUTURE-PERP", "perp"),
                ("FUTURE/USDC-SPOT", "spot"),
            ],
        );
    }

    #[rstest]
    #[case::binary_options(LighterProductType::BinaryOptions)]
    #[case::other(LighterProductType::Other)]
    fn test_register_order_books_skips_unsupported_market_type(
        #[case] market_type: LighterProductType,
    ) {
        let registry = MarketRegistry::new();
        let order_books = vec![
            stub_order_book("BTC-UPDOWN", 7001, market_type),
            stub_order_book("ETH", 0, LighterProductType::Perp),
        ];

        register_order_books(&registry, &order_books);

        assert_eq!(registry.len(), 1);
        assert_eq!(registry.instrument_id(7001), None);
        assert_eq!(registry.market_index(&instrument_id("ETH-PERP")), Some(0));
    }

    #[rstest]
    #[case::binary_options("binary_options")]
    #[case::unfamiliar("future_kind")]
    fn test_parse_order_book_details_instruments_skips_unsupported_market_type(
        #[case] market_type: &str,
    ) {
        let registry = MarketRegistry::new();
        let mut payload: serde_json::Value =
            serde_json::from_str(HTTP_ORDER_BOOK_DETAILS_WIDENED_IDS).unwrap();
        payload["order_book_details"][1]["market_type"] = serde_json::json!(market_type);
        payload["spot_order_book_details"][1]["market_type"] = serde_json::json!(market_type);
        let details: LighterOrderBookDetails = serde_json::from_value(payload).unwrap();

        let instruments = parse_order_book_details_instruments(
            &registry,
            &details.order_book_details,
            &details.spot_order_book_details,
            UnixNanos::from(1),
        )
        .unwrap();

        let mut ids: Vec<InstrumentId> = instruments.iter().map(InstrumentAny::id).collect();
        ids.sort_unstable();
        assert_eq!(
            ids,
            vec![instrument_id("ETH-PERP"), instrument_id("ETH/USDC-SPOT")]
        );
        assert_eq!(registry.len(), 2);
        assert_eq!(registry.instrument_id(40_000), None);
        assert_eq!(registry.instrument_id(50_000), None);
    }

    #[rstest]
    fn test_parse_order_book_details_instruments_returns_empty_for_only_unsupported_markets() {
        let registry = MarketRegistry::new();
        let mut payload: serde_json::Value =
            serde_json::from_str(HTTP_ORDER_BOOK_DETAILS_WIDENED_IDS).unwrap();

        for key in ["order_book_details", "spot_order_book_details"] {
            for detail in payload[key].as_array_mut().unwrap() {
                detail["market_type"] = serde_json::json!("binary_options");
            }
        }

        let details: LighterOrderBookDetails = serde_json::from_value(payload).unwrap();

        let instruments = parse_order_book_details_instruments(
            &registry,
            &details.order_book_details,
            &details.spot_order_book_details,
            UnixNanos::from(1),
        )
        .unwrap();

        assert!(instruments.is_empty());
        assert!(registry.is_empty());
    }

    #[rstest]
    fn test_parse_trade_tick_keeps_unfamiliar_trade_type() {
        let instrument = create_test_instrument();
        let mut trade = stub_trade(true);
        let expected = parse_trade_tick(&trade, &instrument, UnixNanos::from(1)).unwrap();
        trade.trade_type = LighterTradeType::Other;

        let tick = parse_trade_tick(&trade, &instrument, UnixNanos::from(1)).unwrap();

        assert_eq!(tick, expected);
    }

    const HTTP_BINARY_OPTION_EVENTS: &str =
        include_str!("../../test_data/http_binary_option_events.json");

    fn parse_fixture_events() -> Vec<LighterEvent> {
        let payload: crate::http::models::LighterEvents =
            serde_json::from_str(HTTP_BINARY_OPTION_EVENTS).unwrap();
        payload.events
    }

    #[rstest]
    fn test_parse_binary_option_events_maps_two_and_three_decimals_and_trading_window() {
        let registry = MarketRegistry::new();
        let events = parse_fixture_events();

        let parsed = parse_binary_option_events_instruments_with_status(
            &registry,
            &events,
            None,
            UnixNanos::from(99),
        )
        .unwrap();

        assert_eq!(parsed.len(), 3);

        let (InstrumentAny::BinaryOption(book_a), status_a) = &parsed[0] else {
            panic!("expected BinaryOption for book A");
        };

        assert_eq!(book_a.id, InstrumentId::from("EXAMPLE-A-4331-BO.LIGHTER"));
        assert_eq!(book_a.raw_symbol, Symbol::new("EXAMPLE-A"));
        assert_eq!(book_a.asset_class, AssetClass::Alternative);
        assert_eq!(book_a.currency, Currency::USDC());
        assert_eq!(book_a.event_id, Some(Ustr::from("92")));
        assert_eq!(book_a.outcome, Some(Ustr::from("YES")));
        assert_eq!(book_a.description, Some(Ustr::from("Two outcomes: A")));
        assert_eq!(book_a.price_precision, 3);
        assert_eq!(book_a.size_precision, 3);
        assert_eq!(book_a.price_increment, Price::from("0.001"));
        assert_eq!(book_a.size_increment, Quantity::from("0.001"));
        assert_eq!(book_a.min_price, Some(Price::from("0.001")));
        assert_eq!(book_a.max_price, Some(Price::from("0.999")));
        assert_eq!(book_a.min_quantity, Some(Quantity::from("0.001")));
        assert_eq!(
            book_a.min_notional,
            Some(Money::from_decimal(Decimal::ONE, Currency::USDC()).unwrap())
        );
        assert_eq!(
            book_a.max_notional,
            Some(Money::from_decimal(Decimal::from(100), Currency::USDC()).unwrap())
        );
        assert_eq!(
            book_a.activation_ns,
            UnixNanos::from(1_797_468_254_121_000_000_u64)
        );
        assert_eq!(
            book_a.expiration_ns,
            UnixNanos::from(1_797_503_400_000_000_000_u64)
        );
        assert_eq!(*status_a, LighterMarketStatus::Settled);
        let info_a = book_a.info.as_ref().unwrap();
        assert_eq!(info_a.get_i64(MARKET_ID_INFO_KEY), Some(4331));
        assert_eq!(info_a.get_i64("event_id"), Some(92));
        assert_eq!(info_a.get_str("outcome_label"), Some("A"));
        assert_eq!(info_a.get_str("settlement_type"), Some("discrete"));
        assert_eq!(info_a.get_str("full_payout"), Some("1.000"));
        assert_eq!(info_a.get_str("default_price"), Some("0.500"));
        assert_eq!(info_a.get_i64("operator_account_index"), Some(17));
        assert_eq!(info_a.get_i64("creator_account_index"), Some(11));

        // Recurrent 2-decimal Up/Down book uses trading window (start_timestamp),
        // not observation window (start_at).
        let (InstrumentAny::BinaryOption(updown), _) = &parsed[2] else {
            panic!("expected BinaryOption for Up/Down book");
        };

        assert_eq!(
            updown.id,
            InstrumentId::from("ETH-UPDOWN-15M-1797489900-17815-BO.LIGHTER")
        );
        assert_eq!(updown.raw_symbol, Symbol::new("ETH-UPDOWN-15M-1797489900"));
        assert_eq!(updown.price_precision, 2);
        assert_eq!(updown.size_precision, 4);
        assert_eq!(updown.price_increment, Price::from("0.01"));
        assert_eq!(updown.size_increment, Quantity::from("0.0001"));
        assert_eq!(updown.min_price, Some(Price::from("0.01")));
        assert_eq!(updown.max_price, Some(Price::from("0.99")));
        assert_eq!(
            updown.activation_ns,
            UnixNanos::from(1_797_482_700_000_000_000_u64)
        );
        assert_eq!(
            updown.expiration_ns,
            UnixNanos::from(1_797_490_800_000_000_000_u64)
        );
        assert_eq!(registry.market_index(&updown.id), Some(17815));
        assert_eq!(registry.instrument_id(17815), Some(updown.id));
    }

    #[rstest]
    fn test_parse_binary_option_events_filters_operator_separately_from_creator() {
        let registry = MarketRegistry::new();
        let mut events = parse_fixture_events();
        events[0].order_books[0].order_book.market_deployer = Some("verdict".to_string());
        events[0].order_books[1].order_book.market_deployer = Some("other".to_string());
        let filter = LighterBinaryOptionsConfig::builder()
            .creator_account_index(11)
            .operator_account_index(17)
            .active(None)
            .build();

        let instruments = parse_binary_option_events_instruments(
            &registry,
            &events,
            Some(&filter),
            UnixNanos::from(1),
        )
        .unwrap();

        assert_eq!(instruments.len(), 1);
        assert_eq!(
            instruments[0].id(),
            InstrumentId::from("EXAMPLE-A-4331-BO.LIGHTER")
        );
        assert_eq!(registry.instrument_id(4331), Some(instruments[0].id()));
        assert_eq!(registry.instrument_id(4332), None);
        assert_eq!(registry.instrument_id(17815), None);

        // Verify market_deployer filters books separately from event creator.
        let deployer_registry = MarketRegistry::new();
        let deployer_filter = LighterBinaryOptionsConfig::builder()
            .creator_account_index(11)
            .market_deployer("verdict".to_string())
            .active(None)
            .build();
        let deployer_instruments = parse_binary_option_events_instruments(
            &deployer_registry,
            &events,
            Some(&deployer_filter),
            UnixNanos::from(1),
        )
        .unwrap();

        assert_eq!(deployer_instruments.len(), 1);
        assert_eq!(
            deployer_instruments[0].id(),
            InstrumentId::from("EXAMPLE-A-4331-BO.LIGHTER")
        );
        assert_eq!(deployer_registry.instrument_id(4332), None);
    }

    #[rstest]
    fn test_parse_binary_option_events_joins_independent_book_rules_and_nonstandard_defaults() {
        let registry = MarketRegistry::new();
        let mut events = parse_fixture_events();
        let event = &mut events[0];
        event.metadata = serde_json::json!({
            "outcomes": [
                {
                    "market_id": 4331,
                    "label": "Cavaliers -1.5",
                    "rules": {"summary": "Cavaliers win by 2+"}
                },
                {
                    "market_id": "4332",
                    "label": "Over 227.5",
                    "rules": {"summary": "Combined score 228+"}
                }
            ],
            "rules": {"summary": "Event-level summary"}
        });
        event.order_books[0].order_book.settlement_type = Some(1); // continuous
        event.order_books[0].order_book.default_price = Some(487); // 0.487 USDC (3dp)
        event.order_books[1].order_book.start_timestamp = Some(0); // open from listing
        event.order_books[1].order_book.default_price = Some(160); // 0.160 USDC (3dp)
        events[1].order_books[0].order_book.default_price = Some(16); // 0.16 USDC (2dp)

        let instruments =
            parse_binary_option_events_instruments(&registry, &events, None, UnixNanos::from(1))
                .unwrap();

        assert_eq!(instruments.len(), 3);

        let InstrumentAny::BinaryOption(spread) = &instruments[0] else {
            panic!("expected BinaryOption");
        };

        let spread_info = spread.info.as_ref().unwrap();
        assert_eq!(
            spread.description,
            Some(Ustr::from("Two outcomes: Cavaliers -1.5"))
        );
        assert_eq!(spread_info.get_str("settlement_type"), Some("continuous"));
        assert_eq!(spread_info.get_str("default_price"), Some("0.487"));
        assert_eq!(spread_info.get_i64("default_price_ticks"), Some(487));
        assert_eq!(
            spread_info.get("rules"),
            Some(&serde_json::json!({"summary": "Cavaliers win by 2+"}))
        );

        let InstrumentAny::BinaryOption(total) = &instruments[1] else {
            panic!("expected BinaryOption");
        };

        let total_info = total.info.as_ref().unwrap();
        assert_eq!(
            total.description,
            Some(Ustr::from("Two outcomes: Over 227.5"))
        );
        assert_eq!(total.activation_ns, UnixNanos::from(0));
        assert_eq!(total_info.get_str("default_price"), Some("0.160"));
        assert_eq!(
            total_info.get("rules"),
            Some(&serde_json::json!({"summary": "Combined score 228+"}))
        );

        let InstrumentAny::BinaryOption(two_dp) = &instruments[2] else {
            panic!("expected BinaryOption");
        };

        let two_dp_info = two_dp.info.as_ref().unwrap();
        assert_eq!(two_dp.price_precision, 2);
        assert_eq!(two_dp_info.get_str("default_price"), Some("0.16"));
        assert_eq!(two_dp_info.get_i64("default_price_ticks"), Some(16));
    }

    #[rstest]
    #[case::cap_above_one_usdc((Some(2000), Some(0), Some(500)), 3, (3, 3), (3, 3), Some(1_000), (1, 100))]
    #[case::cap_below_one_usdc((Some(100), Some(0), Some(50)), 3, (3, 3), (3, 3), Some(1_000), (1, 100))]
    #[case::missing_cap((None, Some(0), Some(500)), 3, (3, 3), (3, 3), Some(1_000), (1, 100))]
    #[case::unsupported_settlement_type((Some(1000), Some(2), Some(500)), 3, (3, 3), (3, 3), Some(1_000), (1, 100))]
    #[case::default_above_cap((Some(1000), Some(0), Some(1001)), 3, (3, 3), (3, 3), Some(1_000), (1, 100))]
    #[case::non_usdc_asset((Some(1000), Some(0), Some(500)), 4, (3, 3), (3, 3), Some(1_000), (1, 100))]
    #[case::mismatched_price_decimals((Some(1000), Some(0), Some(500)), 3, (3, 2), (3, 3), Some(1_000), (1, 100))]
    #[case::price_decimals_overflow_scale((Some(1000), Some(0), Some(500)), 3, (29, 29), (3, 3), Some(1_000), (1, 100))]
    #[case::size_decimals_overflow_scale((Some(1000), Some(0), Some(500)), 3, (3, 3), (29, 29), Some(1_000), (1, 100))]
    #[case::inverted_trading_window((Some(1000), Some(0), Some(500)), 3, (3, 3), (3, 3), Some(1_797_503_400_000), (1, 100))]
    #[case::negative_min_notional((Some(1000), Some(0), Some(500)), 3, (3, 3), (3, 3), Some(1_000), (-1, 100))]
    #[case::negative_max_notional((Some(1000), Some(0), Some(500)), 3, (3, 3), (3, 3), Some(1_000), (1, -10))]
    #[case::inverted_notional_bounds((Some(1000), Some(0), Some(500)), 3, (3, 3), (3, 3), Some(1_000), (200, 100))]
    fn test_parse_binary_option_events_rejects_ineligible_books_without_registry_pollution(
        #[case] settlement: (Option<i32>, Option<i32>, Option<i32>),
        #[case] quote_asset_id: i16,
        #[case] price_dp: (u8, u8),
        #[case] size_dp: (u8, u8),
        #[case] start_timestamp: Option<i64>,
        #[case] notional_bounds: (i64, i64),
    ) {
        let registry = MarketRegistry::new();
        let mut events = parse_fixture_events();
        events[0].order_books[0].price_decimals = price_dp.0;
        events[0].order_books[0].size_decimals = size_dp.0;
        let bad = &mut events[0].order_books[0].order_book;
        bad.settlement_cap = settlement.0;
        bad.settlement_type = settlement.1;
        bad.default_price = settlement.2;
        bad.quote_asset_id = quote_asset_id;
        bad.supported_price_decimals = price_dp.1;
        bad.supported_size_decimals = size_dp.1;
        bad.start_timestamp = start_timestamp;
        bad.min_quote_amount = Decimal::from(notional_bounds.0);
        bad.order_quote_limit = Decimal::from(notional_bounds.1);

        let instruments = parse_binary_option_events_instruments(
            &registry,
            &events[..1],
            None,
            UnixNanos::from(1),
        )
        .unwrap();

        assert_eq!(instruments.len(), 1);
        assert_eq!(
            instruments[0].id(),
            InstrumentId::from("EXAMPLE-B-4332-BO.LIGHTER")
        );
        assert_eq!(registry.instrument_id(4331), None);
        assert_eq!(registry.instrument_id(4332), Some(instruments[0].id()));
    }

    #[rstest]
    fn test_parse_trade_tick_rejects_market_settlement() {
        let instrument = create_test_instrument();
        let mut settlement = stub_trade(true);
        settlement.trade_type = LighterTradeType::MarketSettlement;

        let err = parse_trade_tick(&settlement, &instrument, UnixNanos::from(1)).unwrap_err();
        assert!(
            err.to_string().contains("market-settlement"),
            "expected market-settlement error, was: {err}",
        );
    }

    #[rstest]
    fn test_parse_binary_option_events_with_lifecycle_captures_settlement_and_freeze() {
        let registry = MarketRegistry::new();
        let mut events = parse_fixture_events();
        let book = &mut events[0].order_books[0];
        book.order_book.is_frozen = Some(true);
        book.order_book.status = LighterMarketStatus::Settled;
        book.order_book.settlement_price = Some(393);
        book.order_book.outcome = Some(0);

        let parsed = parse_binary_option_events_with_lifecycle(
            &registry,
            &events[..1],
            None,
            UnixNanos::from(1),
        )
        .unwrap();

        let (instrument, lifecycle) = &parsed[0];
        assert_eq!(lifecycle.market_id, 4331);
        assert_eq!(lifecycle.status, LighterMarketStatus::Settled);
        assert!(lifecycle.is_frozen);
        assert_eq!(lifecycle.settlement_cap, 1_000);
        assert_eq!(lifecycle.price_decimals, 3);
        assert_eq!(lifecycle.settlement_price_ticks, Some(393));

        let info = instrument.info().expect("binary option info");
        assert_eq!(info.get_i64("outcome"), Some(0));
        assert_eq!(info.get_i64("settlement_price_ticks"), Some(393));
        assert_eq!(info.get_str("settlement_price"), Some("0.393"));
    }

    #[rstest]
    #[case(LighterMarketStatus::Active)]
    #[case(LighterMarketStatus::WaitingForSettlement)]
    #[case(LighterMarketStatus::InSettlement)]
    fn test_parse_binary_option_events_omits_provisional_settlement_terms_from_info(
        #[case] status: LighterMarketStatus,
    ) {
        let registry = MarketRegistry::new();
        let mut events = parse_fixture_events();
        let book = &mut events[0].order_books[0];
        book.order_book.status = status;
        book.order_book.settlement_price = Some(100);
        book.order_book.outcome = Some(2);

        let parsed = parse_binary_option_events_with_lifecycle(
            &registry,
            &events[..1],
            None,
            UnixNanos::from(1),
        )
        .unwrap();

        let info = parsed[0].0.info().expect("binary option info");
        assert_eq!(info.get_i64("outcome"), None);
        assert_eq!(info.get_i64("settlement_price_ticks"), None);
        assert_eq!(info.get_str("settlement_price"), None);
    }

    #[rstest]
    fn test_parse_binary_option_events_with_lifecycle_extracts_taker_delay_ms() {
        let registry = MarketRegistry::new();
        let mut events = parse_fixture_events();
        events[0].metadata["DelayMsOptions"] = serde_json::json!({"normal": 140, "news": 2500});
        events[0].metadata["ActiveDelay"] = serde_json::json!("news");

        let parsed = parse_binary_option_events_with_lifecycle(
            &registry,
            &events[..1],
            None,
            UnixNanos::from(1),
        )
        .unwrap();

        let (instrument, lifecycle) = &parsed[0];
        assert_eq!(lifecycle.taker_delay_ms, Some(2500));
        let info = instrument.info().expect("binary option info");
        assert_eq!(info.get_u64("taker_delay_ms"), Some(2500));
    }
}
