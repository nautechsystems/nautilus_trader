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

//! Parsers for Bybit WebSocket payloads.

use std::convert::TryFrom;

use anyhow::Context;
use nautilus_core::{datetime::NANOSECONDS_IN_MILLISECOND, nanos::UnixNanos, uuid::UUID4};
use nautilus_model::{
    data::{
        Bar, BarType, BookOrder, FundingRateUpdate, IndexPriceUpdate, MarkPriceUpdate,
        OrderBookDelta, OrderBookDeltas, QuoteTick, TradeTick, greeks::OptionGreekValues,
        option_chain::OptionGreeks,
    },
    enums::{
        AccountType, AggressorSide, BookAction, GreeksConvention, LiquiditySide, OrderSide,
        PositionSide, RecordFlag, TimeInForce, TriggerType,
    },
    events::account::state::AccountState,
    fees::{MakerTakerFeeRates, calculate_maker_taker_commission},
    identifiers::{AccountId, ClientOrderId, InstrumentId, PositionId, TradeId, VenueOrderId},
    instruments::{Instrument, any::InstrumentAny},
    reports::{FillReport, OrderStatusReport, PositionStatusReport},
    types::{
        AccountBalance, Currency, MarginBalance, Money, Price, Quantity, fixed::FIXED_PRECISION,
    },
};
use rust_decimal::{Decimal, RoundingStrategy};

use super::{
    enums::{BybitWsOperation, BybitWsPrivateChannel, BybitWsPublicChannel},
    messages::{
        BybitWsAccountExecution, BybitWsAccountExecutionFast, BybitWsAccountOrder,
        BybitWsAccountPosition, BybitWsAccountWallet, BybitWsAuthResponse, BybitWsFrame,
        BybitWsKline, BybitWsLiquidation, BybitWsOrderResponse, BybitWsOrderbookDepthMsg,
        BybitWsResponse, BybitWsSubscriptionMsg, BybitWsSubscriptionOptionMsg, BybitWsTickerLinear,
        BybitWsTickerOptionMsg, BybitWsTrade,
    },
};
use crate::{
    common::{
        consts::BYBIT_QUOTE_DEPTH,
        enums::{
            BybitOrderSide, BybitPositionSide, BybitProductType, BybitStopOrderType,
            BybitTimeInForce,
        },
        parse::{
            get_currency, is_portfolio_margin, is_price_unset, make_hedge_venue_position_id,
            parse_book_level_with_precision, parse_bybit_order_type, parse_exact_option_price,
            parse_instrument_price, parse_millis_timestamp, parse_order_report_quantity,
            parse_order_report_status, parse_order_report_trigger, parse_portfolio_margin,
            parse_price_with_precision, parse_quantity_with_precision,
        },
    },
    data_types::BybitLiquidation,
};

/// Classifies a parsed JSON value into a typed Bybit WebSocket frame.
///
/// Returns `Unknown(value)` if no specific type matches.
pub fn parse_bybit_ws_frame(value: serde_json::Value) -> BybitWsFrame {
    if let Some(op_val) = value.get("op") {
        if op_val
            .as_str()
            .is_some_and(|op| op.eq_ignore_ascii_case("auth"))
        {
            if let Ok(auth) = serde_json::from_value::<BybitWsAuthResponse>(value.clone()) {
                let is_success = auth.success.unwrap_or(false) || auth.ret_code.unwrap_or(-1) == 0;
                if is_success {
                    return BybitWsFrame::Auth(auth);
                }

                return BybitWsFrame::ErrorResponse(BybitWsResponse {
                    op: Some(auth.op),
                    topic: None,
                    success: auth.success,
                    conn_id: auth.conn_id,
                    req_id: None,
                    ret_code: auth.ret_code,
                    ret_msg: auth.ret_msg,
                });
            }

            return BybitWsFrame::ErrorResponse(malformed_auth_response());
        }

        if let Some(op_str) = op_val.as_str()
            && op_str.starts_with("order.")
        {
            return serde_json::from_value::<BybitWsOrderResponse>(value.clone()).map_or_else(
                |_| BybitWsFrame::Unknown(value),
                BybitWsFrame::OrderResponse,
            );
        }
    }

    match value.get("success").and_then(serde_json::Value::as_bool) {
        Some(_)
            if value.get("type").and_then(serde_json::Value::as_str) == Some("COMMAND_RESP") =>
        {
            return serde_json::from_value::<BybitWsSubscriptionOptionMsg>(value.clone())
                .map_or_else(
                    |_| BybitWsFrame::Unknown(value),
                    BybitWsFrame::SubscriptionOption,
                );
        }
        Some(true) => {
            return serde_json::from_value::<BybitWsSubscriptionMsg>(value.clone())
                .map_or_else(|_| BybitWsFrame::Unknown(value), BybitWsFrame::Subscription);
        }
        Some(false) => {
            return serde_json::from_value::<BybitWsResponse>(value.clone()).map_or_else(
                |_| BybitWsFrame::Unknown(value),
                BybitWsFrame::ErrorResponse,
            );
        }
        None => {}
    }

    if let Some(topic) = value.get("topic").and_then(serde_json::Value::as_str) {
        if topic.starts_with(BybitWsPublicChannel::OrderBook.as_ref()) {
            return serde_json::from_value(value.clone())
                .map_or_else(|_| BybitWsFrame::Unknown(value), BybitWsFrame::Orderbook);
        }

        if topic.contains(BybitWsPublicChannel::PublicTrade.as_ref())
            || topic.starts_with(BybitWsPublicChannel::Trade.as_ref())
        {
            return serde_json::from_value(value.clone())
                .map_or_else(|_| BybitWsFrame::Unknown(value), BybitWsFrame::Trade);
        }

        if topic.starts_with(BybitWsPublicChannel::Kline.as_ref()) {
            return serde_json::from_value(value.clone())
                .map_or_else(|_| BybitWsFrame::Unknown(value), BybitWsFrame::Kline);
        }

        if topic.starts_with(BybitWsPublicChannel::Tickers.as_ref()) {
            // Option symbols have 3+ hyphens: BTC-6JAN23-17500-C
            let is_option = value
                .get("data")
                .and_then(|d| d.get("symbol"))
                .and_then(|s| s.as_str())
                .is_some_and(|symbol| symbol.contains('-') && symbol.matches('-').count() >= 3);

            if is_option {
                return serde_json::from_value(value.clone())
                    .map_or_else(|_| BybitWsFrame::Unknown(value), BybitWsFrame::TickerOption);
            }
            return serde_json::from_value(value.clone())
                .map_or_else(|_| BybitWsFrame::Unknown(value), BybitWsFrame::TickerLinear);
        }

        if topic.starts_with(BybitWsPublicChannel::AllLiquidation.as_ref()) {
            return serde_json::from_value(value.clone())
                .map_or_else(|_| BybitWsFrame::Unknown(value), BybitWsFrame::Liquidation);
        }

        if topic.starts_with(BybitWsPrivateChannel::Order.as_ref()) {
            return serde_json::from_value(value.clone())
                .map_or_else(|_| BybitWsFrame::Unknown(value), BybitWsFrame::AccountOrder);
        }

        if topic.starts_with(BybitWsPrivateChannel::ExecutionFast.as_ref()) {
            return serde_json::from_value(value.clone()).map_or_else(
                |_| BybitWsFrame::Unknown(value),
                BybitWsFrame::AccountExecutionFast,
            );
        }

        if topic.starts_with(BybitWsPrivateChannel::Execution.as_ref()) {
            return serde_json::from_value(value.clone()).map_or_else(
                |_| BybitWsFrame::Unknown(value),
                BybitWsFrame::AccountExecution,
            );
        }

        if topic.starts_with(BybitWsPrivateChannel::Wallet.as_ref()) {
            return serde_json::from_value(value.clone()).map_or_else(
                |_| BybitWsFrame::Unknown(value),
                BybitWsFrame::AccountWallet,
            );
        }

        if topic.starts_with(BybitWsPrivateChannel::Position.as_ref()) {
            return serde_json::from_value(value.clone()).map_or_else(
                |_| BybitWsFrame::Unknown(value),
                BybitWsFrame::AccountPosition,
            );
        }
    }

    BybitWsFrame::Unknown(value)
}

fn malformed_auth_response() -> BybitWsResponse {
    BybitWsResponse {
        op: Some(BybitWsOperation::Auth),
        topic: None,
        success: Some(false),
        conn_id: None,
        req_id: None,
        ret_code: None,
        ret_msg: Some("malformed authentication response".to_string()),
    }
}

/// Parses a Bybit WebSocket topic string into its components.
///
/// # Errors
///
/// Returns an error if the topic format is invalid.
pub fn parse_topic(topic: &str) -> anyhow::Result<Vec<&str>> {
    let parts: Vec<&str> = topic.split('.').collect();
    if parts.is_empty() {
        anyhow::bail!("Invalid topic format: empty topic");
    }
    Ok(parts)
}

/// Parses a Bybit kline topic into (interval, symbol).
///
/// Topic format: "kline.{interval}.{symbol}" (e.g., "kline.5.BTCUSDT")
///
/// # Errors
///
/// Returns an error if the topic format is invalid.
pub fn parse_kline_topic(topic: &str) -> anyhow::Result<(&str, &str)> {
    let kline = BybitWsPublicChannel::Kline.as_ref();
    let parts = parse_topic(topic)?;
    if parts.len() != 3 || parts[0] != kline {
        anyhow::bail!(
            "Invalid kline topic format: expected '{kline}.{{interval}}.{{symbol}}', was '{topic}'"
        );
    }
    Ok((parts[1], parts[2]))
}

/// Parses a WebSocket trade frame into a [`TradeTick`].
pub fn parse_ws_trade_tick(
    trade: &BybitWsTrade,
    instrument: &InstrumentAny,
    ts_init: UnixNanos,
) -> anyhow::Result<TradeTick> {
    let precision = instrument.price_precision();
    let price = if matches!(instrument, InstrumentAny::CryptoOption(_)) {
        parse_exact_option_price(&trade.p, precision, "trade.p")?
    } else {
        parse_price_with_precision(&trade.p, precision, "trade.p")?
    };

    let size = parse_quantity_with_precision(&trade.v, instrument.size_precision(), "trade.v")?;
    let aggressor: AggressorSide = trade.taker_side.into();
    let trade_id = TradeId::new_checked(trade.i.as_str())
        .context("invalid trade identifier in Bybit trade message")?;
    let ts_event = parse_millis_i64(trade.t, "trade.T")?;

    TradeTick::new_checked(
        instrument.id(),
        price,
        size,
        aggressor,
        trade_id,
        ts_event,
        ts_init,
    )
    .context("failed to construct TradeTick from Bybit trade message")
}

/// Parses a WebSocket liquidation entry into a [`BybitLiquidation`].
///
/// Bybit reports the side of the liquidated position, so `Buy` maps to
/// [`PositionSide::Long`] and `Sell` maps to [`PositionSide::Short`].
///
/// # Errors
///
/// Returns an error if the side is neither `Buy` nor `Sell`, or if the price, size, or
/// timestamp cannot be parsed.
pub fn parse_ws_liquidation(
    liquidation: &BybitWsLiquidation,
    instrument: &InstrumentAny,
    ts_init: UnixNanos,
) -> anyhow::Result<BybitLiquidation> {
    let position_side = match liquidation.side {
        BybitOrderSide::Buy => PositionSide::Long,
        BybitOrderSide::Sell => PositionSide::Short,
        side @ BybitOrderSide::Unknown => {
            anyhow::bail!("Invalid liquidation side: expected Buy or Sell, was {side:?}")
        }
    };

    let bankruptcy_price = parse_price_with_precision(
        &liquidation.p,
        instrument.price_precision(),
        "liquidation.p",
    )?;
    let quantity = parse_quantity_with_precision(
        &liquidation.v,
        instrument.size_precision(),
        "liquidation.v",
    )?;
    let ts_event = parse_millis_i64(liquidation.t, "liquidation.T")?;

    Ok(BybitLiquidation::new(
        instrument.id(),
        position_side,
        bankruptcy_price,
        quantity,
        ts_event,
        ts_init,
    ))
}

/// Parses an order book depth message into [`OrderBookDeltas`].
///
/// A snapshot returns a `Clear` followed by one `Add` per level, all with `F_SNAPSHOT`.
/// An empty snapshot returns only the `Clear`.
///
/// Sizes are rounded to the instrument's size precision. An incremental level produces an
/// `Update` for a positive size or a `Delete` for a zero size at its price and side.
///
/// Each price level delta carries `F_MBP`. The final delta of each batch carries `F_LAST`.
///
/// # Errors
///
/// Returns an error if:
/// - The timestamp or a book level is invalid.
/// - The update ID or sequence is negative.
/// - A snapshot contains a level whose parsed size is zero.
/// - An incremental message contains no levels.
pub fn parse_orderbook_deltas(
    msg: &BybitWsOrderbookDepthMsg,
    instrument: &InstrumentAny,
    ts_init: UnixNanos,
) -> anyhow::Result<OrderBookDeltas> {
    let is_snapshot = msg.msg_type.eq_ignore_ascii_case("snapshot");
    let ts_event = parse_millis_i64(msg.ts, "orderbook.ts")?;
    let ts_init = if ts_init.is_zero() { ts_event } else { ts_init };

    let depth = &msg.data;
    let instrument_id = instrument.id();
    let price_precision = instrument.price_precision();
    let size_precision = instrument.size_precision();
    let exact_price = matches!(instrument, InstrumentAny::CryptoOption(_));
    let update_id = u64::try_from(depth.u)
        .context("received negative update id in Bybit order book message")?;
    let sequence = u64::try_from(depth.seq)
        .context("received negative sequence in Bybit order book message")?;

    let total_levels = depth.b.len() + depth.a.len();
    let capacity = total_levels + usize::from(is_snapshot);

    let snapshot_flag = if is_snapshot {
        RecordFlag::F_SNAPSHOT as u8
    } else {
        0
    };
    let mut deltas = Vec::with_capacity(capacity);

    if is_snapshot {
        deltas.push(OrderBookDelta::clear(
            instrument_id,
            sequence,
            ts_event,
            ts_init,
        ));
    }
    let mut processed = 0_usize;

    let mut push_level = |values: &[String], side: OrderSide| -> anyhow::Result<()> {
        let (price, size) = parse_book_level_with_precision(
            values,
            price_precision,
            size_precision,
            "orderbook",
            exact_price,
        )?;

        let action = if is_snapshot {
            BookAction::Add
        } else if size.is_zero() {
            BookAction::Delete
        } else {
            BookAction::Update
        };

        processed += 1;
        let mut flags = RecordFlag::F_MBP as u8 | snapshot_flag;

        if processed == total_levels {
            flags |= RecordFlag::F_LAST as u8;
        }

        let order = BookOrder::new(side, price, size, update_id);
        let delta = OrderBookDelta::new_checked(
            instrument_id,
            action,
            order,
            flags,
            sequence,
            ts_event,
            ts_init,
        )
        .context("failed to construct OrderBookDelta from Bybit book level")?;
        deltas.push(delta);
        Ok(())
    };

    for level in &depth.b {
        push_level(level, OrderSide::Buy)?;
    }

    for level in &depth.a {
        push_level(level, OrderSide::Sell)?;
    }

    if total_levels == 0
        && let Some(last) = deltas.last_mut()
    {
        last.flags |= RecordFlag::F_LAST as u8;
    }

    OrderBookDeltas::new_checked(instrument_id, deltas)
        .context("failed to assemble OrderBookDeltas from Bybit message")
}

