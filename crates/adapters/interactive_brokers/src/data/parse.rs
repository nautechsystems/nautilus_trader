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

//! Parsing utilities for converting Interactive Brokers data to Nautilus types.

use ahash::AHashMap;
use ibapi::{
    contracts::{OptionComputation, OptionRight, tick_types::TickType},
    market_data::realtime::DepthOperation,
};
use nautilus_core::UnixNanos;
use nautilus_model::{
    data::{IndexPriceUpdate, QuoteTick, TradeTick, greeks::OptionGreekValues},
    enums::{AggressorSide, BookAction},
    identifiers::{InstrumentId, TradeId},
    types::{Price, Quantity},
};
use thiserror::Error;

use super::convert::IbPriceConverter;

#[derive(Debug, PartialEq, Error)]
#[error("quantity size={size} cannot be represented with precision={precision}")]
struct QuantityPrecisionError {
    size: f64,
    precision: u8,
}

fn checked_quantity(size: f64, precision: u8) -> anyhow::Result<Quantity> {
    let quantity = Quantity::new_checked(size, precision)
        .map_err(|e| anyhow::anyhow!("invalid quantity size={size}: {e}"))?;
    if !is_representable_size(quantity, size, precision) {
        anyhow::bail!(QuantityPrecisionError { size, precision });
    }

    Ok(quantity)
}

/// Returns whether `quantity`, built from `size` at `precision`, kept `size` without rounding.
///
/// The tolerance grows with the size: `Quantity::as_f64` divides a 128-bit raw by the fixed
/// scalar, so it can be an ulp or two off the size (2.3e-10 for 1975139), which a fixed
/// tolerance rejects.
pub(crate) fn is_representable_size(quantity: Quantity, size: f64, precision: u8) -> bool {
    let tolerance =
        (10_f64.powi(-i32::from(precision)) * 1e-9).max(size.abs() * 4.0 * f64::EPSILON);
    (quantity.as_f64() - size).abs() <= tolerance
}

/// Generates the stable fallback trade ID used when IB omits an execution identifier.
pub(crate) fn generate_ib_trade_id(ts_event: UnixNanos, price: f64, size: f64) -> TradeId {
    let ts_secs = ts_event.as_i64() / 1_000_000_000;
    TradeId::new(format!("{ts_secs}-{price}-{size}"))
}

/// Numbers the trade IDs of equal trades within one second.
///
/// IB sends a trade no identifier, so trades of one second, price, and size get one ID from
/// [`generate_ib_trade_id`]. The first keeps it, and each later one appends `-1`, `-2`, and so
/// on. A trade whose ID has no room for the suffix keeps the shared ID.
#[derive(Debug, Default)]
pub(crate) struct TradeIdOccurrences {
    ts_event: UnixNanos,
    counts: AHashMap<TradeId, u32>,
}

impl TradeIdOccurrences {
    /// Numbers `trade`, the next one of its stream or response in time order.
    pub(crate) fn number(&mut self, trade: &mut TradeTick) {
        if trade.ts_event != self.ts_event {
            self.ts_event = trade.ts_event;
            self.counts.clear();
        }
        let count = self.counts.entry(trade.trade_id).or_insert(0);
        if *count > 0
            && let Ok(trade_id) = TradeId::new_checked(format!("{}-{count}", trade.trade_id))
        {
            trade.trade_id = trade_id;
        }
        *count += 1;
    }
}

/// Parse IB tick price and size data into a `QuoteTick`.
///
/// This builds a quote from individual tick updates. You typically need to accumulate
/// bid/ask prices and sizes from multiple tick updates before creating a `QuoteTick`.
///
/// # Errors
///
/// Returns an error if price or size conversion fails.
#[allow(clippy::too_many_arguments)]
pub fn parse_quote_tick(
    instrument_id: InstrumentId,
    bid_price: Option<f64>,
    ask_price: Option<f64>,
    bid_size: Option<f64>,
    ask_size: Option<f64>,
    prices: IbPriceConverter,
    size_precision: u8,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
) -> anyhow::Result<QuoteTick> {
    let bid = bid_price.map(|p| prices.bid_price(p)).transpose()?;
    let ask = ask_price.map(|p| prices.ask_price(p)).transpose()?;
    let bid_qty = bid_size
        .map(|s| checked_quantity(s, size_precision))
        .transpose()?;
    let ask_qty = ask_size
        .map(|s| checked_quantity(s, size_precision))
        .transpose()?;

    Ok(QuoteTick::new(
        instrument_id,
        bid.unwrap_or_else(|| Price::zero(prices.precision())),
        ask.unwrap_or_else(|| Price::zero(prices.precision())),
        bid_qty.unwrap_or_else(|| Quantity::zero(size_precision)),
        ask_qty.unwrap_or_else(|| Quantity::zero(size_precision)),
        ts_event,
        ts_init,
    ))
}

