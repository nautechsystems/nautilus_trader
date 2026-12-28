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

//! Runtime execution reports held until their instrument reaches the cache.
//!
//! An adapter can publish an instrument and then report a fill of it in the same poll, and the
//! live runner hands execution events to the engine before data events. The engine holds such a
//! report for a bounded time and reconciles it when the instrument is published.

use std::{cell::RefCell, collections::VecDeque, rc::Rc};

use ahash::AHashMap;
use nautilus_common::{
    messages::ExecutionReport,
    msgbus::{self, TypedHandler, switchboard},
    timer::{TimeEvent, TimeEventCallback},
};
use nautilus_core::{DurationNanos, UnixNanos, WeakCell, datetime::NANOSECONDS_IN_SECOND};
use nautilus_model::{
    identifiers::InstrumentId,
    instruments::{Instrument, InstrumentAny},
    reports::OrderStatusReport,
};

use super::ExecutionEngine;

/// How long a runtime execution report waits for its instrument before it is dropped.
pub const REPORT_HOLD_TIMEOUT: DurationNanos = DurationNanos::new(5 * NANOSECONDS_IN_SECOND);

/// The most execution reports held at once; beyond it the oldest is dropped.
pub const REPORT_HOLD_CAPACITY: usize = 1_000;

const TIMER_HELD_REPORTS: &str = "ExecEngine_HELD_REPORTS";

/// Execution reports waiting for their instruments, oldest first.
pub(super) struct ReportHold {
    engine: WeakCell<ExecutionEngine>,
    reports: VecDeque<HeldReport>,
    handlers: AHashMap<InstrumentId, TypedHandler<InstrumentAny>>,
}

struct HeldReport {
    instrument_id: InstrumentId,
    report: ExecutionReport,
    expires: UnixNanos,
}

impl ExecutionEngine {
    /// Holds runtime execution reports whose instrument is not cached, for up to
    /// [`REPORT_HOLD_TIMEOUT`], and reconciles them in arrival order when the instrument is
    /// published.
    ///
    /// Live nodes enable this; without it such reports are dropped as before. A fill report is
    /// held, as is an order status report, alone or with fills, unless its order is cached and
    /// it carries no fills. At the bound, a report whose instrument was cached without being
    /// published, as from a request response, is reconciled; the others are dropped.
    pub fn hold_reports_without_instrument(engine: &Rc<RefCell<Self>>) {
        let weak = WeakCell::from(Rc::downgrade(engine));
        engine.borrow_mut().report_hold = Some(ReportHold {
            engine: weak,
            reports: VecDeque::new(),
            handlers: AHashMap::new(),
        });
    }

    // Returns whether `report` was held for its instrument
    pub(super) fn hold_report(&mut self, report: &ExecutionReport) -> bool {
        if self.report_hold.is_none() {
            return false;
        }
        let Some(instrument_id) = self.report_awaiting_instrument(report) else {
            return false;
        };

        if self.cache.borrow().instrument(&instrument_id).is_some() {
            // Reports held for the instrument go first
            self.release_held_reports(instrument_id);
            return false;
        }

        let expires = self.clock.borrow().timestamp_ns() + REPORT_HOLD_TIMEOUT;
        let Some(hold) = self.report_hold.as_mut() else {
            return false;
        };
        let was_empty = hold.reports.is_empty();

        if hold.reports.len() >= REPORT_HOLD_CAPACITY
            && let Some(dropped) = hold.reports.pop_front()
        {
            log::warn!(
                "Dropping {} held for instrument {}: more than {REPORT_HOLD_CAPACITY} reports held",
                describe_report(&dropped.report),
                dropped.instrument_id
            );
            hold.unsubscribe_if_idle(dropped.instrument_id);
        }

        if !hold.handlers.contains_key(&instrument_id) {
            let weak = hold.engine.clone();
            let handler = TypedHandler::from(move |instrument: &InstrumentAny| {
                if let Some(rc) = weak.upgrade() {
                    rc.borrow_mut().release_held_reports(instrument.id());
                }
            });
            msgbus::subscribe_instruments(
                switchboard::get_instrument_topic(instrument_id)
                    .as_str()
                    .into(),
                handler.clone(),
                None,
            );
            hold.handlers.insert(instrument_id, handler);
        }

        log::debug!(
            "Holding {} until instrument {instrument_id} is cached",
            describe_report(report)
        );
        hold.reports.push_back(HeldReport {
            instrument_id,
            report: report.clone(),
            expires,
        });

        if was_empty {
            self.arm_held_reports_alert(expires);
        }
        true
    }

    // Returns the instrument a report the engine would drop for its missing instrument names
    fn report_awaiting_instrument(&self, report: &ExecutionReport) -> Option<InstrumentId> {
        let (instrument_id, awaits) = match report {
            ExecutionReport::Fill(fill) => (fill.instrument_id, true),
            ExecutionReport::Order(order_report) => (
                order_report.instrument_id,
                !self.order_report_order_cached(order_report),
            ),
            ExecutionReport::OrderWithFills(order_report, fills) => (
                order_report.instrument_id,
                !fills.is_empty() || !self.order_report_order_cached(order_report),
            ),
            ExecutionReport::Position(_) | ExecutionReport::MassStatus(_) => return None,
        };
        // A report that needs no instrument, such as one of a cached order, applies at once
        if !awaits {
            return None;
        }
        let held = self.report_hold.as_ref().is_some_and(|hold| {
            hold.reports
                .iter()
                .any(|held| held.instrument_id == instrument_id)
        });

        (held || self.cache.borrow().instrument(&instrument_id).is_none()).then_some(instrument_id)
    }

