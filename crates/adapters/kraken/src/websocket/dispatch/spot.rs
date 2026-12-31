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

use std::{borrow::Cow, collections::VecDeque, sync::Arc};

use ahash::AHashSet;
use nautilus_common::messages::ExecutionReport;
use nautilus_core::{AtomicMap, UUID4, UnixNanos};
use nautilus_live::ExecutionEventEmitter;
use nautilus_model::{
    enums::{OrderSide, OrderStatus, OrderType, TimeInForce},
    events::{
        OrderAccepted, OrderCanceled, OrderEventAny, OrderExpired, OrderTriggered, OrderUpdated,
    },
    identifiers::{AccountId, ClientOrderId, InstrumentId, TradeId, VenueOrderId},
    instruments::{Instrument, InstrumentAny},
    reports::{FillReport, OrderStatusReport},
    types::{Price, Quantity},
};
use rust_decimal::Decimal;
use ustr::Ustr;

use super::{
    DeferredSpotExecution, DeferredSpotExecutions, OrderIdentity, QueriedOrderOwner,
    SpotOrderOwner, StartupReadFill, WsDispatchState, ensure_accepted_emitted,
    fill_report_to_order_filled, resolve_client_order_id,
};
use crate::{
    common::{enums::KrakenOrderType, lookup_instrument_in_snapshot, parse::parse_venue_order_id},
    websocket::spot_v2::{
        enums::{KrakenExecType, KrakenWsOrderStatus},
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

impl SpotOrderShape {
    fn from_report_terms(
        report: &OrderStatusReport,
        kraken_order_type: Option<KrakenOrderType>,
    ) -> Self {
        Self {
            retained: RetainedOrderFields::from_order_status_report_terms(
                report,
                kraken_order_type,
            ),
            triggered: report.order_status == OrderStatus::Triggered,
        }
    }

    fn merge_report(
        &mut self,
        report: &OrderStatusReport,
        kraken_order_type: Option<KrakenOrderType>,
    ) {
        self.retained
            .merge_order_status_report(report, kraken_order_type);
        self.triggered |= report.order_status == OrderStatus::Triggered;
    }
}

const DEFERRED_EXECUTIONS_PER_ORDER: usize = 64;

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
        &mut state.deferred_spot_executions.lock(),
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
    deferred_spot_executions: &mut DeferredSpotExecutions,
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

    if let Some(DeferredSpotExecution::Ambiguous(frames)) =
        deferred_spot_executions.get_mut(&exec.order_id)
    {
        if frames.len() == DEFERRED_EXECUTIONS_PER_ORDER {
            frames.pop_front();
            log::warn!(
                "Deferred executions reached capacity for Kraken Spot order {}",
                exec.order_id
            );
        }

        frames.push_back(exec.clone());
        return;
    }

    let order = frame_order(exec, state, truncated_id_map);
    if matches!(order, FrameOrder::Ambiguous) {
        match parse_venue_order_id(&exec.order_id, "spot execution") {
            Ok(_) => deferred_spot_executions.insert(
                exec.order_id.clone(),
                DeferredSpotExecution::Ambiguous(VecDeque::from([exec.clone()])),
            ),
            Err(e) => log::warn!("{e}"),
        }

        return;
    }

    let handled = execution_inner(
        exec,
        order,
        state,
        deferred_spot_executions,
        emitter,
        instruments,
        order_qty_cache,
        account_id,
        ts_init,
    );

    if handled && is_terminal_exec_type(exec.exec_type) {
        match order {
            FrameOrder::Unlinked if state.has_pending_submissions() => {
                deferred_spot_executions.insert(
                    exec.order_id.clone(),
                    DeferredSpotExecution::Close(Box::new(exec.clone())),
                );
            }
            FrameOrder::Closed => {}
            _ => {
                deferred_spot_executions.remove(&exec.order_id);
            }
        }

        state.forget_order_symbol(&exec.order_id);
        state.record_closed_order(&exec.order_id);
        state.forget_spot_order_shape(&exec.order_id);
        state.forget_venue_order_type(&exec.order_id);
        if order_qty_cache.contains_key(&exec.order_id) {
            order_qty_cache.remove(&exec.order_id);
        }
    }
}

/// Links a venue order to the submitted order its acknowledgment names, and dispatches the venue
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
    let mut deferred_spot_executions = state.deferred_spot_executions.lock();
    let key = venue_order_id.to_string();

    if !bind_submitted_order(&key, client_order_id, state, &deferred_spot_executions) {
        return;
    }

    replay_deferred_spot_executions(
        &key,
        None,
        state,
        &mut deferred_spot_executions,
        emitter,
        instruments,
        truncated_id_map,
        order_qty_cache,
        account_id,
        ts_init,
    );
}

/// Emits a `query_order` report (with any fetched fills) for an open Spot order, binds its venue
/// order ID in dispatch state when it names a local order, and replays any deferred executions for
/// that venue order.
#[expect(clippy::too_many_arguments)]
pub(crate) fn emit_and_link_queried_open_order(
    report: OrderStatusReport,
    owner: QueriedOrderOwner,
    fills: Vec<FillReport>,
    known_trade_ids: &AHashSet<TradeId>,
    order_trade_ids: &[TradeId],
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    instruments: &Arc<AtomicMap<InstrumentId, InstrumentAny>>,
    truncated_id_map: &Arc<AtomicMap<String, ClientOrderId>>,
    order_qty_cache: &Arc<AtomicMap<String, Decimal>>,
    account_id: AccountId,
    ts_init: UnixNanos,
) -> anyhow::Result<()> {
    let mut deferred_spot_executions = state.deferred_spot_executions.lock();
    let venue_order_id = report.venue_order_id;
    let venue_id = venue_order_id.as_str();
    let key = venue_order_id.to_string();

    if !state.can_emit_queried_order(venue_id, owner, &deferred_spot_executions) {
        return Ok(());
    }

    let owner_cid = owner.client_order_id();
    let open_owner = state.lookup_open_order(venue_id);
    let was_already_bound = matches!(
        (open_owner, owner_cid),
        (Some(SpotOrderOwner::Local(existing)), Some(cid)) if existing == cid
    );

    let symbol = report.instrument_id.symbol;
    let report_status = report.order_status;
    let report_qty = report.quantity;
    let report_filled_qty = report.filled_qty;
    let report_avg_px = report.avg_px;
    let report_price = report.price;
    let report_trigger_price = report.trigger_price;
    let is_tracked = owner_cid.is_some_and(|cid| state.lookup_identity(&cid).is_some());
    let kraken_order_type = state.venue_order_type(venue_id);
    let existing_shape = state.spot_order_shape(venue_id);
    let mut updated_shape = if is_tracked {
        None
    } else if let Some(existing) = existing_shape.clone() {
        Some((existing, true))
    } else if owner_cid.is_some() {
        Some((
            SpotOrderShape::from_report_terms(&report, kraken_order_type),
            false,
        ))
    } else {
        None
    };
    let merged_report_for_shape = updated_shape
        .as_ref()
        .is_some_and(|(_, is_existing)| *is_existing)
        .then(|| report.clone());

    let mut dedup_trade_ids: Vec<TradeId> =
        Vec::with_capacity(known_trade_ids.len() + order_trade_ids.len());
    for &trade_id in known_trade_ids.iter().chain(order_trade_ids.iter()) {
        if !dedup_trade_ids.contains(&trade_id) {
            dedup_trade_ids.push(trade_id);
        }
    }

    let (unseen_fills_qty, fills_total_qty, fills_avg_px, can_raise_filled_to_report) = if fills
        .is_empty()
    {
        if dedup_trade_ids.is_empty() {
            emitter.try_send_execution_report(ExecutionReport::Order(Box::new(report)))?;
            (
                Decimal::ZERO,
                Decimal::ZERO,
                None,
                report_filled_qty.is_zero(),
            )
        } else {
            let mut emitted_trades = state.emitted_trades.lock();
            emitter.try_send_execution_report(ExecutionReport::Order(Box::new(report)))?;

            for trade_id in dedup_trade_ids {
                if !emitted_trades.contains(&trade_id) {
                    WsDispatchState::remember_trade(&mut emitted_trades, trade_id);
                }
            }

            (Decimal::ZERO, Decimal::ZERO, None, true)
        }
    } else {
        let mut emitted_trades = state.emitted_trades.lock();
        let mut seen = AHashSet::with_capacity(fills.len());
        let mut unseen_qty = Decimal::ZERO;
        let mut fills_qty = Decimal::ZERO;
        let mut fills_cost = Decimal::ZERO;
        let mut new_trade_ids = Vec::with_capacity(fills.len() + dedup_trade_ids.len());

        for fill in &fills {
            if !seen.insert(fill.trade_id) {
                continue;
            }

            let fill_qty = fill.last_qty.as_decimal();
            fills_qty += fill_qty;
            fills_cost += fill_qty * fill.last_px.as_decimal();

            if let Some((shape, false)) = &mut updated_shape {
                shape.retained.record_fill(fill);
            }

            let already_emitted = emitted_trades.contains(&fill.trade_id);

            if !already_emitted {
                new_trade_ids.push(fill.trade_id);
            }

            if !already_emitted && !known_trade_ids.contains(&fill.trade_id) {
                unseen_qty += fill_qty;

                if let Some((shape, true)) = &mut updated_shape {
                    shape.retained.record_fill(fill);
                }
            }
        }

        for trade_id in dedup_trade_ids {
            if !emitted_trades.contains(&trade_id) && !new_trade_ids.contains(&trade_id) {
                new_trade_ids.push(trade_id);
            }
        }

        emitter
            .try_send_execution_report(ExecutionReport::OrderWithFills(Box::new(report), fills))?;

        for trade_id in new_trade_ids {
            if !emitted_trades.contains(&trade_id) {
                WsDispatchState::remember_trade(&mut emitted_trades, trade_id);
            }
        }

        let avg_px = (fills_qty > Decimal::ZERO).then(|| fills_cost / fills_qty);
        (unseen_qty, fills_qty, avg_px, true)
    };

    if let Some((shape, is_existing)) = &mut updated_shape {
        if *is_existing && let Some(snapshot) = &merged_report_for_shape {
            shape.merge_report(snapshot, kraken_order_type);
        }

        if can_raise_filled_to_report {
            let report_filled = report_filled_qty.as_decimal();
            shape.retained.raise_filled(report_filled, report_avg_px);

            if fills_total_qty > report_filled {
                shape.retained.raise_filled(fills_total_qty, fills_avg_px);
            }
        }
    }

    let Some(cid) = owner_cid else {
        if let Some((shape, true)) = updated_shape {
            state.store_spot_order_shape(venue_id, shape);
        }

        return Ok(());
    };

    if !bind_submitted_order(&key, cid, state, &deferred_spot_executions) {
        if let Some((shape, true)) = updated_shape {
            state.store_spot_order_shape(venue_id, shape);
        }

        return Ok(());
    }

    state.cache_order_symbol(venue_id, symbol.as_str());

    if let Some(identity) = state.lookup_identity(&cid) {
        let prior_shape_filled = existing_shape
            .as_ref()
            .map_or(Decimal::ZERO, |shape| shape.retained.filled_qty());
        state.forget_spot_order_shape(venue_id);
        // ExecutionEngine reconciliation accepts Submitted orders on any non-Rejected report
        // (including Kraken REST "pending" -> OrderStatus::Initialized), so mark accepted here.
        state.insert_accepted(cid);

        let prev = state
            .previous_filled_qty(&cid)
            .map_or(Decimal::ZERO, |qty| qty.as_decimal());
        let mut updated_filled =
            (prev.max(prior_shape_filled) + unseen_fills_qty).max(fills_total_qty);

        if can_raise_filled_to_report {
            updated_filled = updated_filled.max(report_filled_qty.as_decimal());
        }

        if updated_filled > prev
            && let Ok(qty) = Quantity::from_decimal_dp(updated_filled, report_filled_qty.precision)
        {
            state.record_filled_qty(cid, qty);
        }

        if !was_already_bound {
            if let Some(shape) = &existing_shape {
                if let Some(stream_qty) = shape.retained.order_qty()
                    && let Ok(qty) = Quantity::from_decimal_dp(stream_qty, report_qty.precision)
                    && qty.is_positive()
                {
                    state.update_identity_quantity(&cid, qty);
                }
            } else if report_status == OrderStatus::Accepted {
                if report_qty.is_positive() {
                    state.update_identity_quantity(&cid, report_qty);
                }

                let (price, trigger_price) =
                    restatable_prices(identity.order_type, report_price, report_trigger_price);

                if price.is_some() || trigger_price.is_some() {
                    state.record_sent_prices(cid, price, trigger_price);
                }
            }
        }
    } else {
        if report_qty.is_positive() && !order_qty_cache.contains_key(&key) {
            order_qty_cache.insert(key.clone(), report_qty.as_decimal());
        }

        if let Some((shape, _)) = updated_shape {
            state.store_spot_order_shape(venue_id, shape);
        }
    }

    replay_deferred_spot_executions(
        &key,
        Some(report_status),
        state,
        &mut deferred_spot_executions,
        emitter,
        instruments,
        truncated_id_map,
        order_qty_cache,
        account_id,
        ts_init,
    );

    Ok(())
}

/// Binds restored pending submissions that startup mass status matched to open venue orders, and
/// replays any deferred executions parked for them while startup was running.
#[expect(clippy::too_many_arguments)]
pub(crate) fn bind_restored_open_orders(
    reports: &[OrderStatusReport],
    fill_reports: &[FillReport],
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    instruments: &Arc<AtomicMap<InstrumentId, InstrumentAny>>,
    truncated_id_map: &Arc<AtomicMap<String, ClientOrderId>>,
    order_qty_cache: &Arc<AtomicMap<String, Decimal>>,
    account_id: AccountId,
    ts_init: UnixNanos,
) {
    let mut deferred_spot_executions = state.deferred_spot_executions.lock();

    for report in reports.iter().filter(|r| !r.order_status.is_closed()) {
        let Some(cid) = report.client_order_id else {
            continue;
        };

        if !state.is_restored(&cid) || !state.is_pending_submission(&cid) {
            continue;
        }

        let venue_id = report.venue_order_id.as_str();
        let key = report.venue_order_id.to_string();
        let open_owner = state.lookup_open_order(venue_id);
        let closed_owner = state.lookup_closed_order(venue_id);
        let other_open_owner = matches!(
            open_owner,
            Some(SpotOrderOwner::Local(existing)) if existing != cid
        );
        let reclaimable_external_close = closed_owner == Some(SpotOrderOwner::External)
            && deferred_spot_executions.contains_key(&key);

        if other_open_owner {
            continue;
        }

        if closed_owner == Some(SpotOrderOwner::External) && !reclaimable_external_close {
            // An ambiguous connect-snapshot order already closed on the stream as External;
            // retire the matched pending local order so it does not leak in pending_submissions.
            state
                .closed_orders
                .lock()
                .insert(key, SpotOrderOwner::Local(cid));
            state.cleanup_terminal(&cid);
            state.forget_order_symbol(venue_id);
            state.forget_spot_order_shape(venue_id);
            state.forget_venue_order_type(venue_id);
            continue;
        }

        if closed_owner.is_some() && !reclaimable_external_close {
            continue;
        }

        let existing_shape = state.spot_order_shape(venue_id);

        if !bind_submitted_order(&key, cid, state, &deferred_spot_executions) {
            continue;
        }

        state.cache_order_symbol(venue_id, report.instrument_id.symbol.as_str());

        let (mass_fills_qty, unseen_mass_fills_qty, unique_fills, unseen_fills) = {
            let mut emitted_trades = state.emitted_trades.lock();
            let mut seen = AHashSet::new();
            let mut mass_qty = Decimal::ZERO;
            let mut unseen_qty = Decimal::ZERO;
            let mut unique = Vec::new();
            let mut unseen = Vec::new();

            for fill in fill_reports
                .iter()
                .filter(|fill| fill.venue_order_id == report.venue_order_id)
            {
                if !seen.insert(fill.trade_id) {
                    continue;
                }

                let qty = fill.last_qty.as_decimal();
                mass_qty += qty;
                unique.push(fill);

                if !emitted_trades.contains(&fill.trade_id) {
                    unseen_qty += qty;
                    unseen.push(fill);
                    WsDispatchState::remember_trade(&mut emitted_trades, fill.trade_id);
                }
            }

            (mass_qty, unseen_qty, unique, unseen)
        };

        if let Some(identity) = state.lookup_identity(&cid) {
            let prior_shape_filled = existing_shape
                .as_ref()
                .map_or(Decimal::ZERO, |shape| shape.retained.filled_qty());
            state.forget_spot_order_shape(venue_id);
            state.insert_accepted(cid);

            let prev = state
                .previous_filled_qty(&cid)
                .map_or(Decimal::ZERO, |qty| qty.as_decimal());
            let updated_filled =
                (prev.max(prior_shape_filled) + unseen_mass_fills_qty).max(mass_fills_qty);

            if updated_filled > prev
                && let Ok(qty) =
                    Quantity::from_decimal_dp(updated_filled, report.filled_qty.precision)
            {
                state.record_filled_qty(cid, qty);
            }

            if let Some(shape) = &existing_shape {
                if let Some(stream_qty) = shape.retained.order_qty()
                    && let Ok(qty) =
                        Quantity::from_decimal_dp(stream_qty, report.quantity.precision)
                    && qty.is_positive()
                {
                    state.update_identity_quantity(&cid, qty);
                }
            } else if report.order_status == OrderStatus::Accepted {
                if report.quantity.is_positive() {
                    state.update_identity_quantity(&cid, report.quantity);
                }

                let (price, trigger_price) =
                    restatable_prices(identity.order_type, report.price, report.trigger_price);

                if price.is_some() || trigger_price.is_some() {
                    state.record_sent_prices(cid, price, trigger_price);
                }
            }
        } else {
            if report.quantity.is_positive() && !order_qty_cache.contains_key(&key) {
                order_qty_cache.insert(key.clone(), report.quantity.as_decimal());
            }

            let kraken_order_type = state.venue_order_type(venue_id);
            let report_filled = report.filled_qty.as_decimal();
            let can_raise_to_report = mass_fills_qty >= report_filled;
            let shape = if let Some(mut existing) = existing_shape {
                for fill in &unseen_fills {
                    existing.retained.record_fill(fill);
                }

                existing.merge_report(report, kraken_order_type);
                if can_raise_to_report {
                    existing.retained.raise_filled(report_filled, report.avg_px);
                } else if !unique_fills.is_empty() {
                    existing.retained.raise_filled(mass_fills_qty, None);
                }
                existing
            } else if unique_fills.is_empty() {
                SpotOrderShape::from_report_terms(report, kraken_order_type)
            } else {
                let mut seeded = SpotOrderShape::from_report_terms(report, kraken_order_type);

                for fill in &unique_fills {
                    seeded.retained.record_fill(fill);
                }

                if can_raise_to_report {
                    seeded.retained.raise_filled(report_filled, report.avg_px);
                }
                seeded
            };
            state.store_spot_order_shape(venue_id, shape);
        }

        replay_deferred_spot_executions(
            &key,
            Some(report.order_status),
            state,
            &mut deferred_spot_executions,
            emitter,
            instruments,
            truncated_id_map,
            order_qty_cache,
            account_id,
            ts_init,
        );
    }
}

