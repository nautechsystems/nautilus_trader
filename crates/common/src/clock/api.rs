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

//! User-facing facade over clock operations.

use std::{
    cell::{Ref, RefCell, RefMut},
    fmt::Debug,
    sync::Arc,
    time::Duration,
};

use jiff::{Span, Timestamp, Zoned};
use nautilus_core::{
    DurationNanos, UnixNanos,
    datetime::{NANOSECONDS_IN_SECOND, try_datetime_to_unix_nanos},
};
use ustr::Ustr;

use super::{Clock, duration_to_nanos};
use crate::{
    calendar::CalendarSchedule,
    component::ComponentAccessError,
    timer::{TimeEventCallback, TimerSchedule},
};

/// Provides a user-facing facade over clock operations.
///
/// Calls delegate to either a borrowed [`Clock`] or a set of operation handlers.
/// Panics from supplied operation handlers propagate to the caller.
#[derive(Debug)]
pub struct ClockApi<'a> {
    backing: ClockApiBacking<'a>,
}

impl<'a> ClockApi<'a> {
    pub(crate) fn new(clock: &'a RefCell<dyn Clock>) -> Self {
        Self {
            backing: ClockApiBacking::Native(clock),
        }
    }

    /// Creates a clock API backed by the supplied operation handlers.
    ///
    /// The nanosecond timestamp handler also supplies the derived UTC, second, millisecond, and
    /// microsecond values. Timestamp-based scheduling methods convert their inputs before invoking
    /// the corresponding nanosecond handler.
    #[doc(hidden)]
    #[must_use]
    #[expect(
        clippy::too_many_arguments,
        reason = "clock API backing mirrors the full ClockApi surface"
    )]
    pub fn from_handlers<
        TimestampNs,
        SetTimeAlertNs,
        SetTimerNs,
        TimerNames,
        TimerCount,
        TimerExists,
        NextTimeNs,
        CancelTimer,
        CancelTimers,
    >(
        timestamp_ns: TimestampNs,
        set_time_alert_ns: SetTimeAlertNs,
        set_timer_ns: SetTimerNs,
        timer_names: TimerNames,
        timer_count: TimerCount,
        timer_exists: TimerExists,
        next_time_ns: NextTimeNs,
        cancel_timer: CancelTimer,
        cancel_timers: CancelTimers,
    ) -> Self
    where
        TimestampNs: Fn() -> UnixNanos + 'a,
        SetTimeAlertNs:
            Fn(&str, UnixNanos, Option<TimeEventCallback>, Option<bool>) -> anyhow::Result<()> + 'a,
        SetTimerNs: Fn(
                &str,
                DurationNanos,
                Option<UnixNanos>,
                Option<UnixNanos>,
                Option<TimeEventCallback>,
                Option<bool>,
                Option<bool>,
            ) -> anyhow::Result<()>
            + 'a,
        TimerNames: Fn() -> Vec<String> + 'a,
        TimerCount: Fn() -> usize + 'a,
        TimerExists: Fn(&str) -> bool + 'a,
        NextTimeNs: Fn(&str) -> Option<UnixNanos> + 'a,
        CancelTimer: Fn(&str) + 'a,
        CancelTimers: Fn() + 'a,
    {
        Self {
            backing: ClockApiBacking::Handlers(Box::new(ClockApiHandlers {
                timestamp_ns,
                set_time_alert_ns,
                set_timer_ns,
                timer_names,
                timer_count,
                timer_exists,
                next_time_ns,
                cancel_timer,
                cancel_timers,
            })),
        }
    }

    /// Returns the current UNIX timestamp in nanoseconds.
    ///
    /// # Panics
    ///
    /// Panics if native backing is used and the clock is already mutably borrowed.
    #[must_use]
    pub fn timestamp_ns(&self) -> UnixNanos {
        match &self.backing {
            ClockApiBacking::Native(clock) => clock_ref(clock, "timestamp_ns").timestamp_ns(),
            ClockApiBacking::Handlers(handlers) => handlers.timestamp_ns(),
        }
    }

    /// Returns the current UNIX timestamp in microseconds.
    ///
    /// # Panics
    ///
    /// Panics if native backing is used and the clock is already mutably borrowed.
    #[must_use]
    pub fn timestamp_us(&self) -> u64 {
        match &self.backing {
            ClockApiBacking::Native(clock) => clock_ref(clock, "timestamp_us").timestamp_us(),
            ClockApiBacking::Handlers(handlers) => handlers.timestamp_ns().as_micros(),
        }
    }

    /// Returns the current UNIX timestamp in milliseconds.
    ///
    /// # Panics
    ///
    /// Panics if native backing is used and the clock is already mutably borrowed.
    #[must_use]
    pub fn timestamp_ms(&self) -> u64 {
        match &self.backing {
            ClockApiBacking::Native(clock) => clock_ref(clock, "timestamp_ms").timestamp_ms(),
            ClockApiBacking::Handlers(handlers) => handlers.timestamp_ns().as_millis(),
        }
    }

    /// Returns the current UNIX timestamp in seconds.
    ///
    /// # Panics
    ///
    /// Panics if native backing is used and the clock is already mutably borrowed.
    #[must_use]
    pub fn timestamp(&self) -> f64 {
        match &self.backing {
            ClockApiBacking::Native(clock) => clock_ref(clock, "timestamp").timestamp(),
            ClockApiBacking::Handlers(handlers) => {
                handlers.timestamp_ns().as_f64() / (NANOSECONDS_IN_SECOND as f64)
            }
        }
    }

    /// Returns the current UTC timestamp.
    ///
    /// # Panics
    ///
    /// Panics if native backing is used and the clock is already mutably borrowed.
    #[must_use]
    pub fn utc_now(&self) -> Timestamp {
        match &self.backing {
            ClockApiBacking::Native(clock) => clock_ref(clock, "utc_now").utc_now(),
            ClockApiBacking::Handlers(handlers) => handlers.timestamp_ns().to_datetime_utc(),
        }
    }

    /// Sets a time alert for the specified UTC timestamp.
    ///
    /// See [`Clock::set_time_alert`] for timing and callback selection semantics.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The timestamp cannot be converted to [`UnixNanos`] or the backing clock
    ///   rejects the alert.
    /// - The native clock is already borrowed.
    pub fn set_time_alert(
        &self,
        name: &str,
        alert_time: Timestamp,
        callback: Option<TimeEventCallback>,
        allow_past: Option<bool>,
    ) -> anyhow::Result<()> {
        match &self.backing {
            ClockApiBacking::Native(clock) => clock_mut(clock, "set_time_alert")?
                .set_time_alert(name, alert_time, callback, allow_past),
            ClockApiBacking::Handlers(handlers) => handlers.set_time_alert_ns(
                name,
                try_datetime_to_unix_nanos(alert_time)?,
                callback,
                allow_past,
            ),
        }
    }

    /// Sets a time alert for the specified UNIX nanosecond timestamp.
    ///
    /// See [`Clock::set_time_alert_ns`] for timing and callback selection semantics.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The backing clock rejects the alert.
    /// - The native clock is already borrowed.
    pub fn set_time_alert_ns(
        &self,
        name: &str,
        alert_time_ns: UnixNanos,
        callback: Option<TimeEventCallback>,
        allow_past: Option<bool>,
    ) -> anyhow::Result<()> {
        match &self.backing {
            ClockApiBacking::Native(clock) => clock_mut(clock, "set_time_alert_ns")?
                .set_time_alert_ns(name, alert_time_ns, callback, allow_past),
            ClockApiBacking::Handlers(handlers) => {
                handlers.set_time_alert_ns(name, alert_time_ns, callback, allow_past)
            }
        }
    }

    /// Sets an interval timer using UTC timestamps.
    ///
    /// See [`Clock::set_timer`] for scheduling and callback selection semantics.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The interval exceeds `u64::MAX` nanoseconds, a timestamp cannot be
    ///   converted to [`UnixNanos`], or the backing clock rejects the timer.
    /// - The native clock is already borrowed.
    #[expect(clippy::too_many_arguments, reason = "timer scheduling mirrors Clock")]
    pub fn set_timer(
        &self,
        name: &str,
        interval: Duration,
        start_time: Option<Timestamp>,
        stop_time: Option<Timestamp>,
        callback: Option<TimeEventCallback>,
        allow_past: Option<bool>,
        fire_immediately: Option<bool>,
    ) -> anyhow::Result<()> {
        match &self.backing {
            ClockApiBacking::Native(clock) => clock_mut(clock, "set_timer")?.set_timer(
                name,
                interval,
                start_time,
                stop_time,
                callback,
                allow_past,
                fire_immediately,
            ),
            ClockApiBacking::Handlers(handlers) => handlers.set_timer_ns(
                name,
                duration_to_nanos(interval)?,
                start_time.map(try_datetime_to_unix_nanos).transpose()?,
                stop_time.map(try_datetime_to_unix_nanos).transpose()?,
                callback,
                allow_past,
                fire_immediately,
            ),
        }
    }

    /// Sets an interval timer using UNIX nanosecond timestamps.
    ///
    /// See [`Clock::set_timer_ns`] for scheduling and callback selection semantics.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The backing clock rejects the timer.
    /// - The native clock is already borrowed.
    #[expect(clippy::too_many_arguments, reason = "timer scheduling mirrors Clock")]
    pub fn set_timer_ns(
        &self,
        name: &str,
        interval_ns: DurationNanos,
        start_time_ns: Option<UnixNanos>,
        stop_time_ns: Option<UnixNanos>,
        callback: Option<TimeEventCallback>,
        allow_past: Option<bool>,
        fire_immediately: Option<bool>,
    ) -> anyhow::Result<()> {
        match &self.backing {
            ClockApiBacking::Native(clock) => clock_mut(clock, "set_timer_ns")?.set_timer_ns(
                name,
                interval_ns,
                start_time_ns,
                stop_time_ns,
                callback,
                allow_past,
                fire_immediately,
            ),
            ClockApiBacking::Handlers(handlers) => handlers.set_timer_ns(
                name,
                interval_ns,
                start_time_ns,
                stop_time_ns,
                callback,
                allow_past,
                fire_immediately,
            ),
        }
    }

    /// Registers a source of absolute UTC deadlines.
    ///
    /// See [`Clock::set_timer_schedule`] for timer lifecycle, flag, and callback semantics.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The backing clock rejects the schedule, or operation handlers back this API.
    /// - The native clock is already borrowed.
    pub fn set_timer_schedule(
        &self,
        name: &str,
        schedule: Arc<dyn TimerSchedule>,
        stop_time_ns: Option<UnixNanos>,
        callback: Option<TimeEventCallback>,
        allow_past: Option<bool>,
        fire_immediately: Option<bool>,
    ) -> anyhow::Result<()> {
        match &self.backing {
            ClockApiBacking::Native(clock) => clock_mut(clock, "set_timer_schedule")?
                .set_timer_schedule(
                    name,
                    schedule,
                    stop_time_ns,
                    callback,
                    allow_past,
                    fire_immediately,
                ),
            ClockApiBacking::Handlers(_) => {
                anyhow::bail!("Timer '{name}' needs a native clock for a deadline schedule")
            }
        }
    }

    /// Sets a calendar timer stepped in the timezone of `start_time`.
    ///
    /// Each occurrence is calculated from the original start. Days, weeks, months, and years
    /// preserve local wall-clock time across DST changes; time-only spans use elapsed time.
    /// Event timestamps remain UTC. See [`Clock::set_timer_ns`] for flags and callback selection.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The interval is not positive, or start or stop timestamps are outside
    ///   the [`UnixNanos`] range.
    /// - The backing clock rejects the schedule, or operation handlers back this API.
    /// - The native clock is already borrowed.
    #[expect(clippy::too_many_arguments, reason = "timer scheduling mirrors Clock")]
    pub fn set_timer_zoned(
        &self,
        name: &str,
        interval: Span,
        start_time: &Zoned,
        stop_time: Option<Timestamp>,
        callback: Option<TimeEventCallback>,
        allow_past: Option<bool>,
        fire_immediately: Option<bool>,
    ) -> anyhow::Result<()> {
        let schedule = CalendarSchedule::new(start_time, interval)?;
        self.set_timer_schedule(
            name,
            Arc::new(schedule),
            stop_time.map(try_datetime_to_unix_nanos).transpose()?,
            callback,
            allow_past,
            fire_immediately,
        )
    }

    /// Returns the names of active timers.
    ///
    /// # Panics
    ///
    /// Panics if native backing is used and the clock is already mutably borrowed.
    #[must_use]
    pub fn timer_names(&self) -> Vec<String> {
        match &self.backing {
            ClockApiBacking::Native(clock) => clock_ref(clock, "timer_names")
                .timer_names()
                .into_iter()
                .map(str::to_string)
                .collect(),
            ClockApiBacking::Handlers(handlers) => handlers.timer_names(),
        }
    }

    /// Returns the count of active timers.
    ///
    /// # Panics
    ///
    /// Panics if native backing is used and the clock is already mutably borrowed.
    #[must_use]
    pub fn timer_count(&self) -> usize {
        match &self.backing {
            ClockApiBacking::Native(clock) => clock_ref(clock, "timer_count").timer_count(),
            ClockApiBacking::Handlers(handlers) => handlers.timer_count(),
        }
    }

    /// Returns whether an active timer named `name` exists.
    ///
    /// # Panics
    ///
    /// Panics if native backing is used and the clock is already mutably borrowed.
    #[must_use]
    pub fn timer_exists(&self, name: &str) -> bool {
        match &self.backing {
            ClockApiBacking::Native(clock) => {
                clock_ref(clock, "timer_exists").timer_exists(&Ustr::from(name))
            }
            ClockApiBacking::Handlers(handlers) => handlers.timer_exists(name),
        }
    }

    /// Returns the next trigger timestamp for the active timer named `name`.
    ///
    /// Returns `None` if no active timer with that name exists.
    ///
    /// # Panics
    ///
    /// Panics if native backing is used and the clock is already mutably borrowed.
    #[must_use]
    pub fn next_time_ns(&self, name: &str) -> Option<UnixNanos> {
        match &self.backing {
            ClockApiBacking::Native(clock) => clock_ref(clock, "next_time_ns").next_time_ns(name),
            ClockApiBacking::Handlers(handlers) => handlers.next_time_ns(name),
        }
    }

    /// Cancels the timer named `name`, if it exists.
    ///
    /// # Panics
    ///
    /// Panics if native backing is used and the clock is already borrowed.
    pub fn cancel_timer(&self, name: &str) {
        match &self.backing {
            ClockApiBacking::Native(clock) => clock_mut(clock, "cancel_timer")
                .unwrap_or_else(|e| panic!("{e}"))
                .cancel_timer(name),
            ClockApiBacking::Handlers(handlers) => handlers.cancel_timer(name),
        }
    }

    /// Cancels all timers.
    ///
    /// # Panics
    ///
    /// Panics if native backing is used and the clock is already borrowed.
    pub fn cancel_timers(&self) {
        match &self.backing {
            ClockApiBacking::Native(clock) => clock_mut(clock, "cancel_timers")
                .unwrap_or_else(|e| panic!("{e}"))
                .cancel_timers(),
            ClockApiBacking::Handlers(handlers) => handlers.cancel_timers(),
        }
    }
}

