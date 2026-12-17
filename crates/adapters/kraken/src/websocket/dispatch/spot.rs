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

//! WebSocket execution dispatch for the Kraken Spot v2 API.
//!
//! A single spot execution can carry both a status update (handled via the
//! order event path) and a fill (when `exec_id` is present, handled via the
//! fill path). Tracked orders emit typed events; external orders fall through
//! to reports.

use std::{borrow::Cow, sync::Arc};

use nautilus_common::messages::ExecutionReport;
use nautilus_core::{AtomicMap, UUID4, UnixNanos};
use nautilus_live::ExecutionEventEmitter;
use nautilus_model::{
    enums::{OrderSide, OrderStatus, OrderType, TimeInForce},
    events::{
        OrderAccepted, OrderCanceled, OrderEventAny, OrderExpired, OrderTriggered, OrderUpdated,
    },
    identifiers::{AccountId, ClientOrderId, InstrumentId, VenueOrderId},
    instruments::{Instrument, InstrumentAny},
    reports::{FillReport, OrderStatusReport},
    types::{Price, Quantity},
};
use rust_decimal::Decimal;
use ustr::Ustr;

use super::{
    OrderIdentity, StartupReadFill, UnlinkedCloses, WsDispatchState, ensure_accepted_emitted,
    fill_report_to_order_filled, resolve_client_order_id,
};
use crate::{
    common::lookup_instrument_in_snapshot,
    websocket::spot_v2::{
        enums::KrakenExecType,
        messages::{KrakenWsExecutionData, KrakenWsExecutionTriggers},
        parse::{RetainedOrderFields, parse_ws_fill_report, parse_ws_retained_order_status_report},
    },
};

/// What the dispatch keeps of a spot order this client does not track: the fields its frames
/// stated, and whether one reported it triggered.
#[derive(Clone, Debug, Default)]
pub(crate) struct SpotOrderShape {
    retained: RetainedOrderFields,
    triggered: bool,
}

/// Dispatches a Kraken Spot v2 execution message.
#[expect(clippy::too_many_arguments)]
pub fn execution(
    exec: &KrakenWsExecutionData,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    instruments: &Arc<AtomicMap<InstrumentId, InstrumentAny>>,
    truncated_id_map: &Arc<AtomicMap<String, ClientOrderId>>,
    order_qty_cache: &Arc<AtomicMap<String, Decimal>>,
    account_id: AccountId,
    ts_init: UnixNanos,
) {
    execution_locked(
        exec,
        state,
        &mut state.unlinked_closes.lock(),
        emitter,
        instruments,
        truncated_id_map,
        order_qty_cache,
        account_id,
        ts_init,
    );
}

#[expect(clippy::too_many_arguments)]
fn execution_locked(
    exec: &KrakenWsExecutionData,
    state: &WsDispatchState,
    unlinked_closes: &mut UnlinkedCloses,
    emitter: &ExecutionEventEmitter,
    instruments: &Arc<AtomicMap<InstrumentId, InstrumentAny>>,
    truncated_id_map: &Arc<AtomicMap<String, ClientOrderId>>,
    order_qty_cache: &Arc<AtomicMap<String, Decimal>>,
    account_id: AccountId,
    ts_init: UnixNanos,
) {
    if let Some(order_type) = exec.order_type {
        state.record_venue_order_type(&exec.order_id, order_type);
    }

    execution_inner(
        exec,
        state,
        unlinked_closes,
        emitter,
        instruments,
        truncated_id_map,
        order_qty_cache,
        account_id,
        ts_init,
    );

    let is_terminal = is_terminal_exec_type(exec.exec_type);

    // Kraken frees a client order ID once its order closes, and a `trade` frame can complete an
    // order ahead of its `filled` frame
    if let Some(cid) = state.lookup_order_client_id(&exec.order_id)
        && (is_terminal || (state.filled_orders.contains(&cid) && !state.is_submitted(&cid)))
    {
        state.record_closed_venue_order_id(cid, &exec.order_id);

        if !is_terminal {
            state.bound_link(&exec.order_id);
        }
    }

    // Run terminal cache cleanup regardless of which early return the inner
    // dispatch hit (symbol miss, instrument miss, stale-filled suppression,
    // parse error). Keying eviction off `exec.order_id` means it does not
    // depend on `cl_ord_id` or identity resolution succeeding.
    if is_terminal {
        state.forget_order_symbol(&exec.order_id);
        state.forget_order_client_id(&exec.order_id);
        state.forget_spot_order_shape(&exec.order_id);
        state.forget_venue_order_type(&exec.order_id);
        state.forget_reusing_venue_order_id(&exec.order_id);
    }
}

/// Links a venue order to the submitted order its REST reply names, and dispatches the venue
/// order's terminal frame if the stream delivered that first.
#[expect(clippy::too_many_arguments)]
pub(crate) fn link_submitted_order(
    venue_order_id: VenueOrderId,
    client_order_id: ClientOrderId,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    instruments: &Arc<AtomicMap<InstrumentId, InstrumentAny>>,
    truncated_id_map: &Arc<AtomicMap<String, ClientOrderId>>,
    order_qty_cache: &Arc<AtomicMap<String, Decimal>>,
    account_id: AccountId,
    ts_init: UnixNanos,
) {
    let mut unlinked_closes = state.unlinked_closes.lock();
    state.cache_submitted_order(venue_order_id, client_order_id);

    if let Some(exec) = unlinked_closes.remove(&venue_order_id.to_string()) {
        execution_locked(
            &exec,
            state,
            &mut unlinked_closes,
            emitter,
            instruments,
            truncated_id_map,
            order_qty_cache,
            account_id,
            ts_init,
        );
    }
}

/// Returns whether a frame resolves to an order dispatch tracks, as `execution` resolves it, without
/// caching anything.
pub(crate) fn resolves_to_tracked_order(
    exec: &KrakenWsExecutionData,
    state: &WsDispatchState,
    truncated_id_map: &Arc<AtomicMap<String, ClientOrderId>>,
) -> bool {
    let is_own_id = |cid: &ClientOrderId| !state.is_id_of_other_venue_order(cid, &exec.order_id);

    state
        .lookup_order_client_id(&exec.order_id)
        .filter(is_own_id)
        .or_else(|| {
            exec.cl_ord_id
                .as_deref()
                .filter(|_| !state.is_reusing_venue_order_id(&exec.order_id))
                .and_then(|id| resolve_client_order_id(id, truncated_id_map))
                .filter(is_own_id)
        })
        .is_some_and(|cid| state.order_identities.contains_key(&cid))
}

#[expect(clippy::too_many_arguments)]
fn execution_inner(
    exec: &KrakenWsExecutionData,
    state: &WsDispatchState,
    unlinked_closes: &mut UnlinkedCloses,
    emitter: &ExecutionEventEmitter,
    instruments: &Arc<AtomicMap<InstrumentId, InstrumentAny>>,
    truncated_id_map: &Arc<AtomicMap<String, ClientOrderId>>,
    order_qty_cache: &Arc<AtomicMap<String, Decimal>>,
    account_id: AccountId,
    ts_init: UnixNanos,
) {
    let echoed_id = exec
        .cl_ord_id
        .as_deref()
        .and_then(|id| resolve_client_order_id(id, truncated_id_map));
    let linked_id = state.lookup_order_client_id(&exec.order_id);

    // Kraken keeps an order's venue order ID through an amend, so another venue order under the
    // `cl_ord_id` of a restored or closed order is a new order reusing it, which dispatches by its
    // own venue order ID alone unless this client submitted it. It keeps dispatching that way
    // until it closes, however long the closed order is remembered
    let reused_id = linked_id
        .into_iter()
        .chain(echoed_id)
        .find(|cid| state.is_id_of_other_venue_order(cid, &exec.order_id))
        .or_else(|| echoed_id.filter(|_| state.is_reusing_venue_order_id(&exec.order_id)));
    let unlinked;
    let (exec, echoed_id) = if let Some(cid) = reused_id {
        log::warn!(
            "Kraken Spot order {} reuses the client order ID of order {cid}, \
             dispatching it without the client order ID",
            exec.order_id,
        );
        state.record_reusing_venue_order_id(&exec.order_id);

        // An echo can link the order before the reuse is known
        if linked_id == Some(cid) {
            state.forget_order_client_id(&exec.order_id);
        }
        unlinked = KrakenWsExecutionData {
            cl_ord_id: None,
            ..exec.clone()
        };
        (&unlinked, None)
    } else {
        (exec, echoed_id)
    };

    // Resolve the trading symbol. Per Kraken's executions docs, follow-up
    // frames (`new`, `amended`, `restated`, `status`) carry only changed
    // fields and omit `symbol`. Recover it from the venue order's cached symbol
    // or the identity linked by its REST submission.
    let cached_symbol;
    let symbol = match exec.symbol.as_deref() {
        Some(s) => {
            state.cache_order_symbol(&exec.order_id, s);
            s
        }
        None => match state.lookup_order_symbol(&exec.order_id).or_else(|| {
            let cid = state.lookup_order_client_id(&exec.order_id)?;
            state
                .lookup_identity(&cid)
                .map(|identity| identity.instrument_id.symbol.to_string())
        }) {
            Some(s) => {
                cached_symbol = s;
                cached_symbol.as_str()
            }
            None => {
                log::debug!(
                    "Execution message without symbol and no cached mapping: \
                     exec_type={:?}, order_id={}",
                    exec.exec_type,
                    exec.order_id
                );

                // Only a close waits for the REST reply: an acceptance dispatched that late would
                // end a cancel or amend sent since
                if is_terminal_exec_type(exec.exec_type) {
                    unlinked_closes.insert(exec.order_id.clone(), Box::new(exec.clone()));
                }

                return;
            }
        },
    };
    let instruments = instruments.load();
    let Some(instrument) = lookup_instrument_in_snapshot(&instruments, symbol) else {
        log::warn!("No instrument for symbol: {symbol}");
        return;
    };

    // Mirror the existing behavior: cache the order quantity by truncated cli
    // ord id so the parser can fall back to it for quote-quantity orders. An
    // echo that names no order keys nothing, since unrelated orders can share it.
    // A closing or closed order's frame leaves the quantity to the next order
    // under its `cl_ord_id`.
    let qty_key = exec.cl_ord_id.as_ref().filter(|_| echoed_id.is_some());
    let cached_qty = qty_key.and_then(|id| order_qty_cache.load().get(id).copied());
    let is_closed = is_terminal_exec_type(exec.exec_type)
        || echoed_id.is_some_and(|cid| state.is_closed_venue_order(&cid, &exec.order_id));

    if let (Some(qty), Some(cl_ord_id), false) = (exec.order_qty, qty_key, is_closed) {
        order_qty_cache.insert(cl_ord_id.clone(), qty);
    }

    // Resolve the `ClientOrderId`. The venue-id cache answers first, so a venue order bound to a
    // client order ID keeps it whatever `cl_ord_id` its frames echo. Otherwise a frame's valid
    // `cl_ord_id` resolves through the truncation map and seeds the cache so later delta frames
    // (which routinely omit `cl_ord_id`) can recover it; without the cache a tracked order's delta
    // `new` would fall through to the untracked report path and the strategy would never see
    // `OrderAccepted` (issue #4051).
    let resolved_id = state.lookup_order_client_id(&exec.order_id).or(echoed_id);

    if let Some(cid) = resolved_id {
        state.cache_order_client_id(&exec.order_id, cid);
    }

    // Stale-report suppression for previously-tracked orders that already
    // reached the filled terminal state. Once this client submits the ID again,
    // only the frames of a venue order known to have closed are stale. The link
    // stays for the order's later frames that omit `cl_ord_id`.
    if let Some(cid) = resolved_id
        && state.filled_orders.contains(&cid)
        && (!state.is_submitted(&cid) || state.is_closed_venue_order(&cid, &exec.order_id))
    {
        state.bound_link(&exec.order_id);
        log::debug!(
            "Skipping stale spot execution for filled order: cid={cid}, order_id={}",
            exec.order_id,
        );
        return;
    }

    let identity = resolved_id.and_then(|cid| state.lookup_identity(&cid));

    // Nothing else removes the link of an order dispatch does not track when its terminal frame is
    // lost
    if identity.is_none() && resolved_id.is_some() {
        state.bound_link(&exec.order_id);
    }

    if identity.is_none()
        && shaped_execution(
            exec,
            resolved_id,
            instrument,
            cached_qty,
            state,
            emitter,
            account_id,
            ts_init,
        )
    {
        return;
    }

    let status_frame =
        tracked_trigger_frame(exec, resolved_id.filter(|_| identity.is_some()), state);

    // Status update. A tracked order's frame can omit its type and quantity, which its identity
    // holds. The identity carries the latest quantity the venue confirmed, which a `cl_ord_id` the
    // frame echoes can predate.
    match parse_ws_retained_order_status_report(
        &status_frame,
        None,
        identity.as_ref().map(|identity| identity.order_type),
        instrument,
        account_id,
        identity
            .as_ref()
            .map(|identity| identity.quantity.as_decimal())
            .or(cached_qty),
        ts_init,
    ) {
        Ok(mut report) => {
            if let Some(cid) = resolved_id {
                report = report.with_client_order_id(cid);
            }

            if let (Some(client_order_id), Some(identity)) = (resolved_id, identity.as_ref()) {
                status_tracked(
                    &report,
                    exec.exec_type,
                    exec.exec_id.is_some(),
                    exec.order_qty.is_some(),
                    client_order_id,
                    identity,
                    state,
                    emitter,
                    account_id,
                    ts_init,
                );
            } else {
                emitter.send_order_status_report(report);
            }
        }
        Err(e) => log::error!("Failed to parse order status report: {e}"),
    }

    // Fill (when present).
    if exec.exec_id.is_some() {
        match parse_ws_fill_report(exec, instrument, account_id, ts_init) {
            Ok(mut report) => {
                if let Some(cid) = resolved_id {
                    report.client_order_id = Some(cid);
                }

                if let (Some(client_order_id), Some(identity)) = (resolved_id, identity.as_ref()) {
                    route_tracked_fill(
                        report,
                        exec.cum_qty,
                        client_order_id,
                        identity,
                        instrument,
                        state,
                        emitter,
                        account_id,
                        ts_init,
                    );
                } else {
                    if state.check_and_insert_trade(report.trade_id) {
                        log::debug!(
                            "Skipping duplicate external spot fill: trade_id={}",
                            report.trade_id
                        );
                        return;
                    }
                    emitter.send_fill_report(report);
                }
            }
            Err(e) => log::error!("Failed to parse fill report: {e}"),
        }
    }
}

