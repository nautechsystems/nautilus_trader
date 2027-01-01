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

//! Parsers from Lighter streaming payloads to Nautilus domain types.

use anyhow::Context;
use nautilus_core::{UUID4, UnixNanos};
use nautilus_model::{
    data::{
        Bar, BarType, BookOrder, FundingRateUpdate, IndexPriceUpdate, MarkPriceUpdate,
        OrderBookDelta, OrderBookDeltas, OrderBookDepth, QuoteTick, TradeTick, depth::DEPTH10_LEN,
    },
    enums::{
        AccountType, AggregationSource, BookAction, LiquiditySide, OrderSide, OrderStatus,
        OrderType, PositionSide, RecordFlag, TimeInForce, TriggerType,
    },
    events::{
        AccountState, OrderAccepted, OrderCanceled, OrderExpired, OrderFilled, OrderRejected,
        OrderTriggered, OrderUpdated,
    },
    identifiers::{
        AccountId, ClientOrderId, InstrumentId, StrategyId, TradeId, TraderId, VenueOrderId,
    },
    instruments::{BinaryOption, Instrument, InstrumentAny},
    orders::{LIMIT_ORDER_TYPES, STOP_ORDER_TYPES, TRIGGERABLE_ORDER_TYPES},
    reports::{FillReport, OrderStatusReport, PositionStatusReport},
    types::{AccountBalance, Currency, MarginBalance, Money, Price, Quantity},
};
use rust_decimal::Decimal;
use ustr::Ustr;

use crate::{
    common::{
        enums::{
            LighterCandleResolution, LighterOrderKind, LighterOrderSide, LighterOrderStatus,
            LighterOrderTimeInForce, LighterTradeType, LighterTriggerStatus,
            order_side_from_is_ask,
        },
        parse::{
            funding_rate_from_percent, parse_millis_to_nanos, price_from_decimal,
            quantity_from_decimal,
        },
    },
    http::{
        models::{LighterBinaryOptionPosition, LighterOrder, LighterPriceLevel, LighterTrade},
        parse::parse_trade_tick,
    },
    websocket::{
        dispatch::{OrderIdentity, OrderShapeSnapshot, price_to_ticks},
        messages::{
            LighterAsset, LighterMarketStats, LighterPosition, LighterSpotMarketStats,
            LighterTicker, LighterUserStats, LighterWsCandle, LighterWsOrderBook,
        },
    },
};

// Trade fee ticks encode rates: 100 ticks = 1 basis point
const FEE_DECIMALS: u32 = 6;

#[derive(Debug, thiserror::Error)]
#[error("failed to construct Lighter commission: {detail}")]
pub(crate) struct LighterCommissionError {
    detail: String,
}

impl LighterCommissionError {
    pub(crate) fn new(detail: impl Into<String>) -> Self {
        Self {
            detail: detail.into(),
        }
    }
}

/// Parses a Lighter trade stream item into a Nautilus [`TradeTick`].
///
/// # Errors
///
/// Returns an error if the trade cannot be converted into a Nautilus tick.
pub fn parse_ws_trade_tick(
    trade: &LighterTrade,
    instrument: &InstrumentAny,
    ts_init: UnixNanos,
) -> anyhow::Result<TradeTick> {
    parse_trade_tick(trade, instrument, ts_init)
}

/// Parses a Lighter order book update into Nautilus deltas.
///
/// `is_snapshot` must be supplied by the caller because Lighter sends
/// `subscribed/order_book` for the full book on subscription and
/// `update/order_book` for incremental level changes afterwards.
///
/// # Errors
///
/// Returns an error if any price or size cannot be converted.
pub fn parse_ws_order_book_deltas(
    book: &LighterWsOrderBook,
    instrument: &InstrumentAny,
    timestamp_ms: u64,
    is_snapshot: bool,
    ts_init: UnixNanos,
) -> anyhow::Result<OrderBookDeltas> {
    let ts_event = parse_millis_to_nanos(timestamp_ms)?;
    let sequence = u64::try_from(book.nonce).context("negative Lighter book nonce")?;
    let total_levels = book.bids.len() + book.asks.len();

    anyhow::ensure!(
        is_snapshot || total_levels > 0,
        "empty Lighter WebSocket order book update",
    );

    let mut deltas = Vec::with_capacity(total_levels + usize::from(is_snapshot));

    if is_snapshot {
        let mut clear = OrderBookDelta::clear(instrument.id(), sequence, ts_event, ts_init);
        if total_levels == 0 {
            clear.flags |= RecordFlag::F_LAST as u8;
        }

        deltas.push(clear);
    }

    let mut processed = 0_usize;
    for bid in &book.bids {
        processed += 1;
        deltas.push(parse_book_level_delta(
            bid,
            instrument,
            OrderSide::Buy,
            sequence,
            ts_event,
            ts_init,
            book_flags(is_snapshot, processed, total_levels),
        )?);
    }

    for ask in &book.asks {
        processed += 1;
        deltas.push(parse_book_level_delta(
            ask,
            instrument,
            OrderSide::Sell,
            sequence,
            ts_event,
            ts_init,
            book_flags(is_snapshot, processed, total_levels),
        )?);
    }

    OrderBookDeltas::new_checked(instrument.id(), deltas)
        .context("failed to construct OrderBookDeltas from Lighter WebSocket book")
}

/// Parses a full Lighter order book payload into a Nautilus [`OrderBookDepth`].
///
/// Call this only for snapshot or depth payloads that contain the full visible
/// book. Incremental updates should be parsed as deltas.
///
/// # Errors
///
/// Returns an error if any price or size cannot be converted.
pub fn parse_ws_order_book_depth(
    book: &LighterWsOrderBook,
    instrument: &InstrumentAny,
    timestamp_ms: u64,
    ts_init: UnixNanos,
) -> anyhow::Result<OrderBookDepth> {
    let ts_event = parse_millis_to_nanos(timestamp_ms)?;
    let sequence = u64::try_from(book.nonce).context("negative Lighter book nonce")?;
    let price_precision = instrument.price_precision();
    let size_precision = instrument.size_precision();
    let (bids, bid_counts) =
        populate_depth_side(&book.bids, OrderSide::Buy, price_precision, size_precision)?;
    let (asks, ask_counts) =
        populate_depth_side(&book.asks, OrderSide::Sell, price_precision, size_precision)?;

    Ok(OrderBookDepth::new(
        instrument.id(),
        bids,
        asks,
        bid_counts,
        ask_counts,
        RecordFlag::F_SNAPSHOT as u8,
        sequence,
        ts_event,
        ts_init,
    ))
}

fn populate_depth_side(
    levels: &[LighterPriceLevel],
    side: OrderSide,
    price_precision: u8,
    size_precision: u8,
) -> anyhow::Result<([BookOrder; DEPTH10_LEN], [u32; DEPTH10_LEN])> {
    let mut orders = [BookOrder::default(); DEPTH10_LEN];
    let mut counts = [0_u32; DEPTH10_LEN];

    for (idx, level) in levels.iter().take(DEPTH10_LEN).enumerate() {
        orders[idx] = BookOrder::new(
            side,
            price_from_decimal(level.price, price_precision)?,
            quantity_from_decimal(level.size, size_precision)?,
            0,
        );

        counts[idx] = 1;
    }

    for order in orders.iter_mut().skip(levels.len().min(DEPTH10_LEN)) {
        *order = BookOrder::new(
            side,
            Price::zero(price_precision),
            Quantity::zero(size_precision),
            0,
        );
    }

    Ok((orders, counts))
}

/// Parses a Lighter ticker stream payload into a Nautilus [`QuoteTick`].
///
/// Returns `Ok(None)` if either side carries an empty price/size string,
/// which Lighter emits when one book side is currently uninhabited (no
/// resting orders). A one-sided book cannot be expressed as a [`QuoteTick`],
/// so the frame is skipped rather than rejected.
///
/// # Errors
///
/// Returns an error if a non-empty bid or ask field cannot be converted.
pub fn parse_ws_quote_tick(
    ticker: &LighterTicker,
    instrument: &InstrumentAny,
    timestamp_ms: u64,
    ts_init: UnixNanos,
) -> anyhow::Result<Option<QuoteTick>> {
    // Lighter sends zero (or empty string, mapped to zero by the wire deserializer)
    // for a side that currently has no resting orders; a one-sided book cannot be
    // expressed as a `QuoteTick`, so the frame is skipped rather than rejected.
    if ticker.b.price.is_zero()
        || ticker.b.size.is_zero()
        || ticker.a.price.is_zero()
        || ticker.a.size.is_zero()
    {
        return Ok(None);
    }

    let bid_price = price_from_decimal(ticker.b.price, instrument.price_precision())?;
    let ask_price = price_from_decimal(ticker.a.price, instrument.price_precision())?;
    let bid_size = quantity_from_decimal(ticker.b.size, instrument.size_precision())?;
    let ask_size = quantity_from_decimal(ticker.a.size, instrument.size_precision())?;
    let ts_event = parse_millis_to_nanos(timestamp_ms)?;

    QuoteTick::new_checked(
        instrument.id(),
        bid_price,
        ask_price,
        bid_size,
        ask_size,
        ts_event,
        ts_init,
    )
    .map(Some)
    .context("failed to construct QuoteTick from Lighter ticker")
}

/// Parses a Lighter perpetual market-stat update into a mark price update.
///
/// # Errors
///
/// Returns an error if the mark price or timestamp cannot be converted.
pub fn parse_ws_mark_price_update(
    stats: &LighterMarketStats,
    instrument: &InstrumentAny,
    timestamp_ms: u64,
    ts_init: UnixNanos,
) -> anyhow::Result<MarkPriceUpdate> {
    build_price_update(
        instrument,
        stats.mark_price,
        timestamp_ms,
        ts_init,
        MarkPriceUpdate::new,
    )
}

/// Parses a Lighter perpetual market-stat update into an index price update.
///
/// # Errors
///
/// Returns an error if the index price or timestamp cannot be converted.
pub fn parse_ws_index_price_update(
    stats: &LighterMarketStats,
    instrument: &InstrumentAny,
    timestamp_ms: u64,
    ts_init: UnixNanos,
) -> anyhow::Result<IndexPriceUpdate> {
    build_price_update(
        instrument,
        stats.index_price,
        timestamp_ms,
        ts_init,
        IndexPriceUpdate::new,
    )
}

/// Parses a Lighter spot market-stat update into an index price update.
///
/// # Errors
///
/// Returns an error if the index price or timestamp cannot be converted.
pub fn parse_ws_spot_index_price_update(
    stats: &LighterSpotMarketStats,
    instrument: &InstrumentAny,
    timestamp_ms: u64,
    ts_init: UnixNanos,
) -> anyhow::Result<IndexPriceUpdate> {
    build_price_update(
        instrument,
        stats.index_price,
        timestamp_ms,
        ts_init,
        IndexPriceUpdate::new,
    )
}

fn build_price_update<T>(
    instrument: &InstrumentAny,
    price: Decimal,
    timestamp_ms: u64,
    ts_init: UnixNanos,
    constructor: impl FnOnce(InstrumentId, Price, UnixNanos, UnixNanos) -> T,
) -> anyhow::Result<T> {
    let price = price_from_decimal(price, instrument.price_precision())?;
    let ts_event = parse_millis_to_nanos(timestamp_ms)?;
    Ok(constructor(instrument.id(), price, ts_event, ts_init))
}

/// Parses a Lighter perpetual market-stat update into a funding-rate update.
///
/// Lighter exposes `current_funding_rate` as the estimate for the upcoming
/// payment. The `funding_rate` field is the last completed payment, so it is
/// not used for the streaming Nautilus update. The accompanying
/// `funding_timestamp` identifies that completed payment; market stats do not
/// provide the next settlement time.
///
/// # Errors
///
/// Returns an error if the event timestamp cannot be converted.
pub fn parse_ws_funding_rate_update(
    stats: &LighterMarketStats,
    instrument: &InstrumentAny,
    timestamp_ms: u64,
    ts_init: UnixNanos,
) -> anyhow::Result<FundingRateUpdate> {
    let rate = funding_rate_from_percent(stats.current_funding_rate);
    let ts_event = parse_millis_to_nanos(timestamp_ms)?;
    Ok(FundingRateUpdate::new(
        instrument.id(),
        rate,
        Some(60),
        None,
        ts_event,
        ts_init,
    ))
}

/// Parses a Lighter WebSocket candle into a Nautilus [`Bar`] with `ts_event` set to the bar open.
///
/// # Errors
///
/// Returns an error if the OHLCV decimals overflow the instrument's precision, or if the
/// timestamp cannot be converted.
pub fn parse_ws_bar(
    instrument: &InstrumentAny,
    candle: &LighterWsCandle,
    resolution: LighterCandleResolution,
    ts_init: UnixNanos,
) -> anyhow::Result<Bar> {
    let price_precision = instrument.price_precision();
    let size_precision = instrument.size_precision();

    let open = Price::from_decimal_dp(candle.o, price_precision)
        .map_err(|e| anyhow::anyhow!("invalid candle open: {e}"))?;
    let high = Price::from_decimal_dp(candle.h, price_precision)
        .map_err(|e| anyhow::anyhow!("invalid candle high: {e}"))?;
    let low = Price::from_decimal_dp(candle.l, price_precision)
        .map_err(|e| anyhow::anyhow!("invalid candle low: {e}"))?;
    let close = Price::from_decimal_dp(candle.c, price_precision)
        .map_err(|e| anyhow::anyhow!("invalid candle close: {e}"))?;
    let volume = Quantity::from_decimal_dp(candle.v, size_precision)
        .map_err(|e| anyhow::anyhow!("invalid candle volume: {e}"))?;

    let t_ms = u64::try_from(candle.t)
        .map_err(|_| anyhow::anyhow!("negative candle timestamp: {}", candle.t))?;
    let ts_event = parse_millis_to_nanos(t_ms)?;

    let bar_type = BarType::new(
        instrument.id(),
        resolution.to_bar_spec(),
        AggregationSource::External,
    );

    Bar::new_checked(bar_type, open, high, low, close, volume, ts_event, ts_init)
        .map_err(|e| anyhow::anyhow!("invalid candle bar: {e}"))
}

fn parse_book_level_delta(
    level: &LighterPriceLevel,
    instrument: &InstrumentAny,
    side: OrderSide,
    sequence: u64,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
    flags: u8,
) -> anyhow::Result<OrderBookDelta> {
    let price = price_from_decimal(level.price, instrument.price_precision())?;
    let size = quantity_from_decimal(level.size, instrument.size_precision())?;

    let action = if flags & RecordFlag::F_SNAPSHOT as u8 != 0 {
        BookAction::Add
    } else if size.is_zero() {
        BookAction::Delete
    } else {
        BookAction::Update
    };

    let order = BookOrder::new(side, price, size, 0);

    OrderBookDelta::new_checked(
        instrument.id(),
        action,
        order,
        flags,
        sequence,
        ts_event,
        ts_init,
    )
    .context("failed to construct Lighter WebSocket book delta")
}

fn book_flags(is_snapshot: bool, processed: usize, total_levels: usize) -> u8 {
    let mut flags = if is_snapshot {
        RecordFlag::F_SNAPSHOT as u8
    } else {
        0
    };

    if processed == total_levels {
        flags |= RecordFlag::F_LAST as u8;
    }

    flags
}

/// Parses a Lighter account-stream order payload into an [`OrderStatusReport`].
///
/// The venue exposes partial fills implicitly: the order remains in `Open`
/// status with `filled_base_amount > 0`. The mapping promotes such an order
/// to [`OrderStatus::PartiallyFilled`] so downstream consumers do not need to
/// re-derive it.
/// Working and filled order quantities exclude amounts netted by self-trade prevention.
///
/// # Errors
///
/// Returns an error if any quantity, price, or timestamp field cannot be
/// converted, or if the venue order kind, time-in-force, or status has no
/// Nautilus equivalent.
pub fn parse_ws_order_status_report(
    order: &LighterOrder,
    instrument: &InstrumentAny,
    account_id: AccountId,
    ts_init: UnixNanos,
) -> anyhow::Result<OrderStatusReport> {
    let instrument_id = instrument.id();
    let venue_order_id = VenueOrderId::new(order.order_id.as_str());
    let order_side = order
        .side
        .map_or_else(|| order_side_from_is_ask(order.is_ask), nautilus_order_side);
    let mut order_type = nautilus_order_type(order.order_type)?;
    if is_order_triggered(order)
        && order.trigger_price.is_zero()
        && matches!(order_type, OrderType::StopLimit | OrderType::LimitIfTouched)
    {
        order_type = OrderType::Limit;
    }

    let (time_in_force, expire_time) =
        nautilus_time_in_force(order.time_in_force, order.order_expiry)?;
    let post_only = order.time_in_force == LighterOrderTimeInForce::PostOnly;

    let quantity = lighter_order_quantity(order, instrument.size_precision())?;
    let filled_qty = quantity_from_decimal(order.filled_base_amount, instrument.size_precision())?;
    let mut order_status = nautilus_order_status(order.status, &filled_qty)?;
    if order_status == OrderStatus::Accepted
        && is_order_triggered(order)
        && TRIGGERABLE_ORDER_TYPES.contains(&order_type)
    {
        order_status = OrderStatus::Triggered;
    }

    let cancel_reason = order.status.as_cancel_reason();

    let ts_accepted = parse_optional_order_timestamp(order.created_at)?;
    let ts_last = parse_optional_order_timestamp(order.updated_at)?;

    let mut report = OrderStatusReport::new(
        account_id,
        instrument_id,
        None, // client_order_id set below when present
        venue_order_id,
        order_side.into(),
        order_type,
        time_in_force,
        order_status,
        quantity,
        filled_qty,
        ts_accepted,
        ts_last,
        ts_init,
        Some(UUID4::new()),
    )
    .with_post_only(post_only)
    .with_reduce_only(order.reduce_only);

    if !order.client_order_id.is_empty() && order.client_order_id != "0" {
        report = report.with_client_order_id(ClientOrderId::new(order.client_order_id.as_str()));
    }

    if let Some(price) = parse_optional_price(order.price, instrument.price_precision())? {
        report = report.with_price(price);
    }

    if let Some(trigger_price) =
        parse_optional_price(order.trigger_price, instrument.price_precision())?
    {
        report = report.with_trigger_price(trigger_price);
    }

    if STOP_ORDER_TYPES.contains(&order_type) {
        report = report.with_trigger_type(TriggerType::Default);
    }

    if let Some(expire) = expire_time {
        report = report.with_expire_time(expire);
    }

    if let Some(reason) = cancel_reason {
        report = report.with_cancel_reason(reason.to_string());
    }

    // Lighter publishes `parent_order_id` in the venue namespace (matching
    // `order_id`), not the client namespace. Nautilus
    // `OrderStatusReport::parent_order_id` expects a `ClientOrderId`, so
    // populating it from the venue id would mislabel namespaces. Contingency
    // linking for OTO/OCO groups must be applied at the execution-client
    // layer, where the venue-to-client id mapping is tracked.

    Ok(report)
}

