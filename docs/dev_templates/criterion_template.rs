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

//! Criterion benchmark template.
//!
//! Copy this file into the target crate's `benches/` directory, for example
//! `crates/core/benches/sum_bytes_criterion.rs`. Replace `sum_bytes` and `prepare_data` with
//! your workload and setup. Adjust the names and imports to match.
//!
//! In the crate's `Cargo.toml`, add `criterion = { workspace = true }` under `[dev-dependencies]`
//! if missing, then register the benchmark.
//!
//! ```toml
//! [[bench]]
//! name = "sum_bytes_criterion"
//! path = "benches/sum_bytes_criterion.rs"
//! harness = false
//! ```
//!
//! Run the example from the workspace root.
//!
//! ```bash
//! cargo bench -p nautilus-core --bench sum_bytes_criterion
//! ```

use std::hint::black_box;

use criterion::{Criterion, criterion_group, criterion_main};

fn sum_bytes(input: &[u8]) -> usize {
    input.iter().map(|&byte| usize::from(byte)).sum()
}

fn prepare_data() -> Vec<u8> {
    (0_u8..=255).collect()
}

fn bench_sum_bytes(c: &mut Criterion) {
    let data = prepare_data();

    c.bench_function("sum_bytes", |b| {
        b.iter(|| sum_bytes(black_box(&data)));
    });
}

criterion_group!(benches, bench_sum_bytes);
criterion_main!(benches);
