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

//! WebSocket message parsers for converting Kraken streaming data to Nautilus domain models.

use anyhow::Context;
use jiff::Timestamp;
use nautilus_core::{UUID4, nanos::UnixNanos};
use nautilus_model::{
    data::{
        Bar, BarSpecification, BarType, BookOrder, FundingRateUpdate, MarkPriceUpdate,
        OrderBookDelta, QuoteTick, TradeTick,
    },
    enums::{
        AggregationSource, AggressorSide, BarAggregation, BookAction, LiquiditySide, OrderSide,
        OrderStatus, OrderType, PriceType, RecordFlag, TimeInForce, TriggerType,
    },
    identifiers::{AccountId, InstrumentId, TradeId},
    instruments::{Instrument, any::InstrumentAny},
    reports::{FillReport, OrderStatusReport},
    types::{Money, Price, Quantity},
};
use rust_decimal::Decimal;

use super::{
    enums::{KrakenExecType, KrakenLiquidityInd, KrakenWsOrderStatus},
    messages::{
        KrakenSpotWsMessage, KrakenWsBookData, KrakenWsBookLevel, KrakenWsDerivativesTickerData,
        KrakenWsExecutionData, KrakenWsExecutionTriggers, KrakenWsOhlcData, KrakenWsOrderResponse,
        KrakenWsTickerData, KrakenWsTradeData,
    },
};
use crate::common::{
    enums::{KrakenOrderSide, KrakenOrderType, KrakenSpotTrigger, KrakenTimeInForce},
    parse::{echoed_client_order_id, get_currency, parse_trigger_type, parse_venue_order_id},
};

