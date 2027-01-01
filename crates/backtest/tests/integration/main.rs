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

mod account_retention;
mod backtest_engine;
mod canonical_backtest_workloads;
mod config;
mod data_client;
mod exchange;
mod execution_client;
mod modules;
mod netting_fill_void;
mod option_chain_backtest;
mod result;
mod spot_returns;
mod spread_execution;

#[cfg(feature = "streaming")]
mod backtest_node;
#[cfg(feature = "streaming")]
mod backtest_node_workload;
#[cfg(feature = "examples")]
mod examples;
#[cfg(feature = "python")]
mod python;

use std::thread::{self, ThreadId};

use log::{Level, LevelFilter, Log, Metadata, Record};
use parking_lot::{Mutex, MutexGuard};

struct CaptureState {
    thread_id: Option<ThreadId>,
    max_level: LevelFilter,
    messages: Vec<(Level, String)>,
}

struct CapturingLogger {
    state: Mutex<CaptureState>,
}

impl CapturingLogger {
    fn start(&self, thread_id: ThreadId, max_level: LevelFilter) {
        let mut state = self.state.lock();
        state.thread_id = Some(thread_id);
        state.max_level = max_level;
        state.messages.clear();
    }

    fn stop(&self) {
        let mut state = self.state.lock();
        state.thread_id = None;
        state.max_level = LevelFilter::Warn;
        state.messages.clear();
    }

    fn messages(&self) -> Vec<(Level, String)> {
        self.state.lock().messages.clone()
    }
}

impl Log for CapturingLogger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.level() <= self.state.lock().max_level
    }

    fn log(&self, record: &Record<'_>) {
        let mut state = self.state.lock();
        if record.level() <= state.max_level && state.thread_id == Some(thread::current().id()) {
            state
                .messages
                .push((record.level(), record.args().to_string()));
        }
    }

    fn flush(&self) {}
}

static CAPTURING_LOGGER: CapturingLogger = CapturingLogger {
    state: Mutex::new(CaptureState {
        thread_id: None,
        max_level: LevelFilter::Warn,
        messages: Vec::new(),
    }),
};
static CAPTURING_LOGGER_LOCK: Mutex<()> = Mutex::new(());

pub(crate) struct LogCaptureGuard {
    _lock: MutexGuard<'static, ()>,
}

impl LogCaptureGuard {
    pub(crate) fn messages(&self) -> Vec<(Level, String)> {
        CAPTURING_LOGGER.messages()
    }
}

impl Drop for LogCaptureGuard {
    fn drop(&mut self) {
        CAPTURING_LOGGER.stop();
    }
}

pub(crate) fn start_log_capture() -> LogCaptureGuard {
    start_log_capture_with_level(LevelFilter::Warn)
}

pub(crate) fn start_log_capture_with_level(max_level: LevelFilter) -> LogCaptureGuard {
    let lock = CAPTURING_LOGGER_LOCK.lock();
    let _ = log::set_logger(&CAPTURING_LOGGER);
    log::set_max_level(max_level);
    CAPTURING_LOGGER.start(thread::current().id(), max_level);
    LogCaptureGuard { _lock: lock }
}
