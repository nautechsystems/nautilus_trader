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

use nautilus_core::UnixNanos;
use nautilus_data::aggregation::{
    BarAggregator, RenkoBarAggregator, TickBarAggregator, TickImbalanceBarAggregator,
    TickRunsBarAggregator, ValueBarAggregator, ValueImbalanceBarAggregator, ValueRunsBarAggregator,
    VolumeBarAggregator, VolumeImbalanceBarAggregator, VolumeRunsBarAggregator,
};
use nautilus_model::{
    data::{Bar, BarSpecification, BarType, QuoteTick, TradeTick},
    enums::{AggregationSource, AggressorSide, BarAggregation, PriceType},
    identifiers::InstrumentId,
    instruments::{Equity, Instrument, InstrumentAny, stubs::equity_aapl},
    types::{Price, Quantity},
};
#[cfg(feature = "defi")]
use nautilus_model::{
    identifiers::TradeId,
    types::{fixed::FIXED_SCALAR, quantity::QuantityRaw},
};
use rstest::rstest;
use rust_decimal::Decimal;

use super::fixtures::recording_handler;

#[rstest]
#[case(BarAggregation::Tick, 1)]
#[case(BarAggregation::TickImbalance, 1)]
#[case(BarAggregation::TickRuns, 1)]
#[case(BarAggregation::Volume, 1)]
#[case(BarAggregation::VolumeImbalance, 1)]
#[case(BarAggregation::VolumeRuns, 1)]
#[case(BarAggregation::Value, 100)]
#[case(BarAggregation::ValueImbalance, 100)]
#[case(BarAggregation::ValueRuns, 100)]
fn test_trade_aggregators_use_historical_handler(
    equity_aapl: Equity,
    #[case] aggregation: BarAggregation,
    #[case] step: usize,
) {
    let bar_spec = BarSpecification::new(step, aggregation, PriceType::Last);
    let bar_type = BarType::new(equity_aapl.id(), bar_spec, AggregationSource::Internal);
    let (live, live_record) = recording_handler();
    let (historical, record) = recording_handler();
    let mut aggregator = trade_aggregator(
        bar_type,
        equity_aapl.price_precision(),
        equity_aapl.size_precision(),
        live_record,
    );
    let price = Price::from("100.00");
    let size = Quantity::from(1);
    let ts = UnixNanos::from(1_000);

    let trade = TradeTick {
        instrument_id: equity_aapl.id(),
        price,
        size,
        aggressor_side: AggressorSide::Buy,
        ts_event: ts,
        ts_init: ts,
        ..TradeTick::default()
    };

    aggregator.set_historical_mode(true, Box::new(record));
    aggregator.handle_trade(trade);

    assert!(live.lock().is_empty());
    assert_eq!(
        *historical.lock(),
        [Bar::new(bar_type, price, price, price, price, size, ts, ts)]
    );
}

#[rstest]
#[case(BarAggregation::TickImbalance)]
#[case(BarAggregation::TickRuns)]
#[case(BarAggregation::VolumeRuns)]
#[case(BarAggregation::ValueImbalance)]
#[case(BarAggregation::ValueRuns)]
fn test_stateful_trade_aggregators_ignore_out_of_order_trade(
    equity_aapl: Equity,
    #[case] aggregation: BarAggregation,
) {
    let instrument = InstrumentAny::Equity(equity_aapl);

    let (step, price) = match aggregation {
        BarAggregation::ValueImbalance | BarAggregation::ValueRuns => (100, Price::from("50.00")),
        _ => (2, Price::from("100.00")),
    };

    let bar_type = BarType::new(
        instrument.id(),
        BarSpecification::new(step, aggregation, PriceType::Last),
        AggregationSource::Internal,
    );

    let (handler, record) = recording_handler();
    let mut aggregator = trade_aggregator(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        record,
    );

    let first = TradeTick {
        instrument_id: instrument.id(),
        price,
        size: Quantity::from(1),
        aggressor_side: AggressorSide::Buy,
        ts_event: UnixNanos::from(1_000),
        ts_init: UnixNanos::from(1_000),
        ..TradeTick::default()
    };

    let stale = TradeTick {
        price: Price::from("999.00"),
        ts_event: UnixNanos::from(500),
        ts_init: UnixNanos::from(500),
        ..first
    };

    let second = TradeTick {
        ts_event: UnixNanos::from(2_000),
        ts_init: UnixNanos::from(2_000),
        ..first
    };

    aggregator.handle_trade(first);
    aggregator.handle_trade(stale);
    aggregator.handle_trade(second);

    let bars = handler.lock();
    assert_eq!(bars.len(), 1);
    assert_eq!(bars[0].open, price);
    assert_eq!(bars[0].high, price);
    assert_eq!(bars[0].low, price);
    assert_eq!(bars[0].close, price);
    assert_eq!(bars[0].volume, Quantity::from(2));
    assert_eq!(bars[0].ts_event, UnixNanos::from(2_000));
    assert_eq!(bars[0].ts_init, UnixNanos::from(2_000));
}

#[rstest]
#[case(BarAggregation::Tick)]
#[case(BarAggregation::TickImbalance)]
#[case(BarAggregation::TickRuns)]
#[case(BarAggregation::Volume)]
#[case(BarAggregation::VolumeImbalance)]
#[case(BarAggregation::VolumeRuns)]
#[case(BarAggregation::Value)]
#[case(BarAggregation::ValueImbalance)]
#[case(BarAggregation::ValueRuns)]
#[case(BarAggregation::Renko)]
fn test_aggregators_standardize_composite_bar_type(
    equity_aapl: Equity,
    #[case] aggregation: BarAggregation,
) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_type = BarType::new_composite(
        instrument.id(),
        BarSpecification::new(10, aggregation, PriceType::Last),
        AggregationSource::Internal,
        1,
        BarAggregation::Minute,
        AggregationSource::External,
    );

    let aggregator: Box<dyn BarAggregator> = if aggregation == BarAggregation::Renko {
        Box::new(RenkoBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            Price::from("0.01"),
            |_| {},
        ))
    } else {
        trade_aggregator(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            |_| {},
        )
    };

    assert!(aggregator.bar_type().is_standard());
    assert_eq!(aggregator.bar_type(), bar_type.standard());
}

#[rstest]
fn test_composite_tick_bar_aggregator_emits_standard_bar_type(equity_aapl: Equity) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_type = BarType::new_composite(
        instrument.id(),
        BarSpecification::new(1, BarAggregation::Tick, PriceType::Last),
        AggregationSource::Internal,
        1,
        BarAggregation::Minute,
        AggregationSource::External,
    );
    let (handler, record) = recording_handler();

    let mut aggregator = TickBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        record,
    );

    let input_bar = Bar::new(
        bar_type.composite(),
        Price::from("100.00"),
        Price::from("101.00"),
        Price::from("99.00"),
        Price::from("100.50"),
        Quantity::from(10),
        UnixNanos::from(1_000),
        UnixNanos::from(1_000),
    );

    aggregator.handle_bar(input_bar);

    let handler_guard = handler.lock();
    assert_eq!(handler_guard.len(), 1);
    assert_eq!(handler_guard[0].bar_type, bar_type.standard());
}