fn bind_submitted_order(
    key: &String,
    client_order_id: ClientOrderId,
    state: &WsDispatchState,
    deferred_spot_executions: &DeferredSpotExecutions,
) -> bool {
    let venue_id = key.as_str();

    // A definitive acknowledgment can identify a close that initially had no local order
    if deferred_spot_executions.contains_key(key) && state.is_pending_submission(&client_order_id) {
        state.forget_external_close(venue_id);
    }

    state.bind_pending_submission(venue_id, client_order_id)
        || state.lookup_order_client_id(venue_id) == Some(client_order_id)
}

#[expect(clippy::too_many_arguments)]
fn replay_deferred_spot_executions(
    key: &String,
    rest_binding_status: Option<OrderStatus>,
    state: &WsDispatchState,
    deferred_spot_executions: &mut DeferredSpotExecutions,
    emitter: &ExecutionEventEmitter,
    instruments: &Arc<AtomicMap<InstrumentId, InstrumentAny>>,
    truncated_id_map: &Arc<AtomicMap<String, ClientOrderId>>,
    order_qty_cache: &Arc<AtomicMap<String, Decimal>>,
    account_id: AccountId,
    ts_init: UnixNanos,
) {
    let Some(deferred) = deferred_spot_executions.remove(key) else {
        return;
    };

    let frames = match deferred {
        DeferredSpotExecution::Close(exec) => VecDeque::from([*exec]),
        DeferredSpotExecution::Ambiguous(frames) => frames,
    };

    for exec in frames {
        // Deferred placement frames (`pending_new`, and non-triggered `new` once REST already
        // confirmed `Accepted`) must not restate pre-amend terms on top of the REST report.
        if let Some(binding_status) = rest_binding_status
            && exec.exec_id.is_none()
            && (exec.exec_type == KrakenExecType::PendingNew
                || (binding_status == OrderStatus::Accepted
                    && exec.exec_type == KrakenExecType::New
                    && exec.order_status != Some(KrakenWsOrderStatus::Triggered)))
        {
            continue;
        }

        execution_locked(
            &exec,
            state,
            deferred_spot_executions,
            emitter,
            instruments,
            truncated_id_map,
            order_qty_cache,
            account_id,
            ts_init,
        );
    }
}

/// Remembers external orders in the startup snapshot and returns whether to dispatch the frame.
pub(crate) fn observe_connect_snapshot_order(
    exec: &KrakenWsExecutionData,
    state: &WsDispatchState,
    truncated_id_map: &Arc<AtomicMap<String, ClientOrderId>>,
    instruments: &AtomicMap<InstrumentId, InstrumentAny>,
    account_id: AccountId,
    ts_init: UnixNanos,
) -> bool {
    let _deferred = state.deferred_spot_executions.lock();
    let order = frame_order(exec, state, truncated_id_map);
    match order {
        FrameOrder::Bound(Some(cid)) | FrameOrder::Pending(cid) => {
            state.order_identities.contains_key(&cid)
        }
        FrameOrder::Ambiguous | FrameOrder::External => {
            if parse_venue_order_id(&exec.order_id, "spot connect snapshot").is_ok() {
                state.cache_external_order(&exec.order_id);
                if matches!(order, FrameOrder::Ambiguous)
                    && let Some(symbol) = exec.symbol.as_deref()
                    && let Some(instrument) =
                        lookup_instrument_in_snapshot(&instruments.load(), symbol)
                    && let Some(shape) =
                        seed_order_shape(exec, instrument, account_id, None, ts_init)
                {
                    state.cache_order_symbol(&exec.order_id, symbol);
                    state.store_spot_order_shape(&exec.order_id, shape);
                }
            }

            false
        }
        _ => false,
    }
}

/// The order of this client a Spot frame belongs to.
#[derive(Clone, Copy, Debug)]
enum FrameOrder {
    /// An order already identified by its venue order ID.
    Bound(Option<ClientOrderId>),
    /// The pending submission its `cl_ord_id` names.
    Pending(ClientOrderId),
    /// An order that has closed, whose frame arrives late.
    Closed,
    /// An unseen order whose client order ID does not name a pending submission.
    External,
    /// The echo matches more than one pending submission.
    Ambiguous,
    /// An unseen order without a usable client order ID.
    Unlinked,
}

/// Returns the order a frame belongs to. Kraken requires a `cl_ord_id` to be unique only among
/// open orders, so a frame's `cl_ord_id` names an order of this client only while that order's
/// venue order ID is unknown, and the venue order ID decides once it is bound.
fn frame_order(
    exec: &KrakenWsExecutionData,
    state: &WsDispatchState,
    truncated_id_map: &Arc<AtomicMap<String, ClientOrderId>>,
) -> FrameOrder {
    if let Some(owner) = state.lookup_open_order(&exec.order_id) {
        return FrameOrder::Bound(owner.client_order_id());
    }

    if state.lookup_closed_order(&exec.order_id).is_some() {
        return FrameOrder::Closed;
    }

    let Some(echo) = exec.cl_ord_id.as_deref() else {
        return FrameOrder::Unlinked;
    };

    let mut pending = state.pending_submissions_for_echo(echo);
    match (pending.next(), pending.next()) {
        (_, Some(_)) => FrameOrder::Ambiguous,
        (Some(cid), None) => FrameOrder::Pending(cid),
        _ => match resolve_client_order_id(echo, truncated_id_map) {
            Some(cid) if state.is_pending_submission(&cid) => FrameOrder::Pending(cid),
            Some(_) => FrameOrder::External,
            None => FrameOrder::Unlinked,
        },
    }
}

#[expect(clippy::too_many_arguments)]
fn execution_inner(
    exec: &KrakenWsExecutionData,
    order: FrameOrder,
    state: &WsDispatchState,
    deferred_spot_executions: &mut DeferredSpotExecutions,
    emitter: &ExecutionEventEmitter,
    instruments: &Arc<AtomicMap<InstrumentId, InstrumentAny>>,
    order_qty_cache: &Arc<AtomicMap<String, Decimal>>,
    account_id: AccountId,
    ts_init: UnixNanos,
) -> bool {
    if exec.exec_id.is_none() && matches!(order, FrameOrder::Closed) {
        return true;
    }

    if matches!(
        order,
        FrameOrder::Pending(_) | FrameOrder::External | FrameOrder::Unlinked
    ) && let Err(e) = parse_venue_order_id(&exec.order_id, "spot execution")
    {
        log::warn!("{e}");
        return false;
    }

    if matches!(order, FrameOrder::External) {
        state.cache_external_order(&exec.order_id);
    }

    let identity = match order {
        FrameOrder::Bound(Some(cid)) | FrameOrder::Pending(cid) => state.lookup_identity(&cid),
        _ => None,
    };

    // An echoed ID alone cannot establish the instrument of an unbound venue order.
    let bound_identity = identity
        .as_ref()
        .filter(|_| matches!(order, FrameOrder::Bound(_)));

    let Some(symbol) = execution_symbol(exec, bound_identity, state) else {
        if is_terminal_exec_type(exec.exec_type) {
            deferred_spot_executions.insert(
                exec.order_id.clone(),
                DeferredSpotExecution::Close(Box::new(exec.clone())),
            );
        }

        return false;
    };

    let instruments = instruments.load();

    let Some(instrument) = lookup_instrument_in_snapshot(&instruments, &symbol) else {
        log::warn!("No instrument for symbol: {symbol}");
        return false;
    };

    let resolved_id = match order {
        FrameOrder::Pending(cid) => state
            .bind_pending_submission(&exec.order_id, cid)
            .then_some(cid),
        FrameOrder::Bound(cid) => cid,
        FrameOrder::Closed => {
            dispatch_fill(
                exec, None, None, instrument, state, emitter, account_id, ts_init,
            );
            return false;
        }
        _ => None,
    };

    let routed = dispatch_open_order(
        exec,
        resolved_id,
        identity.as_ref().filter(|_| resolved_id.is_some()),
        instrument,
        state,
        emitter,
        order_qty_cache,
        account_id,
        ts_init,
    );

    if matches!(order, FrameOrder::Unlinked) && routed && is_terminal_exec_type(exec.exec_type) {
        state.cache_external_order(&exec.order_id);
    }

    routed
}

fn execution_symbol<'a>(
    exec: &'a KrakenWsExecutionData,
    identity: Option<&OrderIdentity>,
    state: &WsDispatchState,
) -> Option<Cow<'a, str>> {
    if let Some(symbol) = exec.symbol.as_deref() {
        state.cache_order_symbol(&exec.order_id, symbol);
        return Some(Cow::Borrowed(symbol));
    }

    state
        .lookup_order_symbol(&exec.order_id)
        .or_else(|| identity.map(|identity| identity.instrument_id.symbol.to_string()))
        .map(Cow::Owned)
}

#[expect(clippy::too_many_arguments)]
fn dispatch_open_order(
    exec: &KrakenWsExecutionData,
    client_order_id: Option<ClientOrderId>,
    identity: Option<&OrderIdentity>,
    instrument: &InstrumentAny,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    order_qty_cache: &Arc<AtomicMap<String, Decimal>>,
    account_id: AccountId,
    ts_init: UnixNanos,
) -> bool {
    let cached_qty = if let Some(identity) = identity {
        Some(identity.quantity.as_decimal())
    } else {
        let cached_qty = order_qty_cache.load().get(&exec.order_id).copied();
        if let Some(qty) = exec.order_qty {
            order_qty_cache.insert(exec.order_id.clone(), qty);
        }

        if let Some(routed) = shaped_execution(
            exec,
            client_order_id,
            instrument,
            cached_qty,
            state,
            emitter,
            order_qty_cache,
            account_id,
            ts_init,
        ) {
            return routed;
        }

        cached_qty
    };

    let status_frame =
        tracked_trigger_frame(exec, client_order_id.filter(|_| identity.is_some()), state);
    let tracked = client_order_id.zip(identity);

    let routed = match parse_ws_retained_order_status_report(
        &status_frame,
        None,
        identity.map(|identity| identity.order_type),
        instrument,
        account_id,
        cached_qty,
        ts_init,
    ) {
        Ok(mut report) => {
            report.client_order_id = client_order_id;
            route_status(report, exec, tracked, state, emitter, account_id, ts_init)
        }
        Err(e) => {
            log::error!("Failed to parse order status report: {e}");
            false
        }
    };

    if exec.exec_id.is_some() {
        dispatch_fill(
            exec,
            client_order_id,
            identity,
            instrument,
            state,
            emitter,
            account_id,
            ts_init,
        );
    }

    routed
}

