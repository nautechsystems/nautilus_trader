// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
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

use std::{
    collections::{BTreeSet, hash_map::Entry},
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use ahash::{AHashMap, AHashSet};
use anyhow::Context;
use futures_util::{StreamExt, stream};
use nautilus_common::{
    live::dst::time,
    messages::{
        ExecutionReport,
        execution::{GenerateFillReports, GenerateOrderStatusReport},
    },
};
use nautilus_core::{UUID4, UnixNanos, time::get_atomic_clock_realtime};
use nautilus_execution::reconciliation::{
    inferred_reconciliation_trade_ids, is_inferred_reconciliation_trade_id_format,
};
use nautilus_live::{ExecutionClientCore, ExecutionEventEmitter};
use nautilus_model::{
    enums::{OrderSide, OrderStatus},
    events::{OrderEventAny, OrderFilled},
    identifiers::{AccountId, ClientOrderId, InstrumentId, TradeId, TraderId, VenueOrderId},
    instruments::{Instrument, InstrumentAny},
    orders::{Order, OrderAny},
    reports::{FillReport, OrderStatusReport},
};
use rust_decimal::Decimal;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use super::{
    LOG_TARGET, LighterExecutionClient, TERMINAL_SHUTDOWN_TIMEOUT,
    probes::{
        ACKED_ORDER_LOOKUP_DELAY, ACKED_ORDER_PROBE_ATTEMPTS, AckedOrderProbeContext,
        dispatch_deferred_order, flush_order_terminal, recover_terminal_modify,
    },
    reports::{
        OrderReportSweep, collect_fill_reports, defer_reconciled_fill, restore_reconciled_order,
    },
    stream::{
        dispatch_lighter_order, dispatch_owned_trade, dispatch_tracked_order_event,
        ensure_fill_triggered, refresh_held_terminal, revalidate_unowned_report_cloid,
    },
};
use crate::{
    common::{
        credential::{Credential, scrub_auth},
        enums::LighterOrderStatus,
        symbol::MarketRegistry,
    },
    http::{
        client::LIGHTER_REST_PAGE_SIZE,
        models::{LighterOrder, LighterTrade},
        query::{LighterSortDirection, LighterTradeSortBy, LighterTradesQuery},
    },
    signing::auth_token::build_auth_token_for,
    websocket::{
        dispatch::{
            DeferredOrderEvents, LIGHTER_INSTRUMENT_CACHE, MAX_RECONCILIATION_PAGES,
            ObservedChildFill, OrderIdentity, OrderReportLookup, PendingSendTx, PendingTerminal,
            UnownedOrder, WsDispatchState, collect_order,
        },
        parse::{
            ParsedOrderEvent, parse_lighter_order_updated, parse_ws_fill_report,
            parse_ws_order_status_report,
        },
    },
};

pub(super) const TERMINAL_FILL_DELAY: Duration = Duration::from_secs(2);

pub(super) const TERMINAL_RECOVERY_TIMEOUT: Duration = Duration::from_secs(2);

impl LighterExecutionClient {
    pub(super) fn child_probe_context(&self) -> Option<AckedOrderProbeContext> {
        let credential = self.credential.as_ref()?;
        self.fanout_dispatch_context(credential)
            .ok()
            .map(|context| context.probe_context())
    }

    pub(super) fn bind_order_report_child(&self, cmd: &GenerateOrderStatusReport) {
        let cache = self.core.cache();
        let cloid = cmd
            .venue_order_id
            .as_ref()
            .and_then(|venue| cache.client_order_id(venue))
            .or(cmd.client_order_id.as_ref());

        if let Some(order) = cloid.and_then(|id| cache.order(id)) {
            bind_cached_child_order(&self.dispatch, &order, self.core.account_id);
        }
    }
}

pub(super) fn bind_cached_child_order(
    dispatch: &WsDispatchState,
    order: &OrderAny,
    account_id: AccountId,
) {
    if order.parent_order_id().is_some()
        && order.account_id() == Some(account_id)
        && !order.strategy_id().is_external()
        && let Some(venue_order_id) = order.venue_order_id()
        && let Some(identity) = dispatch.order_identities.get(&order.client_order_id())
        && identity.instrument_id == order.instrument_id()
        && identity.strategy_id == order.strategy_id()
        && identity.venue_order_id().is_none()
        && identity.child_fill_baseline().is_some()
    {
        identity.bind_confirmed_venue_order_id(venue_order_id);
    }
}

pub(super) fn spawn_child_recoveries(context: &AckedOrderProbeContext) {
    let candidates = context
        .dispatch
        .order_events
        .lock()
        .iter()
        .filter_map(|(cloid, deferred)| {
            (!deferred.fills.is_empty()
                || context
                    .dispatch
                    .order_identity(cloid)
                    .is_some_and(|identity| identity.child_fill_evidence_pending(deferred)))
            .then_some(*cloid)
        })
        .collect::<Vec<_>>();

    for cloid in candidates {
        spawn_child_recovery(cloid, Decimal::ZERO, context);
    }
}

pub(super) fn request_child_report_recoveries(
    core: &ExecutionClientCore,
    context: &AckedOrderProbeContext,
    sweep: &OrderReportSweep,
    fills: Option<&[FillReport]>,
) {
    for (index, report, _) in &sweep.orders {
        if !core
            .cache()
            .client_order_id(&report.venue_order_id)
            .is_some_and(|cloid| context.dispatch.has_pending_modify(cloid))
        {
            restore_reconciled_order(
                core,
                &context.dispatch,
                report.venue_order_id,
                *index,
                report.order_status.is_closed(),
            );
        }

        if !report.filled_qty.is_zero() {
            context.dispatch.record_child_fill_evidence(
                *index,
                report.venue_order_id,
                report.instrument_id,
                ObservedChildFill::Order(report.filled_qty.as_decimal()),
            );
        }
    }

    if let Some(fills) = fills {
        for fill in fills {
            defer_reconciled_fill(core, &context.dispatch, fill, None);
        }
    }

    for (_, report, _) in &sweep.orders {
        request_child_recovery(core, context, report);
    }
}

pub(super) fn request_child_recovery(
    core: &ExecutionClientCore,
    context: &AckedOrderProbeContext,
    report: &OrderStatusReport,
) {
    let cache = core.cache();

    let Some(cloid) = cache.client_order_id(&report.venue_order_id).copied() else {
        return;
    };

    let Some(order) = cache.order(&cloid) else {
        return;
    };

    if order.parent_order_id().is_some()
        && !order.is_closed()
        && (report.order_status.is_closed() || report.filled_qty != order.filled_qty())
    {
        spawn_child_recovery(cloid, report.filled_qty.as_decimal(), context);
    }
}

pub(super) fn spawn_child_recovery(
    cloid: ClientOrderId,
    reported_filled_qty: Decimal,
    context: &AckedOrderProbeContext,
) {
    let epoch = context.connection_epoch.load(Ordering::Acquire);

    {
        let mut events = context.dispatch.order_events.lock();

        let Some(identity) = context.dispatch.order_identity(&cloid) else {
            return;
        };

        if identity.child_fill_baseline().is_none()
            || identity.has_inferred_fills()
            || identity.has_child_publication()
        {
            return;
        }

        let deferred = events.entry(cloid).or_default();
        deferred.record_child_recovery_fills(ObservedChildFill::Order(reported_filled_qty));

        if deferred.recovery_epoch == Some(epoch) || context.dispatch.has_pending_modify(&cloid) {
            return;
        }

        deferred.recovery_epoch = Some(epoch);
    }

    if let Err(e) = context
        .pending_tasks
        .spawn(run_child_recovery(cloid, epoch, context.clone()))
    {
        if let Some(deferred) = context.dispatch.order_events.lock().get_mut(&cloid) {
            deferred.recovery_epoch = None;
        }

        log::debug!(target: LOG_TARGET, "Skipping Lighter child recovery during shutdown: {e}");
    }
}

async fn run_child_recovery(cloid: ClientOrderId, epoch: u64, context: AckedOrderProbeContext) {
    for attempt in 0..ACKED_ORDER_PROBE_ATTEMPTS {
        if context.connection_epoch.load(Ordering::Acquire) != epoch {
            break;
        }

        let result = tokio::select! {
            biased;
            () = context.cancellation_token.cancelled() => break,
            result = recover_child_order(cloid, epoch, &context) => result,
        };

        match result {
            Ok(true) => break,
            Ok(false) => {}
            Err(e) => log::warn!(
                target: LOG_TARGET, "Lighter child recovery unavailable for {cloid}: {}",
                scrub_auth(&format!("{e:#}"))
            ),
        }

        if attempt + 1 < ACKED_ORDER_PROBE_ATTEMPTS {
            tokio::select! {
                biased;
                () = context.cancellation_token.cancelled() => break,
                () = time::sleep(ACKED_ORDER_LOOKUP_DELAY) => {},
            }
        }
    }

    let mut events = context.dispatch.order_events.lock();
    if let Some(deferred) = events.get_mut(&cloid)
        && deferred.recovery_epoch == Some(epoch)
    {
        deferred.recovery_epoch = None;
    }
}

pub(super) async fn recover_child_order(
    cloid: ClientOrderId,
    epoch: u64,
    context: &AckedOrderProbeContext,
) -> anyhow::Result<bool> {
    let Some(identity) = context.dispatch.order_identity(&cloid) else {
        return Ok(true);
    };

    if context.dispatch.has_pending_modify(&cloid)
        || identity.has_inferred_fills()
        || identity.has_child_publication()
    {
        return Ok(true);
    }

    let Some(venue_order_id) = identity.venue_order_id() else {
        return Ok(false);
    };

    let lookup = OrderReportLookup::new(
        &context.registry,
        &context.dispatch,
        Some(identity.instrument_id),
        Some(&cloid),
        Some(&venue_order_id),
    )?;

    let Some(order) = collect_order(
        &context.http_client,
        &context.registry,
        &context.credential,
        &lookup,
    )
    .await?
    else {
        return Ok(false);
    };

    anyhow::ensure!(
        order_matches_identity(
            &order,
            identity.instrument_id,
            identity.venue_order_id(),
            &context.registry,
            &context.credential
        ),
        "Lighter child recovery ownership mismatch"
    );

    let instrument = {
        let mut events = context.dispatch.order_events.lock();

        if child_recovery_invalidated(epoch, context, &identity) {
            return Ok(true);
        }

        let deferred = events.entry(cloid).or_default();
        deferred.record_child_recovery_fills(ObservedChildFill::Order(order.filled_base_amount));

        if context.dispatch.has_pending_modify(&cloid) {
            return Ok(true);
        }

        let instrument = LIGHTER_INSTRUMENT_CACHE
            .get(&identity.instrument_id)
            .context("missing child recovery instrument")?
            .value()
            .clone();
        let report = parse_ws_order_status_report(
            &order,
            &instrument,
            context.account_id,
            context.clock.get_time_ns(),
        )?;

        if !report.order_status.is_closed() {
            return Ok(false);
        }

        if order.status != LighterOrderStatus::Filled
            && identity.filled_qty().is_zero()
            && !deferred.child_recovery_has_fills()
        {
            return Ok(apply_child_recovery(
                cloid,
                epoch,
                context,
                &identity,
                &order,
                Vec::new(),
                &mut events,
            ));
        }

        instrument
    };

    let instrument_id = instrument.id();
    let mut instruments = AHashMap::from([(instrument_id, instrument)]);

    let command = GenerateFillReports::new(
        UUID4::new(),
        context.clock.get_time_ns(),
        Some(instrument_id),
        Some(venue_order_id),
        None,
        None,
        None,
        None,
        None,
    );

    let sweep = collect_fill_reports(
        &context.http_client,
        None,
        None,
        None,
        &context.registry,
        &context.dispatch,
        &context.credential,
        context.account_id,
        context.clock,
        &command,
        &mut instruments,
        &mut BTreeSet::new(),
        Some(order.order_index),
        None,
        false,
    )
    .await?;

    let mut events = context.dispatch.order_events.lock();
    Ok(apply_child_recovery(
        cloid,
        epoch,
        context,
        &identity,
        &order,
        sweep.reports,
        &mut events,
    ))
}

fn apply_child_recovery(
    cloid: ClientOrderId,
    epoch: u64,
    context: &AckedOrderProbeContext,
    identity: &OrderIdentity,
    order: &LighterOrder,
    fills: Vec<FillReport>,
    events: &mut AHashMap<ClientOrderId, DeferredOrderEvents>,
) -> bool {
    if child_recovery_invalidated(epoch, context, identity)
        || context.dispatch.has_pending_modify(&cloid)
    {
        return true;
    }

    let deferred = events.entry(cloid).or_default();

    // A stale zero-fill terminal must not replace a row with known fills
    if !order.filled_base_amount.is_zero() || !deferred.child_recovery_has_fills() {
        deferred.store_order(order);
    }

    let venue_order_id = VenueOrderId::new(&order.order_id);
    for fill in fills {
        if fill.venue_order_id != venue_order_id {
            continue;
        }

        if let Some(fill) =
            child_fill_from_report(&fill, cloid, identity, context.emitter.trader_id())
        {
            context.dispatch.defer_fill(deferred, fill);
        }
    }

    publish_child_recovery(cloid, events, &context.dispatch, &context.emitter);
    identity.has_child_publication()
}

fn child_recovery_invalidated(
    epoch: u64,
    context: &AckedOrderProbeContext,
    identity: &OrderIdentity,
) -> bool {
    context.connection_epoch.load(Ordering::Acquire) != epoch
        || identity.has_inferred_fills()
        || identity.has_child_publication()
}

pub(super) fn child_fill_from_report(
    report: &FillReport,
    cloid: ClientOrderId,
    identity: &OrderIdentity,
    trader_id: TraderId,
) -> Option<OrderFilled> {
    if !identity.matches_venue_order_id(report.venue_order_id)
        || identity.instrument_id != report.instrument_id
    {
        return None;
    }

    let instrument = LIGHTER_INSTRUMENT_CACHE.get(&identity.instrument_id)?;

    Some(OrderFilled::new(
        trader_id,
        identity.strategy_id,
        identity.instrument_id,
        cloid,
        report.venue_order_id,
        report.account_id,
        report.trade_id,
        report.order_side,
        identity.order_type,
        report.last_qty,
        report.last_px,
        instrument.quote_currency(),
        report.liquidity_side,
        UUID4::new(),
        report.ts_event,
        report.ts_init,
        false,
        None,
        Some(report.commission),
        None,
        None,
    ))
}

pub(super) fn publish_child_recovery(
    cloid: ClientOrderId,
    events: &mut AHashMap<ClientOrderId, DeferredOrderEvents>,
    dispatch: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
) {
    let Some(identity) = dispatch.order_identity(&cloid) else {
        return;
    };

    if dispatch.position_modify_pending(&identity, None) {
        return;
    }

    let Some((ids, children)) = collect_child_recoveries(&identity, events, dispatch, emitter)
    else {
        return;
    };

    let mut fills = Vec::new();
    let mut terminals = Vec::new();

    for id in ids {
        let Some(mut deferred) = events.remove(&id) else {
            continue;
        };

        fills.extend(deferred.fills.drain(..).map(|fill| {
            let sequence = deferred.fill_sequence.remove(&fill.trade_id).unwrap_or(0);
            (fill, sequence)
        }));

        terminals.push((id, deferred));
    }

    publish_child_updates(&children, &terminals, emitter);

    fills.sort_by_key(|(fill, sequence)| (fill.ts_event, *sequence));

    for (fill, _) in fills {
        if dispatch.mark_trade_seen(fill.trade_id) {
            dispatch_lighter_fill(fill, emitter, dispatch, events);
        }
    }

    for child in children {
        let id = child.cloid;
        let bundle = ExecutionReport::OrderWithFills(Box::new(child.report.clone()), Vec::new());
        if let Err(e) = emitter.try_send_execution_report(bundle) {
            log::warn!(target: LOG_TARGET, "Lighter child report publication failed for {id}: {e}");

            let Some(index) = terminals.iter().position(|(cid, _)| *cid == id) else {
                continue;
            };

            let (_, deferred) = terminals.swap_remove(index);
            events.insert(id, deferred);

            continue;
        }

        dispatch.publish_child(id, &child.identity, &child.report, child.trade_ids);
    }

    for (id, deferred) in terminals {
        if dispatch
            .order_identity(&id)
            .is_some_and(|identity| identity.child_fill_baseline().is_none())
        {
            flush_order_terminal(id, deferred, dispatch, emitter, events);
        }
    }
}

struct ChildRecovery {
    cloid: ClientOrderId,
    identity: OrderIdentity,
    report: OrderStatusReport,
    trade_ids: Vec<TradeId>,
}

fn collect_child_recoveries(
    identity: &OrderIdentity,
    events: &AHashMap<ClientOrderId, DeferredOrderEvents>,
    dispatch: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
) -> Option<(Vec<ClientOrderId>, Vec<ChildRecovery>)> {
    let mut children = Vec::new();
    let mut ids = Vec::new();
    let mut pending: Vec<_> = events.iter().collect();
    pending.sort_unstable_by_key(|(id, _)| **id);

    for (id, deferred) in pending {
        let Some(other) = dispatch.order_identity(id) else {
            if seeded_child_blocks_position(dispatch, id, deferred, identity) {
                return None;
            }

            continue;
        };

        if other.strategy_id != identity.strategy_id
            || other.instrument_id != identity.instrument_id
        {
            continue;
        }

        if dispatch.has_pending_modify(id) {
            return None;
        }

        if other.child_fill_baseline().is_none() {
            ids.push(*id);
            continue;
        }

        if deferred.fills.is_empty()
            && deferred
                .order
                .as_ref()
                .is_none_or(|order| !order.status.is_terminal())
            && !other.child_fill_evidence_pending(deferred)
        {
            continue;
        }

        let report = child_recovery_report(*id, events, dispatch, emitter)?;
        let trade_ids = deferred.fills.iter().map(|fill| fill.trade_id).collect();
        children.push(ChildRecovery {
            cloid: *id,
            identity: other,
            report,
            trade_ids,
        });

        ids.push(*id);
    }

    Some((ids, children))
}

fn publish_child_updates(
    children: &[ChildRecovery],
    terminals: &[(ClientOrderId, DeferredOrderEvents)],
    emitter: &ExecutionEventEmitter,
) {
    for child in children {
        if child.trade_ids.is_empty() {
            continue;
        }

        let Some(order) = terminals
            .iter()
            .find(|(cid, _)| *cid == child.cloid)
            .and_then(|(_, deferred)| deferred.order.as_ref())
        else {
            continue;
        };

        let Some(instrument) = LIGHTER_INSTRUMENT_CACHE.get(&child.identity.instrument_id) else {
            continue;
        };

        if let Ok(updated) = parse_lighter_order_updated(
            order,
            &instrument,
            &child.identity,
            child.cloid,
            emitter.account_id(),
            emitter.trader_id(),
            child.report.ts_init,
            None,
        ) {
            emitter.send_order_event(OrderEventAny::Updated(updated));
        }
    }
}

pub(super) fn position_fills_pending(
    identity: &OrderIdentity,
    events: &AHashMap<ClientOrderId, DeferredOrderEvents>,
    dispatch: &WsDispatchState,
) -> bool {
    dispatch.position_modify_pending(identity, None)
        || position_deferred_fills_pending(identity, events, dispatch)
}

pub(super) fn position_deferred_fills_pending(
    identity: &OrderIdentity,
    events: &AHashMap<ClientOrderId, DeferredOrderEvents>,
    dispatch: &WsDispatchState,
) -> bool {
    events.iter().any(|(id, deferred)| {
        if let Some(other) = dispatch.order_identity(id) {
            other.strategy_id == identity.strategy_id
                && other.instrument_id == identity.instrument_id
                && (!deferred.fills.is_empty() || other.child_fill_evidence_pending(deferred))
        } else {
            seeded_child_blocks_position(dispatch, id, deferred, identity)
        }
    })
}

fn seeded_child_blocks_position(
    dispatch: &WsDispatchState,
    cloid: &ClientOrderId,
    deferred: &DeferredOrderEvents,
    identity: &OrderIdentity,
) -> bool {
    dispatch.seeded_child_order(cloid).is_some_and(|order| {
        order.strategy_id() == identity.strategy_id
            && order.instrument_id() == identity.instrument_id
            && cached_child_evidence_pending(&order, deferred)
    })
}

pub(super) fn cached_child_evidence_pending(
    order: &OrderAny,
    deferred: &DeferredOrderEvents,
) -> bool {
    let Ok(inferred) = inferred_reconciliation_trade_ids(order) else {
        return deferred.child_recovery_has_fills();
    };

    let trade_ids = order.trade_ids();

    let inferred_qty = order
        .events()
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) if inferred.contains(&fill.trade_id) => {
                Some(fill.last_qty.as_decimal())
            }
            _ => None,
        })
        .sum::<Decimal>();

    deferred.child_fill_evidence_pending(order.filled_qty().as_decimal() - inferred_qty, |id| {
        trade_ids.contains(&id) && !inferred.contains(id)
    })
}

fn child_recovery_report(
    cloid: ClientOrderId,
    events: &AHashMap<ClientOrderId, DeferredOrderEvents>,
    dispatch: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
) -> Option<OrderStatusReport> {
    let identity = dispatch.order_identity(&cloid)?;
    if identity.has_child_publication() || identity.has_inferred_fills() {
        return None;
    }

    let baseline = identity.child_fill_baseline()?;
    let deferred = events.get(&cloid)?;
    let order = deferred.order.as_ref()?;
    if !identity.matches_venue_order_id(VenueOrderId::new(&order.order_id)) {
        return None;
    }

    let instrument = LIGHTER_INSTRUMENT_CACHE.get(&identity.instrument_id)?;
    let report = parse_ws_order_status_report(
        order,
        &instrument,
        emitter.account_id(),
        get_atomic_clock_realtime().get_time_ns(),
    )
    .ok()?;
    let report = dispatch.translate_order_cloid(dispatch.apply_order_contingencies(order, report));
    if !report.order_status.is_closed() || report.filled_qty > report.quantity {
        return None;
    }

    let mut total = baseline.quantity.as_decimal();

    for fill in &deferred.fills {
        if baseline.trade_ids.contains(&fill.trade_id) {
            continue;
        }

        if fill.venue_order_id != report.venue_order_id
            || fill.instrument_id != report.instrument_id
            || fill.account_id != report.account_id
            || Some(fill.order_side) != report.order_side
            || fill.commission.is_none()
        {
            return None;
        }

        total += fill.last_qty.as_decimal();
    }

    (total == report.filled_qty.as_decimal()
        && !deferred.child_fill_evidence_pending(total, |id| {
            baseline.trade_ids.contains(id) || deferred.fill_sequence.contains_key(id)
        }))
    .then_some(report)
}

pub(super) fn on_applied_fill(
    core: &ExecutionClientCore,
    dispatch: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    fill: &OrderFilled,
) {
    if fill.account_id != core.account_id || fill.trader_id != core.trader_id {
        return;
    }

    let Some(identity) = dispatch.order_identity(&fill.client_order_id) else {
        apply_unowned_fill_evidence(core, dispatch, emitter, fill);
        return;
    };

    if identity.strategy_id != fill.strategy_id || identity.instrument_id != fill.instrument_id {
        return;
    }

    let cache = core.cache();

    let Some(order) = cache.order(&fill.client_order_id) else {
        return;
    };

    if !order.is_duplicate_fill(fill) {
        return;
    }

    let mut events = dispatch.order_events.lock();

    if is_inferred_reconciliation_trade_id_format(&fill.trade_id) {
        identity.sync_fills(&order);
    }

    if identity.has_inferred_fills() {
        return;
    }

    dispatch.publish_fill(&identity, fill);
    identity.publication_pending(Some(&order));
    dispatch.mark_trade_reconciled(fill.trade_id);
    release_terminal(fill.client_order_id, false, dispatch, emitter, &events);

    if events.contains_key(&fill.client_order_id) && identity.child_fill_baseline().is_some() {
        publish_child_recovery(fill.client_order_id, &mut events, dispatch, emitter);
    }
}

fn apply_unowned_fill_evidence(
    core: &ExecutionClientCore,
    dispatch: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    fill: &OrderFilled,
) {
    let cache = core.cache();

    let Some(order) = cache.order(&fill.client_order_id).filter(|order| {
        order.venue_order_id() == Some(fill.venue_order_id) && order.is_duplicate_fill(fill)
    }) else {
        return;
    };

    let _events = dispatch.order_events.lock();
    let new_native = !is_inferred_reconciliation_trade_id_format(&fill.trade_id)
        && dispatch.mark_trade_reconciled(fill.trade_id).is_none();

    let key = (
        fill.venue_order_id,
        fill.instrument_id,
        Some(fill.order_side),
    );

    let mut orders = dispatch.unowned_orders.lock();
    if !orders.contains_key(&key) {
        orders.insert(key, UnownedOrder::default());
    }

    let state = orders.get_mut(&key).expect("unowned order state exists");
    state.booked_qty = order.filled_qty().as_decimal();

    if new_native {
        state.native_qty += fill.last_qty.as_decimal();
    }

    let covered_qty = state.native_qty.max(state.booked_qty);

    if let Some(mut status) = state
        .pending_status
        .take_if(|status| status.filled_qty.as_decimal() <= covered_qty)
    {
        revalidate_unowned_report_cloid(&mut status, dispatch);
        emitter.send_order_status_report(Arc::unwrap_or_clone(status));
    }
}

pub(super) fn dispatch_lighter_fill(
    filled: OrderFilled,
    emitter: &ExecutionEventEmitter,
    dispatch: &WsDispatchState,
    events: &AHashMap<ClientOrderId, DeferredOrderEvents>,
) {
    let cloid = filled.client_order_id;
    if let Some(identity) = dispatch.order_identity(&cloid)
        && !dispatch.publish_fill(&identity, &filled)
    {
        return;
    }

    ensure_fill_triggered(&filled, emitter, dispatch);

    match take_covered_terminal(cloid, false, dispatch, events) {
        Some((identity, terminal)) if terminal.order.status == LighterOrderStatus::Filled => {
            publish_terminal(cloid, terminal, &identity, dispatch, emitter);
            dispatch.preserve_closing_fill_publication(&identity, &filled);
            emitter.send_order_event(OrderEventAny::Filled(filled));
        }
        terminal => {
            emitter.send_order_event(OrderEventAny::Filled(filled));

            if let Some((identity, terminal)) = terminal {
                publish_terminal(cloid, terminal, &identity, dispatch, emitter);
            }
        }
    }
}

pub(super) fn defer_terminal(
    order: &LighterOrder,
    event: ParsedOrderEvent,
    identity: &OrderIdentity,
    cloid: ClientOrderId,
    dispatch: &WsDispatchState,
) -> Option<ParsedOrderEvent> {
    if !matches!(
        event,
        ParsedOrderEvent::Canceled(_) | ParsedOrderEvent::Expired(_)
    ) {
        return Some(event);
    }

    let mut pending = dispatch.terminals_pending.lock();
    if pending.contains_key(&cloid) {
        return None;
    }

    if order.filled_base_amount <= identity.filled_qty() {
        return Some(event);
    }

    pending.insert(
        cloid,
        PendingTerminal {
            order: order.clone(),
            event: Some(event),
            retry_at: time::Instant::now() + TERMINAL_FILL_DELAY,
            attempts: 0,
        },
    );

    None
}

pub(super) fn release_terminal(
    cloid: ClientOrderId,
    force: bool,
    dispatch: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    events: &AHashMap<ClientOrderId, DeferredOrderEvents>,
) {
    if let Some((identity, terminal)) = take_covered_terminal(cloid, force, dispatch, events) {
        publish_terminal(cloid, terminal, &identity, dispatch, emitter);
    }
}

fn take_covered_terminal(
    cloid: ClientOrderId,
    force: bool,
    dispatch: &WsDispatchState,
    events: &AHashMap<ClientOrderId, DeferredOrderEvents>,
) -> Option<(OrderIdentity, PendingTerminal)> {
    let identity = dispatch.order_identity(&cloid)?;
    let mut pending = dispatch.terminals_pending.lock();

    let Entry::Occupied(entry) = pending.entry(cloid) else {
        return None;
    };

    let terminal = entry.get();

    if (identity.child_fill_baseline().is_some() && !identity.has_inferred_fills())
        || dispatch.has_pending_modify(&cloid)
        || position_fills_pending(&identity, events, dispatch)
    {
        return None;
    }

    let covered = if terminal.requires_complete_fills() {
        identity.filled_qty_with_deferred(&[]) == Some(terminal.order.filled_base_amount)
    } else {
        force || identity.filled_qty() >= terminal.order.filled_base_amount
    };

    covered.then(|| (identity, entry.remove()))
}

fn publish_terminal(
    cloid: ClientOrderId,
    terminal: PendingTerminal,
    identity: &OrderIdentity,
    dispatch: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
) {
    let missing_qty = terminal.order.filled_base_amount - identity.filled_qty();
    if missing_qty > Decimal::ZERO {
        log::error!(
            target: LOG_TARGET, "Lighter terminal fill recovery exhausted for {cloid}, venue_order_id={}, missing quantity={missing_qty}; releasing terminal for reconciliation",
            terminal.order.order_id,
        );
    }

    match terminal.event {
        None => {
            dispatch_deferred_order(cloid, &terminal.order, dispatch, emitter);
        }
        Some(event) => dispatch_tracked_order_event(
            event,
            cloid,
            VenueOrderId::new(&terminal.order.order_id),
            identity,
            emitter.account_id(),
            emitter.trader_id(),
            emitter,
            dispatch,
            get_atomic_clock_realtime().get_time_ns(),
        ),
    }
}

