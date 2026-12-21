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

use std::sync::Arc;

use anyhow::Context;
use jiff::Timestamp;
use nautilus_core::UnixNanos;
use nautilus_model::{
    data::{
        Bar, BarType, BookOrder, Data, FundingRateUpdate, IndexPriceUpdate, MarkPriceUpdate,
        OptionGreekValues, OptionGreeks, OrderBookDelta, OrderBookDeltas, OrderBookDepth,
        QuoteTick, TradeTick,
    },
    enums::{AggregationSource, BookAction, GreeksConvention, OrderSide, RecordFlag},
    identifiers::{InstrumentId, TradeId},
    types::{Price, Quantity},
};
use rust_decimal::Decimal;

use super::{
    message::{
        BarMsg, BookChangeMsg, BookLevel, BookSnapshotMsg, DerivativeTickerMsg, OptionSummaryMsg,
        TradeMsg, WsMessage,
    },
    types::TardisInstrumentMiniInfo,
};
use crate::{
    common::parse::{
        derive_trade_id, normalize_amount, parse_aggressor_side, parse_bar_spec, parse_book_action,
    },
    config::BookSnapshotOutput,
};

fn timestamp_to_unix_nanos(timestamp: Timestamp, field: &str) -> anyhow::Result<UnixNanos> {
    let nanos = u64::try_from(timestamp.as_nanosecond())
        .with_context(|| format!("invalid timestamp: {field} is outside the UnixNanos range"))?;
    Ok(UnixNanos::from(nanos))
}

#[must_use]
pub fn parse_tardis_ws_message(
    msg: WsMessage,
    info: &Arc<TardisInstrumentMiniInfo>,
    book_snapshot_output: &BookSnapshotOutput,
) -> Option<Data> {
    match msg {
        WsMessage::BookChange(msg) => {
            if msg.bids.is_empty() && msg.asks.is_empty() {
                let exchange = msg.exchange;
                let symbol = &msg.symbol;
                log::error!("Invalid book change for {exchange} {symbol} (empty bids and asks)");
                return None;
            }

            match parse_book_change_msg_as_deltas(
                &msg,
                info.price_precision,
                info.size_precision,
                info.instrument_id,
            ) {
                Ok(deltas) => Some(Data::BookDeltas(Box::new(deltas))),
                Err(e) => {
                    log::error!("Failed to parse book change message: {e}");
                    None
                }
            }
        }
        WsMessage::BookSnapshot(msg) => match msg.depth {
            1 => {
                match parse_book_snapshot_msg_as_quote(
                    &msg,
                    info.price_precision,
                    info.size_precision,
                    info.instrument_id,
                ) {
                    Ok(quote) => Some(Data::Quote(quote)),
                    Err(e) => {
                        log::error!("Failed to parse book snapshot quote message: {e}");
                        None
                    }
                }
            }
            _ => match book_snapshot_output {
                BookSnapshotOutput::Depth => {
                    match parse_book_snapshot_msg_as_depth(
                        &msg,
                        info.price_precision,
                        info.size_precision,
                        info.instrument_id,
                    ) {
                        Ok(depth) => Some(Data::BookDepth(Box::new(depth))),
                        Err(e) => {
                            log::error!("Failed to parse book snapshot as depth: {e}");
                            None
                        }
                    }
                }
                BookSnapshotOutput::Deltas => {
                    match parse_book_snapshot_msg_as_deltas(
                        &msg,
                        info.price_precision,
                        info.size_precision,
                        info.instrument_id,
                    ) {
                        Ok(deltas) => Some(Data::BookDeltas(Box::new(deltas))),
                        Err(e) => {
                            log::error!("Failed to parse book snapshot as deltas: {e}");
                            None
                        }
                    }
                }
            },
        },
        WsMessage::Trade(msg) => {
            match parse_trade_msg(
                &msg,
                info.price_precision,
                info.size_precision,
                info.instrument_id,
            ) {
                Ok(trade) => Some(Data::Trade(trade)),
                Err(e) => {
                    log::error!("Failed to parse trade message: {e}");
                    None
                }
            }
        }
        WsMessage::TradeBar(msg) => {
            match parse_bar_msg(
                &msg,
                info.price_precision,
                info.size_precision,
                info.instrument_id,
            ) {
                Ok(bar) => Some(Data::Bar(bar)),
                Err(e) => {
                    log::error!("Failed to parse bar message: {e}");
                    None
                }
            }
        }
        WsMessage::OptionSummary(msg) => Some(Data::OptionGreeks(parse_option_summary_msg(
            &msg,
            info.instrument_id,
        ))),
        // Derivative ticker messages are handled through a separate callback path
        // for FundingRateUpdate since they're not part of the Data enum.
        WsMessage::DerivativeTicker(_) => None,
        WsMessage::Disconnect(_) => None,
    }
}

#[must_use]
pub fn parse_tardis_ws_message_data(
    msg: WsMessage,
    info: &Arc<TardisInstrumentMiniInfo>,
    book_snapshot_output: &BookSnapshotOutput,
    extract_bbo_as_quotes: bool,
) -> Vec<Data> {
    match msg {
        WsMessage::OptionSummary(msg) if extract_bbo_as_quotes => {
            let mut data = Vec::with_capacity(2);

            match parse_option_summary_msg_as_quote(
                &msg,
                info.price_precision,
                info.size_precision,
                info.instrument_id,
            ) {
                Ok(Some(quote)) => data.push(Data::Quote(quote)),
                Ok(None) => {}
                Err(e) => {
                    log::error!("Failed to parse option summary quote message: {e}");
                }
            }

            data.push(Data::OptionGreeks(parse_option_summary_msg(
                &msg,
                info.instrument_id,
            )));
            data
        }
        msg => parse_tardis_ws_message(msg, info, book_snapshot_output)
            .into_iter()
            .collect(),
    }
}

/// Parses a Tardis option summary message into a Nautilus `OptionGreeks`.
///
/// Greeks absent from the exchange feed default to `0.0` (matching the existing exchange-greeks
/// producers); implied volatilities, underlying price and open interest stay `None` when the
/// exchange does not provide them.
#[must_use]
pub fn parse_option_summary_msg(
    msg: &OptionSummaryMsg,
    instrument_id: InstrumentId,
) -> OptionGreeks {
    OptionGreeks {
        instrument_id,
        convention: GreeksConvention::BlackScholes,
        greeks: OptionGreekValues {
            delta: msg.delta.unwrap_or(0.0),
            gamma: msg.gamma.unwrap_or(0.0),
            vega: msg.vega.unwrap_or(0.0),
            theta: msg.theta.unwrap_or(0.0),
            rho: msg.rho.unwrap_or(0.0),
        },
        mark_iv: msg.mark_iv,
        bid_iv: msg.best_bid_iv,
        ask_iv: msg.best_ask_iv,
        underlying_price: msg.underlying_price,
        open_interest: msg.open_interest,
        ts_event: UnixNanos::from(msg.timestamp),
        ts_init: UnixNanos::from(msg.local_timestamp),
    }
}

/// Parses a Tardis option summary best bid/offer into a Nautilus `QuoteTick`.
///
/// Returns `Ok(None)` when any best bid/offer field is absent.
///
/// # Errors
///
/// Returns an error if a provided bid or ask price or size is invalid.
pub fn parse_option_summary_msg_as_quote(
    msg: &OptionSummaryMsg,
    price_precision: u8,
    size_precision: u8,
    instrument_id: InstrumentId,
) -> anyhow::Result<Option<QuoteTick>> {
    let (Some(best_bid_price), Some(best_bid_amount), Some(best_ask_price), Some(best_ask_amount)) = (
        msg.best_bid_price,
        msg.best_bid_amount,
        msg.best_ask_price,
        msg.best_ask_amount,
    ) else {
        return Ok(None);
    };

    let bid_price = Price::from_decimal_dp(best_bid_price, price_precision)
        .with_context(|| format!("invalid option summary bid price for message: {msg:?}"))?;
    let ask_price = Price::from_decimal_dp(best_ask_price, price_precision)
        .with_context(|| format!("invalid option summary ask price for message: {msg:?}"))?;
    let bid_size = parse_non_zero_quantity(best_bid_amount, size_precision)
        .with_context(|| format!("invalid option summary bid size for message: {msg:?}"))?;
    let ask_size = parse_non_zero_quantity(best_ask_amount, size_precision)
        .with_context(|| format!("invalid option summary ask size for message: {msg:?}"))?;

    Ok(Some(QuoteTick::new(
        instrument_id,
        bid_price,
        ask_price,
        bid_size,
        ask_size,
        UnixNanos::from(msg.timestamp),
        UnixNanos::from(msg.local_timestamp),
    )))
}

