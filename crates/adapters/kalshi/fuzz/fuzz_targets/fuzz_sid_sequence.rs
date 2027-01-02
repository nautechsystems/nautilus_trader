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

use nautilus_kalshi::websocket::handler::advance_sid_sequence;
use nautilus_live::fuzz::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let (words, _) = data.as_chunks::<16>();
    for pair in words {
        let (previous, seq) = pair.split_at(8);
        let previous = u64::from_le_bytes(previous.try_into().unwrap());
        let seq = u64::from_le_bytes(seq.try_into().unwrap());
        let decision = advance_sid_sequence(previous, seq);
        assert_eq!(decision, advance_sid_sequence(previous, seq));
        match decision {
            None => assert!(seq <= previous, "stale sequence was accepted"),
            Some(false) => assert_eq!(seq, previous + 1, "contiguous sequence reported a gap"),
            Some(true) => assert!(
                previous.checked_add(1).is_none_or(|next| seq > next),
                "gap decision was not a skip"
            ),
        }
    }
});
