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

//! WebSocket message parsers for converting Kraken Futures streaming data to Nautilus domain models.

use anyhow::Context;
use nautilus_core::{UUID4, datetime::NANOSECONDS_IN_MILLISECOND, nanos::UnixNanos};
use nautilus_model::{
    data::{
        BookOrder, FundingRateUpdate, IndexPriceUpdate, MarkPriceUpdate, OrderBookDelta, QuoteTick,
        TradeTick,
    },
    enums::{
        AggressorSide, BookAction, OrderSide, OrderStatus, OrderType, RecordFlag, TriggerType,
    },
    identifiers::{AccountId, TradeId},
    instruments::{Instrument, any::InstrumentAny},
    reports::{FillReport, OrderStatusReport},
    types::{Money, Price, Quantity},
};
use rust_decimal::Decimal;

use super::messages::{
    KrakenFuturesBookDelta, KrakenFuturesBookSnapshot, KrakenFuturesFill, KrakenFuturesOpenOrder,
    KrakenFuturesTickerData, KrakenFuturesTradeData,
};
use crate::common::{
    enums::KrakenOrderSide,
    parse::{
        echoed_client_order_id, fee_currency, parse_futures_order_type_time_in_force,
        parse_venue_order_id,
    },
};

fn millis_to_nanos(millis: i64) -> UnixNanos {
    UnixNanos::from((millis as u64) * NANOSECONDS_IN_MILLISECOND)
}

pub fn parse_futures_ws_quote_tick(
    ticker: &KrakenFuturesTickerData,
    instrument: &InstrumentAny,
    ts_init: UnixNanos,
) -> anyhow::Result<QuoteTick> {
    let price_precision = instrument.price_precision();
    let size_precision = instrument.size_precision();

    let bid = ticker.bid.context("Ticker missing bid")?;
    let ask = ticker.ask.context("Ticker missing ask")?;
    let bid_size = ticker.bid_size.unwrap_or(Decimal::ZERO);
    let ask_size = ticker.ask_size.unwrap_or(Decimal::ZERO);

    let bid_price =
        Price::from_decimal_dp(bid, price_precision).context("Failed to construct bid Price")?;
    let ask_price =
        Price::from_decimal_dp(ask, price_precision).context("Failed to construct ask Price")?;
    let bid_qty = Quantity::from_decimal_dp(bid_size, size_precision)
        .context("Failed to construct bid Quantity")?;
    let ask_qty = Quantity::from_decimal_dp(ask_size, size_precision)
        .context("Failed to construct ask Quantity")?;

    let ts_event = ticker.time.map_or(ts_init, millis_to_nanos);

    Ok(QuoteTick::new(
        instrument.id(),
        bid_price,
        ask_price,
        bid_qty,
        ask_qty,
        ts_event,
        ts_init,
    ))
}

pub fn parse_futures_ws_trade_tick(
    trade: &KrakenFuturesTradeData,
    instrument: &InstrumentAny,
    ts_init: UnixNanos,
) -> anyhow::Result<TradeTick> {
    let price_precision = instrument.price_precision();
    let size_precision = instrument.size_precision();

    let price = Price::from_decimal_dp(trade.price, price_precision)
        .context("Failed to construct trade Price")?;
    let size = Quantity::from_decimal_dp(trade.qty, size_precision)
        .context("Failed to construct trade Quantity")?;

    let aggressor = match trade.side {
        KrakenOrderSide::Buy => AggressorSide::Buy,
        KrakenOrderSide::Sell => AggressorSide::Sell,
    };

    let trade_id = match trade.uid.as_deref() {
        Some(uid) => TradeId::new_checked(uid)
            .with_context(|| format!("Invalid uid '{uid}' in Kraken futures trade"))?,
        None => TradeId::new(trade.seq.to_string()),
    };

    let ts_event = millis_to_nanos(trade.time);

    TradeTick::new_checked(
        instrument.id(),
        price,
        size,
        aggressor,
        trade_id,
        ts_event,
        ts_init,
    )
    .context("Failed to construct TradeTick from Kraken futures trade")
}

pub fn parse_futures_ws_book_snapshot_deltas(
    snapshot: &KrakenFuturesBookSnapshot,
    instrument: &InstrumentAny,
    sequence: u64,
    ts_init: UnixNanos,
) -> anyhow::Result<Vec<OrderBookDelta>> {
    let instrument_id = instrument.id();
    let price_precision = instrument.price_precision();
    let size_precision = instrument.size_precision();
    let ts_event = millis_to_nanos(snapshot.timestamp);

    let capacity = snapshot.bids.len() + snapshot.asks.len() + 1;
    let mut deltas = Vec::with_capacity(capacity);

    // Leading CLEAR delta to reset the book
    deltas.push(OrderBookDelta::clear(
        instrument_id,
        sequence,
        ts_event,
        ts_init,
    ));

    for level in &snapshot.bids {
        if level.qty <= Decimal::ZERO {
            continue;
        }

        let price = Price::from_decimal_dp(level.price, price_precision)?;
        let size = Quantity::from_decimal_dp(level.qty, size_precision)?;
        let order_id = price.raw() as u64;

        let order = BookOrder::new(OrderSide::Buy, price, size, order_id);
        deltas.push(OrderBookDelta::new(
            instrument_id,
            BookAction::Add,
            order,
            RecordFlag::F_SNAPSHOT as u8,
            sequence,
            ts_event,
            ts_init,
        ));
    }

    for level in &snapshot.asks {
        if level.qty <= Decimal::ZERO {
            continue;
        }

        let price = Price::from_decimal_dp(level.price, price_precision)?;
        let size = Quantity::from_decimal_dp(level.qty, size_precision)?;
        let order_id = price.raw() as u64;

        let order = BookOrder::new(OrderSide::Sell, price, size, order_id);
        deltas.push(OrderBookDelta::new(
            instrument_id,
            BookAction::Add,
            order,
            RecordFlag::F_SNAPSHOT as u8,
            sequence,
            ts_event,
            ts_init,
        ));
    }

    if let Some(last) = deltas.last_mut() {
        last.flags |= RecordFlag::F_LAST as u8;
    }

    Ok(deltas)
}

