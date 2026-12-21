// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2026 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  you may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
//
//  Unless required by applicable law or agreed to in writing, software
//  distributed under the License is distributed on an "AS IS" BASIS,
//  WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
//  See the License for the specific language governing permissions and
//  limitations under the License.
// -------------------------------------------------------------------------------------------------

//! Binance Portfolio Margin (PAPI) transport.
//!
//! Portfolio Margin trades USD-M, COIN-M, and cross-Margin products through one shared-margin
//! account on the PAPI service. The transport provides signed REST requests and a private
//! WebSocket stream. Callers supply a consumer to reconcile account and execution state at
//! startup and after a socket replacement.

pub mod http;
pub mod websocket;

mod serialization;
