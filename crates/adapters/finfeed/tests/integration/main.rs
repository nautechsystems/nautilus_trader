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

//! FinFeed integration tests and local HTTP peer support.

mod bar_polling;
mod book_history;
mod book_polling;
mod data;
mod delivery;
mod dst;
mod exchange_ohlcv;
mod flat_file_ohlcv;
mod kalshi;
mod lifecycle;
mod live;
mod node;
mod polling;
mod websocket;

mod workload;