pub fn parse_futures_ws_book_delta(
    delta: &KrakenFuturesBookDelta,
    instrument: &InstrumentAny,
    sequence: u64,
    ts_init: UnixNanos,
) -> anyhow::Result<OrderBookDelta> {
    let price_precision = instrument.price_precision();
    let size_precision = instrument.size_precision();

    let price = Price::from_decimal_dp(delta.price, price_precision)?;
    let size = Quantity::from_decimal_dp(delta.qty, size_precision)?;
    let action = if size.is_zero() {
        BookAction::Delete
    } else {
        BookAction::Update
    };

    let side = match delta.side {
        KrakenOrderSide::Buy => OrderSide::Buy,
        KrakenOrderSide::Sell => OrderSide::Sell,
    };

    let order_id = price.raw() as u64;

    let order = BookOrder::new(side, price, size, order_id);
    let ts_event = millis_to_nanos(delta.timestamp);

    Ok(OrderBookDelta::new(
        instrument.id(),
        action,
        order,
        RecordFlag::F_LAST as u8,
        sequence,
        ts_event,
        ts_init,
    ))
}

fn parse_ws_direction(direction: i32) -> OrderSide {
    if direction == 0 {
        OrderSide::Buy
    } else {
        OrderSide::Sell
    }
}

fn infer_order_status(order: &KrakenFuturesOpenOrder, is_cancel: bool) -> OrderStatus {
    if is_cancel {
        OrderStatus::Canceled
    } else if order.qty == Decimal::ZERO && order.filled > Decimal::ZERO {
        OrderStatus::Filled
    } else if order.filled > Decimal::ZERO {
        OrderStatus::PartiallyFilled
    } else {
        OrderStatus::Accepted
    }
}

pub fn parse_futures_ws_order_status_report(
    order: &KrakenFuturesOpenOrder,
    is_cancel: bool,
    reason: Option<&str>,
    instrument: &InstrumentAny,
    account_id: AccountId,
    ts_init: UnixNanos,
) -> anyhow::Result<OrderStatusReport> {
    let venue_order_id = parse_venue_order_id(&order.order_id, "futures order delta")?;
    let order_side = parse_ws_direction(order.direction);
    let order_type = OrderType::from(order.order_type);
    let order_type = if order_type == OrderType::MarketIfTouched && order.limit_price.is_some() {
        OrderType::LimitIfTouched
    } else {
        order_type
    };

    let order_status = infer_order_status(order, is_cancel);
    let (time_in_force, post_only) = parse_futures_order_type_time_in_force(order.order_type);

    let price_precision = instrument.price_precision();
    let size_precision = instrument.size_precision();

    let quantity = parse_futures_ws_order_quantity(order, size_precision)?;
    let filled_qty = Quantity::from_decimal_dp(order.filled, size_precision)
        .context("Failed to parse order filled")?;

    let ts_accepted = millis_to_nanos(order.time);
    let ts_last = millis_to_nanos(order.last_update_time);

    let mut report = OrderStatusReport {
        account_id,
        instrument_id: instrument.id(),
        client_order_id: echoed_client_order_id(order.cli_ord_id.as_deref()),
        venue_order_id,
        order_side: order_side.into(),
        order_type,
        time_in_force,
        order_status,
        quantity,
        filled_qty,
        report_id: UUID4::new(),
        ts_accepted,
        ts_last,
        ts_init,
        order_list_id: None,
        venue_position_id: None,
        linked_order_ids: None,
        parent_order_id: None,
        contingency_type: None,
        expire_time: None,
        price: None,
        activation_price: None,
        trigger_price: None,
        trigger_type: None,
        limit_offset: None,
        trailing_offset: None,
        trailing_offset_type: None,
        display_qty: None,
        avg_px: None,
        post_only,
        reduce_only: order.reduce_only,
        cancel_reason: None,
        ts_triggered: None,
    };

    if let Some(px) = order.limit_price {
        report.price = Some(Price::from_decimal_dp(px, price_precision)?);
    }

    if let Some(px) = order.stop_price {
        report.trigger_price = Some(Price::from_decimal_dp(px, price_precision)?);
        report.trigger_type = Some(order.trigger_signal.as_deref().map_or(
            TriggerType::Default,
            |s| match s {
                "mark" | "mark_price" => TriggerType::MarkPrice,
                "spot" | "spot_price" | "index" | "index_price" => TriggerType::IndexPrice,
                _ => TriggerType::LastPrice,
            },
        ));
    }

    if let Some(reason) = reason
        && !reason.is_empty()
    {
        report.cancel_reason = Some(reason.to_string());
    }

    Ok(report)
}