/// Parse IB trade tick data into a `TradeTick`.
///
/// # Errors
///
/// Returns an error if price or size conversion fails.
#[allow(clippy::too_many_arguments)]
pub fn parse_trade_tick(
    instrument_id: InstrumentId,
    price: f64,
    size: f64,
    prices: IbPriceConverter,
    size_precision: u8,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
    trade_id: Option<TradeId>,
) -> anyhow::Result<TradeTick> {
    let trade_price = prices
        .price(price)
        .map_err(|e| anyhow::anyhow!("invalid trade price={price}: {e}"))?;
    let trade_size = checked_quantity(size, size_precision)?;
    let aggressor_side = AggressorSide::NoAggressor; // IB doesn't provide this directly
    let trade_id = trade_id.unwrap_or_else(|| generate_ib_trade_id(ts_event, price, size));

    TradeTick::new_checked(
        instrument_id,
        trade_price,
        trade_size,
        aggressor_side,
        trade_id,
        ts_event,
        ts_init,
    )
    .map_err(|e| anyhow::anyhow!("invalid trade tick: {e}"))
}

/// Returns whether a tick failed to parse only because its size is finer than the instrument's
/// size precision, which the adapter drops by design.
pub(crate) fn is_expected_tick_drop(e: &anyhow::Error) -> bool {
    e.is::<QuantityPrecisionError>()
}

pub(crate) fn log_tick_parse_error(kind: &str, instrument_id: InstrumentId, e: &anyhow::Error) {
    if is_expected_tick_drop(e) {
        log::debug!("Dropping IB {kind} tick for {instrument_id}: {e}");
    } else {
        log::warn!("Failed to parse IB {kind} tick for {instrument_id}: {e}");
    }
}

// A download can hold many trades the instrument cannot represent, so one line reports them
pub(crate) fn log_skipped_trades(instrument_id: InstrumentId, skipped: usize) {
    if skipped > 0 {
        let ticks = if skipped == 1 { "tick" } else { "ticks" };
        log::warn!(
            "Skipped {skipped} historical trade {ticks} for {instrument_id} with a size the instrument cannot represent"
        );
    }
}

/// Parse IB index price data into an [`IndexPriceUpdate`].
///
/// # Errors
///
/// Returns an error if the price conversion fails.
pub fn parse_index_price(
    instrument_id: InstrumentId,
    price: f64,
    prices: IbPriceConverter,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
) -> anyhow::Result<IndexPriceUpdate> {
    Ok(IndexPriceUpdate::new(
        instrument_id,
        prices.price(price)?,
        ts_event,
        ts_init,
    ))
}

/// The greeks of an IB option computation, or `None` when IB has not computed one of them.
pub(crate) fn computed_greek_values(computation: &OptionComputation) -> Option<OptionGreekValues> {
    Some(OptionGreekValues {
        delta: computation.delta?,
        gamma: computation.gamma?,
        vega: computation.vega?,
        theta: computation.theta?,
        rho: 0.0, // IB does not publish rho in tickOptionComputation
    })
}

/// Parse open interest from an IB tick type when present.
///
/// IB sends an option's open interest on the tick of its `right` and `0` on the other right's
/// tick, so only the tick of `right` is read.
#[must_use]
pub fn parse_option_open_interest(
    tick_type: &TickType,
    value: f64,
    right: Option<OptionRight>,
) -> Option<f64> {
    match (tick_type, right) {
        (TickType::OpenInterest, _)
        | (TickType::OptionCallOpenInterest, Some(OptionRight::Call))
        | (TickType::OptionPutOpenInterest, Some(OptionRight::Put)) => Some(value),
        _ => None,
    }
}

/// Parse IB market depth operation to `BookAction`.
#[must_use]
pub fn parse_market_depth_operation(operation: DepthOperation) -> Option<BookAction> {
    match operation {
        DepthOperation::Insert => Some(BookAction::Add),
        DepthOperation::Update => Some(BookAction::Update),
        DepthOperation::Delete => Some(BookAction::Delete),
        DepthOperation::Unknown(_) => None,
    }
}

