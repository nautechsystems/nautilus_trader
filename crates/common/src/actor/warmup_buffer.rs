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

//! Live bars an actor holds back while its `update_subscriptions` bar requests are pending.

use std::{cell::RefCell, collections::VecDeque, rc::Rc};

use ahash::AHashMap;
use nautilus_core::{UUID4, UnixNanos};
use nautilus_model::data::{Bar, BarType};

use crate::{
    cache::fifo::FifoCacheMap,
    messages::data::{DataResponse, DataResponseEnvelope},
    msgbus,
};

/// The live bars one hold takes before it fails the requests holding it.
const WARMUP_HELD_CAPACITY: usize = 10_000;

/// The most history bars a hold counts as already delivered, evicting the oldest, so a live copy
/// of an evicted bar is delivered.
const WARMUP_HISTORY_CAPACITY: usize = 10_000;

/// Holds an actor's live time bars while its `update_subscriptions` bar requests are pending.
///
/// Each bar type a request names gets a hold, which ends when no request holding it is pending.
/// The bars of the ended holds are then released in arrival order, minus one live copy per history
/// bar the requests delivered with the same bar type and `ts_event`, the rule the data engine
/// applies to its bar aggregator warmups. Clones share the buffer, so a subscription handler can
/// hold what the actor releases.
#[derive(Clone, Debug, Default)]
pub(super) struct BarWarmupBuffer(Rc<RefCell<WarmupState>>);

/// The holds by bar type, and the held bars of all of them in arrival order, each with the count
/// of actor lifecycle transitions when it arrived.
#[derive(Debug, Default)]
struct WarmupState {
    holds: AHashMap<BarType, Hold>,
    held: Vec<(Bar, u64)>,
    released: VecDeque<(Bar, u64)>,
    lifecycle: u64,
}

#[derive(Debug)]
struct Hold {
    requests: Vec<UUID4>,
    held_count: usize,
    counted: FifoCacheMap<UnixNanos, u32, WARMUP_HISTORY_CAPACITY>,
}

impl BarWarmupBuffer {
    /// Starts holding the live bars of each of `bar_types` for `request_id`.
    ///
    /// Joining a full hold, whose failure waits for a queued drain, fails `request_id` too.
    pub(super) fn open(&self, request_id: UUID4, bar_types: impl IntoIterator<Item = BarType>) {
        let mut full = None;

        for bar_type in bar_types {
            let mut state = self.0.borrow_mut();
            let hold = state.holds.entry(bar_type).or_insert_with(|| Hold {
                requests: Vec::new(),
                held_count: 0,
                counted: FifoCacheMap::new(),
            });
            hold.requests.push(request_id);

            if hold.held_count == WARMUP_HELD_CAPACITY {
                full = Some(bar_type);
            }
        }

        if let Some(bar_type) = full {
            fail_requests(bar_type, &[request_id]);
        }
    }

    /// Holds a live `bar` when a pending request holds its bar type, and returns whether it did.
    ///
    /// The bar that fills a hold fails the requests holding it through their response handlers,
    /// so the actor learns the warmup failed before the held bars are released. Under queued
    /// delivery that failure waits for a drain, and the full hold drops the bars that arrive
    /// before it.
    pub(super) fn hold(&self, bar: &Bar) -> bool {
        let bar_type = bar.bar_type;
        let failed = {
            let mut state = self.0.borrow_mut();
            let WarmupState {
                holds,
                held,
                lifecycle,
                ..
            } = &mut *state;
            let Some(hold) = holds.get_mut(&bar_type) else {
                return false;
            };

            if hold.held_count == WARMUP_HELD_CAPACITY {
                log::warn!("Dropped live bar {bar}, the warmup hold for {bar_type} is full");
                return true;
            }
            held.push((*bar, *lifecycle));
            hold.held_count += 1;

            if hold.held_count < WARMUP_HELD_CAPACITY {
                return true;
            }
            hold.requests.clone()
        };

        fail_requests(bar_type, &failed);
        true
    }

    /// Counts the history bars of `response` and, when it completes its request, releases the
    /// bars of the holds no other pending request keeps open.
    pub(super) fn complete(&self, response: &DataResponseEnvelope) {
        let request_id = response.correlation_id();
        let mut state = self.0.borrow_mut();
        let WarmupState {
            holds,
            held,
            released,
            ..
        } = &mut *state;

        if let Some(DataResponse::Bars(bars)) = response.response() {
            for bar in bars.data.iter() {
                let Some(hold) = holds
                    .get_mut(&bar.bar_type)
                    .filter(|hold| hold.requests.contains(request_id))
                else {
                    continue;
                };

                match hold.counted.get_mut(&bar.ts_event) {
                    Some(count) => *count += 1,
                    None => hold.counted.insert(bar.ts_event, 1),
                }
            }
        }

        if !response.completed() {
            return;
        }

        for hold in holds.values_mut() {
            hold.requests.retain(|held_for| held_for != request_id);
        }
        let mut ended: AHashMap<BarType, Hold> = holds
            .extract_if(|_, hold| hold.requests.is_empty())
            .collect();

        if ended.is_empty() {
            return;
        }

        held.retain(|(bar, lifecycle)| {
            let Some(hold) = ended.get_mut(&bar.bar_type) else {
                return true;
            };

            match hold.counted.get_mut(&bar.ts_event) {
                Some(count) if *count > 0 => *count -= 1,
                _ => released.push_back((*bar, *lifecycle)),
            }
            false
        });
    }

    /// Drops the bars held or awaiting release for `bar_type`, and keeps holding.
    pub(super) fn drop_held(&self, bar_type: BarType) {
        let mut state = self.0.borrow_mut();
        let WarmupState {
            holds,
            held,
            released,
            ..
        } = &mut *state;

        if let Some(hold) = holds.get_mut(&bar_type) {
            hold.held_count = 0;
            held.retain(|(bar, _)| bar.bar_type != bar_type);
        }
        released.retain(|(bar, _)| bar.bar_type != bar_type);
    }

    /// Records a lifecycle transition of the actor.
    pub(super) fn advance_lifecycle(&self) {
        self.0.borrow_mut().lifecycle += 1;
    }

    /// Returns the next released bar, and whether it arrived after the actor's last lifecycle
    /// transition.
    pub(super) fn next_released(&self) -> Option<(Bar, bool)> {
        let mut state = self.0.borrow_mut();
        let (bar, lifecycle) = state.released.pop_front()?;
        Some((bar, lifecycle == state.lifecycle))
    }

    pub(super) fn clear(&self) {
        *self.0.borrow_mut() = WarmupState::default();
    }
}

// Fails `requests` through their response handlers, which the actor runs before the bars held
// for `bar_type`
fn fail_requests(bar_type: BarType, requests: &[UUID4]) {
    log::warn!("Warmup hold for {bar_type} is full, failing requests {requests:?}");
    let reason = format!("Warmup hold for {bar_type} reached {WARMUP_HELD_CAPACITY} live bars");

    for request_id in requests {
        msgbus::send_response_envelope(&DataResponseEnvelope::terminal(
            *request_id,
            Some(reason.clone()),
        ));
    }
}
