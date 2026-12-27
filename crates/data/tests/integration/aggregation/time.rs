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

use std::{cell::RefCell, rc::Rc, sync::Arc};

use jiff::{SignedDuration, tz::TimeZone};
use nautilus_common::{
    clock::{Clock, VirtualClock},
    timer::TimeEvent,
};
use nautilus_core::{DurationNanos, UUID4, UnixNanos, datetime::get_timezone};
use nautilus_data::aggregation::{BarAggregator, TimeBarAggregator};
#[cfg(feature = "defi")]
use nautilus_model::{data::QuoteTick, enums::ContinuousFutureAdjustmentType};
use nautilus_model::{
    data::{Bar, BarSpecification, BarType, bar::get_bar_interval_ns},
    enums::{AggregationSource, BarAggregation, BarIntervalType, PriceType},
    instruments::{Equity, Instrument, InstrumentAny, stubs::equity_aapl},
    types::{Price, Quantity},
};
use rstest::rstest;
#[cfg(feature = "defi")]
use rust_decimal::Decimal;
use ustr::Ustr;

use super::fixtures::*;

const WEEK: &str = "AAPL.XNAS-1-WEEK-LAST-INTERNAL";

const FEB_10_2024: u64 = 1_707_523_200_000_000_000;

const MAR_10_2024: u64 = 1_710_028_800_000_000_000;

#[rstest]
fn test_time_bar_timer_callback_does_not_retain_aggregator(equity_aapl: Equity) {
    let bar_type = BarType::new(
        equity_aapl.id,
        BarSpecification::new(1, BarAggregation::Second, PriceType::Last),
        AggregationSource::Internal,
    );

    let clock = Rc::new(RefCell::new(VirtualClock::new()));

    let aggregator = TimeBarAggregator::new(
        bar_type,
        equity_aapl.price_precision,
        equity_aapl.size_precision(),
        Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
        |_bar: Bar| {},
        false,
        true,
        BarIntervalType::LeftOpen,
        None,
        TimeZone::UTC,
        0,
        false,
    );

    let rc: Rc<RefCell<Box<dyn BarAggregator>>> = Rc::new(RefCell::new(Box::new(aggregator)));
    let weak = Rc::downgrade(&rc);
    rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));
    drop(rc);

    assert!(weak.upgrade().is_none());
    let events = clock
        .borrow_mut()
        .advance_time(UnixNanos::from(1_000_000_000), true);
    let callbacks = clock.borrow().match_handlers(events);
    assert_eq!(callbacks.len(), 2);

    for callback in callbacks {
        callback.callback.call(callback.event);
    }
}

#[rstest]
#[case::day(BarAggregation::Day, "2026-10-31T04:00:00Z", "2026-11-01T04:00:00Z")]
#[case::week(BarAggregation::Week, "2026-11-02T05:00:00Z", "2026-11-09T05:00:00Z")]
#[case::month(BarAggregation::Month, "2026-11-01T04:00:00Z", "2026-12-01T05:00:00Z")]
#[case::year(BarAggregation::Year, "2027-01-01T05:00:00Z", "2028-01-01T05:00:00Z")]
fn test_time_bar_stopped_calendar_timer_ignores_queued_event(
    equity_aapl: Equity,
    #[case] aggregation: BarAggregation,
    #[case] first: &str,
    #[case] following: &str,
) {
    let bar_type = BarType::new(
        equity_aapl.id,
        BarSpecification::new(1, aggregation, PriceType::Last),
        AggregationSource::Internal,
    );

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let now = UnixNanos::from("2026-10-30T16:00:00Z".parse::<jiff::Timestamp>().unwrap());
    let first = utc_nanos(first);
    let following = utc_nanos(following);
    clock.borrow_mut().set_time(now);

    let aggregator = TimeBarAggregator::new(
        bar_type,
        equity_aapl.price_precision,
        equity_aapl.size_precision(),
        Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
        |_bar: Bar| {},
        true,
        true,
        BarIntervalType::LeftOpen,
        None,
        get_timezone("America/New_York").unwrap(),
        0,
        false,
    );

    let rc: Rc<RefCell<Box<dyn BarAggregator>>> = Rc::new(RefCell::new(Box::new(aggregator)));
    let timer_name = format!("TIME_BAR_{bar_type}");
    rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));
    assert_eq!(clock.borrow().next_time_ns(&timer_name), Some(first));
    let events = clock.borrow_mut().advance_time(first, true);
    let callbacks = clock.borrow().match_handlers(events);
    rc.borrow_mut().stop();

    for callback in callbacks {
        callback.callback.call(callback.event);
    }

    assert_eq!(clock.borrow().timer_count(), 0);
    assert_eq!(clock.borrow().next_time_ns(&timer_name), None);

    clock.borrow_mut().set_time(first + DurationNanos::new(1));
    rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));
    assert_eq!(clock.borrow().timer_count(), 1);
    assert_eq!(clock.borrow().next_time_ns(&timer_name), Some(following));
}

#[rstest]
#[case::day(
    BarAggregation::Day,
    "2026-10-31T04:00:00Z",
    "2026-11-01T04:00:00Z",
    "2026-11-02T05:00:00Z"
)]
#[case::week(
    BarAggregation::Week,
    "2026-11-02T05:00:00Z",
    "2026-11-09T05:00:00Z",
    "2026-11-16T05:00:00Z"
)]
#[case::month(
    BarAggregation::Month,
    "2026-11-01T04:00:00Z",
    "2026-12-01T05:00:00Z",
    "2027-01-01T05:00:00Z"
)]
#[case::year(
    BarAggregation::Year,
    "2027-01-01T05:00:00Z",
    "2028-01-01T05:00:00Z",
    "2029-01-01T05:00:00Z"
)]
#[case::hour(
    BarAggregation::Hour,
    "2026-10-30T16:00:00Z",
    "2026-10-30T17:00:00Z",
    "2026-10-30T18:00:00Z"
)]
fn test_time_bar_restarted_timer_ignores_previous_registration_event(
    equity_aapl: Equity,
    #[case] aggregation: BarAggregation,
    #[case] first: &str,
    #[case] following: &str,
    #[case] after_restart: &str,
    #[values(true, false)] stop_before_restart: bool,
) {
    let bar_type = BarType::new(
        equity_aapl.id,
        BarSpecification::new(1, aggregation, PriceType::Last),
        AggregationSource::Internal,
    );

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let now = UnixNanos::from("2026-10-30T16:00:00Z".parse::<jiff::Timestamp>().unwrap());
    let first = utc_nanos(first);
    let following = utc_nanos(following);
    let after_restart = utc_nanos(after_restart);
    clock.borrow_mut().set_time(now);
    let (handler, record) = recording_handler();

    let aggregator = TimeBarAggregator::new(
        bar_type,
        equity_aapl.price_precision,
        equity_aapl.size_precision(),
        Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
        record,
        true,
        false,
        BarIntervalType::LeftOpen,
        None,
        get_timezone("America/New_York").unwrap(),
        0,
        false,
    );

    let rc: Rc<RefCell<Box<dyn BarAggregator>>> = Rc::new(RefCell::new(Box::new(aggregator)));
    let timer_name = format!("TIME_BAR_{bar_type}");
    rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));
    assert_eq!(clock.borrow().next_time_ns(&timer_name), Some(first));
    let events = clock.borrow_mut().advance_time(first, true);
    let callbacks = clock.borrow().match_handlers(events);

    if stop_before_restart {
        rc.borrow_mut().stop();
    }

    clock
        .borrow_mut()
        .set_time(following + DurationNanos::new(1));
    rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));
    assert_eq!(
        clock.borrow().next_time_ns(&timer_name),
        Some(after_restart)
    );
    rc.borrow_mut().update(
        Price::from("103.25"),
        Quantity::from(2),
        following + DurationNanos::new(1),
    );

    {
        let _aggregator = rc.borrow_mut();

        for callback in callbacks {
            callback.callback.call(callback.event);
        }
    }

    assert_eq!(*handler.lock(), Vec::<Bar>::new());
    assert_eq!(clock.borrow().timer_count(), 1);
    assert_eq!(
        clock.borrow().next_time_ns(&timer_name),
        Some(after_restart)
    );
    let events = clock.borrow_mut().advance_time(after_restart, true);
    let callbacks = clock.borrow().match_handlers(events);
    for callback in callbacks {
        callback.callback.call(callback.event);
    }

    assert_eq!(
        *handler.lock(),
        vec![Bar::new(
            bar_type,
            Price::from("103.25"),
            Price::from("103.25"),
            Price::from("103.25"),
            Price::from("103.25"),
            Quantity::from(2),
            following,
            after_restart,
        )]
    );
}

