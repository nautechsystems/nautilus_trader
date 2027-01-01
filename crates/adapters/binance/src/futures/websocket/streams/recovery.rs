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

//! Listen key recovery for the Binance Futures user data stream.
//!
//! Handles listen key rotation, WebSocket reconnection, and open-order
//! reconciliation after a `listenKeyExpired` event or keepalive failure. A
//! single long-lived driver task consumes trigger signals from a channel and
//! serializes concurrent triggers through an internal lock.

use std::{sync::Arc, time::Duration};

use ahash::{AHashMap, AHashSet};
use anyhow::Context;
use dashmap::DashMap;
use futures_util::{FutureExt, StreamExt, future::join_all};
use nautilus_common::messages::ExecutionReport;
#[cfg(test)]
use nautilus_core::string::secret::REDACTED;
use nautilus_core::{UUID4, UnixNanos, string::secret::SecretString};
use nautilus_live::{
    SocketControlFactory,
    task::{TaskJoinOutcome, TaskSlot, finish_task},
};
use nautilus_model::{
    enums::{OrderSide, OrderStatus, OrderType},
    events::OrderUpdated,
    identifiers::{ClientOrderId, InstrumentId, PositionId, VenueOrderId},
    instruments::Instrument,
    reports::{FillReport, OrderStatusReport},
    types::Quantity,
};
use nautilus_network::websocket::TransportBackend;
use parking_lot::{Mutex, RwLock};
use tokio_util::sync::CancellationToken;

use super::{
    client::BinanceFuturesWebSocketClient,
    dispatch::{
        DispatchCtx, dispatch_order_update, dispatch_trade_lite, emit_order_qty_updated,
        make_venue_position_id, resolve_child_client_order_id, run_user_stream_dispatch,
        with_venue_position_id,
    },
    messages::{
        BinanceExecutionType, BinanceFuturesOrderUpdateMsg, BinanceFuturesTradeLiteMsg,
        BinanceFuturesWsStreamsMessage,
    },
    parse_exec::decode_order_client_id,
};
use crate::{
    common::{
        consts::{BINANCE_NAUTILUS_FUTURES_BROKER_ID, BINANCE_WS_HEARTBEAT_SECS},
        dispatch::{DEDUP_CAPACITY, OrderIdentity, OrderUpdate},
        encoder::decode_client_order_id,
        enums::{BinanceAlgoStatus, BinanceEnvironment, BinanceProductType},
        symbol::{format_binance_symbol, format_instrument_id},
        urls::get_futures_user_stream_url,
    },
    futures::{
        conversions::with_reduce_only_limit,
        execution::{
            FuturesReportClient, awaiting_algo_child, clear_fill_position_ids,
            create_algo_order_status_report_with_coverage, validate_algo_execution,
            validate_report_quantity,
        },
        http::{
            client::{BinanceFuturesAlgoOrderQueryResult, is_algo_order_type},
            models::BinanceFuturesOrder,
            query::BinanceOpenOrdersParamsBuilder,
        },
    },
};

/// Initial backoff between recovery retries.
const RECOVERY_RETRY_INITIAL_MS: u64 = 1_000;

/// Upper bound on the recovery retry backoff.
const RECOVERY_RETRY_MAX_MS: u64 = 30_000;

/// Queries for an order the old stream closed, until REST shows it closed too.
const CLOSED_ORDER_QUERY_ATTEMPTS: u32 = 3;

/// Delay between those queries, in milliseconds.
const CLOSED_ORDER_QUERY_DELAY_MS: u64 = 500;

/// Parameters needed to construct a fresh user data WebSocket client.
#[derive(Clone)]
pub(crate) struct WsBuildParams {
    pub product_type: BinanceProductType,
    pub environment: BinanceEnvironment,
    pub api_key: SecretString,
    pub api_secret: SecretString,
    pub private_base_url: String,
    pub transport_backend: TransportBackend,
    pub proxy_url: Option<SecretString>,
    pub socket_factory: SocketControlFactory,
}

/// Context captured by the recovery driver task. All fields are cheaply
/// cloneable (Arc-backed) so the driver can act without holding `&self` on
/// the execution client.
pub(crate) struct RecoveryCtx {
    pub report_client: FuturesReportClient,
    pub listen_key: Arc<RwLock<Option<SecretString>>>,
    pub recovery_listen_key: Arc<RwLock<Option<SecretString>>>,
    pub ws_client: Arc<Mutex<Option<BinanceFuturesWebSocketClient>>>,
    pub ws_task: Arc<tokio::sync::Mutex<TaskSlot<()>>>,
    pub recovery_lock: Arc<tokio::sync::Mutex<()>>,
    pub ws_build_params: WsBuildParams,
    pub dispatch_ctx: Arc<DispatchCtx>,
    pub recovery_tx: tokio::sync::mpsc::UnboundedSender<()>,
}

/// Constructs and connects a private user data WebSocket client bound to the
/// supplied `listen_key`.
pub(crate) async fn build_and_connect_user_stream(
    params: &WsBuildParams,
    listen_key: &str,
) -> anyhow::Result<BinanceFuturesWebSocketClient> {
    let private_url =
        get_futures_user_stream_url(params.product_type, &params.private_base_url, listen_key);

    let mut ws_client = BinanceFuturesWebSocketClient::new(
        params.product_type,
        params.environment,
        Some(params.api_key.expose_secret().to_owned()),
        Some(params.api_secret.expose_secret().to_owned()),
        Some(private_url),
        Some(BINANCE_WS_HEARTBEAT_SECS),
        params.transport_backend,
    )
    .context("failed to construct Binance Futures private WebSocket client")?
    .with_proxy(
        params
            .proxy_url
            .as_ref()
            .map(|value| value.expose_secret().to_owned()),
    )
    .with_socket_control(
        params.socket_factory.clone(),
        "binance-futures-user-streams",
    );

    log::debug!("Connecting to Binance Futures user data stream...");
    ws_client
        .connect()
        .await
        .map_err(|_| anyhow::anyhow!("failed to connect Binance Futures private WebSocket"))?;
    log::debug!("Connected to Binance Futures user data stream");

    Ok(ws_client)
}

/// Long-lived task that consumes recovery signals and runs
/// [`recover_user_data_stream`] with retry-on-failure semantics.
pub(crate) async fn run_recovery_driver<F>(
    ctx: RecoveryCtx,
    mut rx: tokio::sync::mpsc::UnboundedReceiver<()>,
    cancel: CancellationToken,
    dispatch_fn: F,
) where
    F: Fn(BinanceFuturesWsStreamsMessage, &DispatchCtx, &tokio::sync::mpsc::UnboundedSender<()>)
        + Send
        + Sync
        + Clone
        + 'static,
{
    loop {
        tokio::select! {
            msg = rx.recv() => {
                match msg {
                    Some(()) => {
                        // Drain additional pending triggers so we only run once per burst
                        while rx.try_recv().is_ok() {}
                        recover_with_retry(&ctx, dispatch_fn.clone(), &cancel).await;
                    }
                    None => {
                        log::debug!("Recovery driver channel closed");
                        break;
                    }
                }
            }
            () = cancel.cancelled() => {
                log::debug!("Recovery driver task cancelled");
                break;
            }
        }
    }
}

/// Runs recovery with exponential backoff. Retries indefinitely until success
/// or cancellation, because the alternative (giving up) leaves the user data
/// stream blind until the next keepalive tick up to 30 minutes later, which
/// is worse than a persistent warning on a permanent failure.
async fn recover_with_retry<F>(ctx: &RecoveryCtx, dispatch_fn: F, cancel: &CancellationToken)
where
    F: Fn(BinanceFuturesWsStreamsMessage, &DispatchCtx, &tokio::sync::mpsc::UnboundedSender<()>)
        + Send
        + Sync
        + Clone
        + 'static,
{
    let mut delay_ms = RECOVERY_RETRY_INITIAL_MS;
    let mut attempt = 0_u32;
    loop {
        attempt += 1;

        match recover_user_data_stream(ctx, dispatch_fn.clone()).await {
            Ok(()) => return,
            Err(e) => {
                ctx.dispatch_ctx.recovery.lock().phase = RecoveryPhase::Connecting;
                log::warn!("Listen key recovery attempt {attempt} failed: {e:#}");
                tokio::select! {
                    () = tokio::time::sleep(Duration::from_millis(delay_ms)) => {}
                    () = cancel.cancelled() => return,
                }
                delay_ms = (delay_ms.saturating_mul(2)).min(RECOVERY_RETRY_MAX_MS);
            }
        }
    }
}

async fn recover_user_data_stream<F>(ctx: &RecoveryCtx, dispatch_fn: F) -> anyhow::Result<()>
where
    F: Fn(BinanceFuturesWsStreamsMessage, &DispatchCtx, &tokio::sync::mpsc::UnboundedSender<()>)
        + Send
        + Sync
        + 'static,
{
    let _guard = ctx.recovery_lock.lock().await;

    ctx.dispatch_ctx.capture_recovery_orders();
    close_recovery_listen_key(ctx).await?;

    // Connect the replacement stream before querying, so a fill lands in the
    // snapshot, in the buffered stream, or in both, but never in neither. The
    // old stream keeps dispatching during this window. If the snapshot fails
    // we bail out before touching ws_client / ws_task and drop the new socket,
    // so recover_with_retry can retry cleanly.
    let response = ctx
        .report_client
        .http_client
        .create_listen_key()
        .await
        .context("failed to create listen key during recovery")?;
    let new_listen_key = response.into_listen_key();
    *ctx.recovery_listen_key.write() = Some(new_listen_key.clone());

    let new_ws =
        build_and_connect_user_stream(&ctx.ws_build_params, new_listen_key.expose_secret()).await?;
    let mut new_stream = Box::pin(new_ws.stream());

    let dispatch = &ctx.dispatch_ctx;
    dispatch
        .recovery
        .lock()
        .capture(dispatch, RecoveryPhase::Draining);
    let reports = request_open_order_reports(ctx).await?;

    let old_ws = ctx.ws_client.lock().take();
    if let Some(mut old_ws) = old_ws {
        old_ws
            .close()
            .await
            .context("failed to close old user data WebSocket")?;
    }

    // Drain queued events from the old stream while the replacement buffers new events.
    let mut task_slot = ctx.ws_task.lock().await;

    if let Some(outcome) = finish_task(
        &mut task_slot,
        Duration::from_secs(2),
        Duration::from_secs(2),
    )
    .await
    {
        match outcome {
            TaskJoinOutcome::Completed(()) | TaskJoinOutcome::Aborted => {}
            TaskJoinOutcome::Failed(error) => {
                anyhow::bail!("old user stream dispatch task failed: {error}");
            }
            TaskJoinOutcome::Incomplete => {
                anyhow::bail!("old user stream dispatch task did not stop after abort");
            }
        }
    }

    let tracked = std::mem::take(&mut dispatch.recovery.lock().tracked);

    let snapshot = OpenOrderSnapshot { tracked, reports };

    // The old stream may have filled an open order since the snapshot
    let snapshot = refresh_open_order_snapshot(ctx, snapshot).await;

    let missing = request_missing_order_reports(ctx, &snapshot).await;

    // A cooperative yield can hide an already queued opening trade from a REST close.
    let ready = std::iter::from_fn(|| {
        tokio::task::unconstrained(new_stream.next())
            .now_or_never()
            .flatten()
    })
    .take(DEDUP_CAPACITY)
    .fuse();

    emit_recovered_reports(ctx, snapshot, missing, ready, |message| {
        dispatch_fn(message, dispatch, &ctx.recovery_tx);
    })
    .await;

    let mut new_task = TaskSlot::new();
    new_task
        .spawn(run_user_stream_dispatch(
            new_stream,
            ctx.dispatch_ctx.clone(),
            ctx.recovery_tx.clone(),
            dispatch_fn,
        ))
        .map_err(|e| anyhow::anyhow!("failed to start recovered user stream dispatch task: {e}"))?;

    *ctx.ws_client.lock() = Some(new_ws);
    *task_slot = new_task;
    *ctx.listen_key.write() = Some(new_listen_key);
    *ctx.recovery_listen_key.write() = None;

    Ok(())
}

fn frames_before_fill(
    ready: &mut Vec<BinanceFuturesWsStreamsMessage>,
    fill: Option<&FillReport>,
    trade_id: i64,
) -> Vec<BinanceFuturesWsStreamsMessage> {
    let Some(fill) = fill.filter(|_| !ready.is_empty()) else {
        return Vec::new();
    };

    let symbol = format_binance_symbol(&fill.instrument_id);
    let key = (fill.ts_event.as_millis() as i64, trade_id);

    // Lite and full updates can interleave. Leave expiries and unrelated frames
    // buffered until their REST fills have been applied.
    ready
        .extract_if(.., |message| match message {
            BinanceFuturesWsStreamsMessage::OrderUpdate(msg) => {
                msg.order.execution_type == BinanceExecutionType::Trade
                    && msg.order.symbol.as_str() == symbol
                    && (msg.order.trade_time, msg.order.trade_id) < key
            }
            BinanceFuturesWsStreamsMessage::TradeLite(msg) => {
                msg.symbol.as_str() == symbol && (msg.transaction_time, msg.trade_id) < key
            }
            BinanceFuturesWsStreamsMessage::AlgoUpdate(msg) => {
                msg.algo_order.algo_status == BinanceAlgoStatus::Triggered
                    && msg.algo_order.symbol.as_str() == symbol
                    && msg.algo_order.actual_order_id.is_some()
            }
            _ => false,
        })
        .collect()
}

async fn close_recovery_listen_key(ctx: &RecoveryCtx) -> anyhow::Result<()> {
    let key = ctx.recovery_listen_key.read().clone();
    let Some(key) = key else {
        return Ok(());
    };

    ctx.report_client
        .http_client
        .close_listen_key(key.expose_secret())
        .await
        .context("failed to close uncommitted recovery listen key")?;
    let mut pending = ctx.recovery_listen_key.write();
    if pending.as_ref().map(SecretString::expose_secret) == Some(key.expose_secret()) {
        *pending = None;
    }
    Ok(())
}

#[derive(Default)]
pub(crate) struct RecoveryState {
    phase: RecoveryPhase,
    tracked: AHashMap<ClientOrderId, TrackedOrder>,
    pending: Vec<PendingChild>,
}

#[derive(Default, PartialEq, Eq)]
enum RecoveryPhase {
    #[default]
    Idle,
    Connecting,
    Draining,
}

struct PendingChild {
    instrument_id: InstrumentId,
    venue_order_id: VenueOrderId,
    candidate_client_order_ids: Vec<ClientOrderId>,
    update: PendingUpdate,
}

enum PendingUpdate {
    Order(Box<BinanceFuturesOrderUpdateMsg>),
    TradeLite(Box<BinanceFuturesTradeLiteMsg>, Option<PositionId>),
    Report(Box<OrderStatusReport>, Vec<FillReport>),
}

impl PendingUpdate {
    fn fill_side(&self) -> Option<OrderSide> {
        match self {
            Self::Order(msg) if msg.order.execution_type == BinanceExecutionType::Trade => {
                Some(msg.order.side.into())
            }
            Self::TradeLite(msg, _) => Some(msg.side.into()),
            Self::Report(report, fills) if !fills.is_empty() => report.order_side,
            _ => None,
        }
    }
}

impl PendingChild {
    fn position_id(&self) -> Option<PositionId> {
        match &self.update {
            PendingUpdate::Order(msg) => {
                make_venue_position_id(true, self.instrument_id, Some(msg.order.position_side))
                    .ok()
                    .flatten()
            }
            PendingUpdate::TradeLite(_, position) => *position,
            PendingUpdate::Report(report, _) => report.venue_position_id,
        }
    }
}

impl RecoveryState {
    pub(super) fn is_idle(&self) -> bool {
        self.phase == RecoveryPhase::Idle && self.pending.is_empty()
    }

    fn capture(&mut self, ctx: &DispatchCtx, phase: RecoveryPhase) {
        self.tracked.extend(tracked_orders(ctx));
        self.phase = phase;
    }

    fn pending_child(
        &self,
        instrument_id: InstrumentId,
        child: VenueOrderId,
    ) -> Option<&PendingChild> {
        self.pending.iter().find(|pending| {
            pending.instrument_id == instrument_id
                && pending.venue_order_id == child
                && !matches!(pending.update, PendingUpdate::TradeLite(..))
        })
    }

    fn hold_report(
        &mut self,
        report: &OrderStatusReport,
        fills: &mut Vec<FillReport>,
        candidate_client_order_ids: Vec<ClientOrderId>,
    ) {
        // A later query can recover a trade between two fills in this response
        if fills.len() > 1 {
            let mut partial = report.clone();
            partial.order_status = OrderStatus::PartiallyFilled;
            partial.filled_qty = Quantity::zero(report.quantity.precision);

            for fill in fills.drain(..fills.len() - 1) {
                partial.ts_last = fill.ts_event;
                partial.filled_qty = partial.filled_qty + fill.last_qty;
                self.insert_report(&partial, vec![fill], candidate_client_order_ids.clone());
            }
        }

        self.insert_report(report, std::mem::take(fills), candidate_client_order_ids);
    }

    fn insert_report(
        &mut self,
        report: &OrderStatusReport,
        fills: Vec<FillReport>,
        candidate_client_order_ids: Vec<ClientOrderId>,
    ) {
        let instrument_id = report.instrument_id;
        let venue_order_id = report.venue_order_id;
        let trade_id = |fill: &FillReport| fill.trade_id.as_str().parse::<i64>().ok();
        let first_trade = fills.first().and_then(trade_id);

        let first = self.pending.iter().position(|p| {
            if p.instrument_id != instrument_id {
                return false;
            }

            let same_order = p.venue_order_id == venue_order_id;

            match (&p.update, first_trade) {
                (PendingUpdate::Order(msg), Some(id)) => match msg.order.execution_type {
                    BinanceExecutionType::Trade => msg.order.trade_id >= id,
                    BinanceExecutionType::Canceled | BinanceExecutionType::Expired => same_order,
                    _ => false,
                },
                (PendingUpdate::TradeLite(msg, _), Some(id)) => msg.trade_id >= id,
                (PendingUpdate::Report(_, pending), Some(id)) => pending
                    .first()
                    .and_then(trade_id)
                    .is_some_and(|other| other > id),
                (PendingUpdate::Order(_), None) => same_order && !report.order_status.is_closed(),
                _ => false,
            }
        });

        if first.is_some() && fills.is_empty() {
            return;
        }

        // Apply trade history before buffered updates that can repeat those trades
        self.pending.insert(
            first.unwrap_or(self.pending.len()),
            PendingChild {
                instrument_id,
                venue_order_id,
                candidate_client_order_ids,
                update: PendingUpdate::Report(Box::new(report.clone()), fills),
            },
        );
    }

    pub(crate) fn defer_recovered_report(
        &mut self,
        report: &OrderStatusReport,
        fills: &mut Vec<FillReport>,
    ) -> bool {
        if !self.fill_blocked(
            report.instrument_id,
            report.venue_order_id,
            report.venue_position_id,
            !fills.is_empty(),
        ) {
            return false;
        }

        self.hold_report(report, fills, Vec::new());
        true
    }

    pub(crate) fn fill_blocked(
        &self,
        instrument_id: InstrumentId,
        venue_order_id: VenueOrderId,
        position: Option<PositionId>,
        has_fills: bool,
    ) -> bool {
        self.pending_fill(instrument_id, venue_order_id)
            || (has_fills && self.pending_position_fill(instrument_id, position, None))
    }

    fn pending_fill(&self, instrument_id: InstrumentId, venue_order_id: VenueOrderId) -> bool {
        self.pending.iter().any(|child| {
            child.instrument_id == instrument_id
                && child.venue_order_id == venue_order_id
                && child.update.fill_side().is_some()
        })
    }

    fn pending_position_fill(
        &self,
        instrument_id: InstrumentId,
        position: Option<PositionId>,
        exclude_side: Option<OrderSide>,
    ) -> bool {
        self.pending.iter().any(|child| {
            child.instrument_id == instrument_id
                && child
                    .position_id()
                    .zip(position)
                    .is_none_or(|(a, b)| a == b)
                && child
                    .update
                    .fill_side()
                    .is_some_and(|pending| Some(pending) != exclude_side)
        })
    }

    fn child_candidates(
        &self,
        ctx: &DispatchCtx,
        instrument_id: InstrumentId,
        child: VenueOrderId,
        side: OrderSide,
        order_type: OrderType,
        position: Option<PositionId>,
    ) -> Vec<ClientOrderId> {
        // Later submissions cannot own a child already seen on either stream or in REST
        if let Some(pending) = self.pending_child(instrument_id, child) {
            return pending.candidate_client_order_ids.clone();
        }

        ctx.dispatch_state
            .order_identities
            .iter()
            .filter_map(|parent| {
                (parent.instrument_id == instrument_id
                    && parent.order_side == side
                    && parent
                        .venue_position_id
                        .zip(position)
                        .is_none_or(|(a, b)| a == b)
                    && matches_child(parent.order_type, order_type))
                .then_some(*parent.key())
            })
            .collect()
    }
}

fn matches_child(parent: OrderType, child: OrderType) -> bool {
    match child {
        OrderType::Limit => matches!(parent, OrderType::StopLimit | OrderType::LimitIfTouched),
        OrderType::Market => matches!(
            parent,
            OrderType::StopMarket | OrderType::MarketIfTouched | OrderType::TrailingStopMarket
        ),
        _ => is_algo_order_type(parent) && parent == child,
    }
}

impl DispatchCtx {
    pub(crate) fn capture_recovery_orders(&self) {
        let mut recovery = self.recovery.lock();
        // Another reconnect signal must not move the snapshot cutoff
        if recovery.phase != RecoveryPhase::Draining {
            recovery.capture(self, RecoveryPhase::Connecting);
        }
    }

    pub(super) fn defer_child_update(&self, update: &BinanceFuturesOrderUpdateMsg) -> bool {
        let mut recovery = self.recovery.lock();
        let order = &update.order;
        if order.is_exchange_generated() {
            return false;
        }

        let instrument_id = format_instrument_id(&order.symbol, self.product_type);
        let child = VenueOrderId::new(order.order_id.to_string());

        let side = order.side.into();

        let position = make_venue_position_id(true, instrument_id, Some(order.position_side))
            .ok()
            .flatten();
        let follows_fill = recovery.pending_fill(instrument_id, child)
            || (order.execution_type == BinanceExecutionType::Trade
                && recovery.pending_position_fill(instrument_id, position, Some(side)));

        let mut candidates = if recovery.phase == RecoveryPhase::Idle {
            recovery
                .pending_child(instrument_id, child)
                .map_or_else(Vec::new, |pending| {
                    pending.candidate_client_order_ids.clone()
                })
        } else if let Ok(child_type) = OrderType::try_from(order.order_type) {
            recovery.child_candidates(self, instrument_id, child, side, child_type, position)
        } else {
            Vec::new()
        };

        candidates.retain(|id| {
            (recovery.phase != RecoveryPhase::Draining || recovery.tracked.contains_key(id))
                && self.awaiting_child(id)
        });

        if !candidates.is_empty() && !self.child_unresolved(update, instrument_id, child) {
            candidates.clear();
        }

        if candidates.is_empty() && !follows_fill {
            return false;
        }

        // A stream update supersedes a resting snapshot, but not its confirmed trades
        recovery.pending.retain(|p| {
            p.instrument_id != instrument_id
                || p.venue_order_id != child
                || !matches!(&p.update, PendingUpdate::Report(report, fills) if fills.is_empty() && !report.order_status.is_closed())
        });

        recovery.pending.push(PendingChild {
            instrument_id,
            venue_order_id: child,
            candidate_client_order_ids: candidates,
            update: PendingUpdate::Order(Box::new(update.clone())),
        });

        true
    }

    fn defer_child_report(
        &self,
        report: &OrderStatusReport,
        fills: &mut Vec<FillReport>,
        unresolved: &AHashSet<ClientOrderId>,
    ) -> bool {
        let Some(side) = report.order_side else {
            return false;
        };

        let instrument_id = report.instrument_id;
        let venue_order_id = report.venue_order_id;
        let mut recovery = self.recovery.lock();
        let mut candidates = recovery.child_candidates(
            self,
            instrument_id,
            venue_order_id,
            side,
            report.order_type,
            report.venue_position_id,
        );
        candidates.retain(|id| unresolved.contains(id) && self.awaiting_child(id));

        if candidates.is_empty() {
            return false;
        }

        recovery.hold_report(report, fills, candidates);
        true
    }

    pub(super) fn defer_trade_lite(&self, msg: &BinanceFuturesTradeLiteMsg) -> bool {
        let mut recovery = self.recovery.lock();
        if recovery.pending.is_empty() {
            return false;
        }

        let instrument_id = format_instrument_id(&msg.symbol, self.product_type);

        // Only tracked orders can use TRADE_LITE. The full update carries child ownership.
        let Ok(id) =
            decode_client_order_id(&msg.client_order_id, BINANCE_NAUTILUS_FUTURES_BROKER_ID)
        else {
            return false;
        };

        let Some(identity) = self.dispatch_state.order_identities.get(&id) else {
            return false;
        };

        let position = identity.venue_position_id;
        let venue_order_id = VenueOrderId::new(msg.order_id.to_string());
        if !recovery.pending_fill(instrument_id, venue_order_id)
            && !recovery.pending_position_fill(instrument_id, position, Some(msg.side.into()))
        {
            return false;
        }

        recovery.pending.push(PendingChild {
            instrument_id,
            venue_order_id,
            candidate_client_order_ids: Vec::new(),
            update: PendingUpdate::TradeLite(Box::new(msg.clone()), position),
        });

        true
    }

    fn awaiting_child(&self, id: &ClientOrderId) -> bool {
        self.dispatch_state.order_identities.contains_key(id)
            && self.dispatch_state.promoted_algo_order_id(id).is_none()
    }

    fn child_unresolved(
        &self,
        update: &BinanceFuturesOrderUpdateMsg,
        instrument_id: InstrumentId,
        child: VenueOrderId,
    ) -> bool {
        let state = &self.dispatch_state;

        let Ok(id) = decode_order_client_id(&update.order) else {
            return false;
        };

        !state.order_identities.contains_key(&id)
            && !state.is_terminal(&id)
            && resolve_child_client_order_id(state, id, instrument_id, child) == id
    }

    pub(super) fn replay_child_updates(&self, unresolved: Option<&AHashSet<ClientOrderId>>) {
        let mut recovery = self.recovery.lock();
        let pending = std::mem::take(&mut recovery.pending);
        for mut child in pending {
            child.candidate_client_order_ids.retain(|id| {
                unresolved.is_none_or(|ids| ids.contains(id)) && self.awaiting_child(id)
            });

            let unresolved = !child.candidate_client_order_ids.is_empty()
                && match &child.update {
                    PendingUpdate::Order(update) => {
                        self.child_unresolved(update, child.instrument_id, child.venue_order_id)
                    }
                    PendingUpdate::Report(report, _) => report.client_order_id.is_none_or(|id| {
                        resolve_child_client_order_id(
                            &self.dispatch_state,
                            id,
                            child.instrument_id,
                            child.venue_order_id,
                        ) == id
                    }),
                    PendingUpdate::TradeLite(..) => false,
                };

            let blocked = recovery.pending_fill(child.instrument_id, child.venue_order_id)
                || child.update.fill_side().is_some_and(|side| {
                    // REST orders share the recovery timeline. Live trades only wait for the opposite side.
                    let exclude_side =
                        (!matches!(child.update, PendingUpdate::Report(..))).then_some(side);
                    recovery.pending_position_fill(
                        child.instrument_id,
                        child.position_id(),
                        exclude_side,
                    )
                });

            if unresolved || blocked {
                recovery.pending.push(child);
                continue;
            }

            match child.update {
                PendingUpdate::Report(report, fills) => {
                    let closed =
                        report.order_status.is_closed() || report.filled_qty == report.quantity;
                    self.send_recovered_report(*report, fills, closed);
                }
                PendingUpdate::TradeLite(msg, _) => dispatch_trade_lite(
                    &msg,
                    &self.emitter,
                    &self.http_client,
                    self.account_id,
                    self.product_type,
                    self.clock,
                    &self.dispatch_state,
                    &self.seen_trade_ids,
                ),
                PendingUpdate::Order(update) => {
                    dispatch_order_update(
                        &update,
                        &self.emitter,
                        &self.http_client,
                        self.account_id,
                        self.product_type,
                        self.clock,
                        &self.dispatch_state,
                        self.use_position_ids,
                        self.default_taker_fee,
                        self.bnfcr_currency,
                        self.treat_expired_as_canceled,
                        self.use_trade_lite,
                        &self.seen_trade_ids,
                    );
                }
            }
        }
    }
}

