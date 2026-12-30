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

use std::{sync::Arc, time::Duration};

use futures_util::future::join_all;
use nautilus_core::{UUID4, time::AtomicTime};
use nautilus_live::{
    ExecutionEventEmitter,
    execution::{context::OrderContext, failure::CommandFailure},
};
use nautilus_model::{
    enums::{OrderStatus, OrderType, TimeInForce},
    events::{OrderEventAny, OrderFilled, OrderUpdated},
    identifiers::{AccountId, VenueOrderId},
    orders::{Order, OrderAny},
    reports::OrderStatusReport,
    types::{Price, Quantity},
};
use parking_lot::Mutex;
use rust_decimal::Decimal;

use super::{
    cancellations::execute_deferred_cancel,
    context::OrderContextRegistry,
    fill_tracker::{BufferedFill, OrderFillTrackerMap},
    parse::is_nex_trade_id,
    pending::{PendingCancelTracker, PendingSubmitTracker},
    reconciliation::{cap_order_report_filled_qty, validate_client_bound_order_quantity},
    reports::get_pusd_currency,
    settlement::SettlementRegistry,
    submitter::{
        OrderSubmitter, SubmitResponseOutcome, immediate_rejection_reason, submit_response_outcome,
        submit_response_venue_order_id,
    },
    types::{BatchLimitOrderContext, classify_http_command_failure},
};
use crate::{
    http::{
        error::{Error, POST_ONLY_MODE_REFUSAL, sanitize_error_text, strategy_rejection_reason},
        models::PolymarketOpenOrder,
        query::{OrderResponse, OrderResponseStatus},
    },
    websocket::dispatch::WsDispatchState,
};

#[expect(clippy::too_many_arguments)]
pub(super) fn handle_batch_order_responses(
    responses: Vec<OrderResponse>,
    batch_orders: Vec<(BatchLimitOrderContext, VenueOrderId)>,
    submitter: &OrderSubmitter,
    emitter: &ExecutionEventEmitter,
    clock: &'static AtomicTime,
    fill_tracker: &Arc<OrderFillTrackerMap>,
    settlement: &Arc<SettlementRegistry>,
    order_contexts: &Arc<OrderContextRegistry>,
    ws_dispatch_state: &Arc<Mutex<WsDispatchState>>,
    pending_submits: &PendingSubmitTracker,
    pending_cancels: &PendingCancelTracker,
    account_id: AccountId,
) -> impl Future<Output = ()> + Send + 'static {
    let aligned = batch_responses_aligned(&responses, &batch_orders, pending_submits);
    let mut follow_ups = Vec::new();
    let mut responses = responses.into_iter();

    for (batch_order, expected_venue_order_id) in batch_orders {
        let time_in_force = batch_order.order.time_in_force();

        let response = responses.next().filter(|response| {
            (aligned || submit_response_venue_order_id(response) == Some(expected_venue_order_id))
                && submit_response_outcome(response, time_in_force)
                    != SubmitResponseOutcome::Unknown
        });

        let (deferred_cancel, fok_order_id) = if let Some(response) = response {
            let fok_order_id = fok_check_order_id(&response, time_in_force);
            let deferred_cancel = handle_order_response(
                response,
                &batch_order.order,
                expected_venue_order_id,
                emitter,
                clock,
                fill_tracker,
                settlement,
                order_contexts,
                ws_dispatch_state,
                pending_cancels,
                batch_order.command_id,
            );

            (deferred_cancel, fok_order_id)
        } else {
            let deferred_cancel = handle_unknown_submit_result(
                &batch_order.order,
                expected_venue_order_id,
                "batch response did not identify an outcome for this order",
                None,
                emitter,
                clock,
                fill_tracker,
                settlement,
                order_contexts,
                ws_dispatch_state,
                pending_submits,
                pending_cancels,
                batch_order.command_id,
            );

            (deferred_cancel, None)
        };

        if deferred_cancel.is_some() || fok_order_id.is_some() {
            follow_ups.push((batch_order, deferred_cancel, fok_order_id));
        }
    }

    let follow_ups = follow_ups
        .into_iter()
        .map(|(batch_order, deferred_cancel, fok_order_id)| {
            let submitter = submitter.clone();
            let emitter = emitter.clone();
            let fill_tracker = fill_tracker.clone();
            let order_contexts = order_contexts.clone();
            let ws_dispatch_state = ws_dispatch_state.clone();
            let pending_cancels = pending_cancels.clone();

            async move {
                if let Some(venue_order_id) = deferred_cancel {
                    execute_deferred_cancel(
                        &submitter,
                        &batch_order.order,
                        venue_order_id,
                        &emitter,
                        &pending_cancels,
                        clock,
                    )
                    .await;
                }

                if let Some(order_id) = fok_order_id {
                    check_fok_status(
                        &submitter,
                        &order_id,
                        &batch_order.order,
                        &fill_tracker,
                        &order_contexts,
                        &ws_dispatch_state,
                        &emitter,
                        account_id,
                        batch_order.size_precision,
                        batch_order.price_precision,
                        clock,
                        batch_order.command_id,
                    )
                    .await;
                }
            }
        });

    let follow_ups = join_all(follow_ups);
    async move {
        follow_ups.await;
    }
}

fn batch_responses_aligned(
    responses: &[OrderResponse],
    batch_orders: &[(BatchLimitOrderContext, VenueOrderId)],
    pending_submits: &PendingSubmitTracker,
) -> bool {
    let response_len = responses.len();
    let order_len = batch_orders.len();
    if response_len != order_len {
        log::warn!(
            "Batch submit response length ({response_len}) does not match order count ({order_len})"
        );
        return false;
    }

    responses
        .iter()
        .zip(batch_orders)
        .enumerate()
        .all(|(index, (response, (batch_order, _)))| {
            let Some(id) = submit_response_venue_order_id(response) else {
                return true;
            };

            pending_submits
                .client_order_id(&id)
                .is_none_or(|client_id| client_id == batch_order.order.client_order_id())
                && !responses[..index]
                    .iter()
                    .any(|earlier| submit_response_venue_order_id(earlier) == Some(id))
        })
}

pub(super) fn reject_submit_order(
    order: &OrderAny,
    reason: &str,
    emitter: &ExecutionEventEmitter,
    clock: &'static AtomicTime,
    pending_cancels: &PendingCancelTracker,
    causation_id: Option<UUID4>,
) {
    let reason = strategy_rejection_reason(reason);

    let ts_now = clock.get_time_ns();

    emitter.emit_order_rejected(
        order,
        &reason,
        ts_now,
        is_post_only_crossing(&reason),
        causation_id,
    );
    pending_cancels.remove(&order.client_order_id());
}

pub(super) fn emit_market_order_quantity_update(
    order: &mut OrderAny,
    expected_base_qty: Decimal,
    update_quantity: bool,
    size_precision: u8,
    emitter: &ExecutionEventEmitter,
    clock: &'static AtomicTime,
    causation_id: Option<UUID4>,
) {
    if !update_quantity || expected_base_qty.is_zero() {
        return;
    }

    let Ok(base_qty) = Quantity::from_decimal_dp(expected_base_qty, size_precision) else {
        return;
    };

    emit_signed_base_quantity_update(order, base_qty, emitter, clock, causation_id);
}

pub(super) fn emit_signed_base_quantity_update(
    order: &mut OrderAny,
    base_qty: Quantity,
    emitter: &ExecutionEventEmitter,
    clock: &'static AtomicTime,
    causation_id: Option<UUID4>,
) {
    if base_qty.is_zero() {
        return;
    }

    if base_qty == order.quantity() && !order.is_quote_quantity() {
        return;
    }

    let side = order.order_side();
    let amount = order.quantity();
    log::debug!(
        "Normalized {} {side:?} {} quantity {amount} to signed base quantity {base_qty}",
        order.instrument_id(),
        if order.is_quote_quantity() {
            "quote"
        } else {
            "base"
        },
    );

    let ts_now = clock.get_time_ns();

    let updated = OrderUpdated::new(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        base_qty,
        UUID4::new(),
        ts_now,
        ts_now,
        false,
        order.venue_order_id(),
        order.account_id(),
        order.price(),
        None,
        None,
        false,
        causation_id,
    );

    let event = OrderEventAny::Updated(updated);
    emitter.send_order_event(event.clone());
    if let Err(e) = order.apply(event) {
        log::error!("Failed to apply signed base-quantity OrderUpdated: {e}");
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "promotion drains through the tracker, registry, contexts, and dispatch state"
)]
pub(super) fn confirm_modify_replacement(
    order: &OrderAny,
    venue_order_id: VenueOrderId,
    emitter: &ExecutionEventEmitter,
    clock: &'static AtomicTime,
    fill_tracker: &Arc<OrderFillTrackerMap>,
    settlement: &SettlementRegistry,
    order_contexts: &OrderContextRegistry,
    ws_dispatch_state: &Arc<Mutex<WsDispatchState>>,
) -> bool {
    let mut state = ws_dispatch_state.lock();

    let Some(activity) = state.promote_modify_replacement(
        venue_order_id,
        order_contexts,
        fill_tracker,
        emitter,
        clock,
        |_| Some((OrderContext::from(order), emitter.account_id())),
        || clock.get_time_ns(),
    ) else {
        return false;
    };

    for report in &activity.reports {
        state.record_terminal_cancel_report(report);
    }

    emit_drained_activity(
        order,
        venue_order_id,
        activity.fills,
        &activity.reports,
        fill_tracker,
        settlement,
        emitter,
        clock,
        None,
    );
    true
}

#[expect(clippy::too_many_arguments)]
pub(super) async fn handle_single_order_response(
    result: crate::http::error::Result<OrderResponse>,
    batch_order: BatchLimitOrderContext,
    expected_venue_order_id: VenueOrderId,
    submitter: &OrderSubmitter,
    emitter: &ExecutionEventEmitter,
    clock: &'static AtomicTime,
    fill_tracker: &Arc<OrderFillTrackerMap>,
    settlement: &Arc<SettlementRegistry>,
    order_contexts: &OrderContextRegistry,
    ws_dispatch_state: &Arc<Mutex<WsDispatchState>>,
    pending_submits: &PendingSubmitTracker,
    pending_cancels: &PendingCancelTracker,
    account_id: AccountId,
) {
    let result = match result {
        Err(Error::Exchange(reason)) if reason == POST_ONLY_MODE_REFUSAL => {
            let _ws_dispatch = ws_dispatch_state.lock();

            if fill_tracker.has_conflicting_submission_evidence(&expected_venue_order_id)
                || settlement.has_submission_evidence(
                    &batch_order.order.client_order_id(),
                    &expected_venue_order_id,
                )
            {
                Err(Error::decode(
                    "post-only mode refusal conflicts with venue evidence",
                ))
            } else {
                fill_tracker.take_pending_reports(&expected_venue_order_id);
                reject_submit_order(
                    &batch_order.order,
                    &reason,
                    emitter,
                    clock,
                    pending_cancels,
                    batch_order.command_id,
                );
                return;
            }
        }
        result => result,
    };

    match result {
        Ok(response) => {
            let fok_order_id = fok_check_order_id(&response, batch_order.order.time_in_force());

            if let Some(venue_order_id) = handle_order_response(
                response,
                &batch_order.order,
                expected_venue_order_id,
                emitter,
                clock,
                fill_tracker,
                settlement,
                order_contexts,
                ws_dispatch_state,
                pending_cancels,
                batch_order.command_id,
            ) {
                execute_deferred_cancel(
                    submitter,
                    &batch_order.order,
                    venue_order_id,
                    emitter,
                    pending_cancels,
                    clock,
                )
                .await;
            }

            if let Some(order_id) = fok_order_id {
                check_fok_status(
                    submitter,
                    &order_id,
                    &batch_order.order,
                    fill_tracker,
                    order_contexts,
                    ws_dispatch_state,
                    emitter,
                    account_id,
                    batch_order.size_precision,
                    batch_order.price_precision,
                    clock,
                    batch_order.command_id,
                )
                .await;
            }
        }
        Err(e) => match classify_http_command_failure(&e) {
            CommandFailure::Ambiguous(reason) => {
                if let Some(venue_order_id) = handle_unknown_submit_result(
                    &batch_order.order,
                    expected_venue_order_id,
                    &reason,
                    None,
                    emitter,
                    clock,
                    fill_tracker,
                    settlement,
                    order_contexts,
                    ws_dispatch_state,
                    pending_submits,
                    pending_cancels,
                    batch_order.command_id,
                ) {
                    execute_deferred_cancel(
                        submitter,
                        &batch_order.order,
                        venue_order_id,
                        emitter,
                        pending_cancels,
                        clock,
                    )
                    .await;
                }
            }
            CommandFailure::NotSent(reason) | CommandFailure::VenueRejected(reason) => {
                reject_submit_order(
                    &batch_order.order,
                    &reason,
                    emitter,
                    clock,
                    pending_cancels,
                    batch_order.command_id,
                );
            }
        },
    }
}

#[expect(clippy::too_many_arguments)]
pub(super) fn handle_unknown_submit_result(
    order: &OrderAny,
    expected_venue_order_id: VenueOrderId,
    reason: &str,
    fill_tracker_quantity: Option<Quantity>,
    emitter: &ExecutionEventEmitter,
    clock: &'static AtomicTime,
    fill_tracker: &Arc<OrderFillTrackerMap>,
    settlement: &SettlementRegistry,
    order_contexts: &OrderContextRegistry,
    ws_dispatch_state: &Mutex<WsDispatchState>,
    pending_submits: &PendingSubmitTracker,
    pending_cancels: &PendingCancelTracker,
    causation_id: Option<UUID4>,
) -> Option<VenueOrderId> {
    log::warn!(
        "Submit outcome unknown for {}: {reason}. Tracking expected venue order ID {}",
        order.client_order_id(),
        expected_venue_order_id
    );

    let _ws_dispatch = ws_dispatch_state.lock();
    order_contexts.recover_context(expected_venue_order_id, OrderContext::from(order));
    pending_submits.insert(expected_venue_order_id, order.client_order_id());

    drain_pending_reports_for_known_order(
        order,
        expected_venue_order_id,
        emitter,
        clock,
        fill_tracker,
        settlement,
        order_contexts,
        fill_tracker_quantity,
        causation_id,
    );

    // Buffered stream evidence proved the venue took the order; otherwise REST must resolve it
    if !fill_tracker.contains(&expected_venue_order_id) {
        settlement.note_order_uncertain(
            expected_venue_order_id,
            order.instrument_id(),
            clock.get_time_ns(),
        );
    }

    if pending_cancels.contains(&order.client_order_id()) {
        return Some(expected_venue_order_id);
    }

    None
}

#[expect(clippy::too_many_arguments)]
pub(super) fn drain_pending_reports_for_known_order(
    order: &OrderAny,
    venue_order_id: VenueOrderId,
    emitter: &ExecutionEventEmitter,
    clock: &'static AtomicTime,
    fill_tracker: &Arc<OrderFillTrackerMap>,
    settlement: &SettlementRegistry,
    order_contexts: &OrderContextRegistry,
    fill_tracker_quantity: Option<Quantity>,
    causation_id: Option<UUID4>,
) {
    let buffered = fill_tracker.take_pending_reports(&venue_order_id);
    if buffered.is_empty() {
        accept_order_with_pending_fills(
            order,
            venue_order_id,
            emitter,
            clock,
            fill_tracker,
            settlement,
            order_contexts,
            fill_tracker_quantity,
            causation_id,
        );
        return;
    }

    let should_register = buffered
        .iter()
        .any(|report| report.order_status != OrderStatus::Rejected);

    let buffered_fills = if should_register {
        let tracker_quantity = fill_tracker_quantity.unwrap_or_else(|| order.quantity());
        fill_tracker.register_and_take_pending_fills(
            venue_order_id,
            Some(order.client_order_id()),
            tracker_quantity,
            Quantity::zero(tracker_quantity.precision),
            Quantity::zero(tracker_quantity.precision),
            order.order_side(),
        )
    } else {
        Vec::new()
    };

    // The unknown-submit path did not emit OrderAccepted at submit; synthesize it once now
    // that buffered activity confirms the venue accepted the order, before terminal events.
    if should_register {
        let ts_event = buffered
            .iter()
            .map(|report| report.ts_last)
            .min()
            .unwrap_or_else(|| clock.get_time_ns());

        if order_contexts.mark_accepted(venue_order_id) {
            emitter.emit_order_accepted(order, venue_order_id, ts_event, causation_id);
        }
    }

    emit_drained_activity(
        order,
        venue_order_id,
        buffered_fills,
        &buffered,
        fill_tracker,
        settlement,
        emitter,
        clock,
        causation_id,
    );
}

#[expect(clippy::too_many_arguments)]
pub(super) fn accept_order_with_pending_fills(
    order: &OrderAny,
    venue_order_id: VenueOrderId,
    emitter: &ExecutionEventEmitter,
    clock: &'static AtomicTime,
    fill_tracker: &Arc<OrderFillTrackerMap>,
    settlement: &SettlementRegistry,
    order_contexts: &OrderContextRegistry,
    fill_tracker_quantity: Option<Quantity>,
    causation_id: Option<UUID4>,
) {
    // Accept only once a buffered fill proves the venue took the order
    let tracker_quantity = fill_tracker_quantity.unwrap_or_else(|| order.quantity());

    let Some(fills) = fill_tracker.register_and_take_pending_fills_if_buffered(
        venue_order_id,
        Some(order.client_order_id()),
        tracker_quantity,
        order.order_side(),
    ) else {
        return;
    };

    let ts_event = fills
        .iter()
        .map(|fill| fill.report.ts_event)
        .min()
        .unwrap_or_else(|| clock.get_time_ns());

    if order_contexts.mark_accepted(venue_order_id) {
        emitter.emit_order_accepted(order, venue_order_id, ts_event, causation_id);
    }

    emit_drained_activity(
        order,
        venue_order_id,
        fills,
        &[],
        fill_tracker,
        settlement,
        emitter,
        clock,
        causation_id,
    );
}

#[expect(clippy::too_many_arguments)]
pub(super) fn handle_order_response(
    response: OrderResponse,
    order: &OrderAny,
    expected_venue_order_id: VenueOrderId,
    emitter: &ExecutionEventEmitter,
    clock: &'static AtomicTime,
    fill_tracker: &Arc<OrderFillTrackerMap>,
    settlement: &SettlementRegistry,
    order_contexts: &OrderContextRegistry,
    ws_dispatch_state: &Mutex<WsDispatchState>,
    pending_cancels: &PendingCancelTracker,
    causation_id: Option<UUID4>,
) -> Option<VenueOrderId> {
    if let Some(reason) = immediate_rejection_reason(&response, order.time_in_force()) {
        reject_submit_order(order, reason, emitter, clock, pending_cancels, causation_id);
        return None;
    }

    if !response.success {
        let reason = response
            .error_msg
            .unwrap_or_else(|| "unknown error".to_string());
        reject_submit_order(
            order,
            &reason,
            emitter,
            clock,
            pending_cancels,
            causation_id,
        );
        return None;
    }

    let Some(venue_order_id) = submit_response_venue_order_id(&response) else {
        if let Some(reason) = response
            .error_msg
            .filter(|reason| !reason.trim().is_empty())
        {
            // Batch endpoint reports a rejected leg as success=true with an empty orderID; reason in error_msg
            reject_submit_order(
                order,
                &reason,
                emitter,
                clock,
                pending_cancels,
                causation_id,
            );
        } else {
            log::warn!(
                "Order accepted but no order_id returned for {}",
                order.client_order_id()
            );
        }

        return None;
    };

    let decision = order_response_decision(response.status);
    let ts_now = clock.get_time_ns();

    // Placement handling must see either the pending order or all drained fills
    let _ws_dispatch = ws_dispatch_state.lock();
    order_contexts.recover_context(venue_order_id, OrderContext::from(order));
    settlement.note_order_accepted(
        expected_venue_order_id,
        venue_order_id,
        order.instrument_id(),
        ts_now,
    );

    if decision.emit_accepted && order_contexts.mark_accepted(venue_order_id) {
        emitter.emit_order_accepted(order, venue_order_id, ts_now, causation_id);
    }

    let fills = fill_tracker.register_and_take_pending_fills(
        venue_order_id,
        Some(order.client_order_id()),
        order.quantity(),
        Quantity::zero(order.quantity().precision),
        Quantity::zero(order.quantity().precision),
        order.order_side(),
    );

    // The register above precedes this drain, so a racing report can't be orphaned
    let buffered = fill_tracker.take_pending_reports(&venue_order_id);

    let activity_proves_accepted = !fills.is_empty()
        || buffered
            .iter()
            .any(|report| status_proves_acceptance(report.order_status));

    if !decision.emit_accepted
        && activity_proves_accepted
        && order_contexts.mark_accepted(venue_order_id)
    {
        let ts_accepted = fills
            .iter()
            .map(|fill| fill.report.ts_event)
            .chain(buffered.iter().map(|report| report.ts_last))
            .min()
            .unwrap_or(ts_now);
        emitter.emit_order_accepted(order, venue_order_id, ts_accepted, causation_id);
    }

    emit_drained_activity(
        order,
        venue_order_id,
        fills,
        &buffered,
        fill_tracker,
        settlement,
        emitter,
        clock,
        causation_id,
    );

    if pending_cancels.contains(&order.client_order_id()) {
        log::debug!(
            "Order {} has pending cancel, issuing deferred cancel for {}",
            order.client_order_id(),
            venue_order_id
        );
        return Some(venue_order_id);
    }

    None
}