fn route_status(
    report: OrderStatusReport,
    exec: &KrakenWsExecutionData,
    tracked: Option<(ClientOrderId, &OrderIdentity)>,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    account_id: AccountId,
    ts_init: UnixNanos,
) -> bool {
    if let Some((client_order_id, identity)) = tracked {
        return status_tracked(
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
    }

    match emitter.try_send_execution_report(ExecutionReport::Order(Box::new(report))) {
        Ok(()) => true,
        Err(e) => {
            log::warn!("{e}");
            false
        }
    }
}

#[expect(clippy::too_many_arguments)]
fn dispatch_fill(
    exec: &KrakenWsExecutionData,
    client_order_id: Option<ClientOrderId>,
    identity: Option<&OrderIdentity>,
    instrument: &InstrumentAny,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    account_id: AccountId,
    ts_init: UnixNanos,
) {
    let mut report = match parse_ws_fill_report(exec, instrument, account_id, ts_init) {
        Ok(report) => report,
        Err(e) => {
            log::error!("Failed to parse fill report: {e}");
            return;
        }
    };

    report.client_order_id = client_order_id;

    if let Some((client_order_id, identity)) = client_order_id.zip(identity) {
        route_tracked_fill(
            report,
            exec.cum_qty,
            exec.order_status == Some(KrakenWsOrderStatus::Filled),
            client_order_id,
            identity,
            instrument,
            state,
            emitter,
            account_id,
            ts_init,
        );
        return;
    }

    let trade_id = report.trade_id;
    let route = || emitter.try_send_execution_report(ExecutionReport::Fill(Box::new(report)));
    match state.route_trade(trade_id, route) {
        Ok(true) => {}
        Ok(false) => log::debug!("Skipping duplicate spot fill: trade_id={trade_id}"),
        Err(e) => log::warn!("{e}"),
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RouteShapedResult {
    Routed,
    Duplicate,
    Failed,
}

/// Reports a shaped frame and returns whether it delivered a terminal status.
#[expect(clippy::too_many_arguments)]
fn shaped_execution(
    exec: &KrakenWsExecutionData,
    resolved_id: Option<ClientOrderId>,
    instrument: &InstrumentAny,
    cached_qty: Option<Decimal>,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    order_qty_cache: &Arc<AtomicMap<String, Decimal>>,
    account_id: AccountId,
    ts_init: UnixNanos,
) -> Option<bool> {
    let mut shape = state
        .spot_order_shape(&exec.order_id)
        .or_else(|| seed_order_shape(exec, instrument, account_id, cached_qty, ts_init))?;
    let existing_filled = shape.retained.filled_qty();
    let fill = if exec.exec_type == KrakenExecType::Trade {
        match parse_ws_fill_report(exec, instrument, account_id, ts_init) {
            Ok(mut fill) => {
                fill.client_order_id = resolved_id;
                shape.retained.record_fill(&fill);
                Some(fill)
            }
            Err(e) => {
                log::error!("Failed to parse fill report: {e}");
                return Some(false);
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
            report.client_order_id = resolved_id;
            report.order_status = untracked_order_status(&report, &shape);
            shape.triggered |= report.order_status == OrderStatus::Triggered;
            report
        }
        Err(e) => {
            log::error!("Failed to parse order status report: {e}");
            return Some(false);
        }
    };

    let status_qty = status.quantity.as_decimal();
    let closed = status.order_status.is_closed();
    let result = route_shaped_report(exec, status, fill, shape, state, emitter);
    let routed = result == RouteShapedResult::Routed;

    // A replay can carry fills the stream missed. Discard an incomplete shape after the first
    // terminal frame so the replay can report the venue's cumulative quantity.
    if routed && !closed && is_terminal_exec_type(exec.exec_type) {
        state.forget_spot_order_shape(&exec.order_id);
    }

    // A duplicate completing `Trade` frame (`order_status = Filled`) can arrive with no trailing
    // `Filled` frame after REST already recorded its trade ID; retire dispatch when already full.
    if exec.exec_type == KrakenExecType::Trade
        && result == RouteShapedResult::Duplicate
        && exec.order_status == Some(KrakenWsOrderStatus::Filled)
        && status_qty > Decimal::ZERO
        && existing_filled >= status_qty
        && (state.lookup_open_order(&exec.order_id).is_some() || !state.has_pending_submissions())
    {
        if state.lookup_open_order(&exec.order_id).is_none() {
            state.cache_external_order(&exec.order_id);
        }

        state.forget_order_symbol(&exec.order_id);
        state.record_closed_order(&exec.order_id);
        state.forget_spot_order_shape(&exec.order_id);
        state.forget_venue_order_type(&exec.order_id);
        if order_qty_cache.contains_key(&exec.order_id) {
            order_qty_cache.remove(&exec.order_id);
        }
    }

    Some(routed && closed)
}

fn route_shaped_report(
    exec: &KrakenWsExecutionData,
    status: OrderStatusReport,
    fill: Option<FillReport>,
    shape: SpotOrderShape,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
) -> RouteShapedResult {
    let trade_id = fill.as_ref().map(|fill| fill.trade_id);
    // Apply order terms before fills even when REST has already booked fills this stream missed
    let report = ExecutionReport::OrderWithFills(Box::new(status), fill.into_iter().collect());
    let route = || emitter.try_send_execution_report(report);
    let result = match trade_id {
        Some(trade_id) => state.route_trade(trade_id, route),
        None => route().map(|()| true),
    };

    match result {
        Ok(true) => {
            state.store_spot_order_shape(&exec.order_id, shape);
            RouteShapedResult::Routed
        }
        Ok(false) => {
            log::debug!("Skipping duplicate external spot fill: {trade_id:?}");
            RouteShapedResult::Duplicate
        }
        Err(e) => {
            log::warn!("{e}");
            RouteShapedResult::Failed
        }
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
) -> bool {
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
            return false;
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
            None,
        );

        emitter.send_order_event(OrderEventAny::Updated(updated));
        return false;
    }

    match report.order_status {
        OrderStatus::Accepted => {
            if !state.insert_accepted(client_order_id) {
                // Already accepted; this is a redundant New / Restated / Status
                // exec. The strategy already saw OrderAccepted; nothing to emit.
                return false;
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
                None,
            );

            emitter.send_order_event(OrderEventAny::Accepted(accepted));
        }
        OrderStatus::Triggered => {
            // A reconnect's open-orders snapshot restates a triggered order
            if state.is_triggered(&client_order_id) {
                return false;
            }

            // As with an amendment, during the startup read the trigger goes as a report
            if state.in_startup_read() && state.emitted_accepted.contains(&client_order_id) {
                restate_tracked_as_report(report, client_order_id, identity, state, emitter);
                return false;
            }

            if !state.insert_triggered(client_order_id) {
                return false;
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
                None,
            );

            emitter.send_order_event(OrderEventAny::Triggered(triggered));
        }
        OrderStatus::PartiallyFilled => {
            // The fill itself is emitted from the trade-side of dispatch via
            // fill_tracked; nothing to do here.
        }

        OrderStatus::Filled if !has_fill => {
            if !report_fill_gap(report, client_order_id, identity, state, emitter) {
                return false;
            }

            state.insert_filled(client_order_id);
            state.cleanup_terminal(&client_order_id);
            return true;
        }
        OrderStatus::Canceled | OrderStatus::Expired => {
            return close_tracked(
                report,
                client_order_id,
                identity,
                state,
                emitter,
                account_id,
                ts_init,
            );
        }
        _ => {}
    }

    false
}

fn close_tracked(
    report: &OrderStatusReport,
    client_order_id: ClientOrderId,
    identity: &OrderIdentity,
    state: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    account_id: AccountId,
    ts_init: UnixNanos,
) -> bool {
    if report_close_fill_gap(report, client_order_id, state, emitter) {
        state.cleanup_terminal(&client_order_id);
        return true;
    }

    let venue_order_id = report.venue_order_id;
    let ts_event = report.ts_last;
    let trader_id = emitter.trader_id();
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

    let event = if report.order_status == OrderStatus::Canceled {
        OrderEventAny::Canceled(OrderCanceled::new(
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
            None,
        ))
    } else {
        OrderEventAny::Expired(OrderExpired::new(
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
            None,
        ))
    };

    match emitter.try_send_order_event(event) {
        Ok(()) => {
            state.cleanup_terminal(&client_order_id);
            true
        }
        Err(e) => {
            log::warn!("{e}");
            false
        }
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
        None,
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
) -> bool {
    let cumulative = report.filled_qty;
    let counted = state
        .previous_filled_qty(&client_order_id)
        .unwrap_or_else(|| Quantity::zero(cumulative.precision));

    if !cumulative.is_positive() || (counted >= cumulative && identity.quantity == cumulative) {
        return true;
    }

    let mut closed = report.clone();
    closed.quantity = cumulative;

    if let Err(e) = emitter.try_send_execution_report(ExecutionReport::Order(Box::new(closed))) {
        log::warn!("Failed to report the fill gap of Kraken Spot order {client_order_id}: {e}");
        return false;
    }

    true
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
    is_filled_status: bool,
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
                is_filled_status,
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
                is_filled_status,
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
                is_filled_status,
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
    is_filled_status: bool,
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
    let venue_order_id = report.venue_order_id;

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
            count_tracked_fill(
                last_qty,
                venue_order_id,
                client_order_id,
                identity,
                instrument,
                state,
            );
            true
        }
        Ok(false) => {
            log::debug!("Skipping duplicate spot fill for {client_order_id}: trade_id={trade_id}");

            if is_filled_status {
                retire_completed_tracked_fill(venue_order_id, client_order_id, identity, state);
            }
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
    is_filled_status: bool,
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

        if is_filled_status {
            retire_completed_tracked_fill(report.venue_order_id, client_order_id, identity, state);
        }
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
        report.venue_order_id,
        client_order_id,
        identity,
        instrument,
        state,
    );
}

fn retire_completed_tracked_fill(
    venue_order_id: VenueOrderId,
    client_order_id: ClientOrderId,
    identity: &OrderIdentity,
    state: &WsDispatchState,
) {
    if state
        .previous_filled_qty(&client_order_id)
        .is_some_and(|qty| qty >= identity.quantity)
    {
        state.insert_filled(client_order_id);
        state.cleanup_terminal(&client_order_id);
        state.record_closed_order(venue_order_id.as_str());
        state.forget_order_symbol(venue_order_id.as_str());
        state.forget_venue_order_type(venue_order_id.as_str());
    }
}

/// Adds a tracked fill to the order's cumulative filled quantity, and removes the order from
/// dispatch once it is complete.
fn count_tracked_fill(
    last_qty: Quantity,
    venue_order_id: VenueOrderId,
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

    // A `trade` frame can complete an order ahead of its `filled` frame
    if cumulative >= identity.quantity {
        state.insert_filled(client_order_id);
        state.cleanup_terminal(&client_order_id);
        state.record_closed_order(venue_order_id.as_str());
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
        enums::{AccountType, LiquiditySide, TriggerType},
        identifiers::{InstrumentId, StrategyId, Symbol, TradeId, TraderId, VenueOrderId},
        instruments::CurrencyPair,
        orders::{Order, OrderTestBuilder, stubs::TestOrderEventStubs},
        types::{Currency, Money, Price},
    };
    use rstest::rstest;
    use rust_decimal_macros::dec;
    use serde_json::json;

    use super::{
        super::{DEDUP_CAPACITY, SpotOrderOwner},
        *,
    };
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
        state.bind_pending_submission(VENUE_ORDER_ID, cid);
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
        assert!(state.deferred_spot_executions.lock().is_empty());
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
        assert!(state.deferred_spot_executions.lock().is_empty());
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

    /// A venue order whose frames echo the `cl_ord_id` of another order of this client.
    const REUSING_VENUE_ORDER_ID: &str = "ONEWVO-BBBBB-BBBBBB";

    #[rstest]
    fn test_external_order_keeps_its_venue_routing_through_close() {
        let (emitter, mut rx) = emitter(true);
        let cid = ClientOrderId::new("O-LOCAL");
        let state = WsDispatchState::new();

        dispatch(
            &echoed_frame(VENUE_ORDER_ID, cid.as_str(), "pending_new"),
            &state,
            &emitter,
        );
        drain(&mut rx);
        register_submitted(&state, cid);

        let trade = KrakenWsExecutionData {
            cl_ord_id: Some(cid.to_string()),
            ..trade_execution()
        };

        dispatch(&trade, &state, &emitter);
        let events = drain(&mut rx);

        let [ExecutionEvent::Report(ExecutionReport::OrderWithFills(report, fills))] =
            events.as_slice()
        else {
            panic!("expected external order and fill, was {events:?}");
        };

        assert_eq!(
            (report.client_order_id, report.venue_order_id),
            (None, VenueOrderId::new(VENUE_ORDER_ID))
        );

        let [fill] = fills.as_slice() else {
            panic!("expected a single fill, was {fills:?}");
        };

        assert_eq!(
            (fill.client_order_id, fill.trade_id),
            (None, TradeId::new(trade.exec_id.unwrap()))
        );
        assert!(state.is_pending_submission(&cid));

        let close = sparse_frame(VENUE_ORDER_ID, "canceled", 0.0);
        dispatch(&close, &state, &emitter);
        let events = drain(&mut rx);

        let [ExecutionEvent::Report(ExecutionReport::OrderWithFills(report, fills))] =
            events.as_slice()
        else {
            panic!("expected an external cancellation, was {events:?}");
        };

        assert_eq!(
            (report.client_order_id, report.order_status),
            (None, OrderStatus::Canceled)
        );
        assert!(fills.is_empty());

        let replay = KrakenWsExecutionData {
            cl_ord_id: Some(cid.to_string()),
            ..close
        };

        dispatch(&replay, &state, &emitter);
        assert!(drain(&mut rx).is_empty());
        assert_eq!(
            state.lookup_closed_order(VENUE_ORDER_ID),
            Some(SpotOrderOwner::External)
        );
        assert!(state.spot_order_shape(VENUE_ORDER_ID).is_none());
        assert!(state.is_pending_submission(&cid));
    }

    #[rstest]
    fn test_echo_binds_after_an_unlinked_execution() {
        let (emitter, mut rx) = emitter(true);
        let cid = ClientOrderId::new("O-LOCAL");
        let state = submitted_state(cid);

        let status = KrakenWsExecutionData {
            exec_type: KrakenExecType::Status,
            symbol: Some("BTC/USDT".to_string()),
            ..sparse_frame(VENUE_ORDER_ID, "new", 0.0)
        };

        dispatch(&status, &state, &emitter);
        drain(&mut rx);
        dispatch(
            &echoed_frame(VENUE_ORDER_ID, cid.as_str(), "new"),
            &state,
            &emitter,
        );

        let events = drain(&mut rx);

        let [ExecutionEvent::Order(OrderEventAny::Accepted(accepted))] = events.as_slice() else {
            panic!("expected acceptance for the pending order, was {events:?}");
        };

        assert_eq!(
            (accepted.client_order_id, accepted.venue_order_id),
            (cid, VenueOrderId::new(VENUE_ORDER_ID))
        );
    }

    #[rstest]
    fn test_rest_reply_binds_after_an_invalid_execution_venue_id() {
        let (emitter, mut rx) = emitter(true);
        let cid = ClientOrderId::new("O-LOCAL");
        let state = submitted_state(cid);

        dispatch(&echoed_frame("", cid.as_str(), "new"), &state, &emitter);
        assert!(drain(&mut rx).is_empty());
        reply(VENUE_ORDER_ID, cid, &state, &emitter);
        dispatch(
            &sparse_frame(VENUE_ORDER_ID, "canceled", 0.0),
            &state,
            &emitter,
        );

        let events = drain(&mut rx);

        let [
            ExecutionEvent::Order(OrderEventAny::Accepted(accepted)),
            ExecutionEvent::Order(OrderEventAny::Canceled(canceled)),
        ] = events.as_slice()
        else {
            panic!("expected acceptance and cancellation, was {events:?}");
        };

        let venue_id = VenueOrderId::new(VENUE_ORDER_ID);
        assert_eq!(
            (accepted.client_order_id, accepted.venue_order_id),
            (cid, venue_id)
        );
        assert_eq!(
            (canceled.client_order_id, canceled.venue_order_id),
            (cid, Some(venue_id))
        );
    }

    #[rstest]
    fn test_full_cancel_recovers_a_restored_quote_order_after_a_sparse_cancel() {
        let (emitter, mut rx) = emitter(true);
        let cid = ClientOrderId::new("O-QUOTE");
        let state = WsDispatchState::new();
        state.cache_order_client_id(VENUE_ORDER_ID, cid);

        let sparse = sparse_frame(VENUE_ORDER_ID, "canceled", 0.0);
        dispatch(&sparse, &state, &emitter);
        assert!(drain(&mut rx).is_empty());
        assert_eq!(state.lookup_closed_order(VENUE_ORDER_ID), None);

        let full = KrakenWsExecutionData {
            symbol: Some("BTC/USDT".to_string()),
            ..sparse
        };

        dispatch(&full, &state, &emitter);
        let events = drain(&mut rx);

        let [ExecutionEvent::Report(ExecutionReport::Order(report))] = events.as_slice() else {
            panic!("expected a cancellation report, was {events:?}");
        };

        assert_eq!(
            (
                report.client_order_id,
                report.venue_order_id,
                report.order_status
            ),
            (
                Some(cid),
                VenueOrderId::new(VENUE_ORDER_ID),
                OrderStatus::Canceled
            ),
        );
        assert_eq!(
            state.lookup_closed_order(VENUE_ORDER_ID),
            Some(SpotOrderOwner::Local(cid))
        );
        assert!(state.deferred_spot_executions.lock().is_empty());
    }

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

    /// Closes the links of `DEDUP_CAPACITY` other venue orders, which evicts every earlier close
    /// from the record of closed orders.
    fn close_other_orders(state: &WsDispatchState) {
        for i in 0..DEDUP_CAPACITY {
            let order_id = format!("V-{i}");
            state.cache_order_client_id(&order_id, ClientOrderId::new(format!("O-{i}")));
            state.record_closed_order(&order_id);
        }
    }

    /// Why the client order ID a new venue order echoes names no pending submission.
    #[derive(Clone, Copy, Debug)]
    enum EchoedId {
        /// The order under the ID closed.
        Closed(FirstClose),
        /// The order under the ID closed, and later closes evicted its record.
        ClosedPastCapacity,
        /// The submission under the ID was rejected before its venue order ID was known.
        Rejected,
        /// The order under the ID is open at another venue order ID.
        Open,
        /// The order under the ID was restored at connect with another venue order ID.
        Restored,
        /// No order of this client used the ID.
        Unknown,
    }

    /// Kraken requires a `cl_ord_id` to be unique only among open orders, so another tool can place
    /// an order under the ID of an order of this client that closed or was rejected. Such an order
    /// reports under its own venue order ID alone, with the fill it takes, and leaves the order of
    /// this client alone.
    #[rstest]
    fn test_frame_naming_no_pending_submission_reports_under_its_venue_order_id(
        #[values(
            EchoedId::Closed(FirstClose::TradeThenFilled),
            EchoedId::Closed(FirstClose::Trade),
            EchoedId::Closed(FirstClose::Filled),
            EchoedId::Closed(FirstClose::Canceled),
            EchoedId::Closed(FirstClose::Expired),
            EchoedId::ClosedPastCapacity,
            EchoedId::Rejected,
            EchoedId::Open,
            EchoedId::Restored,
            EchoedId::Unknown
        )]
        echoed: EchoedId,
        #[values("O-RESTORED", "O-SHORT")] cl_ord_id: &str,
        #[values(false, true)] trade_echoes: bool,
    ) {
        let (emitter, mut rx) = emitter(true);

        let (state, cid) = match echoed {
            EchoedId::Closed(_) | EchoedId::ClosedPastCapacity | EchoedId::Open => {
                tracked_state(OrderType::Limit, None)
            }
            EchoedId::Rejected => {
                let cid = ClientOrderId::new("O-RESTORED");
                (submitted_state(cid), cid)
            }
            EchoedId::Restored => restored_state(),
            EchoedId::Unknown => (WsDispatchState::new(), ClientOrderId::new("O-RESTORED")),
        };

        let shortened = Arc::new(AtomicMap::new());
        shortened.insert("O-SHORT".to_string(), cid);

        let dispatch = |exec: &KrakenWsExecutionData| {
            execution(
                exec,
                &state,
                &emitter,
                &instruments(),
                &shortened,
                &Arc::new(AtomicMap::new()),
                AccountId::from("KRAKEN-001"),
                UnixNanos::default(),
            );
        };

        match echoed {
            EchoedId::Closed(close) => close.frames().iter().for_each(dispatch),
            EchoedId::ClosedPastCapacity => {
                FirstClose::Canceled.frames().iter().for_each(dispatch);
                close_other_orders(&state);
            }
            // As the REST reply's rejection does
            EchoedId::Rejected => state.cleanup_terminal(&cid),
            EchoedId::Open | EchoedId::Restored | EchoedId::Unknown => {}
        }

        drain(&mut rx);

        let trade = KrakenWsExecutionData {
            cl_ord_id: trade_echoes.then(|| cl_ord_id.to_string()),
            ..reusing_trade(dec!(0.4))
        };

        dispatch(&echoed_frame(
            REUSING_VENUE_ORDER_ID,
            cl_ord_id,
            "pending_new",
        ));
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
        assert_eq!(state.lookup_order_client_id(REUSING_VENUE_ORDER_ID), None);
        assert_eq!(
            state.lookup_identity(&cid).is_some(),
            matches!(echoed, EchoedId::Open | EchoedId::Restored)
        );
        assert_eq!(
            state.previous_filled_qty(&cid).unwrap_or_default(),
            Quantity::default()
        );
    }

    /// How a newer order shares the `cl_ord_id` of a closed order.
    #[derive(Clone, Copy, Debug)]
    enum SharedId {
        /// It has the same client order ID.
        Same,
        /// Its client order ID shortens to the same `cl_ord_id`.
        Shortened,
    }

    /// A late frame of a closed order, such as a replayed cancel, dispatches nothing and leaves the
    /// newer order under its `cl_ord_id` to its own frames, whether the newer order's venue order ID
    /// is known yet or not.
    #[rstest]
    fn test_late_frame_of_a_closed_order_leaves_a_newer_order_under_its_id(
        #[values(
            FirstClose::TradeThenFilled,
            FirstClose::Trade,
            FirstClose::Filled,
            FirstClose::Canceled,
            FirstClose::Expired
        )]
        close: FirstClose,
        #[values(SharedId::Same, SharedId::Shortened)] shared: SharedId,
        #[values(false, true)] late_echoes: bool,
        #[values(false, true)] newer_known_first: bool,
    ) {
        let (emitter, mut rx) = emitter(true);
        let (state, closed) = tracked_state(OrderType::Limit, None);
        let shortened = Arc::new(AtomicMap::new());
        shortened.insert("O-SHORT".to_string(), closed);

        let dispatch = |exec: &KrakenWsExecutionData| {
            execution(
                exec,
                &state,
                &emitter,
                &instruments(),
                &shortened,
                &Arc::new(AtomicMap::new()),
                AccountId::from("KRAKEN-001"),
                UnixNanos::default(),
            );
        };

        close.frames().iter().for_each(dispatch);

        let (newer, cl_ord_id) = match shared {
            SharedId::Same => (closed, closed.as_str()),
            SharedId::Shortened => (ClientOrderId::new("O-NEWER"), "O-SHORT"),
        };

        register_submitted(&state, newer);
        // As the client maps the shortened ID at submission
        shortened.insert("O-SHORT".to_string(), newer);
        drain(&mut rx);

        let replayed_cancel = KrakenWsExecutionData {
            cl_ord_id: late_echoes.then(|| cl_ord_id.to_string()),
            ..sparse_frame(VENUE_ORDER_ID, "canceled", 0.0)
        };

        let new = echoed_frame(REUSING_VENUE_ORDER_ID, cl_ord_id, "new");
        let frames = if newer_known_first {
            [new, replayed_cancel]
        } else {
            [replayed_cancel, new]
        };

        frames.iter().for_each(dispatch);
        dispatch(&reusing_trade(dec!(0.4)));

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
                (newer, Some(VenueOrderId::new(REUSING_VENUE_ORDER_ID))),
            );
        }

        assert!(state.lookup_identity(&newer).is_some());
        assert_eq!(state.lookup_order_client_id(VENUE_ORDER_ID), None);
        assert!(state.deferred_spot_executions.lock().is_empty());
    }

    /// A bound order's frame stays with it although its shortened `cl_ord_id` names a pending
    /// submission, as it does until Kraken rejects a submission under the ID of an open order.
    #[rstest]
    fn test_bound_orders_frame_stays_with_it_when_its_id_names_a_pending_submission() {
        let (emitter, mut rx) = emitter(true);
        let (state, bound) = tracked_state(OrderType::Limit, None);
        let pending = ClientOrderId::new("O-PENDING");
        register_submitted(&state, pending);
        let shortened = Arc::new(AtomicMap::new());
        shortened.insert("O-SHORT".to_string(), pending);

        execution(
            &KrakenWsExecutionData {
                cl_ord_id: Some("O-SHORT".to_string()),
                ..trade_execution()
            },
            &state,
            &emitter,
            &instruments(),
            &shortened,
            &Arc::new(AtomicMap::new()),
            AccountId::from("KRAKEN-001"),
            UnixNanos::default(),
        );

        let events = drain(&mut rx);

        let [ExecutionEvent::Order(OrderEventAny::Filled(fill))] = events.as_slice() else {
            panic!("expected the bound order's fill, was {events:?}");
        };

        assert_eq!(
            (fill.client_order_id, fill.venue_order_id),
            (bound, VenueOrderId::new(VENUE_ORDER_ID)),
        );
        assert!(state.is_pending_submission(&pending));
        assert_eq!(state.lookup_order_client_id(VENUE_ORDER_ID), Some(bound));
    }

    /// A REST reply arriving after the stream closed its order leaves the order closed, so the
    /// order's late frames dispatch nothing.
    #[rstest]
    fn test_rest_reply_after_the_stream_closed_its_order_leaves_it_closed(
        #[values(FirstClose::TradeThenFilled, FirstClose::Trade, FirstClose::Canceled)]
        close: FirstClose,
    ) {
        let (emitter, mut rx) = emitter(true);
        let cid = ClientOrderId::new("O-SUBMITTED");
        let state = submitted_state(cid);
        dispatch(
            &echoed_frame(VENUE_ORDER_ID, cid.as_str(), "new"),
            &state,
            &emitter,
        );

        for frame in close.frames() {
            dispatch(&frame, &state, &emitter);
        }

        drain(&mut rx);

        reply(VENUE_ORDER_ID, cid, &state, &emitter);
        dispatch(
            &sparse_frame(VENUE_ORDER_ID, "canceled", 0.0),
            &state,
            &emitter,
        );

        assert!(drain(&mut rx).is_empty());
        assert_eq!(state.lookup_order_client_id(VENUE_ORDER_ID), None);
        assert_eq!(
            state.lookup_closed_order(VENUE_ORDER_ID),
            Some(SpotOrderOwner::Local(cid))
        );
    }

    /// A late trade of a closed order reports once, under the order it belongs to, even when its
    /// frame echoes the `cl_ord_id` of a newer order, which stays pending.
    #[rstest]
    fn test_late_trade_of_a_closed_order_reports_under_it(
        #[values(false, true)] newer_submitted: bool,
        #[values(false, true)] echoes: bool,
        #[values(false, true)] retry_failed_send: bool,
    ) {
        let (emitter, mut rx) = emitter(true);
        let (state, cid) = tracked_state(OrderType::Limit, None);
        dispatch(
            &sparse_frame(VENUE_ORDER_ID, "canceled", 0.0),
            &state,
            &emitter,
        );

        if newer_submitted {
            register_submitted(&state, cid);
        }

        drain(&mut rx);

        let late_trade = KrakenWsExecutionData {
            cl_ord_id: echoes.then(|| cid.to_string()),
            ..second_trade_execution()
        };

        if retry_failed_send {
            let (closed, _rx) = self::emitter(false);
            dispatch(&late_trade, &state, &closed);
        }

        dispatch(&late_trade, &state, &emitter);
        dispatch(&late_trade, &state, &emitter);

        let events = drain(&mut rx);

        let [ExecutionEvent::Report(ExecutionReport::Fill(fill))] = events.as_slice() else {
            panic!("expected one fill report, was {events:?}");
        };

        assert_eq!(
            (fill.client_order_id, fill.venue_order_id, fill.trade_id),
            (
                None,
                VenueOrderId::new(VENUE_ORDER_ID),
                TradeId::new(second_trade_execution().exec_id.unwrap()),
            ),
        );
        assert_eq!(state.is_pending_submission(&cid), newer_submitted);
        assert_eq!(state.lookup_order_client_id(VENUE_ORDER_ID), None);
    }

    #[rstest]
    fn test_execution_with_shared_echo_waits_for_venue_acknowledgment() {
        let (emitter, mut rx) = emitter(true);
        let first = ClientOrderId::new("O-20260514-120000-001-001-1");
        let second = ClientOrderId::new("O-20260515-120000-001-001-1");
        let echo = crate::common::parse::truncate_cl_ord_id(&first);
        assert_eq!(echo, crate::common::parse::truncate_cl_ord_id(&second));
        let state = submitted_state(first);
        register_submitted(&state, second);

        let frame = echoed_frame(VENUE_ORDER_ID, &echo, "canceled");
        dispatch(&frame, &state, &emitter);
        assert!(drain(&mut rx).is_empty());
        assert_eq!(state.lookup_open_order(VENUE_ORDER_ID), None);
        assert!(state.is_pending_submission(&first));
        assert!(state.is_pending_submission(&second));

        reply(VENUE_ORDER_ID, first, &state, &emitter);
        let events = drain(&mut rx);

        let [
            ExecutionEvent::Order(OrderEventAny::Accepted(accepted)),
            ExecutionEvent::Order(OrderEventAny::Canceled(canceled)),
        ] = events.as_slice()
        else {
            panic!("expected an acceptance and cancellation, was {events:?}");
        };

        let venue_id = VenueOrderId::new(VENUE_ORDER_ID);
        assert_eq!(
            (accepted.client_order_id, accepted.venue_order_id),
            (first, venue_id)
        );
        assert_eq!(
            (canceled.client_order_id, canceled.venue_order_id),
            (first, Some(venue_id))
        );
        assert_eq!(
            state.lookup_closed_order(VENUE_ORDER_ID),
            Some(SpotOrderOwner::Local(first))
        );
        assert!(state.is_pending_submission(&second));
    }

    #[rstest]
    #[case::with_echo(true)]
    #[case::sparse(false)]
    fn test_trade_of_an_ambiguous_order_replays_after_venue_acknowledgment(#[case] echoes: bool) {
        let (emitter, mut rx) = emitter(true);
        let first = ClientOrderId::new("O-20260514-120000-001-001-1");
        let second = ClientOrderId::new("O-20260515-120000-001-001-1");
        let echo = crate::common::parse::truncate_cl_ord_id(&first);
        assert_eq!(echo, crate::common::parse::truncate_cl_ord_id(&second));
        let state = submitted_state(first);
        register_submitted(&state, second);

        let trade = KrakenWsExecutionData {
            cl_ord_id: echoes.then(|| echo.clone()),
            ..trade_execution()
        };

        let placement = echoed_frame(VENUE_ORDER_ID, &echo, "pending_new");

        dispatch(&placement, &state, &emitter);
        dispatch(&trade, &state, &emitter);
        assert!(drain(&mut rx).is_empty());
        reply(VENUE_ORDER_ID, first, &state, &emitter);

        let events = drain(&mut rx);

        let [
            ExecutionEvent::Order(OrderEventAny::Accepted(accepted)),
            ExecutionEvent::Order(OrderEventAny::Filled(fill)),
        ] = events.as_slice()
        else {
            panic!("expected a local acceptance and fill, was {events:?}");
        };

        let venue_id = VenueOrderId::new(VENUE_ORDER_ID);
        assert_eq!(
            (accepted.client_order_id, accepted.venue_order_id),
            (first, venue_id)
        );
        assert_eq!(
            (fill.client_order_id, fill.venue_order_id, fill.last_qty),
            (first, venue_id, Quantity::from("0.4"))
        );
        assert_eq!(state.lookup_order_client_id(VENUE_ORDER_ID), Some(first));
        assert!(state.is_pending_submission(&second));
    }

    #[rstest]
    fn test_ambiguous_startup_snapshot_lets_the_engine_resolve_later_fills() {
        let (emitter, mut rx) = emitter(true);
        let first = ClientOrderId::new("O-20260514-120000-001-001-1");
        let second = ClientOrderId::new("O-20260515-120000-001-001-1");
        let echo = crate::common::parse::truncate_cl_ord_id(&first);
        assert_eq!(echo, crate::common::parse::truncate_cl_ord_id(&second));
        let state = submitted_state(first);
        register_submitted(&state, second);
        let placement = echoed_frame(VENUE_ORDER_ID, &echo, "pending_new");

        assert!(!observe_connect_snapshot_order(
            &placement,
            &state,
            &Arc::new(AtomicMap::new()),
            &instruments(),
            AccountId::from("KRAKEN-001"),
            UnixNanos::default(),
        ));
        dispatch(&trade_execution(), &state, &emitter);

        let events = drain(&mut rx);

        let [ExecutionEvent::Report(ExecutionReport::OrderWithFills(order, fills))] =
            events.as_slice()
        else {
            panic!("expected one order report with its fill, was {events:?}");
        };

        let venue_id = VenueOrderId::new(VENUE_ORDER_ID);
        assert_eq!(
            (
                order.venue_order_id,
                order.client_order_id,
                order.quantity,
                order.filled_qty,
                order.order_status
            ),
            (
                venue_id,
                None,
                Quantity::from("1"),
                Quantity::from("0.4"),
                OrderStatus::PartiallyFilled
            ),
        );

        let [fill] = fills.as_slice() else {
            panic!("expected the venue trade");
        };

        assert_eq!(
            (fill.venue_order_id, fill.client_order_id, fill.last_qty),
            (venue_id, None, Quantity::from("0.4"))
        );
        assert_eq!(
            state.lookup_open_order(VENUE_ORDER_ID),
            Some(SpotOrderOwner::External)
        );
        assert!(state.is_pending_submission(&first));
        assert!(state.is_pending_submission(&second));
        assert!(state.deferred_spot_executions.lock().is_empty());
    }

    #[rstest]
    fn test_resubmission_retires_an_old_binding_before_its_late_cancel() {
        let (emitter, mut rx) = emitter(true);
        let (state, cid) = tracked_state(OrderType::Limit, None);
        state.record_filled_qty(cid, Quantity::from("0.6"));
        state.replace_spot_order(cid, || register_submitted(&state, cid));

        dispatch(
            &echoed_frame(VENUE_ORDER_ID, cid.as_str(), "canceled"),
            &state,
            &emitter,
        );
        assert!(drain(&mut rx).is_empty());
        assert!(state.is_pending_submission(&cid));
        assert!(!state.emitted_accepted.contains(&cid));
        assert_eq!(state.previous_filled_qty(&cid), None);
        assert_eq!(
            state.lookup_closed_order(VENUE_ORDER_ID),
            Some(SpotOrderOwner::Local(cid))
        );
    }

    /// A late frame of a closed order leaves the quantity of a newer quote-quantity order whose
    /// shortened `cl_ord_id` it shares, also once later closes evict the closed order's record, so
    /// the newer order's frames that omit the quantity report its own.
    #[rstest]
    fn test_late_frame_leaves_a_newer_quote_orders_quantity(
        #[values(false, true)] past_capacity: bool,
    ) {
        let (emitter, mut rx) = emitter(true);
        let (state, closed) = tracked_state(OrderType::Limit, None);
        let shortened = Arc::new(AtomicMap::new());
        shortened.insert("O-SHORT".to_string(), closed);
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

        dispatch(&sparse_frame(VENUE_ORDER_ID, "canceled", 0.0));

        if past_capacity {
            close_other_orders(&state);
        }

        let quote = ClientOrderId::new("O-QUOTE");
        state.record_pending_submission(quote);
        shortened.insert("O-SHORT".to_string(), quote);
        dispatch(&KrakenWsExecutionData {
            order_qty: Some(dec!(0.5)),
            ..echoed_frame(REUSING_VENUE_ORDER_ID, "O-SHORT", "pending_new")
        });

        dispatch(&KrakenWsExecutionData {
            exec_type: KrakenExecType::Restated,
            ..echoed_frame(VENUE_ORDER_ID, "O-SHORT", "new")
        });

        // As a connect does, so the next frame reads the cached quantity
        state.forget_spot_order_shapes();
        drain(&mut rx);

        dispatch(&reusing_trade(dec!(0.2)));

        let events = drain(&mut rx);

        let status = events
            .iter()
            .find_map(|event| match event {
                ExecutionEvent::Report(ExecutionReport::Order(report))
                    if report.venue_order_id == VenueOrderId::new(REUSING_VENUE_ORDER_ID) =>
                {
                    Some(report)
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("expected the quote order's report, was {events:?}"));

        assert_eq!(
            (status.client_order_id, status.quantity),
            (Some(quote), Quantity::from("0.5")),
        );
    }

    /// A frame resolves to a tracked order only through a venue order ID bound to it or the
    /// `cl_ord_id` of a pending submission.
    #[rstest]
    fn test_resolves_to_tracked_order_through_a_binding_or_a_pending_submission() {
        let (emitter, _rx) = emitter(true);
        let (state, bound) = tracked_state(OrderType::Limit, None);
        let pending = ClientOrderId::new("O-PENDING");
        let quote = ClientOrderId::new("O-QUOTE");
        register_submitted(&state, pending);
        state.record_pending_submission(quote);
        let shortened = Arc::new(AtomicMap::new());

        let resolves = |order_id: &str, cl_ord_id: &str| {
            observe_connect_snapshot_order(
                &echoed_frame(order_id, cl_ord_id, "new"),
                &state,
                &shortened,
                &instruments(),
                AccountId::from("KRAKEN-001"),
                UnixNanos::default(),
            )
        };

        assert!(resolves(VENUE_ORDER_ID, "O-OTHER"));
        assert!(resolves(REUSING_VENUE_ORDER_ID, pending.as_str()));
        assert!(!resolves(REUSING_VENUE_ORDER_ID, quote.as_str()));
        assert!(!resolves("V-EXTERNAL", bound.as_str()));
        assert!(state.is_pending_submission(&pending));

        dispatch(
            &sparse_frame(VENUE_ORDER_ID, "canceled", 0.0),
            &state,
            &emitter,
        );
        register_submitted(&state, bound);

        assert!(!resolves(VENUE_ORDER_ID, bound.as_str()));
        assert!(resolves(REUSING_VENUE_ORDER_ID, bound.as_str()));
    }

    #[rstest]
    fn test_unbound_sparse_cancel_cannot_claim_a_pending_order(
        #[values(false, true)] seen_before_submit: bool,
    ) {
        let (emitter, mut rx) = emitter(true);
        let state = WsDispatchState::new();
        let cid = ClientOrderId::new("O-REUSED");

        let cancel = KrakenWsExecutionData {
            cl_ord_id: Some(cid.to_string()),
            ..sparse_frame(VENUE_ORDER_ID, "canceled", 0.0)
        };

        if seen_before_submit {
            dispatch(&cancel, &state, &emitter);
            assert_eq!(
                state.lookup_open_order(VENUE_ORDER_ID),
                Some(SpotOrderOwner::External)
            );
        }

        register_submitted(&state, cid);
        dispatch(&cancel, &state, &emitter);
        assert!(drain(&mut rx).is_empty());
        assert!(state.is_pending_submission(&cid));

        reply(REUSING_VENUE_ORDER_ID, cid, &state, &emitter);
        assert_eq!(
            state.lookup_order_client_id(REUSING_VENUE_ORDER_ID),
            Some(cid)
        );
        assert_eq!(state.lookup_order_client_id(VENUE_ORDER_ID), None);
        assert!(drain(&mut rx).is_empty());
    }

    #[rstest]
    fn test_connect_snapshot_external_cancel_leaves_pending_order_alone() {
        let (emitter, mut rx) = emitter(true);
        let state = WsDispatchState::new();
        let cid = ClientOrderId::new("O-REUSED");

        assert!(!observe_connect_snapshot_order(
            &echoed_frame(VENUE_ORDER_ID, cid.as_str(), "new"),
            &state,
            &Arc::new(AtomicMap::new()),
            &instruments(),
            AccountId::from("KRAKEN-001"),
            UnixNanos::default(),
        ));
        register_submitted(&state, cid);

        let cancel = KrakenWsExecutionData {
            cl_ord_id: Some(cid.to_string()),
            ..sparse_frame(VENUE_ORDER_ID, "canceled", 0.0)
        };

        dispatch(&cancel, &state, &emitter);
        assert!(drain(&mut rx).is_empty());
        assert!(state.is_pending_submission(&cid));

        reply(REUSING_VENUE_ORDER_ID, cid, &state, &emitter);
        assert_eq!(
            state.lookup_order_client_id(REUSING_VENUE_ORDER_ID),
            Some(cid)
        );
        assert_eq!(
            state.lookup_open_order(VENUE_ORDER_ID),
            Some(SpotOrderOwner::External)
        );
    }

    #[rstest]
    fn test_old_rest_reply_preserves_resubmitted_pending_order() {
        let (emitter, mut rx) = emitter(true);
        let cid = ClientOrderId::new("O-REUSED");
        let state = submitted_state(cid);

        dispatch(
            &echoed_frame(VENUE_ORDER_ID, cid.as_str(), "canceled"),
            &state,
            &emitter,
        );
        drain(&mut rx);
        register_submitted(&state, cid);
        reply(VENUE_ORDER_ID, cid, &state, &emitter);
        assert!(state.is_pending_submission(&cid));
        reply(REUSING_VENUE_ORDER_ID, cid, &state, &emitter);

        assert!(drain(&mut rx).is_empty());
        assert_eq!(
            state.lookup_closed_order(VENUE_ORDER_ID),
            Some(SpotOrderOwner::Local(cid))
        );
        assert_eq!(
            state.lookup_order_client_id(REUSING_VENUE_ORDER_ID),
            Some(cid)
        );
    }

    #[rstest]
    fn test_rest_reply_settles_an_unlinked_full_cancel() {
        let (emitter, mut rx) = emitter(true);
        let cid = ClientOrderId::new("O-LOCAL");
        let state = submitted_state(cid);

        let close = KrakenWsExecutionData {
            symbol: Some("BTC/USDT".to_string()),
            ..sparse_frame(VENUE_ORDER_ID, "canceled", 0.0)
        };

        dispatch(&close, &state, &emitter);
        let events = drain(&mut rx);

        let [ExecutionEvent::Report(ExecutionReport::Order(report))] = events.as_slice() else {
            panic!("expected a close report, was {events:?}");
        };

        assert_eq!(
            (report.client_order_id, report.order_status),
            (None, OrderStatus::Canceled)
        );
        reply(VENUE_ORDER_ID, cid, &state, &emitter);

        let events = drain(&mut rx);

        let [
            ExecutionEvent::Order(OrderEventAny::Accepted(accepted)),
            ExecutionEvent::Order(OrderEventAny::Canceled(canceled)),
        ] = events.as_slice()
        else {
            panic!("expected acceptance and cancellation, was {events:?}");
        };

        let venue_id = VenueOrderId::new(VENUE_ORDER_ID);
        assert_eq!(
            (accepted.client_order_id, accepted.venue_order_id),
            (cid, venue_id)
        );
        assert_eq!(
            (canceled.client_order_id, canceled.venue_order_id),
            (cid, Some(venue_id))
        );
        assert_eq!(
            state.lookup_closed_order(VENUE_ORDER_ID),
            Some(SpotOrderOwner::Local(cid))
        );
    }

    /// An order this client submits again under the ID of its filled order dispatches as tracked at
    /// its new venue order ID, whether the filled order was submitted in this session or restored,
    /// and whether or not the REST reply links the new order first, while late frames of either
    /// venue order dispatch nothing.
    #[rstest]
    fn test_order_resubmitted_under_a_filled_orders_id_dispatches_as_tracked(
        #[values(FirstClose::TradeThenFilled, FirstClose::Trade, FirstClose::Filled)]
        close: FirstClose,
        #[values(false, true)] restored: bool,
        #[values(false, true)] reply_first: bool,
        #[values(false, true)] past_capacity: bool,
    ) {
        let (emitter, mut rx) = emitter(true);

        let (state, cid) = if restored {
            restored_state()
        } else {
            tracked_state(OrderType::Limit, None)
        };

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

        if past_capacity {
            close_other_orders(&state);
        } else {
            dispatch(
                &echoed_frame(VENUE_ORDER_ID, cid.as_str(), "filled"),
                &state,
                &emitter,
            );
        }

        dispatch(&reusing_trade(dec!(1.0)), &state, &emitter);
        dispatch(
            &sparse_frame(REUSING_VENUE_ORDER_ID, "filled", 1.0),
            &state,
            &emitter,
        );
        dispatch(
            &echoed_frame(REUSING_VENUE_ORDER_ID, cid.as_str(), "filled"),
            &state,
            &emitter,
        );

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

    fn queried_open_report(
        order_id: &str,
        cid: ClientOrderId,
        status: OrderStatus,
    ) -> OrderStatusReport {
        OrderStatusReport::new(
            AccountId::from("KRAKEN-001"),
            InstrumentId::from("BTC/USDT.KRAKEN"),
            Some(cid),
            VenueOrderId::new(order_id),
            Some(OrderSide::Sell),
            OrderType::Limit,
            TimeInForce::Gtc,
            status,
            Quantity::from("1.0"),
            Quantity::from("0.0"),
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        )
        .with_price(Price::from("26599.9"))
    }

    fn inferred_owner(state: &WsDispatchState, cid: ClientOrderId) -> QueriedOrderOwner {
        QueriedOrderOwner::Inferred {
            client_order_id: cid,
            pending_generation: state.pending_submission_generation(&cid),
        }
    }

    #[rstest]
    #[case::accepted_zero_fill(OrderStatus::Accepted, 0.0, (OrderStatus::Canceled, None))]
    #[case::pending_zero_fill(OrderStatus::Initialized, 0.0, (OrderStatus::Canceled, None))]
    #[case::accepted_fill_gap(OrderStatus::Accepted, 0.4, (OrderStatus::Canceled, Some(Quantity::from("0.4"))))]
    fn test_queried_open_order_binds_and_handles_sparse_cancel_in_either_order(
        #[case] report_status: OrderStatus,
        #[case] cum_qty: f64,
        #[case] expected_close: (OrderStatus, Option<Quantity>),
        #[values(false, true)] query_first: bool,
    ) {
        let (emitter, mut rx) = emitter(true);
        let cid = ClientOrderId::new("O-SUBMITTED");
        let state = submitted_state(cid);
        let owner = inferred_owner(&state, cid);
        let close = sparse_frame(VENUE_ORDER_ID, "canceled", cum_qty);
        let report = queried_open_report(VENUE_ORDER_ID, cid, report_status);
        let instruments = instruments();
        let truncated_id_map = Arc::new(AtomicMap::new());
        let order_qty_cache = Arc::new(AtomicMap::new());

        if query_first {
            emit_and_link_queried_open_order(
                report,
                owner,
                Vec::new(),
                &AHashSet::new(),
                &[],
                &state,
                &emitter,
                &instruments,
                &truncated_id_map,
                &order_qty_cache,
                AccountId::from("KRAKEN-001"),
                UnixNanos::default(),
            )
            .unwrap();
            assert_eq!(state.lookup_order_client_id(VENUE_ORDER_ID), Some(cid));
            assert_eq!(
                state.lookup_order_symbol(VENUE_ORDER_ID).as_deref(),
                Some("BTC/USDT")
            );
            assert!(!state.is_pending_submission(&cid));
            dispatch(&close, &state, &emitter);
        } else {
            dispatch(&close, &state, &emitter);
            assert!(drain(&mut rx).is_empty());
            emit_and_link_queried_open_order(
                report,
                owner,
                Vec::new(),
                &AHashSet::new(),
                &[],
                &state,
                &emitter,
                &instruments,
                &truncated_id_map,
                &order_qty_cache,
                AccountId::from("KRAKEN-001"),
                UnixNanos::default(),
            )
            .unwrap();
        }

        let outcomes: Vec<_> = drain(&mut rx)
            .iter()
            .map(|event| outcome(event, cid, VENUE_ORDER_ID))
            .collect();
        assert_eq!(
            outcomes,
            vec![(report_status, Some(Quantity::from("0.0"))), expected_close,]
        );
        assert_eq!(state.lookup_order_client_id(VENUE_ORDER_ID), None);
        assert_eq!(state.lookup_order_symbol(VENUE_ORDER_ID), None);
        assert!(state.lookup_identity(&cid).is_none());
        assert!(!state.is_pending_submission(&cid));
        assert!(state.deferred_spot_executions.lock().is_empty());
    }

    #[rstest]
    #[case::other_open(false)]
    #[case::other_closed(true)]
    fn test_queried_open_and_closed_orders_skip_emit_when_owned_by_another_local_order(
        #[case] other_closed: bool,
    ) {
        let (emitter, mut rx) = emitter(true);
        let stale_cid = ClientOrderId::new("O-STALE");
        let real_owner = ClientOrderId::new("O-REAL-OWNER");
        let state = WsDispatchState::new();
        register_submitted(&state, stale_cid);
        register_submitted(&state, real_owner);
        let stale_owner = inferred_owner(&state, stale_cid);
        assert!(state.bind_pending_submission(VENUE_ORDER_ID, real_owner));

        if other_closed {
            state.record_closed_order(VENUE_ORDER_ID);
            state.cleanup_terminal(&real_owner);
        }

        emit_and_link_queried_open_order(
            queried_open_report(VENUE_ORDER_ID, stale_cid, OrderStatus::Accepted),
            stale_owner,
            Vec::new(),
            &AHashSet::new(),
            &[],
            &state,
            &emitter,
            &instruments(),
            &Arc::new(AtomicMap::new()),
            &Arc::new(AtomicMap::new()),
            AccountId::from("KRAKEN-001"),
            UnixNanos::default(),
        )
        .unwrap();

        let closed_emitted = state
            .emit_and_retire_queried_closed_order(VENUE_ORDER_ID, stale_owner, false, &[], || {
                emitter.try_send_execution_report(ExecutionReport::Order(Box::new(
                    queried_open_report(VENUE_ORDER_ID, stale_cid, OrderStatus::Canceled),
                )))
            })
            .unwrap();

        assert!(!closed_emitted);
        assert!(drain(&mut rx).is_empty());
        assert!(state.is_pending_submission(&stale_cid));

        if other_closed {
            assert_eq!(
                state.lookup_closed_order(VENUE_ORDER_ID),
                Some(SpotOrderOwner::Local(real_owner))
            );
        } else {
            assert_eq!(
                state.lookup_order_client_id(VENUE_ORDER_ID),
                Some(real_owner)
            );
        }
    }

    #[rstest]
    fn test_queried_open_order_updates_newly_bound_identity_and_keeps_already_bound_stream_terms() {
        let (emitter, mut rx) = emitter(true);
        let newly_cid = ClientOrderId::new("O-NEWLY-BOUND");
        let state = submitted_state(newly_cid);
        let newly_owner = inferred_owner(&state, newly_cid);

        let mut report = queried_open_report(VENUE_ORDER_ID, newly_cid, OrderStatus::Accepted);
        report.quantity = Quantity::from("2.0");
        report.price = Some(Price::from("26650.0"));

        emit_and_link_queried_open_order(
            report,
            newly_owner,
            Vec::new(),
            &AHashSet::new(),
            &[],
            &state,
            &emitter,
            &instruments(),
            &Arc::new(AtomicMap::new()),
            &Arc::new(AtomicMap::new()),
            AccountId::from("KRAKEN-001"),
            UnixNanos::default(),
        )
        .unwrap();
        let _ = drain(&mut rx);

        assert_eq!(
            state.lookup_identity(&newly_cid).map(|id| id.quantity),
            Some(Quantity::from("2.0"))
        );
        assert_eq!(
            state
                .sent_prices(&newly_cid)
                .and_then(|prices| prices.price),
            Some(Price::from("26650.0"))
        );

        // Once already bound, a stale REST Accepted snapshot with the older quantity/price must
        // not clobber stream-stated terms (e.g., an in-flight WS amended raise to 2.0 / 26650.0).
        let stale_report = queried_open_report(VENUE_ORDER_ID, newly_cid, OrderStatus::Accepted);
        emit_and_link_queried_open_order(
            stale_report,
            QueriedOrderOwner::Known(newly_cid),
            Vec::new(),
            &AHashSet::new(),
            &[],
            &state,
            &emitter,
            &instruments(),
            &Arc::new(AtomicMap::new()),
            &Arc::new(AtomicMap::new()),
            AccountId::from("KRAKEN-001"),
            UnixNanos::default(),
        )
        .unwrap();
        let _ = drain(&mut rx);

        assert_eq!(
            state.lookup_identity(&newly_cid).map(|id| id.quantity),
            Some(Quantity::from("2.0"))
        );
        assert_eq!(
            state
                .sent_prices(&newly_cid)
                .and_then(|prices| prices.price),
            Some(Price::from("26650.0"))
        );

        let partial_fill: KrakenWsExecutionData = serde_json::from_value(json!({
            "order_id": VENUE_ORDER_ID,
            "exec_type": "trade",
            "exec_id": "T-AMEND-1",
            "order_status": "partially_filled",
            "symbol": "BTC/USDT",
            "side": "sell",
            "order_type": "limit",
            "order_qty": 2.0,
            "last_qty": 1.0,
            "last_price": 26599.9,
            "cum_qty": 1.0,
            "cum_cost": 26599.9,
            "avg_price": 26599.9,
            "liquidity_ind": "m",
            "fees": [{"asset": "USDT", "qty": 1.0}],
            "timestamp": "2026-01-01T00:00:02.000000Z",
        }))
        .unwrap();
        dispatch(&partial_fill, &state, &emitter);

        // At 1.0 of 2.0 filled, dispatch must keep the order open for the follow-up sparse cancel
        assert_eq!(
            state.lookup_order_client_id(VENUE_ORDER_ID),
            Some(newly_cid)
        );

        dispatch(
            &sparse_frame(VENUE_ORDER_ID, "canceled", 1.0),
            &state,
            &emitter,
        );

        let events = drain(&mut rx);
        assert!(
            matches!(
                events.as_slice(),
                [
                    ExecutionEvent::Order(OrderEventAny::Filled(_)),
                    ExecutionEvent::Order(OrderEventAny::Canceled(_)),
                ]
            ),
            "{events:?}"
        );
        assert_eq!(state.lookup_order_client_id(VENUE_ORDER_ID), None);
        assert!(state.lookup_identity(&newly_cid).is_none());
    }

    #[rstest]
    fn test_queried_open_order_replays_ambiguous_deferred_queue() {
        let (emitter, mut rx) = emitter(true);
        let first_cid = ClientOrderId::new("O2026022700232100400");
        let second_cid = ClientOrderId::new("O26022700232100400");
        let state = WsDispatchState::new();
        register_submitted(&state, first_cid);
        register_submitted(&state, second_cid);
        let first_owner = inferred_owner(&state, first_cid);

        // Both orders share shortened echo, so frames for VENUE_ORDER_ID park as Ambiguous
        dispatch(
            &echoed_frame(VENUE_ORDER_ID, second_cid.as_str(), "new"),
            &state,
            &emitter,
        );
        dispatch(
            &sparse_frame(VENUE_ORDER_ID, "canceled", 0.0),
            &state,
            &emitter,
        );
        assert!(drain(&mut rx).is_empty());

        emit_and_link_queried_open_order(
            queried_open_report(VENUE_ORDER_ID, first_cid, OrderStatus::Accepted),
            first_owner,
            Vec::new(),
            &AHashSet::new(),
            &[],
            &state,
            &emitter,
            &instruments(),
            &Arc::new(AtomicMap::new()),
            &Arc::new(AtomicMap::new()),
            AccountId::from("KRAKEN-001"),
            UnixNanos::default(),
        )
        .unwrap();

        let outcomes: Vec<_> = drain(&mut rx)
            .iter()
            .map(|event| outcome(event, first_cid, VENUE_ORDER_ID))
            .collect();
        assert_eq!(
            outcomes,
            vec![
                (OrderStatus::Accepted, Some(Quantity::from("0.0"))),
                (OrderStatus::Canceled, None),
            ]
        );
        assert!(!state.is_pending_submission(&first_cid));
        assert!(state.is_pending_submission(&second_cid));
        assert!(state.deferred_spot_executions.lock().is_empty());
    }

    #[rstest]
    fn test_queried_open_order_skips_stale_deferred_ambiguous_new_frame() {
        let (emitter, mut rx) = emitter(true);
        let first_cid = ClientOrderId::new("O2026022700232100400");
        let second_cid = ClientOrderId::new("O26022700232100400");
        let state = WsDispatchState::new();
        register_submitted(&state, first_cid);
        register_submitted(&state, second_cid);
        let first_owner = inferred_owner(&state, first_cid);

        // Stale pre-amend `pending_new` and `new` (ts=2026-01-01T00:00:02Z) park as Ambiguous
        dispatch(
            &echoed_frame(VENUE_ORDER_ID, second_cid.as_str(), "pending_new"),
            &state,
            &emitter,
        );
        dispatch(
            &echoed_frame(VENUE_ORDER_ID, second_cid.as_str(), "new"),
            &state,
            &emitter,
        );

        // Real Kraken OpenOrders carries opentm (earlier than the WS `new` timestamp) as ts_last
        let mut report = queried_open_report(VENUE_ORDER_ID, first_cid, OrderStatus::Accepted);
        report.quantity = Quantity::from("2.0");
        report.price = Some(Price::from("26700.0"));
        report.ts_last = UnixNanos::from(1_767_225_601_000_000_000_u64);

        emit_and_link_queried_open_order(
            report,
            first_owner,
            Vec::new(),
            &AHashSet::new(),
            &[],
            &state,
            &emitter,
            &instruments(),
            &Arc::new(AtomicMap::new()),
            &Arc::new(AtomicMap::new()),
            AccountId::from("KRAKEN-001"),
            UnixNanos::default(),
        )
        .unwrap();

        let events = drain(&mut rx);
        assert_eq!(
            events.len(),
            1,
            "stale deferred new/pending_new must not emit OrderUpdated: {events:?}"
        );
        assert_eq!(
            state.lookup_identity(&first_cid).map(|id| id.quantity),
            Some(Quantity::from("2.0"))
        );
        assert_eq!(
            state.sent_prices(&first_cid).and_then(|p| p.price),
            Some(Price::from("26700.0"))
        );
    }

    #[rstest]
    fn test_queried_open_order_guards_none_owner_against_local_and_non_reclaimable_external_close()
    {
        let (emitter, mut rx) = emitter(true);
        let local_cid = ClientOrderId::new("O-LOCAL-BOUND");
        let pending_cid = ClientOrderId::new("O-PENDING");
        let state = WsDispatchState::new();
        register_submitted(&state, local_cid);
        register_submitted(&state, pending_cid);
        let pending_owner = inferred_owner(&state, pending_cid);
        assert!(state.bind_pending_submission(VENUE_ORDER_ID, local_cid));

        let mut unowned = queried_open_report(VENUE_ORDER_ID, local_cid, OrderStatus::Accepted);
        unowned.client_order_id = None;
        emit_and_link_queried_open_order(
            unowned,
            QueriedOrderOwner::External,
            Vec::new(),
            &AHashSet::new(),
            &[],
            &state,
            &emitter,
            &instruments(),
            &Arc::new(AtomicMap::new()),
            &Arc::new(AtomicMap::new()),
            AccountId::from("KRAKEN-001"),
            UnixNanos::default(),
        )
        .unwrap();
        assert!(drain(&mut rx).is_empty());

        // An external close without a deferred frame must block stale open emission
        state.cache_external_order("O-EXT-CLOSED");
        state.record_closed_order("O-EXT-CLOSED");
        emit_and_link_queried_open_order(
            queried_open_report("O-EXT-CLOSED", pending_cid, OrderStatus::Accepted),
            pending_owner,
            Vec::new(),
            &AHashSet::new(),
            &[],
            &state,
            &emitter,
            &instruments(),
            &Arc::new(AtomicMap::new()),
            &Arc::new(AtomicMap::new()),
            AccountId::from("KRAKEN-001"),
            UnixNanos::default(),
        )
        .unwrap();
        assert!(drain(&mut rx).is_empty());
        assert!(state.is_pending_submission(&pending_cid));
    }

    #[rstest]
    fn test_queried_open_order_skips_stale_emit_when_stream_already_closed() {
        let (emitter, mut rx) = emitter(true);
        let cid = ClientOrderId::new("O-SUBMITTED");
        let state = submitted_state(cid);
        let owner = inferred_owner(&state, cid);
        let close = echoed_frame(VENUE_ORDER_ID, cid.as_str(), "canceled");
        dispatch(&close, &state, &emitter);
        let _ = drain(&mut rx);

        emit_and_link_queried_open_order(
            queried_open_report(VENUE_ORDER_ID, cid, OrderStatus::Accepted),
            owner,
            Vec::new(),
            &AHashSet::new(),
            &[],
            &state,
            &emitter,
            &instruments(),
            &Arc::new(AtomicMap::new()),
            &Arc::new(AtomicMap::new()),
            AccountId::from("KRAKEN-001"),
            UnixNanos::default(),
        )
        .unwrap();

        assert!(drain(&mut rx).is_empty());
        assert_eq!(state.lookup_order_client_id(VENUE_ORDER_ID), None);
    }

    #[rstest]
    fn test_queried_open_order_clears_pending_submission_for_shared_shortened_id() {
        let (emitter, mut rx) = emitter(true);
        let first_cid = ClientOrderId::new("O2026022700232100400");
        let second_cid = ClientOrderId::new("O26022700232100400");
        let state = WsDispatchState::new();
        register_submitted(&state, first_cid);
        register_submitted(&state, second_cid);
        let first_owner = inferred_owner(&state, first_cid);

        emit_and_link_queried_open_order(
            queried_open_report(VENUE_ORDER_ID, first_cid, OrderStatus::Accepted),
            first_owner,
            Vec::new(),
            &AHashSet::new(),
            &[],
            &state,
            &emitter,
            &instruments(),
            &Arc::new(AtomicMap::new()),
            &Arc::new(AtomicMap::new()),
            AccountId::from("KRAKEN-001"),
            UnixNanos::default(),
        )
        .unwrap();
        let _ = drain(&mut rx);

        assert!(!state.is_pending_submission(&first_cid));
        assert!(state.is_pending_submission(&second_cid));

        let second_frame = echoed_frame("O-SECOND", second_cid.as_str(), "new");
        dispatch(&second_frame, &state, &emitter);

        let outcomes: Vec<_> = drain(&mut rx)
            .iter()
            .map(|event| outcome(event, second_cid, "O-SECOND"))
            .collect();
        assert_eq!(outcomes, vec![(OrderStatus::Accepted, None)]);
        assert_eq!(state.lookup_order_client_id("O-SECOND"), Some(second_cid));
    }

    #[rstest]
    fn test_queried_open_order_quote_quantity_seeds_shape_for_trade_and_sparse_cancel() {
        let (emitter, mut rx) = emitter(true);
        let cid = ClientOrderId::new("O-QUOTE-QTY");
        let state = WsDispatchState::new();
        state.record_pending_submission(cid);
        let owner = inferred_owner(&state, cid);
        let instruments = instruments();
        let truncated_id_map = Arc::new(AtomicMap::new());
        let order_qty_cache = Arc::new(AtomicMap::new());

        emit_and_link_queried_open_order(
            queried_open_report(VENUE_ORDER_ID, cid, OrderStatus::Accepted),
            owner,
            Vec::new(),
            &AHashSet::new(),
            &[],
            &state,
            &emitter,
            &instruments,
            &truncated_id_map,
            &order_qty_cache,
            AccountId::from("KRAKEN-001"),
            UnixNanos::default(),
        )
        .unwrap();
        let _ = drain(&mut rx);

        assert_eq!(state.lookup_order_client_id(VENUE_ORDER_ID), Some(cid));
        assert_eq!(
            state.lookup_order_symbol(VENUE_ORDER_ID).as_deref(),
            Some("BTC/USDT")
        );
        assert_eq!(
            order_qty_cache.load().get(VENUE_ORDER_ID).copied(),
            Some(dec!(1.0))
        );

        let partial_fill: KrakenWsExecutionData = serde_json::from_value(json!({
            "order_id": VENUE_ORDER_ID,
            "exec_type": "trade",
            "exec_id": "T-QUOTE-1",
            "order_status": "partially_filled",
            "symbol": "BTC/USDT",
            "side": "sell",
            "order_type": "limit",
            "order_qty": 1.0,
            "last_qty": 0.4,
            "last_price": 26599.9,
            "cum_qty": 0.4,
            "cum_cost": 10639.96,
            "avg_price": 26599.9,
            "liquidity_ind": "m",
            "fees": [{"asset": "USDT", "qty": 1.0}],
            "timestamp": "2026-01-01T00:00:02.000000Z",
        }))
        .unwrap();
        execution(
            &partial_fill,
            &state,
            &emitter,
            &instruments,
            &truncated_id_map,
            &order_qty_cache,
            AccountId::from("KRAKEN-001"),
            UnixNanos::default(),
        );

        let trade_events = drain(&mut rx);
        assert_eq!(trade_events.len(), 1);
        let ExecutionEvent::Report(ExecutionReport::OrderWithFills(trade_report, trade_fills)) =
            &trade_events[0]
        else {
            panic!("expected OrderWithFills, received {:?}", trade_events[0]);
        };
        assert_eq!(trade_report.client_order_id, Some(cid));
        assert_eq!(trade_report.order_status, OrderStatus::PartiallyFilled);
        assert_eq!(trade_report.filled_qty, Quantity::from("0.4"));
        assert_eq!(trade_fills.len(), 1);
        assert_eq!(trade_fills[0].trade_id, TradeId::new("T-QUOTE-1"));

        let close = sparse_frame(VENUE_ORDER_ID, "canceled", 0.4);
        execution(
            &close,
            &state,
            &emitter,
            &instruments,
            &truncated_id_map,
            &order_qty_cache,
            AccountId::from("KRAKEN-001"),
            UnixNanos::default(),
        );

        let events = drain(&mut rx);
        assert_eq!(events.len(), 1);
        let ExecutionEvent::Report(ExecutionReport::OrderWithFills(report, fills)) = &events[0]
        else {
            panic!("expected OrderWithFills, received {:?}", events[0]);
        };
        assert!(fills.is_empty());
        assert_eq!(report.client_order_id, Some(cid));
        assert_eq!(report.venue_order_id, VenueOrderId::new(VENUE_ORDER_ID));
        assert_eq!(report.order_status, OrderStatus::Canceled);
        assert_eq!(report.quantity, Quantity::from("1.0"));
        assert_eq!(report.filled_qty, Quantity::from("0.4"));
        assert!(!order_qty_cache.load().contains_key(VENUE_ORDER_ID));
    }

    #[rstest]
    fn test_queried_open_order_with_fills_records_trades_and_closes_on_remaining_ws_fill() {
        let (emitter, mut rx) = emitter(true);
        let cid = ClientOrderId::new("O-OPEN-PARTIAL");
        let state = submitted_state(cid);
        let owner = inferred_owner(&state, cid);
        let mut report = queried_open_report(VENUE_ORDER_ID, cid, OrderStatus::Accepted);
        report.filled_qty = Quantity::from("0.4");
        let fill = FillReport::new(
            AccountId::from("KRAKEN-001"),
            InstrumentId::from("BTC/USDT.KRAKEN"),
            VenueOrderId::new(VENUE_ORDER_ID),
            TradeId::new("T-PARTIAL-1"),
            OrderSide::Sell,
            Quantity::from("0.4"),
            Price::from("26599.9"),
            Money::from("1.0 USDT"),
            LiquiditySide::Maker,
            Some(cid),
            None,
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        );

        emit_and_link_queried_open_order(
            report,
            owner,
            vec![fill],
            &AHashSet::new(),
            &[],
            &state,
            &emitter,
            &instruments(),
            &Arc::new(AtomicMap::new()),
            &Arc::new(AtomicMap::new()),
            AccountId::from("KRAKEN-001"),
            UnixNanos::default(),
        )
        .unwrap();

        let emitted = drain(&mut rx);
        assert_eq!(emitted.len(), 1);
        assert!(matches!(
            &emitted[0],
            ExecutionEvent::Report(ExecutionReport::OrderWithFills(_, fills)) if fills.len() == 1
        ));
        assert_eq!(state.previous_filled_qty(&cid), Some(Quantity::from("0.4")));
        assert!(
            state
                .emitted_trades
                .lock()
                .contains(&TradeId::new("T-PARTIAL-1"))
        );

        // Delayed replay of T-PARTIAL-1 is deduplicated, and T-PARTIAL-2 (0.6) completes the order
        let dup_fill: KrakenWsExecutionData = serde_json::from_value(json!({
            "order_id": VENUE_ORDER_ID,
            "exec_type": "trade",
            "exec_id": "T-PARTIAL-1",
            "order_status": "partially_filled",
            "symbol": "BTC/USDT",
            "side": "sell",
            "order_type": "limit",
            "order_qty": 1.0,
            "last_qty": 0.4,
            "last_price": 26599.9,
            "cum_qty": 0.4,
            "cum_cost": 10639.96,
            "avg_price": 26599.9,
            "liquidity_ind": "m",
            "fees": [{"asset": "USDT", "qty": 1.0}],
            "timestamp": "2026-01-01T00:00:02.000000Z",
        }))
        .unwrap();
        dispatch(&dup_fill, &state, &emitter);
        assert!(drain(&mut rx).is_empty());

        let final_fill: KrakenWsExecutionData = serde_json::from_value(json!({
            "order_id": VENUE_ORDER_ID,
            "exec_type": "trade",
            "exec_id": "T-PARTIAL-2",
            "order_status": "filled",
            "symbol": "BTC/USDT",
            "side": "sell",
            "order_type": "limit",
            "order_qty": 1.0,
            "last_qty": 0.6,
            "last_price": 26600.0,
            "cum_qty": 1.0,
            "cum_cost": 26599.96,
            "avg_price": 26599.96,
            "liquidity_ind": "m",
            "fees": [{"asset": "USDT", "qty": 1.0}],
            "timestamp": "2026-01-01T00:00:03.000000Z",
        }))
        .unwrap();
        dispatch(&final_fill, &state, &emitter);

        let final_events = drain(&mut rx);
        assert!(
            matches!(
                final_events.as_slice(),
                [ExecutionEvent::Order(OrderEventAny::Filled(f))] if f.trade_id == TradeId::new("T-PARTIAL-2")
            ),
            "{final_events:?}"
        );
        assert_eq!(state.lookup_order_client_id(VENUE_ORDER_ID), None);
        assert!(state.lookup_identity(&cid).is_none());
    }

    #[rstest]
    fn test_queried_open_order_with_known_pre_restart_trade_does_not_double_count_filled_qty() {
        let (emitter, mut rx) = emitter(true);
        let cid = ClientOrderId::new("O-RESTART-PARTIAL");
        let state = submitted_state(cid);
        assert!(state.bind_pending_submission(VENUE_ORDER_ID, cid));
        state.insert_accepted(cid);
        // Simulate restart: restore_order seeded order_filled_qty=0.4 and emitted_trades={T-PRE-RESTART}
        state.record_filled_qty(cid, Quantity::from("0.4"));
        assert!(!state.check_and_insert_trade(TradeId::new("T-PRE-RESTART")));

        let mut report = queried_open_report(VENUE_ORDER_ID, cid, OrderStatus::Accepted);
        report.filled_qty = Quantity::from("0.7");
        let make_fill = |id: &str, qty: &str| {
            FillReport::new(
                AccountId::from("KRAKEN-001"),
                InstrumentId::from("BTC/USDT.KRAKEN"),
                VenueOrderId::new(VENUE_ORDER_ID),
                TradeId::new(id),
                OrderSide::Sell,
                Quantity::from(qty),
                Price::from("26599.9"),
                Money::from("1.0 USDT"),
                LiquiditySide::Maker,
                Some(cid),
                None,
                UnixNanos::default(),
                UnixNanos::default(),
                None,
            )
        };
        let known_trades = AHashSet::from([TradeId::new("T-PRE-RESTART")]);

        emit_and_link_queried_open_order(
            report,
            QueriedOrderOwner::Known(cid),
            vec![make_fill("T-PRE-RESTART", "0.4"), make_fill("T-NEW", "0.3")],
            &known_trades,
            &[],
            &state,
            &emitter,
            &instruments(),
            &Arc::new(AtomicMap::new()),
            &Arc::new(AtomicMap::new()),
            AccountId::from("KRAKEN-001"),
            UnixNanos::default(),
        )
        .unwrap();
        let _ = drain(&mut rx);

        assert_eq!(state.previous_filled_qty(&cid), Some(Quantity::from("0.7")));
        assert!(
            state
                .emitted_trades
                .lock()
                .contains(&TradeId::new("T-PRE-RESTART"))
        );

        let small_fill: KrakenWsExecutionData = serde_json::from_value(json!({
            "order_id": VENUE_ORDER_ID,
            "exec_type": "trade",
            "exec_id": "T-SMALL-3",
            "order_status": "partially_filled",
            "symbol": "BTC/USDT",
            "side": "sell",
            "order_type": "limit",
            "order_qty": 1.0,
            "last_qty": 0.1,
            "last_price": 26599.9,
            "cum_qty": 0.8,
            "cum_cost": 21279.92,
            "avg_price": 26599.9,
            "liquidity_ind": "m",
            "fees": [{"asset": "USDT", "qty": 1.0}],
            "timestamp": "2026-01-01T00:00:04.000000Z",
        }))
        .unwrap();
        dispatch(&small_fill, &state, &emitter);

        // At 0.8 of 1.0 filled, order must remain open and accept the follow-up sparse cancel
        assert_eq!(state.lookup_order_client_id(VENUE_ORDER_ID), Some(cid));
        dispatch(
            &sparse_frame(VENUE_ORDER_ID, "canceled", 0.8),
            &state,
            &emitter,
        );

        let events = drain(&mut rx);
        assert!(
            matches!(
                events.as_slice(),
                [
                    ExecutionEvent::Order(OrderEventAny::Filled(_)),
                    ExecutionEvent::Order(OrderEventAny::Canceled(_)),
                ]
            ),
            "{events:?}"
        );
    }

    #[rstest]
    fn test_queried_open_order_updates_existing_shape_so_final_ws_fill_closes_cleanly() {
        let (emitter, mut rx) = emitter(true);
        let cid = ClientOrderId::new("O-QUOTE-EXISTING");
        let state = WsDispatchState::new();
        state.record_pending_submission(cid);
        let instruments = instruments();
        let truncated_id_map = Arc::new(AtomicMap::new());
        let order_qty_cache = Arc::new(AtomicMap::new());

        // Pre-seed an existing shape with filled_qty=0 (as pending_new or connect snapshot does)
        let pending_new = echoed_frame(VENUE_ORDER_ID, cid.as_str(), "pending_new");
        execution(
            &pending_new,
            &state,
            &emitter,
            &instruments,
            &truncated_id_map,
            &order_qty_cache,
            AccountId::from("KRAKEN-001"),
            UnixNanos::default(),
        );
        let _ = drain(&mut rx);
        assert!(state.spot_order_shape(VENUE_ORDER_ID).is_some());

        let mut report = queried_open_report(VENUE_ORDER_ID, cid, OrderStatus::Accepted);
        report.filled_qty = Quantity::from("0.4");
        report.avg_px = Some(dec!(26599.9));
        let fill = FillReport::new(
            AccountId::from("KRAKEN-001"),
            InstrumentId::from("BTC/USDT.KRAKEN"),
            VenueOrderId::new(VENUE_ORDER_ID),
            TradeId::new("T-SHAPE-1"),
            OrderSide::Sell,
            Quantity::from("0.4"),
            Price::from("26599.9"),
            Money::from("1.0 USDT"),
            LiquiditySide::Maker,
            Some(cid),
            None,
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        );
        emit_and_link_queried_open_order(
            report,
            QueriedOrderOwner::Known(cid),
            vec![fill],
            &AHashSet::new(),
            &[],
            &state,
            &emitter,
            &instruments,
            &truncated_id_map,
            &order_qty_cache,
            AccountId::from("KRAKEN-001"),
            UnixNanos::default(),
        )
        .unwrap();
        let _ = drain(&mut rx);

        let final_fill: KrakenWsExecutionData = serde_json::from_value(json!({
            "order_id": VENUE_ORDER_ID,
            "exec_type": "trade",
            "exec_id": "T-SHAPE-2",
            "order_status": "filled",
            "symbol": "BTC/USDT",
            "side": "sell",
            "order_type": "limit",
            "order_qty": 1.0,
            "last_qty": 0.6,
            "last_price": 26600.0,
            "cum_qty": 1.0,
            "cum_cost": 26599.96,
            "avg_price": 26599.96,
            "liquidity_ind": "m",
            "fees": [{"asset": "USDT", "qty": 1.0}],
            "timestamp": "2026-01-01T00:00:03.000000Z",
        }))
        .unwrap();
        execution(
            &final_fill,
            &state,
            &emitter,
            &instruments,
            &truncated_id_map,
            &order_qty_cache,
            AccountId::from("KRAKEN-001"),
            UnixNanos::default(),
        );

        let events = drain(&mut rx);
        assert_eq!(events.len(), 1);
        let ExecutionEvent::Report(ExecutionReport::OrderWithFills(final_report, final_fills)) =
            &events[0]
        else {
            panic!("expected OrderWithFills, received {:?}", events[0]);
        };
        assert_eq!(final_report.order_status, OrderStatus::Filled);
        assert_eq!(final_report.filled_qty, Quantity::from("1.0"));
        assert_eq!(final_fills.len(), 1);
        assert_eq!(final_fills[0].trade_id, TradeId::new("T-SHAPE-2"));
    }

    #[rstest]
    fn test_queried_open_order_rejects_inferred_owner_bound_elsewhere_without_emitting() {
        let (emitter, mut rx) = emitter(true);
        let cid = ClientOrderId::new("O-INFERRED-OPEN");
        let state = submitted_state(cid);
        let inferred = inferred_owner(&state, cid);
        assert!(state.bind_pending_submission("O-REAL-LIVE", cid));

        emit_and_link_queried_open_order(
            queried_open_report("O-OLDER-OPEN", cid, OrderStatus::Accepted),
            inferred,
            Vec::new(),
            &AHashSet::from([TradeId::new("T-OLD-OPEN")]),
            &[],
            &state,
            &emitter,
            &instruments(),
            &Arc::new(AtomicMap::new()),
            &Arc::new(AtomicMap::new()),
            AccountId::from("KRAKEN-001"),
            UnixNanos::default(),
        )
        .unwrap();

        assert!(drain(&mut rx).is_empty());
        assert_eq!(state.lookup_order_client_id("O-REAL-LIVE"), Some(cid));
        assert_eq!(state.lookup_open_order("O-OLDER-OPEN"), None);
        assert!(
            !state
                .emitted_trades
                .lock()
                .contains(&TradeId::new("T-OLD-OPEN"))
        );
    }

    #[rstest]
    #[case::tracked(true)]
    #[case::quote_quantity(false)]
    fn test_queried_open_order_empty_fills_records_known_trades_before_raising_filled_qty(
        #[case] tracked: bool,
    ) {
        let (emitter, mut rx) = emitter(true);
        let cid = ClientOrderId::new("O-CACHED-FILL");
        let state = WsDispatchState::new();

        if tracked {
            register_submitted(&state, cid);
        } else {
            state.record_pending_submission(cid);
        }

        let owner = inferred_owner(&state, cid);
        let instruments = instruments();
        let truncated_id_map = Arc::new(AtomicMap::new());
        let order_qty_cache = Arc::new(AtomicMap::new());

        let mut report = queried_open_report(VENUE_ORDER_ID, cid, OrderStatus::Accepted);
        report.filled_qty = Quantity::from("0.5");
        let cached_trade = TradeId::new("T-CACHED-1");
        let known_trades = AHashSet::from([cached_trade]);

        emit_and_link_queried_open_order(
            report,
            owner,
            Vec::new(),
            &known_trades,
            &[],
            &state,
            &emitter,
            &instruments,
            &truncated_id_map,
            &order_qty_cache,
            AccountId::from("KRAKEN-001"),
            UnixNanos::default(),
        )
        .unwrap();
        let _ = drain(&mut rx);

        assert!(state.emitted_trades.lock().contains(&cached_trade));

        // Delayed WS replay of T-CACHED-1 must be deduplicated instead of double-counting to 1.0
        let delayed_replay: KrakenWsExecutionData = serde_json::from_value(json!({
            "order_id": VENUE_ORDER_ID,
            "exec_type": "trade",
            "exec_id": "T-CACHED-1",
            "order_status": "partially_filled",
            "symbol": "BTC/USDT",
            "side": "sell",
            "order_type": "limit",
            "order_qty": 1.0,
            "last_qty": 0.5,
            "last_price": 26599.9,
            "cum_qty": 0.5,
            "cum_cost": 13299.95,
            "avg_price": 26599.9,
            "liquidity_ind": "m",
            "fees": [{"asset": "USDT", "qty": 1.0}],
            "timestamp": "2026-01-01T00:00:02.000000Z",
        }))
        .unwrap();
        execution(
            &delayed_replay,
            &state,
            &emitter,
            &instruments,
            &truncated_id_map,
            &order_qty_cache,
            AccountId::from("KRAKEN-001"),
            UnixNanos::default(),
        );
        assert!(drain(&mut rx).is_empty());
        assert_eq!(state.lookup_order_client_id(VENUE_ORDER_ID), Some(cid));

        // Follow-up sparse cancel of remaining 0.5 must still cancel cleanly
        execution(
            &sparse_frame(VENUE_ORDER_ID, "canceled", 0.5),
            &state,
            &emitter,
            &instruments,
            &truncated_id_map,
            &order_qty_cache,
            AccountId::from("KRAKEN-001"),
            UnixNanos::default(),
        );
        let cancel_events = drain(&mut rx);
        assert_eq!(cancel_events.len(), 1);
        assert_eq!(state.lookup_order_client_id(VENUE_ORDER_ID), None);
    }

    #[rstest]
    fn test_queried_open_order_preserves_stream_amended_untracked_shape_and_prior_shape_fills() {
        let (emitter, mut rx) = emitter(true);
        let cid = ClientOrderId::new("O-QUOTE-AMEND");
        let state = WsDispatchState::new();
        state.record_pending_submission(cid);
        let instruments = instruments();
        let truncated_id_map = Arc::new(AtomicMap::new());
        let order_qty_cache = Arc::new(AtomicMap::new());

        let pending_new = echoed_frame(VENUE_ORDER_ID, cid.as_str(), "pending_new");
        execution(
            &pending_new,
            &state,
            &emitter,
            &instruments,
            &truncated_id_map,
            &order_qty_cache,
            AccountId::from("KRAKEN-001"),
            UnixNanos::default(),
        );
        let amended: KrakenWsExecutionData = serde_json::from_value(json!({
            "order_id": VENUE_ORDER_ID,
            "exec_type": "amended",
            "order_status": "new",
            "symbol": "BTC/USDT",
            "side": "sell",
            "order_type": "limit",
            "order_qty": 2.0,
            "limit_price": 26700.0,
            "timestamp": "2026-01-01T00:00:02.000000Z",
        }))
        .unwrap();
        execution(
            &amended,
            &state,
            &emitter,
            &instruments,
            &truncated_id_map,
            &order_qty_cache,
            AccountId::from("KRAKEN-001"),
            UnixNanos::default(),
        );
        let _ = drain(&mut rx);

        // Stale REST Accepted (qty=1.0, price=26599.9) must not revert amended qty=2.0 / 26700.0
        let stale_report = queried_open_report(VENUE_ORDER_ID, cid, OrderStatus::Accepted);
        emit_and_link_queried_open_order(
            stale_report,
            QueriedOrderOwner::Known(cid),
            Vec::new(),
            &AHashSet::new(),
            &[],
            &state,
            &emitter,
            &instruments,
            &truncated_id_map,
            &order_qty_cache,
            AccountId::from("KRAKEN-001"),
            UnixNanos::default(),
        )
        .unwrap();
        let _ = drain(&mut rx);

        assert_eq!(
            order_qty_cache.load().get(VENUE_ORDER_ID).copied(),
            Some(dec!(2.0))
        );
        assert_eq!(
            state
                .spot_order_shape(VENUE_ORDER_ID)
                .and_then(|s| s.retained.order_qty()),
            Some(dec!(2.0))
        );
    }

    #[rstest]
    #[case::tracked(true)]
    #[case::quote_quantity(false)]
    fn test_duplicate_completing_trade_frame_retires_dispatch_state(#[case] tracked: bool) {
        let (emitter, mut rx) = emitter(true);
        let cid = ClientOrderId::new("O-DUP-COMPLETE");
        let state = WsDispatchState::new();

        if tracked {
            register_submitted(&state, cid);
        } else {
            state.record_pending_submission(cid);
        }

        let owner = inferred_owner(&state, cid);
        let instruments = instruments();
        let truncated_id_map = Arc::new(AtomicMap::new());
        let order_qty_cache = Arc::new(AtomicMap::new());

        let mut report = queried_open_report(VENUE_ORDER_ID, cid, OrderStatus::Accepted);
        report.filled_qty = Quantity::from("0.4");
        let make_fill = |id: &str, qty: &str| {
            FillReport::new(
                AccountId::from("KRAKEN-001"),
                InstrumentId::from("BTC/USDT.KRAKEN"),
                VenueOrderId::new(VENUE_ORDER_ID),
                TradeId::new(id),
                OrderSide::Sell,
                Quantity::from(qty),
                Price::from("26599.9"),
                Money::from("1.0 USDT"),
                LiquiditySide::Maker,
                Some(cid),
                None,
                UnixNanos::default(),
                UnixNanos::default(),
                None,
            )
        };

        // Fills fetched from TradesHistory include the completing trade T-COMP-2 (0.6)
        emit_and_link_queried_open_order(
            report,
            owner,
            vec![make_fill("T-COMP-1", "0.4"), make_fill("T-COMP-2", "0.6")],
            &AHashSet::new(),
            &[],
            &state,
            &emitter,
            &instruments,
            &truncated_id_map,
            &order_qty_cache,
            AccountId::from("KRAKEN-001"),
            UnixNanos::default(),
        )
        .unwrap();
        let _ = drain(&mut rx);

        let completing_trade: KrakenWsExecutionData = serde_json::from_value(json!({
            "order_id": VENUE_ORDER_ID,
            "exec_type": "trade",
            "exec_id": "T-COMP-2",
            "order_status": "filled",
            "symbol": "BTC/USDT",
            "side": "sell",
            "order_type": "limit",
            "order_qty": 1.0,
            "last_qty": 0.6,
            "last_price": 26599.9,
            "cum_qty": 1.0,
            "cum_cost": 26599.9,
            "avg_price": 26599.9,
            "liquidity_ind": "m",
            "fees": [{"asset": "USDT", "qty": 1.0}],
            "timestamp": "2026-01-01T00:00:03.000000Z",
        }))
        .unwrap();
        execution(
            &completing_trade,
            &state,
            &emitter,
            &instruments,
            &truncated_id_map,
            &order_qty_cache,
            AccountId::from("KRAKEN-001"),
            UnixNanos::default(),
        );

        assert!(drain(&mut rx).is_empty());
        assert_eq!(state.lookup_order_client_id(VENUE_ORDER_ID), None);
        assert_eq!(
            state.lookup_closed_order(VENUE_ORDER_ID),
            Some(SpotOrderOwner::Local(cid))
        );
        assert!(state.lookup_identity(&cid).is_none());
        assert!(state.spot_order_shape(VENUE_ORDER_ID).is_none());
        assert!(!order_qty_cache.load().contains_key(VENUE_ORDER_ID));
    }

    #[rstest]
    fn test_bind_restored_open_orders_retires_non_reclaimable_external_close() {
        let (emitter, _rx) = emitter(true);
        let cid = ClientOrderId::new("O-RESTORED-EXT-CLOSED");
        let state = WsDispatchState::new();
        register_submitted(&state, cid);
        state.mark_restored_order(cid);

        // Simulate connect-snapshot order that closed on WS as External with no deferred entry
        state.cache_external_order(VENUE_ORDER_ID);
        state.record_closed_order(VENUE_ORDER_ID);

        let report = queried_open_report(VENUE_ORDER_ID, cid, OrderStatus::Accepted);
        bind_restored_open_orders(
            &[report],
            &[],
            &state,
            &emitter,
            &instruments(),
            &Arc::new(AtomicMap::new()),
            &Arc::new(AtomicMap::new()),
            AccountId::from("KRAKEN-001"),
            UnixNanos::default(),
        );

        assert!(!state.is_pending_submission(&cid));
        assert!(state.lookup_identity(&cid).is_none());
        assert!(!state.is_restored(&cid));
        assert_eq!(
            state.lookup_closed_order(VENUE_ORDER_ID),
            Some(SpotOrderOwner::Local(cid))
        );
    }

    #[rstest]
    #[case::tracked(true)]
    #[case::quote_quantity(false)]
    fn test_bind_restored_open_orders_binds_pending_restored_order_for_sparse_cancel(
        #[case] tracked: bool,
    ) {
        let (emitter, mut rx) = emitter(true);
        let cid = ClientOrderId::new("O-RESTORED-OPEN");
        let state = WsDispatchState::new();

        if tracked {
            register_submitted(&state, cid);
        } else {
            state.record_pending_submission(cid);
        }

        state.mark_restored_order(cid);
        let instruments = instruments();
        let truncated_id_map = Arc::new(AtomicMap::new());
        let order_qty_cache = Arc::new(AtomicMap::new());
        let mut report = queried_open_report(VENUE_ORDER_ID, cid, OrderStatus::Accepted);
        report.quantity = Quantity::from("2.0");
        report.filled_qty = Quantity::from("0.4");
        report.price = Some(Price::from("26700.0"));
        let fill = FillReport::new(
            AccountId::from("KRAKEN-001"),
            InstrumentId::from("BTC/USDT.KRAKEN"),
            VenueOrderId::new(VENUE_ORDER_ID),
            TradeId::new("T-RESTORED-1"),
            OrderSide::Sell,
            Quantity::from("0.4"),
            Price::from("26700.0"),
            Money::from("1.0 USDT"),
            LiquiditySide::Maker,
            Some(cid),
            None,
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        );

        bind_restored_open_orders(
            &[report],
            &[fill.clone(), fill],
            &state,
            &emitter,
            &instruments,
            &truncated_id_map,
            &order_qty_cache,
            AccountId::from("KRAKEN-001"),
            UnixNanos::default(),
        );

        assert_eq!(state.lookup_order_client_id(VENUE_ORDER_ID), Some(cid));
        assert!(!state.is_pending_submission(&cid));
        assert_eq!(
            state.lookup_order_symbol(VENUE_ORDER_ID).as_deref(),
            Some("BTC/USDT")
        );
        assert!(
            state
                .emitted_trades
                .lock()
                .contains(&TradeId::new("T-RESTORED-1"))
        );

        if tracked {
            assert_eq!(
                state.lookup_identity(&cid).map(|id| id.quantity),
                Some(Quantity::from("2.0"))
            );
            assert_eq!(
                state.sent_prices(&cid).and_then(|p| p.price),
                Some(Price::from("26700.0"))
            );
            assert_eq!(state.previous_filled_qty(&cid), Some(Quantity::from("0.4")));
        } else {
            assert_eq!(
                order_qty_cache.load().get(VENUE_ORDER_ID).copied(),
                Some(dec!(2.0))
            );
        }

        execution(
            &sparse_frame(VENUE_ORDER_ID, "canceled", 0.4),
            &state,
            &emitter,
            &instruments,
            &truncated_id_map,
            &order_qty_cache,
            AccountId::from("KRAKEN-001"),
            UnixNanos::default(),
        );

        let events = drain(&mut rx);
        assert_eq!(events.len(), 1);
        assert_eq!(state.lookup_order_client_id(VENUE_ORDER_ID), None);
    }

    #[rstest]
    fn test_queried_initialized_order_marks_accepted_for_followup_amended_and_triggered() {
        let (emitter, mut rx) = emitter(true);
        let cid = ClientOrderId::new("O-PENDING-STOP");
        let state = submitted_state(cid);
        let owner = inferred_owner(&state, cid);
        let report = queried_open_report(VENUE_ORDER_ID, cid, OrderStatus::Initialized);

        emit_and_link_queried_open_order(
            report,
            owner,
            Vec::new(),
            &AHashSet::new(),
            &[],
            &state,
            &emitter,
            &instruments(),
            &Arc::new(AtomicMap::new()),
            &Arc::new(AtomicMap::new()),
            AccountId::from("KRAKEN-001"),
            UnixNanos::default(),
        )
        .unwrap();

        assert!(state.emitted_accepted.contains(&cid));
        let _ = drain(&mut rx);

        let amended = KrakenWsExecutionData {
            exec_type: KrakenExecType::Amended,
            order_id: VENUE_ORDER_ID.to_string(),
            order_status: Some(KrakenWsOrderStatus::New),
            symbol: Some("BTC/USDT".to_string()),
            order_qty: Some(dec!(2.0)),
            limit_price: Some(dec!(26650.0)),
            ..sparse_frame(VENUE_ORDER_ID, "new", 0.0)
        };
        dispatch(&amended, &state, &emitter);

        let triggered = KrakenWsExecutionData {
            exec_type: KrakenExecType::Status,
            order_id: VENUE_ORDER_ID.to_string(),
            order_status: Some(KrakenWsOrderStatus::Triggered),
            symbol: Some("BTC/USDT".to_string()),
            ..sparse_frame(VENUE_ORDER_ID, "new", 0.0)
        };
        dispatch(&triggered, &state, &emitter);

        let events = drain(&mut rx);
        assert_eq!(events.len(), 2);
        assert!(matches!(
            &events[0],
            ExecutionEvent::Order(OrderEventAny::Updated(e))
                if e.client_order_id == cid && e.quantity == Quantity::from("2.0")
        ));
        assert!(matches!(
            &events[1],
            ExecutionEvent::Order(OrderEventAny::Triggered(e))
                if e.client_order_id == cid
                    && e.venue_order_id == Some(VenueOrderId::new(VENUE_ORDER_ID))
        ));
    }

    #[rstest]
    fn test_queried_open_order_does_not_double_count_known_trade_after_dedup_eviction() {
        let (emitter, mut rx) = emitter(true);
        let cid = ClientOrderId::new("O-LONG-LIVED");
        let state = submitted_state(cid);
        assert!(state.bind_pending_submission(VENUE_ORDER_ID, cid));
        state.insert_accepted(cid);
        state.record_filled_qty(cid, Quantity::from("0.4"));

        // T-1 was already applied in cache (known_trade_ids) and counted in order_filled_qty,
        // but evicted from emitted_trades FIFO while the order remained open.
        let known_trade_ids: AHashSet<TradeId> = [TradeId::new("T-1")].into_iter().collect();
        let make_fill = |trade_id: &str, qty: &str| {
            FillReport::new(
                AccountId::from("KRAKEN-001"),
                InstrumentId::from("BTC/USDT.KRAKEN"),
                VenueOrderId::new(VENUE_ORDER_ID),
                TradeId::new(trade_id),
                OrderSide::Sell,
                Quantity::from(qty),
                Price::from("26599.9"),
                Money::from("1.0 USDT"),
                LiquiditySide::Maker,
                Some(cid),
                None,
                UnixNanos::default(),
                UnixNanos::default(),
                None,
            )
        };

        let mut report = queried_open_report(VENUE_ORDER_ID, cid, OrderStatus::Accepted);
        report.quantity = Quantity::from("1.0");
        report.filled_qty = Quantity::from("0.7");

        emit_and_link_queried_open_order(
            report,
            QueriedOrderOwner::Known(cid),
            vec![make_fill("T-1", "0.4"), make_fill("T-2", "0.3")],
            &known_trade_ids,
            &[],
            &state,
            &emitter,
            &instruments(),
            &Arc::new(AtomicMap::new()),
            &Arc::new(AtomicMap::new()),
            AccountId::from("KRAKEN-001"),
            UnixNanos::default(),
        )
        .unwrap();

        assert_eq!(state.previous_filled_qty(&cid), Some(Quantity::from("0.7")));
        {
            let emitted = state.emitted_trades.lock();
            assert!(emitted.contains(&TradeId::new("T-1")));
            assert!(emitted.contains(&TradeId::new("T-2")));
        }
        let _ = drain(&mut rx);
    }

    #[rstest]
    fn test_queried_inferred_none_generation_skips_rejected_and_replaced_orders() {
        let (emitter, mut rx) = emitter(true);
        let cid = ClientOrderId::new("O-REJECTED-NONE-GEN");
        let state = submitted_state(cid);
        assert!(state.reject_pending_submission(&cid, |_| {}));

        let ungen_owner = QueriedOrderOwner::Inferred {
            client_order_id: cid,
            pending_generation: None,
        };
        emit_and_link_queried_open_order(
            queried_open_report(VENUE_ORDER_ID, cid, OrderStatus::Accepted),
            ungen_owner,
            Vec::new(),
            &AHashSet::new(),
            &[],
            &state,
            &emitter,
            &instruments(),
            &Arc::new(AtomicMap::new()),
            &Arc::new(AtomicMap::new()),
            AccountId::from("KRAKEN-001"),
            UnixNanos::default(),
        )
        .unwrap();
        assert!(drain(&mut rx).is_empty());

        // Replacement creates a new pending submission: stale pending_generation=None must still skip
        register_submitted(&state, cid);
        emit_and_link_queried_open_order(
            queried_open_report(VENUE_ORDER_ID, cid, OrderStatus::Accepted),
            ungen_owner,
            Vec::new(),
            &AHashSet::new(),
            &[],
            &state,
            &emitter,
            &instruments(),
            &Arc::new(AtomicMap::new()),
            &Arc::new(AtomicMap::new()),
            AccountId::from("KRAKEN-001"),
            UnixNanos::default(),
        )
        .unwrap();
        assert!(drain(&mut rx).is_empty());
        assert!(state.is_pending_submission(&cid));
    }

    #[rstest]
    fn test_bind_restored_open_orders_untracked_does_not_overraise_when_fills_incomplete() {
        let (emitter, mut rx) = emitter(true);
        let cid = ClientOrderId::new("O-QUOTE-INCOMPLETE");
        let state = WsDispatchState::new();
        state.record_pending_submission(cid);
        state.mark_restored_order(cid);
        let instruments = instruments();
        let truncated_id_map = Arc::new(AtomicMap::new());
        let order_qty_cache = Arc::new(AtomicMap::new());

        let mut report = queried_open_report(VENUE_ORDER_ID, cid, OrderStatus::PartiallyFilled);
        report.quantity = Quantity::from("1.0");
        report.filled_qty = Quantity::from("0.7");
        let fill_1 = FillReport::new(
            AccountId::from("KRAKEN-001"),
            InstrumentId::from("BTC/USDT.KRAKEN"),
            VenueOrderId::new(VENUE_ORDER_ID),
            TradeId::new("T-PART-1"),
            OrderSide::Sell,
            Quantity::from("0.4"),
            Price::from("26700.0"),
            Money::from("1.0 USDT"),
            LiquiditySide::Maker,
            Some(cid),
            None,
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        );

        bind_restored_open_orders(
            &[report],
            &[fill_1],
            &state,
            &emitter,
            &instruments,
            &truncated_id_map,
            &order_qty_cache,
            AccountId::from("KRAKEN-001"),
            UnixNanos::default(),
        );

        let shape = state.spot_order_shape(VENUE_ORDER_ID).unwrap();
        assert_eq!(shape.retained.filled_qty(), dec!(0.4));

        // When the missing trade T-PART-2 (0.3) arrives on WS, cumulative becomes 0.7 (not 1.0 Filled)
        let trade_2 = KrakenWsExecutionData {
            exec_type: KrakenExecType::Trade,
            order_id: VENUE_ORDER_ID.to_string(),
            order_status: Some(KrakenWsOrderStatus::PartiallyFilled),
            symbol: Some("BTC/USDT".to_string()),
            side: Some(crate::common::enums::KrakenOrderSide::Sell),
            exec_id: Some("T-PART-2".to_string()),
            last_qty: Some(dec!(0.3)),
            last_price: Some(dec!(26700.0)),
            cum_qty: Some(dec!(0.7)),
            avg_price: Some(dec!(26700.0)),
            ..sparse_frame(VENUE_ORDER_ID, "new", 0.7)
        };
        execution(
            &trade_2,
            &state,
            &emitter,
            &instruments,
            &truncated_id_map,
            &order_qty_cache,
            AccountId::from("KRAKEN-001"),
            UnixNanos::default(),
        );

        let events = drain(&mut rx);
        assert_eq!(events.len(), 1);
        match &events[0] {
            ExecutionEvent::Report(ExecutionReport::OrderWithFills(report, fills)) => {
                assert_eq!(report.client_order_id, Some(cid));
                assert_eq!(report.order_status, OrderStatus::PartiallyFilled);
                assert_eq!(report.filled_qty, Quantity::from("0.7"));
                assert_eq!(fills.len(), 1);
                assert_eq!(fills[0].trade_id, TradeId::new("T-PART-2"));
            }
            other => panic!("expected OrderWithFills, was {other:?}"),
        }
        assert_eq!(state.lookup_order_client_id(VENUE_ORDER_ID), Some(cid));
    }

    #[rstest]
    fn test_duplicate_completing_trade_on_unlinked_external_order_records_closed_for_trailing_filled()
     {
        let (emitter, mut rx) = emitter(true);
        let state = WsDispatchState::new();
        let instruments = instruments();
        let truncated_id_map = Arc::new(AtomicMap::new());
        let order_qty_cache = Arc::new(AtomicMap::new());

        let pending_new = KrakenWsExecutionData {
            exec_type: KrakenExecType::PendingNew,
            order_id: VENUE_ORDER_ID.to_string(),
            order_status: Some(KrakenWsOrderStatus::PendingNew),
            symbol: Some("BTC/USDT".to_string()),
            side: Some(crate::common::enums::KrakenOrderSide::Sell),
            order_type: Some(KrakenOrderType::Limit),
            order_qty: Some(dec!(1.0)),
            limit_price: Some(dec!(26599.9)),
            ..sparse_frame(VENUE_ORDER_ID, "pending_new", 0.0)
        };
        execution(
            &pending_new,
            &state,
            &emitter,
            &instruments,
            &truncated_id_map,
            &order_qty_cache,
            AccountId::from("KRAKEN-001"),
            UnixNanos::default(),
        );
        let _ = drain(&mut rx);

        // Simulate REST having already filled + recorded T-EXT-1 into the shape and emitted_trades
        assert!(!state.check_and_insert_trade(TradeId::new("T-EXT-1")));
        let mut shape = state.spot_order_shape(VENUE_ORDER_ID).unwrap();
        shape.retained.raise_filled(dec!(1.0), Some(dec!(26599.9)));
        state.store_spot_order_shape(VENUE_ORDER_ID, shape);

        let dup_trade = KrakenWsExecutionData {
            exec_type: KrakenExecType::Trade,
            order_id: VENUE_ORDER_ID.to_string(),
            order_status: Some(KrakenWsOrderStatus::Filled),
            symbol: Some("BTC/USDT".to_string()),
            side: Some(crate::common::enums::KrakenOrderSide::Sell),
            exec_id: Some("T-EXT-1".to_string()),
            last_qty: Some(dec!(1.0)),
            last_price: Some(dec!(26599.9)),
            cum_qty: Some(dec!(1.0)),
            avg_price: Some(dec!(26599.9)),
            ..sparse_frame(VENUE_ORDER_ID, "filled", 1.0)
        };
        execution(
            &dup_trade,
            &state,
            &emitter,
            &instruments,
            &truncated_id_map,
            &order_qty_cache,
            AccountId::from("KRAKEN-001"),
            UnixNanos::default(),
        );
        assert!(drain(&mut rx).is_empty());
        assert_eq!(
            state.lookup_closed_order(VENUE_ORDER_ID),
            Some(SpotOrderOwner::External)
        );

        // Trailing sparse Filled frame must hit Closed and neither emit a malformed report nor defer
        let trailing_filled = sparse_frame(VENUE_ORDER_ID, "filled", 1.0);
        execution(
            &trailing_filled,
            &state,
            &emitter,
            &instruments,
            &truncated_id_map,
            &order_qty_cache,
            AccountId::from("KRAKEN-001"),
            UnixNanos::default(),
        );
        assert!(drain(&mut rx).is_empty());
        assert!(state.deferred_spot_executions.lock().is_empty());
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
