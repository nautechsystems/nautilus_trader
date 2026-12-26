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

use std::{
    cell::RefCell,
    collections::VecDeque,
    rc::{Rc, Weak},
};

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

#[derive(Clone, Debug)]
pub(crate) struct BarReplay(Rc<ReplayRange>);

impl Payload for BarReplay {
    fn heap_bytes(&self) -> usize {
        size_of::<ReplayRange>() + 2 * size_of::<usize>()
    }
}

#[derive(Debug)]
struct ReplayRange {
    state: Weak<RefCell<WarmupState>>,
    first: u64,
    last: u64,
}

impl Drop for ReplayRange {
    fn drop(&mut self) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let mut state = state.borrow_mut();

        // A cleared callback queue can abandon a release before it has replayed
        if state
            .released
            .front()
            .is_some_and(|bar| bar.id <= self.last)
        {
            state
                .released
                .retain(|bar| !(self.first..=self.last).contains(&bar.id));
        }
    }
}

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
/// awaiting or in replay. Each bar records the count of actor lifecycle transitions when it
/// arrived.
#[derive(Debug, Default)]
struct WarmupState {
    holds: AHashMap<BarType, Hold>,
    held: Vec<HeldBar>,
    released: VecDeque<Released>,
    replaying: Option<BarType>,
    // Release IDs assigned to queued replay end at this ID
    replayed_through: u64,
    next_id: u64,
    lifecycle: u64,
    // The failure of each pending request whose hold filled
    failed: AHashMap<UUID4, String>,
    history: Vec<UUID4>,
}

#[derive(Debug)]
struct Hold {
    requests: Vec<UUID4>,
    held_count: usize,
    counted: Option<FifoCacheMap<UnixNanos, u32, WARMUP_HISTORY_CAPACITY>>,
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
    publication: u64,
    id: u64,
    delivering: bool,
}