fn status_proves_acceptance(status: OrderStatus) -> bool {
    matches!(
        status,
        OrderStatus::Accepted
            | OrderStatus::PartiallyFilled
            | OrderStatus::Filled
            | OrderStatus::Canceled
            | OrderStatus::Expired
    )
}

struct OrderResponseDecision {
    emit_accepted: bool,
    poll_fok: bool,
}

fn order_response_decision(status: Option<OrderResponseStatus>) -> OrderResponseDecision {
    match status {
        Some(OrderResponseStatus::Matched) => OrderResponseDecision {
            emit_accepted: true,
            poll_fok: false,
        },
        Some(OrderResponseStatus::Delayed) => OrderResponseDecision {
            emit_accepted: false,
            poll_fok: true,
        },
        Some(OrderResponseStatus::Live | OrderResponseStatus::Unmatched) | None => {
            OrderResponseDecision {
                emit_accepted: true,
                poll_fok: true,
            }
        }
    }
}

pub(super) fn fok_check_order_id(
    response: &OrderResponse,
    time_in_force: TimeInForce,
) -> Option<String> {
    let decision = order_response_decision(response.status);
    submit_response_venue_order_id(response)
        .filter(|_| {
            response.success
                && time_in_force == TimeInForce::Fok
                && decision.poll_fok
                && immediate_rejection_reason(response, time_in_force).is_none()
        })
        .map(|venue_order_id| venue_order_id.to_string())
}

pub(crate) fn is_post_only_crossing(reason: &str) -> bool {
    reason == "invalid post-only order: order crosses book"
}

/// Emits an `OrderFilled` event for a drained own-order fill.
///
/// When the fill drives cumulative BUY fills past the registered quantity (a marketable BUY that
/// filled below its limit returns more shares than its nominal size), an `OrderUpdated` raising the
/// quantity to the actual fill is emitted first, so the engine does not reject the fill as an
/// overfill.
fn emit_drained_fill(
    order: &OrderAny,
    buffered: &BufferedFill,
    fill_tracker: &OrderFillTrackerMap,
    settlement: &SettlementRegistry,
    emitter: &ExecutionEventEmitter,
    clock: &'static AtomicTime,
) {
    let fill = &buffered.report;

    let filled = OrderFilled::new(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        fill.venue_order_id,
        emitter.account_id(),
        fill.trade_id,
        order.order_side(),
        order.order_type(),
        fill.last_qty,
        fill.last_px,
        get_pusd_currency(),
        fill.liquidity_side,
        UUID4::new(),
        fill.ts_event,
        clock.get_time_ns(),
        false,
        fill.venue_position_id,
        Some(fill.commission),
        buffered
            .correction
            .as_ref()
            .and_then(|metadata| metadata.info.clone()),
        None,
    );

    fill_tracker.emit_buffered_fill(
        filled,
        || buffered.claim(settlement),
        |filled, new_qty| {
            if let Some(new_qty) = new_qty {
                emit_buy_overfill_update(order, fill.venue_order_id, new_qty, emitter, clock);
            }

            settlement.note_leg_enqueued(&fill.trade_id);
            emitter.send_order_event(OrderEventAny::Filled(filled));
        },
    );
}

#[expect(
    clippy::too_many_arguments,
    reason = "drained fills are gated by the registry and emitted through the tracker"
)]
fn emit_drained_activity(
    order: &OrderAny,
    venue_order_id: VenueOrderId,
    fills: Vec<BufferedFill>,
    reports: &[OrderStatusReport],
    fill_tracker: &OrderFillTrackerMap,
    settlement: &SettlementRegistry,
    emitter: &ExecutionEventEmitter,
    clock: &'static AtomicTime,
    causation_id: Option<UUID4>,
) {
    let reported_match = reports
        .iter()
        .find(|report| report.order_status == OrderStatus::Filled)
        .map(|report| report.filled_qty);

    let has_fills = !fills.is_empty();
    let mut nex_fill = false;

    let batch_blocks = fills.iter().any(|fill| {
        fill.correction.as_ref().is_some_and(|metadata| {
            nex_fill |= is_nex_trade_id(&metadata.venue_trade_id);
            !settlement.authorizes_terminal_bookkeeping(&metadata.venue_trade_id)
        })
    });

    for fill in fills {
        emit_drained_fill(order, &fill, fill_tracker, settlement, emitter, clock);
    }

    for report in reports {
        emit_drained_order_report(order, report, fill_tracker, emitter, causation_id);
    }

    let has_unfilled_terminal = reports.iter().any(|report| {
        matches!(
            report.order_status,
            OrderStatus::Canceled | OrderStatus::Expired | OrderStatus::Rejected
        )
    });

    let context = OrderContext::from(order);
    let is_taker_terminal = matches!(context.time_in_force, TimeInForce::Fok | TimeInForce::Ioc);
    let legacy_fill = has_fills && !nex_fill;
    let empty_fok_drain = !has_fills && context.time_in_force == TimeInForce::Fok;
    let has_terminal_evidence =
        reported_match.is_some() || (is_taker_terminal && legacy_fill) || empty_fok_drain;

    if batch_blocks || has_unfilled_terminal || !has_terminal_evidence {
        return;
    }

    if settlement.blocks_terminal_bookkeeping(&venue_order_id) {
        return;
    }

    if context.time_in_force == TimeInForce::Fok || reported_match.is_some() {
        if let Some(quantity) = normalize_drained_quantity(
            venue_order_id,
            reported_match,
            legacy_fill,
            fill_tracker,
            settlement,
        ) {
            emit_terminal_quantity_update(order, venue_order_id, quantity, emitter, clock);
        }
    } else if context.time_in_force == TimeInForce::Ioc
        && let Some(remainder) = fill_tracker.take_terminal_ioc_remainder(&venue_order_id)
    {
        log::debug!(
            "Closing terminal IOC order {venue_order_id} as Canceled after buffered fills \
             (unfilled remainder={remainder})"
        );
        emitter.emit_order_canceled(order, Some(venue_order_id), clock.get_time_ns(), None);
    }
}

fn normalize_drained_quantity(
    venue_order_id: VenueOrderId,
    reported_match: Option<Quantity>,
    legacy_fill: bool,
    fill_tracker: &OrderFillTrackerMap,
    settlement: &SettlementRegistry,
) -> Option<Quantity> {
    fill_tracker.check_terminal_quantity_normalization_if(&venue_order_id, |filled| {
        match reported_match {
            _ if legacy_fill => true,
            Some(matched) => {
                matched == filled
                    && settlement.terminal_confirmed_fill_quantity(&venue_order_id)
                        == Some(filled.as_decimal())
            }
            None => settlement.confirms_legacy_taker_fill(venue_order_id, filled.as_decimal()),
        }
    })
}

/// Emits an `OrderUpdated` raising the order quantity to the actual BUY fill, before the fill.
fn emit_buy_overfill_update(
    order: &OrderAny,
    venue_order_id: VenueOrderId,
    new_qty: Quantity,
    emitter: &ExecutionEventEmitter,
    clock: &'static AtomicTime,
) {
    log::warn!(
        "Raising {} BUY quantity to {new_qty} to absorb a marketable fill above the nominal size",
        order.client_order_id(),
    );

    let ts_now = clock.get_time_ns();

    let updated = OrderUpdated::new(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        new_qty,
        UUID4::new(),
        ts_now,
        ts_now,
        false,
        Some(venue_order_id),
        order.account_id(),
        None,
        None,
        None,
        false,
        None,
    );

    emitter.send_order_event(OrderEventAny::Updated(updated));
}

/// Emits an order-only reconciliation update which cannot change strategy position.
fn emit_terminal_quantity_update(
    order: &OrderAny,
    venue_order_id: VenueOrderId,
    quantity: Quantity,
    emitter: &ExecutionEventEmitter,
    clock: &'static AtomicTime,
) {
    let ts_now = clock.get_time_ns();

    let updated = OrderUpdated::new(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        quantity,
        UUID4::new(),
        ts_now,
        ts_now,
        true,
        Some(venue_order_id),
        order.account_id(),
        None,
        None,
        None,
        false,
        None,
    );

    emitter.send_order_event(OrderEventAny::Updated(updated));
}

/// Emits the lifecycle event for a drained own-order status report.
///
/// Acceptance is emitted on the submit happy path and fills arrive as `OrderFilled` from the
/// drained fill buffer, so `Accepted` / `PartiallyFilled` / `Filled` reports produce no event
/// here; only terminal transitions (cancel, expire, reject) convert.
fn emit_drained_order_report(
    order: &OrderAny,
    report: &OrderStatusReport,
    fill_tracker: &OrderFillTrackerMap,
    emitter: &ExecutionEventEmitter,
    causation_id: Option<UUID4>,
) {
    match report.order_status {
        OrderStatus::Canceled if !fill_tracker.is_fully_filled(&report.venue_order_id) => {
            emitter.emit_order_canceled(order, Some(report.venue_order_id), report.ts_last, None);
        }
        OrderStatus::Expired => {
            emitter.emit_order_expired(order, Some(report.venue_order_id), report.ts_last, None);
        }
        OrderStatus::Rejected => {
            let reason = report
                .cancel_reason
                .clone()
                .unwrap_or_else(|| "REJECTED".to_string());

            let reason = sanitize_error_text(&reason);

            emitter.emit_order_rejected(
                order,
                &reason,
                report.ts_last,
                is_post_only_crossing(&reason),
                causation_id,
            );
        }
        _ => {}
    }
}

#[expect(clippy::too_many_arguments)]
pub(super) async fn check_fok_status(
    submitter: &OrderSubmitter,
    order_id: &str,
    order: &OrderAny,
    fill_tracker: &Arc<OrderFillTrackerMap>,
    order_contexts: &OrderContextRegistry,
    ws_dispatch_state: &Arc<Mutex<WsDispatchState>>,
    emitter: &ExecutionEventEmitter,
    account_id: AccountId,
    size_precision: u8,
    price_precision: u8,
    clock: &'static AtomicTime,
    causation_id: Option<UUID4>,
) {
    const FOK_CHECK_DELAY: Duration = Duration::from_secs(5);

    tokio::time::sleep(FOK_CHECK_DELAY).await;

    let venue_order_id = VenueOrderId::from(order_id);
    if fill_tracker.has_fills_or_settled(&venue_order_id) {
        return;
    }

    log::warn!("FOK order {order_id} unresolved after 5s, checking REST status");

    let venue_order = match submitter.get_order(order_id).await {
        Ok(Some(o)) => o,
        Ok(None) => {
            log::debug!("FOK order {order_id} not found (empty response), WS will reconcile");
            return;
        }
        Err(e) => {
            log::warn!("FOK status check failed for {order_id}: {e}");
            return;
        }
    };

    if fill_tracker.has_fills_or_settled(&venue_order_id) {
        return;
    }

    let ctx = FokRestStatusContext {
        order,
        fill_tracker,
        order_contexts,
        ws_dispatch_state,
        emitter,
        account_id,
        size_precision,
        price_precision,
        clock,
        causation_id,
    };

    handle_fok_rest_status(&venue_order, venue_order_id, &ctx);
}

struct FokRestStatusContext<'a> {
    order: &'a OrderAny,
    fill_tracker: &'a OrderFillTrackerMap,
    order_contexts: &'a OrderContextRegistry,
    ws_dispatch_state: &'a Mutex<WsDispatchState>,
    emitter: &'a ExecutionEventEmitter,
    account_id: AccountId,
    size_precision: u8,
    price_precision: u8,
    clock: &'static AtomicTime,
    causation_id: Option<UUID4>,
}

