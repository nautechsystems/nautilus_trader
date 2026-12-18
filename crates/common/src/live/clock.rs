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

//! Live clock implementation using Tokio for real-time operations.

use std::{collections::BTreeMap, ops::Deref, sync::Arc};

use nautilus_core::{
    AtomicTime, DurationNanos, UnixNanos, correctness::check_predicate_true,
    time::get_atomic_clock_realtime,
};
use ustr::Ustr;

use super::timer::LiveTimer;
use crate::{
    clock::{
        CallbackRegistry, Clock, replace_existing_timer, validate_and_prepare_schedule,
        validate_and_prepare_time_alert, validate_and_prepare_timer,
    },
    runner::{TimeEventSender, purge_closed_time_event_callbacks, try_get_time_event_sender},
    timer::{TimeEventCallback, TimerInterval, TimerSchedule, create_valid_interval},
};

/// A real-time clock which uses system time.
///
/// Timestamps are guaranteed to be unique and monotonically increasing.
///
/// # Threading
///
/// The clock holds thread-local runtime state and must remain on its originating thread.
#[derive(Debug)]
pub struct LiveClock {
    time: &'static AtomicTime,
    timers: BTreeMap<Ustr, LiveTimer>,
    callbacks: CallbackRegistry,
    sender: Option<Arc<dyn TimeEventSender>>,
    sender_deferred: bool,
}

impl LiveClock {
    /// Creates a new [`LiveClock`] instance.
    #[must_use]
    pub fn new(sender: Option<Arc<dyn TimeEventSender>>) -> Self {
        Self {
            time: get_atomic_clock_realtime(),
            timers: BTreeMap::new(),
            callbacks: CallbackRegistry::new(),
            sender,
            sender_deferred: false,
        }
    }

    fn clear_expired_timers(&mut self) {
        self.timers.retain(|_, timer| !timer.is_expired());
        purge_closed_time_event_callbacks();
    }

    fn replace_existing_timer_if_needed(&mut self, name: &Ustr) {
        replace_existing_timer(&mut self.timers, name);
    }

    fn register_timer(
        &mut self,
        name: Ustr,
        interval: TimerInterval,
        start_time_ns: UnixNanos,
        stop_time_ns: Option<UnixNanos>,
        callback: Option<TimeEventCallback>,
        fire_immediately: bool,
    ) -> anyhow::Result<()> {
        check_predicate_true(
            callback.is_some() | self.callbacks.has_any_callback(&name),
            "No callbacks provided",
        )?;

        self.replace_existing_timer_if_needed(&name);
        if let Some(callback) = callback {
            self.callbacks.register_callback(name, callback);
        }

        let callback = self
            .callbacks
            .get_callback(&name)
            .expect("Callback should exist");

        let sender = self.resolve_time_event_sender();

        let mut timer = LiveTimer::new(
            name,
            interval,
            start_time_ns,
            stop_time_ns,
            callback,
            fire_immediately,
            sender,
        );

        timer.start();

        self.clear_expired_timers();
        self.timers.insert(name, timer);

        Ok(())
    }
}

impl Default for LiveClock {
    /// Creates a new default [`LiveClock`] instance.
    ///
    /// Uses `try_get_time_event_sender()` to allow creation before channels are initialized.
    fn default() -> Self {
        let mut clock = Self::new(try_get_time_event_sender());
        clock.sender_deferred = clock.sender.is_none();
        clock
    }
}

impl Deref for LiveClock {
    type Target = AtomicTime;

    fn deref(&self) -> &Self::Target {
        self.time
    }
}

impl Clock for LiveClock {
    fn timestamp_ns(&self) -> UnixNanos {
        self.time.get_time_ns()
    }

    fn timestamp_us(&self) -> u64 {
        self.time.get_time_us()
    }

    fn timestamp_ms(&self) -> u64 {
        self.time.get_time_ms()
    }

    fn timestamp(&self) -> f64 {
        self.time.get_time()
    }

    fn timer_names(&self) -> Vec<&str> {
        self.timers
            .iter()
            .filter(|(_, timer)| !timer.is_expired())
            .map(|(k, _)| k.as_str())
            .collect()
    }

