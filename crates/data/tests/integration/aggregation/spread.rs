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

use std::{cell::RefCell, rc::Rc};

use nautilus_common::clock::{Clock, VirtualClock};
use nautilus_core::UnixNanos;
use nautilus_data::aggregation::{
    FixedTickSchemeRounder, MapVegaProvider, SpreadPriceRounder, SpreadQuoteAggregator,
};
use nautilus_model::{
    data::QuoteTick,
    identifiers::InstrumentId,
    instruments::{Equity, Instrument, InstrumentAny, stubs::equity_aapl},
    types::{
        Price, Quantity,
        fixed::{FIXED_PRECISION, FIXED_PRECISION_STANDARD},
    },
};
use rstest::rstest;

use super::fixtures::{advance_and_fire, quote_at, recording_handler};

#[rstest]
fn test_spread_quote_futures_pricing_signed_ratios(
    equity_aapl: Equity,
    #[values(false, true)] use_rounder: bool,
) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let leg1 = instrument.id();
    let leg2 = InstrumentId::from("MSFT.XNAS");
    let spread_id = InstrumentId::from("SPREAD.XNAS");
    let legs = vec![(leg1, 1_i64), (leg2, -1_i64)];
    let (handler, record) = recording_handler();
    let clock = Rc::new(RefCell::new(VirtualClock::new()));

    let rounder = use_rounder.then(|| {
        Box::new(FixedTickSchemeRounder::new(Price::from("0.01"), 2).unwrap())
            as Box<dyn SpreadPriceRounder>
    });

    let mut agg = SpreadQuoteAggregator::new(
        spread_id,
        &legs,
        true,
        instrument.price_precision(),
        0,
        Box::new(record),
        clock,
        false,
        None,
        0,
        false,
        60,
        None,
        rounder,
    );

    let ts = 1_000_000_000;
    agg.handle_quote_tick(quote_at(leg1, "10.00", "10.10", ts));
    agg.handle_quote_tick(quote_at(leg2, "20.00", "20.10", ts));

    assert_eq!(
        *handler.lock(),
        [quote_at(spread_id, "-10.10", "-9.90", ts)]
    );
}

#[rstest]
fn test_spread_quote_size_calculation_non_unit_ratios(equity_aapl: Equity) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let leg1 = instrument.id();
    let leg2 = InstrumentId::from("MSFT.XNAS");
    let spread_id = InstrumentId::from("SPREAD.XNAS");
    let legs = vec![(leg1, 2_i64), (leg2, -1_i64)];
    let (handler, record) = recording_handler();
    let clock = Rc::new(RefCell::new(VirtualClock::new()));

    let mut agg = SpreadQuoteAggregator::new(
        spread_id,
        &legs,
        true,
        instrument.price_precision(),
        0,
        Box::new(record),
        clock,
        false,
        None,
        0,
        false,
        60,
        None,
        None,
    );

    let ts = UnixNanos::from(1_000_000_000);
    agg.handle_quote_tick(QuoteTick::new(
        leg1,
        Price::from("10.00"),
        Price::from("10.10"),
        Quantity::from(100),
        Quantity::from(40),
        ts,
        ts,
    ));
    agg.handle_quote_tick(QuoteTick::new(
        leg2,
        Price::from("10.00"),
        Price::from("10.10"),
        Quantity::from(50),
        Quantity::from(30),
        ts,
        ts,
    ));

    let expected = QuoteTick::new(
        spread_id,
        Price::from("9.90"),
        Price::from("10.20"),
        Quantity::from(30),
        Quantity::from(20),
        ts,
        ts,
    );

    assert_eq!(*handler.lock(), [expected]);
}

