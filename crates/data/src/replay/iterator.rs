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

//! Multi-stream, time-ordered data iterator for replaying historical data.

use std::{collections::BinaryHeap, fmt::Debug, ops::ControlFlow};

use ahash::AHashMap;
use indexmap::IndexMap;
use nautilus_core::UnixNanos;
use nautilus_model::data::{Bar, BatchView, Data, DataBatch, DataRef, HasTsInit};
#[cfg(feature = "defi")]
use nautilus_model::defi::DefiData;

use super::ReplayBatch;

/// A ready value, an unfinished source, or successful exhaustion.
#[derive(Debug, PartialEq, Eq)]
pub enum ReplayPoll<T> {
    /// A value is available.
    Ready(T),
    /// The input is unfinished and requires progress before selection can continue.
    Pending {
        /// Source polls omit a new bound with `None`; row polls use `None` for an unknown bound.
        frontier: Option<ReplayKey>,
    },
    /// All input has completed and all buffered rows have drained.
    Complete,
}

/// An opaque, full-width replay ordering key, excluding stream priority.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct ReplayKey {
    ts: UnixNanos,
    block_number: u64,
    transaction_index: u32,
    log_index: u32,
    phase: u8,
}

impl ReplayKey {
    /// Returns the lowest key at the given timestamp.
    #[must_use]
    pub fn lowest(ts: UnixNanos) -> Self {
        Self {
            ts,
            ..Self::default()
        }
    }

    /// Returns the ordering key of a replay row.
    #[must_use]
    pub fn of(data: DataRef<'_>) -> Self {
        replay_key(data)
    }

    /// Returns the key's replay timestamp.
    #[must_use]
    pub const fn timestamp(self) -> UnixNanos {
        self.ts
    }
}

/// A source supplying batches to ordered replay.
///
/// Ready batches must be nonempty. Omitted frontiers retain earlier promises; known frontiers
/// and batches cannot move backward. Polling must return promptly, without waiting for input.
/// Removal or iterator drop releases the source. Callers arrange wakeups and external cancellation.
pub trait ReplaySource {
    /// Returns a batch, a pending lower bound, or successful exhaustion.
    ///
    /// # Errors
    ///
    /// Returns an error if the source cannot load its next batch.
    fn poll_batch(&mut self) -> anyhow::Result<ReplayPoll<ReplayBatch>>;

    /// Rewinds the source, including after completion or an earlier reset failure.
    ///
    /// # Errors
    ///
    /// Returns an error if reset is unsupported or fails.
    fn reset(&mut self) -> anyhow::Result<()> {
        anyhow::bail!("Replay source reset is unsupported")
    }
}

/// Multi-stream, time-ordered data iterator for static and synchronously refilled replay.
///
/// Refills and polled sources retain stream priority and validate ordering across batches.
/// See the [replay module](super) for source mutation, failure, and reset contracts.
#[derive(Debug, Default)]
pub struct DataIterator {
    streams: AHashMap<i32, ReplayCursor>,
    names: AHashMap<i32, String>,
    priorities: AHashMap<String, i32>,
    heap: BinaryHeap<HeapEntry>,
    single_priority: Option<i32>,
    next_priority_counter: i32, // monotonically increasing counter used to assign priorities
    sources: IndexMap<i32, SourceCursor>,
    source_mode: bool,
    started: bool,
    refresh: bool,
    refill_priority: Option<i32>,
    fault: Option<String>,
}

impl DataIterator {
    /// Creates a new empty [`DataIterator`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds (or replaces) a named data stream.
    ///
    /// When `append_data` is true the stream gets lower priority on equal replay keys;
    /// when false (prepend) it wins ties. Named replacements retain their original priority.
    /// Empty input leaves any existing stream unchanged.
    pub fn add_data(&mut self, name: &str, mut data: Vec<Data>, append_data: bool) {
        if data.is_empty() {
            return;
        }

        if !data.is_sorted_by_key(|item| replay_key(DataRef::from(item))) {
            data.sort_by_key(|item| replay_key(DataRef::from(item)));
        }

        self.add_stream(name, Some(ReplayBatch::from_data(data)), append_data);
    }