    fn timer_count(&self) -> usize {
        self.timers
            .iter()
            .filter(|(_, timer)| !timer.is_expired())
            .count()
    }

    fn timer_exists(&self, name: &Ustr) -> bool {
        self.timers
            .get(name)
            .is_some_and(|timer| !timer.is_expired())
    }

    fn register_default_handler(&mut self, handler: TimeEventCallback) {
        self.callbacks.register_default_handler(handler);
    }

    fn cancel_default_handler(&mut self) {
        self.callbacks.cancel_default_handler();
    }

    fn cancel_callbacks(&mut self) {
        self.callbacks.clear();
    }

    fn set_time_alert_ns(
        &mut self,
        name: &str,
        alert_time_ns: UnixNanos,
        callback: Option<TimeEventCallback>,
        allow_past: Option<bool>,
    ) -> anyhow::Result<()> {
        let ts_now = self.get_time_ns();
        let (name, alert_time_ns) =
            validate_and_prepare_time_alert(name, alert_time_ns, allow_past, ts_now)?;

        check_predicate_true(
            callback.is_some() | self.callbacks.has_any_callback(&name),
            "No callbacks provided",
        )?;

        self.replace_existing_timer_if_needed(&name);
        if let Some(callback) = callback {
            self.callbacks.register_callback(name, callback);
        }

        let callback = self
            .callbacks
            .get_callback(&name)
            .expect("Callback should exist");

        // Safe to calculate interval now that we've ensured alert_time_ns >= ts_now
        let interval_ns = create_valid_interval(alert_time_ns - ts_now);
        let fire_immediately = alert_time_ns == ts_now;
        let sender = self.resolve_time_event_sender();

        let mut timer = LiveTimer::new(
            name,
            interval_ns,
            ts_now,
            Some(alert_time_ns),
            callback,
            fire_immediately,
            sender,
        );

        timer.start();

        self.clear_expired_timers();
        self.timers.insert(name, timer);

        Ok(())
    }

    fn set_timer_ns(
        &mut self,
        name: &str,
        interval_ns: DurationNanos,
        start_time_ns: Option<UnixNanos>,
        stop_time_ns: Option<UnixNanos>,
        callback: Option<TimeEventCallback>,
        allow_past: Option<bool>,
        fire_immediately: Option<bool>,
    ) -> anyhow::Result<()> {
        let (name, start_time_ns, stop_time_ns, _, fire_immediately) = validate_and_prepare_timer(
            name,
            interval_ns,
            start_time_ns,
            stop_time_ns,
            allow_past,
            fire_immediately,
            self.get_time_ns(),
        )?;
        self.register_timer(
            name,
            TimerInterval::Fixed(create_valid_interval(interval_ns)),
            start_time_ns,
            stop_time_ns,
            callback,
            fire_immediately,
        )
    }

    fn set_timer_schedule(
        &mut self,
        name: &str,
        schedule: Arc<dyn TimerSchedule>,
        stop_time_ns: Option<UnixNanos>,
        callback: Option<TimeEventCallback>,
        allow_past: Option<bool>,
        fire_immediately: Option<bool>,
    ) -> anyhow::Result<()> {
        let start_time_ns = schedule.start_time_ns();
        let interval = TimerInterval::Schedule(schedule);
        let (name, start_time_ns, stop_time_ns, _, fire_immediately) =
            validate_and_prepare_schedule(
                name,
                &interval,
                Some(start_time_ns),
                stop_time_ns,
                allow_past,
                fire_immediately,
                self.get_time_ns(),
            )?;
        self.register_timer(
            name,
            interval,
            start_time_ns,
            stop_time_ns,
            callback,
            fire_immediately,
        )
    }

    fn next_time_ns(&self, name: &str) -> Option<UnixNanos> {
        self.timers
            .get(&Ustr::from(name))
            .filter(|timer| !timer.is_expired())
            .map(LiveTimer::next_time_ns)
    }

    fn cancel_timer(&mut self, name: &str) {
        let timer = self.timers.remove(&Ustr::from(name));
        if let Some(mut timer) = timer {
            timer.cancel();
        }
    }

    fn cancel_timers(&mut self) {
        for timer in &mut self.timers.values_mut() {
            timer.cancel();
        }

        self.timers.clear();
    }