#[rstest]
fn test_time_bar_aggregator_stop_clears_timer_and_allows_restart(equity_aapl: Equity) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_spec = BarSpecification::new(1, BarAggregation::Second, PriceType::Last);
    let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
    let timer_name = format!("TIME_BAR_{bar_type}");
    let clock = Rc::new(RefCell::new(VirtualClock::new()));

    let aggregator = TimeBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
        |_bar: Bar| {},
        true,
        false,
        BarIntervalType::LeftOpen,
        None,
        TimeZone::UTC,
        15,
        false,
    );

    let boxed: Box<dyn BarAggregator> = Box::new(aggregator);
    let rc = Rc::new(RefCell::new(boxed));

    rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));
    assert_eq!(clock.borrow().timer_names(), vec![timer_name.as_str()]);

    rc.borrow_mut().stop();
    assert!(clock.borrow().timer_names().is_empty());

    rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));
    assert_eq!(clock.borrow().timer_names(), vec![timer_name.as_str()]);
}

#[rstest]
fn test_composite_time_bar_aggregator_uses_standard_timer_name(equity_aapl: Equity) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_type = BarType::new_composite(
        instrument.id(),
        BarSpecification::new(5, BarAggregation::Minute, PriceType::Last),
        AggregationSource::Internal,
        1,
        BarAggregation::Minute,
        AggregationSource::External,
    );
    let clock = Rc::new(RefCell::new(VirtualClock::new()));

    let aggregator = TimeBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
        |_: Bar| {},
        false,
        true,
        BarIntervalType::LeftOpen,
        None,
        TimeZone::UTC,
        0,
        false,
    );

    let boxed: Box<dyn BarAggregator> = Box::new(aggregator);
    let rc = Rc::new(RefCell::new(boxed));
    rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));

    let expected = format!("TIME_BAR_{}", bar_type.standard());
    assert_eq!(clock.borrow().timer_names(), vec![expected.as_str()]);
}

#[rstest]
fn test_time_bar_aggregator_accepts_interval_above_i64_nanos(equity_aapl: Equity) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_spec = BarSpecification::new(106_752, BarAggregation::Day, PriceType::Last);
    let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
    let interval_ns = get_bar_interval_ns(&bar_type);
    let timer_name = format!("TIME_BAR_{bar_type}");
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock.borrow_mut().set_time(UnixNanos::from(1));

    let aggregator = TimeBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
        |_bar: Bar| {},
        true,
        false,
        BarIntervalType::LeftOpen,
        None,
        TimeZone::UTC,
        0,
        false,
    );

    let boxed: Box<dyn BarAggregator> = Box::new(aggregator);
    let rc = Rc::new(RefCell::new(boxed));

    rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));

    assert_eq!(
        clock.borrow().next_time_ns(&timer_name),
        UnixNanos::from(1).checked_add(interval_ns)
    );
}

#[rstest]
fn test_time_bar_aggregator_builds_at_interval(equity_aapl: Equity) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    // One second bars
    let bar_spec = BarSpecification::new(1, BarAggregation::Second, PriceType::Last);
    let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
    let (handler, record) = recording_handler();
    let clock = Rc::new(RefCell::new(VirtualClock::new()));

    let mut aggregator = TimeBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
        record,
        true,  // build_with_no_updates
        false, // timestamp_on_close
        BarIntervalType::LeftOpen,
        None, // time_bars_origin_offset
        TimeZone::UTC,
        15,    // bar_build_delay
        false, // skip_first_non_full_bar
    );

    aggregator.update(
        Price::from("100.00"),
        Quantity::from(1),
        UnixNanos::default(),
    );

    let next_sec = UnixNanos::from(1_000_000_000);
    clock.borrow_mut().set_time(next_sec);

    let event = TimeEvent::new(
        Ustr::from("1-SECOND-LAST"),
        UUID4::new(),
        next_sec,
        next_sec,
    );

    aggregator.build_bar(&event);

    let handler_guard = handler.lock();
    assert_eq!(handler_guard.len(), 1);
    let bar = handler_guard.first().unwrap();
    assert_eq!(bar.ts_event, UnixNanos::default());
    assert_eq!(bar.ts_init, next_sec);
}

#[rstest]
fn test_time_bar_aggregator_updates_applied_skips_stale_update(equity_aapl: Equity) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_spec = BarSpecification::new(1, BarAggregation::Second, PriceType::Last);
    let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
    let (_, record) = recording_handler();
    let clock = Rc::new(RefCell::new(VirtualClock::new()));

    let mut aggregator = TimeBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
        record,
        true,  // build_with_no_updates
        false, // timestamp_on_close
        BarIntervalType::LeftOpen,
        None, // time_bars_origin_offset
        TimeZone::UTC,
        15,    // bar_build_delay
        false, // skip_first_non_full_bar
    );

    aggregator.update(
        Price::from("100.00"),
        Quantity::from(1),
        UnixNanos::from(2_000),
    );
    aggregator.update(
        Price::from("101.00"),
        Quantity::from(1),
        UnixNanos::from(1_000),
    );

    assert_eq!(BarAggregator::updates_applied(&aggregator), 1);
}

#[rstest]
fn test_time_bar_aggregator_timestamps_consecutive_closes(
    equity_aapl: Equity,
    #[values(BarIntervalType::LeftOpen, BarIntervalType::RightOpen)] interval: BarIntervalType,
) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_spec = BarSpecification::new(1, BarAggregation::Second, PriceType::Last);
    let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
    let (handler, record) = recording_handler();
    let clock = Rc::new(RefCell::new(VirtualClock::new()));

    let mut aggregator = TimeBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
        record,
        true, // build_with_no_updates
        true, // timestamp_on_close
        interval,
        None,
        TimeZone::UTC,
        15,
        false, // skip_first_non_full_bar
    );

    let first = UnixNanos::from(1_000_000_000);
    let second = UnixNanos::from(2_000_000_000);
    let price1 = Price::from("100.00");
    let price2 = Price::from("101.00");
    let size = Quantity::from(1);
    for (price, start, end) in [
        (price1, UnixNanos::default(), first),
        (price2, first, second),
    ] {
        aggregator.update(price, size, start);
        clock.borrow_mut().set_time(end);
        let event = TimeEvent::new(Ustr::from("1-SECOND-LAST"), UUID4::new(), end, end);
        aggregator.build_bar(&event);
    }

    assert_eq!(
        *handler.lock(),
        [
            Bar::new(bar_type, price1, price1, price1, price1, size, first, first),
            Bar::new(
                bar_type, price2, price2, price2, price2, size, second, second
            ),
        ]
    );
}

#[rstest]
fn test_time_bar_aggregator_empty_interval_needs_previous_close(
    equity_aapl: Equity,
    #[values(false, true)] build_with_no_updates: bool,
) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_spec = BarSpecification::new(1, BarAggregation::Second, PriceType::Last);
    let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
    let (handler, record) = recording_handler();
    let clock = Rc::new(RefCell::new(VirtualClock::new()));

    let mut aggregator = TimeBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
        record,
        build_with_no_updates,
        true, // timestamp_on_close
        BarIntervalType::LeftOpen,
        None,
        TimeZone::UTC,
        15,
        false, // skip_first_non_full_bar
    );

    let first = UnixNanos::from(1_000_000_000);
    let second = UnixNanos::from(2_000_000_000);
    let third = UnixNanos::from(3_000_000_000);

    let close = |aggregator: &mut TimeBarAggregator, ts| {
        clock.borrow_mut().set_time(ts);
        let event = TimeEvent::new(Ustr::from("1-SECOND-LAST"), UUID4::new(), ts, ts);
        aggregator.build_bar(&event);
    };

    close(&mut aggregator, first);
    assert!(handler.lock().is_empty());
    let price = Price::from("100.00");
    let size = Quantity::from(1);
    aggregator.update(price, size, UnixNanos::from(1_500_000_000));
    close(&mut aggregator, second);
    close(&mut aggregator, third);

    let mut expected = vec![Bar::new(
        bar_type, price, price, price, price, size, second, second,
    )];

    if build_with_no_updates {
        let empty = Bar::new(
            bar_type,
            price,
            price,
            price,
            price,
            Quantity::zero(0),
            third,
            third,
        );

        expected.push(empty);
    }

    assert_eq!(*handler.lock(), expected);
}

#[rstest]
fn test_time_bar_aggregator_respects_timestamp_on_close(
    equity_aapl: Equity,
    #[values(BarIntervalType::LeftOpen, BarIntervalType::RightOpen)] interval: BarIntervalType,
    #[values(false, true)] timestamp_on_close: bool,
    #[values(0, 15)] build_delay: u64,
) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_spec = BarSpecification::new(1, BarAggregation::Second, PriceType::Last);
    let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let (handler, record) = recording_handler();

    let delay = DurationNanos::from_micros(build_delay);
    let open = UnixNanos::from(1_000_000_000) + delay;
    let close = UnixNanos::from(2_000_000_000) + delay;
    let ts_trade = UnixNanos::from(1_500_000_000);
    clock.borrow_mut().set_time(ts_trade);

    let aggregator = TimeBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
        record,
        true, // build_with_no_updates
        timestamp_on_close,
        interval,
        None,
        TimeZone::UTC,
        build_delay,
        false, // skip_first_non_full_bar
    );

    let boxed: Box<dyn BarAggregator> = Box::new(aggregator);
    let rc = Rc::new(RefCell::new(boxed));
    rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));
    let price = Price::from("100.00");
    let size = Quantity::from(1);
    rc.borrow_mut().update(price, size, ts_trade);
    let forming = rc.borrow().bar_forming();
    advance_and_fire(&clock, close);

    let ts_event = if timestamp_on_close { close } else { open };
    let expected = Bar::new(bar_type, price, price, price, price, size, ts_event, close);
    assert_eq!(forming, Some(expected));
    assert_eq!(*handler.lock(), vec![expected]);
}

