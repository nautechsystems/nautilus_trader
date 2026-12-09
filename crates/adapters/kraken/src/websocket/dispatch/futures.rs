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
    identifiers::{AccountId, ClientOrderId, InstrumentId, TradeId, VenueOrderId},
    instruments::{Instrument, InstrumentAny},
    reports::{FillReport, OrderStatusReport},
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

/// Dispatches a Kraken Futures `OpenOrdersDelta` message.
///
/// Fill-driven cancel deltas (`is_cancel=true` with reason `full_fill`) are
/// skipped - the corresponding `FillsDelta` carries the real fill, so emitting
/// a synthetic Canceled here would race with the genuine `OrderFilled`.
/// Tracked cancellations close the order only once its real fills cover the
/// removal's cumulative filled, so a real fill the engine has not applied is
/// never orphaned. A delta without the `cli_ord_id` echo applies to a tracked
/// order only under the venue order ID an echoing frame linked to it.
///
/// Returns the client order ID of a tracked order whose cancellation this delta
/// parked, so the client can recover the fill it waits for.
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
) -> Option<ClientOrderId> {
    if delta.is_fill_driven_cancel() && !delta.is_partial_fill_removal() {
        log::debug!(
            "Skipping fill-driven open_orders delta: order_id={}, reason={:?}",
            delta.order.order_id,
            delta.reason,
        );
        return None;
    }

    let product_id = delta.order.instrument.as_str();
    let instruments = instruments.load();
    let Some(instrument) = lookup_instrument_in_snapshot(&instruments, product_id) else {
        log::warn!("No instrument for product_id: {product_id}");
        return None;
    };

    let Ok(venue_order_id) = parse_venue_order_id(
        &delta.order.order_id,
        format_args!(
            "futures order delta, cli_ord_id={:?}, is_cancel={}",
            delta.order.cli_ord_id, delta.is_cancel
        ),
    )
    .inspect_err(|e| log::error!("{e}")) else {
        return None;
    };

    let Ok(qty) = parse_futures_ws_order_quantity(&delta.order, instrument.size_precision())
        .inspect_err(|e| log::error!("Failed to parse order quantity: {e:#}"))
    else {
        return None;
    };

    // Cancel-only messages need both cached fields for the external fallback
    order_instrument_map.insert(delta.order.order_id.clone(), instrument.id());
    venue_order_qty.insert(delta.order.order_id.clone(), qty);

    let resolved_id = resolve_frame_client_order_id(
        delta.order.cli_ord_id.as_deref(),
        &delta.order.order_id,
        state,
        truncated_id_map,
        &venue_client_map.load(),
    );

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
        return None;
    }

    if let Some(client_order_id) = resolved_id {
        venue_client_map.insert(delta.order.order_id.clone(), client_order_id);
        if let Some(identity) = state.lookup_identity(&client_order_id) {
            state.link_venue_order_id(client_order_id, venue_order_id);

            if delta.is_cancel {
                return cancel_tracked(
                    delta,
                    client_order_id,
                    venue_order_id,
                    &identity,
                    instrument,
                    state,
                    emitter,
                    account_id,
                    ts_init,
                );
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
            );

            return None;
        }
    }

    if delta.is_partial_fill_removal() {
        log::debug!(
            "Skipping untracked partial-fill removal: order_id={}",
            delta.order.order_id,
        );
        return None;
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
            if let Some(cid) = resolved_id {
                report = report.with_client_order_id(cid);
            }
            emitter.send_order_status_report(report);
        }
        Err(e) => log::error!("Failed to parse futures order status report: {e}"),
    }

    None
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

    let snapshot = DeltaSnapshot::new(
        qty,
        new_filled,
        delta.order.limit_price,
        delta.order.stop_price,
    );

    if !already_accepted {
        // First delta seen for this order: the placement Accepted is enough.
        state.record_delta_snapshot(client_order_id, snapshot);
        return;
    }

    // Follow-up delta. The two emission-relevant signals are independent:
    //   * filled increased       -> partial-fill notification (FillsDelta has it,
    //                               nothing to emit from here)
    //   * non-fill field changed -> modify acknowledgement (emit OrderUpdated)
    // Both can be true simultaneously when a user amends a partially filled
    // order, so check the modify branch regardless of fill movement.
    let previous = state.previous_delta_snapshot(&client_order_id);
    state.record_delta_snapshot(client_order_id, snapshot);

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

