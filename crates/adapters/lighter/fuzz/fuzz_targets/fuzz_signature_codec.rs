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

//! Fuzz the Schnorr signature byte codec.
//!
//! `Signature::from_le_bytes_reduce` accepts any 80 bytes and reduces each
//! 40-byte half into the canonical scalar field. The fuzz target asserts:
//!
//! - The decoded signature is canonical (`is_canonical` is the post-condition
//!   of `from_le_bytes_reduce`).
//! - Re-encoding via `to_le_bytes` produces canonical limbs whose decode is
//!   idempotent.
//!
//! Catches any decoder regression that leaves the result non-canonical or
//! breaks the encode-decode round trip.

use nautilus_lighter::signing::schnorr::{SIG_BYTES, Signature};
use nautilus_live::fuzz::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if data.len() < SIG_BYTES {
        return;
    }
    let mut buf = [0_u8; SIG_BYTES];
    buf.copy_from_slice(&data[..SIG_BYTES]);

    let sig = Signature::from_le_bytes_reduce(buf);
    assert!(
        sig.is_canonical(),
        "from_le_bytes_reduce must always yield canonical scalars",
    );

    let bytes = sig.to_le_bytes();
    let sig2 = Signature::from_le_bytes_reduce(bytes);
    assert_eq!(
        sig, sig2,
        "encode-decode round trip must be idempotent on canonical sigs",
    );
});