fn tracked_trigger_frame<'a>(
    exec: &'a KrakenWsExecutionData,
    client_order_id: Option<ClientOrderId>,
    state: &WsDispatchState,
) -> Cow<'a, KrakenWsExecutionData> {
    let Some((client_order_id, triggers)) = client_order_id.zip(exec.triggers.as_ref()) else {
        return Cow::Borrowed(exec);
    };

    if let Some(price_type) = triggers.price_type.as_deref() {
        state.record_trigger_price_type(client_order_id, price_type == "static");
        return Cow::Borrowed(exec);
    }

    if exec.exec_type != KrakenExecType::Amended
        || triggers.price.is_none()
        || state
            .sent_prices(&client_order_id)
            .is_none_or(|sent| !sent.trigger_price_is_absolute)
    {
        return Cow::Borrowed(exec);
    }

    Cow::Owned(KrakenWsExecutionData {
        triggers: Some(KrakenWsExecutionTriggers {
            price_type: Some("static".to_string()),
            ..triggers.clone()
        }),
        ..exec.clone()
    })
}

/// Reports a frame of an untracked order completed from the order's shape. Returns false when the
/// order has no shape, leaving the frame to report only what it states.
#[expect(clippy::too_many_arguments)]
fn shaped_execution(
    exec: &KrakenWsExecutionData,
    resolved_id: Option<ClientOrderId>,
    instrument: &InstrumentAny,
    cached_qty: Option<Decimal>,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    account_id: AccountId,
    ts_init: UnixNanos,
) -> bool {
    let Some(mut shape) = state
        .spot_order_shape(&exec.order_id)
        .or_else(|| seed_order_shape(exec, instrument, account_id, cached_qty, ts_init))
    else {
        return false;
    };

    let fill = if exec.exec_type == KrakenExecType::Trade {
        match parse_ws_fill_report(exec, instrument, account_id, ts_init) {
            Ok(mut fill) => {
                if let Some(cid) = resolved_id {
                    fill.client_order_id = Some(cid);
                }

                shape.retained.record_fill(&fill);
                Some(fill)
            }
            Err(e) => {
                log::error!("Failed to parse fill report: {e}");
                return true;
            }
        }
    } else {
        None
    };

    shape.retained.merge(exec);
    let status = match parse_ws_retained_order_status_report(
        exec,
        Some(&shape.retained),
        None,
        instrument,
        account_id,
        cached_qty,
        ts_init,
    ) {
        Ok(mut report) => {
            if let Some(cid) = resolved_id {
                report = report.with_client_order_id(cid);
            }
            report.order_status = untracked_order_status(&report, &shape);
            shape.triggered |= report.order_status == OrderStatus::Triggered;
            report
        }
        Err(e) => {
            log::error!("Failed to parse order status report: {e}");
            return true;
        }
    };

    route_shaped_report(exec, status, fill, shape, state, emitter);
    true
}

fn route_shaped_report(
    exec: &KrakenWsExecutionData,
    status: OrderStatusReport,
    fill: Option<FillReport>,
    shape: SpotOrderShape,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
) {
    let trade_id = fill.as_ref().map(|fill| fill.trade_id);
    // Apply order terms before fills even when REST has already booked fills this stream missed
    let report = ExecutionReport::OrderWithFills(Box::new(status), fill.into_iter().collect());
    let route = || emitter.try_send_execution_report(report);
    let result = match trade_id {
        Some(trade_id) => state.route_trade(trade_id, route),
        None => route().map(|()| true),
    };

    match result {
        Ok(true) => state.store_spot_order_shape(&exec.order_id, shape),
        Ok(false) => log::debug!("Skipping duplicate external spot fill: {trade_id:?}"),
        Err(e) => log::warn!("{e}"),
    }
}

/// Returns the shape of an untracked order from its `pending_new` frame or its open-orders
/// snapshot entry, when the engine can build the order from it.
fn seed_order_shape(
    exec: &KrakenWsExecutionData,
    instrument: &InstrumentAny,
    account_id: AccountId,
    cached_qty: Option<Decimal>,
    ts_init: UnixNanos,
) -> Option<SpotOrderShape> {
    // A snapshot entry states the whole order as `new`; an update's `new` frame states too little
    // to build the order from
    if !matches!(
        exec.exec_type,
        KrakenExecType::PendingNew | KrakenExecType::New
    ) {
        return None;
    }
    let mut shape = SpotOrderShape::default();
    shape.retained.merge(exec);
    let report = parse_ws_retained_order_status_report(
        exec,
        Some(&shape.retained),
        None,
        instrument,
        account_id,
        cached_qty,
        ts_init,
    )
    .ok()?;
    can_create_order(&report).then_some(shape)
}

/// Restates a Kraken status the engine cannot apply to an order it holds as external.
fn untracked_order_status(report: &OrderStatusReport, shape: &SpotOrderShape) -> OrderStatus {
    match report.order_status {
        // `pending_new` is an order Kraken has validated, and the engine creates an external
        // order only from an accepted or later status.
        OrderStatus::Submitted => OrderStatus::Accepted,
        // A triggered order's limit reaching the book reports `new`; once filled, the engine holds
        // the order partially filled, which has no triggered transition.
        OrderStatus::Accepted if shape.triggered && report.filled_qty.is_zero() => {
            OrderStatus::Triggered
        }
        // A trade can state `partially_filled` for the fill that completes the order
        OrderStatus::PartiallyFilled if report.filled_qty >= report.quantity => OrderStatus::Filled,
        OrderStatus::Filled if report.filled_qty < report.quantity => OrderStatus::PartiallyFilled,
        status => status,
    }
}

/// Returns whether the engine can build an external order from `report`, by the fields each order
/// type's constructor requires.
fn can_create_order(report: &OrderStatusReport) -> bool {
    let Some(side) = report.order_side else {
        return false;
    };

    if !report.quantity.is_positive() || report.display_qty.is_some_and(|qty| qty > report.quantity)
    {
        return false;
    }

    if report.time_in_force == TimeInForce::Gtd
        && (report.order_type == OrderType::Market || report.expire_time.unwrap_or_default() == 0)
    {
        return false;
    }

    let has_trigger = report.trigger_price.is_some() && report.trigger_type.is_some();
    match report.order_type {
        OrderType::Market => true,
        OrderType::Limit => report.price.is_some(),
        OrderType::StopMarket | OrderType::MarketIfTouched => has_trigger,
        OrderType::StopLimit => report.price.is_some() && has_trigger,
        OrderType::LimitIfTouched => {
            has_trigger
                && match (report.price, report.trigger_price, side) {
                    (Some(price), Some(trigger), OrderSide::Buy) => trigger <= price,
                    (Some(price), Some(trigger), OrderSide::Sell) => trigger >= price,
                    _ => false,
                }
        }
        _ => false,
    }
}

#[expect(clippy::too_many_arguments)]
fn status_tracked(
    report: &OrderStatusReport,
    exec_type: KrakenExecType,
    has_fill: bool,
    states_order_qty: bool,
    client_order_id: ClientOrderId,
    identity: &OrderIdentity,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    account_id: AccountId,
    ts_init: UnixNanos,
) {
    let venue_order_id = report.venue_order_id;
    let ts_event = report.ts_last;
    let trader_id = emitter.trader_id();

    // An open-orders snapshot states an order whole as `new`, with any terms that changed while
    // the stream was down
    if exec_type == KrakenExecType::New && states_order_qty {
        if state.emitted_accepted.contains(&client_order_id) {
            restate_tracked(
                report,
                client_order_id,
                identity,
                state,
                emitter,
                account_id,
                ts_init,
            );
        } else if state.in_startup_read()
            && matches!(
                report.order_status,
                OrderStatus::Accepted | OrderStatus::PartiallyFilled
            )
        {
            // The acceptance of an order in flight at the restart goes with the order's fill
            // reports, which the node applies ahead of the order events it holds back while
            // connecting
            restate_tracked_as_report(report, client_order_id, identity, state, emitter);
        }
    }

    // Amended (user modify) and Restated (engine adjustment) both surface
    // post-modify state. Refresh the tracked terms the frame states and emit
    // OrderUpdated so the engine clears PendingUpdate.
    if matches!(
        exec_type,
        KrakenExecType::Amended | KrakenExecType::Restated
    ) && state.emitted_accepted.contains(&client_order_id)
    {
        // During the startup read the new terms go as a report, which the node applies in stream
        // order with the order's fill reports
        if state.in_startup_read() {
            restate_tracked_as_report(report, client_order_id, identity, state, emitter);
            return;
        }

        if states_order_qty {
            state.update_identity_quantity(&client_order_id, report.quantity);
        }
        state.record_sent_prices(client_order_id, report.price, report.trigger_price);
        let updated = OrderUpdated::new(
            trader_id,
            identity.strategy_id,
            identity.instrument_id,
            client_order_id,
            report.quantity,
            UUID4::new(),
            ts_event,
            ts_init,
            false,
            Some(venue_order_id),
            Some(account_id),
            report.price,
            report.trigger_price,
            None,
            false,
        );
        emitter.send_order_event(OrderEventAny::Updated(updated));
        return;
    }

    match report.order_status {
        OrderStatus::Accepted => {
            if !state.insert_accepted(client_order_id) {
                // Already accepted; this is a redundant New / Restated / Status
                // exec. The strategy already saw OrderAccepted; nothing to emit.
                return;
            }
            let accepted = OrderAccepted::new(
                trader_id,
                identity.strategy_id,
                identity.instrument_id,
                client_order_id,
                venue_order_id,
                account_id,
                UUID4::new(),
                ts_event,
                ts_init,
                false,
            );
            emitter.send_order_event(OrderEventAny::Accepted(accepted));
        }
        OrderStatus::Triggered => {
            // A reconnect's open-orders snapshot restates a triggered order
            if state.is_triggered(&client_order_id) {
                return;
            }

            // As with an amendment, during the startup read the trigger goes as a report
            if state.in_startup_read() && state.emitted_accepted.contains(&client_order_id) {
                restate_tracked_as_report(report, client_order_id, identity, state, emitter);
                return;
            }

            if !state.insert_triggered(client_order_id) {
                return;
            }

            // Stop / take-profit transition. Synthesize Accepted first if the
            // venue compressed placement and trigger into one message.
            ensure_accepted_emitted(
                client_order_id,
                venue_order_id,
                account_id,
                identity,
                state,
                emitter,
                ts_event,
                ts_init,
            );
            let triggered = OrderTriggered::new(
                trader_id,
                identity.strategy_id,
                identity.instrument_id,
                client_order_id,
                UUID4::new(),
                ts_event,
                ts_init,
                false,
                Some(venue_order_id),
                Some(account_id),
            );
            emitter.send_order_event(OrderEventAny::Triggered(triggered));
        }
        OrderStatus::PartiallyFilled => {
            // The fill itself is emitted from the trade-side of dispatch via
            // fill_tracked; nothing to do here.
        }

        // Fill dispatch handles cleanup when the report includes a fill
        OrderStatus::Filled if !has_fill => {
            report_fill_gap(report, client_order_id, identity, state, emitter);
            state.insert_filled(client_order_id);
            state.cleanup_terminal(&client_order_id);
        }
        OrderStatus::Canceled => {
            if report_close_fill_gap(report, client_order_id, state, emitter) {
                state.cleanup_terminal(&client_order_id);
                return;
            }
            ensure_accepted_emitted(
                client_order_id,
                venue_order_id,
                account_id,
                identity,
                state,
                emitter,
                ts_event,
                ts_init,
            );
            let canceled = OrderCanceled::new(
                trader_id,
                identity.strategy_id,
                identity.instrument_id,
                client_order_id,
                UUID4::new(),
                ts_event,
                ts_init,
                false,
                Some(venue_order_id),
                Some(account_id),
                report.cancel_reason.as_deref().map(Ustr::from),
            );
            emitter.send_order_event(OrderEventAny::Canceled(canceled));
            state.cleanup_terminal(&client_order_id);
        }
        OrderStatus::Expired => {
            if report_close_fill_gap(report, client_order_id, state, emitter) {
                state.cleanup_terminal(&client_order_id);
                return;
            }
            ensure_accepted_emitted(
                client_order_id,
                venue_order_id,
                account_id,
                identity,
                state,
                emitter,
                ts_event,
                ts_init,
            );
            let expired = OrderExpired::new(
                trader_id,
                identity.strategy_id,
                identity.instrument_id,
                client_order_id,
                UUID4::new(),
                ts_event,
                ts_init,
                false,
                Some(venue_order_id),
                Some(account_id),
            );
            emitter.send_order_event(OrderEventAny::Expired(expired));
            state.cleanup_terminal(&client_order_id);
        }
        _ => {}
    }
}

/// Applies a tracked order's restated terms, so the engine takes a change made while the stream was
/// down before the order's next fill.
///
/// While the startup read is open the restatement goes as a report, as the order's amendments,
/// trigger and fills do: the node applies the reports it holds back while connecting ahead of its
/// order events. After the read it goes as an `OrderUpdated` without a cause, which keeps a pending
/// cancel, and only when a term it states differs from what dispatch last sent the engine.
fn restate_tracked(
    report: &OrderStatusReport,
    client_order_id: ClientOrderId,
    identity: &OrderIdentity,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    account_id: AccountId,
    ts_init: UnixNanos,
) {
    if state.in_startup_read() {
        restate_tracked_as_report(report, client_order_id, identity, state, emitter);
    } else {
        restate_tracked_as_update(
            report,
            client_order_id,
            identity,
            state,
            emitter,
            account_id,
            ts_init,
        );
    }
}

