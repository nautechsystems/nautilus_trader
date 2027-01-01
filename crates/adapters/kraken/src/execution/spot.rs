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

//! Kraken Spot execution client implementation.

use std::{
    borrow::Cow,
    collections::{BTreeSet, HashSet},
    future::Future,
    sync::Arc,
    time::{Duration, Instant},
};

use ahash::{AHashMap, AHashSet};
use anyhow::Context;
use async_trait::async_trait;
use futures_util::StreamExt;
use jiff::Timestamp;
use nautilus_common::{
    cache::{Cache, InstrumentLookupError},
    clients::ExecutionClient,
    live::runner::get_exec_event_sender,
    messages::{
        ExecutionReport,
        execution::{
            BatchCancelOrders, CancelAllOrders, CancelOrder, GenerateFillReports,
            GenerateOrderStatusReport, GenerateOrderStatusReports, GeneratePositionStatusReports,
            ModifyOrder, QueryAccount, QueryOrder, SubmitOrder, SubmitOrderList,
        },
    },
    msgbus::{InstrumentSubscription, TypedHandler, switchboard::get_instruments_pattern},
};
use nautilus_core::{
    AtomicMap, DurationNanos, Params, UUID4, UnixNanos,
    time::{AtomicTime, get_atomic_clock_realtime},
};
use nautilus_live::{
    ExecutionClientCore, ExecutionEventEmitter, SocketControl, execution::failure::CommandFailure,
    task::TaskGroup,
};
use nautilus_model::{
    accounts::AccountAny,
    enums::{
        AccountType, OmsType, OrderSide, OrderStatus, OrderType, PositionSide, TimeInForce,
        TrailingOffsetType, TriggerType,
    },
    events::{OrderDeniedReason, OrderEventAny},
    identifiers::{
        AccountId, ClientId, ClientOrderId, InstrumentId, StrategyId, TradeId, Venue, VenueOrderId,
    },
    instruments::{Instrument, InstrumentAny},
    orders::{Order, OrderAny},
    reports::{ExecutionMassStatus, FillReport, OrderStatusReport, PositionStatusReport},
    types::{AccountBalance, MarginBalance, Price, Quantity},
};
use rust_decimal::Decimal;
use tokio_util::sync::CancellationToken;
use ustr::Ustr;

use super::{
    absent_unless_unread, cached_order_for_status_command, command_failure_from_cancel_error,
    command_failure_from_modify_error, command_failure_from_spot_batch_error,
    command_failure_from_spot_batch_item, command_failure_from_spot_cancel_error,
    command_failure_from_submit_error, earliest_venue_time, status_command_label,
};
use crate::{
    common::{
        consts::{KRAKEN_SPOT_POST_ONLY_ERROR, KRAKEN_VENUE},
        enums::{KrakenOrderSide, KrakenOrderType, KrakenSpotTrigger, KrakenTimeInForce},
        order_params::{
            build_add_order_params, build_amend_order_params, build_cancel_order_params,
            compute_ws_time_in_force, format_expire_time,
        },
        parse::truncate_cl_ord_id,
    },
    config::KrakenExecutionClientConfig,
    http::{
        KrakenSpotCancelOrderBatchParams, KrakenSpotCancelOrderParamsBuilder, KrakenSpotHttpClient,
        spot::{
            client::{KRAKEN_SPOT_DEFAULT_RATE_LIMIT_PER_SECOND, SpotOrderReports},
            models::SpotBatchOrderResponse,
        },
    },
    websocket::{
        dispatch::{
            self, OrderIdentity, QueriedOrderOwner, StartupReadFill, WsDispatchState,
            spot_orders::{OrderRequestState, PendingOperation, PendingRequest},
        },
        spot_v2::{
            client::KrakenSpotWebSocketClient,
            messages::{
                KrakenSpotWsMessage, KrakenWsBatchAddOrder, KrakenWsBatchAddParams,
                KrakenWsTriggerParams,
            },
        },
    },
};

/// Maximum clock skew between local order creation and an earlier Kraken placement.
const SPOT_ORDER_MATCH_CLOCK_SKEW: DurationNanos = DurationNanos::from_secs(5);

/// Kraken Spot execution client.
///
/// Provides order management and account operations for Kraken Spot markets.
#[allow(dead_code)]
#[derive(Debug)]
pub struct KrakenSpotExecutionClient {
    core: ExecutionClientCore,
    clock: &'static AtomicTime,
    config: KrakenExecutionClientConfig,
    emitter: ExecutionEventEmitter,
    http: KrakenSpotHttpClient,
    ws: KrakenSpotWebSocketClient,
    instrument_subscription: Option<InstrumentSubscription>,
    cancellation_token: CancellationToken,
    session_tasks: TaskGroup,
    pending_tasks: TaskGroup,
    instruments: Arc<AtomicMap<InstrumentId, InstrumentAny>>,
    order_qty_cache: Arc<AtomicMap<String, Decimal>>,
    truncated_id_map: Arc<AtomicMap<String, ClientOrderId>>,
    ws_dispatch_state: Arc<WsDispatchState>,
    order_request_state: Arc<OrderRequestState>,
}

impl KrakenSpotExecutionClient {
    /// Creates a new [`KrakenSpotExecutionClient`].
    ///
    /// # Errors
    ///
    /// Returns an error if configuration validation or client initialization fails.
    pub fn new(
        core: ExecutionClientCore,
        config: KrakenExecutionClientConfig,
    ) -> anyhow::Result<Self> {
        config.validate()?;

        let clock = get_atomic_clock_realtime();

        let emitter = ExecutionEventEmitter::new(
            clock,
            core.trader_id,
            core.account_id,
            config.spot_account_type,
            None,
        );

        let session_tasks = TaskGroup::new();
        let cancellation_token = session_tasks.cancellation_token();
        let pending_tasks = TaskGroup::new();
        let pending_spawner = pending_tasks
            .spawner()
            .context("Kraken Spot execution task admission is closed")?;
        let api_key = config.api_key.expose_secret().to_owned();
        let api_secret = config.api_secret.expose_secret().to_owned();
        let proxy_url = config
            .proxy_url
            .as_ref()
            .map(|value| value.expose_secret().to_owned());

        let http = KrakenSpotHttpClient::with_credentials(
            api_key,
            api_secret,
            config.environment,
            config.base_url.clone(),
            config.timeout_secs,
            Some(config.max_retries),
            None,
            None,
            proxy_url.clone(),
            config
                .max_requests_per_second
                .unwrap_or(KRAKEN_SPOT_DEFAULT_RATE_LIMIT_PER_SECOND),
        )?;

        let data_config = crate::config::KrakenDataClientConfig {
            api_key: Some(config.api_key.clone()),
            api_secret: Some(config.api_secret.clone()),
            product_type: config.product_type,
            environment: config.environment,
            base_url: config.base_url.clone(),
            ws_public_url: None,
            ws_private_url: Some(config.ws_url()),
            ws_l3_url: None,
            validate_l3_checksum: true,
            validate_l2_checksum: true,
            proxy_url: config.proxy_url.clone(),
            timeout_secs: config.timeout_secs,
            heartbeat_interval_secs: config.heartbeat_interval_secs,
            // The authenticated order-routing WS keeps its prior behavior (no
            // idle timeout); issue #4255 concerns the public spot data WS.
            ws_idle_timeout_ms: 0,
            max_requests_per_second: config.max_requests_per_second,
            transport_backend: config.transport_backend,
            ..Default::default()
        };

        let ws =
            KrakenSpotWebSocketClient::new(data_config, cancellation_token.clone(), proxy_url)?
                .with_socket_control(SocketControl::new(
                    core.client_id,
                    Some(*KRAKEN_VENUE),
                    "kraken-spot-user-streams",
                ));

        let ws_dispatch_state = Arc::new(WsDispatchState::new());
        // Connect() swaps in a live cmd_tx; capture the shared handle so the
        // dispatcher reads the current sender, not the dropped placeholder.
        let cmd_tx_handle = ws.handler_command_handle();

        let order_request_state = Arc::new(OrderRequestState::new(
            cmd_tx_handle,
            emitter.clone(),
            Arc::clone(&ws_dispatch_state),
            ws.req_id_counter(),
            Duration::from_secs(config.ws_request_timeout_secs),
            core.trader_id,
            core.account_id,
            ws.auth_token_handle(),
            pending_spawner,
            clock,
        ));

        Ok(Self {
            core,
            clock,
            config,
            emitter,
            http,
            ws,
            instrument_subscription: None,
            cancellation_token,
            session_tasks,
            pending_tasks,
            instruments: Arc::new(AtomicMap::new()),
            order_qty_cache: Arc::new(AtomicMap::new()),
            truncated_id_map: Arc::new(AtomicMap::new()),
            ws_dispatch_state,
            order_request_state,
        })
    }

    fn register_order_identity(&self, order: &OrderAny) {
        self.order_request_state
            .replace_submission(order.client_order_id(), || {
                self.ws_dispatch_state
                    .replace_spot_order(order.client_order_id(), || {
                        self.register_dispatch_identity(order);
                    });
            });
    }

    fn register_dispatch_identity(&self, order: &OrderAny) {
        // Quote-quantity orders submit a quote amount (e.g. 100 USD), but the
        // venue reports fills in base units (e.g. 0.001 BTC). Registering the
        // raw `order.quantity()` would make the cumulative-fill comparison in
        // the fill-side dispatch mismatch base against quote, leaving the
        // order "open" forever. These orders instead flow through the
        // untracked path and the engine reconciles them from status reports.
        if order.is_quote_quantity() {
            self.ws_dispatch_state
                .record_pending_submission(order.client_order_id());
            return;
        }

        self.ws_dispatch_state.register_identity(
            order.client_order_id(),
            OrderIdentity {
                strategy_id: order.strategy_id(),
                instrument_id: order.instrument_id(),
                order_side: order.order_side(),
                order_type: order.order_type(),
                quantity: order.quantity(),
            },
        );

        self.ws_dispatch_state.record_sent_prices(
            order.client_order_id(),
            order.price(),
            order.trigger_price(),
        );
    }

    /// Restores dispatch context for the active orders this client submitted, so their stream
    /// updates after a restart dispatch as tracked orders rather than as reports. A quote-quantity
    /// order gets back only its shortened client order ID and the binding of its venue order ID, or
    /// without one its pending submission, and still reports, as at submission.
    fn restore_active_orders(&self) {
        self.ws_dispatch_state.forget_restored_orders();

        for order in active_orders(&self.core) {
            let client_order_id = order.client_order_id();
            let kraken_cl_ord_id = truncate_cl_ord_id(&client_order_id);
            if kraken_cl_ord_id != client_order_id.as_str() {
                self.truncated_id_map
                    .insert(kraken_cl_ord_id, client_order_id);
            }

            // Untracked as at submission, see `register_order_identity`
            if order.is_quote_quantity() {
                self.ws_dispatch_state.restore_untracked_order(&order);
                continue;
            }

            self.ws_dispatch_state.restore_order(&order);
        }
    }

    fn cached_venue_order_id(&self, id: ClientOrderId) -> Option<VenueOrderId> {
        let cache = self.core.cache();
        cache
            .venue_order_id(&id)
            .copied()
            .or_else(|| cache.order_ref(&id)?.venue_order_id())
    }

    fn name_order_reports(
        &self,
        read: &mut SpotOrderReports,
        instrument_id: Option<&InstrumentId>,
    ) {
        SpotOrderMatcher::new(
            &self.core,
            &self.ws_dispatch_state,
            instrument_id,
            Some(read),
        )
        .resolve(read, &self.ws_dispatch_state);
    }

    fn reconcile_dispatch_closes(&self, reports: &[OrderStatusReport]) {
        let cache = self.core.cache();
        self.ws_dispatch_state.retire_spot_order_owners(
            reports
                .iter()
                .filter(|report| report.order_status.is_closed())
                .filter_map(|report| {
                    let venue_order_id = report.venue_order_id;
                    let cid = *cache.client_order_id(&venue_order_id)?;
                    let order = cache.order_ref(&cid)?;
                    (order.is_closed() && order.venue_order_id() == Some(venue_order_id))
                        .then_some((venue_order_id, cid))
                }),
        );

        drop(cache);

        let quantities = self.order_qty_cache.load();
        let closed: Vec<_> = reports
            .iter()
            .filter(|report| report.order_status.is_closed())
            .map(|report| report.venue_order_id.as_str())
            .filter(|id| quantities.contains_key(*id))
            .collect();

        if !closed.is_empty() {
            self.order_qty_cache.rcu(|quantities| {
                for id in &closed {
                    quantities.remove(*id);
                }
            });
        }
    }

