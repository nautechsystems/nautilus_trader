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
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::Context;
use nautilus_common::live::dst::{task, time};
use nautilus_core::{
    UUID4, UnixNanos,
    time::{AtomicTime, get_atomic_clock_realtime},
};
use nautilus_live::{ExecutionEventEmitter, execution::failure::CommandFailure, task::TaskSpawner};
use nautilus_model::{
    enums::{OrderSide, OrderType, TimeInForce},
    events::OrderDeniedReason,
    identifiers::{ClientOrderId, InstrumentId, StrategyId, VenueOrderId},
    orders::{Order, OrderAny},
    types::{Price, Quantity},
};
use nautilus_network::error::SendError;
use parking_lot::Mutex;
use rust_decimal::Decimal;
use tokio_util::sync::CancellationToken;

use super::{
    LOG_TARGET, LighterExecutionClient,
    binary_options::{
        BinaryOptionExecutionState, MAX_TAKER_DELAY_MS,
        validate_binary_option_increments_and_price, validate_binary_option_signing_precision,
    },
    orders::{
        bind_modify_target, decimal_from_ticks, integrator_attributes,
        validate_modify_order_amount, validate_order_amount,
    },
    probes::{
        ACKED_ORDER_LOOKUP_DELAY, AckedOrderProbeContext, parse_acked_tx_event,
        promote_cancel_submission, reject_modify_order, reject_pending_sendtx,
        reject_superseded_creates, release_modify_events, spawn_order_probe,
    },
};
use crate::{
    collateral::{CollateralCreateReservation, CollateralModifyReservation},
    common::{
        consts::{LIGHTER_MAX_BATCH_TX, SCHEDULED_CANCEL_REQUEST_TIMEOUT},
        credential::Credential,
        enums::{LighterCancelAllTimeInForce, LighterGroupingType, LighterTxStatus, LighterTxType},
        rate_limit::{LighterTxRateLimiter, await_tx_quota},
        symbol::MarketRegistry,
    },
    http::{client::LighterHttpClient, error::LighterHttpError, models::LighterTx},
    signing::{
        nonce::{NonceAllocation, NonceError, NonceManager},
        tx::{
            CancelAllOrdersTxInfo, CancelOrderTxInfo, CreateGroupedOrdersTxInfo, CreateOrderTxInfo,
            L2TxAttributes, ModifyOrderTxInfo, OrderInfo, TxContext, TxInfoJson, TxSigner,
        },
    },
    websocket::{
        LighterWsError,
        client::LighterWebSocketClient,
        dispatch::{
            PendingSendTx, PendingSendTxKind, TX_EXPIRY_CLOCK_MARGIN_MS, WsDispatchState,
            order_expiry_for, tx_hash_matches, validate_day_order_expiry,
        },
        messages::TX_BATCH_ID_PREFIX,
    },
};

/// Default `expired_at` window applied to a signed tx if the order does not
/// supply its own GTD expiry: 5 minutes from wall-clock at submission time.
pub(super) const DEFAULT_TX_EXPIRY_MS: i64 = 5 * 60 * 1_000;

pub(super) const BATCH_ACK_TIMEOUT: Duration = Duration::from_secs(10);

const ACCOUNT_CANCEL_CONFIRM_TIMEOUT: Duration = Duration::from_secs(10);

const STRATEGY_REASON_MAX_CHARS: usize = 512;

const NONCE_REFRESH_RETRY_INITIAL_DELAY: Duration = Duration::from_secs(1);

const NONCE_REFRESH_RETRY_MAX_DELAY: Duration = Duration::from_secs(30);

pub(super) const NONCE_CONNECTION_EPOCH_UNAVAILABLE: u64 = u64::MAX;

impl LighterExecutionClient {
    pub(super) async fn refresh_nonce(&self) -> anyhow::Result<()> {
        let Some(credential) = &self.credential else {
            return Ok(());
        };

        self.nonce_ready_connection_epoch
            .store(NONCE_CONNECTION_EPOCH_UNAVAILABLE, Ordering::Release);
        let _refresh_guard = self.nonce_submission_gate.write().await;

        let response = self
            .http_client
            .get_next_nonce(credential.account_index(), credential.api_key_index())
            .await
            .context("failed to fetch Lighter nextNonce")?;

        self.dispatch.nonce_manager.refresh(
            credential.account_index(),
            credential.api_key_index(),
            response.nonce,
        );

        // Release the latch in case a disconnect aborted recovery mid-task
        self.nonce_recovery_inflight.store(false, Ordering::Release);

        log::debug!(
            target: LOG_TARGET, "Refreshed Lighter nonce baseline: account_index={}, api_key_index={}, next_nonce={}",
            credential.account_index(),
            credential.api_key_index(),
            response.nonce,
        );
        Ok(())
    }

    pub(super) async fn sync_nonce_from_venue(&self) -> anyhow::Result<()> {
        let Some(credential) = &self.credential else {
            return Ok(());
        };

        let _refresh_guard = self.nonce_submission_gate.write().await;
        let response = self
            .http_client
            .get_next_nonce(credential.account_index(), credential.api_key_index())
            .await
            .context("failed to fetch Lighter nextNonce")?;
        self.dispatch.nonce_manager.sync_from_venue(
            credential.account_index(),
            credential.api_key_index(),
            response.nonce,
        )?;
        Ok(())
    }

    pub(super) fn build_tx_context(
        &self,
        credential: &Credential,
    ) -> anyhow::Result<ReservedTxContext> {
        reserve_tx_context(
            &self.ws_client,
            &self.nonce_ready_connection_epoch,
            &self.nonce_submission_gate,
            &self.tx_send_sequencer,
            &self.dispatch.nonce_manager,
            self.clock,
            credential,
            || self.spawn_nonce_window_recovery(credential),
        )
        .map_err(|e| {
            if let Some(nonce_err) = e.downcast_ref::<NonceError>() {
                anyhow::anyhow!("failed to allocate Lighter nonce: {nonce_err}")
            } else {
                e
            }
        })
    }

    fn spawn_nonce_window_recovery(&self, credential: &Credential) {
        if let Ok(spawner) = self.pending_tasks.spawner() {
            spawn_nonce_window_recovery_on_spawner(
                &self.nonce_recovery_inflight,
                &self.http_client,
                &self.dispatch.nonce_manager,
                &self.nonce_submission_gate,
                &spawner,
                credential,
            );
        } else {
            log::warn!(
                target: LOG_TARGET,
                "Skipping Lighter nonce recovery after shutdown began",
            );
        }
    }

    pub(super) fn fanout_dispatch_context(
        &self,
        credential: &Credential,
    ) -> anyhow::Result<FanoutDispatchContext> {
        let pending_tasks = self
            .pending_tasks
            .spawner()
            .context("Lighter task admission is closed")?;
        Ok(FanoutDispatchContext {
            clock: self.clock,
            chain_id: self.config.chain_id(),
            use_gtd: self.config.use_gtd,
            integrator_account_index: self.integrator_account_index(),
            emitter: self.emitter.clone(),
            credential: credential.clone(),
            http_client: self.http_client.clone(),
            registry: Arc::clone(&self.registry),
            binary_option_state: self.binary_option_state.clone(),
            ws_client: self.ws_client.clone(),
            tx_rate_limiter: Arc::clone(&self.tx_rate_limiter),
            tx_send_sequencer: self.tx_send_sequencer.clone(),
            nonce_submission_gate: Arc::clone(&self.nonce_submission_gate),
            nonce_ready_connection_epoch: Arc::clone(&self.nonce_ready_connection_epoch),
            dispatch: self.dispatch.clone(),
            nonce_recovery_inflight: Arc::clone(&self.nonce_recovery_inflight),
            pending_tasks,
        })
    }
}

#[derive(Clone)]
pub(super) struct NonceRefreshRetry {
    pub(super) http_client: LighterHttpClient,
    pub(super) dispatch: WsDispatchState,
    pub(super) credential: Option<Credential>,
    pub(super) submission_gate: Arc<tokio::sync::RwLock<()>>,
    pub(super) ready_connection_epoch: Arc<AtomicU64>,
    pub(super) scheduled_cancel_notify: Arc<tokio::sync::Notify>,
    pub(super) ws_client: LighterWebSocketClient,
    pub(super) cancellation_token: CancellationToken,
    pub(super) pending_tasks: TaskSpawner,
}

impl NonceRefreshRetry {
    pub(super) fn spawn(self, connection_epoch: u64) {
        let pending_tasks = self.pending_tasks.clone();

        let future = async move {
            let Some(credential) = self.credential else {
                return;
            };

            let mut retry_delay = NONCE_REFRESH_RETRY_INITIAL_DELAY;

            loop {
                tokio::select! {
                    biased;
                    () = self.cancellation_token.cancelled() => return,
                    () = time::sleep(retry_delay) => {}
                }

                if self.ws_client.connection_epoch() != connection_epoch
                    || self.ready_connection_epoch.load(Ordering::Acquire) == connection_epoch
                {
                    return;
                }

                let _refresh_guard = tokio::select! {
                    biased;
                    () = self.cancellation_token.cancelled() => return,
                    guard = self.submission_gate.write() => guard,
                };

                if self.ws_client.connection_epoch() != connection_epoch
                    || self.ready_connection_epoch.load(Ordering::Acquire) == connection_epoch
                {
                    return;
                }

                let result = tokio::select! {
                    biased;
                    () = self.cancellation_token.cancelled() => return,
                    result = refresh_nonce_baseline(
                        &self.dispatch, &self.http_client, &credential, connection_epoch,
                        get_atomic_clock_realtime().get_time_ns(),
                    ) => result,
                };

                match result {
                    Ok(next_nonce) => {
                        if self.ws_client.connection_epoch() != connection_epoch {
                            return;
                        }

                        self.ready_connection_epoch
                            .store(connection_epoch, Ordering::Release);
                        self.scheduled_cancel_notify.notify_one();
                        log::info!(
                            target: LOG_TARGET, "Recovered Lighter nonce refresh: account_index={}, \
                             connection_epoch={connection_epoch}, next_nonce={next_nonce}",
                            credential.account_index(),
                        );
                        return;
                    }
                    Err(e) => {
                        log::warn!(
                            target: LOG_TARGET, "Failed to retry Lighter nonce refresh for connection epoch \
                             {connection_epoch}: {e}",
                        );
                    }
                }

                retry_delay = retry_delay
                    .saturating_mul(2)
                    .min(NONCE_REFRESH_RETRY_MAX_DELAY);
            }
        };

        if let Err(e) = pending_tasks.spawn(future) {
            log::debug!(target: LOG_TARGET, "Skipping Lighter nonce refresh retry during shutdown: {e}");
        }
    }
}

#[derive(Debug)]
pub(super) struct ReservedTxContext {
    pub(super) context: TxContext,
    pub(super) send_reservation: TxSendReservation,
}

#[derive(Clone, Debug)]
pub(super) struct TxSendSequencer {
    state: Arc<Mutex<TxSendSequencerState>>,
    version: Arc<AtomicU64>,
    changed: tokio::sync::watch::Sender<u64>,
}

impl TxSendSequencer {
    pub(super) fn new() -> Self {
        let (changed, _) = tokio::sync::watch::channel(0);

        Self {
            state: Arc::new(Mutex::new(TxSendSequencerState::default())),
            version: Arc::new(AtomicU64::new(0)),
            changed,
        }
    }

    fn reserve(
        &self,
        account_index: i64,
        api_key_index: u8,
        allocate_nonce: impl FnOnce() -> Result<NonceAllocation, NonceError>,
    ) -> Result<TxSendReservation, NonceError> {
        let key = TxSendKey {
            account_index,
            api_key_index,
        };

        let mut state = self.state.lock();
        let allocation = allocate_nonce()?;
        *state
            .pending
            .entry(key)
            .or_default()
            .entry(allocation.nonce)
            .or_default() += 1;
        drop(state);
        self.notify_waiters();
        Ok(TxSendReservation {
            sequencer: self.clone(),
            key,
            allocation,
            released: false,
            nonce_guard: None,
            connection_epoch: 0,
            expired_at: 0,
        })
    }

    async fn wait_for_turn(&self, key: TxSendKey, nonce: i64) {
        let mut changed = self.changed.subscribe();

        loop {
            if self.ready_to_send(key, nonce) {
                return;
            }

            if changed.changed().await.is_err() {
                task::yield_now().await;
            }
        }
    }

    fn release(&self, key: TxSendKey, nonce: i64) {
        let mut state = self.state.lock();
        let should_notify = if let Some(pending) = state.pending.get_mut(&key) {
            let removed = if let Some(count) = pending.get_mut(&nonce) {
                *count -= 1;

                if *count == 0 {
                    pending.remove(&nonce);
                }

                true
            } else {
                false
            };

            if pending.is_empty() {
                state.pending.remove(&key);
            }

            removed
        } else {
            false
        };

        drop(state);

        if should_notify {
            self.notify_waiters();
        }
    }

    fn ready_to_send(&self, key: TxSendKey, nonce: i64) -> bool {
        let state = self.state.lock();
        state
            .pending
            .get(&key)
            .and_then(|pending| pending.first_key_value())
            .is_none_or(|(first, _)| *first >= nonce)
    }

    fn notify_waiters(&self) {
        let version = self.version.fetch_add(1, Ordering::AcqRel) + 1;
        let _ = self.changed.send(version);
    }
}

#[derive(Debug, Default)]
struct TxSendSequencerState {
    pending: BTreeMap<TxSendKey, BTreeMap<i64, usize>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct TxSendKey {
    account_index: i64,
    api_key_index: u8,
}

#[derive(Debug)]
pub(super) struct TxSendReservation {
    sequencer: TxSendSequencer,
    key: TxSendKey,
    pub(super) allocation: NonceAllocation,
    released: bool,
    nonce_guard: Option<tokio::sync::OwnedRwLockReadGuard<()>>,
    pub(super) connection_epoch: u64,
    pub(super) expired_at: i64,
}

impl TxSendReservation {
    fn with_nonce_ownership(
        mut self,
        nonce_guard: tokio::sync::OwnedRwLockReadGuard<()>,
        connection_epoch: u64,
        expired_at: i64,
    ) -> Self {
        self.nonce_guard = Some(nonce_guard);
        self.connection_epoch = connection_epoch;
        self.expired_at = expired_at;
        self
    }

    pub(super) async fn wait_for_turn(&self) {
        self.sequencer
            .wait_for_turn(self.key, self.allocation.nonce)
            .await;
    }

    pub(super) fn release(&mut self) {
        if self.released {
            return;
        }

        self.sequencer.release(self.key, self.allocation.nonce);
        self.nonce_guard.take();
        self.released = true;
    }
}

impl Drop for TxSendReservation {
    fn drop(&mut self) {
        self.release();
    }
}

pub(super) struct PreparedCreateOrder {
    command_id: Option<UUID4>,
    order: OrderAny,
    pub(super) client_order_index: i64,
    pub(super) tx_info: Box<serde_json::value::RawValue>,
    pub(super) nonce: i64,
    pub(super) api_key_index: u8,
    pub(super) tx_hash: String,
    pub(super) own_delay_ms: u64,
    pub(super) send_reservation: TxSendReservation,
    pub(super) rollback_guard: TxDispatchGuard,
}

pub(super) struct CreateOrderPlan {
    pub(super) command_id: Option<UUID4>,
    pub(super) order: OrderAny,
    pub(super) market_index: i64,
    pub(super) base_amount: i64,
    pub(super) price: u32,
    pub(super) price_precision: u8,
    pub(super) size_precision: u8,
    pub(super) order_type: u8,
    pub(super) time_in_force: u8,
    pub(super) trigger_price: u32,
    pub(super) order_expiry: i64,
    pub(super) attributes: L2TxAttributes,
    pub(super) is_binary_option: bool,
    pub(super) own_delay_ms: u64,
}

impl CreateOrderPlan {
    fn order_info(&self, client_order_index: i64) -> OrderInfo {
        OrderInfo {
            market_index: self.market_index,
            client_order_index,
            base_amount: self.base_amount,
            price: self.price,
            is_ask: self.order.order_side() == OrderSide::Sell,
            order_type: self.order_type,
            time_in_force: self.time_in_force,
            reduce_only: self.order.is_reduce_only(),
            trigger_price: self.trigger_price,
            order_expiry: self.order_expiry,
        }
    }
}

pub(super) struct CreateGroupPlan {
    pub(super) command_id: Option<UUID4>,
    pub(super) grouping_type: LighterGroupingType,
    pub(super) orders: Vec<CreateOrderPlan>,
}

pub(super) struct PreparedCancelOrder {
    command_id: Option<UUID4>,
    client_order_id: ClientOrderId,
    strategy_id: StrategyId,
    instrument_id: InstrumentId,
    venue_order_id: Option<VenueOrderId>,
    tx_info: Box<serde_json::value::RawValue>,
    pub(super) nonce: i64,
    api_key_index: u8,
    pub(super) tx_hash: String,
    pub(super) send_reservation: TxSendReservation,
}

pub(super) struct CancelOrderPlan {
    pub(super) command_id: Option<UUID4>,
    pub(super) client_order_id: ClientOrderId,
    pub(super) strategy_id: StrategyId,
    pub(super) instrument_id: InstrumentId,
    pub(super) venue_order_id: Option<VenueOrderId>,
    pub(super) market_index: i64,
    pub(super) venue_index: i64,
}

#[derive(Clone)]
pub(super) struct FanoutDispatchContext {
    pub(super) clock: &'static AtomicTime,
    chain_id: u32,
    pub(super) use_gtd: bool,
    integrator_account_index: Option<u64>,
    emitter: ExecutionEventEmitter,
    credential: Credential,
    http_client: LighterHttpClient,
    registry: Arc<MarketRegistry>,
    binary_option_state: BinaryOptionExecutionState,
    pub(super) ws_client: LighterWebSocketClient,
    tx_rate_limiter: Arc<LighterTxRateLimiter>,
    tx_send_sequencer: TxSendSequencer,
    nonce_submission_gate: Arc<tokio::sync::RwLock<()>>,
    pub(super) nonce_ready_connection_epoch: Arc<AtomicU64>,
    dispatch: WsDispatchState,
    nonce_recovery_inflight: Arc<AtomicBool>,
    pending_tasks: TaskSpawner,
}

impl FanoutDispatchContext {
    pub(super) async fn refresh_scheduled_cancel(&self, timeout_secs: u64) -> anyhow::Result<()> {
        let deadline = self
            .clock
            .get_time_ms()
            .checked_add(timeout_secs * 1_000)
            .and_then(|deadline| i64::try_from(deadline).ok())
            .context("scheduled cancellation deadline overflows milliseconds")?;
        let cancellation = self.pending_tasks.cancellation_token().child_token();
        let _guard = cancellation.clone().drop_guard();
        time::timeout(
            SCHEDULED_CANCEL_REQUEST_TIMEOUT,
            self.send_cancel_all(
                LighterCancelAllTimeInForce::Scheduled,
                deadline,
                true,
                cancellation,
            ),
        )
        .await
        .context("scheduled cancellation request timed out")??;
        Ok(())
    }

