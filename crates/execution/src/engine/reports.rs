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

//! Reconciles execution reports against the state after each applied event.

use std::borrow::Cow;

use ahash::AHashSet;
use nautilus_common::{
    messages::ExecutionReport,
    msgbus::{self, MessagingSwitchboard},
};
use nautilus_core::{UUID4, UnixNanos};
use nautilus_model::{
    enums::OrderStatus,
    events::{OrderAccepted, OrderEventAny, OrderFilled, OrderUpdated},
    identifiers::{AccountId, ClientOrderId, InstrumentId, VenueOrderId},
    instruments::InstrumentAny,
    orders::{Order, OrderAny},
    reports::{ExecutionMassStatus, FillReport, OrderStatusReport},
    types::{Price, Quantity},
};

use super::{ExecutionEngine, PositionApplication, previous_fill};
use crate::reconciliation::{
    SnapshotFills, fill_precedes_snapshot_reconciled_position,
    generate_external_order_status_events, generate_reconciliation_order_events,
    generate_reconciliation_order_pre_fill_events, generate_reconciliation_order_snapshot_events,
    log_inferred_fills, needs_external_order_price_placeholder, preserve_order_amendment,
    reconcile_fill_report as reconcile_fill, reconcile_order_report,
};

/// Interprets venue reports and applies the resulting events synchronously.
#[derive(Debug)]
pub struct ReportReconciler<'a> {
    engine: &'a mut ExecutionEngine,
    snapshot: Option<&'a mut SnapshotFills>,
}

struct ReportOrder {
    order: Option<OrderAny>,
    instrument: Option<InstrumentAny>,
    client_order_id: Option<ClientOrderId>,
}

impl<'a> ReportReconciler<'a> {
    pub(super) fn without_snapshot(engine: &'a mut ExecutionEngine) -> Self {
        Self {
            engine,
            snapshot: None,
        }
    }

    /// Uses the live manager's snapshot for the duration of a dispatch.
    pub fn with_snapshot(engine: &'a mut ExecutionEngine, snapshot: &'a mut SnapshotFills) -> Self {
        Self {
            engine,
            snapshot: Some(snapshot),
        }
    }

    /// Returns whether the report carries a larger base quantity for the same venue order.
    ///
    /// A replacement can report only its own size, excluding earlier fills on the original order.
    #[must_use]
    pub fn is_quantity_increase(order: &OrderAny, report: &OrderStatusReport) -> bool {
        !order.is_quote_quantity()
            && order.venue_order_id() == Some(report.venue_order_id)
            && order.account_id() == Some(report.account_id)
            && order.instrument_id() == report.instrument_id
            && report.quantity > order.quantity()
    }

    /// Returns whether the engine applied and published the event, projecting historical fills onto the order alone.
    pub fn process(&mut self, event: &OrderEventAny) -> bool {
        let application = self.engine.position_application(event);
        self.apply(event, application)
    }

    fn apply(&mut self, event: &OrderEventAny, application: PositionApplication) -> bool {
        if let (Some(snapshot), OrderEventAny::Filled(fill)) = (self.snapshot.as_deref_mut(), event)
            && fill.reconciliation
            && !snapshot.is_empty()
            && let Some((id, application, previous_px)) =
                Self::snapshot_order(self.engine, snapshot, fill, application)
        {
            let applied = self
                .engine
                .handle_event_with_position_application(event, application);

            if applied {
                snapshot.apply(id, fill, previous_px);
            }

            return applied;
        }

        self.engine
            .handle_event_with_position_application(event, application)
    }

    fn snapshot_order(
        engine: &ExecutionEngine,
        snapshot: &SnapshotFills,
        fill: &OrderFilled,
        application: PositionApplication,
    ) -> Option<(ClientOrderId, PositionApplication, Option<Price>)> {
        let cache = engine.cache.borrow();
        let order = cache.order(&fill.client_order_id).or_else(|| {
            cache
                .client_order_id(&fill.venue_order_id)
                .and_then(|id| cache.order(id))
        })?;

        if order.account_id() != Some(fill.account_id)
            || order.instrument_id() != fill.instrument_id
            || order.order_side() != fill.order_side
        {
            return None;
        }

        let id = order.client_order_id();
        if let Some(previous) = previous_fill(&order, fill) {
            return snapshot.covers_restatement(&order, fill).then_some((
                id,
                application,
                Some(previous.last_px),
            ));
        }

        let (remaining, correction_id) =
            snapshot.remaining(&order, fill.venue_order_id, fill.ts_event)?;

        if fill.last_qty > remaining
            && !matches!(application, PositionApplication::SnapshotCovered { .. })
        {
            return None;
        }

        Some((id, PositionApplication::Correction(correction_id), None))
    }