/// Parse a Tardis WebSocket message specifically for funding rate updates.
/// Returns `Some(FundingRateUpdate)` if the message contains funding rate data, `None` otherwise.
#[must_use]
pub fn parse_tardis_ws_message_funding_rate(
    msg: WsMessage,
    info: &Arc<TardisInstrumentMiniInfo>,
) -> Option<FundingRateUpdate> {
    match msg {
        WsMessage::DerivativeTicker(msg) => {
            match parse_derivative_ticker_msg(&msg, info.instrument_id) {
                Ok(funding_rate) => funding_rate,
                Err(e) => {
                    log::error!("Failed to parse derivative ticker message for funding rate: {e}");
                    None
                }
            }
        }
        _ => None, // Only derivative ticker messages can contain funding rates
    }
}

/// Parse a book change message into order book deltas, returning an error if timestamps invalid.
/// Parse a book change message into order book deltas.
///
/// # Errors
///
/// Returns an error if timestamp fields cannot be converted to nanoseconds.
pub fn parse_book_change_msg_as_deltas(
    msg: &BookChangeMsg,
    price_precision: u8,
    size_precision: u8,
    instrument_id: InstrumentId,
) -> anyhow::Result<OrderBookDeltas> {
    parse_book_msg_as_deltas(
        &msg.bids,
        &msg.asks,
        msg.is_snapshot,
        price_precision,
        size_precision,
        instrument_id,
        msg.timestamp,
        msg.local_timestamp,
    )
}

/// Parse a book snapshot message into order book deltas, returning an error if timestamps invalid.
/// Parse a book snapshot message into order book deltas.
///
/// # Errors
///
/// Returns an error if timestamp fields cannot be converted to nanoseconds.
pub fn parse_book_snapshot_msg_as_deltas(
    msg: &BookSnapshotMsg,
    price_precision: u8,
    size_precision: u8,
    instrument_id: InstrumentId,
) -> anyhow::Result<OrderBookDeltas> {
    parse_book_msg_as_deltas(
        &msg.bids,
        &msg.asks,
        true,
        price_precision,
        size_precision,
        instrument_id,
        msg.timestamp,
        msg.local_timestamp,
    )
}

/// Parse a book snapshot message into an [`OrderBookDepth`].
///
/// # Errors
///
/// Returns an error if timestamp fields cannot be converted to nanoseconds, or a level
/// price or amount is invalid.
pub fn parse_book_snapshot_msg_as_depth(
    msg: &BookSnapshotMsg,
    price_precision: u8,
    size_precision: u8,
    instrument_id: InstrumentId,
) -> anyhow::Result<OrderBookDepth> {
    let ts_event = timestamp_to_unix_nanos(msg.timestamp, "event timestamp")?;
    let ts_init = timestamp_to_unix_nanos(msg.local_timestamp, "init timestamp")?;

    let mut bids = Vec::with_capacity(msg.bids.len());
    let mut asks = Vec::with_capacity(msg.asks.len());
    let mut bid_counts = Vec::with_capacity(msg.bids.len());
    let mut ask_counts = Vec::with_capacity(msg.asks.len());

    for level in &msg.bids {
        let price = Price::from_decimal_dp(level.price, price_precision)?;
        let size = Quantity::from_decimal_dp(level.amount, size_precision)?;
        bids.push(BookOrder::new(OrderSide::Buy, price, size, 0));
        bid_counts.push(1);
    }

    for level in &msg.asks {
        let price = Price::from_decimal_dp(level.price, price_precision)?;
        let size = Quantity::from_decimal_dp(level.amount, size_precision)?;
        asks.push(BookOrder::new(OrderSide::Sell, price, size, 0));
        ask_counts.push(1);
    }

    Ok(OrderBookDepth::new(
        instrument_id,
        bids,
        asks,
        bid_counts,
        ask_counts,
        RecordFlag::F_SNAPSHOT as u8,
        0, // Sequence not available from Tardis
        ts_event,
        ts_init,
    ))
}

/// Parse raw book levels into order book deltas, returning error for invalid timestamps.
#[expect(clippy::too_many_arguments)]
/// Parse raw book levels into order book deltas.
///
/// # Errors
///
/// Returns an error if timestamp fields cannot be converted to nanoseconds.
pub fn parse_book_msg_as_deltas(
    bids: &[BookLevel],
    asks: &[BookLevel],
    is_snapshot: bool,
    price_precision: u8,
    size_precision: u8,
    instrument_id: InstrumentId,
    timestamp: Timestamp,
    local_timestamp: Timestamp,
) -> anyhow::Result<OrderBookDeltas> {
    let ts_event = timestamp_to_unix_nanos(timestamp, "event timestamp")?;
    let ts_init = timestamp_to_unix_nanos(local_timestamp, "init timestamp")?;

    let capacity = if is_snapshot {
        bids.len() + asks.len() + 1
    } else {
        bids.len() + asks.len()
    };
    let mut deltas: Vec<OrderBookDelta> = Vec::with_capacity(capacity);

    if is_snapshot {
        deltas.push(OrderBookDelta::clear(instrument_id, 0, ts_event, ts_init));
    }

    for level in bids {
        match parse_book_level(
            instrument_id,
            price_precision,
            size_precision,
            OrderSide::Buy,
            level,
            is_snapshot,
            ts_event,
            ts_init,
        ) {
            Ok(delta) => deltas.push(delta),
            Err(e) => log::warn!("Skipping invalid bid level for {instrument_id}: {e}"),
        }
    }

    for level in asks {
        match parse_book_level(
            instrument_id,
            price_precision,
            size_precision,
            OrderSide::Sell,
            level,
            is_snapshot,
            ts_event,
            ts_init,
        ) {
            Ok(delta) => deltas.push(delta),
            Err(e) => log::warn!("Skipping invalid ask level for {instrument_id}: {e}"),
        }
    }

    if let Some(last_delta) = deltas.last_mut() {
        last_delta.flags |= RecordFlag::F_LAST as u8;
    }

    Ok(OrderBookDeltas::new(instrument_id, deltas))
}

/// Parse a single book level into an order book delta.
///
/// # Errors
///
/// Returns an error if the price or normalized amount is invalid, or a non-delete action
/// has a zero size after normalization.
#[expect(clippy::too_many_arguments)]
pub fn parse_book_level(
    instrument_id: InstrumentId,
    price_precision: u8,
    size_precision: u8,
    side: OrderSide,
    level: &BookLevel,
    is_snapshot: bool,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
) -> anyhow::Result<OrderBookDelta> {
    let amount = normalize_amount(level.amount, size_precision);
    let price = Price::from_decimal_dp(level.price, price_precision)?;
    let size = Quantity::from_decimal_dp(amount, size_precision)?;
    let action = parse_book_action(is_snapshot, size.as_f64());
    let order_id = 0; // Not applicable for L2 data
    let order = BookOrder::new(side, price, size, order_id);
    let flags = if is_snapshot {
        RecordFlag::F_SNAPSHOT as u8
    } else {
        0
    };
    let sequence = 0; // Not available

    anyhow::ensure!(
        !(action != BookAction::Delete && size.is_zero()),
        "Invalid zero size for {action}"
    );

    Ok(OrderBookDelta::new(
        instrument_id,
        action,
        order,
        flags,
        sequence,
        ts_event,
        ts_init,
    ))
}