pub(super) async fn run_terminal_recovery(
    context: AckedOrderProbeContext,
    producers_stopped: CancellationToken,
) {
    let mut interval = time::interval(Duration::from_millis(100));
    interval.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    let mut immediate = false;

    loop {
        tokio::select! {
            biased;
            () = context.cancellation_token.cancelled() => break,
            () = context.dispatch.terminals_recover.notified() => immediate = true,
            _ = interval.tick() => {},
        }

        tokio::select! {
            biased;
            () = context.cancellation_token.cancelled() => break,
            () = context.dispatch.terminals_recover.notified() => {
                immediate = true;
                continue;
            }
            () = recover_terminals(&context, immediate) => {},
        }
        immediate = false;
    }

    producers_stopped.cancelled().await;

    let drain = async {
        for _ in 0..ACKED_ORDER_PROBE_ATTEMPTS {
            recover_terminals(&context, true).await;

            if context.dispatch.terminals_pending.lock().is_empty() {
                break;
            }
        }
    };

    let _ = time::timeout(TERMINAL_SHUTDOWN_TIMEOUT, drain).await;
    let events = context.dispatch.order_events.lock();
    let mut remaining = context
        .dispatch
        .terminals_pending
        .lock()
        .keys()
        .copied()
        .collect::<Vec<_>>();

    remaining.sort_unstable();

    for cloid in remaining {
        release_terminal(cloid, true, &context.dispatch, &context.emitter, &events);
        warn_held_terminal(cloid, &context.dispatch, "at shutdown");
    }
}

enum TerminalRecovery {
    Fills { exhausted: bool },
    Modify(PendingSendTx),
}

async fn recover_terminals(context: &AckedOrderProbeContext, immediate: bool) {
    let now = time::Instant::now();
    let mut candidates = context
        .dispatch
        .terminals_pending
        .lock()
        .iter()
        .filter(|(_, terminal)| immediate || terminal.retry_at <= now)
        .map(|(cloid, terminal)| {
            (
                *cloid,
                terminal.order.clone(),
                TerminalRecovery::Fills {
                    exhausted: terminal.attempts >= ACKED_ORDER_PROBE_ATTEMPTS,
                },
            )
        })
        .collect::<Vec<_>>();

    candidates.sort_unstable_by_key(|(cloid, _, _)| *cloid);

    let modifies = context
        .dispatch
        .terminal_modify_recoveries(immediate, context.cancellation_token.is_cancelled())
        .into_iter()
        .filter_map(|(cloid, pending)| {
            let events = context.dispatch.order_events.lock();
            let order = events.get(&cloid)?.order.as_ref()?;
            order
                .status
                .is_terminal()
                .then(|| (cloid, order.clone(), TerminalRecovery::Modify(pending)))
        });

    stream::iter(candidates.into_iter().chain(modifies))
        .for_each_concurrent(4, |(cloid, order, recovery)| async move {
            let exhausted = match recovery {
                TerminalRecovery::Fills { exhausted } => exhausted,
                TerminalRecovery::Modify(pending) => {
                    if let Err(e) = recover_terminal_modify(&order, cloid, &pending, context).await
                    {
                        log::warn!(
                            target: LOG_TARGET, "Lighter terminal modify recovery failed for {cloid}: {}",
                            scrub_auth(&format!("{e:#}"))
                        );
                    }

                    return;
                }
            };

            {
                let events = context.dispatch.order_events.lock();
                release_terminal(
                    cloid,
                    exhausted,
                    &context.dispatch,
                    &context.emitter,
                    &events,
                );

                if exhausted {
                    return;
                }

                let mut pending = context.dispatch.terminals_pending.lock();

                let Some(terminal) = pending.get_mut(&cloid) else {
                    return;
                };

                terminal.attempts += 1;
            }

            if let Err(e) =
                recover_terminal_trades(order.market_index, order.order_index, cloid, context).await
            {
                log::warn!(
                    target: LOG_TARGET, "Lighter terminal trade lookup failed for {cloid}: {}",
                    scrub_auth(&format!("{e:#}"))
                );
            }

            let events = context.dispatch.order_events.lock();
            release_terminal(cloid, false, &context.dispatch, &context.emitter, &events);

            let exhausted = {
                let mut pending = context.dispatch.terminals_pending.lock();

                let Some(terminal) = pending.get_mut(&cloid) else {
                    return;
                };

                terminal.retry_at = time::Instant::now() + TERMINAL_FILL_DELAY;
                terminal.attempts >= ACKED_ORDER_PROBE_ATTEMPTS
            };

            if exhausted {
                release_terminal(cloid, true, &context.dispatch, &context.emitter, &events);
                warn_held_terminal(cloid, &context.dispatch, "after trade lookup retries");
            }
        })
        .await;
}

fn warn_held_terminal(cloid: ClientOrderId, dispatch: &WsDispatchState, stage: &str) {
    let pending = dispatch.terminals_pending.lock();
    if let Some(terminal) = pending.get(&cloid)
        && terminal.requires_complete_fills()
        && let Some(identity) = dispatch.order_identity(&cloid)
    {
        let expected = terminal.order.filled_base_amount;
        let accounted = identity.filled_qty_with_deferred(&[]);
        log::warn!(
            target: LOG_TARGET, "Lighter terminal held {stage} for {cloid}, venue_order_id={}, expected filled quantity={expected}, accounted real fill quantity={accounted:?}",
            terminal.order.order_id,
        );
    }
}

pub(super) async fn recover_terminal_reports(
    sweep: &OrderReportSweep,
    context: &AckedOrderProbeContext,
) {
    for (index, report, _) in &sweep.orders {
        let Some(cloid) = terminal_report_recovery_cloid(*index, report, context) else {
            continue;
        };

        let Some(market_index) = context.registry.market_index(&report.instrument_id) else {
            continue;
        };

        let result = async {
            let order_index = report
                .venue_order_id
                .as_str()
                .parse::<i64>()
                .context("invalid Lighter terminal order index")?;
            recover_terminal_trades(market_index, order_index, cloid, context).await
        }
        .await;

        if let Err(e) = result {
            log::warn!(
                target: LOG_TARGET, "Lighter terminal report recovery unavailable for {cloid}: {}",
                scrub_auth(&format!("{e:#}"))
            );
        }
    }
}

fn terminal_report_recovery_cloid(
    index: i64,
    report: &OrderStatusReport,
    context: &AckedOrderProbeContext,
) -> Option<ClientOrderId> {
    let filled = report.order_status == OrderStatus::Filled;
    if !filled
        && !matches!(
            report.order_status,
            OrderStatus::Canceled | OrderStatus::Expired
        )
    {
        return None;
    }

    if filled
        && !context.dispatch.restore_cached_order(
            report.venue_order_id,
            index,
            report.instrument_id,
        )
    {
        return None;
    }

    let cloid = context
        .dispatch
        .resolve_client_order_index_for_venue(index, report.venue_order_id)?;
    let identity = context.dispatch.order_identity(&cloid)?;
    if identity.child_fill_baseline().is_some() || identity.has_inferred_fills() {
        return None;
    }

    let held = identity.venue_order_id() == Some(report.venue_order_id)
        && context
            .dispatch
            .terminals_pending
            .lock()
            .contains_key(&cloid);

    if held {
        let events = context.dispatch.order_events.lock();
        release_terminal(cloid, false, &context.dispatch, &context.emitter, &events);
    }

    let accounted = identity.filled_qty();
    let needs_trades = if filled {
        report.filled_qty.as_decimal() > accounted
    } else {
        held && terminal_report_recovery_due(
            &context.dispatch,
            &cloid,
            report.venue_order_id,
            accounted,
        )
    };

    needs_trades.then_some(cloid)
}

pub(super) async fn recover_report_fills(
    order: &LighterOrder,
    context: &AckedOrderProbeContext,
    dispatch_unheld_terminal: bool,
) -> anyhow::Result<()> {
    if !order.status.is_terminal() {
        return Ok(());
    }

    let is_filled = order.status == LighterOrderStatus::Filled;
    let recover_unheld = is_filled || dispatch_unheld_terminal;

    let Some((venue, cloid, identity)) =
        resolve_report_fill_identity(order, context, recover_unheld)
    else {
        return Ok(());
    };

    if refresh_held_terminal_and_check_due(order, cloid, venue, &identity, context) {
        return recover_terminal_trades(order.market_index, order.order_index, cloid, context)
            .await;
    }

    if !recover_unheld || order.filled_base_amount <= identity.filled_qty() {
        return Ok(());
    }

    if is_filled && !identity.has_inferred_fills() {
        recover_terminal_trades(order.market_index, order.order_index, cloid, context).await?;
    } else if !is_filled && context.dispatch.order_identities.contains_key(&cloid) {
        dispatch_lighter_order(
            order,
            &context.dispatch,
            &context.emitter,
            &context.registry,
            context.account_id,
            Some(context.credential.account_index()),
            context.clock.get_time_ns(),
        );
    }

    Ok(())
}

fn resolve_report_fill_identity(
    order: &LighterOrder,
    context: &AckedOrderProbeContext,
    recover_unheld: bool,
) -> Option<(VenueOrderId, ClientOrderId, OrderIdentity)> {
    let venue = VenueOrderId::new(&order.order_id);
    let instrument_id = context.registry.instrument_id(order.market_index)?;

    if recover_unheld
        && !context
            .dispatch
            .restore_cached_order(venue, order.client_order_index, instrument_id)
    {
        return None;
    }

    let cloid = context
        .dispatch
        .resolve_client_order_index_for_venue(order.client_order_index, venue)?;
    let identity = context.dispatch.order_identity(&cloid)?;
    Some((venue, cloid, identity))
}

fn refresh_held_terminal_and_check_due(
    order: &LighterOrder,
    cloid: ClientOrderId,
    venue: VenueOrderId,
    identity: &OrderIdentity,
    context: &AckedOrderProbeContext,
) -> bool {
    if !terminal_matches_bound_order(order, identity, Some(venue), context) {
        return false;
    }

    if context
        .dispatch
        .terminals_pending
        .lock()
        .contains_key(&cloid)
    {
        let events = context.dispatch.order_events.lock();
        let refreshed = context
            .dispatch
            .terminals_pending
            .lock()
            .get_mut(&cloid)
            .is_some_and(|terminal| refresh_held_terminal(terminal, order));

        if refreshed {
            release_terminal(cloid, false, &context.dispatch, &context.emitter, &events);
        }
    }

    terminal_report_recovery_due(&context.dispatch, &cloid, venue, identity.filled_qty())
}

fn terminal_report_recovery_due(
    dispatch: &WsDispatchState,
    cloid: &ClientOrderId,
    venue: VenueOrderId,
    accounted: Decimal,
) -> bool {
    dispatch
        .terminals_pending
        .lock()
        .get(cloid)
        .is_some_and(|terminal| {
            terminal.requires_complete_fills()
                && terminal.attempts >= ACKED_ORDER_PROBE_ATTEMPTS
                && terminal.order.order_id == venue.as_str()
                && terminal.order.filled_base_amount > accounted
        })
}

pub(super) fn record_child_order_fills(
    dispatch: &WsDispatchState,
    registry: &MarketRegistry,
    credential: &Credential,
    order: &LighterOrder,
) {
    if order.filled_base_amount <= Decimal::ZERO
        || order.owner_account_index != credential.account_index()
    {
        return;
    }

    if let Some(instrument_id) = registry.instrument_id(order.market_index) {
        dispatch.record_child_fill_evidence(
            order.client_order_index,
            VenueOrderId::new(&order.order_id),
            instrument_id,
            ObservedChildFill::Order(order.filled_base_amount),
        );
    }
}

pub(super) fn terminal_matches_bound_order(
    order: &LighterOrder,
    identity: &OrderIdentity,
    venue_order_id: Option<VenueOrderId>,
    context: &AckedOrderProbeContext,
) -> bool {
    order.order_id.parse::<i64>().ok() == Some(order.order_index)
        && identity.venue_order_id() == venue_order_id
        && order_matches_identity(
            order,
            identity.instrument_id,
            venue_order_id,
            &context.registry,
            &context.credential,
        )
}

pub(super) fn order_matches_identity(
    order: &LighterOrder,
    instrument_id: InstrumentId,
    venue_order_id: Option<VenueOrderId>,
    registry: &MarketRegistry,
    credential: &Credential,
) -> bool {
    order.owner_account_index == credential.account_index()
        && registry.instrument_id(order.market_index) == Some(instrument_id)
        && venue_order_id == Some(VenueOrderId::new(&order.order_id))
}

pub(super) fn record_observed_order_version(
    order: &LighterOrder,
    dispatch: &WsDispatchState,
    registry: &MarketRegistry,
    credential: &Credential,
) {
    if order.order_version.is_some_and(|version| version != 0)
        && order.owner_account_index == credential.account_index()
        && order.status != LighterOrderStatus::Unknown
        && let Some(instrument_id) = registry.instrument_id(order.market_index)
    {
        dispatch.record_order_version(
            order.client_order_index,
            VenueOrderId::new(&order.order_id),
            instrument_id,
            order.order_version,
        );
    }
}

pub(super) async fn recover_terminal_trades(
    market_index: i64,
    order_index: i64,
    cloid: ClientOrderId,
    context: &AckedOrderProbeContext,
) -> anyhow::Result<()> {
    let trades = time::timeout(
        TERMINAL_RECOVERY_TIMEOUT,
        collect_order_trades(market_index, order_index, context),
    )
    .await
    .context("Lighter terminal trade lookup timed out")??;
    let venue_order_id = VenueOrderId::new(order_index.to_string());
    dispatch_terminal_trades(&trades, cloid, venue_order_id, context);
    Ok(())
}

pub(super) async fn collect_order_trades(
    market_index: i64,
    order_index: i64,
    context: &AckedOrderProbeContext,
) -> anyhow::Result<Vec<LighterTrade>> {
    let auth = build_auth_token_for(&context.credential)?;

    let mut query = Zeroizing::new(LighterTradesQuery {
        auth: Some(auth),
        market_id: Some(market_index),
        account_index: Some(context.credential.account_index()),
        order_index: Some(order_index),
        sort_by: LighterTradeSortBy::Timestamp,
        sort_dir: Some(LighterSortDirection::Desc),
        limit: LIGHTER_REST_PAGE_SIZE,
        ..Default::default()
    });

    let mut cursors = AHashSet::new();
    let mut trades = Vec::new();

    for page in 0..MAX_RECONCILIATION_PAGES {
        let response = context.http_client.get_trades(&query).await?;
        for trade in response.trades {
            let account = context.credential.account_index();
            anyhow::ensure!(
                trade.market_id == market_index
                    && ((trade.bid_account_id == account && trade.bid_id == order_index)
                        || (trade.ask_account_id == account && trade.ask_id == order_index)),
                "Lighter terminal recovery returned a trade outside the requested order"
            );
            trades.push(trade);
        }

        match response.next_cursor.filter(|cursor| !cursor.is_empty()) {
            Some(cursor) => {
                anyhow::ensure!(
                    cursors.insert(cursor.clone()),
                    "Lighter terminal recovery repeated cursor"
                );
                anyhow::ensure!(
                    page + 1 < MAX_RECONCILIATION_PAGES,
                    "Lighter terminal recovery exceeded page limit"
                );
                query.cursor = Some(cursor);
            }
            None => break,
        }
    }

    trades.sort_by_key(|trade| (trade.timestamp, trade.trade_id));
    Ok(trades)
}

pub(super) fn dispatch_terminal_trades(
    trades: &[LighterTrade],
    cloid: ClientOrderId,
    venue_order_id: VenueOrderId,
    context: &AckedOrderProbeContext,
) {
    let account_index = context.credential.account_index();

    for trade in trades {
        let mut events = context.dispatch.order_events.lock();

        let Some(identity) = context
            .dispatch
            .order_identity(&cloid)
            .filter(|identity| identity.matches_venue_order_id(venue_order_id))
        else {
            return;
        };

        let Some(instrument) = LIGHTER_INSTRUMENT_CACHE
            .get(&identity.instrument_id)
            .map(|instrument| instrument.value().clone())
        else {
            return;
        };

        context.dispatch.note_active_market(trade.market_id);
        let ts_init = context.clock.get_time_ns();

        let report = match parse_terminal_trade(
            trade,
            venue_order_id,
            identity.order_side,
            &instrument,
            context,
            ts_init,
        ) {
            Ok(report) => report,
            Err(e) => {
                log::warn!(target: LOG_TARGET, "Lighter terminal trade skipped for {cloid}: {e:#}");
                continue;
            }
        };

        dispatch_owned_trade(
            trade,
            &instrument,
            &identity,
            cloid,
            venue_order_id,
            &mut events,
            &context.dispatch,
            &context.emitter,
            context.account_id,
            context.emitter.trader_id(),
            account_index,
            report.trade_id,
            ts_init,
            true,
        );
    }
}

pub(super) fn parse_terminal_trade(
    trade: &LighterTrade,
    venue_order_id: VenueOrderId,
    order_side: OrderSide,
    instrument: &InstrumentAny,
    context: &AckedOrderProbeContext,
    ts_init: UnixNanos,
) -> anyhow::Result<FillReport> {
    let report = parse_ws_fill_report(
        trade,
        context.credential.account_index(),
        instrument,
        context.account_id,
        ts_init,
    )?
    .context("missing Lighter terminal order trade report")?;
    anyhow::ensure!(
        report.venue_order_id == venue_order_id && report.order_side == order_side,
        "Lighter trade report did not match the terminal order"
    );
    Ok(report)
}

