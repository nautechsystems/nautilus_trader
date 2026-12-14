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

use super::{dispatch, indicators::Indicators, storage::Payload};
use crate::{cache::fifo::FifoCacheMap, messages::data::DataResponseEnvelope, msgbus};

/// The live bars one hold takes before it fails the requests holding it.
const WARMUP_HELD_CAPACITY: usize = 10_000;

/// The most history bars a hold counts as already delivered, evicting the oldest, so a live copy
/// of an evicted bar is delivered.
const WARMUP_HISTORY_CAPACITY: usize = 10_000;

/// A released bar queued for replay to the actor that held it.
///
/// The replay delivers the bar only while it is the next bar to replay, so dropping the held bars
/// of its bar type cancels it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ReleasedBar {
    pub(crate) bar: Bar,
    id: u64,
}

impl Payload for ReleasedBar {}

/// Holds an actor's live time bars while its `update_subscriptions` bar requests are pending.
///
/// Each bar type a request names gets a hold, which ends when no request holding it is pending.
/// The bars of the ended holds are then released in publication order, minus one live copy per
/// history bar of the requests that reached every registered indicator, with the same bar type and
/// `ts_event`, the rule the data engine applies to its bar aggregator warmups. Clones share the
/// buffer, so a subscription handler can hold what the actor releases.
#[derive(Clone, Debug, Default)]
pub(crate) struct BarWarmupBuffer(Rc<RefCell<WarmupState>>);

/// The holds by bar type, the held bars of all of them in publication order, and the released bars
/// awaiting replay. Each bar records the count of actor lifecycle transitions when it arrived.
#[derive(Debug, Default)]
struct WarmupState {
    holds: AHashMap<BarType, Hold>,
    held: Vec<HeldBar>,
    released: VecDeque<Released>,
    // Released bars up to this ID have a queued replay
    replayed_through: u64,
    next_id: u64,
    lifecycle: u64,
    // The failure of each pending request whose hold filled
    failed: AHashMap<UUID4, String>,
    // The request whose history the actor is applying
    history: Option<UUID4>,
}

#[derive(Debug)]
struct Hold {
    requests: Vec<UUID4>,
    held_count: usize,
    counted: FifoCacheMap<UnixNanos, u32, WARMUP_HISTORY_CAPACITY>,
}

#[derive(Debug)]
struct HeldBar {
    bar: Bar,
    lifecycle: u64,
    publication: u64,
}