#[rstest]
#[case::exact_price(2, 0, ("8", "10"), ("0.80", "0.95"), ("4", "5"))]
#[case::one_sided(-2, 0, ("0", "9"), ("-0.70", "-0.55"), ("4", "0"))]
#[case::whole(2, 0, ("7", "9"), ("0.80", "0.95"), ("3", "4"))]
#[case::negative(-2, 0, ("7", "9"), ("-0.70", "-0.55"), ("4", "3"))]
#[case::zero(2, 0, ("1", "1"), ("0.80", "0.95"), ("0", "0"))]
#[case::fractional(2, 1, ("7.1", "9.1"), ("0.80", "0.95"), ("3.5", "4.5"))]
fn test_spread_quote_net_prices_are_exact_and_sizes_floor_to_whole_packages(
    equity_aapl: Equity,
    #[case] ratio: i64,
    #[case] size_precision: u8,
    #[case] leg_sizes: (&str, &str),
    #[case] expected_prices: (&str, &str),
    #[case] expected_sizes: (&str, &str),
) {
    let leg1 = equity_aapl.id();
    let leg2 = InstrumentId::from("MSFT.XNAS");
    let spread_id = InstrumentId::from("SPREAD.XNAS");
    let legs = [(leg1, ratio), (leg2, 1)];
    let (handler, record) = recording_handler();
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let rounder = FixedTickSchemeRounder::new(Price::from("0.05"), 2).unwrap();

    let mut agg = SpreadQuoteAggregator::new(
        spread_id,
        &legs,
        true,
        2,
        size_precision,
        Box::new(record),
        clock,
        false,
        None,
        0,
        true,
        60,
        None,
        Some(Box::new(rounder)),
    );

    let ts = UnixNanos::from(1_000_000_000);
    agg.handle_quote_tick(QuoteTick::new(
        leg1,
        Price::from("0.35"),
        Price::from("0.40"),
        Quantity::from(leg_sizes.0),
        Quantity::from(leg_sizes.1),
        ts,
        ts,
    ));
    agg.handle_quote_tick(QuoteTick::new(
        leg2,
        Price::from("0.10"),
        Price::from("0.15"),
        Quantity::from(100),
        Quantity::from(100),
        ts,
        ts,
    ));

    let quotes = handler.lock();
    assert_eq!(quotes.len(), 1);
    let q = &quotes[0];
    assert_eq!(q.bid_size, Quantity::from(expected_sizes.0));
    assert_eq!(q.ask_size, Quantity::from(expected_sizes.1));
    assert_eq!(q.bid_price, Price::from(expected_prices.0));
    assert_eq!(q.ask_price, Price::from(expected_prices.1));
    assert_eq!(q.bid_price.precision, 2);
    assert_eq!(q.ask_price.precision, 2);
    assert_eq!(q.bid_size.precision, size_precision);
    assert_eq!(q.ask_size.precision, size_precision);
    assert_eq!(q.instrument_id, spread_id);
    assert_eq!(q.ts_event, ts);
    assert_eq!(q.ts_init, ts);
}

#[rstest]
#[case::large_ratio(
    &[("9000000000", 9_000_000_000_000_000_000), ("9000000000", -9_000_000_000_000_000_000)],
    "0.00", "0.00", "0"
)]
#[case::min_ratio(&[("1", i64::MIN), ("1", i64::MAX), ("1", 1)], "0.00", "0.00", "0")]
#[cfg_attr(not(feature = "high-precision"), case::mixed_precision_below(
    &[("1.00", 1), ("0.000000001", -1)], "0.99", "1.00", "100"
))]
#[cfg_attr(feature = "high-precision", case::mixed_precision_below(
    &[("1.00", 1), ("0.0000000000000001", -1)], "0.99", "1.00", "100"
))]
#[cfg_attr(not(feature = "high-precision"), case::mixed_precision_above(
    &[("1.00", 1), ("0.000000001", 1)], "1.00", "1.01", "100"
))]
#[cfg_attr(feature = "high-precision", case::mixed_precision_above(
    &[("1.00", 1), ("0.0000000000000001", 1)], "1.00", "1.01", "100"
))]
#[case::large_sum_cancellation(
    &[("9000000000", 9_000_000_000_000_000_000), ("9000000000", 9_000_000_000_000_000_000),
      ("9000000000", 9_000_000_000_000_000_000), ("9000000000", -9_000_000_000_000_000_000),
      ("9000000000", -9_000_000_000_000_000_000), ("9000000000", -9_000_000_000_000_000_000)],
    "0.00", "0.00", "0"
)]
#[cfg_attr(feature = "high-precision", case::high_precision_cancellation(
    &[("10000000000000.0000000000000006", 1), ("10000000000000.0000000000000000", -1),
      ("0.0099999999999994", 1)],
    "0.01", "0.01", "100"
))]
#[case::between_positive(&[("1.003", 1), ("0.001", 1)], "1.00", "1.01", "100")]
#[case::between_negative(&[("1.003", -1), ("0.001", -1)], "-1.01", "-1.00", "100")]
fn test_spread_quote_exact_net_price(
    #[case] legs: &[(&str, i64)],
    #[case] bid: &str,
    #[case] ask: &str,
    #[case] size: &str,
    #[values(false, true)] use_rounder: bool,
) {
    let spread_id = InstrumentId::from("SPREAD.XNAS");
    let leg_ids: Vec<_> = legs
        .iter()
        .enumerate()
        .map(|(i, &(_, ratio))| (InstrumentId::from(format!("LEG{i}.XNAS").as_str()), ratio))
        .collect();
    let (handler, record) = recording_handler();
    let clock = Rc::new(RefCell::new(VirtualClock::new()));

    let rounder = use_rounder.then(|| {
        Box::new(FixedTickSchemeRounder::new(Price::from("0.01"), 2).unwrap())
            as Box<dyn SpreadPriceRounder>
    });

    let mut agg = SpreadQuoteAggregator::new(
        spread_id,
        &leg_ids,
        true,
        2,
        0,
        Box::new(record),
        clock,
        false,
        None,
        0,
        true,
        60,
        None,
        rounder,
    );

    let ts = UnixNanos::from(1_000_000_000);

    for ((leg_id, _), (price, _)) in leg_ids.iter().zip(legs) {
        let price = Price::from(*price);
        let size = Quantity::from(100);
        agg.handle_quote_tick(QuoteTick::new(*leg_id, price, price, size, size, ts, ts));
    }

    let expected = QuoteTick::new(
        spread_id,
        Price::from(bid),
        Price::from(ask),
        Quantity::from(size),
        Quantity::from(size),
        ts,
        ts,
    );

    let quotes = handler.lock();
    assert_eq!(*quotes, vec![expected]);
    assert_eq!(quotes[0].bid_price.precision, 2);
    assert_eq!(quotes[0].ask_price.precision, 2);
    assert_eq!(quotes[0].bid_size.precision, 0);
    assert_eq!(quotes[0].ask_size.precision, 0);
}

