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

//! WebSocket client implementations for Kraken APIs.
//!
//! This module provides WebSocket clients for real-time market data streams:
//!
//! - [`spot_v2`]: Kraken Spot WebSocket v2 API, and the Unified WebSocket for Futures market data
//! - [`futures`]: Kraken Futures WebSocket v1 API

pub mod dispatch;
pub mod error;
pub mod futures;
pub mod spot_v2;