    /// Reconciles a venue report, publishing raw inputs before applying the events they generate.
    pub fn reconcile(&mut self, report: &ExecutionReport) {
        if !matches!(report, ExecutionReport::MassStatus(_)) {
            self.engine.report_count += 1;
        }

        match report {
            ExecutionReport::Order(order_report) => {
                self.handle_order_status_report(order_report, false);
            }
            ExecutionReport::Fill(fill_report) => {
                self.handle_fill_report(fill_report, false);
            }
            ExecutionReport::OrderWithFills(order_report, fills) => {
                self.handle_order_with_fills(order_report, fills, false);
            }
            ExecutionReport::Position(position_report) => {
                self.engine.reconcile_position_report(position_report);
            }
            ExecutionReport::MassStatus(mass_status) => {
                self.reconcile_execution_mass_status(mass_status);
            }
        }
    }

    pub(super) fn handle_order_status_report(
        &mut self,
        report: &OrderStatusReport,
        is_snapshot: bool,
    ) {
        msgbus::publish_any(
            MessagingSwitchboard::reconciliation_raw_order_status_report_topic(),
            report,
        );

        let Ok(ReportOrder {
            order,
            instrument,
            client_order_id,
        }) = self.resolve_order_for_report(
            report.client_order_id,
            report.venue_order_id,
            report.account_id,
            report.instrument_id,
            is_snapshot,
        )
        else {
            return;
        };

        let report = order_report_with_cloid(report, client_order_id);
        let report = report.as_ref();
        if let Some(order) = order {
            self.reconcile_cached_order_status(&order, report, instrument.as_ref(), is_snapshot);
        } else if instrument.is_some()
            && report.filled_qty > Quantity::zero(report.filled_qty.precision)
            && self.engine.requires_authoritative_fills(report, None)
        {
            let _ = self.accept_external_order_from_status(report, false);
        } else {
            self.create_external_order(report, instrument.as_ref());
        }
    }

    fn resolve_order_for_report(
        &self,
        client_order_id: Option<ClientOrderId>,
        venue_order_id: VenueOrderId,
        account_id: AccountId,
        instrument_id: InstrumentId,
        is_snapshot: bool,
    ) -> Result<ReportOrder, ()> {
        let mut cache = self.engine.cache.borrow_mut();

        let client_order_id = if is_snapshot {
            client_order_id
        } else {
            cache.runtime_report_client_order_id(
                client_order_id,
                venue_order_id,
                account_id,
                instrument_id,
            )
        };

        let order = if is_snapshot {
            client_order_id
                .and_then(|id| cache.order_owned(&id))
                .or_else(|| {
                    cache
                        .client_order_id(&venue_order_id)
                        .and_then(|id| cache.order_owned(id))
                })
        } else {
            cache
                .order_for_runtime_report(
                    client_order_id,
                    venue_order_id,
                    account_id,
                    instrument_id,
                )
                .map_err(|e| {
                    log::warn!("Deferring runtime reconciliation for {venue_order_id}: {e}");
                })?
        };

        let instrument = cache.instrument(&instrument_id).cloned();
        Ok(ReportOrder {
            order,
            instrument,
            client_order_id,
        })
    }

    fn reconcile_cached_order_status(
        &mut self,
        order: &OrderAny,
        report: &OrderStatusReport,
        instrument: Option<&InstrumentAny>,
        is_snapshot: bool,
    ) {
        let requires_authoritative_fills = self
            .engine
            .requires_authoritative_fills(report, Some(order));
        let current_report = preserve_order_amendment(order, report, requires_authoritative_fills);
        let report = current_report.as_ref();

        let ts_now = self.engine.clock.borrow().timestamp_ns();

        if requires_authoritative_fills && report.filled_qty > order.filled_qty() {
            if order.status() == OrderStatus::Submitted || Self::is_quantity_increase(order, report)
            {
                self.apply_pre_fill_events(order, report, ts_now);
            }

            log::debug!(
                "Deferring order status for {}: awaiting authoritative fills",
                report.venue_order_id,
            );
            return;
        }

        let projected = if let Some(instrument) = instrument
            && let Some(fills) = self.snapshot.as_deref()
            && let Some(fill) = fills.infer(order, report, instrument, ts_now)
        {
            self.apply_pre_fill_events(order, report, ts_now);

            if !self.apply(
                &fill,
                PositionApplication::SnapshotCovered { replacement: None },
            ) {
                return;
            }

            let Some(projected) = self
                .engine
                .cache
                .borrow()
                .order_owned(&order.client_order_id())
            else {
                return;
            };

            Some(projected)
        } else {
            None
        };

        let order = projected.as_ref().unwrap_or(order);
        let events = if is_snapshot {
            generate_reconciliation_order_snapshot_events(order, report, instrument, ts_now)
        } else {
            generate_reconciliation_order_events(order, report, instrument, ts_now)
        };

        for event in &events {
            self.process(event);
        }

        if let [OrderEventAny::Filled(_)] = events.as_slice() {
            self.reconcile_pending_filled_quantity(order, report, ts_now);
        }
    }