/// Sends a tracked order's restated terms as a report, then takes the stated quantity.
///
/// The report states the fills this stream has counted, so the engine infers none from it.
fn restate_tracked_as_report(
    report: &OrderStatusReport,
    client_order_id: ClientOrderId,
    identity: &OrderIdentity,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
) {
    let mut restated = report.clone();
    restated.filled_qty = state
        .previous_filled_qty(&client_order_id)
        .unwrap_or_else(|| Quantity::zero(report.filled_qty.precision));

    // A fill the stream missed stays with REST reconciliation under its venue trade ID
    if restated.order_status == OrderStatus::PartiallyFilled && restated.filled_qty.is_zero() {
        restated.order_status = OrderStatus::Accepted;
    }

    // A triggered stop-limit's limit resting on the book restates as `new`
    if restated.order_status == OrderStatus::Accepted
        && restated.filled_qty.is_zero()
        && state.is_triggered(&client_order_id)
    {
        restated.order_status = OrderStatus::Triggered;
    }
    let (price, trigger_price) =
        restatable_prices(identity.order_type, report.price, report.trigger_price);
    restated.price = price;
    restated.trigger_price = trigger_price;

    let restatement = ExecutionReport::OrderWithFills(Box::new(restated), Vec::new());
    match emitter.try_send_execution_report(restatement) {
        Ok(()) => {
            state.update_identity_quantity(&client_order_id, report.quantity);
            state.record_sent_prices(client_order_id, price, trigger_price);

            // The engine accepts, and triggers, the order from the report
            state.insert_accepted(client_order_id);

            if report.order_status == OrderStatus::Triggered {
                state.insert_triggered(client_order_id);
            }
        }
        Err(e) => log::warn!("Failed to restate Kraken Spot order {client_order_id}: {e}"),
    }
}

/// Sends a tracked order's restated terms as an `OrderUpdated` when a term the restatement states
/// differs from what dispatch last sent the engine, then takes them. A term the restatement leaves
/// unstated is no change, and an order without recorded prices counts as changed.
fn restate_tracked_as_update(
    report: &OrderStatusReport,
    client_order_id: ClientOrderId,
    identity: &OrderIdentity,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    account_id: AccountId,
    ts_init: UnixNanos,
) {
    let (price, trigger_price) =
        restatable_prices(identity.order_type, report.price, report.trigger_price);
    let changed = report.quantity != identity.quantity
        || state.sent_prices(&client_order_id).is_none_or(|sent| {
            price.is_some_and(|price| sent.price != Some(price))
                || trigger_price.is_some_and(|trigger| sent.trigger_price != Some(trigger))
        });

    if !changed {
        return;
    }

    let updated = OrderUpdated::new(
        emitter.trader_id(),
        identity.strategy_id,
        identity.instrument_id,
        client_order_id,
        report.quantity,
        UUID4::new(),
        report.ts_last,
        ts_init,
        false,
        Some(report.venue_order_id),
        Some(account_id),
        price,
        trigger_price,
        None,
        false,
    );

    match emitter.try_send_order_event(OrderEventAny::Updated(updated)) {
        Ok(()) => {
            state.update_identity_quantity(&client_order_id, report.quantity);
            state.record_sent_prices(client_order_id, price, trigger_price);
        }
        Err(e) => log::warn!("Failed to restate Kraken Spot order {client_order_id}: {e}"),
    }
}

/// Returns the price and trigger price of a restatement that an order of `order_type` can carry,
/// as the engine validates an update. A trailing stop restates neither, since its frames can state
/// them as offsets.
fn restatable_prices(
    order_type: OrderType,
    price: Option<Price>,
    trigger_price: Option<Price>,
) -> (Option<Price>, Option<Price>) {
    match order_type {
        OrderType::Limit | OrderType::MarketToLimit => (price, None),
        OrderType::StopMarket | OrderType::MarketIfTouched => (None, trigger_price),
        OrderType::StopLimit | OrderType::LimitIfTouched => (price, trigger_price),
        OrderType::Market | OrderType::TrailingStopMarket | OrderType::TrailingStopLimit => {
            (None, None)
        }
    }
}

/// Reports a `filled` frame's cumulative quantity when this stream counted less or the order's
/// quantity differs, so the engine infers the fills the stream did not deliver and closes the
/// order at Kraken's quantity.
fn report_fill_gap(
    report: &OrderStatusReport,
    client_order_id: ClientOrderId,
    identity: &OrderIdentity,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
) {
    let cumulative = report.filled_qty;
    let counted = state
        .previous_filled_qty(&client_order_id)
        .unwrap_or_else(|| Quantity::zero(cumulative.precision));

    if !cumulative.is_positive() || (counted >= cumulative && identity.quantity == cumulative) {
        return;
    }

    let mut closed = report.clone();
    closed.quantity = cumulative;

    if let Err(e) = emitter.try_send_execution_report(ExecutionReport::Order(Box::new(closed))) {
        log::warn!("Failed to report the fill gap of Kraken Spot order {client_order_id}: {e}");
    }
}

/// Reports a tracked order's cancel or expiry when its frame states a cumulative filled quantity
/// beyond the fills this stream counted, so the engine infers the fills the stream did not deliver
/// as it closes the order. Returns whether it sent the report.
fn report_close_fill_gap(
    report: &OrderStatusReport,
    client_order_id: ClientOrderId,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
) -> bool {
    let counted = state
        .previous_filled_qty(&client_order_id)
        .unwrap_or_else(|| Quantity::zero(report.filled_qty.precision));

    if report.filled_qty <= counted {
        return false;
    }

    match emitter.try_send_execution_report(ExecutionReport::Order(Box::new(report.clone()))) {
        Ok(()) => true,
        Err(e) => {
            log::warn!("Failed to report the fill gap of Kraken Spot order {client_order_id}: {e}");
            false
        }
    }
}

/// Sends a tracked fill to the engine: as a fill report while the startup read is open, or for an
/// order restored at connect whose instrument's startup wallet read returned at or after the trade,
/// so a position correction from that balance covers the trade, and as an `OrderFilled` otherwise.
///
/// During the read, a restored order's fill whose frame states its cumulative filled quantity is
/// recorded once sent, so the startup mass status can count it toward the order's row.
#[expect(clippy::too_many_arguments)]
fn route_tracked_fill(
    report: FillReport,
    cum_qty: Option<Decimal>,
    client_order_id: ClientOrderId,
    identity: &OrderIdentity,
    instrument: &InstrumentAny,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    account_id: AccountId,
    ts_init: UnixNanos,
) {
    let restored = state.is_restored(&client_order_id);

    state.with_startup_read(|startup| {
        if let Some(read) = startup.open_read() {
            let recorded = cum_qty
                .filter(|_| restored)
                .and_then(|qty| Quantity::from_decimal_dp(qty, instrument.size_precision()).ok())
                .map(|cum_qty| StartupReadFill {
                    report: report.clone(),
                    cum_qty,
                });
            let sent = fill_tracked_as_report(
                report,
                client_order_id,
                identity,
                instrument,
                state,
                emitter,
                account_id,
                ts_init,
            );

            if sent && let Some(fill) = recorded {
                read.record(fill);
            }
        } else if restored && startup.wallet_read_covers(&report.instrument_id, report.ts_event) {
            fill_tracked_as_report(
                report,
                client_order_id,
                identity,
                instrument,
                state,
                emitter,
                account_id,
                ts_init,
            );
        } else {
            fill_tracked(
                &report,
                client_order_id,
                identity,
                instrument,
                state,
                emitter,
                account_id,
                ts_init,
            );
        }
    });
}

/// Sends a tracked fill as a fill report, counting it only once sent. Returns whether it sent the
/// report.
#[expect(clippy::too_many_arguments)]
fn fill_tracked_as_report(
    report: FillReport,
    client_order_id: ClientOrderId,
    identity: &OrderIdentity,
    instrument: &InstrumentAny,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    account_id: AccountId,
    ts_init: UnixNanos,
) -> bool {
    let trade_id = report.trade_id;
    let last_qty = report.last_qty;

    ensure_accepted_emitted(
        client_order_id,
        report.venue_order_id,
        account_id,
        identity,
        state,
        emitter,
        report.ts_event,
        ts_init,
    );

    let route = || emitter.try_send_execution_report(ExecutionReport::Fill(Box::new(report)));
    match state.route_trade(trade_id, route) {
        Ok(true) => {
            count_tracked_fill(last_qty, client_order_id, identity, instrument, state);
            true
        }
        Ok(false) => {
            log::debug!("Skipping duplicate spot fill for {client_order_id}: trade_id={trade_id}");
            false
        }
        Err(e) => {
            log::warn!("Failed to report a fill of Kraken Spot order {client_order_id}: {e}");
            false
        }
    }
}

#[expect(clippy::too_many_arguments)]
fn fill_tracked(
    report: &FillReport,
    client_order_id: ClientOrderId,
    identity: &OrderIdentity,
    instrument: &InstrumentAny,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    account_id: AccountId,
    ts_init: UnixNanos,
) {
    if state.check_and_insert_trade(report.trade_id) {
        log::debug!(
            "Skipping duplicate spot fill for {client_order_id}: trade_id={}",
            report.trade_id
        );
        return;
    }

    ensure_accepted_emitted(
        client_order_id,
        report.venue_order_id,
        account_id,
        identity,
        state,
        emitter,
        report.ts_event,
        ts_init,
    );

    let filled = fill_report_to_order_filled(
        report,
        emitter.trader_id(),
        identity,
        instrument.quote_currency(),
        client_order_id,
    );
    emitter.send_order_event(OrderEventAny::Filled(filled));
    count_tracked_fill(
        report.last_qty,
        client_order_id,
        identity,
        instrument,
        state,
    );
}

/// Adds a tracked fill to the order's cumulative filled quantity, and removes the order from
/// dispatch once it is complete.
fn count_tracked_fill(
    last_qty: Quantity,
    client_order_id: ClientOrderId,
    identity: &OrderIdentity,
    instrument: &InstrumentAny,
    state: &WsDispatchState,
) {
    let previous = state
        .previous_filled_qty(&client_order_id)
        .unwrap_or_else(|| Quantity::zero(instrument.size_precision()));
    let cumulative = previous + last_qty;
    state.record_filled_qty(client_order_id, cumulative);

    if cumulative >= identity.quantity {
        state.insert_filled(client_order_id);
        state.cleanup_terminal(&client_order_id);
    }
}