#[rstest]
fn test_spread_quote_mixed_precision_one_raw_unit() {
    let leg1 = InstrumentId::from("AAPL.XNAS");
    let leg2 = InstrumentId::from("MSFT.XNAS");
    let spread_id = InstrumentId::from("SPREAD.XNAS");
    let (handler, record) = recording_handler();
    let clock = Rc::new(RefCell::new(VirtualClock::new()));

    let mut agg = SpreadQuoteAggregator::new(
        spread_id,
        &[(leg1, 1), (leg2, -1)],
        true,
        FIXED_PRECISION,
        0,
        Box::new(record),
        clock,
        false,
        None,
        0,
        true,
        60,
        None,
        None,
    );

    let ts = UnixNanos::from(1);
    let size = Quantity::from(1);
    let price = Price::from("1.00");
    agg.handle_quote_tick(QuoteTick::new(leg1, price, price, size, size, ts, ts));
    let bid = Price::from_raw(price.raw() - 1, FIXED_PRECISION);
    let ask = Price::from_raw(price.raw(), FIXED_PRECISION);
    agg.handle_quote_tick(QuoteTick::new(leg2, bid, ask, size, size, ts, ts));

    let expected = QuoteTick::new(
        spread_id,
        Price::zero(FIXED_PRECISION),
        Price::from_raw(1, FIXED_PRECISION),
        size,
        size,
        ts,
        ts,
    );

    assert_eq!(*handler.lock(), vec![expected]);
    assert_eq!(handler.lock()[0].bid_price.precision, FIXED_PRECISION);
    assert_eq!(handler.lock()[0].ask_price.precision, FIXED_PRECISION);
}

#[rstest]
fn test_spread_quote_timer_driven_emission_cadence(equity_aapl: Equity) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let leg1 = instrument.id();
    let leg2 = InstrumentId::from("MSFT.XNAS");
    let spread_id = InstrumentId::from("SPREAD.XNAS");
    let legs = vec![(leg1, 1_i64), (leg2, -1_i64)];
    let (handler, record) = recording_handler();
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock.borrow_mut().set_time(UnixNanos::from(0));

    let agg = SpreadQuoteAggregator::new(
        spread_id,
        &legs,
        true,
        instrument.price_precision(),
        0,
        Box::new(record),
        Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
        false,
        Some(1),
        0,
        false,
        60,
        None,
        None,
    );

    let rc = Rc::new(RefCell::new(agg));
    rc.borrow_mut().prepare_for_timer_mode(&rc);
    rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));

    advance_and_fire(&clock, UnixNanos::from(0));
    assert!(handler.lock().is_empty());

    let ts1 = UnixNanos::from(1_000_000_000);
    rc.borrow_mut().handle_quote_tick(QuoteTick::new(
        leg1,
        Price::from("100.00"),
        Price::from("100.10"),
        Quantity::from(10),
        Quantity::from(10),
        ts1,
        ts1,
    ));
    rc.borrow_mut().handle_quote_tick(QuoteTick::new(
        leg2,
        Price::from("99.00"),
        Price::from("99.10"),
        Quantity::from(10),
        Quantity::from(10),
        ts1,
        ts1,
    ));

    advance_and_fire(&clock, ts1);

    let expected = QuoteTick::new(
        spread_id,
        Price::from("0.90"),
        Price::from("1.10"),
        Quantity::from(10),
        Quantity::from(10),
        ts1,
        ts1,
    );

    assert_eq!(*handler.lock(), [expected]);

    let ts2 = UnixNanos::from(2_000_000_000);
    advance_and_fire(&clock, ts2);
    assert_eq!(*handler.lock(), [expected]);
}