pub(crate) fn is_order_triggered(order: &LighterOrder) -> bool {
    order.status == LighterOrderStatus::Open
        && (order.trigger_status == LighterTriggerStatus::Ready
            || (order.trigger_status == LighterTriggerStatus::Na
                && matches!(
                    order.order_type,
                    LighterOrderKind::StopLoss
                        | LighterOrderKind::StopLossLimit
                        | LighterOrderKind::TakeProfit
                        | LighterOrderKind::TakeProfitLimit
                )))
}

/// Parses a Lighter account-trade payload into a [`FillReport`] when the trade
/// involves the supplied account.
///
/// Returns `Ok(None)` if `account_index` is neither the bid nor ask account on
/// the trade. The handler routes account-stream trades through this parser, so
/// crossed pairs the user is not part of (e.g. when sharing a market with
/// other participants) are skipped silently rather than misattributed.
///
/// # Errors
///
/// Returns an error if:
/// - The trade ID, price, size, or timestamp cannot be converted.
/// - The commission calculation overflows or cannot be represented as [`Money`].
pub fn parse_ws_fill_report(
    trade: &LighterTrade,
    account_index: i64,
    instrument: &InstrumentAny,
    account_id: AccountId,
    ts_init: UnixNanos,
) -> anyhow::Result<Option<FillReport>> {
    let Some(fill) = parse_trade_fill(trade, account_index, instrument)? else {
        return Ok(None);
    };

    let order_side = if fill.user_is_bidder {
        OrderSide::Buy
    } else {
        OrderSide::Sell
    };

    let client_order_id = if fill.user_is_bidder {
        client_order_id_from(trade.bid_client_id_str.as_deref(), trade.bid_client_id)
    } else {
        client_order_id_from(trade.ask_client_id_str.as_deref(), trade.ask_client_id)
    };

    Ok(Some(FillReport::new(
        account_id,
        instrument.id(),
        fill.venue_order_id,
        fill.trade_id,
        order_side,
        fill.last_qty,
        fill.last_px,
        fill.commission,
        fill.liquidity_side,
        client_order_id,
        None, // venue_position_id: Lighter perps run NETTING (one position per market)
        fill.ts_event,
        ts_init,
        Some(UUID4::new()),
    )))
}

struct ParsedTradeFill {
    user_is_bidder: bool,
    liquidity_side: LiquiditySide,
    venue_order_id: VenueOrderId,
    trade_id: TradeId,
    last_qty: Quantity,
    last_px: Price,
    commission: Money,
    ts_event: UnixNanos,
}

fn parse_trade_fill(
    trade: &LighterTrade,
    account_index: i64,
    instrument: &InstrumentAny,
) -> anyhow::Result<Option<ParsedTradeFill>> {
    let user_is_bidder = trade.bid_account_id == account_index;
    let user_is_asker = trade.ask_account_id == account_index;
    if !user_is_bidder && !user_is_asker {
        return Ok(None);
    }

    // `is_maker_ask` says which book side rested as the maker; combined with
    // which side the user filled, that determines whether the user provided
    // or removed liquidity.
    let liquidity_side = if user_is_asker == trade.is_maker_ask {
        LiquiditySide::Maker
    } else {
        LiquiditySide::Taker
    };

    let venue_order_id = trade_venue_order_id(trade, user_is_bidder);
    let trade_id = parse_lighter_trade_id(trade)?;
    let last_qty = quantity_from_decimal(trade.size, instrument.size_precision())?;
    let last_px = price_from_decimal(trade.price, instrument.price_precision())?;
    let (fee_ticks, integrator_fee_ticks) = trade_fee_ticks(trade, liquidity_side);
    let commission = lighter_fee_to_commission(
        fee_ticks,
        integrator_fee_ticks,
        trade,
        instrument.quote_currency(),
    )?;
    let timestamp_ms =
        u64::try_from(trade.timestamp).context("negative Lighter trade timestamp")?;
    let ts_event = parse_millis_to_nanos(timestamp_ms)?;

    Ok(Some(ParsedTradeFill {
        user_is_bidder,
        liquidity_side,
        venue_order_id,
        trade_id,
        last_qty,
        last_px,
        commission,
        ts_event,
    }))
}

pub(crate) fn parse_lighter_trade_id(trade: &LighterTrade) -> anyhow::Result<TradeId> {
    match trade.trade_id_str.as_deref() {
        Some(s) => TradeId::new_checked(s),
        None => TradeId::new_checked(trade.trade_id.to_string()),
    }
    .context("invalid Lighter trade identifier")
}

/// Parsed `OrderUpdated` fields awaiting dispatch-time `causation_id` resolution.
#[derive(Clone, Debug)]
pub(crate) struct ParsedOrderUpdated {
    pub(crate) trader_id: TraderId,
    pub(crate) strategy_id: StrategyId,
    pub(crate) instrument_id: InstrumentId,
    pub(crate) client_order_id: ClientOrderId,
    pub(crate) quantity: Quantity,
    pub(crate) event_id: UUID4,
    pub(crate) ts_event: UnixNanos,
    pub(crate) ts_init: UnixNanos,
    pub(crate) reconciliation: bool,
    pub(crate) venue_order_id: Option<VenueOrderId>,
    pub(crate) account_id: Option<AccountId>,
    pub(crate) price: Option<Price>,
    pub(crate) trigger_price: Option<Price>,
}

impl ParsedOrderUpdated {
    pub(crate) fn into_event(self, causation_id: Option<UUID4>) -> OrderUpdated {
        OrderUpdated::new(
            self.trader_id,
            self.strategy_id,
            self.instrument_id,
            self.client_order_id,
            self.quantity,
            self.event_id,
            self.ts_event,
            self.ts_init,
            self.reconciliation,
            self.venue_order_id,
            self.account_id,
            self.price,
            self.trigger_price,
            None,
            false,
            causation_id,
        )
    }
}

/// Parsed `OrderCanceled` fields awaiting dispatch-time `causation_id` resolution.
#[derive(Clone, Debug)]
pub(crate) struct ParsedOrderCanceled {
    pub(crate) trader_id: TraderId,
    pub(crate) strategy_id: StrategyId,
    pub(crate) instrument_id: InstrumentId,
    pub(crate) client_order_id: ClientOrderId,
    pub(crate) event_id: UUID4,
    pub(crate) ts_event: UnixNanos,
    pub(crate) ts_init: UnixNanos,
    pub(crate) venue_order_id: Option<VenueOrderId>,
    pub(crate) account_id: Option<AccountId>,
    pub(crate) reason: Option<Ustr>,
}

impl ParsedOrderCanceled {
    pub(crate) fn into_event(self, causation_id: Option<UUID4>) -> OrderCanceled {
        OrderCanceled::new(
            self.trader_id,
            self.strategy_id,
            self.instrument_id,
            self.client_order_id,
            self.event_id,
            self.ts_event,
            self.ts_init,
            false,
            self.venue_order_id,
            self.account_id,
            self.reason,
            causation_id,
        )
    }
}

/// Outcome of [`parse_lighter_order_event`] for tracked orders.
///
/// The execution consumption loop maps these intermediate events into
/// [`nautilus_model::events::OrderEventAny`] variants for tracked orders;
/// untracked orders flow through the `OrderStatusReport` path instead.
#[derive(Clone, Debug)]
#[allow(clippy::large_enum_variant)]
pub(crate) enum ParsedOrderEvent {
    Accepted(OrderAccepted),
    Canceled(ParsedOrderCanceled),
    Expired(OrderExpired),
    Triggered(OrderTriggered),
    Rejected(OrderRejected),
    Updated(ParsedOrderUpdated),
    UpdatedThenTriggered {
        updated: ParsedOrderUpdated,
        triggered: OrderTriggered,
    },
}

/// Inputs that the consumption-loop dispatcher hands to
/// [`parse_lighter_order_event`] for an acknowledged `Pending` or `Open`
/// frame. The dispatcher precomputes the acceptance and trigger flags and
/// compares the frame with the stored order snapshot. The parser uses the
/// flags to pick the event without reading dispatch state.
///
/// `shape_changed` compares quantity, price, and trigger price with the stored
/// snapshot and is meaningful only after `OrderAccepted` has been emitted.
#[derive(Clone, Copy, Debug)]
pub(crate) struct OpenFrameContext {
    pub(crate) accepted_already_emitted: bool,
    pub(crate) triggered_already_emitted: bool,
    pub(crate) shape_changed: bool,
}

/// Extract the mutable shape (qty / price / trigger) from a Lighter order
/// payload so the dispatcher can diff against the stored snapshot. Returns
/// the values in the instrument's precision so equality is well-defined.
///
/// # Errors
///
/// Returns an error if any price or quantity field cannot be converted at
/// the instrument's precision.
pub(crate) fn lighter_order_shape(
    order: &LighterOrder,
    instrument: &InstrumentAny,
    order_type: OrderType,
) -> anyhow::Result<OrderShapeSnapshot> {
    let quantity = lighter_order_quantity(order, instrument.size_precision())?;

    let price = if LIMIT_ORDER_TYPES.contains(&order_type) {
        parse_optional_price(order.price, instrument.price_precision())?
    } else {
        None
    };

    let trigger_price = if STOP_ORDER_TYPES.contains(&order_type) {
        parse_optional_price(order.trigger_price, instrument.price_precision())?
    } else {
        None
    };

    Ok(OrderShapeSnapshot {
        quantity,
        price,
        trigger_price,
    })
}

fn lighter_order_quantity(order: &LighterOrder, precision: u8) -> anyhow::Result<Quantity> {
    let mut amount = order.initial_base_amount;

    // Reduce lowers remaining without a fill; cancellations also zero remaining
    if !order.status.is_terminal() || order.status == LighterOrderStatus::Filled {
        let effective = order
            .filled_base_amount
            .checked_add(order.remaining_base_amount)
            .context("Lighter order quantity overflow")?;

        if effective > Decimal::ZERO && effective < amount {
            amount = effective;
        }
    }

    quantity_from_decimal(amount, precision)
}

/// Build a typed order event from a Lighter `account_orders` payload, using
/// the identity context captured at submit time.
///
/// The caller (the execution consumption loop) decides between this path and
/// the [`OrderStatusReport`] fallback based on whether the cloid is in
/// `WsDispatchState::order_identities`. Returns `None` for `InProgress` and
/// unchanged `Filled` frames. A changed `Filled` frame produces `Updated`;
/// actual fills flow through the trade stream via [`parse_lighter_order_filled`].
/// Lighter `Pending` means the venue has
/// acknowledged the order, so it follows the accepted/update path without
/// the `Open`-only trigger transition.
///
/// The `Open` branch decision matrix (in order):
///
/// - Already accepted with a fresh trigger and a changed shape
///   -> `Updated`, then `Triggered`.
/// - An open conditional limit with `Ready` or `Na` trigger status and no prior trigger -> `Triggered`.
/// - Not yet accepted -> `Accepted` (the dispatcher seeds the shape
///   snapshot so subsequent diffs are meaningful).
/// - Already accepted and the order shape changed (qty / price / trigger)
///   -> `Updated` (the dispatcher refreshes the shape snapshot).
/// - Already accepted with no shape change -> `None` (snapshot replay).
///
/// # Errors
///
/// Returns an error if any price, quantity, or timestamp field cannot be
/// converted, or if the venue order status is unknown.
#[expect(
    clippy::too_many_arguments,
    reason = "identity and the precomputed open-frame context are independent inputs threaded by the caller"
)]
pub(crate) fn parse_lighter_order_event(
    order: &LighterOrder,
    instrument: &InstrumentAny,
    identity: &OrderIdentity,
    cloid: ClientOrderId,
    account_id: AccountId,
    trader_id: TraderId,
    open_ctx: OpenFrameContext,
    ts_init: UnixNanos,
) -> anyhow::Result<Option<ParsedOrderEvent>> {
    let venue_order_id = VenueOrderId::new(order.order_id.as_str());
    let ts_event = parse_optional_order_timestamp(order.updated_at)?;
    let ts_accept = parse_optional_order_timestamp(order.created_at)?;

    match order.status {
        LighterOrderStatus::InProgress => Ok(None),
        LighterOrderStatus::Pending | LighterOrderStatus::Open => {
            let fresh_trigger = is_order_triggered(order)
                && TRIGGERABLE_ORDER_TYPES.contains(&identity.order_type)
                && !open_ctx.triggered_already_emitted;

            let make_triggered = || {
                OrderTriggered::new(
                    trader_id,
                    identity.strategy_id,
                    identity.instrument_id,
                    cloid,
                    UUID4::new(),
                    ts_event,
                    ts_init,
                    false,
                    Some(venue_order_id),
                    Some(account_id),
                    None,
                )
            };

            if fresh_trigger && open_ctx.accepted_already_emitted && open_ctx.shape_changed {
                let updated = parse_lighter_order_updated_data(
                    order, instrument, identity, cloid, account_id, trader_id, ts_init,
                )?;
                let triggered = make_triggered();

                Ok(Some(ParsedOrderEvent::UpdatedThenTriggered {
                    updated,
                    triggered,
                }))
            } else if fresh_trigger {
                let triggered = make_triggered();

                Ok(Some(ParsedOrderEvent::Triggered(triggered)))
            } else if !open_ctx.accepted_already_emitted {
                let accepted = OrderAccepted::new(
                    trader_id,
                    identity.strategy_id,
                    identity.instrument_id,
                    cloid,
                    venue_order_id,
                    account_id,
                    UUID4::new(),
                    ts_accept,
                    ts_init,
                    false,
                    None,
                );

                Ok(Some(ParsedOrderEvent::Accepted(accepted)))
            } else if open_ctx.shape_changed {
                let updated = parse_lighter_order_updated_data(
                    order, instrument, identity, cloid, account_id, trader_id, ts_init,
                )?;
                Ok(Some(ParsedOrderEvent::Updated(updated)))
            } else {
                Ok(None)
            }
        }
        LighterOrderStatus::Filled => {
            if open_ctx.accepted_already_emitted && open_ctx.shape_changed {
                let updated = parse_lighter_order_updated_data(
                    order, instrument, identity, cloid, account_id, trader_id, ts_init,
                )?;
                Ok(Some(ParsedOrderEvent::Updated(updated)))
            } else {
                Ok(None)
            }
        }
        LighterOrderStatus::CanceledExpired => {
            let expired = OrderExpired::new(
                trader_id,
                identity.strategy_id,
                identity.instrument_id,
                cloid,
                UUID4::new(),
                ts_event,
                ts_init,
                false,
                Some(venue_order_id),
                Some(account_id),
                None,
            );

            Ok(Some(ParsedOrderEvent::Expired(expired)))
        }
        LighterOrderStatus::CanceledPostOnly
            if !open_ctx.accepted_already_emitted && order.filled_base_amount.is_zero() =>
        {
            let rejected = OrderRejected::new(
                trader_id,
                identity.strategy_id,
                identity.instrument_id,
                cloid,
                account_id,
                Ustr::from("post-only"),
                UUID4::new(),
                ts_event,
                ts_init,
                false,
                true, // due_post_only
                None,
            );

            Ok(Some(ParsedOrderEvent::Rejected(rejected)))
        }
        LighterOrderStatus::CanceledPostOnly
        | LighterOrderStatus::Canceled
        | LighterOrderStatus::CanceledReduceOnly
        | LighterOrderStatus::CanceledPositionNotAllowed
        | LighterOrderStatus::CanceledMarginNotAllowed
        | LighterOrderStatus::CanceledTooMuchSlippage
        | LighterOrderStatus::CanceledNotEnoughLiquidity
        | LighterOrderStatus::CanceledSelfTrade
        | LighterOrderStatus::CanceledOco
        | LighterOrderStatus::CanceledChild
        | LighterOrderStatus::CanceledLiquidation
        | LighterOrderStatus::CanceledInvalidBalance => {
            let canceled = ParsedOrderCanceled {
                trader_id,
                strategy_id: identity.strategy_id,
                instrument_id: identity.instrument_id,
                client_order_id: cloid,
                event_id: UUID4::new(),
                ts_event,
                ts_init,
                venue_order_id: Some(venue_order_id),
                account_id: Some(account_id),
                reason: order.status.as_cancel_reason().map(Ustr::from),
            };

            Ok(Some(ParsedOrderEvent::Canceled(canceled)))
        }
        LighterOrderStatus::Unknown => Err(unmapped_order_status()),
    }
}

fn parse_lighter_order_updated_data(
    order: &LighterOrder,
    instrument: &InstrumentAny,
    identity: &OrderIdentity,
    cloid: ClientOrderId,
    account_id: AccountId,
    trader_id: TraderId,
    ts_init: UnixNanos,
) -> anyhow::Result<ParsedOrderUpdated> {
    let shape = lighter_order_shape(order, instrument, identity.order_type)?;
    parsed_order_updated_from_shape(
        order, shape, identity, cloid, account_id, trader_id, ts_init,
    )
}

fn parsed_order_updated_from_shape(
    order: &LighterOrder,
    shape: OrderShapeSnapshot,
    identity: &OrderIdentity,
    cloid: ClientOrderId,
    account_id: AccountId,
    trader_id: TraderId,
    ts_init: UnixNanos,
) -> anyhow::Result<ParsedOrderUpdated> {
    let shape = identity.normalize_shape(shape);
    let ts_event = parse_optional_order_timestamp(order.updated_at)?;
    let venue_order_id = VenueOrderId::new(order.order_id.as_str());

    // A terminal filled reduction must close an order even if an upsize is pending
    let reconciliation = order.status == LighterOrderStatus::Filled
        && shape.quantity.as_decimal() < order.initial_base_amount;
    Ok(ParsedOrderUpdated {
        trader_id,
        strategy_id: identity.strategy_id,
        instrument_id: identity.instrument_id,
        client_order_id: cloid,
        quantity: shape.quantity,
        event_id: UUID4::new(),
        ts_event,
        ts_init,
        reconciliation,
        venue_order_id: Some(venue_order_id),
        account_id: Some(account_id),
        price: shape.price,
        trigger_price: shape.trigger_price,
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "order update construction threads identity, timestamps, and optional causation"
)]
pub(crate) fn parse_lighter_order_updated(
    order: &LighterOrder,
    instrument: &InstrumentAny,
    identity: &OrderIdentity,
    cloid: ClientOrderId,
    account_id: AccountId,
    trader_id: TraderId,
    ts_init: UnixNanos,
    causation_id: Option<UUID4>,
) -> anyhow::Result<OrderUpdated> {
    Ok(parse_lighter_order_updated_data(
        order, instrument, identity, cloid, account_id, trader_id, ts_init,
    )?
    .into_event(causation_id))
}

#[expect(
    clippy::too_many_arguments,
    reason = "order update construction threads identity, timestamps, and optional causation"
)]
pub(crate) fn order_updated_from_shape(
    order: &LighterOrder,
    shape: OrderShapeSnapshot,
    identity: &OrderIdentity,
    cloid: ClientOrderId,
    account_id: AccountId,
    trader_id: TraderId,
    ts_init: UnixNanos,
    causation_id: Option<UUID4>,
) -> anyhow::Result<OrderUpdated> {
    Ok(parsed_order_updated_from_shape(
        order, shape, identity, cloid, account_id, trader_id, ts_init,
    )?
    .into_event(causation_id))
}

