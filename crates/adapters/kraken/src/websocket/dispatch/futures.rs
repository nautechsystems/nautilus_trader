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

//! WebSocket execution dispatch for the Kraken Futures API.
//!
//! Routes `OpenOrdersDelta`, `OpenOrdersCancel`, and `FillsDelta` messages to
//! typed order events (for tracked orders) or status / fill reports (for
//! external orders) under the two-tier dispatch contract.

use std::sync::Arc;

use ahash::AHashMap;
use nautilus_core::{AtomicMap, UUID4, UnixNanos};
use nautilus_live::ExecutionEventEmitter;
use nautilus_model::{
    enums::{OrderStatus, OrderType, TimeInForce},
    events::{OrderCanceled, OrderEventAny, OrderUpdated},
    identifiers::{AccountId, ClientOrderId, InstrumentId, VenueOrderId},
    instruments::{Instrument, InstrumentAny},
    reports::OrderStatusReport,
    types::{Price, Quantity},
};
use ustr::Ustr;

use super::{
    DeltaSnapshot, OrderIdentity, PendingRemoval, WsDispatchState, ensure_accepted_emitted,
    fill_report_to_order_filled, resolve_client_order_id,
};
use crate::{
    common::{lookup_instrument_in_snapshot, parse::parse_venue_order_id},
    websocket::futures::{
        messages::{
            KrakenFuturesFill, KrakenFuturesFillsDelta, KrakenFuturesOpenOrdersCancel,
            KrakenFuturesOpenOrdersDelta,
        },
        parse::{
            parse_futures_ws_fill_report, parse_futures_ws_order_quantity,
            parse_futures_ws_order_status_report,
        },
    },
};

/// Dispatches a Kraken Futures `OpenOrdersDelta` message after the fills feed is ready.
///
/// Fill-driven cancel deltas (`is_cancel=true` with reason `full_fill`) are
/// skipped - the corresponding `FillsDelta` carries the real fill, so emitting
/// a synthetic Canceled here would race with the genuine `OrderFilled`.
/// Tracked cancellations close the order only once the fills feed has accounted
/// the removal's cumulative filled, so a fill still in flight is never orphaned.
#[expect(clippy::too_many_arguments)]
pub fn open_orders_delta(
    delta: &KrakenFuturesOpenOrdersDelta,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    instruments: &Arc<AtomicMap<InstrumentId, InstrumentAny>>,
    truncated_id_map: &Arc<AtomicMap<String, ClientOrderId>>,
    order_instrument_map: &Arc<AtomicMap<String, InstrumentId>>,
    venue_client_map: &Arc<AtomicMap<String, ClientOrderId>>,
    venue_order_qty: &Arc<AtomicMap<String, Quantity>>,
    account_id: AccountId,
    ts_init: UnixNanos,
) {
    open_orders_delta_with_fills_ready(
        delta,
        state,
        emitter,
        instruments,
        truncated_id_map,
        order_instrument_map,
        venue_client_map,
        venue_order_qty,
        account_id,
        ts_init,
        true,
    );
}