fn handle_fok_rest_status(
    venue_order: &PolymarketOpenOrder,
    venue_order_id: VenueOrderId,
    ctx: &FokRestStatusContext<'_>,
) {
    let order_id = venue_order.id.as_str();

    if ctx.order.order_type() == OrderType::Limit
        && !ctx.order.is_quote_quantity()
        && let Err(e) = validate_client_bound_order_quantity(venue_order, ctx.order.quantity())
    {
        log::warn!("FOK status check rejected contradictory order {order_id}: {e}");
        return;
    }

    let order_status = OrderStatus::from(venue_order.status);
    let ts_now = ctx.clock.get_time_ns();
    if order_status == OrderStatus::Canceled {
        let mut state = ctx.ws_dispatch_state.lock();
        if state.suppress_modify_cancel_reemit(venue_order_id) {
            state.confirm_modify_cancel(ctx.order.client_order_id(), venue_order_id, ts_now);
            return;
        }
    }

    if status_proves_acceptance(order_status) && ctx.order_contexts.mark_accepted(venue_order_id) {
        ctx.emitter
            .emit_order_accepted(ctx.order, venue_order_id, ts_now, ctx.causation_id);
    }

    match order_status {
        OrderStatus::Rejected => {
            log::debug!("FOK order {order_id} resolved via REST as Rejected");
            ctx.emitter.emit_order_rejected(
                ctx.order,
                "FOK order unfilled",
                ts_now,
                false,
                ctx.causation_id,
            );
        }
        OrderStatus::Canceled => {
            log::debug!("FOK order {order_id} resolved via REST as Canceled");
            ctx.emitter
                .emit_order_canceled(ctx.order, Some(venue_order_id), ts_now, None);
        }
        OrderStatus::Expired => {
            log::debug!("FOK order {order_id} resolved via REST as Expired");
            ctx.emitter
                .emit_order_expired(ctx.order, Some(venue_order_id), ts_now, None);
        }
        OrderStatus::Filled => {
            if ctx.order.order_type() != OrderType::Limit || ctx.order.is_quote_quantity() {
                log::debug!(
                    "FOK order {order_id} matched via REST; awaiting trade confirmation for non-base-limit order"
                );
                return;
            }

            let (Ok(quantity), Ok(filled_qty), Ok(price)) = (
                Quantity::from_decimal_dp(venue_order.original_size, ctx.size_precision),
                Quantity::from_decimal_dp(venue_order.size_matched, ctx.size_precision),
                Price::from_decimal_dp(venue_order.price, ctx.price_precision),
            ) else {
                log::warn!("FOK status check rejected unrepresentable values for order {order_id}");
                return;
            };

            let confirmed_filled = ctx
                .fill_tracker
                .get_cumulative_filled(&venue_order_id)
                .unwrap_or_else(|| Quantity::zero(ctx.size_precision));

            let mut report = OrderStatusReport::new(
                ctx.account_id,
                ctx.order.instrument_id(),
                Some(ctx.order.client_order_id()),
                venue_order_id,
                ctx.order.order_side().into(),
                OrderType::Limit,
                TimeInForce::Fok,
                order_status,
                quantity,
                filled_qty,
                ts_now,
                ts_now,
                ts_now,
                None,
            );

            report.price = Some(price);
            cap_order_report_filled_qty(
                &mut report,
                confirmed_filled,
                None,
                Quantity::zero(ctx.size_precision),
            );

            log::debug!(
                "FOK order {order_id} resolved via REST as Filled; deferring fill quantity until confirmation"
            );
            ctx.emitter.send_order_status_report(report);
        }
        OrderStatus::Accepted | OrderStatus::PartiallyFilled => {}
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use nautilus_common::messages::{ExecutionEvent, ExecutionReport};
    use nautilus_core::{Params, UnixNanos, collections::AtomicMap};
    use nautilus_model::{
        enums::{AccountType, LiquiditySide, OrderSide},
        events::{OrderCanceled, order::spec::OrderFillVoidedSpec},
        identifiers::{ClientOrderId, InstrumentId, StrategyId, Symbol, TradeId, TraderId},
        instruments::{Instrument, InstrumentAny},
        orders::{LimitOrder, MarketOrder, Order, OrderTestBuilder, stubs::TestOrderEventStubs},
        reports::FillReport,
        types::{Currency, Money},
    };
    use rstest::rstest;
    use rust_decimal::Decimal;
    use ustr::Ustr;

    use super::*;
    use crate::{
        common::enums::{
            PolymarketEventType, PolymarketLiquiditySide, PolymarketOrderSide,
            PolymarketOrderStatus, PolymarketOutcome, PolymarketTradeStatus,
        },
        execution::{
            fill_tracker::FillCorrectionMetadata,
            reconciliation::FillReportScope,
            settlement::{
                AdmittedLeg, TradeEvidence, admission::AdmittedTrade, admit_trade_evidence,
                registry::tests::leg_application, state::LegApplication,
            },
        },
        http::{
            models::{GammaMarket, PolymarketTradeReport},
            parse::{create_instrument_from_def, parse_gamma_market},
        },
        websocket::{
            dispatch::{
                WsDispatchContext, WsDispatchState, dispatch_user_message,
                execute_settlement_actions, rest_trade_info,
            },
            messages::{PolymarketUserOrder, PolymarketUserTrade, UserWsMessage},
        },
    };

    fn load<T: serde::de::DeserializeOwned>(filename: &str) -> T {
        let path = format!("test_data/{filename}");
        let content = std::fs::read_to_string(path).expect("failed to read test data");
        serde_json::from_str(&content).expect("failed to parse test data")
    }

    fn test_instrument() -> InstrumentAny {
        let market: GammaMarket = load("gamma_market.json");
        let defs = parse_gamma_market(&market).unwrap();
        create_instrument_from_def(&defs[0], UnixNanos::from(1_000_000_000_u64)).unwrap()
    }

    fn bind_instrument_to_user_trade(instrument: &mut InstrumentAny, trade: &PolymarketUserTrade) {
        let InstrumentAny::BinaryOption(binary) = instrument else {
            panic!("expected binary option test instrument");
        };

        binary.outcome = Some(Ustr::from(trade.outcome.as_str()));
        binary.info = Some(
            serde_json::from_value(serde_json::json!({
                "market_version": "v1",
                "condition_id": trade.market.as_str(),
                "token_id": trade.asset_id.as_str(),
            }))
            .expect("valid instrument binding metadata"),
        );
    }

    fn set_taker_fee_rate(instrument: &mut InstrumentAny, rate: Decimal) {
        let InstrumentAny::BinaryOption(binary) = instrument else {
            panic!("expected binary option test instrument");
        };

        let mut info = binary.info.as_deref().cloned().unwrap_or_default();
        info.insert(
            "fee_schedule".into(),
            serde_json::json!({
                "exponent": "1",
                "rate": rate.to_string(),
                "takerOnly": true,
                "rebateRate": "0",
            }),
        );
        binary.info = Some(Params::new(info));
    }

    fn bind_instrument_to_trade(
        instrument: &mut InstrumentAny,
        trade: &crate::http::models::PolymarketTradeReport,
    ) {
        let InstrumentAny::BinaryOption(binary) = instrument else {
            panic!("expected binary option test instrument");
        };

        binary.id =
            InstrumentId::from(format!("{}-{}.POLYMARKET", trade.market, trade.asset_id).as_str());
        binary.raw_symbol = Symbol::from(trade.asset_id.as_str());
        binary.outcome = Some(trade.outcome.inner());
        binary.info = Some(
            serde_json::from_value(serde_json::json!({
                "market_version": "v1",
                "condition_id": trade.market.as_str(),
                "token_id": trade.asset_id.as_str(),
            }))
            .expect("valid instrument binding metadata"),
        );
    }

    fn test_emitter() -> (
        ExecutionEventEmitter,
        tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    ) {
        let mut emitter = ExecutionEventEmitter::new(
            nautilus_core::time::get_atomic_clock_realtime(),
            TraderId::from("TESTER-001"),
            AccountId::from("POLY-001"),
            AccountType::Cash,
            Some(Currency::pUSD()),
        );

        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        emitter.set_sender(sender);
        (emitter, receiver)
    }

    fn test_limit_order(client_order_id: &str, instrument_id: InstrumentId) -> OrderAny {
        test_limit_order_with(
            client_order_id,
            instrument_id,
            Quantity::new(10.0, 0),
            Price::new(0.50, 4),
            TimeInForce::Gtc,
        )
    }

    fn test_fractional_fok_limit_order(instrument_id: InstrumentId) -> OrderAny {
        test_limit_order_with(
            "O-FOK-QUANTITY-MISMATCH",
            instrument_id,
            Quantity::from("23.45"),
            Price::new(0.40, 4),
            TimeInForce::Fok,
        )
    }

    fn test_limit_order_with(
        client_order_id: &str,
        instrument_id: InstrumentId,
        quantity: Quantity,
        price: Price,
        time_in_force: TimeInForce,
    ) -> OrderAny {
        OrderAny::Limit(LimitOrder::new(
            TraderId::from("TESTER-001"),
            StrategyId::from("S-001"),
            instrument_id,
            ClientOrderId::from(client_order_id),
            OrderSide::Buy,
            quantity,
            price,
            time_in_force,
            None,
            false,
            false,
            false,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
        ))
    }

    fn test_quote_market_order(client_order_id: &str, instrument_id: InstrumentId) -> OrderAny {
        OrderAny::Market(MarketOrder::new(
            TraderId::from("TESTER-001"),
            StrategyId::from("S-001"),
            instrument_id,
            ClientOrderId::from(client_order_id),
            OrderSide::Buy,
            Quantity::new(10.0, 0),
            TimeInForce::Ioc,
            UUID4::new(),
            UnixNanos::default(),
            false,
            true,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        ))
    }

    fn successful_order_response(
        venue_order_id: VenueOrderId,
        status: Option<OrderResponseStatus>,
    ) -> OrderResponse {
        OrderResponse {
            success: true,
            order_id: Some(venue_order_id.to_string()),
            status,
            making_amount: None,
            taking_amount: None,
            transaction_hashes: None,
            trade_ids: None,
            error_msg: None,
        }
    }

    // The replacement venue order carries 100 of a 120 order, so a BUY overfill on it raises the
    // order quantity by the overfill rather than to the replacement's own fills.
    #[rstest]
    fn test_confirm_modify_replacement_bumps_order_level_qty() {
        let instrument = test_instrument();
        let order = test_limit_order("O-REPLACE-OVERFILL", instrument.id());
        let old_id = VenueOrderId::from("V-REPLACE-OLD");
        let new_id = VenueOrderId::from("V-REPLACE-NEW");
        let registry = OrderContextRegistry::default();
        registry.register_context(old_id, OrderContext::from(&order));
        registry.mark_accepted(old_id);
        let mut state = WsDispatchState::default();
        assert!(state.begin_modify(order.client_order_id(), old_id, instrument.id(), None));
        assert!(state.set_modify_replacement(
            order.client_order_id(),
            new_id,
            Quantity::from("120.000000"),
            Quantity::from("100.000000"),
            Quantity::from("20.000000"),
            Price::from("0.5000"),
        ));
        let state = Arc::new(Mutex::new(state));
        let tracker = Arc::new(OrderFillTrackerMap::new());
        let settlement = SettlementRegistry::new(AccountId::from("POLY-001"));
        let (emitter, _receiver) = test_emitter();

        let promoted = confirm_modify_replacement(
            &order,
            new_id,
            &emitter,
            nautilus_core::time::get_atomic_clock_realtime(),
            &tracker,
            &settlement,
            &registry,
            &state,
        );
        tracker.record_fill(&new_id, Quantity::from("100.000058"));
        let bumped = tracker.buy_overfill_bump(&new_id);

        assert!(promoted);
        assert_eq!(bumped, Some(Quantity::from("120.000058")));
    }

    // Returns an order of 10 whose first venue order filled 3 and had 1 more voided without
    // reopening
    fn order_with_prior_leg_void(
        client_order_id: &str,
        instrument: &InstrumentAny,
        account_id: AccountId,
        venue_order_id: VenueOrderId,
    ) -> OrderAny {
        let mut order = test_limit_order_with(
            client_order_id,
            instrument.id(),
            Quantity::from("10.000000"),
            Price::new(0.50, 4),
            TimeInForce::Gtc,
        );
        let submitted = TestOrderEventStubs::submitted(&order, account_id);
        order.apply(submitted).unwrap();
        let accepted = TestOrderEventStubs::accepted(&order, account_id, venue_order_id);
        order.apply(accepted).unwrap();
        let mut last_fill = None;

        for (trade_id, quantity) in [("trade-kept", "3.000000"), ("trade-failed", "1.000000")] {
            let filled = TestOrderEventStubs::filled(
                &order,
                instrument,
                Some(TradeId::from(trade_id)),
                None,
                Some(Price::new(0.50, 4)),
                Some(Quantity::from(quantity)),
                None,
                None,
                None,
                Some(account_id),
            );
            order.apply(filled.clone()).unwrap();
            last_fill = Some(filled);
        }

        let Some(OrderEventAny::Filled(fill)) = last_fill else {
            panic!("expected the failed trade's fill");
        };

        let voided = OrderFillVoidedSpec::builder()
            .trader_id(fill.trader_id)
            .strategy_id(fill.strategy_id)
            .instrument_id(fill.instrument_id)
            .client_order_id(fill.client_order_id)
            .venue_order_id(fill.venue_order_id)
            .account_id(fill.account_id)
            .trade_id(fill.trade_id)
            .voided_qty(fill.last_qty)
            .order_side(fill.order_side)
            .order_type(fill.order_type)
            .last_px(fill.last_px)
            .currency(fill.currency)
            .liquidity_side(fill.liquidity_side)
            .maybe_position_id(fill.position_id)
            .build();
        order.apply(OrderEventAny::FillVoided(voided)).unwrap();
        assert_eq!(order.filled_qty(), Quantity::from("3.000000"));
        assert_eq!(order.non_reopened_voided_qty(), Quantity::from("1.000000"));
        order
    }

    // The first venue order filled 3 and had 1 more voided without reopening, so a modify to 12
    // leaves 8 to the replacement. When the replacement ends with only dust unfilled, the terminal
    // update closes the order at its filled quantity, without the voided 1.
    #[rstest]
    fn test_confirm_modify_replacement_dust_terminal_after_prior_void_closes_order() {
        let instrument = test_instrument();
        let account_id = AccountId::from("POLY-001");
        let old_id = VenueOrderId::from("V-VOID-OLD");
        let new_id = VenueOrderId::from("V-VOID-NEW");
        let mut order = order_with_prior_leg_void("O-VOID-DUST", &instrument, account_id, old_id);

        let registry = OrderContextRegistry::default();
        registry.register_context(old_id, OrderContext::from(&order));
        registry.mark_accepted(old_id);
        let mut state = WsDispatchState::default();
        assert!(state.begin_modify(order.client_order_id(), old_id, instrument.id(), None));
        assert!(state.set_modify_replacement(
            order.client_order_id(),
            new_id,
            Quantity::from("12.000000"),
            Quantity::from("8.000000"),
            Quantity::from("3.000000"),
            Price::from("0.5000"),
        ));
        let state = Arc::new(Mutex::new(state));
        let tracker = Arc::new(OrderFillTrackerMap::new());
        tracker.buffer_fill_for_test(
            new_id,
            test_fill_report(
                instrument.id(),
                new_id,
                Quantity::from("7.999990"),
                UnixNanos::from(900_u64),
            ),
        );
        tracker.buffer_report_for_test(
            new_id,
            OrderStatusReport::new(
                account_id,
                instrument.id(),
                Some(order.client_order_id()),
                new_id,
                OrderSide::Buy.into(),
                OrderType::Limit,
                TimeInForce::Gtc,
                OrderStatus::Filled,
                Quantity::from("8.000000"),
                Quantity::from("7.999990"),
                UnixNanos::from(1_000_u64),
                UnixNanos::from(1_000_u64),
                UnixNanos::from(1_000_u64),
                None,
            ),
        );
        let settlement = SettlementRegistry::new(account_id);
        let (emitter, mut receiver) = test_emitter();

        assert!(confirm_modify_replacement(
            &order,
            new_id,
            &emitter,
            nautilus_core::time::get_atomic_clock_realtime(),
            &tracker,
            &settlement,
            &registry,
            &state,
        ));

        let mut last_quantity = None;

        while let Ok(event) = receiver.try_recv() {
            if let ExecutionEvent::Order(event) = event {
                if let OrderEventAny::Updated(updated) = &event {
                    last_quantity = Some(updated.quantity);
                }

                order.apply(event).unwrap();
            }
        }

        assert_eq!(last_quantity, Some(Quantity::from("10.999990")));
        assert_eq!(order.filled_qty(), Quantity::from("10.999990"));
        assert_eq!(order.status(), OrderStatus::Filled);
    }

    // As above, with the replacement's fill and terminal status arriving over the WebSocket after
    // its submit response or its own first WebSocket message promotes it
    #[rstest]
    fn test_ws_dust_terminal_after_prior_void_closes_replacement_order(
        #[values(false, true)] promoted_over_ws: bool,
    ) {
        let mut instrument = test_instrument();
        let asset_id = instrument.id().symbol.inner();
        let account_id = AccountId::from("POLY-001");
        let old_id = VenueOrderId::from("V-WS-VOID-OLD");
        let new_id = VenueOrderId::from("V-WS-VOID-NEW");
        let mut order =
            order_with_prior_leg_void("O-WS-VOID-DUST", &instrument, account_id, old_id);
        let registry = OrderContextRegistry::default();
        registry.register_context(old_id, OrderContext::from(&order));
        registry.mark_accepted(old_id);
        let mut state = WsDispatchState::default();
        assert!(state.begin_modify(order.client_order_id(), old_id, instrument.id(), None));
        assert!(state.set_modify_replacement(
            order.client_order_id(),
            new_id,
            Quantity::from("12.000000"),
            Quantity::from("8.000000"),
            Quantity::from("3.000000"),
            Price::from("0.5000"),
        ));
        let state = Arc::new(Mutex::new(state));
        let trade = test_taker_trade(asset_id, new_id, "7.999990", "0.50");
        bind_instrument_to_user_trade(&mut instrument, &trade);
        let mut ws_order: PolymarketUserOrder = load("ws_user_order_matched.json");
        ws_order.id = new_id.to_string();
        ws_order.asset_id = asset_id;
        ws_order.original_size = "8.000000".to_string();
        ws_order.size_matched = "7.999990".to_string();
        ws_order.associate_trades = Some(vec![trade.id.clone()]);
        let token_instruments = AtomicMap::new();
        token_instruments.insert(asset_id, Arc::new(instrument));
        let tracker = Arc::new(OrderFillTrackerMap::new());
        let settlement = SettlementRegistry::new(account_id);
        settlement.mark_live();
        settlement.note_order_submitted(new_id);
        let pending_submits = PendingSubmitTracker::default();
        let (emitter, mut receiver) = test_emitter();

        if !promoted_over_ws {
            assert!(confirm_modify_replacement(
                &order,
                new_id,
                &emitter,
                nautilus_core::time::get_atomic_clock_realtime(),
                &tracker,
                &settlement,
                &registry,
                &state,
            ));
        }

        let ctx = WsDispatchContext {
            signer_type: crate::common::enums::PolymarketSignerType::Owner,
            token_instruments: &token_instruments,
            fill_tracker: &tracker,
            settlement: &settlement,
            pending_submits: &pending_submits,
            order_contexts: &registry,
            emitter: &emitter,
            account_id,
            clock: nautilus_core::time::get_atomic_clock_realtime(),
            user_address: "0xtest",
            user_api_key: "00000000-0000-0000-0000-000000000001",
        };

        let mut state = state.lock();
        dispatch_user_message(&UserWsMessage::Order(ws_order), &ctx, &mut state);
        dispatch_user_message(&UserWsMessage::Trade(trade), &ctx, &mut state);

        let mut last_update = None;

        while let Ok(event) = receiver.try_recv() {
            if let ExecutionEvent::Order(event) = event {
                if let OrderEventAny::Updated(updated) = &event {
                    last_update = Some((updated.quantity, updated.reconciliation));
                }

                order.apply(event).unwrap();
            }
        }

        assert_eq!(last_update, Some((Quantity::from("10.999990"), true)));
        assert_eq!(order.filled_qty(), Quantity::from("10.999990"));
        assert_eq!(order.status(), OrderStatus::Filled);
    }

    #[rstest]
    #[case::http_first(true)]
    #[case::ws_first(false)]
    fn test_modify_replacement_confirmation_sources_emit_once_before_buffered_activity(
        #[case] http_first: bool,
        #[values(OrderSide::Buy, OrderSide::Sell)] order_side: OrderSide,
    ) {
        let instrument = test_instrument();
        let order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(TraderId::from("TESTER-001"))
            .strategy_id(StrategyId::from("S-PROMOTION"))
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("O-PROMOTION"))
            .side(order_side)
            .quantity(Quantity::from("10.00"))
            .price(Price::from("0.4321"))
            .time_in_force(TimeInForce::Gtc)
            .post_only(true)
            .build();
        let old_id = VenueOrderId::from("V-PROMOTION-OLD");
        let new_id = VenueOrderId::from("V-PROMOTION-NEW");
        let account_id = AccountId::from("POLY-001");
        let quantity = Quantity::from("12.34");
        let leg_qty = Quantity::from("8.76");
        let prior_filled = Quantity::from("2.13");
        let price = Price::from("0.6789");
        let local_ts = UnixNanos::from(1_700_000_000_999_000_000);
        let ws_ts = UnixNanos::from(1_700_000_000_123_000_000);
        let fill_ts = UnixNanos::from(1_700_000_000_089_000_000);
        let cancel_ts = UnixNanos::from(1_700_000_000_456_000_000);
        let clock = Box::leak(Box::new(AtomicTime::new(false, local_ts)));

        let mut emitter = ExecutionEventEmitter::new(
            clock,
            order.trader_id(),
            account_id,
            AccountType::Cash,
            Some(Currency::pUSD()),
        );

        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        emitter.set_sender(sender);

        let original = OrderContext {
            is_post_only: false,
            ..OrderContext::from(&order)
        };

        let registry = OrderContextRegistry::default();
        registry.register_context(old_id, original);
        registry.mark_accepted(old_id);
        let mut state = WsDispatchState::default();
        assert!(state.begin_modify(order.client_order_id(), old_id, instrument.id(), None));
        assert!(state.set_modify_replacement(
            order.client_order_id(),
            new_id,
            quantity,
            leg_qty,
            prior_filled,
            price,
        ));
        let state = Arc::new(Mutex::new(state));
        let tracker = Arc::new(OrderFillTrackerMap::new());
        tracker.restore_order(
            old_id,
            order.quantity(),
            Quantity::zero(2),
            Quantity::zero(2),
            prior_filled,
            order_side,
        );
        let mut buffered_fill =
            test_fill_report(instrument.id(), new_id, Quantity::from("1.23"), fill_ts);
        buffered_fill.order_side = order_side;
        buffered_fill.last_px = Price::from("0.6543");
        buffered_fill.commission = Money::from("0.012345 pUSD");
        buffered_fill.ts_init = UnixNanos::from(1_700_000_000_091_000_000);
        tracker.buffer_fill_for_test(new_id, buffered_fill.clone());
        tracker.buffer_report_for_test(
            new_id,
            OrderStatusReport::new(
                account_id,
                instrument.id(),
                Some(order.client_order_id()),
                new_id,
                Some(order_side),
                OrderType::Limit,
                TimeInForce::Gtc,
                OrderStatus::Canceled,
                leg_qty,
                buffered_fill.last_qty,
                ws_ts,
                cancel_ts,
                local_ts,
                None,
            ),
        );
        let settlement = SettlementRegistry::new(account_id);
        let pending_submits = PendingSubmitTracker::default();
        let token_instruments = AtomicMap::new();
        let mut replacement: PolymarketUserOrder = load("ws_user_order_placement.json");
        token_instruments.insert(replacement.asset_id, Arc::new(instrument.clone()));
        replacement.id = new_id.to_string();
        replacement.side = PolymarketOrderSide::from(order_side);
        replacement.original_size = leg_qty.to_string();
        replacement.price = price.to_string();
        replacement.timestamp = (ws_ts.as_u64() / 1_000_000).to_string();
        let message = UserWsMessage::Order(replacement);

        let ctx = WsDispatchContext {
            signer_type: crate::common::enums::PolymarketSignerType::Owner,
            token_instruments: &token_instruments,
            fill_tracker: &tracker,
            settlement: &settlement,
            pending_submits: &pending_submits,
            order_contexts: &registry,
            emitter: &emitter,
            account_id,
            clock,
            user_address: "0xtest",
            user_api_key: "test-key",
        };

        for (index, from_http) in [http_first, !http_first, http_first, !http_first]
            .into_iter()
            .enumerate()
        {
            if index > 0 {
                clock.set_time(UnixNanos::from(local_ts.as_u64() + 1_000_000_000));
            }

            if from_http {
                assert_eq!(
                    confirm_modify_replacement(
                        &order,
                        new_id,
                        &emitter,
                        clock,
                        &tracker,
                        &settlement,
                        &registry,
                        &state,
                    ),
                    index == 0,
                );
            } else {
                dispatch_user_message(&message, &ctx, &mut state.lock());
            }
        }

        let mut events = Vec::new();
        while let Ok(event) = receiver.try_recv() {
            events.push(event);
        }

        assert_eq!(events.len(), 3);

        let ExecutionEvent::Order(OrderEventAny::Updated(updated)) = &events[0] else {
            panic!(
                "expected promotion before buffered activity, was {:?}",
                events[0]
            );
        };

        assert_eq!(
            *updated,
            OrderUpdated::new(
                order.trader_id(),
                order.strategy_id(),
                instrument.id(),
                order.client_order_id(),
                quantity,
                updated.event_id,
                if http_first { local_ts } else { ws_ts },
                local_ts,
                false,
                Some(new_id),
                Some(account_id),
                Some(price),
                None,
                None,
                false,
                None,
            ),
        );

        let ExecutionEvent::Order(OrderEventAny::Filled(fill)) = &events[1] else {
            panic!(
                "expected buffered fill before cancellation, was {:?}",
                events[1]
            );
        };

        assert_eq!(
            *fill,
            OrderFilled::new(
                order.trader_id(),
                order.strategy_id(),
                instrument.id(),
                order.client_order_id(),
                new_id,
                account_id,
                buffered_fill.trade_id,
                order_side,
                OrderType::Limit,
                buffered_fill.last_qty,
                buffered_fill.last_px,
                Currency::pUSD(),
                LiquiditySide::Taker,
                fill.event_id,
                fill_ts,
                if http_first {
                    local_ts
                } else {
                    buffered_fill.ts_init
                },
                false,
                None,
                Some(buffered_fill.commission),
                None,
                None,
            ),
        );

        let ExecutionEvent::Order(OrderEventAny::Canceled(canceled)) = &events[2] else {
            panic!("expected buffered cancellation, was {:?}", events[2]);
        };

        assert_eq!(
            *canceled,
            OrderCanceled::new(
                order.trader_id(),
                order.strategy_id(),
                instrument.id(),
                order.client_order_id(),
                canceled.event_id,
                cancel_ts,
                local_ts,
                false,
                Some(new_id),
                Some(account_id),
                None,
                None,
            ),
        );
        assert_eq!(registry.get(&old_id), Some(original));
        assert_eq!(
            registry.get(&new_id),
            Some(OrderContext {
                quantity,
                price: Some(price),
                ..if http_first {
                    OrderContext::from(&order)
                } else {
                    original
                }
            }),
        );
        assert_eq!(
            registry.venue_order_id(&order.client_order_id()),
            Some(new_id)
        );
        assert!(!registry.mark_accepted(new_id));
        assert!(!state.lock().is_modifying(&order.client_order_id()));
        assert!(state.lock().suppress_modify_cancel_reemit(old_id));
        assert_eq!(tracker.submitted_qty(&new_id), Some(leg_qty));
        assert_eq!(tracker.prior_filled(&new_id), Some(prior_filled));
        assert_eq!(
            tracker.get_cumulative_filled(&new_id),
            Some(buffered_fill.last_qty)
        );
        assert_eq!(tracker.get_cumulative_filled(&old_id), Some(prior_filled));

        tracker.record_fill(&new_id, leg_qty);
        assert_eq!(
            tracker.buy_overfill_bump(&new_id),
            (order_side == OrderSide::Buy).then_some(quantity + buffered_fill.last_qty),
        );
    }

    #[rstest]
    fn test_confirm_modify_replacement_preserves_shared_context(
        #[values(None, Some(false), Some(true))] late_submit_success: Option<bool>,
    ) {
        let instrument = test_instrument();
        let order = test_limit_order("O-CONTEXT-REPLACE", instrument.id());
        let old_id = VenueOrderId::from("V-CONTEXT-OLD");
        let new_id = VenueOrderId::from("V-CONTEXT-NEW");
        let original = OrderContext::from(&order);
        let registry = OrderContextRegistry::default();
        registry.register_context(old_id, original);
        registry.mark_accepted(old_id);
        let quantity = Quantity::from("12.34");
        let price = Price::from("0.6789");
        let mut state = WsDispatchState::default();
        assert!(state.begin_modify(order.client_order_id(), old_id, instrument.id(), None));
        assert!(state.set_modify_replacement(
            order.client_order_id(),
            new_id,
            quantity,
            Quantity::from("9.87"),
            quantity - Quantity::from("9.87"),
            price,
        ));
        let state = Arc::new(Mutex::new(state));
        let tracker = Arc::new(OrderFillTrackerMap::new());
        let settlement = SettlementRegistry::new(AccountId::from("POLY-001"));
        let (emitter, mut receiver) = test_emitter();

        let promoted = confirm_modify_replacement(
            &order,
            new_id,
            &emitter,
            nautilus_core::time::get_atomic_clock_realtime(),
            &tracker,
            &settlement,
            &registry,
            &state,
        );

        assert!(matches!(
            receiver.try_recv(),
            Ok(ExecutionEvent::Order(OrderEventAny::Updated(_)))
        ));
        let pending_cancels = PendingCancelTracker::default();
        let clock = nautilus_core::time::get_atomic_clock_realtime();

        let deferred = match late_submit_success {
            Some(true) => handle_order_response(
                successful_order_response(old_id, Some(OrderResponseStatus::Live)),
                &order,
                old_id,
                &emitter,
                clock,
                &tracker,
                &settlement,
                &registry,
                &state,
                &pending_cancels,
                None,
            ),
            Some(false) => handle_unknown_submit_result(
                &order,
                old_id,
                "submit response timed out after replacement",
                None,
                &emitter,
                clock,
                &tracker,
                &settlement,
                &registry,
                &state,
                &PendingSubmitTracker::default(),
                &pending_cancels,
                None,
            ),
            None => None,
        };

        assert!(promoted);
        assert!(deferred.is_none());
        assert!(receiver.try_recv().is_err());
        assert_eq!(registry.get(&old_id), Some(original));
        assert_eq!(
            registry.get(&new_id),
            Some(OrderContext {
                quantity,
                price: Some(price),
                ..original
            })
        );
        assert_eq!(
            registry.venue_order_id(&order.client_order_id()),
            Some(new_id)
        );
        assert!(!registry.mark_accepted(new_id));
    }

    #[rstest]
    #[case::constructed_live(Some(OrderResponseStatus::Live), true, true)]
    #[case::constructed_matched(Some(OrderResponseStatus::Matched), true, false)]
    #[case::delayed(Some(OrderResponseStatus::Delayed), false, true)]
    #[case::constructed_unmatched(Some(OrderResponseStatus::Unmatched), true, true)]
    #[case::constructed_absent(None, true, true)]
    fn test_order_response_decision(
        #[case] status: Option<OrderResponseStatus>,
        #[case] expected_accept: bool,
        #[case] expected_check_fok: bool,
    ) {
        let decision = order_response_decision(status);

        assert_eq!(decision.emit_accepted, expected_accept);
        assert_eq!(decision.poll_fok, expected_check_fok);
    }

    #[rstest]
    #[case::absent_status(true, Some("0xfok"), None, TimeInForce::Fok, Some("0xfok"))]
    #[case::matched(
        true,
        Some("0xfok"),
        Some(OrderResponseStatus::Matched),
        TimeInForce::Fok,
        None
    )]
    #[case::failed(false, Some("0xfok"), None, TimeInForce::Fok, None)]
    #[case::empty_id(true, Some(""), None, TimeInForce::Fok, None)]
    #[case::whitespace_id(true, Some(" \t"), None, TimeInForce::Fok, None)]
    #[case::non_ascii_id(true, Some("é"), None, TimeInForce::Fok, None)]
    #[case::non_fok(true, Some("0xgtc"), None, TimeInForce::Gtc, None)]
    fn test_fok_check_order_id(
        #[case] success: bool,
        #[case] order_id: Option<&str>,
        #[case] status: Option<OrderResponseStatus>,
        #[case] time_in_force: TimeInForce,
        #[case] expected: Option<&str>,
    ) {
        let mut response = successful_order_response(VenueOrderId::from("0xunused"), status);
        response.success = success;
        response.order_id = order_id.map(ToString::to_string);

        assert_eq!(
            fok_check_order_id(&response, time_in_force).as_deref(),
            expected,
        );
    }

    #[rstest]
    fn test_fok_unfilled_error_skips_check() {
        let mut response = successful_order_response(VenueOrderId::from("0xfok"), None);
        response.error_msg = Some(
            "order couldn't be fully filled. FOK orders are fully filled or killed.".to_string(),
        );

        assert_eq!(fok_check_order_id(&response, TimeInForce::Fok), None);
    }

    #[rstest]
    #[case::market_buy_fok(OrderType::Market, OrderSide::Buy, false, TimeInForce::Fok)]
    #[case::market_buy_fak(OrderType::Market, OrderSide::Buy, false, TimeInForce::Ioc)]
    #[case::quote_market_buy(OrderType::Market, OrderSide::Buy, true, TimeInForce::Fok)]
    #[case::market_sell(OrderType::Market, OrderSide::Sell, false, TimeInForce::Fok)]
    #[case::quote_limit_buy(OrderType::Limit, OrderSide::Buy, true, TimeInForce::Fok)]
    fn test_handle_fok_rest_status_skips_unsafe_filled_report(
        #[case] order_type: OrderType,
        #[case] side: OrderSide,
        #[case] quote_quantity: bool,
        #[case] time_in_force: TimeInForce,
    ) {
        let instrument = test_instrument();
        let quantity = Quantity::from("23.45");
        let mut order = OrderTestBuilder::new(order_type)
            .instrument_id(instrument.id())
            .side(side)
            .quantity(quantity)
            .price(Price::from("0.40"))
            .quote_quantity(quote_quantity)
            .time_in_force(time_in_force)
            .build();
        order
            .apply(TestOrderEventStubs::submitted(
                &order,
                AccountId::from("POLY-001"),
            ))
            .unwrap();
        let mut venue_order: PolymarketOpenOrder = load("http_open_order.json");
        venue_order.status = PolymarketOrderStatus::Matched;
        venue_order.original_size = Decimal::new(2_346, 2);
        venue_order.size_matched = venue_order.original_size;
        let venue_order_id = VenueOrderId::from(venue_order.id.as_str());
        let fill_tracker = OrderFillTrackerMap::new();
        let order_contexts = OrderContextRegistry::default();
        let ws_dispatch_state = Mutex::new(WsDispatchState::default());
        let (emitter, mut receiver) = test_emitter();

        let ctx = FokRestStatusContext {
            order: &order,
            fill_tracker: &fill_tracker,
            order_contexts: &order_contexts,
            ws_dispatch_state: &ws_dispatch_state,
            emitter: &emitter,
            account_id: AccountId::from("POLY-001"),
            size_precision: instrument.size_precision(),
            price_precision: instrument.price_precision(),
            clock: nautilus_core::time::get_atomic_clock_realtime(),
            causation_id: None,
        };

        handle_fok_rest_status(&venue_order, venue_order_id, &ctx);

        let ExecutionEvent::Order(OrderEventAny::Accepted(accepted)) = receiver.try_recv().unwrap()
        else {
            panic!("expected accepted event");
        };

        order.apply(OrderEventAny::Accepted(accepted)).unwrap();

        assert!(receiver.try_recv().is_err());
        assert_eq!(order.status(), OrderStatus::Accepted);
        assert_eq!(order.quantity(), quantity);
        assert_eq!(
            order.price(),
            (order_type == OrderType::Limit).then(|| Price::from("0.40"))
        );
        assert_eq!(order.venue_order_id(), Some(venue_order_id));
        assert_eq!(order.is_quote_quantity(), quote_quantity);
    }

    #[rstest]
    fn test_handle_fok_rest_status_sends_base_limit_filled_report() {
        let instrument = test_instrument();
        let order = test_fractional_fok_limit_order(instrument.id());
        let mut venue_order: PolymarketOpenOrder = load("http_open_order.json");
        venue_order.status = PolymarketOrderStatus::Matched;
        venue_order.original_size = order.quantity().as_decimal();
        venue_order.size_matched = venue_order.original_size;
        venue_order.price = Decimal::new(40, 2);
        let venue_order_id = VenueOrderId::from(venue_order.id.as_str());
        let fill_tracker = OrderFillTrackerMap::new();
        let order_contexts = OrderContextRegistry::default();
        let ws_dispatch_state = Mutex::new(WsDispatchState::default());
        let (emitter, mut receiver) = test_emitter();

        let ctx = FokRestStatusContext {
            order: &order,
            fill_tracker: &fill_tracker,
            order_contexts: &order_contexts,
            ws_dispatch_state: &ws_dispatch_state,
            emitter: &emitter,
            account_id: AccountId::from("POLY-001"),
            size_precision: instrument.size_precision(),
            price_precision: instrument.price_precision(),
            clock: nautilus_core::time::get_atomic_clock_realtime(),
            causation_id: None,
        };

        handle_fok_rest_status(&venue_order, venue_order_id, &ctx);

        assert!(matches!(
            receiver.try_recv().unwrap(),
            ExecutionEvent::Order(OrderEventAny::Accepted(_))
        ));

        let ExecutionEvent::Report(ExecutionReport::Order(report)) = receiver.try_recv().unwrap()
        else {
            panic!("expected order status report");
        };

        assert_eq!(report.account_id, ctx.account_id);
        assert_eq!(report.instrument_id, order.instrument_id());
        assert_eq!(report.client_order_id, Some(order.client_order_id()));
        assert_eq!(report.venue_order_id, venue_order_id);
        assert_eq!(report.order_side, Some(OrderSide::Buy));
        assert_eq!(report.order_type, OrderType::Limit);
        assert_eq!(report.time_in_force, TimeInForce::Fok);
        assert_eq!(report.order_status, OrderStatus::Filled);
        assert_eq!(report.quantity, Quantity::from("23.45"));
        assert_eq!(
            report.filled_qty,
            Quantity::zero(instrument.size_precision())
        );
        assert_eq!(report.price, Some(Price::from("0.40")));
        assert!(receiver.try_recv().is_err());
    }

    #[rstest]
    #[case::rejected(PolymarketOrderStatus::Invalid, OrderStatus::Rejected, 1)]
    #[case::canceled(PolymarketOrderStatus::Canceled, OrderStatus::Canceled, 2)]
    #[case::expired(PolymarketOrderStatus::CanceledMarketResolved, OrderStatus::Expired, 2)]
    #[case::filled(PolymarketOrderStatus::Matched, OrderStatus::Accepted, 1)]
    fn test_handle_fok_rest_status_unrepresentable_price(
        #[case] status: PolymarketOrderStatus,
        #[case] expected_status: OrderStatus,
        #[case] expected_event_count: usize,
        #[values(OrderType::Limit, OrderType::Market)] order_type: OrderType,
    ) {
        let instrument = test_instrument();
        let mut order = OrderTestBuilder::new(order_type)
            .instrument_id(instrument.id())
            .quantity(Quantity::from("23.45"))
            .price(Price::from("0.40"))
            .time_in_force(TimeInForce::Fok)
            .build();
        order
            .apply(TestOrderEventStubs::submitted(
                &order,
                AccountId::from("POLY-001"),
            ))
            .unwrap();
        let mut venue_order: PolymarketOpenOrder = load("http_open_order.json");
        venue_order.status = status;
        venue_order.original_size = order.quantity().as_decimal();
        venue_order.size_matched = Decimal::ZERO;
        venue_order.price = Decimal::MAX;
        let venue_order_id = VenueOrderId::from(venue_order.id.as_str());
        let fill_tracker = OrderFillTrackerMap::new();
        let order_contexts = OrderContextRegistry::default();
        let ws_dispatch_state = Mutex::new(WsDispatchState::default());
        let (emitter, mut receiver) = test_emitter();

        let ctx = FokRestStatusContext {
            order: &order,
            fill_tracker: &fill_tracker,
            order_contexts: &order_contexts,
            ws_dispatch_state: &ws_dispatch_state,
            emitter: &emitter,
            account_id: AccountId::from("POLY-001"),
            size_precision: instrument.size_precision(),
            price_precision: instrument.price_precision(),
            clock: nautilus_core::time::get_atomic_clock_realtime(),
            causation_id: None,
        };

        handle_fok_rest_status(&venue_order, venue_order_id, &ctx);

        let mut event_count = 0;

        while let Ok(event) = receiver.try_recv() {
            let ExecutionEvent::Order(event) = event else {
                panic!("invalid numeric values must not produce a status report");
            };

            order.apply(event).unwrap();
            event_count += 1;
        }

        assert_eq!(order.status(), expected_status);
        assert_eq!(event_count, expected_event_count);
        assert_eq!(order.quantity(), Quantity::from("23.45"));
    }

    #[rstest]
    fn test_handle_fok_rest_status_rejects_contradictory_signed_quantity() {
        let instrument = test_instrument();
        let order = test_fractional_fok_limit_order(instrument.id());
        let mut venue_order: PolymarketOpenOrder = load("http_open_order.json");
        venue_order.id = "test-limit-fok-quantity-mismatch".to_string();
        venue_order.status = PolymarketOrderStatus::Matched;
        venue_order.original_size = Decimal::new(2_346, 2);
        venue_order.size_matched = Decimal::new(2_346, 2);
        let venue_order_id = VenueOrderId::from(venue_order.id.as_str());
        let fill_tracker = OrderFillTrackerMap::new();
        let order_contexts = OrderContextRegistry::default();
        let ws_dispatch_state = Mutex::new(WsDispatchState::default());
        let (emitter, mut receiver) = test_emitter();

        let ctx = FokRestStatusContext {
            order: &order,
            fill_tracker: &fill_tracker,
            order_contexts: &order_contexts,
            ws_dispatch_state: &ws_dispatch_state,
            emitter: &emitter,
            account_id: AccountId::from("POLY-001"),
            size_precision: instrument.size_precision(),
            price_precision: instrument.price_precision(),
            clock: nautilus_core::time::get_atomic_clock_realtime(),
            causation_id: None,
        };

        handle_fok_rest_status(&venue_order, venue_order_id, &ctx);

        assert!(receiver.try_recv().is_err());
        assert!(
            order_contexts.mark_accepted(venue_order_id),
            "handler must not have marked the order accepted"
        );
    }

    #[rstest]
    #[case::constructed_live(Some(OrderResponseStatus::Live))]
    #[case::constructed_matched(Some(OrderResponseStatus::Matched))]
    #[case::constructed_unmatched(Some(OrderResponseStatus::Unmatched))]
    #[case::constructed_absent(None)]
    fn test_accepting_order_response_status_emits_accepted(
        #[case] status: Option<OrderResponseStatus>,
    ) {
        let instrument = test_instrument();
        let mut order = test_limit_order("O-CONFIRMED", instrument.id());
        order
            .apply(TestOrderEventStubs::submitted(
                &order,
                AccountId::from("POLY-001"),
            ))
            .unwrap();
        let venue_order_id = VenueOrderId::from("0xconfirmed");
        let (emitter, mut receiver) = test_emitter();
        let fill_tracker = Arc::new(OrderFillTrackerMap::new());
        let settlement = SettlementRegistry::new(AccountId::from("POLY-001"));
        let order_contexts = OrderContextRegistry::default();
        let pending_cancels = PendingCancelTracker::default();

        let deferred = handle_order_response(
            successful_order_response(venue_order_id, status),
            &order,
            venue_order_id,
            &emitter,
            nautilus_core::time::get_atomic_clock_realtime(),
            &fill_tracker,
            &settlement,
            &order_contexts,
            &Mutex::default(),
            &pending_cancels,
            None,
        );

        let accepted = match receiver.try_recv().expect("expected accepted event") {
            ExecutionEvent::Order(event @ OrderEventAny::Accepted(_)) => {
                let OrderEventAny::Accepted(accepted) = &event else {
                    unreachable!()
                };

                assert_eq!(accepted.client_order_id, order.client_order_id());
                assert_eq!(accepted.venue_order_id, venue_order_id);
                event
            }
            other => panic!("expected accepted event, was {other:?}"),
        };

        order.apply(accepted).unwrap();

        assert!(deferred.is_none());
        assert!(order_contexts.get(&venue_order_id).is_some());
        assert!(fill_tracker.contains(&venue_order_id));
        assert_eq!(order.status(), OrderStatus::Accepted);
        assert!(receiver.try_recv().is_err());
    }

    #[rstest]
    fn test_captured_delayed_response_stays_submitted_and_registers_tracking() {
        let instrument = test_instrument();
        let mut order = test_limit_order("O-DELAYED", instrument.id());
        order
            .apply(TestOrderEventStubs::submitted(
                &order,
                AccountId::from("POLY-001"),
            ))
            .unwrap();
        let response: OrderResponse = load("http_order_response_ok.json");
        let venue_order_id = VenueOrderId::from(
            response
                .order_id
                .as_deref()
                .expect("captured response should include order ID"),
        );
        let (emitter, mut receiver) = test_emitter();
        let fill_tracker = Arc::new(OrderFillTrackerMap::new());
        let settlement = SettlementRegistry::new(AccountId::from("POLY-001"));
        let order_contexts = OrderContextRegistry::default();
        let pending_cancels = PendingCancelTracker::default();

        let deferred = handle_order_response(
            response,
            &order,
            venue_order_id,
            &emitter,
            nautilus_core::time::get_atomic_clock_realtime(),
            &fill_tracker,
            &settlement,
            &order_contexts,
            &Mutex::default(),
            &pending_cancels,
            None,
        );

        assert!(deferred.is_none());
        assert!(order_contexts.get(&venue_order_id).is_some());
        assert!(fill_tracker.contains(&venue_order_id));
        assert_eq!(order.status(), OrderStatus::Submitted);
        assert!(receiver.try_recv().is_err());
    }

    #[rstest]
    fn test_captured_delayed_response_preserves_deferred_cancel() {
        let instrument = test_instrument();
        let order = test_limit_order("O-DELAYED-CANCEL", instrument.id());
        let response: OrderResponse = load("http_order_response_ok.json");
        let venue_order_id = VenueOrderId::from(
            response
                .order_id
                .as_deref()
                .expect("captured response should include order ID"),
        );
        let (emitter, mut receiver) = test_emitter();
        let fill_tracker = Arc::new(OrderFillTrackerMap::new());
        let settlement = SettlementRegistry::new(AccountId::from("POLY-001"));
        let order_contexts = OrderContextRegistry::default();
        let pending_cancels = PendingCancelTracker::default();
        pending_cancels.insert(order.client_order_id(), None);

        let deferred = handle_order_response(
            response,
            &order,
            venue_order_id,
            &emitter,
            nautilus_core::time::get_atomic_clock_realtime(),
            &fill_tracker,
            &settlement,
            &order_contexts,
            &Mutex::default(),
            &pending_cancels,
            None,
        );

        assert_eq!(deferred, Some(venue_order_id));
        assert!(order_contexts.get(&venue_order_id).is_some());
        assert!(fill_tracker.contains(&venue_order_id));
        assert!(receiver.try_recv().is_err());
    }

    #[rstest]
    fn test_captured_batch_delayed_responses_register_each_leg_without_accepting() {
        let instrument = test_instrument();
        let responses: Vec<OrderResponse> = load("http_batch_order_response.json");
        let (emitter, mut receiver) = test_emitter();
        let fill_tracker = Arc::new(OrderFillTrackerMap::new());
        let settlement = SettlementRegistry::new(AccountId::from("POLY-001"));
        let order_contexts = OrderContextRegistry::default();
        let pending_cancels = PendingCancelTracker::default();

        for (index, response) in responses.into_iter().enumerate() {
            let mut order = test_limit_order(&format!("O-BATCH-{index}"), instrument.id());
            order
                .apply(TestOrderEventStubs::submitted(
                    &order,
                    AccountId::from("POLY-001"),
                ))
                .unwrap();
            let venue_order_id = VenueOrderId::from(
                response
                    .order_id
                    .as_deref()
                    .expect("captured batch leg should include order ID"),
            );

            let deferred = handle_order_response(
                response,
                &order,
                venue_order_id,
                &emitter,
                nautilus_core::time::get_atomic_clock_realtime(),
                &fill_tracker,
                &settlement,
                &order_contexts,
                &Mutex::default(),
                &pending_cancels,
                None,
            );

            assert!(deferred.is_none());
            assert!(order_contexts.get(&venue_order_id).is_some());
            assert!(fill_tracker.contains(&venue_order_id));
            assert_eq!(order.status(), OrderStatus::Submitted);
        }

        assert!(receiver.try_recv().is_err());
    }

    #[rstest]
    fn test_market_sell_submission_uses_signed_wire_quantity() {
        let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
        let mut order = OrderAny::Market(MarketOrder::new(
            TraderId::from("TESTER-001"),
            StrategyId::from("S-001"),
            instrument_id,
            ClientOrderId::from("O-MARKET-SELL"),
            OrderSide::Sell,
            Quantity::from("5.208000"),
            TimeInForce::Fok,
            UUID4::new(),
            UnixNanos::default(),
            false,
            false,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        ));
        let (emitter, mut receiver) = test_emitter();
        let venue_order_id = VenueOrderId::from("0xmarket-sell");
        let fill_tracker = Arc::new(OrderFillTrackerMap::new());
        let settlement = SettlementRegistry::new(AccountId::from("POLY-001"));
        let order_contexts = OrderContextRegistry::default();
        let pending_cancels = PendingCancelTracker::default();

        emitter.emit_order_submitted(&order, None);
        emit_market_order_quantity_update(
            &mut order,
            Decimal::new(5_200_000, 6),
            true,
            6,
            &emitter,
            nautilus_core::time::get_atomic_clock_realtime(),
            None,
        );
        let response = successful_order_response(venue_order_id, None);
        let deferred_cancel = handle_order_response(
            response,
            &order,
            venue_order_id,
            &emitter,
            nautilus_core::time::get_atomic_clock_realtime(),
            &fill_tracker,
            &settlement,
            &order_contexts,
            &Mutex::default(),
            &pending_cancels,
            None,
        );

        let submitted = receiver.try_recv().expect("expected submitted event");
        let updated = receiver.try_recv().expect("expected quantity update");
        let accepted = receiver.try_recv().expect("expected accepted event");
        fill_tracker.record_fill(&venue_order_id, Quantity::from("5.200000"));

        assert!(matches!(
            submitted,
            ExecutionEvent::Order(OrderEventAny::Submitted(_))
        ));
        assert!(matches!(
            updated,
            ExecutionEvent::Order(OrderEventAny::Updated(_))
        ));
        assert!(matches!(
            accepted,
            ExecutionEvent::Order(OrderEventAny::Accepted(_))
        ));
        assert!(deferred_cancel.is_none());
        assert_eq!(order.quantity(), Quantity::from("5.200000"));
        assert_eq!(order.filled_qty(), Quantity::zero(6));
        assert!(fill_tracker.is_fully_filled(&venue_order_id));
        assert!(receiver.try_recv().is_err());
    }

    fn test_fill_report(
        instrument_id: InstrumentId,
        venue_order_id: VenueOrderId,
        last_qty: Quantity,
        ts_event: UnixNanos,
    ) -> FillReport {
        FillReport::new(
            AccountId::from("POLY-001"),
            instrument_id,
            venue_order_id,
            TradeId::from("trade-1"),
            OrderSide::Buy,
            last_qty,
            Price::new(0.50, 4),
            Money::zero(Currency::pUSD()),
            LiquiditySide::Taker,
            None,
            None,
            ts_event,
            UnixNanos::from(1_000_000_100_u64),
            Some(UUID4::new()),
        )
    }

    #[rstest]
    #[case(PolymarketTradeStatus::Matched)]
    #[case(PolymarketTradeStatus::Mined)]
    #[case(PolymarketTradeStatus::Retrying)]
    #[case(PolymarketTradeStatus::Failed)]
    fn test_non_confirmed_rest_trade_does_not_generate_fill_report(
        #[case] status: PolymarketTradeStatus,
    ) {
        let instrument = test_instrument();
        let mut trade: crate::http::models::PolymarketTradeReport = load("http_trade_report.json");
        trade.status = status;

        let instruments = AtomicMap::new();
        instruments.insert(trade.asset_id, Arc::new(instrument));

        let ctx = crate::execution::reconciliation::FillContext {
            signer_type: crate::common::enums::PolymarketSignerType::Owner,
            account_id: AccountId::from("POLY-001"),
            user_address: "0x70997970c51812dc3a010c7d01b50e0d17dc79c8",
            api_key: "00000000-0000-0000-0000-000000000001",
            pusd: Currency::pUSD(),
            clock: nautilus_core::time::get_atomic_clock_realtime(),
            settlement: std::sync::Arc::new(crate::execution::settlement::SettlementRegistry::new(
                AccountId::from("POLY-001"),
            )),
        };

        let (reports, _) = crate::execution::reconciliation::build_fill_reports_from_trades(
            &[trade],
            &ctx,
            &instruments,
            FillReportScope::new(None, None),
            UnixNanos::from(1_000_000_000_u64),
            None,
            None,
        )
        .expect("non-confirmed trades do not build fill reports");

        assert!(reports.is_empty());
    }

    #[rstest]
    #[case::matched(PolymarketTradeStatus::Matched, 0, true)]
    #[case::matched_not_broadcasted(PolymarketTradeStatus::MatchedNotBroadcasted, 0, true)]
    #[case::mined(PolymarketTradeStatus::Mined, 0, true)]
    #[case::retrying(PolymarketTradeStatus::Retrying, 0, true)]
    #[case::confirmed(PolymarketTradeStatus::Confirmed, 1, false)]
    fn test_targeted_rest_trade_reports_only_confirmed_fills(
        #[case] status: PolymarketTradeStatus,
        #[case] expected_reports: usize,
        #[case] expected_pending: bool,
    ) {
        let mut instrument = test_instrument();
        let mut trade: crate::http::models::PolymarketTradeReport = load("http_trade_report.json");
        trade.trader_side = PolymarketLiquiditySide::Maker;
        trade.status = status;
        bind_instrument_to_trade(&mut instrument, &trade);
        let instrument_id = instrument.id();
        let configured_address = trade.maker_orders[0].maker_address.clone();
        let target_venue_order_id = VenueOrderId::from(trade.maker_orders[0].order_id.as_str());
        let instruments = AtomicMap::new();
        instruments.insert(trade.asset_id, Arc::new(instrument));

        let ctx = crate::execution::reconciliation::FillContext {
            signer_type: crate::common::enums::PolymarketSignerType::Owner,
            account_id: AccountId::from("POLY-001"),
            user_address: &configured_address,
            api_key: "ffffffff-ffff-ffff-ffff-ffffffffffff",
            pusd: Currency::pUSD(),
            clock: nautilus_core::time::get_atomic_clock_realtime(),
            settlement: std::sync::Arc::new(crate::execution::settlement::SettlementRegistry::new(
                AccountId::from("POLY-001"),
            )),
        };

        let (reports, discards) = crate::execution::reconciliation::build_fill_reports_from_trades(
            &[trade],
            &ctx,
            &instruments,
            FillReportScope::new(Some(instrument_id), Some(target_venue_order_id)),
            UnixNanos::from(1_000_000_000_u64),
            None,
            None,
        )
        .expect("owned targeted trade classifies");

        assert_eq!(reports.len(), expected_reports);
        assert_eq!(discards.has_pending_target, expected_pending);
    }

    #[rstest]
    fn test_confirmed_maker_trade_owned_by_case_variant_address_generates_fill_report() {
        let mut instrument = test_instrument();
        let mut trade: crate::http::models::PolymarketTradeReport = load("http_trade_report.json");
        trade.trader_side = PolymarketLiquiditySide::Maker;
        bind_instrument_to_trade(&mut instrument, &trade);

        // Recorded venue payloads carry EIP-55 checksummed (mixed-case) maker
        // addresses while configured funder addresses are commonly lowercase.
        // Mirror that direction: give the payload side a case variant (all-
        // uppercase hex stands in for the checksummed form), keep the
        // configured side lowercase. Any case variant of the same address
        // must still establish ownership.
        let configured_address = trade.maker_orders[0].maker_address.clone();
        let uppercase_variant_address = configured_address
            .to_ascii_uppercase()
            .replacen("0X", "0x", 1);
        assert_ne!(uppercase_variant_address, configured_address);
        trade.maker_orders[0].maker_address = uppercase_variant_address;
        let foreign_api_key = "ffffffff-ffff-ffff-ffff-ffffffffffff";
        assert_ne!(trade.maker_orders[0].owner, foreign_api_key);
        let expected_venue_order_id = VenueOrderId::from(trade.maker_orders[0].order_id.as_str());

        let instruments = AtomicMap::new();
        instruments.insert(trade.asset_id, Arc::new(instrument));

        let ctx = crate::execution::reconciliation::FillContext {
            signer_type: crate::common::enums::PolymarketSignerType::Owner,
            account_id: AccountId::from("POLY-001"),
            user_address: &configured_address,
            api_key: foreign_api_key,
            pusd: Currency::pUSD(),
            clock: nautilus_core::time::get_atomic_clock_realtime(),
            settlement: std::sync::Arc::new(crate::execution::settlement::SettlementRegistry::new(
                AccountId::from("POLY-001"),
            )),
        };

        let (reports, discards) = crate::execution::reconciliation::build_fill_reports_from_trades(
            &[trade],
            &ctx,
            &instruments,
            FillReportScope::new(None, None),
            UnixNanos::from(1_000_000_000_u64),
            None,
            None,
        )
        .expect("owned confirmed maker trade builds a fill report");

        assert_eq!(
            reports.len(),
            1,
            "the account's own confirmed maker fill must be reported",
        );
        assert_eq!(reports[0].venue_order_id, expected_venue_order_id);
        assert_eq!(
            discards.unowned_maker_trades, 0,
            "entry-level skips of foreign entries in an owned trade are not trade drops",
        );
        assert_eq!(discards.unmapped_instruments, 0);
    }

    #[rstest]
    #[case(PolymarketLiquiditySide::Maker)]
    #[case(PolymarketLiquiditySide::Taker)]
    fn test_confirmed_trade_without_instrument_counts_unmapped_discard(
        #[case] trader_side: PolymarketLiquiditySide,
    ) {
        let mut trade: crate::http::models::PolymarketTradeReport = load("http_trade_report.json");
        trade.trader_side = trader_side;
        let instruments = AtomicMap::new();

        let ctx = crate::execution::reconciliation::FillContext {
            signer_type: crate::common::enums::PolymarketSignerType::Owner,
            account_id: AccountId::from("POLY-001"),
            user_address: "0x70997970c51812dc3a010c7d01b50e0d17dc79c8",
            api_key: "00000000-0000-0000-0000-000000000001",
            pusd: Currency::pUSD(),
            clock: nautilus_core::time::get_atomic_clock_realtime(),
            settlement: std::sync::Arc::new(crate::execution::settlement::SettlementRegistry::new(
                AccountId::from("POLY-001"),
            )),
        };

        let (reports, discards) = crate::execution::reconciliation::build_fill_reports_from_trades(
            &[trade],
            &ctx,
            &instruments,
            FillReportScope::new(None, None),
            UnixNanos::from(1_000_000_000_u64),
            None,
            None,
        )
        .expect("unmapped instruments are counted rather than parsed");

        assert_eq!(reports.len(), 0);
        assert_eq!(
            discards,
            crate::execution::reconciliation::FillBuildDiscards {
                has_pending_target: false,
                unmapped_instruments: 1,
                in_scope_historical: 1,
                unowned_maker_trades: 0,
                untimestamped_trades: 0,
            },
        );
    }

    #[rstest]
    fn test_confirmed_maker_trade_without_owned_order_is_counted() {
        let instrument = test_instrument();
        let mut trade: crate::http::models::PolymarketTradeReport = load("http_trade_report.json");
        trade.trader_side = PolymarketLiquiditySide::Maker;

        let instruments = AtomicMap::new();
        instruments.insert(trade.asset_id, Arc::new(instrument));

        // Neither the address nor the API key matches any maker order, so the
        // whole confirmed trade is dropped; the drop must be observable.
        let ctx = crate::execution::reconciliation::FillContext {
            signer_type: crate::common::enums::PolymarketSignerType::Owner,
            account_id: AccountId::from("POLY-001"),
            user_address: "0x000000000000000000000000000000000000dead",
            api_key: "ffffffff-ffff-ffff-ffff-ffffffffffff",
            pusd: Currency::pUSD(),
            clock: nautilus_core::time::get_atomic_clock_realtime(),
            settlement: std::sync::Arc::new(crate::execution::settlement::SettlementRegistry::new(
                AccountId::from("POLY-001"),
            )),
        };

        let (reports, discards) = crate::execution::reconciliation::build_fill_reports_from_trades(
            &[trade],
            &ctx,
            &instruments,
            FillReportScope::new(None, None),
            UnixNanos::from(1_000_000_000_u64),
            None,
            None,
        )
        .expect("unowned maker trades are counted rather than parsed");

        assert!(reports.is_empty());
        assert_eq!(
            discards.unowned_maker_trades, 1,
            "a confirmed maker trade dropped whole must be counted, not silent",
        );
        assert_eq!(discards.unmapped_instruments, 0);
    }

    #[rstest]
    fn test_fill_report_batch_fails_instead_of_returning_valid_prefix() {
        let mut instrument = test_instrument();

        let mut taker: crate::http::models::PolymarketTradeReport = load("http_trade_report.json");
        taker.id = "trade-unrepresentable-taker".to_string();
        bind_instrument_to_trade(&mut instrument, &taker);
        set_taker_fee_rate(
            &mut instrument,
            Decimal::from_i128_with_scale(100_000_000_000_000_000_000_000_000_i128, 0),
        );
        let mut maker = taker.clone();
        maker.id = "trade-valid-maker".to_string();
        maker.trader_side = PolymarketLiquiditySide::Maker;
        let configured_address = maker.maker_orders[0].maker_address.clone();

        let instruments = AtomicMap::new();
        instruments.insert(taker.asset_id, Arc::new(instrument));

        let ctx = crate::execution::reconciliation::FillContext {
            signer_type: crate::common::enums::PolymarketSignerType::Owner,
            account_id: AccountId::from("POLY-001"),
            user_address: &configured_address,
            api_key: "00000000-0000-0000-0000-000000000001",
            pusd: Currency::pUSD(),
            clock: nautilus_core::time::get_atomic_clock_realtime(),
            settlement: std::sync::Arc::new(crate::execution::settlement::SettlementRegistry::new(
                AccountId::from("POLY-001"),
            )),
        };

        let (maker_reports, _) = crate::execution::reconciliation::build_fill_reports_from_trades(
            &[maker.clone()],
            &ctx,
            &instruments,
            FillReportScope::new(None, None),
            UnixNanos::from(1_000_000_000_u64),
            None,
            None,
        )
        .expect("maker commission is zero and representable");
        let result = crate::execution::reconciliation::build_fill_reports_from_trades(
            &[maker, taker],
            &ctx,
            &instruments,
            FillReportScope::new(None, None),
            UnixNanos::from(1_000_000_000_u64),
            None,
            None,
        );

        assert_eq!(maker_reports.len(), 1);
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("trade-unrepresentable-taker")
        );
    }

    #[rstest]
    fn test_confirmed_maker_trade_admits_only_legs_in_requested_scope() {
        let mut instrument = test_instrument();
        let mut trade: PolymarketTradeReport = load("http_trade_report.json");
        trade.trader_side = PolymarketLiquiditySide::Maker;
        bind_instrument_to_trade(&mut instrument, &trade);
        let instrument_id = instrument.id();
        let configured_address = trade.maker_orders[0].maker_address.clone();
        let scoped_venue_order_id = VenueOrderId::from(trade.maker_orders[0].order_id.as_str());

        // The second owned leg sits on another loaded instrument and contradicts its outcome
        let other_token = Ustr::from("1111111111111111111111111111111111111111111111111111111111");
        let mut other_instrument = test_instrument();
        let mut other_binding = trade.clone();
        other_binding.asset_id = other_token;
        bind_instrument_to_trade(&mut other_instrument, &other_binding);
        trade.maker_orders[1].maker_address = configured_address.clone();
        trade.maker_orders[1].asset_id = other_token;
        trade.maker_orders[1].outcome = PolymarketOutcome::no();

        let instruments = AtomicMap::new();
        instruments.insert(trade.asset_id, Arc::new(instrument));
        instruments.insert(other_token, Arc::new(other_instrument));

        let ctx = crate::execution::reconciliation::FillContext {
            signer_type: crate::common::enums::PolymarketSignerType::Owner,
            account_id: AccountId::from("POLY-001"),
            user_address: &configured_address,
            api_key: "ffffffff-ffff-ffff-ffff-ffffffffffff",
            pusd: Currency::pUSD(),
            clock: nautilus_core::time::get_atomic_clock_realtime(),
            settlement: std::sync::Arc::new(crate::execution::settlement::SettlementRegistry::new(
                AccountId::from("POLY-001"),
            )),
        };

        let build = |scope| {
            crate::execution::reconciliation::build_fill_reports_from_trades(
                std::slice::from_ref(&trade),
                &ctx,
                &instruments,
                scope,
                UnixNanos::from(1_000_000_000_u64),
                None,
                None,
            )
        };

        let (scoped_reports, scoped_discards) =
            build(FillReportScope::new(Some(instrument_id), None))
                .expect("a leg outside the requested instrument is not validated");
        let unscoped = build(FillReportScope::new(None, None));

        assert_eq!(scoped_reports.len(), 1);
        assert_eq!(scoped_reports[0].venue_order_id, scoped_venue_order_id);
        assert_eq!(scoped_reports[0].instrument_id, instrument_id);
        assert_eq!(scoped_reports[0].last_qty.as_decimal(), Decimal::from(20));
        assert_eq!(
            scoped_discards,
            crate::execution::reconciliation::FillBuildDiscards::default()
        );
        assert!(
            unscoped
                .unwrap_err()
                .to_string()
                .contains("provider outcome No does not match instrument outcome Yes")
        );
    }

    #[rstest]
    #[case::unbounded(None)]
    #[case::bounded(Some(UnixNanos::from(1_u64)))]
    fn test_confirmed_trade_without_match_time_fails_unbounded_and_counts_bounded(
        #[case] lookback_start: Option<UnixNanos>,
    ) {
        let mut instrument = test_instrument();
        let mut trade: PolymarketTradeReport = load("http_trade_report.json");
        trade.match_time = "not-a-timestamp".to_string();
        bind_instrument_to_trade(&mut instrument, &trade);
        let instruments = AtomicMap::new();
        instruments.insert(trade.asset_id, Arc::new(instrument));

        let ctx = crate::execution::reconciliation::FillContext {
            signer_type: crate::common::enums::PolymarketSignerType::Owner,
            account_id: AccountId::from("POLY-001"),
            user_address: "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266",
            api_key: "00000000-0000-0000-0000-000000000001",
            pusd: Currency::pUSD(),
            clock: nautilus_core::time::get_atomic_clock_realtime(),
            settlement: std::sync::Arc::new(crate::execution::settlement::SettlementRegistry::new(
                AccountId::from("POLY-001"),
            )),
        };

        let result = crate::execution::reconciliation::build_fill_reports_from_trades(
            std::slice::from_ref(&trade),
            &ctx,
            &instruments,
            FillReportScope::new(None, None),
            UnixNanos::from(1_000_000_000_u64),
            None,
            lookback_start,
        );

        match lookback_start {
            None => assert_eq!(
                result.unwrap_err().to_string(),
                format!(
                    "trade {} has no valid venue match timestamp (match_time=not-a-timestamp)",
                    trade.id
                ),
            ),
            Some(_) => {
                let (reports, discards) = result.expect("a bounded report counts the trade");
                assert!(reports.is_empty());
                assert_eq!(
                    discards,
                    crate::execution::reconciliation::FillBuildDiscards {
                        untimestamped_trades: 1,
                        ..Default::default()
                    },
                );
            }
        }
    }

    #[rstest]
    fn test_unknown_submit_tracks_expected_id_for_ws_order_recovery() {
        let ws_order: PolymarketUserOrder = load("ws_user_order_placement.json");
        let instrument = test_instrument();
        let instrument_id = instrument.id();
        let order = test_limit_order("O-UNKNOWN-WS", instrument_id);
        let expected_venue_order_id = VenueOrderId::from(ws_order.id.as_str());
        let (emitter, mut receiver) = test_emitter();
        let fill_tracker = Arc::new(OrderFillTrackerMap::new());
        let settlement = SettlementRegistry::new(AccountId::from("POLY-001"));
        let pending_submits = PendingSubmitTracker::default();
        let pending_cancels = PendingCancelTracker::default();
        let order_contexts = OrderContextRegistry::default();

        assert!(
            handle_unknown_submit_result(
                &order,
                expected_venue_order_id,
                "transport timeout",
                None,
                &emitter,
                nautilus_core::time::get_atomic_clock_realtime(),
                &fill_tracker,
                &settlement,
                &order_contexts,
                &Mutex::default(),
                &pending_submits,
                &pending_cancels,
                None,
            )
            .is_none()
        );

        assert_eq!(
            pending_submits.client_order_id(&expected_venue_order_id),
            Some(order.client_order_id())
        );

        let token_instruments = AtomicMap::new();
        token_instruments.insert(ws_order.asset_id, Arc::new(instrument));
        let mut state = WsDispatchState::default();

        let ctx = WsDispatchContext {
            signer_type: crate::common::enums::PolymarketSignerType::Owner,
            token_instruments: &token_instruments,
            fill_tracker: &fill_tracker,
            settlement: &settlement,
            pending_submits: &pending_submits,
            order_contexts: &order_contexts,
            emitter: &emitter,
            account_id: AccountId::from("POLY-001"),
            clock: nautilus_core::time::get_atomic_clock_realtime(),
            user_address: "0xtest",
            user_api_key: "test-key",
        };

        dispatch_user_message(&UserWsMessage::Order(ws_order), &ctx, &mut state);

        // The tracked own order emits an OrderAccepted event, not a report.
        let event = receiver.try_recv().expect("expected accepted event");
        match event {
            ExecutionEvent::Order(OrderEventAny::Accepted(accepted)) => {
                assert_eq!(accepted.client_order_id, order.client_order_id());
            }
            other => panic!("expected accepted event, was {other:?}"),
        }

        assert!(!fill_tracker.has_pending_report(&expected_venue_order_id));
    }

    #[rstest]
    fn test_unknown_submit_accepts_order_when_pending_fill_proves_venue_order() {
        let instrument_id = InstrumentId::from("TEST-TOKEN.POLYMARKET");
        let mut order = test_quote_market_order("O-UNKNOWN-FILL", instrument_id);
        let venue_order_id = VenueOrderId::from("0xunknown-fill-order");
        let fill_ts = UnixNanos::from(1_700_000_000_000_000_000_u64);
        let (emitter, mut receiver) = test_emitter();
        let fill_tracker = Arc::new(OrderFillTrackerMap::new());
        let settlement = SettlementRegistry::new(AccountId::from("POLY-001"));
        let pending_submits = PendingSubmitTracker::default();
        let pending_cancels = PendingCancelTracker::default();
        let order_contexts = OrderContextRegistry::default();

        let mut fill = test_fill_report(
            instrument_id,
            venue_order_id,
            Quantity::new(18.181, 3),
            fill_ts,
        );
        fill.order_side = OrderSide::Sell;
        fill_tracker.buffer_fill_for_test(venue_order_id, fill);

        emitter.emit_order_submitted(&order, None);
        emit_market_order_quantity_update(
            &mut order,
            Decimal::new(18_180, 3),
            true,
            3,
            &emitter,
            nautilus_core::time::get_atomic_clock_realtime(),
            None,
        );

        match receiver.try_recv().expect("expected submitted event") {
            ExecutionEvent::Order(OrderEventAny::Submitted(event)) => {
                assert_eq!(event.client_order_id, order.client_order_id());
            }
            other => panic!("expected submitted event, was {other:?}"),
        }

        match receiver.try_recv().expect("expected updated event") {
            ExecutionEvent::Order(OrderEventAny::Updated(event)) => {
                assert_eq!(event.client_order_id, order.client_order_id());
                assert_eq!(event.quantity, Quantity::new(18.180, 3));
                assert!(!event.is_quote_quantity);
            }
            other => panic!("expected updated event, was {other:?}"),
        }

        assert_eq!(order.quantity(), Quantity::new(18.180, 3));
        assert!(!order.is_quote_quantity());

        assert!(
            handle_unknown_submit_result(
                &order,
                venue_order_id,
                "transport timeout",
                Some(Quantity::new(18.180, 3)),
                &emitter,
                nautilus_core::time::get_atomic_clock_realtime(),
                &fill_tracker,
                &settlement,
                &order_contexts,
                &Mutex::default(),
                &pending_submits,
                &pending_cancels,
                None,
            )
            .is_none()
        );

        let accepted = receiver.try_recv().expect("expected accepted event");
        match accepted {
            ExecutionEvent::Order(OrderEventAny::Accepted(event)) => {
                assert_eq!(event.client_order_id, order.client_order_id());
                assert_eq!(event.venue_order_id, venue_order_id);
                assert_eq!(event.ts_event, fill_ts);
            }
            other => panic!("expected accepted event, was {other:?}"),
        }

        // The drained BUY overfill raises the quantity to the venue fill first.
        match receiver.try_recv().expect("expected overfill update") {
            ExecutionEvent::Order(OrderEventAny::Updated(event)) => {
                assert_eq!(event.client_order_id, order.client_order_id());
                assert_eq!(event.quantity, Quantity::new(18.181, 3));
            }
            other => panic!("expected updated event, was {other:?}"),
        }

        // The drained own-order fill emits an OrderFilled event, not a report.
        let fill = receiver.try_recv().expect("expected filled event");
        match fill {
            ExecutionEvent::Order(OrderEventAny::Filled(event)) => {
                assert_eq!(event.client_order_id, order.client_order_id());
                assert_eq!(event.venue_order_id, venue_order_id);
                assert_eq!(event.order_side, OrderSide::Buy);
                assert_eq!(event.last_qty, Quantity::new(18.181, 3));
            }
            other => panic!("expected filled event, was {other:?}"),
        }

        assert!(fill_tracker.contains(&venue_order_id));
        assert_eq!(
            fill_tracker.get_cumulative_filled(&venue_order_id),
            Some(Quantity::new(18.181, 3))
        );
        assert!(!fill_tracker.has_pending_fill(&venue_order_id));
    }

    #[rstest]
    #[case::legacy("trade-confirmed-before-drain-order", OrderStatus::Canceled)]
    #[case::nex(
        "0x18f111d20c52b5175062b50475d9668371bbc5f6572e656d2be3ccb8d09ecd10",
        OrderStatus::PartiallyFilled
    )]
    fn test_unknown_ioc_submit_drains_confirmed_fill(
        #[case] venue_trade_id: &str,
        #[case] expected_status: OrderStatus,
    ) {
        let instrument = test_instrument();
        let instrument_id = instrument.id();
        let account_id = AccountId::from("POLY-001");
        let venue_order_id = VenueOrderId::from("0xunknown-dust-fill-order");
        let submitted_qty = Quantity::from("5.202910");
        let venue_fill_qty = Quantity::from("5.202897");
        let mut order = test_quote_market_order("O-UNKNOWN-DUST-FILL", instrument_id);
        order
            .apply(TestOrderEventStubs::submitted(&order, account_id))
            .unwrap();

        let (emitter, mut receiver) = test_emitter();
        emitter.emit_order_submitted(&order, None);
        emit_market_order_quantity_update(
            &mut order,
            Decimal::new(5_202_910, 6),
            true,
            instrument.size_precision(),
            &emitter,
            nautilus_core::time::get_atomic_clock_realtime(),
            None,
        );
        receiver.try_recv().expect("expected submitted event");
        receiver.try_recv().expect("expected quantity update event");

        let fill_tracker = Arc::new(OrderFillTrackerMap::new());
        let settlement = SettlementRegistry::new(AccountId::from("POLY-001"));
        assert!(
            fill_tracker
                .accept_or_buffer_fill(
                    venue_order_id,
                    test_fill_report(
                        instrument_id,
                        venue_order_id,
                        venue_fill_qty,
                        UnixNanos::from(900_u64),
                    ),
                    FillCorrectionMetadata {
                        venue_trade_id: venue_trade_id.to_string(),
                        info: None,
                    },
                )
                .is_none()
        );
        settlement.note_order_submitted(venue_order_id);

        let _ = settlement.admit_stream_trade(&AdmittedTrade {
            venue_trade_id: venue_trade_id.to_string(),
            status: PolymarketTradeStatus::Confirmed,
            legs: vec![AdmittedLeg {
                venue_order_id,
                trade_id: TradeId::from("trade-1"),
                instrument_id,
                order_side: OrderSide::Buy,
                liquidity_side: LiquiditySide::Taker,
                last_qty: venue_fill_qty,
                last_px: Price::new(0.50, 4),
                commission: Money::zero(Currency::pUSD()),
                taker_fee_basis: None,
                ts_event: UnixNanos::from(900_u64),
            }],
        });

        let pending_submits = PendingSubmitTracker::default();
        let pending_cancels = PendingCancelTracker::default();
        let order_contexts = OrderContextRegistry::default();

        assert!(
            handle_unknown_submit_result(
                &order,
                venue_order_id,
                "transport timeout",
                Some(submitted_qty),
                &emitter,
                nautilus_core::time::get_atomic_clock_realtime(),
                &fill_tracker,
                &settlement,
                &order_contexts,
                &Mutex::default(),
                &pending_submits,
                &pending_cancels,
                None,
            )
            .is_none()
        );

        let accepted = match receiver.try_recv().expect("expected accepted event") {
            ExecutionEvent::Order(event @ OrderEventAny::Accepted(_)) => event,
            other => panic!("expected accepted event, was {other:?}"),
        };

        let venue_fill = match receiver.try_recv().expect("expected venue fill event") {
            ExecutionEvent::Order(event @ OrderEventAny::Filled(_)) => {
                if let OrderEventAny::Filled(ref fill) = event {
                    assert_eq!(fill.last_qty, venue_fill_qty);
                }

                event
            }
            other => panic!("expected filled event, was {other:?}"),
        };

        order.apply(accepted).unwrap();
        order.apply(venue_fill).unwrap();

        if expected_status == OrderStatus::Canceled {
            let canceled = match receiver.try_recv().expect("expected IOC cancellation") {
                ExecutionEvent::Order(event @ OrderEventAny::Canceled(_)) => event,
                other => panic!("expected canceled event, was {other:?}"),
            };

            order.apply(canceled).unwrap();
        }

        assert_eq!(order.status(), expected_status);
        assert_eq!(order.quantity(), submitted_qty);
        assert_eq!(order.filled_qty(), venue_fill_qty);
        assert_eq!(order.trade_ids().len(), 1);
        assert_eq!(
            fill_tracker.get_cumulative_filled(&venue_order_id),
            (expected_status == OrderStatus::PartiallyFilled).then_some(venue_fill_qty)
        );
        assert!(receiver.try_recv().is_err());

        emit_drained_activity(
            &order,
            venue_order_id,
            Vec::new(),
            &[],
            &fill_tracker,
            &settlement,
            &emitter,
            nautilus_core::time::get_atomic_clock_realtime(),
            None,
        );
        assert!(receiver.try_recv().is_err());
    }

    #[rstest]
    #[case::legacy("trade-fok-drain", None, true)]
    #[case::nex(
        "0x18f111d20c52b5175062b50475d9668371bbc5f6572e656d2be3ccb8d09ecd10",
        None,
        false
    )]
    #[case::nex_incomplete_placement(
        "0x18f111d20c52b5175062b50475d9668371bbc5f6572e656d2be3ccb8d09ecd10",
        Some("5.202910"),
        false
    )]
    #[case::nex_complete_placement(
        "0x18f111d20c52b5175062b50475d9668371bbc5f6572e656d2be3ccb8d09ecd10",
        Some("5.202897"),
        true
    )]
    fn test_drained_fok_dust_normalizes_only_with_terminal_evidence(
        #[case] venue_trade_id: &str,
        #[case] placement_fill: Option<&str>,
        #[case] normalizes: bool,
    ) {
        let instrument = test_instrument();
        let instrument_id = instrument.id();
        let venue_order_id = VenueOrderId::from("0xfok-drain");
        let submitted_qty = Quantity::from("5.202910");
        let venue_fill_qty = Quantity::from("5.202897");
        let order = test_limit_order_with(
            "O-FOK-DRAIN",
            instrument_id,
            submitted_qty,
            Price::new(0.50, 4),
            TimeInForce::Fok,
        );
        let (emitter, mut receiver) = test_emitter();
        let fill_tracker = Arc::new(OrderFillTrackerMap::new());
        fill_tracker.register(
            venue_order_id,
            submitted_qty,
            OrderSide::Buy,
            instrument_id,
            instrument.size_precision(),
            instrument.price_precision(),
        );
        let settlement = SettlementRegistry::new(AccountId::from("POLY-001"));
        settlement.begin_session();
        settlement.note_order_submitted(venue_order_id);

        let trade_id = TradeId::from("trade-1");

        let _ = settlement.admit_stream_trade(&AdmittedTrade {
            venue_trade_id: venue_trade_id.to_string(),
            status: PolymarketTradeStatus::Confirmed,
            legs: vec![AdmittedLeg {
                venue_order_id,
                trade_id,
                instrument_id,
                order_side: OrderSide::Buy,
                liquidity_side: LiquiditySide::Taker,
                last_qty: venue_fill_qty,
                last_px: Price::new(0.50, 4),
                commission: Money::zero(Currency::pUSD()),
                taker_fee_basis: None,
                ts_event: UnixNanos::from(900_u64),
            }],
        });

        assert!(
            fill_tracker
                .accept_or_buffer_fill(
                    venue_order_id,
                    test_fill_report(
                        instrument_id,
                        venue_order_id,
                        venue_fill_qty,
                        UnixNanos::from(900_u64)
                    ),
                    FillCorrectionMetadata {
                        venue_trade_id: venue_trade_id.to_string(),
                        info: None,
                    },
                )
                .is_some()
        );
        settlement.note_leg_enqueued(&trade_id);
        let clock = nautilus_core::time::get_atomic_clock_realtime();

        let reports = [OrderStatusReport::new(
            AccountId::from("POLY-001"),
            instrument_id,
            Some(order.client_order_id()),
            venue_order_id,
            OrderSide::Buy.into(),
            OrderType::Limit,
            TimeInForce::Fok,
            OrderStatus::Filled,
            submitted_qty,
            placement_fill.map_or(submitted_qty, Quantity::from),
            UnixNanos::from(900_u64),
            UnixNanos::from(900_u64),
            UnixNanos::from(900_u64),
            None,
        )];

        emit_drained_activity(
            &order,
            venue_order_id,
            Vec::new(),
            &reports[..usize::from(placement_fill.is_some())],
            &fill_tracker,
            &settlement,
            &emitter,
            clock,
            None,
        );

        if normalizes {
            assert!(matches!(
                receiver.try_recv(),
                Ok(ExecutionEvent::Order(OrderEventAny::Updated(event)))
                    if event.quantity == venue_fill_qty && event.reconciliation
            ));
        }

        emit_drained_activity(
            &order,
            venue_order_id,
            Vec::new(),
            &[],
            &fill_tracker,
            &settlement,
            &emitter,
            clock,
            None,
        );

        assert!(receiver.try_recv().is_err());
        assert_eq!(
            fill_tracker.get_cumulative_filled(&venue_order_id),
            (!normalizes).then_some(venue_fill_qty)
        );
    }

    #[rstest]
    fn test_faulted_trade_does_not_normalize_on_empty_drain() {
        let instrument = test_instrument();
        let instrument_id = instrument.id();
        let venue_order_id = VenueOrderId::from("0xfault-drain");
        let submitted_qty = Quantity::from("5.202910");
        let venue_fill_qty = Quantity::from("5.202897");
        let order = test_limit_order_with(
            "O-FAULT-DRAIN",
            instrument_id,
            submitted_qty,
            Price::new(0.50, 4),
            TimeInForce::Fok,
        );
        let (emitter, mut receiver) = test_emitter();
        let fill_tracker = Arc::new(OrderFillTrackerMap::new());
        fill_tracker.register(
            venue_order_id,
            submitted_qty,
            OrderSide::Buy,
            instrument_id,
            instrument.size_precision(),
            instrument.price_precision(),
        );
        let settlement = SettlementRegistry::new(AccountId::from("POLY-001"));
        settlement.begin_session();
        settlement.note_order_submitted(venue_order_id);
        let venue_trade_id = "trade-fault-drain";

        let leg = AdmittedLeg {
            venue_order_id,
            trade_id: TradeId::from("trade-1"),
            instrument_id,
            order_side: OrderSide::Buy,
            liquidity_side: LiquiditySide::Taker,
            last_qty: venue_fill_qty,
            last_px: Price::new(0.50, 4),
            commission: Money::zero(Currency::pUSD()),
            taker_fee_basis: None,
            ts_event: UnixNanos::from(900_u64),
        };

        let _ = settlement.admit_stream_trade(&AdmittedTrade {
            venue_trade_id: venue_trade_id.to_string(),
            status: PolymarketTradeStatus::Matched,
            legs: vec![leg.clone()],
        });

        let rest_leg = AdmittedLeg {
            last_px: Price::new(0.60, 4),
            ..leg
        };

        let actions = settlement.admit_rest_result(&AdmittedTrade {
            venue_trade_id: venue_trade_id.to_string(),
            status: PolymarketTradeStatus::Confirmed,
            legs: vec![rest_leg],
        });

        assert!(
            fill_tracker
                .accept_or_buffer_fill(
                    venue_order_id,
                    test_fill_report(
                        instrument_id,
                        venue_order_id,
                        venue_fill_qty,
                        UnixNanos::from(900_u64),
                    ),
                    FillCorrectionMetadata {
                        venue_trade_id: venue_trade_id.to_string(),
                        info: None,
                    },
                )
                .is_some()
        );

        emit_drained_activity(
            &order,
            venue_order_id,
            Vec::new(),
            &[],
            &fill_tracker,
            &settlement,
            &emitter,
            nautilus_core::time::get_atomic_clock_realtime(),
            None,
        );

        assert!(actions.is_empty());
        assert!(settlement.is_trade_hard_faulted(venue_trade_id));
        assert!(settlement.is_trade_confirmed(venue_trade_id));
        assert!(receiver.try_recv().is_err());
        assert!(fill_tracker.contains(&venue_order_id));
    }

    // A terminal order update can race ahead of the submit confirmation and be buffered. On
    // drain it synthesizes acceptance (never emitted at submit) then converts to the event.
    #[rstest]
    #[case(OrderStatus::Canceled, "Canceled")]
    #[case(OrderStatus::Expired, "Expired")]
    fn test_drain_buffered_terminal_emits_accepted_then_event(
        #[case] status: OrderStatus,
        #[case] expected: &str,
    ) {
        let instrument = test_instrument();
        let instrument_id = instrument.id();
        let order = test_limit_order("O-DRAIN-TERMINAL", instrument_id);
        let venue_order_id = VenueOrderId::from("0xdrain-terminal-order");
        let (emitter, mut receiver) = test_emitter();
        let fill_tracker = Arc::new(OrderFillTrackerMap::new());
        let settlement = SettlementRegistry::new(AccountId::from("POLY-001"));
        let pending_submits = PendingSubmitTracker::default();
        let pending_cancels = PendingCancelTracker::default();
        let order_contexts = OrderContextRegistry::default();

        let report = OrderStatusReport::new(
            AccountId::from("POLY-001"),
            instrument_id,
            None,
            venue_order_id,
            OrderSide::Buy.into(),
            OrderType::Limit,
            TimeInForce::Gtc,
            status,
            Quantity::new(10.0, 0),
            Quantity::new(0.0, 0),
            UnixNanos::from(1_000_u64),
            UnixNanos::from(1_000_u64),
            UnixNanos::from(1_000_u64),
            None,
        );

        fill_tracker.buffer_report_for_test(venue_order_id, report);

        let result = handle_unknown_submit_result(
            &order,
            venue_order_id,
            "transport timeout",
            None,
            &emitter,
            nautilus_core::time::get_atomic_clock_realtime(),
            &fill_tracker,
            &settlement,
            &order_contexts,
            &Mutex::default(),
            &pending_submits,
            &pending_cancels,
            None,
        );
        assert!(result.is_none());

        // Acceptance is synthesized first, then the buffered terminal report converts to an event.
        match receiver.try_recv().expect("expected accepted event") {
            ExecutionEvent::Order(OrderEventAny::Accepted(event)) => {
                assert_eq!(event.client_order_id, order.client_order_id());
            }
            other => panic!("expected accepted event, was {other:?}"),
        }

        match receiver.try_recv().expect("expected terminal event") {
            ExecutionEvent::Order(order_event) => {
                assert!(
                    format!("{order_event:?}").starts_with(expected),
                    "expected {expected}, was {order_event:?}"
                );
                assert_eq!(order_event.client_order_id(), order.client_order_id());
                assert_eq!(order_event.venue_order_id(), Some(venue_order_id));
            }
            other => panic!("expected order event, was {other:?}"),
        }
    }

    #[rstest]
    fn test_emit_drained_rejection_uses_clean_classified_reason() {
        let instrument = test_instrument();
        let order = test_limit_order("O-DRAIN-REJECTED", instrument.id());
        let venue_order_id = VenueOrderId::from("0xdrain-rejected-order");
        let (emitter, mut receiver) = test_emitter();

        let mut report = OrderStatusReport::new(
            AccountId::from("POLY-001"),
            instrument.id(),
            None,
            venue_order_id,
            OrderSide::Buy.into(),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Rejected,
            Quantity::new(10.0, 0),
            Quantity::new(0.0, 0),
            UnixNanos::from(1_000_u64),
            UnixNanos::from(1_000_u64),
            UnixNanos::from(1_000_u64),
            None,
        );

        report.cancel_reason = Some("  invalid post-only order:\norder crosses book  ".to_string());

        emit_drained_order_report(&order, &report, &OrderFillTrackerMap::new(), &emitter, None);

        match receiver.try_recv().expect("expected rejected event") {
            ExecutionEvent::Order(OrderEventAny::Rejected(event)) => {
                assert_eq!(event.reason, "invalid post-only order: order crosses book");
                assert!(event.due_post_only);
            }
            other => panic!("expected rejected event, was {other:?}"),
        }
    }

    #[rstest]
    fn test_unknown_submit_drains_partial_fill_before_cancel() {
        let instrument = test_instrument();
        let instrument_id = instrument.id();
        let venue_order_id = VenueOrderId::from("0xdrain-cancel-fill-order");
        let account_id = AccountId::from("POLY-001");
        let submitted_qty = Quantity::from("5.192100");
        let venue_fill_qty = Quantity::from("5.192081");
        let mut order = test_quote_market_order("O-DRAIN-CANCEL-FILL", instrument_id);
        order
            .apply(TestOrderEventStubs::submitted(&order, account_id))
            .unwrap();

        let (emitter, mut receiver) = test_emitter();
        emitter.emit_order_submitted(&order, None);
        emit_market_order_quantity_update(
            &mut order,
            Decimal::new(5_192_100, 6),
            true,
            instrument.size_precision(),
            &emitter,
            nautilus_core::time::get_atomic_clock_realtime(),
            None,
        );
        receiver.try_recv().expect("expected submitted event");
        receiver.try_recv().expect("expected quantity update event");

        let fill_tracker = Arc::new(OrderFillTrackerMap::new());
        let settlement = SettlementRegistry::new(AccountId::from("POLY-001"));
        let pending_submits = PendingSubmitTracker::default();
        let pending_cancels = PendingCancelTracker::default();
        let order_contexts = OrderContextRegistry::default();

        let cancel_report = OrderStatusReport::new(
            account_id,
            instrument_id,
            None,
            venue_order_id,
            OrderSide::Buy.into(),
            OrderType::Market,
            TimeInForce::Ioc,
            OrderStatus::Canceled,
            submitted_qty,
            venue_fill_qty,
            UnixNanos::from(1_000_u64),
            UnixNanos::from(1_000_u64),
            UnixNanos::from(1_000_u64),
            None,
        );

        fill_tracker.buffer_report_for_test(venue_order_id, cancel_report);
        fill_tracker.buffer_fill_for_test(
            venue_order_id,
            test_fill_report(
                instrument_id,
                venue_order_id,
                venue_fill_qty,
                UnixNanos::from(900_u64),
            ),
        );

        assert!(
            handle_unknown_submit_result(
                &order,
                venue_order_id,
                "transport timeout",
                Some(submitted_qty),
                &emitter,
                nautilus_core::time::get_atomic_clock_realtime(),
                &fill_tracker,
                &settlement,
                &order_contexts,
                &Mutex::default(),
                &pending_submits,
                &pending_cancels,
                None,
            )
            .is_none()
        );

        let mut emitted = Vec::new();

        while let Ok(event) = receiver.try_recv() {
            if let ExecutionEvent::Order(event) = event {
                order.apply(event.clone()).unwrap();
                emitted.push(event);
            }
        }

        assert_eq!(emitted.len(), 3);
        assert!(matches!(emitted[0], OrderEventAny::Accepted(_)));
        assert!(matches!(emitted[1], OrderEventAny::Filled(_)));
        assert!(matches!(emitted[2], OrderEventAny::Canceled(_)));
        assert_eq!(order.filled_qty(), venue_fill_qty);
        assert_eq!(order.status(), OrderStatus::Canceled);
        assert!(fill_tracker.contains(&venue_order_id));
    }

    #[rstest]
    fn test_unknown_submit_filled_report_normalizes_resting_order_quantity() {
        let instrument = test_instrument();
        let instrument_id = instrument.id();
        let venue_order_id = VenueOrderId::from("0xdrain-filled-dust-order");
        let account_id = AccountId::from("POLY-001");
        let submitted_qty = Quantity::from("5.192100");
        let venue_fill_qty = Quantity::from("5.192081");
        let order = test_limit_order("O-DRAIN-FILLED-DUST", instrument_id);
        let (emitter, mut receiver) = test_emitter();
        let fill_tracker = Arc::new(OrderFillTrackerMap::new());
        let settlement = SettlementRegistry::new(AccountId::from("POLY-001"));
        let pending_submits = PendingSubmitTracker::default();
        let pending_cancels = PendingCancelTracker::default();
        let order_contexts = OrderContextRegistry::default();

        let filled_report = OrderStatusReport::new(
            account_id,
            instrument_id,
            None,
            venue_order_id,
            OrderSide::Buy.into(),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Filled,
            submitted_qty,
            submitted_qty,
            UnixNanos::from(1_000_u64),
            UnixNanos::from(1_000_u64),
            UnixNanos::from(1_000_u64),
            None,
        );

        fill_tracker.buffer_report_for_test(venue_order_id, filled_report);
        fill_tracker.buffer_fill_for_test(
            venue_order_id,
            test_fill_report(
                instrument_id,
                venue_order_id,
                venue_fill_qty,
                UnixNanos::from(900_u64),
            ),
        );

        assert!(
            handle_unknown_submit_result(
                &order,
                venue_order_id,
                "transport timeout",
                Some(submitted_qty),
                &emitter,
                nautilus_core::time::get_atomic_clock_realtime(),
                &fill_tracker,
                &settlement,
                &order_contexts,
                &Mutex::default(),
                &pending_submits,
                &pending_cancels,
                None,
            )
            .is_none()
        );

        assert!(matches!(
            receiver.try_recv().expect("expected accepted event"),
            ExecutionEvent::Order(OrderEventAny::Accepted(_))
        ));

        match receiver.try_recv().expect("expected venue fill event") {
            ExecutionEvent::Order(OrderEventAny::Filled(fill)) => {
                assert_eq!(fill.last_qty, venue_fill_qty);
            }
            other => panic!("expected filled event, was {other:?}"),
        }

        match receiver.try_recv().expect("expected quantity update") {
            ExecutionEvent::Order(OrderEventAny::Updated(updated)) => {
                assert_eq!(updated.quantity, venue_fill_qty);
                assert!(updated.reconciliation);
            }
            other => panic!("expected updated event, was {other:?}"),
        }

        assert!(!fill_tracker.contains(&venue_order_id));
        assert!(receiver.try_recv().is_err());
    }

    fn test_taker_trade(
        asset_id: Ustr,
        venue_order_id: VenueOrderId,
        size: &str,
        price: &str,
    ) -> PolymarketUserTrade {
        PolymarketUserTrade {
            asset_id,
            bucket_index: 0,
            fee_rate_bps: "0".to_string(),
            id: "trade-race".to_string(),
            last_update: "1700000001".to_string(),
            maker_address: Ustr::from("0xmaker"),
            maker_orders: vec![],
            market: Ustr::from("0xmarket"),
            match_time: "1700000000".to_string(),
            outcome: PolymarketOutcome::yes(),
            owner: Ustr::from("00000000-0000-0000-0000-000000000001"),
            price: price.to_string(),
            side: PolymarketOrderSide::Buy,
            size: size.to_string(),
            status: PolymarketTradeStatus::Confirmed,
            taker_order_id: venue_order_id.as_str().to_string(),
            timestamp: "1700000000000".to_string(),
            trade_owner: Ustr::from("00000000-0000-0000-0000-000000000001"),
            transaction_hash: None,
            trader_side: PolymarketLiquiditySide::Taker,
            event_type: PolymarketEventType::Trade,
        }
    }

    // A WS taker trade that buffers ahead of the submit response and is then quarantined by a
    // FAILED update must not drain as a fill: the registry withdraws its authorization and the
    // tracker quantity rolls back, leaving the trade to targeted REST resolution.
    #[rstest]
    fn test_ws_taker_fill_quarantined_before_submit_response_is_not_drained() {
        let instrument = test_instrument();
        let instrument_id = instrument.id();
        let asset_id = instrument_id.symbol.inner();
        let size_precision = instrument.size_precision();
        let account_id = AccountId::from("POLY-001");
        let venue_order_id = VenueOrderId::from("0xquarantined-before-drain");
        let order = test_limit_order("O-QUARANTINED-BEFORE-DRAIN", instrument_id);
        let (emitter, mut receiver) = test_emitter();
        let fill_tracker = Arc::new(OrderFillTrackerMap::new());
        let settlement = SettlementRegistry::new(account_id);
        let pending_submits = PendingSubmitTracker::default();
        let pending_cancels = PendingCancelTracker::default();
        let order_contexts = OrderContextRegistry::default();
        let mut trade = test_taker_trade(asset_id, venue_order_id, "5", "0.50");
        trade.status = PolymarketTradeStatus::Matched;
        let mut instrument = instrument;
        bind_instrument_to_user_trade(&mut instrument, &trade);
        let token_instruments = AtomicMap::new();
        token_instruments.insert(asset_id, Arc::new(instrument));
        settlement.begin_session();
        settlement.note_order_submitted(venue_order_id);

        let ctx = WsDispatchContext {
            signer_type: crate::common::enums::PolymarketSignerType::Owner,
            token_instruments: &token_instruments,
            fill_tracker: &fill_tracker,
            settlement: &settlement,
            pending_submits: &pending_submits,
            order_contexts: &order_contexts,
            emitter: &emitter,
            account_id,
            clock: nautilus_core::time::get_atomic_clock_realtime(),
            user_address: "0xtest",
            user_api_key: "00000000-0000-0000-0000-000000000001",
        };

        let mut state = WsDispatchState::default();
        dispatch_user_message(&UserWsMessage::Trade(trade.clone()), &ctx, &mut state);
        let buffered = fill_tracker.has_pending_fill(&venue_order_id);
        trade.status = PolymarketTradeStatus::Failed;
        dispatch_user_message(&UserWsMessage::Trade(trade.clone()), &ctx, &mut state);
        let mut response: OrderResponse = load("http_order_response_ok.json");
        response.order_id = Some(venue_order_id.to_string());

        handle_order_response(
            response,
            &order,
            venue_order_id,
            &emitter,
            nautilus_core::time::get_atomic_clock_realtime(),
            &fill_tracker,
            &settlement,
            &order_contexts,
            &Mutex::default(),
            &pending_cancels,
            None,
        );

        let events: Vec<ExecutionEvent> = std::iter::from_fn(|| receiver.try_recv().ok()).collect();
        assert!(buffered);
        assert!(
            matches!(
                events.as_slice(),
                [ExecutionEvent::Order(OrderEventAny::Accepted(_))]
            ),
            "expected only the acceptance, was {events:?}"
        );
        assert_eq!(
            fill_tracker.get_cumulative_filled(&venue_order_id),
            Some(Quantity::zero(size_precision))
        );
        assert_eq!(
            leg_application(&settlement, &TradeId::from(trade.id.as_str())),
            Some(LegApplication::Absent)
        );
        assert_eq!(settlement.pending_resolutions(), vec![trade.id.clone()]);
    }

    // A fast-filling marketable limit order whose WS taker trade arrives before the HTTP submit
    // response: the fill buffers (order not yet registered), then the submit response registers and
    // drains it under one tracker lock. A later FAILED update must still find and void that fill.
    #[rstest]
    fn test_ws_taker_fill_before_submit_response_can_be_voided_after_drain() {
        let instrument = test_instrument();
        let instrument_id = instrument.id();
        let asset_id = instrument_id.symbol.inner();
        let size_precision = instrument.size_precision();
        let price_precision = instrument.price_precision();
        let account_id = AccountId::from("POLY-001");
        let venue_order_id = VenueOrderId::from("0xrace-taker-fill");

        let mut order = OrderAny::Limit(LimitOrder::new(
            TraderId::from("TESTER-001"),
            StrategyId::from("S-001"),
            instrument_id,
            ClientOrderId::from("O-RACE-FILL"),
            OrderSide::Buy,
            Quantity::new(5.192100, size_precision),
            Price::new(0.963, price_precision),
            TimeInForce::Fok,
            None,
            false,
            false,
            false,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
        ));
        order
            .apply(TestOrderEventStubs::submitted(&order, account_id))
            .unwrap();

        let (emitter, mut receiver) = test_emitter();
        let fill_tracker = Arc::new(OrderFillTrackerMap::new());
        let settlement = SettlementRegistry::new(AccountId::from("POLY-001"));
        let pending_submits = PendingSubmitTracker::default();
        let pending_cancels = PendingCancelTracker::default();
        let order_contexts = OrderContextRegistry::default();

        // Step 1: the WS taker trade arrives BEFORE the submit response. The order is not yet
        // registered, so the fill buffers in the tracker rather than emitting.
        let mut trade = test_taker_trade(asset_id, venue_order_id, "5.192081", "0.963");
        trade.status = PolymarketTradeStatus::Matched;
        let mut instrument = instrument;
        bind_instrument_to_user_trade(&mut instrument, &trade);
        let token_instruments = AtomicMap::new();
        token_instruments.insert(asset_id, Arc::new(instrument));
        // A connected client notes the expected venue order ID before the submit request leaves
        settlement.begin_session();
        settlement.note_order_submitted(venue_order_id);

        let ctx = WsDispatchContext {
            signer_type: crate::common::enums::PolymarketSignerType::Owner,
            token_instruments: &token_instruments,
            fill_tracker: &fill_tracker,
            settlement: &settlement,
            pending_submits: &pending_submits,
            order_contexts: &order_contexts,
            emitter: &emitter,
            account_id,
            clock: nautilus_core::time::get_atomic_clock_realtime(),
            user_address: "0xtest",
            user_api_key: "00000000-0000-0000-0000-000000000001",
        };

        let mut state = WsDispatchState::default();
        dispatch_user_message(&UserWsMessage::Trade(trade.clone()), &ctx, &mut state);

        assert!(
            fill_tracker.has_pending_fill(&venue_order_id),
            "fill must buffer while the order is unregistered",
        );

        // Step 2: the submit response arrives, registers the order, and drains the buffered fill
        // Reuse the captured delayed response shape with the race-specific order ID
        let mut response: OrderResponse = load("http_order_response_ok.json");
        response.order_id = Some(venue_order_id.to_string());
        assert!(
            handle_order_response(
                response,
                &order,
                venue_order_id,
                &emitter,
                nautilus_core::time::get_atomic_clock_realtime(),
                &fill_tracker,
                &settlement,
                &order_contexts,
                &Mutex::default(),
                &pending_cancels,
                None,
            )
            .is_none()
        );

        let accepted = match receiver.try_recv().expect("expected accepted event") {
            ExecutionEvent::Order(event @ OrderEventAny::Accepted(_)) => event,
            other => panic!("expected accepted event, was {other:?}"),
        };

        let filled = match receiver.try_recv().expect("expected filled event") {
            ExecutionEvent::Order(event @ OrderEventAny::Filled(_)) => {
                if let OrderEventAny::Filled(ref fill) = event {
                    assert_eq!(fill.venue_order_id, venue_order_id);
                    assert_eq!(fill.last_qty, Quantity::new(5.192081, size_precision));
                    let info = fill.info.as_ref().expect("expected trade metadata");
                    assert_eq!(info.get(&Ustr::from("id")), Some(&Ustr::from("trade-race")));
                }

                event
            }
            other => panic!("expected filled event, was {other:?}"),
        };

        let filled_event_id = match &filled {
            OrderEventAny::Filled(fill) => fill.event_id,
            _ => unreachable!(),
        };

        order.apply(accepted).unwrap();
        order.apply(filled.clone()).unwrap();
        assert_eq!(order.status(), OrderStatus::PartiallyFilled);
        assert!(!fill_tracker.has_pending_fill(&venue_order_id));

        if let OrderEventAny::Filled(fill) = &filled {
            let _ = settlement.observe_fill_applied(fill);
        }

        trade.status = PolymarketTradeStatus::Failed;
        let failed_signals =
            dispatch_user_message(&UserWsMessage::Trade(trade.clone()), &ctx, &mut state);
        assert!(failed_signals.is_none());
        assert!(receiver.try_recv().is_err());

        let mut rest_failed: PolymarketTradeReport = load("http_trade_report.json");
        rest_failed.id = trade.id.clone();
        rest_failed.taker_order_id = trade.taker_order_id.clone();
        rest_failed.asset_id = trade.asset_id;
        rest_failed.market = trade.market;
        rest_failed.outcome = trade.outcome;
        rest_failed.status = PolymarketTradeStatus::Failed;
        rest_failed.trader_side = PolymarketLiquiditySide::Taker;
        rest_failed.owner = trade.owner.to_string();
        rest_failed.maker_address = trade.maker_address.to_string();
        let rest_evidence =
            admit_trade_evidence(TradeEvidence::Rest(&rest_failed), &ctx.admission_context())
                .expect("REST FAILED evidence admits");
        let rest_actions = settlement.admit_rest_result(&rest_evidence);
        execute_settlement_actions(
            rest_actions,
            rest_trade_info(&rest_failed).as_ref(),
            &ctx,
            &mut state,
        );

        let voided = match receiver.try_recv().expect("expected fill correction") {
            ExecutionEvent::Order(OrderEventAny::FillVoided(event)) => event,
            other => panic!("expected fill-void event, was {other:?}"),
        };

        assert_eq!(voided.trade_id, TradeId::from("trade-race"));
        assert_eq!(voided.voided_qty, Quantity::new(5.192081, size_precision));
        assert_eq!(voided.causation_id, Some(filled_event_id));
        assert!(receiver.try_recv().is_err());
    }

    // Symmetric to the fill case: a WS terminal order report (cancel) arrives before the submit
    // response and buffers (order not yet registered). The submit response registers and drains it,
    // so the cancel surfaces as `OrderCanceled` after `OrderAccepted` and carries the order to
    // `Canceled`, not orphaned in the buffer.
    #[rstest]
    #[case::unspecified(None)]
    #[case::delayed(Some(OrderResponseStatus::Delayed))]
    fn test_ws_order_report_before_submit_response_reaches_canceled(
        #[case] response_status: Option<OrderResponseStatus>,
    ) {
        let cancel_order: PolymarketUserOrder = load("ws_user_order_cancellation.json");
        let instrument = test_instrument();
        let instrument_id = instrument.id();
        let account_id = AccountId::from("POLY-001");
        let venue_order_id = VenueOrderId::from(cancel_order.id.as_str());

        let mut order = test_limit_order("O-RACE-CANCEL", instrument_id);
        order
            .apply(TestOrderEventStubs::submitted(&order, account_id))
            .unwrap();

        let (emitter, mut receiver) = test_emitter();
        let fill_tracker = Arc::new(OrderFillTrackerMap::new());
        let settlement = SettlementRegistry::new(AccountId::from("POLY-001"));
        let pending_submits = PendingSubmitTracker::default();
        let pending_cancels = PendingCancelTracker::default();
        let order_contexts = OrderContextRegistry::default();

        // Step 1: the WS cancel arrives BEFORE the submit response and buffers (order unregistered)
        let token_instruments = AtomicMap::new();
        token_instruments.insert(cancel_order.asset_id, Arc::new(instrument));

        let ctx = WsDispatchContext {
            signer_type: crate::common::enums::PolymarketSignerType::Owner,
            token_instruments: &token_instruments,
            fill_tracker: &fill_tracker,
            settlement: &settlement,
            pending_submits: &pending_submits,
            order_contexts: &order_contexts,
            emitter: &emitter,
            account_id,
            clock: nautilus_core::time::get_atomic_clock_realtime(),
            user_address: "0xtest",
            user_api_key: "test-key",
        };

        let mut state = WsDispatchState::default();
        dispatch_user_message(&UserWsMessage::Order(cancel_order), &ctx, &mut state);

        assert!(
            fill_tracker.has_pending_report(&venue_order_id),
            "report must buffer while the order is unregistered",
        );

        // Step 2: the submit response registers the order and drains the buffered cancel
        let response = OrderResponse {
            success: true,
            order_id: Some(venue_order_id.to_string()),
            status: response_status,
            making_amount: None,
            taking_amount: None,
            transaction_hashes: None,
            trade_ids: None,
            error_msg: None,
        };

        assert!(
            handle_order_response(
                response,
                &order,
                venue_order_id,
                &emitter,
                nautilus_core::time::get_atomic_clock_realtime(),
                &fill_tracker,
                &settlement,
                &order_contexts,
                &Mutex::default(),
                &pending_cancels,
                None,
            )
            .is_none()
        );

        let accepted = match receiver.try_recv().expect("expected accepted event") {
            ExecutionEvent::Order(event @ OrderEventAny::Accepted(_)) => event,
            other => panic!("expected accepted event, was {other:?}"),
        };

        let canceled = match receiver.try_recv().expect("expected canceled event") {
            ExecutionEvent::Order(event @ OrderEventAny::Canceled(_)) => event,
            other => panic!("expected canceled event, was {other:?}"),
        };

        assert_eq!(accepted.client_order_id(), order.client_order_id());
        assert_eq!(accepted.venue_order_id(), Some(venue_order_id));
        assert_eq!(canceled.client_order_id(), order.client_order_id());
        assert_eq!(canceled.venue_order_id(), Some(venue_order_id));
        assert!(receiver.try_recv().is_err());

        // Applying the drained events carries the order to Canceled: the report is not orphaned
        order.apply(accepted).unwrap();
        order.apply(canceled).unwrap();
        assert_eq!(order.status(), OrderStatus::Canceled);
        assert!(!fill_tracker.has_pending_report(&venue_order_id));
    }

    // Polymarket fills a marketable BUY by spending a USDC amount, so the share fill can exceed the
    // nominal order qty (here 12 vs 10) when it executes below the limit. The adapter must raise the
    // order qty to the actual fill (OrderUpdated) before OrderFilled, otherwise the engine drops the
    // fill as an overfill and the order orphans.
    #[rstest]
    fn test_ws_taker_overfill_bumps_order_qty_then_fills() {
        let instrument = test_instrument();
        let instrument_id = instrument.id();
        let asset_id = instrument_id.symbol.inner();
        let size_precision = instrument.size_precision();
        let price_precision = instrument.price_precision();
        let account_id = AccountId::from("POLY-001");
        let venue_order_id = VenueOrderId::from("0xoverfill-buy");

        let mut order = OrderAny::Limit(LimitOrder::new(
            TraderId::from("TESTER-001"),
            StrategyId::from("S-001"),
            instrument_id,
            ClientOrderId::from("O-OVERFILL"),
            OrderSide::Buy,
            Quantity::new(10.0, size_precision),
            Price::new(0.50, price_precision),
            TimeInForce::Fok,
            None,
            false,
            false,
            false,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
        ));
        order
            .apply(TestOrderEventStubs::submitted(&order, account_id))
            .unwrap();

        let (emitter, mut receiver) = test_emitter();
        let fill_tracker = Arc::new(OrderFillTrackerMap::new());
        let settlement = SettlementRegistry::new(AccountId::from("POLY-001"));
        let pending_submits = PendingSubmitTracker::default();
        let pending_cancels = PendingCancelTracker::default();
        let order_contexts = OrderContextRegistry::default();

        // WS taker fill of 12 shares (the marketable BUY filled below its limit) before the response.
        let trade = test_taker_trade(asset_id, venue_order_id, "12", "0.50");
        let mut instrument = instrument;
        bind_instrument_to_user_trade(&mut instrument, &trade);
        let token_instruments = AtomicMap::new();
        token_instruments.insert(asset_id, Arc::new(instrument));
        // A connected client notes the expected venue order ID before the submit request leaves
        settlement.begin_session();
        settlement.note_order_submitted(venue_order_id);

        let ctx = WsDispatchContext {
            signer_type: crate::common::enums::PolymarketSignerType::Owner,
            token_instruments: &token_instruments,
            fill_tracker: &fill_tracker,
            settlement: &settlement,
            pending_submits: &pending_submits,
            order_contexts: &order_contexts,
            emitter: &emitter,
            account_id,
            clock: nautilus_core::time::get_atomic_clock_realtime(),
            user_address: "0xtest",
            user_api_key: "00000000-0000-0000-0000-000000000001",
        };

        let mut state = WsDispatchState::default();
        dispatch_user_message(&UserWsMessage::Trade(trade), &ctx, &mut state);

        let response = OrderResponse {
            success: true,
            order_id: Some(venue_order_id.to_string()),
            status: None,
            making_amount: None,
            taking_amount: None,
            transaction_hashes: None,
            trade_ids: None,
            error_msg: None,
        };

        handle_order_response(
            response,
            &order,
            venue_order_id,
            &emitter,
            nautilus_core::time::get_atomic_clock_realtime(),
            &fill_tracker,
            &settlement,
            &order_contexts,
            &Mutex::default(),
            &pending_cancels,
            None,
        );

        let accepted = match receiver.try_recv().expect("expected accepted event") {
            ExecutionEvent::Order(event @ OrderEventAny::Accepted(_)) => event,
            other => panic!("expected accepted event, was {other:?}"),
        };

        // The overfill must raise the order qty to 12 before the fill is applied.
        let updated = match receiver.try_recv().expect("expected updated event") {
            ExecutionEvent::Order(event @ OrderEventAny::Updated(_)) => {
                if let OrderEventAny::Updated(ref u) = event {
                    assert_eq!(u.quantity, Quantity::new(12.0, size_precision));
                }

                event
            }
            other => panic!("expected updated event raising qty to the fill, was {other:?}"),
        };

        let filled = match receiver.try_recv().expect("expected filled event") {
            ExecutionEvent::Order(event @ OrderEventAny::Filled(_)) => {
                if let OrderEventAny::Filled(ref fill) = event {
                    assert_eq!(fill.last_qty, Quantity::new(12.0, size_precision));
                }

                event
            }
            other => panic!("expected filled event, was {other:?}"),
        };

        order.apply(accepted).unwrap();
        order.apply(updated).unwrap();
        order.apply(filled).unwrap();
        assert_eq!(order.quantity(), Quantity::new(12.0, size_precision));
        assert_eq!(order.status(), OrderStatus::Filled);
    }

    // An empty orderID with no reason is ambiguous: it must not panic constructing a VenueOrderId,
    // and with nothing to report it stays on the warn branch (no event) for reconciliation.
    #[rstest]
    fn test_batch_leg_empty_order_id_no_reason_does_not_panic() {
        let instrument = test_instrument();
        let instrument_id = instrument.id();
        let order = test_limit_order("O-BATCH-EMPTY", instrument_id);
        let (emitter, mut receiver) = test_emitter();
        let fill_tracker = Arc::new(OrderFillTrackerMap::new());
        let settlement = SettlementRegistry::new(AccountId::from("POLY-001"));
        let pending_cancels = PendingCancelTracker::default();
        let order_contexts = OrderContextRegistry::default();

        let response = OrderResponse {
            success: true,
            order_id: Some(String::new()),
            status: None,
            making_amount: None,
            taking_amount: None,
            transaction_hashes: None,
            trade_ids: None,
            error_msg: None,
        };

        assert!(
            handle_order_response(
                response,
                &order,
                VenueOrderId::from("0xexpected"),
                &emitter,
                nautilus_core::time::get_atomic_clock_realtime(),
                &fill_tracker,
                &settlement,
                &order_contexts,
                &Mutex::default(),
                &pending_cancels,
                None,
            )
            .is_none()
        );

        // The empty id routes to the warn branch: no order events emitted
        assert!(receiver.try_recv().is_err());
    }

    // The batch endpoint reports a rejected leg as success=true with an empty orderID and the reason
    // in error_msg (live: a naked SELL rejected for no balance). Surface it as OrderRejected fast,
    // carrying due_post_only when the reason is a post-only crossing.
    #[rstest]
    #[case("not enough balance / allowance: the balance is not enough", false)]
    #[case("invalid post-only order: order crosses book", true)]
    fn test_batch_leg_empty_order_id_with_reason_rejects(
        #[case] reason: &str,
        #[case] expected_post_only: bool,
    ) {
        let instrument = test_instrument();
        let order = test_limit_order("O-BATCH-REJECT", instrument.id());
        let (emitter, mut receiver) = test_emitter();
        let fill_tracker = Arc::new(OrderFillTrackerMap::new());
        let settlement = SettlementRegistry::new(AccountId::from("POLY-001"));
        let pending_cancels = PendingCancelTracker::default();
        let order_contexts = OrderContextRegistry::default();

        let response = OrderResponse {
            success: true,
            order_id: Some(String::new()),
            status: None,
            making_amount: None,
            taking_amount: None,
            transaction_hashes: None,
            trade_ids: None,
            error_msg: Some(reason.to_string()),
        };

        assert!(
            handle_order_response(
                response,
                &order,
                VenueOrderId::from("0xexpected"),
                &emitter,
                nautilus_core::time::get_atomic_clock_realtime(),
                &fill_tracker,
                &settlement,
                &order_contexts,
                &Mutex::default(),
                &pending_cancels,
                None,
            )
            .is_none()
        );

        match receiver.try_recv().expect("expected rejected event") {
            ExecutionEvent::Order(OrderEventAny::Rejected(event)) => {
                assert_eq!(event.reason, reason);
                assert_eq!(event.due_post_only, expected_post_only);
            }
            other => panic!("expected rejected event, was {other:?}"),
        }
    }

    // A post-only limit rejected for crossing the book must surface due_post_only=true so strategies
    // can distinguish it from other venue rejections; any other reason stays false.
    #[rstest]
    #[case("invalid post-only order: order crosses book", true)]
    #[case("not enough balance / allowance", false)]
    fn test_submit_reject_flags_post_only_crossing(
        #[case] reason: &str,
        #[case] expected_post_only: bool,
    ) {
        let instrument = test_instrument();
        let instrument_id = instrument.id();
        let order = test_limit_order("O-REJECT", instrument_id);
        let (emitter, mut receiver) = test_emitter();
        let fill_tracker = Arc::new(OrderFillTrackerMap::new());
        let settlement = SettlementRegistry::new(AccountId::from("POLY-001"));
        let pending_cancels = PendingCancelTracker::default();
        let order_contexts = OrderContextRegistry::default();

        let response = OrderResponse {
            success: false,
            order_id: None,
            status: None,
            making_amount: None,
            taking_amount: None,
            transaction_hashes: None,
            trade_ids: None,
            error_msg: Some(reason.to_string()),
        };

        assert!(
            handle_order_response(
                response,
                &order,
                VenueOrderId::from("0xexpected"),
                &emitter,
                nautilus_core::time::get_atomic_clock_realtime(),
                &fill_tracker,
                &settlement,
                &order_contexts,
                &Mutex::default(),
                &pending_cancels,
                None,
            )
            .is_none()
        );

        match receiver.try_recv().expect("expected rejected event") {
            ExecutionEvent::Order(OrderEventAny::Rejected(event)) => {
                assert_eq!(event.reason, reason);
                assert_eq!(event.due_post_only, expected_post_only);
            }
            other => panic!("expected rejected event, was {other:?}"),
        }
    }

    // Live path: a single-order post-only crossing rejection arrives as an HTTP 400 error and is
    // emitted via reject_submit_order, not the success=false branch, so the flag must be set here
    // too. The reason carries the venue message that the HTTP path wraps.
    #[rstest]
    #[case("invalid post-only order: order crosses book", true)]
    #[case("invalid post-only order: unsupported tick size", false)]
    #[case("Invalid post-only order: order crosses book", false)]
    #[case("invalid post-only order: order crosses book now", false)]
    #[case("HTTP error 400: invalid post-only order: order crosses book", false)]
    #[case("not enough balance / allowance", false)]
    fn test_reject_submit_order_flags_post_only_crossing(
        #[case] reason: &str,
        #[case] expected_post_only: bool,
    ) {
        let instrument = test_instrument();
        let order = test_limit_order("O-REJECT-SUBMIT", instrument.id());
        let (emitter, mut receiver) = test_emitter();
        let pending_cancels = PendingCancelTracker::default();
        pending_cancels.insert(order.client_order_id(), None);

        reject_submit_order(
            &order,
            reason,
            &emitter,
            nautilus_core::time::get_atomic_clock_realtime(),
            &pending_cancels,
            None,
        );

        match receiver.try_recv().expect("expected rejected event") {
            ExecutionEvent::Order(OrderEventAny::Rejected(event)) => {
                assert_eq!(event.reason, reason);
                assert_eq!(event.due_post_only, expected_post_only);
            }
            other => panic!("expected rejected event, was {other:?}"),
        }

        // The reject funnel clears any tracked pending cancel for the order
        assert!(!pending_cancels.contains(&order.client_order_id()));
    }

    #[rstest]
    fn test_reject_submit_order_sanitizes_reason_before_classification() {
        let instrument = test_instrument();
        let order = test_limit_order("O-REJECT-SANITIZE", instrument.id());
        let (emitter, mut receiver) = test_emitter();
        let pending_cancels = PendingCancelTracker::default();

        reject_submit_order(
            &order,
            "  invalid post-only order:\norder crosses book  ",
            &emitter,
            nautilus_core::time::get_atomic_clock_realtime(),
            &pending_cancels,
            None,
        );

        match receiver.try_recv().expect("expected rejected event") {
            ExecutionEvent::Order(OrderEventAny::Rejected(event)) => {
                assert_eq!(event.reason, "invalid post-only order: order crosses book");
                assert!(event.due_post_only);
            }
            other => panic!("expected rejected event, was {other:?}"),
        }
    }
}