#[rstest]
#[case::timestamp_only(Some(("100.00", "100.10", 10)))]
#[case::changed_quote(Some(("101.00", "101.10", 20)))]
#[case::final_flush(None)]
fn test_spread_quote_historical_timer_waits_for_all_legs(
    equity_aapl: Equity,
    #[case] next_quote: Option<(&str, &str, u64)>,
) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let leg1 = instrument.id();
    let leg2 = InstrumentId::from("MSFT.XNAS");
    let spread_id = InstrumentId::from("SPREAD.XNAS");
    let legs = vec![(leg1, 1_i64), (leg2, -1_i64)];
    let (handler, record) = recording_handler();
    let clock = Rc::new(RefCell::new(VirtualClock::new()));

    let agg = SpreadQuoteAggregator::new(
        spread_id,
        &legs,
        true,
        instrument.price_precision(),
        0,
        Box::new(record),
        Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
        true,
        Some(1),
        0,
        false,
        60,
        None,
        None,
    );

    let rc = Rc::new(RefCell::new(agg));
    rc.borrow_mut().prepare_for_timer_mode(&rc);
    rc.borrow_mut().set_clock(clock);

    let ts1 = UnixNanos::from(1_000_000_000);
    let ts2 = UnixNanos::from(2_000_000_000);
    let ts3 = UnixNanos::from(3_000_000_000);
    rc.borrow_mut().handle_quote_tick(QuoteTick::new(
        leg1,
        Price::from("100.00"),
        Price::from("100.10"),
        Quantity::from(10),
        Quantity::from(10),
        ts1,
        ts1,
    ));
    assert!(handler.lock().is_empty());

    rc.borrow_mut().handle_quote_tick(QuoteTick::new(
        leg2,
        Price::from("99.00"),
        Price::from("99.10"),
        Quantity::from(10),
        Quantity::from(10),
        ts2,
        ts2,
    ));
    assert!(handler.lock().is_empty());

    if let Some((bid, ask, size)) = next_quote {
        rc.borrow_mut().handle_quote_tick(QuoteTick::new(
            leg1,
            Price::from(bid),
            Price::from(ask),
            Quantity::from(size),
            Quantity::from(size),
            ts3,
            ts3,
        ));
    } else {
        rc.borrow_mut().flush_pending_historical_quote();
    }

    let expected = QuoteTick::new(
        spread_id,
        Price::from("0.90"),
        Price::from("1.10"),
        Quantity::from(10),
        Quantity::from(10),
        ts2,
        ts2,
    );

    assert_eq!(*handler.lock(), [expected]);
}

#[rstest]
#[case::precision(false, false, ("21.92", "22.16"), ("44.42", "44.44"), "-22.39", "-22.38")]
#[case::fixed_tick(false, true, ("21.75", "22.25"), ("44.25", "44.75"), "-22.50", "-22.45")]
#[case::unlocked(false, true, ("21.92", "22.16"), ("44.42", "44.44"), "-22.40", "-22.35")]
#[case::net_precision(true, false, ("22.00", "22.00"), ("44.50", "44.50"), "-22.50", "-22.50")]
#[case::net_fixed_tick(true, true, ("22.00", "22.00"), ("44.50", "44.50"), "-22.50", "-22.50")]
#[case::fallback(false, false, ("22.00", "22.00"), ("44.50", "44.50"), "-22.50", "-22.50")]
fn test_spread_quote_vega_on_grid(
    #[case] disable_vega_pricing: bool,
    #[case] use_rounder: bool,
    #[case] call: (&str, &str),
    #[case] put: (&str, &str),
    #[case] expected_bid: &str,
    #[case] expected_ask: &str,
) {
    let leg1 = InstrumentId::from("CALL.XNAS");
    let leg2 = InstrumentId::from("PUT.XNAS");
    let spread_id = InstrumentId::from("SPREAD.XNAS");
    let (handler, record) = recording_handler();
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let mut provider = MapVegaProvider::new();
    provider.insert(leg1, 1.0);
    provider.insert(leg2, 1.0);

    let rounder = use_rounder.then(|| {
        Box::new(FixedTickSchemeRounder::new(Price::from("0.05"), 2).unwrap())
            as Box<dyn SpreadPriceRounder>
    });

    let mut agg = SpreadQuoteAggregator::new(
        spread_id,
        &[(leg1, 1), (leg2, -1)],
        false,
        2,
        0,
        Box::new(record),
        clock,
        false,
        None,
        0,
        disable_vega_pricing,
        60,
        Some(Box::new(provider)),
        rounder,
    );

    let ts = UnixNanos::from(1);
    let size = Quantity::from(100);

    for (leg, bid, ask) in [(leg1, call.0, call.1), (leg2, put.0, put.1)] {
        let bid = Price::from(bid);
        let ask = Price::from(ask);
        agg.handle_quote_tick(QuoteTick::new(leg, bid, ask, size, size, ts, ts));
    }

    let expected = QuoteTick::new(
        spread_id,
        Price::from(expected_bid),
        Price::from(expected_ask),
        size,
        size,
        ts,
        ts,
    );

    assert_eq!(*handler.lock(), vec![expected]);
}