#[expect(clippy::too_many_arguments)]
pub(crate) fn open_orders_delta_with_fills_ready(
    delta: &KrakenFuturesOpenOrdersDelta,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    instruments: &Arc<AtomicMap<InstrumentId, InstrumentAny>>,
    truncated_id_map: &Arc<AtomicMap<String, ClientOrderId>>,
    order_instrument_map: &Arc<AtomicMap<String, InstrumentId>>,
    venue_client_map: &Arc<AtomicMap<String, ClientOrderId>>,
    venue_order_qty: &Arc<AtomicMap<String, Quantity>>,
    account_id: AccountId,
    ts_init: UnixNanos,
    fills_ready: bool,
) {
    if delta.is_fill_driven_cancel() && !delta.is_partial_fill_removal() {
        log::debug!(
            "Skipping fill-driven open_orders delta: order_id={}, reason={:?}",
            delta.order.order_id,
            delta.reason,
        );
        return;
    }

    let product_id = delta.order.instrument.as_str();
    let instruments = instruments.load();
    let Some(instrument) = lookup_instrument_in_snapshot(&instruments, product_id) else {
        log::warn!("No instrument for product_id: {product_id}");
        return;
    };

    let Ok(venue_order_id) = parse_venue_order_id(
        &delta.order.order_id,
        format_args!(
            "futures order delta, cli_ord_id={:?}, is_cancel={}",
            delta.order.cli_ord_id, delta.is_cancel
        ),
    )
    .inspect_err(|e| log::error!("{e}")) else {
        return;
    };

    let Ok(qty) = parse_futures_ws_order_quantity(&delta.order, instrument.size_precision())
        .inspect_err(|e| log::error!("Failed to parse order quantity: {e:#}"))
    else {
        return;
    };

    // Cancel-only messages need both cached fields for the external fallback
    order_instrument_map.insert(delta.order.order_id.clone(), instrument.id());
    venue_order_qty.insert(delta.order.order_id.clone(), qty);

    let echoed_id = delta
        .order
        .cli_ord_id
        .as_ref()
        .and_then(|id| resolve_client_order_id(id, truncated_id_map));

    let resolved_id = echoed_id.or_else(|| {
        resolve_linked_client_order_id(
            delta,
            venue_order_id,
            qty,
            state,
            &venue_client_map.load(),
            fills_ready,
        )
    });

    // Stale-report suppression: an order that already reached the filled
    // terminal state should not produce more events even if a late delta
    // arrives. `filled_orders` persists past `cleanup_terminal` precisely
    // for this check.
    if let Some(cid) = resolved_id
        && state.filled_orders.contains(&cid)
    {
        log::debug!(
            "Skipping stale open_orders delta for filled order: cid={cid}, order_id={}",
            delta.order.order_id,
        );
        return;
    }

    if let Some(client_order_id) = echoed_id {
        venue_client_map.insert(delta.order.order_id.clone(), client_order_id);
    }

    if let Some(client_order_id) = resolved_id
        && let Some(identity) = state.lookup_identity(&client_order_id)
    {
        if delta.is_cancel {
            cancel_tracked(
                delta,
                qty,
                client_order_id,
                venue_order_id,
                &identity,
                instrument,
                state,
                emitter,
                account_id,
                ts_init,
            );
            return;
        }

        delta_tracked(
            delta,
            qty,
            client_order_id,
            venue_order_id,
            &identity,
            instrument,
            state,
            emitter,
            account_id,
            ts_init,
            fills_ready,
        );

        return;
    }

    if delta.is_partial_fill_removal() {
        log::debug!(
            "Skipping untracked partial-fill removal: order_id={}",
            delta.order.order_id,
        );
        return;
    }

    // External / untracked: fall back to a status report.
    match parse_futures_ws_order_status_report(
        &delta.order,
        delta.is_cancel,
        delta.reason.as_deref(),
        instrument,
        account_id,
        ts_init,
    ) {
        Ok(mut report) => {
            if let Some(cid) = echoed_id {
                report = report.with_client_order_id(cid);
            }

            let tracked_id = venue_client_map
                .load()
                .get(delta.order.order_id.as_str())
                .copied()
                .filter(|cid| state.tracks_venue_order(cid, venue_order_id));

            if let Some(client_order_id) = tracked_id
                && let Some(identity) = state.lookup_identity(&client_order_id)
            {
                let is_superseded = !delta.is_cancel
                    && report.filled_qty
                        < state.accounted_filled_qty(&client_order_id, instrument.size_precision());

                // The engine takes a size whose fills are within one size increment of its own, and
                // the update for the fill that left the order open follows with its full state
                if is_superseded && state.has_open_qty(&client_order_id) {
                    log::debug!(
                        "Skipping open_orders delta older than a counted fill: \
                         cid={client_order_id}, order_id={}",
                        delta.order.order_id,
                    );
                    return;
                }

                if !delta.is_cancel && !is_superseded {
                    let is_raised = report.quantity > identity.quantity;
                    let reaches_size = report.filled_qty >= identity.quantity;

                    // Reconciliation does not resize an order pending cancel or closed, whose
                    // fills complete it at its size and are refused past it
                    if is_raised && reaches_size {
                        send_order_quantity(
                            report.quantity,
                            client_order_id,
                            venue_order_id,
                            &identity,
                            emitter,
                            account_id,
                            report.ts_last,
                            ts_init,
                        );
                    }

                    // Any other raise counts once reconciliation applies it, so that a fill that
                    // reaches the engine's size first still raises it
                    if !is_raised || reaches_size {
                        state.update_identity_quantity(&client_order_id, report.quantity);
                    }
                    state.record_open_qty(
                        client_order_id,
                        report.ts_last,
                        Some(report.quantity.saturating_sub(report.filled_qty)),
                    );
                }
                state.record_reported_fills(client_order_id, &report);
            }
            emitter.send_order_status_report(report);
        }
        Err(e) => log::error!("Failed to parse futures order status report: {e}"),
    }
}

