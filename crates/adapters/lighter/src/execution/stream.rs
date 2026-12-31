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

use std::{
    borrow::Cow,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use ahash::{AHashMap, AHashSet};
use anyhow::Context;
use nautilus_common::{live::dst::time, messages::ExecutionReport};
use nautilus_core::{UUID4, UnixNanos, time::AtomicTime};
use nautilus_live::{ExecutionEventEmitter, task::TaskSpawner};
use nautilus_model::{
    enums::{OrderStatus, PositionSide},
    events::{OrderAccepted, OrderEventAny, OrderFilled, OrderTriggered},
    identifiers::{AccountId, ClientOrderId, InstrumentId, TradeId, TraderId, VenueOrderId},
    instruments::InstrumentAny,
    orders::TRIGGERABLE_ORDER_TYPES,
    reports::{FillReport, OrderStatusReport, PositionStatusReport},
    types::Quantity,
};
use parking_lot::Mutex;
use rust_decimal::Decimal;
use tokio_util::sync::CancellationToken;

use super::{
    LOG_TARGET, LighterExecutionClient, auth_token_rotation_channels,
    binary_options::{
        BinaryOptionExecutionState, handle_ws_bo_position_snapshot, handle_ws_bo_position_update,
        is_binary_option_instrument, is_binary_option_market, is_binary_option_order,
        is_binary_option_settlement_trade, spawn_binary_option_reconnect_refresh,
        sync_binary_option_order_collateral,
    },
    probes::{
        AckedOrderProbeContext, dispatch_deferred_order, handle_account_tx,
        handle_send_tx_ack_with_delay, handle_send_tx_batch_result,
        handle_send_tx_rejection_for_connection, order_update_is_newer, recover_modify_from_order,
        spawn_order_probe, spawn_reconnected_delayed_probes,
    },
    recovery::{
        defer_terminal, dispatch_lighter_fill, position_fills_pending, publish_child_recovery,
        record_child_order_fills, release_terminal, run_terminal_recovery, spawn_child_recoveries,
    },
    reports::{
        is_unowned_child_cancel, is_unowned_plain_child_cancel, record_settlement_if_owned,
        trade_order_version, trade_position_before,
    },
    transactions::{
        NONCE_CONNECTION_EPOCH_UNAVAILABLE, NonceRefreshRetry, refresh_nonce_baseline,
        warn_pending_sendtx_unknown,
    },
};
use crate::{
    collateral::CollateralOrderKey,
    common::{
        credential::Credential, enums::LighterOrderStatus, settlement::BinaryOptionCloseBarrier,
        symbol::MarketRegistry,
    },
    config::LighterBinaryOptionsConfig,
    http::{
        client::LighterHttpClient,
        models::{LighterOrder, LighterTrade},
    },
    signing::{auth_token::build_auth_token_for, tx::MAX_ORDER_VERSION},
    websocket::{
        client::{LighterWebSocketClient, TaskRetentionGuard},
        dispatch::{
            DeferredOrderEvents, LIGHTER_INSTRUMENT_CACHE, ObservedChildFill, OrderIdentity,
            PendingOrderAction, PendingSendTxKind, PendingTerminal, UnownedOrder,
            VenueOrderBinding, WsDispatchState, evict_terminal_mappings,
        },
        messages::{
            AccountStream, ExecutionReport as LighterExecutionReport, LighterMarketSelection,
            NautilusWsMessage, SendTxRejectionSource,
        },
        parse::{
            OpenFrameContext, ParsedOrderEvent, is_order_triggered, lighter_order_shape,
            parse_lighter_order_event, parse_lighter_order_filled, parse_lighter_trade_id,
            parse_optional_order_timestamp, parse_ws_fill_report, parse_ws_order_status_report,
            trade_venue_order_id,
        },
    },
};

impl LighterExecutionClient {
    pub(super) async fn spawn_ws_consumer(&mut self) -> anyhow::Result<()> {
        let ws_client = self.connect_execution_ws().await?;

        let pending_tasks = self
            .pending_tasks
            .spawner()
            .context("Lighter task admission is closed")?;

        let orders_cached = {
            let cache = self.core.cache();
            cache
                .orders_open_refs(
                    Some(&self.core.venue),
                    None,
                    None,
                    Some(&self.core.account_id),
                    None,
                )
                .into_iter()
                .map(|order| order.clone())
                .collect()
        };

        self.dispatch.seed_order_restorations(orders_cached);

        let nonce_refresh_retry = NonceRefreshRetry {
            http_client: self.http_client.clone(),
            dispatch: self.dispatch.clone(),
            credential: self.credential.clone(),
            submission_gate: Arc::clone(&self.nonce_submission_gate),
            ready_connection_epoch: Arc::clone(&self.nonce_ready_connection_epoch),
            scheduled_cancel_notify: Arc::clone(&self.scheduled_cancel_notify),
            ws_client: ws_client.clone(),
            cancellation_token: self.cancellation_token.clone(),
            pending_tasks: pending_tasks.clone(),
        };

        let child_context = self
            .credential
            .as_ref()
            .map(|credential| AckedOrderProbeContext {
                http_client: self.http_client.clone(),
                registry: Arc::clone(&self.registry),
                credential: credential.clone(),
                dispatch: self.dispatch.clone(),
                account_id: self.core.account_id,
                clock: self.clock,
                emitter: self.emitter.clone(),
                connection_epoch: ws_client.connection_epoch_atomic(),
                cancellation_token: self.cancellation_token.clone(),
                pending_tasks: pending_tasks.clone(),
            });

        if let Some(context) = child_context.clone() {
            self.terminal_producers_stopped = CancellationToken::new();

            self.terminal_recovery_handle.spawn(run_terminal_recovery(
                context,
                self.terminal_producers_stopped.clone(),
            ))?;
        }

        let consumer = WsStreamConsumer {
            ws_client,
            cancellation_token: self.cancellation_token.clone(),
            emitter: self.emitter.clone(),
            dispatch: self.dispatch.clone(),
            credential: self.credential.clone(),
            http_client: self.http_client.clone(),
            registry: Arc::clone(&self.registry),
            binary_option_state: self.binary_option_state.clone(),
            bo_config: self.binary_options_config().cloned(),
            close_barrier: self
                .binary_option_close_registration
                .as_ref()
                .map(|_| Arc::clone(&self.dispatch.bo_settlement)),
            auth_refresh_notify: Arc::clone(&self.auth_refresh_notify),
            nonce_submission_gate: Arc::clone(&self.nonce_submission_gate),
            nonce_ready_connection_epoch: Arc::clone(&self.nonce_ready_connection_epoch),
            scheduled_cancel_notify: Arc::clone(&self.scheduled_cancel_notify),
            pending_tasks,
            account_id: self.core.account_id,
            clock: self.clock,
            nonce_refresh_retry,
            child_context,
        };

        self.ws_stream_handle.spawn(consumer.run())?;

        if let Some(credential) = &self.credential {
            self.spawn_auth_token_refresh(credential.clone())?;
        }

        Ok(())
    }

    async fn connect_execution_ws(&mut self) -> anyhow::Result<LighterWebSocketClient> {
        // Local clone owns the handler `task_handle` until post-connect
        // setup succeeds. Transferring earlier would leave failures unable
        // to drain the task through the clone's `disconnect()`.
        let mut ws_guard = TaskRetentionGuard::new(
            self.ws_client.clone(),
            Arc::clone(&self.ws_handler_retained),
        );

        ws_guard
            .client_mut()
            .connect_with_cancellation(self.cancellation_token.clone())
            .await
            .context("failed to connect to Lighter WebSocket")?;

        // Wrapped so any failure routes through the clone's `disconnect()`
        // (which still owns the handler task); mirrors Hyperliquid's
        // `post_ws` block.
        let post_connect = async {
            ws_guard
                .client_mut()
                .wait_until_active()
                .await
                .context("Lighter WebSocket did not reach active state")?;

            if let Some(credential) = &self.credential {
                let auth_token = build_auth_token_for(credential)
                    .context("failed to mint Lighter auth token")?;
                let account_index = credential.account_index();

                ws_guard
                    .client_mut()
                    .set_execution_context(self.core.account_id, account_index)
                    .await
                    .map_err(|e| anyhow::anyhow!("failed to set Lighter execution context: {e}"))?;

                let channels = auth_token_rotation_channels(account_index);
                for channel in channels {
                    ws_guard
                        .client_mut()
                        .subscribe_account(channel.clone(), auth_token.clone())
                        .await
                        .map_err(|e| {
                            anyhow::anyhow!(
                                "failed to subscribe to Lighter account channel {channel:?}: {e}",
                            )
                        })?;
                }

                log::debug!(target: LOG_TARGET, "Subscribed to Lighter account streams: account_index={account_index}",);

                if self.binary_options_config().is_some()
                    && let Err(e) = ws_guard
                        .client_mut()
                        .subscribe_binary_option_market_stats(LighterMarketSelection::All)
                        .await
                {
                    log::warn!(
                        target: LOG_TARGET, "Failed to subscribe to Lighter bo_market_stats/all on execution stream: {e}",
                    );
                }
            } else {
                log::warn!(
                    target: LOG_TARGET, "Lighter execution client has no credentials: account streams not subscribed; \
                     typed execution reports will not flow"
                );
            }

            Ok::<(), anyhow::Error>(())
        };

        if let Err(e) = post_connect.await {
            log::warn!(target: LOG_TARGET, "Lighter post-connect setup failed, tearing down WS: {e}");
            let ws_client = ws_guard.disarm();
            let mut rollback_errors = Vec::new();
            if let Err(e) = ws_client
                .disconnect_with_task_retention(Arc::clone(&self.ws_handler_retained))
                .await
            {
                rollback_errors.push(e.to_string());
            }

            if let Err(e) = self.ws_handler_retained.finish().await {
                rollback_errors.push(e.to_string());
            }

            if rollback_errors.is_empty() {
                return Err(e);
            }

            return Err(e.context(format!(
                "Lighter post-connect rollback failed: {}",
                rollback_errors.join("; ")
            )));
        }

        let mut ws_client = ws_guard.disarm();
        self.ws_client.set_task_slot(ws_client.take_task_slot());
        Ok(ws_client)
    }
}

struct WsStreamConsumer {
    ws_client: LighterWebSocketClient,
    cancellation_token: CancellationToken,
    emitter: ExecutionEventEmitter,
    dispatch: WsDispatchState,
    credential: Option<Credential>,
    http_client: LighterHttpClient,
    registry: Arc<MarketRegistry>,
    binary_option_state: BinaryOptionExecutionState,
    bo_config: Option<LighterBinaryOptionsConfig>,
    close_barrier: Option<Arc<Mutex<BinaryOptionCloseBarrier>>>,
    auth_refresh_notify: Arc<tokio::sync::Notify>,
    nonce_submission_gate: Arc<tokio::sync::RwLock<()>>,
    nonce_ready_connection_epoch: Arc<AtomicU64>,
    scheduled_cancel_notify: Arc<tokio::sync::Notify>,
    pending_tasks: TaskSpawner,
    account_id: AccountId,
    clock: &'static AtomicTime,
    nonce_refresh_retry: NonceRefreshRetry,
    child_context: Option<AckedOrderProbeContext>,
}

impl WsStreamConsumer {
    async fn run(mut self) {
        log::debug!(target: LOG_TARGET, "Lighter execution WebSocket consumption loop started");

        loop {
            tokio::select! {
                biased;
                () = self.cancellation_token.cancelled() => {
                    log::debug!(target: LOG_TARGET, "Lighter execution consumption loop cancelled");
                    break;
                }
                msg_opt = self.ws_client.next_event() => {
                    if let Some(msg) = msg_opt {
                        self.handle_message(msg).await;
                    } else {
                        log::debug!(target: LOG_TARGET, "Lighter execution next_event returned None");
                        tokio::select! {
                            biased;
                            () = self.cancellation_token.cancelled() => {
                                log::debug!(
                                    target: LOG_TARGET, "Lighter execution consumption loop cancelled"
                                );
                                break;
                            }
                            () = time::sleep(Duration::from_secs(1)) => {}
                        }
                    }
                }
            }
        }

        log::debug!(target: LOG_TARGET, "Lighter execution WebSocket consumption loop finished");
    }

    async fn handle_message(&self, msg: NautilusWsMessage) {
        match msg {
            NautilusWsMessage::ExecutionReports(reports) => self.handle_execution_reports(reports),
            NautilusWsMessage::AccountOrdersSnapshot(orders) => {
                let account_index = self.credential.as_ref().map(Credential::account_index);
                handle_ws_account_orders_snapshot(
                    &orders,
                    &self.dispatch,
                    &self.emitter,
                    &self.registry,
                    self.account_id,
                    account_index,
                    self.clock.get_time_ns(),
                    self.child_context.as_ref(),
                );
            }
            NautilusWsMessage::AccountTx {
                connection_epoch,
                txs,
            } => {
                if let Some(context) = &self.child_context {
                    handle_account_tx(connection_epoch, &txs, context);
                }
            }
            NautilusWsMessage::PositionSnapshot {
                reports,
                skipped_market_ids,
            } => self.handle_position_snapshot(reports, &skipped_market_ids),
            NautilusWsMessage::PositionUpdate {
                reports,
                closed_market_ids,
                skipped_market_ids,
            } => self.handle_position_update(reports, &closed_market_ids, &skipped_market_ids),
            NautilusWsMessage::BinaryOptionPositionSnapshot {
                reports,
                positions,
                closed_market_ids,
                skipped_market_ids,
            } if self.bo_config.is_some() => {
                handle_ws_bo_position_snapshot(
                    reports,
                    &positions,
                    &closed_market_ids,
                    &skipped_market_ids,
                    &self.binary_option_state,
                    &self.dispatch,
                    &self.emitter,
                    &self.registry,
                    self.account_id,
                    self.clock.get_time_ns(),
                );
            }
            NautilusWsMessage::BinaryOptionPositionUpdate {
                reports,
                positions,
                closed_market_ids,
                skipped_market_ids,
            } if self.bo_config.is_some() => {
                handle_ws_bo_position_update(
                    reports,
                    &positions,
                    &closed_market_ids,
                    &skipped_market_ids,
                    &self.binary_option_state,
                    &self.dispatch,
                    &self.emitter,
                    &self.registry,
                    self.account_id,
                    self.clock.get_time_ns(),
                );
            }
            NautilusWsMessage::BinaryOptionPositionMalformed { is_snapshot }
                if self.bo_config.is_some() =>
            {
                self.dispatch.invalidate_bo_position_snapshot();
                self.dispatch
                    .bo_collateral
                    .invalidate_positions(is_snapshot);
            }
            NautilusWsMessage::BinaryOptionPositionSnapshot { .. }
            | NautilusWsMessage::BinaryOptionPositionUpdate { .. }
            | NautilusWsMessage::BinaryOptionPositionMalformed { .. } => {}
            NautilusWsMessage::AccountState(state) => {
                log::debug!(
                    target: LOG_TARGET, "Lighter AccountState: balances={} margins={}",
                    state.balances.len(),
                    state.margins.len(),
                );
                // Cache so query_account can serve a recent snapshot without a REST
                // round-trip; Lighter does not currently expose a REST account
                // endpoint that would make a fresh fetch possible.
                self.dispatch.cache_account_state((*state).clone());
                self.emitter.send_account_state(*state);
            }
            NautilusWsMessage::Reconnected { connection_epoch } => {
                self.handle_reconnected(connection_epoch).await;
            }
            message @ (NautilusWsMessage::SendTxAck { .. }
            | NautilusWsMessage::SendTxBatchResult { .. }) => {
                self.handle_send_tx_response(message);
            }
            NautilusWsMessage::SendTxRejected {
                connection_epoch,
                source,
                code,
                message,
                tx_hash,
            } => {
                self.handle_send_tx_rejected(
                    connection_epoch,
                    source,
                    code,
                    &message,
                    tx_hash.as_deref(),
                )
                .await;
            }
            NautilusWsMessage::Raw(value) => {
                log::debug!(target: LOG_TARGET, "Unhandled Lighter raw frame on execution stream: {value}");
            }
            NautilusWsMessage::AccountStreamFirstFrame(stream) => {
                // FIFO with preceding reports on the same channel: any typed reports
                // the handler emitted for this frame have already been applied by the
                // cases above, so marking here is safe to unblock `await_all`.
                self.dispatch.bo_collateral.mark_stream_synced(stream);

                match stream {
                    AccountStream::Orders => self.dispatch.account_streams_ready.mark_orders(),
                    AccountStream::Trades => self.dispatch.account_streams_ready.mark_trades(),
                    AccountStream::Positions => {
                        self.dispatch.account_streams_ready.mark_positions();
                    }
                    AccountStream::Assets => self.dispatch.account_streams_ready.mark_assets(),
                    AccountStream::UserStats => {
                        self.dispatch.account_streams_ready.mark_user_stats();
                    }
                }
            }
            NautilusWsMessage::BinaryOptionMarketStats { stats, .. } => {
                if let Some(instrument_id) = self.registry.instrument_id(stats.market_id) {
                    self.binary_option_state
                        .apply_market_stats(instrument_id, &stats);
                }
            }
            NautilusWsMessage::BinaryOptionMarketStatsSubscriptionFailed { market_id } => {
                log::warn!(
                    target: LOG_TARGET, "Lighter execution bo_market_stats subscription failed: market_id={market_id}",
                );
            }
            // Public market data variants reach the execution stream only if the user
            // shares a websocket clone with the data client (no production caller does).
            NautilusWsMessage::Trades(_)
            | NautilusWsMessage::Quote(_)
            | NautilusWsMessage::Deltas(_)
            | NautilusWsMessage::Depth(_)
            | NautilusWsMessage::Bar(_)
            | NautilusWsMessage::MarkPrice(_)
            | NautilusWsMessage::IndexPrice(_)
            | NautilusWsMessage::FundingRate(_) => {}
        }
    }

    fn handle_execution_reports(&self, reports: Vec<LighterExecutionReport>) {
        let mut order_count = 0_usize;
        let mut fill_count = 0_usize;
        let trader_id = self.emitter.trader_id();
        let account_index = self.credential.as_ref().map(Credential::account_index);

        for report in reports {
            match report {
                LighterExecutionReport::Order(order) => {
                    order_count += 1;
                    dispatch_ws_order_with_recovery(
                        &order,
                        &self.dispatch,
                        &self.emitter,
                        &self.registry,
                        self.account_id,
                        account_index,
                        self.clock.get_time_ns(),
                        self.child_context.as_ref(),
                    );
                }
                LighterExecutionReport::Fill(trade) => {
                    fill_count += 1;
                    dispatch_lighter_trade(
                        &trade,
                        &self.dispatch,
                        &self.emitter,
                        &self.registry,
                        self.account_id,
                        trader_id,
                        account_index,
                        self.clock.get_time_ns(),
                    );
                }
                LighterExecutionReport::Settlement(trade) => {
                    if record_settlement_if_owned(&self.dispatch, &trade, account_index) {
                        log::debug!(
                            target: LOG_TARGET, "Lighter binary option settlement receipt recorded: \
                             market_id={} trade_id={} price={} usd_amount={}",
                            trade.market_id,
                            trade.trade_id,
                            trade.price,
                            trade.usd_amount,
                        );
                    }
                }
            }
        }

        if let Some(context) = &self.child_context {
            spawn_child_recoveries(context);
        }

        log::debug!(
            target: LOG_TARGET, "Lighter execution batch: orders={order_count} fills={fill_count}",
        );
    }

    fn handle_position_snapshot(
        &self,
        reports: Vec<PositionStatusReport>,
        skipped_market_ids: &[i64],
    ) {
        // Replace even when empty, but keep rows the handler could not parse or map.
        for report in &reports {
            if let Some(idx) = self.registry.market_index(&report.instrument_id) {
                self.dispatch.note_active_market(idx);
            }
        }

        let position_count = reports.len();
        let retained_positions: Vec<InstrumentId> = skipped_market_ids
            .iter()
            .filter_map(|market_id| self.registry.instrument_id(*market_id))
            .collect();
        let removed = self.dispatch.replace_position_snapshot(
            &reports,
            &retained_positions,
            skipped_market_ids,
        );
        log::debug!(
            target: LOG_TARGET, "Lighter position snapshot: positions={position_count}, skipped_markets={}, removed={}",
            skipped_market_ids.len(),
            removed.len(),
        );
        emit_lighter_position_reports(
            reports,
            removed,
            &self.emitter,
            self.account_id,
            self.clock.get_time_ns(),
        );
    }

    fn handle_position_update(
        &self,
        reports: Vec<PositionStatusReport>,
        closed_market_ids: &[i64],
        skipped_market_ids: &[i64],
    ) {
        let mut covered_market_ids = closed_market_ids.to_vec();

        for report in &reports {
            if let Some(market_id) = self.registry.market_index(&report.instrument_id) {
                self.dispatch.note_active_market(market_id);
                covered_market_ids.push(market_id);
            }
        }

        let position_count = reports.len();
        let closed_positions: Vec<InstrumentId> = closed_market_ids
            .iter()
            .filter_map(|market_id| self.registry.instrument_id(*market_id))
            .collect();
        let removed = self.dispatch.apply_position_update(
            &reports,
            &closed_positions,
            &covered_market_ids,
            skipped_market_ids,
        );
        log::debug!(
            target: LOG_TARGET, "Lighter position update: positions={position_count}, closed_markets={}, skipped_markets={}, removed={}",
            closed_market_ids.len(),
            skipped_market_ids.len(),
            removed.len(),
        );
        emit_lighter_position_reports(
            reports,
            removed,
            &self.emitter,
            self.account_id,
            self.clock.get_time_ns(),
        );
    }

    async fn handle_reconnected(&self, connection_epoch: u64) {
        if let Some(barrier) = &self.close_barrier {
            barrier.lock().invalidate_authorizations();
        }

        self.dispatch.terminals_recover.notify_one();
        self.dispatch.invalidate_position_snapshot();
        self.dispatch.bo_collateral.reset_for_reconnect();
        self.dispatch.stop_cancel_probes_before(connection_epoch);
        self.nonce_ready_connection_epoch
            .store(NONCE_CONNECTION_EPOCH_UNAVAILABLE, Ordering::Release);
        // Subscriptions are restored by `LighterWebSocketClient`'s reconnect logic;
        // the execution context is preserved by the handler across reconnects.
        // Refresh the nonce baseline since the venue's expected next nonce may
        // have advanced while we were disconnected.
        log::debug!(target: LOG_TARGET, "Lighter WebSocket reconnected (execution stream)");
        self.auth_refresh_notify.notify_one();

        // No cache touch here: the next venue `account_all_positions` snapshot is
        // authoritative and drives the diff. A synthetic flat from the lifecycle
        // would produce a false close+reopen on a healthy flap. Until that snapshot
        // restores coverage, position reports fail and mass status omits the
        // retained perpetual rows.
        let refresh_guard = self.nonce_submission_gate.write().await;
        let disconnected_epoch = connection_epoch.saturating_sub(1);
        let stale: Vec<_> = self
            .dispatch
            .pending_sendtx
            .lock()
            .iter()
            .filter(|pending| pending.connection_epoch == disconnected_epoch)
            .cloned()
            .collect();
        warn_pending_sendtx_unknown(&stale, "reconnect");

        if let Some(context) = &self.child_context {
            for pending in &stale {
                if matches!(pending.kind, PendingSendTxKind::Create { .. }) {
                    spawn_order_probe(pending, context.clone(), true);
                }
            }

            self.dispatch.retain_unanswered_creates(stale);
            spawn_reconnected_delayed_probes(
                &self.dispatch,
                disconnected_epoch,
                self.clock.get_time_ns(),
                context,
            );
        }

        spawn_binary_option_reconnect_refresh(
            self.bo_config.as_ref(),
            &self.http_client,
            &self.registry,
            &self.ws_client,
            &self.binary_option_state,
            self.clock,
            &self.pending_tasks,
        );

        if let Some(credential) = &self.credential {
            self.refresh_nonce_or_retry(
                credential,
                connection_epoch,
                refresh_guard,
                true,
                "Refreshed Lighter nonce after reconnect",
                "Failed to refresh Lighter nonce after reconnect",
            )
            .await;
        }
    }

    fn handle_send_tx_response(&self, message: NautilusWsMessage) {
        let account_index = self.credential.as_ref().map(Credential::account_index);
        let now = self.clock.get_time_ns();

        let acked = match message {
            NautilusWsMessage::SendTxAck {
                connection_epoch,
                tx_hash,
                code,
                metadata,
            } => handle_send_tx_ack_with_delay(
                &self.dispatch,
                account_index,
                connection_epoch,
                code,
                tx_hash.as_deref(),
                metadata.predicted_execution_time_ms,
                now,
            )
            .into_iter()
            .collect::<Vec<_>>(),
            NautilusWsMessage::SendTxBatchResult {
                connection_epoch,
                id,
                code,
                message,
                tx_hashes,
                metadata,
            } => {
                let (acked, resync) = handle_send_tx_batch_result(
                    &self.dispatch,
                    &self.emitter,
                    account_index,
                    connection_epoch,
                    now,
                    &id,
                    code,
                    &message,
                    &tx_hashes,
                    metadata.predicted_execution_time_ms,
                );

                if resync
                    && self.ws_client.connection_epoch() == connection_epoch
                    && self
                        .nonce_ready_connection_epoch
                        .swap(NONCE_CONNECTION_EPOCH_UNAVAILABLE, Ordering::AcqRel)
                        == connection_epoch
                {
                    self.nonce_refresh_retry.clone().spawn(connection_epoch);
                }

                acked
            }
            _ => unreachable!("matched transaction response"),
        };

        let Some(context) = &self.child_context else {
            return;
        };

        for pending in acked {
            if matches!(pending.kind, PendingSendTxKind::Modify { .. }) {
                continue;
            }

            spawn_order_probe(
                &pending,
                context.clone(),
                pending.nonce_hold_until.is_none()
                    && matches!(pending.kind, PendingSendTxKind::Create { .. }),
            );
        }
    }

    async fn handle_send_tx_rejected(
        &self,
        connection_epoch: u64,
        source: SendTxRejectionSource,
        code: Option<i64>,
        message: &str,
        tx_hash: Option<&str>,
    ) {
        let account_index = self.credential.as_ref().map(Credential::account_index);
        let needs_nonce_resync = handle_send_tx_rejection_for_connection(
            &self.dispatch,
            &self.emitter,
            account_index,
            connection_epoch,
            self.clock.get_time_ns(),
            source,
            code,
            message,
            tx_hash,
        );

        // Invalid nonce means the sequential stream is wedged on a burned nonce;
        // only a hard refresh moves allocation back down.
        let Some(credential) = self.credential.as_ref().filter(|_| needs_nonce_resync) else {
            return;
        };

        if self.ws_client.connection_epoch() != connection_epoch {
            log::warn!(
                target: LOG_TARGET, "Skipping stale Lighter nonce rejection from connection epoch {connection_epoch}",
            );
            return;
        }

        if self
            .nonce_ready_connection_epoch
            .swap(NONCE_CONNECTION_EPOCH_UNAVAILABLE, Ordering::AcqRel)
            != connection_epoch
        {
            return;
        }

        let refresh_guard = self.nonce_submission_gate.write().await;
        self.refresh_nonce_or_retry(
            credential,
            connection_epoch,
            refresh_guard,
            false,
            "Hard-refreshed Lighter nonce after invalid-nonce rejection",
            "Failed to refresh Lighter nonce after invalid-nonce rejection",
        )
        .await;
    }

    async fn refresh_nonce_or_retry(
        &self,
        credential: &Credential,
        connection_epoch: u64,
        refresh_guard: tokio::sync::RwLockWriteGuard<'_, ()>,
        notify_scheduled_cancel: bool,
        success_label: &str,
        failure_label: &str,
    ) {
        match refresh_nonce_baseline(
            &self.dispatch,
            &self.http_client,
            credential,
            connection_epoch,
            self.clock.get_time_ns(),
        )
        .await
        {
            Ok(next_nonce) => {
                self.nonce_ready_connection_epoch
                    .store(connection_epoch, Ordering::Release);
                drop(refresh_guard);

                if notify_scheduled_cancel {
                    self.scheduled_cancel_notify.notify_one();
                }

                log::debug!(
                    target: LOG_TARGET, "{success_label}: account_index={}, next_nonce={next_nonce}",
                    credential.account_index(),
                );
            }
            Err(e) => {
                log::warn!(target: LOG_TARGET, "{failure_label}: {e}");

                self.nonce_refresh_retry.clone().spawn(connection_epoch);
            }
        }
    }
}

pub(super) fn emit_lighter_position_reports(
    reports: Vec<PositionStatusReport>,
    removed: Vec<InstrumentId>,
    emitter: &ExecutionEventEmitter,
    account_id: AccountId,
    now: UnixNanos,
) {
    for report in reports {
        log::debug!(
            target: LOG_TARGET, "Lighter PositionStatusReport: instrument={} side={:?} qty={}",
            report.instrument_id,
            report.position_side,
            report.quantity,
        );
        emitter.send_position_report(report);
    }

    // Emit Flat so the engine observes positions the venue reports as closed
    for instrument_id in removed {
        let flat = PositionStatusReport::new(
            account_id,
            instrument_id,
            PositionSide::Flat,
            Quantity::zero(0),
            now,
            now,
            Some(UUID4::new()),
            None,
            None,
        );

        emitter.send_position_report(flat);
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "snapshot dispatch threads emitter, registry, account identity, and optional probe context"
)]
fn handle_ws_account_orders_snapshot(
    orders: &[LighterOrder],
    dispatch: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    registry: &Arc<MarketRegistry>,
    account_id: AccountId,
    account_index: Option<i64>,
    now: UnixNanos,
    child_context: Option<&AckedOrderProbeContext>,
) {
    let mut present_bo_keys = AHashSet::new();
    let mut present_bo_venue_ids = AHashSet::new();

    for order in orders {
        dispatch_ws_order_with_recovery(
            order,
            dispatch,
            emitter,
            registry,
            account_id,
            account_index,
            now,
            child_context,
        );

        if !order.status.is_terminal()
            && order.remaining_base_amount > Decimal::ZERO
            && (is_binary_option_order(order)
                || is_binary_option_market(registry, order.market_index))
        {
            let venue_order_id = VenueOrderId::new(order.order_id.as_str());
            present_bo_venue_ids.insert(venue_order_id);

            if let Some(cloid) =
                dispatch.resolve_live_order_cloid(order.client_order_id.as_str(), venue_order_id)
            {
                present_bo_keys.insert(CollateralOrderKey::Local(cloid));
            } else {
                present_bo_keys.insert(CollateralOrderKey::External(venue_order_id));
            }
        }
    }

    dispatch
        .bo_collateral
        .reconcile_open_orders_snapshot(&present_bo_keys, &present_bo_venue_ids);

    if let Some(context) = child_context {
        spawn_child_recoveries(context);
    }

    log::debug!(target: LOG_TARGET, "Lighter account orders snapshot: orders={}", orders.len());
}

#[expect(
    clippy::too_many_arguments,
    reason = "shared WS order dispatch threads emitter, registry, and optional probe context"
)]
fn dispatch_ws_order_with_recovery(
    order: &LighterOrder,
    dispatch: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    registry: &Arc<MarketRegistry>,
    account_id: AccountId,
    account_index: Option<i64>,
    ts_init: UnixNanos,
    child_context: Option<&AckedOrderProbeContext>,
) {
    dispatch_lighter_order(
        order,
        dispatch,
        emitter,
        registry,
        account_id,
        account_index,
        ts_init,
    );

    if let Some(context) = child_context {
        record_child_order_fills(dispatch, registry, &context.credential, order);
        recover_modify_from_order(order, context);
    }
}