    /// Adds (or replaces) a named typed data stream.
    ///
    /// Items are ordered by replay key before insertion. A batch that arrives out of order while
    /// sharing its backing allocation with another view is copied once, so the shared allocation
    /// is never reordered. Empty input leaves any existing stream unchanged.
    pub fn add_data_batch(&mut self, name: &str, data: DataBatch, append_data: bool) {
        self.add_batch(name, ReplayBatch::Typed(data), append_data);
    }

    /// Adds or replaces a logical stream, stably sorting its batch by replay key.
    /// Empty input leaves any existing stream unchanged.
    pub fn add_batch(&mut self, name: &str, mut data: ReplayBatch, append_data: bool) {
        if data.len() == 0 {
            return;
        }

        sort_batch(&mut data);
        self.add_stream(name, Some(data), append_data);
    }

    /// Registers a source and polls its first batch before returning.
    ///
    /// Named replacements retain priority. Registration requires a successful reset after
    /// consumption starts; removal remains permitted. First-poll errors leave existing streams
    /// intact.
    ///
    /// # Errors
    ///
    /// Returns an error if replay has started, is faulted, or the first poll fails or supplies
    /// invalid input.
    pub fn add_source(
        &mut self,
        name: &str,
        source: Box<dyn ReplaySource>,
        append_data: bool,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(!self.started, "Replay source admission requires a reset");
        self.check_fault()?;

        let mut cursor = SourceCursor {
            source,
            bound: None,
            state: SourceState::Exhausted,
        };

        let data = cursor.poll(name)?;
        let priority = self.add_stream(name, data, append_data);
        self.sources.insert(priority, cursor);
        self.source_mode = true;
        self.refresh = true;
        Ok(())
    }

    /// Refills an exhausted stream without changing its tie priority.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The stream is unknown, source-owned, or replay is faulted.
    /// - Source-backed replay has already consumed a row.
    /// - The current batch has unconsumed rows.
    /// - The new batch is empty.
    /// - The new batch's first replay key after stable sorting precedes the previous batch's
    ///   last key.
    pub fn refill_batch(&mut self, name: &str, mut data: ReplayBatch) -> anyhow::Result<()> {
        let priority = self
            .priorities
            .get(name)
            .ok_or_else(|| anyhow::anyhow!("Unknown replay stream '{name}'"))?;
        self.check_fault()?;
        anyhow::ensure!(
            !self.sources.contains_key(priority),
            "Replay stream '{name}' is source-owned"
        );
        anyhow::ensure!(
            !(self.source_mode && self.started),
            "Caller-managed refill during source replay requires a reset"
        );
        let previous = &self.streams[priority];
        anyhow::ensure!(
            previous.index >= previous.data.len(),
            "Replay stream '{name}' still has unconsumed data"
        );
        anyhow::ensure!(
            data.len() > 0,
            "Replay stream '{name}' supplied an empty batch"
        );

        sort_batch(&mut data);

        let last = previous.data.ts_consumed().map_or_else(
            || {
                let data = previous
                    .data
                    .get(previous.data.len() - 1)
                    .expect("registered batches are nonempty");
                replay_key(data)
            },
            ReplayKey::lowest,
        );

        let first = replay_key(data.get(0).expect("refill batch is nonempty"));
        anyhow::ensure!(
            first >= last,
            "Replay stream '{name}' moved backward across batches: {first:?} after {last:?}"
        );

        self.streams
            .insert(*priority, ReplayCursor { data, index: 0 });
        self.rebuild_heap();
        Ok(())
    }

    fn add_stream(&mut self, name: &str, data: Option<ReplayBatch>, append_data: bool) -> i32 {
        self.record_mutation();

        let priority = if let Some(&priority) = self.priorities.get(name) {
            self.streams.remove(&priority);
            self.sources.shift_remove(&priority);
            priority
        } else {
            self.next_priority_counter += 1;

            let priority = if append_data {
                self.next_priority_counter
            } else {
                -self.next_priority_counter
            };

            self.names.insert(priority, name.to_string());
            self.priorities.insert(name.to_string(), priority);
            priority
        };

        if let Some(data) = data {
            self.streams
                .insert(priority, ReplayCursor { data, index: 0 });
        }

        self.rebuild_heap();
        priority
    }