#[cfg(feature = "defi")]
#[rstest]
#[case(BarAggregation::Tick)]
#[case(BarAggregation::TickImbalance)]
#[case(BarAggregation::TickRuns)]
fn test_bar_aggregator_rejects_incompatible_trade_size_before_accumulating(
    equity_aapl: Equity,
    #[case] aggregation: BarAggregation,
    #[values((16, 18), (17, 18), (18, 17))] precisions: (u8, u8),
) {
    let id = equity_aapl.id();

    let bar_type = BarType::new(
        id,
        BarSpecification::new(2, aggregation, PriceType::Last),
        AggregationSource::Internal,
    );

    let (handler, record) = recording_handler();
    let (size_precision, rejected_precision) = precisions;

    let mut aggregator = trade_aggregator(bar_type, 2, size_precision, record);

    let size = Quantity::from_decimal_dp(Decimal::ONE, size_precision).unwrap();
    let rejected = Quantity::from_decimal_dp(Decimal::ONE, rejected_precision).unwrap();
    let first = Price::from("100.00");
    let last = Price::from("103.00");

    for (ts, price, size, side) in [
        (1_u64, first, size, AggressorSide::Buy),
        (2, Price::from("200.00"), rejected, AggressorSide::Sell),
        (3, last, size, AggressorSide::Buy),
    ] {
        aggregator.handle_trade(TradeTick::new(
            id,
            price,
            size,
            side,
            TradeId::new("VOLUME"),
            ts.into(),
            ts.into(),
        ));
    }

    assert_eq!(
        *handler.lock(),
        [Bar::new(
            bar_type,
            first,
            last,
            first,
            last,
            size + size,
            3.into(),
            3.into()
        )]
    );
}

#[cfg(feature = "defi")]
#[rstest]
#[case(BarAggregation::Tick, 2)]
#[case(BarAggregation::Renko, 1)]
fn test_bar_aggregator_rejects_incompatible_trade_price_before_accumulating(
    equity_aapl: Equity,
    #[case] aggregation: BarAggregation,
    #[case] step: usize,
    #[values((16, 18), (17, 18), (18, 17))] precisions: (u8, u8),
) {
    let id = equity_aapl.id();

    let bar_type = BarType::new(
        id,
        BarSpecification::new(step, aggregation, PriceType::Last),
        AggregationSource::Internal,
    );

    let (handler, record) = recording_handler();
    let (precision, rejected_precision) = precisions;
    let first = Price::from_decimal_dp(Decimal::ONE, precision).unwrap();
    let last = Price::from_decimal_dp(Decimal::TWO, precision).unwrap();
    let rejected = Price::from_decimal_dp(10.into(), rejected_precision).unwrap();

    let mut aggregator: Box<dyn BarAggregator> = match aggregation {
        BarAggregation::Tick => Box::new(TickBarAggregator::new(bar_type, precision, 0, record)),
        BarAggregation::Renko => Box::new(RenkoBarAggregator::new(
            bar_type, precision, 0, first, record,
        )),
        _ => unreachable!(),
    };

    for (ts, price, size) in [(1_u64, first, 1), (2, rejected, 9), (3, last, 2)] {
        aggregator.handle_trade(TradeTick::new(
            id,
            price,
            Quantity::from(size),
            AggressorSide::Buy,
            TradeId::new("PRICE"),
            ts.into(),
            ts.into(),
        ));
    }

    let bars = handler.lock();
    assert_eq!(
        *bars,
        [Bar::new(
            bar_type,
            first,
            last,
            first,
            last,
            Quantity::from(3),
            3.into(),
            3.into()
        )]
    );
    let bar = &bars[0];
    assert_eq!(
        [
            bar.open.precision,
            bar.high.precision,
            bar.low.precision,
            bar.close.precision
        ],
        [precision; 4]
    );
}

#[cfg(feature = "defi")]
#[rstest]
#[case(BarAggregation::Volume)]
#[case(BarAggregation::VolumeImbalance)]
#[case(BarAggregation::VolumeRuns)]
fn test_volume_aggregators_preserve_legacy_native_raw_threshold(
    #[case] aggregation: BarAggregation,
    equity_aapl: Equity,
) {
    let bar_type = BarType::new(
        equity_aapl.id(),
        BarSpecification::new(1, aggregation, PriceType::Last),
        AggregationSource::Internal,
    );

    let (handler, record) = recording_handler();

    let mut aggregator = trade_aggregator(bar_type, 2, 18, record);

    // Preserve the legacy threshold: 0.01 native units for a step of one
    let size = Quantity::from_raw(FIXED_SCALAR as QuantityRaw, 18);
    aggregator.handle_trade(TradeTick {
        price: Price::from("1.00"),
        size,
        aggressor_side: AggressorSide::Buy,
        ..TradeTick::default()
    });

    let bars = handler.lock();
    assert_eq!(bars.len(), 1);
    assert_eq!(bars[0].volume, size);
    assert_eq!(bars[0].volume.precision, 18);
}

#[rstest]
#[case(PriceType::Bid, Price::from("100.00"), Quantity::from(10))]
#[case(PriceType::Ask, Price::from("102.00"), Quantity::from(14))]
#[case(PriceType::Mid, Price::from("101.000"), Quantity::from("12.0"))]
fn test_bar_aggregator_handle_quote_selects_price_and_size(
    equity_aapl: Equity,
    #[case] price_type: PriceType,
    #[case] expected_price: Price,
    #[case] expected_size: Quantity,
) {
    let instrument = InstrumentAny::Equity(equity_aapl);

    let bar_type = BarType::new(
        instrument.id(),
        BarSpecification::new(1, BarAggregation::Tick, price_type),
        AggregationSource::Internal,
    );

    let (handler, record) = recording_handler();

    let mut aggregator = TickBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        record,
    );

    let ts_init = UnixNanos::from(2_000);

    let quote = QuoteTick::new(
        instrument.id(),
        Price::from("100.00"),
        Price::from("102.00"),
        Quantity::from(10),
        Quantity::from(14),
        UnixNanos::from(1_000),
        ts_init,
    );

    aggregator.handle_quote(quote);

    let bars = handler.lock();
    assert_eq!(bars.len(), 1);
    assert_eq!(bars[0].open, expected_price);
    assert_eq!(bars[0].high, expected_price);
    assert_eq!(bars[0].low, expected_price);
    assert_eq!(bars[0].close, expected_price);
    assert_eq!(bars[0].volume, expected_size);
    assert_eq!(bars[0].ts_event, ts_init);
    assert_eq!(bars[0].ts_init, ts_init);
}

#[rstest]
fn test_forming_tick_bar_handles_mixed_price_precision(equity_aapl: Equity) {
    let bar_spec = BarSpecification::new(3, BarAggregation::Tick, PriceType::Last);
    let bar_type = BarType::new(equity_aapl.id(), bar_spec, AggregationSource::Internal);
    let (handler, record) = recording_handler();

    let mut aggregator = TickBarAggregator::new(
        bar_type,
        equity_aapl.price_precision(),
        equity_aapl.size_precision(),
        record,
    );

    let open = Price::from("100.00");
    let close = Price::from("101.00");

    aggregator.update(open, Quantity::from(2), 10.into());
    aggregator.update(Price::from("100.0"), Quantity::from(3), 20.into());
    let forming = aggregator.bar_forming().unwrap();
    aggregator.update(close, Quantity::from(7), 30.into());

    assert_eq!(
        forming,
        Bar::new(
            bar_type,
            open,
            open,
            open,
            open,
            Quantity::from(5),
            20.into(),
            20.into()
        )
    );
    assert_eq!(forming.close.precision, open.precision);
    assert_eq!(
        handler.lock().as_slice(),
        [Bar::new(
            bar_type,
            open,
            close,
            open,
            close,
            Quantity::from(12),
            30.into(),
            30.into()
        )]
    );
}

