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

//! Common types, constants, and utilities for the Binance adapter.

pub mod bar;
pub mod consts;
pub mod credential;
pub mod dispatch;
pub mod encoder;
pub mod enums;
pub mod error;
pub mod execution;
pub mod fees;
pub mod instruments;
pub mod models;
pub mod parse;
pub mod status;
pub mod symbol;
pub mod urls;

pub(crate) mod failure;
pub(crate) mod http;
pub(crate) mod http_weights;
pub(crate) mod requests;

pub(crate) mod websocket;

#[cfg(test)]
pub mod testing;