/// Parses a depth-1 order book snapshot into a [`QuoteTick`].
///
/// # Errors
///
/// Returns an error if the depth or message type differs, a side is missing, or price or size data
/// is invalid.
pub fn parse_orderbook_quote(
    msg: &BybitWsOrderbookDepthMsg,
    instrument: &InstrumentAny,
    ts_init: UnixNanos,
) -> anyhow::Result<QuoteTick> {
    let (depth, _) = parse_orderbook_topic(msg.topic.as_str())?;
    anyhow::ensure!(
        depth == BYBIT_QUOTE_DEPTH && msg.msg_type == "snapshot",
        "Expected depth-1 orderbook snapshot"
    );
    let ts_event = parse_millis_i64(msg.ts, "orderbook.ts")?;
    let ts_init = if ts_init.is_zero() { ts_event } else { ts_init };
    let price_precision = instrument.price_precision();
    let size_precision = instrument.size_precision();
    let exact_price = matches!(instrument, InstrumentAny::CryptoOption(_));
    let bid = msg
        .data
        .b
        .first()
        .context("orderbook snapshot missing bid")?;
    let ask = msg
        .data
        .a
        .first()
        .context("orderbook snapshot missing ask")?;
    let (bid_price, bid_size) =
        parse_book_level_with_precision(bid, price_precision, size_precision, "bid", exact_price)?;
    let (ask_price, ask_size) =
        parse_book_level_with_precision(ask, price_precision, size_precision, "ask", exact_price)?;

    QuoteTick::new_checked(
        instrument.id(),
        bid_price,
        ask_price,
        bid_size,
        ask_size,
        ts_event,
        ts_init,
    )
    .context("failed to construct QuoteTick from Bybit order book message")
}

pub(crate) fn parse_orderbook_topic(topic: &str) -> anyhow::Result<(u32, &str)> {
    let mut parts = topic.splitn(3, '.');
    anyhow::ensure!(
        parts.next() == Some("orderbook"),
        "Invalid orderbook topic: {topic}"
    );
    let depth = parts.next().context("missing orderbook depth")?.parse()?;
    let symbol = parts
        .next()
        .filter(|s| !s.is_empty())
        .context("missing orderbook symbol")?;
    Ok((depth, symbol))
}

/// Parses an option ticker payload into a [`QuoteTick`].
pub fn parse_ticker_option_quote(
    msg: &BybitWsTickerOptionMsg,
    instrument: &InstrumentAny,
    ts_init: UnixNanos,
) -> anyhow::Result<QuoteTick> {
    let ts_event = parse_millis_i64(msg.ts, "ticker.ts")?;
    let ts_init = if ts_init.is_zero() { ts_event } else { ts_init };
    let price_precision = instrument.price_precision();
    let size_precision = instrument.size_precision();

    let data = &msg.data;
    let bid_price = parse_exact_option_price(&data.bid_price, price_precision, "ticker.bidPrice")?;
    let ask_price = parse_exact_option_price(&data.ask_price, price_precision, "ticker.askPrice")?;
    let bid_size = parse_quantity_with_precision(&data.bid_size, size_precision, "ticker.bidSize")?;
    let ask_size = parse_quantity_with_precision(&data.ask_size, size_precision, "ticker.askSize")?;

    QuoteTick::new_checked(
        instrument.id(),
        bid_price,
        ask_price,
        bid_size,
        ask_size,
        ts_event,
        ts_init,
    )
    .context("failed to construct QuoteTick from Bybit option ticker message")
}

/// Parses a linear ticker payload into a [`FundingRateUpdate`].
///
/// # Errors
///
/// Returns an error if funding rate, funding interval or next funding time fields are missing or cannot be parsed.
pub fn parse_ticker_linear_funding(
    data: &BybitWsTickerLinear,
    instrument_id: InstrumentId,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
) -> anyhow::Result<FundingRateUpdate> {
    let funding_rate_str = data
        .funding_rate
        .as_ref()
        .context("Bybit ticker missing funding_rate")?;

    if funding_rate_str.is_empty() {
        anyhow::bail!(
            "empty funding_rate for {instrument_id} (dated futures do not have funding rates)"
        );
    }

    let funding_rate = funding_rate_str
        .as_str()
        .parse::<Decimal>()
        .with_context(|| {
            format!("invalid funding_rate value '{funding_rate_str}' for {instrument_id}")
        })?;

    let funding_interval = if let Some(funding_interval_hour) = &data.funding_interval_hour {
        let funding_interval_hour = funding_interval_hour
            .as_str()
            .parse::<u16>()
            .context("invalid funding_interval_hour value")?;
        Some(
            funding_interval_hour
                .checked_mul(60)
                .ok_or_else(|| anyhow::anyhow!("funding_interval_hour out of bounds"))?,
        )
    } else {
        None
    };

    let next_funding_ns = if let Some(next_funding_time) = &data.next_funding_time {
        let next_funding_millis = next_funding_time
            .as_str()
            .parse::<i64>()
            .context("invalid next_funding_time value")?;
        Some(parse_millis_i64(next_funding_millis, "next_funding_time")?)
    } else {
        None
    };

    Ok(FundingRateUpdate::new(
        instrument_id,
        funding_rate,
        funding_interval,
        next_funding_ns,
        ts_event,
        ts_init,
    ))
}

/// Parses a linear/inverse ticker payload into a [`MarkPriceUpdate`].
///
/// # Errors
///
/// Returns an error if the `mark_price` field is missing or cannot be parsed.
pub fn parse_ticker_linear_mark_price(
    data: &BybitWsTickerLinear,
    instrument: &InstrumentAny,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
) -> anyhow::Result<MarkPriceUpdate> {
    let mark_price_str = data
        .mark_price
        .as_ref()
        .context("Bybit ticker missing mark_price")?;

    let price =
        parse_price_with_precision(mark_price_str, instrument.price_precision(), "mark_price")?;

    Ok(MarkPriceUpdate::new(
        instrument.id(),
        price,
        ts_event,
        ts_init,
    ))
}

/// Parses a linear/inverse ticker payload into an [`IndexPriceUpdate`].
///
/// # Errors
///
/// Returns an error if the `index_price` field is missing or cannot be parsed.
pub fn parse_ticker_linear_index_price(
    data: &BybitWsTickerLinear,
    instrument: &InstrumentAny,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
) -> anyhow::Result<IndexPriceUpdate> {
    let index_price_str = data
        .index_price
        .as_ref()
        .context("Bybit ticker missing index_price")?;

    let price =
        parse_price_with_precision(index_price_str, instrument.price_precision(), "index_price")?;

    Ok(IndexPriceUpdate::new(
        instrument.id(),
        price,
        ts_event,
        ts_init,
    ))
}

/// Parses an option ticker payload into a [`MarkPriceUpdate`].
///
/// # Errors
///
/// Returns an error if the `mark_price` field cannot be parsed.
pub fn parse_ticker_option_mark_price(
    msg: &BybitWsTickerOptionMsg,
    instrument: &InstrumentAny,
    ts_init: UnixNanos,
) -> anyhow::Result<MarkPriceUpdate> {
    let ts_event = parse_millis_i64(msg.ts, "ticker.ts")?;

    let price = parse_exact_option_price(&msg.data.mark_price, FIXED_PRECISION, "mark_price")?;

    Ok(MarkPriceUpdate::new(
        instrument.id(),
        price,
        ts_event,
        ts_init,
    ))
}

/// Parses an option ticker payload into an [`IndexPriceUpdate`].
///
/// # Errors
///
/// Returns an error if the `index_price` field cannot be parsed.
pub fn parse_ticker_option_index_price(
    msg: &BybitWsTickerOptionMsg,
    instrument: &InstrumentAny,
    ts_init: UnixNanos,
) -> anyhow::Result<IndexPriceUpdate> {
    let ts_event = parse_millis_i64(msg.ts, "ticker.ts")?;

    let price = parse_exact_option_price(&msg.data.index_price, FIXED_PRECISION, "index_price")?;

    Ok(IndexPriceUpdate::new(
        instrument.id(),
        price,
        ts_event,
        ts_init,
    ))
}

/// Parses an option ticker payload into [`OptionGreeks`].
///
/// # Errors
///
/// Returns an error if any of the greek fields cannot be parsed as f64.
pub fn parse_ticker_option_greeks(
    msg: &BybitWsTickerOptionMsg,
    instrument: &InstrumentAny,
    ts_init: UnixNanos,
) -> anyhow::Result<OptionGreeks> {
    let ts_event = parse_millis_i64(msg.ts, "ticker.ts")?;

    let delta: f64 = msg.data.delta.parse().context("invalid delta")?;
    let gamma: f64 = msg.data.gamma.parse().context("invalid gamma")?;
    let vega: f64 = msg.data.vega.parse().context("invalid vega")?;
    let theta: f64 = msg.data.theta.parse().context("invalid theta")?;

    let bid_iv: f64 = msg.data.bid_iv.parse().context("invalid bid_iv")?;
    let ask_iv: f64 = msg.data.ask_iv.parse().context("invalid ask_iv")?;
    let mark_iv: f64 = msg
        .data
        .mark_price_iv
        .parse()
        .context("invalid mark_price_iv")?;
    let underlying_price: f64 = msg
        .data
        .underlying_price
        .parse()
        .context("invalid underlying_price")?;
    let open_interest: f64 = msg
        .data
        .open_interest
        .parse()
        .context("invalid open_interest")?;

    Ok(OptionGreeks {
        instrument_id: instrument.id(),
        convention: GreeksConvention::BlackScholes,
        greeks: OptionGreekValues {
            delta,
            gamma,
            vega,
            theta,
            rho: 0.0, // Bybit doesn't provide rho
        },
        mark_iv: Some(mark_iv),
        bid_iv: Some(bid_iv),
        ask_iv: Some(ask_iv),
        underlying_price: Some(underlying_price),
        open_interest: Some(open_interest),
        ts_event,
        ts_init,
    })
}

pub(crate) fn parse_millis_i64(value: i64, field: &str) -> anyhow::Result<UnixNanos> {
    if value < 0 {
        Err(anyhow::anyhow!("{field} must be non-negative, was {value}"))
    } else {
        let nanos = (value as u64)
            .checked_mul(NANOSECONDS_IN_MILLISECOND)
            .ok_or_else(|| anyhow::anyhow!("millisecond timestamp overflowed"))?;
        Ok(UnixNanos::from(nanos))
    }
}

/// Parses a WebSocket kline payload into a [`Bar`].
///
/// # Errors
///
/// Returns an error if price or volume fields cannot be parsed or if the bar cannot be constructed.
pub fn parse_ws_kline_bar(
    kline: &BybitWsKline,
    instrument: &InstrumentAny,
    bar_type: BarType,
    timestamp_on_close: bool,
    ts_init: UnixNanos,
) -> anyhow::Result<Bar> {
    let price_precision = instrument.price_precision();
    let size_precision = instrument.size_precision();

    let open = parse_price_with_precision(&kline.open, price_precision, "kline.open")?;
    let high = parse_price_with_precision(&kline.high, price_precision, "kline.high")?;
    let low = parse_price_with_precision(&kline.low, price_precision, "kline.low")?;
    let close = parse_price_with_precision(&kline.close, price_precision, "kline.close")?;
    let volume = parse_quantity_with_precision(&kline.volume, size_precision, "kline.volume")?;

    let ts_open = parse_millis_i64(kline.start, "kline.start")?;
    let interval_ns = bar_type.spec().timedelta().as_nanos();
    let interval_ns = u64::try_from(interval_ns)
        .context("bar interval overflowed the u64 range for nanoseconds")?;
    let ts_close = ts_open
        .as_u64()
        .checked_add(interval_ns)
        .map(UnixNanos::from)
        .context("bar timestamp overflowed when adjusting to close time")?;

    let ts_event = if timestamp_on_close {
        ts_close
    } else {
        ts_open
    };
    let ts_init = if ts_init.is_zero() { ts_close } else { ts_init };

    Bar::new_checked(bar_type, open, high, low, close, volume, ts_event, ts_init)
        .context("failed to construct Bar from Bybit WebSocket kline")
}

/// Parses a WebSocket account order payload into an [`OrderStatusReport`].
///
/// # Errors
///
/// Returns an error if price or quantity fields cannot be parsed or timestamps are invalid.
pub fn parse_ws_order_status_report(
    order: &BybitWsAccountOrder,
    instrument: &InstrumentAny,
    account_id: AccountId,
    ts_init: UnixNanos,
) -> anyhow::Result<OrderStatusReport> {
    let instrument_id = instrument.id();
    let venue_order_id = VenueOrderId::new(order.order_id);
    let order_side: Option<OrderSide> = order.side.into();

    let spot_stop = order.stop_order_type == BybitStopOrderType::Stop && order.category.is_spot();
    let (trigger_price, direction) = parse_order_report_trigger(
        instrument,
        spot_stop,
        order.order_type,
        order.side,
        order.trigger_direction,
        &order.trigger_price,
        &order.last_price_on_created,
        None,
    )?;
    let order_type = parse_bybit_order_type(
        order.order_type,
        order.stop_order_type,
        direction,
        order.side,
    );

    let time_in_force: TimeInForce = match order.time_in_force {
        BybitTimeInForce::Gtc => TimeInForce::Gtc,
        BybitTimeInForce::Ioc => TimeInForce::Ioc,
        BybitTimeInForce::Fok => TimeInForce::Fok,
        BybitTimeInForce::PostOnly | BybitTimeInForce::Rpi => TimeInForce::Gtc,
    };

    let filled_qty = parse_quantity_with_precision(
        &order.cum_exec_qty,
        instrument.size_precision(),
        "order.cumExecQty",
    )?;
    let quantity = parse_order_report_quantity(
        &order.qty,
        instrument.size_precision(),
        order.market_unit,
        order.order_status,
        filled_qty,
    )?;

    let order_status = parse_order_report_status(
        order.order_status,
        order_type,
        spot_stop,
        filled_qty,
        order.reject_reason.as_str(),
    );

    let ts_accepted = parse_millis_timestamp(&order.created_time, "order.createdTime")?;
    let ts_last = parse_millis_timestamp(&order.updated_time, "order.updatedTime")?;

    let mut report = OrderStatusReport::new(
        account_id,
        instrument_id,
        None,
        venue_order_id,
        order_side,
        order_type,
        time_in_force,
        order_status,
        quantity,
        filled_qty,
        ts_accepted,
        ts_last,
        ts_init,
        Some(UUID4::new()),
    );

    if !order.order_link_id.is_empty() {
        report = report.with_client_order_id(ClientOrderId::new(order.order_link_id));
    }

    if !is_price_unset(&order.price) {
        let price = parse_instrument_price(&order.price, instrument, "order.price")?;
        report = report.with_price(price);
    }

    if !is_price_unset(&order.avg_price) {
        let avg_px = order.avg_price.parse::<Decimal>().with_context(|| {
            format!("Failed to parse avg_price='{}' as Decimal", order.avg_price)
        })?;
        report = report.with_avg_px(avg_px);
    }

    if let Some(trigger_price) = trigger_price {
        report = report.with_trigger_price(trigger_price);

        // Set trigger_type for conditional orders
        let trigger_type: TriggerType = order.trigger_by.into();
        report = report.with_trigger_type(trigger_type);
    }

    if let Some(venue_position_id) = make_hedge_venue_position_id(instrument_id, order.position_idx)
    {
        report = report.with_venue_position_id(venue_position_id);
    }

    if order.reduce_only {
        report = report.with_reduce_only(true);
    }

    if matches!(
        order.time_in_force,
        BybitTimeInForce::PostOnly | BybitTimeInForce::Rpi
    ) {
        report = report.with_post_only(true);
    }

    if !order.reject_reason.is_empty() {
        report = report.with_cancel_reason(order.reject_reason.to_string());
    }

    Ok(report)
}