/// Build an [`OrderFilled`] event from a Lighter `account_trades` payload,
/// using the identity context captured at submit time.
///
/// Returns `Ok(None)` if the trade does not involve `account_index` (the
/// venue forwards crossed pairs the account is not part of on the same
/// channel). The caller deduplicates by `TradeId` to drop repeats on
/// reconnect.
///
/// # Errors
///
/// Returns an error if:
/// - The trade ID, price, size, or timestamp cannot be converted.
/// - The commission calculation overflows or cannot be represented as [`Money`].
#[expect(
    clippy::too_many_arguments,
    reason = "identity and account context are independent inputs threaded by the dispatcher"
)]
pub(crate) fn parse_lighter_order_filled(
    trade: &LighterTrade,
    instrument: &InstrumentAny,
    identity: &OrderIdentity,
    cloid: ClientOrderId,
    account_id: AccountId,
    trader_id: TraderId,
    account_index: i64,
    ts_init: UnixNanos,
) -> anyhow::Result<Option<OrderFilled>> {
    let Some(fill) = parse_trade_fill(trade, account_index, instrument)? else {
        return Ok(None);
    };

    Ok(Some(OrderFilled::new(
        trader_id,
        identity.strategy_id,
        identity.instrument_id,
        cloid,
        fill.venue_order_id,
        account_id,
        fill.trade_id,
        identity.order_side,
        identity.order_type,
        fill.last_qty,
        fill.last_px,
        instrument.quote_currency(),
        fill.liquidity_side,
        UUID4::new(),
        fill.ts_event,
        ts_init,
        false, // reconciliation
        None,  // venue_position_id: Lighter perps run NETTING
        Some(fill.commission),
        None,
        None,
    )))
}

/// Parses a Lighter position payload into a [`PositionStatusReport`].
///
/// Callers pass the wall-clock arrival time captured by the handler;
/// optional frame `transaction_time` values remain raw metadata.
///
/// # Errors
///
/// Returns an error if the size or entry price cannot be converted.
pub fn parse_ws_position_status_report(
    position: &LighterPosition,
    instrument: &InstrumentAny,
    account_id: AccountId,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
) -> anyhow::Result<PositionStatusReport> {
    let quantity = quantity_from_decimal(position.position, instrument.size_precision())?;
    let position_side = if quantity.is_zero() {
        PositionSide::Flat
    } else if position.sign < 0 {
        PositionSide::Short
    } else {
        PositionSide::Long
    };

    let avg_px_open = if position_side == PositionSide::Flat {
        None
    } else {
        Some(position.avg_entry_price)
    };

    let mut report = PositionStatusReport::new(
        account_id,
        instrument.id(),
        position_side,
        quantity,
        ts_event,
        ts_init,
        Some(UUID4::new()),
        None, // venue_position_id: NETTING, Nautilus identifies by instrument
        avg_px_open,
    );

    report.liquidation_price = Some(position.liquidation_price);
    Ok(report)
}

pub(crate) fn binary_option_settlement_cap(bo: &BinaryOption) -> Option<i32> {
    bo.info
        .as_ref()
        .and_then(|params| params.get_i64("settlement_cap"))
        .and_then(|cap| i32::try_from(cap).ok())
        .or_else(|| {
            let max_price = bo.max_price?;
            let max_ticks = price_to_ticks(&max_price, bo.price_precision).ok()?;
            i32::try_from(max_ticks).ok()?.checked_add(1)
        })
}

pub(crate) fn binary_option_full_payout(instrument: &InstrumentAny) -> Option<Decimal> {
    let InstrumentAny::BinaryOption(bo) = instrument else {
        return None;
    };

    let settlement_cap = binary_option_settlement_cap(bo)?;
    (settlement_cap > 0)
        .then(|| Decimal::new(i64::from(settlement_cap), u32::from(bo.price_precision)))
}

/// Parses a Lighter binary option position payload into a [`PositionStatusReport`].
///
/// Maps `sign = 1` to [`PositionSide::Long`] (long YES) and `sign = -1` to
/// [`PositionSide::Short`] (short YES) with non-negative `size`. Converts a NO
/// average entry price to `full_payout - avg_entry_price` in YES terms. Maps a
/// zero `size` to [`PositionSide::Flat`] with `avg_px_open = None`.
///
/// # Errors
///
/// Returns an error if `instrument` is not a [`BinaryOption`] with a positive
/// full payout, `sign` is not `-1` or `1`, `size` or `entry_quote` is negative,
/// `size` loses precision or fails [`Quantity`] conversion at the instrument
/// precision, or a nonzero position has `avg_entry_price` outside
/// `[0, full_payout]`.
pub fn parse_ws_binary_option_position_status_report(
    position: &LighterBinaryOptionPosition,
    instrument: &InstrumentAny,
    account_id: AccountId,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
) -> anyhow::Result<PositionStatusReport> {
    let full_payout = binary_option_full_payout(instrument).ok_or_else(|| {
        anyhow::anyhow!(
            "Lighter binary option full payout unavailable for {}",
            instrument.id(),
        )
    })?;

    anyhow::ensure!(
        position.sign == 1 || position.sign == -1,
        "invalid Lighter binary option position sign {}, expected -1 or 1",
        position.sign,
    );
    anyhow::ensure!(
        position.entry_quote >= Decimal::ZERO,
        "negative Lighter binary option entry_quote `{}` for {}",
        position.entry_quote,
        instrument.id(),
    );

    let quantity = quantity_from_decimal(position.size, instrument.size_precision())?;
    anyhow::ensure!(
        quantity.as_decimal() == position.size,
        "Lighter binary option position size `{}` loses precision at size_precision={} for {}",
        position.size,
        instrument.size_precision(),
        instrument.id(),
    );

    let (position_side, avg_px_open) = if quantity.is_zero() {
        (PositionSide::Flat, None)
    } else {
        anyhow::ensure!(
            position.avg_entry_price >= Decimal::ZERO && position.avg_entry_price <= full_payout,
            "Lighter binary option avg_entry_price `{}` outside [0, {full_payout}] for {}",
            position.avg_entry_price,
            instrument.id(),
        );

        if position.sign > 0 {
            (PositionSide::Long, Some(position.avg_entry_price))
        } else {
            let yes_avg_entry_price = full_payout
                .checked_sub(position.avg_entry_price)
                .context("Lighter binary option NO average entry price underflow")?;
            (PositionSide::Short, Some(yes_avg_entry_price))
        }
    };

    Ok(PositionStatusReport::new(
        account_id,
        instrument.id(),
        position_side,
        quantity,
        ts_event,
        ts_init,
        Some(UUID4::new()),
        None,
        avg_px_open,
    ))
}

/// Builds the per-asset [`AccountBalance`] before applying `user_stats.available_balance`.
///
/// The total is `balance + margin_balance`, and `locked_balance` reserves resting spot orders.
/// The account-state reconciler then caps settlement-currency free funds at
/// `max(user_stats.available_balance, 0)`. [`MarginBalance`] reports account-wide margin separately.
///
/// # Errors
///
/// Returns an error if `AccountBalance::from_total_and_locked` rejects
/// the computed values.
pub fn account_balance_from_lighter_asset(asset: &LighterAsset) -> anyhow::Result<AccountBalance> {
    let currency = Currency::get_or_create_crypto(asset.symbol);
    let total = asset.balance + asset.margin_balance;
    let locked = asset.locked_balance;
    AccountBalance::from_total_and_locked(total, locked, currency)
        .context("failed to construct Lighter account balance")
}

/// Builds the cross-margin [`MarginBalance`] from a `user_stats` frame.
///
/// This compatibility entry point uses USDC. Deployment-aware clients call
/// [`margin_balance_from_user_stats_with_currency`].
///
/// `user_stats` is the deployment's perp-side settlement-currency rollup. We derive:
/// - `initial = max(collateral - available_balance, 0)`: collateral
///   currently allocated to open positions/orders
/// - `maintenance = 0`: Lighter does not publish maintenance margin on
///   `user_stats`. `margin_usage` looks like a maintenance ratio but is
///   actually the initial-margin-usage percentage
///   (`(collateral - available) / collateral * 100`), so it carries no
///   information about maintenance. Computing maintenance per-position
///   from the positions stream would be more accurate; until that's
///   wired we report zero rather than fabricate a value.
///
/// `instrument_id = None` routes this into `MarginAccount.account_margins`
/// (cross margin keyed by currency), which is what the portfolio reads for
/// venues running unified cross-margin mode.
///
/// # Errors
///
/// Returns an error if either `Money::from_decimal` call rejects the value.
pub fn margin_balance_from_user_stats(stats: &LighterUserStats) -> anyhow::Result<MarginBalance> {
    margin_balance_from_user_stats_with_currency(stats, Currency::get_or_create_crypto("USDC"))
}

/// Builds the cross-margin [`MarginBalance`] in the supplied settlement currency.
///
/// # Errors
///
/// Returns an error if either `Money::from_decimal` call rejects the value.
pub fn margin_balance_from_user_stats_with_currency(
    stats: &LighterUserStats,
    settlement_currency: Currency,
) -> anyhow::Result<MarginBalance> {
    let initial_dec = (stats.collateral - stats.available_balance).max(Decimal::ZERO);
    let initial = Money::from_decimal(initial_dec, settlement_currency)
        .map_err(|e| anyhow::anyhow!("failed to construct initial margin: {e}"))?;
    let maintenance = Money::zero(settlement_currency);
    Ok(MarginBalance::new(initial, maintenance, None))
}

/// Assembles the unified [`AccountState`] from already-parsed components.
///
/// The reconciler in the `websocket::account_state` module owns the latest
/// snapshot of each input stream and calls this once per emission.
/// `AccountType::Margin` is invariant for Lighter; `base_currency` is `None`
/// because the account holds multiple spot currencies.
#[must_use]
pub fn build_unified_account_state(
    balances: Vec<AccountBalance>,
    margin: Option<MarginBalance>,
    account_id: AccountId,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
) -> AccountState {
    let margins = margin.map_or_default(|m| vec![m]);

    AccountState::new(
        account_id,
        AccountType::Margin,
        balances,
        margins,
        true,
        UUID4::new(),
        ts_event,
        ts_init,
        None,
    )
}

/// Largest ten-digit Unix timestamp. Lighter order frames deliver `created_at` and
/// `updated_at` in seconds or milliseconds depending on the frame source, so parsing
/// normalizes second-scale values before nanosecond conversion.
const UNIX_TIMESTAMP_SECONDS_MAX: i64 = 9_999_999_999;

pub(crate) fn parse_optional_order_timestamp(timestamp: i64) -> anyhow::Result<UnixNanos> {
    if timestamp <= 0 {
        return Ok(UnixNanos::default());
    }

    let millis = if timestamp <= UNIX_TIMESTAMP_SECONDS_MAX {
        timestamp * 1_000
    } else {
        timestamp
    };

    parse_millis_to_nanos(millis as u64)
}

fn parse_optional_price(value: Decimal, precision: u8) -> anyhow::Result<Option<Price>> {
    if value.is_zero() {
        return Ok(None);
    }

    Price::from_decimal_dp(value, precision)
        .map(Some)
        .map_err(|e| anyhow::anyhow!("invalid price `{value}` at precision {precision}: {e}"))
}

const fn trade_fee_ticks(
    trade: &LighterTrade,
    liquidity_side: LiquiditySide,
) -> (Option<i32>, Option<i32>) {
    match liquidity_side {
        LiquiditySide::Maker => (trade.maker_fee, trade.integrator_maker_fee),
        _ => (trade.taker_fee, trade.integrator_taker_fee),
    }
}

fn lighter_fee_to_commission(
    fee_ticks: Option<i32>,
    integrator_fee_ticks: Option<i32>,
    trade: &LighterTrade,
    currency: Currency,
) -> Result<Money, LighterCommissionError> {
    if trade.trade_type == LighterTradeType::MarketSettlement {
        return Ok(Money::zero(currency));
    }

    let total_ticks =
        i64::from(fee_ticks.unwrap_or(0)) + i64::from(integrator_fee_ticks.unwrap_or(0));

    if total_ticks == 0 {
        return Ok(Money::zero(currency));
    }

    let rate = Decimal::new(total_ticks, FEE_DECIMALS);
    let amount = rate
        .checked_mul(trade.size)
        .and_then(|amount| amount.checked_mul(trade.price))
        .ok_or_else(|| LighterCommissionError::new("overflow calculating fee amount"))?;
    Money::from_decimal(amount, currency).map_err(|e| LighterCommissionError::new(e.to_string()))
}

fn nautilus_order_side(side: LighterOrderSide) -> OrderSide {
    match side {
        LighterOrderSide::Buy => OrderSide::Buy,
        LighterOrderSide::Sell => OrderSide::Sell,
    }
}

fn nautilus_order_type(kind: LighterOrderKind) -> anyhow::Result<OrderType> {
    match kind {
        LighterOrderKind::Limit => Ok(OrderType::Limit),
        LighterOrderKind::Market => Ok(OrderType::Market),
        LighterOrderKind::StopLoss => Ok(OrderType::StopMarket),
        LighterOrderKind::StopLossLimit => Ok(OrderType::StopLimit),
        LighterOrderKind::TakeProfit => Ok(OrderType::MarketIfTouched),
        LighterOrderKind::TakeProfitLimit => Ok(OrderType::LimitIfTouched),
        LighterOrderKind::Twap
        | LighterOrderKind::TwapSub
        | LighterOrderKind::Liquidation
        | LighterOrderKind::Other => Err(anyhow::anyhow!(
            "Lighter `{kind:?}` has no Nautilus order-type equivalent",
        )),
    }
}

fn nautilus_time_in_force(
    tif: LighterOrderTimeInForce,
    order_expiry: i64,
) -> anyhow::Result<(TimeInForce, Option<UnixNanos>)> {
    match tif {
        LighterOrderTimeInForce::ImmediateOrCancel => Ok((TimeInForce::Ioc, None)),
        LighterOrderTimeInForce::PostOnly | LighterOrderTimeInForce::GoodTillTime => {
            // Lighter uses positive expiry for GTD and nonpositive expiry for GTC;
            // PostOnly uses the same expiry field plus an independent report flag.
            if order_expiry > 0 {
                match parse_millis_to_nanos(order_expiry as u64) {
                    Ok(expiry) => Ok((TimeInForce::Gtd, Some(expiry))),
                    Err(_) => Ok((TimeInForce::Gtc, None)),
                }
            } else {
                Ok((TimeInForce::Gtc, None))
            }
        }
        LighterOrderTimeInForce::Unknown => Err(anyhow::anyhow!(
            "Lighter unknown time-in-force has no Nautilus equivalent",
        )),
    }
}

fn nautilus_order_status(
    status: LighterOrderStatus,
    filled_qty: &Quantity,
) -> anyhow::Result<OrderStatus> {
    Ok(match status {
        LighterOrderStatus::InProgress => OrderStatus::Submitted,
        LighterOrderStatus::Pending | LighterOrderStatus::Open => {
            if filled_qty.is_zero() {
                OrderStatus::Accepted
            } else {
                OrderStatus::PartiallyFilled
            }
        }
        LighterOrderStatus::Filled => OrderStatus::Filled,
        LighterOrderStatus::CanceledExpired => OrderStatus::Expired,
        LighterOrderStatus::CanceledPostOnly if filled_qty.is_zero() => OrderStatus::Rejected,
        LighterOrderStatus::CanceledPostOnly
        | LighterOrderStatus::Canceled
        | LighterOrderStatus::CanceledReduceOnly
        | LighterOrderStatus::CanceledPositionNotAllowed
        | LighterOrderStatus::CanceledMarginNotAllowed
        | LighterOrderStatus::CanceledTooMuchSlippage
        | LighterOrderStatus::CanceledNotEnoughLiquidity
        | LighterOrderStatus::CanceledSelfTrade
        | LighterOrderStatus::CanceledOco
        | LighterOrderStatus::CanceledChild
        | LighterOrderStatus::CanceledLiquidation
        | LighterOrderStatus::CanceledInvalidBalance => OrderStatus::Canceled,
        LighterOrderStatus::Unknown => return Err(unmapped_order_status()),
    })
}

fn unmapped_order_status() -> anyhow::Error {
    anyhow::anyhow!("Lighter unknown order status has no Nautilus equivalent")
}

pub(crate) fn trade_venue_order_id(trade: &LighterTrade, user_is_bidder: bool) -> VenueOrderId {
    if user_is_bidder {
        venue_order_id_from(trade.bid_id_str.as_deref(), trade.bid_id)
    } else {
        venue_order_id_from(trade.ask_id_str.as_deref(), trade.ask_id)
    }
}

/// Resolve a venue order id from the venue-provided string field, falling
/// back to the numeric `i64` mirror when the string field is absent.
fn venue_order_id_from(str_field: Option<&str>, numeric_fallback: i64) -> VenueOrderId {
    match str_field {
        Some(s) => VenueOrderId::new(s),
        None => VenueOrderId::new(numeric_fallback.to_string()),
    }
}