/// Returns true when this spot execution carries a terminal status that
/// should remove the order from dispatch state.
#[must_use]
pub fn is_terminal_exec_type(exec_type: KrakenExecType) -> bool {
    matches!(
        exec_type,
        KrakenExecType::Filled | KrakenExecType::Canceled | KrakenExecType::Expired
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Barrier;

    use ahash::AHashMap;
    use nautilus_common::messages::ExecutionEvent;
    use nautilus_core::time::get_atomic_clock_realtime;
    use nautilus_model::{
        enums::{AccountType, TriggerType},
        identifiers::{InstrumentId, StrategyId, Symbol, TradeId, TraderId, VenueOrderId},
        instruments::CurrencyPair,
        orders::{Order, OrderTestBuilder, stubs::TestOrderEventStubs},
        types::{Currency, Price},
    };
    use rstest::rstest;
    use rust_decimal_macros::dec;
    use serde_json::json;

    use super::{super::DEDUP_CAPACITY, *};
    use crate::websocket::dispatch::SentPrices;

    /// A buy of 1 in `order_type`, GTC and accepted, with the given limit and `LastPrice` trigger.
    fn report(
        order_type: OrderType,
        price: Option<&str>,
        trigger: Option<&str>,
    ) -> OrderStatusReport {
        let mut report = OrderStatusReport::new(
            AccountId::from("KRAKEN-001"),
            InstrumentId::from("BTC/USDT.KRAKEN"),
            None,
            VenueOrderId::from("V-1"),
            Some(OrderSide::Buy),
            order_type,
            TimeInForce::Gtc,
            OrderStatus::Accepted,
            Quantity::from("1"),
            Quantity::from("0"),
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        );
        report.price = price.map(Price::from);
        report.trigger_price = trigger.map(Price::from);
        report.trigger_type = trigger.map(|_| TriggerType::LastPrice);
        report
    }

    /// The engine builds an external order only from a report carrying what its type's constructor
    /// requires, so a report lacking it never carries the order's fills.
    #[rstest]
    #[case::market(report(OrderType::Market, None, None), true)]
    #[case::limit(report(OrderType::Limit, Some("100"), None), true)]
    #[case::limit_without_price(report(OrderType::Limit, None, None), false)]
    #[case::stop_market(report(OrderType::StopMarket, None, Some("90")), true)]
    #[case::stop_market_without_trigger(report(OrderType::StopMarket, None, None), false)]
    #[case::market_if_touched(report(OrderType::MarketIfTouched, None, Some("110")), true)]
    #[case::market_if_touched_without_trigger(
        report(OrderType::MarketIfTouched, None, None),
        false
    )]
    #[case::stop_limit(report(OrderType::StopLimit, Some("100"), Some("90")), true)]
    #[case::stop_limit_without_price(report(OrderType::StopLimit, None, Some("90")), false)]
    #[case::stop_limit_without_trigger(report(OrderType::StopLimit, Some("100"), None), false)]
    #[case::trigger_without_type(
        OrderStatusReport { trigger_type: None, ..report(OrderType::StopMarket, None, Some("90")) },
        false
    )]
    #[case::buy_limit_if_touched(report(OrderType::LimitIfTouched, Some("100"), Some("90")), true)]
    #[case::buy_limit_if_touched_trigger_above_limit(
        report(OrderType::LimitIfTouched, Some("100"), Some("110")),
        false
    )]
    #[case::sell_limit_if_touched(
        OrderStatusReport {
            order_side: Some(OrderSide::Sell),
            ..report(OrderType::LimitIfTouched, Some("100"), Some("110"))
        },
        true
    )]
    #[case::sell_limit_if_touched_trigger_below_limit(
        OrderStatusReport {
            order_side: Some(OrderSide::Sell),
            ..report(OrderType::LimitIfTouched, Some("100"), Some("90"))
        },
        false
    )]
    #[case::limit_if_touched_without_trigger(
        report(OrderType::LimitIfTouched, Some("100"), None),
        false
    )]
    #[case::trailing_stop_market(report(OrderType::TrailingStopMarket, None, Some("90")), false)]
    #[case::trailing_stop_limit(
        report(OrderType::TrailingStopLimit, Some("100"), Some("90")),
        false
    )]
    #[case::no_side(
        OrderStatusReport { order_side: None, ..report(OrderType::Market, None, None) },
        false
    )]
    #[case::zero_quantity(
        OrderStatusReport { quantity: Quantity::from("0"), ..report(OrderType::Market, None, None) },
        false
    )]
    #[case::gtd_market(
        OrderStatusReport {
            time_in_force: TimeInForce::Gtd,
            expire_time: Some(UnixNanos::from(1)),
            ..report(OrderType::Market, None, None)
        },
        false
    )]
    #[case::gtd_limit_without_expiry(
        OrderStatusReport { time_in_force: TimeInForce::Gtd, ..report(OrderType::Limit, Some("100"), None) },
        false
    )]
    #[case::gtd_limit(
        OrderStatusReport {
            time_in_force: TimeInForce::Gtd,
            expire_time: Some(UnixNanos::from(1)),
            ..report(OrderType::Limit, Some("100"), None)
        },
        true
    )]
    fn test_can_create_order(#[case] report: OrderStatusReport, #[case] expected: bool) {
        assert_eq!(can_create_order(&report), expected);
    }

    const VENUE_ORDER_ID: &str = "ORESTO-AAAAA-AAAAAA";

    fn instruments() -> Arc<AtomicMap<InstrumentId, InstrumentAny>> {
        let instrument = InstrumentAny::CurrencyPair(
            CurrencyPair::builder()
                .instrument_id(InstrumentId::from("BTC/USDT.KRAKEN"))
                .raw_symbol(Symbol::new("XBTUSDT"))
                .base_currency(Currency::BTC())
                .quote_currency(Currency::USDT())
                .price_precision(1)
                .size_precision(1)
                .price_increment(Price::from("0.1"))
                .size_increment(Quantity::from("0.1"))
                .ts_event(UnixNanos::default())
                .ts_init(UnixNanos::default())
                .build()
                .unwrap(),
        );
        let instruments = Arc::new(AtomicMap::new());
        instruments.insert(instrument.id(), instrument);
        instruments
    }

    /// An emitter whose channel is open when `open`, and the channel's receiver.
    fn emitter(
        open: bool,
    ) -> (
        ExecutionEventEmitter,
        tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    ) {
        let mut emitter = ExecutionEventEmitter::new(
            get_atomic_clock_realtime(),
            TraderId::from("TESTER-001"),
            AccountId::from("KRAKEN-001"),
            AccountType::Cash,
            None,
        );
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        emitter.set_sender(tx);

        if !open {
            rx.close();
        }
        (emitter, rx)
    }

    /// Dispatch state tracking `O-RESTORED`, a SELL of 1.0 in `order_type` that the engine holds
    /// accepted as `VENUE_ORDER_ID`, with the price and trigger price dispatch sent the engine when
    /// `sent` holds them.
    fn tracked_state(
        order_type: OrderType,
        sent: Option<(Option<&str>, Option<&str>)>,
    ) -> (WsDispatchState, ClientOrderId) {
        let state = WsDispatchState::new();
        let cid = ClientOrderId::new("O-RESTORED");
        state.register_identity(
            cid,
            OrderIdentity {
                strategy_id: StrategyId::new("S-001"),
                instrument_id: InstrumentId::from("BTC/USDT.KRAKEN"),
                order_side: OrderSide::Sell,
                order_type,
                quantity: Quantity::from("1.0"),
            },
        );
        state.insert_accepted(cid);
        state.cache_order_client_id(VENUE_ORDER_ID, cid);

        if let Some((price, trigger_price)) = sent {
            state.record_sent_prices(cid, price.map(Price::from), trigger_price.map(Price::from));
        }
        (state, cid)
    }

    fn dispatch(
        exec: &KrakenWsExecutionData,
        state: &WsDispatchState,
        emitter: &ExecutionEventEmitter,
    ) {
        execution(
            exec,
            state,
            emitter,
            &instruments(),
            &Arc::new(AtomicMap::new()),
            &Arc::new(AtomicMap::new()),
            AccountId::from("KRAKEN-001"),
            UnixNanos::default(),
        );
    }

    fn drain(rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>) -> Vec<ExecutionEvent> {
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }

    /// Kraken's documented `trade` frame, as a fill of 0.4 of `VENUE_ORDER_ID`.
    fn trade_execution() -> KrakenWsExecutionData {
        serde_json::from_value(json!({
            "order_id": VENUE_ORDER_ID,
            "exec_id": "TGBB7L-HT5LX-J3BZ4A",
            "exec_type": "trade",
            "trade_id": 62_887_576,
            "symbol": "BTC/USDT",
            "side": "sell",
            "last_qty": 0.4,
            "last_price": 26599.9,
            "liquidity_ind": "t",
            "cost": 10639.96,
            "order_type": "limit",
            "timestamp": "2023-09-22T10:33:05.709993Z",
            "order_status": "partially_filled",
            "cum_qty": 0.4,
            "cum_cost": 10639.96,
            "avg_price": 26599.9,
            "fees": [{ "asset": "USDT", "qty": 0.3458 }],
        }))
        .unwrap()
    }

    /// The open-orders snapshot entry of `VENUE_ORDER_ID`, shaped as Kraken's captured entry: a
    /// SELL of `order_qty` in `order_type`, in `order_status`, stating `limit_price` and a trigger of
    /// `trigger` with its `price_type` when given them.
    fn snapshot_entry(
        order_type: &str,
        order_status: &str,
        order_qty: f64,
        limit_price: Option<f64>,
        trigger: Option<(f64, &str)>,
    ) -> KrakenWsExecutionData {
        let mut entry = json!({
            "order_id": VENUE_ORDER_ID,
            "symbol": "BTC/USDT",
            "order_qty": order_qty,
            "cum_cost": 0.0,
            "time_in_force": "GTC",
            "exec_type": "new",
            "side": "sell",
            "order_type": order_type,
            "order_status": order_status,
            "timestamp": "2026-01-01T00:00:02.000000Z",
        });

        if let Some(limit_price) = limit_price {
            entry["limit_price_type"] = json!("static");
            entry["limit_price"] = json!(limit_price);
        }

        if let Some((price, price_type)) = trigger {
            entry["triggers"] = json!({
                "reference": "last",
                "price": price,
                "price_type": price_type,
            });
        }
        serde_json::from_value(entry).unwrap()
    }

    /// A tracked fill the stream reports during the startup read is remembered and counted only
    /// once the engine's channel takes its fill report, so a lost report leaves the trade to a
    /// later frame or reconciliation.
    #[rstest]
    #[case::sent(true)]
    #[case::channel_closed(false)]
    fn test_startup_read_fill_counts_only_once_reported(#[case] channel_open: bool) {
        let (state, cid) = tracked_state(OrderType::Limit, None);
        state.begin_startup_read();
        let (emitter, mut rx) = emitter(channel_open);
        let trade_id = TradeId::new("TGBB7L-HT5LX-J3BZ4A");

        dispatch(&trade_execution(), &state, &emitter);

        if channel_open {
            let event = rx.try_recv().unwrap();
            assert!(
                matches!(
                    &event,
                    ExecutionEvent::Report(ExecutionReport::Fill(fill))
                        if fill.trade_id == trade_id && fill.client_order_id == Some(cid)
                ),
                "{event:?}"
            );
            assert!(rx.try_recv().is_err());
        }
        assert_eq!(
            state.previous_filled_qty(&cid),
            channel_open.then(|| Quantity::from("0.4")),
        );
        assert_eq!(state.check_and_insert_trade(trade_id), channel_open);
    }

    /// Dispatch state that restored `O-RESTORED` at connect from the cache, which holds it as a
    /// SELL limit of 1.0 at 26599.9 accepted as `VENUE_ORDER_ID`.
    fn restored_state() -> (WsDispatchState, ClientOrderId) {
        restored_state_from_cache(true)
    }

    /// Dispatch state that restored `O-RESTORED` at connect from the cache, which holds it as a
    /// SELL limit of 1.0 at 26599.9, accepted as `VENUE_ORDER_ID` or still in flight.
    fn restored_state_from_cache(accepted: bool) -> (WsDispatchState, ClientOrderId) {
        let account_id = AccountId::from("KRAKEN-001");
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(InstrumentId::from("BTC/USDT.KRAKEN"))
            .client_order_id(ClientOrderId::new("O-RESTORED"))
            .side(OrderSide::Sell)
            .quantity(Quantity::from("1.0"))
            .price(Price::from("26599.9"))
            .build();
        order
            .apply(TestOrderEventStubs::submitted(&order, account_id))
            .unwrap();

        if accepted {
            order
                .apply(TestOrderEventStubs::accepted(
                    &order,
                    account_id,
                    VenueOrderId::from(VENUE_ORDER_ID),
                ))
                .unwrap();
        }
        let state = WsDispatchState::new();
        state.restore_order(&order);
        (state, order.client_order_id())
    }

    /// The `trade` frame of a second fill of `VENUE_ORDER_ID`, 0.3 for a cumulative 0.7.
    fn second_trade_execution() -> KrakenWsExecutionData {
        KrakenWsExecutionData {
            exec_id: Some("TSECND-AAAAA-000002".to_string()),
            last_qty: Some(dec!(0.3)),
            cost: Some(dec!(7979.97)),
            cum_qty: Some(dec!(0.7)),
            cum_cost: Some(dec!(18619.93)),
            ..trade_execution()
        }
    }

    fn traded_at(exec: &KrakenWsExecutionData) -> UnixNanos {
        UnixNanos::from(u64::try_from(exec.timestamp.as_nanosecond()).unwrap())
    }

    /// How a fill dispatch sent the engine.
    #[derive(Debug, PartialEq)]
    enum SentFill {
        Report(TradeId),
        Event(TradeId),
    }

    fn sent_fills(events: &[ExecutionEvent]) -> Vec<SentFill> {
        events
            .iter()
            .map(|event| match event {
                ExecutionEvent::Report(ExecutionReport::Fill(fill)) => {
                    SentFill::Report(fill.trade_id)
                }
                ExecutionEvent::Order(OrderEventAny::Filled(filled)) => {
                    SentFill::Event(filled.trade_id)
                }
                event => panic!("unexpected event {event:?}"),
            })
            .collect()
    }

    fn recorded(fills: &[StartupReadFill]) -> Vec<(TradeId, Quantity)> {
        fills
            .iter()
            .map(|fill| (fill.report.trade_id, fill.cum_qty))
            .collect()
    }

    /// During the startup read a restored order's fill whose frame states its cumulative filled
    /// quantity is recorded with it once the engine's channel takes its fill report, for the
    /// startup mass status to take. The fill of an order registered in the session, or of a frame
    /// without a cumulative, reaches the engine as a fill report alike and is not recorded.
    #[rstest]
    #[case::restored(true, true, true)]
    #[case::channel_closed(true, false, true)]
    #[case::registered_in_session(false, true, true)]
    #[case::without_cumulative(true, true, false)]
    fn test_startup_read_records_a_sent_restored_fill_with_its_cumulative(
        #[case] restored: bool,
        #[case] channel_open: bool,
        #[case] states_cum_qty: bool,
    ) {
        let (state, _) = if restored {
            restored_state()
        } else {
            tracked_state(OrderType::Limit, None)
        };
        state.begin_startup_read();
        let (emitter, mut rx) = emitter(channel_open);
        let trade = KrakenWsExecutionData {
            cum_qty: states_cum_qty.then_some(dec!(0.4)),
            ..trade_execution()
        };
        let trade_id = TradeId::new("TGBB7L-HT5LX-J3BZ4A");

        dispatch(&trade, &state, &emitter);

        assert_eq!(
            sent_fills(&drain(&mut rx)),
            if channel_open {
                vec![SentFill::Report(trade_id)]
            } else {
                vec![]
            },
        );
        let expected = if restored && channel_open && states_cum_qty {
            vec![(trade_id, Quantity::from("0.4"))]
        } else {
            vec![]
        };
        assert_eq!(
            recorded(&state.take_startup_read(AHashMap::new())),
            expected
        );
    }

    /// A restored order's fill whose report the engine's channel does not take during the startup
    /// read is recorded once a replay of the trade is sent, and a further replay records nothing.
    #[rstest]
    fn test_startup_read_records_a_replayed_fill_once() {
        let (state, _) = restored_state();
        state.begin_startup_read();
        let (closed, _) = emitter(false);
        let (open, mut rx) = emitter(true);
        let trade_id = TradeId::new("TGBB7L-HT5LX-J3BZ4A");

        dispatch(&trade_execution(), &state, &closed);
        dispatch(&trade_execution(), &state, &open);
        dispatch(&trade_execution(), &state, &open);

        assert_eq!(sent_fills(&drain(&mut rx)), [SentFill::Report(trade_id)]);
        assert_eq!(
            recorded(&state.take_startup_read(AHashMap::new())),
            [(trade_id, Quantity::from("0.4"))],
        );
    }

    /// The startup read ends when the startup mass status takes the fills it recorded, or discards
    /// them when a trading command or a failed mass status ends it first. A restored order's later
    /// fill then reaches the engine as an `OrderFilled`, and no later take holds it.
    #[rstest]
    #[case::taken(true)]
    #[case::ended(false)]
    fn test_startup_read_records_no_fill_after_it_ends(#[case] taken: bool) {
        let (state, _) = restored_state();
        state.begin_startup_read();
        let (emitter, mut rx) = emitter(true);
        let first = TradeId::new("TGBB7L-HT5LX-J3BZ4A");
        let second = TradeId::new("TSECND-AAAAA-000002");

        dispatch(&trade_execution(), &state, &emitter);
        let fills = if taken {
            state.take_startup_read(AHashMap::new())
        } else {
            state.end_startup_read();
            Vec::new()
        };
        dispatch(&second_trade_execution(), &state, &emitter);

        assert_eq!(
            recorded(&fills),
            if taken {
                vec![(first, Quantity::from("0.4"))]
            } else {
                vec![]
            },
        );
        assert!(!state.in_startup_read());
        assert!(state.take_startup_read(AHashMap::new()).is_empty());
        assert_eq!(
            sent_fills(&drain(&mut rx)),
            [SentFill::Report(first), SentFill::Event(second)],
        );
    }

    /// How the startup read ends before a restored order's fill reaches dispatch.
    #[derive(Clone, Copy, Debug)]
    enum ReadEnd {
        /// The startup mass status takes it, publishing the wallet cutoffs.
        Taken,
        /// A trading command or a failed mass status ends it first, so the mass status publishes
        /// no cutoff.
        EndedFirst,
        /// The mass status takes it, and a trading command ends the next connect's read.
        TakenThenReconnected,
    }

    /// After the startup read a restored order's fill reaches the engine as a fill report when the
    /// startup wallet read of its instrument returned at or after the trade, so a position
    /// correction from that balance covers it, and as an `OrderFilled` for a later trade, a wallet
    /// read of another instrument or none, an order registered in the session, or a read the mass
    /// status did not take.
    #[rstest]
    #[case::at_the_wallet_read(true, Some(("BTC/USDT.KRAKEN", 0)), ReadEnd::Taken, true)]
    #[case::before_the_wallet_read(true, Some(("BTC/USDT.KRAKEN", 1)), ReadEnd::Taken, true)]
    #[case::after_the_wallet_read(true, Some(("BTC/USDT.KRAKEN", -1)), ReadEnd::Taken, false)]
    #[case::another_instrument(true, Some(("ETH/USDT.KRAKEN", 1)), ReadEnd::Taken, false)]
    #[case::without_a_wallet_read(true, None, ReadEnd::Taken, false)]
    #[case::registered_in_session(false, Some(("BTC/USDT.KRAKEN", 1)), ReadEnd::Taken, false)]
    #[case::read_ended_first(true, Some(("BTC/USDT.KRAKEN", 1)), ReadEnd::EndedFirst, false)]
    #[case::next_connect(
        true,
        Some(("BTC/USDT.KRAKEN", 1)),
        ReadEnd::TakenThenReconnected,
        false
    )]
    fn test_restored_fill_after_the_startup_read_reports_when_the_wallet_read_covers_it(
        #[case] restored: bool,
        #[case] wallet_read: Option<(&str, i64)>,
        #[case] read_end: ReadEnd,
        #[case] reported: bool,
    ) {
        let (state, _) = if restored {
            restored_state()
        } else {
            tracked_state(OrderType::Limit, None)
        };
        let trade = trade_execution();
        let cutoffs: AHashMap<InstrumentId, UnixNanos> = wallet_read
            .map(|(instrument_id, offset)| {
                let cutoff = traded_at(&trade)
                    .as_u64()
                    .checked_add_signed(offset)
                    .unwrap();
                (InstrumentId::from(instrument_id), UnixNanos::from(cutoff))
            })
            .into_iter()
            .collect();
        state.begin_startup_read();

        match read_end {
            ReadEnd::Taken => {
                state.take_startup_read(cutoffs);
            }
            ReadEnd::EndedFirst => {
                state.end_startup_read();
                state.take_startup_read(cutoffs);
            }
            ReadEnd::TakenThenReconnected => {
                state.take_startup_read(cutoffs);
                state.begin_startup_read();
                state.end_startup_read();
            }
        }
        let (emitter, mut rx) = emitter(true);
        let trade_id = TradeId::new("TGBB7L-HT5LX-J3BZ4A");

        dispatch(&trade, &state, &emitter);

        assert_eq!(
            sent_fills(&drain(&mut rx)),
            [if reported {
                SentFill::Report(trade_id)
            } else {
                SentFill::Event(trade_id)
            }],
        );
    }

    /// During the startup read a tracked order's open-orders snapshot entry restates the order as
    /// a report stating the fills the stream counted, ahead of the fill report of a later trade, so
    /// the node, which applies the reports it holds back while connecting before its order events,
    /// applies the restated terms before the fill.
    #[rstest]
    fn test_restatement_during_the_startup_read_reports_ahead_of_a_later_fill() {
        let (state, cid) = tracked_state(OrderType::Limit, Some((Some("26599.9"), None)));
        state.begin_startup_read();
        let (emitter, mut rx) = emitter(true);

        dispatch(
            &snapshot_entry("limit", "new", 2.0, Some(26599.9), None),
            &state,
            &emitter,
        );
        dispatch(&trade_execution(), &state, &emitter);

        let events = drain(&mut rx);
        let [
            ExecutionEvent::Report(ExecutionReport::OrderWithFills(restated, restated_fills)),
            ExecutionEvent::Report(ExecutionReport::Fill(fill)),
        ] = events.as_slice()
        else {
            panic!("expected the restatement, then the fill report, received {events:?}");
        };
        assert_eq!(
            (
                restated.client_order_id,
                restated.order_status,
                restated.quantity,
                restated.filled_qty,
                restated_fills.len(),
            ),
            (
                Some(cid),
                OrderStatus::Accepted,
                Quantity::from("2.0"),
                Quantity::from("0.0"),
                0,
            ),
        );
        assert_eq!(fill.trade_id, TradeId::new("TGBB7L-HT5LX-J3BZ4A"));
        assert_eq!(
            state.lookup_identity(&cid).unwrap().quantity,
            Quantity::from("2.0")
        );
    }

    /// The open-orders snapshot entry of an order the cache holds in flight accepts the order
    /// ahead of its later fill: as a report during the startup read, since the node applies the
    /// reports it holds back while connecting before its order events, and as an `OrderAccepted`
    /// after the read.
    #[rstest]
    #[case::during_the_startup_read(true)]
    #[case::after_the_startup_read(false)]
    fn test_in_flight_order_snapshot_entry_accepts_it_ahead_of_its_fill(
        #[case] startup_read: bool,
    ) {
        let (state, cid) = restored_state_from_cache(false);

        if startup_read {
            state.begin_startup_read();
        }
        let (emitter, mut rx) = emitter(true);
        let entry = KrakenWsExecutionData {
            cl_ord_id: Some(cid.to_string()),
            ..snapshot_entry("limit", "new", 1.0, Some(26599.9), None)
        };

        dispatch(&entry, &state, &emitter);
        dispatch(&trade_execution(), &state, &emitter);

        let events = drain(&mut rx);
        let trade_id = TradeId::new("TGBB7L-HT5LX-J3BZ4A");
        let venue_order_id = VenueOrderId::from(VENUE_ORDER_ID);

        if startup_read {
            let [
                ExecutionEvent::Report(ExecutionReport::OrderWithFills(accepted, fills)),
                ExecutionEvent::Report(ExecutionReport::Fill(fill)),
            ] = events.as_slice()
            else {
                panic!("expected the acceptance report, then the fill report, received {events:?}");
            };
            assert_eq!(
                (
                    accepted.client_order_id,
                    accepted.venue_order_id,
                    accepted.order_status,
                    accepted.filled_qty,
                    fills.len(),
                ),
                (
                    Some(cid),
                    venue_order_id,
                    OrderStatus::Accepted,
                    Quantity::from("0.0"),
                    0,
                ),
            );
            assert_eq!(fill.trade_id, trade_id);
        } else {
            let [
                ExecutionEvent::Order(OrderEventAny::Accepted(accepted)),
                ExecutionEvent::Order(OrderEventAny::Filled(filled)),
            ] = events.as_slice()
            else {
                panic!("expected OrderAccepted, then OrderFilled, received {events:?}");
            };
            assert_eq!(
                (accepted.client_order_id, accepted.venue_order_id),
                (cid, venue_order_id),
            );
            assert_eq!(filled.trade_id, trade_id);
        }
        assert!(state.emitted_accepted.contains(&cid));
    }

    /// A status change the stream reports for a tracked order before its next trade.
    #[derive(Clone, Copy, Debug)]
    enum StatusChange {
        /// An `amended` frame that states a larger `order_qty`.
        Resize,
        /// An `amended` frame that states a new limit price and no `order_qty`.
        Reprice,
        /// A stop-limit's `new` frame that states it triggered.
        Trigger,
    }

    /// What dispatch sent the engine for a tracked order around a status change.
    #[derive(Debug, PartialEq)]
    enum Emitted {
        /// A report without fills, with its status, quantity, price and filled quantity.
        Report(OrderStatus, Quantity, Option<Price>, Quantity),
        FillReport(TradeId),
        Updated(Quantity, Option<Price>),
        Triggered,
        Filled(TradeId),
    }

    fn emitted(event: &ExecutionEvent) -> Emitted {
        match event {
            ExecutionEvent::Report(ExecutionReport::OrderWithFills(report, fills))
                if fills.is_empty() =>
            {
                Emitted::Report(
                    report.order_status,
                    report.quantity,
                    report.price,
                    report.filled_qty,
                )
            }
            ExecutionEvent::Report(ExecutionReport::Fill(fill)) => {
                Emitted::FillReport(fill.trade_id)
            }
            ExecutionEvent::Order(OrderEventAny::Updated(updated)) => {
                Emitted::Updated(updated.quantity, updated.price)
            }
            ExecutionEvent::Order(OrderEventAny::Triggered(_)) => Emitted::Triggered,
            ExecutionEvent::Order(OrderEventAny::Filled(filled)) => {
                Emitted::Filled(filled.trade_id)
            }
            event => panic!("unexpected event {event:?}"),
        }
    }

    /// A tracked order's resize, reprice or trigger that the stream reports during the startup read
    /// goes as a report ahead of the fill report of a later trade, so the node, which applies the
    /// reports it holds back while connecting before its order events, applies the change before
    /// the fill. After the read it goes as an order event.
    #[rstest]
    #[case::resize(StatusChange::Resize, true)]
    #[case::resize_after_the_startup_read(StatusChange::Resize, false)]
    #[case::reprice(StatusChange::Reprice, true)]
    #[case::reprice_after_the_startup_read(StatusChange::Reprice, false)]
    #[case::trigger(StatusChange::Trigger, true)]
    #[case::trigger_after_the_startup_read(StatusChange::Trigger, false)]
    fn test_status_change_during_the_startup_read_reports_ahead_of_a_later_fill(
        #[case] change: StatusChange,
        #[case] startup_read: bool,
    ) {
        let (state, _) = match change {
            StatusChange::Resize | StatusChange::Reprice => restored_state(),
            StatusChange::Trigger => tracked_state(
                OrderType::StopLimit,
                Some((Some("26500.0"), Some("26550.0"))),
            ),
        };

        if startup_read {
            state.begin_startup_read();
        }
        let (emitter, mut rx) = emitter(true);
        let mut frame = json!({
            "order_id": VENUE_ORDER_ID,
            "symbol": "BTC/USDT",
            "exec_type": "amended",
            "order_status": "new",
            "timestamp": "2026-01-01T00:00:02.000000Z",
        });

        match change {
            StatusChange::Resize => frame["order_qty"] = json!(2.0),
            StatusChange::Reprice => {
                frame["limit_price_type"] = json!("static");
                frame["limit_price"] = json!(26700.0);
            }
            StatusChange::Trigger => {
                frame["exec_type"] = json!("new");
                frame["order_status"] = json!("triggered");
            }
        }

        dispatch(&serde_json::from_value(frame).unwrap(), &state, &emitter);
        dispatch(&trade_execution(), &state, &emitter);

        let trade_id = TradeId::new("TGBB7L-HT5LX-J3BZ4A");
        let unfilled = Quantity::from("0.0");
        let change = match (change, startup_read) {
            (StatusChange::Resize, true) => {
                Emitted::Report(OrderStatus::Accepted, Quantity::from("2.0"), None, unfilled)
            }
            (StatusChange::Reprice, true) => Emitted::Report(
                OrderStatus::Accepted,
                Quantity::from("1.0"),
                Some(Price::from("26700.0")),
                unfilled,
            ),
            (StatusChange::Trigger, true) => Emitted::Report(
                OrderStatus::Triggered,
                Quantity::from("1.0"),
                None,
                unfilled,
            ),
            (StatusChange::Resize, false) => Emitted::Updated(Quantity::from("2.0"), None),
            (StatusChange::Reprice, false) => {
                Emitted::Updated(Quantity::from("1.0"), Some(Price::from("26700.0")))
            }
            (StatusChange::Trigger, false) => Emitted::Triggered,
        };
        let fill = if startup_read {
            Emitted::FillReport(trade_id)
        } else {
            Emitted::Filled(trade_id)
        };
        assert_eq!(
            drain(&mut rx).iter().map(emitted).collect::<Vec<_>>(),
            [change, fill],
        );
    }

    /// What dispatch sent the engine for a tracked order's restatement after the startup read.
    #[derive(Debug, PartialEq)]
    enum Sent {
        /// An `OrderUpdated` without a cause, with its quantity, price and trigger price.
        Updated(Quantity, Option<Price>, Option<Price>),
        Triggered,
    }

    fn sent(event: &ExecutionEvent) -> Sent {
        match event {
            ExecutionEvent::Order(OrderEventAny::Updated(updated)) if !updated.reconciliation => {
                Sent::Updated(updated.quantity, updated.price, updated.trigger_price)
            }
            ExecutionEvent::Order(OrderEventAny::Triggered(_)) => Sent::Triggered,
            event => panic!("unexpected event {event:?}"),
        }
    }

    fn updated(quantity: &str, price: Option<&str>, trigger_price: Option<&str>) -> Sent {
        Sent::Updated(
            Quantity::from(quantity),
            price.map(Price::from),
            trigger_price.map(Price::from),
        )
    }

    /// After the startup read a tracked order's open-orders snapshot entry restates the order as an
    /// `OrderUpdated` without a cause only when a term the entry states differs from what dispatch
    /// last sent the engine, an order without recorded prices counting as changed. A term the entry
    /// leaves unstated, or one the order's type cannot carry, is no change and is left out of the
    /// update, and a trailing stop restates its quantity alone. A stop the entry states triggered
    /// is triggered once, after the update. Dispatch then holds the terms it sent.
    #[rstest]
    #[case::resized(
        OrderType::Limit,
        Some((Some("26599.9"), None)),
        snapshot_entry("limit", "new", 2.0, Some(26599.9), None),
        vec![updated("2.0", Some("26599.9"), None)],
    )]
    #[case::repriced(
        OrderType::Limit,
        Some((Some("26599.9"), None)),
        snapshot_entry("limit", "new", 1.0, Some(26700.0), None),
        vec![updated("1.0", Some("26700.0"), None)],
    )]
    #[case::unchanged(
        OrderType::Limit,
        Some((Some("26599.9"), None)),
        snapshot_entry("limit", "new", 1.0, Some(26599.9), None),
        vec![],
    )]
    #[case::without_recorded_prices(
        OrderType::Limit,
        None,
        snapshot_entry("limit", "new", 1.0, Some(26599.9), None),
        vec![updated("1.0", Some("26599.9"), None)],
    )]
    #[case::trigger_unstated(
        OrderType::StopLimit,
        Some((Some("26500.0"), Some("26550.0"))),
        snapshot_entry("stop-loss-limit", "new", 1.0, Some(26500.0), None),
        vec![],
    )]
    #[case::trigger_offset(
        OrderType::StopLimit,
        Some((Some("26500.0"), Some("26550.0"))),
        snapshot_entry("stop-loss-limit", "new", 1.0, Some(26500.0), Some((2.0, "pct"))),
        vec![],
    )]
    #[case::trigger_moved(
        OrderType::StopLimit,
        Some((Some("26500.0"), Some("26550.0"))),
        snapshot_entry("stop-loss-limit", "new", 1.0, Some(26500.0), Some((26560.0, "static"))),
        vec![updated("1.0", Some("26500.0"), Some("26560.0"))],
    )]
    #[case::triggered(
        OrderType::StopLimit,
        Some((Some("26500.0"), Some("26550.0"))),
        snapshot_entry("stop-loss-limit", "triggered", 2.0, Some(26500.0), Some((26550.0, "static"))),
        vec![updated("2.0", Some("26500.0"), Some("26550.0")), Sent::Triggered],
    )]
    #[case::stop_market_price_left_out(
        OrderType::StopMarket,
        Some((None, Some("26550.0"))),
        snapshot_entry("stop-loss", "new", 2.0, Some(26500.0), Some((26550.0, "static"))),
        vec![updated("2.0", None, Some("26550.0"))],
    )]
    #[case::stop_market_price_is_no_change(
        OrderType::StopMarket,
        Some((None, Some("26550.0"))),
        snapshot_entry("stop-loss", "new", 1.0, Some(26500.0), Some((26550.0, "static"))),
        vec![],
    )]
    #[case::trailing_resized(
        OrderType::TrailingStopLimit,
        Some((Some("26500.0"), Some("26550.0"))),
        snapshot_entry("trailing-stop-limit", "new", 2.0, Some(50.0), Some((50.0, "quote"))),
        vec![updated("2.0", None, None)],
    )]
    #[case::trailing_offsets_are_no_change(
        OrderType::TrailingStopLimit,
        Some((Some("26500.0"), Some("26550.0"))),
        snapshot_entry("trailing-stop-limit", "new", 1.0, Some(50.0), Some((50.0, "quote"))),
        vec![],
    )]
    fn test_restatement_after_the_startup_read_updates_only_a_changed_term(
        #[case] order_type: OrderType,
        #[case] sent_prices: Option<(Option<&str>, Option<&str>)>,
        #[case] entry: KrakenWsExecutionData,
        #[case] expected: Vec<Sent>,
    ) {
        let (state, cid) = tracked_state(order_type, sent_prices);
        let (emitter, mut rx) = emitter(true);
        let recorded = state
            .sent_prices(&cid)
            .map(|sent| (sent.price, sent.trigger_price));

        dispatch(&entry, &state, &emitter);

        let events = drain(&mut rx);
        assert_eq!(events.iter().map(sent).collect::<Vec<_>>(), expected);
        let (quantity, sent_prices) = match expected.first() {
            Some(Sent::Updated(quantity, price, trigger_price)) => (
                *quantity,
                Some((
                    price.or(recorded.and_then(|(price, _)| price)),
                    trigger_price.or(recorded.and_then(|(_, trigger_price)| trigger_price)),
                )),
            ),
            _ => (Quantity::from("1.0"), recorded),
        };
        assert_eq!(state.lookup_identity(&cid).unwrap().quantity, quantity);
        assert_eq!(
            state
                .sent_prices(&cid)
                .map(|sent| (sent.price, sent.trigger_price)),
            sent_prices,
        );
    }

    /// A restatement after the startup read that the engine's channel does not take leaves the
    /// order's quantity and prices as dispatch last sent them, so a later restatement of the same
    /// terms still updates the engine.
    #[rstest]
    fn test_restatement_after_the_startup_read_commits_only_a_sent_update() {
        let (state, cid) = tracked_state(OrderType::Limit, Some((Some("26599.9"), None)));
        let entry = snapshot_entry("limit", "new", 2.0, Some(26700.0), None);
        let (closed, _) = emitter(false);

        dispatch(&entry, &state, &closed);

        assert_eq!(
            state.lookup_identity(&cid).unwrap().quantity,
            Quantity::from("1.0")
        );
        assert_eq!(
            state.sent_prices(&cid),
            Some(SentPrices {
                price: Some(Price::from("26599.9")),
                trigger_price: None,
                trigger_price_is_absolute: false,
            }),
        );

        let (open, mut rx) = emitter(true);
        dispatch(&entry, &state, &open);

        assert_eq!(
            drain(&mut rx).iter().map(sent).collect::<Vec<_>>(),
            [updated("2.0", Some("26700.0"), None)],
        );
        assert_eq!(
            state.lookup_identity(&cid).unwrap().quantity,
            Quantity::from("2.0")
        );
    }

    /// Dispatch state tracking `cid`, a SELL of 1.0 submitted over REST and not yet accepted.
    fn submitted_state(cid: ClientOrderId) -> WsDispatchState {
        let state = WsDispatchState::new();
        register_submitted(&state, cid);
        state
    }

    fn register_submitted(state: &WsDispatchState, cid: ClientOrderId) {
        state.register_identity(
            cid,
            OrderIdentity {
                strategy_id: StrategyId::new("S-001"),
                instrument_id: InstrumentId::from("BTC/USDT.KRAKEN"),
                order_side: OrderSide::Sell,
                order_type: OrderType::Limit,
                quantity: Quantity::from("1.0"),
            },
        );
    }

    /// Links `order_id` to `cid`, as the REST reply of its submission does.
    fn reply(
        order_id: &str,
        cid: ClientOrderId,
        state: &WsDispatchState,
        emitter: &ExecutionEventEmitter,
    ) {
        link_submitted_order(
            VenueOrderId::new(order_id),
            cid,
            state,
            emitter,
            &instruments(),
            &Arc::new(AtomicMap::new()),
            &Arc::new(AtomicMap::new()),
            AccountId::from("KRAKEN-001"),
            UnixNanos::default(),
        );
    }

    /// A frame of `order_id` stating neither its symbol nor its client order ID.
    fn sparse_frame(order_id: &str, exec_type: &str, cum_qty: f64) -> KrakenWsExecutionData {
        serde_json::from_value(json!({
            "order_id": order_id,
            "exec_type": exec_type,
            "order_status": exec_type,
            "cum_qty": cum_qty,
            "cum_cost": cum_qty * 26599.9,
            "timestamp": "2026-01-01T00:00:03.000000Z",
        }))
        .unwrap()
    }

    /// The status `event` carries for `cid` under `order_id`, with any filled quantity.
    fn outcome(
        event: &ExecutionEvent,
        cid: ClientOrderId,
        order_id: &str,
    ) -> (OrderStatus, Option<Quantity>) {
        match event {
            ExecutionEvent::Order(event) => {
                assert_eq!(event.client_order_id(), cid);
                assert_eq!(event.venue_order_id(), Some(VenueOrderId::new(order_id)));
                let status = match event {
                    OrderEventAny::Accepted(_) => OrderStatus::Accepted,
                    OrderEventAny::Canceled(_) => OrderStatus::Canceled,
                    OrderEventAny::Expired(_) => OrderStatus::Expired,
                    _ => panic!("unexpected event: {event:?}"),
                };
                (status, None)
            }
            ExecutionEvent::Report(ExecutionReport::Order(report)) => {
                assert_eq!(report.client_order_id, Some(cid));
                assert_eq!(report.venue_order_id, VenueOrderId::new(order_id));
                (report.order_status, Some(report.filled_qty))
            }
            _ => panic!("unexpected event: {event:?}"),
        }
    }

    /// A submitted order whose only frame is a sparse close closes the same whether the frame or the
    /// REST reply comes first, and leaves no link behind.
    #[rstest]
    #[case::canceled("canceled", 0.0, &[(OrderStatus::Accepted, None), (OrderStatus::Canceled, None)])]
    #[case::expired("expired", 0.0, &[(OrderStatus::Accepted, None), (OrderStatus::Expired, None)])]
    #[case::canceled_after_a_fill("canceled", 0.4, &[(OrderStatus::Canceled, Some(Quantity::from("0.4")))])]
    #[case::filled("filled", 1.0, &[(OrderStatus::Filled, Some(Quantity::from("1.0")))])]
    fn test_sparse_close_and_rest_reply_settle_in_either_order(
        #[case] exec_type: &str,
        #[case] cum_qty: f64,
        #[case] expected: &[(OrderStatus, Option<Quantity>)],
        #[values(false, true)] reply_first: bool,
    ) {
        let (emitter, mut rx) = emitter(true);
        let cid = ClientOrderId::new("O-SUBMITTED");
        let state = submitted_state(cid);
        let close = sparse_frame(VENUE_ORDER_ID, exec_type, cum_qty);

        if reply_first {
            reply(VENUE_ORDER_ID, cid, &state, &emitter);
            assert!(drain(&mut rx).is_empty());
            dispatch(&close, &state, &emitter);
        } else {
            dispatch(&close, &state, &emitter);
            assert!(drain(&mut rx).is_empty());
            reply(VENUE_ORDER_ID, cid, &state, &emitter);
        }

        let outcomes: Vec<_> = drain(&mut rx)
            .iter()
            .map(|event| outcome(event, cid, VENUE_ORDER_ID))
            .collect();
        assert_eq!(outcomes, expected);
        assert_eq!(state.lookup_order_client_id(VENUE_ORDER_ID), None);
        assert!(state.lookup_identity(&cid).is_none());
        assert!(state.unlinked_closes.lock().is_empty());
    }

    /// The order takes no acceptance from a sparse frame that preceded its REST reply, which could
    /// end a cancel or amend sent since.
    #[rstest]
    fn test_rest_reply_dispatches_no_sparse_frame_of_an_open_order() {
        let (emitter, mut rx) = emitter(true);
        let cid = ClientOrderId::new("O-SUBMITTED");
        let state = submitted_state(cid);

        dispatch(&sparse_frame(VENUE_ORDER_ID, "new", 0.0), &state, &emitter);
        reply(VENUE_ORDER_ID, cid, &state, &emitter);

        assert!(drain(&mut rx).is_empty());
        assert_eq!(state.lookup_order_client_id(VENUE_ORDER_ID), Some(cid));
    }

    #[rstest]
    fn test_rest_reply_takes_only_the_sparse_close_of_its_order() {
        let (emitter, mut rx) = emitter(true);
        let state = WsDispatchState::new();
        let orders = [("V-1", "O-1"), ("V-2", "O-2")].map(|(vid, cid)| {
            let cid = ClientOrderId::new(cid);
            register_submitted(&state, cid);
            dispatch(&sparse_frame(vid, "canceled", 0.0), &state, &emitter);
            (vid, cid)
        });

        for (vid, cid) in orders {
            reply(vid, cid, &state, &emitter);
            let outcomes: Vec<_> = drain(&mut rx)
                .iter()
                .map(|event| outcome(event, cid, vid))
                .collect();
            assert_eq!(
                outcomes,
                [(OrderStatus::Accepted, None), (OrderStatus::Canceled, None)]
            );
        }
    }

    /// The stream task and the REST task run in parallel, so neither may act between the other's
    /// lookup and its cleanup or link.
    #[rstest]
    fn test_sparse_close_and_rest_reply_settle_when_concurrent() {
        const ORDERS: usize = 2_000;

        let (emitter, mut rx) = emitter(true);
        let state = WsDispatchState::new();
        let cids: Vec<_> = (0..ORDERS)
            .map(|i| ClientOrderId::new(format!("O-{i}")))
            .collect();

        for cid in &cids {
            register_submitted(&state, *cid);
        }

        let closes: Vec<_> = (0..ORDERS)
            .map(|i| sparse_frame(&format!("V-{i}"), "canceled", 0.0))
            .collect();
        let turn = Barrier::new(2);

        std::thread::scope(|scope| {
            scope.spawn(|| {
                for close in &closes {
                    turn.wait();
                    dispatch(close, &state, &emitter);
                }
            });

            for (i, cid) in cids.iter().enumerate() {
                turn.wait();
                reply(&format!("V-{i}"), *cid, &state, &emitter);
            }
        });

        let canceled = drain(&mut rx)
            .iter()
            .filter(|event| matches!(event, ExecutionEvent::Order(OrderEventAny::Canceled(_))))
            .count();
        assert_eq!(canceled, ORDERS);
        assert!(state.order_client_id_cache.is_empty());
        assert!(state.order_identities.is_empty());
    }

    /// Replies running in parallel settle every sparse close they take while the links of other
    /// open orders fill the map to capacity.
    #[rstest]
    fn test_rest_replies_settle_their_sparse_closes_at_link_capacity() {
        const TASKS: usize = 4;
        const ORDERS: usize = 3_000;

        let (emitter, mut rx) = emitter(true);
        let state = WsDispatchState::new();

        // One link short of capacity, so the replies link past it
        for i in 1..DEDUP_CAPACITY {
            state.cache_order_client_id(&format!("OPEN-{i}"), ClientOrderId::new("O-OPEN"));
        }

        let orders: Vec<_> = (0..ORDERS)
            .map(|i| (format!("V-{i}"), ClientOrderId::new(format!("O-{i}"))))
            .collect();

        for (vid, cid) in &orders {
            register_submitted(&state, *cid);
            dispatch(&sparse_frame(vid, "canceled", 0.0), &state, &emitter);
        }

        let turn = Barrier::new(TASKS);

        std::thread::scope(|scope| {
            for task in 0..TASKS {
                let (turn, orders, state, emitter) = (&turn, &orders, &state, &emitter);
                scope.spawn(move || {
                    turn.wait();

                    for (vid, cid) in orders.iter().skip(task).step_by(TASKS) {
                        reply(vid, *cid, state, emitter);
                    }
                });
            }
        });

        let canceled = drain(&mut rx)
            .iter()
            .filter(|event| matches!(event, ExecutionEvent::Order(OrderEventAny::Canceled(_))))
            .count();
        assert_eq!(canceled, orders.len());
        assert!(state.unlinked_closes.lock().is_empty());
    }

    /// How a test links `VENUE_ORDER_ID` to its tracked order.
    #[derive(Clone, Copy, Debug)]
    enum LinkSource {
        /// The REST reply of the order's submission.
        Reply,
        /// The order's `new` frame, which echoes its `cl_ord_id` and states its symbol.
        EchoedFrame,
        /// The restore of the order at connect.
        Restore,
    }

    /// A tracked order's venue order ID stays linked however many other venue orders dispatch links,
    /// so the order's frames that omit `cl_ord_id` dispatch as its events, also once the symbol map
    /// has cleared.
    #[rstest]
    fn test_tracked_order_frames_resolve_past_link_capacity(
        #[values(LinkSource::Reply, LinkSource::EchoedFrame, LinkSource::Restore)]
        source: LinkSource,
        #[values(false, true)] symbols_full: bool,
        #[values(false, true)] close: bool,
    ) {
        let (emitter, mut rx) = emitter(true);
        let (state, cid) = match source {
            LinkSource::Reply => {
                let cid = ClientOrderId::new("O-RESTORED");
                let state = submitted_state(cid);
                reply(VENUE_ORDER_ID, cid, &state, &emitter);
                (state, cid)
            }
            LinkSource::EchoedFrame => {
                let cid = ClientOrderId::new("O-RESTORED");
                let state = submitted_state(cid);
                let new = KrakenWsExecutionData {
                    cl_ord_id: Some(cid.to_string()),
                    symbol: Some("BTC/USDT".to_string()),
                    ..sparse_frame(VENUE_ORDER_ID, "new", 0.0)
                };
                dispatch(&new, &state, &emitter);
                (state, cid)
            }
            LinkSource::Restore => restored_state(),
        };
        drain(&mut rx);

        for i in 0..DEDUP_CAPACITY {
            let order_id = format!("V-{i}");
            state.cache_order_client_id(&order_id, ClientOrderId::new(format!("O-{i}")));

            if symbols_full {
                state.cache_order_symbol(&order_id, "BTC/USDT");
            }
        }

        let frame = if close {
            sparse_frame(VENUE_ORDER_ID, "canceled", 0.0)
        } else {
            trade_execution()
        };
        dispatch(&frame, &state, &emitter);

        let events = drain(&mut rx);
        assert!(
            events.iter().all(|event| matches!(
                event,
                ExecutionEvent::Order(event) if event.client_order_id() == cid
            )),
            "{events:?}"
        );

        if close {
            assert!(
                matches!(
                    events.last(),
                    Some(ExecutionEvent::Order(OrderEventAny::Canceled(_)))
                ),
                "{events:?}"
            );
            assert!(state.lookup_identity(&cid).is_none());
            assert_eq!(state.lookup_order_client_id(VENUE_ORDER_ID), None);
        } else {
            assert!(
                matches!(
                    events.last(),
                    Some(ExecutionEvent::Order(OrderEventAny::Filled(_)))
                ),
                "{events:?}"
            );
            assert_eq!(state.lookup_order_client_id(VENUE_ORDER_ID), Some(cid));
        }
    }

    /// An accepted order's amendment updates its terms however many other orders dispatch accepts
    /// meanwhile, so fills complete the order only at its amended quantity.
    #[rstest]
    fn test_amended_frame_updates_an_order_past_acceptance_capacity() {
        let (emitter, mut rx) = emitter(true);
        let (state, cid) = tracked_state(OrderType::Limit, None);

        for i in 0..DEDUP_CAPACITY {
            state.insert_accepted(ClientOrderId::new(format!("O-{i}")));
        }
        let amended: KrakenWsExecutionData = serde_json::from_value(json!({
            "order_id": VENUE_ORDER_ID,
            "exec_type": "amended",
            "order_status": "new",
            "order_qty": 1.4,
            "limit_price": 26700.0,
            "limit_price_type": "static",
            "cum_qty": 0.0,
            "amended": true,
            "timestamp": "2026-01-01T00:00:02.000000Z",
        }))
        .unwrap();
        let completes_first_quantity = KrakenWsExecutionData {
            last_qty: Some(dec!(1.0)),
            cum_qty: Some(dec!(1.0)),
            ..trade_execution()
        };

        dispatch(&amended, &state, &emitter);
        dispatch(&completes_first_quantity, &state, &emitter);

        let events = drain(&mut rx);
        let [
            ExecutionEvent::Order(OrderEventAny::Updated(updated)),
            ExecutionEvent::Order(OrderEventAny::Filled(filled)),
        ] = events.as_slice()
        else {
            panic!("expected the update and the fill, was {events:?}");
        };
        assert_eq!(
            (updated.client_order_id, updated.quantity, updated.price),
            (cid, Quantity::from("1.4"), Some(Price::from("26700.0"))),
        );
        assert_eq!(filled.last_qty, Quantity::from("1.0"));
        assert!(state.lookup_identity(&cid).is_some());
    }

    /// A triggered order takes one trigger event however many other orders dispatch triggers before
    /// a reconnect's snapshot restates it.
    #[rstest]
    fn test_snapshot_restates_a_triggered_order_past_trigger_capacity() {
        let (emitter, mut rx) = emitter(true);
        let sent = Some((Some("26500.0"), Some("26600.0")));
        let (state, cid) = tracked_state(OrderType::StopLimit, sent);
        state.insert_triggered(cid);

        for i in 0..DEDUP_CAPACITY {
            state.insert_triggered(ClientOrderId::new(format!("O-{i}")));
        }
        let entry = snapshot_entry(
            "stop-loss-limit",
            "triggered",
            1.0,
            Some(26500.0),
            Some((26600.0, "static")),
        );

        dispatch(&entry, &state, &emitter);

        let events = drain(&mut rx);
        assert!(events.is_empty(), "{events:?}");
    }

    /// The venue order that reuses the client order ID of `VENUE_ORDER_ID`.
    const REUSING_VENUE_ORDER_ID: &str = "ONEWVO-BBBBB-BBBBBB";

    /// How the first venue order under a reused client order ID closes.
    #[derive(Clone, Copy, Debug)]
    enum FirstClose {
        /// Its completing trade, then its `filled` frame.
        TradeThenFilled,
        /// Its completing trade alone.
        Trade,
        /// A `filled` frame alone.
        Filled,
        Canceled,
        Expired,
    }

    impl FirstClose {
        fn frames(self) -> Vec<KrakenWsExecutionData> {
            let trade = KrakenWsExecutionData {
                last_qty: Some(dec!(1.0)),
                cum_qty: Some(dec!(1.0)),
                ..trade_execution()
            };
            let filled = sparse_frame(VENUE_ORDER_ID, "filled", 1.0);

            match self {
                Self::TradeThenFilled => vec![trade, filled],
                Self::Trade => vec![trade],
                Self::Filled => vec![filled],
                Self::Canceled => vec![sparse_frame(VENUE_ORDER_ID, "canceled", 0.0)],
                Self::Expired => vec![sparse_frame(VENUE_ORDER_ID, "expired", 0.0)],
            }
        }

        fn is_filled(self) -> bool {
            !matches!(self, Self::Canceled | Self::Expired)
        }
    }

    /// A frame of `order_id` echoing `cl_ord_id`, in full.
    fn echoed_frame(order_id: &str, cl_ord_id: &str, exec_type: &str) -> KrakenWsExecutionData {
        KrakenWsExecutionData {
            order_id: order_id.to_string(),
            exec_type: serde_json::from_value(json!(exec_type)).unwrap(),
            cl_ord_id: Some(cl_ord_id.to_string()),
            ..snapshot_entry("limit", exec_type, 1.0, Some(26599.9), None)
        }
    }

    /// The trade of `REUSING_VENUE_ORDER_ID`, under a trade ID of its own.
    fn reusing_trade(last_qty: Decimal) -> KrakenWsExecutionData {
        KrakenWsExecutionData {
            order_id: REUSING_VENUE_ORDER_ID.to_string(),
            last_qty: Some(last_qty),
            cum_qty: Some(last_qty),
            ..second_trade_execution()
        }
    }

    /// Kraken requires a client order ID to be unique only among open orders, so a new venue order
    /// can reuse the ID of an order that closed. Its frames report under its own venue order ID,
    /// with the fill they carry, also once later closes evict the closed order's record and as many
    /// other orders reuse an ID. Late frames of the filled order, echoed or sparse, still dispatch
    /// nothing, and its terminal frame removes its link.
    #[rstest]
    fn test_new_venue_order_reusing_a_closed_orders_id_reports_its_fills(
        #[values(
            FirstClose::TradeThenFilled,
            FirstClose::Trade,
            FirstClose::Filled,
            FirstClose::Canceled,
            FirstClose::Expired
        )]
        close: FirstClose,
        #[values("O-RESTORED", "O-SHORT")] cl_ord_id: &str,
        #[values(false, true)] trade_echoes: bool,
        #[values(false, true)] past_capacity: bool,
    ) {
        let (emitter, mut rx) = emitter(true);
        let (state, cid) = tracked_state(OrderType::Limit, None);
        let shortened = Arc::new(AtomicMap::new());
        shortened.insert("O-SHORT".to_string(), cid);
        let quantities = Arc::new(AtomicMap::new());
        let dispatch = |exec: &KrakenWsExecutionData| {
            execution(
                exec,
                &state,
                &emitter,
                &instruments(),
                &shortened,
                &quantities,
                AccountId::from("KRAKEN-001"),
                UnixNanos::default(),
            );
        };

        for frame in close.frames() {
            dispatch(&frame);
        }
        assert!(state.lookup_identity(&cid).is_none());
        drain(&mut rx);

        dispatch(&echoed_frame(
            REUSING_VENUE_ORDER_ID,
            cl_ord_id,
            "pending_new",
        ));

        if past_capacity {
            for i in 0..DEDUP_CAPACITY {
                let other = ClientOrderId::new(format!("O-{i}"));
                state.cache_order_client_id(&format!("V-{i}"), other);
                state.insert_filled(other);
                state.record_closed_venue_order_id(other, &format!("V-{i}"));
                state.record_reusing_venue_order_id(&format!("OREUSE-{i}"));
            }
        }
        let trade = KrakenWsExecutionData {
            cl_ord_id: trade_echoes.then(|| cl_ord_id.to_string()),
            ..reusing_trade(dec!(0.4))
        };
        dispatch(&trade);
        dispatch(&sparse_frame(REUSING_VENUE_ORDER_ID, "canceled", 0.4));

        let reports: Vec<_> = drain(&mut rx)
            .into_iter()
            .map(|event| match event {
                ExecutionEvent::Report(ExecutionReport::OrderWithFills(report, fills)) => {
                    assert_eq!(
                        (report.client_order_id, report.venue_order_id),
                        (None, VenueOrderId::new(REUSING_VENUE_ORDER_ID)),
                    );
                    assert!(fills.iter().all(|fill| fill.client_order_id.is_none()));
                    (
                        report.order_status,
                        fills.iter().map(|fill| fill.trade_id).collect::<Vec<_>>(),
                    )
                }
                event => panic!("expected a report of the new order, was {event:?}"),
            })
            .collect();
        let trade_id = TradeId::new(reusing_trade(dec!(0.4)).exec_id.unwrap());
        assert_eq!(
            reports,
            [
                (OrderStatus::Accepted, vec![]),
                (OrderStatus::PartiallyFilled, vec![trade_id]),
                (OrderStatus::Canceled, vec![]),
            ],
        );

        if close.is_filled() && !past_capacity {
            dispatch(&KrakenWsExecutionData {
                cl_ord_id: Some(cl_ord_id.to_string()),
                ..second_trade_execution()
            });
            dispatch(&sparse_frame(VENUE_ORDER_ID, "filled", 1.0));

            let events = drain(&mut rx);
            assert!(events.is_empty(), "{events:?}");
            assert_eq!(state.lookup_order_client_id(VENUE_ORDER_ID), None);
            assert!(!state.bounded_links.lock().contains(VENUE_ORDER_ID));
        }
        assert!(!state.is_reusing_venue_order_id(REUSING_VENUE_ORDER_ID));
    }

    /// How dispatch learns that the client order ID of a linked venue order is another order's.
    #[derive(Clone, Copy, Debug)]
    enum OtherOrder {
        /// The order closes on the stream after the linked order's first frame.
        Closed,
        /// The order is restored at connect and still tracked.
        Restored,
    }

    /// An echo can link a new venue order to the ID it reuses before dispatch learns that the ID is
    /// another order's. The order's later frames, echoed or sparse, still report under its own venue
    /// order ID alone, and leave the other order alone.
    #[rstest]
    fn test_venue_order_linked_before_its_reuse_is_known_reports_without_the_id(
        #[values(OtherOrder::Closed, OtherOrder::Restored)] other: OtherOrder,
        #[values(false, true)] trade_echoes: bool,
        #[values(false, true)] close_echoes: bool,
    ) {
        let (emitter, mut rx) = emitter(true);
        let (state, cid) = match other {
            OtherOrder::Closed => tracked_state(OrderType::Limit, None),
            OtherOrder::Restored => restored_state(),
        };
        dispatch(
            &echoed_frame(REUSING_VENUE_ORDER_ID, cid.as_str(), "pending_new"),
            &state,
            &emitter,
        );
        let linked = state.lookup_order_client_id(REUSING_VENUE_ORDER_ID);

        match other {
            OtherOrder::Closed => {
                dispatch(
                    &sparse_frame(VENUE_ORDER_ID, "canceled", 0.0),
                    &state,
                    &emitter,
                );
            }
            OtherOrder::Restored => {
                state.record_restored_venue_order_id(cid, VenueOrderId::new(VENUE_ORDER_ID));
            }
        }
        drain(&mut rx);

        let trade = KrakenWsExecutionData {
            cl_ord_id: trade_echoes.then(|| cid.to_string()),
            ..reusing_trade(dec!(0.4))
        };
        let close = KrakenWsExecutionData {
            cl_ord_id: close_echoes.then(|| cid.to_string()),
            ..sparse_frame(REUSING_VENUE_ORDER_ID, "canceled", 0.4)
        };
        dispatch(&trade, &state, &emitter);
        dispatch(&close, &state, &emitter);

        assert_eq!(linked, Some(cid));
        let events = drain(&mut rx);
        assert!(!events.is_empty());

        for event in &events {
            let ids = match event {
                ExecutionEvent::Report(ExecutionReport::Order(report)) => {
                    (report.client_order_id, report.venue_order_id)
                }
                ExecutionEvent::Report(ExecutionReport::Fill(fill)) => {
                    (fill.client_order_id, fill.venue_order_id)
                }
                event => panic!("expected a report of the new order, was {event:?}"),
            };
            assert_eq!(ids, (None, VenueOrderId::new(REUSING_VENUE_ORDER_ID)));
        }
        let fills = events
            .iter()
            .filter(|event| matches!(event, ExecutionEvent::Report(ExecutionReport::Fill(_))))
            .count();
        assert_eq!(fills, 1, "{events:?}");
        assert_eq!(
            state.lookup_identity(&cid).is_some(),
            matches!(other, OtherOrder::Restored)
        );
        assert_eq!(
            state.previous_filled_qty(&cid).unwrap_or_default(),
            Quantity::default()
        );
    }

    /// The late `filled` frame of an order that its trade completed leaves the order this client
    /// submitted since under the same ID tracked, however often the ID closed in between, so the
    /// new order's own frames still dispatch as its events.
    #[rstest]
    fn test_late_filled_frame_leaves_a_later_order_of_the_id_tracked(
        #[values(false, true)] filled_echoes: bool,
        #[values(false, true)] accepted_before: bool,
    ) {
        const CLOSES: usize = 32;

        let (emitter, mut rx) = emitter(true);
        let (state, cid) = tracked_state(OrderType::Limit, None);

        for frame in FirstClose::Trade.frames() {
            dispatch(&frame, &state, &emitter);
        }

        for i in 0..CLOSES {
            let order_id = format!("OCLOSE-{i}");
            register_submitted(&state, cid);
            dispatch(
                &echoed_frame(&order_id, cid.as_str(), "new"),
                &state,
                &emitter,
            );
            dispatch(&sparse_frame(&order_id, "canceled", 0.0), &state, &emitter);
        }
        register_submitted(&state, cid);
        drain(&mut rx);
        let new = echoed_frame(REUSING_VENUE_ORDER_ID, cid.as_str(), "new");
        let filled = KrakenWsExecutionData {
            cl_ord_id: filled_echoes.then(|| cid.to_string()),
            ..sparse_frame(VENUE_ORDER_ID, "filled", 1.0)
        };
        let frames = if accepted_before {
            [new, filled]
        } else {
            [filled, new]
        };

        for frame in &frames {
            dispatch(frame, &state, &emitter);
        }
        dispatch(&reusing_trade(dec!(0.4)), &state, &emitter);

        let events = drain(&mut rx);
        assert!(
            matches!(
                events.as_slice(),
                [
                    ExecutionEvent::Order(OrderEventAny::Accepted(_)),
                    ExecutionEvent::Order(OrderEventAny::Filled(_)),
                ]
            ),
            "{events:?}"
        );
        assert!(state.lookup_identity(&cid).is_some());
    }

    /// An order this client submits under the ID of its filled order dispatches as tracked until it
    /// closes, however many other orders close meanwhile.
    #[rstest]
    fn test_order_resubmitted_under_a_filled_orders_id_stays_tracked_past_capacity(
        #[values(false, true)] is_quote_quantity: bool,
        #[values(false, true)] trade_echoes: bool,
    ) {
        let (emitter, mut rx) = emitter(true);
        let (state, cid) = tracked_state(OrderType::Limit, None);

        for frame in FirstClose::TradeThenFilled.frames() {
            dispatch(&frame, &state, &emitter);
        }

        if is_quote_quantity {
            state.record_untracked_submission(cid);
        } else {
            register_submitted(&state, cid);
        }
        dispatch(
            &echoed_frame(REUSING_VENUE_ORDER_ID, cid.as_str(), "new"),
            &state,
            &emitter,
        );

        for i in 0..DEDUP_CAPACITY {
            state.record_closed_venue_order_id(
                ClientOrderId::new(format!("O-{i}")),
                &format!("V-{i}"),
            );
        }
        drain(&mut rx);
        let trade = KrakenWsExecutionData {
            cl_ord_id: trade_echoes.then(|| cid.to_string()),
            ..reusing_trade(dec!(0.4))
        };
        dispatch(&trade, &state, &emitter);
        dispatch(
            &sparse_frame(REUSING_VENUE_ORDER_ID, "canceled", 0.4),
            &state,
            &emitter,
        );

        let outcomes: Vec<_> = drain(&mut rx)
            .iter()
            .map(|event| match event {
                ExecutionEvent::Order(OrderEventAny::Filled(event)) => {
                    (Some(event.client_order_id), OrderStatus::PartiallyFilled)
                }
                ExecutionEvent::Order(OrderEventAny::Canceled(event)) => {
                    (Some(event.client_order_id), OrderStatus::Canceled)
                }
                ExecutionEvent::Report(ExecutionReport::OrderWithFills(report, _)) => {
                    (report.client_order_id, report.order_status)
                }
                event => panic!("expected the new order's fill or close, was {event:?}"),
            })
            .collect();
        assert_eq!(
            outcomes,
            [
                (Some(cid), OrderStatus::PartiallyFilled),
                (Some(cid), OrderStatus::Canceled),
            ],
        );
    }

    /// An order this client submits under the ID of a restored order that closed takes the ID over:
    /// its frames dispatch as tracked, or report under the ID for a quote-quantity order, whether or
    /// not a REST reply links it first.
    #[rstest]
    #[case::tracked(false, false)]
    #[case::tracked_and_linked(false, true)]
    #[case::quote_quantity(true, false)]
    fn test_order_submitted_under_a_restored_orders_id_keeps_the_id(
        #[case] is_quote_quantity: bool,
        #[case] reply_first: bool,
    ) {
        let (emitter, mut rx) = emitter(true);
        let (state, cid) = restored_state();
        state.record_restored_venue_order_id(cid, VenueOrderId::new(VENUE_ORDER_ID));
        dispatch(
            &sparse_frame(VENUE_ORDER_ID, "canceled", 0.0),
            &state,
            &emitter,
        );

        if is_quote_quantity {
            state.record_untracked_submission(cid);
        } else {
            register_submitted(&state, cid);
        }

        if reply_first {
            reply(REUSING_VENUE_ORDER_ID, cid, &state, &emitter);
        }
        drain(&mut rx);
        dispatch(
            &echoed_frame(REUSING_VENUE_ORDER_ID, cid.as_str(), "new"),
            &state,
            &emitter,
        );
        dispatch(&reusing_trade(dec!(0.4)), &state, &emitter);

        let events = drain(&mut rx);

        if is_quote_quantity {
            assert!(
                matches!(
                    events.as_slice(),
                    [
                        ExecutionEvent::Report(ExecutionReport::OrderWithFills(new, _)),
                        ExecutionEvent::Report(ExecutionReport::OrderWithFills(traded, fills)),
                    ] if new.client_order_id == Some(cid)
                        && traded.client_order_id == Some(cid)
                        && fills.iter().all(|fill| fill.client_order_id == Some(cid))
                ),
                "{events:?}"
            );
        } else {
            assert!(
                matches!(
                    events.as_slice(),
                    [
                        ExecutionEvent::Order(OrderEventAny::Accepted(_)),
                        ExecutionEvent::Order(OrderEventAny::Filled(_)),
                    ]
                ),
                "{events:?}"
            );
        }
    }

    /// A venue order whose client order ID is another order's does not resolve to that order,
    /// although an earlier echo linked it or the ID was submitted again since.
    #[rstest]
    fn test_reusing_venue_order_resolves_to_no_tracked_order(
        #[values(false, true)] linked: bool,
        #[values(false, true)] submitted_again: bool,
    ) {
        let (emitter, _rx) = emitter(true);
        let (state, cid) = restored_state();

        if linked {
            state.cache_order_client_id(REUSING_VENUE_ORDER_ID, cid);
        }
        state.record_restored_venue_order_id(cid, VenueOrderId::new(VENUE_ORDER_ID));
        let frame = echoed_frame(REUSING_VENUE_ORDER_ID, cid.as_str(), "new");

        if submitted_again {
            dispatch(&frame, &state, &emitter);
            register_submitted(&state, cid);
        }

        let shortened = Arc::new(AtomicMap::new());
        assert!(!resolves_to_tracked_order(&frame, &state, &shortened));
        assert!(resolves_to_tracked_order(
            &echoed_frame(VENUE_ORDER_ID, cid.as_str(), "new"),
            &state,
            &shortened,
        ));
    }

    /// The link of a filled order stays for its late frames that omit `cl_ord_id`, whether its trade
    /// completed it or a late frame echoing its ID linked it again, also once this client submitted
    /// the ID again, and retires with the other bounded links when its `filled` frame never
    /// arrives.
    #[rstest]
    #[case::completed_by_its_trade(false, false)]
    #[case::relinked_by_a_late_frame(true, false)]
    #[case::relinked_after_a_resubmission(true, true)]
    fn test_filled_orders_link_retires_beyond_capacity(
        #[case] relinked_by_a_late_frame: bool,
        #[case] resubmitted: bool,
    ) {
        let (emitter, mut rx) = emitter(true);
        let (state, cid) = tracked_state(OrderType::Limit, None);
        let close = if relinked_by_a_late_frame {
            FirstClose::TradeThenFilled
        } else {
            FirstClose::Trade
        };

        for frame in close.frames() {
            dispatch(&frame, &state, &emitter);
        }

        if resubmitted {
            register_submitted(&state, cid);
        }

        if relinked_by_a_late_frame {
            dispatch(
                &KrakenWsExecutionData {
                    cl_ord_id: Some(cid.to_string()),
                    ..second_trade_execution()
                },
                &state,
                &emitter,
            );
        }
        drain(&mut rx);
        let linked = state.lookup_order_client_id(VENUE_ORDER_ID);

        for i in 0..DEDUP_CAPACITY {
            let order_id = format!("V-{i}");
            state.cache_order_client_id(&order_id, ClientOrderId::new(format!("O-{i}")));
            state.bound_link(&order_id);
        }

        assert_eq!(linked, Some(cid));
        assert_eq!(state.lookup_order_client_id(VENUE_ORDER_ID), None);
    }

    /// The link of an order dispatch does not track retires with the other bounded links, since its
    /// terminal frame can be lost, while a tracked open order keeps its link.
    #[rstest]
    fn test_untracked_orders_link_retires_beyond_capacity() {
        let (emitter, mut rx) = emitter(true);
        let (state, cid) = tracked_state(OrderType::Limit, None);
        let external = ClientOrderId::new("O-EXTERNAL");
        dispatch(
            &echoed_frame(VENUE_ORDER_ID, cid.as_str(), "new"),
            &state,
            &emitter,
        );
        dispatch(
            &echoed_frame(REUSING_VENUE_ORDER_ID, external.as_str(), "new"),
            &state,
            &emitter,
        );
        drain(&mut rx);
        let linked = state.lookup_order_client_id(REUSING_VENUE_ORDER_ID);

        for i in 0..DEDUP_CAPACITY {
            let order_id = format!("V-{i}");
            state.cache_order_client_id(&order_id, ClientOrderId::new(format!("O-{i}")));
            state.bound_link(&order_id);
        }

        assert_eq!(linked, Some(external));
        assert_eq!(state.lookup_order_client_id(REUSING_VENUE_ORDER_ID), None);
        assert_eq!(state.lookup_order_client_id(VENUE_ORDER_ID), Some(cid));
    }

    /// A frame of a closing or closed order leaves the quantity cached for its `cl_ord_id` to the
    /// next order under it, such as a quote-quantity order submitted again under the ID.
    #[rstest]
    fn test_closed_order_frames_leave_the_cached_quantity(
        #[values(false, true)] closed_before: bool,
    ) {
        let (emitter, mut rx) = emitter(true);
        let (state, cid) = tracked_state(OrderType::Limit, None);
        let quantities = Arc::new(AtomicMap::new());
        let dispatch = |exec: &KrakenWsExecutionData| {
            execution(
                exec,
                &state,
                &emitter,
                &instruments(),
                &Arc::new(AtomicMap::new()),
                &quantities,
                AccountId::from("KRAKEN-001"),
                UnixNanos::default(),
            );
        };

        if closed_before {
            dispatch(&sparse_frame(VENUE_ORDER_ID, "canceled", 0.0));
        }
        state.record_untracked_submission(cid);
        let late = if closed_before {
            KrakenWsExecutionData {
                exec_type: KrakenExecType::Restated,
                ..echoed_frame(VENUE_ORDER_ID, cid.as_str(), "new")
            }
        } else {
            echoed_frame(VENUE_ORDER_ID, cid.as_str(), "canceled")
        };
        dispatch(&KrakenWsExecutionData {
            order_qty: Some(dec!(1.0)),
            ..late
        });
        drain(&mut rx);

        assert_eq!(quantities.load().get(cid.as_str()), None);
    }

    /// An order this client submits again under the ID of its closed order dispatches as tracked at
    /// its new venue order ID, while late frames of either venue order dispatch nothing, whether or
    /// not an untracked order closed under the ID before both.
    #[rstest]
    fn test_order_resubmitted_under_a_filled_orders_id_dispatches_as_tracked(
        #[values(FirstClose::TradeThenFilled, FirstClose::Trade, FirstClose::Filled)]
        close: FirstClose,
        #[values(false, true)] reply_first: bool,
        #[values(false, true)] after_untracked: bool,
    ) {
        let (emitter, mut rx) = emitter(true);
        let (state, cid) = tracked_state(OrderType::Limit, None);

        if after_untracked {
            state.record_untracked_submission(cid);
            state.record_closed_venue_order_id(cid, "OUNTRK-CCCCC-CCCCCC");
            register_submitted(&state, cid);
        }

        for frame in close.frames() {
            dispatch(&frame, &state, &emitter);
        }
        drain(&mut rx);
        register_submitted(&state, cid);

        if reply_first {
            reply(REUSING_VENUE_ORDER_ID, cid, &state, &emitter);
        }
        dispatch(
            &echoed_frame(REUSING_VENUE_ORDER_ID, cid.as_str(), "new"),
            &state,
            &emitter,
        );
        dispatch(
            &echoed_frame(VENUE_ORDER_ID, cid.as_str(), "filled"),
            &state,
            &emitter,
        );
        dispatch(&reusing_trade(dec!(1.0)), &state, &emitter);
        dispatch(
            &sparse_frame(REUSING_VENUE_ORDER_ID, "filled", 1.0),
            &state,
            &emitter,
        );

        for order_id in [VENUE_ORDER_ID, REUSING_VENUE_ORDER_ID] {
            dispatch(
                &echoed_frame(order_id, cid.as_str(), "filled"),
                &state,
                &emitter,
            );
        }

        let events = drain(&mut rx);
        assert!(
            matches!(
                events.as_slice(),
                [
                    ExecutionEvent::Order(OrderEventAny::Accepted(_)),
                    ExecutionEvent::Order(OrderEventAny::Filled(_)),
                ]
            ),
            "{events:?}"
        );

        for event in &events {
            let ExecutionEvent::Order(event) = event else {
                unreachable!()
            };
            assert_eq!(
                (event.client_order_id(), event.venue_order_id()),
                (cid, Some(VenueOrderId::new(REUSING_VENUE_ORDER_ID))),
            );
        }
        assert!(state.lookup_identity(&cid).is_none());
        assert!(state.order_client_id_cache.is_empty());
    }

    #[rstest]
    #[case::filled(KrakenExecType::Filled, true)]
    #[case::canceled(KrakenExecType::Canceled, true)]
    #[case::expired(KrakenExecType::Expired, true)]
    #[case::new(KrakenExecType::New, false)]
    #[case::trade(KrakenExecType::Trade, false)]
    #[case::pending_new(KrakenExecType::PendingNew, false)]
    fn test_is_terminal_exec_type(#[case] exec_type: KrakenExecType, #[case] expected: bool) {
        assert_eq!(is_terminal_exec_type(exec_type), expected);
    }
}