#[rstest]
fn test_tick_bar_aggregator_emits_only_at_step(equity_aapl: Equity) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_spec = BarSpecification::new(3, BarAggregation::Tick, PriceType::Last);
    let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
    let (handler, record) = recording_handler();

    let mut aggregator = TickBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        record,
    );

    let trade = TradeTick {
        instrument_id: instrument.id(),
        ..TradeTick::default()
    };

    aggregator.handle_trade(trade);
    assert!(handler.lock().is_empty());
    aggregator.handle_trade(trade);
    assert!(handler.lock().is_empty());
    aggregator.handle_trade(trade);

    assert_eq!(
        *handler.lock(),
        [Bar::new(
            bar_type,
            trade.price,
            trade.price,
            trade.price,
            trade.price,
            Quantity::from(300_000),
            trade.ts_event,
            trade.ts_init,
        )]
    );
}

#[rstest]
fn test_tick_bar_aggregator_aggregates_to_step_size(equity_aapl: Equity) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_spec = BarSpecification::new(3, BarAggregation::Tick, PriceType::Last);
    let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
    let (handler, record) = recording_handler();

    let mut aggregator = TickBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        record,
    );

    aggregator.update(
        Price::from("1.00001"),
        Quantity::from(1),
        UnixNanos::default(),
    );
    aggregator.update(
        Price::from("1.00002"),
        Quantity::from(1),
        UnixNanos::from(1000),
    );
    aggregator.update(
        Price::from("1.00003"),
        Quantity::from(1),
        UnixNanos::from(2000),
    );

    let handler_guard = handler.lock();
    assert_eq!(handler_guard.len(), 1);

    let bar = handler_guard.first().unwrap();
    assert_eq!(bar.open, Price::from("1.00001"));
    assert_eq!(bar.high, Price::from("1.00003"));
    assert_eq!(bar.low, Price::from("1.00001"));
    assert_eq!(bar.close, Price::from("1.00003"));
    assert_eq!(bar.volume, Quantity::from(3));
}

#[rstest]
fn test_tick_bar_aggregator_resets_after_bar_created(equity_aapl: Equity) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_spec = BarSpecification::new(2, BarAggregation::Tick, PriceType::Last);
    let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
    let (handler, record) = recording_handler();

    let mut aggregator = TickBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        record,
    );

    aggregator.update(
        Price::from("1.00001"),
        Quantity::from(1),
        UnixNanos::default(),
    );
    aggregator.update(
        Price::from("1.00002"),
        Quantity::from(1),
        UnixNanos::from(1000),
    );
    aggregator.update(
        Price::from("1.00003"),
        Quantity::from(1),
        UnixNanos::from(2000),
    );
    aggregator.update(
        Price::from("1.00004"),
        Quantity::from(1),
        UnixNanos::from(3000),
    );

    let handler_guard = handler.lock();
    assert_eq!(handler_guard.len(), 2);

    let bar1 = &handler_guard[0];
    assert_eq!(bar1.open, Price::from("1.00001"));
    assert_eq!(bar1.close, Price::from("1.00002"));
    assert_eq!(bar1.volume, Quantity::from(2));

    let bar2 = &handler_guard[1];
    assert_eq!(bar2.open, Price::from("1.00003"));
    assert_eq!(bar2.close, Price::from("1.00004"));
    assert_eq!(bar2.volume, Quantity::from(2));
}

#[rstest]
fn test_tick_imbalance_bar_aggregator_emits_at_threshold(equity_aapl: Equity) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_spec = BarSpecification::new(2, BarAggregation::TickImbalance, PriceType::Last);
    let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
    let (handler, record) = recording_handler();

    let mut aggregator = TickImbalanceBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        record,
    );

    let trade = TradeTick::default();
    aggregator.handle_trade(trade);
    aggregator.handle_trade(trade);

    let handler_guard = handler.lock();
    assert_eq!(handler_guard.len(), 1);
    let bar = handler_guard.first().unwrap();
    assert_eq!(bar.volume, Quantity::from(200_000));
}

#[rstest]
fn test_tick_imbalance_bar_aggregator_handles_seller_direction(equity_aapl: Equity) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_spec = BarSpecification::new(1, BarAggregation::TickImbalance, PriceType::Last);
    let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
    let (handler, record) = recording_handler();

    let mut aggregator = TickImbalanceBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        record,
    );

    let sell = TradeTick {
        aggressor_side: AggressorSide::Sell,
        ..TradeTick::default()
    };

    aggregator.handle_trade(sell);

    let handler_guard = handler.lock();
    assert_eq!(handler_guard.len(), 1);
}

#[rstest]
fn test_tick_imbalance_bar_aggregator_mixed_trades_cancel_out(equity_aapl: Equity) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_spec = BarSpecification::new(3, BarAggregation::TickImbalance, PriceType::Last);
    let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
    let (handler, record) = recording_handler();

    let mut aggregator = TickImbalanceBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        record,
    );

    let buy = TradeTick {
        aggressor_side: AggressorSide::Buy,
        ..TradeTick::default()
    };

    let sell = TradeTick {
        aggressor_side: AggressorSide::Sell,
        ..TradeTick::default()
    };

    aggregator.handle_trade(buy);
    aggregator.handle_trade(sell);
    aggregator.handle_trade(buy);

    assert!(handler.lock().is_empty());
    aggregator.handle_trade(buy);
    assert!(handler.lock().is_empty());
    aggregator.handle_trade(buy);

    let bars = handler.lock();
    assert_eq!(bars.len(), 1);
    assert_eq!(bars[0].volume, Quantity::from(500_000));
}

#[rstest]
fn test_tick_imbalance_bar_aggregator_no_aggressor_does_not_affect_imbalance(equity_aapl: Equity) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_spec = BarSpecification::new(2, BarAggregation::TickImbalance, PriceType::Last);
    let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
    let (handler, record) = recording_handler();

    let mut aggregator = TickImbalanceBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        record,
    );

    let buy = TradeTick {
        aggressor_side: AggressorSide::Buy,
        ..TradeTick::default()
    };

    let no_aggressor = TradeTick {
        aggressor_side: AggressorSide::NoAggressor,
        ..TradeTick::default()
    };

    aggregator.handle_trade(buy);
    aggregator.handle_trade(no_aggressor);
    assert!(handler.lock().is_empty());
    aggregator.handle_trade(buy);

    let bars = handler.lock();
    assert_eq!(bars.len(), 1);
    assert_eq!(bars[0].volume, Quantity::from(300_000));
    assert_eq!(aggregator.bar_forming(), None);
}