/// Resolve an optional client order id from the venue's string field, treating
/// empty and the sentinel `"0"` as absent; falls back to the numeric `i64`
/// mirror when the string field is `None`.
fn client_order_id_from(str_field: Option<&str>, numeric_fallback: i64) -> Option<ClientOrderId> {
    match str_field {
        Some(s) if !s.is_empty() && s != "0" => Some(ClientOrderId::new(s)),
        None if numeric_fallback != 0 => Some(ClientOrderId::new(numeric_fallback.to_string())),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use nautilus_core::Params;
    use nautilus_model::{
        enums::{AssetClass, AvgPxReconciliation, BarAggregation, PriceType},
        identifiers::{InstrumentId, StrategyId, Symbol, Venue},
        instruments::CryptoPerpetual,
        types::{Price, Quantity, currency::Currency},
    };
    use rstest::rstest;
    use ustr::Ustr;

    use super::*;
    use crate::{
        common::{enums::LighterTradeType, parse::parse_price_from_ticks},
        http::models::LighterTrade,
        websocket::messages::{LighterMarketStats, LighterSpotMarketStats},
    };

    fn create_test_instrument() -> InstrumentAny {
        create_test_instrument_with_quote(Venue::new("LIGHTER"), Currency::from("USDC"))
    }

    fn create_test_instrument_with_quote(venue: Venue, quote_currency: Currency) -> InstrumentAny {
        let instrument_id = InstrumentId::new(Symbol::new("ETH-PERP"), venue);

        InstrumentAny::CryptoPerpetual(
            CryptoPerpetual::builder()
                .instrument_id(instrument_id)
                .raw_symbol(Symbol::new("ETH-PERP"))
                .base_currency(Currency::from("ETH"))
                .quote_currency(quote_currency)
                .settlement_currency(quote_currency)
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

    fn stub_book() -> LighterWsOrderBook {
        LighterWsOrderBook {
            code: 0,
            asks: vec![LighterPriceLevel {
                price: Decimal::from_str("2064.54").unwrap(),
                size: Decimal::from_str("0.3285").unwrap(),
            }],
            bids: vec![LighterPriceLevel {
                price: Decimal::from_str("2064.30").unwrap(),
                size: Decimal::from_str("1.0392").unwrap(),
            }],
            offset: 1_558_300,
            nonce: 9_182_390_020,
            last_updated_at: 1_774_884_082_309_144,
            begin_nonce: 9_182_389_998,
        }
    }

    fn stub_market_stats() -> LighterMarketStats {
        LighterMarketStats {
            symbol: Ustr::from("ETH"),
            market_id: 0,
            index_price: Decimal::from_str("2064.48").unwrap(),
            mark_price: Decimal::from_str("2064.47").unwrap(),
            mid_price: Decimal::from_str("2064.39").unwrap(),
            best_ask_price: None,
            best_bid_price: None,
            open_interest: Decimal::from_str("27250.8411").unwrap(),
            open_interest_limit: Decimal::from_str("50000.0000").unwrap(),
            funding_clamp_small: Decimal::from_str("0.0001").unwrap(),
            funding_clamp_big: Decimal::from_str("0.0002").unwrap(),
            last_trade_price: Decimal::from_str("2064.50").unwrap(),
            current_funding_rate: Decimal::from_str("0.000001").unwrap(),
            funding_rate: Decimal::from_str("0.000002").unwrap(),
            funding_timestamp: 1_774_879_200_000,
            daily_base_token_volume: Decimal::new(1_999_586_931, 4),
            daily_quote_token_volume: Decimal::new(471_193_598_847_246, 6),
            daily_price_low: Decimal::new(231_181, 2),
            daily_price_high: Decimal::new(2_398, 0),
            daily_price_change: Decimal::new(16_854_147_780_232_130, 17),
            base_interest_rate: None,
            premium: None,
        }
    }

    fn stub_spot_market_stats() -> LighterSpotMarketStats {
        LighterSpotMarketStats {
            symbol: Ustr::from("ETH"),
            market_id: 2048,
            index_price: Decimal::from_str("1.000000").unwrap(),
            mid_price: Decimal::from_str("1.000001").unwrap(),
            best_ask_price: None,
            best_bid_price: None,
            last_trade_price: Decimal::from_str("1.000002").unwrap(),
            daily_base_token_volume: Decimal::from(1000),
            daily_quote_token_volume: Decimal::new(10_001, 1),
            daily_price_low: Decimal::new(999_999, 6),
            daily_price_high: Decimal::new(1_000_002, 6),
            daily_price_change: Decimal::new(1, 6),
        }
    }

    #[rstest]
    fn test_parse_ws_order_book_deltas_snapshot() {
        let instrument = create_test_instrument();
        let ts_init = UnixNanos::from(1);

        let deltas =
            parse_ws_order_book_deltas(&stub_book(), &instrument, 1_774_884_082_326, true, ts_init)
                .unwrap();

        assert_eq!(deltas.deltas.len(), 3);
        assert_eq!(deltas.deltas[0].action, BookAction::Clear);
        assert_eq!(deltas.deltas[1].action, BookAction::Add);
        assert_eq!(deltas.deltas[1].order.side, OrderSide::Buy.into());
        assert_eq!(deltas.deltas[1].order.price, Price::from("2064.30"));
        assert_eq!(deltas.deltas[1].order.size, Quantity::from("1.0392"));
        assert_eq!(deltas.deltas[2].order.side, OrderSide::Sell.into());
        assert_eq!(deltas.deltas[2].order.price, Price::from("2064.54"));
        assert_eq!(deltas.deltas[2].order.size, Quantity::from("0.3285"));
        assert_eq!(deltas.deltas[0].sequence, 9_182_390_020);
        assert_eq!(deltas.deltas[1].sequence, 9_182_390_020);
        assert_eq!(deltas.deltas[2].sequence, 9_182_390_020);
        assert_eq!(deltas.sequence, 9_182_390_020);
        assert_eq!(
            deltas.deltas[2].flags & RecordFlag::F_LAST as u8,
            RecordFlag::F_LAST as u8,
        );
    }

    #[rstest]
    fn test_parse_ws_order_book_deltas_update_delete_zero_size() {
        let instrument = create_test_instrument();
        let mut book = stub_book();
        book.asks[0].size = Decimal::ZERO;

        let deltas = parse_ws_order_book_deltas(
            &book,
            &instrument,
            1_774_884_082_326,
            false,
            UnixNanos::from(1),
        )
        .unwrap();

        assert_eq!(deltas.deltas.len(), 2);
        assert_eq!(deltas.deltas[0].action, BookAction::Update);
        assert_eq!(deltas.deltas[0].order.side, OrderSide::Buy.into());
        assert_eq!(deltas.deltas[0].order.price, Price::from("2064.30"));
        assert_eq!(deltas.deltas[1].action, BookAction::Delete);
        assert_eq!(deltas.deltas[1].order.side, OrderSide::Sell.into());
        assert_eq!(deltas.deltas[1].order.price, Price::from("2064.54"));
    }

    #[rstest]
    fn test_parse_ws_order_book_deltas_rejects_negative_nonce() {
        let instrument = create_test_instrument();
        let mut book = stub_book();
        book.nonce = -1;

        let err = parse_ws_order_book_deltas(
            &book,
            &instrument,
            1_774_884_082_326,
            false,
            UnixNanos::from(1),
        )
        .unwrap_err();

        assert!(err.to_string().contains("negative Lighter book nonce"));
    }

    #[rstest]
    fn test_parse_ws_order_book_deltas_rejects_empty_update() {
        let instrument = create_test_instrument();
        let mut book = stub_book();
        book.asks.clear();
        book.bids.clear();

        let err = parse_ws_order_book_deltas(
            &book,
            &instrument,
            1_774_884_082_326,
            false,
            UnixNanos::from(1),
        )
        .unwrap_err();

        assert!(
            err.to_string()
                .contains("empty Lighter WebSocket order book update")
        );
    }

    #[rstest]
    fn test_parse_ws_order_book_deltas_rejects_zero_size_snapshot_level() {
        let instrument = create_test_instrument();
        let mut book = stub_book();
        book.bids[0].size = Decimal::ZERO;

        let err = parse_ws_order_book_deltas(
            &book,
            &instrument,
            1_774_884_082_326,
            true,
            UnixNanos::from(1),
        )
        .unwrap_err();

        assert!(
            err.to_string()
                .contains("failed to construct Lighter WebSocket book delta")
        );
    }

    #[rstest]
    fn test_parse_ws_quote_tick() {
        let instrument = create_test_instrument();

        let ticker = LighterTicker {
            s: Ustr::from("ETH"),
            a: LighterPriceLevel {
                price: Decimal::from_str("2064.48").unwrap(),
                size: Decimal::from_str("0.4950").unwrap(),
            },
            b: LighterPriceLevel {
                price: Decimal::from_str("2064.30").unwrap(),
                size: Decimal::from_str("1.0392").unwrap(),
            },
            last_updated_at: 1_774_883_844_921_166,
        };

        let quote =
            parse_ws_quote_tick(&ticker, &instrument, 1_774_883_844_933, UnixNanos::from(1))
                .unwrap()
                .expect("two-sided ticker yields a quote");

        assert_eq!(quote.instrument_id, instrument.id());
        assert_eq!(quote.bid_price, Price::from("2064.30"));
        assert_eq!(quote.ask_price, Price::from("2064.48"));
        assert_eq!(quote.bid_size, Quantity::from("1.0392"));
        assert_eq!(quote.ask_size, Quantity::from("0.4950"));
        assert_eq!(quote.ts_event, UnixNanos::from(1_774_883_844_933_000_000),);
    }

    #[rstest]
    fn test_parse_ws_quote_tick_skips_one_sided_book() {
        let instrument = create_test_instrument();

        let ticker = LighterTicker {
            s: Ustr::from("ETH"),
            a: LighterPriceLevel {
                price: Decimal::from_str("2064.48").unwrap(),
                size: Decimal::from_str("0.4950").unwrap(),
            },
            b: LighterPriceLevel {
                // Lighter emits empty strings when one side has no resting
                // orders; the wire deserializer maps those to `Decimal::ZERO`.
                price: Decimal::ZERO,
                size: Decimal::ZERO,
            },
            last_updated_at: 1_774_883_844_921_166,
        };

        let result =
            parse_ws_quote_tick(&ticker, &instrument, 1_774_883_844_933, UnixNanos::from(1))
                .unwrap();

        assert!(result.is_none());
    }

    #[rstest]
    fn test_parse_ws_quote_tick_rejects_invalid_price() {
        // With Decimal model fields, wire-malformed prices are rejected at
        // JSON deserialize time; this test guards the deserialize boundary so
        // a bad payload does not silently construct a zero-priced quote.
        let payload = serde_json::json!({
            "s": "ETH",
            "a": {"price": "not-a-price", "size": "0.4950"},
            "b": {"price": "2064.30", "size": "1.0392"},
            "last_updated_at": 1_774_883_844_921_166_u64,
        });

        let err = serde_json::from_value::<LighterTicker>(payload).unwrap_err();
        assert!(err.to_string().to_lowercase().contains("decimal"));
    }

    #[rstest]
    fn test_parse_ws_mark_price_update() {
        let instrument = create_test_instrument();

        let update = parse_ws_mark_price_update(
            &stub_market_stats(),
            &instrument,
            1_774_883_844_933,
            UnixNanos::from(1),
        )
        .unwrap();

        assert_eq!(update.instrument_id, instrument.id());
        assert_eq!(update.value, Price::from("2064.47"));
        assert_eq!(update.ts_event, UnixNanos::from(1_774_883_844_933_000_000));
        assert_eq!(update.ts_init, UnixNanos::from(1));
    }

    #[rstest]
    fn test_parse_ws_index_price_update() {
        let instrument = create_test_instrument();

        let update = parse_ws_index_price_update(
            &stub_market_stats(),
            &instrument,
            1_774_883_844_933,
            UnixNanos::from(1),
        )
        .unwrap();

        assert_eq!(update.instrument_id, instrument.id());
        assert_eq!(update.value, Price::from("2064.48"));
        assert_eq!(update.ts_event, UnixNanos::from(1_774_883_844_933_000_000));
    }

    #[rstest]
    fn test_parse_ws_spot_index_price_update() {
        let instrument = create_test_instrument();

        let update = parse_ws_spot_index_price_update(
            &stub_spot_market_stats(),
            &instrument,
            1_774_883_844_933,
            UnixNanos::from(1),
        )
        .unwrap();

        assert_eq!(update.instrument_id, instrument.id());
        assert_eq!(update.value, Price::from("1.00"));
        assert_eq!(update.ts_event, UnixNanos::from(1_774_883_844_933_000_000));
    }

    #[rstest]
    fn test_parse_ws_funding_rate_update_omits_last_payment_timestamp() {
        let instrument = create_test_instrument();
        let stats = stub_market_stats();
        let ts_init = UnixNanos::from(1_774_883_900_000_000_000);

        let update =
            parse_ws_funding_rate_update(&stats, &instrument, 1_774_883_844_933, ts_init).unwrap();

        assert_eq!(stats.funding_timestamp, 1_774_879_200_000);
        assert_eq!(update.instrument_id, instrument.id());
        assert_eq!(update.rate, Decimal::from_str("0.00000001").unwrap());
        assert_eq!(update.interval, Some(60));
        assert_eq!(update.next_funding_ns, None);
        assert_eq!(update.ts_event, UnixNanos::from(1_774_883_844_933_000_000));
        assert_eq!(update.ts_init, ts_init);
    }

    // Pins which field each price-update parser reads from `LighterMarketStats`.
    // The three parsers share `build_price_update`; without these guards a
    // regression that swaps `mark_price` and `index_price` (or that has
    // `funding_rate_update` accidentally reading `funding_rate` instead of
    // `current_funding_rate`) would only fail one of the three happy-path
    // tests above and might pass them all if their fixtures happen to align.
    #[rstest]
    fn test_parse_ws_mark_price_update_reads_mark_field_only() {
        let instrument = create_test_instrument();
        let mut stats = stub_market_stats();
        let sentinel = Decimal::from_str("1234.56").unwrap();
        let other = Decimal::from_str("9999.99").unwrap();
        stats.mark_price = sentinel;
        stats.index_price = other;
        stats.mid_price = other;
        stats.last_trade_price = other;

        let update =
            parse_ws_mark_price_update(&stats, &instrument, 1_774_883_844_933, UnixNanos::from(1))
                .unwrap();

        assert_eq!(update.value, Price::from("1234.56"));
    }

    #[rstest]
    fn test_parse_ws_index_price_update_reads_index_field_only() {
        let instrument = create_test_instrument();
        let mut stats = stub_market_stats();
        let sentinel = Decimal::from_str("1234.56").unwrap();
        let other = Decimal::from_str("9999.99").unwrap();
        stats.index_price = sentinel;
        stats.mark_price = other;
        stats.mid_price = other;
        stats.last_trade_price = other;

        let update =
            parse_ws_index_price_update(&stats, &instrument, 1_774_883_844_933, UnixNanos::from(1))
                .unwrap();

        assert_eq!(update.value, Price::from("1234.56"));
    }

    #[rstest]
    fn test_parse_ws_funding_rate_update_reads_current_funding_rate_field_only() {
        let instrument = create_test_instrument();
        let mut stats = stub_market_stats();
        // `funding_rate` is the prior payment; the parser must read
        // `current_funding_rate` instead. Setting distinct sentinel values
        // catches a field-swap regression.
        let sentinel = Decimal::from_str("0.0000123").unwrap();
        let other = Decimal::from_str("0.9999").unwrap();
        stats.current_funding_rate = sentinel;
        stats.funding_rate = other;

        let update = parse_ws_funding_rate_update(
            &stats,
            &instrument,
            1_774_883_844_933,
            UnixNanos::from(1),
        )
        .unwrap();

        assert_eq!(update.rate, Decimal::from_str("0.000000123").unwrap());
    }

    #[rstest]
    fn test_parse_ws_funding_rate_update_converts_percent_to_fraction() {
        let instrument = create_test_instrument();
        let mut stats = stub_market_stats();
        stats.current_funding_rate = Decimal::from_str("0.00125").unwrap();

        let update = parse_ws_funding_rate_update(
            &stats,
            &instrument,
            1_774_883_844_933,
            UnixNanos::from(1),
        )
        .unwrap();

        assert_eq!(update.rate, Decimal::from_str("0.0000125").unwrap());
        assert_eq!(update.interval, Some(60));
        let annualized =
            update.rate * Decimal::from(525_600) / Decimal::from(update.interval.unwrap());
        assert_eq!(annualized, Decimal::from_str("0.1095").unwrap());
    }

    #[rstest]
    fn test_parse_ws_order_book_depth_preserves_sparse_levels() {
        let instrument = create_test_instrument();
        let depth = parse_ws_order_book_depth(
            &stub_book(),
            &instrument,
            1_774_884_082_326,
            UnixNanos::from(1),
        )
        .unwrap();

        assert_eq!(depth.instrument_id, instrument.id());
        assert_eq!(depth.bids.len(), 1);
        assert_eq!(depth.asks.len(), 1);
        assert_eq!(depth.bids[0].price, Price::from("2064.30"));
        assert_eq!(depth.bids[0].size, Quantity::from("1.0392"));
        assert_eq!(depth.bids[0].side, OrderSide::Buy.into());
        assert_eq!(depth.bids[0].order_id, 0);
        assert_eq!(depth.asks[0].price, Price::from("2064.54"));
        assert_eq!(depth.asks[0].size, Quantity::from("0.3285"));
        assert_eq!(depth.asks[0].side, OrderSide::Sell.into());
        assert_eq!(depth.asks[0].order_id, 0);
        assert_eq!(depth.sequence, 9_182_390_020);
        assert_eq!(depth.bid_counts.as_slice(), &[1]);
        assert_eq!(depth.ask_counts.as_slice(), &[1]);
        assert_eq!(depth.flags, RecordFlag::F_SNAPSHOT as u8);
        assert_eq!(depth.ts_event, UnixNanos::from(1_774_884_082_326_000_000));
        assert_eq!(depth.ts_init, UnixNanos::from(1));
    }

    #[rstest]
    fn test_parse_ws_trade_tick_delegates_trade_parser() {
        let instrument = create_test_instrument();

        let trade = LighterTrade {
            trade_id: 16_164_557_907,
            trade_id_str: Some("16164557907".to_string()),
            tx_hash: "019f2b9c".to_string(),
            trade_type: LighterTradeType::Trade,
            market_id: 0,
            market_kind: None,
            market_symbol: None,
            size: Decimal::from_str("0.1336").unwrap(),
            price: Decimal::from_str("2181.83").unwrap(),
            usd_amount: Decimal::from_str("291.492488").unwrap(),
            ask_id: 281_476_612_587_355,
            ask_id_str: Some("281476612587355".to_string()),
            ask_order_version: None,
            bid_id: 562_948_334_068_259,
            bid_id_str: Some("562948334068259".to_string()),
            bid_order_version: None,
            ask_client_id: 363_283,
            ask_client_id_str: Some("363283".to_string()),
            bid_client_id: 23_004_521_241,
            bid_client_id_str: Some("23004521241".to_string()),
            ask_account_id: 57890,
            bid_account_id: 317_068,
            is_maker_ask: false,
            block_height: 198_321_831,
            timestamp: 1_773_854_156_654,
            taker_fee: Some(196),
            integrator_taker_fee: None,
            integrator_taker_fee_collector_index: None,
            taker_position_size_before: None,
            taker_entry_quote_before: None,
            taker_initial_margin_fraction_before: None,
            taker_position_sign_changed: None,
            taker_allocated_margin_usdc_before: None,
            taker_allocated_margin_usdc_after: None,
            maker_fee: Some(28),
            integrator_maker_fee: None,
            integrator_maker_fee_collector_index: None,
            maker_position_size_before: None,
            maker_entry_quote_before: None,
            maker_initial_margin_fraction_before: None,
            maker_position_sign_changed: None,
            maker_allocated_margin_usdc_before: None,
            maker_allocated_margin_usdc_after: None,
            transaction_time: 1_773_854_156_686_065,
            ask_account_pnl: None,
            bid_account_pnl: None,
        };

        let tick = parse_ws_trade_tick(&trade, &instrument, UnixNanos::from(1)).unwrap();

        assert_eq!(tick.trade_id.to_string(), "16164557907");
        assert_eq!(tick.price, Price::from("2181.83"));
    }

    fn account_id() -> AccountId {
        AccountId::from("LIGHTER-1234")
    }

    fn stub_order(status: LighterOrderStatus) -> LighterOrder {
        LighterOrder {
            order_index: 281_476_929_510_110,
            client_order_index: 42,
            order_id: "281476929510110".to_string(),
            order_version: None,
            client_order_id: "42".to_string(),
            market_index: 0,
            market_kind: None,
            market_symbol: None,
            owner_account_index: 1234,
            initial_base_amount: Decimal::from_str("0.0050").unwrap(),
            price: Decimal::from_str("2352.74").unwrap(),
            nonce: 9_182_390_020,
            remaining_base_amount: Decimal::from_str("0.0030").unwrap(),
            is_ask: true,
            base_size: 50,
            base_price: 235_274,
            filled_base_amount: Decimal::from_str("0.0020").unwrap(),
            filled_quote_amount: Decimal::from_str("4.705480").unwrap(),
            side: Some(LighterOrderSide::Sell),
            order_type: LighterOrderKind::Limit,
            time_in_force: LighterOrderTimeInForce::GoodTillTime,
            reduce_only: false,
            trigger_price: Decimal::ZERO,
            order_expiry: 1_780_360_584_479,
            status,
            trigger_status: LighterTriggerStatus::Na,
            trigger_time: 0,
            parent_order_index: 0,
            parent_order_id: "0".to_string(),
            to_trigger_order_id_0: "0".to_string(),
            to_trigger_order_id_1: "0".to_string(),
            to_cancel_order_id_0: "0".to_string(),
            integrator_fee_collector_index: "0".to_string(),
            integrator_taker_fee: Decimal::ZERO,
            integrator_maker_fee: Decimal::ZERO,
            order_flags: None,
            block_height: 227_535_532,
            timestamp: 1_777_941_383_576,
            created_at: 1_777_941_383_576,
            updated_at: 1_777_941_383_900,
            transaction_time: 1_777_941_383_576_735,
        }
    }

    fn stub_account_trade(
        account_index: i64,
        is_maker_ask: bool,
        user_is_bidder: bool,
    ) -> LighterTrade {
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
            usd_amount: Decimal::from_str("314.324728").unwrap(),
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
            ask_account_id: if user_is_bidder {
                91_249
            } else {
                account_index
            },
            bid_account_id: if user_is_bidder {
                account_index
            } else {
                91_249
            },
            is_maker_ask,
            block_height: 227_535_535,
            timestamp: 1_777_941_384_181,
            taker_fee: Some(196),
            integrator_taker_fee: None,
            integrator_taker_fee_collector_index: None,
            taker_position_size_before: None,
            taker_entry_quote_before: None,
            taker_initial_margin_fraction_before: None,
            taker_position_sign_changed: None,
            taker_allocated_margin_usdc_before: None,
            taker_allocated_margin_usdc_after: None,
            maker_fee: Some(28),
            integrator_maker_fee: None,
            integrator_maker_fee_collector_index: None,
            maker_position_size_before: None,
            maker_entry_quote_before: None,
            maker_initial_margin_fraction_before: None,
            maker_position_sign_changed: None,
            maker_allocated_margin_usdc_before: None,
            maker_allocated_margin_usdc_after: None,
            transaction_time: 1_777_941_384_181_586,
            ask_account_pnl: None,
            bid_account_pnl: None,
        }
    }

    #[rstest]
    fn test_parse_ws_order_status_report_partial_fill_promotes_status() {
        let instrument = create_test_instrument();
        let order = stub_order(LighterOrderStatus::Open);

        let report =
            parse_ws_order_status_report(&order, &instrument, account_id(), UnixNanos::from(7))
                .unwrap();

        assert_eq!(report.venue_order_id.to_string(), "281476929510110");
        assert_eq!(report.client_order_id.unwrap().to_string(), "42");
        assert_eq!(report.order_side, OrderSide::Sell.into());
        assert_eq!(report.order_type, OrderType::Limit);
        // Open + filled_qty > 0 must surface as PartiallyFilled.
        assert_eq!(report.order_status, OrderStatus::PartiallyFilled);
        assert_eq!(report.filled_qty, Quantity::from("0.0020"));
        assert_eq!(report.quantity, Quantity::from("0.0050"));
        assert_eq!(report.price, Some(Price::from("2352.74")));
        assert_eq!(report.trigger_price, None);
        assert_eq!(report.time_in_force, TimeInForce::Gtd);
        assert!(report.expire_time.is_some());
        assert_eq!(report.ts_init, UnixNanos::from(7));
        assert_eq!(
            report.ts_accepted,
            UnixNanos::from(1_777_941_383_576_000_000),
        );
        assert_eq!(report.ts_last, UnixNanos::from(1_777_941_383_900_000_000));
    }

    #[rstest]
    fn test_parse_ws_order_status_report_normalizes_second_scale_timestamps() {
        let instrument = create_test_instrument();
        // Mainnet order frames deliver `created_at`/`updated_at` in seconds,
        // while other frame sources use milliseconds.
        let mut order = stub_order(LighterOrderStatus::Open);
        order.timestamp = 1_777_941_383;
        order.created_at = 1_777_941_383;
        order.updated_at = 1_777_941_383;

        let report =
            parse_ws_order_status_report(&order, &instrument, account_id(), UnixNanos::from(7))
                .unwrap();

        assert_eq!(
            report.ts_accepted,
            UnixNanos::from(1_777_941_383_000_000_000),
        );
        assert_eq!(report.ts_last, UnixNanos::from(1_777_941_383_000_000_000),);
    }

    #[rstest]
    fn test_parse_ws_order_status_report_pending_is_acknowledged() {
        let instrument = create_test_instrument();
        let mut order = stub_order(LighterOrderStatus::Pending);
        order.filled_base_amount = Decimal::ZERO;

        let report =
            parse_ws_order_status_report(&order, &instrument, account_id(), UnixNanos::from(7))
                .unwrap();

        assert_eq!(report.order_status, OrderStatus::Accepted);
    }

    #[rstest]
    #[case::unfilled("0", OrderStatus::Rejected)]
    #[case::partially_filled("0.0020", OrderStatus::Canceled)]
    fn test_parse_ws_order_status_report_post_only_cancel(
        #[case] filled_qty: &str,
        #[case] expected: OrderStatus,
    ) {
        let instrument = create_test_instrument();
        let mut order = stub_order(LighterOrderStatus::CanceledPostOnly);
        order.filled_base_amount = Decimal::from_str(filled_qty).unwrap();

        let report =
            parse_ws_order_status_report(&order, &instrument, account_id(), UnixNanos::from(1))
                .unwrap();

        assert_eq!(report.order_status, expected);
        assert_eq!(report.cancel_reason.as_deref(), Some("post-only"));
    }

    #[rstest]
    fn test_parse_ws_order_status_report_falls_back_to_is_ask() {
        let instrument = create_test_instrument();
        let mut order = stub_order(LighterOrderStatus::Open);
        order.side = None;
        order.is_ask = false;

        let report =
            parse_ws_order_status_report(&order, &instrument, account_id(), UnixNanos::from(7))
                .unwrap();

        assert_eq!(report.order_side, OrderSide::Buy.into());
    }

    #[rstest]
    #[case(LighterOrderKind::StopLossLimit, LighterTriggerStatus::Na)]
    #[case(LighterOrderKind::TakeProfitLimit, LighterTriggerStatus::Na)]
    #[case(LighterOrderKind::StopLossLimit, LighterTriggerStatus::Ready)]
    #[case(LighterOrderKind::StopLoss, LighterTriggerStatus::Na)]
    #[case(LighterOrderKind::TakeProfit, LighterTriggerStatus::Na)]
    #[case(LighterOrderKind::StopLoss, LighterTriggerStatus::Ready)]
    fn conditional_open_reports_and_events_normalize_trigger(
        #[case] kind: LighterOrderKind,
        #[case] trigger_status: LighterTriggerStatus,
    ) {
        let instrument = create_test_instrument();
        let mut order = stub_order(LighterOrderStatus::Open);
        order.order_type = kind;
        order.filled_base_amount = Decimal::ZERO;
        order.trigger_status = trigger_status;
        order.trigger_price = Decimal::from(2300);
        let report =
            parse_ws_order_status_report(&order, &instrument, account_id(), UnixNanos::from(7))
                .unwrap();

        let event = parse_lighter_order_event(
            &order,
            &instrument,
            &test_identity_for(report.order_type),
            test_cloid(),
            account_id(),
            test_trader_id(),
            OpenFrameContext {
                accepted_already_emitted: true,
                triggered_already_emitted: false,
                shape_changed: false,
            },
            UnixNanos::from(7),
        )
        .unwrap();

        let replay = parse_lighter_order_event(
            &order,
            &instrument,
            &test_identity_for(report.order_type),
            test_cloid(),
            account_id(),
            test_trader_id(),
            OpenFrameContext {
                accepted_already_emitted: true,
                triggered_already_emitted: true,
                shape_changed: false,
            },
            UnixNanos::from(8),
        )
        .unwrap();

        if TRIGGERABLE_ORDER_TYPES.contains(&report.order_type) {
            assert_eq!(report.order_status, OrderStatus::Triggered);
            assert!(
                matches!(event, Some(ParsedOrderEvent::Triggered(triggered)) if triggered.client_order_id == test_cloid())
            );
        } else {
            assert_eq!(report.order_status, OrderStatus::Accepted);
            assert!(event.is_none());
        }

        assert!(replay.is_none());
    }

    #[rstest]
    fn triggered_external_limit_without_trigger_price_reports_active_limit() {
        let instrument = create_test_instrument();
        let mut order = stub_order(LighterOrderStatus::Open);
        order.order_type = LighterOrderKind::TakeProfitLimit;
        order.filled_base_amount = Decimal::ZERO;
        order.trigger_status = LighterTriggerStatus::Na;
        order.trigger_price = Decimal::ZERO;
        let report =
            parse_ws_order_status_report(&order, &instrument, account_id(), UnixNanos::from(7))
                .unwrap();
        assert_eq!(report.order_type, OrderType::Limit);
        assert_eq!(report.order_status, OrderStatus::Accepted);
        assert_eq!(report.trigger_price, None);
        assert_eq!(report.price, Some(Price::from("2352.74")));
    }

    #[rstest]
    fn test_parse_ws_order_status_report_omits_parent_order_id() {
        // Lighter's `parent_order_id` lives in the venue namespace; populating
        // Nautilus `OrderStatusReport::parent_order_id` (a `ClientOrderId`)
        // from it would mislabel namespaces. This guards against re-introducing
        // that mapping.
        let instrument = create_test_instrument();
        let mut order = stub_order(LighterOrderStatus::Open);
        order.parent_order_id = "999999".to_string();
        order.parent_order_index = 999_999;

        let report =
            parse_ws_order_status_report(&order, &instrument, account_id(), UnixNanos::from(1))
                .unwrap();

        assert!(report.parent_order_id.is_none());
        assert_eq!(report.contingency_type, None);
    }

    #[rstest]
    #[case::stop_market(LighterOrderKind::StopLoss, OrderType::StopMarket)]
    #[case::stop_limit(LighterOrderKind::StopLossLimit, OrderType::StopLimit)]
    #[case::market_if_touched(LighterOrderKind::TakeProfit, OrderType::MarketIfTouched)]
    #[case::limit_if_touched(LighterOrderKind::TakeProfitLimit, OrderType::LimitIfTouched)]
    fn test_parse_ws_order_status_report_conditional_sets_default_trigger_type(
        #[case] lighter_order_type: LighterOrderKind,
        #[case] expected_order_type: OrderType,
    ) {
        let instrument = create_test_instrument();
        let mut order = stub_order(LighterOrderStatus::Open);
        order.order_type = lighter_order_type;
        order.trigger_price = Decimal::from_str("2200.00").unwrap();

        let report =
            parse_ws_order_status_report(&order, &instrument, account_id(), UnixNanos::from(1))
                .unwrap();

        assert_eq!(report.order_type, expected_order_type);
        assert_eq!(report.trigger_price, Some(Price::from("2200.00")));
        assert_eq!(report.trigger_type, Some(TriggerType::Default));
    }

    #[rstest]
    #[case::ioc(
        LighterOrderTimeInForce::ImmediateOrCancel,
        0,
        TimeInForce::Ioc,
        None,
        false
    )]
    #[case::post_only_negative_expiry(
        LighterOrderTimeInForce::PostOnly,
        -1,
        TimeInForce::Gtc,
        None,
        true
    )]
    #[case::post_only_zero_expiry(
        LighterOrderTimeInForce::PostOnly,
        0,
        TimeInForce::Gtc,
        None,
        true
    )]
    #[case::post_only_positive_expiry(
        LighterOrderTimeInForce::PostOnly,
        1_780_000_000_000,
        TimeInForce::Gtd,
        Some(UnixNanos::from(1_780_000_000_000_000_000_u64)),
        true
    )]
    #[case::gtt_negative_expiry(LighterOrderTimeInForce::GoodTillTime, -1, TimeInForce::Gtc, None, false)]
    #[case::gtt_zero_expiry(
        LighterOrderTimeInForce::GoodTillTime,
        0,
        TimeInForce::Gtc,
        None,
        false
    )]
    #[case::gtt_positive_expiry(
        LighterOrderTimeInForce::GoodTillTime,
        1_780_000_000_000,
        TimeInForce::Gtd,
        Some(UnixNanos::from(1_780_000_000_000_000_000_u64)),
        false
    )]
    fn test_parse_ws_order_status_report_time_in_force_matrix(
        #[case] tif: LighterOrderTimeInForce,
        #[case] order_expiry: i64,
        #[case] expected_tif: TimeInForce,
        #[case] expected_expire_time: Option<UnixNanos>,
        #[case] expected_post_only: bool,
    ) {
        let instrument = create_test_instrument();
        let mut order = stub_order(LighterOrderStatus::Open);
        order.time_in_force = tif;
        order.order_expiry = order_expiry;

        let report =
            parse_ws_order_status_report(&order, &instrument, account_id(), UnixNanos::from(1))
                .unwrap();

        assert_eq!(report.time_in_force, expected_tif);
        assert_eq!(report.expire_time, expected_expire_time);
        assert_eq!(report.post_only, expected_post_only);
    }

    #[rstest]
    #[case::active(LighterOrderStatus::Open, OrderStatus::Accepted)]
    #[case::terminal(LighterOrderStatus::Canceled, OrderStatus::Canceled)]
    fn test_parse_ws_post_only_expiry_is_consistent_across_statuses(
        #[case] status: LighterOrderStatus,
        #[case] expected_status: OrderStatus,
    ) {
        let instrument = create_test_instrument();
        let mut order = stub_order(status);
        order.time_in_force = LighterOrderTimeInForce::PostOnly;
        order.order_expiry = 1_780_000_000_000;
        order.filled_base_amount = Decimal::ZERO;

        let report =
            parse_ws_order_status_report(&order, &instrument, account_id(), UnixNanos::from(1))
                .unwrap();

        assert_eq!(report.order_status, expected_status);
        assert_eq!(report.time_in_force, TimeInForce::Gtd);
        assert_eq!(
            report.expire_time,
            Some(UnixNanos::from(1_780_000_000_000_000_000_u64))
        );
        assert!(report.post_only);
    }

    #[rstest]
    #[case::negative_expiry(-1)]
    #[case::zero_expiry(0)]
    #[case::positive_expiry(1_780_000_000_000)]
    fn test_parse_ws_order_status_report_rejects_unknown_time_in_force(#[case] order_expiry: i64) {
        let instrument = create_test_instrument();
        let mut order = stub_order(LighterOrderStatus::Open);
        order.time_in_force = LighterOrderTimeInForce::Unknown;
        order.order_expiry = order_expiry;

        let err =
            parse_ws_order_status_report(&order, &instrument, account_id(), UnixNanos::from(1))
                .unwrap_err();

        assert_eq!(
            err.to_string(),
            "Lighter unknown time-in-force has no Nautilus equivalent",
        );
    }

    #[rstest]
    fn test_parse_ws_order_status_report_rejects_unknown_status() {
        let instrument = create_test_instrument();
        let order = stub_order(LighterOrderStatus::Unknown);

        let err =
            parse_ws_order_status_report(&order, &instrument, account_id(), UnixNanos::from(1))
                .unwrap_err();

        assert_eq!(
            err.to_string(),
            "Lighter unknown order status has no Nautilus equivalent",
        );
    }

    #[rstest]
    fn test_parse_ws_order_status_report_rejects_other_order_kind() {
        let instrument = create_test_instrument();
        let mut order = stub_order(LighterOrderStatus::Open);
        order.order_type = LighterOrderKind::Other;

        let err =
            parse_ws_order_status_report(&order, &instrument, account_id(), UnixNanos::from(1))
                .unwrap_err();

        assert_eq!(
            err.to_string(),
            "Lighter `Other` has no Nautilus order-type equivalent",
        );
    }

    #[rstest]
    fn test_parse_ws_order_status_report_unknown_trigger_status_is_not_triggered() {
        let instrument = create_test_instrument();
        let mut order = stub_order(LighterOrderStatus::Open);
        order.order_type = LighterOrderKind::StopLossLimit;
        order.trigger_status = LighterTriggerStatus::Unknown;
        order.trigger_price = Decimal::from_str("2300.00").unwrap();
        order.filled_base_amount = Decimal::ZERO;

        let report =
            parse_ws_order_status_report(&order, &instrument, account_id(), UnixNanos::from(1))
                .unwrap();

        assert_eq!(report.order_type, OrderType::StopLimit);
        assert_eq!(report.order_status, OrderStatus::Accepted);
    }

    #[rstest]
    fn test_parse_ws_order_status_report_rejects_twap() {
        let instrument = create_test_instrument();
        let mut order = stub_order(LighterOrderStatus::Open);
        order.order_type = LighterOrderKind::Twap;

        let err =
            parse_ws_order_status_report(&order, &instrument, account_id(), UnixNanos::from(1))
                .unwrap_err();

        assert!(
            err.to_string()
                .contains("no Nautilus order-type equivalent")
        );
    }

    // Liquidity side is decided by `user_is_asker == trade.is_maker_ask`:
    // when the user sat on the same side that rested as the maker, they
    // were the maker; otherwise they crossed the book as the taker. The
    // four combinations exhaustively cover that branch.
    #[rstest]
    #[case::bidder_maker_ask_is_taker(
        true,
        true,
        OrderSide::Buy,
        LiquiditySide::Taker,
        "0.06160765 USDC"
    )]
    #[case::asker_maker_ask_is_maker(
        false,
        true,
        OrderSide::Sell,
        LiquiditySide::Maker,
        "0.00880109 USDC"
    )]
    #[case::bidder_maker_bid_is_maker(
        true,
        false,
        OrderSide::Buy,
        LiquiditySide::Maker,
        "0.00880109 USDC"
    )]
    #[case::asker_maker_bid_is_taker(
        false,
        false,
        OrderSide::Sell,
        LiquiditySide::Taker,
        "0.06160765 USDC"
    )]
    fn test_parse_ws_fill_report_liquidity_side_matrix(
        #[case] user_is_bidder: bool,
        #[case] is_maker_ask: bool,
        #[case] expected_side: OrderSide,
        #[case] expected_liquidity: LiquiditySide,
        #[case] expected_commission: &str,
    ) {
        let instrument = create_test_instrument();
        let trade = stub_account_trade(1234, is_maker_ask, user_is_bidder);

        let report =
            parse_ws_fill_report(&trade, 1234, &instrument, account_id(), UnixNanos::from(9))
                .unwrap()
                .expect("user-side fill");

        assert_eq!(report.order_side, expected_side);
        assert_eq!(report.liquidity_side, expected_liquidity);
        assert_eq!(report.last_qty, Quantity::from("0.1336"));
        assert_eq!(report.last_px, Price::from("2352.73"));
        assert_eq!(report.commission, Money::from(expected_commission));

        let expected_voi = if user_is_bidder {
            "562947905631053"
        } else {
            "281476929510102"
        };

        assert_eq!(report.venue_order_id.to_string(), expected_voi);
    }

    #[rstest]
    #[case::larger_size("0.2672", "2352.73", Some(196), "0.12321529 USDC")]
    #[case::higher_price("0.1336", "4705.46", Some(196), "0.12321529 USDC")]
    #[case::small_notional("0.0001", "2352.73", Some(196), "0.00004611 USDC")]
    #[case::missing_fee("0.1336", "2352.73", None, "0 USDC")]
    #[case::zero_fee("0.1336", "2352.73", Some(0), "0 USDC")]
    fn test_fill_commission_scales_with_notional(
        #[case] size: &str,
        #[case] price: &str,
        #[case] fee: Option<i32>,
        #[case] expected: &str,
    ) {
        let instrument = create_test_instrument();
        let mut trade = stub_account_trade(1234, true, true);
        trade.size = Decimal::from_str(size).unwrap();
        trade.price = Decimal::from_str(price).unwrap();
        trade.taker_fee = fee;

        let report =
            parse_ws_fill_report(&trade, 1234, &instrument, account_id(), UnixNanos::from(1))
                .unwrap()
                .expect("user-side fill");
        let filled = parse_lighter_order_filled(
            &trade,
            &instrument,
            &test_identity(),
            test_cloid(),
            account_id(),
            test_trader_id(),
            1234,
            UnixNanos::from(1),
        )
        .unwrap()
        .expect("user-side fill");

        assert_eq!(report.commission, Money::from(expected));
        assert_eq!(filled.commission, Some(report.commission));
    }

    #[rstest]
    fn test_lighter_fee_to_commission_rejects_overflow() {
        let mut trade = stub_account_trade(1234, true, true);
        trade.size = Decimal::MAX;
        trade.price = Decimal::MAX;

        let err = lighter_fee_to_commission(Some(196), None, &trade, Currency::USDC()).unwrap_err();

        assert_eq!(err.detail, "overflow calculating fee amount");
    }

    #[rstest]
    #[case::effective_taker_buy("100.0000", "0.51", true, true, (Some(4900), None), (None, None), "0.24990000 USDC")]
    #[case::effective_taker_sell_uses_yes_notional("5.0000", "0.13", false, false, (Some(8700), None), (None, None), "0.00565500 USDC")]
    #[case::live_mainnet_taker_fill("5.0000", "0.33", true, true, (Some(6700), None), (None, None), "0.01105500 USDC")]
    #[case::taker_discount("100.0000", "0.50", true, true, (Some(2100), None), (None, None), "0.10500000 USDC")]
    #[case::maker_rebate_negative_commission("100.0000", "0.50", true, false, (Some(5000), None), (Some(-1200), None), "-0.06000000 USDC")]
    #[case::taker_with_integrator_fee("100.0000", "0.51", true, true, (Some(4900), Some(2450)), (None, None), "0.37485000 USDC")]
    #[case::discounted_taker_with_integrator_fee("100.0000", "0.50", true, true, (Some(2100), Some(1250)), (None, None), "0.16750000 USDC")]
    #[case::maker_rebate_partially_offset_by_integrator_fee("100.0000", "0.50", false, true, (Some(5000), Some(2500)), (Some(-1200), Some(500)), "-0.03500000 USDC")]
    #[case::zero_maker_fee_with_integrator_fee("100.0000", "0.50", false, true, (Some(5000), None), (Some(0), Some(1250)), "0.06250000 USDC")]
    #[case::sub_micro_rounding_half_even("5.0001", "0.33", true, true, (Some(6700), None), (None, None), "0.01105522 USDC")]
    #[case::exact_midpoint_rounds_to_even_down("0.0005", "0.50", true, true, (Some(100), None), (None, None), "0.00000002 USDC")]
    #[case::exact_midpoint_rounds_to_even_up("0.0007", "0.50", true, true, (Some(100), None), (None, None), "0.00000004 USDC")]
    fn test_binary_option_commission_effective_rates_rebates_and_integrator_fees(
        #[case] size: &str,
        #[case] price: &str,
        #[case] user_is_bidder: bool,
        #[case] is_maker_ask: bool,
        #[case] taker_fees: (Option<i32>, Option<i32>),
        #[case] maker_fees: (Option<i32>, Option<i32>),
        #[case] expected: &str,
    ) {
        let instrument = create_test_instrument();
        let mut trade = stub_account_trade(1234, is_maker_ask, user_is_bidder);
        trade.market_kind = Some(Ustr::from("bo"));
        trade.size = Decimal::from_str(size).unwrap();
        trade.price = Decimal::from_str(price).unwrap();
        trade.usd_amount = trade.size * trade.price;
        trade.taker_fee = taker_fees.0;
        trade.integrator_taker_fee = taker_fees.1;
        trade.maker_fee = maker_fees.0;
        trade.integrator_maker_fee = maker_fees.1;

        let report =
            parse_ws_fill_report(&trade, 1234, &instrument, account_id(), UnixNanos::from(1))
                .unwrap()
                .expect("user-side fill");
        let filled = parse_lighter_order_filled(
            &trade,
            &instrument,
            &test_identity(),
            test_cloid(),
            account_id(),
            test_trader_id(),
            1234,
            UnixNanos::from(1),
        )
        .unwrap()
        .expect("user-side fill");

        assert_eq!(report.commission, Money::from(expected));
        assert_eq!(filled.commission, Some(report.commission));
    }

    #[rstest]
    fn test_binary_option_settlement_trade_incurs_zero_commission() {
        let instrument = create_test_instrument();
        let mut trade = stub_account_trade(1234, true, true);
        trade.trade_type = LighterTradeType::MarketSettlement;
        trade.market_kind = Some(Ustr::from("bo"));
        trade.size = Decimal::from_str("100.0000").unwrap();
        trade.price = Decimal::from_str("1.00").unwrap();
        trade.usd_amount = Decimal::from_str("100.000000").unwrap();
        trade.taker_fee = Some(5000);
        trade.integrator_taker_fee = Some(2500);

        let report =
            parse_ws_fill_report(&trade, 1234, &instrument, account_id(), UnixNanos::from(1))
                .unwrap()
                .expect("user-side settlement");
        let filled = parse_lighter_order_filled(
            &trade,
            &instrument,
            &test_identity(),
            test_cloid(),
            account_id(),
            test_trader_id(),
            1234,
            UnixNanos::from(1),
        )
        .unwrap()
        .expect("user-side settlement");

        assert_eq!(report.commission, Money::from("0 USDC"));
        assert_eq!(filled.commission, Some(Money::from("0 USDC")));
    }

    #[rstest]
    fn test_parse_ws_fill_report_skips_other_accounts() {
        let instrument = create_test_instrument();
        let trade = stub_account_trade(9999, false, true);

        let report =
            parse_ws_fill_report(&trade, 1234, &instrument, account_id(), UnixNanos::from(1))
                .unwrap();

        assert!(report.is_none());
    }

    // When the venue drops the `*_id_str` field (the typed numeric fields are
    // always populated), the parser must fall back to stringifying the i64
    // mirror to seed VenueOrderId. Pins the numeric-fallback branch in
    // `venue_order_id_from`; the matrix above always populates the strings.
    #[rstest]
    fn test_parse_ws_fill_report_venue_order_id_falls_back_to_numeric() {
        let instrument = create_test_instrument();
        let mut trade = stub_account_trade(1234, false, true);
        trade.bid_id_str = None;
        trade.ask_id_str = None;

        let report =
            parse_ws_fill_report(&trade, 1234, &instrument, account_id(), UnixNanos::from(1))
                .unwrap()
                .expect("user-side fill");

        // user_is_bidder=true => VenueOrderId derives from bid_id.
        assert_eq!(report.venue_order_id.to_string(), "562947905631053");
    }

    // Same fallback contract for `client_order_id_from`: when `*_client_id_str`
    // is absent but the numeric mirror is non-zero, the cloid must surface as
    // the numeric value; when both string is absent and numeric is zero, the
    // cloid is `None`.
    #[rstest]
    fn test_parse_ws_fill_report_client_order_id_falls_back_to_numeric() {
        let instrument = create_test_instrument();
        let mut trade = stub_account_trade(1234, false, true);
        trade.bid_client_id_str = None;
        trade.ask_client_id_str = None;

        let report =
            parse_ws_fill_report(&trade, 1234, &instrument, account_id(), UnixNanos::from(1))
                .unwrap()
                .expect("user-side fill");

        // user_is_bidder=true with bid_client_id=7_001_011_966 (non-zero).
        assert_eq!(report.client_order_id.unwrap().to_string(), "7001011966");
    }

    #[rstest]
    fn test_parse_ws_fill_report_client_order_id_absent_when_zero_numeric() {
        let instrument = create_test_instrument();
        // user_is_bidder=false => looks at ask_client_id, which is 0 in the stub.
        let mut trade = stub_account_trade(1234, true, false);
        trade.ask_client_id_str = None;

        let report =
            parse_ws_fill_report(&trade, 1234, &instrument, account_id(), UnixNanos::from(1))
                .unwrap()
                .expect("user-side fill");

        assert!(report.client_order_id.is_none());
    }

    #[rstest]
    fn test_parse_ws_fill_report_client_order_id_absent_when_string_is_zero_sentinel() {
        let instrument = create_test_instrument();
        // user_is_bidder=false => looks at ask_client_id_str, which is "0" in the stub.
        let trade = stub_account_trade(1234, true, false);

        let report =
            parse_ws_fill_report(&trade, 1234, &instrument, account_id(), UnixNanos::from(1))
                .unwrap()
                .expect("user-side fill");

        assert!(report.client_order_id.is_none());
    }

    #[rstest]
    #[case::missing(None)]
    #[case::zero(Some(0))]
    fn test_parse_ws_fill_report_handles_zero_fee(#[case] fee: Option<i32>) {
        let instrument = create_test_instrument();
        let mut trade = stub_account_trade(1234, true, true);
        trade.taker_fee = fee;
        trade.maker_fee = fee;

        let report =
            parse_ws_fill_report(&trade, 1234, &instrument, account_id(), UnixNanos::from(1))
                .unwrap()
                .expect("user-side fill");

        assert_eq!(report.commission, Money::from("0 USDC"));
    }

    #[rstest]
    fn test_parse_ws_fill_report_uses_instrument_quote_currency_for_fee() {
        let currency = Currency::USDG();
        let instrument =
            create_test_instrument_with_quote(Venue::new("LIGHTER_ROBINHOOD"), currency);

        let trade = stub_account_trade(1234, true, true);

        let report =
            parse_ws_fill_report(&trade, 1234, &instrument, account_id(), UnixNanos::from(1))
                .unwrap()
                .expect("user-side fill");

        assert_eq!(report.commission, Money::from("0.06160765 USDG"));
    }

    #[rstest]
    fn test_parse_ws_position_status_report_long_position() {
        let instrument = create_test_instrument();

        let position = LighterPosition {
            market_id: 0,
            symbol: Ustr::from("ETH"),
            initial_margin_fraction: Decimal::from_str("0.0500").unwrap(),
            open_order_count: 1,
            pending_order_count: 0,
            position_tied_order_count: 0,
            sign: 1,
            position: Decimal::from_str("1.5000").unwrap(),
            avg_entry_price: Decimal::from_str("2350.10").unwrap(),
            position_value: Decimal::from_str("3525.15").unwrap(),
            unrealized_pnl: Decimal::from_str("3.45").unwrap(),
            realized_pnl: Decimal::ZERO,
            liquidation_price: Decimal::from_str("1900.123456789123456789").unwrap(),
            total_funding_paid_out: Some(Decimal::from_str("0.05").unwrap()),
            margin_mode: 0,
            margin_set_flag: None,
            allocated_margin: Decimal::from_str("176.25").unwrap(),
            total_discount: Some(Decimal::ZERO),
        };

        let report = parse_ws_position_status_report(
            &position,
            &instrument,
            account_id(),
            UnixNanos::from(50),
            UnixNanos::from(70),
        )
        .unwrap();

        assert_eq!(report.position_side, PositionSide::Long);
        assert_eq!(report.quantity, Quantity::from("1.5000"));
        assert_eq!(report.signed_decimal_qty, Decimal::new(15, 1));
        assert_eq!(report.avg_px_open, Some(Decimal::new(235_010, 2)));
        assert_eq!(report.account_id, account_id());
        assert_eq!(report.instrument_id, instrument.id());
        assert_eq!(report.ts_last, UnixNanos::from(50));
        assert_eq!(report.ts_init, UnixNanos::from(70));
        assert_eq!(report.venue_position_id, None);
        assert_eq!(
            report.avg_px_open_reconciliation,
            AvgPxReconciliation::Match
        );
        assert_eq!(report.avg_px_open_precision, None);
        assert_eq!(
            report.liquidation_price,
            Some(Decimal::from_str("1900.123456789123456789").unwrap()),
        );
    }

    #[rstest]
    fn test_parse_ws_position_status_report_short_position() {
        let instrument = create_test_instrument();

        let position = LighterPosition {
            market_id: 0,
            symbol: Ustr::from("ETH"),
            initial_margin_fraction: Decimal::from_str("0.0500").unwrap(),
            open_order_count: 0,
            pending_order_count: 0,
            position_tied_order_count: 0,
            sign: -1,
            position: Decimal::from_str("0.7500").unwrap(),
            avg_entry_price: Decimal::from_str("2400.00").unwrap(),
            position_value: Decimal::from_str("1800.00").unwrap(),
            unrealized_pnl: Decimal::ZERO,
            realized_pnl: Decimal::ZERO,
            liquidation_price: Decimal::from_str("3000.00").unwrap(),
            total_funding_paid_out: None,
            margin_mode: 0,
            margin_set_flag: None,
            allocated_margin: Decimal::from_str("90.00").unwrap(),
            total_discount: None,
        };

        let report = parse_ws_position_status_report(
            &position,
            &instrument,
            account_id(),
            UnixNanos::default(),
            UnixNanos::default(),
        )
        .unwrap();

        assert_eq!(report.position_side, PositionSide::Short);
        assert_eq!(report.quantity, Quantity::from("0.7500"));
        assert_eq!(report.signed_decimal_qty, Decimal::new(-75, 2));
        assert_eq!(report.account_id, account_id());
        assert_eq!(report.instrument_id, instrument.id());
        assert_eq!(report.ts_last, UnixNanos::default());
        assert_eq!(report.ts_init, UnixNanos::default());
        assert_eq!(report.venue_position_id, None);
        assert_eq!(report.avg_px_open, Some(Decimal::new(240_000, 2)));
        assert_eq!(
            report.avg_px_open_reconciliation,
            AvgPxReconciliation::Match
        );
        assert_eq!(report.avg_px_open_precision, None);
        assert_eq!(report.liquidation_price, Some(Decimal::new(300_000, 2)));
    }

    #[rstest]
    fn test_parse_ws_position_status_report_flat_position() {
        let instrument = create_test_instrument();

        let position = LighterPosition {
            market_id: 0,
            symbol: Ustr::from("ETH"),
            initial_margin_fraction: Decimal::from_str("0.0500").unwrap(),
            open_order_count: 0,
            pending_order_count: 0,
            position_tied_order_count: 0,
            sign: 0,
            position: Decimal::ZERO,
            avg_entry_price: Decimal::ZERO,
            position_value: Decimal::ZERO,
            unrealized_pnl: Decimal::ZERO,
            realized_pnl: Decimal::ZERO,
            liquidation_price: Decimal::ZERO,
            total_funding_paid_out: None,
            margin_mode: 0,
            margin_set_flag: None,
            allocated_margin: Decimal::ZERO,
            total_discount: None,
        };

        let report = parse_ws_position_status_report(
            &position,
            &instrument,
            account_id(),
            UnixNanos::default(),
            UnixNanos::default(),
        )
        .unwrap();

        assert_eq!(report.position_side, PositionSide::Flat);
        assert!(report.quantity.is_zero());
        assert_eq!(report.signed_decimal_qty, Decimal::ZERO);
        assert!(report.avg_px_open.is_none());
        assert_eq!(report.account_id, account_id());
        assert_eq!(report.instrument_id, instrument.id());
        assert_eq!(report.ts_last, UnixNanos::default());
        assert_eq!(report.ts_init, UnixNanos::default());
        assert_eq!(report.venue_position_id, None);
        assert_eq!(
            report.avg_px_open_reconciliation,
            AvgPxReconciliation::Match
        );
        assert_eq!(report.avg_px_open_precision, None);
        assert_eq!(report.liquidation_price, Some(Decimal::ZERO));
    }

    #[rstest]
    fn test_account_balance_from_lighter_asset_spot_only() {
        // Asset with only a spot balance (margin_balance=0): perp leg is
        // empty so total == spot balance, locked == locked_balance only.
        let asset = LighterAsset {
            symbol: Ustr::from("USDC"),
            asset_id: 0,
            balance: Decimal::from_str("100.000000").unwrap(),
            locked_balance: Decimal::from_str("1.000000").unwrap(),
            margin_balance: Decimal::ZERO,
            margin_mode: Ustr::default(),
            multiplier: None,
        };

        let balance = account_balance_from_lighter_asset(&asset).unwrap();
        let usdc = Currency::get_or_create_crypto("USDC");
        assert_eq!(balance.currency, usdc);
        assert_eq!(balance.total, Money::from("100.000000 USDC"));
        assert_eq!(balance.locked, Money::from("1.000000 USDC"));
        assert_eq!(balance.free, Money::from("99.000000 USDC"));
    }

    #[rstest]
    fn test_account_balance_from_lighter_asset_combines_spot_and_perp() {
        // Worked example: 10 USDC sitting on spot, 40 USDC pledged as
        // perp collateral, no resting spot orders. Lighter runs unified
        // margin: both legs are deployable equity, so the merged view
        // is total=50, locked=0, free=50. Perp margin currently in use
        // is tracked separately via MarginBalance, not via locked here.
        let asset = LighterAsset {
            symbol: Ustr::from("USDC"),
            asset_id: 3,
            balance: Decimal::from_str("10.000000").unwrap(),
            locked_balance: Decimal::ZERO,
            margin_balance: Decimal::from_str("40.000000").unwrap(),
            margin_mode: Ustr::from("disabled"),
            multiplier: None,
        };

        let balance = account_balance_from_lighter_asset(&asset).unwrap();
        assert_eq!(balance.total, Money::from("50.000000 USDC"));
        assert_eq!(balance.locked, Money::from("0 USDC"));
        assert_eq!(balance.free, Money::from("50.000000 USDC"));
    }

    #[rstest]
    fn test_account_balance_from_lighter_asset_locks_only_spot_order_reservation() {
        // A resting spot limit order locks 1 USDC. total still reflects
        // both legs (10 + 40 = 50); locked tracks the spot reservation
        // only, free = 49.
        let asset = LighterAsset {
            symbol: Ustr::from("USDC"),
            asset_id: 3,
            balance: Decimal::from_str("10.000000").unwrap(),
            locked_balance: Decimal::from_str("1.000000").unwrap(),
            margin_balance: Decimal::from_str("40.000000").unwrap(),
            margin_mode: Ustr::from("disabled"),
            multiplier: None,
        };

        let balance = account_balance_from_lighter_asset(&asset).unwrap();
        assert_eq!(balance.total, Money::from("50.000000 USDC"));
        assert_eq!(balance.locked, Money::from("1.000000 USDC"));
        assert_eq!(balance.free, Money::from("49.000000 USDC"));
    }

    #[rstest]
    fn test_margin_balance_from_user_stats_no_positions() {
        // 40 USDC collateral, 40 available, no positions open: both initial
        // and maintenance must be zero; strategies should see "full
        // collateral free to deploy".
        let stats = LighterUserStats {
            account_trading_mode: 0,
            available_balance: Decimal::from_str("40.000000").unwrap(),
            buying_power: Decimal::ZERO,
            collateral: Decimal::from_str("40.000000").unwrap(),
            leverage: Decimal::ZERO,
            margin_usage: Decimal::ZERO,
            portfolio_value: Decimal::from_str("40.000000").unwrap(),
            cross_stats: None,
            total_stats: None,
        };

        let margin = margin_balance_from_user_stats(&stats).unwrap();
        let usdc = Currency::get_or_create_crypto("USDC");
        assert_eq!(margin.currency, usdc);
        assert_eq!(margin.initial, Money::from("0 USDC"));
        assert_eq!(margin.maintenance, Money::from("0 USDC"));
        assert_eq!(margin.instrument_id, None);
    }

    #[rstest]
    fn test_margin_balance_from_user_stats_with_position() {
        // 40 USDC collateral, 35 available -> 5 USDC initial margin in use.
        // Maintenance is always 0 here: Lighter's `margin_usage` is an
        // initial-margin-usage percent, not a maintenance ratio, so we
        // don't derive maintenance from `user_stats` at all (see comment
        // on `margin_balance_from_user_stats`).
        let stats = LighterUserStats {
            account_trading_mode: 0,
            available_balance: Decimal::from_str("35.000000").unwrap(),
            buying_power: Decimal::from_str("100.000000").unwrap(),
            collateral: Decimal::from_str("40.000000").unwrap(),
            leverage: Decimal::from_str("5.00").unwrap(),
            margin_usage: Decimal::from_str("12.50").unwrap(),
            portfolio_value: Decimal::from_str("40.000000").unwrap(),
            cross_stats: None,
            total_stats: None,
        };

        let margin = margin_balance_from_user_stats(&stats).unwrap();
        assert_eq!(margin.initial, Money::from("5.000000 USDC"));
        assert_eq!(margin.maintenance, Money::from("0 USDC"));
    }

    #[rstest]
    fn test_build_unified_account_state_emits_margin_account() {
        let asset = LighterAsset {
            symbol: Ustr::from("USDC"),
            asset_id: 3,
            balance: Decimal::from_str("10.000000").unwrap(),
            locked_balance: Decimal::ZERO,
            margin_balance: Decimal::from_str("40.000000").unwrap(),
            margin_mode: Ustr::from("disabled"),
            multiplier: None,
        };

        let balances = vec![account_balance_from_lighter_asset(&asset).unwrap()];

        let stats = LighterUserStats {
            account_trading_mode: 0,
            available_balance: Decimal::from_str("40.000000").unwrap(),
            buying_power: Decimal::ZERO,
            collateral: Decimal::from_str("40.000000").unwrap(),
            leverage: Decimal::ZERO,
            margin_usage: Decimal::ZERO,
            portfolio_value: Decimal::from_str("40.000000").unwrap(),
            cross_stats: None,
            total_stats: None,
        };

        let margin = margin_balance_from_user_stats(&stats).unwrap();

        let state = build_unified_account_state(
            balances,
            Some(margin),
            account_id(),
            UnixNanos::from(1_000),
            UnixNanos::from(1_001),
        );

        let usdc = Currency::get_or_create_crypto("USDC");
        assert_eq!(state.account_id, account_id());
        assert_eq!(state.account_type, AccountType::Margin);
        assert_eq!(state.base_currency, None);
        assert!(state.is_reported);
        assert_eq!(state.balances.len(), 1);
        assert_eq!(state.balances[0].total, Money::from("50.000000 USDC"));
        assert_eq!(state.balances[0].locked, Money::from("0 USDC"));
        assert_eq!(state.balances[0].free, Money::from("50.000000 USDC"));
        assert_eq!(state.margins.len(), 1);
        assert_eq!(state.margins[0].currency, usdc);
        assert_eq!(state.margins[0].initial, Money::from("0 USDC"));
        assert!(state.margins[0].instrument_id.is_none());
    }

    fn stub_candle() -> LighterWsCandle {
        LighterWsCandle {
            t: 1_778_821_440_000,
            o: Decimal::new(226_420, 2),
            h: Decimal::new(226_434, 2),
            l: Decimal::new(226_336, 2),
            c: Decimal::new(226_397, 2),
            v: Decimal::new(132_237, 4),
            quote_volume: Decimal::ZERO,
            i: 0,
        }
    }

    #[rstest]
    fn test_parse_ws_bar_emits_open_timestamp_and_external_last_spec() {
        let instrument = create_test_instrument();
        let candle = stub_candle();

        let bar = parse_ws_bar(
            &instrument,
            &candle,
            LighterCandleResolution::OneMinute,
            UnixNanos::from(99_999),
        )
        .unwrap();

        assert_eq!(bar.bar_type.instrument_id(), instrument.id());
        assert_eq!(bar.bar_type.spec().step.get(), 1);
        assert_eq!(bar.bar_type.spec().aggregation, BarAggregation::Minute);
        assert_eq!(bar.bar_type.spec().price_type, PriceType::Last);
        assert_eq!(
            bar.bar_type.aggregation_source(),
            AggregationSource::External
        );
        assert_eq!(bar.open, Price::from("2264.20"));
        assert_eq!(bar.high, Price::from("2264.34"));
        assert_eq!(bar.low, Price::from("2263.36"));
        assert_eq!(bar.close, Price::from("2263.97"));
        assert_eq!(bar.volume, Quantity::from("13.2237"));
        assert_eq!(bar.ts_event, UnixNanos::from(1_778_821_440_000_000_000));
        assert_eq!(bar.ts_init, UnixNanos::from(99_999));
    }

    #[rstest]
    fn test_parse_ws_bar_rejects_negative_timestamp() {
        let instrument = create_test_instrument();
        let mut candle = stub_candle();
        candle.t = -1;

        let err = parse_ws_bar(
            &instrument,
            &candle,
            LighterCandleResolution::OneMinute,
            UnixNanos::default(),
        )
        .unwrap_err();

        assert!(
            err.to_string().contains("negative candle timestamp"),
            "expected negative-timestamp error, was: {err}",
        );
    }

    fn test_identity() -> OrderIdentity {
        test_identity_for(OrderType::Limit)
    }

    fn test_identity_for(order_type: OrderType) -> OrderIdentity {
        OrderIdentity::new(
            create_test_instrument().id(),
            StrategyId::new("S-TEST"),
            OrderSide::Sell,
            order_type,
            1,
        )
    }

    fn test_trader_id() -> TraderId {
        TraderId::new("TRADER-001")
    }

    fn test_cloid() -> ClientOrderId {
        ClientOrderId::new("MY-ORDER-001")
    }

    #[rstest]
    fn parse_lighter_order_event_emits_accepted_on_open() {
        let instrument = create_test_instrument();
        let mut order = stub_order(LighterOrderStatus::Open);
        order.filled_base_amount = Decimal::ZERO;

        let event = parse_lighter_order_event(
            &order,
            &instrument,
            &test_identity(),
            test_cloid(),
            account_id(),
            test_trader_id(),
            OpenFrameContext {
                accepted_already_emitted: false,
                triggered_already_emitted: false,
                shape_changed: false,
            },
            UnixNanos::from(7),
        )
        .unwrap()
        .expect("Open with no prior accept emits Accepted");

        match event {
            ParsedOrderEvent::Accepted(e) => {
                assert_eq!(e.client_order_id, test_cloid());
                assert_eq!(e.venue_order_id.to_string(), "281476929510110");
            }
            other => panic!("expected Accepted, was {other:?}"),
        }
    }

    #[rstest]
    #[case::not_accepted(false)]
    #[case::accepted(true)]
    fn parse_lighter_order_event_rejects_unknown_status(#[case] accepted_already_emitted: bool) {
        let instrument = create_test_instrument();
        let order = stub_order(LighterOrderStatus::Unknown);

        let err = parse_lighter_order_event(
            &order,
            &instrument,
            &test_identity(),
            test_cloid(),
            account_id(),
            test_trader_id(),
            OpenFrameContext {
                accepted_already_emitted,
                triggered_already_emitted: false,
                shape_changed: true,
            },
            UnixNanos::from(7),
        )
        .unwrap_err();

        assert_eq!(
            err.to_string(),
            "Lighter unknown order status has no Nautilus equivalent",
        );
    }

    #[rstest]
    fn parse_lighter_order_event_emits_accepted_on_pending() {
        let instrument = create_test_instrument();
        let order = stub_order(LighterOrderStatus::Pending);

        let event = parse_lighter_order_event(
            &order,
            &instrument,
            &test_identity(),
            test_cloid(),
            account_id(),
            test_trader_id(),
            OpenFrameContext {
                accepted_already_emitted: false,
                triggered_already_emitted: false,
                shape_changed: false,
            },
            UnixNanos::from(7),
        )
        .unwrap()
        .expect("Pending is venue-acknowledged and emits Accepted");

        assert!(matches!(event, ParsedOrderEvent::Accepted(_)));
    }

    #[rstest]
    fn parse_lighter_order_event_emits_updated_on_pending_shape_change() {
        let instrument = create_test_instrument();
        let mut order = stub_order(LighterOrderStatus::Pending);
        order.order_type = LighterOrderKind::StopLossLimit;
        order.trigger_price = Decimal::from_str("2300.00").unwrap();

        let event = parse_lighter_order_event(
            &order,
            &instrument,
            &test_identity_for(OrderType::StopLimit),
            test_cloid(),
            account_id(),
            test_trader_id(),
            OpenFrameContext {
                accepted_already_emitted: true,
                triggered_already_emitted: false,
                shape_changed: true,
            },
            UnixNanos::from(7),
        )
        .unwrap()
        .expect("modified Pending order emits Updated");

        match event {
            ParsedOrderEvent::Updated(event) => {
                assert_eq!(event.price, Some(Price::from("2352.74")));
                assert_eq!(event.trigger_price, Some(Price::from("2300.00")));
            }
            other => panic!("expected Updated, was {other:?}"),
        }
    }

    #[rstest]
    fn parse_lighter_order_event_pending_ready_does_not_emit_triggered() {
        let instrument = create_test_instrument();
        let mut order = stub_order(LighterOrderStatus::Pending);
        order.trigger_status = LighterTriggerStatus::Ready;

        let event = parse_lighter_order_event(
            &order,
            &instrument,
            &test_identity_for(OrderType::StopLimit),
            test_cloid(),
            account_id(),
            test_trader_id(),
            OpenFrameContext {
                accepted_already_emitted: false,
                triggered_already_emitted: false,
                shape_changed: false,
            },
            UnixNanos::from(7),
        )
        .unwrap()
        .expect("Pending Ready still emits its acknowledgement");

        assert!(matches!(event, ParsedOrderEvent::Accepted(_)));
    }

    #[rstest]
    fn parse_lighter_order_event_emits_updated_only_when_shape_changed() {
        // Lighter's modify-as-restate: the venue echoes the modified order
        // as `Open`. Updated must fire only when the shape (qty / price /
        // trigger) actually changed; otherwise repeat `Open` echoes
        // (partial-fill snapshots, reconnect replays) would mint spurious
        // modify events.
        let instrument = create_test_instrument();
        let order = stub_order(LighterOrderStatus::Open);

        let event = parse_lighter_order_event(
            &order,
            &instrument,
            &test_identity(),
            test_cloid(),
            account_id(),
            test_trader_id(),
            OpenFrameContext {
                accepted_already_emitted: true,
                triggered_already_emitted: false,
                shape_changed: true,
            },
            UnixNanos::from(7),
        )
        .unwrap()
        .expect("Open with shape_changed emits Updated");

        match event {
            ParsedOrderEvent::Updated(e) => {
                assert_eq!(e.client_order_id, test_cloid());
                assert_eq!(e.quantity, Quantity::from("0.0050"));
                assert_eq!(e.price, Some(Price::from("2352.74")));
            }
            other => panic!("expected Updated, was {other:?}"),
        }
    }

    #[rstest]
    fn parse_lighter_order_event_repeat_open_after_accept_is_silent() {
        // Without a shape change, a repeat `Open` for an already-accepted
        // tracked order must return `None` so partial-fill snapshots and
        // reconnect replays do not flood the engine with phantom updates.
        let instrument = create_test_instrument();
        let order = stub_order(LighterOrderStatus::Open);

        let event = parse_lighter_order_event(
            &order,
            &instrument,
            &test_identity(),
            test_cloid(),
            account_id(),
            test_trader_id(),
            OpenFrameContext {
                accepted_already_emitted: true,
                triggered_already_emitted: false,
                shape_changed: false,
            },
            UnixNanos::from(7),
        )
        .unwrap();

        assert!(event.is_none());
    }

    #[rstest]
    fn parse_lighter_order_event_triggered_dedup_via_open_ctx() {
        // A subsequent `Open` frame after `Triggered` already fired must
        // not re-emit `Triggered`. The dispatcher tracks this via the
        // `triggered_already_emitted` flag.
        let instrument = create_test_instrument();
        let mut order = stub_order(LighterOrderStatus::Open);
        order.trigger_status = LighterTriggerStatus::Ready;

        let event = parse_lighter_order_event(
            &order,
            &instrument,
            &test_identity(),
            test_cloid(),
            account_id(),
            test_trader_id(),
            OpenFrameContext {
                accepted_already_emitted: true,
                triggered_already_emitted: true,
                shape_changed: false,
            },
            UnixNanos::from(7),
        )
        .unwrap();

        // After triggered_already_emitted and accepted_already_emitted,
        // with no shape change, the frame is silent.
        assert!(event.is_none());
    }

    #[rstest]
    fn parse_lighter_order_event_emits_triggered_after_accept() {
        // A conditional order's trigger can fire AFTER the initial accept
        // landed. The Open frame's `trigger_status = Ready` must produce
        // `Triggered` regardless of `accepted_already_emitted`.
        let instrument = create_test_instrument();
        let mut order = stub_order(LighterOrderStatus::Open);
        order.order_type = LighterOrderKind::StopLossLimit;
        order.trigger_price = Decimal::from(2300);
        order.trigger_status = LighterTriggerStatus::Ready;

        let event = parse_lighter_order_event(
            &order,
            &instrument,
            &test_identity_for(OrderType::StopLimit),
            test_cloid(),
            account_id(),
            test_trader_id(),
            OpenFrameContext {
                accepted_already_emitted: true,
                triggered_already_emitted: false,
                shape_changed: false,
            },
            UnixNanos::from(7),
        )
        .unwrap()
        .expect("trigger Ready after accept emits Triggered");

        match event {
            ParsedOrderEvent::Triggered(triggered) => {
                assert_eq!(triggered.trader_id, test_trader_id());
                assert_eq!(triggered.strategy_id, StrategyId::from("S-TEST"));
                assert_eq!(triggered.instrument_id, instrument.id());
                assert_eq!(triggered.client_order_id, test_cloid());
                assert_eq!(
                    triggered.venue_order_id,
                    Some(VenueOrderId::from("281476929510110")),
                );
                assert_eq!(triggered.account_id, Some(account_id()));
                assert_eq!(triggered.ts_init, UnixNanos::from(7));
            }
            other => panic!("expected Triggered, was {other:?}"),
        }
    }

    #[rstest]
    fn parse_lighter_order_event_emits_updated_then_triggered_on_shape_change_and_ready() {
        let instrument = create_test_instrument();
        let mut order = stub_order(LighterOrderStatus::Open);
        order.order_type = LighterOrderKind::StopLossLimit;
        order.initial_base_amount = Decimal::new(2, 1);
        order.remaining_base_amount = Decimal::new(2, 1);
        order.filled_base_amount = Decimal::ZERO;
        order.price = Decimal::from(2400);
        order.trigger_price = Decimal::from(2300);
        order.trigger_status = LighterTriggerStatus::Ready;

        let event = parse_lighter_order_event(
            &order,
            &instrument,
            &test_identity_for(OrderType::StopLimit),
            test_cloid(),
            account_id(),
            test_trader_id(),
            OpenFrameContext {
                accepted_already_emitted: true,
                triggered_already_emitted: false,
                shape_changed: true,
            },
            UnixNanos::from(7),
        )
        .unwrap()
        .expect("shape change with fresh trigger Ready emits UpdatedThenTriggered");

        match event {
            ParsedOrderEvent::UpdatedThenTriggered { updated, triggered } => {
                assert_eq!(updated.quantity, Quantity::from("0.2000"));
                assert_eq!(updated.price, Some(Price::from("2400.00")));
                assert_eq!(updated.trigger_price, Some(Price::from("2300.00")));
                assert_eq!(triggered.trader_id, test_trader_id());
                assert_eq!(triggered.strategy_id, StrategyId::from("S-TEST"));
                assert_eq!(triggered.instrument_id, instrument.id());
                assert_eq!(triggered.client_order_id, test_cloid());
                assert_eq!(
                    triggered.venue_order_id,
                    Some(VenueOrderId::from("281476929510110")),
                );
                assert_eq!(triggered.account_id, Some(account_id()));
                assert_eq!(triggered.ts_init, UnixNanos::from(7));
            }
            other => panic!("expected UpdatedThenTriggered, was {other:?}"),
        }
    }

    #[rstest]
    fn parse_lighter_order_event_emits_triggered_when_trigger_ready_fresh() {
        let instrument = create_test_instrument();
        let mut order = stub_order(LighterOrderStatus::Open);
        order.filled_base_amount = Decimal::ZERO;
        order.order_type = LighterOrderKind::StopLossLimit;
        order.trigger_price = Decimal::from(2300);
        order.trigger_status = LighterTriggerStatus::Ready;

        let event_fresh = parse_lighter_order_event(
            &order,
            &instrument,
            &test_identity_for(OrderType::StopLimit),
            test_cloid(),
            account_id(),
            test_trader_id(),
            OpenFrameContext {
                accepted_already_emitted: false,
                triggered_already_emitted: false,
                shape_changed: false,
            },
            UnixNanos::from(7),
        )
        .unwrap()
        .expect("trigger_status=Ready on fresh open emits Triggered");

        match event_fresh {
            ParsedOrderEvent::Triggered(_) => {}
            other => panic!("expected Triggered for fresh ready trigger, was {other:?}"),
        }
    }

    #[rstest]
    fn lighter_order_shape_round_trips_values() {
        let instrument = create_test_instrument();
        let order = stub_order(LighterOrderStatus::Open);

        let shape = lighter_order_shape(&order, &instrument, OrderType::Limit).unwrap();

        assert_eq!(shape.quantity, Quantity::from("0.0050"));
        assert_eq!(shape.price, Some(Price::from("2352.74")));
        assert_eq!(shape.trigger_price, None);
    }

    #[rstest]
    fn lighter_order_shape_distinguishes_modified_payload() {
        let instrument = create_test_instrument();
        let original = stub_order(LighterOrderStatus::Open);
        let mut modified = original.clone();
        modified.price = Decimal::from_str("2400.00").unwrap();

        let shape_original = lighter_order_shape(&original, &instrument, OrderType::Limit).unwrap();
        let shape_modified = lighter_order_shape(&modified, &instrument, OrderType::Limit).unwrap();

        assert_ne!(shape_original, shape_modified);
    }

    #[rstest]
    #[case::limit(OrderType::Limit, Some(Price::from("2352.74")), None)]
    #[case::market(OrderType::Market, None, None)]
    #[case::stop_market(OrderType::StopMarket, None, Some(Price::from("2300.00")))]
    #[case::stop_limit(
        OrderType::StopLimit,
        Some(Price::from("2352.74")),
        Some(Price::from("2300.00"))
    )]
    fn lighter_order_shape_projects_fields_for_order_type(
        #[case] order_type: OrderType,
        #[case] expected_price: Option<Price>,
        #[case] expected_trigger: Option<Price>,
    ) {
        let instrument = create_test_instrument();
        let mut order = stub_order(LighterOrderStatus::Pending);
        order.trigger_price = Decimal::from_str("2300.00").unwrap();

        let shape = lighter_order_shape(&order, &instrument, order_type).unwrap();

        assert_eq!(shape.price, expected_price);
        assert_eq!(shape.trigger_price, expected_trigger);
    }

    #[rstest]
    #[case::new_unfilled(false, "0", false)]
    #[case::new_traded(false, "0.0020", true)]
    #[case::accepted_unfilled(true, "0", true)]
    #[case::accepted_traded(true, "0.0020", true)]
    fn parse_lighter_order_event_post_only_cancel(
        #[case] accepted: bool,
        #[case] filled_qty: &str,
        #[case] canceled: bool,
    ) {
        let instrument = create_test_instrument();
        let mut order = stub_order(LighterOrderStatus::CanceledPostOnly);
        order.filled_base_amount = Decimal::from_str(filled_qty).unwrap();

        let event = parse_lighter_order_event(
            &order,
            &instrument,
            &test_identity(),
            test_cloid(),
            account_id(),
            test_trader_id(),
            OpenFrameContext {
                accepted_already_emitted: accepted,
                triggered_already_emitted: false,
                shape_changed: false,
            },
            UnixNanos::from(7),
        )
        .unwrap()
        .expect("post-only cancellation emits an event");

        match event {
            ParsedOrderEvent::Rejected(e) => {
                assert!(!canceled);
                assert!(e.due_post_only);
                assert_eq!(e.reason, "post-only");
            }
            ParsedOrderEvent::Canceled(e) => {
                assert!(canceled);
                assert_eq!(e.reason.as_deref(), Some("post-only"));
            }
            other => panic!("expected post-only terminal, was {other:?}"),
        }
    }

    #[rstest]
    fn parse_lighter_order_event_emits_expired_for_canceled_expired() {
        let instrument = create_test_instrument();
        let order = stub_order(LighterOrderStatus::CanceledExpired);

        let event = parse_lighter_order_event(
            &order,
            &instrument,
            &test_identity(),
            test_cloid(),
            account_id(),
            test_trader_id(),
            OpenFrameContext {
                accepted_already_emitted: false,
                triggered_already_emitted: false,
                shape_changed: false,
            },
            UnixNanos::from(7),
        )
        .unwrap()
        .expect("canceled-expired emits Expired");

        match event {
            ParsedOrderEvent::Expired(_) => {}
            other => panic!("expected Expired, was {other:?}"),
        }
    }

    #[rstest]
    #[case::canceled(LighterOrderStatus::Canceled, None)]
    #[case::reduce_only(LighterOrderStatus::CanceledReduceOnly, Some("reduce-only"))]
    #[case::self_trade(LighterOrderStatus::CanceledSelfTrade, Some("self-trade"))]
    #[case::liquidation(LighterOrderStatus::CanceledLiquidation, Some("liquidation"))]
    fn parse_lighter_order_event_emits_canceled_for_other_cancel_variants(
        #[case] status: LighterOrderStatus,
        #[case] expected_reason: Option<&str>,
    ) {
        let instrument = create_test_instrument();
        let order = stub_order(status);

        let event = parse_lighter_order_event(
            &order,
            &instrument,
            &test_identity(),
            test_cloid(),
            account_id(),
            test_trader_id(),
            OpenFrameContext {
                accepted_already_emitted: false,
                triggered_already_emitted: false,
                shape_changed: false,
            },
            UnixNanos::from(7),
        )
        .unwrap()
        .expect("cancel variant emits Canceled");

        match event {
            ParsedOrderEvent::Canceled(canceled) => {
                assert_eq!(
                    canceled.reason.map(|reason| reason.as_str()),
                    expected_reason
                );
            }
            other => panic!("expected Canceled, was {other:?}"),
        }
    }

    #[rstest]
    #[case::in_progress(LighterOrderStatus::InProgress)]
    #[case::filled(LighterOrderStatus::Filled)]
    fn parse_lighter_order_event_returns_none_for_silent_statuses(
        #[case] status: LighterOrderStatus,
    ) {
        // InProgress carries no actionable event; Filled flows through the
        // trade stream and produces `OrderFilled` from `parse_lighter_order_filled`.
        let instrument = create_test_instrument();
        let order = stub_order(status);

        let event = parse_lighter_order_event(
            &order,
            &instrument,
            &test_identity(),
            test_cloid(),
            account_id(),
            test_trader_id(),
            OpenFrameContext {
                accepted_already_emitted: false,
                triggered_already_emitted: false,
                shape_changed: false,
            },
            UnixNanos::from(7),
        )
        .unwrap();

        assert!(event.is_none(), "expected None for {status:?}");
    }

    #[rstest]
    #[case::bidder_maker_ask_is_taker(true, true, "0.06160765 USDC")]
    #[case::asker_maker_ask_is_maker(true, false, "0.00880109 USDC")]
    #[case::bidder_maker_bid_is_maker(false, true, "0.00880109 USDC")]
    #[case::asker_maker_bid_is_taker(false, false, "0.06160765 USDC")]
    fn parse_lighter_order_filled_builds_order_filled_for_account(
        #[case] is_maker_ask: bool,
        #[case] user_is_bidder: bool,
        #[case] expected_commission: &str,
    ) {
        let instrument = create_test_instrument();
        let trade = stub_account_trade(1234, is_maker_ask, user_is_bidder);

        let filled = parse_lighter_order_filled(
            &trade,
            &instrument,
            &test_identity(),
            test_cloid(),
            account_id(),
            test_trader_id(),
            1234,
            UnixNanos::from(7),
        )
        .unwrap()
        .expect("trade involving account emits OrderFilled");

        assert_eq!(filled.client_order_id, test_cloid());
        assert_eq!(filled.order_side, OrderSide::Sell); // identity wins
        assert_eq!(filled.order_type, OrderType::Limit);
        assert_eq!(filled.last_qty, Quantity::from("0.1336"));
        assert_eq!(filled.last_px, Price::from("2352.73"));
        assert_eq!(filled.commission, Some(Money::from(expected_commission)));
    }

    #[rstest]
    fn parse_lighter_order_filled_returns_none_for_other_account() {
        let instrument = create_test_instrument();
        // account_index does not appear on either side of the trade.
        let trade = stub_account_trade(1234, true, true);

        let filled = parse_lighter_order_filled(
            &trade,
            &instrument,
            &test_identity(),
            test_cloid(),
            account_id(),
            test_trader_id(),
            99_999, // mismatched account_index
            UnixNanos::from(7),
        )
        .unwrap();

        assert!(filled.is_none());
    }

    #[rstest]
    #[case::unchanged(
        LighterOrderStatus::Open,
        "0.0027",
        "0.0027",
        "0.0000",
        "0.0027",
        OrderStatus::Accepted
    )]
    #[case::partial_fill(
        LighterOrderStatus::Open,
        "0.0027",
        "0.0001",
        "0.0026",
        "0.0027",
        OrderStatus::PartiallyFilled
    )]
    #[case::modify(
        LighterOrderStatus::Open,
        "0.0001",
        "0.0001",
        "0.0000",
        "0.0001",
        OrderStatus::Accepted
    )]
    #[case::reduce(
        LighterOrderStatus::Open,
        "0.0027",
        "0.0001",
        "0.0000",
        "0.0001",
        OrderStatus::Accepted
    )]
    #[case::reduce_after_fill(
        LighterOrderStatus::Open,
        "0.0027",
        "0.0001",
        "0.0001",
        "0.0002",
        OrderStatus::PartiallyFilled
    )]
    #[case::reduce_filled(
        LighterOrderStatus::Filled,
        "0.0027",
        "0.0000",
        "0.0001",
        "0.0001",
        OrderStatus::Filled
    )]
    #[case::canceled(
        LighterOrderStatus::Canceled,
        "0.0027",
        "0.0000",
        "0.0000",
        "0.0027",
        OrderStatus::Canceled
    )]
    #[case::partial_canceled(
        LighterOrderStatus::Canceled,
        "0.0027",
        "0.0000",
        "0.0001",
        "0.0027",
        OrderStatus::Canceled
    )]
    #[case::self_trade_canceled(
        LighterOrderStatus::CanceledSelfTrade,
        "0.0027",
        "0.0000",
        "0.0001",
        "0.0027",
        OrderStatus::Canceled
    )]
    #[case::expired(
        LighterOrderStatus::CanceledExpired,
        "0.0027",
        "0.0000",
        "0.0000",
        "0.0027",
        OrderStatus::Expired
    )]
    #[case::rejected(
        LighterOrderStatus::CanceledPostOnly,
        "0.0027",
        "0.0000",
        "0.0000",
        "0.0027",
        OrderStatus::Rejected
    )]
    #[case::held(
        LighterOrderStatus::Pending,
        "0.0000",
        "0.0000",
        "0.0000",
        "0.0000",
        OrderStatus::Accepted
    )]
    #[case::held_remaining(
        LighterOrderStatus::Pending,
        "0.0000",
        "0.0027",
        "0.0000",
        "0.0000",
        OrderStatus::Accepted
    )]
    #[case::zero_remaining(
        LighterOrderStatus::Open,
        "0.0027",
        "0.0000",
        "0.0000",
        "0.0027",
        OrderStatus::Accepted
    )]
    fn test_self_trade_reduce_quantity(
        #[case] status: LighterOrderStatus,
        #[case] initial: &str,
        #[case] remaining: &str,
        #[case] filled: &str,
        #[case] expected: &str,
        #[case] expected_status: OrderStatus,
    ) {
        let instrument = create_test_instrument();
        let mut order = stub_order(status);
        order.initial_base_amount = Decimal::from_str(initial).unwrap();
        order.remaining_base_amount = Decimal::from_str(remaining).unwrap();
        order.filled_base_amount = Decimal::from_str(filled).unwrap();
        let report =
            parse_ws_order_status_report(&order, &instrument, account_id(), UnixNanos::from(7))
                .unwrap();
        let shape = lighter_order_shape(&order, &instrument, OrderType::Limit).unwrap();
        let update = parse_lighter_order_updated(
            &order,
            &instrument,
            &test_identity(),
            test_cloid(),
            account_id(),
            test_trader_id(),
            UnixNanos::from(7),
            None,
        )
        .unwrap();

        assert_eq!(report.quantity, Quantity::from(expected));
        assert_eq!(report.filled_qty, Quantity::from(filled));
        assert_eq!(report.order_status, expected_status);
        assert_eq!(shape.quantity, Quantity::from(expected));
        assert_eq!(update.quantity, Quantity::from(expected));
        assert_eq!(
            update.reconciliation,
            status == LighterOrderStatus::Filled
                && Decimal::from_str(expected).unwrap() < order.initial_base_amount
        );
    }

    #[rstest]
    fn test_self_trade_reduce_quantity_overflow() {
        let mut order = stub_order(LighterOrderStatus::Open);
        order.filled_base_amount = Decimal::MAX;
        order.remaining_base_amount = Decimal::ONE;

        let error = lighter_order_quantity(&order, 4).unwrap_err();

        assert_eq!(error.to_string(), "Lighter order quantity overflow");
    }

    #[rstest]
    fn test_parse_ws_fill_report_keeps_unfamiliar_trade_type() {
        let instrument = create_test_instrument();
        let mut trade = stub_account_trade(1234, true, true);
        let expected =
            parse_ws_fill_report(&trade, 1234, &instrument, account_id(), UnixNanos::from(1))
                .unwrap()
                .unwrap();
        trade.trade_type = LighterTradeType::Other;

        let report =
            parse_ws_fill_report(&trade, 1234, &instrument, account_id(), UnixNanos::from(1))
                .unwrap()
                .unwrap();

        assert_eq!(report.venue_order_id, expected.venue_order_id);
        assert_eq!(report.trade_id, expected.trade_id);
        assert_eq!(report.order_side, expected.order_side);
        assert_eq!(report.last_qty, expected.last_qty);
        assert_eq!(report.last_px, expected.last_px);
        assert_eq!(report.commission, expected.commission);
        assert_eq!(report.liquidity_side, expected.liquidity_side);
        assert_eq!(report.client_order_id, expected.client_order_id);
        assert_eq!(report.ts_event, expected.ts_event);
    }

    fn create_test_binary_option(settlement_cap: i64, price_precision: u8) -> InstrumentAny {
        let info = Params::new(
            [(
                "settlement_cap".to_string(),
                serde_json::Value::from(settlement_cap),
            )]
            .into_iter()
            .collect(),
        );

        let max_ticks = (settlement_cap - 1) as u32;
        let max_price =
            parse_price_from_ticks(max_ticks, price_precision).expect("valid max price");
        let min_price = parse_price_from_ticks(1, price_precision).expect("min price");
        let instrument_id = InstrumentId::from("BTC-UPDOWN-15M-4206-BO.LIGHTER");

        InstrumentAny::BinaryOption(
            BinaryOption::builder()
                .instrument_id(instrument_id)
                .raw_symbol(Symbol::new("BTC-UPDOWN-15M"))
                .asset_class(AssetClass::Cryptocurrency)
                .currency(Currency::USDC())
                .activation_ns(UnixNanos::from(1_000))
                .expiration_ns(UnixNanos::from(2_000))
                .price_precision(price_precision)
                .size_precision(4)
                .price_increment(min_price)
                .size_increment(Quantity::from("0.0001"))
                .max_price(max_price)
                .min_price(min_price)
                .info(info)
                .ts_event(UnixNanos::default())
                .ts_init(UnixNanos::default())
                .build()
                .unwrap(),
        )
    }

    #[rstest]
    #[case::long_yes(
        1,
        "100.0000",
        "65.000000",
        "0.65",
        (100, 2),
        (PositionSide::Long, "100.0000", Some("0.65")),
    )]
    #[case::short_no_converts_to_yes_price(
        -1,
        "100.0000",
        "35.000000",
        "0.35",
        (100, 2),
        (PositionSide::Short, "-100.0000", Some("0.65")),
    )]
    #[case::short_no_custom_payout(
        -1,
        "25.5000",
        "8.925000",
        "0.35",
        (1000, 2),
        (PositionSide::Short, "-25.5000", Some("9.65")),
    )]
    #[case::explicit_zero_yes(
        1,
        "0.0000",
        "0.000000",
        "0.00",
        (100, 2),
        (PositionSide::Flat, "0", None),
    )]
    #[case::explicit_zero_no(
        -1,
        "0.0000",
        "0.000000",
        "0.00",
        (100, 2),
        (PositionSide::Flat, "0", None),
    )]
    fn test_parse_ws_binary_option_position_status_report(
        #[case] sign: i8,
        #[case] size: &str,
        #[case] entry_quote: &str,
        #[case] avg_entry_price: &str,
        #[case] book_spec: (i64, u8),
        #[case] expected: (PositionSide, &str, Option<&str>),
    ) {
        let (settlement_cap, price_precision) = book_spec;
        let (expected_side, expected_signed_qty, expected_avg_px) = expected;
        let instrument = create_test_binary_option(settlement_cap, price_precision);

        let position = LighterBinaryOptionPosition {
            market_id: 4206,
            sign,
            size: Decimal::from_str(size).unwrap(),
            entry_quote: Decimal::from_str(entry_quote).unwrap(),
            avg_entry_price: Decimal::from_str(avg_entry_price).unwrap(),
        };

        let report = parse_ws_binary_option_position_status_report(
            &position,
            &instrument,
            account_id(),
            UnixNanos::from(10),
            UnixNanos::from(20),
        )
        .unwrap();

        assert_eq!(report.account_id, account_id());
        assert_eq!(report.instrument_id, instrument.id());
        assert_eq!(report.position_side, expected_side);
        assert_eq!(report.quantity, Quantity::from(size));
        assert_eq!(
            report.signed_decimal_qty,
            Decimal::from_str(expected_signed_qty).unwrap()
        );
        assert_eq!(
            report.avg_px_open,
            expected_avg_px.map(|px| Decimal::from_str(px).unwrap())
        );
        assert_eq!(report.liquidation_price, None);
        assert_eq!(report.ts_last, UnixNanos::from(10));
        assert_eq!(report.ts_init, UnixNanos::from(20));
    }

    #[rstest]
    #[case::invalid_sign_zero(0, "10.0000", "5.000000", "0.50")]
    #[case::invalid_sign_two(2, "10.0000", "5.000000", "0.50")]
    #[case::negative_size(1, "-10.0000", "5.000000", "0.50")]
    #[case::negative_entry_quote(1, "10.0000", "-1.000000", "0.50")]
    #[case::sub_precision_nonzero_size(1, "0.00001", "0.000005", "0.50")]
    #[case::negative_avg_entry_price(1, "10.0000", "5.000000", "-0.01")]
    #[case::avg_entry_price_above_payout(-1, "10.0000", "10.500000", "1.05")]
    fn test_parse_ws_binary_option_position_status_report_rejects_malformed(
        #[case] sign: i8,
        #[case] size: &str,
        #[case] entry_quote: &str,
        #[case] avg_entry_price: &str,
    ) {
        let instrument = create_test_binary_option(100, 2);

        let position = LighterBinaryOptionPosition {
            market_id: 4206,
            sign,
            size: Decimal::from_str(size).unwrap(),
            entry_quote: Decimal::from_str(entry_quote).unwrap(),
            avg_entry_price: Decimal::from_str(avg_entry_price).unwrap(),
        };

        assert!(
            parse_ws_binary_option_position_status_report(
                &position,
                &instrument,
                account_id(),
                UnixNanos::from(10),
                UnixNanos::from(20),
            )
            .is_err()
        );
    }

    #[rstest]
    fn test_parse_ws_binary_option_position_status_report_rejects_non_binary_option() {
        let perp = create_test_instrument();

        let position = LighterBinaryOptionPosition {
            market_id: 0,
            sign: 1,
            size: Decimal::from_str("10.0000").unwrap(),
            entry_quote: Decimal::from_str("5.000000").unwrap(),
            avg_entry_price: Decimal::from_str("0.50").unwrap(),
        };

        assert!(
            parse_ws_binary_option_position_status_report(
                &position,
                &perp,
                account_id(),
                UnixNanos::from(10),
                UnixNanos::from(20),
            )
            .is_err()
        );
    }
}