    /// Returns a reference to the clock.
    #[must_use]
    pub fn clock(&self) -> &'static AtomicTime {
        self.clock
    }

    /// Returns a reference to the event emitter.
    #[must_use]
    pub fn emitter(&self) -> &ExecutionEventEmitter {
        &self.emitter
    }

    fn spawn_task<F>(&self, description: &'static str, fut: F)
    where
        F: Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        let future = async move {
            if let Err(e) = fut.await {
                log::warn!("{description} failed: {e:?}");
            }
        };

        if let Err(e) = self.pending_tasks.spawn(future) {
            log::warn!("Skipping Kraken Spot {description} after shutdown began: {e}");
        }
    }

    async fn finish_tasks(&self) -> anyhow::Result<()> {
        let (session_result, pending_result) = tokio::join!(
            self.session_tasks
                .finish_shutdown(Duration::from_secs(1), Duration::from_secs(2)),
            self.pending_tasks
                .finish_shutdown(Duration::from_secs(2), Duration::from_secs(2)),
        );
        session_result.context("failed to finish Kraken Spot execution session tasks")?;
        pending_result.context("failed to finish Kraken Spot execution command tasks")?;
        Ok(())
    }

    async fn prepare_task_groups(&mut self) -> anyhow::Result<()> {
        if !self.session_tasks.is_open() || !self.pending_tasks.is_open() {
            self.session_tasks.begin_shutdown();
            self.pending_tasks.begin_shutdown();
            self.finish_tasks().await?;
            self.session_tasks
                .start_generation()
                .context("failed to start Kraken Spot execution session task generation")?;
            self.pending_tasks
                .start_generation()
                .context("failed to start Kraken Spot execution command task generation")?;
            self.cancellation_token = self.session_tasks.cancellation_token();
            let pending_spawner = self
                .pending_tasks
                .spawner()
                .context("Kraken Spot execution task admission is closed")?;
            self.order_request_state.reset_task_spawner(pending_spawner);
        }

        Ok(())
    }

    async fn teardown_partial_connect(&mut self) -> anyhow::Result<()> {
        self.http.cancel_all_requests();
        self.pending_tasks.begin_shutdown();
        self.order_request_state.clear();
        let ws_result = self.ws.close().await;
        self.session_tasks.begin_shutdown();
        let tasks_result = self.finish_tasks().await;
        self.core.clear_session_established();
        tasks_result?;
        Ok(ws_result?)
    }

    fn submit_single_order(
        &self,
        command: &SubmitOrder,
        order: &OrderAny,
        task_name: &'static str,
        leverage: Option<u16>,
    ) {
        if order.is_closed() {
            log::warn!(
                "Cannot submit closed order: client_order_id={}",
                order.client_order_id()
            );
            return;
        }

        if let Err(reason) = validate_order(order, self.config.spot_account_type) {
            self.emitter
                .emit_order_denied(order, &reason, Some(command.command_id));
            return;
        }

        let client_order_id = order.client_order_id();

        log::debug!("OrderSubmitted: client_order_id={client_order_id}");
        self.register_order_identity(order);
        self.emitter
            .emit_order_submitted(order, Some(command.command_id));

        let kraken_cl_ord_id = truncate_cl_ord_id(&client_order_id);
        if kraken_cl_ord_id != client_order_id.as_str() {
            self.truncated_id_map
                .insert(kraken_cl_ord_id, client_order_id);
        }

        // Quote-quantity orders submit a quote-currency amount but the venue echoes
        // fills in base units. The WS dispatch identity is intentionally not
        // registered for these (see register_order_identity), so a WS round-trip
        // would never emit OrderAccepted to the strategy. Plus order.quantity()
        // for quote-qty is a quote amount that would be wrongly sent as `order_qty`
        // (base units) on the WS path. Force REST.
        let use_ws_trade = resolve_use_ws_trade(command.params.as_ref(), self.config.use_ws_trade);
        if use_ws_trade && self.ws.is_active() && !order.is_quote_quantity() {
            match self.submit_via_ws(command, order, leverage) {
                Ok(()) => return,
                Err(e) => log::warn!("Kraken WS submit_order fallback to REST: {e}"),
            }
        }

        self.submit_via_rest(order, command.command_id, task_name, leverage);
    }

    /// Returns the function that links a submitted order to the venue order ID of its REST reply.
    fn submitted_order_linker(&self) -> impl Fn(VenueOrderId, ClientOrderId) + Send + Sync + use<> {
        let emitter = self.emitter.clone();
        let instruments = self.instruments.clone();
        let order_qty_cache = self.order_qty_cache.clone();
        let truncated_id_map = self.truncated_id_map.clone();
        let dispatch_state = self.ws_dispatch_state.clone();
        let account_id = self.core.account_id;
        let clock = self.clock;

        move |venue_order_id, client_order_id| {
            dispatch::spot::link_submitted_order(
                venue_order_id,
                client_order_id,
                &dispatch_state,
                &emitter,
                &instruments,
                &truncated_id_map,
                &order_qty_cache,
                account_id,
                clock.get_time_ns(),
            );
        }
    }

    fn submit_via_rest(
        &self,
        order: &OrderAny,
        command_id: UUID4,
        task_name: &'static str,
        leverage: Option<u16>,
    ) {
        let account_id = self.core.account_id;
        let client_order_id = order.client_order_id();
        let strategy_id = order.strategy_id();
        let instrument_id = order.instrument_id();
        let order_side = order.order_side();
        let order_type = order.order_type();
        let quantity = order.quantity();
        let time_in_force = order.time_in_force();
        let expire_time = order.expire_time();
        let price = order.price();
        let trigger_price = order.trigger_price();
        let trigger_type = order.trigger_type();
        let trailing_offset = order.trailing_offset();
        let limit_offset = order.limit_offset();
        let is_reduce_only = order.is_reduce_only();
        let is_post_only = order.is_post_only();
        let is_quote_quantity = order.is_quote_quantity();
        let display_qty = order.display_qty();

        let http = self.http.clone();
        let emitter = self.emitter.clone();
        let clock = self.clock;
        let dispatch_state = self.ws_dispatch_state.clone();
        let link_order = self.submitted_order_linker();
        let spot_account_type = self.config.spot_account_type;
        let request_state = self.order_request_state.clone();
        let request_id = request_state.record_rest_submission([client_order_id]);

        self.spawn_task(task_name, async move {
            let result = http
                .submit_order(
                    account_id,
                    instrument_id,
                    client_order_id,
                    order_side,
                    order_type,
                    quantity,
                    time_in_force,
                    expire_time,
                    price,
                    trigger_price,
                    trigger_type,
                    trailing_offset,
                    limit_offset,
                    is_reduce_only,
                    is_post_only,
                    is_quote_quantity,
                    display_qty,
                    leverage,
                    spot_account_type,
                )
                .await;

            request_state.settle_rest_submission(request_id, client_order_id, || match result {
                Ok(venue_order_id) => link_order(venue_order_id, client_order_id),
                Err(e) => match command_failure_from_submit_error(&e) {
                    CommandFailure::Ambiguous(reason) => {
                        log::warn!(
                            "{task_name} outcome is ambiguous for client_order_id={client_order_id}: {reason}"
                        );
                    }
                    CommandFailure::NotSent(reason) | CommandFailure::VenueRejected(reason) => {
                        let ts_event = clock.get_time_ns();
                        let error_msg = format!("{task_name} error: {reason}");
                        let due_post_only = error_msg.contains("POST_ONLY_REJECTED")
                            || error_msg.contains(KRAKEN_SPOT_POST_ONLY_ERROR);
                        dispatch_state.reject_pending_submission(&client_order_id, |_| {
                            emitter.emit_order_rejected_event(
                                strategy_id,
                                instrument_id,
                                client_order_id,
                                &error_msg,
                                ts_event,
                                due_post_only,
                                Some(command_id),
                            );
                        });
                    }
                },
            });

            Ok(())
        });
    }

    fn submit_via_ws(
        &self,
        command: &SubmitOrder,
        order: &OrderAny,
        leverage: Option<u16>,
    ) -> anyhow::Result<()> {
        let token = self
            .ws
            .auth_token_blocking()
            .ok_or_else(|| anyhow::anyhow!("missing WS auth token"))?;

        let params = build_add_order_params(command, order, token, leverage)?;

        let identity = PendingRequest {
            operation: PendingOperation::Submit,
            command_id: Some(command.command_id),
            client_order_ids: vec![command.client_order_id],
            venue_order_ids: vec![None],
            ts_sent_ns: 0,
            new_quantity: None,
            new_price: None,
            new_trigger_price: None,
        };

        self.order_request_state
            .submit(params, identity, self.clock.get_time_ns().as_u64())?;
        Ok(())
    }

    fn cancel_single_order(&self, cmd: &CancelOrder) {
        let use_ws_trade = resolve_use_ws_trade(cmd.params.as_ref(), self.config.use_ws_trade);
        if use_ws_trade && self.ws.is_active() {
            match self.cancel_via_ws(cmd) {
                Ok(()) => return,
                Err(e) => log::warn!("Kraken WS cancel_order fallback to REST: {e}"),
            }
        }

        self.cancel_via_rest(cmd);
    }

    fn cancel_via_rest(&self, cmd: &CancelOrder) {
        let account_id = self.core.account_id;
        let command_id = cmd.command_id;
        let client_order_id = cmd.client_order_id;
        let venue_order_id = cmd.venue_order_id;
        let strategy_id = cmd.strategy_id;
        let instrument_id = cmd.instrument_id;

        log::debug!(
            "Canceling order: venue_order_id={venue_order_id:?}, client_order_id={client_order_id}"
        );

        let http = self.http.clone();
        let emitter = self.emitter.clone();
        let clock = self.clock;

        self.spawn_task("cancel_order", async move {
            if let Err(failure) = cancel_order_for_spot(
                &http,
                account_id,
                instrument_id,
                Some(client_order_id),
                venue_order_id,
            )
            .await
            {
                handle_cancel_failure(
                    &emitter,
                    clock,
                    strategy_id,
                    instrument_id,
                    client_order_id,
                    venue_order_id,
                    failure,
                    command_id,
                );
            }

            Ok(())
        });
    }

    fn cancel_via_ws(&self, cmd: &CancelOrder) -> anyhow::Result<()> {
        let token = self
            .ws
            .auth_token_blocking()
            .ok_or_else(|| anyhow::anyhow!("missing WS auth token"))?;

        let params = build_cancel_order_params(cmd, token);

        let identity = PendingRequest {
            operation: PendingOperation::Cancel,
            command_id: Some(cmd.command_id),
            client_order_ids: vec![cmd.client_order_id],
            venue_order_ids: vec![cmd.venue_order_id],
            ts_sent_ns: 0,
            new_quantity: None,
            new_price: None,
            new_trigger_price: None,
        };

        self.order_request_state
            .cancel(params, identity, self.clock.get_time_ns().as_u64())?;
        Ok(())
    }

    fn spawn_message_handler(&mut self) -> anyhow::Result<()> {
        let stream = self.ws.stream().map_err(|e| anyhow::anyhow!("{e}"))?;
        let emitter = self.emitter.clone();
        let instruments = self.instruments.clone();
        let order_qty_cache = self.order_qty_cache.clone();
        let truncated_id_map = self.truncated_id_map.clone();
        let dispatch_state = self.ws_dispatch_state.clone();
        let order_request_state = self.order_request_state.clone();
        let account_id = self.core.account_id;
        let clock = self.clock;
        let cancellation_token = self.cancellation_token.clone();

        let future = async move {
            tokio::pin!(stream);

            loop {
                tokio::select! {
                    () = cancellation_token.cancelled() => {
                        log::debug!("Spot execution message handler cancelled");
                        break;
                    }
                    msg = stream.next() => {
                        match msg {
                            Some(ws_msg) => {
                                Self::handle_ws_message(
                                    ws_msg,
                                    &emitter,
                                    &dispatch_state,
                                    &order_request_state,
                                    &instruments,
                                    &order_qty_cache,
                                    &truncated_id_map,
                                    account_id,
                                    clock,
                                );
                            }
                            None => {
                                log::debug!("Spot execution WebSocket stream ended");
                                break;
                            }
                        }
                    }
                }
            }
        };

        self.session_tasks
            .spawn(future)
            .context("failed to register Kraken Spot execution stream task")
    }

    fn modify_single_order(&self, cmd: &ModifyOrder) {
        let cmd = match self.prepare_amend(cmd) {
            Ok(cmd) => cmd,
            Err(reason) => {
                log::warn!("{reason}: client_order_id={}", cmd.client_order_id);
                self.emitter.emit_order_modify_denied_event(
                    cmd.strategy_id,
                    cmd.instrument_id,
                    cmd.client_order_id,
                    cmd.venue_order_id,
                    reason,
                    self.clock.get_time_ns(),
                    Some(cmd.command_id),
                );
                return;
            }
        };

        let use_ws_trade = resolve_use_ws_trade(cmd.params.as_ref(), self.config.use_ws_trade);
        if use_ws_trade && self.ws.is_active() {
            match self.amend_via_ws(&cmd) {
                Ok(()) => return,
                Err(e) => log::warn!("Kraken WS amend_order fallback to REST: {e}"),
            }
        }

        self.amend_via_rest(&cmd);
    }

    fn prepare_amend<'a>(
        &self,
        cmd: &'a ModifyOrder,
    ) -> Result<Cow<'a, ModifyOrder>, &'static str> {
        let mut cmd = Cow::Borrowed(cmd);

        let Some(trigger) = cmd.trigger_price else {
            return Ok(cmd);
        };

        let cache = self.core.cache();
        let order = cache.order(&cmd.client_order_id);
        let venue_order_id = cmd
            .venue_order_id
            .or_else(|| order.as_ref().and_then(|order| order.venue_order_id()));
        let venue_type =
            venue_order_id.and_then(|id| self.ws_dispatch_state.venue_order_type(id.as_str()));
        let order = order.filter(|order| order.venue_order_id() == venue_order_id);
        let kind = trail_kind(order.as_deref(), venue_type);
        if kind == TrailKind::Fixed {
            // A shortened client ID can identify an older order while submission is in flight
            let venue_order_id = venue_order_id
                .ok_or("Cannot amend the trigger without a Kraken Spot venue order ID")?;

            if cmd.venue_order_id.is_none() {
                cmd.to_mut().venue_order_id = Some(venue_order_id);
            }

            return Ok(cmd);
        }

        let current_trigger = order.and_then(|order| order.trigger_price());
        if current_trigger == Some(trigger) {
            if cmd.quantity.is_none() && cmd.price.is_none() {
                return Err("Kraken Spot amend has nothing to change: the trigger is unchanged");
            }

            cmd.to_mut().trigger_price = None;
            return Ok(cmd);
        }

        match kind {
            TrailKind::Trailing => {
                Err("A Kraken Spot trailing stop's trigger is an offset, not an absolute price")
            }
            _ => Err("Cannot tell whether this Kraken Spot stop is a trailing stop"),
        }
    }

    fn amend_via_rest(&self, cmd: &ModifyOrder) {
        let command_id = cmd.command_id;
        let client_order_id = cmd.client_order_id;
        let venue_order_id = cmd.venue_order_id;
        let strategy_id = cmd.strategy_id;
        let instrument_id = cmd.instrument_id;
        let quantity = cmd.quantity;
        let price = cmd.price;
        let trigger_price = cmd.trigger_price;

        log::debug!(
            "Modifying order: venue_order_id={venue_order_id:?}, client_order_id={client_order_id}"
        );

        let http = self.http.clone();
        let emitter = self.emitter.clone();
        let clock = self.clock;

        self.spawn_task("modify_order", async move {
            match http
                .modify_order(
                    instrument_id,
                    Some(client_order_id),
                    venue_order_id,
                    quantity,
                    price,
                    trigger_price,
                )
                .await
            {
                Ok(_) => {}
                Err(e) => match command_failure_from_modify_error(&e) {
                    CommandFailure::Ambiguous(reason) => {
                        log::warn!(
                            "modify_order outcome is ambiguous for client_order_id={client_order_id}: {reason}"
                        );
                    }
                    CommandFailure::NotSent(reason) => {
                        let ts_event = clock.get_time_ns();
                        emitter.emit_order_modify_denied_event(
                            strategy_id,
                            instrument_id,
                            client_order_id,
                            venue_order_id,
                            &format!("modify-order error: {reason}"),
                            ts_event,
                            Some(command_id),
                        );
                    }
                    CommandFailure::VenueRejected(reason) => {
                        let ts_event = clock.get_time_ns();
                        emitter.emit_order_modify_rejected_event(
                            strategy_id,
                            instrument_id,
                            client_order_id,
                            venue_order_id,
                            &format!("modify-order error: {reason}"),
                            ts_event,
                            Some(command_id),
                        );
                    }
                },
            }

            Ok(())
        });
    }

    fn amend_via_ws(&self, cmd: &ModifyOrder) -> anyhow::Result<()> {
        let token = self
            .ws
            .auth_token_blocking()
            .ok_or_else(|| anyhow::anyhow!("missing WS auth token"))?;

        let params = build_amend_order_params(cmd, token);

        let identity = PendingRequest {
            operation: PendingOperation::Amend,
            command_id: Some(cmd.command_id),
            client_order_ids: vec![cmd.client_order_id],
            venue_order_ids: vec![cmd.venue_order_id],
            ts_sent_ns: 0,
            new_quantity: cmd.quantity,
            new_price: cmd.price,
            new_trigger_price: cmd.trigger_price,
        };

        self.order_request_state
            .amend(params, identity, self.clock.get_time_ns().as_u64())?;
        Ok(())
    }

    /// Polls the cache until the account is registered or timeout is reached.
    async fn await_account_registered(&self, timeout_secs: f64) -> anyhow::Result<()> {
        let account_id = self.core.account_id;
        if self.core.cache().account(&account_id).is_some() {
            log::info!("Account {account_id} registered");
            return Ok(());
        }

        let start = Instant::now();
        let timeout = Duration::from_secs_f64(timeout_secs);
        let interval = Duration::from_millis(10);
        loop {
            tokio::time::sleep(interval).await;

            if self.core.cache().account(&account_id).is_some() {
                log::info!("Account {account_id} registered");
                return Ok(());
            }

            if start.elapsed() >= timeout {
                anyhow::bail!(
                    "Timeout waiting for account {account_id} to be registered after {timeout_secs}s"
                );
            }
        }
    }

    /// Returns the instruments of this account's cached open LONG positions that the startup
    /// wallet read may report as flat, sorted.
    ///
    /// Only instruments with bulk position coverage qualify. A covered instrument is withheld,
    /// with a warning, when the engine cache lacks it, since the engine would stop startup on its
    /// report, or when a SELL on it may have filled without the startup reports showing the fill.
    fn wallet_flat_candidates(&self, order_reports: &[OrderStatusReport]) -> Vec<InstrumentId> {
        let cache = self.core.cache();
        let account_id = self.core.account_id;
        let instrument_ids: BTreeSet<InstrumentId> = cache
            .positions_open(
                Some(&*KRAKEN_VENUE),
                None,
                None,
                Some(&account_id),
                Some(PositionSide::Long),
            )
            .iter()
            .map(|position| position.instrument_id)
            .collect();

        let mut candidates = Vec::new();

        for instrument_id in instrument_ids {
            if !self.provides_bulk_position_coverage(instrument_id) {
                continue;
            }

            if cache.instrument(&instrument_id).is_none() {
                log::warn!(
                    "Withholding flat position report for {instrument_id}: instrument not in cache"
                );
                continue;
            }

            // A SELL that is not terminal could fill before the Balance read
            if let Some(report) = order_reports.iter().find(|report| {
                report.instrument_id == instrument_id
                    && report.order_side == Some(OrderSide::Sell)
                    && !report.order_status.is_closed()
            }) {
                log::warn!(
                    "Withholding flat position report for {instrument_id}: SELL order {} is not terminal",
                    report.venue_order_id,
                );
                continue;
            }

            // A cached SELL the startup reports cannot place may have filled unseen
            let open_sells = cache.orders_open(
                Some(&*KRAKEN_VENUE),
                Some(&instrument_id),
                None,
                Some(&account_id),
                Some(OrderSide::Sell),
            );
            let inflight_sells = cache.orders_inflight(
                Some(&*KRAKEN_VENUE),
                Some(&instrument_id),
                None,
                Some(&account_id),
                Some(OrderSide::Sell),
            );

            if let Some(order) = open_sells.iter().chain(&inflight_sells).find(|order| {
                order.venue_order_id().is_none_or(|venue_order_id| {
                    !order_reports
                        .iter()
                        .any(|report| report.venue_order_id == venue_order_id)
                })
            }) {
                log::warn!(
                    "Withholding flat position report for {instrument_id}: cached SELL order {} has no order report",
                    order.client_order_id(),
                );
                continue;
            }

            candidates.push(instrument_id);
        }

        candidates
    }

    #[expect(clippy::too_many_arguments)]
    fn handle_ws_message(
        msg: KrakenSpotWsMessage,
        emitter: &ExecutionEventEmitter,
        dispatch_state: &Arc<WsDispatchState>,
        order_request_state: &Arc<OrderRequestState>,
        instruments: &Arc<AtomicMap<InstrumentId, InstrumentAny>>,
        order_qty_cache: &Arc<AtomicMap<String, Decimal>>,
        truncated_id_map: &Arc<AtomicMap<String, ClientOrderId>>,
        account_id: AccountId,
        clock: &'static AtomicTime,
    ) {
        match msg {
            KrakenSpotWsMessage::Execution { data, is_snapshot } => {
                let ts_init = clock.get_time_ns();
                let connect_snapshot = is_snapshot && dispatch_state.is_connect_snapshot();

                for exec in &data {
                    // The snapshot asked for at connect restates the orders the client tracks, and
                    // any other open order stays with startup reconciliation
                    if connect_snapshot
                        && !dispatch::spot::observe_connect_snapshot_order(
                            exec,
                            dispatch_state,
                            truncated_id_map,
                            instruments,
                            account_id,
                            ts_init,
                        )
                    {
                        log::debug!(
                            "Skipping untracked Kraken Spot order {} in the open-orders snapshot \
                             asked for at connect",
                            exec.order_id,
                        );
                        continue;
                    }

                    dispatch::spot::execution(
                        exec,
                        dispatch_state,
                        emitter,
                        instruments,
                        truncated_id_map,
                        order_qty_cache,
                        account_id,
                        ts_init,
                    );
                }
            }
            KrakenSpotWsMessage::OrderResponse(response) => {
                let ts_event = clock.get_time_ns().as_u64();
                order_request_state.handle_response(&response, ts_event, &|venue_id, client_id| {
                    dispatch::spot::link_submitted_order(
                        venue_id,
                        client_id,
                        dispatch_state,
                        emitter,
                        instruments,
                        truncated_id_map,
                        order_qty_cache,
                        account_id,
                        ts_event.into(),
                    );
                });
            }
            KrakenSpotWsMessage::Reconnected => {
                dispatch_state.set_connect_snapshot(false);
                log::info!("Spot execution WebSocket reconnected");
            }
            KrakenSpotWsMessage::Ticker(_)
            | KrakenSpotWsMessage::DerivativesTicker(_)
            | KrakenSpotWsMessage::Trade(_)
            | KrakenSpotWsMessage::Book { .. }
            | KrakenSpotWsMessage::Ohlc(_)
            | KrakenSpotWsMessage::L3Snapshot(_)
            | KrakenSpotWsMessage::L3Update(_)
            | KrakenSpotWsMessage::SubscriptionAck { .. } => {}
        }
    }

    fn batch_add_via_rest(
        &self,
        order_tuples: Vec<BatchOrderTuple>,
        order_meta: Vec<(StrategyId, InstrumentId, ClientOrderId)>,
        command_id: UUID4,
    ) {
        let http = self.http.clone();
        let emitter = self.emitter.clone();
        let clock = self.clock;
        let dispatch_state = self.ws_dispatch_state.clone();
        let link_order = self.submitted_order_linker();
        let spot_account_type = self.config.spot_account_type;
        let request_state = self.order_request_state.clone();
        let request_id = request_state.record_rest_submission(order_meta.iter().map(|meta| meta.2));

        self.spawn_task("submit_order_list", async move {
            let settle = |idx: usize, result: anyhow::Result<SpotBatchOrderResponse>| {
                let (strategy_id, instrument_id, client_order_id) = order_meta[idx];

                let outcome = match result {
                    Ok(item) => command_failure_from_spot_batch_item(item),
                    Err(e) => Err(command_failure_from_spot_batch_error(&e)),
                };

                request_state.settle_rest_submission(request_id, client_order_id, || match outcome {
                    Ok(venue_order_id) => link_order(venue_order_id, client_order_id),
                    Err(CommandFailure::Ambiguous(reason)) => {
                        log::warn!(
                            "submit_order_list outcome is ambiguous for client_order_id={client_order_id}: {reason}"
                        );
                    }
                    Err(
                        CommandFailure::NotSent(reason)
                        | CommandFailure::VenueRejected(reason),
                    ) => {
                        let ts_event = clock.get_time_ns();
                        let due_post_only = reason.contains("POST_ONLY_REJECTED")
                            || reason.contains(KRAKEN_SPOT_POST_ONLY_ERROR);
                        dispatch_state.reject_pending_submission(&client_order_id, |_| {
                            emitter.emit_order_rejected_event(
                                strategy_id,
                                instrument_id,
                                client_order_id,
                                &format!("submit_order_list batch item rejected: {reason}"),
                                ts_event,
                                due_post_only,
                                Some(command_id),
                            );
                        });
                    }
                });
            };

            http.send_order_batches(order_tuples, spot_account_type, settle)
                .await;
            Ok(())
        });
    }

    fn batch_add_via_ws(
        &self,
        orders: &[OrderAny],
        command_id: UUID4,
        leverage: Option<u16>,
    ) -> anyhow::Result<()> {
        let token = self
            .ws
            .auth_token_blocking()
            .ok_or_else(|| anyhow::anyhow!("missing WS auth token"))?;

        let first = orders
            .first()
            .ok_or_else(|| anyhow::anyhow!("batch_add requires at least one order"))?;
        let symbol = first.instrument_id().symbol.inner().to_string();

        let mut batch_orders = Vec::with_capacity(orders.len());
        let mut client_order_ids = Vec::with_capacity(orders.len());

        for order in orders {
            batch_orders.push(build_batch_order(order, leverage)?);
            client_order_ids.push(order.client_order_id());
        }

        let venue_order_ids = vec![None; orders.len()];

        let params = KrakenWsBatchAddParams {
            symbol,
            orders: batch_orders,
            token,
        };

        let identity = PendingRequest {
            operation: PendingOperation::BatchAdd,
            command_id: Some(command_id),
            client_order_ids,
            venue_order_ids,
            ts_sent_ns: 0,
            new_quantity: None,
            new_price: None,
            new_trigger_price: None,
        };

        self.order_request_state
            .batch_add(params, identity, self.clock.get_time_ns().as_u64())?;
        Ok(())
    }
}

type BatchOrderTuple = (
    InstrumentId,
    ClientOrderId,
    OrderSide,
    OrderType,
    Quantity,
    TimeInForce,
    Option<UnixNanos>,
    Option<Price>,
    Option<Price>,
    Option<TriggerType>,
    Option<Decimal>,
    Option<Decimal>,
    bool,
    bool,
    bool,
    Option<Quantity>,
    Option<u16>,
);

fn build_batch_order(
    order: &OrderAny,
    leverage: Option<u16>,
) -> anyhow::Result<KrakenWsBatchAddOrder> {
    let order_type = order.order_type();

    let side = match order.order_side() {
        OrderSide::Buy => KrakenOrderSide::Buy,
        OrderSide::Sell => KrakenOrderSide::Sell,
    };

    if matches!(
        order_type,
        OrderType::TrailingStopMarket | OrderType::TrailingStopLimit
    ) {
        anyhow::bail!(
            "Trailing stop orders are not yet supported on the Kraken WS batch path; use REST",
        );
    }

    if order.display_qty().is_some() {
        anyhow::bail!(
            "Iceberg (display_qty) orders are not supported on the Kraken WS batch path; use REST",
        );
    }

    let kraken_order_type = match order_type {
        OrderType::Market => KrakenOrderType::Market,
        OrderType::Limit => KrakenOrderType::Limit,
        OrderType::StopMarket => KrakenOrderType::StopLoss,
        OrderType::StopLimit => KrakenOrderType::StopLossLimit,
        OrderType::MarketIfTouched => KrakenOrderType::TakeProfit,
        OrderType::LimitIfTouched => KrakenOrderType::TakeProfitLimit,
        ty => anyhow::bail!("Unsupported order type for Kraken WS batch: {ty:?}"),
    };

    let is_limit_order = matches!(
        order_type,
        OrderType::Limit | OrderType::StopLimit | OrderType::LimitIfTouched
    );

    if is_limit_order && order.price().is_none() {
        anyhow::bail!("limit_price is required for batch order type {order_type:?}");
    }

    let ws_tif =
        compute_ws_time_in_force(is_limit_order, order.time_in_force(), order.expire_time())?;

    let expire_time = match (ws_tif, order.expire_time()) {
        (Some(KrakenTimeInForce::GoodTilDate), Some(ts)) => Some(format_expire_time(ts)),
        _ => None,
    };

    let is_conditional = matches!(
        order_type,
        OrderType::StopMarket
            | OrderType::StopLimit
            | OrderType::MarketIfTouched
            | OrderType::LimitIfTouched
    );

    let trigger = if is_conditional {
        let trigger_ref = match order.trigger_type() {
            Some(TriggerType::IndexPrice) => KrakenSpotTrigger::Index,
            Some(TriggerType::LastPrice | TriggerType::Default) | None => KrakenSpotTrigger::Last,
            Some(other) => anyhow::bail!(
                "Unsupported trigger type for Kraken Spot WS batch: {other:?} (only LastPrice and IndexPrice supported)",
            ),
        };

        order.trigger_price().map(|tp| KrakenWsTriggerParams {
            reference: trigger_ref,
            price: tp.as_decimal(),
            price_type: None,
        })
    } else {
        None
    };

    if is_conditional && trigger.is_none() {
        anyhow::bail!(
            "Conditional order type {order_type:?} requires trigger_price for Kraken WS batch",
        );
    }

    Ok(KrakenWsBatchAddOrder {
        order_type: kraken_order_type,
        side,
        order_qty: order.quantity().as_decimal(),
        limit_price: order.price().map(|p| p.as_decimal()),
        cl_ord_id: Some(truncate_cl_ord_id(&order.client_order_id())),
        time_in_force: ws_tif,
        expire_time,
        post_only: order.is_post_only().then_some(true),
        reduce_only: order.is_reduce_only().then_some(true),
        leverage,
        trigger,
    })
}