// The legs differ by one unit that a double at their price cannot hold, and equal vegas lock the
// vega prices at the spread midpoint
#[rstest]
#[case::above_zero(
    9,
    "0.000000001",
    ("1000000000.000000001", "1000000002.000000001"),
    ("1000000000.000000000", "1000000002.000000000"),
    ("0.000000001", "0.000000002")
)]
#[case::below_zero(
    9,
    "0.000000001",
    ("1000000000.000000000", "1000000002.000000000"),
    ("1000000000.000000001", "1000000002.000000001"),
    ("-0.000000001", "0.000000000")
)]
#[cfg_attr(
    feature = "high-precision",
    case::fine_grid(
        16,
        "0.0000000000000001",
        ("100.000000000000001", "102.000000000000001"),
        ("100.000000000000000", "102.000000000000000"),
        ("0.0000000000000010", "0.0000000000000011")
    )
)]
#[cfg_attr(
    feature = "high-precision",
    case::leg_grid(
        15,
        "0.000000000000001",
        ("100.000000000000001", "102.000000000000001"),
        ("100.000000000000000", "102.000000000000000"),
        ("0.000000000000001", "0.000000000000002")
    )
)]
fn test_spread_quote_vega_preserves_cancelling_midpoint(
    #[case] precision: u8,
    #[case] tick: &str,
    #[case] long: (&str, &str),
    #[case] short: (&str, &str),
    #[case] expected: (&str, &str),
    #[values(false, true)] use_rounder: bool,
) {
    let leg1 = InstrumentId::from("CALL.XNAS");
    let leg2 = InstrumentId::from("PUT.XNAS");
    let spread_id = InstrumentId::from("SPREAD.XNAS");
    let (handler, record) = recording_handler();
    let mut provider = MapVegaProvider::new();
    provider.insert(leg1, 0.5);
    provider.insert(leg2, 0.5);

    let rounder = use_rounder.then(|| {
        Box::new(FixedTickSchemeRounder::new(Price::from(tick), precision).unwrap())
            as Box<dyn SpreadPriceRounder>
    });

    let mut agg = SpreadQuoteAggregator::new(
        spread_id,
        &[(leg1, 1), (leg2, -1)],
        false,
        precision,
        0,
        Box::new(record),
        Rc::new(RefCell::new(VirtualClock::new())),
        false,
        None,
        0,
        false,
        60,
        Some(Box::new(provider)),
        rounder,
    );

    let ts = UnixNanos::from(1);
    let size = Quantity::from(100);

    for (leg, (bid, ask)) in [(leg1, long), (leg2, short)] {
        let bid = Price::from(bid);
        let ask = Price::from(ask);
        agg.handle_quote_tick(QuoteTick::new(leg, bid, ask, size, size, ts, ts));
    }

    let expected = QuoteTick::new(
        spread_id,
        Price::from(expected.0),
        Price::from(expected.1),
        size,
        size,
        ts,
        ts,
    );
    assert_eq!(*handler.lock(), vec![expected]);
}

#[cfg(feature = "high-precision")]
#[rstest]
fn test_spread_quote_vega_equal_vegas_preserve_grid_bid() {
    let [a, b] = ["A.XNAS", "B.XNAS"].map(InstrumentId::from);
    let spread_id = InstrumentId::from("SPREAD.XNAS");
    let (handler, record) = recording_handler();
    let mut provider = MapVegaProvider::new();
    for leg in [a, b] {
        provider.insert(leg, 0.732452392578125);
    }

    let mut agg = SpreadQuoteAggregator::new(
        spread_id,
        &[(a, 2), (b, -1)],
        false,
        2,
        0,
        Box::new(record),
        Rc::new(RefCell::new(VirtualClock::new())),
        false,
        None,
        0,
        false,
        60,
        Some(Box::new(provider)),
        None,
    );

    agg.handle_quote_tick(quote_at(a, "2.0", "2.4", 1));
    agg.handle_quote_tick(quote_at(b, "2.7749999999999991", "3.4750000000000003", 1));

    let expected = QuoteTick::new(
        spread_id,
        Price::from("1.00"),
        Price::from("1.56"),
        Quantity::from(50),
        Quantity::from(50),
        UnixNanos::from(1),
        UnixNanos::from(1),
    );

    assert_eq!(*handler.lock(), [expected]);
}