    fn apply_pre_fill_events(
        &mut self,
        order: &OrderAny,
        report: &OrderStatusReport,
        ts_now: UnixNanos,
    ) {
        for event in generate_reconciliation_order_pre_fill_events(order, report, ts_now) {
            self.process(&event);
        }
    }

    fn reconcile_pending_filled_quantity(
        &mut self,
        order: &OrderAny,
        report: &OrderStatusReport,
        ts_now: UnixNanos,
    ) {
        if !matches!(
            order.status(),
            OrderStatus::PendingCancel | OrderStatus::PendingUpdate
        ) || report.order_status != OrderStatus::Filled
            || report.quantity != report.filled_qty
            || report.quantity >= order.quantity()
        {
            return;
        }

        let event = {
            let cache = self.engine.cache.borrow();

            let Some(order) = cache.order(&order.client_order_id()) else {
                return;
            };

            if order.is_closed() || order.filled_qty() != report.quantity {
                return;
            }

            reconcile_order_report(&order, report, None, ts_now)
        };

        if let Some(event) = event {
            self.process(&event);
        }
    }

    pub(super) fn handle_fill_report(&mut self, report: &FillReport, is_snapshot: bool) {
        msgbus::publish_any(
            MessagingSwitchboard::reconciliation_raw_fill_report_topic(),
            report,
        );

        if report.is_settlement {
            self.engine.reconcile_position_settlement(report);
            return;
        }

        if report.last_qty.is_zero() {
            log::warn!("Skipping zero-quantity fill report: {report}");
            return;
        }

        let Ok(ReportOrder {
            order,
            instrument,
            client_order_id,
        }) = self.resolve_order_for_report(
            report.client_order_id,
            report.venue_order_id,
            report.account_id,
            report.instrument_id,
            is_snapshot,
        )
        else {
            return;
        };

        let Some(instrument) = instrument else {
            log::debug!(
                "Cannot reconcile fill report for venue_order_id={}: instrument {} not found",
                report.venue_order_id,
                report.instrument_id
            );
            return;
        };

        let report = fill_report_with_cloid(report, client_order_id);
        let report = report.as_ref();

        let order = match order {
            Some(order) => order,
            None => {
                let Some(order) = self.engine.materialize_external_order_from_fill(report) else {
                    return;
                };

                self.accept_external_order(
                    order,
                    report.venue_order_id,
                    report.account_id,
                    report.ts_event,
                )
            }
        };

        let ts_now = self.engine.clock.borrow().timestamp_ns();
        let order = self
            .raised_order_for_reconciliation_overfill(&order, report, ts_now)
            .unwrap_or(order);

        if let Some(event) = reconcile_fill(
            &order,
            report,
            &instrument,
            ts_now,
            self.engine.config.allow_overfills,
        ) {
            let application = if fill_precedes_snapshot_reconciled_position(
                &self.engine.cache.borrow(),
                report,
            ) {
                PositionApplication::SnapshotCovered { replacement: None }
            } else {
                PositionApplication::Apply
            };

            self.apply(&event, application);
        }
    }