fn resolve_linked_client_order_id(
    delta: &KrakenFuturesOpenOrdersDelta,
    venue_order_id: VenueOrderId,
    qty: Quantity,
    state: &WsDispatchState,
    venue_clients: &AHashMap<String, ClientOrderId>,
    fills_ready: bool,
) -> Option<ClientOrderId> {
    if delta.is_cancel || !fills_ready {
        return None;
    }

    let client_order_id = venue_clients.get(delta.order.order_id.as_str()).copied()?;
    let mut snapshot = state.delta_snapshots.get_mut(&client_order_id)?;
    if snapshot.venue_order_id != Some(venue_order_id) {
        return None;
    }

    // The tracked snapshot cannot account for updates that go through reconciliation
    if delta.order.qty.is_zero() || qty < snapshot.qty {
        snapshot.venue_order_id = None;
        return None;
    }

    Some(client_order_id)
}

#[expect(clippy::too_many_arguments)]
fn delta_tracked(
    delta: &KrakenFuturesOpenOrdersDelta,
    qty: Quantity,
    client_order_id: ClientOrderId,
    venue_order_id: VenueOrderId,
    identity: &OrderIdentity,
    instrument: &InstrumentAny,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    account_id: AccountId,
    ts_init: UnixNanos,
    fills_ready: bool,
) {
    let ts_event = millis_to_nanos(delta.order.last_update_time);
    let Ok(new_filled) = Quantity::from_decimal_dp(delta.order.filled, instrument.size_precision())
    else {
        log::error!("Failed to parse filled quantity: {}", delta.order.filled);
        return;
    };

    let already_accepted = state.emitted_accepted.contains(&client_order_id);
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

    let mut snapshot = DeltaSnapshot::new(
        venue_order_id,
        qty,
        new_filled,
        delta.order.limit_price,
        delta.order.stop_price,
    );

    let previous = state.previous_delta_snapshot(&client_order_id);

    // A first delta may reflect fills or amendments that preceded this stream
    let unconfirmed_terms = !fills_ready
        || delta.reason.as_deref() != Some("new_placed_order_by_user")
        || !delta.order.filled.is_zero()
        || qty != identity.quantity;

    if previous.map_or(unconfirmed_terms, |previous| {
        previous.venue_order_id != Some(venue_order_id)
    }) {
        snapshot.venue_order_id = None;
    }

    state.record_delta_snapshot(client_order_id, snapshot);
    state.record_open_qty(
        client_order_id,
        ts_event,
        Some(qty.saturating_sub(new_filled)),
    );

    if !already_accepted {
        // First delta seen for this order: the placement Accepted is enough
        return;
    }

    // A partial-fill notification alone emits nothing: FillsDelta carries the fill.
    // A simultaneous change to the order terms still acknowledges an amendment.
    let non_fill_changed = previous.is_some_and(|prev| !snapshot.non_fill_fields_match(&prev));
    if !non_fill_changed {
        return;
    }

    // Modify ack: refresh tracked quantity (size may have changed) and emit
    // OrderUpdated so the engine clears PendingUpdate.
    state.update_identity_quantity(&client_order_id, qty);
    let price = match delta
        .order
        .limit_price
        .map(|p| Price::from_decimal_dp(p, instrument.price_precision()))
        .transpose()
    {
        Ok(price) => price,
        Err(e) => {
            log::error!("Failed to parse limit price: {e}");
            return;
        }
    };
    let trigger_price = match delta
        .order
        .stop_price
        .map(|p| Price::from_decimal_dp(p, instrument.price_precision()))
        .transpose()
    {
        Ok(price) => price,
        Err(e) => {
            log::error!("Failed to parse stop price: {e}");
            return;
        }
    };

    let updated = OrderUpdated::new(
        emitter.trader_id(),
        identity.strategy_id,
        identity.instrument_id,
        client_order_id,
        qty,
        UUID4::new(),
        ts_event,
        ts_init,
        false,
        Some(venue_order_id),
        Some(account_id),
        price,
        trigger_price,
        None,
        false,
    );
    emitter.send_order_event(OrderEventAny::Updated(updated));
}