/// Route a venue `account_orders` payload through the tracked-event path
/// when the cloid is known, otherwise fall back to the existing
/// [`OrderStatusReport`] flow used for externally-managed orders.
pub(super) fn dispatch_lighter_order(
    order: &LighterOrder,
    dispatch: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    registry: &Arc<MarketRegistry>,
    account_id: AccountId,
    account_index: Option<i64>,
    ts_init: UnixNanos,
) {
    if order.status == LighterOrderStatus::Unknown {
        log::warn!(
            target: LOG_TARGET, "Lighter order frame skipped: unknown order status, order_id={}, market_index={}",
            order.order_id,
            order.market_index,
        );
        return;
    }

    let mut events = dispatch.order_events.lock();

    let Some((instrument_id, instrument)) = resolve_order_instrument(order, dispatch, registry)
    else {
        return;
    };

    let venue_order_id = VenueOrderId::new(order.order_id.as_str());
    if !dispatch.restore_cached_order(venue_order_id, order.client_order_index, instrument_id) {
        return;
    }

    let resolved_cloid =
        dispatch.resolve_live_order_cloid(order.client_order_id.as_str(), venue_order_id);

    let identity = resolved_cloid.and_then(|cid| {
        dispatch
            .order_identities
            .get(&cid)
            .map(|entry| (cid, entry.value().clone()))
    });

    let Some((cloid, identity)) = identity else {
        dispatch_unowned_order(
            order,
            &instrument,
            resolved_cloid.is_some(),
            dispatch,
            emitter,
            registry,
            account_id,
            ts_init,
        );
        return;
    };

    if identity.instrument_id != instrument_id {
        return;
    }

    let stale_working = is_stale_order_version(order, &identity, venue_order_id, account_index)
        && order.status.is_working();

    if !stale_working && !(order.status.is_terminal() && dispatch.has_pending_modify(&cloid)) {
        sync_binary_option_order_collateral(
            order,
            Some(cloid),
            Some(&instrument),
            dispatch,
            registry,
        );
    }

    if defer_owned_order(order, &identity, cloid, &mut events, dispatch, emitter) {
        return;
    }

    if stale_working {
        if dispatch.pending_order_action(&cloid) != Some(PendingOrderAction::Cancel) {
            dispatch_deferred_order(cloid, order, dispatch, emitter);
        }

        return;
    }

    dispatch_owned_order(
        order,
        &instrument,
        &identity,
        cloid,
        venue_order_id,
        dispatch,
        emitter,
        account_id,
        emitter.trader_id(),
        ts_init,
    );
}

fn resolve_order_instrument(
    order: &LighterOrder,
    dispatch: &WsDispatchState,
    registry: &Arc<MarketRegistry>,
) -> Option<(InstrumentId, InstrumentAny)> {
    let Some(instrument_id) = registry.instrument_id(order.market_index) else {
        if is_binary_option_order(order) {
            sync_binary_option_order_collateral(order, None, None, dispatch, registry);
        }

        log::debug!(
            target: LOG_TARGET, "Lighter order frame dropped: no instrument for market_index={}",
            order.market_index,
        );
        return None;
    };

    dispatch.note_active_market(order.market_index);

    let Some(instrument) = LIGHTER_INSTRUMENT_CACHE
        .get(&instrument_id)
        .map(|entry| entry.value().clone())
    else {
        if is_binary_option_order(order) {
            sync_binary_option_order_collateral(order, None, None, dispatch, registry);
        }

        log::debug!(target: LOG_TARGET, "Lighter order frame dropped: instrument {instrument_id} not in cache",);
        return None;
    };

    Some((instrument_id, instrument))
}

fn is_stale_order_version(
    order: &LighterOrder,
    identity: &OrderIdentity,
    venue_order_id: VenueOrderId,
    account_index: Option<i64>,
) -> bool {
    order.order_version.is_some_and(|version| {
        Some(order.owner_account_index) == account_index
            && (identity.client_order_index == order.client_order_index
                || identity.child_fill_baseline().is_some())
            && identity
                .record_order_version(venue_order_id, Some(version))
                .is_some_and(|previous| version < previous)
    })
}

fn defer_owned_order(
    order: &LighterOrder,
    identity: &OrderIdentity,
    cloid: ClientOrderId,
    events: &mut AHashMap<ClientOrderId, DeferredOrderEvents>,
    dispatch: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
) -> bool {
    let mut terminals = dispatch.terminals_pending.lock();
    if let Some(terminal) = terminals
        .get_mut(&cloid)
        .filter(|terminal| terminal.requires_complete_fills())
    {
        if refresh_held_terminal(terminal, order) {
            terminal.retry_at = time::Instant::now();
            terminal.attempts = 0;
            drop(terminals);
            release_terminal(cloid, false, dispatch, emitter, events);
        }

        return true;
    }

    drop(terminals);

    let child = identity.child_fill_baseline().is_some() && !identity.has_inferred_fills();

    if dispatch.has_pending_modify(&cloid) {
        let deferred = events.entry(cloid).or_default();
        if child {
            deferred
                .record_child_recovery_fills(ObservedChildFill::Order(order.filled_base_amount));
        }

        let requested_version = dispatch.pending_modify_order_version(&cloid);
        store_pending_modify_order(deferred, order, requested_version);
        return true;
    }

    if child {
        if identity.has_child_publication() {
            return true;
        }

        let deferred = events.entry(cloid).or_default();

        let had_terminal = deferred
            .order
            .as_ref()
            .is_some_and(|prior| prior.status.is_terminal());

        deferred.record_child_recovery_fills(ObservedChildFill::Order(order.filled_base_amount));
        deferred.store_order(order);
        let terminal = order.status.is_terminal();
        if terminal || had_terminal {
            publish_child_recovery(cloid, events, dispatch, emitter);
            return true;
        }
    }

    if position_fills_pending(identity, events, dispatch) && order.status.is_terminal() {
        events.entry(cloid).or_default().store_order(order);
        return true;
    }

    false
}

pub(super) fn store_pending_modify_order(
    deferred: &mut DeferredOrderEvents,
    order: &LighterOrder,
    requested_version: Option<u64>,
) {
    if let Some(prior) = deferred.order.as_ref() {
        if working_supersedes_order(prior, order, requested_version) {
            return;
        }

        if working_supersedes_order(order, prior, requested_version)
            || terminal_fill_total_increases(order, prior)
        {
            deferred.order = None;
        }
    }

    deferred.store_order(order);
}

fn working_supersedes_order(
    working: &LighterOrder,
    prior: &LighterOrder,
    requested_version: Option<u64>,
) -> bool {
    if working.filled_base_amount < prior.filled_base_amount || !same_order_identity(working, prior)
    {
        return false;
    }

    if let Some(requested) = requested_version
        && working.status.is_working()
        && prior.status.is_working()
    {
        let rank = |version| match version {
            Some(version) if (requested..=MAX_ORDER_VERSION).contains(&version) => {
                (true, Some(version))
            }
            None => (true, None),
            Some(_) => (false, None),
        };

        let order = rank(working.order_version).cmp(&rank(prior.order_version));
        if !order.is_eq() {
            return order.is_gt();
        }
    }

    working.status == LighterOrderStatus::Open
        && parse_optional_order_timestamp(working.updated_at)
            .is_ok_and(|ts_event| order_update_is_newer(ts_event, prior.updated_at))
}

fn same_order_identity(order: &LighterOrder, prior: &LighterOrder) -> bool {
    order.order_id == prior.order_id
        && order.order_index == prior.order_index
        && order.owner_account_index == prior.owner_account_index
        && order.market_index == prior.market_index
}

pub(super) fn refresh_held_terminal(terminal: &mut PendingTerminal, order: &LighterOrder) -> bool {
    if !terminal.requires_complete_fills() || !terminal_fill_total_increases(order, &terminal.order)
    {
        return false;
    }

    terminal.order.clone_from(order);
    true
}

fn terminal_fill_total_increases(order: &LighterOrder, prior: &LighterOrder) -> bool {
    order.status.is_terminal()
        && prior.status.is_terminal()
        && order.filled_base_amount > prior.filled_base_amount
        && same_order_identity(order, prior)
}

pub(super) fn refresh_swept_terminal(dispatch: &WsDispatchState, order: &LighterOrder) {
    if !order.status.is_terminal() || order.filled_base_amount <= Decimal::ZERO {
        return;
    }

    let Some(cloid) = dispatch
        .cloid_map
        .get(&order.client_order_index)
        .map(|entry| *entry.value())
    else {
        return;
    };

    let _events = dispatch.order_events.lock();

    if let Some(terminal) = dispatch.terminals_pending.lock().get_mut(&cloid) {
        refresh_held_terminal(terminal, order);
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal dispatch sink threading order, instrument, retired-replay flag, and registries"
)]
fn dispatch_unowned_order(
    order: &LighterOrder,
    instrument: &InstrumentAny,
    is_retired_local: bool,
    dispatch: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    registry: &Arc<MarketRegistry>,
    account_id: AccountId,
    ts_init: UnixNanos,
) {
    let report = match parse_ws_order_status_report(order, instrument, account_id, ts_init) {
        Ok(report) => report,
        Err(e) => {
            log::error!(
                target: LOG_TARGET, "Failed to parse Lighter order status report: error={e}, order_id={}",
                order.order_id,
            );
            return;
        }
    };

    if let Some(report) = prepare_unowned_order_report(order, report, dispatch) {
        log::debug!(
            target: LOG_TARGET, "Lighter OrderStatusReport: voi={} status={:?} cloid={:?}",
            report.venue_order_id,
            report.order_status,
            report.client_order_id,
        );

        if publish_unowned_status(report, dispatch, emitter) && !is_retired_local {
            sync_binary_option_order_collateral(order, None, Some(instrument), dispatch, registry);
        }
    }
}

fn prepare_unowned_order_report(
    order: &LighterOrder,
    report: OrderStatusReport,
    dispatch: &WsDispatchState,
) -> Option<OrderStatusReport> {
    let report = dispatch.apply_order_contingencies(order, report);
    let mut report = dispatch.translate_order_cloid(report);
    let (mut cloid, mut binding) = unowned_report_binding(&report, dispatch);

    let unowned_plain_cancel = is_unowned_plain_child_cancel(&report, || {
        if matches!(binding, UnownedOrderBinding::Confirmed(Some(_))) {
            return true;
        }

        let Some(local_cloid) =
            dispatch.resolve_local_order_binding(order.client_order_index, report.venue_order_id)
        else {
            return false;
        };

        cloid = Some(local_cloid);
        binding = unowned_order_binding(dispatch, local_cloid, report.venue_order_id);
        matches!(binding, UnownedOrderBinding::Confirmed(_))
    });

    if matches!(binding, UnownedOrderBinding::Confirmed(_)) {
        report.client_order_id = cloid;
        report = dispatch.preserve_pending_order_status(report);
    }

    let unowned_cancel = unowned_plain_cancel
        || is_unowned_child_cancel(dispatch, order.client_order_index, &report);

    if matches!(&binding, UnownedOrderBinding::Confirmed(Some(identity))
        if !identity.report_fills_covered(&report, &[]) || identity.has_publication())
    {
        return None;
    }

    if matches!(binding, UnownedOrderBinding::Conflicting) {
        report.client_order_id = None;
    }

    if report.order_status.is_closed() {
        evict_terminal_mappings(&report, &dispatch.venue_id_map);
    } else if let Some(cloid) = report.client_order_id {
        dispatch
            .venue_id_map
            .entry(cloid)
            .or_insert(VenueOrderBinding::Observed(report.venue_order_id));
    }

    (!unowned_cancel).then_some(report)
}

