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
    ops::ControlFlow,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use ahash::{AHashMap, AHashSet};
use anyhow::Context;
use nautilus_common::{live::dst::time, messages::execution::QueryOrder};
use nautilus_core::{
    UUID4, UnixNanos,
    time::{AtomicTime, get_atomic_clock_realtime},
};
use nautilus_live::{ExecutionEventEmitter, execution::failure::CommandFailure, task::TaskSpawner};
use nautilus_model::{
    enums::OrderStatus,
    events::OrderEventAny,
    identifiers::{AccountId, ClientOrderId, InstrumentId, VenueOrderId},
    instruments::{Instrument, InstrumentAny},
    orders::{LIMIT_ORDER_TYPES, Order, OrderAny},
    reports::OrderStatusReport,
};
use rust_decimal::Decimal;
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use super::{
    LOG_TARGET,
    binary_options::{MAX_TAKER_DELAY_MS, sync_binary_option_order_collateral},
    recovery::{
        TERMINAL_RECOVERY_TIMEOUT, collect_order_trades, defer_terminal, dispatch_lighter_fill,
        dispatch_terminal_trades, order_matches_identity, parse_terminal_trade,
        position_fills_pending, publish_child_recovery, record_child_order_fills,
        recover_report_fills, recover_terminal_trades, release_terminal, spawn_child_recoveries,
        terminal_matches_bound_order,
    },
    reports::child_report_conflicts_with_fills,
    stream::{
        dispatch_lighter_order, dispatch_owned_order, dispatch_tracked_order_event,
        ensure_accepted_emitted,
    },
    transactions::{command_failure_reason, venue_rejection_failure},
};
use crate::{
    common::{
        consts::LIGHTER_ERROR_CODE_INVALID_NONCE,
        credential::Credential,
        enums::{LighterOrderStatus, LighterTxStatus, LighterTxType},
        parse::quantity_from_decimal,
        symbol::MarketRegistry,
    },
    http::{
        client::LighterHttpClient,
        error::LighterHttpError,
        models::{LighterOrder, LighterTrade, LighterTx},
    },
    signing::tx::{MAX_ORDER_VERSION, TX_HASH_BYTES},
    websocket::{
        dispatch::{
            DeferredOrderEvents, LIGHTER_INSTRUMENT_CACHE, ObservedChildFill, OrderIdentity,
            OrderReportLookup, OrderShapeSnapshot, PendingSendTx, PendingSendTxKind,
            PendingTerminal, VenueOrderBinding, WsDispatchState, collect_order,
            collect_order_while_pending, lookup_create_order_status_report, tx_hash_matches,
        },
        messages::{LighterWsTx, SendTxRejectionSource},
        parse::{
            OpenFrameContext, is_order_triggered, lighter_order_shape, order_updated_from_shape,
            parse_lighter_order_event, parse_optional_order_timestamp,
        },
    },
};

/// Delay between venue lookups for an acknowledged order.
pub(super) const ACKED_ORDER_LOOKUP_DELAY: Duration = Duration::from_secs(2);

pub(super) const ACKED_ORDER_PROBE_ATTEMPTS: usize = 3;

/// Attribution window for a bare venue error frame. The frame carries no
/// `tx_hash` or cloid; if the oldest pending sendTx was submitted within
/// this window we attribute and emit `OrderRejected`. Outside the window
/// the existing submit-timeout drives expiry.
const SENDTX_BARE_ERROR_WINDOW_MS: u64 = 1_000;

// SendTxAck: remove by echoed tx_hash when present. A hashless ack is safe to
// attribute only when one transaction is pending. An echoed hash is
// authoritative: on a miss the entry was already consumed or never enqueued,
// and a fallback would attribute the ack to the wrong tx.
pub(super) fn handle_send_tx_ack_with_delay(
    dispatch: &WsDispatchState,
    account_index: Option<i64>,
    connection_epoch: u64,
    code: i64,
    tx_hash: Option<&str>,
    predicted_execution_time_ms: Option<i64>,
    now: UnixNanos,
) -> Option<PendingSendTx> {
    let popped = dispatch.ack_pending_sendtx_with_delay(
        account_index,
        connection_epoch,
        tx_hash,
        predicted_execution_time_ms,
        now,
        MAX_TAKER_DELAY_MS,
    );

    if popped.is_none()
        && let Some(hash) = tx_hash
    {
        log::warn!(target: LOG_TARGET, "Lighter sendTx ack unmatched: tx_hash={hash} code={code}");
    }

    if let (Some(pending), Some(account_index)) = (&popped, account_index)
        && pending.nonce_hold_until.is_some()
    {
        let _ =
            dispatch
                .nonce_manager
                .ack_success(account_index, pending.api_key_index, pending.nonce);
    }

    if let Some(pending) = &popped {
        promote_cancel_submission(dispatch, pending);
    }

    log::debug!(
        target: LOG_TARGET, "Lighter sendTx ack: code={code} tx_hash={tx_hash:?} popped_nonce={:?}",
        popped.as_ref().map(|p| p.nonce),
    );

    popped
}

pub(super) fn promote_cancel_submission(dispatch: &WsDispatchState, pending: &PendingSendTx) {
    if let PendingSendTxKind::Cancel {
        command_id: Some(command_id),
        client_order_id,
        emit_cancel_rejected,
        ..
    } = pending.kind
    {
        dispatch.promote_pending_cancel(
            &client_order_id,
            command_id,
            pending.connection_epoch,
            pending.nonce,
            emit_cancel_rejected,
        );
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "batch response shares the single-transaction rejection sink"
)]
pub(super) fn handle_send_tx_batch_result(
    dispatch: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    account_index: Option<i64>,
    connection_epoch: u64,
    now: UnixNanos,
    id: &str,
    code: i64,
    message: &str,
    tx_hashes: &[String],
    predicted_execution_time_ms: Option<i64>,
) -> (Vec<PendingSendTx>, bool) {
    let mut pending: Vec<_> = dispatch
        .pending_sendtx
        .lock()
        .iter()
        .filter(|pending| {
            pending.connection_epoch == connection_epoch && pending.batch_id.as_deref() == Some(id)
        })
        .cloned()
        .collect();

    if pending.is_empty() {
        log::warn!(target: LOG_TARGET, "Ignoring unmatched Lighter batch response: id={id}");
        return (Vec::new(), false);
    }

    if code == 200 {
        let acked = pending
            .iter()
            .filter(|pending| tx_hashes.contains(&pending.tx_hash))
            .filter_map(|pending| {
                handle_send_tx_ack_with_delay(
                    dispatch,
                    account_index,
                    connection_epoch,
                    code,
                    Some(&pending.tx_hash),
                    predicted_execution_time_ms,
                    now,
                )
            })
            .collect();

        if pending
            .iter()
            .any(|pending| !tx_hashes.contains(&pending.tx_hash))
        {
            log::warn!(
                target: LOG_TARGET, "Incomplete Lighter batch acknowledgement: id={id}; retaining unmatched transactions for reconciliation"
            );
        }

        return (acked, false);
    }

    // Roll back newest first so a rejected contiguous batch releases every nonce
    pending.sort_unstable_by_key(|pending| std::cmp::Reverse(pending.nonce));
    let mut resync = false;
    for pending in pending {
        resync |= handle_send_tx_rejection_for_connection(
            dispatch,
            emitter,
            account_index,
            connection_epoch,
            now,
            SendTxRejectionSource::Ack,
            Some(code),
            message,
            Some(&pending.tx_hash),
        );
    }

    (Vec::new(), resync)
}

pub(super) fn spawn_reconnected_delayed_probes(
    dispatch: &WsDispatchState,
    disconnected_epoch: u64,
    now: UnixNanos,
    context: &AckedOrderProbeContext,
) {
    let now_ms = (now.as_u64() / 1_000_000) as i64;
    let delayed_acked = dispatch.take_acked_delayed_txs_to_probe(disconnected_epoch, now_ms);
    for (mut pending, exec_until_ms) in delayed_acked {
        if !matches!(
            pending.kind,
            PendingSendTxKind::Create { .. } | PendingSendTxKind::CreateGroup { .. }
        ) {
            continue;
        }

        let remaining_ms = exec_until_ms
            .saturating_sub(now_ms)
            .clamp(0, MAX_TAKER_DELAY_MS as i64) as u64;
        pending.submitted_at = now;
        pending.expected_delay_ms = remaining_ms;
        spawn_order_probe(&pending, context.clone(), true);
        dispatch.retain_unanswered_creates(vec![pending]);
    }
}

pub(super) fn spawn_order_probe(
    pending: &PendingSendTx,
    context: AckedOrderProbeContext,
    receipt_only: bool,
) {
    if let PendingSendTxKind::CreateGroup { command_id, orders } = &pending.kind {
        for (order, index) in orders {
            let mut leg = pending.clone();

            leg.kind = PendingSendTxKind::Create {
                command_id: *command_id,
                order: Box::new(order.clone()),
                client_order_index: *index,
            };

            spawn_order_probe(&leg, context.clone(), receipt_only);
        }

        return;
    }

    let action = matches!(
        pending.kind,
        PendingSendTxKind::Modify { .. } | PendingSendTxKind::Cancel { .. }
    )
    .then(|| pending.clone());

    let probe = AckedOrderProbe::from_pending(pending).map(|mut probe| {
        probe.connection_epoch = (!receipt_only).then_some(pending.connection_epoch);
        probe
    });

    if action.is_none() && probe.is_none() {
        return;
    }

    let pending_tasks = context.pending_tasks.clone();
    let future = run_order_probe(action, probe, context);
    if let Err(e) = pending_tasks.spawn(future) {
        log::debug!(target: LOG_TARGET, "Skipping Lighter acknowledged-order probe during shutdown: {e}");
    }
}

pub(super) async fn run_order_probe(
    action: Option<PendingSendTx>,
    probe: Option<AckedOrderProbe>,
    context: AckedOrderProbeContext,
) {
    let now = context.clock.get_time_ns();
    let initial_delay_ms = action
        .as_ref()
        .map(|pending| pending.remaining_delay_ms(now))
        .or_else(|| probe.as_ref().map(|probe| probe.remaining_delay_ms(now)))
        .unwrap_or(0)
        .min(MAX_TAKER_DELAY_MS);
    let lookup_delay =
        ACKED_ORDER_LOOKUP_DELAY.saturating_add(Duration::from_millis(initial_delay_ms));
    tokio::select! {
        biased;
        () = context.cancellation_token.cancelled() => return,
        () = time::sleep(lookup_delay) => {}
    }

    if let Some(pending) = action {
        run_acked_action_probe(&pending, &context).await;
        return;
    }

    if let Some(probe) = probe
        && let Err(e) = probe_acked_create(&probe, &context).await
    {
        log::warn!(target: LOG_TARGET, "Lighter create outcome probe failed: {e:?}");
    }
}

async fn run_acked_action_probe(pending: &PendingSendTx, context: &AckedOrderProbeContext) {
    let result = if let PendingSendTxKind::Cancel {
        client_order_id, ..
    } = pending.kind
        && !action_can_settle_create(pending, context)
    {
        let Some(token) = context.dispatch.pending_cancel_token(
            &client_order_id,
            pending.connection_epoch,
            pending.nonce,
        ) else {
            return;
        };

        tokio::select! {
            biased;
            () = context.cancellation_token.cancelled() => return,
            () = token.cancelled() => return,
            result = probe_acked_action(pending, context) => result,
        }
    } else {
        tokio::select! {
            biased;
            () = context.cancellation_token.cancelled() => return,
            result = probe_acked_action(pending, context) => result,
        }
    };

    if let Err(e) = result {
        log::warn!(target: LOG_TARGET, "Lighter acknowledged action probe failed: {e}");
    }
}

#[derive(Clone)]
pub(super) struct AckedOrderProbeContext {
    pub(super) http_client: LighterHttpClient,
    pub(super) registry: Arc<MarketRegistry>,
    pub(super) credential: Credential,
    pub(super) dispatch: WsDispatchState,
    pub(super) account_id: AccountId,
    pub(super) clock: &'static AtomicTime,
    pub(super) emitter: ExecutionEventEmitter,
    pub(super) connection_epoch: Arc<AtomicU64>,
    pub(super) cancellation_token: CancellationToken,
    pub(super) pending_tasks: TaskSpawner,
}

pub(super) fn handle_account_tx(
    connection_epoch: u64,
    txs: &[LighterWsTx],
    context: &AckedOrderProbeContext,
) {
    for tx in txs {
        apply_create_supersession(tx, context);
        release_terminal_delayed_nonce(tx, context);

        if connection_epoch == context.connection_epoch.load(Ordering::Acquire) {
            apply_pending_modify_tx(tx, context);
        }
    }
}

fn release_terminal_delayed_nonce(tx: &LighterWsTx, context: &AckedOrderProbeContext) {
    // Release delayed holds on terminal non-create transactions only; delayed creates stay in
    // `acked_delayed_txs` until their create identity resolves so reconnect probes can still
    // emit terminal rejection/acceptance events.
    if !matches!(
        tx.status,
        LighterTxStatus::Executed | LighterTxStatus::Failed
    ) || tx.account_index != Some(context.credential.account_index())
        || !tx.tx_type.is_some_and(|tx_type| {
            tx_type != LighterTxType::CreateOrder as u8
                && tx_type != LighterTxType::CreateGroupedOrders as u8
        })
    {
        return;
    }

    let (Some(api_key_index), Some(nonce)) = (tx.api_key_index, tx.nonce) else {
        return;
    };

    let released_pending =
        context
            .dispatch
            .release_acked_delayed_nonce(api_key_index, nonce, &tx.hash);

    if released_pending && tx.status == LighterTxStatus::Executed {
        let _ = context.dispatch.nonce_manager.ack_success(
            context.credential.account_index(),
            api_key_index,
            nonce,
        );
    }
}

fn apply_pending_modify_tx(tx: &LighterWsTx, context: &AckedOrderProbeContext) {
    let Some(pending) = context.dispatch.pending_modify_by_hash(&tx.hash) else {
        return;
    };

    let PendingSendTxKind::Modify {
        client_order_id, ..
    } = pending.kind
    else {
        unreachable!("pending modification owns a modify transaction")
    };

    let failure = match tx_application_error(tx.status, &tx.event_info) {
        Ok(failure) => failure,
        Err(e) => {
            log::warn!(target: LOG_TARGET, "Lighter transaction update unavailable: {e}");
            return;
        }
    };

    if failure.is_none() && tx.status != LighterTxStatus::Executed {
        return;
    }

    let _ = context.dispatch.nonce_manager.ack_success(
        context.credential.account_index(),
        pending.api_key_index,
        pending.nonce,
    );

    if let Some(detail) = failure {
        let reason = format!("Lighter modify transaction failed: {detail}");
        reject_modify_order(
            &context.dispatch,
            &context.emitter,
            &pending,
            &CommandFailure::venue_rejected(&reason),
            context.clock.get_time_ns(),
            true,
        );
        return;
    }

    context
        .dispatch
        .set_pending_modify_executed(&client_order_id, &pending);
    let order = context
        .dispatch
        .order_events
        .lock()
        .get(&client_order_id)
        .and_then(|events| events.order.clone());

    if let Some(order) = order {
        confirm_executed_modify(&order, context);
    }
}

fn apply_create_supersession(tx: &LighterWsTx, context: &AckedOrderProbeContext) {
    let Some((api_key_index, nonce)) = tx.api_key_index.zip(tx.nonce) else {
        return;
    };

    if tx.status != LighterTxStatus::Executed
        || tx.account_index != Some(context.credential.account_index())
        || !matches!(tx.tx_type, Some(kind) if [
            LighterTxType::CreateOrder as u8,
            LighterTxType::CreateGroupedOrders as u8,
            LighterTxType::CancelOrder as u8,
            LighterTxType::CancelAllOrders as u8,
            LighterTxType::ModifyOrder as u8,
        ].contains(&kind))
    {
        return;
    }

    let hash = tx
        .hash
        .strip_prefix("0x")
        .or_else(|| tx.hash.strip_prefix("0X"))
        .unwrap_or(&tx.hash);

    if hash.len() == TX_HASH_BYTES * 2 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        reject_superseded_creates(
            &context.dispatch,
            &context.emitter,
            api_key_index,
            nonce,
            hash,
            context.clock.get_time_ns(),
        );
    }
}

pub(super) fn reject_superseded_creates(
    dispatch: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    api_key_index: u8,
    nonce: i64,
    executed_hash: &str,
    ts_event: UnixNanos,
) {
    let unanswered = dispatch.take_unanswered_creates(api_key_index, nonce);
    if unanswered.is_empty() {
        return;
    }

    let _events = dispatch.order_events.lock();

    for tx in unanswered {
        if tx_hash_matches(&tx.tx_hash, executed_hash)
            || tx.kind.creates().any(|(order, index)| {
                !dispatch.create_submission_is_pending(&order.client_order_id(), index, nonce)
            })
        {
            continue;
        }

        let command_id = tx.kind.create_command_id();

        for (order, index) in tx.kind.creates() {
            reject_create_order(
                dispatch,
                emitter,
                order,
                index,
                nonce,
                "Lighter create not applied: another transaction executed at its nonce",
                ts_event,
                false,
                command_id,
                None,
            );
        }
    }
}

fn confirm_executed_modify(order: &LighterOrder, context: &AckedOrderProbeContext) -> bool {
    let venue_order_id = VenueOrderId::new(&order.order_id);

    let Some(cloid) = context
        .dispatch
        .resolve_client_order_index_for_venue(order.client_order_index, venue_order_id)
    else {
        return false;
    };

    let Some(pending) = context.dispatch.pending_modify_executed(&cloid) else {
        return false;
    };

    if let Err(e) = confirm_modify_order(&pending, context, order) {
        log::debug!(target: LOG_TARGET, "Lighter executed modification awaits matching order state: {e}");
        return false;
    }

    true
}

async fn probe_acked_action(
    pending: &PendingSendTx,
    context: &AckedOrderProbeContext,
) -> anyhow::Result<()> {
    let (client_order_id, _) = acked_action_identity(pending)?;

    for attempt in 1..=ACKED_ORDER_PROBE_ATTEMPTS {
        if await_acked_delayed_execution(&pending.tx_hash, context).await {
            return Ok(());
        }

        if !acked_action_is_pending(pending, context) && !action_can_settle_create(pending, context)
        {
            return Ok(());
        }

        if probe_acked_action_once(pending, context).await {
            return Ok(());
        }

        if attempt < ACKED_ORDER_PROBE_ATTEMPTS {
            tokio::select! {
                biased;
                () = context.cancellation_token.cancelled() => return Ok(()),
                () = time::sleep(ACKED_ORDER_LOOKUP_DELAY) => {}
            }
        }
    }

    log::warn!(
        target: LOG_TARGET, "Lighter acknowledged action outcome unresolved for {client_order_id}; retaining pending action for reconciliation"
    );

    if matches!(pending.kind, PendingSendTxKind::Modify { .. }) {
        context
            .dispatch
            .mark_modify_probe_exhausted(&client_order_id, pending);
        let order = context
            .dispatch
            .order_events
            .lock()
            .get(&client_order_id)
            .and_then(|events| events.order.clone());

        if let Some(order) = order {
            recover_modify_from_order(&order, context);
        }
    }

    Ok(())
}

async fn await_acked_delayed_execution(tx_hash: &str, context: &AckedOrderProbeContext) -> bool {
    let mut waited_until_ms: Option<i64> = None;

    loop {
        let Some(exec_until_ms) = context.dispatch.tx_delayed_exec_until_ms(tx_hash) else {
            return false;
        };

        if waited_until_ms.is_some_and(|prev| exec_until_ms <= prev) {
            return false;
        }

        let now_ms = context.clock.get_time_ms() as i64;
        let baseline_ms = waited_until_ms.map_or(now_ms, |prev| prev.max(now_ms));
        let extra_ms = exec_until_ms
            .saturating_sub(baseline_ms)
            .clamp(0, MAX_TAKER_DELAY_MS as i64) as u64;

        if extra_ms == 0 {
            return false;
        }

        let cancelled = tokio::select! {
            biased;
            () = context.cancellation_token.cancelled() => true,
            () = time::sleep(Duration::from_millis(extra_ms)) => false,
        };

        if cancelled {
            return true;
        }

        waited_until_ms = Some(exec_until_ms);
    }
}

pub(super) fn recover_modify_from_order(
    order: &LighterOrder,
    context: &AckedOrderProbeContext,
) -> bool {
    if confirm_executed_modify(order, context) {
        return true;
    }

    if !order.status.is_terminal() {
        return false;
    }

    let venue_order_id = VenueOrderId::new(&order.order_id);

    let Some(cloid) = context
        .dispatch
        .resolve_client_order_index_for_venue(order.client_order_index, venue_order_id)
    else {
        return false;
    };

    context.dispatch.request_terminal_modify_recovery(&cloid)
}

pub(super) async fn recover_terminal_modify(
    order: &LighterOrder,
    cloid: ClientOrderId,
    pending: &PendingSendTx,
    context: &AckedOrderProbeContext,
) -> anyhow::Result<()> {
    let lookup = async {
        if !acked_action_is_pending(pending, context) {
            return Ok(());
        }

        context
            .dispatch
            .clear_terminal_modify_recovery_request(&cloid, pending);

        let resolved = match time::timeout(
            TERMINAL_RECOVERY_TIMEOUT,
            probe_acked_action_once(pending, context),
        )
        .await
        {
            Ok(resolved) => resolved,
            Err(_) => {
                log::warn!(target: LOG_TARGET, "Lighter terminal modify transaction lookup timed out for {cloid}");
                false
            }
        };

        let buffered = context
            .dispatch
            .order_events
            .lock()
            .get(&cloid)
            .and_then(|deferred| deferred.order.clone());
        let resolved = resolved
            || buffered
                .as_ref()
                .is_some_and(|order| confirm_executed_modify(order, context));

        if !resolved && release_terminal_modify(order, cloid, pending, context)?.is_continue() {
            recover_terminal_trades(order.market_index, order.order_index, cloid, context).await?;
        }

        Ok::<_, anyhow::Error>(())
    }
    .await;

    // A fill may arrive while the trade lookup holds the recovery claim
    let release = release_terminal_modify(order, cloid, pending, context);
    lookup.and(release).map(|_| ())
}

async fn probe_acked_action_once(
    pending: &PendingSendTx,
    context: &AckedOrderProbeContext,
) -> bool {
    match context.http_client.get_tx(pending.tx_hash.clone()).await {
        Ok(tx) => match resolve_acked_action(pending, context, tx).await {
            Ok(resolved) => return resolved,
            Err(e) => {
                log::warn!(target: LOG_TARGET, "Lighter action confirmation unavailable: {e}");
            }
        },
        Err(LighterHttpError::Venue { code: 21500, .. }) => {}
        Err(e) => {
            log::warn!(target: LOG_TARGET, "Lighter acknowledged action transaction lookup failed: {e}");
        }
    }

    false
}

pub(super) fn release_terminal_modify(
    order: &LighterOrder,
    cloid: ClientOrderId,
    pending: &PendingSendTx,
    context: &AckedOrderProbeContext,
) -> anyhow::Result<ControlFlow<()>> {
    let dispatch = &context.dispatch;
    let mut events = dispatch.order_events.lock();

    let PendingSendTxKind::Modify {
        instrument_id,
        venue_order_id,
        ..
    } = pending.kind
    else {
        return Ok(ControlFlow::Break(()));
    };

    let Some(identity) = dispatch
        .order_identities
        .get(&cloid)
        .map(|entry| entry.value().clone())
    else {
        return Ok(ControlFlow::Break(()));
    };

    let buffered = events
        .get(&cloid)
        .and_then(|deferred| deferred.order.as_ref())
        .cloned();
    let order = buffered.as_ref().unwrap_or(order);

    if !acked_action_is_pending(pending, context)
        || !order.status.is_terminal()
        || identity.instrument_id != instrument_id
        || identity.client_order_index != order.client_order_index
        || !terminal_matches_bound_order(order, &identity, venue_order_id, context)
        || dispatch.terminals_pending.lock().contains_key(&cloid)
    {
        return Ok(ControlFlow::Break(()));
    }

    let instrument = LIGHTER_INSTRUMENT_CACHE
        .get(&instrument_id)
        .context("missing modified order instrument")?;
    let shape = lighter_order_shape(order, &instrument, identity.order_type)?;

    let Some(confirmed) = dispatch.snapshot_for(&cloid) else {
        return Ok(ControlFlow::Break(()));
    };

    let quantity = confirmed.quantity.as_decimal();

    if !terminal_modify_shape_matches(order, &shape, &confirmed, &identity)
        || order.filled_base_amount > quantity
        || (order.status == LighterOrderStatus::Filled && order.filled_base_amount != quantity)
    {
        return Ok(ControlFlow::Break(()));
    }

    let deferred = events.entry(cloid).or_default();
    deferred.store_order(order);

    if deferred.order.as_ref() != Some(order) {
        return Ok(ControlFlow::Break(()));
    }

    let Some(filled_qty) = identity.filled_qty_with_deferred(&deferred.fills) else {
        return Ok(ControlFlow::Break(()));
    };

    if filled_qty < order.filled_base_amount {
        return Ok(ControlFlow::Continue(()));
    }

    if filled_qty == order.filled_base_amount
        && dispatch.clear_unconfirmed_modify_if_nonce(
            &cloid,
            pending.connection_epoch,
            pending.nonce,
        )
    {
        release_modify_events(cloid, dispatch, &context.emitter, &mut events);
    }

    Ok(ControlFlow::Break(()))
}

fn terminal_modify_shape_matches(
    order: &LighterOrder,
    shape: &OrderShapeSnapshot,
    confirmed: &OrderShapeSnapshot,
    identity: &OrderIdentity,
) -> bool {
    let trigger = identity.trigger_price();
    shape.price == confirmed.price
        && shape.trigger_price.or(trigger) == confirmed.trigger_price.or(trigger)
        && effective_modify_quantity(order, shape, identity) == confirmed.quantity.as_decimal()
}

fn effective_modify_quantity(
    order: &LighterOrder,
    shape: &OrderShapeSnapshot,
    identity: &OrderIdentity,
) -> Decimal {
    let quantity = shape.quantity.as_decimal();
    if order.status.is_terminal() && order.status != LighterOrderStatus::Filled {
        quantity - identity.reduced_qty()
    } else {
        quantity
    }
}

fn acked_action_identity(
    pending: &PendingSendTx,
) -> anyhow::Result<(ClientOrderId, LighterTxType)> {
    match pending.kind {
        PendingSendTxKind::Cancel {
            client_order_id, ..
        } => Ok((client_order_id, LighterTxType::CancelOrder)),
        PendingSendTxKind::Modify {
            client_order_id, ..
        } => Ok((client_order_id, LighterTxType::ModifyOrder)),
        _ => anyhow::bail!("acknowledged action requires a cancel or modify transaction"),
    }
}

fn acked_action_is_pending(pending: &PendingSendTx, context: &AckedOrderProbeContext) -> bool {
    match pending.kind {
        PendingSendTxKind::Cancel {
            command_id: Some(command_id),
            client_order_id,
            ..
        } => {
            context.connection_epoch.load(Ordering::Acquire) == pending.connection_epoch
                && context.dispatch.pending_cancel_identity(&client_order_id)
                    == Some((command_id, (pending.connection_epoch, pending.nonce)))
        }
        PendingSendTxKind::Modify {
            client_order_id, ..
        } => {
            context.dispatch.pending_modify_nonce(&client_order_id)
                == Some((pending.connection_epoch, pending.nonce))
        }
        _ => false,
    }
}

fn action_can_settle_create(pending: &PendingSendTx, context: &AckedOrderProbeContext) -> bool {
    context.dispatch.has_other_unanswered_create(
        pending.api_key_index,
        pending.nonce,
        &pending.tx_hash,
    )
}

pub(super) async fn resolve_acked_action(
    pending: &PendingSendTx,
    context: &AckedOrderProbeContext,
    tx: LighterTx,
) -> anyhow::Result<bool> {
    let (cloid, tx_type) = acked_action_identity(pending)?;
    anyhow::ensure!(
        tx_hash_matches(&tx.hash, &pending.tx_hash)
            && tx.tx_type == tx_type as u8
            && tx.account_index == context.credential.account_index()
            && tx.api_key_index == pending.api_key_index
            && tx.nonce == pending.nonce,
        "Lighter transaction lookup did not match acknowledged action identity"
    );

    if tx.status == LighterTxStatus::Executed {
        reject_superseded_creates(
            &context.dispatch,
            &context.emitter,
            pending.api_key_index,
            pending.nonce,
            &pending.tx_hash,
            context.clock.get_time_ns(),
        );
    }

    if matches!(
        tx.status,
        LighterTxStatus::Executed | LighterTxStatus::Failed
    ) {
        context.dispatch.release_acked_delayed_nonce(
            pending.api_key_index,
            pending.nonce,
            &pending.tx_hash,
        );
    }

    let is_modify = tx_type == LighterTxType::ModifyOrder;

    if !acked_action_is_pending(pending, context) {
        return Ok(!action_can_settle_create(pending, context));
    }

    if let Some(detail) = tx_application_error(tx.status, &tx.event_info)? {
        context.dispatch.release_acked_delayed_nonce(
            pending.api_key_index,
            pending.nonce,
            &pending.tx_hash,
        );

        let action = if is_modify { "modify" } else { "cancel" };
        let reason = format!("Lighter {action} transaction failed: {detail}");
        log::warn!(target: LOG_TARGET, "{reason} for nonce={}", pending.nonce);

        match pending.kind {
            PendingSendTxKind::Modify { .. } => reject_modify_order(
                &context.dispatch,
                &context.emitter,
                pending,
                &CommandFailure::venue_rejected(&reason),
                context.clock.get_time_ns(),
                true,
            ),
            PendingSendTxKind::Cancel { .. } => reject_cancel_order(
                &context.dispatch,
                &context.emitter,
                pending,
                &CommandFailure::venue_rejected(&reason),
                context.clock.get_time_ns(),
            ),
            _ => unreachable!("validated acknowledged action"),
        }

        // Execution failures consume their nonce, unlike pre-admission rejections
        return Ok(true);
    }

    if tx.status == LighterTxStatus::Executed {
        if is_modify {
            context
                .dispatch
                .set_pending_modify_executed(&cloid, pending);
        }

        return recover_acked_action_report(pending, context).await;
    }

    Ok(false)
}