    /// Removes a named data stream.
    pub fn remove_data(&mut self, name: &str, complete_remove: bool) {
        if let Some(priority) = self.priorities.remove(name) {
            self.streams.remove(&priority);
            self.sources.shift_remove(&priority);
            self.names.remove(&priority);
            self.refresh = true;
            self.refill_priority = None;

            // Rebuild heap sans removed priority
            self.heap.retain(|e| e.priority != priority);

            if self.single_priority == Some(priority) {
                self.single_priority = None;
            }
        }

        if complete_remove {
            // Placeholder for future generator cleanup
        }
    }

    /// Sets a caller-managed stream cursor to `index` (0-based).
    /// Source-owned cursor changes fault the next selection.
    pub fn set_index(&mut self, name: &str, index: usize) {
        let Some(priority) = self.priorities.get(name).copied() else {
            return;
        };

        if self.sources.contains_key(&priority) {
            self.fault
                .get_or_insert_with(|| "Source-owned cursor changes require a reset".into());
            return;
        }

        self.record_mutation();

        if let Some(cursor) = self.streams.get_mut(&priority) {
            cursor.index = index;
        }

        self.rebuild_heap();
    }

    /// Rewinds static batches and every source, preserving stream priorities.
    ///
    /// Source reset failures latch a replay fault; another successful reset is required before
    /// selection resumes. Source batches are loaded on the next selection.
    ///
    /// # Errors
    ///
    /// Returns an error if a static book frame has moved out, or a source reset fails.
    /// A moved-frame error leaves the iterator unchanged.
    pub fn reset_all_cursors(&mut self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.streams.iter().any(|(priority, cursor)| {
                !self.sources.contains_key(priority) && cursor.data.ts_consumed().is_some()
            }),
            "Cannot reset a consumed static book frame"
        );

        for source in self.sources.values_mut() {
            if let Err(e) = source.source.reset() {
                self.fault = Some(format!("{e:#}"));
                return Err(e);
            }
        }

        self.streams
            .retain(|priority, _| !self.sources.contains_key(priority));

        for source in self.sources.values_mut() {
            source.bound = None;
            source.state = SourceState::Exhausted;
        }

        for cursor in self.streams.values_mut() {
            cursor.index = 0;
        }