#[expect(clippy::too_many_arguments)]
fn cancel_tracked(
    delta: &KrakenFuturesOpenOrdersDelta,
    qty: Quantity,
    client_order_id: ClientOrderId,
    venue_order_id: VenueOrderId,
    identity: &OrderIdentity,
    instrument: &InstrumentAny,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    account_id: AccountId,
    ts_init: UnixNanos,
) {
    let ts_event = millis_to_nanos(delta.order.last_update_time);

    let Ok(venue_filled) =
        Quantity::from_decimal_dp(delta.order.filled, instrument.size_precision())
    else {
        log::error!("Failed to parse filled quantity: {}", delta.order.filled);
        return;
    };

    let recorded_filled = state
        .previous_filled_qty(&client_order_id)
        .unwrap_or_else(|| Quantity::zero(instrument.size_precision()));

    if recorded_filled < venue_filled {
        log::debug!(
            "Deferring cancellation for {client_order_id}: filled={recorded_filled}, \
             venue_filled={venue_filled}",
        );

        // The engine refuses fills past its size, and no later update raises it
        if venue_filled > identity.quantity {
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
            send_order_quantity(
                qty,
                client_order_id,
                venue_order_id,
                identity,
                emitter,
                account_id,
                ts_event,
                ts_init,
            );
            state.update_identity_quantity(&client_order_id, qty);
        }
        state.insert_pending_removal(
            client_order_id,
            PendingRemoval {
                venue_filled,
                reason: delta.reason.clone(),
                ts_event,
            },
        );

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
        emitter.trader_id(),
        identity.strategy_id,
        identity.instrument_id,
        client_order_id,
        UUID4::new(),
        ts_event,
        ts_init,
        false,
        Some(venue_order_id),
        Some(account_id),
        delta.reason.as_deref().map(Ustr::from),
    );
    emitter.send_order_event(OrderEventAny::Canceled(canceled));
    state.cleanup_terminal(&client_order_id);
}

/// Dispatches a Kraken Futures `OpenOrdersCancel` (cancel-only) message.
#[expect(clippy::too_many_arguments)]
pub fn open_orders_cancel(
    cancel: &KrakenFuturesOpenOrdersCancel,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    truncated_id_map: &Arc<AtomicMap<String, ClientOrderId>>,
    order_instrument_map: &Arc<AtomicMap<String, InstrumentId>>,
    venue_client_map: &Arc<AtomicMap<String, ClientOrderId>>,
    venue_order_qty: &Arc<AtomicMap<String, Quantity>>,
    account_id: AccountId,
    ts_init: UnixNanos,
) {
    // Skip fill-driven removals (the FillsDelta carries the real fill).
    if let Some(ref reason) = cancel.reason
        && (reason == "full_fill" || reason == "partial_fill")
    {
        log::debug!(
            "Skipping fill-driven cancel: order_id={}, reason={reason}",
            cancel.order_id,
        );
        return;
    }

    let Ok(venue_order_id) = parse_venue_order_id(
        &cancel.order_id,
        format_args!(
            "futures open orders cancel, cli_ord_id={:?}",
            cancel.cli_ord_id
        ),
    )
    .inspect_err(|e| log::error!("{e}")) else {
        return;
    };
    let resolved_id = cancel
        .cli_ord_id
        .as_ref()
        .and_then(|id| resolve_client_order_id(id, truncated_id_map))
        .or_else(|| venue_client_map.load().get(&cancel.order_id).copied());

    if let Some(client_order_id) = resolved_id
        && let Some(identity) = state.lookup_identity(&client_order_id)
    {
        let ts_event = ts_init;
        ensure_accepted_emitted(
            client_order_id,
            venue_order_id,
            account_id,
            &identity,
            state,
            emitter,
            ts_event,
            ts_init,
        );
        let canceled = OrderCanceled::new(
            emitter.trader_id(),
            identity.strategy_id,
            identity.instrument_id,
            client_order_id,
            UUID4::new(),
            ts_event,
            ts_init,
            false,
            Some(venue_order_id),
            Some(account_id),
            cancel.reason.as_deref().map(Ustr::from),
        );
        emitter.send_order_event(OrderEventAny::Canceled(canceled));
        state.cleanup_terminal(&client_order_id);
        return;
    }

    // External fallback: build a status report from the side caches.
    let Some(instrument_id) = order_instrument_map.load().get(&cancel.order_id).copied() else {
        log::warn!(
            "Cannot resolve instrument for cancel: order_id={}, \
             order not seen in previous delta",
            cancel.order_id
        );
        return;
    };

    let Some(quantity) = venue_order_qty.load().get(&cancel.order_id).copied() else {
        log::warn!(
            "Cannot resolve quantity for cancel: order_id={}, skipping",
            cancel.order_id
        );
        return;
    };

    let report = OrderStatusReport::new(
        account_id,
        instrument_id,
        resolved_id,
        venue_order_id,
        None,
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Canceled,
        quantity,
        Quantity::zero(0),
        ts_init,
        ts_init,
        ts_init,
        None,
    );
    let report = if let Some(ref reason) = cancel.reason
        && !reason.is_empty()
    {
        report.with_cancel_reason(reason.clone())
    } else {
        report
    };
    emitter.send_order_status_report(report);
}