#[rstest]
fn test_time_bar_right_open_ts_event_after_interval_without_updates(equity_aapl: Equity) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_spec = BarSpecification::new(1, BarAggregation::Minute, PriceType::Last);
    // A start time of 0 means "now" to the clock, so offset from a real date
    let secs = |s: u64| UnixNanos::from(JAN_15_2024 + s * 1_000_000_000);
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock.borrow_mut().set_time(secs(30));
    let (rc, handler) = start_time_bar_aggregator(
        &instrument,
        bar_spec,
        &clock,
        false,                      // build_with_no_updates
        BarIntervalType::RightOpen, // ts_event = interval open
    );

    rc.borrow_mut()
        .update(Price::from("100.00"), Quantity::from(1), secs(40));
    advance_and_fire(&clock, secs(60));

    // No updates in [60s, 120s)
    advance_and_fire(&clock, secs(120));

    rc.borrow_mut()
        .update(Price::from("101.00"), Quantity::from(1), secs(130));
    advance_and_fire(&clock, secs(180));

    let bars = handler.lock();
    assert_eq!(bars.len(), 2);
    assert_eq!(bars[0].ts_event, secs(0));
    assert_eq!(bars[0].ts_init, secs(60));
    assert_eq!(bars[1].close, Price::from("101.00"));
    assert_eq!(bars[1].ts_event, secs(120));
    assert_eq!(bars[1].ts_init, secs(180));
}

#[rstest]
fn test_time_bar_build_delay_shifts_first_close(
    equity_aapl: Equity,
    #[values(false, true)] skip_first_non_full_bar: bool,
) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_spec = BarSpecification::new(1, BarAggregation::Second, PriceType::Last);
    let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
    let (handler, record) = recording_handler();
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock.borrow_mut().set_time(UnixNanos::from(2_000_000_000));

    let aggregator = TimeBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
        record,
        false,
        false,
        BarIntervalType::LeftOpen,
        None,
        TimeZone::UTC,
        100,
        skip_first_non_full_bar,
    );

    let boxed: Box<dyn BarAggregator> = Box::new(aggregator);
    let rc = Rc::new(RefCell::new(boxed));
    rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));

    let first = Price::from("99.00");
    let middle = Price::from("100.00");
    let next = Price::from("101.00");
    let size = Quantity::from(1);
    rc.borrow_mut().update(first, size, 2_000_000_000.into());
    rc.borrow_mut().update(middle, size, 2_500_000_000.into());
    advance_and_fire(&clock, 3_000_100_000.into());
    rc.borrow_mut().update(next, size, 3_500_000_000.into());
    advance_and_fire(&clock, 4_000_100_000.into());

    let mut expected = Vec::new();
    if !skip_first_non_full_bar {
        expected.push(Bar::new(
            bar_type,
            first,
            middle,
            first,
            middle,
            Quantity::from(2),
            2_000_100_000.into(),
            3_000_100_000.into(),
        ));
    }

    expected.push(Bar::new(
        bar_type,
        next,
        next,
        next,
        next,
        size,
        3_000_100_000.into(),
        4_000_100_000.into(),
    ));
    assert_eq!(*handler.lock(), expected);
}

#[rstest]
#[case(BarIntervalType::LeftOpen)]
#[case(BarIntervalType::RightOpen)]
fn test_time_bar_skip_first_non_full_bar_noop_on_boundary(
    equity_aapl: Equity,
    #[case] interval_type: BarIntervalType,
) {
    // When the clock sits on a bar boundary, fire_immediately=true and
    // first_close_ns equals that boundary. Every subsequent bar closes
    // strictly after first_close_ns, so skip_first_non_full_bar never
    // triggers and both bars emit.
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_spec = BarSpecification::new(1, BarAggregation::Second, PriceType::Last);
    let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
    let (handler, record) = recording_handler();
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock.borrow_mut().set_time(UnixNanos::from(1_000_000_000));
    let event_name = Ustr::from(&format!("TIME_BAR_{bar_type}"));

    let aggregator = TimeBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        clock,
        record,
        false,
        false,
        interval_type,
        None,
        TimeZone::UTC,
        0,
        true, // skip_first_non_full_bar
    );

    let boxed: Box<dyn BarAggregator> = Box::new(aggregator);
    let rc = Rc::new(RefCell::new(boxed));
    rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));

    rc.borrow_mut().update(
        Price::from("100.00"),
        Quantity::from(1),
        UnixNanos::from(1_000_000_000),
    );
    rc.borrow_mut().build_bar(&TimeEvent::new(
        event_name,
        UUID4::new(),
        UnixNanos::from(2_000_000_000),
        UnixNanos::from(2_000_000_000),
    ));
    rc.borrow_mut().update(
        Price::from("101.00"),
        Quantity::from(1),
        UnixNanos::from(2_500_000_000),
    );
    rc.borrow_mut().build_bar(&TimeEvent::new(
        event_name,
        UUID4::new(),
        UnixNanos::from(3_000_000_000),
        UnixNanos::from(3_000_000_000),
    ));

    let bars = handler.lock();
    assert_eq!(bars.len(), 2);
    assert_eq!(bars[0].close, Price::from("100.00"));
    assert_eq!(bars[1].close, Price::from("101.00"));
}

#[rstest]
#[case(BarIntervalType::LeftOpen)]
#[case(BarIntervalType::RightOpen)]
fn test_time_bar_skip_first_non_full_bar_drops_partial_bar(
    equity_aapl: Equity,
    #[case] interval_type: BarIntervalType,
) {
    // When the clock starts past a boundary (mid-interval), first_close_ns
    // is the upcoming boundary. The bar closing at first_close_ns is partial,
    // so skip_first_non_full_bar drops it; subsequent full bars emit.
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_spec = BarSpecification::new(1, BarAggregation::Second, PriceType::Last);
    let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
    let (handler, record) = recording_handler();
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock.borrow_mut().set_time(UnixNanos::from(1_500_000_000));
    let event_name = Ustr::from(&format!("TIME_BAR_{bar_type}"));

    let aggregator = TimeBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        clock,
        record,
        false,
        false,
        interval_type,
        None,
        TimeZone::UTC,
        0,
        true, // skip_first_non_full_bar
    );

    let boxed: Box<dyn BarAggregator> = Box::new(aggregator);
    let rc = Rc::new(RefCell::new(boxed));
    rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));

    rc.borrow_mut().update(
        Price::from("100.00"),
        Quantity::from(1),
        UnixNanos::from(1_500_000_000),
    );
    let forming = rc.borrow().bar_forming();
    rc.borrow_mut().build_bar(&TimeEvent::new(
        event_name,
        UUID4::new(),
        UnixNanos::from(2_000_000_000),
        UnixNanos::from(2_000_000_000),
    ));
    rc.borrow_mut().update(
        Price::from("101.00"),
        Quantity::from(1),
        UnixNanos::from(2_500_000_000),
    );
    rc.borrow_mut().build_bar(&TimeEvent::new(
        event_name,
        UUID4::new(),
        UnixNanos::from(3_000_000_000),
        UnixNanos::from(3_000_000_000),
    ));

    let bars = handler.lock();
    let price = Price::from("100.00");
    assert_eq!(
        forming,
        Some(Bar::new(
            bar_type,
            price,
            price,
            price,
            price,
            Quantity::from(1),
            1_000_000_000.into(),
            2_000_000_000.into()
        ))
    );
    assert_eq!(bars.len(), 1);
    assert_eq!(bars[0].close, Price::from("101.00"));
}

#[rstest]
fn test_time_bar_skip_first_non_full_bar_then_empty_interval_builds_flat_bar(equity_aapl: Equity) {
    // The skipped partial bar's close seeds the flat bar for the following empty interval
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_spec = BarSpecification::new(1, BarAggregation::Second, PriceType::Last);
    let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
    let (handler, record) = recording_handler();
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock.borrow_mut().set_time(UnixNanos::from(1_500_000_000));
    let event_name = Ustr::from(&format!("TIME_BAR_{bar_type}"));

    let aggregator = TimeBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        clock,
        record,
        true, // build_with_no_updates
        true, // timestamp_on_close
        BarIntervalType::LeftOpen,
        None,
        TimeZone::UTC,
        0,
        true, // skip_first_non_full_bar
    );

    let boxed: Box<dyn BarAggregator> = Box::new(aggregator);
    let rc = Rc::new(RefCell::new(boxed));
    rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));

    rc.borrow_mut().update(
        Price::from("100.00"),
        Quantity::from(1),
        UnixNanos::from(1_500_000_000),
    );
    rc.borrow_mut().build_bar(&TimeEvent::new(
        event_name,
        UUID4::new(),
        UnixNanos::from(2_000_000_000),
        UnixNanos::from(2_000_000_000),
    ));
    rc.borrow_mut().build_bar(&TimeEvent::new(
        event_name,
        UUID4::new(),
        UnixNanos::from(3_000_000_000),
        UnixNanos::from(3_000_000_000),
    ));

    let bars = handler.lock();
    assert_eq!(bars.len(), 1);
    assert_eq!(bars[0].open, Price::from("100.00"));
    assert_eq!(bars[0].high, Price::from("100.00"));
    assert_eq!(bars[0].low, Price::from("100.00"));
    assert_eq!(bars[0].close, Price::from("100.00"));
    assert_eq!(bars[0].volume, Quantity::from(0));
    assert_eq!(bars[0].ts_event, UnixNanos::from(3_000_000_000));
    assert_eq!(bars[0].ts_init, UnixNanos::from(3_000_000_000));
}

