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
use nautilus_data::aggregation::{BarAggregator, RenkoBarAggregator};
use nautilus_model::{
    data::{Bar, BarSpecification, BarType},
    enums::{AggregationSource, BarAggregation, ContinuousFutureAdjustmentType, PriceType},
    instruments::{CurrencyPair, Instrument, stubs::audusd_sim},
    types::{Price, Quantity},
};
use rstest::rstest;
use rust_decimal::Decimal;

use super::fixtures::recording_handler;

#[rstest]
#[case::below_step("1.00000", "1.00005", &[])]
#[case::rising("1.00000", "1.00015", &[("1.00000", "1.00010")])]
#[case::falling("1.00020", "1.00005", &[("1.00020", "1.00010")])]
#[case::multiple("1.00000", "1.00025", &[("1.00000", "1.00010"), ("1.00010", "1.00020")])]
fn test_renko_bricks_from_ticks(
    audusd_sim: CurrencyPair,
    #[case] first: &str,
    #[case] last: &str,
    #[case] bricks: &[(&str, &str)],
) {
    let (handler, record) = recording_handler();
    let (bar_type, mut aggregator) = renko_aggregator(&audusd_sim, record);
    let ts = UnixNanos::from(1_000);

    aggregator.update(Price::from(first), Quantity::from(1), UnixNanos::default());
    aggregator.update(Price::from(last), Quantity::from(1), ts);

    let expected: Vec<_> = bricks
        .iter()
        .map(|&(open, close)| brick(bar_type, open, close, 2, ts))
        .collect();
    assert_eq!(*handler.lock(), expected);
}

#[rstest]
fn test_renko_bar_aggregator_uses_first_close_as_baseline(audusd_sim: CurrencyPair) {
    let (handler, record) = recording_handler();
    let (bar_type, mut aggregator) = renko_aggregator(&audusd_sim, record);

    let source = BarType::new(
        audusd_sim.id(),
        BarSpecification::new(1, BarAggregation::Minute, PriceType::Mid),
        AggregationSource::Internal,
    );

    let input_bar = Bar::new(
        source,
        Price::from("1.00000"),
        Price::from("1.00005"),
        Price::from("0.99995"),
        Price::from("1.00005"),
        Quantity::from(100),
        UnixNanos::default(),
        UnixNanos::from(1000),
    );

    aggregator.handle_bar(input_bar);

    let close = input_bar.close;
    let ts = input_bar.ts_init;
    assert!(handler.lock().is_empty());
    assert_eq!(
        aggregator.bar_forming(),
        Some(Bar::new(
            bar_type,
            close,
            close,
            close,
            close,
            input_bar.volume,
            ts,
            ts,
        ))
    );
}

#[rstest]
#[case::below_step(
    ["1.00000", "1.00005", "0.99995"], ["1.00005", "1.00015", "0.99995"], &[]
)]
#[case::rising(
    ["1.00000", "1.00005", "0.99995"], ["1.00010", "1.00015", "0.99995"],
    &[("1.00000", "1.00010")]
)]
#[case::falling(
    ["1.00020", "1.00025", "1.00015"], ["1.00010", "1.00025", "1.00005"],
    &[("1.00020", "1.00010")]
)]
#[case::multiple(
    ["1.00000", "1.00005", "0.99995"], ["1.00030", "1.00035", "0.99995"],
    &[("1.00000", "1.00010"), ("1.00010", "1.00020"), ("1.00020", "1.00030")]
)]
fn test_renko_bricks_from_bar_closes(
    audusd_sim: CurrencyPair,
    #[case] first: [&str; 3],
    #[case] second: [&str; 3],
    #[case] bricks: &[(&str, &str)],
) {
    let (handler, record) = recording_handler();
    let (bar_type, mut aggregator) = renko_aggregator(&audusd_sim, record);

    let source = BarType::new(
        audusd_sim.id(),
        BarSpecification::new(1, BarAggregation::Minute, PriceType::Mid),
        AggregationSource::Internal,
    );

    let [open, first_high, first_low] = first.map(Price::from);
    let [close, second_high, second_low] = second.map(Price::from);
    let start = UnixNanos::default();
    let end = UnixNanos::from(60_000_000_000);

    let first = Bar::new(
        source,
        open,
        first_high,
        first_low,
        open,
        Quantity::from(100),
        start,
        start,
    );

    aggregator.handle_bar(first);
    assert!(handler.lock().is_empty());

    let second = Bar::new(
        source,
        open,
        second_high,
        second_low,
        close,
        Quantity::from(50),
        end,
        end,
    );

    aggregator.handle_bar(second);

    let expected: Vec<_> = bricks
        .iter()
        .map(|&(open, close)| brick(bar_type, open, close, 150, end))
        .collect();
    assert_eq!(*handler.lock(), expected);
}