#[derive(Debug)]
struct Released {
    bar: Bar,
    lifecycle: u64,
    id: u64,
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
            self.fail(bar_type, vec![request_id]);
        }
    }

    /// Holds a live `bar` when a pending request holds its bar type, or while a synchronous
    /// release replays bars of its type, and returns whether it did.
    ///
    /// A held bar takes its place by the publication that delivers it, so a bar that a subscriber
    /// publishes while an earlier bar is still being delivered stays behind it. The bar that fills
    /// a hold fails the requests holding it through their response handlers, so the actor learns
    /// the warmup failed before the held bars are released. Under queued delivery that failure
    /// waits for a drain, and the full hold drops the bars that arrive before it.
    pub(super) fn hold(&self, bar: &Bar) -> bool {
        let bar_type = bar.bar_type;
        let failed = {
            let mut state = self.0.borrow_mut();
            let state = &mut *state;
            let Some(hold) = state.holds.get_mut(&bar_type) else {
                let replaying = state
                    .released
                    .iter()
                    .rev()
                    .take_while(|released| released.id > state.replayed_through)
                    .any(|released| released.bar.bar_type == bar_type);

                if replaying {
                    state.release(*bar, state.lifecycle);
                }
                return replaying;
            };

            if hold.held_count == WARMUP_HELD_CAPACITY {
                log::warn!("Dropped live bar {bar}, the warmup hold for {bar_type} is full");
                return true;
            }

            // A bar held outside any publication sorts last
            let publication = dispatch::publication().unwrap_or(u64::MAX);
            let index = state
                .held
                .partition_point(|held| held.publication <= publication);
            state.held.insert(
                index,
                HeldBar {
                    bar: *bar,
                    lifecycle: state.lifecycle,
                    publication,
                },
            );
            hold.held_count += 1;

            if hold.held_count < WARMUP_HELD_CAPACITY {
                return true;
            }
            hold.requests.clone()
        };

        self.fail(bar_type, failed);
        true
    }

    /// Returns the hold failure that replaces a successful final `response` of a request whose
    /// hold filled.
    ///
    /// The bus drops the failure the full hold sent once a final response is on its way, so the
    /// actor handles that response as the failure instead.
    pub(crate) fn failure(&self, response: &DataResponseEnvelope) -> Option<DataResponseEnvelope> {
        if !response.completed() || response.failure_reason().is_some() {
            return None;
        }

        let request_id = response.correlation_id();
        let reason = self.0.borrow().failed.get(request_id)?.clone();
        Some(DataResponseEnvelope::terminal(*request_id, Some(reason)))
    }

    /// Applies the history of `request_id` until the returned scope ends.
    pub(crate) fn history(&self, request_id: UUID4) -> HistoryScope {
        let previous = self.0.borrow_mut().history.replace(request_id);
        HistoryScope {
            buffer: self.clone(),
            previous,
        }
    }

    /// Updates `indicators` with the history `bars` in order, and counts each bar that reached
    /// every indicator against the live copies held for the request whose history is applied.
    ///
    /// # Errors
    ///
    /// Returns an error if a registered indicator fails a bar, after which no later bar is applied.
    pub(crate) fn handle_history(
        &self,
        indicators: &Indicators,
        bars: &[Bar],
    ) -> anyhow::Result<()> {
        for bar in bars {
            indicators.handle_bar(bar)?;

            let mut state = self.0.borrow_mut();
            let WarmupState { holds, history, .. } = &mut *state;
            let Some(hold) = history.and_then(|request_id| {
                holds
                    .get_mut(&bar.bar_type)
                    .filter(|hold| hold.requests.contains(&request_id))
            }) else {
                continue;
            };

            match hold.counted.get_mut(&bar.ts_event) {
                Some(count) => *count += 1,
                None => hold.counted.insert(bar.ts_event, 1),
            }
        }

        Ok(())
    }

    /// Releases, when `response` completes its request, the bars of the holds no other pending
    /// request keeps open.
    pub(super) fn complete(&self, response: &DataResponseEnvelope) {
        if !response.completed() {
            return;
        }

        let request_id = response.correlation_id();
        let mut state = self.0.borrow_mut();
        let state = &mut *state;
        state.failed.remove(request_id);

        for hold in state.holds.values_mut() {
            hold.requests.retain(|held_for| held_for != request_id);
        }
        let mut ended: AHashMap<BarType, Hold> = state
            .holds
            .extract_if(|_, hold| hold.requests.is_empty())
            .collect();

        if ended.is_empty() {
            return;
        }

        for held in std::mem::take(&mut state.held) {
            let Some(hold) = ended.get_mut(&held.bar.bar_type) else {
                state.held.push(held);
                continue;
            };

            match hold.counted.get_mut(&held.bar.ts_event) {
                Some(count) if *count > 0 => *count -= 1,
                _ => state.release(held.bar, held.lifecycle),
            }
        }
    }

    /// Returns a replay for each released bar that has none queued, in release order.
    pub(crate) fn queue_replays(&self) -> Vec<ReleasedBar> {
        let mut state = self.0.borrow_mut();
        let replays = state
            .released
            .iter()
            .filter(|released| released.id > state.replayed_through)
            .map(|released| ReleasedBar {
                bar: released.bar,
                id: released.id,
            })
            .collect();
        state.replayed_through = state.next_id;
        replays
    }

    /// Takes the bar of `replay` when it is the next bar to replay, and returns whether it
    /// arrived after the actor's last lifecycle transition.
    pub(crate) fn take_replay(&self, replay: &ReleasedBar) -> Option<bool> {
        let mut state = self.0.borrow_mut();
        let released = state.released.front().filter(|r| r.id == replay.id)?;
        let current = released.lifecycle == state.lifecycle;
        state.released.pop_front();
        Some(current)
    }

    /// Returns the next released bar that has no replay queued, and whether it arrived after the
    /// actor's last lifecycle transition.
    pub(crate) fn next_released(&self) -> Option<(Bar, bool)> {
        let mut state = self.0.borrow_mut();
        let released = state
            .released
            .front()
            .filter(|released| released.id > state.replayed_through)?;
        let next = (released.bar, released.lifecycle == state.lifecycle);
        state.released.pop_front();
        Some(next)
    }

    /// Drops the bars held or awaiting replay for `bar_type`, and keeps holding.
    pub(super) fn drop_held(&self, bar_type: BarType) {
        let mut state = self.0.borrow_mut();
        let state = &mut *state;

        if let Some(hold) = state.holds.get_mut(&bar_type) {
            hold.held_count = 0;
            state.held.retain(|held| held.bar.bar_type != bar_type);
        }
        state
            .released
            .retain(|released| released.bar.bar_type != bar_type);
    }

    /// Records a lifecycle transition of the actor.
    pub(super) fn advance_lifecycle(&self) {
        self.0.borrow_mut().lifecycle += 1;
    }

    /// Drops every hold and held bar. Replay IDs keep counting, so a replay queued before
    /// cannot take a bar released after.
    pub(super) fn clear(&self) {
        let mut state = self.0.borrow_mut();
        state.holds.clear();
        state.held.clear();
        state.released.clear();
        state.failed.clear();
    }

    // Fails `requests` through their response handlers, which the actor runs before the bars held
    // for `bar_type`
    fn fail(&self, bar_type: BarType, requests: Vec<UUID4>) {
        log::warn!("Warmup hold for {bar_type} is full, failing requests {requests:?}");
        let reason = format!("Warmup hold for {bar_type} reached {WARMUP_HELD_CAPACITY} live bars");
        self.0.borrow_mut().failed.extend(
            requests
                .iter()
                .map(|request_id| (*request_id, reason.clone())),
        );

        for request_id in requests {
            msgbus::send_response_envelope(&DataResponseEnvelope::terminal(
                request_id,
                Some(reason.clone()),
            ));
        }
    }
}

impl WarmupState {
    fn release(&mut self, bar: Bar, lifecycle: u64) {
        self.next_id += 1;
        self.released.push_back(Released {
            bar,
            lifecycle,
            id: self.next_id,
        });
    }
}

/// Restores the request whose history the actor applied before, when it ends.
#[derive(Debug)]
pub(crate) struct HistoryScope {
    buffer: BarWarmupBuffer,
    previous: Option<UUID4>,
}

impl Drop for HistoryScope {
    fn drop(&mut self) {
        self.buffer.0.borrow_mut().history = self.previous;
    }
}