pub(super) async fn recover_acked_action_report(
    pending: &PendingSendTx,
    context: &AckedOrderProbeContext,
) -> anyhow::Result<bool> {
    let (instrument_id, client_order_id, venue_order_id) = match pending.kind {
        PendingSendTxKind::Cancel {
            instrument_id,
            client_order_id,
            venue_order_id,
            ..
        }
        | PendingSendTxKind::Modify {
            instrument_id,
            client_order_id,
            venue_order_id,
            ..
        } => (instrument_id, client_order_id, venue_order_id),
        _ => return Ok(true),
    };

    let lookup = OrderReportLookup::new(
        &context.registry,
        &context.dispatch,
        Some(instrument_id),
        Some(&client_order_id),
        venue_order_id.as_ref(),
    )?;

    anyhow::ensure!(
        matches!(pending.kind, PendingSendTxKind::Modify { .. })
            || !context.dispatch.has_pending_modify(&client_order_id),
        "Lighter cancellation waits for modification confirmation"
    );
    let order = collect_order_while_pending(
        &context.http_client,
        &context.registry,
        &context.credential,
        &lookup,
        || acked_action_is_pending(pending, context),
    )
    .await?;

    if !acked_action_is_pending(pending, context) {
        return Ok(true);
    }

    let Some(order) = order else {
        return Ok(false);
    };

    if matches!(pending.kind, PendingSendTxKind::Modify { .. }) {
        confirm_modify_order(pending, context, &order)?;
        return Ok(true);
    }

    finish_acked_cancel_report(pending, &order, &lookup, client_order_id, context).await
}

async fn finish_acked_cancel_report(
    pending: &PendingSendTx,
    order: &LighterOrder,
    lookup: &OrderReportLookup,
    client_order_id: ClientOrderId,
    context: &AckedOrderProbeContext,
) -> anyhow::Result<bool> {
    record_child_order_fills(
        &context.dispatch,
        &context.registry,
        &context.credential,
        order,
    );

    recover_report_fills(order, context, true).await?;

    let events = context.dispatch.order_events.lock();

    if !acked_action_is_pending(pending, context) {
        return Ok(true);
    }

    if context
        .dispatch
        .terminals_pending
        .lock()
        .contains_key(&client_order_id)
        || events.get(&client_order_id).is_some_and(|deferred| {
            deferred
                .order
                .as_ref()
                .is_some_and(|order| order.status.is_terminal())
        })
        || context
            .dispatch
            .order_identity(&client_order_id)
            .is_some_and(|identity| position_fills_pending(&identity, &events, &context.dispatch))
    {
        return Ok(false);
    }

    let report = lookup.parse(
        order,
        &context.registry,
        context.account_id,
        context.clock.get_time_ns(),
        &context.dispatch,
    )?;
    let report = lookup.translate(&context.dispatch, report);

    if context
        .dispatch
        .order_identity(&client_order_id)
        .is_some_and(|identity| {
            !identity.report_fills_covered(&report, &[])
                || identity.has_publication()
                || child_report_conflicts_with_fills(&identity, &report, || {
                    events
                        .get(&client_order_id)
                        .is_some_and(DeferredOrderEvents::child_recovery_has_fills)
                })
        })
    {
        return Ok(false);
    }

    let resolved = report.order_status.is_closed();
    let current = if resolved {
        context.dispatch.clear_pending_cancel_if_nonce(
            &client_order_id,
            pending.connection_epoch,
            pending.nonce,
        )
    } else {
        context.dispatch.pending_cancel_nonce(&client_order_id)
            == Some((pending.connection_epoch, pending.nonce))
    };

    if !current {
        return Ok(true);
    }

    let report = if resolved {
        context
            .dispatch
            .clear_pending_order_action(&client_order_id);
        context
            .dispatch
            .bo_collateral
            .release_local_order(&client_order_id);
        context
            .dispatch
            .bo_collateral
            .release_external_order(&report.venue_order_id);
        report
    } else {
        context.dispatch.preserve_pending_order_status(report)
    };

    context.emitter.send_order_status_report(report);
    Ok(resolved)
}

pub(super) fn confirm_modify_order(
    pending: &PendingSendTx,
    context: &AckedOrderProbeContext,
    order: &LighterOrder,
) -> anyhow::Result<()> {
    let PendingSendTxKind::Modify {
        command_id,
        instrument_id,
        client_order_id: cloid,
        venue_order_id,
        ..
    } = pending.kind
    else {
        anyhow::bail!("Lighter modify confirmation requires a modify transaction");
    };

    let mut events = context.dispatch.order_events.lock();

    if !acked_action_is_pending(pending, context) {
        return Ok(());
    }

    let requested_version = context.dispatch.pending_modify_order_version(&cloid);
    let identity = context
        .dispatch
        .order_identity(&cloid)
        .or_else(|| {
            requested_version?;
            restore_modify_confirmation_identity(
                order,
                context,
                cloid,
                instrument_id,
                venue_order_id?,
            )
        })
        .context("missing modified order identity")?;

    let owned_version =
        confirm_modify_version(order, context, &identity, venue_order_id, requested_version)?;

    if identity.child_fill_baseline().is_some() {
        let expected_venue_order_id = venue_order_id.filter(|_| {
            identity.venue_order_id().is_some()
                || order.client_order_index == identity.client_order_index
        });

        anyhow::ensure!(
            expected_venue_order_id.is_some_and(|venue| {
                order_matches_identity(
                    order,
                    identity.instrument_id,
                    Some(venue),
                    &context.registry,
                    &context.credential,
                ) && identity.bind_confirmed_venue_order_id(venue)
            }),
            "Lighter child modify confirmation ownership mismatch",
        );

        if order.filled_base_amount > Decimal::ZERO {
            events
                .entry(cloid)
                .or_default()
                .record_child_recovery_fills(ObservedChildFill::Order(order.filled_base_amount));
        }
    }

    if order.status.is_terminal() {
        anyhow::ensure!(
            (identity.child_fill_baseline().is_some()
                || identity.client_order_index == order.client_order_index)
                && terminal_matches_bound_order(order, &identity, venue_order_id, context),
            "Lighter terminal modify confirmation ownership mismatch"
        );
    }

    anyhow::ensure!(
        order.status != LighterOrderStatus::Unknown,
        "Lighter modified order has an unknown status"
    );

    let instrument = LIGHTER_INSTRUMENT_CACHE
        .get(&identity.instrument_id)
        .context("missing modified order instrument")?;
    let mut shape = lighter_order_shape(order, &instrument, identity.order_type)?;
    let mut requested_shape = shape.clone();
    requested_shape.quantity =
        quantity_from_decimal(order.initial_base_amount, instrument.size_precision())?;
    anyhow::ensure!(
        context.dispatch.pending_modify_shape(&cloid).as_ref() == Some(&requested_shape),
        "Lighter executed modification shape is not available yet"
    );
    let mut updated = order_updated_from_shape(
        order,
        shape.clone(),
        &identity,
        cloid,
        context.account_id,
        context.emitter.trader_id(),
        context.clock.get_time_ns(),
        Some(command_id),
    )?;
    let effective_qty = effective_modify_quantity(order, &shape, &identity);
    if effective_qty != shape.quantity.as_decimal() {
        anyhow::ensure!(
            effective_qty >= order.filled_base_amount,
            "Lighter modified quantity is smaller than reported fills"
        );
        shape.quantity = quantity_from_decimal(effective_qty, instrument.size_precision())?;
        updated.quantity = shape.quantity;
        updated.reconciliation = true;
    }

    identity.record_reduction(order.initial_base_amount - shape.quantity.as_decimal());
    let mut deferred = events.remove(&cloid).unwrap_or_default();
    if deferred.order.as_ref().is_some_and(|buffered| {
        supersedes_modify_terminal(
            order,
            buffered,
            updated.ts_event,
            &instrument,
            &shape,
            &identity,
        )
    }) {
        deferred.order = None;
    }

    if let (Some(version), Some(venue_order_id)) = (owned_version, venue_order_id) {
        identity.record_order_version(venue_order_id, Some(version));

        if requested_version.is_some() {
            context
                .dispatch
                .venue_id_map
                .insert(cloid, VenueOrderBinding::Local(venue_order_id));
        }
    }

    context.dispatch.store_snapshot(cloid, shape);
    context
        .dispatch
        .publish_update(cloid, &identity, updated.event_id);
    context
        .emitter
        .send_order_event(OrderEventAny::Updated(updated));
    sync_binary_option_order_collateral(
        order,
        Some(cloid),
        Some(&instrument),
        &context.dispatch,
        &context.registry,
    );
    context
        .dispatch
        .clear_pending_modify_if_nonce(&cloid, pending.connection_epoch, pending.nonce);

    if order.status.is_terminal() || deferred.order.is_none() {
        deferred.store_order(order);
    }

    flush_modify_events(
        cloid,
        deferred,
        &context.dispatch,
        &context.emitter,
        &mut events,
    );
    drop(events);
    spawn_child_recoveries(context);
    Ok(())
}

fn restore_modify_confirmation_identity(
    order: &LighterOrder,
    context: &AckedOrderProbeContext,
    cloid: ClientOrderId,
    instrument_id: InstrumentId,
    venue_order_id: VenueOrderId,
) -> Option<OrderIdentity> {
    if !order_matches_identity(
        order,
        instrument_id,
        Some(venue_order_id),
        &context.registry,
        &context.credential,
    ) || !context.dispatch.restore_cached_order(
        venue_order_id,
        order.client_order_index,
        instrument_id,
    ) {
        return None;
    }

    context.dispatch.order_identity(&cloid)
}

fn confirm_modify_version(
    order: &LighterOrder,
    context: &AckedOrderProbeContext,
    identity: &OrderIdentity,
    venue_order_id: Option<VenueOrderId>,
    requested_version: Option<u64>,
) -> anyhow::Result<Option<u64>> {
    let owned_version = order.order_version.or(requested_version).filter(|_| {
        order_matches_identity(
            order,
            identity.instrument_id,
            venue_order_id,
            &context.registry,
            &context.credential,
        ) && (identity.client_order_index == order.client_order_index
            || (identity.child_fill_baseline().is_some()
                && identity.venue_order_id() == venue_order_id))
    });

    if let Some(requested) = requested_version {
        let observed = owned_version
            .context("Lighter versioned modification confirmation ownership mismatch")?;
        anyhow::ensure!(
            (requested..=MAX_ORDER_VERSION).contains(&observed),
            "Lighter executed modification version {requested} is not available yet"
        );
        anyhow::ensure!(
            venue_order_id.is_some_and(|venue| identity.bind_confirmed_venue_order_id(venue)),
            "Lighter versioned modification confirmation ownership mismatch"
        );
    }

    Ok(owned_version)
}

fn supersedes_modify_terminal(
    order: &LighterOrder,
    buffered: &LighterOrder,
    ts_event: UnixNanos,
    instrument: &InstrumentAny,
    shape: &OrderShapeSnapshot,
    identity: &OrderIdentity,
) -> bool {
    if !buffered.status.is_terminal() {
        return false;
    }

    if order.filled_base_amount > buffered.filled_base_amount {
        return true;
    }

    if order.status.is_terminal() {
        return false;
    }

    let same_fills = order.filled_base_amount == buffered.filled_base_amount;
    let newer = order_update_is_newer(ts_event, buffered.updated_at);
    (same_fills && newer)
        || (buffered.filled_base_amount.is_zero()
            && lighter_order_shape(buffered, instrument, identity.order_type).is_ok_and(|prior| {
                !terminal_modify_shape_matches(buffered, &prior, shape, identity)
            }))
}

pub(super) fn order_update_is_newer(ts_event: UnixNanos, prior_timestamp: i64) -> bool {
    parse_optional_order_timestamp(prior_timestamp)
        .is_ok_and(|prior| prior != UnixNanos::default() && ts_event > prior)
}

pub(super) fn flush_modify_events(
    cloid: ClientOrderId,
    mut deferred: DeferredOrderEvents,
    dispatch: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    events: &mut AHashMap<ClientOrderId, DeferredOrderEvents>,
) {
    if let Some(identity) = dispatch.order_identity(&cloid) {
        if identity.child_fill_baseline().is_some() {
            if let Some(order) = deferred
                .order
                .as_ref()
                .filter(|order| is_order_triggered(order))
            {
                dispatch_deferred_order(cloid, order, dispatch, emitter);
            }
        } else if !identity.has_inferred_fills()
            && let Some(order) = deferred.order.take_if(|order| order.status.is_terminal())
        {
            let mut terminals = dispatch.terminals_pending.lock();

            let terminal = terminals.entry(cloid).or_insert(PendingTerminal {
                order,
                event: None,
                retry_at: time::Instant::now(),
                attempts: 0,
            });

            terminal.event = None;
        }
    }

    events.insert(cloid, deferred);
    publish_child_recovery(cloid, events, dispatch, emitter);
    release_terminal(cloid, false, dispatch, emitter, events);
}

pub(super) fn flush_order_terminal(
    cloid: ClientOrderId,
    deferred: DeferredOrderEvents,
    dispatch: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    events: &AHashMap<ClientOrderId, DeferredOrderEvents>,
) {
    for fill in deferred.fills {
        if dispatch.mark_trade_seen(fill.trade_id) {
            dispatch_lighter_fill(fill, emitter, dispatch, events);
        }
    }

    let Some(order) = deferred.order else {
        return;
    };

    dispatch_deferred_order(cloid, &order, dispatch, emitter);
}

pub(super) fn dispatch_deferred_order(
    cloid: ClientOrderId,
    order: &LighterOrder,
    dispatch: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
) {
    let Some(identity) = dispatch
        .order_identities
        .get(&cloid)
        .map(|entry| entry.value().clone())
    else {
        return;
    };

    let Some(instrument) = LIGHTER_INSTRUMENT_CACHE.get(&identity.instrument_id) else {
        return;
    };

    let ts_init = get_atomic_clock_realtime().get_time_ns();

    if order.status == LighterOrderStatus::Filled {
        dispatch_owned_order(
            order,
            &instrument,
            &identity,
            cloid,
            VenueOrderId::new(&order.order_id),
            dispatch,
            emitter,
            emitter.account_id(),
            emitter.trader_id(),
            ts_init,
        );
        return;
    }

    let context = OpenFrameContext {
        accepted_already_emitted: dispatch.accepted_was_emitted(&cloid),
        triggered_already_emitted: dispatch.triggered_was_emitted(&cloid),
        shape_changed: false,
    };

    match parse_lighter_order_event(
        order,
        &instrument,
        &identity,
        cloid,
        emitter.account_id(),
        emitter.trader_id(),
        context,
        ts_init,
    ) {
        Ok(Some(event)) => {
            let Some(event) = defer_terminal(order, event, &identity, cloid, dispatch) else {
                return;
            };

            dispatch_tracked_order_event(
                event,
                cloid,
                VenueOrderId::new(&order.order_id),
                &identity,
                emitter.account_id(),
                emitter.trader_id(),
                emitter,
                dispatch,
                ts_init,
            );
        }
        Ok(None) => {}
        Err(e) => {
            log::error!(target: LOG_TARGET, "Failed to parse deferred Lighter order for {cloid}: {e}");
        }
    }
}

async fn probe_acked_create(
    probe: &AckedOrderProbe,
    context: &AckedOrderProbeContext,
) -> anyhow::Result<()> {
    let client_order_id = probe.order.client_order_id();
    let unanswered = probe.connection_epoch.is_none();
    let mut transaction_executed = false;

    for attempt in 1..=ACKED_ORDER_PROBE_ATTEMPTS {
        if await_acked_delayed_execution(&probe.tx_hash, context).await {
            return Ok(());
        }

        match probe_acked_create_once(probe, context, attempt).await? {
            ControlFlow::Break(()) => return Ok(()),
            ControlFlow::Continue(executed) => transaction_executed |= executed,
        }

        if attempt < ACKED_ORDER_PROBE_ATTEMPTS {
            tokio::select! {
                biased;
                () = context.cancellation_token.cancelled() => return Ok(()),
                () = time::sleep(ACKED_ORDER_LOOKUP_DELAY) => {}
            }
        }
    }

    if transaction_executed && !unanswered {
        let _ = context.dispatch.confirm_create_submission(
            &client_order_id,
            probe.client_order_index,
            probe.nonce,
        );
        log::warn!(
            target: LOG_TARGET, "Lighter acknowledged create transaction executed without a queryable order for {client_order_id}; retaining identity for reconciliation",
        );
    } else {
        log::warn!(
            target: LOG_TARGET, "Lighter create outcome unresolved after {ACKED_ORDER_PROBE_ATTEMPTS} transaction lookups for {client_order_id}; retaining identity for reconciliation",
        );
    }

    Ok(())
}

async fn probe_acked_create_once(
    probe: &AckedOrderProbe,
    context: &AckedOrderProbeContext,
    attempt: usize,
) -> anyhow::Result<ControlFlow<(), bool>> {
    let client_order_id = probe.order.client_order_id();
    let unanswered = probe.connection_epoch.is_none();

    if probe
        .connection_epoch
        .is_some_and(|epoch| context.connection_epoch.load(Ordering::Acquire) != epoch)
    {
        log::warn!(
            target: LOG_TARGET, "Lighter acknowledged create outcome unresolved after reconnect for {client_order_id}; retaining identity for reconciliation",
        );
        return Ok(ControlFlow::Break(()));
    }

    let pending = context.dispatch.create_submission_is_pending(
        &client_order_id,
        probe.client_order_index,
        probe.nonce,
    );
    let resolved =
        !pending || (!unanswered && probe_acked_create_report(probe, context, attempt).await);

    if resolved
        && !context.dispatch.has_other_unanswered_create(
            probe.api_key_index,
            probe.nonce,
            &probe.tx_hash,
        )
    {
        return Ok(ControlFlow::Break(()));
    }

    match probe_acked_create_tx(probe, context, attempt).await? {
        ControlFlow::Break(Some(venue_order_id)) => {
            bind_create_receipt(probe, context, venue_order_id, !probe.order.is_post_only());
            Ok(ControlFlow::Break(()))
        }
        ControlFlow::Break(None) => Ok(ControlFlow::Break(())),
        ControlFlow::Continue(executed) => Ok(ControlFlow::Continue(executed)),
    }
}

pub(super) async fn probe_acked_create_report(
    probe: &AckedOrderProbe,
    context: &AckedOrderProbeContext,
    attempt: usize,
) -> bool {
    let AckedOrderProbe {
        order,
        client_order_index,
        nonce,
        ..
    } = probe;

    let client_order_id = order.client_order_id();

    let report = match lookup_create_order_status_report(
        &context.http_client,
        &context.registry,
        &context.credential,
        context.account_id,
        order.instrument_id(),
        client_order_id,
        *client_order_index,
        *nonce,
        &context.dispatch,
        context.clock,
    )
    .await
    {
        Ok(report) => report,
        Err(e) => {
            log::warn!(
                target: LOG_TARGET, "Lighter acknowledged create order lookup failed for {client_order_id} on attempt {attempt}: {e:?}",
            );
            None
        }
    };

    if let Some(report) = report {
        let _events = context.dispatch.order_events.lock();

        if context
            .dispatch
            .order_identity(&client_order_id)
            .is_some_and(|identity| {
                !identity.report_fills_covered(&report, &[]) || identity.has_publication()
            })
        {
            return false;
        }

        if context.dispatch.observe_create_submission(
            &client_order_id,
            *client_order_index,
            *nonce,
            report.venue_order_id,
        ) {
            context.dispatch.seed_accepted_from_report(&report);
            context.emitter.send_order_status_report(report);
        }

        return true;
    }

    false
}

async fn probe_acked_create_tx(
    probe: &AckedOrderProbe,
    context: &AckedOrderProbeContext,
    attempt: usize,
) -> anyhow::Result<ControlFlow<Option<VenueOrderId>, bool>> {
    let AckedOrderProbe {
        command_id,
        order,
        client_order_index,
        connection_epoch,
        nonce,
        api_key_index,
        tx_hash,
        ..
    } = probe;

    let client_order_id = order.client_order_id();
    let unanswered = connection_epoch.is_none();

    let tx = match context.http_client.get_tx(tx_hash.clone()).await {
        Ok(tx) => tx,
        Err(LighterHttpError::Venue { code: 21500, .. }) => {
            return Ok(ControlFlow::Continue(false));
        }
        Err(e) => {
            log::warn!(
                target: LOG_TARGET, "Lighter acknowledged create transaction lookup failed for {client_order_id} on attempt {attempt}: {e}",
            );
            return Ok(ControlFlow::Continue(false));
        }
    };

    if unanswered
        && (tx.tx_type != LighterTxType::CreateOrder as u8
            || !tx.info.trim_start().starts_with('{')
            || !matches!(
                tx.status,
                LighterTxStatus::Failed | LighterTxStatus::Executed
            ))
    {
        return Ok(ControlFlow::Continue(false));
    }

    validate_acked_create_tx(
        &tx,
        context.credential.account_index(),
        *api_key_index,
        *client_order_index,
        *nonce,
        tx_hash,
    )?;

    apply_create_receipt_status(probe, context, tx.status);

    let executed = tx.status == LighterTxStatus::Executed;
    let unanswered_execution = unanswered && executed;

    // Serde also accepts positional arrays for derived structs
    let event = parse_acked_tx_event(&tx.event_info)
        .and_then(|event| {
            anyhow::ensure!(
                !unanswered || tx.event_info.trim_start().starts_with('{'),
                "Lighter create event must be a JSON object"
            );
            Ok(event)
        })
        .inspect_err(|e| {
            log::warn!(
                target: LOG_TARGET, "Lighter create transaction carried invalid event_info for {client_order_id}: {e}",
            );
        });

    if unanswered_execution && event.is_err() {
        return Ok(ControlFlow::Continue(false));
    }

    let event = event.unwrap_or_default();
    if tx.status == LighterTxStatus::Failed || !event.app_error.is_empty() {
        let detail = acked_tx_error_detail(&event.app_error);

        let source = if unanswered {
            "unanswered"
        } else {
            "acknowledged"
        };

        let reason =
            format!("Lighter sequencer rejected {source} create transaction {tx_hash}: {detail}");
        reject_create_order(
            &context.dispatch,
            &context.emitter,
            order,
            *client_order_index,
            *nonce,
            &reason,
            context.clock.get_time_ns(),
            lighter_reason_indicates_post_only_rejection(detail),
            *command_id,
            connection_epoch.map(|epoch| (context.connection_epoch.as_ref(), epoch)),
        );
        return Ok(ControlFlow::Break(None));
    }

    if unanswered_execution {
        let receipt = parse_create_receipt(probe, context, &tx.event_info)?;
        return Ok(
            receipt.map_or(ControlFlow::Continue(true), |venue_order_id| {
                ControlFlow::Break(Some(venue_order_id))
            }),
        );
    }

    Ok(ControlFlow::Continue(executed))
}

fn apply_create_receipt_status(
    probe: &AckedOrderProbe,
    context: &AckedOrderProbeContext,
    status: LighterTxStatus,
) {
    let dispatch = &context.dispatch;

    match status {
        LighterTxStatus::Failed if probe.connection_epoch.is_none() => {
            dispatch.release_pending_nonce(probe.api_key_index, probe.nonce, &probe.tx_hash);
        }
        LighterTxStatus::Executed => {
            if probe.connection_epoch.is_none() {
                let _ = dispatch.nonce_manager.sync_from_venue(
                    context.credential.account_index(),
                    probe.api_key_index,
                    probe.nonce.saturating_add(1),
                );
            }

            reject_superseded_creates(
                dispatch,
                &context.emitter,
                probe.api_key_index,
                probe.nonce,
                &probe.tx_hash,
                context.clock.get_time_ns(),
            );
        }
        _ => {}
    }
}

fn parse_create_receipt(
    probe: &AckedOrderProbe,
    context: &AckedOrderProbeContext,
    event_info: &str,
) -> anyhow::Result<Option<VenueOrderId>> {
    let receipt: CreateReceipt =
        serde_json::from_str(event_info).context("failed to parse Lighter create receipt")?;

    let Some(order) = receipt.order.filter(|order| {
        receipt.app_error.as_deref() == Some("") && order.get().trim_start().starts_with('{')
    }) else {
        return Ok(None);
    };

    let order: CreateReceiptOrder =
        serde_json::from_str(order.get()).context("failed to parse Lighter receipt order")?;

    anyhow::ensure!(
        order.order_index > 0
            && order.account_index == context.credential.account_index()
            && order.client_order_index == probe.client_order_index
            && receipt.market_index.is_some()
            && context.registry.market_index(&probe.order.instrument_id()) == receipt.market_index,
        "Lighter create receipt did not match the unanswered submission"
    );

    Ok(Some(VenueOrderId::new(order.order_index.to_string())))
}

fn bind_create_receipt(
    probe: &AckedOrderProbe,
    context: &AckedOrderProbeContext,
    venue_order_id: VenueOrderId,
    emit_accepted: bool,
) -> bool {
    let dispatch = &context.dispatch;
    let _events = dispatch.order_events.lock();
    let cloid = probe.order.client_order_id();

    let Some(identity) = dispatch.order_identity(&cloid) else {
        return false;
    };

    if !dispatch.observe_create_submission(
        &cloid,
        probe.client_order_index,
        probe.nonce,
        venue_order_id,
    ) {
        return false;
    }

    if emit_accepted {
        ensure_accepted_emitted(
            cloid,
            venue_order_id,
            &identity,
            context.account_id,
            context.emitter.trader_id(),
            &context.emitter,
            dispatch,
            context.clock.get_time_ns(),
        );
    }

    true
}

#[derive(Deserialize)]
struct CreateReceipt<'a> {
    #[serde(rename = "ae")]
    app_error: Option<String>,
    #[serde(rename = "m")]
    market_index: Option<i64>,
    #[serde(borrow, rename = "to")]
    order: Option<&'a serde_json::value::RawValue>,
}

#[derive(Deserialize)]
struct CreateReceiptOrder {
    #[serde(rename = "i")]
    order_index: i64,
    #[serde(rename = "u")]
    client_order_index: i64,
    #[serde(rename = "a")]
    account_index: i64,
}

#[derive(Deserialize)]
struct AckedCreateTxInfo {
    #[serde(rename = "ClientOrderIndex")]
    client_order_index: i64,
}

#[derive(Deserialize)]
struct AckedCreateGroupTxInfo {
    #[serde(rename = "Orders")]
    orders: Vec<AckedCreateTxInfo>,
}

#[derive(Default, Deserialize)]
pub(super) struct AckedTxEvent {
    #[serde(default, rename = "ae")]
    pub(super) app_error: String,
}

fn validate_acked_create_tx(
    tx: &LighterTx,
    account_index: i64,
    api_key_index: u8,
    client_order_index: i64,
    nonce: i64,
    tx_hash: &str,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        tx_hash_matches(&tx.hash, tx_hash)
            && matches!(tx.tx_type, value if value == LighterTxType::CreateOrder as u8 || value == LighterTxType::CreateGroupedOrders as u8)
            && tx.account_index == account_index
            && tx.api_key_index == api_key_index
            && tx.nonce == nonce,
        "Lighter transaction lookup did not match acknowledged create identity",
    );

    if tx.tx_type == LighterTxType::CreateGroupedOrders as u8 {
        let info: AckedCreateGroupTxInfo = serde_json::from_str(&tx.info)
            .context("failed to parse Lighter grouped transaction info")?;
        anyhow::ensure!(
            info.orders
                .iter()
                .any(|order| order.client_order_index == client_order_index),
            "Lighter transaction lookup did not include acknowledged client_order_index {client_order_index}"
        );
        return Ok(());
    }

    let info: AckedCreateTxInfo = serde_json::from_str(&tx.info)
        .context("failed to parse Lighter create transaction info")?;
    anyhow::ensure!(
        info.client_order_index == client_order_index,
        "Lighter transaction lookup returned client_order_index {} for acknowledged create {client_order_index}",
        info.client_order_index,
    );
    Ok(())
}

