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

//! Tracking for fills already reflected in a position snapshot.

use ahash::AHashMap;
use nautilus_core::{UUID4, UnixNanos};
use nautilus_model::{
    enums::OrderStatus,
    events::{OrderEventAny, OrderFilled},
    identifiers::{ClientOrderId, VenueOrderId},
    instruments::InstrumentAny,
    orders::{Order, OrderAny},
    reports::OrderStatusReport,
    types::{Price, Quantity},
};
use rust_decimal::Decimal;

use super::orders::{
    create_incremental_inferred_fill, create_inferred_fill_for_qty, prepare_reconciliation_order,
    valid_fill_price,
};

/// Tracks fills included in a position snapshot but missing from the corresponding orders.
#[derive(Clone, Debug, Default)]
pub struct SnapshotFills {
    orders: AHashMap<ClientOrderId, SnapshotFill>,
}

impl SnapshotFills {
    /// Records the reported quantity missing from the order.
    ///
    /// The caller must first verify that the position snapshot includes this quantity.
    pub fn record(
        &mut self,
        order: &OrderAny,
        report: &OrderStatusReport,
        correction_id: UUID4,
        allow_overfills: bool,
    ) {
        if !SnapshotFill::matches_order(order, report) {
            return;
        }

        let (booked, avg_px) = order.fill_totals_through(report.ts_last);
        if booked >= report.filled_qty {
            return;
        }

        let mut fill = SnapshotFill {
            init_id: order.init_id(),
            correction_id,
            event_count: order.events_ref().len(),
            allow_overfills,
            venue_order_id: report.venue_order_id,
            qty: report.filled_qty,
            avg_px: report.avg_px,
            ts_last: report.ts_last,
        };

        fill.subtract(booked, avg_px);
        self.orders.insert(order.client_order_id(), fill);
    }

    /// Infers the confirmed quantity already included in the position snapshot.
    #[must_use]
    pub fn infer(
        &self,
        order: &OrderAny,
        report: &OrderStatusReport,
        instrument: &InstrumentAny,
        ts_now: UnixNanos,
    ) -> Option<OrderEventAny> {
        let snapshot = self.get(order, report.venue_order_id)?;

        if !SnapshotFill::matches_order(order, report)
            || report.filled_qty <= order.filled_qty()
            || !matches!(
                report.order_status,
                OrderStatus::Canceled
                    | OrderStatus::Expired
                    | OrderStatus::PartiallyFilled
                    | OrderStatus::Filled
            )
        {
            return None;
        }

        let missing = report.filled_qty - order.filled_qty();
        let split = missing > snapshot.qty;
        if !snapshot.allows_inferred_report(order, report, missing, split) {
            return None;
        }

        if split && snapshot.would_close_order(order, report, ts_now) {
            log::warn!(
                target: "nautilus_execution::reconciliation::orders",
                "Splitting the fill for {} would close the order before the remaining {} \
                 can apply. Reconciling the full quantity, check the position",
                order.client_order_id(),
                missing - snapshot.qty,
            );
            return None;
        }

        let mut covered = report.clone();
        covered.ts_last = snapshot.ts_last;

        if split || report.avg_px.is_none() {
            let qty = missing.min(snapshot.qty);
            covered.filled_qty = order.filled_qty() + qty;
            covered.avg_px = snapshot
                .avg_px
                .filter(|px| valid_fill_price(*px, instrument))
                .or_else(|| report.avg_px.filter(|px| valid_fill_price(*px, instrument)));
            return create_inferred_fill_for_qty(
                order,
                &covered,
                &report.account_id,
                instrument,
                qty,
                ts_now,
                None,
            );
        }

        create_incremental_inferred_fill(
            order,
            &covered,
            &report.account_id,
            instrument,
            ts_now,
            None,
        )
    }

    fn get(&self, order: &OrderAny, venue_order_id: VenueOrderId) -> Option<SnapshotFill> {
        self.orders
            .get(&order.client_order_id())
            .filter(|snapshot| {
                snapshot.init_id == order.init_id() && snapshot.venue_order_id == venue_order_id
            })
            .copied()
    }