// Note: ib_timestamp_to_unix_nanos moved to convert.rs

#[cfg(test)]
mod tests {
    use ibapi::contracts::tick_types::TickType;
    use nautilus_core::UnixNanos;
    use nautilus_model::{
        identifiers::{InstrumentId, Symbol, Venue},
        instruments::Instrument,
    };
    use rstest::rstest;
    use rust_decimal::Decimal;

    use super::*;
    use crate::stubs::currency_pair;

    fn create_test_instrument_id() -> InstrumentId {
        InstrumentId::new(Symbol::from("AAPL"), Venue::from("NASDAQ"))
    }

    #[rstest]
    fn test_parse_quote_tick_with_all_fields() {
        let instrument_id = create_test_instrument_id();
        let result = parse_quote_tick(
            instrument_id,
            Some(150.25),
            Some(150.30),
            Some(100.0),
            Some(200.0),
            IbPriceConverter::new(2),
            0,
            UnixNanos::new(0),
            UnixNanos::new(0),
        );
        assert!(result.is_ok());
        let quote = result.unwrap();
        assert_eq!(quote.bid_price.as_f64(), 150.25);
        assert_eq!(quote.ask_price.as_f64(), 150.30);
        assert_eq!(quote.bid_size.as_f64(), 100.0);
        assert_eq!(quote.ask_size.as_f64(), 200.0);
    }

    #[rstest]
    fn test_parse_quote_tick_with_partial_fields() {
        let instrument_id = create_test_instrument_id();
        let result = parse_quote_tick(
            instrument_id,
            Some(150.25),
            None,
            Some(100.0),
            None,
            IbPriceConverter::new(2),
            0,
            UnixNanos::new(0),
            UnixNanos::new(0),
        );
        assert!(result.is_ok());
        let quote = result.unwrap();
        assert_eq!(quote.bid_price.as_f64(), 150.25);
        assert_eq!(quote.ask_price.as_f64(), 0.0); // Should default to zero
        assert_eq!(quote.bid_size.as_f64(), 100.0);
        assert_eq!(quote.ask_size.as_f64(), 0.0); // Should default to zero
    }

    #[rstest]
    fn test_parse_quote_tick_with_no_fields() {
        let instrument_id = create_test_instrument_id();
        let result = parse_quote_tick(
            instrument_id,
            None,
            None,
            None,
            None,
            IbPriceConverter::new(2),
            0,
            UnixNanos::new(0),
            UnixNanos::new(0),
        );
        assert!(result.is_ok());
        let quote = result.unwrap();
        assert_eq!(quote.bid_price.as_f64(), 0.0);
        assert_eq!(quote.ask_price.as_f64(), 0.0);
    }

    #[rstest]
    fn test_trade_id_occurrences_number_equal_trades_within_a_second() {
        let mut occurrences = TradeIdOccurrences::default();
        let mut number = |second: u64, price: f64, size: f64| {
            let ts_event = UnixNanos::new(second * 1_000_000_000);
            let mut trade = parse_trade_tick(
                create_test_instrument_id(),
                price,
                size,
                IbPriceConverter::new(2),
                8,
                ts_event,
                ts_event,
                None,
            )
            .unwrap();
            occurrences.number(&mut trade);
            trade.trade_id.to_string()
        };

        let ids = [
            number(100, 1543.8, 1.29550673),
            number(100, 1543.8, 1.29550641),
            number(100, 1543.8, 1.29550673),
            number(100, 1543.9, 1.29550673),
            number(100, 1543.8, 1.29550673),
            number(101, 1543.8, 1.29550673),
        ];

        assert_eq!(
            ids,
            [
                "100-1543.8-1.29550673",
                "100-1543.8-1.29550641",
                "100-1543.8-1.29550673-1",
                "100-1543.9-1.29550673",
                "100-1543.8-1.29550673-2",
                "101-1543.8-1.29550673",
            ]
        );
    }

    // A trade ID holds 36 characters, which the base ID of these trades fills
    #[rstest]
    fn test_trade_id_occurrences_keep_an_id_without_room_for_a_suffix() {
        let ts_event = UnixNanos::new(1_795_000_000 * 1_000_000_000);
        let mut trade = parse_trade_tick(
            create_test_instrument_id(),
            12_345.25,
            1_234_567.123_456_78,
            IbPriceConverter::new(2),
            8,
            ts_event,
            ts_event,
            None,
        )
        .unwrap();
        let base = trade.trade_id;
        let mut occurrences = TradeIdOccurrences::default();

        occurrences.number(&mut trade);
        occurrences.number(&mut trade);

        assert_eq!(base.to_string(), "1795000000-12345.25-1234567.12345678");
        assert_eq!(trade.trade_id, base);
    }

