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

//! Core constants shared across the Interactive Brokers adapter components.

use std::sync::LazyLock;

use nautilus_model::identifiers::{ClientId, Venue};
use ustr::Ustr;

/// Short-form venue identifier string used as the canonical venue and client ID.
pub const IB: &str = "IB";

/// Static venue instance.
pub static IB_VENUE: LazyLock<Venue> = LazyLock::new(|| Venue::new(Ustr::from(IB)));

/// Static client ID instance.
pub static IB_CLIENT_ID: LazyLock<ClientId> = LazyLock::new(|| ClientId::new(Ustr::from(IB)));

/// Default host for IB Gateway/TWS.
pub const DEFAULT_HOST: &str = "127.0.0.1";

/// Default port for IB Gateway.
pub const DEFAULT_PORT: u16 = 4002;

/// Default port for TWS.
pub const DEFAULT_TWS_PORT: u16 = 7497;

/// Default client ID.
pub const DEFAULT_CLIENT_ID: i32 = 1;

pub(crate) const HISTORICAL_TICK_DEFAULT_LIMIT: usize = 10_000;

/// The most ticks IB is asked for in one historical tick page.
pub(crate) const HISTORICAL_TICK_PAGE_SIZE: usize = 1_000;

/// Seconds the execution client waits before re-binding `order_update_stream` after
/// the stream ended or yielded a terminal error (in ibapi a decode error ends the
/// subscription).
pub const ORDER_UPDATE_REBIND_DELAY_SECS: u64 = 2;

/// Seconds the execution client waits before retrying a failed `order_update_stream`
/// bind.
pub const ORDER_UPDATE_BIND_RETRY_DELAY_SECS: u64 = 5;

/// TWS notice code for its link to IB lost.
pub const CONNECTIVITY_LOST_CODE: i32 = 1100;

/// TWS notice code for its link to IB restored with market and account data lost: TWS has
/// dropped those requests, and they must be sent again.
pub const CONNECTIVITY_RESTORED_DATA_LOST_CODE: i32 = 1101;

/// TWS notice code for its link to IB restored with market and account data kept.
pub const CONNECTIVITY_RESTORED_DATA_KEPT_CODE: i32 = 1102;

/// TWS notice code for a paper account whose disclaimer dialog waits for acceptance in TWS:
/// TWS sends it, then resets the connection, on every connect until a person accepts the dialog.
pub const PAPER_DISCLAIMER_CODE: i32 = 10141;