#[rstest]
fn test_renko_bar_aggregator_ignores_out_of_order_bar(audusd_sim: CurrencyPair) {
    let (handler, record) = recording_handler();
    let (bar_type, mut aggregator) = renko_aggregator(&audusd_sim, record);

    let first = Bar::new(
        bar_type,
        Price::from("1.00000"),
        Price::from("1.00000"),
        Price::from("1.00000"),
        Price::from("1.00000"),
        Quantity::from(1),
        UnixNanos::from(1_000),
        UnixNanos::from(1_000),
    );

    let stale = Bar::new(
        bar_type,
        Price::from("1.00020"),
        Price::from("1.00020"),
        Price::from("1.00020"),
        Price::from("1.00020"),
        Quantity::from(1),
        UnixNanos::from(500),
        UnixNanos::from(500),
    );

    aggregator.update_bar(first, first.volume, first.ts_init);
    aggregator.update_bar(stale, stale.volume, stale.ts_init);

    assert!(handler.lock().is_empty());
    assert_eq!(aggregator.bar_forming(), Some(first));
}

#[rstest]
fn test_renko_bar_aggregator_sequential_updates(audusd_sim: CurrencyPair) {
    let (handler, record) = recording_handler();
    let (bar_type, mut aggregator) = renko_aggregator(&audusd_sim, record);

    // Sequential updates creating multiple bars
    aggregator.update(
        Price::from("1.00000"),
        Quantity::from(1),
        UnixNanos::from(1000),
    );
    aggregator.update(
        Price::from("1.00010"),
        Quantity::from(1),
        UnixNanos::from(2000),
    ); // First brick
    aggregator.update(
        Price::from("1.00020"),
        Quantity::from(1),
        UnixNanos::from(3000),
    ); // Second brick
    aggregator.update(
        Price::from("1.00025"),
        Quantity::from(1),
        UnixNanos::from(4000),
    ); // Partial third brick
    let forming = aggregator.bar_forming();

    aggregator.update(
        Price::from("1.00030"),
        Quantity::from(1),
        UnixNanos::from(5000),
    ); // Complete third brick

    let handler_guard = handler.lock();
    assert_eq!(
        forming,
        Some(Bar::new(
            bar_type,
            Price::from("1.00020"),
            Price::from("1.00025"),
            Price::from("1.00020"),
            Price::from("1.00025"),
            Quantity::from(1),
            UnixNanos::from(4000),
            UnixNanos::from(4000),
        ))
    );

    assert_eq!(
        *handler_guard,
        [
            brick(bar_type, "1.00000", "1.00010", 2, 2_000.into()),
            brick(bar_type, "1.00010", "1.00020", 1, 3_000.into()),
            brick(bar_type, "1.00020", "1.00030", 2, 5_000.into()),
        ]
    );
}

#[rstest]
fn test_renko_bar_aggregator_mixed_direction_movement(audusd_sim: CurrencyPair) {
    let (handler, record) = recording_handler();
    let (bar_type, mut aggregator) = renko_aggregator(&audusd_sim, record);

    // Mixed direction movement: up then down
    aggregator.update(
        Price::from("1.00000"),
        Quantity::from(1),
        UnixNanos::from(1000),
    );
    aggregator.update(
        Price::from("1.00010"),
        Quantity::from(1),
        UnixNanos::from(2000),
    ); // Up brick
    aggregator.update(
        Price::from("0.99990"),
        Quantity::from(1),
        UnixNanos::from(3000),
    );

    assert_eq!(
        *handler.lock(),
        [
            brick(bar_type, "1.00000", "1.00010", 2, 2_000.into()),
            brick(bar_type, "1.00010", "1.00000", 1, 3_000.into()),
            brick(bar_type, "1.00000", "0.99990", 1, 3_000.into()),
        ]
    );
}