/// Dispatches a Kraken Futures `FillsDelta` message.
#[expect(clippy::too_many_arguments)]
pub fn fills_delta(
    fills_delta: &KrakenFuturesFillsDelta,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    instruments: &Arc<AtomicMap<InstrumentId, InstrumentAny>>,
    truncated_id_map: &Arc<AtomicMap<String, ClientOrderId>>,
    venue_client_map: &Arc<AtomicMap<String, ClientOrderId>>,
    account_id: AccountId,
    ts_init: UnixNanos,
) {
    let instruments = instruments.load();
    let venue_clients = venue_client_map.load();

    for fill in &fills_delta.fills {
        single_fill(
            fill,
            state,
            emitter,
            &instruments,
            truncated_id_map,
            &venue_clients,
            account_id,
            ts_init,
        );
    }
}

#[expect(clippy::too_many_arguments)]
fn single_fill(
    fill: &KrakenFuturesFill,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    instruments: &AHashMap<InstrumentId, InstrumentAny>,
    truncated_id_map: &Arc<AtomicMap<String, ClientOrderId>>,
    venue_client_map: &AHashMap<String, ClientOrderId>,
    account_id: AccountId,
    ts_init: UnixNanos,
) {
    let product_id = match &fill.instrument {
        Some(id) => id.as_str(),
        None => {
            invalidate_fill_link(&fill.order_id, state, venue_client_map);

            log::warn!("Fill missing instrument field: fill_id={}", fill.fill_id);
            return;
        }
    };

    let Some(instrument) = lookup_instrument_in_snapshot(instruments, product_id) else {
        invalidate_fill_link(&fill.order_id, state, venue_client_map);

        log::warn!("No instrument for product_id: {product_id}");
        return;
    };

    let mut report = match parse_futures_ws_fill_report(fill, instrument, account_id, ts_init) {
        Ok(report) => report,
        Err(e) => {
            invalidate_fill_link(&fill.order_id, state, venue_client_map);

            log::error!("Failed to parse futures fill report: {e}");
            return;
        }
    };

    let resolved_id = fill
        .cli_ord_id
        .as_deref()
        .and_then(|id| resolve_client_order_id(id, truncated_id_map))
        .or_else(|| venue_client_map.get(&fill.order_id).copied());

    if let Some(cid) = resolved_id
        && state.filled_orders.contains(&cid)
    {
        log::debug!(
            "Skipping stale fill for filled order: cid={cid}, order_id={}",
            fill.order_id,
        );
        return;
    }

    if let Some(client_order_id) = resolved_id {
        report.client_order_id = Some(client_order_id);

        if let Some(identity) = state.lookup_identity(&client_order_id) {
            if state.check_and_insert_trade(report.trade_id) {
                log::debug!(
                    "Skipping duplicate fill for {client_order_id}: trade_id={}",
                    report.trade_id
                );
                return;
            }

            let previous = state
                .previous_filled_qty(&client_order_id)
                .unwrap_or_else(|| Quantity::zero(instrument.size_precision()));
            let cumulative = previous + report.last_qty;
            state.record_filled_qty(client_order_id, cumulative);

            let remaining = fill_remaining_qty(fill, instrument.size_precision());
            let inferred = state.take_inferred_qty(&client_order_id, &report, remaining);
            let remaining = state.record_open_qty(client_order_id, report.ts_event, remaining);
            let mut quantity = identity.quantity;

            if inferred.is_positive() {
                log::warn!(
                    "Reconciliation already inferred {inferred} of fill {} for {client_order_id} \
                     from a status report, skipping that quantity",
                    report.trade_id,
                );
            }

            if report.last_qty > inferred {
                report.last_qty = report.last_qty - inferred;
                ensure_accepted_emitted(
                    client_order_id,
                    report.venue_order_id,
                    account_id,
                    &identity,
                    state,
                    emitter,
                    report.ts_event,
                    ts_init,
                );

                let accounted =
                    state.accounted_filled_qty(&client_order_id, instrument.size_precision());

                if let Some(raised) = raised_order_qty(quantity, accounted, remaining) {
                    quantity = raised;
                    state.update_identity_quantity(&client_order_id, quantity);
                    send_order_quantity(
                        quantity,
                        client_order_id,
                        report.venue_order_id,
                        &identity,
                        emitter,
                        account_id,
                        report.ts_event,
                        ts_init,
                    );
                }
                let filled = fill_report_to_order_filled(
                    &report,
                    emitter.trader_id(),
                    &identity,
                    instrument.quote_currency(),
                    client_order_id,
                );
                emitter.send_order_event(OrderEventAny::Filled(filled));
            }

            if cumulative >= quantity && !remaining.is_some_and(|remaining| remaining.is_positive())
            {
                state.insert_filled(client_order_id);
                state.cleanup_terminal(&client_order_id);
                return;
            }

            if let Some(pending) = state.pending_removal(&client_order_id)
                && cumulative >= pending.venue_filled
            {
                state.remove_pending_removal(&client_order_id);

                let canceled = OrderCanceled::new(
                    emitter.trader_id(),
                    identity.strategy_id,
                    identity.instrument_id,
                    client_order_id,
                    UUID4::new(),
                    pending.ts_event,
                    ts_init,
                    false,
                    Some(report.venue_order_id),
                    Some(account_id),
                    pending.reason.as_deref().map(Ustr::from),
                );
                emitter.send_order_event(OrderEventAny::Canceled(canceled));
                state.cleanup_terminal(&client_order_id);
            }
            return;
        }
    }

    // External fallback.
    if state.check_and_insert_trade(report.trade_id) {
        log::debug!(
            "Skipping duplicate external fill: trade_id={}",
            report.trade_id
        );
        return;
    }
    emitter.send_fill_report(report);
}