pub(super) fn parse_acked_tx_event(event_info: &str) -> anyhow::Result<AckedTxEvent> {
    if event_info.trim().is_empty() {
        return Ok(AckedTxEvent::default());
    }

    serde_json::from_str(event_info).context("failed to parse Lighter transaction event")
}

fn tx_application_error(
    status: LighterTxStatus,
    event_info: &str,
) -> anyhow::Result<Option<String>> {
    let event = match parse_acked_tx_event(event_info) {
        Ok(event) => event,
        Err(e) if status == LighterTxStatus::Failed => {
            log::warn!(target: LOG_TARGET, "Lighter failed transaction carried invalid event_info: {e}");
            AckedTxEvent::default()
        }
        Err(e) => return Err(e),
    };

    Ok(
        (status == LighterTxStatus::Failed || !event.app_error.is_empty())
            .then(|| acked_tx_error_detail(&event.app_error).to_owned()),
    )
}

fn acked_tx_error_detail(app_error: &str) -> &str {
    if app_error.is_empty() {
        "transaction failed without an application error"
    } else {
        app_error
    }
}

#[derive(Clone, Debug)]
pub(super) struct AckedOrderProbe {
    pub(super) command_id: Option<UUID4>,
    pub(super) order: Box<OrderAny>,
    pub(super) client_order_index: i64,
    // Receipt-only probes stay valid across connection epochs
    pub(super) connection_epoch: Option<u64>,
    pub(super) nonce: i64,
    pub(super) api_key_index: u8,
    pub(super) tx_hash: String,
    pub(super) submitted_at: UnixNanos,
    pub(super) expected_delay_ms: u64,
}

impl AckedOrderProbe {
    fn remaining_delay_ms(&self, now: UnixNanos) -> u64 {
        let elapsed_ms = now.as_u64().saturating_sub(self.submitted_at.as_u64()) / 1_000_000;
        self.expected_delay_ms.saturating_sub(elapsed_ms)
    }

    pub(super) fn for_query(cmd: &QueryOrder, dispatch: &WsDispatchState) -> Option<Self> {
        if cmd.venue_order_id.is_some()
            || dispatch
                .lookup_venue_order_id(&cmd.client_order_id)
                .is_some()
        {
            return None;
        }

        let queue = dispatch.pending_sendtx.lock();

        let pending = queue.iter().rev().find(|pending| {
            pending
                .kind
                .is_ioc_create_for(cmd.instrument_id, cmd.client_order_id)
        })?;

        let mut probe = Self::from_pending(pending)?;
        probe.connection_epoch = None;
        Some(probe)
    }

    pub(super) fn from_pending(pending: &PendingSendTx) -> Option<Self> {
        let PendingSendTxKind::Create {
            command_id,
            order,
            client_order_index,
        } = &pending.kind
        else {
            return None;
        };

        Some(Self {
            command_id: *command_id,
            order: order.clone(),
            client_order_index: *client_order_index,
            connection_epoch: Some(pending.connection_epoch),
            nonce: pending.nonce,
            api_key_index: pending.api_key_index,
            tx_hash: pending.tx_hash.clone(),
            submitted_at: pending.submitted_at,
            expected_delay_ms: pending.expected_delay_ms,
        })
    }
}

// SendTxRejected: attribute by echoed tx_hash when present (authoritative,
// no fallback on a miss); otherwise pop only when one transaction is pending
// for Ack, or head-within-window for BareError. Create emits OrderRejected,
// cancel/modify emit their typed rejections, and Other recovers via
// reconciliation. Nonce rollback requires the rejected allocation to still own the tail.
// Returns true on an invalid-nonce code: the sequential stream is wedged and
// needs a hard refresh.
#[expect(
    clippy::too_many_arguments,
    reason = "shared terminal create transition keeps cleanup and event attribution together"
)]
fn reject_create_order(
    dispatch: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    order: &OrderAny,
    client_order_index: i64,
    nonce: i64,
    reason: &str,
    now: UnixNanos,
    due_post_only: bool,
    causation_id: Option<UUID4>,
    connection_epoch: Option<(&AtomicU64, u64)>,
) -> bool {
    let cloid = order.client_order_id();
    if !dispatch.reject_create_submission(&cloid, client_order_index, nonce, connection_epoch) {
        log::warn!(
            target: LOG_TARGET, "Ignored stale Lighter create rejection for cloid={cloid} client_order_index={client_order_index} nonce={nonce}",
        );
        return false;
    }

    emitter.emit_order_rejected(order, reason, now, due_post_only, causation_id);
    true
}

#[expect(
    clippy::too_many_arguments,
    reason = "consumer-loop sink that flattens one SendTxRejected message without a wrapper struct"
)]
pub(super) fn handle_send_tx_rejection_for_connection(
    dispatch: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    account_index: Option<i64>,
    connection_epoch: u64,
    now: UnixNanos,
    source: SendTxRejectionSource,
    code: Option<i64>,
    message: &str,
    tx_hash: Option<&str>,
) -> bool {
    let needs_nonce_resync = code == Some(LIGHTER_ERROR_CODE_INVALID_NONCE);
    let failure = venue_rejection_failure(code, message);

    let pending = match tx_hash {
        Some(hash) => dispatch.remove_pending_sendtx_by_hash(connection_epoch, hash),
        None => match source {
            SendTxRejectionSource::Ack => dispatch.pop_pending_sendtx_if_only(connection_epoch),
            SendTxRejectionSource::BareError => dispatch.pop_pending_sendtx_if_only_within(
                connection_epoch,
                now,
                SENDTX_BARE_ERROR_WINDOW_MS,
            ),
        },
    };

    let Some(pending) = pending else {
        log::warn!(
            target: LOG_TARGET, "Lighter sendTx rejection unattributed (source={source:?} code={code:?}): {message:?}",
        );
        return needs_nonce_resync;
    };

    reject_pending_sendtx(
        dispatch,
        emitter,
        account_index,
        &pending,
        &failure,
        now,
        lighter_reason_indicates_post_only_rejection(message),
    );

    needs_nonce_resync
}

pub(super) fn reject_pending_sendtx(
    dispatch: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    account_index: Option<i64>,
    pending: &PendingSendTx,
    failure: &CommandFailure,
    now: UnixNanos,
    due_post_only: bool,
) {
    let reason = command_failure_reason(failure);
    log::warn!(
        target: LOG_TARGET, "{reason}, nonce={} api_key_index={}",
        pending.nonce,
        pending.api_key_index
    );

    if let Some(account_index) = account_index {
        let _ = dispatch.nonce_manager.ack_failure_if_owned(
            account_index,
            pending.api_key_index,
            pending.nonce,
            pending.nonce_allocation_id,
        );
    }

    let command_id = pending.kind.create_command_id();

    for (order, client_order_index) in pending.kind.creates() {
        reject_create_order(
            dispatch,
            emitter,
            order,
            client_order_index,
            pending.nonce,
            reason,
            now,
            due_post_only,
            command_id,
            None,
        );
    }

    match &pending.kind {
        PendingSendTxKind::Create { .. } | PendingSendTxKind::CreateGroup { .. } => {}
        PendingSendTxKind::Cancel { .. } => {
            reject_cancel_order(dispatch, emitter, pending, failure, now);
        }
        PendingSendTxKind::Modify { .. } => {
            reject_modify_order(dispatch, emitter, pending, failure, now, false);
        }
        PendingSendTxKind::Other => {}
    }
}

fn reject_cancel_order(
    dispatch: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    pending: &PendingSendTx,
    failure: &CommandFailure,
    now: UnixNanos,
) {
    let PendingSendTxKind::Cancel {
        command_id: Some(command_id),
        strategy_id,
        instrument_id,
        client_order_id,
        venue_order_id,
        ..
    } = pending.kind
    else {
        return;
    };

    dispatch.clear_pending_cancel_if_command(&client_order_id, command_id);

    match failure {
        CommandFailure::NotSent(reason) => emitter.emit_order_cancel_denied_event(
            strategy_id,
            instrument_id,
            client_order_id,
            venue_order_id,
            reason,
            now,
            Some(command_id),
        ),
        CommandFailure::VenueRejected(reason) => emitter.emit_order_cancel_rejected_event(
            strategy_id,
            instrument_id,
            client_order_id,
            venue_order_id,
            reason,
            now,
            Some(command_id),
        ),
        _ => {}
    }
}

pub(super) fn reject_modify_order(
    dispatch: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    pending: &PendingSendTx,
    failure: &CommandFailure,
    now: UnixNanos,
    require_pending: bool,
) {
    let PendingSendTxKind::Modify {
        command_id,
        strategy_id,
        instrument_id,
        client_order_id,
        venue_order_id,
    } = pending.kind
    else {
        return;
    };

    let mut events = dispatch.order_events.lock();
    let current = dispatch.clear_pending_modify_if_command(&client_order_id, command_id);
    if require_pending && !current {
        return;
    }

    match failure {
        CommandFailure::NotSent(reason) => emitter.emit_order_modify_denied_event(
            strategy_id,
            instrument_id,
            client_order_id,
            venue_order_id,
            reason,
            now,
            Some(command_id),
        ),
        CommandFailure::VenueRejected(reason) => emitter.emit_order_modify_rejected_event(
            strategy_id,
            instrument_id,
            client_order_id,
            venue_order_id,
            reason,
            now,
            Some(command_id),
        ),
        _ => {}
    }

    if current {
        release_modify_events(client_order_id, dispatch, emitter, &mut events);
    }
}

pub(super) fn release_modify_events(
    cloid: ClientOrderId,
    dispatch: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    events: &mut AHashMap<ClientOrderId, DeferredOrderEvents>,
) {
    if let Some(deferred) = events.remove(&cloid) {
        flush_modify_events(cloid, deferred, dispatch, emitter, events);
    } else {
        publish_child_recovery(cloid, events, dispatch, emitter);
    }
}

fn lighter_reason_indicates_post_only_rejection(reason: &str) -> bool {
    let normalized: String = reason
        .chars()
        .filter_map(|ch| {
            if ch == '-' || ch == '_' || ch.is_whitespace() {
                None
            } else {
                Some(ch.to_ascii_lowercase())
            }
        })
        .collect();

    normalized.contains("postonly") || normalized.contains("postwouldexecute")
}

pub(super) fn pending_modify_report_ready(
    cloid: &ClientOrderId,
    index: i64,
    report: &OrderStatusReport,
    dispatch: &WsDispatchState,
) -> bool {
    if !matches!(
        report.order_status,
        OrderStatus::Accepted | OrderStatus::Triggered | OrderStatus::PartiallyFilled
    ) || report.client_order_id != Some(*cloid)
    {
        return false;
    }

    let Some(identity) = dispatch.order_identities.get(cloid) else {
        return false;
    };

    if identity.client_order_index != index
        || identity.instrument_id != report.instrument_id
        || !identity.matches_venue_order_id(report.venue_order_id)
        || identity.filled_qty() != report.filled_qty.as_decimal()
    {
        return false;
    }

    let Some(shape) = dispatch.snapshot_for(cloid) else {
        return false;
    };

    shape.quantity == report.quantity
        && (!LIMIT_ORDER_TYPES.contains(&identity.order_type) || shape.price == report.price)
        && shape.trigger_price.or(identity.trigger_price()) == report.trigger_price
}

pub(super) async fn query_unanswered_create(
    cmd: &QueryOrder,
    probe: &AckedOrderProbe,
    context: &AckedOrderProbeContext,
) -> anyhow::Result<()> {
    if !context.dispatch.create_submission_is_pending(
        &cmd.client_order_id,
        probe.client_order_index,
        probe.nonce,
    ) {
        return Ok(());
    }

    let ControlFlow::Break(Some(venue_order_id)) = probe_acked_create_tx(probe, context, 1).await?
    else {
        return Ok(());
    };

    let lookup = OrderReportLookup::new(
        &context.registry,
        &context.dispatch,
        Some(cmd.instrument_id),
        Some(&cmd.client_order_id),
        Some(&venue_order_id),
    )?
    .with_terminal_only();

    let Some(mut order) = collect_order(
        &context.http_client,
        &context.registry,
        &context.credential,
        &lookup,
    )
    .await?
    else {
        return Ok(());
    };

    anyhow::ensure!(
        order.order_id == venue_order_id.as_str()
            && order.client_order_index == probe.client_order_index
            && order.owner_account_index == context.credential.account_index()
            && context.registry.instrument_id(order.market_index) == Some(cmd.instrument_id),
        "Lighter order did not match the unanswered create receipt"
    );

    let filled = order.status == LighterOrderStatus::Filled;
    let trades = if filled {
        let trades = time::timeout(
            TERMINAL_RECOVERY_TIMEOUT,
            collect_order_trades(order.market_index, order.order_index, context),
        )
        .await
        .context("Lighter filled-order trade lookup timed out")??;

        if !create_trades_cover_fill(probe, &order, &trades, context)? {
            return Ok(());
        }

        trades
    } else {
        Vec::new()
    };

    if !bind_create_receipt(probe, context, venue_order_id, false) {
        return Ok(());
    }

    // Route the terminal row by the receipt-verified numeric client index
    order.client_order_id = order.client_order_index.to_string();
    dispatch_lighter_order(
        &order,
        &context.dispatch,
        &context.emitter,
        &context.registry,
        context.account_id,
        Some(context.credential.account_index()),
        context.clock.get_time_ns(),
    );

    if filled {
        dispatch_terminal_trades(&trades, cmd.client_order_id, venue_order_id, context);
    }

    Ok(())
}