    pub(super) fn handle_order_with_fills(
        &mut self,
        report: &OrderStatusReport,
        fills: &[FillReport],
        is_snapshot: bool,
    ) {
        msgbus::publish_any(
            MessagingSwitchboard::reconciliation_raw_order_status_report_topic(),
            report,
        );

        let fill_report_topic = MessagingSwitchboard::reconciliation_raw_fill_report_topic();
        for fill in fills {
            msgbus::publish_any(fill_report_topic, fill);
        }

        let Ok(ReportOrder {
            order,
            instrument,
            client_order_id,
        }) = self.resolve_order_for_report(
            report.client_order_id,
            report.venue_order_id,
            report.account_id,
            report.instrument_id,
            is_snapshot,
        )
        else {
            return;
        };

        let report = order_report_with_cloid(report, client_order_id);
        let report = report.as_ref();
        if order.is_none()
            && needs_external_order_price_placeholder(report)
            && fills.iter().all(|fill| fill.last_qty.is_zero())
        {
            self.create_external_order(report, instrument.as_ref());
            return;
        }

        let Some(instrument) = instrument else {
            log::debug!(
                "Cannot reconcile bundled report for venue_order_id={}: instrument {} not found",
                report.venue_order_id,
                report.instrument_id,
            );

            if fills.is_empty()
                && let Some(order) = order
            {
                self.reconcile_cached_order_status(&order, report, None, is_snapshot);
            }

            return;
        };

        let requires_authoritative_fills = self
            .engine
            .requires_authoritative_fills(report, order.as_ref());
        let current_report = match order.as_ref() {
            Some(order) => preserve_order_amendment(order, report, requires_authoritative_fills),
            None => Cow::Borrowed(report),
        };

        let report = current_report.as_ref();

        // Bootstrap the external order with only OrderAccepted; defer fill events to
        // the per-fill loop so real fill metadata is preserved.
        let mut order = match order {
            Some(order) => {
                let ts_now = self.engine.clock.borrow().timestamp_ns();
                self.apply_pre_fill_events(&order, report, ts_now);
                self.engine
                    .cache
                    .borrow()
                    .order_owned(&order.client_order_id())
                    .unwrap_or(order)
            }
            None => {
                let Some(order) = self.accept_external_order_from_status(report, !fills.is_empty())
                else {
                    return;
                };

                order
            }
        };

        let client_order_id = order.client_order_id();
        for fill in fills {
            let fill = bundled_fill_report(fill, &order, is_snapshot);
            let ts_now = self.engine.clock.borrow().timestamp_ns();

            if let Some(event) = reconcile_fill(
                &order,
                fill.as_ref(),
                &instrument,
                ts_now,
                self.engine.config.allow_overfills,
            ) {
                self.process(&event);
            }

            order = self
                .engine
                .cache
                .borrow()
                .order_owned(&client_order_id)
                .unwrap_or(order);
        }

        self.reconcile_cached_order_status(&order, report, Some(&instrument), is_snapshot);
    }

    pub(super) fn reconcile_execution_mass_status(&mut self, mass_status: &ExecutionMassStatus) {
        self.engine.report_count += 1;

        log::info!(
            "Reconciling mass status for client={}, account={}, venue={}",
            mass_status.client_id,
            mass_status.account_id,
            mass_status.venue
        );

        let order_reports = mass_status.order_reports();
        let fill_reports = mass_status.fill_reports();
        let mut paired_venue_ids = AHashSet::new();

        for order_report in order_reports.values() {
            if self.is_order_snapshot_stale(order_report, mass_status.ts_init) {
                msgbus::publish_any(
                    MessagingSwitchboard::reconciliation_raw_order_status_report_topic(),
                    order_report,
                );

                log::debug!(
                    "Skipping snapshot for {} after concurrent fill activity",
                    order_report.venue_order_id,
                );
                continue;
            }

            if let Some(fills) = fill_reports.get(&order_report.venue_order_id)
                && !fills.is_empty()
            {
                self.handle_order_with_fills(order_report, fills, true);
                paired_venue_ids.insert(order_report.venue_order_id);
            } else {
                self.handle_order_status_report(order_report, true);
            }
        }

        for fill_reports in fill_reports.values() {
            for fill_report in fill_reports {
                if paired_venue_ids.contains(&fill_report.venue_order_id) {
                    continue;
                }

                self.handle_fill_report(fill_report, true);
            }
        }

        self.engine.reconcile_mass_status_settlements(mass_status);

        let position_reports = mass_status.position_reports();
        for reports in position_reports.values() {
            for position_report in reports {
                self.engine.reconcile_position_report(position_report);
            }
        }

        log::info!(
            "Mass status reconciliation complete: {} orders, {} fills, {} positions",
            order_reports.len(),
            fill_reports.values().map(Vec::len).sum::<usize>(),
            position_reports.values().map(Vec::len).sum::<usize>()
        );
    }

