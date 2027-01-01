// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  You may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
// -------------------------------------------------------------------------------------------------

//! Order status frames.

use super::*;

/// What a status frame means for its order, read with the context before the frame.
struct StatusRead {
    meaning: Option<OrderMeaning>,
    /// The status equals the last one in kind, `why_held`, and filled quantity, and the check
    /// that read it did not fail, so it is only logged.
    repeated: bool,
    /// The status equals the last one, but the check that read it failed, so it is read again.
    retry: bool,
    /// The last status held the order `Inactive` for a short-sale locate.
    locate_before: bool,
    /// The request open for the order before the frame.
    request: Option<OrderRequest>,
}

impl ExecutionSession {
    pub(in crate::execution) async fn handle_order_status(
        &self,
        status: &IBOrderStatus,
        ts_init: UnixNanos,
    ) -> anyhow::Result<()> {
        let sibling = {
            let mut state = self.orders.lock()?;
            if state.pending_creation_raw_id_ambiguous(
                status.client_id,
                status.order_id,
                status.perm_id,
            ) {
                return Ok(());
            }
            let sibling = state.observe_incarnation_status(status);
            state.archive_finished_groups();
            sibling
        };

        if let Some((parent, data)) = sibling {
            let mut normalized = status.clone();
            normalized.status = data.order_state.status.clone();
            normalized.filled = data.order.filled_quantity;
            let status = &normalized;
            let report = parse_order_status_to_unidentified_report(
                status,
                Some(&data.order),
                parent.instrument_id,
                self.account_id,
                &self.instrument_provider,
                ts_init,
            )?;
            self.report_duplicate_order(report, status.perm_id)?;
            self.orders.lock()?.archive_finished_groups();
            return Ok(());
        }

        let correlation =
            self.orders
                .lock()?
                .correlate(status.client_id, status.order_id, status.perm_id, "")?;
        let mut normalized = status.clone();

        let order = match correlation {
            OrderCorrelation::Tracked { order_id, context } => {
                if is_working(Some(&status.status))
                    && self.reopen_unconfirmed_cancel(
                        order_id,
                        context.client_order_id,
                        status.perm_id,
                        ts_init,
                    )?
                {
                    self.spawn_cancel_again(order_id, None);
                }
                let mut state = self.orders.lock()?;

                let Some(active) = state.active_orders.get(&order_id) else {
                    return Ok(());
                };

                anyhow::ensure!(
                    active.client_order_id == context.client_order_id,
                    "IB status refers to an order ID reused by another order"
                );

                if !state.accept_pending_creation_evidence(
                    order_id,
                    &context,
                    status.client_id,
                    status.order_id,
                    status.perm_id,
                    Report::Status(status.status.clone()),
                ) {
                    return Ok(());
                }
                normalized.order_id = order_id;
                // The context of an order with a second permanent ID is a snapshot, and a refusal
                // the status carries compares with the modifies sent until now
                let Some(order) = state.active_orders.get(&order_id) else {
                    return Ok(());
                };
                order.clone()
            }
            OrderCorrelation::Duplicate { context, .. } => {
                log::warn!(
                    "IB sibling permanent ID {} for {} awaits authoritative order details",
                    status.perm_id,
                    context.client_order_id
                );
                return Ok(());
            }
            OrderCorrelation::Untracked { .. } => return Ok(()),
        };

        let status = &normalized;
        {
            let mut state = self.orders.lock()?;
            if let Some(active) = state.active_orders.get_mut(&status.order_id)
                && let Some(pending) = &mut active.terminal_pending
            {
                if active.perm_id == 0 && status.perm_id > 0 {
                    active.perm_id = status.perm_id;
                }
                active.fill_seen |= status.filled > 0.0;

                if status.status == OrderStatusKind::Filled
                    && let Some(filled) = Decimal::from_f64_retain(status.filled)
                    && let Some(instrument) = self.instrument_provider.find(&active.instrument_id)
                {
                    let filled = filled.round_dp(u32::from(instrument.size_precision()));
                    if filled >= pending.reported_filled {
                        pending.reported_filled = filled;
                        active.last_status = Some(status.clone());
                    }
                }
                self.publish_terminal_locked(&mut state, status.order_id, false)?;
                return Ok(());
            }
        }
        let client_order_id = order.client_order_id;
        let instrument_id = order.instrument_id;

        if self.keep_unconfirmed_cancel(&mut *self.orders.lock()?, status.order_id, status, ts_init)
        {
            return Ok(());
        }

        self.update_order_avg_price(
            status.order_id,
            &instrument_id,
            status.average_fill_price.unwrap_or(0.0),
            status.filled,
        )?;

        let ib_order_status = IbOrderStatus::try_from(&status.status).ok();

        let locate_held =
            ib_order_status == Some(IbOrderStatus::Inactive) && status.why_held == "locate";
        let read = self.read_status(status)?;

        if locate_held {
            log::warn!("Order {client_order_id} held for short-sell locate, order remains active");
            return Ok(());
        }

        let venue_order_id = parse::ib_venue_order_id(status.order_id, status.perm_id);
        let is_terminal = ib_order_status.is_some_and(IbOrderStatus::is_terminal);
        let acknowledgement = ib_order_status.and_then(IbOrderStatus::acknowledgement_status);

        if acknowledgement == Some(OrderStatus::Filled) {
            self.emit_order_accepted_if_needed(status.order_id, venue_order_id, ts_init)?;
        }

        if status.perm_id != 0 {
            let mut state = self.orders.lock()?;
            if let Some(order) = state.active_orders.get_mut(&status.order_id)
                && order.perm_id == 0
            {
                order.perm_id = status.perm_id;
            }
        }

        // TWS shows no order working while it holds it untransmitted, so a working status of a held
        // order the adapter is cancelling in order to reject it shows someone transmitted it first
        if acknowledgement == Some(OrderStatus::Accepted) {
            let transmitted_first = {
                let state = self.orders.lock()?;
                state.list_cancel_reasons.contains_key(&status.order_id)
                    && state
                        .active_orders
                        .get(&status.order_id)
                        .is_some_and(|order| order.api_pending_seen)
            };

            if transmitted_first {
                self.emit_order_accepted_if_needed(status.order_id, venue_order_id, ts_init)?;
            }
        }

        if let Some(read) = &read
            && self.handle_unsettled_status(&order, status, read)
        {
            return Ok(());
        }

        let status_str = status.status.as_str();

        match ib_order_status {
            _ if acknowledgement == Some(OrderStatus::Accepted) => {
                if self.emit_order_accepted_if_needed(status.order_id, venue_order_id, ts_init)? {
                    log::debug!("Order {client_order_id} accepted (IB status: {status_str})");
                } else {
                    log::debug!(
                        "Order {client_order_id} already accepted (IB status: {status_str})"
                    );
                }
            }
            Some(IbOrderStatus::Inactive) => {
                let reason = if status.why_held.is_empty() {
                    INACTIVE_REASON
                } else {
                    status.why_held.as_str()
                };

                // IB can report a working order as Inactive after it refuses a modify, even
                // after a partial fill, so a pending modify is rejected and the order kept
                if order.acknowledged
                    && self.emit_modify_rejected_if_pending(
                        &order,
                        status.order_id,
                        reason,
                        ts_init,
                    )?
                {
                    return Ok(());
                }

                if status.filled > 0.0 {
                    let mut state = self.orders.lock()?;
                    if !state
                        .active_orders
                        .get(&status.order_id)
                        .is_some_and(|active| {
                            active.client_order_id == client_order_id
                                && (active.perm_id == 0
                                    || order.perm_id == 0
                                    || active.perm_id == order.perm_id)
                        })
                    {
                        return Ok(());
                    }
                    self.emit_tracked_order_canceled(
                        &mut state,
                        status.order_id,
                        status.perm_id,
                        ts_init,
                    )?;
                    drop(state);
                    log::warn!(
                        "Order {client_order_id} canceled after partial fill when IB reported Inactive: {reason}",
                    );
                    return Ok(());
                } else if order.acknowledged {
                    log::warn!(
                        "IB reported accepted order {client_order_id} as Inactive, left working (venue state uncertain): {reason}",
                    );
                    return Ok(());
                } else if status.why_held.is_empty() {
                    if let Some(order) = self.orders.lock()?.active_orders.get_mut(&status.order_id)
                    {
                        order
                            .inactive_since
                            .get_or_insert_with(tokio::time::Instant::now);
                    }
                    log::debug!(
                        "Order {client_order_id} reported Inactive; awaiting IB's rejection notice"
                    );
                    return Ok(());
                } else if self.reject_tracked_order(
                    status.order_id,
                    client_order_id,
                    reason,
                    ts_init,
                )? {
                    log::warn!("Order {client_order_id} rejected: {reason}");
                }
            }
            Some(IbOrderStatus::Filled) => {
                self.spawn_missing_fills_recovery(status.order_id, status.filled);
                if parse::is_filled_below_estimate(status) {
                    self.emit_order_complete_at_filled(
                        &order,
                        status.filled,
                        venue_order_id,
                        ts_init,
                    )?;
                }
                log::debug!("Order {client_order_id} filled (IB status: {status_str})");
            }
            Some(IbOrderStatus::Cancelled | IbOrderStatus::ApiCancelled) => {
                return self.confirm_order_canceled(status.order_id, Some(status.perm_id), ts_init);
            }
            // The cancel request publishes PENDING_CANCEL; IB also reports PendingCancel for
            // orders nobody asked to cancel, such as a filled forex cash quantity order
            Some(IbOrderStatus::PendingCancel) => {
                log::debug!("Order {client_order_id} pending cancel (IB status: {status_str})");
            }
            _ => {
                log::debug!("Order status update for order {client_order_id}: {status_str}");
            }
        }

        if is_terminal {
            self.orders
                .lock()?
                .evict_terminal(client_order_id, status.order_id);
        }

        Ok(())
    }