#[rstest]
fn test_tick_runs_bar_aggregator_resets_on_side_change(equity_aapl: Equity) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_spec = BarSpecification::new(2, BarAggregation::TickRuns, PriceType::Last);
    let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
    let (handler, record) = recording_handler();

    let mut aggregator = TickRunsBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        record,
    );

    let buy = TradeTick {
        instrument_id: instrument.id(),
        price: Price::from("100.00"),
        size: Quantity::from(1),
        ts_event: UnixNanos::from(1_000),
        ts_init: UnixNanos::from(1_000),
        ..TradeTick::default()
    };

    let sell_one = TradeTick {
        price: Price::from("200.00"),
        size: Quantity::from(2),
        aggressor_side: AggressorSide::Sell,
        ts_event: UnixNanos::from(2_000),
        ts_init: UnixNanos::from(2_000),
        ..buy
    };

    let sell_two = TradeTick {
        price: Price::from("201.00"),
        size: Quantity::from(3),
        ts_event: UnixNanos::from(3_000),
        ts_init: UnixNanos::from(3_000),
        ..sell_one
    };

    aggregator.handle_trade(buy);
    aggregator.handle_trade(sell_one);
    aggregator.handle_trade(sell_two);

    let handler_guard = handler.lock();
    assert_eq!(handler_guard.len(), 1);
    assert_eq!(handler_guard[0].open, Price::from("200.00"));
    assert_eq!(handler_guard[0].high, Price::from("201.00"));
    assert_eq!(handler_guard[0].low, Price::from("200.00"));
    assert_eq!(handler_guard[0].close, Price::from("201.00"));
    assert_eq!(handler_guard[0].volume, Quantity::from(5));
    assert_eq!(handler_guard[0].ts_event, UnixNanos::from(3_000));
    assert_eq!(handler_guard[0].ts_init, UnixNanos::from(3_000));
}

#[rstest]
fn test_tick_runs_bar_aggregator_volume_conservation(equity_aapl: Equity) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_spec = BarSpecification::new(2, BarAggregation::TickRuns, PriceType::Last);
    let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
    let (handler, record) = recording_handler();

    let mut aggregator = TickRunsBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        record,
    );

    let buy = TradeTick {
        size: Quantity::from(1),
        ..TradeTick::default()
    };

    let sell = TradeTick {
        aggressor_side: AggressorSide::Sell,
        size: Quantity::from(1),
        ..buy
    };

    aggregator.handle_trade(buy);
    aggregator.handle_trade(buy);
    aggregator.handle_trade(sell);
    aggregator.handle_trade(sell);

    let handler_guard = handler.lock();
    assert_eq!(handler_guard.len(), 2);
    assert_eq!(handler_guard[0].volume, Quantity::from(2));
    assert_eq!(handler_guard[1].volume, Quantity::from(2));
}

#[rstest]
fn test_tick_runs_bar_aggregator_handles_no_aggressor_trades(equity_aapl: Equity) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_spec = BarSpecification::new(2, BarAggregation::TickRuns, PriceType::Last);
    let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
    let (handler, record) = recording_handler();

    let mut aggregator = TickRunsBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        record,
    );

    let buy = TradeTick::default();

    let no_aggressor = TradeTick {
        aggressor_side: AggressorSide::NoAggressor,
        ..buy
    };

    aggregator.handle_trade(buy);
    aggregator.handle_trade(no_aggressor); // Should not affect run count
    aggregator.handle_trade(no_aggressor); // Should not affect run count
    assert!(handler.lock().is_empty());
    aggregator.handle_trade(buy); // Continue run to threshold

    let bars = handler.lock();
    assert_eq!(bars.len(), 1);
    assert_eq!(bars[0].volume, Quantity::from(400_000));
    assert_eq!(aggregator.bar_forming(), None);
}

#[rstest]
fn test_volume_bar_aggregator_builds_multiple_bars_from_large_update(equity_aapl: Equity) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_spec = BarSpecification::new(10, BarAggregation::Volume, PriceType::Last);
    let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
    let (handler, record) = recording_handler();

    let mut aggregator = VolumeBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        record,
    );

    let price = Price::from("1.00001");
    let now = UnixNanos::from(1);
    aggregator.update(price, Quantity::from(25), now);

    let handler_guard = handler.lock();
    assert_eq!(handler_guard.len(), 2);
    let bar1 = &handler_guard[0];
    assert_eq!(bar1.volume, Quantity::from(10));
    let bar2 = &handler_guard[1];
    assert_eq!(bar2.volume, Quantity::from(10));
    assert_eq!(
        aggregator.bar_forming(),
        Some(Bar::new(
            bar_type,
            price,
            price,
            price,
            price,
            Quantity::from(5),
            now,
            now,
        )),
    );
}

#[rstest]
fn test_volume_bar_aggregator_zero_size_update_is_noop(equity_aapl: Equity) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_spec = BarSpecification::new(10, BarAggregation::Volume, PriceType::Last);
    let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
    let (handler, record) = recording_handler();

    let mut aggregator = VolumeBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        record,
    );

    aggregator.update(
        Price::from("100.00"),
        Quantity::from(0),
        UnixNanos::default(),
    );

    assert!(handler.lock().is_empty());
    assert_eq!(aggregator.updates_applied(), 0);
    assert_eq!(aggregator.bar_forming(), None);
}

#[rstest]
fn test_volume_bar_aggregator_exact_threshold_emits_single_bar(equity_aapl: Equity) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_spec = BarSpecification::new(10, BarAggregation::Volume, PriceType::Last);
    let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
    let (handler, record) = recording_handler();

    let mut aggregator = VolumeBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        record,
    );

    aggregator.update(
        Price::from("100.00"),
        Quantity::from(7),
        UnixNanos::from(1_000),
    );
    aggregator.update(
        Price::from("101.00"),
        Quantity::from(3),
        UnixNanos::from(2_000),
    );

    let handler_guard = handler.lock();
    assert_eq!(handler_guard.len(), 1);
    assert_eq!(handler_guard[0].volume, Quantity::from(10));
    assert_eq!(handler_guard[0].close, Price::from("101.00"));
}

#[rstest]
fn test_volume_bar_aggregator_step_of_one_emits_per_unit(equity_aapl: Equity) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_spec = BarSpecification::new(1, BarAggregation::Volume, PriceType::Last);
    let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
    let (handler, record) = recording_handler();

    let mut aggregator = VolumeBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        record,
    );

    aggregator.update(
        Price::from("100.00"),
        Quantity::from(1),
        UnixNanos::default(),
    );

    let handler_guard = handler.lock();
    assert_eq!(handler_guard.len(), 1);
    assert_eq!(handler_guard[0].volume, Quantity::from(1));
}

#[rstest]
fn test_volume_imbalance_bar_aggregator_splits_large_trade(equity_aapl: Equity) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_spec = BarSpecification::new(2, BarAggregation::VolumeImbalance, PriceType::Last);
    let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
    let (handler, record) = recording_handler();

    let mut aggregator = VolumeImbalanceBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        record,
    );

    let trade_small = TradeTick {
        instrument_id: instrument.id(),
        price: Price::from("1.0"),
        size: Quantity::from(1),
        ..TradeTick::default()
    };

    let trade_large = TradeTick {
        size: Quantity::from(3),
        ..trade_small
    };

    aggregator.handle_trade(trade_small);
    aggregator.handle_trade(trade_large);

    let handler_guard = handler.lock();
    assert_eq!(handler_guard.len(), 2);
    assert_eq!(handler_guard[0].volume, Quantity::from(2));
    assert_eq!(handler_guard[1].volume, Quantity::from(2));
    assert_eq!(aggregator.bar_forming(), None);
}

