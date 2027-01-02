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
use indexmap::IndexMap;
use jiff::Timestamp;
use nautilus_common::{
    cache::InstrumentLookupError,
    clients::ExecutionClient,
    live::runner::get_exec_event_sender,
    messages::execution::{
        BatchCancelOrders, CancelAllOrders, CancelOrder, GenerateFillReports,
        GenerateOrderStatusReport, GenerateOrderStatusReports, GeneratePositionStatusReports,
        ModifyOrder, QueryAccount, QueryOrder, SubmitOrder, SubmitOrderList,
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
        AccountType, OmsType, OrderSide, OrderType, PositionSide, TimeInForce, TrailingOffsetType,
        TriggerType,
    },
    events::{OrderDeniedReason, OrderEventAny},
    identifiers::{
        AccountId, ClientId, ClientOrderId, InstrumentId, StrategyId, TradeId, Venue, VenueOrderId,
    },
    instruments::{Instrument, InstrumentAny, tokenized_asset::TokenizedAsset},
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
        consts::{
            KRAKEN_PAIR_DECIMALS_KEY, KRAKEN_QTY_DECIMALS_KEY, KRAKEN_SPOT_POST_ONLY_ERROR,
            KRAKEN_VENUE, KRAKEN_WS_PRICE_TS_KEY, KRAKEN_WS_QTY_TS_KEY,
        },
        enums::{KrakenOrderSide, KrakenOrderType, KrakenSpotTrigger, KrakenTimeInForce},
        order_params::{
            build_add_order_params_with_prices, build_amend_order_params_with_prices,
            build_cancel_order_params, compute_ws_time_in_force, format_expire_time,
            trailing_stop_prices, validate_and_scale_order_price,
        },
        parse::truncate_cl_ord_id,
    },
    config::KrakenExecutionClientConfig,
    http::{
        KrakenSpotCancelOrderBatchParams, KrakenSpotCancelOrderParamsBuilder, KrakenSpotHttpClient,
        spot::{client::KRAKEN_SPOT_DEFAULT_RATE_LIMIT_PER_SECOND, models::SpotBatchOrderResponse},
    },
    websocket::{
        dispatch::{
            self, OrderIdentity, StartupReadFill, WsDispatchState,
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
                match order.venue_order_id() {
                    Some(venue_order_id) => {
                        self.ws_dispatch_state
                            .cache_order_client_id(venue_order_id.as_str(), client_order_id);
                        self.ws_dispatch_state.mark_restored_order(client_order_id);
                    }
                    None => self
                        .ws_dispatch_state
                        .record_pending_submission(client_order_id),
                }

                continue;
            }

            self.ws_dispatch_state.restore_order(&order);
        }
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

        let (ws_price, ws_trigger_price, prices_validated) = match self.validate_order_prices(
            order.instrument_id(),
            order.price(),
            order.trigger_price(),
        ) {
            Ok((price, trigger)) => (price, trigger, true),
            Err(OrderPriceValidationError::InvalidPrice(reason)) => {
                self.emitter
                    .emit_order_denied(order, &reason, Some(command.command_id));
                return;
            }
            Err(OrderPriceValidationError::MissingInstrument(_)) => {
                // Never submit unvalidated prices over WebSocket; fall through to the REST path
                // where missing instrument lookup fails locally with OrderRejected and no request.
                (order.price(), order.trigger_price(), false)
            }
        };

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
        if prices_validated && use_ws_trade && self.ws.is_active() && !order.is_quote_quantity() {
            match self.submit_via_ws(command, order, ws_price, ws_trigger_price, leverage) {
                Ok(()) => return,
                Err(e) => log::warn!("Kraken WS submit_order fallback to REST: {e}"),
            }
        }

        self.submit_via_rest(order, command.command_id, task_name, leverage);
    }

    fn resolve_instrument_for_order(&self, instrument_id: InstrumentId) -> Option<InstrumentAny> {
        let local = self.instruments.load().get(&instrument_id).cloned();
        let http = self
            .http
            .get_cached_instrument(&instrument_id.symbol.inner());
        let shared = self.core.cache().instrument(&instrument_id).cloned();

        let mut synced = false;

        for candidate in [&http, &shared].into_iter().flatten() {
            if local
                .as_ref()
                .is_none_or(|prev| instrument_advances(prev, candidate))
                || http
                    .as_ref()
                    .is_none_or(|prev| instrument_advances(prev, candidate))
            {
                Self::apply_instrument(&self.http, &self.instruments, candidate);
                synced = true;
            }
        }

        if synced {
            return self
                .instruments
                .load()
                .get(&instrument_id)
                .cloned()
                .or_else(|| {
                    self.http
                        .get_cached_instrument(&instrument_id.symbol.inner())
                });
        }

        local.or(http).or(shared)
    }

    fn validate_order_prices(
        &self,
        instrument_id: InstrumentId,
        price: Option<Price>,
        trigger_price: Option<Price>,
    ) -> Result<(Option<Price>, Option<Price>), OrderPriceValidationError> {
        if price.is_none() && trigger_price.is_none() {
            return Ok((None, None));
        }

        let Some(instrument) = self.resolve_instrument_for_order(instrument_id) else {
            return Err(OrderPriceValidationError::MissingInstrument(instrument_id));
        };

        let wire_price = price
            .map(|p| {
                validate_and_scale_order_price(&instrument, p, "price")
                    .map(|(_, wire)| wire)
                    .map_err(OrderPriceValidationError::InvalidPrice)
            })
            .transpose()?;
        let wire_trigger_price = trigger_price
            .map(|tp| {
                validate_and_scale_order_price(&instrument, tp, "trigger_price")
                    .map(|(_, wire)| wire)
                    .map_err(OrderPriceValidationError::InvalidPrice)
            })
            .transpose()?;

        Ok((wire_price, wire_trigger_price))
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
                        dispatch_state.cleanup_terminal(&client_order_id);
                        emitter.emit_order_rejected_event(
                            strategy_id,
                            instrument_id,
                            client_order_id,
                            &error_msg,
                            ts_event,
                            due_post_only,
                            Some(command_id),
                        );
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
        price: Option<Price>,
        trigger_price: Option<Price>,
        leverage: Option<u16>,
    ) -> anyhow::Result<()> {
        self.submit_via_ws_order(
            command.command_id,
            command.instrument_id,
            command.client_order_id,
            order,
            price,
            trigger_price,
            leverage,
        )
    }

    #[expect(clippy::too_many_arguments)]
    fn submit_via_ws_order(
        &self,
        command_id: UUID4,
        instrument_id: InstrumentId,
        client_order_id: ClientOrderId,
        order: &OrderAny,
        price: Option<Price>,
        trigger_price: Option<Price>,
        leverage: Option<u16>,
    ) -> anyhow::Result<()> {
        let token = self
            .ws
            .auth_token_blocking()
            .ok_or_else(|| anyhow::anyhow!("missing WS auth token"))?;

        let params = build_add_order_params_with_prices(
            instrument_id,
            order,
            price,
            trigger_price,
            token,
            leverage,
        )?;

        let identity = PendingRequest {
            operation: PendingOperation::Submit,
            command_id: Some(command_id),
            client_order_ids: vec![client_order_id],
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
        let (cmd, rest_only) = match self.prepare_amend(cmd) {
            Ok(prepared) => prepared,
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

        let (ws_price, ws_trigger_price, prices_validated) =
            match self.validate_order_prices(cmd.instrument_id, cmd.price, cmd.trigger_price) {
                Ok((price, trigger)) => (price, trigger, true),
                Err(OrderPriceValidationError::InvalidPrice(reason)) => {
                    log::warn!("{reason}: client_order_id={}", cmd.client_order_id);
                    self.emitter.emit_order_modify_denied_event(
                        cmd.strategy_id,
                        cmd.instrument_id,
                        cmd.client_order_id,
                        cmd.venue_order_id,
                        &reason,
                        self.clock.get_time_ns(),
                        Some(cmd.command_id),
                    );
                    return;
                }
                Err(OrderPriceValidationError::MissingInstrument(_)) => {
                    (cmd.price, cmd.trigger_price, false)
                }
            };

        let use_ws_trade =
            !rest_only && resolve_use_ws_trade(cmd.params.as_ref(), self.config.use_ws_trade);
        if prices_validated && use_ws_trade && self.ws.is_active() {
            match self.amend_via_ws(&cmd, ws_price, ws_trigger_price) {
                Ok(()) => return,
                Err(e) => log::warn!("Kraken WS amend_order fallback to REST: {e}"),
            }
        }

        self.amend_via_rest(&cmd);
    }

    // Returns the amend to send for `cmd` and whether it must go over REST, or the reason to deny it.
    fn prepare_amend<'a>(
        &self,
        cmd: &'a ModifyOrder,
    ) -> Result<(Cow<'a, ModifyOrder>, bool), &'static str> {
        let mut cmd = Cow::Borrowed(cmd);
        if cmd.price.is_none() && cmd.trigger_price.is_none() {
            return Ok((cmd, false));
        }

        let cache = self.core.cache();
        let order = cache.order(&cmd.client_order_id);
        let venue_order_id = cmd
            .venue_order_id
            .or_else(|| order.as_ref().and_then(|order| order.venue_order_id()));
        let venue_type =
            venue_order_id.and_then(|id| self.ws_dispatch_state.venue_order_type(id.as_str()));
        let order = order.filter(|order| order.venue_order_id() == venue_order_id);
        let kind = trail_kind(order.as_deref(), venue_type);

        // Reconciliation can hold a trailing-stop-limit, as a stop-limit, only once it triggers and its
        // limit is an absolute price, which a WebSocket amend would still read as an offset
        let is_rebuilt = order
            .as_ref()
            .is_some_and(|order| order.order_type() == OrderType::StopLimit);

        let rest_only = cmd.price.is_some()
            && match kind {
                TrailKind::Fixed => false,
                TrailKind::Trailing => is_rebuilt,
                TrailKind::Unknown => true,
            };

        if kind == TrailKind::Trailing
            && !rest_only
            && let Some(price) = cmd.price
        {
            if order.as_ref().and_then(|order| order.price()) != Some(price) {
                return Err("Moving the limit of a Kraken Spot trailing stop is not supported");
            }

            if cmd.quantity.is_none() && cmd.trigger_price.is_none() {
                return Err("Kraken Spot amend has nothing to change: the limit is unchanged");
            }

            cmd.to_mut().price = None;
        }

        let Some(trigger) = cmd.trigger_price else {
            return Ok((cmd, rest_only));
        };

        if kind == TrailKind::Fixed {
            // A shortened client ID can identify an older order while submission is in flight
            let venue_order_id = venue_order_id
                .ok_or("Cannot amend the trigger without a Kraken Spot venue order ID")?;

            if cmd.venue_order_id.is_none() {
                cmd.to_mut().venue_order_id = Some(venue_order_id);
            }

            return Ok((cmd, rest_only));
        }

        let current_trigger = order.and_then(|order| order.trigger_price());
        if current_trigger == Some(trigger) {
            if cmd.quantity.is_none() && cmd.price.is_none() {
                return Err("Kraken Spot amend has nothing to change: the trigger is unchanged");
            }

            cmd.to_mut().trigger_price = None;
            return Ok((cmd, rest_only));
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

    fn amend_via_ws(
        &self,
        cmd: &ModifyOrder,
        price: Option<Price>,
        trigger_price: Option<Price>,
    ) -> anyhow::Result<()> {
        let token = self
            .ws
            .auth_token_blocking()
            .ok_or_else(|| anyhow::anyhow!("missing WS auth token"))?;

        let params = build_amend_order_params_with_prices(cmd, price, trigger_price, token);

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
            | KrakenSpotWsMessage::Instrument { .. }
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
                        dispatch_state.cleanup_terminal(&client_order_id);
                        emitter.emit_order_rejected_event(
                            strategy_id,
                            instrument_id,
                            client_order_id,
                            &format!("submit_order_list batch item rejected: {reason}"),
                            ts_event,
                            due_post_only,
                            Some(command_id),
                        );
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
        orders: &[(OrderAny, Option<Price>, Option<Price>)],
        command_id: UUID4,
        leverage: Option<u16>,
    ) -> anyhow::Result<()> {
        let token = self
            .ws
            .auth_token_blocking()
            .ok_or_else(|| anyhow::anyhow!("missing WS auth token"))?;

        let (first, _, _) = orders
            .first()
            .ok_or_else(|| anyhow::anyhow!("batch_add requires at least one order"))?;
        let symbol = first.instrument_id().symbol.inner().to_string();

        let mut batch_orders = Vec::with_capacity(orders.len());
        let mut client_order_ids = Vec::with_capacity(orders.len());

        for (order, price, trigger_price) in orders {
            batch_orders.push(build_batch_order(order, *price, *trigger_price, leverage)?);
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
    price: Option<Price>,
    trigger_price: Option<Price>,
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

    if is_limit_order && price.is_none() {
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

        trigger_price.map(|tp| KrakenWsTriggerParams {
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
        limit_price: price.map(|p| p.as_decimal()),
        cl_ord_id: Some(truncate_cl_ord_id(&order.client_order_id())),
        time_in_force: ws_tif,
        expire_time,
        post_only: order.is_post_only().then_some(true),
        reduce_only: order.is_reduce_only().then_some(true),
        leverage,
        trigger,
    })
}

#[derive(Debug, PartialEq, Eq)]
enum OrderPriceValidationError {
    InvalidPrice(String),
    MissingInstrument(InstrumentId),
}

fn ws_price_ts(asset: &TokenizedAsset) -> Option<u64> {
    asset
        .info
        .as_ref()
        .and_then(|info| info.get(KRAKEN_WS_PRICE_TS_KEY))
        .and_then(serde_json::Value::as_u64)
}

fn ws_qty_ts(asset: &TokenizedAsset) -> Option<u64> {
    asset
        .info
        .as_ref()
        .and_then(|info| info.get(KRAKEN_WS_QTY_TS_KEY))
        .and_then(serde_json::Value::as_u64)
}

fn instrument_advances(previous: &InstrumentAny, incoming: &InstrumentAny) -> bool {
    if previous.ts_init() < incoming.ts_init() {
        return true;
    }

    if let (InstrumentAny::TokenizedAsset(prev), InstrumentAny::TokenizedAsset(next)) =
        (previous, incoming)
    {
        return ws_price_ts(next) > ws_price_ts(prev) || ws_qty_ts(next) > ws_qty_ts(prev);
    }

    false
}

/// Merges only the WebSocket-confirmed fields from `source` whose WS timestamp is newer than
/// `target`'s onto `target`, keeping `target`'s REST order tick and unconfirmed fields intact.
fn preserve_tokenized_ws_precision(target: &mut TokenizedAsset, source: &TokenizedAsset) {
    let apply_price = ws_price_ts(source) > ws_price_ts(target);
    let apply_qty = ws_qty_ts(source) > ws_qty_ts(target);

    if !apply_price && !apply_qty {
        return;
    }

    let mut info: IndexMap<String, serde_json::Value> = target
        .info
        .iter()
        .flat_map(Params::borrowed_entries)
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    if apply_price && let Some(price_ts) = ws_price_ts(source) {
        let ws_display_scale = source
            .info
            .as_ref()
            .and_then(|m| m.get(KRAKEN_PAIR_DECIMALS_KEY))
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| u8::try_from(v).ok())
            .unwrap_or(source.price_precision);
        let rest_tick = target.price_increment.as_decimal().normalize();
        let rest_tick_precision = u8::try_from(rest_tick.scale()).unwrap_or(target.price_precision);
        let merged_price_precision = ws_display_scale.max(rest_tick_precision);

        if let Ok(price_increment) = Price::from_decimal_dp(rest_tick, merged_price_precision) {
            target.price_precision = merged_price_precision;
            target.price_increment = price_increment;

            if ws_display_scale == target.price_precision {
                info.shift_remove(KRAKEN_PAIR_DECIMALS_KEY);
            } else {
                info.insert(
                    KRAKEN_PAIR_DECIMALS_KEY.to_string(),
                    serde_json::Value::from(u64::from(ws_display_scale)),
                );
            }

            info.insert(
                KRAKEN_WS_PRICE_TS_KEY.to_string(),
                serde_json::Value::from(price_ts),
            );
            target.ts_event = target.ts_event.max(UnixNanos::from(price_ts));
        }
    }

    if apply_qty && let Some(qty_ts) = ws_qty_ts(source) {
        let ws_qty_scale = source
            .info
            .as_ref()
            .and_then(|m| m.get(KRAKEN_QTY_DECIMALS_KEY))
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| u8::try_from(v).ok())
            .unwrap_or(source.size_precision);
        let ws_size_inc = source.size_increment.as_decimal().normalize();
        let ws_inc_scale = u8::try_from(ws_size_inc.scale()).unwrap_or(ws_qty_scale);
        let merged_size_precision = target.size_precision.max(ws_qty_scale).max(ws_inc_scale);

        if let Ok(size_increment) = Quantity::from_decimal_dp(ws_size_inc, merged_size_precision) {
            target.size_precision = merged_size_precision;
            target.size_increment = size_increment;

            if ws_qty_scale == target.size_precision {
                info.shift_remove(KRAKEN_QTY_DECIMALS_KEY);
            } else {
                info.insert(
                    KRAKEN_QTY_DECIMALS_KEY.to_string(),
                    serde_json::Value::from(u64::from(ws_qty_scale)),
                );
            }

            info.insert(
                KRAKEN_WS_QTY_TS_KEY.to_string(),
                serde_json::Value::from(qty_ts),
            );
            target.ts_event = target.ts_event.max(UnixNanos::from(qty_ts));
        }
    }

    target.info = if info.is_empty() {
        None
    } else {
        Some(Params::new(info))
    };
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
                Self::apply_instrument(&http, &instruments, instrument);
            }),
        ));
    }

    fn apply_instrument(
        http: &KrakenSpotHttpClient,
        instruments: &AtomicMap<InstrumentId, InstrumentAny>,
        instrument: &InstrumentAny,
    ) {
        let id = instrument.id();
        if id.venue != *KRAKEN_VENUE
            || !matches!(
                instrument,
                InstrumentAny::CurrencyPair(_) | InstrumentAny::TokenizedAsset(_)
            )
        {
            return;
        }

        let previous = instruments.load().get(&id).cloned();
        let merged = match (previous, instrument) {
            (None, incoming) => incoming.clone(),
            (Some(prev), incoming) if prev.ts_init() <= incoming.ts_init() => {
                let mut next = incoming.clone();

                if let (
                    InstrumentAny::TokenizedAsset(prev_asset),
                    InstrumentAny::TokenizedAsset(next_asset),
                ) = (&prev, &mut next)
                {
                    preserve_tokenized_ws_precision(next_asset, prev_asset);
                }

                next
            }
            (
                Some(InstrumentAny::TokenizedAsset(mut prev_asset)),
                InstrumentAny::TokenizedAsset(incoming_asset),
            ) if ws_price_ts(incoming_asset) > ws_price_ts(&prev_asset)
                || ws_qty_ts(incoming_asset) > ws_qty_ts(&prev_asset) =>
            {
                // Keep execution's newer REST order tick/metadata while adopting newer
                // WebSocket-confirmed price or quantity precision fields independently.
                preserve_tokenized_ws_precision(&mut prev_asset, incoming_asset);
                InstrumentAny::TokenizedAsset(prev_asset)
            }
            _ => return,
        };

        http.cache_instrument(merged.clone());
        instruments.insert(id, merged);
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
        Self::apply_instrument(&self.http, &self.instruments, &instrument);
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
            let cache_tokenized: AHashMap<InstrumentId, TokenizedAsset> = {
                let cache = self.core.cache();
                snapshot
                    .instruments
                    .iter()
                    .filter_map(|instrument| {
                        let id = instrument.id();
                        match cache.instrument(&id).cloned()? {
                            InstrumentAny::TokenizedAsset(asset)
                                if ws_price_ts(&asset).is_some() || ws_qty_ts(&asset).is_some() =>
                            {
                                Some((id, asset))
                            }
                            _ => None,
                        }
                    })
                    .collect()
            };

            let mut accepted = Vec::new();
            self.instruments.rcu(|m| {
                accepted.clear();

                for instrument in &snapshot.instruments {
                    let id = instrument.id();
                    if m.get(&id)
                        .is_none_or(|cached| cached.ts_init() <= instrument.ts_init())
                    {
                        let mut next = instrument.clone();

                        if let InstrumentAny::TokenizedAsset(ref mut asset) = next {
                            if let Some(InstrumentAny::TokenizedAsset(existing)) = m.get(&id) {
                                preserve_tokenized_ws_precision(asset, existing);
                            }

                            if let Some(ws_confirmed) = cache_tokenized.get(&id) {
                                preserve_tokenized_ws_precision(asset, ws_confirmed);
                            }
                        }

                        m.insert(id, next.clone());
                        accepted.push(next);
                    } else if let (
                        Some(InstrumentAny::TokenizedAsset(existing)),
                        Some(ws_confirmed),
                    ) = (m.get(&id), cache_tokenized.get(&id))
                        && (ws_price_ts(ws_confirmed) > ws_price_ts(existing)
                            || ws_qty_ts(ws_confirmed) > ws_qty_ts(existing))
                    {
                        let mut next_asset = existing.clone();
                        preserve_tokenized_ws_precision(&mut next_asset, ws_confirmed);
                        let next = InstrumentAny::TokenizedAsset(next_asset);
                        m.insert(id, next.clone());
                        accepted.push(next);
                    }
                }
            });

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
        // Scoped to the command's instrument, so an unresolvable open order on another pair is out
        // of scope for this lookup rather than failing it.
        let read = self
            .http
            .request_order_status_reports_checked(account_id, cmd.instrument_id, None, None, false)
            .await?;
        self.ws_dispatch_state
            .record_order_report_types(&read.open_order_types, &read.reports);
        let (reports, coverage) = (read.reports, read.coverage);

        // Match by venue_order_id or client_order_id (comparing truncated form
        // since Kraken stores the truncated cl_ord_id for long IDs)
        let matched = reports.into_iter().find(|r| {
            cmd.venue_order_id
                .is_some_and(|id| r.venue_order_id.as_str() == id.as_str())
                || cmd.client_order_id.is_some_and(|id| {
                    r.client_order_id
                        .as_ref()
                        .is_some_and(|r_id| r_id.as_str() == truncate_cl_ord_id(&id))
                })
        });

        if matched.is_some() {
            self.reconcile_dispatch_closes(matched.as_slice());
            return Ok(matched);
        }

        // Absence answers that the venue has no such order, so it needs a read that rules the
        // order out; otherwise reconciliation defers.
        let cached = cached_order_for_status_command(&self.core.cache(), cmd);
        let venue_order_id = cmd
            .venue_order_id
            .or_else(|| cached.as_ref().and_then(|order| order.venue_order_id()));

        absent_unless_unread(
            &coverage,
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
        let read = self
            .http
            .request_order_status_reports_checked(
                account_id,
                cmd.instrument_id,
                start,
                end,
                cmd.open_only,
            )
            .await?;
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
        let read = self
            .http
            .request_order_status_reports_checked(account_id, None, start, None, false)
            .await?;
        let (order_reports, orders_coverage) = (read.reports, read.coverage);
        self.ws_dispatch_state.align_restored_orders(&order_reports);
        self.ws_dispatch_state
            .record_order_report_types(&read.open_order_types, &order_reports);
        self.reconcile_dispatch_closes(&order_reports);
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

        let venue_order_id = cmd
            .venue_order_id
            .context("venue_order_id required for query_order")?;
        let account_id = self.core.account_id;
        let instrument_id = cmd.instrument_id;
        let http = self.http.clone();
        let emitter = self.emitter.clone();
        let ws_dispatch_state = Arc::clone(&self.ws_dispatch_state);

        self.spawn_task("query_order", async move {
            // Scoped to the queried instrument, so an unresolvable open order on another pair is
            // out of scope for this lookup rather than failing it.
            let read = http
                .request_order_status_reports_checked(
                    account_id,
                    Some(instrument_id),
                    None,
                    None,
                    true,
                )
                .await
                .context("Failed to query order")?;

            ws_dispatch_state.record_order_report_types(&read.open_order_types, &read.reports);

            match read
                .reports
                .into_iter()
                .find(|r| r.venue_order_id == venue_order_id)
            {
                Some(report) => emitter.send_order_status_report(report),
                None => log::warn!(
                    "No open order {venue_order_id} found for {instrument_id}; no report emitted"
                ),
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
        let mut validated_orders = Vec::with_capacity(orders.len());
        let mut missing_instrument_tuples = Vec::new();
        let mut missing_instrument_meta = Vec::new();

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

            let (ws_price, ws_trigger_price, prices_validated) = match self.validate_order_prices(
                order.instrument_id(),
                order.price(),
                order.trigger_price(),
            ) {
                Ok((price, trigger)) => (price, trigger, true),
                Err(OrderPriceValidationError::InvalidPrice(reason)) => {
                    self.emitter
                        .emit_order_denied(order, &reason, Some(cmd.command_id));
                    continue;
                }
                Err(OrderPriceValidationError::MissingInstrument(_)) => {
                    (order.price(), order.trigger_price(), false)
                }
            };

            let client_order_id = order.client_order_id();
            let kraken_cl_ord_id = truncate_cl_ord_id(&client_order_id);

            self.register_order_identity(order);
            self.emitter
                .emit_order_submitted(order, Some(cmd.command_id));

            if kraken_cl_ord_id != client_order_id.as_str() {
                self.truncated_id_map
                    .insert(kraken_cl_ord_id, client_order_id);
            }

            let tuple = (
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
            );
            let meta = (order.strategy_id(), order.instrument_id(), client_order_id);

            order_tuples.push(tuple);
            order_meta.push(meta);

            if prices_validated {
                validated_orders.push((order.clone(), ws_price, ws_trigger_price));
            } else {
                missing_instrument_tuples.push(tuple);
                missing_instrument_meta.push(meta);
            }
        }

        if order_tuples.is_empty() {
            return Ok(());
        }

        let use_ws_trade = resolve_use_ws_trade(cmd.params.as_ref(), self.config.use_ws_trade);

        if use_ws_trade && self.ws.is_active() && !validated_orders.is_empty() {
            if (2..=15).contains(&validated_orders.len()) {
                let any_quote_qty = validated_orders
                    .iter()
                    .any(|(o, _, _)| o.is_quote_quantity());
                let symbols_match = validated_orders
                    .windows(2)
                    .all(|w| w[0].0.instrument_id() == w[1].0.instrument_id());

                if any_quote_qty {
                    log::debug!(
                        "Kraken WS batch_add does not support quote-quantity orders, falling back to REST for order_list_id={}",
                        cmd.order_list.id,
                    );
                } else if symbols_match {
                    match self.batch_add_via_ws(&validated_orders, cmd.command_id, leverage) {
                        Ok(()) => {
                            if !missing_instrument_tuples.is_empty() {
                                self.batch_add_via_rest(
                                    missing_instrument_tuples,
                                    missing_instrument_meta,
                                    cmd.command_id,
                                );
                            }

                            return Ok(());
                        }
                        Err(e) => log::warn!("Kraken WS batch_add fallback to REST: {e}"),
                    }
                } else {
                    log::debug!(
                        "Kraken WS batch_add requires single shared symbol, falling back to REST for order_list_id={}",
                        cmd.order_list.id,
                    );
                }
            } else if validated_orders.len() == 1 && !missing_instrument_tuples.is_empty() {
                let (order, ws_price, ws_trigger_price) = &validated_orders[0];
                if !order.is_quote_quantity() {
                    match self.submit_via_ws_order(
                        cmd.command_id,
                        order.instrument_id(),
                        order.client_order_id(),
                        order,
                        *ws_price,
                        *ws_trigger_price,
                        leverage,
                    ) {
                        Ok(()) => {
                            self.batch_add_via_rest(
                                missing_instrument_tuples,
                                missing_instrument_meta,
                                cmd.command_id,
                            );
                            return Ok(());
                        }
                        Err(e) => log::warn!("Kraken WS submit_order fallback to REST: {e}"),
                    }
                }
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

    let is_trailing = matches!(
        order_type,
        OrderType::TrailingStopMarket | OrderType::TrailingStopLimit
    );

    if is_trailing
        && let Some(offset_type) = order.trailing_offset_type()
        && offset_type != TrailingOffsetType::Price
    {
        return Err(format!(
            "Kraken Spot only supports Price trailing offset type: received {offset_type:?}"
        ));
    }

    if order.activation_price().is_some() {
        return Err(
            "Kraken Spot trailing stops trail from submission and do not support an activation price"
                .to_string(),
        );
    }

    if is_trailing {
        trailing_stop_prices(
            order.order_side(),
            order.price(),
            order.trigger_price(),
            order.trailing_offset(),
            order.limit_offset(),
        )
        .map_err(|e| e.to_string())?;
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
    };

    use ahash::AHashMap;
    use axum::{Router, http::StatusCode, routing::post};
    use nautilus_common::{
        cache::{Cache, InstrumentLookupError},
        clock::VirtualClock,
        factories::ExecutionClientFactory,
        live::sender::EventSender,
        messages::{ExecutionEvent, execution::CancelOrder},
    };
    use nautilus_core::{AtomicMap, Params, UUID4, UnixNanos, time::get_atomic_clock_realtime};
    use nautilus_live::ExecutionEventEmitter;
    use nautilus_model::{
        enums::{LiquiditySide, OrderSide, OrderStatus, OrderType, TimeInForce},
        identifiers::{
            AccountId, ClientOrderId, InstrumentId, StrategyId, Symbol, TradeId, TraderId,
            VenueOrderId,
        },
        instruments::{CurrencyPair, InstrumentAny},
        reports::{FillReport, OrderStatusReport},
        types::{Currency, Money, Price, Quantity},
    };
    use rstest::rstest;
    use serde_json::json;

    use super::{
        AccountType, ClientId, CommandFailure, ExecutionClientCore, KrakenSpotExecutionClient,
        OmsType, StartupReadFill, batch_cancel_item_for_spot, cancel_order_for_spot,
        handle_cancel_failure, resolve_leverage, resolve_use_ws_trade, with_startup_read_fills,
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

    #[rstest]
    fn test_preserve_tokenized_ws_precision_keeps_ws_scales_over_rest_defaults() {
        use indexmap::IndexMap;
        use nautilus_model::{
            enums::{AssetClass, CurrencyType},
            identifiers::Symbol,
            instruments::tokenized_asset::TokenizedAsset,
            types::Currency,
        };

        use super::{
            KRAKEN_QTY_DECIMALS_KEY, KRAKEN_WS_PRICE_TS_KEY, KRAKEN_WS_QTY_TS_KEY,
            preserve_tokenized_ws_precision, ws_price_ts, ws_qty_ts,
        };

        let spyx = Currency::new("SPYx", 8, 0, "SPYx", CurrencyType::Crypto);

        let mut rest = TokenizedAsset::builder()
            .instrument_id(InstrumentId::from("SPYx/USD.KRAKEN"))
            .raw_symbol(Symbol::new("SPYxUSD"))
            .asset_class(AssetClass::Equity)
            .base_currency(spyx)
            .quote_currency(Currency::USD())
            .price_precision(2)
            .size_precision(8)
            .price_increment(Price::from("0.01"))
            .size_increment(Quantity::from("0.00000001"))
            .ts_event(UnixNanos::new(200))
            .ts_init(UnixNanos::new(200))
            .build()
            .unwrap();

        let mut ws_info = IndexMap::new();
        ws_info.insert(KRAKEN_QTY_DECIMALS_KEY.to_string(), serde_json::json!(6));
        ws_info.insert(KRAKEN_WS_PRICE_TS_KEY.to_string(), serde_json::json!(100));
        ws_info.insert(KRAKEN_WS_QTY_TS_KEY.to_string(), serde_json::json!(100));
        let ws_confirmed = TokenizedAsset::builder()
            .instrument_id(InstrumentId::from("SPYx/USD.KRAKEN"))
            .raw_symbol(Symbol::new("SPYxUSD"))
            .asset_class(AssetClass::Equity)
            .base_currency(spyx)
            .quote_currency(Currency::USD())
            .price_precision(5)
            .size_precision(8)
            .price_increment(Price::from("0.01000"))
            .size_increment(Quantity::from("0.00000100"))
            .info(Params::new(ws_info))
            .ts_event(UnixNanos::new(100))
            .ts_init(UnixNanos::new(100))
            .build()
            .unwrap();

        assert_eq!(ws_price_ts(&ws_confirmed), Some(100));
        assert_eq!(ws_qty_ts(&ws_confirmed), Some(100));
        assert_eq!(ws_price_ts(&rest), None);
        assert_eq!(ws_qty_ts(&rest), None);

        preserve_tokenized_ws_precision(&mut rest, &ws_confirmed);

        assert_eq!(rest.price_precision, 5);
        assert_eq!(rest.price_increment, Price::from("0.01000"));
        assert_eq!(rest.size_precision, 8);
        assert_eq!(rest.size_increment, Quantity::from("0.00000100"));
        assert_eq!(ws_price_ts(&rest), Some(100));
        assert_eq!(ws_qty_ts(&rest), Some(100));
        assert_eq!(
            rest.info
                .as_ref()
                .and_then(|m| m.get(KRAKEN_QTY_DECIMALS_KEY)),
            Some(&serde_json::json!(6))
        );
    }

    fn make_spyx_tokenized_exec_with_ws_ts(
        price_dp: u8,
        tick: &str,
        size_inc: &str,
        ws_price_ts: Option<u64>,
        ws_qty_ts: Option<u64>,
        ts_event: u64,
        ts_init: u64,
    ) -> InstrumentAny {
        use indexmap::IndexMap;
        use nautilus_model::{
            enums::{AssetClass, CurrencyType},
            identifiers::Symbol,
            instruments::tokenized_asset::TokenizedAsset,
            types::Currency,
        };

        use super::{KRAKEN_QTY_DECIMALS_KEY, KRAKEN_WS_PRICE_TS_KEY, KRAKEN_WS_QTY_TS_KEY};

        let mut info = IndexMap::new();
        if let Some(price_ts) = ws_price_ts {
            info.insert(KRAKEN_WS_PRICE_TS_KEY.to_string(), json!(price_ts));
        }

        if let Some(qty_ts) = ws_qty_ts {
            info.insert(KRAKEN_QTY_DECIMALS_KEY.to_string(), json!(6));
            info.insert(KRAKEN_WS_QTY_TS_KEY.to_string(), json!(qty_ts));
        }

        let spyx = Currency::new("SPYx", 8, 0, "SPYx", CurrencyType::Crypto);
        let asset = TokenizedAsset::builder()
            .instrument_id(InstrumentId::from("SPYx/USD.KRAKEN"))
            .raw_symbol(Symbol::new("SPYxUSD"))
            .asset_class(AssetClass::Equity)
            .base_currency(spyx)
            .quote_currency(Currency::USD())
            .price_precision(price_dp)
            .size_precision(8)
            .price_increment(Price::from(tick))
            .size_increment(Quantity::from(size_inc))
            .maybe_info((!info.is_empty()).then(|| Params::new(info)))
            .ts_event(UnixNanos::new(ts_event))
            .ts_init(UnixNanos::new(ts_init))
            .build()
            .unwrap();

        InstrumentAny::TokenizedAsset(asset)
    }

    fn make_spyx_tokenized_exec(
        price_dp: u8,
        tick: &str,
        size_inc: &str,
        ws_confirmed: bool,
        ts_event: u64,
        ts_init: u64,
    ) -> InstrumentAny {
        let ws_ts = ws_confirmed.then_some(ts_event);
        make_spyx_tokenized_exec_with_ws_ts(
            price_dp, tick, size_inc, ws_ts, ws_ts, ts_event, ts_init,
        )
    }

    #[rstest]
    fn test_spot_exec_ws_precision_freshness_independent_of_rest_timestamps() {
        use nautilus_model::instruments::Instrument;

        let http = KrakenSpotHttpClient::default();
        let instruments = AtomicMap::new();
        let spyx_id = InstrumentId::from("SPYx/USD.KRAKEN");

        // Execution holds a newer REST refresh (ts_init=300, ts_event=300, tick=0.02) carrying
        // forward 5-decimal WS precision confirmed earlier at ws_price_ts=100.
        let rest_carrying_5dp = make_spyx_tokenized_exec_with_ws_ts(
            5,
            "0.02000",
            "0.00000100",
            Some(100),
            Some(100),
            300,
            300,
        );
        KrakenSpotExecutionClient::apply_instrument(&http, &instruments, &rest_carrying_5dp);

        // A queued WS update to 6 decimals (ws_price_ts=200) based on an older REST snapshot
        // (ts_init=100, tick=0.01) arrives after the REST refresh.
        let queued_6dp = make_spyx_tokenized_exec_with_ws_ts(
            6,
            "0.010000",
            "0.00000100",
            Some(200),
            Some(100),
            200,
            100,
        );
        KrakenSpotExecutionClient::apply_instrument(&http, &instruments, &queued_6dp);

        let merged = instruments.load().get(&spyx_id).unwrap().clone();
        assert_eq!(merged.price_precision(), 6);
        assert_eq!(merged.price_increment(), Price::from("0.020000"));
        assert_eq!(merged.ts_init(), UnixNanos::new(300));

        // Reverse order: 6dp arrives first, then a newer REST refresh (ts_init=400, tick=0.05)
        // carrying forward stale 5dp (ws_price_ts=100) must keep 6dp while adopting tick=0.05.
        let newer_rest_with_stale_5dp = make_spyx_tokenized_exec_with_ws_ts(
            5,
            "0.05000",
            "0.00000100",
            Some(100),
            Some(100),
            400,
            400,
        );
        KrakenSpotExecutionClient::apply_instrument(
            &http,
            &instruments,
            &newer_rest_with_stale_5dp,
        );

        let merged2 = instruments.load().get(&spyx_id).unwrap().clone();
        assert_eq!(merged2.price_precision(), 6);
        assert_eq!(merged2.price_increment(), Price::from("0.050000"));
        assert_eq!(merged2.ts_init(), UnixNanos::new(400));
    }

    #[rstest]
    fn test_spot_exec_price_only_ws_update_preserves_newer_rest_size_increment() {
        use nautilus_model::instruments::Instrument;

        let http = KrakenSpotHttpClient::default();
        let instruments = AtomicMap::new();
        let spyx_id = InstrumentId::from("SPYx/USD.KRAKEN");

        // Price-only WS update (ws_price_ts=150, ws_qty_ts=None) carrying old REST size_increment.
        let price_only_ws = make_spyx_tokenized_exec_with_ws_ts(
            5,
            "0.01000",
            "0.00100000",
            Some(150),
            None,
            150,
            100,
        );
        KrakenSpotExecutionClient::apply_instrument(&http, &instruments, &price_only_ws);

        // Newer unconfirmed REST refresh (ts_init=200) updates size_increment to 0.00010000.
        let newer_rest =
            make_spyx_tokenized_exec_with_ws_ts(2, "0.01", "0.00010000", None, None, 200, 200);
        KrakenSpotExecutionClient::apply_instrument(&http, &instruments, &newer_rest);

        let merged = instruments.load().get(&spyx_id).unwrap().clone();
        assert_eq!(merged.price_precision(), 5);
        assert_eq!(merged.price_increment(), Price::from("0.01000"));
        assert_eq!(merged.size_increment(), Quantity::from("0.00010000"));

        // Reverse order: newer REST arrives first, then a late price-only WS update with an older
        // size_increment must not overwrite the newer REST size_increment.
        let http2 = KrakenSpotHttpClient::default();
        let instruments2 = AtomicMap::new();
        KrakenSpotExecutionClient::apply_instrument(&http2, &instruments2, &newer_rest);
        KrakenSpotExecutionClient::apply_instrument(&http2, &instruments2, &price_only_ws);

        let merged2 = instruments2.load().get(&spyx_id).unwrap().clone();
        assert_eq!(merged2.price_precision(), 5);
        assert_eq!(merged2.price_increment(), Price::from("0.01000"));
        assert_eq!(merged2.size_increment(), Quantity::from("0.00010000"));
    }

    #[rstest]
    fn test_spot_exec_apply_instrument_accepts_late_ws_precision_with_older_ts_init() {
        use nautilus_model::instruments::Instrument;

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
            ..Default::default()
        };
        let client = KrakenSpotExecutionClient::new(core, config).unwrap();
        let spyx_id = InstrumentId::from("SPYx/USD.KRAKEN");

        // Execution starts with a newer REST 2-decimal definition (ts_init=200, ws_confirmed=false).
        let rest_v1 = make_spyx_tokenized_exec(2, "0.01", "0.00000001", false, 200, 200);
        KrakenSpotExecutionClient::apply_instrument(&client.http, &client.instruments, &rest_v1);

        // Late WS-confirmed update arrives from DataClient with older REST ts_init=100, ts_event=150.
        let late_ws = make_spyx_tokenized_exec(5, "0.01000", "0.00000100", true, 150, 100);
        KrakenSpotExecutionClient::apply_instrument(&client.http, &client.instruments, &late_ws);

        let loaded = client.instruments.load();
        let exec_inst = loaded.get(&spyx_id).unwrap();
        assert_eq!(exec_inst.price_precision(), 5);
        assert_eq!(exec_inst.price_increment(), Price::from("0.01000"));
        assert_eq!(exec_inst.ts_init(), UnixNanos::new(200));
        assert_eq!(
            client
                .http
                .get_cached_instrument(&spyx_id.symbol.inner())
                .unwrap()
                .price_precision(),
            5
        );

        // A later live WS precision update (ts_event=250) with older REST ts_init=100 still applies,
        // while a stale WS update (ts_event=120) is ignored.
        let newer_ws = make_spyx_tokenized_exec(6, "0.010000", "0.00000100", true, 250, 100);
        KrakenSpotExecutionClient::apply_instrument(&client.http, &client.instruments, &newer_ws);
        assert_eq!(
            client
                .instruments
                .load()
                .get(&spyx_id)
                .unwrap()
                .price_precision(),
            6
        );

        let stale_ws = make_spyx_tokenized_exec(4, "0.0100", "0.00000100", true, 120, 100);
        KrakenSpotExecutionClient::apply_instrument(&client.http, &client.instruments, &stale_ws);
        assert_eq!(
            client
                .instruments
                .load()
                .get(&spyx_id)
                .unwrap()
                .price_precision(),
            6
        );
    }

    #[rstest]
    fn test_spot_exec_validate_order_prices_denies_cache_miss_and_uses_fresher_shared_cache() {
        use nautilus_model::instruments::Instrument;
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
            ..Default::default()
        };
        let client = KrakenSpotExecutionClient::new(core, config).unwrap();
        let spyx_id = InstrumentId::from("SPYx/USD.KRAKEN");

        // Unpriced market orders pass without instrument metadata, while priced orders must not
        // bypass validation on a cache miss.
        assert_eq!(
            client.validate_order_prices(spyx_id, None, None).unwrap(),
            (None, None)
        );
        assert_eq!(
            client.validate_order_prices(spyx_id, Some(Price::from("729.04123")), None),
            Err(super::OrderPriceValidationError::MissingInstrument(spyx_id))
        );

        // Local execution cache holds an obsolete 0.10 tick (ts_init=100), while the shared cache
        // holds the updated 0.01 tick (ts_init=200). Validating 729.04000 must succeed against
        // the fresher shared cache and reconcile the local and HTTP caches.
        let stale_local = make_spyx_tokenized_exec(5, "0.10000", "0.00000100", true, 100, 100);
        KrakenSpotExecutionClient::apply_instrument(
            &client.http,
            &client.instruments,
            &stale_local,
        );

        let fresh_shared = make_spyx_tokenized_exec(5, "0.01000", "0.00000100", true, 200, 200);
        cache.borrow_mut().add_instrument(fresh_shared).unwrap();

        let (wire_price, wire_trigger) = client
            .validate_order_prices(
                spyx_id,
                Some(Price::from("729.04000")),
                Some(Price::from("730.05000")),
            )
            .unwrap();
        assert_eq!(wire_price, Some(Price::from("729.04")));
        assert_eq!(wire_trigger, Some(Price::from("730.05")));
        assert_eq!(
            client
                .http
                .get_cached_instrument(&spyx_id.symbol.inner())
                .unwrap()
                .price_increment(),
            Price::from("0.01000")
        );
    }

    #[derive(Clone, Default)]
    struct TokenizedExecMockCapture {
        rest_add_bodies: Arc<parking_lot::Mutex<Vec<String>>>,
        rest_batch_bodies: Arc<parking_lot::Mutex<Vec<String>>>,
        rest_amend_bodies: Arc<parking_lot::Mutex<Vec<String>>>,
        ws_add_raw: Arc<parking_lot::Mutex<Vec<String>>>,
        ws_batch_raw: Arc<parking_lot::Mutex<Vec<String>>>,
        ws_amend_raw: Arc<parking_lot::Mutex<Vec<String>>>,
    }

    #[derive(serde::Deserialize)]
    struct RawWsEnvelope<P> {
        params: P,
    }

    #[derive(serde::Deserialize)]
    struct RawWsTriggers {
        price: Option<Box<serde_json::value::RawValue>>,
    }

    #[derive(serde::Deserialize)]
    struct RawWsOrderParams {
        order_type: Option<String>,
        cl_ord_id: Option<String>,
        limit_price: Option<Box<serde_json::value::RawValue>>,
        trigger_price: Option<Box<serde_json::value::RawValue>>,
        triggers: Option<RawWsTriggers>,
    }

    #[derive(serde::Deserialize)]
    struct RawWsBatchParams {
        symbol: String,
        orders: Vec<RawWsOrderParams>,
    }

    async fn start_tokenized_exec_mock_server() -> (std::net::SocketAddr, TokenizedExecMockCapture)
    {
        use axum::{
            body::Bytes,
            extract::{
                Query,
                ws::{Message, WebSocketUpgrade},
            },
            response::IntoResponse,
            routing::get,
        };

        let capture = TokenizedExecMockCapture::default();
        let asset_pairs_json = include_str!("../../test_data/http_asset_pairs.json").to_string();
        let tokenized_json =
            include_str!("../../test_data/http_asset_pairs_tokenized.json").to_string();
        let balance_ex_json = include_str!("../../test_data/http_spot_balance_ex.json").to_string();

        let add_cap = capture.rest_add_bodies.clone();
        let batch_cap = capture.rest_batch_bodies.clone();
        let amend_cap = capture.rest_amend_bodies.clone();
        let ws_cap = capture.clone();

        let router = Router::new()
            .route(
                "/0/public/AssetPairs",
                get(
                    move |Query(params): Query<std::collections::HashMap<String, String>>| {
                        let asset_pairs_json = asset_pairs_json.clone();
                        let tokenized_json = tokenized_json.clone();
                        async move {
                            let body = if params.get("aclass_base").map(String::as_str)
                                == Some("tokenized_asset")
                            {
                                tokenized_json
                            } else {
                                asset_pairs_json
                            };
                            (
                                [(axum::http::header::CONTENT_TYPE, "application/json")],
                                body,
                            )
                        }
                    },
                ),
            )
            .route(
                "/0/private/GetWebSocketsToken",
                post(|| async {
                    (
                        [(axum::http::header::CONTENT_TYPE, "application/json")],
                        r#"{"error":[],"result":{"token":"test-ws-token","expires":900}}"#,
                    )
                }),
            )
            .route(
                "/0/private/BalanceEx",
                post(move || {
                    let balance_ex_json = balance_ex_json.clone();
                    async move {
                        (
                            [(axum::http::header::CONTENT_TYPE, "application/json")],
                            balance_ex_json,
                        )
                    }
                }),
            )
            .route(
                "/0/private/AddOrder",
                post(move |body: Bytes| {
                    let add_cap = add_cap.clone();
                    async move {
                        add_cap
                            .lock()
                            .push(String::from_utf8_lossy(&body).to_string());
                        (
                            [(axum::http::header::CONTENT_TYPE, "application/json")],
                            r#"{"error":[],"result":{"txid":["REST-ADD-1"]}}"#,
                        )
                    }
                }),
            )
            .route(
                "/0/private/AddOrderBatch",
                post(move |body: Bytes| {
                    let batch_cap = batch_cap.clone();
                    async move {
                        let text = String::from_utf8_lossy(&body).to_string();
                        let count = serde_json::from_str::<serde_json::Value>(&text)
                            .ok()
                            .and_then(|v| v["orders"].as_array().map(Vec::len))
                            .unwrap_or(0);
                        batch_cap.lock().push(text);
                        let orders: Vec<serde_json::Value> = (1..=count)
                            .map(|i| json!({"txid": format!("REST-B{i}")}))
                            .collect();
                        let resp = json!({"error": [], "result": {"orders": orders}}).to_string();
                        (
                            [(axum::http::header::CONTENT_TYPE, "application/json")],
                            resp,
                        )
                    }
                }),
            )
            .route(
                "/0/private/AmendOrder",
                post(move |body: Bytes| {
                    let amend_cap = amend_cap.clone();
                    async move {
                        amend_cap
                            .lock()
                            .push(String::from_utf8_lossy(&body).to_string());
                        (
                            [(axum::http::header::CONTENT_TYPE, "application/json")],
                            r#"{"error":[],"result":{"amend_id":"REST-AMEND-1"}}"#,
                        )
                    }
                }),
            )
            .route(
                "/ws",
                get(move |ws: WebSocketUpgrade| {
                    let ws_cap = ws_cap.clone();
                    async move {
                        ws.on_upgrade(move |mut socket| async move {
                            while let Some(Ok(message)) = socket.recv().await {
                                match message {
                                    Message::Text(text) => {
                                        let Ok(payload) =
                                            serde_json::from_str::<serde_json::Value>(&text)
                                        else {
                                            continue;
                                        };
                                        let method =
                                            payload.get("method").and_then(|v| v.as_str());
                                        let reply = match method {
                                            Some("add_order") => {
                                                ws_cap.ws_add_raw.lock().push(text.to_string());
                                                Some(json!({
                                                    "method": "add_order",
                                                    "req_id": payload["req_id"],
                                                    "success": true,
                                                    "result": {
                                                        "order_id": "WS-ADD-1",
                                                        "cl_ord_id": payload["params"]["cl_ord_id"],
                                                    },
                                                    "time_in": "2026-05-05T10:00:00.123Z",
                                                    "time_out": "2026-05-05T10:00:00.125Z",
                                                }))
                                            }
                                            Some("batch_add") => {
                                                ws_cap.ws_batch_raw.lock().push(text.to_string());
                                                let count = payload["params"]["orders"]
                                                    .as_array()
                                                    .map_or(0, Vec::len);
                                                let results: Vec<serde_json::Value> = (0..count)
                                                    .map(|i| json!({"order_id": format!("WS-B-{i}")}))
                                                    .collect();
                                                Some(json!({
                                                    "method": "batch_add",
                                                    "req_id": payload["req_id"],
                                                    "success": true,
                                                    "result": results,
                                                    "time_in": "2026-05-05T10:00:00.123Z",
                                                    "time_out": "2026-05-05T10:00:00.125Z",
                                                }))
                                            }
                                            Some("amend_order") => {
                                                ws_cap.ws_amend_raw.lock().push(text.to_string());
                                                Some(json!({
                                                    "method": "amend_order",
                                                    "req_id": payload["req_id"],
                                                    "success": true,
                                                    "result": {
                                                        "amend_id": "WS-AMEND-1",
                                                        "order_id": payload["params"]["order_id"],
                                                    },
                                                    "time_in": "2026-05-05T10:00:00.123Z",
                                                    "time_out": "2026-05-05T10:00:00.125Z",
                                                }))
                                            }
                                            _ => None,
                                        };

                                        if let Some(reply) = reply
                                            && socket
                                                .send(Message::Text(reply.to_string().into()))
                                                .await
                                                .is_err()
                                        {
                                            break;
                                        }
                                    }
                                    Message::Ping(data) => {
                                        if socket.send(Message::Pong(data)).await.is_err() {
                                            break;
                                        }
                                    }
                                    Message::Close(_) => break,
                                    _ => {}
                                }
                            }
                        })
                        .into_response()
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        (addr, capture)
    }

    fn setup_tokenized_exec_client(
        addr: std::net::SocketAddr,
        use_ws_trade: bool,
    ) -> (
        KrakenSpotExecutionClient,
        tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
        Rc<RefCell<Cache>>,
    ) {
        use nautilus_common::{clients::ExecutionClient, live::runner::set_exec_event_sender};
        use nautilus_model::{
            accounts::{AccountAny, CashAccount},
            events::AccountState,
            types::AccountBalance,
        };

        let cache = Rc::new(RefCell::new(Cache::default()));
        let account_state = AccountState::new(
            AccountId::from("KRAKEN-001"),
            AccountType::Cash,
            vec![AccountBalance::new(
                Money::from("10000 USD"),
                Money::from("0 USD"),
                Money::from("10000 USD"),
            )],
            vec![],
            true,
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        );
        cache
            .borrow_mut()
            .add_account(AccountAny::Cash(CashAccount::new(
                account_state,
                true,
                false,
            )))
            .unwrap();

        let spyx = make_spyx_tokenized_exec(5, "0.01000", "0.00000100", true, 500, 500);
        cache.borrow_mut().add_instrument(spyx.clone()).unwrap();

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
            ws_url: Some(format!("ws://{addr}/ws")),
            use_ws_trade,
            timeout_secs: 2,
            ..Default::default()
        };

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        set_exec_event_sender(tx);

        let mut client = KrakenSpotExecutionClient::new(core, config).unwrap();
        client.start().unwrap();
        client.on_instrument(spyx);
        (client, rx, cache)
    }

    #[tokio::test]
    async fn test_spot_exec_tokenized_rest_submit_batch_modify_validate_and_scale_prices() {
        use nautilus_common::{
            clients::ExecutionClient,
            messages::execution::{ModifyOrder, SubmitOrder, SubmitOrderList},
        };
        use nautilus_model::{
            events::OrderEventAny,
            identifiers::OrderListId,
            orders::{Order, OrderList, OrderTestBuilder},
        };

        let (addr, capture) = start_tokenized_exec_mock_server().await;
        let (mut client, mut rx, cache) = setup_tokenized_exec_client(addr, false);
        client.connect().await.unwrap();
        let spyx_id = InstrumentId::from("SPYx/USD.KRAKEN");

        // 1. Off-tick limit and trigger orders are denied before any REST request is sent.
        let bad_limit = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(spyx_id)
            .client_order_id(ClientOrderId::from("O-BAD-LIM"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.00000000"))
            .price(Price::from("729.04123"))
            .build();
        let bad_stop = OrderTestBuilder::new(OrderType::StopLimit)
            .instrument_id(spyx_id)
            .client_order_id(ClientOrderId::from("O-BAD-STP"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.00000000"))
            .price(Price::from("729.04000"))
            .trigger_price(Price::from("730.05123"))
            .build();
        {
            let mut c = cache.borrow_mut();
            c.add_order(bad_limit.clone(), None, None, false).unwrap();
            c.add_order(bad_stop.clone(), None, None, false).unwrap();
        }

        for order in [&bad_limit, &bad_stop] {
            let cmd = SubmitOrder::new(
                TraderId::from("TRADER-001"),
                Some(ClientId::from("KRAKEN")),
                order.strategy_id(),
                spyx_id,
                order.client_order_id(),
                order.init_event().clone(),
                None,
                None,
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            );
            client.submit_order(cmd).unwrap();
        }

        let mut denied = Vec::new();

        while let Ok(event) = rx.try_recv() {
            if let ExecutionEvent::Order(OrderEventAny::Denied(e)) = event {
                denied.push(e.client_order_id);
            }
        }
        assert_eq!(
            denied,
            vec![
                ClientOrderId::from("O-BAD-LIM"),
                ClientOrderId::from("O-BAD-STP"),
            ]
        );
        assert!(capture.rest_add_bodies.lock().is_empty());

        // 2. On-tick single REST limit, stop-limit, and stop-market submits send exact
        //    2-decimal tick-scaled strings (no trailing zeros beyond tick scale).
        let good_limit = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(spyx_id)
            .client_order_id(ClientOrderId::from("O-OK-LIM"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.00000000"))
            .price(Price::from("729.04000"))
            .build();
        let good_stop = OrderTestBuilder::new(OrderType::StopLimit)
            .instrument_id(spyx_id)
            .client_order_id(ClientOrderId::from("O-OK-STP"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.00000000"))
            .price(Price::from("729.04000"))
            .trigger_price(Price::from("730.05000"))
            .build();
        let good_stop_mkt = OrderTestBuilder::new(OrderType::StopMarket)
            .instrument_id(spyx_id)
            .client_order_id(ClientOrderId::from("O-OK-SMKT"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.00000000"))
            .trigger_price(Price::from("730.10000"))
            .build();
        {
            let mut c = cache.borrow_mut();
            c.add_order(good_limit.clone(), None, None, false).unwrap();
            c.add_order(good_stop.clone(), None, None, false).unwrap();
            c.add_order(good_stop_mkt.clone(), None, None, false)
                .unwrap();
        }

        for order in [&good_limit, &good_stop, &good_stop_mkt] {
            let cmd = SubmitOrder::new(
                TraderId::from("TRADER-001"),
                Some(ClientId::from("KRAKEN")),
                order.strategy_id(),
                spyx_id,
                order.client_order_id(),
                order.init_event().clone(),
                None,
                None,
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            );
            client.submit_order(cmd).unwrap();
        }

        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while capture.rest_add_bodies.lock().len() < 3 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        let add_forms: Vec<AHashMap<String, String>> = capture
            .rest_add_bodies
            .lock()
            .iter()
            .map(|body| serde_urlencoded::from_str::<AHashMap<String, String>>(body).unwrap())
            .collect();
        let limit_form = add_forms
            .iter()
            .find(|f| f.get("cl_ord_id").map(String::as_str) == Some("O-OK-LIM"))
            .unwrap();
        assert_eq!(limit_form.get("price").map(String::as_str), Some("729.04"));
        assert_eq!(limit_form.get("price2"), None);

        let stop_form = add_forms
            .iter()
            .find(|f| f.get("cl_ord_id").map(String::as_str) == Some("O-OK-STP"))
            .unwrap();
        assert_eq!(stop_form.get("price").map(String::as_str), Some("730.05"));
        assert_eq!(stop_form.get("price2").map(String::as_str), Some("729.04"));

        let stop_mkt_form = add_forms
            .iter()
            .find(|f| f.get("cl_ord_id").map(String::as_str) == Some("O-OK-SMKT"))
            .unwrap();
        assert_eq!(
            stop_mkt_form.get("price").map(String::as_str),
            Some("730.10")
        );
        assert_eq!(stop_mkt_form.get("price2"), None);

        // 3. REST batch submit denies the off-tick child and sends exact tick-scaled prices for
        //    limit, stop-limit, and stop-market children.
        let batch_bad = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(spyx_id)
            .client_order_id(ClientOrderId::from("O-RB-BAD"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.00000000"))
            .price(Price::from("729.04500"))
            .build();
        let batch_lim = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(spyx_id)
            .client_order_id(ClientOrderId::from("O-RB-1"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.00000000"))
            .price(Price::from("729.04000"))
            .build();
        let batch_stp = OrderTestBuilder::new(OrderType::StopLimit)
            .instrument_id(spyx_id)
            .client_order_id(ClientOrderId::from("O-RB-2"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.00000000"))
            .price(Price::from("729.04000"))
            .trigger_price(Price::from("730.05000"))
            .build();
        let batch_smkt = OrderTestBuilder::new(OrderType::StopMarket)
            .instrument_id(spyx_id)
            .client_order_id(ClientOrderId::from("O-RB-3"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.00000000"))
            .trigger_price(Price::from("730.10000"))
            .build();
        let order_list = OrderList::new(
            OrderListId::from("OL-REST-1"),
            spyx_id,
            batch_lim.strategy_id(),
            vec![
                batch_bad.client_order_id(),
                batch_lim.client_order_id(),
                batch_stp.client_order_id(),
                batch_smkt.client_order_id(),
            ],
            UnixNanos::default(),
        );
        {
            let mut c = cache.borrow_mut();
            c.add_order(batch_bad.clone(), None, None, false).unwrap();
            c.add_order(batch_lim.clone(), None, None, false).unwrap();
            c.add_order(batch_stp.clone(), None, None, false).unwrap();
            c.add_order(batch_smkt.clone(), None, None, false).unwrap();
            c.add_order_list(order_list.clone()).unwrap();
        }
        let batch_cmd = SubmitOrderList::new(
            TraderId::from("TRADER-001"),
            Some(ClientId::from("KRAKEN")),
            batch_lim.strategy_id(),
            order_list,
            vec![
                batch_bad.init_event().clone(),
                batch_lim.init_event().clone(),
                batch_stp.init_event().clone(),
                batch_smkt.init_event().clone(),
            ],
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        );
        client.submit_order_list(batch_cmd).unwrap();

        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while capture.rest_batch_bodies.lock().is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        let batch_body: serde_json::Value =
            serde_json::from_str(&capture.rest_batch_bodies.lock()[0]).unwrap();
        let orders = batch_body["orders"].as_array().unwrap();
        assert_eq!(orders.len(), 3);
        assert_eq!(orders[0]["price"], "729.04");
        assert!(orders[0].get("price2").is_none());
        assert_eq!(orders[1]["price"], "730.05");
        assert_eq!(orders[1]["price2"], "729.04");
        assert_eq!(orders[2]["price"], "730.10");
        assert!(orders[2].get("price2").is_none());

        // 4. REST modify denies off-tick prices before sending and scales valid limit & trigger.
        {
            use nautilus_model::orders::stubs::TestOrderEventStubs;

            let submitted =
                TestOrderEventStubs::submitted(&good_stop, AccountId::from("KRAKEN-001"));
            let accepted = TestOrderEventStubs::accepted(
                &good_stop,
                AccountId::from("KRAKEN-001"),
                VenueOrderId::from("REST-ADD-1"),
            );
            let mut c = cache.borrow_mut();
            c.update_order(&submitted).unwrap();
            c.update_order(&accepted).unwrap();
        }

        while rx.try_recv().is_ok() {}

        let bad_mod = ModifyOrder::new(
            TraderId::from("TRADER-001"),
            Some(ClientId::from("KRAKEN")),
            good_stop.strategy_id(),
            spyx_id,
            good_stop.client_order_id(),
            Some(VenueOrderId::from("REST-ADD-1")),
            None,
            Some(Price::from("729.05123")),
            Some(Price::from("730.10000")),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );
        client.modify_order(bad_mod).unwrap();
        assert!(matches!(
            rx.try_recv(),
            Ok(ExecutionEvent::Order(
                OrderEventAny::ModifyRejected(_) | OrderEventAny::ModifyDenied(_)
            ))
        ));
        assert!(capture.rest_amend_bodies.lock().is_empty());

        let good_mod = ModifyOrder::new(
            TraderId::from("TRADER-001"),
            Some(ClientId::from("KRAKEN")),
            good_stop.strategy_id(),
            spyx_id,
            good_stop.client_order_id(),
            Some(VenueOrderId::from("REST-ADD-1")),
            None,
            Some(Price::from("729.05000")),
            Some(Price::from("730.10000")),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );
        client.modify_order(good_mod).unwrap();

        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while capture.rest_amend_bodies.lock().is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        let amend_form: AHashMap<String, String> =
            serde_urlencoded::from_str(&capture.rest_amend_bodies.lock()[0]).unwrap();
        assert_eq!(
            amend_form.get("limit_price").map(String::as_str),
            Some("729.05")
        );
        assert_eq!(
            amend_form.get("trigger_price").map(String::as_str),
            Some("730.10")
        );

        client.disconnect().await.unwrap();
    }

    #[tokio::test]
    async fn test_spot_exec_tokenized_ws_submit_batch_modify_validate_and_scale_prices() {
        use nautilus_common::{
            clients::ExecutionClient,
            messages::execution::{ModifyOrder, SubmitOrder, SubmitOrderList},
        };
        use nautilus_model::{
            events::OrderEventAny,
            identifiers::OrderListId,
            orders::{Order, OrderList, OrderTestBuilder},
        };

        let (addr, capture) = start_tokenized_exec_mock_server().await;
        let (mut client, mut rx, cache) = setup_tokenized_exec_client(addr, true);
        client.connect().await.unwrap();
        let spyx_id = InstrumentId::from("SPYx/USD.KRAKEN");

        // 1. Off-tick limit and trigger orders are denied before any WS frame is sent.
        let bad_limit = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(spyx_id)
            .client_order_id(ClientOrderId::from("W-BAD-LIM"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.00000000"))
            .price(Price::from("729.04123"))
            .build();
        let bad_stop = OrderTestBuilder::new(OrderType::StopLimit)
            .instrument_id(spyx_id)
            .client_order_id(ClientOrderId::from("W-BAD-STP"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.00000000"))
            .price(Price::from("729.04000"))
            .trigger_price(Price::from("730.05123"))
            .build();
        {
            let mut c = cache.borrow_mut();
            c.add_order(bad_limit.clone(), None, None, false).unwrap();
            c.add_order(bad_stop.clone(), None, None, false).unwrap();
        }

        for order in [&bad_limit, &bad_stop] {
            let cmd = SubmitOrder::new(
                TraderId::from("TRADER-001"),
                Some(ClientId::from("KRAKEN")),
                order.strategy_id(),
                spyx_id,
                order.client_order_id(),
                order.init_event().clone(),
                None,
                None,
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            );
            client.submit_order(cmd).unwrap();
        }

        let mut denied = Vec::new();

        while let Ok(event) = rx.try_recv() {
            if let ExecutionEvent::Order(OrderEventAny::Denied(e)) = event {
                denied.push(e.client_order_id);
            }
        }
        assert_eq!(
            denied,
            vec![
                ClientOrderId::from("W-BAD-LIM"),
                ClientOrderId::from("W-BAD-STP"),
            ]
        );
        assert!(capture.ws_add_raw.lock().is_empty());

        // 2. On-tick single WS limit, stop-limit, and stop-market submits send exact serialized
        //    2-decimal JSON number tokens (preserving 2dp scale without extra trailing zeros).
        let good_limit = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(spyx_id)
            .client_order_id(ClientOrderId::from("W-OK-LIM"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.00000000"))
            .price(Price::from("729.04000"))
            .build();
        let good_stop = OrderTestBuilder::new(OrderType::StopLimit)
            .instrument_id(spyx_id)
            .client_order_id(ClientOrderId::from("W-OK-STP"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.00000000"))
            .price(Price::from("729.04000"))
            .trigger_price(Price::from("730.05000"))
            .build();
        let good_stop_mkt = OrderTestBuilder::new(OrderType::StopMarket)
            .instrument_id(spyx_id)
            .client_order_id(ClientOrderId::from("W-OK-SMKT"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.00000000"))
            .trigger_price(Price::from("730.10000"))
            .build();
        {
            let mut c = cache.borrow_mut();
            c.add_order(good_limit.clone(), None, None, false).unwrap();
            c.add_order(good_stop.clone(), None, None, false).unwrap();
            c.add_order(good_stop_mkt.clone(), None, None, false)
                .unwrap();
        }

        for order in [&good_limit, &good_stop, &good_stop_mkt] {
            let cmd = SubmitOrder::new(
                TraderId::from("TRADER-001"),
                Some(ClientId::from("KRAKEN")),
                order.strategy_id(),
                spyx_id,
                order.client_order_id(),
                order.init_event().clone(),
                None,
                None,
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            );
            client.submit_order(cmd).unwrap();
        }

        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while capture.ws_add_raw.lock().len() < 3 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        let ws_adds: Vec<RawWsOrderParams> = capture
            .ws_add_raw
            .lock()
            .iter()
            .map(|raw| {
                serde_json::from_str::<RawWsEnvelope<RawWsOrderParams>>(raw)
                    .unwrap()
                    .params
            })
            .collect();
        let ws_lim = ws_adds
            .iter()
            .find(|p| p.cl_ord_id.as_deref() == Some("W-OK-LIM"))
            .unwrap();
        assert_eq!(
            ws_lim
                .limit_price
                .as_deref()
                .map(serde_json::value::RawValue::get),
            Some("729.04")
        );

        let ws_stp = ws_adds
            .iter()
            .find(|p| p.cl_ord_id.as_deref() == Some("W-OK-STP"))
            .unwrap();
        assert_eq!(
            ws_stp
                .limit_price
                .as_deref()
                .map(serde_json::value::RawValue::get),
            Some("729.04")
        );
        assert_eq!(
            ws_stp
                .triggers
                .as_ref()
                .and_then(|t| t.price.as_deref())
                .map(serde_json::value::RawValue::get),
            Some("730.05")
        );

        let ws_smkt = ws_adds
            .iter()
            .find(|p| p.cl_ord_id.as_deref() == Some("W-OK-SMKT"))
            .unwrap();
        assert!(ws_smkt.limit_price.is_none());
        assert_eq!(
            ws_smkt
                .triggers
                .as_ref()
                .and_then(|t| t.price.as_deref())
                .map(serde_json::value::RawValue::get),
            Some("730.10")
        );

        // 3. WS batch_add denies the off-tick child and sends exact serialized JSON price tokens
        //    for limit, stop-limit, and stop-market children.
        let batch_bad = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(spyx_id)
            .client_order_id(ClientOrderId::from("W-B-BAD"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.00000000"))
            .price(Price::from("729.04500"))
            .build();
        let batch_lim = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(spyx_id)
            .client_order_id(ClientOrderId::from("W-B-1"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.00000000"))
            .price(Price::from("729.04000"))
            .build();
        let batch_stp = OrderTestBuilder::new(OrderType::StopLimit)
            .instrument_id(spyx_id)
            .client_order_id(ClientOrderId::from("W-B-2"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.00000000"))
            .price(Price::from("729.04000"))
            .trigger_price(Price::from("730.05000"))
            .build();
        let batch_smkt = OrderTestBuilder::new(OrderType::StopMarket)
            .instrument_id(spyx_id)
            .client_order_id(ClientOrderId::from("W-B-3"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.00000000"))
            .trigger_price(Price::from("730.10000"))
            .build();
        let order_list = OrderList::new(
            OrderListId::from("OL-WS-1"),
            spyx_id,
            batch_lim.strategy_id(),
            vec![
                batch_bad.client_order_id(),
                batch_lim.client_order_id(),
                batch_stp.client_order_id(),
                batch_smkt.client_order_id(),
            ],
            UnixNanos::default(),
        );
        {
            let mut c = cache.borrow_mut();
            c.add_order(batch_bad.clone(), None, None, false).unwrap();
            c.add_order(batch_lim.clone(), None, None, false).unwrap();
            c.add_order(batch_stp.clone(), None, None, false).unwrap();
            c.add_order(batch_smkt.clone(), None, None, false).unwrap();
            c.add_order_list(order_list.clone()).unwrap();
        }
        let batch_cmd = SubmitOrderList::new(
            TraderId::from("TRADER-001"),
            Some(ClientId::from("KRAKEN")),
            batch_lim.strategy_id(),
            order_list,
            vec![
                batch_bad.init_event().clone(),
                batch_lim.init_event().clone(),
                batch_stp.init_event().clone(),
                batch_smkt.init_event().clone(),
            ],
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        );
        client.submit_order_list(batch_cmd).unwrap();

        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while capture.ws_batch_raw.lock().is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        let ws_batch: RawWsBatchParams = serde_json::from_str::<RawWsEnvelope<RawWsBatchParams>>(
            &capture.ws_batch_raw.lock()[0],
        )
        .unwrap()
        .params;
        assert_eq!(ws_batch.orders.len(), 3);
        assert_eq!(
            ws_batch.orders[0]
                .limit_price
                .as_deref()
                .map(serde_json::value::RawValue::get),
            Some("729.04")
        );
        assert_eq!(
            ws_batch.orders[1]
                .limit_price
                .as_deref()
                .map(serde_json::value::RawValue::get),
            Some("729.04")
        );
        assert_eq!(
            ws_batch.orders[1]
                .triggers
                .as_ref()
                .and_then(|t| t.price.as_deref())
                .map(serde_json::value::RawValue::get),
            Some("730.05")
        );
        assert!(ws_batch.orders[2].limit_price.is_none());
        assert_eq!(
            ws_batch.orders[2]
                .triggers
                .as_ref()
                .and_then(|t| t.price.as_deref())
                .map(serde_json::value::RawValue::get),
            Some("730.10")
        );

        // 4. WS amend_order denies off-tick prices and sends exact serialized JSON price tokens.
        {
            use nautilus_model::orders::stubs::TestOrderEventStubs;

            let submitted =
                TestOrderEventStubs::submitted(&good_stop, AccountId::from("KRAKEN-001"));
            let accepted = TestOrderEventStubs::accepted(
                &good_stop,
                AccountId::from("KRAKEN-001"),
                VenueOrderId::from("WS-ADD-1"),
            );
            let mut c = cache.borrow_mut();
            c.update_order(&submitted).unwrap();
            c.update_order(&accepted).unwrap();
        }

        while rx.try_recv().is_ok() {}

        let bad_mod = ModifyOrder::new(
            TraderId::from("TRADER-001"),
            Some(ClientId::from("KRAKEN")),
            good_stop.strategy_id(),
            spyx_id,
            good_stop.client_order_id(),
            Some(VenueOrderId::from("WS-ADD-1")),
            None,
            Some(Price::from("729.05123")),
            Some(Price::from("730.10000")),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );
        client.modify_order(bad_mod).unwrap();
        assert!(matches!(
            rx.try_recv(),
            Ok(ExecutionEvent::Order(
                OrderEventAny::ModifyRejected(_) | OrderEventAny::ModifyDenied(_)
            ))
        ));
        assert!(capture.ws_amend_raw.lock().is_empty());

        let good_mod = ModifyOrder::new(
            TraderId::from("TRADER-001"),
            Some(ClientId::from("KRAKEN")),
            good_stop.strategy_id(),
            spyx_id,
            good_stop.client_order_id(),
            Some(VenueOrderId::from("WS-ADD-1")),
            None,
            Some(Price::from("729.05000")),
            Some(Price::from("730.10000")),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );
        client.modify_order(good_mod).unwrap();

        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while capture.ws_amend_raw.lock().is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        let ws_amend: RawWsOrderParams = serde_json::from_str::<RawWsEnvelope<RawWsOrderParams>>(
            &capture.ws_amend_raw.lock()[0],
        )
        .unwrap()
        .params;
        assert_eq!(
            ws_amend
                .limit_price
                .as_deref()
                .map(serde_json::value::RawValue::get),
            Some("729.05")
        );
        assert_eq!(
            ws_amend
                .trigger_price
                .as_deref()
                .map(serde_json::value::RawValue::get),
            Some("730.10")
        );

        client.disconnect().await.unwrap();
    }

    #[tokio::test]
    async fn test_spot_exec_mixed_batch_preserves_market_orders_when_limit_missing_instrument() {
        use nautilus_common::{clients::ExecutionClient, messages::execution::SubmitOrderList};
        use nautilus_model::{
            events::OrderEventAny,
            identifiers::OrderListId,
            orders::{Order, OrderList, OrderTestBuilder},
        };

        let (addr, capture) = start_tokenized_exec_mock_server().await;
        let (mut client, mut rx, cache) = setup_tokenized_exec_client(addr, true);
        client.connect().await.unwrap();

        // Instrument is intentionally absent from the execution client, HTTP client, and shared
        // cache: unpriced market orders do not require price validation and must still submit
        // over WS while the priced limit order is rejected locally with zero HTTP requests.
        let missing_id = InstrumentId::from("UNLISTED/USD.KRAKEN");

        // 1. Two-order mixed batch [Market, Limit]: 1 validated market order goes via WS add_order
        //    and the uncached limit order settles locally as OrderRejected.
        let mkt_1 = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(missing_id)
            .client_order_id(ClientOrderId::from("MIX-MKT-1"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.00000000"))
            .build();
        let lim_1 = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(missing_id)
            .client_order_id(ClientOrderId::from("MIX-LIM-1"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.00000000"))
            .price(Price::from("100.00"))
            .build();
        let list_1 = OrderList::new(
            OrderListId::from("OL-MIX-1"),
            missing_id,
            mkt_1.strategy_id(),
            vec![mkt_1.client_order_id(), lim_1.client_order_id()],
            UnixNanos::default(),
        );
        {
            let mut c = cache.borrow_mut();
            c.add_order(mkt_1.clone(), None, None, false).unwrap();
            c.add_order(lim_1.clone(), None, None, false).unwrap();
            c.add_order_list(list_1.clone()).unwrap();
        }
        client
            .submit_order_list(SubmitOrderList::new(
                TraderId::from("TRADER-001"),
                Some(ClientId::from("KRAKEN")),
                mkt_1.strategy_id(),
                list_1,
                vec![mkt_1.init_event().clone(), lim_1.init_event().clone()],
                None,
                None,
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .unwrap();

        let mut rejected_ids = Vec::new();
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while capture.ws_add_raw.lock().is_empty()
                || !rejected_ids.contains(&ClientOrderId::from("MIX-LIM-1"))
            {
                while let Ok(event) = rx.try_recv() {
                    if let ExecutionEvent::Order(OrderEventAny::Rejected(e)) = event {
                        rejected_ids.push(e.client_order_id);
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        let ws_add: RawWsOrderParams =
            serde_json::from_str::<RawWsEnvelope<RawWsOrderParams>>(&capture.ws_add_raw.lock()[0])
                .unwrap()
                .params;
        assert_eq!(ws_add.cl_ord_id.as_deref(), Some("MIX-MKT-1"));
        assert_eq!(ws_add.order_type.as_deref(), Some("market"));
        assert!(!rejected_ids.contains(&ClientOrderId::from("MIX-MKT-1")));
        assert!(capture.rest_add_bodies.lock().is_empty());
        assert!(capture.rest_batch_bodies.lock().is_empty());

        // 2. Three-order mixed batch [Market, Market, Limit]: the two market orders go via WS
        //    batch_add and the uncached limit order settles locally as OrderRejected.
        let mkt_2 = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(missing_id)
            .client_order_id(ClientOrderId::from("MIX-MKT-2"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.00000000"))
            .build();
        let mkt_3 = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(missing_id)
            .client_order_id(ClientOrderId::from("MIX-MKT-3"))
            .side(OrderSide::Sell)
            .quantity(Quantity::from("1.00000000"))
            .build();
        let lim_2 = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(missing_id)
            .client_order_id(ClientOrderId::from("MIX-LIM-2"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.00000000"))
            .price(Price::from("100.00"))
            .build();
        let list_2 = OrderList::new(
            OrderListId::from("OL-MIX-2"),
            missing_id,
            mkt_2.strategy_id(),
            vec![
                mkt_2.client_order_id(),
                mkt_3.client_order_id(),
                lim_2.client_order_id(),
            ],
            UnixNanos::default(),
        );
        {
            let mut c = cache.borrow_mut();
            c.add_order(mkt_2.clone(), None, None, false).unwrap();
            c.add_order(mkt_3.clone(), None, None, false).unwrap();
            c.add_order(lim_2.clone(), None, None, false).unwrap();
            c.add_order_list(list_2.clone()).unwrap();
        }
        client
            .submit_order_list(SubmitOrderList::new(
                TraderId::from("TRADER-001"),
                Some(ClientId::from("KRAKEN")),
                mkt_2.strategy_id(),
                list_2,
                vec![
                    mkt_2.init_event().clone(),
                    mkt_3.init_event().clone(),
                    lim_2.init_event().clone(),
                ],
                None,
                None,
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .unwrap();

        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while capture.ws_batch_raw.lock().is_empty()
                || !rejected_ids.contains(&ClientOrderId::from("MIX-LIM-2"))
            {
                while let Ok(event) = rx.try_recv() {
                    if let ExecutionEvent::Order(OrderEventAny::Rejected(e)) = event {
                        rejected_ids.push(e.client_order_id);
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        let ws_batch: RawWsBatchParams = serde_json::from_str::<RawWsEnvelope<RawWsBatchParams>>(
            &capture.ws_batch_raw.lock()[0],
        )
        .unwrap()
        .params;
        assert_eq!(ws_batch.symbol, "UNLISTED/USD");
        assert_eq!(ws_batch.orders.len(), 2);
        assert_eq!(ws_batch.orders[0].cl_ord_id.as_deref(), Some("MIX-MKT-2"));
        assert_eq!(ws_batch.orders[1].cl_ord_id.as_deref(), Some("MIX-MKT-3"));
        assert!(!rejected_ids.contains(&ClientOrderId::from("MIX-MKT-2")));
        assert!(!rejected_ids.contains(&ClientOrderId::from("MIX-MKT-3")));
        assert!(capture.rest_add_bodies.lock().is_empty());
        assert!(capture.rest_batch_bodies.lock().is_empty());

        client.disconnect().await.unwrap();
    }

    #[tokio::test]
    async fn test_spot_exec_connect_merges_newer_shared_cache_ws_precision_when_local_has_older_ws()
    {
        use indexmap::IndexMap;
        use nautilus_common::clients::ExecutionClient;
        use nautilus_model::{
            enums::{AssetClass, CurrencyType},
            instruments::{Instrument, tokenized_asset::TokenizedAsset},
            types::Currency,
        };

        use super::KRAKEN_WS_PRICE_TS_KEY;

        let (addr, _capture) = start_tokenized_exec_mock_server().await;
        let (mut client, _rx, cache) = setup_tokenized_exec_client(addr, false);
        let aaplx_id = InstrumentId::from("AAPLx/USD.KRAKEN");

        let make_aaplx = |price_dp: u8, price_inc: &str, ws_price_ts: u64, ts_init: u64| {
            let mut info = IndexMap::new();
            info.insert(KRAKEN_WS_PRICE_TS_KEY.to_string(), json!(ws_price_ts));
            let aaplx = Currency::new("AAPLx", 8, 0, "AAPLx", CurrencyType::Crypto);
            InstrumentAny::TokenizedAsset(
                TokenizedAsset::builder()
                    .instrument_id(aaplx_id)
                    .raw_symbol(Symbol::new("AAPLxUSD"))
                    .asset_class(AssetClass::Equity)
                    .base_currency(aaplx)
                    .quote_currency(Currency::USD())
                    .price_precision(price_dp)
                    .size_precision(8)
                    .price_increment(Price::from(price_inc))
                    .size_increment(Quantity::from("0.00000001"))
                    .maybe_info(Some(Params::new(info)))
                    .ts_event(UnixNanos::from(ws_price_ts))
                    .ts_init(UnixNanos::from(ts_init))
                    .build()
                    .unwrap(),
            )
        };

        // Local execution cache already holds an older 5dp WS-confirmed entry while the shared
        // cache holds a newer 6dp WS-confirmed entry from DataClient.
        client.on_instrument(make_aaplx(5, "0.01000", 150, 100));
        cache
            .borrow_mut()
            .add_instrument(make_aaplx(6, "0.010000", 250, 100))
            .unwrap();

        client.connect().await.unwrap();

        let exec_inst = client.instruments.load().get(&aaplx_id).cloned().unwrap();
        assert_eq!(exec_inst.price_precision(), 6);
        assert_eq!(exec_inst.price_increment(), Price::from("0.010000"));
        assert_eq!(
            exec_inst
                .info()
                .and_then(|i| i.get(KRAKEN_WS_PRICE_TS_KEY))
                .and_then(serde_json::Value::as_u64),
            Some(250)
        );
        assert_eq!(
            client
                .http
                .get_cached_instrument(&aaplx_id.symbol.inner())
                .unwrap()
                .price_precision(),
            6
        );

        client.disconnect().await.unwrap();
    }
}