    pub(crate) fn covers_restatement(&self, order: &OrderAny, fill: &OrderFilled) -> bool {
        let Some(snapshot) = self.get(order, fill.venue_order_id) else {
            return false;
        };

        // Only the original execution can consume part of the recorded quantity
        for (index, event) in order.events_ref().iter().enumerate() {
            if let OrderEventAny::Filled(original) = event
                && original.trade_id == fill.trade_id
            {
                return index >= snapshot.event_count
                    && original.ts_event <= snapshot.ts_last
                    && original.position_id.is_none();
            }
        }

        false
    }

    /// Returns whether all recorded fills have been accounted for.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.orders.is_empty()
    }

    /// Returns the missing quantity and the event ID of the position correction that includes it.
    #[must_use]
    pub fn remaining(
        &self,
        order: &OrderAny,
        venue_order_id: VenueOrderId,
        ts_event: UnixNanos,
    ) -> Option<(Quantity, UUID4)> {
        self.get(order, venue_order_id)
            .filter(|snapshot| ts_event <= snapshot.ts_last)
            .map(|snapshot| (snapshot.qty, snapshot.correction_id))
    }

    pub(crate) fn apply(
        &mut self,
        id: ClientOrderId,
        fill: &OrderFilled,
        previous_px: Option<Price>,
    ) {
        let orders = &mut self.orders;
        if let Some(snapshot) = orders.get_mut(&id) {
            if let Some(previous_px) = previous_px {
                snapshot.avg_px = snapshot.avg_px.and_then(|avg| {
                    let delta = previous_px
                        .as_decimal()
                        .checked_sub(fill.last_px.as_decimal())?;
                    let adjustment = delta
                        .checked_mul(fill.last_qty.as_decimal())?
                        .checked_div(snapshot.qty.as_decimal())?;
                    avg.checked_add(adjustment)
                });
            } else if fill.last_qty >= snapshot.qty {
                orders.remove(&id);
            } else {
                snapshot.subtract(fill.last_qty, Some(fill.last_px.as_decimal()));
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct SnapshotFill {
    init_id: UUID4,
    correction_id: UUID4,
    event_count: usize,
    allow_overfills: bool,
    venue_order_id: VenueOrderId,
    qty: Quantity,
    avg_px: Option<Decimal>,
    ts_last: UnixNanos,
}

impl SnapshotFill {
    // Only executions already reflected in the snapshot reduce the missing quantity
    fn subtract(&mut self, qty: Quantity, avg_px: Option<Decimal>) {
        if qty.is_zero() {
            return;
        }

        let remaining = self.qty - qty;
        self.avg_px = self.avg_px.and_then(|px| {
            let total = px.checked_mul(self.qty.as_decimal())?;
            let booked = avg_px?.checked_mul(qty.as_decimal())?;
            total
                .checked_sub(booked)?
                .checked_div(remaining.as_decimal())
        });

        self.qty = remaining;
    }

    fn allows_inferred_report(
        &self,
        order: &OrderAny,
        report: &OrderStatusReport,
        missing: Quantity,
        split: bool,
    ) -> bool {
        if !self.allow_overfills
            && (report.filled_qty > report.quantity
                || (order.is_closed() && order.calculate_overfill(missing).is_positive()))
        {
            return false;
        }

        // A partial inference on a closed order prevents polling from recovering later trades
        !(order.is_closed()
            && matches!(
                report.order_status,
                OrderStatus::PartiallyFilled | OrderStatus::Filled
            )
            && (split || report.filled_qty < order.quantity()))
    }

    fn would_close_order(
        &self,
        order: &OrderAny,
        report: &OrderStatusReport,
        ts_now: UnixNanos,
    ) -> bool {
        let leaves = if report.quantity == order.quantity() {
            order.leaves_qty()
        } else {
            prepare_reconciliation_order(order, report, ts_now)
                .0
                .leaves_qty()
        };

        self.qty >= leaves
    }

    fn matches_order(order: &OrderAny, report: &OrderStatusReport) -> bool {
        !order.is_fill_report_order()
            && report.venue_position_id.is_none()
            && report.client_order_id.is_none_or(|id| {
                id == order.client_order_id() || id.as_str() == report.venue_order_id.as_str()
            })
            && match order.venue_order_id() {
                Some(id) => id == report.venue_order_id,
                None => order.status() == OrderStatus::Submitted,
            }
            && order.account_id() == Some(report.account_id)
            && order.instrument_id() == report.instrument_id
            && report
                .order_side
                .is_none_or(|side| side == order.order_side())
    }
}