enum ClockApiBacking<'a> {
    Native(&'a RefCell<dyn Clock>),
    Handlers(Box<dyn Handlers + 'a>),
}

macro_rules! clock_handlers {
    ($($name:ident: $handler:ident($($param:ident: $ty:ty),*) $(-> $result:ty)?;)+) => {
        #[expect(clippy::too_many_arguments, reason = "timer scheduling mirrors Clock")]
        trait Handlers {
            $(fn $name(&self, $($param: $ty),*) $(-> $result)?;)+
        }

        struct ClockApiHandlers<$($handler),+> {
            $($name: $handler,)+
        }

        impl<$($handler),+> Handlers for ClockApiHandlers<$($handler),+>
        where
            $($handler: Fn($($ty),*) $(-> $result)?,)+
        {
            $(fn $name(&self, $($param: $ty),*) $(-> $result)? {
                (self.$name)($($param),*)
            })+
        }
    };
}

clock_handlers! {
    timestamp_ns: TimestampNs() -> UnixNanos;
    set_time_alert_ns: SetTimeAlertNs(
        name: &str,
        alert_time_ns: UnixNanos,
        callback: Option<TimeEventCallback>,
        allow_past: Option<bool>
    ) -> anyhow::Result<()>;
    set_timer_ns: SetTimerNs(
        name: &str,
        interval_ns: DurationNanos,
        start_time_ns: Option<UnixNanos>,
        stop_time_ns: Option<UnixNanos>,
        callback: Option<TimeEventCallback>,
        allow_past: Option<bool>,
        fire_immediately: Option<bool>
    ) -> anyhow::Result<()>;
    timer_names: TimerNames() -> Vec<String>;
    timer_count: TimerCount() -> usize;
    timer_exists: TimerExists(name: &str) -> bool;
    next_time_ns: NextTimeNs(name: &str) -> Option<UnixNanos>;
    cancel_timer: CancelTimer(name: &str);
    cancel_timers: CancelTimers();
}

impl Debug for ClockApiBacking<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Native(_) => f.write_str("Native"),
            Self::Handlers(_) => f.write_str("Handlers"),
        }
    }
}

fn clock_ref<'a>(clock: &'a RefCell<dyn Clock>, operation: &'static str) -> Ref<'a, dyn Clock> {
    clock.try_borrow().unwrap_or_else(|_| {
        panic!(
            "{}",
            ComponentAccessError::ReadConflict {
                resource: "clock",
                operation,
            }
        )
    })
}

fn clock_mut<'a>(
    clock: &'a RefCell<dyn Clock>,
    operation: &'static str,
) -> Result<RefMut<'a, dyn Clock>, ComponentAccessError> {
    clock
        .try_borrow_mut()
        .map_err(|_| ComponentAccessError::WriteConflict {
            resource: "clock",
            operation,
        })
}