fn unowned_report_binding(
    report: &OrderStatusReport,
    dispatch: &WsDispatchState,
) -> (Option<ClientOrderId>, UnownedOrderBinding) {
    let venue_order_id = report.venue_order_id;
    let fallback = ClientOrderId::new(venue_order_id.as_str());
    let mut cloid = report.client_order_id;
    if cloid.is_none_or(|cloid| cloid == fallback) {
        cloid = dispatch
            .pending_order_cloid_for_venue(venue_order_id)
            .or(cloid)
            .or_else(|| report.order_status.is_closed().then_some(fallback));
    }

    let binding = cloid.map_or(UnownedOrderBinding::Unbound, |cloid| {
        unowned_order_binding(dispatch, cloid, venue_order_id)
    });

    (cloid, binding)
}

enum UnownedOrderBinding {
    Confirmed(Option<OrderIdentity>),
    Unbound,
    Conflicting,
}

fn unowned_order_binding(
    dispatch: &WsDispatchState,
    cloid: ClientOrderId,
    venue_order_id: VenueOrderId,
) -> UnownedOrderBinding {
    let identity = dispatch.order_identity(&cloid);
    let bound_venue_id = match &identity {
        Some(identity) => identity.venue_order_id(),
        None => dispatch
            .seeded_order_venue_id(cloid)
            .or_else(|| dispatch.lookup_venue_order_id(&cloid)),
    };

    if bound_venue_id == Some(venue_order_id) {
        UnownedOrderBinding::Confirmed(identity)
    } else if identity.is_some()
        || bound_venue_id.is_some()
        || dispatch.pending_order_action(&cloid).is_some()
    {
        UnownedOrderBinding::Conflicting
    } else {
        UnownedOrderBinding::Unbound
    }
}

fn publish_unowned_status(
    report: OrderStatusReport,
    dispatch: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
) -> bool {
    let key = (
        report.venue_order_id,
        report.instrument_id,
        report.order_side,
    );

    let mut orders = dispatch.unowned_orders.lock();
    if !orders.contains_key(&key) {
        orders.insert(key, UnownedOrder::default());
    }

    let state = orders.get_mut(&key).expect("unowned order state exists");
    if let Some(pending) = &state.pending_status
        && pending.ts_last > report.ts_last
    {
        return false;
    }

    if report.filled_qty.as_decimal() <= state.native_qty.max(state.booked_qty) {
        state.pending_status = None;
        emitter.send_order_status_report(report);
    } else {
        state.pending_status = Some(Arc::new(report));
        dispatch.startup_evidence_changed.notify_waiters();
    }

    true
}

pub(super) fn retain_order_shape(report: &mut OrderStatusReport) {
    report.order_status = OrderStatus::Accepted;
    report.filled_qty = Quantity::zero(report.filled_qty.precision);
    report.avg_px = None;
}

pub(super) fn revalidate_unowned_report_cloid(
    report: &mut Arc<OrderStatusReport>,
    dispatch: &WsDispatchState,
) {
    if let Some(cloid) = report.client_order_id
        && matches!(
            unowned_order_binding(dispatch, cloid, report.venue_order_id),
            UnownedOrderBinding::Conflicting,
        )
    {
        Arc::make_mut(report).client_order_id = None;
    }
}

pub(super) fn publish_unowned_fill(
    fill: &FillReport,
    position_before: Option<Decimal>,
    dispatch: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
) -> anyhow::Result<()> {
    if dispatch.trade_source(fill.trade_id).is_some() {
        return Ok(());
    }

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
    let native_qty = state.native_qty + fill.last_qty.as_decimal();
    let mut routed = None;

    let event = if let Some(pending) = &mut state.pending_status {
        revalidate_unowned_report_cloid(pending, dispatch);

        let covered = native_qty.max(state.booked_qty) >= pending.filled_qty.as_decimal();
        let mut status = Box::new(pending.as_ref().clone());

        if !covered {
            // A status with missing trade evidence can only supply the external order shape
            retain_order_shape(&mut status);
        }

        routed = Some(covered);
        ExecutionReport::OrderWithFills(status, vec![fill.clone()])
    } else {
        ExecutionReport::Fill(Box::new(fill.clone()))
    };

    if is_binary_option_instrument(fill.instrument_id) {
        dispatch
            .bo_settlement
            .lock()
            .invalidate_authorization(fill.instrument_id);
    }

    emitter.try_send_execution_report(event)?;
    let paired_status = state.pending_status.clone();
    dispatch.mark_unowned_trade_seen(fill, paired_status, position_before);
    state.native_qty = native_qty;
    if routed == Some(true) {
        state.pending_status = None;
    }

    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "tracked order publication uses the same identity and emitter context as stream dispatch"
)]
pub(super) fn dispatch_owned_order(
    order: &crate::http::models::LighterOrder,
    instrument: &InstrumentAny,
    identity: &OrderIdentity,
    cloid: ClientOrderId,
    venue_order_id: VenueOrderId,
    dispatch: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    account_id: AccountId,
    trader_id: TraderId,
    ts_init: UnixNanos,
) {
    dispatch
        .venue_id_map
        .insert(cloid, VenueOrderBinding::Local(venue_order_id));

    // Pre-compute the parser's Open-frame context: accepted gate,
    // triggered gate, and shape diff against the stored snapshot.
    // The dispatcher owns the dispatch-state mutation and the parser
    // stays pure.
    let is_live_status = order.status.is_working();
    let pending_action = dispatch.pending_order_action(&cloid);

    if is_live_status
        && pending_action == Some(PendingOrderAction::Cancel)
        && dispatch.accepted_was_emitted(&cloid)
    {
        log::debug!(
            target: LOG_TARGET, "Deferring Lighter {:?} frame while cancel is pending for {cloid}",
            order.status,
        );
        return;
    }

    let current_shape = match lighter_order_shape(order, instrument, identity.order_type) {
        Ok(shape) => shape,
        Err(e) => {
            log::error!(
                target: LOG_TARGET, "Failed to compute Lighter order shape: error={e}, voi={venue_order_id}, cloid={cloid}",
            );
            return;
        }
    };

    let prior_shape = dispatch.snapshot_for(&cloid);
    identity.record_reduction(order.initial_base_amount - current_shape.quantity.as_decimal());

    let shape_changed = prior_shape.map_or_else(
        || current_shape.quantity.as_decimal() < order.initial_base_amount,
        |previous| {
            identity.normalize_shape(previous) != identity.normalize_shape(current_shape.clone())
        },
    );

    if shape_changed
        && !dispatch.accepted_was_emitted(&cloid)
        && (is_live_status || order.status == crate::common::enums::LighterOrderStatus::Filled)
    {
        ensure_accepted_emitted(
            cloid,
            venue_order_id,
            identity,
            account_id,
            trader_id,
            emitter,
            dispatch,
            ts_init,
        );
    }

    let fresh_trigger = is_order_triggered(order)
        && TRIGGERABLE_ORDER_TYPES.contains(&identity.order_type)
        && !dispatch.triggered_was_emitted(&cloid);

    if pending_action == Some(PendingOrderAction::Modify) && fresh_trigger && !shape_changed {
        log::debug!(target: LOG_TARGET, "Deferring Lighter trigger while modify confirmation is pending for {cloid}",);
        return;
    }

    let open_ctx = OpenFrameContext {
        accepted_already_emitted: dispatch.accepted_was_emitted(&cloid),
        triggered_already_emitted: dispatch.triggered_was_emitted(&cloid),
        shape_changed,
    };

    let event_opt = match parse_lighter_order_event(
        order, instrument, identity, cloid, account_id, trader_id, open_ctx, ts_init,
    ) {
        Ok(event) => event,
        Err(e) => {
            log::error!(
                target: LOG_TARGET, "Failed to parse Lighter order event: error={e}, voi={venue_order_id}, cloid={cloid}"
            );
            return;
        }
    };

    dispatch.store_snapshot(cloid, current_shape);
    if order.status == LighterOrderStatus::Filled {
        dispatch.retire_order_identity(&cloid);
    }

    if let Some(event) = event_opt {
        let Some(event) = defer_terminal(order, event, identity, cloid, dispatch) else {
            return;
        };

        dispatch_tracked_order_event(
            event,
            cloid,
            venue_order_id,
            identity,
            account_id,
            trader_id,
            emitter,
            dispatch,
            ts_init,
        );
    }
}

/// Route a venue `account_trades` payload through the tracked-event path
/// when the cloid is known, otherwise fall back to the existing
/// [`FillReport`] flow. Drops duplicate fill frames keyed by `trade_id`.
#[expect(
    clippy::too_many_arguments,
    reason = "consumption-loop dispatch threads identity and emitter context"
)]
pub(super) fn dispatch_lighter_trade(
    trade: &crate::http::models::LighterTrade,
    dispatch: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    registry: &Arc<MarketRegistry>,
    account_id: AccountId,
    trader_id: TraderId,
    account_index: Option<i64>,
    ts_init: UnixNanos,
) {
    // Binary option settlement rows have zero order IDs and are not order fills.
    if is_binary_option_settlement_trade(registry, trade) {
        record_settlement_if_owned(dispatch, trade, account_index);
        return;
    }

    let mut events = dispatch.order_events.lock();

    let Some(account_index) = account_index else {
        log::debug!(target: LOG_TARGET, "Lighter trade frame dropped: no credential / account_index available",);
        return;
    };

    let Some(instrument_id) = registry.instrument_id(trade.market_id) else {
        log::debug!(
            target: LOG_TARGET, "Lighter trade frame dropped: no instrument for market_id={}",
            trade.market_id,
        );
        return;
    };

    dispatch.note_active_market(trade.market_id);

    let Some(instrument) = LIGHTER_INSTRUMENT_CACHE
        .get(&instrument_id)
        .map(|instrument| instrument.value().clone())
    else {
        log::debug!(target: LOG_TARGET, "Lighter trade frame dropped: instrument {instrument_id} not in cache",);
        return;
    };

    let user_is_bidder = trade.bid_account_id == account_index;
    let user_is_asker = trade.ask_account_id == account_index;
    if !user_is_bidder && !user_is_asker {
        // Defensive: the handler already filters foreign trades, so this
        // branch is rare in practice. Drop silently.
        return;
    }

    // Dedupe before dispatch so a duplicate frame on reconnect does not
    // double-book on either the tracked or untracked path.
    let trade_id = match parse_lighter_trade_id(trade) {
        Ok(id) => id,
        Err(e) => {
            log::error!(target: LOG_TARGET, "Lighter trade has invalid trade_id: {e}");
            return;
        }
    };

    let (raw_client_id, client_order_index) = trade_client_id(trade, user_is_bidder);

    let venue_order_id = trade_venue_order_id(trade, user_is_bidder);
    if !dispatch.restore_cached_order(venue_order_id, client_order_index, instrument_id) {
        return;
    }

    let resolved_cloid = dispatch.resolve_live_trade_cloid(raw_client_id.as_ref(), venue_order_id);

    let identity = resolved_cloid.and_then(|cid| {
        dispatch
            .order_identity(&cid)
            .map(|identity| (cid, identity))
    });

    let Some((cloid, identity)) = identity else {
        match parse_ws_fill_report(trade, account_index, &instrument, account_id, ts_init) {
            Ok(Some(mut report)) => {
                report = dispatch.translate_fill_cloid(report);
                log::debug!(
                    target: LOG_TARGET, "Lighter FillReport: voi={} qty={} px={} liq={:?} cloid={:?}",
                    report.venue_order_id,
                    report.last_qty,
                    report.last_px,
                    report.liquidity_side,
                    report.client_order_id,
                );

                let position_before = trade_position_before(trade, user_is_bidder);
                if let Err(e) = publish_unowned_fill(&report, position_before, dispatch, emitter) {
                    log::warn!(target: LOG_TARGET, "{e}");
                }
            }
            Ok(None) => {}
            Err(e) => {
                log::error!(target: LOG_TARGET, "Failed to parse Lighter fill report: error={e}, trade_id={trade_id}",);
            }
        }

        return;
    };

    if identity.instrument_id != instrument_id {
        return;
    }

    dispatch_owned_trade(
        trade,
        &instrument,
        &identity,
        cloid,
        venue_order_id,
        &mut events,
        dispatch,
        emitter,
        account_id,
        trader_id,
        account_index,
        trade_id,
        ts_init,
        false,
    );
}

fn trade_client_id(trade: &LighterTrade, user_is_bidder: bool) -> (Cow<'_, str>, i64) {
    let (raw, numeric) = if user_is_bidder {
        (trade.bid_client_id_str.as_deref(), trade.bid_client_id)
    } else {
        (trade.ask_client_id_str.as_deref(), trade.ask_client_id)
    };

    let text = raw.map_or_else(|| Cow::Owned(numeric.to_string()), Cow::Borrowed);
    (text, numeric)
}

#[expect(
    clippy::too_many_arguments,
    reason = "tracked trade publication uses the stream identity and emitter context"
)]
pub(super) fn dispatch_owned_trade(
    trade: &crate::http::models::LighterTrade,
    instrument: &InstrumentAny,
    identity: &OrderIdentity,
    cloid: ClientOrderId,
    venue_order_id: VenueOrderId,
    events: &mut AHashMap<ClientOrderId, DeferredOrderEvents>,
    dispatch: &WsDispatchState,
    emitter: &ExecutionEventEmitter,
    account_id: AccountId,
    trader_id: TraderId,
    account_index: i64,
    trade_id: TradeId,
    ts_init: UnixNanos,
    reconciliation: bool,
) {
    if identity.has_inferred_fills() {
        log::warn!(
            target: LOG_TARGET, "Withholding Lighter trade {trade_id} for {cloid}: inferred fills require reconciliation"
        );
        return;
    }

    let baseline = identity.child_fill_baseline();

    if trade.size > Decimal::ZERO
        && !identity.has_child_publication()
        && baseline
            .as_ref()
            .is_some_and(|baseline| !baseline.trade_ids.contains(&trade_id))
    {
        events
            .entry(cloid)
            .or_default()
            .record_child_recovery_fills(ObservedChildFill::Trade(trade_id));
    }

    match parse_lighter_order_filled(
        trade,
        instrument,
        identity,
        cloid,
        account_id,
        trader_id,
        account_index,
        ts_init,
    ) {
        Ok(Some(mut filled)) => {
            let order_version = trade_order_version(trade, trade.bid_account_id == account_index);

            identity.record_order_version(filled.venue_order_id, order_version);
            filled.reconciliation = reconciliation;

            if matches!(instrument, InstrumentAny::BinaryOption(_))
                && dispatch.trade_source(trade_id).is_none()
            {
                dispatch
                    .bo_settlement
                    .lock()
                    .invalidate_authorization(filled.instrument_id);
            }

            ensure_accepted_emitted(
                cloid,
                venue_order_id,
                identity,
                account_id,
                trader_id,
                emitter,
                dispatch,
                ts_init,
            );

            log::debug!(
                target: LOG_TARGET, "Lighter OrderFilled: voi={} qty={} px={} liq={:?} cloid={cloid}",
                filled.venue_order_id,
                filled.last_qty,
                filled.last_px,
                filled.liquidity_side,
            );

            if let Some(baseline) = baseline {
                if baseline.trade_ids.contains(&trade_id) {
                    return;
                }

                let deferred = events.entry(cloid).or_default();
                dispatch.defer_fill(deferred, filled);
                publish_child_recovery(cloid, events, dispatch, emitter);
            } else if dispatch.has_pending_modify(&cloid)
                || position_fills_pending(identity, events, dispatch)
            {
                dispatch.defer_fill(events.entry(cloid).or_default(), filled);
            } else if dispatch.mark_trade_seen(trade_id) {
                dispatch_lighter_fill(filled, emitter, dispatch, events);
            }
        }
        Ok(None) => {}
        Err(e) => {
            log::error!(target: LOG_TARGET, "Failed to parse Lighter typed fill: error={e}, trade_id={trade_id}",);
        }
    }
}

pub(super) fn ensure_fill_triggered(
    filled: &OrderFilled,
    emitter: &ExecutionEventEmitter,
    dispatch: &WsDispatchState,
) {
    if TRIGGERABLE_ORDER_TYPES.contains(&filled.order_type)
        && dispatch.mark_triggered_emitted(filled.client_order_id)
    {
        let triggered = OrderTriggered::new(
            filled.trader_id,
            filled.strategy_id,
            filled.instrument_id,
            filled.client_order_id,
            UUID4::new(),
            filled.ts_event,
            filled.ts_init,
            false,
            Some(filled.venue_order_id),
            Some(filled.account_id),
            None,
        );

        emitter.send_order_event(OrderEventAny::Triggered(triggered));
    }
}

/// Send a [`ParsedOrderEvent`] to the engine and update dispatch state for
/// the originating cloid. Cleans up [`WsDispatchState::order_identities`]
/// on terminal events so subsequent stale frames take the untracked path.
#[expect(
    clippy::too_many_arguments,
    reason = "shared cleanup point across the typed-event variants"
)]
pub(super) fn dispatch_tracked_order_event(
    event: ParsedOrderEvent,
    cloid: ClientOrderId,
    venue_order_id: VenueOrderId,
    identity: &OrderIdentity,
    account_id: AccountId,
    trader_id: TraderId,
    emitter: &ExecutionEventEmitter,
    dispatch: &WsDispatchState,
    ts_init: UnixNanos,
) {
    let event = match event {
        ParsedOrderEvent::Accepted(e) => {
            if !dispatch.claim_accepted_emission(&cloid) {
                log::debug!(target: LOG_TARGET, "Skipping duplicate OrderAccepted for {cloid}");
                return;
            }

            OrderEventAny::Accepted(e)
        }
        ParsedOrderEvent::Triggered(e) => {
            if !dispatch.mark_triggered_emitted(cloid) {
                log::debug!(target: LOG_TARGET, "Skipping duplicate OrderTriggered for {cloid}");
                return;
            }

            ensure_accepted_emitted(
                cloid,
                venue_order_id,
                identity,
                account_id,
                trader_id,
                emitter,
                dispatch,
                ts_init,
            );
            OrderEventAny::Triggered(e)
        }
        ParsedOrderEvent::Updated(parsed) => {
            // Modify-as-restate: the venue echoes the post-modify order as
            // `Open`; `accepted_was_emitted` already gated parsing to
            // produce `Updated` instead of duplicate `Accepted`. No need
            // to re-synthesize the accept here.
            let causation_id = dispatch.clear_pending_modify_if_update(
                &cloid,
                parsed.quantity,
                parsed.price,
                parsed.trigger_price,
            );
            let event = parsed.into_event(causation_id);
            dispatch.bo_collateral.clear_pending_modify(&cloid);
            dispatch.publish_update(cloid, identity, event.event_id);
            OrderEventAny::Updated(event)
        }
        ParsedOrderEvent::UpdatedThenTriggered { updated, triggered } => {
            if !dispatch.mark_triggered_emitted(cloid) {
                log::debug!(target: LOG_TARGET, "Skipping duplicate OrderTriggered for {cloid}");
                return;
            }

            ensure_accepted_emitted(
                cloid,
                venue_order_id,
                identity,
                account_id,
                trader_id,
                emitter,
                dispatch,
                ts_init,
            );
            let causation_id = dispatch.clear_pending_modify_if_update(
                &cloid,
                updated.quantity,
                updated.price,
                updated.trigger_price,
            );
            let updated = updated.into_event(causation_id);
            dispatch.publish_update(cloid, identity, updated.event_id);
            emitter.send_order_event(OrderEventAny::Updated(updated));
            OrderEventAny::Triggered(triggered)
        }
        ParsedOrderEvent::Canceled(parsed) => {
            ensure_accepted_emitted(
                cloid,
                venue_order_id,
                identity,
                account_id,
                trader_id,
                emitter,
                dispatch,
                ts_init,
            );
            let pending_cause = dispatch.take_unambiguous_cancel_command(&cloid);
            let causation_id = parsed.reason.is_none().then_some(pending_cause).flatten();
            OrderEventAny::Canceled(parsed.into_event(causation_id))
        }
        ParsedOrderEvent::Expired(e) => {
            ensure_accepted_emitted(
                cloid,
                venue_order_id,
                identity,
                account_id,
                trader_id,
                emitter,
                dispatch,
                ts_init,
            );
            OrderEventAny::Expired(e)
        }
        ParsedOrderEvent::Rejected(e) => OrderEventAny::Rejected(e),
    };

    if matches!(
        event,
        OrderEventAny::Canceled(_) | OrderEventAny::Expired(_) | OrderEventAny::Rejected(_)
    ) {
        // A consumer can submit another command as soon as it receives the terminal event
        dispatch.retire_order_identity(&cloid);
    }

    emitter.send_order_event(event);
}