        self.started = false;
        self.source_mode = !self.sources.is_empty();
        self.refresh = !self.sources.is_empty();
        self.refill_priority = None;
        self.fault = None;
        self.rebuild_heap();
        Ok(())
    }

    /// Prepares the next borrowed row without consuming it.
    ///
    /// Pending never means exhaustion. Its frontier bounds every remaining row, and equality
    /// waits to preserve stream priority. A bound at timestamp `t` does not prove `t` complete;
    /// callers must not finalize that timestamp or fire timers at or beyond a pending bound.
    ///
    /// # Errors
    ///
    /// Returns an error if a source fails, supplies an invalid batch or frontier, or replay is
    /// faulted.
    #[inline]
    pub fn peek(&mut self) -> anyhow::Result<ReplayPoll<DataRef<'_>>> {
        self.prepare()?;
        Ok(match self.pending() {
            ControlFlow::Break(frontier) => ReplayPoll::Pending { frontier },
            ControlFlow::Continue(()) => match self.peek_ready() {
                Some(data) => ReplayPoll::Ready(data),
                None => ReplayPoll::Complete,
            },
        })
    }

    /// Returns buffered unread bars at the given initialization timestamp without consuming rows.
    ///
    /// This does not poll sources or guarantee that all bars at the timestamp are buffered.
    pub fn buffered_bars_at(&self, ts_init: UnixNanos) -> impl Iterator<Item = &Bar> {
        self.streams
            .values()
            .filter(|cursor| {
                matches!(
                    cursor.data,
                    ReplayBatch::Compatibility(_) | ReplayBatch::Typed(DataBatch::Bar(_))
                )
            })
            .flat_map(move |cursor| {
                (cursor.index..)
                    .map_while(|index| cursor.data.get(index))
                    .skip_while(move |row| row.ts_init() < ts_init)
                    .take_while(move |row| row.ts_init() == ts_init)
                    .filter_map(|row| match row {
                        DataRef::Bar(bar) => Some(bar),
                        _ => None,
                    })
            })
    }

    /// Consumes an eligible buffered row without polling a source.
    /// Does nothing when blocked, faulted, or exhausted.
    pub fn advance(&mut self) {
        if self.fault.is_none() && self.pending().is_continue() {
            let _ = self.advance_cursor();
        }
    }

    /// Consumes an owned row and reports a caller-managed batch's exhaustion.
    ///
    /// Book frames move without cloning and cannot be rewound unless supplied by a resettable
    /// source. The next selection polls replacement batches, so a refill failure cannot swallow
    /// the selected row. In static-only replay, callers refill an exhausted caller-managed stream
    /// before selecting another row. Refills are rejected during source-backed consumption.
    ///
    /// # Errors
    ///
    /// Returns an error if a source fails, supplies an invalid batch or frontier, or replay is
    /// faulted.
    pub fn next_stream_item(&mut self) -> anyhow::Result<ReplayPoll<(Data, Option<&str>)>> {
        self.prepare()?;

        if let ControlFlow::Break(frontier) = self.pending() {
            return Ok(ReplayPoll::Pending { frontier });
        }

        let Some((batch, index, name)) = self.advance_cursor() else {
            return Ok(ReplayPoll::Complete);
        };

        let data = batch.take_owned(index).expect("selected row exists");
        Ok(ReplayPoll::Ready((data, name)))
    }

    /// Returns the next owned row by cloning the selected row from retained storage.
    ///
    /// # Errors
    ///
    /// Returns an error if a source fails, supplies an invalid batch or frontier, or replay is
    /// faulted.
    #[expect(clippy::should_implement_trait)]
    pub fn next(&mut self) -> anyhow::Result<ReplayPoll<Data>> {
        let data = match self.peek()? {
            ReplayPoll::Ready(data) => data.to_owned_data(),
            ReplayPoll::Pending { frontier } => return Ok(ReplayPoll::Pending { frontier }),
            ReplayPoll::Complete => return Ok(ReplayPoll::Complete),
        };

        self.advance();
        Ok(ReplayPoll::Ready(data))
    }

    /// Returns whether all sources completed and all retained batches drained.
    /// Pending and faulted replay never report successful completion.
    #[must_use]
    pub fn is_done(&self) -> bool {
        self.fault.is_none()
            && self
                .sources
                .values()
                .all(|s| s.state == SourceState::Complete)
            && match self.single_priority {
                Some(priority) => self
                    .streams
                    .get(&priority)
                    .is_none_or(|cursor| cursor.index >= cursor.data.len()),
                None => self.heap.is_empty(),
            }
    }

    #[inline]
    fn peek_ready(&self) -> Option<DataRef<'_>> {
        if let Some(p) = self.single_priority {
            let cursor = self.streams.get(&p)?;
            return cursor.data.get(cursor.index);
        }

        let entry = self.heap.peek()?;
        self.streams.get(&entry.priority)?.data.get(entry.index)
    }

    #[inline]
    fn prepare(&mut self) -> anyhow::Result<()> {
        self.check_fault()?;

        if self.refresh
            && let Err(e) = self.refresh_sources()
        {
            self.fault = Some(format!("{e:#}"));
            return Err(e);
        }

        Ok(())
    }

    fn check_fault(&self) -> anyhow::Result<()> {
        if let Some(e) = &self.fault {
            anyhow::bail!("Replay requires a successful reset after failure: {e}");
        }

        Ok(())
    }

    fn record_mutation(&mut self) {
        if self.source_mode && self.started && self.fault.is_none() {
            self.fault = Some("Replay mutation after source consumption requires a reset".into());
        }
    }

    fn refresh_sources(&mut self) -> anyhow::Result<()> {
        if let Some(priority) = self.refill_priority.take() {
            self.refresh = self.poll_source(priority)? == SourceState::Pending;
            return Ok(());
        }

        for index in 0..self.sources.len() {
            let (priority, source) = self.sources.get_index(index).expect("source index exists");
            let needs_poll = match source.state {
                SourceState::Exhausted => true,
                SourceState::Pending => self
                    .peek_ready()
                    .is_none_or(|data| source.bound.is_none_or(|bound| replay_key(data) >= bound)),
                SourceState::Buffered | SourceState::Complete => false,
            };

            if needs_poll {
                self.poll_source(*priority)?;
            }
        }

        self.refresh = self
            .sources
            .values()
            .any(|source| matches!(source.state, SourceState::Pending | SourceState::Exhausted));
        Ok(())
    }

    fn poll_source(&mut self, priority: i32) -> anyhow::Result<SourceState> {
        let source = self.sources.get_mut(&priority).expect("source exists");
        let batch = source.poll(&self.names[&priority])?;
        let state = source.state;

        if let Some(data) = batch {
            if let Some(cursor) = self.streams.get_mut(&priority) {
                // The exhausted head was popped; all other heads are still valid
                if self.single_priority.is_none() {
                    self.heap.push(HeapEntry {
                        key: replay_key(data.get(0).expect("batch is nonempty")),
                        priority,
                        index: 0,
                    });
                }
                *cursor = ReplayCursor { data, index: 0 };
                return Ok(state);
            }

            self.streams
                .insert(priority, ReplayCursor { data, index: 0 });
        } else {
            self.streams.remove(&priority);
        }

        self.rebuild_heap();
        Ok(state)
    }

    #[inline]
    fn pending(&self) -> ControlFlow<Option<ReplayKey>> {
        if !self.refresh {
            return ControlFlow::Continue(());
        }

        let mut frontier = None;

        for source in self.sources.values() {
            if !matches!(source.state, SourceState::Pending | SourceState::Exhausted) {
                continue;
            }

            let Some(bound) = source.bound else {
                return ControlFlow::Break(None);
            };

            frontier = Some(frontier.map_or(bound, |previous: ReplayKey| previous.min(bound)));
        }

        match frontier.filter(|bound| {
            self.peek_ready()
                .is_none_or(|head| replay_key(head) >= *bound)
        }) {
            Some(bound) => ControlFlow::Break(Some(bound)),
            None => ControlFlow::Continue(()),
        }
    }

    // Lets borrowed advancement omit row metadata and owned consumption reuse the cursor lookup
    #[inline(always)]
    fn advance_cursor(&mut self) -> Option<(&mut ReplayBatch, usize, Option<&str>)> {
        let (priority, index, exhausted, cursor) = if let Some(priority) = self.single_priority {
            let cursor = self.streams.get_mut(&priority)?;
            let index = cursor.index;
            let len = cursor.data.len();
            if index >= len {
                return None;
            }

            cursor.index += 1;
            (priority, index, cursor.index == len, cursor)
        } else {
            let entry = self.heap.pop()?;
            let cursor = self.streams.get_mut(&entry.priority)?;
            let next_index = entry.index + 1;
            cursor.index = next_index;
            let exhausted = next_index >= cursor.data.len();
            if !exhausted {
                self.heap.push(HeapEntry {
                    key: replay_key(
                        cursor
                            .data
                            .get(next_index)
                            .expect("next index is within the data batch"),
                    ),
                    priority: entry.priority,
                    index: next_index,
                });
            }

            (entry.priority, entry.index, exhausted, cursor)
        };

        self.started = true;

        let name = if !exhausted {
            None
        } else if let Some(source) = self.sources.get_mut(&priority) {
            let key = replay_key(cursor.data.get(index).expect("selected row exists"));
            source.bound = Some(source.bound.map_or(key, |bound| bound.max(key)));
            source.state = SourceState::Exhausted;

            // With no pending refresh, only this source needs polling on the next selection
            self.refill_priority = (!self.refresh).then_some(priority);
            self.refresh = true;
            None
        } else {
            self.names.get(&priority).map(String::as_str)
        };

        Some((&mut cursor.data, index, name))
    }

    fn rebuild_heap(&mut self) {
        self.heap.clear();

        // Determine if we're in single-stream mode
        if self.streams.len() == 1 {
            self.single_priority = self.streams.keys().next().copied();
            return;
        }

        self.single_priority = None;

        for (&priority, cursor) in &self.streams {
            if cursor.index < cursor.data.len() {
                self.heap.push(HeapEntry {
                    key: replay_key(
                        cursor
                            .data
                            .get(cursor.index)
                            .expect("index is within the data batch"),
                    ),
                    priority,
                    index: cursor.index,
                });
            }
        }
    }
}

