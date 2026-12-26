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

//! [GridNews](https://www.gridnews.io/docs/introduction?ref=nautilus) data for NautilusTrader.
//!
//! # Feature Flags
//!
//! - `extension-module`: Build Python bindings for the NautilusTrader extension.
//! - `python`: Expose the live-node config, factory, and news event types through PyO3.
//! - `simulation`: Run the REST and WebSocket transports and adapter tasks under deterministic
//!   simulation.

pub mod config;
pub mod data;
pub mod factories;
pub mod news;

mod http;
mod stream;

#[cfg(feature = "python")]
pub mod python;

const API_KEY_HEADER: &str = "X-API-Key";