#[rstest]
fn test_renko_preserves_brick_precision_when_tick_precision_decreases() {
    let bar_type = BarType::from("INDEX.SYNTH-1-RENKO-LAST-INTERNAL");
    let (handler, record) = recording_handler();
    let mut aggregator = RenkoBarAggregator::new(bar_type, 3, 0, Price::from("0.001"), record);

    aggregator.update(Price::from("100.008"), Quantity::from(1), 1.into());
    aggregator.update(Price::from("100.01"), Quantity::from(1), 2.into());

    let bars = handler.lock();
    assert_eq!(bars.len(), 2);
    assert_eq!(bars[1].open, Price::from("100.009"));
    assert_eq!(bars[1].close, Price::from("100.010"));

    for bar in bars.iter() {
        let prices = [bar.open, bar.high, bar.low, bar.close];
        assert_eq!(prices.map(|p| p.precision), [3; 4]);
    }
}

#[rstest]
fn test_renko_bar_aggregator_applies_continuous_future_adjustment(audusd_sim: CurrencyPair) {
    let (handler, record) = recording_handler();
    let (bar_type, mut aggregator) = renko_aggregator(&audusd_sim, record);
    aggregator.set_adjustment(Decimal::ONE, ContinuousFutureAdjustmentType::BackwardSpread);

    aggregator.update(
        Price::from("1.00000"),
        Quantity::from(1),
        UnixNanos::default(),
    );
    aggregator.update(
        Price::from("1.00010"),
        Quantity::from(1),
        UnixNanos::from(1000),
    );

    assert_eq!(
        *handler.lock(),
        [brick(
            bar_type,
            "2.00000",
            "2.00010",
            2,
            UnixNanos::from(1_000)
        )]
    );
}

#[rstest]
fn test_renko_bar_aggregator_handle_bar_applies_continuous_future_adjustment(
    audusd_sim: CurrencyPair,
) {
    let (handler, record) = recording_handler();
    let (bar_type, mut aggregator) = renko_aggregator(&audusd_sim, record);

    let source_bar_type = BarType::new(
        audusd_sim.id(),
        BarSpecification::new(1, BarAggregation::Minute, PriceType::Mid),
        AggregationSource::Internal,
    );

    aggregator.set_adjustment(Decimal::ONE, ContinuousFutureAdjustmentType::BackwardSpread);

    aggregator.handle_bar(Bar::new(
        source_bar_type,
        Price::from("1.00000"),
        Price::from("1.00005"),
        Price::from("0.99995"),
        Price::from("1.00000"),
        Quantity::from(100),
        UnixNanos::default(),
        UnixNanos::default(),
    ));
    aggregator.handle_bar(Bar::new(
        source_bar_type,
        Price::from("1.00000"),
        Price::from("1.00015"),
        Price::from("0.99995"),
        Price::from("1.00010"),
        Quantity::from(50),
        UnixNanos::from(60_000_000_000),
        UnixNanos::from(60_000_000_000),
    ));

    assert_eq!(
        *handler.lock(),
        [brick(
            bar_type,
            "2.00000",
            "2.00010",
            150,
            UnixNanos::from(60_000_000_000)
        )]
    );
}

#[rstest]
fn test_renko_bar_aggregator_uses_historical_handler(audusd_sim: CurrencyPair) {
    let (live, live_record) = recording_handler();
    let (historical, record) = recording_handler();
    let (bar_type, mut aggregator) = renko_aggregator(&audusd_sim, live_record);
    let open = Price::from("1.00000");
    let close = Price::from("1.00010");
    let ts = UnixNanos::from(2_000);

    aggregator.set_historical_mode(true, Box::new(record));
    aggregator.update(open, Quantity::from(1), UnixNanos::from(1_000));
    aggregator.update(close, Quantity::from(1), ts);

    assert!(live.lock().is_empty());
    assert_eq!(
        *historical.lock(),
        [Bar::new(
            bar_type,
            open,
            close,
            open,
            close,
            Quantity::from(2),
            ts,
            ts
        )]
    );
}

fn renko_aggregator(
    instrument: &CurrencyPair,
    handler: impl FnMut(Bar) + 'static,
) -> (BarType, RenkoBarAggregator) {
    let spec = BarSpecification::new(10, BarAggregation::Renko, PriceType::Mid);
    let bar_type = BarType::new(instrument.id(), spec, AggregationSource::Internal);

    let aggregator = RenkoBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        instrument.price_increment(),
        handler,
    );

    (bar_type, aggregator)
}

fn brick(bar_type: BarType, open: &str, close: &str, volume: u64, ts: UnixNanos) -> Bar {
    let open = Price::from(open);
    let close = Price::from(close);

    Bar::new(
        bar_type,
        open,
        open.max(close),
        open.min(close),
        close,
        Quantity::from(volume),
        ts,
        ts,
    )
}
