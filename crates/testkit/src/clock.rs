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

//! Fixtures for controlling paused time around real I/O.

use std::{future::Future, sync::mpsc, time::Duration};

/// Runs a future while preventing Tokio from automatically advancing paused time.
///
/// Requires a paused current-thread Tokio runtime. Explicit clock advances remain available.
/// The blocking task bounds the operation with a wall-clock deadline, and releases the clock
/// asynchronously when the future completes.
///
/// # Panics
///
/// Panics if the operation has not completed within 60 seconds, using `description` in the message.
pub async fn with_clock_hold<F: Future>(description: &str, future: F) -> F::Output {
    let (release, hold) = mpsc::channel::<()>();
    let watchdog = tokio::task::spawn_blocking(move || hold.recv_timeout(Duration::from_secs(60)));
    let result = tokio::select! {
        result = future => result,
        _ = watchdog => panic!("{description}: timed out waiting for test operation"),
    };
    drop(release);
    result
}