struct SourceCursor {
    source: Box<dyn ReplaySource>,
    bound: Option<ReplayKey>,
    state: SourceState,
}

impl Debug for SourceCursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(SourceCursor))
            .field("bound", &self.bound)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

impl SourceCursor {
    fn poll(&mut self, name: &str) -> anyhow::Result<Option<ReplayBatch>> {
        match self.source.poll_batch()? {
            ReplayPoll::Ready(mut data) => {
                anyhow::ensure!(
                    data.len() > 0,
                    "Replay stream '{name}' supplied an empty batch"
                );
                sort_batch(&mut data);
                let first = replay_key(data.get(0).expect("batch is nonempty"));
                anyhow::ensure!(
                    self.bound.is_none_or(|bound| first >= bound),
                    "Replay stream '{name}' moved backward across batches: {first:?} below its frontier {:?}",
                    self.bound
                );
                self.state = SourceState::Buffered;
                Ok(Some(data))
            }
            ReplayPoll::Pending { frontier } => {
                if let Some(frontier) = frontier {
                    anyhow::ensure!(
                        self.bound.is_none_or(|bound| frontier >= bound),
                        "Replay stream '{name}' moved its frontier backward"
                    );
                    self.bound = Some(frontier);
                }

                self.state = SourceState::Pending;
                Ok(None)
            }
            ReplayPoll::Complete => {
                self.state = SourceState::Complete;
                Ok(None)
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SourceState {
    Buffered,
    Exhausted,
    Pending,
    Complete,
}

#[derive(Debug)]
struct ReplayCursor {
    data: ReplayBatch,
    index: usize,
}

#[derive(Debug, PartialEq, Eq)]
struct HeapEntry {
    key: ReplayKey,
    priority: i32,
    index: usize,
}

impl Ord for HeapEntry {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // min-heap on replay key, then priority sign (+/-) then index
        self.key
            .cmp(&other.key)
            .then_with(|| self.priority.cmp(&other.priority))
            .then_with(|| self.index.cmp(&other.index))
            .reverse() // BinaryHeap is max by default -> reverse for min behavior
    }
}

impl PartialOrd for HeapEntry {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

fn sort_batch(batch: &mut ReplayBatch) {
    match batch {
        ReplayBatch::Typed(data) => sort_by_replay_key(data),
        ReplayBatch::Compatibility(data) => {
            sort_view_by_replay_key(data, |item| DataRef::from(item));
        }
        ReplayBatch::BookDeltas { .. } => {}
    }
}

fn sort_by_replay_key(batch: &mut DataBatch) {
    match batch {
        DataBatch::Instrument(data) => {
            sort_view_by_replay_key(data, |item| DataRef::Instrument(item));
        }
        DataBatch::BookDelta(data) => {
            sort_view_by_replay_key(data, |item| DataRef::BookDelta(item));
        }
        DataBatch::BookDeltas(data) => {
            sort_view_by_replay_key(data, |item| DataRef::BookDeltas(item));
        }
        DataBatch::BookDepth(data) => {
            sort_view_by_replay_key(data, |item| DataRef::BookDepth(item));
        }
        DataBatch::Quote(data) => sort_view_by_replay_key(data, |item| DataRef::Quote(item)),
        DataBatch::Trade(data) => sort_view_by_replay_key(data, |item| DataRef::Trade(item)),
        DataBatch::Bar(data) => sort_view_by_replay_key(data, |item| DataRef::Bar(item)),
        DataBatch::MarkPrice(data) => {
            sort_view_by_replay_key(data, |item| DataRef::MarkPrice(item));
        }
        DataBatch::IndexPrice(data) => {
            sort_view_by_replay_key(data, |item| DataRef::IndexPrice(item));
        }
        DataBatch::FundingRate(data) => {
            sort_view_by_replay_key(data, |item| DataRef::FundingRate(item));
        }
        DataBatch::OptionGreeks(data) => {
            sort_view_by_replay_key(data, |item| DataRef::OptionGreeks(item));
        }
        DataBatch::InstrumentStatus(data) => {
            sort_view_by_replay_key(data, |item| DataRef::InstrumentStatus(item));
        }
        DataBatch::InstrumentClose(data) => {
            sort_view_by_replay_key(data, |item| DataRef::InstrumentClose(item));
        }
        DataBatch::Custom(data) => sort_view_by_replay_key(data, |item| DataRef::Custom(item)),
        #[cfg(feature = "defi")]
        DataBatch::Defi(data) => sort_view_by_replay_key(data, |item| DataRef::Defi(item)),
        #[cfg(not(feature = "defi"))]
        #[allow(
            unreachable_patterns,
            reason = "DeFi variants can exist without this crate's defi feature"
        )]
        _ => {}
    }
}

// `as_ref` takes a closure because `DataRef`'s lifetime is an enum parameter, so its constructors
// cannot coerce to this higher-ranked fn pointer.
fn sort_view_by_replay_key<T: Clone>(view: &mut BatchView<T>, as_ref: fn(&T) -> DataRef<'_>) {
    if !view.is_sorted_by_key(|item| replay_key(as_ref(item))) {
        view.make_mut().sort_by_key(|item| replay_key(as_ref(item)));
    }
}

fn replay_key(data: DataRef<'_>) -> ReplayKey {
    let ts = data.ts_init();

    let (block_number, transaction_index, log_index, phase) = match data {
        DataRef::Instrument(_)
        | DataRef::BookDelta(_)
        | DataRef::BookDeltas(_)
        | DataRef::BookDepth(_)
        | DataRef::Quote(_)
        | DataRef::Trade(_)
        | DataRef::Bar(_)
        | DataRef::MarkPrice(_)
        | DataRef::IndexPrice(_)
        | DataRef::FundingRate(_)
        | DataRef::OptionGreeks(_)
        | DataRef::InstrumentStatus(_)
        | DataRef::InstrumentClose(_)
        | DataRef::Custom(_) => (0, 0, 0, 0),
        #[cfg(feature = "defi")]
        DataRef::Defi(defi) => replay_position(defi),
        #[cfg(not(feature = "defi"))]
        #[allow(
            unreachable_patterns,
            reason = "DeFi variants can exist without this crate's defi feature"
        )]
        _ => (0, 0, 0, 0),
    };