#[cfg(test)]
mod tests {
    use std::{
        cell::RefCell,
        collections::{BTreeMap, BTreeSet},
        ops::ControlFlow,
        rc::Rc,
        str::FromStr,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use ahash::{AHashMap, AHashSet};
    use axum::{Router, http::HeaderMap, routing::get};
    use nautilus_common::{
        cache::Cache,
        clients::ExecutionClient,
        clock::{Clock, VirtualClock},
        live::dst::time,
        messages::{
            ExecutionEvent, ExecutionReport, ExecutionReport as EngineExecutionReport,
            execution::{
                CancelOrder, GenerateFillReports, GenerateOrderStatusReport,
                GenerateOrderStatusReports, GeneratePositionStatusReports, ModifyOrder, QueryOrder,
            },
        },
        msgbus,
        msgbus::TypedHandler,
        testing::wait_until_async,
    };
    use nautilus_core::{DurationNanos, UUID4, UnixNanos};
    use nautilus_execution::{
        engine::ExecutionEngine, reconciliation::inferred_reconciliation_trade_ids,
    };
    use nautilus_live::{
        execution::failure::CommandFailure,
        manager::{ExecutionManager, ExecutionManagerConfig},
        task::TaskGroupGuard,
    };
    use nautilus_model::{
        accounts::{AccountAny, MarginAccount},
        enums::{
            AccountType, LiquiditySide, OmsType, OrderSide, OrderStatus, OrderType, PositionSide,
        },
        events::{AccountState, OrderEventAny, OrderSubmitted},
        identifiers::{ClientOrderId, PositionId, TradeId, VenueOrderId},
        orders::{Order, OrderAny, OrderTestBuilder, stubs::TestOrderEventStubs},
        position::Position,
        reports::{ExecutionMassStatus, OrderStatusReport, PositionStatusReport},
        types::{AccountBalance, Currency, Money, Price, Quantity},
    };
    use rstest::rstest;
    use rust_decimal::Decimal;
    use tokio_util::sync::CancellationToken;

    use super::{
        super::{
            LighterExecutionClient, ORDER_EVENTS_PATTERN, TERMINAL_SHUTDOWN_TIMEOUT,
            fixtures::{
                ChildFillEvidence, DispatcherRig, TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX,
                TEST_MARKET_INDEX, TEST_SUBMISSION_NONCE, account_id, acked_probe_context,
                assert_acked_child_cancel_deferred, cache_accepted_order,
                cache_pending_cancel_order, cache_replay_child, child_modify_command,
                child_recovery_routes, child_recovery_zero_fill_row, child_report_replay,
                child_status_command, client_id, consume_reduce_events, create_execution_client,
                create_execution_client_with_cache, dispatch_reduce_frame, dispatcher_rig,
                dispatcher_test_order, dispatcher_test_trade, drain_events, enqueue_cancel,
                enqueue_modify, failed_modify_tx, later_order, reconciliation_fill_report,
                reconciliation_raw_order, reduce_order_replay, register_identity,
                register_identity_for, register_test_instrument, replay_startup_execution,
                replay_startup_trade, serve_child_reports, serve_order_history,
                spawn_create_probe_server, startup_sell_fill, strategy_id, test_credential,
                test_limit_order, test_margin_account, test_order_factory, trader_id,
            },
            probes::{
                ACKED_ORDER_PROBE_ATTEMPTS, AckedOrderProbe, AckedOrderProbeContext,
                confirm_modify_order, flush_modify_events, handle_account_tx,
                probe_acked_create_report, recover_acked_action_report, recover_modify_from_order,
                recover_terminal_modify, reject_modify_order, release_modify_events,
                release_terminal_modify, resolve_acked_action,
            },
            reports::{
                AppliedFillSubscription, FillSweep, cached_position_reports, defer_reconciled_fill,
                execution_instruments_pending, filter_fill_reports, finish_fill_reports,
                order_report_ready, order_shape_pending,
            },
            stream::{dispatch_lighter_order, dispatch_lighter_trade},
        },
        TERMINAL_FILL_DELAY, TERMINAL_RECOVERY_TIMEOUT, child_fill_from_report,
        dispatch_lighter_fill, publish_child_recovery, record_child_order_fills,
        recover_child_order, recover_report_fills, recover_terminal_trades, recover_terminals,
        release_terminal, run_terminal_recovery, spawn_child_recovery,
    };
    use crate::{
        common::{
            consts::DISCONNECT_TIMEOUT,
            enums::{
                LighterEnvironment, LighterOrderKind, LighterOrderSide, LighterOrderStatus,
                LighterTxStatus,
            },
        },
        http::{
            client::LighterHttpClient,
            models::{LighterOrder, LighterTrade},
        },
        websocket::{
            dispatch::{
                DeferredOrderEvents, LIGHTER_INSTRUMENT_CACHE, ObservedChildFill,
                OrderShapeSnapshot, PendingOrderAction, PendingSendTx, PendingSendTxKind,
                TradeDedupSource, VenueOrderBinding, WsDispatchState,
            },
            messages::LighterWsTx,
            parse::{
                parse_lighter_order_filled, parse_lighter_trade_id, parse_ws_fill_report,
                parse_ws_order_status_report,
            },
        },
    };

    #[rstest]
    #[case::filled(LighterOrderStatus::Filled)]
    #[case::partial_then_canceled(LighterOrderStatus::Canceled)]
    fn terminal_after_fill_retires_identity_with_publication(#[case] status: LighterOrderStatus) {
        let mut rig = dispatcher_rig("TERMINAL-PUBLICATION");
        register_identity(&rig);
        let mut frame = dispatcher_test_order(&rig, LighterOrderStatus::Open);
        dispatch_lighter_order(
            &frame,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(1),
        );
        let mut trade = dispatcher_test_trade(&rig, true);
        trade.bid_id = frame.order_index;
        trade.bid_id_str = Some(frame.order_id.clone());

        trade.size = if status == LighterOrderStatus::Filled {
            frame.initial_base_amount
        } else {
            frame.initial_base_amount / Decimal::from(2)
        };

        trade.usd_amount = trade.size * trade.price;
        dispatch_lighter_trade(
            &trade,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            trader_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(2),
        );
        frame.status = status;
        frame.filled_base_amount = trade.size;
        frame.remaining_base_amount = Decimal::ZERO;
        dispatch_lighter_order(
            &frame,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(3),
        );
        let identity = rig.dispatch.order_identity(&rig.cloid).unwrap();
        let events = drain_events(&mut rig.rx);
        assert!(!rig.dispatch.order_identities.contains_key(&rig.cloid));
        assert!(!rig.dispatch.venue_id_map.contains_key(&rig.cloid));
        assert!(
            !rig.dispatch
                .cloid_map
                .contains_key(&frame.client_order_index)
        );
        assert_eq!(rig.dispatch.snapshot_for(&rig.cloid), None);
        assert!(identity.has_publication());
        assert!(
            rig.dispatch
                .any_order_publication(|id, other| *id == rig.cloid && other.has_publication())
        );
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, ExecutionEvent::Order(OrderEventAny::Filled(_))))
                .count(),
            1
        );
    }

    #[rstest]
    #[case::explicit_flat(true)]
    #[case::empty_snapshot(false)]
    #[tokio::test]
    async fn restart_held_child_fill_does_not_synthesize_position(#[case] explicit_flat: bool) {
        let (mut client, cache, mut rx) = create_execution_client();
        let core = client.core.clone();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut rig = dispatcher_rig("RESTART-CHILD");
        rig.dispatch = client.dispatch.clone();
        rig.registry = Arc::clone(&client.registry);

        let account = MarginAccount::new(
            AccountState::new(
                account_id(),
                AccountType::Margin,
                vec![AccountBalance::new(
                    Money::from("10000.00000000 USDC"),
                    Money::from("0.00000000 USDC"),
                    Money::from("10000.00000000 USDC"),
                )],
                Vec::new(),
                true,
                UUID4::new(),
                UnixNanos::from(1),
                UnixNanos::from(1),
                Some(Currency::from("USDC")),
            ),
            true,
        );

        cache
            .borrow_mut()
            .add_account(AccountAny::Margin(account))
            .unwrap();
        let parent_id = ClientOrderId::new("RESTART-PARENT");
        let position_id = PositionId::new("RESTART-POSITION");
        let parent = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(trader_id())
            .strategy_id(strategy_id())
            .instrument_id(instrument_id)
            .client_order_id(parent_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.1000"))
            .price(Price::from("2352.73"))
            .build();
        let instrument = LIGHTER_INSTRUMENT_CACHE
            .get(&instrument_id)
            .unwrap()
            .value()
            .clone();
        let opening = TestOrderEventStubs::filled(
            &parent,
            &instrument,
            Some(TradeId::new("RESTART-OPENING")),
            Some(position_id),
            Some(Price::from("2352.73")),
            Some(Quantity::from("0.1000")),
            Some(LiquiditySide::Taker),
            Some(Money::from("0.00000000 USDC")),
            Some(UnixNanos::from(1)),
            Some(account_id()),
        );
        let mut parent = parent;
        parent
            .apply(TestOrderEventStubs::accepted(
                &parent,
                account_id(),
                VenueOrderId::new("600"),
            ))
            .unwrap();
        parent.apply(opening.clone()).unwrap();
        cache
            .borrow_mut()
            .add_order(parent, Some(position_id), Some(client_id()), false)
            .unwrap();

        let OrderEventAny::Filled(opening) = opening else {
            unreachable!()
        };

        let position = Position::new(&instrument, opening);
        cache
            .borrow_mut()
            .add_position(&position, OmsType::Netting)
            .unwrap();
        let child = OrderTestBuilder::new(OrderType::StopLimit)
            .trader_id(trader_id())
            .strategy_id(strategy_id())
            .instrument_id(instrument_id)
            .client_order_id(rig.cloid)
            .side(OrderSide::Sell)
            .quantity(Quantity::from("0.1000"))
            .price(Price::from("2352.74"))
            .trigger_price(Price::from("2300.00"))
            .parent_order_id(parent_id)
            .reduce_only(true)
            .build();
        let mut frame = dispatcher_test_order(&rig, LighterOrderStatus::Open);
        frame.side = Some(LighterOrderSide::Sell);
        frame.is_ask = true;
        frame.order_type = LighterOrderKind::Limit;
        frame.reduce_only = true;
        let venue_id = VenueOrderId::new(&frame.order_id);
        cache_accepted_order(&cache, child, venue_id, Some(client_id()));
        cache
            .borrow_mut()
            .add_position_id(
                &position_id,
                &instrument_id.venue,
                &rig.cloid,
                &strategy_id(),
            )
            .unwrap();
        let child = cache.borrow().order_owned(&rig.cloid).unwrap();
        client
            .dispatch
            .restore_reconciled_order(&child, frame.client_order_index, venue_id, false)
            .unwrap();
        let mut trade = dispatcher_test_trade(&rig, false);
        trade.ask_id = frame.order_index;
        trade.ask_id_str = Some(frame.order_id.clone());
        trade.size = Decimal::from_str("0.1000").unwrap();
        trade.usd_amount = trade.size * trade.price;
        trade.maker_fee = Some(0);
        trade.taker_fee = Some(0);
        dispatch_lighter_trade(
            &trade,
            &client.dispatch,
            &client.emitter,
            &client.registry,
            account_id(),
            trader_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(2),
        );

        let flat = PositionStatusReport::new(
            account_id(),
            instrument_id,
            PositionSide::Flat,
            Quantity::from("0.0000"),
            UnixNanos::from(3),
            UnixNanos::from(4),
            None,
            None,
            None,
        );

        let positions = if explicit_flat {
            vec![flat]
        } else {
            Vec::new()
        };

        client
            .dispatch
            .replace_position_snapshot(&positions, &[], &[]);
        let mut external = frame.clone();
        external.order_index += 1;
        external.order_id = external.order_index.to_string();
        external.client_order_index = 0;
        external.client_order_id = "0".to_string();
        external.reduce_only = false;
        let active = serde_json::json!({"code":200,"orders":[external]});
        let app = Router::new()
            .route(
                "/api/v1/accountActiveOrders",
                get(move || {
                    let active = active.clone();
                    async move { axum::Json(active) }
                }),
            )
            .route(
                "/api/v1/accountInactiveOrders",
                get(|| async { axum::Json(serde_json::json!({"code":200,"orders":[]})) }),
            )
            .route(
                "/api/v1/trades",
                get(|| async { axum::Json(serde_json::json!({"code":200,"trades":[]})) }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        client.http_client = LighterHttpClient::new(
            LighterEnvironment::Testnet,
            Some(format!("http://{addr}")),
            1,
            None,
        )
        .unwrap();
        let mass = client
            .generate_mass_status(Some(60))
            .await
            .unwrap()
            .unwrap();
        server.abort();
        let _ = server.await;

        let command = GeneratePositionStatusReports::new(
            UUID4::new(),
            UnixNanos::from(5),
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let direct = client.generate_position_status_reports(&command).await;
        let worker = client
            .generate_position_status_reports_task(&command)
            .unwrap();
        worker.collection.await;
        let worker = (worker.finish)();
        assert!(mass.position_reports().is_empty());
        assert!(!mass.reports_complete());
        assert!(direct.is_err());
        assert!(worker.is_err());
        assert!(drain_events(&mut rx).is_empty());
        let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::default()));

        let engine = Rc::new(RefCell::new(ExecutionEngine::new(
            clock.clone(),
            cache.clone(),
            None,
        )));

        let mut manager =
            ExecutionManager::new(clock, cache.clone(), ExecutionManagerConfig::default()).unwrap();
        let result = manager.reconcile_execution_mass_status(&mass, &engine);
        assert!(
            result
                .events
                .iter()
                .all(|event| !matches!(event, OrderEventAny::Filled(_)))
        );
        assert_eq!(
            cache.borrow().position(&position_id).unwrap().quantity,
            Quantity::from("0.1000")
        );
        frame.status = LighterOrderStatus::Filled;
        frame.initial_base_amount = trade.size;
        frame.filled_base_amount = trade.size;
        frame.remaining_base_amount = Decimal::ZERO;
        frame.filled_quote_amount = trade.usd_amount;
        dispatch_lighter_order(
            &frame,
            &client.dispatch,
            &client.emitter,
            &client.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(6),
        );
        engine
            .borrow_mut()
            .register_client(Box::new(client))
            .unwrap();
        let released = drain_events(&mut rx);
        assert!(
            released
                .iter()
                .any(|event| matches!(event, ExecutionEvent::Order(OrderEventAny::Filled(_)))),
            "released child events: {released:?}"
        );

        for event in released {
            match event {
                ExecutionEvent::Order(event) => engine.borrow_mut().process(&event),
                ExecutionEvent::Report(report) => {
                    engine.borrow_mut().reconcile_execution_report(&report);
                }
                _ => panic!("unexpected restart event"),
            }
        }

        let cache_ref = cache.borrow();
        let position = cache_ref.position(&position_id).unwrap();
        let child = cache_ref.order(&rig.cloid).unwrap();
        assert_eq!(position.quantity, Quantity::from("0.0000"));
        assert_eq!(position.realized_pnl, Some(Money::from("0.00000000 USDC")));
        assert_eq!(
            child.trade_ids(),
            vec![&parse_lighter_trade_id(&trade).unwrap()]
        );
        assert_eq!(child.filled_qty(), Quantity::from("0.1000"));
        assert!(!rig.dispatch.order_identities.contains_key(&rig.cloid));
        assert!(!rig.dispatch.venue_id_map.contains_key(&rig.cloid));

        let command = GeneratePositionStatusReports::new(
            UUID4::new(),
            UnixNanos::from(7),
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let (reports, complete, coverage) = cached_position_reports(
            &core,
            &rig.dispatch,
            &rig.registry,
            &command,
            None,
            UnixNanos::from(7),
        )
        .unwrap();
        assert!(complete);
        assert_eq!(coverage.perp, Some(AHashSet::new()));
        assert_eq!(reports.len(), usize::from(explicit_flat));
    }

    #[rstest]
    #[case::cached_fill("2352.73", false)]
    #[case::price_restatement("2352.74", true)]
    fn cached_parent_fill_is_not_deferred_during_child_recovery(
        #[case] price: &str,
        #[case] deferred: bool,
    ) {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
        LIGHTER_INSTRUMENT_CACHE.insert(instrument_id, instrument.clone());
        let parent_id = ClientOrderId::new("HTTP-CACHED-PARENT");
        let parent_venue = VenueOrderId::new("710001");
        let child_id = ClientOrderId::new("HTTP-RECOVERING-CHILD");
        let child_venue = VenueOrderId::new("710002");
        let parent = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(trader_id())
            .strategy_id(strategy_id())
            .instrument_id(instrument_id)
            .client_order_id(parent_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.1336"))
            .price(Price::from("2352.73"))
            .build();
        cache_accepted_order(&cache, parent, parent_venue, Some(client_id()));
        let parent = cache.borrow().order_owned(&parent_id).unwrap();
        let mut report =
            reconciliation_fill_report(instrument_id, 101, parent_venue, "CACHED-PARENT-FILL");
        let opening = TestOrderEventStubs::filled(
            &parent,
            &instrument,
            Some(report.trade_id),
            None,
            Some(report.last_px),
            Some(report.last_qty),
            Some(report.liquidity_side),
            Some(report.commission),
            Some(report.ts_event),
            Some(account_id()),
        );
        cache.borrow_mut().update_order(&opening).unwrap();
        let child = OrderTestBuilder::new(OrderType::StopLimit)
            .trader_id(trader_id())
            .strategy_id(strategy_id())
            .instrument_id(instrument_id)
            .client_order_id(child_id)
            .side(OrderSide::Sell)
            .quantity(Quantity::from("0.1336"))
            .price(Price::from("2301.00"))
            .trigger_price(Price::from("2302.00"))
            .parent_order_id(parent_id)
            .reduce_only(true)
            .build();
        cache_accepted_order(&cache, child, child_venue, Some(client_id()));
        let child = cache.borrow().order_owned(&child_id).unwrap();
        client
            .dispatch
            .restore_reconciled_order(&child, 102, child_venue, false)
            .unwrap();
        let identity = client.dispatch.order_identity(&child_id).unwrap();
        let mut child_report =
            reconciliation_fill_report(instrument_id, 102, child_venue, "NEW-CHILD-FILL");
        child_report.order_side = OrderSide::Sell;
        child_report.last_qty = Quantity::from("0.0444");
        child_report.last_px = Price::from("2301.23");
        let child_fill =
            child_fill_from_report(&child_report, child_id, &identity, trader_id()).unwrap();
        client.dispatch.defer_fill(
            client
                .dispatch
                .order_events
                .lock()
                .entry(child_id)
                .or_default(),
            child_fill.clone(),
        );
        report.last_px = Price::from(price);

        let sweep = finish_fill_reports(
            &client.core,
            &client.dispatch,
            BTreeSet::new(),
            Ok(FillSweep {
                reports: vec![report.clone()],
                trade_metadata: AHashMap::new(),
                covers_window: true,
                oldest_served: None,
                withheld_instruments: AHashSet::new(),
            }),
        )
        .unwrap();

        let events = client.dispatch.order_events.lock();
        assert!(sweep.reports.is_empty());
        assert!(!sweep.covers_window);
        assert_eq!(
            sweep.withheld_instruments,
            AHashSet::from_iter([instrument_id])
        );
        assert_eq!(events.get(&parent_id).is_some(), deferred);
        assert_eq!(events[&child_id].fills, vec![child_fill]);

        if deferred {
            let fills = &events[&parent_id].fills;
            assert_eq!(fills.len(), 1);
            assert_eq!(fills[0].trade_id, report.trade_id);
            assert_eq!(fills[0].client_order_id, parent_id);
            assert_eq!(fills[0].venue_order_id, parent_venue);
            assert_eq!(fills[0].last_qty, report.last_qty);
            assert_eq!(fills[0].last_px, report.last_px);
            assert_eq!(fills[0].commission, Some(report.commission));
        }

        assert_eq!(
            cache.borrow().order(&parent_id).unwrap().trade_ids(),
            vec![&report.trade_id]
        );
        assert!(drain_events(&mut rx).is_empty());
    }

    #[rstest]
    #[case::ioc(LighterOrderStatus::CanceledNotEnoughLiquidity, false)]
    #[case::expiry(LighterOrderStatus::CanceledExpired, false)]
    #[case::post_only(LighterOrderStatus::CanceledPostOnly, false)]
    #[case::resting(LighterOrderStatus::Canceled, true)]
    fn terminal_waits_for_all_distinct_fills(
        #[case] status: LighterOrderStatus,
        #[case] trade_first: bool,
    ) {
        let mut rig = dispatcher_rig("TERMINAL-FILLS");
        register_identity(&rig);
        rig.dispatch.mark_accepted_emitted(rig.cloid);
        let identity = rig.dispatch.order_identity(&rig.cloid).unwrap();
        let mut order = dispatcher_test_order(&rig, status);
        order.filled_base_amount = Decimal::from_str("0.0030").unwrap();
        let mut first = dispatcher_test_trade(&rig, true);
        first.bid_id = order.order_index;
        first.bid_id_str = Some(order.order_id.clone());
        first.size = Decimal::from_str("0.0010").unwrap();
        let mut second = first.clone();
        second.trade_id += 1;
        second.trade_id_str = Some(second.trade_id.to_string());
        second.size = Decimal::from_str("0.0020").unwrap();

        let send_trade = |trade: &LighterTrade| {
            dispatch_lighter_trade(
                trade,
                &rig.dispatch,
                &rig.emitter,
                &rig.registry,
                account_id(),
                trader_id(),
                Some(TEST_ACCOUNT_INDEX_I64),
                UnixNanos::from(2),
            );
        };

        if trade_first {
            send_trade(&first);
        }

        dispatch_lighter_order(
            &order,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(1),
        );
        let deadline = rig.dispatch.terminals_pending.lock()[&rig.cloid].retry_at;
        dispatch_lighter_order(
            &order,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(3),
        );
        assert_eq!(
            rig.dispatch.terminals_pending.lock()[&rig.cloid].retry_at,
            deadline
        );
        send_trade(&first);
        send_trade(&first);
        assert_eq!(identity.filled_qty(), Decimal::from_str("0.0010").unwrap());
        assert!(rig.dispatch.order_identities.contains_key(&rig.cloid));
        let mut events = drain_events(&mut rig.rx);
        assert_eq!(events.len(), 1);
        assert!(
            matches!(&events[0], ExecutionEvent::Order(OrderEventAny::Filled(fill))
            if fill.trade_id.as_str() == first.trade_id_str.as_deref().unwrap()
                && fill.last_qty == Quantity::from("0.0010"))
        );
        dispatch_lighter_trade(
            &second,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            trader_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(4),
        );
        events.extend(drain_events(&mut rig.rx));
        assert_eq!(events.len(), 3);
        assert!(
            matches!(&events[1], ExecutionEvent::Order(OrderEventAny::Filled(fill))
            if fill.last_qty == Quantity::from("0.0020"))
        );

        let terminal_ts = match &events[2] {
            ExecutionEvent::Order(OrderEventAny::Canceled(event)) => {
                assert_ne!(status, LighterOrderStatus::CanceledExpired);
                event.ts_event
            }
            ExecutionEvent::Order(OrderEventAny::Expired(event)) => {
                assert_eq!(status, LighterOrderStatus::CanceledExpired);
                event.ts_event
            }
            event => panic!("expected terminal after fills, was {event:?}"),
        };

        assert_eq!(terminal_ts, UnixNanos::from(1_777_941_383_900_000_000));
        assert_eq!(identity.filled_qty(), Decimal::from_str("0.0030").unwrap());
        assert!(rig.dispatch.terminals_pending.lock().is_empty());
        assert!(!rig.dispatch.order_identities.contains_key(&rig.cloid));
    }

    #[rstest]
    fn terminal_after_fills_has_no_delay() {
        let mut rig = dispatcher_rig("TERMINAL-COVERED");
        register_identity(&rig);
        let mut order = dispatcher_test_order(&rig, LighterOrderStatus::Canceled);
        let mut trade = dispatcher_test_trade(&rig, true);
        trade.bid_id = order.order_index;
        trade.bid_id_str = Some(order.order_id.clone());
        order.filled_base_amount = trade.size;
        dispatch_lighter_trade(
            &trade,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            trader_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(1),
        );
        dispatch_lighter_order(
            &order,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(2),
        );
        let events = drain_events(&mut rig.rx);
        assert_eq!(events.len(), 3);
        assert!(matches!(
            &events[0],
            ExecutionEvent::Order(OrderEventAny::Accepted(_))
        ));
        assert!(matches!(
            &events[1],
            ExecutionEvent::Order(OrderEventAny::Filled(_))
        ));
        assert!(matches!(
            &events[2],
            ExecutionEvent::Order(OrderEventAny::Canceled(_))
        ));
        assert!(rig.dispatch.terminals_pending.lock().is_empty());
    }

    #[rstest]
    #[case::buffered_trade("buffered", None, true)]
    #[case::buffered_trade_from_query("query", None, true)]
    #[case::rest_replay("rest", None, true)]
    #[case::transaction_timeout("timeout", None, true)]
    #[case::replay_without_missing_trade("missing", None, false)]
    #[case::late_trade("late", None, true)]
    #[case::different_price("buffered", Some("price"), false)]
    #[case::different_account("buffered", Some("account"), false)]
    #[case::self_trade_reduction("buffered", Some("reduced"), true)]
    #[case::changed_after_reduction("buffered", Some("reduced_amend"), false)]
    #[case::known_execution("buffered", Some("executed"), false)]
    #[tokio::test]
    async fn terminal_modify_recovery_releases_only_covered_unchanged_owned_order(
        #[case] trade_source: &str,
        #[case] mutation: Option<&str>,
        #[case] released: bool,
    ) {
        let (mut probe_client, _, _) = create_execution_client();
        let mut rig = dispatcher_rig("UNRESOLVED-TERMINAL-MODIFY");
        let mut order = dispatcher_test_order(&rig, LighterOrderStatus::Pending);
        order.order_type = LighterOrderKind::StopLossLimit;
        order.trigger_price = Decimal::new(230_000, 2);
        accept_amend_test_order(&mut rig, &order, OrderType::StopLimit);

        let venue = VenueOrderId::new(&order.order_id);
        let mut prior = dispatcher_test_trade(&rig, true);
        prior.bid_id = order.order_index;
        prior.bid_id_str = Some(order.order_id.clone());
        prior.size = Decimal::new(10, 4);
        prior.usd_amount = prior.size * prior.price;
        dispatch_terminal_modify_test_trade(&rig, &prior, UnixNanos::from(2));
        assert!(matches!(
            drain_events(&mut rig.rx).as_slice(),
            [ExecutionEvent::Order(OrderEventAny::Triggered(triggered)),
                ExecutionEvent::Order(OrderEventAny::Filled(fill))]
                if triggered.client_order_id == rig.cloid
                    && fill.trade_id == parse_lighter_trade_id(&prior).unwrap()
                    && fill.last_qty == Quantity::from("0.0010")
        ));

        let reduced = matches!(mutation, Some("reduced" | "reduced_amend"));
        if reduced {
            let identity = rig.dispatch.order_identity(&rig.cloid).unwrap();
            let mut shape = rig.dispatch.snapshot_for(&rig.cloid).unwrap();
            shape.quantity = Quantity::from("0.0040");
            rig.dispatch.store_snapshot(rig.cloid, shape);
            identity.record_reduction(Decimal::new(10, 4));
        }

        let pending = enqueue_amend_test_order(&mut probe_client, &rig, venue);
        let context = acked_probe_context(&probe_client);
        assert!(!rig.dispatch.request_terminal_modify_recovery(&rig.cloid));
        rig.dispatch
            .mark_modify_probe_exhausted(&rig.cloid, &pending);
        assert!(rig.dispatch.request_terminal_modify_recovery(&rig.cloid));
        assert!(rig.dispatch.request_terminal_modify_recovery(&rig.cloid));

        let mut trade = prior.clone();
        trade.trade_id += 1;
        trade.trade_id_str = Some(trade.trade_id.to_string());
        trade.timestamp += 1;

        trade.size = if reduced {
            Decimal::new(20, 4)
        } else {
            order.initial_base_amount - prior.size
        };

        trade.usd_amount = trade.size * trade.price;

        if matches!(trade_source, "buffered" | "query") {
            dispatch_terminal_modify_test_trade(&rig, &trade, UnixNanos::from(3));
        }

        order.status = if reduced {
            LighterOrderStatus::Canceled
        } else {
            LighterOrderStatus::Filled
        };

        order.filled_base_amount = prior.size + trade.size;
        order.filled_quote_amount = prior.usd_amount + trade.usd_amount;
        order.remaining_base_amount = Decimal::ZERO;

        match mutation {
            Some("price") => order.price += Decimal::ONE,
            Some("account") => order.owner_account_index += 1,
            Some("reduced_amend") => order.initial_base_amount = Decimal::new(40, 4),
            Some("executed") => rig
                .dispatch
                .set_pending_modify_executed(&rig.cloid, &pending),
            _ => {}
        }

        let mut queried = Vec::new();

        if trade_source == "query" {
            let mut foreign_trade = trade.clone();
            foreign_trade.bid_id += 1;
            foreign_trade.bid_id_str = Some(foreign_trade.bid_id.to_string());
            let (http_client, hits, server) =
                terminal_trades_server(&order, vec![foreign_trade]).await;
            probe_client.http_client = http_client;
            rig.dispatch
                .clear_terminal_modify_recovery_request(&rig.cloid, &pending);
            probe_client
                .query_order(QueryOrder::new(
                    trader_id(),
                    Some(client_id()),
                    strategy_id(),
                    rig.instrument_id,
                    rig.cloid,
                    Some(venue),
                    UUID4::new(),
                    UnixNanos::from(4),
                    None,
                    None,
                    None,
                ))
                .unwrap();
            wait_until_async(
                || async {
                    !rig.dispatch
                        .terminal_modify_recoveries(false, false)
                        .is_empty()
                },
                Duration::from_secs(2),
            )
            .await;

            recover_terminals(&acked_probe_context(&probe_client), false).await;
            queried.push(
                tokio::time::timeout(Duration::from_secs(2), rig.rx.recv())
                    .await
                    .unwrap()
                    .unwrap(),
            );
            wait_until_async(
                || async { !rig.dispatch.order_identities.contains_key(&rig.cloid) },
                Duration::from_secs(2),
            )
            .await;
            assert_eq!(hits.load(Ordering::Relaxed), 0);
            server.abort();
        } else {
            let expected = if trade_source == "buffered" {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            };

            assert_eq!(
                release_terminal_modify(&order, rig.cloid, &pending, &context).unwrap(),
                expected,
            );
        }

        let history = match trade_source {
            "rest" | "timeout" => Some(vec![prior, trade.clone()]),
            "missing" => Some(vec![prior]),
            "late" => Some(Vec::new()),
            _ => None,
        };

        let events = if let Some(history) = history {
            recover_test_terminal_modify_from_trades(
                &mut rig,
                &order,
                context,
                history,
                (trade_source == "late").then_some(&trade),
                trade_source == "timeout",
            )
            .await
        } else {
            queried.extend(drain_events(&mut rig.rx));
            queried
        };

        assert_terminal_modify_test_events(
            &rig,
            VenueOrderId::new(&order.order_id),
            &trade,
            reduced,
            released,
            &events,
        );
    }

    fn accept_amend_test_order(rig: &mut DispatcherRig, order: &LighterOrder, kind: OrderType) {
        register_identity_for(rig, kind);
        dispatch_lighter_order(
            order,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(1),
        );
        assert!(matches!(
            drain_events(&mut rig.rx).as_slice(),
            [ExecutionEvent::Order(OrderEventAny::Accepted(event))] if event.client_order_id == rig.cloid
        ));
    }

    fn enqueue_amend_test_order(
        client: &mut LighterExecutionClient,
        rig: &DispatcherRig,
        venue: VenueOrderId,
    ) -> PendingSendTx {
        client.dispatch = rig.dispatch.clone();
        client.registry = Arc::clone(&rig.registry);
        client.emitter = rig.emitter.clone();
        enqueue_modify(client, rig.instrument_id, rig.cloid, venue, 23);
        rig.dispatch.pop_pending_sendtx_head().unwrap()
    }

    fn dispatch_terminal_modify_test_trade(
        rig: &DispatcherRig,
        trade: &LighterTrade,
        ts_init: UnixNanos,
    ) {
        dispatch_lighter_trade(
            trade,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            trader_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            ts_init,
        );
    }

    async fn recover_test_terminal_modify_from_trades(
        rig: &mut DispatcherRig,
        order: &LighterOrder,
        mut context: AckedOrderProbeContext,
        history: Vec<LighterTrade>,
        late_trade: Option<&LighterTrade>,
        transaction_times_out: bool,
    ) -> Vec<ExecutionEvent> {
        let started = transaction_times_out.then(|| Arc::new(tokio::sync::Notify::new()));
        let (http_client, hits, server) =
            terminal_trades_server_with_tx_pause(order, history, started.clone()).await;
        context.http_client = http_client;

        {
            let recovery = recover_terminals(&context, false);
            tokio::pin!(recovery);

            if let Some(started) = started {
                tokio::select! {
                    () = started.notified() => {},
                    () = &mut recovery => panic!("expected transaction lookup before trade history"),
                }
                tokio::time::pause();
                tokio::time::advance(TERMINAL_RECOVERY_TIMEOUT + Duration::from_millis(1)).await;
                tokio::time::resume();
            }

            recovery.await;
        }

        let events = if let Some(trade) = late_trade {
            assert!(rig.dispatch.has_pending_modify(&rig.cloid));
            assert!(drain_events(&mut rig.rx).is_empty());
            dispatch_terminal_modify_test_trade(rig, trade, UnixNanos::from(3));
            assert!(
                tokio::time::timeout(Duration::ZERO, rig.dispatch.terminals_recover.notified(),)
                    .await
                    .is_err()
            );

            let worker = tokio::spawn(run_terminal_recovery(context, CancellationToken::new()));
            let fill = tokio::time::timeout(Duration::from_secs(2), rig.rx.recv())
                .await
                .unwrap()
                .unwrap();
            wait_until_async(
                || async { !rig.dispatch.order_identities.contains_key(&rig.cloid) },
                Duration::from_secs(2),
            )
            .await;
            worker.abort();
            let _ = worker.await;
            std::iter::once(fill)
                .chain(drain_events(&mut rig.rx))
                .collect()
        } else {
            drain_events(&mut rig.rx)
        };

        assert_eq!(hits.load(Ordering::Relaxed), 1);
        server.abort();
        events
    }

    fn assert_terminal_modify_test_events(
        rig: &DispatcherRig,
        venue: VenueOrderId,
        trade: &LighterTrade,
        reduced: bool,
        released: bool,
        events: &[ExecutionEvent],
    ) {
        assert_eq!(rig.dispatch.has_pending_modify(&rig.cloid), !released);
        assert_eq!(
            rig.dispatch.order_identities.contains_key(&rig.cloid),
            !released
        );

        if !released {
            assert!(events.is_empty(), "Unexpected events: {events:?}");
            return;
        }

        let Some((ExecutionEvent::Order(OrderEventAny::Filled(fill)), terminal)) =
            events.split_first()
        else {
            panic!("Expected one remaining real fill, was {events:?}");
        };

        assert_eq!(fill.client_order_id, rig.cloid);
        assert_eq!(fill.venue_order_id, venue);
        assert_eq!(fill.trade_id, parse_lighter_trade_id(trade).unwrap());

        if reduced {
            assert_eq!(fill.last_qty, Quantity::from("0.0020"));
            assert!(
                matches!(terminal, [ExecutionEvent::Order(OrderEventAny::Canceled(event))]
                if event.client_order_id == rig.cloid && event.venue_order_id == Some(venue))
            );
        } else {
            assert_eq!(fill.last_qty, Quantity::from("0.0040"));
            assert!(terminal.is_empty());
        }
    }

    #[rstest]
    #[case::exhausted(None, false, false, false)]
    #[case::stale_then_working(Some(LighterOrderStatus::Open), false, false, false)]
    #[case::stale_then_filled(Some(LighterOrderStatus::Filled), false, false, false)]
    #[case::known_execution(Some(LighterOrderStatus::Filled), true, false, false)]
    #[case::known_reduced_cancellation(Some(LighterOrderStatus::Canceled), true, false, false)]
    #[case::stale_partial_cancel_then_working(Some(LighterOrderStatus::Open), false, true, false)]
    #[case::newer_partial_cancel_in_seconds(Some(LighterOrderStatus::Open), false, true, true)]
    #[case::partial_cancel_then_filled(Some(LighterOrderStatus::Filled), false, true, false)]
    #[tokio::test]
    async fn terminal_query_preserves_cancel_before_modify_probe_exhaustion(
        #[case] confirmed: Option<LighterOrderStatus>,
        #[case] execution_known: bool,
        #[case] partial_cancel: bool,
        #[case] newer_stream_cancel: bool,
    ) {
        let (mut client, _, _) = create_execution_client();
        let mut rig = dispatcher_rig("TERMINAL-QUERY-BEFORE-PROBE");
        let mut order = dispatcher_test_order(&rig, LighterOrderStatus::Open);
        accept_amend_test_order(&mut rig, &order, OrderType::Limit);

        let venue = VenueOrderId::new(&order.order_id);

        if partial_cancel {
            let mut trade = dispatcher_test_trade(&rig, true);
            trade.bid_id = order.order_index;
            trade.bid_id_str = Some(order.order_id.clone());
            trade.size = Decimal::new(10, 4);
            trade.usd_amount = trade.size * trade.price;
            dispatch_terminal_modify_test_trade(&rig, &trade, UnixNanos::from(2));
            assert!(matches!(drain_events(&mut rig.rx).as_slice(),
                [ExecutionEvent::Order(OrderEventAny::Filled(fill))]
                if fill.trade_id == parse_lighter_trade_id(&trade).unwrap()
                    && fill.last_qty == Quantity::from("0.0010")));
            order.filled_base_amount = trade.size;
            order.filled_quote_amount = trade.usd_amount;
        }

        order.status = LighterOrderStatus::Canceled;
        order.remaining_base_amount = Decimal::ZERO;

        if newer_stream_cancel {
            order.updated_at = order.updated_at / 1_000 + 2;
        }

        let reduced = execution_known && confirmed == Some(LighterOrderStatus::Canceled);

        if execution_known {
            amend_terminal_test_order(&mut order, confirmed.unwrap());
        }

        if reduced {
            let identity = rig.dispatch.order_identity(&rig.cloid).unwrap();
            identity.record_reduction(Decimal::new(100, 4));
            order.filled_base_amount = Decimal::new(500, 4);
            order.filled_quote_amount = order.filled_base_amount * order.price;
        }

        let (http, hits, server) = terminal_trades_server(&order, Vec::new()).await;
        client.http_client = http;
        let pending = enqueue_amend_test_order(&mut client, &rig, venue);

        if newer_stream_cancel {
            dispatch_reduce_frame(&rig, &order, false);
        }

        if execution_known {
            handle_account_tx(
                0,
                &[LighterWsTx {
                    hash: pending.tx_hash.clone(),
                    status: LighterTxStatus::Executed,
                    event_info: String::new(),
                    tx_type: None,
                    account_index: None,
                    api_key_index: None,
                    nonce: None,
                    info: None,
                    transaction_index: None,
                    l1_address: None,
                    expire_at: None,
                    block_height: None,
                    queued_at: None,
                    executed_at: None,
                    sequence_index: None,
                    parent_hash: None,
                    transaction_time: None,
                }],
                &acked_probe_context(&client),
            );
        }

        client
            .query_order(QueryOrder::new(
                trader_id(),
                Some(client_id()),
                strategy_id(),
                rig.instrument_id,
                rig.cloid,
                Some(venue),
                UUID4::new(),
                UnixNanos::from(2),
                None,
                None,
                None,
            ))
            .unwrap();

        if execution_known {
            let event = tokio::time::timeout(Duration::from_secs(2), rig.rx.recv())
                .await
                .unwrap()
                .unwrap();
            let quantity = Quantity::from(if reduced { "0.1900" } else { "0.2000" });
            assert_amend_terminal_test_update(&event, rig.cloid, quantity);
            let _events = rig.dispatch.order_events.lock();
            assert_eq!(
                rig.dispatch.terminals_pending.lock()[&rig.cloid].order,
                order
            );
            assert_eq!(
                rig.dispatch.snapshot_for(&rig.cloid).unwrap().quantity,
                quantity
            );
            assert_eq!(hits.load(Ordering::Relaxed), 0);
            server.abort();
            return;
        }

        wait_until_async(
            || async { rig.dispatch.order_events.lock().contains_key(&rig.cloid) },
            Duration::from_secs(2),
        )
        .await;
        let buffered = rig.dispatch.order_events.lock()[&rig.cloid]
            .order
            .clone()
            .unwrap();
        assert_eq!(buffered, order);
        assert!(!rig.dispatch.request_terminal_modify_recovery(&rig.cloid));
        assert!(drain_events(&mut rig.rx).is_empty());

        if let Some(status) = confirmed {
            amend_terminal_test_order(&mut order, status);

            if partial_cancel && status == LighterOrderStatus::Open {
                order.updated_at = if newer_stream_cancel {
                    (order.updated_at - 1) * 1_000
                } else {
                    order.updated_at + 1
                };

                order.remaining_base_amount -= order.filled_base_amount;
            }

            confirm_modify_order(&pending, &acked_probe_context(&client), &order).unwrap();
            let events = drain_events(&mut rig.rx);

            if newer_stream_cancel {
                let [
                    update,
                    ExecutionEvent::Order(OrderEventAny::Canceled(canceled)),
                ] = events.as_slice()
                else {
                    panic!("expected the amend followed by the newer cancellation, was {events:?}");
                };

                assert_amend_terminal_test_update(update, rig.cloid, Quantity::from("0.2000"));
                assert_eq!(canceled.client_order_id, rig.cloid);
                assert_eq!(canceled.venue_order_id, Some(venue));
                assert!(!rig.dispatch.order_identities.contains_key(&rig.cloid));
                server.abort();
                return;
            }

            let [event] = events.as_slice() else {
                panic!("expected only the amend update, was {events:?}");
            };

            assert_amend_terminal_test_update(event, rig.cloid, Quantity::from("0.2000"));
            assert_eq!(
                rig.dispatch
                    .terminals_pending
                    .lock()
                    .get(&rig.cloid)
                    .map(|held| &held.order),
                status.is_terminal().then_some(&order)
            );
            assert!(rig.dispatch.order_identities.contains_key(&rig.cloid));
            server.abort();
            return;
        }

        rig.dispatch
            .mark_modify_probe_exhausted(&rig.cloid, &pending);
        assert!(recover_modify_from_order(
            &buffered,
            &acked_probe_context(&client)
        ));
        recover_terminals(&acked_probe_context(&client), false).await;
        let event = tokio::time::timeout(Duration::from_secs(2), rig.rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(event, ExecutionEvent::Order(OrderEventAny::Canceled(event))
            if event.client_order_id == rig.cloid && event.venue_order_id == Some(venue))
        );
        assert_eq!(rig.dispatch.pending_modify_nonce(&rig.cloid), None);
        assert_eq!(hits.load(Ordering::Relaxed), 0);
        server.abort();
    }

    fn amend_terminal_test_order(order: &mut LighterOrder, status: LighterOrderStatus) {
        order.status = status;
        order.price = Decimal::new(236_200, 2);
        order.initial_base_amount = Decimal::new(2000, 4);

        if status == LighterOrderStatus::Filled {
            order.filled_base_amount = order.initial_base_amount;
            order.filled_quote_amount = order.filled_base_amount * order.price;
        } else if !status.is_terminal() {
            order.remaining_base_amount = order.initial_base_amount;
        }
    }

    fn assert_amend_terminal_test_update(
        event: &ExecutionEvent,
        cloid: ClientOrderId,
        quantity: Quantity,
    ) {
        assert!(
            matches!(event, ExecutionEvent::Order(OrderEventAny::Updated(update))
            if update.client_order_id == cloid && update.quantity == quantity
                && update.price == Some(Price::from("2362.00")))
        );
    }

    #[rstest]
    #[case::executed_stale_rest_order(true, false, true, None, false)]
    #[case::executed_terminal_rest_order(true, false, false, None, false)]
    #[case::executed_stream(true, true, false, None, false)]
    #[case::rejected_rest(false, false, false, None, false)]
    #[case::rejected_then_late_query(false, false, false, Some(LateTerminalProbe::Query), false)]
    #[case::rejected_then_late_cancel_report(
        false,
        false,
        false,
        Some(LateTerminalProbe::Report),
        false
    )]
    #[case::rejected_then_late_expiry_report_task(
        false,
        false,
        false,
        Some(LateTerminalProbe::ReportTask),
        false
    )]
    #[case::rejected_then_late_full_history(
        false,
        false,
        false,
        Some(LateTerminalProbe::FullHistory),
        false
    )]
    #[case::rejected_then_stale_zero_fill_history(
        false,
        false,
        false,
        Some(LateTerminalProbe::StaleFullHistory),
        false
    )]
    #[case::late_confirmation_with_missing_rest_order(true, false, false, None, true)]
    #[tokio::test]
    async fn terminal_modify_publishes_outcome_before_missing_fill(
        #[case] executed: bool,
        #[case] stream: bool,
        #[case] stale: bool,
        #[case] late_probe: Option<LateTerminalProbe>,
        #[case] late_confirmation: bool,
    ) {
        let (mut client, _, _) = create_execution_client();
        let mut rig = dispatcher_rig("EXECUTED-TERMINAL-MODIFY");
        let mut order = dispatcher_test_order(&rig, LighterOrderStatus::Open);
        accept_amend_test_order(&mut rig, &order, OrderType::Limit);

        let venue = VenueOrderId::new(&order.order_id);
        let pending = enqueue_amend_test_order(&mut client, &rig, venue);

        let PendingSendTxKind::Modify { command_id, .. } = pending.kind else {
            panic!("Expected a modify transaction");
        };

        dispatch_lighter_order(
            &order,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(2),
        );
        let mut trade = dispatcher_test_trade(&rig, true);
        trade.bid_id = order.order_index;
        trade.bid_id_str = Some(order.order_id.clone());

        trade.size = if executed {
            order.status = LighterOrderStatus::Filled;
            order.initial_base_amount = Decimal::new(2000, 4);
            order.price = Decimal::new(236_200, 2);
            order.initial_base_amount
        } else {
            order.status = if late_probe == Some(LateTerminalProbe::ReportTask) {
                LighterOrderStatus::CanceledExpired
            } else {
                LighterOrderStatus::Canceled
            };

            if late_probe == Some(LateTerminalProbe::FullHistory) {
                Decimal::new(20, 4)
            } else {
                Decimal::new(30, 4)
            }
        };

        trade.usd_amount = trade.size * trade.price;
        order.filled_base_amount = trade.size;
        order.filled_quote_amount = trade.usd_amount;
        order.remaining_base_amount = Decimal::ZERO;

        if stream || stale || !executed || late_confirmation {
            dispatch_lighter_order(
                &order,
                &rig.dispatch,
                &rig.emitter,
                &rig.registry,
                account_id(),
                Some(TEST_ACCOUNT_INDEX_I64),
                UnixNanos::from(3),
            );
        }

        let mut rest_order = order.clone();
        if stale {
            rest_order.status = LighterOrderStatus::Open;
            rest_order.filled_base_amount = Decimal::ZERO;
            rest_order.filled_quote_amount = Decimal::ZERO;
            rest_order.remaining_base_amount = rest_order.initial_base_amount;
        }

        if late_probe == Some(LateTerminalProbe::StaleFullHistory) {
            rest_order.filled_base_amount = Decimal::ZERO;
            rest_order.filled_quote_amount = Decimal::ZERO;
        }

        let mut trades = vec![trade.clone()];

        if late_probe == Some(LateTerminalProbe::FullHistory) {
            let mut later = trade.clone();
            later.trade_id += 1;
            later.trade_id_str = Some(later.trade_id.to_string());
            later.timestamp += 1;
            later.size = Decimal::new(10, 4);
            later.usd_amount = later.size * later.price;
            rest_order.filled_base_amount += later.size;
            rest_order.filled_quote_amount += later.usd_amount;
            trades.push(later);
        }

        let (http, hits, server) = terminal_trades_server(&rest_order, trades.clone()).await;
        client.http_client = http;
        let context = acked_probe_context(&client);
        let mut tx = failed_modify_tx(&pending);
        if executed {
            tx.status = LighterTxStatus::Executed;
            tx.event_info = "{}".to_string();
        }

        if late_confirmation {
            let (http, server) = spawn_create_probe_server(&tx).await;
            let mut probe = context.clone();
            probe.http_client = http;
            rig.dispatch
                .mark_modify_probe_exhausted(&rig.cloid, &pending);
            assert!(rig.dispatch.request_terminal_modify_recovery(&rig.cloid));
            recover_terminals(&probe, false).await;
            server.abort();
        } else if stream {
            handle_account_tx(
                0,
                &[LighterWsTx {
                    hash: tx.hash,
                    status: tx.status,
                    event_info: tx.event_info,
                    tx_type: None,
                    account_index: None,
                    api_key_index: None,
                    nonce: None,
                    info: None,
                    transaction_index: None,
                    l1_address: None,
                    expire_at: None,
                    block_height: None,
                    queued_at: None,
                    executed_at: None,
                    sequence_index: None,
                    parent_hash: None,
                    transaction_time: None,
                }],
                &context,
            );
        } else {
            assert!(resolve_acked_action(&pending, &context, tx).await.unwrap());
        }

        let events = drain_events(&mut rig.rx);

        if executed {
            assert!(
                matches!(events.as_slice(), [ExecutionEvent::Order(OrderEventAny::Updated(update))]
                if update.client_order_id == rig.cloid && update.quantity == Quantity::from("0.2000")
                    && update.price == Some(Price::from("2362.00"))
                    && update.causation_id == Some(command_id))
            );
        } else {
            assert!(
                matches!(events.as_slice(), [ExecutionEvent::Order(OrderEventAny::ModifyRejected(event))]
                if event.client_order_id == rig.cloid && event.venue_order_id == Some(venue))
            );
        }

        assert_eq!(rig.dispatch.pending_modify_nonce(&rig.cloid), None);
        assert_eq!(
            rig.dispatch.terminals_pending.lock()[&rig.cloid].order,
            order
        );
        assert_eq!(hits.load(Ordering::Relaxed), 0);

        let next = child_modify_command(&rig, Some(venue));
        assert!(!client.admit_modify_order(&next));
        assert!(matches!(drain_events(&mut rig.rx).as_slice(),
            [ExecutionEvent::Order(OrderEventAny::ModifyDenied(event))]
            if event.client_order_id == rig.cloid && event.venue_order_id == Some(venue)
                && event.reason.as_str() == "Lighter cannot modify an order with a confirmed terminal state"));
        assert_eq!(rig.dispatch.pending_modify_nonce(&rig.cloid), None);

        release_terminal(
            rig.cloid,
            true,
            &rig.dispatch,
            &rig.emitter,
            &rig.dispatch.order_events.lock(),
        );
        assert!(rig.dispatch.order_identities.contains_key(&rig.cloid));
        assert!(drain_events(&mut rig.rx).is_empty());

        if stream {
            dispatch_terminal_modify_test_trade(&rig, &trade, UnixNanos::from(4));
        } else if let Some(probe) = late_probe {
            rig.dispatch
                .terminals_pending
                .lock()
                .get_mut(&rig.cloid)
                .unwrap()
                .attempts = ACKED_ORDER_PROBE_ATTEMPTS;
            recover_terminals(&context, true).await;
            assert!(drain_events(&mut rig.rx).is_empty());
            assert_eq!(hits.load(Ordering::Relaxed), 0);

            match probe {
                LateTerminalProbe::Query => {
                    client
                        .query_order(QueryOrder::new(
                            trader_id(),
                            Some(client_id()),
                            strategy_id(),
                            rig.instrument_id,
                            rig.cloid,
                            Some(venue),
                            UUID4::new(),
                            UnixNanos::from(4),
                            None,
                            None,
                            None,
                        ))
                        .unwrap();
                    client.pending_tasks.begin_shutdown();
                    client
                        .pending_tasks
                        .finish_shutdown(Duration::from_secs(2), DISCONNECT_TIMEOUT)
                        .await
                        .unwrap();
                }
                LateTerminalProbe::Report | LateTerminalProbe::ReportTask => {
                    let command = GenerateOrderStatusReport::new(
                        UUID4::new(),
                        UnixNanos::from(4),
                        Some(rig.instrument_id),
                        Some(rig.cloid),
                        Some(venue),
                        None,
                        None,
                        None,
                    );

                    let result = if probe == LateTerminalProbe::ReportTask {
                        let task = client.generate_order_status_report_task(&command).unwrap();
                        task.collection.await;
                        (task.finish)()
                    } else {
                        client.generate_order_status_report(&command).await
                    };

                    assert_eq!(hits.load(Ordering::Relaxed), 1, "report result: {result:?}");
                }
                LateTerminalProbe::FullHistory | LateTerminalProbe::StaleFullHistory => {
                    let command = GenerateOrderStatusReports::new(
                        UUID4::new(),
                        UnixNanos::from(4),
                        false,
                        Some(rig.instrument_id),
                        None,
                        None,
                        None,
                        None,
                        None,
                    );

                    let task = client.generate_order_status_reports_task(&command).unwrap();
                    task.collection.await;
                    let result = (task.finish)();

                    assert_eq!(hits.load(Ordering::Relaxed), 1, "sweep result: {result:?}");
                }
            }
        } else {
            recover_terminals(&context, true).await;
        }

        let events = drain_events(&mut rig.rx);
        assert_eq!(
            events.len(),
            trades.len() + usize::from(!executed),
            "{events:?}"
        );
        let (fills, terminal) = events.split_at(trades.len());
        for (event, trade) in fills.iter().zip(&trades) {
            let ExecutionEvent::Order(OrderEventAny::Filled(fill)) = event else {
                panic!("expected a real trade before the terminal event, was {events:?}");
            };

            assert_eq!(fill.venue_order_id, venue);
            assert_eq!(fill.trade_id, parse_lighter_trade_id(trade).unwrap());
            assert_eq!(fill.last_qty.as_decimal(), trade.size);
        }

        if executed {
            assert!(terminal.is_empty());
        } else if order.status == LighterOrderStatus::CanceledExpired {
            assert!(
                matches!(terminal, [ExecutionEvent::Order(OrderEventAny::Expired(event))]
                if event.client_order_id == rig.cloid && event.venue_order_id == Some(venue))
            );
        } else {
            assert!(
                matches!(terminal, [ExecutionEvent::Order(OrderEventAny::Canceled(event))]
                if event.client_order_id == rig.cloid && event.venue_order_id == Some(venue))
            );
        }

        assert!(!rig.dispatch.order_identities.contains_key(&rig.cloid));
        assert!(rig.dispatch.terminals_pending.lock().is_empty());
        assert_eq!(hits.load(Ordering::Relaxed), usize::from(!stream));
        server.abort();
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum LateTerminalProbe {
        Query,
        Report,
        ReportTask,
        FullHistory,
        StaleFullHistory,
    }

    #[rstest]
    #[case::stream(None, false)]
    #[case::stream_after_retry_exhaustion(None, true)]
    #[case::report(Some(false), false)]
    #[case::report_task(Some(true), false)]
    #[tokio::test]
    async fn terminal_modify_refreshes_a_stale_hold(
        #[case] report_task: Option<bool>,
        #[case] exhausted: bool,
    ) {
        let (mut client, _, _) = create_execution_client();
        let mut rig = dispatcher_rig("STALE-TERMINAL-HOLD");
        let mut order = dispatcher_test_order(&rig, LighterOrderStatus::Open);
        accept_amend_test_order(&mut rig, &order, OrderType::Limit);
        let venue = VenueOrderId::new(&order.order_id);

        let mut trade = dispatcher_test_trade(&rig, true);
        trade.bid_id = order.order_index;
        trade.bid_id_str = Some(order.order_id.clone());
        trade.size = Decimal::new(30, 4);
        trade.usd_amount = trade.size * trade.price;
        dispatch_terminal_modify_test_trade(&rig, &trade, UnixNanos::from(2));
        assert!(matches!(drain_events(&mut rig.rx).as_slice(),
            [ExecutionEvent::Order(OrderEventAny::Filled(fill))]
            if fill.trade_id == parse_lighter_trade_id(&trade).unwrap()
                && fill.last_qty == Quantity::from("0.0030")));

        let pending = enqueue_amend_test_order(&mut client, &rig, venue);
        order.status = LighterOrderStatus::Canceled;
        order.remaining_base_amount = Decimal::ZERO;
        order.filled_base_amount = Decimal::new(20, 4);
        order.filled_quote_amount = order.filled_base_amount * trade.price;
        dispatch_reduce_frame(&rig, &order, false);

        let context = acked_probe_context(&client);
        assert!(
            resolve_acked_action(&pending, &context, failed_modify_tx(&pending))
                .await
                .unwrap()
        );
        assert!(matches!(drain_events(&mut rig.rx).as_slice(),
            [ExecutionEvent::Order(OrderEventAny::ModifyRejected(event))]
            if event.client_order_id == rig.cloid && event.venue_order_id == Some(venue)));
        assert_eq!(
            rig.dispatch.terminals_pending.lock()[&rig.cloid].order,
            order
        );

        let cmd = GenerateOrderStatusReport::new(
            UUID4::new(),
            UnixNanos::from(4),
            Some(rig.instrument_id),
            Some(rig.cloid),
            Some(venue),
            None,
            None,
            None,
        );

        if let Some(worker) = report_task {
            let mut foreign = order.clone();
            foreign.order_index += 1;
            foreign.order_id = foreign.order_index.to_string();
            foreign.client_order_index += 1;
            foreign.client_order_id = foreign.client_order_index.to_string();
            let (http, hits, server) = terminal_trades_server(&foreign, Vec::new()).await;
            client.http_client = http;
            let result = targeted_terminal_test_report(&client, &cmd, worker).await;

            assert_eq!(
                result.unwrap_err().to_string(),
                "Lighter order absence is unconfirmed while execution recovery is pending"
            );
            assert!(drain_events(&mut rig.rx).is_empty());
            assert_eq!(hits.load(Ordering::Relaxed), 0);
            server.abort();
        }

        order.filled_base_amount = trade.size;
        order.filled_quote_amount = trade.usd_amount;
        order.updated_at += 1;

        if exhausted {
            let mut late = trade.clone();
            late.trade_id += 1;
            late.trade_id_str = Some(late.trade_id.to_string());
            late.timestamp += 1;
            late.size = Decimal::new(10, 4);
            late.usd_amount = late.size * late.price;
            order.filled_base_amount += late.size;
            order.filled_quote_amount += late.usd_amount;
            let (http, hits, server) = terminal_trades_server(&order, vec![late.clone()]).await;
            client.http_client = http;

            {
                let mut terminals = rig.dispatch.terminals_pending.lock();
                let held = terminals.get_mut(&rig.cloid).unwrap();
                held.attempts = ACKED_ORDER_PROBE_ATTEMPTS;
                held.retry_at = time::Instant::now() + TERMINAL_FILL_DELAY;
            }

            dispatch_reduce_frame(&rig, &order, false);
            assert!(drain_events(&mut rig.rx).is_empty());
            recover_terminals(&acked_probe_context(&client), false).await;

            assert!(matches!(drain_events(&mut rig.rx).as_slice(),
                [ExecutionEvent::Order(OrderEventAny::Filled(fill)),
                ExecutionEvent::Order(OrderEventAny::Canceled(cancel))]
                if fill.trade_id == parse_lighter_trade_id(&late).unwrap()
                    && fill.venue_order_id == venue && fill.last_qty.as_decimal() == late.size
                    && cancel.client_order_id == rig.cloid && cancel.venue_order_id == Some(venue)));
            assert!(!rig.dispatch.order_identities.contains_key(&rig.cloid));
            assert!(rig.dispatch.terminals_pending.lock().is_empty());
            assert_eq!(hits.load(Ordering::Relaxed), 1);
            server.abort();
            return;
        }

        if let Some(worker) = report_task {
            let (http, hits, server) = terminal_trades_server(&order, Vec::new()).await;
            client.http_client = http;
            let _ = targeted_terminal_test_report(&client, &cmd, worker).await;
            assert_eq!(hits.load(Ordering::Relaxed), 0);
            server.abort();
        } else {
            dispatch_reduce_frame(&rig, &order, false);
        }

        assert!(matches!(drain_events(&mut rig.rx).as_slice(),
            [ExecutionEvent::Order(OrderEventAny::Canceled(event))]
            if event.client_order_id == rig.cloid && event.venue_order_id == Some(venue)));
        assert!(!rig.dispatch.order_identities.contains_key(&rig.cloid));
        assert!(rig.dispatch.terminals_pending.lock().is_empty());
    }

    async fn targeted_terminal_test_report(
        client: &LighterExecutionClient,
        cmd: &GenerateOrderStatusReport,
        worker: bool,
    ) -> anyhow::Result<Option<OrderStatusReport>> {
        if worker {
            let task = client.generate_order_status_report_task(cmd).unwrap();
            task.collection.await;
            (task.finish)()
        } else {
            client.generate_order_status_report(cmd).await
        }
    }

    #[rstest]
    #[tokio::test]
    async fn terminal_modify_keeps_newer_working_evidence_without_transaction_outcome() {
        let (mut client, _, _) = create_execution_client();
        let mut rig = dispatcher_rig("WORKING-AFTER-STALE-TERMINAL");
        let mut open = dispatcher_test_order(&rig, LighterOrderStatus::Open);
        accept_amend_test_order(&mut rig, &open, OrderType::Limit);
        let pending =
            enqueue_amend_test_order(&mut client, &rig, VenueOrderId::new(&open.order_id));

        let mut stale = open.clone();
        stale.status = LighterOrderStatus::Canceled;
        stale.remaining_base_amount = Decimal::ZERO;
        dispatch_reduce_frame(&rig, &stale, false);
        let old_open = open.clone();
        open.updated_at += 1;
        dispatch_reduce_frame(&rig, &open, false);
        dispatch_reduce_frame(&rig, &old_open, false);
        dispatch_reduce_frame(&rig, &stale, false);

        let (http, hits, server) = terminal_trades_server(&stale, Vec::new()).await;
        client.http_client = http;
        let context = acked_probe_context(&client);
        rig.dispatch
            .mark_modify_probe_exhausted(&rig.cloid, &pending);

        recover_terminal_modify(&stale, rig.cloid, &pending, &context)
            .await
            .unwrap();

        assert_eq!(
            rig.dispatch.order_events.lock()[&rig.cloid].order,
            Some(open)
        );
        assert!(drain_events(&mut rig.rx).is_empty());
        assert!(rig.dispatch.has_pending_modify(&rig.cloid));
        assert!(rig.dispatch.order_identities.contains_key(&rig.cloid));
        assert_eq!(hits.load(Ordering::Relaxed), 0);
        server.abort();
    }

    #[rstest]
    fn terminal_modify_uses_higher_fill_total_while_unresolved() {
        let (mut client, _, _) = create_execution_client();
        let mut rig = dispatcher_rig("LARGER-DEFERRED-TERMINAL");
        let mut order = dispatcher_test_order(&rig, LighterOrderStatus::Open);
        accept_amend_test_order(&mut rig, &order, OrderType::Limit);
        let venue = VenueOrderId::new(&order.order_id);
        let pending = enqueue_amend_test_order(&mut client, &rig, venue);

        let mut trade = dispatcher_test_trade(&rig, true);
        trade.bid_id = order.order_index;
        trade.bid_id_str = Some(order.order_id.clone());
        trade.size = Decimal::new(20, 4);
        trade.usd_amount = trade.size * trade.price;
        dispatch_terminal_modify_test_trade(&rig, &trade, UnixNanos::from(2));

        order.status = LighterOrderStatus::Canceled;
        order.remaining_base_amount = Decimal::ZERO;
        order.filled_base_amount = trade.size;
        order.filled_quote_amount = trade.usd_amount;
        dispatch_reduce_frame(&rig, &order, false);

        let stale = order.clone();
        order.filled_base_amount += Decimal::new(10, 4);
        order.filled_quote_amount = order.filled_base_amount * trade.price;
        order.updated_at += 1;
        dispatch_reduce_frame(&rig, &order, false);
        dispatch_reduce_frame(&rig, &stale, false);

        let context = acked_probe_context(&client);
        rig.dispatch
            .mark_modify_probe_exhausted(&rig.cloid, &pending);
        assert_eq!(
            release_terminal_modify(&stale, rig.cloid, &pending, &context).unwrap(),
            ControlFlow::Continue(())
        );
        assert!(drain_events(&mut rig.rx).is_empty());

        trade.trade_id += 1;
        trade.trade_id_str = Some(trade.trade_id.to_string());
        trade.timestamp += 1;
        trade.size = Decimal::new(10, 4);
        trade.usd_amount = trade.size * trade.price;
        dispatch_terminal_modify_test_trade(&rig, &trade, UnixNanos::from(4));
        assert_eq!(
            release_terminal_modify(&stale, rig.cloid, &pending, &context).unwrap(),
            ControlFlow::Break(())
        );

        assert!(matches!(drain_events(&mut rig.rx).as_slice(),
            [ExecutionEvent::Order(OrderEventAny::Filled(first)),
            ExecutionEvent::Order(OrderEventAny::Filled(last)),
            ExecutionEvent::Order(OrderEventAny::Canceled(cancel))]
            if first.last_qty == Quantity::from("0.0020") && first.venue_order_id == venue
                && last.trade_id == parse_lighter_trade_id(&trade).unwrap()
                && last.last_qty.as_decimal() == trade.size && last.venue_order_id == venue
                && cancel.client_order_id == rig.cloid && cancel.venue_order_id == Some(venue)));
        assert!(!rig.dispatch.has_pending_modify(&rig.cloid));
        assert!(!rig.dispatch.order_identities.contains_key(&rig.cloid));
    }

    #[rstest]
    #[tokio::test]
    async fn terminal_modify_retains_recovery_requested_during_trade_lookup() {
        let (mut client, _, _) = create_execution_client();
        let mut rig = dispatcher_rig("TERMINAL-UPDATE-DURING-LOOKUP");
        let mut order = dispatcher_test_order(&rig, LighterOrderStatus::Open);
        accept_amend_test_order(&mut rig, &order, OrderType::Limit);
        let venue = VenueOrderId::new(&order.order_id);
        let pending = enqueue_amend_test_order(&mut client, &rig, venue);
        order.status = LighterOrderStatus::Canceled;
        order.remaining_base_amount = Decimal::ZERO;
        order.filled_base_amount = Decimal::new(20, 4);

        let mut first = dispatcher_test_trade(&rig, true);
        first.bid_id = order.order_index;
        first.bid_id_str = Some(order.order_id.clone());
        first.size = order.filled_base_amount;
        first.usd_amount = first.size * first.price;
        order.filled_quote_amount = first.usd_amount;
        dispatch_reduce_frame(&rig, &order, false);

        let mut latest = order.clone();
        let mut last = first.clone();
        last.trade_id += 1;
        last.trade_id_str = Some(last.trade_id.to_string());
        last.timestamp += 1;
        last.size = Decimal::new(10, 4);
        last.usd_amount = last.size * last.price;
        latest.filled_base_amount += last.size;
        latest.filled_quote_amount += last.usd_amount;
        latest.updated_at += 1;

        let started = Arc::new(tokio::sync::Notify::new());
        let respond = Arc::new(tokio::sync::Notify::new());
        let hits = Arc::new(AtomicUsize::new(0));

        let app = Router::new()
            .route(
                "/api/v1/tx",
                get(|| async {
                    axum::Json(serde_json::json!({"code":21500,"message":"transaction not found"}))
                }),
            )
            .route(
                "/api/v1/trades",
                get({
                    let started = Arc::clone(&started);
                    let respond = Arc::clone(&respond);
                    let hits = Arc::clone(&hits);
                    let first = first.clone();
                    let last = last.clone();
                    move || {
                        let (started, respond, hits) =
                            (started.clone(), respond.clone(), hits.clone());
                        let (first, last) = (first.clone(), last.clone());

                        async move {
                            let trades = if hits.fetch_add(1, Ordering::Relaxed) == 0 {
                                started.notify_one();
                                respond.notified().await;
                                vec![first]
                            } else {
                                vec![first, last]
                            };

                            axum::Json(serde_json::json!({"code":200,"trades":trades}))
                        }
                    }
                }),
            );

        let server = serve_child_reports(&mut client, app).await;
        let context = acked_probe_context(&client);
        rig.dispatch
            .mark_modify_probe_exhausted(&rig.cloid, &pending);
        assert!(rig.dispatch.request_terminal_modify_recovery(&rig.cloid));

        let (result, ()) = tokio::join!(
            recover_terminal_modify(&order, rig.cloid, &pending, &context),
            async {
                tokio::time::timeout(Duration::from_secs(2), started.notified())
                    .await
                    .unwrap();
                dispatch_reduce_frame(&rig, &latest, false);
                assert!(recover_modify_from_order(&latest, &context));
                respond.notify_one();
            }
        );
        result.unwrap();
        assert!(drain_events(&mut rig.rx).is_empty());

        recover_terminals(&context, false).await;

        assert_eq!(hits.load(Ordering::Relaxed), 2);
        assert!(matches!(drain_events(&mut rig.rx).as_slice(),
            [ExecutionEvent::Order(OrderEventAny::Filled(a)),
            ExecutionEvent::Order(OrderEventAny::Filled(b)),
            ExecutionEvent::Order(OrderEventAny::Canceled(cancel))]
            if a.trade_id == parse_lighter_trade_id(&first).unwrap()
                && b.trade_id == parse_lighter_trade_id(&last).unwrap()
                && a.last_qty.as_decimal() == first.size && b.last_qty.as_decimal() == last.size
                && cancel.client_order_id == rig.cloid && cancel.venue_order_id == Some(venue)));
        assert!(!rig.dispatch.has_pending_modify(&rig.cloid));
        server.abort();
    }

    #[rstest]
    #[case::stream(false, false)]
    #[case::reconciliation(true, false)]
    #[case::already_applied_trade(false, true)]
    #[tokio::test]
    async fn terminal_modify_publishes_venue_reduction_before_closing_fill(
        #[case] reconciliation: bool,
        #[case] already_applied: bool,
    ) {
        let (mut client, cache, _) = create_execution_client();
        let mut rig = dispatcher_rig("TERMINAL-MODIFY-REDUCTION");
        let mut order = dispatcher_test_order(&rig, LighterOrderStatus::Open);
        accept_amend_test_order(&mut rig, &order, OrderType::Limit);
        let venue = VenueOrderId::new(&order.order_id);
        let cancel_id = UUID4::new();
        let cached = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(trader_id())
            .strategy_id(strategy_id())
            .instrument_id(rig.instrument_id)
            .client_order_id(rig.cloid)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.0050"))
            .price(Price::from("2352.74"))
            .build();
        cache_pending_cancel_order(&cache, cached, venue, Some(cancel_id));

        let mut trade = dispatcher_test_trade(&rig, true);
        trade.bid_id = order.order_index;
        trade.bid_id_str = Some(order.order_id.clone());
        trade.size = Decimal::new(25, 4);
        trade.usd_amount = trade.size * trade.price;

        if already_applied {
            dispatch_terminal_modify_test_trade(&rig, &trade, UnixNanos::from(1));
            let events = drain_events(&mut rig.rx);

            let [ExecutionEvent::Order(fill @ OrderEventAny::Filled(_))] = events.as_slice() else {
                panic!("Expected real trade, was {events:?}");
            };

            assert_eq!(
                cache.borrow_mut().update_order(fill).unwrap().filled_qty(),
                Quantity::from("0.0025")
            );
        }

        let pending = enqueue_amend_test_order(&mut client, &rig, venue);
        rig.dispatch
            .register_cancel_command(rig.cloid, cancel_id, true);
        rig.dispatch
            .promote_pending_cancel(&rig.cloid, cancel_id, 0, 20, true);
        order.status = LighterOrderStatus::Filled;
        order.filled_base_amount = trade.size;
        order.filled_quote_amount = trade.usd_amount;
        order.remaining_base_amount = Decimal::ZERO;
        dispatch_lighter_order(
            &order,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(2),
        );

        let context = acked_probe_context(&client);
        assert!(
            resolve_acked_action(&pending, &context, failed_modify_tx(&pending))
                .await
                .unwrap()
        );
        let events = drain_events(&mut rig.rx);

        let [
            ExecutionEvent::Order(OrderEventAny::ModifyRejected(rejected)),
            remaining @ ..,
        ] = events.as_slice()
        else {
            panic!("Expected modify rejection, was {events:?}");
        };

        assert_eq!(rejected.client_order_id, rig.cloid);
        assert_eq!(rejected.venue_order_id, Some(venue));

        if already_applied {
            let [ExecutionEvent::Order(update @ OrderEventAny::Updated(updated))] = remaining
            else {
                panic!("Expected closing quantity reduction, was {remaining:?}");
            };

            assert_eq!(updated.quantity, Quantity::from("0.0025"));
            assert_eq!(rig.dispatch.pending_cancel_nonce(&rig.cloid), None);
            assert!(!rig.dispatch.order_identities.contains_key(&rig.cloid));
            assert!(order_shape_pending(&client.core, &rig.dispatch, &rig.cloid));
            assert!(
                execution_instruments_pending(&client.core, &rig.dispatch)
                    .contains(&rig.instrument_id)
            );
            assert_eq!(
                cache.borrow_mut().update_order(update).unwrap().status(),
                OrderStatus::Filled
            );
            assert!(!order_shape_pending(
                &client.core,
                &rig.dispatch,
                &rig.cloid
            ));
            assert!(execution_instruments_pending(&client.core, &rig.dispatch).is_empty());
            return;
        }

        assert!(remaining.is_empty());
        assert_eq!(rig.dispatch.pending_cancel_nonce(&rig.cloid), Some((0, 20)));

        let new_cancel_id = UUID4::new();
        client
            .cancel_order(CancelOrder::new(
                trader_id(),
                Some(client_id()),
                strategy_id(),
                rig.instrument_id,
                rig.cloid,
                Some(venue),
                new_cancel_id,
                UnixNanos::from(3),
                None,
                None,
                None,
            ))
            .unwrap();
        assert!(matches!(drain_events(&mut rig.rx).as_slice(),
            [ExecutionEvent::Order(OrderEventAny::CancelDenied(event))]
                if event.client_order_id == rig.cloid
                    && event.causation_id == Some(new_cancel_id)
                    && event.reason.as_str().contains("confirmed terminal state")));
        assert_eq!(rig.dispatch.pending_cancel_nonce(&rig.cloid), Some((0, 20)));

        if reconciliation {
            let instrument = LIGHTER_INSTRUMENT_CACHE
                .get(&rig.instrument_id)
                .unwrap()
                .value()
                .clone();
            let report = parse_ws_fill_report(
                &trade,
                TEST_ACCOUNT_INDEX_I64,
                &instrument,
                account_id(),
                UnixNanos::from(3),
            )
            .unwrap()
            .unwrap();

            let sweep = filter_fill_reports(
                &client.core,
                &rig.dispatch,
                FillSweep {
                    reports: vec![report],
                    trade_metadata: AHashMap::new(),
                    covers_window: true,
                    oldest_served: None,
                    withheld_instruments: AHashSet::new(),
                },
            );

            assert!(sweep.reports.is_empty());
            assert_eq!(
                sweep.withheld_instruments,
                AHashSet::from_iter([rig.instrument_id])
            );
            assert!(drain_events(&mut rig.rx).is_empty());
            let (http, hits, server) = terminal_trades_server(&order, vec![trade.clone()]).await;
            let mut context = context;
            context.http_client = http;
            recover_report_fills(&order, &context, false).await.unwrap();
            assert_eq!(hits.load(Ordering::Relaxed), 1);
            server.abort();
        } else {
            dispatch_terminal_modify_test_trade(&rig, &trade, UnixNanos::from(3));
        }

        let events = drain_events(&mut rig.rx);
        let qty = Quantity::from("0.0025");

        let [
            ExecutionEvent::Order(update @ OrderEventAny::Updated(updated)),
            ExecutionEvent::Order(fill @ OrderEventAny::Filled(filled)),
        ] = events.as_slice()
        else {
            panic!("Expected reduction before closing fill, was {events:?}");
        };

        assert_eq!(updated.client_order_id, rig.cloid);
        assert_eq!(updated.venue_order_id, Some(venue));
        assert_eq!(updated.quantity, qty);
        assert_eq!(filled.client_order_id, rig.cloid);
        assert_eq!(filled.venue_order_id, venue);
        assert_eq!(filled.last_qty, qty);
        assert_eq!(filled.trade_id, parse_lighter_trade_id(&trade).unwrap());
        assert_eq!(filled.reconciliation, reconciliation);
        assert_eq!(rig.dispatch.pending_cancel_nonce(&rig.cloid), None);
        assert!(!rig.dispatch.order_identities.contains_key(&rig.cloid));
        assert!(rig.dispatch.terminals_pending.lock().is_empty());
        cache.borrow_mut().update_order(update).unwrap();
        assert!(
            execution_instruments_pending(&client.core, &rig.dispatch).contains(&rig.instrument_id)
        );
        assert_eq!(
            cache.borrow_mut().update_order(fill).unwrap().status(),
            OrderStatus::Filled
        );
        assert!(execution_instruments_pending(&client.core, &rig.dispatch).is_empty());
    }

    #[rstest]
    #[case::modify_hold(true)]
    #[case::fill_hold(false)]
    #[tokio::test]
    async fn terminal_preserves_later_holds_and_emits_once(#[case] modify_pending: bool) {
        let mut rig = dispatcher_rig("TERMINAL-MODIFY");
        register_identity(&rig);
        rig.dispatch.mark_accepted_emitted(rig.cloid);
        let mut order = dispatcher_test_order(&rig, LighterOrderStatus::Canceled);
        let mut trade = dispatcher_test_trade(&rig, true);
        trade.bid_id = order.order_index;
        trade.bid_id_str = Some(order.order_id.clone());
        order.filled_base_amount = trade.size;
        dispatch_lighter_order(
            &order,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(1),
        );

        let command = ModifyOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            rig.instrument_id,
            rig.cloid,
            Some(VenueOrderId::new(&order.order_id)),
            None,
            Some(Price::from("2350.00")),
            None,
            UUID4::new(),
            UnixNanos::from(2),
            None,
            None,
            None,
        );

        let (mut client, _, _) = create_execution_client();
        client.dispatch = rig.dispatch.clone();
        client.emitter = rig.emitter.clone();
        assert!(!client.admit_modify_order(&command));
        assert!(matches!(drain_events(&mut rig.rx).as_slice(),
            [ExecutionEvent::Order(OrderEventAny::ModifyDenied(event))]
            if event.client_order_id == rig.cloid && event.causation_id == Some(command.command_id)
                && event.reason.as_str() == "Lighter cannot modify an order with a confirmed terminal state"));
        assert!(rig.dispatch.set_pending_modify_action(&command));
        dispatch_lighter_order(
            &order,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(3),
        );
        dispatch_lighter_trade(
            &trade,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            trader_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(4),
        );

        if !modify_pending {
            assert!(
                rig.dispatch
                    .clear_pending_modify_if_command(&rig.cloid, command.command_id)
            );
        }

        let (http_client, hits, server) = terminal_trades_server(&order, Vec::new()).await;
        let mut context = acked_probe_context(&client);
        context.http_client = http_client;
        context.dispatch = rig.dispatch.clone();
        context.registry = rig.registry.clone();
        context.emitter = rig.emitter.clone();

        for _ in 0..=ACKED_ORDER_PROBE_ATTEMPTS {
            recover_terminals(&context, true).await;
        }

        assert_eq!(hits.load(Ordering::Relaxed), ACKED_ORDER_PROBE_ATTEMPTS);

        {
            let mut events = rig.dispatch.order_events.lock();
            release_terminal(rig.cloid, true, &rig.dispatch, &rig.emitter, &events);
            assert!(drain_events(&mut rig.rx).is_empty());
            assert!(
                rig.dispatch
                    .terminals_pending
                    .lock()
                    .contains_key(&rig.cloid)
            );
            assert!(rig.dispatch.order_identities.contains_key(&rig.cloid));

            if modify_pending {
                assert!(
                    rig.dispatch
                        .clear_pending_modify_if_command(&rig.cloid, command.command_id)
                );
            }

            let deferred = events.remove(&rig.cloid).unwrap();
            flush_modify_events(
                rig.cloid,
                deferred,
                &rig.dispatch,
                &rig.emitter,
                &mut events,
            );
        }

        let events = drain_events(&mut rig.rx);
        assert_eq!(events.len(), 2);
        assert!(
            matches!(&events[0], ExecutionEvent::Order(OrderEventAny::Filled(fill)) if fill.trade_id == parse_lighter_trade_id(&trade).unwrap())
        );
        assert!(matches!(
            &events[1],
            ExecutionEvent::Order(OrderEventAny::Canceled(_))
        ));
        assert!(rig.dispatch.terminals_pending.lock().is_empty());
        assert!(rig.dispatch.order_events.lock().is_empty());
        assert!(!rig.dispatch.order_identities.contains_key(&rig.cloid));
        server.abort();
        let _ = server.await;
    }

    async fn terminal_trades_server(
        order: &LighterOrder,
        trades: Vec<LighterTrade>,
    ) -> (
        LighterHttpClient,
        Arc<AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        terminal_trades_server_with_tx_pause(order, trades, None).await
    }

    async fn terminal_trades_server_with_tx_pause(
        order: &LighterOrder,
        trades: Vec<LighterTrade>,
        tx_started: Option<Arc<tokio::sync::Notify>>,
    ) -> (
        LighterHttpClient,
        Arc<AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        let hits = Arc::new(AtomicUsize::new(0));
        let count = hits.clone();
        let order_index = order.order_index.to_string();
        let market_index = order.market_index.to_string();

        let raw = order.clone();

        let http_timeout = if tx_started.is_some() { 5 } else { 1 };

        let app = Router::new()
            .route(
                "/api/v1/tx",
                get(move || {
                    let tx_started = tx_started.clone();
                    async move {
                        if let Some(started) = tx_started {
                            started.notify_one();
                            std::future::pending::<()>().await;
                        }

                        axum::Json(
                            serde_json::json!({"code":21500,"message":"transaction not found"}),
                        )
                    }
                }),
            )
            .route(
                "/api/v1/accountActiveOrders",
                get(|| async { axum::Json(serde_json::json!({"code":200,"orders":[]})) }),
            )
            .route(
                "/api/v1/accountInactiveOrders",
                get(move || {
                    let raw = raw.clone();
                    async move { axum::Json(serde_json::json!({"code":200,"orders":[raw]})) }
                }),
            )
            .route(
                "/api/v1/trades",
                get(
                    move |headers: HeaderMap,
                          axum::extract::Query(query): axum::extract::Query<
                        BTreeMap<String, String>,
                    >| {
                        let trades = trades.clone();
                        let count = count.clone();
                        let order_index = order_index.clone();
                        let market_index = market_index.clone();

                        async move {
                            count.fetch_add(1, Ordering::Relaxed);
                            assert_eq!(query.get("order_index"), Some(&order_index));
                            assert_eq!(query.get("market_id"), Some(&market_index));
                            assert_eq!(
                                query.get("account_index"),
                                Some(&TEST_ACCOUNT_INDEX_I64.to_string())
                            );
                            assert_eq!(query.get("sort_by").map(String::as_str), Some("timestamp"));
                            assert_eq!(query.get("sort_dir").map(String::as_str), Some("desc"));
                            assert_eq!(query.get("limit").map(String::as_str), Some("100"));
                            assert!(!query.contains_key("from"));
                            assert!(
                                headers
                                    .get("authorization")
                                    .is_some_and(|auth| !auth.is_empty())
                            );
                            assert!(!query.contains_key("authorization"));
                            assert!(!query.contains_key("auth"));
                            axum::Json(serde_json::json!({"code":200,"trades":trades}))
                        }
                    },
                ),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let http_client = LighterHttpClient::new(
            LighterEnvironment::Testnet,
            Some(format!("http://{addr}")),
            http_timeout,
            None,
        )
        .unwrap();
        (http_client, hits, server)
    }

    #[rstest]
    #[case::recovered(true, false)]
    #[case::exhausted(false, false)]
    #[case::foreign_order(false, true)]
    #[tokio::test]
    async fn terminal_recovery_is_order_scoped_and_bounded(
        #[case] recovered: bool,
        #[case] foreign_order: bool,
    ) {
        let mut rig = dispatcher_rig("TERMINAL-RECOVERY");
        register_identity(&rig);
        rig.dispatch.mark_accepted_emitted(rig.cloid);
        let mut order = dispatcher_test_order(&rig, LighterOrderStatus::CanceledNotEnoughLiquidity);
        let mut trade = dispatcher_test_trade(&rig, true);
        trade.bid_id = order.order_index;
        trade.bid_id_str = Some(order.order_id.clone());
        trade.size = Decimal::from_str("0.0025").unwrap();
        order.filled_base_amount = trade.size;
        dispatch_lighter_order(
            &order,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(1),
        );

        let trades = if foreign_order {
            trade.bid_id += 1;
            trade.bid_id_str = Some(trade.bid_id.to_string());
            vec![trade]
        } else if recovered {
            vec![trade.clone(), trade]
        } else {
            Vec::new()
        };

        let (http_client, hits, server) = terminal_trades_server(&order, trades).await;
        let (client, _, _) = create_execution_client();
        let mut context = acked_probe_context(&client);
        context.http_client = http_client;
        context.dispatch = rig.dispatch.clone();
        context.registry = rig.registry.clone();
        context.emitter = rig.emitter.clone();
        recover_terminals(&context, false).await;
        assert_eq!(hits.load(Ordering::Relaxed), 0, "deadline must be honored");

        if foreign_order {
            let error =
                recover_terminal_trades(order.market_index, order.order_index, rig.cloid, &context)
                    .await
                    .unwrap_err();
            assert_eq!(
                error.to_string(),
                "Lighter terminal recovery returned a trade outside the requested order"
            );
            hits.store(0, Ordering::Relaxed);
        }

        let attempts = if recovered {
            1
        } else {
            ACKED_ORDER_PROBE_ATTEMPTS
        };

        for attempt in 1..=attempts {
            recover_terminals(&context, true).await;
            assert_eq!(hits.load(Ordering::Relaxed), attempt);

            if attempt < attempts {
                assert!(drain_events(&mut rig.rx).is_empty());
                assert_eq!(
                    rig.dispatch.terminals_pending.lock()[&rig.cloid].attempts,
                    attempt
                );
            }
        }

        let events = drain_events(&mut rig.rx);
        assert_eq!(events.len(), if recovered { 2 } else { 1 });

        if recovered {
            assert!(
                matches!(&events[0], ExecutionEvent::Order(OrderEventAny::Filled(fill))
                if fill.last_qty == Quantity::from("0.0025"))
            );
        }

        assert!(matches!(
            events.last(),
            Some(ExecutionEvent::Order(OrderEventAny::Canceled(_)))
        ));
        assert!(rig.dispatch.terminals_pending.lock().is_empty());
        recover_terminals(&context, true).await;
        assert!(drain_events(&mut rig.rx).is_empty());
        assert_eq!(hits.load(Ordering::Relaxed), attempts);
        server.abort();
        let _ = server.await;
    }

    #[rstest]
    #[case::reconnect(false)]
    #[case::stop(true)]
    #[tokio::test]
    async fn terminal_worker_recovers_immediately_on_lifecycle(
        #[case] stop: bool,
        #[values(false, true)] pending_modify: bool,
    ) {
        let (mut client, _, _) = create_execution_client();
        let mut rig = dispatcher_rig("TERMINAL-LIFECYCLE");
        let mut order = dispatcher_test_order(&rig, LighterOrderStatus::Open);
        accept_amend_test_order(&mut rig, &order, OrderType::Limit);
        let venue = VenueOrderId::new(&order.order_id);
        let pending = enqueue_amend_test_order(&mut client, &rig, venue);

        if pending_modify && !stop {
            rig.dispatch
                .mark_modify_probe_exhausted(&rig.cloid, &pending);
        } else if !pending_modify {
            assert!(rig.dispatch.clear_pending_modify_if_nonce(
                &rig.cloid,
                pending.connection_epoch,
                pending.nonce
            ));
        }

        order.status = LighterOrderStatus::CanceledExpired;
        let mut trade = dispatcher_test_trade(&rig, true);
        trade.bid_id = order.order_index;
        trade.bid_id_str = Some(order.order_id.clone());
        trade.size = Decimal::from_str("0.0025").unwrap();
        order.filled_base_amount = trade.size;
        dispatch_lighter_order(
            &order,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(1),
        );
        let (http_client, hits, server) = terminal_trades_server(&order, vec![trade]).await;
        client.http_client = http_client;
        let context = acked_probe_context(&client);

        if pending_modify {
            assert_eq!(recover_modify_from_order(&order, &context), !stop);
            rig.dispatch
                .clear_terminal_modify_recovery_request(&rig.cloid, &pending);
            assert!(
                rig.dispatch
                    .terminal_modify_recoveries(false, false)
                    .is_empty()
            );
        } else {
            rig.dispatch
                .terminals_pending
                .lock()
                .get_mut(&rig.cloid)
                .unwrap()
                .retry_at = time::Instant::now() + Duration::from_secs(3600);
        }

        client
            .terminal_recovery_handle
            .spawn(run_terminal_recovery(
                context,
                client.terminal_producers_stopped.clone(),
            ))
            .unwrap();

        if stop {
            client.stop().unwrap();
        } else {
            client.dispatch.terminals_recover.notify_one();
        }

        if !stop {
            wait_until_async(
                || async { !rig.dispatch.order_identities.contains_key(&rig.cloid) },
                Duration::from_secs(2),
            )
            .await;
            client.stop().unwrap();
        }

        client.finish_session_shutdown().await.unwrap();
        let events = drain_events(&mut rig.rx);
        assert_eq!(hits.load(Ordering::Relaxed), 1);
        assert_eq!(events.len(), 2);
        assert!(
            matches!(&events[0], ExecutionEvent::Order(OrderEventAny::Filled(fill))
            if fill.last_qty == Quantity::from("0.0025"))
        );
        assert!(
            matches!(&events[1], ExecutionEvent::Order(OrderEventAny::Expired(event))
            if event.ts_event == UnixNanos::from(1_777_941_383_900_000_000))
        );
        assert!(client.terminal_recovery_handle.is_none());
        assert!(rig.dispatch.terminals_pending.lock().is_empty());
        assert!(!rig.dispatch.has_pending_modify(&rig.cloid));
        server.abort();
        let _ = server.await;
    }

    #[rstest]
    #[case::restored(true, false)]
    #[case::reconciled(false, false)]
    #[case::declined(false, true)]
    fn terminal_preserves_applied_fills_and_post_only_state(
        #[case] restored: bool,
        #[case] declined: bool,
    ) {
        let mut rig = dispatcher_rig("TERMINAL-BASELINE");
        register_identity(&rig);
        let mut frame = dispatcher_test_order(&rig, LighterOrderStatus::Open);
        let instrument = LIGHTER_INSTRUMENT_CACHE
            .get(&rig.instrument_id)
            .unwrap()
            .value()
            .clone();
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(trader_id())
            .strategy_id(strategy_id())
            .instrument_id(rig.instrument_id)
            .client_order_id(rig.cloid)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.0050"))
            .price(Price::from("2352.74"))
            .post_only(true)
            .build();
        dispatch_lighter_order(
            &frame,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(1),
        );
        frame.price = Decimal::from_str("2353.00").unwrap();
        dispatch_lighter_order(
            &frame,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(2),
        );

        for event in drain_events(&mut rig.rx) {
            let ExecutionEvent::Order(event) = event else {
                panic!("expected order event");
            };

            order.apply(event).unwrap();
        }

        let mut first = dispatcher_test_trade(&rig, true);
        first.bid_id = frame.order_index;
        first.bid_id_str = Some(frame.order_id.clone());
        first.size = Decimal::from_str("0.0010").unwrap();
        let fill = parse_lighter_order_filled(
            &first,
            &instrument,
            &rig.dispatch.order_identity(&rig.cloid).unwrap(),
            rig.cloid,
            account_id(),
            trader_id(),
            TEST_ACCOUNT_INDEX_I64,
            UnixNanos::from(3),
        )
        .unwrap()
        .unwrap();
        let (mut client, cache, _) = create_execution_client();
        client.dispatch = rig.dispatch.clone();
        client.emitter = rig.emitter.clone();
        client.subscribe_applied_fills();
        cache
            .borrow_mut()
            .add_order(order.clone(), None, Some(client_id()), false)
            .unwrap();

        if !restored {
            let mut report = parse_ws_fill_report(
                &first,
                TEST_ACCOUNT_INDEX_I64,
                &instrument,
                account_id(),
                UnixNanos::from(3),
            )
            .unwrap()
            .unwrap();
            report.client_order_id = Some(rig.cloid);

            let sweep = finish_fill_reports(
                &client.core,
                &rig.dispatch,
                BTreeSet::new(),
                Ok(FillSweep {
                    reports: vec![report.clone()],
                    trade_metadata: AHashMap::new(),
                    covers_window: true,
                    oldest_served: None,
                    withheld_instruments: AHashSet::new(),
                }),
            )
            .unwrap();

            assert_eq!(
                rig.dispatch
                    .order_identity(&rig.cloid)
                    .unwrap()
                    .filled_qty(),
                Decimal::ZERO
            );
            assert_eq!(sweep.reports, vec![report.clone()]);
            assert!(sweep.covers_window);
            assert!(sweep.withheld_instruments.is_empty());
            assert!(!order_shape_pending(
                &client.core,
                &rig.dispatch,
                &rig.cloid
            ));
            assert_eq!(rig.dispatch.trade_source(fill.trade_id), None);

            let repeated = finish_fill_reports(
                &client.core,
                &rig.dispatch,
                BTreeSet::new(),
                Ok(FillSweep {
                    reports: vec![report.clone()],
                    trade_metadata: AHashMap::new(),
                    covers_window: true,
                    oldest_served: None,
                    withheld_instruments: AHashSet::new(),
                }),
            )
            .unwrap();

            assert_eq!(repeated.reports, vec![report]);
        }

        msgbus::publish_order_event(
            "events.order.S-001".into(),
            &OrderEventAny::Filled(fill.clone()),
        );
        assert_eq!(
            rig.dispatch
                .order_identity(&rig.cloid)
                .unwrap()
                .filled_qty(),
            Decimal::ZERO
        );

        if !declined {
            cache
                .borrow_mut()
                .update_order(&OrderEventAny::Filled(fill.clone()))
                .unwrap();
            msgbus::publish_order_event(
                "events.order.S-001".into(),
                &OrderEventAny::Filled(fill.clone()),
            );
            order.apply(OrderEventAny::Filled(fill.clone())).unwrap();
        }

        if restored {
            rig.dispatch = WsDispatchState::new();
            rig.dispatch.seed_order_restorations(vec![order.clone()]);
        }

        if !restored {
            assert_eq!(
                rig.dispatch
                    .order_identity(&rig.cloid)
                    .unwrap()
                    .filled_qty(),
                if declined { Decimal::ZERO } else { first.size }
            );
        }

        frame.status = LighterOrderStatus::CanceledPostOnly;
        frame.filled_base_amount = Decimal::from_str("0.0030").unwrap();
        dispatch_lighter_order(
            &frame,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(4),
        );
        let report =
            parse_ws_order_status_report(&frame, &instrument, account_id(), UnixNanos::from(4))
                .unwrap()
                .with_client_order_id(rig.cloid);
        assert!(!order_report_ready(
            &client.core,
            &rig.dispatch,
            &report,
            &[]
        ));
        assert_eq!(
            execution_instruments_pending(&client.core, &rig.dispatch),
            AHashSet::from_iter([rig.instrument_id])
        );
        dispatch_lighter_trade(
            &first,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            trader_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(5),
        );
        let recovered = drain_events(&mut rig.rx);

        if declined {
            assert_eq!(recovered.len(), 1);

            let ExecutionEvent::Order(OrderEventAny::Filled(recovered_fill)) = &recovered[0] else {
                panic!("discarded HTTP report must remain recoverable as a real fill");
            };

            assert_eq!(recovered_fill.trade_id, fill.trade_id);
            assert_eq!(recovered_fill.last_qty, fill.last_qty);
            cache
                .borrow_mut()
                .update_order(&OrderEventAny::Filled(recovered_fill.clone()))
                .unwrap();
            msgbus::publish_order_event(
                "events.order.S-001".into(),
                &OrderEventAny::Filled(recovered_fill.clone()),
            );
            order
                .apply(OrderEventAny::Filled(recovered_fill.clone()))
                .unwrap();
        } else {
            assert!(
                recovered.is_empty(),
                "historical fill must not repeat or release terminal"
            );
        }

        let mut second = first;
        second.trade_id += 1;
        second.trade_id_str = Some(second.trade_id.to_string());
        second.size = Decimal::from_str("0.0020").unwrap();
        dispatch_lighter_trade(
            &second,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            trader_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(6),
        );
        let events = drain_events(&mut rig.rx);
        assert_eq!(events.len(), 2);
        assert!(matches!(
            &events[0],
            ExecutionEvent::Order(OrderEventAny::Filled(_))
        ));
        assert!(matches!(
            &events[1],
            ExecutionEvent::Order(OrderEventAny::Canceled(_))
        ));

        for event in events {
            let ExecutionEvent::Order(event) = event else {
                panic!("expected order event");
            };

            order.apply(event).unwrap();
        }

        assert_eq!(order.status(), OrderStatus::Canceled);
        assert_eq!(order.filled_qty(), Quantity::from("0.0030"));
        assert_eq!(order.price(), Some(Price::from("2353.00")));
        assert_eq!(order.trade_ids().len(), 2);
        assert_eq!(
            rig.dispatch
                .order_identity(&rig.cloid)
                .unwrap()
                .filled_qty(),
            Decimal::from_str("0.0030").unwrap()
        );
    }

    #[rstest]
    #[case::paged(false)]
    #[case::repeated_cursor(true)]
    #[tokio::test]
    async fn terminal_recovery_paginates_without_duplicate_fills(#[case] repeat_cursor: bool) {
        let mut rig = dispatcher_rig("TERMINAL-PAGES");
        register_identity(&rig);
        rig.dispatch.mark_accepted_emitted(rig.cloid);
        let mut order = dispatcher_test_order(&rig, LighterOrderStatus::Canceled);
        order.filled_base_amount = Decimal::from_str("0.0030").unwrap();
        let mut first = dispatcher_test_trade(&rig, true);
        first.bid_id = order.order_index;
        first.bid_id_str = Some(order.order_id.clone());
        first.size = Decimal::from_str("0.0010").unwrap();
        let mut second = first.clone();
        second.trade_id += 1;
        second.trade_id_str = Some(second.trade_id.to_string());
        second.size = Decimal::from_str("0.0020").unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let count = hits.clone();

        let app = Router::new().route("/api/v1/trades", get(move |axum::extract::Query(query): axum::extract::Query<BTreeMap<String, String>>| {
            let first = first.clone();
            let second = second.clone();
            let count = count.clone();
            async move {
                count.fetch_add(1, Ordering::Relaxed);

                if let Some(cursor) = query.get("cursor") {
                    assert_eq!(cursor, "older");
                    axum::Json(serde_json::json!({"code":200,"trades":[first],"next_cursor":if repeat_cursor { Some("older") } else { None }}))
                } else {
                    axum::Json(serde_json::json!({"code":200,"trades":[second],"next_cursor":"older"}))
                }
            }
        }));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let (client, _, _) = create_execution_client();
        let mut context = acked_probe_context(&client);
        context.http_client = LighterHttpClient::new(
            LighterEnvironment::Testnet,
            Some(format!("http://{addr}")),
            1,
            None,
        )
        .unwrap();
        context.dispatch = rig.dispatch.clone();
        context.registry = rig.registry.clone();
        context.emitter = rig.emitter.clone();
        dispatch_lighter_order(
            &order,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(1),
        );
        let result =
            recover_terminal_trades(order.market_index, order.order_index, rig.cloid, &context)
                .await;
        assert_eq!(hits.load(Ordering::Relaxed), 2);

        if repeat_cursor {
            assert_eq!(
                result.unwrap_err().to_string(),
                "Lighter terminal recovery repeated cursor"
            );
            assert!(drain_events(&mut rig.rx).is_empty());
            assert!(
                rig.dispatch
                    .terminals_pending
                    .lock()
                    .contains_key(&rig.cloid)
            );
        } else {
            result.unwrap();
            let events = drain_events(&mut rig.rx);
            assert_eq!(events.len(), 3);
            assert!(
                matches!(&events[0], ExecutionEvent::Order(OrderEventAny::Filled(fill)) if fill.last_qty == Quantity::from("0.0010"))
            );
            assert!(
                matches!(&events[1], ExecutionEvent::Order(OrderEventAny::Filled(fill)) if fill.last_qty == Quantity::from("0.0020"))
            );
            assert!(matches!(
                &events[2],
                ExecutionEvent::Order(OrderEventAny::Canceled(_))
            ));
            assert!(rig.dispatch.terminals_pending.lock().is_empty());
        }

        server.abort();
        let _ = server.await;
    }

    #[rstest]
    #[case::normal(false, 0)]
    #[case::interrupted_shutdown(true, 0)]
    #[case::interrupted_lookup(false, 1)]
    #[case::repeated_reconnect(false, ACKED_ORDER_PROBE_ATTEMPTS)]
    #[tokio::test]
    async fn terminal_shutdown_bounds_unresponsive_http(
        #[case] interrupted: bool,
        #[case] reconnects: usize,
    ) {
        let mut rig = dispatcher_rig("TERMINAL-TIMEOUT");
        register_identity(&rig);
        rig.dispatch.mark_accepted_emitted(rig.cloid);
        let mut order = dispatcher_test_order(&rig, LighterOrderStatus::CanceledExpired);
        order.filled_base_amount = Decimal::from_str("0.0025").unwrap();
        dispatch_lighter_order(
            &order,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(1),
        );
        let hits = Arc::new(AtomicUsize::new(0));
        let count = hits.clone();
        let app = Router::new().route(
            "/api/v1/trades",
            get(move || {
                count.fetch_add(1, Ordering::Relaxed);
                std::future::pending::<String>()
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let (mut client, _, _) = create_execution_client();
        client.http_client = LighterHttpClient::new(
            LighterEnvironment::Testnet,
            Some(format!("http://{addr}")),
            60,
            None,
        )
        .unwrap();
        client.dispatch = rig.dispatch.clone();
        client.registry = rig.registry.clone();
        client.emitter = rig.emitter.clone();
        let context = acked_probe_context(&client);

        client
            .terminal_recovery_handle
            .spawn(run_terminal_recovery(
                context,
                client.terminal_producers_stopped.clone(),
            ))
            .unwrap();

        for expected in 1..=reconnects {
            rig.dispatch.terminals_recover.notify_one();
            wait_until_async(
                || async { hits.load(Ordering::Relaxed) == expected },
                Duration::from_secs(2),
            )
            .await;
        }

        client.stop().unwrap();

        if interrupted {
            {
                let shutdown = client.finish_session_shutdown();
                tokio::pin!(shutdown);
                tokio::select! {
                    result = &mut shutdown => panic!("shutdown completed before blocked recovery: {result:?}"),
                    () = wait_until_async(|| async { hits.load(Ordering::Relaxed) == 1 }, Duration::from_secs(2)) => {},
                }
            }

            assert!(client.terminal_recovery_handle.is_some());
            assert!(client.terminal_producers_stopped.is_cancelled());
        }

        tokio::time::timeout(
            TERMINAL_SHUTDOWN_TIMEOUT + DISCONNECT_TIMEOUT,
            client.finish_session_shutdown(),
        )
        .await
        .unwrap()
        .unwrap();
        let events = drain_events(&mut rig.rx);
        assert_eq!(hits.load(Ordering::Relaxed), ACKED_ORDER_PROBE_ATTEMPTS);
        assert_eq!(events.len(), 1);
        assert!(
            matches!(&events[0], ExecutionEvent::Order(OrderEventAny::Expired(event))
            if event.client_order_id == rig.cloid)
        );
        assert!(rig.dispatch.terminals_pending.lock().is_empty());
        assert!(client.terminal_recovery_handle.is_none());
        server.abort();
        let _ = server.await;
    }

    #[rstest]
    #[case::query_terminal(0, 0)]
    #[case::query_deferred(0, 1)]
    #[case::cancel_terminal(1, 0)]
    #[case::cancel_deferred(1, 1)]
    #[case::query_partial(0, 2)]
    #[case::cancel_partial(1, 2)]
    #[case::create_partial(2, 2)]
    #[case::query_queued_fill(0, 3)]
    #[case::cancel_queued_fill(1, 3)]
    #[case::create_queued_fill(2, 3)]
    #[tokio::test]
    async fn terminal_blocks_http_order_publication(#[case] route: u8, #[case] phase: u8) {
        let (mut client, cache, mut rx) = create_execution_client();
        let instrument = register_test_instrument(&client, &cache);
        let id = ClientOrderId::from("TERMINAL-HTTP-BARRIER");
        let venue = VenueOrderId::from("123");
        let mut factory = test_order_factory();
        let cached = test_limit_order(&mut factory, instrument, id.as_str());
        let index = client.dispatch.register_create_identity(&cached).unwrap();
        client
            .dispatch
            .mark_order_submission(&id, TEST_SUBMISSION_NONCE);
        cache_accepted_order(&cache, cached, venue, Some(client_id()));
        client.dispatch.mark_accepted_emitted(id);
        let mut order = reconciliation_raw_order(index, venue, LighterOrderStatus::Canceled);
        order.filled_base_amount = Decimal::from_str("0.0025").unwrap();

        if phase >= 2 {
            order.status = LighterOrderStatus::Open;
            order.remaining_base_amount = order.initial_base_amount - order.filled_base_amount;

            if phase == 3 {
                let mut report =
                    reconciliation_fill_report(instrument, index, venue, "QUEUED-REAL-FILL");
                report.client_order_id = Some(id);
                report.last_qty = Quantity::from("0.0025");
                let identity = client.dispatch.order_identity(&id).unwrap();
                let cached = cache.borrow().order(&id).unwrap().clone();
                let inst = cache.borrow().instrument(&instrument).unwrap().clone();

                let OrderEventAny::Filled(fill) = TestOrderEventStubs::filled(
                    &cached,
                    &inst,
                    Some(report.trade_id),
                    None,
                    Some(report.last_px),
                    Some(report.last_qty),
                    None,
                    Some(report.commission),
                    None,
                    Some(account_id()),
                ) else {
                    panic!("expected fill");
                };

                assert!(!identity.has_publication());
                dispatch_lighter_fill(
                    fill,
                    &client.emitter,
                    &client.dispatch,
                    &client.dispatch.order_events.lock(),
                );
            }
        } else {
            dispatch_lighter_order(
                &order,
                &client.dispatch,
                &client.emitter,
                &client.registry,
                account_id(),
                Some(TEST_ACCOUNT_INDEX_I64),
                UnixNanos::from(1),
            );
            assert!(client.dispatch.terminals_pending.lock().contains_key(&id));

            if phase == 1 {
                client.dispatch.terminals_pending.lock().remove(&id);
                client
                    .dispatch
                    .order_events
                    .lock()
                    .entry(id)
                    .or_default()
                    .store_order(&order);
            }
        }

        let app = Router::new()
            .route(
                "/api/v1/accountActiveOrders",
                get(|| async { axum::Json(serde_json::json!({"code":200,"orders":[]})) }),
            )
            .route(
                "/api/v1/accountInactiveOrders",
                get(move || {
                    let order = order.clone();
                    async move { axum::Json(serde_json::json!({"code":200,"orders":[order]})) }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        client.http_client = LighterHttpClient::new(
            LighterEnvironment::Testnet,
            Some(format!("http://{addr}")),
            1,
            None,
        )
        .unwrap();

        if route == 1 {
            enqueue_cancel(&client, instrument, id, venue, 12);
            let pending = client.dispatch.pop_pending_sendtx_head().unwrap();
            assert!(
                !recover_acked_action_report(&pending, &acked_probe_context(&client))
                    .await
                    .unwrap()
            );
            assert_eq!(client.dispatch.pending_cancel_nonce(&id), Some((0, 12)));
        } else if route == 2 {
            let cached = cache.borrow().order(&id).unwrap().clone();

            let probe = AckedOrderProbe {
                command_id: None,
                order: Box::new(cached),
                client_order_index: index,
                connection_epoch: Some(0),
                nonce: TEST_SUBMISSION_NONCE,
                api_key_index: TEST_API_KEY_INDEX,
                tx_hash: "create-probe".to_string(),
                submitted_at: UnixNanos::default(),
                expected_delay_ms: 0,
            };

            assert!(!probe_acked_create_report(&probe, &acked_probe_context(&client), 1).await);
        } else {
            client
                .query_order(QueryOrder::new(
                    trader_id(),
                    Some(client_id()),
                    strategy_id(),
                    instrument,
                    id,
                    Some(venue),
                    UUID4::new(),
                    UnixNanos::from(2),
                    None,
                    None,
                    None,
                ))
                .unwrap();
            client.pending_tasks.begin_shutdown();
            client
                .pending_tasks
                .finish_shutdown(Duration::from_secs(2), DISCONNECT_TIMEOUT)
                .await
                .unwrap();
        }

        let events = drain_events(&mut rx);
        assert_eq!(events.len(), usize::from(phase == 3));
        assert_eq!(
            cache.borrow().order(&id).unwrap().filled_qty(),
            Quantity::from("0.0000")
        );

        if phase == 3 {
            assert!(matches!(
                &events[0],
                ExecutionEvent::Order(OrderEventAny::Filled(_))
            ));
        }

        assert!(client.dispatch.order_identities.contains_key(&id));
        server.abort();
        let _ = server.await;
    }

    #[rstest]
    #[case::normal(false, false)]
    #[case::interrupted(true, false)]
    #[case::incomplete(false, true)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn terminal_shutdown_drains_after_producer_drop(
        #[case] interrupted: bool,
        #[case] incomplete: bool,
    ) {
        let mut rig = dispatcher_rig("TERMINAL-LATE-PRODUCER");
        register_identity(&rig);
        rig.dispatch.mark_accepted_emitted(rig.cloid);
        let mut order = dispatcher_test_order(&rig, LighterOrderStatus::CanceledExpired);
        let mut trade = dispatcher_test_trade(&rig, true);
        trade.bid_id = order.order_index;
        trade.bid_id_str = Some(order.order_id.clone());
        order.filled_base_amount = trade.size;
        let (http_client, hits, server) = terminal_trades_server(&order, vec![trade]).await;
        let (mut client, _, _) = create_execution_client();
        client.http_client = http_client;
        client.dispatch = rig.dispatch.clone();
        client.registry = rig.registry.clone();
        client.emitter = rig.emitter.clone();
        client.subscribe_applied_fills();
        let context = acked_probe_context(&client);

        client
            .terminal_recovery_handle
            .spawn(run_terminal_recovery(
                context.clone(),
                client.terminal_producers_stopped.clone(),
            ))
            .unwrap();
        let (ready, started) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::sync_channel::<()>(1);

        client
            .pending_tasks
            .spawn(async move {
                let _guard = TaskGroupGuard::new(&[], move || {
                    dispatch_lighter_order(
                        &order,
                        &context.dispatch,
                        &context.emitter,
                        &context.registry,
                        account_id(),
                        Some(TEST_ACCOUNT_INDEX_I64),
                        UnixNanos::from(2),
                    );
                });

                ready.send(()).unwrap();

                if incomplete {
                    released.recv().unwrap();
                } else {
                    std::future::pending::<()>().await;
                }
            })
            .unwrap();

        started.await.unwrap();
        client.stop().unwrap();

        if interrupted {
            assert!(
                tokio::time::timeout(Duration::from_millis(20), client.finish_session_shutdown())
                    .await
                    .is_err()
            );
            assert!(!client.terminal_producers_stopped.is_cancelled());
            assert!(client.terminal_recovery_handle.is_some());
            assert!(!client.pending_tasks.is_empty());
        }

        if incomplete {
            assert!(client.finish_session_shutdown().await.is_err());
            assert!(!client.terminal_producers_stopped.is_cancelled());
            assert!(client.terminal_recovery_handle.is_some());
            assert!(!client.pending_tasks.is_empty());
            assert!(client.fills_applied.is_some());
            release.send(()).unwrap();
        }

        client.finish_session_shutdown().await.unwrap();
        let events = drain_events(&mut rig.rx);
        assert_eq!(hits.load(Ordering::Relaxed), 1);
        assert_eq!(events.len(), 2);
        assert!(matches!(
            &events[0],
            ExecutionEvent::Order(OrderEventAny::Filled(_))
        ));
        assert!(matches!(
            &events[1],
            ExecutionEvent::Order(OrderEventAny::Expired(_))
        ));
        assert!(rig.dispatch.terminals_pending.lock().is_empty());
        assert!(client.session_tasks_finished());
        assert!(client.fills_applied.is_none());
        server.abort();
        let _ = server.await;
    }

    #[rstest]
    #[case::canceled(LighterOrderStatus::Canceled, true, false, false)]
    #[case::expired(LighterOrderStatus::CanceledExpired, true, false, false)]
    #[case::missing_trade(LighterOrderStatus::Canceled, false, false, false)]
    #[case::canceled_bundle_first(LighterOrderStatus::Canceled, true, true, true)]
    #[case::canceled_mass_first(LighterOrderStatus::Canceled, true, true, false)]
    #[case::expired_bundle_first(LighterOrderStatus::CanceledExpired, true, true, true)]
    #[case::expired_mass_first(LighterOrderStatus::CanceledExpired, true, true, false)]
    #[case::early_missing_trade(LighterOrderStatus::Canceled, false, true, false)]
    #[tokio::test]
    async fn terminal_mass_status_pairs_missing_fills(
        #[case] status: LighterOrderStatus,
        #[case] complete: bool,
        #[case] early_timestamp: bool,
        #[case] bundle_first: bool,
    ) {
        let (mut rig, cache, mut engine, mut frame) = reduce_order_replay();
        cache
            .borrow_mut()
            .add_account(AccountAny::Margin(test_margin_account()))
            .unwrap();
        dispatch_reduce_frame(&rig, &frame, false);
        consume_reduce_events(&mut rig, &mut engine);
        let instrument = LIGHTER_INSTRUMENT_CACHE
            .get(&rig.instrument_id)
            .unwrap()
            .value()
            .clone();
        let mut first = dispatcher_test_trade(&rig, true);
        first.bid_id = frame.order_index;
        first.bid_id_str = Some(frame.order_id.clone());
        first.size = Decimal::from_str("0.0005").unwrap();
        first.usd_amount = first.size * first.price;
        let mut initial_fill = parse_ws_fill_report(
            &first,
            TEST_ACCOUNT_INDEX_I64,
            &instrument,
            account_id(),
            UnixNanos::from(2),
        )
        .unwrap()
        .unwrap();
        initial_fill.client_order_id = Some(rig.cloid);
        engine.reconcile_fill_report(&initial_fill);
        let mut second = first.clone();
        second.trade_id += 1;
        second.trade_id_str = Some(second.trade_id.to_string());
        second.timestamp += 1;
        second.size = Decimal::from_str("0.0010").unwrap();
        second.usd_amount = second.size * second.price;
        let second_id = parse_lighter_trade_id(&second).unwrap();

        frame.updated_at = if early_timestamp {
            second.timestamp - 2
        } else {
            second.timestamp + 1
        };

        let terminal_timestamp = UnixNanos::from(frame.updated_at as u64 * 1_000_000);
        frame.status = status;
        frame.filled_base_amount =
            Decimal::from_str(if complete { "0.0015" } else { "0.0020" }).unwrap();
        frame.filled_quote_amount = frame.filled_base_amount * frame.price;
        frame.remaining_base_amount = Decimal::ZERO;

        let mut client = create_execution_client_with_cache(cache.clone());
        client.registry = rig.registry.clone();
        client.emitter = rig.emitter.clone();
        client
            .dispatch
            .seed_order_restorations(vec![cache.borrow().order(&rig.cloid).unwrap().clone()]);
        client.dispatch.note_active_market(frame.market_index);

        let position = PositionStatusReport::new(
            account_id(),
            rig.instrument_id,
            PositionSide::Long,
            Quantity::from("0.0015"),
            UnixNanos::from(3),
            UnixNanos::from(3),
            None,
            None,
            None,
        );

        client
            .dispatch
            .replace_position_snapshot(&[position], &[], &[]);
        let server =
            serve_order_history(&mut client, frame, vec![first, second.clone(), second]).await;
        let mass = client.generate_mass_status(None).await.unwrap().unwrap();
        assert_eq!(
            mass.order_reports().len(),
            usize::from(complete && !early_timestamp)
        );
        let bundles = drain_events(&mut rig.rx);
        assert_eq!(bundles.len(), usize::from(complete && early_timestamp));
        assert_eq!(mass.fill_reports().values().map(Vec::len).sum::<usize>(), 2);
        assert_eq!(mass.position_reports().len(), usize::from(complete));
        let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::default()));
        let engine = Rc::new(RefCell::new(engine));
        engine
            .borrow_mut()
            .register_client(Box::new(client))
            .unwrap();
        let mut manager =
            ExecutionManager::new(clock, cache.clone(), ExecutionManagerConfig::default()).unwrap();
        let applied = Rc::new(RefCell::new(Vec::new()));
        let captured = applied.clone();
        let handler = TypedHandler::from(move |event: &OrderEventAny| {
            captured.borrow_mut().push(event.clone());
        });

        msgbus::subscribe_order_events(ORDER_EVENTS_PATTERN.into(), handler.clone(), None);
        let subscription = AppliedFillSubscription(handler);

        if bundle_first {
            for event in &bundles {
                let ExecutionEvent::Report(report) = event else {
                    panic!("expected bundled report")
                };

                engine.borrow_mut().reconcile_execution_report(report);
            }
        }

        manager.reconcile_execution_mass_status(&mass, &engine);

        if !bundle_first {
            for event in &bundles {
                let ExecutionEvent::Report(report) = event else {
                    panic!("expected bundled report")
                };

                engine.borrow_mut().reconcile_execution_report(report);
            }
        }

        drop(subscription);
        let applied = applied.take();
        assert_eq!(applied.len(), if complete { 2 } else { 1 });

        let OrderEventAny::Filled(fill) = &applied[0] else {
            panic!("expected real fill first")
        };

        assert_eq!(fill.trade_id, second_id);
        assert_eq!(fill.last_qty, Quantity::from("0.0010"));

        if complete {
            assert!(matches!(
                applied.last(),
                Some(OrderEventAny::Canceled(_) | OrderEventAny::Expired(_))
            ));
            assert_eq!(applied.last().unwrap().ts_event(), terminal_timestamp);
        }

        let cached = cache.borrow().order(&rig.cloid).unwrap().clone();
        assert_eq!(cached.filled_qty(), Quantity::from("0.0015"));
        assert_eq!(cached.trade_ids(), vec![&initial_fill.trade_id, &second_id]);
        assert_eq!(
            cached.status(),
            if !complete {
                OrderStatus::PartiallyFilled
            } else if status == LighterOrderStatus::CanceledExpired {
                OrderStatus::Expired
            } else {
                OrderStatus::Canceled
            }
        );
        assert!(
            nautilus_execution::reconciliation::inferred_reconciliation_trade_ids(&cached)
                .unwrap()
                .is_empty()
        );
        server.abort();
        let _ = server.await;
    }

    #[rstest]
    #[case::late_native(false, false, false)]
    #[case::late_native_with_collision(false, true, false)]
    #[case::standalone_then_bundled_with_collision(false, true, true)]
    #[case::booked_rest(true, false, false)]
    #[tokio::test(start_paused = true)]
    async fn external_cancel_after_partial_fill_preserves_terminal(
        #[case] booked: bool,
        #[case] collision: bool,
        #[case] standalone_first: bool,
    ) {
        let mut rig = dispatcher_rig("EXTERNAL-TERMINAL");
        let (_, mut terminal, mut trade) = startup_sell_fill(&rig);
        terminal.status = LighterOrderStatus::Canceled;
        terminal.initial_base_amount = trade.size * Decimal::TWO;

        let first = standalone_first.then(|| {
            let index = 42;
            terminal.client_order_index = index;
            terminal.client_order_id = index.to_string();
            trade.ask_client_id = index;
            trade.ask_client_id_str = Some(index.to_string());

            let mut first = trade.clone();
            first.size = Decimal::from_str("0.0010").unwrap();
            first.usd_amount = first.size * first.price;
            trade.trade_id += 1;
            trade.trade_id_str = Some(trade.trade_id.to_string());
            trade.timestamp += 1;
            trade.size -= first.size;
            trade.usd_amount = trade.size * trade.price;
            terminal.updated_at = trade.timestamp;
            first
        });

        let venue_order_id = VenueOrderId::new(&terminal.order_id);
        let trade_id = parse_lighter_trade_id(&trade).unwrap();
        let ts = UnixNanos::from_millis(trade.timestamp as u64);
        let instrument = LIGHTER_INSTRUMENT_CACHE
            .get(&rig.instrument_id)
            .unwrap()
            .value()
            .clone();
        let (mut client, cache, _) = create_execution_client();
        client.dispatch = rig.dispatch.clone();
        client.emitter = rig.emitter.clone();
        client.subscribe_applied_fills();
        cache
            .borrow_mut()
            .add_instrument(instrument.clone())
            .unwrap();
        cache
            .borrow_mut()
            .add_account(AccountAny::Margin(test_margin_account()))
            .unwrap();

        let colliding_cloid = ClientOrderId::new(venue_order_id.as_str());
        let local_venue_id = VenueOrderId::new("281476929510119");

        if collision {
            let mut factory = test_order_factory();
            let local = test_limit_order(&mut factory, rig.instrument_id, colliding_cloid.as_str());
            cache_pending_cancel_order(&cache, local, local_venue_id, None);
            rig.dispatch
                .venue_id_map
                .insert(colliding_cloid, VenueOrderBinding::Local(local_venue_id));
            rig.dispatch
                .register_cancel_command(colliding_cloid, UUID4::new(), true);
        }

        let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::default()));
        let engine = RefCell::new(ExecutionEngine::new(clock, cache.clone(), None));
        engine
            .borrow_mut()
            .register_client(Box::new(client))
            .unwrap();

        if let Some(first) = &first {
            replay_startup_trade(first, None, &rig.dispatch, &rig.emitter, &rig.registry, ts);
            replay_startup_execution(
                &mut rig,
                &engine,
                None,
                parse_lighter_trade_id(first).unwrap(),
            );
            let cache = cache.borrow();
            let cloid = cache.client_order_id(&venue_order_id).unwrap();
            let order = cache.order(cloid).unwrap();
            assert!(order.is_fill_report_order());
            assert_eq!(order.filled_qty(), Quantity::from("0.0010"));
        }

        if booked {
            let mut order =
                parse_ws_order_status_report(&terminal, &instrument, account_id(), ts).unwrap();
            order.order_status = OrderStatus::PartiallyFilled;
            let fill = parse_ws_fill_report(
                &trade,
                TEST_ACCOUNT_INDEX_I64,
                &instrument,
                account_id(),
                ts,
            )
            .unwrap()
            .unwrap();
            engine
                .borrow_mut()
                .reconcile_execution_report(&ExecutionReport::OrderWithFills(
                    Box::new(order),
                    vec![fill],
                ));
        }

        dispatch_reduce_frame(&rig, &terminal, false);

        if !booked {
            assert!(drain_events(&mut rig.rx).is_empty());
            tokio::time::advance(TERMINAL_FILL_DELAY).await;
            replay_startup_trade(&trade, None, &rig.dispatch, &rig.emitter, &rig.registry, ts);
        }

        replay_startup_execution(
            &mut rig,
            &engine,
            (!booked).then_some(OrderStatus::Canceled),
            trade_id,
        );

        let assert_external_order = |cache: &Cache| {
            let order = cache
                .order(cache.client_order_id(&venue_order_id).unwrap())
                .unwrap();
            assert_eq!(order.filled_qty(), Quantity::from("0.0050"));

            if let Some(first) = &first {
                let actual: Vec<_> = order
                    .events()
                    .into_iter()
                    .filter_map(|event| match event {
                        OrderEventAny::Filled(fill) => {
                            Some((fill.trade_id, fill.last_qty, fill.commission))
                        }
                        _ => None,
                    })
                    .collect();

                let expected = [first, &trade].map(|trade| {
                    let fill = parse_ws_fill_report(
                        trade,
                        TEST_ACCOUNT_INDEX_I64,
                        &instrument,
                        account_id(),
                        ts,
                    )
                    .unwrap()
                    .unwrap();
                    (fill.trade_id, fill.last_qty, Some(fill.commission))
                });

                assert_eq!(actual, expected);
            } else {
                assert_eq!(order.status(), OrderStatus::Canceled);
                assert_eq!(order.trade_ids(), vec![&trade_id]);
            }

            order.client_order_id()
        };

        let external_cloid = assert_external_order(&cache.borrow());

        if collision {
            let mut replay = parse_ws_fill_report(
                &trade,
                TEST_ACCOUNT_INDEX_I64,
                &instrument,
                account_id(),
                ts,
            )
            .unwrap()
            .unwrap();
            replay.client_order_id = Some(colliding_cloid);
            engine.borrow_mut().reconcile_fill_report(&replay);
            let cache = cache.borrow();
            assert_eq!(assert_external_order(&cache), external_cloid);
            let local = cache.order(&colliding_cloid).unwrap();
            assert_ne!(external_cloid, colliding_cloid);
            assert_eq!(local.venue_order_id(), Some(local_venue_id));
            assert_eq!(local.status(), OrderStatus::PendingCancel);
            assert_eq!(local.filled_qty(), Quantity::from("0.0000"));
            assert!(local.trade_ids().is_empty());
            assert_eq!(
                rig.dispatch.pending_order_action(&colliding_cloid),
                Some(PendingOrderAction::Cancel)
            );
        }
    }

    #[rstest]
    #[case::observed(0)]
    #[case::synced(1)]
    #[case::restored(2)]
    #[case::restored_child(3)]
    #[case::rejected_modify(4)]
    #[tokio::test]
    async fn terminal_inferred_fills_exhaust_without_replay(#[case] mode: u8) {
        let (mut rig, cache, mut engine, mut frame) = reduce_order_replay();

        cache
            .borrow_mut()
            .add_account(AccountAny::Margin(test_margin_account()))
            .unwrap();

        let mut client = create_execution_client_with_cache(cache.clone());
        client.dispatch = rig.dispatch.clone();
        client.emitter = rig.emitter.clone();
        client.registry = rig.registry.clone();

        if mode == 0 {
            client.subscribe_applied_fills();
        }

        dispatch_reduce_frame(&rig, &frame, false);
        consume_reduce_events(&mut rig, &mut engine);
        frame.filled_base_amount = Decimal::from_str("0.0010").unwrap();
        frame.remaining_base_amount -= frame.filled_base_amount;
        let instrument = LIGHTER_INSTRUMENT_CACHE
            .get(&rig.instrument_id)
            .unwrap()
            .value()
            .clone();
        let mut report =
            parse_ws_order_status_report(&frame, &instrument, account_id(), UnixNanos::from(2))
                .unwrap()
                .with_client_order_id(rig.cloid);
        report.order_status = OrderStatus::PartiallyFilled;
        engine.reconcile_order_status_report(&report);
        let mut cached = cache.borrow().order(&rig.cloid).unwrap().clone();
        let inferred =
            nautilus_execution::reconciliation::inferred_reconciliation_trade_ids(&cached).unwrap();
        assert_eq!(inferred.len(), 1);
        assert_eq!(cached.filled_qty(), Quantity::from("0.0010"));

        if mode == 1 {
            assert!(order_shape_pending(&client.core, &rig.dispatch, &rig.cloid));
        } else if mode >= 2 {
            if mode == 3 {
                let mut history = cached.events().into_iter().cloned().collect::<Vec<_>>();

                let OrderEventAny::Initialized(init) = &mut history[0] else {
                    panic!("expected initialization");
                };

                init.parent_order_id = Some(ClientOrderId::new("INFERRED-PARENT"));
                cached = OrderAny::from_events(history).unwrap();
                cache
                    .borrow_mut()
                    .add_order(cached.clone(), None, Some(client_id()), true)
                    .unwrap();
            }

            rig.dispatch = WsDispatchState::new();
            rig.dispatch.seed_order_restorations(vec![cached]);
            client.dispatch = rig.dispatch.clone();

            if mode == 3 {
                record_child_order_fills(&rig.dispatch, &rig.registry, &test_credential(), &frame);
                assert!(rig.dispatch.order_identity(&rig.cloid).is_none());
                assert_eq!(
                    execution_instruments_pending(&client.core, &client.dispatch),
                    AHashSet::from_iter([rig.instrument_id]),
                );
            }

            dispatch_reduce_frame(&rig, &frame, false);
            assert!(drain_events(&mut rig.rx).is_empty());
        }

        let positions_before = cache
            .borrow()
            .positions_open(None, None, None, None, None)
            .iter()
            .map(|position| position.quantity)
            .collect::<Vec<_>>();
        assert_eq!(positions_before, vec![Quantity::from("0.0010")]);
        let identity = rig.dispatch.order_identity(&rig.cloid).unwrap();
        assert!(identity.has_inferred_fills());
        assert_eq!(identity.filled_qty(), Decimal::ZERO);
        assert_eq!(rig.dispatch.trade_source(inferred[0]), None);
        assert_eq!(
            execution_instruments_pending(&client.core, &client.dispatch),
            AHashSet::from_iter([rig.instrument_id])
        );
        assert!(!order_report_ready(
            &client.core,
            &rig.dispatch,
            &report,
            &[]
        ));
        let mut trade = dispatcher_test_trade(&rig, true);
        trade.bid_id = frame.order_index;
        trade.bid_id_str = Some(frame.order_id.clone());
        trade.size = frame.filled_base_amount;
        let mut fill = parse_ws_fill_report(
            &trade,
            TEST_ACCOUNT_INDEX_I64,
            &instrument,
            account_id(),
            UnixNanos::from(3),
        )
        .unwrap()
        .unwrap();
        fill.client_order_id = Some(rig.cloid);
        frame.status = LighterOrderStatus::Canceled;
        frame.remaining_base_amount = Decimal::ZERO;

        let pending = (mode == 4).then(|| {
            let venue = VenueOrderId::new(&frame.order_id);
            enqueue_modify(&client, rig.instrument_id, rig.cloid, venue, 23);
            rig.dispatch.pop_pending_sendtx_head().unwrap()
        });

        dispatch_reduce_frame(&rig, &frame, false);
        assert!(drain_events(&mut rig.rx).is_empty());

        if let Some(pending) = pending {
            reject_modify_order(
                &rig.dispatch,
                &rig.emitter,
                &pending,
                &CommandFailure::venue_rejected("order already closed"),
                UnixNanos::from(4),
                true,
            );
            assert!(matches!(drain_events(&mut rig.rx).as_slice(),
                [ExecutionEvent::Order(OrderEventAny::ModifyRejected(event))]
                if event.client_order_id == rig.cloid));
            assert!(!rig.dispatch.terminals_pending.lock()[&rig.cloid].requires_complete_fills());
        }

        let (http, hits, server) = terminal_trades_server(&frame, vec![trade]).await;
        client.http_client = http;
        let context = acked_probe_context(&client);

        if mode == 3 {
            let command = GenerateOrderStatusReport::new(
                UUID4::new(),
                UnixNanos::from(4),
                Some(rig.instrument_id),
                Some(rig.cloid),
                Some(VenueOrderId::new(&frame.order_id)),
                None,
                None,
                None,
            );

            assert!(client.generate_order_status_report(&command).await.is_err());
            wait_until_async(
                || async {
                    client
                        .dispatch
                        .order_events
                        .lock()
                        .get(&rig.cloid)
                        .is_none_or(|entry| entry.recovery_epoch.is_none())
                },
                Duration::from_secs(6),
            )
            .await;
        }

        for attempt in 1..=ACKED_ORDER_PROBE_ATTEMPTS {
            recover_terminals(&context, true).await;
            let events = consume_reduce_events(&mut rig, &mut engine);

            if attempt < ACKED_ORDER_PROBE_ATTEMPTS {
                assert!(events.is_empty());
            } else {
                assert_eq!(events.len(), 1);
                assert!(
                    matches!(&events[0], OrderEventAny::Canceled(event) if event.ts_event == report.ts_last)
                );
            }
        }

        let sweep = finish_fill_reports(
            &client.core,
            &rig.dispatch,
            BTreeSet::new(),
            Ok(FillSweep {
                reports: vec![fill],
                trade_metadata: AHashMap::new(),
                covers_window: true,
                oldest_served: None,
                withheld_instruments: AHashSet::new(),
            }),
        )
        .unwrap();

        assert!(sweep.reports.is_empty());
        assert!(!sweep.covers_window);
        assert_eq!(
            sweep.withheld_instruments,
            AHashSet::from_iter([rig.instrument_id])
        );
        let cached = cache.borrow().order(&rig.cloid).unwrap().clone();
        assert_eq!(cached.filled_qty(), Quantity::from("0.0010"));
        assert_eq!(cached.trade_ids(), inferred.iter().collect::<Vec<_>>());
        assert_eq!(cached.status(), OrderStatus::Canceled);
        assert_eq!(
            cache
                .borrow()
                .positions_open(None, None, None, None, None)
                .iter()
                .map(|position| position.quantity)
                .collect::<Vec<_>>(),
            positions_before
        );
        assert_eq!(identity.filled_qty(), Decimal::ZERO);
        assert_eq!(hits.load(Ordering::Relaxed), ACKED_ORDER_PROBE_ATTEMPTS);
        assert!(rig.dispatch.terminals_pending.lock().is_empty());
        inferred_reconciliation_trade_ids(&cached).unwrap();
        assert_eq!(
            client
                .dispatch
                .order_events
                .lock()
                .get(&rig.cloid)
                .map_or(0, |entry| entry.fills.len()),
            0
        );
        client.dispatch.replace_position_snapshot(&[], &[], &[]);
        assert!(execution_instruments_pending(&client.core, &client.dispatch).is_empty());

        let command = GeneratePositionStatusReports::new(
            UUID4::new(),
            UnixNanos::from(5),
            Some(rig.instrument_id),
            None,
            None,
            None,
            None,
            None,
        );

        assert!(
            client
                .generate_position_status_reports(&command)
                .await
                .unwrap()
                .is_empty()
        );
        let task = client
            .generate_position_status_reports_task(&command)
            .unwrap();
        task.collection.await;
        assert!((task.finish)().unwrap().is_empty());
        let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::default()));

        let config = ExecutionManagerConfig {
            position_check_threshold_ns: DurationNanos::from_secs(0),
            ..ExecutionManagerConfig::default()
        };

        let mut manager = ExecutionManager::new(clock, cache.clone(), config).unwrap();
        for event in manager.check_positions_consistency(&[&client]).await {
            engine.process(&event);
        }

        assert_eq!(
            cache
                .borrow()
                .positions_open(None, None, None, None, None)
                .iter()
                .map(|position| position.signed_decimal_qty())
                .sum::<Decimal>(),
            Decimal::ZERO
        );
        assert_eq!(
            cache.borrow().order(&rig.cloid).unwrap().trade_ids(),
            inferred.iter().collect::<Vec<_>>()
        );
        assert_eq!(identity.filled_qty(), Decimal::ZERO);
        cache
            .borrow_mut()
            .purge_closed_orders(UnixNanos::from(u64::MAX), 0, false)
            .unwrap();
        assert!(cache.borrow().order(&rig.cloid).is_none());
        assert!(execution_instruments_pending(&client.core, &client.dispatch).is_empty());
        server.abort();
        let _ = server.await;
    }

    #[rstest]
    #[case::applied(true, false)]
    #[case::discarded(false, false)]
    #[case::venue_uuid(true, true)]
    fn terminal_tracks_engine_applied_reconciliation(
        #[case] applied: bool,
        #[case] venue_uuid: bool,
    ) {
        let (mut rig, cache, mut engine, mut frame) = reduce_order_replay();

        let mut client = create_execution_client_with_cache(cache.clone());
        client.dispatch = rig.dispatch.clone();
        client.emitter = rig.emitter.clone();
        client.subscribe_applied_fills();
        client.subscribe_applied_fills();
        dispatch_reduce_frame(&rig, &frame, false);
        consume_reduce_events(&mut rig, &mut engine);
        let mut trade = dispatcher_test_trade(&rig, true);
        trade.bid_id = frame.order_index;
        trade.bid_id_str = Some(frame.order_id.clone());
        trade.size = Decimal::from_str("0.0010").unwrap();

        if venue_uuid {
            trade.trade_id_str = Some("4b1da1f0-0d43-5a14-99b0-7245e76569af".to_string());
        }

        let instrument = LIGHTER_INSTRUMENT_CACHE
            .get(&rig.instrument_id)
            .unwrap()
            .value()
            .clone();
        let mut report = parse_ws_fill_report(
            &trade,
            TEST_ACCOUNT_INDEX_I64,
            &instrument,
            account_id(),
            UnixNanos::from(2),
        )
        .unwrap()
        .unwrap();
        report.client_order_id = Some(rig.cloid);

        for _ in 0..2 {
            let reports = finish_fill_reports(
                &client.core,
                &rig.dispatch,
                BTreeSet::new(),
                Ok(FillSweep {
                    reports: vec![report.clone()],
                    trade_metadata: AHashMap::new(),
                    covers_window: true,
                    oldest_served: None,
                    withheld_instruments: AHashSet::new(),
                }),
            )
            .unwrap();

            assert_eq!(reports.reports, vec![report.clone()]);
            assert!(!order_shape_pending(
                &client.core,
                &rig.dispatch,
                &rig.cloid
            ));
        }

        if applied {
            engine.reconcile_fill_report(&report);
        }

        let identity = rig.dispatch.order_identity(&rig.cloid).unwrap();
        assert_eq!(
            identity.filled_qty(),
            if applied { trade.size } else { Decimal::ZERO }
        );
        assert_eq!(
            rig.dispatch.trade_source(report.trade_id),
            if applied {
                Some(TradeDedupSource::Reconciliation)
            } else {
                None
            }
        );
        assert!(!identity.has_publication());
        frame.status = LighterOrderStatus::Canceled;
        frame.filled_base_amount = trade.size;
        frame.remaining_base_amount = Decimal::ZERO;
        dispatch_reduce_frame(&rig, &frame, false);

        if !applied {
            assert!(drain_events(&mut rig.rx).is_empty());
            dispatch_lighter_trade(
                &trade,
                &rig.dispatch,
                &rig.emitter,
                &rig.registry,
                account_id(),
                trader_id(),
                Some(TEST_ACCOUNT_INDEX_I64),
                UnixNanos::from(3),
            );
        }

        let events = consume_reduce_events(&mut rig, &mut engine);
        assert_eq!(events.len(), if applied { 1 } else { 2 });
        assert!(matches!(events.last(), Some(OrderEventAny::Canceled(_))));

        if !applied {
            assert!(
                matches!(&events[0], OrderEventAny::Filled(fill) if fill.trade_id == report.trade_id)
            );
        }

        let order = cache.borrow().order(&rig.cloid).unwrap().clone();
        assert_eq!(order.status(), OrderStatus::Canceled);
        assert_eq!(order.filled_qty(), Quantity::from("0.0010"));
        assert_eq!(order.trade_ids(), vec![&report.trade_id]);
        assert!(rig.dispatch.terminals_pending.lock().is_empty());
        frame.filled_base_amount += Decimal::from_str("0.0001").unwrap();
        dispatch_reduce_frame(&rig, &frame, false);
        assert!(drain_events(&mut rig.rx).is_empty());
    }

    #[rstest]
    #[case::drop(true)]
    #[case::shutdown(false)]
    #[tokio::test]
    async fn terminal_fill_subscription_detaches(#[case] drop_client: bool) {
        let (mut rig, cache, mut engine, frame) = reduce_order_replay();

        let mut client = create_execution_client_with_cache(cache.clone());
        client.dispatch = rig.dispatch.clone();
        client.subscribe_applied_fills();
        client.subscribe_applied_fills();
        dispatch_reduce_frame(&rig, &frame, false);
        consume_reduce_events(&mut rig, &mut engine);
        let mut report = reconciliation_fill_report(
            rig.instrument_id,
            frame.client_order_index,
            VenueOrderId::new(&frame.order_id),
            "APPLIED-FIRST",
        );
        report.client_order_id = Some(rig.cloid);
        report.last_qty = Quantity::from("0.0010");
        engine.reconcile_fill_report(&report);
        let identity = rig.dispatch.order_identity(&rig.cloid).unwrap();
        assert_eq!(identity.filled_qty(), Decimal::from_str("0.0010").unwrap());

        if !drop_client {
            client.stop().unwrap();
            client.finish_session_shutdown().await.unwrap();
            assert!(client.fills_applied.is_none());
        }

        drop(client);
        report.trade_id = TradeId::new("APPLIED-SECOND");
        engine.reconcile_fill_report(&report);
        assert_eq!(
            cache.borrow().order(&rig.cloid).unwrap().filled_qty(),
            Quantity::from("0.0020")
        );
        assert_eq!(identity.filled_qty(), Decimal::from_str("0.0010").unwrap());
        assert_eq!(rig.dispatch.trade_source(report.trade_id), None);
    }

    #[rstest]
    #[case::inline_cancel(0, LighterOrderStatus::Canceled)]
    #[case::worker_cancel(1, LighterOrderStatus::Canceled)]
    #[case::query_cancel(2, LighterOrderStatus::Canceled)]
    #[case::inline_expire(0, LighterOrderStatus::CanceledExpired)]
    #[case::worker_expire(1, LighterOrderStatus::CanceledExpired)]
    #[case::query_expire(2, LighterOrderStatus::CanceledExpired)]
    #[case::query_filled(2, LighterOrderStatus::Filled)]
    #[tokio::test]
    async fn terminal_query_recovers_missed_frames(
        #[case] route: u8,
        #[case] status: LighterOrderStatus,
    ) {
        let (mut rig, cache, mut engine, mut frame) = reduce_order_replay();
        cache
            .borrow_mut()
            .add_account(AccountAny::Margin(test_margin_account()))
            .unwrap();
        dispatch_reduce_frame(&rig, &frame, false);
        consume_reduce_events(&mut rig, &mut engine);

        let mut client = create_execution_client_with_cache(cache.clone());
        client.dispatch = rig.dispatch.clone();
        client.registry = rig.registry.clone();
        client.emitter = rig.emitter.clone();
        frame.status = status;
        let filled = status == LighterOrderStatus::Filled;
        let qty = Quantity::from(if filled { "0.0027" } else { "0.0010" });
        frame.filled_base_amount = qty.as_decimal();
        frame.filled_quote_amount = frame.filled_base_amount * frame.price;
        frame.remaining_base_amount = Decimal::ZERO;
        let mut trade = dispatcher_test_trade(&rig, true);
        trade.bid_id = frame.order_index;
        trade.bid_id_str = Some(frame.order_id.clone());
        trade.size = frame.filled_base_amount;
        trade.usd_amount = trade.size * trade.price;
        let trade_id = parse_lighter_trade_id(&trade).unwrap();
        let terminal_timestamp = UnixNanos::from(frame.updated_at as u64 * 1_000_000);
        let venue = VenueOrderId::from(frame.order_id.as_str());
        let raw = frame.clone();
        let hits = Arc::new(AtomicUsize::new(0));
        let counted = hits.clone();

        let app = Router::new()
            .route(
                "/api/v1/accountActiveOrders",
                get(|| async { axum::Json(serde_json::json!({"code":200,"orders":[]})) }),
            )
            .route(
                "/api/v1/accountInactiveOrders",
                get(move || {
                    let raw = raw.clone();
                    async move { axum::Json(serde_json::json!({"code":200,"orders":[raw]})) }
                }),
            )
            .route(
                "/api/v1/trades",
                get(move || {
                    let trade = trade.clone();
                    let counted = counted.clone();
                    async move {
                        counted.fetch_add(1, Ordering::Relaxed);
                        axum::Json(serde_json::json!({"code":200,"trades":[trade]}))
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        client.http_client = LighterHttpClient::new(
            LighterEnvironment::Testnet,
            Some(format!("http://{addr}")),
            1,
            None,
        )
        .unwrap();

        let command = GenerateOrderStatusReport::new(
            UUID4::new(),
            UnixNanos::from(4),
            Some(rig.instrument_id),
            Some(rig.cloid),
            Some(venue),
            None,
            None,
            None,
        );

        if filled && route == 2 {
            dispatch_reduce_frame(&rig, &frame, false);
            assert!(!client.dispatch.order_identities.contains_key(&rig.cloid));
        }

        let context = acked_probe_context(&client);

        let report = match route {
            0 => client.generate_order_status_report(&command).await.unwrap(),
            1 => {
                let task = client.generate_order_status_report_task(&command).unwrap();
                task.collection.await;
                (task.finish)().unwrap()
            }
            _ => {
                client
                    .query_order(QueryOrder::new(
                        trader_id(),
                        Some(client_id()),
                        strategy_id(),
                        rig.instrument_id,
                        rig.cloid,
                        Some(venue),
                        UUID4::new(),
                        UnixNanos::from(4),
                        None,
                        None,
                        None,
                    ))
                    .unwrap();
                client.pending_tasks.begin_shutdown();
                client
                    .pending_tasks
                    .finish_shutdown(Duration::from_secs(2), DISCONNECT_TIMEOUT)
                    .await
                    .unwrap();
                None
            }
        };

        if !filled || route != 2 {
            assert!(drain_events(&mut rig.rx).is_empty());
        }

        assert_eq!(
            client
                .dispatch
                .terminals_pending
                .lock()
                .contains_key(&rig.cloid),
            route == 2 && !filled
        );
        let applied = Rc::new(RefCell::new(Vec::new()));
        let captured = applied.clone();
        let handler = TypedHandler::from(move |event: &OrderEventAny| {
            captured.borrow_mut().push(event.clone());
        });

        msgbus::subscribe_order_events(ORDER_EVENTS_PATTERN.into(), handler.clone(), None);
        let subscription = AppliedFillSubscription(handler);

        if let Some(report) = report {
            assert_eq!(report.filled_qty, qty);

            let command = GenerateFillReports::new(
                UUID4::new(),
                UnixNanos::from(5),
                Some(rig.instrument_id),
                Some(venue),
                None,
                None,
                None,
                None,
                None,
            );

            let fills = client.generate_fill_reports(command).await.unwrap();
            let bundle = EngineExecutionReport::OrderWithFills(Box::new(report), fills);
            engine.reconcile_execution_report(&bundle);
        } else {
            if !filled {
                recover_terminals(&context, true).await;
            }

            consume_reduce_events(&mut rig, &mut engine);
        }

        drop(subscription);
        let events = applied.take();
        assert_eq!(events.len(), if filled { 1 } else { 2 });

        let OrderEventAny::Filled(fill) = &events[0] else {
            panic!("expected real fill first");
        };

        assert_eq!(fill.trade_id, trade_id);
        assert_eq!(fill.last_qty, qty);

        if !filled {
            assert!(matches!(
                events[1],
                OrderEventAny::Canceled(_) | OrderEventAny::Expired(_)
            ));
            assert_eq!(events[1].ts_event(), terminal_timestamp);
        }

        let cached = cache.borrow().order(&rig.cloid).unwrap().clone();
        assert_eq!(cached.trade_ids(), vec![&trade_id]);
        assert_eq!(cached.filled_qty(), qty);
        assert_eq!(hits.load(Ordering::Relaxed), 1);
        server.abort();
        let _ = server.await;
    }

    #[rstest]
    #[case::bulk_complete(true, 2)]
    #[case::targeted_complete(false, 2)]
    #[case::bulk_partial(true, 1)]
    #[case::targeted_partial(false, 1)]
    #[case::bulk_empty(true, 0)]
    #[case::targeted_empty(false, 0)]
    #[tokio::test]
    async fn terminal_targeted_reconciliation_recovers_offsetting_fills(
        #[case] bulk_report: bool,
        #[case] coverage: u8,
    ) {
        let (mut rig, cache, mut engine, mut buy) = reduce_order_replay();
        cache
            .borrow_mut()
            .add_account(AccountAny::Margin(test_margin_account()))
            .unwrap();
        dispatch_reduce_frame(&rig, &buy, false);
        consume_reduce_events(&mut rig, &mut engine);
        let sell_id = ClientOrderId::from("MISSED-SELL");
        let sell_order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(trader_id())
            .strategy_id(strategy_id())
            .instrument_id(rig.instrument_id)
            .client_order_id(sell_id)
            .side(OrderSide::Sell)
            .quantity(Quantity::from("0.0027"))
            .price(Price::from("2352.74"))
            .build();
        let sell_index = rig.dispatch.register_create_identity(&sell_order).unwrap();
        rig.dispatch
            .mark_order_submission(&sell_id, TEST_SUBMISSION_NONCE + 1);
        cache
            .borrow_mut()
            .add_order(sell_order, None, Some(client_id()), false)
            .unwrap();
        engine.process(&OrderEventAny::Submitted(OrderSubmitted::new(
            trader_id(),
            strategy_id(),
            rig.instrument_id,
            sell_id,
            account_id(),
            UUID4::new(),
            UnixNanos::from(1),
            UnixNanos::from(1),
            None,
        )));
        let mut sell = buy.clone();
        sell.order_index += 1;
        sell.order_id = sell.order_index.to_string();
        sell.client_order_index = sell_index;
        sell.client_order_id = sell_index.to_string();
        sell.is_ask = true;
        sell.side = Some(LighterOrderSide::Sell);
        dispatch_reduce_frame(&rig, &sell, false);
        consume_reduce_events(&mut rig, &mut engine);
        buy.status = LighterOrderStatus::Canceled;
        sell.status = LighterOrderStatus::CanceledExpired;

        for frame in [&mut buy, &mut sell] {
            frame.filled_base_amount = Decimal::from_str("0.0010").unwrap();
            frame.filled_quote_amount = frame.filled_base_amount * frame.price;
            frame.remaining_base_amount = Decimal::ZERO;
        }

        let mut buy_trade = dispatcher_test_trade(&rig, true);
        buy_trade.bid_id = buy.order_index;
        buy_trade.bid_id_str = Some(buy.order_id.clone());

        let qty = Quantity::from(match coverage {
            0 => "0.0000",
            1 => "0.0005",
            _ => "0.0010",
        });

        buy_trade.size = qty.as_decimal();
        buy_trade.usd_amount = buy_trade.size * buy_trade.price;
        let mut sell_trade = dispatcher_test_trade(&rig, false);
        sell_trade.trade_id += 1;
        sell_trade.trade_id_str = Some(sell_trade.trade_id.to_string());
        sell_trade.ask_id = sell.order_index;
        sell_trade.ask_id_str = Some(sell.order_id.clone());
        sell_trade.ask_client_id = sell_index;
        sell_trade.ask_client_id_str = Some(sell_index.to_string());
        sell_trade.size = buy_trade.size;
        sell_trade.usd_amount = sell_trade.size * sell_trade.price;
        buy.updated_at = buy_trade.timestamp + 1;
        sell.updated_at = sell_trade.timestamp + 1;

        let expected = [
            (
                rig.cloid,
                parse_lighter_trade_id(&buy_trade).unwrap(),
                OrderStatus::Canceled,
            ),
            (
                sell_id,
                parse_lighter_trade_id(&sell_trade).unwrap(),
                OrderStatus::Expired,
            ),
        ];

        let orders = vec![buy, sell];

        let trades = if coverage == 0 {
            Vec::new()
        } else {
            vec![buy_trade, sell_trade]
        };

        let history_hits = Arc::new(AtomicUsize::new(0));
        let hits = Arc::new(AtomicUsize::new(0));
        let counted = hits.clone();

        let app = Router::new()
            .route(
                "/api/v1/accountActiveOrders",
                get(|| async { axum::Json(serde_json::json!({"code":200,"orders":[]})) }),
            )
            .route(
                "/api/v1/accountInactiveOrders",
                get(move || {
                    let orders = orders.clone();
                    let history_hits = history_hits.clone();
                    async move {
                        let first = history_hits.fetch_add(1, Ordering::Relaxed) == 0;
                        let orders = if !bulk_report && first {
                            Vec::new()
                        } else {
                            orders
                        };

                        axum::Json(serde_json::json!({"code":200,"orders":orders}))
                    }
                }),
            )
            .route(
                "/api/v1/trades",
                get(move || {
                    let trades = trades.clone();
                    let counted = counted.clone();
                    async move {
                        counted.fetch_add(1, Ordering::Relaxed);
                        axum::Json(serde_json::json!({"code":200,"trades":trades}))
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let mut client = create_execution_client_with_cache(cache.clone());
        client.dispatch = rig.dispatch.clone();
        client.registry = rig.registry.clone();
        client.emitter = rig.emitter.clone();
        client.dispatch.note_active_market(TEST_MARKET_INDEX);
        client.dispatch.replace_position_snapshot(&[], &[], &[]);
        client.http_client = LighterHttpClient::new(
            LighterEnvironment::Testnet,
            Some(format!("http://{addr}")),
            1,
            None,
        )
        .unwrap();
        let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::default()));

        let config = ExecutionManagerConfig {
            open_check_lookback_mins: None,
            open_check_missing_retries: 0,
            open_check_open_only: false,
            open_check_threshold_ns: DurationNanos::from_secs(0),
            single_order_query_delay_ms: 0,
            ..ExecutionManagerConfig::default()
        };

        let mut manager = ExecutionManager::new(clock, cache.clone(), config).unwrap();
        assert!(
            cache
                .borrow()
                .positions_open(None, None, None, None, None)
                .is_empty()
        );
        let events = manager.check_open_orders(&[&client]).await;
        for event in &events {
            engine.process(event);
        }

        assert_eq!(hits.load(Ordering::Relaxed), 2);
        assert_eq!(events.len(), usize::from(coverage) * 2);

        for (id, trade_id, status) in expected {
            let order_events = events
                .iter()
                .filter(|event| event.client_order_id() == id)
                .collect::<Vec<_>>();

            if coverage > 0 {
                assert!(
                    matches!(order_events[0], OrderEventAny::Filled(fill) if fill.trade_id == trade_id && fill.last_qty == qty)
                );
            }

            if coverage == 2 {
                assert!(matches!(
                    order_events[1],
                    OrderEventAny::Canceled(_) | OrderEventAny::Expired(_)
                ));
            }

            let order = cache.borrow().order(&id).unwrap().clone();
            assert_eq!(
                order.status(),
                match coverage {
                    0 => OrderStatus::Accepted,
                    1 => OrderStatus::PartiallyFilled,
                    _ => status,
                }
            );
            assert_eq!(order.filled_qty(), qty);
            let trade_ids: Vec<_> = std::iter::once(&trade_id)
                .take(usize::from(coverage > 0))
                .collect();
            assert_eq!(order.trade_ids(), trade_ids);
            assert!(
                inferred_reconciliation_trade_ids(&order)
                    .unwrap()
                    .is_empty()
            );
        }

        assert_eq!(
            cache
                .borrow()
                .positions_open(None, None, None, None, None)
                .iter()
                .map(|position| position.signed_decimal_qty())
                .sum::<Decimal>(),
            Decimal::ZERO
        );
        assert!(drain_events(&mut rig.rx).is_empty());
        server.abort();
        let _ = server.await;
    }

    #[rstest]
    #[case::bulk_partial(true, false)]
    #[case::targeted_partial(false, false)]
    #[case::bulk_filled(true, true)]
    #[case::targeted_filled(false, true)]
    #[tokio::test]
    async fn terminal_reconciliation_preserves_real_fill_gate(
        #[case] bulk: bool,
        #[case] filled: bool,
    ) {
        let (mut rig, cache, mut engine, mut frame) = reduce_order_replay();
        cache
            .borrow_mut()
            .add_account(AccountAny::Margin(test_margin_account()))
            .unwrap();
        dispatch_reduce_frame(&rig, &frame, false);
        consume_reduce_events(&mut rig, &mut engine);

        frame.status = if filled {
            LighterOrderStatus::Filled
        } else {
            LighterOrderStatus::Open
        };

        let qty = Quantity::from(if filled { "0.0027" } else { "0.0010" });
        frame.filled_base_amount = qty.as_decimal();
        frame.filled_quote_amount = frame.filled_base_amount * frame.price;
        frame.remaining_base_amount = frame.initial_base_amount - frame.filled_base_amount;
        let mut trade = dispatcher_test_trade(&rig, true);
        trade.bid_id = frame.order_index;
        trade.bid_id_str = Some(frame.order_id.clone());
        trade.size = frame.filled_base_amount;
        trade.usd_amount = trade.size * trade.price;
        let trade_id = parse_lighter_trade_id(&trade).unwrap();
        let response_trade = trade.clone();
        let trade_hits = Arc::new(AtomicUsize::new(0));
        let hits = trade_hits.clone();
        let active = frame.clone();
        let inactive = frame.clone();
        let history_hits = Arc::new(AtomicUsize::new(0));
        let active_hits = history_hits.clone();

        let app = Router::new()
            .route(
                "/api/v1/trades",
                get(move || {
                    let trade = response_trade.clone();
                    let hits = hits.clone();
                    async move {
                        hits.fetch_add(1, Ordering::Relaxed);
                        axum::Json(serde_json::json!({"code":200,"trades":[trade]}))
                    }
                }),
            )
            .route(
                "/api/v1/accountActiveOrders",
                get(move || {
                    let active = active.clone();
                    let hits = active_hits.clone();

                    async move {
                        let orders =
                            if !filled && (bulk || hits.fetch_add(1, Ordering::Relaxed) > 0) {
                                vec![active]
                            } else {
                                Vec::new()
                            };

                        axum::Json(serde_json::json!({"code":200,"orders":orders}))
                    }
                }),
            )
            .route(
                "/api/v1/accountInactiveOrders",
                get(move || {
                    let inactive = inactive.clone();
                    let hits = history_hits.clone();
                    async move {
                        let orders = if filled && (bulk || hits.fetch_add(1, Ordering::Relaxed) > 0)
                        {
                            vec![inactive]
                        } else {
                            Vec::new()
                        };

                        axum::Json(serde_json::json!({"code":200,"orders":orders}))
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let mut client = create_execution_client_with_cache(cache.clone());
        client.dispatch = rig.dispatch.clone();
        client.registry = rig.registry.clone();
        client.emitter = rig.emitter.clone();
        client.dispatch.note_active_market(TEST_MARKET_INDEX);
        client.http_client = LighterHttpClient::new(
            LighterEnvironment::Testnet,
            Some(format!("http://{addr}")),
            1,
            None,
        )
        .unwrap();
        client.subscribe_applied_fills();
        let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::default()));

        let config = ExecutionManagerConfig {
            open_check_lookback_mins: None,
            open_check_missing_retries: 0,
            open_check_open_only: false,
            open_check_threshold_ns: DurationNanos::from_secs(0),
            single_order_query_delay_ms: 0,
            ..ExecutionManagerConfig::default()
        };

        let mut manager = ExecutionManager::new(clock, cache.clone(), config).unwrap();
        let events = manager.check_open_orders(&[&client]).await;
        assert!(
            events.is_empty(),
            "uncovered reports must not create inferred fills"
        );

        let command = GenerateOrderStatusReport::new(
            UUID4::new(),
            UnixNanos::from(4),
            Some(rig.instrument_id),
            Some(rig.cloid),
            Some(VenueOrderId::new(&frame.order_id)),
            None,
            None,
            None,
        );

        assert!(client.generate_order_status_report(&command).await.is_err());
        let task = client.generate_order_status_report_task(&command).unwrap();
        task.collection.await;
        assert!((task.finish)().is_err());
        assert_eq!(rig.rx.len(), usize::from(filled));
        assert_eq!(trade_hits.load(Ordering::Relaxed), usize::from(filled));
        dispatch_lighter_trade(
            &trade,
            &client.dispatch,
            &client.emitter,
            &client.registry,
            account_id(),
            trader_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(5),
        );
        consume_reduce_events(&mut rig, &mut engine);
        let report = client
            .generate_order_status_report(&command)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(report.filled_qty, qty);
        let cached = cache.borrow().order(&rig.cloid).unwrap().clone();
        assert_eq!(cached.trade_ids(), vec![&trade_id]);
        assert_eq!(cached.filled_qty(), qty);
        assert_eq!(
            cached.status(),
            if filled {
                OrderStatus::Filled
            } else {
                OrderStatus::PartiallyFilled
            }
        );
        assert!(
            inferred_reconciliation_trade_ids(&cached)
                .unwrap()
                .is_empty()
        );
        server.abort();
        let _ = server.await;
    }

    #[rstest]
    #[case::order_qty(false, false)]
    #[case::trade_id(true, false)]
    #[case::trade_id_with_unrelated_index(true, true)]
    fn unresolved_child_evidence_holds_later_fills_and_positions(
        #[case] from_trade: bool,
        #[case] unrelated_index: bool,
    ) {
        let (client, mut rig, mut frame, cache) = child_report_replay(true);
        let venue = VenueOrderId::new(&frame.order_id);
        let mut first = reconciliation_fill_report(
            rig.instrument_id,
            frame.client_order_index,
            venue,
            "EARLIER-CHILD-TRADE",
        );
        first.order_side = OrderSide::Buy;
        first.last_qty = Quantity::from("0.0010");
        first.ts_event = UnixNanos::from(10);
        let later_id = ClientOrderId::new("LATER-SAME-STRATEGY");
        let later_venue = VenueOrderId::new("710103");
        let later = later_order(rig.instrument_id, later_id);
        cache_accepted_order(&cache, later, later_venue, Some(client_id()));
        let later = cache.borrow().order_owned(&later_id).unwrap();
        client
            .dispatch
            .restore_reconciled_order(&later, 103, later_venue, false)
            .unwrap();
        let mut second =
            reconciliation_fill_report(rig.instrument_id, 103, later_venue, "LATER-ORDER-TRADE");
        second.order_side = OrderSide::Buy;
        second.ts_event = UnixNanos::from(20);

        let observed = if from_trade {
            ObservedChildFill::Trade(first.trade_id)
        } else {
            ObservedChildFill::Order(first.last_qty.as_decimal())
        };

        let observed_index = if unrelated_index {
            103
        } else {
            frame.client_order_index
        };

        client.dispatch.record_child_fill_evidence(
            observed_index,
            venue,
            rig.instrument_id,
            observed,
        );
        assert_eq!(
            client.dispatch.order_events.lock()[&rig.cloid].recovery_epoch,
            None
        );
        defer_reconciled_fill(&client.core, &client.dispatch, &second, None);

        {
            let mut events = client.dispatch.order_events.lock();
            assert_eq!(events[&later_id].fills[0].trade_id, second.trade_id);
            publish_child_recovery(rig.cloid, &mut events, &client.dispatch, &client.emitter);
        }

        assert!(drain_events(&mut rig.rx).is_empty());
        assert_eq!(
            execution_instruments_pending(&client.core, &client.dispatch),
            AHashSet::from_iter([rig.instrument_id])
        );

        defer_reconciled_fill(&client.core, &client.dispatch, &first, None);
        frame.status = LighterOrderStatus::Canceled;
        frame.filled_base_amount = first.last_qty.as_decimal();
        frame.filled_quote_amount = frame.filled_base_amount * frame.price;
        frame.remaining_base_amount = Decimal::ZERO;
        dispatch_lighter_order(
            &frame,
            &client.dispatch,
            &client.emitter,
            &client.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(25),
        );
        let events = drain_events(&mut rig.rx);

        let fills: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                ExecutionEvent::Order(OrderEventAny::Filled(fill)) => Some(fill.trade_id),
                _ => None,
            })
            .collect();

        assert_eq!(fills, [first.trade_id, second.trade_id]);
        assert!(client.dispatch.order_events.lock().is_empty());
    }

    #[rstest]
    #[case::unchanged(2310, 0, TEST_ACCOUNT_INDEX_I64, false, true)]
    #[case::triggered_limit(0, 0, TEST_ACCOUNT_INDEX_I64, true, true)]
    #[case::changed_trigger(2320, 0, TEST_ACCOUNT_INDEX_I64, false, false)]
    #[case::unapplied_fill(2310, 1, TEST_ACCOUNT_INDEX_I64, false, false)]
    #[case::different_account(2310, 0, TEST_ACCOUNT_INDEX_I64 + 1, false, false)]
    #[tokio::test]
    async fn query_order_returns_unchanged_working_stop_during_modify(
        #[case] trigger: i64,
        #[case] filled: i64,
        #[case] owner: i64,
        #[case] triggered: bool,
        #[case] emitted: bool,
    ) {
        let (mut client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let cloid = ClientOrderId::new("QUERY-PENDING-STOP-MODIFY");
        let venue = VenueOrderId::new("281476929510110");
        let quantity = Quantity::from("0.0050");
        let trigger_price = Price::from("2310.00");

        let (raw_kind, order_type, status) = if triggered {
            (
                LighterOrderKind::Limit,
                OrderType::StopLimit,
                LighterOrderStatus::Open,
            )
        } else {
            (
                LighterOrderKind::StopLoss,
                OrderType::StopMarket,
                LighterOrderStatus::Pending,
            )
        };

        let index = client.dispatch.derive_client_order_index(&cloid);
        let mut frame = reconciliation_raw_order(index, venue, status);
        let price = triggered.then(|| Price::from_decimal_dp(frame.price, 2).unwrap());
        let mut builder = OrderTestBuilder::new(order_type);
        builder
            .trader_id(trader_id())
            .strategy_id(strategy_id())
            .instrument_id(instrument_id)
            .client_order_id(cloid)
            .side(OrderSide::Buy)
            .quantity(quantity)
            .trigger_price(trigger_price);

        if let Some(price) = price {
            builder.price(price);
        }

        let order = builder.build();
        cache_accepted_order(&cache, order, venue, Some(client_id()));

        frame.order_type = raw_kind;
        frame.trigger_price = Decimal::from(trigger);
        frame.owner_account_index = owner;
        frame.filled_base_amount = Decimal::new(filled, 4);
        frame.remaining_base_amount = frame.initial_base_amount - frame.filled_base_amount;

        if triggered {
            let order = cache.borrow().order(&cloid).unwrap().clone();
            client.dispatch.seed_order_restoration(order);
            assert!(
                client
                    .dispatch
                    .restore_cached_order(venue, index, instrument_id)
            );
            client.dispatch.store_snapshot(
                cloid,
                OrderShapeSnapshot {
                    quantity,
                    price,
                    trigger_price: None,
                },
            );
        }

        enqueue_modify(&client, instrument_id, cloid, venue, 23);

        let app = Router::new().route(
            "/api/v1/accountOrders",
            get(move || {
                let frame = frame.clone();
                async move { axum::Json(serde_json::json!({"code":200,"orders":[frame]})) }
            }),
        );

        let server = serve_child_reports(&mut client, app).await;

        let cmd = QueryOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            instrument_id,
            cloid,
            Some(venue),
            UUID4::new(),
            UnixNanos::from(4),
            None,
            None,
            None,
        );

        client.query_order(cmd).unwrap();
        client.pending_tasks.begin_shutdown();
        client
            .pending_tasks
            .finish_shutdown(Duration::from_secs(2), DISCONNECT_TIMEOUT)
            .await
            .unwrap();
        server.abort();

        let events = drain_events(&mut rx);
        assert_eq!(client.dispatch.pending_modify_nonce(&cloid), Some((0, 23)));

        if emitted {
            let [ExecutionEvent::Report(ExecutionReport::Order(report))] = events.as_slice() else {
                panic!("Expected pending order report, was {events:?}");
            };

            assert_eq!(report.account_id, account_id());
            assert_eq!(report.instrument_id, instrument_id);
            assert_eq!(report.client_order_id, Some(cloid));
            assert_eq!(report.venue_order_id, venue);
            assert_eq!(report.order_status, OrderStatus::PendingUpdate);
            assert_eq!(report.order_type, order_type);

            if triggered {
                assert_eq!(report.price, price);
            }

            assert_eq!(report.trigger_price, Some(trigger_price));
            assert_eq!(report.quantity, quantity);
            assert_eq!(report.filled_qty, Quantity::zero(4));
        } else {
            assert!(events.is_empty(), "Unexpected events: {events:?}");
        }
    }

    #[rstest]
    #[case::owned(true)]
    #[case::different_child(false)]
    #[tokio::test]
    async fn query_order_records_fills_only_for_the_cached_child(#[case] owned: bool) {
        let (mut client, mut rig, mut frame, _) = child_report_replay(false);
        client.dispatch = WsDispatchState::new();
        let order = client.core.cache().order_owned(&rig.cloid).unwrap();
        let index = client.dispatch.register_create_identity(&order).unwrap();
        frame.client_order_index = index;
        frame.client_order_id = index.to_string();

        if !owned {
            frame.order_index += 1;
            frame.order_id = frame.order_index.to_string();
            frame.client_order_index += 1;
            frame.client_order_id = frame.client_order_index.to_string();
        }

        frame.filled_base_amount = Decimal::new(10, 4);
        frame.filled_quote_amount = frame.filled_base_amount * frame.price;
        frame.remaining_base_amount = frame.initial_base_amount - frame.filled_base_amount;
        let requested = VenueOrderId::new(&frame.order_id);
        let returned = Arc::new(tokio::sync::Notify::new());

        let app = Router::new().route(
            "/api/v1/accountOrders",
            get({
                let returned = returned.clone();
                move || {
                    let frame = frame.clone();
                    let returned = returned.clone();
                    async move {
                        returned.notify_one();
                        axum::Json(serde_json::json!({"code":200,"orders":[frame]}))
                    }
                }
            }),
        );

        let server = serve_child_reports(&mut client, app).await;
        client
            .query_order(QueryOrder::new(
                trader_id(),
                Some(client_id()),
                strategy_id(),
                rig.instrument_id,
                rig.cloid,
                Some(requested),
                UUID4::new(),
                UnixNanos::from(4),
                None,
                None,
                None,
            ))
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), returned.notified())
            .await
            .unwrap();

        if owned {
            wait_until_async(
                || async {
                    client
                        .dispatch
                        .order_events
                        .lock()
                        .get(&rig.cloid)
                        .is_some_and(DeferredOrderEvents::child_recovery_has_fills)
                },
                Duration::from_secs(2),
            )
            .await;
        }

        client.cancellation_token.cancel();
        client.pending_tasks.begin_shutdown();
        client
            .pending_tasks
            .finish_shutdown(Duration::from_secs(2), DISCONNECT_TIMEOUT)
            .await
            .unwrap();
        assert_eq!(
            client.dispatch.order_events.lock().contains_key(&rig.cloid),
            owned
        );
        assert!(drain_events(&mut rig.rx).is_empty());
        server.abort();
    }

    #[rstest]
    #[case::unfilled_cancel(LighterOrderStatus::Canceled, "0.0000", ChildFillEvidence::Lookup)]
    #[case::partial_cancel(LighterOrderStatus::Canceled, "0.0010", ChildFillEvidence::Lookup)]
    #[case::buffered_partial_cancel(
        LighterOrderStatus::Canceled,
        "0.0010",
        ChildFillEvidence::Buffered
    )]
    #[case::buffered_trade_before_stale_cancel(
        LighterOrderStatus::Canceled,
        "0.0010",
        ChildFillEvidence::BufferedTrade
    )]
    #[case::bulk_partial_cancel(LighterOrderStatus::Canceled, "0.0010", ChildFillEvidence::Bulk)]
    #[case::bulk_partial_cancel_during_modify(
        LighterOrderStatus::Canceled,
        "0.0010",
        ChildFillEvidence::BulkDuringModify
    )]
    #[case::working_frames_during_modify(
        LighterOrderStatus::Canceled,
        "0.0010",
        ChildFillEvidence::ModifyFrames
    )]
    #[case::partial_cancel_before_retry(
        LighterOrderStatus::Canceled,
        "0.0010",
        ChildFillEvidence::Retry
    )]
    #[case::working_partial_before_stale_cancel(
        LighterOrderStatus::Canceled,
        "0.0010",
        ChildFillEvidence::Working
    )]
    #[case::failed_direct_query(
        LighterOrderStatus::Canceled,
        "0.0010",
        ChildFillEvidence::DirectQuery
    )]
    #[case::failed_targeted_report(
        LighterOrderStatus::Canceled,
        "0.0010",
        ChildFillEvidence::TargetedReport
    )]
    #[case::failed_targeted_report_task(
        LighterOrderStatus::Canceled,
        "0.0010",
        ChildFillEvidence::TargetedReportTask
    )]
    #[case::restored_partial_fill(
        LighterOrderStatus::Canceled,
        "0.0010",
        ChildFillEvidence::Restored
    )]
    #[case::filled(LighterOrderStatus::Filled, "0.0027", ChildFillEvidence::Lookup)]
    #[tokio::test]
    async fn terminal_mass_status_recovers_child_without_sweep_fills(
        #[case] status: LighterOrderStatus,
        #[case] quantity: &str,
        #[case] fill_evidence: ChildFillEvidence,
    ) {
        let (mut rig, cache, mut engine, mut frame) = reduce_order_replay();
        cache
            .borrow_mut()
            .add_account(AccountAny::Margin(test_margin_account()))
            .unwrap();
        dispatch_reduce_frame(&rig, &frame, false);
        consume_reduce_events(&mut rig, &mut engine);
        let qty = Quantity::from(quantity);
        let mut trade = dispatcher_test_trade(&rig, true);
        trade.bid_id = frame.order_index;
        trade.bid_id_str = Some(frame.order_id.clone());
        trade.size = qty.as_decimal();
        trade.usd_amount = trade.size * trade.price;
        let trade_id = parse_lighter_trade_id(&trade).unwrap();

        if matches!(fill_evidence, ChildFillEvidence::Restored) {
            dispatch_lighter_trade(
                &trade,
                &rig.dispatch,
                &rig.emitter,
                &rig.registry,
                account_id(),
                trader_id(),
                Some(TEST_ACCOUNT_INDEX_I64),
                UnixNanos::from(4),
            );
            consume_reduce_events(&mut rig, &mut engine);
            assert_eq!(cache.borrow().order(&rig.cloid).unwrap().filled_qty(), qty);
        }

        let cached = cache_replay_child(&cache, rig.cloid);
        let mut client = create_execution_client_with_cache(cache.clone());
        client.registry = rig.registry.clone();
        client.emitter = rig.emitter.clone();
        client
            .dispatch
            .seed_order_restorations(vec![cached.clone()]);
        client.dispatch.note_active_market(TEST_MARKET_INDEX);
        client.dispatch.replace_position_snapshot(&[], &[], &[]);
        frame.status = status;

        frame.filled_base_amount = qty.as_decimal();
        frame.filled_quote_amount = frame.filled_base_amount * frame.price;
        frame.remaining_base_amount = Decimal::ZERO;
        let hits = Arc::new(AtomicUsize::new(0));

        let venue = VenueOrderId::new(&frame.order_id);

        if matches!(
            fill_evidence,
            ChildFillEvidence::Buffered | ChildFillEvidence::BufferedTrade
        ) {
            client
                .dispatch
                .restore_reconciled_order(&cached, frame.client_order_index, venue, false)
                .unwrap();

            match fill_evidence {
                ChildFillEvidence::Buffered => client
                    .dispatch
                    .order_events
                    .lock()
                    .entry(rig.cloid)
                    .or_default()
                    .store_order(&frame),
                _ => {
                    client
                        .dispatch
                        .order_events
                        .lock()
                        .entry(rig.cloid)
                        .or_default()
                        .store_order(&child_recovery_zero_fill_row(frame.clone()));
                    dispatch_lighter_trade(
                        &trade,
                        &client.dispatch,
                        &client.emitter,
                        &client.registry,
                        account_id(),
                        trader_id(),
                        Some(TEST_ACCOUNT_INDEX_I64),
                        UnixNanos::from(4),
                    );
                }
            }

            frame = child_recovery_zero_fill_row(frame);
        }

        let app = child_recovery_routes(frame.clone(), trade, fill_evidence, hits.clone());
        let server = serve_child_reports(&mut client, app).await;
        assert_eq!(
            cache.borrow().client_order_id(&venue).copied(),
            Some(rig.cloid)
        );

        match fill_evidence {
            ChildFillEvidence::Restored => {
                assert_acked_child_cancel_deferred(&client, &rig, venue).await;
            }
            evidence if evidence.is_targeted_query() => {
                query_child_with_unavailable_trades(&client, &rig, venue, evidence, &hits).await;
            }
            _ => {}
        }

        let mass = if matches!(
            fill_evidence,
            ChildFillEvidence::BulkDuringModify | ChildFillEvidence::ModifyFrames
        ) {
            let modify_frames =
                matches!(fill_evidence, ChildFillEvidence::ModifyFrames).then_some(&frame);
            mass_status_during_child_modify(&client, &cached, &rig, venue, modify_frames).await
        } else {
            client.generate_mass_status(None).await.unwrap().unwrap()
        };

        assert!(
            client
                .dispatch
                .order_identity(&rig.cloid)
                .unwrap()
                .child_fill_baseline()
                .is_some()
        );
        wait_until_async(
            || async {
                client
                    .dispatch
                    .order_events
                    .lock()
                    .get(&rig.cloid)
                    .is_none_or(|deferred| deferred.recovery_epoch.is_none())
            },
            Duration::from_secs(7),
        )
        .await;

        let recovery_requests = hits.load(Ordering::Relaxed);
        assert!(mass.fill_reports().is_empty());

        if fill_evidence.is_targeted_query() {
            assert_stale_child_reports_deferred(&client, &rig, venue, &mut engine).await;
        }

        client.pending_tasks.begin_shutdown();
        client
            .pending_tasks
            .finish_shutdown(Duration::from_secs(2), DISCONNECT_TIMEOUT)
            .await
            .unwrap();

        for event in drain_events(&mut rig.rx) {
            match event {
                ExecutionEvent::Order(event) => engine.process(&event),
                ExecutionEvent::Report(report) => {
                    engine.reconcile_execution_report(&report);
                }
                _ => panic!("unexpected child recovery event"),
            }
        }

        let cached = cache.borrow().order(&rig.cloid).unwrap().clone();

        let (expected_status, expected_qty, expected_hits) = match (fill_evidence, status) {
            (
                ChildFillEvidence::Bulk
                | ChildFillEvidence::BulkDuringModify
                | ChildFillEvidence::BufferedTrade
                | ChildFillEvidence::ModifyFrames
                | ChildFillEvidence::Retry
                | ChildFillEvidence::Working
                | ChildFillEvidence::DirectQuery
                | ChildFillEvidence::TargetedReport
                | ChildFillEvidence::TargetedReportTask,
                _,
            ) => {
                let events = client.dispatch.order_events.lock();
                let stored_status = events[&rig.cloid].order.as_ref().map(|row| row.status);
                assert_eq!(
                    stored_status,
                    matches!(fill_evidence, ChildFillEvidence::ModifyFrames)
                        .then_some(LighterOrderStatus::Open),
                );

                (
                    OrderStatus::Accepted,
                    Quantity::from("0.0000"),
                    ACKED_ORDER_PROBE_ATTEMPTS + usize::from(fill_evidence.is_targeted_query())
                        - usize::from(matches!(fill_evidence, ChildFillEvidence::Working)),
                )
            }
            (ChildFillEvidence::Restored, _) => (
                OrderStatus::PartiallyFilled,
                qty,
                ACKED_ORDER_PROBE_ATTEMPTS,
            ),
            (_, LighterOrderStatus::Filled) => (OrderStatus::Filled, qty, 1),
            _ => (OrderStatus::Canceled, qty, usize::from(!qty.is_zero())),
        };

        assert_eq!(recovery_requests, expected_hits);
        assert_eq!(cached.status(), expected_status);
        assert_eq!(cached.filled_qty(), expected_qty);

        let expected_trade_ids = if expected_qty.is_zero() {
            vec![]
        } else {
            vec![&trade_id]
        };

        assert_eq!(cached.trade_ids(), expected_trade_ids);
        assert!(
            inferred_reconciliation_trade_ids(&cached)
                .unwrap()
                .is_empty()
        );
        server.abort();
        let _ = server.await;
    }

    async fn assert_stale_child_reports_deferred(
        client: &LighterExecutionClient,
        rig: &DispatcherRig,
        venue: VenueOrderId,
        engine: &mut ExecutionEngine,
    ) {
        assert_acked_child_cancel_deferred(client, rig, venue).await;
        let stale = client.generate_mass_status(None).await.unwrap().unwrap();
        engine.reconcile_execution_mass_status(&stale);
        assert!(!stale.order_reports().contains_key(&venue));

        let targeted = child_status_command(rig, venue);
        let error = client
            .generate_order_status_report(&targeted)
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Lighter order report deferred until execution state is applied"
        );
        let task = client.generate_order_status_report_task(&targeted).unwrap();
        task.collection.await;
        assert_eq!(
            (task.finish)().unwrap_err().to_string(),
            "Lighter order report deferred until execution state is applied",
        );
        assert_eq!(
            client.dispatch.pending_cancel_nonce(&rig.cloid),
            Some((0, 12))
        );
        assert_eq!(
            client.dispatch.pending_order_action(&rig.cloid),
            Some(PendingOrderAction::Cancel)
        );
    }

    async fn mass_status_during_child_modify(
        client: &LighterExecutionClient,
        cached: &OrderAny,
        rig: &DispatcherRig,
        venue: VenueOrderId,
        frames: Option<&LighterOrder>,
    ) -> ExecutionMassStatus {
        let index = rig.dispatch.client_order_index(&rig.cloid).unwrap();
        client
            .dispatch
            .restore_reconciled_order(cached, index, venue, false)
            .unwrap();

        let command = ModifyOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            rig.instrument_id,
            rig.cloid,
            Some(venue),
            Some(Quantity::from("0.0012")),
            None,
            None,
            UUID4::new(),
            UnixNanos::from(4),
            None,
            None,
            None,
        );

        assert!(client.dispatch.set_pending_modify_action(&command));

        if let Some(frame) = frames {
            let mut partial = frame.clone();
            partial.status = LighterOrderStatus::Open;
            partial.remaining_base_amount =
                partial.initial_base_amount - partial.filled_base_amount;
            let mut empty = child_recovery_zero_fill_row(partial.clone());
            empty.remaining_base_amount = empty.initial_base_amount;

            for order in [&partial, &empty] {
                dispatch_lighter_order(
                    order,
                    &client.dispatch,
                    &client.emitter,
                    &client.registry,
                    account_id(),
                    Some(TEST_ACCOUNT_INDEX_I64),
                    UnixNanos::from(4),
                );
            }
        }

        let mass = client.generate_mass_status(None).await.unwrap().unwrap();

        {
            let mut events = client.dispatch.order_events.lock();
            client.dispatch.clear_pending_order_action(&rig.cloid);
            release_modify_events(rig.cloid, &client.dispatch, &client.emitter, &mut events);
        }

        spawn_child_recovery(rig.cloid, Decimal::ZERO, &acked_probe_context(client));
        mass
    }

    async fn query_child_with_unavailable_trades(
        client: &LighterExecutionClient,
        rig: &DispatcherRig,
        venue: VenueOrderId,
        evidence: ChildFillEvidence,
        hits: &AtomicUsize,
    ) {
        let targeted = child_status_command(rig, venue);

        let error = match evidence {
            ChildFillEvidence::TargetedReport => client
                .generate_order_status_report(&targeted)
                .await
                .unwrap_err(),
            ChildFillEvidence::TargetedReportTask => {
                let task = client.generate_order_status_report_task(&targeted).unwrap();
                task.collection.await;
                (task.finish)().unwrap_err()
            }
            ChildFillEvidence::DirectQuery => {
                client
                    .query_order(QueryOrder::new(
                        trader_id(),
                        Some(client_id()),
                        strategy_id(),
                        rig.instrument_id,
                        rig.cloid,
                        Some(venue),
                        UUID4::new(),
                        UnixNanos::from(4),
                        None,
                        None,
                        None,
                    ))
                    .unwrap();
                wait_until_async(
                    || async { hits.load(Ordering::Relaxed) == 1 },
                    Duration::from_secs(2),
                )
                .await;
                return;
            }
            _ => unreachable!(),
        };

        assert!(format!("{error:#}").contains("account not found"));
        assert_eq!(hits.load(Ordering::Relaxed), 1);
    }

    #[rstest]
    fn child_fill_evidence_waits_only_for_unapplied_observations() {
        let mut deferred = DeferredOrderEvents::default();
        let filled_qty = Decimal::new(1, 3);
        let trade_id = TradeId::new("OBSERVED-CHILD-TRADE");
        deferred.record_child_recovery_fills(ObservedChildFill::Order(filled_qty));
        assert!(deferred.child_fill_evidence_pending(Decimal::ZERO, |_| false));
        assert!(!deferred.child_fill_evidence_pending(filled_qty, |_| false));

        deferred.record_child_recovery_fills(ObservedChildFill::Trade(trade_id));
        assert!(deferred.child_fill_evidence_pending(filled_qty, |_| false));
        assert!(!deferred.child_fill_evidence_pending(filled_qty, |id| *id == trade_id));
    }

    #[rstest]
    fn child_fill_evidence_invalidates_queued_zero_fill_cancel() {
        let rig = dispatcher_rig("STALE-CHILD-CANCEL");
        let mut order = dispatcher_test_order(&rig, LighterOrderStatus::Canceled);
        order.filled_base_amount = Decimal::ZERO;
        order.filled_quote_amount = Decimal::ZERO;
        let mut deferred = DeferredOrderEvents::default();
        deferred.store_order(&order);
        assert_eq!(deferred.order.as_ref(), Some(&order));

        deferred.record_child_recovery_fills(ObservedChildFill::Order(Decimal::new(1, 3)));
        assert_eq!(deferred.order, None);

        deferred.store_order(&order);
        assert_eq!(deferred.order, None);

        order.filled_base_amount = Decimal::from_str("0.0010").unwrap();
        order.filled_quote_amount = order.filled_base_amount * order.price;
        deferred.store_order(&order);
        assert_eq!(deferred.order, Some(order));
    }

    #[tokio::test]
    async fn terminal_child_recovery_rechecks_inferred_overlap_after_http() {
        let (mut rig, cache, mut engine, mut frame) = reduce_order_replay();
        cache
            .borrow_mut()
            .add_account(AccountAny::Margin(test_margin_account()))
            .unwrap();
        dispatch_reduce_frame(&rig, &frame, false);
        consume_reduce_events(&mut rig, &mut engine);
        let mut history = cache
            .borrow()
            .order(&rig.cloid)
            .unwrap()
            .events()
            .into_iter()
            .cloned()
            .collect::<Vec<_>>();

        let OrderEventAny::Initialized(init) = &mut history[0] else {
            panic!("expected initialization");
        };

        init.parent_order_id = Some(ClientOrderId::new("RACING-PARENT"));
        let cached = OrderAny::from_events(history).unwrap();
        cache
            .borrow_mut()
            .add_order(cached.clone(), None, Some(client_id()), true)
            .unwrap();
        rig.dispatch = WsDispatchState::new();
        rig.dispatch
            .restore_reconciled_order(
                &cached,
                frame.client_order_index,
                VenueOrderId::new(&frame.order_id),
                false,
            )
            .unwrap();
        let identity = rig.dispatch.order_identity(&rig.cloid).unwrap();

        let mut client = create_execution_client_with_cache(cache.clone());
        client.dispatch = rig.dispatch.clone();
        client.registry = rig.registry.clone();
        client.emitter = rig.emitter.clone();
        client.subscribe_applied_fills();
        frame.status = LighterOrderStatus::Canceled;
        frame.filled_base_amount = Decimal::from_str("0.0010").unwrap();
        frame.remaining_base_amount = Decimal::ZERO;
        frame.filled_quote_amount = frame.filled_base_amount * frame.price;
        let instrument = LIGHTER_INSTRUMENT_CACHE
            .get(&rig.instrument_id)
            .unwrap()
            .value()
            .clone();
        let mut partial =
            parse_ws_order_status_report(&frame, &instrument, account_id(), UnixNanos::from(3))
                .unwrap()
                .with_client_order_id(rig.cloid);
        partial.order_status = OrderStatus::PartiallyFilled;
        let mut trade = dispatcher_test_trade(&rig, true);
        trade.bid_id = frame.order_index;
        trade.bid_id_str = Some(frame.order_id.clone());
        trade.size = frame.filled_base_amount;
        trade.usd_amount = trade.size * trade.price;
        let requested = Arc::new(tokio::sync::Notify::new());
        let resume = Arc::new(tokio::sync::Notify::new());
        let signal = requested.clone();
        let gate = resume.clone();

        let app = Router::new()
            .route(
                "/api/v1/accountActiveOrders",
                get(|| async { axum::Json(serde_json::json!({"code":200,"orders":[]})) }),
            )
            .route(
                "/api/v1/accountInactiveOrders",
                get(move || {
                    let frame = frame.clone();
                    async move { axum::Json(serde_json::json!({"code":200,"orders":[frame]})) }
                }),
            )
            .route(
                "/api/v1/trades",
                get(move || {
                    let trade = trade.clone();
                    let signal = signal.clone();
                    let gate = gate.clone();

                    async move {
                        signal.notify_one();
                        gate.notified().await;
                        axum::Json(serde_json::json!({"code":200,"trades":[trade]}))
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        client.http_client = LighterHttpClient::new(
            LighterEnvironment::Testnet,
            Some(format!("http://{addr}")),
            1,
            None,
        )
        .unwrap();
        let context = acked_probe_context(&client);
        let (result, ()) = tokio::join!(recover_child_order(rig.cloid, 0, &context), async {
            tokio::time::timeout(Duration::from_secs(2), requested.notified())
                .await
                .unwrap();
            engine.reconcile_order_status_report(&partial);
            assert!(identity.has_inferred_fills());
            resume.notify_one();
        });
        assert!(result.unwrap());
        assert_eq!(
            client
                .dispatch
                .order_events
                .lock()
                .get(&rig.cloid)
                .map_or(0, |entry| entry.fills.len()),
            0
        );
        assert!(drain_events(&mut rig.rx).is_empty());
        assert_eq!(identity.filled_qty(), Decimal::ZERO);
        let cached = cache.borrow().order(&rig.cloid).unwrap().clone();
        let inferred = inferred_reconciliation_trade_ids(&cached).unwrap();
        assert_eq!(inferred.len(), 1);
        assert_eq!(cached.trade_ids(), inferred.iter().collect::<Vec<_>>());
        assert_eq!(cached.filled_qty(), Quantity::from("0.0010"));
        server.abort();
        let _ = server.await;
    }
}