impl KrakenSpotExecutionClient {
    fn subscribe_instruments(&mut self) {
        if self.instrument_subscription.is_some() {
            return;
        }

        let http = self.http.clone();
        let instruments = Arc::clone(&self.instruments);
        self.instrument_subscription = Some(InstrumentSubscription::new(
            get_instruments_pattern(self.venue()),
            TypedHandler::from(move |instrument: &InstrumentAny| {
                Self::apply_instrument(&http, &instruments, instrument.clone());
            }),
        ));
    }

    fn apply_instrument(
        http: &KrakenSpotHttpClient,
        instruments: &AtomicMap<InstrumentId, InstrumentAny>,
        instrument: InstrumentAny,
    ) {
        let id = instrument.id();
        if id.venue == *KRAKEN_VENUE
            && matches!(
                instrument,
                InstrumentAny::CurrencyPair(_) | InstrumentAny::TokenizedAsset(_)
            )
            && instruments
                .load()
                .get(&id)
                .is_none_or(|previous| previous.ts_init() <= instrument.ts_init())
        {
            http.cache_instrument(instrument.clone());
            instruments.insert(id, instrument);
        }
    }
}

#[async_trait(?Send)]
impl ExecutionClient for KrakenSpotExecutionClient {
    fn is_connected(&self) -> bool {
        self.core.session_established()
    }

    fn client_id(&self) -> ClientId {
        self.core.client_id
    }

    fn account_id(&self) -> AccountId {
        self.core.account_id
    }

    fn venue(&self) -> Venue {
        *KRAKEN_VENUE
    }

    fn on_instrument(&mut self, instrument: InstrumentAny) {
        Self::apply_instrument(&self.http, &self.instruments, instrument);
    }

    fn oms_type(&self) -> OmsType {
        self.core.oms_type
    }

    fn provides_bulk_position_coverage(&self, instrument_id: InstrumentId) -> bool {
        // Deferred to the HTTP client so the answer is derived from the read that produces the
        // reports, rather than restated here where it could drift.
        self.http.covers_bulk_position_reports(
            instrument_id,
            self.config.spot_account_type,
            self.config.use_spot_position_reports,
            Ustr::from(self.config.spot_positions_quote_currency.as_str()),
        )
    }

    fn get_account(&self) -> Option<AccountAny> {
        self.core.cache().account_owned(&self.core.account_id)
    }

    fn generate_account_state(
        &self,
        balances: Vec<AccountBalance>,
        margins: Vec<MarginBalance>,
        reported: bool,
        ts_event: UnixNanos,
        info: Option<Params>,
    ) -> anyhow::Result<()> {
        self.emitter
            .emit_account_state(balances, margins, reported, ts_event, info);
        Ok(())
    }

    fn start(&mut self) -> anyhow::Result<()> {
        self.subscribe_instruments();

        if self.core.is_started() {
            return Ok(());
        }

        self.emitter.set_sender(get_exec_event_sender());
        self.core.set_started();

        log::info!(
            "Started: client_id={}, account_id={}, product_type=Spot, environment={:?}",
            self.core.client_id,
            self.core.account_id,
            self.config.environment
        );
        Ok(())
    }

    fn stop(&mut self) -> anyhow::Result<()> {
        self.instrument_subscription.take();

        if self.core.is_stopped() {
            return Ok(());
        }

        self.http.cancel_all_requests();
        self.session_tasks.begin_shutdown();
        self.pending_tasks.begin_shutdown();
        self.ws.begin_shutdown();
        self.core.set_stopped();
        self.core.clear_session_established();
        log::info!("Stopped: client_id={}", self.core.client_id);
        Ok(())
    }

    async fn connect(&mut self) -> anyhow::Result<()> {
        self.subscribe_instruments();

        if self.core.session_established()
            && self.session_tasks.is_open()
            && self.pending_tasks.is_open()
        {
            return Ok(());
        }

        self.http.reset_cancellation_token();
        self.prepare_task_groups().await?;

        if !self.core.instruments_initialized() {
            let snapshot = self
                .http
                .fetch_instruments(None)
                .await
                .context("Failed to load Kraken spot instruments")?;
            let current = self.instruments.load();
            let accepted: Vec<_> = snapshot
                .instruments
                .iter()
                .filter(|instrument| {
                    current
                        .get(&instrument.id())
                        .is_none_or(|cached| cached.ts_init() <= instrument.ts_init())
                })
                .cloned()
                .collect();

            log::debug!("Loaded {} Spot instruments", accepted.len());
            self.http.cache_instrument_snapshot(&snapshot, &accepted);
            self.core.set_instruments_initialized();
        }

        let session_result = async {
            self.ws
                .connect()
                .await
                .context("Failed to connect spot WebSocket")?;
            self.ws
                .wait_until_active(10.0)
                .await
                .context("Spot WebSocket failed to become active")?;

            self.ws
                .authenticate()
                .await
                .context("Failed to authenticate spot WebSocket")?;

            // Request initial account state and await registration before spawning
            // the message handler. Report events from execution snapshots conflict
            // with ExecEngine borrows during startup, so account registration must
            // complete first.
            let account_state = self
                .http
                .request_account_state(
                    self.core.account_id,
                    self.config.spot_account_type,
                    self.config.margin_balance_asset.as_deref(),
                )
                .await
                .context("Failed to request Kraken account state")?;

            if !account_state.balances.is_empty() {
                log::debug!(
                    "Received account state with {} balance(s)",
                    account_state.balances.len()
                );
            }

            self.emitter.send_account_state(account_state);
            self.await_account_registered(30.0).await?;

            self.restore_active_orders();

            // Kraken's open-orders snapshot restates the terms of each order the client tracks,
            // such as a resize made while the stream was down, ahead of the order's later frames
            let snap_orders = !self.ws_dispatch_state.order_identities.is_empty();
            self.ws_dispatch_state.set_connect_snapshot(snap_orders);
            self.ws_dispatch_state.begin_startup_read();
            self.spawn_message_handler()?;

            self.instruments.rcu(|m| {
                for instrument in self.http.instruments_cache.load().values() {
                    m.insert(instrument.id(), instrument.clone());
                }
            });

            // This subscription restates no order the client does not track, so a shape kept from
            // an earlier session misses what changed since
            self.ws_dispatch_state.forget_spot_order_shapes();
            self.ws
                .subscribe_executions_for_reconciliation(snap_orders)
                .await
                .context("Failed to subscribe to executions")?;

            log::debug!("Spot WebSocket authenticated and subscribed to executions");

            Ok::<(), anyhow::Error>(())
        }
        .await;

        if let Err(e) = session_result {
            if let Err(teardown_error) = self.teardown_partial_connect().await {
                return Err(e.context(format!(
                    "Kraken Spot execution startup teardown failed: {teardown_error}"
                )));
            }

            return Err(e);
        }

        self.core.set_session_established();
        log::info!("Connected: client_id={}", self.core.client_id);
        Ok(())
    }

    async fn disconnect(&mut self) -> anyhow::Result<()> {
        self.teardown_partial_connect().await?;
        log::info!("Disconnected: client_id={}", self.core.client_id);
        Ok(())
    }

    async fn generate_order_status_report(
        &self,
        cmd: &GenerateOrderStatusReport,
    ) -> anyhow::Result<Option<OrderStatusReport>> {
        log::debug!(
            "Generating order status report: venue_order_id={:?}, client_order_id={:?}",
            cmd.venue_order_id,
            cmd.client_order_id
        );

        let account_id = self.core.account_id;
        let venue_order_id = cmd.venue_order_id.or_else(|| {
            cmd.client_order_id
                .and_then(|id| self.cached_venue_order_id(id))
        });
        let cl_ord_id = cmd
            .client_order_id
            .as_ref()
            .filter(|_| venue_order_id.is_none())
            .map(truncate_cl_ord_id);

        // Scoped to the command's instrument, so an unresolvable open order on another pair is out
        // of scope for this lookup rather than failing it.
        let mut read = self
            .http
            .request_order_status_reports_checked(
                account_id,
                cmd.instrument_id,
                None,
                None,
                false,
                cl_ord_id.as_deref(),
            )
            .await?;
        self.ws_dispatch_state
            .record_order_report_types(&read.open_order_types, &read.reports);
        let venue_order_id = venue_order_id.or_else(|| {
            cmd.client_order_id
                .and_then(|id| self.cached_venue_order_id(id))
        });
        let matcher = SpotOrderMatcher::new(
            &self.core,
            &self.ws_dispatch_state,
            cmd.instrument_id.as_ref(),
            Some(&read),
        );
        let matched = matcher.find_report(
            &mut read,
            venue_order_id,
            cmd.client_order_id,
            &self.ws_dispatch_state,
        )?;

        if matched.is_some() {
            self.reconcile_dispatch_closes(matched.as_slice());
            return Ok(matched);
        }

        // Absence answers that the venue has no such order, so it needs a read that rules the
        // order out; otherwise reconciliation defers.
        let cached = cached_order_for_status_command(&self.core.cache(), cmd);
        absent_unless_unread(
            &read.coverage,
            venue_order_id,
            cached.as_ref().map(earliest_venue_time),
            &status_command_label(cmd, venue_order_id),
        )
    }

    async fn generate_order_status_reports(
        &self,
        cmd: &GenerateOrderStatusReports,
    ) -> anyhow::Result<Vec<OrderStatusReport>> {
        log::debug!(
            "Generating order status reports: instrument_id={:?}, open_only={}",
            cmd.instrument_id,
            cmd.open_only
        );

        let account_id = self.core.account_id;
        let start = cmd.start.map(Timestamp::from);
        let end = cmd.end.map(Timestamp::from);
        let mut read = self
            .http
            .request_order_status_reports_checked(
                account_id,
                cmd.instrument_id,
                start,
                end,
                cmd.open_only,
                None,
            )
            .await?;
        self.name_order_reports(&mut read, cmd.instrument_id.as_ref());
        self.ws_dispatch_state
            .record_order_report_types(&read.open_order_types, &read.reports);
        self.reconcile_dispatch_closes(&read.reports);
        Ok(read.reports)
    }

    async fn generate_fill_reports(
        &self,
        cmd: GenerateFillReports,
    ) -> anyhow::Result<Vec<FillReport>> {
        log::debug!(
            "Generating fill reports: instrument_id={:?}",
            cmd.instrument_id
        );

        let account_id = self.core.account_id;
        let start = cmd.start.map(Timestamp::from);
        let end = cmd.end.map(Timestamp::from);
        self.http
            .request_fill_reports(account_id, cmd.instrument_id, start, end)
            .await
    }

    async fn generate_position_status_reports(
        &self,
        cmd: &GeneratePositionStatusReports,
    ) -> anyhow::Result<Vec<PositionStatusReport>> {
        log::debug!(
            "Generating position status reports: instrument_id={:?}",
            cmd.instrument_id
        );

        let account_id = self.core.account_id;
        self.http
            .request_position_status_reports(
                account_id,
                cmd.instrument_id,
                self.config.spot_account_type,
                self.config.use_spot_position_reports,
                Ustr::from(self.config.spot_positions_quote_currency.as_str()),
            )
            .await
    }

    async fn generate_mass_status(
        &self,
        lookback_mins: Option<u64>,
    ) -> anyhow::Result<Option<ExecutionMassStatus>> {
        log::debug!("Generating mass status: lookback_mins={lookback_mins:?}");

        let _startup_read = self.ws_dispatch_state.end_startup_read_on_drop();
        let ts_init = self.clock.get_time_ns();

        // Saturating arithmetic: an unclamped lookback must not overflow, and a cutoff before the
        // epoch must not panic converting into `UnixNanos`.
        let lookback_start = lookback_mins.map(|mins| {
            let nanos = mins.saturating_mul(60).saturating_mul(1_000_000_000);
            ts_init.saturating_sub(DurationNanos::new(nanos))
        });

        let start = lookback_start.map(Timestamp::from);

        let account_id = self.core.account_id;
        // Read closed orders as well as open ones, matching the shared default. An order that
        // reached a terminal state while the node was down is only visible through ClosedOrders.
        // The lookback cutoff and the closed-order page cap bound the read.
        let mut read = self
            .http
            .request_order_status_reports_checked(account_id, None, start, None, false, None)
            .await?;
        self.name_order_reports(&mut read, None);
        let (order_reports, orders_coverage, open_order_types) =
            (read.reports, read.coverage, read.open_order_types);
        let orders_complete = orders_coverage.is_complete();
        let (fill_reports, fills_complete) = self
            .http
            .request_fill_reports_checked(account_id, None, start, None)
            .await?;
        let quote_currency = Ustr::from(self.config.spot_positions_quote_currency.as_str());

        let (position_reports, wallet_cutoffs) = if self.config.spot_account_type
            != AccountType::Margin
            && self.config.use_spot_position_reports
        {
            let flat_candidates = self.wallet_flat_candidates(&order_reports);
            let reports = self
                .http
                .request_wallet_position_reports_with_flats(
                    account_id,
                    quote_currency,
                    &flat_candidates,
                )
                .await?;
            let cutoffs = reports
                .iter()
                .map(|report| (report.instrument_id, report.ts_last))
                .collect();
            (reports, cutoffs)
        } else {
            let reports = self
                .http
                .request_position_status_reports(
                    account_id,
                    None,
                    self.config.spot_account_type,
                    self.config.use_spot_position_reports,
                    quote_currency,
                )
                .await?;
            (reports, AHashMap::new())
        };

        // Apply dispatch alignment only after every HTTP read in mass status has succeeded
        self.ws_dispatch_state.align_restored_orders(&order_reports);
        self.ws_dispatch_state
            .record_order_report_types(&open_order_types, &order_reports);
        dispatch::spot::bind_restored_open_orders(
            &order_reports,
            &fill_reports,
            &self.ws_dispatch_state,
            &self.emitter,
            &self.instruments,
            &self.truncated_id_map,
            &self.order_qty_cache,
            account_id,
            self.clock.get_time_ns(),
        );
        self.reconcile_dispatch_closes(&order_reports);

        // Ends the read once its last read returns, so a restored order's later fill whose trade
        // the wallet read can hold still reaches the engine as a fill report
        let read_fills = self.ws_dispatch_state.take_startup_read(wallet_cutoffs);
        let fill_reports = with_startup_read_fills(&order_reports, fill_reports, read_fills);

        let mut mass_status = ExecutionMassStatus::new(
            self.core.client_id,
            self.core.account_id,
            *KRAKEN_VENUE,
            ts_init,
            None,
        );

        mass_status.add_order_reports(order_reports);
        mass_status.add_fill_reports(fill_reports);
        mass_status.add_position_reports(position_reports);
        // One cutoff covers every historical query above, so record it with the completeness of
        // the sources the engine needs to interpret the bounded set.
        mass_status.set_report_window(lookback_start, orders_complete && fills_complete);

        Ok(Some(mass_status))
    }

    fn query_account(&self, cmd: QueryAccount) -> anyhow::Result<()> {
        log::debug!("Querying account: {cmd}");

        let account_id = self.core.account_id;
        let http = self.http.clone();
        let emitter = self.emitter.clone();

        let spot_account_type = self.config.spot_account_type;
        let margin_balance_asset = self.config.margin_balance_asset.clone();
        self.spawn_task("query_account", async move {
            let account_state = http
                .request_account_state(
                    account_id,
                    spot_account_type,
                    margin_balance_asset.as_deref(),
                )
                .await?;
            emitter.emit_account_state(
                account_state.balances.clone(),
                account_state.margins.clone(),
                account_state.is_reported,
                account_state.ts_event,
                account_state.info,
            );
            Ok(())
        });

        Ok(())
    }

    fn query_order(&self, cmd: QueryOrder) -> anyhow::Result<()> {
        log::debug!("Querying order: {cmd}");

        let account_id = self.core.account_id;
        let instrument_id = cmd.instrument_id;
        let client_order_id = cmd.client_order_id;
        let http = self.http.clone();
        let emitter = self.emitter.clone();
        let instruments = Arc::clone(&self.instruments);
        let truncated_id_map = Arc::clone(&self.truncated_id_map);
        let ws_dispatch_state = Arc::clone(&self.ws_dispatch_state);
        let order_qty_cache = Arc::clone(&self.order_qty_cache);
        let clock = self.clock;
        let venue_order_id = cmd
            .venue_order_id
            .or_else(|| self.cached_venue_order_id(client_order_id));
        let (snapshot_owner, cached_filled_qty, cached_trade_ids) = {
            let cache = self.core.cache();
            let snapshot_owner = venue_order_id
                .and_then(|txid| {
                    cache.client_order_id(&txid).copied().or_else(|| {
                        SpotOrderMatcher::validated_dispatch_owner(
                            &cache,
                            &self.ws_dispatch_state,
                            &txid,
                            instrument_id,
                        )
                    })
                })
                .unwrap_or(client_order_id);
            let (filled_qty, trade_ids) = cache.order_ref(&snapshot_owner).map_or_else(
                || (None, AHashSet::new()),
                |order| {
                    (
                        Some(order.filled_qty()),
                        order.trade_ids().into_iter().copied().collect(),
                    )
                },
            );
            (snapshot_owner, filled_qty, trade_ids)
        };
        let matcher = SpotOrderMatcher::for_query(
            &self.core,
            &self.ws_dispatch_state,
            &instrument_id,
            venue_order_id,
        );

        self.spawn_task("query_order", async move {
            let cl_ord_id = venue_order_id
                .is_none()
                .then(|| truncate_cl_ord_id(&client_order_id));
            let mut read = http
                .request_order_status_reports_checked(
                    account_id,
                    Some(instrument_id),
                    None,
                    None,
                    venue_order_id.is_some(),
                    cl_ord_id.as_deref(),
                )
                .await
                .context("failed to query order")?;

            ws_dispatch_state.record_order_report_types(&read.open_order_types, &read.reports);

            let Some(report) = matcher.find_report(
                &mut read,
                venue_order_id,
                Some(client_order_id),
                &ws_dispatch_state,
            )? else {
                if let Some(venue_order_id) = venue_order_id {
                    log::warn!(
                        "No open order found for {client_order_id} ({venue_order_id}) on {instrument_id}"
                    );
                } else {
                    log::warn!("No order found for {client_order_id} on {instrument_id}");
                }

                return Ok(());
            };

            let is_closed = report.order_status.is_closed();
            let is_filled = report.order_status == OrderStatus::Filled;
            let found_venue_order_id = report.venue_order_id;
            let owner = report.client_order_id;
            let queried_owner = match owner {
                None => QueriedOrderOwner::External,
                Some(cid) if matcher.is_known_owner(&found_venue_order_id, cid) => {
                    QueriedOrderOwner::Known(cid)
                }
                Some(cid) => QueriedOrderOwner::Inferred {
                    client_order_id: cid,
                    pending_generation: matcher.pending_generation(cid),
                },
            };
            let order_trade_ids = read
                .order_trades
                .get(&found_venue_order_id)
                .map_or(&[][..], Vec::as_slice);
            let parsed_order_trade_ids: Vec<TradeId> = order_trade_ids
                .iter()
                .filter_map(|id| TradeId::new_checked(id).ok())
                .collect();
            let (owner_filled_qty, owner_trade_ids) = if owner == Some(snapshot_owner) {
                (cached_filled_qty, cached_trade_ids)
            } else {
                (None, AHashSet::new())
            };
            let needs_fills = report.filled_qty.is_positive()
                && owner_filled_qty.is_none_or(|filled| report.filled_qty > filled);

            let fills = if needs_fills {
                let trade_ids = (!order_trade_ids.is_empty()).then_some(order_trade_ids);
                let has_close_time =
                    is_closed && read.order_has_close_time.contains(&found_venue_order_id);
                let fills = http
                    .request_order_fill_reports(account_id, &report, trade_ids, has_close_time)
                    .await
                    .with_context(|| {
                        format!("failed to query fills for order {found_venue_order_id}")
                    })?;

                let base_filled = owner_filled_qty.map_or(Decimal::ZERO, |qty| qty.as_decimal());
                let new_fills_qty: Decimal = fills
                    .iter()
                    .filter(|fill| !owner_trade_ids.contains(&fill.trade_id))
                    .map(|fill| fill.last_qty.as_decimal())
                    .sum();
                let accounted = base_filled + new_fills_qty;
                anyhow::ensure!(
                    accounted >= report.filled_qty.as_decimal(),
                    "Incomplete Kraken Spot fills for order {found_venue_order_id}: accounted {accounted} of {}",
                    report.filled_qty,
                );
                fills
            } else {
                Vec::new()
            };

            if !is_closed {
                return dispatch::spot::emit_and_link_queried_open_order(
                    report,
                    queried_owner,
                    fills,
                    &owner_trade_ids,
                    &parsed_order_trade_ids,
                    &ws_dispatch_state,
                    &emitter,
                    &instruments,
                    &truncated_id_map,
                    &order_qty_cache,
                    account_id,
                    clock.get_time_ns(),
                );
            }

            let mut emitted_trade_ids: Vec<TradeId> =
                fills.iter().map(|fill| fill.trade_id).collect();
            for &trade_id in owner_trade_ids.iter().chain(parsed_order_trade_ids.iter()) {
                if !emitted_trade_ids.contains(&trade_id) {
                    emitted_trade_ids.push(trade_id);
                }
            }
            let exec_report = if fills.is_empty() {
                ExecutionReport::Order(Box::new(report))
            } else {
                ExecutionReport::OrderWithFills(Box::new(report), fills)
            };

            if ws_dispatch_state.emit_and_retire_queried_closed_order(
                found_venue_order_id.as_str(),
                queried_owner,
                is_filled,
                &emitted_trade_ids,
                || emitter.try_send_execution_report(exec_report),
            )? && order_qty_cache
                .load()
                .contains_key(found_venue_order_id.as_str())
            {
                order_qty_cache.remove(&found_venue_order_id.to_string());
            }

            Ok(())
        });

        Ok(())
    }