#[rstest]
fn test_volume_imbalance_bar_aggregator_no_aggressor_does_not_affect_imbalance(
    equity_aapl: Equity,
) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_spec = BarSpecification::new(10, BarAggregation::VolumeImbalance, PriceType::Last);
    let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
    let (handler, record) = recording_handler();

    let mut aggregator = VolumeImbalanceBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        record,
    );

    let buy = TradeTick {
        size: Quantity::from(5),
        aggressor_side: AggressorSide::Buy,
        ..TradeTick::default()
    };

    let no_aggressor = TradeTick {
        size: Quantity::from(3),
        aggressor_side: AggressorSide::NoAggressor,
        ..TradeTick::default()
    };

    aggregator.handle_trade(buy);
    aggregator.handle_trade(no_aggressor);
    assert!(handler.lock().is_empty());
    aggregator.handle_trade(buy);

    let bars = handler.lock();
    assert_eq!(bars.len(), 1);
    assert_eq!(bars[0].volume, Quantity::from(13));
    assert_eq!(aggregator.bar_forming(), None);
}

#[rstest]
fn test_volume_runs_bar_aggregator_side_change_resets(equity_aapl: Equity) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_spec = BarSpecification::new(10, BarAggregation::VolumeRuns, PriceType::Last);
    let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
    let (handler, record) = recording_handler();

    let mut aggregator = VolumeRunsBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        record,
    );

    let buy = TradeTick {
        instrument_id: instrument.id(),
        price: Price::from("100.00"),
        size: Quantity::from(4),
        ts_event: UnixNanos::from(1_000),
        ts_init: UnixNanos::from(1_000),
        ..TradeTick::default()
    };

    let sell_one = TradeTick {
        price: Price::from("200.00"),
        size: Quantity::from(6),
        aggressor_side: AggressorSide::Sell,
        ts_event: UnixNanos::from(2_000),
        ts_init: UnixNanos::from(2_000),
        ..buy
    };

    let sell_two = TradeTick {
        price: Price::from("201.00"),
        size: Quantity::from(4),
        ts_event: UnixNanos::from(3_000),
        ts_init: UnixNanos::from(3_000),
        ..sell_one
    };

    aggregator.handle_trade(buy);
    aggregator.handle_trade(sell_one);
    aggregator.handle_trade(sell_two);

    let handler_guard = handler.lock();
    assert_eq!(handler_guard.len(), 1);
    assert_eq!(handler_guard[0].open, Price::from("200.00"));
    assert_eq!(handler_guard[0].high, Price::from("201.00"));
    assert_eq!(handler_guard[0].low, Price::from("200.00"));
    assert_eq!(handler_guard[0].close, Price::from("201.00"));
    assert_eq!(handler_guard[0].volume, Quantity::from(10));
    assert_eq!(handler_guard[0].ts_event, UnixNanos::from(3_000));
    assert_eq!(handler_guard[0].ts_init, UnixNanos::from(3_000));
}

#[rstest]
fn test_volume_runs_bar_aggregator_handles_large_single_trade(equity_aapl: Equity) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_spec = BarSpecification::new(3, BarAggregation::VolumeRuns, PriceType::Last);
    let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
    let (handler, record) = recording_handler();

    let mut aggregator = VolumeRunsBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        record,
    );

    let trade = TradeTick {
        instrument_id: instrument.id(),
        price: Price::from("1.0"),
        size: Quantity::from(5),
        ..TradeTick::default()
    };

    aggregator.handle_trade(trade);

    let bars = handler.lock();
    assert_eq!(bars.len(), 1);
    assert_eq!(bars[0].volume, Quantity::from(3));
    assert_eq!(aggregator.bar_forming().unwrap().volume, Quantity::from(2));
}

#[rstest]
#[case::two_bars(1_000, 2_000, 2)]
#[case::three_bars(1_000, 3_000, 3)]
#[case::larger_step(1_500, 3_000, 2)]
fn test_volume_trade_aggregators_split_large_steps_without_overflow(
    equity_aapl: Equity,
    #[case] step: usize,
    #[case] size: u64,
    #[case] expected_count: usize,
    #[values(BarAggregation::VolumeImbalance, BarAggregation::VolumeRuns)]
    aggregation: BarAggregation,
) {
    let bar_spec = BarSpecification::new(step, aggregation, PriceType::Last);
    let bar_type = BarType::new(equity_aapl.id(), bar_spec, AggregationSource::Internal);
    let (bars, record) = recording_handler();
    let mut aggregator = trade_aggregator(
        bar_type,
        equity_aapl.price_precision(),
        equity_aapl.size_precision(),
        record,
    );

    let trade = TradeTick {
        instrument_id: equity_aapl.id(),
        size: Quantity::from(size),
        aggressor_side: AggressorSide::Buy,
        ..TradeTick::default()
    };

    aggregator.handle_trade(trade);

    let bars = bars.lock();
    assert_eq!(bars.len(), expected_count);

    for bar in bars.iter() {
        assert_eq!(bar.volume, Quantity::from(step as u64));
    }

    assert_eq!(aggregator.bar_forming(), None);
}

#[rstest]
fn test_value_bar_aggregator_exact_threshold_emits_one_bar(equity_aapl: Equity) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_spec = BarSpecification::new(1000, BarAggregation::Value, PriceType::Last);
    let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
    let (handler, record) = recording_handler();

    let mut aggregator = ValueBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        record,
    );

    aggregator.update(
        Price::from("100.00"),
        Quantity::from(5),
        UnixNanos::default(),
    );
    assert!(handler.lock().is_empty());
    aggregator.update(
        Price::from("100.00"),
        Quantity::from(5),
        UnixNanos::from(2_000),
    );

    let handler_guard = handler.lock();
    assert_eq!(handler_guard.len(), 1);
    assert_eq!(handler_guard[0].volume, Quantity::from(10));
    assert_eq!(aggregator.get_cumulative_value(), Decimal::ZERO);
}

#[rstest]
fn test_value_bar_aggregator_handles_large_update(equity_aapl: Equity) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_spec = BarSpecification::new(1000, BarAggregation::Value, PriceType::Last);
    let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
    let (handler, record) = recording_handler();

    let mut aggregator = ValueBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        record,
    );

    // Single large update: $100 * 25 = $2500 (should create 2 bars)
    aggregator.update(
        Price::from("100.00"),
        Quantity::from(25),
        UnixNanos::default(),
    );

    let handler_guard = handler.lock();
    assert_eq!(handler_guard.len(), 2);

    for bar in handler_guard.iter() {
        assert_eq!(bar.volume, Quantity::from(10));
    }

    assert_eq!(aggregator.bar_forming().unwrap().volume, Quantity::from(5));
    assert_eq!(aggregator.get_cumulative_value(), Decimal::from(500));
}