    pub(super) async fn send_cancel_all(
        &self,
        time_in_force: LighterCancelAllTimeInForce,
        scheduled_time_ms: i64,
        require_execution: bool,
        cancellation: CancellationToken,
    ) -> anyhow::Result<String> {
        let credential = &self.credential;
        let signer = credential.tx_signer()?;
        let ReservedTxContext {
            context,
            mut send_reservation,
        } = self.build_tx_context()?;

        let mut rollback_guard = TxDispatchGuard::new(
            self.dispatch.clone(),
            credential,
            Some(send_reservation.allocation),
        );

        let tx = CancelAllOrdersTxInfo {
            context,
            time_in_force: time_in_force as u8,
            scheduled_time_ms,
            skip_nonce: 0,
            cancel_all_market_index: None,
        };

        let signed = signer.sign(&tx, self.chain_id)?;
        let tx_info = TxInfoJson::cancel_all_orders(&tx, &signed)?;
        let tx_info = serde_json::value::RawValue::from_string(tx_info)
            .context("failed to wrap signed Lighter account cancellation JSON")?;
        let tx_hash = signed.tx_hash_hex();
        let connection_epoch = send_reservation.connection_epoch;
        let ws_client = self.ws_client.clone();
        let dispatch = self.dispatch.clone();
        let credential = credential.clone();
        let clock = self.clock;
        let tx_rate_limiter = self.tx_rate_limiter.clone();
        let dispatched_hash = tx_hash.clone();
        let (response_tx, response_rx) = tokio::sync::oneshot::channel();

        self.pending_tasks
            .spawn(async move {
                {
                    let ready = async {
                        send_reservation.wait_for_turn().await;
                        await_tx_quota(&tx_rate_limiter).await;
                    };

                    tokio::pin!(ready);
                    tokio::select! {
                        biased;
                        () = cancellation.cancelled() => {
                            // Later signed commands depend on a non-tail nonce reaching the venue
                            if matches!(dispatch.nonce_manager.ack_failure_if_owned(
                                context.account_index,
                                context.api_key_index,
                                context.nonce,
                                send_reservation.allocation.id,
                            ), Ok(true)) {
                                rollback_guard.disarm();
                                return;
                            }
                            ready.await;
                        }
                        () = &mut ready => {},
                    }
                }

                let submitted_at = clock.get_time_ns();
                let now_ms = (submitted_at.as_u64() / 1_000_000) as i64;
                dispatch.enqueue_pending_sendtx_with_delay(
                    context.account_index,
                    PendingSendTx {
                        batch_id: None,
                        connection_epoch,
                        kind: PendingSendTxKind::Other,
                        submitted_at,
                        expected_delay_ms: 0,
                        nonce: context.nonce,
                        nonce_hold_until: Some(send_reservation.expired_at),
                        nonce_allocation_id: send_reservation.allocation.id,
                        api_key_index: context.api_key_index,
                        tx_hash: dispatched_hash.clone(),
                    },
                    now_ms,
                    0,
                );

                rollback_guard.disarm();
                let response = ws_client.send_tx_on_connection(
                    LighterTxType::CancelAllOrders as u8,
                    tx_info,
                    Some(&dispatched_hash),
                    connection_epoch,
                ).await;

                if let Err(e) = &response {
                    let failure =
                        classify_lighter_ws_command_failure("cancel_all_orders_account", e);
                    log::warn!(
                        target: LOG_TARGET, "Lighter account cancellation transaction {dispatched_hash} dispatch failed, nonce={}: {failure:?}; diagnostic={e}",
                        context.nonce,
                    );

                    if !matches!(failure, CommandFailure::Ambiguous(_)) {
                        dispatch.remove_pending_sendtx_by_hash(connection_epoch, &dispatched_hash);
                        rollback_tx_dispatch(&dispatch, &credential, send_reservation.allocation);
                    }
                }

                send_reservation.release();
                let _ = response_tx.send(response);
            })
            .context("failed to spawn Lighter account cancellation")?;

        let response = response_rx.await.with_context(|| {
            format!("Lighter account cancellation transaction {tx_hash} dispatch outcome unknown after session shutdown")
        })?;

        response.with_context(|| {
            format!("failed to submit Lighter account cancellation transaction {tx_hash}")
        })?;

        let confirmation = async {
            loop {
                match self.http_client.get_tx(tx_hash.clone()).await {
                    Ok(tx) => {
                        if self.apply_cancel_all_receipt(
                            &tx,
                            &tx_hash,
                            context,
                            require_execution,
                        )? {
                            return Ok(tx_hash.clone());
                        }
                    }
                    Err(LighterHttpError::Venue { code: 21500, .. }) => {}
                    Err(e) => {
                        return Err(e).with_context(|| {
                            format!("failed to look up Lighter account cancellation transaction {tx_hash}")
                        });
                    }
                }

                time::sleep(ACKED_ORDER_LOOKUP_DELAY).await;
            }
        };

        time::timeout(
            if require_execution {
                SCHEDULED_CANCEL_REQUEST_TIMEOUT
            } else {
                ACCOUNT_CANCEL_CONFIRM_TIMEOUT
            },
            confirmation,
        )
        .await
        .with_context(|| {
            format!("Lighter account cancellation transaction {tx_hash} confirmation timed out")
        })?
    }

    fn apply_cancel_all_receipt(
        &self,
        tx: &LighterTx,
        tx_hash: &str,
        context: TxContext,
        require_execution: bool,
    ) -> anyhow::Result<bool> {
        let matches = tx_hash_matches(&tx.hash, tx_hash)
            && tx.tx_type == LighterTxType::CancelAllOrders as u8
            && tx.account_index == self.credential.account_index()
            && tx.api_key_index == context.api_key_index
            && tx.nonce == context.nonce;

        if tx.status == LighterTxStatus::Failed {
            if matches {
                self.dispatch
                    .release_pending_nonce(context.api_key_index, context.nonce, tx_hash);
            }

            anyhow::bail!(
                "Lighter account cancellation transaction {tx_hash} failed: {}",
                tx.event_info,
            );
        }

        if require_execution && tx.status != LighterTxStatus::Executed {
            return Ok(false);
        }

        if tx.status == LighterTxStatus::Executed {
            anyhow::ensure!(
                !require_execution || matches,
                "Lighter scheduled cancellation transaction identity mismatch",
            );

            if matches {
                reject_superseded_creates(
                    &self.dispatch,
                    &self.emitter,
                    context.api_key_index,
                    context.nonce,
                    tx_hash,
                    self.clock.get_time_ns(),
                );
            }
        }

        let event = parse_acked_tx_event(&tx.event_info).with_context(|| {
            format!("failed to parse Lighter account cancellation transaction {tx_hash} event")
        })?;

        anyhow::ensure!(
            event.app_error.is_empty(),
            "Lighter account cancellation transaction {tx_hash} failed: {}",
            event.app_error,
        );

        Ok(true)
    }

    pub(super) async fn dispatch_batch_plans(&self, plans: Vec<BatchOrderPlan>) {
        for chunk in plans.chunks(LIGHTER_MAX_BATCH_TX) {
            let mut batch = Vec::with_capacity(chunk.len());
            let mut remaining = chunk.iter().peekable();
            let mut retry_delay = NONCE_REFRESH_RETRY_INITIAL_DELAY;

            while let Some(plan) = remaining.peek() {
                match self.sign_batch_plan(plan) {
                    Ok(prepared) => {
                        batch.push(prepared);
                        retry_delay = NONCE_REFRESH_RETRY_INITIAL_DELAY;
                    }
                    Err(e) if should_retry_batch_signing(&e) => {
                        self.send_batch(std::mem::take(&mut batch)).await;
                        time::sleep(retry_delay).await;
                        retry_delay = (retry_delay * 2).min(NONCE_REFRESH_RETRY_MAX_DELAY);
                        continue;
                    }
                    Err(e) => self.reject_batch_plan(plan, &format!("{e:#}")),
                }

                remaining.next();
            }

            self.send_batch(batch).await;
        }
    }

    pub(super) fn probe_context(&self) -> AckedOrderProbeContext {
        AckedOrderProbeContext {
            http_client: self.http_client.clone(),
            registry: Arc::clone(&self.registry),
            credential: self.credential.clone(),
            dispatch: self.dispatch.clone(),
            account_id: self.emitter.account_id(),
            clock: self.clock,
            emitter: self.emitter.clone(),
            connection_epoch: self.ws_client.connection_epoch_atomic(),
            cancellation_token: self.pending_tasks.cancellation_token(),
            pending_tasks: self.pending_tasks.clone(),
        }
    }

    fn revalidate_binary_option_modify_plan(
        &self,
        plan: &mut ModifyOrderPlan,
    ) -> anyhow::Result<()> {
        if !plan.is_binary_option {
            return Ok(());
        }

        let now_ms = (self.clock.get_time_ns().as_u64() / 1_000_000) as i64;
        let state = self
            .binary_option_state
            .validate_live_signing_state(plan.instrument_id, now_ms)?;
        validate_binary_option_signing_precision(
            &state.instrument,
            plan.price_precision,
            plan.size_precision,
        )?;
        validate_modify_order_amount(
            &state.instrument,
            Some(&state),
            plan.new_qty,
            plan.new_limit_price,
            plan.price,
            plan.price_precision,
            plan.base_amount,
            plan.reduced_amount,
            plan.reduce_only,
        )?;
        let new_price = decimal_from_ticks(plan.price, plan.price_precision);
        let current_price = plan.current_price.unwrap_or(new_price);

        let reservation = CollateralModifyReservation {
            client_order_id: plan.client_order_id,
            venue_order_id: plan.venue_order_id,
            command_id: plan.command_id,
            instrument_id: plan.instrument_id,
            market_id: plan.market_index,
            side: plan.order_side,
            current_leaves_qty: plan.current_leaves_qty,
            current_price,
            new_leaves_qty: plan.new_leaves_qty,
            new_price,
            full_payout: state.full_payout(),
        };

        self.dispatch.bo_collateral.reserve_modify(reservation)?;
        plan.own_delay_ms = state.effective_taker_delay_ms();
        Ok(())
    }

    pub(super) fn sign_prepared_modify_plan(
        &self,
        plan: &mut ModifyOrderPlan,
    ) -> anyhow::Result<PreparedModifyOrder> {
        self.revalidate_binary_option_modify_plan(plan)?;

        let result = (|| -> anyhow::Result<PreparedModifyOrder> {
            let signer = self.credential.tx_signer()?;
            let reserved = self.build_tx_context()?;
            self.sign_modify_order(plan, reserved, signer)
        })();

        if result.is_err() && plan.is_binary_option {
            self.dispatch
                .bo_collateral
                .rollback_modify(&plan.client_order_id, plan.command_id);
        }

        result
    }

    pub(super) fn sign_batch_plan(&self, plan: &BatchOrderPlan) -> anyhow::Result<PreparedBatchTx> {
        match plan {
            BatchOrderPlan::Create(plan) => self.sign_create_order(plan).map(PreparedBatchTx::from),
            BatchOrderPlan::CreateGroup(plan) => self.sign_create_group(plan),
            BatchOrderPlan::Modify(plan) => {
                let mut refreshed_plan = plan.clone();
                self.sign_prepared_modify_plan(&mut refreshed_plan)
                    .map(PreparedBatchTx::from)
            }
            BatchOrderPlan::Cancel(plan, emit) => self
                .sign_cancel_order(plan)
                .map(|prepared| PreparedBatchTx::from((prepared, *emit))),
        }
    }

    pub(super) fn reject_batch_plan(&self, plan: &BatchOrderPlan, error: &str) {
        match plan {
            BatchOrderPlan::CreateGroup(plan) => {
                for leg in &plan.orders {
                    self.emitter.emit_order_denied(
                        &leg.order,
                        &format!("Lighter grouped submit failed: {error}"),
                        leg.command_id.or(plan.command_id),
                    );
                }
            }
            BatchOrderPlan::Create(plan) => {
                let reason = OrderDeniedReason::SubmitFailed {
                    detail: format!("Lighter submit_order_list failed: {error}"),
                };

                self.emitter
                    .emit_order_denied(&plan.order, &reason.to_string(), plan.command_id);
            }
            BatchOrderPlan::Modify(plan) => {
                let mut events = self.dispatch.order_events.lock();

                if self
                    .dispatch
                    .clear_pending_modify_if_command(&plan.client_order_id, plan.command_id)
                {
                    self.emitter.emit_order_modify_denied_event(
                        plan.strategy_id,
                        plan.instrument_id,
                        plan.client_order_id,
                        plan.venue_order_id,
                        &format!("Lighter modify_order failed: {error}"),
                        self.clock.get_time_ns(),
                        Some(plan.command_id),
                    );

                    release_modify_events(
                        plan.client_order_id,
                        &self.dispatch,
                        &self.emitter,
                        &mut events,
                    );
                }
            }
            BatchOrderPlan::Cancel(plan, _) => {
                let Some(command_id) = plan.command_id else {
                    return;
                };

                self.dispatch
                    .clear_pending_cancel_if_command(&plan.client_order_id, command_id);
                let reason = format!("Lighter cancel_order failed: {error}");

                self.emitter.emit_order_cancel_denied_event(
                    plan.strategy_id,
                    plan.instrument_id,
                    plan.client_order_id,
                    plan.venue_order_id,
                    &reason,
                    self.clock.get_time_ns(),
                    Some(command_id),
                );
            }
        }
    }

    pub(super) fn build_tx_context(&self) -> anyhow::Result<ReservedTxContext> {
        reserve_tx_context(
            &self.ws_client,
            &self.nonce_ready_connection_epoch,
            &self.nonce_submission_gate,
            &self.tx_send_sequencer,
            &self.dispatch.nonce_manager,
            self.clock,
            &self.credential,
            || self.spawn_nonce_window_recovery(),
        )
    }

    fn spawn_nonce_window_recovery(&self) {
        spawn_nonce_window_recovery_on_spawner(
            &self.nonce_recovery_inflight,
            &self.http_client,
            &self.dispatch.nonce_manager,
            &self.nonce_submission_gate,
            &self.pending_tasks,
            &self.credential,
        );
    }

    pub(super) fn sign_create_order(
        &self,
        plan: &CreateOrderPlan,
    ) -> anyhow::Result<PreparedCreateOrder> {
        self.validate_signing_expiry(plan)?;

        let cloid = plan.order.client_order_id();
        let signer = self.credential.tx_signer()?;

        let own_delay_ms = if plan.is_binary_option {
            let now_ms = (self.clock.get_time_ns().as_u64() / 1_000_000) as i64;
            let state = self
                .binary_option_state
                .validate_live_signing_state(plan.order.instrument_id(), now_ms)?;
            validate_binary_option_signing_precision(
                &state.instrument,
                plan.price_precision,
                plan.size_precision,
            )?;
            let limit_price = (plan.order.order_type() == OrderType::Limit)
                .then(|| plan.order.price())
                .flatten();
            validate_binary_option_increments_and_price(
                &state.instrument,
                plan.order.quantity(),
                limit_price,
                plan.price,
                state.settlement_cap,
            )?;
            validate_order_amount(
                &state.instrument,
                plan.order.quantity(),
                plan.price,
                plan.price_precision,
                plan.order.is_reduce_only(),
            )?;

            let price = decimal_from_ticks(plan.price, plan.price_precision);
            let is_resting = plan.order.order_type() == OrderType::Limit
                && !matches!(
                    plan.order.time_in_force(),
                    TimeInForce::Ioc | TimeInForce::Fok
                );

            let reservation = CollateralCreateReservation {
                client_order_id: cloid,
                instrument_id: plan.order.instrument_id(),
                market_id: plan.market_index,
                side: plan.order.order_side(),
                quantity: plan.order.quantity().as_decimal(),
                price,
                full_payout: state.full_payout(),
                is_resting,
            };

            self.dispatch.bo_collateral.reserve_create(reservation)?;

            if plan.order.is_post_only() {
                0
            } else {
                state.effective_taker_delay_ms()
            }
        } else {
            plan.own_delay_ms
        };

        let release_collateral = |_: &anyhow::Error| {
            if plan.is_binary_option {
                self.dispatch.bo_collateral.release_local_order(&cloid);
            }
        };

        let ReservedTxContext {
            context,
            send_reservation,
        } = self.build_tx_context().inspect_err(release_collateral)?;

        let nonce = context.nonce;
        let api_key_index = context.api_key_index;
        let rollback_guard = TxDispatchGuard::new(
            self.dispatch.clone(),
            &self.credential,
            Some(send_reservation.allocation),
        );

        // Publish the identity after reserving the nonce so a cancel that reads it takes a higher one
        let client_order_index = self
            .dispatch
            .register_create_identity(&plan.order)
            .inspect_err(release_collateral)?;
        let rollback_guard = rollback_guard.with_order_identity(cloid, client_order_index);

        let tx = CreateOrderTxInfo {
            context,
            order: plan.order_info(client_order_index),
            attributes: plan.attributes,
        };

        let signed = signer.sign(&tx, self.chain_id)?;

        let tx_info =
            serde_json::value::RawValue::from_string(TxInfoJson::create_order(&tx, &signed)?)
                .context("failed to wrap signed Lighter tx_info JSON")?;

        Ok(PreparedCreateOrder {
            command_id: plan.command_id,
            order: plan.order.clone(),
            client_order_index,
            tx_info,
            nonce,
            api_key_index,
            tx_hash: signed.tx_hash_hex(),
            own_delay_ms,
            send_reservation,
            rollback_guard,
        })
    }