    fn submit_order(&self, cmd: SubmitOrder) -> anyhow::Result<()> {
        self.ws_dispatch_state.end_startup_read();
        let order = self.core.cache().try_order_owned(&cmd.client_order_id)?;

        let leverage = match resolve_leverage(cmd.params.as_ref(), self.config.default_leverage) {
            Ok(lev) => lev,
            Err(reason) => {
                self.emitter
                    .emit_order_denied(&order, &reason, Some(cmd.command_id));
                return Ok(());
            }
        };

        self.submit_single_order(&cmd, &order, "submit_order", leverage);
        Ok(())
    }

    fn submit_order_list(&self, cmd: SubmitOrderList) -> anyhow::Result<()> {
        self.ws_dispatch_state.end_startup_read();
        let orders = self.core.get_orders_for_list(&cmd.order_list)?;

        log::debug!(
            "Submitting order list: order_list_id={}, count={}",
            cmd.order_list.id,
            orders.len()
        );

        let leverage = match resolve_leverage(cmd.params.as_ref(), self.config.default_leverage) {
            Ok(lev) => lev,
            Err(reason) => {
                for order in &orders {
                    self.emitter
                        .emit_order_denied(order, &reason, Some(cmd.command_id));
                }

                return Ok(());
            }
        };

        let mut order_tuples = Vec::with_capacity(orders.len());
        let mut order_meta = Vec::with_capacity(orders.len());
        let mut prepared_orders = Vec::with_capacity(orders.len());

        for order in &orders {
            if order.is_closed() {
                log::warn!(
                    "Cannot submit closed order: client_order_id={}",
                    order.client_order_id()
                );
                continue;
            }

            if let Err(reason) = validate_order(order, self.config.spot_account_type) {
                self.emitter
                    .emit_order_denied(order, &reason, Some(cmd.command_id));
                continue;
            }

            let client_order_id = order.client_order_id();
            let kraken_cl_ord_id = truncate_cl_ord_id(&client_order_id);

            self.register_order_identity(order);
            self.emitter
                .emit_order_submitted(order, Some(cmd.command_id));

            if kraken_cl_ord_id != client_order_id.as_str() {
                self.truncated_id_map
                    .insert(kraken_cl_ord_id, client_order_id);
            }

            order_tuples.push((
                order.instrument_id(),
                client_order_id,
                order.order_side(),
                order.order_type(),
                order.quantity(),
                order.time_in_force(),
                order.expire_time(),
                order.price(),
                order.trigger_price(),
                order.trigger_type(),
                order.trailing_offset(),
                order.limit_offset(),
                order.is_reduce_only(),
                order.is_post_only(),
                order.is_quote_quantity(),
                order.display_qty(),
                leverage,
            ));

            order_meta.push((order.strategy_id(), order.instrument_id(), client_order_id));
            prepared_orders.push(order.clone());
        }

        if order_tuples.is_empty() {
            return Ok(());
        }

        let use_ws_trade = resolve_use_ws_trade(cmd.params.as_ref(), self.config.use_ws_trade);
        if use_ws_trade && self.ws.is_active() && (2..=15).contains(&prepared_orders.len()) {
            let any_quote_qty = prepared_orders.iter().any(|o| o.is_quote_quantity());
            let symbols_match = prepared_orders
                .windows(2)
                .all(|w| w[0].instrument_id() == w[1].instrument_id());

            if any_quote_qty {
                log::debug!(
                    "Kraken WS batch_add does not support quote-quantity orders, falling back to REST for order_list_id={}",
                    cmd.order_list.id,
                );
            } else if symbols_match {
                match self.batch_add_via_ws(&prepared_orders, cmd.command_id, leverage) {
                    Ok(()) => return Ok(()),
                    Err(e) => log::warn!("Kraken WS batch_add fallback to REST: {e}"),
                }
            } else {
                log::debug!(
                    "Kraken WS batch_add requires single shared symbol, falling back to REST for order_list_id={}",
                    cmd.order_list.id,
                );
            }
        }

        self.batch_add_via_rest(order_tuples, order_meta, cmd.command_id);

        Ok(())
    }

    fn modify_order(&self, cmd: ModifyOrder) -> anyhow::Result<()> {
        self.ws_dispatch_state.end_startup_read();
        self.modify_single_order(&cmd);
        Ok(())
    }

    fn cancel_order(&self, cmd: CancelOrder) -> anyhow::Result<()> {
        self.ws_dispatch_state.end_startup_read();
        self.cancel_single_order(&cmd);
        Ok(())
    }

    fn cancel_all_orders(&self, cmd: CancelAllOrders) -> anyhow::Result<()> {
        self.ws_dispatch_state.end_startup_read();
        let instrument_id = cmd.instrument_id;

        log::debug!(
            "Canceling all orders: instrument_id={instrument_id}, side={:?}",
            cmd.order_side
        );

        // Kraken's account-wide `CancelAll` ignores the requested instrument, so select the
        // matching open orders and cancel them by explicit venue id instead.
        let cancels: Vec<CancelOrder> = {
            let cache = self.core.cache();
            let ts_init = self.clock.get_time_ns();
            let cancel_all_command_id = cmd.causation_id.unwrap_or(cmd.command_id);
            let correlation_id = cmd.correlation_id.or(Some(cancel_all_command_id));

            // In-flight orders are included because the venue can have accepted an order the
            // cache still records as `Submitted`. The venue-wide cancellation this replaced
            // reached those, so selecting only open orders would silently stop covering them.
            let mut seen = HashSet::new();

            cache
                .orders_open(None, Some(&instrument_id), None, None, None)
                .into_iter()
                .chain(cache.orders_inflight(None, Some(&instrument_id), None, None, None))
                .filter(|order| cmd.order_side.is_none_or(|side| order.order_side() == side))
                .filter(|order| seen.insert(order.client_order_id()))
                .map(|order| {
                    CancelOrder::new(
                        cmd.trader_id,
                        cmd.client_id,
                        // Each cancel keeps the owning strategy of the order it targets.
                        order.strategy_id(),
                        order.instrument_id(),
                        order.client_order_id(),
                        order.venue_order_id(),
                        cancel_all_command_id,
                        ts_init,
                        cmd.params.clone(),
                        correlation_id,
                        cmd.causation_id,
                    )
                })
                .collect()
        };

        if cancels.is_empty() {
            log::debug!("No open orders to cancel for {instrument_id}");
            return Ok(());
        }

        let http = self.http.clone();

        let emitter = self.emitter.clone();
        let clock = self.clock;
        self.spawn_task("cancel_all_orders", async move {
            batch_cancel_orders_for_spot(&http, &cancels, &emitter, clock).await;
            Ok(())
        });

        Ok(())
    }

    fn batch_cancel_orders(&self, cmd: BatchCancelOrders) -> anyhow::Result<()> {
        self.ws_dispatch_state.end_startup_read();
        log::debug!(
            "Batch canceling orders: instrument_id={}, count={}",
            cmd.instrument_id,
            cmd.cancels.len()
        );

        let use_ws_trade = resolve_use_ws_trade(cmd.params.as_ref(), self.config.use_ws_trade);
        if use_ws_trade && self.ws.is_active() {
            for cancel in &cmd.cancels {
                self.cancel_single_order(cancel);
            }

            return Ok(());
        }

        let http = self.http.clone();
        let cancels = cmd.cancels;

        let emitter = self.emitter.clone();
        let clock = self.clock;
        self.spawn_task("batch_cancel_orders", async move {
            batch_cancel_orders_for_spot(&http, &cancels, &emitter, clock).await;
            Ok(())
        });

        Ok(())
    }
}

async fn cancel_order_for_spot(
    http: &KrakenSpotHttpClient,
    _account_id: AccountId,
    instrument_id: InstrumentId,
    client_order_id: Option<ClientOrderId>,
    venue_order_id: Option<VenueOrderId>,
) -> Result<(), CommandFailure> {
    http.get_cached_instrument(&instrument_id.symbol.inner())
        .ok_or_else(|| {
            CommandFailure::not_sent(InstrumentLookupError::not_found(instrument_id).to_string())
        })?;

    let txid = venue_order_id.as_ref().map(ToString::to_string);
    let cl_ord_id = client_order_id.as_ref().map(truncate_cl_ord_id);
    if txid.is_none() && cl_ord_id.is_none() {
        return Err(CommandFailure::not_sent(
            "Either client_order_id or venue_order_id must be provided",
        ));
    }

    let mut builder = KrakenSpotCancelOrderParamsBuilder::default();
    if let Some(ref id) = txid {
        builder.txid(id.clone());
    } else if let Some(ref id) = cl_ord_id {
        builder.cl_ord_id(id.clone());
    }

    let params = builder
        .build()
        .map_err(|e| CommandFailure::not_sent(format!("Failed to build cancel params: {e}")))?;

    http.inner
        .cancel_order(&params)
        .await
        .map_err(command_failure_from_spot_cancel_error)?;

    Ok(())
}

/// How Kraken identifies one order in a batch cancellation.
///
/// Kraken keys transaction IDs and client order IDs in separate request fields, so the two cannot
/// be mixed into one array.
enum SpotBatchCancelId {
    VenueOrderId(String),
    ClientOrderId(String),
}

/// Whether a Spot order trails at Kraken, as far as the node can tell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TrailKind {
    Fixed,
    Trailing,
    Unknown,
}

// Reconciliation rebuilds trailing stops as fixed stops, so the venue type takes priority
fn trail_kind(order: Option<&OrderAny>, venue_type: Option<KrakenOrderType>) -> TrailKind {
    if venue_type.is_some_and(is_trailing_order_type) {
        return TrailKind::Trailing;
    }

    let Some(order) = order else {
        return if venue_type.is_some() {
            TrailKind::Fixed
        } else {
            TrailKind::Unknown
        };
    };

    match order.order_type() {
        OrderType::TrailingStopMarket | OrderType::TrailingStopLimit => TrailKind::Trailing,
        OrderType::StopMarket | OrderType::StopLimit
            if venue_type.is_none() && order.init_event().reconciliation =>
        {
            TrailKind::Unknown
        }
        _ => TrailKind::Fixed,
    }
}

fn is_trailing_order_type(order_type: KrakenOrderType) -> bool {
    matches!(
        order_type,
        KrakenOrderType::TrailingStop | KrakenOrderType::TrailingStopLimit
    )
}

const KRAKEN_SPOT_SUPPORTED_ORDER_TYPES: &[OrderType] = &[
    OrderType::Market,
    OrderType::Limit,
    OrderType::StopMarket,
    OrderType::StopLimit,
    OrderType::MarketIfTouched,
    OrderType::LimitIfTouched,
    OrderType::TrailingStopMarket,
    OrderType::TrailingStopLimit,
];

fn validate_order(order: &OrderAny, account_type: AccountType) -> Result<(), String> {
    let order_type = order.order_type();
    if !KRAKEN_SPOT_SUPPORTED_ORDER_TYPES.contains(&order_type) {
        return Err(OrderDeniedReason::UnsupportedOrderType { order_type }.to_string());
    }

    if order.time_in_force() == TimeInForce::Fok && order_type != OrderType::Limit {
        return Err("FOK time in force only supported for LIMIT orders on Kraken Spot".to_string());
    }

    if matches!(
        order_type,
        OrderType::TrailingStopMarket | OrderType::TrailingStopLimit
    ) && let Some(offset_type) = order.trailing_offset_type()
        && offset_type != TrailingOffsetType::Price
    {
        return Err(format!(
            "Kraken Spot only supports Price trailing offset type: received {offset_type:?}"
        ));
    }

    if order.is_reduce_only() && account_type == AccountType::Cash {
        return Err("reduce_only requires spot_account_type=Margin".to_string());
    }

    Ok(())
}

const SPOT_BATCH_CANCEL_LIMIT: usize = 50;

async fn batch_cancel_orders_for_spot(
    http: &KrakenSpotHttpClient,
    cancels: &[CancelOrder],
    emitter: &ExecutionEventEmitter,
    clock: &AtomicTime,
) {
    let mut ids = Vec::new();

    for cancel in cancels {
        match batch_cancel_item_for_spot(http, cancel) {
            Ok(id) => ids.push((id, cancel)),
            Err(CommandFailure::NotSent(reason)) => {
                emitter.emit_order_cancel_denied_event(
                    cancel.strategy_id,
                    cancel.instrument_id,
                    cancel.client_order_id,
                    cancel.venue_order_id,
                    &reason,
                    clock.get_time_ns(),
                    Some(cancel.command_id),
                );
            }
            Err(CommandFailure::Ambiguous(reason) | CommandFailure::VenueRejected(reason)) => {
                log::warn!(
                    "Batch cancel command ambiguous failure for {}, awaiting reconciliation: {reason}",
                    cancel.client_order_id
                );
            }
        }
    }

    // The venue limit counts both fields together, so chunk before splitting them.
    for chunk in ids.chunks(SPOT_BATCH_CANCEL_LIMIT) {
        let mut orders = Vec::new();
        let mut cl_ord_ids = Vec::new();

        for (id, _) in chunk {
            match id {
                SpotBatchCancelId::VenueOrderId(venue_order_id) => {
                    orders.push(venue_order_id.clone());
                }
                SpotBatchCancelId::ClientOrderId(client_order_id) => {
                    cl_ord_ids.push(client_order_id.clone());
                }
            }
        }

        let params = KrakenSpotCancelOrderBatchParams { orders, cl_ord_ids };
        match http.inner.cancel_order_batch(&params).await {
            Ok(response) => {
                if response.count < chunk.len() as i32 {
                    log::warn!(
                        "Batch cancel accepted {} of {} request(s) without per-order results; awaiting reconciliation",
                        response.count,
                        chunk.len()
                    );
                }
            }
            Err(e) => handle_batch_cancel_failure(
                command_failure_from_cancel_error(e),
                chunk,
                emitter,
                clock,
            ),
        }
    }
}

fn handle_batch_cancel_failure(
    failure: CommandFailure,
    chunk: &[(SpotBatchCancelId, &CancelOrder)],
    emitter: &ExecutionEventEmitter,
    clock: &AtomicTime,
) {
    match failure {
        CommandFailure::NotSent(reason) => {
            for (_, cancel) in chunk {
                emitter.emit_order_cancel_denied_event(
                    cancel.strategy_id,
                    cancel.instrument_id,
                    cancel.client_order_id,
                    cancel.venue_order_id,
                    &reason,
                    clock.get_time_ns(),
                    Some(cancel.command_id),
                );
            }
        }
        CommandFailure::Ambiguous(reason) | CommandFailure::VenueRejected(reason) => {
            log::warn!(
                "Batch cancel failed without per-order results, awaiting reconciliation: {reason}"
            );
        }
    }
}

fn batch_cancel_item_for_spot(
    http: &KrakenSpotHttpClient,
    cancel: &CancelOrder,
) -> Result<SpotBatchCancelId, CommandFailure> {
    http.get_cached_instrument(&cancel.instrument_id.symbol.inner())
        .ok_or_else(|| {
            CommandFailure::not_sent(
                InstrumentLookupError::not_found(cancel.instrument_id).to_string(),
            )
        })?;

    if let Some(venue_order_id) = cancel.venue_order_id {
        Ok(SpotBatchCancelId::VenueOrderId(venue_order_id.to_string()))
    } else {
        Ok(SpotBatchCancelId::ClientOrderId(truncate_cl_ord_id(
            &cancel.client_order_id,
        )))
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Failure emission retains order identity and command correlation"
)]
fn handle_cancel_failure(
    emitter: &ExecutionEventEmitter,
    clock: &'static AtomicTime,
    strategy_id: StrategyId,
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
    venue_order_id: Option<VenueOrderId>,
    failure: CommandFailure,
    causation_id: UUID4,
) {
    match failure {
        CommandFailure::VenueRejected(reason) => {
            emitter.emit_order_cancel_rejected_event(
                strategy_id,
                instrument_id,
                client_order_id,
                venue_order_id,
                &reason,
                clock.get_time_ns(),
                Some(causation_id),
            );
        }
        CommandFailure::NotSent(reason) => {
            emitter.emit_order_cancel_denied_event(
                strategy_id,
                instrument_id,
                client_order_id,
                venue_order_id,
                &reason,
                clock.get_time_ns(),
                Some(causation_id),
            );
        }
        CommandFailure::Ambiguous(reason) => {
            log::warn!(
                "Ambiguous cancel failure for {client_order_id}, awaiting reconciliation: {reason}"
            );
        }
    }
}

/// Adds to the read's `fill_reports` each fill dispatch sent as a fill report during the startup
/// read whose order's row counts it and whose trade no trade read holds, so startup reconciliation
/// applies the venue trade with the row that counts it, rather than inferring the fill from a row
/// that reports the order filled. The fill report dispatch sent then applies as a duplicate.
fn with_startup_read_fills(
    order_reports: &[OrderStatusReport],
    mut fill_reports: Vec<FillReport>,
    read_fills: Vec<StartupReadFill>,
) -> Vec<FillReport> {
    // The mass status keeps the last report of a venue order, a closed row after its open row
    let filled: AHashMap<VenueOrderId, Quantity> = order_reports
        .iter()
        .map(|report| (report.venue_order_id, report.filled_qty))
        .collect();
    let read_trades: AHashSet<TradeId> = fill_reports.iter().map(|fill| fill.trade_id).collect();

    for fill in read_fills {
        if filled
            .get(&fill.report.venue_order_id)
            .is_some_and(|filled| *filled >= fill.cum_qty)
            && !read_trades.contains(&fill.report.trade_id)
        {
            fill_reports.push(fill.report);
        }
    }

    fill_reports
}

/// The order data needed by both the execution thread and a spawned `query_order` task.
#[derive(Default)]
struct SpotOrderMatcher {
    owners: AHashMap<VenueOrderId, ClientOrderId>,
    pending: AHashMap<String, Vec<SpotOrderCandidate>>,
}

struct SpotOrderCandidate {
    id: ClientOrderId,
    instrument_id: InstrumentId,
    side: OrderSide,
    created: UnixNanos,
    pending_generation: Option<u64>,
}

impl SpotOrderCandidate {
    fn earliest_match(&self) -> UnixNanos {
        self.created.saturating_sub(SPOT_ORDER_MATCH_CLOCK_SKEW)
    }

    fn matches(&self, report: &OrderStatusReport) -> bool {
        report.instrument_id == self.instrument_id
            && report.order_side == Some(self.side)
            && report
                .ts_accepted
                .saturating_add(SPOT_ORDER_MATCH_CLOCK_SKEW)
                >= self.created
    }
}

#[derive(Default)]
struct SpotOrderResolveOutcome {
    ambiguous: AHashSet<ClientOrderId>,
    incomplete: AHashSet<ClientOrderId>,
}