#[rstest]
fn test_value_bar_aggregator_handles_zero_price(equity_aapl: Equity) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_spec = BarSpecification::new(1000, BarAggregation::Value, PriceType::Last);
    let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
    let (handler, record) = recording_handler();

    let mut aggregator = ValueBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        record,
    );

    // Update with zero price should not cause division by zero
    aggregator.update(
        Price::from("0.00"),
        Quantity::from(100),
        UnixNanos::default(),
    );

    assert!(handler.lock().is_empty());
    assert_eq!(aggregator.get_cumulative_value(), Decimal::ZERO);
    assert_eq!(
        aggregator.bar_forming().unwrap().volume,
        Quantity::from(100)
    );
}

#[rstest]
fn test_value_bar_aggregator_handles_zero_size(equity_aapl: Equity) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_spec = BarSpecification::new(1000, BarAggregation::Value, PriceType::Last);
    let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
    let (handler, record) = recording_handler();

    let mut aggregator = ValueBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        record,
    );

    aggregator.update(
        Price::from("100.00"),
        Quantity::from(0),
        UnixNanos::default(),
    );

    assert!(handler.lock().is_empty());
    assert_eq!(aggregator.get_cumulative_value(), Decimal::ZERO);
    assert_eq!(aggregator.bar_forming(), None);
}

#[rstest]
#[case::tick(false)]
#[case::bar(true)]
fn test_value_bar_aggregator_conserves_volume_across_rounded_chunks(
    equity_aapl: Equity,
    #[case] completed_bar: bool,
) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_spec = BarSpecification::new(10, BarAggregation::Value, PriceType::Last);
    let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
    let (handler, record) = recording_handler();

    let mut aggregator = ValueBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        record,
    );

    // A step of 10 at price 3.00 takes three rounded chunks of 3 and leaves 1
    let price = Price::from("3.00");
    let size = Quantity::from(10);
    let ts = UnixNanos::from(1_000);
    if completed_bar {
        let bar = Bar::new(bar_type, price, price, price, price, size, ts, ts);
        aggregator.handle_bar(bar);
    } else {
        aggregator.update(price, size, ts);
    }

    let expected = Bar::new(
        bar_type,
        price,
        price,
        price,
        price,
        Quantity::from(3),
        ts,
        ts,
    );

    assert_eq!(*handler.lock(), [expected; 3]);
    assert_eq!(
        aggregator.bar_forming(),
        Some(Bar::new(
            bar_type,
            price,
            price,
            price,
            price,
            Quantity::from(1),
            ts,
            ts,
        ))
    );
}

#[rstest]
fn test_value_bar_aggregator_uses_synthetic_source_precision() {
    let bar_type = BarType::from("INDEX.SYNTH-1-VALUE-LAST-INTERNAL@1-TICK-INTERNAL");
    let (handler, record) = recording_handler();
    let mut aggregator = ValueBarAggregator::new(bar_type, 2, 0, record);
    let price = Price::from("0.249");

    for i in 1..=4 {
        let ts = UnixNanos::from(i);
        aggregator.handle_bar(Bar::new(
            bar_type.composite(),
            price,
            price,
            price,
            price,
            Quantity::from(1),
            ts,
            ts,
        ));
    }

    assert!(handler.lock().is_empty());
    assert_eq!(aggregator.get_cumulative_value(), Decimal::new(996, 3));
}

#[rstest]
#[case::exact_unit(BarAggregation::Value, "100.00", 4)]
#[case::rounded_below_unit(BarAggregation::Value, "1000.00", 3)]
#[case::imbalance(BarAggregation::ValueImbalance, "1000.00", 3)]
#[case::runs(BarAggregation::ValueRuns, "1000.00", 3)]
fn test_value_aggregators_emit_one_bar_per_minimum_unit(
    equity_aapl: Equity,
    #[case] aggregation: BarAggregation,
    #[case] price: &str,
    #[case] units: u64,
) {
    let bar_spec = BarSpecification::new(100, aggregation, PriceType::Last);
    let bar_type = BarType::new(equity_aapl.id(), bar_spec, AggregationSource::Internal);
    let (bars, record) = recording_handler();
    let mut aggregator = trade_aggregator(
        bar_type,
        equity_aapl.price_precision(),
        equity_aapl.size_precision(),
        record,
    );
    let price = Price::from(price);
    let ts = UnixNanos::default();

    let trade = TradeTick {
        instrument_id: equity_aapl.id(),
        price,
        size: Quantity::from(units),
        aggressor_side: AggressorSide::Buy,
        ts_event: ts,
        ts_init: ts,
        ..TradeTick::default()
    };

    aggregator.handle_trade(trade);

    // At 1000 per unit, the ideal chunk of 0.1 rounds to zero at precision 0
    let expected = Bar::new(
        bar_type,
        price,
        price,
        price,
        price,
        Quantity::from(1),
        ts,
        ts,
    );

    assert_eq!(*bars.lock(), vec![expected; units as usize]);
    assert_eq!(aggregator.bar_forming(), None);
}

#[rstest]
fn test_value_imbalance_bar_aggregator_emits_at_threshold_on_each_side(
    equity_aapl: Equity,
    #[values(0, 1)] sell_ts: u64,
) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_spec = BarSpecification::new(10, BarAggregation::ValueImbalance, PriceType::Last);
    let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
    let (handler, record) = recording_handler();

    let mut aggregator = ValueImbalanceBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        record,
    );

    let price = Price::from("5.0");
    let size = Quantity::from(2);

    let buy = TradeTick {
        price,
        size,
        instrument_id: instrument.id(),
        aggressor_side: AggressorSide::Buy,
        ..TradeTick::default()
    };

    let sell = TradeTick {
        aggressor_side: AggressorSide::Sell,
        ts_event: UnixNanos::from(sell_ts),
        ts_init: UnixNanos::from(sell_ts),
        ..buy
    };

    aggregator.handle_trade(buy);
    aggregator.handle_trade(sell);

    let expected = [buy, sell].map(|trade| {
        Bar::new(
            bar_type,
            price,
            price,
            price,
            price,
            size,
            trade.ts_init,
            trade.ts_init,
        )
    });

    assert_eq!(*handler.lock(), expected);
}

#[rstest]
fn test_value_imbalance_opposite_side_overshoot_emits_bar(equity_aapl: Equity) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_spec = BarSpecification::new(100, BarAggregation::ValueImbalance, PriceType::Last);
    let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
    let (handler, record) = recording_handler();

    let mut aggregator = ValueImbalanceBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        record,
    );

    // Build seller imbalance of -50 (below step=100, no bar yet)
    let sell_tick = TradeTick {
        price: Price::from("10.00"),
        size: Quantity::from(5),
        aggressor_side: AggressorSide::Sell,
        instrument_id: instrument.id(),
        ..TradeTick::default()
    };

    // Opposite-side buyer: flatten amount 50/1000=0.05 < min_size (1),
    // clamp overshoots imbalance from -50 to +950, crossing threshold
    let buy_tick = TradeTick {
        price: Price::from("1000.00"),
        size: Quantity::from(1),
        aggressor_side: AggressorSide::Buy,
        instrument_id: instrument.id(),
        ts_init: UnixNanos::from(1),
        ts_event: UnixNanos::from(1),
        ..TradeTick::default()
    };

    aggregator.handle_trade(sell_tick);
    aggregator.handle_trade(buy_tick);

    let handler_guard = handler.lock();
    assert_eq!(handler_guard.len(), 1);
    assert_eq!(handler_guard[0].volume, Quantity::from(6));
}

