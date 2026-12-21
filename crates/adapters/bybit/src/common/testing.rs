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

//! Shared fixtures for adapter unit tests.

use std::{fs, path::PathBuf};

use nautilus_core::UnixNanos;
use nautilus_model::instruments::InstrumentAny;

use crate::{
    common::parse::parse_option_instrument,
    http::models::{BybitInstrumentOption, BybitInstrumentOptionResponse},
};

#[cfg(test)]
#[must_use]
/// Loads the named JSON fixture from the Bybit `test_data` directory.
///
/// # Panics
/// Panics if the fixture file cannot be read.
pub fn load_test_json(file_name: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("test_data")
        .join(file_name);
    fs::read_to_string(path).expect("failed to load Bybit test fixture")
}

pub(crate) fn eth_option_definition() -> BybitInstrumentOption {
    let json = load_test_json("http_get_instruments_option_eth_price_steps.json");
    let mut response: BybitInstrumentOptionResponse = serde_json::from_str(&json).unwrap();
    response.result.list.remove(0)
}

pub(crate) fn eth_option_instrument(ts_init: UnixNanos) -> InstrumentAny {
    parse_option_instrument(&eth_option_definition(), ts_init, ts_init).unwrap()
}