/// Parse a book snapshot message into a quote tick, returning an error on invalid data.
/// Parse a book snapshot message into a quote tick.
///
/// # Errors
///
/// Returns an error if missing bid/ask levels or invalid prices or sizes.
pub fn parse_book_snapshot_msg_as_quote(
    msg: &BookSnapshotMsg,
    price_precision: u8,
    size_precision: u8,
    instrument_id: InstrumentId,
) -> anyhow::Result<QuoteTick> {
    let ts_event = UnixNanos::from(msg.timestamp);
    let ts_init = UnixNanos::from(msg.local_timestamp);

    let best_bid = msg
        .bids
        .first()
        .context("missing best bid level for quote message")?;
    let bid_price = Price::from_decimal_dp(best_bid.price, price_precision)
        .with_context(|| format!("invalid bid price for message: {msg:?}"))?;
    let bid_size = parse_non_zero_quantity(best_bid.amount, size_precision)
        .with_context(|| format!("Invalid bid size for message: {msg:?}"))?;

    let best_ask = msg
        .asks
        .first()
        .context("missing best ask level for quote message")?;
    let ask_price = Price::from_decimal_dp(best_ask.price, price_precision)
        .with_context(|| format!("invalid ask price for message: {msg:?}"))?;
    let ask_size = parse_non_zero_quantity(best_ask.amount, size_precision)
        .with_context(|| format!("Invalid ask size for message: {msg:?}"))?;

    Ok(QuoteTick::new(
        instrument_id,
        bid_price,
        ask_price,
        bid_size,
        ask_size,
        ts_event,
        ts_init,
    ))
}

/// Parse a trade message into a trade tick, returning an error on invalid data.
/// Parse a trade message into a trade tick.
///
/// # Errors
///
/// Returns an error if the trade price or size is invalid.
pub fn parse_trade_msg(
    msg: &TradeMsg,
    price_precision: u8,
    size_precision: u8,
    instrument_id: InstrumentId,
) -> anyhow::Result<TradeTick> {
    let price = Price::from_decimal_dp(msg.price, price_precision)
        .with_context(|| format!("invalid trade price in message: {msg:?}"))?;
    let size = parse_non_zero_quantity(msg.amount, size_precision)
        .with_context(|| format!("Invalid trade size in message: {msg:?}"))?;
    let aggressor_side = parse_aggressor_side(&msg.side);
    let ts_event = UnixNanos::from(msg.timestamp);
    let ts_init = UnixNanos::from(msg.local_timestamp);
    let trade_id = match msg.id.as_deref() {
        Some(id) if !id.is_empty() => TradeId::new(id),
        _ => {
            let price = msg.price.normalize().to_string();
            let amount = msg.amount.normalize().to_string();
            derive_trade_id(msg.symbol, ts_event.as_u64(), &price, &amount, &msg.side)
        }
    };

    Ok(TradeTick::new(
        instrument_id,
        price,
        size,
        aggressor_side,
        trade_id,
        ts_event,
        ts_init,
    ))
}

/// Parse a bar message into a Bar.
///
/// # Errors
///
/// Returns an error if the bar specification cannot be parsed, a price is invalid, the
/// volume is invalid or rounds to zero, or the size precision is invalid.
pub fn parse_bar_msg(
    msg: &BarMsg,
    price_precision: u8,
    size_precision: u8,
    instrument_id: InstrumentId,
) -> anyhow::Result<Bar> {
    let spec = parse_bar_spec(&msg.name)?;
    let bar_type = BarType::new(instrument_id, spec, AggregationSource::External);

    let open = Price::from_decimal_dp(msg.open, price_precision)?;
    let high = Price::from_decimal_dp(msg.high, price_precision)?;
    let low = Price::from_decimal_dp(msg.low, price_precision)?;
    let close = Price::from_decimal_dp(msg.close, price_precision)?;
    let volume = parse_non_zero_quantity(msg.volume, size_precision)?;
    let ts_event = UnixNanos::from(msg.timestamp);
    let ts_init = UnixNanos::from(msg.local_timestamp);

    Ok(Bar::new(
        bar_type, open, high, low, close, volume, ts_event, ts_init,
    ))
}

/// Extracts event and init timestamps from a derivative ticker message.
fn parse_derivative_ticker_timestamps(
    msg: &DerivativeTickerMsg,
) -> anyhow::Result<(UnixNanos, UnixNanos)> {
    Ok((
        timestamp_to_unix_nanos(msg.timestamp, "event timestamp")?,
        timestamp_to_unix_nanos(msg.local_timestamp, "init timestamp")?,
    ))
}

/// Parses a derivative ticker message into a funding rate update.
///
/// # Errors
///
/// Returns an error if timestamp conversion fails.
pub fn parse_derivative_ticker_msg(
    msg: &DerivativeTickerMsg,
    instrument_id: InstrumentId,
) -> anyhow::Result<Option<FundingRateUpdate>> {
    let rate = match msg.funding_rate {
        Some(rate) => rate,
        None => return Ok(None),
    };

    let (ts_event, ts_init) = parse_derivative_ticker_timestamps(msg)?;
    let next_funding_ns = msg
        .funding_timestamp
        .map(|ts| timestamp_to_unix_nanos(ts, "funding timestamp"))
        .transpose()?;

    Ok(Some(FundingRateUpdate::new(
        instrument_id,
        rate,
        None,
        next_funding_ns,
        ts_event,
        ts_init,
    )))
}

/// Parses a derivative ticker message into a mark price update.
///
/// # Errors
///
/// Returns an error if timestamp conversion fails or the mark price is invalid.
pub fn parse_derivative_ticker_mark_price(
    msg: &DerivativeTickerMsg,
    instrument_id: InstrumentId,
    price_precision: u8,
) -> anyhow::Result<Option<MarkPriceUpdate>> {
    let mark_price = match msg.mark_price {
        Some(p) => p,
        None => return Ok(None),
    };

    let (ts_event, ts_init) = parse_derivative_ticker_timestamps(msg)?;
    let price = Price::from_decimal_dp(mark_price, price_precision)?;

    Ok(Some(MarkPriceUpdate::new(
        instrument_id,
        price,
        ts_event,
        ts_init,
    )))
}

/// Parses a derivative ticker message into an index price update.
///
/// # Errors
///
/// Returns an error if timestamp conversion fails or the index price is invalid.
pub fn parse_derivative_ticker_index_price(
    msg: &DerivativeTickerMsg,
    instrument_id: InstrumentId,
    price_precision: u8,
) -> anyhow::Result<Option<IndexPriceUpdate>> {
    let index_price = match msg.index_price {
        Some(p) => p,
        None => return Ok(None),
    };

    let (ts_event, ts_init) = parse_derivative_ticker_timestamps(msg)?;
    let price = Price::from_decimal_dp(index_price, price_precision)?;

    Ok(Some(IndexPriceUpdate::new(
        instrument_id,
        price,
        ts_event,
        ts_init,
    )))
}

fn parse_non_zero_quantity(amount: Decimal, precision: u8) -> anyhow::Result<Quantity> {
    anyhow::ensure!(!amount.is_zero(), "value was zero");
    let quantity = Quantity::from_decimal_dp(amount, precision)?;
    anyhow::ensure!(
        !quantity.is_zero(),
        "value {amount} was zero after rounding to precision {precision}"
    );
    Ok(quantity)
}

#[cfg(test)]
mod tests {
    use nautilus_model::enums::AggressorSide;
    use rstest::rstest;
    use rust_decimal_macros::dec;

    use super::*;
    use crate::common::{
        enums::TardisExchange, parse::parse_instrument_id, testing::load_test_json,
    };

    #[rstest]
    fn test_parse_book_change_message() {
        let json_data = load_test_json("book_change.json");
        let msg: BookChangeMsg = serde_json::from_str(&json_data).unwrap();

        let price_precision = 0;
        let size_precision = 0;
        let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
        let deltas =
            parse_book_change_msg_as_deltas(&msg, price_precision, size_precision, instrument_id)
                .unwrap();

        assert_eq!(deltas.deltas.len(), 1);
        assert_eq!(deltas.instrument_id, instrument_id);
        assert_eq!(deltas.flags, RecordFlag::F_LAST as u8);
        assert_eq!(deltas.sequence, 0);
        assert_eq!(deltas.ts_event, UnixNanos::from(1_571_830_193_469_000_000));
        assert_eq!(deltas.ts_init, UnixNanos::from(1_571_830_193_469_000_000));
        assert_eq!(
            deltas.deltas[0].instrument_id,
            InstrumentId::from("BTC-PERPETUAL.DERIBIT")
        );
        assert_eq!(deltas.deltas[0].action, BookAction::Update);
        assert_eq!(deltas.deltas[0].order.price, Price::from("7985"));
        assert_eq!(deltas.deltas[0].order.size, Quantity::from(283_318));
        assert_eq!(deltas.deltas[0].order.order_id, 0);
        assert_eq!(deltas.deltas[0].flags, RecordFlag::F_LAST as u8);
        assert_eq!(deltas.deltas[0].sequence, 0);
        assert_eq!(
            deltas.deltas[0].ts_event,
            UnixNanos::from(1_571_830_193_469_000_000)
        );
        assert_eq!(
            deltas.deltas[0].ts_init,
            UnixNanos::from(1_571_830_193_469_000_000)
        );
    }