    fn order_report_order_cached(&self, report: &OrderStatusReport) -> bool {
        let cache = self.cache.borrow();
        report
            .client_order_id
            .is_some_and(|id| cache.order_exists(&id))
            || cache.client_order_id(&report.venue_order_id).is_some()
    }

    // Reconciles the reports held for `instrument_id`, in the order they arrived
    fn release_held_reports(&mut self, instrument_id: InstrumentId) {
        let Some(hold) = self.report_hold.as_mut() else {
            return;
        };

        if !hold.handlers.contains_key(&instrument_id) {
            return;
        }

        let (released, kept): (VecDeque<_>, VecDeque<_>) = std::mem::take(&mut hold.reports)
            .into_iter()
            .partition(|held| held.instrument_id == instrument_id);
        hold.reports = kept;
        hold.unsubscribe_if_idle(instrument_id);
        if hold.reports.is_empty() {
            self.clock.borrow_mut().cancel_timer(TIMER_HELD_REPORTS);
        }

        for held in released {
            log::debug!(
                "Reconciling {} now that instrument {instrument_id} is cached",
                describe_report(&held.report)
            );
            super::ReportReconciler::without_snapshot(self).reconcile_ready(&held.report);
        }
    }

    // Ends the hold of the reports whose bound has passed: reconciles them when their instrument
    // was cached without being published, as from a request response, and drops them otherwise
    fn expire_held_reports(&mut self) {
        let now = self.clock.borrow().timestamp_ns();

        loop {
            let Some(hold) = self.report_hold.as_mut() else {
                return;
            };
            let Some(instrument_id) = hold
                .reports
                .front()
                .filter(|held| held.expires <= now)
                .map(|held| held.instrument_id)
            else {
                break;
            };

            if self.cache.borrow().instrument(&instrument_id).is_some() {
                self.release_held_reports(instrument_id);
                continue;
            }

            let Some(hold) = self.report_hold.as_mut() else {
                return;
            };
            let Some(held) = hold.reports.pop_front() else {
                break;
            };
            log::warn!(
                "Dropping {}: instrument {} not cached within {}s",
                describe_report(&held.report),
                held.instrument_id,
                REPORT_HOLD_TIMEOUT.as_u64() / NANOSECONDS_IN_SECOND
            );
            hold.unsubscribe_if_idle(held.instrument_id);
        }

        if let Some(next) = self
            .report_hold
            .as_ref()
            .and_then(|hold| hold.reports.front())
            .map(|held| held.expires)
        {
            self.arm_held_reports_alert(next);
        }
    }

    // Drops every held report, unsubscribes from their instruments, and cancels the bound's
    // alert, so nothing held applies after the engine stops or to a reset cache
    pub(super) fn clear_held_reports(&mut self, warn: bool) {
        let Some(hold) = self.report_hold.as_mut() else {
            return;
        };
        let count = hold.reports.len();
        hold.reports.clear();
        for (instrument_id, handler) in hold.handlers.drain() {
            msgbus::unsubscribe_instruments(
                switchboard::get_instrument_topic(instrument_id)
                    .as_str()
                    .into(),
                &handler,
            );
        }

        if count == 0 {
            return;
        }

        self.clock.borrow_mut().cancel_timer(TIMER_HELD_REPORTS);

        if warn {
            log::warn!("Dropping {count} execution reports held for their instruments");
        }
    }

    fn arm_held_reports_alert(&self, at: UnixNanos) {
        let Some(weak) = self.report_hold.as_ref().map(|hold| hold.engine.clone()) else {
            return;
        };
        let callback: Rc<dyn Fn(TimeEvent)> = Rc::new(move |_event| {
            if let Some(rc) = weak.upgrade() {
                rc.borrow_mut().expire_held_reports();
            }
        });

        if let Err(e) = self.clock.borrow_mut().set_time_alert_ns(
            TIMER_HELD_REPORTS,
            at,
            Some(TimeEventCallback::from(callback)),
            Some(true),
        ) {
            log::error!("Cannot set the held execution reports alert: {e}");
        }
    }
}

impl ReportHold {
    fn unsubscribe_if_idle(&mut self, instrument_id: InstrumentId) {
        if self
            .reports
            .iter()
            .any(|held| held.instrument_id == instrument_id)
        {
            return;
        }

        if let Some(handler) = self.handlers.remove(&instrument_id) {
            msgbus::unsubscribe_instruments(
                switchboard::get_instrument_topic(instrument_id)
                    .as_str()
                    .into(),
                &handler,
            );
        }
    }
}

fn describe_report(report: &ExecutionReport) -> String {
    match report {
        ExecutionReport::Fill(fill) => format!("fill report {fill}"),
        ExecutionReport::Order(order_report) => format!("order status report {order_report}"),
        ExecutionReport::OrderWithFills(order_report, fills) => format!(
            "order status report {order_report} with {} fill reports",
            fills.len()
        ),
        ExecutionReport::Position(position) => format!("position status report {position}"),
        ExecutionReport::MassStatus(_) => "mass status".to_string(),
    }
}