/// Parses Kraken WebSocket ticker data into a Nautilus quote tick.
///
/// # Errors
///
/// Returns an error if:
/// - Bid or ask price/quantity cannot be parsed.
pub fn parse_quote_tick(
    ticker: &KrakenWsTickerData,
    instrument: &InstrumentAny,
    ts_init: UnixNanos,
) -> anyhow::Result<QuoteTick> {
    let instrument_id = instrument.id();
    let price_precision = instrument.price_precision();
    let size_precision = instrument.size_precision();

    let bid_price = Price::from_decimal_dp(ticker.bid, price_precision).with_context(|| {
        format!("Failed to construct bid Price with precision {price_precision}")
    })?;

    let bid_size =
        Quantity::from_decimal_dp(ticker.bid_qty, size_precision).with_context(|| {
            format!("Failed to construct bid Quantity with precision {size_precision}")
        })?;

    let ask_price = Price::from_decimal_dp(ticker.ask, price_precision).with_context(|| {
        format!("Failed to construct ask Price with precision {price_precision}")
    })?;

    let ask_size =
        Quantity::from_decimal_dp(ticker.ask_qty, size_precision).with_context(|| {
            format!("Failed to construct ask Quantity with precision {size_precision}")
        })?;

    let ts_event = datetime_to_nanos(ticker.timestamp, "ticker.timestamp")?;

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

/// Parses Kraken WebSocket trade data into a Nautilus trade tick.
///
/// # Errors
///
/// Returns an error if:
/// - Price or quantity cannot be parsed.
/// - Timestamp is invalid.
pub fn parse_trade_tick(
    trade: &KrakenWsTradeData,
    instrument: &InstrumentAny,
    ts_init: UnixNanos,
) -> anyhow::Result<TradeTick> {
    let instrument_id = instrument.id();
    let price_precision = instrument.price_precision();
    let size_precision = instrument.size_precision();

    let price = Price::from_decimal_dp(trade.price, price_precision)
        .with_context(|| format!("Failed to construct Price with precision {price_precision}"))?;
    let size = Quantity::from_decimal_dp(trade.qty, size_precision)
        .with_context(|| format!("Failed to construct Quantity with precision {size_precision}"))?;

    let aggressor = match trade.side {
        KrakenOrderSide::Buy => AggressorSide::Buy,
        KrakenOrderSide::Sell => AggressorSide::Sell,
    };

    let trade_id = TradeId::new_checked(trade.trade_id.to_string())?;
    let ts_event = datetime_to_nanos(trade.timestamp, "trade.timestamp")?;

    TradeTick::new_checked(
        instrument_id,
        price,
        size,
        aggressor,
        trade_id,
        ts_event,
        ts_init,
    )
    .context("Failed to construct TradeTick from Kraken WebSocket trade")
}

/// Parses Kraken WebSocket book data into Nautilus order book deltas.
///
/// Returns a vector of deltas, one for each bid and ask level.
///
/// # Errors
///
/// Returns an error if:
/// - Price or quantity cannot be parsed.
/// - Timestamp is invalid.
pub fn parse_book_deltas(
    book: &KrakenWsBookData,
    instrument: &InstrumentAny,
    sequence: u64,
    is_snapshot: bool,
    ts_init: UnixNanos,
) -> anyhow::Result<Vec<OrderBookDelta>> {
    let instrument_id = instrument.id();
    let price_precision = instrument.price_precision();
    let size_precision = instrument.size_precision();

    let ts_event = datetime_to_nanos(book.timestamp, "book.timestamp")?;

    let mut current_sequence = sequence;
    let mut deltas = Vec::new();
    if is_snapshot {
        deltas.push(OrderBookDelta::clear(
            instrument_id,
            current_sequence,
            ts_event,
            ts_init,
        ));
        current_sequence += 1;
    }

    if let Some(ref bids) = book.bids {
        parse_book_side_levels(
            bids,
            OrderSide::Buy,
            is_snapshot,
            instrument_id,
            price_precision,
            size_precision,
            ts_event,
            ts_init,
            &mut current_sequence,
            &mut deltas,
        )?;
    }

    if let Some(ref asks) = book.asks {
        parse_book_side_levels(
            asks,
            OrderSide::Sell,
            is_snapshot,
            instrument_id,
            price_precision,
            size_precision,
            ts_event,
            ts_init,
            &mut current_sequence,
            &mut deltas,
        )?;
    }

    if let Some(last) = deltas.last_mut() {
        last.flags |= RecordFlag::F_LAST as u8;
    }

    Ok(deltas)
}

#[expect(clippy::too_many_arguments)]
fn parse_book_side_levels(
    levels: &[KrakenWsBookLevel],
    side: OrderSide,
    is_snapshot: bool,
    instrument_id: InstrumentId,
    price_precision: u8,
    size_precision: u8,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
    current_sequence: &mut u64,
    deltas: &mut Vec<OrderBookDelta>,
) -> anyhow::Result<()> {
    for level in levels {
        let Some(delta) = parse_book_level(
            level,
            side,
            is_snapshot,
            instrument_id,
            price_precision,
            size_precision,
            *current_sequence,
            ts_event,
            ts_init,
        )?
        else {
            continue;
        };

        deltas.push(delta);
        *current_sequence += 1;
    }

    Ok(())
}

#[expect(clippy::too_many_arguments)]
fn parse_book_level(
    level: &KrakenWsBookLevel,
    side: OrderSide,
    is_snapshot: bool,
    instrument_id: InstrumentId,
    price_precision: u8,
    size_precision: u8,
    sequence: u64,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
) -> anyhow::Result<Option<OrderBookDelta>> {
    let price = Price::from_decimal_dp(level.price, price_precision)
        .with_context(|| format!("Failed to construct Price with precision {price_precision}"))?;
    let size = Quantity::from_decimal_dp(level.qty, size_precision)
        .with_context(|| format!("Failed to construct Quantity with precision {size_precision}"))?;

    let action = if is_snapshot {
        if size.is_zero() {
            return Ok(None);
        }

        BookAction::Add
    } else if size.is_zero() {
        BookAction::Delete
    } else {
        BookAction::Update
    };

    let order_id = price.raw() as u64;

    let order = BookOrder::new(side, price, size, order_id);
    let mut flags = RecordFlag::F_MBP as u8;
    if is_snapshot {
        flags |= RecordFlag::F_SNAPSHOT as u8;
    }

    Ok(Some(OrderBookDelta::new(
        instrument_id,
        action,
        order,
        flags,
        sequence,
        ts_event,
        ts_init,
    )))
}

pub(super) fn datetime_to_nanos(value: Timestamp, field: &str) -> anyhow::Result<UnixNanos> {
    let nanos = u64::try_from(value.as_nanosecond())
        .with_context(|| format!("Timestamp predates Unix epoch: {field}='{value}'"))?;
    Ok(UnixNanos::from(nanos))
}

/// Parses Kraken WebSocket OHLC data into a Nautilus bar.
///
/// The bar's `ts_event` is computed as `interval_begin` + `interval` minutes.
///
/// # Errors
///
/// Returns an error if:
/// - Price or quantity values cannot be parsed.
/// - The interval cannot be converted to a valid bar specification.
pub fn parse_ws_bar(
    ohlc: &KrakenWsOhlcData,
    instrument: &InstrumentAny,
    ts_init: UnixNanos,
) -> anyhow::Result<Bar> {
    let instrument_id = instrument.id();
    let price_precision = instrument.price_precision();
    let size_precision = instrument.size_precision();

    let open = Price::from_decimal_dp(ohlc.open, price_precision)?;
    let high = Price::from_decimal_dp(ohlc.high, price_precision)?;
    let low = Price::from_decimal_dp(ohlc.low, price_precision)?;
    let close = Price::from_decimal_dp(ohlc.close, price_precision)?;
    let volume = Quantity::from_decimal_dp(ohlc.volume, size_precision)?;

    let bar_spec = interval_to_bar_spec(ohlc.interval)?;
    let bar_type = BarType::new(instrument_id, bar_spec, AggregationSource::External);

    // Compute bar close time: interval_begin + interval minutes
    let interval_secs = i64::from(ohlc.interval) * 60;
    let close_time = ohlc.interval_begin + jiff::SignedDuration::from_secs(interval_secs);
    let ts_event = UnixNanos::from(u64::try_from(close_time.as_nanosecond()).unwrap_or(0));

    Bar::new_checked(bar_type, open, high, low, close, volume, ts_event, ts_init)
}

pub(crate) fn parse_derivatives_mark_price(
    ticker: &KrakenWsDerivativesTickerData,
    instrument: &InstrumentAny,
    ts_init: UnixNanos,
) -> anyhow::Result<Option<MarkPriceUpdate>> {
    let Some(mark) = ticker.mark else {
        return Ok(None);
    };

    let price = Price::from_decimal_dp(mark, instrument.price_precision())
        .context("Failed to construct mark Price")?;
    let ts_event = datetime_to_nanos(ticker.timestamp, "ticker.timestamp")?;

    Ok(Some(MarkPriceUpdate::new(
        instrument.id(),
        price,
        ts_event,
        ts_init,
    )))
}

pub(crate) fn parse_derivatives_funding_rate(
    ticker: &KrakenWsDerivativesTickerData,
    instrument: &InstrumentAny,
    ts_init: UnixNanos,
) -> anyhow::Result<Option<FundingRateUpdate>> {
    let Some(rate) = ticker.relative_funding_rate else {
        return Ok(None);
    };

    let ts_event = datetime_to_nanos(ticker.timestamp, "ticker.timestamp")?;
    let next_funding_ns = ticker
        .next_funding_rate_time
        .map(|time| datetime_to_nanos(time, "ticker.next_funding_rate_time"))
        .transpose()?;

    Ok(Some(FundingRateUpdate::new(
        instrument.id(),
        rate,
        None,
        next_funding_ns,
        ts_event,
        ts_init,
    )))
}

/// Converts a Kraken OHLC interval (minutes) to a Nautilus bar specification.
fn interval_to_bar_spec(interval: u32) -> anyhow::Result<BarSpecification> {
    let (step, aggregation) = match interval {
        1 => (1, BarAggregation::Minute),
        5 => (5, BarAggregation::Minute),
        15 => (15, BarAggregation::Minute),
        30 => (30, BarAggregation::Minute),
        60 => (1, BarAggregation::Hour),
        240 => (4, BarAggregation::Hour),
        1440 => (1, BarAggregation::Day),
        10080 => (1, BarAggregation::Week),
        21600 => (15, BarAggregation::Day), // 21600 min = 360 hours = 15 days
        _ => anyhow::bail!("Unsupported Kraken OHLC interval: {interval}"),
    };

    Ok(BarSpecification::new(step, aggregation, PriceType::Last))
}

/// Parses Kraken execution type and order status to Nautilus order status.
fn parse_order_status(
    exec_type: KrakenExecType,
    order_status: Option<KrakenWsOrderStatus>,
) -> OrderStatus {
    match exec_type {
        KrakenExecType::Canceled => return OrderStatus::Canceled,
        KrakenExecType::Expired => return OrderStatus::Expired,
        KrakenExecType::Filled => return OrderStatus::Filled,
        KrakenExecType::Trade => {
            return match order_status {
                Some(KrakenWsOrderStatus::Filled) => OrderStatus::Filled,
                Some(KrakenWsOrderStatus::PartiallyFilled) | None => OrderStatus::PartiallyFilled,
                Some(status) => status.into(),
            };
        }
        _ => {}
    }

    match order_status {
        Some(status) => status.into(),
        None => OrderStatus::Accepted,
    }
}

/// Parses Kraken order type to Nautilus order type.
fn parse_order_type(order_type: Option<KrakenOrderType>) -> OrderType {
    match order_type {
        Some(KrakenOrderType::Market) => OrderType::Market,
        Some(KrakenOrderType::Limit) => OrderType::Limit,
        Some(KrakenOrderType::StopLoss) => OrderType::StopMarket,
        Some(KrakenOrderType::TakeProfit) => OrderType::MarketIfTouched,
        Some(KrakenOrderType::StopLossLimit) => OrderType::StopLimit,
        Some(KrakenOrderType::TakeProfitLimit) => OrderType::LimitIfTouched,
        // Trailing stops lack offset fields in WS reports, map to non-trailing equivalents
        Some(KrakenOrderType::TrailingStop) => OrderType::StopMarket,
        Some(KrakenOrderType::TrailingStopLimit) => OrderType::StopLimit,
        Some(KrakenOrderType::SettlePosition) => OrderType::Market,
        Some(KrakenOrderType::Iceberg) => OrderType::Limit,
        None => OrderType::Limit,
    }
}

/// Parses Kraken time-in-force to Nautilus time-in-force.
fn parse_time_in_force(time_in_force: Option<KrakenTimeInForce>) -> TimeInForce {
    match time_in_force {
        Some(KrakenTimeInForce::GoodTilCancelled) => TimeInForce::Gtc,
        Some(KrakenTimeInForce::ImmediateOrCancel) => TimeInForce::Ioc,
        Some(KrakenTimeInForce::GoodTilDate) => TimeInForce::Gtd,
        Some(KrakenTimeInForce::FillOrKill) => TimeInForce::Fok,
        None => TimeInForce::Gtc,
    }
}

fn parse_liquidity_side(liquidity_ind: Option<KrakenLiquidityInd>) -> LiquiditySide {
    liquidity_ind.map_or(LiquiditySide::NoLiquiditySide, Into::into)
}

/// Fields of a spot order the client does not track, retained from its executions frames.
///
/// Kraken states an order's side, type, quantity, limit and trigger on its `pending_new` frame and
/// only some of them on later frames. Each frame overrides the fields it states.
#[derive(Clone, Debug, Default)]
pub(crate) struct RetainedOrderFields {
    side: Option<KrakenOrderSide>,
    order_type: Option<KrakenOrderType>,
    order_qty: Option<Decimal>,
    display_qty: Option<Decimal>,
    limit_price: Option<Decimal>,
    time_in_force: Option<KrakenTimeInForce>,
    expire_time: Option<Timestamp>,
    post_only: Option<bool>,
    reduce_only: Option<bool>,
    triggers: KrakenWsExecutionTriggers,
    filled_qty: Decimal,
    filled_cost: Option<Decimal>,
}

impl RetainedOrderFields {
    /// Seeds retained non-fill fields from an open REST [`OrderStatusReport`] with zero fills,
    /// allowing explicit [`FillReport`]s to be recorded before applying any cumulative fill floor.
    pub(crate) fn from_order_status_report_terms(
        report: &OrderStatusReport,
        kraken_order_type: Option<KrakenOrderType>,
    ) -> Self {
        let side = report.order_side.map(|side| match side {
            OrderSide::Buy => KrakenOrderSide::Buy,
            OrderSide::Sell => KrakenOrderSide::Sell,
        });
        let order_type = kraken_order_type.or(match report.order_type {
            OrderType::Market => Some(KrakenOrderType::Market),
            OrderType::Limit => Some(KrakenOrderType::Limit),
            OrderType::StopMarket => Some(KrakenOrderType::StopLoss),
            OrderType::StopLimit => Some(KrakenOrderType::StopLossLimit),
            OrderType::MarketIfTouched => Some(KrakenOrderType::TakeProfit),
            OrderType::LimitIfTouched => Some(KrakenOrderType::TakeProfitLimit),
            OrderType::TrailingStopMarket => Some(KrakenOrderType::TrailingStop),
            OrderType::TrailingStopLimit => Some(KrakenOrderType::TrailingStopLimit),
            _ => None,
        });
        let time_in_force = match report.time_in_force {
            TimeInForce::Gtc => Some(KrakenTimeInForce::GoodTilCancelled),
            TimeInForce::Ioc => Some(KrakenTimeInForce::ImmediateOrCancel),
            TimeInForce::Gtd => Some(KrakenTimeInForce::GoodTilDate),
            _ => None,
        };
        let expire_time = report
            .expire_time
            .filter(|ts| ts.as_u64() > 0)
            .and_then(|ts| i64::try_from(ts.as_u64()).ok())
            .and_then(|nanos| Timestamp::from_nanosecond(i128::from(nanos)).ok());
        let order_qty = report
            .quantity
            .is_positive()
            .then(|| report.quantity.as_decimal());
        let display_qty = report
            .display_qty
            .filter(|qty| qty.is_positive())
            .map(|qty| qty.as_decimal());
        let limit_price = report
            .price
            .filter(|px| px.as_decimal() > Decimal::ZERO)
            .map(|px| px.as_decimal());
        let mut triggers = KrakenWsExecutionTriggers::default();

        if let Some(trigger_price) = report
            .trigger_price
            .filter(|px| px.as_decimal() > Decimal::ZERO)
        {
            triggers.price = Some(trigger_price.as_decimal());
            triggers.price_type = Some("static".to_string());
            triggers.reference = match report.trigger_type {
                Some(TriggerType::IndexPrice) => Some("index".to_string()),
                Some(TriggerType::LastPrice | TriggerType::Default) => Some("last".to_string()),
                _ => None,
            };
        }

        Self {
            side,
            order_type,
            order_qty,
            display_qty,
            limit_price,
            time_in_force,
            expire_time,
            post_only: Some(report.post_only),
            reduce_only: Some(report.reduce_only),
            triggers,
            filled_qty: Decimal::ZERO,
            filled_cost: Some(Decimal::ZERO),
        }
    }

    /// Merges non-fill terms from an open REST [`OrderStatusReport`] into an existing retained
    /// shape without clobbering stream-stated quantity, prices, or triggers.
    pub(crate) fn merge_order_status_report(
        &mut self,
        report: &OrderStatusReport,
        kraken_order_type: Option<KrakenOrderType>,
    ) {
        let seeded = Self::from_order_status_report_terms(report, kraken_order_type);
        self.side = self.side.or(seeded.side);
        self.order_type = kraken_order_type.or(self.order_type).or(seeded.order_type);
        self.time_in_force = self.time_in_force.or(seeded.time_in_force);
        self.expire_time = self.expire_time.or(seeded.expire_time);
        self.display_qty = self.display_qty.or(seeded.display_qty);
        self.post_only = self.post_only.or(seeded.post_only);
        self.order_qty = self.order_qty.or(seeded.order_qty);
        self.limit_price = self.limit_price.or(seeded.limit_price);

        if self.triggers.price.is_none() && seeded.triggers.price.is_some() {
            self.triggers.price = seeded.triggers.price;
            self.triggers.price_type = seeded.triggers.price_type;
            self.triggers.reference = seeded.triggers.reference.or(self.triggers.reference.take());
        }
    }

    pub(crate) fn order_qty(&self) -> Option<Decimal> {
        self.order_qty
    }

    pub(crate) fn filled_qty(&self) -> Decimal {
        self.filled_qty
    }

    pub(crate) fn raise_filled(&mut self, filled_qty: Decimal, avg_px: Option<Decimal>) {
        if filled_qty > self.filled_qty {
            self.filled_qty = filled_qty;
            self.filled_cost = avg_px
                .filter(|px| *px > Decimal::ZERO)
                .map(|px| filled_qty * px);
        }
    }

    /// Retains the fields `exec` states.
    pub(crate) fn merge(&mut self, exec: &KrakenWsExecutionData) {
        self.side = exec.side.or(self.side);
        self.order_type = exec.order_type.or(self.order_type);
        self.time_in_force = exec.time_in_force.or(self.time_in_force);
        self.expire_time = exec.expire_time.or(self.expire_time);
        self.post_only = exec.post_only.or(self.post_only);
        self.reduce_only = exec.reduce_only.or(self.reduce_only);

        // A market order states a zero limit
        let positive = |value: Option<Decimal>| value.filter(|v| *v > Decimal::ZERO);
        self.order_qty = positive(exec.order_qty).or(self.order_qty);
        self.display_qty = exec.display_qty.or(self.display_qty);
        self.limit_price = positive(exec.limit_price).or(self.limit_price);

        // A later frame can state only some trigger fields
        if let Some(triggers) = &exec.triggers {
            let kept = &mut self.triggers;
            kept.reference = triggers.reference.clone().or(kept.reference.take());
            kept.price = triggers.price.or(kept.price);
            kept.price_type = triggers.price_type.clone().or(kept.price_type.take());
        }
    }

    pub(crate) fn record_fill(&mut self, fill: &FillReport) {
        let last_qty = fill.last_qty.as_decimal();
        let fill_cost = last_qty * fill.last_px.as_decimal();

        if self.filled_qty.is_zero() {
            self.filled_cost = Some(fill_cost);
        } else if let Some(cost) = &mut self.filled_cost {
            *cost += fill_cost;
        }

        self.filled_qty += last_qty;
    }

    fn average_fill_price(&self) -> Option<Decimal> {
        (!self.filled_qty.is_zero())
            .then(|| self.filled_cost.map(|cost| cost / self.filled_qty))
            .flatten()
    }
}

/// Parses a Kraken WebSocket execution message into an [`OrderStatusReport`].
///
/// # Errors
///
/// Returns an error if required fields are missing or cannot be parsed.
pub fn parse_ws_order_status_report(
    exec: &KrakenWsExecutionData,
    instrument: &InstrumentAny,
    account_id: AccountId,
    cached_order_qty: Option<Decimal>,
    ts_init: UnixNanos,
) -> anyhow::Result<OrderStatusReport> {
    parse_ws_retained_order_status_report(
        exec,
        None,
        None,
        instrument,
        account_id,
        cached_order_qty,
        ts_init,
    )
}

/// Parses a Kraken WebSocket execution message into an [`OrderStatusReport`], taking the order's
/// fields from `retained` when given.
///
/// `retained` holds the order's fields with those of `exec` merged in. `submitted_order_type` is
/// the type the client submitted the order as, which a frame without `order_type` takes.
///
/// # Errors
///
/// Returns an error if required fields are missing or cannot be parsed.
pub(crate) fn parse_ws_retained_order_status_report(
    exec: &KrakenWsExecutionData,
    retained: Option<&RetainedOrderFields>,
    submitted_order_type: Option<OrderType>,
    instrument: &InstrumentAny,
    account_id: AccountId,
    cached_order_qty: Option<Decimal>,
    ts_init: UnixNanos,
) -> anyhow::Result<OrderStatusReport> {
    let side = retained.map_or(exec.side, |r| r.side);
    let kraken_order_type = retained.map_or(exec.order_type, |r| r.order_type);
    let order_qty = retained.map_or(exec.order_qty, |r| r.order_qty);
    let limit_price = retained.map_or(exec.limit_price, |r| r.limit_price);
    let display_qty = retained.map_or(exec.display_qty, |r| r.display_qty);
    let kraken_time_in_force = retained.map_or(exec.time_in_force, |r| r.time_in_force);
    let expire_time = retained.map_or(exec.expire_time, |r| r.expire_time);
    let post_only = retained.map_or(exec.post_only, |r| r.post_only);
    let reduce_only = retained.map_or(exec.reduce_only, |r| r.reduce_only);
    let triggers = retained.map_or(exec.triggers.as_ref(), |r| Some(&r.triggers));

    let instrument_id = instrument.id();
    let venue_order_id = parse_venue_order_id(
        &exec.order_id,
        format_args!("execution, cl_ord_id={:?}", exec.cl_ord_id),
    )?;
    let order_side = side.map(Into::into);

    let order_type = match (kraken_order_type, submitted_order_type) {
        (None, Some(order_type)) => order_type,
        (kraken_order_type, _) => parse_order_type(kraken_order_type),
    };

    let time_in_force = parse_time_in_force(kraken_time_in_force);
    let order_status = parse_order_status(exec.exec_type, exec.order_status);

    let price_precision = instrument.price_precision();
    let size_precision = instrument.size_precision();
    let filled_qty = match retained {
        Some(fields) => Quantity::from_decimal_dp(fields.filled_qty, size_precision)
            .context("Failed to represent observed fills")?,
        None => execution_filled_qty(exec, size_precision)?,
    };

    let quantity = order_qty
        .or(cached_order_qty)
        .map(|qty| Quantity::from_decimal_dp(qty, size_precision))
        .transpose()
        .context("Failed to parse order_qty")?
        .unwrap_or(filled_qty);

    let ts_event = datetime_to_nanos(exec.timestamp, "execution.timestamp")?;

    let mut report = OrderStatusReport::new(
        account_id,
        instrument_id,
        None, // client_order_id set below if present
        venue_order_id,
        order_side,
        order_type,
        time_in_force,
        order_status,
        quantity,
        filled_qty,
        ts_event,
        ts_event,
        ts_init,
        Some(UUID4::new()),
    );

    if let Some(client_order_id) = echoed_client_order_id(exec.cl_ord_id.as_deref()) {
        report = report.with_client_order_id(client_order_id);
    }

    // The order's price is its limit alone: a fill price is `avg_px`, and a frame without the
    // limit states no price
    if let Some(px) = limit_price.filter(|p| *p > Decimal::ZERO) {
        let price =
            Price::from_decimal_dp(px, price_precision).context("Failed to parse order price")?;
        report = report.with_price(price);
    }

    report.avg_px = match retained {
        Some(fields) => fields.average_fill_price(),
        None => execution_average_price(exec),
    };

    report.post_only = post_only == Some(true);
    report.reduce_only = reduce_only == Some(true);
    report.cancel_reason = exec
        .reason
        .as_ref()
        .filter(|reason| !reason.is_empty())
        .cloned();

    if time_in_force == TimeInForce::Gtd {
        report.expire_time = expire_time
            .map(|ts| datetime_to_nanos(ts, "execution.expire_time"))
            .transpose()?;
    }

    if kraken_order_type == Some(KrakenOrderType::Iceberg) {
        report.display_qty = display_qty
            .map(|qty| Quantity::from_decimal_dp(qty, size_precision))
            .transpose()
            .context("Failed to parse display_qty")?;
    }

    apply_execution_trigger(&mut report, kraken_order_type, triggers, price_precision)?;
    Ok(report)
}

fn execution_filled_qty(
    exec: &KrakenWsExecutionData,
    size_precision: u8,
) -> anyhow::Result<Quantity> {
    let last_qty = exec
        .last_qty
        .map(|qty| Quantity::from_decimal_dp(qty, size_precision))
        .transpose()
        .context("Failed to parse last_qty")?;
    let filled_qty = exec
        .cum_qty
        .map(|qty| Quantity::from_decimal_dp(qty, size_precision))
        .transpose()
        .context("Failed to parse cum_qty")?
        .or(last_qty)
        .unwrap_or_else(|| Quantity::zero(size_precision));
    Ok(filled_qty)
}

fn execution_average_price(exec: &KrakenWsExecutionData) -> Option<Decimal> {
    exec.avg_price
        .filter(|p| *p > Decimal::ZERO)
        .or_else(|| match (exec.cum_cost, exec.cum_qty) {
            (Some(cost), Some(qty)) if qty > Decimal::ZERO => Some(cost / qty),
            _ => None,
        })
        .or_else(|| exec.last_price.filter(|p| *p > Decimal::ZERO))
}

fn apply_execution_trigger(
    report: &mut OrderStatusReport,
    kraken_order_type: Option<KrakenOrderType>,
    triggers: Option<&KrakenWsExecutionTriggers>,
    price_precision: u8,
) -> anyhow::Result<()> {
    let reference = triggers
        .and_then(|t| t.reference.as_deref())
        .and_then(|r| r.parse::<KrakenSpotTrigger>().ok());

    report.trigger_type = parse_trigger_type(report.order_type, reference);

    // Kraken's trigger price is absolute only when `price_type` is `static`: `pct` and `quote` are
    // offsets from the reference price, and a trailing order's price is always one. The client
    // submits a trailing order as a trailing type.
    let is_fixed_trigger = match kraken_order_type {
        Some(kraken_order_type) => matches!(
            kraken_order_type,
            KrakenOrderType::StopLoss
                | KrakenOrderType::StopLossLimit
                | KrakenOrderType::TakeProfit
                | KrakenOrderType::TakeProfitLimit
        ),
        None => matches!(
            report.order_type,
            OrderType::StopMarket
                | OrderType::StopLimit
                | OrderType::MarketIfTouched
                | OrderType::LimitIfTouched
        ),
    };

    if is_fixed_trigger
        && let Some(px) = triggers
            .filter(|t| t.price_type.as_deref() == Some("static"))
            .and_then(|t| t.price)
            .filter(|p| *p > Decimal::ZERO)
    {
        let trigger_price =
            Price::from_decimal_dp(px, price_precision).context("Failed to parse trigger price")?;
        report.trigger_price = Some(trigger_price);
    }

    Ok(())
}

/// Parses a Kraken WebSocket trade execution into a [`FillReport`].
///
/// This should only be called when `exec_type` is "trade".
///
/// # Errors
///
/// Returns an error if required fields are missing or cannot be parsed.
pub fn parse_ws_fill_report(
    exec: &KrakenWsExecutionData,
    instrument: &InstrumentAny,
    account_id: AccountId,
    ts_init: UnixNanos,
) -> anyhow::Result<FillReport> {
    let instrument_id = instrument.id();

    let exec_id = exec
        .exec_id
        .as_ref()
        .context("Missing exec_id for trade execution")?;
    let trade_id =
        TradeId::new_checked(exec_id).context("Invalid exec_id in Kraken trade execution")?;
    let venue_order_id =
        parse_venue_order_id(&exec.order_id, format_args!("trade execution {exec_id}"))?;

    let order_side = exec
        .side
        .map(Into::into)
        .context("Missing side for trade execution")?;

    let price_precision = instrument.price_precision();
    let size_precision = instrument.size_precision();
    let last_qty = exec
        .last_qty
        .map(|qty| Quantity::from_decimal_dp(qty, size_precision))
        .transpose()
        .context("Failed to parse last_qty")?
        .context("Missing last_qty for trade execution")?;

    let last_px = exec
        .last_price
        .map(|px| Price::from_decimal_dp(px, price_precision))
        .transpose()
        .context("Failed to parse last_price")?
        .context("Missing last_price for trade execution")?;

    let liquidity_side = parse_liquidity_side(exec.liquidity_ind);

    // Calculate commission from fees array
    let commission = if let Some(ref fees) = exec.fees {
        if let Some(fee) = fees.first() {
            let currency = get_currency(&fee.asset);
            Money::from_decimal(fee.qty.abs(), currency).context("Failed to parse fill fee")?
        } else {
            Money::zero(instrument.quote_currency())
        }
    } else {
        Money::zero(instrument.quote_currency())
    };

    let ts_event = datetime_to_nanos(exec.timestamp, "execution.timestamp")?;

    let client_order_id = echoed_client_order_id(exec.cl_ord_id.as_deref());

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
        None, // venue_position_id
        ts_event,
        ts_init,
        None, // report_id
    ))
}