#[rstest]
fn test_time_bar_skip_first_non_full_bar_skips_every_call_before_first_close(equity_aapl: Equity) {
    // The flag must remain set across every build_and_send call whose
    // ts_init <= first_close_ns, and only flip once a bar actually emits.
    // Catches a mutation that flips skip_first_non_full_bar early.
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_spec = BarSpecification::new(10, BarAggregation::Second, PriceType::Last);
    let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
    let (handler, record) = recording_handler();
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock.borrow_mut().set_time(UnixNanos::from(5_000_000_000));
    let event_name = Ustr::from(&format!("TIME_BAR_{bar_type}"));

    let aggregator = TimeBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        clock,
        record,
        false,
        false,
        BarIntervalType::LeftOpen,
        None,
        TimeZone::UTC,
        0,
        true, // skip_first_non_full_bar
    );

    let boxed: Box<dyn BarAggregator> = Box::new(aggregator);
    let rc = Rc::new(RefCell::new(boxed));
    rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));

    // first_close_ns is 10_000_000_000 (first 10s boundary after start).
    // Drive three build_bar calls at ts <= first_close_ns, each preceded by a
    // distinct update. Every one of them must be skipped.
    for (price, update_ts, event_ts) in [
        ("100.00", 5_500_000_000_u64, 7_000_000_000_u64),
        ("101.00", 7_500_000_000_u64, 8_000_000_000_u64),
        ("102.00", 9_000_000_000_u64, 10_000_000_000_u64),
    ] {
        rc.borrow_mut().update(
            Price::from(price),
            Quantity::from(1),
            UnixNanos::from(update_ts),
        );
        rc.borrow_mut().build_bar(&TimeEvent::new(
            event_name,
            UUID4::new(),
            UnixNanos::from(event_ts),
            UnixNanos::from(event_ts),
        ));
    }

    // Final update + build past first_close_ns emits for the first time.
    rc.borrow_mut().update(
        Price::from("103.00"),
        Quantity::from(1),
        UnixNanos::from(10_500_000_000),
    );
    rc.borrow_mut().build_bar(&TimeEvent::new(
        event_name,
        UUID4::new(),
        UnixNanos::from(11_000_000_000),
        UnixNanos::from(11_000_000_000),
    ));

    let bars = handler.lock();
    assert_eq!(bars.len(), 1);
    assert_eq!(bars[0].close, Price::from("103.00"));
}

#[rstest]
#[case::day(
    BarAggregation::Day,
    "America/New_York",
    "2026-11-02T05:00:00Z",
    "2026-10-31T04:00:00Z"
)]
#[case::week(
    BarAggregation::Week,
    "America/New_York",
    "2026-11-09T05:00:00Z",
    "2026-10-26T04:00:00Z"
)]
#[case::year(
    BarAggregation::Year,
    "UTC",
    "2026-01-01T00:00:00Z",
    "2024-01-01T00:00:00Z"
)]
fn test_time_bar_calendar_first_open_spans_full_step(
    equity_aapl: Equity,
    #[case] aggregation: BarAggregation,
    #[case] zone: &str,
    #[case] now: &str,
    #[case] previous_open: &str,
) {
    let bar_type = BarType::new(
        equity_aapl.id,
        BarSpecification::new(2, aggregation, PriceType::Last),
        AggregationSource::Internal,
    );

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let now = utc_nanos(now);
    clock.borrow_mut().set_time(now);
    let (handler, record) = recording_handler();

    let agg = TimeBarAggregator::new(
        bar_type,
        equity_aapl.price_precision,
        equity_aapl.size_precision(),
        Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
        record,
        true,
        false,
        BarIntervalType::LeftOpen,
        None,
        get_timezone(zone).unwrap(),
        0,
        false,
    );

    let rc: Rc<RefCell<Box<dyn BarAggregator>>> = Rc::new(RefCell::new(Box::new(agg)));
    rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));
    rc.borrow_mut()
        .update(Price::from("103.25"), Quantity::from(2), now);
    advance_and_fire(&clock, now);

    assert_eq!(
        *handler.lock(),
        vec![Bar::new(
            bar_type,
            Price::from("103.25"),
            Price::from("103.25"),
            Price::from("103.25"),
            Price::from("103.25"),
            Quantity::from(2),
            utc_nanos(previous_open),
            now
        )]
    );
}

#[rstest]
#[case(
    BarAggregation::Month,
    1_735_689_600_000_000_000_u64,
    1_733_011_200_000_000_000_u64
)]
#[case(
    BarAggregation::Year,
    1_735_689_600_000_000_000_u64,
    1_704_067_200_000_000_000_u64
)]
fn test_time_bar_fire_immediately_month_year_stored_open_points_to_previous_period(
    equity_aapl: Equity,
    #[case] aggregation: BarAggregation,
    #[case] start_ns: u64,
    #[case] expected_stored_open_ns: u64,
) {
    // When the clock is exactly on a month/year boundary, fire_immediately=true.
    // stored_open_ns must resolve to one step before start_time (close_time - step)
    // so the first bar's open timestamp marks the true start of the in-progress interval.
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_spec = BarSpecification::new(1, aggregation, PriceType::Last);
    let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
    let (handler, record) = recording_handler();
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock.borrow_mut().set_time(UnixNanos::from(start_ns));

    let aggregator = TimeBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
        record,
        false,
        false,
        BarIntervalType::RightOpen, // ts_event = stored_open_ns
        None,
        TimeZone::UTC,
        0,
        false, // skip_first_non_full_bar
    );

    let boxed: Box<dyn BarAggregator> = Box::new(aggregator);
    let rc = Rc::new(RefCell::new(boxed));
    rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));

    rc.borrow_mut().update(
        Price::from("100.00"),
        Quantity::from(1),
        UnixNanos::from(start_ns - 1),
    );
    advance_and_fire(&clock, start_ns.into());

    let bars = handler.lock();
    assert_eq!(bars.len(), 1);
    assert_eq!(bars[0].ts_event, UnixNanos::from(expected_stored_open_ns));
    assert_eq!(bars[0].ts_init, UnixNanos::from(start_ns));
}

#[rstest]
fn test_time_bar_month_timer_continues_without_updates(equity_aapl: Equity) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_spec = BarSpecification::new(1, BarAggregation::Month, PriceType::Last);
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock.borrow_mut().set_time(UnixNanos::from(JAN_15_2024));
    let (rc, handler) = start_time_bar_aggregator(
        &instrument,
        bar_spec,
        &clock,
        false, // build_with_no_updates
        BarIntervalType::LeftOpen,
    );
    let timer_name = format!("TIME_BAR_{}", rc.borrow().bar_type());

    rc.borrow_mut().update(
        Price::from("100.00"),
        Quantity::from(1),
        UnixNanos::from(JAN_20_2024),
    );
    advance_and_fire(&clock, UnixNanos::from(FEB_01_2024));
    assert_eq!(handler.lock().len(), 1);

    // February has no updates, so no bar is built at March 1
    advance_and_fire(&clock, UnixNanos::from(MAR_01_2024));
    assert_eq!(handler.lock().len(), 1);
    let next_close = clock.borrow().next_time_ns(&timer_name);

    rc.borrow_mut().update(
        Price::from("101.00"),
        Quantity::from(1),
        UnixNanos::from(MAR_10_2024),
    );
    advance_and_fire(&clock, UnixNanos::from(APR_01_2024));

    let bars = handler.lock();
    assert_eq!(bars.len(), 2);
    assert_eq!(bars[1].close, Price::from("101.00"));
    assert_eq!(bars[1].ts_event, UnixNanos::from(MAR_01_2024));
    assert_eq!(bars[1].ts_init, UnixNanos::from(APR_01_2024));
    assert_eq!(next_close, Some(UnixNanos::from(APR_01_2024)));
}