impl BarWarmupBuffer {
    pub(super) fn check_open(&self, bar_types: &[BarType]) -> anyhow::Result<()> {
        if !dispatch::queued() {
            let state = self.0.borrow();
            for bar_type in bar_types {
                if state
                    .holds
                    .get(bar_type)
                    .is_some_and(|hold| hold.held_count == WARMUP_HELD_CAPACITY)
                {
                    anyhow::bail!(
                        "Warmup hold for {bar_type} reached {WARMUP_HELD_CAPACITY} live bars"
                    );
                }
            }
        }
        Ok(())
    }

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
                counted: None,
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
    pub(super) fn hold(&self, bar: &Bar, is_subscribed: impl FnOnce() -> bool) -> bool {
        let bar_type = bar.bar_type;
        let failed = {
            let mut state = self.0.borrow_mut();
            let state = &mut *state;
            let Some(hold) = state.holds.get_mut(&bar_type) else {
                let replaying = state.replaying == Some(bar_type)
                    || state
                        .released
                        .iter()
                        .rev()
                        .take_while(|released| released.id > state.replayed_through)
                        .any(|released| released.bar.bar_type == bar_type);

                if replaying && is_subscribed() {
                    let publication = dispatch::publication().unwrap_or(u64::MAX);
                    let index = state.released.iter().position(|released| {
                        released.id > state.replayed_through
                            && released.bar.bar_type == bar_type
                            && released.publication > publication
                    });
                    let released = state.release(*bar, state.lifecycle, publication);
                    if let Some(index) = index {
                        state.released.insert(index, released);
                    } else {
                        state.released.push_back(released);
                    }
                }
                return replaying;
            };

            if !is_subscribed() {
                return true;
            }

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

        self.overflow_response(response.correlation_id())
    }

    pub(super) fn defers_failure(&self, request_id: &UUID4) -> bool {
        !dispatch::queued() && {
            let state = self.0.borrow();
            state.history.contains(request_id) && state.failed.contains_key(request_id)
        }
    }

    pub(crate) fn failure_after_history(
        &self,
        response: &DataResponseEnvelope,
    ) -> Option<DataResponseEnvelope> {
        if self.defers_failure(response.correlation_id()) {
            return None;
        }

        if response.completed() || dispatch::queued() {
            return self.failure(response);
        }

        // A synchronous partial response can finish its active history step before it fails
        let failure = self.overflow_response(response.correlation_id())?;
        let handler = msgbus::get_message_bus()
            .borrow_mut()
            .take_response_handler(response.correlation_id());
        drop(handler);
        Some(failure)
    }

    fn overflow_response(&self, request_id: &UUID4) -> Option<DataResponseEnvelope> {
        let reason = self.0.borrow().failed.get(request_id)?.clone();
        Some(DataResponseEnvelope::terminal(*request_id, Some(reason)))
    }

    /// Applies history for `request_id` until the returned scope ends.
    pub(crate) fn history(&self, request_id: UUID4) -> HistoryScope {
        self.0.borrow_mut().history.push(request_id);
        HistoryScope(self.clone())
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
            let Some(hold) = history.last().and_then(|request_id| {
                holds
                    .get_mut(&bar.bar_type)
                    .filter(|hold| hold.requests.contains(request_id))
            }) else {
                continue;
            };

            let counted = hold.counted.get_or_insert_with(FifoCacheMap::new);
            match counted.get_mut(&bar.ts_event) {
                Some(count) => *count += 1,
                None => counted.insert(bar.ts_event, 1),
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

            let count = hold
                .counted
                .as_mut()
                .and_then(|counted| counted.get_mut(&held.bar.ts_event));

            match count {
                Some(count) if *count > 0 => *count -= 1,
                _ => {
                    let released = state.release(held.bar, held.lifecycle, held.publication);
                    state.released.push_back(released);
                }
            }
        }
    }

    // One queue slot covers the release, with each bar counting against the drain budget
    pub(crate) fn queue_replay(&self) -> Option<BarReplay> {
        let mut state = self.0.borrow_mut();
        if state.next_id == state.replayed_through {
            return None;
        }

        let first = state.replayed_through + 1;
        state.replayed_through = state.next_id;
        Some(BarReplay(Rc::new(ReplayRange {
            state: Rc::downgrade(&self.0),
            first,
            last: state.replayed_through,
        })))
    }

    /// Returns the last release ID a queued replay covers.
    #[cfg(feature = "python")]
    pub(super) fn replayed_through(&self) -> u64 {
        self.0.borrow().replayed_through
    }

    /// Returns whether a queued replay has bars left, including the bar whose hooks are running.
    pub(crate) fn replay_queued(&self) -> bool {
        let state = self.0.borrow();
        state
            .released
            .front()
            .is_some_and(|bar| bar.id <= state.replayed_through)
    }

    // The bar being delivered stays first in line, so the replay stays queued through its hooks
    pub(crate) fn begin_replay(&self, replay: &BarReplay) -> Option<(Bar, bool)> {
        let mut state = self.0.borrow_mut();
        let state = &mut *state;
        let bar = state
            .released
            .front_mut()
            .filter(|bar| (replay.0.first..=replay.0.last).contains(&bar.id))?;
        bar.delivering = true;
        Some((bar.bar, bar.lifecycle == state.lifecycle))
    }

    // Ends the delivery of the front bar, unless a clear in its hooks already removed it
    pub(crate) fn finish_replay(&self, replay: &BarReplay) {
        let mut state = self.0.borrow_mut();
        if state.released.front().is_some_and(|bar| bar.delivering) {
            state.released.pop_front();
        }

        if state
            .released
            .front()
            .is_some_and(|bar| bar.id <= replay.0.last)
        {
            dispatch::repeat_current();
        }
    }

    /// Returns the next released bar that has no replay queued, and whether it arrived after the
    /// actor's last lifecycle transition.
    pub(crate) fn next_released(&self) -> Option<(Bar, bool, ReplayScope)> {
        let mut state = self.0.borrow_mut();
        let released = state
            .released
            .front()
            .filter(|released| released.id > state.replayed_through)?;
        let (bar, current) = (released.bar, released.lifecycle == state.lifecycle);
        state.released.pop_front();
        state.replaying = Some(bar.bar_type);
        Some((
            bar,
            current,
            ReplayScope {
                buffer: self.clone(),
            },
        ))
    }

    /// Drops the bars held or awaiting replay for `bar_type`, and keeps holding. A bar in delivery
    /// stays until its delivery ends, so the replay stays queued through the rest of its hooks.
    pub(super) fn drop_held(&self, bar_type: BarType) {
        let mut state = self.0.borrow_mut();
        let state = &mut *state;

        if let Some(hold) = state.holds.get_mut(&bar_type) {
            hold.held_count = 0;
            state.held.retain(|held| held.bar.bar_type != bar_type);
        }
        state
            .released
            .retain(|released| released.delivering || released.bar.bar_type != bar_type);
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
            if !dispatch::queued() && self.0.borrow().history.contains(&request_id) {
                continue;
            }
            msgbus::send_response_envelope(&DataResponseEnvelope::terminal(
                request_id,
                Some(reason.clone()),
            ));
        }
    }
}

impl WarmupState {
    fn release(&mut self, bar: Bar, lifecycle: u64, publication: u64) -> Released {
        self.next_id += 1;
        Released {
            bar,
            lifecycle,
            publication,
            id: self.next_id,
            delivering: false,
        }
    }
}

pub(crate) struct ReplayScope {
    buffer: BarWarmupBuffer,
}

impl Drop for ReplayScope {
    fn drop(&mut self) {
        self.buffer.0.borrow_mut().replaying = None;
    }
}

#[derive(Debug)]
pub(crate) struct HistoryScope(BarWarmupBuffer);

impl Drop for HistoryScope {
    fn drop(&mut self) {
        let BarWarmupBuffer(state) = &self.0;
        state.borrow_mut().history.pop();
    }
}