#[rstest]
fn test_spread_quote_vega_averages_recurring_leg_widths() {
    let [a, b, c, d] = ["A.XNAS", "B.XNAS", "C.XNAS", "D.XNAS"].map(InstrumentId::from);
    let spread_id = InstrumentId::from("SPREAD.XNAS");
    let (handler, record) = recording_handler();
    let mut provider = MapVegaProvider::new();
    for leg in [a, b, c] {
        provider.insert(leg, 3.0);
    }
    provider.insert(d, 8.0);

    let mut agg = SpreadQuoteAggregator::new(
        spread_id,
        &[(a, 1), (b, 1), (c, 1), (d, -1)],
        false,
        2,
        0,
        Box::new(record),
        Rc::new(RefCell::new(VirtualClock::new())),
        false,
        None,
        0,
        false,
        60,
        Some(Box::new(provider)),
        None,
    );

    for (leg, ask) in [
        (a, "1.269999999"),
        (b, "1.269999999"),
        (c, "1.000000002"),
        (d, "1.000000000"),
    ] {
        agg.handle_quote_tick(quote_at(leg, "1.000000000", ask, 1));
    }

    assert_eq!(*handler.lock(), [quote_at(spread_id, "2.24", "2.30", 1)]);
}

#[rstest]
#[case::half_raw_unit(
    2,
    "0.01",
    if FIXED_PRECISION == FIXED_PRECISION_STANDARD {
        [("2.000000000", "2.000000002"), ("1.000000000", "1.000000001")]
    } else {
        [("2.0000000000000000", "2.0000000000000002"), ("1.0000000000000000", "1.0000000000000001")]
    },
    (2.0, 1.0),
    ("1.00", "1.01")
)]
#[cfg_attr(
    feature = "high-precision",
    case::exact_width_off_grid_midpoint(
        2,
        "0.01",
        [("2.00", "2.50"), ("1.1250000000000001", "1.1250000000000001")],
        (1.0, 0.5),
        ("0.99", "1.25")
    )
)]
#[cfg_attr(
    feature = "high-precision",
    case::fractional_raw_width(
        2,
        "0.01",
        [("2.0000000000000000", "2.0200042724609375"), ("1.0050010681152344", "1.0050010681152344")],
        (1.0, 0.5),
        ("0.99", "1.02")
    )
)]
#[case::exact_raw_width(
    2, "0.01", [("2.00", "3.12"), ("1.00", "1.00")], (1.0, 2.0), ("1.00", "2.12")
)]
#[case::mixed_scale_vegas(
    2, "0.01", [("2.00", "2.08"), ("1.00", "1.04")], (-0.125, 0.25), ("0.94", "1.10")
)]
#[cfg_attr(
    feature = "high-precision",
    case::beyond_decimal_width(
        2,
        "0.01",
        [("0.00", "10000000000000.00"), ("1.00", "1.00")],
        (1.0, 2.0),
        ("-1.00", "9999999999999.00")
    )
)]
#[case::recurring_vega_ratio(
    2, "0.01", [("2.00", "3.40"), ("1.00", "1.00")], (0.4375, 0.15625), ("1.25", "2.15")
)]
#[cfg_attr(
    feature = "high-precision",
    case::wide_raw_width(
        2,
        "0.01",
        [("1.9999999999999999", "4.0000000000000001"), ("1.00", "1.00")],
        (1.0, 2.0),
        ("0.99", "3.01")
    )
)]
#[case::noisy_bid(
    2, "0.01", [("2.01", "2.05"), ("1.04", "1.06")], (0.30, 0.15), ("0.97", "0.99")
)]
#[case::off_grid(
    2, "0.01", [("2.01", "2.06"), ("1.04", "1.06")], (0.30, 0.15), ("0.97", "1.00")
)]
#[case::large_scaled_price(
    9,
    "0.000000005",
    [("10000000.000000015", "10000000.000000045"), ("0.000000000", "0.000000000")],
    (1.0, 2.0),
    ("10000000.000000015", "10000000.000000045")
)]
#[case::never_crossed(
    9,
    "0.000000001",
    [("3000000.000000000", "3000000.000000003"), ("0.000000000", "0.000000000")],
    (1.0, 1.0),
    ("3000000.000000001", "3000000.000000002")
)]
#[case::small_vega(
    2, "0.01", [("499.95", "500.05"), ("20.00", "20.00")], (0.001, 0.978), ("431.15", "528.85")
)]
#[case::just_off_grid(
    2, "0.01", [("0.969", "0.991"), ("0.000", "0.000")], (1.0, 2.0), ("0.96", "1.00")
)]
fn test_spread_quote_vega_rounds_to_price_grid(
    #[case] precision: u8,
    #[case] tick: &str,
    #[case] prices: [(&str, &str); 2],
    #[case] vegas: (f64, f64),
    #[case] expected: (&str, &str),
    #[values(false, true)] use_rounder: bool,
) {
    let leg1 = InstrumentId::from("AAPL.XNAS");
    let leg2 = InstrumentId::from("MSFT.XNAS");
    let spread_id = InstrumentId::from("SPREAD.XNAS");
    let (handler, record) = recording_handler();
    let mut provider = MapVegaProvider::new();
    provider.insert(leg1, vegas.0);
    provider.insert(leg2, vegas.1);

    let rounder = use_rounder.then(|| {
        Box::new(FixedTickSchemeRounder::new(Price::from(tick), precision).unwrap())
            as Box<dyn SpreadPriceRounder>
    });

    let mut agg = SpreadQuoteAggregator::new(
        spread_id,
        &[(leg1, 1), (leg2, -1)],
        false,
        precision,
        0,
        Box::new(record),
        Rc::new(RefCell::new(VirtualClock::new())),
        false,
        None,
        0,
        false,
        60,
        Some(Box::new(provider)),
        rounder,
    );

    let ts = UnixNanos::from(1);
    let size = Quantity::from(100);

    for (leg, (bid, ask)) in [leg1, leg2].into_iter().zip(prices) {
        let bid = Price::from(bid);
        let ask = Price::from(ask);
        agg.handle_quote_tick(QuoteTick::new(leg, bid, ask, size, size, ts, ts));
    }

    let expected = QuoteTick::new(
        spread_id,
        Price::from(expected.0),
        Price::from(expected.1),
        size,
        size,
        ts,
        ts,
    );

    assert_eq!(*handler.lock(), vec![expected]);
}