#[rstest]
fn test_time_bar_month_timer_continues_without_initial_data(equity_aapl: Equity) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_spec = BarSpecification::new(1, BarAggregation::Month, PriceType::Last);
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock.borrow_mut().set_time(UnixNanos::from(JAN_15_2024));
    let (rc, handler) = start_time_bar_aggregator(
        &instrument,
        bar_spec,
        &clock,
        true, // build_with_no_updates
        BarIntervalType::LeftOpen,
    );
    let timer_name = format!("TIME_BAR_{}", rc.borrow().bar_type());

    // No data before the first close, so the builder is not initialized
    advance_and_fire(&clock, UnixNanos::from(FEB_01_2024));
    assert_eq!(handler.lock().len(), 0);
    let next_close = clock.borrow().next_time_ns(&timer_name);

    rc.borrow_mut().update(
        Price::from("100.00"),
        Quantity::from(1),
        UnixNanos::from(FEB_10_2024),
    );
    advance_and_fire(&clock, UnixNanos::from(MAR_01_2024));

    let bars = handler.lock();
    assert_eq!(bars.len(), 1);
    assert_eq!(bars[0].close, Price::from("100.00"));
    assert_eq!(bars[0].ts_event, UnixNanos::from(FEB_01_2024));
    assert_eq!(bars[0].ts_init, UnixNanos::from(MAR_01_2024));
    assert_eq!(next_close, Some(UnixNanos::from(MAR_01_2024)));
}

#[rstest]
#[case::utc_day(
    BarAggregation::Day, "UTC", "2024-01-15T12:00:00Z",
    ["2024-01-15T00:00:00Z", "2024-01-16T00:00:00Z", "2024-01-17T00:00:00Z", "2024-01-18T00:00:00Z"],
    "2024-01-19T00:00:00Z",
)]
#[case::utc_month(
    BarAggregation::Month, "UTC", "2024-01-15T12:00:00Z",
    ["2024-01-01T00:00:00Z", "2024-02-01T00:00:00Z", "2024-03-01T00:00:00Z", "2024-04-01T00:00:00Z"],
    "2024-05-01T00:00:00Z",
)]
#[case::utc_year(
    BarAggregation::Year, "UTC", "2024-01-15T12:00:00Z",
    ["2024-01-01T00:00:00Z", "2025-01-01T00:00:00Z", "2026-01-01T00:00:00Z", "2027-01-01T00:00:00Z"],
    "2028-01-01T00:00:00Z",
)]
#[case::new_york_day_across_fall_back(
    BarAggregation::Day, "America/New_York", "2026-10-30T16:00:00Z",
    ["2026-10-30T04:00:00Z", "2026-10-31T04:00:00Z", "2026-11-01T04:00:00Z", "2026-11-02T05:00:00Z"],
    "2026-11-03T05:00:00Z",
)]
#[case::new_york_month_across_fall_back(
    BarAggregation::Month, "America/New_York", "2026-10-15T16:00:00Z",
    ["2026-10-01T04:00:00Z", "2026-11-01T04:00:00Z", "2026-12-01T05:00:00Z", "2027-01-01T05:00:00Z"],
    "2027-02-01T05:00:00Z",
)]
fn test_time_bar_calendar_periods_all_close_in_one_advance(
    equity_aapl: Equity,
    #[case] aggregation: BarAggregation,
    #[case] zone: &str,
    #[case] now: &str,
    #[case] boundaries: [&str; 4],
    #[case] expected_next_close: &str,
) {
    let bar_type = BarType::new(
        equity_aapl.id(),
        BarSpecification::new(1, aggregation, PriceType::Last),
        AggregationSource::Internal,
    );

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock.borrow_mut().set_time(utc_nanos(now));
    let (bars, record) = recording_handler();

    let aggregator = TimeBarAggregator::new(
        bar_type,
        equity_aapl.price_precision(),
        equity_aapl.size_precision(),
        Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
        record,
        true,
        false,
        BarIntervalType::LeftOpen,
        None,
        get_timezone(zone).unwrap(),
        0,
        false,
    );

    let rc: Rc<RefCell<Box<dyn BarAggregator>>> = Rc::new(RefCell::new(Box::new(aggregator)));
    rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));
    let timer_name = format!("TIME_BAR_{bar_type}");

    for (i, price) in ["100.00", "103.00", "99.00", "101.00"]
        .into_iter()
        .enumerate()
    {
        rc.borrow_mut().update(
            Price::from(price),
            Quantity::from(2),
            utc_nanos(now) + DurationNanos::from_secs(i as u64),
        );
    }

    advance_and_fire(&clock, utc_nanos(boundaries[3]));

    let close = Price::from("101.00");

    let expected = [
        Bar::new(
            bar_type,
            Price::from("100.00"),
            Price::from("103.00"),
            Price::from("99.00"),
            close,
            Quantity::from(8),
            utc_nanos(boundaries[0]),
            utc_nanos(boundaries[1]),
        ),
        Bar::new(
            bar_type,
            close,
            close,
            close,
            close,
            Quantity::zero(equity_aapl.size_precision()),
            utc_nanos(boundaries[1]),
            utc_nanos(boundaries[2]),
        ),
        Bar::new(
            bar_type,
            close,
            close,
            close,
            close,
            Quantity::zero(equity_aapl.size_precision()),
            utc_nanos(boundaries[2]),
            utc_nanos(boundaries[3]),
        ),
    ];

    assert_eq!(*bars.lock(), expected);
    assert_eq!(
        clock.borrow().next_time_ns(&timer_name),
        Some(utc_nanos(expected_next_close))
    );
}

#[rstest]
fn test_time_bar_calendar_callback_catches_up_skipped_close(equity_aapl: Equity) {
    let start = utc_nanos("2026-10-30T16:00:00Z");

    let boundaries = [
        utc_nanos("2026-10-30T04:00:00Z"),
        utc_nanos("2026-10-31T04:00:00Z"),
        utc_nanos("2026-11-01T04:00:00Z"),
        utc_nanos("2026-11-02T05:00:00Z"),
    ];

    let bar_type = BarType::new(
        equity_aapl.id(),
        BarSpecification::new(1, BarAggregation::Day, PriceType::Last),
        AggregationSource::Internal,
    );

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock.borrow_mut().set_time(start);
    let (bars, record) = recording_handler();

    let aggregator = TimeBarAggregator::new(
        bar_type,
        equity_aapl.price_precision(),
        equity_aapl.size_precision(),
        Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
        record,
        true,
        false,
        BarIntervalType::LeftOpen,
        None,
        get_timezone("America/New_York").unwrap(),
        0,
        false,
    );

    let rc: Rc<RefCell<Box<dyn BarAggregator>>> = Rc::new(RefCell::new(Box::new(aggregator)));
    rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));
    let open = Price::from("100.00");
    let high = Price::from("103.00");
    let low = Price::from("99.00");
    let close = Price::from("101.00");
    for (i, price) in [open, high, low, close].into_iter().enumerate() {
        rc.borrow_mut().update(
            price,
            Quantity::from(2),
            start + DurationNanos::from_secs(i as u64),
        );
    }

    let events = clock.borrow_mut().advance_time(boundaries[3], true);
    let [first, _, third]: [_; 3] = clock.borrow().match_handlers(events).try_into().unwrap();
    first.run();
    third.run();

    let expected = [
        Bar::new(
            bar_type,
            open,
            high,
            low,
            close,
            Quantity::from(8),
            boundaries[0],
            boundaries[1],
        ),
        Bar::new(
            bar_type,
            close,
            close,
            close,
            close,
            Quantity::from(0),
            boundaries[1],
            boundaries[2],
        ),
        Bar::new(
            bar_type,
            close,
            close,
            close,
            close,
            Quantity::from(0),
            boundaries[2],
            boundaries[3],
        ),
    ];

    assert_eq!(*bars.lock(), expected);
    let timer_name = format!("TIME_BAR_{bar_type}");
    assert_eq!(
        clock.borrow().next_time_ns(&timer_name),
        Some(utc_nanos("2026-11-03T05:00:00Z"))
    );
}

#[rstest]
fn test_time_bar_calendar_external_source_after_overdue_close(
    #[values(false, true)] build_with_no_updates: bool,
    #[values(false, true)] callback_runs_late: bool,
) {
    let close = UnixNanos::from(FEB_01_2024);
    let next_close = UnixNanos::from(MAR_01_2024);
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock.borrow_mut().set_time(UnixNanos::from(JAN_15_2024));
    let (rc, bars) = month_from_external_days(
        Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
        build_with_no_updates,
        false,
    );
    rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));
    update_external_day(&rc, "100.00", UnixNanos::from(JAN_20_2024));
    update_external_day(&rc, "101.00", close);

    let events = clock.borrow_mut().advance_time(close, true);
    let [overdue]: [_; 1] = clock.borrow().match_handlers(events).try_into().unwrap();
    update_external_day(&rc, "102.00", close + DurationNanos::from_days(1));

    if callback_runs_late {
        overdue.run();
    }

    update_external_day(&rc, "103.00", next_close);
    advance_and_fire(&clock, next_close);

    assert_eq!(
        *bars.lock(),
        [
            external_month("100.00", "101.00", 4, close),
            external_month("102.00", "103.00", 4, next_close),
        ]
    );
}

#[rstest]
fn test_time_bar_calendar_keeps_external_source_received_after_close() {
    let close = UnixNanos::from(FEB_01_2024);
    let next_close = UnixNanos::from(MAR_01_2024);
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock.borrow_mut().set_time(UnixNanos::from(JAN_15_2024));
    let (rc, bars) =
        month_from_external_days(Rc::clone(&clock) as Rc<RefCell<dyn Clock>>, true, false);
    rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));
    update_external_day(&rc, "100.00", UnixNanos::from(JAN_20_2024));
    advance_and_fire(&clock, close);
    update_external_day(&rc, "101.00", close);
    update_external_day(&rc, "102.00", next_close);
    advance_and_fire(&clock, next_close);

    assert_eq!(
        *bars.lock(),
        [
            external_month("100.00", "100.00", 2, close),
            external_month("101.00", "102.00", 4, next_close),
        ]
    );
}