/// Returns the client order ID when the cancellation waits for a real fill.
#[expect(clippy::too_many_arguments)]
fn cancel_tracked(
    delta: &KrakenFuturesOpenOrdersDelta,
    client_order_id: ClientOrderId,
    venue_order_id: VenueOrderId,
    identity: &OrderIdentity,
    instrument: &InstrumentAny,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    account_id: AccountId,
    ts_init: UnixNanos,
) -> Option<ClientOrderId> {
    let ts_event = millis_to_nanos(delta.order.last_update_time);

    let Ok(venue_filled) =
        Quantity::from_decimal_dp(delta.order.filled, instrument.size_precision())
    else {
        log::error!("Failed to parse filled quantity: {}", delta.order.filled);
        return None;
    };

    let real_filled = state
        .real_filled_qty(&client_order_id)
        .unwrap_or_else(|| Quantity::zero(instrument.size_precision()));

    if real_filled < venue_filled {
        let parked = state.insert_pending_removal(
            client_order_id,
            PendingRemoval {
                venue_order_id,
                venue_filled,
                reason: delta.reason.clone(),
                ts_event,
            },
        );

        // Taken here when a fill the engine applied after the read above covers the removal
        if let Some(removal) = state.take_covered_removal(&client_order_id) {
            release_removal(
                &removal,
                client_order_id,
                identity,
                state,
                emitter,
                account_id,
                ts_init,
            );
            return None;
        }

        log::warn!(
            "Deferring cancellation for {client_order_id} until its fill reaches the engine: \
             real_filled={real_filled}, venue_filled={venue_filled}",
        );
        return parked.then_some(client_order_id);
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
    None
}

/// Closes a tracked order whose parked removal the caller took, with the removal's reason and
/// event time.
fn release_removal(
    removal: &PendingRemoval,
    client_order_id: ClientOrderId,
    identity: &OrderIdentity,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    account_id: AccountId,
    ts_init: UnixNanos,
) {
    let canceled = OrderCanceled::new(
        emitter.trader_id(),
        identity.strategy_id,
        identity.instrument_id,
        client_order_id,
        UUID4::new(),
        removal.ts_event,
        ts_init,
        false,
        Some(removal.venue_order_id),
        Some(account_id),
        removal.reason.as_deref().map(Ustr::from),
    );
    emitter.send_order_event(OrderEventAny::Canceled(canceled));
    state.cleanup_terminal(&client_order_id);
}

/// Records the real fills the engine holds for a tracked order once it applies or voids one of
/// the order's fills, whether this stream or reconciliation supplied the fill, and closes the
/// order when they cover its parked removal.
///
/// `held_fills` names each real fill the engine holds with the quantity it holds after the
/// engine's voids. An inferred reconciliation fill is not a real fill.
pub fn fill_applied(
    client_order_id: ClientOrderId,
    held_fills: &[(TradeId, Quantity)],
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    account_id: AccountId,
    ts_init: UnixNanos,
) {
    let Some(identity) = state.lookup_identity(&client_order_id) else {
        return;
    };

    // An order the engine holds a fill of is past acceptance, so dispatch sends it none
    state.insert_accepted(client_order_id);
    state.record_held_fills(client_order_id, held_fills);

    if let Some(removal) = state.take_covered_removal(&client_order_id) {
        release_removal(
            &removal,
            client_order_id,
            &identity,
            state,
            emitter,
            account_id,
            ts_init,
        );
    }
}

/// Sends the fills a venue lookup found for a tracked order whose cancellation is parked, as the
/// fills feed would, so a fill whose frame never arrived reaches the engine ahead of the
/// cancellation. A fill already sent is skipped.
pub fn recovered_fills(
    client_order_id: ClientOrderId,
    reports: &[FillReport],
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    instruments: &Arc<AtomicMap<InstrumentId, InstrumentAny>>,
    account_id: AccountId,
    ts_init: UnixNanos,
) {
    let Some(removal) = state.pending_removal(&client_order_id) else {
        return;
    };

    let Some(identity) = state.lookup_identity(&client_order_id) else {
        return;
    };

    let instruments = instruments.load();
    let Some(instrument) = instruments.get(&identity.instrument_id) else {
        log::warn!(
            "No instrument {} to recover the fills of {client_order_id}",
            identity.instrument_id,
        );
        return;
    };

    for report in reports
        .iter()
        .filter(|report| report.venue_order_id == removal.venue_order_id)
    {
        let mut report = report.clone();
        report.client_order_id = Some(client_order_id);
        tracked_fill(
            &report,
            client_order_id,
            &identity,
            instrument,
            state,
            emitter,
            account_id,
            ts_init,
        );

        if state.pending_removal(&client_order_id).is_none() {
            return;
        }
    }
}

/// Hands a parked cancellation whose fill no venue lookup found to reconciliation, as a canceled
/// status report stating the venue's cumulative filled quantity, and forgets the order.
///
/// The engine infers the fill the report states beyond the fills it holds, as for a cancellation
/// without a tracked order.
pub fn release_unrecovered_removal(
    client_order_id: ClientOrderId,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    account_id: AccountId,
    ts_init: UnixNanos,
) {
    let Some(removal) = state.take_pending_removal(&client_order_id) else {
        return;
    };

    let Some(identity) = state.lookup_identity(&client_order_id) else {
        return;
    };

    log::error!(
        "Kraken Futures fill recovery exhausted for {client_order_id}, venue_order_id={}, \
         venue_filled={}, real_filled={:?}; releasing the cancellation for reconciliation",
        removal.venue_order_id,
        removal.venue_filled,
        state.real_filled_qty(&client_order_id),
    );

    let report = OrderStatusReport::new(
        account_id,
        identity.instrument_id,
        Some(client_order_id),
        removal.venue_order_id,
        Some(identity.order_side),
        identity.order_type,
        TimeInForce::Gtc,
        OrderStatus::Canceled,
        identity.quantity,
        removal.venue_filled,
        removal.ts_event,
        removal.ts_event,
        ts_init,
        None,
    );
    let report = match removal.reason {
        Some(reason) if !reason.is_empty() => report.with_cancel_reason(reason),
        _ => report,
    };
    emitter.send_order_status_report(report);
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
    let resolved_id = resolve_frame_client_order_id(
        cancel.cli_ord_id.as_deref(),
        &cancel.order_id,
        state,
        truncated_id_map,
        &venue_client_map.load(),
    );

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
            log::warn!("Fill missing instrument field: fill_id={}", fill.fill_id);
            return;
        }
    };

    let Some(instrument) = lookup_instrument_in_snapshot(instruments, product_id) else {
        log::warn!("No instrument for product_id: {product_id}");
        return;
    };

    let mut report = match parse_futures_ws_fill_report(fill, instrument, account_id, ts_init) {
        Ok(report) => report,
        Err(e) => {
            log::error!("Failed to parse futures fill report: {e}");
            return;
        }
    };

    let resolved_id = resolve_frame_client_order_id(
        fill.cli_ord_id.as_deref(),
        &fill.order_id,
        state,
        truncated_id_map,
        venue_client_map,
    );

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
            tracked_fill(
                &report,
                client_order_id,
                &identity,
                instrument,
                state,
                emitter,
                account_id,
                ts_init,
            );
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

