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

//! Live data an actor holds back while its `update_subscriptions` requests are pending.

use std::{
    cell::RefCell,
    collections::VecDeque,
    fmt::{Debug, Display},
    hash::Hash,
    rc::Rc,
};

use ahash::AHashMap;
use nautilus_core::{UUID4, UnixNanos};
use nautilus_model::data::{Bar, BarType};

use crate::{
    cache::fifo::FifoCacheMap,
    messages::data::{DataResponse, DataResponseEnvelope},
    msgbus,
};

/// The live items one hold takes before it fails the requests holding it.
const WARMUP_HELD_CAPACITY: usize = 10_000;

/// The most history items a hold counts as already delivered, evicting the oldest, so a live copy
/// of an evicted item is delivered.
const WARMUP_HISTORY_CAPACITY: usize = 10_000;

/// Data a [`WarmupBuffer`] can hold while a request for its history is pending.
pub(super) trait WarmupData: Copy + Debug {
    /// What a request opens a hold on, such as a bar type.
    type Id: Copy + Debug + Display + Eq + Hash;

    /// What identifies one venue item across its historical and live copies.
    type Key: Clone + Debug + Eq + Hash;

    /// Returns the identifier of the hold this item belongs to.
    fn warmup_id(&self) -> Self::Id;

    /// Returns the key that confirms another copy of this item, or `None` if no field does.
    fn warmup_key(&self) -> Option<Self::Key>;

    /// Returns the items of this type that `response` delivers.
    fn history(response: &DataResponse) -> &[Self];
}

impl WarmupData for Bar {
    type Id = BarType;
    type Key = (UnixNanos, BarType);

    fn warmup_id(&self) -> Self::Id {
        self.bar_type
    }

    // A time bar type closes one bar at each `ts_event`, other bar types can close several
    fn warmup_key(&self) -> Option<Self::Key> {
        self.bar_type
            .spec()
            .is_time_aggregated()
            .then_some((self.ts_event, self.bar_type))
    }

    fn history(response: &DataResponse) -> &[Self] {
        match response {
            DataResponse::Bars(bars) => &bars.data,
            _ => &[],
        }
    }
}

/// Holds an actor's live data of one type while its `update_subscriptions` requests are pending.
///
/// Each identifier a request names gets a hold, which ends when no request holding it is pending.
/// The items of the ended holds are then released in arrival order, minus one live copy per history
/// item the requests delivered with the same key, the rule the data engine applies to its bar
/// aggregator warmups. Clones share the buffer, so a subscription handler can hold what the actor
/// releases.
#[derive(Debug)]
pub(super) struct WarmupBuffer<T: WarmupData>(Rc<RefCell<WarmupState<T>>>);

impl<T: WarmupData> Clone for WarmupBuffer<T> {
    fn clone(&self) -> Self {
        Self(Rc::clone(&self.0))
    }
}

impl<T: WarmupData> Default for WarmupBuffer<T> {
    fn default() -> Self {
        Self(Rc::new(RefCell::new(WarmupState::default())))
    }
}

/// The holds by identifier, and the held items of all of them in arrival order.
#[derive(Debug)]
struct WarmupState<T: WarmupData> {
    holds: AHashMap<T::Id, Hold<T>>,
    held: Vec<T>,
    released: VecDeque<T>,
}

impl<T: WarmupData> Default for WarmupState<T> {
    fn default() -> Self {
        Self {
            holds: AHashMap::new(),
            held: Vec::new(),
            released: VecDeque::new(),
        }
    }
}

#[derive(Debug)]
struct Hold<T: WarmupData> {
    requests: Vec<UUID4>,
    held_count: usize,
    counted: FifoCacheMap<T::Key, u32, WARMUP_HISTORY_CAPACITY>,
}

impl<T: WarmupData> WarmupBuffer<T> {
    /// Starts holding the data of each of `ids` for `request_id`.
    pub(super) fn open(&self, request_id: UUID4, ids: impl IntoIterator<Item = T::Id>) {
        let mut state = self.0.borrow_mut();

        for id in ids {
            state
                .holds
                .entry(id)
                .or_insert_with(|| Hold {
                    requests: Vec::new(),
                    held_count: 0,
                    counted: FifoCacheMap::new(),
                })
                .requests
                .push(request_id);
        }
    }

    /// Holds a live `item` when a pending request holds its identifier, and returns whether it did.
    ///
    /// The item that fills a hold fails the requests holding it through their response handlers,
    /// so the actor learns the warmup failed before the held items are released.
    pub(super) fn hold(&self, item: &T) -> bool {
        let id = item.warmup_id();
        let failed = {
            let mut state = self.0.borrow_mut();
            let WarmupState { holds, held, .. } = &mut *state;
            let Some(hold) = holds.get_mut(&id) else {
                return false;
            };
            held.push(*item);
            hold.held_count += 1;

            if hold.held_count != WARMUP_HELD_CAPACITY {
                return true;
            }
            hold.requests.clone()
        };

        log::warn!(
            "Held {WARMUP_HELD_CAPACITY} live items for {id}, failing warmup requests {failed:?}"
        );
        let reason = format!("Warmup hold for {id} reached {WARMUP_HELD_CAPACITY} live items");

        for request_id in failed {
            msgbus::send_response_envelope(&DataResponseEnvelope::terminal(
                request_id,
                Some(reason.clone()),
            ));
        }

        true
    }

    /// Counts the history items of `response` and, when it completes its request, releases the
    /// items of the holds no other pending request keeps open.
    pub(super) fn complete(&self, response: &DataResponseEnvelope) {
        let request_id = response.correlation_id();
        let mut state = self.0.borrow_mut();
        let WarmupState {
            holds,
            held,
            released,
        } = &mut *state;

        for item in response.response().map_or(&[][..], T::history) {
            let Some(key) = item.warmup_key() else {
                continue;
            };
            let Some(hold) = holds
                .get_mut(&item.warmup_id())
                .filter(|hold| hold.requests.contains(request_id))
            else {
                continue;
            };

            match hold.counted.get_mut(&key) {
                Some(count) => *count += 1,
                None => hold.counted.insert(key, 1),
            }
        }

        if !response.completed() {
            return;
        }

        for hold in holds.values_mut() {
            hold.requests.retain(|held_for| held_for != request_id);
        }
        let mut ended: AHashMap<T::Id, Hold<T>> = holds
            .extract_if(|_, hold| hold.requests.is_empty())
            .collect();

        if ended.is_empty() {
            return;
        }

        held.retain(|item| {
            let Some(hold) = ended.get_mut(&item.warmup_id()) else {
                return true;
            };
            let count = item.warmup_key().and_then(|key| hold.counted.get_mut(&key));

            match count {
                Some(count) if *count > 0 => *count -= 1,
                _ => released.push_back(*item),
            }
            false
        });
    }

    /// Drops the items held or awaiting release for `id`, and keeps holding.
    pub(super) fn drop_held(&self, id: &T::Id) {
        let mut state = self.0.borrow_mut();
        let WarmupState {
            holds,
            held,
            released,
        } = &mut *state;

        if let Some(hold) = holds.get_mut(id) {
            hold.held_count = 0;
            held.retain(|item| item.warmup_id() != *id);
        }
        released.retain(|item| item.warmup_id() != *id);
    }

    pub(super) fn next_released(&self) -> Option<T> {
        self.0.borrow_mut().released.pop_front()
    }

    pub(super) fn clear(&self) {
        *self.0.borrow_mut() = WarmupState::default();
    }
}