/// Synthesize an `OrderAccepted` event if one has not yet been emitted for
/// `cloid`. Synthesizes the accepted event the venue does not emit.
#[expect(
    clippy::too_many_arguments,
    reason = "synthesized events need the full identity context to populate the event"
)]
pub(super) fn ensure_accepted_emitted(
    cloid: ClientOrderId,
    venue_order_id: VenueOrderId,
    identity: &OrderIdentity,
    account_id: AccountId,
    trader_id: TraderId,
    emitter: &ExecutionEventEmitter,
    dispatch: &WsDispatchState,
    ts_init: UnixNanos,
) {
    if !dispatch.claim_accepted_emission(&cloid) {
        return;
    }

    let accepted = OrderAccepted::new(
        trader_id,
        identity.strategy_id,
        identity.instrument_id,
        cloid,
        venue_order_id,
        account_id,
        UUID4::new(),
        ts_init,
        ts_init,
        false,
        None,
    );

    emitter.send_order_event(OrderEventAny::Accepted(accepted));
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc, str::FromStr, sync::Arc};

    use nautilus_common::{
        cache::Cache,
        clock::{Clock, VirtualClock},
        messages::{
            ExecutionEvent, ExecutionReport, ExecutionReport as EngineExecutionReport,
            execution::{CancelOrder, ModifyOrder},
        },
    };
    use nautilus_core::{UUID4, UnixNanos};
    use nautilus_execution::engine::ExecutionEngine;
    use nautilus_model::{
        enums::{LiquiditySide, OrderSide, OrderStatus, OrderType, TimeInForce},
        events::{OrderAccepted, OrderEventAny, OrderFilled, OrderPendingCancel},
        identifiers::{ClientOrderId, InstrumentId, PositionId, StrategyId, TradeId, VenueOrderId},
        orders::{
            LIMIT_ORDER_TYPES, Order, OrderTestBuilder, STOP_ORDER_TYPES, TRIGGERABLE_ORDER_TYPES,
            stubs::TestOrderEventStubs,
        },
        position::Position,
        types::{Currency, Money, Price, Quantity},
    };
    use rstest::rstest;
    use rust_decimal::Decimal;

    use super::{
        super::{
            fixtures::{
                DispatcherRig, TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX, TEST_SUBMISSION_NONCE,
                account_id, acked_probe_context, cache_accepted_order, cache_pending_cancel_order,
                child_report_replay, client_id, consume_reduce_events, create_execution_client,
                dispatch_reduce_frame, dispatcher_emitter, dispatcher_rig, dispatcher_test_order,
                dispatcher_test_trade, drain_events, reconciliation_fill_report,
                reconciliation_raw_order, reduce_order_replay, register_identity,
                register_identity_for, register_test_instrument, strategy_id, test_limit_order,
                test_native_group, test_order_factory, trader_id,
            },
            probes::confirm_modify_order,
            recovery::on_applied_fill,
            reports::{collect_scoped_fill_report, is_commission_error},
        },
        dispatch_lighter_order, dispatch_lighter_trade, publish_unowned_fill,
        store_pending_modify_order,
    };
    use crate::{
        common::{
            enums::{
                LighterGroupingType, LighterOrderKind, LighterOrderSide, LighterOrderStatus,
                LighterOrderTimeInForce, LighterTriggerStatus,
            },
            symbol::MarketRegistry,
        },
        http::models::LighterOrder,
        websocket::{
            dispatch::{
                DeferredOrderEvents, LIGHTER_INSTRUMENT_CACHE, OrderIdentity, OrderShapeSnapshot,
                PendingOrderAction, PendingSendTx, PendingSendTxKind, TradeDedupSource,
                VenueOrderBinding, WsDispatchState, parse_http_order_to_report,
            },
            parse::{
                parse_lighter_order_filled, parse_lighter_trade_id, parse_ws_order_status_report,
                trade_venue_order_id,
            },
        },
    };

    #[rstest]
    #[case::planned(false, false, LighterOrderStatus::Canceled, "0.0000")]
    #[case::registered(true, false, LighterOrderStatus::Canceled, "0.0000")]
    #[case::oco_peer(false, true, LighterOrderStatus::Canceled, "0.0000")]
    #[case::oco_reason(false, true, LighterOrderStatus::CanceledOco, "0.0000")]
    #[case::oco_activated(false, true, LighterOrderStatus::Canceled, "0.0400")]
    fn websocket_evicts_cache_bound_child_cancel(
        #[case] registered: bool,
        #[case] oco_peer: bool,
        #[case] status: LighterOrderStatus,
        #[case] quantity: &str,
    ) {
        let (client, cache, mut rx) = create_execution_client();
        let instrument = register_test_instrument(&client, &cache);
        let orders = test_native_group(
            instrument,
            LighterGroupingType::OneTriggersOneCancelsTheOther,
        );
        let child = orders[1].clone();
        let cloid = child.client_order_id();
        let venue = VenueOrderId::from("281477004");
        cache_accepted_order(&cache, child, venue, Some(client_id()));

        let (cancel_cloid, cancel_venue) = if oco_peer {
            let peer = orders[2].clone();
            let peer_cloid = peer.client_order_id();
            let peer_venue = VenueOrderId::from("281477005");
            cache_accepted_order(&cache, peer, peer_venue, Some(client_id()));
            (peer_cloid, peer_venue)
        } else {
            (cloid, venue)
        };

        let cancel = CancelOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            instrument,
            cancel_cloid,
            Some(cancel_venue),
            UUID4::new(),
            UnixNanos::from(2),
            None,
            None,
            None,
        );

        let index = client.dispatch.derive_client_order_index(&cloid);
        let fallback = ClientOrderId::new(venue.as_str());
        let mut raw = reconciliation_raw_order(index, venue, LighterOrderStatus::Pending);
        raw.order_type = LighterOrderKind::StopLossLimit;
        raw.initial_base_amount = quantity.parse().unwrap();
        raw.remaining_base_amount = raw.initial_base_amount;
        raw.parent_order_id = "281477001".to_string();

        let mut dispatch_frame = |raw: &LighterOrder, ts_init| {
            dispatch_lighter_order(
                raw,
                &client.dispatch,
                &client.emitter,
                &client.registry,
                account_id(),
                Some(TEST_ACCOUNT_INDEX_I64),
                ts_init,
            );
            drain_events(&mut rx)
        };

        let events = dispatch_frame(&raw, UnixNanos::from(2));

        let [ExecutionEvent::Report(ExecutionReport::Order(report))] = events.as_slice() else {
            panic!("expected the observed working child: {events:?}");
        };

        assert_eq!(report.client_order_id, Some(fallback));
        assert_eq!(report.order_status, OrderStatus::Accepted);
        assert_eq!(
            client.dispatch.lookup_venue_order_id(&fallback),
            Some(venue)
        );

        if oco_peer {
            let plans = client.prepare_oco_cancel_plans(&cancel).unwrap();
            assert_eq!(plans.len(), 2);
            assert_eq!(plans[1].client_order_id, cloid);
            assert_eq!(plans[1].venue_order_id, Some(venue));
        } else {
            client.prepare_cancel_order_plan(&cancel).unwrap();
        }

        if registered {
            client
                .dispatch
                .register_cancel_command(cloid, cancel.command_id, true);
        }

        raw.status = status;
        let events = dispatch_frame(&raw, UnixNanos::from(3));

        let [ExecutionEvent::Report(ExecutionReport::Order(report))] = events.as_slice() else {
            panic!("expected the cache-bound child cancellation: {events:?}");
        };

        let expected_cloid =
            if status == LighterOrderStatus::Canceled && raw.initial_base_amount.is_zero() {
                cloid
            } else {
                fallback
            };

        assert_eq!(report.client_order_id, Some(expected_cloid));
        assert_eq!(report.venue_order_id, venue);
        assert_eq!(report.order_status, OrderStatus::Canceled);
        assert_eq!(report.cancel_reason.as_deref(), status.as_cancel_reason());
        assert_eq!(report.quantity, Quantity::from(quantity));
        assert_eq!(report.filled_qty, Quantity::zero(4));
        assert_eq!(client.dispatch.pending_order_action(&cloid), None);
        assert_eq!(client.dispatch.lookup_venue_order_id(&cloid), None);
        assert_eq!(client.dispatch.lookup_venue_order_id(&fallback), None);
    }

    fn register_unowned_identity(rig: &DispatcherRig) {
        let derived = rig.dispatch.derive_client_order_index(&rig.cloid);
        let client_order_index = rig.dispatch.register_cloid(derived, rig.cloid).unwrap();
        rig.dispatch.register_order_identity(
            rig.cloid,
            OrderIdentity::new(
                rig.instrument_id,
                strategy_id(),
                OrderSide::Buy,
                OrderType::Limit,
                client_order_index,
            ),
        );
    }

    #[rstest]
    #[case::open(LighterOrderStatus::Open)]
    #[case::pending(LighterOrderStatus::Pending)]
    fn pending_modify_preserves_confirmation_version(#[case] status: LighterOrderStatus) {
        let rig = dispatcher_rig("PENDING-MODIFY-VERSION");
        let mut current = dispatcher_test_order(&rig, status);
        current.order_version = Some(91);
        let mut stale = current.clone();
        stale.order_version = Some(90);

        for (first, second) in [(&current, &stale), (&stale, &current)] {
            let mut deferred = DeferredOrderEvents::default();
            store_pending_modify_order(&mut deferred, first, Some(91));
            store_pending_modify_order(&mut deferred, second, Some(91));

            assert_eq!(deferred.order.as_ref(), Some(&current));
        }
    }

    #[rstest]
    fn dispatch_lighter_order_tracked_emits_accepted_then_silent_repeat() {
        let mut rig = dispatcher_rig("1");
        register_identity(&rig);
        let mut order = dispatcher_test_order(&rig, LighterOrderStatus::Open);
        order.order_version = Some(91);

        dispatch_lighter_order(
            &order,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(1),
        );
        order.order_version = Some(93);
        order.owner_account_index += 1;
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
        assert_eq!(
            events.len(),
            1,
            "exactly one event expected, was {events:?}",
        );

        match &events[0] {
            ExecutionEvent::Order(OrderEventAny::Accepted(e)) => {
                assert_eq!(e.client_order_id, rig.cloid);
                assert_eq!(e.venue_order_id.to_string(), "281476929510110");
            }
            other => panic!("expected Accepted, was {other:?}"),
        }

        assert!(rig.dispatch.accepted_was_emitted(&rig.cloid));
        assert!(rig.dispatch.snapshot_for(&rig.cloid).is_some());
        let identity = rig.dispatch.order_identity(&rig.cloid).unwrap();
        assert_eq!(
            identity.order_version(VenueOrderId::new(&order.order_id)),
            Some(91)
        );
    }

    #[rstest]
    #[case::tracked(true)]
    #[case::untracked(false)]
    fn dispatch_lighter_order_skips_unknown_status_and_keeps_fill(#[case] tracked: bool) {
        let mut rig = dispatcher_rig(if tracked { "UNK-T" } else { "UNK-U" });
        if tracked {
            register_identity(&rig);
        }

        let order = dispatcher_test_order(&rig, LighterOrderStatus::Unknown);

        dispatch_lighter_order(
            &order,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(1),
        );

        assert!(drain_events(&mut rig.rx).is_empty());
        assert!(!rig.dispatch.accepted_was_emitted(&rig.cloid));
        assert!(rig.dispatch.snapshot_for(&rig.cloid).is_none());
        assert!(rig.dispatch.order_events.lock().is_empty());
        assert!(!rig.dispatch.venue_id_map.contains_key(&rig.cloid));

        let trade = dispatcher_test_trade(&rig, true);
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

        let events = drain_events(&mut rig.rx);

        if tracked {
            assert_eq!(
                events.len(),
                2,
                "expected Accepted then Filled, was {events:?}"
            );

            let ExecutionEvent::Order(OrderEventAny::Filled(filled)) = &events[1] else {
                panic!("expected Filled, was {:?}", events[1]);
            };

            assert_eq!(filled.client_order_id, rig.cloid);
            assert_eq!(filled.last_qty, Quantity::from("0.1336"));
            assert_eq!(filled.last_px, Price::from("2352.73"));
        } else {
            assert_eq!(events.len(), 1, "expected one fill report, was {events:?}");

            let ExecutionEvent::Report(EngineExecutionReport::Fill(report)) = &events[0] else {
                panic!("expected fill report, was {:?}", events[0]);
            };

            assert_eq!(report.last_qty, Quantity::from("0.1336"));
            assert_eq!(report.last_px, Price::from("2352.73"));
        }
    }

    #[rstest]
    fn dispatch_lighter_order_tracked_emits_updated_on_shape_change() {
        let mut rig = dispatcher_rig("2");
        register_identity(&rig);
        let order = dispatcher_test_order(&rig, LighterOrderStatus::Open);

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

        let mut modified = order;
        modified.price = Decimal::from_str("2400.00").unwrap();

        dispatch_lighter_order(
            &modified,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(2),
        );

        let events = drain_events(&mut rig.rx);
        assert_eq!(
            events.len(),
            1,
            "expected one Updated event, was {events:?}",
        );

        match &events[0] {
            ExecutionEvent::Order(OrderEventAny::Updated(e)) => {
                assert_eq!(e.client_order_id, rig.cloid);
                assert_eq!(e.price, Some(Price::from("2400.00")));
            }
            other => panic!("expected Updated, was {other:?}"),
        }

        let snapshot = rig.dispatch.snapshot_for(&rig.cloid).expect("snapshot");
        assert_eq!(snapshot.price, Some(Price::from("2400.00")));
    }

    #[rstest]
    #[case(LighterOrderStatus::Pending)]
    #[case(LighterOrderStatus::Open)]
    fn dispatch_lighter_order_defers_live_frame_while_cancel_pending(
        #[case] status: LighterOrderStatus,
    ) {
        let mut rig = dispatcher_rig(match status {
            LighterOrderStatus::Pending => "24-PENDING",
            LighterOrderStatus::Open => "24-OPEN",
            other => panic!("unexpected case {other:?}"),
        });

        register_identity(&rig);
        let order = dispatcher_test_order(&rig, LighterOrderStatus::Open);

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

        rig.dispatch
            .set_pending_order_action(rig.cloid, PendingOrderAction::Cancel);
        let mut late = order;
        late.status = status;
        late.initial_base_amount = Decimal::from_str("0.0075").unwrap();
        late.price = Decimal::from_str("2400.00").unwrap();

        dispatch_lighter_order(
            &late,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(2),
        );

        let events = drain_events(&mut rig.rx);
        assert_eq!(events.len(), 0, "late frame must be silent: {events:?}");
        assert_eq!(
            rig.dispatch.pending_order_action(&rig.cloid),
            Some(PendingOrderAction::Cancel),
        );
        assert!(rig.dispatch.accepted_was_emitted(&rig.cloid));
        assert!(!rig.dispatch.triggered_was_emitted(&rig.cloid));
        assert_eq!(
            rig.dispatch.lookup_venue_order_id(&rig.cloid),
            Some(VenueOrderId::new("281476929510110")),
        );
        assert!(rig.dispatch.order_identities.contains_key(&rig.cloid));
        assert_eq!(
            rig.dispatch.snapshot_for(&rig.cloid),
            Some(crate::websocket::dispatch::OrderShapeSnapshot {
                quantity: Quantity::from("0.0050"),
                price: Some(Price::from("2352.74")),
                trigger_price: None,
            }),
        );
    }

    #[rstest]
    #[case::accepted_then_updated(OrderType::Limit, OrderStatus::Accepted, "0.0030")]
    #[case::accepted_then_triggered(OrderType::StopLimit, OrderStatus::Triggered, "0.0050")]
    fn dispatch_lighter_order_keeps_first_live_frame_while_cancel_pending(
        #[case] kind: OrderType,
        #[case] expected_status: OrderStatus,
        #[case] expected_qty: &str,
    ) {
        let mut rig = dispatcher_rig("FIRST-FRAME-PENDING-CANCEL");
        let mut frame = dispatcher_test_order(&rig, LighterOrderStatus::Open);
        let mut builder = OrderTestBuilder::new(kind);
        builder
            .trader_id(trader_id())
            .strategy_id(strategy_id())
            .instrument_id(rig.instrument_id)
            .client_order_id(rig.cloid)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.0050"))
            .price(Price::from("2352.74"));
        let trigger = kind == OrderType::StopLimit;
        if trigger {
            frame.order_type = LighterOrderKind::StopLossLimit;
            frame.trigger_status = LighterTriggerStatus::Ready;
            frame.trigger_price = Decimal::from_str("2300.00").unwrap();
            builder.trigger_price(Price::from("2300.00"));
        } else {
            frame.remaining_base_amount = Decimal::from_str(expected_qty).unwrap();
        }

        let mut order = builder.build();
        rig.dispatch.register_create_identity(&order).unwrap();
        rig.dispatch
            .mark_order_submission(&rig.cloid, TEST_SUBMISSION_NONCE);
        let command_id = UUID4::new();
        rig.dispatch
            .register_cancel_command(rig.cloid, command_id, true);
        assert!(rig.dispatch.promote_pending_cancel(
            &rig.cloid,
            command_id,
            0,
            TEST_SUBMISSION_NONCE + 1,
            true,
        ));
        order
            .apply(TestOrderEventStubs::submitted(&order, account_id()))
            .unwrap();
        order
            .apply(OrderEventAny::PendingCancel(OrderPendingCancel::new(
                trader_id(),
                strategy_id(),
                rig.instrument_id,
                rig.cloid,
                Some(account_id()),
                UUID4::new(),
                UnixNanos::default(),
                UnixNanos::default(),
                false,
                None,
                None,
            )))
            .unwrap();

        dispatch_lighter_order(
            &frame,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(1),
        );
        let events = drain_events(&mut rig.rx);

        let [ExecutionEvent::Order(first), ExecutionEvent::Order(second)] = events.as_slice()
        else {
            panic!("expected exactly two order events, was {events:?}");
        };

        assert!(matches!(first, OrderEventAny::Accepted(_)));
        assert!(match second {
            OrderEventAny::Triggered(_) => trigger,
            OrderEventAny::Updated(event) =>
                !trigger && event.quantity == Quantity::from(expected_qty),
            _ => false,
        });
        order.apply(first.clone()).unwrap();
        order.apply(second.clone()).unwrap();
        assert_eq!(order.status(), expected_status);
        assert_eq!(order.quantity(), Quantity::from(expected_qty));
        assert_eq!(
            order.venue_order_id(),
            Some(VenueOrderId::new(&frame.order_id))
        );
        assert_eq!(
            rig.dispatch.pending_order_action(&rig.cloid),
            Some(PendingOrderAction::Cancel),
        );
    }

    #[rstest]
    fn dispatch_lighter_order_preserves_trigger_in_older_version() {
        let mut rig = dispatcher_rig("STALE-TRIGGER");
        register_identity_for(&rig, OrderType::StopLimit);
        let mut current = dispatcher_test_order(&rig, LighterOrderStatus::Pending);
        current.order_type = LighterOrderKind::StopLossLimit;
        current.trigger_price = Decimal::from_str("2300.00").unwrap();
        current.order_version = Some(93);
        let mut replay = current.clone();
        replay.status = LighterOrderStatus::Open;
        replay.trigger_status = LighterTriggerStatus::Ready;
        replay.order_version = Some(91);
        replay.initial_base_amount = Decimal::from_str("0.0075").unwrap();
        replay.remaining_base_amount = replay.initial_base_amount;
        replay.price = Decimal::from_str("2400.00").unwrap();

        for order in [&current, &replay] {
            dispatch_lighter_order(
                order,
                &rig.dispatch,
                &rig.emitter,
                &rig.registry,
                account_id(),
                Some(TEST_ACCOUNT_INDEX_I64),
                UnixNanos::from(1),
            );
        }

        let events = drain_events(&mut rig.rx);
        assert!(
            matches!(
                events.as_slice(),
                [
                    ExecutionEvent::Order(OrderEventAny::Accepted(_)),
                    ExecutionEvent::Order(OrderEventAny::Triggered(_))
                ]
            ),
            "{events:?}"
        );
        assert_eq!(
            rig.dispatch.snapshot_for(&rig.cloid),
            Some(OrderShapeSnapshot {
                quantity: Quantity::from("0.0050"),
                price: Some(Price::from("2352.74")),
                trigger_price: Some(Price::from("2300.00")),
            }),
        );
    }

    #[rstest]
    #[case::standalone(false)]
    #[case::native_child(true)]
    fn dispatch_lighter_order_emits_updated_then_triggered_for_one_frame(
        #[case] native_child: bool,
    ) {
        let mut rig = dispatcher_rig("25");

        if native_child {
            let child = OrderTestBuilder::new(OrderType::StopLimit)
                .trader_id(trader_id())
                .strategy_id(strategy_id())
                .instrument_id(rig.instrument_id)
                .client_order_id(rig.cloid)
                .side(OrderSide::Buy)
                .quantity(Quantity::from("0.0050"))
                .price(Price::from("2352.74"))
                .trigger_price(Price::from("2300.00"))
                .parent_order_id(ClientOrderId::new("TRIGGER-PARENT"))
                .build();
            rig.dispatch.register_create_identity(&child).unwrap();
            rig.dispatch
                .mark_order_submission(&rig.cloid, TEST_SUBMISSION_NONCE);
        } else {
            register_identity_for(&rig, OrderType::StopLimit);
        }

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
        let accepted = drain_events(&mut rig.rx);
        assert_eq!(accepted.len(), 1, "expected one acceptance: {accepted:?}");
        assert!(matches!(
            accepted[0],
            ExecutionEvent::Order(OrderEventAny::Accepted(_)),
        ));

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

        rig.dispatch
            .set_pending_modify_nonce(&rig.cloid, command.command_id, 0, 29);
        let mut triggered = order;
        triggered.status = LighterOrderStatus::Open;
        triggered.trigger_status = LighterTriggerStatus::Ready;
        triggered.initial_base_amount = Decimal::from_str("0.0075").unwrap();
        triggered.remaining_base_amount = triggered.initial_base_amount;
        triggered.price = Decimal::from_str("2400.00").unwrap();
        triggered.trigger_price = Decimal::from_str("2390.00").unwrap();

        dispatch_lighter_order(
            &triggered,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(2),
        );

        assert!(drain_events(&mut rig.rx).is_empty());
        let (client, _, _) = create_execution_client();
        let mut context = acked_probe_context(&client);
        context.dispatch = rig.dispatch.clone();
        context.registry = rig.registry.clone();
        context.emitter = rig.emitter.clone();

        let pending = PendingSendTx {
            batch_id: None,
            connection_epoch: 0,
            kind: PendingSendTxKind::Modify {
                command_id: UUID4::default(),
                strategy_id: strategy_id(),
                instrument_id: rig.instrument_id,
                client_order_id: rig.cloid,
                venue_order_id: command.venue_order_id,
            },
            submitted_at: UnixNanos::from(2),
            expected_delay_ms: 0,
            nonce: 29,
            nonce_hold_until: Some(i64::MAX),
            nonce_allocation_id: 0,
            api_key_index: TEST_API_KEY_INDEX,
            tx_hash: "confirmed-trigger".to_string(),
        };

        let mut unknown = triggered.clone();
        unknown.status = LighterOrderStatus::Unknown;
        let err = confirm_modify_order(&pending, &context, &unknown).unwrap_err();
        assert_eq!(
            err.to_string(),
            "Lighter modified order has an unknown status"
        );
        assert!(drain_events(&mut rig.rx).is_empty());

        confirm_modify_order(&pending, &context, &triggered).unwrap();
        let events = drain_events(&mut rig.rx);
        assert_eq!(
            events.len(),
            2,
            "expected Updated then Triggered: {events:?}",
        );

        match &events[0] {
            ExecutionEvent::Order(OrderEventAny::Updated(event)) => {
                assert_eq!(event.trader_id, trader_id());
                assert_eq!(event.strategy_id, strategy_id());
                assert_eq!(event.instrument_id, rig.instrument_id);
                assert_eq!(event.client_order_id, rig.cloid);
                assert_eq!(
                    event.venue_order_id,
                    Some(VenueOrderId::new("281476929510110")),
                );
                assert_eq!(event.account_id, Some(account_id()));
                assert_eq!(event.quantity, Quantity::from("0.0075"));
                assert_eq!(event.price, Some(Price::from("2400.00")));
                assert_eq!(event.trigger_price, Some(Price::from("2390.00")));
            }
            other => panic!("first event should be Updated, was {other:?}"),
        }

        match &events[1] {
            ExecutionEvent::Order(OrderEventAny::Triggered(event)) => {
                assert_eq!(event.trader_id, trader_id());
                assert_eq!(event.strategy_id, strategy_id());
                assert_eq!(event.instrument_id, rig.instrument_id);
                assert_eq!(event.client_order_id, rig.cloid);
                assert_eq!(
                    event.venue_order_id,
                    Some(VenueOrderId::new("281476929510110")),
                );
                assert_eq!(event.account_id, Some(account_id()));
            }
            other => panic!("second event should be Triggered, was {other:?}"),
        }

        assert_eq!(rig.dispatch.pending_order_action(&rig.cloid), None);
        assert!(rig.dispatch.accepted_was_emitted(&rig.cloid));
        assert!(rig.dispatch.triggered_was_emitted(&rig.cloid));
        assert_eq!(
            rig.dispatch.snapshot_for(&rig.cloid),
            Some(crate::websocket::dispatch::OrderShapeSnapshot {
                quantity: Quantity::from("0.0075"),
                price: Some(Price::from("2400.00")),
                trigger_price: Some(Price::from("2390.00")),
            }),
        );

        dispatch_lighter_order(
            &triggered,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(3),
        );
        assert!(
            drain_events(&mut rig.rx).is_empty(),
            "replayed frame must be silent",
        );
    }

    #[rstest]
    fn dispatch_lighter_order_pending_emits_accepted_then_updated() {
        let mut rig = dispatcher_rig("23");
        register_identity(&rig);
        let order = dispatcher_test_order(&rig, LighterOrderStatus::Pending);

        dispatch_lighter_order(
            &order,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(1),
        );
        let accepted = drain_events(&mut rig.rx);

        let mut modified = order;
        modified.price = Decimal::from_str("2400.00").unwrap();
        dispatch_lighter_order(
            &modified,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(2),
        );
        let updated = drain_events(&mut rig.rx);

        assert_eq!(
            accepted.len(),
            1,
            "expected one Accepted event: {accepted:?}"
        );
        assert!(matches!(
            accepted[0],
            ExecutionEvent::Order(OrderEventAny::Accepted(_))
        ));
        assert_eq!(updated.len(), 1, "expected one Updated event: {updated:?}");
        assert!(matches!(
            updated[0],
            ExecutionEvent::Order(OrderEventAny::Updated(_))
        ));
        assert_eq!(
            rig.dispatch
                .snapshot_for(&rig.cloid)
                .expect("snapshot")
                .price,
            Some(Price::from("2400.00")),
        );
    }

    #[rstest]
    fn dispatch_lighter_order_untracked_emits_report() {
        let mut rig = dispatcher_rig("3");
        // No identity registered: this is an external order.
        let mut order = dispatcher_test_order(&rig, LighterOrderStatus::Open);
        order.client_order_id = "external-1".to_string();
        order.client_order_index = 0;

        dispatch_lighter_order(
            &order,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(1),
        );

        let events = drain_events(&mut rig.rx);
        assert_eq!(events.len(), 1);

        match &events[0] {
            ExecutionEvent::Report(report) => match report {
                EngineExecutionReport::Order(r) => {
                    assert_eq!(r.venue_order_id.to_string(), "281476929510110");
                }
                other => panic!("expected order report, was {other:?}"),
            },
            other => panic!("expected report, was {other:?}"),
        }

        assert!(
            !rig.dispatch
                .accepted_was_emitted(&ClientOrderId::new("external-1"))
        );
    }

    #[rstest]
    #[case::working_cancel(
        LighterOrderStatus::Open,
        PendingOrderAction::Cancel,
        Some(OrderStatus::Accepted)
    )]
    #[case::working_modify(
        LighterOrderStatus::Open,
        PendingOrderAction::Modify,
        Some(OrderStatus::Accepted)
    )]
    #[case::terminal_cancel(
        LighterOrderStatus::Canceled,
        PendingOrderAction::Cancel,
        Some(OrderStatus::Canceled)
    )]
    #[case::terminal_modify(
        LighterOrderStatus::Canceled,
        PendingOrderAction::Modify,
        Some(OrderStatus::Canceled)
    )]
    #[case::filtered_child(LighterOrderStatus::CanceledChild, PendingOrderAction::Cancel, None)]
    fn unowned_order_report_keeps_distinct_order_pending_action(
        #[case] status: LighterOrderStatus,
        #[case] action: PendingOrderAction,
        #[case] report_status: Option<OrderStatus>,
    ) {
        let mut rig = dispatcher_rig("UNOWNED-PENDING");
        rig.cloid = ClientOrderId::new("281476929510110");
        register_identity(&rig);
        let mut raw = dispatcher_test_order(&rig, status);
        let external_venue_id = VenueOrderId::new(&raw.order_id);
        let local_venue_id = VenueOrderId::new("281476929510111");
        let local = rig.dispatch.order_identity(&rig.cloid).unwrap();
        assert!(local.bind_confirmed_venue_order_id(local_venue_id));
        rig.dispatch
            .venue_id_map
            .insert(rig.cloid, VenueOrderBinding::Local(local_venue_id));

        if action == PendingOrderAction::Modify {
            let command = ModifyOrder::new(
                trader_id(),
                Some(client_id()),
                strategy_id(),
                rig.instrument_id,
                rig.cloid,
                Some(local_venue_id),
                Some(Quantity::from("0.0100")),
                None,
                None,
                UUID4::new(),
                UnixNanos::from(1),
                None,
                None,
                None,
            );

            assert!(rig.dispatch.set_pending_modify_action(&command));
        } else {
            rig.dispatch.set_pending_order_action(rig.cloid, action);
            rig.dispatch
                .set_pending_cancel_nonce(&rig.cloid, 3, 42, true);
        }

        if status == LighterOrderStatus::CanceledChild {
            raw.order_type = LighterOrderKind::StopLossLimit;
            raw.initial_base_amount = Decimal::ZERO;
            raw.remaining_base_amount = Decimal::ZERO;
            raw.parent_order_id = "281476929510109".to_string();
        }

        dispatch_lighter_order(
            &raw,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(2),
        );

        assert_eq!(rig.dispatch.pending_order_action(&rig.cloid), Some(action));
        assert_eq!(
            rig.dispatch.pending_cancel_nonce(&rig.cloid),
            (action == PendingOrderAction::Cancel).then_some((3, 42)),
        );
        let events = drain_events(&mut rig.rx);
        if let Some(status) = report_status {
            let [ExecutionEvent::Report(EngineExecutionReport::Order(report))] = events.as_slice()
            else {
                panic!("expected one external order report, was {events:?}");
            };

            assert_eq!(report.venue_order_id, external_venue_id);
            assert_eq!(report.order_status, status);
            assert_eq!(report.client_order_id, None);
        } else {
            assert!(events.is_empty(), "unexpected reports: {events:?}");
        }

        assert_eq!(
            rig.dispatch.lookup_venue_order_id(&rig.cloid),
            Some(local_venue_id),
        );
    }

    #[rstest]
    fn buffered_unowned_order_report_checks_binding_when_fill_arrives() {
        let mut rig = dispatcher_rig("BUFFERED-UNOWNED");
        let mut raw = dispatcher_test_order(&rig, LighterOrderStatus::Canceled);
        raw.filled_base_amount = Decimal::from_str("0.0025").unwrap();
        raw.remaining_base_amount = Decimal::from_str("0.0025").unwrap();
        let external_venue_id = VenueOrderId::new(&raw.order_id);
        let local_venue_id = VenueOrderId::new("281476929510111");
        let cloid = ClientOrderId::new(&raw.order_id);

        dispatch_lighter_order(
            &raw,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(1),
        );
        assert!(drain_events(&mut rig.rx).is_empty());

        rig.dispatch
            .venue_id_map
            .insert(cloid, VenueOrderBinding::Local(local_venue_id));
        rig.dispatch
            .register_cancel_command(cloid, UUID4::new(), true);
        let mut fill = reconciliation_fill_report(
            rig.instrument_id,
            raw.client_order_index,
            external_venue_id,
            "BUFFERED-EXTERNAL-FILL",
        );
        fill.last_qty = Quantity::from("0.0025");
        fill.client_order_id = Some(cloid);

        publish_unowned_fill(&fill, None, &rig.dispatch, &rig.emitter).unwrap();

        let events = drain_events(&mut rig.rx);

        let [ExecutionEvent::Report(EngineExecutionReport::OrderWithFills(report, fills))] =
            events.as_slice()
        else {
            panic!("expected the external terminal order with its fill, was {events:?}");
        };

        assert_eq!(report.client_order_id, None);
        assert_eq!(report.venue_order_id, external_venue_id);
        assert_eq!(report.order_status, OrderStatus::Canceled);
        assert_eq!(report.filled_qty, fill.last_qty);

        let Some(TradeDedupSource::LiveUnowned(trade)) = rig.dispatch.trade_source(fill.trade_id)
        else {
            panic!("expected retained external fill evidence");
        };

        assert_eq!(trade.paired_status.as_ref().unwrap().client_order_id, None);
        assert_eq!(fills, &[fill]);
        assert_eq!(
            rig.dispatch.pending_order_action(&cloid),
            Some(PendingOrderAction::Cancel)
        );
        assert_eq!(
            rig.dispatch.lookup_venue_order_id(&cloid),
            Some(local_venue_id)
        );
    }

    #[rstest]
    fn buffered_unowned_order_report_checks_binding_when_fill_is_applied() {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let venue_id = VenueOrderId::new("281476929510110");
        let mut raw = reconciliation_raw_order(42, venue_id, LighterOrderStatus::Canceled);
        raw.filled_base_amount = Decimal::from_str("0.0025").unwrap();
        raw.remaining_base_amount = Decimal::from_str("0.0025").unwrap();
        dispatch_lighter_order(
            &raw,
            &client.dispatch,
            &client.emitter,
            &client.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(1),
        );
        assert!(drain_events(&mut rx).is_empty());

        let colliding_cloid = ClientOrderId::new(venue_id.as_str());
        let local_venue_id = VenueOrderId::new("281476929510111");
        client
            .dispatch
            .venue_id_map
            .insert(colliding_cloid, VenueOrderBinding::Local(local_venue_id));
        client
            .dispatch
            .register_cancel_command(colliding_cloid, UUID4::new(), true);

        let mut factory = test_order_factory();
        let order = test_limit_order(&mut factory, instrument_id, "APPLIED-EXTERNAL");
        let (_, cloid) = cache_accepted_order(&cache, order, venue_id, Some(client_id()));

        let fill = OrderFilled::new(
            trader_id(),
            strategy_id(),
            instrument_id,
            cloid,
            venue_id,
            account_id(),
            TradeId::new("BUFFERED-APPLIED-FILL"),
            OrderSide::Buy,
            OrderType::Limit,
            Quantity::from("0.0025"),
            Price::from("2352.74"),
            Currency::from("USDC"),
            LiquiditySide::Maker,
            UUID4::new(),
            UnixNanos::from(2),
            UnixNanos::from(2),
            true,
            None,
            Some(Money::from("0 USDC")),
            None,
            None,
        );

        cache
            .borrow_mut()
            .update_order(&OrderEventAny::Filled(fill.clone()))
            .unwrap();
        on_applied_fill(&client.core, &client.dispatch, &client.emitter, &fill);

        let events = drain_events(&mut rx);

        let [ExecutionEvent::Report(EngineExecutionReport::Order(report))] = events.as_slice()
        else {
            panic!("expected one external order report, was {events:?}");
        };

        assert_eq!(report.venue_order_id, venue_id);
        assert_eq!(report.client_order_id, None);
        assert_eq!(report.filled_qty, fill.last_qty);
        assert_eq!(report.order_status, OrderStatus::Canceled);
        assert_eq!(
            client.dispatch.pending_order_action(&colliding_cloid),
            Some(PendingOrderAction::Cancel)
        );
    }

    #[rstest]
    #[case::working(
        LighterOrderStatus::Open,
        OrderStatus::PendingCancel,
        Some(PendingOrderAction::Cancel),
        true
    )]
    #[case::terminal(LighterOrderStatus::Canceled, OrderStatus::Canceled, None, true)]
    #[case::terminal_without_cloid(
        LighterOrderStatus::Canceled,
        OrderStatus::Canceled,
        None,
        false
    )]
    fn cached_order_venue_binding_reconciles_pending_cancel_on_websocket(
        #[case] status: LighterOrderStatus,
        #[case] expected_status: OrderStatus,
        #[case] expected_action: Option<PendingOrderAction>,
        #[case] has_cloid: bool,
        #[values(false, true)] distinct_cloid: bool,
    ) {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let venue_id = VenueOrderId::new("281476929510110");

        let index = if has_cloid { 42 } else { 0 };
        let raw = reconciliation_raw_order(index, venue_id, status);
        let other_venue_id = VenueOrderId::new("281476929510111");
        let mut factory = test_order_factory();

        let order = test_limit_order(
            &mut factory,
            instrument_id,
            if distinct_cloid {
                other_venue_id.as_str()
            } else {
                venue_id.as_str()
            },
        );

        let cloid = order.client_order_id();
        let command_id = UUID4::new();
        cache_pending_cancel_order(&cache, order, venue_id, Some(command_id));

        if distinct_cloid {
            client
                .dispatch
                .venue_id_map
                .insert(cloid, VenueOrderBinding::Local(other_venue_id));
        }

        let command = CancelOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            instrument_id,
            cloid,
            (!distinct_cloid).then_some(venue_id),
            command_id,
            UnixNanos::from(1),
            None,
            None,
            None,
        );

        let plan = client.prepare_cancel_order_plan(&command).unwrap();
        client
            .dispatch
            .register_cancel_command(cloid, command_id, true);

        if distinct_cloid {
            let unrelated =
                reconciliation_raw_order(42, other_venue_id, LighterOrderStatus::Canceled);
            dispatch_lighter_order(
                &unrelated,
                &client.dispatch,
                &client.emitter,
                &client.registry,
                account_id(),
                Some(TEST_ACCOUNT_INDEX_I64),
                UnixNanos::from(2),
            );
            let reports = drain_events(&mut rx);

            let [ExecutionEvent::Report(EngineExecutionReport::Order(report))] = reports.as_slice()
            else {
                panic!("expected one unrelated order report, was {reports:?}");
            };

            assert_eq!(report.client_order_id, None);
            assert_eq!(report.venue_order_id, other_venue_id);
            assert_eq!(
                client.dispatch.pending_order_action(&cloid),
                Some(PendingOrderAction::Cancel)
            );
        }

        dispatch_lighter_order(
            &raw,
            &client.dispatch,
            &client.emitter,
            &client.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(2),
        );

        let events = drain_events(&mut rx);

        let [ExecutionEvent::Report(EngineExecutionReport::Order(report))] = events.as_slice()
        else {
            panic!("expected one external order report, was {events:?}");
        };

        assert_eq!(plan.venue_order_id, Some(venue_id));
        assert_eq!(report.client_order_id, Some(cloid));
        assert_eq!(report.venue_order_id, venue_id);
        assert_eq!(report.order_status, expected_status);
        assert_eq!(
            client.dispatch.pending_order_action(&cloid),
            expected_action
        );
        assert_eq!(
            client.dispatch.lookup_venue_order_id(&cloid),
            expected_action.map(|_| venue_id)
        );
    }

    #[rstest]
    fn cached_order_venue_binding_preserves_pending_modify_on_websocket(
        #[values(false, true)] distinct_cloid: bool,
    ) {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let venue_id = VenueOrderId::new("281476929510110");
        let raw = reconciliation_raw_order(42, venue_id, LighterOrderStatus::Open);
        let mut factory = test_order_factory();

        let order = test_limit_order(
            &mut factory,
            instrument_id,
            if distinct_cloid {
                "CACHE-BOUND-MODIFY"
            } else {
                venue_id.as_str()
            },
        );

        let (_, cloid) = cache_accepted_order(&cache, order, venue_id, Some(client_id()));

        let command = ModifyOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            instrument_id,
            cloid,
            Some(venue_id),
            Some(Quantity::from("0.0220")),
            Some(Price::from("2456.78")),
            None,
            UUID4::new(),
            UnixNanos::from(1),
            None,
            None,
            None,
        );

        assert!(client.admit_modify_order(&command));
        let plan = client.prepare_modify_order_plan(&command).unwrap();
        dispatch_lighter_order(
            &raw,
            &client.dispatch,
            &client.emitter,
            &client.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(2),
        );

        let events = drain_events(&mut rx);

        let [ExecutionEvent::Report(EngineExecutionReport::Order(report))] = events.as_slice()
        else {
            panic!("expected one external order report, was {events:?}");
        };

        assert_eq!(plan.venue_order_id, Some(venue_id));
        assert_eq!(report.client_order_id, Some(cloid));
        assert_eq!(report.venue_order_id, venue_id);
        assert_eq!(report.price, Some(Price::from("2352.74")));
        assert_eq!(report.order_status, OrderStatus::PendingUpdate);
        assert!(client.dispatch.has_pending_modify(&cloid));
        assert_eq!(
            client.dispatch.lookup_venue_order_id(&cloid),
            Some(venue_id)
        );
    }

    #[rstest]
    fn same_index_external_order_waits_for_create_submission_ownership() {
        let mut rig = dispatcher_rig("EPOCH-ORDER");
        register_unowned_identity(&rig);
        let order = dispatcher_test_order(&rig, LighterOrderStatus::Open);
        let venue_order_id = VenueOrderId::new(order.order_id.as_str());

        dispatch_lighter_order(
            &order,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(1),
        );

        let external = drain_events(&mut rig.rx);
        assert_eq!(external.len(), 1);

        match &external[0] {
            ExecutionEvent::Report(EngineExecutionReport::Order(report)) => {
                assert_eq!(report.venue_order_id, venue_order_id);
                assert_eq!(
                    report.client_order_id,
                    Some(ClientOrderId::new(venue_order_id.as_str())),
                );
            }
            other => panic!("expected one external order report, was {other:?}"),
        }

        assert!(!rig.dispatch.accepted_was_emitted(&rig.cloid));
        assert!(!rig.dispatch.venue_id_map.contains_key(&rig.cloid));

        rig.dispatch
            .mark_order_submission(&rig.cloid, TEST_SUBMISSION_NONCE);
        dispatch_lighter_order(
            &order,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(2),
        );

        let replayed_external = drain_events(&mut rig.rx);
        assert_eq!(replayed_external.len(), 1);

        match &replayed_external[0] {
            ExecutionEvent::Report(EngineExecutionReport::Order(report)) => {
                assert_eq!(report.venue_order_id, venue_order_id);
                assert_eq!(
                    report.client_order_id,
                    Some(ClientOrderId::new(venue_order_id.as_str())),
                );
            }
            other => panic!("expected replayed external order report, was {other:?}"),
        }

        assert!(!rig.dispatch.accepted_was_emitted(&rig.cloid));
        assert!(!rig.dispatch.venue_id_map.contains_key(&rig.cloid));

        let mut local_order = order.clone();
        local_order.order_id = "281476929510111".to_string();
        let local_venue_order_id = VenueOrderId::new(local_order.order_id.as_str());
        dispatch_lighter_order(
            &local_order,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(3),
        );

        let local = drain_events(&mut rig.rx);
        assert_eq!(local.len(), 1);

        match &local[0] {
            ExecutionEvent::Order(OrderEventAny::Accepted(event)) => {
                assert_eq!(event.client_order_id, rig.cloid);
                assert_eq!(event.venue_order_id, local_venue_order_id);
                assert_eq!(event.account_id, account_id());
            }
            other => panic!("expected one local OrderAccepted, was {other:?}"),
        }

        assert_eq!(
            rig.dispatch.lookup_venue_order_id(&rig.cloid),
            Some(local_venue_order_id),
        );
        assert_eq!(
            rig.dispatch
                .resolve_live_order_cloid(order.client_order_id.as_str(), local_venue_order_id,),
            Some(rig.cloid),
            "a bound identity remains stable across replay epochs",
        );
    }

    #[rstest]
    #[case(OrderType::StopMarket)]
    #[case(OrderType::StopLimit)]
    #[case(OrderType::MarketIfTouched)]
    #[case(OrderType::LimitIfTouched)]
    fn conditional_fill_synthesizes_trigger_once_across_retirement(#[case] kind: OrderType) {
        let mut rig = dispatcher_rig("CONDITIONAL-FILL");
        register_identity_for(&rig, kind);
        let trade = dispatcher_test_trade(&rig, true);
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
        let first = drain_events(&mut rig.rx);
        let triggerable = TRIGGERABLE_ORDER_TYPES.contains(&kind);
        let mut builder = OrderTestBuilder::new(kind);
        builder
            .trader_id(trader_id())
            .strategy_id(strategy_id())
            .instrument_id(rig.instrument_id)
            .client_order_id(rig.cloid)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.2672"))
            .trigger_price(Price::from("2300.00"));

        if LIMIT_ORDER_TYPES.contains(&kind) {
            builder.price(Price::from("2352.74"));
        }

        let mut order = builder.build();

        for event in &first {
            let ExecutionEvent::Order(event) = event else {
                panic!("expected order event");
            };

            order.apply(event.clone()).unwrap();
        }

        rig.dispatch.retire_order_identity(&rig.cloid);
        let mut subsequent = trade;
        subsequent.trade_id += 1;
        subsequent.trade_id_str = Some(subsequent.trade_id.to_string());
        dispatch_lighter_trade(
            &subsequent,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            trader_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(2),
        );
        let next = drain_events(&mut rig.rx);
        assert_eq!(first.len(), 2 + usize::from(triggerable));
        assert!(
            matches!(&first[0], ExecutionEvent::Order(OrderEventAny::Accepted(event)) if event.client_order_id == rig.cloid)
        );

        if triggerable {
            assert!(
                matches!(&first[1], ExecutionEvent::Order(OrderEventAny::Triggered(event)) if event.client_order_id == rig.cloid)
            );
        }

        assert!(
            matches!(first.last().unwrap(), ExecutionEvent::Order(OrderEventAny::Filled(event)) if event.client_order_id == rig.cloid && event.order_type == kind && event.last_qty == Quantity::from("0.1336"))
        );
        assert_eq!(next.len(), 1);
        assert!(
            matches!(&next[0], ExecutionEvent::Order(OrderEventAny::Filled(event)) if event.client_order_id == rig.cloid && event.trade_id.as_str() == subsequent.trade_id.to_string())
        );

        let ExecutionEvent::Order(event) = &next[0] else {
            panic!("expected trailing fill");
        };

        order.apply(event.clone()).unwrap();
        assert_eq!(order.status(), OrderStatus::Filled);
        assert_eq!(order.filled_qty(), Quantity::from("0.2672"));
        assert_eq!(order.is_triggered(), Some(triggerable));
        assert_eq!(rig.dispatch.triggered_was_emitted(&rig.cloid), triggerable);
    }

    #[rstest]
    #[case::limit(OrderType::Limit, false)]
    #[case::stop_limit(OrderType::StopLimit, false)]
    #[case::stop_market(OrderType::StopMarket, false)]
    #[case::limit_after_collision(OrderType::Limit, true)]
    fn cached_order_restores_before_first_fill(
        #[case] kind: OrderType,
        #[case] collision: bool,
        #[values(false, true)] retired: bool,
    ) {
        let mut rig = dispatcher_rig("CACHED-FIRST-FILL");
        if collision {
            rig.cloid = ClientOrderId::new("281476929510110");
        }

        let trade = dispatcher_test_trade(&rig, true);
        rig.dispatch.forget_cloid(trade.bid_client_id);
        let venue = VenueOrderId::new(trade.bid_id_str.as_deref().unwrap());
        let mut builder = OrderTestBuilder::new(kind);
        builder
            .trader_id(trader_id())
            .strategy_id(strategy_id())
            .instrument_id(rig.instrument_id)
            .client_order_id(rig.cloid)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.1336"));

        if LIMIT_ORDER_TYPES.contains(&kind) {
            builder.price(Price::from("2352.74"));
        }

        if STOP_ORDER_TYPES.contains(&kind) {
            builder.trigger_price(Price::from("2300.00"));
        }

        let mut order = builder.build();
        order
            .apply(OrderEventAny::Accepted(OrderAccepted::new(
                trader_id(),
                strategy_id(),
                rig.instrument_id,
                rig.cloid,
                venue,
                account_id(),
                UUID4::new(),
                UnixNanos::from(1),
                UnixNanos::from(1),
                false,
                None,
            )))
            .unwrap();
        rig.dispatch.seed_order_restorations(vec![order.clone()]);
        if collision {
            let external_venue = VenueOrderId::new(rig.cloid.as_str());
            let raw = reconciliation_raw_order(42, external_venue, LighterOrderStatus::Open);
            dispatch_reduce_frame(&rig, &raw, false);
            let reports = drain_events(&mut rig.rx);

            let [ExecutionEvent::Report(EngineExecutionReport::Order(report))] = reports.as_slice()
            else {
                panic!("expected one external order report, was {reports:?}");
            };

            assert_eq!(report.client_order_id, None);
            assert_eq!(report.venue_order_id, external_venue);
            assert_eq!(rig.dispatch.lookup_venue_order_id(&rig.cloid), None);
        }

        if retired {
            rig.dispatch
                .restore_reconciled_order(&order, trade.bid_client_id, venue, true)
                .unwrap();
        }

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
        let events = drain_events(&mut rig.rx);
        let triggerable = TRIGGERABLE_ORDER_TYPES.contains(&kind);
        assert_eq!(events.len(), 1 + usize::from(triggerable));

        for event in events {
            let ExecutionEvent::Order(event) = event else {
                panic!("cached fill must remain tracked");
            };

            assert_eq!(event.client_order_id(), rig.cloid);
            order.apply(event).unwrap();
        }

        assert_eq!(order.status(), OrderStatus::Filled);
        assert_eq!(order.filled_qty(), Quantity::from("0.1336"));
        assert_eq!(order.venue_order_id(), Some(venue));
        assert_eq!(
            rig.dispatch.client_order_index(&rig.cloid),
            Some(trade.bid_client_id)
        );
    }

    #[rstest]
    #[case::bidder(true, 93)]
    #[case::asker(false, 91)]
    fn dispatch_lighter_trade_tracked_synthesizes_accepted_before_filled(
        #[case] user_is_bidder: bool,
        #[case] expected_version: u64,
    ) {
        // Fill-before-open: the trade arrives before the matching Open
        // frame. The dispatcher must synthesize `OrderAccepted` first so
        // the engine sees the lifecycle in order.
        let mut rig = dispatcher_rig("4");
        register_identity(&rig);

        let mut trade = dispatcher_test_trade(&rig, user_is_bidder);
        trade.ask_order_version = Some(91);
        trade.bid_order_version = Some(93);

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

        let events = drain_events(&mut rig.rx);
        assert_eq!(
            events.len(),
            2,
            "expected Accepted then Filled, was {events:?}",
        );

        match &events[0] {
            ExecutionEvent::Order(OrderEventAny::Accepted(_)) => {}
            other => panic!("first event should be Accepted, was {other:?}"),
        }

        match &events[1] {
            ExecutionEvent::Order(OrderEventAny::Filled(e)) => {
                assert_eq!(e.client_order_id, rig.cloid);
                assert_eq!(e.last_qty, Quantity::from("0.1336"));
                assert_eq!(e.last_px, Price::from("2352.73"));
            }
            other => panic!("second event should be Filled, was {other:?}"),
        }

        assert!(rig.dispatch.accepted_was_emitted(&rig.cloid));
        let identity = rig.dispatch.order_identity(&rig.cloid).unwrap();
        let venue_order_id = trade_venue_order_id(&trade, user_is_bidder);
        assert_eq!(
            identity.order_version(venue_order_id),
            Some(expected_version)
        );
    }

    #[rstest]
    fn dispatch_lighter_trade_dedupes_repeated_trade_ids() {
        let mut rig = dispatcher_rig("5");
        register_identity(&rig);
        let trade = dispatcher_test_trade(&rig, true);

        for _ in 0..3 {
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
        }

        let events = drain_events(&mut rig.rx);
        // First call: Accepted + Filled. Subsequent calls deduped by trade_id.
        assert_eq!(
            events.len(),
            2,
            "expected dedup after first dispatch, was {events:?}"
        );
    }

    #[rstest]
    #[case::commission_overflow(true)]
    #[case::invalid_timestamp(false)]
    fn invalid_tracked_fill_preserves_unaccepted_order_for_replay(#[case] overflow: bool) {
        let mut rig = dispatcher_rig("INVALID-FILL-REPLAY");
        register_identity(&rig);
        let trade = dispatcher_test_trade(&rig, true);
        let mut invalid = trade.clone();
        if overflow {
            invalid.price = Decimal::from(1_000_000_000);
            invalid.size = Decimal::from(1_000_000_000);
        } else {
            invalid.timestamp = -1;
        }

        let trade_id = parse_lighter_trade_id(&trade).unwrap();

        if overflow {
            let error = parse_lighter_order_filled(
                &invalid,
                &LIGHTER_INSTRUMENT_CACHE.get(&rig.instrument_id).unwrap(),
                &rig.dispatch.order_identity(&rig.cloid).unwrap(),
                rig.cloid,
                account_id(),
                trader_id(),
                TEST_ACCOUNT_INDEX_I64,
                UnixNanos::from(1),
            )
            .unwrap_err();
            assert!(is_commission_error(&error));
        }

        dispatch_lighter_trade(
            &invalid,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            trader_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(1),
        );

        assert!(drain_events(&mut rig.rx).is_empty());
        assert!(!rig.dispatch.accepted_was_emitted(&rig.cloid));
        assert_eq!(rig.dispatch.trade_source(trade_id), None);
        assert!(
            !rig.dispatch
                .order_identity(&rig.cloid)
                .unwrap()
                .has_publication()
        );
        assert!(rig.dispatch.order_identities.contains_key(&rig.cloid));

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

        let events = drain_events(&mut rig.rx);
        assert_eq!(events.len(), 2);
        assert!(
            matches!(&events[0], ExecutionEvent::Order(OrderEventAny::Accepted(event)) if event.client_order_id == rig.cloid)
        );

        let ExecutionEvent::Order(OrderEventAny::Filled(actual)) = &events[1] else {
            panic!("expected typed fill");
        };

        assert_eq!(actual.trade_id, trade_id);
        assert_eq!(actual.trader_id, trader_id());
        assert_eq!(actual.strategy_id, strategy_id());
        assert_eq!(actual.instrument_id, rig.instrument_id);
        assert_eq!(actual.client_order_id, rig.cloid);
        assert_eq!(actual.venue_order_id, VenueOrderId::from("562947905631053"));
        assert_eq!(actual.account_id, account_id());
        assert_eq!(actual.order_side, OrderSide::Buy);
        assert_eq!(actual.order_type, OrderType::Limit);
        assert_eq!(actual.last_qty, Quantity::from("0.1336"));
        assert_eq!(actual.last_px, Price::from("2352.73"));
        assert_eq!(actual.currency, Currency::USDC());
        assert_eq!(actual.liquidity_side, LiquiditySide::Maker);
        assert_eq!(actual.ts_event, UnixNanos::from(1_777_941_384_181_000_000));
        assert_eq!(actual.ts_init, UnixNanos::from(2));
        assert!(!actual.reconciliation);
        assert_eq!(actual.position_id, None);
        assert_eq!(actual.commission, Some(Money::from("0.00880109 USDC")));
        assert_eq!(actual.info, None);
        assert_eq!(actual.causation_id, None);
        assert_eq!(
            rig.dispatch.trade_source(trade_id),
            Some(TradeDedupSource::Live)
        );
    }

    #[rstest]
    #[case::tracked(true)]
    #[case::external(false)]
    fn malformed_duplicate_preserves_delivered_fill(#[case] tracked: bool) {
        let mut rig = dispatcher_rig("DUPLICATE-MALFORMED");
        if tracked {
            register_identity(&rig);
        }

        let original = dispatcher_test_trade(&rig, true);
        let mut malformed = original.clone();
        malformed.timestamp = -1;

        for trade in [&original, &malformed, &original] {
            dispatch_lighter_trade(
                trade,
                &rig.dispatch,
                &rig.emitter,
                &rig.registry,
                account_id(),
                trader_id(),
                Some(TEST_ACCOUNT_INDEX_I64),
                UnixNanos::from(1),
            );
        }

        let events = drain_events(&mut rig.rx);
        assert_eq!(events.len(), if tracked { 2 } else { 1 });

        let fills = events
            .iter()
            .filter(|event| {
                matches!(
                    event,
                    ExecutionEvent::Order(OrderEventAny::Filled(_)) | ExecutionEvent::Report(_)
                )
            })
            .count();

        assert_eq!(fills, 1);
        let source = rig
            .dispatch
            .trade_source(parse_lighter_trade_id(&original).unwrap())
            .unwrap();

        if tracked {
            assert_eq!(source, TradeDedupSource::Live);
        } else {
            let [ExecutionEvent::Report(ExecutionReport::Fill(report))] = events.as_slice() else {
                panic!("expected one external fill report");
            };

            let TradeDedupSource::LiveUnowned(trade) = source else {
                panic!("expected the queued external fill");
            };

            assert_eq!(trade.fill.as_ref(), report.as_ref());
            assert_eq!(trade.paired_status, None);
        }
    }

    #[rstest]
    fn dispatch_lighter_trade_parse_failure_rolls_back_dedup() {
        // A parse failure must not consume the dedup slot, else the fill is lost on replay
        let mut rig = dispatcher_rig("21");
        register_identity(&rig);
        let mut trade = dispatcher_test_trade(&rig, true);
        trade.timestamp = -1;
        let trade_id = parse_lighter_trade_id(&trade).expect("trade id parses");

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

        let events = drain_events(&mut rig.rx);
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, ExecutionEvent::Order(OrderEventAny::Filled(_)))),
            "malformed trade must not emit a fill, was {events:?}",
        );
        assert!(
            rig.dispatch.mark_trade_seen(trade_id),
            "parse-failed trade must be re-markable (dedup rolled back)",
        );
    }

    #[rstest]
    fn dispatch_lighter_trade_untracked_parse_failure_rolls_back_dedup() {
        // Untracked path (no registered identity -> FillReport): dedup rollback must still hold
        let mut rig = dispatcher_rig("22");
        let mut trade = dispatcher_test_trade(&rig, true);
        trade.timestamp = -1;
        let trade_id = parse_lighter_trade_id(&trade).expect("trade id parses");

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

        let events = drain_events(&mut rig.rx);
        assert!(
            events.is_empty(),
            "untracked malformed trade must emit nothing, was {events:?}",
        );
        assert!(
            rig.dispatch.mark_trade_seen(trade_id),
            "untracked parse-failed trade must be re-markable (dedup rolled back)",
        );
    }

    #[rstest]
    fn dispatch_tracked_order_event_terminal_cancel_retires_identity_and_removes_snapshot() {
        let mut rig = dispatcher_rig("6");
        register_identity(&rig);
        rig.dispatch.mark_accepted_emitted(rig.cloid);
        rig.dispatch.store_snapshot(
            rig.cloid,
            crate::websocket::dispatch::OrderShapeSnapshot {
                quantity: Quantity::from("0.0050"),
                price: Some(Price::from("2352.74")),
                trigger_price: None,
            },
        );

        let mut order = dispatcher_test_order(&rig, LighterOrderStatus::Canceled);
        order.filled_base_amount = Decimal::ZERO;
        let mut trade = dispatcher_test_trade(&rig, true);
        trade.bid_id = order.order_index;
        trade.bid_id_str = Some(order.order_id.clone());
        dispatch_lighter_order(
            &order,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(1),
        );

        let events = drain_events(&mut rig.rx);
        let canceled = events
            .iter()
            .find(|e| matches!(e, ExecutionEvent::Order(OrderEventAny::Canceled(_))))
            .expect("expected a Canceled event");

        if let ExecutionEvent::Order(OrderEventAny::Canceled(e)) = canceled {
            assert_eq!(e.client_order_id, rig.cloid);
        }

        assert!(!rig.dispatch.order_identities.contains_key(&rig.cloid));
        assert!(rig.dispatch.order_identity(&rig.cloid).is_some());
        assert!(rig.dispatch.snapshot_for(&rig.cloid).is_none());
        assert!(rig.dispatch.accepted_was_emitted(&rig.cloid));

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
        let trailing = drain_events(&mut rig.rx);
        assert_eq!(
            trailing.len(),
            1,
            "expected one trailing fill: {trailing:?}"
        );

        match &trailing[0] {
            ExecutionEvent::Order(OrderEventAny::Filled(event)) => {
                assert_eq!(event.client_order_id, rig.cloid);
            }
            other => panic!("expected typed trailing OrderFilled, was {other:?}"),
        }
    }

    #[rstest]
    fn dispatch_tracked_cancel_after_report_seed_skips_synthesized_accept() {
        let mut rig = dispatcher_rig("10");
        register_identity(&rig);

        let report_order = dispatcher_test_order(&rig, LighterOrderStatus::Open);
        let instrument = LIGHTER_INSTRUMENT_CACHE
            .get(&rig.instrument_id)
            .expect("instrument cached");
        let report = parse_ws_order_status_report(
            &report_order,
            instrument.value(),
            account_id(),
            UnixNanos::from(1),
        )
        .map(|report| report.with_client_order_id(rig.cloid))
        .expect("report parses");

        assert_eq!(report.order_status, OrderStatus::Accepted);
        rig.dispatch.seed_accepted_from_report(&report);

        let mut cancel_order = dispatcher_test_order(&rig, LighterOrderStatus::Canceled);
        cancel_order.filled_base_amount = Decimal::ZERO;
        dispatch_lighter_order(
            &cancel_order,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(2),
        );

        let events = drain_events(&mut rig.rx);
        assert_eq!(
            events.len(),
            1,
            "report-seeded cancel should emit only Canceled, was {events:?}",
        );
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, ExecutionEvent::Order(OrderEventAny::Accepted(_)))),
            "typed cancel must not synthesize a second Accepted",
        );

        match &events[0] {
            ExecutionEvent::Order(OrderEventAny::Canceled(e)) => {
                assert_eq!(e.client_order_id, rig.cloid);
                assert_eq!(e.venue_order_id, Some(VenueOrderId::new("281476929510110")));
            }
            other => panic!("expected Canceled, was {other:?}"),
        }
    }

    #[rstest]
    fn dispatch_tracked_open_after_pending_cancel_report_emits_accepted() {
        let mut rig = dispatcher_rig("11");
        register_identity(&rig);
        rig.dispatch
            .set_pending_order_action(rig.cloid, PendingOrderAction::Cancel);

        let order = dispatcher_test_order(&rig, LighterOrderStatus::Open);
        let instrument = LIGHTER_INSTRUMENT_CACHE
            .get(&rig.instrument_id)
            .expect("instrument cached");
        let report = parse_ws_order_status_report(
            &order,
            instrument.value(),
            account_id(),
            UnixNanos::from(1),
        )
        .map(|report| report.with_client_order_id(rig.cloid))
        .expect("report parses");
        let report = rig.dispatch.preserve_pending_order_status(report);
        rig.dispatch.seed_accepted_from_report(&report);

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
        assert_eq!(report.order_status, OrderStatus::PendingCancel);
        assert_eq!(events.len(), 1, "expected one event, was {events:?}");
        assert!(matches!(
            &events[0],
            ExecutionEvent::Order(OrderEventAny::Accepted(event))
                if event.client_order_id == rig.cloid
        ));
    }

    #[rstest]
    fn dispatch_tracked_cancel_after_submitted_report_seed_skips_synthesized_accept() {
        let mut rig = dispatcher_rig("11");
        register_identity(&rig);

        let report_order = dispatcher_test_order(&rig, LighterOrderStatus::Open);
        let instrument = LIGHTER_INSTRUMENT_CACHE
            .get(&rig.instrument_id)
            .expect("instrument cached");
        let mut report = parse_ws_order_status_report(
            &report_order,
            instrument.value(),
            account_id(),
            UnixNanos::from(1),
        )
        .map(|report| report.with_client_order_id(rig.cloid))
        .expect("report parses");
        report.order_status = OrderStatus::Submitted;

        rig.dispatch.seed_accepted_from_report(&report);
        assert!(rig.dispatch.accepted_was_emitted(&rig.cloid));

        let mut cancel_order = dispatcher_test_order(&rig, LighterOrderStatus::Canceled);
        cancel_order.filled_base_amount = Decimal::ZERO;

        dispatch_lighter_order(
            &cancel_order,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(2),
        );

        let events = drain_events(&mut rig.rx);
        assert_eq!(
            events.len(),
            1,
            "Cancel after Submitted report should emit only Canceled, was {events:?}",
        );

        match &events[0] {
            ExecutionEvent::Order(OrderEventAny::Canceled(e)) => {
                assert_eq!(e.client_order_id, rig.cloid);
                assert_eq!(e.venue_order_id, Some(VenueOrderId::new("281476929510110")));
            }
            other => panic!("expected Canceled, was {other:?}"),
        }
    }

    #[rstest]
    fn dispatch_tracked_order_event_accept_dedup_is_idempotent() {
        let mut rig = dispatcher_rig("7");
        register_identity(&rig);
        let order = dispatcher_test_order(&rig, LighterOrderStatus::Open);

        // First dispatch emits Accepted. Second dispatch must be silent
        // (no shape change) and not re-emit Accepted.
        dispatch_lighter_order(
            &order,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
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
        let accepted_count = events
            .iter()
            .filter(|e| matches!(e, ExecutionEvent::Order(OrderEventAny::Accepted(_))))
            .count();
        assert_eq!(accepted_count, 1, "Accepted must be emitted exactly once");
    }

    #[rstest]
    fn dispatch_lighter_order_drops_when_instrument_uncached() {
        // Construct a rig but use a market_index the registry does not know.
        let registry = Arc::new(MarketRegistry::new());
        let (emitter, mut rx) = dispatcher_emitter();
        let dispatch = WsDispatchState::new();
        let cloid = ClientOrderId::new("CLOID-MISSING");
        dispatch.register_order_identity(
            cloid,
            OrderIdentity::new(
                InstrumentId::from("MISSING-PERP.LIGHTER"),
                strategy_id(),
                OrderSide::Buy,
                OrderType::Limit,
                1,
            ),
        );

        let mut order = LighterOrder {
            order_index: 1,
            client_order_index: 1,
            order_id: "1".to_string(),
            order_version: None,
            client_order_id: "1".to_string(),
            market_index: 999, // not in registry
            market_kind: None,
            market_symbol: None,
            owner_account_index: TEST_ACCOUNT_INDEX_I64,
            initial_base_amount: Decimal::ZERO,
            price: Decimal::ZERO,
            nonce: 0,
            remaining_base_amount: Decimal::ZERO,
            is_ask: false,
            base_size: 0,
            base_price: 0,
            filled_base_amount: Decimal::ZERO,
            filled_quote_amount: Decimal::ZERO,
            side: Some(LighterOrderSide::Buy),
            order_type: LighterOrderKind::Limit,
            time_in_force: LighterOrderTimeInForce::GoodTillTime,
            reduce_only: false,
            trigger_price: Decimal::ZERO,
            order_expiry: 0,
            status: LighterOrderStatus::Open,
            trigger_status: LighterTriggerStatus::Na,
            trigger_time: 0,
            parent_order_index: 0,
            parent_order_id: "0".to_string(),
            to_trigger_order_id_0: "0".to_string(),
            to_trigger_order_id_1: "0".to_string(),
            to_cancel_order_id_0: "0".to_string(),
            integrator_fee_collector_index: "0".to_string(),
            integrator_taker_fee: Decimal::ZERO,
            integrator_maker_fee: Decimal::ZERO,
            order_flags: None,
            block_height: 0,
            timestamp: 0,
            created_at: 0,
            updated_at: 0,
            transaction_time: 0,
        };

        order.client_order_id = "1".to_string();

        dispatch_lighter_order(
            &order,
            &dispatch,
            &emitter,
            &registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(1),
        );

        let events = drain_events(&mut rx);
        assert!(
            events.is_empty(),
            "no event for uncached instrument, was {events:?}"
        );
        assert!(dispatch.order_identities.contains_key(&cloid));
    }

    #[rstest]
    fn dispatch_lighter_trade_filters_non_account_trades_defensively() {
        let mut rig = dispatcher_rig("8");
        // Trade involves accounts 91249 and 91250, but the supplied
        // account_index is TEST_ACCOUNT_INDEX_I64 (12345). The handler is
        // the first defensive filter; this verifies the dispatcher path
        // also drops foreign trades cleanly.
        let mut trade = dispatcher_test_trade(&rig, true);
        trade.bid_account_id = 91_249;
        trade.ask_account_id = 91_250;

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

        let events = drain_events(&mut rig.rx);
        assert!(
            events.is_empty(),
            "foreign trade must produce no event, was {events:?}"
        );
        assert_eq!(rig.dispatch.trade_source(TradeId::new("19209006902")), None);
    }

    #[rstest]
    fn dispatch_lighter_order_seeds_snapshot_after_synthesized_accept() {
        // After a synthesized `OrderAccepted` (fill-before-open), the
        // next `Open` frame must seed the shape snapshot even when the
        // parser returns None. Without the seed, shape_changed stays
        // permanently false and a later modify is lost.
        let mut rig = dispatcher_rig("9");
        register_identity(&rig);

        let order = dispatcher_test_order(&rig, LighterOrderStatus::Open);
        let mut trade = dispatcher_test_trade(&rig, true);
        trade.bid_id = order.order_index;
        trade.bid_id_str = Some(order.order_id.clone());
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
        assert_eq!(drain_events(&mut rig.rx).len(), 2);
        assert!(rig.dispatch.accepted_was_emitted(&rig.cloid));
        assert!(
            rig.dispatch.snapshot_for(&rig.cloid).is_none(),
            "synthesized Accept has no snapshot until the Open frame seeds one",
        );

        // Open frame lands later (matches venue ordering). Parser
        // returns None (already accepted, shape unchanged) but the
        // dispatcher must still seed the snapshot baseline.
        dispatch_lighter_order(
            &order,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(2),
        );
        assert!(
            rig.dispatch.snapshot_for(&rig.cloid).is_some(),
            "Open frame after synthesized accept must seed the snapshot",
        );

        // A real modify must now fire Updated.
        let mut modified = order;
        modified.price = Decimal::from_str("2400.00").unwrap();
        dispatch_lighter_order(
            &modified,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(3),
        );
        let events = drain_events(&mut rig.rx);
        let updated = events
            .iter()
            .find(|e| matches!(e, ExecutionEvent::Order(OrderEventAny::Updated(_))));
        assert!(
            updated.is_some(),
            "real modify must produce Updated, events={events:?}"
        );
    }

    #[rstest]
    fn cold_first_frame_updates_cached_shape() {
        let mut rig = dispatcher_rig("COLD-SHAPE");
        let mut frame = dispatcher_test_order(&rig, LighterOrderStatus::Open);
        rig.dispatch.forget_cloid(frame.client_order_index);
        let order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(trader_id())
            .strategy_id(strategy_id())
            .instrument_id(rig.instrument_id)
            .client_order_id(rig.cloid)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.1000"))
            .price(Price::from("2352.74"))
            .build();
        let accepted =
            TestOrderEventStubs::accepted(&order, account_id(), VenueOrderId::new(&frame.order_id));
        let mut order = order;
        order.apply(accepted).unwrap();
        rig.dispatch.seed_order_restorations(vec![order]);
        frame.initial_base_amount = Decimal::from_str("0.0400").unwrap();
        frame.remaining_base_amount = frame.initial_base_amount;
        dispatch_lighter_order(
            &frame,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(2),
        );
        let events = drain_events(&mut rig.rx);
        assert_eq!(events.len(), 1);

        let ExecutionEvent::Order(OrderEventAny::Updated(update)) = &events[0] else {
            panic!("expected restored shape update");
        };

        assert_eq!(update.quantity, Quantity::from("0.0400"));
        assert_eq!(update.price, Some(Price::from("2352.74")));
        assert_eq!(update.client_order_id, rig.cloid);
        assert_eq!(
            update.venue_order_id,
            Some(VenueOrderId::new(&frame.order_id))
        );
    }

    #[rstest]
    #[case(false)]
    #[case(true)]
    fn native_group_child_sizing_preserves_real_fill(#[case] trade_first: bool) {
        let mut rig = dispatcher_rig("CHILD-SIZING");
        let order = OrderTestBuilder::new(OrderType::StopLimit)
            .trader_id(trader_id())
            .strategy_id(strategy_id())
            .instrument_id(rig.instrument_id)
            .client_order_id(rig.cloid)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.1000"))
            .price(Price::from("2352.74"))
            .trigger_price(Price::from("2300.00"))
            .parent_order_id(ClientOrderId::new("PARENT-CHILD-SIZING"))
            .reduce_only(true)
            .build();
        rig.dispatch.register_create_identity(&order).unwrap();
        rig.dispatch
            .mark_order_submission(&rig.cloid, TEST_SUBMISSION_NONCE);
        let mut frame = dispatcher_test_order(&rig, LighterOrderStatus::Pending);
        frame.initial_base_amount = Decimal::ZERO;
        frame.remaining_base_amount = Decimal::ZERO;
        frame.order_type = LighterOrderKind::StopLossLimit;
        frame.trigger_price = Decimal::from_str("2300.00").unwrap();
        frame.reduce_only = true;
        let cache = Rc::new(RefCell::new(Cache::default()));
        cache
            .borrow_mut()
            .add_instrument(
                LIGHTER_INSTRUMENT_CACHE
                    .get(&rig.instrument_id)
                    .unwrap()
                    .value()
                    .clone(),
            )
            .unwrap();
        cache
            .borrow_mut()
            .add_order(order, None, Some(client_id()), false)
            .unwrap();
        let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::default()));
        let mut engine = ExecutionEngine::new(clock, cache.clone(), None);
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
                panic!("expected acceptance");
            };

            engine.process(&event);
        }

        let mut trade = dispatcher_test_trade(&rig, true);
        trade.bid_id = frame.order_index;
        trade.bid_id_str = Some(frame.order_id.clone());
        trade.size = Decimal::from_str("0.0400").unwrap();
        trade.usd_amount = trade.size * trade.price;
        frame.status = LighterOrderStatus::Filled;
        frame.initial_base_amount = trade.size;
        frame.filled_base_amount = trade.size;
        frame.filled_quote_amount = trade.usd_amount;
        frame.order_type = LighterOrderKind::Limit;
        frame.trigger_price = Decimal::ZERO;

        if trade_first {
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
        }

        dispatch_lighter_order(
            &frame,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(3),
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
                UnixNanos::from(4),
            );
        }

        let events = drain_events(&mut rig.rx);
        for event in events {
            match event {
                ExecutionEvent::Order(event) => engine.process(&event),
                ExecutionEvent::Report(report) => engine.reconcile_execution_report(&report),
                _ => panic!("unexpected child event"),
            }
        }

        let cache = cache.borrow();
        let order = cache.order(&rig.cloid).unwrap();

        let fills = order
            .events()
            .into_iter()
            .filter_map(|event| match event {
                OrderEventAny::Filled(fill) => Some(fill),
                _ => None,
            })
            .collect::<Vec<_>>();

        assert_eq!(order.status(), OrderStatus::Filled);
        assert_eq!(order.quantity(), Quantity::from("0.0400"));
        assert_eq!(order.filled_qty(), Quantity::from("0.0400"));
        assert_eq!(order.leaves_qty(), Quantity::from("0.0000"));
        assert_eq!(order.is_triggered(), Some(true));
        assert_eq!(fills.len(), 1);
        assert_eq!(fills[0].trade_id, parse_lighter_trade_id(&trade).unwrap());
        assert_eq!(fills[0].last_qty, Quantity::from("0.0400"));
        assert_eq!(fills[0].last_px, Price::from("2352.73"));
        assert_eq!(fills[0].commission, Some(Money::from("0.00263506 USDC")));
    }

    #[rstest]
    #[case::distinct_timestamps(false)]
    #[case::same_timestamp(true)]
    fn native_group_preserves_position_fill_order(#[case] same_timestamp: bool) {
        let mut rig = dispatcher_rig("POSITION-PARENT");
        let parent_id = rig.cloid;
        let child_id = ClientOrderId::new("POSITION-CHILD");
        let extra_id = ClientOrderId::new("POSITION-EXTRA");
        let parent = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(trader_id())
            .strategy_id(strategy_id())
            .instrument_id(rig.instrument_id)
            .client_order_id(parent_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.1000"))
            .price(Price::from("100.00"))
            .build();
        rig.dispatch.register_create_identity(&parent).unwrap();
        rig.dispatch
            .mark_order_submission(&parent_id, TEST_SUBMISSION_NONCE);
        let mut parent_frame = dispatcher_test_order(&rig, LighterOrderStatus::Open);
        parent_frame.order_index = 562_947_905_631_053;
        parent_frame.order_id = parent_frame.order_index.to_string();
        parent_frame.initial_base_amount = Decimal::from_str("0.1000").unwrap();
        parent_frame.remaining_base_amount = parent_frame.initial_base_amount;
        parent_frame.price = Decimal::from_str("100.00").unwrap();
        dispatch_lighter_order(
            &parent_frame,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(1),
        );
        let mut opening = dispatcher_test_trade(&rig, true);
        opening.bid_id = parent_frame.order_index;
        opening.bid_id_str = Some(parent_frame.order_id);
        opening.trade_id_str = Some("900001".to_string());
        opening.size = Decimal::from_str("0.1000").unwrap();
        opening.price = Decimal::from_str("100.00").unwrap();
        opening.usd_amount = opening.size * opening.price;
        opening.maker_fee = Some(0);
        opening.taker_fee = Some(0);
        dispatch_lighter_trade(
            &opening,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            trader_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(2),
        );
        rig.cloid = child_id;
        let child = OrderTestBuilder::new(OrderType::StopLimit)
            .trader_id(trader_id())
            .strategy_id(strategy_id())
            .instrument_id(rig.instrument_id)
            .client_order_id(child_id)
            .side(OrderSide::Sell)
            .quantity(Quantity::from("0.1000"))
            .price(Price::from("200.00"))
            .trigger_price(Price::from("150.00"))
            .parent_order_id(parent_id)
            .reduce_only(true)
            .build();
        rig.dispatch.register_create_identity(&child).unwrap();
        rig.dispatch
            .mark_order_submission(&child_id, TEST_SUBMISSION_NONCE);
        let mut child_frame = dispatcher_test_order(&rig, LighterOrderStatus::Open);
        child_frame.initial_base_amount = Decimal::from_str("0.0400").unwrap();
        child_frame.remaining_base_amount = child_frame.initial_base_amount;
        child_frame.price = Decimal::from_str("200.00").unwrap();
        child_frame.side = Some(LighterOrderSide::Sell);
        child_frame.is_ask = true;
        child_frame.reduce_only = true;
        dispatch_lighter_order(
            &child_frame,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(3),
        );
        let mut first = dispatcher_test_trade(&rig, false);
        first.ask_id = child_frame.order_index;
        first.ask_id_str = Some(child_frame.order_id.clone());
        first.trade_id_str = Some("900002".to_string());
        first.timestamp = opening.timestamp + i64::from(!same_timestamp);
        first.size = Decimal::from_str("0.0200").unwrap();
        first.price = Decimal::from_str("200.00").unwrap();
        first.usd_amount = first.size * first.price;
        first.maker_fee = Some(0);
        first.taker_fee = Some(0);
        dispatch_lighter_trade(
            &first,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            trader_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(4),
        );
        rig.cloid = extra_id;
        let extra = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(trader_id())
            .strategy_id(strategy_id())
            .instrument_id(rig.instrument_id)
            .client_order_id(extra_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("0.1000"))
            .price(Price::from("100.00"))
            .time_in_force(TimeInForce::Ioc)
            .build();
        rig.dispatch.register_create_identity(&extra).unwrap();
        rig.dispatch
            .mark_order_submission(&extra_id, TEST_SUBMISSION_NONCE + 1);
        let mut extra_frame = dispatcher_test_order(&rig, LighterOrderStatus::Open);
        extra_frame.order_index += 5;
        extra_frame.order_id = extra_frame.order_index.to_string();
        extra_frame.initial_base_amount = Decimal::from_str("0.1000").unwrap();
        extra_frame.remaining_base_amount = extra_frame.initial_base_amount;
        extra_frame.price = Decimal::from_str("100.00").unwrap();
        dispatch_lighter_order(
            &extra_frame,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(5),
        );
        let mut addition = dispatcher_test_trade(&rig, true);
        addition.bid_id = extra_frame.order_index;
        addition.bid_id_str = Some(extra_frame.order_id);
        addition.trade_id_str = Some("900003".to_string());
        addition.timestamp = opening.timestamp + 2 * i64::from(!same_timestamp);
        addition.size = Decimal::from_str("0.0600").unwrap();
        addition.price = Decimal::from_str("50.00").unwrap();
        addition.usd_amount = addition.size * addition.price;
        addition.maker_fee = Some(0);
        addition.taker_fee = Some(0);
        dispatch_lighter_trade(
            &addition,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            trader_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(6),
        );
        rig.cloid = child_id;
        let mut last = first;
        last.trade_id_str = Some("900004".to_string());
        last.timestamp = opening.timestamp + 3 * i64::from(!same_timestamp);
        child_frame.status = LighterOrderStatus::Filled;
        child_frame.remaining_base_amount = Decimal::ZERO;
        child_frame.filled_base_amount = Decimal::from_str("0.0400").unwrap();
        child_frame.filled_quote_amount = Decimal::from(8);
        dispatch_lighter_order(
            &child_frame,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(7),
        );
        dispatch_lighter_trade(
            &last,
            &rig.dispatch,
            &rig.emitter,
            &rig.registry,
            account_id(),
            trader_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(8),
        );
        let mut fills = Vec::new();

        for event in drain_events(&mut rig.rx) {
            match event {
                ExecutionEvent::Order(OrderEventAny::Filled(fill)) => fills.push(fill),
                ExecutionEvent::Report(EngineExecutionReport::OrderWithFills(_, reports)) => {
                    for report in reports {
                        fills.push(OrderFilled::new(
                            trader_id(),
                            strategy_id(),
                            rig.instrument_id,
                            report.client_order_id.unwrap(),
                            report.venue_order_id,
                            account_id(),
                            report.trade_id,
                            report.order_side,
                            OrderType::StopLimit,
                            report.last_qty,
                            report.last_px,
                            Currency::from("USDC"),
                            report.liquidity_side,
                            UUID4::new(),
                            report.ts_event,
                            report.ts_init,
                            true,
                            None,
                            Some(report.commission),
                            None,
                            None,
                        ));
                    }
                }
                _ => {}
            }
        }

        let ids = fills.iter().map(|fill| fill.trade_id).collect::<Vec<_>>();
        let position_id = PositionId::new("POSITION-ORDER");
        for fill in &mut fills {
            fill.position_id = Some(position_id);
        }

        let instrument = LIGHTER_INSTRUMENT_CACHE.get(&rig.instrument_id).unwrap();
        let mut position = Position::new(&instrument, fills[0].clone());
        for fill in &fills[1..] {
            position.apply(fill);
        }

        // The two reductions realize 2 + 17/7 USDC
        let expected_pnl = Money::from_decimal_native(
            Decimal::from(31) / Decimal::from(7),
            Currency::from("USDC"),
        )
        .unwrap();

        assert_eq!(
            ids,
            ["900001", "900002", "900003", "900004"].map(TradeId::new)
        );
        assert_eq!(position.quantity, Quantity::from("0.1200"));
        assert_eq!(position.realized_pnl, Some(expected_pnl));
    }

    #[rstest]
    #[case::immediate(false, false, 1)]
    #[case::deferred(false, true, 1)]
    #[case::repeated(false, false, 16)]
    #[case::deferred_repeated(false, true, 16)]
    #[case::first_frame(true, false, 1)]
    fn self_trade_reduce_updates_cache_and_reports(
        #[case] first_frame: bool,
        #[case] deferred: bool,
        #[case] repeats: usize,
    ) {
        let (mut rig, cache, mut engine, mut frame) = reduce_order_replay();
        let mut events = Vec::new();

        if !first_frame {
            dispatch_reduce_frame(&rig, &frame, false);
            if !deferred {
                events.extend(consume_reduce_events(&mut rig, &mut engine));
            }
        }

        frame.remaining_base_amount = Decimal::from_str("0.0001").unwrap();
        frame.updated_at += 1_000;
        for _ in 0..repeats {
            dispatch_reduce_frame(&rig, &frame, false);
            if !deferred {
                events.extend(consume_reduce_events(&mut rig, &mut engine));
            }
        }

        events.extend(consume_reduce_events(&mut rig, &mut engine));
        let order = cache.borrow().order(&rig.cloid).unwrap().clone();
        let report = rig.dispatch.translate_order_cloid(
            parse_http_order_to_report(
                &frame,
                &rig.registry,
                account_id(),
                UnixNanos::from(5),
                &rig.dispatch,
            )
            .unwrap(),
        );
        engine.reconcile_order_status_report(&report);
        engine.reconcile_order_status_report(&report);
        let reconciled = cache.borrow().order(&rig.cloid).unwrap().clone();
        rig.dispatch = WsDispatchState::new();
        rig.dispatch
            .seed_order_restorations(vec![reconciled.clone()]);
        dispatch_reduce_frame(&rig, &frame, false);
        let replayed = consume_reduce_events(&mut rig, &mut engine);

        assert_eq!(events.len(), 2);
        assert!(matches!(events[0], OrderEventAny::Accepted(_)));

        let OrderEventAny::Updated(update) = &events[1] else {
            panic!("expected quantity update");
        };

        assert_eq!(update.quantity, Quantity::from("0.0001"));
        assert!(!update.reconciliation);
        assert_eq!(order.status(), OrderStatus::Accepted);
        assert_eq!(order.quantity(), Quantity::from("0.0001"));
        assert_eq!(order.leaves_qty(), Quantity::from("0.0001"));
        assert_eq!(order.filled_qty(), Quantity::from("0.0000"));
        assert_eq!(report.quantity, Quantity::from("0.0001"));
        assert_eq!(report.filled_qty, Quantity::from("0.0000"));
        assert_eq!(reconciled, order);
        assert!(replayed.is_empty());
    }

    #[rstest]
    #[case::frame_first(false, false, false)]
    #[case::trade_first(true, false, false)]
    #[case::reduced_then_frame(false, true, false)]
    #[case::reduced_then_trade(true, true, false)]
    #[case::deferred_frame(false, false, true)]
    #[case::deferred_trade(true, false, true)]
    fn self_trade_reduce_final_fill_ordering(
        #[case] trade_first: bool,
        #[case] reduced_open: bool,
        #[case] deferred: bool,
        #[values(false, true)] first_frame: bool,
    ) {
        let (mut rig, cache, mut engine, mut frame) = reduce_order_replay();
        if !first_frame {
            dispatch_reduce_frame(&rig, &frame, false);
            consume_reduce_events(&mut rig, &mut engine);
        }

        frame.remaining_base_amount = Decimal::from_str("0.0001").unwrap();
        frame.updated_at += 1_000;
        if reduced_open {
            dispatch_reduce_frame(&rig, &frame, false);
            consume_reduce_events(&mut rig, &mut engine);
        }

        let mut trade = dispatcher_test_trade(&rig, true);
        trade.bid_id = frame.order_index;
        trade.bid_id_str = Some(frame.order_id.clone());
        trade.size = Decimal::from_str("0.0001").unwrap();
        trade.usd_amount = trade.size * trade.price;
        frame.status = LighterOrderStatus::Filled;
        frame.remaining_base_amount = Decimal::ZERO;
        frame.filled_base_amount = trade.size;
        frame.filled_quote_amount = trade.usd_amount;
        frame.updated_at += 1_000;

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
            consume_reduce_events(&mut rig, &mut engine);
        }

        dispatch_reduce_frame(&rig, &frame, deferred);
        consume_reduce_events(&mut rig, &mut engine);

        if !trade_first {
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
        }

        let order = cache.borrow().order(&rig.cloid).unwrap().clone();

        assert_eq!(order.quantity(), Quantity::from("0.0001"));
        assert_eq!(order.filled_qty(), Quantity::from("0.0001"));
        assert_eq!(order.leaves_qty(), Quantity::from("0.0000"));
        assert_eq!(order.status(), OrderStatus::Filled);
        assert_eq!(
            order.trade_ids(),
            vec![&parse_lighter_trade_id(&trade).unwrap()]
        );
    }

    #[rstest]
    #[case::stream(false)]
    #[case::report(true)]
    fn self_trade_reduce_cancellation_remains_canceled(#[case] report: bool) {
        let (mut rig, cache, mut engine, mut frame) = reduce_order_replay();
        dispatch_reduce_frame(&rig, &frame, false);
        consume_reduce_events(&mut rig, &mut engine);
        frame.remaining_base_amount = Decimal::from_str("0.0001").unwrap();
        frame.updated_at += 1_000;
        dispatch_reduce_frame(&rig, &frame, false);
        consume_reduce_events(&mut rig, &mut engine);
        frame.status = LighterOrderStatus::Canceled;
        frame.remaining_base_amount = Decimal::ZERO;
        frame.updated_at += 1_000;

        if report {
            let report = rig.dispatch.translate_order_cloid(
                parse_http_order_to_report(
                    &frame,
                    &rig.registry,
                    account_id(),
                    UnixNanos::from(5),
                    &rig.dispatch,
                )
                .unwrap(),
            );
            engine.reconcile_order_status_report(&report);
        } else {
            dispatch_reduce_frame(&rig, &frame, false);
            consume_reduce_events(&mut rig, &mut engine);
        }

        let order = cache.borrow().order(&rig.cloid).unwrap().clone();

        assert_eq!(order.status(), OrderStatus::Canceled);
        assert_eq!(order.filled_qty(), Quantity::from("0.0000"));
        assert!(order.trade_ids().is_empty());
        assert_eq!(
            order.quantity(),
            Quantity::from(if report { "0.0027" } else { "0.0001" })
        );
    }

    #[rstest]
    #[case::http(true)]
    #[case::websocket(false)]
    fn malformed_trade_preserves_evidence_without_consuming_replay(#[case] from_http: bool) {
        let (client, mut rig, mut frame, _) = child_report_replay(true);
        let mut trade = dispatcher_test_trade(&rig, true);
        trade.bid_id = frame.order_index;
        trade.bid_id_str = Some(frame.order_id.clone());
        trade.bid_client_id = frame.client_order_index;
        trade.bid_client_id_str = Some(frame.client_order_id.clone());
        trade.size = Decimal::new(1, 3);
        trade.usd_amount = trade.size * trade.price;
        let timestamp = trade.timestamp;
        trade.timestamp = -1;
        let trade_id = parse_lighter_trade_id(&trade).unwrap();

        if from_http {
            let result = collect_scoped_fill_report(
                &trade,
                &client.registry,
                &client.dispatch,
                &client.report_instruments(Some(rig.instrument_id)),
                TEST_ACCOUNT_INDEX_I64,
                account_id(),
                UnixNanos::from(4),
                false,
            );
            assert_eq!(
                result.unwrap_err().to_string(),
                "failed to parse Lighter fill report"
            );
        } else {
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

        {
            let events = client.dispatch.order_events.lock();
            let deferred = &events[&rig.cloid];
            assert!(deferred.fills.is_empty());
            assert!(deferred.child_fill_evidence_pending(Decimal::ZERO, |id| *id != trade_id));
        }

        assert_eq!(client.dispatch.trade_source(trade_id), None);

        frame.status = LighterOrderStatus::Canceled;
        frame.remaining_base_amount = Decimal::ZERO;
        dispatch_lighter_order(
            &frame,
            &client.dispatch,
            &client.emitter,
            &client.registry,
            account_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(5),
        );
        assert!(drain_events(&mut rig.rx).is_empty());
        trade.timestamp = timestamp;
        dispatch_lighter_trade(
            &trade,
            &client.dispatch,
            &client.emitter,
            &client.registry,
            account_id(),
            trader_id(),
            Some(TEST_ACCOUNT_INDEX_I64),
            UnixNanos::from(6),
        );
        let events = client.dispatch.order_events.lock();
        assert_eq!(events[&rig.cloid].fills.len(), 1);
        assert_eq!(events[&rig.cloid].fills[0].trade_id, trade_id);
    }

    #[tokio::test]
    async fn ws_stream_consumer_handle_send_tx_rejected_ignores_stale_epoch_and_retries_failed_refresh()
     {
        use std::{
            sync::atomic::{AtomicUsize, Ordering},
            time::Duration,
        };

        use axum::{Json, Router, extract::State, http::StatusCode, routing::get};
        use tokio::net::TcpListener;

        use super::{NONCE_CONNECTION_EPOCH_UNAVAILABLE, WsStreamConsumer};
        use crate::{
            execution::{
                fixtures::{create_execution_client_with_config, test_config},
                transactions::NonceRefreshRetry,
            },
            websocket::SendTxRejectionSource,
        };

        let attempts = Arc::new(AtomicUsize::new(0));
        let release_retry = Arc::new(tokio::sync::Notify::new());

        let app = Router::new()
            .route(
                "/api/v1/nextNonce",
                get(
                    |State((attempts, release_retry)): State<(
                        Arc<AtomicUsize>,
                        Arc<tokio::sync::Notify>,
                    )>| async move {
                        let call = attempts.fetch_add(1, Ordering::SeqCst) + 1;
                        if call == 1 {
                            // Non-retryable venue error bypasses HTTP RetryManager so
                            // `refresh_nonce_or_retry` hits its `Err` arm and spawns `NonceRefreshRetry`.
                            (
                                StatusCode::BAD_REQUEST,
                                Json(serde_json::json!({"code": 400, "message": "temporary failure"})),
                            )
                        } else {
                            release_retry.notified().await;

                            (
                                StatusCode::OK,
                                Json(serde_json::json!({"code": 200, "nonce": 77})),
                            )
                        }
                    },
                ),
            )
            .with_state((attempts.clone(), release_retry.clone()));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mut config = test_config();
        config.base_url_http = Some(format!("http://{addr}"));
        config.http_timeout_secs = 10;
        let (client, _cache, _rx) = create_execution_client_with_config(config);
        let live_epoch = client.ws_client.connection_epoch();
        client
            .nonce_ready_connection_epoch
            .store(live_epoch, Ordering::Release);

        let pending_tasks = client.pending_tasks.spawner().unwrap();

        let nonce_refresh_retry = NonceRefreshRetry {
            http_client: client.http_client.clone(),
            dispatch: client.dispatch.clone(),
            credential: client.credential.clone(),
            submission_gate: Arc::clone(&client.nonce_submission_gate),
            ready_connection_epoch: Arc::clone(&client.nonce_ready_connection_epoch),
            scheduled_cancel_notify: Arc::clone(&client.scheduled_cancel_notify),
            ws_client: client.ws_client.clone(),
            cancellation_token: client.cancellation_token.clone(),
            pending_tasks: pending_tasks.clone(),
        };

        let consumer = WsStreamConsumer {
            ws_client: client.ws_client.clone(),
            cancellation_token: client.cancellation_token.clone(),
            emitter: client.emitter.clone(),
            dispatch: client.dispatch.clone(),
            credential: client.credential.clone(),
            http_client: client.http_client.clone(),
            registry: Arc::clone(&client.registry),
            binary_option_state: client.binary_option_state.clone(),
            bo_config: None,
            close_barrier: None,
            auth_refresh_notify: Arc::clone(&client.auth_refresh_notify),
            nonce_submission_gate: Arc::clone(&client.nonce_submission_gate),
            nonce_ready_connection_epoch: Arc::clone(&client.nonce_ready_connection_epoch),
            scheduled_cancel_notify: Arc::clone(&client.scheduled_cancel_notify),
            pending_tasks,
            account_id: client.core.account_id,
            clock: client.clock,
            nonce_refresh_retry,
            child_context: None,
        };

        // Stale epoch rejection must leave live epoch ready and make zero HTTP requests.
        consumer
            .handle_send_tx_rejected(
                live_epoch.wrapping_add(1),
                SendTxRejectionSource::Ack,
                Some(21_104),
                "invalid nonce",
                None,
            )
            .await;
        assert_eq!(
            client.nonce_ready_connection_epoch.load(Ordering::Acquire),
            live_epoch,
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 0);

        // Live epoch rejection where initial HTTP refresh fails must leave epoch unavailable,
        // spawn NonceRefreshRetry, and recover on retry.
        consumer
            .handle_send_tx_rejected(
                live_epoch,
                SendTxRejectionSource::Ack,
                Some(21_104),
                "invalid nonce",
                None,
            )
            .await;

        assert_eq!(
            client.nonce_ready_connection_epoch.load(Ordering::Acquire),
            NONCE_CONNECTION_EPOCH_UNAVAILABLE,
        );
        release_retry.notify_one();

        nautilus_common::testing::wait_until_async(
            || async {
                client.nonce_ready_connection_epoch.load(Ordering::Acquire) == live_epoch
                    && client
                        .dispatch
                        .nonce_manager
                        .baseline(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
                        == Some(76)
            },
            Duration::from_secs(5),
        )
        .await;

        server.abort();
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert_eq!(
            client
                .dispatch
                .nonce_manager
                .baseline(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX),
            Some(76),
        );
    }

    #[rstest]
    fn test_liquidation_cancel_stays_uncorrelated_with_pending_cancel() {
        let (mut rig, _, _, mut frame) = reduce_order_replay();
        let cancel_cmd = UUID4::new();
        rig.dispatch
            .register_cancel_command(rig.cloid, cancel_cmd, true);

        frame.status = LighterOrderStatus::CanceledLiquidation;
        frame.remaining_base_amount = Decimal::ZERO;
        frame.updated_at += 1_000;

        dispatch_reduce_frame(&rig, &frame, false);

        let events = drain_events(&mut rig.rx);

        let canceled = events
            .iter()
            .find_map(|event| match event {
                ExecutionEvent::Order(OrderEventAny::Canceled(canceled)) => Some(canceled),
                _ => None,
            })
            .expect("expected OrderCanceled for liquidation");

        assert!(canceled.reason.is_some());
        assert_eq!(canceled.causation_id, None);
        assert_eq!(
            rig.dispatch.take_unambiguous_cancel_command(&rig.cloid),
            None,
        );
    }

    #[rstest]
    fn test_unsent_queued_cancel_stays_uncorrelated_on_plain_venue_cancel() {
        let (mut rig, _, _, mut frame) = reduce_order_replay();
        let queued_cmd = UUID4::new();
        rig.dispatch
            .register_cancel_command(rig.cloid, queued_cmd, true);

        frame.status = LighterOrderStatus::Canceled;
        frame.remaining_base_amount = Decimal::ZERO;
        frame.updated_at += 1_000;

        dispatch_reduce_frame(&rig, &frame, false);

        let events = drain_events(&mut rig.rx);

        let canceled = events
            .iter()
            .find_map(|event| match event {
                ExecutionEvent::Order(OrderEventAny::Canceled(canceled)) => Some(canceled),
                _ => None,
            })
            .expect("expected OrderCanceled");

        assert_eq!(canceled.reason, None);
        assert_eq!(canceled.causation_id, None);
    }

    #[rstest]
    fn test_promoted_cancel_correlates_plain_venue_cancel() {
        let (mut rig, _, _, mut frame) = reduce_order_replay();
        let cancel_cmd = UUID4::new();
        rig.dispatch
            .register_cancel_command(rig.cloid, cancel_cmd, true);
        assert!(
            rig.dispatch
                .promote_pending_cancel(&rig.cloid, cancel_cmd, 1, 7, true)
        );

        frame.status = LighterOrderStatus::Canceled;
        frame.remaining_base_amount = Decimal::ZERO;
        frame.updated_at += 1_000;

        dispatch_reduce_frame(&rig, &frame, false);

        let events = drain_events(&mut rig.rx);

        let canceled = events
            .iter()
            .find_map(|event| match event {
                ExecutionEvent::Order(OrderEventAny::Canceled(canceled)) => Some(canceled),
                _ => None,
            })
            .expect("expected OrderCanceled");

        assert_eq!(canceled.reason, None);
        assert_eq!(canceled.causation_id, Some(cancel_cmd));
    }

    #[rstest]
    fn test_overlapping_promoted_cancels_leave_venue_cancel_uncorrelated() {
        let (mut rig, _, _, mut frame) = reduce_order_replay();
        let cancel_a = UUID4::new();
        let cancel_b = UUID4::new();
        rig.dispatch
            .register_cancel_command(rig.cloid, cancel_a, true);
        assert!(
            rig.dispatch
                .promote_pending_cancel(&rig.cloid, cancel_a, 1, 7, true)
        );
        rig.dispatch
            .register_cancel_command(rig.cloid, cancel_b, true);
        assert!(
            rig.dispatch
                .promote_pending_cancel(&rig.cloid, cancel_b, 1, 8, true)
        );

        frame.status = LighterOrderStatus::Canceled;
        frame.remaining_base_amount = Decimal::ZERO;
        frame.updated_at += 1_000;

        dispatch_reduce_frame(&rig, &frame, false);

        let events = drain_events(&mut rig.rx);

        let canceled = events
            .iter()
            .find_map(|event| match event {
                ExecutionEvent::Order(OrderEventAny::Canceled(canceled)) => Some(canceled),
                _ => None,
            })
            .expect("expected OrderCanceled");

        assert_eq!(canceled.reason, None);
        assert_eq!(canceled.causation_id, None);
    }

    #[rstest]
    fn test_enqueued_unpromoted_cancel_stays_uncorrelated_on_plain_venue_cancel() {
        let (mut rig, _, _, mut frame) = reduce_order_replay();
        let enqueued_cmd = UUID4::new();
        rig.dispatch
            .register_cancel_command(rig.cloid, enqueued_cmd, true);
        rig.dispatch.enqueue_pending_sendtx(PendingSendTx {
            batch_id: None,
            connection_epoch: 1,
            kind: PendingSendTxKind::Cancel {
                command_id: Some(enqueued_cmd),
                emit_cancel_rejected: true,
                strategy_id: StrategyId::from("S-001"),
                instrument_id: rig.instrument_id,
                client_order_id: rig.cloid,
                venue_order_id: None,
            },
            submitted_at: UnixNanos::from(1_000),
            expected_delay_ms: 0,
            nonce: 9,
            nonce_hold_until: None,
            nonce_allocation_id: 1,
            api_key_index: 0,
            tx_hash: "enqueued-not-promoted-hash".to_string(),
        });

        frame.status = LighterOrderStatus::Canceled;
        frame.remaining_base_amount = Decimal::ZERO;
        frame.updated_at += 1_000;

        dispatch_reduce_frame(&rig, &frame, false);

        let events = drain_events(&mut rig.rx);

        let canceled = events
            .iter()
            .find_map(|event| match event {
                ExecutionEvent::Order(OrderEventAny::Canceled(canceled)) => Some(canceled),
                _ => None,
            })
            .expect("expected OrderCanceled");

        assert_eq!(canceled.reason, None);
        assert_eq!(canceled.causation_id, None);
    }

    #[rstest]
    fn test_promoted_cancel_with_distinct_queued_cancel_stays_uncorrelated() {
        let (mut rig, _, _, mut frame) = reduce_order_replay();
        let promoted_cmd = UUID4::new();
        let queued_cmd = UUID4::new();
        rig.dispatch
            .register_cancel_command(rig.cloid, promoted_cmd, true);
        assert!(
            rig.dispatch
                .promote_pending_cancel(&rig.cloid, promoted_cmd, 1, 7, true)
        );
        rig.dispatch
            .register_cancel_command(rig.cloid, queued_cmd, true);

        frame.status = LighterOrderStatus::Canceled;
        frame.remaining_base_amount = Decimal::ZERO;
        frame.updated_at += 1_000;

        dispatch_reduce_frame(&rig, &frame, false);

        let events = drain_events(&mut rig.rx);

        let canceled = events
            .iter()
            .find_map(|event| match event {
                ExecutionEvent::Order(OrderEventAny::Canceled(canceled)) => Some(canceled),
                _ => None,
            })
            .expect("expected OrderCanceled");

        assert_eq!(canceled.reason, None);
        assert_eq!(canceled.causation_id, None);
    }

    #[rstest]
    #[case::after_promotion(false)]
    #[case::before_registration(true)]
    fn test_promoted_cancel_with_unattributed_oco_peer_cancel_stays_uncorrelated(
        #[case] mark_before_registration: bool,
    ) {
        let (mut rig, _, _, mut frame) = reduce_order_replay();
        let promoted_cmd = UUID4::new();

        if mark_before_registration {
            rig.dispatch.mark_cancel_ambiguous(&rig.cloid);
        }

        rig.dispatch
            .register_cancel_command(rig.cloid, promoted_cmd, true);
        assert!(
            rig.dispatch
                .promote_pending_cancel(&rig.cloid, promoted_cmd, 1, 7, true)
        );

        if !mark_before_registration {
            rig.dispatch.mark_cancel_ambiguous(&rig.cloid);
        }

        frame.status = LighterOrderStatus::Canceled;
        frame.remaining_base_amount = Decimal::ZERO;
        frame.updated_at += 1_000;

        dispatch_reduce_frame(&rig, &frame, false);

        let events = drain_events(&mut rig.rx);

        let canceled = events
            .iter()
            .find_map(|event| match event {
                ExecutionEvent::Order(OrderEventAny::Canceled(canceled)) => Some(canceled),
                _ => None,
            })
            .expect("expected OrderCanceled");

        assert_eq!(canceled.reason, None);
        assert_eq!(canceled.causation_id, None);
    }
}