#[rstest]
fn test_value_runs_bar_aggregator_resets_on_side_change(equity_aapl: Equity) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_spec = BarSpecification::new(100, BarAggregation::ValueRuns, PriceType::Last);
    let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
    let (handler, record) = recording_handler();

    let mut aggregator = ValueRunsBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        record,
    );

    let buy = TradeTick {
        price: Price::from("10.0"),
        size: Quantity::from(5),
        instrument_id: instrument.id(),
        ..TradeTick::default()
    }; // value 50

    let sell = TradeTick {
        price: Price::from("10.0"),
        size: Quantity::from(10),
        aggressor_side: AggressorSide::Sell,
        ..buy
    }; // value 100

    aggregator.handle_trade(buy);
    aggregator.handle_trade(sell);

    let handler_guard = handler.lock();
    assert_eq!(handler_guard.len(), 1);
    assert_eq!(handler_guard[0].volume, Quantity::from(10));
}

#[rstest]
fn test_value_runs_bar_aggregator_keeps_leftover_volume_for_same_side_run(equity_aapl: Equity) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_spec = BarSpecification::new(100, BarAggregation::ValueRuns, PriceType::Last);
    let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
    let (handler, record) = recording_handler();

    let mut aggregator = ValueRunsBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        record,
    );

    // First trade spans one bar (value 150 = step 100 + 50 leftover), the
    // leftover 5 units must survive as the start of a new same-side run.
    let first = TradeTick {
        price: Price::from("10.00"),
        size: Quantity::from(15),
        aggressor_side: AggressorSide::Sell,
        ts_event: UnixNanos::from(1_000),
        ts_init: UnixNanos::from(1_000),
        ..TradeTick::default()
    };

    aggregator.handle_trade(first);

    // Second same-side trade completes the run (50 + 50 >= 100).
    let second = TradeTick {
        price: Price::from("10.00"),
        size: Quantity::from(5),
        aggressor_side: AggressorSide::Sell,
        ts_event: UnixNanos::from(2_000),
        ts_init: UnixNanos::from(2_000),
        ..TradeTick::default()
    };

    aggregator.handle_trade(second);

    let handler_guard = handler.lock();
    assert_eq!(handler_guard.len(), 2);
    assert_eq!(handler_guard[0].volume, Quantity::from(10));
    assert_eq!(handler_guard[1].volume, Quantity::from(10));
}

#[rstest]
#[case(BarAggregation::ValueImbalance)]
#[case(BarAggregation::ValueRuns)]
fn test_value_trade_aggregator_exact_below_step_retains_pending(
    #[case] aggregation: BarAggregation,
) {
    // Converting this input to f64 rounds it up to the step and emits a bar early
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let bar_spec = BarSpecification::new(9_007_199_254, aggregation, PriceType::Last);
    let bar_type = BarType::new(instrument_id, bar_spec, AggregationSource::Internal);
    let (handler, record) = recording_handler();

    let mut aggregator = trade_aggregator(bar_type, 0, 9, record);

    let below_step = TradeTick {
        instrument_id,
        price: Price::from("1"),
        size: Quantity::from("9007199253.999999999"),
        aggressor_side: AggressorSide::Buy,
        ..TradeTick::default()
    };

    aggregator.handle_trade(below_step);

    assert!(handler.lock().is_empty());
    assert_eq!(
        aggregator.bar_forming().unwrap().volume,
        Quantity::from("9007199253.999999999"),
    );

    let one_raw_unit = TradeTick {
        instrument_id,
        price: Price::from("1"),
        size: Quantity::from("0.000000001"),
        aggressor_side: AggressorSide::Buy,
        ts_event: UnixNanos::from(1),
        ts_init: UnixNanos::from(1),
        ..TradeTick::default()
    };

    aggregator.handle_trade(one_raw_unit);

    assert_eq!(handler.lock().len(), 1);
    assert_eq!(
        handler.lock()[0].volume,
        Quantity::from("9007199254.000000000")
    );
    assert_eq!(aggregator.bar_forming(), None);

    // A new buy run would reset the builder again and hide any leftover volume.
    aggregator.handle_trade(TradeTick {
        aggressor_side: AggressorSide::NoAggressor,
        ..one_raw_unit
    });

    assert_eq!(aggregator.bar_forming().unwrap().volume, one_raw_unit.size);
    assert_eq!(handler.lock().len(), 1);
}

#[rstest]
#[case(BarAggregation::ValueImbalance)]
#[case(BarAggregation::ValueRuns)]
fn test_value_trade_aggregator_conserves_volume_across_split_bars(
    #[case] aggregation: BarAggregation,
) {
    // step=4, price=1: a same-side buy of 10.000000003 splits into two full bars of value 4
    // and leaves a fractional 2.000000003 pending. Emitted plus pending volume must equal the
    // exact input across the several split bars.
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let bar_spec = BarSpecification::new(4, aggregation, PriceType::Last);
    let bar_type = BarType::new(instrument_id, bar_spec, AggregationSource::Internal);
    let (handler, record) = recording_handler();

    let mut aggregator = trade_aggregator(bar_type, 0, 9, record);

    let input = Quantity::from("10.000000003");

    let trade = TradeTick {
        instrument_id,
        price: Price::from("1"),
        size: input,
        aggressor_side: AggressorSide::Buy,
        ..TradeTick::default()
    };

    aggregator.handle_trade(trade);

    let pending = aggregator.bar_forming().unwrap().volume;
    let handler_guard = handler.lock();
    assert_eq!(handler_guard.len(), 2);

    for bar in handler_guard.iter() {
        assert_eq!(bar.volume, Quantity::from("4.000000000"));
    }

    assert_eq!(pending, Quantity::from("2.000000003"));
    let emitted_plus_pending = handler_guard
        .iter()
        .map(|bar| bar.volume.as_decimal())
        .sum::<Decimal>()
        + pending.as_decimal();
    assert_eq!(emitted_plus_pending, input.as_decimal());
}

#[rstest]
#[case(BarAggregation::ValueImbalance)]
#[case(BarAggregation::ValueRuns)]
fn test_value_trade_aggregator_no_aggressor_and_zero_price_fall_back_to_plain_volume(
    #[case] aggregation: BarAggregation,
) {
    // Without a usable side signal, these trades add volume without emitting a bar
    // or resetting the current run.
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let bar_spec = BarSpecification::new(100, aggregation, PriceType::Last);
    let bar_type = BarType::new(instrument_id, bar_spec, AggregationSource::Internal);
    let (handler, record) = recording_handler();

    let mut aggregator = trade_aggregator(bar_type, 2, 0, record);

    let no_aggressor = TradeTick {
        instrument_id,
        price: Price::from("10.00"),
        size: Quantity::from(3),
        aggressor_side: AggressorSide::NoAggressor,
        ..TradeTick::default()
    };

    let zero_price = TradeTick {
        instrument_id,
        price: Price::from("0.00"),
        size: Quantity::from(4),
        aggressor_side: AggressorSide::Buy,
        ts_event: UnixNanos::from(1),
        ts_init: UnixNanos::from(1),
        ..TradeTick::default()
    };

    aggregator.handle_trade(no_aggressor);
    aggregator.handle_trade(zero_price);

    assert!(handler.lock().is_empty());
    assert_eq!(aggregator.bar_forming().unwrap().volume, Quantity::from(7));
}