    ReplayKey {
        ts,
        block_number,
        transaction_index,
        log_index,
        phase,
    }
}

#[cfg(feature = "defi")]
fn replay_position(data: &DefiData) -> (u64, u32, u32, u8) {
    let (block_number, transaction_index, log_index) = data.block_position();
    (
        block_number,
        transaction_index,
        log_index,
        replay_phase(data),
    )
}

#[cfg(feature = "defi")]
const fn replay_phase(data: &DefiData) -> u8 {
    match data {
        DefiData::Block(_) => 0,
        DefiData::Pool(_) => 1,
        DefiData::PoolSnapshot(_) => 2,
        DefiData::PoolSwap(_)
        | DefiData::PoolLiquidityUpdate(_)
        | DefiData::PoolFeeCollect(_)
        | DefiData::PoolFeeProtocolUpdate(_)
        | DefiData::PoolFeeProtocolCollect(_)
        | DefiData::PoolFlash(_) => 3,
    }
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use rstest::rstest;

    use super::*;
    use crate::replay::fixtures::{ScriptSource, Step, quote, quote_tick, ready};

    #[rstest]
    fn test_single_priority_fast_path_and_heap_transitions() {
        let mut it = DataIterator::new();
        assert_eq!(it.single_priority, None);
        assert!(it.heap.is_empty());

        it.add_data("first", vec![quote("A.B", 10)], true);
        let first_priority = it.priorities["first"];
        assert_eq!(it.single_priority, Some(first_priority));
        assert!(it.heap.is_empty());

        it.add_source(
            "pending",
            Box::new(ScriptSource::new(vec![Step::Pending(None)])),
            false,
        )
        .unwrap();
        assert_eq!(it.single_priority, Some(first_priority));
        assert!(it.heap.is_empty());

        it.remove_data("pending", true);
        assert_eq!(it.single_priority, Some(first_priority));

        it.add_data_batch("second", DataBatch::from(vec![quote_tick("C.D", 20)]), true);
        assert_eq!(it.single_priority, None);
        assert_eq!(it.heap.len(), 2);

        it.remove_data("second", true);
        assert_eq!(it.single_priority, None);
        assert_eq!(it.heap.len(), 1);
        assert_eq!(ready(it.next()), quote("A.B", 10));
        assert!(it.heap.is_empty());

        it.remove_data("first", true);
        it.add_data("solo", vec![quote("E.F", 30)], true);
        assert!(it.single_priority.is_some());
        it.remove_data("solo", true);
        assert_eq!(it.single_priority, None);
    }

    #[rstest]
    fn test_heap_entry_orders_by_key_then_priority_then_index() {
        let mut heap = BinaryHeap::new();
        heap.push(HeapEntry {
            key: ReplayKey::lowest(20.into()),
            priority: -10,
            index: 0,
        });

        heap.push(HeapEntry {
            key: ReplayKey::lowest(10.into()),
            priority: 2,
            index: 0,
        });

        heap.push(HeapEntry {
            key: ReplayKey::lowest(10.into()),
            priority: -1,
            index: 3,
        });

        heap.push(HeapEntry {
            key: ReplayKey::lowest(10.into()),
            priority: -1,
            index: 1,
        });

        let popped: Vec<(u64, i32, usize)> = std::iter::from_fn(|| heap.pop())
            .map(|entry| (entry.key.timestamp().as_u64(), entry.priority, entry.index))
            .collect();

        assert_eq!(
            popped,
            vec![(10, -1, 1), (10, -1, 3), (10, 2, 0), (20, -10, 0)]
        );
    }

    #[rstest]
    fn test_source_cursor_debug_redacts_source_and_reports_state() {
        let cursor = SourceCursor {
            source: Box::new(ScriptSource::new(vec![Step::Complete])),
            bound: Some(ReplayKey::lowest(42.into())),
            state: SourceState::Pending,
        };

        let formatted = format!("{cursor:?}");
        assert!(formatted.contains("SourceCursor"));
        assert!(formatted.contains("bound: Some"));
        assert!(formatted.contains("state: Pending"));
        assert!(formatted.contains(".."));
    }

    #[rstest]
    fn test_source_internal_state_and_refresh_flag_transitions() {
        let source = ScriptSource::new(vec![
            Step::Batch(vec![10]),
            Step::Pending(Some(ReplayKey::lowest(15.into()))),
            Step::Complete,
        ]);

        let polls = Rc::clone(&source.polls);
        let reset_fails = Rc::clone(&source.reset_fails);

        let mut it = DataIterator::new();
        it.add_source("source", Box::new(source), true).unwrap();
        let priority = it.priorities["source"];

        assert!(it.source_mode);
        assert!(!it.started);
        assert!(it.refresh);
        assert_eq!(it.sources[&priority].state, SourceState::Buffered);
        assert_eq!(it.sources[&priority].bound, None);
        assert_eq!(polls.get(), 1);

        let _ = ready(it.peek());
        assert!(!it.refresh);

        let _ = ready(it.next());
        assert!(it.started);
        assert!(it.refresh);
        assert_eq!(it.sources[&priority].state, SourceState::Exhausted);
        assert_eq!(
            it.sources[&priority].bound,
            Some(ReplayKey::lowest(10.into()))
        );

        assert!(matches!(it.next().unwrap(), ReplayPoll::Pending { .. }));
        assert!(it.refresh);
        assert_eq!(it.sources[&priority].state, SourceState::Pending);
        assert_eq!(
            it.sources[&priority].bound,
            Some(ReplayKey::lowest(15.into()))
        );

        assert_eq!(it.next().unwrap(), ReplayPoll::Complete);
        assert!(!it.refresh);
        assert_eq!(it.sources[&priority].state, SourceState::Complete);

        reset_fails.set(true);
        assert!(it.reset_all_cursors().is_err());
        assert!(it.fault.is_some());

        reset_fails.set(false);
        it.reset_all_cursors().unwrap();
        assert_eq!(it.fault, None);
        assert!(!it.started);
        assert!(it.source_mode);
        assert!(it.refresh);
        assert_eq!(it.sources[&priority].state, SourceState::Exhausted);
        assert_eq!(it.sources[&priority].bound, None);

        it.remove_data("source", true);
        assert!(it.source_mode);
        it.reset_all_cursors().unwrap();
        assert!(!it.source_mode);
        assert!(!it.refresh);

        let mut failing = DataIterator::new();
        failing
            .add_source(
                "failing",
                Box::new(ScriptSource::new(vec![Step::Batch(vec![1]), Step::Fail])),
                true,
            )
            .unwrap();
        let _ = ready(failing.next());
        assert!(failing.next().is_err());
        assert!(failing.fault.is_some());
    }
}