/// Tracked order state just before the open orders were queried.
struct TrackedOrder {
    instrument_id: InstrumentId,
    order_type: OrderType,
    quantity: Quantity,
    update: Option<OrderUpdate>,
    /// Report from the first open orders, used if the order's own query returns none.
    first_report: Option<(OrderStatusReport, Option<VenueOrderId>)>,
}

/// Open orders at the venue, with the orders tracked just before they were queried.
struct OpenOrderSnapshot {
    tracked: AHashMap<ClientOrderId, TrackedOrder>,
    reports: Vec<(OrderStatusReport, Option<VenueOrderId>)>,
}

fn tracked_orders(ctx: &DispatchCtx) -> AHashMap<ClientOrderId, TrackedOrder> {
    let state = &ctx.dispatch_state;

    state
        .order_identities
        .iter()
        .map(|entry| {
            let order = TrackedOrder {
                instrument_id: entry.instrument_id,
                order_type: entry.order_type,
                quantity: entry.quantity,
                update: state.current_order_update(entry.key()).0,
                first_report: None,
            };

            (*entry.key(), order)
        })
        .collect()
}

/// Requests `OrderStatusReport`s for every open order and open algo order on
/// the venue. Uses the Arc-backed HTTP instruments cache for precision
/// lookups, which does not require `&self` access.
///
/// # Errors
///
/// Returns an error if both REST queries fail or a returned open order cannot
/// be resolved, so `recover_with_retry` schedules another attempt instead of
/// silently leaving the gap unrepaired.
async fn request_open_order_reports(
    ctx: &RecoveryCtx,
) -> anyhow::Result<Vec<(OrderStatusReport, Option<VenueOrderId>)>> {
    let params = BinanceOpenOrdersParamsBuilder::default()
        .build()
        .map_err(|e| anyhow::anyhow!("{e}"))
        .context("failed to build open orders params for recovery reconcile")?;

    let open_orders_result = ctx
        .report_client
        .http_client
        .query_open_orders(&params)
        .await;
    let algo_orders_result = ctx
        .report_client
        .http_client
        .query_open_algo_orders(None)
        .await;

    let ts_init = ctx.dispatch_ctx.clock.get_time_ns();
    let product_type = ctx.dispatch_ctx.product_type;
    let mut reports = Vec::new();

    if open_orders_result.is_err() && algo_orders_result.is_err() {
        anyhow::bail!("recovery reconcile failed: both REST queries returned errors");
    }

    let mut orders: AHashMap<_, _> = open_orders_result
        .inspect_err(|e| log::warn!("Failed to query open orders for recovery reconcile: {e}"))
        .unwrap_or_default()
        .into_iter()
        .map(|order| ((order.symbol, order.order_id), order))
        .collect();
    let algos = algo_orders_result
        .inspect_err(|e| log::warn!("Failed to query open algo orders for recovery reconcile: {e}"))
        .unwrap_or_default();

    for algo in algos {
        // A triggering parent does not rule out an unbound child in the open orders.
        if awaiting_algo_child(&algo) {
            continue;
        }

        let (instrument_id, price_precision, size_precision) =
            precision_for_symbol(ctx, &algo.symbol).with_context(|| {
                format!(
                    "failed to resolve open algo order {} during recovery reconcile",
                    algo.symbol
                )
            })?;

        let child = algo
            .actual_order_id
            .as_deref()
            .and_then(|id| id.parse::<i64>().ok());

        let actual = match child {
            Some(id) => match orders.remove(&(algo.symbol, id)) {
                Some(order) => Some(order),
                None => {
                    ctx.report_client
                        .http_client
                        .query_algo_order_actual(instrument_id, id)
                        .await?
                }
            },
            None => None,
        };

        let result = BinanceFuturesAlgoOrderQueryResult { algo, actual };
        let report = create_algo_order_status_report_with_coverage(
            &result,
            ctx.dispatch_ctx.account_id,
            instrument_id,
            price_precision,
            size_precision,
            ctx.dispatch_ctx.treat_expired_as_canceled,
            true,
            ts_init,
            (!ctx.dispatch_ctx.use_position_ids).then_some(Quantity::zero(size_precision)),
        )
        .and_then(|(mut report, complete)| {
            validate_algo_execution(&result.algo, &report, result.actual.as_ref(), complete)?;
            validate_report_quantity(&report)?;

            if let Some(actual) = &result.actual {
                report = with_reduce_only_limit(
                    report,
                    product_type,
                    actual.reduce_only == Some(true),
                    actual.position_side,
                );
            }

            Ok(report)
        });

        match report {
            Ok(report) => reports.push((
                report,
                Some(VenueOrderId::new(result.algo.algo_id.to_string())),
            )),
            Err(e) => log::warn!(
                "Deferring Binance Futures conditional order {}: {e:#}",
                result.algo.algo_id
            ),
        }
    }

    for order in orders.into_values() {
        reports.extend(open_order_report(ctx, &order, ts_init)?.map(|report| (report, None)));
    }

    Ok(reports)
}

fn open_order_report(
    ctx: &RecoveryCtx,
    order: &BinanceFuturesOrder,
    ts_init: UnixNanos,
) -> anyhow::Result<Option<OrderStatusReport>> {
    let (instrument_id, price_precision, size_precision) = precision_for_symbol(ctx, &order.symbol)
        .with_context(|| {
            format!(
                "failed to resolve open order {} during recovery reconcile",
                order.symbol
            )
        })?;

    match order.to_order_status_report(
        ctx.dispatch_ctx.account_id,
        instrument_id,
        price_precision,
        size_precision,
        ctx.dispatch_ctx.treat_expired_as_canceled,
        ts_init,
    ) {
        Ok(report) => {
            let venue_position_id = make_venue_position_id(
                ctx.dispatch_ctx.use_position_ids || report.filled_qty.is_positive(),
                instrument_id,
                order.position_side,
            );

            let venue_position_id = match venue_position_id {
                Ok(id) => id,
                Err(e) if !ctx.dispatch_ctx.use_position_ids => {
                    log::warn!("Deferring Binance Futures order {}: {e}", order.order_id);
                    return Ok(None);
                }
                Err(e) => return Err(e),
            };

            let report = with_reduce_only_limit(
                report,
                ctx.dispatch_ctx.product_type,
                order.reduce_only == Some(true),
                order.position_side,
            );
            return Ok(Some(with_venue_position_id(report, venue_position_id)));
        }
        Err(e) => log::warn!(
            "Failed to build OrderStatusReport for {} during recovery reconcile: {e}",
            order.symbol
        ),
    }

    Ok(None)
}

/// Requests the open orders again, so the reports include every fill the old
/// stream delivered. Keeps the first answer if the request fails.
async fn refresh_open_order_snapshot(
    ctx: &RecoveryCtx,
    mut first: OpenOrderSnapshot,
) -> OpenOrderSnapshot {
    // A stale parent without a child ID cannot rule out a child on the old stream
    first.reports.retain(|(report, parent)| {
        *parent != Some(report.venue_order_id)
            || report
                .client_order_id
                .is_none_or(|id| !first.tracked.contains_key(&id))
    });

    let mut reports = match request_open_order_reports(ctx).await {
        Ok(reports) => reports,
        Err(e) => {
            log::warn!("Keeping the first open orders for recovery reconcile: {e:#}");
            return first;
        }
    };

    // Orders submitted since the first capture have all their events on the replacement stream
    let mut tracked = first.tracked;
    let listed: AHashSet<(InstrumentId, VenueOrderId)> = reports
        .iter()
        .map(|(report, _)| (report.instrument_id, report.venue_order_id))
        .collect();

    // Tracked orders no longer listed are queried one by one, external orders are not
    for (report, parent) in first.reports {
        if listed.contains(&(report.instrument_id, report.venue_order_id)) {
            continue;
        }

        match report.client_order_id.and_then(|id| tracked.get_mut(&id)) {
            Some(order) => order.first_report = Some((report, parent)),
            None => reports.push((report, parent)),
        }
    }

    OpenOrderSnapshot { tracked, reports }
}

/// Requests a report for each tracked order missing from the open lists (filled
/// or canceled during the gap), since the open lists cannot show them. Orders
/// closed by the old stream since the snapshot are queried too, since that
/// stream does not repeat the trades lost in the gap.
///
/// A failed query is logged rather than returned, so it does not rerun the
/// whole recovery.
async fn request_missing_order_reports(
    ctx: &RecoveryCtx,
    snapshot: &OpenOrderSnapshot,
) -> Vec<(OrderStatusReport, Option<VenueOrderId>)> {
    let identities = &ctx.dispatch_ctx.dispatch_state.order_identities;
    let listed: AHashSet<ClientOrderId> = snapshot
        .reports
        .iter()
        .filter_map(|(report, _)| report.client_order_id)
        .collect();

    let queries = snapshot
        .tracked
        .iter()
        .filter(|(id, _)| !listed.contains(*id) || !identities.contains_key(*id))
        .map(|(&client_order_id, order)| async move {
            let query = || ctx.report_client.request_stream_order(order.instrument_id, client_order_id, order.order_type, (!ctx.dispatch_ctx.use_position_ids).then_some(Quantity::zero(order.quantity.precision)));
            let mut result = query().await;

            if !identities.contains_key(&client_order_id) {
                for _ in 1..CLOSED_ORDER_QUERY_ATTEMPTS {
                    if is_closed_report(&result) {
                        break;
                    }

                    tokio::time::sleep(Duration::from_millis(CLOSED_ORDER_QUERY_DELAY_MS)).await;
                    result = query().await;
                }

                if !is_closed_report(&result) {
                    log::warn!(
                        "Venue did not report closed order {client_order_id} as closed during recovery reconcile, fills may be missing"
                    );
                }
            }

            match result {
                Ok(None) => {
                    log::debug!("Order {client_order_id} not found during recovery reconcile");
                    order.first_report.clone()
                }
                Ok(report) => report,
                Err(e) => {
                    log::error!(
                        "Failed to query order {client_order_id} during recovery reconcile, state may be stale: {e:#}"
                    );
                    order.first_report.clone()
                }
            }
        });

    join_all(queries).await.into_iter().flatten().collect()
}

fn is_closed_report(
    result: &anyhow::Result<Option<(OrderStatusReport, Option<VenueOrderId>)>>,
) -> bool {
    matches!(result, Ok(Some((report, _))) if report.order_status.is_closed())
}

async fn recover_order_fills(
    ctx: &RecoveryCtx,
    report: &mut OrderStatusReport,
) -> anyhow::Result<Vec<FillReport>> {
    if report.filled_qty.is_zero() {
        return Ok(Vec::new());
    }

    let instrument = ctx
        .report_client
        .http_client
        .instrument_reconciliation(&report.instrument_id)
        .with_context(|| format!("Missing instrument {}", report.instrument_id))?;
    let command_id = UUID4::new();
    let mut fills = ctx
        .report_client
        .collect_order_fills(&instrument, report, None, command_id)
        .await?;

    if !ctx.dispatch_ctx.use_position_ids {
        clear_fill_position_ids(&mut fills);
    }

    report.filled_qty = fills
        .iter()
        .fold(Quantity::zero(report.quantity.precision), |qty, fill| {
            qty + fill.last_qty
        });

    Ok(fills)
}

async fn emit_recovered_reports(
    ctx: &RecoveryCtx,
    snapshot: OpenOrderSnapshot,
    missing: Vec<(OrderStatusReport, Option<VenueOrderId>)>,
    ready: impl Iterator<Item = BinanceFuturesWsStreamsMessage>,
    mut dispatch_message: impl FnMut(BinanceFuturesWsStreamsMessage),
) {
    let dispatch = &ctx.dispatch_ctx;
    let OpenOrderSnapshot { tracked, reports } = snapshot.merge_missing(dispatch, missing);

    let listed: AHashSet<_> = reports
        .iter()
        .filter_map(|(report, _)| report.client_order_id)
        .collect();

    let unresolved: AHashSet<_> = tracked
        .keys()
        .filter(|id| !listed.contains(*id))
        .copied()
        .collect();

    let queries = reports.into_iter().map(|(mut report, parent)| async move {
        let id = report.venue_order_id;

        let fills = recover_order_fills(ctx, &mut report)
            .await
            .inspect_err(|e| log::warn!("Deferring Binance Futures recovery for order {id}: {e:#}"))
            .ok();
        let remaining = fills.as_ref().map_or(0, Vec::len);

        RecoveredOrder {
            report,
            parent,
            fills,
            remaining,
        }
    });

    let mut emitted = 0_usize;
    let mut recovered = join_all(queries).await;

    {
        let mut recovery = dispatch.recovery.lock();
        recovery.phase = RecoveryPhase::Draining;
        recovery.tracked = tracked;
    }

    let mut ready = ready.collect::<Vec<_>>();
    let mut timeline = recovery_timeline(&mut recovered)
        .into_iter()
        .map(|(_, trade_id, index, fill)| {
            let frames = frames_before_fill(&mut ready, fill.as_ref(), trade_id);
            (index, fill, frames)
        })
        .peekable();

    while let Some((index, fill, frames)) = timeline.next() {
        for message in frames {
            dispatch_message(message);
        }

        let mut has_status = fill.is_none();
        let mut fills: Vec<_> = fill.into_iter().collect();

        while let Some((_, next, _)) =
            timeline.next_if(|(next_index, _, frames)| *next_index == index && frames.is_empty())
        {
            has_status |= next.is_none();
            fills.extend(next);
        }

        emitted += usize::from(dispatch.emit_recovered_order(
            &mut recovered[index],
            fills,
            has_status,
            &unresolved,
        ));
    }

    {
        let mut recovery = dispatch.recovery.lock();
        recovery.phase = RecoveryPhase::Idle;
        recovery.tracked.clear();
    }

    dispatch.replay_child_updates(Some(&unresolved));

    for message in ready {
        dispatch_message(message);
    }

    log::info!("Recovery reconcile emitted {emitted} OrderStatusReport(s)");
}

impl OpenOrderSnapshot {
    fn merge_missing(
        self,
        dispatch: &DispatchCtx,
        missing: Vec<(OrderStatusReport, Option<VenueOrderId>)>,
    ) -> Self {
        let state = &dispatch.dispatch_state;
        let mut reports = self.reports;
        for (report, parent) in &mut reports {
            if parent.is_none()
                && let Some(id) = report.client_order_id
            {
                report.client_order_id = Some(resolve_child_client_order_id(
                    state,
                    id,
                    report.instrument_id,
                    report.venue_order_id,
                ));
            }
        }

        let queried: AHashSet<_> = missing
            .iter()
            .map(|(report, _)| (report.instrument_id, report.venue_order_id))
            .collect();
        reports.retain(|(report, _)| {
            !queried.contains(&(report.instrument_id, report.venue_order_id))
                && !report.client_order_id.is_some_and(|id| {
                    self.tracked.contains_key(&id) && !state.order_identities.contains_key(&id)
                })
        });

        reports.extend(missing);

        Self {
            tracked: self.tracked,
            reports,
        }
    }
}

struct RecoveredOrder {
    report: OrderStatusReport,
    parent: Option<VenueOrderId>,
    fills: Option<Vec<FillReport>>,
    remaining: usize,
}

fn recovery_timeline(
    recovered: &mut [RecoveredOrder],
) -> Vec<(UnixNanos, i64, usize, Option<FillReport>)> {
    let mut timeline = Vec::new();

    for (index, order) in recovered.iter_mut().enumerate() {
        let report = &order.report;
        let parent = order.parent;
        let fills = &mut order.fills;

        let Some(fills) = fills else {
            // The matching-engine ID remains authoritative even if trade history lags
            if parent.is_some_and(|id| id != report.venue_order_id) {
                timeline.push((report.ts_last, 0, index, None));
            }

            continue;
        };

        if fills.is_empty() {
            timeline.push((report.ts_last, 0, index, None));
            continue;
        }

        if matches!(
            report.order_status,
            OrderStatus::Canceled | OrderStatus::Expired
        ) {
            let ts = fills
                .iter()
                .fold(report.ts_last, |ts, fill| ts.max(fill.ts_event));
            timeline.push((ts, i64::MAX, index, None));
        }

        for fill in fills.drain(..) {
            let trade_id = fill.trade_id.as_str().parse::<i64>().unwrap_or_default();
            timeline.push((fill.ts_event, trade_id, index, Some(fill)));
        }
    }

    timeline
        .sort_by_key(|&(ts, trade, index, _)| (ts, trade, recovered[index].report.venue_order_id));

    timeline
}

impl DispatchCtx {
    fn emit_recovered_order(
        &self,
        order: &mut RecoveredOrder,
        mut fills: Vec<FillReport>,
        has_status: bool,
        unresolved: &AHashSet<ClientOrderId>,
    ) -> bool {
        let mut report = order.report.clone();
        let recovery = self.recovery.lock();
        let tracked = report
            .client_order_id
            .and_then(|id| recovery.tracked.get(&id));

        if !self.restore_report_terms(&mut report, tracked) {
            return false;
        }

        let external = tracked.is_none() && order.parent.is_none();
        let restored = tracked.and_then(|order| order.update);
        drop(recovery);

        if !has_status
            && let Some(last) = fills.last()
            && matches!(
                report.order_status,
                OrderStatus::Canceled | OrderStatus::Expired
            )
        {
            report.order_status = OrderStatus::PartiallyFilled;
            report.ts_last = last.ts_event;
        }

        if external && self.defer_child_report(&report, &mut fills, unresolved) {
            return false;
        }

        if let Some(id) = report.client_order_id
            && !self.bind_recovered_order(id, order.parent, &report, !fills.is_empty(), restored)
        {
            return false;
        }

        if order.fills.is_none() {
            return false;
        }

        order.remaining -= fills.len();
        let closed = order.remaining == 0
            && (report.order_status.is_closed() || report.filled_qty == report.quantity);

        if self
            .recovery
            .lock()
            .defer_recovered_report(&report, &mut fills)
        {
            return false;
        }

        self.send_recovered_report(report, fills, closed)
    }

    fn restore_report_terms(
        &self,
        report: &mut OrderStatusReport,
        tracked: Option<&TrackedOrder>,
    ) -> bool {
        let id = report.client_order_id;
        let instrument_id = report.instrument_id;
        let venue_order_id = report.venue_order_id;
        let state = &self.dispatch_state;

        if let (Some(id), Some(order)) = (id, tracked) {
            if order.instrument_id != instrument_id
                || state
                    .promoted_algo_order_id(&id)
                    .is_some_and(|child| child != venue_order_id)
            {
                log::warn!("Skipping conflicting Binance Futures recovery report for {id}");
                return false;
            }

            if !state.order_identities.contains_key(&id) && !report.order_status.is_closed() {
                return false;
            }

            if report.quantity.is_zero() {
                report.quantity = order.quantity;
            }

            if !report.order_status.is_closed()
                && let Some(update) = state.current_order_update(&id).0
                && update.venue_order_id == venue_order_id
                && state
                    .last_order_update_ts(&id)
                    .map_or(order.update != Some(update), |ts| ts >= report.ts_last)
                && update.quantity > report.filled_qty
            {
                report.quantity = update.quantity;
                report.price = report.price.map(|_| update.price);
                report.trigger_price = update.trigger_price.or(report.trigger_price);
            }
        }

        !report.quantity.is_zero()
    }

    fn bind_recovered_order(
        &self,
        id: ClientOrderId,
        parent: Option<VenueOrderId>,
        report: &OrderStatusReport,
        executed: bool,
        restored: Option<OrderUpdate>,
    ) -> bool {
        let state = &self.dispatch_state;
        let venue_order_id = report.venue_order_id;

        let Some(mut identity) = state.order_identities.get_mut(&id) else {
            return !executed || self.bind_terminal_order(id, report, restored);
        };

        let child = is_algo_order_type(identity.order_type) && parent != Some(venue_order_id);
        let changed = if child {
            match state.recover_active_algo_order_id(
                id,
                parent,
                venue_order_id,
                report.quantity,
                executed,
                &identity,
            ) {
                Ok(changed) => changed,
                Err(e) => {
                    log::warn!("Deferring conflicting child for {id}: {e}");
                    return false;
                }
            }
        } else {
            identity.order_type == OrderType::Limit
                && !report.order_status.is_closed()
                && (identity.quantity != report.quantity
                    || identity.price.is_some_and(|p| Some(p) != report.price))
        };

        if changed && !self.update_recovered_order(id, &mut identity, report) {
            return false;
        }

        if child {
            self.triggered_algo_ids.insert(id);
        } else if parent == Some(venue_order_id) && is_algo_order_type(identity.order_type) {
            state.insert_algo_order_id(id, venue_order_id);
        }

        true
    }

    fn bind_terminal_order(
        &self,
        id: ClientOrderId,
        report: &OrderStatusReport,
        restored: Option<OrderUpdate>,
    ) -> bool {
        let state = &self.dispatch_state;
        let instrument_id = report.instrument_id;
        let venue_order_id = report.venue_order_id;
        if state.has_terminal_qty_pending(&id) {
            if let Err(e) = state.is_terminal_order(&id, venue_order_id) {
                log::warn!("Deferring conflicting terminal child for {id}: {e}");
                return false;
            }

            if let Some(strategy_id) =
                state.take_terminal_update(&id, venue_order_id, report.quantity, restored)
            {
                emit_order_qty_updated(
                    &self.emitter,
                    strategy_id,
                    instrument_id,
                    id,
                    venue_order_id,
                    report.quantity,
                    self.account_id,
                    report.ts_last,
                    report.ts_init,
                );
            }
        }

        true
    }

    fn update_recovered_order(
        &self,
        id: ClientOrderId,
        identity: &mut OrderIdentity,
        report: &OrderStatusReport,
    ) -> bool {
        let state = &self.dispatch_state;
        let instrument_id = report.instrument_id;
        let venue_order_id = report.venue_order_id;

        let price = report.price.or(identity.price);
        if let Some(price) = price.or_else(|| {
            state
                .current_order_update(&id)
                .0
                .map(|current| current.price)
        }) {
            state.record_order_update(
                id,
                venue_order_id,
                report.quantity,
                price,
                report.trigger_price,
            );
        }

        let update = OrderUpdated::new(
            self.emitter.trader_id(),
            identity.strategy_id,
            instrument_id,
            id,
            report.quantity,
            UUID4::new(),
            report.ts_last,
            report.ts_init,
            false,
            Some(venue_order_id),
            Some(self.account_id),
            price,
            report.trigger_price,
            None,
            false,
            None,
        );

        if let Err(e) = state.try_send_order_update(&self.emitter, update, report.ts_last) {
            log::warn!("Cannot update recovered order {id}: {e}");
            return false;
        }

        identity.quantity = report.quantity;
        identity.price = price;

        true
    }

    fn resolve_report_owner(
        &self,
        report: &mut OrderStatusReport,
        fills: &mut [FillReport],
    ) -> bool {
        if let Some(id) = report.client_order_id {
            let owner = resolve_child_client_order_id(
                &self.dispatch_state,
                id,
                report.instrument_id,
                report.venue_order_id,
            );

            if owner != id {
                if fills.is_empty() {
                    return false;
                }

                report.client_order_id = Some(owner);

                for fill in fills {
                    fill.client_order_id = Some(owner);
                }
            }
        }

        true
    }

    fn send_recovered_report(
        &self,
        mut report: OrderStatusReport,
        mut fills: Vec<FillReport>,
        closed: bool,
    ) -> bool {
        if !self.resolve_report_owner(&mut report, &mut fills) {
            return false;
        }

        let state = &self.dispatch_state;
        let id = report.client_order_id;
        let instrument_id = report.instrument_id;
        let venue_order_id = report.venue_order_id;

        if !self.use_position_ids {
            report.venue_position_id = None;
        }

        let symbol = ustr::Ustr::from(&format_binance_symbol(&instrument_id));
        let trades: Vec<_> = fills.iter().map(|fill| fill.trade_id).collect();
        let filled_qty = report.filled_qty;

        let event = if fills.is_empty() {
            ExecutionReport::Order(Box::new(report))
        } else {
            ExecutionReport::OrderWithFills(Box::new(report), fills)
        };

        if let Err(e) = self.emitter.try_send_execution_report(event) {
            log::error!("Failed to send recovered Binance Futures order {venue_order_id}: {e}");
            return false;
        }

        if !trades.is_empty() {
            let mut seen = self.seen_trade_ids.lock();
            for trade_id in trades
                .iter()
                .filter_map(|trade| trade.as_str().parse::<i64>().ok())
            {
                seen.add((symbol, trade_id));
            }
        }

        if let Some(id) = id {
            if closed {
                state.cleanup_terminal_with_venue_order(id, instrument_id, venue_order_id);
                state.clear_terminal_status_pending(&id);
                self.triggered_algo_ids.remove(&id);
            } else if state.order_identities.contains_key(&id) {
                state.insert_accepted(id);

                if !trades.is_empty() {
                    state.record_stream_fills(id, filled_qty, trades);
                }
            }
        }

        true
    }
}

fn precision_for_symbol(
    ctx: &RecoveryCtx,
    symbol: &ustr::Ustr,
) -> anyhow::Result<(InstrumentId, u8, u8)> {
    let product_type = ctx.dispatch_ctx.product_type;
    let id = format_instrument_id(symbol, product_type);
    ctx.report_client
        .http_client
        .instrument_reconciliation(&id)
        .map_or_else(
            || {
                resolve_precision(
                    &ctx.report_client.http_client.instruments_cache(),
                    symbol,
                    product_type,
                )
            },
            |instrument| {
                Ok((
                    id,
                    instrument.price_precision(),
                    instrument.size_precision(),
                ))
            },
        )
}

fn resolve_precision(
    instruments: &DashMap<ustr::Ustr, crate::futures::http::client::BinanceFuturesInstrument>,
    symbol_ustr: &ustr::Ustr,
    product_type: BinanceProductType,
) -> anyhow::Result<(InstrumentId, u8, u8)> {
    let instrument_id = format_instrument_id(symbol_ustr, product_type);
    let instrument = instruments
        .get(symbol_ustr)
        .map(|instrument| instrument.value().clone())
        .with_context(|| format!("missing instrument metadata for {instrument_id}"))?;
    anyhow::ensure!(
        instrument.id() == instrument_id,
        "instrument metadata ID {} does not match {instrument_id}",
        instrument.id()
    );
    let (price_precision, size_precision) = instrument.precisions()?;

    Ok((instrument_id, price_precision, size_precision))
}

