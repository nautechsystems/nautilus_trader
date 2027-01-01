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

//! Execution client implementation for Interactive Brokers.

pub mod account;
pub mod conditions;
pub mod core;
pub mod parse;
pub mod transform;

mod commands;
mod fill_matcher;
mod incarnations;
mod order_meaning;
mod order_references;
mod order_state;
mod report_hold;
mod reports;
mod spec_gap;
mod spreads;
mod unconfirmed_orders;
mod updates;

#[cfg(test)]
mod spec_evidence;

pub use core::InteractiveBrokersExecutionClient;