#[rstest]
#[case(0.15, "-1.03", "-0.97")]
#[case(f64::NAN, "-1.20", "-0.80")]
fn test_spread_quote_option_vega_weighting(
    equity_aapl: Equity,
    #[case] vega: f64,
    #[case] bid: &str,
    #[case] ask: &str,
) {
    let instrument = InstrumentAny::Equity(equity_aapl);
    let leg1 = instrument.id();
    let leg2 = InstrumentId::from("MSFT.XNAS");
    let spread_id = InstrumentId::from("SPREAD.XNAS");
    let legs = vec![(leg1, 1_i64), (leg2, -1_i64)];
    let (handler, record) = recording_handler();
    let clock = Rc::new(RefCell::new(VirtualClock::new()));

    let mut vega_provider = MapVegaProvider::new();
    vega_provider.insert(leg1, vega);
    vega_provider.insert(leg2, 0.12);

    let mut agg = SpreadQuoteAggregator::new(
        spread_id,
        &legs,
        false,
        instrument.price_precision(),
        0,
        Box::new(record),
        clock,
        false,
        None,
        0,
        false,
        60,
        Some(Box::new(vega_provider)),
        None,
    );

    let ts = 1_000_000_000;
    agg.handle_quote_tick(quote_at(leg1, "10.00", "10.20", ts));
    agg.handle_quote_tick(quote_at(leg2, "11.00", "11.20", ts));

    assert_eq!(*handler.lock(), [quote_at(spread_id, bid, ask, ts)]);
}

#[rstest]
#[case::missing(None)]
#[case::zero(Some(0.0))]
#[case::nan(Some(f64::NAN))]
#[case::infinite(Some(f64::INFINITY))]
#[case::finite_multiplier_overflow(Some(1e-310))]
fn test_spread_quote_unusable_vega_pricing_uses_component_quotes(
    #[case] vega: Option<f64>,
    #[values(false, true)] had_vega_quote: bool,
) {
    let leg1 = InstrumentId::from("AAPL.XNAS");
    let leg2 = InstrumentId::from("MSFT.XNAS");
    let spread_id = InstrumentId::from("SPREAD.XNAS");
    let (initial_handler, initial_record) = recording_handler();
    let (handler, record) = recording_handler();
    let mut provider = MapVegaProvider::new();
    provider.insert(leg1, 0.15);
    provider.insert(leg2, 0.12);
    let mut unusable_provider = MapVegaProvider::new();
    unusable_provider.insert(leg1, 0.15);
    if let Some(vega) = vega {
        unusable_provider.insert(leg2, vega);
    }

    let mut agg = SpreadQuoteAggregator::new(
        spread_id,
        &[(leg1, 1), (leg2, -1)],
        false,
        2,
        0,
        Box::new(initial_record),
        Rc::new(RefCell::new(VirtualClock::new())),
        false,
        None,
        0,
        false,
        60,
        Some(Box::new(provider)),
        None,
    );

    agg.handle_quote_tick(quote_at(leg1, "10.00", "10.20", 1));
    if had_vega_quote {
        agg.handle_quote_tick(quote_at(leg2, "11.00", "11.20", 1));
    }

    agg.set_historical_mode(false, Box::new(record), Some(Box::new(unusable_provider)));
    agg.handle_quote_tick(quote_at(leg2, "11.00", "11.20", 2));

    let initial_expected = had_vega_quote.then(|| quote_at(spread_id, "-1.03", "-0.97", 1));
    assert_eq!(*initial_handler.lock(), Vec::from_iter(initial_expected));
    assert_eq!(
        *handler.lock(),
        vec![quote_at(spread_id, "-1.20", "-0.80", 2)]
    );
}

