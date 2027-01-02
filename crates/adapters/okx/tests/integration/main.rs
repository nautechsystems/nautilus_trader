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

#![allow(
    clippy::too_many_lines,
    reason = "integration tests combine arrange-act-assert flows that exceed the default threshold"
)]

mod account_bills;
mod book_lifecycle;
mod common;
mod config;
mod credential;
mod data_client;
mod dst;
mod exec_client;
mod factories;
mod http;
mod node;
mod python;
mod reconnect;
mod websocket;
