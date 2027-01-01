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

use std::{collections::BTreeMap, sync::LazyLock};

use nautilus_derive::signing::nonce::{NonceError, NonceManager};
use nautilus_live::fuzz::fuzz_target;
use parking_lot::Mutex;

const CHUNK_LEN: usize = 17;
const MAX_STEPS: usize = 256;
const NONCE_FUTURE_NS: u64 = 60 * 60 * 1_000_000_000;
const WALLET_A_LOWER: &str = "0x000000000000000000000000000000000000aaaa";
const WALLET_A_UPPER: &str = "0x000000000000000000000000000000000000AAAA";
const WALLET_B_LOWER: &str = "0x000000000000000000000000000000000000bbbb";
const WALLET_B_UPPER: &str = "0x000000000000000000000000000000000000BBBB";

static EXPECTED_LAST: LazyLock<Mutex<BTreeMap<(String, u64), u64>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

fuzz_target!(|data: &[u8]| {
    let managers = [NonceManager::new(), NonceManager::new()];
    let mut expected_last = EXPECTED_LAST.lock();

    let (chunks, _remainder) = data.as_chunks::<CHUNK_LEN>();

    for chunk in chunks.iter().take(MAX_STEPS) {
        let manager = &managers[usize::from(chunk[0] & 1)];
        let wallet = wallet_from_selector(chunk[0] >> 1);
        let subaccount_id = read_u64(chunk, 1) % 4;
        let now_ns = read_u64(chunk, 9);
        let key = (wallet.to_ascii_lowercase(), subaccount_id);
        let last = expected_last.get(&key).copied();
        let candidate = match last {
            None => Some(now_ns),
            Some(last) if now_ns > last => Some(now_ns),
            Some(last) => last.checked_add(1),
        };
        let expected = match candidate {
            _ if now_ns == u64::MAX => Err(NonceError::NonceOverflow),
            None | Some(u64::MAX) => Err(NonceError::NonceOverflow),
            Some(nonce) if u128::from(nonce) > u128::from(now_ns) + u128::from(NONCE_FUTURE_NS) => {
                Err(NonceError::OutsideWindow { nonce, now_ns })
            }
            Some(nonce) => Ok(nonce),
        };
        let actual = manager.next_nonce_at(wallet, subaccount_id, now_ns);

        assert_eq!(actual, expected, "next nonce diverged from model");
        if let Ok(nonce) = actual {
            expected_last.insert(key, nonce);
            assert_eq!(
                manager.last_issued(wallet, subaccount_id),
                Some(nonce),
                "successful allocation must update shared state",
            );
        } else {
            assert_eq!(
                manager.last_issued(wallet, subaccount_id),
                last,
                "failed allocation must preserve shared state",
            );
        }
    }
});

fn wallet_from_selector(selector: u8) -> &'static str {
    match selector % 4 {
        0 => WALLET_A_LOWER,
        1 => WALLET_A_UPPER,
        2 => WALLET_B_LOWER,
        _ => WALLET_B_UPPER,
    }
}

fn read_u64(data: &[u8], offset: usize) -> u64 {
    let mut buf = [0_u8; 8];
    buf.copy_from_slice(&data[offset..offset + 8]);
    u64::from_le_bytes(buf)
}