/// Parses a WebSocket account execution payload into a [`FillReport`].
///
/// # Errors
///
/// Returns an error if price or quantity fields cannot be parsed or timestamps are invalid.
pub fn parse_ws_fill_report(
    execution: &BybitWsAccountExecution,
    account_id: AccountId,
    instrument: &InstrumentAny,
    ts_init: UnixNanos,
) -> anyhow::Result<FillReport> {
    let instrument_id = instrument.id();
    let venue_order_id = VenueOrderId::new(execution.order_id);
    let trade_id = TradeId::new_checked(execution.exec_id.as_str())
        .context("invalid execId in Bybit WebSocket execution payload")?;

    let order_side = OrderSide::try_from(execution.side)?;
    let last_qty = parse_quantity_with_precision(
        &execution.exec_qty,
        instrument.size_precision(),
        "execution.execQty",
    )?;
    let last_px = parse_instrument_price(&execution.exec_price, instrument, "execution.execPrice")?;

    let liquidity_side = if execution.is_maker {
        LiquiditySide::Maker
    } else {
        LiquiditySide::Taker
    };

    let fee_decimal: Decimal = execution
        .exec_fee
        .parse()
        .with_context(|| format!("Failed to parse execFee='{}'", execution.exec_fee))?;

    let commission_currency = get_currency(&execution.fee_currency);
    let commission = Money::from_decimal(fee_decimal, commission_currency).with_context(|| {
        format!(
            "Failed to create commission from execFee='{}'",
            execution.exec_fee
        )
    })?;
    let ts_event = parse_millis_timestamp(&execution.exec_time, "execution.execTime")?;

    let client_order_id = if execution.order_link_id.is_empty() {
        None
    } else {
        Some(ClientOrderId::new(execution.order_link_id))
    };

    Ok(FillReport::new(
        account_id,
        instrument_id,
        venue_order_id,
        trade_id,
        order_side,
        last_qty,
        last_px,
        commission,
        liquidity_side,
        client_order_id,
        None, // venue_position_id: execution data lacks position_idx
        ts_event,
        ts_init,
        None, // report_id
    ))
}

/// Parses a fast-stream WebSocket execution payload into a [`FillReport`].
///
/// The `execution.fast` channel omits fee and exec-type fields. Commission is derived
/// from the supplied account fee rates and is not venue-authoritative. A charged Linear
/// fee rounds up at the settlement currency precision, as the venue fee does. Liquidity
/// side is derived from `isMaker`.
///
/// `client_order_id` takes precedence over the payload's `orderLinkId`. The execution client
/// supplies the identity it correlates by venue order ID for maker fills.
///
/// `venue_position_id` should be supplied for tracked hedge-mode orders so the
/// emitted report carries the long/short position identity that the standard
/// channel preserves via `OrderFilled`.
///
/// # Errors
///
/// Returns an error if:
/// - Price or quantity fields cannot be parsed or timestamps are invalid.
/// - The commission cannot be derived: `fee_rates` is `None`, the calculation fails, or
///   the execution is an Option fill, whose payload lacks the inputs required by Bybit's
///   Option fee formula.
pub fn parse_ws_fill_report_fast(
    execution: &BybitWsAccountExecutionFast,
    account_id: AccountId,
    instrument: &InstrumentAny,
    fee_rates: Option<MakerTakerFeeRates>,
    client_order_id: Option<ClientOrderId>,
    venue_position_id: Option<PositionId>,
    ts_init: UnixNanos,
) -> anyhow::Result<FillReport> {
    let instrument_id = instrument.id();
    let venue_order_id = VenueOrderId::new(execution.order_id);
    let trade_id = TradeId::new_checked(execution.exec_id.as_str())
        .context("invalid execId in Bybit WebSocket fast-execution payload")?;

    let order_side = OrderSide::try_from(execution.side)?;
    let last_qty = parse_quantity_with_precision(
        &execution.exec_qty,
        instrument.size_precision(),
        "execution.execQty",
    )?;
    let last_px = parse_price_with_precision(
        &execution.exec_price,
        instrument.price_precision(),
        "execution.execPrice",
    )?;

    let liquidity_side = if execution.is_maker {
        LiquiditySide::Maker
    } else {
        LiquiditySide::Taker
    };

    let commission = derive_fast_commission(
        execution,
        instrument,
        order_side,
        fee_rates,
        last_qty,
        last_px,
        liquidity_side,
    )
    .context("cannot derive fast-execution commission")?;
    let ts_event = parse_millis_timestamp(&execution.exec_time, "execution.execTime")?;
    let client_order_id = client_order_id.or_else(|| {
        if execution.order_link_id.is_empty() {
            None
        } else {
            Some(ClientOrderId::new(execution.order_link_id))
        }
    });

    Ok(FillReport::new(
        account_id,
        instrument_id,
        venue_order_id,
        trade_id,
        order_side,
        last_qty,
        last_px,
        commission,
        liquidity_side,
        client_order_id,
        venue_position_id,
        ts_event,
        ts_init,
        None,
    ))
}

fn derive_fast_commission(
    execution: &BybitWsAccountExecutionFast,
    instrument: &InstrumentAny,
    order_side: OrderSide,
    fee_rates: Option<MakerTakerFeeRates>,
    last_qty: Quantity,
    last_px: Price,
    liquidity_side: LiquiditySide,
) -> anyhow::Result<Money> {
    anyhow::ensure!(
        execution.category != BybitProductType::Option,
        "fast-execution payload lacks the inputs for the Option fee formula"
    );

    let rates =
        fee_rates.with_context(|| format!("no cached fee rates for {}", instrument.id()))?;

    let fee_rate = if liquidity_side == LiquiditySide::Maker {
        rates.maker
    } else {
        rates.taker
    };

    let currency = fast_commission_currency(execution, instrument, order_side, fee_rate);

    calculate_fast_commission(execution, instrument, fee_rate, last_qty, last_px, currency)
}

fn calculate_fast_commission(
    execution: &BybitWsAccountExecutionFast,
    instrument: &InstrumentAny,
    fee_rate: Decimal,
    last_qty: Quantity,
    last_px: Price,
    currency: Currency,
) -> anyhow::Result<Money> {
    if execution.category == BybitProductType::Spot {
        let base_currency = instrument
            .base_currency()
            .expect("Bybit spot instruments have a base currency");

        if currency == base_currency {
            let amount = last_qty
                .as_decimal()
                .checked_mul(fee_rate)
                .ok_or_else(|| anyhow::anyhow!("fast commission calculation overflow"))?;
            return Money::from_decimal(amount, currency).map_err(Into::into);
        }

        return calculate_maker_taker_commission(instrument, last_qty, last_px, fee_rate, None);
    }

    let settlement_currency = instrument.settlement_currency();

    // Bybit rounds a charged Linear fee up at the settlement precision
    if execution.category == BybitProductType::Linear && fee_rate > Decimal::ZERO {
        let notional = instrument.try_calculate_notional_value(last_qty, last_px, None)?;
        let amount = notional
            .as_decimal()
            .abs()
            .checked_mul(fee_rate)
            .ok_or_else(|| anyhow::anyhow!("fast commission calculation overflow"))?
            .round_dp_with_strategy(
                u32::from(settlement_currency.precision),
                RoundingStrategy::AwayFromZero,
            );
        return Money::from_decimal(amount, settlement_currency).map_err(Into::into);
    }

    let commission =
        calculate_maker_taker_commission(instrument, last_qty, last_px, fee_rate, None)?;
    Money::from_decimal(commission.as_decimal(), settlement_currency).map_err(Into::into)
}

fn fast_commission_currency(
    execution: &BybitWsAccountExecutionFast,
    instrument: &InstrumentAny,
    order_side: OrderSide,
    fee_rate: Decimal,
) -> Currency {
    if execution.category != BybitProductType::Spot {
        return instrument.settlement_currency();
    }

    let is_rebate = execution.is_maker && fee_rate < Decimal::ZERO;
    let use_base = matches!(
        (order_side, is_rebate),
        (OrderSide::Buy, false) | (OrderSide::Sell, true)
    );

    if use_base {
        instrument
            .base_currency()
            .expect("Bybit spot instruments have a base currency")
    } else {
        instrument.quote_currency()
    }
}

/// Parses a WebSocket account position payload into a [`PositionStatusReport`].
///
/// # Errors
///
/// Returns an error if position size or prices cannot be parsed.
pub fn parse_ws_position_status_report(
    position: &BybitWsAccountPosition,
    account_id: AccountId,
    instrument: &InstrumentAny,
    ts_init: UnixNanos,
) -> anyhow::Result<PositionStatusReport> {
    let instrument_id = instrument.id();

    // Parse absolute size as unsigned Quantity
    let quantity = parse_quantity_with_precision(
        &position.size,
        instrument.size_precision(),
        "position.size",
    )?;

    let position_side = match position.side {
        BybitPositionSide::Buy => PositionSide::Long,
        BybitPositionSide::Sell => PositionSide::Short,
        BybitPositionSide::Flat => PositionSide::Flat,
    };

    // Bybit ranks open positions 1-5 by ADL priority (5 = next to be deleveraged);
    // 0 means the account has no open position or is flat. Warn when approaching the
    // top tier so operators can react before the venue force-closes.
    if position.adl_rank_indicator >= 4 {
        log::warn!(
            "Elevated ADL risk: {} position size={} adl_rank={}",
            instrument_id,
            position.size,
            position.adl_rank_indicator,
        );
    }

    let ts_last = parse_millis_timestamp(&position.updated_time, "position.updatedTime")?;

    let venue_position_id = make_hedge_venue_position_id(instrument_id, position.position_idx);

    Ok(PositionStatusReport::new(
        account_id,
        instrument_id,
        position_side,
        quantity,
        ts_last,
        ts_init,
        None, // report_id
        venue_position_id,
        position.entry_price, // avg_px_open
    ))
}

