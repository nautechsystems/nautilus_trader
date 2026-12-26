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

//! Time event accumulation and scheduling for the backtest engine.

use std::{
    cmp::{Ordering, Reverse},
    collections::BinaryHeap,
};

use nautilus_common::{clock::VirtualClock, timer::TimeEventHandler};
use nautilus_core::UnixNanos;

/// Provides a means of accumulating and draining time event handlers using a priority queue.
///
/// Events are maintained in timestamp order using a binary heap, allowing efficient
/// retrieval of the next event to process.
#[derive(Debug)]
pub struct TimeEventAccumulator {
    heap: BinaryHeap<Reverse<AccumulatedTimeEventHandler>>,
    next_sequence: u64,
}

#[derive(Clone, Debug)]
struct AccumulatedTimeEventHandler {
    handler: TimeEventHandler,
    // Replaces the handler's random event ID as the final heap tie-break.
    sequence: u64,
}

pub(crate) fn compare_time_handlers(left: &TimeEventHandler, right: &TimeEventHandler) -> Ordering {
    left.event
        .ts_event
        .cmp(&right.event.ts_event)
        .then_with(|| left.event.name.cmp(&right.event.name))
        .then_with(|| left.event.ts_init.cmp(&right.event.ts_init))
}

impl AccumulatedTimeEventHandler {
    fn cmp_key(&self, other: &Self) -> Ordering {
        compare_time_handlers(&self.handler, &other.handler)
            .then_with(|| self.sequence.cmp(&other.sequence))
    }
}

impl PartialOrd for AccumulatedTimeEventHandler {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for AccumulatedTimeEventHandler {
    fn eq(&self, other: &Self) -> bool {
        self.cmp_key(other).is_eq()
    }
}

impl Eq for AccumulatedTimeEventHandler {}

impl Ord for AccumulatedTimeEventHandler {
    fn cmp(&self, other: &Self) -> Ordering {
        self.cmp_key(other)
    }
}

impl TimeEventAccumulator {
    /// Creates a new [`TimeEventAccumulator`] instance.
    #[must_use]
    pub fn new() -> Self {
        Self {
            heap: BinaryHeap::new(),
            next_sequence: 0,
        }
    }

    pub(crate) fn push(&mut self, handler: TimeEventHandler) {
        let sequence = self.next_sequence;
        self.next_sequence = self
            .next_sequence
            .checked_add(1)
            .expect("Time event accumulator sequence overflow");
        self.heap
            .push(Reverse(AccumulatedTimeEventHandler { handler, sequence }));
    }

    /// Advance the given clock to the `to_time_ns` and push events to the heap.
    pub fn advance_clock(
        &mut self,
        clock: &mut VirtualClock,
        to_time_ns: UnixNanos,
        set_time: bool,
    ) {
        let events = clock.advance_time(to_time_ns, set_time);
        let handlers = clock.match_handlers(events);
        for handler in handlers {
            self.push(handler);
        }
    }

    /// Peek at the next event timestamp without removing it.
    ///
    /// Returns `None` if the heap is empty.
    #[must_use]
    pub fn peek_next_time(&self) -> Option<UnixNanos> {
        self.heap.peek().map(|h| h.0.handler.event.ts_event)
    }

    /// Pop the next event if its timestamp is at or before `ts_now`.
    ///
    /// Returns `None` if the heap is empty or the next event is after `ts_now`.
    pub fn pop_next_at_or_before(&mut self, ts_now: UnixNanos) -> Option<TimeEventHandler> {
        if self
            .heap
            .peek()
            .is_some_and(|h| h.0.handler.event.ts_event <= ts_now)
        {
            self.heap.pop().map(|h| h.0.handler)
        } else {
            None
        }
    }

    pub(crate) fn take_at(
        &mut self,
        ts_event: UnixNanos,
        mut predicate: impl FnMut(&TimeEventHandler) -> bool,
    ) -> Vec<TimeEventHandler> {
        let mut selected = Vec::new();
        self.heap.retain(|Reverse(entry)| {
            if entry.handler.event.ts_event == ts_event && predicate(&entry.handler) {
                selected.push(entry.clone());
                false
            } else {
                true
            }
        });

        selected.sort_unstable();
        selected.into_iter().map(|entry| entry.handler).collect()
    }