    #[rstest]
    fn test_parse_trade_tick_with_trade_id() {
        let instrument_id = create_test_instrument_id();
        let trade_id = TradeId::from("TRADE-001");
        let result = parse_trade_tick(
            instrument_id,
            150.25,
            100.0,
            IbPriceConverter::new(2),
            0,
            UnixNanos::new(0),
            UnixNanos::new(0),
            Some(trade_id),
        );
        assert!(result.is_ok());
        let trade = result.unwrap();
        assert_eq!(trade.price.as_f64(), 150.25);
        assert_eq!(trade.size.as_f64(), 100.0);
        assert_eq!(trade.trade_id, trade_id);
    }

    #[rstest]
    fn test_parse_trade_tick_without_trade_id() {
        let instrument_id = create_test_instrument_id();
        let result = parse_trade_tick(
            instrument_id,
            150.25,
            100.0,
            IbPriceConverter::new(2),
            0,
            UnixNanos::new(1000),
            UnixNanos::new(1000),
            None,
        );
        assert!(result.is_ok());
        let trade = result.unwrap();
        assert_eq!(trade.price.as_f64(), 150.25);
        assert_eq!(trade.size.as_f64(), 100.0);
        // Trade ID should be auto-generated
        assert!(!trade.trade_id.to_string().is_empty());
    }

    #[rstest]
    fn test_parse_trade_tick_rejects_unrepresentable_size() {
        let instrument_id = create_test_instrument_id();
        let result = parse_trade_tick(
            instrument_id,
            150.25,
            0.5,
            IbPriceConverter::new(2),
            0,
            UnixNanos::new(1000),
            UnixNanos::new(1000),
            None,
        );

        let e = result.unwrap_err();
        assert_eq!(
            e.downcast_ref::<QuantityPrecisionError>(),
            Some(&QuantityPrecisionError {
                size: 0.5,
                precision: 0
            })
        );
    }

    #[rstest]
    #[case(0.63462, 0)]
    #[case(1.025, 2)]
    #[case(1_975_139.005, 2)]
    fn test_quantity_precision_error_preserves_size(#[case] size: f64, #[case] precision: u8) {
        let e = checked_quantity(size, precision).unwrap_err();
        assert_eq!(
            e.downcast_ref::<QuantityPrecisionError>(),
            Some(&QuantityPrecisionError { size, precision })
        );
    }

    #[rstest]
    #[case(1_975_139.0, 2)]
    #[case(1_975_139.25, 2)]
    #[case(123_456_789.0, 0)]
    fn test_checked_quantity_accepts_large_sizes(#[case] size: f64, #[case] precision: u8) {
        let quantity = checked_quantity(size, precision).unwrap();

        assert_eq!(quantity, Quantity::new(size, precision));
    }

    #[rstest]
    #[case(-1.0)]
    #[case(f64::NAN)]
    #[case(f64::INFINITY)]
    fn test_invalid_quantities_are_not_expected_precision_drops(#[case] size: f64) {
        let e = checked_quantity(size, 0).unwrap_err();
        assert!(!e.is::<QuantityPrecisionError>());
    }

    #[rstest]
    fn test_precision_drop_is_an_expected_tick_drop() {
        let e = checked_quantity(0.5, 0).unwrap_err();

        assert!(is_expected_tick_drop(&e));
    }

    #[rstest]
    #[case(-1.0)]
    #[case(f64::NAN)]
    fn test_invalid_quantity_is_not_an_expected_tick_drop(#[case] size: f64) {
        let e = checked_quantity(size, 0).unwrap_err();

        assert!(!is_expected_tick_drop(&e));
    }

    #[rstest]
    fn test_parse_trade_tick_rejects_zero_size() {
        let result = parse_trade_tick(
            create_test_instrument_id(),
            150.25,
            0.0,
            IbPriceConverter::new(2),
            0,
            UnixNanos::new(1000),
            UnixNanos::new(1000),
            None,
        );

        assert_eq!(
            result.unwrap_err().to_string(),
            "invalid trade tick: invalid `Quantity` for 'size' not positive, was 0",
        );
    }