    fn reset(&mut self) {
        self.cancel_timers();
        self.callbacks.clear();
    }
}

impl LiveClock {
    fn resolve_time_event_sender(&mut self) -> Option<Arc<dyn TimeEventSender>> {
        if self.sender.is_none() && self.sender_deferred {
            self.sender = try_get_time_event_sender();
        }

        self.sender.clone()
    }
}

#[cfg(test)]
#[cfg(not(all(feature = "simulation", madsim)))]
mod tests {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
            mpsc,
        },
        time::Duration,
    };

    use nautilus_core::{DurationNanos, UnixNanos, time::get_atomic_clock_realtime};
    use parking_lot::Mutex;
    use rstest::rstest;
    use ustr::Ustr;

    use super::*;
    use crate::{
        calendar::CalendarSchedule,
        clock::Clock,
        runner::{TimeEventMessage, TimeEventSender, replace_time_event_sender},
        testing::wait_until,
        timer::{TimeEvent, TimeEventCallback},
    };

    #[derive(Debug)]
    struct CollectingSender {
        events: Arc<Mutex<Vec<(TimeEvent, UnixNanos)>>>,
    }

    impl CollectingSender {
        fn new(events: Arc<Mutex<Vec<(TimeEvent, UnixNanos)>>>) -> Self {
            Self { events }
        }
    }

    impl TimeEventSender for CollectingSender {
        fn send(&self, message: TimeEventMessage) {
            let now_ns = get_atomic_clock_realtime().get_time_ns();
            let event = message.event().clone();
            message.dispatch();
            self.events.lock().push((event, now_ns));
        }
    }

    #[derive(Debug)]
    struct QueuedSender(mpsc::Sender<TimeEventMessage>);

    impl TimeEventSender for QueuedSender {
        fn send(&self, message: TimeEventMessage) {
            self.0.send(message).unwrap();
        }
    }

    #[rstest]
    #[case::alert(false)]
    #[case::timer(true)]
    fn test_live_clock_revokes_queued_callbacks(
        #[case] recurring: bool,
        #[values(false, true)] named: bool,
        #[values(false, true)] local: bool,
    ) {
        let (tx, rx) = mpsc::channel();
        let sender = Arc::new(QueuedSender(tx));
        let mut clock = LiveClock::new(Some(sender));
        let calls = Arc::new(AtomicUsize::new(0));
        let callback_calls = calls.clone();
        let callback = move |_: TimeEvent| {
            callback_calls.fetch_add(1, Ordering::Relaxed);
        };

        let callback = if local {
            TimeEventCallback::RustLocal(std::rc::Rc::new(callback))
        } else {
            TimeEventCallback::from(callback)
        };

        clock.register_default_handler(callback.clone());
        for retire in [false, true] {
            let explicit = named.then(|| callback.clone());

            if recurring {
                clock
                    .set_timer_ns(
                        "queued",
                        DurationNanos::from_secs(60),
                        None,
                        None,
                        explicit,
                        None,
                        Some(true),
                    )
                    .unwrap();
            } else {
                clock
                    .set_time_alert_ns("queued", clock.timestamp_ns(), explicit, None)
                    .unwrap();
            }

            let message = rx.recv_timeout(Duration::from_secs(2)).unwrap();
            clock.cancel_timers();
            if retire {
                clock.cancel_default_handler();
                clock.cancel_callbacks();
            }

            assert!(message.dispatch());
            assert_eq!(calls.load(Ordering::Relaxed), 1);
        }
    }

    #[derive(Debug)]
    struct PausingCollectingSender {
        collector: CollectingSender,
        paused_tx: mpsc::Sender<()>,
        release_rx: Mutex<mpsc::Receiver<()>>,
        pause_once: AtomicBool,
    }

    impl PausingCollectingSender {
        fn new(
            events: Arc<Mutex<Vec<(TimeEvent, UnixNanos)>>>,
        ) -> (Arc<Self>, mpsc::Receiver<()>, mpsc::Sender<()>) {
            let (paused_tx, paused_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();

            let sender = Arc::new(Self {
                collector: CollectingSender::new(events),
                paused_tx,
                release_rx: Mutex::new(release_rx),
                pause_once: AtomicBool::new(true),
            });

            (sender, paused_rx, release_tx)
        }
    }

    impl TimeEventSender for PausingCollectingSender {
        fn send(&self, message: TimeEventMessage) {
            self.collector.send(message);

            if self.pause_once.swap(false, Ordering::SeqCst) {
                self.paused_tx.send(()).expect("timer send should pause");
                self.release_rx
                    .lock()
                    .recv()
                    .expect("timer send should release");
            }
        }
    }

    fn wait_for_events(
        events: &Arc<Mutex<Vec<(TimeEvent, UnixNanos)>>>,
        target: usize,
        timeout: Duration,
    ) {
        wait_until(|| events.lock().len() >= target, timeout);
    }

    #[rstest]
    fn test_live_clock_timer_replacement_cancels_previous_task() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let (sender, paused_rx, release_tx) = PausingCollectingSender::new(Arc::clone(&events));

        let mut clock = LiveClock::new(Some(sender));
        clock.register_default_handler(TimeEventCallback::from(|_| {}));

        let fast_interval = DurationNanos::from_millis(10);
        clock
            .set_timer_ns("replace", fast_interval, None, None, None, None, None)
            .unwrap();

        paused_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("fast timer send should pause");
        events.lock().clear();

        let slow_interval = DurationNanos::from_millis(30);
        clock
            .set_timer_ns("replace", slow_interval, None, None, None, None, None)
            .unwrap();
        release_tx.send(()).expect("fast timer send should release");

        wait_for_events(&events, 3, Duration::from_secs(2));

        let snapshot = events.lock().clone();
        let diffs: Vec<DurationNanos> = snapshot
            .array_windows()
            .map(|[a, b]| b.0.ts_event - a.0.ts_event)
            .collect();

        assert!(!diffs.is_empty());

        for diff in diffs {
            assert_eq!(diff, slow_interval);
        }

        clock.cancel_timers();
    }

    #[rstest]
    fn test_live_clock_time_alert_persists_callback() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let sender = Arc::new(CollectingSender::new(Arc::clone(&events)));

        let mut clock = LiveClock::new(Some(sender));
        clock.register_default_handler(TimeEventCallback::from(|_| {}));

        let now = clock.timestamp_ns();
        let alert_time = now + DurationNanos::from_mins(1);

        clock
            .set_time_alert_ns("alert-callback", alert_time, None, None)
            .unwrap();

        assert!(
            clock
                .callbacks
                .has_any_callback(&Ustr::from("alert-callback"))
        );

        clock.cancel_timers();
    }

    #[rstest]
    fn test_default_live_clock_resolves_sender_after_initialization() {
        std::thread::spawn(|| {
            let events = Arc::new(Mutex::new(Vec::new()));
            let sender = Arc::new(CollectingSender::new(Arc::clone(&events)));
            let mut clock = LiveClock::default();
            assert!(clock.sender.is_none());

            replace_time_event_sender(sender);
            let mut explicit_senderless = LiveClock::new(None);
            assert!(explicit_senderless.resolve_time_event_sender().is_none());

            let alert_time = clock.timestamp_ns();
            clock
                .set_time_alert_ns(
                    "late-sender",
                    alert_time,
                    Some(TimeEventCallback::from(|_| {})),
                    None,
                )
                .unwrap();
            wait_for_events(&events, 1, Duration::from_secs(2));

            assert!(clock.sender.is_some());
            let events = events.lock();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].0.name, Ustr::from("late-sender"));
        })
        .join()
        .expect("live clock sender test thread should join");
    }

    #[rstest]
    fn test_live_clock_reset_stops_active_timers() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let (sender, paused_rx, release_tx) = PausingCollectingSender::new(Arc::clone(&events));

        let mut clock = LiveClock::new(Some(sender.clone()));

        clock
            .set_timer_ns(
                "reset-test",
                DurationNanos::from_millis(15),
                None,
                None,
                Some(TimeEventCallback::from(|_| {})),
                None,
                None,
            )
            .unwrap();

        paused_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("timer send should pause");

        assert_eq!(events.lock().len(), 1);
        assert_eq!(clock.timer_count(), 1);

        clock.reset();
        release_tx.send(()).expect("timer send should release");

        // Only the test and clock retain the sender after the canceled task exits
        wait_until(|| Arc::strong_count(&sender) == 2, Duration::from_secs(2));

        assert_eq!(events.lock().len(), 1);
        assert_eq!(clock.timer_count(), 0);
        assert!(clock.timer_names().is_empty());
        assert!(!clock.callbacks.has_any_callback(&Ustr::from("reset-test")));
    }

    #[rstest]
    fn test_live_clock_timer_exists_consistent_after_expiry() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let (sender, paused_rx, release_tx) = PausingCollectingSender::new(Arc::clone(&events));

        let mut clock = LiveClock::new(Some(sender));
        clock.register_default_handler(TimeEventCallback::from(|_| {}));

        let name = Ustr::from("expiring");
        let interval_ns = DurationNanos::from_millis(10);
        // A late start preserves a first tick at the inclusive stop boundary
        let stop_time = clock.timestamp_ns();
        let start_time = stop_time - interval_ns;

        clock
            .set_timer_ns(
                name.as_str(),
                interval_ns,
                Some(start_time),
                Some(stop_time),
                None,
                Some(true),
                None,
            )
            .unwrap();

        paused_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("timer send should pause");

        assert!(clock.timer_exists(&name));
        release_tx.send(()).expect("timer send should release");

        wait_until(|| clock.timer_count() == 0, Duration::from_secs(2));

        let events = events.lock();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0.ts_event, stop_time);

        // An expired timer is purged only lazily on the next set/cancel call,
        // so the entry still sits in the map; the introspection surfaces
        // must nevertheless agree it is gone
        assert!(clock.timers.contains_key(&name));
        assert!(!clock.timer_exists(&name));
        assert_eq!(clock.timer_count(), 0);
        assert!(clock.timer_names().is_empty());
        assert!(clock.next_time_ns(name.as_str()).is_none());
    }

    #[rstest]
    fn test_live_clock_failed_set_time_alert_ns_preserves_existing_timer() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let sender = Arc::new(CollectingSender::new(Arc::clone(&events)));

        // No default handler registered
        let mut clock = LiveClock::new(Some(sender));

        let now = clock.timestamp_ns();
        let alert_time = now + DurationNanos::from_mins(1);

        clock
            .set_time_alert_ns(
                "alert",
                alert_time,
                Some(TimeEventCallback::from(|_| {})),
                None,
            )
            .unwrap();
        assert_eq!(clock.next_time_ns("alert"), Some(alert_time));

        // Callbacks released (e.g. partial component teardown) while the alert still lives
        clock.cancel_callbacks();

        // Rescheduling without a callback fails the predicate check; the error
        // return must not have destroyed the previously scheduled alert
        let err = clock
            .set_time_alert_ns("alert", alert_time + DurationNanos::new(1000), None, None)
            .unwrap_err();
        assert!(
            err.to_string().contains("No callbacks provided"),
            "unexpected error: {err}"
        );
        assert!(clock.timer_exists(&Ustr::from("alert")));
        assert_eq!(clock.next_time_ns("alert"), Some(alert_time));

        clock.cancel_timers();
    }

    #[rstest]
    fn test_live_clock_registers_deadline_schedule_with_default_callback_and_inclusive_stop() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let sender = Arc::new(CollectingSender::new(events.clone()));
        let mut clock = LiveClock::new(Some(sender));
        clock.register_default_handler(TimeEventCallback::from(|_| {}));
        let origin = clock.timestamp_ns();
        let first = origin + DurationNanos::from_millis(200);

        let schedule = Arc::new(
            CalendarSchedule::new(
                &origin.to_datetime_utc().to_zoned(jiff::tz::TimeZone::UTC),
                jiff::Span::new().milliseconds(200),
            )
            .unwrap(),
        );

        clock
            .set_timer_schedule("deadline", schedule, Some(first), None, None, None)
            .unwrap();
        assert_eq!(clock.next_time_ns("deadline"), Some(first));
        wait_until(|| clock.timer_count() == 0, Duration::from_secs(2));
        let recorded = events.lock();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].0.name, Ustr::from("deadline"));
        assert_eq!(recorded[0].0.ts_event, first);
        assert!(recorded[0].0.ts_init >= first);
        assert_eq!(clock.next_time_ns("deadline"), None);
    }
}