    #[rstest]
    fn test_parse_book_snapshot_message_as_deltas() {
        let json_data = load_test_json("book_snapshot.json");
        let msg: BookSnapshotMsg = serde_json::from_str(&json_data).unwrap();

        let price_precision = 1;
        let size_precision = 0;
        let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
        let deltas =
            parse_book_snapshot_msg_as_deltas(&msg, price_precision, size_precision, instrument_id)
                .unwrap();

        let clear_delta = deltas.deltas[0];
        let bid_delta = deltas.deltas[1];
        let ask_delta = deltas.deltas[3];

        assert_eq!(deltas.deltas.len(), 5);
        assert_eq!(deltas.instrument_id, instrument_id);
        assert_eq!(
            deltas.flags,
            RecordFlag::F_LAST as u8 + RecordFlag::F_SNAPSHOT as u8
        );
        assert_eq!(deltas.sequence, 0);
        assert_eq!(deltas.ts_event, UnixNanos::from(1_572_010_786_950_000_000));
        assert_eq!(deltas.ts_init, UnixNanos::from(1_572_010_786_961_000_000));

        // CLEAR delta
        assert_eq!(clear_delta.instrument_id, instrument_id);
        assert_eq!(clear_delta.action, BookAction::Clear);
        assert_eq!(clear_delta.flags, RecordFlag::F_SNAPSHOT as u8);
        assert_eq!(clear_delta.sequence, 0);
        assert_eq!(
            clear_delta.ts_event,
            UnixNanos::from(1_572_010_786_950_000_000)
        );
        assert_eq!(
            clear_delta.ts_init,
            UnixNanos::from(1_572_010_786_961_000_000)
        );

        // First bid delta
        assert_eq!(bid_delta.instrument_id, instrument_id);
        assert_eq!(bid_delta.action, BookAction::Add);
        assert_eq!(bid_delta.order.side, OrderSide::Buy.into());
        assert_eq!(bid_delta.order.price, Price::from("7633.5"));
        assert_eq!(bid_delta.order.size, Quantity::from(1_906_067));
        assert_eq!(bid_delta.order.order_id, 0);
        assert_eq!(bid_delta.flags, RecordFlag::F_SNAPSHOT as u8);
        assert_eq!(bid_delta.sequence, 0);
        assert_eq!(
            bid_delta.ts_event,
            UnixNanos::from(1_572_010_786_950_000_000)
        );
        assert_eq!(
            bid_delta.ts_init,
            UnixNanos::from(1_572_010_786_961_000_000)
        );

        // First ask delta
        assert_eq!(ask_delta.instrument_id, instrument_id);
        assert_eq!(ask_delta.action, BookAction::Add);
        assert_eq!(ask_delta.order.side, OrderSide::Sell.into());
        assert_eq!(ask_delta.order.price, Price::from("7634.0"));
        assert_eq!(ask_delta.order.size, Quantity::from(1_467_849));
        assert_eq!(ask_delta.order.order_id, 0);
        assert_eq!(ask_delta.flags, RecordFlag::F_SNAPSHOT as u8);
        assert_eq!(ask_delta.sequence, 0);
        assert_eq!(
            ask_delta.ts_event,
            UnixNanos::from(1_572_010_786_950_000_000)
        );
        assert_eq!(
            ask_delta.ts_init,
            UnixNanos::from(1_572_010_786_961_000_000)
        );
    }

    #[rstest]
    fn test_parse_book_snapshot_message_as_depth() {
        let json_data = load_test_json("book_snapshot.json");
        let msg: BookSnapshotMsg = serde_json::from_str(&json_data).unwrap();

        let price_precision = 1;
        let size_precision = 0;
        let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");

        let depth =
            parse_book_snapshot_msg_as_depth(&msg, price_precision, size_precision, instrument_id)
                .unwrap();

        assert_eq!(depth.instrument_id, instrument_id);
        assert_eq!(depth.flags, RecordFlag::F_SNAPSHOT as u8);
        assert_eq!(depth.sequence, 0);
        assert_eq!(depth.ts_event, UnixNanos::from(1_572_010_786_950_000_000));
        assert_eq!(depth.ts_init, UnixNanos::from(1_572_010_786_961_000_000));

        // Check first bid level
        assert_eq!(depth.bids[0].side, OrderSide::Buy.into());
        assert_eq!(depth.bids[0].price, Price::from("7633.5"));
        assert_eq!(depth.bids[0].size, Quantity::from(1_906_067));
        assert_eq!(depth.bids[0].order_id, 0);
        assert_eq!(depth.bid_counts[0], 1);

        // Check second bid level
        assert_eq!(depth.bids[1].side, OrderSide::Buy.into());
        assert_eq!(depth.bids[1].price, Price::from("7633.0"));
        assert_eq!(depth.bids[1].size, Quantity::from(65319));
        assert_eq!(depth.bid_counts[1], 1);

        // Check first ask level
        assert_eq!(depth.asks[0].side, OrderSide::Sell.into());
        assert_eq!(depth.asks[0].price, Price::from("7634.0"));
        assert_eq!(depth.asks[0].size, Quantity::from(1_467_849));
        assert_eq!(depth.asks[0].order_id, 0);
        assert_eq!(depth.ask_counts[0], 1);

        // Check second ask level
        assert_eq!(depth.asks[1].side, OrderSide::Sell.into());
        assert_eq!(depth.asks[1].price, Price::from("7634.5"));
        assert_eq!(depth.asks[1].size, Quantity::from(67939));
        assert_eq!(depth.ask_counts[1], 1);

        assert_eq!(depth.bids.len(), 2);
        assert_eq!(depth.asks.len(), 2);
        assert_eq!(depth.bid_counts.as_slice(), &[1; 2]);
        assert_eq!(depth.ask_counts.as_slice(), &[1; 2]);
        assert_eq!(depth.bids[1].order_id, 0);
        assert_eq!(depth.asks[1].order_id, 0);
    }

    #[rstest]
    fn test_parse_book_snapshot_message_as_depth_keeps_all_levels() {
        let bids: Vec<BookLevel> = (0..25)
            .map(|i| BookLevel {
                price: dec!(7633.5) - Decimal::from(i) * dec!(0.5),
                amount: Decimal::from(1000 + i),
            })
            .collect();
        let asks: Vec<BookLevel> = (0..25)
            .map(|i| BookLevel {
                price: dec!(7634.0) + Decimal::from(i) * dec!(0.5),
                amount: Decimal::from(2000 + i),
            })
            .collect();
        let msg = BookSnapshotMsg {
            symbol: ustr::Ustr::from("BTC-PERPETUAL"),
            exchange: TardisExchange::Deribit,
            name: "book_snapshot_25_100ms".to_string(),
            depth: 25,
            interval: 100,
            bids,
            asks,
            timestamp: "2019-10-25T13:39:46.950Z".parse::<Timestamp>().unwrap(),
            local_timestamp: "2019-10-25T13:39:46.961Z".parse::<Timestamp>().unwrap(),
        };

        let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
        let depth = parse_book_snapshot_msg_as_depth(&msg, 1, 0, instrument_id).unwrap();

        assert_eq!(depth.instrument_id, instrument_id);
        assert_eq!(depth.bids.len(), 25);
        assert_eq!(depth.asks.len(), 25);
        assert_eq!(depth.bid_counts.as_slice(), &[1; 25]);
        assert_eq!(depth.ask_counts.as_slice(), &[1; 25]);
        assert_eq!(depth.bids[0].price, Price::from("7633.5"));
        assert_eq!(depth.bids[24].price, Price::from("7621.5"));
        assert_eq!(depth.asks[0].price, Price::from("7634.0"));
        assert_eq!(depth.asks[24].price, Price::from("7646.0"));
        assert_eq!(depth.flags, RecordFlag::F_SNAPSHOT as u8);
        assert_eq!(depth.sequence, 0);
    }