pub(crate) fn parse_futures_ws_order_quantity(
    order: &KrakenFuturesOpenOrder,
    size_precision: u8,
) -> anyhow::Result<Quantity> {
    anyhow::ensure!(
        order.qty >= Decimal::ZERO && order.filled >= Decimal::ZERO,
        "expected non-negative order quantities, was qty={}, filled={}",
        order.qty,
        order.filled
    );

    // The feed sends open quantity in `qty` and cumulative fills in `filled`
    let total_qty = order
        .qty
        .checked_add(order.filled)
        .context("total order quantity overflow")?;
    Quantity::from_decimal_dp(total_qty, size_precision).context("invalid total order quantity")
}

pub fn parse_futures_ws_fill_report(
    fill: &KrakenFuturesFill,
    instrument: &InstrumentAny,
    account_id: AccountId,
    ts_init: UnixNanos,
) -> anyhow::Result<FillReport> {
    let price_precision = instrument.price_precision();
    let size_precision = instrument.size_precision();

    let venue_order_id = parse_venue_order_id(
        &fill.order_id,
        format_args!("futures fill {}", fill.fill_id),
    )?;
    let trade_id = TradeId::new_checked(&fill.fill_id)
        .with_context(|| format!("Invalid fill_id '{}' in Kraken futures fill", fill.fill_id))?;

    let order_side = if fill.buy {
        OrderSide::Buy
    } else {
        OrderSide::Sell
    };

    let last_qty =
        Quantity::from_decimal_dp(fill.qty, size_precision).context("Failed to parse fill qty")?;
    let last_px = Price::from_decimal_dp(fill.price, price_precision)
        .context("Failed to parse fill price")?;

    let liquidity_side = fill.fill_type.into();

    let fee = fill.fee_paid.unwrap_or(Decimal::ZERO);
    // The venue reports the fee currency, which on an inverse contract is not the quote.
    let commission_currency = fill.fee_currency.as_deref().map_or_else(
        || instrument.quote_currency(),
        |reported| fee_currency(reported, instrument),
    );
    let commission = Money::from_decimal(fee, commission_currency)?;

    let ts_event = millis_to_nanos(fill.time);

    let client_order_id = echoed_client_order_id(fill.cli_ord_id.as_deref());

    Ok(FillReport::new(
        account_id,
        instrument.id(),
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

pub fn parse_futures_ws_mark_price(
    ticker: &KrakenFuturesTickerData,
    instrument: &InstrumentAny,
    ts_init: UnixNanos,
) -> Option<MarkPriceUpdate> {
    let mark_price = ticker.mark_price?;
    let price = Price::from_decimal_dp(mark_price, instrument.price_precision()).ok()?;
    let ts_event = ticker.time.map_or(ts_init, millis_to_nanos);
    Some(MarkPriceUpdate::new(
        instrument.id(),
        price,
        ts_event,
        ts_init,
    ))
}

pub fn parse_futures_ws_index_price(
    ticker: &KrakenFuturesTickerData,
    instrument: &InstrumentAny,
    ts_init: UnixNanos,
) -> Option<IndexPriceUpdate> {
    let index = ticker.index?;
    let price = Price::from_decimal_dp(index, instrument.price_precision()).ok()?;
    let ts_event = ticker.time.map_or(ts_init, millis_to_nanos);
    Some(IndexPriceUpdate::new(
        instrument.id(),
        price,
        ts_event,
        ts_init,
    ))
}

pub fn parse_futures_ws_funding_rate(
    ticker: &KrakenFuturesTickerData,
    instrument: &InstrumentAny,
    ts_init: UnixNanos,
) -> Option<FundingRateUpdate> {
    let rate = ticker.relative_funding_rate?;
    let ts_event = ticker.time.map_or(ts_init, millis_to_nanos);
    let next_funding_ns = ticker
        .next_funding_rate_time
        .map(|t| millis_to_nanos(t as i64));
    Some(FundingRateUpdate::new(
        instrument.id(),
        rate,
        None,
        next_funding_ns,
        ts_event,
        ts_init,
    ))
}

#[cfg(test)]
mod tests {
    use nautilus_model::{
        data::OrderBookDeltas,
        enums::{CurrencyType, LiquiditySide, OrderSide, TimeInForce},
        identifiers::{InstrumentId, Symbol},
        instruments::crypto_perpetual::CryptoPerpetual,
        types::Currency,
    };
    use rstest::rstest;
    use rust_decimal_macros::dec;

    use super::*;
    use crate::common::{
        consts::KRAKEN_VENUE,
        enums::{KrakenFillType, KrakenFuturesOrderType},
    };

    const TS: UnixNanos = UnixNanos::new(1_700_000_000_000_000_000);

    fn create_mock_perp() -> InstrumentAny {
        let instrument_id = InstrumentId::new(Symbol::new("PI_XBTUSD"), *KRAKEN_VENUE);
        InstrumentAny::CryptoPerpetual(
            CryptoPerpetual::builder()
                .instrument_id(instrument_id)
                .raw_symbol(Symbol::new("PI_XBTUSD"))
                .base_currency(Currency::BTC())
                .quote_currency(Currency::USD())
                .settlement_currency(Currency::USD())
                .is_inverse(false)
                .price_precision(1)
                .size_precision(0)
                .price_increment(Price::from("0.5"))
                .size_increment(Quantity::from("1"))
                .ts_event(TS)
                .ts_init(TS)
                .build()
                .unwrap(),
        )
    }

    #[rstest]
    fn test_parse_futures_ws_quote_tick() {
        let json = include_str!("../../../test_data/ws_futures_ticker.json");
        let ticker: KrakenFuturesTickerData = serde_json::from_str(json).unwrap();
        let instrument = create_mock_perp();

        let quote = parse_futures_ws_quote_tick(&ticker, &instrument, TS).unwrap();

        assert_eq!(quote.instrument_id, instrument.id());
        assert_eq!(quote.bid_price, Price::from("21978.5"));
        assert_eq!(quote.ask_price, Price::from("21987.0"));
        assert_eq!(quote.bid_size, Quantity::from("2536.0"));
        assert_eq!(quote.ask_size, Quantity::from("13948.0"));
    }

    #[rstest]
    fn test_parse_futures_ws_trade_tick() {
        let json = include_str!("../../../test_data/ws_futures_trade.json");
        let trade: KrakenFuturesTradeData = serde_json::from_str(json).unwrap();
        let instrument = create_mock_perp();

        let tick = parse_futures_ws_trade_tick(&trade, &instrument, TS).unwrap();

        assert_eq!(tick.instrument_id, instrument.id());
        assert_eq!(tick.price, Price::from("34969.5"));
        assert_eq!(tick.size, Quantity::from("15000.0"));
        assert_eq!(tick.aggressor_side, AggressorSide::Sell);
    }

    /// Kraken generates trade uids, so one that is not a valid trade id fails its tick with the
    /// field named.
    #[rstest]
    #[case::empty("")]
    #[case::blank("   ")]
    #[case::non_ascii("fill-\u{e9}")]
    #[case::interior_nul("fill\u{0}id")]
    #[case::too_long("0123456789012345678901234567890123456")]
    fn test_parse_futures_ws_trade_tick_fails_on_an_invalid_uid(#[case] uid: &str) {
        let json = include_str!("../../../test_data/ws_futures_trade.json");
        let mut trade: KrakenFuturesTradeData = serde_json::from_str(json).unwrap();
        trade.uid = Some(uid.to_string());

        let error = parse_futures_ws_trade_tick(&trade, &create_mock_perp(), TS).unwrap_err();

        assert_eq!(
            error.to_string(),
            format!("Invalid uid '{uid}' in Kraken futures trade")
        );
    }

    /// A trade without a uid takes its sequence number as its trade id.
    #[rstest]
    fn test_parse_futures_ws_trade_tick_without_uid_takes_the_sequence_number() {
        let json = include_str!("../../../test_data/ws_futures_trade.json");
        let mut trade: KrakenFuturesTradeData = serde_json::from_str(json).unwrap();
        trade.uid = None;

        let tick = parse_futures_ws_trade_tick(&trade, &create_mock_perp(), TS).unwrap();

        assert_eq!(tick.trade_id.as_str(), trade.seq.to_string());
    }

    fn assert_snapshot_delta_flags(instrument_id: InstrumentId, deltas: Vec<OrderBookDelta>) {
        assert!(!deltas.is_empty());
        assert!(
            deltas
                .iter()
                .all(|d| RecordFlag::F_SNAPSHOT.matches(d.flags))
        );
        let (last, init) = deltas.split_last().unwrap();
        assert!(init.iter().all(|d| !RecordFlag::F_LAST.matches(d.flags)));
        assert!(RecordFlag::F_LAST.matches(last.flags));

        let batch = OrderBookDeltas::new(instrument_id, deltas);
        assert!(RecordFlag::F_SNAPSHOT.matches(batch.flags));
        assert!(RecordFlag::F_LAST.matches(batch.flags));
    }

    #[rstest]
    fn test_parse_futures_ws_book_snapshot() {
        let json = include_str!("../../../test_data/ws_futures_book_snapshot.json");
        let snapshot: KrakenFuturesBookSnapshot = serde_json::from_str(json).unwrap();
        let instrument = create_mock_perp();

        let deltas = parse_futures_ws_book_snapshot_deltas(&snapshot, &instrument, 0, TS).unwrap();

        // CLEAR + 2 bids + 2 asks = 5
        assert_eq!(deltas.len(), 5);
        assert_eq!(deltas[0].action, BookAction::Clear);
        assert_eq!(deltas[1].action, BookAction::Add);
        assert_eq!(deltas[1].order.side, OrderSide::Buy.into());
        assert_eq!(deltas[3].order.side, OrderSide::Sell.into());
        assert_snapshot_delta_flags(instrument.id(), deltas);
    }

    #[rstest]
    fn test_parse_futures_ws_book_snapshot_skips_zero_qty() {
        let json = include_str!("../../../test_data/ws_futures_book_snapshot_with_zero_qty.json");
        let snapshot: KrakenFuturesBookSnapshot = serde_json::from_str(json).unwrap();
        let instrument = create_mock_perp();

        let deltas = parse_futures_ws_book_snapshot_deltas(&snapshot, &instrument, 0, TS).unwrap();

        // CLEAR + 2 bids (skipped qty=0) + 1 ask (skipped qty=0) = 4
        assert_eq!(deltas.len(), 4);
        assert_eq!(deltas[0].action, BookAction::Clear);
        assert_eq!(deltas[1].order.side, OrderSide::Buy.into());
        assert_eq!(deltas[1].order.price, Price::from("34892.5"));
        assert_eq!(deltas[2].order.side, OrderSide::Buy.into());
        assert_eq!(deltas[2].order.price, Price::from("34891.5"));
        assert_eq!(deltas[3].order.side, OrderSide::Sell.into());
        assert_eq!(deltas[3].order.price, Price::from("34912.0"));
        assert_snapshot_delta_flags(instrument.id(), deltas);
    }

    #[rstest]
    fn test_parse_futures_ws_book_snapshot_all_zero_qty_marks_clear_last() {
        let json = include_str!("../../../test_data/ws_futures_book_snapshot.json");
        let mut snapshot: KrakenFuturesBookSnapshot = serde_json::from_str(json).unwrap();
        for level in snapshot.bids.iter_mut().chain(snapshot.asks.iter_mut()) {
            level.qty = Decimal::ZERO;
        }

        let instrument = create_mock_perp();

        let deltas = parse_futures_ws_book_snapshot_deltas(&snapshot, &instrument, 0, TS).unwrap();

        assert_eq!(deltas.len(), 1);
        assert_eq!(deltas[0].action, BookAction::Clear);
        assert_eq!(
            deltas[0].flags,
            RecordFlag::F_SNAPSHOT as u8 | RecordFlag::F_LAST as u8
        );
        assert_snapshot_delta_flags(instrument.id(), deltas);
    }

    #[rstest]
    fn test_parse_futures_ws_book_delta() {
        let json = include_str!("../../../test_data/ws_futures_book_delta.json");
        let delta_msg: KrakenFuturesBookDelta = serde_json::from_str(json).unwrap();
        let instrument = create_mock_perp();

        let delta = parse_futures_ws_book_delta(&delta_msg, &instrument, 10, TS).unwrap();

        assert_eq!(delta.instrument_id, instrument.id());
        assert_eq!(delta.order.side, OrderSide::Sell.into());
        assert_eq!(delta.action, BookAction::Delete); // qty=0
        assert_eq!(delta.sequence, 10);
        assert!(RecordFlag::F_LAST.matches(delta.flags));
        assert!(!RecordFlag::F_SNAPSHOT.matches(delta.flags));
    }

    #[rstest]
    fn test_parse_futures_ws_order_status_report_new_order() {
        let order = KrakenFuturesOpenOrder {
            instrument: ustr::Ustr::from("PI_XBTUSD"),
            time: 1_700_000_000_000,
            last_update_time: 1_700_000_000_100,
            qty: dec!(1000),
            filled: Decimal::ZERO,
            limit_price: Some(dec!(35000)),
            stop_price: None,
            order_type: KrakenFuturesOrderType::Limit,
            order_id: "abc-123".to_string(),
            cli_ord_id: Some("my-order-1".to_string()),
            direction: 0,
            reduce_only: false,
            trigger_signal: None,
        };

        let instrument = create_mock_perp();
        let account_id = AccountId::from("KRAKEN-001");

        let report =
            parse_futures_ws_order_status_report(&order, false, None, &instrument, account_id, TS)
                .unwrap();

        assert_eq!(report.order_status, OrderStatus::Accepted);
        assert_eq!(report.order_side, OrderSide::Buy.into());
        assert_eq!(report.order_type, OrderType::Limit);
        assert_eq!(report.quantity.as_decimal(), dec!(1000));
        assert_eq!(report.filled_qty.as_decimal(), Decimal::ZERO);
        assert_eq!(report.price.unwrap().as_decimal(), dec!(35000));
    }

    #[rstest]
    fn test_parse_futures_ws_order_status_report_fails_on_an_invalid_order_id() {
        let order = KrakenFuturesOpenOrder {
            instrument: ustr::Ustr::from("PI_XBTUSD"),
            time: 1_700_000_000_000,
            last_update_time: 1_700_000_000_100,
            qty: dec!(1000),
            filled: Decimal::ZERO,
            limit_price: Some(dec!(35000)),
            stop_price: None,
            order_type: KrakenFuturesOrderType::Limit,
            order_id: String::new(),
            cli_ord_id: None,
            direction: 0,
            reduce_only: false,
            trigger_signal: None,
        };

        let error = parse_futures_ws_order_status_report(
            &order,
            false,
            None,
            &create_mock_perp(),
            AccountId::from("KRAKEN-001"),
            TS,
        )
        .unwrap_err();

        assert_eq!(
            error.to_string(),
            "Invalid order_id '' in Kraken futures order delta"
        );
    }

    /// The dispatch logs only this message for the fill it drops, so the message names the fill.
    #[rstest]
    fn test_parse_futures_ws_fill_report_names_the_fill_of_an_invalid_order_id() {
        let json = include_str!("../../../test_data/ws_futures_fills_delta.json");
        let fills_delta: super::super::messages::KrakenFuturesFillsDelta =
            serde_json::from_str(json).unwrap();
        let mut fill = fills_delta.fills[0].clone();
        fill.order_id = String::new();

        let error = parse_futures_ws_fill_report(
            &fill,
            &create_mock_perp(),
            AccountId::from("KRAKEN-001"),
            TS,
        )
        .unwrap_err();

        assert_eq!(
            error.to_string(),
            format!(
                "Invalid order_id '' in Kraken futures fill {}",
                fill.fill_id
            )
        );
    }

    /// A client order id echo that is not a valid id, which another tool on the account may send,
    /// names no order: the report carries none instead of the read failing.
    #[rstest]
    #[case::empty("")]
    #[case::blank("   ")]
    #[case::non_ascii("ordre-\u{e9}t\u{e9}")]
    fn test_parse_futures_ws_order_status_report_drops_an_invalid_client_order_id(
        #[case] cli_ord_id: &str,
    ) {
        let order = KrakenFuturesOpenOrder {
            instrument: ustr::Ustr::from("PI_XBTUSD"),
            time: 1_700_000_000_000,
            last_update_time: 1_700_000_000_100,
            qty: dec!(1000),
            filled: Decimal::ZERO,
            limit_price: Some(dec!(35000)),
            stop_price: None,
            order_type: KrakenFuturesOrderType::Limit,
            order_id: "abc-123".to_string(),
            cli_ord_id: Some(cli_ord_id.to_string()),
            direction: 0,
            reduce_only: false,
            trigger_signal: None,
        };

        let report = parse_futures_ws_order_status_report(
            &order,
            false,
            None,
            &create_mock_perp(),
            AccountId::from("KRAKEN-001"),
            TS,
        )
        .unwrap();

        assert_eq!(report.client_order_id, None);
        assert_eq!(report.venue_order_id.as_str(), "abc-123");
    }

    /// A fill's client order id echo that is not a valid id names no order.
    #[rstest]
    #[case::blank("   ")]
    #[case::non_ascii("ordre-\u{e9}t\u{e9}")]
    fn test_parse_futures_ws_fill_report_drops_an_invalid_client_order_id(
        #[case] cli_ord_id: &str,
    ) {
        let json = include_str!("../../../test_data/ws_futures_fills_delta.json");
        let fills_delta: super::super::messages::KrakenFuturesFillsDelta =
            serde_json::from_str(json).unwrap();
        let mut fill = fills_delta.fills[0].clone();
        fill.cli_ord_id = Some(cli_ord_id.to_string());

        let report = parse_futures_ws_fill_report(
            &fill,
            &create_mock_perp(),
            AccountId::from("KRAKEN-001"),
            TS,
        )
        .unwrap();

        assert_eq!(report.client_order_id, None);
    }

    /// Kraken generates fill ids, so one that is not a valid trade id fails its fill with the
    /// field named instead of ending the process.
    #[rstest]
    #[case::empty("")]
    #[case::blank("   ")]
    #[case::non_ascii("fill-\u{e9}")]
    #[case::interior_nul("fill\u{0}id")]
    #[case::too_long("0123456789012345678901234567890123456")]
    fn test_parse_futures_ws_fill_report_fails_on_an_invalid_fill_id(#[case] fill_id: &str) {
        let json = include_str!("../../../test_data/ws_futures_fills_delta.json");
        let fills_delta: super::super::messages::KrakenFuturesFillsDelta =
            serde_json::from_str(json).unwrap();
        let mut fill = fills_delta.fills[0].clone();
        fill.fill_id = fill_id.to_string();

        let error = parse_futures_ws_fill_report(
            &fill,
            &create_mock_perp(),
            AccountId::from("KRAKEN-001"),
            TS,
        )
        .unwrap_err();

        assert_eq!(
            error.to_string(),
            format!("Invalid fill_id '{fill_id}' in Kraken futures fill")
        );
    }

    #[rstest]
    fn test_parse_futures_ws_order_status_report_canceled() {
        let order = KrakenFuturesOpenOrder {
            instrument: ustr::Ustr::from("PI_XBTUSD"),
            time: 1_700_000_000_000,
            last_update_time: 1_700_000_001_000,
            qty: dec!(1000),
            filled: Decimal::ZERO,
            limit_price: Some(dec!(35000)),
            stop_price: None,
            order_type: KrakenFuturesOrderType::Limit,
            order_id: "abc-123".to_string(),
            cli_ord_id: None,
            direction: 1,
            reduce_only: false,
            trigger_signal: None,
        };

        let instrument = create_mock_perp();
        let account_id = AccountId::from("KRAKEN-001");

        let report = parse_futures_ws_order_status_report(
            &order,
            true,
            Some("cancelled_by_user"),
            &instrument,
            account_id,
            TS,
        )
        .unwrap();

        assert_eq!(report.order_status, OrderStatus::Canceled);
        assert_eq!(report.order_side, OrderSide::Sell.into());
        assert_eq!(report.cancel_reason.as_deref(), Some("cancelled_by_user"));
    }

    /// The `ioc` and `post` types reach the report as `IOC` and post-only `GTC`, and any other type
    /// stays `GTC` and not post-only.
    #[rstest]
    #[case::limit(KrakenFuturesOrderType::Limit, TimeInForce::Gtc, false)]
    #[case::ioc(KrakenFuturesOrderType::Ioc, TimeInForce::Ioc, false)]
    #[case::post(KrakenFuturesOrderType::Post, TimeInForce::Gtc, true)]
    #[case::stop(KrakenFuturesOrderType::StopLower, TimeInForce::Gtc, false)]
    #[case::take_profit(KrakenFuturesOrderType::TakeProfit, TimeInForce::Gtc, false)]
    fn test_parse_futures_ws_order_status_report_time_in_force(
        #[case] order_type: KrakenFuturesOrderType,
        #[case] time_in_force: TimeInForce,
        #[case] post_only: bool,
    ) {
        let order = KrakenFuturesOpenOrder {
            instrument: ustr::Ustr::from("PI_XBTUSD"),
            time: 1_700_000_000_000,
            last_update_time: 1_700_000_000_100,
            qty: dec!(1000),
            filled: Decimal::ZERO,
            limit_price: Some(dec!(35000)),
            stop_price: None,
            order_type,
            order_id: "abc-123".to_string(),
            cli_ord_id: None,
            direction: 0,
            reduce_only: false,
            trigger_signal: None,
        };

        let report = parse_futures_ws_order_status_report(
            &order,
            false,
            None,
            &create_mock_perp(),
            AccountId::from("KRAKEN-001"),
            TS,
        )
        .unwrap();

        assert_eq!(report.time_in_force, time_in_force);
        assert_eq!(report.post_only, post_only);
    }

    #[rstest]
    fn test_parse_futures_ws_order_status_report_market_if_touched() {
        let order = KrakenFuturesOpenOrder {
            instrument: ustr::Ustr::from("PI_XBTUSD"),
            time: 1_700_000_000_000,
            last_update_time: 1_700_000_000_100,
            qty: dec!(500),
            filled: Decimal::ZERO,
            limit_price: None,
            stop_price: Some(dec!(36000)),
            order_type: KrakenFuturesOrderType::TakeProfit,
            order_id: "tp-001".to_string(),
            cli_ord_id: Some("my-tp-1".to_string()),
            direction: 0,
            reduce_only: true,
            trigger_signal: None,
        };

        let instrument = create_mock_perp();
        let account_id = AccountId::from("KRAKEN-001");

        let report =
            parse_futures_ws_order_status_report(&order, false, None, &instrument, account_id, TS)
                .unwrap();

        assert_eq!(report.order_type, OrderType::MarketIfTouched);
        assert_eq!(report.trigger_price.unwrap().as_decimal(), dec!(36000));
        assert!(report.price.is_none());
        assert!(report.reduce_only);
    }

    #[rstest]
    fn test_parse_futures_ws_order_status_report_limit_if_touched() {
        let order = KrakenFuturesOpenOrder {
            instrument: ustr::Ustr::from("PI_XBTUSD"),
            time: 1_700_000_000_000,
            last_update_time: 1_700_000_000_100,
            qty: dec!(500),
            filled: Decimal::ZERO,
            limit_price: Some(dec!(35500)),
            stop_price: Some(dec!(36000)),
            order_type: KrakenFuturesOrderType::TakeProfit,
            order_id: "tpl-001".to_string(),
            cli_ord_id: Some("my-tpl-1".to_string()),
            direction: 1,
            reduce_only: false,
            trigger_signal: None,
        };

        let instrument = create_mock_perp();
        let account_id = AccountId::from("KRAKEN-001");

        let report =
            parse_futures_ws_order_status_report(&order, false, None, &instrument, account_id, TS)
                .unwrap();

        assert_eq!(report.order_type, OrderType::LimitIfTouched);
        assert_eq!(report.trigger_price.unwrap().as_decimal(), dec!(36000));
        assert_eq!(report.price.unwrap().as_decimal(), dec!(35500));
        assert_eq!(report.order_side, OrderSide::Sell.into());
    }

    #[rstest]
    fn test_parse_futures_ws_order_status_report_spot_trigger_signal() {
        let order = KrakenFuturesOpenOrder {
            instrument: ustr::Ustr::from("PI_XBTUSD"),
            time: 1_700_000_000_000,
            last_update_time: 1_700_000_000_100,
            qty: dec!(500),
            filled: Decimal::ZERO,
            limit_price: None,
            stop_price: Some(dec!(36000)),
            order_type: KrakenFuturesOrderType::TakeProfit,
            order_id: "tp-spot-001".to_string(),
            cli_ord_id: Some("my-tp-spot-1".to_string()),
            direction: 0,
            reduce_only: false,
            trigger_signal: Some("spot".to_string()),
        };

        let instrument = create_mock_perp();
        let account_id = AccountId::from("KRAKEN-001");

        let report =
            parse_futures_ws_order_status_report(&order, false, None, &instrument, account_id, TS)
                .unwrap();

        assert_eq!(report.trigger_type, Some(TriggerType::IndexPrice));
    }

    #[rstest]
    fn test_parse_futures_ws_order_status_report_partially_filled() {
        let order = KrakenFuturesOpenOrder {
            instrument: ustr::Ustr::from("PF_ETHUSD"),
            time: 1_700_000_000_000,
            last_update_time: 1_700_000_000_100,
            qty: dec!(13),
            filled: dec!(29),
            limit_price: Some(dec!(3500)),
            stop_price: None,
            order_type: KrakenFuturesOrderType::Limit,
            order_id: "order-part-fill-001".to_string(),
            cli_ord_id: Some("client-part-fill-1".to_string()),
            direction: 0,
            reduce_only: false,
            trigger_signal: None,
        };

        let instrument = create_mock_perp();
        let account_id = AccountId::from("KRAKEN-001");

        let report =
            parse_futures_ws_order_status_report(&order, false, None, &instrument, account_id, TS)
                .unwrap();

        assert_eq!(report.order_status, OrderStatus::PartiallyFilled);
        assert_eq!(report.quantity.as_decimal(), dec!(42));
        assert_eq!(report.filled_qty.as_decimal(), dec!(29));
    }

    #[rstest]
    fn test_parse_futures_ws_order_status_report_filled() {
        let order = KrakenFuturesOpenOrder {
            instrument: ustr::Ustr::from("PF_ETHUSD"),
            time: 1_700_000_000_000,
            last_update_time: 1_700_000_000_200,
            qty: Decimal::ZERO,
            filled: dec!(53),
            limit_price: Some(dec!(3500)),
            stop_price: None,
            order_type: KrakenFuturesOrderType::Limit,
            order_id: "order-fill-001".to_string(),
            cli_ord_id: Some("client-fill-1".to_string()),
            direction: 0,
            reduce_only: false,
            trigger_signal: None,
        };

        let instrument = create_mock_perp();
        let account_id = AccountId::from("KRAKEN-001");

        let report =
            parse_futures_ws_order_status_report(&order, false, None, &instrument, account_id, TS)
                .unwrap();

        assert_eq!(report.order_status, OrderStatus::Filled);
        assert_eq!(report.quantity.as_decimal(), dec!(53));
        assert_eq!(report.filled_qty.as_decimal(), dec!(53));
    }

    #[rstest]
    #[case::taker(KrakenFillType::Taker, LiquiditySide::Taker)]
    #[case::assignee(KrakenFillType::Assignee, LiquiditySide::NoLiquiditySide)]
    fn test_parse_futures_ws_fill_report(
        #[case] fill_type: KrakenFillType,
        #[case] expected_liquidity_side: LiquiditySide,
    ) {
        let json = include_str!("../../../test_data/ws_futures_fills_delta.json");
        let fills_delta: super::super::messages::KrakenFuturesFillsDelta =
            serde_json::from_str(json).unwrap();
        let mut fill = fills_delta.fills[0].clone();
        fill.fill_type = fill_type;

        let instrument_id = InstrumentId::new(Symbol::new("PF_ETHUSD"), *KRAKEN_VENUE);
        let usd = Currency::new("USD", 6, 0, "USD", CurrencyType::Fiat);
        let instrument = InstrumentAny::CryptoPerpetual(
            CryptoPerpetual::builder()
                .instrument_id(instrument_id)
                .raw_symbol(Symbol::new("PF_ETHUSD"))
                .base_currency(Currency::ETH())
                .quote_currency(usd)
                .settlement_currency(usd)
                .is_inverse(false)
                .price_precision(1)
                .size_precision(3)
                .price_increment(Price::from("0.5"))
                .size_increment(Quantity::from("0.001"))
                .ts_event(TS)
                .ts_init(TS)
                .build()
                .unwrap(),
        );

        let account_id = AccountId::from("KRAKEN-001");
        let report = parse_futures_ws_fill_report(&fill, &instrument, account_id, TS).unwrap();

        assert_eq!(report.instrument_id, instrument_id);
        assert_eq!(report.order_side, OrderSide::Buy);
        assert_eq!(report.last_px.as_decimal(), dec!(3162));
        assert_eq!(report.last_qty.as_decimal(), dec!(0.001));
        assert_eq!(report.liquidity_side, expected_liquidity_side);
        assert_eq!(report.commission.as_decimal(), dec!(0.001581));
        // The fixture reports the quote currency, so the commission stays in it.
        assert_eq!(report.commission.currency.code, "USD");
    }

    /// A fee the venue reports in something other than the quote must be booked in that currency.
    ///
    /// An inverse contract charges in the base currency, so assuming the quote would record the
    /// wrong currency against the amount.
    #[rstest]
    fn test_parse_futures_ws_fill_report_honors_the_reported_fee_currency() {
        let json = include_str!("../../../test_data/ws_futures_fills_delta.json");
        let fills_delta: super::super::messages::KrakenFuturesFillsDelta =
            serde_json::from_str(json).unwrap();
        let mut fill = fills_delta.fills[0].clone();
        fill.fee_currency = Some("XXBT".to_string());

        let instrument_id = InstrumentId::new(Symbol::new("PI_XBTUSD"), *KRAKEN_VENUE);
        let usd = Currency::new("USD", 6, 0, "USD", CurrencyType::Fiat);
        let instrument = InstrumentAny::CryptoPerpetual(
            CryptoPerpetual::builder()
                .instrument_id(instrument_id)
                .raw_symbol(Symbol::new("PI_XBTUSD"))
                .base_currency(Currency::BTC())
                .quote_currency(usd)
                .settlement_currency(Currency::BTC())
                .is_inverse(true)
                .price_precision(1)
                .size_precision(3)
                .price_increment(Price::from("0.5"))
                .size_increment(Quantity::from("0.001"))
                .ts_event(TS)
                .ts_init(TS)
                .build()
                .unwrap(),
        );

        let report =
            parse_futures_ws_fill_report(&fill, &instrument, AccountId::from("KRAKEN-001"), TS)
                .unwrap();

        // `XXBT` is Kraken's spelling; the report carries the standard code.
        assert_eq!(report.commission.currency.code, "BTC");
        assert_eq!(report.commission.as_decimal(), dec!(0.001581));
    }
}