    pub(super) fn sign_create_group(
        &self,
        plan: &CreateGroupPlan,
    ) -> anyhow::Result<PreparedBatchTx> {
        for leg in &plan.orders {
            self.validate_day_expiry(leg)?;
        }

        let signer = self.credential.tx_signer()?;
        let reserved = self.build_tx_context()?;
        let mut guards = Vec::with_capacity(plan.orders.len());
        let mut orders = Vec::with_capacity(plan.orders.len());
        let mut bodies = Vec::with_capacity(plan.orders.len());

        let mut nonce_guard = TxDispatchGuard::new(
            self.dispatch.clone(),
            &self.credential,
            Some(reserved.send_reservation.allocation),
        );

        for leg in &plan.orders {
            let index = self.dispatch.register_create_identity(&leg.order)?;
            guards.push(
                TxDispatchGuard::new(self.dispatch.clone(), &self.credential, None)
                    .with_order_identity(leg.order.client_order_id(), index),
            );
            bodies.push(leg.order_info(index));
            orders.push((leg.order.clone(), index));
        }

        let tx = CreateGroupedOrdersTxInfo {
            context: reserved.context,
            grouping_type: plan.grouping_type,
            orders: bodies,
            attributes: plan.orders[0].attributes,
        };

        let signed = signer.sign(&tx, self.chain_id)?;
        let tx_info = serde_json::value::RawValue::from_string(TxInfoJson::create_grouped_orders(
            &tx, &signed,
        )?)
        .context("failed to wrap signed Lighter grouped tx_info JSON")?;

        for guard in &mut guards {
            guard.disarm();
        }

        nonce_guard.disarm();
        Ok(PreparedBatchTx {
            tx_type: LighterTxType::CreateGroupedOrders as u8,
            tx_info,
            pending: PendingSendTx {
                batch_id: None,
                connection_epoch: reserved.send_reservation.connection_epoch,
                kind: PendingSendTxKind::CreateGroup {
                    command_id: plan.command_id,
                    orders,
                },
                submitted_at: UnixNanos::default(),
                expected_delay_ms: 0,
                nonce: reserved.context.nonce,
                nonce_hold_until: Some(reserved.send_reservation.expired_at),
                nonce_allocation_id: reserved.send_reservation.allocation.id,
                api_key_index: reserved.context.api_key_index,
                tx_hash: signed.tx_hash_hex(),
            },
            send_reservation: reserved.send_reservation,
            rollback_guard: None,
        })
    }

    fn validate_signing_expiry(&self, plan: &CreateOrderPlan) -> anyhow::Result<()> {
        self.validate_day_expiry(plan)?;

        if plan.is_binary_option
            && plan.order.time_in_force() == TimeInForce::Gtd
            && let Some(expire_time) = plan.order.expire_time()
        {
            let now = self.clock.get_time_ns();
            anyhow::ensure!(
                expire_time > now,
                "Lighter GTD expire_time has already elapsed before signing",
            );
            order_expiry_for(
                plan.order.order_type(),
                &plan.order.time_in_force(),
                Some(expire_time),
                now,
                self.use_gtd,
            )?;
        }

        Ok(())
    }

    fn validate_day_expiry(&self, plan: &CreateOrderPlan) -> anyhow::Result<()> {
        if plan.order.time_in_force() == TimeInForce::Day {
            validate_day_order_expiry(self.clock.get_time_ns(), plan.order_expiry)?;
        }

        Ok(())
    }

    pub(super) async fn send_create_order(&self, prepared: PreparedCreateOrder) {
        let PreparedCreateOrder {
            command_id,
            order,
            client_order_index,
            tx_info,
            nonce,
            api_key_index,
            tx_hash,
            own_delay_ms,
            mut send_reservation,
            mut rollback_guard,
        } = prepared;
        let connection_epoch = send_reservation.connection_epoch;
        let client_order_id = order.client_order_id();

        self.emitter.emit_order_submitted(&order, command_id);
        log::debug!(target: LOG_TARGET, "Lighter submit_order: queueing CreateOrder tx for {client_order_id}");
        send_reservation.wait_for_turn().await;
        await_tx_quota(&self.tx_rate_limiter).await;
        let submitted_at = self.clock.get_time_ns();
        let now_ms = (submitted_at.as_u64() / 1_000_000) as i64;
        self.dispatch.enqueue_pending_sendtx_with_delay(
            self.credential.account_index(),
            PendingSendTx {
                batch_id: None,
                connection_epoch,
                kind: PendingSendTxKind::Create {
                    command_id,
                    order: Box::new(order.clone()),
                    client_order_index,
                },
                submitted_at,
                expected_delay_ms: 0,
                nonce,
                nonce_hold_until: Some(send_reservation.expired_at),
                nonce_allocation_id: send_reservation.allocation.id,
                api_key_index,
                tx_hash: tx_hash.clone(),
            },
            now_ms,
            own_delay_ms,
        );

        rollback_guard.disarm();

        if let Err(e) = self
            .ws_client
            .send_tx_on_connection(
                LighterTxType::CreateOrder as u8,
                tx_info,
                Some(&tx_hash),
                connection_epoch,
            )
            .await
        {
            let failure = classify_lighter_ws_command_failure("submit_order", &e);
            let reason = command_failure_reason(&failure);

            if matches!(&failure, CommandFailure::Ambiguous(_)) {
                log::warn!(
                    target: LOG_TARGET, "Lighter submit_order dispatch outcome unknown for {client_order_id}: {reason}; \
                     retaining pending state for venue reconciliation; diagnostic={e:?}",
                );
            } else {
                log::warn!(target: LOG_TARGET, "{reason} for {client_order_id}; diagnostic={e:?}");
                self.dispatch
                    .remove_pending_sendtx_by_hash(connection_epoch, &tx_hash);
                rollback_tx_dispatch_create(
                    &self.dispatch,
                    &self.credential,
                    client_order_index,
                    &client_order_id,
                    send_reservation.allocation,
                );
                self.emitter.emit_order_rejected(
                    &order,
                    reason,
                    self.clock.get_time_ns(),
                    false,
                    command_id,
                );
            }
        }

        send_reservation.release();
    }

    pub(super) async fn send_modify_order(&self, prepared: PreparedModifyOrder) {
        let PreparedModifyOrder {
            command_id,
            client_order_id,
            strategy_id,
            instrument_id,
            venue_order_id,
            tx_info,
            nonce,
            api_key_index,
            tx_hash,
            own_delay_ms,
            mut send_reservation,
            mut rollback_guard,
        } = prepared;
        let connection_epoch = send_reservation.connection_epoch;

        send_reservation.wait_for_turn().await;
        await_tx_quota(&self.tx_rate_limiter).await;

        let submitted_at = self.clock.get_time_ns();
        let now_ms = submitted_at.as_millis() as i64;

        let mut pending = PendingSendTx {
            batch_id: None,
            connection_epoch,
            kind: PendingSendTxKind::Modify {
                command_id,
                strategy_id,
                instrument_id,
                client_order_id,
                venue_order_id,
            },
            submitted_at,
            expected_delay_ms: 0,
            nonce,
            nonce_hold_until: Some(send_reservation.expired_at),
            nonce_allocation_id: send_reservation.allocation.id,
            api_key_index,
            tx_hash,
        };

        pending.expected_delay_ms = self.dispatch.enqueue_pending_sendtx_with_delay(
            self.credential.account_index(),
            pending.clone(),
            now_ms,
            own_delay_ms,
        );
        rollback_guard.disarm();
        spawn_order_probe(&pending, self.probe_context(), false);

        if let Err(e) = self
            .ws_client
            .send_tx_on_connection(
                LighterTxType::ModifyOrder as u8,
                tx_info,
                Some(&pending.tx_hash),
                connection_epoch,
            )
            .await
        {
            let failure = classify_lighter_ws_command_failure("modify_order", &e);
            let reason = command_failure_reason(&failure);

            if matches!(&failure, CommandFailure::Ambiguous(_)) {
                log::warn!(
                    target: LOG_TARGET, "Lighter modify_order dispatch outcome unknown for {client_order_id}: {reason}; \
                     retaining pending state for venue reconciliation; diagnostic={e:?}",
                );
            } else {
                log::warn!(target: LOG_TARGET, "{reason} for {client_order_id}; diagnostic={e:?}");
                self.dispatch
                    .remove_pending_sendtx_by_hash(connection_epoch, &pending.tx_hash);
                rollback_tx_dispatch(
                    &self.dispatch,
                    &self.credential,
                    send_reservation.allocation,
                );
                reject_modify_order(
                    &self.dispatch,
                    &self.emitter,
                    &pending,
                    &failure,
                    self.clock.get_time_ns(),
                    false,
                );
            }
        }

        send_reservation.release();
    }

    fn sign_modify_order(
        &self,
        plan: &ModifyOrderPlan,
        reserved: ReservedTxContext,
        signer: TxSigner<'_>,
    ) -> anyhow::Result<PreparedModifyOrder> {
        let ReservedTxContext {
            context,
            send_reservation,
        } = reserved;

        let captured_nonce = context.nonce;
        let captured_api_key_index = context.api_key_index;

        let rollback_guard = TxDispatchGuard::new(
            self.dispatch.clone(),
            &self.credential,
            Some(send_reservation.allocation),
        );

        bind_modify_target(&self.dispatch, plan)?;

        if let Some(requested) = plan.order_version
            && let Some(venue_order_id) = plan.venue_order_id
            && let Some(identity) = self.dispatch.order_identity(&plan.client_order_id)
        {
            anyhow::ensure!(
                identity
                    .venue_order_id()
                    .is_none_or(|bound| bound == venue_order_id),
                "Lighter modify does not match the known order"
            );

            if let Some(current) = identity.order_version(venue_order_id) {
                anyhow::ensure!(
                    requested > current,
                    "Lighter order_version {requested} must exceed the observed version {current}"
                );
            }
        }

        let tx = ModifyOrderTxInfo {
            context,
            market_index: plan.market_index,
            index: plan.venue_index,
            base_amount: plan.base_amount,
            price: plan.price,
            trigger_price: plan.trigger_price,
            attributes: L2TxAttributes {
                order_version: plan.order_version,
                ..integrator_attributes(self.integrator_account_index)
            },
        };

        let signed = signer.sign(&tx, self.chain_id)?;

        let tx_info_str = TxInfoJson::modify_order(&tx, &signed)?;
        let tx_info = serde_json::value::RawValue::from_string(tx_info_str)
            .context("failed to wrap signed Lighter modify tx_info JSON")?;

        self.dispatch.set_pending_modify_nonce(
            &plan.client_order_id,
            plan.command_id,
            send_reservation.connection_epoch,
            captured_nonce,
        );
        let rollback_guard =
            rollback_guard.with_modify_command(plan.client_order_id, plan.command_id);

        Ok(PreparedModifyOrder {
            command_id: plan.command_id,
            client_order_id: plan.client_order_id,
            strategy_id: plan.strategy_id,
            instrument_id: plan.instrument_id,
            venue_order_id: plan.venue_order_id,
            tx_info,
            nonce: captured_nonce,
            api_key_index: captured_api_key_index,
            tx_hash: signed.tx_hash_hex(),
            own_delay_ms: plan.own_delay_ms,
            send_reservation,
            rollback_guard,
        })
    }

    pub(super) fn sign_cancel_order(
        &self,
        plan: &CancelOrderPlan,
    ) -> anyhow::Result<PreparedCancelOrder> {
        let signer = self.credential.tx_signer()?;
        let ReservedTxContext {
            context,
            send_reservation,
        } = self.build_tx_context()?;

        let nonce = context.nonce;
        let api_key_index = context.api_key_index;

        let mut rollback_guard = TxDispatchGuard::new(
            self.dispatch.clone(),
            &self.credential,
            Some(send_reservation.allocation),
        );

        let tx = CancelOrderTxInfo {
            context,
            market_index: plan.market_index,
            index: plan.venue_index,
            skip_nonce: 0,
        };

        let signed = signer.sign(&tx, self.chain_id)?;

        let tx_info =
            serde_json::value::RawValue::from_string(TxInfoJson::cancel_order(&tx, &signed)?)
                .context("failed to wrap signed Lighter cancel tx_info JSON")?;

        rollback_guard.disarm();

        Ok(PreparedCancelOrder {
            command_id: plan.command_id,
            client_order_id: plan.client_order_id,
            strategy_id: plan.strategy_id,
            instrument_id: plan.instrument_id,
            venue_order_id: plan.venue_order_id,
            tx_info,
            nonce,
            api_key_index,
            tx_hash: signed.tx_hash_hex(),
            send_reservation,
        })
    }

    pub(super) async fn send_cancel_order(
        &self,
        mut prepared: PreparedCancelOrder,
        emit_cancel_rejected: bool,
    ) {
        let connection_epoch = prepared.send_reservation.connection_epoch;
        prepared.send_reservation.wait_for_turn().await;
        await_tx_quota(&self.tx_rate_limiter).await;
        self.enqueue_cancel_order(&prepared, emit_cancel_rejected);
        let result = self
            .ws_client
            .send_tx_on_connection(
                LighterTxType::CancelOrder as u8,
                prepared.tx_info.clone(),
                Some(&prepared.tx_hash),
                connection_epoch,
            )
            .await;

        match result {
            Ok(()) => {
                if let Some(command_id) = prepared.command_id {
                    self.dispatch.promote_pending_cancel(
                        &prepared.client_order_id,
                        command_id,
                        connection_epoch,
                        prepared.nonce,
                        emit_cancel_rejected,
                    );
                }
            }
            Err(e) => self.handle_cancel_send_failure(&prepared, &e, emit_cancel_rejected),
        }

        prepared.send_reservation.release();
    }

    async fn send_batch(&self, mut batch: Vec<PreparedBatchTx>) {
        let mut batch_ids = Vec::new();
        let mut max_batch_delay_ms = 0_u64;

        while !batch.is_empty() {
            // Other commands can allocate nonces concurrently. Only consecutive
            // nonces from one connection can share a venue batch.
            let count = batch
                .windows(2)
                .position(|pair| {
                    pair[1].pending.nonce != pair[0].pending.nonce + 1
                        || pair[1].send_reservation.connection_epoch
                            != pair[0].send_reservation.connection_epoch
                })
                .map_or(batch.len(), |index| index + 1);

            let group: Vec<_> = batch.drain(..count).collect();
            let (id, group_delay_ms) = self.send_batch_group(group).await;
            max_batch_delay_ms = max_batch_delay_ms.max(group_delay_ms);
            batch_ids.push(id);
        }

        if !self.await_batch_acks(&batch_ids, max_batch_delay_ms).await {
            log::warn!(target: LOG_TARGET, "Lighter batch acknowledgement timed out: ids={batch_ids:?}");
        }
    }

    async fn await_batch_acks(&self, batch_ids: &[String], initial_max_delay_ms: u64) -> bool {
        // Release every signed reservation before waiting so nonce refresh can proceed.
        // Re-read pending delays on each poll so predecessor ACK extensions widen the wait.
        let mut max_batch_delay_ms = initial_max_delay_ms.min(MAX_TAKER_DELAY_MS);
        let started_at = time::Instant::now();

        loop {
            let live_max_delay_ms = {
                let pending = self.dispatch.pending_sendtx.lock();
                let mut any_pending = false;
                let mut max_delay = 0_u64;

                for entry in pending.iter() {
                    if entry
                        .batch_id
                        .as_ref()
                        .is_some_and(|id| batch_ids.contains(id))
                    {
                        any_pending = true;
                        max_delay = max_delay.max(entry.expected_delay_ms);
                    }
                }

                any_pending.then_some(max_delay)
            };

            let Some(live_delay_ms) = live_max_delay_ms else {
                return true;
            };

            max_batch_delay_ms = max_batch_delay_ms.max(live_delay_ms.min(MAX_TAKER_DELAY_MS));
            let ack_timeout = BATCH_ACK_TIMEOUT + Duration::from_millis(max_batch_delay_ms);
            let elapsed = started_at.elapsed();
            if elapsed >= ack_timeout {
                return false;
            }

            let remaining = ack_timeout.saturating_sub(elapsed);
            time::sleep(remaining.min(Duration::from_millis(10))).await;
        }
    }

    async fn send_batch_group(&self, mut group: Vec<PreparedBatchTx>) -> (String, u64) {
        let connection_epoch = group[0].send_reservation.connection_epoch;
        let id = format!("{TX_BATCH_ID_PREFIX}{}", group[0].pending.tx_hash);
        group[0].send_reservation.wait_for_turn().await;
        await_tx_quota(&self.tx_rate_limiter).await;

        let data = crate::websocket::messages::LighterWsSendTxBatch {
            id: id.clone(),
            tx_types: serde_json::to_string(
                &group
                    .iter()
                    .map(|prepared| prepared.tx_type)
                    .collect::<Vec<_>>(),
            )
            .expect("transaction types serialize"),
            tx_infos: serde_json::to_string(
                &group
                    .iter()
                    .map(|prepared| prepared.tx_info.get())
                    .collect::<Vec<_>>(),
            )
            .expect("transaction strings serialize"),
        };

        let mut max_delay_ms = 0_u64;

        for prepared in &mut group {
            let submitted_at = self.clock.get_time_ns();
            let now_ms = (submitted_at.as_u64() / 1_000_000) as i64;
            prepared.pending.batch_id = Some(id.clone());
            prepared.pending.submitted_at = submitted_at;
            let expected_delay_ms = self.enqueue_pending_batch_tx(&mut prepared.pending, now_ms);

            if let Some(guard) = prepared.rollback_guard.as_mut() {
                guard.disarm();
            }

            max_delay_ms = max_delay_ms.max(expected_delay_ms);
        }

        let result = self
            .ws_client
            .send_tx_batch_on_connection(data, connection_epoch)
            .await;

        match result {
            Ok(()) => {
                for prepared in &group {
                    promote_cancel_submission(&self.dispatch, &prepared.pending);
                }
            }
            Err(e) => {
                for prepared in group.iter().rev() {
                    self.handle_batch_send_failure(prepared, &e);
                }
            }
        }

        for prepared in &mut group {
            prepared.send_reservation.release();
        }

        (id, max_delay_ms)
    }