fn create_trades_cover_fill(
    probe: &AckedOrderProbe,
    order: &LighterOrder,
    trades: &[LighterTrade],
    context: &AckedOrderProbeContext,
) -> anyhow::Result<bool> {
    let instrument = LIGHTER_INSTRUMENT_CACHE
        .get(&probe.order.instrument_id())
        .map(|instrument| instrument.value().clone())
        .context("missing Lighter filled order instrument")?;
    let ts_init = context.clock.get_time_ns();
    let venue_order_id = VenueOrderId::new(&order.order_id);
    let mut seen = AHashSet::new();
    let mut quantity = Decimal::ZERO;

    for trade in trades {
        let report = parse_terminal_trade(
            trade,
            venue_order_id,
            probe.order.order_side(),
            &instrument,
            context,
            ts_init,
        )?;

        if seen.insert(report.trade_id) {
            quantity += report.last_qty.as_decimal();
        }
    }

    Ok(quantity == order.filled_base_amount)
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeSet,
        num::NonZeroU32,
        ops::ControlFlow,
        str::FromStr,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use ahash::{AHashMap, AHashSet};
    use axum::{Router, routing::get};
    use nautilus_common::{
        clients::ExecutionClient,
        messages::{
            ExecutionEvent, ExecutionReport,
            execution::{GenerateOrderStatusReports, ModifyOrder},
        },
    };
    use nautilus_core::{UUID4, UnixNanos};
    use nautilus_live::{ExecutionEventEmitter, execution::failure::CommandFailure};
    use nautilus_model::{
        enums::{OrderSide, OrderStatus, OrderType, TimeInForce},
        events::OrderEventAny,
        identifiers::{ClientOrderId, VenueOrderId},
        instruments::Instrument,
        orders::{Order, OrderTestBuilder},
        reports::FillReport,
        types::{Price, Quantity},
    };
    use nautilus_network::ratelimiter::quota::Quota;
    use rstest::rstest;
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;
    use tokio_util::sync::CancellationToken;
    use ustr::Ustr;

    use super::{
        super::{
            LighterExecutionClient,
            binary_options::MAX_TAKER_DELAY_MS,
            fixtures::{
                ChildFillEvidence, DispatcherRig, TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX,
                TEST_MARKET_INDEX, TEST_NEXT_NONCE, TEST_SUBMISSION_NONCE, account_id,
                acked_probe_context, assert_acked_child_cancel_deferred, assert_nonce_reusable,
                binary_option_test_client, cache_accepted_order, cache_pending_cancel_order,
                child_modify_command, child_recovery_routes, child_recovery_zero_fill_row,
                child_report_replay, client_id, create_execution_client,
                create_execution_client_with_config, dispatcher_rig, dispatcher_test_order,
                dispatcher_test_trade, drain_events, enqueue_cancel, enqueue_cancel_pending,
                enqueue_create, enqueue_modify, enqueue_other, failed_modify_tx,
                handle_send_tx_ack, handle_send_tx_ack_for_connection, reconciliation_fill_report,
                reconciliation_raw_order, recv_order_event, register_identity_for,
                register_test_instrument, serve_child_order, serve_child_reports,
                spawn_counting_next_nonce_server, spawn_create_probe_server,
                spawn_local_exec_mock_server, strategy_id, test_config, test_credential,
                test_limit_order, test_limit_order_with, test_order_factory, trader_id,
            },
            orders::bind_modify_target,
            recovery::recover_child_order,
            reports::{
                FillSweep, OrderReportSweep, filter_fill_reports, finish_fill_reports,
                finish_order_reports, order_shape_pending, prepare_collected_order_report,
            },
            stream::{dispatch_lighter_order, dispatch_lighter_trade},
            transactions::{DEFAULT_TX_EXPIRY_MS, refresh_nonce_baseline},
        },
        ACKED_ORDER_LOOKUP_DELAY, AckedOrderProbe, AckedOrderProbeContext,
        apply_create_supersession, confirm_modify_order, handle_account_tx,
        handle_send_tx_batch_result, handle_send_tx_rejection_for_connection, probe_acked_create,
        probe_acked_create_tx, promote_cancel_submission, recover_acked_action_report,
        reject_cancel_order, reject_modify_order, resolve_acked_action, run_acked_action_probe,
        run_order_probe, spawn_order_probe, validate_acked_create_tx,
    };
    use crate::{
        common::{
            consts::LIGHTER_ERROR_CODE_INVALID_NONCE,
            enums::{
                LighterEnvironment, LighterMarketStatus, LighterOrderKind, LighterOrderStatus,
                LighterTriggerStatus, LighterTxStatus, LighterTxType,
            },
        },
        http::{
            client::{LighterHttpClient, LighterRawHttpClient},
            models::{LighterOrder, LighterOrders, LighterTx},
        },
        signing::{nonce::NonceAllocation, tx::TX_HASH_BYTES},
        websocket::{
            dispatch::{
                LIGHTER_INSTRUMENT_CACHE, OrderReportLookup, OrderShapeSnapshot,
                PendingOrderAction, PendingSendTx, PendingSendTxKind, TradeDedupSource,
                VenueOrderBinding, WsDispatchState, parse_http_order_to_report,
            },
            messages::{LighterWsTx, SendTxRejectionSource},
            parse::{parse_lighter_trade_id, parse_ws_order_status_report},
        },
    };

    #[expect(
        clippy::too_many_arguments,
        reason = "test wrapper preserves the established rejection call shape"
    )]
    fn handle_send_tx_rejection(
        dispatch: &WsDispatchState,
        emitter: &ExecutionEventEmitter,
        account_index: Option<i64>,
        now: UnixNanos,
        source: SendTxRejectionSource,
        code: Option<i64>,
        message: &str,
        tx_hash: Option<&str>,
    ) -> bool {
        handle_send_tx_rejection_for_connection(
            dispatch,
            emitter,
            account_index,
            0,
            now,
            source,
            code,
            message,
            tx_hash,
        )
    }

    #[rstest]
    #[case::success(200, "batch-a", 0, vec!["hash-1", "hash-2"], 2, false)]
    #[case::partial_ack(200, "batch-a", 0, vec!["hash-2"], 1, false)]
    #[case::missing_hashes(200, "batch-a", 0, vec![], 0, false)]
    #[case::wrong_hashes(200, "batch-a", 0, vec!["unknown"], 0, false)]
    #[case::wrong_id(200, "unknown", 0, vec!["hash-1", "hash-2"], 0, false)]
    #[case::stale(200, "batch-a", 1, vec!["hash-1", "hash-2"], 0, false)]
    #[case::invalid_nonce(21104, "batch-a", 0, vec![], 0, true)]
    #[case::rejected(21727, "batch-a", 0, vec![], 0, false)]
    #[tokio::test]
    async fn batch_cancel_response_correlates_members_and_preserves_nonces(
        #[case] code: i64,
        #[case] id: &str,
        #[case] epoch: u64,
        #[case] hashes: Vec<&str>,
        #[case] acked_count: usize,
        #[case] resync_expected: bool,
    ) {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);

        for i in 0..3 {
            let NonceAllocation { nonce, id } = client
                .dispatch
                .nonce_manager
                .allocate(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
                .unwrap();
            let client_order_id = ClientOrderId::from(format!("O-BATCH-{i}"));
            let command_id = UUID4::new();
            client
                .dispatch
                .register_cancel_command(client_order_id, command_id, true);
            client
                .dispatch
                .promote_pending_cancel(&client_order_id, command_id, 0, nonce, true);
            client.dispatch.enqueue_pending_sendtx(PendingSendTx {
                batch_id: Some(if i == 0 { "batch-b" } else { "batch-a" }.to_string()),
                connection_epoch: 0,
                kind: PendingSendTxKind::Cancel {
                    command_id: Some(command_id),
                    emit_cancel_rejected: true,
                    strategy_id: strategy_id(),
                    instrument_id,
                    client_order_id,
                    venue_order_id: Some(VenueOrderId::from(format!("{}", 100 + i))),
                },
                submitted_at: UnixNanos::default(),
                expected_delay_ms: 0,
                nonce,
                nonce_hold_until: Some(i64::MAX),
                nonce_allocation_id: id,
                api_key_index: TEST_API_KEY_INDEX,
                tx_hash: format!("hash-{i}"),
            });
        }

        assert!(client.dispatch.pop_pending_sendtx_if_only(0).is_none());
        let hashes: Vec<_> = hashes.into_iter().map(str::to_string).collect();
        let (acked, resync) = handle_send_tx_batch_result(
            &client.dispatch,
            &client.emitter,
            Some(TEST_ACCOUNT_INDEX_I64),
            epoch,
            UnixNanos::default(),
            id,
            code,
            "batch failure",
            &hashes,
            None,
        );
        assert_eq!(resync, resync_expected);
        assert_eq!(acked.len(), acked_count);
        let rejected = code != 200;
        assert_eq!(
            client.dispatch.pending_sendtx_len(),
            if rejected { 1 } else { 3 - acked_count }
        );

        if rejected {
            for i in [2, 1] {
                match recv_order_event(&mut rx).await {
                    OrderEventAny::CancelRejected(event) => {
                        assert_eq!(
                            event.client_order_id,
                            ClientOrderId::from(format!("O-BATCH-{i}"))
                        );
                        assert_eq!(event.strategy_id, strategy_id());
                        assert_eq!(event.instrument_id, instrument_id);
                        assert_eq!(
                            event.venue_order_id,
                            Some(VenueOrderId::from(format!("{}", 100 + i)))
                        );
                    }
                    event => panic!("expected rejection, was {event:?}"),
                }

                assert_eq!(
                    client
                        .dispatch
                        .pending_order_action(&ClientOrderId::from(format!("O-BATCH-{i}"))),
                    None
                );
            }

            assert_eq!(
                client
                    .dispatch
                    .nonce_manager
                    .last_issued(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX),
                Some(TEST_NEXT_NONCE)
            );
        } else {
            for pending in &acked {
                assert!(hashes.contains(&pending.tx_hash));
            }

            assert_eq!(
                client
                    .dispatch
                    .nonce_manager
                    .last_issued(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX),
                Some(TEST_NEXT_NONCE + 2)
            );
        }

        assert_eq!(
            client
                .dispatch
                .pending_order_action(&ClientOrderId::from("O-BATCH-0")),
            Some(PendingOrderAction::Cancel)
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(20), rx.recv())
                .await
                .is_err()
        );
        let remaining = client.dispatch.drain_pending_sendtx(0);
        assert_eq!(remaining.len(), if rejected { 1 } else { 3 - acked_count });
        assert_eq!(client.dispatch.pending_sendtx_len(), 0);
    }

    #[rstest]
    #[case(LighterTriggerStatus::Ready)]
    #[case(LighterTriggerStatus::Na)]
    fn dispatch_lighter_order_defers_trigger_until_modify_resolves(
        #[case] trigger_status: LighterTriggerStatus,
    ) {
        let mut rig = dispatcher_rig("26");
        register_identity_for(&rig, OrderType::StopLimit);
        let mut order = dispatcher_test_order(&rig, LighterOrderStatus::Pending);
        order.order_type = LighterOrderKind::StopLossLimit;
        order.trigger_price = Decimal::from_str("2300.00").unwrap();

        dispatch_lighter_order(
            &order,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(1),
        );
        assert_eq!(drain_events(&mut rig.rx).len(), 1);

        let command = ModifyOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            rig.instrument_id,
            rig.cloid,
            Some(VenueOrderId::new("281476929510110")),
            Some(Quantity::from("0.0075")),
            Some(Price::from("2400.00")),
            Some(Price::from("2390.00")),
            UUID4::new(),
            UnixNanos::from(2),
            None,
            None,
            None,
        );

        rig.dispatch.set_pending_modify_action(&command);
        rig.dispatch.set_pending_modify_shape(
            &command,
            OrderShapeSnapshot {
                quantity: command.quantity.unwrap(),
                price: command.price,
                trigger_price: command.trigger_price,
            },
            None,
        );

        order.status = LighterOrderStatus::Open;
        order.trigger_status = trigger_status;
        dispatch_lighter_order(
            &order,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(2),
        );

        assert!(drain_events(&mut rig.rx).is_empty());
        assert_eq!(
            rig.dispatch.pending_order_action(&rig.cloid),
            Some(PendingOrderAction::Modify),
        );
        assert!(!rig.dispatch.triggered_was_emitted(&rig.cloid));

        assert!(
            rig.dispatch
                .clear_pending_modify_if_command(&rig.cloid, command.command_id)
        );
        dispatch_lighter_order(
            &order,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(3),
        );

        let events = drain_events(&mut rig.rx);
        assert_eq!(events.len(), 1, "expected deferred trigger: {events:?}");

        match &events[0] {
            ExecutionEvent::Order(OrderEventAny::Triggered(event)) => {
                assert_eq!(event.client_order_id, rig.cloid);
                assert_eq!(
                    event.venue_order_id,
                    Some(VenueOrderId::new("281476929510110")),
                );
                assert_eq!(event.account_id, Some(account_id()));
            }
            other => panic!("expected Triggered, was {other:?}"),
        }

        assert!(rig.dispatch.triggered_was_emitted(&rig.cloid));
    }

    #[rstest]
    #[case::order_first(false)]
    #[case::trade_first(true)]
    fn quantity_amend_immediate_fill_orders_update_before_fill(
        #[case] trade_first: bool,
        #[values(false, true)] reduced: bool,
    ) {
        let mut rig = dispatcher_rig("AMEND-FILL");
        let mut cached = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(trader_id())
            .strategy_id(strategy_id())
            .instrument_id(rig.instrument_id)
            .client_order_id(rig.cloid)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.0050"))
            .price(Price::from("2352.74"))
            .build();
        rig.dispatch.register_create_identity(&cached).unwrap();
        rig.dispatch
            .mark_order_submission(&rig.cloid, TEST_SUBMISSION_NONCE);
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

        for event in drain_events(&mut rig.rx) {
            let ExecutionEvent::Order(event) = event else {
                panic!("expected order event");
            };

            cached.apply(event).unwrap();
        }

        let command = ModifyOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            rig.instrument_id,
            rig.cloid,
            cached.venue_order_id(),
            Some(Quantity::from("0.0100")),
            Some(Price::from("2400.00")),
            None,
            UUID4::new(),
            UnixNanos::from(2),
            None,
            None,
            None,
        );

        rig.dispatch.set_pending_modify_action(&command);
        rig.dispatch.set_pending_modify_shape(
            &command,
            OrderShapeSnapshot {
                quantity: Quantity::from("0.0100"),
                price: Some(Price::from("2400.00")),
                trigger_price: None,
            },
            None,
        );

        rig.dispatch
            .set_pending_modify_nonce(&rig.cloid, command.command_id, 0, 19);

        let pending = PendingSendTx {
            batch_id: None,
            connection_epoch: 0,
            kind: PendingSendTxKind::Modify {
                command_id: UUID4::default(),
                strategy_id: strategy_id(),
                instrument_id: rig.instrument_id,
                client_order_id: rig.cloid,
                venue_order_id: cached.venue_order_id(),
            },
            submitted_at: UnixNanos::from(2),
            expected_delay_ms: 0,
            nonce: 19,
            nonce_hold_until: Some(i64::MAX),
            nonce_allocation_id: 0,
            api_key_index: TEST_API_KEY_INDEX,
            tx_hash: "confirmed-amend".to_string(),
        };

        let mut trade = dispatcher_test_trade(&rig, true);
        trade.bid_id = frame.order_index;
        trade.bid_id_str = Some(frame.order_id.clone());
        let expected_qty = Quantity::from(if reduced { "0.0040" } else { "0.0100" });
        trade.size = expected_qty.as_decimal();
        trade.usd_amount = trade.size * trade.price;

        if trade_first {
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
            assert!(
                drain_events(&mut rig.rx).is_empty(),
                "unconfirmed amend fill must wait"
            );
            assert_eq!(
                rig.dispatch
                    .trade_source(parse_lighter_trade_id(&trade).unwrap()),
                None,
            );
        }

        frame.status = LighterOrderStatus::Filled;
        frame.initial_base_amount = Decimal::from_str("0.0100").unwrap();
        frame.remaining_base_amount = Decimal::ZERO;
        frame.filled_base_amount = trade.size;
        frame.price = Decimal::from_str("2400.00").unwrap();
        dispatch_lighter_order(
            &frame,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(4),
        );

        if !trade_first {
            dispatch_lighter_trade(
                &trade,
                &rig.dispatch,
                &rig.emitter,
                &rig.registry,
                account_id(),
                trader_id(),
                Some(TEST_ACCOUNT_INDEX_I64),
                UnixNanos::from(5),
            );
        }

        assert!(
            drain_events(&mut rig.rx).is_empty(),
            "order echo must wait for transaction confirmation"
        );
        let (client, _, _) = create_execution_client();
        let mut context = acked_probe_context(&client);
        context.dispatch = rig.dispatch.clone();
        context.registry = rig.registry.clone();
        context.emitter = rig.emitter.clone();
        confirm_modify_order(&pending, &context, &frame).unwrap();
        let events = drain_events(&mut rig.rx);
        assert_eq!(events.len(), 2, "expected update then fill, was {events:?}");

        let ExecutionEvent::Order(OrderEventAny::Updated(update)) = &events[0] else {
            panic!("expected update before fill, was {:?}", events[0]);
        };

        assert_eq!(update.client_order_id, rig.cloid);
        assert_eq!(update.quantity, expected_qty);
        assert_eq!(update.price, Some(Price::from("2400.00")));
        assert_eq!(update.trigger_price, None);

        let ExecutionEvent::Order(OrderEventAny::Filled(fill)) = &events[1] else {
            panic!("expected real fill, was {:?}", events[1]);
        };

        assert_eq!(fill.trade_id, parse_lighter_trade_id(&trade).unwrap());
        assert_eq!(fill.last_qty, expected_qty);
        assert_eq!(fill.last_px, Price::from("2352.73"));

        for event in events {
            let ExecutionEvent::Order(event) = event else {
                panic!("expected order event");
            };

            cached.apply(event).unwrap();
        }

        assert_eq!(cached.quantity(), expected_qty);
        assert_eq!(cached.filled_qty(), expected_qty);
        assert_eq!(cached.price(), Some(Price::from("2400.00")));
        assert_eq!(cached.status(), OrderStatus::Filled);
        dispatch_lighter_order(
            &frame,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(6),
        );
        dispatch_lighter_trade(
            &trade,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            trader_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(7),
        );
        assert!(
            drain_events(&mut rig.rx)
                .iter()
                .all(|event| matches!(event, ExecutionEvent::Report(_))),
            "terminal replay must not emit duplicate order events"
        );
    }

    #[rstest]
    #[case::confirmed(true, false, false)]
    #[case::confirmed_stale_http(true, true, false)]
    #[case::rejected(false, false, false)]
    #[case::confirmed_stream(true, false, true)]
    #[case::rejected_stream(false, false, true)]
    fn cancel_overlap_preserves_amendment_and_real_fill(
        #[case] confirmed: bool,
        #[case] stale_http: bool,
        #[case] via_stream: bool,
    ) {
        let mut rig = dispatcher_rig("AMEND-CANCEL-FILL");
        let mut cached = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(trader_id())
            .strategy_id(strategy_id())
            .instrument_id(rig.instrument_id)
            .client_order_id(rig.cloid)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.0050"))
            .price(Price::from("2352.74"))
            .build();
        rig.dispatch.register_create_identity(&cached).unwrap();
        rig.dispatch
            .mark_order_submission(&rig.cloid, TEST_SUBMISSION_NONCE);
        let mut raw = dispatcher_test_order(&rig, LighterOrderStatus::Open);
        dispatch_lighter_order(
            &raw,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(1),
        );

        for event in drain_events(&mut rig.rx) {
            let ExecutionEvent::Order(event) = event else {
                panic!("expected acceptance");
            };

            cached.apply(event).unwrap();
        }

        let command = ModifyOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            rig.instrument_id,
            rig.cloid,
            cached.venue_order_id(),
            Some(Quantity::from("0.0100")),
            Some(Price::from("2400.00")),
            None,
            UUID4::new(),
            UnixNanos::from(2),
            None,
            None,
            None,
        );

        assert!(rig.dispatch.set_pending_modify_action(&command));
        rig.dispatch.set_pending_modify_shape(
            &command,
            OrderShapeSnapshot {
                quantity: command.quantity.unwrap(),
                price: command.price,
                trigger_price: None,
            },
            None,
        );

        rig.dispatch
            .set_pending_modify_nonce(&rig.cloid, command.command_id, 0, 19);
        rig.dispatch
            .set_pending_order_action(rig.cloid, PendingOrderAction::Cancel);
        rig.dispatch
            .set_pending_cancel_nonce(&rig.cloid, 0, 20, true);
        assert_eq!(rig.dispatch.pending_modify_nonce(&rig.cloid), Some((0, 19)));
        assert_eq!(rig.dispatch.pending_cancel_nonce(&rig.cloid), Some((0, 20)));
        let mut trade = dispatcher_test_trade(&rig, true);
        trade.bid_id = raw.order_index;
        trade.bid_id_str = Some(raw.order_id.clone());
        trade.size = Decimal::from_str("0.0030").unwrap();
        trade.usd_amount = trade.size * trade.price;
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
        raw.status = LighterOrderStatus::Canceled;
        raw.filled_base_amount = trade.size;

        if confirmed {
            raw.initial_base_amount = Decimal::from_str("0.0100").unwrap();
            raw.price = Decimal::from_str("2400.00").unwrap();
        }

        raw.remaining_base_amount = raw.initial_base_amount - trade.size;
        dispatch_lighter_order(
            &raw,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(4),
        );
        assert!(drain_events(&mut rig.rx).is_empty());
        assert_eq!(
            rig.dispatch
                .trade_source(parse_lighter_trade_id(&trade).unwrap()),
            None,
        );

        let pending = PendingSendTx {
            batch_id: None,
            connection_epoch: 0,
            kind: PendingSendTxKind::Modify {
                command_id: command.command_id,
                strategy_id: strategy_id(),
                instrument_id: rig.instrument_id,
                client_order_id: rig.cloid,
                venue_order_id: cached.venue_order_id(),
            },
            submitted_at: UnixNanos::from(2),
            expected_delay_ms: 0,
            nonce: 19,
            nonce_hold_until: Some(i64::MAX),
            nonce_allocation_id: 0,
            api_key_index: TEST_API_KEY_INDEX,
            tx_hash: "amend-cancel".to_string(),
        };

        let (client, _, _) = create_execution_client();
        let mut context = acked_probe_context(&client);
        context.dispatch = rig.dispatch.clone();
        context.registry = rig.registry.clone();
        context.emitter = rig.emitter.clone();

        match (via_stream, confirmed) {
            (true, _) => {
                rig.dispatch.enqueue_pending_sendtx(pending.clone());
                handle_account_tx(
                    0,
                    &[LighterWsTx {
                        hash: pending.tx_hash,
                        status: if confirmed {
                            LighterTxStatus::Executed
                        } else {
                            LighterTxStatus::Failed
                        },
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
                    &context,
                );
            }
            (false, true) => {
                let mut http = raw;
                if stale_http {
                    http.status = LighterOrderStatus::Open;
                }

                confirm_modify_order(&pending, &context, &http).unwrap();
            }
            (false, false) => {
                reject_modify_order(
                    &rig.dispatch,
                    &rig.emitter,
                    &pending,
                    &CommandFailure::venue_rejected("amendment failed"),
                    UnixNanos::from(5),
                    false,
                );
            }
        }

        let events = drain_events(&mut rig.rx);
        assert_eq!(events.len(), 3);

        match &events[0] {
            ExecutionEvent::Order(OrderEventAny::Updated(update)) if confirmed => {
                assert_eq!(update.client_order_id, rig.cloid);
                assert_eq!(update.quantity, Quantity::from("0.0100"));
                assert_eq!(update.price, Some(Price::from("2400.00")));
            }
            ExecutionEvent::Order(OrderEventAny::ModifyRejected(rejected)) if !confirmed => {
                assert_eq!(rejected.client_order_id, rig.cloid);
                assert_eq!(
                    rejected.reason.as_str(),
                    if via_stream {
                        "Lighter modify transaction failed: transaction failed without an application error"
                    } else {
                        "amendment failed"
                    }
                );
            }
            other => panic!("expected amendment resolution before fill, was {other:?}"),
        }

        let ExecutionEvent::Order(OrderEventAny::Filled(fill)) = &events[1] else {
            panic!("expected held real fill");
        };

        assert_eq!(fill.client_order_id, rig.cloid);
        assert_eq!(fill.trade_id, parse_lighter_trade_id(&trade).unwrap());
        assert_eq!(fill.last_qty, Quantity::from("0.0030"));
        assert_eq!(fill.last_px, Price::from("2352.73"));

        let ExecutionEvent::Order(OrderEventAny::Canceled(cancel)) = &events[2] else {
            panic!("expected cancellation after fill");
        };

        assert_eq!(cancel.client_order_id, rig.cloid);
        assert_eq!(cancel.venue_order_id, cached.venue_order_id());

        for event in events {
            let ExecutionEvent::Order(event) = event else {
                panic!("expected order event");
            };

            cached.apply(event).unwrap();
        }

        assert_eq!(cached.status(), OrderStatus::Canceled);
        assert_eq!(
            cached.quantity(),
            Quantity::from(if confirmed { "0.0100" } else { "0.0050" })
        );
        assert_eq!(cached.filled_qty(), Quantity::from("0.0030"));
        assert_eq!(
            cached.leaves_qty(),
            Quantity::from(if confirmed { "0.0070" } else { "0.0020" })
        );
        assert_eq!(rig.dispatch.pending_modify_nonce(&rig.cloid), None);
        assert_eq!(rig.dispatch.pending_cancel_nonce(&rig.cloid), None);
        assert_eq!(
            rig.dispatch
                .trade_source(parse_lighter_trade_id(&trade).unwrap()),
            Some(TradeDedupSource::Live),
        );
    }

    #[rstest]
    fn overlapping_modify_rejection_preserves_first_submission() {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let cloid = ClientOrderId::from("OVERLAPPING-MODIFY");
        let venue = VenueOrderId::from("789");
        enqueue_modify(&client, instrument_id, cloid, venue, 23);

        let command = ModifyOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            instrument_id,
            cloid,
            Some(venue),
            Some(Quantity::from("0.3000")),
            Some(Price::from("2363.00")),
            None,
            UUID4::new(),
            UnixNanos::from(2),
            None,
            None,
            None,
        );

        assert!(!client.admit_modify_order(&command));
        let events = drain_events(&mut rx);
        assert_eq!(events.len(), 1);

        let ExecutionEvent::Order(OrderEventAny::ModifyDenied(event)) = &events[0] else {
            panic!("expected overlap rejection");
        };

        assert_eq!(event.trader_id, trader_id());
        assert_eq!(event.strategy_id, strategy_id());
        assert_eq!(event.instrument_id, instrument_id);
        assert_eq!(event.client_order_id, cloid);
        assert_eq!(event.venue_order_id, Some(venue));
        assert_eq!(event.account_id, Some(account_id()));
        assert_eq!(
            event.reason.as_str(),
            "Lighter permits one unresolved modification per order; wait for its update or rejection"
        );
        assert_eq!(event.causation_id, Some(command.command_id));
        assert_eq!(client.dispatch.pending_modify_nonce(&cloid), Some((0, 23)));
        assert_eq!(
            client.dispatch.pending_modify_shape(&cloid),
            Some(OrderShapeSnapshot {
                quantity: Quantity::from("0.2000"),
                price: Some(Price::from("2362.00")),
                trigger_price: None
            })
        );
        assert_eq!(client.dispatch.pending_sendtx_len(), 1);
    }

    #[rstest]
    fn recovery_waits_for_confirmed_update_in_cache() {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let rig = dispatcher_rig("HTTP-AMEND");
        let cloid = rig.cloid;
        let mut raw = dispatcher_test_order(&rig, LighterOrderStatus::Filled);
        let venue = VenueOrderId::new(&raw.order_id);
        let order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(trader_id())
            .strategy_id(strategy_id())
            .instrument_id(instrument_id)
            .client_order_id(cloid)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.0050"))
            .price(Price::from("2352.74"))
            .build();
        cache_accepted_order(&cache, order, venue, Some(client_id()));
        let cached = cache.borrow().order_owned(&cloid).unwrap();
        client
            .dispatch
            .restore_reconciled_order(&cached, raw.client_order_index, venue, false)
            .unwrap();
        enqueue_modify(&client, instrument_id, cloid, venue, 23);
        let pending = client.dispatch.pop_pending_sendtx_head().unwrap();
        raw.initial_base_amount = Decimal::from_str("0.2000").unwrap();
        raw.filled_base_amount = raw.initial_base_amount;
        raw.remaining_base_amount = Decimal::ZERO;
        raw.price = Decimal::from_str("2362.00").unwrap();
        let instrument = LIGHTER_INSTRUMENT_CACHE.get(&instrument_id).unwrap();
        let report =
            parse_ws_order_status_report(&raw, &instrument, account_id(), UnixNanos::from(3))
                .unwrap()
                .with_client_order_id(cloid);
        drop(instrument);

        let command = GenerateOrderStatusReports::new(
            UUID4::new(),
            UnixNanos::default(),
            false,
            Some(instrument_id),
            None,
            None,
            None,
            None,
            None,
        );

        let result = finish_order_reports(
            &client.core,
            &client.dispatch,
            OrderReportSweep {
                orders: vec![(raw.client_order_index, report, raw.order_version)],
                ..Default::default()
            },
            &command,
            None,
        );

        assert_eq!(
            result.unwrap_err().to_string(),
            "incomplete Lighter order reports: Lighter execution confirmation is pending"
        );
        assert_eq!(client.dispatch.pending_modify_nonce(&cloid), Some((0, 23)));
        assert!(client.dispatch.order_identities.contains_key(&cloid));
        let mut fill = reconciliation_fill_report(
            instrument_id,
            raw.client_order_index,
            venue,
            "HTTP-AMEND-TRADE",
        );
        fill.last_qty = Quantity::from("0.2000");

        let withheld = finish_fill_reports(
            &client.core,
            &client.dispatch,
            BTreeSet::new(),
            Ok(FillSweep {
                reports: vec![fill.clone()],
                trade_metadata: AHashMap::new(),
                covers_window: true,
                oldest_served: None,
                withheld_instruments: AHashSet::new(),
            }),
        )
        .unwrap();

        assert!(withheld.reports.is_empty());
        assert!(!withheld.covers_window);
        assert_eq!(client.dispatch.trade_source(fill.trade_id), None);
        confirm_modify_order(&pending, &acked_probe_context(&client), &raw).unwrap();
        let events = drain_events(&mut rx);
        assert_eq!(events.len(), 2);
        let mut events = events.into_iter();

        let ExecutionEvent::Order(update @ OrderEventAny::Updated(_)) = events.next().unwrap()
        else {
            panic!("expected confirmed update before real fill");
        };

        let ExecutionEvent::Order(delivered_fill @ OrderEventAny::Filled(_)) =
            events.next().unwrap()
        else {
            panic!("expected buffered real fill");
        };

        let OrderEventAny::Filled(actual) = &delivered_fill else {
            unreachable!()
        };

        assert_eq!(actual.trade_id, fill.trade_id);
        assert_eq!(actual.client_order_id, cloid);
        assert_eq!(actual.venue_order_id, fill.venue_order_id);
        assert_eq!(actual.last_qty, fill.last_qty);
        assert_eq!(actual.last_px, fill.last_px);
        assert_eq!(actual.commission, Some(fill.commission));
        assert_eq!(actual.liquidity_side, fill.liquidity_side);
        assert_eq!(actual.ts_event, fill.ts_event);
        assert!(actual.reconciliation);

        let still_withheld = finish_fill_reports(
            &client.core,
            &client.dispatch,
            BTreeSet::new(),
            Ok(FillSweep {
                reports: vec![fill.clone()],
                trade_metadata: AHashMap::new(),
                covers_window: true,
                oldest_served: None,
                withheld_instruments: AHashSet::new(),
            }),
        )
        .unwrap();

        assert!(still_withheld.reports.is_empty());
        assert!(!still_withheld.covers_window);
        assert_eq!(
            client.dispatch.trade_source(fill.trade_id),
            Some(TradeDedupSource::Live)
        );
        cache.borrow_mut().update_order(&update).unwrap();
        assert!(order_shape_pending(&client.core, &client.dispatch, &cloid));
        cache.borrow_mut().update_order(&delivered_fill).unwrap();

        let delivered = finish_fill_reports(
            &client.core,
            &client.dispatch,
            BTreeSet::new(),
            Ok(FillSweep {
                reports: vec![fill.clone()],
                trade_metadata: AHashMap::new(),
                covers_window: true,
                oldest_served: None,
                withheld_instruments: AHashSet::new(),
            }),
        )
        .unwrap();

        assert!(delivered.reports.is_empty());
        assert!(delivered.covers_window);
        assert_eq!(
            client.dispatch.mark_trade_reconciled(fill.trade_id),
            Some(TradeDedupSource::Live)
        );
    }

    #[rstest]
    #[case::matching_hash(false, 'A', [true, true])]
    #[case::already_confirmed(true, 'b', [false, true])]
    #[case::different_transaction(false, 'b', [false, false])]
    fn grouped_create_supersession_uses_the_transaction_identity(
        #[case] one_leg_confirmed: bool,
        #[case] executed_hash_digit: char,
        #[case] expected_pending: [bool; 2],
    ) {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let nonce = TEST_SUBMISSION_NONCE;

        let orders = ["O-GROUP-FIRST", "O-GROUP-SECOND"].map(|id| {
            let order = test_limit_order(&mut factory, instrument_id, id);
            let index = client.dispatch.register_create_identity(&order).unwrap();
            (order, index)
        });

        client.dispatch.enqueue_pending_sendtx(PendingSendTx {
            batch_id: None,
            connection_epoch: 0,
            kind: PendingSendTxKind::CreateGroup {
                command_id: None,
                orders: orders.to_vec(),
            },
            submitted_at: UnixNanos::default(),
            expected_delay_ms: 0,
            nonce,
            nonce_hold_until: Some(i64::MAX),
            nonce_allocation_id: 0,
            api_key_index: TEST_API_KEY_INDEX,
            tx_hash: "a".repeat(TX_HASH_BYTES * 2),
        });

        let drained = client.dispatch.drain_pending_sendtx(0);
        client.dispatch.retain_unanswered_creates(drained);

        if one_leg_confirmed {
            let (order, index) = &orders[0];
            assert!(client.dispatch.observe_create_submission(
                &order.client_order_id(),
                *index,
                nonce,
                VenueOrderId::new("281476929510557"),
            ));
        }

        let context = acked_probe_context(&client);

        let proof = LighterWsTx {
            hash: format!(
                "0X{}",
                executed_hash_digit.to_string().repeat(TX_HASH_BYTES * 2)
            ),
            status: LighterTxStatus::Executed,
            event_info: String::new(),
            tx_type: Some(LighterTxType::CancelAllOrders as u8),
            account_index: Some(TEST_ACCOUNT_INDEX_I64),
            api_key_index: Some(TEST_API_KEY_INDEX),
            nonce: Some(nonce),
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
        };

        apply_create_supersession(&proof, &context);
        apply_create_supersession(&proof, &context);

        let rejected: Vec<_> = drain_events(&mut rx)
            .into_iter()
            .map(|event| match event {
                ExecutionEvent::Order(OrderEventAny::Rejected(event)) => event.client_order_id,
                other => panic!("unexpected execution event: {other:?}"),
            })
            .collect();

        let expected_rejected = if expected_pending == [false, false] {
            vec![orders[0].0.client_order_id(), orders[1].0.client_order_id()]
        } else {
            Vec::new()
        };

        assert_eq!(rejected, expected_rejected);
        assert_eq!(
            orders.map(|(order, index)| {
                client
                    .dispatch
                    .create_submission_is_pending(&order.client_order_id(), index, nonce)
            }),
            expected_pending,
        );
    }

    #[rstest]
    #[case::cancel(LighterTxType::CancelOrder)]
    #[case::modify(LighterTxType::ModifyOrder)]
    #[tokio::test]
    async fn acknowledged_action_receipt_settles_unanswered_create(#[case] tx_type: LighterTxType) {
        let (client, cache, mut rx) = create_execution_client();
        let instrument = register_test_instrument(&client, &cache);
        let original = test_limit_order(&mut test_order_factory(), instrument, "O-UNANSWERED");
        let cloid = original.client_order_id();
        let nonce = TEST_SUBMISSION_NONCE;
        let index = enqueue_create(&client, &original, nonce);
        client
            .dispatch
            .retain_unanswered_creates(client.dispatch.drain_pending_sendtx(0));

        let action_id = ClientOrderId::from("O-ACTION");
        let venue_id = VenueOrderId::from("789");

        if tx_type == LighterTxType::CancelOrder {
            enqueue_cancel_pending(
                &client,
                instrument,
                action_id,
                venue_id,
                nonce,
                UUID4::new(),
            );
        } else {
            enqueue_modify(&client, instrument, action_id, venue_id, nonce);
        }

        let mut action = client.dispatch.pop_pending_sendtx_head().unwrap();
        action.tx_hash = "b".repeat(TX_HASH_BYTES * 2);
        client.dispatch.clear_pending_order_action(&action_id);

        let tx = LighterTx {
            tx_type: tx_type as u8,
            status: LighterTxStatus::Pending,
            event_info: r#"{"ae":""}"#.to_owned(),
            ..failed_modify_tx(&action)
        };

        let mut context = acked_probe_context(&client);

        assert!(
            !resolve_acked_action(&action, &context, tx.clone())
                .await
                .unwrap()
        );
        assert!(drain_events(&mut rx).is_empty());
        assert!(
            client
                .dispatch
                .create_submission_is_pending(&cloid, index, nonce)
        );

        let (http_client, server) = spawn_create_probe_server(&LighterTx {
            status: LighterTxStatus::Executed,
            ..tx
        })
        .await;

        context.http_client = http_client;
        run_acked_action_probe(&action, &context).await;
        server.abort();

        let events = drain_events(&mut rx);
        assert!(
            matches!(events.as_slice(), [ExecutionEvent::Order(OrderEventAny::Rejected(event))] if event.client_order_id == cloid),
            "expected only a rejection of {cloid}, received {events:?}"
        );
        assert!(
            !client
                .dispatch
                .create_submission_is_pending(&cloid, index, nonce)
        );
    }

    #[rstest]
    #[case::hash("hash")]
    #[case::type_mismatch("type")]
    #[case::account("account")]
    #[case::key("key")]
    #[case::nonce("nonce")]
    #[tokio::test]
    async fn acknowledged_modify_requires_exact_transaction_identity(#[case] mismatch: &str) {
        let (client, cache, mut rx) = create_execution_client();
        let instrument = register_test_instrument(&client, &cache);
        let id = ClientOrderId::from("MODIFY-IDENTITY");
        enqueue_modify(&client, instrument, id, VenueOrderId::from("789"), 23);
        let pending = client.dispatch.pop_pending_sendtx_head().unwrap();
        let mut tx = failed_modify_tx(&pending);
        match mismatch {
            "hash" => tx.hash = "different".to_string(),
            "type" => tx.tx_type = LighterTxType::CancelOrder as u8,
            "account" => tx.account_index += 1,
            "key" => tx.api_key_index += 1,
            "nonce" => tx.nonce += 1,
            _ => unreachable!(),
        }

        let result = resolve_acked_action(&pending, &acked_probe_context(&client), tx).await;
        assert_eq!(
            result.unwrap_err().to_string(),
            "Lighter transaction lookup did not match acknowledged action identity"
        );
        assert_eq!(client.dispatch.pending_modify_nonce(&id), Some((0, 23)));
        assert_eq!(
            client.dispatch.pending_order_action(&id),
            Some(PendingOrderAction::Modify)
        );
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    #[case::failed_status(LighterTxStatus::Failed, "", true)]
    #[case::malformed_failed_status(LighterTxStatus::Failed, "invalid json", true)]
    #[case::application_error(LighterTxStatus::Executed, "application", true)]
    #[case::pending(LighterTxStatus::Pending, "", false)]
    #[case::pending_final(LighterTxStatus::PendingFinal, "", false)]
    #[tokio::test]
    async fn acknowledged_modify_outcomes_consume_only_matching_action(
        #[case] status: LighterTxStatus,
        #[case] event_info: &str,
        #[case] failed: bool,
    ) {
        let (client, cache, mut rx) = create_execution_client();
        let instrument = register_test_instrument(&client, &cache);
        let id = ClientOrderId::from("MODIFY-OUTCOME");
        let venue = VenueOrderId::from("789");
        let nonce = client
            .dispatch
            .nonce_manager
            .next_nonce(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
            .unwrap();
        enqueue_modify(&client, instrument, id, venue, nonce);
        let pending = client.dispatch.pop_pending_sendtx_head().unwrap();
        let context = acked_probe_context(&client);
        let mut tx = failed_modify_tx(&pending);
        tx.status = status;

        tx.event_info = if event_info == "application" {
            serde_json::json!({"ae":"invalid order price"}).to_string()
        } else {
            event_info.to_string()
        };

        let resolved = resolve_acked_action(&pending, &context, tx.clone())
            .await
            .unwrap();
        assert_eq!(resolved, failed);

        if failed {
            let OrderEventAny::ModifyRejected(event) = recv_order_event(&mut rx).await else {
                panic!("expected ModifyRejected")
            };

            assert_eq!(event.client_order_id, id);
            assert_eq!(event.venue_order_id, Some(venue));
            assert_eq!(event.instrument_id, instrument);
            assert_eq!(event.strategy_id, strategy_id());
            assert_eq!(
                event.reason.as_str(),
                if event_info == "application" {
                    "Lighter modify transaction failed: invalid order price"
                } else {
                    "Lighter modify transaction failed: transaction failed without an application error"
                }
            );
            assert_eq!(client.dispatch.pending_modify_nonce(&id), None);
            assert_eq!(client.dispatch.pending_order_action(&id), None);
            assert!(resolve_acked_action(&pending, &context, tx).await.unwrap());
        } else {
            assert_eq!(client.dispatch.pending_modify_nonce(&id), Some((0, nonce)));
        }

        assert!(rx.try_recv().is_err());
        assert_eq!(
            client
                .dispatch
                .nonce_manager
                .next_nonce(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
                .unwrap(),
            nonce + 1
        );
    }

    #[rstest]
    #[case::empty_error("")]
    #[case::malformed_error("invalid json")]
    #[tokio::test]
    async fn acknowledged_cancel_failure_consumes_action_once(
        #[case] event_info: &str,
        #[values(false, true)] emit_rejected: bool,
    ) {
        let (client, cache, mut rx) = create_execution_client();
        let instrument = register_test_instrument(&client, &cache);
        let id = ClientOrderId::from("CANCEL-FAILED");
        let venue = VenueOrderId::from("789");
        let nonce = client
            .dispatch
            .nonce_manager
            .next_nonce(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
            .unwrap();
        enqueue_cancel(&client, instrument, id, venue, nonce);
        let mut pending = client.dispatch.pop_pending_sendtx_head().unwrap();

        if let PendingSendTxKind::Cancel {
            emit_cancel_rejected,
            ..
        } = &mut pending.kind
        {
            *emit_cancel_rejected = emit_rejected;
        }

        let PendingSendTxKind::Cancel {
            command_id: Some(command_id),
            ..
        } = pending.kind
        else {
            unreachable!()
        };

        client.dispatch.clear_pending_order_action(&id);
        client
            .dispatch
            .register_cancel_command(id, command_id, emit_rejected);
        client
            .dispatch
            .promote_pending_cancel(&id, command_id, 0, nonce, emit_rejected);
        let mut tx = failed_modify_tx(&pending);
        tx.tx_type = LighterTxType::CancelOrder as u8;
        tx.event_info = event_info.to_string();
        let context = acked_probe_context(&client);
        let resolved = resolve_acked_action(&pending, &context, tx.clone())
            .await
            .unwrap();

        {
            let OrderEventAny::CancelRejected(event) = recv_order_event(&mut rx).await else {
                panic!("expected CancelRejected")
            };

            let PendingSendTxKind::Cancel { command_id, .. } = pending.kind else {
                unreachable!()
            };

            assert_eq!(event.causation_id, command_id);
            assert_eq!(event.client_order_id, id);
            assert_eq!(event.venue_order_id, Some(venue));
            assert_eq!(event.instrument_id, instrument);
            assert_eq!(event.strategy_id, strategy_id());
            assert_eq!(
                event.reason.as_str(),
                "Lighter cancel transaction failed: transaction failed without an application error"
            );
        }

        let duplicate_resolved = resolve_acked_action(&pending, &context, tx).await.unwrap();
        assert!(resolved);
        assert!(duplicate_resolved);
        assert_eq!(client.dispatch.pending_cancel_nonce(&id), None);
        assert_eq!(client.dispatch.pending_order_action(&id), None);
        assert!(rx.try_recv().is_err());
        assert_eq!(
            client
                .dispatch
                .nonce_manager
                .next_nonce(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX,)
                .unwrap(),
            nonce + 1
        );
    }

    #[rstest]
    #[case::unknown_hash("unmatched", 0, LighterTxStatus::Failed, "")]
    #[case::old_connection("hash17", 1, LighterTxStatus::Failed, "")]
    #[case::pending("hash17", 0, LighterTxStatus::Pending, "")]
    #[case::pending_final("hash17", 0, LighterTxStatus::PendingFinal, "")]
    #[case::malformed_success("hash17", 0, LighterTxStatus::Executed, "invalid json")]
    fn account_tx_preserves_unconfirmed_modification(
        #[case] hash: &str,
        #[case] connection_epoch: u64,
        #[case] status: LighterTxStatus,
        #[case] event_info: &str,
    ) {
        let (client, cache, mut rx) = create_execution_client();
        let instrument = register_test_instrument(&client, &cache);
        let id = ClientOrderId::from("STREAM-UNCONFIRMED");
        enqueue_modify(&client, instrument, id, VenueOrderId::from("789"), 23);
        handle_account_tx(
            connection_epoch,
            &[LighterWsTx {
                hash: hash.to_owned(),
                status,
                event_info: event_info.to_owned(),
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

        assert_eq!(client.dispatch.pending_modify_nonce(&id), Some((0, 23)));
        assert!(client.dispatch.pending_modify_executed(&id).is_none());
        assert_eq!(client.dispatch.pending_sendtx_len(), 1);
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    #[case::executed(LighterTxStatus::Executed)]
    #[case::failed(LighterTxStatus::Failed)]
    fn account_tx_preserves_ack_attribution(#[case] status: LighterTxStatus) {
        let (client, cache, mut rx) = create_execution_client();
        let instrument = register_test_instrument(&client, &cache);
        let id_a = ClientOrderId::from("STREAM-ACK-A");
        let id_b = ClientOrderId::from("STREAM-ACK-B");
        let allocation_a = client
            .dispatch
            .nonce_manager
            .allocate(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
            .unwrap();
        let nonce_a = allocation_a.nonce;
        enqueue_modify(
            &client,
            instrument,
            id_a,
            VenueOrderId::from("789"),
            allocation_a,
        );
        let allocation_b = client
            .dispatch
            .nonce_manager
            .allocate(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
            .unwrap();
        let nonce_b = allocation_b.nonce;
        let command_b = enqueue_modify(
            &client,
            instrument,
            id_b,
            VenueOrderId::from("790"),
            allocation_b,
        );
        handle_account_tx(
            0,
            &[LighterWsTx {
                hash: format!("hash{nonce_a:02x}"),
                status,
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

        let stream_events = drain_events(&mut rx);
        assert_eq!(
            stream_events.len(),
            usize::from(status == LighterTxStatus::Failed)
        );
        assert!(
            handle_send_tx_ack_for_connection(
                &client.dispatch,
                Some(TEST_ACCOUNT_INDEX_I64),
                0,
                200,
                None,
            )
            .is_none()
        );
        handle_send_tx_rejection(
            &client.dispatch,
            &client.emitter,
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(5),
            SendTxRejectionSource::Ack,
            Some(21702),
            "B rejected",
            Some(&format!("hash{nonce_b:02x}")),
        );

        let ExecutionEvent::Order(OrderEventAny::ModifyRejected(rejected)) = rx.try_recv().unwrap()
        else {
            panic!("expected rejection of the second command");
        };

        assert_eq!(rejected.client_order_id, id_b);
        assert_eq!(rejected.trader_id, trader_id());
        assert_eq!(rejected.strategy_id, strategy_id());
        assert_eq!(rejected.instrument_id, instrument);
        assert_eq!(rejected.account_id, Some(account_id()));
        assert_eq!(rejected.venue_order_id, Some(VenueOrderId::from("790")));
        assert_eq!(rejected.causation_id, Some(command_b));
        assert_eq!(rejected.reason.as_str(), "LIGHTER_21702: B rejected");
        assert_eq!(client.dispatch.pending_modify_nonce(&id_b), None);
        assert_eq!(client.dispatch.pending_sendtx_len(), 1);
        assert_eq!(
            client
                .dispatch
                .nonce_manager
                .next_nonce(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
                .unwrap(),
            nonce_b
        );
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn account_tx_rejection_cannot_publish_after_modification_resolves() {
        let (client, cache, mut rx) = create_execution_client();
        let instrument = register_test_instrument(&client, &cache);
        let id = ClientOrderId::from("STREAM-STALE-REJECTION");
        let venue = VenueOrderId::from("789");
        enqueue_modify(&client, instrument, id, venue, 23);
        let pending = client.dispatch.pop_pending_sendtx_head().unwrap();
        assert!(client.dispatch.clear_pending_modify_if_nonce(&id, 0, 23));
        enqueue_modify(&client, instrument, id, venue, 24);
        reject_modify_order(
            &client.dispatch,
            &client.emitter,
            &pending,
            &CommandFailure::venue_rejected("stale execution failure"),
            UnixNanos::from(5),
            true,
        );
        client.dispatch.set_pending_modify_executed(&id, &pending);
        assert_eq!(client.dispatch.pending_modify_nonce(&id), Some((0, 24)));
        assert!(client.dispatch.pending_modify_executed(&id).is_none());
        assert_eq!(client.dispatch.pending_sendtx_len(), 1);
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    #[case::newer_nonce(false)]
    #[case::reconnected(true)]
    #[tokio::test]
    async fn acknowledged_modify_does_not_consume_newer_submission(#[case] reconnected: bool) {
        let (client, cache, mut rx) = create_execution_client();
        let instrument = register_test_instrument(&client, &cache);
        let id = ClientOrderId::from("MODIFY-NEWER");
        let venue = VenueOrderId::from("789");
        enqueue_modify(&client, instrument, id, venue, 23);
        let pending = client.dispatch.pop_pending_sendtx_head().unwrap();
        let context = acked_probe_context(&client);
        client.dispatch.clear_pending_modify_if_nonce(&id, 0, 23);

        if reconnected {
            context.connection_epoch.store(1, Ordering::Release);
            enqueue_modify(&client, instrument, id, venue, 24);
        } else {
            enqueue_modify(&client, instrument, id, venue, 24);
        }

        assert!(
            resolve_acked_action(&pending, &context, failed_modify_tx(&pending))
                .await
                .unwrap()
        );
        assert_eq!(client.dispatch.pending_modify_nonce(&id), Some((0, 24)));
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn queued_modify_cannot_bind_a_newer_command() {
        let (client, cache, _rx) = create_execution_client();
        let instrument = register_test_instrument(&client, &cache);
        let id = ClientOrderId::from("MODIFY-QUEUED");

        let mut cmd = ModifyOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            instrument,
            id,
            Some(VenueOrderId::from("789")),
            Some(Quantity::from("0.2000")),
            Some(Price::from("2362.00")),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );

        let old_command = cmd.command_id;
        let old_cmd = cmd.clone();
        client.dispatch.set_pending_modify_action(&cmd);
        assert!(
            client
                .dispatch
                .clear_pending_modify_if_command(&id, old_command)
        );
        cmd.command_id = UUID4::new();
        cmd.price = Some(Price::from("2363.00"));
        client.dispatch.set_pending_modify_action(&cmd);
        client.dispatch.set_pending_modify_shape(
            &cmd,
            OrderShapeSnapshot {
                quantity: cmd.quantity.unwrap(),
                price: cmd.price,
                trigger_price: cmd.trigger_price,
            },
            None,
        );

        client.dispatch.set_pending_modify_shape(
            &old_cmd,
            OrderShapeSnapshot {
                quantity: old_cmd.quantity.unwrap(),
                price: old_cmd.price,
                trigger_price: old_cmd.trigger_price,
            },
            None,
        );

        client
            .dispatch
            .set_pending_modify_nonce(&id, old_command, 0, 23);
        assert_eq!(client.dispatch.pending_modify_nonce(&id), None);
        assert!(
            !client
                .dispatch
                .clear_pending_modify_if_command(&id, old_command)
        );
        assert_eq!(
            client.dispatch.pending_order_action(&id),
            Some(PendingOrderAction::Modify)
        );
        client
            .dispatch
            .set_pending_modify_nonce(&id, cmd.command_id, 0, 24);
        client.dispatch.clear_pending_modify_if_update(
            &id,
            Quantity::from("0.2000"),
            Some(Price::from("2362.00")),
            None,
        );
        assert_eq!(client.dispatch.pending_modify_nonce(&id), Some((0, 24)));
        client.dispatch.clear_pending_modify_if_update(
            &id,
            Quantity::from("0.2000"),
            Some(Price::from("2363.00")),
            None,
        );
        assert_eq!(client.dispatch.pending_order_action(&id), None);
    }

    #[rstest]
    #[case::pending(false, Some(i64::MAX))]
    #[case::nonce_released(true, None)]
    #[tokio::test]
    async fn handle_send_tx_ack_removes_hash_matched_entry(
        #[case] nonce_released: bool,
        #[case] nonce_hold_until: Option<i64>,
    ) {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let order_a = test_limit_order(&mut factory, instrument_id, "ACK-A");
        let order_b = test_limit_order(&mut factory, instrument_id, "ACK-B");
        enqueue_create(&client, &order_a, 10);
        enqueue_create(&client, &order_b, 11);

        if nonce_released {
            client
                .dispatch
                .release_pending_nonce(TEST_API_KEY_INDEX, 11, "hash0b");
        }

        // Out-of-order ack: B's hash must remove B even though A is at head.
        let acked = handle_send_tx_ack(
            &client.dispatch,
            Some(TEST_ACCOUNT_INDEX_I64),
            200,
            Some("hash0b"),
        );

        let acked = acked.expect("create ack");
        assert!(matches!(acked.kind, PendingSendTxKind::Create { .. }));
        let probe = AckedOrderProbe::from_pending(&acked).expect("create receipt probe");
        assert_eq!(probe.nonce, 11);
        assert_eq!(probe.connection_epoch, Some(0));
        assert_eq!(probe.tx_hash, "hash0b");
        assert_eq!(acked.nonce_hold_until, nonce_hold_until);
        assert_eq!(client.dispatch.pending_sendtx_len(), 1, "only B pops");
        let head = client.dispatch.pop_pending_sendtx_head().unwrap();
        match head.kind {
            PendingSendTxKind::Create { order, .. } => {
                assert_eq!(order.client_order_id(), order_a.client_order_id());
            }
            _ => panic!("expected Create kind"),
        }

        assert!(
            tokio::time::timeout(Duration::from_millis(50), rx.recv())
                .await
                .is_err(),
            "ack must not emit an event",
        );
    }

    #[rstest]
    #[case::executed(LighterTxStatus::Executed, false)]
    #[case::pending_final(LighterTxStatus::PendingFinal, true)]
    #[tokio::test]
    async fn acknowledged_create_probe_retains_unqueryable_order(
        #[case] status: LighterTxStatus,
        #[case] pending: bool,
    ) {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let order = test_limit_order(&mut factory, instrument_id, "PROBE-UNQUERYABLE");
        let index = enqueue_create(&client, &order, TEST_SUBMISSION_NONCE);
        let submission = client.dispatch.pop_pending_sendtx_head().unwrap();

        let tx = LighterTx {
            code: 200,
            message: None,
            hash: submission.tx_hash.clone(),
            tx_type: LighterTxType::CreateOrder as u8,
            info: serde_json::json!({"ClientOrderIndex": index}).to_string(),
            event_info: serde_json::json!({"ae": ""}).to_string(),
            status,
            account_index: TEST_ACCOUNT_INDEX_I64,
            nonce: TEST_SUBMISSION_NONCE,
            api_key_index: TEST_API_KEY_INDEX,
            transaction_index: None,
            l1_address: None,
            expire_at: None,
            block_height: None,
            queued_at: None,
            executed_at: None,
            sequence_index: None,
            parent_hash: None,
            transaction_time: None,
            committed_at: None,
            verified_at: None,
        };

        let (http_client, server) = spawn_create_probe_server(&tx).await;
        let mut context = acked_probe_context(&client);
        context.http_client = http_client;
        let cloid = order.client_order_id();
        assert!(
            client
                .dispatch
                .create_submission_is_pending(&cloid, index, TEST_SUBMISSION_NONCE)
        );

        probe_acked_create(
            &AckedOrderProbe::from_pending(&submission).unwrap(),
            &context,
        )
        .await
        .unwrap();
        server.abort();
        let _ = server.await;

        let identity = client.dispatch.order_identity(&cloid).unwrap();
        assert_eq!(
            client
                .dispatch
                .create_submission_is_pending(&cloid, index, TEST_SUBMISSION_NONCE),
            pending
        );
        assert_eq!(identity.instrument_id, instrument_id);
        assert_eq!(identity.strategy_id, strategy_id());
        assert_eq!(identity.order_side, order.order_side());
        assert_eq!(identity.order_type, order.order_type());
        assert_eq!(identity.client_order_index, index);
        assert_eq!(identity.venue_order_id(), None);
        assert!(!client.dispatch.accepted_was_emitted(&cloid));
        assert!(!client.dispatch.venue_id_map.contains_key(&cloid));
        assert_eq!(
            client.dispatch.cloid_map.get(&index).map(|id| *id),
            Some(cloid)
        );
        assert!(drain_events(&mut rx).is_empty());
    }

    #[rstest]
    #[case::hash("hash")]
    #[case::type_mismatch("type")]
    #[case::account("account")]
    #[case::key("key")]
    #[case::nonce("nonce")]
    #[case::index("index")]
    #[tokio::test]
    async fn acknowledged_create_probe_requires_exact_http_transaction_identity(
        #[case] mismatch: &str,
    ) {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let order = test_limit_order(&mut factory, instrument_id, "PROBE-IDENTITY");
        let index = enqueue_create(&client, &order, TEST_SUBMISSION_NONCE);
        let submission = client.dispatch.pop_pending_sendtx_head().unwrap();

        let mut tx = LighterTx {
            code: 200,
            message: None,
            hash: submission.tx_hash.clone(),
            tx_type: LighterTxType::CreateOrder as u8,
            info: serde_json::json!({"ClientOrderIndex": index}).to_string(),
            event_info: serde_json::json!({"ae": "foreign transaction failed"}).to_string(),
            status: LighterTxStatus::Failed,
            account_index: TEST_ACCOUNT_INDEX_I64,
            nonce: TEST_SUBMISSION_NONCE,
            api_key_index: TEST_API_KEY_INDEX,
            transaction_index: None,
            l1_address: None,
            expire_at: None,
            block_height: None,
            queued_at: None,
            executed_at: None,
            sequence_index: None,
            parent_hash: None,
            transaction_time: None,
            committed_at: None,
            verified_at: None,
        };

        match mismatch {
            "hash" => tx.hash = "foreign".to_string(),
            "type" => tx.tx_type = LighterTxType::CancelOrder as u8,
            "account" => tx.account_index += 1,
            "key" => tx.api_key_index += 1,
            "nonce" => tx.nonce += 1,
            "index" => tx.info = serde_json::json!({"ClientOrderIndex": index + 1}).to_string(),
            _ => unreachable!(),
        }

        let (http_client, server) = spawn_create_probe_server(&tx).await;
        let mut context = acked_probe_context(&client);
        context.http_client = http_client;
        let error = probe_acked_create(
            &AckedOrderProbe::from_pending(&submission).unwrap(),
            &context,
        )
        .await
        .unwrap_err();
        server.abort();
        let _ = server.await;

        let expected = if mismatch == "index" {
            format!(
                "Lighter transaction lookup returned client_order_index {} for acknowledged create {index}",
                index + 1
            )
        } else {
            "Lighter transaction lookup did not match acknowledged create identity".to_string()
        };

        let cloid = order.client_order_id();
        assert_eq!(error.to_string(), expected);
        assert!(
            client
                .dispatch
                .create_submission_is_pending(&cloid, index, TEST_SUBMISSION_NONCE)
        );
        assert_eq!(
            client
                .dispatch
                .order_identity(&cloid)
                .unwrap()
                .client_order_index,
            index
        );
        assert_eq!(
            client.dispatch.cloid_map.get(&index).map(|id| *id),
            Some(cloid)
        );
        assert!(!client.dispatch.accepted_was_emitted(&cloid));
        assert!(!client.dispatch.venue_id_map.contains_key(&cloid));
        assert!(drain_events(&mut rx).is_empty());
    }

    #[tokio::test]
    async fn acknowledged_replacement_receipt_settles_unanswered_create_after_acceptance() {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let nonce = TEST_SUBMISSION_NONCE;
        let original = test_limit_order(&mut factory, instrument_id, "O-ORIGINAL");
        let original_index = enqueue_create(&client, &original, nonce);
        let drained = client.dispatch.drain_pending_sendtx(0);
        client.dispatch.retain_unanswered_creates(drained);

        let replacement = test_limit_order(&mut factory, instrument_id, "O-REPLACEMENT");
        let replacement_index = enqueue_create(&client, &replacement, nonce);
        let mut submitted = client
            .dispatch
            .remove_pending_sendtx_by_hash(0, &format!("hash{nonce:02x}"))
            .unwrap();
        submitted.tx_hash = "b".repeat(TX_HASH_BYTES * 2);
        let probe = AckedOrderProbe::from_pending(&submitted).unwrap();
        let venue_id = VenueOrderId::new("281476929510558");
        assert!(client.dispatch.observe_create_submission(
            &replacement.client_order_id(),
            replacement_index,
            nonce,
            venue_id,
        ));

        let receipt = LighterTx {
            code: 200,
            message: None,
            hash: submitted.tx_hash,
            tx_type: LighterTxType::CreateOrder as u8,
            info: serde_json::json!({"ClientOrderIndex": replacement_index}).to_string(),
            event_info: r#"{"ae":""}"#.to_owned(),
            status: LighterTxStatus::Executed,
            account_index: TEST_ACCOUNT_INDEX_I64,
            nonce,
            api_key_index: TEST_API_KEY_INDEX,
            transaction_index: None,
            l1_address: None,
            expire_at: None,
            block_height: None,
            queued_at: None,
            executed_at: None,
            sequence_index: None,
            parent_hash: None,
            transaction_time: None,
            committed_at: None,
            verified_at: None,
        };

        let (http_client, server) = spawn_create_probe_server(&receipt).await;
        let mut context = acked_probe_context(&client);
        context.http_client = http_client;
        let result = probe_acked_create(&probe, &context).await;
        server.abort();
        let _ = server.await;
        result.unwrap();

        let events = drain_events(&mut rx);

        let [ExecutionEvent::Order(OrderEventAny::Rejected(event))] = events.as_slice() else {
            panic!("expected exactly one superseded create rejection");
        };

        assert_eq!(event.client_order_id, original.client_order_id());
        assert_eq!(
            event.reason.as_str(),
            "Lighter create not applied: another transaction executed at its nonce",
        );
        assert!(!event.due_post_only);
        assert!(!client.dispatch.create_submission_is_pending(
            &original.client_order_id(),
            original_index,
            nonce
        ));
        assert_eq!(
            client
                .dispatch
                .lookup_venue_order_id(&replacement.client_order_id()),
            Some(venue_id)
        );
    }

    #[rstest]
    #[case::pending(LighterTxStatus::Pending, ControlFlow::Continue(false))]
    #[case::executed(LighterTxStatus::Executed, ControlFlow::Continue(true))]
    #[case::failed(LighterTxStatus::Failed, ControlFlow::Break(None))]
    #[tokio::test]
    async fn acknowledged_create_probe_handles_empty_returned_signatures(
        #[case] status: LighterTxStatus,
        #[case] expected: ControlFlow<Option<VenueOrderId>, bool>,
    ) {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let order = test_limit_order(&mut factory, instrument_id, "PROBE-EMPTY-SIG");
        let index = enqueue_create(&client, &order, TEST_SUBMISSION_NONCE);
        let submission = client.dispatch.pop_pending_sendtx_head().unwrap();

        let tx = LighterTx {
            code: 200,
            message: None,
            hash: submission.tx_hash.clone(),
            tx_type: LighterTxType::CreateOrder as u8,
            info: serde_json::json!({
                "ClientOrderIndex": index,
                "Sig": "",
                "L1Sig": "",
            })
            .to_string(),
            event_info: serde_json::json!({"ae": ""}).to_string(),
            status,
            account_index: TEST_ACCOUNT_INDEX_I64,
            nonce: TEST_SUBMISSION_NONCE,
            api_key_index: TEST_API_KEY_INDEX,
            transaction_index: None,
            l1_address: None,
            expire_at: None,
            block_height: None,
            queued_at: None,
            executed_at: None,
            sequence_index: None,
            parent_hash: None,
            transaction_time: None,
            committed_at: None,
            verified_at: None,
        };

        let (http_client, server) = spawn_create_probe_server(&tx).await;
        let mut context = acked_probe_context(&client);
        context.http_client = http_client;
        let probe = AckedOrderProbe::from_pending(&submission).unwrap();

        let result = probe_acked_create_tx(&probe, &context, 1).await.unwrap();
        server.abort();
        let _ = server.await;

        let cloid = order.client_order_id();
        let events = drain_events(&mut rx);
        assert_eq!(result, expected);
        assert_eq!(
            client
                .dispatch
                .create_submission_is_pending(&cloid, index, TEST_SUBMISSION_NONCE),
            status != LighterTxStatus::Failed,
        );
        assert_eq!(events.len(), usize::from(status == LighterTxStatus::Failed));

        if status == LighterTxStatus::Failed {
            let ExecutionEvent::Order(OrderEventAny::Rejected(rejected)) = &events[0] else {
                panic!("expected Rejected, was {:?}", events[0]);
            };

            assert_eq!(rejected.client_order_id, cloid);
            assert_eq!(
                rejected.reason.as_str(),
                format!(
                    "Lighter sequencer rejected acknowledged create transaction {}: transaction failed without an application error",
                    submission.tx_hash,
                ),
            );
        }
    }

    #[tokio::test]
    async fn post_only_create_receipt_binds_venue_id_without_emitting_accepted() {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let cloid = ClientOrderId::from("O-POST-ONLY-RECEIPT-BIND");
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument_id)
            .client_order_id(cloid)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.1000"))
            .price(Price::from("2360.00"))
            .time_in_force(TimeInForce::Gtc)
            .post_only(true)
            .build();
        let index = enqueue_create(&client, &order, TEST_SUBMISSION_NONCE);
        let submission = client.dispatch.pop_pending_sendtx_head().unwrap();
        let venue_id = VenueOrderId::from("562947905631053");

        let tx = LighterTx {
            code: 200,
            message: None,
            hash: submission.tx_hash.clone(),
            tx_type: LighterTxType::CreateOrder as u8,
            info: serde_json::json!({"ClientOrderIndex": index}).to_string(),
            event_info: serde_json::json!({
                "m": TEST_MARKET_INDEX,
                "to": {"i": 562_947_905_631_053_i64, "u": index, "a": TEST_ACCOUNT_INDEX_I64},
                "ae": "",
            })
            .to_string(),
            status: LighterTxStatus::Executed,
            account_index: TEST_ACCOUNT_INDEX_I64,
            nonce: TEST_SUBMISSION_NONCE,
            api_key_index: TEST_API_KEY_INDEX,
            transaction_index: None,
            l1_address: None,
            expire_at: None,
            block_height: None,
            queued_at: None,
            executed_at: None,
            sequence_index: None,
            parent_hash: None,
            transaction_time: None,
            committed_at: None,
            verified_at: None,
        };

        let (http_client, server) = spawn_create_probe_server(&tx).await;
        let mut context = acked_probe_context(&client);
        context.http_client = http_client;
        let mut probe = AckedOrderProbe::from_pending(&submission).unwrap();
        probe.connection_epoch = None;

        probe_acked_create(&probe, &context).await.unwrap();
        server.abort();
        let _ = server.await;

        assert_eq!(
            client.dispatch.lookup_venue_order_id(&cloid),
            Some(venue_id)
        );
        assert!(!client.dispatch.accepted_was_emitted(&cloid));
        assert!(drain_events(&mut rx).is_empty());
    }

    #[rstest]
    #[case::returned("returned-signature")]
    #[case::empty("")]
    fn acknowledged_create_tx_validation_requires_exact_identity(#[case] signature: &str) {
        let tx = LighterTx {
            code: 200,
            message: None,
            hash: "ABCDEF".to_string(),
            tx_type: LighterTxType::CreateOrder as u8,
            info: serde_json::json!({
                "ClientOrderIndex": 42,
                "Sig": signature,
                "L1Sig": signature,
            })
            .to_string(),
            event_info: serde_json::json!({"ae": ""}).to_string(),
            status: LighterTxStatus::Failed,
            account_index: TEST_ACCOUNT_INDEX_I64,
            nonce: 10,
            api_key_index: TEST_API_KEY_INDEX,
            transaction_index: None,
            l1_address: None,
            expire_at: None,
            block_height: None,
            queued_at: None,
            executed_at: None,
            sequence_index: None,
            parent_hash: None,
            transaction_time: None,
            committed_at: None,
            verified_at: None,
        };

        assert!(
            validate_acked_create_tx(
                &tx,
                TEST_ACCOUNT_INDEX_I64,
                TEST_API_KEY_INDEX,
                42,
                10,
                "0xabcdef",
            )
            .is_ok(),
        );

        let mismatches = [
            LighterTx {
                hash: "different".to_string(),
                ..tx.clone()
            },
            LighterTx {
                tx_type: LighterTxType::CancelOrder as u8,
                ..tx.clone()
            },
            LighterTx {
                account_index: TEST_ACCOUNT_INDEX_I64 + 1,
                ..tx.clone()
            },
            LighterTx {
                nonce: 11,
                ..tx.clone()
            },
            LighterTx {
                api_key_index: TEST_API_KEY_INDEX + 1,
                ..tx.clone()
            },
        ];

        for mismatch in mismatches {
            let error = validate_acked_create_tx(
                &mismatch,
                TEST_ACCOUNT_INDEX_I64,
                TEST_API_KEY_INDEX,
                42,
                10,
                "abcdef",
            )
            .expect_err("mismatched transaction identity must fail");
            assert_eq!(
                error.to_string(),
                "Lighter transaction lookup did not match acknowledged create identity",
            );
        }

        let wrong_index = LighterTx {
            info: serde_json::json!({"ClientOrderIndex": 43}).to_string(),
            ..tx
        };

        let error = validate_acked_create_tx(
            &wrong_index,
            TEST_ACCOUNT_INDEX_I64,
            TEST_API_KEY_INDEX,
            42,
            10,
            "abcdef",
        )
        .expect_err("mismatched client order index must fail");
        assert_eq!(
            error.to_string(),
            "Lighter transaction lookup returned client_order_index 43 for acknowledged create 42",
        );
    }

    #[rstest]
    #[case(41, true)]
    #[case(42, true)]
    #[case(43, true)]
    #[case(44, false)]
    fn acknowledged_group_tx_validation_requires_membership(
        #[case] client_order_index: i64,
        #[case] expected: bool,
        #[values("returned-signature", "")] signature: &str,
    ) {
        let tx = LighterTx {
            code: 200,
            message: None,
            hash: "ABCDEF".to_string(),
            tx_type: LighterTxType::CreateGroupedOrders as u8,
            info: serde_json::json!({
                "Orders": [
                    {"ClientOrderIndex": 41}, {"ClientOrderIndex": 42}, {"ClientOrderIndex": 43}
                ],
                "Sig": signature,
                "L1Sig": signature,
            })
            .to_string(),
            event_info: serde_json::json!({"ae": ""}).to_string(),
            status: LighterTxStatus::Executed,
            account_index: TEST_ACCOUNT_INDEX_I64,
            nonce: 10,
            api_key_index: TEST_API_KEY_INDEX,
            transaction_index: None,
            l1_address: None,
            expire_at: None,
            block_height: None,
            queued_at: None,
            executed_at: None,
            sequence_index: None,
            parent_hash: None,
            transaction_time: None,
            committed_at: None,
            verified_at: None,
        };

        let result = validate_acked_create_tx(
            &tx,
            TEST_ACCOUNT_INDEX_I64,
            TEST_API_KEY_INDEX,
            client_order_index,
            10,
            "0xabcdef",
        );
        assert_eq!(result.is_ok(), expected);

        if !expected {
            assert_eq!(
                result.unwrap_err().to_string(),
                "Lighter transaction lookup did not include acknowledged client_order_index 44"
            );
        }
    }

    #[tokio::test]
    async fn send_tx_responses_only_attribute_within_their_connection_epoch() {
        let (client, _cache, mut rx) = create_execution_client();
        for (connection_epoch, nonce) in [(4, 20), (5, 21)] {
            client.dispatch.enqueue_pending_sendtx(PendingSendTx {
                batch_id: None,
                connection_epoch,
                kind: PendingSendTxKind::Other,
                submitted_at: UnixNanos::from(1_000_000_000 + nonce as u64),
                expected_delay_ms: 0,
                nonce,
                nonce_hold_until: Some(i64::MAX),
                nonce_allocation_id: 0,
                api_key_index: TEST_API_KEY_INDEX,
                tx_hash: "same-hash".to_string(),
            });
        }

        let acked =
            handle_send_tx_ack_for_connection(&client.dispatch, None, 5, 200, Some("same-hash"))
                .expect("replacement epoch response should match");
        assert_eq!(acked.connection_epoch, 5);
        assert_eq!(acked.nonce, 21);

        {
            let queue = client.dispatch.pending_sendtx.lock();
            assert_eq!(queue.len(), 1);
            assert_eq!(queue[0].connection_epoch, 4);
            assert_eq!(queue[0].nonce, 20);
        }

        assert!(!handle_send_tx_rejection_for_connection(
            &client.dispatch,
            &client.emitter,
            None,
            4,
            UnixNanos::from(1_000_000_100),
            SendTxRejectionSource::Ack,
            Some(21702),
            "invalid price",
            Some("same-hash"),
        ));
        assert_eq!(client.dispatch.pending_sendtx_len(), 0);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), rx.recv())
                .await
                .is_err(),
            "non-order responses must not emit order events",
        );
    }

    #[tokio::test]
    async fn handle_send_tx_ack_unmatched_hash_pops_nothing() {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let order = test_limit_order(&mut factory, instrument_id, "ACK-UNMATCHED");
        enqueue_create(&client, &order, 10);

        let acked = handle_send_tx_ack(
            &client.dispatch,
            Some(TEST_ACCOUNT_INDEX_I64),
            200,
            Some("0xabc"),
        );

        assert!(acked.is_none());
        assert_eq!(
            client.dispatch.pending_sendtx_len(),
            1,
            "an echoed hash with no matching entry must not pop the head",
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), rx.recv())
                .await
                .is_err(),
            "unmatched ack must not emit an event",
        );
    }

    #[tokio::test]
    async fn handle_send_tx_ack_hashless_with_multiple_pending_pops_nothing() {
        let (client, _cache, _rx) = create_execution_client();
        enqueue_other(&client, 10);
        enqueue_other(&client, 11);

        let acked = handle_send_tx_ack(&client.dispatch, Some(TEST_ACCOUNT_INDEX_I64), 200, None);

        assert!(acked.is_none());
        assert_eq!(
            client.dispatch.pending_sendtx_len(),
            2,
            "a hashless ack is ambiguous when multiple transactions are pending",
        );
    }

    #[tokio::test]
    async fn prepared_create_tx_hash_round_trips_through_ack() {
        // The hash prepare threads into the queue must be the lowercase hex
        // form a venue ack echoes, or every live ack goes unattributed.
        let (client, cache, _rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let order = test_limit_order(&mut factory, instrument_id, "ACK-REAL-HASH");

        let credential = test_credential();
        let plan = client
            .prepare_create_order_plan(&order, None)
            .expect("prepare must validate");
        let prepared = client
            .fanout_dispatch_context(&credential)
            .expect("task admission")
            .sign_create_order(&plan)
            .expect("prepare must sign");

        assert_eq!(prepared.tx_hash.len(), TX_HASH_BYTES * 2);
        assert!(
            prepared
                .tx_hash
                .chars()
                .all(|c| matches!(c, '0'..='9' | 'a'..='f')),
            "tx_hash must be lowercase hex, was `{}`",
            prepared.tx_hash,
        );

        client.dispatch.enqueue_pending_sendtx(PendingSendTx {
            batch_id: None,
            connection_epoch: 0,
            kind: PendingSendTxKind::Create {
                command_id: None,
                order: Box::new(order),
                client_order_index: prepared.client_order_index,
            },
            submitted_at: UnixNanos::from(1_000_000_000),
            expected_delay_ms: 0,
            nonce: prepared.nonce,
            nonce_hold_until: Some(i64::MAX),
            nonce_allocation_id: 0,
            api_key_index: prepared.api_key_index,
            tx_hash: prepared.tx_hash.clone(),
        });

        let acked = handle_send_tx_ack(
            &client.dispatch,
            Some(TEST_ACCOUNT_INDEX_I64),
            200,
            Some(&prepared.tx_hash),
        );

        assert!(acked.is_some());
        assert_eq!(
            client.dispatch.pending_sendtx_len(),
            0,
            "venue echo of the signed hash must match the enqueued entry",
        );
    }

    #[rstest]
    #[case::cancel(true, "ACK-CANCEL-TX", "123", 12, "hash0c")]
    #[case::modify(false, "ACK-MODIFY-TX", "456", 13, "hash0d")]
    #[tokio::test]
    async fn handle_send_tx_ack_retains_action_for_transaction_probe(
        #[case] is_cancel: bool,
        #[case] cloid_str: &str,
        #[case] venue_str: &str,
        #[case] nonce: i64,
        #[case] tx_hash: &str,
    ) {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let client_order_id = ClientOrderId::from(cloid_str);
        let venue_order_id = VenueOrderId::from(venue_str);

        let expected_command_id = if is_cancel {
            enqueue_cancel(
                &client,
                instrument_id,
                client_order_id,
                venue_order_id,
                nonce,
            )
        } else {
            enqueue_modify(
                &client,
                instrument_id,
                client_order_id,
                venue_order_id,
                nonce,
            )
        };

        let acked = handle_send_tx_ack(
            &client.dispatch,
            Some(TEST_ACCOUNT_INDEX_I64),
            200,
            Some(tx_hash),
        )
        .expect("acked pending entry");
        assert!(AckedOrderProbe::from_pending(&acked).is_none());

        if is_cancel {
            let PendingSendTxKind::Cancel {
                instrument_id: actual_instrument_id,
                client_order_id: actual_client_order_id,
                venue_order_id: actual_venue_order_id,
                emit_cancel_rejected,
                strategy_id: actual_strategy_id,
                command_id,
            } = acked.kind
            else {
                panic!("expected acknowledged cancel")
            };

            assert_eq!(command_id, Some(expected_command_id));
            assert_eq!(actual_instrument_id, instrument_id);
            assert_eq!(actual_client_order_id, client_order_id);
            assert_eq!(actual_venue_order_id, Some(venue_order_id));
            assert_eq!(actual_strategy_id, strategy_id());
            assert!(emit_cancel_rejected);
            assert_eq!(
                client.dispatch.pending_cancel_nonce(&client_order_id),
                Some((0, nonce))
            );
        } else {
            let PendingSendTxKind::Modify {
                instrument_id: actual_instrument_id,
                client_order_id: actual_client_order_id,
                venue_order_id: actual_venue_order_id,
                command_id,
                ..
            } = acked.kind
            else {
                panic!("expected acknowledged modify")
            };

            assert_eq!(command_id, expected_command_id);
            assert_eq!(actual_instrument_id, instrument_id);
            assert_eq!(actual_client_order_id, client_order_id);
            assert_eq!(actual_venue_order_id, Some(venue_order_id));
            assert_eq!(
                client.dispatch.pending_modify_nonce(&client_order_id),
                Some((0, nonce))
            );
        }

        assert_eq!(acked.connection_epoch, 0);
        assert_eq!(acked.nonce, nonce);
        assert_eq!(acked.api_key_index, TEST_API_KEY_INDEX);
        assert_eq!(acked.tx_hash, tx_hash);
        assert_eq!(client.dispatch.pending_sendtx_len(), 0);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), rx.recv())
                .await
                .is_err(),
            "ack itself must not emit before the transaction probe runs",
        );
    }

    #[rstest]
    #[tokio::test]
    async fn acknowledged_order_probe_is_retained_until_session_shutdown() {
        let (mut client, cache, _rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);

        let pending = PendingSendTx {
            batch_id: None,
            connection_epoch: 0,
            kind: PendingSendTxKind::Cancel {
                command_id: Some(UUID4::new()),
                emit_cancel_rejected: true,
                strategy_id: strategy_id(),
                instrument_id,
                client_order_id: ClientOrderId::from("ACK-RETAINED"),
                venue_order_id: Some(VenueOrderId::from("123")),
            },
            submitted_at: UnixNanos::from(1_000_000_000),
            expected_delay_ms: 0,
            nonce: 12,
            nonce_hold_until: Some(i64::MAX),
            nonce_allocation_id: 0,
            api_key_index: TEST_API_KEY_INDEX,
            tx_hash: "hash0c".to_string(),
        };

        let context = AckedOrderProbeContext {
            http_client: client.http_client.clone(),
            registry: Arc::clone(&client.registry),
            credential: test_credential(),
            dispatch: client.dispatch.clone(),
            account_id: client.core.account_id,
            clock: client.clock,
            emitter: client.emitter.clone(),
            connection_epoch: client.ws_client.connection_epoch_atomic(),
            cancellation_token: client.cancellation_token.clone(),
            pending_tasks: client.pending_tasks.spawner().expect("task spawner"),
        };

        spawn_order_probe(&pending, context, false);

        assert_eq!(client.pending_tasks.len(), 1);

        client.begin_session_shutdown();
        client
            .finish_session_shutdown()
            .await
            .expect("session shutdown");

        assert!(client.pending_tasks.is_empty());
    }

    #[rstest]
    #[case::missing(false)]
    #[case::working(true)]
    #[tokio::test]
    async fn acknowledged_cancel_unresolved_status_retains_pending(#[case] found: bool) {
        let (client, cache, mut rx) = create_execution_client();
        let instrument = register_test_instrument(&client, &cache);
        let id = ClientOrderId::from("ACK-CANCEL-UNRESOLVED");
        let venue = VenueOrderId::from("123");
        let mut factory = test_order_factory();
        let order = test_limit_order(&mut factory, instrument, id.as_str());
        let index = client.dispatch.register_create_identity(&order).unwrap();
        enqueue_cancel(&client, instrument, id, venue, 12);
        let pending = client.dispatch.pop_pending_sendtx_head().unwrap();
        let order = reconciliation_raw_order(index, venue, LighterOrderStatus::Open);

        let orders = if found { vec![order] } else { vec![] };
        let app = Router::new()
            .route(
                "/api/v1/accountActiveOrders",
                get(move || {
                    let orders = orders.clone();
                    async move { axum::Json(serde_json::json!({"code":200,"orders":orders})) }
                }),
            )
            .route(
                "/api/v1/accountInactiveOrders",
                get(|| async { axum::Json(serde_json::json!({"code":200,"orders":[]})) }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut context = acked_probe_context(&client);
        context.http_client = LighterHttpClient::new(
            LighterEnvironment::Testnet,
            Some(format!("http://{addr}")),
            1,
            None,
        )
        .unwrap();
        let resolved = recover_acked_action_report(&pending, &context)
            .await
            .unwrap();
        server.abort();
        let _ = server.await;
        assert!(!resolved);
        assert_eq!(client.dispatch.pending_cancel_nonce(&id), Some((0, 12)));
        assert_eq!(
            client.dispatch.pending_order_action(&id),
            Some(PendingOrderAction::Cancel)
        );
        let events = drain_events(&mut rx);
        if found {
            let [ExecutionEvent::Report(ExecutionReport::Order(report))] = events.as_slice() else {
                panic!("expected pending cancellation report, was {events:?}")
            };

            assert_eq!(report.client_order_id, Some(id));
            assert_eq!(report.venue_order_id, venue);
            assert_eq!(report.order_status, OrderStatus::PendingCancel);
        } else {
            assert!(events.is_empty());
        }
    }

    #[tokio::test]
    async fn send_tx_acks_recover_skip_window_past_window_size() {
        let (client, _cache, _rx) = create_execution_client();
        let window = i64::from(client.dispatch.nonce_manager.skip_window());
        for _ in 0..window {
            let nonce = client
                .dispatch
                .nonce_manager
                .next_nonce(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
                .unwrap();
            enqueue_other(&client, nonce);
        }

        assert!(
            client
                .dispatch
                .nonce_manager
                .next_nonce(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
                .is_err(),
            "window must trip after {window} unacked txs",
        );

        // Each venue ack reopens one slot, carrying issuance past 2x the
        // window without a refresh.
        for i in 0..window {
            let acked = handle_send_tx_ack(
                &client.dispatch,
                Some(TEST_ACCOUNT_INDEX_I64),
                200,
                Some(&format!("hash{:02x}", TEST_NEXT_NONCE + i)),
            );
            assert!(matches!(
                acked.map(|pending| pending.kind),
                Some(PendingSendTxKind::Other),
            ));
            let nonce = client
                .dispatch
                .nonce_manager
                .next_nonce(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
                .unwrap();
            assert_eq!(nonce, TEST_NEXT_NONCE + window + i);
            enqueue_other(&client, nonce);
        }
    }

    #[tokio::test]
    async fn handle_send_tx_rejection_rolls_back_latest_nonce() {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let order = test_limit_order(&mut factory, instrument_id, "REJECT-LATEST");

        let NonceAllocation { nonce, id } = client
            .dispatch
            .nonce_manager
            .allocate(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
            .unwrap();
        let client_order_index = client.dispatch.register_create_identity(&order).unwrap();
        client.dispatch.enqueue_pending_sendtx(PendingSendTx {
            batch_id: None,
            connection_epoch: 0,
            kind: PendingSendTxKind::Create {
                command_id: None,
                order: Box::new(order.clone()),
                client_order_index,
            },
            submitted_at: UnixNanos::from(1_000_000_000),
            expected_delay_ms: 0,
            nonce,
            nonce_hold_until: Some(i64::MAX),
            nonce_allocation_id: id,
            api_key_index: TEST_API_KEY_INDEX,
            tx_hash: format!("hash{nonce:02x}"),
        });

        handle_send_tx_rejection(
            &client.dispatch,
            &client.emitter,
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(1_000_000_000),
            SendTxRejectionSource::Ack,
            Some(21702),
            "invalid price",
            None,
        );

        let event = recv_order_event(&mut rx).await;
        assert!(matches!(event, OrderEventAny::Rejected(_)));
        assert_nonce_reusable(&client.dispatch);
    }

    #[tokio::test]
    async fn handle_send_tx_rejection_hashless_with_multiple_pending_is_unattributed() {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let order_a = test_limit_order(&mut factory, instrument_id, "REJECT-AMBIGUOUS-A");
        let order_b = test_limit_order(&mut factory, instrument_id, "REJECT-AMBIGUOUS-B");
        enqueue_create(&client, &order_a, 10);
        enqueue_create(&client, &order_b, 11);

        handle_send_tx_rejection(
            &client.dispatch,
            &client.emitter,
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(1_000_000_000),
            SendTxRejectionSource::Ack,
            Some(21702),
            "invalid price",
            None,
        );

        assert_eq!(client.dispatch.pending_sendtx_len(), 2);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), rx.recv())
                .await
                .is_err(),
            "an ambiguous hashless rejection must not reject either order",
        );
    }

    #[tokio::test]
    async fn handle_send_tx_rejection_with_newer_issuance_skips_rollback() {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let order = test_limit_order(&mut factory, instrument_id, "REJECT-STALE");

        let NonceAllocation {
            nonce: rejected_nonce,
            id,
        } = client
            .dispatch
            .nonce_manager
            .allocate(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
            .unwrap();
        let newer_nonce = client
            .dispatch
            .nonce_manager
            .next_nonce(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
            .unwrap();
        let client_order_index = client.dispatch.register_create_identity(&order).unwrap();
        client.dispatch.enqueue_pending_sendtx(PendingSendTx {
            batch_id: None,
            connection_epoch: 0,
            kind: PendingSendTxKind::Create {
                command_id: None,
                order: Box::new(order.clone()),
                client_order_index,
            },
            submitted_at: UnixNanos::from(1_000_000_000),
            expected_delay_ms: 0,
            nonce: rejected_nonce,
            nonce_hold_until: Some(i64::MAX),
            nonce_allocation_id: id,
            api_key_index: TEST_API_KEY_INDEX,
            tx_hash: format!("hash{rejected_nonce:02x}"),
        });

        handle_send_tx_rejection(
            &client.dispatch,
            &client.emitter,
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(1_000_000_000),
            SendTxRejectionSource::Ack,
            Some(21702),
            "invalid price",
            None,
        );

        let event = recv_order_event(&mut rx).await;
        assert!(matches!(event, OrderEventAny::Rejected(_)));
        // The newer nonce is signed into an in-flight tx: the failed nonce
        // must not be freed for reissue.
        assert_eq!(
            client
                .dispatch
                .nonce_manager
                .last_issued(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX),
            Some(newer_nonce),
        );
        assert_eq!(
            client
                .dispatch
                .nonce_manager
                .next_nonce(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
                .unwrap(),
            newer_nonce + 1,
        );
    }

    #[rstest]
    #[case::stream(false)]
    #[case::reconnect(true)]
    #[tokio::test(flavor = "multi_thread")]
    async fn completed_cancel_does_not_consume_queued_rest_token(#[case] reconnect: bool) {
        let mock = spawn_local_exec_mock_server().await;

        let refill_period = if reconnect {
            Duration::from_secs(2)
        } else {
            Duration::from_millis(600)
        };

        let burst = if reconnect { 10_u32 } else { 1_u32 };

        let mut config = test_config();
        config.base_url_http = Some(format!("http://{}", mock.addr));
        config.base_url_ws = Some(format!("ws://{}/stream", mock.addr));
        let reconnect_registry = nautilus_live::SocketReconnectRegistry::default();
        let (mut client, cache, mut rx) =
            reconnect_registry.scope(|| create_execution_client_with_config(config));
        let instrument_id = register_test_instrument(&client, &cache);
        let quota = Quota::with_period(refill_period)
            .unwrap()
            .allow_burst(NonZeroU32::new(burst).unwrap());
        let raw = LighterRawHttpClient::new_with_quotas(
            client.config.environment,
            Some(format!("http://{}", mock.addr)),
            client.config.http_timeout_secs,
            None,
            quota,
            Some(Arc::clone(&client.tx_rate_limiter)),
        )
        .unwrap();
        client.http_client =
            LighterHttpClient::from_raw_with_registry(raw, Arc::clone(&client.registry));

        let initial_epoch = if reconnect {
            client.connect().await.unwrap();
            let epoch = client.ws_client.connection_epoch();
            assert_eq!(
                client.nonce_ready_connection_epoch.load(Ordering::Acquire),
                epoch
            );
            epoch
        } else {
            0
        };

        let cloid = ClientOrderId::from("O-CANCEL-QUEUED-REST");
        let venue = VenueOrderId::from("281476929510820");
        let mut factory = test_order_factory();
        let order = test_limit_order(&mut factory, instrument_id, cloid.as_str());
        let client_order_index = client.dispatch.register_create_identity(&order).unwrap();
        client
            .dispatch
            .venue_id_map
            .insert(cloid, VenueOrderBinding::Observed(venue));
        client.dispatch.mark_accepted_emitted(cloid);
        cache_pending_cancel_order(&cache, order, venue, None);
        let command_id = enqueue_cancel(&client, instrument_id, cloid, venue, 12);
        let pending = handle_send_tx_ack(
            &client.dispatch,
            Some(TEST_ACCOUNT_INDEX_I64),
            200,
            Some("hash0c"),
        )
        .unwrap();
        let pending_epoch = pending.connection_epoch;
        let context = acked_probe_context(&client);

        // Exhaust all remaining REST burst tokens so the cancel probe must queue on quota
        let used = mock.rest_calls.load(Ordering::SeqCst);
        assert!(
            used < burst as usize,
            "setup consumed {used} REST calls against burst {burst}",
        );

        for _ in used..burst as usize {
            let _ = client
                .http_client
                .get_next_nonce(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
                .await
                .unwrap();
        }

        let quota_started = mock.first_rest_at.lock().unwrap().unwrap();
        mock.next_nonce.store(TEST_NEXT_NONCE + 5, Ordering::SeqCst);
        assert_eq!(mock.tx_calls.load(Ordering::SeqCst), 0);

        let mut probe = tokio::spawn(async move {
            run_acked_action_probe(&pending, &context).await;
        });

        assert!(
            tokio::time::timeout(Duration::from_millis(60), &mut probe)
                .await
                .is_err(),
            "probe must stay queued while REST quota is exhausted"
        );
        assert_eq!(mock.tx_calls.load(Ordering::SeqCst), 0);

        if reconnect {
            let handle = reconnect_registry
                .handle(client_id(), Ustr::from("lighter-user-streams"))
                .unwrap();
            assert_eq!(
                handle.request_reconnect(),
                nautilus_live::SocketReconnectRequestOutcome::Accepted,
            );
        } else {
            let mut canceled = dispatcher_test_order(
                &dispatcher_rig("O-CANCEL-QUEUED-REST"),
                LighterOrderStatus::Canceled,
            );
            canceled.order_index = 281_476_929_510_820;
            canceled.order_id = venue.to_string();
            canceled.client_order_index = client_order_index;
            canceled.client_order_id = client_order_index.to_string();
            canceled.remaining_base_amount = Decimal::ZERO;
            dispatch_lighter_order(
                &canceled,
                &client.dispatch,
                &client.emitter,
                &client.registry,
                client.account_id(),
                Some(TEST_ACCOUNT_INDEX_I64),
                UnixNanos::from(2_000_000_000),
            );
            assert!(matches!(
                recv_order_event(&mut rx).await,
                OrderEventAny::Canceled(e) if e.client_order_id == cloid
            ));
        }

        let first_refill = quota_started + refill_period;
        tokio::time::timeout_at(first_refill, &mut probe)
            .await
            .expect("queued cancel probe must exit before quota refills")
            .unwrap();

        if reconnect {
            assert!(
                client
                    .dispatch
                    .pending_cancel_token(&cloid, pending_epoch, 12)
                    .is_some_and(|token| token.is_cancelled())
            );
        } else {
            assert!(
                client
                    .dispatch
                    .pending_cancel_token(&cloid, pending_epoch, 12)
                    .is_none()
            );
        }

        assert_ne!(command_id, UUID4::new());

        if reconnect {
            // The reconnect nonce refresh must claim the first refilled REST token, with zero /tx hits
            let deadline = first_refill + refill_period / 2;
            let expected_epoch = initial_epoch + 1;
            tokio::time::timeout_at(deadline, async {
                loop {
                    if client.nonce_ready_connection_epoch.load(Ordering::Acquire) == expected_epoch
                    {
                        break;
                    }

                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("reconnect nonce refresh must use the first refilled REST token");

            assert_eq!(
                client
                    .dispatch
                    .nonce_manager
                    .next_nonce(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
                    .unwrap(),
                TEST_NEXT_NONCE + 5,
            );

            // Leave the second refill uncontested so a surviving lookup can reach the venue, then
            // confirm a separate REST request succeeds on that refill with zero /tx hits.
            let second_refill = first_refill + refill_period;
            tokio::time::sleep_until(second_refill + refill_period / 4).await;
            let instruments = tokio::time::timeout_at(
                second_refill + refill_period * 3 / 4,
                client.http_client.fetch_instrument_details(None),
            )
            .await
            .expect("second refilled REST token must not be consumed by cancelled probe")
            .unwrap();
            assert!(!instruments.order_book_details.is_empty());
            assert_eq!(mock.tx_calls.load(Ordering::SeqCst), 0);
            client.disconnect().await.unwrap();
        } else {
            let next_nonce = tokio::time::timeout_at(
                first_refill + refill_period / 2,
                client
                    .http_client
                    .get_next_nonce(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX),
            )
            .await
            .expect("refilled REST token must not be consumed by cancelled probe")
            .unwrap();
            assert_eq!(next_nonce.nonce, TEST_NEXT_NONCE + 5);
            assert_eq!(mock.tx_calls.load(Ordering::SeqCst), 0);
        }

        mock.server.abort();
    }

    #[tokio::test]
    async fn completed_cancel_backlog_does_not_delay_modify_confirmation() {
        let tx_calls = Arc::new(AtomicUsize::new(0));
        let tx_calls_route = Arc::clone(&tx_calls);
        let target_venue = VenueOrderId::from("281476929510805");
        let target_cloid = ClientOrderId::from("O-QUOTA-MODIFY");
        let (mut client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let target_order = test_limit_order(&mut factory, instrument_id, target_cloid.as_str());
        let target_index = client
            .dispatch
            .register_create_identity(&target_order)
            .unwrap();
        client
            .dispatch
            .venue_id_map
            .insert(target_cloid, VenueOrderBinding::Observed(target_venue));
        client.dispatch.mark_accepted_emitted(target_cloid);
        cache_accepted_order(&cache, target_order, target_venue, Some(client_id()));

        let mut modified_row =
            dispatcher_test_order(&dispatcher_rig("O-QUOTA-MODIFY"), LighterOrderStatus::Open);
        modified_row.order_index = 281_476_929_510_805;
        modified_row.order_id = target_venue.to_string();
        modified_row.client_order_index = target_index;
        modified_row.client_order_id = target_index.to_string();
        modified_row.price = dec!(2362.00);
        modified_row.initial_base_amount = dec!(0.2000);
        modified_row.remaining_base_amount = dec!(0.2000);

        let orders_body = serde_json::to_string(&LighterOrders {
            code: 200,
            message: None,
            next_cursor: None,
            orders: vec![modified_row],
        })
        .unwrap();

        let orders_body_active = orders_body.clone();

        let account_orders_calls = Arc::new(AtomicUsize::new(0));
        let account_orders_calls_route = Arc::clone(&account_orders_calls);
        let active_orders_calls = Arc::new(AtomicUsize::new(0));
        let active_orders_calls_route = Arc::clone(&active_orders_calls);

        let app = Router::new()
            .route(
                "/api/v1/tx",
                get(move || {
                    tx_calls_route.fetch_add(1, Ordering::SeqCst);

                    async move {
                        axum::Json(serde_json::json!({
                            "code": 200,
                            "hash": "hash14",
                            "type": LighterTxType::ModifyOrder as u8,
                            "info": "{}",
                            "event_info": r#"{"ae":""}"#,
                            "status": LighterTxStatus::Executed as i32,
                            "account_index": TEST_ACCOUNT_INDEX_I64,
                            "api_key_index": TEST_API_KEY_INDEX,
                            "nonce": 20,
                        }))
                    }
                }),
            )
            .route(
                "/api/v1/accountOrders",
                get(move || {
                    account_orders_calls_route.fetch_add(1, Ordering::SeqCst);
                    let body = orders_body.clone();
                    async move { body }
                }),
            )
            .route(
                "/api/v1/accountActiveOrders",
                get(move || {
                    active_orders_calls_route.fetch_add(1, Ordering::SeqCst);
                    let body = orders_body_active.clone();
                    async move { body }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let quota = Quota::with_period(Duration::from_secs(10))
            .unwrap()
            .allow_burst(NonZeroU32::new(2).unwrap());
        let raw = LighterRawHttpClient::new_with_quotas(
            client.config.environment,
            Some(format!("http://{addr}")),
            client.config.http_timeout_secs,
            None,
            quota,
            Some(Arc::clone(&client.tx_rate_limiter)),
        )
        .unwrap();
        client.http_client =
            LighterHttpClient::from_raw_with_registry(raw, Arc::clone(&client.registry));

        let mut cancel_probes = Vec::new();

        for i in 0..3_i64 {
            let id = ClientOrderId::from(format!("O-QUOTA-CANCELED-{i}").as_str());
            let venue_num = 281_476_929_510_806_i64 + i;
            let venue = VenueOrderId::from(venue_num.to_string().as_str());
            let order = test_limit_order(&mut factory, instrument_id, id.as_str());
            let idx = client.dispatch.register_create_identity(&order).unwrap();
            client
                .dispatch
                .venue_id_map
                .insert(id, VenueOrderBinding::Observed(venue));
            client.dispatch.mark_accepted_emitted(id);
            cache_pending_cancel_order(&cache, order, venue, None);
            let nonce = 10 + i;
            let _ = enqueue_cancel(&client, instrument_id, id, venue, nonce);
            let pending = handle_send_tx_ack(
                &client.dispatch,
                Some(TEST_ACCOUNT_INDEX_I64),
                200,
                Some(&format!("hash{nonce:02x}")),
            )
            .unwrap();
            cancel_probes.push(Box::pin(run_order_probe(
                Some(pending),
                None,
                acked_probe_context(&client),
            )));

            let mut canceled =
                dispatcher_test_order(&dispatcher_rig(id.as_str()), LighterOrderStatus::Canceled);
            canceled.order_index = venue_num;
            canceled.order_id = venue.to_string();
            canceled.client_order_index = idx;
            canceled.client_order_id = idx.to_string();
            canceled.remaining_base_amount = Decimal::ZERO;
            dispatch_lighter_order(
                &canceled,
                &client.dispatch,
                &client.emitter,
                &client.registry,
                client.account_id(),
                Some(TEST_ACCOUNT_INDEX_I64),
                UnixNanos::from(2_000_000_000),
            );
            assert!(matches!(
                recv_order_event(&mut rx).await,
                OrderEventAny::Canceled(e) if e.client_order_id == id
            ));
        }

        tokio::time::pause();

        for probe in &mut cancel_probes {
            assert!(futures_util::poll!(probe.as_mut()).is_pending());
        }

        tokio::time::sleep(ACKED_ORDER_LOOKUP_DELAY).await;

        for probe in &mut cancel_probes {
            assert!(futures_util::poll!(probe.as_mut()).is_ready());
        }

        tokio::time::resume();

        assert_eq!(tx_calls.load(Ordering::SeqCst), 0);

        // Both REST burst tokens remain intact for the modify confirmation probe (tx + accountOrders)
        let _ = enqueue_modify(&client, instrument_id, target_cloid, target_venue, 20);
        let modify_pending = handle_send_tx_ack(
            &client.dispatch,
            Some(TEST_ACCOUNT_INDEX_I64),
            200,
            Some("hash14"),
        )
        .unwrap();
        tokio::time::timeout(
            Duration::from_secs(2),
            run_acked_action_probe(&modify_pending, &acked_probe_context(&client)),
        )
        .await
        .expect("modify confirmation must not be starved behind completed cancels");

        match recv_order_event(&mut rx).await {
            OrderEventAny::Updated(update) => {
                assert_eq!(update.client_order_id, target_cloid);
                assert_eq!(update.price, Some(Price::from("2362.00")));
            }
            other => panic!("expected OrderUpdated, was {other:?}"),
        }

        assert_eq!(tx_calls.load(Ordering::SeqCst), 1);
        assert_eq!(account_orders_calls.load(Ordering::SeqCst), 1);
        assert_eq!(active_orders_calls.load(Ordering::SeqCst), 0);

        server.abort();
    }

    #[rstest]
    #[case::ack(false)]
    #[case::reject(true)]
    fn repeated_cancel_on_terminal_order_tracks_unmarked_ack_and_clears_on_reject(
        #[case] reject: bool,
    ) {
        let (client, cache, _rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let order = test_limit_order(&mut factory, instrument_id, "O-TERM-CANCEL-STATE");
        let id = order.client_order_id();
        let venue_id = VenueOrderId::from("281476929510113");
        let index = client.dispatch.register_create_identity(&order).unwrap();
        client
            .dispatch
            .venue_id_map
            .insert(id, VenueOrderBinding::Observed(venue_id));

        let command_id = UUID4::new();
        let nonce = TEST_NEXT_NONCE + 2;
        client
            .dispatch
            .register_cancel_command(id, command_id, false);

        let pending = PendingSendTx {
            batch_id: None,
            connection_epoch: 0,
            kind: PendingSendTxKind::Cancel {
                command_id: Some(command_id),
                emit_cancel_rejected: false,
                strategy_id: strategy_id(),
                instrument_id,
                client_order_id: id,
                venue_order_id: Some(venue_id),
            },
            submitted_at: UnixNanos::from(1_000_000_000),
            expected_delay_ms: 0,
            nonce,
            nonce_hold_until: Some(i64::MAX),
            nonce_allocation_id: 1,
            api_key_index: TEST_API_KEY_INDEX,
            tx_hash: format!("hash{nonce:02x}"),
        };

        client.dispatch.enqueue_pending_sendtx(pending.clone());
        promote_cancel_submission(&client.dispatch, &pending);

        if reject {
            let needs_resync = handle_send_tx_rejection_for_connection(
                &client.dispatch,
                &client.emitter,
                Some(TEST_ACCOUNT_INDEX_I64),
                0,
                UnixNanos::from(2_000_000_000),
                SendTxRejectionSource::Ack,
                Some(21727),
                "order is not cancelable",
                None,
            );
            assert!(!needs_resync);
        } else {
            let acked = handle_send_tx_ack(
                &client.dispatch,
                Some(TEST_ACCOUNT_INDEX_I64),
                200,
                Some(pending.tx_hash.as_str()),
            );
            assert!(acked.is_some());
        }

        assert_eq!(
            client.dispatch.pending_order_action(&id),
            (!reject).then_some(PendingOrderAction::CancelUnmarked),
        );
        assert_eq!(
            client.dispatch.pending_cancel_identity(&id),
            (!reject).then_some((command_id, (0, nonce))),
        );
        assert_eq!(client.dispatch.pending_sendtx_len(), 0);
        assert_eq!(
            client
                .dispatch
                .resolve_client_order_index_for_venue(index, venue_id),
            Some(id),
        );
    }

    #[tokio::test]
    async fn released_ioc_ack_defers_lookup_until_venue_order_id_is_known() {
        let nonce = TEST_NEXT_NONCE;
        let (base_url_http, requests) = spawn_counting_next_nonce_server(nonce).await;
        let mut config = test_config();
        config.base_url_http = Some(base_url_http);
        let (client, cache, _rx) = create_execution_client_with_config(config);
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let order = test_limit_order_with(
            &mut factory,
            instrument_id,
            "O-LATE-IOC-ACK",
            OrderSide::Buy,
            TimeInForce::Ioc,
            None,
            false,
        );
        let cloid = order.client_order_id();
        let index = enqueue_create(&client, &order, nonce);
        let hash = format!("hash{nonce:02x}");

        let lookup = || {
            OrderReportLookup::new(
                &client.registry,
                &client.dispatch,
                Some(instrument_id),
                Some(&cloid),
                None,
            )
        };

        client
            .dispatch
            .pending_sendtx
            .lock()
            .front_mut()
            .unwrap()
            .nonce_hold_until = Some(1_000);

        let recovered = refresh_nonce_baseline(
            &client.dispatch,
            &client.http_client,
            &test_credential(),
            0,
            UnixNanos::from(7_000_000_000),
        )
        .await
        .expect("refresh with expired IOC transaction");
        let acked = handle_send_tx_ack(
            &client.dispatch,
            Some(TEST_ACCOUNT_INDEX_I64),
            200,
            Some(&hash),
        )
        .expect("late IOC acknowledgement");

        assert_eq!(requests.load(Ordering::SeqCst), 1);
        assert_eq!(recovered, nonce);
        assert_eq!(acked.nonce, nonce);
        assert_eq!(acked.nonce_hold_until, None);
        assert_eq!(client.dispatch.pending_sendtx_len(), 0);
        assert_eq!(
            lookup()
                .err()
                .expect("report must defer without a venue order ID")
                .to_string(),
            "Lighter order report deferred pending the unanswered IOC receipt",
        );

        let venue_order_id = VenueOrderId::new("562947905631053");
        assert!(
            client
                .dispatch
                .observe_create_submission(&cloid, index, nonce, venue_order_id)
        );
        assert_eq!(
            client.dispatch.lookup_venue_order_id(&cloid),
            Some(venue_order_id)
        );
        assert!(lookup().is_ok());
    }

    #[tokio::test]
    async fn handle_send_tx_rejection_ack_create_emits_order_rejected() {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let order = test_limit_order(&mut factory, instrument_id, "REJECT-CREATE");
        let client_order_index = enqueue_create(&client, &order, 42);

        handle_send_tx_rejection(
            &client.dispatch,
            &client.emitter,
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(1_000_000_000),
            SendTxRejectionSource::Ack,
            Some(21702),
            "invalid price",
            None,
        );

        let event = recv_order_event(&mut rx).await;
        match event {
            OrderEventAny::Rejected(e) => {
                assert_eq!(e.client_order_id, order.client_order_id());
                assert_eq!(e.reason, "LIGHTER_21702: invalid price");
                assert!(!e.due_post_only);
            }
            other => panic!("expected Rejected, was {other:?}"),
        }

        assert_eq!(client.dispatch.pending_sendtx_len(), 0);
        assert!(client.dispatch.cloid_map.get(&client_order_index).is_none());
    }

    #[tokio::test]
    async fn handle_send_tx_rejection_ack_create_sets_due_post_only() {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let order = test_limit_order(&mut factory, instrument_id, "REJECT-POST-ONLY");
        enqueue_create(&client, &order, 43);

        handle_send_tx_rejection(
            &client.dispatch,
            &client.emitter,
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(1_000_000_000),
            SendTxRejectionSource::Ack,
            Some(21700),
            "post-only order would execute",
            None,
        );

        let event = recv_order_event(&mut rx).await;
        match event {
            OrderEventAny::Rejected(e) => {
                assert_eq!(e.client_order_id, order.client_order_id());
                assert!(e.due_post_only);
            }
            other => panic!("expected Rejected, was {other:?}"),
        }

        assert_eq!(client.dispatch.pending_sendtx_len(), 0);
    }

    #[tokio::test]
    async fn cancel_ack_promotes_before_send_continuation() {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let id = ClientOrderId::from("CANCEL-ACK-RACE");
        let venue = VenueOrderId::from("123");
        let first = enqueue_cancel(&client, instrument_id, id, venue, 41);
        let old = client.dispatch.pending_cancel_token(&id, 0, 41).unwrap();
        let second = UUID4::new();
        let pending = enqueue_cancel_pending(&client, instrument_id, id, venue, 42, second);

        assert_eq!(
            client.dispatch.pending_cancel_identity(&id),
            Some((first, (0, 41)))
        );
        assert!(!old.is_cancelled());

        let acked = handle_send_tx_ack_for_connection(
            &client.dispatch,
            None,
            0,
            200,
            Some(&pending.tx_hash),
        )
        .unwrap();
        let current = client.dispatch.pending_cancel_token(&id, 0, 42).unwrap();
        promote_cancel_submission(&client.dispatch, &pending);
        handle_send_tx_ack_for_connection(&client.dispatch, None, 0, 200, Some("hash29")).unwrap();

        assert_eq!(acked.nonce, 42);
        assert_eq!(
            client.dispatch.pending_cancel_identity(&id),
            Some((second, (0, 42)))
        );
        assert!(old.is_cancelled());
        assert!(!current.is_cancelled());
        assert_eq!(client.dispatch.pending_sendtx_len(), 0);
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn cancel_rejection_before_send_continuation_preserves_previous_probe() {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let id = ClientOrderId::from("CANCEL-REJECTION-RACE");
        let venue = VenueOrderId::from("123");
        let first = enqueue_cancel(&client, instrument_id, id, venue, 41);
        let token = client.dispatch.pending_cancel_token(&id, 0, 41).unwrap();
        let second = UUID4::new();
        let pending = enqueue_cancel_pending(&client, instrument_id, id, venue, 42, second);
        handle_send_tx_rejection_for_connection(
            &client.dispatch,
            &client.emitter,
            None,
            0,
            UnixNanos::default(),
            SendTxRejectionSource::Ack,
            Some(21727),
            "later cancel failed",
            Some(&pending.tx_hash),
        );
        promote_cancel_submission(&client.dispatch, &pending);

        let OrderEventAny::CancelRejected(event) = recv_order_event(&mut rx).await else {
            panic!("Expected venue rejection");
        };

        assert_eq!(event.causation_id, Some(second));
        assert_eq!(event.client_order_id, id);
        assert_eq!(event.venue_order_id, Some(venue));
        assert_eq!(event.reason, "LIGHTER_21727: later cancel failed");
        assert_eq!(
            client.dispatch.pending_cancel_identity(&id),
            Some((first, (0, 41)))
        );
        assert!(!token.is_cancelled());
        assert_eq!(client.dispatch.pending_sendtx_len(), 1);
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    #[case::pending(PendingOrderAction::Cancel, true)]
    #[case::unmarked(PendingOrderAction::CancelUnmarked, false)]
    #[tokio::test]
    async fn cancel_rejection_preserves_newer_nonce(
        #[case] action: PendingOrderAction,
        #[case] emit_cancel_rejected: bool,
    ) {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let id = ClientOrderId::from("CANCEL-NEWER");

        let cause = emit_cancel_rejected.then(UUID4::new);

        let pending = PendingSendTx {
            batch_id: Some("batch-old".to_string()),
            connection_epoch: 3,
            kind: PendingSendTxKind::Cancel {
                command_id: cause,
                emit_cancel_rejected,
                strategy_id: strategy_id(),
                instrument_id,
                client_order_id: id,
                venue_order_id: Some(VenueOrderId::from("123")),
            },
            submitted_at: UnixNanos::default(),
            expected_delay_ms: 0,
            nonce: 41,
            nonce_hold_until: Some(i64::MAX),
            nonce_allocation_id: 0,
            api_key_index: TEST_API_KEY_INDEX,
            tx_hash: "old-hash".to_string(),
        };

        client.dispatch.set_pending_order_action(id, action);
        client
            .dispatch
            .set_pending_cancel_nonce(&id, 3, 42, emit_cancel_rejected);
        reject_cancel_order(
            &client.dispatch,
            &client.emitter,
            &pending,
            &CommandFailure::venue_rejected("old failure"),
            UnixNanos::default(),
        );
        assert_eq!(client.dispatch.pending_cancel_nonce(&id), Some((3, 42)));
        assert_eq!(client.dispatch.pending_order_action(&id), Some(action));

        if let Some(cause) = cause {
            let event = recv_order_event(&mut rx).await;

            let OrderEventAny::CancelRejected(event) = event else {
                panic!("expected cancel rejection");
            };

            assert_eq!(event.causation_id, Some(cause));
            assert_eq!(event.client_order_id, id);
            assert_eq!(event.reason, "old failure");
        }

        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn handle_send_tx_rejection_cancel_emits_cancel_rejected() {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let client_order_id = ClientOrderId::from("REJECT-CANCEL");
        let venue_order_id = VenueOrderId::from("123");
        let nonce = client
            .dispatch
            .nonce_manager
            .allocate(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
            .unwrap();

        let cause = enqueue_cancel(
            &client,
            instrument_id,
            client_order_id,
            venue_order_id,
            nonce,
        );

        handle_send_tx_rejection(
            &client.dispatch,
            &client.emitter,
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(1_000_000_000),
            SendTxRejectionSource::Ack,
            Some(21727),
            "order is not cancelable",
            None,
        );

        let event = recv_order_event(&mut rx).await;
        match event {
            OrderEventAny::CancelRejected(e) => {
                assert_eq!(e.causation_id, Some(cause));
                assert_eq!(e.client_order_id, client_order_id);
                assert_eq!(e.instrument_id, instrument_id);
                assert_eq!(e.venue_order_id, Some(venue_order_id));
                assert_eq!(e.reason, "LIGHTER_21727: order is not cancelable",);
            }
            other => panic!("expected CancelRejected, was {other:?}"),
        }

        assert_eq!(
            client.dispatch.pending_cancel_identity(&client_order_id),
            None
        );
        assert_eq!(client.dispatch.pending_sendtx_len(), 0);
        assert_nonce_reusable(&client.dispatch);
    }

    #[tokio::test]
    async fn handle_send_tx_rejection_modify_emits_modify_rejected() {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let client_order_id = ClientOrderId::from("REJECT-MODIFY");
        let venue_order_id = VenueOrderId::from("456");
        let nonce = client
            .dispatch
            .nonce_manager
            .allocate(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
            .unwrap();

        enqueue_modify(
            &client,
            instrument_id,
            client_order_id,
            venue_order_id,
            nonce,
        );

        handle_send_tx_rejection(
            &client.dispatch,
            &client.emitter,
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(1_000_000_000),
            SendTxRejectionSource::Ack,
            Some(21702),
            "modify rejected by venue",
            None,
        );

        let event = recv_order_event(&mut rx).await;
        match event {
            OrderEventAny::ModifyRejected(e) => {
                assert_eq!(e.client_order_id, client_order_id);
                assert_eq!(e.instrument_id, instrument_id);
                assert_eq!(e.venue_order_id, Some(venue_order_id));
                assert_eq!(e.reason, "LIGHTER_21702: modify rejected by venue",);
            }
            other => panic!("expected ModifyRejected, was {other:?}"),
        }

        assert_eq!(client.dispatch.pending_sendtx_len(), 0);
        assert_nonce_reusable(&client.dispatch);
    }

    #[rstest]
    #[case::newer_modify(PendingOrderAction::Modify)]
    #[case::newer_cancel(PendingOrderAction::Cancel)]
    fn handle_send_tx_rejection_preserves_superseding_modify_action(
        #[case] action: PendingOrderAction,
    ) {
        let (client, cache, mut rx) = create_execution_client();
        let instrument = register_test_instrument(&client, &cache);
        let id = ClientOrderId::from("REJECT-MODIFY-SUPERSEDED");
        let venue = VenueOrderId::from("456");
        let allocation = client
            .dispatch
            .nonce_manager
            .allocate(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
            .unwrap();
        let nonce = allocation.nonce;
        enqueue_modify(&client, instrument, id, venue, allocation);
        let current_nonce = client
            .dispatch
            .nonce_manager
            .next_nonce(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
            .unwrap();

        let pending = client
            .dispatch
            .pending_sendtx
            .lock()
            .front()
            .unwrap()
            .clone();

        let PendingSendTxKind::Modify {
            command_id: cause, ..
        } = pending.kind
        else {
            unreachable!()
        };

        assert!(client.dispatch.clear_pending_modify_if_nonce(&id, 0, nonce));

        if action == PendingOrderAction::Modify {
            enqueue_modify(&client, instrument, id, venue, current_nonce);
        } else {
            client.dispatch.set_pending_order_action(id, action);
            client
                .dispatch
                .set_pending_cancel_nonce(&id, 0, current_nonce, true);
        }

        handle_send_tx_rejection(
            &client.dispatch,
            &client.emitter,
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(1_000_000_000),
            SendTxRejectionSource::Ack,
            Some(21702),
            "older modify rejected by venue",
            Some(&format!("hash{nonce:02x}")),
        );

        let ExecutionEvent::Order(OrderEventAny::ModifyRejected(event)) = rx.try_recv().unwrap()
        else {
            panic!("expected older command rejection");
        };

        assert_eq!(event.client_order_id, id);
        assert_eq!(
            event.reason,
            "LIGHTER_21702: older modify rejected by venue"
        );
        assert_eq!(event.causation_id, Some(cause));
        assert!(rx.try_recv().is_err());
        assert_eq!(client.dispatch.pending_order_action(&id), Some(action));
        assert_eq!(
            client.dispatch.pending_modify_nonce(&id),
            (action == PendingOrderAction::Modify).then_some((0, current_nonce))
        );
        assert_eq!(
            client.dispatch.pending_cancel_nonce(&id),
            (action == PendingOrderAction::Cancel).then_some((0, current_nonce))
        );
        assert_eq!(
            client.dispatch.pending_sendtx_len(),
            usize::from(action == PendingOrderAction::Modify)
        );
        assert_eq!(
            client
                .dispatch
                .nonce_manager
                .next_nonce(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
                .unwrap(),
            current_nonce + 1
        );
    }

    #[tokio::test]
    async fn handle_send_tx_rejection_hash_match_attributes_past_the_head() {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let order_a = test_limit_order(&mut factory, instrument_id, "REJECT-HASH-A");
        let order_b = test_limit_order(&mut factory, instrument_id, "REJECT-HASH-B");
        enqueue_create(&client, &order_a, 10);
        enqueue_create(&client, &order_b, 11);

        // A desynced or out-of-order rejection for B must not consume A.
        handle_send_tx_rejection(
            &client.dispatch,
            &client.emitter,
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(1_000_000_000),
            SendTxRejectionSource::Ack,
            Some(21702),
            "invalid price",
            Some("hash0b"),
        );

        let event = recv_order_event(&mut rx).await;
        match event {
            OrderEventAny::Rejected(e) => {
                assert_eq!(e.client_order_id, order_b.client_order_id());
            }
            other => panic!("expected Rejected, was {other:?}"),
        }

        assert_eq!(client.dispatch.pending_sendtx_len(), 1, "A must survive");
        let head = client.dispatch.pop_pending_sendtx_head().unwrap();
        match head.kind {
            PendingSendTxKind::Create { order, .. } => {
                assert_eq!(order.client_order_id(), order_a.client_order_id());
            }
            _ => panic!("expected Create kind"),
        }
    }

    #[tokio::test]
    async fn handle_send_tx_rejection_unmatched_hash_pops_nothing() {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let order = test_limit_order(&mut factory, instrument_id, "REJECT-UNMATCHED");
        enqueue_create(&client, &order, 10);

        handle_send_tx_rejection(
            &client.dispatch,
            &client.emitter,
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(1_000_000_000),
            SendTxRejectionSource::Ack,
            Some(21702),
            "invalid price",
            Some("0xbeef"),
        );

        assert_eq!(
            client.dispatch.pending_sendtx_len(),
            1,
            "an echoed hash with no matching entry must not pop the head",
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), rx.recv())
                .await
                .is_err(),
            "unmatched rejection must not emit an event",
        );
    }

    #[tokio::test]
    async fn handle_send_tx_rejection_bare_error_within_window_attributes() {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let order = test_limit_order(&mut factory, instrument_id, "BARE-IN");
        enqueue_create(&client, &order, 50);

        let within_window = UnixNanos::from(1_000_000_000 + 500 * 1_000_000);
        handle_send_tx_rejection(
            &client.dispatch,
            &client.emitter,
            Some(TEST_ACCOUNT_INDEX_I64),
            within_window,
            SendTxRejectionSource::BareError,
            Some(21149),
            "integrator is not approved",
            None,
        );

        let event = recv_order_event(&mut rx).await;
        assert!(matches!(event, OrderEventAny::Rejected(_)));
        assert_eq!(client.dispatch.pending_sendtx_len(), 0);
    }

    #[tokio::test]
    async fn handle_send_tx_rejection_bare_error_outside_window_skips() {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let order = test_limit_order(&mut factory, instrument_id, "BARE-OUT");
        enqueue_create(&client, &order, 60);

        let outside_window = UnixNanos::from(1_000_000_000 + 2_000 * 1_000_000);
        handle_send_tx_rejection(
            &client.dispatch,
            &client.emitter,
            Some(TEST_ACCOUNT_INDEX_I64),
            outside_window,
            SendTxRejectionSource::BareError,
            Some(99),
            "late error",
            None,
        );

        assert_eq!(
            client.dispatch.pending_sendtx_len(),
            1,
            "head must remain queued past the 1s attribution window",
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), rx.recv())
                .await
                .is_err(),
            "no event must be emitted outside the window",
        );
    }

    #[tokio::test]
    async fn handle_send_tx_rejection_bare_error_with_multiple_pending_skips() {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let order_a = test_limit_order(&mut factory, instrument_id, "BARE-MULTI-A");
        let order_b = test_limit_order(&mut factory, instrument_id, "BARE-MULTI-B");
        enqueue_create(&client, &order_a, 70);
        enqueue_create(&client, &order_b, 71);

        handle_send_tx_rejection(
            &client.dispatch,
            &client.emitter,
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(1_000_000_000 + 500 * 1_000_000),
            SendTxRejectionSource::BareError,
            Some(21149),
            "integrator is not approved",
            None,
        );

        assert_eq!(client.dispatch.pending_sendtx_len(), 2);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), rx.recv())
                .await
                .is_err(),
            "a bare error cannot be attributed with multiple transactions pending",
        );
    }

    #[tokio::test]
    async fn handle_send_tx_rejection_other_kind_rolls_back_latest_nonce() {
        let (client, _cache, _rx) = create_execution_client();
        let nonce = client
            .dispatch
            .nonce_manager
            .allocate(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
            .unwrap();
        enqueue_other(&client, nonce);

        let needs_resync = handle_send_tx_rejection(
            &client.dispatch,
            &client.emitter,
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(1_000_000_000),
            SendTxRejectionSource::Ack,
            Some(23000),
            "Too Many Requests",
            None,
        );

        assert!(!needs_resync, "rate-limit rejection must not force resync");
        assert_nonce_reusable(&client.dispatch);
    }

    #[rstest]
    #[case::replacement_reserved(false)]
    #[case::replacement_enqueued(true)]
    fn old_rejection_does_not_rollback_reused_nonce(#[case] replacement_enqueued: bool) {
        let (client, _cache, _rx) = create_execution_client();
        let credential = client.credential.as_ref().unwrap();
        let original = client.build_tx_context(credential).unwrap();
        let nonce = original.context.nonce;
        enqueue_other(&client, original.send_reservation.allocation);
        drop(original);

        client
            .dispatch
            .nonce_manager
            .refresh(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX, nonce);
        let replacement = client.build_tx_context(credential).unwrap();
        assert_eq!(replacement.context.nonce, nonce);

        if replacement_enqueued {
            client.dispatch.enqueue_pending_sendtx(PendingSendTx {
                batch_id: None,
                connection_epoch: 0,
                kind: PendingSendTxKind::Other,
                submitted_at: UnixNanos::from(1_000_000_001),
                expected_delay_ms: 0,
                nonce,
                nonce_hold_until: Some(i64::MAX),
                nonce_allocation_id: replacement.send_reservation.allocation.id,
                api_key_index: TEST_API_KEY_INDEX,
                tx_hash: "replacement-hash".to_string(),
            });

            drop(replacement);
        }

        let resync = handle_send_tx_rejection(
            &client.dispatch,
            &client.emitter,
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(1_000_000_001),
            SendTxRejectionSource::Ack,
            Some(23000),
            "Too Many Requests",
            Some(&format!("hash{nonce:02x}")),
        );

        assert!(!resync);
        assert_eq!(
            client.dispatch.pending_sendtx_len(),
            usize::from(replacement_enqueued),
        );
        assert_eq!(
            client
                .dispatch
                .nonce_manager
                .next_nonce(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
                .unwrap(),
            nonce + 1,
        );
    }

    #[rstest]
    #[case::reservation_still_held(false)]
    #[case::older_transaction_pending(true)]
    fn current_rejection_releases_nonce(#[case] older_pending: bool) {
        let (client, _cache, _rx) = create_execution_client();
        let credential = client.credential.as_ref().unwrap();
        let nonce = TEST_NEXT_NONCE;

        if older_pending {
            let original = client.build_tx_context(credential).unwrap();
            enqueue_other(&client, original.send_reservation.allocation);
            drop(original);
            client.dispatch.nonce_manager.refresh(
                TEST_ACCOUNT_INDEX_I64,
                TEST_API_KEY_INDEX,
                nonce,
            );
        }

        let current = client.build_tx_context(credential).unwrap();
        assert_eq!(current.context.nonce, nonce);
        client.dispatch.enqueue_pending_sendtx(PendingSendTx {
            batch_id: None,
            connection_epoch: 0,
            kind: PendingSendTxKind::Other,
            submitted_at: UnixNanos::from(1_000_000_001),
            expected_delay_ms: 0,
            nonce,
            nonce_hold_until: Some(i64::MAX),
            nonce_allocation_id: current.send_reservation.allocation.id,
            api_key_index: TEST_API_KEY_INDEX,
            tx_hash: "current-hash".to_string(),
        });

        if older_pending {
            drop(current);
        }

        let resync = handle_send_tx_rejection(
            &client.dispatch,
            &client.emitter,
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(1_000_000_001),
            SendTxRejectionSource::Ack,
            Some(23000),
            "Too Many Requests",
            Some("current-hash"),
        );

        assert!(!resync);
        assert_eq!(
            client.dispatch.pending_sendtx_len(),
            usize::from(older_pending)
        );
        assert_nonce_reusable(&client.dispatch);
    }

    #[tokio::test]
    async fn handle_send_tx_rejection_other_kind_skips_rollback_with_newer_issuance() {
        let (client, _cache, _rx) = create_execution_client();
        let rejected_nonce = client
            .dispatch
            .nonce_manager
            .allocate(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
            .unwrap();
        let newer_nonce = client
            .dispatch
            .nonce_manager
            .next_nonce(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
            .unwrap();
        enqueue_other(&client, rejected_nonce);

        handle_send_tx_rejection(
            &client.dispatch,
            &client.emitter,
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(1_000_000_000),
            SendTxRejectionSource::Ack,
            Some(23000),
            "Too Many Requests",
            None,
        );

        assert_eq!(
            client
                .dispatch
                .nonce_manager
                .last_issued(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX),
            Some(newer_nonce),
            "non-latest rejection must leave last_issued alone",
        );
    }

    #[tokio::test]
    async fn handle_send_tx_rejection_invalid_nonce_signals_resync() {
        let (client, _cache, _rx) = create_execution_client();

        enqueue_other(&client, 70);
        let attributed = handle_send_tx_rejection(
            &client.dispatch,
            &client.emitter,
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(1_000_000_000),
            SendTxRejectionSource::Ack,
            Some(LIGHTER_ERROR_CODE_INVALID_NONCE),
            "invalid nonce",
            None,
        );
        assert!(attributed, "attributed invalid nonce must signal resync");

        let unattributed = handle_send_tx_rejection(
            &client.dispatch,
            &client.emitter,
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(1_000_000_000),
            SendTxRejectionSource::Ack,
            Some(LIGHTER_ERROR_CODE_INVALID_NONCE),
            "invalid nonce",
            None,
        );
        assert!(
            unattributed,
            "unattributed invalid nonce must still signal resync",
        );

        enqueue_other(&client, 71);
        let other_code = handle_send_tx_rejection(
            &client.dispatch,
            &client.emitter,
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(1_000_000_000),
            SendTxRejectionSource::Ack,
            Some(21702),
            "invalid price",
            None,
        );
        assert!(!other_code, "other rejection codes must not force resync");
    }

    #[tokio::test]
    async fn handle_send_tx_rejection_other_kind_logs_and_skips_emit() {
        let (client, _cache, mut rx) = create_execution_client();
        enqueue_other(&client, 70);

        handle_send_tx_rejection(
            &client.dispatch,
            &client.emitter,
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(1_000_000_000),
            SendTxRejectionSource::Ack,
            Some(21727),
            "invalid client order index",
            None,
        );

        assert_eq!(client.dispatch.pending_sendtx_len(), 0, "Other head pops");
        assert!(
            tokio::time::timeout(Duration::from_millis(50), rx.recv())
                .await
                .is_err(),
            "Other-kind rejection must not emit OrderRejected",
        );
    }

    #[tokio::test]
    async fn handle_send_tx_rejection_empty_queue_logs_warn() {
        let (client, _cache, mut rx) = create_execution_client();

        handle_send_tx_rejection(
            &client.dispatch,
            &client.emitter,
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(1_000_000_000),
            SendTxRejectionSource::Ack,
            Some(1),
            "no pending",
            None,
        );

        assert_eq!(client.dispatch.pending_sendtx_len(), 0);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), rx.recv())
                .await
                .is_err(),
        );
    }

    #[tokio::test]
    async fn acknowledged_cancel_records_working_child_fill() {
        let (mut client, mut rig, mut frame, _) = child_report_replay(true);
        frame.filled_base_amount = Decimal::new(10, 4);
        frame.filled_quote_amount = frame.filled_base_amount * frame.price;
        frame.remaining_base_amount = frame.initial_base_amount - frame.filled_base_amount;
        let venue = VenueOrderId::new(&frame.order_id);
        let server = serve_child_order(&mut client, frame).await;
        assert_acked_child_cancel_deferred(&client, &rig, venue).await;
        assert!(client.dispatch.order_events.lock()[&rig.cloid].child_recovery_has_fills());
        assert!(drain_events(&mut rig.rx).is_empty());
        server.abort();
    }

    #[rstest]
    fn acknowledged_modify_rejects_a_different_child_identity() {
        let (client, mut rig, mut frame, _) = child_report_replay(true);
        frame.order_index += 1;
        frame.order_id = frame.order_index.to_string();
        amend_child_report(&mut frame);
        let venue = VenueOrderId::new(&frame.order_id);
        enqueue_modify(&client, rig.instrument_id, rig.cloid, venue, 13);
        let pending = client.dispatch.pop_pending_sendtx_head().unwrap();
        let error =
            confirm_modify_order(&pending, &acked_probe_context(&client), &frame).unwrap_err();
        assert_eq!(
            error.to_string(),
            "Lighter child modify confirmation ownership mismatch"
        );
        assert_eq!(
            client.dispatch.pending_modify_nonce(&rig.cloid),
            Some((0, 13))
        );
        assert!(!client.dispatch.order_events.lock().contains_key(&rig.cloid));
        assert!(drain_events(&mut rig.rx).is_empty());
    }

    #[tokio::test]
    async fn acknowledged_modify_uses_cached_venue_for_an_unbound_child() {
        let (mut client, mut rig, mut frame, cache) = child_report_replay(false);
        client.dispatch = WsDispatchState::new();
        let order = client.core.cache().order_owned(&rig.cloid).unwrap();
        let venue = order.venue_order_id().unwrap();
        let index = client.dispatch.register_create_identity(&order).unwrap();
        assert_eq!(client.dispatch.lookup_venue_order_id(&rig.cloid), None);
        assert!(client.dispatch.seeded_child_order(&rig.cloid).is_none());

        let command = child_modify_command(&rig, Some(venue));
        let plan = client.prepare_modify_order_plan(&command).unwrap();
        let mut other = command;
        other.venue_order_id = Some(VenueOrderId::new((frame.order_index + 1).to_string()));
        assert_eq!(
            client
                .prepare_modify_order_plan(&other)
                .err()
                .unwrap()
                .to_string(),
            "Lighter modify does not match the known child order",
        );
        assert_eq!(plan.venue_order_id, Some(venue));

        frame.client_order_index = index;
        frame.client_order_id = index.to_string();
        amend_child_report(&mut frame);
        let mut trade = dispatcher_test_trade(&rig, true);
        trade.bid_id = frame.order_index;
        trade.bid_id_str = Some(frame.order_id.clone());
        trade.bid_client_id = index;
        trade.bid_client_id_str = Some(index.to_string());
        trade.size = frame.filled_base_amount;
        trade.usd_amount = trade.size * trade.price;
        let trade_id = parse_lighter_trade_id(&trade).unwrap();
        enqueue_modify(&client, rig.instrument_id, rig.cloid, venue, 13);
        let pending = client.dispatch.pop_pending_sendtx_head().unwrap();

        let fill = reconciliation_fill_report(rig.instrument_id, index, venue, trade_id.as_str());
        assert_modify_fill_withheld(&client, &rig, fill);

        {
            let events = client.dispatch.order_events.lock();
            let deferred = &events[&rig.cloid];
            assert!(deferred.fills.is_empty());
            assert!(deferred.child_fill_evidence_pending(Decimal::ZERO, |id| *id != trade_id));
        }

        let mut confirmation = acked_probe_context(&client);
        confirmation.cancellation_token = CancellationToken::new();
        confirmation.cancellation_token.cancel();
        let mut unfilled = child_recovery_zero_fill_row(frame.clone());
        unfilled.remaining_base_amount = unfilled.initial_base_amount;
        confirm_modify_order(&pending, &confirmation, &unfilled).unwrap();
        assert_eq!(client.dispatch.pending_modify_nonce(&rig.cloid), None);
        assert!(client.dispatch.order_events.lock()[&rig.cloid].child_recovery_has_fills());
        let events = drain_events(&mut rig.rx);

        let [ExecutionEvent::Order(OrderEventAny::Updated(updated))] = events.as_slice() else {
            panic!("expected a single amendment, received {events:?}");
        };

        assert_eq!(updated.client_order_id, rig.cloid);
        assert_eq!(updated.venue_order_id, Some(venue));
        assert_eq!(updated.quantity, Quantity::from("0.2000"));
        assert_eq!(updated.price, Some(Price::from("2362.00")));

        cache
            .borrow_mut()
            .update_order(&OrderEventAny::Updated(updated.clone()))
            .unwrap();
        assert!(order_shape_pending(
            &client.core,
            &client.dispatch,
            &rig.cloid
        ));
        let mut stale = child_recovery_zero_fill_row(frame.clone());
        stale.status = LighterOrderStatus::Canceled;
        let stale = parse_http_order_to_report(
            &stale,
            &client.registry,
            account_id(),
            UnixNanos::from(5),
            &client.dispatch,
        )
        .unwrap();
        let stale = client.dispatch.translate_order_cloid(stale);
        assert_eq!(stale.client_order_id, Some(rig.cloid));
        assert!(
            prepare_collected_order_report(&client.core, &client.dispatch, stale, None).is_none()
        );

        frame.status = LighterOrderStatus::Canceled;
        frame.remaining_base_amount = Decimal::ZERO;
        let hits = Arc::new(AtomicUsize::new(0));
        let routes =
            child_recovery_routes(frame, trade, ChildFillEvidence::StaleCancel, hits.clone());
        let server = serve_child_reports(&mut client, routes).await;
        let recovery = acked_probe_context(&client);
        assert!(!recover_child_order(rig.cloid, 0, &recovery).await.unwrap());
        assert_eq!(hits.load(Ordering::Relaxed), 1);
        assert!(drain_events(&mut rig.rx).is_empty());
        assert!(recover_child_order(rig.cloid, 0, &recovery).await.unwrap());
        assert_eq!(hits.load(Ordering::Relaxed), 2);
        let events = drain_events(&mut rig.rx);

        let settlements: Vec<_> = events
            .iter()
            .filter(|event| {
                matches!(
                    event,
                    ExecutionEvent::Order(OrderEventAny::Filled(_))
                        | ExecutionEvent::Report(ExecutionReport::OrderWithFills(_, _))
                )
            })
            .collect();

        let [
            ExecutionEvent::Order(OrderEventAny::Filled(fill)),
            ExecutionEvent::Report(ExecutionReport::OrderWithFills(report, fills)),
        ] = settlements.as_slice()
        else {
            panic!("expected the fill before the terminal report, received {events:?}");
        };

        assert_eq!(fill.client_order_id, rig.cloid);
        assert_eq!(fill.trade_id, trade_id);
        assert_eq!(fill.last_qty, Quantity::from("0.0010"));
        assert_eq!(report.client_order_id, Some(rig.cloid));
        assert_eq!(report.order_status, OrderStatus::Canceled);
        assert_eq!(report.filled_qty, Quantity::from("0.0010"));
        assert!(fills.is_empty());
        server.abort();
    }

    #[rstest]
    fn child_modify_confirmation_rejects_a_new_binding_to_another_venue_order() {
        let (client, mut rig, mut frame, _) = child_report_replay(false);
        let order = client.core.cache().order_owned(&rig.cloid).unwrap();
        let target = order.venue_order_id().unwrap();
        let index = client.dispatch.register_create_identity(&order).unwrap();
        client.dispatch.mark_order_submission(&rig.cloid, 11);
        enqueue_modify(&client, rig.instrument_id, rig.cloid, target, 13);
        let pending = client.dispatch.pop_pending_sendtx_head().unwrap();
        frame.client_order_index = index;
        frame.client_order_id = index.to_string();
        frame.order_index += 1;
        frame.order_id = frame.order_index.to_string();
        let other = VenueOrderId::new(&frame.order_id);
        assert_eq!(
            client
                .dispatch
                .resolve_live_trade_cloid(&frame.client_order_id, other),
            Some(rig.cloid),
        );
        let fill = reconciliation_fill_report(rig.instrument_id, index, target, "UNMATCHED-FILL");
        assert_modify_fill_withheld(&client, &rig, fill);
        assert!(!client.dispatch.order_events.lock().contains_key(&rig.cloid));
        amend_child_report(&mut frame);

        let error =
            confirm_modify_order(&pending, &acked_probe_context(&client), &frame).unwrap_err();
        assert_eq!(
            error.to_string(),
            "Lighter child modify confirmation ownership mismatch"
        );
        assert_eq!(
            client.dispatch.pending_modify_nonce(&rig.cloid),
            Some((0, 13))
        );
        assert!(drain_events(&mut rig.rx).is_empty());
    }

    #[rstest]
    fn rejected_child_modify_keeps_the_verified_venue_binding_for_recovery() {
        let (client, mut rig, frame, _) = child_report_replay(false);
        let order = client.core.cache().order_owned(&rig.cloid).unwrap();
        let target = order.venue_order_id().unwrap();
        let index = client.dispatch.register_create_identity(&order).unwrap();
        let plan = client
            .prepare_modify_order_plan(&child_modify_command(&rig, Some(target)))
            .unwrap();
        let identity = client.dispatch.order_identity(&rig.cloid).unwrap();
        assert_eq!(identity.venue_order_id(), None);
        bind_modify_target(&client.dispatch, &plan).unwrap();
        enqueue_modify(&client, rig.instrument_id, rig.cloid, target, 13);
        let pending = client.dispatch.pop_pending_sendtx_head().unwrap();
        let fill =
            reconciliation_fill_report(rig.instrument_id, index, target, "REJECTED-MODIFY-FILL");
        let trade_id = fill.trade_id;
        assert_modify_fill_withheld(&client, &rig, fill);

        reject_modify_order(
            &client.dispatch,
            &client.emitter,
            &pending,
            &CommandFailure::VenueRejected("modify rejected".to_string()),
            UnixNanos::from(5),
            true,
        );

        assert_eq!(client.dispatch.pending_modify_nonce(&rig.cloid), None);
        assert_eq!(
            identity.venue_order_id(),
            Some(VenueOrderId::new(&frame.order_id))
        );
        assert_eq!(
            client.dispatch.order_events.lock()[&rig.cloid].fills[0].trade_id,
            trade_id
        );
        let events = drain_events(&mut rig.rx);

        let [ExecutionEvent::Order(OrderEventAny::ModifyRejected(rejected))] = events.as_slice()
        else {
            panic!("expected one rejected modify, received {events:?}");
        };

        assert_eq!(rejected.client_order_id, rig.cloid);
        assert_eq!(rejected.venue_order_id, Some(target));
    }

    fn assert_modify_fill_withheld(
        client: &LighterExecutionClient,
        rig: &DispatcherRig,
        fill: FillReport,
    ) {
        let sweep = filter_fill_reports(
            &client.core,
            &client.dispatch,
            FillSweep {
                reports: vec![fill],
                trade_metadata: AHashMap::new(),
                covers_window: true,
                oldest_served: None,
                withheld_instruments: AHashSet::new(),
            },
        );

        assert!(sweep.reports.is_empty());
        assert!(!sweep.covers_window);
        assert_eq!(
            sweep.withheld_instruments,
            AHashSet::from_iter([rig.instrument_id])
        );
    }

    fn amend_child_report(frame: &mut LighterOrder) {
        frame.initial_base_amount = Decimal::new(2000, 4);
        frame.filled_base_amount = Decimal::new(10, 4);
        frame.price = Decimal::new(236_200, 2);
        frame.filled_quote_amount = frame.filled_base_amount * frame.price;
        frame.remaining_base_amount = frame.initial_base_amount - frame.filled_base_amount;
    }

    #[tokio::test]
    async fn test_resolve_acked_action_releases_delayed_cancel_hold_on_failure_and_preserves_on_unrelated_fill()
     {
        let now_ms = 1_797_485_000_000_i64;
        let (client, instrument, _cache, mut rx) = binary_option_test_client(
            LighterMarketStatus::Active,
            false,
            1_797_482_700_000,
            1_797_490_800_000,
            now_ms as u64,
            "1000.000000",
            Some(2_000),
        );
        let credential = client.credential.as_ref().unwrap();
        let probe_ctx = client
            .fanout_dispatch_context(credential)
            .unwrap()
            .probe_context();

        // Case A: Definitive cancel failure via resolve_acked_action releases delayed nonce hold
        let cloid_a = ClientOrderId::from("BO-CXL-FAIL-A");
        let cmd_a = UUID4::new();
        client
            .dispatch
            .register_cancel_command(cloid_a, cmd_a, true);
        assert!(
            client
                .dispatch
                .promote_pending_cancel(&cloid_a, cmd_a, 0, TEST_NEXT_NONCE, true,)
        );

        let pending_a = PendingSendTx {
            connection_epoch: 0,
            api_key_index: TEST_API_KEY_INDEX,
            nonce: TEST_NEXT_NONCE,
            nonce_allocation_id: 0,
            tx_hash: "cancel-fail-hash-a".to_string(),
            submitted_at: UnixNanos::from_millis(now_ms as u64),
            nonce_hold_until: Some(now_ms + DEFAULT_TX_EXPIRY_MS),
            expected_delay_ms: 2_000,
            batch_id: None,
            kind: PendingSendTxKind::Cancel {
                command_id: Some(cmd_a),
                strategy_id: strategy_id(),
                instrument_id: instrument.id(),
                client_order_id: cloid_a,
                venue_order_id: Some(VenueOrderId::from("70001")),
                emit_cancel_rejected: true,
            },
        };

        client.dispatch.enqueue_pending_sendtx(pending_a.clone());
        client
            .dispatch
            .ack_pending_sendtx_with_delay(
                Some(TEST_ACCOUNT_INDEX_I64),
                0,
                Some("cancel-fail-hash-a"),
                Some(now_ms + 2_000),
                UnixNanos::from_millis(now_ms as u64),
                MAX_TAKER_DELAY_MS,
            )
            .unwrap();
        assert!(client.dispatch.has_active_delayed_nonce_hold(
            TEST_API_KEY_INDEX,
            TEST_NEXT_NONCE,
            now_ms,
        ));

        let failed_tx: LighterTx = serde_json::from_value(serde_json::json!({
            "code": 200,
            "hash": "cancel-fail-hash-a",
            "type": LighterTxType::CancelOrder as u8,
            "info": "{}",
            "event_info": serde_json::json!({"ae": "order not found"}).to_string(),
            "status": LighterTxStatus::Failed as u8,
            "account_index": TEST_ACCOUNT_INDEX_I64,
            "api_key_index": TEST_API_KEY_INDEX,
            "nonce": TEST_NEXT_NONCE,
        }))
        .unwrap();

        let resolved = resolve_acked_action(&pending_a, &probe_ctx, failed_tx)
            .await
            .unwrap();
        assert!(resolved);
        assert!(
            !client.dispatch.has_active_delayed_nonce_hold(
                TEST_API_KEY_INDEX,
                TEST_NEXT_NONCE,
                now_ms,
            ),
            "definitive cancel failure must release delayed nonce hold"
        );
        assert!(matches!(
            rx.try_recv(),
            Ok(ExecutionEvent::Order(OrderEventAny::CancelRejected(ev)))
                if ev.client_order_id == cloid_a
        ));

        // Case B: Unrelated fill clears pending_cancels, but delayed nonce hold stays until tx finality
        let cloid_b = ClientOrderId::from("BO-CXL-FILL-B");
        let cmd_b = UUID4::new();
        client
            .dispatch
            .register_cancel_command(cloid_b, cmd_b, true);
        assert!(client.dispatch.promote_pending_cancel(
            &cloid_b,
            cmd_b,
            0,
            TEST_NEXT_NONCE + 1,
            true,
        ));

        let pending_b = PendingSendTx {
            connection_epoch: 0,
            api_key_index: TEST_API_KEY_INDEX,
            nonce: TEST_NEXT_NONCE + 1,
            nonce_allocation_id: 0,
            tx_hash: "cancel-fill-hash-b".to_string(),
            submitted_at: UnixNanos::from_millis(now_ms as u64),
            nonce_hold_until: Some(now_ms + DEFAULT_TX_EXPIRY_MS),
            expected_delay_ms: 2_000,
            batch_id: None,
            kind: PendingSendTxKind::Cancel {
                command_id: Some(cmd_b),
                strategy_id: strategy_id(),
                instrument_id: instrument.id(),
                client_order_id: cloid_b,
                venue_order_id: Some(VenueOrderId::from("70002")),
                emit_cancel_rejected: true,
            },
        };

        client.dispatch.enqueue_pending_sendtx(pending_b);
        client
            .dispatch
            .ack_pending_sendtx_with_delay(
                Some(TEST_ACCOUNT_INDEX_I64),
                0,
                Some("cancel-fill-hash-b"),
                Some(now_ms + 2_000),
                UnixNanos::from_millis(now_ms as u64),
                MAX_TAKER_DELAY_MS,
            )
            .unwrap();

        // Unrelated fill clears pending_cancels without resolving the cancel tx itself
        client
            .dispatch
            .clear_pending_cancel_if_command(&cloid_b, cmd_b);
        assert!(
            client.dispatch.has_active_delayed_nonce_hold(
                TEST_API_KEY_INDEX,
                TEST_NEXT_NONCE + 1,
                now_ms,
            ),
            "unrelated target-order fill must preserve delayed cancel nonce hold"
        );

        // Definitive terminal account_tx frame releases it
        let ws_tx: LighterWsTx = serde_json::from_value(serde_json::json!({
            "hash": "cancel-fill-hash-b",
            "status": LighterTxStatus::Failed as u8,
            "event_info": serde_json::json!({"ae": "order already filled"}).to_string(),
            "type": LighterTxType::CancelOrder as u8,
            "account_index": TEST_ACCOUNT_INDEX_I64,
            "api_key_index": TEST_API_KEY_INDEX,
            "nonce": TEST_NEXT_NONCE + 1,
        }))
        .unwrap();
        handle_account_tx(0, &[ws_tx], &probe_ctx);

        assert!(!client.dispatch.has_active_delayed_nonce_hold(
            TEST_API_KEY_INDEX,
            TEST_NEXT_NONCE + 1,
            now_ms,
        ));
    }

    #[rstest]
    fn test_failed_create_account_tx_preserves_delayed_create_recovery_across_reconnect() {
        let now_ms = 1_797_485_000_000_i64;
        let (client, instrument, _cache, _rx) = binary_option_test_client(
            LighterMarketStatus::Active,
            false,
            1_797_482_700_000,
            1_797_490_800_000,
            now_ms as u64,
            "1000.000000",
            Some(2_000),
        );
        let credential = client.credential.as_ref().unwrap();
        let probe_ctx = client
            .fanout_dispatch_context(credential)
            .unwrap()
            .probe_context();

        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("BO-CREATE-FAIL-RECON"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10.0000"))
            .price(Price::from("0.51"))
            .build();
        let client_order_index = client.dispatch.register_create_identity(&order).unwrap();

        let pending = PendingSendTx {
            connection_epoch: 0,
            api_key_index: TEST_API_KEY_INDEX,
            nonce: TEST_NEXT_NONCE,
            nonce_allocation_id: 0,
            tx_hash: "create-fail-hash".to_string(),
            submitted_at: UnixNanos::from_millis(now_ms as u64),
            nonce_hold_until: Some(now_ms + DEFAULT_TX_EXPIRY_MS),
            expected_delay_ms: 2_000,
            batch_id: None,
            kind: PendingSendTxKind::Create {
                command_id: None,
                order: Box::new(order),
                client_order_index,
            },
        };

        let _ = client.dispatch.enqueue_pending_sendtx_with_delay(
            TEST_ACCOUNT_INDEX_I64,
            pending,
            now_ms,
            2_000,
        );
        let _ = client.dispatch.ack_pending_sendtx_with_delay(
            Some(TEST_ACCOUNT_INDEX_I64),
            0,
            Some("create-fail-hash"),
            Some(now_ms + 2_000),
            UnixNanos::from_millis(now_ms as u64 + 10),
            MAX_TAKER_DELAY_MS,
        );

        // Failed create account_tx arrives before the order identity has resolved
        let ws_tx: LighterWsTx = serde_json::from_value(serde_json::json!({
            "hash": "create-fail-hash",
            "status": LighterTxStatus::Failed as u8,
            "event_info": serde_json::json!({"ae": "insufficient margin"}).to_string(),
            "type": LighterTxType::CreateOrder as u8,
            "account_index": TEST_ACCOUNT_INDEX_I64,
            "api_key_index": TEST_API_KEY_INDEX,
            "nonce": TEST_NEXT_NONCE,
        }))
        .unwrap();
        handle_account_tx(0, &[ws_tx], &probe_ctx);

        // Reconnect must still find the unresolved delayed create to spawn its recovery probe
        let to_probe = client
            .dispatch
            .take_acked_delayed_txs_to_probe(0, now_ms + 100);
        assert_eq!(to_probe.len(), 1);
        assert_eq!(to_probe[0].0.tx_hash, "create-fail-hash");
    }

    #[rstest]
    #[case::executed_cancel(LighterTxType::CancelOrder, LighterTxStatus::Executed, false)]
    #[case::failed_grouped_create(
        LighterTxType::CreateGroupedOrders,
        LighterTxStatus::Failed,
        true
    )]
    fn test_release_terminal_delayed_nonce_handles_executed_cancel_and_grouped_create(
        #[case] tx_type: LighterTxType,
        #[case] status: LighterTxStatus,
        #[case] expect_preserved_for_probe: bool,
    ) {
        let now_ms = 1_797_485_000_000_i64;
        let (client, instrument, _cache, _rx) = binary_option_test_client(
            LighterMarketStatus::Active,
            false,
            1_797_482_700_000,
            1_797_490_800_000,
            now_ms as u64,
            "1000.000000",
            Some(2_000),
        );
        let credential = client.credential.as_ref().unwrap();
        let probe_ctx = client
            .fanout_dispatch_context(credential)
            .unwrap()
            .probe_context();

        let tx_hash = format!("delayed-tx-{}-{}", tx_type as u8, status as u8);
        let nonce = client
            .dispatch
            .nonce_manager
            .next_nonce(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
            .unwrap();
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("BO-DELAYED-NONCE"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10.0000"))
            .price(Price::from("0.51"))
            .build();
        let client_order_index = client.dispatch.register_create_identity(&order).unwrap();

        let pending = PendingSendTx {
            connection_epoch: 0,
            api_key_index: TEST_API_KEY_INDEX,
            nonce,
            nonce_allocation_id: 0,
            tx_hash: tx_hash.clone(),
            submitted_at: UnixNanos::from_millis(now_ms as u64),
            nonce_hold_until: Some(now_ms + DEFAULT_TX_EXPIRY_MS),
            expected_delay_ms: 2_000,
            batch_id: None,
            kind: if tx_type == LighterTxType::CancelOrder {
                PendingSendTxKind::Cancel {
                    client_order_id: order.client_order_id(),
                    venue_order_id: Some(VenueOrderId::from("9001")),
                    strategy_id: order.strategy_id(),
                    instrument_id: instrument.id(),
                    command_id: Some(UUID4::new()),
                    emit_cancel_rejected: true,
                }
            } else {
                PendingSendTxKind::Create {
                    order: Box::new(order),
                    client_order_index,
                    command_id: None,
                }
            },
        };

        let _ = client.dispatch.enqueue_pending_sendtx_with_delay(
            TEST_ACCOUNT_INDEX_I64,
            pending,
            now_ms,
            2_000,
        );

        if expect_preserved_for_probe {
            let _ = client.dispatch.ack_pending_sendtx_with_delay(
                Some(TEST_ACCOUNT_INDEX_I64),
                0,
                Some(&tx_hash),
                Some(now_ms + 2_000),
                UnixNanos::from_millis(now_ms as u64 + 10),
                MAX_TAKER_DELAY_MS,
            );
        } else {
            assert_eq!(
                client.dispatch.tx_delayed_exec_until_ms(&tx_hash),
                Some(now_ms + 2_000),
            );
        }

        let ws_tx: LighterWsTx = serde_json::from_value(serde_json::json!({
            "hash": tx_hash,
            "status": status as u8,
            "event_info": "{}",
            "type": tx_type as u8,
            "account_index": TEST_ACCOUNT_INDEX_I64,
            "api_key_index": TEST_API_KEY_INDEX,
            "nonce": nonce,
        }))
        .unwrap();
        handle_account_tx(0, &[ws_tx], &probe_ctx);

        let to_probe = client
            .dispatch
            .take_acked_delayed_txs_to_probe(0, now_ms + 100);

        if expect_preserved_for_probe {
            assert_eq!(to_probe.len(), 1);
            assert_eq!(to_probe[0].0.tx_hash, tx_hash);
        } else {
            assert!(to_probe.is_empty());
            assert_eq!(client.dispatch.tx_delayed_exec_until_ms(&tx_hash), None);
            assert_eq!(
                client
                    .dispatch
                    .nonce_manager
                    .baseline(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX),
                Some(nonce),
            );
        }
    }

    #[rstest]
    fn test_terminal_cancel_evidence_before_late_ack_does_not_create_nonce_hold() {
        let now_ms = 1_797_485_000_000_i64;
        let (client, instrument, _cache, _rx) = binary_option_test_client(
            LighterMarketStatus::Active,
            false,
            1_797_482_700_000,
            1_797_490_800_000,
            now_ms as u64,
            "1000.000000",
            Some(2_000),
        );
        let credential = client.credential.as_ref().unwrap();
        let probe_ctx = client
            .fanout_dispatch_context(credential)
            .unwrap()
            .probe_context();

        let cloid = ClientOrderId::from("BO-CXL-PRE-ACK");
        let cmd_id = UUID4::new();

        let pending = PendingSendTx {
            connection_epoch: 0,
            api_key_index: TEST_API_KEY_INDEX,
            nonce: TEST_NEXT_NONCE,
            nonce_allocation_id: 0,
            tx_hash: "cancel-pre-ack-hash".to_string(),
            submitted_at: UnixNanos::from_millis(now_ms as u64),
            nonce_hold_until: Some(now_ms + DEFAULT_TX_EXPIRY_MS),
            expected_delay_ms: 2_000,
            batch_id: None,
            kind: PendingSendTxKind::Cancel {
                command_id: Some(cmd_id),
                strategy_id: strategy_id(),
                instrument_id: instrument.id(),
                client_order_id: cloid,
                venue_order_id: Some(VenueOrderId::from("70003")),
                emit_cancel_rejected: true,
            },
        };

        let _ = client.dispatch.enqueue_pending_sendtx_with_delay(
            TEST_ACCOUNT_INDEX_I64,
            pending,
            now_ms,
            2_000,
        );

        // Terminal failure arrives while the cancel is still in pending_sendtx (before SendTxAck)
        let ws_tx: LighterWsTx = serde_json::from_value(serde_json::json!({
            "hash": "cancel-pre-ack-hash",
            "status": LighterTxStatus::Failed as u8,
            "event_info": serde_json::json!({"ae": "order not found"}).to_string(),
            "type": LighterTxType::CancelOrder as u8,
            "account_index": TEST_ACCOUNT_INDEX_I64,
            "api_key_index": TEST_API_KEY_INDEX,
            "nonce": TEST_NEXT_NONCE,
        }))
        .unwrap();
        handle_account_tx(0, &[ws_tx], &probe_ctx);

        // Late admission ACK arrives afterward -> must NOT recreate a stale delayed nonce hold
        let _ = client.dispatch.ack_pending_sendtx_with_delay(
            Some(TEST_ACCOUNT_INDEX_I64),
            0,
            Some("cancel-pre-ack-hash"),
            Some(now_ms + 2_000),
            UnixNanos::from_millis(now_ms as u64 + 50),
            MAX_TAKER_DELAY_MS,
        );
        assert!(
            !client.dispatch.has_active_delayed_nonce_hold(
                TEST_API_KEY_INDEX,
                TEST_NEXT_NONCE,
                now_ms + 50,
            ),
            "late ACK after terminal failure must not recreate a delayed nonce hold"
        );
    }
}