/// Parses a raw WebSocket JSON string and returns [`KrakenSpotWsMessage::OrderResponse`] if the
/// message is an order-method response envelope, or `Ok(None)` for unrecognized messages.
///
/// # Errors
///
/// Returns an error if the message appears to be an order response but cannot be deserialized.
pub fn parse_order_response(text: &str) -> anyhow::Result<Option<KrakenSpotWsMessage>> {
    let value: serde_json::Value =
        serde_json::from_str(text).with_context(|| format!("Failed to parse JSON: {text}"))?;

    let method_str = match value.get("method").and_then(|m| m.as_str()) {
        Some(s) => s.to_owned(),
        None => return Ok(None),
    };

    if !matches!(
        method_str.as_str(),
        "add_order" | "amend_order" | "cancel_order" | "batch_add"
    ) {
        return Ok(None);
    }

    let response: KrakenWsOrderResponse = serde_json::from_value(value).with_context(|| {
        format!("Failed to deserialize order response for method '{method_str}'")
    })?;

    Ok(Some(KrakenSpotWsMessage::OrderResponse(response)))
}

#[cfg(test)]
mod tests {
    use nautilus_model::{
        enums::TriggerType, identifiers::Symbol, instruments::CryptoPerpetual, types::Currency,
    };
    use rstest::rstest;
    use rust_decimal_macros::dec;
    use ustr::Ustr;