    pub(super) fn enqueue_pending_batch_tx(&self, pending: &mut PendingSendTx, now_ms: i64) -> u64 {
        let command_id = pending.kind.create_command_id();
        for (order, _) in pending.kind.creates() {
            self.emitter.emit_order_submitted(order, command_id);
        }

        let own_delay_ms = pending.expected_delay_ms;
        let expected_delay_ms = self.dispatch.enqueue_pending_sendtx_with_delay(
            self.credential.account_index(),
            pending.clone(),
            now_ms,
            own_delay_ms,
        );
        pending.expected_delay_ms = expected_delay_ms;
        if matches!(pending.kind, PendingSendTxKind::Modify { .. }) {
            spawn_order_probe(pending, self.probe_context(), false);
        }

        expected_delay_ms
    }

    fn handle_batch_send_failure(&self, prepared: &PreparedBatchTx, error: &LighterWsError) {
        let action = match prepared.pending.kind {
            PendingSendTxKind::Create { .. } | PendingSendTxKind::CreateGroup { .. } => {
                "submit_order"
            }
            PendingSendTxKind::Modify { .. } => "modify_order",
            PendingSendTxKind::Cancel { .. } => "cancel_order",
            PendingSendTxKind::Other => {
                unreachable!("order batches contain only order transactions")
            }
        };

        let failure = classify_lighter_ws_command_failure(action, error);
        let reason = command_failure_reason(&failure);

        if !matches!(failure, CommandFailure::NotSent(_)) {
            promote_cancel_submission(&self.dispatch, &prepared.pending);
        }

        if matches!(failure, CommandFailure::Ambiguous(_)) {
            log::warn!(target: LOG_TARGET, "{reason}; retaining batch transaction for reconciliation");
            return;
        }

        if let Some(pending) = self.dispatch.remove_pending_sendtx_by_hash(
            prepared.pending.connection_epoch,
            &prepared.pending.tx_hash,
        ) {
            reject_pending_sendtx(
                &self.dispatch,
                &self.emitter,
                Some(self.credential.account_index()),
                &pending,
                &failure,
                self.clock.get_time_ns(),
                false,
            );
        }
    }

    fn enqueue_cancel_order(&self, prepared: &PreparedCancelOrder, emit_cancel_rejected: bool) {
        let submitted_at = self.clock.get_time_ns();
        let now_ms = (submitted_at.as_u64() / 1_000_000) as i64;
        self.dispatch.enqueue_pending_sendtx_with_delay(
            self.credential.account_index(),
            PendingSendTx {
                batch_id: None,
                connection_epoch: prepared.send_reservation.connection_epoch,
                kind: PendingSendTxKind::Cancel {
                    command_id: prepared.command_id,
                    emit_cancel_rejected,
                    strategy_id: prepared.strategy_id,
                    instrument_id: prepared.instrument_id,
                    client_order_id: prepared.client_order_id,
                    venue_order_id: prepared.venue_order_id,
                },
                submitted_at,
                expected_delay_ms: 0,
                nonce: prepared.nonce,
                nonce_hold_until: Some(prepared.send_reservation.expired_at),
                nonce_allocation_id: prepared.send_reservation.allocation.id,
                api_key_index: prepared.api_key_index,
                tx_hash: prepared.tx_hash.clone(),
            },
            now_ms,
            0,
        );
    }

    fn handle_cancel_send_failure(
        &self,
        prepared: &PreparedCancelOrder,
        error: &LighterWsError,
        emit_cancel_rejected: bool,
    ) {
        let failure = classify_lighter_ws_command_failure("cancel_order", error);
        let reason = command_failure_reason(&failure);

        if !matches!(failure, CommandFailure::NotSent(_))
            && let Some(command_id) = prepared.command_id
        {
            self.dispatch.promote_pending_cancel(
                &prepared.client_order_id,
                command_id,
                prepared.send_reservation.connection_epoch,
                prepared.nonce,
                emit_cancel_rejected,
            );
        }

        if matches!(failure, CommandFailure::Ambiguous(_)) {
            log::warn!(
                target: LOG_TARGET, "Lighter cancel_order outcome unknown for {}: {reason}; retaining pending state for venue reconciliation",
                prepared.client_order_id
            );
            return;
        }

        log::warn!(
            target: LOG_TARGET, "{reason} for {}; diagnostic={error:?}",
            prepared.client_order_id
        );

        self.dispatch.remove_pending_sendtx_by_hash(
            prepared.send_reservation.connection_epoch,
            &prepared.tx_hash,
        );
        rollback_tx_dispatch(
            &self.dispatch,
            &self.credential,
            prepared.send_reservation.allocation,
        );

        let Some(command_id) = prepared.command_id else {
            return;
        };

        self.dispatch
            .clear_pending_cancel_if_command(&prepared.client_order_id, command_id);

        match &failure {
            CommandFailure::NotSent(reason) => self.emitter.emit_order_cancel_denied_event(
                prepared.strategy_id,
                prepared.instrument_id,
                prepared.client_order_id,
                prepared.venue_order_id,
                reason,
                self.clock.get_time_ns(),
                Some(command_id),
            ),
            CommandFailure::VenueRejected(reason) => self.emitter.emit_order_cancel_rejected_event(
                prepared.strategy_id,
                prepared.instrument_id,
                prepared.client_order_id,
                prepared.venue_order_id,
                reason,
                self.clock.get_time_ns(),
                Some(command_id),
            ),
            _ => {}
        }
    }
}

pub(super) async fn refresh_nonce_baseline(
    dispatch: &WsDispatchState,
    http_client: &LighterHttpClient,
    credential: &Credential,
    connection_epoch: u64,
    now: UnixNanos,
) -> anyhow::Result<i64> {
    let account_index = credential.account_index();
    let api_key_index = credential.api_key_index();
    let now_ms = (now.as_u64() / 1_000_000) as i64;
    let expiry_cutoff = now_ms.saturating_sub(TX_EXPIRY_CLOCK_MARGIN_MS);

    // Snapshot the highest locally held nonce before querying REST so a delayed transaction that
    // resolves while `get_next_nonce` is in flight cannot let a stale response reset the baseline.
    let pre_fetch_max_held_nonce = {
        let pending = dispatch.pending_sendtx.lock();

        let pending_max = pending
            .iter()
            .filter(|entry| {
                entry.api_key_index == api_key_index
                    && entry
                        .nonce_hold_until
                        .is_some_and(|expiry| expiry >= expiry_cutoff)
            })
            .map(|entry| entry.nonce)
            .max();

        let delayed_max = dispatch.max_active_delayed_nonce_hold(api_key_index, expiry_cutoff);
        pending_max.max(delayed_max)
    };

    let next_nonce = http_client
        .get_next_nonce(account_index, api_key_index)
        .await?
        .nonce;

    // Hold `pending_sendtx` across both checks in the same lock order as ACK transfer so a
    // concurrent `SendTxAck` cannot slip an unresolved delayed nonce between the two tables
    let mut pending = dispatch.pending_sendtx.lock();
    anyhow::ensure!(
        pre_fetch_max_held_nonce.is_none_or(|held| held < next_nonce)
            && !pending.iter().any(|pending| {
                pending.api_key_index == api_key_index
                    && pending.nonce >= next_nonce
                    && pending
                        .nonce_hold_until
                        .is_some_and(|expiry| expiry >= expiry_cutoff)
            })
            && !dispatch.has_active_delayed_nonce_hold(api_key_index, next_nonce, expiry_cutoff),
        "Lighter nonce recovery is waiting for unresolved transactions at or above {next_nonce}",
    );
    pending.retain(|pending| pending.connection_epoch >= connection_epoch);

    // Keep current-connection entries for late replies and order receipt lookup
    for entry in &mut *pending {
        if entry
            .nonce_hold_until
            .is_some_and(|expiry| expiry < expiry_cutoff)
        {
            dispatch.release_nonce_hold(entry);
        }
    }

    dispatch
        .nonce_manager
        .refresh(account_index, api_key_index, next_nonce);
    Ok(next_nonce)
}

async fn recover_nonce_window(
    http_client: LighterHttpClient,
    nonce_manager: Arc<NonceManager>,
    submission_gate: Arc<tokio::sync::RwLock<()>>,
    inflight: Arc<AtomicBool>,
    account_index: i64,
    api_key_index: u8,
) {
    let _refresh_guard = submission_gate.write().await;
    let result = http_client
        .get_next_nonce(account_index, api_key_index)
        .await;
    inflight.store(false, Ordering::Release);

    match result {
        Ok(response) => {
            // Monotonic sync, not `refresh`: a hard reset could
            // reissue nonces already signed into in-flight txs.
            let _ = nonce_manager.sync_from_venue(account_index, api_key_index, response.nonce);
            log::debug!(
                target: LOG_TARGET, "Resynced Lighter nonce baseline after skip-window exhaustion: \
                 account_index={account_index}, api_key_index={api_key_index}, next_nonce={}",
                response.nonce,
            );
        }
        Err(e) => {
            log::error!(target: LOG_TARGET, "Failed to resync Lighter nonce after skip-window exhaustion: {e}");
        }
    }
}

fn should_retry_batch_signing(error: &anyhow::Error) -> bool {
    error.is::<TxPreparationError>()
        || error.is::<tokio::sync::TryLockError>()
        || matches!(
            error.downcast_ref::<NonceError>(),
            Some(NonceError::SkipWindowExhausted { .. })
        )
}

#[derive(Debug, thiserror::Error)]
enum TxPreparationError {
    #[error("Lighter nonce refresh is pending for connection epoch {0}")]
    NonceRefreshPending(u64),
    #[error("Lighter connection or nonce state changed during transaction preparation")]
    StateChanged,
}

pub(super) struct PreparedModifyOrder {
    pub(super) command_id: UUID4,
    pub(super) client_order_id: ClientOrderId,
    pub(super) strategy_id: StrategyId,
    pub(super) instrument_id: InstrumentId,
    pub(super) venue_order_id: Option<VenueOrderId>,
    pub(super) tx_info: Box<serde_json::value::RawValue>,
    pub(super) nonce: i64,
    pub(super) api_key_index: u8,
    pub(super) tx_hash: String,
    pub(super) own_delay_ms: u64,
    pub(super) send_reservation: TxSendReservation,
    pub(super) rollback_guard: TxDispatchGuard,
}

#[derive(Clone)]
pub(super) struct ModifyOrderPlan {
    pub(super) command_id: UUID4,
    pub(super) client_order_id: ClientOrderId,
    pub(super) strategy_id: StrategyId,
    pub(super) instrument_id: InstrumentId,
    pub(super) venue_order_id: Option<VenueOrderId>,
    pub(super) order_side: OrderSide,
    pub(super) reduce_only: bool,
    pub(super) market_index: i64,
    pub(super) venue_index: i64,
    pub(super) base_amount: i64,
    pub(super) reduced_amount: i64,
    pub(super) current_leaves_qty: Decimal,
    pub(super) current_price: Option<Decimal>,
    pub(super) new_qty: Quantity,
    pub(super) new_leaves_qty: Decimal,
    pub(super) new_limit_price: Option<Price>,
    pub(super) price: u32,
    pub(super) price_precision: u8,
    pub(super) size_precision: u8,
    pub(super) trigger_price: u32,
    pub(super) order_version: Option<u64>,
    pub(super) is_binary_option: bool,
    pub(super) own_delay_ms: u64,
}

pub(super) enum BatchOrderPlan {
    Create(Box<CreateOrderPlan>),
    CreateGroup(CreateGroupPlan),
    Modify(ModifyOrderPlan),
    Cancel(CancelOrderPlan, bool),
}

pub(super) struct PreparedBatchTx {
    pub(super) tx_type: u8,
    pub(super) tx_info: Box<serde_json::value::RawValue>,
    pub(super) pending: PendingSendTx,
    pub(super) send_reservation: TxSendReservation,
    rollback_guard: Option<TxDispatchGuard>,
}

impl From<PreparedCreateOrder> for PreparedBatchTx {
    fn from(prepared: PreparedCreateOrder) -> Self {
        Self {
            tx_type: LighterTxType::CreateOrder as u8,
            tx_info: prepared.tx_info,
            pending: PendingSendTx {
                batch_id: None,
                connection_epoch: prepared.send_reservation.connection_epoch,
                kind: PendingSendTxKind::Create {
                    command_id: prepared.command_id,
                    order: Box::new(prepared.order),
                    client_order_index: prepared.client_order_index,
                },
                submitted_at: UnixNanos::default(),
                expected_delay_ms: prepared.own_delay_ms,
                nonce: prepared.nonce,
                nonce_hold_until: Some(prepared.send_reservation.expired_at),
                nonce_allocation_id: prepared.send_reservation.allocation.id,
                api_key_index: prepared.api_key_index,
                tx_hash: prepared.tx_hash,
            },
            send_reservation: prepared.send_reservation,
            rollback_guard: Some(prepared.rollback_guard),
        }
    }
}

impl From<PreparedModifyOrder> for PreparedBatchTx {
    fn from(prepared: PreparedModifyOrder) -> Self {
        Self {
            tx_type: LighterTxType::ModifyOrder as u8,
            tx_info: prepared.tx_info,
            pending: PendingSendTx {
                batch_id: None,
                connection_epoch: prepared.send_reservation.connection_epoch,
                kind: PendingSendTxKind::Modify {
                    command_id: prepared.command_id,
                    client_order_id: prepared.client_order_id,
                    strategy_id: prepared.strategy_id,
                    instrument_id: prepared.instrument_id,
                    venue_order_id: prepared.venue_order_id,
                },
                submitted_at: UnixNanos::default(),
                expected_delay_ms: prepared.own_delay_ms,
                nonce: prepared.nonce,
                nonce_hold_until: Some(prepared.send_reservation.expired_at),
                nonce_allocation_id: prepared.send_reservation.allocation.id,
                api_key_index: prepared.api_key_index,
                tx_hash: prepared.tx_hash,
            },
            send_reservation: prepared.send_reservation,
            rollback_guard: Some(prepared.rollback_guard),
        }
    }
}

impl From<(PreparedCancelOrder, bool)> for PreparedBatchTx {
    fn from((prepared, emit_cancel_rejected): (PreparedCancelOrder, bool)) -> Self {
        Self {
            tx_type: LighterTxType::CancelOrder as u8,
            tx_info: prepared.tx_info,
            pending: PendingSendTx {
                batch_id: None,
                connection_epoch: prepared.send_reservation.connection_epoch,
                kind: PendingSendTxKind::Cancel {
                    command_id: prepared.command_id,
                    emit_cancel_rejected,
                    client_order_id: prepared.client_order_id,
                    strategy_id: prepared.strategy_id,
                    instrument_id: prepared.instrument_id,
                    venue_order_id: prepared.venue_order_id,
                },
                submitted_at: UnixNanos::default(),
                expected_delay_ms: 0,
                nonce: prepared.nonce,
                nonce_hold_until: Some(prepared.send_reservation.expired_at),
                nonce_allocation_id: prepared.send_reservation.allocation.id,
                api_key_index: prepared.api_key_index,
                tx_hash: prepared.tx_hash,
            },
            send_reservation: prepared.send_reservation,
            rollback_guard: None,
        }
    }
}

pub(super) struct TxDispatchGuard {
    dispatch: WsDispatchState,
    account_index: i64,
    api_key_index: u8,
    allocation: Option<NonceAllocation>,
    order_identity: Option<(ClientOrderId, i64)>,
    modify_command: Option<(ClientOrderId, UUID4)>,
}

impl TxDispatchGuard {
    pub(super) fn new(
        dispatch: WsDispatchState,
        credential: &Credential,
        allocation: Option<NonceAllocation>,
    ) -> Self {
        Self {
            dispatch,
            account_index: credential.account_index(),
            api_key_index: credential.api_key_index(),
            allocation,
            order_identity: None,
            modify_command: None,
        }
    }

    fn with_order_identity(
        mut self,
        client_order_id: ClientOrderId,
        client_order_index: i64,
    ) -> Self {
        self.order_identity = Some((client_order_id, client_order_index));
        self
    }

    fn with_modify_command(mut self, client_order_id: ClientOrderId, command_id: UUID4) -> Self {
        self.modify_command = Some((client_order_id, command_id));
        self
    }

