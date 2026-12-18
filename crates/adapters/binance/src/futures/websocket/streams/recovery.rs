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

//! Listen key recovery for the Binance Futures user data stream.
//!
//! Handles listen key rotation, WebSocket reconnection, and open-order
//! reconciliation after a `listenKeyExpired` event or keepalive failure. A
//! single long-lived driver task consumes trigger signals from a channel and
//! serializes concurrent triggers through an internal lock.

use std::{sync::Arc, time::Duration};

use ahash::AHashSet;
use anyhow::Context;
use dashmap::DashMap;
#[cfg(test)]
use nautilus_core::string::secret::REDACTED;
use nautilus_core::string::secret::SecretString;
use nautilus_live::{
    SocketControlFactory,
    task::{TaskJoinOutcome, TaskSlot, finish_task},
};
use nautilus_model::{
    identifiers::{ClientOrderId, InstrumentId, PositionId},
    instruments::Instrument,
    reports::OrderStatusReport,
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

    // Create the new listenKey and emit the REST snapshot first, using only
    // the HTTP client. The old stream is still live during this window, so
    // its events continue to flow through the old dispatcher. If the
    // snapshot fails we bail out before touching ws_client / ws_task, so
    // recover_with_retry can retry cleanly without orphaning a connected
    // socket that has no dispatcher attached.
    let response = ctx
        .http_client
        .create_listen_key()
        .await
        .context("failed to create listen key during recovery")?;
    let new_listen_key = response.into_listen_key();
    *ctx.recovery_listen_key.write() = Some(new_listen_key.clone());

    emit_open_order_reports(ctx).await?;

    let new_ws =
        build_and_connect_user_stream(&ctx.ws_build_params, new_listen_key.expose_secret()).await?;
    let new_stream = new_ws.stream();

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

/// Emits `OrderStatusReport`s for every open order and open algo order on the
/// venue so the engine can repair any order state missed during the rotation
/// window. Uses the Arc-backed HTTP instruments cache for precision lookups,
/// which does not require `&self` access.
///
/// Tracked orders missing from the open lists (filled or canceled during the
/// gap) are queried one by one, since the open lists cannot show them. A
/// failed single-order query is logged rather than returned, so it does not
/// rerun the whole recovery.
///
/// # Errors
///
/// Returns an error if both REST queries fail or a returned open order cannot
/// be resolved, so `recover_with_retry` schedules another attempt instead of
/// silently leaving the gap unrepaired.
async fn emit_open_order_reports(ctx: &RecoveryCtx) -> anyhow::Result<()> {
    // Snapshot before querying so an order submitted meanwhile is not taken as gone
    let tracked: Vec<(ClientOrderId, InstrumentId, bool)> = ctx
        .dispatch_ctx
        .dispatch_state
        .order_identities
        .iter()
        .map(|entry| {
            (
                *entry.key(),
                entry.instrument_id,
                is_algo_order_type(entry.order_type),
            )
        })
        .collect();

    let params = BinanceOpenOrdersParamsBuilder::default()
        .build()
        .map_err(|e| anyhow::anyhow!("{e}"))
        .context("failed to build open orders params for recovery reconcile")?;

    let open_orders_result = ctx.http_client.query_open_orders(&params).await;
    let algo_orders_result = ctx.http_client.query_open_algo_orders(None).await;

    let ts_init = ctx.dispatch_ctx.clock.get_time_ns();
    let instruments = ctx.http_client.instruments_cache();
    let product_type = ctx.dispatch_ctx.product_type;
    let precision_for_symbol = |symbol: &ustr::Ustr| {
        let id = format_instrument_id(symbol, product_type);
        ctx.http_client.instrument_reconciliation(&id).map_or_else(
            || resolve_precision(&instruments, symbol, product_type),
            |instrument| {
                Ok((
                    id,
                    instrument.price_precision(),
                    instrument.size_precision(),
                ))
            },
        )
    };

    let mut emitted = 0_usize;
    let mut listed = AHashSet::new();

    let open_ok = match open_orders_result {
        Ok(orders) => {
            for order in orders {
                let symbol_ustr = order.symbol;

                let (instrument_id, price_precision, size_precision) =
                    precision_for_symbol(&symbol_ustr).with_context(|| {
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
                        listed.extend(report.client_order_id);
                        emit_order_report(ctx, report, venue_position_id);
                        emitted += 1;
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
                    precision_for_symbol(&symbol_ustr).with_context(|| {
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
                        listed.extend(report.client_order_id);
                        emit_order_report(ctx, report, venue_position_id);
                        emitted += 1;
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

    for (client_order_id, instrument_id, is_algo) in tracked {
        if listed.contains(&client_order_id) {
            continue;
        }

        let symbol = ustr::Ustr::from(&format_binance_symbol(&instrument_id));
        let precisions = precision_for_symbol(&symbol);
        let result = match precisions {
            Ok((_, price_precision, size_precision)) => {
                query_order_report(
                    ctx,
                    client_order_id,
                    instrument_id,
                    is_algo,
                    (price_precision, size_precision),
                    ts_init,
                )
                .await
            }
            Err(e) => Err(e),
        };

        match result {
            Ok(Some(report)) => {
                emit_order_report(ctx, report, None);
                emitted += 1;
            }
            Ok(None) => {
                log::debug!("Order {client_order_id} not found during recovery reconcile");
            }
            Err(e) => {
                log::error!(
                    "Failed to query order {client_order_id} during recovery reconcile, state may be stale: {e:#}"
                );
            }
        }
    }

    log::info!("Recovery reconcile emitted {emitted} OrderStatusReport(s)");
    Ok(())
}

/// Queries one tracked order by client order ID. Returns `None` when the venue
/// does not know it, e.g. a submit still in flight.
async fn query_order_report(
    ctx: &RecoveryCtx,
    client_order_id: ClientOrderId,
    instrument_id: InstrumentId,
    is_algo: bool,
    (price_precision, size_precision): (u8, u8),
    ts_init: nautilus_core::UnixNanos,
) -> anyhow::Result<Option<OrderStatusReport>> {
    let dispatch = &ctx.dispatch_ctx;

    if is_algo {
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
        .symbol(format_binance_symbol(&instrument_id))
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

fn emit_order_report(
    ctx: &RecoveryCtx,
    report: OrderStatusReport,
    venue_position_id: Option<PositionId>,
) {
    if let Some(client_order_id) = report.client_order_id
        && ctx
            .dispatch_ctx
            .dispatch_state
            .order_identities
            .contains_key(&client_order_id)
    {
        ctx.dispatch_ctx
            .dispatch_state
            .insert_accepted(client_order_id);
    }

    ctx.dispatch_ctx
        .emitter
        .send_order_status_report(with_venue_position_id(report, venue_position_id));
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
        str::FromStr,
        sync::atomic::{AtomicUsize, Ordering},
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
        cache::fifo::FifoCache,
        messages::{ExecutionEvent, ExecutionReport},
    };
    use nautilus_core::{AtomicSet, time::get_atomic_clock_realtime};
    use nautilus_live::ExecutionEventEmitter;
    use nautilus_model::{
        enums::{AccountType, OrderSide, OrderStatus, OrderType},
        identifiers::{AccountId, ClientOrderId, InstrumentId, PositionId, StrategyId, TraderId},
        instruments::stubs::crypto_perpetual_ethusdt,
        types::{Currency, Price, Quantity},
    };
    use rstest::rstest;
    use rust_decimal::Decimal;
    use serde_json::json;
    use tokio::task::JoinHandle;
    use ustr::Ustr;

    use super::*;
    use crate::{
        common::{
            consts::{BINANCE_CLIENT_ID, BINANCE_VENUE},
            dispatch::{OrderIdentity, WsDispatchState},
            enums::{BinanceContractStatus, BinanceTradingStatus},
        },
        futures::http::{
            client::BinanceFuturesInstrument,
            error::BinanceFuturesHttpError,
            models::{BinanceFuturesCoinSymbol, BinanceFuturesUsdSymbol},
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

        let error = emit_open_order_reports(&context).await.unwrap_err();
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

        emit_open_order_reports(&context).await.unwrap();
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

        let error = emit_open_order_reports(&context).await.unwrap_err();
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

        emit_open_order_reports(&context).await.unwrap();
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