    // Reads a status with the context before it, then records it on the order; `None` when the
    // order is no longer active
    fn read_status(&self, status: &IBOrderStatus) -> anyhow::Result<Option<StatusRead>> {
        let now = tokio::time::Instant::now();
        let mut state = self.orders.lock()?;
        Ok(state.active_orders.get_mut(&status.order_id).map(|order| {
            let same = order.last_status.as_ref().is_some_and(|last| {
                last.status == status.status
                    && last.why_held == status.why_held
                    && last.filled.to_bits() == status.filled.to_bits()
            });
            let read = StatusRead {
                meaning: order_meaning(OrderFrame::Status(status), &order.order_context(now)),
                repeated: same && !order.status_check_failed,
                retry: same && order.status_check_failed,
                locate_before: order.locate_held(),
                request: order.open_request_at(now),
            };
            order.note_status(status);
            read
        }))
    }

    // Reads IB's order lists for an order whose status the library cannot read, instead of acting
    // on the status. Returns whether it handled the status. A status in the locate context, a
    // status of a kind whose handling is kept, and a status that is read keep their handling.
    fn handle_unsettled_status(
        &self,
        order: &TrackedOrder,
        status: &IBOrderStatus,
        read: &StatusRead,
    ) -> bool {
        if read.meaning != Some(OrderMeaning::Unsettled) || read.locate_before {
            return false;
        }
        let client_order_id = order.client_order_id;
        let status_str = status.status.as_str();

        let kind = match status.status {
            OrderStatusKind::Submitted | OrderStatusKind::PreSubmitted => CheckKind {
                accept_listed: !order.acknowledged,
                ..CheckKind::default()
            },
            OrderStatusKind::ApiPending
            | OrderStatusKind::PendingSubmit
            | OrderStatusKind::PendingCancel => CheckKind::default(),
            OrderStatusKind::Cancelled | OrderStatusKind::ApiCancelled => CheckKind {
                terminal: true,
                canceled: true,
                ..CheckKind::default()
            },
            // An unaccepted order with a cancel or modify pending is no longer rejected after 3 s
            // of waiting for a notice: IB's lists settle it. The other contexts keep the wait, and
            // an accepted order with a modify pending keeps its refused modify
            OrderStatusKind::Inactive => {
                if order.acknowledged
                    || !status.why_held.is_empty()
                    || status.filled > 0.0
                    || !matches!(
                        read.request,
                        Some(OrderRequest::Modify | OrderRequest::Cancel)
                    )
                {
                    return read.repeated
                        && !(order.acknowledged && order.pending_modify.is_some());
                }
                CheckKind {
                    terminal: true,
                    ..CheckKind::default()
                }
            }
            _ => return false,
        };

        if read.repeated {
            log::debug!("Order {client_order_id} repeated IB status {status_str}; not read again");
            return true;
        }

        let Ok(state) = self.orders.lock() else {
            return false;
        };

        // The unconfirmed orders read the lists for an order they hold
        if state.unconfirmed.contains(status.order_id) {
            log::debug!(
                "IB status {status_str} of order {client_order_id}, which the unconfirmed orders hold, is left to their reads"
            );
            return true;
        }
        drop(state);

        if let Some(venue_ctx) = &self.venue {
            log::debug!(
                "IB status {status_str} of order {client_order_id} proves nothing; checking whether IB lists it"
            );
            self.request_presence_check(
                venue_ctx,
                status.order_id,
                client_order_id,
                None,
                None,
                if order.acknowledged || kind.terminal {
                    COMPLETED_LOOKUP_WITHIN_ACCEPTED
                } else {
                    Duration::ZERO
                },
                None,
                CheckKind {
                    retry: read.retry,
                    ..kind
                },
            );
        }
        true
    }

