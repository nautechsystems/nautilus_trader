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

//! iai benchmark template.
//!
//! Copy this file into the target crate's `benches/` directory, for example
//! `crates/core/benches/sum_bytes_iai.rs`. Replace `bench_sum_bytes` with a function that takes no
//! arguments. Adjust the names and imports to match.
//!
//! In the crate's `Cargo.toml`, add `iai = { workspace = true }` under `[dev-dependencies]`
//! if missing, then register the benchmark.
//!
//! ```toml
//! [[bench]]
//! name = "sum_bytes_iai"
//! path = "benches/sum_bytes_iai.rs"
//! harness = false
//! ```
//!
//! Use a Linux host with Valgrind and `setarch` installed. The host must allow iai to run
//! `setarch -R` to disable address space layout randomization for the benchmark process.
//!
//! Run the example from the workspace root with cache simulation enabled so Cachegrind
//! reports the counters iai requires.
//!
//! ```bash
//! VALGRIND_OPTS="${VALGRIND_OPTS:+$VALGRIND_OPTS }--cachegrind:cache-sim=yes" \
//!     cargo bench -p nautilus-core --bench sum_bytes_iai
//! ```

use std::hint::black_box;

fn bench_sum_bytes() -> usize {
    let input = black_box(&[1_u8; 256]);
    input.iter().map(|&byte| usize::from(byte)).sum()
}

iai::main!(bench_sum_bytes);
