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

//! What the transition tables share: how they report an event a table does not expect.

use std::fmt::Display;

/// The prefix of the warning every table logs for a gap: an event its table does not expect in its
/// current state. The warning names the machine, the full state and the event, so it reads as a
/// proposed table row.
const SPEC_GAP_PREFIX: &str = "spec gap";

/// Logs a gap in `machine`'s table: `event` arrived in `state`.
pub(super) fn warn_spec_gap(machine: &str, state: &dyn Display, event: &dyn Display) {
    let message = spec_gap_message(machine, state, event);
    #[cfg(test)]
    GAPS.with(|gaps| gaps.borrow_mut().push(message.clone()));
    log::warn!("{message}");
}

#[cfg(test)]
thread_local! {
    /// The gaps this thread logged, for the tables' tests.
    static GAPS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The gaps this thread logged since the last call.
#[cfg(test)]
pub(super) fn take_gaps() -> Vec<String> {
    GAPS.with(|gaps| std::mem::take(&mut *gaps.borrow_mut()))
}

fn spec_gap_message(machine: &str, state: &dyn Display, event: &dyn Display) -> String {
    format!("{SPEC_GAP_PREFIX}: {machine}: state {state}, event {event}")
}

#[cfg(test)]
mod tests;