    /// Check if the heap is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.heap.is_empty()
    }

    /// Get the number of events in the heap.
    #[must_use]
    pub fn len(&self) -> usize {
        self.heap.len()
    }

    /// Clear all events from the heap.
    pub fn clear(&mut self) {
        self.heap.clear();
        self.next_sequence = 0;
    }

    /// Cancels accumulated events for a timer already advanced off its clock.
    pub(crate) fn cancel_timer(&mut self, name: &str) {
        self.heap
            .retain(|handler| handler.0.handler.event.name.as_str() != name);
    }

    /// Drain all events from the heap in timestamp order.
    ///
    /// This is provided for backwards compatibility with code that expects
    /// batch processing. For iterative processing, prefer `pop_next_at_or_before`.
    pub fn drain(&mut self) -> Vec<TimeEventHandler> {
        let mut handlers = Vec::with_capacity(self.heap.len());
        while let Some(scheduled) = self.heap.pop() {
            handlers.push(scheduled.0.handler);
        }
        handlers
    }
}

impl Default for TimeEventAccumulator {
    /// Creates a new default [`TimeEventAccumulator`] instance.
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod determinism_tests {
    use nautilus_common::timer::{TimeEvent, TimeEventCallback};
    use nautilus_core::UUID4;
    use rstest::rstest;
    use ustr::Ustr;

    use super::*;

    #[rstest]
    fn test_accumulator_preserves_fifo_order_for_identical_timer_keys() {
        let callback = TimeEventCallback::from(|_: TimeEvent| {});
        let first_event = TimeEvent::new(
            Ustr::from("REBALANCE"),
            UUID4::from("ffffffff-ffff-4fff-bfff-ffffffffffff"),
            100.into(),
            100.into(),
        );
        let second_event = TimeEvent::new(
            Ustr::from("REBALANCE"),
            UUID4::from("00000000-0000-4000-8000-000000000000"),
            100.into(),
            100.into(),
        );

        let mut accumulator = TimeEventAccumulator::new();
        accumulator.push(TimeEventHandler::new(first_event.clone(), callback.clone()));
        accumulator.push(TimeEventHandler::new(second_event, callback));

        let popped = accumulator
            .pop_next_at_or_before(100.into())
            .expect("Expected first accumulated timer");
        assert_eq!(popped.event.event_id, first_event.event_id);
    }
}

#[cfg(all(test, feature = "python"))]
mod tests {
    use nautilus_common::timer::{TimeEvent, TimeEventCallback};
    use nautilus_core::UUID4;
    use pyo3::{Py, Python, prelude::*, types::PyList};
    use rstest::*;
    use ustr::Ustr;

    use super::*;

    #[rstest]
    fn test_accumulator_pop_in_order() {
        Python::initialize();
        Python::attach(|py| {
            let py_list = PyList::empty(py);
            let py_append = Py::from(py_list.getattr("append").unwrap());

            let mut accumulator = TimeEventAccumulator::new();

            let time_event1 = TimeEvent::new(
                Ustr::from("TEST_EVENT_1"),
                UUID4::new(),
                100.into(),
                100.into(),
            );
            let time_event2 = TimeEvent::new(
                Ustr::from("TEST_EVENT_2"),
                UUID4::new(),
                300.into(),
                300.into(),
            );
            let time_event3 = TimeEvent::new(
                Ustr::from("TEST_EVENT_3"),
                UUID4::new(),
                200.into(),
                200.into(),
            );

            let callback = TimeEventCallback::from(py_append.into_any());

            let handler1 = TimeEventHandler::new(time_event1.clone(), callback.clone());
            let handler2 = TimeEventHandler::new(time_event2.clone(), callback.clone());
            let handler3 = TimeEventHandler::new(time_event3.clone(), callback);

            accumulator.push(handler1);
            accumulator.push(handler2);
            accumulator.push(handler3);
            assert_eq!(accumulator.len(), 3);

            let popped1 = accumulator.pop_next_at_or_before(1000.into()).unwrap();
            assert_eq!(popped1.event.ts_event, time_event1.ts_event);

            let popped2 = accumulator.pop_next_at_or_before(1000.into()).unwrap();
            assert_eq!(popped2.event.ts_event, time_event3.ts_event);

            let popped3 = accumulator.pop_next_at_or_before(1000.into()).unwrap();
            assert_eq!(popped3.event.ts_event, time_event2.ts_event);

            assert!(accumulator.is_empty());
        });
    }