#[cfg(feature = "defi")]
#[rstest]
#[case::ratio_tick(false, PriceType::Last, 3_500_000_000)]
#[case::ratio_bar(true, PriceType::Last, 3_500_000_000)]
#[case::ratio_bar_replaced_on_close(true, PriceType::Last, 2_000_000_000)]
#[case::mid_quote(false, PriceType::Mid, 3_500_000_000)]
fn test_historical_time_bar_closes_after_rejecting_native_precision(
    equity_aapl: Equity,
    #[case] completed_bar: bool,
    #[case] price_type: PriceType,
    #[case] rejected_ts: u64,
    #[values(17, 18)] precision: u8,
) {
    let id = equity_aapl.id();

    let bar_type = BarType::new(
        id,
        BarSpecification::new(1, BarAggregation::Second, price_type),
        AggregationSource::Internal,
    );

    let (handler, record) = recording_handler();
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));

    let mut aggregator = TimeBarAggregator::new(
        bar_type,
        16,
        0,
        Rc::clone(&clock),
        |_| {},
        false,
        true,
        BarIntervalType::LeftOpen,
        None,
        TimeZone::UTC,
        0,
        false,
    );

    aggregator.set_historical_mode(true, Box::new(record));
    let price = Price::from("100.0000000000000000");

    let expected = if price_type == PriceType::Last {
        aggregator.set_adjustment(Decimal::TWO, ContinuousFutureAdjustmentType::ForwardRatio);
        Price::from("200.0000000000000000")
    } else {
        price
    };

    let rc: Rc<RefCell<Box<dyn BarAggregator>>> = Rc::new(RefCell::new(Box::new(aggregator)));
    rc.borrow_mut().set_aggregator_weak(Rc::downgrade(&rc));
    let first = UnixNanos::from(1_500_000_000);
    let close = UnixNanos::from(2_000_000_000);
    let later = UnixNanos::from(rejected_ts);
    let rejected = Price::from_decimal_dp(123.into(), precision).unwrap();
    let volume = Quantity::from(4);

    rc.borrow_mut().update(price, volume, first);

    if price_type == PriceType::Mid {
        let quote = QuoteTick::new(id, rejected, rejected, volume, volume, later, later);
        rc.borrow_mut().handle_quote(quote);
    } else if completed_bar {
        let bar = Bar::new(
            bar_type, rejected, rejected, rejected, rejected, volume, later, later,
        );

        rc.borrow_mut().update_bar(bar, volume, later);
    } else {
        rc.borrow_mut().update(rejected, volume, later);
    }

    let (high, total_volume) = if later == close {
        assert!(handler.lock().is_empty());
        let replacement = Price::from("150.0000000000000000");
        let size = Quantity::from(6);

        let bar = Bar::new(
            bar_type,
            replacement,
            replacement,
            replacement,
            replacement,
            size,
            close,
            close,
        );

        rc.borrow_mut().update_bar(bar, size, close);
        (Price::from("300.0000000000000000"), Quantity::from(10))
    } else {
        rc.borrow_mut()
            .update(price, volume, UnixNanos::from(2_500_000_000));
        (expected, volume)
    };

    assert_eq!(clock.borrow().timestamp_ns(), later);
    assert_eq!(
        *handler.lock(),
        [Bar::new(
            bar_type,
            expected,
            high,
            expected,
            high,
            total_volume,
            close,
            close,
        )]
    );
}

#[rstest]
#[case::right_open(BarIntervalType::RightOpen, "100.00", 1)]
#[case::left_open(BarIntervalType::LeftOpen, "102.00", 3)]
fn test_time_bar_historical_boundary_waits_for_equal_timestamp_ticks(
    equity_aapl: Equity,
    #[case] interval: BarIntervalType,
    #[case] close: &str,
    #[case] volume: u64,
) {
    let bar_type = BarType::from(format!("{}-1-SECOND-LAST-INTERNAL", equity_aapl.id).as_str());
    let (handler, record) = recording_handler();
    let clock = Rc::new(RefCell::new(VirtualClock::new()));

    let mut agg = TimeBarAggregator::new(
        bar_type,
        2,
        0,
        clock,
        |_| {},
        true,
        true,
        interval,
        None,
        TimeZone::UTC,
        0,
        false,
    );

    agg.set_historical_mode(true, Box::new(record));
    let rc: Rc<RefCell<Box<dyn BarAggregator>>> = Rc::new(RefCell::new(Box::new(agg)));
    rc.borrow_mut().set_aggregator_weak(Rc::downgrade(&rc));

    for (ts, price) in [
        (10_500_000_000_u64, "100.00"),
        (11_000_000_000, "101.00"),
        (11_000_000_000, "102.00"),
        (10_750_000_000, "999.00"),
        (11_500_000_000, "103.00"),
    ] {
        rc.borrow_mut()
            .update(Price::from(price), Quantity::from(1), UnixNanos::from(ts));
    }

    let expected = Bar::new(
        bar_type,
        Price::from("100.00"),
        Price::from(close),
        Price::from("100.00"),
        Price::from(close),
        Quantity::from(volume),
        UnixNanos::from(11_000_000_000),
        UnixNanos::from(11_000_000_000),
    );

    assert_eq!(*handler.lock(), vec![expected]);
}

#[rstest]
fn test_time_bar_historical_prevents_bars_for_timer_before_last_data(equity_aapl: Equity) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_spec = BarSpecification::new(1, BarAggregation::Second, PriceType::Last);
    let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
    let (handler, record) = recording_handler();
    let clock = Rc::new(RefCell::new(VirtualClock::new()));

    let mut agg = TimeBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
        |_| {},
        true,
        true,
        BarIntervalType::LeftOpen,
        None,
        TimeZone::UTC,
        0,
        false,
    );

    agg.set_historical_mode(true, Box::new(record));
    agg.set_clock(clock);
    let boxed: Box<dyn BarAggregator> = Box::new(agg);
    let rc = Rc::new(RefCell::new(boxed));
    rc.borrow_mut().set_aggregator_weak(Rc::downgrade(&rc));

    let ts1 = UnixNanos::from(2_000_000_000);
    rc.borrow_mut()
        .update(Price::from("100.00"), Quantity::from(1), ts1);

    let ts2 = UnixNanos::from(3_000_000_000);
    rc.borrow_mut()
        .update(Price::from("101.00"), Quantity::from(1), ts2);

    let price = Price::from("100.00");
    assert_eq!(
        *handler.lock(),
        [Bar::new(
            bar_type,
            price,
            price,
            price,
            price,
            Quantity::from(1),
            ts1,
            ts1,
        )]
    );
}

#[rstest]
fn test_time_bar_historical_month_keeps_calendar_alignment_across_gap(equity_aapl: Equity) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_spec = BarSpecification::new(1, BarAggregation::Month, PriceType::Last);
    let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
    let (handler, record) = recording_handler();
    let clock = Rc::new(RefCell::new(VirtualClock::new()));

    let mut agg = TimeBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
        |_| {},
        true, // build_with_no_updates
        true, // timestamp_on_close
        BarIntervalType::LeftOpen,
        None,
        TimeZone::UTC,
        0,
        false,
    );

    agg.set_historical_mode(true, Box::new(record));
    agg.set_clock(clock);
    let boxed: Box<dyn BarAggregator> = Box::new(agg);
    let rc = Rc::new(RefCell::new(boxed));
    rc.borrow_mut().set_aggregator_weak(Rc::downgrade(&rc));

    for (price, ts) in [
        ("100.00", "2024-01-15T00:00:00Z"),
        ("101.00", "2024-02-01T00:00:00Z"),
        ("102.00", "2024-02-01T00:00:00Z"),
        ("103.00", "2024-04-01T00:00:00Z"),
        ("104.00", "2024-05-10T00:00:00Z"),
    ] {
        let ts = utc_nanos(ts);
        rc.borrow_mut()
            .update(Price::from(price), Quantity::from(1), ts);
    }

    let expected: Vec<_> = [
        ("100.00", "102.00", 3, "2024-02-01T00:00:00Z"),
        ("102.00", "102.00", 0, "2024-03-01T00:00:00Z"),
        ("103.00", "103.00", 1, "2024-04-01T00:00:00Z"),
        ("103.00", "103.00", 0, "2024-05-01T00:00:00Z"),
    ]
    .into_iter()
    .map(|(open, close, volume, ts)| {
        let ts = utc_nanos(ts);

        Bar::new(
            bar_type,
            Price::from(open),
            Price::from(close),
            Price::from(open),
            Price::from(close),
            Quantity::from(volume),
            ts,
            ts,
        )
    })
    .collect();

    assert_eq!(*handler.lock(), expected);
}