#[cfg(test)]
mod tests {
    use std::{
        cell::RefCell,
        rc::Rc,
        str::FromStr,
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    use axum::{
        Json, Router,
        extract::{
            State,
            ws::{Message, WebSocketUpgrade},
        },
        http::{StatusCode, Uri},
        response::{IntoResponse, Response},
        routing::{get, post},
    };
    use nautilus_common::{
        cache::{Cache, fifo::FifoCache},
        clock::VirtualClock,
        messages::ExecutionEvent,
        testing::wait_until_async,
    };
    use nautilus_core::{AtomicSet, time::get_atomic_clock_realtime};
    use nautilus_execution::engine::ExecutionEngine;
    use nautilus_live::ExecutionEventEmitter;
    use nautilus_model::{
        accounts::MarginAccount,
        enums::{AccountType, OmsType, OrderSide, OrderStatus},
        events::{
            OrderEventAny,
            account::stubs::margin_account_state,
            order::spec::{OrderCancelRejectedSpec, OrderFilledSpec, OrderPendingCancelSpec},
        },
        identifiers::{
            AccountId, ClientOrderId, InstrumentId, PositionId, StrategyId, TradeId, TraderId,
            VenueOrderId,
        },
        instruments::stubs::crypto_perpetual_ethusdt,
        orders::{Order, OrderTestBuilder, stubs::TestOrderEventStubs},
        position::Position,
        types::{Currency, Money, Price},
    };
    use rstest::rstest;
    use rust_decimal::Decimal;
    use serde_json::{Value, json};
    use tokio::task::JoinHandle;
    use ustr::Ustr;

    use super::*;
    use crate::{
        common::{
            consts::{BINANCE_CLIENT_ID, BINANCE_NAUTILUS_FUTURES_BROKER_ID, BINANCE_VENUE},
            dispatch::{CancelTarget, OrderIdentity, WsDispatchState},
            encoder::encode_broker_id,
            enums::{BinanceContractStatus, BinanceTradingStatus},
        },
        futures::{
            execution::tests::{test_execution_client, test_report_client},
            http::{
                client::{BinanceFuturesHttpClient, BinanceFuturesInstrument},
                error::BinanceFuturesHttpError,
                models::{BinanceFuturesCoinSymbol, BinanceFuturesUsdSymbol},
            },
            websocket::streams::dispatch::dispatch_user_stream_message,
        },
    };

    #[rstest]
    fn test_ws_build_params_protects_credentials() {
        let params = WsBuildParams {
            product_type: BinanceProductType::UsdM,
            environment: BinanceEnvironment::Live,
            api_key: SecretString::from("test-api-key"),
            api_secret: SecretString::from("test-api-secret"),
            private_base_url: "wss://fstream.binance.com".to_string(),
            transport_backend: TransportBackend::default(),
            proxy_url: Some(SecretString::from("http://user:password@proxy:8080")),
            socket_factory: SocketControlFactory::new(*BINANCE_CLIENT_ID, Some(*BINANCE_VENUE)),
        };

        assert_eq!(format!("{:?}", params.api_key), REDACTED);
        assert_eq!(format!("{:?}", params.api_secret), REDACTED);
        assert_eq!(
            format!("{:?}", params.proxy_url),
            format!("Some({REDACTED})")
        );
        assert_eq!(params.private_base_url, "wss://fstream.binance.com");
    }

    #[rstest]
    fn test_listen_key_redacts_debug() {
        let key = SecretString::from("listen-key-secret".to_string());

        assert_eq!(key.expose_secret(), "listen-key-secret");
        assert_eq!(format!("{key:?}"), REDACTED);
    }

    #[derive(Clone, Copy)]
    enum RecoveryServerMode {
        MissingRegular,
        MissingAlgo,
        FailedQueries,
    }

    async fn recovery_response(State(mode): State<RecoveryServerMode>, uri: Uri) -> Response {
        if matches!(mode, RecoveryServerMode::FailedQueries) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"code": -1, "msg": "test query failure"})),
            )
                .into_response();
        }

        let body = if uri.path().ends_with("/openOrders") {
            match mode {
                RecoveryServerMode::MissingRegular => json!([{
                    "symbol": "NEWUSDT",
                    "orderId": 1,
                    "clientOrderId": "external-regular",
                    "origQty": "1",
                    "executedQty": "0",
                    "price": "1",
                    "status": "NEW",
                    "timeInForce": "GTC",
                    "type": "LIMIT",
                    "side": "BUY",
                    "positionSide": "LONG"
                }]),
                RecoveryServerMode::MissingAlgo => json!([]),
                RecoveryServerMode::FailedQueries => unreachable!(),
            }
        } else {
            match mode {
                RecoveryServerMode::MissingRegular => json!([]),
                RecoveryServerMode::MissingAlgo => json!([{
                    "algoId": 2,
                    "clientAlgoId": "external-algo",
                    "algoType": "CONDITIONAL",
                    "orderType": "STOP_MARKET",
                    "symbol": "ALGOUSDT",
                    "side": "SELL",
                    "positionSide": "SHORT",
                    "quantity": "1",
                    "algoStatus": "NEW",
                    "triggerPrice": "1"
                }]),
                RecoveryServerMode::FailedQueries => unreachable!(),
            }
        };

        (StatusCode::OK, Json(body)).into_response()
    }

    async fn start_recovery_server(mode: RecoveryServerMode) -> (String, JoinHandle<()>) {
        let app = Router::new()
            .fallback(get(recovery_response))
            .with_state(mode);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();

        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        (format!("http://{address}"), task)
    }

    fn recovery_context(
        base_url: String,
    ) -> (
        RecoveryCtx,
        tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    ) {
        let clock = get_atomic_clock_realtime();
        let account_id = AccountId::from("BINANCE-001");
        let http_client = BinanceFuturesHttpClient::new(
            BinanceProductType::UsdM,
            BinanceEnvironment::Live,
            clock,
            Some("test-api-key".to_string()),
            Some("test-api-secret".to_string()),
            Some(base_url),
            None,
            Some(1),
            None,
            false,
        )
        .unwrap();

        let mut emitter = ExecutionEventEmitter::new(
            clock,
            TraderId::from("TESTER-001"),
            account_id,
            AccountType::Margin,
            None,
        );

        let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel();
        emitter.set_sender(event_tx);
        let (recovery_tx, _recovery_rx) = tokio::sync::mpsc::unbounded_channel();

        let dispatch_ctx = Arc::new(DispatchCtx {
            recovery: Mutex::default(),
            emitter,
            http_client: http_client.clone(),
            account_id,
            product_type: BinanceProductType::UsdM,
            clock,
            dispatch_state: Arc::new(WsDispatchState::default()),
            triggered_algo_ids: Arc::new(AtomicSet::<ClientOrderId>::new()),
            use_position_ids: true,
            default_taker_fee: Decimal::new(4, 4),
            bnfcr_currency: Currency::USDT(),
            treat_expired_as_canceled: false,
            use_trade_lite: false,
            seen_trade_ids: Arc::new(Mutex::new(FifoCache::new())),
            cancellation_token: CancellationToken::new(),
        });

        let mut report_client = test_report_client("http://127.0.0.1:1".into());
        report_client.http_client = http_client;

        let context = RecoveryCtx {
            report_client,
            listen_key: Arc::new(RwLock::new(None)),
            recovery_listen_key: Arc::new(RwLock::new(None)),
            ws_client: Arc::new(Mutex::new(None)),
            ws_task: Arc::new(tokio::sync::Mutex::new(TaskSlot::new())),
            recovery_lock: Arc::new(tokio::sync::Mutex::new(())),
            ws_build_params: WsBuildParams {
                product_type: BinanceProductType::UsdM,
                environment: BinanceEnvironment::Live,
                api_key: SecretString::from("test-api-key"),
                api_secret: SecretString::from("test-api-secret"),
                private_base_url: "ws://127.0.0.1:1".to_string(),
                transport_backend: TransportBackend::default(),
                proxy_url: None,
                socket_factory: SocketControlFactory::new(*BINANCE_CLIENT_ID, Some(*BINANCE_VENUE)),
            },
            dispatch_ctx,
            recovery_tx,
        };

        (context, event_rx)
    }

    async fn request_open_order_snapshot(ctx: &RecoveryCtx) -> anyhow::Result<OpenOrderSnapshot> {
        Ok(OpenOrderSnapshot {
            tracked: tracked_orders(&ctx.dispatch_ctx),
            reports: request_open_order_reports(ctx).await?,
        })
    }

    #[rstest]
    #[tokio::test]
    async fn test_recovery_resumes_after_uncommitted_listen_key_expires() {
        let creations = Arc::new(AtomicUsize::new(0));
        let create_count = creations.clone();
        let create = move || {
            let count = create_count.clone();
            async move {
                let index = count.fetch_add(1, Ordering::SeqCst) + 1;
                Json(json!({"listenKey": format!("recovery-key-{index}")}))
            }
        };

        let query_count = creations.clone();
        let query = move || {
            let count = query_count.clone();
            async move {
                if count.load(Ordering::SeqCst) == 1 {
                    (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({"code": -1000, "msg": "Unavailable"})),
                    )
                } else {
                    (StatusCode::OK, Json(json!([])))
                }
            }
        };

        let app = Router::new()
            .route("/fapi/v1/listenKey", post(create).delete(|| async {
                (StatusCode::BAD_REQUEST, Json(json!({"code": -1125, "msg": "This listenKey does not exist."})))
            }))
            .route("/fapi/v1/openOrders", get(query.clone()))
            .route("/fapi/v1/openAlgoOrders", get(query))
            .route("/fapi/v1/order",get(|| async {Json(venue_order("O-1","FILLED","10",2_000))}))
            .route("/fapi/v1/userTrades",get(|| async {Json(json!([venue_trade(1,"10")]))}))
            .route("/ws", get(|upgrade: WebSocketUpgrade| async move {
                upgrade.on_upgrade(|mut socket| async move {
                    let payload = include_str!("../../../../test_data/futures/user_data_json/account_update_funding_fee_usdm.json");
                    socket.send(Message::Text(payload.into())).await.unwrap();

                    while socket.recv().await.is_some() {}
                })
            }));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();

        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (mut ctx, mut events) = recovery_context(format!("http://{address}"));
        ctx.ws_build_params.private_base_url = format!("ws://{address}/ws");

        let id = ClientOrderId::from("O-1");
        track_order(&ctx, id, OrderType::Limit);
        ctx.report_client
            .http_client
            .cache_reconciliation_instrument(crypto_perpetual_ethusdt().into());
        let first = recover_user_data_stream(&ctx, |_, _, _| {}).await;
        ctx.dispatch_ctx.dispatch_state.cleanup_terminal(id);
        assert!(format!("{:#}", first.unwrap_err()).contains("both REST queries returned errors"));
        assert_eq!(
            ctx.recovery_listen_key
                .read()
                .as_ref()
                .unwrap()
                .expose_secret(),
            "recovery-key-1"
        );

        let (messages_tx, mut messages_rx) = tokio::sync::mpsc::unbounded_channel();

        let recovered = tokio::time::timeout(
            Duration::from_secs(5),
            recover_user_data_stream(&ctx, move |message, _, _| {
                messages_tx.send(message).unwrap();
            }),
        )
        .await
        .unwrap();

        recovered.unwrap();
        assert!(
            matches!(events.try_recv(), Ok(ExecutionEvent::Report(ExecutionReport::OrderWithFills(order,fills)))
            if order.client_order_id == Some(id) && fills.len()==1 && fills[0].trade_id==TradeId::from("1"))
        );

        assert_eq!(creations.load(Ordering::SeqCst), 2);
        assert!(ctx.recovery_listen_key.read().is_none());
        assert_eq!(
            ctx.listen_key.read().as_ref().unwrap().expose_secret(),
            "recovery-key-2"
        );
        let message = tokio::time::timeout(Duration::from_secs(5), messages_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            message,
            BinanceFuturesWsStreamsMessage::AccountUpdate(_)
        ));

        ctx.dispatch_ctx.cancellation_token.cancel();
        let mut ws = ctx.ws_client.lock().take().unwrap();
        ws.close().await.unwrap();
        let mut task = ctx.ws_task.lock().await;
        finish_task(&mut task, Duration::from_secs(1), Duration::from_secs(1)).await;
        server.abort();
    }

    #[rstest]
    #[case::closed(StatusCode::OK, 0)]
    #[case::absent(StatusCode::BAD_REQUEST, -1125)]
    #[tokio::test]
    async fn test_close_recovery_key_preserves_replacement(
        #[case] status: StatusCode,
        #[case] code: i64,
        #[values(false, true)] replace: bool,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (ctx, _events) = recovery_context(format!("http://{address}"));
        *ctx.recovery_listen_key.write() = Some(SecretString::from("old-key"));
        let pending = ctx.recovery_listen_key.clone();
        let app = Router::new().route(
            "/fapi/v1/listenKey",
            axum::routing::delete(move || {
                let pending = pending.clone();

                async move {
                    if replace {
                        *pending.write() = Some(SecretString::from("replacement-key"));
                    }

                    (status, Json(json!({"code": code, "msg": "venue response"})))
                }
            }),
        );

        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let result = close_recovery_listen_key(&ctx).await;
        server.abort();

        result.unwrap();
        assert_eq!(
            ctx.recovery_listen_key
                .read()
                .as_ref()
                .map(SecretString::expose_secret),
            replace.then_some("replacement-key"),
        );
    }

    #[rstest]
    #[case::permission(StatusCode::UNAUTHORIZED, -2015)]
    #[case::throttled(StatusCode::TOO_MANY_REQUESTS, -1003)]
    #[case::unavailable(StatusCode::SERVICE_UNAVAILABLE, -1000)]
    #[tokio::test]
    async fn test_close_recovery_key_preserves_pending_on_other_venue_error(
        #[case] status: StatusCode,
        #[case] code: i64,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();

        let app = Router::new().route(
            "/fapi/v1/listenKey",
            axum::routing::delete(move || async move {
                (status, Json(json!({"code": code, "msg": "failure"})))
            }),
        );

        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (ctx, _events) = recovery_context(format!("http://{address}"));
        *ctx.recovery_listen_key.write() = Some(SecretString::from("pending-key"));

        let result = close_recovery_listen_key(&ctx).await;
        server.abort();

        assert!(matches!(
            result.unwrap_err().root_cause().downcast_ref::<BinanceFuturesHttpError>(),
            Some(BinanceFuturesHttpError::BinanceError { code: actual, .. }) if *actual == code
        ));
        assert_eq!(
            ctx.recovery_listen_key
                .read()
                .as_ref()
                .unwrap()
                .expose_secret(),
            "pending-key",
        );
    }

    #[rstest]
    #[tokio::test]
    async fn test_close_recovery_key_preserves_pending_on_transport_failure(
        #[values(false, true)] timeout: bool,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();

            if timeout {
                std::future::pending::<()>().await;
            }

            drop(stream);
        });

        let (ctx, _events) = recovery_context(format!("http://{address}"));

        // An empty slot must not send a request to the waiting server
        close_recovery_listen_key(&ctx).await.unwrap();
        *ctx.recovery_listen_key.write() = Some(SecretString::from("pending-key"));
        let result = tokio::time::timeout(Duration::from_secs(5), close_recovery_listen_key(&ctx))
            .await
            .unwrap();
        server.abort();

        let e = result.unwrap_err();
        let root = e
            .root_cause()
            .downcast_ref::<BinanceFuturesHttpError>()
            .unwrap();

        if timeout {
            assert!(matches!(root, BinanceFuturesHttpError::Timeout(_)));
        } else {
            assert!(matches!(root, BinanceFuturesHttpError::NetworkError(_)));
        }

        assert_eq!(
            ctx.recovery_listen_key
                .read()
                .as_ref()
                .unwrap()
                .expose_secret(),
            "pending-key",
        );
    }

    fn usdm_instrument(symbol: &str, quantity_precision: i32) -> BinanceFuturesInstrument {
        BinanceFuturesInstrument::UsdM(BinanceFuturesUsdSymbol {
            symbol: Ustr::from(symbol),
            pair: Ustr::from(symbol),
            contract_type: "PERPETUAL".to_string(),
            delivery_date: 4_133_404_800_000,
            onboard_date: 1_569_398_400_000,
            status: BinanceTradingStatus::Trading,
            maint_margin_percent: "2.5000".to_string(),
            required_margin_percent: "5.0000".to_string(),
            base_asset: Ustr::from("BTC"),
            quote_asset: Ustr::from("USDT"),
            margin_asset: Ustr::from("USDT"),
            price_precision: 2,
            quantity_precision,
            base_asset_precision: 8,
            quote_precision: 8,
            underlying_type: None,
            underlying_sub_type: vec![],
            settle_plan: None,
            trigger_protect: None,
            liquidation_fee: None,
            market_take_bound: None,
            order_types: vec![],
            time_in_force: vec![],
            filters: vec![json!({})],
        })
    }

    fn coinm_instrument(symbol: &str, quantity_precision: i32) -> BinanceFuturesInstrument {
        BinanceFuturesInstrument::CoinM(BinanceFuturesCoinSymbol {
            symbol: Ustr::from(symbol),
            pair: Ustr::from("BTCUSD"),
            contract_type: "PERPETUAL".to_string(),
            delivery_date: 4_133_404_800_000,
            onboard_date: 1_569_398_400_000,
            contract_status: Some(BinanceContractStatus::Trading),
            contract_size: 100,
            maint_margin_percent: "2.5000".to_string(),
            required_margin_percent: "5.0000".to_string(),
            base_asset: Ustr::from("BTC"),
            quote_asset: Ustr::from("USD"),
            margin_asset: Ustr::from("BTC"),
            price_precision: 1,
            quantity_precision,
            base_asset_precision: 8,
            quote_precision: 8,
            equal_qty_precision: None,
            trigger_protect: None,
            market_take_bound: None,
            liquidation_fee: None,
            order_types: vec![],
            time_in_force: vec![],
            filters: vec![],
        })
    }

    #[rstest]
    #[case(
        RecoveryServerMode::MissingRegular,
        "failed to resolve open order NEWUSDT during recovery reconcile",
        "missing instrument metadata for NEWUSDT-PERP.BINANCE"
    )]
    #[case(
        RecoveryServerMode::MissingAlgo,
        "failed to resolve open algo order ALGOUSDT during recovery reconcile",
        "missing instrument metadata for ALGOUSDT-PERP.BINANCE"
    )]
    #[tokio::test]
    async fn test_recovery_reconcile_fails_orders_with_unresolved_metadata(
        #[case] mode: RecoveryServerMode,
        #[case] expected_error: &str,
        #[case] expected_root_cause: &str,
    ) {
        let (base_url, server_task) = start_recovery_server(mode).await;
        let (context, mut event_rx) = recovery_context(base_url);

        let error = request_open_order_snapshot(&context).await.err().unwrap();
        let event = event_rx.try_recv();
        server_task.abort();

        assert_eq!(error.to_string(), expected_error);
        assert_eq!(error.root_cause().to_string(), expected_root_cause);
        assert!(event.is_err());
    }

    #[rstest]
    #[case(
        RecoveryServerMode::MissingRegular,
        "NEWUSDT",
        "NEWUSDT-PERP.BINANCE-LONG"
    )]
    #[case(
        RecoveryServerMode::MissingAlgo,
        "ALGOUSDT",
        "ALGOUSDT-PERP.BINANCE-SHORT"
    )]
    #[tokio::test]
    async fn test_recovery_reconcile_includes_position_id(
        #[case] mode: RecoveryServerMode,
        #[case] symbol: &str,
        #[case] expected_position_id: &str,
        #[values(false, true)] parsed: bool,
    ) {
        let (base_url, server_task) = start_recovery_server(mode).await;
        let (context, mut event_rx) = recovery_context(base_url);
        let instrument_id = format_instrument_id(&Ustr::from(symbol), BinanceProductType::UsdM);

        if parsed {
            let mut definition = crypto_perpetual_ethusdt();
            definition.id = instrument_id;
            definition.raw_symbol = symbol.into();
            definition.price_precision = 4;
            definition.price_increment = Price::from("0.0001");
            context
                .report_client
                .http_client
                .cache_reconciliation_instrument(definition.into());
        } else {
            context
                .report_client
                .http_client
                .instruments_cache()
                .insert(Ustr::from(symbol), usdm_instrument(symbol, 3));
        }

        let client_order_id = ClientOrderId::from(match mode {
            RecoveryServerMode::MissingRegular => "external-regular",
            RecoveryServerMode::MissingAlgo => "external-algo",
            RecoveryServerMode::FailedQueries => unreachable!(),
        });

        context.dispatch_ctx.dispatch_state.order_identities.insert(
            client_order_id,
            OrderIdentity {
                instrument_id,
                strategy_id: StrategyId::from("RECOVERY-001"),
                order_side: OrderSide::Buy,
                order_type: OrderType::Limit,
                price: None,
                quantity: Quantity::from(1),
                is_quote_quantity: false,
                venue_position_id: None,
            },
        );

        let snapshot = request_open_order_snapshot(&context).await.unwrap();
        let missing = request_missing_order_reports(&context, &snapshot).await;
        emit_recovered_reports(&context, snapshot, missing, std::iter::empty(), |_| {}).await;
        let event = event_rx.try_recv().unwrap();
        server_task.abort();

        let ExecutionEvent::Report(ExecutionReport::Order(report)) = event else {
            panic!("Expected recovery order status report, was {event:?}");
        };

        assert!(
            context
                .dispatch_ctx
                .dispatch_state
                .has_emitted_accepted(&client_order_id)
        );
        let report_price = report.price.or(report.trigger_price).unwrap();
        assert_eq!(report.instrument_id, instrument_id);
        assert_eq!(report_price.precision, if parsed { 4 } else { 2 });
        assert_eq!(
            report.venue_position_id,
            Some(PositionId::from(expected_position_id)),
        );
    }

    #[rstest]
    #[tokio::test]
    async fn test_recovery_reconcile_fails_when_both_queries_fail() {
        let (base_url, server_task) =
            start_recovery_server(RecoveryServerMode::FailedQueries).await;
        let (context, _event_rx) = recovery_context(base_url);

        let error = request_open_order_snapshot(&context).await.err().unwrap();
        server_task.abort();

        assert_eq!(
            error.to_string(),
            "recovery reconcile failed: both REST queries returned errors"
        );
    }

    #[rstest]
    #[tokio::test]
    async fn test_recovery_reconcile_queries_tracked_orders_missing_from_open_lists(
        #[values(false, true)] open_orders_fail: bool,
    ) {
        let filled_id = ClientOrderId::from("O-FILLED");
        let filled_venue_id = encode_broker_id(&filled_id, BINANCE_NAUTILUS_FUTURES_BROKER_ID);
        let order = move |uri: Uri| {
            let filled_venue_id = filled_venue_id.clone();

            async move {
                let query = uri.query().unwrap_or_default();
                if !query.contains(&format!("origClientOrderId={filled_venue_id}")) {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({"code": -2013, "msg": "Order does not exist."})),
                    )
                        .into_response();
                }

                Json(json!({
                    "symbol": "ETHUSDT",
                    "orderId": 7,
                    "clientOrderId": filled_venue_id,
                    "origQty": "1",
                    "executedQty": "1",
                    "avgPrice": "1",
                    "price": "1",
                    "status": "FILLED",
                    "timeInForce": "GTC",
                    "type": "LIMIT",
                    "side": "BUY",
                    "positionSide": "BOTH",
                    "reduceOnly": true
                }))
                .into_response()
            }
        };

        let app = Router::new()
            .route(
                "/fapi/v1/openOrders",
                get(move || async move {
                    if open_orders_fail {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(json!({"code": -1, "msg": "test query failure"})),
                        )
                            .into_response();
                    }

                    Json(json!([])).into_response()
                }),
            )
            .route("/fapi/v1/openAlgoOrders", get(|| async { Json(json!([])) }))
            .route(
                "/fapi/v1/userTrades",
                get(|| async { Json(vec![venue_trade(1, "1")]) }),
            )
            .route("/fapi/v1/order", get(order));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();

        let server_task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (context, mut event_rx) = recovery_context(format!("http://{address}"));

        let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
        let mut definition = crypto_perpetual_ethusdt();
        definition.id = instrument_id;
        context
            .report_client
            .http_client
            .cache_reconciliation_instrument(definition.into());

        // One order filled during the gap, one submit the venue has not seen yet
        for client_order_id in [filled_id, ClientOrderId::from("O-INFLIGHT")] {
            context.dispatch_ctx.dispatch_state.order_identities.insert(
                client_order_id,
                OrderIdentity {
                    instrument_id,
                    strategy_id: StrategyId::from("RECOVERY-001"),
                    order_side: OrderSide::Buy,
                    order_type: OrderType::Limit,
                    price: None,
                    quantity: Quantity::from(1),
                    is_quote_quantity: false,
                    venue_position_id: None,
                },
            );
        }

        let snapshot = request_open_order_snapshot(&context).await.unwrap();
        let missing = request_missing_order_reports(&context, &snapshot).await;
        emit_recovered_reports(&context, snapshot, missing, std::iter::empty(), |_| {}).await;
        let event = event_rx.try_recv().unwrap();
        let extra = event_rx.try_recv();
        server_task.abort();

        let ExecutionEvent::Report(ExecutionReport::OrderWithFills(report, fills)) = event else {
            panic!("Expected recovery order status report, was {event:?}");
        };

        assert_eq!(report.client_order_id, Some(filled_id));
        assert_eq!(report.order_status, OrderStatus::Filled);
        assert_eq!(report.filled_qty, report.quantity);
        assert!(report.reduce_only);
        assert_eq!(fills.len(), 1);
        assert_eq!(fills[0].trade_id, TradeId::from("1"));
        assert_eq!(fills[0].last_qty, Quantity::from("1.000"));
        assert_eq!(fills[0].last_px, Price::from("2000.00"));
        assert_eq!(fills[0].commission, Money::from("0.01 USDT"));
        assert!(extra.is_err(), "unexpected extra event: {extra:?}");
    }

    /// Mock venue whose order state can change when the replacement stream subscribes.
    struct GapVenue {
        open_at_connect: Value,
        open: Value,
        /// Answer once the old stream has drained, null when the request fails. Defaults to `open`.
        open_after_drain: Option<Value>,
        orders: Vec<Value>,
        trades: Vec<Value>,
        /// Answers to the first order queries, null for an unknown order.
        stale_orders: Vec<Value>,
        algo_orders: Vec<Value>,
        open_algo: Value,
        open_algo_after_drain: Option<Value>,
        stream: Vec<Value>,
        connected: AtomicBool,
        open_queried: AtomicBool,
        old_stream_drained: AtomicBool,
        order_queries: AtomicUsize,
    }

    impl Default for GapVenue {
        fn default() -> Self {
            Self {
                open_at_connect: json!([]),
                open: json!([]),
                open_after_drain: None,
                orders: Vec::new(),
                trades: Vec::new(),
                stale_orders: Vec::new(),
                algo_orders: Vec::new(),
                open_algo: json!([]),
                open_algo_after_drain: None,
                stream: Vec::new(),
                connected: AtomicBool::new(false),
                open_queried: AtomicBool::new(false),
                old_stream_drained: AtomicBool::new(false),
                order_queries: AtomicUsize::new(0),
            }
        }
    }

    async fn gap_venue_get(State(venue): State<Arc<GapVenue>>, uri: Uri) -> Response {
        let query = uri.query().unwrap_or_default();

        let find = |orders: &[Value], keys: [(&str, &str); 2]| {
            orders
                .iter()
                .find(|order| {
                    keys.iter().any(|(param, field)| {
                        let value = order[field].to_string();
                        query
                            .split('&')
                            .any(|pair| pair == format!("{param}={}", value.trim_matches('"')))
                    })
                })
                .cloned()
        };

        let drained = venue.old_stream_drained.load(Ordering::SeqCst);

        let order = match uri.path() {
            "/fapi/v1/openOrders" if venue.connected.load(Ordering::SeqCst) => {
                venue.open_queried.store(true, Ordering::SeqCst);

                match &venue.open_after_drain {
                    Some(open) if drained => (!open.is_null()).then(|| open.clone()),
                    _ => Some(venue.open.clone()),
                }
            }
            "/fapi/v1/openOrders" => Some(venue.open_at_connect.clone()),
            "/fapi/v1/openAlgoOrders" => {
                let fails = drained && venue.open_after_drain == Some(Value::Null);

                match &venue.open_algo_after_drain {
                    Some(open) if drained => Some(open.clone()),
                    _ => (!fails).then(|| venue.open_algo.clone()),
                }
            }
            "/fapi/v1/userTrades" => Some(json!(venue.trades)),
            "/fapi/v1/algoOrder" => find(
                if venue.algo_orders.is_empty() {
                    venue.open_algo.as_array().unwrap()
                } else {
                    &venue.algo_orders
                },
                [("clientAlgoId", "clientAlgoId"), ("algoId", "algoId")],
            ),
            "/fapi/v1/order" => {
                let index = venue.order_queries.fetch_add(1, Ordering::SeqCst);
                match venue.stale_orders.get(index) {
                    Some(order) => (!order.is_null()).then(|| order.clone()),
                    None => find(
                        &venue.orders,
                        [
                            ("origClientOrderId", "clientOrderId"),
                            ("orderId", "orderId"),
                        ],
                    ),
                }
            }
            _ => None,
        };

        match order {
            Some(order) => Json(order).into_response(),
            None => (
                StatusCode::BAD_REQUEST,
                Json(json!({"code": -2013, "msg": "Order does not exist."})),
            )
                .into_response(),
        }
    }

    async fn start_gap_venue(
        venue: GapVenue,
    ) -> (
        Arc<GapVenue>,
        RecoveryCtx,
        tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
        JoinHandle<()>,
    ) {
        let venue = Arc::new(venue);

        let app = Router::new()
            .route(
                "/fapi/v1/listenKey",
                post(|| async { Json(json!({"listenKey": "recovery-key"})) }),
            )
            .route(
                "/ws",
                get(
                    |State(venue): State<Arc<GapVenue>>, upgrade: WebSocketUpgrade| async move {
                        venue.connected.store(true, Ordering::SeqCst);
                        upgrade.on_upgrade(move |mut socket| async move {
                            for event in &venue.stream {
                                let text = event.to_string();
                                socket.send(Message::Text(text.into())).await.unwrap();
                            }

                            while socket.recv().await.is_some() {}
                        })
                    },
                ),
            )
            .fallback(get(gap_venue_get))
            .with_state(venue.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();

        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (mut ctx, events) = recovery_context(format!("http://{address}"));
        ctx.ws_build_params.private_base_url = format!("ws://{address}/ws");
        ctx.report_client
            .http_client
            .cache_reconciliation_instrument(crypto_perpetual_ethusdt().into());

        (venue, ctx, events, server)
    }

    fn track_order(ctx: &RecoveryCtx, client_order_id: ClientOrderId, order_type: OrderType) {
        ctx.dispatch_ctx.dispatch_state.order_identities.insert(
            client_order_id,
            OrderIdentity {
                instrument_id: crypto_perpetual_ethusdt().id,
                strategy_id: StrategyId::from("RECOVERY-001"),
                order_side: OrderSide::Buy,
                order_type,
                price: None,
                quantity: Quantity::from("10.000"),
                is_quote_quantity: false,
                venue_position_id: None,
            },
        );

        ctx.dispatch_ctx
            .dispatch_state
            .insert_accepted(client_order_id);
    }

    fn venue_order(client_order_id: &str, status: &str, filled: &str, update: i64) -> Value {
        json!({
            "symbol": "ETHUSDT",
            "orderId": 7,
            "clientOrderId": encode_broker_id(
                &ClientOrderId::from(client_order_id),
                BINANCE_NAUTILUS_FUTURES_BROKER_ID,
            ),
            "origQty": "10",
            "executedQty": filled,
            "avgPrice": "2000",
            "price": "2000",
            "status": status,
            "timeInForce": "GTC",
            "type": "LIMIT",
            "side": "BUY",
            "positionSide": "BOTH",
            "time": 1_000,
            "updateTime": update,
        })
    }

    fn venue_trade(id: i64, qty: &str) -> Value {
        json!({
            "symbol": "ETHUSDT", "orderId": 7, "id": id, "qty": qty, "price": "2000",
            "realizedPnl": "0", "side": "BUY", "positionSide": "BOTH", "time": 1_000 + id,
            "buyer": true, "maker": true, "commission": "0.01", "commissionAsset": "USDT"
        })
    }

    fn stream_update(
        client_order_id: &str,
        execution: &str,
        status: &str,
        trade_id: i64,
        (last, cumulative): (&str, &str),
    ) -> Value {
        json!({
            "e": "ORDER_TRADE_UPDATE", "T": 3_000, "E": 3_000,
            "o": {
                "s": "ETHUSDT",
                "c": encode_broker_id(
                    &ClientOrderId::from(client_order_id),
                    BINANCE_NAUTILUS_FUTURES_BROKER_ID,
                ),
                "S": "BUY", "o": "LIMIT", "f": "GTC", "q": "10", "p": "2000", "ap": "2000",
                "sp": "0", "x": execution, "X": status, "i": 7, "l": last, "z": cumulative,
                "L": "2000", "N": "USDT", "n": "0.01", "T": 3_000, "t": trade_id, "b": "0",
                "a": "0", "m": true, "R": false, "wt": "CONTRACT_PRICE", "ot": "LIMIT",
                "ps": "BOTH", "cp": false, "AP": "0", "cr": "0", "pP": false, "si": 0, "ss": 0,
                "rp": "0", "V": "EXPIRE_TAKER"
            }
        })
    }

    fn stream_trade_lite(client_order_id: &str, trade_id: i64, last: &str) -> Value {
        json!({
            "e": "TRADE_LITE", "E": 3_000, "T": 3_000, "s": "ETHUSDT",
            "c": encode_broker_id(
                &ClientOrderId::from(client_order_id),
                BINANCE_NAUTILUS_FUTURES_BROKER_ID,
            ),
            "S": "BUY", "q": "10", "p": "2000", "i": 7, "l": last, "L": "2000", "t": trade_id,
            "m": true
        })
    }

    fn register_cancel(ctx: &RecoveryCtx, client_order_id: ClientOrderId) {
        ctx.dispatch_ctx
            .dispatch_state
            .register_cancels(std::iter::once(CancelTarget {
                client_order_id,
                instrument_id: crypto_perpetual_ethusdt().id,
                venue_order_id: None,
            }));
    }

    /// Events the engine already holds after a cancel request, and its rejection if `rejected`.
    fn cancel_events(client_order_id: ClientOrderId, rejected: bool) -> Vec<ExecutionEvent> {
        let trader_id = TraderId::from("TESTER-001");
        let strategy_id = StrategyId::from("RECOVERY-001");
        let instrument_id = crypto_perpetual_ethusdt().id;
        let account_id = AccountId::from("BINANCE-001");
        let venue_order_id = VenueOrderId::from("7");
        let mut events = vec![ExecutionEvent::Order(OrderEventAny::PendingCancel(
            OrderPendingCancelSpec::builder()
                .trader_id(trader_id)
                .strategy_id(strategy_id)
                .instrument_id(instrument_id)
                .client_order_id(client_order_id)
                .account_id(account_id)
                .venue_order_id(venue_order_id)
                .build(),
        ))];

        if rejected {
            events.push(ExecutionEvent::Order(OrderEventAny::CancelRejected(
                OrderCancelRejectedSpec::builder()
                    .trader_id(trader_id)
                    .strategy_id(strategy_id)
                    .instrument_id(instrument_id)
                    .client_order_id(client_order_id)
                    .reason("REJECTED".into())
                    .venue_order_id(venue_order_id)
                    .account_id(account_id)
                    .build(),
            )));
        }

        events
    }

    /// Applies emitted events to an engine as the live node would. The engine holds the accepted
    /// order unless `order_type` is `None`.
    fn apply_to_engine(
        client_order_id: &str,
        order_type: Option<OrderType>,
        events: &[ExecutionEvent],
    ) -> Rc<RefCell<Cache>> {
        apply_to_engine_with_venue_id(client_order_id, order_type, events, VenueOrderId::from("7"))
    }

    fn apply_to_engine_with_venue_id(
        client_order_id: &str,
        order_type: Option<OrderType>,
        events: &[ExecutionEvent],
        venue_order_id: VenueOrderId,
    ) -> Rc<RefCell<Cache>> {
        let instrument = crypto_perpetual_ethusdt();
        let account_id = AccountId::from("BINANCE-001");
        let (client, cache) = test_execution_client("http://127.0.0.1:1".into());

        let mut engine = ExecutionEngine::new(
            Rc::new(RefCell::new(VirtualClock::new())),
            cache.clone(),
            None,
        );

        engine.register_client(Box::new(client)).unwrap();
        engine.register_oms_type(StrategyId::from("EXTERNAL"), OmsType::Netting);
        let mut account = margin_account_state();
        account.account_id = account_id;
        cache
            .borrow_mut()
            .add_account(MarginAccount::new(account, true).into())
            .unwrap();
        cache
            .borrow_mut()
            .add_instrument(instrument.into())
            .unwrap();

        if let Some(order_type) = order_type {
            let mut builder = OrderTestBuilder::new(order_type);
            builder
                .trader_id(TraderId::from("TESTER-001"))
                .strategy_id(StrategyId::from("RECOVERY-001"))
                .instrument_id(crypto_perpetual_ethusdt().id)
                .client_order_id(ClientOrderId::from(client_order_id))
                .side(OrderSide::Buy)
                .quantity(Quantity::from("10.000"));

            if matches!(order_type, OrderType::Limit | OrderType::StopLimit) {
                builder.price(Price::from("2000.00"));
            }

            if is_algo_order_type(order_type) {
                builder.trigger_price(Price::from("2000.00"));
            }

            let order = builder.build();
            cache
                .borrow_mut()
                .add_order(order.clone(), None, None, false)
                .unwrap();
            engine.process(&TestOrderEventStubs::submitted(&order, account_id));
            engine.process(&TestOrderEventStubs::accepted(
                &order,
                account_id,
                venue_order_id,
            ));
        }

        if order_type.is_none()
            && matches!(events.first(),
            Some(ExecutionEvent::Report(ExecutionReport::OrderWithFills(report, _))) if report.reduce_only)
        {
            let instrument_id = crypto_perpetual_ethusdt().id;
            let opening = OrderFilledSpec::builder()
                .trader_id(TraderId::from("TESTER-001"))
                .strategy_id(StrategyId::from("EXTERNAL"))
                .instrument_id(instrument_id)
                .client_order_id(ClientOrderId::from("open-short"))
                .venue_order_id(VenueOrderId::from("100"))
                .account_id(account_id)
                .trade_id(TradeId::from("101"))
                .order_side(OrderSide::Sell)
                .last_qty(Quantity::from("8.000"))
                .last_px(Price::from("2001.00"))
                .currency(Currency::USDT())
                .position_id(PositionId::new(format!("{instrument_id}-EXTERNAL")))
                .build();
            let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
            let position = Position::new(&instrument, opening);
            cache
                .borrow_mut()
                .add_position(&position, OmsType::Netting)
                .unwrap();
        }

        for event in events {
            match event {
                ExecutionEvent::Order(event) => engine.process(event),
                ExecutionEvent::Report(report) => engine.reconcile_execution_report(report),
                other => panic!("Unexpected event {other:?}"),
            }
        }

        cache
    }

    /// Runs recovery, then dispatches everything the venue sent to the replacement stream.
    async fn recover_and_drain(
        ctx: &RecoveryCtx,
        events: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
        stream_events: usize,
    ) -> Vec<ExecutionEvent> {
        let dispatched = Arc::new(AtomicUsize::new(0));
        let count = dispatched.clone();
        recover_user_data_stream(ctx, move |message, ctx, recovery_tx| {
            dispatch_user_stream_message(message, ctx, recovery_tx);
            count.fetch_add(1, Ordering::SeqCst);
        })
        .await
        .unwrap();

        wait_until_async(
            || async { dispatched.load(Ordering::SeqCst) == stream_events },
            Duration::from_secs(5),
        )
        .await;

        std::iter::from_fn(|| events.try_recv().ok()).collect()
    }

    async fn recover_with_buffered_trades(
        ctx: &RecoveryCtx,
        events: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
        count: usize,
    ) -> Vec<ExecutionEvent> {
        let mut ws = build_and_connect_user_stream(&ctx.ws_build_params, "recovery-key")
            .await
            .unwrap();
        let buffered = tokio::time::timeout(
            Duration::from_secs(5),
            ws.stream().take(count).collect::<Vec<_>>(),
        )
        .await
        .unwrap();
        assert_eq!(buffered.len(), count);
        let snapshot = request_open_order_snapshot(ctx).await.unwrap();
        let missing = request_missing_order_reports(ctx, &snapshot).await;
        emit_recovered_reports(ctx, snapshot, missing, buffered.into_iter(), |message| {
            dispatch_user_stream_message(message, &ctx.dispatch_ctx, &ctx.recovery_tx);
        })
        .await;

        ws.close().await.unwrap();
        std::iter::from_fn(|| events.try_recv().ok()).collect()
    }

    /// Runs an old stream that delivers `updates` after recovery has queried the open orders.
    async fn spawn_old_stream(ctx: &RecoveryCtx, venue: Arc<GapVenue>, updates: Vec<Value>) {
        let old_stream = async_stream::stream! {
            wait_until_async(
                || async { venue.open_queried.load(Ordering::SeqCst) },
                Duration::from_secs(5),
            )
            .await;
            for update in updates {
                yield match update["e"].as_str().unwrap() {
                    "TRADE_LITE" => BinanceFuturesWsStreamsMessage::TradeLite(Box::new(
                        serde_json::from_value(update).unwrap(),
                    )),
                    "ALGO_UPDATE" => BinanceFuturesWsStreamsMessage::AlgoUpdate(Box::new(
                        serde_json::from_value(update).unwrap(),
                    )),
                    _ => BinanceFuturesWsStreamsMessage::OrderUpdate(Box::new(
                        serde_json::from_value(update).unwrap(),
                    )),
                };
            }
            venue.old_stream_drained.store(true, Ordering::SeqCst);
        };

        ctx.ws_task
            .lock()
            .await
            .spawn(run_user_stream_dispatch(
                old_stream,
                ctx.dispatch_ctx.clone(),
                ctx.recovery_tx.clone(),
                dispatch_user_stream_message,
            ))
            .unwrap();
    }

    fn reported_ids(events: &[ExecutionEvent]) -> Vec<ClientOrderId> {
        events
            .iter()
            .map(|event| match event {
                ExecutionEvent::Report(
                    ExecutionReport::Order(report) | ExecutionReport::OrderWithFills(report, _),
                ) => report.client_order_id.unwrap(),
                other => panic!("Expected order status report, was {other:?}"),
            })
            .collect()
    }

    #[rstest]
    #[case::closed("CANCELED", true)]
    #[case::open("PARTIALLY_FILLED", true)]
    #[case::external_open("PARTIALLY_FILLED", false)]
    #[tokio::test]
    async fn test_recovery_books_fill_once_when_replacement_stream_repeats_it(
        #[case] status: &str,
        #[case] tracked: bool,
        #[values(false, true)] use_trade_lite: bool,
    ) {
        let order = venue_order("O-1", status, "4", 3_000);
        let is_open = status == "PARTIALLY_FILLED";
        let mut stream = vec![
            stream_trade_lite("O-1", 1, "4"),
            stream_update("O-1", "TRADE", "PARTIALLY_FILLED", 1, ("4", "4")),
        ];

        // A trade after the snapshot is not in the report and must still count
        if is_open {
            stream.push(stream_trade_lite("O-1", 2, "1"));
            stream.push(stream_update(
                "O-1",
                "TRADE",
                "PARTIALLY_FILLED",
                2,
                ("1", "5"),
            ));
        } else {
            stream.push(stream_update("O-1", "CANCELED", "CANCELED", 0, ("0", "4")));
        }

        let stream_events = stream.len();

        let open = if is_open { json!([order]) } else { json!([]) };

        let (_venue, mut ctx, mut events, server) = start_gap_venue(GapVenue {
            trades: vec![venue_trade(1, "4")],
            open_at_connect: open.clone(),
            open,
            orders: vec![order],
            stream,
            ..Default::default()
        })
        .await;

        Arc::get_mut(&mut ctx.dispatch_ctx).unwrap().use_trade_lite = use_trade_lite;

        if tracked {
            track_order(&ctx, ClientOrderId::from("O-1"), OrderType::Limit);
        }

        let events = recover_and_drain(&ctx, &mut events, stream_events).await;
        server.abort();

        let cache = apply_to_engine("O-1", tracked.then_some(OrderType::Limit), &events);
        let cache = cache.borrow();
        let expected = Quantity::from(if is_open { "5.000" } else { "4.000" });
        let positions = cache.positions(None, None, None, None, None);
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].quantity, expected);
    }

    #[rstest]
    #[case::gap(false, false)]
    #[case::connecting(true, false)]
    #[case::before_poll(true, true)]
    #[tokio::test]
    async fn test_recovery_reports_order_filled_before_replacement_stream_connects(
        #[case] closed_during_connect: bool,
        #[case] before_poll: bool,
    ) {
        let (venue, mut ctx, mut events, server) = start_gap_venue(GapVenue {
            trades: if closed_during_connect {
                vec![venue_trade(1, "4"), venue_trade(2, "6")]
            } else {
                vec![venue_trade(1, "10")]
            },
            open_at_connect: json!([venue_order("O-1", "NEW", "0", 1_000)]),
            orders: vec![venue_order("O-1", "FILLED", "10", 2_000)],
            ..Default::default()
        })
        .await;

        track_order(&ctx, ClientOrderId::from("O-1"), OrderType::Limit);

        if before_poll {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            ctx.recovery_tx = tx;
            let frame = stream_update("O-1", "TRADE", "FILLED", 2, ("6", "10"));

            for message in [
                BinanceFuturesWsStreamsMessage::Reconnected(vec![]),
                BinanceFuturesWsStreamsMessage::OrderUpdate(Box::new(
                    serde_json::from_value(frame).unwrap(),
                )),
            ] {
                dispatch_user_stream_message(message, &ctx.dispatch_ctx, &ctx.recovery_tx);
            }

            rx.try_recv().unwrap();
        } else if closed_during_connect {
            venue.open_queried.store(true, Ordering::SeqCst);
            spawn_old_stream(
                &ctx,
                venue,
                vec![stream_update("O-1", "TRADE", "FILLED", 2, ("6", "10"))],
            )
            .await;
        }

        let events = recover_and_drain(&ctx, &mut events, 0).await;
        server.abort();

        let cache = apply_to_engine("O-1", Some(OrderType::Limit), &events);
        let cache = cache.borrow();
        let order = cache.order(&ClientOrderId::from("O-1")).unwrap();
        assert_eq!(order.status(), OrderStatus::Filled);

        let fees = if closed_during_connect {
            assert_eq!(
                order.trade_ids(),
                vec![&TradeId::from("2"), &TradeId::from("1")]
            );
            Money::from("0.02 USDT")
        } else {
            assert_eq!(order.trade_ids(), vec![&TradeId::from("1")]);
            Money::from("0.01 USDT")
        };

        assert_eq!(
            order.commissions().get(&Currency::USDT()).copied(),
            Some(fees)
        );
        assert_eq!(order.filled_qty(), Quantity::from("10.000"));
        let positions = cache.positions(None, None, None, None, None);
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].quantity, Quantity::from("10.000"));
    }

    #[rstest]
    #[case::no_trades(vec![])]
    #[case::incomplete(vec![venue_trade(1,"4")])]
    #[tokio::test]
    async fn test_recovery_leaves_unconfirmed_fill_for_replacement_stream(
        #[case] trades: Vec<Value>,
    ) {
        let (_venue, ctx, mut events, server) = start_gap_venue(GapVenue {
            trades,
            orders: vec![venue_order("O-1", "FILLED", "10", 2_000)],
            stream: vec![stream_update("O-1", "TRADE", "FILLED", 1, ("10", "10"))],
            ..Default::default()
        })
        .await;

        let id = ClientOrderId::from("O-1");
        track_order(&ctx, id, OrderType::Limit);

        let events = recover_and_drain(&ctx, &mut events, 1).await;
        server.abort();

        assert!(matches!(
            events.as_slice(),
            [ExecutionEvent::Order(OrderEventAny::Filled(_))]
        ));
        let cache = apply_to_engine("O-1", Some(OrderType::Limit), &events);
        let cache = cache.borrow();
        let order = cache.order(&id).unwrap();
        assert_eq!(order.filled_qty(), Quantity::from("10.000"));
        assert_eq!(order.trade_ids(), vec![&TradeId::from("1")]);
        assert_eq!(order.status(), OrderStatus::Filled);
    }

    #[rstest]
    #[tokio::test]
    async fn test_recovery_emits_reports_in_venue_time_order() {
        // The open order has the latest update, so emitting the open list first is wrong
        let closed: Vec<Value> = (1..=8)
            .map(|i| {
                let mut order = venue_order(&format!("O-{i}"), "FILLED", "10", 1_000 + i);
                order["orderId"] = json!(100 + i);
                order
            })
            .collect();

        let open = json!([venue_order("O-9", "PARTIALLY_FILLED", "4", 1_009)]);

        let (_venue, ctx, mut events, server) = start_gap_venue(GapVenue {
            trades: (1..=9)
                .map(|i| {
                    let mut trade = venue_trade(i, if i == 9 { "4" } else { "10" });
                    trade["orderId"] = json!(if i == 9 { 7 } else { 100 + i });
                    trade
                })
                .collect(),
            open_at_connect: open.clone(),
            open,
            orders: closed,
            ..Default::default()
        })
        .await;

        let expected: Vec<ClientOrderId> = (1..=9)
            .map(|i| ClientOrderId::from(format!("O-{i}").as_str()))
            .collect();

        for client_order_id in &expected {
            track_order(&ctx, *client_order_id, OrderType::Limit);
        }

        let events = recover_and_drain(&ctx, &mut events, 0).await;
        server.abort();

        assert_eq!(reported_ids(&events), expected);
    }

    #[rstest]
    #[case::filled("FILLED", "10", true)]
    #[case::canceled("CANCELED", "4", true)]
    #[case::nothing_lost("FILLED", "10", false)]
    #[tokio::test]
    async fn test_recovery_books_fills_once_when_old_stream_closes_order(
        #[case] status: &str,
        #[case] filled: &str,
        #[case] trade_lost: bool,
        #[values(false, true)] listed: bool,
        #[values(false, true)] use_trade_lite: bool,
    ) {
        let mut old_events = if status == "FILLED" {
            vec![
                stream_trade_lite("O-1", 2, "6"),
                stream_update("O-1", "TRADE", "FILLED", 2, ("6", "10")),
            ]
        } else {
            vec![stream_update("O-1", "CANCELED", "CANCELED", 0, ("0", "4"))]
        };

        // Trade 1 for 4 falls in the gap, unless the old stream delivers it
        if !trade_lost {
            old_events.splice(
                0..0,
                [
                    stream_trade_lite("O-1", 1, "4"),
                    stream_update("O-1", "TRADE", "PARTIALLY_FILLED", 1, ("4", "4")),
                ],
            );
        }

        let open = if listed {
            json!([venue_order("O-1", "PARTIALLY_FILLED", "4", 2_000)])
        } else {
            json!([])
        };

        let (venue, mut ctx, mut events, server) = start_gap_venue(GapVenue {
            trades: if status == "FILLED" {
                vec![venue_trade(1, "4"), venue_trade(2, "6")]
            } else {
                vec![venue_trade(1, "4")]
            },
            open_at_connect: open.clone(),
            open,
            orders: vec![venue_order("O-1", status, filled, 3_000)],
            stream: old_events.clone(),
            ..Default::default()
        })
        .await;

        Arc::get_mut(&mut ctx.dispatch_ctx).unwrap().use_trade_lite = use_trade_lite;
        track_order(&ctx, ClientOrderId::from("O-1"), OrderType::Limit);
        let stream_len = old_events.len();
        spawn_old_stream(&ctx, venue, old_events).await;

        let events = recover_and_drain(&ctx, &mut events, stream_len).await;
        server.abort();

        let cache = apply_to_engine("O-1", Some(OrderType::Limit), &events);
        let cache = cache.borrow();
        let order = cache.order(&ClientOrderId::from("O-1")).unwrap();
        let expected = Decimal::from_str(filled).unwrap();
        assert_eq!(order.filled_qty().as_decimal(), expected);
        assert!(order.is_closed());
        let positions = cache.positions(None, None, None, None, None);
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].quantity.as_decimal(), expected);
    }

    #[rstest]
    #[case::shows_order_open(1, false, 2, "4")]
    #[case::does_not_know_order(1, true, 2, "4")]
    #[case::never_shows_order_closed(5, false, 3, "0")]
    #[tokio::test]
    async fn test_recovery_queries_closed_order_again_when_rest_lags(
        #[case] stale_count: usize,
        #[case] unknown: bool,
        #[case] expected_queries: usize,
        #[case] expected_filled: &str,
    ) {
        let partial = venue_order("O-1", "PARTIALLY_FILLED", "4", 2_000);

        let stale = if unknown {
            Value::Null
        } else {
            partial.clone()
        };

        let canceled = stream_update("O-1", "CANCELED", "CANCELED", 0, ("0", "4"));

        let (venue, ctx, mut events, server) = start_gap_venue(GapVenue {
            trades: vec![venue_trade(1, "4")],
            open_at_connect: json!([partial.clone()]),
            open: json!([partial]),
            orders: vec![venue_order("O-1", "CANCELED", "4", 3_000)],
            stale_orders: vec![stale; stale_count],
            ..Default::default()
        })
        .await;

        track_order(&ctx, ClientOrderId::from("O-1"), OrderType::Limit);
        spawn_old_stream(&ctx, venue.clone(), vec![canceled]).await;

        let events = recover_and_drain(&ctx, &mut events, 0).await;
        server.abort();

        let reports: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                ExecutionEvent::Report(
                    ExecutionReport::Order(report) | ExecutionReport::OrderWithFills(report, _),
                ) => Some(report),
                _ => None,
            })
            .collect();

        assert!(
            reports
                .iter()
                .all(|report| report.order_status == OrderStatus::Canceled),
            "stale report: {reports:?}"
        );
        assert_eq!(venue.order_queries.load(Ordering::SeqCst), expected_queries);
        let cache = apply_to_engine("O-1", Some(OrderType::Limit), &events);
        let cache = cache.borrow();
        let order = cache.order(&ClientOrderId::from("O-1")).unwrap();
        assert_eq!(order.status(), OrderStatus::Canceled);
        assert_eq!(
            order.filled_qty().as_decimal(),
            Decimal::from_str(expected_filled).unwrap()
        );
    }

    #[rstest]
    #[case::refreshed(false)]
    #[case::refresh_failed(true)]
    #[tokio::test]
    async fn test_recovery_books_gap_fill_when_old_stream_fills_open_order(
        #[case] refresh_failed: bool,
        #[values(false, true)] repeated: bool,
        #[values(false, true)] use_trade_lite: bool,
    ) {
        // Trade 1 for 4 falls in the gap, trade 2 for 1 follows the open orders response
        let old_events = vec![
            stream_trade_lite("O-1", 2, "1"),
            stream_update("O-1", "TRADE", "PARTIALLY_FILLED", 2, ("1", "5")),
        ];

        let stream = if repeated {
            old_events.clone()
        } else {
            Vec::new()
        };

        let stream_len = stream.len();
        let open = json!([venue_order("O-1", "PARTIALLY_FILLED", "4", 2_000)]);

        let updated = venue_order("O-1", "PARTIALLY_FILLED", "5", 3_000);
        let mut trades = vec![venue_trade(1, "4")];

        let refresh = if refresh_failed {
            Value::Null
        } else {
            trades.push(venue_trade(2, "1"));
            json!([updated])
        };

        let (venue, mut ctx, mut events, server) = start_gap_venue(GapVenue {
            trades,
            orders: vec![updated],
            open_at_connect: open.clone(),
            open,
            open_after_drain: Some(refresh),
            stream,
            ..Default::default()
        })
        .await;

        Arc::get_mut(&mut ctx.dispatch_ctx).unwrap().use_trade_lite = use_trade_lite;
        track_order(&ctx, ClientOrderId::from("O-1"), OrderType::Limit);
        spawn_old_stream(&ctx, venue, old_events).await;

        let events = recover_and_drain(&ctx, &mut events, stream_len).await;
        server.abort();

        let cache = apply_to_engine("O-1", Some(OrderType::Limit), &events);
        let cache = cache.borrow();
        let order = cache.order(&ClientOrderId::from("O-1")).unwrap();
        assert_eq!(order.filled_qty(), Quantity::from("5.000"));
        assert_eq!(order.status(), OrderStatus::PartiallyFilled);
        let positions = cache.positions(None, None, None, None, None);
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].quantity, Quantity::from("5.000"));
    }

    #[rstest]
    #[case::request_failed(Value::Null, true)]
    #[case::lookup_failed(json!([]), true)]
    #[case::external_order_closed(json!([]), false)]
    #[tokio::test]
    async fn test_recovery_keeps_first_open_order_report(
        #[case] open_after_drain: Value,
        #[case] tracked: bool,
    ) {
        let open = json!([venue_order("O-1", "PARTIALLY_FILLED", "4", 2_000)]);

        let (venue, ctx, mut events, server) = start_gap_venue(GapVenue {
            trades: vec![venue_trade(1, "4")],
            open_at_connect: open.clone(),
            open,
            open_after_drain: Some(open_after_drain),
            ..Default::default()
        })
        .await;

        spawn_old_stream(&ctx, venue, Vec::new()).await;

        if tracked {
            track_order(&ctx, ClientOrderId::from("O-1"), OrderType::Limit);
        }

        let events = recover_and_drain(&ctx, &mut events, 0).await;
        server.abort();

        let [ExecutionEvent::Report(ExecutionReport::OrderWithFills(report, _))] =
            events.as_slice()
        else {
            panic!("Expected one order status report, was {events:?}");
        };

        assert_eq!(report.client_order_id, Some(ClientOrderId::from("O-1")));
        assert_eq!(report.filled_qty, Quantity::from("4.000"));
    }

    #[rstest]
    #[tokio::test]
    async fn test_recovery_queries_open_order_closed_while_old_stream_drains() {
        let (venue, ctx, mut events, server) = start_gap_venue(GapVenue {
            trades: vec![venue_trade(1, "10")],
            open: json!([venue_order("O-1", "PARTIALLY_FILLED", "4", 2_000)]),
            open_after_drain: Some(json!([])),
            orders: vec![venue_order("O-1", "FILLED", "10", 3_000)],
            ..Default::default()
        })
        .await;

        track_order(&ctx, ClientOrderId::from("O-1"), OrderType::Limit);
        spawn_old_stream(&ctx, venue, Vec::new()).await;

        let events = recover_and_drain(&ctx, &mut events, 0).await;
        server.abort();

        let [ExecutionEvent::Report(ExecutionReport::OrderWithFills(report, _))] =
            events.as_slice()
        else {
            panic!("Expected one order status report, was {events:?}");
        };

        assert_eq!(report.order_status, OrderStatus::Filled);
        assert_eq!(report.filled_qty, Quantity::from("10.000"));
    }

    #[rstest]
    #[case::no_stop(false, false, false)]
    #[case::late_stop(false, true, false)]
    #[case::active_stop(true, false, false)]
    #[case::retired_stop(true, false, true)]
    #[tokio::test]
    async fn test_recovery_preserves_open_and_close_order(
        #[case] active_stop: bool,
        #[case] late_stop: bool,
        #[case] retire_stop: bool,
    ) {
        let mut venue = GapVenue::default();

        if active_stop && !retire_stop {
            let mut stop = close_all_order("NEW", "0", "0");
            stop["orderType"] = json!("STOP");
            stop["quantity"] = json!("10");
            stop["closePosition"] = json!(false);
            stop["price"] = json!("2000");
            venue.open_algo = json!([stop]);
        }

        let (venue, ctx, mut events, server) = start_gap_venue(venue).await;
        let id = ClientOrderId::from("O-1");

        let order_type = if active_stop {
            OrderType::StopLimit
        } else {
            OrderType::Limit
        };

        track_order(&ctx, id, order_type);
        let ctx = Arc::new(ctx);
        let old = ctx.clone();

        ctx.ws_task
            .lock()
            .await
            .spawn(async move {
                wait_until_async(
                    || async { venue.open_queried.load(Ordering::SeqCst) },
                    Duration::from_secs(5),
                )
                .await;

                if late_stop {
                    track_order(&old, ClientOrderId::from("O-2"), OrderType::StopLimit);
                }

                let buy = stream_update("external", "TRADE", "FILLED", 3, ("10", "10"));
                let mut sell = stream_update("close", "TRADE", "FILLED", 4, ("10", "10"));
                sell["T"] = json!(3_001);
                sell["E"] = json!(3_001);
                sell["o"]["T"] = json!(3_001);
                sell["o"]["S"] = json!("SELL");
                sell["o"]["R"] = json!(true);
                sell["o"]["i"] = json!(8);

                for (i, trade) in [buy, sell].into_iter().enumerate() {
                    if retire_stop && i == 1 {
                        old.dispatch_ctx.dispatch_state.cleanup_terminal(id);
                    }

                    dispatch_user_stream_message(
                        BinanceFuturesWsStreamsMessage::OrderUpdate(Box::new(
                            serde_json::from_value(trade).unwrap(),
                        )),
                        &old.dispatch_ctx,
                        &old.recovery_tx,
                    );
                }
            })
            .unwrap();

        let events = recover_and_drain(&ctx, &mut events, 0).await;
        server.abort();
        let cache = apply_to_engine_with_venue_id(
            "O-1",
            Some(order_type),
            &events,
            VenueOrderId::from(if active_stop { "2" } else { "90" }),
        );
        let cache = cache.borrow();
        let positions = cache.positions(None, None, None, None, None);
        assert_eq!(positions.len(), 1);
        assert!(positions[0].is_closed());

        let events: Vec<_> = events
            .into_iter()
            .filter(|event| {
                matches!(
                    event,
                    ExecutionEvent::Report(ExecutionReport::OrderWithFills(_, _))
                )
            })
            .collect();

        assert_eq!(
            reported_ids(&events),
            vec![
                ClientOrderId::from("external"),
                ClientOrderId::from("close")
            ]
        );

        for (event, trade_id) in events.iter().zip(["3", "4"]) {
            assert!(matches!(
                event,
                ExecutionEvent::Report(ExecutionReport::OrderWithFills(_, fills))
                    if fills.len() == 1 && fills[0].trade_id == TradeId::from(trade_id)
            ));
        }
    }

    fn partial_close_updates(rest: bool, stream: bool, replacement: bool) -> Vec<Value> {
        let mut updates = vec![stream_update(
            "external",
            "TRADE",
            "FILLED",
            3,
            ("10", "10"),
        )];

        if stream {
            let mut close = stream_update("close", "TRADE", "PARTIALLY_FILLED", 4, ("4", "4"));
            close["o"]["i"] = json!(8);
            close["o"]["S"] = json!("SELL");
            close["o"]["R"] = json!(true);
            updates.push(close);
        }

        if !rest && stream {
            let mut expired = stream_update("close", "EXPIRED", "EXPIRED", 0, ("0", "4"));
            expired["o"]["i"] = json!(8);
            expired["o"]["S"] = json!("SELL");
            expired["o"]["R"] = json!(true);
            updates.push(expired);
        }

        if replacement && stream {
            let mut new = stream_update("other", "NEW", "NEW", 0, ("0", "0"));
            new["o"]["i"] = json!(12);
            let mut other = stream_update("btc", "TRADE", "FILLED", 900, ("1", "1"));
            other["o"]["s"] = json!("BTCUSDT");
            other["o"]["i"] = json!(90);
            updates.insert(0, other);
            updates.insert(0, new);

            let mut lite_sell = stream_trade_lite("close", 4, "4");
            lite_sell["S"] = json!("SELL");
            lite_sell["i"] = json!(8);
            updates.insert(0, lite_sell);
            updates.insert(0, stream_trade_lite("external", 3, "10"));
        }

        if replacement && !stream {
            let mut trigger = stream_algo_finished("10", "0", "0");
            trigger["o"]["X"] = json!("TRIGGERED");
            trigger["o"]["o"] = json!("STOP");
            trigger["o"]["act"] = json!("LIMIT");
            trigger["o"]["S"] = json!("SELL");
            trigger["o"]["ai"] = json!("9");
            updates.insert(0, trigger);
        }

        if rest && !stream && !replacement {
            let mut new = stream_update("close", "NEW", "NEW", 0, ("0", "0"));
            new["o"]["i"] = json!(8);
            new["o"]["S"] = json!("SELL");
            updates.insert(0, new);
        }

        updates
    }

    #[rstest]
    #[case::rest_copy(OrderStatus::PartiallyFilled, true, false)]
    #[case::expiry(OrderStatus::Expired, true, false)]
    #[case::rest_only(OrderStatus::PartiallyFilled, false, false)]
    #[case::buffered_close(OrderStatus::PartiallyFilled, true, true)]
    #[case::buffered_open_only(OrderStatus::PartiallyFilled, false, true)]
    #[case::split_expiry(OrderStatus::Expired, false, false)]
    #[tokio::test]
    async fn test_recovery_preserves_partial_close_order(
        #[case] expected_status: OrderStatus,
        #[case] stream: bool,
        #[case] replacement: bool,
    ) {
        let rest = expected_status == OrderStatus::PartiallyFilled;
        let pending_sell = replacement && !stream;
        let mut sell = venue_order("close", "PARTIALLY_FILLED", "4", 3_001);
        sell["orderId"] = json!(8);
        sell["side"] = json!("SELL");
        sell["reduceOnly"] = json!(true);
        let mut trade = venue_trade(4, "4");
        trade["orderId"] = json!(8);
        trade["side"] = json!("SELL");
        trade["buyer"] = json!(false);
        trade["time"] = json!(if replacement && stream { 3_000 } else { 3_001 });

        let mut updates = partial_close_updates(rest, stream, replacement);
        let split_expiry = !rest && !stream;
        let mut venue = GapVenue::default();

        if split_expiry {
            sell["status"] = json!("EXPIRED");
            sell["updateTime"] = json!(3_002);
            let mut other = venue_order("other", "NEW", "0", 3_002);
            other["orderId"] = json!(12);
            other["side"] = json!("SELL");
            venue.open = json!([other]);
            venue.orders.push(sell);
        } else if rest {
            venue.open = json!([sell]);
        }

        let resting_close = rest && !stream && !replacement;

        if replacement {
            venue.stream = std::mem::take(&mut updates);
        }

        venue.trades.push(trade);
        let (venue, ctx, mut events, server) = start_gap_venue(venue).await;

        if split_expiry {
            let close = ClientOrderId::from("close");
            track_order(&ctx, close, OrderType::Limit);
            ctx.dispatch_ctx
                .dispatch_state
                .order_identities
                .get_mut(&close)
                .unwrap()
                .order_side = OrderSide::Sell;
        }

        let stop = ClientOrderId::from("stop-sell");

        if pending_sell || resting_close {
            let parent = if resting_close {
                stop
            } else {
                ClientOrderId::from("O-1")
            };

            track_order(&ctx, parent, OrderType::StopLimit);
            let state = &ctx.dispatch_ctx.dispatch_state;
            state.order_identities.get_mut(&parent).unwrap().order_side = OrderSide::Sell;
            state.insert_algo_order_id(parent, VenueOrderId::from("2"));
        }

        let count = venue.stream.len();
        let mut all = if replacement {
            recover_with_buffered_trades(&ctx, &mut events, count).await
        } else {
            track_order(&ctx, ClientOrderId::from("O-1"), OrderType::StopLimit);
            spawn_old_stream(&ctx, venue, updates).await;
            recover_and_drain(&ctx, &mut events, 0).await
        };

        server.abort();

        if resting_close {
            ctx.dispatch_ctx.dispatch_state.cleanup_terminal(stop);
        }

        let mut trigger = stream_algo_finished("10", "0", "0");
        trigger["o"]["X"] = json!("TRIGGERED");
        trigger["o"]["ai"] = json!("9");
        dispatch_user_stream_message(
            BinanceFuturesWsStreamsMessage::AlgoUpdate(Box::new(
                serde_json::from_value(trigger).unwrap(),
            )),
            &ctx.dispatch_ctx,
            &ctx.recovery_tx,
        );
        all.extend(std::iter::from_fn(|| events.try_recv().ok()));
        let cache = apply_to_engine_with_venue_id(
            "O-1",
            Some(OrderType::StopLimit),
            &all,
            VenueOrderId::from("2"),
        );
        let cache = cache.borrow();
        let positions = cache.positions(None, None, None, None, None);
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].quantity, Quantity::from("6.000"));
        let order = cache.order(&ClientOrderId::from("close")).unwrap();
        assert_eq!(order.status(), expected_status);
        assert_eq!(order.trade_ids(), vec![&TradeId::from("4")]);
    }

    #[rstest]
    #[tokio::test]
    async fn test_recovery_holds_trade_lite_until_opening_fill_is_routable(
        #[values(false, true)] full: bool,
        #[values(false, true)] virtual_hedge: bool,
    ) {
        let (venue, mut ctx, mut events, server) = start_gap_venue(GapVenue::default()).await;
        Arc::get_mut(&mut ctx.dispatch_ctx).unwrap().use_trade_lite = true;
        Arc::get_mut(&mut ctx.dispatch_ctx)
            .unwrap()
            .use_position_ids = !virtual_hedge;
        let parent = ClientOrderId::from("O-1");
        let close = ClientOrderId::from("close");
        track_order(&ctx, parent, OrderType::StopLimit);
        track_order(&ctx, close, OrderType::Limit);
        ctx.dispatch_ctx
            .dispatch_state
            .order_identities
            .get_mut(&close)
            .unwrap()
            .order_side = OrderSide::Sell;

        let mut buy = stream_update("external", "TRADE", "FILLED", 3, ("10", "10"));
        if virtual_hedge {
            buy["o"]["ps"] = json!("LONG");
        }

        let mut sell = stream_trade_lite("close", 4, "10");
        sell["S"] = json!("SELL");
        sell["i"] = json!(8);
        let mut updates = vec![buy, sell];

        if full {
            let mut order = stream_update("close", "TRADE", "FILLED", 4, ("10", "10"));
            order["o"]["S"] = json!("SELL");
            order["o"]["i"] = json!(8);

            if virtual_hedge {
                order["o"]["ps"] = json!("SHORT");
            } else {
                order["o"]["R"] = json!(true);
            }

            updates.push(order);
        }

        spawn_old_stream(&ctx, venue, updates).await;

        let first = recover_and_drain(&ctx, &mut events, 0).await;
        server.abort();
        assert!(first.is_empty());

        let mut trigger = stream_algo_finished("10", "0", "0");
        trigger["o"]["X"] = json!("TRIGGERED");
        trigger["o"]["ai"] = json!("9");
        dispatch_user_stream_message(
            BinanceFuturesWsStreamsMessage::AlgoUpdate(Box::new(
                serde_json::from_value(trigger).unwrap(),
            )),
            &ctx.dispatch_ctx,
            &ctx.recovery_tx,
        );
        let released: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert_eq!(ctx.dispatch_ctx.dispatch_state.is_terminal(&close), full);
        assert!(matches!(released.as_slice(), [
            ExecutionEvent::Order(OrderEventAny::Updated(_)),
            ExecutionEvent::Report(ExecutionReport::OrderWithFills(report, fills)),
            ExecutionEvent::Order(OrderEventAny::Filled(fill)),
        ] if report.client_order_id == Some(ClientOrderId::from("external"))
            && fills.len() == 1 && fills[0].trade_id == TradeId::from("3")
            && fill.client_order_id == close && fill.trade_id == TradeId::from("4")
            && fill.order_side == OrderSide::Sell && fill.last_qty == Quantity::from("10.000")));
    }

    #[rstest]
    #[tokio::test]
    async fn test_recovery_releases_held_fill_on_quiet_stream(
        #[values(false, true)] retired: bool,
        #[values("SELL", "BUY")] short_side: &str,
    ) {
        let (venue, ctx, mut events, server) = start_gap_venue(GapVenue::default()).await;
        let id = ClientOrderId::from("O-1");
        let parent = VenueOrderId::from("2");
        track_order(&ctx, id, OrderType::StopLimit);
        let state = &ctx.dispatch_ctx.dispatch_state;
        state.insert_algo_order_id(id, parent);
        state
            .order_identities
            .get_mut(&id)
            .unwrap()
            .venue_position_id = Some(PositionId::from("ETHUSDT-PERP.BINANCE-LONG"));
        let mut buy = stream_update("external", "TRADE", "FILLED", 3, ("10", "10"));
        buy["o"]["ps"] = json!("LONG");
        let mut short = stream_update("short", "TRADE", "FILLED", 4, ("10", "10"));
        short["o"]["ps"] = json!("SHORT");
        short["o"]["S"] = json!(short_side);
        short["o"]["i"] = json!(8);
        spawn_old_stream(&ctx, venue, vec![buy, short]).await;
        let first = recover_and_drain(&ctx, &mut events, 0).await;
        assert_eq!(reported_ids(&first), vec![ClientOrderId::from("short")]);

        if retired {
            state.cleanup_terminal(id);
        } else {
            let cache =
                apply_to_engine_with_venue_id("O-1", Some(OrderType::StopLimit), &[], parent);
            let order = cache.borrow().order_owned(&id).unwrap();

            {
                let identity = state.order_identities.get_mut(&id).unwrap();
                state
                    .recover_algo_order_id(
                        &order,
                        Some(parent),
                        VenueOrderId::from("9"),
                        order.quantity(),
                        false,
                        Some(&identity),
                    )
                    .unwrap();
            }
        }

        let released = tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap()
            .unwrap();
        server.abort();
        assert!(
            matches!(released, ExecutionEvent::Report(ExecutionReport::OrderWithFills(report, fills))
            if report.client_order_id == Some(ClientOrderId::from("external"))
                && fills.len() == 1 && fills[0].trade_id == TradeId::from("3"))
        );
        assert!(events.try_recv().is_err());
    }

    #[rstest]
    #[tokio::test]
    async fn test_recovery_books_trade_of_order_submitted_while_old_stream_drains() {
        let (venue, ctx, mut events, server) = start_gap_venue(GapVenue {
            orders: vec![venue_order("O-1", "FILLED", "10", 3_000)],
            stream: vec![stream_update("O-1", "TRADE", "FILLED", 1, ("10", "10"))],
            ..Default::default()
        })
        .await;

        let ctx = Arc::new(ctx);
        let submit_ctx = ctx.clone();

        ctx.ws_task
            .lock()
            .await
            .spawn(async move {
                wait_until_async(
                    || async { venue.open_queried.load(Ordering::SeqCst) },
                    Duration::from_secs(5),
                )
                .await;
                track_order(&submit_ctx, ClientOrderId::from("O-1"), OrderType::Limit);
            })
            .unwrap();

        let events = recover_and_drain(&ctx, &mut events, 1).await;
        server.abort();

        let cache = apply_to_engine("O-1", Some(OrderType::Limit), &events);
        let cache = cache.borrow();
        let order = cache.order(&ClientOrderId::from("O-1")).unwrap();
        assert_eq!(order.status(), OrderStatus::Filled);
        assert_eq!(order.trade_ids(), vec![&TradeId::from("1")]);
    }

    #[rstest]
    #[tokio::test]
    async fn test_recovery_keeps_amendment_from_old_stream() {
        let open = json!([venue_order("O-1", "NEW", "0", 1_000)]);
        let mut amended = venue_order("O-1", "NEW", "0", 3_000);
        amended["origQty"] = json!("6");
        amended["price"] = json!("2100");
        let mut amendment = stream_update("O-1", "AMENDMENT", "NEW", 0, ("0", "0"));
        amendment["o"]["q"] = json!("6");
        amendment["o"]["p"] = json!("2100");
        let mut fill = stream_update("O-1", "TRADE", "FILLED", 1, ("6", "6"));
        fill["o"]["q"] = json!("6");
        fill["o"]["p"] = json!("2100");

        let (venue, ctx, mut events, server) = start_gap_venue(GapVenue {
            open_at_connect: open.clone(),
            open,
            orders: vec![amended],
            stream: vec![amendment.clone(), fill],
            ..Default::default()
        })
        .await;

        track_order(&ctx, ClientOrderId::from("O-1"), OrderType::Limit);
        spawn_old_stream(&ctx, venue, vec![amendment]).await;

        let events = recover_and_drain(&ctx, &mut events, 2).await;
        server.abort();

        let cache = apply_to_engine("O-1", Some(OrderType::Limit), &events);
        let cache = cache.borrow();
        let order = cache.order(&ClientOrderId::from("O-1")).unwrap();
        assert_eq!(order.price(), Some(Price::from("2100.00")));
        assert_eq!(order.filled_qty(), Quantity::from("6.000"));
        assert_eq!(order.status(), OrderStatus::Filled);
    }

    #[rstest]
    #[tokio::test]
    async fn test_recovery_keeps_venue_quantity_over_older_amendment(
        #[values(false, true)] use_trade_lite: bool,
    ) {
        // The old stream reduces the order from 10 to 5, then the venue raises it back to 10
        let mut amendment = stream_update("O-1", "AMENDMENT", "NEW", 0, ("0", "0"));
        amendment["o"]["q"] = json!("5");
        let stream = vec![
            stream_update("O-1", "AMENDMENT", "NEW", 0, ("0", "0")),
            stream_trade_lite("O-1", 1, "5"),
            stream_update("O-1", "TRADE", "PARTIALLY_FILLED", 1, ("5", "5")),
            stream_trade_lite("O-1", 2, "5"),
            stream_update("O-1", "TRADE", "FILLED", 2, ("5", "10")),
        ];
        let stream_len = stream.len();
        let open = json!([venue_order("O-1", "NEW", "0", 1_000)]);

        let (venue, mut ctx, mut events, server) = start_gap_venue(GapVenue {
            trades: vec![venue_trade(1, "5")],
            open_at_connect: open.clone(),
            open,
            open_after_drain: Some(json!([venue_order("O-1", "PARTIALLY_FILLED", "5", 4_000)])),
            stream,
            ..Default::default()
        })
        .await;

        Arc::get_mut(&mut ctx.dispatch_ctx).unwrap().use_trade_lite = use_trade_lite;
        track_order(&ctx, ClientOrderId::from("O-1"), OrderType::Limit);
        spawn_old_stream(&ctx, venue, vec![amendment]).await;

        let events = recover_and_drain(&ctx, &mut events, stream_len).await;
        server.abort();

        let cache = apply_to_engine("O-1", Some(OrderType::Limit), &events);
        let cache = cache.borrow();
        let order = cache.order(&ClientOrderId::from("O-1")).unwrap();
        assert_eq!(order.status(), OrderStatus::Filled);
        assert_eq!(order.quantity(), Quantity::from("10.000"));
        assert_eq!(order.filled_qty(), Quantity::from("10.000"));
        let positions = cache.positions(None, None, None, None, None);
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].quantity, Quantity::from("10.000"));
    }

    #[rstest]
    #[tokio::test]
    async fn test_recovery_stops_tracking_order_after_trade_lite_on_old_stream() {
        let partial = venue_order("O-1", "PARTIALLY_FILLED", "4", 2_000);
        let open = json!([partial.clone()]);
        let final_trade_lite = stream_trade_lite("O-1", 2, "6");

        let (venue, mut ctx, mut events, server) = start_gap_venue(GapVenue {
            trades: vec![venue_trade(1, "4")],
            open_at_connect: open.clone(),
            open,
            orders: vec![partial],
            stream: vec![
                final_trade_lite.clone(),
                stream_update("O-1", "TRADE", "FILLED", 2, ("6", "10")),
            ],
            ..Default::default()
        })
        .await;

        Arc::get_mut(&mut ctx.dispatch_ctx).unwrap().use_trade_lite = true;
        let client_order_id = ClientOrderId::from("O-1");
        track_order(&ctx, client_order_id, OrderType::Limit);
        let old_stream = vec![
            stream_trade_lite("O-1", 1, "4"),
            stream_update("O-1", "TRADE", "PARTIALLY_FILLED", 1, ("4", "4")),
            final_trade_lite,
        ];
        spawn_old_stream(&ctx, venue, old_stream).await;

        let events = recover_and_drain(&ctx, &mut events, 2).await;
        server.abort();

        let cache = apply_to_engine("O-1", Some(OrderType::Limit), &events);
        let cache = cache.borrow();
        let order = cache.order(&client_order_id).unwrap();
        assert_eq!(order.filled_qty(), Quantity::from("10.000"));
        assert_eq!(order.status(), OrderStatus::Filled);
        assert!(ctx.dispatch_ctx.dispatch_state.order_identities.is_empty());
    }

    #[rstest]
    #[case::newer_than_report("4", "6.000")]
    #[case::older_than_report("7", "10.000")]
    #[tokio::test]
    async fn test_recovery_report_keeps_modify_confirmed_after_snapshot(
        #[case] filled: &str,
        #[case] expected_quantity: &str,
    ) {
        let open = json!([venue_order("O-1", "PARTIALLY_FILLED", filled, 1_000)]);

        let (_venue, ctx, mut events, server) = start_gap_venue(GapVenue {
            trades: vec![venue_trade(1, filled)],
            open_at_connect: open,
            ..Default::default()
        })
        .await;

        let client_order_id = ClientOrderId::from("O-1");
        let amended_price = Price::from("2100.00");
        track_order(&ctx, client_order_id, OrderType::Limit);

        let snapshot = request_open_order_snapshot(&ctx).await.unwrap();
        ctx.dispatch_ctx.dispatch_state.record_order_update(
            client_order_id,
            VenueOrderId::from("7"),
            Quantity::from("6.000"),
            amended_price,
            None,
        );
        emit_recovered_reports(&ctx, snapshot, Vec::new(), std::iter::empty(), |_| {}).await;
        server.abort();

        if expected_quantity == "6.000" {
            assert!(
                matches!(events.try_recv().unwrap(), ExecutionEvent::Order(OrderEventAny::Updated(update))
                if update.quantity == Quantity::from("6.000") && update.price == Some(amended_price))
            );
        }

        let event = events.try_recv().unwrap();

        let ExecutionEvent::Report(ExecutionReport::OrderWithFills(report, _)) = event else {
            panic!("Expected order status report, was {event:?}");
        };

        assert_eq!(report.quantity, Quantity::from(expected_quantity));
        assert_eq!(
            report.price == Some(amended_price),
            report.quantity == Quantity::from("6.000")
        );
        assert_eq!(
            report.filled_qty.as_decimal(),
            Decimal::from_str(filled).unwrap()
        );
    }

    #[rstest]
    #[tokio::test]
    async fn test_recovery_books_stream_fill_when_report_has_no_price() {
        // The matching-engine order is unavailable, so the report has only Algo Service fields
        let mut fill = stream_update("O-1", "TRADE", "FILLED", 1, ("10", "10"));
        fill["o"]["o"] = json!("MARKET");
        fill["o"]["ot"] = json!("STOP_MARKET");

        let (_venue, ctx, mut events, server) = start_gap_venue(GapVenue {
            algo_orders: vec![json!({
                "algoId": 2,
                "clientAlgoId": fill["o"]["c"],
                "algoType": "CONDITIONAL",
                "orderType": "STOP_MARKET",
                "symbol": "ETHUSDT",
                "side": "BUY",
                "positionSide": "BOTH",
                "quantity": "10",
                "actualQty": "10",
                "algoStatus": "FINISHED",
                "triggerPrice": "2000",
                "actualOrderId": "7",
            })],
            stream: vec![fill],
            ..Default::default()
        })
        .await;

        track_order(&ctx, ClientOrderId::from("O-1"), OrderType::StopMarket);

        let events = recover_and_drain(&ctx, &mut events, 1).await;
        server.abort();

        let cache = apply_to_engine("O-1", Some(OrderType::StopMarket), &events);
        let cache = cache.borrow();
        let order = cache.order(&ClientOrderId::from("O-1")).unwrap();
        assert_eq!(order.filled_qty(), Quantity::from("10.000"));
        assert_eq!(order.status(), OrderStatus::Filled);
    }

    /// A close-all algo order, which Binance returns with a zero quantity.
    fn close_all_order(status: &str, filled: &str, avg_price: &str) -> Value {
        json!({
            "algoId": 2,
            "clientAlgoId": encode_broker_id(
                &ClientOrderId::from("O-1"),
                BINANCE_NAUTILUS_FUTURES_BROKER_ID,
            ),
            "algoType": "CONDITIONAL",
            "orderType": "STOP_MARKET",
            "symbol": "ETHUSDT",
            "side": "BUY",
            "positionSide": "BOTH",
            "quantity": "0",
            "closePosition": true,
            "actualQty": filled,
            "actualPrice": avg_price,
            "algoStatus": status,
            "triggerPrice": "2000",
            "actualOrderId": if status == "NEW" { "" } else { "7" },
        })
    }

    fn child_order(status: &str, quantity: &str, filled: &str) -> Value {
        let mut child = venue_order("O-1", status, filled, 3_000);
        child["origQty"] = json!(quantity);
        child["type"] = json!("MARKET");
        child["reduceOnly"] = json!(true);
        child
    }

    fn stream_algo_finished(quantity: &str, filled: &str, avg_price: &str) -> Value {
        json!({
            "e": "ALGO_UPDATE", "T": 3_000, "E": 3_000,
            "o": {
                "caid": encode_broker_id(
                    &ClientOrderId::from("O-1"),
                    BINANCE_NAUTILUS_FUTURES_BROKER_ID,
                ),
                "aid": 2, "at": "CONDITIONAL", "o": "STOP_MARKET", "s": "ETHUSDT", "S": "BUY",
                "ps": "BOTH", "f": "GTC", "q": quantity, "X": "FINISHED", "ai": "7",
                "ap": avg_price, "aq": filled, "act": "MARKET", "tp": "2000", "p": "0",
                "wt": "CONTRACT_PRICE", "pm": "NONE", "cp": quantity == "0", "pP": false,
                "R": true, "tt": 0, "gtd": 0
            }
        })
    }

    /// The matching-engine trade that fills a close-all order.
    fn close_all_trade(filled: &str) -> Value {
        let mut trade = stream_update("O-1", "TRADE", "FILLED", 1, (filled, filled));
        trade["o"]["o"] = json!("MARKET");
        trade["o"]["ot"] = json!("STOP_MARKET");
        trade["o"]["q"] = json!(filled);
        trade["o"]["cp"] = json!(true);
        trade
    }

    #[rstest]
    #[case::below_tracked_quantity("6", "2000", true, OrderStatus::Filled)]
    #[case::tracked_quantity("10", "2000", true, OrderStatus::Filled)]
    #[case::above_tracked_quantity("12", "2000", true, OrderStatus::Filled)]
    #[case::awaiting_child("10", "2000", false, OrderStatus::Accepted)]
    #[case::report_without_price("10", "0", true, OrderStatus::Filled)]
    #[tokio::test]
    async fn test_recovery_books_close_all_fill_when_matching_engine_lookup_fails(
        #[case] filled: &str,
        #[case] avg_price: &str,
        #[case] trade_repeated: bool,
        #[case] expected_status: OrderStatus,
        #[values(false, true)] closed_by_old_stream: bool,
        #[values(false, true)] use_trade_lite: bool,
    ) {
        let stream = if trade_repeated {
            let mut trade_lite = stream_trade_lite("O-1", 1, filled);
            trade_lite["q"] = json!(filled);
            vec![trade_lite, close_all_trade(filled)]
        } else {
            Vec::new()
        };

        let stream_len = stream.len();
        let order = close_all_order("FINISHED", filled, avg_price);
        let finished = stream_algo_finished("0", filled, avg_price);

        let (venue, mut ctx, mut events, server) = start_gap_venue(GapVenue {
            algo_orders: vec![order],
            stream,
            ..Default::default()
        })
        .await;

        Arc::get_mut(&mut ctx.dispatch_ctx).unwrap().use_trade_lite = use_trade_lite;
        track_order(&ctx, ClientOrderId::from("O-1"), OrderType::StopMarket);

        let old_events = if closed_by_old_stream {
            vec![finished]
        } else {
            Vec::new()
        };

        spawn_old_stream(&ctx, venue, old_events).await;

        let events = recover_and_drain(&ctx, &mut events, stream_len).await;
        server.abort();

        let cache = apply_to_engine("O-1", Some(OrderType::StopMarket), &events);
        let cache = cache.borrow();
        let order = cache.order(&ClientOrderId::from("O-1")).unwrap();

        if !trade_repeated {
            assert_eq!(order.filled_qty(), Quantity::from("0.000"));
            assert_eq!(order.status(), expected_status);
            assert!(cache.positions(None, None, None, None, None).is_empty());
            return;
        }

        let expected = Decimal::from_str(filled).unwrap();
        assert_eq!(order.filled_qty().as_decimal(), expected);
        assert_eq!(order.status(), expected_status);
        let positions = cache.positions(None, None, None, None, None);
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].quantity.as_decimal(), expected);
    }

    #[rstest]
    #[tokio::test]
    async fn test_recovery_fills_close_all_order_when_child_has_no_quantity() {
        let mut child = venue_order("O-1", "FILLED", "6", 3_000);
        child["origQty"] = json!("0");

        let (_venue, ctx, mut events, server) = start_gap_venue(GapVenue {
            orders: vec![child],
            algo_orders: vec![close_all_order("FINISHED", "6", "2000")],
            stream: vec![close_all_trade("6")],
            ..Default::default()
        })
        .await;

        track_order(&ctx, ClientOrderId::from("O-1"), OrderType::StopMarket);

        let events = recover_and_drain(&ctx, &mut events, 1).await;
        server.abort();

        let cache = apply_to_engine("O-1", Some(OrderType::StopMarket), &events);
        let cache = cache.borrow();
        let order = cache.order(&ClientOrderId::from("O-1")).unwrap();
        assert_eq!(order.filled_qty(), Quantity::from("6.000"));
        assert_eq!(order.status(), OrderStatus::Filled);
    }

    #[rstest]
    #[case("6")]
    #[case("10")]
    #[case("12")]
    #[tokio::test]
    async fn test_recovery_keeps_open_close_all_order_fillable(#[case] filled: &str) {
        let (_venue, ctx, mut events, server) = start_gap_venue(GapVenue {
            open_algo: json!([close_all_order("NEW", "0", "0")]),
            stream: vec![close_all_trade(filled)],
            ..Default::default()
        })
        .await;

        track_order(&ctx, ClientOrderId::from("O-1"), OrderType::StopMarket);

        let events = recover_and_drain(&ctx, &mut events, 1).await;
        server.abort();

        let cache = apply_to_engine("O-1", Some(OrderType::StopMarket), &events);
        let cache = cache.borrow();
        let order = cache.order(&ClientOrderId::from("O-1")).unwrap();
        assert_eq!(
            order.filled_qty().as_decimal(),
            Decimal::from_str(filled).unwrap()
        );
        assert_eq!(order.status(), OrderStatus::Filled);
    }

    #[rstest]
    #[case::reduced("8", "4", "4")]
    #[case::unfilled("8", "0", "8")]
    #[case::increased("12", "11", "1")]
    #[tokio::test]
    async fn test_recovery_resizes_order_while_cancel_is_pending(
        #[case] quantity: &str,
        #[case] filled: &str,
        #[case] remaining: &str,
        #[values(false, true)] use_trade_lite: bool,
    ) {
        // The engine ignores the quantity of an open report while the order is pending cancel
        let client_order_id = ClientOrderId::from("O-1");

        let mut order = venue_order(
            "O-1",
            if filled == "0" {
                "NEW"
            } else {
                "PARTIALLY_FILLED"
            },
            filled,
            2_000,
        );

        order["origQty"] = json!(quantity);
        let mut trade = stream_update("O-1", "TRADE", "FILLED", 2, (remaining, quantity));
        trade["o"]["q"] = json!(quantity);
        let mut lite = stream_trade_lite("O-1", 2, remaining);
        lite["q"] = json!(quantity);

        let (_venue, mut ctx, mut events, server) = start_gap_venue(GapVenue {
            trades: vec![venue_trade(1, filled)],
            open_at_connect: json!([order]),
            open: json!([order]),
            stream: vec![lite, trade],
            ..Default::default()
        })
        .await;

        Arc::get_mut(&mut ctx.dispatch_ctx).unwrap().use_trade_lite = use_trade_lite;
        track_order(&ctx, client_order_id, OrderType::Limit);
        register_cancel(&ctx, client_order_id);

        let recovered = recover_and_drain(&ctx, &mut events, 2).await;
        server.abort();
        let mut events = cancel_events(client_order_id, false);
        events.extend(recovered);

        let cache = apply_to_engine("O-1", Some(OrderType::Limit), &events);
        let cache = cache.borrow();
        let order = cache.order(&client_order_id).unwrap();
        assert_eq!(order.quantity(), Quantity::from(quantity));
        assert_eq!(order.filled_qty(), Quantity::from(quantity));
        assert_eq!(order.status(), OrderStatus::Filled);
        assert!(ctx.dispatch_ctx.dispatch_state.order_identities.is_empty());
    }

    #[rstest]
    #[tokio::test]
    async fn test_recovery_expires_close_all_order_when_child_has_no_quantity(
        #[values(false, true)] finished_first: bool,
        #[values(false, true)] use_trade_lite: bool,
    ) {
        let mut trade = stream_update("O-1", "TRADE", "PARTIALLY_FILLED", 1, ("4", "4"));
        trade["o"]["q"] = json!("0");
        let mut expired = stream_update("O-1", "EXPIRED", "EXPIRED", 0, ("0", "4"));
        expired["o"]["q"] = json!("0");
        let mut lite = stream_trade_lite("O-1", 1, "4");
        lite["q"] = json!("0");
        let mut stream = vec![lite, trade, expired];

        let index = if finished_first { 0 } else { stream.len() };
        stream.insert(index, stream_algo_finished("0", "4", "2000"));

        let (_venue, mut ctx, mut events, server) = start_gap_venue(GapVenue {
            open_algo: json!([close_all_order("TRIGGERED", "4", "2000")]),
            stream,
            ..Default::default()
        })
        .await;

        Arc::get_mut(&mut ctx.dispatch_ctx).unwrap().use_trade_lite = use_trade_lite;
        track_order(&ctx, ClientOrderId::from("O-1"), OrderType::StopMarket);

        let events = recover_and_drain(&ctx, &mut events, 4).await;
        server.abort();

        let cache = apply_to_engine("O-1", Some(OrderType::StopMarket), &events);
        let cache = cache.borrow();
        let order = cache.order(&ClientOrderId::from("O-1")).unwrap();
        assert_eq!(order.filled_qty(), Quantity::from("4.000"));
        assert_eq!(order.status(), OrderStatus::Expired);
        assert!(ctx.dispatch_ctx.dispatch_state.order_identities.is_empty());
    }

    #[rstest]
    #[tokio::test]
    async fn test_recovery_books_trade_of_external_close_all_order(
        #[values(false, true)] use_trade_lite: bool,
    ) {
        // The report has no quantity, so the engine cannot create the order from it
        let (_venue, mut ctx, mut events, server) = start_gap_venue(GapVenue {
            open_algo: json!([close_all_order("TRIGGERED", "6", "2000")]),
            stream: vec![close_all_trade("6")],
            ..Default::default()
        })
        .await;

        Arc::get_mut(&mut ctx.dispatch_ctx).unwrap().use_trade_lite = use_trade_lite;

        let events = recover_and_drain(&ctx, &mut events, 1).await;
        server.abort();

        let cache = apply_to_engine("O-1", None, &events);
        let cache = cache.borrow();
        let positions = cache.positions(None, None, None, None, None);
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].quantity, Quantity::from("6.000"));
    }

    #[rstest]
    #[tokio::test]
    async fn test_recovery_books_external_close_all_order_once(
        #[values(false, true)] known_to_engine: bool,
        #[values(false, true)] trade_lost: bool,
        #[values(false, true)] use_trade_lite: bool,
    ) {
        let trades = [(1, "4", "4"), (2, "2", "6"), (3, "2", "8")].map(|(id, last, filled)| {
            let status = if filled == "8" {
                "FILLED"
            } else {
                "PARTIALLY_FILLED"
            };

            let mut trade = stream_update("O-1", "TRADE", status, id, (last, filled));
            trade["o"]["o"] = json!("MARKET");
            trade["o"]["ot"] = json!("STOP_MARKET");
            trade["o"]["q"] = json!("8");
            trade["o"]["cp"] = json!(true);
            trade
        });

        let [first, second, third] = trades;
        let (buffered, filled) = if trade_lost {
            (third, "8.000")
        } else {
            (second, "6.000")
        };

        let (venue, mut ctx, mut events, server) = start_gap_venue(GapVenue {
            orders: vec![child_order("PARTIALLY_FILLED", "8", "6")],
            trades: vec![venue_trade(1, "4"), venue_trade(2, "2")],
            open_algo: json!([close_all_order("TRIGGERED", "6", "2000")]),
            stream: vec![buffered],
            ..Default::default()
        })
        .await;

        Arc::get_mut(&mut ctx.dispatch_ctx).unwrap().use_trade_lite = use_trade_lite;

        let old_events = if known_to_engine {
            vec![first]
        } else {
            Vec::new()
        };

        let client_order_id = ClientOrderId::from("O-1");
        register_cancel(&ctx, client_order_id);
        spawn_old_stream(&ctx, venue, old_events).await;

        let events = recover_and_drain(&ctx, &mut events, 1).await;
        server.abort();

        if !trade_lost {
            // The child is still open, so its cancel stays unresolved
            assert!(
                ctx.dispatch_ctx
                    .dispatch_state
                    .cancels_unresolved
                    .contains(&client_order_id)
            );
        }

        let cache = apply_to_engine("O-1", None, &events);
        let cache = cache.borrow();
        let order = cache.order(&ClientOrderId::from("O-1")).unwrap();
        assert_eq!(order.quantity(), Quantity::from("8.000"));
        assert_eq!(order.filled_qty(), Quantity::from(filled));
        let positions = cache.positions(None, None, None, None, None);
        assert_eq!(positions.len(), 1);

        let expected = if known_to_engine {
            filled
        } else if trade_lost {
            "0.000"
        } else {
            "2.000"
        };

        assert_eq!(positions[0].quantity, Quantity::from(expected));
    }

    #[rstest]
    #[tokio::test]
    async fn test_recovery_fills_known_external_close_all_order_without_later_trade(
        #[values(false, true)] use_trade_lite: bool,
    ) {
        let mut first = stream_update("O-1", "TRADE", "PARTIALLY_FILLED", 1, ("4", "4"));
        first["o"]["o"] = json!("MARKET");
        first["o"]["ot"] = json!("STOP_MARKET");
        first["o"]["q"] = json!("8");
        first["o"]["cp"] = json!(true);

        let (venue, mut ctx, mut events, server) = start_gap_venue(GapVenue {
            orders: vec![child_order("FILLED", "8", "8")],
            trades: vec![venue_trade(1, "4"), venue_trade(2, "4")],
            open_algo: json!([close_all_order("TRIGGERED", "8", "2000")]),
            stream: vec![stream_algo_finished("0", "8", "2000")],
            ..Default::default()
        })
        .await;

        Arc::get_mut(&mut ctx.dispatch_ctx).unwrap().use_trade_lite = use_trade_lite;
        spawn_old_stream(&ctx, venue, vec![first]).await;

        let events = recover_and_drain(&ctx, &mut events, 1).await;
        server.abort();

        let cache = apply_to_engine("O-1", None, &events);
        let cache = cache.borrow();
        let order = cache.order(&ClientOrderId::from("O-1")).unwrap();
        assert_eq!(order.filled_qty(), Quantity::from("8.000"));
        assert_eq!(order.status(), OrderStatus::Filled);
        let positions = cache.positions(None, None, None, None, None);
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].quantity, Quantity::from("8.000"));
    }

    #[rstest]
    #[tokio::test]
    async fn test_recovery_closes_order_when_recovered_trade_reduces_quantity(
        #[values(false, true)] seen_by_old_stream: bool,
        #[values(false, true)] cancel_failed: bool,
        #[values(false, true)] use_trade_lite: bool,
    ) {
        // The report has the fill of 4 but the old quantity, the trade closes the order at 4
        let mut trade = stream_update("O-1", "TRADE", "FILLED", 1, ("2", "4"));
        trade["o"]["q"] = json!("4");
        let mut partial = stream_update("O-1", "TRADE", "PARTIALLY_FILLED", 2, ("2", "2"));
        partial["o"]["q"] = json!("4");

        let old_events = if seen_by_old_stream {
            vec![partial.clone()]
        } else {
            Vec::new()
        };

        let open = json!([venue_order("O-1", "PARTIALLY_FILLED", "4", 2_000)]);

        let (venue, mut ctx, mut events, server) = start_gap_venue(GapVenue {
            trades: vec![venue_trade(2, "2"), venue_trade(1, "2")],
            open_at_connect: open.clone(),
            open,
            stream: vec![stream_trade_lite("O-1", 1, "2"), partial, trade],
            ..Default::default()
        })
        .await;

        Arc::get_mut(&mut ctx.dispatch_ctx).unwrap().use_trade_lite = use_trade_lite;
        track_order(&ctx, ClientOrderId::from("O-1"), OrderType::Limit);
        spawn_old_stream(&ctx, venue, old_events).await;

        let mut engine_events = Vec::new();

        if cancel_failed {
            // A failed cancel stays unresolved in the adapter until the order closes
            register_cancel(&ctx, ClientOrderId::from("O-1"));
            engine_events = cancel_events(ClientOrderId::from("O-1"), true);
        }

        engine_events.extend(recover_and_drain(&ctx, &mut events, 3).await);
        server.abort();

        let cache = apply_to_engine("O-1", Some(OrderType::Limit), &engine_events);
        let cache = cache.borrow();
        let order = cache.order(&ClientOrderId::from("O-1")).unwrap();
        assert_eq!(order.quantity(), Quantity::from("4.000"));
        assert_eq!(order.filled_qty(), Quantity::from("4.000"));
        assert_eq!(order.status(), OrderStatus::Filled);
        assert!(ctx.dispatch_ctx.dispatch_state.order_identities.is_empty());
    }

    #[rstest]
    #[tokio::test]
    async fn test_recovery_applies_amendment_after_unresolved_cancel(
        #[values(false, true)] cancel_rejected: bool,
        #[values(false, true)] use_trade_lite: bool,
    ) {
        // The report reduces the order to 8, then an amendment restores the tracked quantity
        let client_order_id = ClientOrderId::from("O-1");
        let mut order = venue_order("O-1", "PARTIALLY_FILLED", "4", 2_000);
        order["origQty"] = json!("8");

        let (_venue, mut ctx, mut events, server) = start_gap_venue(GapVenue {
            trades: vec![venue_trade(1, "4")],
            open_at_connect: json!([order]),
            open: json!([order]),
            stream: vec![
                stream_update("O-1", "AMENDMENT", "PARTIALLY_FILLED", 0, ("0", "4")),
                stream_update("O-1", "TRADE", "FILLED", 2, ("6", "10")),
            ],
            ..Default::default()
        })
        .await;

        Arc::get_mut(&mut ctx.dispatch_ctx).unwrap().use_trade_lite = use_trade_lite;
        track_order(&ctx, client_order_id, OrderType::Limit);
        ctx.dispatch_ctx.dispatch_state.record_order_update(
            client_order_id,
            VenueOrderId::from("7"),
            Quantity::from("10.000"),
            Price::from("2000.00"),
            None,
        );
        register_cancel(&ctx, client_order_id);

        let mut engine_events = cancel_events(client_order_id, cancel_rejected);
        engine_events.extend(recover_and_drain(&ctx, &mut events, 2).await);
        server.abort();

        let cache = apply_to_engine("O-1", Some(OrderType::Limit), &engine_events);
        let cache = cache.borrow();
        let order = cache.order(&client_order_id).unwrap();
        assert_eq!(order.quantity(), Quantity::from("10.000"));
        assert_eq!(order.filled_qty(), Quantity::from("10.000"));
        assert_eq!(order.status(), OrderStatus::Filled);
    }

    #[rstest]
    #[tokio::test]
    async fn test_recovery_updates_reduced_order_after_accepted_cancel(
        #[values(false, true)] use_trade_lite: bool,
    ) {
        // An accepted cancel is resolved in the adapter while the engine is still pending cancel
        let client_order_id = ClientOrderId::from("O-1");
        let mut order = venue_order("O-1", "PARTIALLY_FILLED", "4", 2_000);
        order["origQty"] = json!("8");
        let mut trade = stream_update("O-1", "TRADE", "PARTIALLY_FILLED", 2, ("2", "6"));
        trade["o"]["q"] = json!("8");
        let mut canceled = stream_update("O-1", "CANCELED", "CANCELED", 0, ("0", "6"));
        canceled["o"]["q"] = json!("8");

        let (_venue, mut ctx, mut events, server) = start_gap_venue(GapVenue {
            trades: vec![venue_trade(1, "4")],
            open_at_connect: json!([order]),
            open: json!([order]),
            stream: vec![trade, canceled],
            ..Default::default()
        })
        .await;

        Arc::get_mut(&mut ctx.dispatch_ctx).unwrap().use_trade_lite = use_trade_lite;
        track_order(&ctx, client_order_id, OrderType::Limit);

        let mut engine_events = cancel_events(client_order_id, false);
        engine_events.extend(recover_and_drain(&ctx, &mut events, 2).await);
        server.abort();

        let cache = apply_to_engine("O-1", Some(OrderType::Limit), &engine_events);
        let cache = cache.borrow();
        let order = cache.order(&client_order_id).unwrap();
        assert_eq!(order.quantity(), Quantity::from("8.000"));
        assert_eq!(order.filled_qty(), Quantity::from("6.000"));
        assert_eq!(order.status(), OrderStatus::Canceled);
    }

    #[rstest]
    #[tokio::test]
    async fn test_recovery_sends_no_update_when_report_matches_tracked_order(
        #[values(false, true)] use_trade_lite: bool,
    ) {
        let client_order_id = ClientOrderId::from("O-1");
        let open = json!([venue_order("O-1", "PARTIALLY_FILLED", "4", 2_000)]);

        let (_venue, mut ctx, mut events, server) = start_gap_venue(GapVenue {
            trades: vec![venue_trade(1, "4")],
            open_at_connect: open.clone(),
            open,
            stream: vec![stream_update(
                "O-1",
                "TRADE",
                "PARTIALLY_FILLED",
                2,
                ("2", "6"),
            )],
            ..Default::default()
        })
        .await;

        Arc::get_mut(&mut ctx.dispatch_ctx).unwrap().use_trade_lite = use_trade_lite;
        track_order(&ctx, client_order_id, OrderType::Limit);
        let state = &ctx.dispatch_ctx.dispatch_state;
        state
            .order_identities
            .get_mut(&client_order_id)
            .unwrap()
            .price = Some(Price::from("2000.00"));
        state.record_order_update(
            client_order_id,
            VenueOrderId::from("7"),
            Quantity::from("10.000"),
            Price::from("2000.00"),
            None,
        );

        let events = recover_and_drain(&ctx, &mut events, 1).await;
        server.abort();

        assert_eq!(
            state.current_venue_order_id(&client_order_id),
            Some(VenueOrderId::from("7"))
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, ExecutionEvent::Order(OrderEventAny::Updated(_))))
        );
    }

    #[rstest]
    #[tokio::test]
    async fn test_recovery_closes_close_all_order_after_repeated_child_updates(
        #[values(false, true)] finished_first: bool,
        #[values(false, true)] use_trade_lite: bool,
    ) {
        // The child is for 6, the report has its 6 filled but only the tracked quantity of 10
        let mut stream = vec![
            stream_update("O-1", "NEW", "NEW", 0, ("0", "0")),
            stream_update("O-1", "TRADE", "PARTIALLY_FILLED", 1, ("4", "4")),
            stream_update("O-1", "TRADE", "FILLED", 2, ("2", "6")),
        ];

        for update in &mut stream {
            update["o"]["o"] = json!("MARKET");
            update["o"]["ot"] = json!("STOP_MARKET");
            update["o"]["q"] = json!("6");
        }

        let finished = stream_algo_finished("0", "6", "2000");

        let index = if finished_first { 0 } else { stream.len() };
        stream.insert(index, finished);

        let (_venue, mut ctx, mut events, server) = start_gap_venue(GapVenue {
            orders: vec![child_order("FILLED", "6", "6")],
            trades: vec![venue_trade(1, "4"), venue_trade(2, "2")],
            open_algo: json!([close_all_order("TRIGGERED", "6", "2000")]),
            stream,
            ..Default::default()
        })
        .await;

        Arc::get_mut(&mut ctx.dispatch_ctx).unwrap().use_trade_lite = use_trade_lite;
        track_order(&ctx, ClientOrderId::from("O-1"), OrderType::StopMarket);

        let events = recover_and_drain(&ctx, &mut events, 4).await;
        server.abort();

        let cache = apply_to_engine("O-1", Some(OrderType::StopMarket), &events);
        let cache = cache.borrow();
        let order = cache.order(&ClientOrderId::from("O-1")).unwrap();
        assert_eq!(order.quantity(), Quantity::from("6.000"));
        assert_eq!(order.filled_qty(), Quantity::from("6.000"));
        assert_eq!(order.status(), OrderStatus::Filled);
        assert!(ctx.dispatch_ctx.dispatch_state.order_identities.is_empty());
    }

    #[rstest]
    #[tokio::test]
    async fn test_recovery_ignores_repeated_quantity_below_recovered_fill(
        #[values(false, true)] use_trade_lite: bool,
    ) {
        // The order was reduced to 5 and raised back to 10 before the report
        let mut reduced = stream_update("O-1", "AMENDMENT", "NEW", 0, ("0", "0"));
        reduced["o"]["q"] = json!("5");
        let mut trade = stream_update("O-1", "TRADE", "PARTIALLY_FILLED", 1, ("4", "4"));
        trade["o"]["q"] = json!("5");
        let open = json!([venue_order("O-1", "PARTIALLY_FILLED", "7", 2_000)]);

        let (_venue, mut ctx, mut events, server) = start_gap_venue(GapVenue {
            trades: vec![venue_trade(1, "4"), venue_trade(2, "3")],
            open_at_connect: open.clone(),
            open,
            stream: vec![
                reduced,
                trade,
                stream_update("O-1", "AMENDMENT", "PARTIALLY_FILLED", 0, ("0", "4")),
                stream_update("O-1", "TRADE", "PARTIALLY_FILLED", 2, ("3", "7")),
                stream_update("O-1", "TRADE", "FILLED", 3, ("3", "10")),
            ],
            ..Default::default()
        })
        .await;

        Arc::get_mut(&mut ctx.dispatch_ctx).unwrap().use_trade_lite = use_trade_lite;
        track_order(&ctx, ClientOrderId::from("O-1"), OrderType::Limit);

        let events = recover_and_drain(&ctx, &mut events, 5).await;
        server.abort();

        let updated: Vec<Quantity> = events
            .iter()
            .filter_map(|event| match event {
                ExecutionEvent::Order(OrderEventAny::Updated(event)) => Some(event.quantity),
                _ => None,
            })
            .collect();

        assert!(
            updated.iter().all(|qty| *qty == Quantity::from("10.000")),
            "reduced again: {updated:?}"
        );
        let cache = apply_to_engine("O-1", Some(OrderType::Limit), &events);
        let cache = cache.borrow();
        let order = cache.order(&ClientOrderId::from("O-1")).unwrap();
        assert_eq!(order.filled_qty(), Quantity::from("10.000"));
        assert_eq!(order.status(), OrderStatus::Filled);
        assert!(ctx.dispatch_ctx.dispatch_state.order_identities.is_empty());
    }

    #[rstest]
    #[tokio::test]
    async fn test_recovery_binds_child_from_old_stream(
        #[values(false, true)] use_trade_lite: bool,
    ) {
        let mut algo = close_all_order("FINISHED", "10", "2000");
        algo["quantity"] = json!("10");
        algo["closePosition"] = json!(false);
        let mut child = child_order("FILLED", "10", "10");
        child["clientOrderId"] = json!("child");
        child["reduceOnly"] = json!(false);
        let mut frame = stream_update("child", "TRADE", "FILLED", 2, ("6", "10"));
        frame["o"]["c"] = json!("child");
        frame["o"]["o"] = json!("MARKET");
        frame["o"]["ot"] = json!("STOP_MARKET");

        let (venue, mut ctx, mut events, server) = start_gap_venue(GapVenue {
            algo_orders: vec![algo],
            orders: vec![child],
            trades: vec![venue_trade(1, "4"), venue_trade(2, "6")],
            stream: vec![frame.clone()],
            ..Default::default()
        })
        .await;

        let id = ClientOrderId::from("O-1");
        let parent = VenueOrderId::from("2");
        Arc::get_mut(&mut ctx.dispatch_ctx).unwrap().use_trade_lite = use_trade_lite;
        track_order(&ctx, id, OrderType::StopMarket);
        ctx.dispatch_ctx
            .dispatch_state
            .insert_algo_order_id(id, parent);
        spawn_old_stream(&ctx, venue, vec![frame]).await;
        let events = recover_and_drain(&ctx, &mut events, 1).await;
        server.abort();
        let cache =
            apply_to_engine_with_venue_id("O-1", Some(OrderType::StopMarket), &events, parent);
        let cache = cache.borrow();
        let order = cache.order(&id).unwrap();
        assert_eq!(order.venue_order_id(), Some(VenueOrderId::from("7")));
        assert_eq!(order.filled_qty(), Quantity::from("10.000"));
        assert_eq!(order.status(), OrderStatus::Filled);
        assert_eq!(
            order.trade_ids(),
            vec![&TradeId::from("1"), &TradeId::from("2")]
        );
        assert_eq!(
            order.commissions().get(&Currency::USDT()).copied(),
            Some(Money::from("0.02 USDT"))
        );
        assert!(cache.order(&ClientOrderId::from("child")).is_none());
    }

    #[rstest]
    #[case::old(false, false, false)]
    #[case::replacement(true, false, false)]
    #[case::submitted_during_connect(false, true, false)]
    #[case::replacement_after_submit(true, true, false)]
    #[case::filled_during_connect(false, true, true)]
    #[tokio::test]
    async fn test_recovery_waits_for_child_binding_after_missing_algo_lookup(
        #[values(false, true)] use_trade_lite: bool,
        #[case] replacement: bool,
        #[case] during_connect: bool,
        #[case] early_fill: bool,
    ) {
        let mut frame = stream_update("child", "TRADE", "PARTIALLY_FILLED", 2, ("6", "6"));
        frame["o"]["o"] = json!("MARKET");
        let mut child = child_order("PARTIALLY_FILLED", "10", "6");
        child["clientOrderId"] = json!("child");
        let mut other = stream_update("other", "NEW", "NEW", 0, ("0", "0"));
        other["o"]["i"] = json!(9);
        other["o"]["o"] = json!("MARKET");
        let mut external = stream_update("external", "NEW", "NEW", 0, ("0", "0"));
        external["o"]["i"] = json!(8);
        external["o"]["S"] = json!("SELL");

        let early = early_fill.then(|| {
            BinanceFuturesWsStreamsMessage::OrderUpdate(Box::new(
                serde_json::from_value(frame.clone()).unwrap(),
            ))
        });

        let (old, stream) = if early_fill {
            (vec![other, external], vec![])
        } else if replacement {
            (vec![external], vec![frame, other])
        } else {
            (vec![frame, other, external], vec![])
        };

        let stream_len = stream.len();

        let (venue, mut ctx, mut events, server) = start_gap_venue(GapVenue {
            open: json!([child]),
            stream,
            trades: vec![venue_trade(2, "6")],
            ..Default::default()
        })
        .await;

        let id = ClientOrderId::from("O-1");
        let parent = VenueOrderId::from("2");
        Arc::get_mut(&mut ctx.dispatch_ctx).unwrap().use_trade_lite = use_trade_lite;
        spawn_old_stream(&ctx, venue, old).await;

        let submit = || {
            track_order(&ctx, id, OrderType::StopMarket);

            if replacement {
                track_order(
                    &ctx,
                    ClientOrderId::from("second-parent"),
                    OrderType::StopMarket,
                );
            }

            ctx.dispatch_ctx
                .dispatch_state
                .insert_algo_order_id(id, parent);
        };

        let recovery = recover_and_drain(&ctx, &mut events, stream_len);

        let first = if during_connect {
            // Poll recovery up to the listen key request before submitting the stop
            tokio::join!(biased; recovery, async {
                submit();
                if let Some(update) = early {
                    dispatch_user_stream_message(update, &ctx.dispatch_ctx, &ctx.recovery_tx);
                }
            })
            .0
        } else {
            submit();
            recovery.await
        };

        server.abort();
        let mut expected = vec![ClientOrderId::from("external")];
        if replacement {
            expected.push(ClientOrderId::from("other"));
        }

        assert_eq!(reported_ids(&first), expected);
        let mut live = stream_update("live", "TRADE", "FILLED", 3, ("10", "10"));
        live["o"]["i"] = json!(11);
        live["o"]["o"] = json!("MARKET");
        dispatch_user_stream_message(
            BinanceFuturesWsStreamsMessage::OrderUpdate(Box::new(
                serde_json::from_value(live).unwrap(),
            )),
            &ctx.dispatch_ctx,
            &ctx.recovery_tx,
        );
        assert!(matches!(
            events.try_recv(),
            Ok(ExecutionEvent::Report(ExecutionReport::OrderWithFills(report, fills)))
                if report.client_order_id == Some(ClientOrderId::from("live"))
                    && fills.len() == 1
                    && fills[0].trade_id == TradeId::from("3")
        ));
        let mut algo = stream_algo_finished("10", "6", "2000");
        algo["o"]["X"] = json!("TRIGGERED");
        dispatch_user_stream_message(
            BinanceFuturesWsStreamsMessage::AlgoUpdate(Box::new(
                serde_json::from_value(algo).unwrap(),
            )),
            &ctx.dispatch_ctx,
            &ctx.recovery_tx,
        );
        let recovered: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();

        if !replacement {
            assert!(matches!(
                recovered.last(),
                Some(ExecutionEvent::Report(ExecutionReport::Order(order)))
                    if order.client_order_id == Some(ClientOrderId::from("other"))
                        && order.venue_order_id == VenueOrderId::from("9")
            ));
        }

        if replacement {
            let mut sell = stream_update("close", "TRADE", "FILLED", 4, ("6", "6"));
            sell["o"]["S"] = json!("SELL");
            sell["o"]["i"] = json!(12);
            sell["o"]["R"] = json!(true);
            dispatch_user_stream_message(
                BinanceFuturesWsStreamsMessage::OrderUpdate(Box::new(
                    serde_json::from_value(sell).unwrap(),
                )),
                &ctx.dispatch_ctx,
                &ctx.recovery_tx,
            );
            assert!(
                matches!(events.try_recv(), Ok(ExecutionEvent::Report(ExecutionReport::OrderWithFills(_, fills))) if fills.len() == 1 && fills[0].trade_id == TradeId::from("4"))
            );
        }

        let cache =
            apply_to_engine_with_venue_id("O-1", Some(OrderType::StopMarket), &recovered, parent);
        let cache = cache.borrow();
        let order = cache.order(&id).unwrap();
        assert_eq!(order.venue_order_id(), Some(VenueOrderId::from("7")));
        assert_eq!(order.filled_qty(), Quantity::from("6.000"));
        assert_eq!(order.trade_ids(), vec![&TradeId::from("2")]);
        assert_eq!(
            order.commissions().get(&Currency::USDT()).copied(),
            Some(Money::from("0.01 USDT"))
        );
        assert!(cache.order(&ClientOrderId::from("child")).is_none());
    }

    #[rstest]
    #[tokio::test]
    async fn test_recovery_releases_external_fill_after_parent_binds_elsewhere(
        #[values(false, true)] late_parent: bool,
        #[values(false, true)] fill_first: bool,
    ) {
        let mut open = venue_order("external", "NEW", "0", 1_000);
        open["orderId"] = json!(8);
        let mut triggered = stream_algo_finished("10", "0", "0");
        triggered["o"]["o"] = json!("STOP");
        triggered["o"]["act"] = json!("LIMIT");
        triggered["o"]["X"] = json!("TRIGGERED");
        let mut fill = stream_update("external", "TRADE", "FILLED", 3, ("10", "10"));
        fill["o"]["i"] = json!(8);

        let (_venue, ctx, mut events, server) = start_gap_venue(GapVenue {
            open: json!([open]),
            stream: if fill_first {
                vec![fill.clone()]
            } else {
                vec![]
            },
            ..Default::default()
        })
        .await;

        let buy = ClientOrderId::from("O-1");
        let other = ClientOrderId::from("O-2");
        track_order(&ctx, buy, OrderType::StopLimit);
        let state = &ctx.dispatch_ctx.dispatch_state;
        state.insert_algo_order_id(buy, VenueOrderId::from("2"));

        if !late_parent {
            track_order(&ctx, other, OrderType::StopLimit);
            state.order_identities.get_mut(&other).unwrap().order_side = OrderSide::Sell;
        }

        let before = recover_and_drain(&ctx, &mut events, usize::from(fill_first)).await;
        assert!(before.is_empty());

        if late_parent {
            track_order(&ctx, other, OrderType::StopLimit);
        }

        dispatch_user_stream_message(
            BinanceFuturesWsStreamsMessage::AlgoUpdate(Box::new(
                serde_json::from_value(triggered).unwrap(),
            )),
            &ctx.dispatch_ctx,
            &ctx.recovery_tx,
        );

        let trigger = events.try_recv().unwrap();
        assert!(matches!(trigger, ExecutionEvent::Order(_)));

        if !fill_first {
            assert!(matches!(
                events.try_recv(),
                Ok(ExecutionEvent::Report(ExecutionReport::Order(report)))
                    if report.client_order_id == Some(ClientOrderId::from("external"))
                        && report.venue_order_id == VenueOrderId::from("8")
                        && report.order_status == OrderStatus::Accepted
                        && report.quantity == Quantity::from("10.000")
                        && report.filled_qty == Quantity::from("0.000")
            ));
            dispatch_user_stream_message(
                BinanceFuturesWsStreamsMessage::OrderUpdate(Box::new(
                    serde_json::from_value(fill).unwrap(),
                )),
                &ctx.dispatch_ctx,
                &ctx.recovery_tx,
            );
        }

        let events: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        server.abort();
        assert_eq!(events.len(), 1);
        assert_eq!(
            state.promoted_algo_order_id(&buy),
            Some(VenueOrderId::from("7"))
        );
        assert!(matches!(
            events.last(),
            Some(ExecutionEvent::Report(ExecutionReport::OrderWithFills(report, fills)))
                if report.client_order_id == Some(ClientOrderId::from("external"))
                    && report.venue_order_id == VenueOrderId::from("8")
                    && fills.len() == 1
                    && fills[0].trade_id == TradeId::from("3")
        ));
    }

    #[rstest]
    #[case::regular(false, false)]
    #[case::linked(true, false)]
    #[case::queried(false, true)]
    #[tokio::test]
    async fn test_recovery_binds_resting_limit_child(
        #[case] linked: bool,
        #[case] queried: bool,
        #[values("0", "4")] filled: &str,
        #[values(false, true)] use_trade_lite: bool,
    ) {
        let status = if filled == "0" {
            "NEW"
        } else {
            "PARTIALLY_FILLED"
        };

        let mut child = venue_order("O-1", status, filled, 2_000);
        let mut algo = close_all_order("TRIGGERED", "0", "0");
        algo["orderType"] = json!("STOP");
        algo["quantity"] = json!("10");
        algo["closePosition"] = json!(false);
        algo["price"] = json!("2000");
        algo.as_object_mut().unwrap().remove("actualQty");

        let wire = if linked || queried { "child" } else { "O-1" };
        if wire == "child" {
            child["clientOrderId"] = json!("child");
        }

        let cumulative = if filled == "0" { "2" } else { "6" };
        let mut update = stream_update(wire, "TRADE", "PARTIALLY_FILLED", 2, ("2", cumulative));
        let mut lite = stream_trade_lite(wire, 2, "2");
        update["o"]["c"] = child["clientOrderId"].clone();
        lite["c"] = child["clientOrderId"].clone();

        let (_venue, mut ctx, mut events, server) = start_gap_venue(GapVenue {
            open: json!([child]),
            orders: vec![child],
            algo_orders: if queried { vec![algo.clone()] } else { vec![] },
            stream: vec![lite, update],
            open_algo: if linked { json!([algo]) } else { json!([]) },
            trades: vec![venue_trade(1, filled)],
            ..Default::default()
        })
        .await;

        Arc::get_mut(&mut ctx.dispatch_ctx).unwrap().use_trade_lite = use_trade_lite;
        let id = ClientOrderId::from("O-1");
        let parent = VenueOrderId::from("2");
        let child = VenueOrderId::from("7");
        track_order(&ctx, id, OrderType::StopLimit);
        ctx.dispatch_ctx
            .dispatch_state
            .insert_algo_order_id(id, parent);
        let events = recover_and_drain(&ctx, &mut events, 2).await;
        server.abort();

        let cache =
            apply_to_engine_with_venue_id("O-1", Some(OrderType::StopLimit), &events, parent);
        let cache = cache.borrow();
        let order = cache.order(&id).unwrap();
        assert!(
            matches!(&events[0], ExecutionEvent::Order(OrderEventAny::Updated(update)) if update.venue_order_id == Some(child))
        );
        assert_eq!(order.venue_order_id(), Some(child));
        assert_eq!(order.trade_ids().last().copied(), Some(&TradeId::from("2")));
        assert_eq!(
            order.filled_qty().as_decimal(),
            Decimal::from_str(cumulative).unwrap()
        );
        assert_eq!(
            ctx.dispatch_ctx.dispatch_state.promoted_algo_order_id(&id),
            Some(child)
        );
        assert!(ctx.dispatch_ctx.triggered_algo_ids.contains(&id));
        assert!(cache.order(&ClientOrderId::from("child")).is_none());
    }

    #[rstest]
    #[tokio::test]
    async fn test_recovery_keeps_child_binding_when_trades_lag(
        #[values(false, true)] use_trade_lite: bool,
    ) {
        let mut algo = close_all_order("FINISHED", "10", "2000");
        algo["quantity"] = json!("10");
        algo["closePosition"] = json!(false);
        let mut child = child_order("FILLED", "10", "10");
        child["clientOrderId"] = json!("child");
        let mut frame = stream_update("child", "TRADE", "FILLED", 1, ("10", "10"));
        frame["o"]["c"] = json!("child");
        frame["o"]["o"] = json!("MARKET");

        let mut lite = stream_trade_lite("child", 1, "10");
        lite["c"] = json!("child");

        let (_venue, mut ctx, mut events, server) = start_gap_venue(GapVenue {
            orders: vec![child],
            algo_orders: vec![algo],
            stream: vec![lite, frame],
            ..Default::default()
        })
        .await;

        let id = ClientOrderId::from("O-1");
        let parent = VenueOrderId::from("2");
        Arc::get_mut(&mut ctx.dispatch_ctx).unwrap().use_trade_lite = use_trade_lite;
        track_order(&ctx, id, OrderType::StopMarket);
        ctx.dispatch_ctx
            .dispatch_state
            .insert_algo_order_id(id, parent);
        let events = recover_and_drain(&ctx, &mut events, 2).await;
        server.abort();
        let cache =
            apply_to_engine_with_venue_id("O-1", Some(OrderType::StopMarket), &events, parent);
        let cache = cache.borrow();
        let order = cache.order(&id).unwrap();
        assert_eq!(order.status(), OrderStatus::Filled);
        assert_eq!(order.venue_order_id(), Some(VenueOrderId::from("7")));
        assert_eq!(order.trade_ids(), vec![&TradeId::from("1")]);
        assert_eq!(
            order.commissions().get(&Currency::USDT()).copied(),
            Some(Money::from("0.01 USDT"))
        );
        assert!(cache.order(&ClientOrderId::from("child")).is_none());
    }

    #[rstest]
    #[tokio::test]
    async fn test_recovery_routes_bound_child_before_and_after_finished() {
        let mut child = venue_order("child", "PARTIALLY_FILLED", "4", 2_000);
        child["clientOrderId"] = json!("child");
        let mut trade = stream_update("child", "TRADE", "FILLED", 2, ("6", "10"));
        trade["o"]["c"] = json!("child");
        let mut finished = stream_algo_finished("10", "10", "2000");
        finished["o"]["o"] = json!("STOP");
        finished["o"]["act"] = json!("LIMIT");

        let (_venue, ctx, mut events, server) = start_gap_venue(GapVenue {
            open: json!([child]),
            trades: vec![venue_trade(1, "4")],
            stream: vec![finished, trade],
            ..Default::default()
        })
        .await;

        let id = ClientOrderId::from("O-1");
        let state = &ctx.dispatch_ctx.dispatch_state;
        track_order(&ctx, id, OrderType::StopLimit);
        state.insert_algo_order_id(id, VenueOrderId::from("2"));
        assert_eq!(
            state.promote_algo_order_id(id, VenueOrderId::from("7")),
            Some(true)
        );

        let events = recover_and_drain(&ctx, &mut events, 2).await;
        server.abort();
        assert!(matches!(
            &events[0],
            ExecutionEvent::Report(ExecutionReport::OrderWithFills(report, fills))
                if report.client_order_id == Some(id)
                    && fills.len() == 1
                    && fills[0].trade_id == TradeId::from("1")
        ));
        assert!(matches!(
            events.last(),
            Some(ExecutionEvent::Report(ExecutionReport::Fill(fill)))
                if fill.client_order_id == Some(id)
                    && fill.trade_id == TradeId::from("2")
        ));
        let cache = apply_to_engine("O-1", Some(OrderType::StopLimit), &events);
        let cache = cache.borrow();
        let order = cache.order(&id).unwrap();
        assert_eq!(order.status(), OrderStatus::Filled);
        assert_eq!(
            order.trade_ids(),
            vec![&TradeId::from("1"), &TradeId::from("2")]
        );
        assert_eq!(
            order.commissions().get(&Currency::USDT()).copied(),
            Some(Money::from("0.02 USDT"))
        );
        assert!(cache.order(&ClientOrderId::from("child")).is_none());
    }

    #[rstest]
    #[tokio::test]
    async fn test_recovery_keeps_restored_child_size_across_snapshots(
        #[values("2", "7")] restored: &str,
    ) {
        let mut algo = close_all_order("TRIGGERED", "4", "2000");
        algo["quantity"] = json!("10");
        algo["closePosition"] = json!(false);
        let child = child_order("PARTIALLY_FILLED", "6", "4");

        let (_venue, ctx, mut events, server) = start_gap_venue(GapVenue {
            open: json!([child]),
            open_algo: json!([algo]),
            trades: vec![venue_trade(1, "4")],
            ..Default::default()
        })
        .await;

        let id = ClientOrderId::from("O-1");
        let parent = VenueOrderId::from(restored);
        let original =
            apply_to_engine_with_venue_id("O-1", Some(OrderType::StopMarket), &[], parent);
        ctx.dispatch_ctx.dispatch_state.restore_order(
            &original.borrow().order(&id).unwrap(),
            None,
            2,
        );
        let mut all = recover_and_drain(&ctx, &mut events, 0).await;
        all.extend(recover_and_drain(&ctx, &mut events, 0).await);
        server.abort();

        let updates: Vec<_> = all
            .iter()
            .filter_map(|event| match event {
                ExecutionEvent::Order(OrderEventAny::Updated(update)) => Some(update.quantity),
                _ => None,
            })
            .collect();

        assert_eq!(updates, vec![Quantity::from("6.000")]);
        let cache = apply_to_engine_with_venue_id("O-1", Some(OrderType::StopMarket), &all, parent);
        let cache = cache.borrow();
        let order = cache.order(&id).unwrap();
        assert_eq!(order.quantity(), Quantity::from("6.000"));
        assert_eq!(order.filled_qty(), Quantity::from("4.000"));
        assert_eq!(order.venue_order_id(), Some(VenueOrderId::from("7")));
        assert_eq!(order.trade_ids(), vec![&TradeId::from("1")]);
    }

    #[rstest]
    #[tokio::test]
    async fn test_recovery_external_algo_uses_child_id() {
        let mut algo = close_all_order("TRIGGERED", "6", "2000");
        algo["clientAlgoId"] = json!("web_123");

        let (_venue, ctx, mut events, server) = start_gap_venue(GapVenue {
            open_algo: json!([algo]),
            orders: vec![child_order("FILLED", "6", "6")],
            trades: vec![venue_trade(3, "6")],
            ..Default::default()
        })
        .await;

        let events = recover_and_drain(&ctx, &mut events, 0).await;
        server.abort();

        let [ExecutionEvent::Report(ExecutionReport::OrderWithFills(order, fills))] =
            events.as_slice()
        else {
            panic!("Expected an external order with fills, was {events:?}");
        };

        assert_eq!(order.client_order_id, Some(ClientOrderId::from("web_123")));
        assert_eq!(order.venue_order_id, VenueOrderId::from("7"));
        assert_eq!(order.order_status, OrderStatus::Filled);
        assert_eq!(fills.len(), 1);
        assert_eq!(fills[0].trade_id, TradeId::from("3"));
    }

    #[rstest]
    #[tokio::test]
    async fn test_recovery_unfilled_orders_without_position_ids() {
        let mut canceled = venue_order("O-4", "CANCELED", "0", 4_000);
        canceled["orderId"] = json!(9);
        canceled.as_object_mut().unwrap().remove("positionSide");
        let mut regular = venue_order("O-2", "NEW", "0", 1_000);
        let mut algo = close_all_order("NEW", "0", "0");
        let mut incomplete = venue_order("O-3", "PARTIALLY_FILLED", "2", 2_000);
        incomplete["orderId"] = json!(8);
        incomplete.as_object_mut().unwrap().remove("positionSide");
        regular.as_object_mut().unwrap().remove("positionSide");
        algo.as_object_mut().unwrap().remove("positionSide");
        algo["createTime"] = json!(1_000);
        algo["updateTime"] = json!(3_000);
        algo["quantity"] = json!("10");
        algo["closePosition"] = json!(false);

        let (_venue, mut ctx, mut events, server) = start_gap_venue(GapVenue {
            open: json!([regular, incomplete]),
            orders: vec![canceled],
            open_algo: json!([algo]),
            ..Default::default()
        })
        .await;

        Arc::get_mut(&mut ctx.dispatch_ctx)
            .unwrap()
            .use_position_ids = false;
        track_order(&ctx, ClientOrderId::from("O-4"), OrderType::Limit);
        let events = recover_and_drain(&ctx, &mut events, 0).await;
        server.abort();
        assert!(matches!(
            events.last(),
            Some(ExecutionEvent::Report(ExecutionReport::Order(report)))
                if report.order_status == OrderStatus::Canceled
                    && report.venue_position_id.is_none()
        ));
        assert_eq!(
            reported_ids(&events),
            vec![
                ClientOrderId::from("O-2"),
                ClientOrderId::from("O-1"),
                ClientOrderId::from("O-4")
            ]
        );
    }

    #[rstest]
    #[tokio::test]
    async fn test_recovery_keeps_amendment_confirmed_before_connect(
        #[values(false, true)] restored: bool,
    ) {
        let (_venue, mut ctx, mut events, server) = start_gap_venue(GapVenue {
            open: json!([venue_order("O-1", "PARTIALLY_FILLED", "4", 2_000)]),
            trades: vec![venue_trade(1, "4")],
            ..Default::default()
        })
        .await;

        let id = ClientOrderId::from("O-1");
        track_order(&ctx, id, OrderType::Limit);
        let mut amendment = stream_update("O-1", "AMENDMENT", "NEW", 0, ("0", "0"));
        amendment["o"]["q"] = json!("6");
        amendment["o"]["p"] = json!("2050");
        dispatch_user_stream_message(
            BinanceFuturesWsStreamsMessage::OrderUpdate(Box::new(
                serde_json::from_value(amendment).unwrap(),
            )),
            &ctx.dispatch_ctx,
            &ctx.recovery_tx,
        );
        let mut prior = vec![events.try_recv().unwrap()];
        if restored {
            let cache = apply_to_engine("O-1", Some(OrderType::Limit), &prior);
            let state = Arc::new(WsDispatchState::default());
            state.restore_order(&cache.borrow().order(&id).unwrap(), None, 2);
            Arc::get_mut(&mut ctx.dispatch_ctx).unwrap().dispatch_state = state;
        }

        prior.extend(recover_and_drain(&ctx, &mut events, 0).await);
        server.abort();
        let cache = apply_to_engine("O-1", Some(OrderType::Limit), &prior);
        let cache = cache.borrow();
        let order = cache.order(&id).unwrap();
        assert_eq!(order.quantity(), Quantity::from("6.000"));
        assert_eq!(order.price(), Some(Price::from("2050.00")));
        assert_eq!(order.filled_qty(), Quantity::from("4.000"));
    }

    #[rstest]
    #[tokio::test]
    async fn test_recovery_binds_parent_before_child_stream() {
        let mut algo = close_all_order("NEW", "0", "0");
        algo["quantity"] = json!("10");
        algo["closePosition"] = json!(false);

        let (_venue, ctx, mut events, server) = start_gap_venue(GapVenue {
            open_algo: json!([algo]),
            stream: vec![stream_update("O-1", "NEW", "NEW", 0, ("0", "0"))],
            ..Default::default()
        })
        .await;

        let id = ClientOrderId::from("O-1");
        track_order(&ctx, id, OrderType::StopMarket);
        let events = recover_and_drain(&ctx, &mut events, 1).await;
        server.abort();
        let cache = apply_to_engine_with_venue_id(
            "O-1",
            Some(OrderType::StopMarket),
            &events,
            VenueOrderId::from("2"),
        );
        assert_eq!(
            cache.borrow().order(&id).unwrap().venue_order_id(),
            Some(VenueOrderId::from("7"))
        );
        assert_eq!(
            ctx.dispatch_ctx.dispatch_state.promoted_algo_order_id(&id),
            Some(VenueOrderId::from("7"))
        );
    }

    #[rstest]
    #[case::resized("14", "12", false)]
    #[case::restored("10", "4", true)]
    #[tokio::test]
    async fn test_recovery_resizes_expired_child_before_gap_fill(
        #[case] quantity: &str,
        #[case] filled: &str,
        #[case] restored: bool,
        #[values(false, true)] finished: bool,
    ) {
        let (venue, ctx, mut events, server) = start_gap_venue(GapVenue {
            algo_orders: vec![close_all_order("FINISHED", filled, "2000")],
            orders: vec![child_order("EXPIRED", quantity, filled)],
            trades: vec![venue_trade(1, filled)],
            ..Default::default()
        })
        .await;

        let id = ClientOrderId::from("O-1");

        let parent = if restored {
            let parent = VenueOrderId::from("2");
            let cache =
                apply_to_engine_with_venue_id("O-1", Some(OrderType::StopMarket), &[], parent);
            ctx.dispatch_ctx.dispatch_state.restore_order(
                &cache.borrow().order(&id).unwrap(),
                None,
                2,
            );
            parent
        } else {
            track_order(&ctx, id, OrderType::StopMarket);
            VenueOrderId::from("7")
        };

        let mut expired = stream_update("O-1", "EXPIRED", "EXPIRED", 0, ("0", filled));
        expired["o"]["q"] = json!(quantity);
        expired["o"]["o"] = json!("MARKET");
        expired["o"]["ot"] = json!("STOP_MARKET");
        expired["o"]["cp"] = json!(true);
        let mut frames = vec![expired];
        if finished {
            frames.push(stream_algo_finished("0", filled, "2000"));
        }

        spawn_old_stream(&ctx, venue, frames).await;
        let events = recover_and_drain(&ctx, &mut events, 0).await;
        server.abort();
        let cache =
            apply_to_engine_with_venue_id("O-1", Some(OrderType::StopMarket), &events, parent);
        let cache = cache.borrow();
        let order = cache.order(&id).unwrap();
        assert_eq!(order.quantity(), Quantity::from(quantity));
        assert_eq!(order.filled_qty(), Quantity::from(filled));
        assert_eq!(order.trade_ids(), vec![&TradeId::from("1")]);
        assert_eq!(order.status(), OrderStatus::Expired);
        assert_eq!(order.venue_order_id(), Some(VenueOrderId::from("7")));

        let fill_id = order.events_ref().iter().find_map(|event| {
            if let OrderEventAny::Filled(fill) = event {
                Some(fill.venue_order_id)
            } else {
                None
            }
        });

        assert_eq!(fill_id, Some(VenueOrderId::from("7")));
    }

    #[rstest]
    #[tokio::test]
    async fn test_recovery_keeps_newer_terms_after_trade_replay(
        #[values(false, true)] use_trade_lite: bool,
    ) {
        let mut older = stream_update("O-1", "AMENDMENT", "NEW", 0, ("0", "0"));
        older["o"]["q"] = json!("6");
        older["o"]["p"] = json!("2050");
        let mut replay = stream_update("O-1", "TRADE", "PARTIALLY_FILLED", 1, ("4", "4"));
        replay["o"]["q"] = json!("6");
        replay["o"]["p"] = json!("2050");

        let (venue, mut ctx, mut events, server) = start_gap_venue(GapVenue {
            open: json!([venue_order("O-1", "NEW", "0", 1_000)]),
            open_after_drain: Some(json!([venue_order("O-1", "PARTIALLY_FILLED", "4", 4_000)])),
            trades: vec![venue_trade(1, "4")],
            stream: vec![replay],
            ..Default::default()
        })
        .await;

        Arc::get_mut(&mut ctx.dispatch_ctx).unwrap().use_trade_lite = use_trade_lite;
        let id = ClientOrderId::from("O-1");
        track_order(&ctx, id, OrderType::Limit);
        spawn_old_stream(&ctx, venue, vec![older]).await;
        let events = recover_and_drain(&ctx, &mut events, 1).await;
        server.abort();

        let cache = apply_to_engine("O-1", Some(OrderType::Limit), &events);
        let cache = cache.borrow();
        let order = cache.order(&id).unwrap();
        assert_eq!(order.price(), Some(Price::from("2000.00")));
        assert_eq!(order.quantity(), Quantity::from("10.000"));
        assert_eq!(order.filled_qty(), Quantity::from("4.000"));
        assert_eq!(order.trade_ids(), vec![&TradeId::from("1")]);
    }

    #[rstest]
    #[tokio::test]
    async fn test_recovery_upsizes_pending_cancel_before_interleaved_fill() {
        let mut first = venue_order("O-1", "CANCELED", "11", 4_000);
        first["origQty"] = json!("12");
        let mut other = venue_order("O-2", "NEW", "0", 2_000);
        other["orderId"] = json!(8);

        let (_venue, ctx, mut events, server) = start_gap_venue(GapVenue {
            open: json!([other]),
            orders: vec![first],
            trades: vec![venue_trade(1, "11")],
            ..Default::default()
        })
        .await;

        let id = ClientOrderId::from("O-1");
        track_order(&ctx, id, OrderType::Limit);
        register_cancel(&ctx, id);
        let mut all = cancel_events(id, false);
        all.extend(recover_and_drain(&ctx, &mut events, 0).await);
        server.abort();
        let cache = apply_to_engine("O-1", Some(OrderType::Limit), &all);
        let cache = cache.borrow();
        let order = cache.order(&id).unwrap();
        assert_eq!(order.quantity(), Quantity::from("12.000"));
        assert_eq!(order.filled_qty(), Quantity::from("11.000"));
        assert_eq!(order.trade_ids(), vec![&TradeId::from("1")]);
        assert_eq!(order.status(), OrderStatus::Canceled);
    }

    #[rstest]
    #[case::rest(false, false, false)]
    #[case::stream(true, false, false)]
    #[case::deferred(true, true, false)]
    #[case::old_stream(true, true, true)]
    #[case::later_query(false, true, false)]
    #[tokio::test]
    async fn test_recovery_orders_interleaved_trades_before_cancel(
        #[case] stream_sell: bool,
        #[case] deferred: bool,
        #[case] old_stream: bool,
    ) {
        let mut first = venue_order("O-1", "CANCELED", "2", 4_000);
        first["avgPrice"] = json!("110");
        let mut second = venue_order("O-2", "CANCELED", "1", 5_000);
        second["orderId"] = json!(8);
        second["side"] = json!("SELL");
        second["avgPrice"] = json!("110");
        let mut trades: Vec<_> = (1..=3).map(|id| venue_trade(id, "1")).collect();
        trades[0]["price"] = json!("100");
        trades[1]["price"] = json!("110");
        trades[1]["orderId"] = json!(8);
        trades[1]["side"] = json!("SELL");
        trades[1]["buyer"] = json!(false);
        trades[2]["price"] = json!("120");

        let mut sell_frame = stream_update("O-2", "TRADE", "PARTIALLY_FILLED", 2, ("1", "1"));
        sell_frame["T"] = json!(1_002);
        sell_frame["o"]["T"] = json!(1_002);
        sell_frame["o"]["i"] = json!(8);
        sell_frame["o"]["S"] = json!("SELL");
        sell_frame["o"]["R"] = json!(true);
        sell_frame["o"]["L"] = json!("110");

        let mut venue = GapVenue {
            trades,
            ..Default::default()
        };

        let later_query = deferred && !stream_sell;

        if deferred {
            first["status"] = json!("PARTIALLY_FILLED");
            venue.open = json!([first]);

            if later_query {
                second["status"] = json!("PARTIALLY_FILLED");
                second["reduceOnly"] = json!(true);
                venue.orders.push(second);
            } else {
                let mut buy_frame =
                    stream_update("O-1", "TRADE", "PARTIALLY_FILLED", 1, ("1", "1"));
                buy_frame["T"] = json!(1_001);
                buy_frame["o"]["T"] = json!(1_001);
                buy_frame["o"]["L"] = json!("100");
                venue.stream = vec![buy_frame, sell_frame];
            }
        } else if stream_sell {
            venue.orders.push(first);
            venue.stream.push(sell_frame);
        } else {
            venue.orders = vec![first, second];
        }

        let old = old_stream.then(|| std::mem::take(&mut venue.stream));
        let (venue, ctx, mut events, server) = start_gap_venue(venue).await;
        let buy = ClientOrderId::from("O-1");
        let sell = ClientOrderId::from("O-2");
        let parent = ClientOrderId::from("stop");
        if deferred {
            track_order(&ctx, parent, OrderType::StopLimit);
        } else {
            track_order(&ctx, buy, OrderType::Limit);
        }

        if !stream_sell && !deferred {
            track_order(&ctx, sell, OrderType::Limit);
            ctx.dispatch_ctx
                .dispatch_state
                .order_identities
                .get_mut(&sell)
                .unwrap()
                .order_side = OrderSide::Sell;
        }

        let events = if deferred {
            let first = if later_query {
                recover_and_drain(&ctx, &mut events, 0).await
            } else if let Some(updates) = old {
                spawn_old_stream(&ctx, venue, updates).await;
                recover_and_drain(&ctx, &mut events, 0).await
            } else {
                recover_with_buffered_trades(&ctx, &mut events, venue.stream.len()).await
            };

            assert!(first.is_empty());

            if later_query {
                let (mut report, _) = ctx
                    .report_client
                    .request_stream_order(
                        crypto_perpetual_ethusdt().id,
                        sell,
                        OrderType::Limit,
                        None,
                    )
                    .await
                    .unwrap()
                    .unwrap();
                let mut fills = recover_order_fills(&ctx, &mut report).await.unwrap();
                assert!(
                    ctx.dispatch_ctx
                        .recovery
                        .lock()
                        .defer_recovered_report(&report, &mut fills)
                );
            }

            ctx.dispatch_ctx.dispatch_state.cleanup_terminal(parent);
            ctx.dispatch_ctx.replay_child_updates(None);
            std::iter::from_fn(|| events.try_recv().ok()).collect()
        } else if stream_sell {
            recover_with_buffered_trades(&ctx, &mut events, 1).await
        } else {
            recover_and_drain(&ctx, &mut events, 0).await
        };

        server.abort();
        let cache = apply_to_engine("O-1", None, &events);
        let cache = cache.borrow();
        let positions = cache.positions_open(None, None, None, None, None);
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].quantity, Quantity::from("1.000"));
        assert_eq!(positions[0].avg_px_open, Decimal::from(120));

        if stream_sell || later_query {
            assert_eq!(reported_ids(&events), vec![buy, sell, buy]);
            return;
        }

        assert_eq!(reported_ids(&events), vec![buy, sell, buy, sell]);

        let statuses: Vec<_> = events
            .iter()
            .map(|event| match event {
                ExecutionEvent::Report(
                    ExecutionReport::Order(report) | ExecutionReport::OrderWithFills(report, _),
                ) => report.order_status,
                _ => panic!("Expected order report"),
            })
            .collect();

        assert_eq!(
            statuses,
            vec![
                OrderStatus::PartiallyFilled,
                OrderStatus::PartiallyFilled,
                OrderStatus::Canceled,
                OrderStatus::Canceled
            ]
        );
        assert_eq!(cache.order(&buy).unwrap().status(), OrderStatus::Canceled);
        assert_eq!(cache.order(&sell).unwrap().status(), OrderStatus::Canceled);
    }

    #[tokio::test]
    async fn test_recovery_inserts_earlier_buy_before_other_orders() {
        let mut earlier = venue_order("O-1", "PARTIALLY_FILLED", "1", 1_001);
        earlier["avgPrice"] = json!("100");
        earlier["orderId"] = json!(6);
        let mut trade = venue_trade(1, "1");
        trade["orderId"] = json!(6);
        trade["price"] = json!("100");

        let mut buy = stream_update("O-2", "TRADE", "PARTIALLY_FILLED", 2, ("1", "1"));
        buy["o"]["L"] = json!("120");
        let mut sell = stream_update("O-3", "TRADE", "PARTIALLY_FILLED", 3, ("1", "1"));
        sell["o"]["i"] = json!(8);
        sell["o"]["S"] = json!("SELL");
        sell["o"]["R"] = json!(true);
        sell["o"]["L"] = json!("110");

        let (venue, ctx, mut events, server) = start_gap_venue(GapVenue {
            open: json!([earlier]),
            trades: vec![trade],
            ..Default::default()
        })
        .await;

        let parent = ClientOrderId::from("stop");
        track_order(&ctx, parent, OrderType::StopLimit);
        spawn_old_stream(&ctx, venue, vec![buy, sell]).await;
        let mut all = recover_and_drain(&ctx, &mut events, 0).await;
        ctx.dispatch_ctx.dispatch_state.cleanup_terminal(parent);
        ctx.dispatch_ctx.replay_child_updates(None);
        all.extend(std::iter::from_fn(|| events.try_recv().ok()));
        server.abort();

        let cache = apply_to_engine("O-1", None, &all);
        let cache = cache.borrow();
        let positions = cache.positions_open(None, None, None, None, None);

        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].quantity, Quantity::from("1.000"));
        assert_eq!(positions[0].avg_px_open, Decimal::from(110));
    }

    #[rstest]
    #[case::listed(false, false, false)]
    #[case::stale_parent(true, false, false)]
    #[case::failed_refresh(true, true, false)]
    #[case::trade_lite(false, false, true)]
    #[tokio::test]
    async fn test_recovery_waits_for_triggering_parent_before_later_buy(
        #[case] stale_parent: bool,
        #[case] failed_refresh: bool,
        #[case] use_trade_lite: bool,
    ) {
        let mut parent = close_all_order("NEW", "0", "0");
        parent["algoStatus"] = json!("TRIGGERING");
        parent["quantity"] = json!("10");
        parent["closePosition"] = json!(false);
        let mut child = child_order("PARTIALLY_FILLED", "10", "6");
        child["clientOrderId"] = json!("child");
        child["reduceOnly"] = json!(false);
        let mut later = venue_order("later", "PARTIALLY_FILLED", "4", 3_002);
        later["orderId"] = json!(8);
        let mut second = venue_trade(3, "4");
        second["orderId"] = json!(8);

        let mut first = parent.clone();
        if stale_parent {
            first["algoStatus"] = json!("NEW");
        }

        let (venue, mut ctx, mut events, server) = start_gap_venue(GapVenue {
            open: json!([child, later]),
            open_algo: json!([first]),
            open_after_drain: failed_refresh.then_some(Value::Null),
            open_algo_after_drain: (!failed_refresh).then(|| json!([parent])),
            algo_orders: vec![parent],
            trades: vec![venue_trade(2, "6"), second],
            ..Default::default()
        })
        .await;

        if use_trade_lite {
            Arc::get_mut(&mut ctx.dispatch_ctx).unwrap().use_trade_lite = true;
            track_order(&ctx, ClientOrderId::from("later"), OrderType::Limit);
        }

        if stale_parent {
            spawn_old_stream(&ctx, venue, Vec::new()).await;
        }

        let id = ClientOrderId::from("O-1");
        let parent_id = VenueOrderId::from("2");
        track_order(&ctx, id, OrderType::StopMarket);
        ctx.dispatch_ctx
            .dispatch_state
            .insert_algo_order_id(id, parent_id);

        let before = recover_and_drain(&ctx, &mut events, 0).await;
        assert!(before.is_empty());

        if use_trade_lite {
            let mut lite = stream_trade_lite("later", 3, "4");
            lite["i"] = json!(8);
            dispatch_user_stream_message(
                BinanceFuturesWsStreamsMessage::TradeLite(Box::new(
                    serde_json::from_value(lite).unwrap(),
                )),
                &ctx.dispatch_ctx,
                &ctx.recovery_tx,
            );
            assert!(events.try_recv().is_err());
        }

        let mut trigger = stream_algo_finished("10", "6", "2000");
        trigger["o"]["X"] = json!("TRIGGERED");
        trigger["o"]["R"] = json!(false);
        dispatch_user_stream_message(
            BinanceFuturesWsStreamsMessage::AlgoUpdate(Box::new(
                serde_json::from_value(trigger).unwrap(),
            )),
            &ctx.dispatch_ctx,
            &ctx.recovery_tx,
        );
        let all: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        server.abort();

        assert!(matches!(all.first(), Some(ExecutionEvent::Order(_))));
        assert_eq!(
            reported_ids(&all[1..]),
            vec![id, ClientOrderId::from("later")]
        );
        let cache =
            apply_to_engine_with_venue_id("O-1", Some(OrderType::StopMarket), &all, parent_id);
        let cache = cache.borrow();
        let order = cache.order(&id).unwrap();
        assert_eq!(order.venue_order_id(), Some(VenueOrderId::from("7")));
        assert_eq!(order.trade_ids(), vec![&TradeId::from("2")]);
        assert_eq!(order.filled_qty(), Quantity::from("6.000"));
        assert!(cache.order(&ClientOrderId::from("child")).is_none());
        assert_eq!(
            cache
                .order(&ClientOrderId::from("later"))
                .unwrap()
                .trade_ids(),
            vec![&TradeId::from("3")]
        );
    }

    #[rstest]
    #[case::missing(false, false)]
    #[case::listed(true, false)]
    #[case::stream_child(true, true)]
    #[tokio::test]
    async fn test_recovery_routes_rest_fill_after_buffered_trigger(
        #[case] triggering: bool,
        #[case] stream_child: bool,
    ) {
        let mut child = child_order("PARTIALLY_FILLED", "10", "6");
        child["clientOrderId"] = json!("child");
        let mut trigger = stream_algo_finished("10", "6", "2000");
        trigger["o"]["X"] = json!("TRIGGERED");
        let mut earlier = stream_update("other", "TRADE", "FILLED", 1, ("10", "10"));
        earlier["o"]["i"] = json!(8);
        let mut trade = venue_trade(2, "6");
        trade["time"] = json!(3_001);

        let mut venue = GapVenue {
            open: json!([child]),
            trades: vec![trade],
            ..Default::default()
        };

        if triggering {
            let mut parent = close_all_order("NEW", "0", "0");
            parent["algoStatus"] = json!("TRIGGERING");
            parent["quantity"] = json!("10");
            parent["closePosition"] = json!(false);
            venue.open_algo = json!([parent]);
            let mut repeat = stream_update("child", "TRADE", "PARTIALLY_FILLED", 2, ("6", "6"));
            repeat["o"]["o"] = json!("MARKET");
            repeat["o"]["T"] = json!(3_001);
            repeat["T"] = json!(3_001);
            repeat["E"] = json!(3_001);

            if stream_child {
                venue.open = json!([venue_order("other", "PARTIALLY_FILLED", "6", 3_002)]);
                venue.open[0]["orderId"] = json!(8);
                venue.trades[0]["orderId"] = json!(8);
                venue.trades[0]["id"] = json!(3);
                venue.trades[0]["time"] = json!(3_002);
                venue.stream = vec![trigger, repeat];
            } else {
                venue.stream = vec![earlier, trigger, repeat];
            }
        } else {
            venue.stream = vec![trigger, earlier];
        }

        let (venue, ctx, mut events, server) = start_gap_venue(venue).await;

        let id = ClientOrderId::from("O-1");
        let parent = VenueOrderId::from("2");
        track_order(&ctx, id, OrderType::StopMarket);
        ctx.dispatch_ctx
            .dispatch_state
            .insert_algo_order_id(id, parent);
        let all = recover_with_buffered_trades(&ctx, &mut events, venue.stream.len()).await;
        server.abort();

        let cache = apply_to_engine_with_venue_id("O-1", Some(OrderType::StopMarket), &all, parent);
        let cache = cache.borrow();
        let order = cache.order(&id).unwrap();
        assert_eq!(order.venue_order_id(), Some(VenueOrderId::from("7")));
        assert_eq!(order.trade_ids(), vec![&TradeId::from("2")]);
        assert_eq!(order.filled_qty(), Quantity::from("6.000"));
        assert!(cache.order(&ClientOrderId::from("child")).is_none());
    }

    #[tokio::test]
    async fn test_recovery_applies_partial_fill_before_buffered_expiry() {
        let order = venue_order("O-1", "PARTIALLY_FILLED", "4", 3_000);
        let mut trade = venue_trade(2, "4");
        trade["time"] = json!(3_000);

        let mut earlier = stream_update("other", "TRADE", "FILLED", 1, ("10", "10"));
        earlier["o"]["i"] = json!(8);

        let (_venue, ctx, mut events, server) = start_gap_venue(GapVenue {
            open: json!([order]),
            trades: vec![trade],
            stream: vec![
                stream_update("O-1", "EXPIRED", "EXPIRED", 0, ("0", "4")),
                earlier,
            ],
            ..Default::default()
        })
        .await;

        let id = ClientOrderId::from("O-1");
        track_order(&ctx, id, OrderType::Limit);
        let all = recover_with_buffered_trades(&ctx, &mut events, 2).await;
        server.abort();
        let cache = apply_to_engine("O-1", Some(OrderType::Limit), &all);
        let cache = cache.borrow();
        let order = cache.order(&id).unwrap();
        assert_eq!(order.trade_ids(), vec![&TradeId::from("2")]);
        assert_eq!(order.filled_qty(), Quantity::from("4.000"));
        assert_eq!(order.status(), OrderStatus::Expired);
    }

    #[rstest]
    #[tokio::test]
    async fn test_recovery_binds_child_before_fills(
        #[values(false, true)] restored: bool,
        #[values(false, true)] buffered: bool,
    ) {
        let mut new = stream_update("child", "NEW", "NEW", 0, ("0", "0"));
        new["o"]["o"] = json!("MARKET");
        new["T"] = json!(1_000);
        new["o"]["T"] = json!(1_000);

        let (venue, ctx, mut events, server) = start_gap_venue(GapVenue {
            orders: vec![child_order("FILLED", "6", "6")],
            algo_orders: vec![close_all_order("FINISHED", "6", "2000")],
            trades: vec![venue_trade(1, "6")],
            stream: if buffered { vec![new] } else { vec![] },
            ..Default::default()
        })
        .await;

        let id = ClientOrderId::from("O-1");
        let parent = VenueOrderId::from("2");
        track_order(&ctx, id, OrderType::StopMarket);
        let state = &ctx.dispatch_ctx.dispatch_state;
        if restored {
            state.record_order_update(
                id,
                parent,
                Quantity::from("10.000"),
                Price::from("0.00"),
                Some(Price::from("2000.00")),
            );
        } else {
            state.insert_algo_order_id(id, parent);
        }

        let events = if buffered {
            recover_with_buffered_trades(&ctx, &mut events, 1).await
        } else {
            recover_and_drain(&ctx, &mut events, 0).await
        };

        server.abort();

        assert_eq!(venue.order_queries.load(Ordering::SeqCst), 1);
        let cache =
            apply_to_engine_with_venue_id("O-1", Some(OrderType::StopMarket), &events, parent);
        let cache = cache.borrow();
        assert!(cache.order(&ClientOrderId::from("child")).is_none());
        let order = cache.order(&id).unwrap();
        assert_eq!(order.venue_order_id(), Some(VenueOrderId::from("7")));
        assert_eq!(order.trade_ids(), vec![&TradeId::from("1")]);
        assert_eq!(order.quantity(), Quantity::from("6.000"));
        assert_eq!(order.filled_qty(), Quantity::from("6.000"));
        assert_eq!(order.status(), OrderStatus::Filled);
    }

    #[rstest]
    #[case::tracked_quantity("10", "10")]
    #[case::close_all("0", "10")]
    #[case::close_all_above_tracked_quantity("0", "12")]
    #[tokio::test]
    async fn test_recovery_stops_tracking_triggered_order_filled_by_report(
        #[case] quantity: &str,
        #[case] filled: &str,
        #[values(false, true)] trade_repeated: bool,
        #[values(false, true)] use_trade_lite: bool,
    ) {
        let mut order = close_all_order("TRIGGERED", filled, "2000");
        order["quantity"] = json!(quantity);
        order["closePosition"] = json!(quantity == "0");

        let stream = if trade_repeated {
            vec![close_all_trade(filled)]
        } else {
            Vec::new()
        };

        let stream_len = stream.len();

        let (_venue, mut ctx, mut events, server) = start_gap_venue(GapVenue {
            orders: vec![child_order("FILLED", filled, filled)],
            trades: vec![venue_trade(1, filled)],
            open_algo: json!([order]),
            stream,
            ..Default::default()
        })
        .await;

        Arc::get_mut(&mut ctx.dispatch_ctx).unwrap().use_trade_lite = use_trade_lite;
        track_order(&ctx, ClientOrderId::from("O-1"), OrderType::StopMarket);

        let events = recover_and_drain(&ctx, &mut events, stream_len).await;
        server.abort();

        let [
            ExecutionEvent::Order(OrderEventAny::Updated(update)),
            report,
        ] = events.as_slice()
        else {
            panic!("Expected child binding and report, was {events:?}");
        };

        assert_eq!(update.venue_order_id, Some(VenueOrderId::from("7")));
        assert_eq!(
            update.quantity.as_decimal(),
            Decimal::from_str(filled).unwrap()
        );
        assert_eq!(
            reported_ids(std::slice::from_ref(report)),
            vec![ClientOrderId::from("O-1")]
        );
        let cache = apply_to_engine("O-1", Some(OrderType::StopMarket), &events);
        let cache = cache.borrow();
        let order = cache.order(&ClientOrderId::from("O-1")).unwrap();
        assert_eq!(
            order.filled_qty().as_decimal(),
            Decimal::from_str(filled).unwrap()
        );
        assert_eq!(order.status(), OrderStatus::Filled);
        assert!(ctx.dispatch_ctx.dispatch_state.order_identities.is_empty());
    }

    #[rstest]
    #[case::close_all("0", "4", "6")]
    #[case::partially_filled("10", "4", "10")]
    #[case::unfilled("10", "0", "10")]
    #[tokio::test]
    async fn test_recovery_closes_finished_algo_order_once(
        #[case] quantity: &str,
        #[case] filled: &str,
        #[case] child_quantity: &str,
        #[values("CANCELED", "EXPIRED")] child_status: &str,
    ) {
        let mut order = close_all_order("FINISHED", filled, "2000");
        order["quantity"] = json!(quantity);
        order["closePosition"] = json!(quantity == "0");
        let mut child = stream_update("O-1", child_status, child_status, 0, ("0", filled));
        child["o"]["q"] = json!(child_quantity);

        let (venue, ctx, mut events, server) = start_gap_venue(GapVenue {
            orders: vec![child_order("CANCELED", child_quantity, filled)],
            trades: vec![venue_trade(1, filled)],
            algo_orders: vec![order],
            stream: vec![child],
            ..Default::default()
        })
        .await;

        track_order(&ctx, ClientOrderId::from("O-1"), OrderType::StopMarket);
        let finished = stream_algo_finished(quantity, filled, "2000");
        spawn_old_stream(&ctx, venue, vec![finished]).await;

        let events = recover_and_drain(&ctx, &mut events, 1).await;
        server.abort();

        let reports = if filled == "0" {
            &events[..]
        } else {
            assert!(
                matches!(events.first(), Some(ExecutionEvent::Order(OrderEventAny::Updated(update)))
                if update.venue_order_id == Some(VenueOrderId::from("7"))
                && update.quantity.as_decimal() == Decimal::from_str(child_quantity).unwrap())
            );
            &events[1..]
        };

        assert_eq!(reported_ids(reports), vec![ClientOrderId::from("O-1")]);
        let cache = apply_to_engine_with_venue_id(
            "O-1",
            Some(OrderType::StopMarket),
            &events,
            VenueOrderId::from("2"),
        );
        let cache = cache.borrow();
        let order = cache.order(&ClientOrderId::from("O-1")).unwrap();
        assert_eq!(
            order.filled_qty().as_decimal(),
            Decimal::from_str(filled).unwrap()
        );

        if filled != "0" {
            assert_eq!(order.venue_order_id(), Some(VenueOrderId::from("7")));
            assert_eq!(
                order.quantity().as_decimal(),
                Decimal::from_str(child_quantity).unwrap()
            );
        }

        assert_eq!(order.status(), OrderStatus::Canceled);
    }

    #[rstest]
    #[case::filled(OrderType::Limit, "FILLED", "10", OrderStatus::Filled)]
    #[case::canceled(OrderType::Limit, "CANCELED", "0", OrderStatus::Canceled)]
    #[case::algo_filled(OrderType::StopMarket, "FILLED", "10", OrderStatus::Filled)]
    #[tokio::test]
    async fn test_recovery_stops_tracking_closed_order(
        #[case] order_type: OrderType,
        #[case] status: &str,
        #[case] filled: &str,
        #[case] expected: OrderStatus,
    ) {
        let client_order_id = ClientOrderId::from("O-1");
        let order = venue_order("O-1", status, filled, 2_000);
        let algo_order = json!({
            "algoId": 2,
            "clientAlgoId": order["clientOrderId"],
            "algoType": "CONDITIONAL",
            "orderType": "STOP_MARKET",
            "symbol": "ETHUSDT",
            "side": "BUY",
            "positionSide": "BOTH",
            "quantity": "10",
            "algoStatus": "FINISHED",
            "triggerPrice": "2000",
            "actualOrderId": "7",
        });

        let (_venue, ctx, mut events, server) = start_gap_venue(GapVenue {
            trades: vec![venue_trade(1, filled)],
            orders: vec![order],
            algo_orders: vec![algo_order],
            ..Default::default()
        })
        .await;

        track_order(&ctx, client_order_id, order_type);
        ctx.dispatch_ctx.triggered_algo_ids.insert(client_order_id);

        let first = recover_and_drain(&ctx, &mut events, 0).await;
        *ctx.recovery_listen_key.write() = None;
        let second = recover_and_drain(&ctx, &mut events, 0).await;
        server.abort();

        let first = if order_type == OrderType::StopMarket {
            assert!(
                matches!(&first[0], ExecutionEvent::Order(OrderEventAny::Updated(update))
                if update.venue_order_id == Some(VenueOrderId::from("7")))
            );
            &first[1..]
        } else {
            &first[..]
        };

        let [
            ExecutionEvent::Report(
                ExecutionReport::Order(report) | ExecutionReport::OrderWithFills(report, _),
            ),
        ] = first
        else {
            panic!("Expected one order status report, was {first:?}");
        };

        assert_eq!(report.client_order_id, Some(client_order_id));
        assert_eq!(report.venue_order_id, VenueOrderId::from("7"));
        assert_eq!(report.order_type, order_type);
        assert_eq!(report.order_status, expected);
        assert_eq!(
            report.filled_qty.as_decimal(),
            Decimal::from_str(filled).unwrap()
        );
        assert!(second.is_empty(), "reported again: {second:?}");
        assert!(ctx.dispatch_ctx.dispatch_state.order_identities.is_empty());
        assert!(
            !ctx.dispatch_ctx
                .triggered_algo_ids
                .contains(&client_order_id)
        );
    }

    #[rstest]
    fn test_resolve_precision_returns_cached_instrument() {
        let instruments: DashMap<Ustr, BinanceFuturesInstrument> = DashMap::new();
        let symbol = Ustr::from("BTCUSDT");
        instruments.insert(symbol, usdm_instrument("BTCUSDT", 3));

        let (id, price_precision, size_precision) =
            resolve_precision(&instruments, &symbol, BinanceProductType::UsdM).unwrap();

        assert_eq!(id, InstrumentId::from_str("BTCUSDT-PERP.BINANCE").unwrap());
        assert_eq!(price_precision, 2);
        assert_eq!(size_precision, 3);
    }

    #[rstest]
    fn test_resolve_precision_rejects_missing_usdm_instrument() {
        let instruments: DashMap<Ustr, BinanceFuturesInstrument> = DashMap::new();
        let symbol = Ustr::from("BTCUSDT");

        let error = resolve_precision(&instruments, &symbol, BinanceProductType::UsdM).unwrap_err();

        assert_eq!(
            error.to_string(),
            "missing instrument metadata for BTCUSDT-PERP.BINANCE"
        );
    }

    #[rstest]
    fn test_resolve_precision_rejects_missing_coinm_instrument() {
        let instruments: DashMap<Ustr, BinanceFuturesInstrument> = DashMap::new();
        let symbol = Ustr::from("BTCUSD_PERP");

        let error =
            resolve_precision(&instruments, &symbol, BinanceProductType::CoinM).unwrap_err();

        assert_eq!(
            error.to_string(),
            "missing instrument metadata for BTCUSD_PERP.BINANCE"
        );
    }

    #[rstest]
    fn test_resolve_precision_rejects_product_mismatch() {
        let instruments: DashMap<Ustr, BinanceFuturesInstrument> = DashMap::new();
        let symbol = Ustr::from("BTCUSDT");
        instruments.insert(symbol, coinm_instrument("BTCUSDT", 0));

        let error = resolve_precision(&instruments, &symbol, BinanceProductType::UsdM).unwrap_err();

        assert_eq!(
            error.to_string(),
            "instrument metadata ID BTCUSDT.BINANCE does not match BTCUSDT-PERP.BINANCE"
        );
    }

    #[rstest]
    fn test_resolve_precision_uses_cached_coinm_precision() {
        let instruments: DashMap<Ustr, BinanceFuturesInstrument> = DashMap::new();
        let symbol = Ustr::from("BTCUSD_PERP");
        instruments.insert(symbol, coinm_instrument("BTCUSD_PERP", 0));

        let (id, price_precision, size_precision) =
            resolve_precision(&instruments, &symbol, BinanceProductType::CoinM).unwrap();

        assert_eq!(id, InstrumentId::from_str("BTCUSD_PERP.BINANCE").unwrap());
        assert_eq!(price_precision, 1);
        assert_eq!(size_precision, 0);
    }
}
