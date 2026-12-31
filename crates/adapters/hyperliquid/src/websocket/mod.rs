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

pub mod client;
pub mod dispatch;
pub mod enums;
pub mod error;
pub mod handler;
pub mod messages;
pub mod parse;
pub mod post;

pub(crate) mod book;
pub(crate) mod trades;

mod l2;
mod rate_limits;
mod reconciliation;

pub(crate) const DATA_STREAMS_ENDPOINT: &str = "hyperliquid-data-streams";
pub(crate) const USER_STREAMS_ENDPOINT: &str = "hyperliquid-user-streams";

pub use client::HyperliquidWebSocketClient;
pub use enums::HyperliquidWsChannel;
pub use error::HyperliquidWsError;
pub use handler::HandlerCommand;
pub use messages::{ExecutionReport, NautilusWsMessage};