impl SpotOrderMatcher {
    fn validated_dispatch_owner(
        cache: &Cache,
        ws_dispatch_state: &WsDispatchState,
        txid: &VenueOrderId,
        instrument_id: InstrumentId,
    ) -> Option<ClientOrderId> {
        let owner = ws_dispatch_state.lookup_venue_order_owner(txid.as_str())?;
        cache
            .order_ref(&owner)
            .is_some_and(|order| {
                !order.is_closed()
                    && order.instrument_id() == instrument_id
                    && cache
                        .venue_order_id(&owner)
                        .copied()
                        .or_else(|| order.venue_order_id())
                        .is_none()
            })
            .then_some(owner)
    }

    fn for_query(
        core: &ExecutionClientCore,
        ws_dispatch_state: &WsDispatchState,
        instrument_id: &InstrumentId,
        venue_order_id: Option<VenueOrderId>,
    ) -> Self {
        if let Some(txid) = venue_order_id {
            let cache = core.cache();

            if let Some(id) = cache.client_order_id(&txid).copied().or_else(|| {
                Self::validated_dispatch_owner(&cache, ws_dispatch_state, &txid, *instrument_id)
            }) {
                let mut matcher = Self::default();
                matcher.owners.insert(txid, id);
                return matcher;
            }
        }

        Self::new(core, ws_dispatch_state, Some(instrument_id), None)
    }

    fn new(
        core: &ExecutionClientCore,
        ws_dispatch_state: &WsDispatchState,
        instrument_id: Option<&InstrumentId>,
        read: Option<&SpotOrderReports>,
    ) -> Self {
        let cache = core.cache();
        let mut matcher = Self::default();

        if let Some(read) = read {
            for report in &read.reports {
                let txid = report.venue_order_id;
                if let Some(&owner) = cache.client_order_id(&txid) {
                    matcher.owners.insert(txid, owner);
                } else if let Some(owner) = Self::validated_dispatch_owner(
                    &cache,
                    ws_dispatch_state,
                    &txid,
                    report.instrument_id,
                ) {
                    matcher.owners.insert(txid, owner);
                }
            }

            if read
                .reports
                .iter()
                .all(|report| matcher.owners.contains_key(&report.venue_order_id))
            {
                return matcher;
            }
        }

        for id in cache.iter_client_order_ids(
            Some(&core.venue),
            instrument_id,
            None,
            Some(&core.account_id),
        ) {
            let Some(order) = cache.order_ref(&id) else {
                continue;
            };

            if let Some(txid) = cache
                .venue_order_id(&id)
                .copied()
                .or_else(|| order.venue_order_id())
            {
                // A spawned query cannot borrow the cache after the HTTP read
                if read.is_none() {
                    matcher.owners.insert(txid, id);
                    for alias in order.venue_order_ids() {
                        matcher.owners.insert(*alias, id);
                    }
                }
                continue;
            }

            // A locally closed order with no txid (such as a submission rejected under
            // ResolveLocally) must not claim a live or filled Kraken row.
            let Some(ts_submitted) = order.ts_submitted() else {
                continue;
            };

            if order.is_closed() {
                continue;
            }

            if let Some(txid) = ws_dispatch_state.venue_order_id_for_client(id) {
                matcher.owners.entry(txid).or_insert(id);
                continue;
            }

            if !ws_dispatch_state.is_pending_submission(&id)
                && (ws_dispatch_state.is_rejected(&id)
                    || ws_dispatch_state.filled_orders.contains(&id)
                    || ws_dispatch_state.has_closed_order_for_client(id))
            {
                continue;
            }

            matcher
                .pending
                .entry(truncate_cl_ord_id(&id))
                .or_default()
                .push(SpotOrderCandidate {
                    id,
                    instrument_id: order.instrument_id(),
                    side: order.order_side(),
                    created: ts_submitted.max(order.ts_init()),
                    pending_generation: ws_dispatch_state.pending_submission_generation(&id),
                });
        }

        matcher
    }

    /// An indexed txid is authoritative. Otherwise the order and the txid must each have
    /// exactly one possible match, and the read must not be able to hide another match.
    fn resolve(
        &self,
        read: &mut SpotOrderReports,
        ws_dispatch_state: &WsDispatchState,
    ) -> SpotOrderResolveOutcome {
        let mut inferred = AHashMap::new();
        let mut outcome = SpotOrderResolveOutcome::default();
        let incomplete_coverage = !read.coverage.is_complete();
        let closed_scope = read.closed_scope;

        for report in &mut read.reports {
            let txid = report.venue_order_id;
            report.client_order_id = self.owners.get(&txid).copied();
            if report.client_order_id.is_some() {
                continue;
            }

            let Some(orders) = read
                .echoes
                .get(&txid)
                .and_then(|echo| self.pending.get(echo.as_str()))
            else {
                continue;
            };

            for order in orders {
                if !order.matches(report)
                    || ws_dispatch_state.is_venue_order_excluded_for_candidate(
                        txid.as_str(),
                        order.id,
                        order.pending_generation,
                    )
                {
                    continue;
                }

                if let Some(previous) = report.client_order_id.replace(order.id) {
                    outcome.ambiguous.insert(previous);
                    outcome.ambiguous.insert(order.id);
                }

                if inferred
                    .insert(order.id, txid)
                    .is_some_and(|other| other != txid)
                {
                    outcome.ambiguous.insert(order.id);
                }

                if incomplete_coverage || closed_scope.could_miss_order_from(order.earliest_match())
                {
                    outcome.incomplete.insert(order.id);
                }
            }
        }

        for report in &mut read.reports {
            if !self.owners.contains_key(&report.venue_order_id)
                && report.client_order_id.is_some_and(|id| {
                    outcome.ambiguous.contains(&id) || outcome.incomplete.contains(&id)
                })
            {
                report.client_order_id = None;
            }
        }

        outcome
    }

    fn is_known_owner(&self, txid: &VenueOrderId, id: ClientOrderId) -> bool {
        self.owners.get(txid) == Some(&id)
    }

    fn pending_generation(&self, id: ClientOrderId) -> Option<u64> {
        self.pending
            .get(&truncate_cl_ord_id(&id))?
            .iter()
            .find(|candidate| candidate.id == id)
            .and_then(|candidate| candidate.pending_generation)
    }

    fn find_report(
        &self,
        read: &mut SpotOrderReports,
        venue_order_id: Option<VenueOrderId>,
        client_order_id: Option<ClientOrderId>,
        ws_dispatch_state: &WsDispatchState,
    ) -> anyhow::Result<Option<OrderStatusReport>> {
        let outcome = self.resolve(read, ws_dispatch_state);

        // A fill between OpenOrders and ClosedOrders can put the same txid in both
        if let Some(txid) = venue_order_id {
            return Ok(read
                .reports
                .drain(..)
                .rfind(|report| report.venue_order_id == txid));
        }

        let Some(id) = client_order_id else {
            return Ok(None);
        };

        if let Some(index) = read
            .reports
            .iter()
            .rposition(|report| self.owners.get(&report.venue_order_id) == Some(&id))
        {
            return Ok(Some(read.reports.swap_remove(index)));
        }

        if outcome.ambiguous.contains(&id) {
            anyhow::bail!("Ambiguous Kraken Spot order for client_order_id={id}");
        }

        if outcome.incomplete.contains(&id) {
            anyhow::bail!("Incomplete Kraken Spot order read for client_order_id={id}");
        }

        let echoed = truncate_cl_ord_id(&id);
        let candidate = self
            .pending
            .get(&echoed)
            .and_then(|orders| orders.iter().find(|order| order.id == id));

        for report in &read.reports {
            let txid = report.venue_order_id;
            if self.owners.contains_key(&txid) {
                continue;
            }

            match read.echoes.get(&txid) {
                // A filtered row with no usable echo cannot establish absence
                None if candidate.is_none_or(|order| {
                    order.matches(report)
                        && !ws_dispatch_state.is_venue_order_excluded_for_candidate(
                            txid.as_str(),
                            order.id,
                            order.pending_generation,
                        )
                }) =>
                {
                    read.coverage.skip(txid.as_str());
                }
                Some(echo) if candidate.is_none() && echo.as_str() == echoed => {
                    anyhow::bail!(
                        "No cached submission to verify Kraken Spot client_order_id={id}"
                    );
                }
                _ => {}
            }
        }

        let matched = read
            .reports
            .drain(..)
            .rfind(|report| report.client_order_id == Some(id));
        if let Some(report) = &matched
            && !read.coverage.is_complete()
            && !self.owners.contains_key(&report.venue_order_id)
        {
            anyhow::bail!("Incomplete Kraken Spot order read for client_order_id={id}");
        }

        Ok(matched)
    }
}

/// Returns the open or in-flight cached orders that this client submitted on its account.
///
/// An order the engine rebuilt from reports has no submission and only a reconciliation
/// acceptance, so it is excluded.
fn active_orders(core: &ExecutionClientCore) -> Vec<OrderAny> {
    let cache = core.cache();
    cache
        .orders_refs(Some(&core.venue), None, None, Some(&core.account_id), None)
        .into_iter()
        .filter(|order| {
            (order.is_open() || order.is_inflight())
                && !order.strategy_id().is_external()
                && cache.client_id(&order.client_order_id()) == Some(&core.client_id)
                && (order.ts_submitted().is_some()
                    || order.events().iter().any(|event| {
                        matches!(event, OrderEventAny::Accepted(accepted) if !accepted.reconciliation)
                    }))
        })
        .map(|order| order.cloned())
        .collect()
}

fn resolve_leverage(params: Option<&Params>, default: Option<u16>) -> Result<Option<u16>, String> {
    let Some(p) = params else {
        return Ok(default);
    };

    let Some(raw) = p.get("leverage") else {
        return Ok(default);
    };

    let n = raw.as_u64().ok_or_else(|| {
        format!("Invalid leverage param: expected unsigned integer, received {raw}")
    })?;

    let lev =
        u16::try_from(n).map_err(|_| format!("leverage {n} exceeds maximum ({})", u16::MAX))?;
    Ok(Some(lev))
}