/// Returns the quantity the fill reports still open on its order, if valid.
///
/// A zero, absent or invalid remaining defers to the tracked quantity: the venue figure only keeps
/// an order open, since Kraken does not document what it reports for an order canceled while a fill
/// is in flight.
fn fill_remaining_qty(fill: &KrakenFuturesFill, size_precision: u8) -> Option<Quantity> {
    fill.remaining_order_qty
        .and_then(|remaining| Quantity::from_decimal_dp(remaining, size_precision).ok())
}

/// Returns the size a fill proves for an order it would otherwise complete at the tracked quantity.
///
/// A fill can arrive before the update that raises its order's size, and the engine does not reopen
/// an order it has filled. The quantity filled and the quantity the latest execution left open are a
/// lower bound of the new size, since dispatch does not see a fill the stream missed until an
/// update reports it.
fn raised_order_qty(
    quantity: Quantity,
    filled: Quantity,
    remaining: Option<Quantity>,
) -> Option<Quantity> {
    let proven = filled + remaining?;

    (filled >= quantity && proven > quantity).then_some(proven)
}

#[expect(clippy::too_many_arguments)]
fn send_order_quantity(
    quantity: Quantity,
    client_order_id: ClientOrderId,
    venue_order_id: VenueOrderId,
    identity: &OrderIdentity,
    emitter: &ExecutionEventEmitter,
    account_id: AccountId,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
) {
    let updated = OrderUpdated::new(
        emitter.trader_id(),
        identity.strategy_id,
        identity.instrument_id,
        client_order_id,
        quantity,
        UUID4::new(),
        ts_event,
        ts_init,
        false,
        Some(venue_order_id),
        Some(account_id),
        None,
        None,
        None,
        false,
    );
    emitter.send_order_event(OrderEventAny::Updated(updated));
}

#[inline]
fn millis_to_nanos(millis: i64) -> UnixNanos {
    UnixNanos::from((millis as u64) * 1_000_000)
}

fn invalidate_fill_link(
    order_id: &str,
    state: &WsDispatchState,
    venue_client_map: &AHashMap<String, ClientOrderId>,
) {
    if let Some(client_order_id) = venue_client_map.get(order_id)
        && let Some(mut snapshot) = state.delta_snapshots.get_mut(client_order_id)
        && snapshot
            .venue_order_id
            .is_some_and(|venue_order_id| venue_order_id.as_str() == order_id)
    {
        snapshot.venue_order_id = None;
    }
}