    pub(super) fn disarm(&mut self) {
        self.allocation = None;
        self.order_identity = None;
        self.modify_command = None;
    }
}

impl Drop for TxDispatchGuard {
    fn drop(&mut self) {
        if let Some((client_order_id, client_order_index)) = self.order_identity {
            self.dispatch.forget_cloid(client_order_index);
            self.dispatch.forget_order_identity(&client_order_id);
        }

        if let Some((client_order_id, command_id)) = self.modify_command {
            let _ = self
                .dispatch
                .clear_pending_modify_if_command(&client_order_id, command_id);
        }

        if let Some(allocation) = self.allocation {
            let _ = self.dispatch.nonce_manager.ack_failure_if_owned(
                self.account_index,
                self.api_key_index,
                allocation.nonce,
                allocation.id,
            );
        }
    }
}

pub(super) fn lighter_http_error_is_definite_api_rejection(error: &LighterHttpError) -> bool {
    match error {
        LighterHttpError::RateLimit { .. } | LighterHttpError::Venue { .. } => true,
        LighterHttpError::Http { status, .. } => *status < 500,
        LighterHttpError::Network(_)
        | LighterHttpError::HistoryIncomplete { .. }
        | LighterHttpError::Parse(_) => false,
    }
}

pub(super) fn rollback_tx_dispatch(
    dispatch: &WsDispatchState,
    credential: &Credential,
    allocation: NonceAllocation,
) {
    let _ = dispatch.nonce_manager.ack_failure_if_owned(
        credential.account_index(),
        credential.api_key_index(),
        allocation.nonce,
        allocation.id,
    );
}

fn rollback_tx_dispatch_create(
    dispatch: &WsDispatchState,
    credential: &Credential,
    client_order_index: i64,
    client_order_id: &ClientOrderId,
    allocation: NonceAllocation,
) {
    dispatch.forget_cloid(client_order_index);
    dispatch.forget_order_identity(client_order_id);
    rollback_tx_dispatch(dispatch, credential, allocation);
}

pub(super) fn command_failure_reason(failure: &CommandFailure) -> &str {
    match failure {
        CommandFailure::NotSent(reason)
        | CommandFailure::Ambiguous(reason)
        | CommandFailure::VenueRejected(reason) => reason,
    }
}

pub(super) fn warn_pending_sendtx_unknown(pending_sendtx: &[PendingSendTx], context: &str) {
    if pending_sendtx.is_empty() {
        return;
    }

    log::warn!(
        target: LOG_TARGET, "Discarded {} pending sendTx entries during {context}; order state recovers via \
         reconciliation",
        pending_sendtx.len(),
    );

    for pending in pending_sendtx {
        for (order, _) in pending.kind.creates() {
            log::warn!(
                target: LOG_TARGET, "Lighter sendTx outcome unknown during {context} for {}",
                order.client_order_id(),
            );
        }
    }
}

pub(super) fn classify_lighter_ws_command_failure(
    action: &str,
    error: &LighterWsError,
) -> CommandFailure {
    let fallback = format!("Lighter {action} dispatch failed");
    let reason = sanitize_strategy_reason(&format!("{fallback}: {error}"))
        .unwrap_or_else(|| fallback.clone());

    match error {
        LighterWsError::SendTxOutcomeUnknown(_)
        | LighterWsError::Network(_)
        | LighterWsError::Parse(_)
        | LighterWsError::Transport(SendError::WriteTimeout | SendError::BrokenPipe(_)) => {
            CommandFailure::ambiguous(reason)
        }
        LighterWsError::Transport(
            SendError::InvalidInput(_)
            | SendError::BufferFull
            | SendError::Closed
            | SendError::Timeout
            | SendError::ConnectionChanged,
        )
        | LighterWsError::Authentication(_)
        | LighterWsError::Client(_) => CommandFailure::not_sent(reason),
    }
}

pub(super) fn venue_rejection_failure(code: Option<i64>, message: &str) -> CommandFailure {
    let clean_message = sanitize_strategy_reason(message);
    let reason = match (code, clean_message) {
        (Some(code), Some(message)) => format!("LIGHTER_{code}: {message}"),
        (Some(code), None) => format!("LIGHTER_{code}"),
        (None, Some(message)) => message,
        (None, None) => "Lighter venue rejected sendTx".to_string(),
    };

    let reason = sanitize_strategy_reason(&reason)
        .unwrap_or_else(|| "Lighter venue rejected sendTx".to_string());
    CommandFailure::venue_rejected(reason)
}

#[expect(
    clippy::too_many_arguments,
    reason = "shared nonce reservation coordinates ws epoch, gate, sequencer, manager, clock, and recovery callback"
)]
fn reserve_tx_context(
    ws_client: &LighterWebSocketClient,
    nonce_ready_connection_epoch: &AtomicU64,
    nonce_submission_gate: &Arc<tokio::sync::RwLock<()>>,
    tx_send_sequencer: &TxSendSequencer,
    nonce_manager: &NonceManager,
    clock: &'static AtomicTime,
    credential: &Credential,
    on_skip_window_exhausted: impl FnOnce(),
) -> anyhow::Result<ReservedTxContext> {
    let connection_epoch = ws_client.connection_epoch();
    anyhow::ensure!(
        nonce_ready_connection_epoch.load(Ordering::Acquire) == connection_epoch,
        TxPreparationError::NonceRefreshPending(connection_epoch),
    );
    let nonce_guard = Arc::clone(nonce_submission_gate)
        .try_read_owned()
        .context("Lighter nonce refresh is in progress")?;
    anyhow::ensure!(
        ws_client.connection_epoch() == connection_epoch
            && nonce_ready_connection_epoch.load(Ordering::Acquire) == connection_epoch,
        TxPreparationError::StateChanged,
    );

    let send_reservation = match tx_send_sequencer.reserve(
        credential.account_index(),
        credential.api_key_index(),
        || nonce_manager.allocate(credential.account_index(), credential.api_key_index()),
    ) {
        Ok(reservation) => reservation,
        Err(e @ NonceError::SkipWindowExhausted { .. }) => {
            on_skip_window_exhausted();
            let reason = format!("failed to allocate Lighter nonce: {e}");
            return Err(anyhow::Error::new(e).context(reason));
        }
        Err(e) => anyhow::bail!("failed to allocate Lighter nonce: {e}"),
    };

    let nonce = send_reservation.allocation.nonce;
    let expired_at = (clock.get_time_ns().as_millis() as i64).saturating_add(DEFAULT_TX_EXPIRY_MS);
    let send_reservation =
        send_reservation.with_nonce_ownership(nonce_guard, connection_epoch, expired_at);

    Ok(ReservedTxContext {
        context: TxContext {
            account_index: credential.account_index(),
            api_key_index: credential.api_key_index(),
            nonce,
            expired_at,
        },
        send_reservation,
    })
}

fn spawn_nonce_window_recovery_on_spawner(
    nonce_recovery_inflight: &Arc<AtomicBool>,
    http_client: &LighterHttpClient,
    nonce_manager: &Arc<NonceManager>,
    nonce_submission_gate: &Arc<tokio::sync::RwLock<()>>,
    spawner: &TaskSpawner,
    credential: &Credential,
) {
    if nonce_recovery_inflight.swap(true, Ordering::AcqRel) {
        return;
    }

    let recovery = recover_nonce_window(
        http_client.clone(),
        Arc::clone(nonce_manager),
        Arc::clone(nonce_submission_gate),
        Arc::clone(nonce_recovery_inflight),
        credential.account_index(),
        credential.api_key_index(),
    );

    if let Err(e) = spawner.spawn(recovery) {
        nonce_recovery_inflight.store(false, Ordering::Release);
        log::warn!(target: LOG_TARGET, "Skipping Lighter nonce recovery after shutdown began: {e}");
    }
}

fn sanitize_strategy_reason(input: &str) -> Option<String> {
    let mut output = String::new();
    let mut pending_space = false;
    let mut char_count = 0;
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '<' && chars.peek().is_some_and(|&next| is_markup_tag_start(next)) {
            pending_space = !output.is_empty();
            chars.by_ref().find(|&c| c == '>');
            continue;
        }

        if is_reason_separator(ch) {
            pending_space = !output.is_empty();
            continue;
        }

        if pending_space && char_count < STRATEGY_REASON_MAX_CHARS {
            output.push(' ');
            char_count += 1;
        }

        pending_space = false;

        if char_count == STRATEGY_REASON_MAX_CHARS {
            break;
        }

        output.push(ch);
        char_count += 1;
    }

    let output = output.trim().to_string();
    (!output.is_empty()).then_some(output)
}

fn is_markup_tag_start(ch: char) -> bool {
    ch.is_ascii_alphabetic() || matches!(ch, '/' | '!' | '?')
}

fn is_reason_separator(ch: char) -> bool {
    ch.is_control() || is_unicode_format_control(ch) || ch.is_whitespace()
}