/// Resolves the per-call `params["use_ws_trade"]` override against the
/// configured default. Non-boolean values warn and fall back to the default.
fn resolve_use_ws_trade(params: Option<&Params>, default: bool) -> bool {
    let Some(p) = params else {
        return default;
    };

    let Some(raw) = p.get("use_ws_trade") else {
        return default;
    };

    match raw.as_bool() {
        Some(b) => b,
        None => {
            log::warn!(
                "Invalid use_ws_trade param: expected boolean, received {raw}; using default {default}",
            );
            default
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::RefCell,
        rc::Rc,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use ahash::AHashMap;
    use axum::{Router, http::StatusCode, routing::post};
    use nautilus_common::{
        cache::{Cache, InstrumentLookupError},
        clients::ExecutionClient,
        clock::VirtualClock,
        factories::ExecutionClientFactory,
        live::sender::EventSender,
        messages::{
            ExecutionEvent, ExecutionReport,
            execution::{
                CancelOrder, GenerateOrderStatusReport, GenerateOrderStatusReports, QueryOrder,
            },
        },
    };
    use nautilus_core::{
        Params, UUID4, UnixNanos, datetime::NANOSECONDS_IN_SECOND, time::get_atomic_clock_realtime,
    };
    use nautilus_live::ExecutionEventEmitter;
    use nautilus_model::{
        enums::{LiquiditySide, OrderSide, OrderStatus, OrderType, TimeInForce},
        events::{OrderCanceled, OrderEventAny, OrderRejected, OrderSubmitted},
        identifiers::{
            AccountId, ClientOrderId, InstrumentId, StrategyId, Symbol, TradeId, TraderId,
            VenueOrderId,
        },
        instruments::{CurrencyPair, InstrumentAny},
        orders::{Order, OrderTestBuilder, stubs::TestOrderEventStubs},
        reports::{FillReport, OrderStatusReport},
        types::{Currency, Money, Price, Quantity},
    };
    use rstest::rstest;
    use serde_json::json;

    use super::{
        AccountType, ClientId, CommandFailure, ExecutionClientCore, KrakenSpotExecutionClient,
        OmsType, SpotOrderReports, StartupReadFill, batch_cancel_item_for_spot,
        cancel_order_for_spot, handle_cancel_failure, resolve_leverage, resolve_use_ws_trade,
        with_startup_read_fills,
    };
    use crate::{
        common::{consts::KRAKEN_VENUE, enums::KrakenProductType},
        config::KrakenExecutionClientConfig,
        factories::KrakenExecutionClientFactory,
        http::{KrakenHttpError, KrakenSpotHttpClient},
    };

    const TEST_INSTRUMENT_ID: &str = "BTC/USDT.KRAKEN";

    /// The REST cancel fallback transmits exactly once with retries at their default, and its
    /// failure surfaces as one ambiguous attempt: a retransmitted cancel may act on the venue
    /// twice, and a rejection would misreport an order the venue may already have canceled.
    #[tokio::test]
    async fn test_spot_rest_cancel_sends_once_and_stays_ambiguous_with_retries_enabled() {
        let request_count = Arc::new(AtomicUsize::new(0));
        let handler_count = request_count.clone();
        let router = Router::new().route(
            "/0/private/CancelOrder",
            post(move || {
                let handler_count = handler_count.clone();
                async move {
                    handler_count.fetch_add(1, Ordering::Relaxed);
                    StatusCode::TOO_MANY_REQUESTS
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let cache = Rc::new(RefCell::new(Cache::default()));

        let core = ExecutionClientCore::new(
            TraderId::from("TRADER-001"),
            ClientId::from("KRAKEN"),
            *KRAKEN_VENUE,
            OmsType::Netting,
            AccountId::from("KRAKEN-001"),
            AccountType::Cash,
            None,
            cache,
        );

        let config = KrakenExecutionClientConfig {
            api_key: "test-key".into(),
            api_secret: "c2VjcmV0".into(),
            base_url: Some(format!("http://{addr}")),
            ..Default::default()
        };

        let client = KrakenSpotExecutionClient::new(core, config).unwrap();
        cache_test_spot_instrument(&client.http);

        let result = cancel_order_for_spot(
            &client.http,
            AccountId::from("KRAKEN-001"),
            InstrumentId::from(TEST_INSTRUMENT_ID),
            Some(ClientOrderId::from("C-001")),
            Some(VenueOrderId::from("V-001")),
        )
        .await;

        match result {
            Err(CommandFailure::Ambiguous(reason)) => {
                assert!(
                    reason.contains("HTTP error 429"),
                    "unexpected reason: {reason}"
                );
            }
            _ => panic!("Expected ambiguous cancel failure"),
        }

        assert_eq!(request_count.load(Ordering::Relaxed), 1);
    }

    /// The execution config's retry budget reaches the spot HTTP client for authenticated
    /// reads: with `max_retries: 1` an always-failing token request is sent exactly twice.
    /// A broken wiring (client default of 3) would send four times; a send-once read would
    /// send once. This restores the config wiring coverage the deleted `max_retries: 0`
    /// test provided.
    #[tokio::test]
    async fn test_execution_config_max_retries_reaches_spot_http_reads() {
        let request_count = Arc::new(AtomicUsize::new(0));
        let handler_count = request_count.clone();
        let router = Router::new().route(
            "/0/private/GetWebSocketsToken",
            post(move || {
                let handler_count = handler_count.clone();
                async move {
                    handler_count.fetch_add(1, Ordering::Relaxed);

                    StatusCode::TOO_MANY_REQUESTS
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });

        let cache = Rc::new(RefCell::new(Cache::default()));

        let core = ExecutionClientCore::new(
            TraderId::from("TRADER-001"),
            ClientId::from("KRAKEN"),
            *KRAKEN_VENUE,
            OmsType::Netting,
            AccountId::from("KRAKEN-001"),
            AccountType::Cash,
            None,
            cache,
        );

        let config = KrakenExecutionClientConfig {
            api_key: "test-key".into(),
            api_secret: "c2VjcmV0".into(),
            base_url: Some(format!("http://{addr}")),
            max_retries: 1,
            ..Default::default()
        };

        let client = KrakenSpotExecutionClient::new(core, config).unwrap();

        let result = client.http.inner.get_websockets_token().await;

        let error = result.expect_err("always-429 token request must fail");
        assert!(
            matches!(error, KrakenHttpError::NetworkError(ref message) if message.contains("HTTP error 429")),
            "unexpected error: {error:?}"
        );
        assert_eq!(request_count.load(Ordering::Relaxed), 2);
    }

    /// An ambiguous cancel failure emits no rejection or denial: reconciliation, not an event,
    /// resolves an order the venue may already have acted on.
    #[rstest]
    fn test_ambiguous_cancel_failure_emits_no_rejection() {
        let clock = get_atomic_clock_realtime();

        let mut emitter = ExecutionEventEmitter::new(
            clock,
            TraderId::from("TRADER-001"),
            AccountId::from("KRAKEN-001"),
            AccountType::Cash,
            None,
        );

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<ExecutionEvent>();
        let sender: EventSender<ExecutionEvent> = tx.into();
        emitter.set_sender(sender);

        handle_cancel_failure(
            &emitter,
            clock,
            StrategyId::from("S-001"),
            InstrumentId::from(TEST_INSTRUMENT_ID),
            ClientOrderId::from("C-001"),
            Some(VenueOrderId::from("V-001")),
            CommandFailure::Ambiguous("HTTP error 429: rate limited".to_string()),
            UUID4::new(),
        );

        assert!(
            rx.try_recv().is_err(),
            "ambiguous failure must emit no event"
        );

        // Control: a venue rejection does emit, so the absent event above is meaningful.
        handle_cancel_failure(
            &emitter,
            clock,
            StrategyId::from("S-001"),
            InstrumentId::from(TEST_INSTRUMENT_ID),
            ClientOrderId::from("C-001"),
            Some(VenueOrderId::from("V-001")),
            CommandFailure::VenueRejected("EOrder: Unknown order".to_string()),
            UUID4::new(),
        );

        assert!(rx.try_recv().is_ok(), "venue rejection must emit an event");
    }

    fn cache_test_spot_instrument(http: &KrakenSpotHttpClient) -> InstrumentId {
        let instrument_id = InstrumentId::from(TEST_INSTRUMENT_ID);

        http.cache_instrument(InstrumentAny::CurrencyPair(
            CurrencyPair::builder()
                .instrument_id(instrument_id)
                .raw_symbol(Symbol::new("XBTUSDT"))
                .base_currency(Currency::BTC())
                .quote_currency(Currency::USDT())
                .price_precision(2)
                .size_precision(8)
                .price_increment(Price::from("0.01"))
                .size_increment(Quantity::from("0.00000001"))
                .ts_event(0.into())
                .ts_init(0.into())
                .build()
                .unwrap(),
        ));

        instrument_id
    }

    fn params_with(key: &str, val: serde_json::Value) -> Params {
        let mut map = indexmap::IndexMap::new();
        map.insert(key.to_owned(), val);
        Params::new(map)
    }

    #[tokio::test]
    async fn test_cancel_order_for_spot_missing_cached_instrument_returns_canonical_error() {
        let http = KrakenSpotHttpClient::default();
        let instrument_id = InstrumentId::from(TEST_INSTRUMENT_ID);
        let client_order_id = ClientOrderId::from("C-001");
        let venue_order_id = VenueOrderId::from("V-001");

        let result = cancel_order_for_spot(
            &http,
            AccountId::from("KRAKEN-001"),
            instrument_id,
            Some(client_order_id),
            Some(venue_order_id),
        )
        .await;

        match result {
            Err(CommandFailure::NotSent(reason)) => {
                assert_eq!(
                    reason,
                    InstrumentLookupError::not_found(instrument_id).to_string()
                );
            }
            _ => panic!("Expected local validation failure"),
        }
    }

    #[rstest]
    fn test_batch_cancel_item_for_spot_missing_cached_instrument_returns_canonical_error() {
        let http = KrakenSpotHttpClient::default();
        let instrument_id = InstrumentId::from(TEST_INSTRUMENT_ID);

        let cancel = CancelOrder::new(
            TraderId::from("TESTER-001"),
            None,
            StrategyId::from("S-001"),
            instrument_id,
            ClientOrderId::from("C-001"),
            Some(VenueOrderId::from("V-001")),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );

        let result = batch_cancel_item_for_spot(&http, &cancel);
        match result {
            Err(CommandFailure::NotSent(reason)) => {
                assert_eq!(
                    reason,
                    InstrumentLookupError::not_found(instrument_id).to_string()
                );
            }
            _ => panic!("Expected local validation failure"),
        }
    }

    #[rstest]
    fn test_resolve_leverage_absent_uses_default() {
        let p = params_with("other", json!(1));
        assert_eq!(resolve_leverage(Some(&p), Some(3)).unwrap(), Some(3));
        assert_eq!(resolve_leverage(None, Some(5)).unwrap(), Some(5));
        assert_eq!(resolve_leverage(None, None).unwrap(), None);
    }

    #[rstest]
    fn test_resolve_leverage_valid_integer() {
        let p = params_with("leverage", json!(5_u64));
        assert_eq!(resolve_leverage(Some(&p), Some(3)).unwrap(), Some(5));
    }

    #[rstest]
    fn test_resolve_leverage_string_value_errors() {
        let p = params_with("leverage", json!("5"));
        let err = resolve_leverage(Some(&p), Some(3)).unwrap_err();
        assert!(err.contains("Invalid leverage param"), "unexpected: {err}");
    }

    #[rstest]
    fn test_resolve_leverage_overflow_errors() {
        let p = params_with("leverage", json!(65539_u64));
        let err = resolve_leverage(Some(&p), None).unwrap_err();
        assert!(err.contains("exceeds maximum"), "unexpected: {err}");
    }

    #[rstest]
    fn test_resolve_use_ws_trade_absent_uses_default() {
        let p = params_with("other", json!(1));
        assert!(resolve_use_ws_trade(Some(&p), true));
        assert!(!resolve_use_ws_trade(Some(&p), false));
        assert!(resolve_use_ws_trade(None, true));
        assert!(!resolve_use_ws_trade(None, false));
    }

    #[rstest]
    fn test_resolve_use_ws_trade_overrides_default() {
        let p_false = params_with("use_ws_trade", json!(false));
        let p_true = params_with("use_ws_trade", json!(true));
        assert!(!resolve_use_ws_trade(Some(&p_false), true));
        assert!(resolve_use_ws_trade(Some(&p_true), false));
    }

    #[rstest]
    fn test_resolve_use_ws_trade_non_boolean_falls_back_to_default() {
        let p = params_with("use_ws_trade", json!("true"));
        assert!(resolve_use_ws_trade(Some(&p), true));
        assert!(!resolve_use_ws_trade(Some(&p), false));
    }

    #[rstest]
    fn test_execution_client_constructs_with_ws_trade_enabled() {
        let factory = KrakenExecutionClientFactory::new();

        let config = KrakenExecutionClientConfig {
            product_type: KrakenProductType::Spot,
            use_ws_trade: true,
            ws_request_timeout_secs: 7,
            ..Default::default()
        };

        let cache = Rc::new(RefCell::new(Cache::default()));
        let clock = Rc::new(RefCell::new(VirtualClock::new()));

        let result = factory.create(
            TraderId::from("TRADER-001"),
            "KRAKEN-WS",
            &config,
            cache.into(),
            clock,
        );
        assert!(result.is_ok(), "construction failed: {:?}", result.err());
    }

    const STARTUP_VENUE_ORDER_ID: &str = "ORESTO-AAAAA-AAAAAA";

    /// The startup read's row of `STARTUP_VENUE_ORDER_ID`, a SELL limit of 1.0 with `filled`
    /// filled, open or, when `closed`, canceled.
    fn startup_order_row(filled: &str, closed: bool) -> OrderStatusReport {
        OrderStatusReport::new(
            AccountId::from("KRAKEN-001"),
            InstrumentId::from(TEST_INSTRUMENT_ID),
            None,
            VenueOrderId::from(STARTUP_VENUE_ORDER_ID),
            Some(OrderSide::Sell),
            OrderType::Limit,
            TimeInForce::Gtc,
            if closed {
                OrderStatus::Canceled
            } else {
                OrderStatus::Accepted
            },
            Quantity::from("1.0"),
            Quantity::from(filled),
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        )
    }

    #[rstest]
    fn test_spot_terminal_rest_row_retires_only_the_closed_orders_quantity() {
        let core = ExecutionClientCore::new(
            TraderId::from("TRADER-001"),
            ClientId::from("KRAKEN"),
            *KRAKEN_VENUE,
            OmsType::Netting,
            AccountId::from("KRAKEN-001"),
            AccountType::Cash,
            None,
            Rc::new(RefCell::new(Cache::default())),
        );

        let config = KrakenExecutionClientConfig {
            api_key: "test-key".into(),
            api_secret: "c2VjcmV0".into(),
            ..Default::default()
        };

        let client = KrakenSpotExecutionClient::new(core, config).unwrap();
        let other_venue = VenueOrderId::new("OOTHER-AAAAA-AAAAAA");
        let first = ClientOrderId::new("O-FIRST");
        let second = ClientOrderId::new("O-SECOND");
        client
            .ws_dispatch_state
            .cache_order_client_id(STARTUP_VENUE_ORDER_ID, first);
        client
            .ws_dispatch_state
            .cache_order_client_id(other_venue.as_str(), second);
        let other_qty = Quantity::from("2.0").as_decimal();
        client.order_qty_cache.insert(
            STARTUP_VENUE_ORDER_ID.to_string(),
            Quantity::from("1.0").as_decimal(),
        );
        client
            .order_qty_cache
            .insert(other_venue.to_string(), other_qty);
        let mut open = startup_order_row("0", false);
        open.venue_order_id = other_venue;

        client.reconcile_dispatch_closes(&[startup_order_row("0", true), open]);

        let quantities = client.order_qty_cache.load();
        assert_eq!(quantities.len(), 1);
        assert_eq!(
            quantities.get(other_venue.as_str()).copied(),
            Some(other_qty)
        );
        assert_eq!(quantities.get(STARTUP_VENUE_ORDER_ID), None);
        assert_eq!(
            client
                .ws_dispatch_state
                .lookup_order_client_id(STARTUP_VENUE_ORDER_ID),
            Some(first)
        );
        assert_eq!(
            client
                .ws_dispatch_state
                .lookup_order_client_id(other_venue.as_str()),
            Some(second)
        );
    }

    /// A fill of `STARTUP_VENUE_ORDER_ID` for `last_qty` under `trade_id`.
    fn startup_fill(trade_id: &str, last_qty: &str) -> FillReport {
        FillReport::new(
            AccountId::from("KRAKEN-001"),
            InstrumentId::from(TEST_INSTRUMENT_ID),
            VenueOrderId::from(STARTUP_VENUE_ORDER_ID),
            TradeId::new(trade_id),
            OrderSide::Sell,
            Quantity::from(last_qty),
            Price::from("26599.9"),
            Money::from("0.01 USDT"),
            LiquiditySide::Taker,
            None,
            None,
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        )
    }

    /// The startup mass status adds a fill dispatch sent during the startup read, `T1` for a
    /// cumulative 0.4 or `T2` for 0.7, when the read's last row of its order counts that cumulative
    /// and no trade read holds the trade, so startup reconciliation applies the venue trade with the
    /// row that counts it.
    #[rstest]
    #[case::row_counts_both(&[("0.7", false)], &[], &["T1", "T2"])]
    #[case::row_between_the_trades(&[("0.4", false)], &[], &["T1"])]
    #[case::row_before_the_trades(&[("0.0", false)], &[], &[])]
    #[case::trade_read(&[("0.7", false)], &["T1"], &["T2"])]
    #[case::no_row(&[], &[], &[])]
    #[case::closed_row_after_the_open_row(&[("0.0", false), ("0.7", true)], &[], &["T1", "T2"])]
    fn test_startup_read_fills_join_the_mass_status_when_the_row_counts_them(
        #[case] rows: &[(&str, bool)],
        #[case] read_trades: &[&str],
        #[case] added: &[&str],
    ) {
        let order_reports: Vec<OrderStatusReport> = rows
            .iter()
            .map(|(filled, closed)| startup_order_row(filled, *closed))
            .collect();
        let fill_reports: Vec<FillReport> = read_trades
            .iter()
            .map(|trade_id| startup_fill(trade_id, "0.4"))
            .collect();
        let read_fills = vec![
            StartupReadFill {
                report: startup_fill("T1", "0.4"),
                cum_qty: Quantity::from("0.4"),
            },
            StartupReadFill {
                report: startup_fill("T2", "0.3"),
                cum_qty: Quantity::from("0.7"),
            },
        ];

        let fills = with_startup_read_fills(&order_reports, fill_reports, read_fills);

        let trade_ids: Vec<TradeId> = fills.iter().map(|fill| fill.trade_id).collect();
        let expected: Vec<TradeId> = read_trades.iter().chain(added).map(TradeId::new).collect();
        assert_eq!(trade_ids, expected);
    }

    const LONG_ID: &str = "O2026022700232100400";
    const SHORT_ID: &str = "O26022700232100400";
    const INDEXED_LONG_ID: &str = "O2026022700232100401";
    const INDEXED_SHORT_ID: &str = "O26022700232100401";
    const CREATED_SECS: u64 = 1_700_000_100;
    const PLACED: f64 = (CREATED_SECS + 1) as f64;

    fn spot_order_row(id: &str, status: &str, placed: f64) -> serde_json::Value {
        let mut fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../test_data/http_open_orders.json")).unwrap();
        let mut row = fixture["result"]["open"]["O26VBY-ISGAE-JP5TLU"].take();
        row["cl_ord_id"] = json!(id);
        row["opentm"] = json!(placed);
        row["status"] = json!(status);

        if status == "closed" {
            row["vol_exec"] = row["vol"].clone();
            row["price"] = row["descr"]["price"].clone();
            row["cost"] = json!("14750.00");
        }

        row
    }

    fn spot_trade_row(ordertxid: &str, vol: &str, time: f64) -> serde_json::Value {
        let mut fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../test_data/http_trades_history.json")).unwrap();
        let mut row = fixture["result"]["trades"]["TCCCTY-WJ6EO-4FP4VZ"].take();
        row["ordertxid"] = json!(ordertxid);
        row["vol"] = json!(vol);
        row["time"] = json!(time);
        row
    }

    fn cache_spot_order(
        cache: &Rc<RefCell<Cache>>,
        id: ClientOrderId,
        side: OrderSide,
        created: UnixNanos,
        txid: Option<&str>,
    ) {
        let order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(StrategyId::from("S-001"))
            .instrument_id(InstrumentId::from(TEST_INSTRUMENT_ID))
            .client_order_id(id)
            .side(side)
            .quantity(Quantity::from("0.50000000"))
            .price(Price::from("29500.00"))
            .ts_init(created)
            .build();
        let mut cache = cache.borrow_mut();
        let account_id = AccountId::from("KRAKEN-001");
        cache
            .add_order(order.clone(), None, Some(ClientId::from("KRAKEN")), false)
            .unwrap();
        cache
            .update_order(&TestOrderEventStubs::submitted(&order, account_id))
            .unwrap();

        if let Some(txid) = txid {
            let accepted =
                TestOrderEventStubs::accepted(&order, account_id, VenueOrderId::from(txid));
            cache.update_order(&accepted).unwrap();
        }
    }

    fn cache_buy(cache: &Rc<RefCell<Cache>>, id: &str, txid: Option<&str>) {
        cache_spot_order(
            cache,
            ClientOrderId::new(id),
            OrderSide::Buy,
            UnixNanos::from(CREATED_SECS * NANOSECONDS_IN_SECOND),
            txid,
        );
    }

    fn cache_closed_buy_without_txid(cache: &Rc<RefCell<Cache>>, id: &str, status: OrderStatus) {
        cache_buy(cache, id, None);
        let account_id = AccountId::from("KRAKEN-001");
        let client_order_id = ClientOrderId::new(id);
        let event = match status {
            OrderStatus::Rejected => OrderEventAny::Rejected(OrderRejected::new(
                TraderId::from("TRADER-001"),
                StrategyId::from("S-001"),
                InstrumentId::from(TEST_INSTRUMENT_ID),
                client_order_id,
                account_id,
                "In-flight order check exhausted".into(),
                UUID4::new(),
                UnixNanos::default(),
                UnixNanos::default(),
                true,
                false,
                None,
            )),
            OrderStatus::Canceled => OrderEventAny::Canceled(OrderCanceled::new(
                TraderId::from("TRADER-001"),
                StrategyId::from("S-001"),
                InstrumentId::from(TEST_INSTRUMENT_ID),
                client_order_id,
                UUID4::new(),
                UnixNanos::default(),
                UnixNanos::default(),
                true,
                None,
                Some(account_id),
                None,
                None,
            )),
            other => panic!("unexpected local closed status {other:?}"),
        };
        cache.borrow_mut().update_order(&event).unwrap();
    }

    async fn spot_client_with_order_endpoints(
        open: serde_json::Value,
        closed: serde_json::Value,
    ) -> (
        KrakenSpotExecutionClient,
        tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
        Rc<RefCell<Cache>>,
        Arc<tokio::sync::Mutex<Vec<(String, String)>>>,
    ) {
        spot_client_with_endpoints(open, closed, json!({}), json!({})).await
    }

    async fn spot_client_with_endpoints(
        open: serde_json::Value,
        closed: serde_json::Value,
        query_trades: serde_json::Value,
        trades_history: serde_json::Value,
    ) -> (
        KrakenSpotExecutionClient,
        tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
        Rc<RefCell<Cache>>,
        Arc<tokio::sync::Mutex<Vec<(String, String)>>>,
    ) {
        let requests = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);
        let router = Router::new().route(
            "/0/private/{endpoint}",
            post(
                move |axum::extract::Path(endpoint): axum::extract::Path<String>, body: String| {
                    let recorded = Arc::clone(&recorded);
                    let open = open.clone();
                    let closed = closed.clone();
                    let query_trades = query_trades.clone();
                    let trades_history = trades_history.clone();
                    async move {
                        let result = match endpoint.as_str() {
                            "OpenOrders" => json!({"open": open}),
                            "ClosedOrders" if body.contains("ofs=0") => {
                                json!({"closed": closed, "count": closed.as_object().unwrap().len()})
                            }
                            "ClosedOrders" => json!({"closed": {}, "count": 0}),
                            "QueryTrades" => query_trades,
                            "TradesHistory" if body.contains("ofs=0") => {
                                json!({"trades": trades_history, "count": trades_history.as_object().unwrap().len()})
                            }
                            "TradesHistory" => json!({"trades": {}, "count": 0}),
                            _ => panic!("Unexpected endpoint {endpoint}"),
                        };
                        recorded.lock().await.push((endpoint, body));
                        axum::Json(json!({"error": [], "result": result}))
                    }
                },
            ),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let cache = Rc::new(RefCell::new(Cache::default()));
        let core = ExecutionClientCore::new(
            TraderId::from("TRADER-001"),
            ClientId::from("KRAKEN"),
            *KRAKEN_VENUE,
            OmsType::Netting,
            AccountId::from("KRAKEN-001"),
            AccountType::Cash,
            None,
            Rc::clone(&cache),
        );
        let config = KrakenExecutionClientConfig {
            api_key: "test-key".into(),
            api_secret: "c2VjcmV0".into(),
            base_url: Some(format!("http://{addr}")),
            use_spot_position_reports: false,
            ..Default::default()
        };
        let mut client = KrakenSpotExecutionClient::new(core, config).unwrap();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<ExecutionEvent>();
        let sender: EventSender<ExecutionEvent> = tx.into();
        client.emitter.set_sender(sender);
        cache_test_spot_instrument(&client.http);

        (client, rx, cache, requests)
    }

    fn order_status_command(id: Option<&str>, txid: Option<&str>) -> GenerateOrderStatusReport {
        GenerateOrderStatusReport::new(
            UUID4::new(),
            UnixNanos::default(),
            Some(InstrumentId::from(TEST_INSTRUMENT_ID)),
            id.map(ClientOrderId::new),
            txid.map(VenueOrderId::from),
            None,
            None,
            None,
        )
    }

    fn query_command(id: &str, txid: Option<&str>) -> QueryOrder {
        QueryOrder::new(
            TraderId::from("TRADER-001"),
            None,
            StrategyId::from("S-001"),
            InstrumentId::from(TEST_INSTRUMENT_ID),
            ClientOrderId::new(id),
            txid.map(VenueOrderId::from),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        )
    }

    async fn drain_tasks(client: &KrakenSpotExecutionClient) {
        client.pending_tasks.begin_shutdown();
        client
            .pending_tasks
            .finish_shutdown(Duration::from_secs(2), Duration::from_secs(2))
            .await
            .unwrap();
    }

    async fn recv_event(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    ) -> ExecutionEvent {
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap()
    }

    fn report_client_order_id(reports: &[OrderStatusReport], txid: &str) -> Option<ClientOrderId> {
        let txid = VenueOrderId::from(txid);
        reports
            .iter()
            .find(|r| r.venue_order_id == txid)
            .unwrap()
            .client_order_id
    }

    #[tokio::test]
    async fn test_spot_startup_leaves_reused_and_unknown_ids_unset() {
        let (client, _, cache, _) = spot_client_with_order_endpoints(
            json!({
                "O-OWNER": spot_order_row("reused", "open", PLACED),
                "O-NEW": spot_order_row(SHORT_ID, "open", PLACED),
                "O-EXTERNAL": spot_order_row("another-tool", "open", PLACED),
            }),
            json!({
                "O-OLD": spot_order_row(SHORT_ID, "closed", PLACED - 1.0),
                "O-REUSED": spot_order_row("reused", "closed", PLACED - 1.0),
            }),
        )
        .await;
        cache_buy(&cache, "reused", Some("O-OWNER"));
        cache_buy(&cache, LONG_ID, None);

        let mass = client.generate_mass_status(None).await.unwrap().unwrap();
        let reports = mass.order_reports();
        assert_eq!(reports.len(), 5);
        assert_eq!(
            reports[&VenueOrderId::from("O-OWNER")].client_order_id,
            Some(ClientOrderId::new("reused"))
        );

        for txid in ["O-OLD", "O-NEW", "O-REUSED", "O-EXTERNAL"] {
            assert_eq!(
                reports[&VenueOrderId::from(txid)].client_order_id,
                None,
                "{txid}"
            );
        }
    }

    #[tokio::test]
    async fn test_spot_full_id_checks_row_and_cache_index() {
        let (client, _, cache, _) = spot_client_with_order_endpoints(json!({}), json!({})).await;
        let id = ClientOrderId::new("12345678-1234-4321-9876-123456789abc");
        let created = UnixNanos::from(10_000_000_000_u64);
        cache_spot_order(&cache, id, OrderSide::Sell, created, None);
        let mut row = startup_order_row("0", false);
        row.client_order_id = Some(id);
        row.ts_accepted = UnixNanos::from(5_000_000_000_u64);
        let resolve = |mut row: OrderStatusReport| {
            let mut read = SpotOrderReports::default();
            if let Some(echoed) = row.client_order_id.take() {
                read.echoes.insert(row.venue_order_id, echoed);
            }
            read.reports.push(row);
            client.name_order_reports(&mut read, None);
            read.reports[0].client_order_id
        };

        assert_eq!(resolve(row.clone()), Some(id));
        let mut older = row.clone();
        older.ts_accepted = UnixNanos::from(4_999_999_999_u64);
        assert_eq!(resolve(older), None);
        let mut buy = row.clone();
        buy.order_side = Some(OrderSide::Buy);
        assert_eq!(resolve(buy), None);
        let mut other_pair = row.clone();
        other_pair.instrument_id = InstrumentId::from("ETH/USDT.KRAKEN");
        assert_eq!(resolve(other_pair), None);

        // The index may know the txid before the acceptance reaches the order
        let txid = VenueOrderId::new("O-ACCEPTED");
        cache
            .borrow_mut()
            .add_venue_order_id(&id, &txid, false)
            .unwrap();
        assert_eq!(resolve(row.clone()), None);
        row.venue_order_id = txid;
        row.client_order_id = None;
        assert_eq!(resolve(row), Some(id));
    }

    #[tokio::test]
    async fn test_spot_unknown_echo_cannot_identify_an_external_order() {
        let id = "another-tool";
        let (client, mut rx, _, requests) = spot_client_with_order_endpoints(
            json!({"O-EXTERNAL": spot_order_row(id, "open", PLACED)}),
            json!({}),
        )
        .await;
        let reports = client
            .http
            .request_order_status_reports(client.core.account_id, None, None, None, true)
            .await
            .unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].venue_order_id, VenueOrderId::from("O-EXTERNAL"));
        assert_eq!(reports[0].client_order_id, None);

        let cmd = order_status_command(Some(id), None);
        let error = client.generate_order_status_report(&cmd).await.unwrap_err();
        assert!(
            error.to_string().contains("No cached submission"),
            "{error:#}"
        );

        client.query_order(query_command(id, None)).unwrap();
        drain_tasks(&client).await;
        assert_eq!(requests.lock().await.len(), 5);
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }

    #[rstest]
    #[case::shortened(LONG_ID, SHORT_ID)]
    #[case::full("trade+A&B", "trade+A&B")]
    #[tokio::test]
    async fn test_spot_generate_order_status_report_finds_closed_order_by_client_order_id(
        #[case] id: &str,
        #[case] echoed: &str,
    ) {
        let (client, _, cache, requests) = spot_client_with_order_endpoints(
            json!({}),
            json!({"O-CLOSED": spot_order_row(echoed, "closed", PLACED)}),
        )
        .await;
        cache_buy(&cache, id, None);

        let cmd = order_status_command(Some(id), None);
        let report = client
            .generate_order_status_report(&cmd)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(report.venue_order_id, VenueOrderId::from("O-CLOSED"));
        assert_eq!(report.client_order_id, Some(ClientOrderId::new(id)));
        assert_eq!(report.order_status, OrderStatus::Filled);

        let recorded = requests.lock().await;
        assert_eq!(recorded.len(), 3);
        assert_eq!(recorded[0].0, "OpenOrders");
        assert_eq!(recorded[1].0, "ClosedOrders");
        assert_eq!(recorded[2].0, "ClosedOrders");

        for ((_, body), offset) in recorded.iter().zip([None, Some("0"), Some("50")]) {
            let fields: AHashMap<String, String> = serde_urlencoded::from_str(body).unwrap();
            assert_eq!(fields["cl_ord_id"], echoed);
            assert_eq!(fields["trades"], "true");
            assert_eq!(fields.get("ofs").map(String::as_str), offset);
        }
    }

    #[tokio::test]
    async fn test_spot_generate_order_status_report_ignores_older_order_with_same_shortened_id() {
        let (client, _, cache, _) = spot_client_with_order_endpoints(
            json!({}),
            json!({"O-OLDER": spot_order_row(SHORT_ID, "closed", PLACED - 100.0)}),
        )
        .await;
        cache_buy(&cache, LONG_ID, None);

        let cmd = order_status_command(Some(LONG_ID), None);
        assert!(
            client
                .generate_order_status_report(&cmd)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[rstest]
    #[case::two_txids(false)]
    #[case::two_cached_orders(true)]
    #[tokio::test]
    async fn test_spot_generate_order_status_report_defers_on_ambiguous_client_order_id(
        #[case] two_cached_orders: bool,
    ) {
        let mut closed = json!({"O-FIRST": spot_order_row(SHORT_ID, "closed", PLACED)});
        if !two_cached_orders {
            closed["O-SECOND"] = spot_order_row(SHORT_ID, "closed", PLACED + 1.0);
        }

        let (client, _, cache, _) = spot_client_with_order_endpoints(json!({}), closed).await;
        cache_buy(&cache, LONG_ID, None);
        if two_cached_orders {
            cache_buy(&cache, SHORT_ID, None);
        }

        let cmd = order_status_command(Some(LONG_ID), None);
        let error = client.generate_order_status_report(&cmd).await.unwrap_err();
        assert!(error.to_string().contains("Ambiguous"), "{error:#}");
    }

    #[tokio::test]
    async fn test_spot_filtered_row_without_echo_does_not_prove_absence() {
        let mut row = spot_order_row(SHORT_ID, "open", PLACED);
        row.as_object_mut().unwrap().remove("cl_ord_id");
        let (client, _, cache, _) =
            spot_client_with_order_endpoints(json!({"O-OPEN": row}), json!({})).await;
        cache_buy(&cache, LONG_ID, None);

        let cmd = order_status_command(Some(LONG_ID), None);
        let error = client.generate_order_status_report(&cmd).await.unwrap_err();
        assert!(error.to_string().contains("does not rule"), "{error:#}");
    }

    #[tokio::test]
    async fn test_spot_client_id_lookup_defers_when_another_row_cannot_be_read() {
        let mut unresolved = spot_order_row(SHORT_ID, "closed", PLACED);
        unresolved["descr"]["pair"] = json!("NOSUCHPAIR");
        let (client, _, cache, _) = spot_client_with_order_endpoints(
            json!({"O-OPEN": spot_order_row(SHORT_ID, "open", PLACED)}),
            json!({"O-UNRESOLVED": unresolved}),
        )
        .await;
        cache_buy(&cache, LONG_ID, None);

        let cmd = order_status_command(Some(LONG_ID), None);
        let error = client.generate_order_status_report(&cmd).await.unwrap_err();
        assert!(error.to_string().contains("Incomplete"), "{error:#}");

        let known = order_status_command(None, Some("O-OPEN"));
        let report = client
            .generate_order_status_report(&known)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(report.venue_order_id, VenueOrderId::from("O-OPEN"));
    }

    #[rstest]
    #[case::indexed(Some("O-OWNER"))]
    #[case::alias(Some("O-REPLACEMENT"))]
    #[case::unindexed(None)]
    #[tokio::test]
    async fn test_spot_query_order_with_venue_order_id_names_report_by_cached_owner(
        #[case] indexed: Option<&str>,
    ) {
        let (client, mut rx, cache, _) = spot_client_with_order_endpoints(
            json!({"O-OWNER": spot_order_row(SHORT_ID, "open", PLACED)}),
            json!({}),
        )
        .await;
        let owner = ClientOrderId::new(LONG_ID);
        cache_buy(&cache, LONG_ID, indexed);

        if indexed == Some("O-REPLACEMENT") {
            cache
                .borrow_mut()
                .index_venue_order_id(&owner, &VenueOrderId::from("O-OWNER"))
                .unwrap();
        }

        let cmd = order_status_command(None, Some("O-OWNER"));
        let report = client
            .generate_order_status_report(&cmd)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(report.client_order_id, Some(owner));

        client
            .query_order(query_command("other", Some("O-OWNER")))
            .unwrap();
        let event = recv_event(&mut rx).await;
        let ExecutionEvent::Report(ExecutionReport::Order(report)) = event else {
            panic!("expected order status report, received {event:?}");
        };
        let expected = indexed.is_some().then_some(owner);
        assert_eq!(report.client_order_id, expected);
    }

    #[rstest]
    #[case::open(true, false, OrderStatus::Accepted)]
    #[case::closed(false, true, OrderStatus::Filled)]
    #[case::filled_during_read(true, true, OrderStatus::Filled)]
    #[tokio::test]
    async fn test_spot_query_order_without_venue_order_id_finds_open_and_closed_orders(
        #[case] is_open: bool,
        #[case] is_closed: bool,
        #[case] expected_status: OrderStatus,
    ) {
        let mut open = json!({});
        let mut closed = json!({});

        if is_open {
            open["O-QUERY"] = spot_order_row(SHORT_ID, "open", PLACED);
        }

        if is_closed {
            let mut row = spot_order_row(SHORT_ID, "closed", PLACED);
            row["trades"] = json!(["T-QUERY-1"]);
            closed["O-QUERY"] = row;
        }

        let query_trades = json!({
            "T-QUERY-1": spot_trade_row("O-QUERY", "0.50000000", PLACED + 0.5),
        });
        let (client, mut rx, cache, requests) =
            spot_client_with_endpoints(open, closed, query_trades, json!({})).await;
        cache_buy(&cache, LONG_ID, None);
        client.query_order(query_command(LONG_ID, None)).unwrap();

        let event = recv_event(&mut rx).await;
        let (report, fills) = match event {
            ExecutionEvent::Report(ExecutionReport::OrderWithFills(report, fills)) if is_closed => {
                (report, Some(fills))
            }
            ExecutionEvent::Report(ExecutionReport::Order(report)) if !is_closed => (report, None),
            other => panic!("unexpected execution event: {other:?}"),
        };
        assert_eq!(report.client_order_id, Some(ClientOrderId::new(LONG_ID)));
        assert_eq!(report.order_status, expected_status);
        assert_eq!(report.venue_order_id, VenueOrderId::from("O-QUERY"));

        if let Some(fills) = fills {
            assert_eq!(fills.len(), 1);
            assert_eq!(fills[0].trade_id, TradeId::new("T-QUERY-1"));
            assert_eq!(fills[0].client_order_id, Some(ClientOrderId::new(LONG_ID)));
            assert_eq!(fills[0].last_qty, Quantity::from("0.50000000"));
        }

        let recorded = requests.lock().await;
        assert_eq!(recorded[0].0, "OpenOrders");
        assert_eq!(recorded[1].0, "ClosedOrders");
        let expected_filter = format!("cl_ord_id={SHORT_ID}");
        assert!(
            recorded
                .iter()
                .filter(|(ep, _)| ep == "OpenOrders" || ep == "ClosedOrders")
                .all(|(_, body)| body.contains(&expected_filter))
        );

        if is_closed {
            assert!(
                recorded
                    .iter()
                    .any(|(ep, body)| ep == "QueryTrades" && body.contains("txid=T-QUERY-1"))
            );
        } else {
            assert!(recorded.iter().all(|(ep, _)| ep != "QueryTrades"));
        }
    }

    fn bulk_command(open_only: bool) -> GenerateOrderStatusReports {
        GenerateOrderStatusReports::new(
            UUID4::new(),
            UnixNanos::default(),
            open_only,
            Some(InstrumentId::from(TEST_INSTRUMENT_ID)),
            None,
            None,
            None,
            None,
            None,
        )
    }

    #[rstest]
    #[case::two_txids(false)]
    #[case::two_cached_orders(true)]
    #[tokio::test]
    async fn test_spot_reports_leave_ambiguous_echo_without_client_order_id(
        #[case] two_cached_orders: bool,
    ) {
        let mut open = json!({"O-FIRST": spot_order_row(SHORT_ID, "open", PLACED)});
        if !two_cached_orders {
            open["O-SECOND"] = spot_order_row(SHORT_ID, "open", PLACED);
        }

        let (client, _, cache, _) = spot_client_with_order_endpoints(open, json!({})).await;
        cache_buy(&cache, LONG_ID, None);
        if two_cached_orders {
            cache_buy(&cache, SHORT_ID, None);
        }

        let reports = client
            .generate_order_status_reports(&bulk_command(false))
            .await
            .unwrap();
        assert_eq!(reports.len(), if two_cached_orders { 1 } else { 2 });
        assert!(reports.iter().all(|r| r.client_order_id.is_none()));
    }

    #[rstest]
    #[case::rejected_open_row(OrderStatus::Rejected, true)]
    #[case::rejected_filled_row(OrderStatus::Rejected, false)]
    #[case::canceled_open_row(OrderStatus::Canceled, true)]
    #[case::canceled_filled_row(OrderStatus::Canceled, false)]
    #[tokio::test]
    async fn test_spot_closed_local_order_without_txid_does_not_claim_kraken_row(
        #[case] local_status: OrderStatus,
        #[case] is_open: bool,
    ) {
        let (open, closed, txid) = if is_open {
            (
                json!({"O-LIVE": spot_order_row(SHORT_ID, "open", PLACED)}),
                json!({}),
                "O-LIVE",
            )
        } else {
            (
                json!({}),
                json!({"O-FILLED": spot_order_row(SHORT_ID, "closed", PLACED)}),
                "O-FILLED",
            )
        };
        let (client, mut rx, cache, _) = spot_client_with_order_endpoints(open, closed).await;
        cache_closed_buy_without_txid(&cache, LONG_ID, local_status);

        let bulk = client
            .generate_order_status_reports(&bulk_command(false))
            .await
            .unwrap();
        assert_eq!(bulk.len(), 1);
        assert_eq!(bulk[0].venue_order_id, VenueOrderId::from(txid));
        assert_eq!(bulk[0].client_order_id, None);

        let mass = client.generate_mass_status(None).await.unwrap().unwrap();
        assert_eq!(
            mass.order_reports()[&VenueOrderId::from(txid)].client_order_id,
            None
        );

        let cmd = order_status_command(Some(LONG_ID), None);
        let error = client.generate_order_status_report(&cmd).await.unwrap_err();
        assert!(
            error.to_string().contains("No cached submission"),
            "{error:#}"
        );

        client.query_order(query_command(LONG_ID, None)).unwrap();
        drain_tasks(&client).await;
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn test_spot_closed_local_order_does_not_block_live_order_with_same_shortened_id() {
        let (client, _, cache, _) = spot_client_with_order_endpoints(
            json!({"O-LIVE": spot_order_row(SHORT_ID, "open", PLACED)}),
            json!({}),
        )
        .await;
        cache_closed_buy_without_txid(&cache, SHORT_ID, OrderStatus::Rejected);
        cache_buy(&cache, LONG_ID, None);

        let bulk = client
            .generate_order_status_reports(&bulk_command(false))
            .await
            .unwrap();
        assert_eq!(bulk.len(), 1);
        assert_eq!(bulk[0].client_order_id, Some(ClientOrderId::new(LONG_ID)));
    }

    #[tokio::test]
    async fn test_spot_generate_order_status_report_ignores_non_matching_no_echo_row() {
        let mut sell_row = spot_order_row(SHORT_ID, "open", PLACED);
        sell_row.as_object_mut().unwrap().remove("cl_ord_id");
        sell_row["descr"]["type"] = json!("sell");
        let (client, _, cache, _) =
            spot_client_with_order_endpoints(json!({"O-SELL": sell_row}), json!({})).await;
        cache_buy(&cache, LONG_ID, None);

        let cmd = order_status_command(Some(LONG_ID), None);
        assert!(
            client
                .generate_order_status_report(&cmd)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn test_spot_mass_status_lookback_leaves_older_unindexed_id_empty_while_complete() {
        let now_secs = get_atomic_clock_realtime().get_time_ns().as_u64() / NANOSECONDS_IN_SECOND;
        let old_created = UnixNanos::from((now_secs - 7_200) * NANOSECONDS_IN_SECOND);
        let fresh_created = UnixNanos::from((now_secs - 60) * NANOSECONDS_IN_SECOND);
        let old_id = "O2026022700232100402";
        let fresh_id = "O2026022700232100403";

        let open = json!({
            "O-INDEXED": spot_order_row(INDEXED_SHORT_ID, "open", (now_secs - 7_199) as f64),
            "O-OLD": spot_order_row("O26022700232100402", "open", (now_secs - 7_199) as f64),
            "O-FRESH": spot_order_row("O26022700232100403", "open", (now_secs - 59) as f64),
        });
        let (client, _, cache, _) = spot_client_with_order_endpoints(open, json!({})).await;
        cache_spot_order(
            &cache,
            ClientOrderId::new(INDEXED_LONG_ID),
            OrderSide::Buy,
            old_created,
            Some("O-INDEXED"),
        );
        cache_spot_order(
            &cache,
            ClientOrderId::new(old_id),
            OrderSide::Buy,
            old_created,
            None,
        );
        cache_spot_order(
            &cache,
            ClientOrderId::new(fresh_id),
            OrderSide::Buy,
            fresh_created,
            None,
        );

        let mass = client
            .generate_mass_status(Some(60))
            .await
            .unwrap()
            .unwrap();
        assert!(mass.reports_complete());
        assert_eq!(
            mass.order_reports()[&VenueOrderId::from("O-INDEXED")].client_order_id,
            Some(ClientOrderId::new(INDEXED_LONG_ID))
        );
        assert_eq!(
            mass.order_reports()[&VenueOrderId::from("O-OLD")].client_order_id,
            None
        );
        assert_eq!(
            mass.order_reports()[&VenueOrderId::from("O-FRESH")].client_order_id,
            Some(ClientOrderId::new(fresh_id))
        );
    }

    #[rstest]
    #[case::open_and_closed_match(true)]
    #[case::single_open_match(false)]
    #[tokio::test]
    async fn test_spot_open_only_read_leaves_unindexed_id_empty_and_keeps_indexed(
        #[case] has_closed_match: bool,
    ) {
        let open = json!({
            "O-INDEXED": spot_order_row(INDEXED_SHORT_ID, "open", PLACED),
            "O-OPEN": spot_order_row(SHORT_ID, "open", PLACED),
        });
        let closed = if has_closed_match {
            json!({"O-CLOSED": spot_order_row(SHORT_ID, "closed", PLACED - 1.0)})
        } else {
            json!({})
        };

        let (client, _, cache, _) = spot_client_with_order_endpoints(open, closed).await;
        cache_buy(&cache, INDEXED_LONG_ID, Some("O-INDEXED"));
        cache_buy(&cache, LONG_ID, None);

        let open_only = client
            .generate_order_status_reports(&bulk_command(true))
            .await
            .unwrap();
        assert_eq!(
            report_client_order_id(&open_only, "O-INDEXED"),
            Some(ClientOrderId::new(INDEXED_LONG_ID))
        );
        assert_eq!(report_client_order_id(&open_only, "O-OPEN"), None);

        let full = client
            .generate_order_status_reports(&bulk_command(false))
            .await
            .unwrap();
        assert_eq!(
            report_client_order_id(&full, "O-INDEXED"),
            Some(ClientOrderId::new(INDEXED_LONG_ID))
        );

        if has_closed_match {
            assert_eq!(report_client_order_id(&full, "O-OPEN"), None);
            assert_eq!(report_client_order_id(&full, "O-CLOSED"), None);

            let cmd = order_status_command(Some(LONG_ID), None);
            let error = client.generate_order_status_report(&cmd).await.unwrap_err();
            assert!(error.to_string().contains("Ambiguous"), "{error:#}");
        } else {
            assert_eq!(
                report_client_order_id(&full, "O-OPEN"),
                Some(ClientOrderId::new(LONG_ID))
            );
        }
    }

    #[rstest]
    #[case::start_after_earliest_match(Some(CREATED_SECS - 4), None, false)]
    #[case::start_on_earliest_match_second(Some(CREATED_SECS - 5), None, false)]
    #[case::end_bound_present(None, Some(CREATED_SECS + 100), false)]
    #[case::start_before_earliest_match(Some(CREATED_SECS - 6), None, true)]
    #[tokio::test]
    async fn test_spot_bounded_bulk_read_leaves_unindexed_id_empty_when_window_can_hide_match(
        #[case] start_secs: Option<u64>,
        #[case] end_secs: Option<u64>,
        #[case] expects_unindexed_name: bool,
    ) {
        let open = json!({
            "O-INDEXED": spot_order_row(INDEXED_SHORT_ID, "open", PLACED),
            "O-OPEN": spot_order_row(SHORT_ID, "open", PLACED),
        });
        let (client, _, cache, _) = spot_client_with_order_endpoints(open, json!({})).await;
        cache_buy(&cache, INDEXED_LONG_ID, Some("O-INDEXED"));
        cache_buy(&cache, LONG_ID, None);

        let mut cmd = bulk_command(false);
        cmd.start = start_secs.map(|s| UnixNanos::from(s * NANOSECONDS_IN_SECOND));
        cmd.end = end_secs.map(|s| UnixNanos::from(s * NANOSECONDS_IN_SECOND));
        let reports = client.generate_order_status_reports(&cmd).await.unwrap();

        assert_eq!(
            report_client_order_id(&reports, "O-INDEXED"),
            Some(ClientOrderId::new(INDEXED_LONG_ID))
        );
        assert_eq!(
            report_client_order_id(&reports, "O-OPEN"),
            expects_unindexed_name.then(|| ClientOrderId::new(LONG_ID))
        );
    }

    #[tokio::test]
    async fn test_spot_skipped_closed_row_leaves_unindexed_id_empty_and_keeps_indexed() {
        let open = json!({
            "O-INDEXED": spot_order_row(INDEXED_SHORT_ID, "open", PLACED),
            "O-OPEN": spot_order_row(SHORT_ID, "open", PLACED),
        });
        let mut unresolved = spot_order_row(SHORT_ID, "closed", PLACED);
        unresolved["descr"]["pair"] = json!("NOSUCHPAIR");

        let (client, _, cache, _) =
            spot_client_with_order_endpoints(open, json!({"O-UNRESOLVED": unresolved})).await;
        cache_buy(&cache, INDEXED_LONG_ID, Some("O-INDEXED"));
        cache_buy(&cache, LONG_ID, None);

        let bulk = client
            .generate_order_status_reports(&bulk_command(false))
            .await
            .unwrap();
        let mass = client.generate_mass_status(None).await.unwrap().unwrap();
        assert!(!mass.reports_complete());

        for (txid, expected) in [("O-INDEXED", Some(INDEXED_LONG_ID)), ("O-OPEN", None)] {
            let expected = expected.map(ClientOrderId::new);
            assert_eq!(report_client_order_id(&bulk, txid), expected);
            assert_eq!(
                mass.order_reports()[&VenueOrderId::from(txid)].client_order_id,
                expected
            );
        }
    }

    #[rstest]
    #[case::query_trades_partial_cancel(true, "0.40000000", Some("0.40000000"))]
    #[case::trades_history_fallback_partial_cancel(false, "0.40000000", Some("0.40000000"))]
    #[case::canceled_without_fills(false, "0.00000000", None)]
    #[case::incomplete_fills_deferred(true, "0.40000000", Some("0.20000000"))]
    #[tokio::test]
    async fn test_spot_query_order_closed_order_fill_handling(
        #[case] include_order_trades: bool,
        #[case] vol_exec: &str,
        #[case] trade_vol: Option<&str>,
    ) {
        let mut row = spot_order_row(SHORT_ID, "canceled", PLACED);
        row["vol"] = json!("1.00000000");
        row["vol_exec"] = json!(vol_exec);
        row["closetm"] = json!(PLACED + 2.0);

        if include_order_trades {
            row["trades"] = json!(["T-PART-1"]);
        }

        let (query_trades, trades_history) = match trade_vol {
            Some(vol) if include_order_trades => (
                json!({"T-PART-1": spot_trade_row("O-PARTIAL", vol, PLACED + 1.0)}),
                json!({}),
            ),
            Some(vol) => (
                json!({}),
                json!({
                    "T-OTHER": spot_trade_row("O-OTHER", "0.90000000", PLACED + 0.5),
                    "T-PART-1": spot_trade_row("O-PARTIAL", vol, PLACED + 1.0),
                }),
            ),
            None => (json!({}), json!({})),
        };

        let (client, mut rx, cache, requests) = spot_client_with_endpoints(
            json!({}),
            json!({"O-PARTIAL": row}),
            query_trades,
            trades_history,
        )
        .await;
        cache_buy(&cache, LONG_ID, None);
        client.query_order(query_command(LONG_ID, None)).unwrap();
        drain_tasks(&client).await;

        let recorded = requests.lock().await;

        match (vol_exec, trade_vol) {
            ("0.00000000", None) => {
                let ExecutionEvent::Report(ExecutionReport::Order(report)) = rx.try_recv().unwrap()
                else {
                    panic!("expected bare order status report for zero-fill cancel");
                };
                assert_eq!(report.order_status, OrderStatus::Canceled);
                assert!(report.filled_qty.is_zero());
                assert!(
                    recorded
                        .iter()
                        .all(|(ep, _)| ep != "QueryTrades" && ep != "TradesHistory")
                );
            }
            ("0.40000000", Some("0.40000000")) => {
                let ExecutionEvent::Report(ExecutionReport::OrderWithFills(report, fills)) =
                    rx.try_recv().unwrap()
                else {
                    panic!("expected order report with real fills");
                };
                assert_eq!(report.order_status, OrderStatus::Canceled);
                assert_eq!(report.filled_qty, Quantity::from("0.40000000"));
                assert_eq!(fills.len(), 1);
                assert_eq!(fills[0].trade_id, TradeId::new("T-PART-1"));
                assert_eq!(fills[0].last_qty, Quantity::from("0.40000000"));
                assert_eq!(fills[0].client_order_id, Some(ClientOrderId::new(LONG_ID)));

                if include_order_trades {
                    assert!(recorded.iter().any(|(ep, _)| ep == "QueryTrades"));
                    assert!(recorded.iter().all(|(ep, _)| ep != "TradesHistory"));
                } else {
                    assert!(recorded.iter().any(|(ep, _)| ep == "TradesHistory"));
                    assert!(recorded.iter().all(|(ep, _)| ep != "QueryTrades"));
                }
            }
            ("0.40000000", Some("0.20000000")) => {
                assert!(
                    matches!(
                        rx.try_recv(),
                        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
                    ),
                    "incomplete fills must defer rather than emit a bare order report"
                );
            }
            _ => unreachable!(),
        }
    }

    #[tokio::test]
    async fn test_spot_query_order_omitted_trades_and_closetm_does_not_cap_late_fill() {
        let mut row = spot_order_row(SHORT_ID, "expired", PLACED);
        row["vol"] = json!("1.00000000");
        row["vol_exec"] = json!("0.40000000");

        let trades_history = json!({
            "T-LATE-1": spot_trade_row("O-EXPIRED", "0.40000000", PLACED + 180.0),
        });
        let (client, mut rx, cache, requests) = spot_client_with_endpoints(
            json!({}),
            json!({"O-EXPIRED": row}),
            json!({}),
            trades_history,
        )
        .await;
        cache_buy(&cache, LONG_ID, None);
        client.query_order(query_command(LONG_ID, None)).unwrap();

        let event = recv_event(&mut rx).await;
        let ExecutionEvent::Report(ExecutionReport::OrderWithFills(report, fills)) = event else {
            panic!("expected OrderWithFills, received {event:?}");
        };
        assert_eq!(report.order_status, OrderStatus::Expired);
        assert_eq!(fills.len(), 1);
        assert_eq!(fills[0].trade_id, TradeId::new("T-LATE-1"));

        let recorded = requests.lock().await;
        let (_, trades_body) = recorded
            .iter()
            .find(|(ep, _)| ep == "TradesHistory")
            .unwrap();
        let fields: AHashMap<String, String> = serde_urlencoded::from_str(trades_body).unwrap();
        assert!(fields.contains_key("start"));
        assert!(!fields.contains_key("end"));
    }

    #[tokio::test]
    async fn test_spot_query_order_transitioning_open_to_closed_uses_closed_row_trades() {
        let mut open_row = spot_order_row(SHORT_ID, "open", PLACED);
        open_row["vol"] = json!("1.00000000");
        open_row["vol_exec"] = json!("0.40000000");
        open_row["trades"] = json!(["T-FIRST"]);

        let mut closed_row = spot_order_row(SHORT_ID, "closed", PLACED);
        closed_row["vol"] = json!("1.00000000");
        closed_row["vol_exec"] = json!("1.00000000");
        closed_row["trades"] = json!(["T-FIRST", "T-SECOND"]);

        let query_trades = json!({
            "T-FIRST": spot_trade_row("O-TRANSITION", "0.40000000", PLACED + 0.5),
            "T-SECOND": spot_trade_row("O-TRANSITION", "0.60000000", PLACED + 1.0),
        });
        let (client, mut rx, cache, _) = spot_client_with_endpoints(
            json!({"O-TRANSITION": open_row}),
            json!({"O-TRANSITION": closed_row}),
            query_trades,
            json!({}),
        )
        .await;
        cache_buy(&cache, LONG_ID, None);
        client.query_order(query_command(LONG_ID, None)).unwrap();

        let event = recv_event(&mut rx).await;
        let ExecutionEvent::Report(ExecutionReport::OrderWithFills(report, fills)) = event else {
            panic!("expected OrderWithFills, received {event:?}");
        };
        assert_eq!(report.order_status, OrderStatus::Filled);
        assert_eq!(fills.len(), 2);
        assert_eq!(fills[0].trade_id, TradeId::new("T-FIRST"));
        assert_eq!(fills[1].trade_id, TradeId::new("T-SECOND"));
    }

    #[tokio::test]
    async fn test_spot_reports_restore_full_client_order_id_in_bulk_and_mass_status() {
        let closed = json!({
            "O-INDEXED": spot_order_row(INDEXED_SHORT_ID, "closed", PLACED),
            "O-INFLIGHT": spot_order_row(SHORT_ID, "closed", PLACED),
            "O-OLDER": spot_order_row(SHORT_ID, "closed", PLACED - 100.0),
        });
        let (client, _, cache, _) = spot_client_with_order_endpoints(json!({}), closed).await;
        cache_buy(&cache, INDEXED_LONG_ID, Some("O-INDEXED"));
        cache_buy(&cache, LONG_ID, None);

        let bulk = client
            .generate_order_status_reports(&bulk_command(false))
            .await
            .unwrap();
        let mass = client.generate_mass_status(None).await.unwrap().unwrap();
        assert_eq!(bulk.len(), 3);
        assert_eq!(mass.order_reports().len(), 3);

        for (txid, expected) in [
            ("O-INDEXED", Some(INDEXED_LONG_ID)),
            ("O-INFLIGHT", Some(LONG_ID)),
            ("O-OLDER", None),
        ] {
            let expected = expected.map(ClientOrderId::new);
            assert_eq!(report_client_order_id(&bulk, txid), expected);
            assert_eq!(
                mass.order_reports()[&VenueOrderId::from(txid)].client_order_id,
                expected
            );
        }
    }

    #[tokio::test]
    async fn test_spot_order_matcher_uses_ts_submitted_for_delayed_submission() {
        let now_secs = 1_700_000_000_u64;
        let ts_init = UnixNanos::from((now_secs - 7_200) * 1_000_000_000);
        let ts_submitted = UnixNanos::from(now_secs * 1_000_000_000);
        let closed = json!({
            "O-DELAYED": spot_order_row(SHORT_ID, "closed", now_secs as f64),
            "O-OLD-PRE-SUBMIT": spot_order_row(SHORT_ID, "closed", (now_secs - 3_600) as f64),
        });
        let (client, _, cache, _) = spot_client_with_order_endpoints(json!({}), closed).await;

        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(InstrumentId::from("BTC/USDT.KRAKEN"))
            .client_order_id(ClientOrderId::new(LONG_ID))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.01000000"))
            .price(Price::from("50000.00"))
            .ts_init(ts_init)
            .build();
        let submitted = OrderSubmitted::new(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            AccountId::from("KRAKEN-001"),
            UUID4::new(),
            ts_submitted,
            ts_submitted,
            None,
        );
        order.apply(OrderEventAny::Submitted(submitted)).unwrap();
        cache
            .borrow_mut()
            .add_order(order, None, Some(ClientId::new("KRAKEN")), false)
            .unwrap();

        let reports = client
            .generate_order_status_reports(&bulk_command(false))
            .await
            .unwrap();
        assert_eq!(
            report_client_order_id(&reports, "O-DELAYED"),
            Some(ClientOrderId::new(LONG_ID))
        );
        assert_eq!(report_client_order_id(&reports, "O-OLD-PRE-SUBMIT"), None);
    }

    #[tokio::test]
    async fn test_spot_generate_order_status_report_uses_updated_cache_owner_when_bound_during_read()
     {
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let entered_srv = Arc::clone(&entered);
        let release_srv = Arc::clone(&release);
        let open = json!({"O-REAL": spot_order_row(SHORT_ID, "open", PLACED)});
        // Same timestamp as O-REAL so unindexed matching would fail as ambiguous
        let closed = json!({"O-OLD": spot_order_row(SHORT_ID, "canceled", PLACED)});

        let router = Router::new().route(
            "/0/private/{endpoint}",
            post(
                move |axum::extract::Path(endpoint): axum::extract::Path<String>, body: String| {
                    let entered = Arc::clone(&entered_srv);
                    let release = Arc::clone(&release_srv);
                    let open = open.clone();
                    let closed = closed.clone();
                    async move {
                        let result = match endpoint.as_str() {
                            "OpenOrders" => {
                                entered.notify_one();
                                release.notified().await;
                                json!({"open": open})
                            }
                            "ClosedOrders" if body.contains("ofs=0") => {
                                json!({"closed": closed, "count": closed.as_object().unwrap().len()})
                            }
                            "ClosedOrders" => json!({"closed": {}, "count": 0}),
                            _ => panic!("Unexpected endpoint {endpoint}"),
                        };
                        axum::Json(json!({"error": [], "result": result}))
                    }
                },
            ),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let cache = Rc::new(RefCell::new(Cache::default()));
        let core = ExecutionClientCore::new(
            TraderId::from("TRADER-001"),
            ClientId::from("KRAKEN"),
            *KRAKEN_VENUE,
            OmsType::Netting,
            AccountId::from("KRAKEN-001"),
            AccountType::Cash,
            None,
            Rc::clone(&cache),
        );
        let config = KrakenExecutionClientConfig {
            api_key: "test-key".into(),
            api_secret: "c2VjcmV0".into(),
            base_url: Some(format!("http://{addr}")),
            use_spot_position_reports: false,
            ..Default::default()
        };
        let client = KrakenSpotExecutionClient::new(core, config).unwrap();
        cache_test_spot_instrument(&client.http);
        cache_buy(&cache, LONG_ID, None);

        let cid = ClientOrderId::new(LONG_ID);
        let cmd = order_status_command(Some(LONG_ID), None);

        // Index the real venue order ID only while generate_order_status_report is suspended
        // inside its HTTP read, verifying the post-.await cache refresh resolves O-REAL over O-OLD.
        let (report, ()) = tokio::join!(client.generate_order_status_report(&cmd), async {
            entered.notified().await;
            cache
                .borrow_mut()
                .index_venue_order_id(&cid, &VenueOrderId::from("O-REAL"))
                .unwrap();
            release.notify_one();
        });

        let report = report.unwrap().unwrap();
        assert_eq!(report.venue_order_id, VenueOrderId::from("O-REAL"));
        assert_eq!(report.client_order_id, Some(cid));
    }

    #[tokio::test]
    async fn test_spot_order_matcher_uses_dispatch_open_and_closed_bindings_before_cache_updates() {
        // 1. Open dispatch binding (e.g. REST AddOrder linked before WS Accepted reached cache):
        // open-only read must keep client_order_id even with sibling echo O-OTHER.
        let open = json!({
            "O-REAL": spot_order_row(SHORT_ID, "open", PLACED),
            "O-OTHER": spot_order_row(SHORT_ID, "open", PLACED),
        });
        let (client, _, cache, _) = spot_client_with_order_endpoints(open, json!({})).await;
        cache_buy(&cache, LONG_ID, None);

        let cid = ClientOrderId::new(LONG_ID);
        client
            .ws_dispatch_state
            .cache_order_client_id("O-REAL", cid);

        let open_only = client
            .generate_order_status_reports(&bulk_command(true))
            .await
            .unwrap();
        assert_eq!(report_client_order_id(&open_only, "O-REAL"), Some(cid));
        assert_eq!(report_client_order_id(&open_only, "O-OTHER"), None);

        // 2. Closed dispatch binding (canceled on WS before cache applied event):
        // must not misattribute unrelated sibling O-OTHER to cid.
        let closed = json!({"O-OTHER": spot_order_row(SHORT_ID, "canceled", PLACED)});
        let (client2, _, cache2, _) = spot_client_with_order_endpoints(json!({}), closed).await;
        cache_buy(&cache2, LONG_ID, None);
        client2
            .ws_dispatch_state
            .cache_order_client_id("O-REAL", cid);
        client2.ws_dispatch_state.record_closed_order("O-REAL");

        let bulk2 = client2
            .generate_order_status_reports(&bulk_command(false))
            .await
            .unwrap();
        assert_eq!(report_client_order_id(&bulk2, "O-OTHER"), None);

        // 3. Replaced order after a prior fill clears filled_orders and still matches by cl_ord_id.
        let open3 = json!({"O-REPLACED": spot_order_row(SHORT_ID, "open", PLACED)});
        let (client3, _, cache3, _) = spot_client_with_order_endpoints(open3, json!({})).await;
        cache_buy(&cache3, LONG_ID, None);
        client3.ws_dispatch_state.insert_filled(cid);
        client3.ws_dispatch_state.record_pending_submission(cid);

        let bulk3 = client3
            .generate_order_status_reports(&bulk_command(false))
            .await
            .unwrap();
        assert_eq!(report_client_order_id(&bulk3, "O-REPLACED"), Some(cid));
    }

    #[tokio::test]
    async fn test_spot_order_matcher_skips_rejected_order_before_cache_applies_event() {
        let closed = json!({"O-OLD": spot_order_row(SHORT_ID, "closed", PLACED)});
        let (client, _, cache, _) = spot_client_with_order_endpoints(json!({}), closed).await;
        cache_buy(&cache, LONG_ID, None);

        let cid = ClientOrderId::new(LONG_ID);
        client.ws_dispatch_state.record_pending_submission(cid);
        assert!(
            client
                .ws_dispatch_state
                .reject_pending_submission(&cid, |_| {})
        );

        // Cache still shows the order as Submitted until the engine dequeues OrderRejected
        let bulk = client
            .generate_order_status_reports(&bulk_command(false))
            .await
            .unwrap();
        assert_eq!(report_client_order_id(&bulk, "O-OLD"), None);

        let err = client
            .generate_order_status_report(&order_status_command(Some(LONG_ID), None))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("No cached submission to verify"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn test_spot_order_matcher_preserves_pending_generation_for_other_inferred_order() {
        let open = json!({"O-B": spot_order_row(SHORT_ID, "open", PLACED)});
        let (client, _, cache, _) = spot_client_with_order_endpoints(open, json!({})).await;
        cache_buy(&cache, LONG_ID, None);

        let cid_b = ClientOrderId::new(LONG_ID);
        client.ws_dispatch_state.record_pending_submission(cid_b);
        let expected_gen = client
            .ws_dispatch_state
            .pending_submission_generation(&cid_b);
        assert!(expected_gen.is_some());

        let matcher = super::SpotOrderMatcher::for_query(
            &client.core,
            &client.ws_dispatch_state,
            &InstrumentId::from("BTC/USDT.KRAKEN"),
            Some(VenueOrderId::from("O-B")),
        );
        assert_eq!(matcher.pending_generation(cid_b), expected_gen);
    }

    #[tokio::test]
    async fn test_spot_order_matcher_excludes_superseded_and_foreign_local_dispatch_orders() {
        let cid = ClientOrderId::new(LONG_ID);

        // 1. After replace_spot_order, old closed V1 must neither hijack new C1 nor make new open
        // V2 ambiguous in bulk reads or single-order lookups.
        let open = json!({"O-V2": spot_order_row(SHORT_ID, "open", PLACED)});
        let closed = json!({"O-V1": spot_order_row(SHORT_ID, "canceled", PLACED)});
        let (client, _, cache, _) = spot_client_with_order_endpoints(open, closed.clone()).await;
        cache_buy(&cache, LONG_ID, None);
        client.ws_dispatch_state.cache_order_client_id("O-V1", cid);
        client.ws_dispatch_state.record_closed_order("O-V1");
        client.ws_dispatch_state.replace_spot_order(cid, || {
            client.ws_dispatch_state.record_pending_submission(cid);
        });

        let bulk = client
            .generate_order_status_reports(&bulk_command(false))
            .await
            .unwrap();
        assert_eq!(report_client_order_id(&bulk, "O-V1"), None);
        assert_eq!(report_client_order_id(&bulk, "O-V2"), Some(cid));

        let single = client
            .generate_order_status_report(&order_status_command(Some(LONG_ID), None))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(single.venue_order_id, VenueOrderId::from("O-V2"));
        assert_eq!(single.client_order_id, Some(cid));

        // 2. When V2 is not yet returned and only old closed V1 exists, new C1 must not match V1.
        let (client2, _, cache2, _) =
            spot_client_with_order_endpoints(json!({}), closed.clone()).await;
        cache_buy(&cache2, LONG_ID, None);
        client2.ws_dispatch_state.cache_order_client_id("O-V1", cid);
        client2.ws_dispatch_state.record_closed_order("O-V1");
        client2.ws_dispatch_state.replace_spot_order(cid, || {
            client2.ws_dispatch_state.record_pending_submission(cid);
        });

        let bulk2 = client2
            .generate_order_status_reports(&bulk_command(false))
            .await
            .unwrap();
        assert_eq!(report_client_order_id(&bulk2, "O-V1"), None);

        // 3. Purged prior order C1's closed V1 must not match sibling C2 sharing truncated cl_ord_id.
        let (client3, _, cache3, _) = spot_client_with_order_endpoints(json!({}), closed).await;
        let sibling_id = "STRAT-B-O26022700232100400";
        assert_eq!(
            super::truncate_cl_ord_id(&ClientOrderId::new(sibling_id)),
            SHORT_ID
        );
        cache_buy(&cache3, sibling_id, None);
        client3.ws_dispatch_state.cache_order_client_id("O-V1", cid);
        client3.ws_dispatch_state.record_closed_order("O-V1");
        client3
            .ws_dispatch_state
            .record_pending_submission(ClientOrderId::new(sibling_id));

        let bulk3 = client3
            .generate_order_status_reports(&bulk_command(false))
            .await
            .unwrap();
        assert_eq!(report_client_order_id(&bulk3, "O-V1"), None);
    }

    #[tokio::test]
    async fn test_spot_order_matcher_for_query_validates_dispatch_owner_against_cache() {
        let instrument_id = InstrumentId::from(TEST_INSTRUMENT_ID);
        let v1 = VenueOrderId::from("O-V1");
        let cid = ClientOrderId::new(LONG_ID);

        // 1. Locally closed order (Rejected without txid): for_query must not trust dispatch binding
        let (client, _, cache, _) = spot_client_with_order_endpoints(json!({}), json!({})).await;
        cache_closed_buy_without_txid(&cache, LONG_ID, OrderStatus::Rejected);
        client.ws_dispatch_state.cache_order_client_id("O-V1", cid);
        let matcher = super::SpotOrderMatcher::for_query(
            &client.core,
            &client.ws_dispatch_state,
            &instrument_id,
            Some(v1),
        );
        assert!(!matcher.is_known_owner(&v1, cid));

        // 2. Cached order already bound to a different venue_order_id (O-V2): must not bind O-V1
        let (client2, _, cache2, _) = spot_client_with_order_endpoints(json!({}), json!({})).await;
        cache_buy(&cache2, LONG_ID, Some("O-V2"));
        client2.ws_dispatch_state.cache_order_client_id("O-V1", cid);
        let matcher2 = super::SpotOrderMatcher::for_query(
            &client2.core,
            &client2.ws_dispatch_state,
            &instrument_id,
            Some(v1),
        );
        assert!(!matcher2.is_known_owner(&v1, cid));

        // 3. Purged / missing cached order: must not bind O-V1
        let (client3, _, _, _) = spot_client_with_order_endpoints(json!({}), json!({})).await;
        client3.ws_dispatch_state.cache_order_client_id("O-V1", cid);
        let matcher3 = super::SpotOrderMatcher::for_query(
            &client3.core,
            &client3.ws_dispatch_state,
            &instrument_id,
            Some(v1),
        );
        assert!(!matcher3.is_known_owner(&v1, cid));
    }
}
