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

//! WebSocket order-request dispatch state for Kraken Spot v2.

use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use ahash::AHashMap;
use dashmap::DashMap;
use nautilus_core::{UUID4, string::secret::SecretString, time::AtomicTime};
use nautilus_live::{ExecutionEventEmitter, task::TaskSpawner};
use nautilus_model::{
    events::{
        OrderAccepted, OrderCancelRejected, OrderEventAny, OrderModifyRejected, OrderRejected,
        OrderUpdated,
    },
    identifiers::{AccountId, ClientOrderId, TraderId, VenueOrderId},
    types::{Price, Quantity},
};
use parking_lot::{Mutex, RwLock};
use ustr::Ustr;

use super::WsDispatchState;
use crate::{
    common::{
        enums::KrakenOrderType,
        parse::{parse_venue_order_id, truncate_cl_ord_id},
    },
    websocket::spot_v2::{
        enums::KrakenWsMethod,
        handler::SpotHandlerCommand,
        messages::{
            KrakenWsAddOrderParams, KrakenWsAmendOrderParams, KrakenWsBatchAddParams,
            KrakenWsBatchOrderAck, KrakenWsCancelOrderParams, KrakenWsOrderResponse,
            KrakenWsOrderResponseResult, KrakenWsParams, KrakenWsRequest,
        },
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PendingOperation {
    /// Pending `add_order` request.
    Submit,
    /// Pending `amend_order` request.
    Amend,
    /// Pending `cancel_order` request.
    Cancel,
    /// Pending `batch_add` request.
    BatchAdd,
}

#[derive(Clone, Debug)]
pub struct PendingRequest {
    /// The pending operation type.
    pub operation: PendingOperation,
    /// Originating command ID for event causation correlation.
    pub command_id: Option<UUID4>,
    /// Client order IDs associated with this request.
    pub client_order_ids: Vec<ClientOrderId>,
    /// Venue order IDs associated with this request, if known.
    pub venue_order_ids: Vec<Option<VenueOrderId>>,
    /// UNIX nanosecond timestamp when the request was sent.
    pub ts_sent_ns: u64,
    /// New quantity carried for amend operations so the success-path
    /// `OrderUpdated` event reflects the requested change rather than the
    /// originally registered quantity. `None` for non-amend operations or
    /// amends that do not modify quantity.
    pub new_quantity: Option<Quantity>,
    /// New limit price carried for amend operations so the success-path
    /// `OrderUpdated` event surfaces the amended price to strategies.
    /// `None` for non-amend operations or amends that do not modify price.
    pub new_price: Option<Price>,
    /// New trigger price carried for amend operations on conditional orders.
    /// `None` for non-amend operations or amends that do not modify the
    /// trigger price.
    pub new_trigger_price: Option<Price>,
}

#[derive(Debug)]
pub struct OrderRequestState {
    req_id_counter: Arc<AtomicU64>,
    pending: DashMap<u64, PendingRequest>,
    submit_requests: Mutex<AHashMap<ClientOrderId, u64>>,
    timeout: Duration,
    /// Shared handle to the WS handler `cmd_tx`. Read at send time, not at
    /// construction: `connect()` swaps the inner sender, and the
    /// post-`new()` placeholder's receiver is already dropped.
    cmd_tx_handle: Arc<tokio::sync::RwLock<tokio::sync::mpsc::UnboundedSender<SpotHandlerCommand>>>,
    emitter: ExecutionEventEmitter,
    dispatch_state: Arc<WsDispatchState>,
    trader_id: TraderId,
    account_id: AccountId,
    /// WS auth token shared with the client; used to build compensating
    /// cancels when a submit request times out.
    auth_token: Arc<tokio::sync::RwLock<Option<SecretString>>>,
    task_spawner: RwLock<TaskSpawner>,
    /// Clock used to stamp local timeout diagnostics.
    clock: &'static AtomicTime,
}

impl OrderRequestState {
    /// Creates a new [`OrderRequestState`].
    #[expect(clippy::too_many_arguments, reason = "all fields are independent")]
    pub fn new(
        cmd_tx_handle: Arc<
            tokio::sync::RwLock<tokio::sync::mpsc::UnboundedSender<SpotHandlerCommand>>,
        >,
        emitter: ExecutionEventEmitter,
        dispatch_state: Arc<WsDispatchState>,
        req_id_counter: Arc<AtomicU64>,
        timeout: Duration,
        trader_id: TraderId,
        account_id: AccountId,
        auth_token: Arc<tokio::sync::RwLock<Option<SecretString>>>,
        task_spawner: TaskSpawner,
        clock: &'static AtomicTime,
    ) -> Self {
        Self {
            req_id_counter,
            pending: DashMap::new(),
            submit_requests: Mutex::new(AHashMap::new()),
            timeout,
            cmd_tx_handle,
            emitter,
            dispatch_state,
            trader_id,
            account_id,
            auth_token,
            task_spawner: RwLock::new(task_spawner),
            clock,
        }
    }

    /// Reads a clone of the current `cmd_tx`. Returns `None` only when the
    /// handle's `RwLock` is being written to (connect/disconnect window).
    fn cmd_tx(&self) -> Option<tokio::sync::mpsc::UnboundedSender<SpotHandlerCommand>> {
        self.cmd_tx_handle.try_read().ok().map(|g| g.clone())
    }

    /// Returns the next request ID and advances the counter.
    pub fn next_req_id(&self) -> u64 {
        self.req_id_counter.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Sends an `add_order` request over the WebSocket transport.
    ///
    /// # Errors
    ///
    /// Returns an error if the order is an iceberg order, if its conditional close order has a type
    /// Kraken does not support for one, if the JSON envelope fails to serialize or if the handler
    /// command channel is closed.
    pub fn submit(
        self: &Arc<Self>,
        params: KrakenWsAddOrderParams,
        identity: PendingRequest,
        ts_now_ns: u64,
    ) -> anyhow::Result<u64> {
        // The request has no `display_qty`, which Kraken requires of an iceberg order
        if params.order_type == KrakenOrderType::Iceberg {
            anyhow::bail!("Iceberg orders are not supported on the Kraken WS path; use REST");
        }

        // The first arm is Kraken's documented `conditional.order_type` enum
        if let Some(close) = &params.conditional {
            match close.order_type {
                KrakenOrderType::Limit
                | KrakenOrderType::StopLoss
                | KrakenOrderType::StopLossLimit
                | KrakenOrderType::TakeProfit
                | KrakenOrderType::TakeProfitLimit
                | KrakenOrderType::TrailingStop
                | KrakenOrderType::TrailingStopLimit => {}
                KrakenOrderType::Market
                | KrakenOrderType::SettlePosition
                | KrakenOrderType::Iceberg => {
                    anyhow::bail!(
                        "Kraken does not support {} conditional close orders",
                        close.order_type
                    );
                }
            }
        }

        self.send(
            KrakenWsRequest {
                method: KrakenWsMethod::AddOrder,
                params: Some(KrakenWsParams::AddOrder(params)),
                req_id: None,
            },
            identity,
            ts_now_ns,
        )
    }

    /// Sends an `amend_order` request over the WebSocket transport.
    ///
    /// # Errors
    ///
    /// Returns an error if serialization fails or the handler command channel is closed.
    pub fn amend(
        self: &Arc<Self>,
        params: KrakenWsAmendOrderParams,
        identity: PendingRequest,
        ts_now_ns: u64,
    ) -> anyhow::Result<u64> {
        self.send(
            KrakenWsRequest {
                method: KrakenWsMethod::AmendOrder,
                params: Some(KrakenWsParams::AmendOrder(params)),
                req_id: None,
            },
            identity,
            ts_now_ns,
        )
    }

    /// Sends a `cancel_order` request over the WebSocket transport.
    ///
    /// # Errors
    ///
    /// Returns an error if serialization fails or the handler command channel is closed.
    pub fn cancel(
        self: &Arc<Self>,
        params: KrakenWsCancelOrderParams,
        identity: PendingRequest,
        ts_now_ns: u64,
    ) -> anyhow::Result<u64> {
        self.send(
            KrakenWsRequest {
                method: KrakenWsMethod::CancelOrder,
                params: Some(KrakenWsParams::CancelOrder(params)),
                req_id: None,
            },
            identity,
            ts_now_ns,
        )
    }

    /// Sends a `batch_add` request over the WebSocket transport.
    ///
    /// # Errors
    ///
    /// Returns an error if an order is an iceberg order, if serialization fails or if the handler
    /// command channel is closed.
    pub fn batch_add(
        self: &Arc<Self>,
        params: KrakenWsBatchAddParams,
        identity: PendingRequest,
        ts_now_ns: u64,
    ) -> anyhow::Result<u64> {
        // The orders have no `display_qty`, which Kraken requires of an iceberg order
        if params
            .orders
            .iter()
            .any(|order| order.order_type == KrakenOrderType::Iceberg)
        {
            anyhow::bail!("Iceberg orders are not supported on the Kraken WS batch path; use REST");
        }

        self.send(
            KrakenWsRequest {
                method: KrakenWsMethod::BatchAdd,
                params: Some(KrakenWsParams::BatchAdd(params)),
                req_id: None,
            },
            identity,
            ts_now_ns,
        )
    }

    fn send(
        self: &Arc<Self>,
        mut envelope: KrakenWsRequest,
        mut identity: PendingRequest,
        ts_now_ns: u64,
    ) -> anyhow::Result<u64> {
        let req_id = self.next_req_id();
        envelope.req_id = Some(req_id);
        identity.ts_sent_ns = ts_now_ns;

        let payload = SecretString::from(
            serde_json::to_string(&envelope)
                .map_err(|e| anyhow::anyhow!("serialize WS order request: {e}"))?,
        );

        let cmd_tx = self
            .cmd_tx()
            .ok_or_else(|| anyhow::anyhow!("WS handler command sender unavailable"))?;

        self.record_request(req_id, identity);
        if let Err(e) = cmd_tx.send(SpotHandlerCommand::SendOrderRequest { req_id, payload }) {
            self.remove_request(req_id);
            anyhow::bail!("handler command channel closed: {e}");
        }

        let state_for_timeout = Arc::downgrade(self);
        let task_spawner = self.task_spawner.read().clone();
        let cancel = task_spawner.cancellation_token();
        let timeout = self.timeout;

        if let Err(e) = task_spawner.spawn(async move {
            tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    if let Some(state) = state_for_timeout.upgrade() {
                        state.remove_request(req_id);
                    }
                }
                () = tokio::time::sleep(timeout) => {
                    let Some(state) = state_for_timeout.upgrade() else {
                        return;
                    };

                    if let Some(pending) = state.pending.get(&req_id).map(|pending| pending.clone()) {
                        if cancel.is_cancelled() {
                            state.remove_request(req_id);
                            return;
                        }

                        let ts_timeout_ns = state.clock.get_time_ns().as_u64();
                        log::warn!(
                            "Kraken WS response timeout req_id={req_id} op={:?} cl_ord_ids={:?} \
                             ts_timeout_ns={ts_timeout_ns}; awaiting definitive venue evidence",
                            pending.operation,
                            pending.client_order_ids,
                        );
                        state.handle_timeout(req_id, &pending);
                    }
                }
            }
        }) {
            log::warn!(
                "Kraken order request {req_id} was sent without a local timeout task: {e}; \
                 awaiting definitive venue evidence"
            );
        }

        Ok(req_id)
    }

    pub(crate) fn replace_submission(
        &self,
        client_order_id: ClientOrderId,
        register: impl FnOnce(),
    ) {
        let mut requests = self.submit_requests.lock();
        requests.remove(&client_order_id);
        register();
    }

    pub(crate) fn record_rest_submission(
        &self,
        client_order_ids: impl IntoIterator<Item = ClientOrderId>,
    ) -> u64 {
        let request_id = self.next_req_id();
        self.submit_requests
            .lock()
            .extend(client_order_ids.into_iter().map(|id| (id, request_id)));
        request_id
    }

    pub(crate) fn settle_rest_submission(
        &self,
        request_id: u64,
        client_order_id: ClientOrderId,
        settle: impl FnOnce(),
    ) {
        let mut requests = self.submit_requests.lock();
        if requests.get(&client_order_id) == Some(&request_id) {
            requests.remove(&client_order_id);
            settle();
        }
    }

    fn record_request(&self, req_id: u64, pending: PendingRequest) {
        let mut requests = self.submit_requests.lock();

        if matches!(
            pending.operation,
            PendingOperation::Submit | PendingOperation::BatchAdd
        ) {
            for &client_order_id in &pending.client_order_ids {
                requests.insert(client_order_id, req_id);
            }
        }

        self.pending.insert(req_id, pending);
    }

    fn remove_request(&self, req_id: u64) {
        let mut requests = self.submit_requests.lock();

        if let Some((_, pending)) = self.pending.remove(&req_id) {
            for client_order_id in pending.client_order_ids {
                if requests.get(&client_order_id) == Some(&req_id) {
                    requests.remove(&client_order_id);
                }
            }
        }
    }

    /// Routes an order-method WebSocket response to the correct event emitter.
    ///
    /// `ts_event_ns` is the local receipt time. Kraken's `time_in`/`time_out`
    /// are ignored to keep event ordering monotonic against the local clock.
    /// Timed-out requests remain correlated until a definitive response arrives.
    pub fn handle_response(
        &self,
        response: &KrakenWsOrderResponse,
        ts_event_ns: u64,
        link_order: &impl Fn(VenueOrderId, ClientOrderId),
    ) {
        let req_id = match response.req_id {
            Some(id) => id,
            None => {
                log::warn!(
                    "Kraken WS order response without req_id method={:?} success={}",
                    response.method,
                    response.success,
                );
                return;
            }
        };

        let Some(pending) = self.pending.get(&req_id) else {
            log::debug!("Kraken WS response without pending request req_id={req_id}");
            return;
        };

        let expected_method = pending_op_to_method(pending.operation);
        if response.method != expected_method {
            log::error!(
                "Kraken WS response method {:?} mismatched pending op {:?} req_id={req_id}",
                response.method,
                pending.operation,
            );
            return;
        }

        drop(pending);

        let Some((_, pending)) = self.pending.remove(&req_id) else {
            log::debug!("Kraken WS duplicate response req_id={req_id}");
            return;
        };

        let mut requests = self.submit_requests.lock();
        let mut is_current = |client_order_id| {
            if requests.get(&client_order_id) != Some(&req_id) {
                return false;
            }

            requests.remove(&client_order_id);
            true
        };

        match (pending.operation, response.success) {
            (PendingOperation::Submit, _) => {
                self.handle_submit_response(
                    &pending,
                    response,
                    ts_event_ns,
                    link_order,
                    &mut is_current,
                );
            }
            (PendingOperation::Amend, true) => {
                self.emit_order_updated(&pending, response, ts_event_ns);
            }
            (PendingOperation::Amend, false) => {
                self.emit_order_modify_rejected(&pending, response, ts_event_ns);
            }
            (PendingOperation::Cancel, true) => {
                log::debug!(
                    "Kraken WS cancel ack req_id={req_id} cl_ord_ids={:?}",
                    pending.client_order_ids,
                );
            }
            (PendingOperation::Cancel, false) => {
                self.emit_order_cancel_rejected(&pending, response, ts_event_ns);
            }
            (PendingOperation::BatchAdd, _) => {
                self.handle_batch_add_response(
                    req_id,
                    &pending,
                    response,
                    ts_event_ns,
                    link_order,
                    &mut is_current,
                );
            }
        }
    }

    fn handle_timeout(&self, req_id: u64, pending: &PendingRequest) {
        match pending.operation {
            PendingOperation::Submit | PendingOperation::BatchAdd => {
                let requests = self.submit_requests.lock();
                let current: Vec<_> = pending
                    .client_order_ids
                    .iter()
                    .copied()
                    .filter(|id| requests.get(id) == Some(&req_id))
                    .collect();

                if !current.is_empty() {
                    self.send_compensating_cancel(&current);
                }
            }
            PendingOperation::Amend | PendingOperation::Cancel => {}
        }
    }

    pub(crate) fn clear(&self) {
        let mut requests = self.submit_requests.lock();
        requests.clear();
        self.pending.clear();
    }

    pub(crate) fn reset_task_spawner(&self, task_spawner: TaskSpawner) {
        *self.task_spawner.write() = task_spawner;
    }

    /// Sends a best-effort `cancel_order` over the WebSocket after a Submit or
    /// `BatchAdd` request has timed out, defending against the case where the
    /// venue accepted the order but the response was delayed past the
    /// configured timeout window.
    ///
    /// Fire-and-forget: the response is silently dropped because no `pending`
    /// entry is registered for the cancel `req_id`. If the auth token is not
    /// available or the command channel is closed the cancel is skipped and
    /// the original request remains resolvable by a late response or
    /// reconciliation.
    fn send_compensating_cancel(&self, cl_ord_ids: &[ClientOrderId]) {
        let Some(token) = self
            .auth_token
            .try_read()
            .ok()
            .and_then(|guard| guard.clone())
        else {
            log::warn!(
                "Submit timeout: no auth token for compensating cancel cl_ord_ids={cl_ord_ids:?}; \
                 relying on reconciliation to recover any orphan order",
            );
            return;
        };

        let req_id = self.next_req_id();

        let params = KrakenWsCancelOrderParams {
            token,
            order_id: None,
            cl_ord_id: Some(cl_ord_ids.iter().map(truncate_cl_ord_id).collect()),
        };

        let envelope = KrakenWsRequest {
            method: KrakenWsMethod::CancelOrder,
            params: Some(KrakenWsParams::CancelOrder(params)),
            req_id: Some(req_id),
        };

        let payload = match serde_json::to_string(&envelope) {
            Ok(payload) => SecretString::from(payload),
            Err(e) => {
                log::warn!("Submit timeout: compensating cancel serialize failed: {e}");
                return;
            }
        };

        let Some(cmd_tx) = self.cmd_tx() else {
            log::warn!(
                "Submit timeout: compensating cancel sender unavailable cl_ord_ids={cl_ord_ids:?}; \
                 relying on reconciliation to recover any orphan order",
            );
            return;
        };

        if let Err(e) = cmd_tx.send(SpotHandlerCommand::SendOrderRequest { req_id, payload }) {
            log::warn!(
                "Submit timeout: compensating cancel channel closed: {e}; \
                 relying on reconciliation to recover any orphan order",
            );
        } else {
            log::debug!(
                "Submit timeout: compensating cancel sent req_id={req_id} cl_ord_ids={cl_ord_ids:?}",
            );
        }
    }

    fn handle_submit_response(
        &self,
        pending: &PendingRequest,
        response: &KrakenWsOrderResponse,
        ts_event_ns: u64,
        link_order: &impl Fn(VenueOrderId, ClientOrderId),
        is_current: &mut impl FnMut(ClientOrderId) -> bool,
    ) {
        let Some(client_order_id) = pending.client_order_ids.first().copied() else {
            log::error!("Kraken WS add_order response without client_order_id");
            return;
        };

        if !is_current(client_order_id) {
            return;
        }

        if response.success {
            let order_id = response
                .result
                .as_ref()
                .and_then(KrakenWsOrderResponseResult::order)
                .and_then(|r| r.order_id.as_deref());
            self.emit_order_accepted(
                client_order_id,
                order_id,
                ts_event_ns,
                pending.command_id,
                link_order,
            );
        } else {
            self.emit_order_rejected(
                client_order_id,
                response.error.as_deref(),
                ts_event_ns,
                pending.command_id,
            );
        }
    }

    fn emit_order_accepted(
        &self,
        client_order_id: ClientOrderId,
        order_id: Option<&str>,
        ts_event_ns: u64,
        causation_id: Option<UUID4>,
        link_order: &impl Fn(VenueOrderId, ClientOrderId),
    ) {
        if self
            .dispatch_state
            .lookup_identity(&client_order_id)
            .is_none()
        {
            log::warn!(
                "Kraken WS add_order response for untracked order client_order_id={client_order_id}",
            );
            return;
        }

        let Ok(venue_order_id) = order_id
            .map(|id| {
                parse_venue_order_id(
                    id,
                    format_args!("WS add_order response for {client_order_id}"),
                )
            })
            .transpose()
            .inspect_err(|e| log::error!("{e}"))
        else {
            return;
        };

        let Some(venue_order_id) = venue_order_id else {
            log::error!(
                "Kraken WS add_order success without order_id client_order_id={client_order_id}",
            );
            return;
        };

        let accepted = self.dispatch_state.accept_pending_submission(
            venue_order_id.as_str(),
            client_order_id,
            |identity| {
                let event = OrderAccepted::new(
                    self.trader_id,
                    identity.strategy_id,
                    identity.instrument_id,
                    client_order_id,
                    venue_order_id,
                    self.account_id,
                    UUID4::new(),
                    ts_event_ns.into(),
                    ts_event_ns.into(),
                    false,
                    causation_id,
                );

                self.emitter
                    .send_order_event(OrderEventAny::Accepted(event));
            },
        );

        if accepted {
            link_order(venue_order_id, client_order_id);
        }
    }

    fn emit_order_rejected(
        &self,
        client_order_id: ClientOrderId,
        reason: Option<&str>,
        ts_event_ns: u64,
        causation_id: Option<UUID4>,
    ) {
        self.dispatch_state
            .reject_pending_submission(&client_order_id, |identity| {
                let Some(identity) = identity else {
                    log::warn!(
                        "Kraken WS add_order rejection for untracked order client_order_id={client_order_id}",
                    );
                    return;
                };

                let reason = reason.filter(|s| !s.is_empty()).unwrap_or("UNKNOWN");

                let event = OrderRejected::new(
                    self.trader_id,
                    identity.strategy_id,
                    identity.instrument_id,
                    client_order_id,
                    self.account_id,
                    Ustr::from(reason),
                    UUID4::new(),
                    ts_event_ns.into(),
                    ts_event_ns.into(),
                    false,
                    false,
                    causation_id,
                );

                self.emitter
                    .send_order_event(OrderEventAny::Rejected(event));
            });
    }

    fn emit_order_updated(
        &self,
        pending: &PendingRequest,
        response: &KrakenWsOrderResponse,
        ts_event_ns: u64,
    ) {
        let Some(client_order_id) = pending.client_order_ids.first().copied() else {
            log::error!("Kraken WS amend_order response without client_order_id");
            return;
        };

        let Some(identity) = self.dispatch_state.lookup_identity(&client_order_id) else {
            log::warn!(
                "Kraken WS amend_order response for untracked order client_order_id={client_order_id}",
            );
            return;
        };

        // An invalid ID is not an absent one: the outcome is ambiguous, so the pending ID must not
        // vouch for it and the executions feed or reconciliation acknowledges the amend.
        let Ok(venue_order_id) = response
            .result
            .as_ref()
            .and_then(KrakenWsOrderResponseResult::order)
            .and_then(|r| r.order_id.as_deref())
            .map(|id| {
                parse_venue_order_id(
                    id,
                    format_args!("WS amend_order response for {client_order_id}"),
                )
            })
            .transpose()
            .inspect_err(|e| log::error!("{e}"))
        else {
            return;
        };

        let venue_order_id =
            venue_order_id.or_else(|| pending.venue_order_ids.first().copied().flatten());

        let quantity = pending.new_quantity.unwrap_or(identity.quantity);

        if pending.new_quantity.is_some() {
            self.dispatch_state
                .update_identity_quantity(&client_order_id, quantity);
        }

        self.dispatch_state.record_sent_prices(
            client_order_id,
            pending.new_price,
            pending.new_trigger_price,
        );

        let event = OrderUpdated::new(
            self.trader_id,
            identity.strategy_id,
            identity.instrument_id,
            client_order_id,
            quantity,
            UUID4::new(),
            ts_event_ns.into(),
            ts_event_ns.into(),
            false,
            venue_order_id,
            Some(self.account_id),
            pending.new_price,
            pending.new_trigger_price,
            None,
            false,
            pending.command_id,
        );

        self.emitter.send_order_event(OrderEventAny::Updated(event));
    }

    fn emit_order_modify_rejected(
        &self,
        pending: &PendingRequest,
        response: &KrakenWsOrderResponse,
        ts_event_ns: u64,
    ) {
        let Some(client_order_id) = pending.client_order_ids.first().copied() else {
            log::error!("Kraken WS amend_order rejection without client_order_id");
            return;
        };

        let Some(identity) = self.dispatch_state.lookup_identity(&client_order_id) else {
            log::debug!(
                "Kraken WS amend_order rejection for untracked order client_order_id={client_order_id}",
            );
            return;
        };

        let venue_order_id = pending.venue_order_ids.first().copied().flatten();
        let reason = response
            .error
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("UNKNOWN");

        let event = OrderModifyRejected::new(
            self.trader_id,
            identity.strategy_id,
            identity.instrument_id,
            client_order_id,
            Ustr::from(reason),
            UUID4::new(),
            ts_event_ns.into(),
            ts_event_ns.into(),
            false,
            venue_order_id,
            Some(self.account_id),
            pending.command_id,
        );

        self.emitter
            .send_order_event(OrderEventAny::ModifyRejected(event));
    }

    fn emit_order_cancel_rejected(
        &self,
        pending: &PendingRequest,
        response: &KrakenWsOrderResponse,
        ts_event_ns: u64,
    ) {
        let Some(client_order_id) = pending.client_order_ids.first().copied() else {
            log::error!("Kraken WS cancel_order rejection without client_order_id");
            return;
        };

        let Some(identity) = self.dispatch_state.lookup_identity(&client_order_id) else {
            log::debug!(
                "Kraken WS cancel_order rejection for untracked order client_order_id={client_order_id}",
            );
            return;
        };

        let venue_order_id = pending.venue_order_ids.first().copied().flatten();
        let reason = response
            .error
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("UNKNOWN");

        let event = OrderCancelRejected::new(
            self.trader_id,
            identity.strategy_id,
            identity.instrument_id,
            client_order_id,
            Ustr::from(reason),
            UUID4::new(),
            ts_event_ns.into(),
            ts_event_ns.into(),
            false,
            venue_order_id,
            Some(self.account_id),
            pending.command_id,
        );

        self.emitter
            .send_order_event(OrderEventAny::CancelRejected(event));
    }

    fn handle_batch_add_response(
        &self,
        req_id: u64,
        pending: &PendingRequest,
        response: &KrakenWsOrderResponse,
        ts_event_ns: u64,
        link_order: &impl Fn(VenueOrderId, ClientOrderId),
        is_current: &mut impl FnMut(ClientOrderId) -> bool,
    ) {
        if let Some(KrakenWsOrderResponseResult::Batch(orders)) = &response.result {
            self.handle_batch_add_acks(
                req_id,
                pending,
                response.success,
                orders,
                ts_event_ns,
                link_order,
                is_current,
            );
            return;
        }

        let per_order = response
            .result
            .as_ref()
            .and_then(KrakenWsOrderResponseResult::order)
            .and_then(|r| r.orders.as_deref())
            .unwrap_or_default();
        let legs_sent = pending.client_order_ids.len();
        let legs_received = per_order.len();
        let positions_match = batch_positions_match(
            per_order.iter().map(|order| order.cl_ord_id.as_deref()),
            &pending.client_order_ids,
        );

        for (idx, &client_order_id) in pending.client_order_ids.iter().enumerate() {
            if !is_current(client_order_id) {
                continue;
            }

            let result = match_batch_leg(
                &pending.client_order_ids,
                idx,
                per_order,
                |order| order.cl_ord_id.as_deref(),
                positions_match,
            );

            match result {
                Some(leg) if leg.success => {
                    let order_id = leg.order_id.as_deref().or_else(|| {
                        pending
                            .venue_order_ids
                            .get(idx)?
                            .as_ref()
                            .map(VenueOrderId::as_str)
                    });

                    self.emit_order_accepted(
                        client_order_id,
                        order_id,
                        ts_event_ns,
                        pending.command_id,
                        link_order,
                    );
                }
                Some(leg) => {
                    let reason = leg.error.as_deref().or(response.error.as_deref());
                    self.emit_order_rejected(
                        client_order_id,
                        reason,
                        ts_event_ns,
                        pending.command_id,
                    );
                }
                None if !response.success && per_order.is_empty() => {
                    self.emit_order_rejected(
                        client_order_id,
                        response.error.as_deref(),
                        ts_event_ns,
                        pending.command_id,
                    );
                }
                None => {
                    log::warn!(
                        "Kraken WS batch_add response missing per-leg result for \
                         client_order_id={client_order_id} (req_id={req_id}, legs_sent={legs_sent}, \
                         legs_received={legs_received}), awaiting venue evidence",
                    );
                }
            }
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn handle_batch_add_acks(
        &self,
        req_id: u64,
        pending: &PendingRequest,
        success: bool,
        orders: &[KrakenWsBatchOrderAck],
        ts_event_ns: u64,
        link_order: &impl Fn(VenueOrderId, ClientOrderId),
        is_current: &mut impl FnMut(ClientOrderId) -> bool,
    ) {
        if !success {
            for &client_order_id in &pending.client_order_ids {
                is_current(client_order_id);
            }

            log::warn!(
                "Kraken WS failed batch_add response carries result array req_id={req_id}, awaiting venue evidence"
            );
            return;
        }

        let client_order_ids = &pending.client_order_ids;
        let positions_match = batch_positions_match(
            orders.iter().map(|order| order.cl_ord_id.as_deref()),
            client_order_ids,
        );

        for (idx, &client_order_id) in client_order_ids.iter().enumerate() {
            if !is_current(client_order_id) {
                continue;
            }

            let result = match_batch_leg(
                client_order_ids,
                idx,
                orders,
                |order| order.cl_ord_id.as_deref(),
                positions_match,
            );

            let order_id = result
                .filter(|leg| leg.error.is_none())
                .and_then(|leg| leg.order_id.as_deref());

            let Some(order_id) = order_id else {
                log::warn!(
                    "Kraken WS batch_add response gives no definitive outcome for \
                     client_order_id={client_order_id} req_id={req_id}, awaiting venue evidence",
                );
                continue;
            };

            self.emit_order_accepted(
                client_order_id,
                Some(order_id),
                ts_event_ns,
                pending.command_id,
                link_order,
            );
        }
    }
}

fn match_batch_leg<'a, T>(
    client_order_ids: &[ClientOrderId],
    index: usize,
    results: &'a [T],
    echo_of: impl Fn(&T) -> Option<&str>,
    positions_match: bool,
) -> Option<&'a T> {
    let echo = truncate_cl_ord_id(&client_order_ids[index]);
    let shared_echo = client_order_ids
        .iter()
        .enumerate()
        .any(|(other, id)| other != index && truncate_cl_ord_id(id) == echo);
    let mut matching = results
        .iter()
        .filter(|result| echo_of(result) == Some(echo.as_str()));

    let positional_result = positions_match.then(|| &results[index]);
    match (matching.next(), matching.next()) {
        (None, _) => positional_result,
        (Some(result), None) if !shared_echo => Some(result),
        _ => None,
    }
}

fn batch_positions_match<'a>(
    echoed_ids: impl ExactSizeIterator<Item = Option<&'a str>>,
    client_order_ids: &[ClientOrderId],
) -> bool {
    echoed_ids.len() == client_order_ids.len()
        && echoed_ids
            .zip(client_order_ids)
            .all(|(echo, id)| echo.is_none_or(|echo| echo == truncate_cl_ord_id(id)))
}