fn is_unicode_format_control(ch: char) -> bool {
    matches!(
        ch,
        '\u{00ad}'
            | '\u{061c}'
            | '\u{06dd}'
            | '\u{070f}'
            | '\u{08e2}'
            | '\u{180e}'
            | '\u{feff}'
            | '\u{fff9}'..='\u{fffb}'
            | '\u{0600}'..='\u{0605}'
            | '\u{0890}'..='\u{0891}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{110bd}'
            | '\u{110cd}'
            | '\u{13430}'..='\u{1343f}'
            | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0001}'
            | '\u{e0020}'..='\u{e007f}'
    )
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use axum::{
        Router,
        routing::{get, post},
    };
    use nautilus_common::{
        clients::ExecutionClient,
        messages::execution::{CancelOrder, ModifyOrder, QueryOrder, SubmitOrder},
        testing::wait_until_async,
    };
    use nautilus_core::{DurationNanos, UUID4, UnixNanos, time::AtomicTime};
    use nautilus_live::execution::failure::CommandFailure;
    use nautilus_model::{
        enums::{OrderSide, OrderStatus, OrderType, TimeInForce},
        events::{OrderEventAny, OrderSubmitted},
        identifiers::{ClientOrderId, VenueOrderId},
        instruments::Instrument,
        orders::{Order, OrderTestBuilder},
        types::{Price, Quantity},
    };
    use nautilus_network::{
        error::SendError,
        ratelimiter::{RateLimiter, quota::Quota},
    };
    use rstest::rstest;
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;
    use ustr::Ustr;

    use super::{
        super::{
            binary_options::MAX_TAKER_DELAY_MS,
            fixtures::{
                TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX, TEST_DAY_EXPIRY_MS,
                TEST_DAY_SUBMISSION_MS, TEST_MARKET_INDEX, TEST_NEXT_NONCE, TEST_SUBMISSION_NONCE,
                account_id, assert_nonce_reusable, binary_option_test_client, cache_accepted_order,
                cache_order, cache_pending_cancel_order, client_id, create_execution_client,
                create_execution_client_with_config, dispatcher_rig, dispatcher_test_order,
                enqueue_batch_tx, enqueue_create, enqueue_other, handle_send_tx_ack_for_connection,
                recv_order_event, register_test_instrument, spawn_counting_next_nonce_server,
                spawn_local_exec_mock_server, spawn_next_nonce_server, strategy_id, test_config,
                test_credential, test_limit_order, test_limit_order_with, test_order_factory,
                trader_id, wait_for_spawned_tasks,
            },
            probes::handle_send_tx_rejection_for_connection,
            recovery::bind_cached_child_order,
        },
        BatchOrderPlan, CancelOrderPlan, DEFAULT_TX_EXPIRY_MS, NONCE_CONNECTION_EPOCH_UNAVAILABLE,
        NonceRefreshRetry, PreparedBatchTx, STRATEGY_REASON_MAX_CHARS, TxDispatchGuard,
        TxPreparationError, TxSendSequencer, classify_lighter_ws_command_failure,
        command_failure_reason, refresh_nonce_baseline, rollback_tx_dispatch,
        should_retry_batch_signing, venue_rejection_failure,
    };
    use crate::{
        common::{
            consts::SCHEDULED_CANCEL_REQUEST_TIMEOUT,
            enums::{
                LighterEnvironment, LighterMarketStatus, LighterOrderStatus,
                LighterOrderTimeInForce, LighterTimeInForce, LighterTxStatus, LighterTxType,
            },
            rate_limit::build_tx_rate_limiter,
        },
        http::{
            client::{LighterHttpClient, LighterRawHttpClient},
            models::{LighterNextNonce, LighterOrders},
        },
        signing::nonce::NonceError,
        websocket::{
            LighterWsError,
            dispatch::{PendingSendTx, PendingSendTxKind, VenueOrderBinding, WsDispatchState},
            messages::SendTxRejectionSource,
        },
    };

    const TEST_DAY_CUTOFF_MS: u64 = 1_700_006_099_000;

    #[rstest]
    #[case::write_timeout(LighterWsError::Transport(SendError::WriteTimeout), "Ambiguous")]
    #[case::broken_pipe(
        LighterWsError::Transport(SendError::BrokenPipe("writer closed".to_string())),
        "Ambiguous",
    )]
    #[case::handler_result_lost(
        LighterWsError::SendTxOutcomeUnknown("result sender dropped".to_string()),
        "Ambiguous",
    )]
    #[case::network(LighterWsError::Network("disconnected".to_string()), "Ambiguous")]
    #[case::parse(LighterWsError::Parse("invalid ack".to_string()), "Ambiguous")]
    #[case::invalid_input(
        LighterWsError::Transport(SendError::InvalidInput("invalid payload".to_string())),
        "NotSent",
    )]
    #[case::buffer_full(LighterWsError::Transport(SendError::BufferFull), "NotSent")]
    #[case::closed(LighterWsError::Transport(SendError::Closed), "NotSent")]
    #[case::connection_changed(LighterWsError::Transport(SendError::ConnectionChanged), "NotSent")]
    #[case::wait_timeout(LighterWsError::Transport(SendError::Timeout), "NotSent")]
    #[case::authentication(
        LighterWsError::Authentication("invalid token".to_string()),
        "NotSent",
    )]
    #[case::client_unavailable(
        LighterWsError::Client("handler unavailable".to_string()),
        "NotSent",
    )]
    fn ws_command_failure_classifies_delivery_evidence(
        #[case] error: LighterWsError,
        #[case] expected: &str,
    ) {
        let failure = classify_lighter_ws_command_failure("submit_order", &error);
        let actual = match &failure {
            CommandFailure::NotSent(_) => "NotSent",
            CommandFailure::Ambiguous(_) => "Ambiguous",
            CommandFailure::VenueRejected(_) => "VenueRejected",
        };

        assert_eq!(actual, expected);
        assert!(command_failure_reason(&failure).contains("submit_order"));
    }

    #[rstest]
    fn venue_rejection_reason_is_clean_and_bounded() {
        let oversized = "x".repeat(STRATEGY_REASON_MAX_CHARS + 100);
        let message = format!("<html>\n rejected\0 because   {oversized}</html>");

        let failure = venue_rejection_failure(Some(20_001), &message);
        let reason = command_failure_reason(&failure);

        assert!(matches!(&failure, CommandFailure::VenueRejected(_)));
        assert!(!reason.contains('<'));
        assert!(!reason.contains('\0'));
        assert!(!reason.contains("  "));
        assert_eq!(reason.chars().count(), STRATEGY_REASON_MAX_CHARS);
        assert!(reason.starts_with("LIGHTER_20001: rejected because "));
    }

    #[rstest]
    #[case::empty_markup("<html></html>\n", "LIGHTER_20001")]
    #[case::comparison_and_controls(
        "price must be < 100\u{202e}\u{2066}\u{200b}<strong>now</strong>",
        "LIGHTER_20001: price must be < 100 now"
    )]
    fn venue_rejection_reason_sanitizes_markup_and_controls(
        #[case] raw: &str,
        #[case] expected: &str,
    ) {
        assert_eq!(
            venue_rejection_failure(Some(20_001), raw),
            CommandFailure::VenueRejected(expected.to_string()),
        );
    }

    #[tokio::test]
    async fn scheduled_cancel_timeout_preserves_non_tail_nonce() {
        let (mut client, _, _) = create_execution_client();
        client.tx_rate_limiter = build_tx_rate_limiter(Some(1));
        let key = ustr::Ustr::from(crate::common::rate_limit::LIGHTER_TX_BUCKET);
        assert!(client.tx_rate_limiter.check_key(&key).is_ok());
        let context = client
            .fanout_dispatch_context(client.credential.as_ref().unwrap())
            .unwrap();

        let later = {
            let renewal = context.refresh_scheduled_cancel(420);
            tokio::pin!(renewal);
            tokio::select! {
                result = &mut renewal => panic!("renewal must wait for quota: {result:?}"),
                () = tokio::time::sleep(Duration::from_millis(20)) => {},
            }
            let later = context.build_tx_context().unwrap();
            assert_eq!(later.context.nonce, TEST_NEXT_NONCE + 1);
            assert!(
                tokio::time::timeout(Duration::from_millis(50), &mut renewal)
                    .await
                    .is_err()
            );
            later
        };

        assert!(
            tokio::time::timeout(
                Duration::from_millis(150),
                later.send_reservation.wait_for_turn()
            )
            .await
            .is_err()
        );
        assert!(!client.pending_tasks.all_finished());
        assert_eq!(client.dispatch.pending_sendtx_len(), 0);
        assert_eq!(
            client
                .dispatch
                .nonce_manager
                .last_issued(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX),
            Some(TEST_NEXT_NONCE + 1)
        );
        drop(later);
        client.begin_session_shutdown();
        client.finish_session_shutdown().await.unwrap();
        assert!(client.pending_tasks.is_empty());
    }

    #[tokio::test]
    async fn scheduled_cancel_timeout_cancels_quota_wait_and_releases_nonce() {
        let (mut client, _, _) = create_execution_client();
        client.tx_rate_limiter = build_tx_rate_limiter(Some(1));
        let key = ustr::Ustr::from(crate::common::rate_limit::LIGHTER_TX_BUCKET);
        assert!(client.tx_rate_limiter.check_key(&key).is_ok());
        let context = client
            .fanout_dispatch_context(client.credential.as_ref().unwrap())
            .unwrap();
        assert!(
            tokio::time::timeout(
                Duration::from_millis(50),
                context.refresh_scheduled_cancel(420)
            )
            .await
            .is_err()
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            while !client.pending_tasks.all_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        assert_eq!(client.dispatch.pending_sendtx_len(), 0);
        assert_eq!(
            client
                .dispatch
                .nonce_manager
                .next_nonce(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
                .unwrap(),
            TEST_NEXT_NONCE
        );
        client.begin_session_shutdown();
        client.finish_session_shutdown().await.unwrap();
        assert!(client.pending_tasks.is_empty());
    }

    #[tokio::test]
    async fn scheduled_cancel_timeout_preserves_order_nonce_on_wire() {
        let mock = spawn_local_exec_mock_server().await;
        let mut config = test_config();
        config.base_url_http = Some(format!("http://{}", mock.addr));
        config.base_url_ws = Some(format!("ws://{}/stream", mock.addr));
        config.http_timeout_secs = 5;
        config.ws_timeout_secs = 10;
        config.scheduled_cancel_timeout_secs = Some(420);
        let (mut client, cache, mut rx) = create_execution_client_with_config(config);
        let instrument_id = register_test_instrument(&client, &cache);

        client.tx_rate_limiter = Arc::new(RateLimiter::new_with_quota(
            None,
            vec![(
                Ustr::from(crate::common::rate_limit::LIGHTER_TX_BUCKET),
                Quota::with_period(Duration::from_secs(5)).unwrap(),
            )],
        ));

        client.connect().await.unwrap();

        while rx.try_recv().is_ok() {}

        {
            let earlier = client.cancel_all_orders_account();
            tokio::pin!(earlier);
            assert!(futures_util::poll!(&mut earlier).is_pending());
        }

        let context = client
            .fanout_dispatch_context(client.credential.as_ref().unwrap())
            .unwrap();
        let renewal = context.refresh_scheduled_cancel(420);
        tokio::pin!(renewal);
        assert!(futures_util::poll!(&mut renewal).is_pending());

        let mut factory = test_order_factory();
        let order = test_limit_order(&mut factory, instrument_id, "AFTER-RENEWAL");
        cache_order(&cache, order.clone());
        client
            .submit_order(SubmitOrder::from_order(
                &order,
                trader_id(),
                Some(client_id()),
                None,
                UUID4::new(),
                UnixNanos::default(),
            ))
            .unwrap();
        let event = recv_order_event(&mut rx).await;
        assert!(
            matches!(event, OrderEventAny::Submitted(ref submitted) if submitted.client_order_id == order.client_order_id())
        );
        assert_eq!(mock.send_txs.lock().await.len(), 1);

        tokio::time::pause();
        tokio::time::advance(SCHEDULED_CANCEL_REQUEST_TIMEOUT).await;
        tokio::time::resume();
        assert_eq!(
            renewal.await.unwrap_err().to_string(),
            "scheduled cancellation request timed out"
        );

        wait_until_async(
            || async { mock.send_txs.lock().await.len() == 3 },
            Duration::from_secs(15),
        )
        .await;
        let frames = mock.send_txs.lock().await.clone();

        let parse_info = |frame: &serde_json::Value| -> serde_json::Value {
            if let Some(raw) = frame["data"]["tx_info"].as_str() {
                serde_json::from_str(raw).unwrap()
            } else {
                frame["data"]["tx_info"].clone()
            }
        };

        assert_eq!(
            frames
                .iter()
                .map(|frame| frame["data"]["tx_type"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            vec![16, 16, 16]
        );
        assert_eq!(
            frames
                .iter()
                .map(|frame| parse_info(frame)["Nonce"].as_i64().unwrap())
                .collect::<Vec<_>>(),
            vec![TEST_NEXT_NONCE, TEST_NEXT_NONCE + 1, TEST_NEXT_NONCE + 2]
        );
        assert_eq!(parse_info(&frames[2])["TimeInForce"], 1);

        client.disconnect().await.unwrap();
        assert_eq!(mock.send_txs.lock().await.clone(), frames);
        assert!(client.pending_tasks_all_finished());
        mock.server.abort();
    }

    #[rstest]
    fn tx_send_sequencer_allocates_under_registration_lock() {
        let sequencer = TxSendSequencer::new();

        let mut lower = sequencer
            .reserve(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX, || {
                assert!(
                    sequencer.state.try_lock().is_none(),
                    "allocation must be serialized with registration"
                );
                Ok(TEST_NEXT_NONCE.into())
            })
            .unwrap();

        let higher = sequencer
            .reserve(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX, || {
                Ok((TEST_NEXT_NONCE + 1).into())
            })
            .unwrap();

        assert!(!sequencer.ready_to_send(higher.key, higher.allocation.nonce));
        lower.release();
        assert!(sequencer.ready_to_send(higher.key, higher.allocation.nonce));
    }

    #[rstest]
    fn tx_send_sequencer_retains_reused_nonce_reservation() {
        let (client, _cache, _rx) = create_execution_client();
        let context = client
            .fanout_dispatch_context(client.credential.as_ref().unwrap())
            .unwrap();
        let mut original = context.build_tx_context().unwrap();
        let nonce = original.context.nonce;
        rollback_tx_dispatch(
            &client.dispatch,
            client.credential.as_ref().unwrap(),
            original.send_reservation.allocation,
        );
        let mut replacement = context.build_tx_context().unwrap();
        let higher = context.build_tx_context().unwrap();
        original.send_reservation.release();
        assert_eq!(replacement.context.nonce, nonce);
        assert_eq!(higher.context.nonce, nonce + 1);
        assert!(
            !context
                .tx_send_sequencer
                .ready_to_send(higher.send_reservation.key, higher.context.nonce)
        );
        replacement.send_reservation.release();
        assert!(
            context
                .tx_send_sequencer
                .ready_to_send(higher.send_reservation.key, higher.context.nonce)
        );
    }

    #[tokio::test]
    async fn plain_list_create_reserves_nonce_before_publishing_cancel_identity() {
        let (client, cache, _rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let order = test_limit_order(&mut factory, instrument_id, "O-EARLY-LIST-CANCEL");
        let cloid = order.client_order_id();
        let client_index = client.dispatch.derive_client_order_index(&cloid);
        let context = client
            .fanout_dispatch_context(client.credential.as_ref().unwrap())
            .unwrap();
        let plan = client.prepare_create_order_plan(&order, None).unwrap();
        cache_order(&cache, order);

        // Let registration claim the client index but hold back the identity that cancels read
        let identity_entry = client.dispatch.order_identities.entry(cloid);
        let create_context = context.clone();

        let signing = tokio::task::spawn_blocking(move || {
            create_context.sign_batch_plan(&BatchOrderPlan::Create(Box::new(plan)))
        });

        wait_until_async(
            || async {
                client.dispatch.cloid_map.contains_key(&client_index)
                    && client
                        .dispatch
                        .nonce_manager
                        .last_issued(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
                        == Some(TEST_NEXT_NONCE)
            },
            Duration::from_secs(10),
        )
        .await;

        drop(identity_entry);

        let create = signing.await.unwrap().unwrap();

        let command = CancelOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            instrument_id,
            cloid,
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );

        let cancel_plan = client.prepare_cancel_order_plan(&command).unwrap();
        let cancel = context.sign_cancel_order(&cancel_plan).unwrap();

        assert_eq!(create.pending.nonce, TEST_NEXT_NONCE);
        assert_eq!(cancel_plan.venue_index, client_index);
        assert_eq!(cancel.nonce, TEST_NEXT_NONCE + 1);
    }

    #[rstest]
    fn create_nonce_refusal_preserves_existing_registration() {
        let (client, cache, _rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let order = test_limit_order(&mut factory, instrument_id, "O-EXISTING-CREATE");
        let cloid = order.client_order_id();
        let context = client
            .fanout_dispatch_context(client.credential.as_ref().unwrap())
            .unwrap();
        let plan = client.prepare_create_order_plan(&order, None).unwrap();
        let index = client.dispatch.register_create_identity(&order).unwrap();
        client
            .dispatch
            .mark_order_submission(&cloid, TEST_NEXT_NONCE);

        let nonce_refresh = client.nonce_submission_gate.try_write().unwrap();
        let error = context.sign_create_order(&plan).err().unwrap();
        drop(nonce_refresh);

        assert_eq!(error.to_string(), "Lighter nonce refresh is in progress");
        assert_eq!(
            client
                .dispatch
                .cloid_map
                .get(&index)
                .map(|entry| *entry.value()),
            Some(cloid),
        );
        assert!(
            client
                .dispatch
                .create_submission_is_pending(&cloid, index, TEST_NEXT_NONCE)
        );
    }

    #[tokio::test]
    async fn tx_send_sequencer_blocks_higher_nonce_until_lower_batch_releases() {
        let sequencer = TxSendSequencer::new();

        let mut lower_a = sequencer
            .reserve(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX, || {
                Ok(TEST_NEXT_NONCE.into())
            })
            .unwrap();

        let mut lower_b = sequencer
            .reserve(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX, || {
                Ok((TEST_NEXT_NONCE + 1).into())
            })
            .unwrap();

        let mut higher = sequencer
            .reserve(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX, || {
                Ok((TEST_NEXT_NONCE + 2).into())
            })
            .unwrap();

        let (sent_tx, mut sent_rx) = tokio::sync::mpsc::unbounded_channel();

        let higher_task = tokio::spawn(async move {
            higher.wait_for_turn().await;
            sent_tx.send(higher.allocation.nonce).unwrap();
            higher.release();
        });

        assert!(
            tokio::time::timeout(Duration::from_millis(50), sent_rx.recv())
                .await
                .is_err(),
            "higher nonce must wait while the lower batch is pending",
        );

        tokio::time::timeout(Duration::from_millis(50), lower_a.wait_for_turn())
            .await
            .expect("first reservation must already have the send turn");

        lower_a.release();
        lower_b.release();

        let sent = tokio::time::timeout(Duration::from_secs(2), sent_rx.recv())
            .await
            .expect("higher nonce must proceed after lower batch releases")
            .expect("send channel must stay open");
        higher_task.await.unwrap();

        assert_eq!(
            sent,
            TEST_NEXT_NONCE + 2,
            "higher nonce must send after the lower batch releases",
        );
    }

    #[tokio::test]
    async fn tx_send_reservation_drop_releases_lower_nonce() {
        let sequencer = TxSendSequencer::new();

        let lower = sequencer
            .reserve(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX, || {
                Ok(TEST_NEXT_NONCE.into())
            })
            .unwrap();

        let mut higher = sequencer
            .reserve(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX, || {
                Ok((TEST_NEXT_NONCE + 1).into())
            })
            .unwrap();

        let (sent_tx, mut sent_rx) = tokio::sync::mpsc::unbounded_channel();

        let higher_task = tokio::spawn(async move {
            higher.wait_for_turn().await;
            sent_tx.send(higher.allocation.nonce).unwrap();
            higher.release();
        });

        assert!(
            tokio::time::timeout(Duration::from_millis(50), sent_rx.recv())
                .await
                .is_err(),
            "higher nonce must wait while the lower reservation is pending",
        );

        drop(lower);

        let sent = tokio::time::timeout(Duration::from_secs(2), sent_rx.recv())
            .await
            .expect("higher nonce must proceed after lower reservation drops")
            .expect("send channel must stay open");
        higher_task.await.unwrap();

        assert_eq!(
            sent,
            TEST_NEXT_NONCE + 1,
            "higher nonce must send after the lower reservation drops",
        );
    }

    #[tokio::test]
    async fn tx_send_sequencer_keeps_nonce_streams_independent() {
        let sequencer = TxSendSequencer::new();

        let _other_account = sequencer
            .reserve(TEST_ACCOUNT_INDEX_I64 + 1, TEST_API_KEY_INDEX, || {
                Ok(TEST_NEXT_NONCE.into())
            })
            .unwrap();

        let _other_api_key = sequencer
            .reserve(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX + 1, || {
                Ok(TEST_NEXT_NONCE.into())
            })
            .unwrap();

        let mut current = sequencer
            .reserve(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX, || {
                Ok((TEST_NEXT_NONCE + 10).into())
            })
            .unwrap();

        tokio::time::timeout(Duration::from_millis(50), current.wait_for_turn())
            .await
            .expect("lower nonces for other keys must not block this key");
        current.release();
    }

    #[rstest]
    #[case::armed_with_cloid(true, false)]
    #[case::armed_without_cloid(false, false)]
    #[case::disarmed_with_cloid(true, true)]
    fn tx_dispatch_guard_drop_behavior(#[case] with_cloid: bool, #[case] disarm: bool) {
        let dispatch = WsDispatchState::new();
        let credential = test_credential();
        dispatch
            .nonce_manager
            .refresh(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX, TEST_NEXT_NONCE);

        let cloid = ClientOrderId::from("O-GUARD-DROP");
        let client_order_index = dispatch.derive_client_order_index(&cloid);
        if with_cloid {
            dispatch.register_cloid(client_order_index, cloid).unwrap();
        }

        let allocation = dispatch
            .nonce_manager
            .allocate(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
            .unwrap();

        {
            let mut guard = TxDispatchGuard::new(dispatch.clone(), &credential, Some(allocation));
            if with_cloid {
                guard = guard.with_order_identity(cloid, client_order_index);
            }

            if disarm {
                guard.disarm();
            }
        }

        if disarm {
            assert_eq!(
                dispatch
                    .nonce_manager
                    .last_issued(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX),
                Some(TEST_NEXT_NONCE),
            );
            assert_eq!(
                dispatch
                    .cloid_map
                    .get(&client_order_index)
                    .map(|entry| *entry.value()),
                Some(cloid),
            );
        } else {
            assert_nonce_reusable(&dispatch);
            assert!(dispatch.cloid_map.is_empty());
        }
    }

    #[rstest]
    fn tx_dispatch_guard_group_cleanup_preserves_reallocated_nonce() {
        let dispatch = WsDispatchState::new();
        let credential = test_credential();
        dispatch
            .nonce_manager
            .refresh(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX, TEST_NEXT_NONCE);
        let cloid = ClientOrderId::from("O-GUARD-GROUP");
        let index = dispatch.derive_client_order_index(&cloid);
        dispatch.register_cloid(index, cloid).unwrap();
        let allocation = dispatch
            .nonce_manager
            .allocate(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
            .unwrap();

        let leg = TxDispatchGuard::new(dispatch.clone(), &credential, None)
            .with_order_identity(cloid, index);
        let group = TxDispatchGuard::new(dispatch.clone(), &credential, Some(allocation));
        drop(group);
        let replacement = dispatch
            .nonce_manager
            .allocate(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
            .unwrap();
        drop(leg);

        assert_eq!(replacement.nonce, allocation.nonce);
        assert_eq!(
            dispatch
                .nonce_manager
                .next_nonce(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
                .unwrap(),
            allocation.nonce + 1,
        );
        assert!(dispatch.cloid_map.is_empty());
    }

    #[rstest]
    #[case::at_cutoff(TEST_DAY_CUTOFF_MS, 0, true)]
    #[case::past_cutoff(TEST_DAY_CUTOFF_MS, 1, false)]
    #[case::at_expiry(TEST_DAY_EXPIRY_MS, 0, false)]
    fn sign_day_order_preserves_the_prepared_expiry(
        #[case] signing_ms: u64,
        #[case] offset_ns: u64,
        #[case] can_sign: bool,
    ) {
        let (mut client, cache, _rx) = create_execution_client();
        client.clock = Box::leak(Box::new(AtomicTime::new(
            false,
            UnixNanos::from_millis(TEST_DAY_SUBMISSION_MS),
        )));
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let order = test_limit_order_with(
            &mut factory,
            instrument_id,
            "O-DAY",
            OrderSide::Buy,
            TimeInForce::Day,
            None,
            false,
        );
        let plan = client.prepare_create_order_plan(&order, None).unwrap();
        let context = client
            .fanout_dispatch_context(client.credential.as_ref().unwrap())
            .unwrap();

        client
            .clock
            .set_time(UnixNanos::from_millis(signing_ms) + DurationNanos::new(offset_ns));

        if can_sign {
            let signed = context.sign_create_order(&plan).unwrap();
            let body: serde_json::Value = serde_json::from_str(signed.tx_info.get()).unwrap();
            assert_eq!(body["TimeInForce"], LighterTimeInForce::GoodTillTime as u8);
            assert_eq!(body["OrderExpiry"], TEST_DAY_EXPIRY_MS);
        } else {
            let result = context.sign_create_order(&plan);
            assert!(
                result
                    .err()
                    .unwrap()
                    .to_string()
                    .contains("DAY order expiry")
            );
            assert_eq!(client.dispatch.cloid_map.len(), 0);
            assert_nonce_reusable(&client.dispatch);
        }
    }

    #[rstest]
    #[case::nonce_refresh(false)]
    #[case::submission_gate(true)]
    #[tokio::test]
    async fn batch_signing_retries_after_nonce_readiness_recovers(#[case] lock_submission: bool) {
        let (client, _cache, _rx) = create_execution_client();
        let credential = test_credential();
        let context = client.fanout_dispatch_context(&credential).unwrap();
        let connection_epoch = context.ws_client.connection_epoch();
        let guard = if lock_submission {
            Some(context.nonce_submission_gate.write().await)
        } else {
            context
                .nonce_ready_connection_epoch
                .store(NONCE_CONNECTION_EPOCH_UNAVAILABLE, Ordering::Release);
            None
        };

        let error = context.build_tx_context().unwrap_err();
        drop(guard);
        context
            .nonce_ready_connection_epoch
            .store(connection_epoch, Ordering::Release);
        let reserved = context.build_tx_context().unwrap();

        assert_eq!(reserved.context.nonce, TEST_NEXT_NONCE);
        assert!(should_retry_batch_signing(&error));
        assert_eq!(
            error.to_string(),
            if lock_submission {
                "Lighter nonce refresh is in progress".to_string()
            } else {
                format!("Lighter nonce refresh is pending for connection epoch {connection_epoch}")
            }
        );
    }

    #[rstest]
    #[case::state_changed(TxPreparationError::StateChanged.into(), true)]
    #[case::skip_window(NonceError::SkipWindowExhausted {
        account_index: TEST_ACCOUNT_INDEX_I64,
        api_key_index: TEST_API_KEY_INDEX,
        outstanding: 17,
        skip_window: 16,
    }.into(), true)]
    #[case::uninitialized(NonceError::NotInitialized {
        account_index: TEST_ACCOUNT_INDEX_I64,
        api_key_index: TEST_API_KEY_INDEX,
    }.into(), false)]
    #[case::signing(anyhow::anyhow!("invalid signing key"), false)]
    fn batch_signing_retry_classifies_preparation_errors(
        #[case] error: anyhow::Error,
        #[case] expected: bool,
    ) {
        assert_eq!(should_retry_batch_signing(&error), expected);
    }

    #[tokio::test]
    async fn batch_cancel_releases_split_reservations_before_waiting_for_ack() {
        let (client, cache, _rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        client.ws_client.drop_next_send_tx_result_for_test().await;
        let context = client
            .fanout_dispatch_context(client.credential.as_ref().unwrap())
            .unwrap();

        let plan = CancelOrderPlan {
            command_id: Some(UUID4::new()),
            client_order_id: ClientOrderId::from("O-SPLIT-CANCEL"),
            strategy_id: strategy_id(),
            instrument_id,
            venue_order_id: Some(VenueOrderId::from("123")),
            market_index: TEST_MARKET_INDEX,
            venue_index: 123,
        };

        let first = context.sign_cancel_order(&plan).unwrap();
        let interleaved = context.build_tx_context().unwrap();
        let second = context.sign_cancel_order(&plan).unwrap();
        let first_nonce = first.nonce;
        let second_nonce = second.nonce;
        drop(interleaved);

        let task = tokio::spawn(async move {
            context
                .send_batch(vec![
                    PreparedBatchTx::from((first, false)),
                    PreparedBatchTx::from((second, false)),
                ])
                .await;
        });

        wait_until_async(
            || async { client.dispatch.pending_sendtx_len() != 0 },
            Duration::from_secs(2),
        )
        .await;

        let released = tokio::time::timeout(
            Duration::from_millis(250),
            client.nonce_submission_gate.write(),
        )
        .await
        .is_ok();
        let pending = client.dispatch.pending_sendtx.lock().clone();
        task.abort();
        let _ = task.await;

        assert!(
            released,
            "unacknowledged group must not hold later nonce reservations"
        );
        assert_eq!(second_nonce, first_nonce + 2);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].nonce, first_nonce);
    }

    #[tokio::test]
    async fn reject_batch_plan_modify_denied_releases_held_zero_fill_cancel() {
        let (mut client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();

        // 1. Peer order with a pending modify on the same instrument blocks cross-order recovery
        let peer_order = test_limit_order(&mut factory, instrument_id, "O-PEER-MODIFY-DENY");
        let peer_cloid = peer_order.client_order_id();
        let peer_venue = VenueOrderId::from("98765");
        let _peer_index = client
            .dispatch
            .register_create_identity(&peer_order)
            .unwrap();
        client
            .dispatch
            .venue_id_map
            .insert(peer_cloid, VenueOrderBinding::Observed(peer_venue));
        client.dispatch.mark_accepted_emitted(peer_cloid);
        cache_accepted_order(&cache, peer_order, peer_venue, Some(client_id()));

        let modify = ModifyOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            instrument_id,
            peer_cloid,
            Some(peer_venue),
            Some(Quantity::from("0.2000")),
            Some(Price::from("2362.00")),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );

        assert!(client.admit_modify_order(&modify));

        // 2. Separate unanswered IOC order whose zero-fill cancel is recovered via query_order
        let ioc_cloid = ClientOrderId::from("O-IOC-HELD-BY-PEER-MODIFY");
        let ioc_order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(trader_id())
            .strategy_id(strategy_id())
            .instrument_id(instrument_id)
            .client_order_id(ioc_cloid)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.0050"))
            .price(Price::from("2361.31"))
            .time_in_force(TimeInForce::Ioc)
            .build();
        let ioc_nonce = TEST_SUBMISSION_NONCE;
        let ioc_index = enqueue_create(&client, &ioc_order, ioc_nonce);
        let ioc_tx_hash = client
            .dispatch
            .pending_sendtx
            .lock()
            .back()
            .unwrap()
            .tx_hash
            .clone();
        let ioc_trader_id = ioc_order.trader_id();
        let ioc_strategy_id = ioc_order.strategy_id();
        cache_order(&cache, ioc_order);
        let submitted_event = OrderEventAny::Submitted(OrderSubmitted::new(
            ioc_trader_id,
            ioc_strategy_id,
            instrument_id,
            ioc_cloid,
            account_id(),
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        ));
        cache.borrow_mut().update_order(&submitted_event).unwrap();

        let ioc_venue = VenueOrderId::from("562947905631053");
        let mut terminal_ioc = dispatcher_test_order(
            &dispatcher_rig(ioc_cloid.as_str()),
            LighterOrderStatus::Canceled,
        );
        terminal_ioc.order_index = 562_947_905_631_053;
        terminal_ioc.order_id = ioc_venue.to_string();
        terminal_ioc.client_order_index = ioc_index;
        terminal_ioc.client_order_id = ioc_index.to_string();
        terminal_ioc.time_in_force = LighterOrderTimeInForce::ImmediateOrCancel;
        terminal_ioc.nonce = ioc_nonce;
        terminal_ioc.initial_base_amount = dec!(0.0050);
        terminal_ioc.filled_base_amount = Decimal::ZERO;
        terminal_ioc.remaining_base_amount = Decimal::ZERO;

        let orders_body = serde_json::to_string(&LighterOrders {
            code: 200,
            message: None,
            next_cursor: None,
            orders: vec![terminal_ioc],
        })
        .unwrap();

        let receipt_event = serde_json::json!({
            "m": TEST_MARKET_INDEX,
            "to": {"i": 562_947_905_631_053_i64, "u": ioc_index, "a": TEST_ACCOUNT_INDEX_I64},
            "ae": "",
        })
        .to_string();
        let tx_body = serde_json::json!({
            "code": 200,
            "hash": ioc_tx_hash,
            "type": LighterTxType::CreateOrder as u8,
            "info": serde_json::json!({"ClientOrderIndex": ioc_index}).to_string(),
            "event_info": receipt_event,
            "status": LighterTxStatus::Executed as i32,
            "account_index": TEST_ACCOUNT_INDEX_I64,
            "api_key_index": TEST_API_KEY_INDEX,
            "nonce": ioc_nonce,
        })
        .to_string();

        let trades_calls = Arc::new(AtomicUsize::new(0));
        let trades_calls_route = Arc::clone(&trades_calls);

        let app = Router::new()
            .route(
                "/api/v1/tx",
                get(move || {
                    let body = tx_body.clone();
                    async move { body }
                }),
            )
            .route(
                "/api/v1/accountOrders",
                get(move || {
                    let body = orders_body.clone();
                    async move { body }
                }),
            )
            .route(
                "/api/v1/accountActiveOrders",
                get(|| async { r#"{"code":200,"orders":[]}"# }),
            )
            .route(
                "/api/v1/trades",
                get(move || {
                    trades_calls_route.fetch_add(1, Ordering::SeqCst);
                    async { r#"{"code":200,"trades":[]}"# }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let raw = LighterRawHttpClient::new(
            client.config.environment,
            Some(format!("http://{addr}")),
            client.config.http_timeout_secs,
            None,
        )
        .unwrap();
        client.http_client =
            LighterHttpClient::from_raw_with_registry(raw, Arc::clone(&client.registry));

        let query_cmd = QueryOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            instrument_id,
            ioc_cloid,
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );

        if let Some(order) = client.core.cache().order_owned(&ioc_cloid) {
            bind_cached_child_order(&client.dispatch, &order, client.core.account_id);
            client.dispatch.seed_order_restoration(order);
        }

        let child_context = client.child_probe_context();
        client
            .order_report_client()
            .query_order(&query_cmd, &client.emitter, child_context.as_ref())
            .await
            .unwrap();
        assert!(
            client
                .dispatch
                .order_events
                .lock()
                .get(&ioc_cloid)
                .is_some_and(|events| events.order.is_some())
        );
        assert!(rx.try_recv().is_err());

        // 3. Local modify denial on peer clears peer pending modify and publishes the held IOC recovery
        let plan = client.prepare_modify_order_plan(&modify).unwrap();
        let context = client
            .fanout_dispatch_context(client.credential.as_ref().unwrap())
            .unwrap();
        context.reject_batch_plan(&BatchOrderPlan::Modify(plan), "signing failed");

        assert!(matches!(
            recv_order_event(&mut rx).await,
            OrderEventAny::ModifyDenied(event) if event.client_order_id == peer_cloid
        ));
        assert!(matches!(
            recv_order_event(&mut rx).await,
            OrderEventAny::Accepted(event)
                if event.client_order_id == ioc_cloid && event.venue_order_id == ioc_venue
        ));
        assert!(matches!(
            recv_order_event(&mut rx).await,
            OrderEventAny::Canceled(event)
                if event.client_order_id == ioc_cloid && event.venue_order_id == Some(ioc_venue)
        ));
        assert_eq!(client.dispatch.pending_order_action(&peer_cloid), None);
        assert_eq!(trades_calls.load(Ordering::SeqCst), 0);
        assert!(rx.try_recv().is_err());

        server.abort();
    }

    #[tokio::test]
    async fn hard_nonce_refresh_waits_for_submission_and_replaces_its_baseline() {
        let (base_url_http, requests) = spawn_counting_next_nonce_server(100).await;
        let mut config = test_config();
        config.base_url_http = Some(base_url_http);
        let (client, _cache, _rx) = create_execution_client_with_config(config);
        let credential = test_credential();
        client
            .dispatch
            .nonce_manager
            .refresh(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX, 40);

        let reserved = client.build_tx_context(&credential).unwrap();
        assert_eq!(reserved.context.nonce, 40);
        let mut refresh = Box::pin(client.refresh_nonce());
        assert!(
            tokio::time::timeout(Duration::from_millis(50), refresh.as_mut())
                .await
                .is_err(),
            "hard refresh must wait while a submission retains its nonce",
        );
        assert_eq!(requests.load(Ordering::SeqCst), 0);
        assert_eq!(
            client.nonce_ready_connection_epoch.load(Ordering::Acquire),
            NONCE_CONNECTION_EPOCH_UNAVAILABLE,
        );
        assert_eq!(
            client
                .dispatch
                .nonce_manager
                .last_issued(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX),
            Some(40),
        );

        drop(reserved);
        refresh.await.unwrap();

        assert_eq!(requests.load(Ordering::SeqCst), 1);
        assert_eq!(
            client.nonce_ready_connection_epoch.load(Ordering::Acquire),
            NONCE_CONNECTION_EPOCH_UNAVAILABLE,
        );
        client
            .nonce_ready_connection_epoch
            .store(client.ws_client.connection_epoch(), Ordering::Release);
        let next = client.build_tx_context(&credential).unwrap();
        assert_eq!(next.context.nonce, 100);
        assert_eq!(
            client
                .dispatch
                .nonce_manager
                .last_issued(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX),
            Some(100),
        );
    }

    #[tokio::test]
    async fn nonce_refresh_retry_reopens_submission_with_replacement_baseline() {
        let (base_url_http, requests) = spawn_counting_next_nonce_server(100).await;
        let mut config = test_config();
        config.base_url_http = Some(base_url_http);
        let (client, _cache, _rx) = create_execution_client_with_config(config);
        let credential = test_credential();
        let connection_epoch = client.ws_client.connection_epoch();
        client
            .dispatch
            .nonce_manager
            .refresh(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX, 40);
        client
            .nonce_ready_connection_epoch
            .store(NONCE_CONNECTION_EPOCH_UNAVAILABLE, Ordering::Release);

        NonceRefreshRetry {
            http_client: client.http_client.clone(),
            dispatch: client.dispatch.clone(),
            credential: Some(credential.clone()),
            submission_gate: Arc::clone(&client.nonce_submission_gate),
            ready_connection_epoch: Arc::clone(&client.nonce_ready_connection_epoch),
            scheduled_cancel_notify: Arc::clone(&client.scheduled_cancel_notify),
            ws_client: client.ws_client.clone(),
            cancellation_token: client.cancellation_token.clone(),
            pending_tasks: client.pending_tasks.spawner().expect("task spawner"),
        }
        .spawn(connection_epoch);

        assert_eq!(client.pending_tasks.len(), 1);

        let err = client
            .build_tx_context(&credential)
            .expect_err("submission must stay closed until retry succeeds");
        assert_eq!(
            err.to_string(),
            format!("Lighter nonce refresh is pending for connection epoch {connection_epoch}"),
        );
        wait_until_async(
            || async {
                client.nonce_ready_connection_epoch.load(Ordering::Acquire) == connection_epoch
            },
            Duration::from_secs(3),
        )
        .await;

        let reserved = client.build_tx_context(&credential).unwrap();
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        assert_eq!(reserved.context.nonce, 100);
        assert_eq!(
            client
                .dispatch
                .nonce_manager
                .baseline(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX),
            Some(99),
        );
        assert_eq!(
            client
                .dispatch
                .nonce_manager
                .last_issued(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX),
            Some(100),
        );
        assert!(client.pending_tasks.all_finished());
    }

    async fn spawn_integrator_approval_rejection_server() -> String {
        let app = Router::new()
            .route(
                "/api/v1/getMakerOnlyApiKeys",
                get(|| async { r#"{"code":200,"api_key_indexes":[]}"# }),
            )
            .route(
                "/api/v1/sendTx",
                post(|| async { r#"{"code":21702,"message":"invalid approval"}"# }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        format!("http://{addr}")
    }

    #[tokio::test]
    async fn integrator_approval_api_rejection_releases_reservation_and_nonce() {
        let mut config = test_config();
        config.environment = LighterEnvironment::Mainnet;
        config.base_url_http = Some(spawn_integrator_approval_rejection_server().await);
        let (client, _cache, _rx) = create_execution_client_with_config(config);

        let err = client.submit_integrator_auto_approval().await.unwrap_err();

        assert!(format!("{err:#}").contains("invalid approval"));
        assert_nonce_reusable(&client.dispatch);
    }

    #[rstest]
    #[case::direct(false)]
    #[case::fanout(true)]
    #[tokio::test]
    async fn skip_window_exhaustion_resyncs_baseline_from_venue(#[case] via_fanout: bool) {
        let venue_next_nonce = 100;
        let mut config = test_config();
        config.base_url_http = Some(spawn_next_nonce_server(venue_next_nonce).await);
        let (client, _cache, _rx) = create_execution_client_with_config(config);
        let credential = test_credential();

        let window = i64::from(client.dispatch.nonce_manager.skip_window());
        for _ in 0..window {
            client
                .dispatch
                .nonce_manager
                .next_nonce(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
                .unwrap();
        }

        let err = if via_fanout {
            client
                .fanout_dispatch_context(&credential)
                .unwrap()
                .build_tx_context()
                .expect_err("fanout window must trip")
        } else {
            client
                .build_tx_context(&credential)
                .expect_err("window must trip")
        };

        if via_fanout {
            assert!(
                matches!(
                    err.downcast_ref::<NonceError>(),
                    Some(NonceError::SkipWindowExhausted { .. }),
                ),
                "expected NonceError::SkipWindowExhausted in fanout error chain, was {err:?}",
            );
        } else {
            assert!(
                err.downcast_ref::<NonceError>().is_none(),
                "direct build_tx_context preserves message-only error shape",
            );
        }

        assert!(
            err.to_string().contains("skip-window exhausted"),
            "unexpected error, was {err}",
        );

        wait_for_spawned_tasks(&client).await;

        assert_eq!(
            client
                .dispatch
                .nonce_manager
                .baseline(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX),
            Some(venue_next_nonce - 1),
            "venue resync must advance the baseline",
        );
        assert!(
            !client.nonce_recovery_inflight.load(Ordering::Acquire),
            "recovery latch must release for the next exhaustion",
        );
        let context = client.build_tx_context(&credential).unwrap().context;
        assert_eq!(
            context.nonce, venue_next_nonce,
            "allocation must resume at the venue nonce",
        );
    }

    #[tokio::test]
    async fn skip_window_recovery_fetch_failure_releases_latch() {
        // 404 fails the fetch fast; unroutable addresses retry past the task wait
        let app = Router::new();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let mut config = test_config();
        config.base_url_http = Some(format!("http://{addr}"));
        let (client, _cache, _rx) = create_execution_client_with_config(config);
        let credential = test_credential();

        let window = i64::from(client.dispatch.nonce_manager.skip_window());
        for _ in 0..window {
            client
                .dispatch
                .nonce_manager
                .next_nonce(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
                .unwrap();
        }

        client
            .build_tx_context(&credential)
            .expect_err("window must trip");

        wait_for_spawned_tasks(&client).await;

        assert_eq!(
            client
                .dispatch
                .nonce_manager
                .baseline(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX),
            Some(TEST_NEXT_NONCE - 1),
            "failed venue fetch must leave the baseline unchanged",
        );
        assert!(
            !client.nonce_recovery_inflight.load(Ordering::Acquire),
            "failed venue fetch must release the recovery latch",
        );
    }

    #[tokio::test]
    async fn skip_window_recovery_dedupes_concurrent_fetches() {
        let hits = Arc::new(AtomicUsize::new(0));
        let server_hits = Arc::clone(&hits);

        let body = serde_json::to_string(&LighterNextNonce {
            code: 200,
            message: None,
            nonce: 100,
        })
        .unwrap();

        let app = Router::new().route(
            "/api/v1/nextNonce",
            get(move || {
                server_hits.fetch_add(1, Ordering::AcqRel);
                let body = body.clone();
                async move { body }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let mut config = test_config();
        config.base_url_http = Some(format!("http://{addr}"));
        let (client, _cache, _rx) = create_execution_client_with_config(config);
        let credential = test_credential();

        let window = i64::from(client.dispatch.nonce_manager.skip_window());
        for _ in 0..window {
            client
                .dispatch
                .nonce_manager
                .next_nonce(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
                .unwrap();
        }

        // Back-to-back exhaustions land inside one HTTP round trip; the
        // latch must collapse them into a single fetch.
        client
            .build_tx_context(&credential)
            .expect_err("window must trip");
        client
            .build_tx_context(&credential)
            .expect_err("window must still be exhausted");

        wait_for_spawned_tasks(&client).await;

        assert_eq!(
            hits.load(Ordering::Acquire),
            1,
            "burst exhaustion must trigger a single venue fetch",
        );
        assert!(!client.nonce_recovery_inflight.load(Ordering::Acquire));
    }

    #[rstest]
    fn pending_nonce_release_preserves_reply_correlation() {
        let (client, _cache, _rx) = create_execution_client_with_config(test_config());
        let nonce_manager = &client.dispatch.nonce_manager;
        let nonce = nonce_manager
            .next_nonce(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
            .unwrap();
        let later = nonce_manager
            .next_nonce(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
            .unwrap();
        enqueue_other(&client, nonce);
        enqueue_other(&client, later);

        let hash = format!("hash{nonce:02x}");
        client
            .dispatch
            .release_pending_nonce(TEST_API_KEY_INDEX, nonce, &hash);

        let ack = |hash: Option<&str>| {
            handle_send_tx_ack_for_connection(
                &client.dispatch,
                Some(TEST_ACCOUNT_INDEX_I64),
                0,
                200,
                hash,
            )
        };

        assert!(ack(None).is_none());
        assert_eq!(client.dispatch.pending_sendtx_len(), 2);
        let settled = ack(Some(&hash)).expect("late acknowledgement must reach reconciliation");
        assert_eq!(settled.nonce, nonce);
        assert_eq!(settled.nonce_hold_until, None);
        assert_eq!(
            nonce_manager.baseline(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX),
            Some(nonce - 1)
        );
        assert_eq!(ack(Some(&format!("hash{later:02x}"))).unwrap().nonce, later);
        assert_eq!(
            nonce_manager.baseline(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX),
            Some(later)
        );
        assert_eq!(client.dispatch.pending_sendtx_len(), 0);
    }

    #[tokio::test]
    async fn nonce_refresh_waits_for_unanswered_transaction_expiry() {
        let (base_url_http, requests) = spawn_counting_next_nonce_server(TEST_NEXT_NONCE).await;
        let mut config = test_config();
        config.base_url_http = Some(base_url_http);
        let (client, _cache, _rx) = create_execution_client_with_config(config);
        let credential = test_credential();
        let original = client
            .dispatch
            .nonce_manager
            .allocate(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
            .unwrap();
        enqueue_other(&client, original);

        let epoch = 0;
        let expiry_ms = 42_000;
        client
            .dispatch
            .pending_sendtx
            .lock()
            .front_mut()
            .unwrap()
            .nonce_hold_until = Some(expiry_ms);
        let at_margin = (expiry_ms + 5_000) as u64 * 1_000_000;

        let error = refresh_nonce_baseline(
            &client.dispatch,
            &client.http_client,
            &credential,
            epoch,
            UnixNanos::from(at_margin),
        )
        .await
        .expect_err("unanswered transaction must protect its nonce through the clock margin");
        assert_eq!(
            error.to_string(),
            format!(
                "Lighter nonce recovery is waiting for unresolved transactions at or above {TEST_NEXT_NONCE}"
            ),
        );

        let recovered = refresh_nonce_baseline(
            &client.dispatch,
            &client.http_client,
            &credential,
            epoch,
            UnixNanos::from(at_margin + 1_000_000),
        )
        .await
        .unwrap();
        let replacement = client
            .dispatch
            .nonce_manager
            .allocate(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
            .unwrap();

        assert_eq!(requests.load(Ordering::SeqCst), 2);
        assert_eq!(recovered, TEST_NEXT_NONCE);
        assert_eq!(replacement.nonce, original.nonce);
        assert_ne!(replacement.id, original.id);

        let pending = client.dispatch.pending_sendtx.lock();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].nonce_hold_until, None);
        assert_eq!(pending[0].nonce_allocation_id, original.id);
    }

    #[tokio::test]
    async fn refresh_nonce_releases_recovery_latch() {
        let venue_next_nonce = 77;
        let mut config = test_config();
        config.base_url_http = Some(spawn_next_nonce_server(venue_next_nonce).await);
        let (client, _cache, _rx) = create_execution_client_with_config(config);

        // Simulate a recovery task aborted between latch set and clear
        client
            .nonce_recovery_inflight
            .store(true, Ordering::Release);

        client.refresh_nonce().await.unwrap();

        assert!(
            !client.nonce_recovery_inflight.load(Ordering::Acquire),
            "connect-time refresh must release a stuck recovery latch",
        );
        assert_eq!(
            client
                .dispatch
                .nonce_manager
                .next_nonce(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
                .unwrap(),
            venue_next_nonce,
            "refresh must hard-reset allocation to the venue nonce",
        );
    }

    #[rstest]
    #[case::explicit_enqueued(true)]
    #[case::explicit_waiting(false)]
    #[tokio::test]
    async fn implicit_cancel_enqueue_preserves_explicit_rejection(
        #[case] explicit_enqueued: bool,
        #[values(false, true)] implicit_marked: bool,
    ) {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let order = test_limit_order(&mut factory, instrument_id, "CANCEL-ELIGIBILITY");
        let id = order.client_order_id();
        let venue_id = VenueOrderId::from("123");
        let cause = UUID4::new();
        cache_pending_cancel_order(&cache, order, venue_id, Some(cause));
        let context = client
            .fanout_dispatch_context(client.credential.as_ref().unwrap())
            .unwrap();

        let plan = CancelOrderPlan {
            command_id: Some(cause),
            client_order_id: id,
            strategy_id: strategy_id(),
            instrument_id,
            venue_order_id: Some(venue_id),
            market_index: TEST_MARKET_INDEX,
            venue_index: 123,
        };

        let first = context.sign_cancel_order(&plan).unwrap();
        let second = context.sign_cancel_order(&plan).unwrap();
        let (explicit, batch) = if explicit_enqueued {
            (first, second)
        } else {
            (second, first)
        };

        client.dispatch.register_cancel_command(id, cause, true);

        if explicit_enqueued {
            context.enqueue_cancel_order(&explicit, true);
            client
                .dispatch
                .promote_pending_cancel(&id, cause, 0, explicit.nonce, true);
        }

        let mut batch = PreparedBatchTx::from((batch, implicit_marked));
        if let PendingSendTxKind::Cancel { command_id, .. } = &mut batch.pending.kind {
            *command_id = None;
        }

        batch.pending.batch_id = Some("batch-unmarked".to_string());
        enqueue_batch_tx(&context, &batch);
        assert_eq!(
            client.dispatch.pending_cancel_nonce(&id),
            explicit_enqueued.then_some((0, explicit.nonce))
        );

        if !explicit_enqueued {
            context.enqueue_cancel_order(&explicit, true);
            client
                .dispatch
                .promote_pending_cancel(&id, cause, 0, explicit.nonce, true);
        }

        handle_send_tx_rejection_for_connection(
            &client.dispatch,
            &client.emitter,
            Some(TEST_ACCOUNT_INDEX_I64),
            0,
            UnixNanos::default(),
            SendTxRejectionSource::Ack,
            Some(21727),
            "unmarked batch failed",
            Some(&batch.pending.tx_hash),
        );
        assert_eq!(
            client.dispatch.pending_cancel_nonce(&id),
            Some((0, explicit.nonce))
        );
        assert!(rx.try_recv().is_err());
        handle_send_tx_rejection_for_connection(
            &client.dispatch,
            &client.emitter,
            Some(TEST_ACCOUNT_INDEX_I64),
            0,
            UnixNanos::default(),
            SendTxRejectionSource::Ack,
            Some(21727),
            "explicit cancel failed",
            Some(&explicit.tx_hash),
        );
        let event = recv_order_event(&mut rx).await;
        cache.borrow_mut().update_order(&event).unwrap();

        match event {
            OrderEventAny::CancelRejected(event) => {
                assert_eq!(event.causation_id, Some(cause));
                assert_eq!(event.client_order_id, id);
                assert_eq!(event.venue_order_id, Some(venue_id));
                assert_eq!(event.instrument_id, instrument_id);
                assert_eq!(event.strategy_id, strategy_id());
                assert_eq!(event.reason, "LIGHTER_21727: explicit cancel failed");
            }
            other => panic!("expected explicit cancel rejection, was {other:?}"),
        }

        assert_eq!(
            cache.borrow().order(&id).unwrap().status(),
            OrderStatus::Accepted
        );
        assert_eq!(client.dispatch.pending_cancel_nonce(&id), None);
        assert_eq!(client.dispatch.pending_sendtx_len(), 0);
    }

    #[tokio::test]
    async fn test_refresh_nonce_baseline_rejects_stale_response_when_delayed_tx_confirms_in_flight()
    {
        let now_ms = 1_797_485_000_000_i64;
        let (mut client, instrument, cache, _rx) = binary_option_test_client(
            LighterMarketStatus::Active,
            false,
            1_797_482_700_000,
            1_797_490_800_000,
            now_ms as u64,
            "1000.000000",
            Some(2_000),
        );

        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("BO-STALE-NONCE-1"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10.0000"))
            .price(Price::from("0.51"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        let cloid = order.client_order_id();
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();

        let plan = client.prepare_create_order_plan(&order, None).unwrap();
        let credential = client.credential.as_ref().unwrap().clone();
        let context = client.fanout_dispatch_context(&credential).unwrap();
        let mut prepared = context.sign_create_order(&plan).unwrap();
        let delayed_nonce = prepared.nonce;
        assert_eq!(delayed_nonce, TEST_NEXT_NONCE);

        let pending = PendingSendTx {
            connection_epoch: 0,
            api_key_index: prepared.api_key_index,
            nonce: delayed_nonce,
            nonce_allocation_id: 0,
            tx_hash: prepared.tx_hash.clone(),
            submitted_at: UnixNanos::from_millis(now_ms as u64),
            nonce_hold_until: Some(now_ms + DEFAULT_TX_EXPIRY_MS),
            expected_delay_ms: 2_000,
            batch_id: None,
            kind: PendingSendTxKind::Create {
                command_id: None,
                order: Box::new(order),
                client_order_index: prepared.client_order_index,
            },
        };

        let _ = client.dispatch.enqueue_pending_sendtx_with_delay(
            credential.account_index(),
            pending,
            now_ms,
            MAX_TAKER_DELAY_MS,
        );
        let _ = client.dispatch.ack_pending_sendtx_with_delay(
            Some(credential.account_index()),
            0,
            Some(&prepared.tx_hash),
            Some(now_ms + 2_000),
            UnixNanos::from_millis(now_ms as u64 + 20),
            MAX_TAKER_DELAY_MS,
        );
        prepared.send_reservation.release();

        // Suspend first /api/v1/nextNonce response so the delayed order confirms in flight
        let first_req_arrived = Arc::new(tokio::sync::Notify::new());
        let release_first_req = Arc::new(tokio::sync::Notify::new());
        let call_count = Arc::new(AtomicUsize::new(0));

        let arrived = Arc::clone(&first_req_arrived);
        let release = Arc::clone(&release_first_req);
        let calls = Arc::clone(&call_count);

        let app = Router::new().route(
            "/api/v1/nextNonce",
            get(move || {
                let arrived = Arc::clone(&arrived);
                let release = Arc::clone(&release);
                let calls = Arc::clone(&calls);
                async move {
                    let n = calls.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        arrived.notify_one();
                        release.notified().await;
                        axum::Json(serde_json::json!({
                            "code": 200,
                            "nonce": TEST_NEXT_NONCE,
                        }))
                    } else {
                        axum::Json(serde_json::json!({
                            "code": 200,
                            "nonce": TEST_NEXT_NONCE + 1,
                        }))
                    }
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
            5,
            None,
        )
        .unwrap();

        let dispatch = client.dispatch.clone();
        let http = client.http_client.clone();
        let cred = credential.clone();

        let refresh_handle = tokio::spawn(async move {
            refresh_nonce_baseline(
                &dispatch,
                &http,
                &cred,
                1,
                UnixNanos::from_millis(now_ms as u64 + 100),
            )
            .await
        });

        first_req_arrived.notified().await;

        // Delayed order confirms while /api/v1/nextNonce is still in flight
        assert!(client.dispatch.confirm_create_submission(
            &cloid,
            prepared.client_order_index,
            delayed_nonce,
        ));
        assert!(!client.dispatch.has_active_delayed_nonce_hold(
            credential.api_key_index(),
            delayed_nonce,
            now_ms,
        ));

        release_first_req.notify_one();
        let first_result = refresh_handle.await.unwrap();
        assert!(
            first_result.is_err(),
            "stale nextNonce={TEST_NEXT_NONCE} must be rejected after in-flight confirmation"
        );

        // NonceManager must NOT have been reset back to TEST_NEXT_NONCE
        let second_result = refresh_nonce_baseline(
            &client.dispatch,
            &client.http_client,
            &credential,
            1,
            UnixNanos::from_millis(now_ms as u64 + 200),
        )
        .await
        .unwrap();
        assert_eq!(second_result, TEST_NEXT_NONCE + 1);
        let next_alloc = client
            .dispatch
            .nonce_manager
            .allocate(credential.account_index(), credential.api_key_index())
            .unwrap()
            .nonce;
        assert_eq!(next_alloc, TEST_NEXT_NONCE + 1);

        server.abort();
        let _ = server.await;
    }

    #[tokio::test(start_paused = true)]
    async fn test_send_batch_ack_timeout_observes_subsequent_delay_extension() {
        let now_ms = 1_797_485_000_000_i64;
        let (client, instrument, _cache, _rx) = binary_option_test_client(
            LighterMarketStatus::Active,
            false,
            1_797_482_700_000,
            1_797_490_800_000,
            now_ms as u64,
            "1000.000000",
            Some(140),
        );
        let credential = client.credential.as_ref().unwrap();
        let context = client.fanout_dispatch_context(credential).unwrap();

        let pred_order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("BO-BATCH-PRED"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10.0000"))
            .price(Price::from("0.51"))
            .build();
        let batch_order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("BO-BATCH-ITEM"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10.0000"))
            .price(Price::from("0.52"))
            .build();

        let pred_delay = client.dispatch.enqueue_pending_sendtx_with_delay(
            TEST_ACCOUNT_INDEX_I64,
            PendingSendTx {
                connection_epoch: 0,
                api_key_index: TEST_API_KEY_INDEX,
                nonce: TEST_NEXT_NONCE,
                nonce_allocation_id: 0,
                tx_hash: "pred-tx-hash".to_string(),
                submitted_at: UnixNanos::from_millis(now_ms as u64),
                nonce_hold_until: Some(now_ms + DEFAULT_TX_EXPIRY_MS),
                expected_delay_ms: 140,
                batch_id: None,
                kind: PendingSendTxKind::Create {
                    command_id: None,
                    order: Box::new(pred_order),
                    client_order_index: 101,
                },
            },
            now_ms,
            140,
        );

        assert_eq!(pred_delay, 140);

        let batch_id = "batch:delayed-ext".to_string();

        let batch_delay = client.dispatch.enqueue_pending_sendtx_with_delay(
            TEST_ACCOUNT_INDEX_I64,
            PendingSendTx {
                connection_epoch: 0,
                api_key_index: TEST_API_KEY_INDEX,
                nonce: TEST_NEXT_NONCE + 1,
                nonce_allocation_id: 0,
                tx_hash: "batch-tx-hash".to_string(),
                submitted_at: UnixNanos::from_millis(now_ms as u64),
                nonce_hold_until: Some(now_ms + DEFAULT_TX_EXPIRY_MS),
                expected_delay_ms: 140,
                batch_id: Some(batch_id.clone()),
                kind: PendingSendTxKind::Create {
                    command_id: None,
                    order: Box::new(batch_order),
                    client_order_index: 102,
                },
            },
            now_ms,
            140,
        );

        assert_eq!(batch_delay, 140);

        let queued_delay_before = client
            .dispatch
            .pending_sendtx
            .lock()
            .iter()
            .find(|e| e.nonce == TEST_NEXT_NONCE + 1)
            .unwrap()
            .expected_delay_ms;
        assert_eq!(queued_delay_before, 140);

        let wait_ids = vec![batch_id];
        let wait_task =
            tokio::spawn(async move { context.await_batch_acks(&wait_ids, batch_delay).await });

        // Establish that await_batch_acks has entered its sleep loop before advancing the clock
        tokio::task::yield_now().await;
        assert!(!wait_task.is_finished());

        // Advance 5s into wait, then predecessor ACK extends queued batch delay to 15s from t0
        tokio::time::advance(Duration::from_secs(5)).await;
        tokio::task::yield_now().await;
        assert!(!wait_task.is_finished());

        let _ = client.dispatch.ack_pending_sendtx_with_delay(
            Some(TEST_ACCOUNT_INDEX_I64),
            0,
            Some("pred-tx-hash"),
            Some(now_ms + 15_000),
            UnixNanos::from_millis(now_ms as u64 + 5_000),
            MAX_TAKER_DELAY_MS,
        );

        let queued_delay_after = client
            .dispatch
            .pending_sendtx
            .lock()
            .iter()
            .find(|e| e.nonce == TEST_NEXT_NONCE + 1)
            .unwrap()
            .expected_delay_ms;
        assert!(
            queued_delay_after >= 15_000,
            "expected queued batch delay to be extended to >= 15_000ms, was {queued_delay_after}"
        );

        // Advance past original 10.14s deadline (to 12s): must still be waiting
        tokio::time::advance(Duration::from_secs(7)).await;
        tokio::task::yield_now().await;
        assert!(
            !wait_task.is_finished(),
            "batch ACK wait must observe predecessor delay extension past original 10.14s timeout"
        );

        // Deliver batch ACK at 12s -> completes cleanly (true = acked, not timed out)
        let _ = client
            .dispatch
            .remove_pending_sendtx_by_hash(0, "batch-tx-hash");
        tokio::time::advance(Duration::from_millis(20)).await;
        assert!(wait_task.await.unwrap());
    }
}
