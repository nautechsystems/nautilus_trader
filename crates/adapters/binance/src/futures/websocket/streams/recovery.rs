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
use futures_util::future::join_all;
#[cfg(test)]
use nautilus_core::string::secret::REDACTED;
use nautilus_core::{UnixNanos, string::secret::SecretString};
use nautilus_live::{
    SocketControlFactory,
    task::{TaskJoinOutcome, TaskSlot, finish_task},
};
use nautilus_model::{
    enums::{OrderStatus, OrderType},
    identifiers::{ClientOrderId, InstrumentId, VenueOrderId},
    instruments::Instrument,
    reports::OrderStatusReport,
    types::Quantity,
};
use nautilus_network::websocket::TransportBackend;
use parking_lot::{Mutex, RwLock};
use tokio_util::sync::CancellationToken;

use super::{
    client::BinanceFuturesWebSocketClient,
    dispatch::{
        DispatchCtx, make_venue_position_id, run_user_stream_dispatch, with_venue_position_id,
    },
    messages::BinanceFuturesWsStreamsMessage,
};
use crate::{
    common::{
        consts::{
            BINANCE_NAUTILUS_FUTURES_BROKER_ID, BINANCE_NO_SUCH_ORDER_CODE,
            BINANCE_WS_HEARTBEAT_SECS,
        },
        dispatch::{OrderUpdate, has_bookable_fill},
        encoder::encode_broker_id,
        enums::{BinanceEnvironment, BinanceProductType},
        symbol::{format_binance_symbol, format_instrument_id},
        urls::get_futures_user_stream_url,
    },
    futures::{
        conversions::with_reduce_only_limit,
        execution::create_algo_order_status_report,
        http::{
            client::{BinanceFuturesHttpClient, is_algo_order_type},
            error::BinanceFuturesHttpError,
            query::{BinanceOpenOrdersParamsBuilder, BinanceOrderQueryParamsBuilder},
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
    pub http_client: BinanceFuturesHttpClient,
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

    close_recovery_listen_key(ctx).await?;

    // Connect the replacement stream before querying, so a fill lands in the
    // snapshot, in the buffered stream, or in both, but never in neither. The
    // old stream keeps dispatching during this window. If the snapshot fails
    // we bail out before touching ws_client / ws_task and drop the new socket,
    // so recover_with_retry can retry cleanly.
    let response = ctx
        .http_client
        .create_listen_key()
        .await
        .context("failed to create listen key during recovery")?;
    let new_listen_key = response.into_listen_key();
    *ctx.recovery_listen_key.write() = Some(new_listen_key.clone());

    let new_ws =
        build_and_connect_user_stream(&ctx.ws_build_params, new_listen_key.expose_secret()).await?;
    let new_stream = new_ws.stream();

    let snapshot = request_open_order_snapshot(ctx).await?;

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

    // The old stream may have filled an open order since the snapshot
    let snapshot = refresh_open_order_snapshot(ctx, snapshot).await;

    // Emit before dispatching the replacement stream, so its events follow the reports
    let missing = request_missing_order_reports(ctx, &snapshot).await;
    emit_recovered_reports(ctx, snapshot, missing);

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

async fn close_recovery_listen_key(ctx: &RecoveryCtx) -> anyhow::Result<()> {
    let key = ctx.recovery_listen_key.read().clone();
    let Some(key) = key else {
        return Ok(());
    };

    ctx.http_client
        .close_listen_key(key.expose_secret())
        .await
        .context("failed to close uncommitted recovery listen key")?;
    let mut pending = ctx.recovery_listen_key.write();
    if pending.as_ref().map(SecretString::expose_secret) == Some(key.expose_secret()) {
        *pending = None;
    }
    Ok(())
}

/// Tracked order state just before the open orders were queried.
struct TrackedOrder {
    instrument_id: InstrumentId,
    order_type: OrderType,
    quantity: Quantity,
    update: Option<OrderUpdate>,
    /// Report from the first open orders, used if the order's own query returns none.
    first_report: Option<OrderStatusReport>,
}

/// Open orders at the venue, with the orders tracked just before they were queried.
struct OpenOrderSnapshot {
    tracked: AHashMap<ClientOrderId, TrackedOrder>,
    reports: Vec<OrderStatusReport>,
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
async fn request_open_order_snapshot(ctx: &RecoveryCtx) -> anyhow::Result<OpenOrderSnapshot> {
    // Snapshot before querying so an order submitted meanwhile is not taken as gone
    let state = &ctx.dispatch_ctx.dispatch_state;
    let tracked = state
        .order_identities
        .iter()
        .map(|entry| {
            let order = TrackedOrder {
                instrument_id: entry.instrument_id,
                order_type: entry.order_type,
                quantity: entry.quantity,
                update: state.current_order_update(entry.key()),
                first_report: None,
            };
            (*entry.key(), order)
        })
        .collect();

    let params = BinanceOpenOrdersParamsBuilder::default()
        .build()
        .map_err(|e| anyhow::anyhow!("{e}"))
        .context("failed to build open orders params for recovery reconcile")?;

    let open_orders_result = ctx.http_client.query_open_orders(&params).await;
    let algo_orders_result = ctx.http_client.query_open_algo_orders(None).await;

    let ts_init = ctx.dispatch_ctx.clock.get_time_ns();
    let product_type = ctx.dispatch_ctx.product_type;
    let mut reports = Vec::new();

    let open_ok = match open_orders_result {
        Ok(orders) => {
            for order in orders {
                let symbol_ustr = order.symbol;

                let (instrument_id, price_precision, size_precision) =
                    precision_for_symbol(ctx, &symbol_ustr).with_context(|| {
                        format!(
                            "failed to resolve open order {} during recovery reconcile",
                            order.symbol
                        )
                    })?;

                let venue_position_id = make_venue_position_id(
                    ctx.dispatch_ctx.use_position_ids,
                    instrument_id,
                    order.position_side,
                )?;

                match order.to_order_status_report(
                    ctx.dispatch_ctx.account_id,
                    instrument_id,
                    price_precision,
                    size_precision,
                    ctx.dispatch_ctx.treat_expired_as_canceled,
                    ts_init,
                ) {
                    Ok(report) => {
                        let report = with_reduce_only_limit(
                            report,
                            product_type,
                            order.reduce_only == Some(true),
                            order.position_side,
                        );
                        reports.push(with_venue_position_id(report, venue_position_id));
                    }
                    Err(e) => {
                        log::warn!(
                            "Failed to build OrderStatusReport for {} during recovery reconcile: {e}",
                            order.symbol,
                        );
                    }
                }
            }
            true
        }
        Err(e) => {
            log::warn!("Failed to query open orders for recovery reconcile: {e}");
            false
        }
    };

    let algo_ok = match algo_orders_result {
        Ok(algo_orders) => {
            for algo_order in algo_orders {
                let symbol_ustr = algo_order.symbol;

                let (instrument_id, price_precision, size_precision) =
                    precision_for_symbol(ctx, &symbol_ustr).with_context(|| {
                        format!(
                            "failed to resolve open algo order {} during recovery reconcile",
                            algo_order.symbol
                        )
                    })?;

                let venue_position_id = make_venue_position_id(
                    ctx.dispatch_ctx.use_position_ids,
                    instrument_id,
                    algo_order.position_side,
                )?;

                match algo_order.to_order_status_report(
                    ctx.dispatch_ctx.account_id,
                    instrument_id,
                    price_precision,
                    size_precision,
                    ts_init,
                ) {
                    Ok(report) => {
                        reports.push(with_venue_position_id(report, venue_position_id));
                    }
                    Err(e) => {
                        log::warn!(
                            "Failed to build OrderStatusReport for algo {} during recovery reconcile: {e}",
                            algo_order.symbol,
                        );
                    }
                }
            }
            true
        }
        Err(e) => {
            log::warn!("Failed to query open algo orders for recovery reconcile: {e}");
            false
        }
    };

    if !open_ok && !algo_ok {
        anyhow::bail!("recovery reconcile failed: both REST queries returned errors");
    }

    Ok(OpenOrderSnapshot { tracked, reports })
}

/// Requests the open orders again, so the reports include every fill the old
/// stream delivered. Keeps the first answer if the request fails.
async fn refresh_open_order_snapshot(
    ctx: &RecoveryCtx,
    first: OpenOrderSnapshot,
) -> OpenOrderSnapshot {
    let mut reports = match request_open_order_snapshot(ctx).await {
        Ok(snapshot) => snapshot.reports,
        Err(e) => {
            log::warn!("Keeping the first open orders for recovery reconcile: {e:#}");
            return first;
        }
    };

    // Orders submitted since the first capture have all their events on the replacement stream
    let mut tracked = first.tracked;
    let listed: AHashSet<(InstrumentId, VenueOrderId)> = reports
        .iter()
        .map(|report| (report.instrument_id, report.venue_order_id))
        .collect();

    // Tracked orders no longer listed are queried one by one, external orders are not
    for report in first.reports {
        if listed.contains(&(report.instrument_id, report.venue_order_id)) {
            continue;
        }

        match report.client_order_id.and_then(|id| tracked.get_mut(&id)) {
            Some(order) => order.first_report = Some(report),
            None => reports.push(report),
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
) -> Vec<OrderStatusReport> {
    let ts_init = ctx.dispatch_ctx.clock.get_time_ns();
    let identities = &ctx.dispatch_ctx.dispatch_state.order_identities;
    let listed: AHashSet<ClientOrderId> = snapshot
        .reports
        .iter()
        .filter_map(|report| report.client_order_id)
        .collect();

    let queries = snapshot
        .tracked
        .iter()
        .filter(|(id, _)| !listed.contains(*id) || !identities.contains_key(*id))
        .map(|(&client_order_id, order)| async move {
            let mut result = query_order_report(ctx, client_order_id, order, ts_init).await;

            if !identities.contains_key(&client_order_id) {
                for _ in 1..CLOSED_ORDER_QUERY_ATTEMPTS {
                    if is_closed_report(&result) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(CLOSED_ORDER_QUERY_DELAY_MS)).await;
                    result = query_order_report(ctx, client_order_id, order, ts_init).await;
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

fn is_closed_report(result: &anyhow::Result<Option<OrderStatusReport>>) -> bool {
    matches!(result, Ok(Some(report)) if report.order_status.is_closed())
}

/// Queries one tracked order by client order ID. Returns `None` when the venue
/// does not know it, e.g. a submit still in flight.
async fn query_order_report(
    ctx: &RecoveryCtx,
    client_order_id: ClientOrderId,
    order: &TrackedOrder,
    ts_init: UnixNanos,
) -> anyhow::Result<Option<OrderStatusReport>> {
    let dispatch = &ctx.dispatch_ctx;
    let instrument_id = order.instrument_id;
    let symbol = ustr::Ustr::from(&format_binance_symbol(&instrument_id));
    let (_, price_precision, size_precision) = precision_for_symbol(ctx, &symbol)?;

    if is_algo_order_type(order.order_type) {
        let result = ctx
            .http_client
            .query_algo_order_with_history(instrument_id, Some(client_order_id), None)
            .await?;
        return result
            .map(|result| {
                create_algo_order_status_report(
                    &result,
                    dispatch.account_id,
                    instrument_id,
                    price_precision,
                    size_precision,
                    dispatch.treat_expired_as_canceled,
                    dispatch.use_position_ids,
                    ts_init,
                )
            })
            .transpose();
    }

    let params = BinanceOrderQueryParamsBuilder::default()
        .symbol(symbol.as_str())
        .orig_client_order_id(encode_broker_id(
            &client_order_id,
            BINANCE_NAUTILUS_FUTURES_BROKER_ID,
        ))
        .build()
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    let order = match ctx.http_client.query_order(&params).await {
        Ok(order) => order,
        Err(BinanceFuturesHttpError::BinanceError {
            code: BINANCE_NO_SUCH_ORDER_CODE,
            ..
        }) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let venue_position_id = make_venue_position_id(
        dispatch.use_position_ids,
        instrument_id,
        order.position_side,
    )?;
    let report = order.to_order_status_report(
        dispatch.account_id,
        instrument_id,
        price_precision,
        size_precision,
        dispatch.treat_expired_as_canceled,
        ts_init,
    )?;
    let report = with_reduce_only_limit(
        report,
        dispatch.product_type,
        order.reduce_only == Some(true),
        order.position_side,
    );
    Ok(Some(with_venue_position_id(report, venue_position_id)))
}

/// Emits recovered reports in venue time order and stops tracking closed orders.
fn emit_recovered_reports(
    ctx: &RecoveryCtx,
    snapshot: OpenOrderSnapshot,
    missing: Vec<OrderStatusReport>,
) {
    let state = &ctx.dispatch_ctx.dispatch_state;
    let mut reports = snapshot.reports;
    reports.extend(missing);
    reports.sort_by_key(|report| (report.ts_last, report.ts_accepted, report.venue_order_id));
    let mut emitted = 0_usize;

    for mut report in reports {
        if let Some(client_order_id) = report.client_order_id {
            if report.quantity.is_zero() {
                // Binance reports a close-all algo order without a quantity, and the engine
                // rejects every fill of an order updated to zero.
                let identity = state.order_identities.get(&client_order_id);
                let quantity = identity.map(|identity| identity.quantity).or_else(|| {
                    let order = snapshot.tracked.get(&client_order_id);
                    order.map(|order| order.quantity)
                });

                if report.order_status == OrderStatus::Filled {
                    report.quantity = report.filled_qty;
                } else if let Some(quantity) = quantity {
                    report.quantity = quantity.max(report.filled_qty);
                } else if report.filled_qty.is_positive() && !state.has_external_order(&report) {
                    // The engine cannot create an order without a quantity to book this fill.
                    // The next trade has the quantity and the total filled.
                    log::debug!("Skipping recovery report without quantity for {client_order_id}");
                    continue;
                }
            }

            if state.order_identities.contains_key(&client_order_id) {
                state.insert_accepted(client_order_id);
            } else if snapshot.tracked.contains_key(&client_order_id)
                && !report.order_status.is_closed()
            {
                log::debug!("Skipping stale recovery report for closed order {client_order_id}");
                continue;
            }

            // The engine also closes an open order once it books its full quantity, such as a
            // triggered algo order that Binance has not finished yet.
            let is_filled = has_bookable_fill(&report)
                && report.quantity.is_positive()
                && report.filled_qty >= report.quantity;

            if report.order_status.is_closed() || is_filled {
                state.cleanup_terminal_with_venue_order(
                    client_order_id,
                    report.instrument_id,
                    report.venue_order_id,
                );
                state.clear_terminal_status_pending(&client_order_id);
                ctx.dispatch_ctx.triggered_algo_ids.remove(&client_order_id);
            } else {
                if let Some(order) = snapshot.tracked.get(&client_order_id)
                    && let Some(update) = state.current_order_update(&client_order_id)
                    && order.update != Some(update)
                    && update.quantity > report.filled_qty
                {
                    // Keep an amendment confirmed after the snapshot, the report may predate it
                    report.quantity = update.quantity;
                    report.price = report.price.map(|_| update.price);
                    report.trigger_price = update.trigger_price.or(report.trigger_price);
                }

                state.mark_order_update_stale(client_order_id, &report);
            }
        }

        state.record_recovered_fill(&report);
        ctx.dispatch_ctx.emitter.send_order_status_report(report);
        emitted += 1;
    }

    log::info!("Recovery reconcile emitted {emitted} OrderStatusReport(s)");
}

fn precision_for_symbol(
    ctx: &RecoveryCtx,
    symbol: &ustr::Ustr,
) -> anyhow::Result<(InstrumentId, u8, u8)> {
    let product_type = ctx.dispatch_ctx.product_type;
    let id = format_instrument_id(symbol, product_type);
    ctx.http_client.instrument_reconciliation(&id).map_or_else(
        || resolve_precision(&ctx.http_client.instruments_cache(), symbol, product_type),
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
        messages::{ExecutionEvent, ExecutionReport},
        testing::wait_until_async,
    };
    use nautilus_core::{AtomicSet, UUID4, time::get_atomic_clock_realtime};
    use nautilus_execution::engine::ExecutionEngine;
    use nautilus_live::ExecutionEventEmitter;
    use nautilus_model::{
        accounts::MarginAccount,
        enums::{AccountType, OrderSide},
        events::{
            OrderCancelRejected, OrderEventAny, OrderPendingCancel,
            account::stubs::margin_account_state,
        },
        identifiers::{
            AccountId, ClientOrderId, InstrumentId, PositionId, StrategyId, TradeId, TraderId,
            VenueOrderId,
        },
        instruments::stubs::crypto_perpetual_ethusdt,
        orders::{Order, OrderTestBuilder, stubs::TestOrderEventStubs},
        types::{Currency, Price},
    };
    use rstest::rstest;
    use rust_decimal::Decimal;
    use serde_json::{Value, json};
    use tokio::task::JoinHandle;
    use ustr::Ustr;

    use super::*;
    use crate::{
        common::{
            consts::{BINANCE_CLIENT_ID, BINANCE_VENUE},
            dispatch::{CancelTarget, OrderIdentity, WsDispatchState},
            enums::{BinanceContractStatus, BinanceTradingStatus},
        },
        futures::{
            http::{
                client::BinanceFuturesInstrument,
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
        let context = RecoveryCtx {
            http_client,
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
        let (mut ctx, _events) = recovery_context(format!("http://{address}"));
        ctx.ws_build_params.private_base_url = format!("ws://{address}/ws");

        let first = recover_user_data_stream(&ctx, |_, _, _| {}).await;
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
                .http_client
                .cache_reconciliation_instrument(definition.into());
        } else {
            context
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
        emit_recovered_reports(&context, snapshot, missing);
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
            .route("/fapi/v1/order", get(order));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (context, mut event_rx) = recovery_context(format!("http://{address}"));

        let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
        let mut definition = crypto_perpetual_ethusdt();
        definition.id = instrument_id;
        context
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
        emit_recovered_reports(&context, snapshot, missing);
        let event = event_rx.try_recv().unwrap();
        let extra = event_rx.try_recv();
        server_task.abort();

        let ExecutionEvent::Report(ExecutionReport::Order(report)) = event else {
            panic!("Expected recovery order status report, was {event:?}");
        };
        assert_eq!(report.client_order_id, Some(filled_id));
        assert_eq!(report.order_status, OrderStatus::Filled);
        assert_eq!(report.filled_qty, report.quantity);
        assert!(report.reduce_only);
        assert!(extra.is_err(), "unexpected extra event: {extra:?}");
    }

    /// Mock venue whose order state can change when the replacement stream subscribes.
    struct GapVenue {
        open_at_connect: Value,
        open: Value,
        /// Answer once the old stream has drained, null when the request fails. Defaults to `open`.
        open_after_drain: Option<Value>,
        orders: Vec<Value>,
        /// Answers to the first order queries, null for an unknown order.
        stale_orders: Vec<Value>,
        algo_orders: Vec<Value>,
        open_algo: Value,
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
                stale_orders: Vec::new(),
                algo_orders: Vec::new(),
                open_algo: json!([]),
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
                (!fails).then(|| venue.open_algo.clone())
            }
            "/fapi/v1/algoOrder" => find(
                &venue.algo_orders,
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
        ctx.http_client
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
        let account_id = Some(AccountId::from("BINANCE-001"));
        let venue_order_id = Some(VenueOrderId::from("7"));
        let mut events = vec![ExecutionEvent::Order(OrderEventAny::PendingCancel(
            OrderPendingCancel::new(
                trader_id,
                strategy_id,
                instrument_id,
                client_order_id,
                account_id,
                UUID4::new(),
                UnixNanos::default(),
                UnixNanos::default(),
                false,
                venue_order_id,
            ),
        ))];

        if rejected {
            events.push(ExecutionEvent::Order(OrderEventAny::CancelRejected(
                OrderCancelRejected::new(
                    trader_id,
                    strategy_id,
                    instrument_id,
                    client_order_id,
                    "REJECTED".into(),
                    UUID4::new(),
                    UnixNanos::default(),
                    UnixNanos::default(),
                    false,
                    venue_order_id,
                    account_id,
                ),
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
        let instrument = crypto_perpetual_ethusdt();
        let account_id = AccountId::from("BINANCE-001");
        let cache = Rc::new(RefCell::new(Cache::default()));
        let mut engine = ExecutionEngine::new(
            Rc::new(RefCell::new(VirtualClock::new())),
            cache.clone(),
            None,
        );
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

            if order_type == OrderType::Limit {
                builder.price(Price::from("2000.00"));
            } else {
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
                VenueOrderId::from("7"),
            ));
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
                ExecutionEvent::Report(ExecutionReport::Order(report)) => {
                    report.client_order_id.unwrap()
                }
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
    #[tokio::test]
    async fn test_recovery_reports_order_filled_before_replacement_stream_connects() {
        let (_venue, ctx, mut events, server) = start_gap_venue(GapVenue {
            open_at_connect: json!([venue_order("O-1", "NEW", "0", 1_000)]),
            orders: vec![venue_order("O-1", "FILLED", "10", 2_000)],
            ..Default::default()
        })
        .await;
        track_order(&ctx, ClientOrderId::from("O-1"), OrderType::Limit);

        let events = recover_and_drain(&ctx, &mut events, 0).await;
        server.abort();

        let cache = apply_to_engine("O-1", Some(OrderType::Limit), &events);
        assert_eq!(
            cache
                .borrow()
                .order(&ClientOrderId::from("O-1"))
                .unwrap()
                .status(),
            OrderStatus::Filled
        );
    }

    #[rstest]
    #[tokio::test]
    async fn test_recovery_emits_reports_in_venue_time_order() {
        // The open order has the latest update, so emitting the open list first is wrong
        let closed: Vec<Value> = (1..=8)
            .map(|i| venue_order(&format!("O-{i}"), "FILLED", "10", 1_000 + i))
            .collect();
        let open = json!([venue_order("O-9", "PARTIALLY_FILLED", "4", 1_009)]);
        let (_venue, ctx, mut events, server) = start_gap_venue(GapVenue {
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
                ExecutionEvent::Report(ExecutionReport::Order(report)) => Some(report),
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
    #[tokio::test]
    async fn test_recovery_books_gap_fill_when_old_stream_fills_open_order(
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
        let (venue, mut ctx, mut events, server) = start_gap_venue(GapVenue {
            open_at_connect: open.clone(),
            open,
            open_after_drain: Some(json!([venue_order("O-1", "PARTIALLY_FILLED", "5", 3_000)])),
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

        let [ExecutionEvent::Report(ExecutionReport::Order(report))] = events.as_slice() else {
            panic!("Expected one order status report, was {events:?}");
        };
        assert_eq!(report.client_order_id, Some(ClientOrderId::from("O-1")));
        assert_eq!(report.filled_qty, Quantity::from("4.000"));
    }

    #[rstest]
    #[tokio::test]
    async fn test_recovery_queries_open_order_closed_while_old_stream_drains() {
        let (venue, ctx, mut events, server) = start_gap_venue(GapVenue {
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

        let [ExecutionEvent::Report(ExecutionReport::Order(report))] = events.as_slice() else {
            panic!("Expected one order status report, was {events:?}");
        };
        assert_eq!(report.order_status, OrderStatus::Filled);
        assert_eq!(report.filled_qty, Quantity::from("10.000"));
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
        emit_recovered_reports(&ctx, snapshot, Vec::new());
        server.abort();

        let event = events.try_recv().unwrap();
        let ExecutionEvent::Report(ExecutionReport::Order(report)) = event else {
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
    #[case::below_tracked_quantity("6", "2000", true, OrderStatus::Canceled)]
    #[case::tracked_quantity("10", "2000", true, OrderStatus::Filled)]
    #[case::above_tracked_quantity("12", "2000", true, OrderStatus::Filled)]
    #[case::trade_lost_in_gap("10", "2000", false, OrderStatus::Filled)]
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
    #[tokio::test]
    async fn test_recovery_closes_reduced_order_while_cancel_is_pending(
        #[values(false, true)] use_trade_lite: bool,
    ) {
        // The engine ignores the quantity of an open report while the order is pending cancel
        let client_order_id = ClientOrderId::from("O-1");
        let mut order = venue_order("O-1", "PARTIALLY_FILLED", "4", 2_000);
        order["origQty"] = json!("8");
        let mut trade = stream_update("O-1", "TRADE", "FILLED", 2, ("4", "8"));
        trade["o"]["q"] = json!("8");
        let (_venue, mut ctx, mut events, server) = start_gap_venue(GapVenue {
            open_at_connect: json!([order]),
            open: json!([order]),
            stream: vec![trade],
            ..Default::default()
        })
        .await;
        Arc::get_mut(&mut ctx.dispatch_ctx).unwrap().use_trade_lite = use_trade_lite;
        track_order(&ctx, client_order_id, OrderType::Limit);
        register_cancel(&ctx, client_order_id);

        let recovered = recover_and_drain(&ctx, &mut events, 1).await;
        server.abort();
        let mut events = cancel_events(client_order_id, false);
        events.extend(recovered);

        let cache = apply_to_engine("O-1", Some(OrderType::Limit), &events);
        let cache = cache.borrow();
        let order = cache.order(&client_order_id).unwrap();
        assert_eq!(order.quantity(), Quantity::from("8.000"));
        assert_eq!(order.filled_qty(), Quantity::from("8.000"));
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
        let mut stream = vec![trade, expired];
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

        let events = recover_and_drain(&ctx, &mut events, 3).await;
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
        assert_eq!(positions[0].quantity, Quantity::from(filled));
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
        let mut trade = stream_update("O-1", "TRADE", "FILLED", 1, ("4", "4"));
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
            open_at_connect: open.clone(),
            open,
            stream: vec![stream_trade_lite("O-1", 1, "4"), partial, trade],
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

        assert!(!state.is_order_update_stale(&client_order_id));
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
            open_algo: json!([order]),
            stream,
            ..Default::default()
        })
        .await;
        Arc::get_mut(&mut ctx.dispatch_ctx).unwrap().use_trade_lite = use_trade_lite;
        track_order(&ctx, ClientOrderId::from("O-1"), OrderType::StopMarket);

        let events = recover_and_drain(&ctx, &mut events, stream_len).await;
        server.abort();

        assert_eq!(reported_ids(&events), vec![ClientOrderId::from("O-1")]);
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

        // The report closes the order, so the child update must not add an order event
        assert_eq!(reported_ids(&events), vec![ClientOrderId::from("O-1")]);
        let cache = apply_to_engine("O-1", Some(OrderType::StopMarket), &events);
        let cache = cache.borrow();
        let order = cache.order(&ClientOrderId::from("O-1")).unwrap();
        assert_eq!(
            order.filled_qty().as_decimal(),
            Decimal::from_str(filled).unwrap()
        );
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

        let [ExecutionEvent::Report(ExecutionReport::Order(report))] = first.as_slice() else {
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