    #[rstest]
    fn test_parse_quote_tick_rejects_unrepresentable_size() {
        let instrument_id = create_test_instrument_id();
        let result = parse_quote_tick(
            instrument_id,
            Some(150.25),
            Some(150.30),
            Some(0.5),
            Some(200.0),
            IbPriceConverter::new(2),
            0,
            UnixNanos::new(0),
            UnixNanos::new(0),
        );

        assert!(result.is_err());
    }

    #[rstest]
    fn test_parse_index_price_with_price_magnifier() {
        let instrument_id = create_test_instrument_id();
        let result = parse_index_price(
            instrument_id,
            452_525.0,
            IbPriceConverter::new(2).with_price_magnifier(100),
            UnixNanos::new(0),
            UnixNanos::new(0),
        );
        assert!(result.is_ok());
        let index_price = result.unwrap();
        assert_eq!(index_price.value.as_f64(), 4525.25);
    }

    #[rstest]
    fn test_parse_index_price_without_price_magnifier() {
        let instrument_id = create_test_instrument_id();
        let result = parse_index_price(
            instrument_id,
            4525.25,
            IbPriceConverter::new(2),
            UnixNanos::new(0),
            UnixNanos::new(0),
        );
        assert!(result.is_ok());
        let index_price = result.unwrap();
        assert_eq!(index_price.value.as_f64(), 4525.25);
    }

    #[rstest]
    #[case(DepthOperation::Insert, Some(BookAction::Add))]
    #[case(DepthOperation::Update, Some(BookAction::Update))]
    #[case(DepthOperation::Delete, Some(BookAction::Delete))]
    #[case(DepthOperation::Unknown(99), None)]
    fn test_parse_market_depth_operation(
        #[case] operation: DepthOperation,
        #[case] expected: Option<BookAction>,
    ) {
        assert_eq!(parse_market_depth_operation(operation), expected);
    }

    #[rstest]
    fn test_parse_quote_tick_precision() {
        let instrument_id = create_test_instrument_id();
        let result = parse_quote_tick(
            instrument_id,
            Some(150.255),
            Some(150.305),
            Some(100.0),
            Some(200.0),
            IbPriceConverter::new(2), // Price precision: 2 decimal places
            0,                        // Size precision: 0 decimal places
            UnixNanos::new(0),
            UnixNanos::new(0),
        );
        assert!(result.is_ok());
        let quote = result.unwrap();
        // Prices should be rounded to 2 decimal places
        assert_eq!(quote.bid_price.as_f64(), 150.26); // Rounded up
        assert_eq!(quote.ask_price.as_f64(), 150.31); // Rounded up
    }