    #[rstest]
    fn test_accumulator_pop_same_timestamp_in_name_order() {
        Python::initialize();
        Python::attach(|py| {
            let py_list = PyList::empty(py);
            let py_append = Py::from(py_list.getattr("append").unwrap());

            let mut accumulator = TimeEventAccumulator::new();
            let callback = TimeEventCallback::from(py_append.into_any());

            let spread_event = TimeEvent::new(
                Ustr::from("SPREAD_QUOTE_ESM4"),
                UUID4::new(),
                100.into(),
                100.into(),
            );
            let time_bar_event = TimeEvent::new(
                Ustr::from("TIME_BAR_ESM4-2-MINUTE-ASK-INTERNAL"),
                UUID4::new(),
                100.into(),
                100.into(),
            );

            accumulator.push(TimeEventHandler::new(
                time_bar_event.clone(),
                callback.clone(),
            ));
            accumulator.push(TimeEventHandler::new(spread_event.clone(), callback));

            let popped1 = accumulator.pop_next_at_or_before(100.into()).unwrap();
            assert_eq!(popped1.event.ts_event, spread_event.ts_event);
            assert_eq!(popped1.event.name, spread_event.name);

            let popped2 = accumulator.pop_next_at_or_before(100.into()).unwrap();
            assert_eq!(popped2.event.ts_event, time_bar_event.ts_event);
            assert_eq!(popped2.event.name, time_bar_event.name);
        });
    }

    #[rstest]
    fn test_accumulator_pop_respects_timestamp() {
        Python::initialize();
        Python::attach(|py| {
            let py_list = PyList::empty(py);
            let py_append = Py::from(py_list.getattr("append").unwrap());

            let mut accumulator = TimeEventAccumulator::new();

            let time_event1 = TimeEvent::new(
                Ustr::from("TEST_EVENT_1"),
                UUID4::new(),
                100.into(),
                100.into(),
            );
            let time_event2 = TimeEvent::new(
                Ustr::from("TEST_EVENT_2"),
                UUID4::new(),
                300.into(),
                300.into(),
            );

            let callback = TimeEventCallback::from(py_append.into_any());

            accumulator.push(TimeEventHandler::new(time_event1.clone(), callback.clone()));
            accumulator.push(TimeEventHandler::new(time_event2.clone(), callback));

            let popped1 = accumulator.pop_next_at_or_before(200.into()).unwrap();
            assert_eq!(popped1.event.ts_event, time_event1.ts_event);

            // Event at 300 should not be returned with ts=200
            assert!(accumulator.pop_next_at_or_before(200.into()).is_none());

            let popped2 = accumulator.pop_next_at_or_before(300.into()).unwrap();
            assert_eq!(popped2.event.ts_event, time_event2.ts_event);
        });
    }

    #[rstest]
    fn test_peek_next_time() {
        Python::initialize();
        Python::attach(|py| {
            let py_list = PyList::empty(py);
            let py_append = Py::from(py_list.getattr("append").unwrap());
            let callback = TimeEventCallback::from(py_append.into_any());

            let mut accumulator = TimeEventAccumulator::new();
            assert!(accumulator.peek_next_time().is_none());

            let time_event1 = TimeEvent::new(
                Ustr::from("TEST_EVENT_1"),
                UUID4::new(),
                200.into(),
                200.into(),
            );
            let time_event2 = TimeEvent::new(
                Ustr::from("TEST_EVENT_2"),
                UUID4::new(),
                100.into(),
                100.into(),
            );

            accumulator.push(TimeEventHandler::new(time_event1, callback.clone()));
            assert_eq!(accumulator.peek_next_time(), Some(200.into()));

            accumulator.push(TimeEventHandler::new(time_event2, callback));
            assert_eq!(accumulator.peek_next_time(), Some(100.into()));
        });
    }