    // A reconciliation update to the filled quantity closes the order, before or after its fills
    // arrive, instead of leaving IB's estimate of the base quantity open
    fn emit_order_complete_at_filled(
        &self,
        order: &TrackedOrder,
        filled: f64,
        venue_order_id: VenueOrderId,
        ts_init: UnixNanos,
    ) -> anyhow::Result<()> {
        let instrument = self
            .instrument_provider
            .find(&order.instrument_id)
            .with_context(|| format!("Instrument {} not found", order.instrument_id))?;
        let event = OrderUpdated::new(
            order.trader_id,
            order.strategy_id,
            order.instrument_id,
            order.client_order_id,
            Quantity::new(filled, instrument.size_precision()),
            UUID4::new(),
            ts_init,
            ts_init,
            true,
            Some(venue_order_id),
            Some(self.account_id),
            None,
            None,
            None,
            false,
            None,
        );
        self.exec_sender
            .send(ExecutionEvent::Order(OrderEventAny::Updated(event)))
            .map_err(|e| anyhow::anyhow!("Failed to send order updated event: {e}"))
    }

    pub(in crate::execution) fn update_order_avg_price(
        &self,
        order_id: i32,
        instrument_id: &InstrumentId,
        avg_fill_price: f64,
        filled: f64,
    ) -> anyhow::Result<()> {
        if filled <= 0.0 || !parse::should_use_avg_fill_price(avg_fill_price, instrument_id) {
            return Ok(());
        }

        let Some(instrument) = self.instrument_provider.find(instrument_id) else {
            anyhow::bail!(
                "Cannot update IB order {order_id} average price: instrument {instrument_id} is unavailable"
            );
        };

        let price_magnifier = self.instrument_provider.get_price_magnifier(instrument_id);
        let converted_avg_price = from_ib_price(avg_fill_price, price_magnifier);
        let avg_px = Price::new(converted_avg_price, instrument.price_precision());

        // A notice or a presence check can have closed the order since the status was read
        if let Some(order) = self.orders.lock()?.order_mut(order_id) {
            order.avg_px = Some(avg_px);
        }

        Ok(())
    }
}