    #[rstest]
    #[case::call_tick_of_call(
        TickType::OptionCallOpenInterest,
        Some(OptionRight::Call),
        Some(1234.0)
    )]
    #[case::put_tick_of_call(TickType::OptionPutOpenInterest, Some(OptionRight::Call), None)]
    #[case::put_tick_of_put(TickType::OptionPutOpenInterest, Some(OptionRight::Put), Some(1234.0))]
    #[case::call_tick_of_put(TickType::OptionCallOpenInterest, Some(OptionRight::Put), None)]
    #[case::call_tick_without_right(TickType::OptionCallOpenInterest, None, None)]
    #[case::open_interest(TickType::OpenInterest, None, Some(1234.0))]
    #[case::other_tick(TickType::Bid, Some(OptionRight::Call), None)]
    fn test_parse_option_open_interest_reads_the_tick_of_the_right(
        #[case] tick_type: TickType,
        #[case] right: Option<OptionRight>,
        #[case] expected: Option<f64>,
    ) {
        assert_eq!(
            parse_option_open_interest(&tick_type, 1234.0, right),
            expected
        );
        assert_eq!(
            parse_option_open_interest(&tick_type, 0.0, right),
            expected.map(|_| 0.0)
        );
    }

    #[rstest]
    fn test_parse_quote_tick_rounds_fx_prices_to_increment() {
        let instrument = currency_pair("EUR", "USD", 5, "0.00005");

        let quote = parse_quote_tick(
            instrument.id(),
            Some(1.12097),
            Some(1.12098),
            Some(1_000_000.0),
            Some(2_000_000.0),
            IbPriceConverter::for_instrument(&instrument, 1),
            0,
            UnixNanos::new(0),
            UnixNanos::new(0),
        )
        .unwrap();

        assert_eq!(quote.bid_price, Price::from("1.12095"));
        assert_eq!(quote.ask_price, Price::from("1.12100"));
    }

    #[rstest]
    #[case(1.12098, 1.12099, "1.12095", "1.12100")]
    #[case(1.12097, 1.12097, "1.12095", "1.12100")]
    #[case(1.12100, 1.12105, "1.12100", "1.12105")]
    fn test_parse_quote_tick_rounds_fx_bid_down_and_ask_up(
        #[case] ib_bid: f64,
        #[case] ib_ask: f64,
        #[case] bid: &str,
        #[case] ask: &str,
    ) {
        let instrument = currency_pair("EUR", "USD", 5, "0.00005");

        let quote = parse_quote_tick(
            instrument.id(),
            Some(ib_bid),
            Some(ib_ask),
            Some(1_000_000.0),
            Some(2_000_000.0),
            IbPriceConverter::for_instrument(&instrument, 1),
            0,
            UnixNanos::new(0),
            UnixNanos::new(0),
        )
        .unwrap();

        assert_eq!(quote.bid_price, Price::from(bid));
        assert_eq!(quote.ask_price, Price::from(ask));
    }

    #[rstest]
    fn test_parse_quote_tick_never_locks_or_crosses_fx_quote_across_sub_pip_offsets() {
        let instrument = currency_pair("EUR", "USD", 5, "0.00005");
        let increment = Price::from("0.00005").as_decimal();
        let to_ib = |units: i64| -> f64 {
            format!("{}.{:05}", units / 100_000, units % 100_000)
                .parse()
                .unwrap()
        };

        // Every bid below every ask over 40 steps of 0.00001, two pips
        for bid_units in 112_000_i64..=112_040 {
            for ask_units in (bid_units + 1)..=112_041 {
                let quote = parse_quote_tick(
                    instrument.id(),
                    Some(to_ib(bid_units)),
                    Some(to_ib(ask_units)),
                    Some(1.0),
                    Some(1.0),
                    IbPriceConverter::for_instrument(&instrument, 1),
                    0,
                    UnixNanos::new(0),
                    UnixNanos::new(0),
                )
                .unwrap();

                let (bid, ask) = (quote.bid_price.as_decimal(), quote.ask_price.as_decimal());
                let (ib_bid, ib_ask) = (Decimal::new(bid_units, 5), Decimal::new(ask_units, 5));
                let case = format!("bid={ib_bid} ask={ib_ask} published {bid}/{ask}");

                assert!((bid % increment).is_zero(), "bid off grid: {case}");
                assert!((ask % increment).is_zero(), "ask off grid: {case}");
                assert!(bid <= ib_bid && ib_bid - bid < increment, "{case}");
                assert!(ask >= ib_ask && ask - ib_ask < increment, "{case}");
                assert!(bid < ask, "locked or crossed: {case}");
            }
        }
    }

    #[rstest]
    fn test_parse_quote_tick_leaves_equity_quote_prices_unrounded() {
        let quote = parse_quote_tick(
            create_test_instrument_id(),
            Some(150.25),
            Some(150.31),
            Some(100.0),
            Some(200.0),
            IbPriceConverter::new(2),
            0,
            UnixNanos::new(0),
            UnixNanos::new(0),
        )
        .unwrap();

        assert_eq!(quote.bid_price, Price::from("150.25"));
        assert_eq!(quote.ask_price, Price::from("150.31"));
    }

    #[rstest]
    fn test_parse_quote_tick_divides_magnified_prices() {
        let quote = parse_quote_tick(
            create_test_instrument_id(),
            Some(425.25),
            Some(425.5),
            Some(10.0),
            Some(20.0),
            IbPriceConverter::new(4).with_price_magnifier(100),
            0,
            UnixNanos::new(0),
            UnixNanos::new(0),
        )
        .unwrap();

        assert_eq!(quote.bid_price, Price::from("4.2525"));
        assert_eq!(quote.ask_price, Price::from("4.2550"));
    }

    #[rstest]
    fn test_parse_trade_tick_divides_magnified_price() {
        let trade = parse_trade_tick(
            create_test_instrument_id(),
            425.25,
            3.0,
            IbPriceConverter::new(4).with_price_magnifier(100),
            0,
            UnixNanos::new(0),
            UnixNanos::new(0),
            Some(TradeId::from("TRADE-001")),
        )
        .unwrap();

        assert_eq!(trade.price, Price::from("4.2525"));
    }
}