    use super::*;
    use crate::{
        common::consts::KRAKEN_VENUE,
        websocket::spot_v2::messages::{KrakenWsOrderResponseResult, KrakenWsRawMessage},
    };

    const TS: UnixNanos = UnixNanos::new(1_700_000_000_000_000_000);

    fn perpetual(symbol: &str, price: &str) -> InstrumentAny {
        let price_increment = Price::from(price);

        InstrumentAny::CryptoPerpetual(
            CryptoPerpetual::builder()
                .instrument_id(InstrumentId::new(Symbol::new(symbol), *KRAKEN_VENUE))
                .raw_symbol(Symbol::new(symbol))
                .base_currency(Currency::BTC())
                .quote_currency(Currency::USD())
                .settlement_currency(Currency::USD())
                .is_inverse(false)
                .price_precision(price_increment.precision)
                .size_precision(0)
                .price_increment(price_increment)
                .size_increment(Quantity::from("1"))
                .ts_event(TS)
                .ts_init(TS)
                .build()
                .unwrap(),
        )
    }

    // Kraken names only the fields a contract has a value for, so a missing one is no error.
    #[rstest]
    #[case::perpetual(
        include_str!("../../../test_data/ws_unified_ticker_perpetual.json"),
        "PF_XBTUSD",
        "1",
        "48242",
        true
    )]
    #[case::fixed_maturity(
        include_str!("../../../test_data/ws_unified_ticker_fixed_maturity.json"),
        "FF_ETHUSD_270326",
        "0.1",
        "1542.8",
        false
    )]
    #[case::one_sided_market(
        include_str!("../../../test_data/ws_unified_ticker_no_ask.json"),
        "PF_OURAXUSD",
        "0.01",
        "50.54",
        true
    )]
    fn test_derivatives_ticker_values(
        #[case] json: &str,
        #[case] symbol: &str,
        #[case] increment: &str,
        #[case] mark: &str,
        #[case] has_funding: bool,
    ) {
        let message: KrakenWsRawMessage = serde_json::from_str(json).unwrap();
        let ticker: KrakenWsDerivativesTickerData =
            serde_json::from_str(message.data[0].get()).unwrap();
        let raw: serde_json::Value = serde_json::from_str(message.data[0].get()).unwrap();
        let instrument = perpetual(symbol, increment);
        let ts_event = UnixNanos::from(raw["timestamp"].as_str().unwrap());

        let update = parse_derivatives_mark_price(&ticker, &instrument, TS)
            .unwrap()
            .expect("mark price");
        assert_eq!(update.instrument_id, instrument.id());
        assert_eq!(update.value, Price::from(mark));
        assert_eq!((update.ts_event, update.ts_init), (ts_event, TS));

        let funding = parse_derivatives_funding_rate(&ticker, &instrument, TS).unwrap();
        assert_eq!(funding.is_some(), has_funding);

        if let Some(funding) = funding {
            assert_eq!(
                funding.rate,
                raw["relative_funding_rate"]
                    .to_string()
                    .parse::<Decimal>()
                    .unwrap()
            );
            assert_eq!(funding.interval, None);
            assert_eq!(
                funding.next_funding_ns,
                Some(UnixNanos::from("2026-12-28T13:00:00Z"))
            );
            assert_eq!(funding.ts_event, ts_event);
        }
    }

    #[rstest]
    fn test_unified_trade_keeps_the_numeric_id_and_nanoseconds() {
        let message: KrakenWsRawMessage =
            serde_json::from_str(include_str!("../../../test_data/ws_unified_trade.json")).unwrap();
        let trade: KrakenWsTradeData = serde_json::from_str(message.data[0].get()).unwrap();

        let tick = parse_trade_tick(&trade, &perpetual("PF_ADAUSD", "0.00001"), TS).unwrap();

        assert_eq!(tick.trade_id, TradeId::new("19452773"));
        assert_eq!(tick.price, Price::from("0.12290"));
        assert_eq!(tick.size, Quantity::from("1"));
        assert_eq!(tick.aggressor_side, AggressorSide::Buy);
        assert_eq!(
            tick.ts_event,
            UnixNanos::from("2026-12-28T12:47:44.427445686Z")
        );
    }

    #[rstest]
    fn test_parse_time_in_force_fok() {
        assert_eq!(
            parse_time_in_force(Some(KrakenTimeInForce::FillOrKill)),
            TimeInForce::Fok
        );
    }

    fn load_test_json(filename: &str) -> String {
        let path = format!("test_data/{filename}");
        std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("Failed to load test data from {path}: {e}"))
    }

    fn create_mock_instrument() -> InstrumentAny {
        use nautilus_model::instruments::currency_pair::CurrencyPair;

        let instrument_id = InstrumentId::new(Symbol::new("BTC/USD"), *KRAKEN_VENUE);
        InstrumentAny::CurrencyPair(
            CurrencyPair::builder()
                .instrument_id(instrument_id)
                .raw_symbol(Symbol::new("XBTUSDT"))
                .base_currency(Currency::BTC())
                .quote_currency(Currency::USDT())
                .price_precision(1)
                .size_precision(8)
                .price_increment(Price::from("0.1"))
                .size_increment(Quantity::from("0.00000001"))
                .ts_event(TS)
                .ts_init(TS)
                .build()
                .unwrap(),
        )
    }

    fn create_usdc_eur_instrument() -> InstrumentAny {
        use nautilus_model::instruments::currency_pair::CurrencyPair;

        InstrumentAny::CurrencyPair(
            CurrencyPair::builder()
                .instrument_id(InstrumentId::new(Symbol::new("USDC/EUR"), *KRAKEN_VENUE))
                .raw_symbol(Symbol::new("USDCEUR"))
                .base_currency(Currency::USDC())
                .quote_currency(Currency::EUR())
                .price_precision(4)
                .size_precision(8)
                .price_increment(Price::from("0.0001"))
                .size_increment(Quantity::from("0.00000001"))
                .ts_event(TS)
                .ts_init(TS)
                .build()
                .unwrap(),
        )
    }

    #[rstest]
    fn test_parse_quote_tick() {
        let json = load_test_json("ws_ticker_snapshot.json");
        let message: KrakenWsRawMessage = serde_json::from_str(&json).unwrap();
        let ticker: KrakenWsTickerData = serde_json::from_str(message.data[0].get()).unwrap();

        let instrument = create_mock_instrument();
        let quote_tick = parse_quote_tick(&ticker, &instrument, TS).unwrap();

        assert_eq!(quote_tick.instrument_id, instrument.id());
        assert_eq!(quote_tick.bid_price, Price::from("105944.20"));
        assert_eq!(quote_tick.ask_price, Price::from("105944.30"));
        assert_eq!(quote_tick.bid_size, Quantity::from("2.5"));
        assert_eq!(quote_tick.ask_size, Quantity::from("3.2"));
        assert_eq!(
            quote_tick.ts_event,
            UnixNanos::from(1_671_960_659_123_456_000)
        );
        assert_eq!(quote_tick.ts_init, TS);
    }

    #[rstest]
    fn test_parse_trade_tick() {
        let json = load_test_json("ws_trade_update.json");
        let message: KrakenWsRawMessage = serde_json::from_str(&json).unwrap();
        let trade: KrakenWsTradeData = serde_json::from_str(message.data[0].get()).unwrap();

        let instrument = create_mock_instrument();
        let trade_tick = parse_trade_tick(&trade, &instrument, TS).unwrap();

        assert_eq!(trade_tick.instrument_id, instrument.id());
        assert_eq!(trade_tick.price, Price::from("105944.20"));
        assert_eq!(trade_tick.size, Quantity::from("0.00027625"));
        assert!(matches!(
            trade_tick.aggressor_side,
            AggressorSide::Buy | AggressorSide::Sell
        ));
        assert_eq!(
            trade_tick.ts_event,
            UnixNanos::from(1_696_613_755_440_295_000)
        );
        assert_eq!(trade_tick.ts_init, TS);
    }

    #[rstest]
    fn test_parse_book_deltas_snapshot() {
        let json = load_test_json("ws_book_snapshot.json");
        let message: KrakenWsRawMessage = serde_json::from_str(&json).unwrap();
        let book: KrakenWsBookData = serde_json::from_str(message.data[0].get()).unwrap();

        let instrument = create_mock_instrument();
        let deltas = parse_book_deltas(&book, &instrument, 1, true, TS).unwrap();

        assert!(!deltas.is_empty());

        let bid_count = deltas
            .iter()
            .filter(|d| d.order.side == OrderSide::Buy.into())
            .count();
        let ask_count = deltas
            .iter()
            .filter(|d| d.order.side == OrderSide::Sell.into())
            .count();

        assert!(bid_count > 0);
        assert!(ask_count > 0);

        let first_delta = &deltas[0];
        assert_eq!(first_delta.instrument_id, instrument.id());
        assert_eq!(first_delta.action, BookAction::Clear);
        assert!(RecordFlag::F_SNAPSHOT.matches(first_delta.flags));
        assert!(!RecordFlag::F_LAST.matches(first_delta.flags));

        assert!(deltas[1..].iter().all(|d| d.action == BookAction::Add));
        assert!(
            deltas[1..]
                .iter()
                .all(|d| RecordFlag::F_MBP.matches(d.flags))
        );
        assert!(
            deltas[1..]
                .iter()
                .all(|d| RecordFlag::F_SNAPSHOT.matches(d.flags))
        );
        assert!(RecordFlag::F_LAST.matches(deltas.last().unwrap().flags));

        let expected_ts_event = UnixNanos::from(1_696_613_755_440_295_000);
        assert!(deltas.iter().all(|d| d.ts_event == expected_ts_event));
        assert!(deltas.iter().all(|d| d.ts_init == TS));
    }

    #[rstest]
    fn test_parse_book_deltas_update() {
        let json = load_test_json("ws_book_update.json");
        let message: KrakenWsRawMessage = serde_json::from_str(&json).unwrap();
        let book: KrakenWsBookData = serde_json::from_str(message.data[0].get()).unwrap();

        let instrument = create_mock_instrument();
        let deltas = parse_book_deltas(&book, &instrument, 1, false, TS).unwrap();

        assert!(!deltas.is_empty());

        let first_delta = &deltas[0];
        assert_eq!(first_delta.instrument_id, instrument.id());
        assert_eq!(first_delta.action, BookAction::Update);
        assert_eq!(first_delta.order.side, OrderSide::Buy.into());
        assert_eq!(first_delta.order.price, Price::from("45283.5"));
        assert!(RecordFlag::F_MBP.matches(first_delta.flags));
        assert!(RecordFlag::F_LAST.matches(first_delta.flags));
        assert!(!RecordFlag::F_SNAPSHOT.matches(first_delta.flags));

        let expected_ts_event = UnixNanos::from(1_696_613_755_440_295_000);
        assert!(deltas.iter().all(|d| d.ts_event == expected_ts_event));
        assert!(deltas.iter().all(|d| d.ts_init == TS));
    }

    #[rstest]
    fn test_parse_book_deltas_snapshot_skips_zero_qty_levels() {
        let book = KrakenWsBookData {
            symbol: Ustr::from("BTC/USD"),
            bids: Some(vec![KrakenWsBookLevel {
                price: dec!(100),
                qty: Decimal::ZERO,
            }]),
            asks: Some(vec![KrakenWsBookLevel {
                price: dec!(101),
                qty: dec!(2),
            }]),
            checksum: Some(0),
            timestamp: "2024-01-01T00:00:00Z".parse().unwrap(),
        };

        let instrument = create_mock_instrument();
        let deltas = parse_book_deltas(&book, &instrument, 7, true, TS).unwrap();

        assert_eq!(deltas.len(), 2);
        assert_eq!(deltas[0].action, BookAction::Clear);
        assert_eq!(deltas[0].sequence, 7);
        assert!(RecordFlag::F_SNAPSHOT.matches(deltas[0].flags));
        assert!(!RecordFlag::F_LAST.matches(deltas[0].flags));

        let add = &deltas[1];
        assert_eq!(add.action, BookAction::Add);
        assert_eq!(add.sequence, 8);
        assert_eq!(add.order.side, OrderSide::Sell.into());
        assert_eq!(add.order.price, Price::from("101.0"));
        assert!(RecordFlag::F_MBP.matches(add.flags));
        assert!(RecordFlag::F_SNAPSHOT.matches(add.flags));
        assert!(RecordFlag::F_LAST.matches(add.flags));
    }

    #[rstest]
    fn test_parse_book_deltas_update_zero_qty_deletes_level() {
        let book = KrakenWsBookData {
            symbol: Ustr::from("BTC/USD"),
            bids: Some(vec![KrakenWsBookLevel {
                price: dec!(100),
                qty: Decimal::ZERO,
            }]),
            asks: Some(vec![]),
            checksum: Some(0),
            timestamp: "2024-01-01T00:00:00Z".parse().unwrap(),
        };

        let instrument = create_mock_instrument();
        let deltas = parse_book_deltas(&book, &instrument, 11, false, TS).unwrap();

        assert_eq!(deltas.len(), 1);
        let delete = &deltas[0];
        assert_eq!(delete.action, BookAction::Delete);
        assert_eq!(delete.sequence, 11);
        assert_eq!(delete.order.side, OrderSide::Buy.into());
        assert_eq!(delete.order.price, Price::from("100.0"));
        assert_eq!(delete.order.size.raw(), 0);
        assert!(RecordFlag::F_MBP.matches(delete.flags));
        assert!(RecordFlag::F_LAST.matches(delete.flags));
        assert!(!RecordFlag::F_SNAPSHOT.matches(delete.flags));
    }

    #[rstest]
    fn test_parse_ws_order_status_report_preserves_decimal_avg_px() {
        let execution = ws_execution_data(Some(KrakenOrderSide::Buy));

        let report = parse_ws_order_status_report(
            &execution,
            &create_mock_instrument(),
            AccountId::from("KRAKEN-001"),
            None,
            TS,
        )
        .unwrap();

        assert_eq!(report.avg_px, Some(dec!(0.1234567890123456789012345678)));
    }

    #[rstest]
    fn test_parse_ws_order_status_report_preserves_missing_side() {
        let execution = ws_execution_data(None);

        let report = parse_ws_order_status_report(
            &execution,
            &create_mock_instrument(),
            AccountId::from("KRAKEN-001"),
            None,
            TS,
        )
        .unwrap();

        assert_eq!(report.order_side, None);
    }

    /// A report's price is the order's limit alone, never a fill price. Kraken's executions
    /// example places a sell limit at 26500.0, then fills part of it at 26599.9 in a trade frame,
    /// which carries no limit and so states no price.
    #[rstest]
    #[case::pending_new_frame("ws_executions_pending_new_doc_example.json", Some("26500.0"), None)]
    #[case::trade_frame(
        "ws_executions_trade_doc_example.json",
        None,
        Some(dec!(26599.9))
    )]
    fn test_parse_ws_order_status_report_prices_the_order_at_its_limit(
        #[case] filename: &str,
        #[case] expected_price: Option<&str>,
        #[case] expected_avg_px: Option<Decimal>,
    ) {
        let message: KrakenWsRawMessage = serde_json::from_str(&load_test_json(filename)).unwrap();
        let execution: KrakenWsExecutionData = serde_json::from_str(message.data[0].get()).unwrap();

        let report = parse_ws_order_status_report(
            &execution,
            &create_mock_instrument(),
            AccountId::from("KRAKEN-001"),
            None,
            TS,
        )
        .unwrap();

        assert_eq!(report.price, expected_price.map(Price::from));
        assert_eq!(report.avg_px, expected_avg_px);
    }

    /// Kraken documents `iceberg` among the executions channel's order types, and an iceberg
    /// order is a limit order showing part of its quantity, so its frame reports a limit. The input
    /// is synthetic: Kraken's `pending_new` example with its order type replaced.
    #[rstest]
    fn test_parse_ws_order_status_report_reads_an_iceberg_frame_as_a_limit_order() {
        let message: KrakenWsRawMessage = serde_json::from_str(&load_test_json(
            "ws_executions_pending_new_doc_example.json",
        ))
        .unwrap();
        let mut frame: serde_json::Value = serde_json::from_str(message.data[0].get()).unwrap();
        frame["order_type"] = "iceberg".into();
        let execution: KrakenWsExecutionData = serde_json::from_value(frame).unwrap();

        let report = parse_ws_order_status_report(
            &execution,
            &create_mock_instrument(),
            AccountId::from("KRAKEN-001"),
            None,
            TS,
        )
        .unwrap();

        assert_eq!(report.order_type, OrderType::Limit);
        assert_eq!(report.price, Some(Price::from("26500.0")));
    }

    /// A conditional order's trigger price is `triggers.price` only when `price_type` is `static`
    /// and the order is not trailing, and its trigger type follows `triggers.reference`.
    #[rstest]
    #[case::captured(
        KrakenOrderType::StopLossLimit,
        r#"{"reference":"last","price":0.9121,"price_type":"static","status":"untriggered"}"#,
        Some("0.9121"),
        Some(TriggerType::LastPrice)
    )]
    #[case::index_reference(
        KrakenOrderType::StopLossLimit,
        r#"{"reference":"index","price":0.9121,"price_type":"static"}"#,
        Some("0.9121"),
        Some(TriggerType::IndexPrice)
    )]
    #[case::stop_loss(
        KrakenOrderType::StopLoss,
        r#"{"reference":"last","price":0.9121,"price_type":"static"}"#,
        Some("0.9121"),
        Some(TriggerType::LastPrice)
    )]
    #[case::take_profit_limit(
        KrakenOrderType::TakeProfitLimit,
        r#"{"reference":"last","price":0.9121,"price_type":"static"}"#,
        Some("0.9121"),
        Some(TriggerType::LastPrice)
    )]
    #[case::pct(
        KrakenOrderType::StopLossLimit,
        r#"{"reference":"last","price":5.0,"price_type":"pct"}"#,
        None,
        Some(TriggerType::LastPrice)
    )]
    #[case::price_type_absent(
        KrakenOrderType::StopLossLimit,
        r#"{"reference":"last","price":0.9121}"#,
        None,
        Some(TriggerType::LastPrice)
    )]
    #[case::trailing_stop(
        KrakenOrderType::TrailingStop,
        r#"{"reference":"last","price":0.9121,"price_type":"static"}"#,
        None,
        Some(TriggerType::LastPrice)
    )]
    #[case::status_only(
        KrakenOrderType::StopLossLimit,
        r#"{"status":"triggered"}"#,
        None,
        Some(TriggerType::Default)
    )]
    #[case::limit(KrakenOrderType::Limit, "null", None, None)]
    fn test_parse_ws_order_status_report_reads_a_static_trigger(
        #[case] order_type: KrakenOrderType,
        #[case] triggers: &str,
        #[case] expected_trigger_price: Option<&str>,
        #[case] expected_trigger_type: Option<TriggerType>,
    ) {
        let messages: Vec<KrakenWsRawMessage> =
            serde_json::from_str(&load_test_json("ws_executions_external_orders.json")).unwrap();
        let mut execution: KrakenWsExecutionData =
            serde_json::from_str(messages[0].data[0].get()).unwrap();
        execution.order_type = Some(order_type);
        execution.triggers = serde_json::from_str(triggers).unwrap();

        let report = parse_ws_order_status_report(
            &execution,
            &create_usdc_eur_instrument(),
            AccountId::from("KRAKEN-001"),
            None,
            TS,
        )
        .unwrap();

        assert_eq!(
            (report.trigger_price, report.trigger_type),
            (
                expected_trigger_price.map(Price::from),
                expected_trigger_type
            )
        );
    }

    /// A tracked order's frame without `order_type` reads a static trigger by the type the client
    /// submitted, unless that type is trailing or has no trigger; a type the frame states wins.
    #[rstest]
    #[case::stop_limit(None, Some(OrderType::StopLimit), Some("0.9121"))]
    #[case::stop_market(None, Some(OrderType::StopMarket), Some("0.9121"))]
    #[case::market_if_touched(None, Some(OrderType::MarketIfTouched), Some("0.9121"))]
    #[case::limit_if_touched(None, Some(OrderType::LimitIfTouched), Some("0.9121"))]
    #[case::trailing_stop(None, Some(OrderType::TrailingStopMarket), None)]
    #[case::limit(None, Some(OrderType::Limit), None)]
    #[case::untracked(None, None, None)]
    #[case::stated_type_wins(Some(KrakenOrderType::TrailingStop), Some(OrderType::StopLimit), None)]
    fn test_parse_ws_order_status_report_reads_a_tracked_trigger_by_its_submitted_type(
        #[case] frame_order_type: Option<KrakenOrderType>,
        #[case] submitted_order_type: Option<OrderType>,
        #[case] expected_trigger_price: Option<&str>,
    ) {
        let messages: Vec<KrakenWsRawMessage> =
            serde_json::from_str(&load_test_json("ws_executions_external_orders.json")).unwrap();
        let mut execution: KrakenWsExecutionData =
            serde_json::from_str(messages[0].data[0].get()).unwrap();
        execution.exec_type = KrakenExecType::Amended;
        execution.order_type = frame_order_type;

        let report = parse_ws_retained_order_status_report(
            &execution,
            None,
            submitted_order_type,
            &create_usdc_eur_instrument(),
            AccountId::from("KRAKEN-001"),
            None,
            TS,
        )
        .unwrap();

        assert_eq!(
            report.trigger_price,
            expected_trigger_price.map(Price::from)
        );
    }

    #[rstest]
    #[case::trade_with_cumulative(false, true, "5.00000000", dec!(0.9122))]
    #[case::trade_with_unobserved_cumulative(true, true, "7.00000000", dec!(6.361) / dec!(7))]
    #[case::amendment_after_fill(true, false, "2.00000000", dec!(0.9))]
    fn test_parse_ws_retained_order_status_report_uses_observed_fills(
        #[case] earlier_fill: bool,
        #[case] trade: bool,
        #[case] expected_filled_qty: &str,
        #[case] expected_avg_px: Decimal,
    ) {
        let messages: Vec<KrakenWsRawMessage> =
            serde_json::from_str(&load_test_json("ws_executions_external_orders.json")).unwrap();

        let execution = |index: usize| -> KrakenWsExecutionData {
            serde_json::from_str(messages[index].data[0].get()).unwrap()
        };

        let instrument = create_usdc_eur_instrument();
        let account_id = AccountId::from("KRAKEN-001");
        let mut retained = RetainedOrderFields::default();
        retained.merge(&execution(0));

        if earlier_fill {
            let mut earlier = execution(3);
            earlier.last_qty = Some(dec!(2));
            earlier.last_price = Some(dec!(0.9));
            earlier.avg_price = None;
            let fill = parse_ws_fill_report(&earlier, &instrument, account_id, TS).unwrap();
            retained.record_fill(&fill);
        }

        let mut exec = execution(if trade { 3 } else { 2 });
        exec.cum_qty = Some(dec!(8));
        exec.cum_cost = Some(dec!(8));
        exec.avg_price = None;
        if trade {
            let fill = parse_ws_fill_report(&exec, &instrument, account_id, TS).unwrap();
            retained.record_fill(&fill);
        }

        retained.merge(&exec);

        let report = parse_ws_retained_order_status_report(
            &exec,
            Some(&retained),
            None,
            &instrument,
            account_id,
            None,
            TS,
        )
        .unwrap();

        assert_eq!(
            (report.filled_qty, report.avg_px),
            (Quantity::from(expected_filled_qty), Some(expected_avg_px))
        );
    }

    #[rstest]
    fn test_parse_ws_order_status_report_fails_on_an_invalid_order_id() {
        let mut execution = ws_execution_data(Some(KrakenOrderSide::Buy));
        execution.order_id = String::new();
        execution.cl_ord_id = Some("cl-1".to_string());

        let error = parse_ws_order_status_report(
            &execution,
            &create_mock_instrument(),
            AccountId::from("KRAKEN-001"),
            None,
            TS,
        )
        .unwrap_err();

        assert_eq!(
            error.to_string(),
            "Invalid order_id '' in Kraken execution, cl_ord_id=Some(\"cl-1\")"
        );
    }

    /// The dispatch logs only this message for the fill it drops, so the message names the fill.
    #[rstest]
    fn test_parse_ws_fill_report_names_the_execution_of_an_invalid_order_id() {
        let mut execution = ws_execution_data(Some(KrakenOrderSide::Buy));
        execution.order_id = String::new();
        execution.exec_type = KrakenExecType::Trade;
        execution.exec_id = Some("TRADE-1".to_string());
        execution.last_qty = Some(dec!(1));
        execution.last_price = Some(dec!(100));

        let error = parse_ws_fill_report(
            &execution,
            &create_mock_instrument(),
            AccountId::from("KRAKEN-001"),
            TS,
        )
        .unwrap_err();

        assert_eq!(
            error.to_string(),
            "Invalid order_id '' in Kraken trade execution TRADE-1"
        );
    }

    /// A client order id echo that is not a valid id, which another tool on the account may send,
    /// names no order: the report carries none instead of the read failing.
    #[rstest]
    #[case::empty("")]
    #[case::blank("   ")]
    #[case::non_ascii("ordre-\u{e9}t\u{e9}")]
    fn test_parse_ws_order_status_report_drops_an_invalid_client_order_id(#[case] cl_ord_id: &str) {
        let mut execution = ws_execution_data(Some(KrakenOrderSide::Buy));
        execution.cl_ord_id = Some(cl_ord_id.to_string());

        let report = parse_ws_order_status_report(
            &execution,
            &create_mock_instrument(),
            AccountId::from("KRAKEN-001"),
            None,
            TS,
        )
        .unwrap();

        assert_eq!(report.client_order_id, None);
    }

    /// A trade execution's client order id echo that is not a valid id names no order.
    #[rstest]
    #[case::blank("   ")]
    #[case::non_ascii("ordre-\u{e9}t\u{e9}")]
    fn test_parse_ws_fill_report_drops_an_invalid_client_order_id(#[case] cl_ord_id: &str) {
        let mut execution = ws_execution_data(Some(KrakenOrderSide::Buy));
        execution.exec_type = KrakenExecType::Trade;
        execution.exec_id = Some("TRADE-1".to_string());
        execution.last_qty = Some(dec!(1));
        execution.last_price = Some(dec!(100));
        execution.cl_ord_id = Some(cl_ord_id.to_string());

        let report = parse_ws_fill_report(
            &execution,
            &create_mock_instrument(),
            AccountId::from("KRAKEN-001"),
            TS,
        )
        .unwrap();

        assert_eq!(report.client_order_id, None);
    }

    #[rstest]
    fn test_parse_ws_fill_report_rejects_missing_side() {
        let mut execution = ws_execution_data(None);
        execution.exec_type = KrakenExecType::Trade;
        execution.exec_id = Some("TRADE-1".to_string());
        execution.last_qty = Some(dec!(1));
        execution.last_price = Some(dec!(100));

        let error = parse_ws_fill_report(
            &execution,
            &create_mock_instrument(),
            AccountId::from("KRAKEN-001"),
            TS,
        )
        .expect_err("a trade execution without a side must be rejected");

        assert_eq!(error.to_string(), "Missing side for trade execution");
    }

    fn ws_execution_data(side: Option<KrakenOrderSide>) -> KrakenWsExecutionData {
        KrakenWsExecutionData {
            exec_type: KrakenExecType::Status,
            order_id: "ORDER-1".to_string(),
            cl_ord_id: Some("CLIENT-1".to_string()),
            symbol: Some("BTC/USD".to_string()),
            side,
            order_type: Some(KrakenOrderType::Limit),
            order_qty: Some(dec!(3)),
            display_qty: None,
            limit_price: None,
            order_status: Some(KrakenWsOrderStatus::PartiallyFilled),
            cum_qty: Some(dec!(3)),
            cum_cost: Some(dec!(0.3703703670370370367037037034)),
            avg_price: None,
            time_in_force: Some(KrakenTimeInForce::GoodTilCancelled),
            expire_time: None,
            post_only: Some(false),
            reduce_only: Some(false),
            triggers: None,
            timestamp: "2024-01-01T00:00:00Z".parse().unwrap(),
            exec_id: None,
            last_qty: None,
            last_price: None,
            cost: None,
            liquidity_ind: None,
            fees: None,
            fee_usd_equiv: None,
            reason: None,
        }
    }

    #[rstest]
    fn test_datetime_to_nanos() {
        let dt = "2023-10-06T17:35:55.440295Z".parse::<Timestamp>().unwrap();
        let result = datetime_to_nanos(dt, "test").unwrap();
        assert_eq!(result, UnixNanos::from(1_696_613_755_440_295_000));
    }

    #[rstest]
    fn test_datetime_to_nanos_out_of_range_errors() {
        let dt = "1500-01-01T00:00:00Z".parse::<Timestamp>().unwrap();
        let result = datetime_to_nanos(dt, "test");
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("test"));
    }

    #[rstest]
    fn test_parse_ws_bar() {
        let json = load_test_json("ws_ohlc_update.json");
        let message: KrakenWsRawMessage = serde_json::from_str(&json).unwrap();
        let ohlc: KrakenWsOhlcData = serde_json::from_str(message.data[0].get()).unwrap();

        let instrument = create_mock_instrument();
        let bar = parse_ws_bar(&ohlc, &instrument, TS).unwrap();

        assert_eq!(bar.bar_type.instrument_id(), instrument.id());
        assert_eq!(bar.open, Price::from("106038.2"));
        assert_eq!(bar.high, Price::from("106044.3"));
        assert_eq!(bar.low, Price::from("106038.1"));
        assert_eq!(bar.close, Price::from("106040.1"));
        assert_eq!(bar.volume, Quantity::from("30927.68066226"));

        let spec = bar.bar_type.spec();
        assert_eq!(spec.step.get(), 1);
        assert_eq!(spec.aggregation, BarAggregation::Minute);
        assert_eq!(spec.price_type, PriceType::Last);

        // Verify ts_event is computed as interval_begin + interval (close time)
        // interval_begin is 2023-10-04T16:25:00Z, interval is 1 minute, so close is 16:26:00Z
        let expected_close = ohlc.interval_begin + jiff::SignedDuration::from_mins(1);
        let expected_ts_event =
            UnixNanos::from(u64::try_from(expected_close.as_nanosecond()).unwrap());
        assert_eq!(bar.ts_event, expected_ts_event);
    }

    #[rstest]
    fn test_interval_to_bar_spec() {
        let test_cases = [
            (1, 1, BarAggregation::Minute),
            (5, 5, BarAggregation::Minute),
            (15, 15, BarAggregation::Minute),
            (30, 30, BarAggregation::Minute),
            (60, 1, BarAggregation::Hour),
            (240, 4, BarAggregation::Hour),
            (1440, 1, BarAggregation::Day),
            (10080, 1, BarAggregation::Week),
            (21600, 15, BarAggregation::Day), // 21600 min = 15 days
        ];

        for (interval, expected_step, expected_aggregation) in test_cases {
            let spec = interval_to_bar_spec(interval).unwrap();
            assert_eq!(
                spec.step.get(),
                expected_step,
                "Failed for interval {interval}"
            );
            assert_eq!(
                spec.aggregation, expected_aggregation,
                "Failed for interval {interval}"
            );
            assert_eq!(spec.price_type, PriceType::Last);
        }
    }

    #[rstest]
    fn test_interval_to_bar_spec_invalid() {
        let result = interval_to_bar_spec(999);
        assert!(result.is_err());
    }

    #[rstest]
    fn test_parse_order_response_envelope_returns_order_response_variant() {
        use crate::websocket::spot_v2::enums::KrakenWsMethod;

        let raw = load_test_json("ws_add_order_response_success.json");
        let parsed = parse_order_response(&raw).expect("parse ok");
        match parsed {
            Some(KrakenSpotWsMessage::OrderResponse(resp)) => {
                assert_eq!(resp.method, KrakenWsMethod::AddOrder);
                assert_eq!(resp.req_id, Some(42));
                assert!(resp.success);
            }
            other => panic!("expected OrderResponse, was {other:?}"),
        }
    }

    /// Kraken's documented `batch_add` response carries its per-order results as an array, and
    /// no result states a `success` of its own.
    #[rstest]
    fn test_parse_order_response_decodes_documented_batch_add_result() {
        use crate::websocket::spot_v2::enums::KrakenWsMethod;

        let raw = load_test_json("ws_batch_add_response_doc_example.json");
        let parsed = parse_order_response(&raw).expect("parse ok");
        match parsed {
            Some(KrakenSpotWsMessage::OrderResponse(resp)) => {
                assert_eq!(resp.method, KrakenWsMethod::BatchAdd);
                assert_eq!(resp.req_id, Some(1_234_567_890));
                assert!(resp.success);

                let Some(KrakenWsOrderResponseResult::Batch(orders)) = resp.result else {
                    panic!("Expected batch results array");
                };

                let order_ids: Vec<_> = orders.iter().map(|o| o.order_id.as_deref()).collect();
                assert_eq!(
                    order_ids,
                    [Some("ORDERX-IDXXX-XXXXX1"), Some("ORDERX-IDXXX-XXXXX2")]
                );
            }
            other => panic!("expected OrderResponse, was {other:?}"),
        }
    }

    #[rstest]
    fn test_parse_order_response_returns_none_for_non_order_method() {
        let json = r#"{"method":"subscribe","req_id":1,"success":true}"#;
        let result = parse_order_response(json).expect("parse ok");
        assert!(result.is_none());
    }

    #[rstest]
    fn test_parse_order_response_returns_none_for_data_message() {
        let json = r#"{"channel":"ticker","type":"snapshot","data":[]}"#;
        let result = parse_order_response(json).expect("parse ok");
        assert!(result.is_none());
    }
}
