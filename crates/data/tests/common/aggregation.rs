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

use std::{cell::RefCell, rc::Rc, sync::Arc};

use jiff::tz::TimeZone;
use nautilus_common::clock::{Clock, VirtualClock};
use nautilus_core::UnixNanos;
use nautilus_model::{
    data::{Bar, BarSpecification, BarType, QuoteTick},
    enums::{AggregationSource, BarIntervalType},
    identifiers::InstrumentId,
    instruments::{Instrument, InstrumentAny},
    types::{Price, Quantity},
};
use parking_lot::Mutex;

use super::{BarAggregator, TimeBarAggregator};

type TimeBarFixture = (Rc<RefCell<Box<dyn BarAggregator>>>, Arc<Mutex<Vec<Bar>>>);

pub(super) const JAN_15_2024: u64 = 1_705_276_800_000_000_000;

pub(super) const JAN_20_2024: u64 = 1_705_708_800_000_000_000;

pub(super) const FEB_01_2024: u64 = 1_706_745_600_000_000_000;

pub(super) const MAR_01_2024: u64 = 1_709_251_200_000_000_000;

pub(super) const APR_01_2024: u64 = 1_711_929_600_000_000_000;

pub(super) const MONTH: &str = "AAPL.XNAS-1-MONTH-LAST-INTERNAL";

pub(super) fn recording_handler<T: 'static>() -> (Arc<Mutex<Vec<T>>>, impl FnMut(T)) {
    let events = Arc::new(Mutex::new(Vec::new()));
    let record = record_into(Arc::clone(&events));
    (events, record)
}

pub(super) fn record_into<T: 'static>(events: Arc<Mutex<Vec<T>>>) -> impl FnMut(T) {
    move |event| events.lock().push(event)
}

pub(super) fn quote_at(instrument_id: InstrumentId, bid: &str, ask: &str, ts: u64) -> QuoteTick {
    let size = Quantity::from(100);
    let ts = UnixNanos::from(ts);

    QuoteTick::new(
        instrument_id,
        Price::from(bid),
        Price::from(ask),
        size,
        size,
        ts,
        ts,
    )
}

pub(super) fn utc_nanos(time: &str) -> UnixNanos {
    UnixNanos::from(time.parse::<jiff::Timestamp>().unwrap())
}

pub(super) fn advance_and_fire(clock: &Rc<RefCell<VirtualClock>>, to: UnixNanos) {
    let events = clock.borrow_mut().advance_time(to, true);
    let handlers = clock.borrow().match_handlers(events);
    for handler in handlers {
        handler.run();
    }
}

// Starts the timer with timestamp_on_close=false so ts_event is the bar open
pub(super) fn start_time_bar_aggregator(
    instrument: &InstrumentAny,
    bar_spec: BarSpecification,
    clock: &Rc<RefCell<VirtualClock>>,
    build_with_no_updates: bool,
    interval_type: BarIntervalType,
) -> TimeBarFixture {
    let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
    let (handler, record) = recording_handler();

    let aggregator = TimeBarAggregator::new(
        bar_type,
        instrument.price_precision(),
        instrument.size_precision(),
        Rc::clone(clock) as Rc<RefCell<dyn Clock>>,
        record,
        build_with_no_updates,
        false, // timestamp_on_close
        interval_type,
        None,
        TimeZone::UTC,
        0,
        false, // skip_first_non_full_bar
    );

    let boxed: Box<dyn BarAggregator> = Box::new(aggregator);
    let rc = Rc::new(RefCell::new(boxed));
    rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));
    (rc, handler)
}

pub(super) fn month_from_external_days(
    clock: Rc<RefCell<dyn Clock>>,
    build_with_no_updates: bool,
    skip_first_non_full_bar: bool,
) -> TimeBarFixture {
    aggregator_from_external_days(
        MONTH,
        clock,
        build_with_no_updates,
        skip_first_non_full_bar,
        0,
    )
}

pub(super) fn aggregator_from_external_days(
    target: &str,
    clock: Rc<RefCell<dyn Clock>>,
    build_with_no_updates: bool,
    skip_first_non_full_bar: bool,
    bar_build_delay: u64,
) -> TimeBarFixture {
    let (bars, record) = recording_handler();

    let aggregator = TimeBarAggregator::new(
        BarType::from(format!("{target}@1-DAY-EXTERNAL").as_str()),
        2,
        0,
        clock,
        record,
        build_with_no_updates,
        true,
        BarIntervalType::LeftOpen,
        None,
        TimeZone::UTC,
        bar_build_delay,
        skip_first_non_full_bar,
    );

    let rc: Rc<RefCell<Box<dyn BarAggregator>>> = Rc::new(RefCell::new(Box::new(aggregator)));
    rc.borrow_mut().set_aggregator_weak(Rc::downgrade(&rc));
    (rc, bars)
}

pub(super) fn update_external_day(
    aggregator: &Rc<RefCell<Box<dyn BarAggregator>>>,
    price: &str,
    ts: UnixNanos,
) {
    let bar_type = BarType::from("AAPL.XNAS-1-DAY-LAST-EXTERNAL");
    let price = Price::from(price);
    let volume = Quantity::from(2);
    let bar = Bar::new(bar_type, price, price, price, price, volume, ts, ts);
    aggregator.borrow_mut().update_bar(bar, volume, ts);
}

pub(super) fn external_month(open: &str, close: &str, volume: u64, ts: UnixNanos) -> Bar {
    external_days_bar(MONTH, open, close, volume, ts)
}

pub(super) fn external_days_bar(
    target: &str,
    open: &str,
    close: &str,
    volume: u64,
    ts: UnixNanos,
) -> Bar {
    let open = Price::from(open);
    let close = Price::from(close);

    Bar::new(
        BarType::from(target),
        open,
        close,
        open,
        close,
        Quantity::from(volume),
        ts,
        ts,
    )
}

// Replays `warmup` on a private historical clock, then starts the live timer at `start`
pub(super) fn start_live_after_warmup(
    aggregator: &Rc<RefCell<Box<dyn BarAggregator>>>,
    bars: &Arc<Mutex<Vec<Bar>>>,
    warmup: &[(&str, UnixNanos)],
    start: UnixNanos,
) -> Rc<RefCell<VirtualClock>> {
    aggregator
        .borrow_mut()
        .set_historical_mode(true, Box::new(record_into(Arc::clone(bars))));

    for (price, ts) in warmup {
        update_external_day(aggregator, price, *ts);
    }

    aggregator
        .borrow_mut()
        .set_historical_mode(false, Box::new(record_into(Arc::clone(bars))));

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock.borrow_mut().set_time(start);
    aggregator
        .borrow_mut()
        .set_clock(Rc::clone(&clock) as Rc<RefCell<dyn Clock>>);
    aggregator
        .borrow_mut()
        .start_timer(Some(Rc::clone(aggregator)));
    clock
}