    #[rstest]
    fn test_parse_book_snapshot_message_as_quote() {
        let json_data = load_test_json("book_snapshot.json");
        let msg: BookSnapshotMsg = serde_json::from_str(&json_data).unwrap();

        let price_precision = 1;
        let size_precision = 0;
        let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
        let quote =
            parse_book_snapshot_msg_as_quote(&msg, price_precision, size_precision, instrument_id)
                .expect("Failed to parse book snapshot quote message");

        assert_eq!(quote.instrument_id, instrument_id);
        assert_eq!(quote.bid_price, Price::from("7633.5"));
        assert_eq!(quote.bid_size, Quantity::from(1_906_067));
        assert_eq!(quote.ask_price, Price::from("7634.0"));
        assert_eq!(quote.ask_size, Quantity::from(1_467_849));
        assert_eq!(quote.ts_event, UnixNanos::from(1_572_010_786_950_000_000));
        assert_eq!(quote.ts_init, UnixNanos::from(1_572_010_786_961_000_000));
    }

    #[rstest]
    fn test_parse_trade_message() {
        let json_data = load_test_json("trade.json");
        let msg: TradeMsg = serde_json::from_str(&json_data).unwrap();

        let price_precision = 0;
        let size_precision = 0;
        let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
        let trade = parse_trade_msg(&msg, price_precision, size_precision, instrument_id)
            .expect("Failed to parse trade message");

        assert_eq!(trade.instrument_id, instrument_id);
        assert_eq!(trade.price, Price::from("7996"));
        assert_eq!(trade.size, Quantity::from(50));
        assert_eq!(trade.aggressor_side, AggressorSide::Sell);
        assert_eq!(trade.ts_event, UnixNanos::from(1_571_826_769_669_000_000));
        assert_eq!(trade.ts_init, UnixNanos::from(1_571_826_769_740_000_000));
    }

    fn build_trade_msg_without_id() -> TradeMsg {
        let json_data = load_test_json("trade.json");
        let mut msg: TradeMsg = serde_json::from_str(&json_data).unwrap();
        msg.id = None;
        msg
    }

    #[rstest]
    fn test_parse_trade_message_derives_trade_id_when_missing() {
        let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");

        let first = parse_trade_msg(&build_trade_msg_without_id(), 0, 0, instrument_id).unwrap();
        let second = parse_trade_msg(&build_trade_msg_without_id(), 0, 0, instrument_id).unwrap();

        assert_eq!(first.trade_id, second.trade_id, "derivation must be stable");
        assert_eq!(first.trade_id.as_str().len(), 16);

        let mut altered = build_trade_msg_without_id();
        altered.price = dec!(7997.0);
        let altered_trade = parse_trade_msg(&altered, 0, 0, instrument_id).unwrap();
        assert_ne!(first.trade_id, altered_trade.trade_id);
    }

    #[rstest]
    fn test_parse_trade_message_derives_trade_id_when_empty() {
        let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");

        let mut msg = build_trade_msg_without_id();
        msg.id = Some(String::new());

        let trade = parse_trade_msg(&msg, 0, 0, instrument_id).unwrap();
        let fallback = parse_trade_msg(&build_trade_msg_without_id(), 0, 0, instrument_id).unwrap();
        assert_eq!(trade.trade_id, fallback.trade_id);
    }

    #[rstest]
    fn test_parse_bar_message() {
        let json_data = load_test_json("bar.json");
        let msg: BarMsg = serde_json::from_str(&json_data).unwrap();

        let price_precision = 1;
        let size_precision = 0;
        let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
        let bar = parse_bar_msg(&msg, price_precision, size_precision, instrument_id).unwrap();

        assert_eq!(
            bar.bar_type,
            BarType::from("BTC-PERPETUAL.DERIBIT-10-SECOND-LAST-EXTERNAL")
        );
        assert_eq!(bar.open, Price::from("7623.5"));
        assert_eq!(bar.high, Price::from("7623.5"));
        assert_eq!(bar.low, Price::from("7623"));
        assert_eq!(bar.close, Price::from("7623.5"));
        assert_eq!(bar.volume, Quantity::from(37034));
        assert_eq!(bar.ts_event, UnixNanos::from(1_572_009_100_000_000_000));
        assert_eq!(bar.ts_init, UnixNanos::from(1_572_009_100_369_000_000));
    }

    #[rstest]
    fn test_parse_tardis_ws_message_book_snapshot_routes_to_depth() {
        let json_data = load_test_json("book_snapshot.json");
        let msg: BookSnapshotMsg = serde_json::from_str(&json_data).unwrap();
        let ws_msg = WsMessage::BookSnapshot(msg);

        let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");

        let info = Arc::new(TardisInstrumentMiniInfo::new(
            instrument_id,
            None,
            TardisExchange::Deribit,
            1,
            0,
        ));

        let result = parse_tardis_ws_message(ws_msg, &info, &BookSnapshotOutput::Depth);

        assert!(result.is_some());
        assert!(matches!(result.unwrap(), Data::BookDepth(_)));
    }

    #[rstest]
    fn test_parse_tardis_ws_message_sparse_book_snapshot_routes_to_depth() {
        let json_data = r#"{
            "type": "book_snapshot",
            "symbol": "ETC",
            "exchange": "hyperliquid",
            "name": "book_snapshot_20_10s",
            "depth": 20,
            "interval": 10000,
            "bids": [{"price": 20.002, "amount": 5.81}],
            "asks": [{"price": 20.003, "amount": 162.45}, {}],
            "timestamp": "2025-03-03T10:48:10.000Z",
            "localTimestamp": "2025-03-03T10:48:10.596818Z"
        }"#;
        let msg: BookSnapshotMsg = serde_json::from_str(json_data).unwrap();
        let ws_msg = WsMessage::BookSnapshot(msg);

        let instrument_id = InstrumentId::from("ETC.HYPERLIQUID");
        let info = Arc::new(TardisInstrumentMiniInfo::new(
            instrument_id,
            None,
            TardisExchange::Hyperliquid,
            3,
            2,
        ));

        let result = parse_tardis_ws_message(ws_msg, &info, &BookSnapshotOutput::Depth);