fn pending_op_to_method(op: PendingOperation) -> KrakenWsMethod {
    match op {
        PendingOperation::Submit => KrakenWsMethod::AddOrder,
        PendingOperation::Amend => KrakenWsMethod::AmendOrder,
        PendingOperation::Cancel => KrakenWsMethod::CancelOrder,
        PendingOperation::BatchAdd => KrakenWsMethod::BatchAdd,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU64;

    use nautilus_common::messages::ExecutionEvent;
    use nautilus_core::{AtomicMap, string::secret::REDACTED};
    use nautilus_live::task::TaskGroup;
    use nautilus_model::{
        enums::{AccountType, OrderSide, OrderType},
        identifiers::{AccountId, ClientOrderId, InstrumentId, StrategyId, Symbol, TraderId},
        instruments::{CurrencyPair, InstrumentAny},
        types::{Currency, Price, Quantity},
    };
    use rstest::rstest;
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;

    use super::*;
    use crate::{
        common::enums::{KrakenOrderSide, KrakenOrderType},
        websocket::{
            dispatch::{OrderIdentity, spot},
            spot_v2::messages::{
                KrakenWsAddOrderParams, KrakenWsAmendOrderParams, KrakenWsBatchAddOrder,
                KrakenWsBatchAddParams, KrakenWsBatchOrderResult, KrakenWsCancelOrderParams,
                KrakenWsConditionalParams, KrakenWsExecutionData, KrakenWsOrderResponse,
                KrakenWsOrderResult,
            },
        },
    };

    impl OrderRequestState {
        pub(super) fn pending_len(&self) -> usize {
            self.pending.len()
        }
    }

    const CLIENT_ORDER_ID: &str = "O-1";
    const VENUE_ORDER_ID: &str = "O-VENUE";
    const INSTRUMENT_ID: &str = "BTCUSD.KRAKEN";

    pub(super) struct Harness {
        pub(super) state: Arc<OrderRequestState>,
        pub(super) cmd_rx: tokio::sync::mpsc::UnboundedReceiver<SpotHandlerCommand>,
        pub(super) event_rx: tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
        pub(super) dispatch_state: Arc<WsDispatchState>,
        pub(super) auth_token: Arc<tokio::sync::RwLock<Option<SecretString>>>,
        pub(super) pending_tasks: TaskGroup,
        pub(super) cmd_tx_handle:
            Arc<tokio::sync::RwLock<tokio::sync::mpsc::UnboundedSender<SpotHandlerCommand>>>,
    }

    impl Harness {
        fn handle_response(&self, response: &KrakenWsOrderResponse, ts_event_ns: u64) {
            self.state
                .handle_response(response, ts_event_ns, &|venue_id, client_id| {
                    self.dispatch_state
                        .bind_pending_submission(venue_id.as_str(), client_id);
                });
        }

        fn recv_event(&mut self) -> OrderEventAny {
            match self.event_rx.try_recv().expect("Expected an order event") {
                ExecutionEvent::Order(event) => event,
                event => panic!("Expected order event, was {event:?}"),
            }
        }
    }

    pub(super) fn make_harness(timeout_ms: u64) -> Harness {
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel();
        let counter = Arc::new(AtomicU64::new(0));
        let dispatch_state = Arc::new(WsDispatchState::new());
        let auth_token = Arc::new(tokio::sync::RwLock::new(None));
        let pending_tasks = TaskGroup::new();
        let pending_spawner = pending_tasks.spawner().expect("pending task spawner");
        let cmd_tx_handle = Arc::new(tokio::sync::RwLock::new(cmd_tx));
        let clock = nautilus_core::time::get_atomic_clock_realtime();
        let trader_id = TraderId::new("TESTER-001");
        let account_id = AccountId::new("KRAKEN-001");
        let mut emitter =
            ExecutionEventEmitter::new(clock, trader_id, account_id, AccountType::Cash, None);
        emitter.set_sender(event_tx);

        let state = Arc::new(OrderRequestState::new(
            Arc::clone(&cmd_tx_handle),
            emitter,
            Arc::clone(&dispatch_state),
            counter,
            Duration::from_millis(timeout_ms),
            trader_id,
            account_id,
            Arc::clone(&auth_token),
            pending_spawner,
            clock,
        ));

        Harness {
            state,
            cmd_rx,
            event_rx,
            dispatch_state,
            auth_token,
            pending_tasks,
            cmd_tx_handle,
        }
    }

    #[rstest]
    #[tokio::test]
    async fn debug_redacts_auth_token() {
        let harness = make_harness(100);
        *harness.auth_token.write().await =
            Some(SecretString::from("kraken-auth-token".to_string()));

        let debug = format!("{:?}", harness.state);

        assert!(debug.contains(REDACTED));
        assert!(!debug.contains("kraken-auth-token"));
    }

    fn register_default_identity(dispatch_state: &WsDispatchState, cl_ord_id: ClientOrderId) {
        dispatch_state.register_identity(
            cl_ord_id,
            OrderIdentity {
                strategy_id: StrategyId::new("S-1"),
                instrument_id: InstrumentId::from(INSTRUMENT_ID),
                order_side: OrderSide::Buy,
                order_type: OrderType::Limit,
                quantity: Quantity::from("0.001"),
            },
        );
    }

    fn make_state(
        timeout_ms: u64,
    ) -> (
        Arc<OrderRequestState>,
        tokio::sync::mpsc::UnboundedReceiver<SpotHandlerCommand>,
    ) {
        let harness = make_harness(timeout_ms);
        (harness.state, harness.cmd_rx)
    }

    fn make_identity(op: PendingOperation) -> PendingRequest {
        PendingRequest {
            operation: op,
            client_order_ids: vec![ClientOrderId::from(CLIENT_ORDER_ID)],
            venue_order_ids: vec![None],
            command_id: None,
            ts_sent_ns: 0,
            new_quantity: None,
            new_price: None,
            new_trigger_price: None,
        }
    }

    fn make_add_order_params(token: &str) -> KrakenWsAddOrderParams {
        KrakenWsAddOrderParams {
            order_type: KrakenOrderType::Limit,
            side: KrakenOrderSide::Buy,
            order_qty: dec!(0.001),
            symbol: "BTC/USD".to_string(),
            token: SecretString::from(token),
            limit_price: Some(dec!(50000)),
            time_in_force: None,
            expire_time: None,
            cl_ord_id: Some(CLIENT_ORDER_ID.to_string()),
            post_only: None,
            reduce_only: None,
            leverage: None,
            trigger: None,
            conditional: None,
        }
    }

    #[rstest]
    fn test_next_req_id_is_monotonic() {
        let (state, _rx) = make_state(1_000);
        let a = state.next_req_id();
        let b = state.next_req_id();
        let c = state.next_req_id();
        assert!(b > a && c > b);
    }

    #[rstest]
    fn test_submit_registers_pending_and_sends_command() {
        let (state, mut rx) = make_state(60_000);
        let identity = make_identity(PendingOperation::Submit);

        let params = KrakenWsAddOrderParams {
            order_type: KrakenOrderType::Limit,
            side: KrakenOrderSide::Buy,
            order_qty: dec!(0.001),
            symbol: "BTC/USD".to_string(),
            token: SecretString::from("test-token"),
            limit_price: Some(dec!(50000)),
            time_in_force: None,
            expire_time: None,
            cl_ord_id: Some("O-1".to_string()),
            post_only: None,
            reduce_only: None,
            leverage: None,
            trigger: None,
            conditional: None,
        };

        let req_id = state.submit(params, identity, 1).expect("submit ok");
        assert_eq!(state.pending_len(), 1);

        let cmd = rx.try_recv().expect("cmd queued");
        match cmd {
            SpotHandlerCommand::SendOrderRequest {
                req_id: rid,
                payload,
            } => {
                assert_eq!(rid, req_id);
                assert!(payload.expose_secret().contains("\"add_order\""));
                assert!(
                    payload
                        .expose_secret()
                        .contains(&format!("\"req_id\":{req_id}")),
                );
            }
            _ => panic!("wrong cmd variant"),
        }
    }

    /// An `add_order` request cannot state a display quantity, so an iceberg order fails before it is
    /// sent or awaits a response.
    #[rstest]
    fn test_submit_rejects_an_iceberg_order() {
        let (state, mut rx) = make_state(60_000);

        let params = KrakenWsAddOrderParams {
            order_type: KrakenOrderType::Iceberg,
            ..make_add_order_params("TKN")
        };

        let error = state
            .submit(params, make_identity(PendingOperation::Submit), 1)
            .expect_err("an iceberg order must not be sent");

        assert!(
            error.to_string().contains("Iceberg"),
            "unexpected error: {error}"
        );
        assert_eq!(state.pending_len(), 0);
        assert!(rx.try_recv().is_err());
    }

    /// A limit order carrying a close order of a type Kraken does not support for one fails before
    /// it is sent or awaits a response.
    #[rstest]
    #[case::market(KrakenOrderType::Market, None)]
    #[case::settle_position(KrakenOrderType::SettlePosition, None)]
    #[case::iceberg(KrakenOrderType::Iceberg, Some(dec!(51000)))]
    fn test_submit_rejects_an_unsupported_conditional_close_order_type(
        #[case] order_type: KrakenOrderType,
        #[case] limit_price: Option<Decimal>,
    ) {
        let (state, mut rx) = make_state(60_000);

        let params = KrakenWsAddOrderParams {
            conditional: Some(KrakenWsConditionalParams {
                order_type,
                limit_price,
                trigger_price: None,
            }),
            ..make_add_order_params("TKN")
        };

        let error = state
            .submit(params, make_identity(PendingOperation::Submit), 1)
            .expect_err("the close order must not be sent");

        assert!(
            error
                .to_string()
                .contains(&format!("{order_type} conditional close")),
            "unexpected error: {error}"
        );
        assert_eq!(state.pending_len(), 0);
        assert!(rx.try_recv().is_err());
    }

    /// A conditional close order of each type Kraken supports for one is sent with its parent and
    /// its prices.
    #[rstest]
    #[case::limit(
        KrakenOrderType::Limit,
        Some(dec!(49000)),
        None,
        r#"{"order_type":"limit","limit_price":49000}"#
    )]
    #[case::stop_loss(
        KrakenOrderType::StopLoss,
        None,
        Some(dec!(49100)),
        r#"{"order_type":"stop-loss","trigger_price":49100}"#
    )]
    #[case::stop_loss_limit(
        KrakenOrderType::StopLossLimit,
        Some(dec!(49000)),
        Some(dec!(49100)),
        r#"{"order_type":"stop-loss-limit","limit_price":49000,"trigger_price":49100}"#
    )]
    #[case::take_profit(
        KrakenOrderType::TakeProfit,
        None,
        Some(dec!(50900)),
        r#"{"order_type":"take-profit","trigger_price":50900}"#
    )]
    #[case::take_profit_limit(
        KrakenOrderType::TakeProfitLimit,
        Some(dec!(51000)),
        Some(dec!(50900)),
        r#"{"order_type":"take-profit-limit","limit_price":51000,"trigger_price":50900}"#
    )]
    #[case::trailing_stop(
        KrakenOrderType::TrailingStop,
        None,
        Some(dec!(100)),
        r#"{"order_type":"trailing-stop","trigger_price":100}"#
    )]
    #[case::trailing_stop_limit(
        KrakenOrderType::TrailingStopLimit,
        Some(dec!(10)),
        Some(dec!(100)),
        r#"{"order_type":"trailing-stop-limit","limit_price":10,"trigger_price":100}"#
    )]
    fn test_submit_sends_a_supported_conditional_close_order_type(
        #[case] order_type: KrakenOrderType,
        #[case] limit_price: Option<Decimal>,
        #[case] trigger_price: Option<Decimal>,
        #[case] expected_conditional: &str,
    ) {
        let (state, mut rx) = make_state(60_000);

        let params = KrakenWsAddOrderParams {
            conditional: Some(KrakenWsConditionalParams {
                order_type,
                limit_price,
                trigger_price,
            }),
            ..make_add_order_params("TKN")
        };

        state
            .submit(params, make_identity(PendingOperation::Submit), 1)
            .expect("the close order must be sent");

        assert_eq!(state.pending_len(), 1);

        match rx.try_recv().expect("cmd queued") {
            SpotHandlerCommand::SendOrderRequest { payload, .. } => {
                let expected = format!("\"conditional\":{expected_conditional}");
                assert!(
                    payload.expose_secret().contains(&expected),
                    "unexpected payload: {}",
                    payload.expose_secret()
                );
            }
            _ => panic!("wrong cmd variant"),
        }
    }

    #[tokio::test]
    async fn test_submit_uses_swapped_command_sender() {
        // Regression: dispatcher built before connect() must observe the
        // live cmd_tx after the swap, not the dropped placeholder.
        let harness = make_harness(60_000);

        drop(harness.cmd_rx);
        let (new_cmd_tx, mut new_cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        *harness.cmd_tx_handle.write().await = new_cmd_tx;

        let params = KrakenWsAddOrderParams {
            order_type: KrakenOrderType::Limit,
            side: KrakenOrderSide::Buy,
            order_qty: dec!(0.001),
            symbol: "BTC/USD".to_string(),
            token: SecretString::from("TKN"),
            limit_price: Some(dec!(50000)),
            time_in_force: None,
            expire_time: None,
            cl_ord_id: Some(CLIENT_ORDER_ID.to_string()),
            post_only: None,
            reduce_only: None,
            leverage: None,
            trigger: None,
            conditional: None,
        };

        let identity = make_identity(PendingOperation::Submit);

        harness
            .state
            .submit(params, identity, 1)
            .expect("submit must succeed via the swapped sender");

        let cmd = new_cmd_rx
            .try_recv()
            .expect("swapped receiver must observe the order");

        match cmd {
            SpotHandlerCommand::SendOrderRequest { payload, .. } => {
                assert!(payload.expose_secret().contains("\"add_order\""));
            }
            other => panic!("expected SendOrderRequest, was {other:?}"),
        }
    }

    #[rstest]
    fn test_amend_sends_amend_order_envelope() {
        let (state, mut rx) = make_state(60_000);

        let params = KrakenWsAmendOrderParams {
            order_id: Some("O-VENUE".to_string()),
            cl_ord_id: None,
            order_qty: Some(dec!(0.005)),
            limit_price: None,
            trigger_price: None,
            token: SecretString::from("TKN"),
        };

        let identity = PendingRequest {
            operation: PendingOperation::Amend,
            client_order_ids: vec![ClientOrderId::from("O-1")],
            venue_order_ids: vec![Some(VenueOrderId::from("O-VENUE"))],
            command_id: None,
            ts_sent_ns: 0,
            new_quantity: None,
            new_price: None,
            new_trigger_price: None,
        };

        let _ = state.amend(params, identity, 1).expect("amend ok");
        let cmd = rx.try_recv().unwrap();
        if let SpotHandlerCommand::SendOrderRequest { payload, .. } = cmd {
            assert!(payload.expose_secret().contains("\"amend_order\""));
        } else {
            panic!("wrong variant");
        }
    }

    #[rstest]
    fn test_cancel_sends_cancel_order_envelope() {
        let (state, mut rx) = make_state(60_000);

        let params = KrakenWsCancelOrderParams {
            order_id: Some(vec!["O-VENUE".to_string()]),
            cl_ord_id: None,
            token: SecretString::from("TKN"),
        };

        let identity = PendingRequest {
            operation: PendingOperation::Cancel,
            client_order_ids: vec![ClientOrderId::from("O-1")],
            venue_order_ids: vec![Some(VenueOrderId::from("O-VENUE"))],
            command_id: None,
            ts_sent_ns: 0,
            new_quantity: None,
            new_price: None,
            new_trigger_price: None,
        };

        let _ = state.cancel(params, identity, 1).expect("cancel ok");
        let cmd = rx.try_recv().unwrap();
        if let SpotHandlerCommand::SendOrderRequest { payload, .. } = cmd {
            assert!(payload.expose_secret().contains("\"cancel_order\""));
        } else {
            panic!("wrong variant");
        }
    }

    /// A `batch_add` request cannot state a display quantity, so a batch holding an iceberg order fails
    /// whole before it is sent or awaits a response.
    #[rstest]
    fn test_batch_add_rejects_a_batch_holding_an_iceberg_order() {
        let (state, mut rx) = make_state(60_000);

        let order = |order_type, cl_ord_id: &str| KrakenWsBatchAddOrder {
            order_type,
            side: KrakenOrderSide::Buy,
            order_qty: dec!(0.001),
            limit_price: Some(dec!(50000)),
            cl_ord_id: Some(cl_ord_id.to_string()),
            time_in_force: None,
            expire_time: None,
            post_only: None,
            reduce_only: None,
            leverage: None,
            trigger: None,
        };

        let params = KrakenWsBatchAddParams {
            symbol: "BTC/USD".to_string(),
            orders: vec![
                order(KrakenOrderType::Limit, "O-A"),
                order(KrakenOrderType::Iceberg, "O-B"),
            ],
            token: SecretString::from("TKN"),
        };

        let identity = PendingRequest {
            operation: PendingOperation::BatchAdd,
            client_order_ids: vec![ClientOrderId::from("O-A"), ClientOrderId::from("O-B")],
            venue_order_ids: vec![None, None],
            command_id: None,
            ts_sent_ns: 0,
            new_quantity: None,
            new_price: None,
            new_trigger_price: None,
        };

        let error = state
            .batch_add(params, identity, 1)
            .expect_err("a batch holding an iceberg order must not be sent");

        assert!(
            error.to_string().contains("Iceberg"),
            "unexpected error: {error}"
        );
        assert_eq!(state.pending_len(), 0);
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_batch_add_sends_batch_add_envelope() {
        let (state, mut rx) = make_state(60_000);

        let params = KrakenWsBatchAddParams {
            symbol: "BTC/USD".to_string(),
            orders: vec![],
            token: SecretString::from("TKN"),
        };

        let identity = PendingRequest {
            operation: PendingOperation::BatchAdd,
            client_order_ids: vec![ClientOrderId::from("O-A"), ClientOrderId::from("O-B")],
            venue_order_ids: vec![None, None],
            command_id: None,
            ts_sent_ns: 0,
            new_quantity: None,
            new_price: None,
            new_trigger_price: None,
        };

        let _ = state.batch_add(params, identity, 1).expect("batch ok");
        let cmd = rx.try_recv().unwrap();
        if let SpotHandlerCommand::SendOrderRequest { payload, .. } = cmd {
            assert!(payload.expose_secret().contains("\"batch_add\""));
        } else {
            panic!("wrong variant");
        }
    }

    fn make_response(
        method: KrakenWsMethod,
        success: bool,
        req_id: u64,
        order_id: Option<&str>,
        error: Option<&str>,
    ) -> KrakenWsOrderResponse {
        KrakenWsOrderResponse {
            method,
            req_id: Some(req_id),
            success,
            time_in: None,
            time_out: None,
            error: error.map(str::to_string),
            result: order_id.map(|id| {
                KrakenWsOrderResponseResult::Order(KrakenWsOrderResult {
                    order_id: Some(id.to_string()),
                    cl_ord_id: None,
                    order_userref: None,
                    warning: None,
                    orders: None,
                })
            }),
        }
    }

    #[rstest]
    fn test_handle_response_submit_success_emits_order_accepted() {
        let mut harness = make_harness(60_000);
        let cl_ord_id = ClientOrderId::from(CLIENT_ORDER_ID);
        register_default_identity(&harness.dispatch_state, cl_ord_id);

        let req_id = 42;
        harness
            .state
            .record_request(req_id, make_identity(PendingOperation::Submit));

        let response = make_response(
            KrakenWsMethod::AddOrder,
            true,
            req_id,
            Some(VENUE_ORDER_ID),
            None,
        );
        harness.handle_response(&response, 1_000);

        assert_eq!(harness.state.pending_len(), 0);
        let event = harness.recv_event();
        match event {
            OrderEventAny::Accepted(e) => {
                assert_eq!(e.client_order_id, cl_ord_id);
                assert_eq!(e.venue_order_id.as_str(), VENUE_ORDER_ID);
                assert_eq!(e.account_id.as_str(), "KRAKEN-001");
            }
            other => panic!("expected Accepted, was {other:?}"),
        }
    }

    #[rstest]
    #[case::old_acceptance(true)]
    #[case::old_rejection(false)]
    fn test_late_submit_response_leaves_the_new_order_alone(#[case] success: bool) {
        let mut harness = make_harness(60_000);
        let state = &harness.dispatch_state;
        let cid = ClientOrderId::from(CLIENT_ORDER_ID);
        let old_venue = VENUE_ORDER_ID;
        let new_venue = VenueOrderId::new("V-NEW");
        register_default_identity(state, cid);
        assert!(state.bind_pending_submission(old_venue, cid));
        state.record_closed_order(old_venue);
        state.cleanup_terminal(&cid);
        register_default_identity(state, cid);

        if !success {
            assert!(state.bind_pending_submission(new_venue.as_str(), cid));
            assert!(state.insert_accepted(cid));
        }

        let new_identity = state.lookup_identity(&cid).unwrap();

        let req_id = 42;
        harness
            .state
            .record_request(req_id, make_identity(PendingOperation::Submit));
        let response = make_response(
            KrakenWsMethod::AddOrder,
            success,
            req_id,
            success.then_some(old_venue),
            (!success).then_some("Insufficient funds"),
        );
        harness.handle_response(&response, 1_000);

        assert!(harness.event_rx.try_recv().is_err());
        assert_eq!(state.is_pending_submission(&cid), success);
        assert_eq!(
            state.lookup_identity(&cid).unwrap().quantity,
            new_identity.quantity
        );
        assert_eq!(
            state.lookup_order_client_id(new_venue.as_str()),
            (!success).then_some(cid)
        );
        assert_eq!(state.emitted_accepted.contains(&cid), !success);
    }

    #[rstest]
    fn test_old_rejection_cannot_clear_a_new_pending_submission() {
        let mut harness = make_harness(60_000);
        let state = &harness.dispatch_state;
        let cid = ClientOrderId::from(CLIENT_ORDER_ID);
        let old_request = 42;
        let new_request = 43;
        register_default_identity(state, cid);
        harness
            .state
            .record_request(old_request, make_identity(PendingOperation::Submit));
        harness
            .state
            .replace_submission(cid, || register_default_identity(state, cid));
        harness
            .state
            .record_request(new_request, make_identity(PendingOperation::Submit));
        let rejected = make_response(
            KrakenWsMethod::AddOrder,
            false,
            old_request,
            None,
            Some("Insufficient funds"),
        );
        let accepted = make_response(
            KrakenWsMethod::AddOrder,
            true,
            new_request,
            Some(VENUE_ORDER_ID),
            None,
        );

        harness.handle_response(&rejected, 1_000);
        assert!(harness.event_rx.try_recv().is_err());
        assert!(state.is_pending_submission(&cid));
        harness.handle_response(&accepted, 2_000);

        let OrderEventAny::Accepted(event) = harness.recv_event() else {
            panic!("expected the newer submission's acceptance");
        };

        assert_eq!(
            (event.client_order_id, event.venue_order_id),
            (cid, VenueOrderId::new(VENUE_ORDER_ID))
        );
        assert_eq!(
            harness
                .dispatch_state
                .lookup_order_client_id(VENUE_ORDER_ID),
            Some(cid)
        );
    }

    #[rstest]
    fn test_old_rest_batch_reply_preserves_its_other_leg() {
        let harness = make_harness(60_000);
        let first = ClientOrderId::new("O-FIRST");
        let second = ClientOrderId::new("O-SECOND");
        let old_batch = harness.state.record_rest_submission([first, second]);
        harness.state.replace_submission(first, || {
            register_default_identity(&harness.dispatch_state, first);
        });

        let new_request = harness.state.record_rest_submission([first]);
        let mut settled = Vec::new();
        harness
            .state
            .settle_rest_submission(old_batch, first, || settled.push((old_batch, first)));
        harness
            .state
            .settle_rest_submission(old_batch, second, || settled.push((old_batch, second)));
        harness
            .state
            .settle_rest_submission(new_request, first, || settled.push((new_request, first)));

        assert_eq!(settled, [(old_batch, second), (new_request, first)]);
    }

    /// A success carrying an order ID the model cannot hold proves neither acceptance nor rejection,
    /// so the executions feed or reconciliation resolves the order.
    #[rstest]
    fn test_handle_response_submit_with_an_invalid_order_id_emits_nothing() {
        let mut harness = make_harness(60_000);
        let cl_ord_id = ClientOrderId::from(CLIENT_ORDER_ID);
        register_default_identity(&harness.dispatch_state, cl_ord_id);

        let req_id = 43;
        harness
            .state
            .record_request(req_id, make_identity(PendingOperation::Submit));

        let response = make_response(KrakenWsMethod::AddOrder, true, req_id, Some(""), None);
        harness.handle_response(&response, 1_000);

        assert_eq!(harness.state.pending_len(), 0);
        assert!(harness.event_rx.try_recv().is_err());
        assert!(harness.dispatch_state.lookup_identity(&cl_ord_id).is_some());
    }

    /// An invalid ID differs from an absent one, which falls back to the pending ID: nothing here
    /// proves the amend, so it neither emits an update nor moves the tracked quantity.
    #[rstest]
    fn test_handle_response_amend_with_an_invalid_order_id_emits_nothing() {
        let mut harness = make_harness(60_000);
        let cl_ord_id = ClientOrderId::from(CLIENT_ORDER_ID);
        register_default_identity(&harness.dispatch_state, cl_ord_id);

        let req_id = 44;
        harness.state.record_request(
            req_id,
            PendingRequest {
                operation: PendingOperation::Amend,
                client_order_ids: vec![cl_ord_id],
                venue_order_ids: vec![Some(VenueOrderId::from(VENUE_ORDER_ID))],
                command_id: None,
                ts_sent_ns: 0,
                new_quantity: Some(Quantity::from("0.005")),
                new_price: None,
                new_trigger_price: None,
            },
        );

        let response = make_response(KrakenWsMethod::AmendOrder, true, req_id, Some(""), None);
        harness.handle_response(&response, 3_000);

        assert!(harness.event_rx.try_recv().is_err());
        assert_eq!(
            harness
                .dispatch_state
                .lookup_identity(&cl_ord_id)
                .unwrap()
                .quantity,
            Quantity::from("0.001")
        );
    }

    /// A reply that names no order leaves the pending ID to identify it.
    #[rstest]
    fn test_handle_response_amend_without_an_order_id_uses_the_pending_id() {
        let mut harness = make_harness(60_000);
        let cl_ord_id = ClientOrderId::from(CLIENT_ORDER_ID);
        register_default_identity(&harness.dispatch_state, cl_ord_id);

        let req_id = 45;
        harness.state.record_request(
            req_id,
            PendingRequest {
                operation: PendingOperation::Amend,
                client_order_ids: vec![cl_ord_id],
                venue_order_ids: vec![Some(VenueOrderId::from(VENUE_ORDER_ID))],
                command_id: None,
                ts_sent_ns: 0,
                new_quantity: None,
                new_price: None,
                new_trigger_price: None,
            },
        );

        let response = make_response(KrakenWsMethod::AmendOrder, true, req_id, None, None);
        harness.handle_response(&response, 3_000);

        match harness.recv_event() {
            OrderEventAny::Updated(e) => {
                assert_eq!(
                    e.venue_order_id.expect("venue id present").as_str(),
                    VENUE_ORDER_ID
                );
            }
            other => panic!("expected Updated, was {other:?}"),
        }
    }

    /// A success leg with an invalid ID emits nothing, a failed leg still rejects, and neither
    /// disturbs a valid sibling.
    #[rstest]
    fn test_handle_response_batch_add_resolves_each_leg_of_an_invalid_order_id() {
        let mut harness = make_harness(60_000);
        let cl_a = ClientOrderId::from("O-A");
        let cl_b = ClientOrderId::from("O-B");
        let cl_c = ClientOrderId::from("O-C");
        register_default_identity(&harness.dispatch_state, cl_a);
        register_default_identity(&harness.dispatch_state, cl_b);
        register_default_identity(&harness.dispatch_state, cl_c);

        let req_id = 51;
        harness.state.record_request(
            req_id,
            PendingRequest {
                operation: PendingOperation::BatchAdd,
                client_order_ids: vec![cl_a, cl_b, cl_c],
                venue_order_ids: vec![None, None, None],
                command_id: None,
                ts_sent_ns: 0,
                new_quantity: None,
                new_price: None,
                new_trigger_price: None,
            },
        );

        let response = KrakenWsOrderResponse {
            method: KrakenWsMethod::BatchAdd,
            req_id: Some(req_id),
            success: true,
            time_in: None,
            time_out: None,
            error: None,
            result: Some(KrakenWsOrderResponseResult::Order(KrakenWsOrderResult {
                order_id: None,
                cl_ord_id: None,
                order_userref: None,
                warning: None,
                orders: Some(vec![
                    KrakenWsBatchOrderResult {
                        success: true,
                        order_id: Some(String::new()),
                        cl_ord_id: Some("O-A".to_string()),
                        error: None,
                    },
                    KrakenWsBatchOrderResult {
                        success: false,
                        order_id: Some(String::new()),
                        cl_ord_id: Some("O-B".to_string()),
                        error: Some("Bad price".to_string()),
                    },
                    KrakenWsBatchOrderResult {
                        success: true,
                        order_id: Some("V-C".to_string()),
                        cl_ord_id: Some("O-C".to_string()),
                        error: None,
                    },
                ]),
            })),
        };

        harness.handle_response(&response, 9_000);

        match harness.recv_event() {
            OrderEventAny::Rejected(e) => {
                assert_eq!(e.client_order_id, cl_b);
                assert_eq!(e.reason, Ustr::from("Bad price"));
            }
            other => panic!("expected Rejected, was {other:?}"),
        }

        match harness.recv_event() {
            OrderEventAny::Accepted(e) => {
                assert_eq!(e.client_order_id, cl_c);
                assert_eq!(e.venue_order_id, VenueOrderId::from("V-C"));
            }
            other => panic!("expected Accepted, was {other:?}"),
        }

        assert!(harness.event_rx.try_recv().is_err());
        assert!(harness.dispatch_state.lookup_identity(&cl_a).is_some());
        assert!(!harness.dispatch_state.emitted_accepted.contains(&cl_a));
    }

    #[rstest]
    fn test_handle_response_submit_failure_emits_order_rejected() {
        let mut harness = make_harness(60_000);
        let cl_ord_id = ClientOrderId::from(CLIENT_ORDER_ID);
        register_default_identity(&harness.dispatch_state, cl_ord_id);
        harness
            .dispatch_state
            .record_sent_prices(cl_ord_id, None, Some(Price::from("48000")));

        let req_id = 7;
        harness
            .state
            .record_request(req_id, make_identity(PendingOperation::Submit));

        let response = make_response(
            KrakenWsMethod::AddOrder,
            false,
            req_id,
            None,
            Some("Insufficient funds"),
        );
        harness.handle_response(&response, 2_000);

        assert_eq!(harness.state.pending_len(), 0);
        assert_eq!(harness.dispatch_state.sent_prices(&cl_ord_id), None);
        let event = harness.recv_event();
        match event {
            OrderEventAny::Rejected(e) => {
                assert_eq!(e.client_order_id, cl_ord_id);
                assert_eq!(e.reason, "Insufficient funds");
            }
            other => panic!("expected Rejected, was {other:?}"),
        }
    }

    /// A rejection ends the pending submission, whether dispatch tracks the order or not, so a later
    /// venue order echoing its ID does not bind to it.
    #[rstest]
    fn test_handle_response_submit_failure_ends_the_pending_submission(
        #[values(false, true)] tracked: bool,
    ) {
        let mut harness = make_harness(60_000);
        let cl_ord_id = ClientOrderId::from(CLIENT_ORDER_ID);
        if tracked {
            register_default_identity(&harness.dispatch_state, cl_ord_id);
        } else {
            harness.dispatch_state.record_pending_submission(cl_ord_id);
        }

        harness
            .state
            .record_request(7, make_identity(PendingOperation::Submit));
        let response = make_response(
            KrakenWsMethod::AddOrder,
            false,
            7,
            None,
            Some("Insufficient funds"),
        );

        harness.handle_response(&response, 2_000);

        assert!(!harness.dispatch_state.is_pending_submission(&cl_ord_id));
        assert_eq!(harness.event_rx.try_recv().is_ok(), tracked);
    }

    #[rstest]
    fn test_handle_response_amend_success_emits_order_updated() {
        let mut harness = make_harness(60_000);
        let cl_ord_id = ClientOrderId::from(CLIENT_ORDER_ID);
        register_default_identity(&harness.dispatch_state, cl_ord_id);

        let req_id = 11;

        let pending = PendingRequest {
            operation: PendingOperation::Amend,
            client_order_ids: vec![cl_ord_id],
            venue_order_ids: vec![Some(VenueOrderId::from(VENUE_ORDER_ID))],
            command_id: None,
            ts_sent_ns: 0,
            new_quantity: None,
            new_price: None,
            new_trigger_price: None,
        };

        harness.state.record_request(req_id, pending);

        let response = make_response(
            KrakenWsMethod::AmendOrder,
            true,
            req_id,
            Some(VENUE_ORDER_ID),
            None,
        );
        harness.handle_response(&response, 3_000);

        let event = harness.recv_event();
        match event {
            OrderEventAny::Updated(e) => {
                assert_eq!(e.client_order_id, cl_ord_id);
                assert_eq!(
                    e.venue_order_id.expect("venue id present").as_str(),
                    VENUE_ORDER_ID
                );
                assert_eq!(e.quantity, Quantity::from("0.001"));
            }
            other => panic!("expected Updated, was {other:?}"),
        }
    }

    #[rstest]
    fn test_handle_response_amend_with_new_quantity_emits_new_quantity() {
        let mut harness = make_harness(60_000);
        let cl_ord_id = ClientOrderId::from(CLIENT_ORDER_ID);
        register_default_identity(&harness.dispatch_state, cl_ord_id);

        let req_id = 11;
        let new_qty = Quantity::from("0.005");

        let pending = PendingRequest {
            operation: PendingOperation::Amend,
            client_order_ids: vec![cl_ord_id],
            venue_order_ids: vec![Some(VenueOrderId::from(VENUE_ORDER_ID))],
            command_id: None,
            ts_sent_ns: 0,
            new_quantity: Some(new_qty),
            new_price: None,
            new_trigger_price: None,
        };

        harness.state.record_request(req_id, pending);

        let response = make_response(
            KrakenWsMethod::AmendOrder,
            true,
            req_id,
            Some(VENUE_ORDER_ID),
            None,
        );
        harness.handle_response(&response, 3_500);

        let event = harness.recv_event();
        match event {
            OrderEventAny::Updated(e) => {
                assert_eq!(e.quantity, new_qty, "OrderUpdated must carry new quantity");
            }
            other => panic!("expected Updated, was {other:?}"),
        }

        let identity = harness
            .dispatch_state
            .lookup_identity(&cl_ord_id)
            .expect("identity present");
        assert_eq!(
            identity.quantity, new_qty,
            "dispatch identity must be updated for follow-up ops",
        );
    }

    #[rstest]
    fn test_handle_response_amend_carries_new_price_and_trigger() {
        let mut harness = make_harness(60_000);
        let cl_ord_id = ClientOrderId::from(CLIENT_ORDER_ID);
        register_default_identity(&harness.dispatch_state, cl_ord_id);

        let req_id = 13;
        let new_price = Price::from("31000.00");
        let new_trigger = Price::from("30500.00");

        let pending = PendingRequest {
            operation: PendingOperation::Amend,
            client_order_ids: vec![cl_ord_id],
            venue_order_ids: vec![Some(VenueOrderId::from(VENUE_ORDER_ID))],
            command_id: None,
            ts_sent_ns: 0,
            new_quantity: None,
            new_price: Some(new_price),
            new_trigger_price: Some(new_trigger),
        };

        harness.state.record_request(req_id, pending);

        let response = make_response(
            KrakenWsMethod::AmendOrder,
            true,
            req_id,
            Some(VENUE_ORDER_ID),
            None,
        );
        harness.handle_response(&response, 4_500);

        let event = harness.recv_event();
        match event {
            OrderEventAny::Updated(e) => {
                assert_eq!(
                    e.price,
                    Some(new_price),
                    "OrderUpdated must carry amended price",
                );
                assert_eq!(
                    e.trigger_price,
                    Some(new_trigger),
                    "OrderUpdated must carry amended trigger price",
                );
            }
            other => panic!("expected Updated, was {other:?}"),
        }
    }

    #[rstest]
    fn test_handle_response_amend_failure_emits_order_modify_rejected() {
        let mut harness = make_harness(60_000);
        let cl_ord_id = ClientOrderId::from(CLIENT_ORDER_ID);
        register_default_identity(&harness.dispatch_state, cl_ord_id);

        let req_id = 12;

        let pending = PendingRequest {
            operation: PendingOperation::Amend,
            client_order_ids: vec![cl_ord_id],
            venue_order_ids: vec![Some(VenueOrderId::from(VENUE_ORDER_ID))],
            command_id: None,
            ts_sent_ns: 0,
            new_quantity: None,
            new_price: None,
            new_trigger_price: None,
        };

        harness.state.record_request(req_id, pending);

        let response = make_response(
            KrakenWsMethod::AmendOrder,
            false,
            req_id,
            None,
            Some("Order not found"),
        );
        harness.handle_response(&response, 4_000);

        let event = harness.recv_event();
        match event {
            OrderEventAny::ModifyRejected(e) => {
                assert_eq!(e.client_order_id, cl_ord_id);
                assert_eq!(e.reason, "Order not found");
            }
            other => panic!("expected ModifyRejected, was {other:?}"),
        }
    }

    #[rstest]
    fn test_handle_response_cancel_failure_emits_order_cancel_rejected() {
        let mut harness = make_harness(60_000);
        let cl_ord_id = ClientOrderId::from(CLIENT_ORDER_ID);
        register_default_identity(&harness.dispatch_state, cl_ord_id);

        let req_id = 21;

        let pending = PendingRequest {
            operation: PendingOperation::Cancel,
            client_order_ids: vec![cl_ord_id],
            venue_order_ids: vec![Some(VenueOrderId::from(VENUE_ORDER_ID))],
            command_id: None,
            ts_sent_ns: 0,
            new_quantity: None,
            new_price: None,
            new_trigger_price: None,
        };

        harness.state.record_request(req_id, pending);

        let response = make_response(
            KrakenWsMethod::CancelOrder,
            false,
            req_id,
            None,
            Some("Unknown order"),
        );
        harness.handle_response(&response, 5_000);

        let event = harness.recv_event();
        match event {
            OrderEventAny::CancelRejected(e) => {
                assert_eq!(e.client_order_id, cl_ord_id);
                assert_eq!(e.reason, "Unknown order");
            }
            other => panic!("expected CancelRejected, was {other:?}"),
        }
    }

    #[rstest]
    fn test_handle_response_cancel_success_is_silent() {
        let mut harness = make_harness(60_000);
        let cl_ord_id = ClientOrderId::from(CLIENT_ORDER_ID);
        register_default_identity(&harness.dispatch_state, cl_ord_id);

        let req_id = 22;

        let pending = PendingRequest {
            operation: PendingOperation::Cancel,
            client_order_ids: vec![cl_ord_id],
            venue_order_ids: vec![Some(VenueOrderId::from(VENUE_ORDER_ID))],
            command_id: None,
            ts_sent_ns: 0,
            new_quantity: None,
            new_price: None,
            new_trigger_price: None,
        };

        harness.state.record_request(req_id, pending);

        let response = make_response(KrakenWsMethod::CancelOrder, true, req_id, None, None);
        harness.handle_response(&response, 6_000);

        assert_eq!(harness.state.pending_len(), 0);
        assert!(harness.event_rx.try_recv().is_err());
    }

    #[rstest]
    #[case(PendingOperation::Submit)]
    #[case(PendingOperation::Amend)]
    #[case(PendingOperation::Cancel)]
    #[case(PendingOperation::BatchAdd)]
    fn test_timeout_emits_no_order_event(#[case] operation: PendingOperation) {
        let mut harness = make_harness(60_000);
        let cl_ord_id = ClientOrderId::from(CLIENT_ORDER_ID);
        register_default_identity(&harness.dispatch_state, cl_ord_id);

        let pending = PendingRequest {
            operation,
            client_order_ids: vec![cl_ord_id],
            venue_order_ids: vec![Some(VenueOrderId::from(VENUE_ORDER_ID))],
            command_id: None,
            ts_sent_ns: 0,
            new_quantity: None,
            new_price: None,
            new_trigger_price: None,
        };

        harness.state.record_request(1, pending.clone());
        harness.state.handle_timeout(1, &pending);

        assert!(harness.event_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn test_late_submit_response_resolves_timed_out_request() {
        let mut harness = make_harness(50);
        let cl_ord_id = ClientOrderId::from(CLIENT_ORDER_ID);
        register_default_identity(&harness.dispatch_state, cl_ord_id);
        *harness.auth_token.write().await = Some(SecretString::from("TEST-TOKEN".to_string()));

        let params = make_add_order_params("TEST-TOKEN");
        let req_id = harness
            .state
            .submit(params, make_identity(PendingOperation::Submit), 1)
            .expect("submit ok");

        let payloads = recv_send_payloads_until_cancel(&mut harness.cmd_rx).await;
        assert!(
            payloads
                .iter()
                .any(|p| p.expose_secret().contains("\"cancel_order\"")),
        );
        assert_eq!(harness.state.pending_len(), 1);
        assert!(harness.event_rx.try_recv().is_err());

        let response = make_response(
            KrakenWsMethod::AddOrder,
            true,
            req_id,
            Some(VENUE_ORDER_ID),
            None,
        );
        harness.handle_response(&response, 7_000);

        let event = harness.recv_event();
        match event {
            OrderEventAny::Accepted(e) => {
                assert_eq!(e.client_order_id, cl_ord_id);
                assert_eq!(e.venue_order_id.as_str(), VENUE_ORDER_ID);
            }
            other => panic!("expected Accepted, was {other:?}"),
        }

        assert_eq!(harness.state.pending_len(), 0);
    }

    #[tokio::test]
    async fn test_late_submit_rejection_resolves_timed_out_request() {
        let mut harness = make_harness(50);
        let cl_ord_id = ClientOrderId::from(CLIENT_ORDER_ID);
        register_default_identity(&harness.dispatch_state, cl_ord_id);
        *harness.auth_token.write().await = Some(SecretString::from("TEST-TOKEN".to_string()));

        let params = make_add_order_params("TEST-TOKEN");
        let req_id = harness
            .state
            .submit(params, make_identity(PendingOperation::Submit), 1)
            .expect("submit ok");

        recv_send_payloads_until_cancel(&mut harness.cmd_rx).await;
        assert_eq!(harness.state.pending_len(), 1);
        assert!(harness.event_rx.try_recv().is_err());

        let response = make_response(
            KrakenWsMethod::AddOrder,
            false,
            req_id,
            None,
            Some("Insufficient funds"),
        );
        harness.handle_response(&response, 7_000);

        let event = harness.recv_event();
        match event {
            OrderEventAny::Rejected(e) => {
                assert_eq!(e.client_order_id, cl_ord_id);
                assert_eq!(e.reason, "Insufficient funds");
            }
            other => panic!("expected Rejected, was {other:?}"),
        }

        assert_eq!(harness.state.pending_len(), 0);
    }

    #[rstest]
    fn test_handle_response_method_op_mismatch_retains_pending() {
        let mut harness = make_harness(60_000);
        let cl_ord_id = ClientOrderId::from(CLIENT_ORDER_ID);
        register_default_identity(&harness.dispatch_state, cl_ord_id);

        let req_id = 33;
        harness
            .state
            .record_request(req_id, make_identity(PendingOperation::Submit));

        let response = make_response(KrakenWsMethod::CancelOrder, true, req_id, None, None);
        harness.handle_response(&response, 8_000);

        assert_eq!(harness.state.pending_len(), 1);
        assert!(harness.event_rx.try_recv().is_err());

        let response = make_response(
            KrakenWsMethod::AddOrder,
            true,
            req_id,
            Some(VENUE_ORDER_ID),
            None,
        );
        harness.handle_response(&response, 8_001);

        let event = harness.recv_event();
        match event {
            OrderEventAny::Accepted(e) => {
                assert_eq!(e.client_order_id, cl_ord_id);
                assert_eq!(e.venue_order_id.as_str(), VENUE_ORDER_ID);
            }
            other => panic!("expected Accepted, was {other:?}"),
        }

        assert_eq!(harness.state.pending_len(), 0);
    }

    /// Registers legs O-A and O-B as one pending `batch_add` request.
    fn insert_pending_batch(harness: &Harness, req_id: u64) -> (ClientOrderId, ClientOrderId) {
        let cl_a = ClientOrderId::from("O-A");
        let cl_b = ClientOrderId::from("O-B");
        register_default_identity(&harness.dispatch_state, cl_a);
        register_default_identity(&harness.dispatch_state, cl_b);
        harness.state.record_request(
            req_id,
            PendingRequest {
                operation: PendingOperation::BatchAdd,
                client_order_ids: vec![cl_a, cl_b],
                venue_order_ids: vec![None, None],
                command_id: None,
                ts_sent_ns: 0,
                new_quantity: None,
                new_price: None,
                new_trigger_price: None,
            },
        );

        (cl_a, cl_b)
    }

    fn decode_batch_add_response(response: serde_json::Value) -> KrakenWsOrderResponse {
        serde_json::from_value(response).expect("batch_add response decodes")
    }

    fn assert_accepted(event: OrderEventAny, client_order_id: ClientOrderId, venue_order_id: &str) {
        match event {
            OrderEventAny::Accepted(e) => {
                assert_eq!(e.client_order_id, client_order_id);
                assert_eq!(e.venue_order_id.as_str(), venue_order_id);
            }
            other => panic!("expected Accepted for {client_order_id}, was {other:?}"),
        }
    }

    /// Kraken returns `batch_add` results in request order without a per-order `success`, so a
    /// documented response accepts each leg with the venue order ID at its position.
    #[rstest]
    fn test_handle_response_batch_add_accepts_documented_legs() {
        let mut harness = make_harness(60_000);
        let (cl_a, cl_b) = insert_pending_batch(&harness, 1_234_567_890);
        let raw = std::fs::read_to_string("test_data/ws_batch_add_response_doc_example.json")
            .expect("fixture");
        let response: KrakenWsOrderResponse =
            serde_json::from_str(&raw).expect("documented response decodes");

        harness.handle_response(&response, 9_000);

        assert_accepted(harness.recv_event(), cl_a, "ORDERX-IDXXX-XXXXX1");
        assert_accepted(harness.recv_event(), cl_b, "ORDERX-IDXXX-XXXXX2");
        assert!(harness.event_rx.try_recv().is_err());
        assert_eq!(harness.state.pending_len(), 0);
    }

    /// Kraken documents no per-order failure in a `batch_add` result, so a documented result without
    /// a venue order ID, or with an error, decides nothing: the leg stays in flight for the
    /// executions stream or reconciliation, with no event.
    #[rstest]
    #[case::no_order_id(serde_json::json!({"cl_ord_id": "O-B"}))]
    #[case::order_id_and_error(
        serde_json::json!({"order_id": "V-B", "error": "EOrder:Insufficient funds", "cl_ord_id": "O-B"})
    )]
    #[case::error_only(serde_json::json!({"error": "EOrder:Insufficient funds", "cl_ord_id": "O-B"}))]
    #[case::empty_order_id(serde_json::json!({"order_id": "", "cl_ord_id": "O-B"}))]
    fn test_handle_response_batch_add_documented_leg_without_definitive_outcome_emits_nothing(
        #[case] leg_b: serde_json::Value,
    ) {
        let mut harness = make_harness(60_000);
        let (cl_a, cl_b) = insert_pending_batch(&harness, 70);
        let response = decode_batch_add_response(serde_json::json!({
            "method": "batch_add",
            "req_id": 70,
            "success": true,
            "result": [{"order_id": "V-A", "cl_ord_id": "O-A"}, leg_b],
        }));

        harness.handle_response(&response, 9_000);

        assert_accepted(harness.recv_event(), cl_a, "V-A");
        assert!(harness.event_rx.try_recv().is_err());
        assert!(!harness.dispatch_state.emitted_accepted.contains(&cl_b));
        assert!(harness.dispatch_state.lookup_identity(&cl_b).is_some());
        assert_eq!(harness.state.pending_len(), 0);
    }

    // A response can acknowledge a request without identifying every order
    #[rstest]
    #[case::empty_results(serde_json::json!([]), &[])]
    #[case::one_unechoed_result(serde_json::json!([{"order_id": "V-1"}]), &[])]
    #[case::one_result_echoing_b(
        serde_json::json!([{"order_id": "V-B", "cl_ord_id": "O-B"}]),
        &[("O-B", "V-B")]
    )]
    #[case::first_of_two_echoing_b(
        serde_json::json!([{"order_id": "V-B", "cl_ord_id": "O-B"}, {"order_id": "V-2"}]),
        &[("O-B", "V-B")]
    )]
    #[case::three_unechoed_results(
        serde_json::json!([{"order_id": "V-1"}, {"order_id": "V-2"}, {"order_id": "V-3"}]),
        &[]
    )]
    fn test_handle_response_batch_add_documented_results_resolve_only_identified_legs(
        #[case] result: serde_json::Value,
        #[case] expected: &[(&str, &str)],
    ) {
        let mut harness = make_harness(60_000);
        insert_pending_batch(&harness, 71);
        let response = decode_batch_add_response(serde_json::json!({
            "method": "batch_add",
            "req_id": 71,
            "success": true,
            "result": result,
        }));

        harness.handle_response(&response, 9_000);

        for (client_order_id, venue_order_id) in expected {
            assert_accepted(
                harness.recv_event(),
                ClientOrderId::from(*client_order_id),
                venue_order_id,
            );
        }

        assert!(harness.event_rx.try_recv().is_err());
        assert_eq!(harness.state.pending_len(), 0);
    }

    /// Kraken documents a `batch_add` result only on success, so documented results under a failed
    /// response decide nothing, and every leg stays in flight whether or not a result names it.
    #[rstest]
    #[case::one_result_per_leg(serde_json::json!([{"order_id": "V-A"}, {"order_id": "V-B"}]))]
    #[case::fewer_results_than_legs(serde_json::json!([{"order_id": "V-A"}]))]
    #[case::first_result_echoing_b(
        serde_json::json!([{"order_id": "V-B", "cl_ord_id": "O-B"}, {"order_id": "V-2"}])
    )]
    fn test_handle_response_batch_add_failed_response_with_documented_results_emits_nothing(
        #[case] result: serde_json::Value,
    ) {
        let mut harness = make_harness(60_000);
        let (cl_a, cl_b) = insert_pending_batch(&harness, 73);
        let response = decode_batch_add_response(serde_json::json!({
            "method": "batch_add",
            "req_id": 73,
            "success": false,
            "error": "EGeneral:Internal error",
            "result": result,
        }));

        harness.handle_response(&response, 9_000);

        assert!(harness.event_rx.try_recv().is_err());
        assert!(!harness.dispatch_state.emitted_accepted.contains(&cl_a));
        assert!(!harness.dispatch_state.emitted_accepted.contains(&cl_b));
        assert_eq!(harness.state.pending_len(), 0);
    }

    /// Kraken rejects a `batch_add` whose validation fails as a whole, so each leg is rejected
    /// with Kraken's error, or `UNKNOWN` when the response carries none.
    #[rstest]
    #[case::with_error(Some("EOrder:Insufficient funds"), "EOrder:Insufficient funds")]
    #[case::without_error(None, "UNKNOWN")]
    fn test_handle_response_batch_add_failure_rejects_each_leg_with_venue_error(
        #[case] error: Option<&str>,
        #[case] expected_reason: &str,
    ) {
        let mut harness = make_harness(60_000);
        let (cl_a, cl_b) = insert_pending_batch(&harness, 72);
        let response = decode_batch_add_response(serde_json::json!({
            "method": "batch_add",
            "req_id": 72,
            "success": false,
            "error": error,
        }));

        harness.handle_response(&response, 9_000);
        for client_order_id in [cl_a, cl_b] {
            match harness.recv_event() {
                OrderEventAny::Rejected(e) => {
                    assert_eq!(e.client_order_id, client_order_id);
                    assert_eq!(e.reason, expected_reason);
                }
                other => panic!("expected Rejected for {client_order_id}, was {other:?}"),
            }
        }

        assert!(harness.event_rx.try_recv().is_err());
        assert_eq!(harness.state.pending_len(), 0);
    }

    #[rstest]
    fn test_batch_add_conflicting_echo_leaves_all_unlabeled_legs_in_flight() {
        let mut harness = make_harness(60_000);
        let (cl_a, cl_b) = insert_pending_batch(&harness, 74);
        let cl_c = ClientOrderId::from("O-C");
        register_default_identity(&harness.dispatch_state, cl_c);

        {
            let mut pending = harness.state.pending.get_mut(&74).unwrap();
            pending.client_order_ids.push(cl_c);
            pending.venue_order_ids.push(None);
        }

        let response = decode_batch_add_response(serde_json::json!({
            "method": "batch_add",
            "req_id": 74,
            "success": true,
            "result": [
                {"order_id": "V-B", "cl_ord_id": "O-B"},
                {"order_id": "V-C"},
                {"order_id": "V-A"}
            ]
        }));

        harness.handle_response(&response, 9_000);

        assert_accepted(harness.recv_event(), cl_b, "V-B");
        assert_eq!(
            harness.event_rx.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty,
        );
        assert!(!harness.dispatch_state.emitted_accepted.contains(&cl_a));
        assert!(!harness.dispatch_state.emitted_accepted.contains(&cl_c));
        assert_eq!(harness.state.pending_len(), 0);
    }

    #[rstest]
    fn test_batch_add_ack_precedes_fill_for_consecutive_frames() {
        let mut harness = make_harness(60_000);
        let (cl_a, cl_b) = insert_pending_batch(&harness, 75);
        let response = decode_batch_add_response(serde_json::json!({
            "method": "batch_add",
            "req_id": 75,
            "success": true,
            "result": [{"order_id": "V-A", "cl_ord_id": "O-A"}, {"order_id": "V-B"}],
        }));
        let trade = serde_json::json!({
            "exec_type": "trade",
            "order_id": "V-A",
            "cl_ord_id": "O-A",
            "symbol": "BTCUSD",
            "side": "buy",
            "order_type": "limit",
            "order_status": "partially_filled",
            "order_qty": "0.001",
            "cum_qty": "0.0005",
            "last_qty": "0.0005",
            "last_price": "50000",
            "exec_id": "TRADE-001",
            "timestamp": "2026-11-22T12:00:00Z",
        });
        let trade: KrakenWsExecutionData = serde_json::from_str(&trade.to_string()).unwrap();
        let instrument_id = InstrumentId::from(INSTRUMENT_ID);
        let instrument = CurrencyPair::builder()
            .instrument_id(instrument_id)
            .raw_symbol(Symbol::from("BTCUSD"))
            .base_currency(Currency::BTC())
            .quote_currency(Currency::USD())
            .price_precision(2)
            .size_precision(8)
            .price_increment(Price::from("0.01"))
            .size_increment(Quantity::from("0.00000001"))
            .ts_event(0.into())
            .ts_init(0.into())
            .build()
            .unwrap();
        let instruments = Arc::new(AtomicMap::new());
        instruments.insert(instrument_id, InstrumentAny::CurrencyPair(instrument));
        let truncated_ids = Arc::new(AtomicMap::new());
        let order_quantities = Arc::new(AtomicMap::new());

        harness.handle_response(&response, 9_000);
        spot::execution(
            &trade,
            &harness.dispatch_state,
            &harness.state.emitter,
            &instruments,
            &truncated_ids,
            &order_quantities,
            harness.state.account_id,
            9_001.into(),
        );

        assert_accepted(harness.recv_event(), cl_a, "V-A");
        assert_accepted(harness.recv_event(), cl_b, "V-B");

        let OrderEventAny::Filled(fill) = harness.recv_event() else {
            panic!("Expected partial fill after batch acceptances");
        };

        assert_eq!(fill.client_order_id, cl_a);
        assert_eq!(fill.venue_order_id, VenueOrderId::from("V-A"));
        assert_eq!(fill.last_qty, Quantity::from("0.0005"));
        assert_eq!(fill.last_px, Price::from("50000"));
        assert_eq!(
            harness.event_rx.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty,
        );
    }

    #[rstest]
    fn test_handle_response_batch_add_emits_per_leg_events() {
        let mut harness = make_harness(60_000);
        let cl_a = ClientOrderId::from("O-A");
        let cl_b = ClientOrderId::from("O-B");
        register_default_identity(&harness.dispatch_state, cl_a);
        register_default_identity(&harness.dispatch_state, cl_b);

        let req_id = 50;

        let pending = PendingRequest {
            operation: PendingOperation::BatchAdd,
            client_order_ids: vec![cl_a, cl_b],
            venue_order_ids: vec![None, None],
            command_id: None,
            ts_sent_ns: 0,
            new_quantity: None,
            new_price: None,
            new_trigger_price: None,
        };

        harness.state.record_request(req_id, pending);

        let response = KrakenWsOrderResponse {
            method: KrakenWsMethod::BatchAdd,
            req_id: Some(req_id),
            success: true,
            time_in: None,
            time_out: None,
            error: None,
            result: Some(KrakenWsOrderResponseResult::Order(KrakenWsOrderResult {
                order_id: None,
                cl_ord_id: None,
                order_userref: None,
                warning: None,
                orders: Some(vec![
                    KrakenWsBatchOrderResult {
                        success: true,
                        order_id: Some("V-A".to_string()),
                        cl_ord_id: Some("O-A".to_string()),
                        error: None,
                    },
                    KrakenWsBatchOrderResult {
                        success: false,
                        order_id: None,
                        cl_ord_id: Some("O-B".to_string()),
                        error: Some("Bad price".to_string()),
                    },
                ]),
            })),
        };

        harness.handle_response(&response, 9_000);

        let first = harness.recv_event();
        let second = harness.recv_event();

        match first {
            OrderEventAny::Accepted(e) => {
                assert_eq!(e.client_order_id, cl_a);
                assert_eq!(e.venue_order_id.as_str(), "V-A");
            }
            other => panic!("expected Accepted, was {other:?}"),
        }

        match second {
            OrderEventAny::Rejected(e) => {
                assert_eq!(e.client_order_id, cl_b);
                assert_eq!(e.reason, "Bad price");
            }
            other => panic!("expected Rejected, was {other:?}"),
        }
    }

    #[rstest]
    fn test_handle_response_batch_add_matches_legs_by_echoed_cl_ord_id() {
        let mut harness = make_harness(60_000);
        let cl_a = ClientOrderId::from("O-A");
        let cl_b = ClientOrderId::from("O-B");
        register_default_identity(&harness.dispatch_state, cl_a);
        register_default_identity(&harness.dispatch_state, cl_b);

        let req_id = 60;

        let pending = PendingRequest {
            operation: PendingOperation::BatchAdd,
            client_order_ids: vec![cl_a, cl_b],
            venue_order_ids: vec![None, None],
            command_id: None,
            ts_sent_ns: 0,
            new_quantity: None,
            new_price: None,
            new_trigger_price: None,
        };

        harness.state.record_request(req_id, pending);

        // Vendor returns per-leg results in REVERSE order vs sent. Echo-based
        // matching must attribute V-B to cl_b and V-A to cl_a regardless of
        // index alignment.
        let response = KrakenWsOrderResponse {
            method: KrakenWsMethod::BatchAdd,
            req_id: Some(req_id),
            success: true,
            time_in: None,
            time_out: None,
            error: None,
            result: Some(KrakenWsOrderResponseResult::Order(KrakenWsOrderResult {
                order_id: None,
                cl_ord_id: None,
                order_userref: None,
                warning: None,
                orders: Some(vec![
                    KrakenWsBatchOrderResult {
                        success: true,
                        order_id: Some("V-B".to_string()),
                        cl_ord_id: Some("O-B".to_string()),
                        error: None,
                    },
                    KrakenWsBatchOrderResult {
                        success: true,
                        order_id: Some("V-A".to_string()),
                        cl_ord_id: Some("O-A".to_string()),
                        error: None,
                    },
                ]),
            })),
        };

        harness.handle_response(&response, 14_000);

        let first = harness.recv_event();
        let second = harness.recv_event();
        let mut by_cl_ord = std::collections::HashMap::new();

        for event in [first, second] {
            match event {
                OrderEventAny::Accepted(e) => {
                    by_cl_ord.insert(e.client_order_id, e.venue_order_id);
                }
                other => panic!("expected Accepted, was {other:?}"),
            }
        }

        assert_eq!(
            by_cl_ord.get(&cl_a).map(|v| v.as_str()),
            Some("V-A"),
            "cl_a must be paired with V-A despite reversed response order",
        );
        assert_eq!(
            by_cl_ord.get(&cl_b).map(|v| v.as_str()),
            Some("V-B"),
            "cl_b must be paired with V-B despite reversed response order",
        );
    }

    #[rstest]
    #[case::successful_batch(true, None)]
    #[case::failed_batch(false, Some("EOrder:Insufficient funds"))]
    fn test_handle_response_batch_add_truncated_per_leg_results_keeps_trailing_legs(
        #[case] success: bool,
        #[case] envelope_error: Option<&str>,
    ) {
        let mut harness = make_harness(60_000);
        let cl_a = ClientOrderId::from("O-A");
        let cl_b = ClientOrderId::from("O-B");
        let cl_c = ClientOrderId::from("O-C");
        register_default_identity(&harness.dispatch_state, cl_a);
        register_default_identity(&harness.dispatch_state, cl_b);
        register_default_identity(&harness.dispatch_state, cl_c);

        let active_venue_id = VenueOrderId::new("V-B");
        assert!(
            harness
                .dispatch_state
                .bind_pending_submission(active_venue_id.as_str(), cl_b)
        );
        let active_identity = harness.dispatch_state.lookup_identity(&cl_b).unwrap();
        let pending_identity = harness.dispatch_state.lookup_identity(&cl_c).unwrap();
        let req_id = 51;

        let pending = PendingRequest {
            operation: PendingOperation::BatchAdd,
            client_order_ids: vec![cl_b, cl_a, cl_c],
            venue_order_ids: vec![None, None, None],
            command_id: None,
            ts_sent_ns: 0,
            new_quantity: None,
            new_price: None,
            new_trigger_price: None,
        };

        harness.state.record_request(req_id, pending);

        let response = KrakenWsOrderResponse {
            method: KrakenWsMethod::BatchAdd,
            req_id: Some(req_id),
            success,
            time_in: None,
            time_out: None,
            error: envelope_error.map(str::to_string),
            result: Some(KrakenWsOrderResponseResult::Order(KrakenWsOrderResult {
                order_id: None,
                cl_ord_id: None,
                order_userref: None,
                warning: None,
                orders: Some(vec![KrakenWsBatchOrderResult {
                    success: true,
                    order_id: Some("V-A".to_string()),
                    cl_ord_id: Some("O-A".to_string()),
                    error: None,
                }]),
            })),
        };

        harness.handle_response(&response, 12_000);

        let first = harness.recv_event();
        match first {
            OrderEventAny::Accepted(e) => assert_eq!(e.client_order_id, cl_a),
            other => panic!("expected Accepted for present leg, was {other:?}"),
        }

        assert!(harness.event_rx.try_recv().is_err());
        assert_eq!(
            harness.dispatch_state.lookup_order_client_id("V-A"),
            Some(cl_a)
        );
        assert_eq!(
            harness
                .dispatch_state
                .lookup_order_client_id(active_venue_id.as_str()),
            Some(cl_b)
        );
        assert_eq!(
            harness
                .dispatch_state
                .lookup_identity(&cl_b)
                .unwrap()
                .instrument_id,
            active_identity.instrument_id,
        );
        assert_eq!(
            harness
                .dispatch_state
                .lookup_identity(&cl_c)
                .unwrap()
                .instrument_id,
            pending_identity.instrument_id,
        );
        assert!(harness.dispatch_state.is_pending_submission(&cl_c));
    }

    #[rstest]
    #[case::truncated_array(false, false)]
    #[case::truncated_legacy(true, false)]
    #[case::reordered_legacy(true, true)]
    fn test_batch_acknowledgment_with_a_shared_shortened_id_leaves_both_legs_pending(
        #[case] legacy: bool,
        #[case] complete: bool,
    ) {
        let mut harness = make_harness(60_000);

        let ids = [
            ClientOrderId::new("O-20260514-120000-001-001-1"),
            ClientOrderId::new("O-20260515-120000-001-001-1"),
        ];

        let echo = truncate_cl_ord_id(&ids[0]);
        assert_eq!(echo, truncate_cl_ord_id(&ids[1]));

        for id in ids {
            register_default_identity(&harness.dispatch_state, id);
        }

        let req_id = 51;
        harness.state.record_request(
            req_id,
            PendingRequest {
                operation: PendingOperation::BatchAdd,
                client_order_ids: ids.to_vec(),
                venue_order_ids: vec![None, None],
                command_id: None,
                ts_sent_ns: 0,
                new_quantity: None,
                new_price: None,
                new_trigger_price: None,
            },
        );

        let accepted = serde_json::json!({
            "success": true,
            "order_id": VENUE_ORDER_ID,
            "cl_ord_id": echo,
        });

        let result = if complete {
            let rejected = serde_json::json!({
                "success": false,
                "error": "Duplicate client order ID",
                "cl_ord_id": echo,
            });
            serde_json::json!({"orders": [accepted, rejected]})
        } else if legacy {
            serde_json::json!({"orders": [accepted]})
        } else {
            serde_json::json!([accepted])
        };

        let response = serde_json::from_value(serde_json::json!({
            "method": "batch_add",
            "req_id": req_id,
            "success": true,
            "result": result,
        }))
        .unwrap();
        harness.handle_response(&response, 12_000);

        assert!(harness.event_rx.try_recv().is_err());
        assert_eq!(
            harness
                .dispatch_state
                .lookup_order_client_id(VENUE_ORDER_ID),
            None
        );

        for id in ids {
            assert!(harness.dispatch_state.is_pending_submission(&id));
        }
    }

    #[rstest]
    #[case::array(false)]
    #[case::legacy(true)]
    fn test_duplicate_batch_response_echo_is_ambiguous(#[case] legacy: bool) {
        let mut harness = make_harness(60_000);

        let ids = [
            ClientOrderId::new("O-FIRST"),
            ClientOrderId::new("O-SECOND"),
        ];

        let req_id = 51;

        for id in ids {
            register_default_identity(&harness.dispatch_state, id);
        }

        harness.state.record_request(
            req_id,
            PendingRequest {
                operation: PendingOperation::BatchAdd,
                client_order_ids: ids.to_vec(),
                venue_order_ids: vec![None, None],
                command_id: None,
                ts_sent_ns: 0,
                new_quantity: None,
                new_price: None,
                new_trigger_price: None,
            },
        );

        let venues = ["V-FIRST", "V-SECOND"];

        let orders = venues.map(|venue| {
            serde_json::json!({
                "success": true,
                "order_id": venue,
                "cl_ord_id": ids[0].as_str(),
            })
        });

        let result = if legacy {
            serde_json::json!({"orders": orders})
        } else {
            serde_json::json!(orders)
        };

        let response = serde_json::from_value(serde_json::json!({
            "method": "batch_add",
            "req_id": req_id,
            "success": true,
            "result": result,
        }))
        .unwrap();
        harness.handle_response(&response, 12_000);

        assert!(harness.event_rx.try_recv().is_err());

        for (id, venue) in ids.into_iter().zip(venues) {
            assert!(harness.dispatch_state.is_pending_submission(&id));
            assert_eq!(harness.dispatch_state.lookup_open_order(venue), None);
        }
    }

    #[rstest]
    #[case::array(false)]
    #[case::legacy(true)]
    fn test_positional_batch_acknowledgments_resolve_legs_with_a_shared_shortened_id(
        #[case] legacy: bool,
    ) {
        let mut harness = make_harness(60_000);

        let ids = [
            ClientOrderId::new("O-20260514-120000-001-001-1"),
            ClientOrderId::new("O-20260515-120000-001-001-1"),
        ];

        let venues = [VenueOrderId::new("V-FIRST"), VenueOrderId::new("V-SECOND")];
        assert_eq!(truncate_cl_ord_id(&ids[0]), truncate_cl_ord_id(&ids[1]));

        for id in ids {
            register_default_identity(&harness.dispatch_state, id);
        }

        let req_id = 51;
        harness.state.record_request(
            req_id,
            PendingRequest {
                operation: PendingOperation::BatchAdd,
                client_order_ids: ids.to_vec(),
                venue_order_ids: vec![None, None],
                command_id: None,
                ts_sent_ns: 0,
                new_quantity: None,
                new_price: None,
                new_trigger_price: None,
            },
        );

        let first = serde_json::json!({"success": true, "order_id": venues[0]});

        let result = if legacy {
            serde_json::json!({"orders": [first, {"success": false, "error": "Duplicate client order ID"}]})
        } else {
            serde_json::json!([first, {"order_id": venues[1]}])
        };

        let response = serde_json::from_value(serde_json::json!({
            "method": "batch_add", "req_id": req_id, "success": true, "result": result,
        }))
        .unwrap();
        harness.handle_response(&response, 12_000);

        let OrderEventAny::Accepted(first) = harness.recv_event() else {
            panic!("expected acceptance for the first order");
        };

        assert_eq!(
            (first.client_order_id, first.venue_order_id),
            (ids[0], venues[0])
        );
        assert_eq!(
            harness
                .dispatch_state
                .lookup_order_client_id(venues[0].as_str()),
            Some(ids[0])
        );

        let second = harness.recv_event();
        if legacy {
            let OrderEventAny::Rejected(second) = second else {
                panic!("expected rejection for the second order, was {second:?}");
            };

            assert_eq!(
                (second.client_order_id, second.reason.as_str()),
                (ids[1], "Duplicate client order ID")
            );
            assert_eq!(
                harness
                    .dispatch_state
                    .lookup_order_client_id(venues[1].as_str()),
                None
            );
        } else {
            let OrderEventAny::Accepted(second) = second else {
                panic!("expected acceptance for the second order, was {second:?}");
            };

            assert_eq!(
                (second.client_order_id, second.venue_order_id),
                (ids[1], venues[1])
            );
            assert_eq!(
                harness
                    .dispatch_state
                    .lookup_order_client_id(venues[1].as_str()),
                Some(ids[1])
            );
        }
    }

    fn drain_send_payloads(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<SpotHandlerCommand>,
    ) -> Vec<SecretString> {
        let mut out = Vec::new();

        while let Ok(cmd) = rx.try_recv() {
            if let SpotHandlerCommand::SendOrderRequest { payload, .. } = cmd {
                out.push(payload);
            }
        }

        out
    }

    // The compensating cancel is the last command the timeout task emits, so
    // awaiting it means timeout handling is complete without racing a fixed
    // sleep against the global runtime.
    async fn recv_send_payloads_until_cancel(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<SpotHandlerCommand>,
    ) -> Vec<SecretString> {
        let mut out = Vec::new();

        loop {
            let cmd = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("timed out awaiting compensating cancel")
                .expect("command channel closed");

            let SpotHandlerCommand::SendOrderRequest { payload, .. } = cmd else {
                continue;
            };

            let is_cancel = payload.expose_secret().contains("\"cancel_order\"");
            out.push(payload);
            if is_cancel {
                return out;
            }
        }
    }

    #[tokio::test]
    async fn test_submit_timeout_sends_compensating_cancel() {
        let mut harness = make_harness(50);
        let cl_ord_id = ClientOrderId::from(CLIENT_ORDER_ID);
        register_default_identity(&harness.dispatch_state, cl_ord_id);
        *harness.auth_token.write().await = Some(SecretString::from("TEST-TOKEN".to_string()));

        let params = make_add_order_params("TEST-TOKEN");
        let identity = make_identity(PendingOperation::Submit);
        harness
            .state
            .submit(params, identity, 1)
            .expect("submit ok");

        let payloads = recv_send_payloads_until_cancel(&mut harness.cmd_rx).await;
        assert!(
            payloads
                .iter()
                .any(|p| p.expose_secret().contains("\"add_order\"")),
            "original add_order missing: {payloads:?}",
        );
        let cancel = payloads
            .iter()
            .find(|p| p.expose_secret().contains("\"cancel_order\""))
            .expect("compensating cancel_order missing");
        assert!(
            cancel.expose_secret().contains(CLIENT_ORDER_ID),
            "compensating cancel must reference cl_ord_id, was {}",
            cancel.expose_secret(),
        );

        assert_eq!(harness.state.pending_len(), 1);
        assert!(harness.event_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn test_compensating_cancel_response_is_silently_dropped() {
        // The compensating cancel after a submit timeout is fire-and-forget;
        // its response must not surface an event or resolve the original
        // request correlation.
        let mut harness = make_harness(50);
        let cl_ord_id = ClientOrderId::from(CLIENT_ORDER_ID);
        register_default_identity(&harness.dispatch_state, cl_ord_id);
        *harness.auth_token.write().await = Some(SecretString::from("TEST-TOKEN".to_string()));

        let params = make_add_order_params("TEST-TOKEN");
        let identity = make_identity(PendingOperation::Submit);
        harness
            .state
            .submit(params, identity, 1)
            .expect("submit ok");

        let payloads = recv_send_payloads_until_cancel(&mut harness.cmd_rx).await;

        let cancel = payloads
            .iter()
            .find(|p| p.expose_secret().contains("\"cancel_order\""))
            .expect("compensating cancel missing");
        let cancel_value: serde_json::Value =
            serde_json::from_str(cancel.expose_secret()).expect("valid json");
        let cancel_req_id = cancel_value["req_id"].as_u64().expect("req_id present");

        for success in [true, false] {
            let response = KrakenWsOrderResponse {
                method: KrakenWsMethod::CancelOrder,
                req_id: Some(cancel_req_id),
                success,
                time_in: None,
                time_out: None,
                error: (!success).then(|| "Unknown order".to_string()),
                result: None,
            };

            harness.handle_response(&response, 9_000);
        }

        assert!(
            harness.event_rx.try_recv().is_err(),
            "compensating-cancel responses must not surface events to strategies",
        );
        assert_eq!(harness.state.pending_len(), 1);
    }

    #[rstest]
    fn test_submit_timeout_without_token_skips_compensating_cancel() {
        let mut harness = make_harness(60_000);
        let cl_ord_id = ClientOrderId::from(CLIENT_ORDER_ID);
        register_default_identity(&harness.dispatch_state, cl_ord_id);
        let identity = make_identity(PendingOperation::Submit);

        harness.state.record_request(1, identity.clone());
        harness.state.handle_timeout(1, &identity);

        let payloads = drain_send_payloads(&mut harness.cmd_rx);
        assert!(
            payloads
                .iter()
                .all(|p| !p.expose_secret().contains("\"cancel_order\"")),
            "no compensating cancel expected without token, was {payloads:?}",
        );
    }

    #[tokio::test]
    async fn test_batch_add_timeout_sends_compensating_cancel_for_all_legs() {
        let mut harness = make_harness(50);
        let cl_a = ClientOrderId::from("O-A");
        let cl_b = ClientOrderId::from("O-B");
        register_default_identity(&harness.dispatch_state, cl_a);
        register_default_identity(&harness.dispatch_state, cl_b);
        *harness.auth_token.write().await = Some(SecretString::from("TEST-TOKEN".to_string()));

        let params = KrakenWsBatchAddParams {
            symbol: "BTC/USD".to_string(),
            orders: vec![],
            token: SecretString::from("TEST-TOKEN"),
        };

        let identity = PendingRequest {
            operation: PendingOperation::BatchAdd,
            client_order_ids: vec![cl_a, cl_b],
            venue_order_ids: vec![None, None],
            command_id: None,
            ts_sent_ns: 0,
            new_quantity: None,
            new_price: None,
            new_trigger_price: None,
        };

        harness
            .state
            .batch_add(params, identity, 1)
            .expect("batch ok");

        let payloads = recv_send_payloads_until_cancel(&mut harness.cmd_rx).await;
        let cancel = payloads
            .iter()
            .find(|p| p.expose_secret().contains("\"cancel_order\""))
            .expect("compensating cancel missing");
        assert!(cancel.expose_secret().contains("O-A") && cancel.expose_secret().contains("O-B"),);
        assert_eq!(harness.state.pending_len(), 1);
        assert!(harness.event_rx.try_recv().is_err());

        let batch_req_id = payloads
            .iter()
            .find(|p| p.expose_secret().contains("\"batch_add\""))
            .and_then(|p| serde_json::from_str::<serde_json::Value>(p.expose_secret()).ok())
            .and_then(|v| v["req_id"].as_u64())
            .expect("batch req_id missing");

        let response = KrakenWsOrderResponse {
            method: KrakenWsMethod::BatchAdd,
            req_id: Some(batch_req_id),
            success: true,
            time_in: None,
            time_out: None,
            error: None,
            result: Some(KrakenWsOrderResponseResult::Order(KrakenWsOrderResult {
                order_id: None,
                cl_ord_id: None,
                order_userref: None,
                warning: None,
                orders: Some(vec![
                    KrakenWsBatchOrderResult {
                        success: false,
                        order_id: None,
                        cl_ord_id: Some("O-B".to_string()),
                        error: Some("Bad price".to_string()),
                    },
                    KrakenWsBatchOrderResult {
                        success: true,
                        order_id: Some("V-A".to_string()),
                        cl_ord_id: Some("O-A".to_string()),
                        error: None,
                    },
                ]),
            })),
        };

        harness.handle_response(&response, 10_000);

        let first = harness.recv_event();
        let second = harness.recv_event();
        let mut accepted = None;
        let mut rejected = None;

        for event in [first, second] {
            match event {
                OrderEventAny::Accepted(e) => {
                    accepted = Some((e.client_order_id, e.venue_order_id));
                }
                OrderEventAny::Rejected(e) => {
                    rejected = Some((e.client_order_id, e.reason));
                }
                other => panic!("expected Accepted or Rejected, was {other:?}"),
            }
        }

        assert_eq!(
            accepted.map(|(cl, venue)| (cl, venue.to_string())),
            Some((cl_a, "V-A".to_string()))
        );
        assert_eq!(
            rejected.map(|(cl, reason)| (cl, reason.to_string())),
            Some((cl_b, "Bad price".to_string()))
        );
        assert_eq!(harness.state.pending_len(), 0);
    }

    #[tokio::test]
    async fn test_clear_removes_timed_out_request() {
        let mut harness = make_harness(50);
        let cl_ord_id = ClientOrderId::from(CLIENT_ORDER_ID);
        register_default_identity(&harness.dispatch_state, cl_ord_id);
        *harness.auth_token.write().await = Some(SecretString::from("TEST-TOKEN".to_string()));

        let params = make_add_order_params("TEST-TOKEN");
        harness
            .state
            .submit(params, make_identity(PendingOperation::Submit), 1)
            .expect("submit ok");

        recv_send_payloads_until_cancel(&mut harness.cmd_rx).await;
        assert_eq!(harness.state.pending_len(), 1);

        harness.state.clear();

        assert_eq!(harness.state.pending_len(), 0);
    }

    #[tokio::test]
    async fn test_reset_cancellation_token_keeps_new_timeout_pending() {
        let mut harness = make_harness(50);
        let cl_ord_id = ClientOrderId::from(CLIENT_ORDER_ID);
        register_default_identity(&harness.dispatch_state, cl_ord_id);
        *harness.auth_token.write().await = Some(SecretString::from("TEST-TOKEN".to_string()));
        harness.pending_tasks.begin_shutdown();
        harness
            .pending_tasks
            .finish_shutdown(Duration::from_secs(1), Duration::from_secs(1))
            .await
            .expect("finish old timeout generation");
        harness
            .pending_tasks
            .start_generation()
            .expect("start timeout generation");
        let pending_spawner = harness
            .pending_tasks
            .spawner()
            .expect("pending task spawner");
        harness.state.reset_task_spawner(pending_spawner);

        harness
            .state
            .submit(
                make_add_order_params("TEST-TOKEN"),
                make_identity(PendingOperation::Submit),
                1,
            )
            .expect("submit ok");

        recv_send_payloads_until_cancel(&mut harness.cmd_rx).await;

        assert_eq!(harness.state.pending_len(), 1);
        assert!(harness.event_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn test_task_group_shutdown_aborts_pending_timeout() {
        let harness = make_harness(60_000);
        let cl_ord_id = ClientOrderId::from(CLIENT_ORDER_ID);
        register_default_identity(&harness.dispatch_state, cl_ord_id);

        let params = KrakenWsAddOrderParams {
            order_type: KrakenOrderType::Limit,
            side: KrakenOrderSide::Buy,
            order_qty: dec!(0.001),
            symbol: "BTC/USD".to_string(),
            token: SecretString::default(),
            limit_price: Some(dec!(50000)),
            time_in_force: None,
            expire_time: None,
            cl_ord_id: Some(CLIENT_ORDER_ID.to_string()),
            post_only: None,
            reduce_only: None,
            leverage: None,
            trigger: None,
            conditional: None,
        };

        let identity = make_identity(PendingOperation::Submit);
        harness
            .state
            .submit(params, identity, 1)
            .expect("submit ok");
        assert_eq!(harness.state.pending_len(), 1);

        harness.pending_tasks.begin_shutdown();

        // Cancellation clears the pending entry from a task on the global runtime,
        // so poll the condition rather than racing a fixed sleep.
        nautilus_common::testing::wait_until_async(
            || {
                let state = Arc::clone(&harness.state);
                async move { state.pending_len() == 0 }
            },
            Duration::from_secs(5),
        )
        .await;

        assert_eq!(
            harness.state.pending_len(),
            0,
            "pending entry must be cleared on cancellation",
        );
    }
}

#[cfg(test)]
mod property_tests {
    use nautilus_model::identifiers::ClientOrderId;
    use proptest::prelude::*;
    use rstest::rstest;

    use super::{tests::make_harness, *};
    use crate::websocket::spot_v2::messages::{KrakenWsBatchOrderResult, KrakenWsOrderResult};

    proptest! {
        #[rstest]
        fn no_pending_leak_on_random_response_interleaving(
            ops in proptest::collection::vec(
                prop_oneof![
                    Just((PendingOperation::Submit, true, 1_usize)),
                    Just((PendingOperation::Submit, false, 1_usize)),
                    Just((PendingOperation::Amend, true, 1_usize)),
                    Just((PendingOperation::Amend, false, 1_usize)),
                    Just((PendingOperation::Cancel, true, 1_usize)),
                    Just((PendingOperation::Cancel, false, 1_usize)),
                    (2_usize..=4_usize).prop_map(|n| (PendingOperation::BatchAdd, true, n)),
                    (2_usize..=4_usize).prop_map(|n| (PendingOperation::BatchAdd, false, n)),
                ],
                1..50_usize,
            )
        ) {
            let h = make_harness(60_000);
            let state = &h.state;
            let mut req_ids = Vec::new();

            for (op, success, leg_count) in &ops {
                let req_id = state.next_req_id();
                let client_order_ids: Vec<ClientOrderId> = (0..*leg_count)
                    .map(|i| ClientOrderId::from(format!("O-{req_id}-{i}").as_str()))
                    .collect();
                let venue_order_ids = vec![None; *leg_count];
                state.record_request(req_id, PendingRequest {
                    operation: *op,
                    client_order_ids: client_order_ids.clone(),
                    venue_order_ids,
                    command_id: None,
                    ts_sent_ns: 0,
                    new_quantity: None,
                    new_price: None,
                    new_trigger_price: None,
                });
                req_ids.push((req_id, *op, *success, client_order_ids));
            }
            let mut shuffled = req_ids.clone();
            shuffled.reverse();
            for (req_id, op, success, client_order_ids) in shuffled {
                let method = match op {
                    PendingOperation::Submit => KrakenWsMethod::AddOrder,
                    PendingOperation::Amend => KrakenWsMethod::AmendOrder,
                    PendingOperation::Cancel => KrakenWsMethod::CancelOrder,
                    PendingOperation::BatchAdd => KrakenWsMethod::BatchAdd,
                };
                let result = if op == PendingOperation::BatchAdd {
                    Some(KrakenWsOrderResponseResult::Order(KrakenWsOrderResult {
                        order_id: None,
                        cl_ord_id: None,
                        order_userref: None,
                        warning: None,
                        orders: Some(client_order_ids
                            .iter()
                            .enumerate()
                            .map(|(i, cid)| KrakenWsBatchOrderResult {
                                success,
                                order_id: success.then(|| format!("V-{req_id}-{i}")),
                                cl_ord_id: Some(cid.as_str().to_string()),
                                error: (!success).then(|| "test-error".to_string()),
                            })
                            .collect()),
                    }))
                } else {
                    None
                };
                let response = KrakenWsOrderResponse {
                    method,
                    req_id: Some(req_id),
                    success,
                    time_in: None,
                    time_out: None,
                    error: if success {
                        None
                    } else {
                        Some("test-error".to_string())
                    },
                    result,
                };
                state.handle_response(&response, 1, &|_, _| {});
            }
            prop_assert_eq!(state.pending_len(), 0);
        }
    }
}
