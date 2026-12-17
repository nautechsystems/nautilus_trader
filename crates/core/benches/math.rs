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

//! Yield curve interpolation at a quoted tenor and between adjacent tenors.

use std::hint::black_box;

use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use nautilus_core::math::quadratic_interpolation;

fn bench_quadratic_interpolation(c: &mut Criterion) {
    let mut group = c.benchmark_group("quadratic_interpolation");
    let rates = [0.01, 0.02, 0.03, 0.04, 0.05];

    for (spacing, step) in [("quarterly", 0.25), ("close", 2.0_f64.powi(-28))] {
        let tenors = [0.0, 1.0, 2.0, 3.0, 4.0].map(|i| 0.25 + i * step);
        for (name, x, expected) in [
            ("sample", tenors[2], rates[2]),
            ("midpoint", tenors[2] + step / 2.0, 0.035),
        ] {
            let result = quadratic_interpolation(x, &tenors, &rates);
            assert!((result - expected).abs() < f64::EPSILON);
            group.bench_with_input(BenchmarkId::new(spacing, name), &x, |b, &x| {
                b.iter(|| {
                    quadratic_interpolation(black_box(x), black_box(&tenors), black_box(&rates))
                });
            });
        }
    }

    group.finish();
}

criterion_group!(benches, bench_quadratic_interpolation);
criterion_main!(benches);