#[rstest]
#[case::day(BarAggregation::Day, "2026-10-30T16:00:00Z", "2026-11-02T12:00:00Z", ["2026-10-31T04:00:00Z", "2026-11-01T04:00:00Z", "2026-11-02T05:00:00Z"])]
#[case::month(BarAggregation::Month, "2026-10-15T16:00:00Z", "2027-01-15T12:00:00Z", ["2026-11-01T04:00:00Z", "2026-12-01T05:00:00Z", "2027-01-01T05:00:00Z"])]
#[case::year(BarAggregation::Year, "2024-06-15T16:00:00Z", "2027-06-15T12:00:00Z", ["2025-01-01T05:00:00Z", "2026-01-01T05:00:00Z", "2027-01-01T05:00:00Z"])]
#[case::week(BarAggregation::Week, "2026-10-30T16:00:00Z", "2026-11-17T12:00:00Z", ["2026-11-02T05:00:00Z", "2026-11-09T05:00:00Z", "2026-11-16T05:00:00Z"])]
fn test_time_bar_local_calendar_closes_every_period_across_gap(
    equity_aapl: Equity,
    #[case] aggregation: BarAggregation,
    #[case] start: &str,
    #[case] finish: &str,
    #[case] expected: [&str; 3],
) {
    let instrument = InstrumentAny::Equity(equity_aapl);

    let bar_type = BarType::new(
        instrument.id(),
        BarSpecification::new(1, aggregation, PriceType::Last),
        AggregationSource::Internal,
    );

    let (handler, record) = recording_handler();

    let mut agg = TimeBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        Rc::new(RefCell::new(VirtualClock::new())),
        |_| {},
        true,
        true,
        BarIntervalType::LeftOpen,
        None,
        get_timezone("America/New_York").unwrap(),
        0,
        false,
    );

    agg.set_historical_mode(true, Box::new(record));
    let rc: Rc<RefCell<Box<dyn BarAggregator>>> = Rc::new(RefCell::new(Box::new(agg)));
    rc.borrow_mut().set_aggregator_weak(Rc::downgrade(&rc));

    for ts in [start, finish] {
        rc.borrow_mut()
            .update(Price::from("103.25"), Quantity::from(2), utc_nanos(ts));
    }

    let bars = handler.lock();
    assert_eq!(bars.len(), 3);

    for (i, expected) in expected.into_iter().enumerate() {
        assert_eq!(
            bars[i],
            Bar::new(
                bar_type,
                Price::from("103.25"),
                Price::from("103.25"),
                Price::from("103.25"),
                Price::from("103.25"),
                Quantity::from(if i == 0 { 2 } else { 0 }),
                utc_nanos(expected),
                utc_nanos(expected)
            )
        );
    }
}

#[rstest]
#[case::gap_and_delay((1, BarAggregation::Day), "America/New_York", 9000, 3_600_000_000, ["2026-03-07T12:00:00Z", "2026-03-10T12:00:00Z"], ["2026-03-08T08:30:00Z", "2026-03-09T07:30:00Z", "2026-03-10T07:30:00Z"])]
#[case::clamped_month((1, BarAggregation::Month), "America/New_York", 2_592_000, 0, ["2026-02-01T12:00:00Z", "2026-05-01T12:00:00Z"], ["2026-02-28T05:00:00Z", "2026-03-31T04:00:00Z", "2026-04-30T04:00:00Z"])]
#[case::month_leap_to_common_year((1, BarAggregation::Month), "UTC", 5_097_600, 0, ["2024-12-01T12:00:00Z", "2025-03-01T12:00:00Z"], ["2024-12-29T00:00:00Z", "2025-01-29T00:00:00Z", "2025-02-28T00:00:00Z"])]
#[case::month_common_to_leap_year((1, BarAggregation::Month), "UTC", 5_097_600, 0, ["2023-12-01T12:00:00Z", "2024-03-02T12:00:00Z"], ["2024-01-01T00:00:00Z", "2024-02-01T00:00:00Z", "2024-03-01T00:00:00Z"])]
#[case::multi_day_large_origin((2, BarAggregation::Day), "America/New_York", 129_600, 0, ["2026-10-30T16:00:00Z", "2026-11-05T17:00:00Z"], ["2026-10-31T16:00:00Z", "2026-11-02T17:00:00Z", "2026-11-04T17:00:00Z"])]
#[case::multi_week_large_origin((2, BarAggregation::Week), "America/New_York", 907_200, 0, ["2026-10-30T16:00:00Z", "2026-12-04T17:00:00Z"], ["2026-11-05T17:00:00Z", "2026-11-19T17:00:00Z", "2026-12-03T17:00:00Z"])]
#[case::multi_year_large_origin((2, BarAggregation::Year), "UTC", 43_200_000, 0, ["2026-01-01T12:00:00Z", "2031-06-01T12:00:00Z"], ["2027-05-16T00:00:00Z", "2029-05-15T00:00:00Z", "2031-05-16T00:00:00Z"])]
fn test_time_bar_calendar_preserves_origin_and_delay(
    equity_aapl: Equity,
    #[case] interval: (usize, BarAggregation),
    #[case] zone: &str,
    #[case] origin_secs: i64,
    #[case] delay_micros: u64,
    #[case] window: [&str; 2],
    #[case] expected: [&str; 3],
) {
    let bar_type = BarType::new(
        equity_aapl.id,
        BarSpecification::new(interval.0, interval.1, PriceType::Last),
        AggregationSource::Internal,
    );

    let (handler, record) = recording_handler();

    let mut agg = TimeBarAggregator::new(
        bar_type,
        equity_aapl.price_precision,
        equity_aapl.size_precision(),
        Rc::new(RefCell::new(VirtualClock::new())),
        |_| {},
        true,
        true,
        BarIntervalType::LeftOpen,
        Some(SignedDuration::from_secs(origin_secs)),
        get_timezone(zone).unwrap(),
        delay_micros,
        false,
    );

    agg.set_historical_mode(true, Box::new(record));
    let rc: Rc<RefCell<Box<dyn BarAggregator>>> = Rc::new(RefCell::new(Box::new(agg)));
    rc.borrow_mut().set_aggregator_weak(Rc::downgrade(&rc));

    for ts in window {
        rc.borrow_mut()
            .update(Price::from("103.25"), Quantity::from(2), utc_nanos(ts));
    }

    let expected: Vec<Bar> = expected
        .into_iter()
        .enumerate()
        .map(|(i, ts)| {
            let ts = utc_nanos(ts);

            Bar::new(
                bar_type,
                Price::from("103.25"),
                Price::from("103.25"),
                Price::from("103.25"),
                Price::from("103.25"),
                Quantity::from(if i == 0 { 2 } else { 0 }),
                ts,
                ts,
            )
        })
        .collect();

    assert_eq!(*handler.lock(), expected);
}

#[rstest]
#[case::trade(false)]
#[case::source_bar(true)]
fn test_time_bar_skip_keeps_stale_cutoff_after_warmup(
    equity_aapl: Equity,
    #[case] completed_bar: bool,
) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_spec = BarSpecification::new(1, BarAggregation::Second, PriceType::Last);
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock.borrow_mut().set_time(UnixNanos::from(10_000_000_001));
    let (aggregator, bars) = start_time_bar_aggregator(
        &instrument,
        bar_spec,
        &clock,
        false,
        BarIntervalType::LeftOpen,
    );
    let mut aggregator = aggregator.borrow_mut();

    let price = Price::from("100.00");
    let volume = Quantity::from(2);
    aggregator.set_historical_mode(true, Box::new(record_into(Arc::clone(&bars))));
    aggregator.update(price, volume, UnixNanos::from(10_500_000_000));
    aggregator.skip_update(UnixNanos::from(11_250_000_000), completed_bar);
    aggregator.set_historical_mode(false, Box::new(record_into(Arc::clone(&bars))));
    aggregator.update(
        Price::from("101.00"),
        Quantity::from(3),
        UnixNanos::from(10_750_000_000),
    );

    assert_eq!(aggregator.updates_applied(), 1);

    let expected = Bar::new(
        aggregator.bar_type(),
        price,
        price,
        price,
        price,
        volume,
        UnixNanos::from(10_000_000_000),
        UnixNanos::from(11_000_000_000),
    );

    assert_eq!(bars.lock().as_slice(), &[expected]);
}

#[rstest]
#[case::month(
    MONTH,
    "2024-01-20T00:00:00Z",
    "2024-01-31T00:00:00Z",
    "2024-02-01T00:00:00Z"
)]
#[case::week(
    WEEK,
    "2024-01-17T00:00:00Z",
    "2024-01-20T00:00:00Z",
    "2024-01-22T00:00:00Z"
)]
fn test_time_bar_live_start_on_pending_close_waits_for_timer(
    #[case] target: &str,
    #[case] first: &str,
    #[case] second: &str,
    #[case] close: &str,
) {
    let close = utc_nanos(close);
    let (rc, bars) = aggregator_from_external_days(
        target,
        Rc::new(RefCell::new(VirtualClock::new())),
        true,
        false,
        0,
    );

    let clock = start_live_after_warmup(
        &rc,
        &bars,
        &[("100.00", utc_nanos(first)), ("101.00", utc_nanos(second))],
        close,
    );
    assert_eq!(*bars.lock(), []);
    update_external_day(&rc, "102.00", close);
    advance_and_fire(&clock, close);

    assert_eq!(
        *bars.lock(),
        [external_days_bar(target, "100.00", "102.00", 6, close)]
    );
}