    #[rstest]
    fn test_drain_returns_in_order() {
        Python::initialize();
        Python::attach(|py| {
            let py_list = PyList::empty(py);
            let py_append = Py::from(py_list.getattr("append").unwrap());
            let callback = TimeEventCallback::from(py_append.into_any());

            let mut accumulator = TimeEventAccumulator::new();

            for ts in [300_u64, 100, 200] {
                let event = TimeEvent::new(Ustr::from("TEST"), UUID4::new(), ts.into(), ts.into());
                accumulator.push(TimeEventHandler::new(event, callback.clone()));
            }

            let handlers = accumulator.drain();

            assert_eq!(handlers.len(), 3);
            assert_eq!(handlers[0].event.ts_event.as_u64(), 100);
            assert_eq!(handlers[1].event.ts_event.as_u64(), 200);
            assert_eq!(handlers[2].event.ts_event.as_u64(), 300);
            assert!(accumulator.is_empty());
        });
    }

    #[rstest]
    fn test_interleaved_push_pop_maintains_order() {
        Python::initialize();
        Python::attach(|py| {
            let py_list = PyList::empty(py);
            let py_append = Py::from(py_list.getattr("append").unwrap());
            let callback = TimeEventCallback::from(py_append.into_any());

            let mut accumulator = TimeEventAccumulator::new();
            let mut popped_timestamps: Vec<u64> = Vec::new();

            for ts in [100_u64, 300] {
                let event = TimeEvent::new(Ustr::from("TEST"), UUID4::new(), ts.into(), ts.into());
                accumulator.push(TimeEventHandler::new(event, callback.clone()));
            }

            let handler = accumulator.pop_next_at_or_before(1000.into()).unwrap();
            popped_timestamps.push(handler.event.ts_event.as_u64());

            // Simulate callback scheduling new event at 150 (between popped 100 and pending 300)
            let event = TimeEvent::new(Ustr::from("NEW"), UUID4::new(), 150.into(), 150.into());
            accumulator.push(TimeEventHandler::new(event, callback));

            while let Some(handler) = accumulator.pop_next_at_or_before(1000.into()) {
                popped_timestamps.push(handler.event.ts_event.as_u64());
            }

            assert_eq!(popped_timestamps, vec![100, 150, 300]);
        });
    }

    #[rstest]
    fn test_same_timestamp_events() {
        Python::initialize();
        Python::attach(|py| {
            let py_list = PyList::empty(py);
            let py_append = Py::from(py_list.getattr("append").unwrap());
            let callback = TimeEventCallback::from(py_append.into_any());

            let mut accumulator = TimeEventAccumulator::new();

            for i in 0..3 {
                let event = TimeEvent::new(
                    Ustr::from(&format!("EVENT_{i}")),
                    UUID4::new(),
                    100.into(),
                    100.into(),
                );
                accumulator.push(TimeEventHandler::new(event, callback.clone()));
            }

            let mut count = 0;

            while let Some(handler) = accumulator.pop_next_at_or_before(100.into()) {
                assert_eq!(handler.event.ts_event.as_u64(), 100);
                count += 1;
            }
            assert_eq!(count, 3);
        });
    }

    #[rstest]
    fn test_pop_at_exact_timestamp_boundary() {
        Python::initialize();
        Python::attach(|py| {
            let py_list = PyList::empty(py);
            let py_append = Py::from(py_list.getattr("append").unwrap());
            let callback = TimeEventCallback::from(py_append.into_any());

            let mut accumulator = TimeEventAccumulator::new();

            let event = TimeEvent::new(Ustr::from("TEST"), UUID4::new(), 100.into(), 100.into());
            accumulator.push(TimeEventHandler::new(event, callback));

            let handler = accumulator.pop_next_at_or_before(100.into());
            assert!(handler.is_some());
            assert_eq!(handler.unwrap().event.ts_event.as_u64(), 100);

            let event2 = TimeEvent::new(Ustr::from("TEST2"), UUID4::new(), 200.into(), 200.into());
            accumulator.push(TimeEventHandler::new(
                event2,
                TimeEventCallback::from(Py::from(py_list.getattr("append").unwrap()).into_any()),
            ));

            assert!(accumulator.pop_next_at_or_before(199.into()).is_none());
            assert!(accumulator.pop_next_at_or_before(200.into()).is_some());
        });
    }
}
