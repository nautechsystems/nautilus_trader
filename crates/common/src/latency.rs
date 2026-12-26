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

//! Latency for simulated trading commands.

use std::fmt::Debug;

use nautilus_core::{DurationNanos, UnixNanos};

use crate::messages::execution::TradingCommand;

/// Determines the delay for each order operation during backtesting.
///
/// Implementations can use fixed delays or vary them to simulate network jitter.
pub trait LatencyModel: Debug {
    /// Returns the latency for order insertion operations.
    ///
    /// `ts_now` is the current clock time (simulation time in backtests).
    /// The command retains its creation timestamp.
    ///
    /// # Errors
    ///
    /// Returns an error if the model cannot produce a valid delay.
    fn get_insert_latency(
        &self,
        command: &TradingCommand,
        ts_now: UnixNanos,
    ) -> anyhow::Result<DurationNanos>;

    /// Returns the latency for order update/modify operations.
    ///
    /// `ts_now` is the current clock time (simulation time in backtests).
    /// The command retains its creation timestamp.
    ///
    /// # Errors
    ///
    /// Returns an error if the model cannot produce a valid delay.
    fn get_update_latency(
        &self,
        command: &TradingCommand,
        ts_now: UnixNanos,
    ) -> anyhow::Result<DurationNanos>;

    /// Returns the latency for order delete/cancel operations.
    ///
    /// `ts_now` is the current clock time (simulation time in backtests).
    /// The command retains its creation timestamp.
    ///
    /// # Errors
    ///
    /// Returns an error if the model cannot produce a valid delay.
    fn get_delete_latency(
        &self,
        command: &TradingCommand,
        ts_now: UnixNanos,
    ) -> anyhow::Result<DurationNanos>;

    /// Returns the base latency, or zero if the model has no separate base delay.
    ///
    /// Each operation already includes any base latency in its reported delay.
    fn get_base_latency(&self) -> DurationNanos {
        DurationNanos::ZERO
    }
}
