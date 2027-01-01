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

#![no_main]

//! Fuzz the Poseidon2 sponge across arbitrary input lengths and squeeze
//! sizes.
//!
//! The first byte of the input selects `num_outputs in 0..=255`; the
//! remainder is interpreted as a little-endian sequence of 8-byte chunks
//! reduced into Goldilocks. Inputs whose remainder is not a multiple of 8
//! are truncated.
//!
//! Asserts that:
//!
//! - The sponge does not panic on any input length / squeeze count.
//! - Output length matches the requested `num_outputs`.
//! - Two invocations on the same input produce the same digest
//!   (determinism).

use nautilus_lighter::signing::{field::Fp, hash::hash_n_to_m_no_pad};
use nautilus_live::fuzz::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if data.is_empty() {
        return;
    }
    let num_outputs = data[0] as usize;
    let body = &data[1..];

    let chunk_count = body.len() / 8;
    let mut input = Vec::with_capacity(chunk_count);
    for i in 0..chunk_count {
        let mut chunk = [0_u8; 8];
        chunk.copy_from_slice(&body[i * 8..(i + 1) * 8]);
        input.push(Fp::from_u64_reduce(u64::from_le_bytes(chunk)));
    }

    let out1 = hash_n_to_m_no_pad(&input, num_outputs);
    assert_eq!(out1.len(), num_outputs, "sponge output length mismatch");

    let out2 = hash_n_to_m_no_pad(&input, num_outputs);
    assert_eq!(out1, out2, "sponge non-deterministic on identical input");
});
