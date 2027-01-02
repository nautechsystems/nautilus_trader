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

//! Fuzz `hash_auth_message` against arbitrary UTF-8 strings.
//!
//! `hash_auth_message` is reachable from any caller passing an
//! externally-derived message. It MUST never panic and MUST return either a
//! 40-byte digest or a typed `MessageEncoding` error.
//!
//! Inputs that fail UTF-8 are skipped; the production callers only feed
//! ASCII through `auth_token_message`, but fuzzing across arbitrary
//! Unicode catches any unsafe slicing or unchecked decode in the limb-pack
//! path that future callers might exercise.

use nautilus_lighter::signing::auth_token::hash_auth_message;
use nautilus_live::fuzz::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(s) = std::str::from_utf8(data) else {
        return;
    };
    let _ = hash_auth_message(s);
});
