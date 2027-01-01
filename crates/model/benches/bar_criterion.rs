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

//! Bar type parsing and the time bar boundaries that bar aggregators and backtest replay compute.

use std::{hint::black_box, str::FromStr};

use criterion::{Criterion, criterion_group, criterion_main};
use jiff::{Timestamp, tz::TimeZone};
use nautilus_model::data::bar::{BarType, get_bar_interval_ns, get_time_bar_bounds};

const BAR_TYPES: [(&str, &str); 4] = [
    ("second", "AUD/USD.SIM-15-SECOND-BID-INTERNAL"),
    ("minute", "AUD/USD.SIM-5-MINUTE-BID-INTERNAL"),
    ("day", "AUD/USD.SIM-1-DAY-BID-INTERNAL"),
    ("month", "AUD/USD.SIM-1-MONTH-BID-INTERNAL"),
];

fn bench_time_bars(c: &mut Criterion) {
    let now = Timestamp::from_second(1_700_000_123).unwrap();
    let mut group = c.benchmark_group("bar/time_bar_bounds");

    for (name, value) in BAR_TYPES {
        let bar_type = BarType::from(value);
        let (previous, start, next) =
            get_time_bar_bounds(now, &bar_type, None, &TimeZone::UTC, None);
        assert!(previous < start && start <= now && now < next);

        group.bench_function(name, |b| {
            b.iter(|| {
                get_time_bar_bounds(
                    black_box(now),
                    black_box(&bar_type),
                    None,
                    &TimeZone::UTC,
                    None,
                )
            });
        });
    }

    group.finish();

    let minute = BarType::from(BAR_TYPES[1].1);
    assert_eq!(get_bar_interval_ns(&minute).as_u64(), 300_000_000_000);
    c.bench_function("bar/interval_ns", |b| {
        b.iter(|| get_bar_interval_ns(black_box(&minute)));
    });
}

fn bench_parse(c: &mut Criterion) {
    let mut group = c.benchmark_group("bar/type_from_str");

    for (name, value) in [
        ("standard", "AUD/USD.SIM-5-MINUTE-BID-INTERNAL"),
        (
            "composite",
            "AUD/USD.SIM-5-MINUTE-BID-INTERNAL@1-MINUTE-EXTERNAL",
        ),
    ] {
        assert_eq!(BarType::from_str(value).unwrap().to_string(), value);

        group.bench_function(name, |b| {
            b.iter(|| BarType::from_str(black_box(value)).unwrap());
        });
    }

    group.finish();
}

criterion_group!(benches, bench_time_bars, bench_parse);
criterion_main!(benches);