#[rstest]
#[case(BarAggregation::ValueImbalance)]
#[case(BarAggregation::ValueRuns)]
fn test_value_trade_aggregator_conserves_volume_with_indivisible_price(
    #[case] aggregation: BarAggregation,
) {
    // step=1, price=3, size precision 1: the ideal split 1/3 rounds to 0.3, so each emitted bar
    // carries a notional of 0.9 (below the step) exactly as the reference ValueBarAggregator
    // does with a non-dividing price. Per-bar notional is approximate by design, but total
    // volume (emitted plus pending) must still equal the exact input.
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let bar_spec = BarSpecification::new(1, aggregation, PriceType::Last);
    let bar_type = BarType::new(instrument_id, bar_spec, AggregationSource::Internal);
    let (handler, record) = recording_handler();

    let mut aggregator = trade_aggregator(bar_type, 2, 1, record);

    let input = Quantity::from("1.0");

    let trade = TradeTick {
        instrument_id,
        price: Price::from("3.00"),
        size: input,
        aggressor_side: AggressorSide::Buy,
        ..TradeTick::default()
    };

    aggregator.handle_trade(trade);

    let pending = aggregator.bar_forming().unwrap().volume;
    let handler_guard = handler.lock();
    assert_eq!(handler_guard.len(), 3);

    for bar in handler_guard.iter() {
        assert_eq!(bar.volume, Quantity::from("0.3"));
    }

    assert_eq!(pending, Quantity::from("0.1"));
    let emitted_plus_pending = handler_guard
        .iter()
        .map(|bar| bar.volume.as_decimal())
        .sum::<Decimal>()
        + pending.as_decimal();
    assert_eq!(emitted_plus_pending, input.as_decimal());
}

#[rstest]
#[case(BarAggregation::TickRuns, 2, "1.00000", 100_000, 200_000)]
#[case(BarAggregation::VolumeRuns, 2, "1.0", 1, 2)]
#[case(BarAggregation::ValueRuns, 100, "10.0", 5, 10)]
fn test_runs_continue_after_bar_emission(
    equity_aapl: Equity,
    #[case] aggregation: BarAggregation,
    #[case] step: usize,
    #[case] price: &str,
    #[case] size: u64,
    #[case] volume: u64,
    #[values(0, 1_000)] next_ts: u64,
) {
    let bar_spec = BarSpecification::new(step, aggregation, PriceType::Last);
    let bar_type = BarType::new(equity_aapl.id(), bar_spec, AggregationSource::Internal);
    let (bars, record) = recording_handler();
    let mut aggregator = trade_aggregator(
        bar_type,
        equity_aapl.price_precision(),
        equity_aapl.size_precision(),
        record,
    );
    let price = Price::from(price);

    let buy = TradeTick {
        instrument_id: equity_aapl.id(),
        price,
        size: Quantity::from(size),
        aggressor_side: AggressorSide::Buy,
        ..TradeTick::default()
    };

    aggregator.handle_trade(buy);
    aggregator.handle_trade(buy);

    let volume = Quantity::from(volume);

    let first = Bar::new(
        bar_type,
        price,
        price,
        price,
        price,
        volume,
        buy.ts_event,
        buy.ts_init,
    );

    assert_eq!(*bars.lock(), [first]);

    let ts = UnixNanos::from(next_ts);

    let next = TradeTick {
        ts_event: ts,
        ts_init: ts,
        ..buy
    };

    aggregator.handle_trade(next);
    aggregator.handle_trade(next);

    let second = Bar::new(bar_type, price, price, price, price, volume, ts, ts);
    assert_eq!(*bars.lock(), [first, second]);
}

#[rstest]
#[case(BarAggregation::VolumeImbalance, 10, "1.00000")]
#[case(BarAggregation::VolumeRuns, 10, "1.00000")]
#[case(BarAggregation::ValueRuns, 50, "5.00")]
fn test_large_trade_spans_bars(
    equity_aapl: Equity,
    #[case] aggregation: BarAggregation,
    #[case] step: usize,
    #[case] price: &str,
) {
    let bar_spec = BarSpecification::new(step, aggregation, PriceType::Last);
    let bar_type = BarType::new(equity_aapl.id(), bar_spec, AggregationSource::Internal);
    let (bars, record) = recording_handler();
    let mut aggregator = trade_aggregator(
        bar_type,
        equity_aapl.price_precision(),
        equity_aapl.size_precision(),
        record,
    );
    let price = Price::from(price);
    let ts = UnixNanos::from(1_000);

    let trade = TradeTick {
        instrument_id: equity_aapl.id(),
        price,
        size: Quantity::from(25),
        aggressor_side: AggressorSide::Buy,
        ts_event: ts,
        ts_init: ts,
        ..TradeTick::default()
    };

    aggregator.handle_trade(trade);

    let expected = Bar::new(
        bar_type,
        price,
        price,
        price,
        price,
        Quantity::from(10),
        ts,
        ts,
    );

    assert_eq!(*bars.lock(), [expected; 2]);
    assert_eq!(
        aggregator.bar_forming(),
        Some(Bar::new(
            bar_type,
            price,
            price,
            price,
            price,
            Quantity::from(5),
            ts,
            ts,
        ))
    );
}

fn trade_aggregator(
    bar_type: BarType,
    price_precision: u8,
    size_precision: u8,
    handler: impl FnMut(Bar) + 'static,
) -> Box<dyn BarAggregator> {
    match bar_type.spec().aggregation {
        BarAggregation::Tick => Box::new(TickBarAggregator::new(
            bar_type,
            price_precision,
            size_precision,
            handler,
        )),
        BarAggregation::TickImbalance => Box::new(TickImbalanceBarAggregator::new(
            bar_type,
            price_precision,
            size_precision,
            handler,
        )),
        BarAggregation::TickRuns => Box::new(TickRunsBarAggregator::new(
            bar_type,
            price_precision,
            size_precision,
            handler,
        )),
        BarAggregation::Volume => Box::new(VolumeBarAggregator::new(
            bar_type,
            price_precision,
            size_precision,
            handler,
        )),
        BarAggregation::VolumeImbalance => Box::new(VolumeImbalanceBarAggregator::new(
            bar_type,
            price_precision,
            size_precision,
            handler,
        )),
        BarAggregation::VolumeRuns => Box::new(VolumeRunsBarAggregator::new(
            bar_type,
            price_precision,
            size_precision,
            handler,
        )),
        BarAggregation::Value => Box::new(ValueBarAggregator::new(
            bar_type,
            price_precision,
            size_precision,
            handler,
        )),
        BarAggregation::ValueImbalance => Box::new(ValueImbalanceBarAggregator::new(
            bar_type,
            price_precision,
            size_precision,
            handler,
        )),
        BarAggregation::ValueRuns => Box::new(ValueRunsBarAggregator::new(
            bar_type,
            price_precision,
            size_precision,
            handler,
        )),
        _ => unreachable!(),
    }
}
