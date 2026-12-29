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

#[path = "matching_engine/cache_database.rs"]
mod cache_database;
mod client;
mod exec_engine;
mod manager;
mod matching;
mod matching_engine;
mod models;
mod order_emulator;
mod protection;
mod reconciliation;
mod trailing;

#[cfg(feature = "python")]
mod python;

use nautilus_model::orders::OrderAny;

fn trailing_stop_is_activated(order: &OrderAny) -> bool {
    match order {
        OrderAny::TrailingStopMarket(inner) => inner.is_activated,
        OrderAny::TrailingStopLimit(inner) => inner.is_activated,
        other => panic!("Expected trailing stop, was {other:?}"),
    }
}