        assert!(result.is_some());
        assert!(matches!(result.unwrap(), Data::BookDepth(_)));
    }

    #[rstest]
    fn test_parse_tardis_ws_message_book_snapshot_routes_to_deltas() {
        let json_data = load_test_json("book_snapshot.json");
        let msg: BookSnapshotMsg = serde_json::from_str(&json_data).unwrap();
        let ws_msg = WsMessage::BookSnapshot(msg);

        let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");

        let info = Arc::new(TardisInstrumentMiniInfo::new(
            instrument_id,
            None,
            TardisExchange::Deribit,
            1,
            0,
        ));

        let result = parse_tardis_ws_message(ws_msg, &info, &BookSnapshotOutput::Deltas);

        assert!(result.is_some());
        assert!(matches!(result.unwrap(), Data::BookDeltas(_)));
    }

    #[rstest]
    fn test_parse_tardis_ws_message_mexc_snapshot_5000_routes_to_deltas() {
        let json_data = load_test_json("mexc_book_snapshot_5000.json");
        let msg: BookSnapshotMsg = serde_json::from_str(&json_data).unwrap();
        let ws_msg = WsMessage::BookSnapshot(msg);

        let instrument_id = InstrumentId::from("BTCUSDT.MEXC");
        let info = Arc::new(TardisInstrumentMiniInfo::new(
            instrument_id,
            None,
            TardisExchange::Mexc,
            1,
            1,
        ));

        let result = parse_tardis_ws_message(ws_msg, &info, &BookSnapshotOutput::Deltas);

        let Some(Data::BookDeltas(deltas)) = result else {
            panic!("Expected Data::BookDeltas, was {result:?}");
        };
        assert_eq!(deltas.instrument_id, instrument_id);
        assert_eq!(deltas.deltas.len(), 7);
        assert_eq!(deltas.deltas[0].action, BookAction::Clear);
        assert_eq!(deltas.deltas[1].order.price, Price::from("100.0"));
        assert_eq!(deltas.deltas[4].order.price, Price::from("101.0"));
        assert_eq!(
            deltas.deltas[6].flags,
            RecordFlag::F_LAST as u8 + RecordFlag::F_SNAPSHOT as u8
        );
    }

    #[rstest]
    fn test_parse_tardis_ws_message_option_summary_routes_to_option_greeks() {
        let json_data = load_test_json("option_summary.json");
        let msg: OptionSummaryMsg = serde_json::from_str(&json_data).unwrap();
        let ts_event = UnixNanos::from(msg.timestamp);
        let ts_init = UnixNanos::from(msg.local_timestamp);
        let ws_msg = WsMessage::OptionSummary(msg);

        let instrument_id = InstrumentId::from("BTC-28JUN24-70000-C.DERIBIT");
        let info = Arc::new(TardisInstrumentMiniInfo::new(
            instrument_id,
            None,
            TardisExchange::Deribit,
            4,
            1,
        ));

        let result = parse_tardis_ws_message(ws_msg, &info, &BookSnapshotOutput::Deltas);

        let Some(Data::OptionGreeks(greeks)) = result else {
            panic!("Expected Data::OptionGreeks, was {result:?}");
        };
        assert_eq!(greeks.instrument_id, instrument_id);
        assert_eq!(greeks.convention, GreeksConvention::BlackScholes);
        assert_eq!(greeks.greeks.delta, 0.25);
        assert_eq!(greeks.greeks.gamma, 0.00002);
        assert_eq!(greeks.greeks.vega, 45.5);
        assert_eq!(greeks.greeks.theta, -15.2);
        assert_eq!(greeks.greeks.rho, 0.05);
        assert_eq!(greeks.mark_iv, Some(0.565));
        assert_eq!(greeks.bid_iv, Some(0.55));
        assert_eq!(greeks.ask_iv, Some(0.58));
        assert_eq!(greeks.underlying_price, Some(63_500.0));
        assert_eq!(greeks.open_interest, Some(150.0));
        assert_eq!(greeks.ts_event, ts_event);
        assert_eq!(greeks.ts_init, ts_init);
    }

    #[rstest]
    fn test_parse_tardis_ws_message_data_extracts_option_summary_quote_when_enabled() {
        let json_data = load_test_json("option_summary.json");
        let msg: OptionSummaryMsg = serde_json::from_str(&json_data).unwrap();
        let ts_event = UnixNanos::from(msg.timestamp);
        let ts_init = UnixNanos::from(msg.local_timestamp);
        let ws_msg = WsMessage::OptionSummary(msg);

        let instrument_id = InstrumentId::from("BTC-28JUN24-70000-C.DERIBIT");
        let info = Arc::new(TardisInstrumentMiniInfo::new(
            instrument_id,
            None,
            TardisExchange::Deribit,
            4,
            1,
        ));

        let data = parse_tardis_ws_message_data(ws_msg, &info, &BookSnapshotOutput::Deltas, true);

        assert_eq!(data.len(), 2);
        let Data::Quote(quote) = &data[0] else {
            panic!("Expected first data item to be QuoteTick");
        };
        let Data::OptionGreeks(greeks) = &data[1] else {
            panic!("Expected second data item to be OptionGreeks");
        };
        assert_eq!(quote.instrument_id, instrument_id);
        assert_eq!(quote.bid_price, Price::from("0.035"));
        assert_eq!(quote.bid_size, Quantity::from("5"));
        assert_eq!(quote.ask_price, Price::from("0.04"));
        assert_eq!(quote.ask_size, Quantity::from("10"));
        assert_eq!(quote.ts_event, ts_event);
        assert_eq!(quote.ts_init, ts_init);
        assert_eq!(greeks.instrument_id, instrument_id);
        assert_eq!(greeks.ts_event, ts_event);
        assert_eq!(greeks.ts_init, ts_init);
    }

    #[rstest]
    fn test_parse_tardis_ws_message_data_skips_option_summary_quote_when_disabled() {
        let json_data = load_test_json("option_summary.json");
        let msg: OptionSummaryMsg = serde_json::from_str(&json_data).unwrap();
        let ws_msg = WsMessage::OptionSummary(msg);

        let instrument_id = InstrumentId::from("BTC-28JUN24-70000-C.DERIBIT");
        let info = Arc::new(TardisInstrumentMiniInfo::new(
            instrument_id,
            None,
            TardisExchange::Deribit,
            4,
            1,
        ));

        let data = parse_tardis_ws_message_data(ws_msg, &info, &BookSnapshotOutput::Deltas, false);

        assert_eq!(data.len(), 1);
        assert!(
            matches!(data[0], Data::OptionGreeks(_)),
            "Expected OptionGreeks, was {:?}",
            data[0]
        );
    }

    #[rstest]
    fn test_parse_tardis_ws_message_data_skips_option_summary_quote_when_bbo_missing() {
        let json_data = load_test_json("option_summary.json");
        let mut msg: OptionSummaryMsg = serde_json::from_str(&json_data).unwrap();
        msg.best_ask_price = None;
        let ws_msg = WsMessage::OptionSummary(msg);

        let instrument_id = InstrumentId::from("BTC-28JUN24-70000-C.DERIBIT");
        let info = Arc::new(TardisInstrumentMiniInfo::new(
            instrument_id,
            None,
            TardisExchange::Deribit,
            4,
            1,
        ));

        let data = parse_tardis_ws_message_data(ws_msg, &info, &BookSnapshotOutput::Deltas, true);

        assert_eq!(data.len(), 1);
        assert!(
            matches!(data[0], Data::OptionGreeks(_)),
            "Expected OptionGreeks, was {:?}",
            data[0]
        );
    }

    #[rstest]
    fn test_parse_tardis_ws_message_data_keeps_option_summary_when_bbo_size_invalid() {
        let json_data = load_test_json("option_summary.json");
        let mut msg: OptionSummaryMsg = serde_json::from_str(&json_data).unwrap();
        let ts_event = UnixNanos::from(msg.timestamp);
        let ts_init = UnixNanos::from(msg.local_timestamp);
        msg.best_bid_amount = Some(Decimal::ZERO);
        let ws_msg = WsMessage::OptionSummary(msg);

        let instrument_id = InstrumentId::from("BTC-28JUN24-70000-C.DERIBIT");
        let info = Arc::new(TardisInstrumentMiniInfo::new(
            instrument_id,
            None,
            TardisExchange::Deribit,
            4,
            1,
        ));

        let data = parse_tardis_ws_message_data(ws_msg, &info, &BookSnapshotOutput::Deltas, true);

        assert_eq!(data.len(), 1);
        let Data::OptionGreeks(greeks) = &data[0] else {
            panic!("Expected OptionGreeks, was {:?}", data[0]);
        };
        assert_eq!(greeks.instrument_id, instrument_id);
        assert_eq!(greeks.ts_event, ts_event);
        assert_eq!(greeks.ts_init, ts_init);
    }

    #[rstest]
    fn test_parse_tardis_ws_message_data_keeps_option_summary_when_bbo_price_invalid() {
        let json_data = load_test_json("option_summary.json");
        let mut msg: OptionSummaryMsg = serde_json::from_str(&json_data).unwrap();
        let ts_event = UnixNanos::from(msg.timestamp);
        let ts_init = UnixNanos::from(msg.local_timestamp);
        msg.best_bid_price = Some(Decimal::MAX);
        let ws_msg = WsMessage::OptionSummary(msg);

        let instrument_id = InstrumentId::from("BTC-28JUN24-70000-C.DERIBIT");
        let info = Arc::new(TardisInstrumentMiniInfo::new(
            instrument_id,
            None,
            TardisExchange::Deribit,
            4,
            1,
        ));

        let data = parse_tardis_ws_message_data(ws_msg, &info, &BookSnapshotOutput::Deltas, true);

        assert_eq!(data.len(), 1);
        let Data::OptionGreeks(greeks) = &data[0] else {
            panic!("Expected OptionGreeks, was {:?}", data[0]);
        };
        assert_eq!(greeks.instrument_id, instrument_id);
        assert_eq!(greeks.ts_event, ts_event);
        assert_eq!(greeks.ts_init, ts_init);
    }

    #[rstest]
    fn test_parse_option_summary_msg_defaults_absent_fields() {
        let ts = "2024-01-15T10:30:00.123Z".parse::<Timestamp>().unwrap();
        let msg = OptionSummaryMsg {
            symbol: ustr::Ustr::from("BTC-28JUN24-70000-C"),
            exchange: TardisExchange::Deribit,
            option_type: "call".to_string(),
            strike_price: 70_000.0,
            expiration_date: ts,
            best_bid_price: None,
            best_bid_amount: None,
            best_bid_iv: None,
            best_ask_price: None,
            best_ask_amount: None,
            best_ask_iv: None,
            last_price: None,
            open_interest: None,
            mark_price: None,
            mark_iv: None,
            delta: None,
            gamma: None,
            vega: None,
            theta: None,
            rho: None,
            underlying_price: None,
            underlying_index: "BTC-USD".to_string(),
            timestamp: ts,
            local_timestamp: ts,
        };

        let instrument_id = InstrumentId::from("BTC-28JUN24-70000-C.DERIBIT");
        let greeks = parse_option_summary_msg(&msg, instrument_id);

        // Absent greeks default to 0.0; absent IVs, underlying, and open interest stay None.
        assert_eq!(greeks.greeks.delta, 0.0);
        assert_eq!(greeks.greeks.gamma, 0.0);
        assert_eq!(greeks.greeks.vega, 0.0);
        assert_eq!(greeks.greeks.theta, 0.0);
        assert_eq!(greeks.greeks.rho, 0.0);
        assert_eq!(greeks.mark_iv, None);
        assert_eq!(greeks.bid_iv, None);
        assert_eq!(greeks.ask_iv, None);
        assert_eq!(greeks.underlying_price, None);
        assert_eq!(greeks.open_interest, None);
    }

    #[rstest]
    fn test_parse_derivative_ticker_funding_rate() {
        let json_data = load_test_json("derivative_ticker.json");
        let msg: DerivativeTickerMsg = serde_json::from_str(&json_data).unwrap();

        let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");

        let result = parse_derivative_ticker_msg(&msg, instrument_id).unwrap();
        assert!(result.is_some());

        let funding = result.unwrap();
        assert_eq!(funding.instrument_id, instrument_id);
        assert_eq!(funding.rate.to_string(), "-0.00001568");
        assert!(funding.ts_event.as_u64() > 0);
        assert!(funding.ts_init.as_u64() > 0);
    }

    #[rstest]
    fn test_parse_derivative_ticker_mark_price() {
        let json_data = load_test_json("derivative_ticker.json");
        let msg: DerivativeTickerMsg = serde_json::from_str(&json_data).unwrap();

        let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
        let price_precision = 2;

        let result =
            parse_derivative_ticker_mark_price(&msg, instrument_id, price_precision).unwrap();
        assert!(result.is_some());

        let mark = result.unwrap();
        assert_eq!(mark.instrument_id, instrument_id);
        assert_eq!(mark.value, Price::new(7987.56, price_precision));
        assert!(mark.ts_event.as_u64() > 0);
        assert!(mark.ts_init.as_u64() > 0);
    }

    #[rstest]
    fn test_parse_derivative_ticker_index_price() {
        let json_data = load_test_json("derivative_ticker.json");
        let msg: DerivativeTickerMsg = serde_json::from_str(&json_data).unwrap();

        let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
        let price_precision = 2;

        let result =
            parse_derivative_ticker_index_price(&msg, instrument_id, price_precision).unwrap();
        assert!(result.is_some());

        let index = result.unwrap();
        assert_eq!(index.instrument_id, instrument_id);
        assert_eq!(index.value, Price::new(7989.28, price_precision));
        assert!(index.ts_event.as_u64() > 0);
        assert!(index.ts_init.as_u64() > 0);
    }

    #[rstest]
    fn test_parse_derivative_ticker_missing_fields() {
        // Test with minimal data (only funding_rate, no mark/index)
        let json = r#"{
            "type": "derivative_ticker",
            "symbol": "BTC-PERPETUAL",
            "exchange": "deribit",
            "lastPrice": null,
            "openInterest": null,
            "fundingRate": 0.0001,
            "indexPrice": null,
            "markPrice": null,
            "timestamp": "2024-01-01T00:00:00.000Z",
            "localTimestamp": "2024-01-01T00:00:00.100Z"
        }"#;
        let msg: DerivativeTickerMsg = serde_json::from_str(json).unwrap();

        let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");

        let funding = parse_derivative_ticker_msg(&msg, instrument_id).unwrap();
        assert_eq!(funding.unwrap().next_funding_ns, None);

        let mark = parse_derivative_ticker_mark_price(&msg, instrument_id, 1).unwrap();
        assert!(mark.is_none());

        let index = parse_derivative_ticker_index_price(&msg, instrument_id, 1).unwrap();
        assert!(index.is_none());
    }

    #[rstest]
    fn test_parse_mexc_futures_derivative_ticker() {
        let json_data = load_test_json("mexc_futures_derivative_ticker.json");
        let msg: DerivativeTickerMsg = serde_json::from_str(&json_data).unwrap();

        let instrument_id = InstrumentId::from("BTC_USDT-PERP.MEXC");

        let funding = parse_derivative_ticker_msg(&msg, instrument_id).unwrap();
        let mark = parse_derivative_ticker_mark_price(&msg, instrument_id, 1).unwrap();
        let index = parse_derivative_ticker_index_price(&msg, instrument_id, 1).unwrap();

        assert_eq!(msg.exchange, TardisExchange::MexcFutures);
        assert_eq!(funding.unwrap().rate.to_string(), "0.0001");
        assert_eq!(mark.unwrap().value, Price::new(61235.2, 1));
        assert_eq!(index.unwrap().value, Price::new(61230.1, 1));
    }

    #[rstest]
    fn test_parse_okex_xperp_derivative_ticker() {
        let json_data = load_test_json("okex_futures_xperp_derivative_ticker.json");
        let msg: DerivativeTickerMsg = serde_json::from_str(&json_data).unwrap();

        let instrument_id = parse_instrument_id(&msg.exchange, msg.symbol);
        let funding = parse_derivative_ticker_msg(&msg, instrument_id)
            .unwrap()
            .unwrap();
        let mark = parse_derivative_ticker_mark_price(&msg, instrument_id, 1)
            .unwrap()
            .unwrap();
        let index = parse_derivative_ticker_index_price(&msg, instrument_id, 1)
            .unwrap()
            .unwrap();

        // OKX X-Perps publish no predicted rate, so the funding timestamp is the only forward
        // reference carried through normalization
        assert_eq!(msg.exchange, TardisExchange::OkexFutures);
        assert_eq!(
            instrument_id,
            InstrumentId::from("BTC-USD_UM_XPERP-310404.OKEX")
        );
        assert_eq!(funding.rate, dec!(-0.0004050736802759));
        assert_eq!(
            funding.next_funding_ns,
            Some(UnixNanos::from("2026-08-10T16:00:00Z"))
        );
        assert_eq!(funding.interval, None);
        assert_eq!(
            funding.ts_event,
            UnixNanos::from("2026-08-10T12:00:13.061Z")
        );
        assert_eq!(funding.ts_init, UnixNanos::from("2026-08-10T12:00:13.093Z"));
        assert_eq!(mark.value, Price::new(65014.7, 1));
        assert_eq!(index.value, Price::new(65066.1, 1));
    }

    #[rstest]
    fn test_parse_okex_usdc_derivative_ticker_across_index_migration() {
        let pre_json = load_test_json("okex_swap_derivative_ticker_pre_index_migration.json");
        let post_json = load_test_json("okex_swap_derivative_ticker_post_index_migration.json");
        let pre: DerivativeTickerMsg = serde_json::from_str(&pre_json).unwrap();
        let post: DerivativeTickerMsg = serde_json::from_str(&post_json).unwrap();

        let pre_id = parse_instrument_id(&pre.exchange, pre.symbol);
        let post_id = parse_instrument_id(&post.exchange, post.symbol);
        let pre_index = parse_derivative_ticker_index_price(&pre, pre_id, 1)
            .unwrap()
            .unwrap();
        let post_index = parse_derivative_ticker_index_price(&post, post_id, 1)
            .unwrap()
            .unwrap();
        let pre_funding = parse_derivative_ticker_msg(&pre, pre_id).unwrap().unwrap();
        let post_funding = parse_derivative_ticker_msg(&post, post_id)
            .unwrap()
            .unwrap();

        // Captured either side of the 2023-04-10T08:40Z index migration, which switches the index
        // feed Tardis reads from BTC-USD to BTC-USDC but leaves the contract symbol alone, so both
        // must still resolve to one instrument. The index prices are a month apart and only pin
        // each capture, they do not themselves demonstrate the switch.
        assert_eq!(pre.exchange, TardisExchange::OkexSwap);
        assert_eq!(post.exchange, TardisExchange::OkexSwap);
        assert_eq!(pre_id, InstrumentId::from("BTC-USDC-SWAP.OKEX"));
        assert_eq!(post_id, pre_id);
        assert_eq!(pre_index.value, Price::new(28379.9, 1));
        assert_eq!(post_index.value, Price::new(28525.1, 1));
        assert_eq!(pre_funding.rate, dec!(-0.0001546799749051));
        assert_eq!(post_funding.rate, dec!(0.0001309027042856));
        assert_eq!(
            pre_funding.next_funding_ns,
            Some(UnixNanos::from("2023-04-01T16:00:00Z"))
        );
        assert_eq!(
            post_funding.next_funding_ns,
            Some(UnixNanos::from("2023-05-01T16:00:00Z"))
        );
    }

    fn load_exact_decimal_messages() -> Vec<WsMessage> {
        let json_data = load_test_json("exact_decimals.json");
        serde_json::from_str(&json_data).unwrap()
    }

    #[rstest]
    fn test_parse_trade_msg_keeps_decimals_that_collapse_in_f64() {
        let messages = load_exact_decimal_messages();

        let (WsMessage::Trade(first), WsMessage::Trade(second)) = (&messages[0], &messages[1])
        else {
            panic!("Expected trade messages, was {messages:?}");
        };

        let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");

        let first_trade = parse_trade_msg(first, 9, 9, instrument_id).unwrap();
        let second_trade = parse_trade_msg(second, 9, 9, instrument_id).unwrap();

        let first_f64 = "100000000.123456789".parse::<f64>().unwrap();
        let second_f64 = "100000000.123456788".parse::<f64>().unwrap();
        assert_eq!(first_f64.to_bits(), second_f64.to_bits());
        assert_eq!(first_trade.price, Price::from("100000000.123456789"));
        assert_eq!(first_trade.size, Quantity::from("100000000.123456789"));
        assert_eq!(second_trade.price, Price::from("100000000.123456788"));
        assert_eq!(second_trade.size, Quantity::from("100000000.123456788"));
        assert_ne!(first_trade.trade_id, second_trade.trade_id);
    }

    #[rstest]
    fn test_parse_trade_msg_rounds_exact_token_half_even() {
        let messages = load_exact_decimal_messages();

        let WsMessage::Trade(msg) = &messages[2] else {
            panic!("Expected trade message, was {:?}", messages[2]);
        };

        let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");

        let trade = parse_trade_msg(msg, 2, 2, instrument_id).unwrap();

        let token_f64 = "100000000.005000001".parse::<f64>().unwrap();
        let via_f64 = Price::from_decimal_dp(Decimal::try_from(token_f64).unwrap(), 2).unwrap();
        assert_eq!(via_f64, Price::from("100000000.00"));
        assert_eq!(trade.price, Price::from("100000000.01"));
        assert_eq!(trade.size, Quantity::from("100000000.01"));
    }

    #[rstest]
    fn test_parse_book_change_msg_keeps_decimals_that_collapse_in_f64() {
        let messages = load_exact_decimal_messages();

        let WsMessage::BookChange(msg) = &messages[3] else {
            panic!("Expected book change message, was {:?}", messages[3]);
        };

        let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");

        let deltas = parse_book_change_msg_as_deltas(msg, 9, 9, instrument_id).unwrap();

        assert_eq!(deltas.deltas.len(), 2);
        assert_eq!(deltas.deltas[0].order.side, Some(OrderSide::Buy));
        assert_eq!(
            deltas.deltas[0].order.price,
            Price::from("100000000.123456789")
        );
        assert_eq!(
            deltas.deltas[0].order.size,
            Quantity::from("100000000.123456789")
        );
        assert_eq!(deltas.deltas[1].order.side, Some(OrderSide::Sell));
        assert_eq!(
            deltas.deltas[1].order.price,
            Price::from("100000000.123456788")
        );
        assert_eq!(
            deltas.deltas[1].order.size,
            Quantity::from("100000000.123456788")
        );
    }

    #[rstest]
    fn test_parse_derivative_ticker_msg_keeps_exact_tokens() {
        let messages = load_exact_decimal_messages();

        let WsMessage::DerivativeTicker(msg) = &messages[4] else {
            panic!("Expected derivative ticker message, was {:?}", messages[4]);
        };

        let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");

        let funding = parse_derivative_ticker_msg(msg, instrument_id)
            .unwrap()
            .unwrap();
        let mark = parse_derivative_ticker_mark_price(msg, instrument_id, 9)
            .unwrap()
            .unwrap();
        let index = parse_derivative_ticker_index_price(msg, instrument_id, 9)
            .unwrap()
            .unwrap();

        assert_eq!(funding.rate, dec!(0.30000000000000004));
        assert_eq!(mark.value, Price::from("100000000.123456788"));
        assert_eq!(index.value, Price::from("100000000.123456789"));
    }

    #[rstest]
    fn test_parse_book_change_msg_normalizes_float_noise_amount_to_delete() {
        let messages = load_exact_decimal_messages();

        let WsMessage::BookChange(msg) = &messages[5] else {
            panic!("Expected book change message, was {:?}", messages[5]);
        };

        let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");

        let deltas = parse_book_change_msg_as_deltas(msg, 1, 0, instrument_id).unwrap();

        assert_eq!(msg.bids[0].amount, dec!(0.0000000000000001110223024625));
        assert_eq!(deltas.deltas.len(), 1);
        assert_eq!(deltas.deltas[0].action, BookAction::Delete);
        assert_eq!(deltas.deltas[0].order.price, Price::from("7984.5"));
        assert_eq!(deltas.deltas[0].order.size, Quantity::from("0"));
    }

    #[rstest]
    fn test_parse_trade_msg_derives_trade_id_from_decimal_value() {
        let messages = load_exact_decimal_messages();

        let (WsMessage::Trade(padded), WsMessage::Trade(plain)) = (&messages[6], &messages[7])
        else {
            panic!("Expected trade messages, was {messages:?}");
        };

        let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");

        let padded_trade = parse_trade_msg(padded, 1, 0, instrument_id).unwrap();
        let plain_trade = parse_trade_msg(plain, 1, 0, instrument_id).unwrap();
        let csv_trade_id = derive_trade_id(
            ustr::Ustr::from("BTC-PERPETUAL"),
            padded_trade.ts_event.as_u64(),
            &7996.5_f64.to_string(),
            &50.0_f64.to_string(),
            "sell",
        );

        assert_eq!(padded.price.to_string(), "7996.50");
        assert_eq!(padded.amount.to_string(), "50.0");
        assert_eq!(padded_trade.trade_id, plain_trade.trade_id);
        assert_eq!(padded_trade.trade_id, csv_trade_id);
    }

    #[rstest]
    fn test_parse_book_change_msg_truncates_amounts_and_skips_invalid_price() {
        let messages = load_exact_decimal_messages();

        let WsMessage::BookChange(msg) = &messages[8] else {
            panic!("Expected book change message, was {:?}", messages[8]);
        };

        let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");

        let deltas = parse_book_change_msg_as_deltas(msg, 1, 2, instrument_id).unwrap();

        assert_eq!(deltas.deltas.len(), 2);
        assert_eq!(deltas.deltas[0].order.price, Price::from("7984.5"));
        assert_eq!(deltas.deltas[0].order.size, Quantity::from("0.12"));
        assert_eq!(deltas.deltas[1].order.price, Price::from("7984.0"));
        assert_eq!(deltas.deltas[1].order.size, Quantity::from("3.00"));
        assert_eq!(deltas.deltas[1].flags, RecordFlag::F_LAST as u8);
    }

    #[rstest]
    #[case(dec!(0.015), "0.02")]
    #[case(dec!(0.006), "0.01")]
    fn test_parse_non_zero_quantity_rounds_half_even(
        #[case] amount: Decimal,
        #[case] expected: &str,
    ) {
        let quantity = parse_non_zero_quantity(amount, 2).unwrap();

        assert_eq!(quantity, Quantity::from(expected));
    }

    #[rstest]
    #[case(dec!(0), "value was zero")]
    #[case(dec!(0.004), "value 0.004 was zero after rounding to precision 2")]
    #[case(dec!(0.005), "value 0.005 was zero after rounding to precision 2")]
    fn test_parse_non_zero_quantity_rejects_zero(#[case] amount: Decimal, #[case] expected: &str) {
        let error = parse_non_zero_quantity(amount, 2).unwrap_err();

        assert_eq!(error.to_string(), expected);
    }
}