/// Resolves a frame's client order ID from its `cli_ord_id` echo or, without a valid echo, from
/// its venue order ID when an echoing delta linked that venue order ID to the order while this
/// client tracked it. A link made while the client order ID named no tracked order is not used,
/// since a later order of this client can reuse the ID.
fn resolve_frame_client_order_id(
    cli_ord_id: Option<&str>,
    order_id: &str,
    state: &WsDispatchState,
    truncated_id_map: &Arc<AtomicMap<String, ClientOrderId>>,
    venue_clients: &AHashMap<String, ClientOrderId>,
) -> Option<ClientOrderId> {
    cli_ord_id
        .and_then(|id| resolve_client_order_id(id, truncated_id_map))
        .or_else(|| {
            venue_clients
                .get(order_id)
                .copied()
                .filter(|cid| state.is_linked_to(cid, order_id))
        })
}

/// Sends a tracked order's fill once, and closes the order when the fill completes it or its real
/// fills then cover its parked removal.
#[expect(clippy::too_many_arguments)]
fn tracked_fill(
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
            "Skipping duplicate fill for {client_order_id}: trade_id={}",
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

    // Recorded before the send: once the engine applies the fill it can release the order's
    // parked removal and clean up its state
    let previous = state
        .previous_filled_qty(&client_order_id)
        .unwrap_or_else(|| Quantity::zero(instrument.size_precision()));
    let cumulative = previous + report.last_qty;
    state.record_filled_qty(client_order_id, cumulative);
    emitter.send_order_event(OrderEventAny::Filled(filled));

    // Recorded after the send, so a removal this fill covers is released on any thread only
    // behind the fill
    state.record_sent_fill(client_order_id, report.trade_id, report.last_qty);

    if cumulative >= identity.quantity {
        state.insert_filled(client_order_id);
        state.cleanup_terminal(&client_order_id);
        return;
    }

    if let Some(removal) = state.take_covered_removal(&client_order_id) {
        release_removal(
            &removal,
            client_order_id,
            identity,
            state,
            emitter,
            account_id,
            ts_init,
        );
    }
}

#[inline]
fn millis_to_nanos(millis: i64) -> UnixNanos {
    UnixNanos::from((millis as u64) * 1_000_000)
}