#[rstest]
fn test_spread_quote_vega_timeout_ends_at_deadline() {
    let leg1 = InstrumentId::from("AAPL.XNAS");
    let leg2 = InstrumentId::from("MSFT.XNAS");
    let spread_id = InstrumentId::from("SPREAD.XNAS");
    let (handler, record) = recording_handler();
    let mut provider = MapVegaProvider::new();
    provider.insert(leg1, 0.15);
    provider.insert(leg2, 0.12);

    let mut agg = SpreadQuoteAggregator::new(
        spread_id,
        &[(leg1, 1), (leg2, -1)],
        false,
        2,
        0,
        Box::new(record),
        Rc::new(RefCell::new(VirtualClock::new())),
        false,
        None,
        0,
        false,
        60,
        Some(Box::new(provider)),
        None,
    );

    let start = 1_000_000_000;
    let deadline = 61_000_000_000;

    // Locked legs give no vega width, which starts the timeout
    agg.handle_quote_tick(quote_at(leg1, "10.10", "10.10", start));
    agg.handle_quote_tick(quote_at(leg2, "11.10", "11.10", start));
    agg.handle_quote_tick(quote_at(leg1, "10.00", "10.20", deadline - 1));
    agg.handle_quote_tick(quote_at(leg2, "11.00", "11.20", deadline));

    assert_eq!(
        *handler.lock(),
        vec![
            quote_at(spread_id, "-1.00", "-1.00", start),
            quote_at(spread_id, "-1.10", "-0.90", deadline - 1),
            quote_at(spread_id, "-1.03", "-0.97", deadline),
        ]
    );
}

#[rstest]
#[case::ends_at_deadline(3_500_000_000, 4_500_000_000, 4_000_000_000)]
#[case::adds_no_quote(4_200_000_000, 5_500_000_000, 5_000_000_000)]
fn test_spread_quote_historical_timer_vega_timeout(
    #[case] update_ts: u64,
    #[case] close_ts: u64,
    #[case] resumed_ts: u64,
) {
    let leg1 = InstrumentId::from("AAPL.XNAS");
    let leg2 = InstrumentId::from("MSFT.XNAS");
    let spread_id = InstrumentId::from("SPREAD.XNAS");
    let (handler, record) = recording_handler();
    let mut provider = MapVegaProvider::new();
    provider.insert(leg1, 0.15);
    provider.insert(leg2, 0.12);

    let agg = SpreadQuoteAggregator::new(
        spread_id,
        &[(leg1, 1), (leg2, -1)],
        false,
        2,
        0,
        Box::new(record),
        Rc::new(RefCell::new(VirtualClock::new())),
        true,
        Some(1),
        0,
        false,
        2,
        Some(Box::new(provider)),
        None,
    );

    let rc = Rc::new(RefCell::new(agg));
    rc.borrow_mut().prepare_for_timer_mode(&rc);

    // The 2s build runs at 2.5s on the clock, and its timeout ends at 4s
    for (leg, bid, ask, ts) in [
        (leg1, "10.10", "10.10", 1_500_000_000),
        (leg2, "11.10", "11.10", 1_500_000_000),
        (leg1, "10.00", "10.20", 2_500_000_000),
        (leg2, "11.00", "11.20", update_ts),
        (leg1, "10.00", "10.20", close_ts),
    ] {
        rc.borrow_mut()
            .handle_quote_tick(quote_at(leg, bid, ask, ts));
    }

    assert_eq!(
        *handler.lock(),
        vec![
            quote_at(spread_id, "-1.00", "-1.00", 2_000_000_000),
            quote_at(spread_id, "-1.10", "-0.90", 3_000_000_000),
            quote_at(spread_id, "-1.03", "-0.97", resumed_ts),
        ]
    );
}