    fn is_order_snapshot_stale(&self, report: &OrderStatusReport, ts_snapshot: UnixNanos) -> bool {
        let cache = self.engine.cache.borrow();
        let order = report
            .client_order_id
            .and_then(|id| cache.order(&id))
            .or_else(|| {
                cache
                    .client_order_id(&report.venue_order_id)
                    .and_then(|id| cache.order(id))
            });

        order.is_some_and(|order| {
            order.events_ref().iter().any(|event| match event {
                OrderEventAny::Filled(fill) => fill.ts_init >= ts_snapshot,
                OrderEventAny::FillVoided(void) => void.ts_init >= ts_snapshot,
                _ => false,
            })
        })
    }

    fn raised_order_for_reconciliation_overfill(
        &mut self,
        order: &OrderAny,
        report: &FillReport,
        ts_now: UnixNanos,
    ) -> Option<OrderAny> {
        if order.is_fill_report_order()
            || self.engine.config.allow_overfills
            || order.status() == OrderStatus::Filled
            || order.trade_ids().iter().any(|id| **id == report.trade_id)
        {
            return None;
        }

        let raised_qty = order.filled_qty().checked_add(report.last_qty)?;
        if raised_qty <= order.quantity()
            || !self
                .engine
                .client_allows_reconciliation_overfill(order, report)
        {
            return None;
        }

        let updated = OrderUpdated::new(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            raised_qty,
            UUID4::new(),
            report.ts_event,
            ts_now,
            true,
            order.venue_order_id(),
            order.account_id(),
            None,
            None,
            None,
            order.is_quote_quantity(),
        );

        self.process(&OrderEventAny::Updated(updated));
        self.engine
            .cache
            .borrow()
            .order_owned(&order.client_order_id())
    }

    fn accept_external_order_from_status(
        &mut self,
        report: &OrderStatusReport,
        has_fills: bool,
    ) -> Option<OrderAny> {
        let order = self
            .engine
            .materialize_external_order_from_status(report, has_fills)?;
        let order = self.accept_external_order(
            order,
            report.venue_order_id,
            report.account_id,
            report.ts_accepted,
        );
        Some(order)
    }

    fn accept_external_order(
        &mut self,
        order: OrderAny,
        venue_order_id: VenueOrderId,
        account_id: AccountId,
        ts_event: UnixNanos,
    ) -> OrderAny {
        let ts_now = self.engine.clock.borrow().timestamp_ns();

        let accepted = OrderAccepted::new(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            venue_order_id,
            account_id,
            UUID4::new(),
            ts_event,
            ts_now,
            true,
        );

        self.process(&OrderEventAny::Accepted(accepted));
        self.engine
            .cache
            .borrow()
            .order_owned(&order.client_order_id())
            .unwrap_or(order)
    }

    fn create_external_order(
        &mut self,
        report: &OrderStatusReport,
        instrument: Option<&InstrumentAny>,
    ) {
        let Some(instrument) = instrument else {
            log::warn!(
                "Cannot create external order for venue_order_id={}: instrument {} not found",
                report.venue_order_id,
                report.instrument_id
            );
            return;
        };

        let Some(order) = self
            .engine
            .materialize_external_order_from_status(report, false)
        else {
            return;
        };

        let ts_now = self.engine.clock.borrow().timestamp_ns();
        let events = generate_external_order_status_events(
            &order,
            report,
            &report.account_id,
            instrument,
            ts_now,
        );
        log_inferred_fills(&events);

        for event in &events {
            self.process(event);
        }
    }
}

fn order_report_with_cloid(
    report: &OrderStatusReport,
    client_order_id: Option<ClientOrderId>,
) -> Cow<'_, OrderStatusReport> {
    if report.client_order_id == client_order_id {
        Cow::Borrowed(report)
    } else {
        Cow::Owned(OrderStatusReport {
            client_order_id,
            ..report.clone()
        })
    }
}

fn fill_report_with_cloid(
    report: &FillReport,
    client_order_id: Option<ClientOrderId>,
) -> Cow<'_, FillReport> {
    if report.client_order_id == client_order_id {
        Cow::Borrowed(report)
    } else {
        Cow::Owned(FillReport {
            client_order_id,
            ..report.clone()
        })
    }
}

fn bundled_fill_report<'a>(
    fill: &'a FillReport,
    order: &OrderAny,
    is_snapshot: bool,
) -> Cow<'a, FillReport> {
    if !is_snapshot
        && order.is_fill_report_order()
        && order.venue_order_id() == Some(fill.venue_order_id)
        && fill
            .client_order_id
            .is_some_and(|id| id.as_str() == fill.venue_order_id.as_str())
    {
        fill_report_with_cloid(fill, None)
    } else {
        Cow::Borrowed(fill)
    }
}