#[rstest]
#[case::month_before_delayed_close(
    MONTH,
    "2024-01-20T00:00:00Z",
    "2024-02-01T00:00:00Z",
    "2024-02-01T00:00:00.5Z",
    "2024-02-01T00:00:01Z",
    "2024-02-10T00:00:00Z",
    "2024-03-01T00:00:01Z"
)]
#[case::week_before_delayed_close(
    WEEK,
    "2024-01-17T00:00:00Z",
    "2024-01-22T00:00:00Z",
    "2024-01-22T00:00:00.5Z",
    "2024-01-22T00:00:01Z",
    "2024-01-24T00:00:00Z",
    "2024-01-29T00:00:01Z"
)]
fn test_time_bar_live_start_fires_delayed_close_pending_after_warmup(
    #[case] target: &str,
    #[case] first_ts: &str,
    #[case] second_ts: &str,
    #[case] start: &str,
    #[case] close: &str,
    #[case] live: &str,
    #[case] next_close: &str,
) {
    let (start, close) = (utc_nanos(start), utc_nanos(close));
    let next_close = utc_nanos(next_close);
    let (rc, bars) = aggregator_from_external_days(
        target,
        Rc::new(RefCell::new(VirtualClock::new())),
        true,
        false,
        1_000_000,
    );

    let clock = start_live_after_warmup(
        &rc,
        &bars,
        &[
            ("100.00", utc_nanos(first_ts)),
            ("101.00", utc_nanos(second_ts)),
        ],
        start,
    );
    let first = external_days_bar(target, "100.00", "101.00", 4, close);

    assert_eq!(*bars.lock(), []);
    advance_and_fire(&clock, close);
    assert_eq!(*bars.lock(), [first]);
    update_external_day(&rc, "102.00", utc_nanos(live));
    advance_and_fire(&clock, next_close);

    let second = external_days_bar(target, "102.00", "102.00", 2, next_close);
    assert_eq!(*bars.lock(), [first, second]);
}

#[rstest]
#[case::month(
    MONTH,
    "2024-01-20T00:00:00Z",
    "2024-02-01T00:00:00Z",
    "2024-03-01T00:00:00Z"
)]
#[case::week(
    WEEK,
    "2024-01-17T00:00:00Z",
    "2024-01-22T00:00:00Z",
    "2024-01-29T00:00:00Z"
)]
fn test_time_bar_live_start_on_processed_close_publishes_once(
    #[case] target: &str,
    #[case] first_ts: &str,
    #[case] close: &str,
    #[case] next_close: &str,
    #[values(0, 1_000_000)] bar_build_delay: u64,
) {
    let delay = DurationNanos::from_micros(bar_build_delay);
    let close = utc_nanos(close) + delay;
    let next_close = utc_nanos(next_close) + delay;
    let (rc, bars) = aggregator_from_external_days(
        target,
        Rc::new(RefCell::new(VirtualClock::new())),
        true,
        false,
        bar_build_delay,
    );

    let clock = start_live_after_warmup(
        &rc,
        &bars,
        &[("100.00", utc_nanos(first_ts)), ("101.00", close)],
        close,
    );
    advance_and_fire(&clock, close);

    assert_eq!(
        *bars.lock(),
        [external_days_bar(target, "100.00", "101.00", 4, close)]
    );
    let timer_name = format!("TIME_BAR_{target}");
    assert_eq!(clock.borrow().next_time_ns(&timer_name), Some(next_close));
}

#[rstest]
#[case::month(
    MONTH,
    ["2024-01-20T00:00:00Z", "2024-02-01T00:00:00Z"],
    "2024-02-01T00:00:05Z",
    "2024-02-10T00:00:00Z",
    "2024-03-01T00:00:00Z"
)]
#[case::week(
    WEEK,
    ["2024-01-17T00:00:00Z", "2024-01-22T00:00:00Z"],
    "2024-01-22T00:00:05Z",
    "2024-01-24T00:00:00Z",
    "2024-01-29T00:00:00Z"
)]
fn test_time_bar_live_start_skips_only_partial_interval(
    #[case] target: &str,
    #[case] warmup: [&str; 2],
    #[case] start: &str,
    #[case] live: &str,
    #[case] next_close: &str,
) {
    let next_close = utc_nanos(next_close);
    let (rc, bars) = aggregator_from_external_days(
        target,
        Rc::new(RefCell::new(VirtualClock::new())),
        true,
        true,
        0,
    );

    let clock = start_live_after_warmup(
        &rc,
        &bars,
        &[
            ("100.00", utc_nanos(warmup[0])),
            ("101.00", utc_nanos(warmup[1])),
        ],
        utc_nanos(start),
    );
    update_external_day(&rc, "102.00", utc_nanos(live));
    advance_and_fire(&clock, next_close);

    assert_eq!(
        *bars.lock(),
        [external_days_bar(target, "102.00", "102.00", 2, next_close)]
    );
}

#[rstest]
fn test_time_bar_live_start_after_gap_skips_new_partial_interval() {
    let next_close = utc_nanos("2024-04-01T00:00:00Z");
    let following_close = utc_nanos("2024-05-01T00:00:00Z");
    let (rc, bars) =
        month_from_external_days(Rc::new(RefCell::new(VirtualClock::new())), true, true);

    let clock = start_live_after_warmup(
        &rc,
        &bars,
        &[
            ("100.00", utc_nanos("2024-01-20T00:00:00Z")),
            ("101.00", utc_nanos("2024-01-31T00:00:00Z")),
        ],
        utc_nanos("2024-03-10T00:00:00Z"),
    );
    update_external_day(&rc, "102.00", utc_nanos("2024-03-11T00:00:00Z"));
    advance_and_fire(&clock, next_close);
    update_external_day(&rc, "103.00", utc_nanos("2024-04-10T00:00:00Z"));
    advance_and_fire(&clock, following_close);

    assert_eq!(
        *bars.lock(),
        [external_month("103.00", "103.00", 2, following_close)]
    );
}

// The live start is one day, week, or year into the warmup's two-period bar
#[rstest]
#[case::days_local(
    "2-DAY",
    "America/New_York",
    ["2024-01-15T15:00:00Z", "2024-01-16T15:00:00Z"],
    ["2024-01-17T05:00:00Z", "2024-01-18T05:00:00Z"]
)]
#[case::days_utc(
    "2-DAY",
    "UTC",
    ["2024-01-15T15:00:00Z", "2024-01-16T15:00:00Z"],
    ["2024-01-17T00:00:00Z", "2024-01-18T00:00:00Z"]
)]
#[case::weeks_local(
    "2-WEEK",
    "America/New_York",
    ["2024-01-15T15:00:00Z", "2024-01-22T15:00:00Z"],
    ["2024-01-29T05:00:00Z", "2024-02-05T05:00:00Z"]
)]
#[case::years(
    "2-YEAR",
    "UTC",
    ["2024-06-01T00:00:00Z", "2025-06-01T00:00:00Z"],
    ["2026-01-01T00:00:00Z", "2027-01-01T00:00:00Z"]
)]
fn test_time_bar_live_start_keeps_warmup_calendar_grid(
    equity_aapl: Equity,
    #[case] step: &str,
    #[case] zone: &str,
    #[case] times: [&str; 2],
    #[case] closes: [&str; 2],
    #[values(true, false)] has_warmup: bool,
) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let bar_type = BarType::from(format!("{}-{step}-LAST-INTERNAL", instrument.id()).as_str());
    let [warmup, start] = times.map(utc_nanos);
    // A fresh start keeps the grid of its own start date
    let close = utc_nanos(closes[usize::from(!has_warmup)]);
    let (bars, record) = recording_handler();

    let aggregator = TimeBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        Rc::new(RefCell::new(VirtualClock::new())),
        |_: Bar| {},
        true,
        true,
        BarIntervalType::LeftOpen,
        None,
        get_timezone(zone).unwrap(),
        0,
        false,
    );

    let rc: Rc<RefCell<Box<dyn BarAggregator>>> = Rc::new(RefCell::new(Box::new(aggregator)));
    rc.borrow_mut().set_aggregator_weak(Rc::downgrade(&rc));
    let price = Price::from("100.00");
    let size = Quantity::from(2);

    if has_warmup {
        rc.borrow_mut()
            .set_historical_mode(true, Box::new(|_: Bar| {}));
        rc.borrow_mut().update(price, size, warmup);
    }

    rc.borrow_mut().set_historical_mode(false, Box::new(record));
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock.borrow_mut().set_time(start);
    rc.borrow_mut()
        .set_clock(Rc::clone(&clock) as Rc<RefCell<dyn Clock>>);
    rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));
    rc.borrow_mut().update(price, size, start);
    advance_and_fire(&clock, close);

    let volume = Quantity::from(if has_warmup { 4 } else { 2 });
    assert_eq!(
        *bars.lock(),
        [Bar::new(
            bar_type, price, price, price, price, volume, close, close
        )]
    );
}