/// Parses a WebSocket account wallet payload into an [`AccountState`].
///
/// # Errors
///
/// Returns an error if balance fields cannot be parsed.
pub fn parse_ws_account_state(
    wallet: &BybitWsAccountWallet,
    account_id: AccountId,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
) -> anyhow::Result<AccountState> {
    let mut balances = Vec::new();
    let mut margins = Vec::new();
    let portfolio_margin = is_portfolio_margin(
        wallet
            .coin
            .iter()
            .map(|coin| coin.total_position_mm.as_deref()),
    );

    for coin_data in &wallet.coin {
        let currency = get_currency(coin_data.coin.as_str());
        let total_dec = coin_data.wallet_balance - coin_data.spot_borrow;

        // Portfolio margin has no per-coin initial margin, so only spot orders lock coin balance
        let locked_dec = if portfolio_margin {
            coin_data.locked
        } else {
            coin_data.total_order_im + coin_data.total_position_im
        };

        balances.push(AccountBalance::from_total_and_locked(
            total_dec, locked_dec, currency,
        )?);

        // Portfolio margin reports margin only through the account totals
        if portfolio_margin {
            continue;
        }

        // Sum position IM (reserved by open positions) and order IM (reserved by
        // pending orders) so the reported initial margin reflects either source.
        let initial_margin_dec = coin_data.total_position_im + coin_data.total_order_im;
        let maintenance_margin_dec = match &coin_data.total_position_mm {
            Some(mm) if !mm.is_empty() => mm.parse::<Decimal>()?,
            _ => Decimal::ZERO,
        };

        if !initial_margin_dec.is_zero() || !maintenance_margin_dec.is_zero() {
            margins.push(MarginBalance::new(
                Money::from_decimal(initial_margin_dec, currency)?,
                Money::from_decimal(maintenance_margin_dec, currency)?,
                None,
            ));
        }
    }

    let mut info = None;

    if portfolio_margin {
        let (margin, portfolio_info) = parse_portfolio_margin(
            &wallet.total_initial_margin,
            &wallet.total_maintenance_margin,
            &wallet.total_available_balance,
            &wallet.account_im_rate,
            &wallet.account_mm_rate,
        )?;
        margins.extend(margin);
        info = portfolio_info;
    }

    Ok(AccountState::new(
        account_id,
        AccountType::Margin, // Bybit unified account
        balances,
        margins,
        true, // is_reported
        UUID4::new(),
        ts_event,
        ts_init,
        None, // base_currency
    )
    .with_info(info))
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use nautilus_model::{
        data::BarSpecification,
        enums::{
            AggregationSource, BarAggregation, OrderStatus, OrderType, PositionSide, PriceType,
            TriggerType,
        },
        identifiers::PositionId,
        types::{Price, Quantity},
    };
    use rstest::rstest;
    use rust_decimal_macros::dec;
    use serde_json::json;

    use super::*;
    use crate::{
        common::{
            enums::{BybitExecType, BybitOrderSide, BybitProductType, BybitStopOrderType},
            parse::{
                parse_inverse_instrument, parse_linear_instrument, parse_option_instrument,
                parse_spot_instrument,
            },
            testing::{eth_option_definition, eth_option_instrument, load_test_json},
        },
        http::models::{
            BybitInstrumentInverseResponse, BybitInstrumentLinearResponse,
            BybitInstrumentOptionResponse, BybitInstrumentSpotResponse,
        },
        websocket::messages::{
            BybitWsAccountExecutionMsg, BybitWsAccountOrderMsg, BybitWsLiquidationMsg,
            BybitWsOrderbookDepthMsg, BybitWsTickerLinearMsg, BybitWsTickerOptionMsg,
            BybitWsTradeMsg,
        },
    };

    #[rstest]
    #[case(true, vec!["tickers.BTC-26MAR27-45000-C-USDT"], vec![])]
    #[case(false, vec![], vec!["tickers.ETH-26MAR27-1400-C-USDT"])]
    #[case(true, vec!["tickers.BTC-26MAR27-45000-C-USDT"], vec!["tickers.ETH-26MAR27-1400-C-USDT"])]
    fn option_subscription_ack_routes_topic_results(
        #[case] success: bool,
        #[case] success_topics: Vec<&str>,
        #[case] fail_topics: Vec<&str>,
    ) {
        let value = json!({
            "success": success,
            "conn_id": "dckf7d5thkicd0nov6tg-vd",
            "data": { "successTopics": success_topics, "failTopics": fail_topics },
            "type": "COMMAND_RESP",
        });

        let BybitWsFrame::SubscriptionOption(response) = parse_bybit_ws_frame(value) else {
            panic!("Expected an option subscription acknowledgement");
        };

        assert_eq!(response.success, success);
        assert_eq!(response.op, None);
        assert_eq!(response.req_id, None);
        assert_eq!(response.data.success_topics, success_topics);
        assert_eq!(response.data.fail_topics, fail_topics);
    }

    #[rstest]
    fn option_subscription_ack_rejects_malformed_topic_results() {
        let value = json!({
            "success": true,
            "op": "subscribe",
            "data": { "successTopics": "tickers.BTC-26MAR27-45000-C-USDT", "failTopics": [] },
            "type": "COMMAND_RESP",
        });

        assert!(matches!(
            parse_bybit_ws_frame(value.clone()),
            BybitWsFrame::Unknown(unknown) if unknown == value,
        ));
    }

    const TS: UnixNanos = UnixNanos::new(1_700_000_000_000_000_000);

    #[rstest]
    fn auth_frame_with_unparsed_args_does_not_retain_credentials() {
        let value = serde_json::json!({
            "op": "Auth",
            "success": "no",
            "args": ["SECRETKEY12345678", "signature-secret"]
        });

        let frame = parse_bybit_ws_frame(value);
        let debug = format!("{frame:?}");

        assert!(matches!(
            frame,
            BybitWsFrame::ErrorResponse(ref response)
                if response.op == Some(BybitWsOperation::Auth)
        ));
        assert!(!debug.contains("SECRETKEY12345678"));
        assert!(!debug.contains("signature-secret"));
    }

    use ustr::Ustr;

    fn linear_instrument() -> InstrumentAny {
        let json = load_test_json("http_get_instruments_linear.json");
        let response: BybitInstrumentLinearResponse = serde_json::from_str(&json).unwrap();
        let instrument = &response.result.list[0];
        parse_linear_instrument(instrument, TS, TS).unwrap()
    }

    fn spot_instrument() -> InstrumentAny {
        let json = load_test_json("http_get_instruments_spot.json");
        let response: BybitInstrumentSpotResponse = serde_json::from_str(&json).unwrap();
        let instrument = &response.result.list[0];
        parse_spot_instrument(instrument, TS, TS).unwrap()
    }

    fn inverse_instrument() -> InstrumentAny {
        let json = load_test_json("http_get_instruments_inverse.json");
        let response: BybitInstrumentInverseResponse = serde_json::from_str(&json).unwrap();
        let instrument = &response.result.list[0];
        parse_inverse_instrument(instrument, TS, TS).unwrap()
    }

    fn option_instrument() -> InstrumentAny {
        let json = load_test_json("http_get_instruments_option.json");
        let response: BybitInstrumentOptionResponse = serde_json::from_str(&json).unwrap();
        let instrument = &response.result.list[0];
        parse_option_instrument(instrument, TS, TS).unwrap()
    }

    fn option_instrument_with_distinct_settlement() -> InstrumentAny {
        let json = load_test_json("http_get_instruments_option_symbol_id.json");
        let response: BybitInstrumentOptionResponse = serde_json::from_str(&json).unwrap();
        let instrument = &response.result.list[0];
        parse_option_instrument(instrument, TS, TS).unwrap()
    }

    #[rstest]
    fn parse_ws_trade_into_trade_tick() {
        let instrument = linear_instrument();
        let json = load_test_json("ws_public_trade.json");
        let msg: BybitWsTradeMsg = serde_json::from_str(&json).unwrap();
        let trade = &msg.data[0];

        let tick = parse_ws_trade_tick(trade, &instrument, TS).unwrap();

        assert_eq!(tick.instrument_id, instrument.id());
        assert_eq!(tick.price, instrument.make_price(27451.00));
        assert_eq!(tick.size, instrument.make_qty(0.010, None));
        assert_eq!(tick.aggressor_side, AggressorSide::Buy);
        assert_eq!(
            tick.trade_id.to_string(),
            "9dc75fca-4bdd-4773-9f78-6f5d7ab2a110"
        );
        assert_eq!(tick.ts_event, UnixNanos::new(1_709_891_679_000_000_000));
    }

    #[rstest]
    fn parse_bybit_ws_frame_routes_all_liquidation_topic() {
        let value: serde_json::Value =
            serde_json::from_str(&load_test_json("ws_all_liquidation.json")).unwrap();

        let frame = parse_bybit_ws_frame(value);

        match frame {
            BybitWsFrame::Liquidation(msg) => {
                assert_eq!(msg.topic, Ustr::from("allLiquidation.BTCUSDT"));
                assert_eq!(msg.msg_type, Ustr::from("snapshot"));
                assert_eq!(msg.ts, 1_739_502_303_204);
                assert_eq!(msg.data.len(), 2);
                assert_eq!(msg.data[0].t, 1_739_502_302_929);
                assert_eq!(msg.data[0].s, Ustr::from("BTCUSDT"));
                assert_eq!(msg.data[0].side, BybitOrderSide::Buy);
                assert_eq!(msg.data[0].v, "0.015");
                assert_eq!(msg.data[0].p, "96250.5");
                assert_eq!(msg.data[1].t, 1_739_502_303_011);
                assert_eq!(msg.data[1].s, Ustr::from("BTCUSDT"));
                assert_eq!(msg.data[1].side, BybitOrderSide::Sell);
                assert_eq!(msg.data[1].v, "1.250");
                assert_eq!(msg.data[1].p, "97410.0");
            }
            other => panic!("Expected Liquidation, found {other:?}"),
        }
    }

    #[rstest]
    #[case::buy_is_long(0, PositionSide::Long, "96250.5", "0.015", 1_739_502_302_929_000_000)]
    #[case::sell_is_short(1, PositionSide::Short, "97410.0", "1.250", 1_739_502_303_011_000_000)]
    fn parse_ws_liquidation_into_bybit_liquidation(
        #[case] index: usize,
        #[case] expected_side: PositionSide,
        #[case] expected_price: &str,
        #[case] expected_quantity: &str,
        #[case] expected_ts_event: u64,
    ) {
        let instrument = linear_instrument();
        let json = load_test_json("ws_all_liquidation.json");
        let msg: BybitWsLiquidationMsg = serde_json::from_str(&json).unwrap();

        let liquidation = parse_ws_liquidation(&msg.data[index], &instrument, TS).unwrap();

        assert_eq!(
            liquidation.instrument_id,
            InstrumentId::from("BTCUSDT-LINEAR.BYBIT")
        );
        assert_eq!(liquidation.position_side, expected_side);
        assert_eq!(liquidation.bankruptcy_price, Price::from(expected_price));
        assert_eq!(liquidation.quantity, Quantity::from(expected_quantity));
        assert_eq!(liquidation.ts_event, UnixNanos::new(expected_ts_event));
        assert_eq!(liquidation.ts_init, TS);
    }

    #[rstest]
    fn parse_ws_liquidation_rejects_unknown_side() {
        let instrument = linear_instrument();
        let mut value: serde_json::Value =
            serde_json::from_str(&load_test_json("ws_all_liquidation.json")).unwrap();
        value["data"][0]["S"] = serde_json::json!("");
        let msg: BybitWsLiquidationMsg = serde_json::from_value(value).unwrap();

        let err = parse_ws_liquidation(&msg.data[0], &instrument, TS).unwrap_err();

        assert_eq!(msg.data[0].side, BybitOrderSide::Unknown);
        assert_eq!(
            err.to_string(),
            "Invalid liquidation side: expected Buy or Sell, was Unknown"
        );
    }

    #[rstest]
    fn parse_orderbook_snapshot_into_deltas() {
        let instrument = linear_instrument();
        let json = load_test_json("ws_orderbook_snapshot.json");
        let msg: BybitWsOrderbookDepthMsg = serde_json::from_str(&json).unwrap();

        let deltas = parse_orderbook_deltas(&msg, &instrument, TS).unwrap();

        assert_eq!(deltas.instrument_id, instrument.id());
        let snapshot_flag = RecordFlag::F_SNAPSHOT as u8;
        let level_flags = snapshot_flag | RecordFlag::F_MBP as u8;
        assert_eq!(
            deltas
                .deltas
                .iter()
                .map(|delta| (delta.action, delta.flags))
                .collect::<Vec<_>>(),
            [
                (BookAction::Clear, snapshot_flag),
                (BookAction::Add, level_flags),
                (BookAction::Add, level_flags),
                (BookAction::Add, level_flags),
                (BookAction::Add, level_flags | RecordFlag::F_LAST as u8),
            ],
        );
        assert_eq!(
            deltas.deltas[1].order.price,
            instrument.make_price(27450.00)
        );
        assert_eq!(
            deltas.deltas[1].order.size,
            instrument.make_qty(0.500, None)
        );
        let last = deltas.deltas.last().unwrap();
        assert_eq!(last.order.side, OrderSide::Sell.into());
        assert_eq!(last.order.price, instrument.make_price(27451.50));
    }

    #[rstest]
    fn parse_orderbook_empty_snapshot_is_clear() {
        let instrument = linear_instrument();
        let mut msg: BybitWsOrderbookDepthMsg =
            serde_json::from_str(&load_test_json("ws_orderbook_snapshot.json")).unwrap();
        msg.data.b.clear();
        msg.data.a.clear();

        let deltas = parse_orderbook_deltas(&msg, &instrument, TS).unwrap();

        assert_eq!(deltas.deltas.len(), 1);
        assert_eq!(deltas.deltas[0].action, BookAction::Clear);
        assert_eq!(
            deltas.deltas[0].flags,
            RecordFlag::F_SNAPSHOT as u8 | RecordFlag::F_LAST as u8,
        );
    }

    #[rstest]
    #[case::zero_bid(&[0], &[])]
    #[case::zero_ask(&[], &[1])]
    #[case::all_zero(&[0, 1], &[0, 1])]
    fn parse_orderbook_snapshot_rejects_zero_size(#[case] bids: &[usize], #[case] asks: &[usize]) {
        let instrument = linear_instrument();
        let mut msg: BybitWsOrderbookDepthMsg =
            serde_json::from_str(&load_test_json("ws_orderbook_snapshot.json")).unwrap();

        for &index in bids {
            msg.data.b[index][1] = "0".to_string();
        }

        for &index in asks {
            msg.data.a[index][1] = "0".to_string();
        }

        let err = parse_orderbook_deltas(&msg, &instrument, TS).unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            "failed to construct OrderBookDelta from Bybit book level: invalid `Quantity` for 'order.size' not positive, was 0.000",
        );
    }

    #[rstest]
    fn parse_orderbook_delta_marks_actions() {
        let instrument = linear_instrument();
        let json = load_test_json("ws_orderbook_delta.json");
        let msg: BybitWsOrderbookDepthMsg = serde_json::from_str(&json).unwrap();

        let deltas = parse_orderbook_deltas(&msg, &instrument, TS).unwrap();

        assert_eq!(deltas.deltas.len(), 2);
        let bid = &deltas.deltas[0];
        assert_eq!(bid.action, BookAction::Update);
        assert_eq!(bid.order.side, OrderSide::Buy.into());
        assert_eq!(bid.order.size, instrument.make_qty(0.400, None));
        assert_eq!(bid.flags, RecordFlag::F_MBP as u8);

        let ask = &deltas.deltas[1];
        assert_eq!(ask.action, BookAction::Delete);
        assert_eq!(ask.order.side, OrderSide::Sell.into());
        assert_eq!(ask.order.size, instrument.make_qty(0.0, None));
        assert_eq!(
            ask.flags,
            RecordFlag::F_MBP as u8 | RecordFlag::F_LAST as u8,
        );
    }

    #[rstest]
    fn parse_orderbook_quote_produces_top_of_book() {
        let instrument = linear_instrument();
        let json = load_test_json("ws_orderbook_snapshot.json");
        let msg: BybitWsOrderbookDepthMsg = serde_json::from_str(&json).unwrap();

        let quote = parse_orderbook_quote(&msg, &instrument, TS).unwrap();

        assert_eq!(quote.instrument_id, instrument.id());
        assert_eq!(quote.bid_price, instrument.make_price(27450.00));
        assert_eq!(quote.bid_size, instrument.make_qty(0.500, None));
        assert_eq!(quote.ask_price, instrument.make_price(27451.00));
        assert_eq!(quote.ask_size, instrument.make_qty(0.750, None));
    }

    #[rstest]
    #[case::delta(
        "orderbook.1.BTCUSDT",
        "delta",
        false,
        false,
        "Expected depth-1 orderbook snapshot"
    )]
    #[case::depth_50(
        "orderbook.50.BTCUSDT",
        "snapshot",
        false,
        false,
        "Expected depth-1 orderbook snapshot"
    )]
    #[case::missing_bid(
        "orderbook.1.BTCUSDT",
        "snapshot",
        true,
        false,
        "orderbook snapshot missing bid"
    )]
    #[case::missing_ask(
        "orderbook.1.BTCUSDT",
        "snapshot",
        false,
        true,
        "orderbook snapshot missing ask"
    )]
    fn parse_orderbook_quote_rejects_non_top_of_book(
        #[case] topic: &str,
        #[case] msg_type: &str,
        #[case] missing_bid: bool,
        #[case] missing_ask: bool,
        #[case] expected_error: &str,
    ) {
        let instrument = linear_instrument();
        let mut msg: BybitWsOrderbookDepthMsg =
            serde_json::from_str(&load_test_json("ws_orderbook_snapshot.json")).unwrap();
        msg.topic = topic.into();
        msg.msg_type = msg_type.into();
        if missing_bid {
            msg.data.b.clear();
        }

        if missing_ask {
            msg.data.a.clear();
        }

        assert_eq!(
            parse_orderbook_quote(&msg, &instrument, TS)
                .unwrap_err()
                .to_string(),
            expected_error
        );
    }

    #[rstest]
    fn parse_option_ticker_quote_to_quote_tick() {
        let instrument = option_instrument();
        let json = load_test_json("ws_ticker_option.json");
        let msg: BybitWsTickerOptionMsg = serde_json::from_str(&json).unwrap();

        let quote = parse_ticker_option_quote(&msg, &instrument, TS).unwrap();

        assert_eq!(quote.instrument_id, instrument.id());
        assert_eq!(quote.bid_price, instrument.make_price(0.0));
        assert_eq!(quote.ask_price, instrument.make_price(10.0));
        assert_eq!(quote.bid_size, instrument.make_qty(0.0, None));
        assert_eq!(quote.ask_size, instrument.make_qty(5.1, None));
        assert_eq!(quote.ts_event, UnixNanos::new(1_672_917_511_074_000_000));
        assert_eq!(quote.ts_init, TS);
    }

    #[rstest]
    fn parse_ws_option_book_and_quote_preserve_price_steps() {
        let instrument = eth_option_instrument(TS);
        let json = load_test_json("ws_orderbook_snapshot.json");
        let mut book: BybitWsOrderbookDepthMsg = serde_json::from_str(&json).unwrap();
        book.data.b = vec![vec!["4.99".to_string(), "1.5".to_string()]];
        book.data.a = vec![vec!["5.000".to_string(), "2.2".to_string()]];
        let deltas = parse_orderbook_deltas(&book, &instrument, TS).unwrap();
        let bid = deltas.deltas[1].order;
        let ask = deltas.deltas[2].order;

        let json = load_test_json("ws_ticker_option.json");
        let mut ticker: BybitWsTickerOptionMsg = serde_json::from_str(&json).unwrap();
        ticker.data.bid_price = "4.79".to_string();
        ticker.data.ask_price = "5.1".to_string();
        ticker.data.bid_size = "1.5".to_string();
        ticker.data.ask_size = "2.2".to_string();
        let quote = parse_ticker_option_quote(&ticker, &instrument, TS).unwrap();

        assert_eq!(deltas.instrument_id, instrument.id());
        assert_eq!(deltas.deltas.len(), 3);
        assert_eq!(bid.price.as_decimal(), dec!(4.99));
        assert_eq!(ask.price.as_decimal(), dec!(5));
        assert_eq!(bid.price.precision, 2);
        assert_eq!(ask.price.precision, 2);
        assert_eq!(quote.instrument_id, instrument.id());
        assert_eq!(quote.bid_price.as_decimal(), dec!(4.79));
        assert_eq!(quote.ask_price.as_decimal(), dec!(5.1));
        assert_eq!(quote.bid_size.as_decimal(), dec!(1.5));
        assert_eq!(quote.ask_size.as_decimal(), dec!(2.2));
    }

    #[rstest]
    fn parse_ws_option_book_rejects_a_price_that_would_round() {
        let instrument = eth_option_instrument(TS);
        let json = load_test_json("ws_orderbook_snapshot.json");
        let mut book: BybitWsOrderbookDepthMsg = serde_json::from_str(&json).unwrap();
        book.data.b = vec![vec!["4.995".to_string(), "1.5".to_string()]];

        let result = parse_orderbook_deltas(&book, &instrument, TS);

        assert_eq!(
            result.unwrap_err().to_string(),
            "option orderbook='4.995' exceeds price precision 2"
        );
    }

    #[rstest]
    fn parse_ws_option_order_preserves_authoritative_price() {
        let instrument = eth_option_instrument(TS);
        let json = load_test_json("ws_account_order_option.json");
        let mut message: BybitWsAccountOrderMsg = serde_json::from_str(&json).unwrap();
        let order = &mut message.data[0];
        order.price = "4.795".to_string();
        order.avg_price = "4.7925".to_string();
        let account_id = AccountId::new("BYBIT-001");
        let report = parse_ws_order_status_report(order, &instrument, account_id, TS).unwrap();

        assert_eq!(report.instrument_id, instrument.id());
        assert_eq!(report.price.unwrap().as_decimal(), dec!(4.795));
        assert_eq!(report.avg_px, Some(dec!(4.7925)));
    }

    #[rstest]
    #[case::timestamp_on_open(false, 1_672_324_800_000_000_000)]
    #[case::timestamp_on_close(true, 1_672_325_100_000_000_000)]
    fn parse_ws_kline_into_bar(#[case] timestamp_on_close: bool, #[case] expected_ts_event: u64) {
        use std::num::NonZero;

        let instrument = linear_instrument();
        let json = load_test_json("ws_kline.json");
        let msg: crate::websocket::messages::BybitWsKlineMsg = serde_json::from_str(&json).unwrap();
        let kline = &msg.data[0];

        let bar_spec = BarSpecification {
            step: NonZero::new(5).unwrap(),
            aggregation: BarAggregation::Minute,
            price_type: PriceType::Last,
        };
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::External);

        let bar = parse_ws_kline_bar(kline, &instrument, bar_type, timestamp_on_close, TS).unwrap();

        assert_eq!(bar.bar_type, bar_type);
        assert_eq!(bar.open, instrument.make_price(16649.5));
        assert_eq!(bar.high, instrument.make_price(16677.0));
        assert_eq!(bar.low, instrument.make_price(16608.0));
        assert_eq!(bar.close, instrument.make_price(16677.0));
        assert_eq!(bar.volume, instrument.make_qty(2.081, None));
        assert_eq!(bar.ts_event, UnixNanos::new(expected_ts_event));
        assert_eq!(bar.ts_init, TS);
    }

    #[rstest]
    #[case::timestamp_on_open(false)]
    #[case::timestamp_on_close(true)]
    fn parse_ws_kline_zero_ts_init_falls_back_to_close(#[case] timestamp_on_close: bool) {
        use std::num::NonZero;

        let instrument = linear_instrument();
        let json = load_test_json("ws_kline.json");
        let msg: crate::websocket::messages::BybitWsKlineMsg = serde_json::from_str(&json).unwrap();
        let kline = &msg.data[0];

        let bar_spec = BarSpecification {
            step: NonZero::new(5).unwrap(),
            aggregation: BarAggregation::Minute,
            price_type: PriceType::Last,
        };
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::External);

        let bar = parse_ws_kline_bar(
            kline,
            &instrument,
            bar_type,
            timestamp_on_close,
            UnixNanos::default(),
        )
        .unwrap();

        assert_eq!(bar.ts_init, UnixNanos::new(1_672_325_100_000_000_000));
    }

    #[rstest]
    fn parse_ws_order_into_order_status_report() {
        let instrument = linear_instrument();
        let json = load_test_json("ws_account_order_filled.json");
        let msg: crate::websocket::messages::BybitWsAccountOrderMsg =
            serde_json::from_str(&json).unwrap();
        let order = &msg.data[0];
        let account_id = AccountId::new("BYBIT-001");

        let report = parse_ws_order_status_report(order, &instrument, account_id, TS).unwrap();

        assert_eq!(report.account_id, account_id);
        assert_eq!(report.instrument_id, instrument.id());
        assert_eq!(report.order_side, OrderSide::Buy.into());
        assert_eq!(report.order_type, OrderType::Limit);
        assert_eq!(report.time_in_force, TimeInForce::Gtc);
        assert_eq!(report.order_status, OrderStatus::Filled);
        assert_eq!(report.quantity, instrument.make_qty(0.100, None));
        assert_eq!(report.filled_qty, instrument.make_qty(0.100, None));
        assert_eq!(report.price, Some(instrument.make_price(30000.50)));
        assert_eq!(report.avg_px, Some(dec!(30000.50)));
        assert_eq!(
            report.client_order_id.as_ref().unwrap().to_string(),
            "test-client-order-001"
        );
        assert_eq!(
            report.ts_accepted,
            UnixNanos::new(1_672_364_262_444_000_000)
        );
        assert_eq!(report.ts_last, UnixNanos::new(1_672_364_262_457_000_000));
    }

    #[rstest]
    fn parse_ws_order_avg_price_keeps_every_digit_the_venue_sent() {
        // 28 significant digits is exactly what `Decimal` holds, and more than `f64` can:
        // routing the same string through `f64` first collapses it to 30000.500000000004.
        let raw = "30000.50000000000372529029846";
        let instrument = linear_instrument();
        let json = load_test_json("ws_account_order_filled.json");
        let mut msg: crate::websocket::messages::BybitWsAccountOrderMsg =
            serde_json::from_str(&json).unwrap();
        msg.data[0].avg_price = raw.to_string();

        let report = parse_ws_order_status_report(
            &msg.data[0],
            &instrument,
            AccountId::new("BYBIT-001"),
            TS,
        )
        .unwrap();

        let via_f64: Decimal = raw.parse::<f64>().unwrap().to_string().parse().unwrap();
        assert_eq!(report.avg_px, Some(Decimal::from_str(raw).unwrap()));
        assert_ne!(report.avg_px, Some(via_f64));
    }

    #[rstest]
    fn parse_ws_order_partially_filled_rejected_maps_to_canceled() {
        let instrument = linear_instrument();
        let json = load_test_json("ws_account_order_partially_filled_rejected.json");
        let msg: crate::websocket::messages::BybitWsAccountOrderMsg =
            serde_json::from_str(&json).unwrap();
        let order = &msg.data[0];
        let account_id = AccountId::new("BYBIT-001");

        let report = parse_ws_order_status_report(order, &instrument, account_id, TS).unwrap();

        // Verify that Bybit "Rejected" status with fills is mapped to Canceled, not Rejected
        assert_eq!(report.order_status, OrderStatus::Canceled);
        assert_eq!(report.filled_qty, instrument.make_qty(50.0, None));
        assert_eq!(
            report.client_order_id.as_ref().unwrap().to_string(),
            "O-20251001-164609-APEX-000-49"
        );
        assert_eq!(report.cancel_reason, Some("UNKNOWN".to_string()));
    }

    #[rstest]
    #[case::stop_limit(
        "Limit",
        "Buy",
        "Untriggered",
        "48620.3",
        OrderType::StopLimit,
        OrderStatus::Accepted
    )]
    #[case::stop_limit_active(
        "Limit",
        "Buy",
        "New",
        "48620.3",
        OrderType::StopLimit,
        OrderStatus::Triggered
    )]
    #[case::touched_limit(
        "Limit",
        "Sell",
        "Triggered",
        "48620.3",
        OrderType::LimitIfTouched,
        OrderStatus::Triggered
    )]
    #[case::stop_market(
        "Market",
        "Buy",
        "Triggered",
        "48620.3",
        OrderType::StopMarket,
        OrderStatus::Accepted
    )]
    #[case::touched_market(
        "Market",
        "Sell",
        "Triggered",
        "48620.3",
        OrderType::MarketIfTouched,
        OrderStatus::Accepted
    )]
    #[case::falling(
        "Limit",
        "Buy",
        "Untriggered",
        "53200.1",
        OrderType::LimitIfTouched,
        OrderStatus::Accepted
    )]
    fn parse_ws_spot_stop_report(
        #[case] wire_type: &str,
        #[case] side: &str,
        #[case] status: &str,
        #[case] creation_price: &str,
        #[case] expected_type: OrderType,
        #[case] expected_status: OrderStatus,
    ) {
        let instrument = spot_instrument();
        let mut msg: serde_json::Value =
            serde_json::from_str(&load_test_json("ws_account_order_spot.json")).unwrap();
        let order = &mut msg["data"][0];
        order["symbol"] = json!("BTCUSDT");
        order["side"] = json!(side);
        order["orderType"] = json!(wire_type);
        order["orderStatus"] = json!(status);
        order["stopOrderType"] = json!("Stop");
        order["triggerPrice"] = json!("50433.1");
        order["lastPriceOnCreated"] = json!(creation_price);

        order["price"] = if wire_type == "Limit" {
            json!("50002.1")
        } else {
            json!("0")
        };

        let msg: BybitWsAccountOrderMsg = serde_json::from_value(msg).unwrap();

        let report = parse_ws_order_status_report(
            &msg.data[0],
            &instrument,
            AccountId::new("BYBIT-001"),
            TS,
        )
        .unwrap();

        assert_eq!(report.order_type, expected_type);
        assert_eq!(report.order_status, expected_status);
        assert_eq!(report.trigger_price, Some(Price::from("50433.1")));
        assert_eq!(report.trigger_type, Some(TriggerType::Default));
    }

    #[rstest]
    #[case::order_type("UNKNOWN", "Buy", "Stop")]
    #[case::side("Limit", "", "Stop")]
    #[case::stop_type("Limit", "Buy", "UNKNOWN")]
    fn parse_ws_spot_stop_unknown_fields(
        #[case] wire_type: &str,
        #[case] side: &str,
        #[case] stop_type: &str,
    ) {
        let mut msg: serde_json::Value =
            serde_json::from_str(&load_test_json("ws_account_order_spot.json")).unwrap();
        let order = &mut msg["data"][0];
        order["side"] = json!(side);
        order["orderType"] = json!(wire_type);
        order["stopOrderType"] = json!(stop_type);
        order["triggerPrice"] = json!("50433.1");
        order["lastPriceOnCreated"] = json!("");
        let msg: BybitWsAccountOrderMsg = serde_json::from_value(msg).unwrap();

        let report = parse_ws_order_status_report(
            &msg.data[0],
            &spot_instrument(),
            AccountId::new("BYBIT-001"),
            TS,
        )
        .unwrap();

        assert_eq!(report.order_type, OrderType::Limit);
        assert_eq!(report.order_status, OrderStatus::Accepted);
        assert_eq!(report.trigger_price, Some(Price::from("50433.1")));
    }

    #[rstest]
    #[case::missing("", "Invalid Spot creation price")]
    #[case::zero("0", "Cannot determine Spot trigger direction")]
    #[case::equal("50433.1", "Cannot determine Spot trigger direction")]
    fn parse_ws_spot_stop_rejects_ambiguous_direction(
        #[case] creation_price: &str,
        #[case] expected: &str,
    ) {
        let json = load_test_json("ws_account_order_spot.json");
        let mut msg: BybitWsAccountOrderMsg = serde_json::from_str(&json).unwrap();
        let order = &mut msg.data[0];
        order.stop_order_type = BybitStopOrderType::Stop;
        order.trigger_price = "50433.1".to_string();
        order.last_price_on_created = creation_price.into();

        let error = parse_ws_order_status_report(
            order,
            &spot_instrument(),
            AccountId::new("BYBIT-001"),
            TS,
        )
        .unwrap_err();

        assert!(error.to_string().starts_with(expected), "{error}");
    }

    #[rstest]
    fn parse_ws_spot_order_omits_padded_zero_trigger() {
        let instrument = spot_instrument();
        let json = load_test_json("ws_account_order_spot.json");
        let msg: BybitWsAccountOrderMsg = serde_json::from_str(&json).unwrap();
        let account_id = AccountId::new("BYBIT-001");

        let report =
            parse_ws_order_status_report(&msg.data[0], &instrument, account_id, TS).unwrap();

        assert_eq!(report.order_type, OrderType::Limit);
        assert_eq!(report.order_status, OrderStatus::Accepted);
        assert_eq!(report.avg_px, None);
        assert_eq!(report.trigger_price, None);
        assert_eq!(report.trigger_type, None);
    }

    #[rstest]
    #[case::empty("")]
    #[case::padded_zero("0.0000")]
    fn parse_ws_order_unset_prices(#[case] unset: &str) {
        let instrument = linear_instrument();
        let json = load_test_json("ws_account_order.json");
        let mut msg: BybitWsAccountOrderMsg = serde_json::from_str(&json).unwrap();
        let order = &mut msg.data[0];
        order.price = unset.to_string();
        order.avg_price = unset.to_string();
        order.trigger_price = unset.to_string();
        let account_id = AccountId::new("BYBIT-001");

        let report = parse_ws_order_status_report(order, &instrument, account_id, TS).unwrap();

        assert_eq!(report.price, None);
        assert_eq!(report.avg_px, None);
        assert_eq!(report.trigger_price, None);
        assert_eq!(report.trigger_type, None);
    }

    #[rstest]
    fn parse_ws_order_preserves_nonzero_prices() {
        let instrument = linear_instrument();
        let json = load_test_json("ws_account_order_stop_limit.json");
        let mut msg: BybitWsAccountOrderMsg = serde_json::from_str(&json).unwrap();
        let order = &mut msg.data[0];
        order.price = "0.3".to_string();
        order.avg_price = "0.0001".to_string();
        order.trigger_price = "0.2".to_string();
        let account_id = AccountId::new("BYBIT-001");

        let report = parse_ws_order_status_report(order, &instrument, account_id, TS).unwrap();

        assert_eq!(report.price.unwrap().as_decimal(), dec!(0.3));
        assert_eq!(report.avg_px, Some(dec!(0.0001)));
        assert_eq!(report.trigger_price.unwrap().as_decimal(), dec!(0.2));
        assert_eq!(report.trigger_type, Some(TriggerType::LastPrice));
    }

    #[rstest]
    #[case::price("0.0.0", "0", "0", "order.price")]
    #[case::avg_price("0", "0.0.0", "0", "avg_price")]
    #[case::trigger_price("0", "0", "0.0.0", "order.triggerPrice")]
    fn parse_ws_order_rejects_invalid_price(
        #[case] price: &str,
        #[case] avg_price: &str,
        #[case] trigger_price: &str,
        #[case] field: &str,
    ) {
        let instrument = linear_instrument();
        let json = load_test_json("ws_account_order.json");
        let mut msg: BybitWsAccountOrderMsg = serde_json::from_str(&json).unwrap();
        let order = &mut msg.data[0];
        order.price = price.to_string();
        order.avg_price = avg_price.to_string();
        order.trigger_price = trigger_price.to_string();
        let account_id = AccountId::new("BYBIT-001");

        let error = parse_ws_order_status_report(order, &instrument, account_id, TS).unwrap_err();

        assert!(
            error
                .to_string()
                .starts_with(&format!("Failed to parse {field}='0.0.0'")),
            "{error}"
        );
    }

    #[rstest]
    fn parse_ws_order_post_only_cancel_maps_to_rejected() {
        let instrument = linear_instrument();
        let json = load_test_json("ws_account_order.json");
        let mut msg: crate::websocket::messages::BybitWsAccountOrderMsg =
            serde_json::from_str(&json).unwrap();

        let order = msg.data.first_mut().unwrap();
        order.reject_reason = Ustr::from("EC_PostOnlyWillTakeLiquidity");
        order.cum_exec_qty = "0".to_string();
        let account_id = AccountId::new("BYBIT-001");

        let report =
            parse_ws_order_status_report(&msg.data[0], &instrument, account_id, TS).unwrap();

        assert_eq!(report.order_status, OrderStatus::Rejected);
        assert_eq!(
            report.cancel_reason,
            Some("EC_PostOnlyWillTakeLiquidity".to_string())
        );
    }

    #[rstest]
    fn parse_ws_execution_into_fill_report() {
        let instrument = linear_instrument();
        let json = load_test_json("ws_account_execution.json");
        let msg: crate::websocket::messages::BybitWsAccountExecutionMsg =
            serde_json::from_str(&json).unwrap();
        let execution = &msg.data[0];
        let account_id = AccountId::new("BYBIT-001");

        let report = parse_ws_fill_report(execution, account_id, &instrument, TS).unwrap();

        assert_eq!(report.account_id, account_id);
        assert_eq!(report.instrument_id, instrument.id());
        assert_eq!(
            report.venue_order_id.to_string(),
            "9aac161b-8ed6-450d-9cab-c5cc67c21784"
        );
        assert_eq!(
            report.trade_id.to_string(),
            "0ab1bdf7-4219-438b-b30a-32ec863018f7"
        );
        assert_eq!(report.order_side, OrderSide::Sell);
        assert_eq!(report.last_qty, instrument.make_qty(0.5, None));
        assert_eq!(report.last_px, instrument.make_price(95900.1));
        assert_eq!(report.commission.as_f64(), 26.3725275);
        assert_eq!(report.commission.currency.code, "USDT");
        assert_eq!(report.liquidity_side, LiquiditySide::Taker);
        assert_eq!(
            report.client_order_id.as_ref().unwrap().to_string(),
            "test-order-link-001"
        );
        assert_eq!(report.ts_event, UnixNanos::new(1_746_270_400_353_000_000));
    }

    #[rstest]
    fn parse_ws_adl_execution_into_fill_report() {
        let instrument = linear_instrument();
        let json = load_test_json("ws_account_execution_adl.json");
        let msg: crate::websocket::messages::BybitWsAccountExecutionMsg =
            serde_json::from_str(&json).unwrap();
        let execution = &msg.data[0];
        let account_id = AccountId::new("BYBIT-001");

        assert_eq!(execution.exec_type, BybitExecType::AdlTrade);
        assert!(execution.exec_type.is_exchange_generated());
        assert!(execution.order_link_id.is_empty());

        let report = parse_ws_fill_report(execution, account_id, &instrument, TS).unwrap();

        // ADL fills carry an empty orderLinkId; client_order_id is None so the engine
        // creates the order as external from the accompanying order status report.
        assert_eq!(report.client_order_id, None);
        assert_eq!(
            report.venue_order_id.to_string(),
            "9aac161b-8ed6-450d-9cab-c5cc67c21785"
        );
        assert_eq!(report.order_side, OrderSide::Sell);
        assert_eq!(report.last_qty, instrument.make_qty(0.5, None));
        assert_eq!(report.last_px, instrument.make_price(95850.0));
        assert_eq!(report.commission.as_f64(), 0.0);
        assert_eq!(report.commission.currency.code, "USDT");
    }

    #[rstest]
    #[case::forward_split_settle("ForwardSplitSettle", BybitExecType::ForwardSplitSettle)]
    #[case::reverse_split_settle("ReverseSplitSettle", BybitExecType::ReverseSplitSettle)]
    #[case::dividend("Dividend", BybitExecType::Dividend)]
    fn parse_ws_exchange_generated_execution_into_fill_report(
        #[case] exec_type: &str,
        #[case] expected: BybitExecType,
    ) {
        let instrument = linear_instrument();
        let json = load_test_json("ws_account_execution_adl.json");
        let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
        value["data"][0]["execType"] = serde_json::json!(exec_type);
        let msg: crate::websocket::messages::BybitWsAccountExecutionMsg =
            serde_json::from_value(value).unwrap();
        let execution = &msg.data[0];
        let account_id = AccountId::new("BYBIT-001");

        assert_eq!(execution.exec_type, expected);
        assert!(execution.exec_type.is_exchange_generated());
        assert!(execution.order_link_id.is_empty());

        let report = parse_ws_fill_report(execution, account_id, &instrument, TS).unwrap();

        assert_eq!(report.client_order_id, None);
        assert_eq!(
            report.venue_order_id.to_string(),
            "9aac161b-8ed6-450d-9cab-c5cc67c21785"
        );
    }

    #[rstest]
    fn parse_ws_fill_report_venue_position_id_is_none() {
        let instrument = linear_instrument();
        let json = load_test_json("ws_account_execution.json");
        let msg: crate::websocket::messages::BybitWsAccountExecutionMsg =
            serde_json::from_str(&json).unwrap();
        let execution = &msg.data[0];
        let account_id = AccountId::new("BYBIT-001");

        let report = parse_ws_fill_report(execution, account_id, &instrument, TS).unwrap();

        assert_eq!(report.venue_position_id, None);
    }

    #[rstest]
    fn parse_ws_fill_report_uses_payload_fee_currency() {
        let instrument = linear_instrument();
        let json = load_test_json("ws_account_execution.json");
        let msg: crate::websocket::messages::BybitWsAccountExecutionMsg =
            serde_json::from_str(&json).unwrap();

        let mut execution = msg.data[0].clone();
        execution.fee_currency = Ustr::from("BTC");
        let account_id = AccountId::new("BYBIT-001");

        let report = parse_ws_fill_report(&execution, account_id, &instrument, TS).unwrap();

        assert_eq!(report.commission.currency.code, "BTC");
    }

    fn fast_execution(is_maker: bool, order_link_id: &str) -> BybitWsAccountExecutionFast {
        BybitWsAccountExecutionFast {
            category: BybitProductType::Linear,
            symbol: Ustr::from("BTCUSDT"),
            exec_id: "abc-123".to_string(),
            exec_price: "50000.0".to_string(),
            exec_qty: "0.5".to_string(),
            order_id: Ustr::from("ord-1"),
            order_link_id: Ustr::from(order_link_id),
            side: BybitOrderSide::Buy,
            exec_time: "1716800399334".to_string(),
            is_maker,
            seq: 42,
        }
    }

    #[rstest]
    // Maker fast fill: docs say orderLinkId is always empty -> client_order_id is None.
    #[case(true, "", LiquiditySide::Maker, None, dec!(2.5))]
    // Taker fast fill: orderLinkId is populated -> client_order_id is set.
    #[case(false, "link-1", LiquiditySide::Taker, Some("link-1"), dec!(15))]
    fn parse_ws_fill_report_fast_maps_is_maker_and_link_id(
        #[case] is_maker: bool,
        #[case] order_link_id: &str,
        #[case] expected_liquidity: LiquiditySide,
        #[case] expected_cid: Option<&str>,
        #[case] expected_commission: Decimal,
    ) {
        let instrument = linear_instrument();
        let exec = fast_execution(is_maker, order_link_id);
        let account_id = AccountId::new("BYBIT-001");
        let rates = MakerTakerFeeRates::new(dec!(0.0001), dec!(0.0006));

        let report =
            parse_ws_fill_report_fast(&exec, account_id, &instrument, Some(rates), None, None, TS)
                .unwrap();

        assert_eq!(report.account_id, account_id);
        assert_eq!(report.instrument_id, instrument.id());
        assert_eq!(report.venue_order_id.to_string(), "ord-1");
        assert_eq!(report.trade_id.to_string(), "abc-123");
        assert_eq!(report.order_side, OrderSide::Buy);
        assert_eq!(report.last_qty, instrument.make_qty(0.5, None));
        assert_eq!(report.last_px, instrument.make_price(50000.0));
        assert_eq!(report.commission.as_decimal(), expected_commission);
        assert_eq!(report.commission.currency.code, "USDT");
        assert_eq!(report.liquidity_side, expected_liquidity);
        assert_eq!(
            report.client_order_id.map(|c| c.to_string()),
            expected_cid.map(str::to_string),
        );
        assert_eq!(report.venue_position_id, None);
        assert_eq!(report.ts_event, UnixNanos::new(1_716_800_399_334_000_000));
    }

    #[rstest]
    #[case::charge_midpoint(false, "50000.3", dec!(0.00055), dec!(0.02750017))]
    #[case::charge_below_midpoint(false, "50000.1", dec!(0.00051), dec!(0.02550006))]
    #[case::rebate_below_midpoint(true, "50000.1", dec!(-0.00051), dec!(-0.02550005))]
    fn parse_ws_fill_report_fast_rounds_linear_charge_up(
        #[case] is_maker: bool,
        #[case] exec_price: &str,
        #[case] fee_rate: Decimal,
        #[case] expected_commission: Decimal,
    ) {
        let instrument = linear_instrument();
        let mut exec = fast_execution(is_maker, "link-1");
        exec.exec_price = exec_price.to_string();
        exec.exec_qty = "0.001".to_string();
        let account_id = AccountId::new("BYBIT-001");
        let rates = MakerTakerFeeRates::new(fee_rate, fee_rate);

        let report =
            parse_ws_fill_report_fast(&exec, account_id, &instrument, Some(rates), None, None, TS)
                .unwrap();

        assert_eq!(report.commission.as_decimal(), expected_commission);
        assert_eq!(report.commission.currency.code, "USDT");
    }

    #[rstest]
    fn parse_ws_fill_report_fast_matches_standard_linear_commission() {
        let instrument = linear_instrument();
        let json = load_test_json("ws_account_execution.json");
        let msg: crate::websocket::messages::BybitWsAccountExecutionMsg =
            serde_json::from_str(&json).unwrap();
        let standard = &msg.data[0];
        let account_id = AccountId::new("BYBIT-001");
        let standard_report = parse_ws_fill_report(standard, account_id, &instrument, TS).unwrap();
        let mut fast = fast_execution(false, "link-1");
        fast.exec_price = standard.exec_price.clone();
        fast.exec_qty = standard.exec_qty.clone();
        fast.side = standard.side;
        fast.is_maker = standard.is_maker;
        let rates = MakerTakerFeeRates::new(dec!(0.0001), dec!(0.00055));

        let report =
            parse_ws_fill_report_fast(&fast, account_id, &instrument, Some(rates), None, None, TS)
                .unwrap();

        assert_eq!(report.commission, standard_report.commission);
        assert_eq!(report.commission.as_decimal(), dec!(26.3725275));
        assert_eq!(report.commission.currency.code, "USDT");
    }

    #[rstest]
    #[case::maker_buy(BybitOrderSide::Buy, true, dec!(0.0001), "BTC", dec!(0.00005))]
    #[case::maker_sell(BybitOrderSide::Sell, true, dec!(0.0001), "USDT", dec!(2.5))]
    #[case::taker_buy(BybitOrderSide::Buy, false, dec!(0.0001), "BTC", dec!(0.0003))]
    #[case::taker_sell(BybitOrderSide::Sell, false, dec!(0.0001), "USDT", dec!(15))]
    #[case::maker_buy_rebate(BybitOrderSide::Buy, true, dec!(-0.0001), "USDT", dec!(-2.5))]
    #[case::maker_sell_rebate(BybitOrderSide::Sell, true, dec!(-0.0001), "BTC", dec!(-0.00005))]
    fn parse_ws_fill_report_fast_calculates_spot_commission(
        #[case] side: BybitOrderSide,
        #[case] is_maker: bool,
        #[case] maker_rate: Decimal,
        #[case] expected_currency: &str,
        #[case] expected_amount: Decimal,
    ) {
        let instrument = spot_instrument();
        let mut exec = fast_execution(is_maker, "link-1");
        exec.category = BybitProductType::Spot;
        exec.side = side;
        let rates = MakerTakerFeeRates::new(maker_rate, dec!(0.0006));

        let report = parse_ws_fill_report_fast(
            &exec,
            AccountId::new("BYBIT-001"),
            &instrument,
            Some(rates),
            None,
            None,
            TS,
        )
        .unwrap();

        assert_eq!(report.commission.as_decimal(), expected_amount);
        assert_eq!(report.commission.currency.code, expected_currency);
    }

    #[rstest]
    fn parse_ws_fill_report_fast_calculates_inverse_commission() {
        let instrument = inverse_instrument();
        let mut exec = fast_execution(false, "link-1");
        exec.category = BybitProductType::Inverse;
        exec.symbol = Ustr::from("BTCUSD");
        exec.exec_qty = "1000".to_string();
        exec.exec_price = "50000".to_string();
        let rates = MakerTakerFeeRates::new(dec!(0.0001), dec!(0.0006));

        let report = parse_ws_fill_report_fast(
            &exec,
            AccountId::new("BYBIT-001"),
            &instrument,
            Some(rates),
            None,
            None,
            TS,
        )
        .unwrap();

        assert_eq!(report.commission.as_decimal(), dec!(0.000012));
        assert_eq!(report.commission.currency.code, "BTC");
    }

    #[rstest]
    fn parse_ws_fill_report_fast_option_returns_error() {
        let instrument = option_instrument_with_distinct_settlement();
        let mut exec = fast_execution(false, "link-1");
        exec.category = BybitProductType::Option;
        exec.symbol = Ustr::from("BTC-30JUN25-100000-C");
        exec.exec_qty = "0.5".to_string();
        exec.exec_price = "1000".to_string();
        let rates = MakerTakerFeeRates::new(dec!(0.0001), dec!(0.0002));

        let error = parse_ws_fill_report_fast(
            &exec,
            AccountId::new("BYBIT-001"),
            &instrument,
            Some(rates),
            None,
            None,
            TS,
        )
        .unwrap_err();

        assert_eq!(
            format!("{error:#}"),
            "cannot derive fast-execution commission: \
             fast-execution payload lacks the inputs for the Option fee formula"
        );
    }

    #[rstest]
    fn parse_ws_fill_report_fast_missing_rates_returns_error() {
        let instrument = spot_instrument();
        let mut exec = fast_execution(false, "link-1");
        exec.category = BybitProductType::Spot;

        let error = parse_ws_fill_report_fast(
            &exec,
            AccountId::new("BYBIT-001"),
            &instrument,
            None,
            None,
            None,
            TS,
        )
        .unwrap_err();

        assert_eq!(
            format!("{error:#}"),
            format!(
                "cannot derive fast-execution commission: no cached fee rates for {}",
                instrument.id()
            )
        );
    }

    #[rstest]
    fn parse_ws_fill_report_fast_derivation_overflow_returns_error() {
        let instrument = linear_instrument();
        let exec = fast_execution(false, "link-1");
        let rates = MakerTakerFeeRates::new(dec!(0.0001), Decimal::MAX);

        let error = parse_ws_fill_report_fast(
            &exec,
            AccountId::new("BYBIT-001"),
            &instrument,
            Some(rates),
            None,
            None,
            TS,
        )
        .unwrap_err();

        assert!(
            format!("{error:#}").starts_with("cannot derive fast-execution commission: "),
            "unexpected error: {error:#}"
        );
    }

    #[rstest]
    fn parse_ws_fill_report_fast_preserves_venue_position_id() {
        let instrument = linear_instrument();
        let exec = fast_execution(false, "link-hedge");
        let account_id = AccountId::new("BYBIT-001");
        let venue_pid = PositionId::from("BTCUSDT-LINEAR.BYBIT-LONG");

        let report = parse_ws_fill_report_fast(
            &exec,
            account_id,
            &instrument,
            Some(MakerTakerFeeRates::new(dec!(0.0001), dec!(0.0006))),
            None,
            Some(venue_pid),
            TS,
        )
        .unwrap();

        assert_eq!(report.venue_position_id, Some(venue_pid));
    }

    #[rstest]
    fn parse_bybit_ws_frame_routes_execution_fast_topic() {
        // The fixture topic is `execution.fast` (matches the venue-doc sample),
        // which the prefix check at parse_bybit_ws_frame routes to the fast frame.
        let value: serde_json::Value =
            serde_json::from_str(&load_test_json("ws_account_execution_fast.json")).unwrap();
        let frame = parse_bybit_ws_frame(value);
        assert!(
            matches!(frame, BybitWsFrame::AccountExecutionFast(_)),
            "expected AccountExecutionFast, found {frame:?}",
        );
    }

    #[rstest]
    fn parse_bybit_ws_frame_routes_standard_execution_topic() {
        // Sanity: with the fast prefix checked first, a plain `execution.<cat>` topic
        // must still route to the standard variant (not the fast one).
        let envelope = BybitWsAccountExecutionMsg {
            topic: Ustr::from("execution.linear"),
            id: "std-1".to_string(),
            creation_time: 1_716_800_399_338,
            data: vec![],
        };
        let value = serde_json::to_value(envelope).unwrap();
        let frame = parse_bybit_ws_frame(value);
        assert!(
            matches!(frame, BybitWsFrame::AccountExecution(_)),
            "expected AccountExecution, found {frame:?}",
        );
    }

    #[rstest]
    fn parse_bybit_ws_frame_unrecognized_exec_type_still_routes_execution() {
        let json = load_test_json("ws_account_execution_adl.json");
        let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
        value["data"][0]["execType"] = serde_json::json!("StockMerger");

        let frame = parse_bybit_ws_frame(value);

        match frame {
            BybitWsFrame::AccountExecution(msg) => {
                assert_eq!(msg.data[0].exec_type, BybitExecType::Unknown);
            }
            other => panic!("Expected AccountExecution, found {other:?}"),
        }
    }

    #[rstest]
    fn parse_ws_order_status_report_venue_position_id_is_none_for_tp() {
        let instrument = linear_instrument();
        let json = load_test_json("ws_account_order_take_profit.json");
        let msg: crate::websocket::messages::BybitWsAccountOrderMsg =
            serde_json::from_str(&json).unwrap();
        let order = &msg.data[0]; // positionIdx=0
        let account_id = AccountId::new("BYBIT-001");

        let report = parse_ws_order_status_report(order, &instrument, account_id, TS).unwrap();

        assert_eq!(report.venue_position_id, None);
    }

    #[rstest]
    fn parse_ws_order_status_report_venue_position_id_for_hedge() {
        let instrument = linear_instrument();
        let json = load_test_json("ws_account_order_take_profit.json");
        let msg: crate::websocket::messages::BybitWsAccountOrderMsg =
            serde_json::from_str(&json).unwrap();
        let mut order = msg.data[0].clone();
        order.position_idx = 1;
        let account_id = AccountId::new("BYBIT-001");

        let report = parse_ws_order_status_report(&order, &instrument, account_id, TS).unwrap();

        assert_eq!(
            report.venue_position_id,
            Some(PositionId::from("BTCUSDT-LINEAR.BYBIT-LONG"))
        );
    }

    #[rstest]
    fn parse_ws_position_into_position_status_report() {
        let instrument = linear_instrument();
        let json = load_test_json("ws_account_position.json");
        let msg: crate::websocket::messages::BybitWsAccountPositionMsg =
            serde_json::from_str(&json).unwrap();
        let position = &msg.data[0];
        let account_id = AccountId::new("BYBIT-001");

        let report =
            parse_ws_position_status_report(position, account_id, &instrument, TS).unwrap();

        assert_eq!(report.account_id, account_id);
        assert_eq!(report.instrument_id, instrument.id());
        assert_eq!(report.position_side, PositionSide::Short);
        assert_eq!(report.quantity, instrument.make_qty(0.01, None));
        assert_eq!(
            report.avg_px_open,
            Some(Decimal::try_from(3641.075).unwrap())
        );
        assert_eq!(report.ts_last, UnixNanos::new(1_762_199_125_472_000_000));
        assert_eq!(report.ts_init, TS);
    }

    #[rstest]
    fn parse_ws_position_status_report_venue_position_id_for_hedge() {
        let instrument = linear_instrument();
        let json = load_test_json("ws_account_position.json");
        let msg: crate::websocket::messages::BybitWsAccountPositionMsg =
            serde_json::from_str(&json).unwrap();
        let mut position = msg.data[0].clone();
        position.position_idx = 2;
        let account_id = AccountId::new("BYBIT-001");

        let report =
            parse_ws_position_status_report(&position, account_id, &instrument, TS).unwrap();

        assert_eq!(
            report.venue_position_id,
            Some(PositionId::from("BTCUSDT-LINEAR.BYBIT-SHORT"))
        );
    }

    #[rstest]
    fn parse_ws_position_short_into_position_status_report() {
        // Create ETHUSDT instrument
        let instruments_json = load_test_json("http_get_instruments_linear.json");
        let instruments_response: crate::http::models::BybitInstrumentLinearResponse =
            serde_json::from_str(&instruments_json).unwrap();
        let eth_def = &instruments_response.result.list[1]; // ETHUSDT is second in the list
        let instrument = crate::common::parse::parse_linear_instrument(eth_def, TS, TS).unwrap();

        let json = load_test_json("ws_account_position_short.json");
        let msg: crate::websocket::messages::BybitWsAccountPositionMsg =
            serde_json::from_str(&json).unwrap();
        let position = &msg.data[0];
        let account_id = AccountId::new("BYBIT-001");

        let report =
            parse_ws_position_status_report(position, account_id, &instrument, TS).unwrap();

        assert_eq!(report.account_id, account_id);
        assert_eq!(report.instrument_id.symbol.as_str(), "ETHUSDT-LINEAR");
        assert_eq!(report.position_side, PositionSide::Short);
        assert_eq!(report.quantity, instrument.make_qty(0.01, None));
        assert_eq!(
            report.avg_px_open,
            Some(Decimal::try_from(3641.075).unwrap())
        );
        assert_eq!(report.ts_last, UnixNanos::new(1_762_199_125_472_000_000));
        assert_eq!(report.ts_init, TS);
    }

    #[rstest]
    fn parse_ws_wallet_into_account_state() {
        let json = load_test_json("ws_account_wallet.json");
        let msg: crate::websocket::messages::BybitWsAccountWalletMsg =
            serde_json::from_str(&json).unwrap();
        let wallet = &msg.data[0];
        let account_id = AccountId::new("BYBIT-001");
        let ts_event = UnixNanos::new(1_700_034_722_104_000_000);

        let state = parse_ws_account_state(wallet, account_id, ts_event, TS).unwrap();

        assert_eq!(state.account_id, account_id);
        assert_eq!(state.account_type, AccountType::Margin);
        assert_eq!(state.balances.len(), 2);
        assert!(state.is_reported);

        // Check BTC balance
        let btc_balance = &state.balances[0];
        assert_eq!(btc_balance.currency.code, "BTC");
        assert!((btc_balance.total.as_f64() - 0.00102964).abs() < 1e-8);
        assert!((btc_balance.free.as_f64() - 0.00092964).abs() < 1e-8);
        assert!((btc_balance.locked.as_f64() - 0.0001).abs() < 1e-8);

        // Check USDT balance
        let usdt_balance = &state.balances[1];
        assert_eq!(usdt_balance.currency.code, "USDT");
        assert!((usdt_balance.total.as_f64() - 9647.75537647).abs() < 1e-6);
        assert!((usdt_balance.free.as_f64() - 9519.89806037).abs() < 1e-6);
        assert!((usdt_balance.locked.as_f64() - 127.8573161).abs() < 1e-6);

        // BTC has order IM only (no position), USDT has position IM+MM (no orders).
        assert_eq!(state.margins.len(), 2);
        assert!(state.margins.iter().all(|m| m.instrument_id.is_none()));

        let btc_margin = state
            .margins
            .iter()
            .find(|m| m.currency.code == "BTC")
            .expect("BTC margin missing");
        assert!((btc_margin.initial.as_f64() - 0.0001).abs() < 1e-8);
        assert!(btc_margin.maintenance.as_f64().abs() < 1e-9);

        let usdt_margin = state
            .margins
            .iter()
            .find(|m| m.currency.code == "USDT")
            .expect("USDT margin missing");
        assert!((usdt_margin.initial.as_f64() - 127.8573161).abs() < 1e-6);
        assert!((usdt_margin.maintenance.as_f64() - 12.78573161).abs() < 1e-6);

        assert_eq!(state.ts_event, ts_event);
        assert_eq!(state.ts_init, TS);
    }

    #[rstest]
    fn parse_ws_wallet_portfolio_margin_into_account_state() {
        let json = load_test_json("ws_account_wallet_portfolio_margin.json");
        let mut msg: crate::websocket::messages::BybitWsAccountWalletMsg =
            serde_json::from_str(&json).unwrap();
        let wallet = &mut msg.data[0];
        wallet.account_im_rate = "0.0123".to_string();
        wallet.account_mm_rate = "0.0045".to_string();
        // Per-coin initial margin must not add entries beside the account totals
        wallet.coin[0].total_position_im = dec!(1.5);
        wallet.coin[0].total_order_im = dec!(0.25);
        let account_id = AccountId::new("BYBIT-001");
        let ts_event = UnixNanos::new(1_796_208_271_100_000_000);

        let state = parse_ws_account_state(wallet, account_id, ts_event, TS).unwrap();

        let expected_balance = AccountBalance::new(
            Money::from("49908.37595981 USDT"),
            Money::from("5.5 USDT"),
            Money::from("49902.87595981 USDT"),
        );

        let expected_margin = MarginBalance::new(
            Money::from_decimal_exact(dec!(4.37964126), Currency::USD()).unwrap(),
            Money::from_decimal_exact(dec!(3.64970105), Currency::USD()).unwrap(),
            None,
        );

        let expected_info = nautilus_core::Params::new(indexmap::IndexMap::from([
            (
                "total_available_balance".to_string(),
                serde_json::json!("99829.92183174"),
            ),
            ("account_im_rate".to_string(), serde_json::json!("0.0123")),
            ("account_mm_rate".to_string(), serde_json::json!("0.0045")),
        ]));

        assert_eq!(state.account_id, account_id);
        assert_eq!(state.account_type, AccountType::Margin);
        assert_eq!(state.balances, vec![expected_balance]);
        assert_eq!(state.margins, vec![expected_margin]);
        assert_eq!(state.info, Some(expected_info));
        assert!(state.is_reported);
        assert_eq!(state.base_currency, None);
        assert_eq!(state.ts_event, ts_event);
        assert_eq!(state.ts_init, TS);
    }

    #[rstest]
    fn parse_ws_wallet_regular_margin_ignores_coin_locked_and_account_totals() {
        let json = load_test_json("ws_account_wallet.json");
        let mut msg: crate::websocket::messages::BybitWsAccountWalletMsg =
            serde_json::from_str(&json).unwrap();
        let wallet = &mut msg.data[0];
        wallet.coin[0].locked = dec!(0.0005);
        let account_id = AccountId::new("BYBIT-001");

        let state = parse_ws_account_state(wallet, account_id, TS, TS).unwrap();

        let expected_margins = vec![
            MarginBalance::new(Money::from("0.0001 BTC"), Money::from("0 BTC"), None),
            MarginBalance::new(
                Money::from("127.8573161 USDT"),
                Money::from("12.78573161 USDT"),
                None,
            ),
        ];
        assert_eq!(state.balances[0].locked, Money::from("0.0001 BTC"));
        assert_eq!(state.margins, expected_margins);
        assert_eq!(state.info, None);
    }

    #[rstest]
    fn parse_ws_wallet_with_small_order_calculates_free_correctly() {
        // Regression test for issue where availableToWithdraw=0 caused all funds to appear locked
        // When a small order is placed, Bybit may report availableToWithdraw=0 due to margin calculations,
        // but totalOrderIM correctly shows only the margin locked for the order
        let json = load_test_json("ws_account_wallet_small_order.json");
        let msg: crate::websocket::messages::BybitWsAccountWalletMsg =
            serde_json::from_str(&json).unwrap();
        let wallet = &msg.data[0];
        let account_id = AccountId::new("BYBIT-UNIFIED");
        let ts_event = UnixNanos::new(1_762_960_669_000_000_000);

        let state = parse_ws_account_state(wallet, account_id, ts_event, TS).unwrap();

        assert_eq!(state.account_id, account_id);
        assert_eq!(state.balances.len(), 1);

        // Check USDT balance
        let usdt_balance = &state.balances[0];
        assert_eq!(usdt_balance.currency.code, "USDT");

        // Wallet has 51,333.82 USDT total
        assert!((usdt_balance.total.as_f64() - 51333.82543837).abs() < 1e-6);

        // Only 50.028 USDT should be locked (for the order), not all funds
        assert!((usdt_balance.locked.as_f64() - 50.028).abs() < 1e-6);

        // Free should be total - locked = 51,333.82 - 50.028 = 51,283.79
        assert!((usdt_balance.free.as_f64() - 51283.79743837).abs() < 1e-6);

        // The bug would have calculated: locked = total - availableToWithdraw = 51,333.82 - 0 = 51,333.82 (all locked!)
        // This test verifies that we now correctly use totalOrderIM instead of deriving from availableToWithdraw

        // The small order reserves 50.028 USDT of initial margin via `totalOrderIM`,
        // so the account-wide USDT margin must be populated even with no open position.
        assert_eq!(state.margins.len(), 1);
        let usdt_margin = &state.margins[0];
        assert!(usdt_margin.instrument_id.is_none());
        assert_eq!(usdt_margin.currency.code, "USDT");
        assert!((usdt_margin.initial.as_f64() - 50.028).abs() < 1e-6);
        assert!(usdt_margin.maintenance.as_f64().abs() < 1e-9);
    }

    #[rstest]
    fn parse_ticker_linear_into_funding_rate() {
        let instrument = linear_instrument();
        let json = load_test_json("ws_ticker_linear.json");
        let msg: BybitWsTickerLinearMsg = serde_json::from_str(&json).unwrap();

        let ts_event = UnixNanos::new(1_673_272_861_686_000_000);

        let funding =
            parse_ticker_linear_funding(&msg.data, instrument.id(), ts_event, TS).unwrap();

        assert_eq!(funding.instrument_id, instrument.id());
        assert_eq!(funding.rate, dec!(-0.000212)); // -0.000212
        assert_eq!(funding.interval, Some(8 * 60));
        assert_eq!(
            funding.next_funding_ns,
            Some(UnixNanos::new(1_673_280_000_000_000_000))
        );
        assert_eq!(funding.ts_event, ts_event);
        assert_eq!(funding.ts_init, TS);
    }

    #[rstest]
    fn parse_ticker_linear_into_mark_price() {
        let instrument = linear_instrument();
        let json = load_test_json("ws_ticker_linear.json");
        let msg: BybitWsTickerLinearMsg = serde_json::from_str(&json).unwrap();

        let ts_event = UnixNanos::new(1_673_272_861_686_000_000);

        let mark_price =
            parse_ticker_linear_mark_price(&msg.data, &instrument, ts_event, TS).unwrap();

        assert_eq!(mark_price.instrument_id, instrument.id());
        assert_eq!(mark_price.value, instrument.make_price(17217.33));
        assert_eq!(mark_price.ts_event, ts_event);
        assert_eq!(mark_price.ts_init, TS);
    }

    #[rstest]
    fn parse_ticker_linear_into_index_price() {
        let instrument = linear_instrument();
        let json = load_test_json("ws_ticker_linear.json");
        let msg: BybitWsTickerLinearMsg = serde_json::from_str(&json).unwrap();

        let ts_event = UnixNanos::new(1_673_272_861_686_000_000);

        let index_price =
            parse_ticker_linear_index_price(&msg.data, &instrument, ts_event, TS).unwrap();

        assert_eq!(index_price.instrument_id, instrument.id());
        assert_eq!(index_price.value, instrument.make_price(17227.36));
        assert_eq!(index_price.ts_event, ts_event);
        assert_eq!(index_price.ts_init, TS);
    }

    #[rstest]
    fn parse_ticker_option_into_mark_price() {
        let instrument = option_instrument();
        let json = load_test_json("ws_ticker_option.json");
        let msg: BybitWsTickerOptionMsg = serde_json::from_str(&json).unwrap();

        let mark_price = parse_ticker_option_mark_price(&msg, &instrument, TS).unwrap();

        assert_eq!(mark_price.instrument_id, instrument.id());
        assert_eq!(mark_price.value.as_decimal(), dec!(7.86976724));
        assert_eq!(mark_price.value.precision, FIXED_PRECISION);
        assert_eq!(mark_price.ts_init, TS);
    }

    #[rstest]
    fn parse_ticker_option_into_index_price() {
        let instrument = option_instrument();
        let json = load_test_json("ws_ticker_option.json");
        let msg: BybitWsTickerOptionMsg = serde_json::from_str(&json).unwrap();

        let index_price = parse_ticker_option_index_price(&msg, &instrument, TS).unwrap();

        assert_eq!(index_price.instrument_id, instrument.id());
        assert_eq!(index_price.value.as_decimal(), dec!(16823.73));
        assert_eq!(index_price.value.precision, FIXED_PRECISION);
        assert_eq!(index_price.ts_init, TS);
    }

    #[rstest]
    fn test_option_mark_and_index_prices_remain_exact_as_instrument_precision_changes() {
        let stepped = eth_option_instrument(TS);
        let mut scalar = eth_option_definition();
        scalar.price_filter.tick_size_step = None;
        let scalar = parse_option_instrument(&scalar, TS, TS).unwrap();
        let json = load_test_json("ws_ticker_option.json");
        let mut message: BybitWsTickerOptionMsg = serde_json::from_str(&json).unwrap();
        message.data.symbol = stepped.raw_symbol().inner();

        let mark = parse_ticker_option_mark_price(&message, &scalar, TS).unwrap();
        let index = parse_ticker_option_index_price(&message, &scalar, TS).unwrap();
        message.data.mark_price = "7.87".to_string();
        message.data.index_price = "16824".to_string();
        let refreshed_mark = parse_ticker_option_mark_price(&message, &stepped, TS).unwrap();
        let refreshed_index = parse_ticker_option_index_price(&message, &stepped, TS).unwrap();

        assert_eq!(scalar.price_precision(), 1);
        assert_eq!(stepped.price_precision(), 2);
        assert_eq!(mark.value.as_decimal(), dec!(7.86976724));
        assert_eq!(index.value.as_decimal(), dec!(16823.73));
        assert_eq!(refreshed_mark.value.as_decimal(), dec!(7.87));
        assert_eq!(refreshed_index.value.as_decimal(), dec!(16824));
        assert_eq!(mark.value.precision, refreshed_mark.value.precision);
        assert_eq!(index.value.precision, refreshed_index.value.precision);
    }

    #[rstest]
    fn parse_ticker_option_greeks_keeps_f64_domain_values() {
        let instrument = option_instrument();
        let json = load_test_json("ws_ticker_option.json");
        let mut msg: BybitWsTickerOptionMsg = serde_json::from_str(&json).unwrap();
        msg.data.bid_iv = "0.4812".to_string();

        let greeks = parse_ticker_option_greeks(&msg, &instrument, TS).unwrap();

        let expected = OptionGreeks {
            instrument_id: instrument.id(),
            convention: GreeksConvention::BlackScholes,
            greeks: OptionGreekValues {
                delta: 0.047831,
                gamma: 0.00021453,
                vega: 0.81351067,
                theta: -19.9115368,
                rho: 0.0,
            },
            mark_iv: Some(0.4896),
            bid_iv: Some(0.4812),
            ask_iv: Some(0.514),
            underlying_price: Some(16815.1),
            open_interest: Some(49.85),
            ts_event: UnixNanos::new(1_672_917_511_074_000_000),
            ts_init: TS,
        };

        assert_eq!(greeks, expected);
    }

    #[rstest]
    fn parse_ws_order_stop_market_sell_preserves_type() {
        let instrument = linear_instrument();
        let json = load_test_json("ws_account_order_stop_market.json");
        let msg: crate::websocket::messages::BybitWsAccountOrderMsg =
            serde_json::from_str(&json).unwrap();
        let order = &msg.data[0];
        let account_id = AccountId::new("BYBIT-001");

        let report = parse_ws_order_status_report(order, &instrument, account_id, TS).unwrap();

        // Verify sell StopMarket: orderType=Market + stopOrderType=Stop + triggerDirection=2 (falls to)
        assert_eq!(report.order_type, OrderType::StopMarket);
        assert_eq!(report.order_side, OrderSide::Sell.into());
        assert_eq!(report.order_status, OrderStatus::Accepted); // Untriggered maps to Accepted
        assert_eq!(report.trigger_price, Some(instrument.make_price(45000.00)));
        assert_eq!(report.trigger_type, Some(TriggerType::LastPrice));
        assert_eq!(
            report.client_order_id.as_ref().unwrap().to_string(),
            "test-client-stop-market-001"
        );
    }

    #[rstest]
    fn parse_ws_order_stop_market_buy_preserves_type() {
        let instrument = linear_instrument();
        let json = load_test_json("ws_account_order_buy_stop_market.json");
        let msg: crate::websocket::messages::BybitWsAccountOrderMsg =
            serde_json::from_str(&json).unwrap();
        let order = &msg.data[0];
        let account_id = AccountId::new("BYBIT-001");

        let report = parse_ws_order_status_report(order, &instrument, account_id, TS).unwrap();

        // Verify buy StopMarket: orderType=Market + stopOrderType=Stop + triggerDirection=1 (rises to)
        assert_eq!(report.order_type, OrderType::StopMarket);
        assert_eq!(report.order_side, OrderSide::Buy.into());
        assert_eq!(report.order_status, OrderStatus::Accepted);
        assert_eq!(report.trigger_price, Some(instrument.make_price(55000.00)));
        assert_eq!(report.trigger_type, Some(TriggerType::LastPrice));
        assert_eq!(
            report.client_order_id.as_ref().unwrap().to_string(),
            "test-client-buy-stop-market-001"
        );
    }

    #[rstest]
    fn parse_ws_order_market_if_touched_buy_preserves_type() {
        let instrument = linear_instrument();
        let json = load_test_json("ws_account_order_market_if_touched.json");
        let msg: crate::websocket::messages::BybitWsAccountOrderMsg =
            serde_json::from_str(&json).unwrap();
        let order = &msg.data[0];
        let account_id = AccountId::new("BYBIT-001");

        let report = parse_ws_order_status_report(order, &instrument, account_id, TS).unwrap();

        // Verify buy MIT: orderType=Market + stopOrderType=Stop + triggerDirection=2 (falls to)
        assert_eq!(report.order_type, OrderType::MarketIfTouched);
        assert_eq!(report.order_side, OrderSide::Buy.into());
        assert_eq!(report.order_status, OrderStatus::Accepted); // Untriggered maps to Accepted
        assert_eq!(report.trigger_price, Some(instrument.make_price(55000.00)));
        assert_eq!(report.trigger_type, Some(TriggerType::LastPrice));
        assert_eq!(
            report.client_order_id.as_ref().unwrap().to_string(),
            "test-client-mit-001"
        );
    }

    #[rstest]
    fn parse_ws_order_market_if_touched_sell_preserves_type() {
        let instrument = linear_instrument();
        let json = load_test_json("ws_account_order_sell_market_if_touched.json");
        let msg: crate::websocket::messages::BybitWsAccountOrderMsg =
            serde_json::from_str(&json).unwrap();
        let order = &msg.data[0];
        let account_id = AccountId::new("BYBIT-001");

        let report = parse_ws_order_status_report(order, &instrument, account_id, TS).unwrap();

        // Verify sell MIT: orderType=Market + stopOrderType=Stop + triggerDirection=1 (rises to)
        assert_eq!(report.order_type, OrderType::MarketIfTouched);
        assert_eq!(report.order_side, OrderSide::Sell.into());
        assert_eq!(report.order_status, OrderStatus::Accepted);
        assert_eq!(report.trigger_price, Some(instrument.make_price(55000.00)));
        assert_eq!(
            report.client_order_id.as_ref().unwrap().to_string(),
            "test-client-sell-mit-001"
        );
    }

    #[rstest]
    fn parse_ws_order_stop_limit_preserves_type() {
        let instrument = linear_instrument();
        let json = load_test_json("ws_account_order_stop_limit.json");
        let msg: crate::websocket::messages::BybitWsAccountOrderMsg =
            serde_json::from_str(&json).unwrap();
        let order = &msg.data[0];
        let account_id = AccountId::new("BYBIT-001");

        let report = parse_ws_order_status_report(order, &instrument, account_id, TS).unwrap();

        // Verify StopLimit order type is correctly parsed
        // orderType=Limit + stopOrderType=Stop + triggerDirection=2 (falls to)
        assert_eq!(report.order_type, OrderType::StopLimit);
        assert_eq!(report.order_side, OrderSide::Sell.into());
        assert_eq!(report.order_status, OrderStatus::Accepted); // Untriggered maps to Accepted
        assert_eq!(report.price, Some(instrument.make_price(44500.00)));
        assert_eq!(report.trigger_price, Some(instrument.make_price(45000.00)));
        assert_eq!(
            report.client_order_id.as_ref().unwrap().to_string(),
            "test-client-stop-limit-001"
        );
    }

    #[rstest]
    fn parse_ws_order_limit_if_touched_preserves_type() {
        let instrument = linear_instrument();
        let json = load_test_json("ws_account_order_limit_if_touched.json");
        let msg: crate::websocket::messages::BybitWsAccountOrderMsg =
            serde_json::from_str(&json).unwrap();
        let order = &msg.data[0];
        let account_id = AccountId::new("BYBIT-001");

        let report = parse_ws_order_status_report(order, &instrument, account_id, TS).unwrap();

        // Verify LimitIfTouched order type is correctly parsed
        // orderType=Limit + stopOrderType=Stop + triggerDirection=1 (rises to)
        assert_eq!(report.order_type, OrderType::LimitIfTouched);
        assert_eq!(report.order_side, OrderSide::Buy.into());
        assert_eq!(report.order_status, OrderStatus::Accepted); // Untriggered maps to Accepted
        assert_eq!(report.price, Some(instrument.make_price(55500.00)));
        assert_eq!(report.trigger_price, Some(instrument.make_price(55000.00)));
        assert_eq!(
            report.client_order_id.as_ref().unwrap().to_string(),
            "test-client-lit-001"
        );
    }

    #[rstest]
    fn parse_ws_wallet_clamps_free_to_zero_when_locked_exceeds_total() {
        // totalOrderIM (80) + totalPositionIM (40) = 120, which exceeds
        // walletBalance (100). Free balance should clamp to zero, not underflow.
        let json = load_test_json("ws_account_wallet_locked_exceeds_total.json");
        let msg: crate::websocket::messages::BybitWsAccountWalletMsg =
            serde_json::from_str(&json).unwrap();
        let wallet = &msg.data[0];
        let account_id = AccountId::new("BYBIT-UNIFIED");
        let ts_event = UnixNanos::new(1_762_960_669_000_000_000);

        let state = parse_ws_account_state(wallet, account_id, ts_event, TS).unwrap();

        let usdt_balance = &state.balances[0];
        assert_eq!(usdt_balance.currency.code, "USDT");
        assert!((usdt_balance.total.as_f64() - 100.0).abs() < 1e-6);
        // Locked is capped at total to prevent negative free balance
        assert!((usdt_balance.locked.as_f64() - 100.0).abs() < 1e-6);
        assert_eq!(usdt_balance.free.as_f64(), 0.0);
    }

    #[rstest]
    fn parse_ws_order_take_profit_maps_to_market_if_touched() {
        let instrument = linear_instrument();
        let json = load_test_json("ws_account_order_take_profit.json");
        let msg: crate::websocket::messages::BybitWsAccountOrderMsg =
            serde_json::from_str(&json).unwrap();
        let order = &msg.data[0];
        let account_id = AccountId::new("BYBIT-001");

        let report = parse_ws_order_status_report(order, &instrument, account_id, TS).unwrap();

        assert_eq!(report.order_type, OrderType::MarketIfTouched);
        assert_eq!(report.order_side, OrderSide::Sell.into());
        assert_eq!(report.trigger_price, Some(instrument.make_price(55000.00)));
        assert_eq!(report.trigger_type, Some(TriggerType::LastPrice));
        assert!(report.reduce_only);
    }

    #[rstest]
    fn parse_ws_order_stop_loss_maps_to_stop_market() {
        let instrument = linear_instrument();
        let json = load_test_json("ws_account_order_stop_loss.json");
        let msg: crate::websocket::messages::BybitWsAccountOrderMsg =
            serde_json::from_str(&json).unwrap();
        let order = &msg.data[0];
        let account_id = AccountId::new("BYBIT-001");

        let report = parse_ws_order_status_report(order, &instrument, account_id, TS).unwrap();

        assert_eq!(report.order_type, OrderType::StopMarket);
        assert_eq!(report.order_side, OrderSide::Sell.into());
        assert_eq!(report.trigger_price, Some(instrument.make_price(48000.00)));
        assert_eq!(report.trigger_type, Some(TriggerType::LastPrice));
        assert!(report.reduce_only);
    }
}
